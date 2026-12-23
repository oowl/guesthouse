use super::*;
use crate::facts::urb;
use crate::hwconfig::Hwconfig;
use crate::record::{IpWord, Memory, UrbEntries};
use crate::xe_query::Gt;
use guesthouse_backend::{DriverVersion, StartDecision, decide_start};

fn summary_with(failed: &[&str]) -> xe::selftest::Summary {
    xe::selftest::Summary {
        passed: 10,
        failed: failed.len() as u32,
        skipped: 0,
        failed_steps: failed.iter().map(|step| (*step).to_owned()).collect(),
        cache_keyed: false,
        copy_passed: false,
        compressed_copy: false,
    }
}

#[test]
fn a_failed_step_work_needs_keeps_work_off_the_card_and_is_named() {
    for step in ["vm", "buffers", "userptr", "binds", "engine rcs0", "engine ccs0", "engine bcs0"] {
        let verdict = self_test_verdict(&summary_with(&["clock", step]));
        assert_eq!(verdict, Err(Fallback::SelfTestFailed(vec![step.to_owned()])), "{step}");
    }
    let both = self_test_verdict(&summary_with(&["binds", "engine rcs0"])).unwrap_err();
    assert!(both.to_string().contains("its steps binds, engine rcs0 failed"), "{both}");
}

/// Starts work on a stand-in for xe at the stage asked, and says how render queues are keyed
/// and what the record's render cache entry is.
fn started_keyed(card: CardFacts, xe: &xe::fake::FakeXe, stage: Stage) -> (IntelBackend, Keying, Option<u8>) {
    let mut backend = IntelBackend::from_card(card).unwrap();
    assert_eq!(
        protocol::features::workaround(backend.record(), record::RENDER_CACHE_KEYING_WORKAROUND),
        Some(0)
    );
    let given = xe.clone();
    backend.start_work_on_card((stage, None), move || Ok(Box::new(given) as _), None);
    let entry = protocol::features::workaround(backend.record(), record::RENDER_CACHE_KEYING_WORKAROUND);
    let keying = backend.render_keying();
    (backend, keying, entry)
}

#[test]
fn the_record_and_the_render_queues_follow_one_keying_decided_at_the_start() {
    // xe offers it and the self-test made and ran such a queue: the B580's table entry stands.
    let xe = xe::fake::FakeXe::default();
    let (mut backend, keying, entry) = started_keyed(card::tests::battlemage(), &xe, Stage::Everything);
    assert_eq!((keying, entry), (Keying::BindingTableAndIndex, Some(1)));
    // Staying to listen afterwards makes no queue, and the entry is cleared again.
    backend.start_work_on_card((Stage::Listen, None), no_card, None);
    assert_eq!(backend.render_keying(), Keying::BindingIndex);
    assert_eq!(
        protocol::features::workaround(backend.record(), record::RENDER_CACHE_KEYING_WORKAROUND),
        Some(0)
    );

    // A kernel that doesn't offer it: Lunar Lake's table sets the entry too, and it is cleared.
    let card = card::tests::lunar_lake();
    assert!(!card.config.offers_cache_keying());
    let (_, keying, entry) = started_keyed(card, &xe::fake::FakeXe::default(), Stage::Everything);
    assert_eq!((keying, entry), (Keying::BindingIndex, Some(0)));

    // xe says it can, and then turns the property down in the self-test.
    let xe = xe::fake::FakeXe::default();
    xe.without_keying();
    let (_, keying, entry) = started_keyed(card::tests::battlemage(), &xe, Stage::Everything);
    assert_eq!((keying, entry), (Keying::BindingIndex, Some(0)));

    // A stage that runs nothing on the card.
    let (_, keying, entry) =
        started_keyed(card::tests::battlemage(), &xe::fake::FakeXe::default(), Stage::Listen);
    assert_eq!((keying, entry), (Keying::BindingIndex, Some(0)));
}

#[test]
fn the_lunar_lake_table_sets_the_render_cache_entry_for_a_keyed_start() {
    let card = card::tests::lunar_lake();
    let card = CardFacts {
        config: xe_query::Config { flags: xe_query::Config::HAS_CACHE_KEYING, ..card.config },
        ..card
    };
    let (_, keying, entry) = started_keyed(card, &xe::fake::FakeXe::default(), Stage::Everything);
    assert_eq!((keying, entry), (Keying::BindingTableAndIndex, Some(1)), "the table's value");
}

#[test]
fn a_failed_video_engine_copy_clock_or_cleanup_lets_work_run() {
    for step in ["engine vcs0", "engine vecs0", "copy", "clock", "cleanup", "render cache keying"] {
        assert_eq!(self_test_verdict(&summary_with(&[step])), Ok(()), "{step}");
    }
    assert_eq!(
        self_test_verdict(&summary_with(&["engine vcs0", "engine vecs0", "copy", "clock", "cleanup"])),
        Ok(())
    );
    assert_eq!(self_test_verdict(&summary_with(&[])), Ok(()));
}

/// A recording of the test card in a file of its own.
fn recorded(name: &str, text: &str) -> std::path::PathBuf {
    let file = std::env::temp_dir().join(format!("guesthouse-recorded-{}-{name}.card", std::process::id()));
    std::fs::write(&file, text).unwrap();
    file
}

