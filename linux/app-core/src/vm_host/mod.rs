//! How a VM starts and stops. Everything that knows how the VM (QEMU or native `guesthouse-vmm`)
//! and the daemon are brought up is behind [`VmHost`], as the daemon's start-up is changing.
//! Machines with and without a GPU both go through it.

mod android_stop;
mod local;
mod macos_stop;
mod private_files;
mod qemu_probe;
mod stale;

pub use local::{LocalHost, MACHINE_NOTE, last_words, sound_on_this_host};

use crate::context::Context;
use crate::failure::Result;
use crate::machine::Machine;
use crate::vm_args::VmPlan;
use crate::vm_control::vm_in_slot;

/// How a VM stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// The guest shut itself down.
    Cleanly,
    /// The guest took too long, so QEMU was told to end. For the guest that's a power cut.
    TurnedOff,
}

pub trait VmHost: Send + Sync {
    /// Starts the VM, with the daemon first if the plan has a GPU, and returns once it answers.
    fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()>;
    /// Asks the guest to shut down, and waits this long before turning it off. One that is off and could
    /// not save everything is an error too, so that nothing starts it again by itself.
    fn stop(&self, machine: &Machine, seconds: u64) -> Result<Stopped>;
    /// Ends the daemon and gives back the shared memory, once QEMU has gone.
    fn release(&self) -> Result<()>;
}

/// Presses a key in the VM in this process's slot.
pub fn send_key(context: &Context, key: &str) {
    let _ = vm_in_slot(context, None).send_key(key);
}

#[cfg(test)]
pub mod stand_in {
    use super::*;
    use crate::failure::Failure;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct RecordingHost {
        pub calls: Mutex<Vec<String>>,
        pub plans: Mutex<Vec<VmPlan>>,
        pub stop_answer: Mutex<Option<Result<Stopped>>>,
        pub start_failure: Mutex<Option<Failure>>,
        /// The failure of every start with the disk on NVMe, as from a Windows that can't boot there.
        pub nvme_failure: Mutex<Option<Failure>>,
        /// The failure of every start with the disk on virtio, as from a Windows that can't boot there.
        pub virtio_disk_failure: Mutex<Option<Failure>>,
    }

    impl RecordingHost {
        fn note(&self, text: String) {
            self.calls.lock().unwrap().push(text);
        }

        pub fn said(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl VmHost for RecordingHost {
        fn start(&self, plan: &VmPlan, _machine: &Machine) -> Result<()> {
            self.note(format!("start {}", if plan.is_gpu() { "gpu" } else { "plain" }));
            self.plans.lock().unwrap().push(plan.clone());
            let virtio_failure =
                self.virtio_disk_failure.lock().unwrap().clone().filter(|_| plan.virtio_disk);
            let on_nvme = plan.nvme && !plan.virtio_disk;
            let nvme_failure = self.nvme_failure.lock().unwrap().clone().filter(|_| on_nvme);
            let start_failure = || self.start_failure.lock().unwrap().clone();
            virtio_failure.or(nvme_failure).or_else(start_failure).map_or(Ok(()), Err)
        }

        fn stop(&self, _machine: &Machine, seconds: u64) -> Result<Stopped> {
            self.note(format!("stop {seconds}"));
            self.stop_answer.lock().unwrap().clone().unwrap_or(Ok(Stopped::Cleanly))
        }

        fn release(&self) -> Result<()> {
            self.note("release".to_owned());
            Ok(())
        }
    }
}

#[cfg(test)]
mod drive_tests;
#[cfg(test)]
mod native_throwaway_tests;
#[cfg(test)]
mod stale_tests;
#[cfg(test)]
mod system_drive_tests;
#[cfg(test)]
mod tests;
