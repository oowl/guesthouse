// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Minimal, spec-compliant ACPI 6.4+ AML (ACPI Machine Language) encoder and
//! ARM64 DSDT device-tree builder for `guesthouse-vmm`.
//!
//! Devices emitted under `\_SB`:
//! - `C000`..`C{N-1:03X}` (`ACPI0007` processor devices)
//! - `COM0` (`ARMH0011` PL011 UART0 at `PL011_BASE`, GSI `INTID_PL011`)
//! - `PWRB` (`PNP0C0C` Control Method Power Button)
//! - `GED0` (`ACPI0013` Generic Event Device at `ACPI_GED_BASE`, GSI `INTID_ACPI_GED`)
//! - `TPM0` (`MSFT0101` TPM 2.0 CRB at `TPM_CRB_BASE`, emitted only when `tpm_enabled`)
//! - Optional `VMOD.VMBS` (Hyper-V VMBus MMIO window and GIC interrupt)
//! - `L000`..`L003` (`PNP0C0F` PCI interrupt link devices for active-high GSIs `36..=39`)
//! - `PCI0` (`PNP0A08`/`PNP0A03` ECAM PCIe host bridge with `_CCA=1`, `_CBA`, `_CRS`, `_PRT`,
//!   `_OSC`, and `RES0` `PNP0C02` ECAM reservation)

use crate::acpi::{AcpiConfig, Arm64HypervAcpiConfig};
use crate::layout::{
    ACPI_GED_BASE, INTID_ACPI_GED, INTID_PCIE_INTA, INTID_PL011, IpaLayout, PCIE_MMIO32_BASE,
    PCIE_MMIO32_SIZE, PL011_BASE, PL011_SIZE, TPM_CRB_BASE, TPM_CRB_SIZE,
};

// AML opcode constants (ACPI 6.4 Section 20.2 / 20.3).
const OP_ZERO: u8 = 0x00;
const OP_ONE: u8 = 0x01;
const OP_NAME: u8 = 0x08;
const OP_BYTE_PREFIX: u8 = 0x0A;
const OP_WORD_PREFIX: u8 = 0x0B;
const OP_DWORD_PREFIX: u8 = 0x0C;
const OP_STRING_PREFIX: u8 = 0x0D;
const OP_QWORD_PREFIX: u8 = 0x0E;
const OP_SCOPE: u8 = 0x10;
const OP_BUFFER: u8 = 0x11;
const OP_PACKAGE: u8 = 0x12;
const OP_VAR_PACKAGE: u8 = 0x13;
const OP_METHOD: u8 = 0x14;
const OP_DUAL_NAME_PREFIX: u8 = 0x2E;
const OP_MULTI_NAME_PREFIX: u8 = 0x2F;
const OP_EXT_PREFIX: u8 = 0x5B;
const OP_LOCAL0: u8 = 0x60;
const OP_ARG0: u8 = 0x68;
const OP_STORE: u8 = 0x70;
const OP_AND: u8 = 0x7B;
const OP_OR: u8 = 0x7D;
const OP_NOTIFY: u8 = 0x86;
const OP_CREATE_DWORD_FIELD: u8 = 0x8A;
const OP_LNOT: u8 = 0x92;
const OP_LEQUAL: u8 = 0x93;
const OP_IF: u8 = 0xA0;
const OP_ELSE: u8 = 0xA1;
const OP_RETURN: u8 = 0xA4;

const EXT_OP_REGION: u8 = 0x80;
const EXT_OP_FIELD: u8 = 0x81;
const EXT_OP_DEVICE: u8 = 0x82;

// Resource descriptor tags (ACPI 6.4 Section 6.4).
const RES_END_TAG: u8 = 0x79;
const RES_MEMORY32_FIXED: u8 = 0x86;
const RES_DWORD_ADDR_SPACE: u8 = 0x87;
const RES_WORD_ADDR_SPACE: u8 = 0x88;
const RES_EXTENDED_INTERRUPT: u8 = 0x89;
const RES_QWORD_ADDR_SPACE: u8 = 0x8A;

const RES_TYPE_MEMORY: u8 = 0x00;
const RES_TYPE_BUS_NUMBER: u8 = 0x02;

/// OperationRegion address space: SystemMemory.
pub const REGION_SYSTEM_MEMORY: u8 = 0x00;

/// FieldFlags: DWordAcc (3) | NoLock (0 << 4) | WriteAsZeros (2 << 5) = 0x43.
pub const FIELD_DWORD_NOLOCK_WRITE_AS_ZEROS: u8 = 0x03 | (2 << 5);

/// Memory resource caching attribute: Non-Cacheable (allows both pref and non-pref BARs).
pub const MEM_NON_CACHEABLE: u8 = 0;

/// Number of PCI slots per bus (32) and legacy INTx pins (4).
const PCI_SLOT_COUNT: u32 = 32;
const PCI_PIN_COUNT: u32 = 4;

