// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::os::fd::RawFd;
use std::sync::Barrier;

use kvm_bindings::{
    KVM_HYPERV_EVENTFD_DEASSIGN, KVM_IRQ_ROUTING_HV_SINT, KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQCHIP_IOAPIC,
    KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KvmIrqRouting, kvm_hyperv_eventfd, kvm_irq_routing_entry,
};

use super::*;
use crate::devices::vmbus::{
    HV_MESSAGE_SIZE, HV_SYNIC_MAX_MSG_PAYLOAD, HV_X64_MSR_EOM, HV_X64_MSR_SCONTROL, HV_X64_MSR_SIEFP,
    HV_X64_MSR_SIMP, HV_X64_MSR_SINT0, SynicBackend, SynicMsrUpdate, check_resampled_offers,
};
use crate::hypervisor::kvm::hyperv::{
    KVM_GET_SUPPORTED_HV_CPUID_IOCTL, KVM_HYPERV_EVENTFD_IOCTL, KvmHypervCaps, KvmSynicBackend, SynicOps,
};

const SIMP: u64 = 0x1000;
const SIEFP: u64 = 0x2000;
const ENABLED: SynicMsrUpdate = SynicMsrUpdate {
    vcpu_idx: 1,
    msr: HV_X64_MSR_SCONTROL,
    control: 1,
    msg_page: SIMP | 1,
    evt_page: SIEFP | 1,
};

#[derive(Default)]
struct MockOps {
    routes: Mutex<Vec<kvm_irq_routing_entry>>,
    route_installs: AtomicUsize,
    lines: Mutex<Vec<(u32, bool)>>,
    irqfds: Mutex<Vec<(u32, RawFd, RawFd)>>,
    fail_second_irqfd: AtomicBool,
    eventfds: Mutex<Vec<kvm_hyperv_eventfd>>,
    fail_eventfd: AtomicBool,
    fail_routing: AtomicBool,
}

impl SynicOps for MockOps {
    fn set_routing(&self, routing: &KvmIrqRouting) -> Result<(), VmmError> {
        if self.fail_routing.load(Ordering::Relaxed) {
            return Err(VmmError::NoResources);
        }
        self.route_installs.fetch_add(1, Ordering::Relaxed);
        *self.routes.lock().unwrap() = routing.as_slice().to_vec();
        Ok(())
    }

    fn set_irq_line(&self, gsi: u32, level: bool) -> Result<(), VmmError> {
        self.lines.lock().unwrap().push((gsi, level));
        Ok(())
    }

    fn register_irqfd_resample(&self, irqfd: RawFd, resamplefd: RawFd, gsi: u32) -> Result<(), VmmError> {
        assert!(self.routes.lock().unwrap().iter().any(|entry| entry.gsi == gsi));
        let mut irqs = self.irqfds.lock().unwrap();
        if irqs.len() == 1 && self.fail_second_irqfd.load(Ordering::Relaxed) {
            return Err(VmmError::NoResources);
        }
        assert!(!irqs.iter().any(|&(active, _, _)| active == gsi));
        for fd in [irqfd, resamplefd] {
            // SAFETY: F_GETFD and F_GETFL only query descriptor flags.
            let (flags, status) = unsafe { (libc::fcntl(fd, libc::F_GETFD), libc::fcntl(fd, libc::F_GETFL)) };
            assert_eq!(flags, libc::FD_CLOEXEC);
            assert!(status >= 0 && status & libc::O_NONBLOCK != 0);
        }
        irqs.push((gsi, irqfd, resamplefd));
        Ok(())
    }

    fn unregister_irqfd(&self, irqfd: RawFd, gsi: u32) -> Result<(), VmmError> {
        let mut irqs = self.irqfds.lock().unwrap();
        let i = irqs.iter().position(|&(line, fd, _)| (line, fd) == (gsi, irqfd)).unwrap();
        let (_, _, resamplefd) = irqs.remove(i);
        for fd in [irqfd, resamplefd] {
            // SAFETY: F_GETFD checks that both descriptors are still open.
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, libc::FD_CLOEXEC);
        }
        Ok(())
    }

    fn hyperv_eventfd(&self, req: &kvm_hyperv_eventfd) -> Result<(), VmmError> {
        if self.fail_eventfd.load(Ordering::Relaxed) {
            return Err(VmmError::Denied);
        }
        self.eventfds.lock().unwrap().push(*req);
        Ok(())
    }
}

