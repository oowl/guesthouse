//! The library: the machines as read, what each look found, and what can be done to a machine from
//! its Overview: start it, shut it down or cut its power, open its screen. The GTK app's
//! `window/refresh.rs` (taking a look), `machine_card.rs` (the actions) and `window/mod.rs`.

use super::refresh::Report;
use super::{App, Entry, Message, Question};
use guesthouse_app_core::actions::{CONTINUE_TASK, PAUSE_TASK};
use guesthouse_app_core::ending;
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::{MACHINE_FILE, Machine};
use guesthouse_app_core::machine_use;
use guesthouse_app_core::process_stat::Seen;
use guesthouse_app_core::screen;
use guesthouse_app_core::setup::checks::{machine_card_warning, machine_gpu_warning};
use guesthouse_app_core::slots;
use guesthouse_app_core::stopped::note_if_stopped_by_itself;
use guesthouse_app_core::tasks::{State, launch};
use std::collections::BTreeMap;

impl App {
    pub(super) fn loaded(&mut self, machines: Vec<Machine>, errors: Vec<String>) {
        self.loaded = true;
        for machine in machines {
            if self.entry(&machine.id).is_none() {
                self.machines.push(Entry::new(machine));
            }
        }
        if self.selected.as_deref().is_none_or(|id| self.entry(id).is_none()) {
            self.selected = self.machines.first().map(|entry| entry.machine.id.clone());
        }
        if let Some(first) = errors.first() {
            let more = if errors.len() > 1 {
                format!(" ({} more in the log)", errors.len() - 1)
            } else {
                String::new()
            };
            self.news = Some(format!("A machine couldn't be read: {first}{more}"));
            for error in &errors {
                let _ = write_log(&self.context, &format!("app: {error}"));
            }
        }
        self.load_errors = errors;
    }

    pub(super) fn took_look(&mut self, report: Report) {
        self.watch.reading = false;
        self.vm_running = report.vm_running;
        self.ram = report.ram;
        for gone in &report.deleted {
            self.removed(&gone.id);
            self.left_behind(gone.left.clone());
        }
        self.take_saved(&report);
        if report.checked && !self.look_only {
            self.act_on_checks(&report);
        }
        self.say_what_stopped(&report);
        self.keep_running_tools(&report);
        for (id, status) in &report.statuses {
            self.take_status(id, status);
            let counted = report.counters.get(id).copied();
            let waiting = report.waiting.get(id).cloned();
            let logs = report.logs.get(id).cloned().unwrap_or_default();
            if let Some(entry) = self.entry_mut(id) {
                entry.waiting = waiting;
                entry.logs = logs;
                entry.taking = counted.map(|(at, now)| {
                    let before = entry.counters.as_ref();
                    let elapsed = before.map_or_else(Default::default, |(then, _)| at.duration_since(*then));
                    machine_use::between(
                        before.map(|(_, counters)| counters),
                        &now,
                        elapsed,
                        entry.machine.cores,
                    )
                });
                entry.counters = counted;
            }
        }
        for (id, (written, png)) in report.pictures {
            if let Some(entry) = self.entry_mut(&id) {
                entry.picture = Some((written, guesthouse_ui::png_image(png)));
            }
        }
        self.watch.looked = true;
        self.tell_the_tray();
    }

    /// Turns to the pages of the machine that is chosen, from All Machines or Settings.
    pub fn show_machine(&mut self) {
        self.show_all_machines(false);
    }

    /// Turns to All Machines, or with `on` false to the chosen machine's pages. Settings is left either way.
    pub fn show_all_machines(&mut self, on: bool) {
        self.all_machines = on;
        self.leave_settings();
    }

    /// A machine gone from the store, as a throwaway copy deletes itself. All Machines stays if it shows.
    pub fn removed(&mut self, id: &str) {
        self.machines.retain(|entry| entry.machine.id != id);
        if self.selected.as_deref() == Some(id) {
            self.selected = self.machines.first().map(|entry| entry.machine.id.clone());
        }
    }

    /// Says which files of a machine that has gone are still there. It is a banner, which stays until the user has
    /// read it, as nothing else in the app names them any more.
    pub fn left_behind(&mut self, left: Option<String>) {
        let Some(left) = left else { return };
        let offers_an_update = super::updates::offer_button(self).is_some();
        self.news = Some(match self.news.take().filter(|_| !offers_an_update) {
            Some(before) => format!("{before} {left}"),
            None => left,
        });
    }

