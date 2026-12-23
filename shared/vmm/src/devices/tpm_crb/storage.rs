// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! TPM 2.0 wire reader, capability/property tables, loaded object & session storage, and parameter parsers.

use super::TPM_CRB_DATA_BUFFER_SIZE;
use super::proto::*;

// ---------------------------------------------------------------------------
// Safe big-endian TPM 2.0 wire reader helper
// ---------------------------------------------------------------------------

pub(super) struct TpmReader<'a> {
    data: &'a [u8],
    pub(super) pos: usize,
}

impl<'a> TpmReader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(super) fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub(super) fn read_u8(&mut self) -> Result<u8, u32> {
        let b = *self.data.get(self.pos).ok_or(TPM_RC_COMMAND_SIZE)?;
        self.pos += 1;
        Ok(b)
    }

    pub(super) fn read_u16(&mut self) -> Result<u16, u32> {
        let s = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }

    pub(super) fn read_u32(&mut self) -> Result<u32, u32> {
        let s = self.read_bytes(4)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }

    pub(super) fn read_u64(&mut self) -> Result<u64, u32> {
        let s = self.read_bytes(8)?;
        Ok(u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
    }

    pub(super) fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], u32> {
        let end = self.pos.checked_add(n).ok_or(TPM_RC_SIZE)?;
        if end > self.data.len() {
            return Err(TPM_RC_COMMAND_SIZE);
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub(super) fn read_tpm2b(&mut self) -> Result<&'a [u8], u32> {
        let len = usize::from(self.read_u16()?);
        self.read_bytes(len)
    }
}

pub(super) fn push_tpm2b(dst: &mut Vec<u8>, bytes: &[u8]) {
    dst.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    dst.extend_from_slice(bytes);
}