fn caps() -> KvmHypervCaps {
    KvmHypervCaps { hyperv: true, synic2: true, eventfd: true, ..Default::default() }
}

fn backend() -> (Arc<KvmSynicBackend>, Arc<GuestMemory>, Arc<MockOps>) {
    let ops = Arc::new(MockOps::default());
    let mem = Arc::new(GuestMemory::new_split(0, 1 << 20, 1 << 32, 2 << 20).unwrap());
    let hv = KvmSynicBackend::with_ops(ops.clone(), mem.clone(), 2, caps()).unwrap();
    hv.on_synic_msr(ENABLED);
    (hv, mem, ops)
}

#[test]
fn hyperv_vcpu_setup_prefers_synic2_and_only_enforcement_is_optional() {
    use kvm_bindings::{KVM_CAP_HYPERV_ENFORCE_CPUID, KVM_CAP_HYPERV_SYNIC, KVM_CAP_HYPERV_SYNIC2};

    let all = KvmHypervCaps { synic: true, vp_index: true, enforce_cpuid: true, ..caps() };
    let mut requests = Vec::new();
    let mut vp_index = None;
    KvmSynicBackend::enable_vcpu_synic_with(
        7,
        all,
        |req| {
            requests.push((req.cap, req.args));
            if req.cap == KVM_CAP_HYPERV_ENFORCE_CPUID { Err(VmmError::Denied) } else { Ok(()) }
        },
        |msrs| {
            let [msr] = msrs.as_slice() else { panic!("expected VP_INDEX only") };
            vp_index = Some((msr.index, msr.data));
            Ok(1)
        },
    )
    .unwrap();
    assert_eq!(requests, [(KVM_CAP_HYPERV_ENFORCE_CPUID, [1, 0, 0, 0]), (KVM_CAP_HYPERV_SYNIC2, [0; 4]),]);
    assert_eq!(vp_index, Some((0x4000_0002, 7)));
    let legacy = KvmHypervCaps { synic: true, ..Default::default() };
    let mut selected = None;
    KvmSynicBackend::enable_vcpu_synic_with(
        0,
        legacy,
        |req| {
            selected = Some(req.cap);
            Ok(())
        },
        |_| panic!("VP_INDEX unsupported"),
    )
    .unwrap();
    assert_eq!(selected, Some(KVM_CAP_HYPERV_SYNIC));
    assert_eq!(
        KvmSynicBackend::enable_vcpu_synic_with(7, all, |_| Err(VmmError::Denied), |_| unreachable!()),
        Err(VmmError::Denied)
    );
    assert!(matches!(
        KvmSynicBackend::enable_vcpu_synic_with(7, all, |_| Ok(()), |_| Ok(0)),
        Err(VmmError::Hypervisor(_))
    ));
}

