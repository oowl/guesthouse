// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use std::io::Write;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::FileExt;

use super::*;
use crate::VmmError;
use crate::gic::{FakeIrqSink, IrqEvent};
use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE};
use crate::mem::FakeStage2Mapper;
use crate::os::{create_guest_ram_fd, host_page_size};
use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBus};

const PAGE: u64 = 4096;
const WINDOW: u64 = 1 << 37;

struct Pair {
    dev: Arc<NvfwdProxyPci>,
    peer: Worker,
    files: Vec<File>,
    irq: Arc<FakeIrqSink>,
}

impl Pair {
    fn new(mapper: Arc<dyn Stage2Mapper>) -> Self {
        Self::with_config(mapper, |_| {})
    }

    fn with_config(mapper: Arc<dyn Stage2Mapper>, configure: impl FnOnce(&mut NvfwdProxyConfig)) -> Self {
        let (socket, peer) = UnixStream::pair().unwrap();
        let peer = Worker::new(peer, Duration::from_secs(3)).unwrap();
        let mem = Arc::new(GuestMemory::new_split(0, 0x10000, 1 << 32, 0x20000).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let mut cfg = NvfwdProxyConfig::new(PciBdf::new(0, 5, 0), PathBuf::new());
        configure(&mut cfg);
        let (dev, files) = thread::scope(|s| {
            let client = s.spawn(|| {
                NvfwdProxyPci::from_stream_deferred(socket, cfg, mem.clone(), irq.clone(), mapper).unwrap()
            });
            let frame = peer.recv().unwrap();
            assert_eq!(frame.opcode, PROXY_OP_HELLO);
            let hello = NvfwdHello::decode(&frame.payload).unwrap();
            assert_eq!(hello.ram_spans, worker::ram_spans(&mem));
            assert_eq!(hello.ram_spans.len(), 2);
            assert_eq!(hello.win_size, NVFWD_DEFAULT_WIN_SIZE);
            let files: Vec<_> = frame.fds.into_iter().map(File::from).collect();
            assert_eq!(files.len(), 4);
            for (file, size) in
                files.iter().zip([mem.size() as u64, NVFWD_SLOTS_BAR_SIZE, NVFWD_WAKE_BAR_SIZE])
            {
                assert_eq!(file.metadata().unwrap().len(), size);
                // SAFETY: query descriptor flags and seals on received memfds.
                unsafe {
                    assert_ne!(libc::fcntl(file.as_raw_fd(), libc::F_GETFD) & libc::FD_CLOEXEC, 0);
                    let seals = libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS);
                    assert!(seals >= 0 && seals & libc::F_SEAL_SHRINK != 0);
                }
            }
            peer.send(
                PROXY_OP_READY,
                &NvfwdReady { features: NVFWD_FEATURE_WAKE, win_size: hello.win_size }.encode(),
            )
            .unwrap();
            (client.join().unwrap(), files)
        });
        assert!(mem.is_shared_with_external_worker());
        assert!(dev.state.lock().unwrap().wake.is_none());
        assert!(dev.state.lock().unwrap().reader.is_none());
        dev.start_worker().unwrap();
        Self { dev, peer, files, irq }
    }

    fn kick(&self, f: impl FnOnce()) {
        thread::scope(|s| {
            self.dev.bar_write(0, 0, 4, u64::from(NVFWD_SLOTS));
            let kick = s.spawn(|| self.dev.bar_write(0, 0, 4, 3));
            assert_eq!(self.peer.recv().unwrap().expect(PROXY_OP_KICK).unwrap(), 3u32.to_le_bytes());
            f();
            self.peer.send(PROXY_OP_KICK_DONE, &3u64.to_le_bytes()).unwrap();
            kick.join().unwrap();
        });
        assert!(!self.dev.transport.failed.load(Ordering::Acquire));
    }

    fn map(&self, opcode: u16, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> i32 {
        self.peer.send_fds(opcode, bytes, fds).unwrap();
        let reply = self.peer.recv().unwrap().expect(PROXY_OP_MAP_REPLY).unwrap();
        i32::from_le_bytes(reply.try_into().unwrap())
    }

    fn shutdown(&self) {
        self.dev.shutdown();
        self.dev.shutdown();
        self.peer.recv().unwrap().expect(PROXY_OP_SHUTDOWN).unwrap();
        assert!(self.dev.state.lock().unwrap().wake.is_none());
    }
}

fn mapping_address(mapper: &FakeStage2Mapper, ipa: u64) -> usize {
    let (ptr, base, _, _) = mapper
        .mappings()
        .into_iter()
        .find(|&(_, base, len, _)| ipa >= base && ipa < base + len as u64)
        .unwrap();
    ptr + (ipa - base) as usize
}

fn read_mapping(mapper: &FakeStage2Mapper, ipa: u64) -> u8 {
    // SAFETY: worker awaits another request and a populated page covers ipa.
    unsafe { (mapping_address(mapper, ipa) as *const u8).read_volatile() }
}

#[test]
fn handshake_pci_bars_and_window_round_trip() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let pair = Pair::new(mapper.clone());
    let dev = &pair.dev;
    let bus = PciBus::new();
    bus.add_device(dev.clone()).unwrap();
    let bdf = dev.bdf();
    assert_eq!(bus.config_read(bdf, 0, 4), 0x11ea_1234);
    assert_eq!(bus.config_read(bdf, 8, 4), 0xff00_0000);
    assert_eq!(dev.bar_read(0, 0, 4), u64::from(NVFWD_MAGIC));
    assert_eq!(dev.bar_read(0, 8, 8), 64 << 30);
    assert_eq!(dev.bar_read(0, 12, 4), 16);
    assert_eq!(dev.bar_read(0, 16, 4), 1);
    assert_eq!(dev.bar_defs()[2].kind, BarKind::Mem64 { prefetchable: true });
    assert_eq!(dev.bar_defs()[3].size, 64 << 30);
    bus.config_write(bdf, 4, 2, u64::from(PCI_COMMAND_MEMORY));
    let wake = bus.mapped_bar_ipa(bdf, 1).unwrap();
    let slots = bus.mapped_bar_ipa(bdf, 2).unwrap();
    let win = bus.mapped_bar_ipa(bdf, 4).unwrap();
    assert_eq!(mapper.mappings().len(), 3);
    pair.files[1].write_all_at(&[0x41], 10).unwrap();
    pair.files[2].write_all_at(&[0x42], 11).unwrap();
    assert_eq!(read_mapping(&mapper, slots + 10), 0x41);
    assert_eq!(read_mapping(&mapper, wake + 11), 0x42);

