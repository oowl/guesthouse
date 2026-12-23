// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::io::Read;
use std::os::fd::AsRawFd;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use super::*;
use crate::devices::vmbus::synic::new_eventfd;
use crate::devices::vmbus::{
    HV_STATUS_INVALID_CONNECTION_ID, HV_TIMESYNC_CLASS_GUID, HV_TIMESYNC_INSTANCE_GUID, HvTimeSync,
    VMBUS_VERSION_WIN10_V5_3, VmbusBridge,
};
use crate::hypervisor::VmClock;

const POST: u64 = 0x1000;
const SIMP: u64 = 0x2000;
const SIEFP: u64 = 0x3000;
const MSG: u64 = SIMP + 2 * 256;
const EVENTS: u64 = SIEFP + 2 * 256;
const GUEST_ID: u64 = 0x8100_0000_0000_1234;
const PPI: Arm64SynicIrqMode = Arm64SynicIrqMode::Ppi { intid: 21 };
const SPI: Arm64SynicIrqMode = Arm64SynicIrqMode::Spi { intid: 48 };

struct Irq(Sender<(u32, bool)>);

impl Arm64IrqInjector for Irq {
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
        self.0.send((irq, level)).map_err(|_| VmmError::NoDevice)
    }
}

struct Clock;

impl VmClock for Clock {
    fn pause_clock(&self) -> Result<u64, VmmError> {
        Ok(0)
    }
    fn resume_clock(&self, _: u64) -> Result<(), VmmError> {
        Ok(())
    }
    fn clock_offset(&self) -> u64 {
        123_400
    }
}

struct Guest {
    mem: Arc<GuestMemory>,
    bridge: Arc<VmbusBridge>,
    dispatch: Arm64HypervSpikeDispatcher,
    lines: Receiver<(u32, bool)>,
}

fn frame(imm: u16, control: u64, params: &[u64]) -> Arm64HypercallFrame {
    let mut regs = [0; 18];
    let first = if imm == 0 { 2 } else { 1 };
    regs[0] = 0x4600_0001;
    regs[first - 1] = control;
    regs[first..first + params.len()].copy_from_slice(params);
    Arm64HypercallFrame { regs, imm }
}

fn message(kind: u32, fields: &[u32]) -> Vec<u8> {
    [kind, 0].into_iter().chain(fields.iter().copied()).flat_map(u32::to_le_bytes).collect()
}

impl VcpuRegAccess for Arm64HypercallFrame {
    fn read_gpr(&self, reg: u8) -> Result<u64, VmmError> {
        Ok(self.regs[usize::from(reg)])
    }
    fn write_gpr(&mut self, reg: u8, value: u64) -> Result<(), VmmError> {
        self.regs[usize::from(reg)] = value;
        Ok(())
    }
    fn read_base(&self, _: u8) -> Result<u64, VmmError> {
        unreachable!()
    }
    fn write_base(&mut self, _: u8, _: u64) -> Result<(), VmmError> {
        unreachable!()
    }
    fn read_simd(&self, _: u8) -> Result<[u8; 16], VmmError> {
        unreachable!()
    }
    fn write_simd(&mut self, _: u8, _: [u8; 16]) -> Result<(), VmmError> {
        unreachable!()
    }
}

impl Guest {
    fn new(mode: Arm64SynicIrqMode) -> Self {
        let mem = Arc::new(GuestMemory::new_shm(0, 128 * 1024).unwrap());
        let (send, lines) = mpsc::channel();
        let (num_vcpus, intid) = match mode {
            Arm64SynicIrqMode::Ppi { intid } => (2, intid),
            Arm64SynicIrqMode::Spi { intid } => (1, intid),
        };
        let synic = Arm64UserspaceSynic::new(mem.clone(), num_vcpus, mode, Arc::new(Irq(send))).unwrap();
        let bridge = VmbusBridge::new(mem.clone(), synic.clone(), intid as u8, 384 << 30, 16 << 30).unwrap();
        let dispatch = Arm64HypervSpikeDispatcher::new(synic, bridge.clone());
        Self { mem, bridge, dispatch, lines }
    }