/// Encode an ACPI `PkgLength` field (ACPI 6.4 Section 20.2.4).
///
/// When `include_self` is `true` (all compound AML operators), the encoded value
/// includes the byte length of the `PkgLength` field itself. When `false`
/// (`NamedField` / `ReservedField` bit counts), the value is encoded verbatim.
pub fn encode_pkg_length(payload_len: usize, include_self: bool) -> Vec<u8> {
    let extra = |n: usize| if include_self { n } else { 0 };

    if payload_len + extra(1) < (1 << 6) {
        let total = payload_len + extra(1);
        vec![total as u8]
    } else if payload_len + extra(2) < (1 << 12) {
        let total = payload_len + extra(2);
        vec![0x40 | ((total & 0x0F) as u8), ((total >> 4) & 0xFF) as u8]
    } else if payload_len + extra(3) < (1 << 20) {
        let total = payload_len + extra(3);
        vec![0x80 | ((total & 0x0F) as u8), ((total >> 4) & 0xFF) as u8, ((total >> 12) & 0xFF) as u8]
    } else {
        let total = payload_len + extra(4);
        assert!(total < (1 << 28), "AML PkgLength exceeds 28-bit maximum: {total}");
        vec![
            0xC0 | ((total & 0x0F) as u8),
            ((total >> 4) & 0xFF) as u8,
            ((total >> 12) & 0xFF) as u8,
            ((total >> 20) & 0xFF) as u8,
        ]
    }
}

fn push_nameseg(out: &mut Vec<u8>, seg: &str) {
    let bytes = seg.as_bytes();
    assert!(!bytes.is_empty() && bytes.len() <= 4, "AML NameSeg must be 1..=4 ASCII characters, got {seg:?}");
    assert!(bytes[0].is_ascii_uppercase() || bytes[0] == b'_', "AML NameSeg lead char invalid: {seg:?}");
    assert!(
        bytes.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_'),
        "AML NameSeg contains invalid characters: {seg:?}"
    );
    out.extend_from_slice(bytes);
    for _ in bytes.len()..4 {
        out.push(b'_');
    }
}

/// Encode an ACPI `NameString` (supports leading `\` / `^`, single/dual/multi-segment paths).
pub fn encode_name_string(path: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len() + 4);
    let mut rest = path;
    while let Some(first) = rest.as_bytes().first().copied() {
        if first == b'\\' || first == b'^' {
            out.push(first);
            rest = &rest[1..];
        } else {
            break;
        }
    }

    if rest.is_empty() {
        out.push(OP_ZERO); // NullName
        return out;
    }

    let segs: Vec<&str> = rest.split('.').collect();
    assert!((1..=255).contains(&segs.len()), "invalid AML NameString segment count: {path:?}");
    match segs.len() {
        1 => push_nameseg(&mut out, segs[0]),
        2 => {
            out.push(OP_DUAL_NAME_PREFIX);
            push_nameseg(&mut out, segs[0]);
            push_nameseg(&mut out, segs[1]);
        }
        n => {
            out.push(OP_MULTI_NAME_PREFIX);
            out.push(n as u8);
            for seg in segs {
                push_nameseg(&mut out, seg);
            }
        }
    }
    out
}

/// Encode an ACPI integer using the shortest valid AML representation.
pub fn encode_int(val: u64) -> Vec<u8> {
    if val == 0 {
        vec![OP_ZERO]
    } else if val == 1 {
        vec![OP_ONE]
    } else if val <= u64::from(u8::MAX) {
        vec![OP_BYTE_PREFIX, val as u8]
    } else if val <= u64::from(u16::MAX) {
        let mut v = Vec::with_capacity(3);
        v.push(OP_WORD_PREFIX);
        v.extend_from_slice(&(val as u16).to_le_bytes());
        v
    } else if val <= u64::from(u32::MAX) {
        let mut v = Vec::with_capacity(5);
        v.push(OP_DWORD_PREFIX);
        v.extend_from_slice(&(val as u32).to_le_bytes());
        v
    } else {
        let mut v = Vec::with_capacity(9);
        v.push(OP_QWORD_PREFIX);
        v.extend_from_slice(&val.to_le_bytes());
        v
    }
}

