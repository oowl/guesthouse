// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

mod hardening;
#[cfg(target_os = "linux")]
mod linux;
mod services;

use super::*;
use crate::ffi::{
    KosmBusAudioConfig, KosmBusDoorbellInfo, KosmBusFsConfig, KosmBusHostConfig, KosmBusNetConfig,
    KosmBusNetGuestFwd, KosmBusNetHostFwd, KosmBusSliceInfo, kosm_bus_host_audio_mixer, kosm_bus_host_create,
    kosm_bus_host_destroy, kosm_bus_host_doorbell_kick, kosm_bus_host_list_doorbells,
    kosm_bus_host_list_slices, kosm_bus_host_mmio_read, kosm_bus_host_mmio_write, kosm_bus_host_reset,
    kosm_bus_host_vm_state_change,
};
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_ADMIN_MAGIC, KOSM_BUS_BAR4_DEFAULT_SIZE, KOSM_BUS_F_CLOCK_SYNC, KOSM_BUS_F_MSIX,
    KOSM_BUS_F_SHM_BAR4, KOSM_BUS_F_SVC_ADMIN, KOSM_BUS_F_SVC_INPUT, KOSM_BUS_F_SVC_STREAM,
    KOSM_BUS_HOST_PAUSED, KOSM_BUS_HOST_READY, KOSM_BUS_MAGIC, KOSM_BUS_PROTO_VER,
    KOSM_BUS_REG_ACK_FEATURES_LO, KOSM_BUS_REG_DEVICE_STATUS, KOSM_BUS_REG_FEATURES_LO, KOSM_BUS_REG_MAGIC,
    KOSM_BUS_REG_NUM_SERVICES, KOSM_BUS_REG_PROTO_VER, KOSM_BUS_REG_SHM_BAR4_SIZE, KOSM_BUS_REG_SVC_ARG0_LO,
    KOSM_BUS_REG_SVC_CMD, KOSM_BUS_REG_SVC_SELECT, KOSM_BUS_REG_SVC_STATUS, KOSM_BUS_REG_VTIMER_OFFSET,
    KOSM_BUS_REG_VTIMER_OFFSET_HI, KOSM_BUS_REG_VTIMER_OFFSET_LO, KOSM_BUS_STATUS_GUEST_OK,
    KOSM_BUS_STATUS_HOST_READY, KOSM_BUS_STATUS_PAUSED, KOSM_BUS_SVC_CMD_BIND_RING,
    KOSM_BUS_SVC_CMD_DISABLE_SVC, KOSM_BUS_SVC_CMD_ENABLE_SVC, KOSM_BUS_SVC_CMD_RESET_SVC,
    KOSM_BUS_SVC_COUNT_V1, KOSM_BUS_SVC_F_BAR4_SHM, KOSM_BUS_SVC_F_ENABLED, KOSM_BUS_SVC_F_ISOLATED_FD,
    KOSM_BUS_SVC_STATE_ACTIVE, KOSM_BUS_SVC_STATE_OFFLINE, KOSM_BUS_SVC_STATE_READY,
    KOSM_BUS_SVC_STATUS_EINVAL, KOSM_BUS_SVC_STATUS_ENOENT, KOSM_BUS_SVC_STATUS_ENOSYS,
    KOSM_BUS_SVC_STATUS_OK, KOSM_FS_CTRL_OFF, KosmAdminPage, KosmAudioHeader, KosmFsCtrlHeader,
    KosmNetHeader, KosmRingHdr, svc_dir_offset,
};
use std::ffi::{CStr, CString, c_char};
use std::mem::{align_of, offset_of, size_of};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;
use std::sync::Condvar;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct TempRunDir(PathBuf);

