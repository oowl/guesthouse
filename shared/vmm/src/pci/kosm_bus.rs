// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Native Rust `KosmBusPci` device (`1af4:10f2`, class `08:80:00`, subsys `5258:4b42`,
//! 32 MSI-X vectors) wrapping `guesthouse-kosm-bus-host` directly with zero C FFI and
//! mapping BAR 4 SHM slices directly into Stage-2 guest physical memory.

use crate::pci::bus::{BarDef, BarKind, PciBdf, PciDevice};
use crate::pci::msix::{MSIX_CAP_SIZE, MsixState};
use crate::traits::{IoeventAddr, IoeventDataMatch, IoeventRegistry, IrqSink, Stage2Mapper};
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR_MMIO, KOSM_BUS_BAR_SHM, KOSM_BUS_BAR0_SIZE, KOSM_BUS_BAR4_DEFAULT_SIZE,
    KOSM_BUS_DOORBELL_BASE, KOSM_BUS_DOORBELL_END, KOSM_BUS_MSIX_PBA_OFFSET, KOSM_BUS_MSIX_TABLE_OFFSET,
    KOSM_BUS_MSIX_VECTORS_DEFAULT, KOSM_BUS_PAGE_SIZE, KOSM_BUS_PCI_CLASS, KOSM_BUS_PCI_DEVICE,
    KOSM_BUS_PCI_REV, KOSM_BUS_PCI_SUBSYS_DEVICE, KOSM_BUS_PCI_SUBSYS_VENDOR, KOSM_BUS_PCI_VENDOR,
    KOSM_BUS_SVC_ADMIN,
};
use kosm_bus_host::{
    AudioConfig, ClockOffsetHandler, DoorbellInfo, FsConfig, HostCallbacks, HostConfig,
    KOSM_BUS_HOST_SVC_AUDIO, KOSM_BUS_HOST_SVC_FS, KOSM_BUS_HOST_SVC_INPUT, KOSM_BUS_HOST_SVC_MEMCTRL,
    KOSM_BUS_HOST_SVC_NET, KOSM_BUS_HOST_SVC_STREAM, KosmBusHost, NetConfig, RaiseMsixHandler,
};
use std::io;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

const MSIX_CAP_OFFSET: u16 = 0x40;
const PCI_STATUS_CAP_LIST: u16 = 1 << 4;

/// Parse a Kosm-Bus service specification string (e.g. `"input+stream+fs+net+audio"`).
pub fn parse_kosm_bus_services(spec: &str) -> Result<u32, String> {
    parse_service_mask(spec)
}

/// Parse a Kosm-Bus service bitmask from a delimited list of service names
/// (`input`, `fs`, `stream`, `net`, `audio`, `memctrl`).
pub fn parse_service_mask(spec: &str) -> Result<u32, String> {
    let mut mask = 0u32;
    for token in spec.split(['+', ',', ':', '|', ' ', '\t']).filter(|s| !s.is_empty()) {
        match token {
            "input" => mask |= KOSM_BUS_HOST_SVC_INPUT,
            "fs" => mask |= KOSM_BUS_HOST_SVC_FS,
            "stream" => mask |= KOSM_BUS_HOST_SVC_STREAM,
            "net" => mask |= KOSM_BUS_HOST_SVC_NET,
            "audio" => mask |= KOSM_BUS_HOST_SVC_AUDIO,
            "memctrl" => mask |= KOSM_BUS_HOST_SVC_MEMCTRL,
            other => {
                return Err(format!(
                    "kosm-bus: unknown service '{other}' (expected input, fs, stream, net, audio, memctrl)"
                ));
            }
        }
    }
    Ok(mask)
}

/// Configuration for creating a native [`KosmBusPci`] hub with all services.
pub struct KosmBusPciConfig {
    pub bdf: PciBdf,
    pub run_dir: PathBuf,
    pub service_mask: u32,
    pub fs: Option<FsConfig>,
    pub net: Option<NetConfig>,
    pub audio: Option<AudioConfig>,
    pub clock_offset: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
}

