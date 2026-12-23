// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest TSC freeze/resume across `stop`/`cont` (`KVM_VCPU_TSC_CTRL` / `KVM_VCPU_TSC_OFFSET`).
//!
//! `KVM_SET_CLOCK` only moves kvmclock. Linux prefers the raw TSC over kvmclock whenever the CPU
//! has an invariant one, and `RDTSC` never leaves the guest, so without this module a paused guest
//! sees the whole pause as one forward jump.
//!
//! Each `KVM_GET_CLOCK` reading pairs kvmclock with the host TSC of the same instant. The change of
//! TSC offset derived from the readings at pause and after `KVM_SET_CLOCK` keeps the guest TSC on
//! the same line against kvmclock, as in the kernel's `Documentation/virt/kvm/devices/vcpu.rst`,
//! so repeated pauses do not make the two clocks drift apart.
//!
//! All vCPUs get the same change while every one of them is still parked. A vCPU that ran in
//! between would see its peers' time go backwards, and KVM only keeps its masterclock (and with it
//! the stable flag of kvmclock and the Hyper-V TSC page) while all offsets were written equal.
//! That count covers every vCPU ever created, so threads that already exited are shifted as well.
//!
//! Only `stop` freezes time. `pause_peers` holds the other vCPUs for a moment while its caller
//! keeps running, which to the guest is no different from the host scheduling them late.
//!
//! What follows from that for the other guest clocks, checked against the v7.0 sources:
//! - Hyper-V reference time (`HV_X64_MSR_TIME_REF_COUNT` and the reference TSC page) is derived
//!   from kvmclock. `KVM_SET_CLOCK` makes KVM recompute the page before the next guest entry, so it
//!   stood still before this module existed, too. The page now also agrees with `RDTSC`.
//! - Synthetic timers are host timers that can fire during or after the pause. KVM compares them
//!   with the reference time again on entry and re-arms the ones that are not due.
//! - A TSC-deadline timer that fires during the pause is delivered on resume, ahead of its deadline
//!   by at most the time that was left. Guests treat that as a spurious tick: they find nothing
//!   expired and program the deadline again. LAPIC one-shot timers have always behaved like this.
//! - The ACPI PM timer counts kvmclock (`Ich9PmDevice::with_clock`) and stops as well. Where the
//!   TSC has to be left running, Linux without kvmclock may therefore give up on its TSC.
//! - The guest's wall clock falls behind by the length of the pause. The RTC follows the host, but
//!   guests only read it at boot. `HvTimeSync::resumed` corrects Hyper-V guests, others need
//!   something in the guest, such as NTP.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

use kvm_bindings::{
    KVM_CLOCK_HOST_TSC, KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, kvm_clock_data, kvm_device_attr,
};
use kvm_ioctls::{VcpuFd, VmFd};

use super::{kvm_err, kvm_iow};
use crate::error::VmmError;
use crate::os::host_counter_ticks;

// kvm-ioctls 0.25 wraps the vCPU device attributes for aarch64 only.
pub(super) const KVM_SET_DEVICE_ATTR_IOCTL: libc::Ioctl = kvm_iow::<kvm_device_attr>(0xe1);
pub(super) const KVM_GET_DEVICE_ATTR_IOCTL: libc::Ioctl = kvm_iow::<kvm_device_attr>(0xe2);
pub(super) const KVM_HAS_DEVICE_ATTR_IOCTL: libc::Ioctl = kvm_iow::<kvm_device_attr>(0xe3);

/// One `KVM_GET_CLOCK` reading.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct ClockReading {
    pub guest_ns: u64,
    /// Host TSC at the same instant. `None` when KVM cannot pair the two: before Linux 5.16, or
    /// while the host does not keep time by its TSC.
    pub host_tsc: Option<u64>,
}

/// The kvmclock ioctls. Tests replace them to check the order of a resume without `/dev/kvm`.
pub(super) trait KvmClockOps {
    fn read_clock(&self) -> Result<ClockReading, VmmError>;
    fn write_clock(&self, guest_ns: u64) -> Result<(), VmmError>;
}

