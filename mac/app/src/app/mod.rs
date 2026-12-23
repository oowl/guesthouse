// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Main sequential event loop, machine store refresh, notifications, menu bar, and quit guard.

pub mod activity;
pub mod crash;
pub mod drivers;
mod launch;
pub mod message;
pub mod palette;
mod power;
pub mod screen;
pub mod thumbnails;
pub mod updates;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_core::driver_update;
use guesthouse_core::guest_channel;
use guesthouse_core::install::state::{self as install_state, InstallInfo, Phase as InstallPhase};
use guesthouse_core::protocol::{MachineState, Op, ShareInfo};
use guesthouse_core::security::{self, SecurityStatus};
use guesthouse_core::store::{self, Machine};
use guesthouse_core::telemetry::{self, TelemetrySnapshot};
use guesthouse_core::tools::{self, Places, Tool};
use guesthouse_ui::{AppModel, DialogVm, PathRequest, TabId, UiImage};

use self::drivers::{CachedDriverInfo, DriverChecks};
use self::message::AppMsg;
use self::screen::ScreenManager;
use self::updates::UpdateState;
use crate::actions::{self, AreaState};
use crate::agent::{AgentClient, AgentEvent, AgentPacket};
use crate::args::LaunchOptions;
use crate::shell::prefs::{Prefs, QuitBehavior};
use crate::shell::{MenuBarItem, MetalGpuInfo, QuitChoice, Shell};
use crate::view_model::library::SLOW_BOOT;

#[derive(Debug, Clone)]
pub struct MachineEntry {
    pub machine: Arc<Machine>,
    pub state: String,
    pub reason: Option<String>,
    pub share: Option<ShareInfo>,
    pub install: Option<InstallInfo>,
    pub starting_since: Option<Instant>,
}

impl MachineEntry {
    pub fn is_running(&self) -> bool {
        self.state == "running"
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self.state.as_str(),
            "starting"
                | "running"
                | "paused"
                | "unresponsive"
                | "stopping"
                | "stopping_stalled"
                | "installing"
        )
    }

    pub fn is_installing(&self) -> bool {
        self.state == "installing" || self.install.as_ref().is_some_and(|i| i.state == InstallPhase::Running)
    }

    /// Off, with no install writing to it either: the agent calls it off while files come down.
    pub fn is_off(&self) -> bool {
        !self.is_busy() && !self.is_installing()
    }

    pub fn linux_iso(&self) -> Option<&Path> {
        if self.install.is_some() {
            return None;
        }
        guesthouse_core::create::linux_iso(&self.machine)
    }

    pub fn can_eject_linux_iso(&self) -> bool {
        matches!(self.state.as_str(), "off" | "stopped" | "failed") && self.linux_iso().is_some()
    }

    pub fn serial_console_dir(&self) -> Option<&Path> {
        let launch = self.machine.launch.as_ref()?;
        (self.is_running() && self.install.is_none() && launch.manual_linux)
            .then_some(launch.run_dir.as_path())
    }
}