impl TempRunDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        // Keep path short (< 60 bytes) so Unix socket sun_path stays well under 104 bytes.
        let dir = PathBuf::from(format!(
            "/tmp/kbh_{}_{}_{}",
            label,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp run_dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct MsixRecorder {
    counts: Mutex<[u64; 64]>,
    cv: Condvar,
}

impl MsixRecorder {
    fn new() -> Arc<Self> {
        Arc::new(Self { counts: Mutex::new([0; 64]), cv: Condvar::new() })
    }

    fn record(&self, vec: u32) {
        if let Ok(mut g) = self.counts.lock() {
            if (vec as usize) < g.len() {
                g[vec as usize] += 1;
            }
            self.cv.notify_all();
        }
    }

    fn count(&self, vec: u32) -> u64 {
        self.counts.lock().unwrap()[vec as usize]
    }

    fn wait_at_least(&self, vec: u32, min_count: u64, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut g = self.counts.lock().unwrap();
        while g[vec as usize] < min_count {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, res) = self.cv.wait_timeout(g, rem).unwrap();
            g = next;
            if res.timed_out() {
                break;
            }
        }
        g[vec as usize]
    }
}

struct MappedView {
    ptr: *mut u8,
    len: usize,
}

unsafe impl Send for MappedView {}
unsafe impl Sync for MappedView {}

impl MappedView {
    fn map_fd(fd: RawFd, len: usize) -> Self {
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap failed: {}", io::Error::last_os_error());
        Self { ptr: ptr.cast(), len }
    }

    fn ring_hdr(&self, offset: usize) -> &KosmRingHdr {
        assert!(offset + size_of::<KosmRingHdr>() <= self.len);
        unsafe { &*self.ptr.add(offset).cast::<KosmRingHdr>() }
    }

    fn admin_page(&self) -> &KosmAdminPage {
        assert!(size_of::<KosmAdminPage>() <= self.len);
        unsafe { &*self.ptr.cast::<KosmAdminPage>() }
    }

    fn fs_ctrl_header(&self) -> &KosmFsCtrlHeader {
        let off = KOSM_FS_CTRL_OFF as usize;
        assert!(off + size_of::<KosmFsCtrlHeader>() <= self.len);
        unsafe { &*self.ptr.add(off).cast::<KosmFsCtrlHeader>() }
    }

    fn net_header(&self) -> &KosmNetHeader {
        assert!(size_of::<KosmNetHeader>() <= self.len);
        unsafe { &*self.ptr.cast::<KosmNetHeader>() }
    }

    fn audio_header(&self) -> &KosmAudioHeader {
        assert!(size_of::<KosmAudioHeader>() <= self.len);
        unsafe { &*self.ptr.cast::<KosmAudioHeader>() }
    }
}

impl Drop for MappedView {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

fn make_host(
    run_dir: &Path,
    service_mask: u32,
    msix: Arc<MsixRecorder>,
    clock_val: Arc<AtomicU64>,
) -> KosmBusHost {
    let m = Arc::clone(&msix);
    let c = Arc::clone(&clock_val);
    KosmBusHost::create(HostConfig {
        run_dir: run_dir.to_path_buf(),
        service_mask,
        callbacks: HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.record(v))),
            clock_offset: ClockOffsetHandler::Rust(Arc::new(move || c.load(Ordering::Relaxed))),
        },
        fs: None,
        net: None,
        audio: None,
    })
    .expect("create KosmBusHost")
}

