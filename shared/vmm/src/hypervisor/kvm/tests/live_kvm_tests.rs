// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use super::*;
use crate::hypervisor::kvm::{KvmVcpuConfig, KvmVcpuManager, KvmVm, KvmVmConfig};
use crate::hypervisor::{IoeventRegistry, IrqChip, Stage2Mapper};
use crate::mmio::MmioRouter;
use crate::pio::{PioDevice, PioRouter};
use crate::traits::MmioDevice;

struct CaptureSerial {
    tx: Mutex<Vec<u8>>,
    notify: Condvar,
    rx_byte: u8,
}

impl CaptureSerial {
    fn new(rx_byte: u8) -> Self {
        Self { tx: Mutex::new(Vec::new()), notify: Condvar::new(), rx_byte }
    }

    fn wait_for_len(&self, expected: usize, timeout: Duration) -> Vec<u8> {
        let mut guard = self.tx.lock().unwrap();
        let deadline = std::time::Instant::now() + timeout;
        while guard.len() < expected {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            let (next, _) = self.notify.wait_timeout(guard, rem).unwrap();
            guard = next;
        }
        guard.clone()
    }
}

impl PioDevice for CaptureSerial {
    fn pio_read(&self, _offset: u16, _size: usize) -> u32 {
        u32::from(self.rx_byte)
    }

    fn pio_write(&self, _offset: u16, _size: usize, value: u32) {
        let mut guard = self.tx.lock().unwrap();
        guard.push(value as u8);
        self.notify.notify_all();
    }

    fn name(&self) -> &'static str {
        "test-com1"
    }
}

struct CaptureMmio {
    writes: Mutex<Vec<(u64, usize, u64)>>,
}

impl MmioDevice for CaptureMmio {
    fn read(&self, offset: u64, _size: usize) -> u64 {
        0x5500 + offset
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        self.writes.lock().unwrap().push((offset, size, value));
    }

    fn name(&self) -> &'static str {
        "test-mmio"
    }
}

fn create_eventfd() -> OwnedFd {
    // SAFETY: `eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK)` takes no pointers and returns a new fd.
    let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    assert!(raw >= 0, "eventfd failed: {}", std::io::Error::last_os_error());
    // SAFETY: `raw` is a valid newly created eventfd.
    unsafe { OwnedFd::from_raw_fd(raw) }
}

#[test]
fn live_kvm_hyperv_cpuid_synic_routes_and_eventfd() {
    use crate::arch::x86_64::{HypervConfig, cpuid_from_kvm, cpuid_to_kvm, merge_hyperv_cpuid};
    use crate::devices::vmbus::{
        HV_X64_MSR_SCONTROL, HV_X64_MSR_SIEFP, HV_X64_MSR_SIMP, HV_X64_MSR_SINT0, SynicBackend,
        SynicMsrUpdate,
    };
    use crate::hypervisor::kvm::KvmSynicBackend;
    use kvm_bindings::{KVM_MAX_CPUID_ENTRIES, Msrs, kvm_msr_entry};

    if !Path::new("/dev/kvm").exists() {
        return;
    }
    let vm = match KvmVm::new(KvmVmConfig { create_pit2: false, ..Default::default() }) {
        Err(VmmError::Denied | VmmError::NoDevice) => return,
        other => other.unwrap(),
    };
    let caps = vm.probe_hyperv_caps();
    if !caps.hyperv || !(caps.synic || caps.synic2) {
        return;
    }
    let mem = Arc::new(GuestMemory::new_shm(0, 4 << 20).unwrap());
    let mapper = vm.stage2_mapper();
    mapper.map_guest_memory(&mem).unwrap();
    let hv = KvmSynicBackend::new(vm.vm_fd().clone(), mem.clone(), 1, caps).unwrap();
    let vcpu = vm.vm_fd().create_vcpu(0).unwrap();
    let supported = KvmSynicBackend::get_supported_hv_cpuid(&vcpu).unwrap();
    if caps.cpuid {
        assert!(supported.iter().any(|e| e.function == 0x4000_0003));
        let base = vm.kvm().get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).unwrap();
        let merged =
            merge_hyperv_cpuid(&cpuid_from_kvm(&base), &HypervConfig::windows_default(true), &supported);
        vcpu.set_cpuid2(&cpuid_to_kvm(&merged).unwrap()).unwrap();
    }
    KvmSynicBackend::enable_vcpu_synic(&vcpu, 0, caps).unwrap();
    hv.activate_routing().unwrap();
    assert_eq!(hv.eom_resample_fds().len(), 1);
    let update = SynicMsrUpdate {
        vcpu_idx: 0,
        msr: HV_X64_MSR_SCONTROL,
        control: 1,
        msg_page: 0x1001,
        evt_page: 0x2001,
    };
    let entries = [
        (HV_X64_MSR_SCONTROL, update.control),
        (HV_X64_MSR_SIMP, update.msg_page),
        (HV_X64_MSR_SIEFP, update.evt_page),
        (HV_X64_MSR_SINT0, 0x40),
    ]
    .map(|(index, data)| kvm_msr_entry { index, data, ..Default::default() });
    assert_eq!(vcpu.set_msrs(&Msrs::from_entries(&entries).unwrap()).unwrap(), entries.len());
    hv.on_synic_msr(update);
    hv.post_message(0, 0, 1, b"kvm").unwrap();
    hv.signal_event_flag(0, 0, 31).unwrap();
    assert_eq!(mem.read_u32_le(0x1000), Some(1));
    assert_eq!(mem.read_u32_le(0x2000), Some(1 << 31));
    if caps.eventfd {
        let eventfd = create_eventfd();
        hv.register_eventfd(5, eventfd.as_raw_fd()).unwrap();
        hv.unregister_eventfd(5, eventfd.as_raw_fd()).unwrap();
        hv.register_eventfd(5, eventfd.as_raw_fd()).unwrap();
        drop(hv);
        assert!(eventfd.try_clone().is_ok());
    }
}

