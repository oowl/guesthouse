//! The words typed after `guesthouse-vm`, by hand like the other programs here.

use super::backend::OldDiskChange;
use super::{Problem, USAGE};
use crate::host::HostUse;
use std::fmt;

const NO_WAIT: &str = "--no-wait";
const YES: &str = "--yes";
const NAME: &str = "--name";
const THROWAWAY: &str = "--throwaway";
const DELETE_WHEN_STOPPED: &str = "--delete-when-stopped";
/// The options of `new` that take a value.
const NEW_OPTIONS: [&str; 18] = [
    "--iso",
    "--windows-server-index",
    "--kind",
    "--disk",
    "--disk-folder",
    "--cores",
    "--ram",
    "--user",
    "--amd-card",
    "--amd-driver",
    "--intel-driver",
    "--remote-desktop",
    "--ssh",
    "--set-up-for",
    "--lean",
    "--skip-scanning",
    "--play",
    "--backend",
];
const SETUP_OPTIONS: [&str; 2] = ["--driver", "--card"];
const SHA256: &str = "--sha256";
const DISK_FOLDER: &str = "--folder";
const DELETE: &str = "--delete";
const MINUTES: &str = "--minutes";
const JSON: &str = "--json";
const START_MENU: &str = "--start-menu";

/// What `new` was told. Whatever it wasn't told, the New Machine dialog's choice stands.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct NewOptions<'a> {
    pub iso: Option<&'a str>,
    pub windows_server_index: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub disk: Option<&'a str>,
    pub disk_folder: Option<&'a str>,
    pub cores: Option<&'a str>,
    pub ram: Option<&'a str>,
    pub user: Option<&'a str>,
    pub amd_card: Option<&'a str>,
    /// AMD's installer, which the dialog asks for when the card is AMD's and has no driver yet.
    pub amd_driver: Option<&'a str>,
    /// Intel's installer, which the dialog asks for when the card is Intel's.
    pub intel_driver: Option<&'a str>,
    /// On or off, for a Windows machine.
    pub remote_desktop: Option<&'a str>,
    pub ssh: Option<&'a str>,
    /// A recipe, by its key, its file's name or its name.
    pub set_up_for: Option<&'a str>,
    /// On or off, for a Windows machine. Off unless the recipe turns it on.
    pub lean: Option<&'a str>,
    /// Play services through microG, for an Android machine.
    pub play: Option<&'a str>,
    /// On or off: whether Defender leaves out the folders the recipe names. Always off unless said.
    pub skip_scanning: Option<&'a str>,
    /// What runs it, native or qemu, which the machine's disk is made for.
    pub backend: Option<&'a str>,
    /// Goes ahead with a recipe of the user's own, whose steps `new` shows first.
    pub yes: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Forwarding<'a> {
    Add { protocol: &'a str, host: &'a str, guest: &'a str },
    Remove { protocol: &'a str, host: &'a str, guest: &'a str },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DiskChange<'a> {
    List,
    Add { gib: &'a str, folder: Option<&'a str> },
    Attach { path: &'a str },
    Grow { path: &'a str, gib: &'a str },
    Remove { path: &'a str, delete: bool },
}

/// `plugins`: what is on this PC's shelf, and a plugin on a machine. `plugin` is a plugin's id. `yes`
/// on Enable is the SHA-256 of the plugin's folder the user said yes to, which `--yes` goes with.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PluginsChange<'a> {
    List { machine: Option<&'a str>, json: bool },
    Install { folder: &'a str },
    Enable { machine: &'a str, plugin: &'a str, yes: Option<&'a str> },
    Disable { machine: &'a str, plugin: &'a str },
    Set { machine: &'a str, plugin: &'a str, key: &'a str, value: &'a str },
    Remove { plugin: &'a str, yes: bool },
    Logs { machine: &'a str, plugin: &'a str },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Command<'a> {
    Help,
    List {
        json: bool,
    },
    Share,
    /// What this PC is for, or none to ask.
    HostRam(Option<&'a str>),
    McpScreen(&'a str),
    McpPair {
        machine: &'a str,
        seconds: Option<u64>,
    },
    Status(&'a str),
    Show(&'a str),
    Start {
        name: &'a str,
        wait: bool,
    },
    Install {
        name: &'a str,
        wait: bool,
    },
    Recipes,
    RunRecipe {
        name: &'a str,
        wait: bool,
    },
    Lean {
        name: &'a str,
        wait: bool,
    },
    ScanAll {
        name: &'a str,
        wait: bool,
    },
    Stop(&'a str),
    /// Only where pause is turned on: see `crate::pause`.
    Pause(&'a str),
    Continue(&'a str),
    RefreshClean(&'a str),
    Off(&'a str),
    Log(&'a str),
    Standalone(&'a str),
    Idle {
        name: &'a str,
        minutes: Option<&'a str>,
    },
    /// The cells of a running Windows guest's app windows. `json` is the helper's own layout, not lines.
    Windows {
        name: &'a str,
        json: bool,
    },
    /// Starts a program of the guest, by its path in the guest.
    App {
        name: &'a str,
        program: &'a str,
        start_menu: bool,
    },
    /// The Start menu's programs of a running Windows guest.
    Plugins(PluginsChange<'a>),
    Apps(&'a str),
    /// The launcher entries of a machine. `program` is what `add` and `remove` are given.
    Launcher {
        name: &'a str,
        action: &'a str,
        program: Option<&'a str>,
    },
    New {
        name: &'a str,
        options: Box<NewOptions<'a>>,
    },
    Set {
        name: &'a str,
        key: &'a str,
        value: &'a str,
    },
    Forward {
        name: &'a str,
        change: Forwarding<'a>,
    },
    Disk {
        name: &'a str,
        change: DiskChange<'a>,
    },
    Setup {
        driver: Option<&'a str>,
        card: Option<&'a str>,
    },
    Remove {
        name: &'a str,
        yes: bool,
    },
    Snapshots(&'a str),
    /// Back to the named snapshot, or with none to the one taken before a start that failed.
    GoBack {
        name: &'a str,
        snapshot: Option<&'a str>,
        yes: bool,
    },
    TakeSnapshot {
        name: &'a str,
        snapshot: &'a str,
    },
    DeleteSnapshot {
        name: &'a str,
        snapshot: &'a str,
        yes: bool,
    },
    /// What a machine keeps from before its last change of backend.
    OldDisk {
        name: &'a str,
        change: OldDiskChange,
        yes: bool,
    },
    Duplicate {
        name: &'a str,
        copy: Option<&'a str>,
        throwaway: bool,
        delete: bool,
        wait: bool,
    },
    Export {
        name: &'a str,
        file: &'a str,
        wait: bool,
    },
    Import {
        file: &'a str,
        name: Option<&'a str>,
    },
}

pub(super) fn mistake(why: impl fmt::Display) -> Problem {
    Problem::Usage(format!("guesthouse-vm: {why}\n\n{USAGE}"))
}

/// The words that aren't options, and the options with what they were given.
struct Split<'a> {
    words: Vec<&'a str>,
    values: Vec<(&'a str, &'a str)>,
    switches: Vec<&'a str>,
}

impl<'a> Split<'a> {
    fn new(
        command: &str,
        rest: &'a [String],
        valued: &[&str],
        switches: &[&str],
    ) -> std::result::Result<Self, Problem> {
        let mut split = Self { words: Vec::new(), values: Vec::new(), switches: Vec::new() };
        let mut rest = rest.iter().map(String::as_str);
        while let Some(word) = rest.next() {
            if valued.contains(&word) {
                let value = rest.next().ok_or_else(|| mistake(format!("{word} needs a value.")))?;
                split.values.push((word, value));
            } else if switches.contains(&word) {
                split.switches.push(word);
            } else if word.starts_with("--") {
                return Err(mistake(format!("{command} has no option {word}.")));
            } else {
                split.words.push(word);
            }
        }
        Ok(split)
    }

    fn value(&self, option: &str) -> Option<&'a str> {
        self.values.iter().find(|(name, _)| *name == option).map(|(_, value)| *value)
    }

    fn has(&self, switch: &str) -> bool {
        self.switches.contains(&switch)
    }

    /// Exactly `count` words, or says what is missing or too much.
    fn exactly(&self, command: &str, what: &str, count: usize) -> std::result::Result<&[&'a str], Problem> {
        match self.words.len() {
            found if found == count => Ok(&self.words),
            found if found < count => Err(mistake(format!("{command} needs {what}."))),
            _ if count == 0 => Err(mistake(format!("{command} takes no words, only options."))),
            _ => Err(mistake(format!("{command} takes only {what}."))),
        }
    }
}

pub(super) fn parse(arguments: &[String]) -> std::result::Result<Command<'_>, Problem> {
    let Some((command, rest)) = arguments.split_first() else { return Err(Problem::Usage(USAGE.to_owned())) };
    let command = command.as_str();
    let machine = "a machine";
    match command {
        "help" | "-h" | "--help" => Ok(Command::Help),
        "list" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            split.exactly(command, "", 0)?;
            Ok(Command::List { json: split.has(JSON) })
        }
        "share" => {
            Split::new(command, rest, &[], &[])?.exactly(command, "", 0)?;
            Ok(Command::Share)
        }
        "host-ram" => {
            let split = Split::new(command, rest, &[], &[])?;
            match split.words.as_slice() {
                [] => Ok(Command::HostRam(None)),
                [word] if HostUse::from_word(word).is_some() => Ok(Command::HostRam(Some(word))),
                _ => {
                    Err(mistake(format!("{command} takes desktop or server, or nothing to say which it is.")))
                }
            }
        }
        "mcp-screen" => {
            let split = Split::new(command, rest, &[], &[])?;
            Ok(Command::McpScreen(split.exactly(command, machine, 1)?[0]))
        }
        "mcp-pair" => {
            let split = Split::new(command, rest, &[], &[])?;
            let seconds =
                |word: &str| word.parse().map_err(|_| mistake(format!("{word} is not a number of seconds.")));
            match split.words.as_slice() {
                [machine] => Ok(Command::McpPair { machine, seconds: None }),
                [machine, word] => Ok(Command::McpPair { machine, seconds: Some(seconds(word)?) }),
                _ => Err(mistake(format!(
                    "{command} needs {machine}, and takes the seconds pairing stays open."
                ))),
            }
        }
        "status" | "show" | "stop" | "off" | "log" | "command" | "refresh-clean" | "pause" | "continue" => {
            let split = Split::new(command, rest, &[], &[])?;
            let name = split.exactly(command, machine, 1)?[0];
            Ok(match command {
                "status" => Command::Status(name),
                "show" => Command::Show(name),
                "stop" => Command::Stop(name),
                "pause" => Command::Pause(name),
                "continue" => Command::Continue(name),
                "off" => Command::Off(name),
                "command" => Command::Standalone(name),
                "refresh-clean" => Command::RefreshClean(name),
                _ => Command::Log(name),
            })
        }
        "recipes" => {
            Split::new(command, rest, &[], &[])?.exactly(command, "", 0)?;
            Ok(Command::Recipes)
        }
        "recipe" | "lean" | "scan-all" => {
            let split = Split::new(command, rest, &[], &[NO_WAIT])?;
            let (name, wait) = (split.exactly(command, machine, 1)?[0], !split.has(NO_WAIT));
            Ok(match command {
                "recipe" => Command::RunRecipe { name, wait },
                "lean" => Command::Lean { name, wait },
                _ => Command::ScanAll { name, wait },
            })
        }
        "idle" => {
            let split = Split::new(command, rest, &[MINUTES], &[])?;
            Ok(Command::Idle { name: split.exactly(command, machine, 1)?[0], minutes: split.value(MINUTES) })
        }
        "windows" => {
            let split = Split::new(command, rest, &[], &[JSON])?;
            Ok(Command::Windows { name: split.exactly(command, machine, 1)?[0], json: split.has(JSON) })
        }
        "app" => {
            let split = Split::new(command, rest, &[], &[START_MENU])?;
            let [name, program] = split.exactly(command, "a machine and a program", 2)? else {
                unreachable!("exactly two words")
            };
            Ok(Command::App { name, program, start_menu: split.has(START_MENU) })
        }
        "apps" => {
            let split = Split::new(command, rest, &[], &[])?;
            Ok(Command::Apps(split.exactly(command, machine, 1)?[0]))
        }
        "launcher" => {
            let split = Split::new(command, rest, &[], &[])?;
            let words = &split.words;
            let (name, action) = match words[..] {
                [name, action] | [name, action, _] => (name, action),
                _ => return Err(mistake("launcher needs a machine and list, add or remove.")),
            };
            match (action, words.get(2).copied()) {
                ("list", None) => Ok(Command::Launcher { name, action, program: None }),
                ("list", Some(_)) => Err(mistake("launcher list takes no program.")),
                ("add" | "remove", Some(program)) => {
                    Ok(Command::Launcher { name, action, program: Some(program) })
                }
                ("add" | "remove", None) => Err(mistake(format!("launcher {action} needs a program."))),
                (other, _) => {
                    Err(mistake(format!("launcher has no action {other}. It has list, add and remove.")))
                }
            }
        }
        "start" | "install" => {
            let split = Split::new(command, rest, &[], &[NO_WAIT])?;
            let (name, wait) = (split.exactly(command, machine, 1)?[0], !split.has(NO_WAIT));
            Ok(if command == "start" {
                Command::Start { name, wait }
            } else {
                Command::Install { name, wait }
            })
        }
        "snapshots" => {
            let split = Split::new(command, rest, &[], &[])?;
            Ok(Command::Snapshots(split.exactly(command, machine, 1)?[0]))
        }
        "go-back" => {
            let split = Split::new(command, rest, &[], &[YES])?;
            let words = match split.words.len() {
                2 => &split.words[..],
                _ => split.exactly(command, machine, 1)?,
            };
            Ok(Command::GoBack { name: words[0], snapshot: words.get(1).copied(), yes: split.has(YES) })
        }
        "take-snapshot" => {
            let split = Split::new(command, rest, &[], &[])?;
            let [name, snapshot] = split.exactly(command, "a machine and a name", 2)? else {
                unreachable!("exactly two words")
            };
            Ok(Command::TakeSnapshot { name, snapshot })
        }
        "delete-snapshot" => {
            let split = Split::new(command, rest, &[], &[YES])?;
            let [name, snapshot] = split.exactly(command, "a machine and a snapshot", 2)? else {
                unreachable!("exactly two words")
            };
            Ok(Command::DeleteSnapshot { name, snapshot, yes: split.has(YES) })
        }
        "old-disk" => {
            let split = Split::new(command, rest, &[], &[YES])?;
            let (name, change) = match *split.words.as_slice() {
                [name] => (name, OldDiskChange::Show),
                [name, "go-back"] => (name, OldDiskChange::GoBack),
                [name, "forget"] => (name, OldDiskChange::Forget),
                _ => return Err(mistake("old-disk needs a machine, and takes go-back or forget.")),
            };
            Ok(Command::OldDisk { name, change, yes: split.has(YES) })
        }
        "remove" => {
            let split = Split::new(command, rest, &[], &[YES])?;
            Ok(Command::Remove { name: split.exactly(command, machine, 1)?[0], yes: split.has(YES) })
        }
        "export" => {
            let split = Split::new(command, rest, &[], &[NO_WAIT])?;
            let [name, file] = split.exactly(command, "a machine and a file", 2)? else {
                unreachable!("exactly two words")
            };
            Ok(Command::Export { name, file, wait: !split.has(NO_WAIT) })
        }
        "import" => {
            let split = Split::new(command, rest, &[NAME], &[])?;
            Ok(Command::Import { file: split.exactly(command, "a file", 1)?[0], name: split.value(NAME) })
        }
        "duplicate" => {
            let split = Split::new(command, rest, &[NAME], &[NO_WAIT, THROWAWAY, DELETE_WHEN_STOPPED])?;
            let name = split.exactly(command, machine, 1)?[0];
            let (copy, throwaway, wait) = (split.value(NAME), split.has(THROWAWAY), !split.has(NO_WAIT));
            let delete = split.has(DELETE_WHEN_STOPPED);
            if delete && !throwaway {
                return Err(mistake("--delete-when-stopped is for a --throwaway copy."));
            }
            Ok(Command::Duplicate { name, copy, throwaway, delete, wait })
        }
        "new" => {
            let split = Split::new(command, rest, &NEW_OPTIONS, &[YES])?;
            let windows_server_index = split.value("--windows-server-index");
            if windows_server_index.is_some() {
                for option in ["--windows-server-index", "--iso", "--kind"] {
                    if split.values.iter().filter(|(key, _)| *key == option).count() > 1 {
                        return Err(mistake(format!("Give {option} only once.")));
                    }
                }
            }
            let name = split.exactly(command, "a name for the machine", 1)?[0];
            let options = NewOptions {
                iso: split.value("--iso"),
                windows_server_index,
                kind: split.value("--kind"),
                disk: split.value("--disk"),
                disk_folder: split.value("--disk-folder"),
                cores: split.value("--cores"),
                ram: split.value("--ram"),
                user: split.value("--user"),
                amd_card: split.value("--amd-card"),
                amd_driver: split.value("--amd-driver"),
                intel_driver: split.value("--intel-driver"),
                remote_desktop: split.value("--remote-desktop"),
                ssh: split.value("--ssh"),
                set_up_for: split.value("--set-up-for"),
                lean: split.value("--lean"),
                skip_scanning: split.value("--skip-scanning"),
                play: split.value("--play"),
                backend: split.value("--backend"),
                yes: split.has(YES),
            };
            Ok(Command::New { name, options: Box::new(options) })
        }
        "set" => {
            let split = Split::new(command, rest, &[], &[])?;
            let [name, key, value] = split.exactly(command, "a machine, a setting and a value", 3)? else {
                unreachable!("exactly three words")
            };
            Ok(Command::Set { name, key, value })
        }
        "forward" => {
            let split = Split::new(command, rest, &[], &[])?;
            let [name, what, protocol, host, guest] =
                split.exactly(command, "a machine, add or remove, a protocol, and two ports", 5)?
            else {
                unreachable!("exactly five words")
            };
            let change = match *what {
                "add" => Forwarding::Add { protocol, host, guest },
                "remove" => Forwarding::Remove { protocol, host, guest },
                other => return Err(mistake(format!("forward is add or remove, not {other}."))),
            };
            Ok(Command::Forward { name, change })
        }
        "plugins" => parse_plugins(rest),
        "disk" => parse_disk(rest),
        "setup" => {
            let split = Split::new(command, rest, &SETUP_OPTIONS, &[])?;
            split.exactly(command, "", 0)?;
            Ok(Command::Setup { driver: split.value("--driver"), card: split.value("--card") })
        }
        other => Err(mistake(format!("there is no command called {other}."))),
    }
}

fn parse_plugins(rest: &[String]) -> std::result::Result<Command<'_>, Problem> {
    let split = Split::new("plugins", rest, &[SHA256], &[JSON, YES])?;
    let (json, yes, sha256) = (split.has(JSON), split.has(YES), split.value(SHA256));
    if yes != sha256.is_some() && split.words.first() == Some(&"enable") {
        return Err(mistake(
            "plugins enable takes --yes with --sha256 HASH, the SHA-256 it said with what the plugin asks for.",
        ));
    }
    if sha256.is_some() && split.words.first() != Some(&"enable") {
        return Err(mistake("plugins has --sha256 only for enable."));
    }
    let change = match *split.words.as_slice() {
        ["list"] if !yes => PluginsChange::List { machine: None, json },
        ["list", machine] if !yes => PluginsChange::List { machine: Some(machine), json },
        ["install", folder] if !json && !yes => PluginsChange::Install { folder },
        ["enable", machine, plugin] if !json => PluginsChange::Enable { machine, plugin, yes: sha256 },
        ["disable", machine, plugin] if !json && !yes => PluginsChange::Disable { machine, plugin },
        ["set", machine, plugin, key, value] if !json && !yes => {
            PluginsChange::Set { machine, plugin, key, value }
        }
        ["remove", plugin] if !json => PluginsChange::Remove { plugin, yes },
        ["logs", machine, plugin] if !json && !yes => PluginsChange::Logs { machine, plugin },
        _ => {
            return Err(mistake(
                "plugins needs list [MACHINE] [--json], install ZIP_OR_FOLDER, enable MACHINE PLUGIN [--yes --sha256 HASH], disable \
                 MACHINE PLUGIN, set MACHINE PLUGIN KEY VALUE, remove PLUGIN [--yes], or logs MACHINE PLUGIN.",
            ));
        }
    };
    Ok(Command::Plugins(change))
}

fn parse_disk(rest: &[String]) -> std::result::Result<Command<'_>, Problem> {
    let split = Split::new("disk", rest, &[DISK_FOLDER], &[DELETE])?;
    let folder = split.value(DISK_FOLDER);
    let delete = split.has(DELETE);
    match split.words.as_slice() {
        [name, "list"] if folder.is_none() && !delete => Ok(Command::Disk { name, change: DiskChange::List }),
        [name, "add", gib] if !delete => Ok(Command::Disk { name, change: DiskChange::Add { gib, folder } }),
        [name, "attach", path] if folder.is_none() && !delete => {
            Ok(Command::Disk { name, change: DiskChange::Attach { path } })
        }
        [name, "grow", path, gib] if folder.is_none() && !delete => {
            Ok(Command::Disk { name, change: DiskChange::Grow { path, gib } })
        }
        [name, "remove", path] if folder.is_none() => {
            Ok(Command::Disk { name, change: DiskChange::Remove { path, delete } })
        }
        _ => Err(mistake(
            "disk needs a machine and list, add GIB [--folder PATH], attach PATH, grow PATH GIB, or remove PATH [--delete].",
        )),
    }
}

#[test]
fn server_selection_requires_one_unambiguous_disc_kind_and_index() {
    let args =
        ["new", "vm", "--iso", "a.iso", "--kind", "windows", "--windows-server-index", "4"].map(String::from);
    let Command::New { options, .. } = parse(&args).unwrap() else { panic!() };
    assert_eq!(options.windows_server_index, Some("4"));
    for (key, value) in [("--windows-server-index", "2"), ("--iso", "b.iso"), ("--kind", "plain")] {
        let mut repeated = args.to_vec();
        repeated.extend([key.to_owned(), value.to_owned()]);
        assert!(parse(&repeated).is_err(), "{key}");
    }
}
