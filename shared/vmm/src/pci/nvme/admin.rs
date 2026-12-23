// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! NVMe 1.4 Admin command dispatch: Identify, Create/Delete I/O Queues, Features, Log Pages,
//! Async Event Request, and Abort.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};

use super::NvmeCore;
use super::io::{io_sq_worker, prp_copy_sparse_to_guest, prp_copy_to_guest};
use super::queues::{AbortOutcome, AdminExecOutcome, CompletionQueue, IoSqEntry, SqWake};
use super::regs::*;

impl NvmeCore {
    pub(super) fn execute_admin_cmd_locked(&self, cmd: &NvmeCmd, page_size: u64) -> AdminExecOutcome {
        let simple =
            |primary: Option<(u32, u16)>| AdminExecOutcome { primary, extra_cqe: None, join_handle: None };
        match cmd.opcode {
            ADM_IDENTIFY => simple(Some((0, self.admin_identify(cmd, page_size)))),
            ADM_CREATE_IO_CQ => simple(Some((0, self.admin_create_io_cq(cmd, page_size)))),
            ADM_DELETE_IO_CQ => simple(Some((0, self.admin_delete_io_cq(cmd)))),
            ADM_CREATE_IO_SQ => simple(Some((0, self.admin_create_io_sq(cmd, page_size)))),
            ADM_DELETE_IO_SQ => {
                let (status, join_handle) = self.admin_delete_io_sq(cmd);
                AdminExecOutcome { primary: Some((0, status)), extra_cqe: None, join_handle }
            }
            ADM_SET_FEATURES => simple(Some(self.admin_set_features(cmd))),
            ADM_GET_FEATURES => simple(Some(self.admin_get_features(cmd))),
            ADM_GET_LOG_PAGE => simple(Some((0, self.admin_get_log_page(cmd, page_size)))),
            ADM_ASYNC_EVENT_REQ => simple(self.admin_async_event_req(cmd)),
            ADM_ABORT => {
                let abort = self.admin_abort(cmd);
                AdminExecOutcome {
                    primary: Some(abort.primary),
                    extra_cqe: abort.aborted_aer,
                    join_handle: None,
                }
            }
            _ => simple(Some((0, NVME_INVALID_OPCODE | NVME_DNR))),
        }
    }

    fn admin_identify(&self, cmd: &NvmeCmd, page_size: u64) -> u16 {
        let cns = (cmd.dw10 & 0xff) as u8;
        match cns {
            CNS_IDENTIFY_CTRL => {
                let data = self.build_identify_controller();
                match prp_copy_to_guest(&self.mem, page_size, cmd.prp1, cmd.prp2, &data) {
                    Ok(()) => NVME_SUCCESS,
                    Err(st) => st,
                }
            }
            CNS_IDENTIFY_NS => {
                if cmd.nsid != NVME_NSID_PRIMARY && cmd.nsid != NVME_NSID_BROADCAST {
                    return NVME_INVALID_NSID | NVME_DNR;
                }
                let data = self.build_identify_namespace();
                match prp_copy_to_guest(&self.mem, page_size, cmd.prp1, cmd.prp2, &data) {
                    Ok(()) => NVME_SUCCESS,
                    Err(st) => st,
                }
            }
            CNS_ACTIVE_NS_LIST => {
                if cmd.nsid >= NVME_NSID_BROADCAST - 1 {
                    return NVME_INVALID_NSID | NVME_DNR;
                }
                let mut data = [0u8; 4096];
                if cmd.nsid == 0 {
                    data[0..4].copy_from_slice(&NVME_NSID_PRIMARY.to_le_bytes());
                }
                match prp_copy_to_guest(&self.mem, page_size, cmd.prp1, cmd.prp2, &data) {
                    Ok(()) => NVME_SUCCESS,
                    Err(st) => st,
                }
            }
            CNS_NS_DESCR_LIST => {
                if cmd.nsid != NVME_NSID_PRIMARY {
                    return NVME_INVALID_NSID | NVME_DNR;
                }
                let mut data = [0u8; 4096];
                let uuid = derive_ns_uuid(&self.serial);
                data[0] = 0x03; // NIDT = UUID
                data[1] = 16; // NIDL = 16 bytes
                data[4..20].copy_from_slice(&uuid);
                match prp_copy_to_guest(&self.mem, page_size, cmd.prp1, cmd.prp2, &data) {
                    Ok(()) => NVME_SUCCESS,
                    Err(st) => st,
                }
            }
            _ => NVME_INVALID_FIELD | NVME_DNR,
        }
    }