    let file = File::from(create_guest_ram_fd(8192).unwrap());
    file.write_all_at(&[0xa7], PAGE).unwrap();
    pair.kick(|| {
        let offset = NVFWD_DEFAULT_WIN_SIZE - PAGE;
        let req = NvfwdWindowMapReq { offset, len: PAGE, prot: 3, pgoff: PAGE };
        assert_eq!(pair.map(PROXY_OP_WINDOW_MAP, &req.encode(), &[file.as_fd()]), 0);
        assert_eq!(read_mapping(&mapper, win + offset), 0xa7);
        let restore = NvfwdWindowRestoreReq { offset, len: PAGE };
        assert_eq!(pair.map(PROXY_OP_WINDOW_RESTORE, &restore.encode(), &[]), 0);
        mapping::assert_guard(mapping_address(&mapper, win + offset));
    });
    bus.config_write(bdf, 4, 2, 0);
    assert!(mapper.mappings().is_empty());
    bus.config_write(bdf, 4, 2, u64::from(PCI_COMMAND_MEMORY));
    pair.shutdown();
    assert!(mapper.mappings().is_empty());
}

#[test]
fn read_only_rm_overlay_preserves_neighbor_and_replaces_rw_permissions() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let pair = Pair::new(mapper.clone());
    pair.dev.on_bar_mapped(NVFWD_BAR_WINDOW, WINDOW);
    let file = File::from(create_guest_ram_fd(2 * PAGE as usize).unwrap());
    file.write_all_at(&[0x5a], PAGE).unwrap();
    let read_only = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
    pair.kick(|| {
        let req = NvfwdWindowMapReq { offset: 0, len: 2 * PAGE, prot: 3, pgoff: 0 };
        assert_eq!(pair.map(PROXY_OP_WINDOW_MAP, &req.encode(), &[file.as_fd()]), 0);
        let req = NvfwdWindowMapReq { offset: PAGE, len: PAGE, prot: libc::PROT_READ as u32, pgoff: PAGE };
        assert_eq!(pair.map(PROXY_OP_WINDOW_MAP, &req.encode(), &[read_only.as_fd()]), 0);
        assert_eq!(read_mapping(&mapper, WINDOW + PAGE), 0x5a);
        assert_eq!(mapper.mappings().len(), 1);
        // Check the effective host protections without faulting on a store.
        let write = |ipa| {
            let byte = 0xa5u8;
            let src = libc::iovec { iov_base: (&raw const byte).cast_mut().cast(), iov_len: 1 };
            let dst = libc::iovec { iov_base: mapping_address(&mapper, ipa) as *mut _, iov_len: 1 };
            // SAFETY: the source is live and the kernel checks destination permissions.
            unsafe { libc::process_vm_writev(libc::getpid(), &src, 1, &dst, 1, 0) }
        };
        assert_eq!(write(WINDOW), 1);
        assert_eq!(write(WINDOW + PAGE), -1);
        assert_eq!(read_mapping(&mapper, WINDOW + PAGE), 0x5a);
        let req = NvfwdWindowMapReq { prot: 3, ..req };
        assert_eq!(pair.map(PROXY_OP_WINDOW_MAP, &req.encode(), &[file.as_fd()]), 0);
        assert_eq!(write(WINDOW + PAGE), 1);
    });
    pair.shutdown();
}

