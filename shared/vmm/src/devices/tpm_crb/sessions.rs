// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Primary key derivation, object/session context save & load, salted NIST P-256 ECDH
//! auth sessions, and HMAC-SHA256 / AES-128-CFB session command execution for `BuiltinTpm2Backend`.

use super::builtin::BuiltinTpm2State;
use super::crypto::{
    Sha256, aes128_cfb_decrypt, aes128_cfb_encrypt, constant_time_eq, hmac_sha256_parts, kdfa_sha256,
    kdfe_sha256, sha256,
};
use super::p256::{P256Jacobian, p256_derive_scalar, p256_point_from_be_bytes, p256_scalar_mul};
use super::proto::*;
use super::storage::{
    AuthSession, CONTEXT_KIND_OBJECT, CONTEXT_KIND_SESSION, LoadedObject, ParsedAuthCmd, TpmReader,
    command_meta, pad_coord_32, parse_ecc_parms, parse_sym_def, push_tpm2b,
};

impl BuiltinTpm2State {
    pub(super) fn handle_create_primary(
        &mut self,
        handles: &[u32],
        params: &[u8],
    ) -> Result<(Option<u32>, Vec<u8>), u32> {
        let primary_handle = handles[0];
        let seed = *self.hierarchy_seed(primary_handle)?;

        let mut r = TpmReader::new(params);
        // 1. `inSensitive` (`TPM2B_SENSITIVE_CREATE`).
        let in_sensitive_bytes = r.read_tpm2b()?;
        let mut sr = TpmReader::new(in_sensitive_bytes);
        let user_auth = sr.read_tpm2b()?.to_vec();
        let _sensitive_data = sr.read_tpm2b()?;

        // 2. `inPublic` (`TPM2B_PUBLIC` -> `TPMT_PUBLIC`).
        let in_public_bytes = r.read_tpm2b()?;
        let mut pr = TpmReader::new(in_public_bytes);
        let pub_type = pr.read_u16()?;
        if pub_type != TPM_ALG_ECC {
            return Err(TPM_RC_TYPE);
        }
        let name_alg = pr.read_u16()?;
        if name_alg != TPM_ALG_SHA256 {
            return Err(TPM_RC_HASH);
        }
        let _obj_attrs = pr.read_u32()?;
        let _auth_policy = pr.read_tpm2b()?;
        parse_ecc_parms(&mut pr)?;
        let unique_start = pr.pos;
        let _in_unique_x = pr.read_tpm2b()?;
        let _in_unique_y = pr.read_tpm2b()?;
        if pr.remaining() != 0 {
            return Err(TPM_RC_SIZE);
        }

        // 3. `outsideInfo` (`TPM2B_DATA`).
        let outside_info = r.read_tpm2b()?;

        // 4. `creationPCR` (`TPML_PCR_SELECTION`).
        let creation_pcr_start = r.pos;
        let pcr_sel_count = r.read_u32()? as usize;
        if pcr_sel_count > 16 {
            return Err(TPM_RC_SIZE);
        }
        let mut pcr_hasher = Sha256::new();
        for _ in 0..pcr_sel_count {
            let hash = r.read_u16()?;
            let sizeof_select = usize::from(r.read_u8()?);
            if sizeof_select > 4 {
                return Err(TPM_RC_SIZE);
            }
            let bitmap = r.read_bytes(sizeof_select)?;
            if hash == TPM_ALG_SHA256 {
                for (pcr_idx, digest) in self.pcr_sha256.iter().enumerate() {
                    let byte_idx = pcr_idx / 8;
                    let mask = 1u8 << (pcr_idx % 8);
                    if byte_idx < sizeof_select && (bitmap[byte_idx] & mask) != 0 {
                        pcr_hasher.update(digest);
                    }
                }
            }
        }
        let creation_pcr_raw = &params[creation_pcr_start..r.pos];
        let pcr_digest = pcr_hasher.finalize();

        // Deterministically derive NIST P-256 primary keypair from `(hierarchy_seed, inPublic)`.
        let template_hash = sha256(in_public_bytes);
        let derived = kdfa_sha256(&seed, b"PRIMARY", &template_hash, &[], 256);
        let derived_32: [u8; 32] = derived.try_into().map_err(|_| TPM_RC_FAILURE)?;
        let private_key = p256_derive_scalar(&derived_32);
        let (public_x, public_y) =
            p256_scalar_mul(&private_key, P256Jacobian::generator()).to_affine().ok_or(TPM_RC_FAILURE)?;

        // Build `outPublic` (`TPMT_PUBLIC` echoing all template fields with computed ECC point).
        let mut out_public_area = Vec::with_capacity(unique_start + 68);
        out_public_area.extend_from_slice(&in_public_bytes[..unique_start]);
        push_tpm2b(&mut out_public_area, &public_x);
        push_tpm2b(&mut out_public_area, &public_y);

        // Compute `name = [nameAlg(2B)] || SHA256(outPublic)` and `qualifiedName`.
        let pub_digest = sha256(&out_public_area);
        let mut name = Vec::with_capacity(2 + TPM_SHA256_DIGEST_SIZE);
        name.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
        name.extend_from_slice(&pub_digest);

        let mut qn_hasher = Sha256::new();
        qn_hasher.update(&primary_handle.to_be_bytes());
        qn_hasher.update(&name);
        let mut qualified_name = Vec::with_capacity(2 + TPM_SHA256_DIGEST_SIZE);
        qualified_name.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
        qualified_name.extend_from_slice(&qn_hasher.finalize());

        let obj_handle = self.allocate_transient_handle()?;
        let obj = LoadedObject {
            hierarchy: primary_handle,
            private_key,
            public_x,
            public_y,
            public_area: out_public_area.clone(),
            name: name.clone(),
            qualified_name,
            auth_value: user_auth,
        };
        self.loaded_objects.insert(obj_handle, obj);

        // Build `TPMS_CREATION_DATA`.
        let mut creation_data = Vec::new();
        creation_data.extend_from_slice(creation_pcr_raw);
        push_tpm2b(&mut creation_data, &pcr_digest);
        creation_data.push(1u8 << (self.locality.min(4))); // TPMA_LOCALITY
        creation_data.extend_from_slice(&TPM_ALG_NULL.to_be_bytes()); // parentNameAlg
        push_tpm2b(&mut creation_data, &primary_handle.to_be_bytes()); // parentName
        push_tpm2b(&mut creation_data, &primary_handle.to_be_bytes()); // parentQualifiedName
        push_tpm2b(&mut creation_data, outside_info);

        let creation_hash = sha256(&creation_data);

        // Build response parameters:
        // `outPublic`, `creationData`, `creationHash`, `creationTicket`, `name`.
        let mut out = Vec::new();
        push_tpm2b(&mut out, &out_public_area);
        push_tpm2b(&mut out, &creation_data);
        push_tpm2b(&mut out, &creation_hash);
        // `TPMT_TK_CREATION`: tag(TPM_ST_CREATION), hierarchy, digest (empty for TPM_RH_NULL).
        out.extend_from_slice(&TPM_ST_CREATION.to_be_bytes());
        out.extend_from_slice(&primary_handle.to_be_bytes());
        if primary_handle == TPM_RH_NULL {
            push_tpm2b(&mut out, &[]);
        } else {
            let tk_digest = hmac_sha256_parts(&seed, &[b"CREATION\0", &creation_hash, &name]);
            push_tpm2b(&mut out, &tk_digest);
        }
        push_tpm2b(&mut out, &name);

        Ok((Some(obj_handle), out))
    }

