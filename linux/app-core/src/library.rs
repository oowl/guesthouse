//! The library of machines: making one, importing the first, and taking them away.

use crate::account;
use crate::context::Context;
use crate::disk_image::format::{DiskFormat, RAW_DISK_FILE};
use crate::disk_image::hold::hold;
use crate::disk_image::whole::{file_of, make_empty};
use crate::disk_users::{self, But};
use crate::duplicate::{DISK_IN_USE, disk_in_use, hold_disks_to_delete, removal_problem};
use crate::failure::{Failure, Result};
use crate::firmware::make_settings;
use crate::gpu_maker::GpuMaker;
use crate::gpu_support::{NO_GPU_PART, gpu_ready};
use crate::host::{GIB, free_gib, host_ram_limit, plain_ram_limit};
use crate::kept_logs;
use crate::log::write_log;
use crate::machine::{Kind, MAX_REFRESH_HZ, MIN_REFRESH_HZ, Machine, is_inside, load_all, sorted_names};
use crate::network;
use crate::own_files;
use crate::recipe::RecipeKind;
use crate::remote_access::{Access, access_problem, write_access};
use crate::settings::with_suffix;
use crate::setup::guest_driver::guest_driver;
use crate::snapshots::{list_snapshots, snapshots_folder};
use crate::tasks::{State, slot_of, status};
use crate::vm_control::vm_in_slot;
use crate::vmm_backend::VmmBackend;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The entry made for the VM from before the library. The user can remove it, and this name in a
/// mark file then keeps it from being imported again.
pub const EXISTING_ID: &str = "windows-11";
const REMOVED_MARK: &str = ".existing-removed";
pub const MIN_WINDOWS_DISK_GIB: u32 = 40;
pub const MIN_PLAIN_DISK_GIB: u32 = 1;
pub const MAX_DISK_GIB: u32 = 16384;
/// A finished install, and the install disc beside it.
pub const INSTALL_ROOM_GIB: u64 = 40;
pub const NO_DRIVER_FILES: &str = "Windows needs NVIDIA's driver first. Run Setup Again from the menu.";
const NO_FIRMWARE: &str = "QEMU's UEFI firmware isn't installed. Install ovmf, which Fedora calls edk2-ovmf.";
/// The file a disk is called in its machine's folder.
pub const DISK_FILE: &str = "disk.qcow2";
pub const FIRMWARE_FILE: &str = "vars.fd";

/// Makes the first entry from the VM from before the library. Its files stay where they are.
/// Anything in the folder stops this, which includes the mark that the user removed this entry.
pub fn import_existing(context: &Context) -> Result<Option<Machine>> {
    if !sorted_names(&context.paths.machines).is_empty() {
        return Ok(None);
    }
    let disk = context.paths.store.join("disk/win.qcow2");
    if !disk.exists() {
        return Ok(None);
    }
    let firmware = context.paths.store.join("disk/vars.fd");
    let machine =
        Machine::new(EXISTING_ID, "Windows 11", &disk.to_string_lossy(), &firmware.to_string_lossy());
    machine.save(context)?;
    Ok(Some(machine))
}

/// A folder name from the machine's name, which can hold anything.
pub fn new_id(context: &Context, name: &str) -> String {
    let lower = name.to_lowercase();
    let words = lower.split(|letter: char| !letter.is_ascii_alphanumeric()).filter(|word| !word.is_empty());
    let base = words.collect::<Vec<_>>().join("-");
    let base = if base.is_empty() { "machine".to_owned() } else { base };
    let mut taken = sorted_names(&context.paths.machines);
    // A copy still being made has its name already.
    taken.extend(sorted_names(&crate::duplicate::staging_root(context)));
    let mut found = base.clone();
    let mut number = 1;
    while taken.contains(&found) {
        number += 1;
        found = format!("{base}-{number}");
    }
    found
}

pub fn unused_mac(context: &Context) -> String {
    let machines = load_all(context).0;
    network::new_mac(machines.iter().map(|machine| machine.mac.as_str()))
}

