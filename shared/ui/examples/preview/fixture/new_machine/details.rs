//! New Machine's second step, for each of the kinds that ask something of their own.

use guesthouse_ui::areas::new_machine::{
    AccessVm, AccountVm, ChoiceVm, DetailsVm, DriverRowVm, NewBackendVm, NumberVm, RecipesVm, Secret,
    SourceRowVm, WindowsIsoVm,
};

const DISK_NOTE: &str = "The most it can hold. Its file starts small and grows as the guest fills it.";

fn number(value: u32, subtitle: &str) -> NumberVm {
    NumberVm { value, can_less: true, can_more: true, subtitle: subtitle.to_owned() }
}

fn choice(labels: &[&str], subtitle: &str) -> ChoiceVm {
    ChoiceVm {
        labels: labels.iter().map(|label| (*label).to_owned()).collect(),
        chosen: 0,
        subtitle: subtitle.to_owned(),
    }
}

/// A machine named `title`, with what every kind asks.
fn plain(title: &str, about: &str, (cores, ram, disk): (u32, u32, u32)) -> DetailsVm {
    DetailsVm {
        verdict_title: title.to_owned(),
        verdict_text: about.to_owned(),
        system: None,
        desktop: None,
        disc: None,
        windows_iso: None,
        image: None,
        play: None,
        play_note: String::new(),
        play_open: false,
        ready: true,
        name: title.to_owned(),
        cores: number(cores, ""),
        ram: number(ram, "Up to 73 GiB"),
        disk: number(disk, DISK_NOTE),
        place: "With the machine, 1418 GiB free".to_owned(),
        can_keep_place: false,
        show_all_settings: true,
        cards: None,
        driver: None,
        backend: None,
        account: None,
        access: None,
        lean: None,
        skip_scanning: None,
        recipes: None,
    }
}

fn source(subtitle: &str, can_download: bool) -> SourceRowVm {
    SourceRowVm { subtitle: subtitle.to_owned(), can_download, can_choose: true }
}

/// A Windows 11 disc read on a Linux PC with two cards, and a recipe chosen.
pub fn windows() -> DetailsVm {
    let cards = ["NVIDIA GeForce RTX 5090", "AMD Radeon 610M"].map(String::from).to_vec();
    let mut details = plain(
        "Windows 11 Pro",
        "Installs by itself and starts with GPU-PV. Guesthouse adds its own display driver to Windows, signed \
         with a certificate made on this machine.",
        (8, 16, 128),
    );
    details.name = "Windows 11".to_owned();
    details.disc = Some(source("/home/me/Downloads/Win11_25H2_English_x64.iso", false));
    details.place = "/mnt/games/machines, 812 GiB free".to_owned();
    details.can_keep_place = true;
    details.cards = Some((
        cards,
        0,
        "Windows is installed for this card's maker. It can move to another card of the same maker later, but \
         not to another maker's."
            .to_owned(),
    ));
    details.backend = Some(NewBackendVm {
        native: true,
        can_choose: true,
        note: "Guesthouse's own VMM runs the machine. It is new and has run on few PCs. Windows installs on QEMU \
               and moves by itself at the end, which writes its disk again and takes a few minutes more. The \
               disk from QEMU stays, so the machine can go back."
            .to_owned(),
    });
    details.account = Some(AccountVm {
        note: "Windows signs in by itself. The password is for permission prompts, Remote Desktop and SSH. \
               Leave it empty for a random one, kept in the machine's folder."
            .to_owned(),
        user: "guest".to_owned(),
        password: Secret("correct horse".to_owned()),
        revealed: false,
        user_problem: None,
        password_problem: Some("Without spaces, please: Windows' setup can't take them.".to_owned()),
    });
    details.access = Some(AccessVm {
        note:
            "Only a port forward from this PC reaches them, whatever the network. The machine's settings can \
               change them later."
                .to_owned(),
        remote_desktop: true,
        remote_desktop_note: "Windows' own, on guest port 3389. Sign in with the account above.".to_owned(),
        ssh: false,
        ssh_note:
            "OpenSSH Server on guest port 22, for the account above. Your public keys from ~/.ssh go in \
                   too."
                .to_owned(),
        can_ssh: true,
    });
    details.lean = Some((
        true,
        "Leaves out apps Windows adds for every account, and keeps some programs from running in the \
         background. Show lists all of it, and what it leaves alone."
            .to_owned(),
    ));
    details.skip_scanning = Some((
        false,
        "Defender, Windows' own virus protection, doesn't check files in these folders as they are written or \
         run. Defender stays on for everything else. It suits a machine for games or builds you trust, where \
         it makes loading and installing faster, and not one for files or programs you don't know."
            .to_owned(),
    ));
    details.recipes = Some(RecipesVm {
        note: "A recipe sets a few of the machine's settings and gives it software once it is installed. \
               Nothing runs in the machine until it is."
            .to_owned(),
        labels: ["Nothing extra", "Games", "Clean Box"].map(String::from).to_vec(),
        chosen: 1,
        subtitle: "Steam and the card's video memory raised, for games. One of Guesthouse's own.".to_owned(),
        can_show: true,
    });
    details
}