#[test]
fn mmio_service_directory_and_admin_clock_resume() {
    let dir = TempRunDir::new("mmio");
    let msix = MsixRecorder::new();
    let clock = Arc::new(AtomicU64::new(0x1122_3344_5566_7788));
    let host = make_host(
        dir.path(),
        KOSM_BUS_HOST_SVC_INPUT | KOSM_BUS_HOST_SVC_STREAM,
        Arc::clone(&msix),
        Arc::clone(&clock),
    );

    // Global identification & geometry registers
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_MAGIC), 4), u64::from(KOSM_BUS_MAGIC));
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_PROTO_VER), 4), u64::from(KOSM_BUS_PROTO_VER));
    assert_eq!(
        host.mmio_read(u64::from(KOSM_BUS_REG_DEVICE_STATUS), 4),
        u64::from(KOSM_BUS_STATUS_HOST_READY)
    );
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_NUM_SERVICES), 4), u64::from(KOSM_BUS_SVC_COUNT_V1));
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_SHM_BAR4_SIZE), 8), KOSM_BUS_BAR4_DEFAULT_SIZE);

    // Features negotiation masks out unsupported bits
    let offered = host.mmio_read(u64::from(KOSM_BUS_REG_FEATURES_LO), 8);
    assert_ne!(offered & KOSM_BUS_F_MSIX, 0);
    assert_ne!(offered & KOSM_BUS_F_SHM_BAR4, 0);
    assert_ne!(offered & KOSM_BUS_F_CLOCK_SYNC, 0);
    assert_ne!(offered & KOSM_BUS_F_SVC_ADMIN, 0);
    assert_ne!(offered & KOSM_BUS_F_SVC_INPUT, 0);
    assert_ne!(offered & KOSM_BUS_F_SVC_STREAM, 0);

    host.mmio_write(u64::from(KOSM_BUS_REG_ACK_FEATURES_LO), u64::MAX, 8);
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_ACK_FEATURES_LO), 8), offered);

    // Guest marks GUEST_OK while host keeps HOST_READY
    host.mmio_write(u64::from(KOSM_BUS_REG_DEVICE_STATUS), u64::from(KOSM_BUS_STATUS_GUEST_OK), 4);
    assert_eq!(
        host.mmio_read(u64::from(KOSM_BUS_REG_DEVICE_STATUS), 4),
        u64::from(KOSM_BUS_STATUS_HOST_READY | KOSM_BUS_STATUS_GUEST_OK)
    );

    // Paired LO/HI and 64-bit VTIMER_OFFSET reads
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_VTIMER_OFFSET), 8), 0x1122_3344_5566_7788);
    let lo = host.mmio_read(u64::from(KOSM_BUS_REG_VTIMER_OFFSET_LO), 4);
    let hi = host.mmio_read(u64::from(KOSM_BUS_REG_VTIMER_OFFSET_HI), 4);
    assert_eq!(lo | (hi << 32), 0x1122_3344_5566_7788);

    // Service Directory entries: Input (2), Stream (4), offline FS (3)
    let stream_dir = u64::from(svc_dir_offset(KOSM_BUS_SVC_STREAM).unwrap());
    assert_eq!(host.mmio_read(stream_dir, 4), u64::from(KOSM_BUS_SVC_STREAM));
    let stream_flags = host.mmio_read(stream_dir + 8, 4) as u32;
    assert_ne!(stream_flags & KOSM_BUS_SVC_F_ENABLED, 0);
    assert_ne!(stream_flags & KOSM_BUS_SVC_F_BAR4_SHM, 0);
    assert_ne!(stream_flags & KOSM_BUS_SVC_F_ISOLATED_FD, 0);
    assert_eq!(host.mmio_read(stream_dir + 12, 4), u64::from(KOSM_BUS_SVC_STATE_READY));
    assert_eq!(host.mmio_read(stream_dir + 16, 2), u64::from(KOSM_STREAM_NUM_QUEUES));
    assert_eq!(host.mmio_read(stream_dir + 18, 2), 10); // msix_base
    assert_eq!(host.mmio_read(stream_dir + 20, 2), 6); // msix_count
    assert_eq!(host.mmio_read(stream_dir + 22, 2), 5); // doorbell_page = svc_id + 1
    assert_eq!(host.mmio_read(stream_dir + 24, 8), KOSM_BUS_BAR4_STREAM_OFFSET);
    assert_eq!(host.mmio_read(stream_dir + 32, 8), KOSM_BUS_BAR4_STREAM_SIZE);

    let fs_dir = u64::from(svc_dir_offset(KOSM_BUS_SVC_FS).unwrap());
    assert_eq!(host.mmio_read(fs_dir + 8, 4), 0);
    assert_eq!(host.mmio_read(fs_dir + 12, 4), u64::from(KOSM_BUS_SVC_STATE_OFFLINE));

    // SVC_CMD state transitions
    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_SELECT), u64::from(KOSM_BUS_SVC_STREAM), 4);
    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_CMD), u64::from(KOSM_BUS_SVC_CMD_ENABLE_SVC), 4);
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_SVC_STATUS), 4), u64::from(KOSM_BUS_SVC_STATUS_OK));
    assert_eq!(host.mmio_read(stream_dir + 12, 4), u64::from(KOSM_BUS_SVC_STATE_ACTIVE));

    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_ARG0_LO), 9, 8);
    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_CMD), u64::from(KOSM_BUS_SVC_CMD_BIND_RING), 4);
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_SVC_STATUS), 4), u64::from(KOSM_BUS_SVC_STATUS_OK));

    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_ARG0_LO), 10, 8);
    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_CMD), u64::from(KOSM_BUS_SVC_CMD_BIND_RING), 4);
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_SVC_STATUS), 4), u64::from(KOSM_BUS_SVC_STATUS_EINVAL));

    let epoch_before = host.mmio_read(stream_dir + 48, 4);
    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_CMD), u64::from(KOSM_BUS_SVC_CMD_RESET_SVC), 4);
    assert_eq!(host.mmio_read(stream_dir + 48, 4), epoch_before + 1);
    assert_eq!(host.mmio_read(stream_dir + 12, 4), u64::from(KOSM_BUS_SVC_STATE_READY));

    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_CMD), u64::from(KOSM_BUS_SVC_CMD_DISABLE_SVC), 4);
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_SVC_STATUS), 4), u64::from(KOSM_BUS_SVC_STATUS_OK));

    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_CMD), 99, 4);
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_SVC_STATUS), 4), u64::from(KOSM_BUS_SVC_STATUS_ENOSYS));

    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_SELECT), u64::from(KOSM_BUS_SVC_FS), 4);
    host.mmio_write(u64::from(KOSM_BUS_REG_SVC_CMD), u64::from(KOSM_BUS_SVC_CMD_ENABLE_SVC), 4);
    assert_eq!(host.mmio_read(u64::from(KOSM_BUS_REG_SVC_STATUS), 4), u64::from(KOSM_BUS_SVC_STATUS_ENOENT));

    // Verify slices & admin page clock seqlock update on vm_state_change(true)
    assert_eq!(host.slices().len(), 4);
    assert_eq!(host.doorbells().len(), KOSM_STREAM_NUM_QUEUES as usize);
    let admin_slice = host.slices().iter().find(|s| s.service_id == KOSM_BUS_SVC_ADMIN).expect("admin slice");
    let admin_map = MappedView::map_fd(admin_slice.fd, admin_slice.size as usize);
    let admin_page = admin_map.admin_page();
    assert_eq!(admin_page.magic.load(Ordering::Acquire), KOSM_BUS_ADMIN_MAGIC);
    assert_eq!(admin_page.active_features.load(Ordering::Acquire), offered);

    host.vm_state_change(false);
    assert_ne!(
        host.mmio_read(u64::from(KOSM_BUS_REG_DEVICE_STATUS), 4) & u64::from(KOSM_BUS_STATUS_PAUSED),
        0
    );
    assert_eq!(admin_page.host_state.load(Ordering::Acquire), KOSM_BUS_HOST_PAUSED);

    clock.store(0xfeed_face_cafe_babe, Ordering::Relaxed);
    host.vm_state_change(true);
    assert_eq!(
        host.mmio_read(u64::from(KOSM_BUS_REG_DEVICE_STATUS), 4) & u64::from(KOSM_BUS_STATUS_PAUSED),
        0
    );
    assert_eq!(admin_page.host_state.load(Ordering::Acquire), KOSM_BUS_HOST_READY);
    let sample = admin_page.read_clock(8).expect("clock sample after resume");
    assert_eq!(sample.vtimer_offset, 0xfeed_face_cafe_babe);
    assert!(sample.host_counter > 0);
    assert!(sample.counter_frequency > 0);
    assert_eq!(msix.count(u32::from(KOSM_BUS_MSIX_ADMIN)), 1);
}

