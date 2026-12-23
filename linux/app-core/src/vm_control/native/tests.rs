use super::*;
use crate::monitor::tests::receive;
use crate::testing::Scratch;
use crate::vmm_control::VMM_CONTROL_SOCKET;
use crate::vmm_control::stand_in::MockVmmServer;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::process::{Uid, geteuid};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};

fn vm(scratch: &Scratch) -> NativeControl {
    NativeControl::new(scratch.path(VMM_CONTROL_SOCKET))
}

/// A VMM that takes one request, and then ends with these last words.
fn last_words(scratch: &Scratch, words: &'static [u8]) -> JoinHandle<()> {
    let listener = UnixListener::bind(scratch.path(VMM_CONTROL_SOCKET)).unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        BufReader::new(stream.try_clone().unwrap()).read_line(&mut String::new()).unwrap();
        // As the kernel closes what a process had, the listener was opened first.
        drop(listener);
        stream.write_all(words).unwrap();
    })
}

#[test]
fn each_question_is_one_of_the_vmms_own() {
    let scratch = Scratch::new();
    let server = MockVmmServer::start(scratch.path(VMM_CONTROL_SOCKET));
    let vm = vm(&scratch);
    vm.ping().unwrap();
    assert_eq!(vm.is_running().unwrap(), Some(true));
    assert!(matches!(vm.stop(), Ok(Stop::Held)));
    assert_eq!(vm.is_running().unwrap(), Some(false));
    vm.cont().unwrap();
    vm.powerdown().unwrap();
    vm.reset().unwrap();
    vm.send_key("spc").unwrap();
    assert_eq!(vm.bytes_written().unwrap(), Some(123_456));
    assert_eq!(vm.disc_bytes_read().unwrap(), Some(4096));
    assert_eq!(vm.audio_mixer(None), Ok(Output::Mixer { level: 40, muted: false }));
    assert_eq!(vm.audio_mixer(Some((70, true))), Ok(Output::Mixer { level: 70, muted: true }));
    vm.change_disc(None, true).unwrap();
    vm.change_disc(None, false).unwrap();
    vm.ask_guest_to_eject().unwrap();
    vm.quit().unwrap();
    assert_eq!(
        server.recorded(),
        [
            json!({"op": "status"}),
            json!({"op": "status"}),
            json!({"op": "stop"}),
            json!({"op": "status"}),
            json!({"op": "cont"}),
            json!({"op": "powerdown"}),
            json!({"op": "reset"}),
            json!({"op": "send_key", "qcode": "spc"}),
            json!({"op": "blockstats"}),
            json!({"op": "blockstats"}),
            json!({"op": "audio_mixer"}),
            json!({"op": "audio_mixer", "level": 70, "muted": true}),
            json!({"op": "disc_change", "path": null, "force": true}),
            json!({"op": "disc_change", "path": null, "force": false}),
            json!({"op": "disc_eject"}),
            json!({"op": "quit"}),
        ]
    );
}

#[test]
fn a_stop_that_was_refused_or_not_answered_is_judged_by_where_the_guest_stands() {
    let scratch = Scratch::new();
    let server = MockVmmServer::start(scratch.path(VMM_CONTROL_SOCKET));
    let vm = vm(&scratch);

    server.fail_stop.store(true, Ordering::SeqCst);
    let refused = vm.stop().unwrap_err();
    assert_eq!((refused.kind(), refused.to_string()), (ErrorKind::Other, "vcpu barrier busy".to_owned()));

    // It runs no more either way, but a guest that has shut down is not one held.
    server.ending.store(true, Ordering::SeqCst);
    assert_eq!(vm.is_running().unwrap(), Some(false));
    assert_eq!(vm.stop().unwrap_err().kind(), ErrorKind::Other);
    server.ending.store(false, Ordering::SeqCst);

    server.fail_stop.store(false, Ordering::SeqCst);
    server.drop_replies.store(1, Ordering::SeqCst);
    assert_eq!(vm.stop().unwrap_err().kind(), ErrorKind::NotConnected, "it was lost, and the guest runs");

    server.lose_stop_reply.store(true, Ordering::SeqCst);
    assert!(matches!(vm.stop(), Ok(Stop::Held)), "only the answer was lost");

    server.fail_stop.store(true, Ordering::SeqCst);
    assert!(matches!(vm.stop(), Ok(Stop::Held)), "a disk would not flush, and the guest is held");
}