#[test]
fn window_rejects_bad_ranges_protections_and_files() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let pair = Pair::new(mapper.clone());
    pair.dev.on_bar_mapped(4, WINDOW);
    let sealed = create_guest_ram_fd(host_page_size()).unwrap();
    // SAFETY: create a fresh, deliberately unsealed memfd for the negative test.
    let raw = unsafe { libc::memfd_create(c"unsealed".as_ptr(), libc::MFD_ALLOW_SEALING) };
    assert!(raw >= 0);
    // SAFETY: the successful call above returned a uniquely owned descriptor.
    let unsealed = unsafe { File::from_raw_fd(raw) };
    unsealed.set_len(PAGE).unwrap();
    let (pipe, _w) = create_nonblocking_pipe().unwrap();
    let (socket, _s) = UnixStream::pair().unwrap();
    let dir = File::open(".").unwrap();
    let ordinary = tempfile::tempfile().unwrap();
    ordinary.set_len(PAGE).unwrap();
    let wrong_major = File::options().read(true).write(true).open("/dev/zero").unwrap();
    pair.kick(|| {
        let good = NvfwdWindowMapReq { offset: 0, len: PAGE, prot: 3, pgoff: 0 };
        for req in [
            NvfwdWindowMapReq { prot: libc::PROT_EXEC as u32 | 3, ..good },
            NvfwdWindowMapReq { prot: libc::PROT_WRITE as u32, ..good },
            NvfwdWindowMapReq { prot: libc::PROT_NONE as u32, ..good },
            NvfwdWindowMapReq { offset: NVFWD_DEFAULT_WIN_SIZE, ..good },
            NvfwdWindowMapReq { offset: u64::MAX - PAGE + 1, ..good },
            NvfwdWindowMapReq { offset: 1, ..good },
            NvfwdWindowMapReq { len: 0, ..good },
            NvfwdWindowMapReq { len: PAGE - 1, ..good },
            NvfwdWindowMapReq { pgoff: PAGE, ..good },
            NvfwdWindowMapReq { pgoff: 1, ..good },
            NvfwdWindowMapReq { pgoff: u64::MAX - PAGE + 1, ..good },
        ] {
            assert!(pair.map(PROXY_OP_WINDOW_MAP, &req.encode(), &[sealed.as_fd()]) < 0);
        }
        for fd in [
            ordinary.as_fd(),
            unsealed.as_fd(),
            wrong_major.as_fd(),
            pipe.as_fd(),
            socket.as_fd(),
            dir.as_fd(),
        ] {
            assert!(pair.map(PROXY_OP_WINDOW_MAP, &good.encode(), &[fd]) < 0);
        }
        assert!(pair.map(PROXY_OP_WINDOW_MAP, &good.encode(), &[]) < 0);
        assert!(pair.map(PROXY_OP_WINDOW_MAP, &good.encode(), &[sealed.as_fd(); 2]) < 0);
        let bad_restore = NvfwdWindowRestoreReq { offset: 1, len: PAGE };
        assert!(pair.map(PROXY_OP_WINDOW_RESTORE, &bad_restore.encode(), &[]) < 0);
        mapping::assert_guard(mapping_address(&mapper, WINDOW));
    });
    pair.shutdown();
}

#[test]
fn wake_msi_transitions_reset_restart_and_shutdown() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let pair = Pair::new(mapper.clone());
    let dev = &pair.dev;
    let cap = dev.config_read(0x34, 1) as u16;
    assert_eq!(dev.config_read(cap, 1), 5);
    assert_eq!(dev.config_read(cap + 2, 2) & 0x8e, 0x80);
    dev.start_worker().unwrap();
    dev.start_worker().unwrap();
    let enable = || {
        dev.config_write(cap + 4, 4, GICM_DOORBELL_IPA as u32 as u64);
        dev.config_write(cap + 8, 4, GICM_DOORBELL_IPA >> 32);
        dev.config_write(cap + 12, 2, u64::from(MSI_INTID_BASE));
        dev.config_write(cap + 2, 2, 1);
        dev.config_write(cap + 2, 2, 1);
        assert_eq!(pair.peer.recv().unwrap().expect(PROXY_OP_MSI_STATE).unwrap(), 1u32.to_le_bytes());
        (&pair.files[3]).write_all(&1u64.to_ne_bytes()).unwrap();
        let start = Instant::now();
        loop {
            let events = pair.irq.take_events();
            if !events.is_empty() {
                assert_eq!(events, [IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE }]);
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2));
            thread::sleep(Duration::from_millis(1));
        }
    };
    enable();
    dev.config_write(cap + 2, 2, 0);
    assert_eq!(pair.peer.recv().unwrap().expect(PROXY_OP_MSI_STATE).unwrap(), 0u32.to_le_bytes());
    dev.on_bar_mapped(1, 0x8000_0000);
    dev.on_bar_mapped(2, 1 << 32);
    dev.on_bar_mapped(4, WINDOW);
    assert_eq!(mapper.mappings().len(), 3);
    thread::scope(|s| {
        let reset = s.spawn(|| dev.reset());
        pair.peer.recv().unwrap().expect(PROXY_OP_RESET).unwrap();
        pair.peer.send(PROXY_OP_RESET_DONE, &[]).unwrap();
        reset.join().unwrap();
    });
    assert!(mapper.mappings().is_empty());
    assert!(dev.state.lock().unwrap().wake.is_none());
    enable();
    pair.shutdown();
}

struct FailUnmap {
    inner: FakeStage2Mapper,
    fail: AtomicBool,
}

impl Stage2Mapper for FailUnmap {
    fn map(&self, ptr: *mut u8, ipa: u64, size: usize, writable: bool) -> Result<(), VmmError> {
        self.inner.map(ptr, ipa, size, writable)
    }

    fn unmap(&self, ipa: u64, size: usize) -> Result<(), VmmError> {
        if self.fail.swap(false, Ordering::AcqRel) {
            return Err(VmmError::Busy);
        }
        self.inner.unmap(ipa, size)
    }
}

