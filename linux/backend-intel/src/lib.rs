//! The Intel backend: the host's open xe driver, and the private data Intel's Windows driver passes
//! to its kernel driver.
//!
//! It reads the card through sysfs and xe's read-only queries, builds the adapter record the
//! guest's user-mode drivers ask for, and answers the guest so that they can make devices, contexts,
//! queues and allocations and submit. Every exchange that is Intel's own gets a line in the log, in
//! [`traffic`].
//!
//! What becomes of the guest's work is the [`stage`]'s word. While listening, nothing reaches the
//! card: a submission comes back finished, unrun, and video memory is only a name. Past that,
//! [`work`] makes real buffers, address spaces and queues through [`xe`] and runs the guest's
//! batches. That has run against a stand-in for xe only, never on a card, so the backend tests the
//! card itself at each start and stays listening if any of it fails.
//!
//! The guest-protocol side, in [`protocol`], is plain byte work tested without a guest. The host
//! side is [`card`] and the modules under it, and `intel-probe` prints what it reads.
//!
//! Where the trait does not fit Intel:
//! - A submission's batch address and length are in the submission message, not in Intel's private
//!   data. [`Work`] carries them for a hardware queue's submission, and not yet for a context's.
//! - Escapes have no status of their own, so one this backend's rules refuse can only be logged.
//! - [`Backend::finish_queue_data`] sees the queue's data with the message's padding after it, so
//!   its true size can't be checked.

// Linux only: it talks to xe through ioctl. Other systems get an empty crate.
#![cfg(target_os = "linux")]

// The shared test helpers name this crate as a test outside it does.
#[cfg(test)]
extern crate self as guesthouse_backend_intel;

mod books;
pub mod card;
pub mod generation;
pub mod hwconfig;
pub mod ioctl;
#[cfg(feature = "lab-fake-card")]
mod lab;
pub mod protocol;
pub mod recording;
pub mod sensors;
pub mod stage;
pub mod sysfs;
mod traffic;
mod watch;
pub mod work;
pub mod xe;
pub mod xe_query;

use stage::self_test_verdict;

use books::Books;
use card::CardFacts;
use generation::Generation;
use guesthouse_backend::guest_text::QUERY_USER_DRIVER_NAME;
use guesthouse_backend::{
    AdapterFacts, AllocationShape, Backend, BackendError, COPY_PIXEL_BYTES, CardLabel, Doorbell, DriverFound,
    DriverSurvey, GpuRange, GuestBooks, HostServices, MapRequest, MemoryId, MemoryKind, PciCard, Refusal,
    RegistryName, RegistryValue, Setup, SlotCopy, SpaceId, StagingCopy, StagingStart, Status, SurfaceShape,
    UnmapRequest, VendorQuery, Work, WorkSource, WorkStart,
};
pub use ioctl::{INTEL_VENDOR, intel_render_node};
use protocol::allocation::Resource;
use protocol::command_header::Header;
use protocol::context::Context;
use protocol::escape::Escape;
use protocol::media_escape::{MediaEngines, MediaEscapes};
use protocol::{gaps, guest_driver, record, shape};
use stage::{Desktop, Fallback, Stage};
use std::os::fd::OwnedFd;
use std::time::Instant;
use traffic::{QueryOutcome, Traffic};
use watch::PREFIX;
use work::CardWork;
use work::blits::Blit;
use work::copies::{Area, Rows, colours_turn};
use xe::abi::Keying;
use xe::device::Xe;
use xe::plan::BufferUse;

/// How this backend names the host driver's branch: the Linux kernel's xe.
const HOST_BRANCH: &str = "xe";
/// The part of the system's memory offered as shared memory, as Windows gives a card half of the
/// memory as shared. An integrated card has no other, so for it this is the video memory too.
const SHARED_MEMORY_PART: u64 = 2;

/// See the crate documentation.
#[derive(Debug)]
pub struct IntelBackend {
    card: CardFacts,
    generation: &'static Generation,
    facts: AdapterFacts,
    record: Vec<u8>,
    /// How the record's parts that come from data were built, for the log.
    telling: record::Telling,
    books: Books,
    traffic: Traffic,
    started: Instant,
    /// See [`IntelBackend::set_desktop`].
    desktop: Desktop,
    /// Work on the card, at every stage past listening. `None` is the listening stage: memory and
    /// spaces are [`Books`]' names, and every submission is finished unrun.
    work: Option<CardWork>,
    /// Whether the FlatCCS hardware self-test passed when work started (assumed true while listening).
    compressed_copy: bool,
    /// Why the guest is left listening, when it is.
    listening: Option<Fallback>,
    /// What the media driver's escapes keep for the guest: its reset count, and the engines its
    /// video streams hold.
    media: MediaEscapes,
    /// The card's video engines a video stream can be given, by node.
    media_engines: MediaEngines,
}

