// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The helpers and graphics workers beside the VMM.

use super::*;

pub(super) fn build_audio_helper(
    helper_bin: &Path,
    run_dir: &Path,
    plan: &VmPlan,
    machine: &Machine,
) -> NativeHelperSpec {
    let socket = run_dir.join(AUDIO_HELPER_SOCKET);
    let mut args = vec![
        NativeHelperKind::Audio.subcommand().to_owned(),
        "--detached".to_owned(),
        "--socket".to_owned(),
        socket.display().to_string(),
        "--name".to_owned(),
        machine.name.clone(),
        "--capture".to_owned(),
        bool01(machine.microphone && machine.sound),
    ];
    if let Some(sink) = plan.sound.as_ref().and_then(|sound| sound.sink.clone()) {
        args.extend(["--sink".to_owned(), sink]);
    }
    NativeHelperSpec {
        kind: NativeHelperKind::Audio,
        program: helper_bin.to_path_buf(),
        args,
        env: Vec::new(),
        socket,
        log_file: run_dir.join(NativeHelperKind::Audio.log_name()),
        cache_dir: None,
    }
}

pub(super) fn build_fs_helper(
    helper_bin: &Path,
    run_dir: &Path,
    share_path: &str,
    read_only: bool,
) -> NativeHelperSpec {
    let socket = run_dir.join(FS_HELPER_SOCKET);
    let args = vec![
        NativeHelperKind::Fs.subcommand().to_owned(),
        "--detached".to_owned(),
        "--socket".to_owned(),
        socket.display().to_string(),
        "--share-path".to_owned(),
        share_path.to_owned(),
        "--tag".to_owned(),
        KOSM_FS_TAG.to_owned(),
        "--writable".to_owned(),
        bool01(!read_only),
        "--project".to_owned(),
        "0".to_owned(),
        "--noflush".to_owned(),
        "0".to_owned(),
        "--quarantine".to_owned(),
        "0".to_owned(),
        "--cache-ms".to_owned(),
        KOSM_FS_CACHE_MS.to_string(),
    ];
    NativeHelperSpec {
        kind: NativeHelperKind::Fs,
        program: helper_bin.to_path_buf(),
        args,
        env: Vec::new(),
        socket,
        log_file: run_dir.join(NativeHelperKind::Fs.log_name()),
        cache_dir: None,
    }
}

pub(super) fn build_usb_helper(helper_bin: &Path, run_dir: &Path) -> NativeHelperSpec {
    let socket = run_dir.join(USB_HELPER_SOCKET);
    let args = vec![
        NativeHelperKind::Usb.subcommand().to_owned(),
        "--detached".to_owned(),
        "--socket".to_owned(),
        socket.display().to_string(),
    ];
    NativeHelperSpec {
        kind: NativeHelperKind::Usb,
        program: helper_bin.to_path_buf(),
        args,
        env: Vec::new(),
        socket,
        log_file: run_dir.join(NativeHelperKind::Usb.log_name()),
        cache_dir: None,
    }
}

fn parse_vram_bytes(spec: &str) -> Option<u64> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (digits, unit_bytes) = if let Some(v) = trimmed
        .strip_suffix("GiB")
        .or_else(|| trimmed.strip_suffix('G'))
        .or_else(|| trimmed.strip_suffix('g'))
    {
        (v, 1u64 << 30)
    } else if let Some(v) = trimmed
        .strip_suffix("MiB")
        .or_else(|| trimmed.strip_suffix('M'))
        .or_else(|| trimmed.strip_suffix('m'))
    {
        (v, 1u64 << 20)
    } else if let Some(v) = trimmed
        .strip_suffix("KiB")
        .or_else(|| trimmed.strip_suffix('K'))
        .or_else(|| trimmed.strip_suffix('k'))
    {
        (v, 1u64 << 10)
    } else {
        (trimmed, 1u64)
    };
    let amount = digits.trim().parse::<u64>().ok()?;
    let bytes = amount.checked_mul(unit_bytes)?;
    (bytes > 0).then_some(bytes)
}

/// Computes the NVIDIA Linux guest VRAM cap in bytes from `plan.vram` or `card.memory_mib`,
/// matching `vm_args/ubuntu.rs::video_memory_cap`.
fn video_memory_cap_bytes(plan: &VmPlan, card: &ForwardedCard) -> Option<u64> {
    if let Some(bytes) = plan.vram.as_deref().and_then(parse_vram_bytes) {
        return Some(bytes);
    }
    let budget_gib = card.memory_mib.map(crate::settings::video_budget_gib_of).filter(|gib| *gib > 0)?;
    u64::from(budget_gib).checked_mul(1u64 << 30)
}

