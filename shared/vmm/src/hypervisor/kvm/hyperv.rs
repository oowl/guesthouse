// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux KVM Hyper-V SynIC, SINT IRQ routing, eventfd and CPUID support.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use kvm_bindings::{
    CpuId, KVM_CAP_HYPERV, KVM_CAP_HYPERV_CPUID, KVM_CAP_HYPERV_DIRECT_TLBFLUSH,
    KVM_CAP_HYPERV_ENFORCE_CPUID, KVM_CAP_HYPERV_EVENTFD, KVM_CAP_HYPERV_SEND_IPI, KVM_CAP_HYPERV_SPIN,
    KVM_CAP_HYPERV_SYNIC, KVM_CAP_HYPERV_SYNIC2, KVM_CAP_HYPERV_TIME, KVM_CAP_HYPERV_TLBFLUSH,
    KVM_CAP_HYPERV_VAPIC, KVM_CAP_HYPERV_VP_INDEX, KVM_HYPERV_CONN_ID_MASK, KVM_HYPERV_EVENTFD_DEASSIGN,
    KVM_MAX_CPUID_ENTRIES, KVM_MAX_IRQ_ROUTES, KvmIrqRouting, Msrs, kvm_cpuid2, kvm_enable_cap,
    kvm_hyperv_eventfd, kvm_irqfd, kvm_msr_entry,
};
use kvm_ioctls::{Kvm, VcpuFd, VmFd};

use super::irq::{FIRST_SINT_GSI, KVM_IRQFD_IOCTL, LEGACY_ROUTES, build_kvm_irqfd, build_x86_irq_routing};
use super::{kvm_err, kvm_iow};
use crate::arch::x86_64::{CpuidEntry, cpuid_from_kvm};
use crate::devices::vmbus::synic::new_eventfd;
use crate::devices::vmbus::{
    HV_EVENT_FLAGS_BYTE_COUNT, HV_MESSAGE_SIZE, HV_MESSAGE_TYPE_NONE, HV_SYNIC_MAX_MSG_PAYLOAD,
    HV_SYNIC_SINT_COUNT, HV_X64_MSR_SCONTROL, HV_X64_MSR_SIEFP, HV_X64_MSR_SIMP, HV_X64_MSR_SINT0,
    HV_X64_MSR_SINT15, SynicBackend, SynicMsrUpdate, VMBUS_MESSAGE_SINT,
};
use crate::error::VmmError;
use crate::mem::GuestMemory;

const HV_X64_MSR_VP_INDEX: u32 = 0x4000_0002;
pub(super) const KVM_HYPERV_EVENTFD_IOCTL: libc::Ioctl = kvm_iow::<kvm_hyperv_eventfd>(0xbd);
// Linux _IOWR includes _IOC_READ in addition to the _IOW direction bit.
pub(super) const KVM_GET_SUPPORTED_HV_CPUID_IOCTL: libc::Ioctl = kvm_iow::<kvm_cpuid2>(0xc1) | (1 << 31);

/// Probed KVM Hyper-V capabilities on this host kernel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KvmHypervCaps {
    pub hyperv: bool,
    pub vapic: bool,
    pub spin: bool,
    pub time: bool,
    pub synic: bool,
    pub synic2: bool,
    pub vp_index: bool,
    pub eventfd: bool,
    pub tlbflush: bool,
    pub send_ipi: bool,
    pub cpuid: bool,
    pub direct_tlbflush: bool,
    pub enforce_cpuid: bool,
}

/// The VM operations needed for delivery. Guest DMA and route construction
/// also run in tests, with just these ioctls replaced.
pub(super) trait SynicOps: Send + Sync {
    fn set_routing(&self, routing: &KvmIrqRouting) -> Result<(), VmmError>;
    fn set_irq_line(&self, gsi: u32, level: bool) -> Result<(), VmmError>;
    fn register_irqfd_resample(&self, irqfd: RawFd, resamplefd: RawFd, gsi: u32) -> Result<(), VmmError>;
    fn unregister_irqfd(&self, irqfd: RawFd, gsi: u32) -> Result<(), VmmError>;
    fn hyperv_eventfd(&self, req: &kvm_hyperv_eventfd) -> Result<(), VmmError>;
}