    fn set(&self, imm: u16, vp: u32, reg: u32, value: u64) {
        let mut f = frame(imm, 0x1_0001_0051, &[u64::MAX, 0xffff_fffe, u64::from(reg), 0, value, 0]);
        self.dispatch.dispatch_hvc(vp, &mut f);
        assert_eq!(f.regs[0], 1 << 32, "SetVpRegisters({reg:#x})");
    }

    fn get(&self, imm: u16, vp: u32, reg: u32) -> u64 {
        let mut f = frame(imm, 0x1_0001_0050, &[u64::MAX, 0xffff_fffe, u64::from(reg)]);
        let output = if imm == 0 { 6 } else { 15 };
        f.regs[output + 1] = u64::MAX;
        self.dispatch.dispatch_hvc(vp, &mut f);
        assert_eq!(f.regs[0], 1 << 32, "GetVpRegisters({reg:#x})");
        assert_eq!(f.regs[output + 1], 0);
        f.regs[output]
    }

    fn configure(&self, imm: u16, vp: u32) {
        self.set(imm, 0, HV_REGISTER_GUEST_OS_ID, GUEST_ID);
        self.set(imm, vp, HV_REGISTER_SIMP, SIMP | 1);
        self.set(imm, vp, HV_REGISTER_SIEFP, SIEFP | 1);
        self.set(imm, vp, HV_REGISTER_SCONTROL, 1);
        self.set(imm, vp, HV_REGISTER_SINT2, u64::from(self.bridge.irq()));
    }

    fn pulse(&self, expected: u32) {
        for level in [true, false] {
            assert_eq!(self.lines.recv_timeout(Duration::from_secs(2)).unwrap(), (expected, level));
        }
    }

    fn post(&self, imm: u16, msg: &[u8]) {
        let mut post = message(4, &[1, msg.len() as u32]);
        post.extend_from_slice(msg);
        self.mem.write_bytes(POST, &post).unwrap();
        assert_eq!(self.dispatch.dispatch_hvc(0, &mut frame(imm, 0x5c, &[POST, 0])), 0);
    }

    fn take_message(&self, irq: u32, pending: bool) -> Vec<u8> {
        self.pulse(irq);
        assert_eq!(self.mem.read_u32_le(MSG), Some(1));
        let header = self.mem.read_u32_le(MSG + 4).unwrap();
        assert_eq!(header >> 8, u32::from(pending));
        let mut payload = vec![0; (header & 0xff) as usize];
        self.mem.read_bytes(MSG + 16, &mut payload).unwrap();
        self.mem.write_u32_le(MSG, 0).unwrap();
        payload
    }
}

#[test]
fn filter_layout_and_discovery_match_smccc() {
    assert_eq!(size_of::<KvmSmcccFilter>(), 24);
    assert_eq!(align_of::<KvmSmcccFilter>(), 4);
    assert_eq!(std::mem::offset_of!(KvmSmcccFilter, action), 8);
    for filter in HYPERV_SMCCC_FILTERS.iter().chain(&LEGACY_FILTERS) {
        assert_eq!((filter.action, filter.pad), (2, [0; 15]));
    }
    let matches = |fid: u32| {
        HYPERV_SMCCC_FILTERS
            .iter()
            .chain(&LEGACY_FILTERS)
            .filter(|f| (f.base..f.base + f.nr_functions).contains(&fid))
            .count()
    };
    for fid in [0x8600_ff00, 0x8600_ffff, 0x4600_0001, 0xc600_0001, 0x10050, 0x10051, 0x5c, 0x5d, 0x1005d] {
        assert_eq!(matches(fid), 1);
    }
    for fid in [0x8600_feff, 0x8601_0000, 0x8000_0000, 0x8400_0000, 0xc400_0003] {
        assert_eq!(matches(fid), 0);
    }
    let g = Guest::new(PPI);
    let discover = |fid| {
        let mut f = Arm64HypercallFrame::default();
        f.regs[0] = fid;
        g.dispatch.dispatch_hvc(0, &mut f);
        f.regs
    };
    assert_eq!(discover(0x8600_ff00)[0], 2);
    assert_eq!(&discover(0x8600_ff01)[..4], &[0x4d32_ba58, 0xcd24_4764, 0x8eef_6c75, 0x1659_7024]);
    assert_eq!(discover(0x8600_ff02)[0], u64::MAX);
    assert_eq!(&discover(0x8600_ff03)[..2], &[1, 0]);
    let stats = g.dispatch.telemetry.snapshot();
    assert_eq!((stats.all.count, stats.smccc_hvc0, stats.legacy_hvc1), (4, 0, 0));
}