impl IntelBackend {
    /// The backend for a card whose facts are already read, which is how a test makes one. Refuses
    /// a card whose graphics has no profile.
    pub fn from_card(card: CardFacts) -> Result<Self, Refusal> {
        let ip = card.main_gt().map(|gt| gt.ip).unwrap_or_default();
        let generation = generation::for_card(ip, card.pci.device).ok_or_else(|| {
            Refusal(format!(
                "This Intel card, device {:04x} with graphics IP {ip}, is of a generation this build has no \
                 profile for. Run `intel-probe --record card.txt` and send card.txt with the probe's output, so \
                 one can be made.",
                card.pci.device
            ))
        })?;
        // compute-runtime works out threads per EU by dividing the thread count by the EU count, so a
        // record with none would stop it at the start, or worse.
        if card.eu_count() == 0 {
            return Err(Refusal(
                "The xe driver reported no EUs for this Intel card, so the guest can't be told its shape."
                    .into(),
            ));
        }
        let shared = card.system_memory() / SHARED_MEMORY_PART;
        let compressed_card = generation.xe2_flat_ccs && card.config.has_vram();
        // No queue exists yet, so the render cache is keyed as xe keys it until work starts.
        let (record, telling) = record::build_telling(&record_facts(
            &card,
            generation,
            shared,
            Keying::BindingIndex,
            compressed_card,
        ));
        // A card with memory of its own offers that; one without offers its share of the system's.
        let own = card.card_memory();
        let video_memory = if own > 0 { own } else { shared };
        let reachable = card.reachable_card_memory();
        let bar_size = if reachable > 0 { reachable } else { video_memory };
        let facts = AdapterFacts {
            card: PciCard { vendor: INTEL_VENDOR, device: card.pci.device, revision: card.pci.revision },
            name: adapter_name(&card),
            video_memory,
            gtt_memory: 0,
            bar_size,
            node_count: protocol::nodes::COUNT,
            engines: card.engine_families(),
            guest_driver_version: 0,
        };
        let media_engines = MediaEngines::of(|node| work::engines::for_node(&card.engines, node).is_some());
        let backend = Self {
            card,
            generation,
            facts,
            record,
            telling,
            books: Books::default(),
            traffic: Traffic::default(),
            started: Instant::now(),
            desktop: Desktop::Hardware,
            work: None,
            compressed_copy: true,
            listening: None,
            media: MediaEscapes::default(),
            media_engines,
        };
        backend.log_start();
        Ok(backend)
    }

    /// Where the guest's desktop is drawn, which decides the drivers each program is given: see
    /// [`stage`]. The daemon sets the stage's own unless a person asks otherwise.
    /// A hardware desktop asked for at a stage that doesn't run everything is given as the software
    /// desktop: see [`Desktop::at_stage`]. Returns the note for the app ([`Desktop::note`]): why,
    /// when that happens, or that nothing runs on a software desktop asked for while the stage
    /// listens. Set it after the stage.
    pub fn set_desktop(&mut self, desktop: Desktop) -> Option<String> {
        let lab_kept = stage::lab_keeps_hardware_desktop(
            std::env::var_os(stage::LAB_HARDWARE_DESKTOP_VARIABLE).as_deref(),
            recording::recorded_card_file().is_some(),
        );
        let (given, why) = desktop.at_stage(self.stage(), self.listening.as_ref(), lab_kept);
        self.desktop = given;
        match (given, &why) {
            (Desktop::Software, Some(why)) => log::warn!(
                "{PREFIX} software-desktop on, though the hardware desktop was asked: {why}. Nothing the \
                 compositor sends would run, so it could never draw"
            ),
            (Desktop::Software, None) => log::info!(
                "{PREFIX} software-desktop on: every Direct3D driver refused, 9 to 12, and every driver to the compositor"
            ),
            (Desktop::Hardware, _) if lab_kept && self.stage() != Stage::Everything => log::warn!(
                "{PREFIX} software-desktop off on a recorded card, as {} asks: a lab run to see the hardware \
                 desktop fail, as nothing it draws runs",
                stage::LAB_HARDWARE_DESKTOP_VARIABLE
            ),
            (Desktop::Hardware, _) => log::info!("{PREFIX} software-desktop off: every driver given"),
        }
        Desktop::note(given, why, self.stage(), self.listening.as_ref())
    }

    pub fn card(&self) -> &CardFacts {
        &self.card
    }