#[test]
fn c_ffi_lifecycle_error_reporting_and_header_abi_parity() {
    // 1. Error reporting with null config & nonexistent run_dir
    let mut err_buf = [0 as c_char; 256];
    let null_host = unsafe { kosm_bus_host_create(std::ptr::null(), err_buf.as_mut_ptr(), err_buf.len()) };
    assert!(null_host.is_null());
    let err_msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }.to_str().unwrap();
    assert!(err_msg.contains("null"), "unexpected error msg: {err_msg}");

    let bad_dir = CString::new("/nonexistent/kosm_bus_host_dir_12345").unwrap();
    let bad_cfg = KosmBusHostConfig {
        run_dir: bad_dir.as_ptr(),
        service_mask: KOSM_BUS_HOST_SVC_INPUT,
        _reserved: 0,
        raise_msix: None,
        clock_offset: None,
        opaque: std::ptr::null_mut(),
        fs: std::ptr::null(),
        net: std::ptr::null(),
        audio: std::ptr::null(),
    };
    let bad_host = unsafe { kosm_bus_host_create(&bad_cfg, err_buf.as_mut_ptr(), err_buf.len()) };
    assert!(bad_host.is_null());
    let err_msg2 = unsafe { CStr::from_ptr(err_buf.as_ptr()) }.to_str().unwrap();
    assert!(!err_msg2.is_empty());

    // 2. Full C FFI create -> list -> mmio -> doorbell -> vm_state_change -> reset -> destroy
    struct FfiCtx {
        admin_irqs: AtomicU64,
        offset: AtomicU64,
    }
    unsafe extern "C" fn c_raise_msix(opaque: *mut c_void, vector: u32) {
        let ctx = unsafe { &*opaque.cast::<FfiCtx>() };
        if vector == u32::from(KOSM_BUS_MSIX_ADMIN) {
            ctx.admin_irqs.fetch_add(1, Ordering::Relaxed);
        }
    }
    unsafe extern "C" fn c_clock_offset(opaque: *mut c_void) -> u64 {
        let ctx = unsafe { &*opaque.cast::<FfiCtx>() };
        ctx.offset.load(Ordering::Relaxed)
    }

    let dir = TempRunDir::new("ffi");
    let c_dir = CString::new(dir.path().as_os_str().as_bytes()).unwrap();
    let ctx = FfiCtx { admin_irqs: AtomicU64::new(0), offset: AtomicU64::new(0x1234_5678_9abc_def0) };
    let cfg = KosmBusHostConfig {
        run_dir: c_dir.as_ptr(),
        service_mask: KOSM_BUS_HOST_SVC_INPUT | KOSM_BUS_HOST_SVC_STREAM,
        _reserved: 0,
        raise_msix: Some(c_raise_msix),
        clock_offset: Some(c_clock_offset),
        opaque: (&ctx as *const FfiCtx).cast_mut().cast(),
        fs: std::ptr::null(),
        net: std::ptr::null(),
        audio: std::ptr::null(),
    };
    let host = unsafe { kosm_bus_host_create(&cfg, err_buf.as_mut_ptr(), err_buf.len()) };
    assert!(!host.is_null(), "create failed: {:?}", unsafe { CStr::from_ptr(err_buf.as_ptr()) });

    let total_slices = unsafe { kosm_bus_host_list_slices(host, std::ptr::null_mut(), 0) };
    assert_eq!(total_slices, 4);
    let mut slices = [KosmBusSliceInfo { fd: -1, bar4_offset: 0, size: 0, service_id: 0, slice_id: 0 }; 8];
    let written_slices = unsafe { kosm_bus_host_list_slices(host, slices.as_mut_ptr(), slices.len()) };
    assert_eq!(written_slices, 4);

    let total_dbs = unsafe { kosm_bus_host_list_doorbells(host, std::ptr::null_mut(), 0) };
    assert_eq!(total_dbs, KOSM_STREAM_NUM_QUEUES as usize);
    let mut dbs = [KosmBusDoorbellInfo { fd: -1, service_id: 0, queue_id: 0, bar0_offset: 0 }; 16];
    let written_dbs = unsafe { kosm_bus_host_list_doorbells(host, dbs.as_mut_ptr(), dbs.len()) };
    assert_eq!(written_dbs, KOSM_STREAM_NUM_QUEUES as usize);

    assert_eq!(
        unsafe { kosm_bus_host_mmio_read(host, u64::from(KOSM_BUS_REG_MAGIC), 4) },
        u64::from(KOSM_BUS_MAGIC)
    );
    assert_eq!(
        unsafe { kosm_bus_host_mmio_read(host, u64::from(KOSM_BUS_REG_VTIMER_OFFSET), 8) },
        0x1234_5678_9abc_def0
    );
    unsafe {
        kosm_bus_host_mmio_write(
            host,
            u64::from(KOSM_BUS_REG_DEVICE_STATUS),
            u64::from(KOSM_BUS_STATUS_GUEST_OK),
            4,
        );
        kosm_bus_host_doorbell_kick(host, KOSM_BUS_SVC_STREAM, 0, 0);
        kosm_bus_host_vm_state_change(host, true);
        kosm_bus_host_reset(host);
        kosm_bus_host_destroy(host);
        // Null safety check
        kosm_bus_host_destroy(std::ptr::null_mut());
        kosm_bus_host_reset(std::ptr::null_mut());
        kosm_bus_host_vm_state_change(std::ptr::null_mut(), true);
        kosm_bus_host_doorbell_kick(std::ptr::null_mut(), 0, 0, 0);
        assert_eq!(kosm_bus_host_mmio_read(std::ptr::null_mut(), 0, 4), 0);
        assert!(!kosm_bus_host_audio_mixer(
            std::ptr::null_mut(),
            false,
            0,
            false,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ));
    }
    assert_eq!(ctx.admin_irqs.load(Ordering::Relaxed), 1);

    // 3. Verify C header kosm_bus_host.h compiles with -std=c11 -Wall -Wextra -Wpedantic -Werror
    //    and matches Rust FFI struct layouts byte-for-byte.
    let inc = std::env::var("CARGO_MANIFEST_DIR")
        .ok()
        .map(|d| PathBuf::from(d).join("include"))
        .filter(|p| p.join("kosm_bus_host.h").is_file())
        .unwrap_or_else(|| {
            Path::new(file!())
                .ancestors()
                .map(|p| p.join("include"))
                .find(|p| p.join("kosm_bus_host.h").is_file())
                .unwrap_or_else(|| PathBuf::from("include"))
        });
    assert!(inc.join("kosm_bus_host.h").is_file(), "missing kosm_bus_host.h in {}", inc.display());

    let tag = format!("kosm_bus_host_abi_{}", std::process::id());
    let src = std::env::temp_dir().join(format!("{tag}.c"));
    let bin = std::env::temp_dir().join(format!("{tag}.bin"));
    let c_code = r#"