#[test]
fn both_abis_return_full_read_only_discovery_registers_before_guest_id() {
    let g = Guest::new(PPI);
    for (imm, output) in [(0, 6), (1, 15)] {
        for (reg, expected) in [
            (0x100, [0x000a_0000_0000_0000u64 | 20_348, 0]),
            (0x200, [0x0002_0030_0000_006c, 0x1000]),
            (0x201, [0, 0]),
            (0x202, [0x0000_0040_0000_0040, 0]),
        ] {
            let mut get = frame(imm, 0x1_0001_0050, &[u64::MAX, 0xffff_fffe, reg]);
            get.regs[output..output + 2].fill(u64::MAX);
            let mut direct = get;
            let result = g.dispatch.dispatch_hvc(0, &mut direct);
            assert_eq!(result as u16, HV_STATUS_SUCCESS, "GetVpRegisters({reg:#x})");
            assert_eq!(result, HV_HYPERCALL_REP_ONE);
            assert_eq!(direct.regs[output..output + 2], expected);
            g.dispatch.handle(0, get.regs[0] as u32, false, &mut get).unwrap();
            assert_eq!(get, direct);

            let mut set = frame(imm, 0x1_0001_0051, &[u64::MAX, 0xffff_fffe, reg, 0, 1, 0]);
            assert_eq!(g.dispatch.dispatch_hvc(0, &mut set), u64::from(HV_STATUS_ACCESS_DENIED));
        }
    }
}

#[test]
fn kvm_exit_adapter_reads_full_legacy_control_and_writes_only_result_registers() {
    let g = Guest::new(PPI);
    for (imm, output) in [(0, 6), (1, 15)] {
        let mut set = frame(imm, 0x1_0001_0051, &[u64::MAX, 0xffff_fffe, 0xa0013, 0, SIMP | 1]);
        g.dispatch.handle(1, set.regs[0] as u32, false, &mut set).unwrap();
        assert_eq!(set.regs[0], 1 << 32);
        let mut get = frame(imm, 0x1_0001_0050, &[u64::MAX, 0xffff_fffe, 0xa0013]);
        get.regs[5..].fill(u64::MAX);
        let mut expected = get.regs;
        expected[0] = 1 << 32;
        expected[output] = SIMP | 1;
        expected[output + 1] = 0;
        g.dispatch.handle(1, get.regs[0] as u32, false, &mut get).unwrap();
        assert_eq!(get.regs, expected);
    }
    let mut f = Arm64HypercallFrame::default();
    g.dispatch.handle(0, SMCCC_VENDOR_HYP_CALL_UID, true, &mut f).unwrap();
    assert_eq!(&f.regs[..4], &HYPERV_ARM64_UID.map(u64::from));
    g.dispatch.handle(0, HV_FUNC_ID, true, &mut f).unwrap();
    assert_eq!(f.regs[0], u64::MAX);
    let stats = g.dispatch.telemetry.snapshot();
    assert_eq!((stats.smccc_hvc0, stats.legacy_hvc1), (2, 2));
}