/// Encode an AML ASCII NUL-terminated string (`StringPrefix`).
pub fn aml_string(s: &str) -> Vec<u8> {
    assert!(!s.as_bytes().contains(&0), "AML string must not contain interior NUL");
    let mut v = Vec::with_capacity(s.len() + 2);
    v.push(OP_STRING_PREFIX);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

/// Encode an AML `DefBuffer` (`BufferOp PkgLength BufferSize ByteList`).
pub fn aml_buffer(data: &[u8]) -> Vec<u8> {
    let size_enc = encode_int(data.len() as u64);
    let mut body = Vec::with_capacity(size_enc.len() + data.len());
    body.extend_from_slice(&size_enc);
    body.extend_from_slice(data);
    wrap_pkg(OP_BUFFER, &body)
}

/// Encode an ASL `Unicode("...")` macro (UTF-16LE + NUL terminator wrapped in `DefBuffer`).
pub fn aml_unicode(s: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((s.len() + 1) * 2);
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    aml_buffer(&bytes)
}

/// Encode an ASL `EISAID("PNP0A08")` macro into a 32-bit `DWordConst`.
pub fn aml_eisaid(id: &str) -> Vec<u8> {
    let b = id.as_bytes();
    assert_eq!(b.len(), 7, "EISAID must be exactly 7 chars, got {id:?}");
    for &c in &b[0..3] {
        assert!(c.is_ascii_uppercase(), "EISAID vendor prefix must be uppercase ASCII: {id:?}");
    }
    let hex = |c: u8| -> u32 {
        match c {
            b'0'..=b'9' => u32::from(c - b'0'),
            b'A'..=b'F' => u32::from(c - b'A' + 10),
            b'a'..=b'f' => u32::from(c - b'a' + 10),
            _ => panic!("invalid hex digit in EISAID: {id:?}"),
        }
    };
    let packed: u32 = (u32::from(b[0] - 0x40) << 26)
        | (u32::from(b[1] - 0x40) << 21)
        | (u32::from(b[2] - 0x40) << 16)
        | (hex(b[3]) << 12)
        | (hex(b[4]) << 8)
        | (hex(b[5]) << 4)
        | hex(b[6]);
    let mut v = Vec::with_capacity(5);
    v.push(OP_DWORD_PREFIX);
    v.extend_from_slice(&packed.swap_bytes().to_le_bytes());
    v
}

/// Encode an ASL `ToUUID("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")` macro into a 16-byte `DefBuffer`.
pub fn aml_touuid(uuid: &str) -> Vec<u8> {
    let b = uuid.as_bytes();
    assert_eq!(b.len(), 36, "UUID string must be 36 chars: {uuid:?}");
    assert!(b[8] == b'-' && b[13] == b'-' && b[18] == b'-' && b[23] == b'-');
    let hex_nibble = |c: u8| -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'A'..=b'F' => c - b'A' + 10,
            b'a'..=b'f' => c - b'a' + 10,
            _ => panic!("invalid UUID hex char in {uuid:?}"),
        }
    };
    let byte_at = |idx: usize| -> u8 { (hex_nibble(b[idx]) << 4) | hex_nibble(b[idx + 1]) };
    let raw = [
        // Data1 (little-endian u32)
        byte_at(6),
        byte_at(4),
        byte_at(2),
        byte_at(0),
        // Data2 (little-endian u16)
        byte_at(11),
        byte_at(9),
        // Data3 (little-endian u16)
        byte_at(16),
        byte_at(14),
        // Data4 (big-endian 8 bytes)
        byte_at(19),
        byte_at(21),
        byte_at(24),
        byte_at(26),
        byte_at(28),
        byte_at(30),
        byte_at(32),
        byte_at(34),
    ];
    aml_buffer(&raw)
}

/// Encode an ASL `ResourceTemplate()` buffer terminated with an `EndTag` (`0x79`)
/// and a valid 8-bit two's-complement checksum byte.
pub fn aml_resource_template(descriptors: &[Vec<u8>]) -> Vec<u8> {
    let cap: usize = descriptors.iter().map(Vec::len).sum::<usize>() + 2;
    let mut data = Vec::with_capacity(cap);
    for desc in descriptors {
        data.extend_from_slice(desc);
    }
    data.push(RES_END_TAG);
    let sum = data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    data.push(0u8.wrapping_sub(sum));
    aml_buffer(&data)
}

/// Encode a 32-bit Fixed Memory Range Descriptor (ACPI 6.4 Section 6.4.3.4, tag `0x86`).
pub fn aml_memory32_fixed(read_write: bool, addr: u32, size: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(12);
    v.push(RES_MEMORY32_FIXED);
    v.extend_from_slice(&9u16.to_le_bytes());
    v.push(u8::from(read_write));
    v.extend_from_slice(&addr.to_le_bytes());
    v.extend_from_slice(&size.to_le_bytes());
    v
}

/// Encode an Extended Interrupt Descriptor (ACPI 6.4 Section 6.4.3.6, tag `0x89`).
pub fn aml_interrupt(consumer: bool, edge: bool, active_low: bool, shared: bool, irqs: &[u32]) -> Vec<u8> {
    assert!(!irqs.is_empty() && irqs.len() <= usize::from(u8::MAX));
    let flags =
        u8::from(consumer) | (u8::from(edge) << 1) | (u8::from(active_low) << 2) | (u8::from(shared) << 3);
    let len = (2 + irqs.len() * 4) as u16;
    let mut v = Vec::with_capacity(3 + usize::from(len));
    v.push(RES_EXTENDED_INTERRUPT);
    v.extend_from_slice(&len.to_le_bytes());
    v.push(flags);
    v.push(irqs.len() as u8);
    for &irq in irqs {
        v.extend_from_slice(&irq.to_le_bytes());
    }
    v
}

fn addr_space_gen_flags(sub_decode: bool, min_fixed: bool, max_fixed: bool) -> u8 {
    (u8::from(sub_decode) << 1) | (u8::from(min_fixed) << 2) | (u8::from(max_fixed) << 3)
}

/// Encode a Word Bus Number Resource Descriptor (ACPI 6.4 Section 6.4.3.5.3, tag `0x88`).
#[allow(clippy::too_many_arguments)]
pub fn aml_word_bus_number(
    min_fixed: bool,
    max_fixed: bool,
    sub_decode: bool,
    gran: u16,
    min: u16,
    max: u16,
    trans: u16,
    len: u16,
) -> Vec<u8> {
    let mut v = Vec::with_capacity(16);
    v.push(RES_WORD_ADDR_SPACE);
    v.extend_from_slice(&13u16.to_le_bytes());
    v.push(RES_TYPE_BUS_NUMBER);
    v.push(addr_space_gen_flags(sub_decode, min_fixed, max_fixed));
    v.push(0); // Type-specific flags
    v.extend_from_slice(&gran.to_le_bytes());
    v.extend_from_slice(&min.to_le_bytes());
    v.extend_from_slice(&max.to_le_bytes());
    v.extend_from_slice(&trans.to_le_bytes());
    v.extend_from_slice(&len.to_le_bytes());
    v
}

