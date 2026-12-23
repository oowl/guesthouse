//! What the app still asks in QEMU's words, put into `guesthouse-vmm`'s own on `<run>/vmm.sock`, and
//! its answers put back into QEMU's, for [`crate::monitor::Monitor`].

use super::{
    MAX_LINE_BYTES, RpcError, STOP_TIMEOUT, VMM_CONTROL_SOCKET, VmmControlClient, VmmControlSession,
    parse_ok, parse_vcpu_threads,
};
use crate::monitor::Command as QmpCommand;
use crate::native_vmm::{NATIVE_FORWARDS_FILE, NativeForwardsNote};
use crate::network::Protocol;
use crate::own_socket;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::os::fd::BorrowedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// More names than a run folder has, unless its VMM has been taken over.
const MOST_RUN_FILES: usize = 1024;

impl VmmControlClient {
    fn exchange_qmp_with_peer(
        &self,
        request: &Value,
        read_timeout: Duration,
        transform: impl FnOnce(Value) -> Result<Value, RpcError>,
    ) -> Option<(u32, Value)> {
        let (pid, reply) = self.exchange_raw(request, read_timeout).ok()?;
        match parse_ok(reply).and_then(transform) {
            Ok(qmp) => Some((pid, qmp)),
            Err(RpcError::Refused(msg)) => Some((pid, qmp_error(&msg))),
            Err(_) => None,
        }
    }
}

/// Returns whether `socket` points directly at a `vmm.sock` control socket.
pub(crate) fn is_vmm_socket(socket: &Path) -> bool {
    socket.file_name() == Some(OsStr::new(VMM_CONTROL_SOCKET))
}

/// Returns `<parent>/vmm.sock` if `socket` is another socket name (e.g. `qmp.sock` or `watch.sock`)
/// in a run folder where `vmm.sock` is one too, and not a link to another run folder's.
pub(crate) fn existing_sibling_vmm_socket(socket: &Path) -> Option<PathBuf> {
    if is_vmm_socket(socket) {
        return own_socket::is_there(socket).then(|| socket.to_path_buf());
    }
    let sibling = socket.parent()?.join(VMM_CONTROL_SOCKET);
    own_socket::is_there(&sibling).then_some(sibling)
}

/// Reads `<run>/native-forwards.json` without following symlinks. `None` if there is none, as with QEMU.
pub(crate) fn read_native_forwards(run: &Path) -> Result<Option<NativeForwardsNote>, RpcError> {
    let path = run.join(NATIVE_FORWARDS_FILE);
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = match OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RpcError::Refused(format!("could not read {}: {err}", path.display())));
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(RpcError::Refused(format!("{} is not a regular file", path.display())));
    }
    if meta.len() > MAX_LINE_BYTES as u64 {
        return Err(RpcError::Refused(format!("{} exceeds {MAX_LINE_BYTES} bytes", path.display())));
    }
    let mut buf = Vec::new();
    file.take(MAX_LINE_BYTES as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > MAX_LINE_BYTES {
        return Err(RpcError::Refused(format!("{} exceeds {MAX_LINE_BYTES} bytes", path.display())));
    }
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|err| RpcError::Refused(format!("invalid {}: {err}", path.display())))
}

/// Formats the forwards beside `vmm.sock` as a QEMU `info usernet` compatible table parseable by
/// `guest_end::forwarded_port()`.
fn read_native_usernet_table(vmm_sock: &Path) -> Result<String, RpcError> {
    let mut table = format!(
        "{:<18} {:>2} {:>15} {:>5} {:>15} {:>5} RecvQ SendQ\n",
        "Protocol[State]", "FD", "Source Address", "Port", "Dest. Address", "Port"
    );
    let note = vmm_sock.parent().map(read_native_forwards).transpose()?.flatten();
    let Some(note) = note else { return Ok(table) };
    for (idx, fwd) in note.forwards.iter().enumerate() {
        if fwd.host_port == 0 || fwd.guest_port == 0 {
            continue;
        }
        let kind = match fwd.protocol {
            Protocol::Tcp => "TCP",
            Protocol::Udp => "UDP",
        };
        let fd = idx + 3;
        let proto = format!("{kind}[HOST_FORWARD]");
        let _ = writeln!(
            table,
            "{proto:>19} {fd:>3} {:>15} {:<5} {:>15} {:>5} {:>5} {:>5}",
            "127.0.0.1", fwd.host_port, "10.0.2.15", fwd.guest_port, 0, 0
        );
    }
    Ok(table)
}