#include <stdalign.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include "kosm_bus_host.h"

int main(void) {
    printf("svc=%u:%u:%u:%u:%u:%u\n",
           KOSM_BUS_HOST_SVC_INPUT, KOSM_BUS_HOST_SVC_FS,
           KOSM_BUS_HOST_SVC_STREAM, KOSM_BUS_HOST_SVC_NET,
           KOSM_BUS_HOST_SVC_AUDIO, KOSM_BUS_HOST_SVC_MEMCTRL);
    printf("fs_cfg=%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(KosmBusFsConfig), alignof(KosmBusFsConfig),
           offsetof(KosmBusFsConfig, share_path),
           offsetof(KosmBusFsConfig, fsd_bin),
           offsetof(KosmBusFsConfig, tag),
           offsetof(KosmBusFsConfig, cache_ms),
           offsetof(KosmBusFsConfig, writable),
           offsetof(KosmBusFsConfig, project),
           offsetof(KosmBusFsConfig, noflush),
           offsetof(KosmBusFsConfig, quarantine));
    printf("net_hfwd=%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(KosmBusNetHostFwd), alignof(KosmBusNetHostFwd),
           offsetof(KosmBusNetHostFwd, host_port),
           offsetof(KosmBusNetHostFwd, guest_port),
           offsetof(KosmBusNetHostFwd, udp),
           offsetof(KosmBusNetHostFwd, _pad));
    printf("net_gfwd=%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(KosmBusNetGuestFwd), alignof(KosmBusNetGuestFwd),
           offsetof(KosmBusNetGuestFwd, guest_ipv4),
           offsetof(KosmBusNetGuestFwd, guest_port),
           offsetof(KosmBusNetGuestFwd, _pad),
           offsetof(KosmBusNetGuestFwd, unix_path));
    printf("net_cfg=%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(KosmBusNetConfig), alignof(KosmBusNetConfig),
           offsetof(KosmBusNetConfig, mac),
           offsetof(KosmBusNetConfig, num_queues),
           offsetof(KosmBusNetConfig, mtu),
           offsetof(KosmBusNetConfig, host_loopback),
           offsetof(KosmBusNetConfig, _pad),
           offsetof(KosmBusNetConfig, host_fwds),
           offsetof(KosmBusNetConfig, host_fwd_count),
           offsetof(KosmBusNetConfig, guest_fwds),
           offsetof(KosmBusNetConfig, guest_fwd_count));
    printf("audio_cfg=%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(KosmBusAudioConfig), alignof(KosmBusAudioConfig),
           offsetof(KosmBusAudioConfig, sample_rate),
           offsetof(KosmBusAudioConfig, channels),
           offsetof(KosmBusAudioConfig, initial_volume),
           offsetof(KosmBusAudioConfig, initial_muted),
           offsetof(KosmBusAudioConfig, enable_capture),
           offsetof(KosmBusAudioConfig, _pad));
    printf("cfg=%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(KosmBusHostConfig), alignof(KosmBusHostConfig),
           offsetof(KosmBusHostConfig, run_dir),
           offsetof(KosmBusHostConfig, service_mask),
           offsetof(KosmBusHostConfig, _reserved),
           offsetof(KosmBusHostConfig, raise_msix),
           offsetof(KosmBusHostConfig, clock_offset),
           offsetof(KosmBusHostConfig, opaque),
           offsetof(KosmBusHostConfig, fs),
           offsetof(KosmBusHostConfig, net),
           offsetof(KosmBusHostConfig, audio));
    printf("slice=%zu:%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(KosmBusSliceInfo), alignof(KosmBusSliceInfo),
           offsetof(KosmBusSliceInfo, fd),
           offsetof(KosmBusSliceInfo, bar4_offset),
           offsetof(KosmBusSliceInfo, size),
           offsetof(KosmBusSliceInfo, service_id),
           offsetof(KosmBusSliceInfo, slice_id));
    printf("db=%zu:%zu:%zu:%zu:%zu:%zu\n",
           sizeof(KosmBusDoorbellInfo), alignof(KosmBusDoorbellInfo),
           offsetof(KosmBusDoorbellInfo, fd),
           offsetof(KosmBusDoorbellInfo, service_id),
           offsetof(KosmBusDoorbellInfo, queue_id),
           offsetof(KosmBusDoorbellInfo, bar0_offset));
    return 0;
}
"#;
    std::fs::write(&src, c_code).expect("write C probe");
    let cc = Command::new(if cfg!(target_os = "macos") { "/usr/bin/clang" } else { "cc" })
        .args(["-std=c11", "-Wall", "-Wextra", "-Wpedantic", "-Werror", "-I"])
        .arg(&inc)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("run clang");
    assert!(cc.status.success(), "clang failed:\n{}", String::from_utf8_lossy(&cc.stderr));
    let out = Command::new(&bin).output().expect("run C probe");
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&bin);
    assert!(out.status.success());

    let actual = String::from_utf8(out.stdout).unwrap();
    let expected = format!(
        concat!(
            "svc={}:{}:{}:{}:{}:{}\n",
            "fs_cfg={}:{}:{}:{}:{}:{}:{}:{}:{}:{}\n",
            "net_hfwd={}:{}:{}:{}:{}:{}\n",
            "net_gfwd={}:{}:{}:{}:{}:{}\n",
            "net_cfg={}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}\n",
            "audio_cfg={}:{}:{}:{}:{}:{}:{}:{}\n",
            "cfg={}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}\n",
            "slice={}:{}:{}:{}:{}:{}:{}\n",
            "db={}:{}:{}:{}:{}:{}\n",
        ),
        KOSM_BUS_HOST_SVC_INPUT,
        KOSM_BUS_HOST_SVC_FS,
        KOSM_BUS_HOST_SVC_STREAM,
        KOSM_BUS_HOST_SVC_NET,
        KOSM_BUS_HOST_SVC_AUDIO,
        KOSM_BUS_HOST_SVC_MEMCTRL,
        size_of::<KosmBusFsConfig>(),
        align_of::<KosmBusFsConfig>(),
        offset_of!(KosmBusFsConfig, share_path),
        offset_of!(KosmBusFsConfig, fsd_bin),
        offset_of!(KosmBusFsConfig, tag),
        offset_of!(KosmBusFsConfig, cache_ms),
        offset_of!(KosmBusFsConfig, writable),
        offset_of!(KosmBusFsConfig, project),
        offset_of!(KosmBusFsConfig, noflush),
        offset_of!(KosmBusFsConfig, quarantine),
        size_of::<KosmBusNetHostFwd>(),
        align_of::<KosmBusNetHostFwd>(),
        offset_of!(KosmBusNetHostFwd, host_port),
        offset_of!(KosmBusNetHostFwd, guest_port),
        offset_of!(KosmBusNetHostFwd, udp),
        offset_of!(KosmBusNetHostFwd, _pad),
        size_of::<KosmBusNetGuestFwd>(),
        align_of::<KosmBusNetGuestFwd>(),
        offset_of!(KosmBusNetGuestFwd, guest_ipv4),
        offset_of!(KosmBusNetGuestFwd, guest_port),
        offset_of!(KosmBusNetGuestFwd, _pad),
        offset_of!(KosmBusNetGuestFwd, unix_path),
        size_of::<KosmBusNetConfig>(),
        align_of::<KosmBusNetConfig>(),
        offset_of!(KosmBusNetConfig, mac),
        offset_of!(KosmBusNetConfig, num_queues),
        offset_of!(KosmBusNetConfig, mtu),
        offset_of!(KosmBusNetConfig, host_loopback),
        offset_of!(KosmBusNetConfig, _pad),
        offset_of!(KosmBusNetConfig, host_fwds),
        offset_of!(KosmBusNetConfig, host_fwd_count),
        offset_of!(KosmBusNetConfig, guest_fwds),
        offset_of!(KosmBusNetConfig, guest_fwd_count),
        size_of::<KosmBusAudioConfig>(),
        align_of::<KosmBusAudioConfig>(),
        offset_of!(KosmBusAudioConfig, sample_rate),
        offset_of!(KosmBusAudioConfig, channels),
        offset_of!(KosmBusAudioConfig, initial_volume),
        offset_of!(KosmBusAudioConfig, initial_muted),
        offset_of!(KosmBusAudioConfig, enable_capture),
        offset_of!(KosmBusAudioConfig, _pad),
        size_of::<KosmBusHostConfig>(),
        align_of::<KosmBusHostConfig>(),
        offset_of!(KosmBusHostConfig, run_dir),
        offset_of!(KosmBusHostConfig, service_mask),
        offset_of!(KosmBusHostConfig, _reserved),
        offset_of!(KosmBusHostConfig, raise_msix),
        offset_of!(KosmBusHostConfig, clock_offset),
        offset_of!(KosmBusHostConfig, opaque),
        offset_of!(KosmBusHostConfig, fs),
        offset_of!(KosmBusHostConfig, net),
        offset_of!(KosmBusHostConfig, audio),
        size_of::<KosmBusSliceInfo>(),
        align_of::<KosmBusSliceInfo>(),
        offset_of!(KosmBusSliceInfo, fd),
        offset_of!(KosmBusSliceInfo, bar4_offset),
        offset_of!(KosmBusSliceInfo, size),
        offset_of!(KosmBusSliceInfo, service_id),
        offset_of!(KosmBusSliceInfo, slice_id),
        size_of::<KosmBusDoorbellInfo>(),
        align_of::<KosmBusDoorbellInfo>(),
        offset_of!(KosmBusDoorbellInfo, fd),
        offset_of!(KosmBusDoorbellInfo, service_id),
        offset_of!(KosmBusDoorbellInfo, queue_id),
        offset_of!(KosmBusDoorbellInfo, bar0_offset),
    );
    assert_eq!(actual, expected, "kosm_bus_host.h and Rust FFI ABI diverged");
}
