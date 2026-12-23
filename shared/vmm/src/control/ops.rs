// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Offloaded control-plane operations worker (`vmm-control-op`) and JSON-RPC dispatcher.
//!
//! Blocking barrier and removable-media RPCs (`stop`, `cont`, `disc_change`, `disc_eject`)
//! run on this dedicated worker thread so the main [`crate::os::EventPoller`] loop keeps serving
//! `status` and `quit` without stalling even during slow vCPU barriers or bounded disc swaps.

use std::io;
use std::os::fd::{OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use serde_json::{Value, json};

use super::input::parse_send_input_events;
use super::{MAX_CLIENTS, wake_pipe};
use crate::traits::VmControlTarget;

pub(super) struct OpRequest {
    pub(super) client_id: u64,
    pub(super) fd: RawFd,
    pub(super) req: Value,
    pub(super) attached_fd: Option<OwnedFd>,
}

/// The control loop's end of the worker.
pub(super) struct OpSender {
    requests: mpsc::SyncSender<OpRequest>,
    /// The worker is at a `stop` of a guest that ran.
    stopping: Arc<AtomicBool>,
}

impl OpSender {
    pub(super) fn try_send(&self, request: OpRequest) -> Result<(), mpsc::TrySendError<OpRequest>> {
        self.requests.try_send(request)
    }

    /// Answers what isn't for the worker. While a `stop` waits for the disks the guest stands, and what it wrote
    /// isn't on them. Whoever gave up on the answer and asks for the status then is told neither: held, they
    /// would copy the disks, and running, nobody would let the guest go on.
    pub(super) fn answer(
        &self,
        req: &Value,
        attached_fd: Option<OwnedFd>,
        target: &dyn VmControlTarget,
    ) -> (Value, bool) {
        let (mut reply, quit) = dispatch_rpc_with_fd(req, attached_fd, target);
        if req["op"] == "status" && reply["paused"] == true && self.stopping.load(Ordering::Acquire) {
            (reply["running"], reply["paused"]) = (Value::Null, Value::Null);
        }
        (reply, quit)
    }
}

pub(super) struct PendingReply {
    pub(super) client_id: u64,
    pub(super) fd: RawFd,
    pub(super) bytes: Vec<u8>,
}

/// Returns `true` for RPCs offloaded onto `vmm-control-op` so they never block the event loop.
pub(super) fn is_offloaded_op(req: &Value) -> bool {
    matches!(
        req["op"].as_str(),
        Some("stop" | "cont" | "disc_change" | "disc_eject" | "usb_list" | "usb_attach" | "usb_detach")
    )
}

#[test]
fn usb_operations_run_off_the_poll_loop() {
    for op in ["usb_list", "usb_attach", "usb_detach"] {
        assert!(is_offloaded_op(&json!({"op": op})));
    }
}

/// Spawn the bounded `vmm-control-op` worker thread for offloaded control RPCs.
pub(super) fn spawn_op_worker(
    target: Arc<dyn VmControlTarget>,
    stop: Arc<AtomicBool>,
    pending_replies: Arc<Mutex<Vec<PendingReply>>>,
    wake_write: Arc<OwnedFd>,
) -> io::Result<(OpSender, JoinHandle<()>)> {
    let (requests, op_rx) = mpsc::sync_channel::<OpRequest>(MAX_CLIENTS);
    let stopping = Arc::new(AtomicBool::new(false));
    let op_tx = OpSender { requests, stopping: Arc::clone(&stopping) };
    let handle = thread::Builder::new().name("vmm-control-op".into()).spawn(move || {
        while let Ok(item) = op_rx.recv() {
            if stop.load(Ordering::Acquire) {
                break;
            }
            stopping.store(item.req["op"] == "stop" && !target.status().paused, Ordering::Release);
            let (reply, _) = dispatch_rpc_with_fd(&item.req, item.attached_fd, target.as_ref());
            stopping.store(false, Ordering::Release);
            let mut bytes = reply.to_string().into_bytes();
            bytes.push(b'\n');
            pending_replies.lock().unwrap_or_else(|e| e.into_inner()).push(PendingReply {
                client_id: item.client_id,
                fd: item.fd,
                bytes,
            });
            wake_pipe(&wake_write);
        }
    })?;
    Ok((op_tx, handle))
}

fn ok_or_err(res: Result<(), String>) -> (Value, bool) {
    match res {
        Ok(()) => (json!({"ok": true}), false),
        Err(err) => (json!({"ok": false, "error": err}), false),
    }
}

/// Dispatch one parsed JSON-RPC object against `target`. Returns `(reply_json, invoke_quit_after_reply)`.
pub fn dispatch_rpc(req: &Value, target: &dyn VmControlTarget) -> (Value, bool) {
    dispatch_rpc_with_fd(req, None, target)
}

/// Dispatch one parsed JSON-RPC object with an optional accompanying `SCM_RIGHTS` descriptor.
///
/// Any unexpected FD attached to an RPC other than `disc_change` with `use_fd: true` is closed
/// immediately before executing the command.
pub fn dispatch_rpc_with_fd(
    req: &Value,
    attached_fd: Option<OwnedFd>,
    target: &dyn VmControlTarget,
) -> (Value, bool) {
    let Some(op) = req["op"].as_str() else {
        drop(attached_fd);
        return (json!({"ok": false, "error": "missing 'op' field"}), false);
    };
    if op == "disc_change" && req["use_fd"].as_bool() == Some(true) {
        let force = req["force"].as_bool().unwrap_or(false);
        return match attached_fd {
            Some(fd) => ok_or_err(target.change_disc_fd(fd, force).map_err(|e| e.to_string())),
            None => (
                json!({"ok": false, "error": "disc_change with use_fd=true requires an SCM_RIGHTS file descriptor"}),
                false,
            ),
        };
    }
    // Close any unexpected FD immediately on all non-FD-passing RPCs.
    drop(attached_fd);

    match op {
        "status" => {
            let st = target.status();
            let mut reply = st.to_rpc_json();
            reply["cpus"] = json!(st.total_vcpus);
            reply["tso"] = json!(target.tso_enabled());
            if req["memory"] == true
                && let Some(bytes) = target.guest_ram_resident_bytes()
            {
                reply["guest_ram_resident_bytes"] = json!(bytes);
            }
            let (sandbox_state, sandbox_reasons) = target.sandbox_status();
            reply["sandbox"] = json!(sandbox_state);
            if !sandbox_reasons.is_empty() {
                reply["sandbox_reasons"] = json!(sandbox_reasons);
            }
            (reply, false)
        }
        "stop" => {
            let (mut reply, quit) = ok_or_err(target.stop());
            if reply["ok"] == false {
                // A disk that would not flush leaves the guest held. Said here, as whoever asked may get
                // no answer to a second question.
                reply["paused"] = json!(target.status().paused);
            }
            (reply, quit)
        }
        "cont" => ok_or_err(target.cont()),
        "powerdown" => ok_or_err(target.powerdown()),
        "reset" => ok_or_err(target.reset()),
        "quit" => (json!({"ok": true}), true),
        "send_key" => match req["qcode"].as_str() {
            Some(qcode) => ok_or_err(target.send_key(qcode)),
            None => (json!({"ok": false, "error": "missing 'qcode' field"}), false),
        },
        "send_input" => match parse_send_input_events(req) {
            Ok(events) if events.is_empty() => (json!({"ok": true}), false),
            Ok(events) => ok_or_err(target.send_input(&events)),
            Err(err) => (json!({"ok": false, "error": err}), false),
        },
        "blockstats" => (target.block_stats().to_rpc_json(), false),
        "audio_mixer" => {
            let desired = match (req.get("level"), req.get("muted")) {
                (Some(lv), Some(mu)) => {
                    match (lv.as_u64().and_then(|v| u8::try_from(v).ok()), mu.as_bool()) {
                        (Some(l), Some(m)) => Some((l, m)),
                        _ => return (json!({"ok": false, "error": "invalid level or muted value"}), false),
                    }
                }
                (None, None) => None,
                _ => {
                    return (
                        json!({"ok": false, "error": "audio_mixer requires both level and muted"}),
                        false,
                    );
                }
            };
            match target.audio_mixer(desired) {
                Ok((level, muted)) => (json!({"ok": true, "level": level, "muted": muted}), false),
                Err(err) => (json!({"ok": false, "error": err}), false),
            }
        }
        "accel_stats" => (target.accel_stats().to_rpc_json(), false),
        "vcpus" => match target.vcpu_threads() {
            Ok(threads) => {
                let vcpus: Vec<Value> = threads
                    .iter()
                    .enumerate()
                    .map(|(index, thread)| json!({"index": index, "thread_id": thread}))
                    .collect();
                (json!({"ok": true, "vcpus": vcpus}), false)
            }
            Err(err) => (json!({"ok": false, "error": err}), false),
        },
        "disc_change" => {
            ok_or_err(target.change_disc(req["path"].as_str(), req["force"].as_bool().unwrap_or(false)))
        }
        "disc_eject" => ok_or_err(target.eject_disc()),
        "usb_list" => (json!({"ok": true, "devices": target.usb_list()}), false),
        "usb_attach" => {
            let Some(device_id) = req["device_id"].as_str() else {
                return (json!({"ok": false, "error": "missing 'device_id' field"}), false);
            };
            let (Some(vid), Some(pid)) = (
                req["vendor_id"].as_u64().and_then(|v| u16::try_from(v).ok()),
                req["product_id"].as_u64().and_then(|v| u16::try_from(v).ok()),
            ) else {
                return (json!({"ok": false, "error": "invalid 'vendor_id' or 'product_id'"}), false);
            };
            ok_or_err(target.usb_attach(device_id, vid, pid))
        }
        "usb_detach" => match req["device_id"].as_str() {
            Some(device_id) => ok_or_err(target.usb_detach(device_id)),
            None => (json!({"ok": false, "error": "missing 'device_id' field"}), false),
        },
        other => (json!({"ok": false, "error": format!("unknown op: {other}")}), false),
    }
}