fn ioctl_irqfd(vm: &VmFd, req: &kvm_irqfd) -> Result<(), VmmError> {
    // SAFETY: KVM reads an initialized request and borrows the eventfds.
    if unsafe { libc::ioctl(vm.as_raw_fd(), KVM_IRQFD_IOCTL, req) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

impl SynicOps for VmFd {
    fn set_routing(&self, routing: &KvmIrqRouting) -> Result<(), VmmError> {
        self.set_gsi_routing(routing).map_err(kvm_err)
    }

    fn set_irq_line(&self, gsi: u32, level: bool) -> Result<(), VmmError> {
        VmFd::set_irq_line(self, gsi, level).map_err(kvm_err)
    }

    fn register_irqfd_resample(&self, irqfd: RawFd, resamplefd: RawFd, gsi: u32) -> Result<(), VmmError> {
        ioctl_irqfd(self, &build_kvm_irqfd(irqfd, gsi, false, Some(resamplefd))?)
    }

    fn unregister_irqfd(&self, irqfd: RawFd, gsi: u32) -> Result<(), VmmError> {
        ioctl_irqfd(self, &build_kvm_irqfd(irqfd, gsi, true, None)?)
    }

    fn hyperv_eventfd(&self, req: &kvm_hyperv_eventfd) -> Result<(), VmmError> {
        // SAFETY: KVM reads one initialized request from a live pointer. The
        // kernel holds its own eventfd reference and never closes the caller's fd.
        if unsafe { libc::ioctl(self.as_raw_fd(), KVM_HYPERV_EVENTFD_IOCTL, req) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
}

fn sint_gsi(vp: u32, sint: u8) -> u32 {
    FIRST_SINT_GSI + vp * HV_SYNIC_SINT_COUNT as u32 + u32::from(sint)
}

#[derive(Default)]
struct SynicState {
    control: u64,
    simp_gpa: u64,
    simp_enabled: bool,
    siefp_gpa: u64,
    siefp_enabled: bool,
    sint_regs: [u64; HV_SYNIC_SINT_COUNT],
}

struct MessageIrq {
    irqfd: File,
    resamplefd: File,
    gsi: u32,
}

fn unregister_message_irqs(ops: &dyn SynicOps, irqs: &[MessageIrq]) {
    for irq in irqs {
        let _ = ops.unregister_irqfd(irq.irqfd.as_raw_fd(), irq.gsi);
    }
}

/// KVM-backed Hyper-V SynIC controller implementing [`SynicBackend`].
pub struct KvmSynicBackend {
    ops: Arc<dyn SynicOps>,
    mem: Arc<GuestMemory>,
    caps: KvmHypervCaps,
    vps: Vec<RwLock<SynicState>>,
    // The guest can alias SIMP pages across VPs. Serialize host producers
    // of the same slot number, while guest consumption remains lock-free.
    message_writers: [Mutex<()>; HV_SYNIC_SINT_COUNT],
    // Indexed by VP. Once published, these descriptors stay valid until drop.
    message_irqs: RwLock<Vec<MessageIrq>>,
    eventfds: Mutex<HashMap<u32, RawFd>>,
}

impl KvmSynicBackend {
    pub fn probe_caps(kvm: &Kvm) -> KvmHypervCaps {
        let has = |cap: u32| kvm.check_extension_raw(cap.into()) > 0;
        KvmHypervCaps {
            hyperv: has(KVM_CAP_HYPERV),
            vapic: has(KVM_CAP_HYPERV_VAPIC),
            spin: has(KVM_CAP_HYPERV_SPIN),
            time: has(KVM_CAP_HYPERV_TIME),
            synic: has(KVM_CAP_HYPERV_SYNIC),
            synic2: has(KVM_CAP_HYPERV_SYNIC2),
            vp_index: has(KVM_CAP_HYPERV_VP_INDEX),
            eventfd: has(KVM_CAP_HYPERV_EVENTFD),
            tlbflush: has(KVM_CAP_HYPERV_TLBFLUSH),
            send_ipi: has(KVM_CAP_HYPERV_SEND_IPI),
            cpuid: has(KVM_CAP_HYPERV_CPUID),
            direct_tlbflush: has(KVM_CAP_HYPERV_DIRECT_TLBFLUSH),
            enforce_cpuid: has(KVM_CAP_HYPERV_ENFORCE_CPUID),
        }
    }

    /// Prepare the controller. Call [`Self::activate_routing`] after vCPU initialization.
    pub fn new(
        vm: Arc<VmFd>,
        mem: Arc<GuestMemory>,
        num_vcpus: u32,
        caps: KvmHypervCaps,
    ) -> Result<Arc<Self>, VmmError> {
        Self::with_ops(vm, mem, num_vcpus, caps)
    }

    pub(super) fn with_ops(
        ops: Arc<dyn SynicOps>,
        mem: Arc<GuestMemory>,
        num_vcpus: u32,
        caps: KvmHypervCaps,
    ) -> Result<Arc<Self>, VmmError> {
        if num_vcpus == 0 {
            return Err(VmmError::bad_argument("SynIC requires at least one vCPU"));
        }
        if !caps.synic && !caps.synic2 {
            return Err(VmmError::unsupported("KVM Hyper-V SynIC unavailable"));
        }
        if num_vcpus as usize > (KVM_MAX_IRQ_ROUTES - LEGACY_ROUTES) / HV_SYNIC_SINT_COUNT {
            return Err(VmmError::NoResources);
        }
        Ok(Arc::new(Self {
            ops,
            mem,
            caps,
            vps: (0..num_vcpus).map(|_| RwLock::default()).collect(),
            message_writers: std::array::from_fn(|_| Mutex::new(())),
            message_irqs: RwLock::default(),
            eventfds: Mutex::default(),
        }))
    }

    #[inline]
    pub const fn caps(&self) -> KvmHypervCaps {
        self.caps
    }

    /// Install routes after all vCPUs enable SynIC, before starting the VMBus
    /// worker and releasing the vCPU start gate. Repeated calls are harmless.
    pub fn activate_routing(&self) -> Result<(), VmmError> {
        let mut active = self.message_irqs.write().unwrap_or_else(|e| e.into_inner());
        if !active.is_empty() {
            return Ok(());
        }
        // KVM builds its SINT-to-GSI map only for already enabled SynICs.
        let vps = 0..self.vps.len() as u32;
        let routes: Vec<_> = vps
            .clone()
            .flat_map(|vp| (0..HV_SYNIC_SINT_COUNT as u8).map(move |sint| (sint_gsi(vp, sint), vp, sint)))
            .collect();
        self.ops.set_routing(&build_x86_irq_routing(&routes)?)?;

        let mut irqs = Vec::with_capacity(self.vps.len());
        for vp in vps {
            irqs.push(MessageIrq {
                irqfd: new_eventfd()?,
                resamplefd: new_eventfd()?,
                gsi: sint_gsi(vp, VMBUS_MESSAGE_SINT),
            });
        }
        for (i, irq) in irqs.iter().enumerate() {
            if let Err(e) =
                self.ops.register_irqfd_resample(irq.irqfd.as_raw_fd(), irq.resamplefd.as_raw_fd(), irq.gsi)
            {
                unregister_message_irqs(self.ops.as_ref(), &irqs[..i]);
                return Err(e);
            }
        }
        *active = irqs;
        Ok(())
    }

    pub fn enable_vcpu_synic(vcpu: &VcpuFd, vcpu_idx: u32, caps: KvmHypervCaps) -> Result<(), VmmError> {
        Self::enable_vcpu_synic_with(
            vcpu_idx,
            caps,
            |cap| vcpu.enable_cap(cap).map_err(kvm_err),
            |msrs| vcpu.set_msrs(msrs).map_err(kvm_err),
        )
    }

    pub(super) fn enable_vcpu_synic_with(
        vcpu_idx: u32,
        caps: KvmHypervCaps,
        mut enable: impl FnMut(&kvm_enable_cap) -> Result<(), VmmError>,
        set_msrs: impl FnOnce(&Msrs) -> Result<usize, VmmError>,
    ) -> Result<(), VmmError> {
        if caps.enforce_cpuid {
            // Optional enforcement takes a boolean in args[0].
            let _ = enable(&kvm_enable_cap {
                cap: KVM_CAP_HYPERV_ENFORCE_CPUID,
                args: [1, 0, 0, 0],
                ..Default::default()
            });
        }
        if caps.synic2 || caps.synic {
            let cap = if caps.synic2 { KVM_CAP_HYPERV_SYNIC2 } else { KVM_CAP_HYPERV_SYNIC };
            enable(&kvm_enable_cap { cap, ..Default::default() })?;
        }
        if caps.vp_index {
            let msrs = Msrs::from_entries(&[kvm_msr_entry {
                index: HV_X64_MSR_VP_INDEX,
                data: u64::from(vcpu_idx),
                ..Default::default()
            }])
            .map_err(|_| VmmError::NoResources)?;
            if set_msrs(&msrs)? != 1 {
                return Err(VmmError::hypervisor(format!("vCPU {vcpu_idx} rejected HV_X64_MSR_VP_INDEX")));
            }
        }
        Ok(())
    }

    /// Older kernels return an empty table. Check `caps.cpuid` before using the
    /// result as a host filter on the requested guest profile.
    pub fn get_supported_hv_cpuid(vcpu: &VcpuFd) -> Result<Vec<CpuidEntry>, VmmError> {
        // kvm-ioctls 0.25 has no wrapper for KVM_GET_SUPPORTED_HV_CPUID.
        Self::get_supported_hv_cpuid_with(|cpuid| {
            // SAFETY: The FAM owns writable space for nent entries throughout the
            // call. On success KVM reduces nent to the number actually returned.
            let rc = unsafe {
                libc::ioctl(vcpu.as_raw_fd(), KVM_GET_SUPPORTED_HV_CPUID_IOCTL, cpuid.as_mut_fam_struct_ptr())
            };
            if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        })
    }

    pub(super) fn get_supported_hv_cpuid_with(
        query: impl FnOnce(&mut CpuId) -> io::Result<()>,
    ) -> Result<Vec<CpuidEntry>, VmmError> {
        let mut cpuid = CpuId::new(KVM_MAX_CPUID_ENTRIES).map_err(|_| VmmError::NoResources)?;
        if let Err(err) = query(&mut cpuid) {
            return match err.raw_os_error() {
                Some(libc::ENOSYS | libc::EINVAL | libc::ENOTTY) => Ok(Vec::new()),
                _ => Err(err.into()),
            };
        }
        Ok(cpuid_from_kvm(&cpuid))
    }

    fn vp(&self, vp: u32, sint: u8) -> Result<&RwLock<SynicState>, VmmError> {
        if usize::from(sint) >= HV_SYNIC_SINT_COUNT {
            return Err(VmmError::bad_argument("SINT out of range"));
        }
        self.vps.get(vp as usize).ok_or_else(|| VmmError::bad_argument("SynIC VP out of range"))
    }

    /// Keep the DMA guard across address validation and the entire atomic
    /// operation, so closing SMRAM can drain all previously resolved pointers.
    fn with_words<const N: usize, T>(
        &self,
        gpa: u64,
        op: impl FnOnce(&[AtomicU32; N]) -> T,
    ) -> Result<T, VmmError> {
        let _dma = self.mem.begin_dma();
        let offset = self
            .mem
            .checked_offset(gpa, size_of::<[AtomicU32; N]>())
            .ok_or_else(|| VmmError::bad_argument("SynIC access outside DMA-accessible RAM"))?;
        // SAFETY: checked_offset validated the entire range in this live mapping.
        // RAM spans are page aligned, and both slot and flag word offsets are
        // multiples of four. All SynIC accesses use the same atomic word width,
        // even if the guest aliases message and event pages.
        debug_assert!(offset.is_multiple_of(align_of::<AtomicU32>()));
        let words = unsafe { &*self.mem.host_ptr().add(offset).cast::<[AtomicU32; N]>() };
        Ok(op(words))
    }

    /// A SynIC page starts out zeroed, and with `KVM_CAP_HYPERV_SYNIC2` KVM leaves that to us.
    /// The guest may put it where RAM still holds data from before a restart. A message slot whose
    /// type is not zero counts as taken, and synthetic timers would never get through.
    fn clear_page(&self, gpa: u64) {
        // Like KVM, let a guest point outside of RAM. Nothing is delivered there.
        let _ = self.with_words::<1024, _>(gpa, |words| {
            for word in words {
                word.store(0, Ordering::Relaxed);
            }
        });
    }

    fn raise_sint(&self, vp: u32, sint: u8) -> Result<(), VmmError> {
        let gsi = sint_gsi(vp, sint);
        self.ops.set_irq_line(gsi, true)?;
        self.ops.set_irq_line(gsi, false)
    }

    fn eventfd_request(&self, conn_id: u32, fd: RawFd, flags: u32) -> Result<kvm_hyperv_eventfd, VmmError> {
        if fd < 0 || conn_id & !KVM_HYPERV_CONN_ID_MASK != 0 {
            return Err(VmmError::bad_argument("invalid Hyper-V eventfd or connection ID"));
        }
        if !self.caps.eventfd {
            return Err(VmmError::unsupported("KVM_CAP_HYPERV_EVENTFD unavailable"));
        }
        Ok(kvm_hyperv_eventfd { conn_id, fd, flags, padding: [0; 3] })
    }
}

impl SynicBackend for KvmSynicBackend {
    fn num_vcpus(&self) -> Option<u32> {
        Some(self.vps.len() as u32)
    }

    fn eom_resample_fds(&self) -> Vec<(u32, RawFd)> {
        let irqs = self.message_irqs.read().unwrap_or_else(|e| e.into_inner());
        irqs.iter().enumerate().map(|(vp, irq)| (vp as u32, irq.resamplefd.as_raw_fd())).collect()
    }

    fn post_message(&self, vp_index: u32, sint: u8, msg_type: u32, payload: &[u8]) -> Result<(), VmmError> {
        const SLOT_WORDS: usize = HV_MESSAGE_SIZE / 4;
        const PENDING: u32 = 1 << 8; // flags byte at offset 5, bit 0
        if msg_type == HV_MESSAGE_TYPE_NONE || payload.len() > HV_SYNIC_MAX_MSG_PAYLOAD {
            return Err(VmmError::bad_argument("invalid SynIC message type or payload length"));
        }
        let vp = self.vp(vp_index, sint)?;
        {
            let _writer = self.message_writers[usize::from(sint)].lock().unwrap_or_else(|e| e.into_inner());
            let state = vp.read().unwrap_or_else(|e| e.into_inner());
            if state.control & 1 == 0 || !state.simp_enabled || state.simp_gpa == 0 {
                return Err(VmmError::NoDevice);
            }
            let gpa = state.simp_gpa + u64::from(sint) * HV_MESSAGE_SIZE as u64;
            let posted = self.with_words::<SLOT_WORDS, _>(gpa, |words| {
                if words[0].load(Ordering::Acquire) != HV_MESSAGE_TYPE_NONE {
                    words[1].fetch_or(PENDING, Ordering::AcqRel);
                    // The guest may have cleared the type before seeing PENDING.
                    // In that case publish now, as no EOM may be forthcoming.
                    if words[0].load(Ordering::Acquire) != HV_MESSAGE_TYPE_NONE {
                        return false;
                    }
                }
                let mut slot = [0u8; HV_MESSAGE_SIZE];
                slot[4] = payload.len() as u8;
                slot[8..16].copy_from_slice(&u64::from(vp_index).to_le_bytes());
                slot[16..16 + payload.len()].copy_from_slice(payload);
                let (data, _) = slot.as_chunks::<4>();
                for (word, bytes) in words[1..].iter().zip(&data[1..]) {
                    word.store(u32::from_le_bytes(*bytes), Ordering::Relaxed);
                }
                // The guest owns the slot as soon as it sees the nonzero type.
                words[0].store(msg_type, Ordering::Release);
                true
            })?;
            if !posted {
                return Err(VmmError::Busy);
            }
        }
        if sint == VMBUS_MESSAGE_SINT
            && let Some(irq) =
                self.message_irqs.read().unwrap_or_else(|e| e.into_inner()).get(vp_index as usize)
        {
            // KVM consumes EOM in-kernel and signals the paired resamplefd.
            (&irq.irqfd).write_all(&1u64.to_ne_bytes())?;
            return Ok(());
        }
        self.raise_sint(vp_index, sint)
    }

    fn signal_event_flag(&self, vp_index: u32, sint: u8, flag: u16) -> Result<(), VmmError> {
        if usize::from(flag) >= HV_EVENT_FLAGS_BYTE_COUNT * 8 {
            return Err(VmmError::bad_argument("SynIC event flag out of range"));
        }
        let vp = self.vp(vp_index, sint)?;
        let changed = {
            let state = vp.read().unwrap_or_else(|e| e.into_inner());
            if state.control & 1 == 0 || !state.siefp_enabled || state.siefp_gpa == 0 {
                return Err(VmmError::NoDevice);
            }
            let gpa = state.siefp_gpa
                + u64::from(sint) * HV_EVENT_FLAGS_BYTE_COUNT as u64
                + u64::from(flag / 32) * 4;
            let bit = 1u32 << (flag % 32);
            self.with_words::<1, _>(gpa, |word| word[0].fetch_or(bit, Ordering::AcqRel) & bit == 0)?
        };
        if changed {
            self.raise_sint(vp_index, sint)?;
        }
        Ok(())
    }

    fn register_eventfd(&self, conn_id: u32, fd: RawFd) -> Result<(), VmmError> {
        let req = self.eventfd_request(conn_id, fd, 0)?;
        let mut active = self.eventfds.lock().unwrap_or_else(|e| e.into_inner());
        if active.contains_key(&conn_id) {
            return Err(VmmError::Exists);
        }
        self.ops.hyperv_eventfd(&req)?;
        active.insert(conn_id, fd);
        Ok(())
    }

    fn unregister_eventfd(&self, conn_id: u32, fd: RawFd) -> Result<(), VmmError> {
        let req = self.eventfd_request(conn_id, fd, KVM_HYPERV_EVENTFD_DEASSIGN)?;
        let mut active = self.eventfds.lock().unwrap_or_else(|e| e.into_inner());
        // KVM deassigns by ID alone. Reject stale callers before the ioctl.
        if active.get(&conn_id) != Some(&fd) {
            return Err(VmmError::bad_argument("Hyper-V eventfd registration not found"));
        }
        self.ops.hyperv_eventfd(&req)?;
        active.remove(&conn_id);
        Ok(())
    }

    fn on_synic_msr(&self, update: SynicMsrUpdate) {
        let Some(vp) = self.vps.get(update.vcpu_idx as usize) else {
            return;
        };
        let mut state = vp.write().unwrap_or_else(|e| e.into_inner());
        match update.msr {
            HV_X64_MSR_SCONTROL | HV_X64_MSR_SIMP | HV_X64_MSR_SIEFP => {
                // Each KVM exit contains a coherent snapshot of all three MSRs.
                state.control = update.control;
                for (old, enabled, new) in [
                    (state.simp_gpa, state.simp_enabled, update.msg_page),
                    (state.siefp_gpa, state.siefp_enabled, update.evt_page),
                ] {
                    if new & 1 != 0 && !(enabled && old == new & !0xfff) {
                        self.clear_page(new & !0xfff);
                    }
                }
                state.simp_gpa = update.msg_page & !0xfff;
                state.simp_enabled = update.msg_page & 1 != 0;
                state.siefp_gpa = update.evt_page & !0xfff;
                state.siefp_enabled = update.evt_page & 1 != 0;
            }
            HV_X64_MSR_SINT0..=HV_X64_MSR_SINT15 => {
                // KVM manages SINT vectors and masking internally. Explicit
                // SINT notifications use control for the register value.
                state.sint_regs[(update.msr - HV_X64_MSR_SINT0) as usize] = update.control;
            }
            _ => {} // EOM is a retry notification for the bridge, with no change to the pages.
        }
    }

    fn reset(&self) {
        // Taking the write lock also waits for a post into the old page.
        for vp in &self.vps {
            *vp.write().unwrap_or_else(|e| e.into_inner()) = SynicState::default();
        }
    }
}

impl Drop for KvmSynicBackend {
    fn drop(&mut self) {
        let irqs = self.message_irqs.get_mut().unwrap_or_else(|e| e.into_inner());
        unregister_message_irqs(self.ops.as_ref(), irqs);
        let active = self.eventfds.get_mut().unwrap_or_else(|e| e.into_inner());
        for (conn_id, fd) in active.drain() {
            let _ = self.ops.hyperv_eventfd(&kvm_hyperv_eventfd {
                conn_id,
                fd,
                flags: KVM_HYPERV_EVENTFD_DEASSIGN,
                padding: [0; 3],
            });
        }
    }
}