/// Windows on an Intel card whose driver is still to be taken out of the maker's installer.
pub fn intel() -> DetailsVm {
    let mut details = windows();
    details.verdict_text =
        "Windows needs Intel's driver for this card. Choose its installer below.".to_owned();
    details.cards = None;
    details.driver = Some(DriverRowVm {
        title: "Intel's Driver".to_owned(),
        subtitle: "Copying the driver's files".to_owned(),
        more: "Choose Intel's installer for graphics driver 32.0.101.9175, gfx_win_101.9175.exe. It doesn't \
               run here: the drivers for the card are taken out of it, and the row goes once it's done."
            .to_owned(),
        progress: Some(0.62),
        can_choose: false,
    });
    details
}

/// Ubuntu on a Linux PC, to be downloaded.
pub fn ubuntu() -> DetailsVm {
    let mut details = plain("Ubuntu", "It installs with no hands, and gets the GPU.", (4, 8, 64));
    let line = "Download Ubuntu Server 26.04 from Ubuntu, about 3 GB, or choose your own.";
    details.disc = Some(source(line, true));
    details.account = Some(AccountVm {
        note:
            "For a console login if the desktop won't start. Leave the password empty for a random one, kept \
               in the machine's folder."
                .to_owned(),
        user: "me".to_owned(),
        password: Secret::default(),
        revealed: false,
        user_problem: None,
        password_problem: None,
    });
    details
}

/// Any other system: nothing to set until its disc is chosen.
pub fn no_disc() -> DetailsVm {
    let mut details = plain(
        "Another System",
        "Choose the disc to install from. A system Guesthouse doesn't know runs on the CPU.",
        (1, 1, 1),
    );
    details.name = String::new();
    details.ready = false;
    details.ram.subtitle = String::new();
    details.place = "With the machine".to_owned();
    details.disc = Some(source("None chosen yet.", false));
    details
}

pub fn android() -> DetailsVm {
    let mut details = plain(
        "Android",
        "Starts at Android's setup, drawing on the NVIDIA card through the virtio GPU.",
        (4, 8, 32),
    );
    details.disk.subtitle =
        "For Android's apps and their data. Its file starts small and grows as they fill it.".to_owned();
    let line = "Download Guesthouse's Android, about 1.4 GB, or choose an image of your own.";
    details.image = Some(source(line, true));
    details.play = Some(true);
    details.play_open = true;
    details.play_note = "microG stands in for Google's Play services, so apps that need them sign in, get \
                         notifications and find your location. Apps come from Aurora Store or F-Droid rather \
                         than the Play Store, and apps that check Play Integrity may refuse to run. It can be \
                         turned off and on later in the machine's settings, and keeps its data."
        .to_owned();
    details
}

