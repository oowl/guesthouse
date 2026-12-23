use super::*;
use crate::monitor::{Command as Qmp, MAIN_SOCKET, Monitor, QmpMonitor, WATCH_SOCKET, failed};
use crate::native_vmm::NativeForward;
use crate::testing::Scratch;
use crate::vmm_control::stand_in::MockVmmServer;
use std::os::fd::AsFd;
use std::sync::atomic::Ordering;

#[test]
fn what_the_trait_asks_for_has_no_second_way_through_the_monitor() {
    let scratch = Scratch::new();
    let server = MockVmmServer::start(scratch.path(VMM_CONTROL_SOCKET));
    let monitor = QmpMonitor;
    for name in
        ["query-status", "stop", "cont", "system_powerdown", "system_reset", "quit", "send-key", "eject"]
    {
        assert_eq!(monitor.ask(&scratch.path(MAIN_SOCKET), &Qmp::bare(name)), None, "{name}");
    }
    assert!(server.recorded().is_empty());
}

#[test]
fn query_cpus_fast_names_each_vcpu_s_thread_as_qemu_does_and_a_partial_answer_is_none() {
    let scratch = Scratch::new();
    let _server = MockVmmServer::start(scratch.path(VMM_CONTROL_SOCKET));
    let monitor = QmpMonitor;
    let answer = monitor.ask(&scratch.path(MAIN_SOCKET), &Qmp::bare("query-cpus-fast")).unwrap();
    // As the VMM knows them, which is what is looked up in `/proc` for the numbers this PC has.
    let threads = BTreeMap::from([(2, 4100), (9, 4107), (11, 4109)]);
    assert_eq!(crate::vcpu_pin::vcpu_threads(&answer, &threads), [(0, 4107), (1, 4109)]);

    for bad in [
        json!({"ok": true}),
        json!({"ok": true, "vcpus": []}),
        json!({"ok": true, "vcpus": [{"index": 1, "thread_id": 9}]}),
        json!({"ok": true, "vcpus": [{"index": 0, "thread_id": 0}]}),
        json!({"ok": true, "vcpus": [{"index": 0, "thread_id": 9}, {"index": 1}]}),
        json!({"ok": true, "vcpus": [{"index": 0, "thread_id": -1}]}),
    ] {
        assert!(parse_vcpu_threads(&bad).is_err(), "{bad}");
    }
}

#[test]
fn screendump_writes_the_picture_from_the_frame_socket_and_refuses_what_it_cannot_do() {
    use crate::native_screendump::tests::{SMALL_PPM, screen, small_picture};
    let scratch = Scratch::new();
    let _server = MockVmmServer::start(scratch.path(VMM_CONTROL_SOCKET));
    let file = scratch.path("dump.ppm");
    let monitor = QmpMonitor;
    let ask = |arguments: Value| {
        monitor.ask(&scratch.path(MAIN_SOCKET), &Qmp::new("screendump", arguments)).unwrap()
    };
    let without = ask(json!({"filename": &file}));
    assert_eq!(without["error"]["class"], "GenericError");
    assert!(without["error"]["desc"].as_str().unwrap().contains("no surface"), "{without}");
    assert!(!file.exists());

    let (bytes, descriptor) = small_picture();
    let showing = screen(scratch.root(), bytes, 32, Some(descriptor));
    assert_eq!(ask(json!({"filename": &file})), json!({"return": {}}));
    assert_eq!(std::fs::read(&file).unwrap(), SMALL_PPM);
    showing.join().unwrap();

    for refused in [json!({}), json!({"filename": "dump.ppm"}), json!({"filename": &file, "format": "png"})] {
        assert!(ask(refused.clone()).get("error").is_some(), "{refused}");
    }
}

#[test]
fn monitor_keeps_button_down_through_motion_until_button_up() {
    let scratch = Scratch::new();
    let sock = scratch.path(VMM_CONTROL_SOCKET);
    let server = MockVmmServer::start(sock.clone());
    let monitor = QmpMonitor;
    let button = |down| json!({"type": "btn", "data": {"button": "left", "down": down}});
    let motion = json!({"type": "rel", "data": {"axis": "x", "value": 12}});

    for (path, event) in [
        (scratch.path(MAIN_SOCKET), button(true)),
        (sock, motion),
        (scratch.path(WATCH_SOCKET), button(false)),
    ] {
        let command = Qmp::new("input-send-event", json!({"events": [event]}));
        assert!(!failed(&monitor.ask(&path, &command)));
    }

    assert_eq!(server.connection_count(), 1);
    assert_eq!(server.disconnects.load(Ordering::SeqCst), 0);
    let input = |event: Value| json!({"op": "send_input", "events": [event, {"kind": "sync"}]});
    assert_eq!(
        server.recorded(),
        [
            input(json!({"kind": "btn", "button": "left", "down": true})),
            input(json!({"kind": "rel", "axis": "x", "value": 12})),
            input(json!({"kind": "btn", "button": "left", "down": false})),
        ]
    );
}