pub struct App {
    pub support_dir: PathBuf,
    pub custom_support_dir: bool,
    pub shell: Arc<dyn Shell>,
    pub prefs: Prefs,
    pub agent: AgentClient,
    pub tx: Sender<AppMsg>,
    pub screen: ScreenManager,
    pub machines: Vec<MachineEntry>,
    pub agent_states: HashMap<String, MachineState>,
    pub share_states: HashMap<String, ShareInfo>,
    pub install_states: HashMap<String, InstallInfo>,
    pub selected: Option<String>,
    pub tab: TabId,
    pub more_menu_open: bool,
    pub page_to_end: u64,
    pub loaded: bool,
    pub agent_connected: bool,
    pub agent_needs_approval: bool,
    pub agent_error: Option<String>,
    pub thumbnails: HashMap<String, (Vec<u8>, Arc<UiImage>)>,
    pub driver_cache: HashMap<String, CachedDriverInfo>,
    pub driver_checks: DriverChecks,
    cache_loading: bool,
    cache_requested: bool,
    pub security_cache: HashMap<String, SecurityStatus>,
    pub telemetry: Option<TelemetrySnapshot>,
    pub gpu_info: Option<MetalGpuInfo>,
    pub toast: Option<(String, bool, Instant)>,
    pub palette_open: bool,
    pub palette_query: String,
    pub palette_selected: usize,
    pub settings_open: bool,
    /// All Machines shows in place of the selected machine's page. Settings is over both.
    pub all_machines: bool,
    pub dialog: Option<DialogVm>,
    pub logs: Vec<String>,
    pub updates: UpdateState,
    pub nightly_updates: bool,
    pub areas: AreaState,
    pub path: Option<(PathRequest, actions::PathFor)>,
    pub path_ids: u64,
    pub closing: Arc<AtomicBool>,
    /// Requests the agent must accept before the UI and transport go away.
    quit_requests: HashSet<u64>,
    /// The machines whose guest restarts now, which is no new start.
    restarting: HashSet<String>,
    quit_deadline: Option<Instant>,
    quit_anyway_until: Option<Instant>,
    pub running_count_shared: Arc<AtomicUsize>,
    pub at_login: bool,
    pub seen_installs: HashSet<String>,
    pub revealed_credentials: HashMap<String, String>,
    /// The ends of the shown machine's logs, for its Activity Log.
    pub activity: activity::ActivityTails,
    pub print_states: bool,
    pub pending_start: Option<String>,
    pub pending_shut_down: Option<String>,
    pub pending_force_off: Option<String>,
    pub pending_screen: Option<String>,
    pub pending_osmose: Option<(String, String)>,
    pub pending_share: Option<String>,
    pub pending_pair: Option<String>,
    pub pending_accept: Option<String>,
    pub pending_decline: Option<String>,
    pub pending_import: Option<PathBuf>,
    last_telemetry_at: Instant,
    window_visible: bool,
    last_thumb_at: Instant,
    thumbnail_frames: thumbnails::Frames,
    #[cfg(test)]
    pub(crate) native_vmm_override: Option<Option<String>>,
}

impl App {
    /// Initializes app state and triggers initial load.
    pub fn new(
        opts: &LaunchOptions,
        support_dir: PathBuf,
        custom_support_dir: bool,
        shell: Arc<dyn Shell>,
        tx: Sender<AppMsg>,
        running_count_shared: Arc<AtomicUsize>,
    ) -> Self {
        let mut prefs = Prefs::load(&support_dir, shell.as_ref(), custom_support_dir);
        if let Some(t) = opts.initial_theme {
            prefs.theme = t;
        }
        if let Some(s) = opts.initial_surface {
            prefs.surface = s;
        }
        prefs.sync_defaults(shell.as_ref(), custom_support_dir);
        let seen_installs = Prefs::seen_installs(shell.as_ref(), custom_support_dir);
        let initial_tab =
            opts.initial_tab.as_deref().and_then(crate::actions::tab_from_name).unwrap_or(TabId::Overview);
        let at_login = opts.at_login || shell.launched_as_login_item();
        let agent =
            AgentClient::start(opts, support_dir.clone(), custom_support_dir, shell.clone(), tx.clone());
        let gpu_info = shell.metal_gpu_info();
        let nightly_updates = prefs
            .nightly_updates
            .unwrap_or_else(|| guesthouse_core::updates::is_nightly_version(&shell.bundle_info().version));
        let mut app = Self {
            support_dir,
            custom_support_dir,
            shell,
            prefs,
            agent,
            tx: tx.clone(),
            screen: ScreenManager::default(),
            machines: Vec::new(),
            agent_states: HashMap::new(),
            share_states: HashMap::new(),
            install_states: HashMap::new(),
            selected: None,
            tab: initial_tab,
            more_menu_open: false,
            page_to_end: 0,
            loaded: false,
            agent_connected: false,
            agent_needs_approval: false,
            agent_error: None,
            thumbnails: HashMap::new(),
            driver_cache: HashMap::new(),
            driver_checks: Default::default(),
            cache_loading: false,
            cache_requested: false,
            security_cache: HashMap::new(),
            telemetry: None,
            gpu_info,
            toast: None,
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
            settings_open: false,
            all_machines: false,
            dialog: None,
            logs: Vec::new(),
            updates: UpdateState::default(),
            nightly_updates,
            areas: AreaState::default(),
            path: None,
            path_ids: 0,
            closing: Arc::new(AtomicBool::new(false)),
            quit_requests: HashSet::new(),
            restarting: HashSet::new(),
            quit_deadline: None,
            quit_anyway_until: None,
            running_count_shared,
            at_login,
            seen_installs,
            revealed_credentials: HashMap::new(),
            activity: Default::default(),
            print_states: opts.print_states,
            pending_start: opts.start_machine.clone(),
            pending_shut_down: opts.shut_down_machine.clone(),
            pending_force_off: opts.force_off_machine.clone(),
            pending_screen: opts.screen_machine.clone(),
            pending_osmose: opts.osmose.clone(),
            pending_share: opts.share_machine.clone(),
            pending_pair: opts.pair_machine.clone(),
            pending_accept: opts.accept_machine.clone(),
            pending_decline: opts.decline_machine.clone(),
            pending_import: opts.import_path.clone(),
            last_telemetry_at: Instant::now() - Duration::from_secs(10),
            window_visible: false,
            last_thumb_at: Instant::now() - Duration::from_secs(10),
            thumbnail_frames: Default::default(),
            #[cfg(test)]
            native_vmm_override: None,
        };
        app.reload_machines();
        app.sync_menu_bar();
        app.push_log(format!(
            "Guesthouse started (support={}, transport={:?})",
            app.support_dir.display(),
            app.agent.transport()
        ));
        if app.prefs.auto_check_updates && !app.custom_support_dir {
            let ver = app.shell.bundle_info().version;
            app.updates.start_check(ver, app.prefs.skipped_version.clone(), app.nightly_updates, tx);
        }
        app
    }

