// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Self-contained Flattened Device Tree (FDT v17) binary builder for EDK2 `ArmVirtQemu`
//! and Linux ARM64 guests running on `guesthouse-vmm`.

use std::collections::BTreeMap;

use crate::layout::{
    DTB_MAX_SIZE, FW_CFG_BASE, FW_CFG_DT_SIZE, GED_BASE, GED_SIZE, GICD_BASE, GICD_SIZE, GICM_BASE,
    GICM_SIZE, GICR_BASE, GICR_SIZE, INTID_GED, INTID_PCIE_INTA, INTID_PL011, INTID_PL031,
    INTID_TIMER_NS_EL1, INTID_TIMER_NS_EL2, INTID_TIMER_S_EL1, INTID_TIMER_VIRT, IpaLayout, MSI_INTID_BASE,
    MSI_INTID_COUNT, PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, PFLASH0_BASE, PFLASH0_SIZE, PFLASH1_BASE,
    PFLASH1_SIZE, PL011_BASE, PL011_SIZE, PL031_BASE, PL031_SIZE, RAM_BASE, intid_to_dt_ppi, intid_to_dt_spi,
};

/// Standard FDT magic number (`0xd00dfeed`).
pub const FDT_MAGIC: u32 = 0xd00d_feed;
/// FDT format version emitted by this builder.
pub const FDT_VERSION: u32 = 17;
/// Last compatible FDT version.
pub const FDT_LAST_COMP_VERSION: u32 = 16;

const FDT_BEGIN_NODE: u32 = 0x0000_0001;
const FDT_END_NODE: u32 = 0x0000_0002;
const FDT_PROP: u32 = 0x0000_0003;
const FDT_END: u32 = 0x0000_0009;

/// Fixed phandle for `/apb-pclk`.
pub const PHANDLE_APB_PCLK: u32 = 0x8000;
/// Fixed phandle for `/intc@8000000`.
pub const PHANDLE_GIC: u32 = 0x8001;
/// Fixed phandle for `/intc@8000000/v2m@8020000`.
pub const PHANDLE_V2M: u32 = 0x8002;
/// Fixed phandle for `/pl061@9080000` GPIO controller.
pub const PHANDLE_GPIO: u32 = 0x8003;

const GIC_FDT_IRQ_TYPE_SPI: u32 = 0;
const GIC_FDT_IRQ_TYPE_PPI: u32 = 1;
const GIC_FDT_IRQ_FLAGS_LEVEL_HI: u32 = 4;

const FDT_PCI_RANGE_MMIO32: u32 = 0x0200_0000;
const FDT_PCI_RANGE_MMIO64: u32 = 0x0300_0000;

/// Machine geometry parameters encoded into the guest DTB.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DtbConfig {
    /// Number of vCPUs (`1..=64`).
    pub num_vcpus: u32,
    /// Guest RAM size in bytes starting at [`RAM_BASE`] (`0x4000_0000`).
    pub ram_size: u64,
    /// Optional kernel command line placed in `/chosen/bootargs`.
    pub bootargs: Option<String>,
    /// Optional 64-bit random seed placed in `/chosen/kaslr-seed`.
    pub kaslr_seed: Option<u64>,
    /// Host-selected IPA memory map (`IPA36` or `IPA40`).
    pub ipa_layout: IpaLayout,
}

/// Low-level FDT v17 binary encoder.
///
/// Callers emit properties of a node before beginning any child subnodes, matching the
/// Devicetree Specification v0.4 section 5.4.1.
pub struct FdtBuilder {
    struct_buf: Vec<u8>,
    strings_buf: Vec<u8>,
    string_offsets: BTreeMap<String, u32>,
}

impl Default for FdtBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl FdtBuilder {
    pub fn new() -> Self {
        Self {
            struct_buf: Vec::with_capacity(4096),
            strings_buf: Vec::with_capacity(512),
            string_offsets: BTreeMap::new(),
        }
    }