    pub(super) fn handle_read_public(&self, handles: &[u32]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let obj = self.loaded_objects.get(&handles[0]).ok_or(TPM_RC_REFERENCE_H0)?;
        let mut out = Vec::new();
        push_tpm2b(&mut out, &obj.public_area);
        push_tpm2b(&mut out, &obj.name);
        push_tpm2b(&mut out, &obj.qualified_name);
        Ok((None, out))
    }

    pub(super) fn handle_context_save(&mut self, handles: &[u32]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let save_handle = handles[0];
        let (sequence, saved_handle, hierarchy, inner_body) =
            if let Some(obj) = self.loaded_objects.get(&save_handle) {
                // Transient objects remain loaded after `ContextSave` until `FlushContext`.
                (0u64, TPM_HT_TRANSIENT << 24, obj.hierarchy, obj.encode_context_body())
            } else if let Some(sess) = self.sessions.remove(&save_handle) {
                // Active sessions are unloaded from volatile RAM upon `ContextSave`.
                self.context_counter = self.context_counter.wrapping_add(1);
                (self.context_counter, save_handle, TPM_RH_NULL, sess.encode_context_body())
            } else {
                return Err(TPM_RC_HANDLE);
            };

        let mac_key = self.context_mac_key(hierarchy);
        let mac = hmac_sha256_parts(
            &mac_key,
            &[&sequence.to_be_bytes(), &saved_handle.to_be_bytes(), &hierarchy.to_be_bytes(), &inner_body],
        );
        let mut blob = Vec::with_capacity(32 + inner_body.len());
        blob.extend_from_slice(&mac);
        blob.extend_from_slice(&inner_body);

        // `TPMS_CONTEXT`: sequence(8) || savedHandle(4) || hierarchy(4) || contextBlob(TPM2B).
        let mut out = Vec::with_capacity(18 + blob.len());
        out.extend_from_slice(&sequence.to_be_bytes());
        out.extend_from_slice(&saved_handle.to_be_bytes());
        out.extend_from_slice(&hierarchy.to_be_bytes());
        push_tpm2b(&mut out, &blob);
        Ok((None, out))
    }