    /// What a task or `guesthouse-vm` saved. A look that began before one of the app's own saves read
    /// the files before it, and is left for the next.
    fn take_saved(&mut self, report: &Report) {
        let stale = report.writes_at_look != self.writes;
        for machine in &report.saved {
            // A task made it, as a copy is: it's only seen once it's whole.
            let whole = machine.folder(&self.context).join(MACHINE_FILE).exists();
            match self.entry_mut(&machine.id) {
                Some(entry) if !stale => entry.machine = machine.clone(),
                Some(_) => {}
                None if whole => self.machines.push(Entry::new(machine.clone())),
                None => {}
            }
        }
    }

    /// What is only looked at now and then. Twice in a row counts, as something can stop the VM for a
    /// moment, or be about to tidy up.
    fn act_on_checks(&mut self, report: &Report) {
        let paused_before = std::mem::take(&mut self.watch.paused_before);
        for machine in report.paused.iter().filter(|machine| paused_before.contains(&machine.id)) {
            self.toast("The VM was left paused. Resuming it.");
            self.launch_task(machine, "resume", None);
        }
        let any = self.machines.first().map(|entry| entry.machine.clone());
        for (slot, file) in &report.left {
            if let Some(machine) =
                any.as_ref().filter(|_| self.watch.leftovers_before.get(slot) == Some(file))
            {
                self.launch_task(machine, "clean_up", Some(*slot));
            }
        }
        for machine in &report.rebooted {
            self.launch_task(machine, "after_reboot", None);
        }
        self.watch.paused_before = report.paused.iter().map(|machine| machine.id.clone()).collect();
        self.watch.leftovers_before.clone_from(&report.left);
    }

    /// A VM can go at any moment, and Off doesn't say it wasn't meant to. A machine seen running reads
    /// as off only once its QEMU has ended.
    fn say_what_stopped(&mut self, report: &Report) {
        // A paused machine's QEMU is still there, and is watched as a running one's is.
        let up = |(id, status): (&String, &guesthouse_app_core::tasks::Status)| {
            let alive = matches!(status.state, State::Running | State::Paused);
            Some((id.clone(), status.slot.zip(status.qemu).filter(|_| alive)?))
        };
        let running: BTreeMap<String, (u8, Seen)> = report.statuses.iter().filter_map(up).collect();
        let before = std::mem::replace(&mut self.watch.running_before, running.clone());
        if self.look_only {
            return;
        }
        // QEMU says why it's shutting down only as it goes, so something listens from the start.
        for (id, (slot, _)) in &running {
            if !before.contains_key(id) {
                ending::watch(&self.context, *slot);
            }
        }
        for (id, (slot, _)) in before {
            let gone = report.statuses.get(&id).is_some_and(|found| found.state == State::Off && !found.busy);
            if let Some(entry) = self.entry(&id).filter(|_| gone) {
                note_if_stopped_by_itself(&self.context, &entry.machine, slot);
            }
        }
    }

    fn take_status(&mut self, id: &str, status: &guesthouse_app_core::tasks::Status) {
        let looked = self.watch.looked;
        let Some(entry) = self.entry(id) else { return };
        let (name, before) = (entry.machine.name.clone(), entry.status.clone());
        // Overview says the rest, as the snapshot from before the start.
        if looked && !status.error.is_empty() && status.error != before.error {
            self.problem(status.error.clone());
        }
        if looked && let Some((title, body)) = crate::shell::notify::of_change(&name, &before, status) {
            self.notify(id, &title, &body);
        }
        if let Some(entry) = self.entry_mut(id) {
            entry.status = status.clone();
        }
    }

    /// The icon in the tray names the machines that are running.
    fn tell_the_tray(&self) {
        let Some(tray) = &self.tray else { return };
        let running = self.machines.iter().filter(|entry| entry.status.state == State::Running);
        tray.set_running(running.map(|entry| entry.machine.name.clone()).collect());
    }

    /// Start, from the window: asks first if the machine's card or driver isn't the one it was made for.
    pub fn start_machine(&mut self, id: &str) {
        let Some(entry) = self.entry(id) else { return };
        let Some(warning) = machine_gpu_warning(&self.context, &entry.machine) else {
            self.start_now(id);
            return;
        };
        let experimental = machine_card_warning(&self.context, &entry.machine).is_some();
        let title = if experimental { "Experimental Card" } else { "Different NVIDIA Driver" };
        self.ask(Question::StartAnyway { id: id.to_owned(), title: title.to_owned(), warning });
    }

