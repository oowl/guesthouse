use super::*;

#[test]
fn idle_export_env_toggle() {
    assert!(!idle_export_enabled(None, None));
    assert!(!idle_export_enabled(Some("0"), Some("1")));
    assert!(!idle_export_enabled(Some("1"), None));
    assert!(!idle_export_enabled(Some("1"), Some("0")));
    assert!(idle_export_enabled(Some("1"), Some("1")));
    assert!(idle_export_enabled(Some("sync"), None));
    assert!(idle_export_enabled(Some("sync"), Some("1")));
}

#[test]
fn idle_deferral_reader_reconnect_and_wait_pipelined_told() {
    let mut plan = Plan::default();
    let start = Instant::now();

    // First frame submits immediately (no prior submission) and takes `untold` into Metal's
    // completion handler when wait-pipelined.
    plan.frame();
    assert!(!plan.defer(start, 0, false, false));
    plan.submitted(start);
    plan.tried(&Outcome::Published);
    assert!(!plan.try_again());
    assert_eq!(reply_action(&Outcome::Published, true), ReplyAction::AnswerNow);

    // Next flip arrives 16 ms later with 0 readers and a GPU wait fence attached:
    // export defers the unwatched copy, marks the picture owed, and MUST answer `untold`
    // immediately so the guest flip never hangs.
    let t1 = start + Duration::from_millis(16);
    plan.frame();
    assert!(plan.defer(t1, 0, false, false));
    plan.tried(&Outcome::Deferred);
    assert!(plan.try_again());
    assert_eq!(reply_action(&Outcome::Deferred, true), ReplyAction::AnswerNow);
    assert_eq!(reply_action(&Outcome::Deferred, false), ReplyAction::AnswerNow);

    // A reader reconnects at 20 ms: `defer` returns false immediately and the owed frame
    // can be submitted right away.
    let t2 = start + Duration::from_millis(20);
    assert!(!plan.defer(t2, 1, false, false));

    // If a slot is busy while wait-pipelined, `NoSlot` holds `untold` until a slot frees up,
    // whereas non-wait frames answer immediately; `Refused` always reports refusal.
    assert_eq!(reply_action(&Outcome::NoSlot, true), ReplyAction::HoldForSlot);
    assert_eq!(reply_action(&Outcome::NoSlot, false), ReplyAction::AnswerNow);
    assert_eq!(reply_action(&Outcome::Refused, true), ReplyAction::Refused);
    plan.tried(&Outcome::NoSlot);
    assert!(plan.try_again());
    plan.tried(&Outcome::Published);
    assert!(!plan.try_again());
}

#[test]
fn slot_reallocation_tracks_format_as_well_as_size() {
    assert!(needs_new_slots(None, 1280, 760, FORMAT_BGRA));
    assert!(!needs_new_slots(Some((1280, 760, FORMAT_BGRA)), 1280, 760, FORMAT_BGRA));
    assert!(needs_new_slots(Some((1280, 760, FORMAT_BGRA)), 1280, 760, FORMAT_RGHA));
    assert!(!needs_new_slots(Some((1280, 760, FORMAT_RGHA)), 1280, 760, FORMAT_RGHA));
    assert!(needs_new_slots(Some((1280, 760, FORMAT_RGHA)), 1920, 1080, FORMAT_RGHA));
}

#[test]
fn zero_copy_env_default_off_and_opt_in() {
    assert!(!zero_copy_scanout_from_env(None));
    assert!(zero_copy_scanout_from_env(Some("1")));
    assert!(!zero_copy_scanout_from_env(Some("")));
    assert!(!zero_copy_scanout_from_env(Some("0")));
}

#[test]
fn the_status_line_has_every_count() {
    let counts = Counts::default();
    counts.readers.store(2, Ordering::Relaxed);
    counts.published.store(3, Ordering::Relaxed);
    counts.skipped.store(2, Ordering::Relaxed);
    let copied = Mutex::new(None);
    for (mapping, format) in [
        (own::OWN | 1, FORMAT_BGRA),
        (1, FORMAT_RGHA),
        (own::OWN | 2, FORMAT_RGHA),
        (own::OWN | 3, FORMAT_L10R),
    ] {
        note_copied(
            &counts,
            &copied,
            0,
            ShownSurface { mapping, width: 64, height: 32, pitch: 512 },
            format,
            125_000,
        );
    }
    note_zero_copy(
        &counts,
        &copied,
        0,
        ShownSurface { mapping: own::OWN | 4, width: 64, height: 32, pitch: 512 },
    );
    counts.zero_copy_fallbacks.fetch_add(1, Ordering::Relaxed);
    assert_eq!(
        counts.line(),
        " readers 2 published 3 skipped 2 dropped 0 failed 0 kosm off shown 0 refused 0 cursor 0 owned_copies 3 mapped_copies 1 owned_fp16_copies 1 owned_pq_copies 1 zero_copy_frames 1 blit_frames 4 zero_copy_fallbacks 1"
    );
    assert_eq!(
        counts.copy_stats_line(),
        "ok blits 4 blit_ns 500000 zero_copy_frames 1 blit_frames 4 zero_copy_fallbacks 1"
    );
}