    pub(super) fn handle_context_load(&mut self, params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let mut r = TpmReader::new(params);
        let sequence = r.read_u64()?;
        let saved_handle = r.read_u32()?;
        let hierarchy = r.read_u32()?;
        let blob = r.read_tpm2b()?;
        if blob.len() < 33 {
            return Err(TPM_RC_INTEGRITY);
        }
        let stored_mac = &blob[..32];
        let inner_body = &blob[32..];
        let mac_key = self.context_mac_key(hierarchy);
        let expected_mac = hmac_sha256_parts(
            &mac_key,
            &[&sequence.to_be_bytes(), &saved_handle.to_be_bytes(), &hierarchy.to_be_bytes(), inner_body],
        );
        if !constant_time_eq(stored_mac, &expected_mac) {
            return Err(TPM_RC_INTEGRITY);
        }

        match inner_body[0] {
            CONTEXT_KIND_OBJECT => {
                let obj = LoadedObject::decode_context_body(inner_body)?;
                let new_handle = self.allocate_transient_handle()?;
                self.loaded_objects.insert(new_handle, obj);
                Ok((Some(new_handle), Vec::new()))
            }
            CONTEXT_KIND_SESSION => {
                let sess = AuthSession::decode_context_body(inner_body)?;
                if !self.sessions.contains_key(&saved_handle)
                    && self.sessions.len() >= TPM_MAX_ACTIVE_SESSIONS
                {
                    return Err(TPM_RC_SESSION_MEMORY);
                }
                self.sessions.insert(saved_handle, sess);
                Ok((Some(saved_handle), Vec::new()))
            }
            _ => Err(TPM_RC_INTEGRITY),
        }
    }

    pub(super) fn handle_flush_context(&mut self, params: &[u8]) -> Result<(Option<u32>, Vec<u8>), u32> {
        let mut r = TpmReader::new(params);
        let flush_handle = r.read_u32()?;
        if self.loaded_objects.remove(&flush_handle).is_some()
            || self.sessions.remove(&flush_handle).is_some()
        {
            Ok((None, Vec::new()))
        } else {
            Err(TPM_RC_HANDLE)
        }
    }

