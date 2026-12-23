// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Crypto primitive vectors (HMAC-SHA256, KDFa/KDFe, AES-128-CFB, NIST P-256) and
//! end-to-end Linux `tpm2-sessions` ECDH/HMAC/CFB/context tests for `BuiltinTpm2Backend`.

use std::collections::BTreeMap;

use super::crypto::{
    Aes128, Sha256, aes128_cfb_decrypt, aes128_cfb_encrypt, hmac_sha256, hmac_sha256_parts, kdfa_sha256,
    kdfe_sha256, sha256,
};
use super::p256::{P256_GX, P256Fp, P256Jacobian, p256_point_from_be_bytes, p256_scalar_mul};
use super::proto::*;
use super::storage::{TPMA_CC_CHANDLES_SHIFT, TPMA_CC_RHANDLE, TpmReader, parse_ecc_parms, push_tpm2b};
use super::tests::{build_tpm2_cmd, hex_to_bytes32, parse_rsp_header};
use super::{BuiltinTpm2Backend, TpmBackend};

fn hex_to_vec(hex: &str) -> Vec<u8> {
    let clean: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(clean.len().is_multiple_of(2));
    (0..clean.len()).step_by(2).map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap()).collect()
}

#[test]
fn hmac_sha256_matches_rfc_4231_and_kdfa_kdfe_specs() {
    // RFC 4231 Test Case 1.
    assert_eq!(
        hmac_sha256(&[0x0bu8; 20], b"Hi There"),
        hex_to_bytes32("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7")
    );
    // RFC 4231 Test Case 2.
    assert_eq!(
        hmac_sha256(b"Jefe", b"what do ya want for nothing?"),
        hex_to_bytes32("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
    );
    // RFC 4231 Test Case 6 (key length 131 > SHA-256 block size 64).
    assert_eq!(
        hmac_sha256(&[0xaau8; 131], b"Test Using Larger Than Block-Size Key - Hash Key First"),
        hex_to_bytes32("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54")
    );

    // Verify KDFa matches direct TCG Part 1 formula (counter=1 || "ATH\0" || u || v || bits_be)
    // and does not double-append NUL when label already ends in '\0'.
    let key = [0x11u8; 32];
    let u = [0x22u8; 32];
    let v = [0x33u8; 32];
    let kdfa_direct =
        hmac_sha256_parts(&key, &[&1u32.to_be_bytes(), b"ATH\0", &u, &v, &256u32.to_be_bytes()]);
    assert_eq!(kdfa_sha256(&key, b"ATH", &u, &v, 256), kdfa_direct);
    assert_eq!(kdfa_sha256(&key, b"ATH\0", &u, &v, 256), kdfa_direct);

    // Multi-block KDFa (512 bits = 2 counters).
    let kdfa_64 = kdfa_sha256(&key, b"CFB", &u, &v, 512);
    let blk1 = hmac_sha256_parts(&key, &[&1u32.to_be_bytes(), b"CFB\0", &u, &v, &512u32.to_be_bytes()]);
    let blk2 = hmac_sha256_parts(&key, &[&2u32.to_be_bytes(), b"CFB\0", &u, &v, &512u32.to_be_bytes()]);
    assert_eq!(&kdfa_64[..32], &blk1);
    assert_eq!(&kdfa_64[32..64], &blk2);

    // Verify KDFe matches Linux `tpm2_KDFe` (counter=1 || Z || "SECRET\0" || pt_u || pt_v, no trailing bits).
    let mut h = Sha256::new();
    h.update(&1u32.to_be_bytes());
    h.update(&key);
    h.update(b"SECRET\0");
    h.update(&u);
    h.update(&v);
    let kdfe_direct = h.finalize();
    assert_eq!(kdfe_sha256(&key, b"SECRET", &u, &v, 256), kdfe_direct);
    assert_eq!(kdfe_sha256(&key, b"SECRET\0", &u, &v, 256), kdfe_direct);
}

#[test]
fn aes128_and_cfb128_match_fips197_and_nist_sp800_38a_vectors() {
    // FIPS 197 Appendix B single-block vector.
    let key: [u8; 16] = hex_to_vec("2b7e151628aed2a6abf7158809cf4f3c").try_into().unwrap();
    let pt_blk: [u8; 16] = hex_to_vec("3243f6a8885a308d313198a2e0370734").try_into().unwrap();
    let ct_blk: [u8; 16] = hex_to_vec("3925841d02dc09fbdc118597196a0b32").try_into().unwrap();
    assert_eq!(Aes128::new(&key).encrypt_block(pt_blk), ct_blk);

    // NIST SP 800-38A Section F.3.13 (CFB128-AES128, 4 segments = 64 bytes).
    let iv: [u8; 16] = hex_to_vec("000102030405060708090a0b0c0d0e0f").try_into().unwrap();
    let plaintext = hex_to_vec(
        "6bc1bee22e409f96e93d7e117393172a \
         ae2d8a571e03ac9c9eb76fac45af8e51 \
         30c81c46a35ce411e5fbc1191a0a52ef \
         f69f2445df4f9b17ad2b417be66c3710",
    );
    let expected_ct = hex_to_vec(
        "3b3fd92eb72dad20333449f8e83cfb4a \
         c8a64537a0b3a93fcde3cdad9f1ce58b \
         26751f67a3cbb140b1808cf187a4f4df \
         c04b05357c5d1c0eeac4c66f9ff7f2e6",
    );
    let mut buf = plaintext.clone();
    aes128_cfb_encrypt(&key, iv, &mut buf);
    assert_eq!(buf, expected_ct);
    aes128_cfb_decrypt(&key, iv, &mut buf);
    assert_eq!(buf, plaintext);

    // Partial-block lengths (1, 15, 17, 32, 33, 48 bytes) roundtrip cleanly.
    for len in [0usize, 1, 7, 15, 16, 17, 31, 32, 33, 48] {
        let orig: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(37).wrapping_add(5)).collect();
        let mut work = orig.clone();
        aes128_cfb_encrypt(&key, iv, &mut work);
        if len > 0 {
            assert_ne!(work, orig);
        }
        aes128_cfb_decrypt(&key, iv, &mut work);
        assert_eq!(work, orig, "CFB128 roundtrip failed for len={len}");
    }
}