struct MappedShmSlice {
    ptr: NonNull<u8>,
    size: usize,
    bar4_offset: u64,
    writable: bool,
}

// SAFETY: `MappedShmSlice` owns its `MAP_SHARED` mapping and keeps it alive until Drop.
unsafe impl Send for MappedShmSlice {}

unsafe impl Sync for MappedShmSlice {}

impl Drop for MappedShmSlice {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `size` originated from `libc::mmap`.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.size);
        }
    }
}

#[derive(Default)]
struct Bar0IoeventState {
    mapped_ipa: Option<u64>,
    registered: Vec<(u64, RawFd)>,
}

/// Manages optional `KVM_IOEVENTFD` doorbell registrations anchored to BAR 0's guest physical base.
struct Bar0IoeventBinding {
    ioevent: Option<Arc<dyn IoeventRegistry>>,
    state: Mutex<Bar0IoeventState>,
}

impl Bar0IoeventBinding {
    fn new(ioevent: Option<Arc<dyn IoeventRegistry>>) -> Self {
        Self { ioevent, state: Mutex::new(Bar0IoeventState::default()) }
    }

    fn set_registry(&mut self, ioevent: Arc<dyn IoeventRegistry>) {
        if self.unbind_all() {
            self.ioevent = Some(ioevent);
        }
    }

    fn bind_doorbells(&self, ipa: u64, doorbells: &[DoorbellInfo]) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.unbind_locked(&mut st) {
            // A previous address is still live. Retry its removal before any new registration.
            return;
        }
        let Some(ref ioevent) = self.ioevent else {
            st.mapped_ipa = Some(ipa);
            return;
        };

        for db in doorbells {
            if db.fd < 0 {
                continue;
            }
            if u64::from(db.bar0_offset) >= u64::from(KOSM_BUS_BAR0_SIZE) {
                eprintln!(
                    "guesthouse-vmm: kosm-bus doorbell offset 0x{:x} exceeds BAR 0 size; falling back to MMIO traps",
                    db.bar0_offset
                );
                self.unbind_locked(&mut st);
                return;
            }
            let Some(db_ipa) = ipa.checked_add(u64::from(db.bar0_offset)) else {
                eprintln!(
                    "guesthouse-vmm: kosm-bus doorbell IPA overflow at BAR 0 0x{ipa:x} + 0x{:x}; falling back to MMIO traps",
                    db.bar0_offset
                );
                self.unbind_locked(&mut st);
                return;
            };
            if let Err(err) =
                ioevent.register_ioevent(db.fd, IoeventAddr::Mmio(db_ipa), IoeventDataMatch::Any)
            {
                eprintln!(
                    "guesthouse-vmm: kosm-bus ioeventfd registration at 0x{db_ipa:x} (fd={}) failed ({err}); falling back to MMIO traps",
                    db.fd
                );
                self.unbind_locked(&mut st);
                return;
            }
            st.registered.push((db_ipa, db.fd));
        }
        st.mapped_ipa = Some(ipa);
    }

    fn unbind_all(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.unbind_locked(&mut st)
    }

    fn unbind_locked(&self, st: &mut Bar0IoeventState) -> bool {
        st.mapped_ipa = None;
        if let Some(ref ioevent) = self.ioevent {
            st.registered.retain(|&(ipa, fd)| {
                if let Err(err) =
                    ioevent.unregister_ioevent(fd, IoeventAddr::Mmio(ipa), IoeventDataMatch::Any)
                {
                    eprintln!(
                        "guesthouse-vmm: kosm-bus ioeventfd removal at {ipa:#x} (fd={fd}) failed: {err}"
                    );
                    return true;
                }
                false
            });
        }
        st.registered.is_empty()
    }

    #[cfg(test)]
    fn mapped_ipa(&self) -> Option<u64> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).mapped_ipa
    }
}