    fn intern_string(&mut self, name: &str) -> u32 {
        if let Some(&off) = self.string_offsets.get(name) {
            return off;
        }
        let off = self.strings_buf.len() as u32;
        self.strings_buf.extend_from_slice(name.as_bytes());
        self.strings_buf.push(0);
        self.string_offsets.insert(name.to_owned(), off);
        off
    }

    fn push_u32(&mut self, val: u32) {
        self.struct_buf.extend_from_slice(&val.to_be_bytes());
    }

    fn align4(&mut self) {
        while !self.struct_buf.len().is_multiple_of(4) {
            self.struct_buf.push(0);
        }
    }

    /// Begin a device tree node (`""` for the root node `/`).
    pub fn begin_node(&mut self, name: &str) {
        self.push_u32(FDT_BEGIN_NODE);
        self.struct_buf.extend_from_slice(name.as_bytes());
        self.struct_buf.push(0);
        self.align4();
    }

    /// End the currently open device tree node.
    pub fn end_node(&mut self) {
        self.push_u32(FDT_END_NODE);
    }

    /// Append a raw byte property.
    pub fn prop_bytes(&mut self, name: &str, data: &[u8]) {
        let nameoff = self.intern_string(name);
        self.push_u32(FDT_PROP);
        self.push_u32(data.len() as u32);
        self.push_u32(nameoff);
        self.struct_buf.extend_from_slice(data);
        self.align4();
    }

    /// Append an empty (boolean) property.
    pub fn prop_empty(&mut self, name: &str) {
        self.prop_bytes(name, &[]);
    }

    /// Append a single NUL-terminated string property.
    pub fn prop_string(&mut self, name: &str, value: &str) {
        let mut bytes = Vec::with_capacity(value.len() + 1);
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
        self.prop_bytes(name, &bytes);
    }

    /// Append a NUL-separated list of strings (such as `compatible` or `clock-names`).
    pub fn prop_string_list(&mut self, name: &str, values: &[&str]) {
        let cap: usize = values.iter().map(|s| s.len() + 1).sum();
        let mut bytes = Vec::with_capacity(cap);
        for s in values {
            bytes.extend_from_slice(s.as_bytes());
            bytes.push(0);
        }
        self.prop_bytes(name, &bytes);
    }

    /// Append a single big-endian 32-bit cell property.
    pub fn prop_u32(&mut self, name: &str, val: u32) {
        self.prop_bytes(name, &val.to_be_bytes());
    }

    /// Append a big-endian 64-bit property (two 32-bit cells).
    pub fn prop_u64(&mut self, name: &str, val: u64) {
        self.prop_bytes(name, &val.to_be_bytes());
    }

    /// Append a slice of big-endian 32-bit cells.
    pub fn prop_cells(&mut self, name: &str, cells: &[u32]) {
        let mut bytes = Vec::with_capacity(cells.len() * 4);
        for &c in cells {
            bytes.extend_from_slice(&c.to_be_bytes());
        }
        self.prop_bytes(name, &bytes);
    }

    /// Append a `reg` property consisting of `(base, size)` 64-bit address/size pairs.
    pub fn prop_reg_pairs(&mut self, pairs: &[(u64, u64)]) {
        let mut cells = Vec::with_capacity(pairs.len() * 4);
        for &(base, size) in pairs {
            cells.push((base >> 32) as u32);
            cells.push(base as u32);
            cells.push((size >> 32) as u32);
            cells.push(size as u32);
        }
        self.prop_cells("reg", &cells);
    }