#[test]
fn a_stop_nobody_can_say_anything_about_is_unconfirmed() {
    let scratch = Scratch::new();
    let server = MockVmmServer::start(scratch.path(VMM_CONTROL_SOCKET));
    server.drop_replies.store(2, Ordering::SeqCst);
    match vm(&scratch).stop() {
        Ok(Stop::Unconfirmed(why)) => assert_eq!(why.kind(), ErrorKind::NotConnected),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_vm_that_ends_with_the_second_question_waiting_has_ended() {
    let scratch = Scratch::new();
    let listener = UnixListener::bind(scratch.path(VMM_CONTROL_SOCKET)).unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        BufReader::new(stream).read_line(&mut String::new()).unwrap();
        // Where the guest stands is asked next, and nobody takes that one.
        poll(&mut [PollFd::new(&listener, PollFlags::IN)], None).unwrap();
    });
    assert_eq!(vm(&scratch).stop().unwrap_err().kind(), ErrorKind::NotConnected);
    server.join().unwrap();
}

/// A refusal, after which the VMM is too busy to say anything else.
#[test]
fn a_refused_stop_goes_by_what_the_refusal_says_of_the_guest() {
    for (paused, held) in [(", \"paused\": true", "held"), (", \"paused\": false", "runs"), ("", "unknown")] {
        let scratch = Scratch::new();
        let listener = UnixListener::bind(scratch.path(VMM_CONTROL_SOCKET)).unwrap();
        let server = thread::spawn(move || {
            for words in [&*format!("{{\"ok\": false, \"error\": \"disk full\"{paused}}}\n"), ""] {
                let (mut stream, _) = listener.accept().unwrap();
                BufReader::new(stream.try_clone().unwrap()).read_line(&mut String::new()).unwrap();
                stream.write_all(words.as_bytes()).unwrap();
                if held == "held" {
                    break;
                }
            }
            listener
        });
        let stopped = vm(&scratch).stop();
        match held {
            "held" => assert!(matches!(stopped, Ok(Stop::Held)), "{stopped:?}"),
            "runs" => assert_eq!(stopped.unwrap_err().to_string(), "disk full"),
            // An older VMM doesn't say, so the note that the machine is paused has to stay.
            _ => assert!(matches!(stopped, Ok(Stop::Unconfirmed(_))), "{stopped:?}"),
        }
        drop(server.join().unwrap());
    }
}

#[test]
fn a_vm_that_ends_while_it_is_asked_has_done_nothing_but_quit() {
    type Ask = fn(&NativeControl) -> io::Result<()>;
    let asks: [(Ask, bool); 6] = [
        (|vm| vm.ping(), false),
        (|vm| vm.stop().map(drop), false),
        (|vm| vm.cont(), false),
        (|vm| vm.powerdown(), false),
        (|vm| vm.reset(), false),
        (|vm| vm.quit(), true),
    ];
    // Without a word, and in the middle of one.
    for words in [&b""[..], &b"{\"ok\": tr"[..]] {
        for (at, (ask, done)) in asks.into_iter().enumerate() {
            let scratch = Scratch::new();
            let server = last_words(&scratch, words);
            let answer = ask(&vm(&scratch));
            server.join().unwrap();
            // Half a word is no hanging up without one.
            assert_eq!(answer.is_ok(), done && words.is_empty(), "{at}: {answer:?}");
            if let Err(error) = answer {
                assert_eq!(error.kind(), ErrorKind::NotConnected, "{at}");
            }
        }
    }
}

#[test]
fn a_vmm_that_hangs_up_on_a_quit_and_is_still_there_has_not_quit() {
    let scratch = Scratch::new();
    let server = MockVmmServer::start(scratch.path(VMM_CONTROL_SOCKET));
    server.drop_replies.store(1, Ordering::SeqCst);
    assert_eq!(vm(&scratch).quit().unwrap_err().kind(), ErrorKind::NotConnected);
    server.fail_quit.store(true, Ordering::SeqCst);
    assert_eq!(vm(&scratch).quit().unwrap_err().to_string(), "quit refused while busy");
}