    pub fn generation(&self) -> &'static Generation {
        self.generation
    }

    /// Blocks of memory still held, for a test to see that frees reach the backend.
    pub fn live_memory_blocks(&self) -> usize {
        self.work.as_ref().map_or_else(|| self.books.live_memory(), CardWork::live_blocks)
    }

    /// The adapter record the guest is given, before its build stamp is put in.
    pub fn record(&self) -> &[u8] {
        &self.record
    }

    /// How every queue on a render engine has its colour cache keyed: decided once when work
    /// starts, from what xe offers and what the self-test proved, and followed by both the queues
    /// and the record. Keyed by index alone, as xe keys it, while nothing runs on the card.
    pub fn render_keying(&self) -> Keying {
        self.work.as_ref().map_or(Keying::BindingIndex, CardWork::render_keying)
    }

    fn compressed_card(&self) -> bool {
        self.generation.xe2_flat_ccs && self.card.config.has_vram() && self.compressed_copy
    }

    /// Builds the record again for the render keying and compression support work now has, so the
    /// two can't disagree.
    fn follow_render_keying(&mut self) {
        let shared = self.card.system_memory() / SHARED_MEMORY_PART;
        let facts =
            record_facts(&self.card, self.generation, shared, self.render_keying(), self.compressed_card());
        (self.record, self.telling) = record::build_telling(&facts);
    }

    fn log_start(&self) {
        let card = &self.card;
        log::info!(
            "{PREFIX} card pci={:04x}:{:04x} rev={:#04x} subsystem={:04x}:{:04x} address={} driver={} kernel={} \
             profile=\"{}\" render_ip={} eus={} system_memory={:#x} card_memory={:#x}",
            card.pci.vendor,
            card.pci.device,
            card.pci.revision,
            card.pci.subsystem_vendor,
            card.pci.subsystem_device,
            card.address.as_deref().unwrap_or("-"),
            card.driver,
            card.kernel.as_deref().unwrap_or("-"),
            self.generation.name,
            card.main_gt().map(|gt| gt.ip).unwrap_or_default(),
            card.eu_count(),
            card.system_memory(),
            card.card_memory()
        );
        for (what, error) in &card.unanswered {
            log::warn!("{PREFIX} card query=\"{what}\" unanswered=\"{error}\"");
        }
        for guess in self.generation.guesses {
            log::info!("{PREFIX} profile-guess \"{guess}\"");
        }
        log::info!("{PREFIX} record {}", record::summary(&self.record));
        log::info!("{PREFIX} media-engines {}", self.media_engines);
        let urb = record::urb(&self.record);
        log::info!("{PREFIX} record-urb {urb}");
        if urb.vertex.max == 0 {
            log::warn!("{PREFIX} record-urb-unknown \"the card's hwconfig gives no URB entry limits\"");
        }
        match &self.telling.card_data {
            record::CardData::Built(built) => log::info!("{PREFIX} record-features {built}"),
            record::CardData::Uncovered { device, revision, feature_bits } => log::warn!(
                "{PREFIX} record-features-uncovered device={device:#06x} pci_rev={revision:#04x} bits={feature_bits} \
                 \"the kernel driver's data has no feature table for this card, so the feature table, platform \
                 words and hwconfig fields are this backend's own\""
            ),
        }
        match &self.telling.workarounds {
            protocol::workarounds::Outcome::Built(built) => {
                log::info!("{PREFIX} record-workarounds {built}");
                for part in &built.uncovered {
                    log::warn!(
                        "{PREFIX} record-workarounds-partial part=\"{part}\" \"the workaround table has no data for \
                         this part, so its entries are left out and the rest are set\""
                    );
                }
            }
            protocol::workarounds::Outcome::Uncovered(ip) => log::warn!(
                "{PREFIX} record-workarounds-uncovered ip=\"{ip}\" \"the workaround table has no data for the \
                 render IP, so only the entries this backend sets are set\""
            ),
        }
        log::info!("{PREFIX} record-partition [{}]", protocol::partition::Text(protocol::partition::ours()));
        let from_data = matches!(self.telling.card_data, record::CardData::Built(_));
        for gap in gaps::unset(shape::filled(&self.record), from_data) {
            log::info!("{PREFIX} record-gap \"{gap}\"");
        }
        if self.card.config.has_vram() {
            log::info!("{PREFIX} record-gap \"{}\"", gaps::LOCAL_MEMORY);
        }
    }

    /// How much of the guest's work runs on the card.
    pub fn stage(&self) -> Stage {
        self.work.as_ref().map_or(Stage::Listen, CardWork::stage)
    }

    /// Starts work on the card at the stage asked for, or stays listening and says in the log which
    /// layer refused. Nothing here fails the guest's start: a card that can't run work is still
    /// one whose guest can be listened to. `open` opens the card for work, and `sysfs` is the
    /// card's device folder.
    pub fn start_work_on_card(
        &mut self,
        asked: (Stage, Option<Fallback>),
        open: impl FnOnce() -> std::io::Result<Box<dyn Xe + Send>>,
        sysfs: Option<&std::path::Path>,
    ) {
        match self.work_at(asked, open, sysfs) {
            Ok((work, compressed_copy)) => {
                self.listening = None;
                log::info!(
                    "{PREFIX} stage={:?}: the guest's work runs on the card; {}=0 turns that off",
                    work.stage(),
                    stage::RUN_VARIABLE
                );
                self.compressed_copy = compressed_copy;
                self.work = Some(work);
                self.follow_render_keying();
                self.log_render_keying();
            }
            Err(fallback) => {
                self.compressed_copy = true;
                self.work = None;
                self.follow_render_keying();
                log::warn!(
                    "{PREFIX} stage=Listen {fallback}. Nothing reaches the card: the guest's work is \
                     finished unrun"
                );
                self.listening = Some(fallback);
            }
        }
    }

    fn log_render_keying(&self) {
        let entry = record::RENDER_CACHE_KEYING_WORKAROUND;
        match self.render_keying() {
            Keying::BindingTableAndIndex => log::info!(
                "{PREFIX} render-cache keyed=table: every render queue's colour cache is keyed by binding \
                 table and index, as Intel's kernel driver keys it, and the record keeps workaround entry \
                 {entry} as the card's table gives it"
            ),
            Keying::BindingIndex => {
                let why = if self.card.config.offers_cache_keying() {
                    "the self-test didn't prove a render queue keyed by binding table on this card"
                } else {
                    "this kernel's xe doesn't offer it (Linux v7.1 and later do)"
                };
                log::info!(
                    "{PREFIX} render-cache keyed=index: {why}, so render queues are keyed by binding index \
                     alone, as xe makes them, and the record keeps workaround entry {entry} clear: the \
                     guest's driver flushes on each binding change itself"
                );
            }
        }
    }

    fn work_at(
        &mut self,
        (asked, why): (Stage, Option<Fallback>),
        open: impl FnOnce() -> std::io::Result<Box<dyn Xe + Send>>,
        sysfs: Option<&std::path::Path>,
    ) -> Result<(CardWork, bool), Fallback> {
        if !asked.is_real() {
            return Err(why.unwrap_or(Fallback::AskedFor));
        }
        if self.card.driver != ioctl::XE_DRIVER {
            return Err(Fallback::NotXe(self.card.driver.clone()));
        }
        let mut xe = open().map_err(|error| Fallback::NodeNotOpened(error.to_string()))?;
        // The same test `intel-probe --run` runs, without its two break steps: if this card and
        // kernel don't do what work on the card needs, no guest finds out the hard way.
        let mut said = Vec::new();
        let summary = xe::selftest::run(
            &mut *xe,
            &self.card,
            sysfs,
            xe::selftest::Options::default(),
            &mut std::io::empty(),
            &mut said,
        );
        for line in String::from_utf8_lossy(&said).lines() {
            if line.starts_with("FAIL") {
                log::warn!("{PREFIX} self-test {line}");
            } else {
                log::info!("{PREFIX} self-test {line}");
            }
        }
        self_test_verdict(&summary)?;
        let keying = render_keying(&self.card, &summary);
        let mut work = CardWork::new(xe, &self.card, asked, keying).ok_or(Fallback::NoMemoryRegion)?;
        if generation::is_dg2(self.card.pci.device) && !summary.copy_passed {
            work.move_by_cpu_only();
        }
        Ok((work, summary.compressed_copy))
    }
}