#[test]
fn monitor_retries_a_disconnected_input_session_only_once() {
    let scratch = Scratch::new();
    let sock = scratch.path(VMM_CONTROL_SOCKET);
    let server = MockVmmServer::start(sock.clone());
    let monitor = QmpMonitor;
    let motion =
        Qmp::new("input-send-event", json!({"events": [{"type": "rel", "data": {"axis": "x", "value": 5}}]}));
    assert!(!failed(&monitor.ask(&sock, &motion)));

    // EOF while reading from the cached connection. Replay once and keep the new session.
    server.drop_replies.store(1, Ordering::SeqCst);
    assert!(!failed(&monitor.ask(&sock, &motion)));
    assert_eq!(server.connection_count(), 2);
    assert_eq!(server.recorded().len(), 3);

    // If the replacement fails too, return the transport failure to the caller.
    server.drop_replies.store(2, Ordering::SeqCst);
    assert_eq!(monitor.ask(&sock, &motion), None);
    assert_eq!(server.connection_count(), 3);
    assert_eq!(server.recorded().len(), 5);
}

#[test]
fn monitor_keeps_input_sessions_separate_across_vm_slots() {
    let first = Scratch::new();
    let second = Scratch::new();
    let a = MockVmmServer::start(first.path(VMM_CONTROL_SOCKET));
    let b = MockVmmServer::start(second.path(VMM_CONTROL_SOCKET));
    let monitor = QmpMonitor;
    let key = |down| {
        Qmp::new(
            "input-send-event",
            json!({"events": [{"type": "key", "data": {"key": {"type": "number", "data": 42}, "down": down}}]}),
        )
    };
    assert!(!failed(&monitor.ask(&a.path, &key(true))));
    assert!(!failed(&monitor.ask(&b.path, &key(true))));
    assert!(!failed(&monitor.ask(&a.path, &key(false))));
    assert!(!failed(&monitor.ask(&b.path, &key(false))));
    assert_eq!(b.connection_count(), 1);
    assert_eq!(b.disconnects.load(Ordering::SeqCst), 0);
    assert_eq!(b.recorded().len(), 2);
    assert_eq!(a.recorded().len(), 2);
}

#[test]
fn xt_set1_number_scancodes_translate_to_evdev_keycodes() {
    assert_eq!(xt_number_to_evdev(0), None);
    assert_eq!(xt_number_to_evdev(30), Some(30)); // A
    assert_eq!(xt_number_to_evdev(0x9C), Some(96)); // KP_ENTER
    assert_eq!(xt_number_to_evdev(0x9D), Some(97)); // RIGHTCTRL
    assert_eq!(xt_number_to_evdev(0xC8), Some(103)); // UP
    assert_eq!(xt_number_to_evdev(0xCB), Some(105)); // LEFT
    assert_eq!(xt_number_to_evdev(0xCD), Some(106)); // RIGHT
    assert_eq!(xt_number_to_evdev(0xD0), Some(108)); // DOWN
    assert_eq!(xt_number_to_evdev(0xD3), Some(111)); // DELETE
    assert_eq!(xt_number_to_evdev(0xDB), Some(125)); // LEFTMETA
    assert_eq!(xt_number_to_evdev(0xFF), None);
    assert_eq!(xt_number_to_evdev(0x100), None);

    let translated = translate_qmp_input_events(&json!({
        "events": [
            {"type": "key", "data": {"key": {"type": "number", "data": 0xC8}, "down": true}},
            {"type": "key", "data": {"key": {"type": "number", "data": 30}, "down": false}}
        ]
    }))
    .unwrap();
    assert_eq!(
        translated,
        vec![
            json!({"kind": "key", "code": 103, "down": true}),
            json!({"kind": "key", "code": 30, "down": false}),
            json!({"kind": "sync"}),
        ]
    );
    // Unknown extended XT code must fail translation rather than forward raw XT value.
    assert!(
        translate_qmp_input_events(&json!({
            "events": [{"type": "key", "data": {"key": {"type": "number", "data": 0xFE}, "down": true}}]
        }))
        .is_none()
    );
}