#[test]
fn both_abis_program_per_vp_synic_state_and_share_guest_id() {
    for imm in [0, 1] {
        let g = Guest::new(PPI);
        let f = frame(imm, 0x1_0001_0050, &[]);
        let call = decode_arm64_hypercall(&f);
        let abi = if imm == 0 { Arm64HypercallAbi::SmcccHvc0 } else { Arm64HypercallAbi::LegacyHvc1 };
        assert_eq!((call.abi, call.kind), (abi, Arm64CallKind::GetVpRegisters));
        g.configure(imm, 1);
        // Wire numbers are independent of the constants used for writing.
        assert_eq!(g.get(imm, 1, 0x90002), GUEST_ID);
        assert_eq!(g.get(imm, 1, 0x90003), 1);
        assert_eq!(g.get(imm, 1, 0xa0010), 1);
        assert_eq!(g.get(imm, 1, 0xa0011), 1);
        assert_eq!(g.get(imm, 1, 0xa0012), SIEFP | 1);
        assert_eq!(g.get(imm, 1, 0xa0013), SIMP | 1);
        assert_eq!(g.get(imm, 1, 0xa0002), 21);
        assert_eq!(g.get(imm, 0, 0xa0002), 1 << 16);
        assert_eq!(g.get(imm, 0, 0xa0013), 0);
        let stats = g.dispatch.telemetry.snapshot();
        assert_eq!((stats.get_vp_registers.count, stats.set_vp_registers.count), (9, 5));
        let counts = (stats.smccc_hvc0, stats.legacy_hvc1);
        assert_eq!(counts, if imm == 0 { (14, 0) } else { (0, 14) });
    }
    for index in 0..16 {
        assert_eq!(synic_msr(0xa0000 + index), Some(0x4000_0090 + index));
    }
    assert_eq!(synic_msr(0xa0015), None);
}

#[test]
fn malformed_or_unsupported_calls_fail_without_changing_state() {
    let g = Guest::new(PPI);
    let invoke = |mut f| g.dispatch.dispatch_hvc(0, &mut f);
    let mut fast = frame(0, 0x1_0001_0050, &[u64::MAX, 0xffff_fffe, 0xa0011]);
    fast.regs[0] = 0xc600_0001;
    assert_eq!(invoke(fast), 1 << 32);
    for imm in [0, 1] {
        for code in [0x007e, 0xffff] {
            assert_eq!(invoke(frame(imm, code, &[])), u64::from(HV_STATUS_INVALID_HYPERCALL_CODE));
        }
        for control in [0x51, 0x1_0051, 0x2_0001_0051, 0x0001_0001_0001_0051] {
            let f = frame(imm, control, &[u64::MAX, 0xffff_fffe, 0xa0010, 0, 1]);
            assert_eq!(invoke(f), u64::from(HV_STATUS_INVALID_HYPERCALL_INPUT));
        }
        let set = |target, reg, value| frame(imm, 0x1_0001_0051, &[u64::MAX, target, reg, 0, value]);
        assert_eq!(
            g.dispatch.dispatch_hvc(1, &mut set(1, 0x90002, GUEST_ID)),
            u64::from(HV_STATUS_ACCESS_DENIED)
        );
        assert_eq!(invoke(set(1, 0xa0010, 1)), u64::from(HV_STATUS_ACCESS_DENIED));
        assert_eq!(invoke(set(0, 0xa0011, 1)), u64::from(HV_STATUS_ACCESS_DENIED));
        assert_eq!(invoke(set(0, 0xa0013, 0x1003)), u64::from(HV_STATUS_INVALID_PARAMETER));
        assert_eq!(invoke(set(0, 0xabcdef, 1)), u64::from(HV_STATUS_INVALID_PARAMETER));
        assert_eq!(g.get(imm, 0, HV_REGISTER_SCONTROL), 0);
    }
    assert_eq!(invoke(frame(2, 0x5c, &[])), u64::MAX);
    assert_eq!(invoke(frame(0, 0x5c, &[POST])), u64::from(HV_STATUS_ACCESS_DENIED));
}