/// How render queues are to be keyed: by binding table and index when xe says it can and the
/// self-test made and ran such a queue on this card, and by index alone otherwise.
fn render_keying(card: &CardFacts, summary: &xe::selftest::Summary) -> Keying {
    if card.config.offers_cache_keying() && summary.cache_keyed {
        Keying::BindingTableAndIndex
    } else {
        Keying::BindingIndex
    }
}

/// The facts of a card recorded elsewhere, for a lab run on a PC without it. The guest must have
/// been given the recorded card's address, so a machine made for another card can't start on it
/// unnoticed. The log says loudly that nothing here is a card.
fn recorded_card(file: &std::path::Path, address: Option<&str>) -> Result<CardFacts, Refusal> {
    let refused = |why: String| Refusal(format!("The recorded Intel card in {} {why}", file.display()));
    let text =
        std::fs::read_to_string(file).map_err(|error| refused(format!("could not be read: {error}")))?;
    let card = recording::read(&text).map_err(|bad| refused(format!("is damaged: {bad}")))?;
    let recorded = card.address.as_deref().unwrap_or("-");
    if address.is_some_and(|wanted| wanted != recorded) {
        return Err(refused(format!(
            "is of the card at {recorded}, and this guest was given the one at {}.",
            address.unwrap_or_default()
        )));
    }
    log::warn!(
        "{PREFIX} RECORDED CARD: no Intel card is opened. The facts are a recording, from {} ({}), named in \
         {}. A lab run only: nothing the guest sends reaches a card.",
        file.display(),
        recorded,
        recording::RECORDED_CARD_VARIABLE
    );
    Ok(card)
}

/// What a recorded card can be asked for: listening, whatever a person asked, as there is no card
/// to run on. A person's own request to listen keeps its own reason.
fn on_a_recorded_card((asked, why): (Stage, Option<Fallback>)) -> (Stage, Option<Fallback>) {
    (Stage::Listen, if asked.is_real() { Some(Fallback::RecordedCard) } else { why })
}

/// The opener for a card that isn't there.
/// The lab card's switch, read only in a build that has the lab card.
fn lab_switch() -> Option<std::ffi::OsString> {
    #[cfg(feature = "lab-fake-card")]
    return std::env::var_os(lab::FAKE_CARD_VARIABLE);
    #[cfg(not(feature = "lab-fake-card"))]
    None
}

impl IntelBackend {
    /// A build without the lab card leaves a recorded card listening, whatever is asked.
    #[cfg(not(feature = "lab-fake-card"))]
    fn start_on_lab_card(
        &mut self,
        _asked: (Stage, Option<Fallback>),
        _switch: Option<&std::ffi::OsStr>,
    ) -> bool {
        false
    }
}