    fn build_identify_controller(&self) -> [u8; 4096] {
        let mut id = [0u8; 4096];
        id[0..2].copy_from_slice(&PCI_VENDOR_REDHAT.to_le_bytes());
        id[2..4].copy_from_slice(&PCI_SUBSYS_VENDOR_VIRTIO.to_le_bytes());
        write_ascii_padded(&mut id[4..24], &self.serial);
        write_ascii_padded(&mut id[24..64], "Guesthouse NVMe");
        write_ascii_padded(&mut id[64..72], "1.4.0   ");
        id[72] = 6; // RAB
        id[73..76].copy_from_slice(&[0x00, 0x00, 0x00]); // IEEE OUI
        id[76] = 0; // CMIC
        id[77] = NVME_MDTS; // MDTS = 7 (512 KiB)
        let cntlid = u16::from(self.bdf.dev).max(1);
        id[78..80].copy_from_slice(&cntlid.to_le_bytes()); // CNTLID
        id[80..84].copy_from_slice(&NVME_SPEC_VER_1_4.to_le_bytes()); // VER = 1.4.0
        id[111] = 1; // CNTRLTYPE = I/O Controller
        id[256..258].copy_from_slice(&0u16.to_le_bytes()); // OACS
        id[258] = 3; // ACL
        id[259] = 3; // AERL (4 concurrent AERs)
        id[260] = 0x02; // FRMW (1 firmware slot)
        id[261] = 0x04; // LPA (extended log page offset & length)
        id[262] = 63; // ELPE
        id[263] = 0; // NPSS (1 power state)
        id[266..268].copy_from_slice(&NVME_TEMP_WARN_K.to_le_bytes()); // WCTEMP
        id[268..270].copy_from_slice(&NVME_TEMP_CRIT_K.to_le_bytes()); // CCTEMP
        id[512] = 0x66; // SQES (min 64B, max 64B)
        id[513] = 0x44; // CQES (min 16B, max 16B)
        id[516..520].copy_from_slice(&1u32.to_le_bytes()); // NN = 1 namespace
        let oncs: u16 = (1 << 2) | (1 << 3); // Dataset Management + Write Zeroes
        id[520..522].copy_from_slice(&oncs.to_le_bytes());
        id[525] = u8::from(self.backend.writeback()); // VWC = Volatile Write Cache present
        id[526..528].copy_from_slice(&0u16.to_le_bytes()); // AWUN
        id[528..530].copy_from_slice(&0u16.to_le_bytes()); // AWUPF
        let subnqn = subsystem_nqn(&self.serial);
        // It ends in a zero, which is there already.
        let copy_len = subnqn.len().min(SUBNQN_SIZE - 1);
        id[768..768 + copy_len].copy_from_slice(&subnqn.as_bytes()[..copy_len]);
        // Power State 0 descriptor at offset 2048.
        id[2048..2050].copy_from_slice(&2500u16.to_le_bytes()); // MP = 25.00W
        id[2052..2056].copy_from_slice(&0x10u32.to_le_bytes()); // ENLAT
        id[2056..2060].copy_from_slice(&0x04u32.to_le_bytes()); // EXLAT
        id
    }

