# Running machines without a window

`guesthouse-vm` makes, starts and stops machines from a terminal. It has no window, so it runs on a PC with no desktop, over ssh. It's in the same folder as the app, which is `~/.local/lib/guesthouse/current` after `install.sh`. `install.sh` also puts a `guesthouse-vm` command in `~/.local/bin`, so it runs by name where that folder is on your PATH. It makes the same calls the app does, so a machine made or started here is the app's too, and the other way round.

```
guesthouse-vm list
guesthouse-vm status NAME
guesthouse-vm start NAME [--no-wait]
guesthouse-vm stop NAME
guesthouse-vm off NAME
guesthouse-vm log NAME
guesthouse-vm command NAME
guesthouse-vm snapshots NAME
guesthouse-vm take-snapshot NAME SNAPSHOT
guesthouse-vm go-back NAME [SNAPSHOT] [--yes]
guesthouse-vm delete-snapshot NAME SNAPSHOT [--yes]
guesthouse-vm idle NAME [--minutes N]
guesthouse-vm windows NAME [--json]
guesthouse-vm app NAME PROGRAM [--start-menu]
guesthouse-vm apps NAME
guesthouse-vm launcher NAME list
guesthouse-vm launcher NAME add PROGRAM
guesthouse-vm launcher NAME remove PROGRAM
guesthouse-vm share
guesthouse-vm host-ram [desktop|server]

guesthouse-vm new NAME --iso PATH [--kind windows|ubuntu|plain] [--disk GIB] [--disk-folder PATH]
                       [--cores N] [--ram GIB] [--user NAME] [--amd-card PCI]
                       [--amd-driver PATH] [--intel-driver PATH]
                       [--remote-desktop on|off] [--ssh on|off]
                       [--set-up-for RECIPE [--yes]] [--lean on|off]
                       [--skip-scanning on|off] [--windows-server-index INDEX]
                       [--backend native|qemu]
guesthouse-vm new NAME --kind macos [--disk GIB] [--cores N] [--ram GIB]
guesthouse-vm new NAME --kind android [--iso IMAGE] [--play on|off] [--disk GIB] [--cores N] [--ram GIB]
guesthouse-vm install NAME [--no-wait]
guesthouse-vm remove NAME [--yes]
guesthouse-vm recipes
guesthouse-vm recipe NAME [--no-wait]
guesthouse-vm duplicate NAME [--name NAME] [--throwaway [--delete-when-stopped]] [--no-wait]
guesthouse-vm export NAME FILE [--no-wait]
guesthouse-vm import FILE [--name NAME]
guesthouse-vm lean NAME [--no-wait]
guesthouse-vm scan-all NAME [--no-wait]

guesthouse-vm show NAME
guesthouse-vm set NAME SETTING VALUE
guesthouse-vm forward NAME add|remove tcp|udp HOST GUEST

guesthouse-vm setup [--driver PATH] [--card PCI]
```

NAME is a machine's id, or its name in any case. If a name fits two machines, it lists them, and the id picks one.

## Plugins

On Linux, install a ZIP or a folder for this account, then review its permissions separately on each machine. The [plugin guide](plugins.md) covers package layout and the v1 link.

```text
guesthouse-vm plugins list [MACHINE] [--json]
guesthouse-vm plugins install ZIP_OR_FOLDER
guesthouse-vm plugins enable MACHINE ID [--yes --sha256 HASH]
guesthouse-vm plugins set MACHINE ID KEY VALUE
guesthouse-vm plugins logs MACHINE ID
guesthouse-vm plugins disable MACHINE ID
guesthouse-vm plugins remove ID [--yes]
```

Run `enable` first without confirmation. After reviewing the permissions, repeat with `--yes --sha256 HASH` using the digest printed by Guesthouse. It covers the unpacked files, including private dependencies. Replacing any file requires a fresh review. Disabling applies to one machine. Removing a package affects every machine using this account's copy.

## Starting and stopping

- `list` has a line for each machine: its name, id, kind and what it's doing.
- `start` does what Start does in the app, and prints each step as the task writes it to the log. It ends when the machine is ready, with exit code 0, or prints what went wrong and exits with 1. A start that fails after Windows has booted turns the VM off. A Windows that asks for a password or PIN is the exception: once it is up at its sign-in screen, `start` leaves the VM on, says so in a note and exits with 0. You sign in by Remote Desktop, or on its screen in the app, and its display and shared folder are set up then. `--no-wait` returns as soon as the start is under way, and `status` says how far it is.
- `stop` asks the guest to shut down and waits. If the guest doesn't shut down in time, the VM is turned off and it says so. `off` is Force Off: the power is cut and the guest gets no chance to save anything.
- A Windows machine with `auto-snapshot` on takes a snapshot first at a start when a change that can leave Windows unable to come up is due, as the app's Start does. See [A snapshot before a risky start](#a-snapshot-before-a-risky-start).
- `log` says where the log is and shows the end of it. The log is one file for every machine, so the lines aren't sorted by machine.

## Pausing a machine

```
guesthouse-vm pause NAME
guesthouse-vm continue NAME
```