/// The sockets in the run folder, by their names as QEMU's chardevs have them.
fn sockets_beside(vmm_sock: &Path) -> Result<Vec<Value>, RpcError> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(vmm_sock.parent().unwrap_or(Path::new("/")))?.take(MOST_RUN_FILES) {
        let name = entry?.file_name();
        if let Some(label) = name.to_str().and_then(|name| name.strip_suffix(".sock"))
            && own_socket::is_there(&vmm_sock.with_file_name(&name))
        {
            found.push(json!({"label": label}));
        }
    }
    Ok(found)
}

type InputSession = Mutex<Option<VmmControlSession>>;

/// A monitor can address several VM slots. Serialize input per socket without holding the
/// map lock while waiting for a VM to reply.
#[derive(Default)]
pub(crate) struct InputSessions {
    sockets: Mutex<BTreeMap<PathBuf, Arc<InputSession>>>,
}

impl InputSessions {
    pub(crate) const fn new() -> Self {
        Self { sockets: Mutex::new(BTreeMap::new()) }
    }

    fn send(&self, client: &VmmControlClient, request: &Value) -> Option<(u32, Value)> {
        let slot = self.sockets.lock().ok()?.entry(client.socket().to_owned()).or_default().clone();
        let mut cached = slot.lock().ok()?;
        // Only retry a disconnected cached stream, never a refusal or a timeout. Taking the
        // session first also discards it if a failed read leaves the reply framing uncertain.
        let retry = cached.is_some();
        let mut session = match cached.take() {
            Some(session) => session,
            None => client.open_session().ok()?,
        };
        let reply = match session.exchange(request) {
            Err(err) if retry && err.hung_up() => {
                session = client.open_session().ok()?;
                session.exchange(request).ok()?
            }
            result => result.ok()?,
        };
        let pid = session.peer_pid();
        *cached = Some(session);
        match parse_ok(reply) {
            Ok(_) => Some((pid, json!({"return": {}}))),
            Err(RpcError::Refused(msg)) => Some((pid, qmp_error(&msg))),
            Err(_) => None,
        }
    }
}

/// Listener probes must authenticate a fresh connection, even if a monitor has held input.
pub(crate) fn ask_qmp_with_listener(socket: &Path, command: &QmpCommand) -> Option<(u32, Value)> {
    ask_qmp(socket, command, &InputSessions::new())
}