    pub(super) fn build_identify_namespace(&self) -> [u8; 4096] {
        let mut ns = [0u8; 4096];
        let lba = lba_bytes(self.backend.as_ref());
        let total_sectors = self.backend.capacity_bytes() / lba;
        let total_bytes = u128::from(total_sectors) * u128::from(lba);

        ns[0..8].copy_from_slice(&total_sectors.to_le_bytes()); // NSZE
        ns[8..16].copy_from_slice(&total_sectors.to_le_bytes()); // NCAP
        ns[16..24].copy_from_slice(&total_sectors.to_le_bytes()); // NUSE
        ns[24] = 1 << 4; // NSFEAT: OPTPERF (NPWG/NPWA/NPDG/NPDA/NOWS valid)
        ns[25] = 0; // NLBAF (1 LBA format, 0-based)
        ns[26] = 0; // FLBAS (format 0)
        ns[28] = 0; // DPC
        ns[33] = 0x08; // DLFEAT: bit 3 = Write Zeroes DEAC supported (bits 2:0 = 0, discard may skip partial clusters/edges)
        ns[48..64].copy_from_slice(&total_bytes.to_le_bytes()); // NVMCAP
        // Advertise 4 KiB preferred write/deallocate geometry (0-based in logical blocks: 7 of 512 B).
        let phys_sectors = (u64::from(self.backend.physical_block_size()) / lba).max(1);
        let discard_sectors = (u64::from(self.backend.discard_granularity()) / lba).max(1);
        let npw = (phys_sectors - 1).min(u64::from(u16::MAX)) as u16;
        let npd = (discard_sectors - 1).min(u64::from(u16::MAX)) as u16;
        ns[64..66].copy_from_slice(&npw.to_le_bytes()); // NPWG
        ns[66..68].copy_from_slice(&npw.to_le_bytes()); // NPWA
        ns[68..70].copy_from_slice(&npd.to_le_bytes()); // NPDG
        ns[70..72].copy_from_slice(&npd.to_le_bytes()); // NPDA
        ns[72..74].copy_from_slice(&npw.to_le_bytes()); // NOWS
        if self.backend.read_only() {
            ns[99] = 1; // NSATTR bit 0 = Read-Only
        }
        let lbaf0: u32 = lba.trailing_zeros() << 16; // MS = 0, LBADS = 9 (512 bytes) or 12 (4096), RP = 0
        ns[128..132].copy_from_slice(&lbaf0.to_le_bytes());
        ns
    }

    fn admin_create_io_cq(&self, cmd: &NvmeCmd, page_size: u64) -> u16 {
        let cqid = (cmd.dw10 & 0xffff) as u16;
        let qsize = ((cmd.dw10 >> 16) & 0xffff) as u16;
        let pc = (cmd.dw11 & 1) != 0;
        let ien = ((cmd.dw11 >> 1) & 1) != 0;
        let iv = ((cmd.dw11 >> 16) & 0xffff) as u16;
        let prp1 = cmd.prp1;

        let cc = self.ctrl.lock().unwrap().cc;
        let iosqes = (cc >> CC_IOSQES_SHIFT) & CC_IOSQES_MASK;
        let iocqes = (cc >> CC_IOCQES_SHIFT) & CC_IOCQES_MASK;
        if (iosqes != 0 && iosqes != 6) || (iocqes != 0 && iocqes != 4) {
            return NVME_MAX_QSIZE_EXCEEDED | NVME_DNR;
        }
        if cqid == 0 || cqid > self.max_io_queues {
            return NVME_INVALID_QID | NVME_DNR;
        }
        if qsize == 0 || qsize > NVME_MQES {
            return NVME_MAX_QSIZE_EXCEEDED | NVME_DNR;
        }
        if !pc {
            return NVME_INVALID_FIELD | NVME_DNR;
        }
        if (prp1 & (page_size - 1)) != 0 {
            return NVME_INVALID_PRP_OFFSET | NVME_DNR;
        }
        if ien && iv >= MSIX_VECTORS {
            return NVME_INVALID_IRQ_VECTOR | NVME_DNR;
        }

        let entries = qsize + 1;
        if self.mem.checked_offset(prp1, usize::from(entries) * 16).is_none() {
            return NVME_DATA_TRAS_ERROR | NVME_DNR;
        }

        let idx = usize::from(cqid);
        {
            let mut db = self.doorbells.write().unwrap();
            if db.cqs[idx].is_some() {
                return NVME_INVALID_QID | NVME_DNR;
            }
            db.cqs[idx] = Some(Arc::new(CompletionQueue::new(
                cqid,
                prp1,
                entries,
                iv,
                ien,
                Arc::clone(&self.coalescing),
            )));
            db.publish_snapshot(&self.doorbell_snap);
        }
        self.ctrl.lock().unwrap().qs_created = true;
        NVME_SUCCESS
    }