- `pause` holds a running machine where it is: its processors stop, and its memory, QEMU and its GPU's daemon stay as they are, so it takes no time to go on. It is listed as Paused. A second `pause` changes nothing. A machine being installed isn't paused, and nor is one on an Intel card, as pause has only been tried on AMD's and NVIDIA's so far. A machine with no GPU and a macOS machine can be paused.
- A Windows machine's GPU daemon is told it is paused once QEMU holds the guest, so none of the time limits on the guest's GPU work runs out however long it stays paused. Once work already on the card finishes, the daemon moves the guest's video memory into host RAM when enough host RAM is available, and back to the card on continue. It says it is paused first and moves the memory in steps, so a machine with a lot of it can be continued at any time. On NVIDIA cards what is smaller than 1 MiB stays, and so do the screen's buffers, what the guest's CPU has locked, and what NVIDIA's driver keeps for each program. All of it is back before the machine goes on there, which takes about a second for each 9 GiB on an RTX 5090. What finds no room, as when a game on this PC has filled the card meanwhile, stays in host RAM and is slower there, until a later pause and continue finds room for it. If the daemon does not answer, the pause fails and the machine runs on, as a guest held with its limits running would have its GPU work stopped.
- `continue` lets it go on. A Windows machine's GPU daemon is told first; if it does not answer, the machine goes on all the same and `continue` says so in a note, and the app, while it is open, tells the daemon again once it answers. The guest's clock is behind by as long as it was paused, so Guesthouse sets a Windows guest's clock through its agent and that of an Ubuntu guest it installed through SSH; if that fails, the machine runs all the same and `continue` says so in a note. Other guests set theirs with their own time service.
- While a machine is paused, `stop` continues it first so the guest hears the shutdown, and `off` cuts the power as it is. What needs the guest to answer, such as `idle`, `windows`, `app` or `recipe`, says the machine is paused rather than wait.
- The app leaves a machine paused this way alone. One that QEMU holds for another reason is resumed by the app, as before. A paused machine that was let go some other way, such as `cont` sent to QEMU's monitor by hand, is brought back in line by both the app and `guesthouse-vm`.
- Per-machine pause triggers can be set with `guesthouse-vm set NAME on-close default|keep|pause|shutdown`, `pause-on-sleep on|off` (holds a systemd-logind delay lock while the app is open), `idle-action off|pause|shutdown` (off by default; runs a detached watcher that outlives the app and never forces a shut down), and `idle-minutes 5..1440`. `idle-action` is only for a Windows machine, as no other guest says when it was last used. A machine that was continued has its whole `idle-minutes` before it counts as idle again. A setting that would pause a machine that can't be paused is refused.

## Reading how busy a machine is

`idle` reads a running machine and says in plain words whether it would count as idle. It acts on nothing: no machine is paused or stopped, and no setting changes. `idle-action` uses the same reading to pause or shut down a machine nobody uses. A reading takes a few seconds.

For a Windows machine it reads five things:

