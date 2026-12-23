//! A `guesthouse-vmm` control server that keeps what it was asked.

use guesthouse_basics::json_text;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

pub(crate) struct MockVmmServer {
    pub(crate) path: PathBuf,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) requests: Arc<Mutex<Vec<Value>>>,
    pub(crate) connections: Arc<AtomicUsize>,
    pub(crate) disconnects: Arc<AtomicUsize>,
    pub(crate) drop_replies: Arc<AtomicUsize>,
    pub(crate) fail_stop: Arc<AtomicBool>,
    /// Holds the guest at a stop and hangs up without saying so.
    pub(crate) lose_stop_reply: Arc<AtomicBool>,
    /// The guest has shut down, and the VMM is about to go.
    pub(crate) ending: Arc<AtomicBool>,
    pub(crate) fail_quit: Arc<AtomicBool>,
    pub(crate) fail_eject: Arc<AtomicBool>,
    pub(crate) usb_devices: Arc<Mutex<Vec<String>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockVmmServer {
    pub(crate) fn start(path: PathBuf) -> Self {
        let listener = UnixListener::bind(&path).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let disconnects = Arc::new(AtomicUsize::new(0));
        let disconnects_t = disconnects.clone();
        let drop_replies = Arc::new(AtomicUsize::new(0));
        let drop_replies_t = drop_replies.clone();
        let paused_t = Arc::new(AtomicBool::new(false));
        let fail_stop = Arc::new(AtomicBool::new(false));
        let (lose_stop_reply, ending) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (lose_stop_reply_t, ending_t) = (lose_stop_reply.clone(), ending.clone());
        let fail_quit = Arc::new(AtomicBool::new(false));
        let fail_eject = Arc::new(AtomicBool::new(false));
        let usb_devices = Arc::new(Mutex::new(Vec::<String>::new()));

        let (stop_t, reqs_t, conns_t, fail_stop_t, fail_quit_t, fail_eject_t, usb_t) = (
            stop.clone(),
            requests.clone(),
            connections.clone(),
            fail_stop.clone(),
            fail_quit.clone(),
            fail_eject.clone(),
            usb_devices.clone(),
        );
        let handle = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop_t.load(Ordering::SeqCst) {
                    break;
                }
                conns_t.fetch_add(1, Ordering::SeqCst);
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        // ControlServer releases this client's held keys and buttons at EOF.
                        disconnects_t.fetch_add(1, Ordering::SeqCst);
                        break;
                    }
                    if line.trim().is_empty() {
                        continue;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    reqs_t.lock().unwrap().push(req.clone());
                    if drop_replies_t
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_ok()
                    {
                        break;
                    }
                    let reply = match req["op"].as_str() {
                        Some("status") => {
                            let is_paused = paused_t.load(Ordering::SeqCst);
                            json!({
                                "ok": true,
                                "running": !is_paused && !ending_t.load(Ordering::SeqCst),
                                "paused": is_paused,
                                "online_vcpus": 4,
                                "total_vcpus": 4,
                            })
                        }
                        Some("stop") => {
                            if fail_stop_t.load(Ordering::SeqCst) {
                                json!({"ok": false, "error": "vcpu barrier busy"})
                            } else {
                                paused_t.store(true, Ordering::SeqCst);
                                if lose_stop_reply_t.load(Ordering::SeqCst) {
                                    break;
                                }
                                json!({"ok": true})
                            }
                        }
                        Some("cont") => {
                            paused_t.store(false, Ordering::SeqCst);
                            json!({"ok": true})
                        }
                        Some("powerdown" | "reset") => json!({"ok": true}),
                        Some("quit") => {
                            if fail_quit_t.load(Ordering::SeqCst) {
                                json!({"ok": false, "error": "quit refused while busy"})
                            } else {
                                json!({"ok": true})
                            }
                        }
                        Some("send_key") => {
                            if req["qcode"].as_str().is_some() {
                                json!({"ok": true})
                            } else {
                                json!({"ok": false, "error": "missing 'qcode' field"})
                            }
                        }
                        Some("send_input") => {
                            if req["events"].is_array() {
                                json!({"ok": true})
                            } else {
                                json!({"ok": false, "error": "missing 'events' array"})
                            }
                        }
                        Some("blockstats") => json!({
                            "ok": true,
                            "hd_wr_bytes": 123_456,
                            "hd_rd_bytes": 654_321,
                            "cd_rd_bytes": 4096,
                        }),
                        Some("audio_mixer") => json!({
                            "ok": true,
                            "level": req["level"].as_u64().unwrap_or(40),
                            "muted": req["muted"].as_bool().unwrap_or(false),
                        }),
                        Some("vcpus") => json!({
                            "ok": true,
                            "vcpus": [{"index": 0, "thread_id": 9}, {"index": 1, "thread_id": 11}],
                        }),
                        Some("usb_list") => json!({"ok": true, "devices": *usb_t.lock().unwrap()}),
                        Some("usb_attach") => {
                            if let (Some(id), Some(_vid), Some(_pid)) = (
                                req["device_id"].as_str(),
                                req["vendor_id"].as_u64(),
                                req["product_id"].as_u64(),
                            ) {
                                usb_t.lock().unwrap().push(id.to_owned());
                                json!({"ok": true})
                            } else {
                                json!({"ok": false, "error": "invalid usb_attach"})
                            }
                        }
                        Some("usb_detach") => {
                            if let Some(id) = req["device_id"].as_str() {
                                usb_t.lock().unwrap().retain(|d| d != id);
                                json!({"ok": true})
                            } else {
                                json!({"ok": false, "error": "missing device_id"})
                            }
                        }
                        Some("disc_change" | "disc_eject") => {
                            if fail_eject_t.load(Ordering::SeqCst) {
                                json!({"ok": false, "error": "tray is locked"})
                            } else {
                                json!({"ok": true})
                            }
                        }
                        other => json!({"ok": false, "error": format!("unknown op: {other:?}")}),
                    };
                    if writeln!(writer, "{}", json_text::compact(&reply)).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            path,
            stop,
            requests,
            connections,
            disconnects,
            drop_replies,
            fail_stop,
            lose_stop_reply,
            ending,
            fail_quit,
            fail_eject,
            usb_devices,
            handle: Some(handle),
        }
    }

    pub(crate) fn recorded(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    pub(crate) fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

impl Drop for MockVmmServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.path);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