fn no_card() -> std::io::Result<Box<dyn Xe + Send>> {
    Err(std::io::Error::other("there is no card"))
}

/// Starts a copy by the copy engine wherever the engine can be given it, as the CPU reads the
/// card's memory slowly and the guest waits while it copies. A copy in rows at both ends (`rows`)
/// that the engine can't be given is done by the CPU at once instead; one in tiles fails, which the
/// log is told. An empty copy is done at once. `turn` names rows of the target whose red and blue
/// change over once the copy is done.
fn start_copy(
    work: &mut CardWork,
    host: &mut dyn HostServices,
    space: SpaceId,
    blit: Result<Blit, String>,
    rows: Option<Rows>,
    turn: Option<Area>,
) -> StagingStart {
    let started = match blit {
        Ok(blit) if blit.is_empty() => return StagingStart::Finished(Status::SUCCESS),
        Ok(blit) => work.start_blit(host, space, &blit),
        Err(why) => Err(BackendError::new(format!("the copy engine isn't given this copy: {why}"))),
    };
    let error = match started {
        Ok(()) => {
            work.turn_after_blit(space, turn);
            return StagingStart::Running;
        }
        Err(error) => error,
    };
    let Some(rows) = rows else {
        work.note_blit_failure(&error);
        return StagingStart::Finished(Status::UNSUCCESSFUL);
    };
    work.note_cpu_instead(&error);
    // A large copy goes in steps, which the copy's polls take: see `work::cpu_copy`.
    work.start_cpu_copy(space, Some(rows), turn)
        .map_or(StagingStart::Running, |ended| StagingStart::Finished(copied(ended)))
}

/// A copy's result as the guest is told it, with the reason in the log.
fn copied(result: Result<(), BackendError>) -> Status {
    match result {
        Ok(()) => Status::SUCCESS,
        Err(error) => {
            log::warn!("{PREFIX} a frame wasn't copied: {error}");
            Status::UNSUCCESSFUL
        }
    }
}

/// The adapter's name, as the guest's programs see it in the adapter's description and the record.
fn adapter_name(card: &CardFacts) -> String {
    format!("Intel GPU {:#06x}", card.pci.device)
}

/// What the record is built from: the card where it can say, and the generation where it can't.
mod facts;
use facts::record_facts;

impl Backend for IntelBackend {
    fn supports(card: &PciCard) -> bool {
        card.vendor == INTEL_VENDOR
    }

    /// The host is the Linux kernel's xe and the guest one release of Intel's driver. xe has no
    /// branches of its own: the host's side of that release's data is this backend, written for it,
    /// so the host is said to be on the guest release's branch. That is all that lets the pair
    /// through, and only for the release this backend knows. Nothing has been tested yet, so a start
    /// always warns.
    fn survey(setup: &Setup) -> Result<DriverSurvey, Refusal> {
        let version = setup.guest_driver_version.to_string();
        let known = guest_driver::GUEST_RELEASES.contains(&version.as_str());
        let kernel = sysfs::kernel_release().unwrap_or_else(|| "kernel".into());
        let host = format!("{HOST_BRANCH} {kernel}");
        let branch = if known { setup.guest_branch.clone() } else { HOST_BRANCH.into() };
        Ok(DriverSurvey {
            host: DriverFound { version: host, branch },
            guest: DriverFound { version, branch: setup.guest_branch.clone() },
            host_branch_known: true,
            guest_branch_known: known,
            host_version_tested: false,
            mixed_branches_tested: false,
            card: CardLabel::Experimental,
        })
    }

    fn open(setup: &Setup, _survey: &DriverSurvey) -> Result<Self, Refusal> {
        let address = setup.card_address.map(|address| address.to_string());
        let asked = Stage::from_environment();
        let mut backend = match recording::recorded_card_file() {
            Some(file) => {
                let mut backend = Self::from_card(recorded_card(&file, address.as_deref())?)?;
                let lab_switch = lab_switch();
                if !backend.start_on_lab_card(asked.clone(), lab_switch.as_deref()) {
                    backend.start_work_on_card(on_a_recorded_card(asked), no_card, None);
                }
                backend
            }
            None => {
                let node = intel_render_node(address.as_deref()).ok_or_else(|| {
                    Refusal(
                        "No Intel card on the xe driver was found at the address this guest was given."
                            .into(),
                    )
                })?;
                let card = CardFacts::read(&node)
                    .map_err(|error| Refusal(format!("Opening the Intel card failed: {error}")))?;
                let device = card.pci.device;
                let mut backend = Self::from_card(card)?;
                let open =
                    || xe::device::XeCard::open(&node.device_file, device).map(|card| Box::new(card) as _);
                backend.start_work_on_card(asked, open, Some(&node.sysfs));
                backend
            }
        };
        backend.facts.guest_driver_version = setup.guest_driver_version.packed();
        Ok(backend)
    }