#[test]
#[cfg(not(feature = "lab-fake-card"))]
fn a_recorded_card_listens_whatever_the_lab_switch_says_in_a_build_without_the_lab_card() {
    let mut backend = IntelBackend::from_card(card::tests::lunar_lake()).unwrap();
    let asked = Stage::asked(None);
    assert!(!backend.start_on_lab_card(asked.clone(), Some(std::ffi::OsStr::new("1"))));
    backend.start_work_on_card(on_a_recorded_card(asked), no_card, None);
    assert_eq!(backend.stage(), Stage::Listen);
    assert!(matches!(backend.listening, Some(Fallback::RecordedCard)));
    let (given, why) = Desktop::Hardware.at_stage(backend.stage(), backend.listening.as_ref(), false);
    assert_eq!(given, Desktop::Software);
    assert!(why.is_some());
}

#[test]
fn a_recorded_card_stands_in_only_for_the_card_at_its_address() {
    let file = recorded("address", &recording::write(&card::tests::lunar_lake()));
    let card = recorded_card(&file, Some("0000:00:02.0")).unwrap();
    assert_eq!(card.pci.device, 0x64A0);
    assert!(recorded_card(&file, None).is_ok(), "a guest given no address takes it too");
    let other = recorded_card(&file, Some("0000:03:00.0")).unwrap_err();
    assert!(other.0.contains("is of the card at 0000:00:02.0"), "{}", other.0);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn a_damaged_or_missing_recording_is_refused_and_says_where_it_is() {
    let file = recorded("damaged", "guesthouse-intel-card 1\nconfg 1\n");
    assert!(recorded_card(&file, None).unwrap_err().0.contains("is damaged: line 2"));
    std::fs::remove_file(&file).unwrap();
    assert!(recorded_card(&file, None).unwrap_err().0.contains("could not be read"));
}

fn setup_for(version: &str) -> Setup {
    Setup {
        guest_driver_version: DriverVersion::parse(version).unwrap(),
        guest_branch: version.into(),
        driver_folder: Default::default(),
        card: None,
        card_address: None,
    }
}

#[test]
fn the_known_guest_release_starts_with_a_warning_and_another_is_refused() {
    let survey = IntelBackend::survey(&setup_for(guest_driver::GUEST_RELEASES[0])).unwrap();
    assert!(matches!(decide_start(&survey), StartDecision::RunWithWarning(_)));
    assert_eq!(survey.card, CardLabel::Experimental);
    assert!(!survey.mixed_branches_tested && !survey.host_version_tested, "nothing is claimed tested");
    let survey = IntelBackend::survey(&setup_for("31.0.101.5000")).unwrap();
    assert!(matches!(decide_start(&survey), StartDecision::Refuse(_)));
}

#[test]
fn the_facts_come_from_the_card() {
    let backend = IntelBackend::from_card(card::tests::lunar_lake()).unwrap();
    let facts = backend.facts();
    assert_eq!((facts.card.vendor, facts.card.device, facts.card.revision), (INTEL_VENDOR, 0x64A0, 4));
    assert_eq!(facts.video_memory, 16 << 30, "half the system memory");
    assert!(facts.engines.graphics && facts.engines.compute);
    assert_eq!(facts.node_count, 15);
}

#[test]
fn the_record_is_built_from_the_card_and_its_generation() {
    let backend = IntelBackend::from_card(card::tests::lunar_lake()).unwrap();
    let summary = record::summary(backend.record());
    assert_eq!((summary.product_family, summary.render_core, summary.device_id), (1275, 0xC09, 0x64A0));
    assert_eq!(summary.render_ip, IpWord::new(20, 4, 4).0);
    assert_eq!((summary.eu_count, summary.virtual_machine, summary.compression), (64, 1, false));
}

/// A test card given another generation's device id and render IP.
fn card_as(mut card: CardFacts, device: u16, ip: xe_query::IpVersion) -> CardFacts {
    card.pci.device = device;
    card.config.device_id = device;
    card.gts.iter_mut().filter(|gt| gt.kind == Gt::MAIN).for_each(|gt| gt.ip = ip);
    card
}

fn ip(major: u16, minor: u16) -> xe_query::IpVersion {
    xe_query::IpVersion { major, minor, revision: 0 }
}

#[test]
fn a_panther_lake_card_gets_xe3s_family_core_and_threads() {
    let card = card_as(card::tests::lunar_lake(), 0xB080, ip(30, 0));
    let backend = IntelBackend::from_card(card.clone()).unwrap();
    let summary = record::summary(backend.record());
    assert_eq!((summary.product_family, summary.render_core, summary.device_id), (1300, 0x1E00, 0xB080));
    assert!(protocol::features::is_set(backend.record(), protocol::features::XE2_TILING));
    let mut bare = card;
    bare.hwconfig = hwconfig::Hwconfig::default();
    let facts = record_facts(&bare, &generation::XE3_LPG, 0, Keying::BindingIndex, false);
    assert_eq!(facts.gt.thread_count, 64 * 10, "ten threads to an EU where hwconfig doesn't say");
}

#[test]
fn an_alchemist_card_with_no_ip_gets_dg2s_family_and_no_xe2_tiling() {
    let backend = IntelBackend::from_card(card_as(card::tests::battlemage(), 0x56A0, ip(0, 0))).unwrap();
    let summary = record::summary(backend.record());
    assert_eq!((summary.product_family, summary.render_core, summary.device_id), (1270, 0xC07, 0x56A0));
    assert_eq!(summary.render_ip, 0, "xe gives no IP for it, so the record says none");
    assert!(!protocol::features::is_set(backend.record(), protocol::features::XE2_TILING));
    assert!(protocol::features::is_set(backend.record(), protocol::features::LOCAL_MEMORY));
}

#[test]
fn meteor_lake_and_arrow_lake_cards_get_their_own_family_by_id() {
    let meteor = IntelBackend::from_card(card_as(card::tests::lunar_lake(), 0x7D55, ip(12, 71))).unwrap();
    let arrow = IntelBackend::from_card(card_as(card::tests::lunar_lake(), 0x7D67, ip(12, 70))).unwrap();
    assert_eq!(record::summary(meteor.record()).product_family, 1272);
    assert_eq!(record::summary(arrow.record()).product_family, 1273);
    assert!(!protocol::features::is_set(arrow.record(), protocol::features::XE2_TILING));
    let unplaced = IntelBackend::from_card(card_as(card::tests::lunar_lake(), 0x7DFF, ip(12, 70)));
    assert!(unplaced.unwrap_err().0.contains("intel-probe --record"));
}

#[test]
fn a_card_with_memory_of_its_own_offers_that() {
    let backend = IntelBackend::from_card(card::tests::battlemage()).unwrap();
    let facts = backend.facts();
    assert_eq!((facts.video_memory, facts.bar_size), (12216 << 20, 12216 << 20));
    let summary = record::summary(backend.record());
    assert_eq!((summary.product_family, summary.render_core, summary.device_id), (1274, 0xC09, 0xE20B));
    assert_eq!(summary.eu_count, 160);
    let built = record_facts(backend.card(), &generation::XE2_HPG, 7, Keying::BindingIndex, true);
    assert_eq!(built.memory, Memory { dedicated: 12216 << 20, system_shared: 7, system_video: 0 });
    assert!(built.local_memory);
    assert_eq!((built.gt.max_slices, built.gt.max_dual_subslices, built.gt.max_eu_per_subslice), (5, 20, 8));
    assert_eq!((built.gt.slice_count, built.gt.dual_subslice_count, built.gt.thread_count), (5, 20, 1280));
}

#[test]
fn a_card_whose_hwconfig_lacks_the_urb_gets_its_generations_size_and_no_limits() {
    let backend = IntelBackend::from_card(card::tests::lunar_lake()).unwrap();
    let urb = record::urb(backend.record());
    assert_eq!(urb.size_kb, 600, "one slice of Lunar Lake's");
    assert_eq!(urb.vertex, UrbEntries::default());
    assert_eq!(urb.max_starting_address, 0);
}

#[test]
fn the_urb_size_is_the_hwconfigs_per_slice_figure_times_the_slices() {
    let config = Hwconfig::parse(&hwconfig::tests::table(&[(hwconfig::URB_SIZE_PER_SLICE_IN_KB, 768)]));
    assert_eq!(urb(&config, &generation::XE2_HPG, 5).size_kb, 3840);
    assert_eq!(urb(&config, &generation::XE2_HPG, 0).size_kb, 0, "nothing to divide by");
    assert_eq!(urb(&Hwconfig::default(), &generation::XE_HPG, 2).size_kb, 960);
}

#[test]
fn a_card_with_no_eus_is_refused_in_plain_words() {
    let mut card = card::tests::lunar_lake();
    card.topology.clear();
    let refusal = IntelBackend::from_card(card).unwrap_err();
    assert!(refusal.0.contains("no EUs"), "{}", refusal.0);
}

#[test]
fn a_card_with_no_profile_is_refused_in_plain_words() {
    let mut card = card::tests::lunar_lake();
    card.gts[0].ip.minor = 3;
    let refusal = IntelBackend::from_card(card).unwrap_err();
    assert!(refusal.0.contains("no profile"), "{}", refusal.0);
    assert!(refusal.0.contains("intel-probe --record"), "it says what to send: {}", refusal.0);
}

#[test]
fn the_thread_count_falls_back_to_the_generations_when_hwconfig_has_none() {
    let mut card = card::tests::lunar_lake();
    card.hwconfig = hwconfig::Hwconfig::default();
    let facts = record_facts(&card, &generation::XE2_LPG, 0, Keying::BindingIndex, false);
    assert_eq!(facts.gt.thread_count, 64 * generation::XE2_LPG.threads_per_eu);
    assert_eq!(facts.gt.max_slices, 0, "not guessed");
}
/// A backend on the test card, with a stand-in for xe that `open` hands out when asked to.
fn started(asked: (Stage, Option<Fallback>), xe: &xe::fake::FakeXe) -> (IntelBackend, bool) {
    let mut backend = IntelBackend::from_card(card::tests::battlemage()).unwrap();
    let mut opened = false;
    let open = || {
        opened = true;
        Ok(Box::new(xe.clone()) as Box<dyn Xe + Send>)
    };
    backend.start_work_on_card(asked, open, None);
    (backend, opened)
}

#[test]
fn with_nothing_asked_a_card_that_passes_its_test_runs_everything() {
    let xe = xe::fake::FakeXe::default();
    let (backend, opened) = started(Stage::asked(None), &xe);
    assert!(opened);
    assert_eq!(backend.stage(), stage::FURTHEST_STAGE);
    assert_eq!(xe.live(), 0, "the test at the start left nothing on the card");
    assert!(!xe.calls_named("exec").is_empty(), "and it did run");
}

#[test]
fn a_recorded_card_listens_whatever_is_asked_and_nothing_is_opened() {
    for asked in [Stage::asked(None), (Stage::Compute, None), (Stage::Everything, None)] {
        let on_recording = on_a_recorded_card(asked);
        assert_eq!(on_recording, (Stage::Listen, Some(Fallback::RecordedCard)));
        let xe = xe::fake::FakeXe::default();
        let (backend, opened) = started(on_recording, &xe);
        assert_eq!(backend.stage(), Stage::Listen);
        assert!(!opened && xe.calls().is_empty());
    }
    let asked_to_listen = (Stage::Listen, Some(Fallback::AskedFor));
    assert_eq!(on_a_recorded_card(asked_to_listen.clone()), asked_to_listen, "its own reason is kept");
    assert!(no_card().is_err());
}

#[test]
fn a_hardware_desktop_asked_of_a_listening_guest_is_given_as_the_software_desktop() {
    let xe = xe::fake::FakeXe::default();
    let (mut backend, _) = started(on_a_recorded_card(Stage::asked(None)), &xe);
    let why = backend.set_desktop(Desktop::Hardware).expect("a reason");
    assert!(why.contains("layer=card"), "{why}");
    assert_eq!(backend.desktop, Desktop::Software);
    let (mut running, _) = started(Stage::asked(None), &xe::fake::FakeXe::default());
    assert_eq!(running.set_desktop(Desktop::Hardware), None);
    assert_eq!(running.desktop, Desktop::Hardware);
}

#[test]
fn the_off_switch_and_an_unknown_word_keep_everything_off_the_card() {
    for value in ["0", "listen", "maybe"] {
        let xe = xe::fake::FakeXe::default();
        let asked = Stage::asked(Some(std::ffi::OsStr::new(value)));
        let (mut backend, opened) = started(asked, &xe);
        assert_eq!(backend.stage(), Stage::Listen, "{value}");
        assert!(!opened, "{value}: the card isn't even opened for work");
        // What a guest does at this stage is names in books, as before.
        let (memory, _) = backend.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
        let space = backend.create_address_space(&guesthouse_backend::GPU_RANGES).unwrap();
        backend.map(&work::testing::map_request(space, memory, 0x400_0000, 0, 0x1000)).unwrap();
        let mut host = work::testing::FakeHost::default();
        let submission = work::testing::Rig::new(Stage::Everything).submission(1, 1);
        assert_eq!(backend.start_work(&mut host, &submission.work()), WorkStart::Finished);
        assert_eq!(backend.ring_doorbell(1, 1).unwrap(), Doorbell::Rung);
        backend.poll_work(&mut host, Instant::now());
        backend.release_memory(memory);
        assert!(xe.calls().is_empty(), "{value}: nothing reached xe");
    }
}

#[test]
fn a_card_that_fails_its_test_at_the_start_listens_and_the_guest_still_starts() {
    let xe = xe::fake::FakeXe::default();
    xe.fail("exec", libc::EOPNOTSUPP);
    let (mut backend, opened) = started(Stage::asked(None), &xe);
    assert!(opened);
    assert_eq!(backend.stage(), Stage::Listen);
    assert_eq!(xe.live(), 0, "what the test made is gone");
    xe.heal();
    let calls = xe.calls().len();
    backend.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
    assert_eq!(xe.calls().len(), calls, "and the guest's memory is names again");
}

#[test]
fn a_card_that_cannot_be_opened_for_work_or_is_not_on_xe_listens() {
    let mut backend = IntelBackend::from_card(card::tests::battlemage()).unwrap();
    let denied = || Err(std::io::Error::from_raw_os_error(libc::EACCES));
    backend.start_work_on_card(Stage::asked(None), denied, None);
    assert_eq!(backend.stage(), Stage::Listen);
    let mut on_i915 = card::tests::battlemage();
    on_i915.driver = "i915".into();
    let mut backend = IntelBackend::from_card(on_i915).unwrap();
    let never =
        || -> std::io::Result<Box<dyn Xe + Send>> { panic!("a card not on xe is never opened for work") };
    backend.start_work_on_card(Stage::asked(None), never, None);
    assert_eq!(backend.stage(), Stage::Listen);
}

#[test]
fn past_listening_the_trait_makes_real_things_and_runs_a_batch() {
    let xe = xe::fake::FakeXe::default();
    let (mut backend, _) = started((Stage::Everything, None), &xe);
    let before = xe.calls().len();
    let (batch, size) = backend.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
    assert_eq!(size, 0x1_0000);
    let pages = work::testing::Pages::new(0x1000);
    let fence = backend.adopt_host_pages(pages.address(), 0x1000).unwrap();
    let space = backend.create_address_space(&guesthouse_backend::GPU_RANGES).unwrap();
    backend.map(&work::testing::map_request(space, batch, 0x1_4000_0000, 0, 0x1000)).unwrap();
    backend.map(&work::testing::map_request(space, fence, 0x500_0000, 0, 0x1000)).unwrap();
    assert_eq!(backend.live_memory_blocks(), 2);
    let view = backend.work.as_mut().unwrap();
    view.write_for_test(batch, &xe::batch::bytes(&[xe::batch::BATCH_END]));
    let mut host = work::testing::FakeHost::default();
    host.fence_at(0x7000_0000, pages.address());
    let mut submission = work::testing::Rig::new(Stage::Everything).submission(7, 3);
    submission.space = space;
    submission.commands = Some(guesthouse_backend::CommandBuffer { address: 0x1_4000_0000, length: 4 });
    let WorkStart::Started { doorbell, .. } = backend.start_work(&mut host, &submission.work()) else {
        panic!("the batch should start")
    };
    assert_eq!(backend.ring_doorbell(7, doorbell).unwrap(), Doorbell::Rung);
    assert_eq!(pages.qword(0), 3, "the card wrote the guest's fence");
    backend.poll_work(&mut host, Instant::now());
    let mut start = [0u8; 4];
    backend.read_memory_start(&mut host, space, batch, &mut start).unwrap();
    assert_eq!(start, xe::batch::BATCH_END.to_le_bytes());
    backend.close_queue(7);
    backend.destroy_address_space(space);
    backend.release_memory(batch);
    backend.release_memory(fence);
    assert_eq!(xe.live(), 0);
    assert!(xe.calls().len() > before);
    assert!(backend.gpu_clock().unwrap() > 0);
}

#[test]
fn past_listening_the_card_allows_guest_pages_and_leaves_cap_to_memory_limits() {
    let xe = xe::fake::FakeXe::default();
    let (backend, _) = started((Stage::Everything, None), &xe);
    assert_eq!(backend.video_memory_cap(), None);
    assert!(backend.slots_may_be_guest_pages());
    let (listening, _) = started((Stage::Listen, None), &xe);
    assert_eq!(listening.video_memory_cap(), None);
    assert!(!listening.slots_may_be_guest_pages());
}

#[test]
/// A frame in rows goes into a viewer's slot by the copy engine, and by the CPU at once when the
/// engine can't be given it, here a slot whose rows aren't a whole number of OWords apart.
fn a_frame_goes_into_a_viewers_slot_by_the_copy_engine_or_by_the_cpu_if_it_cant_be() {
    let xe = xe::fake::FakeXe::default();
    let (mut backend, _) = started((Stage::Everything, None), &xe);
    let (frame, slot) = (work::testing::Pages::new(0x1000), work::testing::Pages::new(0x1000));
    frame.write(0, &[9u8; 0x1000]);
    let from = backend.adopt_host_pages(frame.address(), 0x1000).unwrap();
    let to = backend.adopt_host_pages(slot.address(), 0x1000).unwrap();
    let space = backend.create_address_space(&guesthouse_backend::GPU_RANGES).unwrap();
    backend.map(&work::testing::map_request(space, from, 0x400_0000, 0, 0x1000)).unwrap();
    backend.map(&work::testing::map_request(space, to, 0x500_0000, 0, 0x1000)).unwrap();
    let source = guesthouse_backend::SurfaceShape {
        width: 16,
        height: 8,
        format: 0,
        pitch: 64,
        tiling: None,
        refresh: (0, 1),
        samples: (1, 0),
        colour: 0,
    };
    let copy = SlotCopy {
        source,
        source_address: 0x400_0000,
        slot_address: 0x500_0000,
        slot_pitch: 64,
        width: 16,
        height: 8,
        own_space: space,
        slot_tiling: None,
    };
    let mut host = work::testing::FakeHost::default();
    let sent = xe.calls_named("exec").len();
    assert_eq!(backend.start_slot_copy(&mut host, &copy), StagingStart::Running);
    assert_eq!(xe.calls_named("exec").len(), sent + 1, "the copy engine was given it");
    assert_eq!(backend.poll_staging_copy(&mut host, Instant::now()), Some(Status::SUCCESS));
    assert_eq!(slot.bytes()[..512], [9u8; 512]);
    assert_eq!(slot.bytes()[512], 0);
    slot.write(0, &[0; 0x1000]);
    let uneven = SlotCopy { slot_pitch: 72, ..copy };
    assert_eq!(backend.start_slot_copy(&mut host, &uneven), StagingStart::Finished(Status::SUCCESS));
    assert_eq!(xe.calls_named("exec").len(), sent + 1, "the CPU did this one");
    for row in 0..8 {
        assert_eq!(slot.bytes()[row * 72..row * 72 + 64], [9u8; 64], "row {row}");
        assert_eq!(slot.bytes()[row * 72 + 64..row * 72 + 72], [0u8; 8], "past row {row}");
    }
    let tiled = SlotCopy { slot_tiling: Some(4), ..copy };
    assert_eq!(backend.start_slot_copy(&mut host, &tiled), StagingStart::Finished(Status::UNSUCCESSFUL));
    let outside = SlotCopy { height: 4096, ..copy };
    assert_eq!(backend.start_slot_copy(&mut host, &outside), StagingStart::Finished(Status::UNSUCCESSFUL));
    assert!(backend.export_memory(from, 0x1000).is_err(), "guest pages are not the card's to export");
}

/// A picture laid out as the stand-in card lays out `tiling`, with every byte telling where it
/// is, and the same picture in rows.
fn tiled_picture(tiling: xe::batch::Tiling, pitch: u32, rows: usize, bytes: usize) -> (Vec<u8>, Vec<u8>) {
    let row_bytes = pitch as usize;
    let in_rows: Vec<u8> =
        (0..row_bytes * rows).map(|at| (at / row_bytes * 3 + at % row_bytes) as u8).collect();
    let mut tiled = vec![0u8; bytes];
    for (at, &byte) in in_rows.iter().enumerate() {
        let (x, y) = ((at % row_bytes) as u64, (at / row_bytes) as u64);
        tiled[xe::fake::surface_offset(tiling, pitch.into(), x, y) as usize] = byte;
    }
    (in_rows, tiled)
}

fn shape(width: u32, height: u32, pitch: u32, tiling: Option<u32>) -> SurfaceShape {
    SurfaceShape { width, height, format: 0, pitch, tiling, refresh: (0, 0), samples: (1, 0), colour: 0 }
}

/// The tester's windowed present: a back buffer in Tile64 (tile mode 81) of 1920 by 1071 at a
/// pitch of 7680, in 0x880000 bytes, into a staging surface in rows. The trait's default
/// measures no tiled surface, so the core refused it; now the core's three rules for a tiled
/// side (a row inside the pitch, the rows inside the height, the tiles inside the memory) hold.
/// Then the same kind of copy, small, runs through the stand-in card's copy engine, and a
/// rectangle outside the source or a tile mode the engine isn't given is still refused.
#[test]
fn a_windowed_present_from_a_tiled_back_buffer_goes_by_the_copy_engine() {
    let xe = xe::fake::FakeXe::default();
    let (mut backend, _) = started((Stage::Everything, None), &xe);
    let back_buffer = SurfaceShape { colour: 0x7E, ..shape(1920, 1071, 7680, Some(81)) };
    let filled = backend.tiled_bytes(&back_buffer, 0, 0).unwrap();
    assert!(filled == 0x87_0000 && filled <= 0x88_0000 && 1920 * 4 <= back_buffer.pitch);
    let (in_rows, tiled) = tiled_picture(xe::batch::Tiling::Tile64, 1024, 130, 0x4_0000);
    let (frame, staging) = (work::testing::Pages::new(0x4_0000), work::testing::Pages::new(0x2_1000));
    frame.write(0, &tiled);
    let from = backend.adopt_host_pages(frame.address(), 0x4_0000).unwrap();
    let to = backend.adopt_host_pages(staging.address(), 0x2_1000).unwrap();
    let space = backend.create_address_space(&guesthouse_backend::GPU_RANGES).unwrap();
    backend.map(&work::testing::map_request(space, from, 0x400_0000, 0, 0x4_0000)).unwrap();
    backend.map(&work::testing::map_request(space, to, 0x800_0000, 0, 0x2_1000)).unwrap();
    let copy = StagingCopy {
        source: shape(256, 130, 1024, Some(81)),
        target: shape(256, 130, 1024, None),
        source_address: 0x400_0000,
        target_address: 0x800_0000,
        left: 0,
        top: 0,
        right: 256,
        bottom: 130,
        target_left: 0,
        target_top: 0,
        target_guest_address: None,
        is_screen: false,
        own_space: space,
    };
    let mut host = work::testing::FakeHost::default();
    assert_eq!(backend.start_staging_copy(&mut host, &copy), StagingStart::Running);
    assert_eq!(backend.poll_staging_copy(&mut host, Instant::now()), Some(Status::SUCCESS));
    assert_eq!(staging.bytes()[..in_rows.len()], in_rows[..]);
    let sent = xe.calls_named("exec").len();
    let outside = StagingCopy { bottom: 131, ..copy };
    assert_eq!(backend.start_staging_copy(&mut host, &outside), StagingStart::Finished(Status::UNSUCCESSFUL));
    let other = StagingCopy { source: shape(256, 130, 1024, Some(82)), ..copy };
    assert_eq!(backend.tiled_bytes(&other.source, 0, 0), None, "Tile64 of 64-bit pixels");
    assert_eq!(backend.start_staging_copy(&mut host, &other), StagingStart::Finished(Status::UNSUCCESSFUL));
    assert_eq!(xe.calls_named("exec").len(), sent, "neither reached the card");
    let empty = StagingCopy { right: 0, ..copy };
    assert_eq!(backend.start_staging_copy(&mut host, &empty), StagingStart::Finished(Status::SUCCESS));
}

/// The same present from a Direct3D 11 `R8G8B8A8` back buffer, red first, into the kernel's
/// `A8R8G8B8` staging surface, blue first: red and blue change over on the way, by the copy
/// engine's path from tiles and by the CPU's from rows, and the rest of each pixel stays. A back
/// buffer that names no red-first format goes as it is.
#[test]
fn a_red_first_back_buffer_reaches_the_blue_first_staging_surface_with_red_and_blue_changed_over() {
    let xe = xe::fake::FakeXe::default();
    let (mut backend, _) = started((Stage::Everything, None), &xe);
    let (in_rows, tiled) = tiled_picture(xe::batch::Tiling::Tile64, 1024, 130, 0x4_0000);
    let turned: Vec<u8> = in_rows
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[red, green, blue, alpha]| [blue, green, red, alpha])
        .collect();
    let tiled_frame = work::testing::Pages::new(0x4_0000);
    let row_frame = work::testing::Pages::new(0x4_0000);
    let staging = work::testing::Pages::new(0x2_1000);
    tiled_frame.write(0, &tiled);
    row_frame.write(0, &in_rows);
    let space = backend.create_address_space(&guesthouse_backend::GPU_RANGES).unwrap();
    for (pages, address) in [(&tiled_frame, 0x400_0000), (&row_frame, 0x600_0000)] {
        let memory = backend.adopt_host_pages(pages.address(), 0x4_0000).unwrap();
        backend.map(&work::testing::map_request(space, memory, address, 0, 0x4_0000)).unwrap();
    }
    let to = backend.adopt_host_pages(staging.address(), 0x2_1000).unwrap();
    backend.map(&work::testing::map_request(space, to, 0x800_0000, 0, 0x2_1000)).unwrap();
    let red_first = |tiling| SurfaceShape { colour: 0x7E, ..shape(256, 130, 1024, tiling) };
    let copy = StagingCopy {
        source: red_first(Some(81)),
        target: SurfaceShape { format: 21, ..shape(256, 130, 1024, None) },
        source_address: 0x400_0000,
        target_address: 0x800_0000,
        left: 0,
        top: 0,
        right: 256,
        bottom: 130,
        target_left: 0,
        target_top: 0,
        target_guest_address: None,
        is_screen: false,
        own_space: space,
    };
    let mut host = work::testing::FakeHost::default();
    assert_eq!(backend.start_staging_copy(&mut host, &copy), StagingStart::Running);
    assert_eq!(backend.poll_staging_copy(&mut host, Instant::now()), Some(Status::SUCCESS));
    assert_eq!(staging.bytes()[..turned.len()], turned[..], "from tiles, by the copy engine");
    let from_rows = StagingCopy { source: red_first(None), source_address: 0x600_0000, ..copy };
    staging.write(0, &[0; 0x2_1000]);
    assert_eq!(backend.start_staging_copy(&mut host, &from_rows), StagingStart::Running);
    assert_eq!(backend.poll_staging_copy(&mut host, Instant::now()), Some(Status::SUCCESS));
    assert_eq!(staging.bytes()[..turned.len()], turned[..], "from rows, by the copy engine too");
    let as_it_is = StagingCopy { source: shape(256, 130, 1024, None), ..from_rows };
    assert_eq!(backend.start_staging_copy(&mut host, &as_it_is), StagingStart::Running);
    assert_eq!(backend.poll_staging_copy(&mut host, Instant::now()), Some(Status::SUCCESS));
    assert_eq!(staging.bytes()[..in_rows.len()], in_rows[..]);
    // A source whose rows the engine can't be given goes by the CPU, turned all the same.
    staging.write(0, &[0; 0x2_1000]);
    let uneven = StagingCopy { source: red_first(None), ..from_rows };
    let uneven = StagingCopy {
        source: SurfaceShape { pitch: 1032, ..uneven.source },
        right: 128,
        bottom: 64,
        ..uneven
    };
    assert_eq!(backend.start_staging_copy(&mut host, &uneven), StagingStart::Finished(Status::SUCCESS));
    let source = row_frame.bytes();
    let mut expected = vec![0u8; 1024 * 64];
    for row in 0..64 {
        for x in 0..128 {
            let at = row * 1032 + x * 4;
            let [red, green, blue, alpha]: [u8; 4] = source[at..at + 4].try_into().unwrap();
            expected[row * 1024 + x * 4..row * 1024 + x * 4 + 4].copy_from_slice(&[blue, green, red, alpha]);
        }
    }
    for row in 0..64 {
        assert_eq!(
            staging.bytes()[row * 1024..row * 1024 + 512],
            expected[row * 1024..row * 1024 + 512],
            "row {row}"
        );
    }
}