impl KvmClockOps for VmFd {
    fn read_clock(&self) -> Result<ClockReading, VmmError> {
        let data = self.get_clock().map_err(kvm_err)?;
        let host_tsc = (data.flags & KVM_CLOCK_HOST_TSC != 0).then_some(data.host_tsc);
        Ok(ClockReading { guest_ns: data.clock, host_tsc })
    }

    fn write_clock(&self, guest_ns: u64) -> Result<(), VmmError> {
        // `KVM_CLOCK_REALTIME` would add the pause to the clock. No flags restore it exactly.
        let data = kvm_clock_data { clock: guest_ns, flags: 0, ..Default::default() };
        self.set_clock(&data).map_err(kvm_err)
    }
}

/// `guest_tsc - host_tsc` of one vCPU.
pub(super) trait TscOffsetOps {
    fn offset(&self) -> Result<u64, VmmError>;
    fn set_offset(&self, offset: u64) -> Result<(), VmmError>;
}

/// Duplicate of a vCPU descriptor. The vCPU thread owns the original, but the offsets of all vCPUs
/// have to be written by whoever resumes the VM, before the first vCPU runs again. Only use it while
/// that thread is parked: `KVM_RUN` holds the vCPU's lock in the kernel.
pub(super) struct VcpuTscFd(File);

impl VcpuTscFd {
    /// Returns `None` when the kernel (before Linux 5.16) has no TSC offset attribute.
    pub fn new(vcpu: &VcpuFd) -> Result<Option<Self>, VmmError> {
        // SAFETY: `vcpu` keeps its descriptor open for the duration of this borrow.
        let fd = unsafe { BorrowedFd::borrow_raw(vcpu.as_raw_fd()) };
        let this = Self(File::from(fd.try_clone_to_owned()?));
        // KVM_HAS_DEVICE_ATTR does not look at the address.
        Ok(this.device_attr(KVM_HAS_DEVICE_ATTR_IOCTL, &mut 0).is_ok().then_some(this))
    }

    fn device_attr(&self, request: libc::Ioctl, offset: &mut u64) -> Result<(), VmmError> {
        let attr = kvm_device_attr {
            group: KVM_VCPU_TSC_CTRL,
            attr: u64::from(KVM_VCPU_TSC_OFFSET),
            addr: std::ptr::from_mut(offset) as u64,
            flags: 0,
        };
        // SAFETY: KVM reads one initialized request and reads or writes the single u64 that `addr`
        // points to. Both outlive the call.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), request, &attr) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
}

impl TscOffsetOps for VcpuTscFd {
    fn offset(&self) -> Result<u64, VmmError> {
        let mut offset = 0;
        self.device_attr(KVM_GET_DEVICE_ATTR_IOCTL, &mut offset)?;
        Ok(offset)
    }

    fn set_offset(&self, mut offset: u64) -> Result<(), VmmError> {
        self.device_attr(KVM_SET_DEVICE_ATTR_IOCTL, &mut offset)
    }
}

/// What to add to every vCPU's TSC offset so that the guest TSC keeps its relation to kvmclock.
///
/// Readings are `(guest_ns, host_tsc)`. The time kvmclock already ran since it was set again (a few
/// microseconds) belongs to the guest, everything else that the host TSC counted does not.
///
/// Host cycles count as guest cycles here, which is only true without TSC scaling. That holds
/// because this VMM never issues `KVM_SET_TSC_KHZ`, and KVM's own default differs from the host
/// frequency only on hosts without a constant TSC, whose readings have no host TSC to begin with.
pub(super) fn tsc_offset_change(paused: (u64, u64), resumed: (u64, u64), tsc_khz: u32) -> u64 {
    let guest_ns = u128::from(resumed.0.saturating_sub(paused.0));
    let guest_cycles = (guest_ns * u128::from(tsc_khz) / 1_000_000) as u64;
    // Offsets are modulo 2^64, like the counter itself.
    guest_cycles.wrapping_sub(resumed.1.wrapping_sub(paused.1))
}

struct PausedTsc {
    guest_ns: u64,
    host_tsc: u64,
    /// Offsets as they were at the pause, in registration order. New ones are always derived from
    /// these, so that a `cont` that failed halfway can be repeated without shifting a vCPU twice.
    offsets: Vec<u64>,
}

/// Freezes kvmclock and the TSC of all registered vCPUs together.
pub(super) struct GuestTsc<V = VcpuTscFd> {
    vcpus: Vec<V>,
    tsc_khz: u32,
    /// Set once a vCPU cannot be shifted. Shifting only the others is worse than a jump.
    unsupported: bool,
    reported: bool,
    paused: Option<PausedTsc>,
}

impl<V> Default for GuestTsc<V> {
    fn default() -> Self {
        Self { vcpus: Vec::new(), tsc_khz: 0, unsupported: false, reported: false, paused: None }
    }
}

impl<V: TscOffsetOps> GuestTsc<V> {
    /// Add a vCPU before it first runs. `None` stands for a missing offset attribute or an unknown
    /// frequency, and leaves the TSC of the whole VM running as it did before Linux 5.16.
    pub fn register(&mut self, vcpu: Option<V>, tsc_khz: Option<u32>) {
        let khz = tsc_khz.unwrap_or(0);
        match vcpu {
            Some(vcpu) if khz != 0 => {
                self.tsc_khz = khz;
                self.vcpus.push(vcpu);
            }
            _ => {
                self.unsupported = true;
                self.report("this host kernel cannot adjust it (KVM_VCPU_TSC_OFFSET needs Linux 5.16)");
            }
        }
    }