    fn facts(&self) -> &AdapterFacts {
        &self.facts
    }

    fn wake_descriptor(&self) -> Option<std::os::fd::RawFd> {
        self.work.as_ref().and_then(CardWork::wake_descriptor)
    }

    fn node_metadata(&self, node: u32) -> Option<(u32, &'static str)> {
        protocol::node_metadata::description(node)
    }

    fn engine_time(&mut self, space: Option<SpaceId>, node: u32) -> Option<u64> {
        self.work.as_mut()?.engine_time(space, node)
    }

    fn allocate_video_memory(
        &mut self,
        size: u64,
        kind: MemoryKind,
    ) -> Result<(MemoryId, u64), BackendError> {
        // Intel's Windows UMD maps GPU virtual addresses in 64 KiB pages even when xe's VRAM
        // min_page_size is 4 KiB; pad discrete-card allocations so MapGpuAddresses does not reach
        // past the end after LockForCpu fixes the allocation's guest_address.
        const VRAM_MAP_PAGE: u64 = 0x1_0000;
        let size = if self.card.config.has_vram() { size.next_multiple_of(VRAM_MAP_PAGE) } else { size };
        let compressed = kind.0 & protocol::allocation::COMPRESSED_KIND_BIT != 0 && self.compressed_card();
        let usage = if compressed { BufferUse::CompressedCard } else { BufferUse::Card };
        match &mut self.work {
            Some(work) => work.allocate(size, usage),
            None => Ok((self.books.new_memory(), size)),
        }
    }

    fn adopt_host_pages(&mut self, host_address: u64, size: u64) -> Result<MemoryId, BackendError> {
        match &mut self.work {
            Some(work) => work.adopt(host_address, size),
            None => Ok(self.books.new_memory()),
        }
    }

    fn release_memory(&mut self, memory: MemoryId) {
        match &mut self.work {
            Some(work) => work.release(memory),
            None => self.books.release(memory),
        }
    }

    /// By the copy engine as the kernel moves a buffer, from Alchemist on, and by the CPU before
    /// (the module `work::moves`). While listening nothing has written the video memory, so there is nothing
    /// to move.
    fn preserve_contents(
        &mut self,
        host: &mut dyn HostServices,
        own_space: SpaceId,
        from: MemoryId,
        to: MemoryId,
        size: u64,
    ) -> Result<(), BackendError> {
        match &mut self.work {
            Some(work) => work.preserve(host, own_space, from, to, size),
            None => Ok(()),
        }
    }

    /// xe clears every buffer it makes, and each allocation here gets a buffer of its own.
    fn new_video_memory_is_zero(&self) -> bool {
        true
    }

    fn read_memory_start(
        &mut self,
        _host: &mut dyn HostServices,
        _own_space: SpaceId,
        memory: MemoryId,
        out: &mut [u8],
    ) -> Result<(), BackendError> {
        match &mut self.work {
            Some(work) => work.read_start(memory, out),
            None => Err(BackendError::new("nothing has written video memory at this stage")),
        }
    }

    /// A buffer of the card's, as a file a viewer on the same card can import.
    fn sync_drm_fd(&mut self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.work.as_ref().and_then(|w| w.drm_fd())
    }

    fn export_memory(&mut self, memory: MemoryId, _size: u64) -> Result<OwnedFd, BackendError> {
        match &mut self.work {
            Some(work) => work.export(memory),
            None => Err(BackendError::new("nothing is on the card to export at this stage")),
        }
    }

    /// Intel's drivers have the CPU lock nearly every allocation, the display driver's slots among
    /// them, so once work runs the slots are looked for in the guest's pages too.
    fn slots_may_be_guest_pages(&self) -> bool {
        self.work.is_some()
    }

    fn create_address_space(&mut self, ranges: &[GpuRange]) -> Result<SpaceId, BackendError> {
        match &mut self.work {
            Some(work) => work.create_space(ranges),
            None => Ok(self.books.create_space(ranges)),
        }
    }

    fn destroy_address_space(&mut self, space: SpaceId) {
        match &mut self.work {
            Some(work) => work.destroy_space(space),
            None => self.books.destroy_space(space),
        }
    }

    fn map(&mut self, request: &MapRequest) -> Result<(), BackendError> {
        match &mut self.work {
            Some(work) => work.map(request),
            None => self.books.map(request),
        }
    }

    fn unmap(&mut self, unmap: &UnmapRequest) -> Result<(), BackendError> {
        match &mut self.work {
            Some(work) => work.unmap(unmap),
            None => self.books.unmap(unmap),
        }
    }

    /// Data this backend refuses gets a page, as the call fails anyway once
    /// [`Backend::allocation_data_valid`] says so.
    fn describe_allocation(&mut self, private: &[u8]) -> AllocationShape {
        match Resource::parse(private) {
            Ok(resource) => {
                self.traffic.allocation(private, &resource);
                if !resource.size_is_sane() {
                    self.traffic.refused(
                        "allocation-size",
                        "past every GPU address, given one page",
                        private,
                    );
                }
                resource.shape()
            }
            Err(_) => Resource::default().shape(),
        }
    }

