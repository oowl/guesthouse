// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What a machine on a Linux host saves when it ends: its disks, its firmware's variables, and its TPM.

use std::io;
use std::sync::Arc;

use crate::devices::TpmCrb;
use crate::pci::{AhciPci, NvmePci};
use crate::storage::last_saves::{LastSaves, Save};
use crate::virtio::VirtioBlkDevice;

pub(in crate::machine) fn last_saves<'a>(
    nvme: impl Iterator<Item = &'a Arc<NvmePci>>,
    virtio: &[Arc<VirtioBlkDevice>],
    sata: &[Arc<AhciPci>],
    nvram: Option<impl FnOnce() -> io::Result<()> + Send + 'static>,
    tpm: Option<&Arc<TpmCrb>>,
) -> Result<Arc<LastSaves>, String> {
    let mut saves: Vec<Save> = Vec::new();
    for (index, nvme) in nvme.enumerate() {
        let nvme = Arc::clone(nvme);
        saves.push((format!("NVMe disk {index}"), Box::new(move || nvme.shutdown())));
    }
    for (index, blk) in virtio.iter().enumerate() {
        let blk = Arc::clone(blk);
        saves.push((format!("virtio disk {index}"), Box::new(move || blk.shutdown())));
    }
    for (index, disk) in sata.iter().enumerate() {
        let disk = Arc::clone(disk);
        saves.push((format!("SATA disk {index}"), Box::new(move || disk.shutdown_disk())));
    }
    if let Some(flush) = nvram {
        let flush = move || {
            let flushed = flush();
            if let Err(err) = &flushed {
                eprintln!("guesthouse-vmm: flush OVMF NVRAM failed: {err}");
            }
            flushed.is_ok()
        };
        saves.push(("OVMF NVRAM".into(), Box::new(flush)));
    }
    if let Some(tpm) = tpm.cloned() {
        let save = move || {
            tpm.shutdown();
            true
        };
        saves.push(("TPM".into(), Box::new(save)));
    }
    LastSaves::new(saves).map_err(|e| format!("start the watch over the last flushes: {e}"))
}