#[test]
fn hyperv_cpuid_query_uses_returned_length_and_only_falls_back_when_unsupported() {
    use crate::arch::x86_64::{CpuidEntry, cpuid_to_kvm};
    use kvm_bindings::KVM_MAX_CPUID_ENTRIES;

    let leaf = CpuidEntry { function: 0x4000_0003, eax: 7, ebx: 16, edx: 8, ..Default::default() };
    let result = KvmSynicBackend::get_supported_hv_cpuid_with(|cpuid| {
        assert_eq!(cpuid.as_slice().len(), KVM_MAX_CPUID_ENTRIES);
        *cpuid = cpuid_to_kvm(&[leaf]).unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(result, [leaf]);
    let failure = |errno| {
        KvmSynicBackend::get_supported_hv_cpuid_with(|_| Err(std::io::Error::from_raw_os_error(errno)))
    };
    for errno in [libc::ENOSYS, libc::EINVAL, libc::ENOTTY] {
        assert!(failure(errno).unwrap().is_empty());
    }
    assert_eq!(failure(libc::EIO), Err(VmmError::Os(libc::EIO)));
}

#[test]
fn hyperv_routing_preserves_legacy_pins_and_adds_unique_sints() {
    let (hv, _, ops) = backend();
    assert_eq!(hv.caps(), caps());
    assert!(ops.routes.lock().unwrap().is_empty());
    assert!(hv.eom_resample_fds().is_empty());
    hv.activate_routing().unwrap();
    let resamplers = hv.eom_resample_fds();
    hv.activate_routing().unwrap();
    assert_eq!(hv.eom_resample_fds(), resamplers);
    assert_eq!(ops.route_installs.load(Ordering::Relaxed), 1);
    let irqs = ops.irqfds.lock().unwrap().clone();
    assert_eq!(irqs.len(), 2);
    assert_eq!((irqs[0].0, irqs[1].0), (26, 42));
    assert_eq!(resamplers, [(0, irqs[0].2), (1, irqs[1].2)]);
    drop(hv);
    assert!(ops.irqfds.lock().unwrap().is_empty());
    let routes = ops.routes.lock().unwrap();
    let mut pins = Vec::new();
    let mut sints = Vec::new();
    for route in routes.iter() {
        assert_eq!((route.flags, route.pad), (0, 0));
        match route.type_ {
            KVM_IRQ_ROUTING_IRQCHIP => {
                // SAFETY: The routing type identifies the irqchip union member.
                let pin = unsafe { route.u.irqchip };
                pins.push((route.gsi, pin.irqchip, pin.pin));
            }
            KVM_IRQ_ROUTING_HV_SINT => {
                // SAFETY: The routing type identifies the hv_sint union member.
                let sint = unsafe { route.u.hv_sint };
                sints.push((route.gsi, sint.vcpu, sint.sint));
            }
            kind => panic!("unexpected routing type {kind}"),
        }
    }
    assert_eq!(pins.len(), 38);
    for gsi in (0..24).filter(|&gsi| gsi != 2) {
        assert!(pins.contains(&(gsi, KVM_IRQCHIP_IOAPIC, if gsi == 0 { 2 } else { gsi })));
        if gsi < 16 {
            let pic = if gsi < 8 { KVM_IRQCHIP_PIC_MASTER } else { KVM_IRQCHIP_PIC_SLAVE };
            assert!(pins.contains(&(gsi, pic, gsi % 8)));
        }
    }
    assert_eq!(sints.len(), 32);
    for n in 0..32 {
        assert!(sints.contains(&(24 + n, n / 16, n % 16)));
    }
}

#[test]
fn hyperv_rejects_bad_vcpu_counts_missing_caps_and_routing_failures() {
    let ops = Arc::new(MockOps::default());
    let mem = Arc::new(GuestMemory::new_shm(0, 4096).unwrap());
    let build = |n, caps| KvmSynicBackend::with_ops(ops.clone(), mem.clone(), n, caps);
    assert!(matches!(build(0, caps()), Err(VmmError::BadArgument(_))));
    assert!(matches!(build(u32::MAX, caps()), Err(VmmError::NoResources)));
    assert!(matches!(build(1, KvmHypervCaps::default()), Err(VmmError::Unsupported(_))));
    ops.fail_routing.store(true, Ordering::Relaxed);
    let hv = build(1, caps()).unwrap();
    assert_eq!(hv.activate_routing(), Err(VmmError::NoResources));
    assert!(ops.routes.lock().unwrap().is_empty());
    assert!(ops.irqfds.lock().unwrap().is_empty());
    ops.fail_routing.store(false, Ordering::Relaxed);
    hv.activate_routing().unwrap();
    let legacy = build(1, KvmHypervCaps { synic: true, ..Default::default() }).unwrap();
    assert!(matches!(legacy.register_eventfd(5, 6), Err(VmmError::Unsupported(_))));
    assert!(ops.eventfds.lock().unwrap().is_empty());
}

#[test]
fn hyperv_partial_irqfd_failure_rolls_back_before_retry() {
    let (hv, _, ops) = backend();
    ops.fail_second_irqfd.store(true, Ordering::Relaxed);
    assert_eq!(hv.activate_routing(), Err(VmmError::NoResources));
    assert!(ops.irqfds.lock().unwrap().is_empty());
    assert!(hv.eom_resample_fds().is_empty());
    ops.fail_second_irqfd.store(false, Ordering::Relaxed);
    hv.activate_routing().unwrap();
    assert_eq!(ops.irqfds.lock().unwrap().len(), 2);
    drop(hv);
    assert!(ops.irqfds.lock().unwrap().is_empty());
}

#[test]
fn hyperv_resamplefd_drives_three_vmbus_offers_and_terminator_without_an_eom_exit() {
    let (hv, mem, ops) = backend();
    hv.activate_routing().unwrap();
    let irqfd = ops.irqfds.lock().unwrap()[1].1;
    let slot = SIMP + 2 * HV_MESSAGE_SIZE as u64;
    check_resampled_offers(mem.clone(), hv.clone(), irqfd, |pending| {
        let mut data = [0; HV_MESSAGE_SIZE];
        mem.read_bytes(slot, &mut data).unwrap();
        assert_eq!(data[..4], 1u32.to_le_bytes());
        assert_eq!(data[5], u8::from(pending));
        mem.write_u32_le(slot, 0).unwrap();
        data[16..16 + usize::from(data[4])].to_vec()
    });
    assert!(ops.lines.lock().unwrap().is_empty());
    hv.post_message(1, 3, 1, b"other SINT").unwrap();
    assert_eq!(*ops.lines.lock().unwrap(), [(43, true), (43, false)]);
    drop(hv);
    assert!(ops.irqfds.lock().unwrap().is_empty());
}

#[test]
fn hyperv_message_publishes_header_and_payload_sets_pending_and_reuses_cleared_slot() {
    let (hv, mem, ops) = backend();
    let slot = SIMP + 2 * 256;
    let payload = [0x5a; HV_SYNIC_MAX_MSG_PAYLOAD];
    hv.post_message(1, 2, 0x1234_5678, &payload).unwrap();
    let mut bytes = [0u8; HV_MESSAGE_SIZE];
    mem.read_bytes(slot, &mut bytes).unwrap();
    assert_eq!(&bytes[..4], &0x1234_5678u32.to_le_bytes());
    assert_eq!(bytes[4..8], [240, 0, 0, 0]);
    assert_eq!(&bytes[8..16], &1u64.to_le_bytes());
    assert_eq!(bytes[16..], payload);
    assert_eq!(mem.read_u32_le(slot - 4), Some(0));
    assert_eq!(mem.read_u32_le(slot + 256), Some(0));
    assert_eq!(*ops.lines.lock().unwrap(), [(42, true), (42, false)]);

    // A busy slot must preserve the previous message, even other flags.
    mem.write_bytes(slot + 5, &[0x80]).unwrap();
    assert_eq!(hv.post_message(1, 2, 1, b"later"), Err(VmmError::Busy));
    let mut busy = [0u8; HV_MESSAGE_SIZE];
    mem.read_bytes(slot, &mut busy).unwrap();
    bytes[5] = 0x81;
    assert_eq!(busy, bytes);
    assert_eq!(ops.lines.lock().unwrap().len(), 2);

    mem.write_u32_le(slot, 0).unwrap();
    hv.on_synic_msr(SynicMsrUpdate { vcpu_idx: 1, msr: HV_X64_MSR_EOM, ..Default::default() });
    hv.post_message(1, 2, 1, b"later").unwrap();
    mem.read_bytes(slot, &mut bytes).unwrap();
    assert_eq!(&bytes[..8], &[1, 0, 0, 0, 5, 0, 0, 0]);
    assert_eq!(&bytes[16..21], b"later");
    assert!(bytes[21..].iter().all(|&b| b == 0));
    assert_eq!(ops.lines.lock().unwrap().len(), 4);
}

#[test]
fn hyperv_message_type_release_publishes_to_a_concurrent_guest() {
    use std::sync::atomic::AtomicU32;
    use std::time::Instant;

    let (hv, mem, _) = backend();
    let slot = SIMP + 15 * 256;
    let _dma = mem.begin_dma();
    let (ptr, _) = mem.resolve_slices(slot, 4).unwrap();
    // SAFETY: SIMP and the slot are aligned, the DMA guard spans the test
    // and both guest simulation and backend access the type atomically.
    let message_type = unsafe { AtomicU32::from_ptr(ptr.cast()) };
    let start = Barrier::new(2);
    thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            hv.post_message(1, 15, 123, b"ready").unwrap();
        });
        start.wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        while message_type.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let mut body = [0u8; 17];
        mem.read_bytes(slot + 4, &mut body).unwrap();
        assert_eq!(body[..4], [5, 0, 0, 0]);
        assert_eq!(&body[4..12], &1u64.to_le_bytes());
        assert_eq!(&body[12..], b"ready");
    });
}