pub(super) fn pad_coord_32(src: &[u8]) -> Result<[u8; 32], u32> {
    if src.len() > 32 {
        return Err(TPM_RC_SIZE);
    }
    let mut out = [0u8; 32];
    out[32 - src.len()..].copy_from_slice(src);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Capability & Property Tables
// ---------------------------------------------------------------------------

// `TPMA_CC` bitfields (TCG TPM 2.0 Part 2 Table 29).
const TPMA_CC_NV: u32 = 1 << 22;
const TPMA_CC_FLUSHED: u32 = 1 << 24;
pub(super) const TPMA_CC_CHANDLES_SHIFT: u32 = 25;
pub(super) const TPMA_CC_RHANDLE: u32 = 1 << 28;

// Supported `TPMA_CC` entries sorted strictly ascending by command index (bits 15:0).
// Linux `tpm2-cmd.c` caches these in `cc_attrs_tbl` and both `tpm2-space.c` and
// `tpm2-sessions.c` rely on `cHandles` (bits [27:25]) and `rHandle` (bit 28).
pub(super) const SUPPORTED_COMMANDS: &[u32] = &[
    TPM2_CC_CREATE_PRIMARY | (1 << TPMA_CC_CHANDLES_SHIFT) | TPMA_CC_RHANDLE,
    TPM2_CC_SELF_TEST,
    TPM2_CC_STARTUP,
    TPM2_CC_SHUTDOWN,
    TPM2_CC_CONTEXT_LOAD | TPMA_CC_RHANDLE,
    TPM2_CC_CONTEXT_SAVE | (1 << TPMA_CC_CHANDLES_SHIFT),
    TPM2_CC_FLUSH_CONTEXT | TPMA_CC_FLUSHED,
    TPM2_CC_READ_PUBLIC | (1 << TPMA_CC_CHANDLES_SHIFT),
    TPM2_CC_START_AUTH_SESSION | (2 << TPMA_CC_CHANDLES_SHIFT) | TPMA_CC_RHANDLE,
    TPM2_CC_GET_CAPABILITY,
    TPM2_CC_GET_RANDOM,
    TPM2_CC_PCR_READ,
    TPM2_CC_READ_CLOCK,
    TPM2_CC_PCR_EXTEND | TPMA_CC_NV | (1 << TPMA_CC_CHANDLES_SHIFT),
    TPM2_CC_TEST_PARMS,
];

// `TPMA_ALGORITHM` bitfields (TCG TPM 2.0 Part 2 Table 30).
const TPMA_ALGORITHM_ASYMMETRIC: u32 = 1 << 0;
const TPMA_ALGORITHM_SYMMETRIC: u32 = 1 << 1;
const TPMA_ALGORITHM_HASH: u32 = 1 << 2;
const TPMA_ALGORITHM_OBJECT: u32 = 1 << 3;
const TPMA_ALGORITHM_SIGNING: u32 = 1 << 8;
const TPMA_ALGORITHM_ENCRYPTING: u32 = 1 << 9;

// Supported algorithms sorted strictly ascending by `TPM_ALG_ID`.
pub(super) const SUPPORTED_ALGS: &[(u16, u32)] = &[
    (TPM_ALG_HMAC, TPMA_ALGORITHM_HASH | TPMA_ALGORITHM_SIGNING),
    (TPM_ALG_AES, TPMA_ALGORITHM_SYMMETRIC),
    (
        TPM_ALG_KEYEDHASH,
        TPMA_ALGORITHM_HASH | TPMA_ALGORITHM_OBJECT | TPMA_ALGORITHM_SIGNING | TPMA_ALGORITHM_ENCRYPTING,
    ),
    (TPM_ALG_SHA256, TPMA_ALGORITHM_HASH),
    (TPM_ALG_ECC, TPMA_ALGORITHM_ASYMMETRIC | TPMA_ALGORITHM_OBJECT),
    (TPM_ALG_CFB, TPMA_ALGORITHM_SYMMETRIC | TPMA_ALGORITHM_ENCRYPTING),
];

pub(super) const SUPPORTED_ECC_CURVES: &[u16] = &[TPM_ECC_NIST_P256];

// `PT_FIXED` (`0x100..=0x1FF`) properties sorted strictly ascending by `TPM_PT` ID.
pub(super) const FIXED_TPM_PROPERTIES: &[(u32, u32)] = &[
    (0x100, 0x322E_3000),                     // TPM_PT_FAMILY_INDICATOR ("2.0\0")
    (0x101, 0),                               // TPM_PT_LEVEL
    (0x102, 159),                             // TPM_PT_REVISION (1.59)
    (0x103, 1),                               // TPM_PT_DAY_OF_YEAR
    (0x104, 2026),                            // TPM_PT_YEAR
    (0x105, 0x4748_5354),                     // TPM_PT_MANUFACTURER ("GHST")
    (0x106, 0x4775_6573),                     // TPM_PT_VENDOR_STRING_1 ("Gues")
    (0x107, 0x7468_6F75),                     // TPM_PT_VENDOR_STRING_2 ("thou")
    (0x108, 0x7365_0000),                     // TPM_PT_VENDOR_STRING_3 ("se\0\0")
    (0x109, 0x0000_0000),                     // TPM_PT_VENDOR_STRING_4
    (0x10A, 1),                               // TPM_PT_VENDOR_TPM_TYPE
    (0x10B, 0x0001_0000),                     // TPM_PT_FIRMWARE_VERSION_1 (v1.0)
    (0x10C, 0x0000_0001),                     // TPM_PT_FIRMWARE_VERSION_2
    (0x10D, 1024),                            // TPM_PT_INPUT_BUFFER
    (0x10E, 3),                               // TPM_PT_HR_TRANSIENT_MIN
    (0x10F, 7),                               // TPM_PT_HR_PERSISTENT_MIN
    (0x110, 3),                               // TPM_PT_HR_LOADED_MIN
    (0x111, 64),                              // TPM_PT_ACTIVE_SESSIONS_MAX
    (0x112, TPM_PCR_COUNT as u32),            // TPM_PT_PCR_COUNT
    (0x113, 3),                               // TPM_PT_PCR_SELECT_MIN
    (0x114, 0xFFFF),                          // TPM_PT_CONTEXT_GAP_MAX
    (0x116, 0),                               // TPM_PT_NV_COUNTERS_MAX
    (0x117, 2048),                            // TPM_PT_NV_INDEX_MAX
    (0x118, 0x07),                            // TPM_PT_MEMORY
    (0x119, 1024),                            // TPM_PT_CLOCK_UPDATE
    (0x11A, TPM_ALG_SHA256 as u32),           // TPM_PT_CONTEXT_HASH
    (0x11B, TPM_ALG_AES as u32),              // TPM_PT_CONTEXT_SYM
    (0x11C, 128),                             // TPM_PT_CONTEXT_SYM_SIZE
    (0x11D, 255),                             // TPM_PT_ORDERLY_COUNT
    (0x11E, TPM_CRB_DATA_BUFFER_SIZE as u32), // TPM_PT_MAX_COMMAND_SIZE (3968)
    (0x11F, TPM_CRB_DATA_BUFFER_SIZE as u32), // TPM_PT_MAX_RESPONSE_SIZE (3968)
    (0x120, TPM_SHA256_DIGEST_SIZE as u32),   // TPM_PT_MAX_DIGEST (32)
    (0x121, 1024),                            // TPM_PT_MAX_OBJECT_CONTEXT
    (0x122, 512),                             // TPM_PT_MAX_SESSION_CONTEXT
    (0x123, 0x322E_3000),                     // TPM_PT_PS_FAMILY_INDICATOR
    (0x124, 0),                               // TPM_PT_PS_LEVEL
    (0x125, 105),                             // TPM_PT_PS_REVISION
    (0x126, 1),                               // TPM_PT_PS_DAY_OF_YEAR
    (0x127, 2026),                            // TPM_PT_PS_YEAR
    (0x128, 128),                             // TPM_PT_SPLIT_MAX
    (0x129, SUPPORTED_COMMANDS.len() as u32), // TPM_PT_TOTAL_COMMANDS
    (0x12A, SUPPORTED_COMMANDS.len() as u32), // TPM_PT_LIBRARY_COMMANDS
    (0x12B, 0),                               // TPM_PT_VENDOR_COMMANDS
    (0x12C, 1024),                            // TPM_PT_NV_BUFFER_MAX
    (0x12D, 0),                               // TPM_PT_MODES
    (0x12E, 1024),                            // TPM_PT_MAX_CAP_BUFFER
];

// `PT_VAR` (`0x200..=0x2FF`) baseline properties sorted strictly ascending by `TPM_PT` ID.
pub(super) const VAR_TPM_PROPERTIES: &[(u32, u32)] = &[
    (0x200, 0),    // TPM_PT_PERMANENT
    (0x201, 0x07), // TPM_PT_STARTUP_CLEAR (phEnable | shEnable | ehEnable)
    (0x202, 0),    // TPM_PT_HR_NV_INDEX
    (0x203, 0),    // TPM_PT_HR_LOADED
    (0x204, 3),    // TPM_PT_HR_LOADED_AVAIL
    (0x205, 0),    // TPM_PT_HR_ACTIVE
    (0x206, 64),   // TPM_PT_HR_ACTIVE_AVAIL
    (0x207, 3),    // TPM_PT_HR_TRANSIENT_AVAIL
    (0x208, 0),    // TPM_PT_HR_PERSISTENT
    (0x209, 7),    // TPM_PT_HR_PERSISTENT_AVAIL
    (0x20A, 0),    // TPM_PT_NV_COUNTERS
    (0x20B, 7),    // TPM_PT_NV_COUNTERS_AVAIL
    (0x20C, 0),    // TPM_PT_ALGORITHM_SET
    (0x20D, 0),    // TPM_PT_LOADED_CURVES
    (0x20E, 0),    // TPM_PT_LOCKOUT_COUNTER
    (0x20F, 32),   // TPM_PT_MAX_AUTH_FAIL
    (0x210, 1000), // TPM_PT_LOCKOUT_INTERVAL
    (0x211, 1000), // TPM_PT_LOCKOUT_RECOVERY
];

// ---------------------------------------------------------------------------
// Loaded Objects, Authorization Sessions, and Command Metadata
// ---------------------------------------------------------------------------

pub(super) const CONTEXT_KIND_OBJECT: u8 = 1;
pub(super) const CONTEXT_KIND_SESSION: u8 = 2;

#[derive(Clone)]
pub(super) struct LoadedObject {
    pub(super) hierarchy: u32,
    pub(super) private_key: [u8; 32],
    pub(super) public_x: [u8; 32],
    pub(super) public_y: [u8; 32],
    pub(super) public_area: Vec<u8>,
    pub(super) name: Vec<u8>,
    pub(super) qualified_name: Vec<u8>,
    pub(super) auth_value: Vec<u8>,
}

impl LoadedObject {
    pub(super) fn encode_context_body(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(CONTEXT_KIND_OBJECT);
        out.extend_from_slice(&self.hierarchy.to_be_bytes());
        out.extend_from_slice(&self.private_key);
        out.extend_from_slice(&self.public_x);
        out.extend_from_slice(&self.public_y);
        push_tpm2b(&mut out, &self.public_area);
        push_tpm2b(&mut out, &self.name);
        push_tpm2b(&mut out, &self.qualified_name);
        push_tpm2b(&mut out, &self.auth_value);
        out
    }

    pub(super) fn decode_context_body(body: &[u8]) -> Result<Self, u32> {
        let mut r = TpmReader::new(body);
        if r.read_u8()? != CONTEXT_KIND_OBJECT {
            return Err(TPM_RC_INTEGRITY);
        }
        let hierarchy = r.read_u32()?;
        let private_key: [u8; 32] = r.read_bytes(32)?.try_into().map_err(|_| TPM_RC_INTEGRITY)?;
        let public_x: [u8; 32] = r.read_bytes(32)?.try_into().map_err(|_| TPM_RC_INTEGRITY)?;
        let public_y: [u8; 32] = r.read_bytes(32)?.try_into().map_err(|_| TPM_RC_INTEGRITY)?;
        let public_area = r.read_tpm2b()?.to_vec();
        let name = r.read_tpm2b()?.to_vec();
        let qualified_name = r.read_tpm2b()?.to_vec();
        let auth_value = r.read_tpm2b()?.to_vec();
        if r.remaining() != 0 {
            return Err(TPM_RC_INTEGRITY);
        }
        Ok(Self { hierarchy, private_key, public_x, public_y, public_area, name, qualified_name, auth_value })
    }
}

#[derive(Clone)]
pub(super) struct AuthSession {
    pub(super) session_type: u8,
    pub(super) auth_hash: u16,
    pub(super) sym_alg: u16,
    pub(super) sym_key_bits: u16,
    pub(super) sym_mode: u16,
    pub(super) session_key: Vec<u8>,
    pub(super) nonce_tpm: [u8; 32],
    pub(super) bound_entity_name: Option<Vec<u8>>,
}

impl AuthSession {
    pub(super) fn supports_aes128_cfb(&self) -> bool {
        self.sym_alg == TPM_ALG_AES && self.sym_key_bits == 128 && self.sym_mode == TPM_ALG_CFB
    }

    pub(super) fn encode_context_body(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(CONTEXT_KIND_SESSION);
        out.push(self.session_type);
        out.extend_from_slice(&self.auth_hash.to_be_bytes());
        out.extend_from_slice(&self.sym_alg.to_be_bytes());
        out.extend_from_slice(&self.sym_key_bits.to_be_bytes());
        out.extend_from_slice(&self.sym_mode.to_be_bytes());
        push_tpm2b(&mut out, &self.session_key);
        out.extend_from_slice(&self.nonce_tpm);
        match &self.bound_entity_name {
            Some(name) => {
                out.push(1);
                push_tpm2b(&mut out, name);
            }
            None => out.push(0),
        }
        out
    }

    pub(super) fn decode_context_body(body: &[u8]) -> Result<Self, u32> {
        let mut r = TpmReader::new(body);
        if r.read_u8()? != CONTEXT_KIND_SESSION {
            return Err(TPM_RC_INTEGRITY);
        }
        let session_type = r.read_u8()?;
        let auth_hash = r.read_u16()?;
        let sym_alg = r.read_u16()?;
        let sym_key_bits = r.read_u16()?;
        let sym_mode = r.read_u16()?;
        let session_key = r.read_tpm2b()?.to_vec();
        let nonce_tpm: [u8; 32] = r.read_bytes(32)?.try_into().map_err(|_| TPM_RC_INTEGRITY)?;
        let bound_entity_name = match r.read_u8()? {
            0 => None,
            1 => Some(r.read_tpm2b()?.to_vec()),
            _ => return Err(TPM_RC_INTEGRITY),
        };
        if r.remaining() != 0 {
            return Err(TPM_RC_INTEGRITY);
        }
        Ok(Self {
            session_type,
            auth_hash,
            sym_alg,
            sym_key_bits,
            sym_mode,
            session_key,
            nonce_tpm,
            bound_entity_name,
        })
    }
}

pub(super) struct CommandMeta {
    pub(super) c_handles: usize,
    pub(super) r_handle: bool,
    pub(super) auth_handles: usize,
    pub(super) can_decrypt_first_param: bool,
    pub(super) can_encrypt_first_rsp_param: bool,
}

pub(super) fn command_meta(cc: u32) -> Option<CommandMeta> {
    let m = match cc {
        TPM2_CC_CREATE_PRIMARY => CommandMeta {
            c_handles: 1,
            r_handle: true,
            auth_handles: 1,
            can_decrypt_first_param: true,
            can_encrypt_first_rsp_param: true,
        },
        TPM2_CC_SELF_TEST
        | TPM2_CC_STARTUP
        | TPM2_CC_SHUTDOWN
        | TPM2_CC_FLUSH_CONTEXT
        | TPM2_CC_GET_CAPABILITY
        | TPM2_CC_PCR_READ
        | TPM2_CC_READ_CLOCK
        | TPM2_CC_TEST_PARMS => CommandMeta {
            c_handles: 0,
            r_handle: false,
            auth_handles: 0,
            can_decrypt_first_param: false,
            can_encrypt_first_rsp_param: false,
        },
        TPM2_CC_CONTEXT_LOAD => CommandMeta {
            c_handles: 0,
            r_handle: true,
            auth_handles: 0,
            can_decrypt_first_param: false,
            can_encrypt_first_rsp_param: false,
        },
        TPM2_CC_CONTEXT_SAVE => CommandMeta {
            c_handles: 1,
            r_handle: false,
            auth_handles: 0,
            can_decrypt_first_param: false,
            can_encrypt_first_rsp_param: false,
        },
        TPM2_CC_READ_PUBLIC => CommandMeta {
            c_handles: 1,
            r_handle: false,
            auth_handles: 0,
            can_decrypt_first_param: false,
            can_encrypt_first_rsp_param: true,
        },
        TPM2_CC_START_AUTH_SESSION => CommandMeta {
            c_handles: 2,
            r_handle: true,
            auth_handles: 0,
            can_decrypt_first_param: true,
            can_encrypt_first_rsp_param: true,
        },
        TPM2_CC_GET_RANDOM => CommandMeta {
            c_handles: 0,
            r_handle: false,
            auth_handles: 0,
            can_decrypt_first_param: false,
            can_encrypt_first_rsp_param: true,
        },
        TPM2_CC_PCR_EXTEND => CommandMeta {
            c_handles: 1,
            r_handle: false,
            auth_handles: 1,
            can_decrypt_first_param: false,
            can_encrypt_first_rsp_param: false,
        },
        _ => return None,
    };
    Some(m)
}

pub(super) struct ParsedAuthCmd {
    pub(super) session_handle: u32,
    pub(super) nonce_caller: Vec<u8>,
    pub(super) attrs: u8,
    pub(super) hmac: Vec<u8>,
}

pub(super) fn parse_sym_def(r: &mut TpmReader<'_>) -> Result<(u16, u16, u16), u32> {
    let alg = r.read_u16()?;
    match alg {
        TPM_ALG_NULL => Ok((TPM_ALG_NULL, 0, TPM_ALG_NULL)),
        TPM_ALG_AES => {
            let key_bits = r.read_u16()?;
            let mode = r.read_u16()?;
            if key_bits != 128 || mode != TPM_ALG_CFB {
                return Err(TPM_RC_SYMMETRIC);
            }
            Ok((TPM_ALG_AES, key_bits, mode))
        }
        TPM_ALG_XOR => {
            let hash = r.read_u16()?;
            if hash != TPM_ALG_SHA256 {
                return Err(TPM_RC_HASH);
            }
            Ok((TPM_ALG_XOR, 0, hash))
        }
        _ => Err(TPM_RC_SYMMETRIC),
    }
}

pub(super) fn parse_ecc_parms(r: &mut TpmReader<'_>) -> Result<(), u32> {
    let _sym = parse_sym_def(r)?;
    let scheme = r.read_u16()?;
    match scheme {
        TPM_ALG_NULL => {}
        TPM_ALG_ECDSA | TPM_ALG_ECDH | TPM_ALG_SM2 | TPM_ALG_ECSCHNORR | TPM_ALG_ECMQV => {
            let _hash_alg = r.read_u16()?;
        }
        TPM_ALG_ECDAA => {
            let _hash_alg = r.read_u16()?;
            let _count = r.read_u16()?;
        }
        _ => return Err(TPM_RC_SCHEME),
    }
    let curve_id = r.read_u16()?;
    if curve_id != TPM_ECC_NIST_P256 {
        return Err(TPM_RC_CURVE);
    }
    let kdf_alg = r.read_u16()?;
    match kdf_alg {
        TPM_ALG_NULL => {}
        TPM_ALG_KDF1_SP800_56A | TPM_ALG_KDF2 | TPM_ALG_KDF1_SP800_108 => {
            let hash_alg = r.read_u16()?;
            if hash_alg != TPM_ALG_SHA256 {
                return Err(TPM_RC_HASH);
            }
        }
        _ => return Err(TPM_RC_SCHEME),
    }
    Ok(())
}
