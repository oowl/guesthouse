//! New Machine as the user has it: the first step's kinds, and what the details hold between messages.

use super::plan::{self, Facts, Plan, Source};
use guesthouse_app_core::card_choice::CardChoice;
use guesthouse_app_core::machine::Kind;
use guesthouse_app_core::recipe::Entry;
use guesthouse_app_core::remote_access::{Access, Service};
use guesthouse_app_core::setup::driver::Extraction;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};

/// What the first step offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Windows,
    Ubuntu,
    Android,
    Macos,
    Other,
    Import,
}

impl Pick {
    pub const ALL: [Pick; 6] =
        [Self::Windows, Self::Ubuntu, Self::Android, Self::Macos, Self::Other, Self::Import];

    pub fn title(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::Ubuntu => "Ubuntu",
            Self::Android => guesthouse_app_core::android_setup::ANDROID_TITLE,
            Self::Macos => plan::MACOS_NAME,
            Self::Other => "Another System",
            Self::Import => "Import",
        }
    }

    pub fn note(self) -> &'static str {
        match self {
            Self::Windows => "With the GPU. From a Windows disc.",
            Self::Ubuntu => "Installs itself, with the GPU.",
            Self::Android => "Its own image. Play services if you want them.",
            Self::Macos => "Apple's installer is downloaded.",
            Self::Other => "Any disc, installed by hand.",
            Self::Import => "A machine exported from Guesthouse.",
        }
    }

    /// What the details say before a disc is chosen.
    pub fn disc_note(self) -> &'static str {
        match self {
            Self::Windows => "Choose a Windows 10 or 11 disc. Its edition and language are read from it.",
            Self::Ubuntu => "It installs with no hands, and gets the GPU.",
            _ => "Choose the disc to install from. A system Guesthouse doesn't know runs on the CPU.",
        }
    }

    pub fn preview(self) -> bool {
        matches!(self, Self::Android | Self::Macos)
    }
}

pub const NO_DISC_YET: &str = "None chosen yet.";
pub const UBUNTU_DOWNLOAD: &str = "Download Ubuntu Server 26.04 from Ubuntu, about 3 GB, or choose your own.";
pub const ANDROID_ROW_NOTE: &str =
    "Download Guesthouse's Android, about 1.4 GB, or choose an image of your own.";

/// The dialog as the user has it.
pub struct Dialog {
    /// None on the first step.
    pub pick: Option<Pick>,
    pub facts: Option<Facts>,
    pub source: Option<Source>,
    /// Which answer from a job is the newest; an older one is dropped.
    pub asked: u64,
    pub reading: bool,
    pub plan: Option<Plan>,
    pub verdict: (String, String),
    pub disc_line: String,
    pub image_line: String,
    pub name: String,
    pub suggested: String,
    pub user: String,
    pub password: String,
    pub show_password: bool,
    pub cores: u32,
    pub ram: u32,
    pub disk: u32,
    pub play: bool,
    pub play_open: bool,
    pub place: String,
    pub place_line: Option<String>,
    pub card: usize,
    /// The native backend was chosen. [`Dialog::on_native`] says whether the machine can have it.
    pub native: bool,
    pub remote_desktop: bool,
    pub ssh: bool,
    pub lean: bool,
    pub lean_from_recipe: bool,
    pub skip_scanning: bool,
    /// 0 is "Nothing extra"; after it, the plan's recipes.
    pub recipe: usize,
    pub recipe_line: String,
    pub recipe_sized: bool,
    pub creating: bool,
    /// Made from All Settings: not started, and its settings shown.
    pub then_settings: bool,
    /// The monitor the window was on at Create: GPUI's UUID for it, and where it is.
    pub monitor: Option<(String, [i32; 4])>,
    pub downloading: Option<Arc<Mutex<String>>>,
    pub unpacking: Option<(Arc<Extraction>, Arc<AtomicU32>)>,
    pub driver_said: Option<String>,
}

impl Dialog {
    pub(super) fn new() -> Self {
        Self {
            pick: None,
            facts: None,
            source: None,
            asked: 0,
            reading: false,
            plan: None,
            verdict: Default::default(),
            disc_line: NO_DISC_YET.to_owned(),
            image_line: ANDROID_ROW_NOTE.to_owned(),
            name: String::new(),
            suggested: String::new(),
            user: String::new(),
            password: String::new(),
            show_password: false,
            cores: 1,
            ram: 1,
            disk: 1,
            play: false,
            play_open: false,
            place: String::new(),
            place_line: None,
            card: 0,
            native: false,
            remote_desktop: Access::NEW.is_on(Service::RemoteDesktop),
            ssh: Access::NEW.is_on(Service::Ssh),
            lean: false,
            lean_from_recipe: false,
            skip_scanning: false,
            recipe: 0,
            recipe_line: String::new(),
            recipe_sized: false,
            creating: false,
            then_settings: false,
            monitor: None,
            downloading: None,
            unpacking: None,
            driver_said: None,
        }
    }

    pub fn kind(&self) -> Option<Kind> {
        self.plan.as_ref().map(|plan| plan.iso.kind)
    }

    pub fn card(&self) -> Option<&CardChoice> {
        self.facts.as_ref()?.cards.get(self.card)
    }

    /// Whether there is a backend to choose: this build has the native one, and it runs this kind.
    pub fn has_backends(&self) -> bool {
        let native = self.facts.as_ref().is_some_and(|facts| facts.native);
        native && self.plan.is_some() && matches!(self.source, Some(Source::Disc(_)))
    }

    /// Why the native backend can't run what the disc makes, if it can't.
    pub fn native_problem(&self) -> Option<&str> {
        let facts = self.facts.as_ref().filter(|_| self.kind() == Some(Kind::Linux))?;
        facts.no_native_ubuntu.as_deref()
    }

    /// Whether the machine is made for the native backend. A disc chosen after it may make one it can't run.
    pub fn on_native(&self) -> bool {
        self.native && self.has_backends() && self.native_problem().is_none()
    }

    pub fn chosen_recipe(&self) -> Option<&Entry> {
        self.plan.as_ref()?.recipes.get(self.recipe.checked_sub(1)?)
    }

    /// The sizes the plan starts at.
    pub(super) fn plan_sizes(&mut self) {
        if let Some(plan) = &self.plan {
            (self.cores, self.ram, self.disk) = (plan.cores, plan.ram.value as u32, plan.disk);
        }
    }
}