/// Translate QMP onto `vmm.sock`, preserving explicit refusals and the verified peer PID. What
/// [`crate::vm_control::VmmControl`] asks for is not here, and gets no answer.
pub(crate) fn ask_qmp(socket: &Path, command: &QmpCommand, input: &InputSessions) -> Option<(u32, Value)> {
    let client = VmmControlClient::new(socket);
    match command.name.as_str() {
        // The numbers are the VMM's own, in its own PID namespace if it has one, as QEMU's are. Whoever
        // asks finds this PC's in `/proc` (`vcpu_pin::host_threads`).
        "query-cpus-fast" => {
            client.exchange_qmp_with_peer(&json!({"op": "vcpus"}), client.timeout, |reply| {
                let cpus: Vec<Value> = parse_vcpu_threads(&reply)?
                    .iter()
                    .enumerate()
                    .map(|(index, thread)| json!({"cpu-index": index, "thread-id": thread}))
                    .collect();
                Ok(json!({"return": cpus}))
            })
        }
        "screendump" => {
            let (pid, _) = client.exchange_raw(&json!({"op": "status"}), client.timeout).ok()?;
            let file = command.arguments.get("filename").and_then(Value::as_str).map(Path::new);
            // QEMU's other formats and heads have no user here.
            let done = match (file, command.arguments.as_object().map_or(0, |given| given.len())) {
                (Some(file), 1) if file.is_absolute() => {
                    let run = socket.parent().unwrap_or(Path::new("/"));
                    crate::native_screendump::write(run, file)
                }
                _ => Err("a native screendump takes an absolute filename and nothing else".to_owned()),
            };
            Some((pid, done.map_or_else(|why| qmp_error(&why), |()| json!({"return": {}}))))
        }
        "human-monitor-command"
            if command.arguments.get("command-line").and_then(Value::as_str).map(str::trim)
                == Some("info usernet") =>
        {
            // Authenticate the live `vmm.sock` listener via `SO_PEERCRED` + `status` first, then
            // render `<run>/native-forwards.json` in QEMU `info usernet` format.
            client.exchange_qmp_with_peer(&json!({"op": "status"}), client.timeout, |_| {
                let table = read_native_usernet_table(socket)?;
                Ok(json!({"return": table}))
            })
        }
        // Only the serial ports of a run have a use for it. The VMM made their sockets when it started and
        // takes them with it, and whoever connects to one checks that the VMM is the one that listens.
        "query-chardev" => client.exchange_qmp_with_peer(&json!({"op": "status"}), client.timeout, |_| {
            Ok(json!({"return": sockets_beside(socket)?}))
        }),
        "input-send-event" => {
            let events = translate_qmp_input_events(&command.arguments)?;
            input.send(&client, &json!({"op": "send_input", "events": events}))
        }
        "qom-list"
            if command.arguments.get("path").and_then(Value::as_str) == Some("/machine/peripheral") =>
        {
            client.exchange_qmp_with_peer(&json!({"op": "usb_list"}), client.timeout, |reply| {
                let items: Vec<Value> = reply["devices"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(|id| json!({"name": qmp_usb_id(id), "type": "child<usb-host>"}))
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(json!({"return": items}))
            })
        }
        "device_add" if command.arguments.get("driver").and_then(Value::as_str) == Some("usb-host") => {
            let device_id = native_usb_id(&command.arguments)?;
            let (vendor_id, product_id) = resolve_usb_ids(&command.arguments, None)?;
            let req = json!({
                "op": "usb_attach",
                "device_id": device_id,
                "vendor_id": vendor_id,
                "product_id": product_id,
            });
            client
                .exchange_qmp_with_peer(&req, client.timeout.max(STOP_TIMEOUT), |_| Ok(json!({"return": {}})))
        }
        "device_del" => {
            let device_id = native_usb_id(&command.arguments)?;
            client.exchange_qmp_with_peer(
                &json!({"op": "usb_detach", "device_id": device_id}),
                client.timeout.max(STOP_TIMEOUT),
                |_| Ok(json!({"return": {}})),
            )
        }
        _ => None,
    }
}

/// Handles `Monitor::ask_handing` when targeting a native `<run>/vmm.sock` control socket.
///
/// Native USB attach sequences (`[add-fd, device_add(driver="usb-host"), remove-fd]` or standalone
/// `device_add(driver="usb-host")`) are translated cleanly to [`VmmControlClient::usb_attach`].
/// Any other QMP FD-handover sequence returns an explicit QMP error rather than silently
/// discarding the handed file descriptor.
pub(crate) fn ask_qmp_handing(socket: &Path, file: BorrowedFd<'_>, commands: &[QmpCommand]) -> Vec<Value> {
    if commands.is_empty() {
        return Vec::new();
    }
    let client = VmmControlClient::new(socket);

    // Match the 3-command `[add-fd, device_add(driver="usb-host"), remove-fd]` sequence used by `usb.rs`.
    if commands.len() == 3
        && commands[0].name == "add-fd"
        && commands[1].name == "device_add"
        && commands[1].arguments.get("driver").and_then(Value::as_str) == Some("usb-host")
        && commands[2].name == "remove-fd"
    {
        return match handle_usb_attach_handing(&client, &commands[1].arguments, file) {
            Ok(()) => vec![json!({"return": {}}), json!({"return": {}}), json!({"return": {}})],
            Err(desc) => vec![json!({"return": {}}), qmp_error(&desc)],
        };
    }

    // Also accept a single `device_add(driver="usb-host")` command directly.
    if commands.len() == 1
        && commands[0].name == "device_add"
        && commands[0].arguments.get("driver").and_then(Value::as_str) == Some("usb-host")
    {
        return match handle_usb_attach_handing(&client, &commands[0].arguments, file) {
            Ok(()) => vec![json!({"return": {}})],
            Err(desc) => vec![qmp_error(&desc)],
        };
    }

    vec![qmp_error(&format!(
        "QMP file-descriptor handover ('{}') is not supported on native guesthouse-vmm vmm.sock.",
        commands[0].name
    ))]
}

fn handle_usb_attach_handing(
    client: &VmmControlClient,
    arguments: &Value,
    file: BorrowedFd<'_>,
) -> Result<(), String> {
    let device_id = native_usb_id(arguments)
        .ok_or_else(|| "device_add usb-host is missing a device address".to_owned())?;
    let (vendor_id, product_id) = resolve_usb_ids(arguments, Some(file)).ok_or_else(|| {
        "could not resolve USB vendor_id/product_id for native guesthouse-vmm usb_attach".to_owned()
    })?;
    client.usb_attach(&device_id, vendor_id, product_id).map_err(|err| err.to_string())
}

fn usb_host_address(arguments: &Value) -> Option<(u32, u32)> {
    let bus = u32::try_from(arguments.get("hostbus")?.as_u64()?).ok()?;
    let addr = u32::try_from(arguments.get("hostaddr")?.as_u64()?).ok()?;
    ((1..=255).contains(&bus) && (1..=127).contains(&addr)).then_some((bus, addr))
}

/// usbfs opens `bus:addr`. QMP's `device_del` only supplies the name from `UsbDevice::qemu_id`.
fn native_usb_id(arguments: &Value) -> Option<String> {
    if arguments.get("hostbus").is_some() || arguments.get("hostaddr").is_some() {
        let (bus, addr) = usb_host_address(arguments)?;
        return Some(format!("{bus}:{addr}"));
    }
    let id = arguments.get("id")?.as_str()?;
    Some(match id.strip_prefix("usb-").and_then(|pair| pair.split_once('-')) {
        Some((bus, addr)) => format!("{bus}:{addr}"),
        None => id.to_owned(),
    })
}

fn qmp_usb_id(id: &str) -> String {
    match id.split_once(':') {
        Some((bus, addr)) => format!("usb-{bus}-{addr}"),
        None => id.to_owned(),
    }
}

fn parse_u16_json(val: Option<&Value>) -> Option<u16> {
    let val = val?;
    if let Some(n) = val.as_u64() {
        return u16::try_from(n).ok();
    }
    let s = val.as_str()?.trim();
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    u16::from_str_radix(hex, 16).ok()
}

fn read_usb_descriptor_ids(file: BorrowedFd<'_>) -> Option<(u16, u16)> {
    // USB 2.0/3.0 device descriptor header is 18 bytes: bLength >= 18, bDescriptorType == 0x01,
    // idVendor at [8..10] LE, idProduct at [10..12] LE.
    let mut desc = [0u8; 18];
    let n = rustix::io::pread(file, &mut desc, 0).ok()?;
    if n < 18 || desc[0] < 18 || desc[1] != 0x01 {
        return None;
    }
    let vendor_id = u16::from_le_bytes([desc[8], desc[9]]);
    let product_id = u16::from_le_bytes([desc[10], desc[11]]);
    (vendor_id != 0).then_some((vendor_id, product_id))
}

fn lookup_sysfs_usb_ids(bus: u32, addr: u32) -> Option<(u16, u16)> {
    let root = Path::new("/sys/bus/usb/devices");
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().contains(':') {
            continue;
        }
        let dir = entry.path();
        let read = |field: &str| std::fs::read_to_string(dir.join(field)).ok();
        let entry_bus = read("busnum").and_then(|s| s.trim().parse::<u32>().ok());
        let entry_addr = read("devnum").and_then(|s| s.trim().parse::<u32>().ok());
        if entry_bus == Some(bus) && entry_addr == Some(addr) {
            let vid = read("idVendor").and_then(|s| u16::from_str_radix(s.trim(), 16).ok())?;
            let pid = read("idProduct").and_then(|s| u16::from_str_radix(s.trim(), 16).ok())?;
            return Some((vid, pid));
        }
    }
    None
}

