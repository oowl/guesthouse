//! Which tab each card of a machine's page is on, and in what order: the one table to change to
//! move a card. An area draws its cards through [`Cards::put`] by their [`CardId`] and never names
//! a tab, so moving one is a line here. The window's own Overview (the hero, the four tiles,
//! Connect & Access, the Activity Log) comes before the cards placed on Overview.

use super::Cards;
use crate::model::{MachineVm, TabId};
use gpui::{AnyElement, IntoElement};

/// Every card the areas draw on a machine's tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardId {
    /// Devices area: the machine's icon in the machine bar.
    Icon,
    /// Network area: the guest token, while a Windows machine has none.
    Token,
    /// Devices area: cores, RAM, then V-Cache pinning.
    Processor,
    /// Display area: the graphics card (GPU-PV, the card choice, the Linux and macOS GPU rows).
    Gpu,
    /// Devices area: Windows' video memory cap.
    VideoMemory,
    /// Network area: the card's sharing, each machine's share of it while machines run.
    CardShare,
    /// Devices area: sound, for the machines that have it.
    Sound,
    Printers,
    /// Devices area: USB devices.
    Usb,
    /// Display area: screen size, rate, HDR, the driver.
    Screen,
    /// Display area: the viewer and its keys.
    Viewer,
    /// Display area: window speed, direct frames, DLSS, stream clocks.
    GraphicsTuning,
    /// Storage area: the disk, its size and Grow.
    Disk,
    /// Storage area.
    Snapshots,
    /// Storage area: the extra disks.
    VirtualDisks,
    /// Storage area: this PC's drives given to the machine.
    HostDrives,
    /// Storage area: the ISO in the drive.
    Disc,
    /// Storage area: Duplicate, Throwaway, Clean State, Export.
    Copies,
    /// Network area: the mode, Send Traffic Only Through, DNS, the bridge.
    NetworkMode,
    /// Network area.
    Forwards,
    /// Network area: MAC address and the newer NAT engine.
    NetworkAdvanced,
    /// Network area: clipboard, drag and drop, the shared folder.
    Sharing,
    /// Network area.
    RemoteView,
    /// Network area: Remote Desktop and SSH.
    RemoteAccess,
    /// Network area: AI / MCP.
    Mcp,
    /// Devices area: the app windows (several cards).
    Apps,
    /// Devices area: the account, the recipe, Lean Windows, virus scanning.
    Guest,
    /// Devices area: starting without a jail.
    Security,
    /// Devices area: Start With This PC.
    Startup,
    /// Storage area: what runs the machine, and its disks from before a switch.
    Backend,
    /// Devices area: the plugins on this PC, and which the machine runs.
    Plugins,
    /// Devices area: Delete, or Remove From Library. Last, as dangerous things are.
    Machine,
}

use CardId::*;

/// The machine's tabs and the cards on each, in order. The Linux app lists the tabs in this order.
pub const PLACEMENT: &[(TabId, &[CardId])] = &[
    (TabId::Overview, &[Token]),
    (TabId::Hardware, &[Processor, Gpu, VideoMemory, CardShare, Sound, Printers, Usb]),
    (TabId::Display, &[Screen, Viewer, GraphicsTuning]),
    (TabId::Storage, &[Disk, Snapshots, VirtualDisks, HostDrives, Disc, Copies]),
    (TabId::Network, &[NetworkMode, Forwards, NetworkAdvanced]),
    (TabId::Sharing, &[Sharing, RemoteView, RemoteAccess, Mcp]),
    (TabId::Apps, &[Apps]),
    (TabId::Plugins, &[Plugins]),
    (TabId::Advanced, &[Icon, Guest, Security, Startup, Backend, Machine]),
];

/// The tabs, in the table's order.
pub fn tabs() -> Vec<TabId> {
    PLACEMENT.iter().map(|(tab, _)| *tab).collect()
}

/// The tab a card is on and its place there, `None` for a card the table doesn't place.
pub fn placed(card: CardId) -> Option<(TabId, usize)> {
    PLACEMENT
        .iter()
        .find_map(|(tab, cards)| cards.iter().position(|found| *found == card).map(|at| (*tab, at)))
}