    pub(super) fn handle_start_auth_session(
        &mut self,
        handles: &[u32],
        params: &[u8],
    ) -> Result<(Option<u32>, Vec<u8>), u32> {
        let tpm_key = handles[0];
        let bind = handles[1];

        let mut r = TpmReader::new(params);
        let nonce_caller = r.read_tpm2b()?;
        if nonce_caller.len() < 16 || nonce_caller.len() > 32 {
            return Err(TPM_RC_SIZE);
        }
        let encrypted_salt = r.read_tpm2b()?;
        let session_type = r.read_u8()?;
        if session_type != TPM_SE_HMAC && session_type != TPM_SE_POLICY && session_type != TPM_SE_TRIAL {
            return Err(TPM_RC_VALUE);
        }
        let (sym_alg, sym_key_bits, sym_mode) = parse_sym_def(&mut r)?;
        let auth_hash = r.read_u16()?;
        if auth_hash != TPM_ALG_SHA256 {
            return Err(TPM_RC_HASH);
        }

        // Recover salt via NIST P-256 ECDH + TCG KDFe("SECRET") when `tpmKey != TPM_RH_NULL`.
        let salt: Vec<u8> = if tpm_key == TPM_RH_NULL {
            if !encrypted_salt.is_empty() {
                return Err(TPM_RC_SIZE);
            }
            Vec::new()
        } else {
            let obj = self.loaded_objects.get(&tpm_key).ok_or(TPM_RC_REFERENCE_H0)?.clone();
            let mut sr = TpmReader::new(encrypted_salt);
            let qe_x = pad_coord_32(sr.read_tpm2b()?)?;
            let qe_y = pad_coord_32(sr.read_tpm2b()?)?;
            if sr.remaining() != 0 {
                return Err(TPM_RC_SIZE);
            }
            let qe_point = p256_point_from_be_bytes(&qe_x, &qe_y).ok_or(TPM_RC_ECC_POINT)?;
            let (z_x, _z_y) = p256_scalar_mul(&obj.private_key, qe_point).to_affine().ok_or(TPM_RC_VALUE)?;
            // Per TCG TPM 2.0 Part 1 §11.4.9.2 & Linux `tpm2_KDFe`:
            // `salt = KDFe(SHA256, Z.x, "SECRET\0", Q_e.x, Q_s.x, 256)`.
            kdfe_sha256(&z_x, b"SECRET", &qe_x, &obj.public_x, 256)
        };

        // Resolve optional bound entity (`bind != TPM_RH_NULL`).
        let (bound_entity_name, bind_auth) = if bind == TPM_RH_NULL {
            (None, Vec::new())
        } else if let Some(obj) = self.loaded_objects.get(&bind) {
            (Some(obj.name.clone()), obj.auth_value.clone())
        } else if (bind >> 24) == TPM_HT_TRANSIENT {
            return Err(TPM_RC_REFERENCE_H0 + 1);
        } else {
            (Some(bind.to_be_bytes().to_vec()), Vec::new())
        };

        let mut nonce_tpm = [0u8; 32];
        self.fill_random(&mut nonce_tpm)?;

        // Per TCG TPM 2.0 Part 1 §19.6.8:
        // `sessionKey = KDFa(SHA256, authValue || salt, "ATH\0", nonceTPM, nonceCaller, 256)`
        // (empty when both unsalted and unbound).
        let session_key = if tpm_key == TPM_RH_NULL && bind == TPM_RH_NULL {
            Vec::new()
        } else {
            let mut key_mat = Vec::with_capacity(bind_auth.len() + salt.len());
            key_mat.extend_from_slice(&bind_auth);
            key_mat.extend_from_slice(&salt);
            kdfa_sha256(&key_mat, b"ATH", &nonce_tpm, nonce_caller, 256)
        };

        let session_handle = self.allocate_session_handle(session_type)?;
        self.sessions.insert(
            session_handle,
            AuthSession {
                session_type,
                auth_hash,
                sym_alg,
                sym_key_bits,
                sym_mode,
                session_key,
                nonce_tpm,
                bound_entity_name,
            },
        );

        let mut out = Vec::with_capacity(2 + 32);
        push_tpm2b(&mut out, &nonce_tpm);
        Ok((Some(session_handle), out))
    }

    fn session_hmac_key(
        &self,
        session: &AuthSession,
        auth_idx: usize,
        auth_handles: usize,
        handles: &[u32],
    ) -> Vec<u8> {
        let mut key = session.session_key.clone();
        if auth_idx < auth_handles && auth_idx < handles.len() {
            let target_handle = handles[auth_idx];
            let target_name = self.entity_name(target_handle);
            if session.bound_entity_name.as_deref() != Some(target_name.as_slice()) {
                key.extend_from_slice(&self.entity_auth_value(target_handle));
            }
        }
        key
    }