#[test]
fn a_tiled_frame_goes_into_a_viewers_slot_by_the_copy_engine() {
    let xe = xe::fake::FakeXe::default();
    let (mut backend, _) = started((Stage::Everything, None), &xe);
    let (in_rows, tiled) = tiled_picture(xe::batch::Tiling::Tile4, 512, 64, 0x8000);
    let (frame, slot) = (work::testing::Pages::new(0x8000), work::testing::Pages::new(0x8000));
    frame.write(0, &tiled);
    let from = backend.adopt_host_pages(frame.address(), 0x8000).unwrap();
    let to = backend.adopt_host_pages(slot.address(), 0x8000).unwrap();
    let space = backend.create_address_space(&guesthouse_backend::GPU_RANGES).unwrap();
    backend.map(&work::testing::map_request(space, from, 0x400_0000, 0, 0x8000)).unwrap();
    backend.map(&work::testing::map_request(space, to, 0x500_0000, 0, 0x8000)).unwrap();
    let copy = SlotCopy {
        source: shape(128, 64, 512, Some(protocol::allocation::tile_mode::TILE4)),
        source_address: 0x400_0000,
        slot_address: 0x500_0000,
        slot_pitch: 512,
        width: 128,
        height: 64,
        own_space: space,
        slot_tiling: None,
    };
    let mut host = work::testing::FakeHost::default();
    assert_eq!(backend.start_slot_copy(&mut host, &copy), StagingStart::Running);
    assert_eq!(backend.poll_staging_copy(&mut host, Instant::now()), Some(Status::SUCCESS));
    assert_eq!(slot.bytes(), in_rows);
    let bigger = SlotCopy { width: 129, ..copy };
    assert_eq!(backend.start_slot_copy(&mut host, &bigger), StagingStart::Finished(Status::UNSUCCESSFUL));
}

