use super::*;
use crate::card;
use crate::xe::abi;
use crate::xe::fake::{Call, FakeXe};

fn run_on(xe: &FakeXe, card: &CardFacts, options: Options, typed: &str) -> (Summary, String) {
    let mut out = Vec::new();
    let mut xe = xe.clone();
    let summary = run(&mut xe, card, None, options, &mut typed.as_bytes(), &mut out);
    (summary, String::from_utf8(out).unwrap())
}

#[test]
fn every_step_passes_on_a_card_with_memory_of_its_own_and_nothing_is_left() {
    let xe = FakeXe::default();
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    assert!(summary.all_passed() && summary.skipped == 0, "{said}");
    assert!(summary.copy_passed, "{said}");
    assert!(summary.compressed_copy, "{said}");
    for step in ["open", "vm", "buffers", "userptr", "binds", "copy", "compressed copy", "clock", "cleanup"] {
        assert!(said.lines().any(|line| line.starts_with(&format!("PASS {step} "))), "{step}: {said}");
    }
    for engine in ["rcs0", "bcs0", "vcs0", "ccs0"] {
        assert!(said.contains(&format!("PASS engine {engine} ")), "{engine}: {said}");
    }
    assert!(said.contains("host pages at 0x7fffffe00000"), "{said}");
    assert!(said.ends_with(&format!("{} passed, 0 failed, 0 skipped\n", summary.passed)));
    assert_eq!(xe.live(), 0, "everything made was freed");
    assert!(!said.contains("fault") || said.contains("no fault query"), "no break step by default");
}

#[test]
fn dg2_tests_a_fast_copy_without_xe2_cache_indices() {
    let mut card = card::tests::battlemage();
    card.pci.device = 0x56A5;
    card.config.device_id = card.pci.device;
    card.gts[0].ip = Default::default();
    let source = 0x6_0000_0000;
    let copy = copy_to_host(card.pci.device, source).unwrap();
    assert_eq!(copy[0] & batch::FAST_COPY_HEADER_MASK, batch::FAST_COPY);
    assert_eq!(
        copy[1],
        batch::FAST_COPY_SOURCE_TILE4 | batch::FAST_COPY_TARGET_TILE4 | batch::FAST_COPY_DEPTH_32 | 0x1000
    );
    assert_eq!(copy[7], 0x1000, "source pitch alone");
    assert_eq!(
        copy_to_host(0xE20B, source).unwrap(),
        batch::copy_bytes(source, HOST_LOW + COPY_OFFSET, BUFFER_BYTES, batch::XE2_UNCACHED_MOCS).unwrap()
    );
    let xe = FakeXe::default();
    let (summary, said) = run_on(&xe, &card, Options::default(), "");
    assert!(summary.all_passed() && summary.copy_passed, "{said}");
    assert!(said.contains("SKIP compressed copy"), "{said}");
    assert_eq!(xe.live(), 0);
}

#[test]
fn only_tiny_things_are_made_and_no_address_space_has_a_scratch_page() {
    let xe = FakeXe::default();
    run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    for call in xe.calls() {
        match call {
            Call::CreateBuffer(buffer) => assert!(buffer.size <= BUFFER_BYTES, "{buffer:?}"),
            Call::CreateVm { flags } => assert_eq!(flags & abi::VM_SCRATCH_PAGE, 0),
            Call::Bind { op, .. } => assert!(op.length <= HOST_BYTES, "{op:?}"),
            _ => {}
        }
    }
    assert_eq!(xe.calls_named("create_buffer").len(), 3);
}

#[test]
fn a_card_without_memory_of_its_own_passes_without_the_card_buffer() {
    let xe = FakeXe::default();
    xe.set_names_faults(true);
    let (summary, said) = run_on(&xe, &card::tests::lunar_lake(), Options::default(), "");
    assert!(summary.all_passed(), "{said}");
    assert!(said.contains("no card memory on this card"), "{said}");
    assert!(said.contains("fault addresses can be asked"), "{said}");
    assert_eq!(xe.calls_named("create_buffer").len(), 2);
    assert_eq!(xe.live(), 0);
}

#[test]
fn a_failed_address_space_skips_what_needs_it_and_the_rest_still_runs() {
    let xe = FakeXe::default();
    xe.fail("create_vm", libc::EACCES);
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    assert!(said.contains("FAIL vm: making an address space:"), "{said}");
    assert!(said.contains("no permission on the render node"), "{said}");
    assert!(said.contains("PASS buffers"), "{said}");
    assert!(said.contains("SKIP binds: needs the address space"), "{said}");
    assert!(said.contains("SKIP engine rcs0: "), "{said}");
    assert!(said.contains("SKIP copy: "), "{said}");
    assert!(!summary.copy_passed);
    assert!(said.contains("PASS clock"), "{said}");
    assert_eq!(summary.failed, 1);
    assert_eq!(xe.live(), 0);
}