    /// Finalize and return the complete FDT v17 binary blob.
    pub fn finish(mut self) -> Vec<u8> {
        self.push_u32(FDT_END);

        let header_size = 40u32;
        let off_mem_rsvmap = header_size; // 40 is 8-byte aligned
        let mem_rsvmap_size = 16u32; // empty (0, 0) terminator entry
        let off_dt_struct = off_mem_rsvmap + mem_rsvmap_size; // 56 (4-byte aligned)
        let size_dt_struct = self.struct_buf.len() as u32;
        let off_dt_strings = off_dt_struct + size_dt_struct;
        let size_dt_strings = self.strings_buf.len() as u32;
        let raw_total = off_dt_strings + size_dt_strings;
        let totalsize = raw_total.next_multiple_of(8);

        let mut blob = Vec::with_capacity(totalsize as usize);
        blob.extend_from_slice(&FDT_MAGIC.to_be_bytes());
        blob.extend_from_slice(&totalsize.to_be_bytes());
        blob.extend_from_slice(&off_dt_struct.to_be_bytes());
        blob.extend_from_slice(&off_dt_strings.to_be_bytes());
        blob.extend_from_slice(&off_mem_rsvmap.to_be_bytes());
        blob.extend_from_slice(&FDT_VERSION.to_be_bytes());
        blob.extend_from_slice(&FDT_LAST_COMP_VERSION.to_be_bytes());
        blob.extend_from_slice(&0u32.to_be_bytes()); // boot_cpuid_phys = 0
        blob.extend_from_slice(&size_dt_strings.to_be_bytes());
        blob.extend_from_slice(&size_dt_struct.to_be_bytes());

        // Empty memory reservation block (16 zero bytes)
        blob.extend_from_slice(&[0u8; 16]);
        // Structure block
        blob.extend_from_slice(&self.struct_buf);
        // Strings block
        blob.extend_from_slice(&self.strings_buf);
        // Pad to 8-byte boundary
        blob.resize(totalsize as usize, 0);

        blob
    }
}