#[test]
fn a_decoder_is_given_the_cards_video_engines_in_turn_and_they_run_there() {
    use protocol::media_escape::EngineKind;
    use protocol::media_escape::tests::{question, video_decode_node};
    let card = card::tests::battlemage();
    let engines = card.engines.clone();
    let mut backend = IntelBackend::from_card(card).unwrap();
    let memory = || guesthouse_backend::VideoMemoryUse { total: 0, used: 0 };
    let processes = Vec::new;
    let books = GuestBooks { memory: &memory, processes: &processes };
    let ask = |backend: &mut IntelBackend, process| {
        let mut data = question(EngineKind::VideoDecode, 0, 0);
        backend.escape(process, &mut data, &books);
        video_decode_node(&data).unwrap()
    };
    let given = [ask(&mut backend, 0x4003_2A80), ask(&mut backend, 0x4004_B780)];
    assert_eq!(given, [1, 4], "never node 0, the 3D engine, where video commands do nothing");
    for node in given {
        let engine = work::engines::for_node(&engines, node).expect("a node the card runs");
        assert_eq!(engine.class, xe_query::Engine::VIDEO_DECODE);
    }
    backend.process_gone(0x4004_B780);
    assert_eq!(ask(&mut backend, 0x4004_B780), 4, "the gone process's engine is its turn again");
}