/// The Mac app's own words for the sizes and the folder.
fn on_a_mac(mut details: DetailsVm, disk: &str) -> DetailsVm {
    details.cores.subtitle = "Up to 18 cores".to_owned();
    details.ram.subtitle = "Up to 46 GB".to_owned();
    details.disk.subtitle = disk.to_owned();
    details.place = "Default (~Library/Application Support/Guesthouse)".to_owned();
    details.show_all_settings = false;
    details
}

/// Windows on a Mac, its installer `ready`, `loading`, still to `get`, or `unknown`.
pub fn mac_windows(installer: &str) -> DetailsVm {
    let mut iso = WindowsIsoVm { paste: false, confirm: false, progress: None };
    let line = match installer {
        "loading" => {
            iso.progress = Some(0.41);
            "Downloading Windows · 41% · 2.21 of 5.38 GB"
        }
        "get" => {
            iso.paste = true;
            "On Microsoft’s page, select Arm64 and confirm the language (suggested for this Mac: English \
             International). Review the terms, then right-click the final download button and copy its link. \
             Links last 24 hours. If the page changed, download in the browser and choose an ISO."
        }
        "unknown" => {
            iso.confirm = true;
            "This ISO’s SHA-256 matches no known Microsoft Windows 11 ARM64 image. It may be newer, incomplete \
             or modified. Continue only if you trust it.\n\
             10cb224a54aee8022ed250da75b00cc8e614b0336d975100a0f80dbbc38ecdc2\n\
             /Users/me/Downloads/Win11_ARM64.iso"
        }
        _ => {
            "Microsoft SHA-256 verified · English International · ARM64 · Build 26200 · en-GB\n\
             /Users/me/Downloads/Win11_25H2_EnglishInternational_Arm64.iso"
        }
    };
    let about = "Express prepares the new disk and installs Windows 11, Kosmodrom, Guesthouse Tools and the \
                 clipboard helper. Choose the edition if your ISO has more than one, accept the license and \
                 set up a local account in Windows. Sign in again after the restart.";
    let disk = "Grows as needed. Allow 25 GB free for Windows after downloading the ISO.";
    let mut details = on_a_mac(plain("Install Windows", about, (8, 8, 64)), disk);
    details.name = "Windows 11".to_owned();
    details.disc = Some(SourceRowVm { can_choose: iso.progress.is_none(), ..source(line, true) });
    details.windows_iso = Some(iso);
    details.access = Some(AccessVm {
        note: "Enabling a service also requests an inbound Windows Firewall rule.".to_owned(),
        remote_desktop: true,
        remote_desktop_note: "Enable RDP on port 3389".to_owned(),
        ssh: false,
        ssh_note: "Enable OpenSSH Server on port 22".to_owned(),
        can_ssh: true,
    });
    details.lean = Some((false, "Leave out preinstalled Windows bloatware apps.".to_owned()));
    details
}

/// The Mac app's Linux, downloaded and set up by itself.
pub fn mac_linux() -> DetailsVm {
    let about = "Ubuntu, Debian or Fedora ARM64 with automatic setup and a graphics driver";
    let disk = "Sparse APFS / raw image; the install needs about 14 GB free on this Mac";
    let mut details = on_a_mac(plain("Express Linux Install", about, (4, 4, 32)), disk);
    details.name = "Ubuntu".to_owned();
    details.system = Some(choice(
        &["Ubuntu 26.04", "Debian 13", "Fedora 45"],
        "With the Guesthouse graphics driver for Ubuntu, from github.com",
    ));
    details.desktop = Some(choice(&["GNOME", "KDE Plasma", "Minimal"], "Ubuntu's own desktop."));
    let line =
        "Ubuntu 26.04 is downloaded from cdimage.ubuntu.com, or choose an Ubuntu arm64 live server ISO";
    details.disc = Some(source(line, true));
    details.account = Some(AccountVm {
        note: "The password is saved in macOS Keychain.".to_owned(),
        user: "me".to_owned(),
        password: Secret("correct-horse".to_owned()),
        revealed: true,
        user_problem: None,
        password_problem: None,
    });
    details
}