#[test]
fn uvm_splits_bar_rejects_overlap_and_retains_failed_unmap_for_retry() {
    let mapper = Arc::new(FailUnmap {
        inner: FakeStage2Mapper::with_ipa_limit(1 << 48),
        fail: AtomicBool::new(false),
    });
    let pair = Pair::with_config(mapper.clone(), |cfg| cfg.allow_uvm_mmap = true);
    pair.dev.on_bar_mapped(4, WINDOW);
    let address = 8 << 30;
    let file = File::from(create_guest_ram_fd((address + PAGE * 2) as usize).unwrap());
    file.write_all_at(&[0x79], address).unwrap();
    let req = NvfwdUvmMapReq { offset: PAGE, len: PAGE, address };
    pair.kick(|| {
        let map = |r: NvfwdUvmMapReq| pair.map(PROXY_OP_UVM_MAP, &r.encode(), &[file.as_fd()]);
        let unmap = |r: NvfwdUvmMapReq| pair.map(PROXY_OP_UVM_UNMAP, &r.encode(), &[]);
        for bad in [0, (1 << 32) - PAGE, address + 1, 0x7fff_ffff_f000, u64::MAX] {
            assert!(map(NvfwdUvmMapReq { address: bad, ..req }) < 0);
        }
        assert_eq!(map(req), 0);
        assert_eq!(mapper.inner.mappings().len(), 3);
        assert_eq!(read_mapping(&mapper.inner, WINDOW + PAGE), 0x79);
        assert!(map(NvfwdUvmMapReq { offset: PAGE * 2, ..req }) < 0);
        assert!(map(NvfwdUvmMapReq { address: address + PAGE, ..req }) < 0);
        assert!(unmap(NvfwdUvmMapReq { address: address + PAGE, ..req }) < 0);
        mapper.fail.store(true, Ordering::Release);
        assert!(unmap(req) < 0);
        assert_eq!(read_mapping(&mapper.inner, WINDOW + PAGE), 0x79);
        assert_eq!(unmap(req), 0);
        assert_eq!(mapper.inner.mappings().len(), 1);
        mapping::assert_guard(mapping_address(&mapper.inner, WINDOW + PAGE));
        assert_eq!(map(req), 0);
    });
    pair.dev.on_bar_unmapped(4, WINDOW);
    assert!(mapper.inner.mappings().is_empty());
    pair.dev.on_bar_mapped(4, WINDOW * 2);
    assert_eq!(read_mapping(&mapper.inner, WINDOW * 2 + PAGE), 0x79);
    // PciBus::reset_all detaches the BAR before the worker releases its maps.
    pair.dev.on_bar_unmapped(4, WINDOW * 2);
    thread::scope(|s| {
        let reset = s.spawn(|| pair.dev.reset());
        pair.peer.recv().unwrap().expect(PROXY_OP_RESET).unwrap();
        assert_eq!(pair.map(PROXY_OP_UVM_UNMAP, &req.encode(), &[]), 0);
        pair.peer.send(PROXY_OP_RESET_DONE, &[]).unwrap();
        reset.join().unwrap();
    });
    pair.dev.on_bar_mapped(4, WINDOW);
    assert_eq!(mapper.inner.mappings().len(), 1);
    pair.kick(|| assert_eq!(pair.map(PROXY_OP_UVM_MAP, &req.encode(), &[file.as_fd()]), 0));
    pair.shutdown();
    assert!(mapper.inner.mappings().is_empty());
}

#[test]
fn truncated_control_and_oversize_frames_close_every_received_descriptor() {
    use guesthouse_gpu_worker_proto::{MAX_GPU_WORKER_PAYLOAD, WorkerFrameHeader};

    for count in [1, 8] {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let receiver = Worker::new(receiver, Duration::from_secs(2)).unwrap();
        let (read, write) = create_nonblocking_pipe().unwrap();
        let fds = vec![write.as_raw_fd(); count];
        // One descriptor exercises error cleanup after decoding a bad length.
        // Eight descriptors cannot fit in the receiver's four-FD control buffer.
        let len = if count == 1 { MAX_GPU_WORKER_PAYLOAD as u32 + 1 } else { 0 };
        let header = WorkerFrameHeader::new(PROXY_OP_WINDOW_MAP, 0, len).to_bytes();
        let mut iov = libc::iovec { iov_base: header.as_ptr().cast_mut().cast(), iov_len: header.len() };
        let mut control = [0u64; 8];
        let bytes = size_of_val(fds.as_slice()) as u32;
        // SAFETY: sendmsg reads a live header and an aligned buffer large enough
        // for all copies of the live pipe writer.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(bytes) as usize;
            assert!(msg.msg_controllen <= size_of_val(&control));
            let c = libc::CMSG_FIRSTHDR(&raw const msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(bytes) as usize;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast(), count);
            assert_eq!(libc::sendmsg(sender.as_raw_fd(), &raw const msg, 0), header.len() as isize);
        }
        drop(write);
        assert!(matches!(receiver.recv(), Err(e) if e.kind() == ErrorKind::InvalidData));
        // A leaked duplicate would leave this non-blocking read at EAGAIN.
        assert_eq!(File::from(read).read(&mut [0]).unwrap(), 0);
    }
}

#[test]
fn connect_deferred_retries_and_rejects_mismatched_window() {
    use std::os::unix::net::UnixListener;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker.sock");
    assert!(worker::connect(&path, Duration::from_millis(5)).is_err());
    let cfg = NvfwdProxyConfig::new(PciBdf::new(0, 5, 0), path.clone());
    thread::scope(|s| {
        let client = s.spawn(|| {
            NvfwdProxyPci::connect_deferred(
                cfg,
                Arc::new(GuestMemory::new(0x10000).unwrap()),
                Arc::new(FakeIrqSink::new()),
                Arc::new(FakeStage2Mapper::new()),
            )
        });
        thread::sleep(Duration::from_millis(30));
        let listener = UnixListener::bind(&path).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let peer = Worker::new(socket, Duration::from_secs(2)).unwrap();
        assert_eq!(peer.recv().unwrap().opcode, PROXY_OP_HELLO);
        peer.send(PROXY_OP_READY, &NvfwdReady { features: 0, win_size: PAGE }.encode()).unwrap();
        assert!(matches!(client.join().unwrap(), Err(e) if e.kind() == ErrorKind::InvalidData));
    });
}

