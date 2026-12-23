// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Self-contained in-process TPM 2.0 backend (`BuiltinTpm2Backend`) core state,
//! lifecycle, capabilities, RNG, SHA-256 PCRs, clock, and algorithm parameter checks.

use std::collections::BTreeMap;
use std::io;
use std::sync::Mutex;
use std::time::Instant;

use super::TpmBackend;
use super::crypto::{hmac_sha256, sha256};
use super::proto::*;
use super::storage::{
    AuthSession, FIXED_TPM_PROPERTIES, LoadedObject, SUPPORTED_ALGS, SUPPORTED_COMMANDS,
    SUPPORTED_ECC_CURVES, TpmReader, VAR_TPM_PROPERTIES, parse_ecc_parms, parse_sym_def, push_tpm2b,
};

pub(super) struct BuiltinTpm2State {
    started: bool,
    pub(super) locality: u8,
    pub(super) pcr_sha256: [[u8; TPM_SHA256_DIGEST_SIZE]; TPM_PCR_COUNT],
    pcr_update_counter: u32,
    reset_count: u32,
    restart_count: u32,
    boot_instant: Instant,
    pub(super) null_seed: [u8; 32],
    owner_seed: [u8; 32],
    endorsement_seed: [u8; 32],
    platform_seed: [u8; 32],
    pub(super) boot_context_key: [u8; 32],
    pub(super) context_counter: u64,
    pub(super) loaded_objects: BTreeMap<u32, LoadedObject>,
    pub(super) sessions: BTreeMap<u32, AuthSession>,
}

/// Fill `dst` using the provided OS CSPRNG callback (`0` = success, non-zero = failure).
/// Strictly fail-closed with `Err(TPM_RC_FAILURE)` on any entropy failure (no PRNG fallback).
pub(super) fn fill_random_with<F>(dst: &mut [u8], mut entropy_fn: F) -> Result<(), u32>
where
    F: FnMut(&mut [u8]) -> libc::c_int,
{
    for chunk in dst.chunks_mut(256) {
        if entropy_fn(chunk) != 0 {
            return Err(TPM_RC_FAILURE);
        }
    }
    Ok(())
}

impl BuiltinTpm2State {
    fn try_new() -> io::Result<Self> {
        let mut st = Self {
            started: false,
            locality: 0,
            pcr_sha256: [[0u8; TPM_SHA256_DIGEST_SIZE]; TPM_PCR_COUNT],
            pcr_update_counter: 0,
            reset_count: 0,
            restart_count: 0,
            boot_instant: Instant::now(),
            null_seed: [0u8; 32],
            owner_seed: [0u8; 32],
            endorsement_seed: [0u8; 32],
            platform_seed: [0u8; 32],
            boot_context_key: [0u8; 32],
            context_counter: 0,
            loaded_objects: BTreeMap::new(),
            sessions: BTreeMap::new(),
        };
        let mut init_seeds = [0u8; 160];
        st.fill_random(&mut init_seeds)
            .map_err(|_| io::Error::other("getentropy failed while seeding builtin TPM2"))?;
        st.null_seed.copy_from_slice(&init_seeds[0..32]);
        st.owner_seed.copy_from_slice(&init_seeds[32..64]);
        st.endorsement_seed.copy_from_slice(&init_seeds[64..96]);
        st.platform_seed.copy_from_slice(&init_seeds[96..128]);
        st.boot_context_key.copy_from_slice(&init_seeds[128..160]);
        Ok(st)
    }