#[test]
fn hyperv_message_writers_serialize_even_when_vps_share_a_page() {
    let (hv, mem, ops) = backend();
    hv.on_synic_msr(SynicMsrUpdate { vcpu_idx: 0, ..ENABLED });
    let start = Barrier::new(2);
    thread::scope(|scope| {
        let send = |vp| {
            start.wait();
            hv.post_message(vp, 1, 1 + vp, &[vp as u8; HV_SYNIC_MAX_MSG_PAYLOAD])
        };
        let first = scope.spawn(move || send(0));
        let second = send(1);
        let results = [first.join().unwrap(), second];
        assert!(results.contains(&Ok(())));
        assert!(results.contains(&Err(VmmError::Busy)));
    });
    let slot = SIMP + 256;
    let owner = mem.read_u64_le(slot + 8).unwrap();
    assert!(owner <= 1);
    assert_eq!(mem.read_u32_le(slot), Some(1 + owner as u32));
    assert_eq!(mem.read_u32_le(slot + 4), Some(240 | 0x100));
    let mut payload = [0u8; HV_SYNIC_MAX_MSG_PAYLOAD];
    mem.read_bytes(slot + 16, &mut payload).unwrap();
    assert_eq!(payload, [owner as u8; HV_SYNIC_MAX_MSG_PAYLOAD]);
    assert_eq!(ops.lines.lock().unwrap().len(), 2);
}

