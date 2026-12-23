// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The machine's layout, its kernel and its device tree.

use super::*;

#[derive(Clone, Debug)]
pub struct Arm64KvmPlatformPlan {
    pub ipa: Arm64IpaLayout,
    pub vm_type: Option<u32>,
    pub acpi: Option<AcpiConfig>,
    pub dtb: DtbConfig,
    pub firmware: bool,
    pub cpu_affinity: Vec<Option<usize>>,
    pub kosm_bdf: Option<PciBdf>,
    pub disk_bdfs: Vec<PciBdf>,
    pub(super) slots: PciSlotPlan,
}

pub fn plan_arm64_kvm_platform(
    cfg: &MachineConfig,
    host_ipa_bits: u32,
    host_page_size: usize,
) -> Result<Arm64KvmPlatformPlan, String> {
    if cfg.hyperv == HypervMode::On {
        return Err("--hyperv on needs an x86-64 host, this one is ARM64".into());
    }
    let firmware = !cfg.code_path.as_os_str().is_empty();
    if cfg.code_path.as_os_str().is_empty() != cfg.vars_path.as_os_str().is_empty() {
        return Err("ARM64 UEFI requires --code and --vars together".into());
    }
    if !firmware && cfg.kernel.is_none() {
        return Err("ARM64 requires --code and --vars or a direct --kernel Image".into());
    }
    if cfg.append.as_ref().is_some_and(|s| s.contains('\0') || s.len() >= MAX_CMDLINE_BYTES) {
        return Err("invalid --append (embedded NUL or excessive length)".into());
    }
    cfg.validate()?;
    if cfg.camera_sock.is_some() && !cfg.xhci_active() {
        return Err("--camera-sock requires xHCI".into());
    }
    if cfg.ipa_bits.is_some() {
        return Err(IPA_BITS_ON_KVM.into());
    }
    if cfg.has_any_gpupv_option() {
        return Err("ARM64 KVM GPU-PV requires a Hyper-V transport".into());
    }
    let ram_size = cfg.memory_mb.checked_mul(1 << 20).ok_or("--memory-mb overflow")?;
    let high_mmio = cfg.nvfwd_sock.is_some()
        || cfg.virgl_sock.is_some()
        || cfg.kosm_bus.is_some()
        || cfg.link_net_helper_sock.is_some();
    let bits = select_ipa_bits(host_ipa_bits, ram_size, high_mmio).map_err(|e| e.to_string())?;
    let ipa =
        validate_arm64_memory_config(ram_size, cfg.cpus, bits, host_page_size).map_err(|e| e.to_string())?;
    let mut slots = PciSlotPlan::from_config(cfg)?;
    // The virtio card is the net helper's. There is no in-process VirtIO NAT frontend.
    slots.net_bdf = slots.net_bdf.filter(|_| cfg.net_helper_sock.is_some());
    let disk_bdfs = slots.primary_disk_bdf.into_iter().chain(slots.extra_disk_bdfs.iter().copied()).collect();
    let cpu_affinity = cfg
        .cpu_pin
        .as_deref()
        .map(arm64_cpu_affinity)
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    Ok(Arm64KvmPlatformPlan {
        ipa,
        vm_type: vm_type_for_ipa(host_ipa_bits, bits),
        acpi: cfg.acpi.then_some(AcpiConfig {
            num_cpus: cfg.cpus,
            ram_size,
            tpm_enabled: cfg.tpm_enabled(),
            gic_msi: AcpiGicMsiMode::Its { its_id: 0, base_addr: ipa.vgic.its_base },
            ipa_layout: ipa.guest_layout(),
            hyperv: None,
        }),
        dtb: DtbConfig {
            num_vcpus: cfg.cpus,
            ram_size,
            bootargs: cfg.append.clone(),
            kaslr_seed: None,
            ipa_layout: ipa.guest_layout(),
        },
        firmware,
        cpu_affinity,
        kosm_bdf: cfg.kosm_bus.as_ref().map(|_| PciBdf::new(0, slots.pvg_slot, 1)),
        disk_bdfs,
        slots,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64BootInfo {
    pub entry_pc: u64,
    pub dtb_gpa: u64,
    pub initrd: Option<(u64, u64)>,
}

pub(super) fn read_image(path: &Path, label: &str, limit: usize) -> Result<Vec<u8>, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("open {label} {}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("stat {label}: {e}"))?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(format!("{label} must be a regular file of at most {limit} bytes"));
    }
    let mut bytes = vec![0; meta.len() as usize];
    file.read_exact(&mut bytes).map_err(|e| format!("read {label}: {e}"))?;
    Ok(bytes)
}

/// Linux Documentation/arch/arm64/booting.rst. Keep the 2 MiB DTB reservation
/// after the effective kernel size, including BSS. The initrd and Image must
/// fit in one 1 GiB aligned 32 GiB window.
pub fn load_arm64_linux_image(
    mem: &GuestMemory,
    image: &[u8],
    initrd: Option<&[u8]>,
) -> Result<Arm64BootInfo, String> {
    if image.len() < 64 || image[56..60] != *b"ARM\x64" {
        return Err("--kernel requires an uncompressed arm64 Linux Image".into());
    }
    let field = |off: usize| u64::from_le_bytes(image[off..off + 8].try_into().unwrap());
    let image_size = field(16);
    let offset = if image_size == 0 { 0x80000 } else { field(8) };
    if field(24) & 1 != 0 || !offset.is_multiple_of(4) {
        return Err("unsupported big-endian Image or misaligned text_offset".into());
    }
    let entry_pc = RAM_BASE.checked_add(offset).ok_or("kernel address overflow")?;
    let size =
        if image_size == 0 { (image.len() as u64).max(32 << 20) } else { image_size.max(image.len() as u64) };
    let dtb_gpa = entry_pc
        .checked_add(size)
        .and_then(|end| end.checked_next_multiple_of(DTB_MAX_SIZE as u64))
        .ok_or("kernel size overflow")?;
    let end = dtb_gpa
        .checked_add(DTB_MAX_SIZE as u64)
        .filter(|&end| end <= mem.end_ipa())
        .ok_or("insufficient RAM for ARM64 Image and DTB")?;
    let initrd = initrd
        .filter(|image| !image.is_empty())
        .map(|data| {
            let limit = mem.end_ipa().min(RAM_BASE + (32 << 30));
            let addr = limit
                .checked_sub(data.len() as u64)
                .map(|p| p & !0xffff)
                .filter(|&p| p >= end)
                .ok_or("initrd overlaps Image or DTB")?;
            mem.write_bytes(addr, data).ok_or("write ARM64 initrd")?;
            Ok::<_, String>((addr, addr + data.len() as u64))
        })
        .transpose()?;
    mem.write_bytes(entry_pc, image).ok_or("write ARM64 Image")?;
    Ok(Arm64BootInfo { entry_pc, dtb_gpa, initrd })
}

const PHANDLE_ITS: u32 = 0x8002;

/// Use the shared FDT v17 encoder. The HVF-specific tree advertises a GICv2m
/// frame, whereas this PCI host maps all 16 requester-ID bits to a single ITS.
pub(super) fn build_arm64_kvm_dtb(
    plan: &Arm64KvmPlatformPlan,
    boot: Arm64BootInfo,
    tpm: bool,
) -> Result<Vec<u8>, String> {
    let cfg = &plan.dtb;
    let mut fdt = FdtBuilder::new();
    fdt.begin_node("");
    fdt.prop_string("compatible", "linux,dummy-virt");
    fdt.prop_string("model", "Guesthouse ARM64 KVM");
    fdt.prop_u32("#address-cells", 2);
    fdt.prop_u32("#size-cells", 2);
    fdt.prop_u32("interrupt-parent", PHANDLE_GIC);
    fdt.prop_empty("dma-coherent");

    fdt.begin_node("chosen");
    fdt.prop_string("stdout-path", "/pl011@9000000");
    if let Some(args) = &cfg.bootargs {
        fdt.prop_string("bootargs", args);
    }
    if let Some(seed) = cfg.kaslr_seed {
        fdt.prop_u64("kaslr-seed", seed);
    }
    if let Some((start, end)) = boot.initrd {
        fdt.prop_u64("linux,initrd-start", start);
        fdt.prop_u64("linux,initrd-end", end);
    }
    fdt.end_node();

    fdt.begin_node("aliases");
    fdt.prop_string("serial0", "/pl011@9000000");
    fdt.end_node();

    fdt.begin_node("psci");
    fdt.prop_string_list("compatible", &["arm,psci-1.0", "arm,psci-0.2"]);
    fdt.prop_string("method", "hvc");
    fdt.end_node();

    fdt.begin_node("cpus");
    fdt.prop_u32("#address-cells", 1);
    fdt.prop_u32("#size-cells", 0);
    for cpu in 0..cfg.num_vcpus {
        let mpidr = arm64_kvm_mpidr(cpu);
        fdt.begin_node(&format!("cpu@{mpidr:x}"));
        fdt.prop_string("device_type", "cpu");
        fdt.prop_string("compatible", "arm,arm-v8");
        fdt.prop_string("enable-method", "psci");
        fdt.prop_u32("reg", mpidr as u32);
        fdt.end_node();
    }
    fdt.end_node();

    fdt.begin_node(&format!("memory@{RAM_BASE:x}"));
    fdt.prop_string("device_type", "memory");
    fdt.prop_reg_pairs(&[(RAM_BASE, cfg.ram_size)]);
    fdt.end_node();

    fdt.begin_node("apb-pclk");
    fdt.prop_string("compatible", "fixed-clock");
    fdt.prop_u32("#clock-cells", 0);
    fdt.prop_u32("clock-frequency", 24_000_000);
    fdt.prop_string("clock-output-names", "clk24mhz");
    fdt.prop_u32("phandle", PHANDLE_APB_PCLK);
    fdt.end_node();

    let gic = plan.ipa.vgic;
    fdt.begin_node(&format!("intc@{:x}", gic.dist_base));
    fdt.prop_string("compatible", "arm,gic-v3");
    fdt.prop_u32("#interrupt-cells", 3);
    fdt.prop_u32("#address-cells", 2);
    fdt.prop_u32("#size-cells", 2);
    fdt.prop_u32("#redistributor-regions", 1);
    fdt.prop_empty("ranges");
    fdt.prop_empty("interrupt-controller");
    fdt.prop_reg_pairs(&[(gic.dist_base, gic.dist_size), (gic.redist_base, gic.redist_size)]);
    fdt.prop_u32("phandle", PHANDLE_GIC);
    fdt.begin_node(&format!("its@{:x}", gic.its_base));
    fdt.prop_string("compatible", "arm,gic-v3-its");
    fdt.prop_empty("msi-controller");
    fdt.prop_u32("#msi-cells", 1);
    fdt.prop_reg_pairs(&[(gic.its_base, gic.its_size)]);
    fdt.prop_u32("phandle", PHANDLE_ITS);
    fdt.end_node();
    fdt.end_node();

    fdt.begin_node("timer");
    fdt.prop_string("compatible", "arm,armv8-timer");
    fdt.prop_empty("always-on");
    let timers = [INTID_TIMER_S_EL1, INTID_TIMER_NS_EL1, INTID_TIMER_VIRT, INTID_TIMER_NS_EL2];
    fdt.prop_cells("interrupts", &timers.map(|id| [1, intid_to_dt_ppi(id), 4]).concat());
    fdt.end_node();

    for (name, base, len, irq) in [
        ("pl011", PL011_BASE, PL011_SIZE, INTID_PL011),
        ("pl031", PL031_BASE, PL031_SIZE, INTID_PL031),
        ("pl061", GED_BASE, GED_SIZE, INTID_GED),
    ] {
        fdt.begin_node(&format!("{name}@{base:x}"));
        fdt.prop_string_list("compatible", &[&format!("arm,{name}"), "arm,primecell"]);
        fdt.prop_reg_pairs(&[(base, len)]);
        fdt.prop_cells("interrupts", &[0, intid_to_dt_spi(irq), 4]);
        if base == PL011_BASE {
            fdt.prop_cells("clocks", &[PHANDLE_APB_PCLK, PHANDLE_APB_PCLK]);
            fdt.prop_string_list("clock-names", &["uartclk", "apb_pclk"]);
        } else {
            fdt.prop_u32("clocks", PHANDLE_APB_PCLK);
            fdt.prop_string("clock-names", "apb_pclk");
        }
        if base == GED_BASE {
            fdt.prop_empty("gpio-controller");
            fdt.prop_u32("#gpio-cells", 2);
            fdt.prop_empty("interrupt-controller");
            fdt.prop_u32("#interrupt-cells", 2);
            fdt.prop_u32("phandle", PHANDLE_GPIO);
        }
        fdt.end_node();
    }
    fdt.begin_node("gpio-keys");
    fdt.prop_string("compatible", "gpio-keys");
    fdt.begin_node("poweroff");
    fdt.prop_u32("linux,code", 116);
    fdt.prop_cells("gpios", &[PHANDLE_GPIO, 3, 0]);
    fdt.end_node();
    fdt.end_node();

    fdt.begin_node(&format!("fw-cfg@{FW_CFG_BASE:x}"));
    fdt.prop_string("compatible", "qemu,fw-cfg-mmio");
    fdt.prop_empty("dma-coherent");
    fdt.prop_reg_pairs(&[(FW_CFG_BASE, FW_CFG_DT_SIZE)]);
    fdt.end_node();
    if plan.firmware {
        fdt.begin_node(&format!("flash@{PFLASH0_BASE:x}"));
        fdt.prop_string("compatible", "cfi-flash");
        fdt.prop_u32("bank-width", 4);
        fdt.prop_reg_pairs(&[(PFLASH0_BASE, PFLASH0_SIZE), (PFLASH1_BASE, PFLASH1_SIZE)]);
        fdt.end_node();
    }
    if tpm {
        fdt.begin_node(&format!("tpm@{TPM_CRB_BASE:x}"));
        fdt.prop_string("compatible", "tcg,tpm-crb");
        fdt.prop_reg_pairs(&[(TPM_CRB_BASE, TPM_CRB_SIZE)]);
        fdt.end_node();
    }
    fdt.begin_node(&format!("pcie@{PCIE_ECAM_BASE:x}"));
    fdt.prop_string("compatible", "pci-host-ecam-generic");
    fdt.prop_string("device_type", "pci");
    fdt.prop_empty("dma-coherent");
    fdt.prop_u32("#address-cells", 3);
    fdt.prop_u32("#size-cells", 2);
    fdt.prop_u32("#interrupt-cells", 1);
    fdt.prop_u32("linux,pci-domain", 0);
    fdt.prop_cells("bus-range", &[0, 255]);
    fdt.prop_reg_pairs(&[(PCIE_ECAM_BASE, PCIE_ECAM_SIZE)]);
    fdt.prop_cells("msi-map", &[0, PHANDLE_ITS, 0, 0x10000]);
    let mut ranges = Vec::new();
    for (space, base, size) in [
        (0x0200_0000, PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE),
        (0x0300_0000, plan.ipa.mmio64_base, plan.ipa.mmio64_size),
    ] {
        ranges.push(space);
        for value in [base, base, size] {
            ranges.extend([(value >> 32) as u32, value as u32]);
        }
    }
    fdt.prop_cells("ranges", &ranges);
    let mut interrupts = Vec::new();
    for slot in 0..4 {
        for pin in 0..4 {
            let spi = intid_to_dt_spi(INTID_PCIE_INTA + (slot + pin) % 4);
            interrupts.extend([slot << 11, 0, 0, pin + 1, PHANDLE_GIC, 0, 0, 0, spi, 4]);
        }
    }
    fdt.prop_cells("interrupt-map", &interrupts);
    fdt.prop_cells("interrupt-map-mask", &[0x1800, 0, 0, 7]);
    fdt.end_node();
    fdt.end_node();
    let blob = fdt.finish();
    if blob.len() > DTB_MAX_SIZE {
        return Err("ARM64 DTB exceeds its 2 MiB reservation".into());
    }
    Ok(blob)
}
