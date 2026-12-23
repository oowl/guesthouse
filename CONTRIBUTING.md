# Contributing

## Getting going

The workspace builds on Linux and on Windows, and the Mac host builds on a Mac. Each builds the host for the system it's on, and the other systems' crates build empty, so `cargo test` works on all three. The Linux app and screen are the exception, and only build on Linux. No GPU and no VM are needed for any of this.

### On Linux

You need Rust 1.100 or newer (GPUI 0.3.0 does), and for `cargo clippy` the app's development files below.

```sh
cargo test
cargo clippy --workspace --all-targets --all-features
cargo fmt --check
cargo bench -p guesthouse-core
```

`guest/linux/README.md` says how to test what goes into a Linux guest, and the device in the QEMU patch.

The desktop app in `linux/app` needs GPUI's development files (xkbcommon, xcb, freetype), and the screen in `linux/screen` is pure Rust on Wayland, X11 and Vulkan, with no GTK in it. `cargo test` leaves both out. Build them with `cargo build -p guesthouse-app -p guesthouse-screen`: the app starts `guesthouse-screen` from its own folder for each machine's screen, and shows the AppImage's install window itself. `cargo run -p guesthouse-app --features preview` with `GUESTHOUSE_APP_PREVIEW` shows the app's window with made-up machines (`linux/app/src/preview/mod.rs`); `linux/app/README.md` says how to add a page.

To try the sockets by hand, `cargo run -p guesthouse-daemon --features stand-in` answers messages with a pretend GPU behind them. It's for poking at, and it won't run a guest.

A real VM also needs QEMU with the patch in `qemu/`, which `qemu/README.md` says how to build.

### On Windows

You need Windows 11, Rust 1.100 or newer, and Visual Studio's C++ build tools.

```powershell
cargo test
cargo build --release -p guesthouse-service -p guesthouse-host-windows
cargo build --release -p guesthouse-app-windows
```

`cargo test` leaves the app out here too. The app does nothing to a machine itself and only asks the service, so to make or start one, turn on Virtual Machine Platform and run `.\target\release\guesthouse-service.exe run` in an elevated prompt. A build with `--features preview` shows the window with made-up machines and no service. `scripts\windows-setup.ps1` packs it all into the installer. [docs/windows-host.md](docs/windows-host.md) has the details.

The checks on pull requests run on Linux only, so build a Windows change on Windows before you send it.

### On a Mac

You need macOS 27 on Apple silicon, Xcode 27, XcodeGen and Rust with the `aarch64-apple-darwin` target. The Mac host's core, `mac/host`, builds on a Mac only: on Linux and Windows it is an empty crate, so `cargo test --workspace` works there, and it isn't one of the default members.

```sh
cargo test -p guesthouse-host-mac
cargo clippy -p guesthouse-host-mac --all-targets -- -D warnings
mac/build.sh
```

The graphics process, `mac/pvg-host`, isn't a default member either. It serves Kosmodrom's device and builds on a Mac only. A pull request that changes any of this is also built on a GitHub-hosted Mac (`.github/workflows/mac-graphics.yml`).

```sh
cargo test -p guesthouse-pvg-host
cargo clippy -p guesthouse-pvg-host --all-targets -- -D warnings
sh mac/build-pvg-host.sh
```

`mac/README.md` says what the app needs beyond that and what doesn't work yet, and [docs/mac-host.md](docs/mac-host.md) says what the Mac host is and how its pieces fit. The other checks on pull requests run on Linux only, so build a Mac change on a Mac before you send it.

## Legal rules

These matter more than anything else here, because text inside code is something `.gitignore` can't catch.

- Notes, findings and research stay out of this repo, and so does anything quoted from them.
- Nothing copied from a GPU vendor's or Microsoft's drivers, binaries or private files: no data, tables or text. What comes from code they've published as open source is listed in `THIRD-PARTY.md` with its licence, and nothing goes in without that line.
- A protocol field the code needs goes in as a named constant or type, described in plain words, saying what it does.
- Microsoft's public Linux driver for this protocol is GPL-2. You may read it to understand the protocol. Don't copy its code, comments or structure text, and name things in your own words.
- The QEMU patch in `qemu/` keeps QEMU's licence, GPL-2.0-or-later.
- No secrets, and no paths from your own machine.
- Everything here is under the RUXN Personal Use License 1.1, and that includes what you add. `THIRD-PARTY.md` lists the exceptions.
- Send only what you wrote yourself, or open source code under a licence that fits the RUXN Personal Use License 1.1, with its line in `THIRD-PARTY.md`.
- Nothing leaked or confidential, and nothing an NDA or an agreement with your employer covers.
- If you aren't sure about something, open an issue and ask before you write it.

