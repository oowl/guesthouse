// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A Linux host's network cards beside the first Kosm-Bus hub: virtio cards for a guest without Kosm-Net,
//! and the private link's card, which is of the same make as the first one.

use std::sync::Arc;

use super::{MachineConfig, PciSlotPlan};
use crate::mem::GuestMemory;
use crate::pci::{KosmBusPci, PciBdf, PciBus};
use crate::traits::{IoeventRegistry, IrqChip, Stage2Mapper};
use crate::virtio::{HelperNetCard, VirtioPciDevice};

/// Puts the virtio cards the machine is to have on the bus, each connected to its own net helper. Their
/// threads are started with [`start`].
pub(super) fn add_virtio(
    cfg: &MachineConfig,
    slots: &PciSlotPlan,
    bus: &PciBus,
    mem: &Arc<GuestMemory>,
    irq_of: impl Fn(PciBdf) -> Arc<dyn IrqChip>,
) -> Result<Vec<Arc<HelperNetCard>>, String> {
    if cfg.kosm_net_active() {
        return Ok(Vec::new());
    }
    let first = (slots.net_bdf, &cfg.net_helper_sock, Some(cfg.mac), "--net-helper-sock");
    let link = (slots.link_net_bdf, &cfg.link_net_helper_sock, cfg.link_net_mac, "--link-net-helper-sock");
    let mut cards = Vec::new();
    for (bdf, helper, mac, flag) in [first, link] {
        let (Some(bdf), Some(helper), Some(mac)) = (bdf, helper, mac) else { continue };
        let card = HelperNetCard::connect(&cfg.run_dir, helper, mac, cfg.mtu, cfg.net_host_loopback)
            .map_err(|e| format!("connect {flag} {}: {e}", helper.display()))?;
        let card = Arc::new(card);
        let device = VirtioPciDevice::new(bdf, card.clone(), Arc::clone(mem), irq_of(bdf));
        bus.add_device(Arc::new(device))?;
        cards.push(card);
    }
    Ok(cards)
}

pub(super) fn start(cards: &[Arc<HelperNetCard>]) -> std::io::Result<()> {
    cards.iter().try_for_each(|card| card.start_worker())
}

/// The private link of a guest with Kosm-Net: a second hub with nothing but a network card.
pub(super) fn add_kosm_link(
    cfg: &MachineConfig,
    slots: &PciSlotPlan,
    bus: &PciBus,
    clock_offset: Arc<dyn Fn() -> u64 + Send + Sync>,
    irq_of: impl Fn(PciBdf) -> Arc<dyn IrqChip>,
    stage2: &Arc<dyn Stage2Mapper>,
    ioevent: &Arc<dyn IoeventRegistry>,
) -> Result<Option<Arc<KosmBusPci>>, String> {
    let link = (slots.link_net_bdf, &cfg.link_net_helper_sock, cfg.link_net_mac);
    let (true, (Some(bdf), Some(helper), Some(mac))) = (cfg.kosm_net_active(), link) else {
        return Ok(None);
    };
    let hub = KosmBusPci::create_private_link(
        bdf,
        cfg.run_dir.clone(),
        mac,
        helper,
        clock_offset,
        irq_of(bdf),
        Arc::clone(stage2),
    )
    .map_err(|e| format!("create private link: {e}"))?;
    let hub = Arc::new(hub.with_ioevent(Arc::clone(ioevent)));
    bus.add_device(hub.clone())?;
    Ok(Some(hub))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gic::FakeIrqSink;
    use crate::layout::{RAM_BASE, host_page_size};
    use kosm_bus_host::{NetConfig, NetHelperConfig, NetHelperServer};
    use std::path::{Path, PathBuf};

    const LINK_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x67, 0x68, 0x01];
    /// `1af4:1041` as the first four bytes of a function's config space.
    const VIRTIO_NET: u64 = 0x1041_1af4;

    fn helper(folder: &Path, name: &str) -> (NetHelperServer, PathBuf) {
        let socket_path = folder.join(name);
        let config = NetHelperConfig {
            socket_path: socket_path.clone(),
            net: NetConfig::default(),
            bridge_interface: None,
        };
        (NetHelperServer::start(config).unwrap(), socket_path)
    }

    fn cards_of(cfg: &MachineConfig) -> (PciSlotPlan, PciBus, usize) {
        let slots = PciSlotPlan::from_config(cfg).unwrap();
        let bus = PciBus::new();
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, host_page_size()).unwrap());
        let cards = add_virtio(cfg, &slots, &bus, &mem, |_| Arc::new(FakeIrqSink::new())).unwrap();
        start(&cards).unwrap();
        (slots, bus, cards.len())
    }

    #[test]
    fn a_guest_without_kosm_net_has_virtio_cards_and_nothing_else_moves_for_them() {
        let folder = tempfile::tempdir().unwrap();
        let (_first, first) = helper(folder.path(), "first.sock");
        let (_link, link) = helper(folder.path(), "link.sock");
        let kosm = MachineConfig {
            run_dir: folder.path().to_path_buf(),
            code_path: "/fw/OVMF_CODE.fd".into(),
            vars_path: "/fw/OVMF_VARS.fd".into(),
            kosm_bus: Some("input+stream+net".into()),
            net_helper_sock: Some(first),
            link_net_helper_sock: Some(link),
            link_net_mac: Some(LINK_MAC),
            xhci: Some(true),
            ..MachineConfig::default()
        };
        let virtio = MachineConfig { kosm_bus: Some("input+stream".into()), ..kosm.clone() };
        virtio.validate().unwrap();

        let (with_kosm, _, cards) = cards_of(&kosm);
        assert_eq!(cards, 0, "a guest gets no card of either make beside the other");
        let (slots, bus, cards) = cards_of(&virtio);
        assert_eq!(cards, 2);
        for (bdf, slot) in [(slots.net_bdf, 1), (slots.link_net_bdf, 0x1e)] {
            assert_eq!(bdf, Some(PciBdf::new(0, slot, 0)));
            assert_eq!(bus.config_read(bdf.unwrap(), 0, 4), VIRTIO_NET);
        }
        assert_eq!(PciSlotPlan { net_bdf: None, ..slots }, with_kosm);
    }

    #[test]
    fn no_card_is_made_up_for_a_guest_without_a_helper_or_a_network() {
        let folder = tempfile::tempdir().unwrap();
        let (_first, first) = helper(folder.path(), "first.sock");
        let without = MachineConfig { run_dir: folder.path().to_path_buf(), ..MachineConfig::default() };
        assert_eq!(cards_of(&without).2, 0);
        let off = MachineConfig { no_net: true, net_helper_sock: Some(first), ..without };
        assert_eq!(cards_of(&off).2, 0);
    }

    #[test]
    fn a_helper_that_is_not_there_stops_the_start() {
        let cfg =
            MachineConfig { net_helper_sock: Some("/nowhere/net.sock".into()), ..MachineConfig::default() };
        let slots = PciSlotPlan::from_config(&cfg).unwrap();
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, host_page_size()).unwrap());
        let refused = add_virtio(&cfg, &slots, &PciBus::new(), &mem, |_| Arc::new(FakeIrqSink::new()));
        let Err(why) = refused else { panic!("the machine would start without its network") };
        assert!(why.contains("--net-helper-sock /nowhere/net.sock"), "{why}");
    }
}