    pub fn entry(&self, id: &str) -> Option<&MachineEntry> {
        self.machines
            .iter()
            .find(|m| m.machine.id == id)
            .or_else(|| self.machines.iter().find(|m| m.machine.name == id))
    }

    pub fn current(&self) -> Option<&MachineEntry> {
        self.selected.as_deref().and_then(|id| self.entry(id)).or_else(|| self.machines.first())
    }

    pub fn current_id(&self) -> Option<String> {
        self.current().map(|m| m.machine.id.clone())
    }

    pub fn push_log(&mut self, msg: impl Into<String>) {
        let line = msg.into();
        if self.logs.len() >= 250 {
            self.logs.remove(0);
        }
        self.logs.push(line);
    }

    pub fn set_toast(&mut self, msg: impl Into<String>, bad: bool) {
        self.toast = Some((msg.into(), bad, Instant::now()));
    }

    /// Returns `<support>/Machines` passed into `store` and `telemetry`.
    pub fn machines_dir(&self) -> PathBuf {
        self.support_dir.join("Machines")
    }

    /// Reads the machine folder list from `store::list` and merges live agent/share/install maps.
    pub fn reload_machines(&mut self) {
        let machines_dir = self.machines_dir();
        let listing = store::list(&machines_dir).unwrap_or_default();
        let prev_selected = self.selected.clone();
        let mut next = Vec::with_capacity(listing.machines.len());
        for m in listing.machines {
            let live = self.agent_states.get(&m.id);
            let share = self.share_states.get(&m.id).cloned();
            let install = self
                .install_states
                .get(&m.id)
                .cloned()
                .or_else(|| install_state::load(&machines_dir.join(&m.id)));
            // A new installation can reuse the ID of a machine whose ready page was dismissed.
            if install
                .as_ref()
                .is_some_and(|i| matches!(i.state, InstallPhase::Running | InstallPhase::Failed))
                && self.seen_installs.remove(&m.id)
            {
                crate::shell::prefs::Prefs::set_seen_installs(
                    self.shell.as_ref(),
                    self.custom_support_dir,
                    &self.seen_installs,
                );
            }
            let (state, reason) = match live {
                Some(s) => (s.display_state().to_owned(), s.reason.clone()),
                None => ("stopped".to_string(), None),
            };
            let existing_start =
                self.machines.iter().find(|old| old.machine.id == m.id).and_then(|old| old.starting_since);
            let starting_since =
                if state == "starting" { Some(existing_start.unwrap_or_else(Instant::now)) } else { None };
            next.push(MachineEntry { machine: Arc::new(m), state, reason, share, install, starting_since });
        }
        self.machines = next;
        actions::drop_stale_questions(self);
        self.selected = prev_selected
            .filter(|id| self.machines.iter().any(|m| &m.machine.id == id))
            .or_else(|| self.machines.first().map(|m| m.machine.id.clone()));
        crate::view_model::keep_to_offered_tabs(self);
        self.loaded = true;
        let running = self.machines.iter().filter(|m| m.is_busy()).count();
        self.running_count_shared.store(running, Ordering::Relaxed);
        if let Some(sel) = self.selected.clone() {
            actions::storage::refresh_snapshots(self, &sel);
        }
        actions::network::refresh_interfaces(self);
        if self.print_states {
            self.dump_states();
        }
        self.refresh_caches_async();
        self.sync_menu_bar();
    }