## Trust boundaries

House rules for code that touches a guest, a socket, a secret or a release.

- Anything that comes from a guest is untrusted: its messages, its files, its serial port, its disk, its names and its numbers. Check it before it is used, and show it as plain text.
- A guest's disk on a Windows host is reached only through `guest_volume` in `windows/hcs`, which opens each part of a path relative to the one before, and refuses a link or mount point on the way. Clippy's `disallowed-methods` in the Windows crates' `clippy.toml` fails a build that uses `std::fs` or a path method there, and the `clippy (Windows host)` check runs it.
- Every read from a guest or a socket is capped. A line is read with `read_capped_line`, and bytes with `read_capped_bytes`, from `guesthouse-basics`. The root `clippy.toml` fails a build that uses `read_line`, `lines`, `read_until` or `split`, and the `clippy` check runs it.
- No secret goes to a peer before the peer is checked. A token goes only to a peer the code has checked, such as a connection the machine's own QEMU has taken, or a pipe served by the machine's own worker.
- A folder that SYSTEM or root runs from, or writes into on a user's behalf, is made as that account's own and kept so that nobody else can change it or what is in it. A link in it is not followed.
- A build holds no secrets. Signing is a separate step, and only that step is given the key. `.github/workflows/mac-nightly.yml`, `release-windows.yml`, `linux-package.yml` and `windows-pvg.yml` are laid out that way, and the release steps check a file's signature against `RELEASE_KEYS` before it is published. [RELEASING.md](RELEASING.md) has the key's rules.
- Updates are signed. An app takes a release file, or a driver manifest, only when a key in `RELEASE_KEYS` in `shared/update-check` signed it, and checks the download against the SHA-256 in that file. The tests in `shared/update-check` hold this.
- QEMU drive lines name their format and backing. A `-drive` with a file has `format=`, a disk that is written is a `-blockdev` node, and a node in a format with backing files lists them. `vm_args/drive_rules.rs` holds the rules, and a test per kind of boot runs every line the app builds through them, in the `tests` check.

## The contributor licence agreement

Your first pull request goes in once you've signed the [contributor licence agreement](CLA.md), by adding a file with your line to [CLA/signers](CLA/signers) in that pull request, as [CLA/README.md](CLA/README.md) says. You keep your copyright. The agreement gives RUXN LLC a licence to your work under the project's current licence and any future licence it chooses, including non-open-source or source-available terms, while releases already published under an earlier licence remain under that earlier licence. A check on the pull request looks for your file.

## Recordings

Recordings hold guest data. They never go in git. Keep them in `/captures/`, which is ignored.

## Code