pub(super) fn build_nvfwd_worker(
    worker_bin: &Path,
    plan: &VmPlan,
    allow_list: &Path,
    sensor_daemon: &Path,
    card: &ForwardedCard,
    require_sandbox: bool,
) -> NativeHelperSpec {
    let run_dir = &plan.run_folder;
    let socket = run_dir.join(NVFWD_WORKER_SOCKET);
    let mut args = vec![
        "--sock".to_owned(),
        socket.display().to_string(),
        "--allow".to_owned(),
        allow_list.display().to_string(),
        "--log".to_owned(),
        run_dir.join(NVFWD_CALLS_LOG).display().to_string(),
        "--card".to_owned(),
        card.pci.clone(),
        "--card-minor".to_owned(),
        card.minor.to_string(),
    ];
    if let Some(node) = card.render_node.as_deref().filter(|node| !node.is_empty()) {
        args.push("--render-node".to_owned());
        args.push(Path::new("/dev/dri").join(node).display().to_string());
    }
    args.push("--show".to_owned());
    args.push(run_dir.join(FRAMES_PREFIX).display().to_string());
    if !sensor_daemon.as_os_str().is_empty() {
        args.push("--sensord".to_owned());
        args.push(sensor_daemon.display().to_string());
    }
    if let Some(max_vram_bytes) = video_memory_cap_bytes(plan, card) {
        args.push("--max-vram".to_owned());
        args.push(max_vram_bytes.to_string());
    }
    args.push("--detached".to_owned());
    args.push("--require-sandbox".to_owned());
    args.push(bool01(require_sandbox));
    NativeHelperSpec {
        kind: NativeHelperKind::Nvfwd,
        program: worker_bin.to_path_buf(),
        args,
        env: Vec::new(),
        socket,
        log_file: run_dir.join(NativeHelperKind::Nvfwd.log_name()),
        cache_dir: None,
    }
}

/// The folder of the virglrenderer that came with the app: beside the worker, or where the release
/// keeps QEMU's libraries. QEMU finds it there through its rpath, and the worker has none. A PC may well
/// have no virglrenderer of its own. `None` leaves the worker to the system's.
fn bundled_virglrenderer(plan: &VmPlan, worker_bin: &Path) -> Option<PathBuf> {
    [worker_bin, &plan.qemu]
        .map(|program| program.with_file_name(PROGRAM_LIBRARIES))
        .into_iter()
        .find(|folder| folder.is_absolute() && folder.join(VIRGLRENDERER).is_file())
}

/// Builds the strictly allow-listed environment for `guesthouse-virgl-worker`, reusing
/// `vm_args/amd.rs`'s vendor-isolated ICD/EGL/cache logic via `plan.qemu_environment()`.
fn build_virgl_worker_env(plan: &VmPlan, amd: &AmdBoot, worker_bin: &Path) -> Vec<(String, String)> {
    let qemu_env = plan.qemu_environment();
    let mut env = Vec::with_capacity(5);
    if let Some(folder) = bundled_virglrenderer(plan, worker_bin) {
        env.push(("LD_LIBRARY_PATH".to_owned(), folder.display().to_string()));
    }
    for key in ["VK_DRIVER_FILES", "__EGL_VENDOR_LIBRARY_FILENAMES", "XDG_CACHE_HOME"] {
        if let Some((_, value)) = qemu_env.iter().find(|(k, _)| k == key) {
            env.push((key.to_owned(), value.clone()));
        }
    }
    if amd.mode == AmdMode::Venus {
        let beside_worker = worker_bin.with_file_name(RENDER_SERVER);
        let render_server = if is_executable_file(&beside_worker) {
            beside_worker.display().to_string()
        } else if let Some((_, value)) = qemu_env.iter().find(|(k, _)| k == "RENDER_SERVER_EXEC_PATH") {
            value.clone()
        } else {
            plan.qemu.with_file_name(RENDER_SERVER).display().to_string()
        };
        env.push(("RENDER_SERVER_EXEC_PATH".to_owned(), render_server));
    }
    env
}

pub(super) fn build_virgl_worker(
    worker_bin: &Path,
    plan: &VmPlan,
    amd: &AmdBoot,
    frame_sock: &Path,
    require_sandbox: bool,
) -> NativeHelperSpec {
    let run_dir = &plan.run_folder;
    let socket = run_dir.join(VIRGL_WORKER_SOCKET);
    let cache_dir = run_dir.join(VIRGL_SHADER_CACHE_DIR);
    let args = vec![
        "--sock".to_owned(),
        socket.display().to_string(),
        "--render-node".to_owned(),
        amd.card.render_node.display().to_string(),
        "--mode".to_owned(),
        amd.mode.word().to_owned(),
        "--frame-sock".to_owned(),
        frame_sock.display().to_string(),
        "--cache-dir".to_owned(),
        cache_dir.display().to_string(),
        "--hostmem-mb".to_owned(),
        VIRGL_HOSTMEM_MB.to_string(),
        "--detached".to_owned(),
        "--require-sandbox".to_owned(),
        bool01(require_sandbox),
    ];
    let env = build_virgl_worker_env(plan, amd, worker_bin);
    NativeHelperSpec {
        kind: NativeHelperKind::Virgl,
        program: worker_bin.to_path_buf(),
        args,
        env,
        socket,
        log_file: run_dir.join(NativeHelperKind::Virgl.log_name()),
        cache_dir: Some(cache_dir),
    }
}