    fn admin_delete_io_cq(&self, cmd: &NvmeCmd) -> u16 {
        let cqid = (cmd.dw10 & 0xffff) as u16;
        if cqid == 0 || cqid > self.max_io_queues {
            return NVME_INVALID_CQID | NVME_DNR;
        }
        let idx = usize::from(cqid);
        let removed = {
            let mut db = self.doorbells.write().unwrap();
            let Some(ref cq) = db.cqs[idx] else {
                return NVME_INVALID_CQID | NVME_DNR;
            };
            if cq.attached_sqs.load(Ordering::Acquire) != 0 {
                return NVME_INVALID_QUEUE_DEL | NVME_DNR;
            }
            cq.mark_closing();
            let old = db.cqs[idx].take();
            db.publish_snapshot(&self.doorbell_snap);
            old
        };
        if removed.is_some() {
            self.irq.clear_cq_pending(cqid);
        }
        NVME_SUCCESS
    }

    fn admin_create_io_sq(&self, cmd: &NvmeCmd, page_size: u64) -> u16 {
        let sqid = (cmd.dw10 & 0xffff) as u16;
        let qsize = ((cmd.dw10 >> 16) & 0xffff) as u16;
        let pc = (cmd.dw11 & 1) != 0;
        let cqid = ((cmd.dw11 >> 16) & 0xffff) as u16;
        let prp1 = cmd.prp1;

        if cqid == 0 || cqid > self.max_io_queues {
            return NVME_INVALID_CQID | NVME_DNR;
        }
        if sqid == 0 || sqid > self.max_io_queues {
            return NVME_INVALID_QID | NVME_DNR;
        }
        if qsize == 0 || qsize > NVME_MQES {
            return NVME_MAX_QSIZE_EXCEEDED | NVME_DNR;
        }
        if !pc {
            return NVME_INVALID_FIELD | NVME_DNR;
        }
        if (prp1 & (page_size - 1)) != 0 {
            return NVME_INVALID_PRP_OFFSET | NVME_DNR;
        }

        let entries = qsize + 1;
        if self.mem.checked_offset(prp1, usize::from(entries) * 64).is_none() {
            return NVME_DATA_TRAS_ERROR | NVME_DNR;
        }

        let sq_idx = usize::from(sqid);
        let cq_idx = usize::from(cqid);
        let cq = {
            let db = self.doorbells.read().unwrap();
            if db.io_sqs[sq_idx].is_some() {
                return NVME_INVALID_QID | NVME_DNR;
            }
            let Some(ref cq) = db.cqs[cq_idx] else {
                return NVME_INVALID_CQID | NVME_DNR;
            };
            Arc::clone(cq)
        };

        let wake = Arc::new(SqWake::new());
        let worker_wake = Arc::clone(&wake);
        let worker_cq = Arc::clone(&cq);
        let worker_backend = Arc::clone(&self.backend);
        let worker_mem = Arc::clone(&self.mem);
        let worker_irq = Arc::clone(&self.irq);
        let worker_counters = Arc::clone(&self.counters);
        let worker_vwc = Arc::clone(&self.vwc_enabled);
        let worker_pool = Arc::clone(&self.io_pool);
        let thread_name = format!("nvme-{}-sq{sqid}", self.serial);

        let handle = match thread::Builder::new().name(thread_name).spawn(move || {
            io_sq_worker(
                sqid,
                prp1,
                entries,
                page_size,
                worker_wake,
                worker_cq,
                worker_backend,
                worker_mem,
                worker_irq,
                worker_counters,
                worker_vwc,
                worker_pool,
            );
        }) {
            Ok(h) => h,
            Err(_) => return NVME_DATA_TRAS_ERROR | NVME_DNR,
        };

        {
            let mut db = self.doorbells.write().unwrap();
            cq.attached_sqs.fetch_add(1, Ordering::AcqRel);
            db.io_sqs[sq_idx] = Some(IoSqEntry { size: entries, cq, wake, worker: Some(handle) });
            db.publish_snapshot(&self.doorbell_snap);
        }
        NVME_SUCCESS
    }