#[test]
fn hyperv_synic_pages_start_zeroed_when_enabled_or_moved_and_keep_messages_otherwise() {
    const MOVED: SynicMsrUpdate = SynicMsrUpdate { msg_page: 0x3001, evt_page: 0x4001, ..ENABLED };
    let (hv, mem, _) = backend();
    let pages = [0x3000, 0x3ffc, 0x4000, 0x4ffc];
    let fill = || pages.iter().for_each(|&gpa| mem.write_u32_le(gpa, 0x5ec2e7).unwrap());
    let read = || pages.map(|gpa| mem.read_u32_le(gpa).unwrap());

    fill();
    hv.on_synic_msr(SynicMsrUpdate { msg_page: 0x3000, evt_page: 0x4000, ..MOVED });
    assert_eq!(read(), [0x5ec2e7; 4], "still plain RAM while disabled");
    hv.on_synic_msr(MOVED);
    assert_eq!(read(), [0; 4]);
    hv.post_message(1, 0, 7, b"first").unwrap();
    hv.on_synic_msr(SynicMsrUpdate { control: 0, ..MOVED });
    hv.on_synic_msr(MOVED);
    assert_eq!(mem.read_u32_le(0x3000), Some(7), "SCONTROL leaves the pages alone");

    // After a restart the next guest may choose the same pages.
    fill();
    hv.reset();
    hv.on_synic_msr(MOVED);
    assert_eq!(read(), [0; 4]);
}

#[test]
fn hyperv_flags_interrupt_on_transition_only_and_address_the_last_bit_in_high_ram() {
    let (hv, mem, ops) = backend();
    let high = 0x1_0000_0000;
    hv.on_synic_msr(SynicMsrUpdate { msr: HV_X64_MSR_SIEFP, evt_page: high | 1, ..ENABLED });
    for _ in 0..3 {
        hv.signal_event_flag(1, 15, 2047).unwrap();
    }
    let last = high + 4092;
    assert_eq!(mem.read_u32_le(last), Some(1 << 31));
    assert_eq!(mem.read_u32_le(SIEFP + 4092), Some(0));
    assert_eq!(*ops.lines.lock().unwrap(), [(55, true), (55, false)]);
    hv.signal_event_flag(1, 15, 2016).unwrap();
    assert_eq!(mem.read_u32_le(last), Some(0x8000_0001));
    mem.write_u32_le(last, 1).unwrap();
    hv.signal_event_flag(1, 15, 2047).unwrap();
    assert_eq!(mem.read_u32_le(last), Some(0x8000_0001));
    assert_eq!(ops.lines.lock().unwrap().len(), 6);
}