    fn allocation_data_valid(&mut self, private: &[u8]) -> bool {
        let refused = Resource::parse(private).err();
        if let Some(refused) = refused {
            self.traffic.refused("allocation", refused.0, private);
        }
        refused.is_none()
    }

    /// Nothing is written back into an allocation's data.
    fn finish_allocation_data(&mut self, _private: &mut [u8], _size: u64) {}

    fn guest_placed_gpu_ranges(&self) -> &'static [GpuRange] {
        protocol::partition::guest_placed(self.card.config.va_bits)
    }

    fn finish_queue_data(&mut self, queue: u32, private: &mut [u8], serial: u32) -> Result<(), BackendError> {
        self.traffic.queue(queue, serial, private);
        Ok(())
    }

    fn adapter_opened(&mut self, guest_adapter_id: u64) {
        log::info!("{PREFIX} adapter-opened guest_id={guest_adapter_id:#x}");
    }

    fn guest_restarted(&mut self) {
        log::info!("{PREFIX} guest-restarted");
        self.media.guest_restarted();
    }

    /// A partition escape asking for one gets the record's, and the media driver's questions about
    /// its engines and its reset count are answered as the kernel driver answers them. Every other
    /// is answered by leaving the guest's buffer as it came.
    fn escape(&mut self, process: u32, data: &mut [u8], _books: &GuestBooks<'_>) {
        let escape = Escape::parse(data);
        let partition = protocol::escape::answer_partition(data, &protocol::partition::ours());
        let media = self.media.answer(process, data, &self.media_engines);
        self.traffic.escape(process, data, &escape, partition, media);
        if let Some(answered) = media {
            self.traffic.media(process, &answered);
        }
    }

    fn adapter_answer(&mut self, query: &VendorQuery<'_>, out: &mut Vec<u8>) -> Option<Status> {
        let outcome = match query.kind {
            record::QUERY_TYPE => {
                let (status, asked) = record::answer(&self.record, query, out);
                QueryOutcome::Record(status, asked)
            }
            guest_driver::QUERY_OPENGL => {
                let driver = guest_driver::write_opengl_info(query, &self.generation.drivers, out);
                QueryOutcome::OpenGl(Status::SUCCESS, driver)
            }
            QUERY_USER_DRIVER_NAME => {
                let (status, name) = guest_driver::write_name(query, self.desktop, out);
                if let guest_driver::NameAnswer::Withheld(why) = name {
                    self.traffic.program_withheld(query.program, why);
                }
                QueryOutcome::DriverName(status, name)
            }
            protocol::update_status::QUERY_DRIVER_UPDATE_STATUS => {
                match protocol::update_status::answer(query, self.desktop, out) {
                    Some(status) => QueryOutcome::UpdateInProgress(status),
                    None => QueryOutcome::LeftToTheCore,
                }
            }
            protocol::node_metadata::QUERY_NODE_METADATA => match protocol::node_metadata::answer(query, out)
            {
                Some(status) => QueryOutcome::Caps(status),
                None => QueryOutcome::LeftToTheCore,
            },
            _ => match protocol::wddm_caps::answer(query, out) {
                Some(status) => QueryOutcome::Caps(status),
                None => QueryOutcome::LeftToTheCore,
            },
        };
        self.traffic.query(query, outcome);
        match outcome {
            QueryOutcome::Record(status, _)
            | QueryOutcome::DriverName(status, _)
            | QueryOutcome::OpenGl(status, _)
            | QueryOutcome::Caps(status)
            | QueryOutcome::UpdateInProgress(status) => Some(status),
            QueryOutcome::LeftToTheCore => None,
        }
    }

    fn registry_value(&mut self, name: &RegistryName, _asked_type: u32) -> Option<RegistryValue> {
        let value = guest_driver::registry(name, &self.generation.drivers);
        self.traffic.registry(name, value.is_some());
        value
    }

    /// An engine's cycle counter once work runs on the card. While listening, or if xe won't say,
    /// the host's clock stands in for it, in nanoseconds since the backend started.
    fn gpu_clock(&mut self) -> Result<u64, BackendError> {
        let card = self.work.as_mut().and_then(CardWork::clock);
        Ok(card.unwrap_or_else(|| self.started.elapsed().as_nanos() as u64))
    }

    fn context_allowed(&mut self, node: u32, client_hint: u32) -> bool {
        let allowed = protocol::nodes::offered(node);
        if !allowed {
            self.traffic.context_refused(node, client_hint);
        }
        allowed
    }

    fn context_data_valid(&mut self, process: u32, node: u32, private: &[u8]) -> bool {
        match Context::parse(private) {
            Ok(context) => {
                self.traffic.context(process, node, private, &context);
                true
            }
            Err(refused) => {
                self.traffic.refused("context", refused.0, private);
                false
            }
        }
    }

    fn context_gone(&mut self, process: u32, node: u32) {
        log::debug!("{PREFIX} context-gone process={process:#x} node={node}");
    }

    fn process_gone(&mut self, process: u32) {
        log::debug!("{PREFIX} process-gone process={process:#x}");
        self.media.process_gone(process);
    }

    /// Each submission is logged with what its header says, as far as it can be read. While
    /// listening nothing runs, so none fails: each is finished unrun.
    /// A context's submission names its commands in the message, and its header after them.
    fn runs_context_commands(&self) -> bool {
        true
    }

    fn start_work(&mut self, host: &mut dyn HostServices, work: &Work<'_>) -> WorkStart {
        let header = Header::read(work.private);
        let start = match &mut self.work {
            Some(card) => card.start(host, work, &header),
            None => {
                if work.source == WorkSource::Context {
                    work::marks::write_marks_without_card(host, work, &header);
                }
                WorkStart::Finished
            }
        };
        let sends = |doorbell| self.work.as_ref().is_some_and(|work| work.sends(doorbell));
        let answer = match start {
            WorkStart::Started { doorbell, .. } if !sends(doorbell) => "unrun-after-earlier-runs",
            WorkStart::Started { .. } => "started",
            WorkStart::QueueFailed => "queue-failed",
            _ => "finished-unrun",
        };
        self.traffic.submission(work, &header, answer);
        start
    }

    fn ring_doorbell(&mut self, _queue: u32, doorbell: u64) -> Result<Doorbell, BackendError> {
        match &mut self.work {
            Some(work) => work.ring_doorbell(doorbell),
            None => Ok(Doorbell::Rung),
        }
    }

    fn poll_work(&mut self, host: &mut dyn HostServices, now: Instant) {
        if let Some(work) = &mut self.work {
            work.poll(host, now);
        }
    }

    /// Runs whose end the host finishes wake the daemon through an eventfd: see `work::wake`.
    fn gpu_woke(&mut self, host: &mut dyn HostServices, now: Instant) {
        if let Some(work) = &mut self.work {
            work.woke(host, now);
        }
    }

    fn needs_polling(&self) -> bool {
        self.work.as_ref().is_some_and(CardWork::needs_polling)
    }

    fn work_sent(&self) -> u64 {
        self.work.as_ref().map_or(0, CardWork::runs_sent)
    }

    /// From xe's timelines, which only the kernel signals. While listening nothing reaches the card.
    fn work_ended(&mut self) -> u64 {
        self.work.as_mut().map_or(0, CardWork::runs_ended)
    }

    fn take_fault(&mut self) -> Option<SpaceId> {
        self.work.as_mut()?.take_fault()
    }

    fn close_queue(&mut self, queue: u32) {
        self.traffic.queue_closed(queue);
        if let Some(work) = &mut self.work {
            work.close_queue(queue);
        }
    }

    /// By the copy engine, which [`Backend::poll_staging_copy`] waits for, or by the CPU at once
    /// for a copy in rows the engine can't be given: see [`start_copy`]. While listening, what would
    /// be copied was never drawn, so the copy is done by leaving the target as it is.
    fn start_staging_copy(&mut self, host: &mut dyn HostServices, copy: &StagingCopy) -> StagingStart {
        self.traffic.copy(if copy.is_screen { "screen" } else { "staging" });
        let Some(work) = &mut self.work else { return StagingStart::Finished(Status::SUCCESS) };
        let turn = colours_turn(&copy.source, &copy.target)
            .then(|| Area::written_by(copy, COPY_PIXEL_BYTES))
            .flatten();
        let blit = Blit::of_staging(copy).map_err(|why| format!("{why}: {copy:?}"));
        start_copy(work, host, copy.own_space, blit, Rows::of_staging(copy, COPY_PIXEL_BYTES), turn)
    }

    /// A whole frame into a viewer's slot, by the copy engine: see [`start_copy`].
    fn start_slot_copy(&mut self, host: &mut dyn HostServices, copy: &SlotCopy) -> StagingStart {
        let Some(work) = &mut self.work else { return StagingStart::Finished(Status::UNSUCCESSFUL) };
        let blit = Blit::of_slot(copy).map_err(|why| format!("{why}: {copy:?}"));
        start_copy(work, host, copy.own_space, blit, Rows::of_slot(copy, COPY_PIXEL_BYTES), None)
    }

    /// A copy by the copy engine, or a large one by the CPU, which takes a step at each poll.
    fn poll_staging_copy(&mut self, _host: &mut dyn HostServices, now: Instant) -> Option<Status> {
        let Some(work) = &mut self.work else { return Some(Status::SUCCESS) };
        match work.poll_blit(now)? {
            Ok(()) => Some(Status::SUCCESS),
            Err(error) => {
                work.note_blit_failure(&error);
                Some(Status::UNSUCCESSFUL)
            }
        }
    }

    /// As the copy engine lays the surface out, for the tile modes it is given here: see
    /// [`work::blits::tiled_bytes`]. Any other tile mode isn't measured, so the core refuses the copy.
    fn tiled_bytes(&self, surface: &SurfaceShape, x: u64, y: u64) -> Option<u64> {
        work::blits::tiled_bytes(surface, x, y)
    }
}

#[cfg(test)]
mod tests;
