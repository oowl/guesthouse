// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! New Machine modal view model (Install Windows, Install Linux, Custom Linux ISO, Use Existing Disk, Import).

use guesthouse_core::driver_update::package_of;
use guesthouse_core::install::plan::{Guest, space_needed_gb};
use guesthouse_core::install::ubuntu::Desktop;
use guesthouse_core::install::{debian, fedora, ubuntu};
use guesthouse_ui::areas::new_machine::{
    AccessVm, AccountVm, ChoiceVm, DetailsVm, KindVm, NewMachineArea, NewMachineDialogVm, NumberVm, Secret,
    SourceRowVm,
};

use crate::actions::new_machine::{LinuxChoice, MacNewKind, NewMachineState, WindowsDisc};
use crate::app::App;
use crate::view_model::devices::host_limits;

pub fn fill(app: &App, area: &mut NewMachineArea) {
    let st: &NewMachineState = &app.areas.new_machine;
    if !st.open {
        area.dialog = None;
        return;
    }
    let kinds = MacNewKind::ALL
        .iter()
        .map(|k| KindVm { title: k.title().into(), note: k.note().into(), preview: false })
        .collect();

    let (host_cores, host_mem_mb) = host_limits(app);
    let max_ram = ((host_mem_mb / 1024).saturating_sub(2) as u32).max(2);

    let details = st.kind.map(|kind| {
        let windows = kind == MacNewKind::Windows;
        let linux = (kind == MacNewKind::Linux).then_some(st.linux);
        let needs_disc =
            matches!(kind, MacNewKind::Windows | MacNewKind::Linux | MacNewKind::LinuxIso | MacNewKind::Disk);
        let (subtitle, windows_iso) = if windows {
            let (line, vm) = st.windows_source();
            (line, Some(vm))
        } else if st.source_path.is_empty() {
            (match kind {
                MacNewKind::Windows => unreachable!(),
                MacNewKind::Linux => download_line(st.linux.guest),
                MacNewKind::LinuxIso => "Choose a bootable ARM64 UEFI Linux ISO".into(),
                MacNewKind::Disk => "Choose an existing raw/qcow2 disk image".into(),
                MacNewKind::Import => "Choose a .guesthouse machine bundle".into(),
            }, None)
        } else {
            (st.source_path.clone(), None)
        };
        DetailsVm {
            windows_iso,
            verdict_title: kind.title().into(),
            verdict_text: if windows {
                "Express prepares the new disk and installs Windows 11, Kosmodrom, Guesthouse Tools and the clipboard helper. Choose the edition if your ISO has more than one, accept the license and set up a local account in Windows. Sign in again after the restart.".into()
            } else if kind == MacNewKind::LinuxIso {
                "After installation, shut down and eject the ISO in Storage. Start again to boot from disk."
                    .into()
            } else {
                kind.note().into()
            },
            system: linux.map(system_choice),
            desktop: linux.map(desktop_choice),
            disc: needs_disc.then_some(SourceRowVm {
                subtitle,
                can_download: matches!(kind, MacNewKind::Windows | MacNewKind::Linux),
                can_choose: !st.creating && !st.windows_disc.busy(),
            }),
            image: None,
            play: None,
            play_note: String::new(),
            play_open: false,
            ready: !st.name.trim().is_empty(),
            name: st.name.clone(),
            cores: NumberVm {
                value: st.cores,
                can_less: st.cores > if windows { 2 } else { 1 },
                can_more: st.cores < host_cores.max(2),
                subtitle: format!("Up to {host_cores} cores"),
            },
            ram: NumberVm {
                value: st.ram_gb,
                can_less: st.ram_gb > if windows { 4 } else { 2 },
                can_more: st.ram_gb < max_ram,
                subtitle: format!("Up to {max_ram} GB"),
            },
            disk: NumberVm {
                value: st.disk_gb,
                can_less: st.disk_gb > if windows { 64 } else { 16 },
                can_more: st.disk_gb < 1024,
                subtitle: match linux {
                    Some(linux) => format!(
                        "Sparse APFS / raw image; the install needs about {} GB free on this Mac",
                        space_needed_gb(linux.guest, u64::from(st.disk_gb))
                    ),
                    None if windows => format!(
                        "Grows as needed. Allow {} GB free for Windows after downloading the ISO.",
                        guesthouse_core::install::plan::space_needed_after_installer_gb(
                            Guest::Windows,
                            u64::from(st.disk_gb)
                        )
                    ),
                    None => "Sparse APFS / raw image".into(),
                },
            },
            place: if st.place.is_empty() {
                "Default (~Library/Application Support/Guesthouse)".into()
            } else {
                st.place.clone()
            },
            can_keep_place: !st.place.is_empty(),
            show_all_settings: false,
            cards: None,
            driver: None,
            backend: None,
            account: linux.map(|_| {
                let (user_problem, password_problem) = st.linux_account_problems();
                AccountVm {
                    note: "The password is saved in macOS Keychain.".into(),
                    user: st.user.clone(),
                    password: Secret(st.password.clone()),
                    revealed: st.show_password,
                    user_problem,
                    password_problem,
                }
            }),
            access: matches!(kind, MacNewKind::Windows).then(|| AccessVm {
                note: "Enabling a service also requests an inbound Windows Firewall rule.".into(),
                remote_desktop: st.remote_desktop,
                remote_desktop_note: "Enable RDP on port 3389".into(),
                ssh: st.ssh,
                ssh_note: "Enable OpenSSH Server on port 22".into(),
                can_ssh: true,
            }),
            lean: matches!(kind, MacNewKind::Windows)
                .then(|| (st.lean, "Leave out preinstalled Windows bloatware apps.".into())),
            skip_scanning: None,
            recipes: None,
        }
    });

    let size_problem = st.linux_size_problem((host_cores, host_mem_mb));
    let can_create = st.kind.is_some_and(|k| {
        (k != MacNewKind::Windows || st.windows_ready((host_cores, host_mem_mb)))
            && size_problem.is_none()
            && !st.name.trim().is_empty()
            && details
                .as_ref()
                .and_then(|d| d.account.as_ref())
                .is_none_or(|a| a.user_problem.is_none() && a.password_problem.is_none())
            && !st.creating
            && (!matches!(k, MacNewKind::Disk | MacNewKind::LinuxIso) || !st.source_path.is_empty())
    });

    area.dialog = Some(NewMachineDialogVm {
        kinds: st.kind.is_none().then_some(kinds),
        details,
        note: if st.kind == Some(MacNewKind::Windows) {
            Some(match &st.windows_disc {
                WindowsDisc::Invalid(why) => why.clone(),
                _ if max_ram < 4 => "Windows needs 4 GiB RAM plus 2 GiB for macOS.".into(),
                _ => "Guesthouse checks the ISO’s SHA-256. Kosmodrom uses test signing. \
                      Without TPM and Secure Boot, Microsoft support and updates are not guaranteed."
                    .into(),
            })
        } else {
            size_problem
        },
        can_create,
        creating: st.creating,
    });
}