#[test]
fn hyperv_concurrent_flag_updates_keep_every_bit_and_raise_one_interrupt_per_transition() {
    let (hv, mem, ops) = backend();
    let start = Barrier::new(8);
    thread::scope(|scope| {
        for id in 0..8 {
            let hv = &hv;
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for flag in (id..32).step_by(8) {
                    hv.signal_event_flag(1, 2, flag).unwrap();
                }
                // Eight senders race for the same additional bit.
                hv.signal_event_flag(1, 2, 41).unwrap();
            });
        }
    });
    assert_eq!(mem.read_u32_le(SIEFP + 512), Some(u32::MAX));
    assert_eq!(mem.read_u32_le(SIEFP + 516), Some(1 << 9));
    let lines = ops.lines.lock().unwrap();
    assert_eq!(lines.len(), 66);
    assert!(lines.iter().all(|&(gsi, _)| gsi == 42));
    assert_eq!(lines.iter().filter(|&&(_, level)| level).count(), 33);
}

#[test]
fn hyperv_validates_indices_type_payload_and_per_vp_enable_bits_before_writing() {
    let (hv, mem, ops) = backend();
    for (vp, sint) in [(2, 0), (u32::MAX, 1), (1, 16), (0, u8::MAX)] {
        assert!(matches!(hv.post_message(vp, sint, 1, &[]), Err(VmmError::BadArgument(_))));
        assert!(matches!(hv.signal_event_flag(vp, sint, 0), Err(VmmError::BadArgument(_))));
    }
    assert!(matches!(hv.post_message(1, 0, 0, &[]), Err(VmmError::BadArgument(_))));
    assert!(matches!(hv.post_message(1, 0, 1, &[0; 241]), Err(VmmError::BadArgument(_))));
    assert!(matches!(hv.signal_event_flag(1, 0, 2048), Err(VmmError::BadArgument(_))));
    hv.on_synic_msr(SynicMsrUpdate { vcpu_idx: u32::MAX, ..ENABLED });
    assert_eq!(hv.post_message(0, 0, 1, &[]), Err(VmmError::NoDevice));
    assert_eq!(hv.signal_event_flag(0, 0, 0), Err(VmmError::NoDevice));
    for update in [
        SynicMsrUpdate { control: 0, ..ENABLED },
        SynicMsrUpdate { msg_page: SIMP, evt_page: SIEFP, ..ENABLED },
        SynicMsrUpdate { msg_page: 1, evt_page: 1, ..ENABLED },
    ] {
        hv.on_synic_msr(update);
        assert_eq!(hv.post_message(1, 0, 1, &[]), Err(VmmError::NoDevice));
        assert_eq!(hv.signal_event_flag(1, 0, 0), Err(VmmError::NoDevice));
    }
    assert_eq!(mem.read_u32_le(SIMP), Some(0));
    assert_eq!(mem.read_u32_le(SIEFP), Some(0));
    assert!(ops.lines.lock().unwrap().is_empty());

    hv.on_synic_msr(SynicMsrUpdate { msr: HV_X64_MSR_SIMP, evt_page: 0, ..ENABLED });
    hv.on_synic_msr(SynicMsrUpdate {
        vcpu_idx: 1,
        msr: HV_X64_MSR_SINT0,
        control: 0x40,
        ..Default::default()
    });
    hv.post_message(1, 0, 1, &[]).unwrap();
    assert_eq!(hv.signal_event_flag(1, 0, 0), Err(VmmError::NoDevice));
    hv.on_synic_msr(SynicMsrUpdate { msr: HV_X64_MSR_SIEFP, msg_page: 0, ..ENABLED });
    assert_eq!(hv.post_message(1, 0, 1, &[]), Err(VmmError::NoDevice));
    hv.signal_event_flag(1, 0, 0).unwrap();
}

