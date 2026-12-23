// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! TCG Physical Presence Interface (PPI) of the TPM: the memory page OVMF and the OS share, and
//! the `_DSM` through which the OS uses it.
//!
//! Windows asks for the interface even when it wants nothing from it, and `tpm.sys` reports each
//! `_DSM` call that fails as a non-recoverable error in the TPM hardware (event 15).

use std::sync::Mutex;

use crate::acpi::aml::*;
use crate::traits::MmioDevice;

use super::layout::{X86_TPM_PPI_BASE, X86_TPM_PPI_SIZE};

/// fw_cfg file that tells OVMF where the page is.
pub const TPM_PPI_CONFIG_FILE: &str = "etc/tpm/config";

/// Contents of [`TPM_PPI_CONFIG_FILE`]: page address, TPM 2.0, PPI 1.30.
pub fn tpm_ppi_config() -> Vec<u8> {
    let mut config = (X86_TPM_PPI_BASE as u32).to_le_bytes().to_vec();
    config.extend([2, 1]);
    config
}

/// The shared page: plain memory. OVMF lists the operations it supports in it and picks up the
/// requested one at the next start, so a reset leaves it alone.
pub struct TpmPpi(Mutex<[u8; X86_TPM_PPI_SIZE as usize]>);

impl TpmPpi {
    pub fn new() -> Self {
        Self(Mutex::new([0; X86_TPM_PPI_SIZE as usize]))
    }

    /// Whether the OS wants RAM cleared by the next reset, so that what boots then cannot read
    /// its secrets. The request stands until the OS withdraws it, as with QEMU.
    pub fn memory_clear_requested(&self) -> bool {
        self.0.lock().unwrap()[MEMORY_CLEAR_OFFSET as usize] & 1 != 0
    }
}

impl Default for TpmPpi {
    fn default() -> Self {
        Self::new()
    }
}

impl MmioDevice for TpmPpi {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let mem = self.0.lock().unwrap();
        let mut out = [0; 8];
        for (dst, src) in out.iter_mut().take(size).zip(mem.iter().skip(offset as usize)) {
            *dst = *src;
        }
        u64::from_le_bytes(out)
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        let mut mem = self.0.lock().unwrap();
        for (dst, src) in mem.iter_mut().skip(offset as usize).zip(value.to_le_bytes()).take(size) {
            *dst = src;
        }
    }

    fn name(&self) -> &'static str {
        "tpm-ppi"
    }
}

const PPI_UUID: &str = "3dddfaa6-361b-4eb4-a424-8d10089d1653";
const MEMORY_CLEAR_UUID: &str = "376054ed-cc13-4675-901c-4756d7f2d45d";

/// Offset of the request fields behind OVMF's table of one flag byte per operation.
const REQUEST_OFFSET: u64 = 0x100;
/// Offset of the byte for the memory clear request of the platform reset attack mitigation.
const MEMORY_CLEAR_OFFSET: u64 = 0x15a;
const FIELD_BYTE_NOLOCK_PRESERVE: u8 = 1;

// Low three bits of an operation's flag byte.
const OP_FLAGS_MASK: u64 = 7;
const OP_NOT_IMPLEMENTED: u64 = 0;
const OP_BLOCKED_BY_FIRMWARE: u64 = 2;

fn index(source: &[u8], i: &[u8]) -> Vec<u8> {
    [&[0x88], source, i, &[0]].concat()
}

fn element(source: &[u8], i: &[u8]) -> Vec<u8> {
    [&[0x83], index(source, i).as_slice()].concat()
}

fn greater(a: &[u8], b: &[u8]) -> Vec<u8> {
    [&[0x94], a, b].concat()
}