- Small modules with one job. A crate's top comment should say what that job is.
- Keep a source file under 1000 lines, and around 500 where you can. A check fails a pull request that takes a file past 1000, or makes one that is already past it longer. If you change a file that is over, split it by job in a commit that only moves code.
- Name your numbers. A bare offset or size should be a constant, unless the test or the line beside it makes it obvious.
- Comments say why. If a comment says what the next line does, delete it.
- The message path shouldn't allocate or lock. Measure first, though: `core/tests/no_allocation.rs` and the benchmark will tell you, and a clever change needs a number behind it.
- Dependencies are few, and each one has a comment saying why it's there.
- `unsafe` lives in `daemon`, in the parts of the backends that talk to the kernel or to memory the GPU reads, in `hcs`, whose every job is a call into Windows (`src/dns_sd.rs` too, which announces a machine's remote view through Windows' own mDNS responder), in `pvg-sys` (`src/framework.rs` and `src/memory.rs`), which calls macOS's paravirtualized graphics framework and maps the guest memory it reads, in `pvg-host`, which maps the files QEMU hands it (`src/guest_ram.rs`), polls its sockets (`src/host.rs`) and calls its own Objective-C files for the window, the input and the frame export (`src/window.rs`, `src/input.rs`, `src/export.rs`), in the Mac host's `vmm`, which maps the guest's memory (`src/mem.rs`) and asks the kernel how much of it is resident (`src/mem/resident.rs`), and in the Windows parts of `jail` and of `service-windows` (`src/windows/`), which talk to the kernel's security and to the service manager, and in `relay` (`src/signal.rs`, a signal handler that only sets a flag), and in `installer-windows` (`src/system.rs` and the pages' window procedure), which talks to the shell, the registry and the service manager, and in `ui` (`src/activation.rs`), which asks the compositor for a token a screen's window comes forward with, on GPUI's own Wayland connection, by the display's and the surface's pointers, with a `SAFETY` comment on each block. There are exceptions in `screen`, `viewer/import.rs`, as GTK's call for a texture on a dmabuf is `unsafe`, and `main.rs` there and in `app`, which set or take out an environment variable before GTK or GPUI starts, while no other thread runs. The Windows app keeps its own in `app-windows/src/system.rs`, for the few calls WinUI doesn't make: the file dialog, the clipboard, and cancelling a read on the pipe, and in `app-windows/src/console.rs`, which hosts Windows' Remote Desktop control and RdpBase's pipe connector, through COM interfaces declared by hand, and in its example, which takes that file as it is and asks which process serves a pipe. Two tests have it too: `core/tests/no_allocation.rs` and `backend-intel/tests/quiet_path.rs` count allocations, and a global allocator has to be `unsafe`.

## Keeping the layers apart

`core` must never know about a vendor, and a backend must never reach into `core`. If a backend needs something, add a method to `HostServices`, and if the core needs a vendor's answer, add one to `Backend`. See [ARCHITECTURE.md](ARCHITECTURE.md).

The hosts follow the same rule, whether it's Linux, Windows or the Mac host. Before you build a feature for one host, read how the other two do the same job, even if one's code lives outside this repository, and reuse their names and shapes. Logic with no OS or hypervisor calls belongs in a crate every host builds on, not in a host's own crate. Don't rewrite a working host to fit: move one piece at a time, in a commit that changes no behaviour. See "What the hosts share" in [ARCHITECTURE.md](ARCHITECTURE.md).

## Behaviour

The prototype is the reference, bugs included, until the replay tool has proved the port. If you find a bug in its behaviour, keep the behaviour and write it down. Fixing it comes later, as a change of its own, once a recording can show what the fix changes.

## Tests

Each handler has tests in `core/src/session/tests.rs`, which send whole messages through a `Session` with the stand-in backend. Name a test after what must be true, like `fences_only_go_up`.

`core/tests/handler_fuzz.rs`, and the same in `backend-nvidia/tests/boot.rs` on the fake RM, send random messages and fail on any panic. `FUZZ_ROUNDS=20000000 FUZZ_SEED=7 cargo test --release -p guesthouse-core --test handler_fuzz` runs one for longer.

`tests/install/run.sh` tests `install.sh` and `uninstall.sh` with stand-ins for sudo, curl and the package manager. It needs bubblewrap, as each test runs with everything but its own folder read-only. `tests/install/real-run.sh` does a whole install and uninstall with a real release's files, in a fake HOME, and `tests/install/in-containers.sh` runs one on each distro image you already have. `tests/install/real-in-containers.sh` installs a real release on Ubuntu 24.04 and Debian 13, the oldest systems it runs on.

`packaging/packages/build-packages.sh PAYLOAD` builds the deb, rpm and pacman packages from a payload, each in a container of its system, and `publish-repo.sh` puts them in a local copy of a signed repository, which is how to try a change to either with a key of your own.

## Test builds

A maintainer can have CI build a pull request for a tester to try. Add the label `test-build` to it, or run the Test build workflow with its number (`gh workflow run test-build.yml -f pr=NUMBER`). The Test build workflow builds the payload and the three packages from the PR, which takes a few hours, puts them under `https://pkg.ruxn.com/test/PR/`, comments the links and `https://pkg.ruxn.com/test/PR/SHA256SUMS` on the PR and takes the label off. Add the label again to build again, which replaces what's there. Builds are removed 14 days after the last one, or once the PR is closed. A test build isn't signed and has no Windows display driver.

Only a label from someone who can push to the repo starts it, and only for a PR from a branch of this repo. A PR from a fork isn't built, as its code would run in the repo's own context: push its branch here to build it. The PR's code runs with no secrets, and the upload never runs any of it.

## Commits

Small steps, each of which builds and passes its tests. Say what changed and why, in a line a stranger can follow.

A change reaches `main` through a pull request. It runs `cargo fmt --check`, clippy with warnings as errors, the tests, shellcheck on the shell scripts and PSScriptAnalyzer on the PowerShell ones, and all of them have to pass.