#[test]
fn userspace_synic_checks_targets_mask_and_page_bounds_and_coalesces_flags() {
    assert!(Arm64SynicIrqMode::Ppi { intid: 32 }.kvm_irq(0).is_err());
    assert!(Arm64SynicIrqMode::Spi { intid: 31 }.kvm_irq(0).is_err());
    let g = Guest::new(PPI);
    let synic = &g.dispatch.synic;
    assert_eq!(synic.post_message(1, 2, 1, &[]), Err(VmmError::NoDevice));
    g.configure(0, 1);
    assert!(synic.post_message(2, 2, 1, &[]).is_err());
    assert!(synic.post_message(1, 16, 1, &[]).is_err());
    assert!(synic.post_message(1, 2, 0, &[]).is_err());
    assert!(synic.post_message(1, 2, 1, &[0; 241]).is_err());
    assert!(synic.signal_event_flag(1, 2, 2048).is_err());
    for _ in 0..2 {
        synic.signal_event_flag(1, 2, 2047).unwrap();
    }
    g.pulse(0x0201_0015);
    assert_eq!(g.mem.read_u32_le(EVENTS + 252), Some(1 << 31));
    g.set(0, 1, HV_REGISTER_SINT2, HV_SYNIC_SINT_MASKED);
    assert_eq!(synic.signal_event_flag(1, 2, 1), Err(VmmError::NoDevice));
    // A masked SINT still permits polling a posted message.
    synic.post_message(1, 2, 1, &[9; 240]).unwrap();
    assert_eq!(g.mem.read_u32_le(MSG + 252), Some(0x0909_0909));
    g.set(0, 1, HV_REGISTER_SIMP, 0xffff_ffff_ffff_f001);
    assert_eq!(synic.post_message(1, 2, 1, &[]), Err(VmmError::Denied));
    assert!(g.lines.try_recv().is_err());
}

#[test]
fn synic_dma_exclusions_cover_message_event_and_slow_input() {
    let g = Guest::new(PPI);
    g.configure(0, 1);
    let synic = &g.dispatch.synic;
    g.mem.set_smm_dma_exclusions(false, Some((POST, 3 * 4096)));
    assert_eq!(synic.post_message(1, 2, 1, &[1]), Err(VmmError::Denied));
    assert_eq!(synic.signal_event_flag(1, 2, 10), Err(VmmError::Denied));
    let mut slow = frame(0, 0x5d, &[POST, 0]);
    assert_eq!(g.dispatch.dispatch_hvc(0, &mut slow), u64::from(HV_STATUS_INVALID_PARAMETER));
    g.mem.set_smm_dma_exclusions(false, None);
    assert_eq!(g.mem.read_u32_le(MSG), Some(0));
    assert_eq!(g.mem.read_u32_le(EVENTS), Some(0));
    assert!(g.lines.try_recv().is_err());
}

#[test]
fn aliased_event_pages_serialize_updates_from_both_vps() {
    let g = Guest::new(PPI);
    for vp in [0, 1] {
        g.configure(0, vp);
        g.set(0, vp, HV_REGISTER_SINT2, 21 | HV_SINT_POLLING);
    }
    let synic = &g.dispatch.synic;
    std::thread::scope(|scope| {
        for vp in [0, 1] {
            scope.spawn(move || {
                for flag in (vp..32).step_by(2) {
                    synic.signal_event_flag(vp, 2, flag as u16).unwrap();
                }
            });
        }
    });
    assert_eq!(g.mem.read_u32_le(EVENTS), Some(u32::MAX));
    assert!(g.lines.try_recv().is_err());
}

#[test]
fn polling_sint_publishes_payload_pending_and_flags_without_irqs() {
    let g = Guest::new(PPI);
    g.configure(0, 1);
    g.set(0, 1, HV_REGISTER_SINT2, 21 | (1 << 18));
    let synic = &g.dispatch.synic;
    synic.post_message(1, 2, 1, b"test").unwrap();
    assert_eq!(synic.post_message(1, 2, 2, b"next"), Err(VmmError::Busy));
    assert_eq!(g.mem.read_u32_le(MSG), Some(1));
    assert_eq!(g.mem.read_u32_le(MSG + 4), Some(4 | (1 << 8)));
    assert_eq!(g.mem.read_u64_le(MSG + 8), Some(1));
    assert_eq!(g.mem.read_u32_le(MSG + 16), Some(u32::from_le_bytes(*b"test")));
    synic.signal_event_flag(1, 2, 3).unwrap();
    g.set(0, 1, HV_REGISTER_SINT2, 21 | HV_SYNIC_SINT_MASKED | (1 << 18));
    synic.signal_event_flag(1, 2, 31).unwrap();
    assert_eq!(g.mem.read_u32_le(EVENTS), Some(0x8000_0008));
    assert!(g.lines.try_recv().is_err());
    g.set(0, 1, HV_REGISTER_SINT2, 21);
    synic.signal_event_flag(1, 2, 4).unwrap();
    g.pulse(0x0201_0015);
}