impl Drop for Bar0IoeventBinding {
    fn drop(&mut self) {
        self.unbind_all();
    }
}

/// Native Rust Kosm-Bus PCIe hub (`00:10.1`, PCI `1af4:10f2`).
pub struct KosmBusPci {
    bdf: PciBdf,
    header: [u8; 64],
    bars: [BarDef; 2],
    // Drop retries any failed removals while the host's doorbell descriptors are still open.
    bar0_ioevents: Bar0IoeventBinding,
    host: KosmBusHost,
    msix: Arc<MsixState>,
    irq_sink: Arc<dyn IrqSink>,
    stage2: Arc<dyn Stage2Mapper>,
    slices: Vec<Arc<MappedShmSlice>>,
    // (slice index, guest address) for each successful map, including failed rollbacks.
    mapped_bar4: Mutex<Vec<(usize, u64)>>,
}

impl KosmBusPci {
    /// Create a native `KosmBusPci` hub at `bdf` (typically `00:10.1`) rooted in `run_dir`
    /// using default service configs.
    pub fn create(
        bdf: PciBdf,
        run_dir: PathBuf,
        service_mask: u32,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
        clock_offset: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> io::Result<Self> {
        Self::create_with_config(
            KosmBusPciConfig {
                bdf,
                run_dir,
                service_mask,
                fs: None,
                net: None,
                audio: None,
                clock_offset: Some(clock_offset),
            },
            irq_sink,
            stage2,
        )
    }

    /// Create a native `KosmBusPci` hub with explicit [`KosmBusPciConfig`] (FS, Net, Audio,
    /// and live vTimer clock-offset callback).
    pub fn create_with_config(
        cfg: KosmBusPciConfig,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Self> {
        Self::create_with_helpers(cfg, None, None, irq_sink, stage2)
    }

    pub fn create_with_helpers(
        cfg: KosmBusPciConfig,
        net_helper_socket: Option<&std::path::Path>,
        audio_helper_socket: Option<&std::path::Path>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Self> {
        let dev = Self::create_deferred_with_helpers(
            cfg,
            net_helper_socket,
            audio_helper_socket,
            irq_sink,
            stage2,
        )?;
        dev.start_workers()?;
        Ok(dev)
    }

    /// Create a native `KosmBusPci` hub with all SHM slices, BAR 0 doorbells, listeners, and
    /// helper handshakes prepared, without spawning any background host worker threads.
    ///
    /// Call [`Self::start_workers`] after entering single-threaded OS confinement (e.g. Linux
    /// Landlock + `vmm_strict` seccomp).
    pub fn create_deferred_with_helpers(
        cfg: KosmBusPciConfig,
        net_helper_socket: Option<&std::path::Path>,
        audio_helper_socket: Option<&std::path::Path>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Self> {
        let msix = Arc::new(
            MsixState::new(
                KOSM_BUS_MSIX_VECTORS_DEFAULT as u16,
                KOSM_BUS_BAR_MMIO,
                KOSM_BUS_MSIX_TABLE_OFFSET,
                KOSM_BUS_BAR_MMIO,
                KOSM_BUS_MSIX_PBA_OFFSET,
            )
            .with_devid(cfg.bdf.requester_id()),
        );

        let msix_cb = Arc::clone(&msix);
        let irq_cb = Arc::clone(&irq_sink);
        let clock_offset = match cfg.clock_offset {
            Some(f) => ClockOffsetHandler::Rust(f),
            None => ClockOffsetHandler::None,
        };
        let callbacks = HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
                msix_cb.raise(vec as u16, irq_cb.as_ref());
            })),
            clock_offset,
        };

        let host = KosmBusHost::create_deferred_with_helpers(
            HostConfig {
                run_dir: cfg.run_dir,
                service_mask: cfg.service_mask,
                callbacks,
                fs: cfg.fs,
                net: cfg.net,
                audio: cfg.audio,
            },
            net_helper_socket,
            audio_helper_socket,
        )?;

        let mut slices = Vec::with_capacity(host.slices().len());
        for s in host.slices() {
            if s.fd < 0 || s.size == 0 {
                continue;
            }
            if s.bar4_offset.checked_add(s.size).is_none_or(|end| end > KOSM_BUS_BAR4_DEFAULT_SIZE) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("kosm-bus slice {}/{} exceeds BAR 4 aperture", s.service_id, s.slice_id),
                ));
            }
            let size = usize::try_from(s.size)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "slice size overflows usize"))?;
            // Map the Kosm-Bus admin descriptor/telemetry slice read-only in Stage-2 (and in this
            // host Stage-2 mapping) so an untrusted guest cannot mutate host-authored admin state.
            let writable = s.service_id != KOSM_BUS_SVC_ADMIN;
            let prot = if writable { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
            // SAFETY: `s.fd` is a valid SHM file descriptor owned by `host` for the lifetime of `Self`.
            let raw = unsafe { libc::mmap(core::ptr::null_mut(), size, prot, libc::MAP_SHARED, s.fd, 0) };
            if raw == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            let ptr = NonNull::new(raw.cast::<u8>())
                .ok_or_else(|| io::Error::other("mmap returned null for kosm-bus slice"))?;
            slices.push(Arc::new(MappedShmSlice { ptr, size, bar4_offset: s.bar4_offset, writable }));
        }

        let mut header = [0u8; 64];
        header[0x00..0x02].copy_from_slice(&KOSM_BUS_PCI_VENDOR.to_le_bytes());
        header[0x02..0x04].copy_from_slice(&KOSM_BUS_PCI_DEVICE.to_le_bytes());
        header[0x06..0x08].copy_from_slice(&PCI_STATUS_CAP_LIST.to_le_bytes());
        header[0x08] = KOSM_BUS_PCI_REV;
        header[0x09] = (KOSM_BUS_PCI_CLASS & 0xff) as u8;
        header[0x0a] = ((KOSM_BUS_PCI_CLASS >> 8) & 0xff) as u8;
        header[0x0b] = ((KOSM_BUS_PCI_CLASS >> 16) & 0xff) as u8;
        header[0x0e] = 0x00;
        header[0x2c..0x2e].copy_from_slice(&KOSM_BUS_PCI_SUBSYS_VENDOR.to_le_bytes());
        header[0x2e..0x30].copy_from_slice(&KOSM_BUS_PCI_SUBSYS_DEVICE.to_le_bytes());
        header[0x34] = MSIX_CAP_OFFSET as u8;

        let bars = [
            BarDef {
                index: KOSM_BUS_BAR_MMIO,
                size: u64::from(KOSM_BUS_BAR0_SIZE),
                kind: BarKind::Mem64 { prefetchable: false },
            },
            BarDef {
                index: KOSM_BUS_BAR_SHM,
                size: KOSM_BUS_BAR4_DEFAULT_SIZE,
                kind: BarKind::Mem64 { prefetchable: true },
            },
        ];

        Ok(Self {
            bdf: cfg.bdf,
            header,
            bars,
            host,
            msix,
            irq_sink,
            stage2,
            mapped_bar4: Mutex::new(Vec::with_capacity(slices.len())),
            slices,
            bar0_ioevents: Bar0IoeventBinding::new(None),
        })
    }

    /// The private link to the host, without its workers running: a hub that offers a network card on
    /// the helper at `helper_socket` and nothing else. The guest's drivers take any number of hubs,
    /// so a card more is all it sees. It's the card a NAT machine has, as its helper is a NAT too.
    #[cfg(target_os = "linux")]
    pub fn create_private_link(
        bdf: PciBdf,
        run_dir: PathBuf,
        mac: [u8; 6],
        helper_socket: &std::path::Path,
        clock_offset: Arc<dyn Fn() -> u64 + Send + Sync>,
        irq_sink: Arc<dyn IrqSink>,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Self> {
        Self::create_deferred_with_helpers(
            KosmBusPciConfig {
                bdf,
                run_dir,
                service_mask: KOSM_BUS_HOST_SVC_NET,
                fs: None,
                net: Some(NetConfig { mac, ..NetConfig::default() }),
                audio: None,
                clock_offset: Some(clock_offset),
            },
            Some(helper_socket),
            None,
            irq_sink,
            stage2,
        )
    }

    /// Start all deferred Kosm-Bus host worker threads (idempotent after first success).
    pub fn start_workers(&self) -> io::Result<()> {
        self.host.start_workers()
    }

    /// Attach an [`IoeventRegistry`] (e.g. Linux KVM `KVM_IOEVENTFD`) so BAR 0 doorbell writes
    /// wake host service queues directly in-kernel without userspace MMIO exits.
    pub fn with_ioevent(mut self, ioevent: Arc<dyn IoeventRegistry>) -> Self {
        self.bar0_ioevents.set_registry(ioevent);
        self
    }

    /// Forward VM pause/resume state changes to the underlying [`KosmBusHost`].
    pub fn vm_state_change(&self, running: bool) {
        self.host.vm_state_change(running);
    }

    /// Read and/or update the atomic Kosm-Audio mixer `(level_0_255, muted)`.
    /// Returns `None` when the Audio service is not active on this hub.
    pub fn audio_mixer(&self, desired: Option<(u8, bool)>) -> Option<(u8, bool)> {
        match desired {
            Some((level, muted)) => self.host.audio_mixer(true, level, muted),
            None => self.host.audio_mixer(false, 0, false),
        }
    }

    /// Underlying [`KosmBusHost`] reference.
    pub fn host(&self) -> &KosmBusHost {
        &self.host
    }

    fn unmap_bar4_locked(&self, mapped: &mut Vec<(usize, u64)>) {
        mapped.retain(|&(idx, ipa)| {
            if let Err(err) = self.stage2.unmap(ipa, self.slices[idx].size) {
                eprintln!("guesthouse-vmm: kosm-bus BAR 4 unmap at {ipa:#x} failed: {err}");
                return true;
            }
            false
        });
    }
}