    pub(super) fn fill_random(&mut self, dst: &mut [u8]) -> Result<(), u32> {
        fill_random_with(dst, |chunk| {
            // `getentropy` accepts up to 256 bytes per call on macOS/POSIX.
            // SAFETY: `chunk.as_mut_ptr()` is valid for writes of `chunk.len()` bytes.
            unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) }
        })
    }

    pub(super) fn hierarchy_seed(&self, hierarchy: u32) -> Result<&[u8; 32], u32> {
        match hierarchy {
            TPM_RH_NULL => Ok(&self.null_seed),
            TPM_RH_OWNER => Ok(&self.owner_seed),
            TPM_RH_ENDORSEMENT => Ok(&self.endorsement_seed),
            TPM_RH_PLATFORM => Ok(&self.platform_seed),
            _ => Err(TPM_RC_HIERARCHY),
        }
    }

    pub(super) fn context_mac_key(&self, hierarchy: u32) -> [u8; 32] {
        if hierarchy == TPM_RH_NULL {
            hmac_sha256(&self.null_seed, b"CONTEXT_NULL\0")
        } else {
            hmac_sha256(&self.boot_context_key, &hierarchy.to_be_bytes())
        }
    }

    pub(super) fn entity_name(&self, handle: u32) -> Vec<u8> {
        if let Some(obj) = self.loaded_objects.get(&handle) {
            obj.name.clone()
        } else {
            handle.to_be_bytes().to_vec()
        }
    }

    pub(super) fn entity_auth_value(&self, handle: u32) -> Vec<u8> {
        if let Some(obj) = self.loaded_objects.get(&handle) { obj.auth_value.clone() } else { Vec::new() }
    }

    pub(super) fn allocate_transient_handle(&self) -> Result<u32, u32> {
        if self.loaded_objects.len() >= TPM_MAX_LOADED_OBJECTS {
            return Err(TPM_RC_OBJECT_MEMORY);
        }
        let base = TPM_HT_TRANSIENT << 24;
        for slot in 0..(TPM_MAX_LOADED_OBJECTS as u32) {
            let h = base | slot;
            if !self.loaded_objects.contains_key(&h) {
                return Ok(h);
            }
        }
        Err(TPM_RC_OBJECT_MEMORY)
    }

    pub(super) fn allocate_session_handle(&self, session_type: u8) -> Result<u32, u32> {
        if self.sessions.len() >= TPM_MAX_ACTIVE_SESSIONS {
            return Err(TPM_RC_SESSION_MEMORY);
        }
        let ht = if session_type == TPM_SE_HMAC { TPM_HT_HMAC_SESSION } else { TPM_HT_POLICY_SESSION };
        let base = ht << 24;
        for slot in 0..(TPM_MAX_ACTIVE_SESSIONS as u32) {
            let h = base | slot;
            if !self.sessions.contains_key(&h) {
                return Ok(h);
            }
        }
        Err(TPM_RC_SESSION_MEMORY)
    }

    fn handle_startup(&mut self, params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let mut r = TpmReader::new(params);
        let startup_type = r.read_u16()?;
        match startup_type {
            TPM_SU_CLEAR => {
                if self.started {
                    return Err(TPM_RC_INITIALIZE);
                }
                let mut fresh = [0u8; 64];
                self.fill_random(&mut fresh)?;
                self.started = true;
                self.pcr_sha256 = [[0u8; TPM_SHA256_DIGEST_SIZE]; TPM_PCR_COUNT];
                self.pcr_update_counter = 0;
                self.reset_count = self.reset_count.wrapping_add(1);
                self.loaded_objects.clear();
                self.sessions.clear();
                self.null_seed.copy_from_slice(&fresh[0..32]);
                self.boot_context_key.copy_from_slice(&fresh[32..64]);
                Ok((None, Vec::new()))
            }
            TPM_SU_STATE => {
                if self.started {
                    return Err(TPM_RC_INITIALIZE);
                }
                let mut fresh_null = [0u8; 32];
                self.fill_random(&mut fresh_null)?;
                self.started = true;
                self.restart_count = self.restart_count.wrapping_add(1);
                self.loaded_objects.clear();
                self.sessions.clear();
                self.null_seed = fresh_null;
                Ok((None, Vec::new()))
            }
            _ => Err(TPM_RC_VALUE),
        }
    }

    fn handle_self_test(&self, params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        if params.is_empty() {
            return Err(TPM_RC_COMMAND_SIZE);
        }
        Ok((None, Vec::new()))
    }

    fn handle_shutdown(&mut self, params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let mut r = TpmReader::new(params);
        let shutdown_type = r.read_u16()?;
        if shutdown_type != TPM_SU_CLEAR && shutdown_type != TPM_SU_STATE {
            return Err(TPM_RC_VALUE);
        }
        self.started = false;
        Ok((None, Vec::new()))
    }

    fn handle_get_random(&mut self, params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let mut r = TpmReader::new(params);
        let requested = usize::from(r.read_u16()?);
        let count = requested.min(TPM_MAX_GET_RANDOM_BYTES);
        let mut bytes = vec![0u8; count];
        self.fill_random(&mut bytes)?;
        let mut out = Vec::with_capacity(2 + count);
        push_tpm2b(&mut out, &bytes);
        Ok((None, out))
    }

    fn live_var_property(&self, id: u32, baseline: u32) -> u32 {
        match id {
            0x203 => self.loaded_objects.len() as u32,
            0x204 => 3usize.saturating_sub(self.loaded_objects.len()) as u32,
            0x205 => self.sessions.len() as u32,
            0x206 => TPM_MAX_ACTIVE_SESSIONS.saturating_sub(self.sessions.len()) as u32,
            0x207 => 3usize.saturating_sub(self.loaded_objects.len()) as u32,
            _ => baseline,
        }
    }

    fn handle_get_capability(&self, params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let mut r = TpmReader::new(params);
        let cap = r.read_u32()?;
        let prop = r.read_u32()?;
        let prop_count = r.read_u32()?;
        let max_count = (prop_count as usize).min(256);

        let mut body = Vec::new();
        let more_data: u8;

        match cap {
            TPM_CAP_TPM_PROPERTIES => {
                let is_var = (0x200..0x300).contains(&prop);
                let table: &[(u32, u32)] = if prop < 0x200 {
                    FIXED_TPM_PROPERTIES
                } else if is_var {
                    VAR_TPM_PROPERTIES
                } else {
                    &[]
                };
                let start_idx = table.partition_point(|&(id, _)| id < prop);
                let matching = &table[start_idx..];
                let take = matching.len().min(max_count);
                more_data = u8::from(matching.len() > take);

                body.extend_from_slice(&(take as u32).to_be_bytes());
                for &(id, val) in &matching[..take] {
                    let effective = if is_var { self.live_var_property(id, val) } else { val };
                    body.extend_from_slice(&id.to_be_bytes());
                    body.extend_from_slice(&effective.to_be_bytes());
                }
            }
            TPM_CAP_PCRS => {
                if max_count == 0 {
                    more_data = 1;
                    body.extend_from_slice(&0u32.to_be_bytes());
                } else {
                    more_data = 0;
                    // `TPML_PCR_SELECTION`: 1 SHA-256 bank, 3-byte bitmap covering PCRs 0..=23.
                    body.extend_from_slice(&1u32.to_be_bytes());
                    body.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
                    body.push(3);
                    body.extend_from_slice(&[0xFF, 0xFF, 0xFF]);
                }
            }
            TPM_CAP_COMMANDS => {
                let start_idx = SUPPORTED_COMMANDS.partition_point(|&cca| (cca & 0xFFFF) < prop);
                let matching = &SUPPORTED_COMMANDS[start_idx..];
                let take = matching.len().min(max_count);
                more_data = u8::from(matching.len() > take);

                body.extend_from_slice(&(take as u32).to_be_bytes());
                for &cca in &matching[..take] {
                    body.extend_from_slice(&cca.to_be_bytes());
                }
            }
            TPM_CAP_ALGS => {
                let start_idx = SUPPORTED_ALGS.partition_point(|&(alg, _)| u32::from(alg) < prop);
                let matching = &SUPPORTED_ALGS[start_idx..];
                let take = matching.len().min(max_count);
                more_data = u8::from(matching.len() > take);

                body.extend_from_slice(&(take as u32).to_be_bytes());
                for &(alg, attrs) in &matching[..take] {
                    body.extend_from_slice(&alg.to_be_bytes());
                    body.extend_from_slice(&attrs.to_be_bytes());
                }
            }
            TPM_CAP_ECC_CURVES => {
                let start_idx = SUPPORTED_ECC_CURVES.partition_point(|&c| u32::from(c) < prop);
                let matching = &SUPPORTED_ECC_CURVES[start_idx..];
                let take = matching.len().min(max_count);
                more_data = u8::from(matching.len() > take);

                body.extend_from_slice(&(take as u32).to_be_bytes());
                for &curve in &matching[..take] {
                    body.extend_from_slice(&curve.to_be_bytes());
                }
            }
            TPM_CAP_HANDLES => {
                let ht = prop >> 24;
                let matching: Vec<u32> = match ht {
                    TPM_HT_TRANSIENT => self.loaded_objects.keys().copied().filter(|&h| h >= prop).collect(),
                    TPM_HT_HMAC_SESSION | TPM_HT_POLICY_SESSION => {
                        self.sessions.keys().copied().filter(|&h| (h >> 24) == ht && h >= prop).collect()
                    }
                    _ => Vec::new(),
                };
                let take = matching.len().min(max_count);
                more_data = u8::from(matching.len() > take);
                body.extend_from_slice(&(take as u32).to_be_bytes());
                for &h in &matching[..take] {
                    body.extend_from_slice(&h.to_be_bytes());
                }
            }
            TPM_CAP_PP_COMMANDS | TPM_CAP_AUDIT_COMMANDS | TPM_CAP_PCR_PROPERTIES => {
                more_data = 0;
                body.extend_from_slice(&0u32.to_be_bytes());
            }
            _ => return Err(TPM_RC_VALUE),
        }

        let mut out = Vec::with_capacity(1 + 4 + body.len());
        out.push(more_data);
        out.extend_from_slice(&cap.to_be_bytes());
        out.extend_from_slice(&body);
        Ok((None, out))
    }

    fn handle_pcr_read(&self, params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let mut r = TpmReader::new(params);
        let sel_count = r.read_u32()? as usize;
        if sel_count > 16 {
            return Err(TPM_RC_SIZE);
        }

        let mut sel_out = Vec::new();
        sel_out.extend_from_slice(&(sel_count as u32).to_be_bytes());
        let mut digests: Vec<[u8; TPM_SHA256_DIGEST_SIZE]> = Vec::new();

        for _ in 0..sel_count {
            let hash = r.read_u16()?;
            let sizeof_select = usize::from(r.read_u8()?);
            if sizeof_select > 4 {
                return Err(TPM_RC_SIZE);
            }
            let in_bitmap = r.read_bytes(sizeof_select)?;

            let mut out_bitmap = vec![0u8; sizeof_select];
            if hash == TPM_ALG_SHA256 {
                for (pcr_idx, digest) in self.pcr_sha256.iter().enumerate() {
                    let byte_idx = pcr_idx / 8;
                    let mask = 1u8 << (pcr_idx % 8);
                    if byte_idx < sizeof_select && (in_bitmap[byte_idx] & mask) != 0 {
                        out_bitmap[byte_idx] |= mask;
                        digests.push(*digest);
                    }
                }
            }

            sel_out.extend_from_slice(&hash.to_be_bytes());
            sel_out.push(sizeof_select as u8);
            sel_out.extend_from_slice(&out_bitmap);
        }

        let mut out =
            Vec::with_capacity(4 + sel_out.len() + 4 + digests.len() * (2 + TPM_SHA256_DIGEST_SIZE));
        out.extend_from_slice(&self.pcr_update_counter.to_be_bytes());
        out.extend_from_slice(&sel_out);
        out.extend_from_slice(&(digests.len() as u32).to_be_bytes());
        for d in &digests {
            push_tpm2b(&mut out, d);
        }
        Ok((None, out))
    }

    fn handle_pcr_extend(&mut self, handles: &[u32], params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let pcr_handle = handles[0];
        let mut r = TpmReader::new(params);
        let digest_count = r.read_u32()? as usize;
        if digest_count > 16 {
            return Err(TPM_RC_SIZE);
        }

        let mut sha256_digests: Vec<[u8; TPM_SHA256_DIGEST_SIZE]> = Vec::new();
        for _ in 0..digest_count {
            let alg = r.read_u16()?;
            let digest_len = match alg {
                TPM_ALG_SHA1 => 20,
                TPM_ALG_SHA256 | TPM_ALG_SM3_256 => 32,
                TPM_ALG_SHA384 => 48,
                TPM_ALG_SHA512 => 64,
                TPM_ALG_NULL => 0,
                _ => return Err(TPM_RC_HASH),
            };
            let bytes = r.read_bytes(digest_len)?;
            if alg == TPM_ALG_SHA256 {
                let mut d = [0u8; TPM_SHA256_DIGEST_SIZE];
                d.copy_from_slice(bytes);
                sha256_digests.push(d);
            }
        }

        if pcr_handle != TPM_RH_NULL {
            let pcr_idx = pcr_handle as usize;
            if pcr_idx >= TPM_PCR_COUNT {
                return Err(TPM_RC_VALUE);
            }
            for digest in &sha256_digests {
                let mut block = [0u8; TPM_SHA256_DIGEST_SIZE * 2];
                block[..TPM_SHA256_DIGEST_SIZE].copy_from_slice(&self.pcr_sha256[pcr_idx]);
                block[TPM_SHA256_DIGEST_SIZE..].copy_from_slice(digest);
                self.pcr_sha256[pcr_idx] = sha256(&block);
                self.pcr_update_counter = self.pcr_update_counter.wrapping_add(1);
            }
        }
        Ok((None, Vec::new()))
    }

    fn handle_read_clock(&self) -> Result<(Option<u32>, Vec<u8>), u32> {
        let elapsed_ms = self.boot_instant.elapsed().as_millis() as u64;
        // `TPMS_TIME_INFO` (8B time + 8B clock + 4B reset + 4B restart + 1B safe).
        let mut out = Vec::with_capacity(25);
        out.extend_from_slice(&elapsed_ms.to_be_bytes());
        out.extend_from_slice(&elapsed_ms.to_be_bytes());
        out.extend_from_slice(&self.reset_count.to_be_bytes());
        out.extend_from_slice(&self.restart_count.to_be_bytes());
        out.push(1); // clockInfo.safe = YES
        Ok((None, out))
    }

    fn handle_test_parms(&self, params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let mut r = TpmReader::new(params);
        let alg_type = r.read_u16()?;
        match alg_type {
            TPM_ALG_SHA256 => Ok((None, Vec::new())),
            TPM_ALG_KEYEDHASH => {
                let scheme = r.read_u16()?;
                match scheme {
                    TPM_ALG_NULL => Ok((None, Vec::new())),
                    TPM_ALG_HMAC | TPM_ALG_XOR => {
                        let hash_alg = r.read_u16()?;
                        if hash_alg == TPM_ALG_SHA256 { Ok((None, Vec::new())) } else { Err(TPM_RC_HASH) }
                    }
                    _ => Err(TPM_RC_VALUE),
                }
            }
            TPM_ALG_ECC => {
                parse_ecc_parms(&mut r)?;
                Ok((None, Vec::new()))
            }
            TPM_ALG_SYMCIPHER => {
                let (sym_alg, _, _) = parse_sym_def(&mut r)?;
                if sym_alg == TPM_ALG_AES { Ok((None, Vec::new())) } else { Err(TPM_RC_SYMMETRIC) }
            }
            _ => Err(TPM_RC_TYPE),
        }
    }

    pub(super) fn dispatch_command(
        &mut self,
        cc: u32,
        handles: &[u32],
        params: &[u8],
    ) -> Result<(Option<u32>, Vec<u8>), u32> {
        match cc {
            TPM2_CC_STARTUP => self.handle_startup(params),
            TPM2_CC_SELF_TEST => self.handle_self_test(params),
            TPM2_CC_SHUTDOWN => self.handle_shutdown(params),
            TPM2_CC_GET_RANDOM => self.handle_get_random(params),
            TPM2_CC_GET_CAPABILITY => self.handle_get_capability(params),
            TPM2_CC_PCR_READ => self.handle_pcr_read(params),
            TPM2_CC_PCR_EXTEND => self.handle_pcr_extend(handles, params),
            TPM2_CC_READ_CLOCK => self.handle_read_clock(),
            TPM2_CC_TEST_PARMS => self.handle_test_parms(params),
            TPM2_CC_CREATE_PRIMARY => self.handle_create_primary(handles, params),
            TPM2_CC_READ_PUBLIC => self.handle_read_public(handles),
            TPM2_CC_CONTEXT_SAVE => self.handle_context_save(handles),
            TPM2_CC_CONTEXT_LOAD => self.handle_context_load(params),
            TPM2_CC_FLUSH_CONTEXT => self.handle_flush_context(params),
            TPM2_CC_START_AUTH_SESSION => self.handle_start_auth_session(handles, params),
            _ => Err(TPM_RC_COMMAND_CODE),
        }
    }
}

