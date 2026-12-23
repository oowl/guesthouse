// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Queue host filesystem invalidations for the FS worker or supervisor.

use super::shm::{CtrlShmRegion, GHFS_DB_FLAG_REMOVED};
use crate::shm::PipePair;
use guesthouse_kosm_bus_proto::KOSM_FS_INVAL_PATH_MAX;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

const INVAL_QUEUE_CAP: usize = 64;

#[cfg(target_os = "macos")]
mod fsevents;
#[cfg(target_os = "macos")]
pub(super) use fsevents::FsEventWatcher;
#[cfg(target_os = "linux")]
mod inotify;
#[cfg(target_os = "linux")]
pub(super) use inotify::FsEventWatcher;

pub(super) struct InvalEvent {
    pub(super) path: Vec<u8>,
    pub(super) flags: u8,
}

#[derive(Default)]
pub(super) struct InvalQueue {
    pub(super) events: VecDeque<InvalEvent>,
    pub(super) overflow: bool,
}

struct WatchContext {
    #[cfg(target_os = "macos")]
    root: Vec<u8>,
    project: bool,
    ctrl_shm: Arc<CtrlShmRegion>,
    inval_queue: Arc<Mutex<InvalQueue>>,
    inval_pipe: Arc<PipePair>,
}

fn is_ignorable_char(c: char) -> bool {
    let cp = c as u32;
    cp == 0x00AD
        || cp == 0x034F
        || cp == 0x061C
        || (0x115F..=0x1160).contains(&cp)
        || (0x17B4..=0x17B5).contains(&cp)
        || (0x180B..=0x180F).contains(&cp)
        || (0x200B..=0x200F).contains(&cp)
        || (0x202A..=0x202E).contains(&cp)
        || (0x2060..=0x206F).contains(&cp)
        || (0xFE00..=0xFE0F).contains(&cp)
        || cp == 0xFEFF
        || cp == 0xFFA0
        || (0xFFF0..=0xFFFF).contains(&cp)
        || (0xE0000..=0xE0FFF).contains(&cp)
}

fn has_hidden_or_ignorable_component(rel: &[u8]) -> bool {
    for comp in rel.split(|&b| b == b'/') {
        if comp.is_empty() || comp[0] == b'.' {
            return true;
        }
        if let Ok(s) = std::str::from_utf8(comp)
            && s.chars().any(is_ignorable_char)
        {
            return true;
        }
    }
    false
}

impl WatchContext {
    fn enqueue(&self, rel: &[u8], full: bool, removed: bool) -> bool {
        if !self.project && !full && !rel.is_empty() && has_hidden_or_ignorable_component(rel) {
            return false;
        }
        self.ctrl_shm.hdr().host_epoch.fetch_add(1, Ordering::Release);
        if let Ok(mut q) = self.inval_queue.lock() {
            if full
                || rel.is_empty()
                || rel.len() >= KOSM_FS_INVAL_PATH_MAX as usize
                || q.events.len() >= INVAL_QUEUE_CAP
            {
                q.overflow = true;
            } else {
                q.events.push_back(InvalEvent {
                    path: rel.to_vec(),
                    flags: if removed { GHFS_DB_FLAG_REMOVED } else { 0 },
                });
            }
        }
        true
    }
}