/// Encode a DWord Memory Address Space Descriptor (ACPI 6.4 Section 6.4.3.5.2, tag `0x87`).
#[allow(clippy::too_many_arguments)]
pub fn aml_dword_memory(
    sub_decode: bool,
    min_fixed: bool,
    max_fixed: bool,
    cacheable: u8,
    read_write: bool,
    gran: u32,
    min: u32,
    max: u32,
    trans: u32,
    len: u32,
) -> Vec<u8> {
    let type_flags = u8::from(read_write) | (cacheable << 1);
    let mut v = Vec::with_capacity(26);
    v.push(RES_DWORD_ADDR_SPACE);
    v.extend_from_slice(&23u16.to_le_bytes());
    v.push(RES_TYPE_MEMORY);
    v.push(addr_space_gen_flags(sub_decode, min_fixed, max_fixed));
    v.push(type_flags);
    v.extend_from_slice(&gran.to_le_bytes());
    v.extend_from_slice(&min.to_le_bytes());
    v.extend_from_slice(&max.to_le_bytes());
    v.extend_from_slice(&trans.to_le_bytes());
    v.extend_from_slice(&len.to_le_bytes());
    v
}

/// Encode a QWord Memory Address Space Descriptor (ACPI 6.4 Section 6.4.3.5.1, tag `0x8A`).
#[allow(clippy::too_many_arguments)]
pub fn aml_qword_memory(
    sub_decode: bool,
    min_fixed: bool,
    max_fixed: bool,
    cacheable: u8,
    read_write: bool,
    gran: u64,
    min: u64,
    max: u64,
    trans: u64,
    len: u64,
) -> Vec<u8> {
    let type_flags = u8::from(read_write) | (cacheable << 1);
    let mut v = Vec::with_capacity(46);
    v.push(RES_QWORD_ADDR_SPACE);
    v.extend_from_slice(&43u16.to_le_bytes());
    v.push(RES_TYPE_MEMORY);
    v.push(addr_space_gen_flags(sub_decode, min_fixed, max_fixed));
    v.push(type_flags);
    v.extend_from_slice(&gran.to_le_bytes());
    v.extend_from_slice(&min.to_le_bytes());
    v.extend_from_slice(&max.to_le_bytes());
    v.extend_from_slice(&trans.to_le_bytes());
    v.extend_from_slice(&len.to_le_bytes());
    v
}

fn wrap_pkg(op: u8, payload: &[u8]) -> Vec<u8> {
    let pkg = encode_pkg_length(payload.len(), true);
    let mut out = Vec::with_capacity(1 + pkg.len() + payload.len());
    out.push(op);
    out.extend_from_slice(&pkg);
    out.extend_from_slice(payload);
    out
}

fn wrap_ext_pkg(ext_op: u8, payload: &[u8]) -> Vec<u8> {
    let pkg = encode_pkg_length(payload.len(), true);
    let mut out = Vec::with_capacity(2 + pkg.len() + payload.len());
    out.push(OP_EXT_PREFIX);
    out.push(ext_op);
    out.extend_from_slice(&pkg);
    out.extend_from_slice(payload);
    out
}

/// Encode `Name (name, value)` (`DefName`).
pub fn aml_name_decl(name: &str, value: &[u8]) -> Vec<u8> {
    let name_enc = encode_name_string(name);
    let mut out = Vec::with_capacity(1 + name_enc.len() + value.len());
    out.push(OP_NAME);
    out.extend_from_slice(&name_enc);
    out.extend_from_slice(value);
    out
}

/// Encode `Scope (path) { body... }` (`DefScope`).
pub fn aml_scope(path: &str, body: &[Vec<u8>]) -> Vec<u8> {
    let mut payload = encode_name_string(path);
    for item in body {
        payload.extend_from_slice(item);
    }
    wrap_pkg(OP_SCOPE, &payload)
}

/// Encode `Device (name) { body... }` (`DefDevice`).
pub fn aml_device(name: &str, body: &[Vec<u8>]) -> Vec<u8> {
    let mut payload = encode_name_string(name);
    for item in body {
        payload.extend_from_slice(item);
    }
    wrap_ext_pkg(EXT_OP_DEVICE, &payload)
}

/// Encode `Method (name, arg_count, Serialized|NotSerialized) { body... }` (`DefMethod`).
pub fn aml_method(name: &str, arg_count: u8, serialized: bool, body: &[Vec<u8>]) -> Vec<u8> {
    assert!(arg_count < 8, "AML method arg_count must be 0..=7, got {arg_count}");
    let mut payload = encode_name_string(name);
    payload.push(arg_count | (u8::from(serialized) << 3));
    for stmt in body {
        payload.extend_from_slice(stmt);
    }
    wrap_pkg(OP_METHOD, &payload)
}

/// Encode `Package (N) { elements... }` (`DefPackage`, up to 255 elements).
pub fn aml_package(elements: &[Vec<u8>]) -> Vec<u8> {
    assert!(elements.len() <= usize::from(u8::MAX));
    let cap: usize = 1 + elements.iter().map(Vec::len).sum::<usize>();
    let mut payload = Vec::with_capacity(cap);
    payload.push(elements.len() as u8);
    for el in elements {
        payload.extend_from_slice(el);
    }
    wrap_pkg(OP_PACKAGE, &payload)
}

/// Encode `Package (N) { elements... }` using `DefVarPackage` (`VarPackageOp`).
pub fn aml_var_package(elements: &[Vec<u8>]) -> Vec<u8> {
    let count_enc = encode_int(elements.len() as u64);
    let cap: usize = count_enc.len() + elements.iter().map(Vec::len).sum::<usize>();
    let mut payload = Vec::with_capacity(cap);
    payload.extend_from_slice(&count_enc);
    for el in elements {
        payload.extend_from_slice(el);
    }
    wrap_pkg(OP_VAR_PACKAGE, &payload)
}