#[test]
fn smram_exclusions_refuse_hello_before_transferring_any_bytes() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let mem = Arc::new(GuestMemory::new(PAGE as usize).unwrap());
    mem.set_smm_dma_exclusions(true, None);
    let result = NvfwdProxyPci::from_stream_deferred(
        socket,
        NvfwdProxyConfig::new(PciBdf::new(0, 5, 0), PathBuf::new()),
        mem.clone(),
        Arc::new(FakeIrqSink::new()),
        Arc::new(FakeStage2Mapper::new()),
    );
    assert!(matches!(result, Err(e) if e.to_string().contains("SMRAM")));
    assert!(!mem.is_shared_with_external_worker());
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn uvm_requests_are_disabled_by_default() {
    let pair = Pair::new(Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48)));
    pair.dev.on_bar_mapped(4, WINDOW);
    let req = NvfwdUvmMapReq { offset: PAGE, len: PAGE, address: 16 << 30 };
    let fd = create_guest_ram_fd((req.address + PAGE) as usize).unwrap();
    pair.kick(|| {
        assert_eq!(pair.map(PROXY_OP_UVM_MAP, &req.encode(), &[fd.as_fd()]), -libc::EOPNOTSUPP);
        assert_eq!(pair.map(PROXY_OP_UVM_UNMAP, &req.encode(), &[]), -libc::EOPNOTSUPP);
    });
    pair.shutdown();
}

#[test]
fn uvm_split_limit_is_reclaimed_on_unmap() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let mut bar = Bar::new(HostmemBacking::new_aperture(2 << 20).unwrap(), mapper.clone());
    bar.map(WINDOW).unwrap();
    let req = |i: usize| NvfwdUvmMapReq {
        offset: (2 * i as u64 + 1) * PAGE,
        len: PAGE,
        address: (12 << 30) + i as u64 * PAGE,
    };
    let extra = req(slots::MAX_UVM_MAPPINGS);
    let fd = create_guest_ram_fd((extra.address + PAGE) as usize).unwrap();
    for i in 0..slots::MAX_UVM_MAPPINGS {
        bar.map_uvm(req(i), fd.try_clone().unwrap()).unwrap();
    }
    assert_eq!(mapper.mappings().len(), 2 * slots::MAX_UVM_MAPPINGS + 1);
    let err = bar.map_uvm(extra, fd.try_clone().unwrap()).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOSPC));
    bar.unmap_uvm(req(0)).unwrap();
    bar.map_uvm(extra, fd).unwrap();
    bar.reset();
    assert!(mapper.mappings().is_empty());
}

