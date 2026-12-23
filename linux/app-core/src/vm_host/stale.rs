//! What an earlier run leaves in the run folder and the notes folder that a start clears first.

use crate::input::INPUT_SOCKET;
use crate::monitor::{MAIN_SOCKET, WATCH_SOCKET};
use crate::native_vmm::serial_ports;
use crate::native_vmm::{
    AUDIO_HELPER_SOCKET, BOOT_FRAME_SOCKET, BRIDGE_HELPER_SOCKET, FRAME_SOCKET, FS_HELPER_SOCKET,
    KOSM_AUDIO_PID_FILE, KOSM_BRIDGE_LOG, KOSM_BRIDGE_PID_FILE, KOSM_FS_PID_FILE, KOSM_NET_PID_FILE,
    KOSM_SWTPM_LOG, KOSM_SWTPM_PID_FILE, KOSM_USB_PID_FILE, NATIVE_FORWARDS_FILE, NET_HELPER_SOCKET,
    NVFWD_CALLS_LOG, NVFWD_PID_FILE, NVFWD_SHOW_DISPLAY, NVFWD_SHOW_SOCKET, NVFWD_WORKER_LOG,
    NVFWD_WORKER_SOCKET, SERIAL_SOCKET, SWTPM_LOG, USB_HELPER_SOCKET, VIRGL_PID_FILE, VIRGL_WORKER_LOG,
    VIRGL_WORKER_SOCKET, VMM_NOTE_FILE, VMM_PID_FILE,
};
use crate::vm_args::{PASST_PID_FILE, REMOTE_VIEW_PORT_FILE, VmPlan};
use crate::vmm_control::VMM_CONTROL_SOCKET;

pub(super) const TPM_SOCKET: &str = "tpm.sock";
/// These can only be left by an earlier run, and a stale socket would pass for a ready daemon.
/// The daemon writes the desktop note again at each start, but the app reads it before then.
pub(super) const STALE_FILES: [&str; 6] = [
    "vgpu.sock",
    "global.sock",
    "screen.sock",
    PASST_PID_FILE,
    guesthouse_daemon::desktop_note::NOTE_FILE,
    VMM_CONTROL_SOCKET,
];
/// Sockets, logs, forward table, and pidfiles belonging to a native `guesthouse-vmm` run that must
/// be cleared before launch.
const STALE_NATIVE_FILES: [&str; 38] = [
    INPUT_SOCKET,
    MAIN_SOCKET,
    WATCH_SOCKET,
    VMM_CONTROL_SOCKET,
    VMM_PID_FILE,
    FRAME_SOCKET,
    BOOT_FRAME_SOCKET,
    SERIAL_SOCKET,
    TPM_SOCKET,
    NET_HELPER_SOCKET,
    BRIDGE_HELPER_SOCKET,
    AUDIO_HELPER_SOCKET,
    FS_HELPER_SOCKET,
    USB_HELPER_SOCKET,
    NVFWD_WORKER_SOCKET,
    VIRGL_WORKER_SOCKET,
    NATIVE_FORWARDS_FILE,
    "kosm-net.log",
    KOSM_BRIDGE_LOG,
    "kosm-audio.log",
    "kosm-fs.log",
    "kosm-usb.log",
    NVFWD_WORKER_LOG,
    VIRGL_WORKER_LOG,
    NVFWD_CALLS_LOG,
    NVFWD_SHOW_SOCKET,
    NVFWD_SHOW_DISPLAY,
    KOSM_SWTPM_LOG,
    SWTPM_LOG,
    KOSM_NET_PID_FILE,
    KOSM_BRIDGE_PID_FILE,
    KOSM_AUDIO_PID_FILE,
    KOSM_FS_PID_FILE,
    KOSM_USB_PID_FILE,
    KOSM_SWTPM_PID_FILE,
    NVFWD_PID_FILE,
    VIRGL_PID_FILE,
    // Where passt had the remote view of a QEMU in this slot, which would be asked before our own.
    REMOTE_VIEW_PORT_FILE,
];
/// App-owned `(pid, start_time)` notes inside `<notes>` belonging to a native `guesthouse-vmm` run.
pub(super) const STALE_NATIVE_NOTES: [&str; 9] = [
    KOSM_NET_PID_FILE,
    KOSM_BRIDGE_PID_FILE,
    KOSM_AUDIO_PID_FILE,
    KOSM_FS_PID_FILE,
    KOSM_USB_PID_FILE,
    KOSM_SWTPM_PID_FILE,
    NVFWD_PID_FILE,
    VIRGL_PID_FILE,
    VMM_NOTE_FILE,
];

/// Clears the run folder of the plan's machine of [`STALE_NATIVE_FILES`] and of what is in the place of
/// its serial ports' sockets, before `guesthouse-vmm` starts there.
pub(super) fn remove_native_files(plan: &VmPlan) {
    let ports = serial_ports::sockets(plan);
    for name in STALE_NATIVE_FILES.into_iter().map(str::to_owned).chain(ports) {
        let _ = std::fs::remove_file(plan.run_folder.join(name));
    }
}