/// Encode `OperationRegion (name, space, offset, len)` (`DefOpRegion`).
pub fn aml_op_region(name: &str, space: u8, offset: u64, len: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.push(OP_EXT_PREFIX);
    out.push(EXT_OP_REGION);
    out.extend_from_slice(&encode_name_string(name));
    out.push(space);
    out.extend_from_slice(&encode_int(offset));
    out.extend_from_slice(&encode_int(len));
    out
}

/// Encode `Field (region, flags) { (name, bit_len), ... }` (`DefField`).
pub fn aml_field(region: &str, flags: u8, fields: &[(&str, usize)]) -> Vec<u8> {
    let mut payload = encode_name_string(region);
    payload.push(flags);
    for &(field_name, bits) in fields {
        push_nameseg(&mut payload, field_name);
        payload.extend_from_slice(&encode_pkg_length(bits, false));
    }
    wrap_ext_pkg(EXT_OP_FIELD, &payload)
}

/// Encode `CreateDWordField (src, byte_index, name)` (`DefCreateDWordField`).
pub fn aml_create_dword_field(src: &[u8], byte_index: u64, name: &str) -> Vec<u8> {
    let idx = encode_int(byte_index);
    let name_enc = encode_name_string(name);
    let mut out = Vec::with_capacity(1 + src.len() + idx.len() + name_enc.len());
    out.push(OP_CREATE_DWORD_FIELD);
    out.extend_from_slice(src);
    out.extend_from_slice(&idx);
    out.extend_from_slice(&name_enc);
    out
}

/// Encode `ArgN` (`0..=6`).
pub fn aml_arg(n: u8) -> Vec<u8> {
    assert!(n <= 6, "AML Arg index must be 0..=6, got {n}");
    vec![OP_ARG0 + n]
}

/// Encode `LocalN` (`0..=7`).
pub fn aml_local(n: u8) -> Vec<u8> {
    assert!(n <= 7, "AML Local index must be 0..=7, got {n}");
    vec![OP_LOCAL0 + n]
}

/// Encode `Store (val, dst)` (`DefStore`).
pub fn aml_store(val: &[u8], dst: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + val.len() + dst.len());
    out.push(OP_STORE);
    out.extend_from_slice(val);
    out.extend_from_slice(dst);
    out
}

fn aml_binary_target(op: u8, a: &[u8], b: &[u8], dst: Option<&[u8]>) -> Vec<u8> {
    let dst_len = dst.map_or(1, <[u8]>::len);
    let mut out = Vec::with_capacity(1 + a.len() + b.len() + dst_len);
    out.push(op);
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    match dst {
        Some(target) => out.extend_from_slice(target),
        None => out.push(OP_ZERO), // NullName
    }
    out
}

/// Encode `And (a, b, dst)` (`DefAnd`).
pub fn aml_and(a: &[u8], b: &[u8], dst: Option<&[u8]>) -> Vec<u8> {
    aml_binary_target(OP_AND, a, b, dst)
}

/// Encode `Or (a, b, dst)` (`DefOr`).
pub fn aml_or(a: &[u8], b: &[u8], dst: Option<&[u8]>) -> Vec<u8> {
    aml_binary_target(OP_OR, a, b, dst)
}

/// Encode `LEqual (a, b)` (`DefLEqual`).
pub fn aml_equal(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + a.len() + b.len());
    out.push(OP_LEQUAL);
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    out
}

/// Encode `LNot (a)` (`DefLNot`).
pub fn aml_lnot(a: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + a.len());
    out.push(OP_LNOT);
    out.extend_from_slice(a);
    out
}

/// Encode `If (predicate) { body... }` (`DefIfElse`).
pub fn aml_if(predicate: &[u8], body: &[Vec<u8>]) -> Vec<u8> {
    let cap: usize = predicate.len() + body.iter().map(Vec::len).sum::<usize>();
    let mut payload = Vec::with_capacity(cap);
    payload.extend_from_slice(predicate);
    for stmt in body {
        payload.extend_from_slice(stmt);
    }
    wrap_pkg(OP_IF, &payload)
}

/// Encode `Else { body... }` (`DefElse`).
pub fn aml_else(body: &[Vec<u8>]) -> Vec<u8> {
    let cap: usize = body.iter().map(Vec::len).sum();
    let mut payload = Vec::with_capacity(cap);
    for stmt in body {
        payload.extend_from_slice(stmt);
    }
    wrap_pkg(OP_ELSE, &payload)
}

/// Encode `Return (val)` (`DefReturn`).
pub fn aml_return(val: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + val.len());
    out.push(OP_RETURN);
    out.extend_from_slice(val);
    out
}

/// Encode `Notify (target, val)` (`DefNotify`).
pub fn aml_notify(target: &str, val: u64) -> Vec<u8> {
    let tgt = encode_name_string(target);
    let val_enc = encode_int(val);
    let mut out = Vec::with_capacity(1 + tgt.len() + val_enc.len());
    out.push(OP_NOTIFY);
    out.extend_from_slice(&tgt);
    out.extend_from_slice(&val_enc);
    out
}