    pub(super) fn execute_command(&mut self, tag: u16, cc: u32, payload: &[u8]) -> Vec<u8> {
        let Some(meta) = command_meta(cc) else {
            return tpm2_simple_response(TPM_RC_COMMAND_CODE);
        };

        let mut r = TpmReader::new(payload);
        let mut handles = Vec::with_capacity(meta.c_handles);
        for _ in 0..meta.c_handles {
            match r.read_u32() {
                Ok(h) => handles.push(h),
                Err(rc) => return tpm2_simple_response(rc),
            }
        }

        // Parse optional `TPM_ST_SESSIONS` authorization area.
        let mut auth_cmds: Vec<ParsedAuthCmd> = Vec::new();
        if tag == TPM_ST_SESSIONS {
            let auth_size = match r.read_u32() {
                Ok(sz) => sz as usize,
                Err(rc) => return tpm2_simple_response(rc),
            };
            if auth_size < 9 {
                return tpm2_simple_response(TPM_RC_SIZE);
            }
            let auth_slice = match r.read_bytes(auth_size) {
                Ok(s) => s,
                Err(_) => return tpm2_simple_response(TPM_RC_SIZE),
            };
            let mut ar = TpmReader::new(auth_slice);
            while ar.remaining() > 0 {
                if auth_cmds.len() >= 3 {
                    return tpm2_simple_response(TPM_RC_SIZE);
                }
                let session_handle = match ar.read_u32() {
                    Ok(h) => h,
                    Err(_) => return tpm2_simple_response(TPM_RC_SIZE),
                };
                let nonce_caller = match ar.read_tpm2b() {
                    Ok(b) => b.to_vec(),
                    Err(_) => return tpm2_simple_response(TPM_RC_SIZE),
                };
                let attrs = match ar.read_u8() {
                    Ok(a) => a,
                    Err(_) => return tpm2_simple_response(TPM_RC_SIZE),
                };
                let hmac = match ar.read_tpm2b() {
                    Ok(b) => b.to_vec(),
                    Err(_) => return tpm2_simple_response(TPM_RC_SIZE),
                };
                auth_cmds.push(ParsedAuthCmd { session_handle, nonce_caller, attrs, hmac });
            }
            if auth_cmds.is_empty() {
                return tpm2_simple_response(TPM_RC_SIZE);
            }
        }

        let wire_params = &payload[r.pos..];

        // Verify authorization sessions & compute `cpHash` over wire parameters BEFORE decryption
        // (TCG TPM 2.0 Part 1: encrypted parameters are hashed in ciphertext form; matches Linux
        // `tpm_buf_fill_hmac_session`).
        let mut decrypt_sess_idx: Option<usize> = None;
        let mut encrypt_sess_idx: Option<usize> = None;
        let mut session_keys_for_cmd: Vec<Vec<u8>> = Vec::with_capacity(auth_cmds.len());

        if tag == TPM_ST_SESSIONS {
            let mut cp_hasher = Sha256::new();
            cp_hasher.update(&cc.to_be_bytes());
            for &h in &handles {
                cp_hasher.update(&self.entity_name(h));
            }
            cp_hasher.update(wire_params);
            let cp_hash = cp_hasher.finalize();

            for (idx, auth_cmd) in auth_cmds.iter().enumerate() {
                if auth_cmd.session_handle == TPM_RS_PW {
                    if (auth_cmd.attrs & (TPMA_SESSION_DECRYPT | TPMA_SESSION_ENCRYPT | TPMA_SESSION_AUDIT))
                        != 0
                    {
                        return tpm2_simple_response(TPM_RC_ATTRIBUTES);
                    }
                    if idx < meta.auth_handles && idx < handles.len() {
                        let expected_pw = self.entity_auth_value(handles[idx]);
                        if !constant_time_eq(&auth_cmd.hmac, &expected_pw) {
                            return tpm2_simple_response(
                                TPM_RC_BAD_AUTH | TPM_RC_S | (((idx as u32) + 1) << 8),
                            );
                        }
                    }
                    session_keys_for_cmd.push(Vec::new());
                    continue;
                }

                let ht = auth_cmd.session_handle >> 24;
                if ht != TPM_HT_HMAC_SESSION && ht != TPM_HT_POLICY_SESSION {
                    return tpm2_simple_response(TPM_RC_HANDLE);
                }
                let Some(sess) = self.sessions.get(&auth_cmd.session_handle) else {
                    return tpm2_simple_response(TPM_RC_REFERENCE_S0 + idx as u32);
                };

                let hmac_key = self.session_hmac_key(sess, idx, meta.auth_handles, &handles);

                if ht == TPM_HT_HMAC_SESSION {
                    let expected_hmac = hmac_sha256_parts(
                        &hmac_key,
                        &[&cp_hash, &auth_cmd.nonce_caller, &sess.nonce_tpm, &[auth_cmd.attrs]],
                    );
                    if !constant_time_eq(&auth_cmd.hmac, &expected_hmac) {
                        return tpm2_simple_response(TPM_RC_BAD_AUTH | TPM_RC_S | (((idx as u32) + 1) << 8));
                    }
                }

                if (auth_cmd.attrs & TPMA_SESSION_DECRYPT) != 0 {
                    if decrypt_sess_idx.is_some()
                        || !meta.can_decrypt_first_param
                        || !sess.supports_aes128_cfb()
                    {
                        return tpm2_simple_response(TPM_RC_ATTRIBUTES);
                    }
                    decrypt_sess_idx = Some(idx);
                }
                if (auth_cmd.attrs & TPMA_SESSION_ENCRYPT) != 0 {
                    if encrypt_sess_idx.is_some()
                        || !meta.can_encrypt_first_rsp_param
                        || !sess.supports_aes128_cfb()
                    {
                        return tpm2_simple_response(TPM_RC_ATTRIBUTES);
                    }
                    encrypt_sess_idx = Some(idx);
                }
                session_keys_for_cmd.push(hmac_key);
            }
        }

        // Decrypt first command `TPM2B` parameter payload if `TPMA_SESSION_DECRYPT` is set.
        let mut decrypted_buf: Vec<u8>;
        let exec_params: &[u8] = if let Some(idx) = decrypt_sess_idx {
            if wire_params.len() < 2 {
                return tpm2_simple_response(TPM_RC_COMMAND_SIZE);
            }
            let first_len = usize::from(u16::from_be_bytes([wire_params[0], wire_params[1]]));
            if 2 + first_len > wire_params.len() {
                return tpm2_simple_response(TPM_RC_SIZE);
            }
            let auth_cmd = &auth_cmds[idx];
            let sess = &self.sessions[&auth_cmd.session_handle];
            let kdf =
                kdfa_sha256(&session_keys_for_cmd[idx], b"CFB", &auth_cmd.nonce_caller, &sess.nonce_tpm, 256);
            let aes_key: [u8; 16] = kdf[0..16].try_into().unwrap();
            let iv: [u8; 16] = kdf[16..32].try_into().unwrap();
            decrypted_buf = wire_params.to_vec();
            aes128_cfb_decrypt(&aes_key, iv, &mut decrypted_buf[2..2 + first_len]);
            &decrypted_buf
        } else {
            wire_params
        };

        // Execute core TPM 2.0 command handler.
        let (rsp_handle, mut rsp_params) = match self.dispatch_command(cc, &handles, exec_params) {
            Ok(res) => res,
            Err(rc) => return tpm2_simple_response(rc),
        };

        // Unwrapped `TPM_ST_NO_SESSIONS` response.
        if tag == TPM_ST_NO_SESSIONS {
            let handle_len = usize::from(meta.r_handle) * 4;
            let total_size = (TPM2_HEADER_SIZE + handle_len + rsp_params.len()) as u32;
            let mut rsp = Vec::with_capacity(total_size as usize);
            rsp.extend_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
            rsp.extend_from_slice(&total_size.to_be_bytes());
            rsp.extend_from_slice(&TPM_RC_SUCCESS.to_be_bytes());
            if let Some(h) = rsp_handle {
                rsp.extend_from_slice(&h.to_be_bytes());
            }
            rsp.extend_from_slice(&rsp_params);
            return rsp;
        }

        // Roll fresh `nonceTPM` for every active session used in this command (fail-closed on CSPRNG error).
        let mut new_nonces: Vec<[u8; 32]> = vec![[0u8; 32]; auth_cmds.len()];
        for (idx, auth_cmd) in auth_cmds.iter().enumerate() {
            if auth_cmd.session_handle != TPM_RS_PW {
                let mut fresh = [0u8; 32];
                if self.fill_random(&mut fresh).is_err() {
                    return tpm2_simple_response(TPM_RC_FAILURE);
                }
                new_nonces[idx] = fresh;
            }
        }
        for (idx, auth_cmd) in auth_cmds.iter().enumerate() {
            if auth_cmd.session_handle != TPM_RS_PW
                && let Some(sess) = self.sessions.get_mut(&auth_cmd.session_handle)
            {
                sess.nonce_tpm = new_nonces[idx];
            }
        }

        // Encrypt first response `TPM2B` parameter payload if `TPMA_SESSION_ENCRYPT` is set
        // BEFORE computing `rpHash` (TCG TPM 2.0 Part 1 & Linux `tpm_buf_check_hmac_response`).
        if let Some(idx) = encrypt_sess_idx
            && rsp_params.len() >= 2
        {
            let first_len = usize::from(u16::from_be_bytes([rsp_params[0], rsp_params[1]]));
            if 2 + first_len <= rsp_params.len() {
                let auth_cmd = &auth_cmds[idx];
                let kdf = kdfa_sha256(
                    &session_keys_for_cmd[idx],
                    b"CFB",
                    &new_nonces[idx],
                    &auth_cmd.nonce_caller,
                    256,
                );
                let aes_key: [u8; 16] = kdf[0..16].try_into().unwrap();
                let iv: [u8; 16] = kdf[16..32].try_into().unwrap();
                aes128_cfb_encrypt(&aes_key, iv, &mut rsp_params[2..2 + first_len]);
            }
        }

        // Compute `rpHash = SHA256(rc(0) || cc || rsp_params)` (handles excluded per TCG Part 1 §18.8).
        let mut rp_hasher = Sha256::new();
        rp_hasher.update(&TPM_RC_SUCCESS.to_be_bytes());
        rp_hasher.update(&cc.to_be_bytes());
        rp_hasher.update(&rsp_params);
        let rp_hash = rp_hasher.finalize();

        // Build response authorization area and auto-flush non-continuing sessions.
        let mut auth_rsp = Vec::new();
        for (idx, auth_cmd) in auth_cmds.iter().enumerate() {
            if auth_cmd.session_handle == TPM_RS_PW {
                // Standard empty PWAP `TPMS_AUTH_RESPONSE`: nonce(0), attrs=continueSession, hmac(0).
                auth_rsp.extend_from_slice(&[0x00, 0x00, TPMA_SESSION_CONTINUESESSION, 0x00, 0x00]);
            } else {
                let rsp_attrs = auth_cmd.attrs
                    & (TPMA_SESSION_CONTINUESESSION
                        | TPMA_SESSION_AUDITEXCLUSIVE
                        | TPMA_SESSION_DECRYPT
                        | TPMA_SESSION_ENCRYPT
                        | TPMA_SESSION_AUDIT);
                let rsp_hmac = hmac_sha256_parts(
                    &session_keys_for_cmd[idx],
                    &[&rp_hash, &new_nonces[idx], &auth_cmd.nonce_caller, &[rsp_attrs]],
                );
                push_tpm2b(&mut auth_rsp, &new_nonces[idx]);
                auth_rsp.push(rsp_attrs);
                push_tpm2b(&mut auth_rsp, &rsp_hmac);

                if (auth_cmd.attrs & TPMA_SESSION_CONTINUESESSION) == 0 {
                    self.sessions.remove(&auth_cmd.session_handle);
                }
            }
        }

        let handle_len = usize::from(meta.r_handle) * 4;
        let total_size = (TPM2_HEADER_SIZE + handle_len + 4 + rsp_params.len() + auth_rsp.len()) as u32;
        let mut rsp = Vec::with_capacity(total_size as usize);
        rsp.extend_from_slice(&TPM_ST_SESSIONS.to_be_bytes());
        rsp.extend_from_slice(&total_size.to_be_bytes());
        rsp.extend_from_slice(&TPM_RC_SUCCESS.to_be_bytes());
        if let Some(h) = rsp_handle {
            rsp.extend_from_slice(&h.to_be_bytes());
        }
        rsp.extend_from_slice(&(rsp_params.len() as u32).to_be_bytes());
        rsp.extend_from_slice(&rsp_params);
        rsp.extend_from_slice(&auth_rsp);
        rsp
    }
}