fn read_only_memfd() -> OwnedFd {
    // Pass seal and size validation, but fail MAP_SHARED|PROT_WRITE in mmap.
    let fd = create_guest_ram_fd(PAGE as usize).unwrap();
    File::open(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap().into()
}

#[test]
fn failed_fixed_overlay_restores_guard_or_permanently_poisons_backing() {
    let mut backing = HostmemBacking::new_aperture(4 * PAGE).unwrap();
    backing.place_test_aperture(32 << 30);
    assert!(backing.fd().is_none());
    let addr = backing.ptr() as usize + PAGE as usize;
    mapping::assert_guard(addr);
    let file = create_guest_ram_fd(PAGE as usize).unwrap();
    backing.overlay(PAGE, PAGE, 3, Overlay::Blob, file.try_clone().unwrap()).unwrap();
    // SAFETY: this page was just populated with the RW memfd.
    unsafe { (addr as *mut u8).write_volatile(0xa6) };
    *backing.fail_overlay.lock().unwrap() = Some(Box::new(|| {}));
    let err = backing.overlay(PAGE, PAGE, 3, Overlay::Blob, file.try_clone().unwrap()).unwrap_err();
    assert!(matches!(err, OverlayError::Transient(e) if e.raw_os_error() == Some(libc::ENOMEM)));
    mapping::assert_guard(addr);
    assert!(!backing.is_poisoned());

    // An early EACCES leaves the guard in place. Recovery cannot prove who
    // owns it, so even this case must permanently disable the aperture.
    let err = backing.overlay(PAGE, PAGE, 3, Overlay::Blob, read_only_memfd()).unwrap_err();
    assert!(matches!(err, OverlayError::Fatal));
    assert!(backing.is_poisoned());
    assert!(backing.restore(0, PAGE).is_err());
    assert!(backing.overlay(0, PAGE, 3, Overlay::Blob, file).is_err());
    drop(backing);
    mapping::assert_guard(addr);
    // SAFETY: this test's original guard survived the early permission failure.
    assert_eq!(unsafe { libc::munmap(addr as *mut _, PAGE as usize) }, 0);
}

#[test]
fn failed_overlay_revokes_stage2_and_preserves_a_concurrent_occupant_through_drop() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let pair = Pair::new(mapper.clone());
    let bars = &pair.dev.transport.bars;
    bars.map_lock.lock().unwrap().backing.place_test_aperture(64 << 30);
    pair.dev.on_bar_mapped(4, WINDOW);
    let offset = NVFWD_DEFAULT_WIN_SIZE / 2;
    let addr = mapping_address(&mapper, WINDOW + offset);
    let (start, unmapped) = std::sync::mpsc::sync_channel(0);
    let occupant = thread::spawn(move || {
        unmapped.recv().unwrap();
        // SAFETY: NOREPLACE atomically claims the hole left by replace().
        let ptr = unsafe {
            libc::mmap(
                addr as *mut _,
                PAGE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANONYMOUS | libc::MAP_PRIVATE | libc::MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        assert_eq!(ptr as usize, addr);
        // SAFETY: this thread owns the entire newly mapped writable page.
        unsafe { ptr.cast::<u8>().write_bytes(0xa6, PAGE as usize) };
    });
    let mapping = {
        let window = bars.map_lock.lock().unwrap();
        *window.backing.fail_overlay.lock().unwrap() = Some(Box::new(move || {
            start.send(()).unwrap();
            occupant.join().unwrap();
        }));
        Arc::downgrade(&window.backing.mapping)
    };
    let req = NvfwdWindowMapReq { offset, len: PAGE, prot: 3, pgoff: 0 };
    let result = bars.map_request(Frame {
        opcode: PROXY_OP_WINDOW_MAP,
        payload: req.encode().to_vec(),
        fds: vec![create_guest_ram_fd(PAGE as usize).unwrap()],
    });
    assert!(matches!(result, Err(OverlayError::Fatal)));
    assert!(bars.map_lock.lock().unwrap().backing.is_poisoned());
    assert!(mapper.mappings().is_empty());
    let assert_intact = || {
        // Report a missing or inaccessible page as a test failure instead of SIGSEGV.
        let mut bytes = [0u8; PAGE as usize];
        let dst = libc::iovec { iov_base: bytes.as_mut_ptr().cast(), iov_len: bytes.len() };
        let src = libc::iovec { iov_base: addr as *mut _, iov_len: bytes.len() };
        // SAFETY: both iovecs are live and the kernel validates the source range.
        let n = unsafe { libc::process_vm_readv(libc::getpid(), &dst, 1, &src, 1, 0) };
        assert_eq!(n, PAGE as isize);
        assert_eq!(bytes, [0xa6; PAGE as usize]);
    };
    assert_intact();
    drop(pair);
    assert!(mapping.upgrade().is_none());
    assert_intact();
    // SAFETY: the occupant's mapping survived teardown and belongs to the test.
    assert_eq!(unsafe { libc::munmap(addr as *mut _, PAGE as usize) }, 0);
}

#[test]
fn poisoned_window_immediately_removes_stage2_and_rejects_relocation() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let pair = Pair::new(mapper.clone());
    pair.dev.on_bar_mapped(4, WINDOW);
    assert_eq!(mapper.mappings().len(), 1);
    pair.dev.transport.bars.map_lock.lock().unwrap().backing.fail_restore.store(true, Ordering::Release);
    thread::scope(|s| {
        let kick = s.spawn(|| pair.dev.bar_write(0, 0, 4, 3));
        pair.peer.recv().unwrap().expect(PROXY_OP_KICK).unwrap();
        let req = NvfwdWindowRestoreReq { offset: PAGE, len: PAGE };
        pair.peer.send(PROXY_OP_WINDOW_RESTORE, &req.encode()).unwrap();
        assert!(pair.peer.recv().is_err());
        kick.join().unwrap();
    });
    assert!(pair.dev.transport.failed.load(Ordering::Acquire));
    assert!(mapper.mappings().is_empty());
    pair.dev.on_bar_mapped(4, WINDOW * 2);
    assert!(mapper.mappings().is_empty());
}

// Keep the wire offsets independent of the VMM implementation. Offset 40 is
// the driver's a2 argument and must never be touched when publishing ret.
fn set_ret(file: &File, slot: u32, ret: i32) {
    let base = u64::from(slot) * NVFWD_SLOT_SIZE as u64;
    file.write_all_at(&ret.to_le_bytes(), base + 20).unwrap();
    file.write_all_at(&[0xa6; 8], base + 40).unwrap();
}

fn get_ret(file: &File, slot: u32) -> i32 {
    let base = u64::from(slot) * NVFWD_SLOT_SIZE as u64;
    let mut bytes = [0; 8];
    file.read_exact_at(&mut bytes, base + 40).unwrap();
    assert_eq!(bytes, [0xa6; 8]);
    file.read_exact_at(&mut bytes[..4], base + 20).unwrap();
    i32::from_le_bytes(bytes[..4].try_into().unwrap())
}

fn expect_kick(peer: &Worker, id: u32) {
    assert_eq!(peer.recv().unwrap().expect(PROXY_OP_KICK).unwrap(), id.to_le_bytes());
}

fn done(peer: &Worker, id: u32, status: i32) {
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&id.to_le_bytes());
    bytes[4..].copy_from_slice(&status.to_le_bytes());
    peer.send(PROXY_OP_KICK_DONE, &bytes).unwrap();
}

#[test]
fn slot_zero_can_depend_on_slot_one_completing_first() {
    let pair = Pair::new(Arc::new(FakeStage2Mapper::new()));
    let file = &pair.files[1];
    thread::scope(|s| {
        let zero = s.spawn(|| pair.dev.bar_write(0, 0, 4, 0));
        expect_kick(&pair.peer, 0);
        let one = s.spawn(|| pair.dev.bar_write(0, 0, 4, 1));
        expect_kick(&pair.peer, 1);
        set_ret(file, 1, 123);
        done(&pair.peer, 1, 0);
        one.join().unwrap();
        assert!(!zero.is_finished());
        assert_eq!(get_ret(file, 1), 123);
        set_ret(file, 0, 456);
        done(&pair.peer, 0, 0);
        zero.join().unwrap();
        assert_eq!(get_ret(file, 0), 456);
    });
    pair.shutdown();
}