/// Build the PCIe host-bridge `_OSC` method matching QEMU `build_pci_host_bridge_osc_method(true)`.
///
/// Grants OS control over native PCIe hot-plug, SHPC, PME, AER, and PCIe Capability Structure
/// (`0x1F`) for PCI Host Bridge UUID `33DB4D5B-1FF7-401C-9657-7441C03DD766`.
pub fn build_pci_host_bridge_osc_method() -> Vec<u8> {
    let cdw1 = encode_name_string("CDW1");
    let cdw3 = encode_name_string("CDW3");
    let ctrl = aml_local(0);

    let rev_check = aml_if(
        &aml_lnot(&aml_equal(&aml_arg(1), &encode_int(1))),
        &[aml_or(&cdw1, &encode_int(0x08), Some(&cdw1))],
    );
    let mask_check =
        aml_if(&aml_lnot(&aml_equal(&cdw3, &ctrl)), &[aml_or(&cdw1, &encode_int(0x10), Some(&cdw1))]);

    let uuid_match = aml_if(
        &aml_equal(&aml_arg(0), &aml_touuid("33DB4D5B-1FF7-401C-9657-7441C03DD766")),
        &[
            aml_create_dword_field(&aml_arg(3), 4, "CDW2"),
            aml_create_dword_field(&aml_arg(3), 8, "CDW3"),
            aml_store(&cdw3, &ctrl),
            aml_and(&ctrl, &encode_int(0x1F), Some(&ctrl)),
            rev_check,
            mask_check,
            aml_store(&ctrl, &cdw3),
        ],
    );
    let uuid_mismatch = aml_else(&[aml_or(&cdw1, &encode_int(0x04), Some(&cdw1))]);

    aml_method(
        "_OSC",
        4,
        false,
        &[aml_create_dword_field(&aml_arg(3), 0, "CDW1"), uuid_match, uuid_mismatch, aml_return(&aml_arg(3))],
    )
}

fn build_cpu_device(cpu: u32) -> Vec<u8> {
    aml_device(
        &format!("C{cpu:03X}"),
        &[
            aml_name_decl("_HID", &aml_string("ACPI0007")),
            aml_name_decl("_UID", &encode_int(u64::from(cpu))),
            aml_name_decl("_STA", &encode_int(0x0F)),
        ],
    )
}

fn build_uart_device() -> Vec<u8> {
    let crs = aml_resource_template(&[
        aml_memory32_fixed(true, PL011_BASE as u32, PL011_SIZE as u32),
        aml_interrupt(true, false, false, false, &[INTID_PL011]),
    ]);
    aml_device(
        "COM0",
        &[
            aml_name_decl("_HID", &aml_string("ARMH0011")),
            aml_name_decl("_UID", &encode_int(0)),
            aml_name_decl("_CRS", &crs),
        ],
    )
}

fn build_power_button_device() -> Vec<u8> {
    aml_device(
        "PWRB",
        &[
            aml_name_decl("_HID", &aml_string("PNP0C0C")),
            aml_name_decl("_UID", &encode_int(0)),
            aml_name_decl("_STA", &encode_int(0x0F)),
        ],
    )
}

fn build_ged_device() -> Vec<u8> {
    // ACPI0013 `_CRS` must contain ONLY Interrupt resources (Linux `drivers/acpi/evged.c`
    // rejects non-IRQ descriptors with -EINVAL); the event status MMIO page is declared
    // via `OperationRegion(EREG, SystemMemory, ACPI_GED_BASE, 4)` below, matching QEMU.
    let crs = aml_resource_template(&[
        // Edge-triggered, Active-High, Exclusive GIC SPI (`INTID_ACPI_GED = 40`).
        aml_interrupt(true, true, false, false, &[INTID_ACPI_GED]),
    ]);
    let op_region = aml_op_region("EREG", REGION_SYSTEM_MEMORY, ACPI_GED_BASE, 4);
    let field = aml_field("EREG", FIELD_DWORD_NOLOCK_WRITE_AS_ZEROS, &[("ESEL", 32)]);

    // Accept both bit 0 (0x01) and QEMU's ACPI_GED_PWR_DOWN_EVT (bit 1 = 0x02)
    // as power-button shutdown notifications (`Notify(\_SB.PWRB, 0x80)`).
    let evt_method = aml_method(
        "_EVT",
        1,
        true,
        &[
            aml_store(&encode_name_string("ESEL"), &aml_local(0)),
            aml_if(&aml_and(&aml_local(0), &encode_int(0x03), None), &[aml_notify("\\_SB.PWRB", 0x80)]),
        ],
    );

    aml_device(
        "GED0",
        &[
            aml_name_decl("_HID", &aml_string("ACPI0013")),
            aml_name_decl("_UID", &encode_int(0)),
            aml_name_decl("_CRS", &crs),
            op_region,
            field,
            evt_method,
        ],
    )
}

fn build_tpm_device() -> Vec<u8> {
    let crs = aml_resource_template(&[aml_memory32_fixed(true, TPM_CRB_BASE as u32, TPM_CRB_SIZE as u32)]);
    aml_device(
        "TPM0",
        &[
            aml_name_decl("_HID", &aml_string("MSFT0101")),
            aml_name_decl("_CID", &aml_string("MSFT0101")),
            aml_name_decl("_STR", &aml_unicode("TPM 2.0 Device")),
            aml_name_decl("_UID", &encode_int(1)),
            aml_name_decl("_STA", &encode_int(0x0F)),
            aml_name_decl("_CRS", &crs),
        ],
    )
}