/// What a new machine is to be.
#[derive(Debug, Clone)]
pub struct NewMachine {
    pub name: String,
    pub iso: String,
    pub kind: Kind,
    /// Whether the disc is Windows, which a plain VM can be made from too. It gets a TPM and Secure
    /// Boot then, as Windows 11's setup asks for both.
    pub windows_disc: bool,
    pub cores: u32,
    pub ram_gib: u32,
    pub disk_gib: u32,
    /// The refresh rate of the monitor it was made on, in Hz, which its screen starts at, so the guest
    /// doesn't draw frames the monitor can't show. None, or a rate it couldn't run at, keeps the usual
    /// one, as for a machine made without a desktop.
    pub refresh_hz: Option<u32>,
    /// The guest account's name, or empty for the one the scripts have always made.
    pub user: String,
    /// Its password, or empty for a random one.
    pub password: String,
    /// The card its GPU runs on, by PCI address, or empty for the NVIDIA card setup chose. None takes
    /// this PC's usual choice.
    pub amd_gpu: Option<String>,
    /// A folder on another drive to keep the disk in, or empty for the machine's own folder. The
    /// disk gets a new folder of its own in there.
    pub disk_place: String,
    /// Whose card that is, for a Windows machine. None is what the address says.
    pub gpu_maker: Option<GpuMaker>,
    /// Remote Desktop and SSH, for a Windows machine. Other kinds have neither from here.
    pub access: Access,
}

/// The folder a new machine's disk goes in.
fn disk_home(context: &Context, new: &NewMachine, id: &str) -> PathBuf {
    if new.disk_place.is_empty() {
        context.paths.machines.join(id)
    } else {
        Path::new(&new.disk_place).join(id)
    }
}

/// Says why the disk can't go in the folder the user chose.
fn disk_place_problem(new: &NewMachine, id: &str) -> Option<String> {
    let place = Path::new(&new.disk_place);
    if !place.is_absolute() {
        return Some("Give the disk's folder as a full path, from /.".to_owned());
    }
    if !place.is_dir() {
        return Some(format!("{} is not a folder on this PC.", new.disk_place));
    }
    let taken = place.join(id);
    taken.exists().then(|| format!("{} is already there. Choose another folder or name.", taken.display()))
}

/// Says why this new machine can't be made now.
pub fn create_problems(context: &Context, new: &NewMachine, machine: &Machine) -> Result<Vec<String>> {
    problems(context, new, machine, Driver::Needed)
}

/// Refuses a new machine for anything but its card's driver not being there. Unpacking a driver
/// takes a while and takes the place of the one before, so a caller about to unpack one asks this
/// first, and a machine that would be refused anyway leaves the driver as it was.
pub fn refuse_before_its_driver(context: &Context, new: &NewMachine) -> Result<()> {
    let machine = planned(context, new);
    match problems(context, new, &machine, Driver::StillToCome)?.into_iter().next() {
        Some(problem) => Err(Failure(problem)),
        None => Ok(()),
    }
}

/// Whether a new machine's driver has to be there already.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Driver {
    Needed,
    StillToCome,
}