#[test]
fn live_kvm_smm_maps_both_address_spaces_injects_smi_and_reads_vcpu_events() {
    if !Path::new("/dev/kvm").exists() {
        return;
    }
    let vm = KvmVm::new(KvmVmConfig { create_pit2: false, ..Default::default() }).unwrap();
    if !vm.caps().supports_full_smm() {
        return;
    }
    const LOW: usize = 4 << 20;
    let mem = Arc::new(GuestMemory::new_shm(0, LOW).unwrap());
    let mapper = vm.stage2_mapper();
    let closed =
        SmmMemoryLayout { smram_enabled: true, tseg_base: 3 << 20, tseg_size: 1 << 20, ..Default::default() };
    mapper.map_guest_memory(&mem).unwrap();
    let original = mapper.active_slots();
    mapper.apply_smm_memory_map(&closed).unwrap();
    assert_eq!(mapper.active_slots(), original);
    mapper.unmap_guest_memory(&mem).unwrap();

    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    assert_eq!(mapper.active_slots().len(), 4);
    mapper.apply_smm_memory_map(&closed).unwrap();
    assert!(mem.resolve_slices(0xa0000, 1).is_none());
    assert!(mem.resolve_slices(closed.tseg_base, 1).is_none());
    let slots = mapper.active_slots();
    assert_eq!(slots.len(), 6);
    assert!(slots.iter().any(|s| s.as_id == AS_SMM && s.gpa == 0xa0000 && s.size == 0x20000));
    assert!(
        slots.iter().any(|s| s.as_id == AS_SMM && s.gpa == closed.tseg_base && s.size == closed.tseg_size)
    );
    let vcpu = vm.vm_fd().create_vcpu(0).unwrap();
    vcpu.smi().expect("KVM_SMI");
    let events = vcpu.get_vcpu_events().expect("KVM_GET_VCPU_EVENTS");
    assert_ne!(events.flags & kvm_bindings::KVM_VCPUEVENT_VALID_SMM, 0);
    mapper.unmap_guest_memory(&mem).unwrap();
    assert!(mapper.active_slots().is_empty());
}