#[test]
fn no_answer_is_told_apart_from_a_refusal_whatever_kept_it_away() {
    let scratch = Scratch::new();
    let sock = scratch.path(VMM_CONTROL_SOCKET);
    let silent = |vm: &NativeControl, why: &str| {
        for answer in [vm.ping(), vm.stop().map(drop), vm.cont(), vm.reset(), vm.quit()] {
            assert_eq!(answer.unwrap_err().kind(), ErrorKind::NotConnected, "{why}");
        }
        assert_eq!(vm.state(), None, "{why}");
        assert!(vm.bytes_written().is_err(), "{why}");
        assert!(vm.change_disc(None, true).is_err(), "{why}");
        assert!(vm.audio_mixer(None).is_err(), "{why}");
    };
    silent(&vm(&scratch), "no socket");
    drop(UnixListener::bind(&sock).unwrap());
    assert!(sock.exists());
    silent(&vm(&scratch), "a socket left by a VM before");
    fs::remove_file(&sock).unwrap();

    let server = MockVmmServer::start(sock.clone());
    let another = Uid::from_raw(geteuid().as_raw().wrapping_add(1));
    silent(&NativeControl { client: VmmControlClient::new(&sock).of_user(another) }, "another user's");
    let gone = std::process::id() + 1;
    silent(&NativeControl { client: VmmControlClient::new(&sock).answered_before_by(gone) }, "the next VM");
    assert!(server.recorded().is_empty(), "neither was told what is wanted");
}

#[test]
fn an_answer_too_long_or_too_late_or_not_one_is_none() {
    let long = format!("{{\"ok\": true, \"pad\": \"{}\"}}\n", "x".repeat(crate::vmm_control::MAX_LINE_BYTES));
    for words in [&*long, "not json\n", ""] {
        let scratch = Scratch::new();
        let listener = UnixListener::bind(scratch.path(VMM_CONTROL_SOCKET)).unwrap();
        let words = words.to_owned();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            reader.read_line(&mut String::new()).unwrap();
            let _ = stream.write_all(words.as_bytes());
            // Held open until the one who asked gives up.
            let _ = reader.read_line(&mut String::new());
        });
        let client =
            VmmControlClient::with_timeout(scratch.path(VMM_CONTROL_SOCKET), Duration::from_millis(200));
        let answer = NativeControl { client }.reset().unwrap_err();
        assert_eq!(answer.kind(), ErrorKind::NotConnected, "{answer}");
        server.join().unwrap();
    }
}

#[test]
fn what_the_vmm_does_not_say_is_not_made_up() {
    for (reply, running) in [
        (&b"{\"ok\": true}\n"[..], None),
        (&b"{\"ok\": true, \"running\": true, \"paused\": true}\n"[..], Some(false)),
    ] {
        let scratch = Scratch::new();
        let server = last_words(&scratch, reply);
        assert_eq!(vm(&scratch).is_running().unwrap(), running);
        server.join().unwrap();
    }
    type Count = fn(&NativeControl) -> io::Result<Option<u64>>;
    for count in [(|vm| vm.bytes_written()) as Count, |vm| vm.disc_bytes_read()] {
        let scratch = Scratch::new();
        let server = last_words(&scratch, b"{\"ok\": true}\n");
        assert_eq!(count(&vm(&scratch)).unwrap(), None, "a count nobody keeps isn't zero");
        server.join().unwrap();
    }
    let scratch = Scratch::new();
    let server = last_words(&scratch, b"{\"ok\": true, \"level\": 300, \"muted\": false}\n");
    assert!(vm(&scratch).audio_mixer(None).is_err());
    server.join().unwrap();
}

#[test]
fn a_disc_goes_in_as_an_open_file_and_only_a_file_does() {
    let scratch = Scratch::new();
    let iso = scratch.write("disc.iso", "a disc");
    let listener = UnixListener::bind(scratch.path(VMM_CONTROL_SOCKET)).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let said = receive(&stream);
        stream.write_all(b"{\"ok\": true}\n").unwrap();
        said
    });
    let link = scratch.path("link.iso");
    std::os::unix::fs::symlink(&iso, &link).unwrap();
    for refused in [scratch.root().to_owned(), link, scratch.path("none.iso")] {
        assert!(vm(&scratch).change_disc(refused.to_str(), false).is_err(), "{refused:?}");
    }
    vm(&scratch).change_disc(iso.to_str(), false).unwrap();
    // The first the VMM heard of, so the others never reached it.
    let (request, files) = server.join().unwrap();
    let request: Value = serde_json::from_str(&request).unwrap();
    assert_eq!(request, json!({"op": "disc_change", "use_fd": true, "force": false}));
    assert_eq!(files, [iso]);
}

#[test]
fn a_disc_the_guest_has_locked_is_every_hosts_refusal() {
    let scratch = Scratch::new();
    let server = MockVmmServer::start(scratch.path(VMM_CONTROL_SOCKET));
    server.fail_eject.store(true, Ordering::SeqCst);
    assert_eq!(vm(&scratch).change_disc(None, false).unwrap_err(), DISC_LOCKED);
    assert_eq!(vm(&scratch).ask_guest_to_eject().unwrap_err(), DISC_LOCKED);
}