    pub fn refresh_caches_async(&mut self) {
        if self.cache_loading {
            self.cache_requested = true;
            return;
        }
        self.cache_loading = true;
        let host_version = self.shell.bundle_info().version;
        let support = self.support_dir.clone();
        let machines_dir = self.machines_dir();
        let tx = self.tx.clone();
        let items: Vec<_> = self
            .machines
            .iter()
            .map(|e| {
                (
                    e.machine.id.clone(),
                    e.machine.folder.clone(),
                    drivers::supported(e),
                    self.tab == TabId::Display
                        && self.selected.as_ref() == Some(&e.machine.id)
                        && e.machine.kind == "windows"
                        && !e.is_installing(),
                    e.install.as_ref().map(|i| i.guest),
                    e.is_running(),
                    e.is_busy(),
                )
            })
            .collect();
        let worker = thread::Builder::new().name("machine-cache".into()).spawn(move || {
            let mut drivers = HashMap::new();
            let mut sec = HashMap::new();
            for (id, folder_str, supported, check_tools, guest, running, busy) in items {
                let m_folder = std::path::Path::new(&folder_str);
                if supported {
                    let run_dir = store::run_folder(&machines_dir, &id);
                    if running {
                        let sock = guest_channel::socket_path(&machines_dir, &id);
                        if sock.exists() {
                            let _ = guest_channel::sync_driver_version_with_timeout(
                                &sock,
                                m_folder,
                                Duration::from_secs(2),
                            );
                        }
                    }
                    let dm =
                        driver_update::Machine { support: &support, folder: m_folder, run_folder: &run_dir };
                    let status = driver_update::status(&dm, busy);
                    let mut info = CachedDriverInfo::from_status(&status);
                    if check_tools && running {
                        info.windows_tools = guest_channel::health::check(&run_dir.join("agent.sock"));
                    }
                    info.host_advice = guest.and_then(|g| {
                        driver_update::published_host_advice(&support, g, &host_version, &status)
                    });
                    drivers.insert(id.clone(), info);
                }
                if let Ok(st) = security::status(&machines_dir, &id) {
                    sec.insert(id, st);
                }
            }
            let _ = tx.send(AppMsg::SecurityInfo(sec));
            let _ = tx.send(AppMsg::DriverInfo(drivers));
        });
        if let Err(e) = worker {
            self.cache_loading = false;
            self.push_log(format!("Machine cache refresh failed: {e}"));
        }
    }

    pub fn dump_states(&self) {
        for m in &self.machines {
            println!("state {} {} {}", m.machine.id, m.state, m.machine.name);
        }
    }

    /// Resolves a helper binary path (`PvgHost`, `Rmhost`, `Share`, `Vdec`, etc.).
    pub fn resolved_tool(&self, tool: Tool) -> Option<String> {
        let bundled = std::env::current_exe()
            .ok()
            .and_then(|exe| tools::helpers_beside(&exe))
            .map(|h| h.join(tool.file_name()));
        let places = Places::on_this_mac(tool, None, bundled, self.shell.is_signed_build());
        tools::locate(tool, &places).ok().map(|f| f.path.to_string_lossy().into_owned())
    }

    /// Returns the resolved native `guesthouse-vmm` binary path if present.
    pub fn resolved_vmm(&self) -> Option<String> {
        #[cfg(test)]
        if let Some(override_vmm) = &self.native_vmm_override {
            return override_vmm.clone();
        }
        let signed = self.shell.is_signed_build();
        let found = if self.custom_support_dir {
            let exe = std::env::current_exe().and_then(std::fs::canonicalize).ok();
            let env_bin = (!signed)
                .then(|| guesthouse_core::environment::development(guesthouse_core::vmm::VMM_BIN_ENV))
                .flatten()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            guesthouse_core::vmm::find_native_vmm_binary_in(env_bin.as_deref(), None, exe.as_deref(), false)
        } else {
            guesthouse_core::vmm::find_native_vmm_binary_for(None, signed)
        };
        found.map(|p| p.to_string_lossy().into_owned())
    }

    /// Checks for `guesthouse-fsd` beside `guesthouse-vmm` without spawning a VMM.
    pub fn has_virtiofs_helper(&self) -> bool {
        let (vmm, exe) = (self.resolved_vmm(), std::env::current_exe().ok());
        tools::has_virtiofs_helper_for(vmm.as_deref().map(Path::new), None, exe.as_deref())
    }