fn problems(context: &Context, new: &NewMachine, machine: &Machine, driver: Driver) -> Result<Vec<String>> {
    let mut found = machine.problems(crate::settings::max_vram_gib_for(context, machine));
    found.extend(account::password_problem(&new.password));
    let disk_gib = new.disk_gib;
    let least = if machine.kind == Kind::Windows { MIN_WINDOWS_DISK_GIB } else { MIN_PLAIN_DISK_GIB };
    if !(least..=MAX_DISK_GIB).contains(&disk_gib) {
        found.push(format!("The disk must be between {least} and {MAX_DISK_GIB} GiB."));
    }
    if !Path::new(&machine.iso).is_file() {
        found.push("Choose an ISO first.".to_owned());
    }
    // What counts is what it will boot with after the install, and Windows needs more then.
    let limit =
        if machine.kind == Kind::Windows { host_ram_limit(context)? } else { plain_ram_limit(context) };
    if u64::from(machine.ram_gib) > limit {
        found.push(format!(
            "This PC has room for {limit} GiB right now. Give the machine that much, or stop another VM."
        ));
    }
    let firmware = &context.paths.firmware;
    if !machine.vars.is_empty()
        && !(if machine.tpm { &firmware.vars_secure } else { &firmware.vars }).exists()
    {
        found.push(NO_FIRMWARE.to_owned());
    }
    fs::create_dir_all(&context.paths.machines)?;
    if machine.kind == Kind::Windows && !gpu_ready(context) {
        found.push(NO_GPU_PART.to_owned());
    }
    let elsewhere = !new.disk_place.is_empty();
    let place_problem = if elsewhere { disk_place_problem(new, &machine.id) } else { None };
    let place_is_fine = place_problem.is_none();
    found.extend(place_problem);
    if machine.kind == Kind::Windows {
        let place = if elsewhere { Path::new(&new.disk_place) } else { &context.paths.machines };
        if place_is_fine && let Some(short) = install_room_problem(context, place)? {
            found.push(short);
        }
        if driver == Driver::Needed
            && let Err(missing) = guest_driver(context, machine)
        {
            found.push(missing.to_owned());
        }
        found.extend(access_problem(context, &new.access).map(str::to_owned));
    }
    Ok(found)
}

/// Says so when the drive this folder is on has too little room for a Windows install.
pub fn install_room_problem(context: &Context, folder: &Path) -> Result<Option<String>> {
    let room = free_gib(folder)?;
    let needed = context.install_room_gib();
    let short = room < needed as f64;
    Ok(short.then(|| format!("An install needs {needed} GiB free here, and there is {room:.0} GiB.")))
}

/// Makes the machine's disk, empty and in the format its backend takes, with new firmware settings and no
/// TPM. What was there before goes only once the new disk is whole, and not while a VM has it.
pub fn make_disk(context: &Context, machine: &Machine, gib: u32) -> Result<()> {
    // One reached through a link is made where the link leads.
    let disk = file_of(Path::new(&machine.disk)).unwrap_or_else(|_| PathBuf::from(&machine.disk));
    let format = DiskFormat::of_main(machine);
    let held = match format {
        DiskFormat::Raw => hold(&disk).map(Some).map_err(|why| why.failure(&disk, DISK_IN_USE)),
        DiskFormat::Qcow2 => disk_in_use(&machine.disk, format, DISK_IN_USE).map_or_else(|| Ok(None), Err),
    };
    let _held = held?;
    own_files::replace(context, machine, &disk, |new| make_empty(new, format, u64::from(gib) * GIB))
        .map_err(|failure| Failure(format!("The disk could not be made: {}", failure.0)))?;
    let firmware = &context.paths.firmware;
    if !machine.vars.is_empty() {
        let template = if machine.tpm { &firmware.vars_secure } else { &firmware.vars };
        let write = |new: &Path| make_settings(template, new, format == DiskFormat::Raw);
        own_files::replace(context, machine, Path::new(&machine.vars), write)?;
    }
    let _ = fs::remove_dir_all(machine.tpm_folder(context));
    Ok(())
}