impl Drop for KosmBusPci {
    fn drop(&mut self) {
        // Unregister KVM ioeventfds BEFORE `self.host` drops so doorbell FDs remain open during
        // `KVM_IOEVENTFD(DEASSIGN)`.
        self.bar0_ioevents.unbind_all();
        let mut guard = self.mapped_bar4.lock().unwrap_or_else(|e| e.into_inner());
        self.unmap_bar4_locked(&mut guard);
        // KVM retains its own reference for every remaining slot. HVF borrows the device
        // mapping, so a failed final HVF unmap must keep the slice alive beyond this device.
        #[cfg(target_os = "macos")]
        for &(idx, _) in guard.iter() {
            std::mem::forget(Arc::clone(&self.slices[idx]));
        }
    }
}

impl PciDevice for KosmBusPci {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        if offset < 64 {
            crate::pci::read_le_bytes(&self.header, usize::from(offset), size)
        } else if (MSIX_CAP_OFFSET..MSIX_CAP_OFFSET + MSIX_CAP_SIZE).contains(&offset) {
            self.msix.cap_read(offset - MSIX_CAP_OFFSET, size, 0)
        } else {
            0
        }
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        if (MSIX_CAP_OFFSET..MSIX_CAP_OFFSET + MSIX_CAP_SIZE).contains(&offset) {
            self.msix.cap_write(offset - MSIX_CAP_OFFSET, size, val, self.irq_sink.as_ref());
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }

    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64 {
        if bar != KOSM_BUS_BAR_MMIO {
            return 0;
        }
        let page0_end = u64::from(KOSM_BUS_PAGE_SIZE);
        let db_base = u64::from(KOSM_BUS_DOORBELL_BASE);
        let db_end = u64::from(KOSM_BUS_DOORBELL_END);
        let msix_tbl = u64::from(KOSM_BUS_MSIX_TABLE_OFFSET);
        let msix_pba = u64::from(KOSM_BUS_MSIX_PBA_OFFSET);

        if offset < page0_end {
            self.host.mmio_read(offset, size as u32)
        } else if (db_base..db_end).contains(&offset) {
            0
        } else if (msix_tbl..msix_tbl + self.msix.table_size()).contains(&offset) {
            self.msix.table_read(offset - msix_tbl, size)
        } else if (msix_pba..msix_pba + self.msix.pba_size()).contains(&offset) {
            self.msix.pba_read(offset - msix_pba, size)
        } else {
            0
        }
    }