#[test]
fn disconnect_wakes_armed_files_and_returns_terminal_poll_events() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let Pair { dev, peer, files, irq } = Pair::new(mapper.clone());
    dev.on_bar_mapped(NVFWD_BAR_SLOTS, WINDOW);
    dev.config_write(MSI_CAP_OFFSET + 4, 4, GICM_DOORBELL_IPA);
    dev.config_write(MSI_CAP_OFFSET + 8, 4, GICM_DOORBELL_IPA >> 32);
    dev.config_write(MSI_CAP_OFFSET + 12, 2, u64::from(MSI_INTID_BASE));
    dev.config_write(MSI_CAP_OFFSET + 2, 2, 1);
    peer.recv().unwrap().expect(PROXY_OP_MSI_STATE).unwrap();

    files[1].write_all_at(&NVFWD_OP_POLL_ARM.to_le_bytes(), 0).unwrap();
    set_ret(&files[1], 0, 0);
    thread::scope(|s| {
        s.spawn(|| dev.bar_write(0, 0, 4, 0));
        expect_kick(&peer, 0);
        done(&peer, 0, 0);
    });
    // The guest is now asleep and will not kick again until it sees MSI.
    drop(peer);
    dev.state.lock().unwrap().reader.take().unwrap().join().unwrap();
    assert_eq!(irq.take_events(), [IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE }]);
    let mut bits = [0; NVFWD_WAKE_BAR_SIZE as usize];
    files[2].read_exact_at(&mut bits, 0).unwrap();
    assert!(bits[..NVFWD_WAKE_FILES as usize / 8].iter().all(|&b| b == 0xff));
    assert!(bits[NVFWD_WAKE_FILES as usize / 8..].iter().all(|&b| b == 0));
    for op in [NVFWD_OP_POLL_ARM, NVFWD_OP_POLL, NVFWD_OP_IOCTL] {
        let ptr = mapping_address(&mapper, WINDOW) as *mut u32;
        // SAFETY: simulate the guest writing the aligned op in its private slot.
        unsafe { ptr.write_volatile(op.to_le()) };
        dev.bar_write(0, 0, 4, 0);
        let expected =
            if op == NVFWD_OP_IOCTL { -libc::EIO } else { i32::from(libc::POLLERR | libc::POLLHUP) };
        assert_eq!(get_ret(&files[1], 0), expected);
        // SAFETY: ret is at byte 20 of the same stable slot.
        assert_eq!(unsafe { ptr.add(5).cast::<i32>().read_volatile() }, expected.to_le());
    }
}

#[test]
fn disconnect_overwrites_stale_results_on_all_slots_and_subsequent_kicks() {
    let Pair { dev, peer, files, .. } = Pair::new(Arc::new(FakeStage2Mapper::new()));
    let file = &files[1];
    thread::scope(|s| {
        for id in 0..NVFWD_SLOTS {
            set_ret(file, id, -777);
            let dev = &dev;
            s.spawn(move || dev.bar_write(0, 0, 4, id.into()));
            expect_kick(&peer, id);
        }
        drop(peer);
    });
    for id in 0..NVFWD_SLOTS {
        assert_eq!(get_ret(file, id), -libc::EIO);
        set_ret(file, id, -777);
        dev.bar_write(0, 0, 4, id.into());
        assert_eq!(get_ret(file, id), -libc::EIO);
    }
    assert!(dev.transport.failed.load(Ordering::Acquire));
}

#[test]
fn failed_completion_propagates_errno_and_aborts_other_slots() {
    for (slot, status, expected) in [(1, -libc::EBUSY, -libc::EBUSY), (1, 1, -libc::EIO), (2, 0, -libc::EIO)]
    {
        let pair = Pair::new(Arc::new(FakeStage2Mapper::new()));
        let file = &pair.files[1];
        thread::scope(|s| {
            for id in [0u32, 1] {
                set_ret(file, id, -777);
                let dev = &pair.dev;
                s.spawn(move || dev.bar_write(0, 0, 4, id.into()));
                expect_kick(&pair.peer, id);
            }
            done(&pair.peer, slot, status);
        });
        assert_eq!(get_ret(file, 0), -libc::EIO);
        assert_eq!(get_ret(file, 1), expected);
        assert!(pair.peer.recv().is_err());
    }
}

#[test]
fn unanswered_kick_times_out_and_closes_the_socket() {
    let pair = Pair::with_config(Arc::new(FakeStage2Mapper::new()), |cfg| {
        cfg.request_timeout = Duration::from_millis(100);
    });
    set_ret(&pair.files[1], 0, -777);
    pair.dev.bar_write(0, 0, 4, 0);
    expect_kick(&pair.peer, 0);
    assert_eq!(get_ret(&pair.files[1], 0), -libc::EIO);
    assert!(pair.peer.recv().is_err());
}

#[test]
fn reset_restores_seventy_live_window_mappings_and_accepts_another_kick() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let pair = Pair::new(mapper.clone());
    pair.dev.on_bar_mapped(4, WINDOW);
    let file = File::from(create_guest_ram_fd(PAGE as usize).unwrap());
    file.write_all_at(&[0x76], 0).unwrap();
    for first in [0, 35] {
        pair.kick(|| {
            for i in first..first + 35 {
                let req = NvfwdWindowMapReq { offset: i * PAGE, len: PAGE, prot: 3, pgoff: 0 };
                assert_eq!(pair.map(PROXY_OP_WINDOW_MAP, &req.encode(), &[file.as_fd()]), 0);
            }
        });
    }
    for i in 0..70 {
        assert_eq!(read_mapping(&mapper, WINDOW + i * PAGE), 0x76);
    }
    thread::scope(|s| {
        let reset = s.spawn(|| pair.dev.reset());
        pair.peer.recv().unwrap().expect(PROXY_OP_RESET).unwrap();
        for i in 0..70 {
            let req = NvfwdWindowRestoreReq { offset: i * PAGE, len: PAGE };
            assert_eq!(pair.map(PROXY_OP_WINDOW_RESTORE, &req.encode(), &[]), 0);
        }
        mapping::assert_guard(mapping_address(&mapper, WINDOW + 69 * PAGE));
        pair.peer.send(PROXY_OP_RESET_DONE, &[]).unwrap();
        reset.join().unwrap();
    });
    assert!(mapper.mappings().is_empty());
    pair.dev.wait_quiet(Duration::ZERO).unwrap();
    pair.kick(|| {});
    pair.shutdown();
}