#[test]
fn p256_matches_nist_generator_2g_and_rfc5903_ecdh_vectors() {
    // Montgomery roundtrip & Fermat inversion check.
    let gx_m = P256Fp::from_canonical(P256_GX);
    assert_eq!(gx_m.to_canonical(), P256_GX);
    assert_eq!(gx_m.mul(gx_m.inv()), P256Fp::ONE);

    // 1 * G == G, and G is on-curve.
    let mut one = [0u8; 32];
    one[31] = 1;
    let (g1x, g1y) = p256_scalar_mul(&one, P256Jacobian::generator()).to_affine().unwrap();
    assert_eq!(g1x, hex_to_bytes32("6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296"));
    assert_eq!(g1y, hex_to_bytes32("4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5"));
    assert!(p256_point_from_be_bytes(&g1x, &g1y).is_some());

    // 2 * G matches NIST P-256 test vector.
    let mut two = [0u8; 32];
    two[31] = 2;
    let (g2x, g2y) = p256_scalar_mul(&two, P256Jacobian::generator()).to_affine().unwrap();
    assert_eq!(g2x, hex_to_bytes32("7cf27b188d034f7e8a52380304b51ac3c08969e277f21b35a60b48fc47669978"));
    assert_eq!(g2y, hex_to_bytes32("07775510db8ed040293d9ac69f7430dbba7dade63ce982299e04b79d227873d1"));

    // Group order check: n * G == INFINITY.
    let n_be = hex_to_bytes32("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
    assert!(p256_scalar_mul(&n_be, P256Jacobian::generator()).is_infinity());

    // RFC 5903 Section 8.1 (256-bit Random ECP Group / Group 19) full ECDH vector.
    let d_i = hex_to_bytes32("c88f01f510d9ac3f70a292daa2316de544e9aab8afe84049c62a9c57862d1433");
    let d_r = hex_to_bytes32("c6ef9c5d78ae012a011164acb397ce2088685d8f06bf9be0b283ab46476bee53");
    let exp_gix = hex_to_bytes32("dad0b65394221cf9b051e1feca5787d098dfe637fc90b9ef945d0c3772581180");
    let exp_giy = hex_to_bytes32("5271a0461cdb8252d61f1c456fa3e59ab1f45b33accf5f58389e0577b8990bb3");
    let exp_grx = hex_to_bytes32("d12dfb5289c8d4f81208b70270398c342296970a0bccb74c736fc7554494bf63");
    let exp_gry = hex_to_bytes32("56fbf3ca366cc23e8157854c13c58d6aac23f046ada30f8353e74f33039872ab");
    let exp_girx = hex_to_bytes32("d6840f6b42f6edafd13116e0e12565202fef8e9ece7dce03812464d04b9442de");
    let exp_giry = hex_to_bytes32("522bde0af0d8585b8def9c183b5ae38f50235206a8674ecb5d98edb20eb153a2");

    let qi = p256_scalar_mul(&d_i, P256Jacobian::generator());
    let qr = p256_scalar_mul(&d_r, P256Jacobian::generator());
    assert_eq!(qi.to_affine().unwrap(), (exp_gix, exp_giy));
    assert_eq!(qr.to_affine().unwrap(), (exp_grx, exp_gry));

    // ECDH commutativity: d_i * Q_r == d_r * Q_i == g^(i*r).
    let z_from_i = p256_scalar_mul(&d_i, qr).to_affine().unwrap();
    let z_from_r = p256_scalar_mul(&d_r, qi).to_affine().unwrap();
    assert_eq!(z_from_i, (exp_girx, exp_giry));
    assert_eq!(z_from_r, (exp_girx, exp_giry));

    // Reject off-curve point.
    let mut bad_y = exp_giy;
    bad_y[31] ^= 1;
    assert!(p256_point_from_be_bytes(&exp_gix, &bad_y).is_none());
}

fn build_linux_null_primary_public_template() -> Vec<u8> {
    // Exact Linux `drivers/char/tpm/tpm2-sessions.c` `tpm2_create_primary` ECC NIST P-256 template:
    // type=ECC, nameAlg=SHA256, attrs=FIXEDTPM|FIXEDPARENT|SENSITIVEDATAORIGIN|USERWITHAUTH|DECRYPT|RESTRICTED
    // (0x0003_0072), authPolicy=empty, sym=AES-128-CFB, scheme=NULL, curve=NIST_P256, kdf=NULL, unique=(0,0).
    let mut pub_area = Vec::new();
    pub_area.extend_from_slice(&TPM_ALG_ECC.to_be_bytes());
    pub_area.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    pub_area.extend_from_slice(&0x0003_0072u32.to_be_bytes());
    push_tpm2b(&mut pub_area, &[]); // authPolicy
    // TPMS_ECC_PARMS:
    pub_area.extend_from_slice(&TPM_ALG_AES.to_be_bytes());
    pub_area.extend_from_slice(&128u16.to_be_bytes());
    pub_area.extend_from_slice(&TPM_ALG_CFB.to_be_bytes());
    pub_area.extend_from_slice(&TPM_ALG_NULL.to_be_bytes()); // scheme
    pub_area.extend_from_slice(&TPM_ECC_NIST_P256.to_be_bytes());
    pub_area.extend_from_slice(&TPM_ALG_NULL.to_be_bytes()); // kdf
    // TPMS_ECC_POINT unique = empty x, empty y:
    push_tpm2b(&mut pub_area, &[]);
    push_tpm2b(&mut pub_area, &[]);
    pub_area
}

#[test]
fn linux_tpm2_sessions_end_to_end_ecdh_hmac_cfb_get_random_and_pcr_extend() {
    let tpm = BuiltinTpm2Backend::new();

    // 0. Startup(CLEAR) + verify CC attributes table advertises exact cHandles & rHandle bits.
    let startup = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes());
    assert_eq!(parse_rsp_header(&tpm.execute(&startup)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    let mut cc_req = Vec::new();
    cc_req.extend_from_slice(&TPM_CAP_COMMANDS.to_be_bytes());
    cc_req.extend_from_slice(&0u32.to_be_bytes());
    cc_req.extend_from_slice(&64u32.to_be_bytes());
    let cc_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &cc_req));
    assert_eq!(parse_rsp_header(&cc_rsp).2, TPM_RC_SUCCESS);
    let cc_cnt = u32::from_be_bytes(cc_rsp[15..19].try_into().unwrap()) as usize;
    let mut cc_map = BTreeMap::new();
    for i in 0..cc_cnt {
        let entry = u32::from_be_bytes(cc_rsp[19 + i * 4..23 + i * 4].try_into().unwrap());
        cc_map.insert(entry & 0xFFFF, entry);
    }
    let check_cc = |cc: u32, exp_chandles: u32, exp_rhandle: bool| {
        let attr = cc_map[&cc];
        assert_eq!((attr >> TPMA_CC_CHANDLES_SHIFT) & 7, exp_chandles, "cHandles mismatch for 0x{cc:x}");
        assert_eq!(((attr & TPMA_CC_RHANDLE) != 0), exp_rhandle, "rHandle mismatch for 0x{cc:x}");
    };
    check_cc(TPM2_CC_CREATE_PRIMARY, 1, true);
    check_cc(TPM2_CC_CONTEXT_LOAD, 0, true);
    check_cc(TPM2_CC_CONTEXT_SAVE, 1, false);
    check_cc(TPM2_CC_FLUSH_CONTEXT, 0, false);
    check_cc(TPM2_CC_READ_PUBLIC, 1, false);
    check_cc(TPM2_CC_START_AUTH_SESSION, 2, true);
    check_cc(TPM2_CC_GET_RANDOM, 0, false);
    check_cc(TPM2_CC_PCR_EXTEND, 1, false);

    // 1. `tpm2_create_null_primary`: TPM2_CC_CreatePrimary(TPM_RH_NULL) with TPM_ST_SESSIONS + PWAP.
    let mut in_sens = Vec::new();
    push_tpm2b(&mut in_sens, &[]); // userAuth
    push_tpm2b(&mut in_sens, &[]); // data
    let pub_template = build_linux_null_primary_public_template();

    let mut cp_body = Vec::new();
    cp_body.extend_from_slice(&TPM_RH_NULL.to_be_bytes()); // primaryHandle
    // Auth area: 9-byte empty PWAP (`TPM_RS_PW`).
    cp_body.extend_from_slice(&9u32.to_be_bytes());
    cp_body.extend_from_slice(&TPM_RS_PW.to_be_bytes());
    cp_body.extend_from_slice(&0u16.to_be_bytes());
    cp_body.push(TPMA_SESSION_CONTINUESESSION);
    cp_body.extend_from_slice(&0u16.to_be_bytes());
    // Parameters: inSensitive, inPublic, outsideInfo, creationPCR(count=0).
    push_tpm2b(&mut cp_body, &in_sens);
    push_tpm2b(&mut cp_body, &pub_template);
    push_tpm2b(&mut cp_body, &[]); // outsideInfo
    cp_body.extend_from_slice(&0u32.to_be_bytes()); // creationPCR.count = 0

    let cp_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_SESSIONS, TPM2_CC_CREATE_PRIMARY, &cp_body));
    let (tag, _, rc) = parse_rsp_header(&cp_rsp);
    assert_eq!((tag, rc), (TPM_ST_SESSIONS, TPM_RC_SUCCESS));

    let mut cr = TpmReader::new(&cp_rsp[TPM2_HEADER_SIZE..]);
    let null_handle = cr.read_u32().unwrap();
    assert_eq!(null_handle, 0x8000_0000);
    let param_size = cr.read_u32().unwrap() as usize;
    let param_bytes = cr.read_bytes(param_size).unwrap();
    // Trailing 5-byte PWAP response auth.
    assert_eq!(cr.read_bytes(5).unwrap(), &[0x00, 0x00, TPMA_SESSION_CONTINUESESSION, 0x00, 0x00]);
    assert_eq!(cr.remaining(), 0);

    let mut pr = TpmReader::new(param_bytes);
    let out_public = pr.read_tpm2b().unwrap();
    let creation_data = pr.read_tpm2b().unwrap();
    let creation_hash = pr.read_tpm2b().unwrap();
    assert_eq!(creation_hash, sha256(creation_data));
    let tk_tag = pr.read_u16().unwrap();
    let tk_hier = pr.read_u32().unwrap();
    let tk_digest = pr.read_tpm2b().unwrap();
    assert_eq!((tk_tag, tk_hier, tk_digest.len()), (TPM_ST_CREATION, TPM_RH_NULL, 0));
    let null_name = pr.read_tpm2b().unwrap().to_vec();
    assert_eq!(pr.remaining(), 0);

    // Linux `tpm2_parse_create_primary` verifies `name == [0x00, 0x0B] || SHA256(outPublic)`
    // and extracts `(null_ec_key_x, null_ec_key_y)` on NIST P-256.
    let mut expected_name = Vec::with_capacity(34);
    expected_name.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    expected_name.extend_from_slice(&sha256(out_public));
    assert_eq!(null_name, expected_name);

    let mut pub_r = TpmReader::new(out_public);
    assert_eq!(pub_r.read_u16().unwrap(), TPM_ALG_ECC);
    assert_eq!(pub_r.read_u16().unwrap(), TPM_ALG_SHA256);
    assert_eq!(pub_r.read_u32().unwrap(), 0x0003_0072);
    assert_eq!(pub_r.read_tpm2b().unwrap().len(), 0);
    parse_ecc_parms(&mut pub_r).unwrap();
    let qs_x: [u8; 32] = pub_r.read_tpm2b().unwrap().try_into().unwrap();
    let qs_y: [u8; 32] = pub_r.read_tpm2b().unwrap().try_into().unwrap();
    assert_eq!(pub_r.remaining(), 0);
    let qs_point = p256_point_from_be_bytes(&qs_x, &qs_y).expect("TPM null primary key must be on P-256");

    // 1b. Verify `TPM2_ReadPublic` returns identical `outPublic`, `name`, and valid `qualifiedName`.
    let rp_rsp =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_READ_PUBLIC, &null_handle.to_be_bytes()));
    assert_eq!(parse_rsp_header(&rp_rsp).2, TPM_RC_SUCCESS);
    let mut rpr = TpmReader::new(&rp_rsp[TPM2_HEADER_SIZE..]);
    assert_eq!(rpr.read_tpm2b().unwrap(), out_public);
    assert_eq!(rpr.read_tpm2b().unwrap(), null_name.as_slice());
    let qn = rpr.read_tpm2b().unwrap();
    assert_eq!(qn.len(), 34);
    assert_eq!(&qn[..2], &TPM_ALG_SHA256.to_be_bytes());
    assert_eq!(rpr.remaining(), 0);

    // 2. `tpm2_save_context` + `tpm2_flush_context` on null_handle.
    let cs_rsp =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_CONTEXT_SAVE, &null_handle.to_be_bytes()));
    assert_eq!(parse_rsp_header(&cs_rsp).2, TPM_RC_SUCCESS);
    let saved_null_context = cs_rsp[TPM2_HEADER_SIZE..].to_vec();
    assert!(saved_null_context.len() < 1024, "context must fit within TPM_PT_MAX_OBJECT_CONTEXT");

    let fc_rsp =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_FLUSH_CONTEXT, &null_handle.to_be_bytes()));
    assert_eq!(parse_rsp_header(&fc_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    // Flushing again or reading flushed object fails with handle error.
    let rp_after_flush =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_READ_PUBLIC, &null_handle.to_be_bytes()));
    assert_eq!(parse_rsp_header(&rp_after_flush).2, TPM_RC_REFERENCE_H0);

    // 3. `tpm2_start_auth_session`: ContextLoad -> StartAuthSession(ECDH salt) -> FlushContext(null).
    let cl_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_CONTEXT_LOAD, &saved_null_context));
    assert_eq!(parse_rsp_header(&cl_rsp), (TPM_ST_NO_SESSIONS, 14, TPM_RC_SUCCESS));
    let reloaded_handle = u32::from_be_bytes(cl_rsp[10..14].try_into().unwrap());
    assert_eq!(reloaded_handle, 0x8000_0000);

    // Client generates ephemeral NIST P-256 keypair `(d_e, Q_e)` and computes ECDH salt.
    let d_e = hex_to_bytes32("7a1b2c3d4e5f60718293a4b5c6d7e8f90112233445566778899aabbccddeeff1");
    let (qe_x, qe_y) = p256_scalar_mul(&d_e, P256Jacobian::generator()).to_affine().unwrap();
    let (client_z_x, _) = p256_scalar_mul(&d_e, qs_point).to_affine().unwrap();
    let client_salt = kdfe_sha256(&client_z_x, b"SECRET", &qe_x, &qs_x, 256);

    let mut enc_salt = Vec::with_capacity(68);
    push_tpm2b(&mut enc_salt, &qe_x);
    push_tpm2b(&mut enc_salt, &qe_y);
    assert_eq!(enc_salt.len(), 68);

    let nonce_caller_init =
        hex_to_bytes32("0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20");
    let mut sas_body = Vec::new();
    sas_body.extend_from_slice(&reloaded_handle.to_be_bytes()); // tpmKey
    sas_body.extend_from_slice(&TPM_RH_NULL.to_be_bytes()); // bind
    push_tpm2b(&mut sas_body, &nonce_caller_init);
    push_tpm2b(&mut sas_body, &enc_salt);
    sas_body.push(TPM_SE_HMAC);
    sas_body.extend_from_slice(&TPM_ALG_AES.to_be_bytes());
    sas_body.extend_from_slice(&128u16.to_be_bytes());
    sas_body.extend_from_slice(&TPM_ALG_CFB.to_be_bytes());
    sas_body.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());

    let sas_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_START_AUTH_SESSION, &sas_body));
    assert_eq!(parse_rsp_header(&sas_rsp), (TPM_ST_NO_SESSIONS, 10 + 4 + 2 + 32, TPM_RC_SUCCESS));
    let sess_handle = u32::from_be_bytes(sas_rsp[10..14].try_into().unwrap());
    assert_eq!(sess_handle, 0x0200_0000);
    assert_eq!(u16::from_be_bytes([sas_rsp[14], sas_rsp[15]]), 32);
    let mut tpm_nonce: [u8; 32] = sas_rsp[16..48].try_into().unwrap();

    // Client derives `sessionKey = KDFa(SHA256, salt, "ATH", nonceTPM, nonceCaller, 256)`.
    let session_key = kdfa_sha256(&client_salt, b"ATH", &tpm_nonce, &nonce_caller_init, 256);

    // Flush reloaded null key immediately (exactly as Linux `tpm2_start_auth_session` does).
    let fc2 = tpm.execute(&build_tpm2_cmd(
        TPM_ST_NO_SESSIONS,
        TPM2_CC_FLUSH_CONTEXT,
        &reloaded_handle.to_be_bytes(),
    ));
    assert_eq!(parse_rsp_header(&fc2), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    // 4. `TPM2_GetRandom(32)` with HMAC session + `TPM2_SA_ENCRYPT | TPM2_SA_CONTINUE_SESSION`!
    let our_nonce_1 = hex_to_bytes32("a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0");
    let attrs_1 = TPMA_SESSION_ENCRYPT | TPMA_SESSION_CONTINUESESSION;
    let gr_params = 32u16.to_be_bytes();
    let mut cp_h1 = Sha256::new();
    cp_h1.update(&TPM2_CC_GET_RANDOM.to_be_bytes());
    cp_h1.update(&gr_params);
    let cp_hash_1 = cp_h1.finalize();
    let req_hmac_1 = hmac_sha256_parts(&session_key, &[&cp_hash_1, &our_nonce_1, &tpm_nonce, &[attrs_1]]);

    let mut gr_body = Vec::new();
    let mut gr_auth = Vec::new();
    gr_auth.extend_from_slice(&sess_handle.to_be_bytes());
    push_tpm2b(&mut gr_auth, &our_nonce_1);
    gr_auth.push(attrs_1);
    push_tpm2b(&mut gr_auth, &req_hmac_1);
    gr_body.extend_from_slice(&(gr_auth.len() as u32).to_be_bytes());
    gr_body.extend_from_slice(&gr_auth);
    gr_body.extend_from_slice(&gr_params);

    let gr_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_SESSIONS, TPM2_CC_GET_RANDOM, &gr_body));
    assert_eq!(parse_rsp_header(&gr_rsp), (TPM_ST_SESSIONS, 10 + 4 + 34 + 69, TPM_RC_SUCCESS));

    // Simulate Linux `tpm_buf_check_hmac_response` step-for-step!
    let mut grr = TpmReader::new(&gr_rsp[TPM2_HEADER_SIZE..]);
    let gr_parm_len = grr.read_u32().unwrap() as usize;
    assert_eq!(gr_parm_len, 34);
    let mut gr_wire_parms = grr.read_bytes(gr_parm_len).unwrap().to_vec();
    let rsp_nonce_1: [u8; 32] = grr.read_tpm2b().unwrap().try_into().unwrap();
    let rsp_attrs_1 = grr.read_u8().unwrap();
    let rsp_hmac_1 = grr.read_tpm2b().unwrap();
    assert_eq!(grr.remaining(), 0);
    assert_eq!(rsp_attrs_1, attrs_1);
    assert_ne!(rsp_nonce_1, tpm_nonce);

    // Step A (Linux): verify HMAC over encrypted wire response parameters BEFORE decrypting!
    let mut rp_h1 = Sha256::new();
    rp_h1.update(&TPM_RC_SUCCESS.to_be_bytes());
    rp_h1.update(&TPM2_CC_GET_RANDOM.to_be_bytes());
    rp_h1.update(&gr_wire_parms);
    let rp_hash_1 = rp_h1.finalize();
    let exp_rsp_hmac_1 =
        hmac_sha256_parts(&session_key, &[&rp_hash_1, &rsp_nonce_1, &our_nonce_1, &[rsp_attrs_1]]);
    assert_eq!(rsp_hmac_1, exp_rsp_hmac_1, "Linux tpm_buf_check_hmac_response HMAC verification failed");

    // Step B (Linux): AES-128-CFB decrypt response `randomBytes` payload using `KDFa("CFB", nonceTPM_new, our_nonce)`.
    let cfb_mat = kdfa_sha256(&session_key, b"CFB", &rsp_nonce_1, &our_nonce_1, 256);
    let cfb_key: [u8; 16] = cfb_mat[0..16].try_into().unwrap();
    let cfb_iv: [u8; 16] = cfb_mat[16..32].try_into().unwrap();
    assert_eq!(u16::from_be_bytes([gr_wire_parms[0], gr_wire_parms[1]]), 32);
    let ciphertext_copy = gr_wire_parms[2..34].to_vec();
    aes128_cfb_decrypt(&cfb_key, cfb_iv, &mut gr_wire_parms[2..34]);
    assert_ne!(&gr_wire_parms[2..34], ciphertext_copy.as_slice());
    assert!(gr_wire_parms[2..34].iter().any(|&b| b != 0));
    tpm_nonce = rsp_nonce_1;

    // 5. `TPM2_PCR_Extend(PCR 7)` using the SAME continued HMAC session (and terminating it with continue=0)!
    let our_nonce_2 = hex_to_bytes32("c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedfe0");
    let attrs_2 = 0u8; // continueSession = 0 -> auto-flush after command!
    let pcr7: u32 = 7;
    let digest_to_extend = sha256(b"fedora-45-ima-measurement");
    let mut ext_params = Vec::new();
    ext_params.extend_from_slice(&1u32.to_be_bytes());
    ext_params.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    ext_params.extend_from_slice(&digest_to_extend);

    let mut cp_h2 = Sha256::new();
    cp_h2.update(&TPM2_CC_PCR_EXTEND.to_be_bytes());
    cp_h2.update(&pcr7.to_be_bytes()); // Name of PCR handle is handle itself (4B)
    cp_h2.update(&ext_params);
    let cp_hash_2 = cp_h2.finalize();
    let req_hmac_2 = hmac_sha256_parts(&session_key, &[&cp_hash_2, &our_nonce_2, &tpm_nonce, &[attrs_2]]);

    let mut ext_body = Vec::new();
    ext_body.extend_from_slice(&pcr7.to_be_bytes());
    let mut ext_auth = Vec::new();
    ext_auth.extend_from_slice(&sess_handle.to_be_bytes());
    push_tpm2b(&mut ext_auth, &our_nonce_2);
    ext_auth.push(attrs_2);
    push_tpm2b(&mut ext_auth, &req_hmac_2);
    ext_body.extend_from_slice(&(ext_auth.len() as u32).to_be_bytes());
    ext_body.extend_from_slice(&ext_auth);
    ext_body.extend_from_slice(&ext_params);

    let ext_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_SESSIONS, TPM2_CC_PCR_EXTEND, &ext_body));
    assert_eq!(parse_rsp_header(&ext_rsp), (TPM_ST_SESSIONS, 10 + 4 + 69, TPM_RC_SUCCESS));

    let mut er = TpmReader::new(&ext_rsp[TPM2_HEADER_SIZE..]);
    assert_eq!(er.read_u32().unwrap(), 0); // parameterSize = 0
    let rsp_nonce_2: [u8; 32] = er.read_tpm2b().unwrap().try_into().unwrap();
    let rsp_attrs_2 = er.read_u8().unwrap();
    let rsp_hmac_2 = er.read_tpm2b().unwrap();
    assert_eq!(rsp_attrs_2, attrs_2);
    let mut rp_h2 = Sha256::new();
    rp_h2.update(&TPM_RC_SUCCESS.to_be_bytes());
    rp_h2.update(&TPM2_CC_PCR_EXTEND.to_be_bytes());
    let exp_rsp_hmac_2 =
        hmac_sha256_parts(&session_key, &[&rp_h2.finalize(), &rsp_nonce_2, &our_nonce_2, &[rsp_attrs_2]]);
    assert_eq!(rsp_hmac_2, exp_rsp_hmac_2);

    // Verify PCR 7 was actually extended.
    let mut pcr7_read = Vec::new();
    pcr7_read.extend_from_slice(&1u32.to_be_bytes());
    pcr7_read.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    pcr7_read.push(3);
    pcr7_read.extend_from_slice(&[0x80, 0x00, 0x00]); // PCR 7
    let pcr7_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_PCR_READ, &pcr7_read));
    assert_eq!(parse_rsp_header(&pcr7_rsp).2, TPM_RC_SUCCESS);
    let mut exp_pcr7_in = [0u8; 64];
    exp_pcr7_in[32..64].copy_from_slice(&digest_to_extend);
    assert_eq!(&pcr7_rsp[30..62], &sha256(&exp_pcr7_in));

    // Session was auto-flushed because `continueSession == 0`: reusing it fails with `TPM_RC_REFERENCE_S0`.
    let reuse_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_SESSIONS, TPM2_CC_PCR_EXTEND, &ext_body));
    assert_eq!(parse_rsp_header(&reuse_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_REFERENCE_S0));

    // 6. Verify null_key_context is reloadable multiple times, rejects tampering, and invalidates on Startup(CLEAR).
    let cl_again =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_CONTEXT_LOAD, &saved_null_context));
    assert_eq!(parse_rsp_header(&cl_again), (TPM_ST_NO_SESSIONS, 14, TPM_RC_SUCCESS));

    let mut tampered_ctx = saved_null_context.clone();
    *tampered_ctx.last_mut().unwrap() ^= 0xFF;
    let bad_ctx_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_CONTEXT_LOAD, &tampered_ctx));
    assert_eq!(parse_rsp_header(&bad_ctx_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_INTEGRITY));

    // 7. Verify command parameter decryption (`TPMA_SESSION_DECRYPT`) on `TPM2_CreatePrimary(inSensitive)`
    // AND rejection of bad request HMAC.
    let reloaded_h2 = u32::from_be_bytes(cl_again[10..14].try_into().unwrap());
    let sas2 = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_START_AUTH_SESSION, &sas_body));
    assert_eq!(parse_rsp_header(&sas2).2, TPM_RC_SUCCESS);
    let sess2 = u32::from_be_bytes(sas2[10..14].try_into().unwrap());
    let tpm_nonce_s2: [u8; 32] = sas2[16..48].try_into().unwrap();
    let sess2_key = kdfa_sha256(&client_salt, b"ATH", &tpm_nonce_s2, &nonce_caller_init, 256);
    let _ =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_FLUSH_CONTEXT, &reloaded_h2.to_be_bytes()));

    // Encrypt `inSensitive` containing non-empty `userAuth = b"s3cr3t"` via `TPMA_SESSION_DECRYPT`.
    let nonce_dec = hex_to_bytes32("102030405060708090a0b0c0d0e0f001112131415161718191a1b1c1d1e1f102");
    let attrs_dec = TPMA_SESSION_DECRYPT | TPMA_SESSION_CONTINUESESSION;
    let mut sens_plain = Vec::new();
    push_tpm2b(&mut sens_plain, b"s3cr3t");
    push_tpm2b(&mut sens_plain, &[]);
    let mut sens_enc = sens_plain.clone();
    let dec_kdf = kdfa_sha256(&sess2_key, b"CFB", &nonce_dec, &tpm_nonce_s2, 256);
    aes128_cfb_encrypt(
        &dec_kdf[0..16].try_into().unwrap(),
        dec_kdf[16..32].try_into().unwrap(),
        &mut sens_enc,
    );
    let mut cp2_params = Vec::new();
    push_tpm2b(&mut cp2_params, &sens_enc);
    push_tpm2b(&mut cp2_params, &pub_template);
    push_tpm2b(&mut cp2_params, &[]);
    cp2_params.extend_from_slice(&0u32.to_be_bytes());

    // Compute `cpHash` over wire params (encrypted `inSensitive`, matching Linux `tpm_buf_fill_hmac_session`).
    let mut cp_h_dec = Sha256::new();
    cp_h_dec.update(&TPM2_CC_CREATE_PRIMARY.to_be_bytes());
    cp_h_dec.update(&TPM_RH_OWNER.to_be_bytes());
    cp_h_dec.update(&cp2_params);
    let hmac_dec =
        hmac_sha256_parts(&sess2_key, &[&cp_h_dec.finalize(), &nonce_dec, &tpm_nonce_s2, &[attrs_dec]]);

    // First test corrupted HMAC is rejected without advancing session state.
    let mut bad_hmac = hmac_dec;
    bad_hmac[0] ^= 1;
    let build_cp_dec = |hmac_val: &[u8]| {
        let mut b = Vec::new();
        b.extend_from_slice(&TPM_RH_OWNER.to_be_bytes());
        let mut a = Vec::new();
        a.extend_from_slice(&sess2.to_be_bytes());
        push_tpm2b(&mut a, &nonce_dec);
        a.push(attrs_dec);
        push_tpm2b(&mut a, hmac_val);
        b.extend_from_slice(&(a.len() as u32).to_be_bytes());
        b.extend_from_slice(&a);
        b.extend_from_slice(&cp2_params);
        build_tpm2_cmd(TPM_ST_SESSIONS, TPM2_CC_CREATE_PRIMARY, &b)
    };
    let bad_auth_rsp = tpm.execute(&build_cp_dec(&bad_hmac));
    assert_eq!(parse_rsp_header(&bad_auth_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_BAD_AUTH | TPM_RC_S | 0x100));

    // Now send with valid HMAC -> succeeds and returns owner primary key with valid response HMAC.
    let ok_dec_rsp = tpm.execute(&build_cp_dec(&hmac_dec));
    assert_eq!(parse_rsp_header(&ok_dec_rsp).2, TPM_RC_SUCCESS);

    // 8. `TestParms` accepts ECC NIST P-256 and AES-128-CFB, and `Startup(CLEAR)` invalidates old null context.
    let mut ecc_tp = Vec::new();
    ecc_tp.extend_from_slice(&TPM_ALG_ECC.to_be_bytes());
    ecc_tp.extend_from_slice(&TPM_ALG_AES.to_be_bytes());
    ecc_tp.extend_from_slice(&128u16.to_be_bytes());
    ecc_tp.extend_from_slice(&TPM_ALG_CFB.to_be_bytes());
    ecc_tp.extend_from_slice(&TPM_ALG_NULL.to_be_bytes());
    ecc_tp.extend_from_slice(&TPM_ECC_NIST_P256.to_be_bytes());
    ecc_tp.extend_from_slice(&TPM_ALG_NULL.to_be_bytes());
    assert_eq!(
        parse_rsp_header(&tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_TEST_PARMS, &ecc_tp))),
        (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS)
    );

    let shut = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_SHUTDOWN, &TPM_SU_CLEAR.to_be_bytes());
    assert_eq!(parse_rsp_header(&tpm.execute(&shut)).2, TPM_RC_SUCCESS);
    assert_eq!(parse_rsp_header(&tpm.execute(&startup)).2, TPM_RC_SUCCESS);
    // Old null context must fail after Startup(CLEAR) because null_seed rotated.
    let old_ctx_rsp =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_CONTEXT_LOAD, &saved_null_context));
    assert_eq!(parse_rsp_header(&old_ctx_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_INTEGRITY));
}