fn resolve_usb_ids(arguments: &Value, file: Option<BorrowedFd<'_>>) -> Option<(u16, u16)> {
    let explicit_vid = parse_u16_json(arguments.get("vendor_id").or_else(|| arguments.get("vendorid")));
    let explicit_pid = parse_u16_json(arguments.get("product_id").or_else(|| arguments.get("productid")));
    if let (Some(vid), Some(pid)) = (explicit_vid, explicit_pid) {
        return Some((vid, pid));
    }
    if let Some(fd) = file
        && let Some(ids) = read_usb_descriptor_ids(fd)
    {
        return Some(ids);
    }
    let (bus, addr) = usb_host_address(arguments)?;
    lookup_sysfs_usb_ids(bus, addr)
}

fn qmp_error(desc: &str) -> Value {
    json!({"error": {"class": "GenericError", "desc": desc}})
}

/// Translates a QEMU QMP `"number"` XT Set 1 scancode (including extended `0x80 | code` keys as
/// emitted by [`crate::input::Guest::key`]) into a Linux evdev `KEY_*` keycode.
pub(crate) fn xt_number_to_evdev(number: u64) -> Option<u16> {
    match number {
        1..=0x7F => Some(number as u16),
        0x9C => Some(96),  // KEY_KPENTER
        0x9D => Some(97),  // KEY_RIGHTCTRL
        0xA0 => Some(113), // KEY_MUTE
        0xAE => Some(114), // KEY_VOLUMEDOWN
        0xB0 => Some(115), // KEY_VOLUMEUP
        0xB5 => Some(98),  // KEY_KPSLASH
        0xB7 => Some(99),  // KEY_SYSRQ
        0xB8 => Some(100), // KEY_RIGHTALT
        0xC5 => Some(119), // KEY_PAUSE
        0xC7 => Some(102), // KEY_HOME
        0xC8 => Some(103), // KEY_UP
        0xC9 => Some(104), // KEY_PAGEUP
        0xCB => Some(105), // KEY_LEFT
        0xCD => Some(106), // KEY_RIGHT
        0xCF => Some(107), // KEY_END
        0xD0 => Some(108), // KEY_DOWN
        0xD1 => Some(109), // KEY_PAGEDOWN
        0xD2 => Some(110), // KEY_INSERT
        0xD3 => Some(111), // KEY_DELETE
        0xDB => Some(125), // KEY_LEFTMETA
        0xDC => Some(126), // KEY_RIGHTMETA
        0xDD => Some(127), // KEY_COMPOSE
        0xDE => Some(116), // KEY_POWER
        _ => None,
    }
}