- the last keyboard or mouse input in the user's session, or that nobody is logged in
- the Remote Desktop sessions that are connected (one that was left disconnected doesn't count)
- what programs have asked Windows to stay awake, from `powercfg /requests`, for the display, the system, away mode and execution
- how much its network cards carry a second, so that a download no program asks to stay awake for counts too
- the guest's CPU time on this PC, as a share of one core over two seconds before the guest is asked anything, which the host reads from QEMU's own process and needs nothing from the guest

Windows words its own output in the PC's language, so none of it is read by a word. The guest says its sessions by Windows' numbers and station names, and `powercfg`'s text is read by its layout. If that layout isn't what was expected, the reading says it could not be read.

A machine counts as idle only when every one of those was read and every one was quiet. Any one that says busy makes it busy, whatever else could not be read. A reading that could not be taken, such as an agent that did not answer, is never idle: it says it cannot tell. `--minutes N` is how old the last input must be to count as quiet, and is 30 by default. The CPU limit is a few percent of one core. Both are first guesses that no idle Windows has been measured against. More than 100 KB a second on the network counts as busy.

For an Ubuntu machine, a plain VM or a macOS machine, only the CPU time can be read, as nothing in them answers Guesthouse. That is not enough to call one idle, so it says it cannot tell, and says busy if the CPU time is.

Idle checks execute `guest/windows/idle.ps1` via the agent, running a temporary probe through the user-session helper inside `C:\Program Files\Guesthouse` to observe session input before removing the script.

`windows` lists the app windows a running Windows machine has, one line each: the guest's handle for it, program, title, size and position of the window itself, and in brackets whether it has the focus, is minimized or hidden under an overflow cell, which popup it is of which window, and where its picture is on the guest's screen when that is not where the window is. `--json` prints the helper's last layout as it sent it, which also has each window's process id, class, the title bar's height and the width of its buttons, and whether it can be resized. It is the first step towards showing one program of a guest as a window of its own.

`app NAME PROGRAM` starts a program in a running Windows machine, by its path or name in the guest, such as `C:\Windows\notepad.exe`, and says what the helper answered. With `--start-menu` PROGRAM is the id of a Start menu program instead, as `apps` lists them. It starts the program in the guest only: the guest keeps the window where its helper parks it. `guesthouse --app` does the rest as well.

Both need `set NAME app-windows on` first, which is off for every machine until then, and both say so if it is off. With it on, QEMU gets a forward of its own from a loopback port of this PC it picks, to port 8769 in the guest, as the files helper has one, and the machine needs a start for that. A machine that was started before it was turned on has no such forward, and the commands say to restart it. A helper in the user's session, Guesthouse's own program in the guest (`guesthouse-guest.exe viewer app-windows`, from `guest/windows/app`), answers: the app and the helper first show each other they have the key of the helper's start, which the start's answer gave the app, then both sides send lines of JSON. If it isn't running, `app` starts it through the agent and leaves it running, and `windows` starts it for the look and ends it after, so no helper that a look started is left running. It takes a few seconds more then. With nobody logged in to the guest there is no session for the helper, and the command says so. The helper takes one connection at a time, and a second one replaces the first, so running either command while a window of the machine's own app windows is open makes that one connect again a moment later.

The helper leaves out what no user would call an app window. Menus, tooltips and drop-downs are windows of their own, and are listed as popups with the window they belong to.

`share` prints how each card with a running machine is shared, in the words of the library page's Sharing the Card panel: the whole card, then each machine's GPU time and video memory. It looks twice, a second apart, as AMD's and Intel's engine times need two looks. On NVIDIA each machine's time is the driver's last one-second sample of its processes, and its video memory is shown twice: what the guest allocated against its cap, and what the driver charges its processes with, which is more, as it includes the daemon's own work. It only reads.

### One step from a click to a window

`guesthouse --app NAME PROGRAM [--start-menu]` is the app's own program, not `guesthouse-vm`, as it starts the window viewer. It does everything in one go. It starts the machine if it is off, the same way `start` does, and continues it if it is paused, and says each step. It waits for the helper in the guest to answer, which includes a guest that has only just come up and has no session yet. It starts the program, and then makes sure the machine has one viewer for its app windows: if none is running it starts `guesthouse --app-windows NAME` for it, and if one is, it only starts the program and ends. It needs no display itself, so a failure goes to the terminal and to the log, in words. It refuses at once, before it starts anything, for a machine that is not Windows or has app-windows off.

The viewer is one for each machine, whatever starts it. It holds a lock in the machine's run folder as long as it lives, and a viewer that finds it taken says so and ends, so two launches at the same moment leave one viewer. The viewer ends when the machine stops. When the last window of a program closes the viewer stays, with no windows, and the next `guesthouse --app` for the machine finds it and reuses it. A machine that `guesthouse --app` started or continued is paused again once it has had no window for a minute and is quiet by the measure of `idle`. `on-close` changes that for a machine, and [App windows](app-windows.md#a-machine-that-is-there-when-you-need-it) says how.

`apps NAME` lists the programs of a running Windows machine, one line each: the id and the name. The id is the shortcut's place in the Start menu, or `aumid:` and Windows' own ID for a packaged program, such as Notepad, Calculator or one from the Store. Uninstallers and help files are marked. A program that is neither is started by its path.

### Launcher entries

`launcher NAME add PROGRAM` puts a program of the machine in this desktop's menu, as `Notepad (Office PC)`, with an entry that runs `guesthouse --app`. PROGRAM is the id or the name of a program as `apps` lists it, which also gives the entry the program's icon, or else a path or name in the guest, which has none. A machine that is off cannot be asked, so there PROGRAM is taken as a path or name, and the command says so; add it again with the machine running to get the Start menu's name and icon. `list` shows the entries and `remove PROGRAM` takes one away, by its name, its program or its id.

The entries are `guesthouse-ID-PROGRAM.desktop` in `$XDG_DATA_HOME/applications` (`~/.local/share/applications`) and the icons are in `$XDG_DATA_HOME/icons/hicolor/48x48/apps`. Nothing is written anywhere else, and what the guest says of a program cannot make a file name or a second line in an entry. Removing a machine, in the app or with `remove`, removes its entries and their icons, and no other machine's.

The file's name is also the app id that the program's windows carry in the viewer, so the desktop's task bar puts the windows of one program under one entry, with that entry's name and icon. A program that has no entry of the user's gets a hidden one (`NoDisplay=true`) written by the viewer, which has the same effect and does not show in the menu. A program that has no Start menu shortcut has no icon yet.

## A PC that only runs machines

```
guesthouse-vm host-ram server
```

A GPU machine's RAM is claimed whole when it starts, and what the GPU uses of it can't be swapped out, so Guesthouse keeps some of the PC's RAM from the machines. How much is right depends on what else the PC does, and it can't tell that by itself:

| | Keeps | 32 GB PC | 64 GB PC |
|---|---|---|---|
| `desktop`, until you say otherwise | a quarter, at least 6 GiB and at most 16 | about 8 GiB | about 16 GiB |
| `server` | a tenth, at least 3 GiB and at most 16 | about 3 GiB | about 6 GiB |

`server` is for a Linux that only runs machines, with no desktop, browser or viewer of its own. It makes no difference whether that Linux is a PC or itself a VM: what counts is the RAM it sees. `host-ram` with no word says which it is and what that comes to.

It's one setting for the whole PC, the app goes by it too, and it counts from the next start of a machine. A start still checks what is free at that moment, and refuses a machine that doesn't fit. On Proxmox VE, where Proxmox starts the VMs, it changes nothing: the hookscript there only asks that 2 GiB stay free.

## Making a machine

The disc decides what the machine is, as it does in the app's New Machine dialog: a disc with Windows 11 Pro or Windows 11 IoT Enterprise LTSC is a Windows machine with GPU-PV, an Ubuntu server disc is Ubuntu, and anything else is a plain VM that you install by hand. `new` says which it found. `--kind` is there to say what you expect, and it refuses if the disc is something else here. A disc that would be Windows or Ubuntu on a PC with the GPU part is a plain VM on a PC without it, and `new` says so.

To try **Windows Server 2025** with GPU-PV, pass `--windows-server-index INDEX` to `new` with `--iso PATH` and `--kind windows`. Use the numeric WIM image index for x64 Standard or Datacenter with Desktop Experience, including Evaluation. Server Core is outside this path. Supply trusted media that can install without an interactive product key. The selected image must be build 26100.

This is experimental. The installer records the index and edition, checks them again on retry and asks the guest agent to confirm the installed edition. The Windows 11 selection stays the default. Server drivers and the unattended installation still need testing on actual media.

An Android machine, a [preview](android.md), needs no disc. Without `--iso` it downloads Guesthouse's Android image, or uses the one downloaded before. `--iso` takes an image you built yourself, and `--play on` gives it Play services through microG.

What you don't give, you get as the dialog would start you: the sizes for that kind, with RAM as high as this PC allows, and for Windows the NVIDIA card setup chose, or another card by its address with `--amd-card`: another NVIDIA card, or an AMD or Intel card. For an AMD card, `--amd-driver` takes AMD's installer and unpacks the card's driver from it, as the dialog does when it asks for the installer, and `--intel-driver` does the same with Intel's for an Intel card. `--amd-driver` takes the place of an AMD driver that was unpacked before, and every AMD machine on this PC uses the one that's there. Whatever else would stop the machine, like its sizes or too little room for the install, is said before either installer is read, so a `new` that's refused leaves the driver as it was. The dialog's refusals come out as they are, in plain words, and nothing is made.

A Windows machine gets Remote Desktop and no SSH, as the dialog starts it. `--remote-desktop off` and `--ssh on` change that, and [Getting in](#getting-in) says how you reach either. SSH needs OpenSSH for Windows, which comes with a release. A build from source may not have it, and then `new` refuses `--ssh on` and says why.

`--disk-folder` keeps the disk on another drive. The disk gets a folder of its own inside the one you name, and `remove` takes it with the machine. The disk's file starts small and grows as the guest fills it, so `--disk` is the most it can hold, not what it takes at once.

`new` makes the disk and its settings and stops there. A Windows or Ubuntu machine is then installed with `install`, which follows the install step by step like `start`. The guest account's password is made at the install and kept in the machine's folder. There's no way to choose it here.

`--set-up-for` makes a Windows or Ubuntu machine for a [recipe](recipes.md): it prints the whole recipe first, takes the recipe's sizes unless you typed your own, and runs the recipe's steps once the install has finished and the machine is up. `recipes` lists them, and `recipe NAME` runs a machine's steps again. A recipe of your own that has steps goes ahead only with `--yes` after you've read it.

`--lean on` makes a Windows machine as [lean Windows](recipes.md#lean-windows), without the apps Windows adds for every account, and prints all it takes out and switches off first. It's off unless you say so or the recipe turns it on, and `--lean off` turns a recipe's off. `show` says `lean on` for a machine made with it, and which apps it took out, and `lean NAME` does it again in the running guest.

`--skip-scanning on` has Defender leave out of its real-time scanning the folders the recipe names, and prints what that means first. It's off unless you say it, a recipe can't turn it on, and it needs a recipe that names folders. [Recipes](recipes.md#leaving-folders-out-of-virus-scanning) says what it means and doesn't. `show` says on its `defender` line which folders Defender leaves out, for as long as it does, and `scan-all NAME` has Defender scan them again.

`remove` says what it would delete, and does it when you add `--yes`. A machine whose disk is outside its folder only loses its entry, and the disk stays.

`duplicate` copies a machine that is off. It says what the copy costs, then follows the copy like `start`, and the copy is called NAME Copy unless `--name` says otherwise. `--throwaway` makes the copy a throwaway, which starts clean every time, and `--delete-when-stopped` has it deleted once it has run and stopped, as `set NAME throwaway on` does for any installed machine. [Copies](copies.md) says what a copy keeps and what's new, and how a throwaway works.

`export` writes a machine that is off to one file, for Guesthouse on another PC, and follows the task like `start`. `import` makes a machine of such a file, called what it was called there unless `--name` says otherwise, and says what it changed on the way. [Copies](copies.md) says what goes in the file and how an import checks it.

## Settings

`show` lists a machine's settings, with the port forwards. For a Windows machine it also says how its display driver stands and which vendor ID its next start shows Windows, as the settings page does. Going back to a snapshot puts both back as that disk had them, so `show` is how to check one. `set` changes one:

| Setting | Value | Machines |
|---|---|---|
| `cores` | a whole number, within what this PC allows. While [Use the entire CPU](guest-cpu-placement.md) is on, the cores follow this PC and `set` refuses `cores`, and `show` says so with the count kept for when it's off | all |
| `ram` | whole GiB within what this PC allows, or `auto` for installed Windows VMs | all |
| `vram` | the video memory cap in GiB, 0 for none | Windows |
| `sound` | on or off | Windows |
| `microphone` | on or off | Windows |
| `window-speed` | on or off: whether programs in a window are shown without a copy of every frame, and on NVIDIA whether Vulkan and OpenGL present through DXGI | Windows |
| `dlss` | on or off: whether Guesthouse's NVAPI wrapper, which DLSS needs, is in System32 in place of NVIDIA's. Off for a game whose anti-cheat refuses the unsigned wrapper | Windows on an NVIDIA card |
| `start-unjailed` | on or off: on lets a machine start unjailed where the kernel can't jail it, as "Start without a jail" does in the app. Where it can, the machine is jailed either way | all |
| `throwaway` | on or off: on makes the machine start clean every time, from its disk as it is now, as Throwaway does in the app. [Copies](copies.md) says what goes and what stays. Only while it's off and installed | all |
| `screen` | 1920x1080, 2560x1440 or 3840x2160 | Windows or a powered-off [macOS machine](macos.md#screen-size-and-refresh-rate) with a compatible part |
| `refresh` | 30 to 360 Hz on Windows, [presets by screen size on macOS](macos.md#screen-size-and-refresh-rate) | Windows or a powered-off macOS machine with a compatible part |
| `network` | nat, none or bridged | not Ubuntu |
| `passt` | on or off, with NAT | not Ubuntu |
| `virtio-net` | on or off: on makes the machine's network card a virtio one in place of the Intel e1000e, in the same slot. It's faster and costs the host less, and the guest needs the driver, which every Linux has. Only while it's off | plain |
| `bridge` | the bridge's name | not Ubuntu |
| `only-through` | an interface's name such as wg0, or off, with NAT | not Ubuntu |
| `dns` | an IPv4 address, or auto | not Ubuntu |
| `share` | a folder, or `none`. Not one that holds a machine's disk, the files a disk is built on or its firmware settings, as the guest can change anything in it. A disc may be in it, as every disc is read as it is and never written. A start checks that again, for its own folder and every other machine's | not Ubuntu |
| `share-read-only` | on or off, with a shared folder: the guest can read the folder and not change it. `show` gives `share-address` too for a guest other than Windows, which the guest's WebDAV client opens | not Ubuntu |
| `auto-snapshot` | on or off: whether a start takes a snapshot first when it has a risky change to make | Windows |
| `remote-desktop` | on or off | Windows |
| `app-windows` | on or off: whether the machine gets a way in for the app windows helper, and the commands `windows` and `app` work. It counts from the next start. | Windows |
| `stream-clocks` | on or off: whether the card's memory clock is held up while another device views the machine, which makes the pictures sooner and costs the card's idle power. A running machine takes it at once. [NVIDIA](card-support.md#nvidia-caveats) | Windows on an NVIDIA card |
| `remote-view` | on or off: whether other devices on the network can view the machine through remoteman, a preview. A running machine is shared, or stops being shared, at once. Pairing a device is the app's. [Remote view](remote-view.md) | Windows |
| `ssh` | on or off | Windows |
| `vendor-id` | `retry`: a machine kept on Microsoft's vendor ID after starts without its GPU has its card maker's tried again at the next start. Some games will not start on Microsoft's. It counts from the next start. | Windows |
| `system-drive` | a whole drive of this PC to start from in place of the disk image, by its name under `/dev/disk/by-id` or any path to it, or `none` for the image. Only while it's off. See [Starting from a drive of this PC](#starting-from-a-drive-of-this-pc) | Windows on an NVIDIA card |
| `backing-files` | the files a disk built by hand on another file is built on, nearest first, with a colon between them, or `none`. See [A disk built on another file](#a-disk-built-on-another-file) | all |

These are the settings pages' own checks, and a running machine refuses what the page greys out, which is all of them except `screen` and `refresh` on Windows, `window-speed`, `dlss`, `remote-desktop`, `ssh`, `app-windows`, `remote-view`, `stream-clocks` and `vendor-id`. `app-windows` can be changed at any time, and a running machine has it from its next start. The first two take effect at once if Windows is up on the display driver, as they do in the app, and `window-speed` and `dlss` at the next start. `remote-desktop` and `ssh` reach Windows at once if it's running, and `set` waits for that and says how it went. Otherwise they reach it at the next start, or at the install of a machine that hasn't been installed yet. Everything else in a machine's settings is still the app's, such as HDR, core pinning, Use the entire CPU, the clipboard, USB devices and snapshots.

`auto-snapshot` can be changed at any time, and it counts from the next start. A machine that was never told is off, and `show` says which. A throwaway takes none, whatever it says, and `show` says so.

`forward` adds or removes a port on this PC that reaches a port in the guest. It can only be changed while the machine is off.

## A disk built on another file

The disks Guesthouse makes stand alone. A disk you built on another file yourself, with `qemu-img create -b` or `qemu-img rebase`, starts only once the machine's settings name that file: `set NAME backing-files FILE`, with each file it's built on, nearest first, if there are more. `set` takes them only if they are the files the disk's header names, and records each with its format. A start compares the header with the settings and refuses a disk whose header names anything else, as QEMU writes the disk, header and all. A machine from before this setting names none, so its first start after an update says which file its disk names, and `set` records it. A copy of the machine names the same files.

## Starting from a drive of this PC

A Windows machine on an NVIDIA card can start the Windows that is already on a drive of this PC, the one the PC also starts from by itself. **This has run with a pretend drive only, which had a copy of a virtual machine's Windows on it. It has not run with a PC's own drive yet.** Have a copy of what is on the drive before you try it.

```
guesthouse-vm set NAME system-drive DRIVE
guesthouse-vm set NAME system-drive none
```

DRIVE is the drive's name under `/dev/disk/by-id`, or any path to it. It has to be a whole drive with a GPT partition table, an EFI partition and a Windows on it. A drive this PC runs from, mounts or uses in any other way is refused, and so is one another machine has. `none` goes back to the disk image, which is as it was left. The app has the same as Starts From on the machine's Storage page. `show NAME` names the drive and says what stands against a start from it now.

### Before the first start

`set` prints these steps, with the token for the last one and where this PC keeps it. Start this PC from the drive, and in that Windows:

1. Run `powercfg /hibernate off` as administrator. It turns Fast Startup off too. With either on, Windows can save its session on the drive, and taken up on other hardware that damages what is on the drive. A start looks for a saved session on the drive before the VM has it, but can't see one on a drive that BitLocker locks, so don't leave this step out there.
2. If BitLocker is on, have its recovery key at hand. The key is in the PC's TPM, which the VM doesn't have, so Windows asks for the recovery key at each start in the VM, and again when a start restarts Windows. Or suspend BitLocker.
3. Install NVIDIA's driver of the version the machine uses, which `set` names.
4. Install Guesthouse Tools with this version's setup, and put the token in `C:\ProgramData\Guesthouse\token.txt`. The setup puts in Guesthouse's display driver too, so Windows may have one more screen when it starts the PC itself.
5. Turn it off with Shut down, and start this PC from its own drive again.

### What a start does to that Windows

It first asks Windows whether hibernation and Fast Startup are off. If either is on, or there is no clear answer, it shuts Windows down again and says what to run. Nothing is put in before that.

Then it looks after what is Guesthouse's own: its folders under `C:\Program Files` and `C:\ProgramData`, its service and tools, and a copy of NVIDIA's driver in `C:\Windows\System32\HostDriverStore`, which only a VM reads. The copy goes in at the first start and again when this PC's driver changes, and Windows restarts once for it. It leaves no scheduled task and nothing for the next boot, as that may be the PC's own.

It puts nothing in System32, SysWOW64, Windows' driver store or NVIDIA's profiles. It compares NVIDIA's files there with the machine's driver, and says which version to install if they differ, as programs may not find the GPU then. Guesthouse's display driver is used if Guesthouse Tools' setup put it in, and a start never adds, updates or removes it. The sign-in, Remote Desktop, SSH, Defender, the firewall and the 50 MB limit on a shared folder's files stay as they are.

Two things to know. The agent adds a word to the name Windows keeps for its basic display, as it does in every guest. And a Windows that takes the PC's clock for local time shows the time in UTC in the VM until it sets its clock from the internet.

A shutdown has ten minutes, as Windows may be in the middle of an update. If Windows took it and is still on after two, the VM's power button asks once more.

### What such a machine doesn't have

Until it's set back to its image, these are refused: snapshots, also the automatic ones, throwaway, `duplicate`, `export`, growing the disk, installing again, recipes, `lean`, `scan-all`, `backing-files`, and `command`, as nothing would hold the drive then. So are the settings that a start would put in Windows: `window-speed`, `dlss`, `remote-desktop`, `ssh`, `vendor-id`, `remote-view` and `app-windows`. Dropping files on its screen and this PC's printers are left out too, as they need a change to its firewall or its printers. Plugins put nothing in Windows. The image, its snapshots and its settings stay as they are.

An import never takes over the drive of another PC, and a [report](reporting.md) leaves the names of your drives out.

A machine set to a drive by 0.20 to 0.22 keeps its setting. Those versions didn't note which partition table the drive has, so choose the drive once more before the next start. `show` prints the command.

## A snapshot before a risky start

This is off until you turn it on for a machine, with `set NAME auto-snapshot on` or the switch in its Snapshots settings. A snapshot needs the machine off, so a Windows machine with it on takes it as `start` begins, before QEMU runs. It does so only if a change is due that can leave Windows unable to come up, and no successful start has met that change yet:

- Windows is to write the driver package for its card maker's vendor ID, or this is the first start that shows that ID.
- The disk is due to move to NVMe, or is on NVMe and has not started there yet.
- The disk is due to move to virtio, or is on virtio and has not started there yet.
- A new build, or a new host driver, has files to put in the guest.
- A new build of the display driver is to go into Windows.

A start with none of these due takes none, and costs a few small reads. The snapshot is the machine's own, named for what it is before and when, such as `Automatic: before the vendor ID, 23 Nov, 14:05`, and it replaces the one before it. Snapshots you took in the app are never touched. A snapshot that can't be taken, as something else has the disk open or there is no room, is said as a note and the start goes on. A disk that isn't a qcow2 file can't hold one, so it gets none, and the app's settings say so. It also holds the machine's notes about its guest (which vendor ID it shows, and where its disk is), so going back puts them back with the disk.

If that start then fails, `start` says so and tells you the snapshot, and `go-back NAME` goes back to it. It shows what is lost and does it with `--yes`. The machine must be off. A later start that works clears the offer, and so does going back. A start right after going back to a snapshot takes no automatic one, as the snapshot you went back to already is that disk: if the start fails, that snapshot is the one offered, and the automatic snapshot there was stays. `snapshots NAME` lists them all, with the automatic one marked.

## A performance profile

`set NAME profile light`, `balanced` or `gaming` sets the machine's cores, its RAM and Core Pinning in one go, sized for this PC, and says what they came to. The machine must be off. Light is a quarter of the cores (2 to 4) and an eighth of the memory (4 to 8 GiB), for a machine that runs beside your work. Balanced is half the cores (up to 8) and a quarter of the memory (8 to 16 GiB). Gaming pins the machine to the cores Core Pinning uses on this CPU, one core each, which on a CPU whose cores are all alike is every core but the two this PC keeps; it has half the memory (8 to 32 GiB). Each is held within what the machine may have on this PC. The app has it as Performance Profile in the machine's Hardware settings. While Use the entire CPU is on, the cores follow this PC, so `profile` is refused until it is turned off in the app.

Nothing is kept of the choice. `show NAME` says `profile` with the one whose three settings the machine has, and `custom` once `cores` or `ram` was set to something else.

## Set RAM automatically

With the VM off, `guesthouse-vm set NAME ram auto` turns on **Set RAM automatically** under
**Hardware → Processor and Memory**. On PCs with up to 32 GiB of effective RAM,
start with half, rounded down to whole GiB. Above 32 GiB, start with 16 GiB. Both targets
can be lower when Linux needs room. Of what is free, Linux keeps what
[`host-ram`](#a-pc-that-only-runs-machines) has it keep: a quarter of a desktop's RAM, a tenth of a
server's. Guesthouse also checks other VMs, visible cgroup v2 limits and current free space. If even
4 GiB for Windows will not fit, free some memory and try again. Regular builds keep this amount until shutdown.

`show NAME` includes `ram-manual`. While off, `ram-start-now` estimates the initial grant and
`ram-start-limit` shows the automatic startup limit after reserves. In the Windows live preview,
`ram-ceiling` shows the address limit after allowing for the GPU window and the Q35
PCI address range. With a 1 TiB host, a 16 GiB start and a GPU window at 1 TiB,
the preview can address up to 964 GiB. Only the initial 16 GiB is claimed at launch. In other builds
it reports the startup capacity. These estimates appear only if a start fits. They reserve
no pages. The actual grant depends on headroom and the memory device.
While running, `ram-this-run` gives the detected boot size. In a live session `ram-current`
shows the driver's acknowledged grant when available. Linux may back fewer pages.

Turn the switch off to restore the saved amount. Setting a number or choosing a performance
profile replaces it and turns off automatic sizing. Standalone QEMU commands require a fixed size.

### Windows live memory preview

The optional `guesthouse-app-core/live-ram-preview` Cargo feature is for disposable Windows
disk images on Linux. Build the app and task together. Leave it off for normal use. It only
applies to a direct start with automatic RAM enabled. A Windows restart shuts down the VM.
Start it again to recheck memory. Avoid Windows updates that require automatic reboots.
Extra address space disables hibernation for that run.

On a 16 GiB PC with enough free RAM, Windows starts at 8 GiB. A busy application can
take it above 8 GiB. If Linux needs memory or the desktop stays idle, Windows can give
back enough to fall below 8 GiB. The same policy scales with the PC. The task checks
Linux about once a second between requests. A rapid drop near the reserve or a shortfall
brings the next Windows check forward. This cannot guarantee a deadline for freeing RAM.

The Windows Dynamic Memory driver and OS must agree. Page output or high commit use
blocks cuts. Idle returns slow down below the initial grant and keep at least 4 GiB.
A device without an extension can only return a quarter of its initial amount. Each
increase needs fresh Linux headroom after the reserve, other VMs and unbacked grants.
A missing counter or an unconfirmed change stops adjustments. To leave the preview,
shut down fully and turn the switch off.

## A snapshot before every start

`set NAME start-snapshots N` has a Windows or plain machine take a snapshot as every `start` begins and keep the last N of them, from 1 to 30; `off` stops it. The app has it as Snapshot Before Every Start in the machine's Snapshots settings. Each is named `Automatic: before a start`, or for the change it is before where the setting above has one due, and the oldest is deleted as a new one comes. Snapshots you took are never touched, and turning it off leaves the ones it took.

The rest is as above. If a start fails, the newest one is offered and `go-back NAME` goes back to it. The next start takes none over it, as the disk may hold part of what the failed start did. A start right after going back takes none. One that can't be taken is said as a note and the start goes on. A snapshot holds what the guest has changed since it was taken, so the disk file is larger for each one kept. A throwaway, a machine that starts from a drive, and an Ubuntu machine take none.

`snapshots NAME` gives each snapshot's tag in brackets. `take-snapshot NAME SNAPSHOT` takes one by that name, as Take Snapshot does in the app. `go-back NAME SNAPSHOT` goes back to the snapshot of that name, or of that tag when two share a name, and `delete-snapshot NAME SNAPSHOT` deletes it. Both say what is lost and do it only with `--yes`. All three refuse where the app's Snapshots page does: while the machine is running, a throwaway's run included, or busy with a task, and before its install has finished. On a throwaway, which is off, they change its clean state, as [Copies](copies.md) says. Linux machines (Ubuntu) and plain machines take none: an Ubuntu machine has no firmware file for a snapshot to keep, and a plain machine has no change that the app makes to its guest.

A change made to a running Windows with no start after it, such as installing the display driver from the settings, takes no snapshot, as there is no moment to take one. Starting a machine with your own QEMU command from `command` takes none either.

## Setup

`setup` does what the first-run wizard does for GPU machines. It looks at the PC and prints each check as the wizard shows it, and stops if one failed. It then copies NVIDIA's driver files from the installer you give with `--driver`, which is the `.exe` for the version it names, and writes down the card. With more than one NVIDIA card it takes the best supported one, as the wizard does, unless you name one with `--card`. That is the card a machine runs on when it wasn't given one of its own. New Machine, a machine's settings and `new --amd-card` can give a machine any of the NVIDIA cards. An AMD or Intel card's driver isn't part of `setup`. `new` unpacks it, with `--amd-driver` or `--intel-driver`.

I couldn't run `setup` on a real card, because the PC I tried this on has none. Its checks, the copy of the driver and the choice of the card are tested with pretend cards.

## What it doesn't do yet

I've run a plain machine this way on a PC with no desktop session, from `new` to `remove`. I haven't tried a GPU machine with no window, or an install of Windows or Ubuntu with `install`.

A plain VM that you install by hand has no screen here either, and a disc that waits for a key, as Windows' does, gets no key. QEMU's own monitor socket in the machine's run folder can send one, but Guesthouse doesn't wrap that yet.

## Getting in

There's no screen. QEMU runs with no viewer, and the machine runs the same. To use Windows you go in over the network, with Remote Desktop or SSH. A new Windows machine has Remote Desktop on from its install, and SSH if you made it with `--ssh on`.

1. With the machine off, forward a port on this PC to the guest's: `guesthouse-vm forward NAME add tcp 3389 3389` for Remote Desktop, and `guesthouse-vm forward NAME add tcp 2222 22` for SSH. It takes effect at the next start. It's `hostfwd` on QEMU's own network, so it only listens on the PC the machine runs on: `127.0.0.1:3389` there goes to port 3389 in Windows.
2. Start the machine, and connect Remote Desktop to `127.0.0.1:3389` on that PC, or run `ssh -p 2222 USER@127.0.0.1` there. From another PC, tunnel it first, with `ssh -L 3389:127.0.0.1:3389 -L 2222:127.0.0.1:2222 you@host`, and connect to the same ports on your own PC.
3. Sign in as the machine's account. Its name is `gpupv` unless you chose one with `--user`, and its password is in the `windows-password` file in the machine's folder, which `show` names. Windows asks for it before the session starts. SSH also takes any key in `~/.ssh/id_*.pub` on the PC the machine runs on: the install puts those in `C:\ProgramData\ssh\administrators_authorized_keys`, and each start adds one that's new. A key you use from another PC has to go in that file too. SSH starts you in Windows' command prompt.

Windows lets Remote Desktop and SSH in from one address only: this PC's end of QEMU's private network, which is where every forward comes from. So a forward is the way in, whatever the machine's network. With `set NAME network bridged` the guest has an address on your network too, and neither answers there. If you want that, open the port in Windows' own firewall yourself. Guesthouse doesn't touch Windows' own rules.

A machine made before this version keeps what its Windows has until you choose. `set NAME remote-desktop on` turns it on, at once if the machine is running, and `show` says `not set` until then. A guest without OpenSSH gets it from this PC when you turn SSH on, so it needs no internet. Turning SSH off stops it and closes its port, and leaves the program in Windows.

Remote Desktop signs into the same session the machine's screen shows, so in the app the window shows Windows' lock screen while you're connected, and after you leave, until you sign in there again.

## Starting it by hand

`guesthouse-vm command NAME` prints what would start a machine: the daemon with its environment, then QEMU's words, as a script. It starts nothing. It is for running the machine from your own script or from libvirt, and [standalone](standalone.md) says how.

## Logging in over ssh

A VM's sockets are in `$XDG_RUNTIME_DIR/guesthouse`. If that variable isn't set, Guesthouse uses `/run/user/<your user id>` when the system has made that folder for you, and only then your state folder. So a login over ssh finds the same machines as the desktop does, as long as the folder is there. With `sudo loginctl enable-linger $USER` systemd keeps your user's folder when nobody is logged in.