    fn report(&mut self, why: &str) {
        if !std::mem::replace(&mut self.reported, true) {
            eprintln!(
                "guesthouse-vmm: warning: the guest TSC keeps running while the VM is paused, clocks \
                 based on it will jump forward on resume: {why}"
            );
        }
    }

    /// Read kvmclock and remember where the TSC of each vCPU has to continue. All vCPUs must be
    /// parked. Returns the kvmclock value to hand back to [`Self::resume`].
    pub fn pause(&mut self, vm: &impl KvmClockOps) -> Result<u64, VmmError> {
        self.paused = None;
        let ClockReading { guest_ns, host_tsc } = vm.read_clock()?;
        if !self.unsupported && !self.vcpus.is_empty() {
            if let Some(host_tsc) = host_tsc {
                let offsets = self.vcpus.iter().map(V::offset).collect::<Result<_, _>>()?;
                self.paused = Some(PausedTsc { guest_ns, host_tsc, offsets });
            } else {
                self.report("KVM has no host TSC for its clock (does the host keep time by the TSC?)");
            }
        }
        Ok(guest_ns)
    }

    /// Continue kvmclock and all TSCs from `paused_at`. Returns the host's monotonic time at which
    /// kvmclock had that value.
    ///
    /// On an error no vCPU may run: some offsets can be written already. Repeating the call writes
    /// all of them again.
    pub fn resume(&mut self, vm: &impl KvmClockOps, paused_at: u64) -> Result<u64, VmmError> {
        vm.write_clock(paused_at)?;
        let host_ns = host_counter_ticks();
        if let Some(paused) = self.paused.as_ref().filter(|p| p.guest_ns == paused_at) {
            // The clock runs again since the write above, so the host TSC that belongs to
            // `paused_at` is already in the past. A second reading yields a pair that does match.
            let now = vm.read_clock()?;
            if let Some(host_tsc) = now.host_tsc {
                let change = tsc_offset_change(
                    (paused.guest_ns, paused.host_tsc),
                    (now.guest_ns, host_tsc),
                    self.tsc_khz,
                );
                for (vcpu, offset) in self.vcpus.iter().zip(&paused.offsets) {
                    vcpu.set_offset(offset.wrapping_add(change))?;
                }
            } else {
                // The host gave up on its TSC during the pause. KVM compensates on its own then.
                self.report("the host stopped keeping time by its TSC during the pause");
            }
        }
        self.paused = None;
        Ok(host_ns)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::*;

    const KHZ: u32 = 3_187_200;

    /// A host whose time passes only when told to, and a little with every ioctl.
    struct Host {
        ns: Cell<u64>,
        kvmclock_epoch: Cell<u64>,
        tsc_clocksource: Cell<bool>,
        fail_reads: Cell<bool>,
        fail_write_of: Cell<Option<usize>>,
        offsets: RefCell<Vec<u64>>,
        log: RefCell<Vec<String>>,
    }

    struct Vcpu(Rc<Host>, usize);

    impl Host {
        fn new(offsets: &[u64]) -> Rc<Self> {
            Rc::new(Self {
                ns: Cell::new(50_000_000_000),
                kvmclock_epoch: Cell::new(40_000_000_000),
                tsc_clocksource: Cell::new(true),
                fail_reads: Cell::new(false),
                fail_write_of: Cell::new(None),
                offsets: RefCell::new(offsets.to_vec()),
                log: RefCell::default(),
            })
        }

        fn guest(self: &Rc<Self>) -> GuestTsc<Vcpu> {
            let mut tsc = GuestTsc::default();
            for i in 0..self.offsets.borrow().len() {
                tsc.register(Some(Vcpu(Rc::clone(self), i)), Some(KHZ));
            }
            tsc
        }

        fn pass(&self, ns: u64) {
            self.ns.set(self.ns.get() + ns);
        }

        fn tsc(&self) -> u64 {
            (u128::from(self.ns.get()) * u128::from(KHZ) / 1_000_000) as u64
        }

        fn guest_tsc(&self, vcpu: usize) -> u64 {
            self.tsc().wrapping_add(self.offsets.borrow()[vcpu])
        }

        fn kvmclock(&self) -> u64 {
            self.ns.get() - self.kvmclock_epoch.get()
        }

        fn note(&self, what: String) {
            self.log.borrow_mut().push(what);
            self.pass(1_500);
        }
    }

    impl KvmClockOps for Rc<Host> {
        fn read_clock(&self) -> Result<ClockReading, VmmError> {
            let host_tsc = self.tsc_clocksource.get().then(|| self.tsc());
            let reading = ClockReading { guest_ns: self.kvmclock(), host_tsc };
            self.note("read clock".into());
            Ok(reading)
        }

        fn write_clock(&self, guest_ns: u64) -> Result<(), VmmError> {
            self.kvmclock_epoch.set(self.ns.get() - guest_ns);
            self.note("write clock".into());
            Ok(())
        }
    }

    impl TscOffsetOps for Vcpu {
        fn offset(&self) -> Result<u64, VmmError> {
            if self.0.fail_reads.get() {
                return Err(VmmError::NoDevice);
            }
            self.0.note(format!("read {}", self.1));
            Ok(self.0.offsets.borrow()[self.1])
        }

        fn set_offset(&self, offset: u64) -> Result<(), VmmError> {
            if self.0.fail_write_of.get() == Some(self.1) {
                return Err(VmmError::NoDevice);
            }
            self.0.note(format!("write {}", self.1));
            self.0.offsets.borrow_mut()[self.1] = offset;
            Ok(())
        }
    }

    #[test]
    fn device_attr_requests_match_the_uapi_and_the_kvm_ioctl_type_the_sandbox_allows() {
        assert_eq!(KVM_SET_DEVICE_ATTR_IOCTL, 0x4018_aee1);
        assert_eq!(KVM_GET_DEVICE_ATTR_IOCTL, 0x4018_aee2);
        assert_eq!(KVM_HAS_DEVICE_ATTR_IOCTL, 0x4018_aee3);
    }

    #[test]
    fn offset_change_removes_the_pause_but_not_the_time_kvmclock_already_ran() {
        // One second at 3 GHz passed on the host, kvmclock has run 2 us of it.
        let change = tsc_offset_change((500, 10_000), (2_500, 3_000_010_000), 3_000_000);
        assert_eq!(change, 6_000u64.wrapping_sub(3_000_000_000));
        // Neither a wrapping TSC nor days of pause may lose bits.
        assert_eq!(tsc_offset_change((0, u64::MAX - 9), (0, 90), 3_000_000), 100u64.wrapping_neg());
        let month = 30 * 86_400 * 1_000_000_000u64;
        assert_eq!(tsc_offset_change((7, 0), (7 + month, 3 * month), 3_000_000), 0);
    }

    #[test]
    fn repeated_pauses_keep_every_tsc_on_its_line_against_kvmclock() {
        // The second vCPU's offset was moved by its guest and has to keep that distance.
        let host = Host::new(&[1u64.wrapping_neg() - 77, 4_000]);
        let mut tsc = host.guest();
        let line = |vcpu| {
            let cycles = (u128::from(host.kvmclock()) * u128::from(KHZ) / 1_000_000) as u64;
            host.guest_tsc(vcpu).wrapping_sub(cycles) as i64
        };
        let start = [line(0), line(1)];
        for round in 0..1_000u64 {
            host.pass(3_000_000 + round);
            let before = [host.guest_tsc(0), host.guest_tsc(1)];
            let paused_at = tsc.pause(&host).unwrap();
            host.pass(1_500_000_000 + 7 * round);
            tsc.resume(&host, paused_at).unwrap();
            for (vcpu, before) in before.into_iter().enumerate() {
                let step = host.guest_tsc(vcpu).wrapping_sub(before);
                assert!(step < 100_000, "vCPU {vcpu} jumped by {step} cycles in round {round}");
            }
            assert_eq!(host.guest_tsc(1).wrapping_sub(host.guest_tsc(0)), 4_078);
        }
        for (vcpu, start) in start.into_iter().enumerate() {
            // Rounding loses less than a nanosecond per pause.
            assert!((line(vcpu) - start).abs() <= 4 * 1_000, "vCPU {vcpu} drifted");
        }
    }

    #[test]
    fn a_resume_sets_kvmclock_first_and_reads_it_once_for_all_vcpus() {
        let host = Host::new(&[0; 3]);
        let mut tsc = host.guest();
        let paused_at = tsc.pause(&host).unwrap();
        host.log.borrow_mut().clear();
        tsc.resume(&host, paused_at).unwrap();
        assert_eq!(*host.log.borrow(), ["write clock", "read clock", "write 0", "write 1", "write 2"]);
    }

    #[test]
    fn a_resume_that_failed_halfway_can_be_repeated() {
        let host = Host::new(&[5; 3]);
        let mut tsc = host.guest();
        let before = host.guest_tsc(0);
        let paused_at = tsc.pause(&host).unwrap();
        host.pass(1_000_000_000);
        host.fail_write_of.set(Some(1));
        tsc.resume(&host, paused_at).unwrap_err();
        host.pass(1_000_000_000);
        host.fail_write_of.set(None);
        tsc.resume(&host, paused_at).unwrap();
        for vcpu in 0..3 {
            assert!(host.guest_tsc(vcpu).wrapping_sub(before) < 100_000);
            assert_eq!(host.guest_tsc(vcpu), host.guest_tsc(0));
        }
    }

    #[test]
    fn a_pause_that_failed_leaves_nothing_for_a_later_resume() {
        let host = Host::new(&[5; 2]);
        let mut tsc = host.guest();
        let stale = tsc.pause(&host).unwrap();
        host.fail_reads.set(true);
        tsc.pause(&host).unwrap_err();
        tsc.resume(&host, stale).unwrap();
        assert_eq!(*host.offsets.borrow(), [5; 2]);
    }

    #[test]
    fn without_a_host_tsc_only_kvmclock_is_restored() {
        for lost_during_pause in [false, true] {
            let host = Host::new(&[5; 2]);
            let mut tsc = host.guest();
            host.tsc_clocksource.set(lost_during_pause);
            let paused_at = tsc.pause(&host).unwrap();
            host.tsc_clocksource.set(false);
            host.pass(1_000_000_000);
            tsc.resume(&host, paused_at).unwrap();
            assert_eq!(*host.offsets.borrow(), [5; 2]);
            assert!(host.kvmclock() - paused_at < 100_000);
            assert!(tsc.reported);
        }
    }

    #[test]
    fn one_vcpu_without_an_adjustable_offset_leaves_all_of_them_alone() {
        for khz in [Some(KHZ), Some(0), None] {
            let host = Host::new(&[5; 2]);
            let mut tsc = host.guest();
            tsc.register(khz.is_none().then(|| Vcpu(Rc::clone(&host), 0)), khz);
            assert!(tsc.unsupported && tsc.reported);
            let paused_at = tsc.pause(&host).unwrap();
            host.pass(1_000_000_000);
            tsc.resume(&host, paused_at).unwrap();
            assert_eq!(*host.log.borrow(), ["read clock", "write clock"]);
            assert_eq!(*host.offsets.borrow(), [5; 2]);
        }
    }
}