fn translate_qmp_input_events(arguments: &Value) -> Option<Vec<Value>> {
    let items = arguments.get("events")?.as_array()?;
    let mut out = Vec::with_capacity(items.len() + 1);
    for item in items {
        let kind = item.get("type")?.as_str()?;
        let data = item.get("data")?;
        match kind {
            "key" => {
                let down = data.get("down")?.as_bool()?;
                let key = data.get("key")?;
                match key.get("type")?.as_str()? {
                    "qcode" => {
                        let qcode = key.get("data")?.as_str()?;
                        out.push(json!({"kind": "key", "qcode": qcode, "down": down}));
                    }
                    "number" => {
                        let raw = key.get("data")?.as_u64()?;
                        let code = xt_number_to_evdev(raw)?;
                        out.push(json!({"kind": "key", "code": code, "down": down}));
                    }
                    _ => return None,
                }
            }
            "btn" => {
                let button = data.get("button")?.as_str()?;
                let down = data.get("down")?.as_bool()?;
                out.push(json!({"kind": "btn", "button": button, "down": down}));
            }
            "rel" => {
                let axis = data.get("axis")?.as_str()?;
                let value = data.get("value")?.as_i64()?;
                out.push(json!({"kind": "rel", "axis": axis, "value": value}));
            }
            "abs" => {
                let axis = data.get("axis")?.as_str()?;
                let value = data.get("value")?.as_i64()?;
                out.push(json!({"kind": "abs", "axis": axis, "value": value}));
            }
            _ => return None,
        }
    }
    if !out.is_empty() {
        out.push(json!({"kind": "sync"}));
    }
    Some(out)
}

#[cfg(test)]
mod tests;