    fn admin_delete_io_sq(&self, cmd: &NvmeCmd) -> (u16, Option<JoinHandle<()>>) {
        let sqid = (cmd.dw10 & 0xffff) as u16;
        if sqid == 0 || sqid > self.max_io_queues {
            return (NVME_INVALID_QID | NVME_DNR, None);
        }
        let idx = usize::from(sqid);
        let removed = {
            let mut db = self.doorbells.write().unwrap();
            let old = db.io_sqs[idx].take();
            if old.is_some() {
                db.publish_snapshot(&self.doorbell_snap);
            }
            old
        };
        let Some(mut sq) = removed else {
            return (NVME_INVALID_QID | NVME_DNR, None);
        };
        sq.wake.request_stop();
        sq.cq.wake_waiters();
        self.io_pool.wake_submitters();
        sq.cq.attached_sqs.fetch_sub(1, Ordering::AcqRel);
        (NVME_SUCCESS, sq.worker.take())
    }

    fn admin_set_features(&self, cmd: &NvmeCmd) -> (u32, u16) {
        let fid = (cmd.dw10 & 0xff) as u8;
        let save = (cmd.dw10 >> 31) & 1;
        if save != 0 {
            return (0, NVME_FID_NOT_SAVEABLE | NVME_DNR);
        }

        let mut need_flush = false;
        let res = {
            let mut st = self.ctrl.lock().unwrap();
            match fid {
                FID_ARBITRATION => {
                    st.features.arbitration = cmd.dw11;
                    (0, NVME_SUCCESS)
                }
                FID_POWER_MANAGEMENT => {
                    let ps = cmd.dw11 & 0x1f;
                    if ps != 0 {
                        (0, NVME_INVALID_FIELD | NVME_DNR)
                    } else {
                        st.features.power_mgmt = cmd.dw11 & 0xff;
                        (0, NVME_SUCCESS)
                    }
                }
                FID_TEMPERATURE_THRESHOLD => {
                    let tmpsel = (cmd.dw11 >> 16) & 0xf;
                    let thsel = (cmd.dw11 >> 20) & 0x3;
                    if tmpsel == 0 {
                        match thsel {
                            0 => st.features.temp_thresh_hi = (cmd.dw11 & 0xffff) as u16,
                            1 => st.features.temp_thresh_low = (cmd.dw11 & 0xffff) as u16,
                            _ => return (0, NVME_INVALID_FIELD | NVME_DNR),
                        }
                    }
                    (0, NVME_SUCCESS)
                }
                FID_ERROR_RECOVERY => {
                    st.features.err_recovery = cmd.dw11;
                    (0, NVME_SUCCESS)
                }
                FID_VOLATILE_WRITE_CACHE => {
                    if !self.backend.writeback() {
                        st.features.vwc = 0;
                        self.vwc_enabled.store(false, Ordering::Release);
                        (0, NVME_SUCCESS)
                    } else {
                        let enable = cmd.dw11 & 1;
                        if enable == 0 && st.features.vwc != 0 {
                            need_flush = true;
                        }
                        st.features.vwc = enable;
                        self.vwc_enabled.store(enable != 0, Ordering::Release);
                        (0, NVME_SUCCESS)
                    }
                }
                FID_NUMBER_OF_QUEUES => {
                    if st.qs_created {
                        return (0, NVME_CMD_SEQ_ERROR | NVME_DNR);
                    }
                    let nsqr = cmd.dw11 & 0xffff;
                    let ncqr = (cmd.dw11 >> 16) & 0xffff;
                    if nsqr == 0xffff || ncqr == 0xffff {
                        return (0, NVME_INVALID_FIELD | NVME_DNR);
                    }
                    let alloc = u32::from(self.max_io_queues - 1);
                    ((alloc << 16) | alloc, NVME_SUCCESS)
                }
                FID_INTERRUPT_COALESCING => {
                    let val = cmd.dw11 & 0xffff;
                    st.features.int_coalescing = val;
                    self.coalescing.set_int_coalescing(val);
                    (0, NVME_SUCCESS)
                }
                FID_INTERRUPT_VECTOR_CONF => {
                    let iv = (cmd.dw11 & 0xffff) as usize;
                    if iv >= usize::from(MSIX_VECTORS) {
                        return (0, NVME_INVALID_FIELD | NVME_DNR);
                    }
                    let cd = (cmd.dw11 & (1 << 16)) != 0;
                    st.features.int_vector_cd[iv] = cd;
                    self.coalescing.set_vector_cd(iv as u16, cd);
                    (0, NVME_SUCCESS)
                }
                FID_WRITE_ATOMICITY => {
                    st.features.write_atomicity = cmd.dw11 & 1;
                    (0, NVME_SUCCESS)
                }
                FID_ASYNC_EVENT_CONF => {
                    st.features.async_event_cfg = cmd.dw11;
                    (0, NVME_SUCCESS)
                }
                FID_SW_PROGRESS_MARKER => {
                    st.features.sw_progress_marker = (cmd.dw11 & 0xff) as u8;
                    (0, NVME_SUCCESS)
                }
                _ => (0, NVME_INVALID_FIELD | NVME_DNR),
            }
        };

        if need_flush {
            self.io_pool.wait_pending_writes();
            let _ = self.backend.flush();
        }
        res
    }