fn build_vmbus_device(hv: Arm64HypervAcpiConfig) -> Vec<u8> {
    assert!((16..=1019).contains(&hv.vmbus_gsi), "VMBus requires a GIC PPI or SPI");
    let last = hv
        .mmio_size
        .checked_sub(1)
        .and_then(|n| hv.mmio_base.checked_add(n))
        .expect("empty or wrapping VMBus MMIO window");
    let mmio =
        aml_qword_memory(false, true, true, MEM_NON_CACHEABLE, true, 0, hv.mmio_base, last, 0, hv.mmio_size);
    // The userspace SynIC pulses an exclusive, active-high GIC line.
    let irq = aml_interrupt(true, true, false, false, &[hv.vmbus_gsi]);
    aml_device(
        "VMOD",
        &[
            aml_name_decl("_HID", &aml_string("ACPI0004")),
            aml_name_decl("_UID", &encode_int(0)),
            aml_name_decl("_CCA", &encode_int(1)),
            aml_name_decl("_CRS", &aml_resource_template(&[mmio])),
            aml_device(
                "VMBS",
                &[
                    // Windows expects this legacy mixed-case ID, as on Q35.
                    aml_name_decl("_HID", &aml_string("VMBus")),
                    aml_name_decl("_CID", &aml_string("VMBUS")),
                    aml_name_decl("_UID", &encode_int(0)),
                    aml_name_decl("_STA", &encode_int(0x0F)),
                    aml_name_decl("_CCA", &encode_int(1)),
                    aml_name_decl("_CRS", &aml_resource_template(&[irq])),
                ],
            ),
        ],
    )
}

fn build_pci_link_devices() -> Vec<Vec<u8>> {
    let mut devs = Vec::with_capacity(PCI_PIN_COUNT as usize);
    for i in 0..PCI_PIN_COUNT {
        let gsi = INTID_PCIE_INTA + i;
        let irq_res = aml_resource_template(&[aml_interrupt(true, false, false, false, &[gsi])]);
        let dev = aml_device(
            &format!("L00{i:X}"),
            &[
                aml_name_decl("_HID", &aml_string("PNP0C0F")),
                aml_name_decl("_UID", &encode_int(u64::from(i))),
                aml_name_decl("_PRS", &irq_res),
                aml_name_decl("_CRS", &irq_res),
                aml_method("_SRS", 1, false, &[]),
            ],
        );
        devs.push(dev);
    }
    devs
}

fn build_pci_root_device(layout: IpaLayout) -> Vec<u8> {
    let (base, size) = (layout.pcie_mmio64_base, layout.pcie_mmio64_size);
    let last = size
        .checked_sub(1)
        .and_then(|offset| base.checked_add(offset))
        .expect("empty or wrapping PCI MMIO64 window");

    // 32 slots * 4 INTx pins, swizzled `(slot + pin) % 4` matching `dtb.rs` and QEMU GPEX.
    let mut prt_entries = Vec::with_capacity((PCI_SLOT_COUNT * PCI_PIN_COUNT) as usize);
    for slot in 0..PCI_SLOT_COUNT {
        for pin in 0..PCI_PIN_COUNT {
            let gsi_idx = (slot + pin) % PCI_PIN_COUNT;
            let entry = aml_package(&[
                encode_int(u64::from((slot << 16) | 0xFFFF)),
                encode_int(u64::from(pin)),
                encode_name_string(&format!("L00{gsi_idx:X}")),
                encode_int(0),
            ]);
            prt_entries.push(entry);
        }
    }
    let prt = aml_name_decl("_PRT", &aml_var_package(&prt_entries));

    let cba = aml_method("_CBA", 0, false, &[aml_return(&encode_int(layout.pcie_ecam_base))]);

    let crs = aml_resource_template(&[
        aml_word_bus_number(true, true, false, 0, 0, 255, 0, 256),
        aml_dword_memory(
            false,
            true,
            true,
            MEM_NON_CACHEABLE,
            true,
            0,
            PCIE_MMIO32_BASE as u32,
            (PCIE_MMIO32_BASE + PCIE_MMIO32_SIZE - 1) as u32,
            0,
            PCIE_MMIO32_SIZE as u32,
        ),
        aml_qword_memory(false, true, true, MEM_NON_CACHEABLE, true, 0, base, last, 0, size),
    ]);

    // Reserve the 256 MiB ECAM window as a motherboard resource (`PNP0C02`),
    // matching QEMU `gpex-acpi.c` (`RES0`) for Linux and Windows MCFG validation.
    let res0_crs = aml_resource_template(&[aml_qword_memory(
        false,
        true,
        true,
        MEM_NON_CACHEABLE,
        true,
        0,
        layout.pcie_ecam_base,
        layout.pcie_ecam_base + layout.pcie_ecam_size - 1,
        0,
        layout.pcie_ecam_size,
    )]);
    let res0 = aml_device(
        "RES0",
        &[aml_name_decl("_HID", &aml_string("PNP0C02")), aml_name_decl("_CRS", &res0_crs)],
    );

    aml_device(
        "PCI0",
        &[
            aml_name_decl("_HID", &aml_eisaid("PNP0A08")),
            aml_name_decl("_CID", &aml_eisaid("PNP0A03")),
            aml_name_decl("_SEG", &encode_int(0)),
            aml_name_decl("_BBN", &encode_int(0)),
            aml_name_decl("_UID", &encode_int(0)),
            aml_name_decl("_STR", &aml_unicode("PCIe 0 Device")),
            aml_name_decl("_CCA", &encode_int(1)),
            prt,
            cba,
            aml_name_decl("_CRS", &crs),
            build_pci_host_bridge_osc_method(),
            res0,
        ],
    )
}