#[test]
fn each_register_the_guest_sets_is_set_as_it_does_and_read_before_and_after() {
    let xe = FakeXe::default();
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    assert!(summary.all_passed(), "{said}");
    let line = said.lines().find(|line| line.starts_with("PASS guest registers")).expect("the step ran");
    assert!(line.contains("0x7004=0x400040 unreadable"), "a register no batch reaches: {line}");
    assert_eq!(line.matches("unreadable").count(), guest_registers::RENDER_WRITES.len(), "{line}");

    let xe = FakeXe::default();
    xe.reach_registers(&[0x7004, 0x221C]);
    let (_, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    let line = said.lines().find(|line| line.starts_with("PASS guest registers")).expect("the step ran");
    assert!(line.contains("0x7004=0x400040 took (0x0 to 0x400040)"), "{line}");
    assert!(line.contains("0x221c=0x1 took (0x0 to 0x1)"), "{line}");
    assert!(line.contains("0x6204=0x20202020 unreadable"), "{line}");
}

#[test]
fn a_render_queue_keyed_by_binding_table_is_made_and_run_where_xe_offers_it() {
    let xe = FakeXe::default();
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    let line = said.lines().find(|line| line.starts_with("PASS render cache keying")).expect("{said}");
    assert!(line.ends_with("0x7304 can't be read from a batch, so its bit isn't seen"), "{line}");
    assert!(summary.cache_keyed);
    let keyed: Vec<Call> = xe
        .calls_named("create_queue")
        .into_iter()
        .filter(|call| matches!(call, Call::CreateQueue { keying: abi::Keying::BindingTableAndIndex, .. }))
        .collect();
    assert_eq!(keyed.len(), 1, "the step's own queue alone");
    let Call::CreateQueue { engine, .. } = keyed[0] else { unreachable!() };
    assert_eq!(engine.class, Engine::RENDER);
    assert_eq!(xe.live(), 0);

    // Where a batch can read the register, it is read with the bit xe set.
    let xe = FakeXe::default();
    xe.reach_registers(&[COMMON_SLICE_CHICKEN3]);
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    assert!(
        said.contains("PASS render cache keying") && said.contains("0x7304 reads 0x2000, with the bit set")
    );
    assert!(summary.cache_keyed);
}

#[test]
fn a_kernel_without_the_keying_skips_it_and_one_that_refuses_it_fails_it_alone() {
    let xe = FakeXe::default();
    let (summary, said) = run_on(&xe, &card::tests::lunar_lake(), Options::default(), "");
    assert!(said.contains("SKIP render cache keying: this kernel's xe doesn't offer it"), "{said}");
    assert!(!summary.cache_keyed && summary.all_passed());
    assert!(
        !xe.calls()
            .iter()
            .any(|call| matches!(call, Call::CreateQueue { keying: abi::Keying::BindingTableAndIndex, .. }))
    );

    // The flag says yes, and the kernel turns the property down all the same.
    let xe = FakeXe::default();
    xe.without_keying();
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    assert!(said.contains("FAIL render cache keying: making a queue:"), "{said}");
    assert_eq!(summary.failed_steps, ["render cache keying"], "{said}");
    assert!(!summary.cache_keyed && summary.failed_that_work_needs().is_empty());
    assert_eq!(xe.live(), 0);
}

#[test]
fn a_keyed_queue_whose_register_reads_without_the_bit_still_passes_and_says_what_it_read() {
    let xe = FakeXe::default();
    xe.reach_registers(&[COMMON_SLICE_CHICKEN3]);
    xe.ignore_keying();
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    let line = said.lines().find(|line| line.starts_with("PASS render cache keying")).expect("{said}");
    assert!(line.contains("0x7304 reads 0x0 from a batch, without the bit"), "{line}");
    assert!(summary.cache_keyed);
}

#[test]
fn a_refused_user_fence_fails_each_engine_step_and_says_what_xe_said() {
    let xe = FakeXe::default();
    xe.fail("exec", libc::EOPNOTSUPP);
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    assert!(said.contains("FAIL engine ccs0: sending the batch:"), "{said}");
    assert!(said.contains("this kernel's xe doesn't support it"), "{said}");
    assert_eq!(
        summary.failed, 8,
        "four engines, the copy, the compressed copy, the guest registers and the render cache keying: {said}"
    );
    assert!(!summary.cache_keyed);
    assert!(!summary.copy_passed);
    assert!(!summary.compressed_copy);
    assert_eq!(xe.live(), 0);
}

#[test]
fn the_summary_names_the_failed_steps_and_which_of_them_work_needs() {
    let xe = FakeXe::default();
    xe.fail("exec", libc::EOPNOTSUPP);
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    let steps = [
        "engine rcs0",
        "engine bcs0",
        "engine vcs0",
        "engine ccs0",
        "copy",
        "compressed copy",
        "guest registers",
        "render cache keying",
    ];
    let mut in_order: Vec<String> = steps.iter().map(|step| (*step).to_owned()).collect();
    in_order.sort_by_key(|step| said.find(&format!("FAIL {step}:")));
    assert_eq!(summary.failed_steps, in_order, "{said}");
    let needed = summary.failed_that_work_needs();
    assert_eq!(
        needed,
        ["engine rcs0", "engine bcs0", "engine ccs0"],
        "all but the video engine, the copy, the guest registers and the render cache keying"
    );
    assert_eq!(
        summary.failed_that_work_does_without(),
        ["engine vcs0", "copy", "compressed copy", "guest registers", "render cache keying"]
    );
}

#[test]
fn a_job_that_faulted_is_reported_as_banned_with_its_engine_and_not_as_an_unwritten_fence() {
    let xe = FakeXe::default();
    xe.fault_runs();
    let (summary, said) = run_on(&xe, &card::tests::battlemage(), Options::default(), "");
    for engine in ["rcs0", "bcs0", "ccs0"] {
        let line = said.lines().find(|line| line.contains(&format!("FAIL engine {engine}:"))).unwrap();
        assert!(line.contains(&format!("xe banned the queue on {engine}: its job faulted")), "{line}");
        assert!(!line.contains("did not write the fence"), "{line}");
    }
    assert!(summary.failed_that_work_needs().contains(&"engine ccs0".to_owned()), "the step still fails");
}

#[test]
fn work_needs_the_memory_and_the_render_compute_and_copy_engines_only() {
    for step in ["vm", "buffers", "userptr", "binds", "engine rcs0", "engine ccs0", "engine bcs0"] {
        assert!(work_needs(step), "{step}");
    }
    for step in
        ["open", "engine vcs0", "engine vcs1", "engine vecs0", "copy", "clock", "cleanup", "fault", "hang"]
    {
        assert!(!work_needs(step), "{step}");
    }
}

#[test]
fn nothing_is_left_behind_whichever_call_fails() {
    let calls = {
        let xe = FakeXe::default();
        run_on(&xe, &card::tests::battlemage(), Options { break_steps: true }, "yes\n");
        xe.calls().len()
    };
    assert!(calls > 40, "the run makes this many calls: {calls}");
    for index in 0..calls {
        let xe = FakeXe::default();
        xe.fail_call(index, libc::EIO);
        let (_, said) = run_on(&xe, &card::tests::battlemage(), Options { break_steps: true }, "yes\n");
        // The one failure that can't be made up for is of a free in the cleanup itself, and
        // that is said.
        let failed_call = xe.calls().get(index).map(Call::name).unwrap_or_default();
        assert!(
            xe.live() == 0 || said.contains("FAIL cleanup"),
            "call {index} ({failed_call}) left something unsaid: {said}"
        );
    }
}

#[test]
fn the_break_steps_need_the_option_and_the_typed_word() {
    let card = card::tests::battlemage();
    for (options, typed, runs) in [
        (Options::default(), "yes\n", false),
        (Options { break_steps: true }, "", false),
        (Options { break_steps: true }, "y\n", false),
        (Options { break_steps: true }, "Yes please\n", false),
        (Options { break_steps: true }, "yes\n", true),
    ] {
        let xe = FakeXe::default();
        let (summary, said) = run_on(&xe, &card, options, typed);
        assert_eq!(said.contains("PASS fault"), runs, "{options:?} {typed:?}: {said}");
        assert_eq!(said.contains("PASS hang"), runs, "{options:?} {typed:?}: {said}");
        assert_eq!(xe.faults().len(), usize::from(runs), "{options:?} {typed:?}");
        assert_eq!(said.contains("break things on purpose"), options.break_steps);
        assert!(summary.all_passed(), "{said}");
        assert_eq!(xe.live(), 0);
    }
}

#[test]
fn a_recorded_card_is_refused_in_plain_words() {
    let refusal = recorded_card_refusal(Path::new("/lab/arc-b580.card"));
    assert!(refusal.contains("/lab/arc-b580.card") && refusal.contains("nothing is run"), "{refusal}");
}

#[test]
fn job_timeouts_are_read_from_the_cards_engine_folders() {
    let device = std::env::temp_dir().join(format!("guesthouse-intel-timeouts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&device);
    for (class, timeout) in [("rcs", "5000"), ("ccs", "10000")] {
        let folder = device.join("tile0/gt0/engines").join(class);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("job_timeout_ms"), format!("{timeout}\n")).unwrap();
    }
    assert_eq!(job_timeouts(&device), ["ccs job timeout 10000 ms", "rcs job timeout 5000 ms"]);
    assert!(job_timeouts(&device.join("missing")).is_empty());
    std::fs::remove_dir_all(&device).unwrap();
}