    fn bar_write(&self, bar: u8, offset: u64, size: usize, val: u64) {
        if bar != KOSM_BUS_BAR_MMIO {
            return;
        }
        let db_end = u64::from(KOSM_BUS_DOORBELL_END);
        let msix_tbl = u64::from(KOSM_BUS_MSIX_TABLE_OFFSET);

        if offset < db_end {
            // `KosmBusHost::mmio_write` handles both Page 0 registers and Pages 1..16 doorbells.
            self.host.mmio_write(offset, val, size as u32);
        } else if (msix_tbl..msix_tbl + self.msix.table_size()).contains(&offset) {
            self.msix.table_write(offset - msix_tbl, size, val, self.irq_sink.as_ref());
        }
    }

    fn on_bar_mapped(&self, bar: u8, ipa: u64) {
        if bar == KOSM_BUS_BAR_MMIO {
            self.bar0_ioevents.bind_doorbells(ipa, self.host.doorbells());
            return;
        }
        if bar != KOSM_BUS_BAR_SHM {
            return;
        }
        let mut guard = self.mapped_bar4.lock().unwrap_or_else(|e| e.into_inner());
        self.unmap_bar4_locked(&mut guard);
        if !guard.is_empty() {
            return;
        }
        for (idx, slice) in self.slices.iter().enumerate() {
            let Some(slice_ipa) = ipa.checked_add(slice.bar4_offset) else {
                eprintln!(
                    "guesthouse-vmm: kosm-bus BAR 4 slice offset overflow at base 0x{ipa:x} + 0x{:x}",
                    slice.bar4_offset
                );
                self.unmap_bar4_locked(&mut guard);
                return;
            };
            // SAFETY: this Arc owns exactly the MAP_SHARED range passed here. The device keeps
            // its own reference, and KVM retains another for the entire lifetime of the slot.
            let result = unsafe {
                self.stage2.map_shared_slice(
                    slice.ptr.as_ptr(),
                    slice_ipa,
                    slice.size,
                    slice.writable,
                    slice.clone(),
                )
            };
            if let Err(err) = result {
                eprintln!("guesthouse-vmm: kosm-bus BAR 4 slice map at 0x{slice_ipa:x} failed: {err}");
                self.unmap_bar4_locked(&mut guard);
                return;
            }
            guard.push((idx, slice_ipa));
        }
    }

    fn on_bar_unmapped(&self, bar: u8, _old_ipa: u64) {
        if bar == KOSM_BUS_BAR_MMIO {
            self.bar0_ioevents.unbind_all();
            return;
        }
        if bar != KOSM_BUS_BAR_SHM {
            return;
        }
        let mut guard = self.mapped_bar4.lock().unwrap_or_else(|e| e.into_inner());
        self.unmap_bar4_locked(&mut guard);
    }

    fn reset(&self) {
        self.msix.reset();
        self.host.reset();
    }
}

#[cfg(test)]
mod ioevent_tests;
#[cfg(all(test, target_os = "macos"))]
mod tests;
