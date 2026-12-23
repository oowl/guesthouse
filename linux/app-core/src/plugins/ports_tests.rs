use super::*;
use crate::testing::{Scratch, act_as_qemu, scratch_context};
use guesthouse_plugins_core::{Entry, Manifest, Source};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

fn run(id: &str, ports: &str, granted: bool) -> Runnable {
    let text = format!(
        "api = 1\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\nrun = \"external\"\n\
         capabilities = [\"guest-port\"]\n{ports}"
    );
    let manifest = Manifest::parse(&text).unwrap();
    Runnable {
        entry: Entry { source: Source::Yours, folder: PathBuf::from("/p").join(id), manifest },
        granted: if granted { vec![Capability::GuestPort] } else { Vec::new() },
        settings: BTreeMap::new(),
        folder_sha256: String::new(),
    }
}

fn tcp(name: &str, guest: u16) -> String {
    format!("[[guest_port]]\nname = \"{name}\"\nkind = \"tcp\"\nguest = {guest}\n")
}

fn serial(name: &str) -> String {
    format!("[[guest_port]]\nname = \"{name}\"\nkind = \"serial\"\n")
}

fn said(planned: &[PlannedPort]) -> Vec<String> {
    planned.iter().map(|planned| format!("{} {}", planned.plugin, planned.port.name)).collect()
}

#[test]
fn a_tcp_port_in_the_guest_goes_to_the_first_plugin_by_id_and_only_granted_ones_get_any() {
    let runs = [
        run("zebra", &format!("{}{}", tcp("bulk", 43241), serial("control")), true),
        run("alpha", &tcp("data", 43241), true),
        run("ungranted", &serial("control"), false),
    ];
    let planned = plan(&runs);
    assert_eq!(said(&planned), ["alpha data", "zebra control"]);
    let bulk = runs[0].entry.manifest.guest_port("bulk").unwrap();
    assert_eq!(
        left_out(&planned, "zebra", bulk),
        "TCP port 43241 in the guest is the plugin alpha's on this machine."
    );
}

#[test]
fn serial_ports_past_the_most_are_left_out_and_each_has_a_short_socket_of_its_own() {
    let many: Vec<Runnable> = (0..4)
        .map(|at| {
            run(&format!("plugin-{at}"), &(0..8).map(|n| serial(&format!("p{n}"))).collect::<String>(), true)
        })
        .collect();
    let planned = plan(&many);
    assert_eq!(planned.len(), SERIAL_PORTS_MOST);
    let last = many[3].entry.manifest.guest_port("p7").unwrap();
    assert!(left_out(&planned, "plugin-3", last).contains("30 serial ports"));
    let first = &planned[0];
    assert_eq!(first.chardev().len(), "plugin-".len() + HASH_DIGITS);
    assert_eq!(first.socket_file(), format!("{}.sock", first.chardev()));
    assert_ne!(first.chardev(), planned[1].chardev());
    assert_eq!(first.chardev(), plan(&many)[0].chardev(), "the same at every start");
}

fn machine(context: &Context) -> Machine {
    let machine = Machine::new("vm", "vm", "/disks/vm.qcow2", "/v");
    machine.save(context).unwrap();
    machine
}

#[test]
fn a_tcp_port_is_the_loopback_port_qemu_picked_and_a_missing_one_comes_with_the_next_start() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = machine(&context);
    assert_eq!(loopback_port(&context, &vm, 43241), Err(NO_ANSWER.to_owned()), "no QEMU");
    let _qemu = act_as_qemu(&context, &vm, None, &[(43241, 40999)]);
    assert_eq!(loopback_port(&context, &vm, 43241), Ok(40999));
    assert_eq!(loopback_port(&context, &vm, 43242), Err(NEXT_START.to_owned()));
}

#[test]
fn a_serial_port_is_a_connection_to_qemus_own_socket() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = machine(&context);
    let planned = plan(&[run("echo", &serial("control"), true)]).remove(0);
    let qemu = act_as_qemu(&context, &vm, None, &[]);
    assert_eq!(open_serial(&context, &vm, &planned).unwrap_err(), NEXT_START);
    qemu.add_chardev(&planned.chardev());
    // This test process is the machine's QEMU, so the socket it listens on is QEMU's.
    let listener = UnixListener::bind(context.run_folder(None).join(planned.socket_file())).unwrap();
    let fd = open_serial(&context, &vm, &planned).unwrap();
    let mut plugin = UnixStream::from(fd);
    plugin.write_all(b"ping").unwrap();
    drop(plugin);
    let mut heard = String::new();
    listener.accept().unwrap().0.read_to_string(&mut heard).unwrap();
    assert_eq!(heard, "ping");

    let mac = Machine { kind: crate::machine::Kind::Plain, opencore: "/m/opencore.qcow2".into(), ..vm };
    assert!(open_serial(&context, &mac, &planned).unwrap_err().contains("no serial ports"));
}

/// `guesthouse-vmm` listens on the port's socket itself, and has no monitor that would know of it.
#[test]
fn a_serial_port_of_a_native_machine_is_a_connection_to_its_vmms_socket() {
    use crate::vmm_control::{VMM_CONTROL_SOCKET, stand_in::MockVmmServer};
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let (vm, folder) = (machine(&context), context.run_folder(None));
    let planned = plan(&[run("echo", &serial("control"), true)]).remove(0);
    assert_eq!(open_serial(&context, &vm, &planned).unwrap_err(), NO_ANSWER, "no VMM");
    let _vmm = MockVmmServer::start(folder.join(VMM_CONTROL_SOCKET));
    let process = context.processes.join(std::process::id().to_string());
    std::fs::create_dir_all(&process).unwrap();
    std::fs::write(process.join("cmdline"), format!("guesthouse-vmm\0--disk\0{}\0", vm.disk)).unwrap();
    assert_eq!(open_serial(&context, &vm, &planned).unwrap_err(), NEXT_START);

    let elsewhere = scratch.path("elsewhere.sock");
    let _theirs = UnixListener::bind(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder.join(planned.socket_file())).unwrap();
    assert_eq!(open_serial(&context, &vm, &planned).unwrap_err(), NEXT_START, "a link is not the port");
    std::fs::remove_file(folder.join(planned.socket_file())).unwrap();

    let listener = UnixListener::bind(folder.join(planned.socket_file())).unwrap();
    let mut plugin = UnixStream::from(open_serial(&context, &vm, &planned).unwrap());
    plugin.write_all(b"ping").unwrap();
    drop(plugin);
    let mut heard = String::new();
    listener.accept().unwrap().0.read_to_string(&mut heard).unwrap();
    assert_eq!(heard, "ping");
}