#[test]
fn a_new_queues_data_goes_back_as_it_came_with_no_token_written() {
    let mut backend = IntelBackend::from_card(card::tests::battlemage()).unwrap();
    let mut data: Vec<u8> = (0..protocol::hw_queue::SIZE as u8).collect();
    let sent = data.clone();
    backend.finish_queue_data(0x40, &mut data, 1).unwrap();
    assert_eq!(data, sent, "the qword at +8 is written only for a native fence, which is never offered");
}

#[test]
fn discrete_xe2_binds_compressed_allocations_with_pat9_and_falls_back_when_selftest_fails() {
    let mut backend = IntelBackend::from_card(card::tests::battlemage()).unwrap();
    let xe = xe::fake::FakeXe::default();
    backend.start_work_on_card(Stage::asked(None), || Ok(Box::new(xe.clone()) as Box<dyn Xe + Send>), None);
    assert_eq!(backend.stage(), Stage::Everything);
    assert!(record::summary(backend.record()).to_string().contains("compression=on"));

    let space =
        backend.create_address_space(&[GpuRange { start: 0x1_0000_0000, end: 0x1_0010_0000 }]).unwrap();
    let (mem, size) = backend
        .allocate_video_memory(0x1_0000, MemoryKind(protocol::allocation::COMPRESSED_KIND_BIT))
        .unwrap();
    let map_req = |memory, address, length| MapRequest {
        space,
        memory,
        offset: 0,
        length,
        address,
        small_pages: false,
        gpu_cached: false,
        readable: true,
        writable: true,
        executable: false,
        memory_type: guesthouse_backend::MapMemoryType::Default,
        driver_protection: 0,
    };
    backend.map(&map_req(mem, 0x1_0000_0000, size)).unwrap();
    assert!(xe.calls().iter().any(|call| matches!(
        call,
        xe::fake::Call::Bind { op, .. }
            if op.address == 0x1_0000_0000 && op.pat_index == xe::plan::pat::COMPRESSED_CARD
    )));

    // If compressed_copy fails, follow_render_keying turns compression off and binds PAT 0.
    backend.compressed_copy = false;
    backend.follow_render_keying();
    assert!(record::summary(backend.record()).to_string().contains("compression=off"));
    assert!(!backend.compressed_card());
    let (fallback_mem, fallback_size) = backend
        .allocate_video_memory(0x1_0000, MemoryKind(protocol::allocation::COMPRESSED_KIND_BIT))
        .unwrap();
    backend.map(&map_req(fallback_mem, 0x1_0001_0000, fallback_size)).unwrap();
    assert!(xe.calls().iter().any(|call| matches!(
        call,
        xe::fake::Call::Bind { op, .. }
            if op.address == 0x1_0001_0000 && op.pat_index == xe::plan::pat::CARD
    )));
}
