use super::stand_in::MockVmmServer;
use super::*;
use crate::testing::Scratch;
use std::io::BufRead;
use std::os::unix::net::UnixListener;
use std::thread;

#[test]
fn oversize_reply_line_above_64_kib_is_rejected() {
    let scratch = Scratch::new();
    let sock = scratch.path("oversize.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req = String::new();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let _ = reader.read_line(&mut req);
        let huge = format!("{{\"ok\":true,\"pad\":\"{}\"}}\n", "x".repeat(MAX_LINE_BYTES + 128));
        let _ = stream.write_all(huge.as_bytes());
    });
    let err = VmmControlClient::new(&sock).status().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    let _ = server.join();
}

#[test]
fn persistent_session_reuses_single_connection_across_sequential_send_input() {
    let scratch = Scratch::new();
    let sock = scratch.path(VMM_CONTROL_SOCKET);
    let server = MockVmmServer::start(sock.clone());
    let client = VmmControlClient::new(&sock);

    let mut session = client.open_session().unwrap();
    assert_eq!(session.peer_pid(), std::process::id());
    assert_eq!(session.status().unwrap().qmp_status(), "running");
    session.send_input(&[json!({"kind": "key", "code": 42, "down": true}), json!({"kind": "sync"})]).unwrap();
    session.send_input(&[json!({"kind": "key", "code": 30, "down": true}), json!({"kind": "sync"})]).unwrap();
    session
        .send_input(&[json!({"kind": "key", "code": 30, "down": false}), json!({"kind": "sync"})])
        .unwrap();
    session
        .send_input(&[json!({"kind": "key", "code": 42, "down": false}), json!({"kind": "sync"})])
        .unwrap();
    drop(session);

    assert_eq!(server.connection_count(), 1, "held keys must stay on one persistent UnixStream");
    assert_eq!(server.recorded().len(), 5);
}

fn another_user() -> Uid {
    Uid::from_raw(geteuid().as_raw().wrapping_add(1))
}

#[test]
fn a_vmm_of_another_user_and_the_next_vm_in_the_slot_are_told_nothing() {
    let scratch = Scratch::new();
    let sock = scratch.path(VMM_CONTROL_SOCKET);
    let server = MockVmmServer::start(sock.clone());
    let client = || VmmControlClient::new(&sock);

    let foreign = client().of_user(another_user()).status().unwrap_err();
    assert_eq!(foreign.kind(), ErrorKind::PermissionDenied);
    let later = client().answered_before_by(std::process::id() + 1).status().unwrap_err();
    assert_eq!(later.kind(), ErrorKind::NotConnected);
    assert!(server.recorded().is_empty());

    let mine = client();
    mine.status().unwrap();
    mine.status().unwrap();
    assert_eq!(mine.peer.get(), Some(&std::process::id()));
}

#[test]
fn a_link_to_another_slots_socket_is_not_followed() {
    let scratch = Scratch::new();
    let other = MockVmmServer::start(scratch.path("other.sock"));
    let sock = scratch.path(VMM_CONTROL_SOCKET);
    std::os::unix::fs::symlink(&other.path, &sock).unwrap();
    let refused = VmmControlClient::new(&sock).status().unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
    assert_eq!(other.connection_count(), 0);
}

#[test]
fn an_answer_that_keeps_trickling_in_is_given_up_on_at_its_time() {
    let scratch = Scratch::new();
    let sock = scratch.path(VMM_CONTROL_SOCKET);
    let listener = UnixListener::bind(&sock).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        while stream.write_all(b" ").is_ok() {
            thread::sleep(Duration::from_millis(20));
        }
    });
    let asked = Instant::now();
    let late = VmmControlClient::with_timeout(&sock, Duration::from_millis(200)).status().unwrap_err();
    assert_eq!(late.kind(), ErrorKind::TimedOut);
    // Far more than it needs, and far less than 64 KiB take at that pace.
    assert!(asked.elapsed() < Duration::from_secs(20));
    server.join().unwrap();
}