/// The machine a new one would be saved as. Nothing is made yet.
fn planned(context: &Context, new: &NewMachine) -> Machine {
    let id = new_id(context, &new.name);
    let folder = context.paths.machines.join(&id);
    let disk_folder = disk_home(context, new, &id);
    let disk = disk_folder.join(DISK_FILE);
    let firmware = folder.join(FIRMWARE_FILE);
    let windows = new.kind == Kind::Windows;
    let installs = windows || new.kind == Kind::Linux;
    // Ubuntu's firmware is in QEMU, so it has no settings file.
    let firmware =
        if new.kind == Kind::Linux { String::new() } else { firmware.to_string_lossy().into_owned() };
    let amd_gpu = new.amd_gpu.clone().unwrap_or_else(|| crate::linux::amd::default_linux_gpu(context));
    Machine {
        refresh_hz: new
            .refresh_hz
            .filter(|hz| (MIN_REFRESH_HZ..=MAX_REFRESH_HZ).contains(hz))
            .unwrap_or_else(|| Machine::new("", "", "", "").refresh_hz),
        cores: new.cores,
        ram_gib: new.ram_gib,
        kind: new.kind,
        iso: new.iso.clone(),
        installing: installs,
        tpm: windows || new.windows_disc,
        // The install's own Windows has NVMe's driver. What a plain machine boots may not.
        nvme: windows,
        mac: unused_mac(context),
        gpu_maker: new.gpu_maker.and_then(|maker| maker.recorded_for(&amd_gpu)).filter(|_| windows),
        amd_gpu,
        user: if installs { new.user.trim().to_owned() } else { String::new() },
        disk_folder: if new.disk_place.is_empty() {
            String::new()
        } else {
            disk_folder.to_string_lossy().into_owned()
        },
        vcache_pin: crate::host::pins_to_vcache_by_default(&context.cpus, new.cores, pinned_cores(context)),
        ..Machine::new(&id, new.name.trim(), &disk.to_string_lossy(), &firmware)
    }
}

/// The cores of the machines pinned to the V-Cache cores.
fn pinned_cores(context: &Context) -> u32 {
    load_all(context).0.iter().filter(|machine| machine.fixed_pin()).map(|machine| machine.cores).sum()
}

/// Makes a machine's folder, disk and firmware file. Installing Windows is a task of its own.
pub fn create(context: &Context, new: &NewMachine) -> Result<Machine> {
    create_with(context, new, &Extras::default())
}

/// What a machine can be made with besides what a [`NewMachine`] says: what a recipe asked of it, and
/// lean Windows.
#[derive(Debug, Clone, Default)]
pub struct Extras {
    /// The explicit Windows Server choice for this install, including when a recipe was picked.
    pub windows_server: Option<crate::iso::WindowsServerImage>,
    /// The most video memory it may use, in GiB. 0 is no cap.
    pub vram_gib: u32,
    /// The recipe it is made for. Its steps run after the install.
    pub recipe: Option<crate::recipe::Chosen>,
    /// Made as lean Windows, which only a Windows machine can be.
    pub lean: bool,
    /// Folders Defender's real-time scanning leaves out, which the user turned on. Windows only.
    pub scan_exclusions: Vec<String>,
    /// What runs it. None is QEMU, unless `GUESTHOUSE_VMM_BACKEND` says that this program's machines are
    /// the native backend's. Windows is installed on QEMU whatever this says, and moves at the install's end.
    pub backend: Option<VmmBackend>,
}

impl Extras {
    /// Refuses a kind of machine that can't be made for what is to run it.
    pub fn check_backend(&self, kind: Kind) -> Result<()> {
        if self.is_native() { crate::native_limits::check_new(kind) } else { Ok(()) }
    }

    fn is_native(&self) -> bool {
        self.backend.or_else(VmmBackend::from_env) == Some(VmmBackend::Native)
    }
}

/// The new machine on the native backend, with the raw disk it takes. The settings say so, as a start from
/// another program goes by them.
fn on_native(machine: Machine) -> Machine {
    let disk = Path::new(&machine.disk).with_file_name(RAW_DISK_FILE).to_string_lossy().into_owned();
    Machine { vmm_backend: VmmBackend::Native, disk, ..machine }
}