/// The parts of the `MSFT0101` device that make up the interface.
pub(super) fn tpm_ppi_aml() -> Vec<Vec<u8>> {
    let name = encode_name_string;
    let int = encode_int;
    let (revision, function, args) = (aml_arg(1), aml_arg(2), aml_arg(3));
    let (op, flags) = (aml_local(0), aml_local(1));
    let on = |n: u64, body: &[Vec<u8>]| aml_if(&aml_equal(&function, &int(n)), body);
    let ret = |n: u64| aml_return(&int(n));

    // Local0 = requested operation, Local1 = what OVMF says about it.
    let look_up =
        [aml_store(&element(&args, &int(0)), &op), aml_store(&[name("PPFL"), op.clone()].concat(), &flags)]
            .concat();
    let not_implemented = aml_if(&aml_equal(&flags, &int(OP_NOT_IMPLEMENTED)), &[ret(1)]);
    let request = |parameter: &[u8]| {
        [aml_store(&op, &name("PPRQ")), aml_store(parameter, &name("PPRM")), ret(0)].concat()
    };
    let with_parameter = greater(&revision, &int(1));

    let physical_presence = [
        on(0, &[aml_return(&aml_buffer(&[0xff, 0x01]))]), // Functions 0 to 8
        on(1, &[aml_return(&aml_string("1.3"))]),
        on(2, &[look_up.clone(), not_implemented.clone(), request(&int(0))]),
        on(
            3,
            &[
                aml_if(
                    &with_parameter,
                    &[
                        aml_store(&name("PPRQ"), &index(&name("PKG3"), &int(1))),
                        aml_store(&name("PPRM"), &index(&name("PKG3"), &int(2))),
                        aml_return(&name("PKG3")),
                    ],
                ),
                aml_store(&name("PPRQ"), &index(&name("PKG2"), &int(1))),
                aml_return(&name("PKG2")),
            ],
        ),
        on(4, &[ret(2)]), // The OS has to restart the machine.
        on(
            5,
            &[
                aml_store(&name("PPLR"), &index(&name("PKG3"), &int(1))),
                aml_store(&name("PPRS"), &index(&name("PKG3"), &int(2))),
                aml_return(&name("PKG3")),
            ],
        ),
        on(6, &[ret(3)]), // Preferred language: not implemented.
        on(
            7,
            &[
                look_up.clone(),
                not_implemented,
                aml_if(&aml_equal(&flags, &int(OP_BLOCKED_BY_FIRMWARE)), &[ret(3)]),
                aml_if(&with_parameter, &[request(&element(&args, &int(1)))]),
                request(&int(0)),
            ],
        ),
        on(8, &[look_up, aml_return(&flags)]),
    ];
    let memory_clear = [
        on(0, &[aml_return(&aml_buffer(&[0x03]))]), // Functions 0 and 1
        on(1, &[aml_store(&element(&args, &int(0)), &name("MOVV")), ret(0)]),
    ];

    // One region per flag byte. Windows returns freed memory for the first bytes when the whole
    // table is one field and Index takes a byte of it.
    let flag_byte = [&[0x72], int(X86_TPM_PPI_BASE).as_slice(), &aml_arg(0), &[0]].concat();
    let flags_of_operation = aml_method(
        "PPFL",
        1,
        true,
        &[
            aml_if(&greater(&aml_arg(0), &int(0xff)), &[ret(OP_NOT_IMPLEMENTED)]),
            [&[0x5b, 0x80], name("PPIF").as_slice(), &[REGION_SYSTEM_MEMORY], &flag_byte, &int(1)].concat(),
            aml_field("PPIF", FIELD_BYTE_NOLOCK_PRESERVE, &[("PPFN", 8)]),
            aml_return(&aml_and(&name("PPFN"), &int(OP_FLAGS_MASK), None)),
        ],
    );
    let region =
        |region, offset, len| aml_op_region(region, REGION_SYSTEM_MEMORY, X86_TPM_PPI_BASE + offset, len);
    vec![
        flags_of_operation,
        region("PPIR", REQUEST_OFFSET, 0x15),
        aml_field(
            "PPIR",
            FIELD_BYTE_NOLOCK_PRESERVE,
            // Firmware entry, its response, the request, its parameter, the last request.
            &[("PPIN", 8), ("PPIP", 32), ("PPRS", 32), ("PPRQ", 32), ("PPRM", 32), ("PPLR", 32)],
        ),
        region("PPIC", MEMORY_CLEAR_OFFSET, 1),
        aml_field("PPIC", FIELD_BYTE_NOLOCK_PRESERVE, &[("MOVV", 8)]),
        aml_name_decl("PKG2", &aml_package(&[int(0), int(0)])),
        aml_name_decl("PKG3", &aml_package(&[int(0), int(0), int(0)])),
        aml_method(
            "_DSM",
            4,
            true,
            &[
                aml_if(&aml_equal(&aml_arg(0), &aml_touuid(PPI_UUID)), &physical_presence),
                aml_if(&aml_equal(&aml_arg(0), &aml_touuid(MEMORY_CLEAR_UUID)), &memory_clear),
                aml_return(&aml_buffer(&[0])),
            ],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_keeps_bytes_across_any_access_width_and_ignores_the_rest() {
        let ppi = TpmPpi::new();
        ppi.write(0x101, 4, 0x4433_2211); // OVMF's request fields are not aligned.
        ppi.write(0x105, 1, 0xff55);
        assert_eq!(ppi.read(0x100, 8), 0x5544_3322_1100);
        assert_eq!(ppi.read(0x102, 2), 0x3322);
        ppi.write(X86_TPM_PPI_SIZE - 1, 4, 0x0102_0304);
        assert_eq!(ppi.read(X86_TPM_PPI_SIZE - 1, 4), 0x04);
        ppi.write(X86_TPM_PPI_SIZE, 1, 1);
        assert_eq!(ppi.read(X86_TPM_PPI_SIZE, 1), 0);
    }

    #[test]
    fn only_bit_0_of_the_memory_clear_byte_asks_for_it() {
        let ppi = TpmPpi::new();
        assert!(!ppi.memory_clear_requested());
        ppi.write(MEMORY_CLEAR_OFFSET, 1, 0x10); // Do not clear after an orderly shutdown.
        assert!(!ppi.memory_clear_requested());
        ppi.write(MEMORY_CLEAR_OFFSET, 1, 0x11);
        assert!(ppi.memory_clear_requested());
    }

    #[test]
    fn config_names_the_page_tpm_2_and_ppi_1_30() {
        assert_eq!(tpm_ppi_config(), [0x00, 0x50, 0xd4, 0xfe, 2, 1]);
    }
}
