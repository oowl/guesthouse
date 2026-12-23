//! A Windows machine made for the native backend. Its install runs on QEMU, so until it is over, a file in
//! the machine's folder keeps the choice, as one does for lean Windows. It is no setting: a Guesthouse
//! from before it could not open the machine then.

use crate::context::Context;
use crate::failure::Result;
use crate::machine::Machine;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

const FILE: &str = "made-for-native";

fn file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(FILE)
}

/// Whether the machine goes to the native backend at the end of its install.
pub fn is_made_for_native(context: &Context, machine: &Machine) -> bool {
    machine.installing && file(context, machine).is_file()
}

/// Keeps the choice, and the disk on NVMe. The first start on QEMU would move it to QEMU's virtio, and a
/// Windows that starts from that one can't go. It stays there also if the machine doesn't get to go, so its
/// user can still switch it, and is moved when they ask, as any disk kept off virtio is.
pub(crate) fn keep(context: &Context, machine: &Machine) -> Result<()> {
    crate::actions::leave_virtio(context, machine)?;
    Ok(fs::write(file(context, machine), "")?)
}

/// Takes the choice away, and says whether there was one.
pub(crate) fn take(context: &Context, machine: &Machine) -> Result<bool> {
    match fs::remove_file(file(context, machine)) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        removed => Ok(removed.map(|()| true)?),
    }
}