/// [`create`] for a machine that has a recipe. The cap is held to the same limit a setting is, and what
/// the recipe is goes in the machine's folder.
pub fn create_with(context: &Context, new: &NewMachine, extras: &Extras) -> Result<Machine> {
    if let Some(chosen) = &extras.recipe
        && chosen.recipe.kind() != new.kind
    {
        let name = &chosen.recipe.name;
        return Err(Failure(format!(
            "The recipe {name} is for {}, and this machine is not.",
            chosen.recipe.guest.name()
        )));
    }
    if extras.lean && new.kind != Kind::Windows {
        return Err(Failure::new("Only a Windows machine can be made lean."));
    }
    if !extras.scan_exclusions.is_empty() && new.kind != Kind::Windows {
        return Err(Failure::new("Only a Windows machine has Defender to leave folders out of scanning."));
    }
    if let Some(problem) = crate::scan_exclusions::list_problem(&extras.scan_exclusions) {
        return Err(Failure(problem));
    }
    extras.check_backend(new.kind)?;
    let machine = Machine {
        vram_gib: extras.vram_gib,
        windows_server: extras.windows_server.clone(),
        ..planned(context, new)
    };
    if extras.is_native() {
        crate::native_limits::check_native(context, &machine)?;
    }
    let native_now = extras.is_native() && new.kind != Kind::Windows;
    let machine = if native_now { on_native(machine) } else { machine };
    let folder = context.paths.machines.join(&machine.id);
    if let Some(problem) = create_problems(context, new, &machine)?.into_iter().next() {
        return Err(Failure(problem));
    }
    crate::card_choice::learn_machines_card(context, &machine);
    machine.save(context)?;
    if let Err(failure) = make_disk_folder(&machine) {
        let _ = fs::remove_dir_all(&folder);
        return Err(failure);
    }
    let made = make_files(context, new, &machine, extras);
    if made.is_err() {
        let _ = remove_disk_folder(&machine);
        let _ = fs::remove_dir_all(&folder);
    }
    made.map(|()| machine)
}

/// The disk's own folder on another drive, if it has one. It must be new, so that nothing that was
/// there before is ever taken for the machine's.
fn make_disk_folder(machine: &Machine) -> Result<()> {
    if machine.disk_folder.is_empty() {
        return Ok(());
    }
    fs::create_dir(&machine.disk_folder).map_err(|error| {
        Failure(format!("The disk's folder {} could not be made: {error}", machine.disk_folder))
    })
}

/// The password, the choices of Remote Desktop, SSH, lean Windows and the native backend, the recipe if
/// there is one, and the disk.
fn make_files(context: &Context, new: &NewMachine, machine: &Machine, extras: &Extras) -> Result<()> {
    if installs_itself(machine) && !new.password.is_empty() {
        store_password(&machine.password_file(context), &new.password)?;
    }
    if machine.kind == Kind::Windows {
        write_access(context, machine, &new.access)?;
        crate::lean::write_lean(context, machine, extras.lean)?;
        if extras.is_native() {
            crate::made_for_native::keep(context, machine)?;
        }
        crate::scan_exclusions::write_exclusions(context, machine, &extras.scan_exclusions)?;
    }
    if let Some(chosen) = &extras.recipe {
        crate::recipe::write_chosen(context, machine, chosen)?;
    }
    make_disk(context, machine, new.disk_gib)
}

fn installs_itself(machine: &Machine) -> bool {
    matches!(machine.kind, Kind::Windows | Kind::Linux)
}

/// Takes the disk and the folder made for it on another drive. Anything else that was put in the
/// folder since isn't for here to remove, and then the folder stays.
fn remove_disk_folder(machine: &Machine) -> Result<()> {
    if machine.disk_folder.is_empty() {
        return Ok(());
    }
    if Path::new(&machine.disk).exists() {
        fs::remove_file(&machine.disk)?;
    }
    let _ = fs::remove_dir(&machine.disk_folder);
    Ok(())
}

/// The password the user chose, where the install will look for one and keep it: a file only this
/// user can read, the same as the random one it would otherwise make.
fn store_password(file: &Path, password: &str) -> Result<()> {
    if let Some(folder) = file.parent() {
        fs::create_dir_all(folder)?;
    }
    let mut new = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file)?;
    writeln!(new, "{password}")?;
    Ok(())
}

/// The folders a delete empties, as a question about it names them.
pub fn folders_text(context: &Context, machine: &Machine) -> String {
    let folder = machine.folder(context).display().to_string();
    if machine.disk_folder.is_empty() { folder } else { format!("{folder} and {}", machine.disk_folder) }
}