/// Build the complete DSDT AML definition block (everything following the 36-byte SDT header).
pub fn build_dsdt_aml(cfg: &AcpiConfig) -> Vec<u8> {
    assert!(cfg.num_cpus >= 1, "ACPI DSDT requires at least 1 CPU");
    let mut sb_children = Vec::with_capacity(cfg.num_cpus as usize + 10);

    for cpu in 0..cfg.num_cpus {
        sb_children.push(build_cpu_device(cpu));
    }
    sb_children.push(build_uart_device());
    sb_children.push(build_power_button_device());
    sb_children.push(build_ged_device());
    if cfg.tpm_enabled {
        sb_children.push(build_tpm_device());
    }
    sb_children.extend(build_pci_link_devices());
    sb_children.push(build_pci_root_device(cfg.ipa_layout));
    if let Some(hv) = cfg.hyperv {
        sb_children.push(build_vmbus_device(hv));
    }

    aml_scope("\\_SB", &sb_children)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkg_length_encoding_covers_all_boundaries() {
        // 1-byte inclusive (payload <= 62 => total <= 63).
        assert_eq!(encode_pkg_length(0, true), vec![1]);
        assert_eq!(encode_pkg_length(62, true), vec![63]);

        // 2-byte inclusive (payload = 63 => total = 65 = 0x41 => [0x41, 0x04]).
        assert_eq!(encode_pkg_length(63, true), vec![0x41, 0x04]);
        // Match QEMU golden _PRT VarPackage: payload 1850 => total 1852 = 0x73C => [0x4C, 0x73].
        assert_eq!(encode_pkg_length(1850, true), vec![0x4C, 0x73]);
        // Max 2-byte inclusive: payload 4093 => total 4095 = 0xFFF => [0x4F, 0xFF].
        assert_eq!(encode_pkg_length(4093, true), vec![0x4F, 0xFF]);

        // 3-byte inclusive: payload 4094 => total 4097 = 0x1001 => [0x81, 0x00, 0x01].
        assert_eq!(encode_pkg_length(4094, true), vec![0x81, 0x00, 0x01]);
        assert_eq!(encode_pkg_length(1_048_572, true), vec![0x8F, 0xFF, 0xFF]);

        // 4-byte inclusive: payload 1_048_573 => total 1_048_577 = 0x100001.
        assert_eq!(encode_pkg_length(1_048_573, true), vec![0xC1, 0x00, 0x00, 0x01]);

        // Non-inclusive (NamedField bit widths): 32 bits => [0x20], 63 bits => [0x3F].
        assert_eq!(encode_pkg_length(32, false), vec![0x20]);
        assert_eq!(encode_pkg_length(63, false), vec![0x3F]);
        assert_eq!(encode_pkg_length(64, false), vec![0x40, 0x04]);
    }

    #[test]
    fn name_string_eisaid_and_osc_match_qemu_golden_bytes() {
        assert_eq!(encode_name_string("\\_SB"), b"\\_SB_");
        assert_eq!(encode_name_string("\\_SB.PWRB"), b"\\\x2e_SB_PWRB");
        assert_eq!(encode_name_string("COM0"), b"COM0");
        assert_eq!(aml_eisaid("PNP0A08"), vec![0x0C, 0x41, 0xD0, 0x0A, 0x08]);
        assert_eq!(aml_eisaid("PNP0A03"), vec![0x0C, 0x41, 0xD0, 0x0A, 0x03]);

        // Exact 125-byte golden _OSC method verified against QEMU aarch64 virt DSDT.
        let expected_osc: &[u8] = &[
            0x14, 0x4c, 0x07, 0x5f, 0x4f, 0x53, 0x43, 0x04, 0x8a, 0x6b, 0x00, 0x43, 0x44, 0x57, 0x31, 0xa0,
            0x4e, 0x05, 0x93, 0x68, 0x11, 0x13, 0x0a, 0x10, 0x5b, 0x4d, 0xdb, 0x33, 0xf7, 0x1f, 0x1c, 0x40,
            0x96, 0x57, 0x74, 0x41, 0xc0, 0x3d, 0xd7, 0x66, 0x8a, 0x6b, 0x0a, 0x04, 0x43, 0x44, 0x57, 0x32,
            0x8a, 0x6b, 0x0a, 0x08, 0x43, 0x44, 0x57, 0x33, 0x70, 0x43, 0x44, 0x57, 0x33, 0x60, 0x7b, 0x60,
            0x0a, 0x1f, 0x60, 0xa0, 0x10, 0x92, 0x93, 0x69, 0x01, 0x7d, 0x43, 0x44, 0x57, 0x31, 0x0a, 0x08,
            0x43, 0x44, 0x57, 0x31, 0xa0, 0x13, 0x92, 0x93, 0x43, 0x44, 0x57, 0x33, 0x60, 0x7d, 0x43, 0x44,
            0x57, 0x31, 0x0a, 0x10, 0x43, 0x44, 0x57, 0x31, 0x70, 0x60, 0x43, 0x44, 0x57, 0x33, 0xa1, 0x0c,
            0x7d, 0x43, 0x44, 0x57, 0x31, 0x0a, 0x04, 0x43, 0x44, 0x57, 0x31, 0xa4, 0x6b,
        ];
        assert_eq!(build_pci_host_bridge_osc_method(), expected_osc);
    }
}