/// Build the complete guest Flattened Device Tree (FDT v17) blob matching [`crate::layout`].
pub fn build_guest_dtb(cfg: &DtbConfig) -> Result<Vec<u8>, String> {
    if cfg.num_vcpus == 0 {
        return Err("DTB requires at least 1 vCPU".to_string());
    }
    if cfg.ram_size == 0 {
        return Err("DTB requires non-zero RAM size".to_string());
    }

    let mut fdt = FdtBuilder::new();

    // Root node `/`
    fdt.begin_node("");
    fdt.prop_string("compatible", "linux,dummy-virt");
    fdt.prop_string("model", "linux,dummy-virt");
    fdt.prop_u32("#address-cells", 2);
    fdt.prop_u32("#size-cells", 2);
    fdt.prop_u32("interrupt-parent", PHANDLE_GIC);
    fdt.prop_empty("dma-coherent");

    // `/chosen`
    fdt.begin_node("chosen");
    fdt.prop_string("stdout-path", "/pl011@9000000");
    if let Some(ref args) = cfg.bootargs {
        fdt.prop_string("bootargs", args);
    }
    if let Some(seed) = cfg.kaslr_seed {
        fdt.prop_u64("kaslr-seed", seed);
    }
    fdt.end_node();

    // `/aliases`
    fdt.begin_node("aliases");
    fdt.prop_string("serial0", "/pl011@9000000");
    fdt.end_node();

    // `/psci`
    fdt.begin_node("psci");
    fdt.prop_string_list("compatible", &["arm,psci-1.0", "arm,psci-0.2"]);
    fdt.prop_string("method", "hvc");
    fdt.end_node();

    // `/cpus`
    fdt.begin_node("cpus");
    fdt.prop_u32("#address-cells", 1);
    fdt.prop_u32("#size-cells", 0);
    for i in 0..cfg.num_vcpus {
        fdt.begin_node(&format!("cpu@{i}"));
        fdt.prop_string("device_type", "cpu");
        fdt.prop_string("compatible", "arm,arm-v8");
        fdt.prop_string("enable-method", "psci");
        fdt.prop_u32("reg", i);
        fdt.end_node();
    }
    fdt.end_node();

    // `/memory@40000000`
    fdt.begin_node(&format!("memory@{RAM_BASE:x}"));
    fdt.prop_string("device_type", "memory");
    fdt.prop_reg_pairs(&[(RAM_BASE, cfg.ram_size)]);
    fdt.end_node();

    // `/apb-pclk`
    fdt.begin_node("apb-pclk");
    fdt.prop_string("compatible", "fixed-clock");
    fdt.prop_u32("#clock-cells", 0);
    fdt.prop_u32("clock-frequency", 24_000_000);
    fdt.prop_string("clock-output-names", "clk24mhz");
    fdt.prop_u32("phandle", PHANDLE_APB_PCLK);
    fdt.end_node();

    // `/intc@8000000` + child `v2m@8020000`
    fdt.begin_node(&format!("intc@{GICD_BASE:x}"));
    fdt.prop_string("compatible", "arm,gic-v3");
    fdt.prop_u32("#interrupt-cells", 3);
    fdt.prop_u32("#address-cells", 2);
    fdt.prop_u32("#size-cells", 2);
    fdt.prop_u32("#redistributor-regions", 1);
    fdt.prop_empty("ranges");
    fdt.prop_empty("interrupt-controller");
    fdt.prop_reg_pairs(&[(GICD_BASE, GICD_SIZE), (GICR_BASE, GICR_SIZE)]);
    fdt.prop_u32("phandle", PHANDLE_GIC);

    fdt.begin_node(&format!("v2m@{GICM_BASE:x}"));
    fdt.prop_string("compatible", "arm,gic-v2m-frame");
    fdt.prop_empty("msi-controller");
    fdt.prop_reg_pairs(&[(GICM_BASE, GICM_SIZE)]);
    fdt.prop_u32("arm,msi-base-spi", MSI_INTID_BASE);
    fdt.prop_u32("arm,msi-num-spis", MSI_INTID_COUNT);
    fdt.prop_u32("phandle", PHANDLE_V2M);
    fdt.end_node();

    fdt.end_node(); // /intc

    // `/timer` (GICv3 PPI level-high: S-EL1=13, NS-EL1=14, VIRT=11, NS-EL2=10)
    fdt.begin_node("timer");
    fdt.prop_string("compatible", "arm,armv8-timer");
    fdt.prop_empty("always-on");
    fdt.prop_cells(
        "interrupts",
        &[
            GIC_FDT_IRQ_TYPE_PPI,
            intid_to_dt_ppi(INTID_TIMER_S_EL1),
            GIC_FDT_IRQ_FLAGS_LEVEL_HI,
            GIC_FDT_IRQ_TYPE_PPI,
            intid_to_dt_ppi(INTID_TIMER_NS_EL1),
            GIC_FDT_IRQ_FLAGS_LEVEL_HI,
            GIC_FDT_IRQ_TYPE_PPI,
            intid_to_dt_ppi(INTID_TIMER_VIRT),
            GIC_FDT_IRQ_FLAGS_LEVEL_HI,
            GIC_FDT_IRQ_TYPE_PPI,
            intid_to_dt_ppi(INTID_TIMER_NS_EL2),
            GIC_FDT_IRQ_FLAGS_LEVEL_HI,
        ],
    );
    fdt.end_node();

    // `/pl011@9000000`
    fdt.begin_node(&format!("pl011@{PL011_BASE:x}"));
    fdt.prop_string_list("compatible", &["arm,pl011", "arm,primecell"]);
    fdt.prop_reg_pairs(&[(PL011_BASE, PL011_SIZE)]);
    fdt.prop_cells(
        "interrupts",
        &[GIC_FDT_IRQ_TYPE_SPI, intid_to_dt_spi(INTID_PL011), GIC_FDT_IRQ_FLAGS_LEVEL_HI],
    );
    fdt.prop_cells("clocks", &[PHANDLE_APB_PCLK, PHANDLE_APB_PCLK]);
    fdt.prop_string_list("clock-names", &["uartclk", "apb_pclk"]);
    fdt.end_node();

    // `/pl031@9010000`
    fdt.begin_node(&format!("pl031@{PL031_BASE:x}"));
    fdt.prop_string_list("compatible", &["arm,pl031", "arm,primecell"]);
    fdt.prop_reg_pairs(&[(PL031_BASE, PL031_SIZE)]);
    fdt.prop_cells(
        "interrupts",
        &[GIC_FDT_IRQ_TYPE_SPI, intid_to_dt_spi(INTID_PL031), GIC_FDT_IRQ_FLAGS_LEVEL_HI],
    );
    fdt.prop_u32("clocks", PHANDLE_APB_PCLK);
    fdt.prop_string("clock-names", "apb_pclk");
    fdt.end_node();

    // `/fw-cfg@9020000`
    fdt.begin_node(&format!("fw-cfg@{FW_CFG_BASE:x}"));
    fdt.prop_string("compatible", "qemu,fw-cfg-mmio");
    fdt.prop_empty("dma-coherent");
    fdt.prop_reg_pairs(&[(FW_CFG_BASE, FW_CFG_DT_SIZE)]);
    fdt.end_node();

    // `/pl061@9080000` (PL061 GPIO controller for graceful poweroff button)
    fdt.begin_node(&format!("pl061@{GED_BASE:x}"));
    fdt.prop_string_list("compatible", &["arm,pl061", "arm,primecell"]);
    fdt.prop_reg_pairs(&[(GED_BASE, GED_SIZE)]);
    fdt.prop_cells(
        "interrupts",
        &[GIC_FDT_IRQ_TYPE_SPI, intid_to_dt_spi(INTID_GED), GIC_FDT_IRQ_FLAGS_LEVEL_HI],
    );
    fdt.prop_empty("gpio-controller");
    fdt.prop_u32("#gpio-cells", 2);
    fdt.prop_empty("interrupt-controller");
    fdt.prop_u32("#interrupt-cells", 2);
    fdt.prop_u32("clocks", PHANDLE_APB_PCLK);
    fdt.prop_string("clock-names", "apb_pclk");
    fdt.prop_u32("phandle", PHANDLE_GPIO);
    fdt.end_node();

    // `/gpio-keys` (KEY_POWER = 116 on PL061 pin 3, active-high)
    fdt.begin_node("gpio-keys");
    fdt.prop_string("compatible", "gpio-keys");
    fdt.begin_node("poweroff");
    fdt.prop_string("label", "GPIO Key Poweroff");
    fdt.prop_u32("linux,code", 116);
    fdt.prop_cells("gpios", &[PHANDLE_GPIO, 3, 0]);
    fdt.end_node();
    fdt.end_node();

    // `/flash@0`
    fdt.begin_node(&format!("flash@{PFLASH0_BASE:x}"));
    fdt.prop_string("compatible", "cfi-flash");
    fdt.prop_u32("bank-width", 4);
    fdt.prop_reg_pairs(&[(PFLASH0_BASE, PFLASH0_SIZE), (PFLASH1_BASE, PFLASH1_SIZE)]);
    fdt.end_node();

    let ecam_base = cfg.ipa_layout.pcie_ecam_base;
    let ecam_size = cfg.ipa_layout.pcie_ecam_size;
    let mmio64_base = cfg.ipa_layout.pcie_mmio64_base;
    let mmio64_size = cfg.ipa_layout.pcie_mmio64_size;
    fdt.begin_node(&format!("pcie@{ecam_base:x}"));
    fdt.prop_string("compatible", "pci-host-ecam-generic");
    fdt.prop_string("device_type", "pci");
    fdt.prop_empty("dma-coherent");
    fdt.prop_u32("#address-cells", 3);
    fdt.prop_u32("#size-cells", 2);
    fdt.prop_u32("#interrupt-cells", 1);
    fdt.prop_u32("linux,pci-domain", 0);
    fdt.prop_cells("bus-range", &[0, 255]);
    fdt.prop_reg_pairs(&[(ecam_base, ecam_size)]);
    fdt.prop_u32("msi-parent", PHANDLE_V2M);
    // Ranges: 32-bit MMIO + 64-bit prefetchable MMIO (7 cells each).
    fdt.prop_cells(
        "ranges",
        &[
            FDT_PCI_RANGE_MMIO32,
            (PCIE_MMIO32_BASE >> 32) as u32,
            PCIE_MMIO32_BASE as u32,
            (PCIE_MMIO32_BASE >> 32) as u32,
            PCIE_MMIO32_BASE as u32,
            (PCIE_MMIO32_SIZE >> 32) as u32,
            PCIE_MMIO32_SIZE as u32,
            FDT_PCI_RANGE_MMIO64,
            (mmio64_base >> 32) as u32,
            mmio64_base as u32,
            (mmio64_base >> 32) as u32,
            mmio64_base as u32,
            (mmio64_size >> 32) as u32,
            mmio64_size as u32,
        ],
    );

    // 4-slot swizzled INTx mapping: INTA..INTD -> GIC SPIs 36..39 (DT SPIs 4..7).
    // Parent `/intc` has `#address-cells = <2>`, `#interrupt-cells = <3>`, so each entry has
    // 10 cells: `[devfn<<8, 0, 0, pin, PHANDLE_GIC, 0, 0, GIC_SPI, dt_spi, LEVEL_HI]`.
    let first_dt_spi = intid_to_dt_spi(INTID_PCIE_INTA);
    let mut irq_map = Vec::with_capacity(4 * 4 * 10);
    for slot in 0..4u32 {
        let devfn_shifted = (slot << 3) << 8; // devfn << 8 = slot << 11
        for pin in 0..4u32 {
            let spi = first_dt_spi + ((pin + slot) % 4);
            irq_map.extend_from_slice(&[
                devfn_shifted,
                0,
                0,
                pin + 1,
                PHANDLE_GIC,
                0,
                0,
                GIC_FDT_IRQ_TYPE_SPI,
                spi,
                GIC_FDT_IRQ_FLAGS_LEVEL_HI,
            ]);
        }
    }
    fdt.prop_cells("interrupt-map", &irq_map);
    // Mask slot bits `[12:11]` (`0x1800`) and PCI pin `[2:0]` (`0x7`).
    fdt.prop_cells("interrupt-map-mask", &[0x1800, 0, 0, 0x7]);
    fdt.end_node(); // /pcie

    fdt.end_node(); // /

    let blob = fdt.finish();
    if blob.len() > DTB_MAX_SIZE {
        return Err(format!("generated DTB {} bytes exceeds 2 MiB limit", blob.len()));
    }
    Ok(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal FDT v17 parser for verifying binary structure, alignment, nodes, and properties.
    struct ParsedFdt {
        nodes: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    }

    impl ParsedFdt {
        fn parse(blob: &[u8]) -> Self {
            assert!(blob.len() >= 40, "blob shorter than FDT header");
            let read_be32 = |off: usize| u32::from_be_bytes(blob[off..off + 4].try_into().unwrap());

            assert_eq!(read_be32(0), FDT_MAGIC);
            let totalsize = read_be32(4) as usize;
            assert_eq!(totalsize, blob.len());
            assert_eq!(totalsize % 4, 0);
            let off_struct = read_be32(8) as usize;
            let off_strings = read_be32(12) as usize;
            let off_rsv = read_be32(16) as usize;
            assert_eq!(off_rsv % 8, 0);
            assert_eq!(read_be32(20), FDT_VERSION);
            assert_eq!(read_be32(24), FDT_LAST_COMP_VERSION);
            let size_strings = read_be32(32) as usize;
            let size_struct = read_be32(36) as usize;
            assert!(off_struct + size_struct <= blob.len());
            assert!(off_strings + size_strings <= blob.len());

            let strings = &blob[off_strings..off_strings + size_strings];
            let mut pos = off_struct;
            let end = off_struct + size_struct;
            let mut stack: Vec<String> = Vec::new();
            let mut nodes: BTreeMap<String, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
            let mut saw_end = false;

            while pos < end {
                let tok = read_be32(pos);
                pos += 4;
                match tok {
                    FDT_BEGIN_NODE => {
                        let nul = blob[pos..end].iter().position(|&b| b == 0).expect("node name NUL");
                        let name = std::str::from_utf8(&blob[pos..pos + nul]).unwrap().to_owned();
                        pos += (nul + 1).next_multiple_of(4);
                        let path = if stack.is_empty() {
                            "/".to_owned()
                        } else if stack.last().map(String::as_str) == Some("/") {
                            format!("/{name}")
                        } else {
                            format!("{}/{name}", stack.last().unwrap())
                        };
                        nodes.entry(path.clone()).or_default();
                        stack.push(path);
                    }
                    FDT_END_NODE => {
                        stack.pop().expect("balanced FDT_END_NODE");
                    }
                    FDT_PROP => {
                        let len = read_be32(pos) as usize;
                        let nameoff = read_be32(pos + 4) as usize;
                        pos += 8;
                        let val = blob[pos..pos + len].to_vec();
                        pos += len.next_multiple_of(4);
                        let nul = strings[nameoff..].iter().position(|&b| b == 0).expect("prop name NUL");
                        let pname = std::str::from_utf8(&strings[nameoff..nameoff + nul]).unwrap().to_owned();
                        let cur = stack.last().expect("prop inside node");
                        nodes.get_mut(cur).unwrap().insert(pname, val);
                    }
                    FDT_END => {
                        saw_end = true;
                        break;
                    }
                    other => panic!("unexpected FDT token 0x{other:x}"),
                }
            }
            assert!(saw_end, "missing FDT_END");
            assert!(stack.is_empty(), "unclosed FDT nodes");
            Self { nodes }
        }

        fn prop_u32(&self, path: &str, prop: &str) -> u32 {
            let raw = &self.nodes[path][prop];
            assert_eq!(raw.len(), 4);
            u32::from_be_bytes(raw.as_slice().try_into().unwrap())
        }

        fn prop_cells(&self, path: &str, prop: &str) -> Vec<u32> {
            let raw = &self.nodes[path][prop];
            let (chunks, rem) = raw.as_chunks::<4>();
            assert!(rem.is_empty());
            chunks.iter().map(|c| u32::from_be_bytes(*c)).collect()
        }

        fn prop_str(&self, path: &str, prop: &str) -> &str {
            let raw = &self.nodes[path][prop];
            assert_eq!(raw.last(), Some(&0));
            std::str::from_utf8(&raw[..raw.len() - 1]).unwrap()
        }
    }

    #[test]
    fn guest_dtb_encodes_all_required_nodes_phandles_and_ranges() {
        let blob = build_guest_dtb(&DtbConfig {
            num_vcpus: 4,
            ram_size: 4 * 1024 * 1024 * 1024,
            bootargs: Some("console=ttyAMA0".to_string()),
            kaslr_seed: Some(0x0123_4567_89ab_cdef),
            ipa_layout: IpaLayout::IPA40,
        })
        .unwrap();

        let fdt = ParsedFdt::parse(&blob);

        // Root & chosen
        assert_eq!(fdt.prop_str("/", "compatible"), "linux,dummy-virt");
        assert_eq!(fdt.prop_u32("/", "interrupt-parent"), PHANDLE_GIC);
        assert_eq!(fdt.prop_str("/chosen", "stdout-path"), "/pl011@9000000");
        assert_eq!(fdt.prop_str("/chosen", "bootargs"), "console=ttyAMA0");

        // PSCI
        assert_eq!(fdt.prop_str("/psci", "method"), "hvc");
        assert_eq!(fdt.nodes["/psci"]["compatible"], b"arm,psci-1.0\0arm,psci-0.2\0");

        // CPUs 0..3
        for i in 0..4u32 {
            let p = format!("/cpus/cpu@{i}");
            assert_eq!(fdt.prop_str(&p, "device_type"), "cpu");
            assert_eq!(fdt.prop_str(&p, "compatible"), "arm,arm-v8");
            assert_eq!(fdt.prop_str(&p, "enable-method"), "psci");
            assert_eq!(fdt.prop_u32(&p, "reg"), i);
        }

        // Memory
        assert_eq!(fdt.prop_cells("/memory@40000000", "reg"), vec![0, 0x4000_0000, 1, 0]);

        // Clock
        assert_eq!(fdt.prop_u32("/apb-pclk", "clock-frequency"), 24_000_000);
        assert_eq!(fdt.prop_u32("/apb-pclk", "phandle"), PHANDLE_APB_PCLK);

        // GICv3 + v2m child
        assert_eq!(fdt.prop_str("/intc@8000000", "compatible"), "arm,gic-v3");
        assert_eq!(fdt.prop_u32("/intc@8000000", "phandle"), PHANDLE_GIC);
        assert_eq!(
            fdt.prop_cells("/intc@8000000", "reg"),
            vec![0, 0x0800_0000, 0, 0x10000, 0, 0x0a00_0000, 0, 0x0200_0000]
        );
        assert_eq!(fdt.prop_str("/intc@8000000/v2m@8020000", "compatible"), "arm,gic-v2m-frame");
        assert_eq!(fdt.prop_u32("/intc@8000000/v2m@8020000", "arm,msi-base-spi"), 256);
        assert_eq!(fdt.prop_u32("/intc@8000000/v2m@8020000", "arm,msi-num-spis"), 256);
        assert_eq!(fdt.prop_u32("/intc@8000000/v2m@8020000", "phandle"), PHANDLE_V2M);

        // Timer PPIs (13, 14, 11, 10)
        assert_eq!(fdt.prop_cells("/timer", "interrupts"), vec![1, 13, 4, 1, 14, 4, 1, 11, 4, 1, 10, 4]);

        // PL011, PL031, fw_cfg, PL061/gpio-keys, flash
        assert_eq!(fdt.prop_cells("/pl011@9000000", "interrupts"), vec![0, 1, 4]);
        assert_eq!(fdt.prop_cells("/pl031@9010000", "interrupts"), vec![0, 2, 4]);
        assert_eq!(fdt.prop_cells("/fw-cfg@9020000", "reg"), vec![0, 0x0902_0000, 0, 0x18]);
        assert_eq!(fdt.prop_cells("/pl061@9080000", "interrupts"), vec![0, 3, 4]);
        assert_eq!(fdt.prop_u32("/pl061@9080000", "phandle"), PHANDLE_GPIO);
        assert_eq!(fdt.prop_str("/gpio-keys", "compatible"), "gpio-keys");
        assert_eq!(fdt.prop_u32("/gpio-keys/poweroff", "linux,code"), 116);
        assert_eq!(fdt.prop_cells("/gpio-keys/poweroff", "gpios"), vec![PHANDLE_GPIO, 3, 0]);
        assert_eq!(fdt.prop_u32("/flash@0", "bank-width"), 4);
        assert_eq!(
            fdt.prop_cells("/flash@0", "reg"),
            vec![0, 0x0000_0000, 0, 0x0400_0000, 0, 0x0400_0000, 0, 0x0400_0000]
        );

        // PCIe ECAM + MSI parent + ranges + swizzled interrupt-map
        assert_eq!(fdt.prop_str("/pcie@4010000000", "compatible"), "pci-host-ecam-generic");
        assert_eq!(fdt.prop_u32("/pcie@4010000000", "msi-parent"), PHANDLE_V2M);
        assert_eq!(fdt.prop_cells("/pcie@4010000000", "reg"), vec![0x40, 0x1000_0000, 0, 0x1000_0000]);
        assert_eq!(fdt.prop_cells("/pcie@4010000000", "interrupt-map").len(), 160);
        assert_eq!(fdt.prop_cells("/pcie@4010000000", "interrupt-map-mask"), vec![0x1800, 0, 0, 0x7]);
    }

    #[test]
    fn guest_dtb_encodes_36bit_pcie_windows() {
        let blob = build_guest_dtb(&DtbConfig {
            num_vcpus: 4,
            ram_size: 4 * 1024 * 1024 * 1024,
            bootargs: None,
            kaslr_seed: None,
            ipa_layout: IpaLayout::IPA36,
        })
        .unwrap();
        let fdt = ParsedFdt::parse(&blob);
        assert_eq!(fdt.prop_cells("/pcie@e00000000", "reg"), vec![0x0e, 0x0000_0000, 0, 0x1000_0000]);
        let ranges = fdt.prop_cells("/pcie@e00000000", "ranges");
        assert_eq!(ranges[7..], [FDT_PCI_RANGE_MMIO64, 0x0f, 0, 0x0f, 0, 0x01, 0]);
    }
}