/// The machine's extra disks that stay when it is deleted (`owned`) or only its entry goes, as far as they are
/// there: those outside its folder. The user may have put them there, or another machine may have them. The
/// ones it had before a switch of its backend are among them.
fn extra_disks_that_stay(context: &Context, machine: &Machine, owned: bool) -> Vec<String> {
    let folder = machine.folder(context);
    let paths = machine.extra_disks.iter().map(|disk| &disk.path);
    paths
        .filter(|path| !(owned && is_inside(path, &folder)) && Path::new(path).exists())
        .cloned()
        .chain(crate::old_disk::elsewhere(context, machine))
        .collect()
}

/// Which files stay, for the question before a machine goes. Empty if none do.
pub fn will_stay_text(context: &Context, machine: &Machine, owned: bool) -> String {
    match &extra_disks_that_stay(context, machine, owned)[..] {
        [] => String::new(),
        [only] => format!("Its extra disk stays: {only}"),
        more => format!("Its extra disks stay: {}", more.join(", ")),
    }
}

/// Which files of a machine that has gone are still there. Nobody else would ever say, as nothing in the app
/// names them any more.
pub fn left_behind(context: &Context, machine: &Machine) -> Option<String> {
    let found = extra_disks_that_stay(context, machine, false);
    let (disks, them) = if found.len() == 1 { ("an extra disk", "it") } else { ("extra disks", "them") };
    let name = &machine.name;
    (!found.is_empty()).then(|| {
        format!(
            "{name} is gone, and {disks} of it stayed: {}. Delete {them} yourself if you don't need {them}.",
            found.join(", ")
        )
    })
}

/// Deletes the machine's folder, with its disk, and the disk's own folder if it was made one on
/// another drive. Any other disk outside the folder is never touched, and such a machine can only
/// lose its entry. With any other file in the folder that may be a disk, nothing is deleted.
pub fn delete(context: &Context, machine: &Machine) -> Result<()> {
    if let Some(problem) = removal_problem(context, machine) {
        return Err(problem);
    }
    if !machine.owns_files(context) {
        return Err(Failure::new(
            "This machine's disk is not in its folder, so only its entry can be removed.",
        ));
    }
    let folder = machine.folder(context);
    let linked = folder.is_symlink();
    let real_parent = fs::canonicalize(&folder).ok().and_then(|real| Some(real.parent()?.to_owned()));
    if linked || real_parent != fs::canonicalize(&context.paths.machines).ok() {
        return Err(Failure::new("This machine's folder is not where it should be, so it was left alone."));
    }
    // What a crash left of Guesthouse's own work is as large as a disk too.
    own_files::remove_unfinished(context, machine)?;
    let others = disk_users::others_in_folder(context, machine);
    if !others.is_empty() {
        return Err(Failure(format!(
            "Nothing was deleted, as the machine's folder has other files in it: {}. Move away what you want to \
             keep, and delete the rest.",
            others.iter().map(|disk| disk.display().to_string()).collect::<Vec<_>>().join(", ")
        )));
    }
    disk_users::check_folder(context, &folder, But::Machine(machine))?;
    disk_users::check_file(context, Path::new(&machine.disk), But::Machine(machine))?;
    let _held = hold_disks_to_delete(context, machine)?;
    remove_disk_folder(machine)?;
    // A disk beside its own may be one the user put there or another machine has, whoever made the folder.
    let stay = extra_disks_that_stay(context, machine, true);
    fs::remove_dir_all(folder)?;
    for disk in stay {
        let _ = write_log(context, &format!("{} was deleted, and its disk {disk} was kept", machine.id));
    }
    kept_logs::forget(context, &machine.id);
    crate::usb::alias::forget(context, &machine.id);
    crate::app_windows::launcher::remove_all(context, machine);
    Ok(())
}