    /// Starts it, or for one whose install didn't finish, starts the install over.
    pub fn start_now(&mut self, id: &str) {
        let action =
            if self.entry(id).is_some_and(|entry| entry.machine.installing) { "install" } else { "start" };
        self.launch_on(id, action);
    }

    /// Shut Down while it runs or is paused, which its task continues first; otherwise only cutting
    /// the power is left, which asks first.
    pub fn stop_machine(&mut self, id: &str) {
        let Some(entry) = self.entry(id) else { return };
        if matches!(entry.status.state, State::Running | State::Paused) && !entry.status.busy {
            self.launch_on(id, "stop");
        } else if entry.status.state != State::Off {
            self.ask(Question::ForceOff(id.to_owned()));
        }
    }

    /// Answers the split power menu's ACPI shutdown, ACPI restart, force restart, and force off (#1003).
    pub fn power_machine(&mut self, id: &str, ask: guesthouse_ui::areas::dialogs::PowerAsk) {
        use guesthouse_ui::areas::dialogs::PowerAsk;
        let Some(entry) = self.entry(id) else { return };
        let state = entry.status.state;
        let busy = entry.status.busy;
        match ask {
            PowerAsk::ShutDown => self.stop_machine(id),
            PowerAsk::Restart if matches!(state, State::Running | State::Paused) && !busy => {
                self.launch_on(id, "restart");
            }
            PowerAsk::Pause if state == State::Running && !busy => {
                self.launch_on(id, PAUSE_TASK);
            }
            PowerAsk::Continue if state == State::Paused && !busy => self.launch_on(id, CONTINUE_TASK),
            PowerAsk::ForceRestart if matches!(state, State::Running | State::Starting) => {
                self.launch_on(id, "force_restart");
            }
            PowerAsk::ForceOff if state != State::Off => self.ask(Question::ForceOff(id.to_owned())),
            _ => {}
        }
    }

    pub fn launch_on(&mut self, id: &str, action: &str) {
        if let Some(machine) = self.entry(id).map(|entry| entry.machine.clone()) {
            self.launch_task(&machine, action, None);
        }
    }

    /// Starts a task on a job's thread. Nothing waits for the task, and a thread only collects it when
    /// it ends; the next look shows what it does.
    pub fn launch_task(&mut self, machine: &Machine, action: &str, slot: Option<u8>) {
        let (machine, action_word) = (machine.clone(), action.to_owned());
        self.jobs.spawn(format!("{action} {}", machine.id), move |context| {
            let slot = slot.map(slots::number);
            let started = launch(context, &action_word, &machine, &[], slot).map(|mut child| {
                std::thread::spawn(move || child.wait());
            });
            Message::Done(started.map_err(|failure| failure.0))
        });
        self.look_soon();
    }

    /// The next tick looks again even if a look is under way, so a start shows at once.
    fn look_soon(&mut self) {
        if !self.watch.reading {
            self.look();
        }
    }

    /// Opens the machine's screen in a process of its own, or brings the open one forward. The screen
    /// says in its own window what keeps it from showing the machine. The window made a token from
    /// the click (`UiAction::ActivationToken`), which the screen comes forward with, as GTK handed
    /// one on; without one, the desktop may only say the screen is ready.
    pub fn open_screen(&mut self, id: &str) {
        let id = id.to_owned();
        let token = self.activation_token.take();
        self.jobs.spawn(format!("screen {id}"), move |context| {
            Message::Done(screen::start(context, &id, token.as_deref()).map_err(|failure| failure.0))
        });
    }

    /// Starts the machines set to start with the PC, once the first look at what's running is in: one
    /// that a login finds already running is left alone.
    pub(super) fn start_machines_for_login(&mut self) {
        let wanted: Vec<String> = self
            .machines
            .iter()
            .filter(|entry| {
                entry.machine.start_with_pc && entry.status.state == State::Off && !entry.status.busy
            })
            .map(|entry| entry.machine.id.clone())
            .collect();
        for id in wanted {
            self.start_machine(&id);
        }
    }

    /// The account the install made in the guest, for Overview's sign-in rows.
    pub fn sign_in(&self, id: &str) -> Option<(String, String)> {
        let entry = self.entry(id)?;
        if entry.machine.kind == guesthouse_app_core::machine::Kind::Plain {
            return None;
        }
        let password = std::fs::read_to_string(entry.machine.password_file(&self.context)).ok()?;
        Some((entry.machine.account().to_owned(), password.trim_end().to_owned()))
    }
}