#[test]
fn info_usernet_reads_native_forwards_json_and_refuses_symlinks() {
    let scratch = Scratch::new();
    let run = scratch.path("run-fwds");
    std::fs::create_dir_all(&run).unwrap();
    let sock = run.join(VMM_CONTROL_SOCKET);
    let _server = MockVmmServer::start(sock.clone());

    let note = NativeForwardsNote {
        net_helper_pid: Some(1234),
        net_helper_start_time: Some(5678),
        forwards: vec![
            NativeForward { protocol: Protocol::Tcp, host_port: 41234, guest_port: 8765 },
            NativeForward { protocol: Protocol::Udp, host_port: 51234, guest_port: 7791 },
        ],
    };
    let fwds_path = run.join(NATIVE_FORWARDS_FILE);
    std::fs::write(&fwds_path, serde_json::to_vec(&note).unwrap()).unwrap();

    let cmd = Qmp::new("human-monitor-command", json!({"command-line": "info usernet"}));
    let (pid, reply) = ask_qmp_with_listener(&sock, &cmd).unwrap();
    assert_eq!(pid, std::process::id());
    let table = reply["return"].as_str().unwrap();
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(
        lines,
        [
            "Protocol[State]    FD  Source Address  Port   Dest. Address  Port RecvQ SendQ",
            "  TCP[HOST_FORWARD]   3       127.0.0.1 41234       10.0.2.15  8765     0     0",
            "  UDP[HOST_FORWARD]   4       127.0.0.1 51234       10.0.2.15  7791     0     0",
        ],
        "{table}"
    );

    // Symlink in `<run>/native-forwards.json` must be rejected via `O_NOFOLLOW`.
    let elsewhere = scratch.write("elsewhere.json", serde_json::to_vec(&note).unwrap());
    std::fs::remove_file(&fwds_path).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &fwds_path).unwrap();
    let (_, refused) = ask_qmp_with_listener(&sock, &cmd).unwrap();
    assert!(failed(&Some(refused)), "symlink native-forwards.json must fail closed");
}

#[test]
fn native_usb_device_add_uses_host_address_instead_of_qmp_id() {
    let scratch = Scratch::new();
    let sock = scratch.path(VMM_CONTROL_SOCKET);
    let server = MockVmmServer::start(sock.clone());
    let attach = Qmp::new(
        "device_add",
        json!({
            "driver": "usb-host", "id": "custom-name", "hostbus": 2, "hostaddr": 9,
            "vendorid": 0x1234, "productid": 0x5678,
        }),
    );
    assert!(!failed(&QmpMonitor::default().ask(&sock, &attach)));
    assert_eq!(
        server.recorded(),
        [json!({"op": "usb_attach", "device_id": "2:9", "vendor_id": 0x1234, "product_id": 0x5678})]
    );
}

#[test]
fn native_usb_handing_wires_attach_detach_list_and_rejects_unsupported_fd_handover() {
    let scratch = Scratch::new();
    let run = scratch.path("run-usb");
    std::fs::create_dir_all(&run).unwrap();
    let sock = run.join(VMM_CONTROL_SOCKET);
    let server = MockVmmServer::start(sock.clone());
    let qmp_path = run.join(MAIN_SOCKET);
    let monitor = QmpMonitor;

    // Synthetic 18-byte USB device descriptor (VID=0x1234, PID=0x5678).
    let mut desc = [0u8; 18];
    desc[0] = 18;
    desc[1] = 0x01;
    desc[8..10].copy_from_slice(&0x1234u16.to_le_bytes());
    desc[10..12].copy_from_slice(&0x5678u16.to_le_bytes());
    let dev_node = scratch.write("usb-node", desc);
    let file = std::fs::File::open(&dev_node).unwrap();

    let attach_cmds = [
        Qmp::new("add-fd", json!({"fdset-id": 2009})),
        Qmp::new(
            "device_add",
            json!({"driver": "usb-host", "id": "usb-2-9", "bus": "xhci.0", "hostbus": 2, "hostaddr": 9}),
        ),
        Qmp::new("remove-fd", json!({"fdset-id": 2009})),
    ];
    let answers = monitor.ask_handing(&qmp_path, file.as_fd(), &attach_cmds);
    assert_eq!(answers.len(), 3);
    assert!(!failed(&answers.get(1).cloned()), "{answers:?}");
    assert!(server.recorded().iter().any(|r| {
        r == &json!({
            "op": "usb_attach",
            "device_id": "2:9",
            "vendor_id": 0x1234,
            "product_id": 0x5678,
        })
    }));

    // `qom-list` returns the attached native USB device in QMP format.
    let listed =
        monitor.ask(&qmp_path, &Qmp::new("qom-list", json!({"path": "/machine/peripheral"}))).unwrap();
    assert_eq!(listed["return"], json!([{"name": "usb-2-9", "type": "child<usb-host>"}]));

    // `device_del` translates to `usb_detach`.
    let detached = monitor.ask(&qmp_path, &Qmp::new("device_del", json!({"id": "usb-2-9"}))).unwrap();
    assert!(!failed(&Some(detached)));
    assert_eq!(server.recorded().last(), Some(&json!({"op": "usb_detach", "device_id": "2:9"})));
    assert!(server.usb_devices.lock().unwrap().is_empty());

    // Unsupported FD-handover commands return an explicit QMP error instead of silently dropping the FD.
    let unsupported = [Qmp::bare("add-fd"), Qmp::new("blockdev-add", json!({"driver": "raw"}))];
    let err_answers = monitor.ask_handing(&qmp_path, file.as_fd(), &unsupported);
    assert_eq!(err_answers.len(), 1);
    assert!(failed(&err_answers.first().cloned()));
    assert!(err_answers[0]["error"]["desc"].as_str().unwrap().contains("not supported"), "{err_answers:?}");
}