/// Forgets a machine whose files live elsewhere. Only its own settings file goes.
pub fn remove_entry(context: &Context, machine: &Machine) -> Result<()> {
    if let Some(problem) = removal_problem(context, machine) {
        return Err(problem);
    }
    if machine.owns_files(context) {
        return Err(Failure::new("This machine's disk is in its folder. Delete the machine instead."));
    }
    if list_snapshots(context, machine).iter().any(|snapshot| !snapshot.automatic) {
        return Err(Failure::new(if DiskFormat::of_main(machine) == DiskFormat::Raw {
            "Delete its snapshots first. They go with the entry, and only the disk stays."
        } else {
            "Delete its snapshots first. They are inside the disk, which stays."
        }));
    }
    if let Some(old) = crate::old_disk::old_disk(context, machine) {
        let kept = &old.kept.disk;
        return Err(Failure(format!(
            "{kept} is still kept from before the last switch of its backend. Have the machine forget it first: \
             guesthouse-vm old-disk {} forget.",
            machine.id
        )));
    }
    let folder = machine.folder(context);
    let snapshots = snapshots_folder(context, machine);
    // An extra disk in the folder is one of those that stay, as the question said, and so is any other.
    let extra_inside = machine.extra_disks.iter().any(|disk| is_inside(&disk.path, &folder));
    let others = extra_inside || !disk_users::others_in_folder(context, machine).is_empty();
    let whole = !machine.disk_folder.is_empty() && !others;
    let goes = if whole { &folder } else { &snapshots };
    disk_users::check_folder(context, goes, But::Machine(machine))?;
    // The folder goes whole where the disk had one of its own, with any other disk in it.
    let hold = || match machine.disk_folder.is_empty() {
        true => Ok(Vec::new()),
        false => hold_disks_to_delete(context, machine),
    };
    // Only asked here, as each snapshot is held while it is deleted.
    drop(hold()?);
    // The ones Guesthouse took by itself are not the user's to delete, so they go with the entry.
    crate::auto_snapshot::delete_all(context, machine)?;
    let _held = hold()?;
    if !others {
        let _ = fs::remove_dir_all(snapshots);
    }
    crate::system_drive::forget_drives(context, machine);
    kept_logs::forget(context, &machine.id);
    crate::usb::alias::forget(context, &machine.id);
    let thumbnail = machine.thumbnail(context);
    for path in [with_suffix(&thumbnail, ".new"), thumbnail] {
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    if whole {
        // Its disk was on another drive that's gone or was emptied. What's left here is all the
        // app's own, and useless without the disk.
        fs::remove_dir_all(folder)?;
        crate::app_windows::launcher::remove_all(context, machine);
        return Ok(());
    }
    fs::remove_file(folder.join("machine.json"))?;
    crate::app_windows::launcher::remove_all(context, machine);
    // Anything else in there isn't for here to remove, and then the folder stays.
    let _ = fs::remove_dir(&folder);
    if machine.id == EXISTING_ID {
        File::create(context.paths.machines.join(REMOVED_MARK))?;
    }
    Ok(())
}

/// A Mac's installer is a disk, which can't leave a running VM: it's gone from the next start. The
/// machine's own copy goes with it, as Apple's download is kept for the next Mac.
fn take_out_installer(context: &Context, machine: &mut Machine) -> Result<()> {
    let installer = std::mem::take(&mut machine.iso);
    machine.save(context)?;
    if Path::new(&installer).starts_with(machine.folder(context)) {
        let _ = fs::remove_file(installer);
    }
    Ok(())
}

/// Takes the ISO out, at once if the VM is running, so that it boots from its disk.
pub fn eject(context: &Context, machine: &mut Machine) -> Result<()> {
    if machine.macos() {
        return take_out_installer(context, machine);
    }
    if status(context, machine).state == State::Running {
        vm_in_slot(context, slot_of(context, machine))
            .change_disc(None, true)
            .map_err(|_| Failure::new("QEMU would not eject the ISO."))?;
    }
    machine.iso.clear();
    machine.save(context)
}

/// Only for this user, as it shows what was on the guest's screen.
pub fn save_thumbnail(context: &Context, machine: &Machine, png: &[u8]) -> Result<()> {
    const PRIVATE: u32 = 0o600;
    let path = machine.thumbnail(context);
    let new = with_suffix(&path, ".new");
    let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(PRIVATE).open(&new)?;
    file.set_permissions(fs::Permissions::from_mode(PRIVATE))?;
    file.write_all(png)?;
    fs::rename(new, path)?;
    Ok(())
}

#[cfg(test)]
mod tests;