/// Self-contained in-process TPM 2.0 backend supporting core TPM 2.0 discovery,
/// random generation, SHA-256 PCR read/extend, clock, lifecycle, primary keys,
/// context management, and salted NIST P-256 ECDH / HMAC-SHA256 / AES-128-CFB sessions.
pub struct BuiltinTpm2Backend {
    state: Mutex<BuiltinTpm2State>,
}

impl BuiltinTpm2Backend {
    /// Construct a fresh in-process TPM 2.0 backend with OS CSPRNG seeds, returning an error
    /// if `libc::getentropy()` fails.
    pub fn try_new() -> io::Result<Self> {
        Ok(Self { state: Mutex::new(BuiltinTpm2State::try_new()?) })
    }

    /// Construct a fresh in-process TPM 2.0 backend with zeroed SHA-256 PCR banks.
    /// Fails closed (aborts/panics) if `libc::getentropy()` fails.
    pub fn new() -> Self {
        Self::try_new().expect("getentropy failed while initializing BuiltinTpm2Backend")
    }
}

impl Default for BuiltinTpm2Backend {
    fn default() -> Self {
        Self::new()
    }
}

impl TpmBackend for BuiltinTpm2Backend {
    fn execute(&self, cmd: &[u8]) -> Vec<u8> {
        if cmd.len() < TPM2_HEADER_SIZE {
            return tpm2_simple_response(TPM_RC_COMMAND_SIZE);
        }
        let tag = u16::from_be_bytes([cmd[0], cmd[1]]);
        if tag != TPM_ST_NO_SESSIONS && tag != TPM_ST_SESSIONS {
            return tpm2_simple_response(TPM_RC_BAD_TAG);
        }
        let declared_len = u32::from_be_bytes([cmd[2], cmd[3], cmd[4], cmd[5]]) as usize;
        if declared_len < TPM2_HEADER_SIZE || declared_len > cmd.len() {
            return tpm2_simple_response(TPM_RC_COMMAND_SIZE);
        }
        let cc = u32::from_be_bytes([cmd[6], cmd[7], cmd[8], cmd[9]]);
        let payload = &cmd[TPM2_HEADER_SIZE..declared_len];

        let Ok(mut st) = self.state.lock() else {
            return tpm2_simple_response(TPM_RC_FAILURE);
        };

        st.execute_command(tag, cc, payload)
    }

    fn set_locality(&self, locality: u8) {
        if locality <= 4
            && let Ok(mut st) = self.state.lock()
        {
            st.locality = locality;
        }
    }

    fn shutdown(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.started = false;
        }
    }

    // Clear here rather than rely on TPM2_Startup(CLEAR). A guest choosing TPM_SU_STATE must
    // not carry measurements of the previous boot over a platform reset.
    fn reset(&self) -> io::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.started = false;
        st.locality = 0;
        st.pcr_sha256 = [[0u8; TPM_SHA256_DIGEST_SIZE]; TPM_PCR_COUNT];
        st.pcr_update_counter = 0;
        st.loaded_objects.clear();
        st.sessions.clear();
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "builtin-tpm2"
    }
}