    fn admin_get_features(&self, cmd: &NvmeCmd) -> (u32, u16) {
        let fid = (cmd.dw10 & 0xff) as u8;
        let sel = (cmd.dw10 >> 8) & 0x7;

        let supported = matches!(
            fid,
            FID_ARBITRATION
                | FID_POWER_MANAGEMENT
                | FID_TEMPERATURE_THRESHOLD
                | FID_ERROR_RECOVERY
                | FID_VOLATILE_WRITE_CACHE
                | FID_NUMBER_OF_QUEUES
                | FID_INTERRUPT_COALESCING
                | FID_INTERRUPT_VECTOR_CONF
                | FID_WRITE_ATOMICITY
                | FID_ASYNC_EVENT_CONF
                | FID_SW_PROGRESS_MARKER
        );
        if !supported {
            return (0, NVME_INVALID_FIELD | NVME_DNR);
        }

        // Select = 3 returns Supported Capabilities bitmask (bit 2 = changeable).
        if sel == 3 {
            let cap = if fid == FID_NUMBER_OF_QUEUES { 0 } else { 1 << 2 };
            return (cap, NVME_SUCCESS);
        }

        let use_default = sel == 1 || sel == 2;
        let st = self.ctrl.lock().unwrap();
        let val = match fid {
            FID_ARBITRATION => {
                if use_default {
                    0x0000_0007
                } else {
                    st.features.arbitration
                }
            }
            FID_POWER_MANAGEMENT => {
                if use_default {
                    0
                } else {
                    st.features.power_mgmt
                }
            }
            FID_TEMPERATURE_THRESHOLD => {
                let tmpsel = (cmd.dw11 >> 16) & 0xf;
                let thsel = (cmd.dw11 >> 20) & 0x3;
                if tmpsel != 0 {
                    0
                } else {
                    match thsel {
                        0 => {
                            u32::from(if use_default { NVME_TEMP_WARN_K } else { st.features.temp_thresh_hi })
                        }
                        1 => u32::from(if use_default { 0 } else { st.features.temp_thresh_low }),
                        _ => return (0, NVME_INVALID_FIELD | NVME_DNR),
                    }
                }
            }
            FID_ERROR_RECOVERY => {
                if use_default {
                    0
                } else {
                    st.features.err_recovery
                }
            }
            FID_VOLATILE_WRITE_CACHE => {
                if use_default {
                    u32::from(self.backend.writeback())
                } else {
                    st.features.vwc
                }
            }
            FID_NUMBER_OF_QUEUES => {
                let alloc = u32::from(self.max_io_queues - 1);
                (alloc << 16) | alloc
            }
            FID_INTERRUPT_COALESCING => {
                if use_default {
                    0
                } else {
                    st.features.int_coalescing
                }
            }
            FID_INTERRUPT_VECTOR_CONF => {
                let iv = (cmd.dw11 & 0xffff) as usize;
                if iv >= usize::from(MSIX_VECTORS) {
                    return (0, NVME_INVALID_FIELD | NVME_DNR);
                }
                let cd = if use_default { iv == 0 } else { st.features.int_vector_cd[iv] };
                (iv as u32) | if cd { 1 << 16 } else { 0 }
            }
            FID_WRITE_ATOMICITY => {
                if use_default {
                    0
                } else {
                    st.features.write_atomicity
                }
            }
            FID_ASYNC_EVENT_CONF => {
                if use_default {
                    0
                } else {
                    st.features.async_event_cfg
                }
            }
            FID_SW_PROGRESS_MARKER => {
                if use_default {
                    0
                } else {
                    u32::from(st.features.sw_progress_marker)
                }
            }
            _ => unreachable!(),
        };
        (val, NVME_SUCCESS)
    }