    pub fn open_screen(&mut self, machine_id: &str) {
        actions::apps::cancel(self, machine_id);
        self.open_viewer(machine_id, None);
    }

    pub fn open_viewer(&mut self, machine_id: &str, program: Option<&str>) {
        let force_socket = self.agent.transport() == crate::agent::AgentTransport::Socket;
        match self.screen.open(
            machine_id,
            &self.support_dir,
            force_socket,
            self.shell.as_ref(),
            &self.tx,
            program,
        ) {
            Ok(()) => self.push_log(format!("Opened screen viewer for '{machine_id}'")),
            Err(err) => {
                self.push_log(format!("Screen open failed: {err}"));
                self.set_toast(err, true);
            }
        }
    }

    pub fn sync_menu_bar(&self) {
        let items: Vec<MenuBarItem> = self
            .machines
            .iter()
            .filter(|m| m.is_busy())
            .map(|m| MenuBarItem {
                kind: "machine".into(),
                id: m.machine.id.clone(),
                title: if m.state == "paused" {
                    format!("{} · Paused", m.machine.name)
                } else {
                    m.machine.name.clone()
                },
                detail: String::new(),
                enabled: true,
            })
            .collect();
        let tx = self.tx.clone();
        self.shell.set_menu_bar_items(
            self.prefs.show_in_menu_bar,
            &items,
            Arc::new(move |kind, id| {
                let _ = tx.send(AppMsg::MenuBar { kind: kind.to_string(), id: id.to_string() });
            }),
        );
    }

    pub fn should_allow_close(&mut self) -> bool {
        use store::OnClose;
        if !self.quit_requests.is_empty() {
            return false;
        }
        if self.quit_anyway_until.take().is_some_and(|deadline| Instant::now() < deadline) {
            return true;
        }
        let running: Vec<_> = self
            .machines
            .iter()
            // One that starts may be a guest that restarts, and one that stops may be restarting for
            // the user. That one is going already, so it is no reason to ask.
            .filter(|m| matches!(m.state.as_str(), "running" | "starting" | "stopping" | "stopping_stalled"))
            .filter(|m| !m.is_installing())
            .map(|m| (m.machine.id.clone(), m.machine.on_close, m.state.starts_with("stopping")))
            .collect();
        let defaults =
            running.iter().filter(|(_, action, stops)| *action == OnClose::Default && !stops).count();
        let mut shutdown = self.prefs.quit_behavior == QuitBehavior::ShutDownAll;
        if defaults > 0 && self.prefs.quit_behavior == QuitBehavior::Ask {
            let remember;
            (shutdown, remember) = match self.shell.quit_confirm(defaults) {
                QuitChoice::Cancel => return false,
                QuitChoice::KeepRunning { remember } => (false, remember),
                QuitChoice::ShutDownAll { remember } => (true, remember),
            };
            if remember {
                self.prefs.quit_behavior =
                    if shutdown { QuitBehavior::ShutDownAll } else { QuitBehavior::KeepRunning };
                self.prefs.save(&self.support_dir, self.shell.as_ref(), self.custom_support_dir);
            }
        }
        for (machine, action, _) in running {
            if action == OnClose::Keep || (action == OnClose::Default && !shutdown) {
                continue;
            }
            if !self.agent_connected {
                self.quit_unconfirmed();
                return false;
            }
            let id = self.agent.send(Op::Close { machine, shutdown_by_default: shutdown });
            self.quit_requests.insert(id);
        }
        if self.quit_requests.is_empty() {
            return true;
        }
        self.quit_deadline = Some(Instant::now() + Duration::from_secs(5));
        false
    }

    fn quit_unconfirmed(&mut self) {
        self.quit_requests.clear();
        self.quit_deadline = None;
        self.quit_anyway_until = Some(Instant::now() + Duration::from_secs(5));
        self.set_toast("The agent did not confirm the close actions. Quit again to leave anyway.", true);
    }