#[test]
fn live_kvm_vm_caps_irqfd_ioeventfd_clock_and_borrowed_fd_adoption() {
    if !Path::new("/dev/kvm").exists() {
        return;
    }

    // Adopt a pre-opened `/dev/kvm` OwnedFd (jail startup path).
    // SAFETY: static NUL-terminated path string.
    let raw_kvm = unsafe { libc::open(c"/dev/kvm".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    assert!(raw_kvm >= 0);
    // SAFETY: `raw_kvm` is a freshly opened `/dev/kvm` descriptor.
    let owned_kvm = unsafe { OwnedFd::from_raw_fd(raw_kvm) };

    let cfg = KvmVmConfig {
        create_irqchip: true,
        create_pit2: true,
        tss_addr: Some(0xfffb_d000),
        identity_map_addr: Some(0xfffb_c000),
        ..Default::default()
    };
    let vm = KvmVm::from_kvm_fd(owned_kvm, cfg).expect("KvmVm::from_kvm_fd");
    let caps = vm.caps();
    assert!(caps.irqchip);
    assert!(caps.max_vcpus >= 1);
    assert!(caps.max_memslots >= 1);

    // Verify irqfd & ioeventfd register/unregister without closing caller's eventfd!
    let irq_chip = vm.irq_chip();
    let ioevents = vm.ioevent_registry();
    let efd = create_eventfd();
    if caps.irqfd {
        irq_chip.register_irqfd(efd.as_raw_fd(), 5).expect("register_irqfd");
        irq_chip.unregister_irqfd(efd.as_raw_fd(), 5).expect("unregister_irqfd");
    }
    if caps.ioeventfd {
        ioevents
            .register_ioevent(efd.as_raw_fd(), IoeventAddr::Mmio(0xf000_0000), IoeventDataMatch::U32(1))
            .expect("register_ioevent");
        assert_eq!(
            ioevents.register_ioevent(
                efd.as_raw_fd(),
                IoeventAddr::Mmio(0xf000_0000),
                IoeventDataMatch::U32(1)
            ),
            Err(VmmError::Exists)
        );
        ioevents
            .unregister_ioevent(efd.as_raw_fd(), IoeventAddr::Mmio(0xf000_0000), IoeventDataMatch::U32(1))
            .expect("unregister_ioevent");
    }
    // Confirm `efd` is still valid and open (was never closed by KVM wrappers).
    // SAFETY: `efd` is owned by this test.
    assert!(unsafe { libc::fcntl(efd.as_raw_fd(), libc::F_GETFD) } >= 0);

    // Verify clock pause/resume if supported.
    let clock = vm.vm_clock();
    if caps.adjust_clock {
        let paused = clock.pause_clock().expect("pause_clock");
        clock.resume_clock(paused).expect("resume_clock");
    }
}

#[test]
fn live_kvm_pause_holds_the_tsc_of_all_vcpus_and_keeps_the_masterclock() {
    use crate::hypervisor::kvm::tsc::{KvmClockOps, TscOffsetOps, VcpuTscFd};

    if !Path::new("/dev/kvm").exists() {
        return;
    }
    let vm = KvmVm::new(KvmVmConfig::default()).expect("KvmVm::new");
    let clock = vm.vm_clock();
    let vcpus: Vec<_> = (0..3).map(|i| vm.vm_fd().create_vcpu(i).expect("create_vcpu")).collect();
    for vcpu in &vcpus {
        clock.register_vcpu(vcpu).expect("register_vcpu");
    }
    let Some(fds) = vcpus.iter().map(|v| VcpuTscFd::new(v).unwrap()).collect::<Option<Vec<_>>>() else {
        return; // Linux before 5.16.
    };
    // KVM pairs its clock with the TSC only after the first guest entry or KVM_SET_CLOCK.
    vm.vm_fd().write_clock(1_000_000_000).unwrap();
    if vm.vm_fd().read_clock().unwrap().host_tsc.is_none() {
        return; // The host keeps time by something else.
    }

    let khz = u64::from(vcpus[0].get_tsc_khz().unwrap());
    // `None` would mean that KVM no longer sees the vCPUs as synchronized.
    let guest_tsc = || {
        let host_tsc = vm.vm_fd().read_clock().unwrap().host_tsc.expect("masterclock survives");
        host_tsc.wrapping_add(fds[0].offset().unwrap())
    };
    for _ in 0..3 {
        let before = guest_tsc();
        let paused_at = clock.pause_clock().expect("pause_clock");
        thread::sleep(Duration::from_millis(200));
        clock.resume_clock(paused_at).expect("resume_clock");
        // KVM counts the synchronized vCPUs again only when the clock is written.
        let now = vm.vm_fd().read_clock().unwrap().guest_ns;
        vm.vm_fd().write_clock(now).unwrap();

        let step = guest_tsc().wrapping_sub(before);
        assert!(step < 100 * khz, "guest TSC jumped by {step} cycles");
        for fd in &fds[1..] {
            assert_eq!(fd.offset().unwrap(), fds[0].offset().unwrap());
        }
    }
}

#[test]
fn live_kvm_runs_16bit_guest_out_3f8_hlt_and_stop_cont_barrier() {
    if !Path::new("/dev/kvm").exists() {
        return;
    }

    let vm = KvmVm::new(KvmVmConfig {
        create_irqchip: true,
        create_pit2: true,
        halt_poll_ns: None,
        tss_addr: Some(0xfffb_d000),
        identity_map_addr: Some(0xfffb_c000),
        ..Default::default()
    })
    .expect("KvmVm::new");

    // Map 4 MiB RAM at GPA 0x0.
    let ram_size = 4 * 1024 * 1024;
    let mem = Arc::new(GuestMemory::new_shm(0, ram_size).expect("GuestMemory::new_shm"));
    let mapper = vm.stage2_mapper();
    mapper.map_guest_memory(&mem).expect("map_guest_memory");

    // Tiny 16-bit real-mode program at 0x1000:
    //   mov dx, 0x3f8
    //   mov al, 'O' ; out dx, al
    //   mov al, 'K' ; out dx, al
    //   in  al, dx  ; out dx, al   (echoes '!' read from CaptureSerial)
    //   cli ; hlt ; jmp short $-1
    let guest_code: &[u8] = &[
        0xba, 0xf8, 0x03, // mov dx, 0x03f8
        0xb0, b'O', // mov al, 'O'
        0xee, // out dx, al
        0xb0, b'K', // mov al, 'K'
        0xee, // out dx, al
        0xec, // in al, dx
        0xee, // out dx, al
        0xfa, // cli
        0xf4, // hlt
        0xeb, 0xfd, // jmp short $-1 (back to hlt)
    ];
    mem.write_bytes(0x1000, guest_code).expect("write guest code");

    let serial = Arc::new(CaptureSerial::new(b'!'));
    let mut pio_b = PioRouter::builder();
    pio_b.register(0x3f8, 8, serial.clone());
    let pio = Arc::new(pio_b.build().unwrap());

    let mmio_dev = Arc::new(CaptureMmio { writes: Mutex::new(Vec::new()) });
    let mut mmio_b = MmioRouter::builder();
    mmio_b.register(0xf000_0000, 0x1000, mmio_dev);
    let mmio = Arc::new(mmio_b.build().unwrap());

    let clock = Arc::new(vm.vm_clock());
    let vcpu_init = Arc::new(|_idx: u32, vcpu: &mut kvm_ioctls::VcpuFd| -> Result<(), VmmError> {
        let mut sregs = vcpu.get_sregs().map_err(super::super::kvm_err)?;
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        vcpu.set_sregs(&sregs).map_err(super::super::kvm_err)?;

        let mut regs = vcpu.get_regs().map_err(super::super::kvm_err)?;
        regs.rip = 0x1000;
        regs.rflags = 0x2;
        vcpu.set_regs(&regs).map_err(super::super::kvm_err)?;
        Ok(())
    });

    let (mgr, guard) = KvmVcpuManager::spawn_held(
        Arc::clone(vm.vm_fd()),
        KvmVcpuConfig::default(),
        pio,
        mmio,
        clock,
        vcpu_init,
    )
    .expect("KvmVcpuManager::spawn_held");
    guard.release();

    let output = serial.wait_for_len(3, Duration::from_secs(2));
    assert_eq!(output, b"OK!", "expected PIO roundtrip 'OK!' on COM1 0x3F8");

    // Exercise synchronous stop() / cont() while vCPU 0 is sleeping in in-kernel HLT.
    mgr.stop().expect("KvmVcpuManager::stop");
    assert!(mgr.status().paused);
    mgr.cont().expect("KvmVcpuManager::cont");
    assert!(mgr.status().running);

    let stats = mgr.accel_stats();
    assert_eq!(stats.total_vcpus, 1);
    assert!(stats.tso_enabled);

    mgr.request_shutdown(ExitReason::PowerOff);
    assert_eq!(mgr.wait(), ExitReason::PowerOff);

    mapper.unmap(0, ram_size).expect("unmap RAM");
}