    fn admin_get_log_page(&self, cmd: &NvmeCmd, page_size: u64) -> u16 {
        let lid = (cmd.dw10 & 0xff) as u8;
        let numdl = u64::from((cmd.dw10 >> 16) & 0xffff);
        let numdu = u64::from(cmd.dw11 & 0xffff);
        let numd = ((numdu << 16) | numdl) + 1;
        let Some(byte_len_u64) = numd.checked_mul(4) else {
            return NVME_INVALID_FIELD | NVME_DNR;
        };
        if byte_len_u64 > NVME_MAX_TRANSFER_BYTES as u64 {
            return NVME_INVALID_FIELD | NVME_DNR;
        }
        let byte_len = byte_len_u64 as usize;

        let lpo = (u64::from(cmd.dw13) << 32) | u64::from(cmd.dw12);
        if (lpo & 0x3) != 0 {
            return NVME_INVALID_FIELD | NVME_DNR;
        }

        match lid {
            LID_ERROR_INFO | LID_CHANGED_NS_LIST => {
                // Zero-filled log page streamed directly into guest PRPs with zero staging Vec.
                match prp_copy_sparse_to_guest(&self.mem, page_size, cmd.prp1, cmd.prp2, byte_len, &[], lpo) {
                    Ok(()) => NVME_SUCCESS,
                    Err(st) => st,
                }
            }
            LID_SMART_HEALTH => {
                let mut smart = [0u8; 512];
                smart[0] = 0; // critical_warning
                smart[1..3].copy_from_slice(&NVME_TEMP_DEFAULT_K.to_le_bytes());
                smart[3] = 100; // available_spare (%)
                smart[4] = 10; // available_spare_threshold (%)
                smart[5] = 0; // percentage_used
                let units_rd = u128::from(self.counters.rd_bytes() / (512 * 1000));
                let units_wr = u128::from(self.counters.wr_bytes() / (512 * 1000));
                smart[32..48].copy_from_slice(&units_rd.to_le_bytes());
                smart[48..64].copy_from_slice(&units_wr.to_le_bytes());
                match prp_copy_sparse_to_guest(
                    &self.mem, page_size, cmd.prp1, cmd.prp2, byte_len, &smart, lpo,
                ) {
                    Ok(()) => NVME_SUCCESS,
                    Err(st) => st,
                }
            }
            LID_FW_SLOT_INFO => {
                let mut fw = [0u8; 512];
                fw[0] = 0x01; // Active Firmware Info: slot 1
                fw[8..16].copy_from_slice(b"1.4.0   ");
                match prp_copy_sparse_to_guest(&self.mem, page_size, cmd.prp1, cmd.prp2, byte_len, &fw, lpo) {
                    Ok(()) => NVME_SUCCESS,
                    Err(st) => st,
                }
            }
            LID_CMD_EFFECTS => {
                let mut eff = [0u8; 4096];
                // Mark supported Admin commands (CSUPP = bit 0).
                for opc in [
                    ADM_DELETE_IO_SQ,
                    ADM_CREATE_IO_SQ,
                    ADM_GET_LOG_PAGE,
                    ADM_DELETE_IO_CQ,
                    ADM_CREATE_IO_CQ,
                    ADM_IDENTIFY,
                    ADM_ABORT,
                    ADM_SET_FEATURES,
                    ADM_GET_FEATURES,
                    ADM_ASYNC_EVENT_REQ,
                ] {
                    let off = usize::from(opc) * 4;
                    eff[off..off + 4].copy_from_slice(&1u32.to_le_bytes());
                }
                // Mark supported NVM I/O commands (offset 1024 + opcode * 4).
                for (opc, val) in [
                    (IO_FLUSH, 1u32),
                    (IO_WRITE, 3u32), // CSUPP | LBCC
                    (IO_READ, 1u32),
                    (IO_WRITE_ZEROES, 3u32),
                    (IO_DATASET_MANAGEMENT, 3u32),
                ] {
                    let off = 1024 + usize::from(opc) * 4;
                    eff[off..off + 4].copy_from_slice(&val.to_le_bytes());
                }
                match prp_copy_sparse_to_guest(&self.mem, page_size, cmd.prp1, cmd.prp2, byte_len, &eff, lpo)
                {
                    Ok(()) => NVME_SUCCESS,
                    Err(st) => st,
                }
            }
            _ => NVME_INVALID_LOG_ID | NVME_DNR,
        }
    }