    pub fn handle_message(&mut self, msg: AppMsg) -> (bool, bool) {
        let mut dirty = true;
        match msg {
            AppMsg::Ui(action) => {
                actions::act(self, action);
            }
            AppMsg::Agent(ev) => self.handle_agent_event(ev),
            AppMsg::SecondLaunch(ask) => self.handle_second_launch(ask),
            AppMsg::MenuBar { kind, id } => match kind.as_str() {
                "screen" => self.open_screen(&id),
                "stop" => self.shutdown_machine(&id),
                _ => self.shell.activate_app(),
            },
            AppMsg::WindowVisible(visible) => {
                if self.print_states {
                    eprintln!(
                        "preview visible={visible} {}",
                        if visible { "refresh" } else { "skip=occluded" }
                    );
                }
                if visible && !self.window_visible {
                    self.refresh_visible(true);
                } else if !visible && self.window_visible {
                    self.thumbnail_frames.hidden();
                }
                self.window_visible = visible;
                dirty = false;
            }
            AppMsg::Programs(id, result) => actions::apps::found(self, id, result),
            AppMsg::Tick => dirty = self.on_tick(),
            AppMsg::Telemetry(snap) => {
                self.telemetry = Some(snap);
            }
            AppMsg::DriverInfo(map) => {
                self.cache_loading = false;
                if std::mem::take(&mut self.cache_requested) {
                    self.refresh_caches_async();
                }
                self.show_driver_offers(map);
            }
            AppMsg::DriverChecked(results) => {
                self.driver_checks.checking = false;
                for (guest, result) in results {
                    if let Err(why) = &result {
                        self.push_log(format!("{} driver update check failed: {why}", guest.title()));
                    }
                    self.driver_checks.record(guest, result);
                }
                self.refresh_caches_async();
            }
            AppMsg::SecurityInfo(map) => {
                self.security_cache = map;
            }
            AppMsg::Thumbnails(batch) => {
                dirty = thumbnails::apply_batch(&mut self.thumbnails, batch);
            }
            AppMsg::UpdateChecked(res) => {
                self.updates.apply_check(res);
            }
            AppMsg::UpdateStep(step) => self.updates.apply_step(step),
            AppMsg::UpdateInstalled(res) => match res {
                Ok(outcome) => {
                    self.updates.installed(&outcome.version);
                    self.set_toast(format!("Installing Guesthouse {}. Restarting…", outcome.version), false);
                    if outcome.relaunching {
                        self.closing.store(true, Ordering::Relaxed);
                        return (false, true);
                    }
                }
                Err(err) => {
                    self.updates.install_failed(err.clone());
                    self.set_toast(err, true);
                }
            },
            AppMsg::WindowsProgress(value) => self.areas.new_machine.windows_disc.update(value),
            AppMsg::Work(msg) => actions::work::handle(self, msg),
            AppMsg::ReportMade(made) => actions::dialogs::report_made(self, made),
            AppMsg::ScreenClosed(closed) => self.tell_screen_closed(closed),
            AppMsg::QuitAfterFired => {
                self.closing.store(true, Ordering::Relaxed);
                return (false, true);
            }
            AppMsg::JobFinished { label, machine, install_info, result } => {
                if label == "Driver Update" {
                    self.driver_checks.preparing = None;
                }
                if let Some(info) = install_info {
                    self.install_states.insert(info.machine.clone(), *info);
                }
                match result {
                    Ok(Some(msg)) => {
                        self.push_log(format!("{label}: {msg}"));
                        self.set_toast(msg, false);
                    }
                    Ok(None) => self.push_log(format!("{label}: completed")),
                    Err(err) => {
                        self.push_log(format!("{label} failed: {err}"));
                        self.set_toast(err, true);
                    }
                }
                if let Some(id) = machine
                    && (self.selected.is_none() || self.entry(&id).is_none())
                {
                    self.show_machine(&id);
                }
                self.reload_machines();
            }
        }
        if let Some((_, _, t0)) = &self.toast
            && t0.elapsed() > Duration::from_secs(5)
        {
            self.toast = None;
            dirty = true;
        }
        (!self.closing.load(Ordering::Relaxed), dirty)
    }