#[test]
fn a_reset_the_worker_does_not_answer_leaves_the_device_not_quiet() {
    let pair = Pair::new(Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48)));
    thread::scope(|s| {
        let reset = s.spawn(|| pair.dev.reset());
        pair.peer.recv().unwrap().expect(PROXY_OP_RESET).unwrap();
        pair.peer.disconnect();
        reset.join().unwrap();
    });
    assert!(pair.dev.wait_quiet(Duration::ZERO).is_err());
    pair.dev.reset();
    assert!(pair.dev.wait_quiet(Duration::ZERO).is_err(), "a later reset can't ask the worker any more");
}

#[test]
fn overlapping_kicks_renew_the_map_budget_on_each_completion() {
    let pair = Pair::new(Arc::new(FakeStage2Mapper::new()));
    let restore = NvfwdWindowRestoreReq { offset: 0, len: PAGE }.encode();
    thread::scope(|s| {
        let pending = s.spawn(|| pair.dev.bar_write(0, 0, 4, 0));
        expect_kick(&pair.peer, 0);
        for _ in 0..2 {
            pair.kick(|| {
                for _ in 0..MAX_NESTED_MAP_OPS {
                    assert_eq!(pair.map(PROXY_OP_WINDOW_RESTORE, &restore, &[]), 0);
                }
            });
            assert!(!pending.is_finished());
        }
        done(&pair.peer, 0, 0);
        pending.join().unwrap();
    });
    pair.shutdown();
}

#[test]
fn nested_window_operations_are_bounded_per_kick_window() {
    let pair = Pair::new(Arc::new(FakeStage2Mapper::new()));
    let restore = NvfwdWindowRestoreReq { offset: 0, len: PAGE }.encode();
    thread::scope(|s| {
        s.spawn(|| pair.dev.bar_write(0, 0, 4, 1));
        expect_kick(&pair.peer, 1);
        for _ in 0..MAX_NESTED_MAP_OPS {
            assert_eq!(pair.map(PROXY_OP_WINDOW_RESTORE, &restore, &[]), 0);
        }
        pair.peer.send(PROXY_OP_WINDOW_RESTORE, &restore).unwrap();
        assert!(pair.peer.recv().is_err());
    });
    assert!(pair.dev.transport.failed.load(Ordering::Acquire));
}

#[test]
fn slow_fragments_share_one_frame_deadline() {
    use guesthouse_gpu_worker_proto::WorkerFrameHeader;

    let (mut writer, reader) = UnixStream::pair().unwrap();
    let worker = Worker::new(reader, Duration::from_millis(100)).unwrap();
    let header = WorkerFrameHeader::new(PROXY_OP_KICK_DONE, 0, 8).to_bytes();
    writer.write_all(&header[..4]).unwrap();
    thread::scope(|s| {
        s.spawn(move || {
            for fragment in [&header[4..], &[0; 4], &[0; 4]] {
                thread::sleep(Duration::from_millis(45));
                if writer.write_all(fragment).is_err() {
                    break;
                }
            }
        });
        assert!(matches!(worker.recv(), Err(e) if e.kind() == ErrorKind::TimedOut));
    });
}

#[test]
fn late_worker_writes_cannot_replace_the_guest_error_after_timeout() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let pair = Pair::with_config(mapper.clone(), |cfg| cfg.request_timeout = Duration::from_millis(50));
    pair.dev.on_bar_mapped(NVFWD_BAR_SLOTS, WINDOW);
    let id = 4;
    let ret = WINDOW + u64::from(id) * NVFWD_SLOT_SIZE as u64 + 20;
    let guest_ret = || {
        // SAFETY: the live slot is page aligned, ret is word aligned and the
        // device is quiescent between the simulated driver completions.
        let ptr = mapping_address(&mapper, ret) as *const i32;
        i32::from_le(unsafe { ptr.read_volatile() })
    };
    set_ret(&pair.files[1], id, -777);
    assert_eq!(guest_ret(), -777);
    pair.dev.bar_write(0, 0, 4, u64::from(id));
    expect_kick(&pair.peer, id);
    assert_eq!(guest_ret(), -libc::EIO);
    set_ret(&pair.files[1], id, 42);
    assert_eq!(get_ret(&pair.files[1], id), 42);
    assert_eq!(guest_ret(), -libc::EIO);
    pair.dev.bar_write(0, 0, 4, u64::from(id));
    assert_eq!(guest_ret(), -libc::EIO);
    assert_eq!(get_ret(&pair.files[1], id), -libc::EIO);
}

#[test]
fn send_deadline_includes_partial_writes_after_rights_transfer() {
    use guesthouse_gpu_worker_proto::MAX_GPU_WORKER_PAYLOAD;

    let (writer, mut reader) = UnixStream::pair().unwrap();
    let size = 4096i32;
    // SAFETY: size is a live integer and writer owns the stream.
    let rc = unsafe {
        libc::setsockopt(
            writer.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const size).cast(),
            size_of_val(&size) as libc::socklen_t,
        )
    };
    assert_eq!(rc, 0);
    let worker = Worker::new(writer, Duration::from_millis(100)).unwrap();
    let fd = create_guest_ram_fd(PAGE as usize).unwrap();
    let payload = vec![0x5c; MAX_GPU_WORKER_PAYLOAD];
    thread::scope(|s| {
        s.spawn(|| {
            let mut chunk = [0; 8192];
            while reader.read(&mut chunk).unwrap() > 0 {
                thread::sleep(Duration::from_millis(15));
            }
        });
        let result = worker.send_fds(PROXY_OP_WINDOW_MAP, &payload, &[fd.as_fd()]);
        worker.disconnect();
        assert!(matches!(result, Err(e) if e.kind() == ErrorKind::TimedOut));
    });
}