/// The tab a card is on.
pub fn tab_of(card: CardId) -> Option<TabId> {
    placed(card).map(|(tab, _)| tab)
}

/// Whether the areas give machine `m` this card: what `sections` would draw, without drawing it.
pub fn has(m: &MachineVm, card: CardId) -> bool {
    let (display, storage, network, devices) =
        (&m.areas.display, &m.areas.storage, &m.areas.network, &m.areas.devices);
    match card {
        Token => network.token.is_some(),
        Icon => devices.icon.is_some(),
        Processor => devices.processor.is_some(),
        Gpu => display.gpu.is_some(),
        VideoMemory => devices.video_memory.is_some(),
        CardShare => network.card_share.as_ref().is_some_and(|cards| !cards.is_empty()),
        Sound => devices.sound.is_some(),
        Printers => devices.printers.is_some(),
        Usb => devices.usb.is_some(),
        Screen => display.screen.is_some() || display.rate.is_some() || !display.display_rows.is_empty(),
        Viewer => display.viewer.is_some(),
        GraphicsTuning => display.graphics.is_some(),
        Disk => storage.disk.is_some(),
        Snapshots => storage.snapshots.is_some(),
        VirtualDisks => storage.extra_disks.is_some(),
        HostDrives => storage.drives.is_some(),
        Disc => storage.disc.is_some(),
        Copies => storage.copies.is_some(),
        NetworkMode => network.network.is_some(),
        Forwards => network.forwards.is_some(),
        NetworkAdvanced => network.advanced.is_some(),
        Sharing => network.sharing.is_some(),
        RemoteView => network.remote_view.is_some(),
        RemoteAccess => network.remote_access.is_some(),
        Mcp => network.mcp.is_some(),
        Apps => devices.apps.is_some(),
        Guest => devices.guest.is_some(),
        Security => devices.security.is_some(),
        Startup => devices.startup.is_some(),
        Backend => storage.backend.is_some(),
        Plugins => devices.plugins.is_some(),
        Machine => devices.machine.is_some(),
    }
}

/// The tabs offered for machine `m`: Overview, which the window draws itself, and each tab the areas
/// give it a card on, in the table's order.
pub fn tabs_for(m: &MachineVm) -> Vec<TabId> {
    PLACEMENT
        .iter()
        .filter(|(tab, cards)| *tab == TabId::Overview || cards.iter().any(|card| has(m, *card)))
        .map(|(tab, _)| *tab)
        .collect()
}

/// Whether `tab` has any of `cards`: what a host's look that serves those cards asks before it runs.
pub fn shows_any(tab: TabId, cards: &[CardId]) -> bool {
    cards.iter().any(|card| tab_of(*card) == Some(tab))
}

impl Cards {
    /// Draws `card` when it is on `tab`: `make` runs only then, and `None` from it draws nothing.
    pub fn put<E: IntoElement>(&mut self, tab: TabId, card: CardId, make: impl FnOnce() -> Option<E>) {
        self.put_all(tab, card, || make().map(IntoElement::into_any_element).into_iter().collect());
    }

    /// [`Cards::put`] for a card that is drawn as several, kept together in their order.
    pub fn put_all(&mut self, tab: TabId, card: CardId, make: impl FnOnce() -> Vec<AnyElement>) {
        if let Some((on, at)) = placed(card)
            && on == tab
        {
            for element in make() {
                self.push(at as u32, element);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_card_is_on_one_tab_and_each_tab_once() {
        let all: Vec<CardId> = PLACEMENT.iter().flat_map(|(_, cards)| cards.iter().copied()).collect();
        for card in &all {
            assert_eq!(all.iter().filter(|found| *found == card).count(), 1, "{card:?}");
        }
        let tabs = tabs();
        for tab in &tabs {
            assert_eq!(tabs.iter().filter(|found| *found == tab).count(), 1, "{tab:?}");
        }
        assert_eq!(placed(Icon), Some((TabId::Advanced, 0)));
        assert_eq!(placed(Plugins), Some((TabId::Plugins, 0)));
        assert_eq!(placed(Machine), Some((TabId::Advanced, 5)), "dangerous things come last");
    }
}