#[test]
fn tpm2_session_context_save_load_cap_handles_and_deterministic_primary() {
    let tpm = BuiltinTpm2Backend::new();
    let startup = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes());
    assert_eq!(parse_rsp_header(&tpm.execute(&startup)).2, TPM_RC_SUCCESS);

    // Create two primary objects from the exact same template -> must yield identical public key & Name.
    let mut in_sens = Vec::new();
    push_tpm2b(&mut in_sens, &[]);
    push_tpm2b(&mut in_sens, &[]);
    let pub_template = build_linux_null_primary_public_template();
    let mut cp_body = Vec::new();
    cp_body.extend_from_slice(&TPM_RH_NULL.to_be_bytes());
    push_tpm2b(&mut cp_body, &in_sens);
    push_tpm2b(&mut cp_body, &pub_template);
    push_tpm2b(&mut cp_body, &[]);
    cp_body.extend_from_slice(&0u32.to_be_bytes());

    let cp1 = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_CREATE_PRIMARY, &cp_body));
    let cp2 = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_CREATE_PRIMARY, &cp_body));
    assert_eq!(parse_rsp_header(&cp1).2, TPM_RC_SUCCESS);
    assert_eq!(parse_rsp_header(&cp2).2, TPM_RC_SUCCESS);
    let h1 = u32::from_be_bytes(cp1[10..14].try_into().unwrap());
    let h2 = u32::from_be_bytes(cp2[10..14].try_into().unwrap());
    assert_eq!((h1, h2), (0x8000_0000, 0x8000_0001));
    assert_eq!(&cp1[14..], &cp2[14..], "primary key derivation must be deterministic within a boot");

    // Verify TPM_CAP_HANDLES lists both loaded transient handles.
    let mut cap_h = Vec::new();
    cap_h.extend_from_slice(&TPM_CAP_HANDLES.to_be_bytes());
    cap_h.extend_from_slice(&0x8000_0000u32.to_be_bytes());
    cap_h.extend_from_slice(&8u32.to_be_bytes());
    let ch_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &cap_h));
    assert_eq!(parse_rsp_header(&ch_rsp).2, TPM_RC_SUCCESS);
    assert_eq!(u32::from_be_bytes(ch_rsp[15..19].try_into().unwrap()), 2);
    assert_eq!(u32::from_be_bytes(ch_rsp[19..23].try_into().unwrap()), 0x8000_0000);
    assert_eq!(u32::from_be_bytes(ch_rsp[23..27].try_into().unwrap()), 0x8000_0001);

    // Off-curve point in StartAuthSession encryptedSalt is rejected with TPM_RC_ECC_POINT.
    let mut bad_salt = Vec::with_capacity(68);
    push_tpm2b(&mut bad_salt, &[0x11u8; 32]);
    push_tpm2b(&mut bad_salt, &[0x22u8; 32]);
    let nonce_c = [0x42u8; 32];
    let mut bad_sas = Vec::new();
    bad_sas.extend_from_slice(&h1.to_be_bytes());
    bad_sas.extend_from_slice(&TPM_RH_NULL.to_be_bytes());
    push_tpm2b(&mut bad_sas, &nonce_c);
    push_tpm2b(&mut bad_sas, &bad_salt);
    bad_sas.push(TPM_SE_HMAC);
    bad_sas.extend_from_slice(&TPM_ALG_NULL.to_be_bytes());
    bad_sas.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    let bad_sas_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_START_AUTH_SESSION, &bad_sas));
    assert_eq!(parse_rsp_header(&bad_sas_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_ECC_POINT));

    // Start unsalted unbound HMAC session, save its context (unloads it), reload it, and use it
    // alongside `TPM_RS_PW` in a 2-session `TPM2_PCR_Extend` command.
    let mut unsalted_sas = Vec::new();
    unsalted_sas.extend_from_slice(&TPM_RH_NULL.to_be_bytes());
    unsalted_sas.extend_from_slice(&TPM_RH_NULL.to_be_bytes());
    push_tpm2b(&mut unsalted_sas, &nonce_c);
    push_tpm2b(&mut unsalted_sas, &[]); // empty salt
    unsalted_sas.push(TPM_SE_HMAC);
    unsalted_sas.extend_from_slice(&TPM_ALG_NULL.to_be_bytes());
    unsalted_sas.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    let sas_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_START_AUTH_SESSION, &unsalted_sas));
    assert_eq!(parse_rsp_header(&sas_rsp).2, TPM_RC_SUCCESS);
    let sh = u32::from_be_bytes(sas_rsp[10..14].try_into().unwrap());
    let tpm_nonce: [u8; 32] = sas_rsp[16..48].try_into().unwrap();

    let saved_sess =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_CONTEXT_SAVE, &sh.to_be_bytes()));
    assert_eq!(parse_rsp_header(&saved_sess).2, TPM_RC_SUCCESS);
    let sess_ctx = &saved_sess[TPM2_HEADER_SIZE..];

    let loaded_sess = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_CONTEXT_LOAD, sess_ctx));
    assert_eq!(parse_rsp_header(&loaded_sess), (TPM_ST_NO_SESSIONS, 14, TPM_RC_SUCCESS));
    assert_eq!(u32::from_be_bytes(loaded_sess[10..14].try_into().unwrap()), sh);

    // 2-session PCR_Extend (PWAP + audit HMAC session) with unsalted session (key = empty).
    let pcr3: u32 = 3;
    let dig = sha256(b"dual-session");
    let mut ext_params = Vec::new();
    ext_params.extend_from_slice(&1u32.to_be_bytes());
    ext_params.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    ext_params.extend_from_slice(&dig);
    let mut cph = Sha256::new();
    cph.update(&TPM2_CC_PCR_EXTEND.to_be_bytes());
    cph.update(&pcr3.to_be_bytes());
    cph.update(&ext_params);
    let attrs = TPMA_SESSION_AUDIT | TPMA_SESSION_CONTINUESESSION;
    let hmac = hmac_sha256_parts(&[], &[&cph.finalize(), &nonce_c, &tpm_nonce, &[attrs]]);

    let mut auths = Vec::new();
    // Session 0: PWAP
    auths.extend_from_slice(&TPM_RS_PW.to_be_bytes());
    push_tpm2b(&mut auths, &[]);
    auths.push(TPMA_SESSION_CONTINUESESSION);
    push_tpm2b(&mut auths, &[]);
    // Session 1: reloaded HMAC session
    auths.extend_from_slice(&sh.to_be_bytes());
    push_tpm2b(&mut auths, &nonce_c);
    auths.push(attrs);
    push_tpm2b(&mut auths, &hmac);

    let mut body = Vec::new();
    body.extend_from_slice(&pcr3.to_be_bytes());
    body.extend_from_slice(&(auths.len() as u32).to_be_bytes());
    body.extend_from_slice(&auths);
    body.extend_from_slice(&ext_params);

    let rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_SESSIONS, TPM2_CC_PCR_EXTEND, &body));
    assert_eq!(parse_rsp_header(&rsp), (TPM_ST_SESSIONS, 10 + 4 + 5 + 69, TPM_RC_SUCCESS));
}