/// Install Linux's System row: the core's Linux guests with their releases, and the driver that comes
/// with the chosen one.
fn system_choice(linux: LinuxChoice) -> ChoiceVm {
    let guest = linux.guest;
    ChoiceVm {
        labels: Guest::LINUX.iter().map(|g| g.release().to_string()).collect(),
        chosen: Guest::LINUX.iter().position(|&g| g == guest).unwrap_or(0),
        subtitle: format!(
            "With the Guesthouse graphics driver for {}, from {}",
            guest.title(),
            host_of(package_of(guest).base)
        ),
    }
}

/// Install Linux's Desktop row: the desktops the core takes for the chosen guest.
fn desktop_choice(linux: LinuxChoice) -> ChoiceVm {
    let desktops = linux.guest.desktops();
    ChoiceVm {
        labels: desktops.iter().map(|&d| desktop_title(d).to_string()).collect(),
        chosen: desktops.iter().position(|&d| d == linux.desktop).unwrap_or(0),
        subtitle: desktop_line(linux.desktop, linux.guest),
    }
}

pub(crate) fn desktop_title(desktop: Desktop) -> &'static str {
    match desktop {
        Desktop::Gnome => "GNOME",
        Desktop::Plasma => "KDE Plasma",
        Desktop::Weston => "Minimal",
    }
}

fn desktop_line(desktop: Desktop, guest: Guest) -> String {
    match desktop {
        Desktop::Gnome => format!("{}'s own desktop.", guest.title()),
        Desktop::Plasma => "KDE's desktop, in the style of Windows.".into(),
        Desktop::Weston => "A plain desktop with a terminal. Quickest to install, least memory.".into(),
    }
}

/// The Disc row with no file chosen: where the core downloads the system from, and the file it takes
/// instead (an installer for Ubuntu, the cloud image that becomes the disk for Debian and Fedora).
fn download_line(guest: Guest) -> String {
    let (url, file) = match guest {
        Guest::Debian => (debian::RELEASE_URL, "Debian's generic arm64 cloud image (.tar.xz)"),
        Guest::Fedora => (fedora::RELEASE_URL, "Fedora's generic aarch64 cloud image (.qcow2)"),
        _ => (ubuntu::RELEASE_URL, "an Ubuntu arm64 live server ISO"),
    };
    format!("{} is downloaded from {}, or choose {file}", guest.release(), host_of(url))
}

/// `cdimage.ubuntu.com` of `https://cdimage.ubuntu.com/ubuntu/...`.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split('/').next().unwrap_or(rest)
}