#[test]
fn hyperv_dma_rejects_closed_aseg_tseg_holes_and_overflow_without_interrupts() {
    let (hv, mem, ops) = backend();
    let aseg = crate::arch::x86_64::X86_SMRAM_ASEG_BASE;
    mem.set_smm_dma_exclusions(true, Some((SIMP, 8192)));
    mem.drain_inflight_dma();
    for (msg_page, evt_page) in [(SIMP, SIEFP), (aseg, aseg + 4096), (1 << 30, 1 << 30), (u64::MAX, u64::MAX)]
    {
        hv.on_synic_msr(SynicMsrUpdate { msg_page: msg_page | 1, evt_page: evt_page | 1, ..ENABLED });
        assert!(matches!(hv.post_message(1, 15, 1, b"x"), Err(VmmError::BadArgument(_))));
        assert!(matches!(hv.signal_event_flag(1, 15, 2047), Err(VmmError::BadArgument(_))));
    }
    assert!(ops.lines.lock().unwrap().is_empty());
    mem.set_smm_dma_exclusions(false, None);
    for page in [SIMP, SIEFP, aseg, aseg + 4096] {
        let mut bytes = [0; 4096];
        mem.read_bytes(page, &mut bytes).unwrap();
        assert!(bytes.iter().all(|&b| b == 0));
    }
    hv.on_synic_msr(ENABLED);
    hv.post_message(1, 15, 1, b"x").unwrap();
    hv.signal_event_flag(1, 15, 2047).unwrap();
}

#[test]
fn hyperv_ioctl_numbers_eventfd_encoding_validation_and_drop() {
    // _IOW(KVMIO, 0xbd, struct kvm_hyperv_eventfd) and
    // _IOWR(KVMIO, 0xc1, struct kvm_cpuid2) from linux/kvm.h.
    assert_eq!(KVM_HYPERV_EVENTFD_IOCTL, 0x4018_aebd);
    assert_eq!(KVM_GET_SUPPORTED_HV_CPUID_IOCTL, 0xc008_aec1u32 as libc::Ioctl);
    let (hv, _, ops) = backend();
    for (conn, fd) in [(3, -1), (0x100_0000, 4)] {
        assert!(matches!(hv.register_eventfd(conn, fd), Err(VmmError::BadArgument(_))));
        assert!(matches!(hv.unregister_eventfd(conn, fd), Err(VmmError::BadArgument(_))));
    }
    hv.register_eventfd(7, 42).unwrap();
    assert_eq!(hv.register_eventfd(7, 42), Err(VmmError::Exists));
    assert_eq!(hv.register_eventfd(7, 43), Err(VmmError::Exists));
    assert!(hv.unregister_eventfd(7, 43).is_err());
    hv.unregister_eventfd(7, 42).unwrap();
    assert!(hv.unregister_eventfd(7, 42).is_err());
    hv.register_eventfd(7, 43).unwrap();
    drop(hv);
    let assign = kvm_hyperv_eventfd { conn_id: 7, fd: 42, flags: 0, padding: [0; 3] };
    let deassign = kvm_hyperv_eventfd { flags: KVM_HYPERV_EVENTFD_DEASSIGN, ..assign };
    assert_eq!(
        *ops.eventfds.lock().unwrap(),
        [
            assign,
            deassign,
            kvm_hyperv_eventfd { fd: 43, ..assign },
            kvm_hyperv_eventfd { fd: 43, ..deassign },
        ]
    );
}

#[test]
fn hyperv_eventfd_failures_leave_registration_retryable() {
    let (hv, _, ops) = backend();
    ops.fail_eventfd.store(true, Ordering::Relaxed);
    assert_eq!(hv.register_eventfd(7, 12), Err(VmmError::Denied));
    ops.fail_eventfd.store(false, Ordering::Relaxed);
    hv.register_eventfd(7, 12).unwrap();
    ops.fail_eventfd.store(true, Ordering::Relaxed);
    assert_eq!(hv.unregister_eventfd(7, 12), Err(VmmError::Denied));
    assert_eq!(hv.register_eventfd(7, 13), Err(VmmError::Exists));
    ops.fail_eventfd.store(false, Ordering::Relaxed);
    hv.unregister_eventfd(7, 12).unwrap();
    drop(hv);
    assert_eq!(ops.eventfds.lock().unwrap().len(), 2);
}