    fn handle_agent_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::Connected { transport, peer_pid } => {
                self.agent_connected = true;
                self.agent_needs_approval = false;
                self.agent_error = None;
                self.push_log(format!("Agent connected ({transport:?}, pid={peer_pid:?})"));
                self.agent.send(Op::List);
            }
            AgentEvent::NeedsApproval => {
                self.agent_connected = false;
                self.agent_needs_approval = true;
                self.push_log("Agent needs Login Items approval in System Settings");
            }
            AgentEvent::Disconnected { why } => {
                if !self.quit_requests.is_empty() {
                    self.quit_unconfirmed();
                }
                actions::storage::disconnected(self);
                actions::storage::disc_disconnected(self);
                self.agent_connected = false;
                self.restarting.clear();
                self.agent_error = Some(why.clone());
                self.push_log(format!("Agent disconnected: {why}"));
            }
            AgentEvent::Packet(pkt) => match *pkt {
                AgentPacket::State(st) => {
                    let before = self.agent_states.get(&st.machine).cloned();
                    let prev = before.as_ref().map(|s| s.display_state().to_owned());
                    let was_on = matches!(prev.as_deref(), Some("running" | "paused" | "unresponsive"));
                    let restarted = if was_on && st.state == "starting" {
                        self.restarting.insert(st.machine.clone());
                        true
                    } else {
                        st.state != "starting" && self.restarting.remove(&st.machine)
                    };
                    // One that runs on after all has not started, and its guest is not set up anew. Why
                    // is told once, which may be while it is still asked to shut down.
                    let runs_on = st.state == "running" && st.reason.is_some();
                    if (runs_on || st.state == "stopping")
                        && let Some(why) = &st.reason
                        && before.as_ref().is_none_or(|before| before.reason.is_none())
                    {
                        self.set_toast(why.clone(), true);
                    }
                    if !was_on && !restarted && !runs_on && st.state == "running" && self.at_login {
                        self.shell.notify(
                            &format!("started.{}", st.machine),
                            "Machine Started",
                            &format!("{} is running", st.machine),
                        );
                    } else if prev.as_deref() != Some("failed") || st.state != "failed" {
                        self.tell_what_died(before.as_ref(), &st);
                    }
                    let id = st.machine.clone();
                    // Windows needs the person to review the license and complete OOBE.
                    // Open once as Setup starts, never on a background machine or a progress tick.
                    let show_setup = st.state == "running"
                        && prev.as_deref() != Some("running")
                        && !restarted
                        && !runs_on
                        && !self.at_login
                        && self.selected.as_deref() == Some(id.as_str())
                        && self.install_states.get(&id).is_some_and(|info| {
                            info.windows_express
                                && info.state == InstallPhase::Running
                                && info.current == Some(guesthouse_core::install::plan::Step::InstallSystem)
                        });
                    if show_setup && !self.screen.is_open(&id) {
                        self.open_screen(&id);
                    }
                    if matches!(st.state.as_str(), "off" | "failed" | "stopped") {
                        actions::apps::cancel(self, &id);
                    }
                    self.agent_states.insert(id.clone(), st);
                    self.reload_machines();
                    actions::apps::resume(self, &id);
                }
                AgentPacket::Share(sh) => {
                    self.share_states.insert(sh.machine.clone(), sh);
                    self.reload_machines();
                }
                AgentPacket::Install(inst) => {
                    self.install_states.insert(inst.machine.clone(), inst);
                    self.reload_machines();
                }
                AgentPacket::Reply(resp) => {
                    if self.quit_requests.remove(&resp.id) {
                        if !resp.ok {
                            self.quit_unconfirmed();
                        } else if self.quit_requests.is_empty() {
                            self.quit_deadline = None;
                            if !actions::work::hold_close(self) {
                                self.closing.store(true, Ordering::Relaxed);
                            }
                        }
                        return;
                    }
                    actions::storage::reply(self, &resp);
                    actions::storage::disc_reply(self, &resp);
                    if !resp.ok
                        && let Some(err) = &resp.error
                    {
                        self.set_toast(err.clone(), true);
                        self.push_log(format!("Agent error: {err}"));
                    }
                    if let Some(list) = &resp.machines {
                        self.agent_states = list.iter().cloned().map(|s| (s.machine.clone(), s)).collect();
                    }
                    if let Some(shares) = &resp.shares {
                        self.share_states = shares.iter().cloned().map(|s| (s.machine.clone(), s)).collect();
                    }
                    if let Some(installs) = &resp.installs {
                        self.install_states =
                            installs.iter().cloned().map(|i| (i.machine.clone(), i)).collect();
                    }
                    if let Some(new_id) = &resp.machine {
                        self.show_machine(new_id);
                    }
                    self.reload_machines();
                    self.run_pending_launch_actions();
                }
            },
        }
    }

    pub fn refresh_telemetry_now(&mut self) {
        let dir = self.machines_dir();
        let paused: Vec<_> =
            self.machines.iter().filter(|m| m.state == "paused").map(|m| m.machine.id.clone()).collect();
        let tx = self.tx.clone();
        thread::Builder::new()
            .name("telemetry-tick".into())
            .spawn(move || {
                if let Ok(snap) = telemetry::collect_except(&dir, &paused) {
                    let _ = tx.send(AppMsg::Telemetry(snap));
                }
            })
            .ok();
        self.gpu_info = self.shell.metal_gpu_info();
    }

    fn refresh_visible(&mut self, just_shown: bool) {
        if just_shown || self.last_telemetry_at.elapsed() >= Duration::from_secs(2) {
            self.last_telemetry_at = Instant::now();
            self.refresh_telemetry_now();
        }
        if just_shown || self.last_thumb_at.elapsed() >= Duration::from_secs(3) {
            let running: Vec<String> =
                self.machines.iter().filter(|m| m.is_running()).map(|m| m.machine.id.clone()).collect();
            // The window can open before the agent's initial list arrives.
            if !running.is_empty() {
                self.last_thumb_at = Instant::now();
            }
            self.thumbnail_frames.fetch_async(
                running,
                self.support_dir.clone(),
                self.tx.clone(),
                just_shown,
                self.print_states,
            );
        }
    }

    fn on_tick(&mut self) -> bool {
        self.check_driver_releases(false);
        let mut changed = self.screen.reap();
        if self.quit_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.quit_unconfirmed();
            changed = true;
        }
        if self.window_visible {
            self.refresh_visible(false);
        }
        if self
            .machines
            .iter()
            .any(|m| m.state == "starting" && m.starting_since.is_some_and(|t| t.elapsed() >= SLOW_BOOT))
        {
            changed = true;
        }
        changed
    }

    pub fn choose_paths(&mut self, req: PathRequest, asker: actions::PathFor) {
        self.path_ids += 1;
        let mut r = req;
        r.id = self.path_ids;
        self.path = Some((r, asker));
    }

    pub fn clear_path_if(&mut self, id: u64) -> Option<actions::PathFor> {
        if self.path.as_ref().is_some_and(|(r, _)| r.id == id) {
            return self.path.take().map(|(_, who)| who);
        }
        None
    }

    pub fn build_model(&self) -> AppModel {
        crate::view_model::build(self)
    }

    // Keep the one-second cadence for work with a visible deadline. A hidden,
    // idle app needs only its next driver check or an incoming message.
    pub(crate) fn next_tick(&self, last: Instant) -> Option<Instant> {
        if self.window_visible
            || self.quit_deadline.is_some()
            || self.screen.has_children()
            || self.toast.is_some()
            || self.machines.iter().any(|m| m.state == "starting")
        {
            Some(last + Duration::from_secs(1))
        } else {
            self.next_driver_check()
        }
    }

    /// Runs the app loop until `QuitAfterFired` or channel closes, pushing updated `AppModel`s to GPUI.
    pub fn run_event_loop(
        mut self,
        rx: Receiver<AppMsg>,
        updates: flume::Sender<AppModel>,
        quit_after_secs: Option<f64>,
    ) {
        if let Some(secs) = quit_after_secs {
            let qa_tx = self.tx.clone();
            thread::Builder::new()
                .name("quit-after".into())
                .spawn(move || {
                    thread::sleep(Duration::from_secs_f64(secs));
                    let _ = qa_tx.send(AppMsg::QuitAfterFired);
                })
                .ok();
        }

        let _ = updates.send(self.build_model());
        let mut last_tick = Instant::now();
        while let Some(first) = wait_for_message(&rx, self.next_tick(last_tick)) {
            if matches!(first, AppMsg::Tick) {
                last_tick = Instant::now();
            }
            let (mut keep, mut dirty) = self.handle_message(first);
            if keep {
                while let Ok(next) = rx.try_recv() {
                    let (k, d) = self.handle_message(next);
                    dirty |= d;
                    if !k {
                        keep = false;
                        break;
                    }
                }
            }
            if !keep {
                let mut m = self.build_model();
                m.should_close = true;
                let _ = updates.send(m);
                self.shell.request_redraw();
                break;
            }
            if dirty {
                if updates.send(self.build_model()).is_err() {
                    break;
                }
                self.shell.request_redraw();
            }
        }
        self.agent.shutdown();
    }
}

/// Only a deadline expiry injects a tick. With no deadline, sleep until a sender wakes us.
pub(crate) fn wait_for_message(rx: &Receiver<AppMsg>, deadline: Option<Instant>) -> Option<AppMsg> {
    use std::sync::mpsc::RecvTimeoutError;

    let Some(deadline) = deadline else { return rx.recv().ok() };
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(msg) => Some(msg),
        Err(RecvTimeoutError::Timeout) => Some(AppMsg::Tick),
        Err(RecvTimeoutError::Disconnected) => None,
    }
}
