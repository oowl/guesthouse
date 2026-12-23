// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process jailed VirtIO-GPU (DRM native context, Venus and software 2D) worker.
#![cfg(target_os = "linux")]

mod backend;
mod edid;
mod engine;
mod jail;
pub mod proto;
mod scanout;
mod server;
mod virgl_ffi;

#[cfg(test)]
mod tests;

use backend::{SoftwareVirglBackend, VirglBackend};
use guesthouse_frame_socket::FrameListener;
use proto::VIRTIO_GPU_DEFAULT_HOSTMEM_SIZE;
use scanout::Publisher;
use std::ffi::OsString;
use std::io;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use virgl_ffi::{Api, DynamicVirglBackend};

pub const WORKER_NAME: &str = "guesthouse-virgl-worker";
const HELP: &str = "\
Usage: guesthouse-virgl-worker --sock PATH [OPTIONS]
  --sock, --socket PATH          VMM control socket (required)
  --mode auto|native|venus|software   Auto uses native with a render node, otherwise 2D
  --render-node PATH             /dev/dri/renderD* (required for native or venus)
  --frame-sock PATH              Publish scanout to guesthouse-screen
  --cache-dir PATH               Mesa shader cache directory
  --width N --height N           Override VMM display size (default 1920 x 1080)
  --hostmem-mb N                 VMM host-visible aperture size in MiB (default 8192)
  --detached, --no-pdeathsig     Survive launcher exit
  --require-sandbox 0|1          Require Landlock even in software mode (default 1)
  --help                         Print this help
  --version                      Print version";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Auto,
    Native,
    Venus,
    Software,
}

#[derive(Debug)]
struct Config {
    sock: PathBuf,
    frame_sock: Option<PathBuf>,
    node: Option<PathBuf>,
    cache: Option<PathBuf>,
    mode: Mode,
    width: Option<u32>,
    height: Option<u32>,
    hostmem: u64,
    detached: bool,
    require_sandbox: bool,
}

fn usage(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

impl Config {
    fn parse(args: impl IntoIterator<Item = OsString>) -> io::Result<Option<Self>> {
        let mut cfg = Self {
            sock: PathBuf::new(),
            frame_sock: None,
            node: None,
            cache: None,
            mode: Mode::Auto,
            width: None,
            height: None,
            hostmem: VIRTIO_GPU_DEFAULT_HOSTMEM_SIZE,
            detached: false,
            require_sandbox: true,
        };
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let flag = flag.to_str().ok_or_else(|| usage("invalid argument"))?;
            let invalid = || usage(format!("invalid or missing value for {flag}"));
            let mut value = || {
                args.next()
                    .filter(|v| !v.is_empty() && !v.as_encoded_bytes().starts_with(b"--"))
                    .ok_or_else(invalid)
            };
            match flag {
                "--help" => {
                    println!("{HELP}");
                    return Ok(None);
                }
                "--version" => {
                    println!("{WORKER_NAME} {}", env!("CARGO_PKG_VERSION"));
                    return Ok(None);
                }
                "--sock" | "--socket" => cfg.sock = value()?.into(),
                "--frame-sock" => cfg.frame_sock = Some(value()?.into()),
                "--render-node" => cfg.node = Some(value()?.into()),
                "--cache-dir" => cfg.cache = Some(value()?.into()),
                "--mode" => {
                    cfg.mode = match value()?.to_str() {
                        Some("auto") => Mode::Auto,
                        Some("software") => Mode::Software,
                        Some("native") => Mode::Native,
                        Some("venus") => Mode::Venus,
                        _ => return Err(invalid()),
                    }
                }
                "--width" | "--height" => {
                    let n = value()?
                        .to_str()
                        .and_then(|v| v.parse().ok())
                        .filter(|n| edid::valid_dimension(*n))
                        .ok_or_else(invalid)?;
                    if flag == "--width" {
                        cfg.width = Some(n);
                    } else {
                        cfg.height = Some(n);
                    }
                }
                "--hostmem-mb" => {
                    cfg.hostmem = value()?
                        .to_str()
                        .and_then(|v| v.parse::<u64>().ok())
                        .and_then(|mb| mb.checked_mul(1 << 20))
                        .filter(|n| *n > 0 && *n <= i64::MAX as u64)
                        .ok_or_else(invalid)?;
                }
                "--detached" | "--no-pdeathsig" => cfg.detached = true,
                "--require-sandbox" => {
                    cfg.require_sandbox = match value()?.to_str() {
                        Some("0") => false,
                        Some("1") => true,
                        _ => return Err(invalid()),
                    }
                }
                _ => return Err(usage(format!("unknown option {flag}"))),
            }
        }
        if cfg.sock.as_os_str().is_empty() {
            return Err(usage("--sock is required"));
        }
        if cfg.frame_sock.as_ref() == Some(&cfg.sock) {
            return Err(usage("socket paths must differ"));
        }
        if matches!(cfg.mode, Mode::Native | Mode::Venus) && cfg.node.is_none() {
            return Err(usage("--render-node is required in native and venus modes"));
        }
        Ok(Some(cfg))
    }
}

/// Entry point for the standalone worker. Confinement is irreversible and must
/// precede both renderer initialization (which can spawn threads) and accept.
pub fn run() -> io::Result<()> {
    let Some(cfg) = Config::parse(std::env::args_os().skip(1))? else { return Ok(()) };
    jail::prepare(cfg.detached)?;
    // SAFETY: startup is single-threaded; enforce owner-only creation modes
    // before any socket or cache directory is created.
    unsafe {
        libc::umask(0o077);
    }
    let renderer = match (cfg.mode, cfg.node.as_deref()) {
        (Mode::Software, _) | (_, None) => None,
        (mode, Some(node)) => match Api::load() {
            Ok(api) => Some((api, node)),
            Err(e) if mode == Mode::Auto => {
                eprintln!("{WORKER_NAME}: {e}, using software rendering");
                None
            }
            Err(e) => return Err(io::Error::other(format!("{mode:?} requires libvirglrenderer.so.1: {e}"))),
        },
    };
    let publisher = cfg
        .frame_sock
        .as_deref()
        .map(|path| Publisher::new(jail::bind(path, FrameListener::bind)?))
        .transpose()?;
    let listener = jail::bind(&cfg.sock, |path| UnixListener::bind(path))?;
    jail::enter(&cfg, renderer.as_ref().map(|(_, node)| *node))?;
    let backend: Box<dyn VirglBackend> = match renderer {
        Some((api, node)) => match DynamicVirglBackend::init(api, cfg.mode, node) {
            Ok(backend) => Box::new(backend),
            Err(e) if cfg.mode == Mode::Auto => {
                eprintln!("{WORKER_NAME}: {e}, using software rendering");
                Box::<SoftwareVirglBackend>::default()
            }
            Err(e) => return Err(e),
        },
        None => Box::<SoftwareVirglBackend>::default(),
    };
    let (stream, _) = listener.accept()?;
    drop(listener);
    server::serve(stream, &cfg, backend, publisher)
}