#[test]
fn spi_is_limited_to_single_vp_guests_while_ppi_selects_the_target() {
    let g = Guest::new(SPI);
    let (send, _) = mpsc::channel();
    assert!(matches!(
        Arm64UserspaceSynic::new(g.mem.clone(), 2, SPI, Arc::new(Irq(send))),
        Err(VmmError::BadArgument(_))
    ));
    assert!(SPI.kvm_irq(1).is_err());
    assert_eq!(SPI.kvm_irq(0), Ok(0x0100_0030));
    assert_eq!(PPI.kvm_irq(0), Ok(0x0200_0015));
    assert_eq!(PPI.kvm_irq(1), Ok(0x0201_0015));
    g.configure(1, 0);
    assert!(g.dispatch.synic.post_message(1, 2, 1, &[]).is_err());
    assert!(g.dispatch.synic.signal_event_flag(1, 2, 0).is_err());
    assert!(g.lines.try_recv().is_err());
}

#[test]
fn timesync_contact_offer_eom_open_and_ring_negotiation_via_ppi_and_spi() {
    for (imm, mode, vp, irq) in [(0, PPI, 1, 0x0201_0015), (1, SPI, 0, 0x0100_0030)] {
        let g = Guest::new(mode);
        let timesync = HvTimeSync::new(Arc::new(Clock), Arc::new(|| false));
        assert_eq!(g.bridge.register_device(timesync), Ok(1));
        // Exercise the real eventfd worker. Initiate IC negotiation from
        // the guest so the independent host timer need not run in this test.
        g.bridge.start_workers().unwrap();
        g.configure(imm, vp);
        g.post(imm, &message(14, &[VMBUS_VERSION_WIN10_V5_3, vp, 2, 0, 0x5000, 0, 0x6000, 0]));
        assert_eq!(g.take_message(irq, false), message(15, &[1, 4]));

        g.post(imm, &message(3, &[]));
        let offer = g.take_message(irq, true);
        assert_eq!(offer.len(), 196);
        assert_eq!(&offer[..8], &[1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&offer[8..24], HV_TIMESYNC_CLASS_GUID.as_bytes());
        assert_eq!(&offer[24..40], HV_TIMESYNC_INSTANCE_GUID.as_bytes());
        assert_eq!(&offer[192..196], &1u32.to_le_bytes());
        // The terminator shared SINT2 with the offer. Only EOM may retry it.
        assert!(g.lines.try_recv().is_err());
        g.set(imm, vp, HV_REGISTER_EOM, 0);
        assert_eq!(g.take_message(irq, false), message(4, &[]));

        // GPADL 101, two pages per direction (control + data).
        let mut list = message(8, &[1, 101, 0x1_0028, 4 * 4096, 0]);
        for pfn in 8u64..12 {
            list.extend(pfn.to_le_bytes());
        }
        g.post(imm, &list);
        assert_eq!(g.take_message(irq, false), message(10, &[1, 101, 0]));
        let mut open = message(5, &[1, 57, 101, vp, 2]);
        open.resize(148, 0);
        g.post(imm, &open);
        assert_eq!(g.take_message(irq, false), message(6, &[1, 57, 0]));

        // In-band packet, 16-byte descriptor, 44-byte IC negotiation,
        // four padding bytes and an eight-byte ring footer.
        let mut packet = [0u8; 72];
        packet[..8].copy_from_slice(&[6, 0, 2, 0, 8, 0, 0, 0]);
        packet[8] = 42; // transaction ID
        let ic = &mut packet[16..60];
        ic[0] = 1;
        ic[4] = 36;
        ic[18] = 16;
        ic[25] = 3; // transaction | request
        ic[28..32].copy_from_slice(&[1, 0, 1, 0]);
        ic[36] = 3;
        ic[40] = 4;
        g.mem.write_bytes(0x9000, &packet).unwrap();
        g.mem.write_u32_le(0x8000, packet.len() as u32).unwrap();
        assert_eq!(g.dispatch.dispatch_hvc(0, &mut frame(imm, 0x1_005d, &[1])), 0);
        g.pulse(irq);
        assert_eq!(g.mem.read_u32_le(EVENTS), Some(1 << 1));
        assert_eq!(g.mem.read_u32_le(0x8004), Some(72));
        assert_eq!(g.mem.read_u64_le(0xb008), Some(42));
        let mut reply = [0; 44];
        g.mem.read_bytes(0xb010, &mut reply).unwrap();
        assert_eq!(reply[25], 5); // transaction | response
        assert_eq!(&reply[36..44], &[3, 0, 0, 0, 4, 0, 0, 0]);
        assert_eq!(g.dispatch.telemetry.snapshot().post_message.count, 4);
        g.bridge.shutdown();
    }
}

#[test]
fn signal_event_micro_harness_measures_dispatch_and_checks_eventfd_kicks() {
    let g = Guest::new(PPI);
    g.set(0, 0, HV_REGISTER_GUEST_OS_ID, GUEST_ID);
    let mut event = new_eventfd().unwrap();
    let fd = event.as_raw_fd();
    let synic = &g.dispatch.synic;
    synic.register_eventfd(17, fd).unwrap();
    assert_eq!(synic.register_eventfd(17, fd), Err(VmmError::Exists));
    assert!(synic.unregister_eventfd(17, -1).is_err());
    const SAMPLES: u64 = 1024;
    for i in 0..SAMPLES {
        let mut call = frame((i & 1) as u16, 0x1_005d, &[17]);
        assert_eq!(g.dispatch.dispatch_hvc(0, &mut call), 0);
    }
    let stats = g.dispatch.telemetry.snapshot();
    assert_eq!(stats.signal_event.count, SAMPLES);
    assert_eq!((stats.smccc_hvc0, stats.legacy_hvc1), (513, 512));
    let Arm64CallStats { min_ns, mean_ns, max_ns, .. } = stats.signal_event;
    assert!((min_ns..=max_ns).contains(&mean_ns));
    eprintln!("HvCallSignalEvent userspace dispatch: {:?}", stats.signal_event);

    g.mem.write_u64_le(POST, 17).unwrap();
    let signal = |control, input| g.dispatch.dispatch_hvc(0, &mut frame(0, control, &[input]));
    assert_eq!(signal(0x5d, POST), 0); // Slow form, same eventfd
    assert_eq!(signal(0x5d, POST + 1), u64::from(HV_STATUS_INVALID_ALIGNMENT));
    assert_eq!(signal(0x5d, 0x2_0000), u64::from(HV_STATUS_INVALID_PARAMETER));
    g.mem.write_u64_le(POST, (2048 << 32) | 17).unwrap();
    assert_eq!(signal(0x5d, POST), u64::from(HV_STATUS_INVALID_PARAMETER));
    assert_eq!(signal(0x3_005d, 17), u64::from(HV_STATUS_INVALID_HYPERCALL_INPUT));
    assert_eq!(signal(0x1_005d, (1 << 32) | 17), u64::from(HV_STATUS_INVALID_CONNECTION_ID));
    let mut bytes = [0; 8];
    event.read_exact(&mut bytes).unwrap();
    assert_eq!(u64::from_ne_bytes(bytes), SAMPLES + 1);
    synic.unregister_eventfd(17, fd).unwrap();
    assert_eq!(signal(0x1_005d, 17), u64::from(HV_STATUS_INVALID_CONNECTION_ID));
    assert_eq!(event.read(&mut bytes).unwrap_err().kind(), io::ErrorKind::WouldBlock);
}

#[test]
fn telemetry_preserves_zero_duration_samples_and_integer_mean() {
    let stats = Arm64HvcTelemetry::default();
    assert_eq!(stats.snapshot().all, Arm64CallStats::default());
    let call = decode_arm64_hypercall(&frame(0, 0x1_005d, &[1]));
    for ns in [10, 0, 21] {
        stats.record(call, ns);
    }
    let expected = Arm64CallStats { count: 3, min_ns: 0, mean_ns: 10, max_ns: 21 };
    assert_eq!(stats.snapshot().all, expected);
    assert_eq!(stats.snapshot().signal_event, expected);
}