    fn admin_async_event_req(&self, cmd: &NvmeCmd) -> Option<(u32, u16)> {
        let mut st = self.ctrl.lock().unwrap();
        if st.outstanding_aers.len() >= NVME_MAX_AERS {
            return Some((0, NVME_AER_LIMIT_EXCEEDED | NVME_DNR));
        }
        st.outstanding_aers.push(cmd.cid);
        // Hold outstanding AER without completing until an async event or abort occurs.
        None
    }

    fn admin_abort(&self, cmd: &NvmeCmd) -> AbortOutcome {
        let sqid = (cmd.dw10 & 0xffff) as u16;
        let target_cid = ((cmd.dw10 >> 16) & 0xffff) as u16;
        if sqid == 0 {
            let mut st = self.ctrl.lock().unwrap();
            if let Some(pos) = st.outstanding_aers.iter().position(|&c| c == target_cid) {
                st.outstanding_aers.remove(pos);
                return AbortOutcome {
                    primary: (0, NVME_SUCCESS),
                    aborted_aer: Some((target_cid, 0, NVME_CMD_ABORT_REQ)),
                };
            }
        }
        // DW0 = 1 indicates command could not be aborted (already completed or not found).
        AbortOutcome { primary: (1, NVME_SUCCESS), aborted_aer: None }
    }
}

fn write_ascii_padded(dst: &mut [u8], s: &str) {
    dst.fill(b' ');
    let bytes = s.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

const SUBNQN_SIZE: usize = 256;
/// The serial number a machine's first disk has unless it's given one, and the name such disks have
/// always had.
const FIRST_DISK: (&str, &str) = ("win0", "nvme-0");

/// The name of the controller's subsystem. Linux takes two controllers of one name for one subsystem,
/// and leaves the second out, as neither says it can share one.
pub(super) fn subsystem_nqn(serial: &str) -> String {
    let name = if serial == FIRST_DISK.0 { FIRST_DISK.1 } else { serial };
    format!("nqn.2026-12.com.guesthouse:{name}")
}

pub(super) fn derive_ns_uuid(serial: &str) -> [u8; 16] {
    fn fnv1a_64(mut h: u64, data: &[u8]) -> u64 {
        for &b in data {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }
    let hi = fnv1a_64(0xcbf2_9ce4_8422_2325, b"guesthouse-nvme-ns1-hi:");
    let hi = fnv1a_64(hi, serial.as_bytes());
    let lo = fnv1a_64(0x8422_2325_cbf2_9ce4, b"guesthouse-nvme-ns1-lo:");
    let lo = fnv1a_64(lo, serial.as_bytes());

    let mut uuid = [0u8; 16];
    uuid[0..8].copy_from_slice(&hi.to_be_bytes());
    uuid[8..16].copy_from_slice(&lo.to_be_bytes());
    // RFC 4122 v5 version & variant bits.
    uuid[6] = (uuid[6] & 0x0f) | 0x50;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    uuid
}
