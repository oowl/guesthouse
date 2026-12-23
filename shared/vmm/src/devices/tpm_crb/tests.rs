// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared test helpers and unit tests for CRB MMIO registers, basic TPM 2.0 commands, and `SwtpmBackend`.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::thread;

use super::crypto::sha256;
use super::proto::*;
use super::storage::{
    FIXED_TPM_PROPERTIES, SUPPORTED_ALGS, SUPPORTED_COMMANDS, SUPPORTED_ECC_CURVES, VAR_TPM_PROPERTIES,
};
use super::swtpm::{
    AlignedCmsgBuf, CMD_GET_CAPABILITY, CMD_INIT, CMD_SET_BUFFERSIZE, CMD_SET_DATAFD, CMD_SET_LOCALITY,
    CMD_SHUTDOWN, SWTPM_REQUESTED_BUFFER_SIZE, SWTPM_REQUIRED_CAPS, swtpm_read_u32_be,
};
use super::*;
use crate::layout::TPM_CRB_DATA_BUFFER_IPA;
use crate::traits::MmioDevice;

pub(super) fn build_tpm2_cmd(tag: u16, cc: u32, body: &[u8]) -> Vec<u8> {
    let size = (TPM2_HEADER_SIZE + body.len()) as u32;
    let mut cmd = Vec::with_capacity(size as usize);
    cmd.extend_from_slice(&tag.to_be_bytes());
    cmd.extend_from_slice(&size.to_be_bytes());
    cmd.extend_from_slice(&cc.to_be_bytes());
    cmd.extend_from_slice(body);
    cmd
}

pub(super) fn parse_rsp_header(rsp: &[u8]) -> (u16, u32, u32) {
    assert!(rsp.len() >= TPM2_HEADER_SIZE, "response shorter than TPM2 header");
    let tag = u16::from_be_bytes([rsp[0], rsp[1]]);
    let size = u32::from_be_bytes([rsp[2], rsp[3], rsp[4], rsp[5]]);
    let rc = u32::from_be_bytes([rsp[6], rsp[7], rsp[8], rsp[9]]);
    assert_eq!(size as usize, rsp.len(), "header size mismatch");
    (tag, size, rc)
}

fn crb_write_buffer(crb: &TpmCrb, data: &[u8]) {
    let mut off = 0usize;
    while off + 8 <= data.len() {
        let v = u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        crb.write(REG_DATA_BUFFER + off as u64, 8, v);
        off += 8;
    }
    while off < data.len() {
        crb.write(REG_DATA_BUFFER + off as u64, 1, u64::from(data[off]));
        off += 1;
    }
}

fn crb_read_response(crb: &TpmCrb) -> Vec<u8> {
    let hdr_lo = crb.read(REG_DATA_BUFFER, 8).to_le_bytes();
    let size = u32::from_be_bytes([hdr_lo[2], hdr_lo[3], hdr_lo[4], hdr_lo[5]]) as usize;
    assert!((TPM2_HEADER_SIZE..=TPM_CRB_DATA_BUFFER_SIZE).contains(&size));
    let mut out = vec![0u8; size];
    let mut off = 0usize;
    while off + 4 <= size {
        let v = (crb.read(REG_DATA_BUFFER + off as u64, 4) as u32).to_le_bytes();
        out[off..off + 4].copy_from_slice(&v);
        off += 4;
    }
    while off < size {
        out[off] = crb.read(REG_DATA_BUFFER + off as u64, 1) as u8;
        off += 1;
    }
    out
}

fn crb_transact(crb: &TpmCrb, cmd: &[u8]) -> Vec<u8> {
    crb_write_buffer(crb, cmd);
    crb.write(REG_CTRL_START, 4, u64::from(CRB_CTRL_START_INVOKE));
    assert_eq!(crb.read(REG_CTRL_START, 4), 0, "CRB_CTRL_START must clear synchronously");
    assert_eq!(crb.read(REG_CTRL_STS, 4) & u64::from(CRB_CTRL_STS_TPM_STS), 0);
    crb_read_response(crb)
}

pub(super) fn hex_to_bytes32(hex: &str) -> [u8; 32] {
    assert_eq!(hex.len(), 64);
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

#[test]
fn sha256_matches_fips_180_4_vectors() {
    assert_eq!(
        sha256(b""),
        hex_to_bytes32("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    );
    assert_eq!(
        sha256(b"abc"),
        hex_to_bytes32("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
}

#[test]
fn capability_tables_are_strictly_sorted() {
    for pair in FIXED_TPM_PROPERTIES.windows(2) {
        assert!(pair[0].0 < pair[1].0, "FIXED_TPM_PROPERTIES not sorted at 0x{:x}", pair[0].0);
    }
    for pair in VAR_TPM_PROPERTIES.windows(2) {
        assert!(pair[0].0 < pair[1].0, "VAR_TPM_PROPERTIES not sorted at 0x{:x}", pair[0].0);
    }
    for pair in SUPPORTED_COMMANDS.windows(2) {
        assert!((pair[0] & 0xFFFF) < (pair[1] & 0xFFFF), "SUPPORTED_COMMANDS not sorted at 0x{:x}", pair[0]);
    }
    for pair in SUPPORTED_ALGS.windows(2) {
        assert!(pair[0].0 < pair[1].0, "SUPPORTED_ALGS not sorted at 0x{:x}", pair[0].0);
    }
    for pair in SUPPORTED_ECC_CURVES.windows(2) {
        assert!(pair[0] < pair[1], "SUPPORTED_ECC_CURVES not sorted at 0x{:x}", pair[0]);
    }
}

#[test]
fn crb_registers_handshake_widths_and_command_execution() {
    let backend = Arc::new(BuiltinTpm2Backend::new());
    let crb = TpmCrb::new(backend);
    assert_eq!(crb.name(), "tpm-crb");
    assert_eq!(crb.backend_name(), "builtin-tpm2");

    // Verify CRB_INTF_ID via 4-byte, 8-byte, and 2-byte reads.
    assert_eq!(crb.read(REG_INTF_ID, 4), u64::from(CRB_INTF_ID_LOW));
    assert_eq!(crb.read(REG_INTF_ID2, 4), u64::from(CRB_INTF_ID_HIGH));
    let expected_intf64 = (u64::from(CRB_INTF_ID_HIGH) << 32) | u64::from(CRB_INTF_ID_LOW);
    assert_eq!(crb.read(REG_INTF_ID, 8), expected_intf64);
    assert_eq!(crb.read(REG_INTF_ID2, 2), 0x1014);

    // Verify command/response buffer size and physical addresses (4-byte and 8-byte reads).
    assert_eq!(crb.read(REG_CTRL_CMD_SIZE, 4), TPM_CRB_DATA_BUFFER_SIZE as u64);
    assert_eq!(crb.read(REG_CTRL_CMD_PA_LOW, 4), TPM_CRB_DATA_BUFFER_IPA);
    assert_eq!(crb.read(REG_CTRL_CMD_PA_HIGH, 4), 0);
    assert_eq!(crb.read(REG_CTRL_RSP_SIZE, 4), TPM_CRB_DATA_BUFFER_SIZE as u64);
    assert_eq!(crb.read(REG_CTRL_RSP_PA_LOW, 4), TPM_CRB_DATA_BUFFER_IPA);
    assert_eq!(crb.read(REG_CTRL_RSP_PA_HIGH, 4), 0);
    assert_eq!(crb.read(REG_CTRL_RSP_PA_LOW, 8), TPM_CRB_DATA_BUFFER_IPA);

    // Initial locality state: tpmEstablished=1, tpmRegValidSts=1, locAssigned=0.
    assert_eq!(
        crb.read(REG_LOC_STATE, 4),
        u64::from(CRB_LOC_STATE_TPM_ESTABLISHED | CRB_LOC_STATE_TPM_REG_VALID_STS)
    );
    assert_eq!(crb.read(REG_LOC_STS, 4), 0);

    // Request locality 0 access.
    crb.write(REG_LOC_CTRL, 4, u64::from(CRB_LOC_CTRL_REQUEST_ACCESS));
    assert_eq!(
        crb.read(REG_LOC_STATE, 4),
        u64::from(
            CRB_LOC_STATE_TPM_ESTABLISHED | CRB_LOC_STATE_LOC_ASSIGNED | CRB_LOC_STATE_TPM_REG_VALID_STS
        )
    );
    assert_eq!(crb.read(REG_LOC_STS, 4), u64::from(CRB_LOC_STS_GRANTED));

    // Initial power state is idle (`tpmIdle = 1`), cmdReady clears it, goIdle sets it.
    assert_eq!(crb.read(REG_CTRL_STS, 4), u64::from(CRB_CTRL_STS_TPM_IDLE));
    crb.write(REG_CTRL_REQ, 4, u64::from(CRB_CTRL_REQ_CMD_READY));
    assert_eq!(crb.read(REG_CTRL_REQ, 4), 0);
    assert_eq!(crb.read(REG_CTRL_STS, 4), 0);

    // Data buffer 1/2/4/8-byte read/write verification.
    crb.write(REG_DATA_BUFFER, 1, 0xAA);
    crb.write(REG_DATA_BUFFER + 1, 1, 0xBB);
    assert_eq!(crb.read(REG_DATA_BUFFER, 2), 0xBBAA);
    crb.write(REG_DATA_BUFFER + 4, 2, 0x1234);
    assert_eq!(crb.read(REG_DATA_BUFFER + 4, 2), 0x1234);
    crb.write(REG_DATA_BUFFER + 8, 4, 0xDEAD_BEEF);
    assert_eq!(crb.read(REG_DATA_BUFFER + 8, 4), 0xDEAD_BEEF);
    crb.write(REG_DATA_BUFFER + 16, 8, 0x0102_0304_0506_0708);
    assert_eq!(crb.read(REG_DATA_BUFFER + 16, 8), 0x0102_0304_0506_0708);

    // Execute TPM2_Startup(CLEAR) via CRB MMIO.
    let startup = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes());
    let rsp = crb_transact(&crb, &startup);
    assert_eq!(parse_rsp_header(&rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    // Verify cancel, int_enable, and read-only immutability.
    crb.write(REG_CTRL_CANCEL, 4, 1);
    assert_eq!(crb.read(REG_CTRL_CANCEL, 4), 1);
    crb.write(REG_CTRL_CANCEL, 4, 0);
    assert_eq!(crb.read(REG_CTRL_CANCEL, 4), 0);
    crb.write(REG_CTRL_INT_ENABLE, 4, 0x8000_0001);
    assert_eq!(crb.read(REG_CTRL_INT_ENABLE, 4), 0x8000_0001);
    crb.write(REG_CTRL_CMD_SIZE, 4, 123);
    assert_eq!(crb.read(REG_CTRL_CMD_SIZE, 4), TPM_CRB_DATA_BUFFER_SIZE as u64);

    // Malformed command length (< 10 bytes) returns TPM_RC_COMMAND_SIZE without panicking.
    let malformed = [0x80u8, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x01, 0x44];
    let bad_len_rsp = crb_transact(&crb, &malformed);
    assert_eq!(parse_rsp_header(&bad_len_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_COMMAND_SIZE));

    // Transition back to idle and relinquish locality.
    crb.write(REG_CTRL_REQ, 4, u64::from(CRB_CTRL_REQ_GO_IDLE));
    assert_eq!(crb.read(REG_CTRL_STS, 4), u64::from(CRB_CTRL_STS_TPM_IDLE));
    crb.write(REG_LOC_CTRL, 4, u64::from(CRB_LOC_CTRL_RELINQUISH));
    assert_eq!(crb.read(REG_LOC_STS, 4), 0);
    assert_eq!(crb.read(REG_LOC_STATE, 4) & u64::from(CRB_LOC_STATE_LOC_ASSIGNED), 0);

    crb.shutdown();
}

#[test]
fn builtin_tpm2_commands_capabilities_random_and_pcr_extend_vector() {
    let tpm = BuiltinTpm2Backend::new();

    // 1. Startup(CLEAR) succeeds first time, returns TPM_RC_INITIALIZE on repeat.
    let startup = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes());
    assert_eq!(parse_rsp_header(&tpm.execute(&startup)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(parse_rsp_header(&tpm.execute(&startup)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_INITIALIZE));

    // 2. SelfTest(full=1).
    let selftest = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_SELF_TEST, &[1]);
    assert_eq!(parse_rsp_header(&tpm.execute(&selftest)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    // 3. GetCapability(PT_FIXED): pagination (`moreData`) & exact property values.
    let mut cap_req = Vec::new();
    cap_req.extend_from_slice(&TPM_CAP_TPM_PROPERTIES.to_be_bytes());
    cap_req.extend_from_slice(&0x100u32.to_be_bytes()); // PT_FIXED start
    cap_req.extend_from_slice(&2u32.to_be_bytes()); // request 2 properties
    let rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &cap_req));
    let (tag, _, rc) = parse_rsp_header(&rsp);
    assert_eq!((tag, rc), (TPM_ST_NO_SESSIONS, TPM_RC_SUCCESS));
    assert_eq!(rsp[10], 1, "moreData must be 1 when requesting subset of PT_FIXED");
    assert_eq!(u32::from_be_bytes(rsp[11..15].try_into().unwrap()), TPM_CAP_TPM_PROPERTIES);
    assert_eq!(u32::from_be_bytes(rsp[15..19].try_into().unwrap()), 2);
    assert_eq!(u32::from_be_bytes(rsp[19..23].try_into().unwrap()), 0x100);
    assert_eq!(u32::from_be_bytes(rsp[23..27].try_into().unwrap()), 0x322E_3000); // "2.0\0"

    // Query PT_MANUFACTURER (0x105) and PT_MAX_COMMAND_SIZE (0x11E).
    let query_prop = |prop: u32| -> u32 {
        let mut b = Vec::new();
        b.extend_from_slice(&TPM_CAP_TPM_PROPERTIES.to_be_bytes());
        b.extend_from_slice(&prop.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        let r = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &b));
        assert_eq!(parse_rsp_header(&r).2, TPM_RC_SUCCESS);
        assert_eq!(u32::from_be_bytes(r[15..19].try_into().unwrap()), 1);
        assert_eq!(u32::from_be_bytes(r[19..23].try_into().unwrap()), prop);
        u32::from_be_bytes(r[23..27].try_into().unwrap())
    };
    assert_eq!(query_prop(0x105), 0x4748_5354); // "GHST"
    assert_eq!(query_prop(0x112), 24); // PCR_COUNT
    assert_eq!(query_prop(0x11E), TPM_CRB_DATA_BUFFER_SIZE as u32);
    assert_eq!(query_prop(0x11F), TPM_CRB_DATA_BUFFER_SIZE as u32);
    assert_eq!(query_prop(0x201), 0x07); // PT_STARTUP_CLEAR (PT_VAR)
    assert_eq!(query_prop(0x207), 3); // PT_HR_TRANSIENT_AVAIL (PT_VAR)

    // 4. GetCapability(TPM_CAP_PCRS): SHA-256 bank with 24 PCRs.
    let mut pcrs_req = Vec::new();
    pcrs_req.extend_from_slice(&TPM_CAP_PCRS.to_be_bytes());
    pcrs_req.extend_from_slice(&0u32.to_be_bytes());
    pcrs_req.extend_from_slice(&1u32.to_be_bytes());
    let rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &pcrs_req));
    assert_eq!(parse_rsp_header(&rsp).2, TPM_RC_SUCCESS);
    assert_eq!(rsp[10], 0);
    assert_eq!(u32::from_be_bytes(rsp[15..19].try_into().unwrap()), 1); // 1 bank
    assert_eq!(u16::from_be_bytes(rsp[19..21].try_into().unwrap()), TPM_ALG_SHA256);
    assert_eq!(rsp[21], 3);
    assert_eq!(&rsp[22..25], &[0xFF, 0xFF, 0xFF]);

    // 5. GetCapability(TPM_CAP_COMMANDS): matches PT_TOTAL_COMMANDS.
    let total_cmds = query_prop(0x129);
    let mut cmds_req = Vec::new();
    cmds_req.extend_from_slice(&TPM_CAP_COMMANDS.to_be_bytes());
    cmds_req.extend_from_slice(&0x11Fu32.to_be_bytes());
    cmds_req.extend_from_slice(&total_cmds.to_be_bytes());
    let rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &cmds_req));
    assert_eq!(parse_rsp_header(&rsp).2, TPM_RC_SUCCESS);
    assert_eq!(rsp[10], 0);
    assert_eq!(u32::from_be_bytes(rsp[15..19].try_into().unwrap()), total_cmds);

    // 6. GetRandom(64) -> capped to 48 bytes, non-zero entropy.
    let rnd_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_RANDOM, &64u16.to_be_bytes()));
    assert_eq!(parse_rsp_header(&rnd_rsp), (TPM_ST_NO_SESSIONS, 12 + 48, TPM_RC_SUCCESS));
    assert_eq!(u16::from_be_bytes([rnd_rsp[10], rnd_rsp[11]]), 48);
    assert!(rnd_rsp[12..60].iter().any(|&b| b != 0), "random output unexpectedly all zeros");

    // 7. PCR_Read(PCR 0) initially all zeroes.
    let read_pcr0 = || -> (u32, [u8; 32]) {
        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_be_bytes()); // count=1
        body.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
        body.push(3);
        body.extend_from_slice(&[0x01, 0x00, 0x00]); // PCR 0
        let r = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_PCR_READ, &body));
        assert_eq!(parse_rsp_header(&r), (TPM_ST_NO_SESSIONS, 62, TPM_RC_SUCCESS));
        let update_ctr = u32::from_be_bytes(r[10..14].try_into().unwrap());
        assert_eq!(u32::from_be_bytes(r[24..28].try_into().unwrap()), 1); // 1 digest
        assert_eq!(u16::from_be_bytes(r[28..30].try_into().unwrap()), 32);
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&r[30..62]);
        (update_ctr, digest)
    };
    assert_eq!(read_pcr0(), (0, [0u8; 32]));

    // 8. PCR_Extend(PCR 0) with `TPM_ST_SESSIONS` + standard PWAP auth + SHA-256("abc").
    let digest_abc = sha256(b"abc");
    let mut ext_body = Vec::new();
    ext_body.extend_from_slice(&0u32.to_be_bytes()); // pcrHandle = 0
    ext_body.extend_from_slice(&9u32.to_be_bytes()); // authSize = 9 (PWAP)
    ext_body.extend_from_slice(&0x4000_0009u32.to_be_bytes()); // TPM_RS_PW
    ext_body.extend_from_slice(&0u16.to_be_bytes()); // nonce = empty
    ext_body.push(0); // sessionAttributes = 0
    ext_body.extend_from_slice(&0u16.to_be_bytes()); // hmac = empty
    ext_body.extend_from_slice(&2u32.to_be_bytes()); // 2 digests (SHA-1 + SHA-256)
    ext_body.extend_from_slice(&TPM_ALG_SHA1.to_be_bytes());
    ext_body.extend_from_slice(&[0x11u8; 20]); // SHA-1 skipped cleanly
    ext_body.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    ext_body.extend_from_slice(&digest_abc);
    let ext_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_SESSIONS, TPM2_CC_PCR_EXTEND, &ext_body));
    assert_eq!(parse_rsp_header(&ext_rsp), (TPM_ST_SESSIONS, 19, TPM_RC_SUCCESS));

    let expected_after1 = hex_to_bytes32("589f9ffed4c477966bfb8d41f37895b08c69047df8f911d6f3b57fbe08faee8d");
    assert_eq!(read_pcr0(), (1, expected_after1));

    // Second extend with 0x5a * 32 -> verify chaining vector.
    let mut ext2 = Vec::new();
    ext2.extend_from_slice(&0u32.to_be_bytes());
    ext2.extend_from_slice(&1u32.to_be_bytes());
    ext2.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    ext2.extend_from_slice(&[0x5Au8; 32]);
    let ext2_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_PCR_EXTEND, &ext2));
    assert_eq!(parse_rsp_header(&ext2_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    let expected_after2 = hex_to_bytes32("95072dfccc2af5c28278bf4ef5f78d8530167e7d32f23eaef518db9fbb13cb55");
    assert_eq!(read_pcr0(), (2, expected_after2));

    // 9. ReadClock & TestParms & unsupported command code.
    let clk_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_READ_CLOCK, &[]));
    assert_eq!(parse_rsp_header(&clk_rsp), (TPM_ST_NO_SESSIONS, 35, TPM_RC_SUCCESS));
    assert_eq!(clk_rsp[34], 1); // safe == YES

    let tp_rsp =
        tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_TEST_PARMS, &TPM_ALG_SHA256.to_be_bytes()));
    assert_eq!(parse_rsp_header(&tp_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    let bad_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, 0x0000_01FF, &[]));
    assert_eq!(parse_rsp_header(&bad_rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_COMMAND_CODE));

    // 10. Verify TPM_CAP_ALGS, TPM_CAP_ECC_CURVES, PT_VAR pagination, and multi-PCR read.
    let mut algs_req = Vec::new();
    algs_req.extend_from_slice(&TPM_CAP_ALGS.to_be_bytes());
    algs_req.extend_from_slice(&0u32.to_be_bytes());
    algs_req.extend_from_slice(&16u32.to_be_bytes());
    let algs_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &algs_req));
    assert_eq!(parse_rsp_header(&algs_rsp).2, TPM_RC_SUCCESS);
    assert_eq!(algs_rsp[10], 0);
    assert_eq!(u32::from_be_bytes(algs_rsp[15..19].try_into().unwrap()) as usize, SUPPORTED_ALGS.len());
    for (i, &(expected_alg, expected_attrs)) in SUPPORTED_ALGS.iter().enumerate() {
        let off = 19 + i * 6;
        assert_eq!(u16::from_be_bytes(algs_rsp[off..off + 2].try_into().unwrap()), expected_alg);
        assert_eq!(u32::from_be_bytes(algs_rsp[off + 2..off + 6].try_into().unwrap()), expected_attrs);
    }

    let mut curves_req = Vec::new();
    curves_req.extend_from_slice(&TPM_CAP_ECC_CURVES.to_be_bytes());
    curves_req.extend_from_slice(&0u32.to_be_bytes());
    curves_req.extend_from_slice(&8u32.to_be_bytes());
    let curves_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &curves_req));
    assert_eq!(parse_rsp_header(&curves_rsp).2, TPM_RC_SUCCESS);
    assert_eq!(curves_rsp[10], 0);
    assert_eq!(u32::from_be_bytes(curves_rsp[15..19].try_into().unwrap()), 1);
    assert_eq!(u16::from_be_bytes(curves_rsp[19..21].try_into().unwrap()), TPM_ECC_NIST_P256);

    // Walk all PT_VAR entries in chunks of 5 to verify pagination termination.
    let mut next_prop = 0x200u32;
    let mut collected = Vec::new();
    loop {
        let mut req = Vec::new();
        req.extend_from_slice(&TPM_CAP_TPM_PROPERTIES.to_be_bytes());
        req.extend_from_slice(&next_prop.to_be_bytes());
        req.extend_from_slice(&5u32.to_be_bytes());
        let r = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_CAPABILITY, &req));
        assert_eq!(parse_rsp_header(&r).2, TPM_RC_SUCCESS);
        let more = r[10];
        let cnt = u32::from_be_bytes(r[15..19].try_into().unwrap()) as usize;
        for i in 0..cnt {
            let off = 19 + i * 8;
            let id = u32::from_be_bytes(r[off..off + 4].try_into().unwrap());
            let val = u32::from_be_bytes(r[off + 4..off + 8].try_into().unwrap());
            collected.push((id, val));
            next_prop = id + 1;
        }
        if more == 0 {
            break;
        }
    }
    assert_eq!(collected.as_slice(), VAR_TPM_PROPERTIES);

    // Multi-PCR read across all 3 select bytes: PCR 0, PCR 7, PCR 23.
    let mut multi_read = Vec::new();
    multi_read.extend_from_slice(&1u32.to_be_bytes());
    multi_read.extend_from_slice(&TPM_ALG_SHA256.to_be_bytes());
    multi_read.push(3);
    multi_read.extend_from_slice(&[0x81, 0x00, 0x80]); // PCRs 0, 7, 23
    let mr_rsp = tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_PCR_READ, &multi_read));
    assert_eq!(parse_rsp_header(&mr_rsp).2, TPM_RC_SUCCESS);
    assert_eq!(&mr_rsp[21..24], &[0x81, 0x00, 0x80]);
    assert_eq!(u32::from_be_bytes(mr_rsp[24..28].try_into().unwrap()), 3);
    assert_eq!(&mr_rsp[30..62], &expected_after2);
    assert_eq!(&mr_rsp[64..96], &[0u8; 32]);
    assert_eq!(&mr_rsp[98..130], &[0u8; 32]);

    // TestParms with KEYEDHASH + HMAC(SHA256) succeeds; KEYEDHASH + HMAC(SHA1) returns RC_HASH.
    let kh_sha256 =
        [TPM_ALG_KEYEDHASH.to_be_bytes(), TPM_ALG_HMAC.to_be_bytes(), TPM_ALG_SHA256.to_be_bytes()].concat();
    assert_eq!(
        parse_rsp_header(&tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_TEST_PARMS, &kh_sha256))),
        (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS)
    );
    let kh_sha1 =
        [TPM_ALG_KEYEDHASH.to_be_bytes(), TPM_ALG_HMAC.to_be_bytes(), TPM_ALG_SHA1.to_be_bytes()].concat();
    assert_eq!(
        parse_rsp_header(&tpm.execute(&build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_TEST_PARMS, &kh_sha1))),
        (TPM_ST_NO_SESSIONS, 10, TPM_RC_HASH)
    );

    // 11. Shutdown(STATE) + Startup(STATE) preserves PCRs; Shutdown(CLEAR) + Startup(CLEAR) resets them.
    let shut_state = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_SHUTDOWN, &TPM_SU_STATE.to_be_bytes());
    let start_state = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_STATE.to_be_bytes());
    assert_eq!(parse_rsp_header(&tpm.execute(&shut_state)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(parse_rsp_header(&tpm.execute(&start_state)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(read_pcr0(), (2, expected_after2));

    let shut = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_SHUTDOWN, &TPM_SU_CLEAR.to_be_bytes());
    assert_eq!(parse_rsp_header(&tpm.execute(&shut)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(parse_rsp_header(&tpm.execute(&startup)), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));
    assert_eq!(read_pcr0(), (0, [0u8; 32]));
}

fn recv_cmd_with_fd(ctrl: &mut UnixStream) -> io::Result<(u32, UnixStream)> {
    let mut cmd_buf = [0u8; 4];
    let mut read_total = 0usize;
    let mut received_fd: Option<RawFd> = None;

    while read_total < cmd_buf.len() {
        let mut iov = libc::iovec {
            iov_base: cmd_buf[read_total..].as_mut_ptr().cast(),
            iov_len: cmd_buf.len() - read_total,
        };
        let mut cmsg_buf = AlignedCmsgBuf { _align: [], bytes: [0u8; 64] };

        // SAFETY: Valid stack-local `iov` and aligned `cmsg_buf` for `libc::recvmsg`.
        let n = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg_buf.bytes.as_mut_ptr().cast();
            msg.msg_controllen = cmsg_buf.bytes.len() as _;

            let ret = libc::recvmsg(ctrl.as_raw_fd(), &raw mut msg, 0);
            if ret < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }

            let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let mut fd: RawFd = -1;
                    std::ptr::copy_nonoverlapping(
                        libc::CMSG_DATA(cmsg),
                        (&raw mut fd).cast::<u8>(),
                        std::mem::size_of::<RawFd>(),
                    );
                    received_fd = Some(fd);
                }
                cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
            }
            ret as usize
        };
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "ctrl closed"));
        }
        read_total += n;
    }

    let fd = received_fd.ok_or_else(|| io::Error::other("missing SCM_RIGHTS fd"))?;
    // SAFETY: `fd` is a newly received file descriptor owned by this process.
    let data_stream = unsafe { UnixStream::from_raw_fd(fd) };
    Ok((u32::from_be_bytes(cmd_buf), data_stream))
}

#[test]
fn swtpm_backend_full_protocol_handshake_and_crb_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("swtpm.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server_thread = thread::spawn(move || {
        let (mut ctrl, _) = listener.accept().unwrap();
        let inner_tpm = Arc::new(BuiltinTpm2Backend::new());
        let mut log = Vec::<String>::new();

        // 1. Expect CMD_GET_CAPABILITY (1).
        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_GET_CAPABILITY);
        log.push("GET_CAPABILITY".into());
        let mut cap_rsp = Vec::with_capacity(8);
        cap_rsp.extend_from_slice(&0u32.to_be_bytes());
        cap_rsp.extend_from_slice(&SWTPM_REQUIRED_CAPS.to_be_bytes());
        ctrl.write_all(&cap_rsp).unwrap();

        // 2. Expect CMD_SET_DATAFD (16) with SCM_RIGHTS fd.
        let (cmd, mut data_sock) = recv_cmd_with_fd(&mut ctrl).unwrap();
        assert_eq!(cmd, CMD_SET_DATAFD);
        log.push("SET_DATAFD".into());
        ctrl.write_all(&0u32.to_be_bytes()).unwrap();

        // 3. Expect CMD_SET_BUFFERSIZE (17) requesting 4096.
        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_SET_BUFFERSIZE);
        let req_sz = swtpm_read_u32_be(&mut ctrl).unwrap();
        assert_eq!(req_sz, SWTPM_REQUESTED_BUFFER_SIZE);
        log.push(format!("SET_BUFFERSIZE({req_sz})"));
        let mut buf_rsp = Vec::with_capacity(16);
        buf_rsp.extend_from_slice(&0u32.to_be_bytes()); // res
        buf_rsp.extend_from_slice(&4096u32.to_be_bytes()); // buffersize
        buf_rsp.extend_from_slice(&1024u32.to_be_bytes()); // minsize
        buf_rsp.extend_from_slice(&4096u32.to_be_bytes()); // maxsize
        ctrl.write_all(&buf_rsp).unwrap();

        // 4. Expect CMD_INIT (2) with flags = 0.
        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_INIT);
        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), 0);
        log.push("INIT".into());
        ctrl.write_all(&0u32.to_be_bytes()).unwrap();

        // Serve data-socket TPM commands on a helper thread while ctrl handles locality/shutdown.
        let tpm_for_data = Arc::clone(&inner_tpm);
        let data_thread = thread::spawn(move || {
            let mut served = 0usize;
            loop {
                let mut hdr = [0u8; TPM2_HEADER_SIZE];
                if data_sock.read_exact(&mut hdr).is_err() {
                    break;
                }
                let len = u32::from_be_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
                let mut cmd = vec![0u8; len];
                cmd[..TPM2_HEADER_SIZE].copy_from_slice(&hdr);
                if len > TPM2_HEADER_SIZE {
                    data_sock.read_exact(&mut cmd[TPM2_HEADER_SIZE..]).unwrap();
                }
                let rsp = tpm_for_data.execute(&cmd);
                data_sock.write_all(&rsp).unwrap();
                served += 1;
            }
            served
        });

        // 5. Handle CMD_SET_LOCALITY and CMD_SHUTDOWN on ctrl channel.
        while let Ok(ctrl_cmd) = swtpm_read_u32_be(&mut ctrl) {
            match ctrl_cmd {
                CMD_SET_LOCALITY => {
                    let mut loc_buf = [0u8; 4];
                    ctrl.read_exact(&mut loc_buf).unwrap();
                    assert_eq!(&loc_buf[1..4], &[0, 0, 0]);
                    inner_tpm.set_locality(loc_buf[0]);
                    log.push(format!("SET_LOCALITY({})", loc_buf[0]));
                    ctrl.write_all(&0u32.to_be_bytes()).unwrap();
                }
                CMD_SHUTDOWN => {
                    log.push("SHUTDOWN".into());
                    ctrl.write_all(&0u32.to_be_bytes()).unwrap();
                    break;
                }
                other => panic!("unexpected swtpm ctrl cmd: {other}"),
            }
        }

        (log, data_thread)
    });

    let swtpm = Arc::new(SwtpmBackend::connect(&sock_path).unwrap());
    let crb = TpmCrb::new(swtpm);
    assert_eq!(crb.backend_name(), "swtpm");

    // Perform full CRB guest flow over `SwtpmBackend`: locality -> ready -> commands -> shutdown.
    crb.write(REG_LOC_CTRL, 4, u64::from(CRB_LOC_CTRL_REQUEST_ACCESS));
    // Repeated locality 0 request must be cached and not resend CMD_SET_LOCALITY.
    crb.write(REG_LOC_CTRL, 4, u64::from(CRB_LOC_CTRL_REQUEST_ACCESS));
    crb.write(REG_CTRL_REQ, 4, u64::from(CRB_CTRL_REQ_CMD_READY));

    let startup = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes());
    let rsp = crb_transact(&crb, &startup);
    assert_eq!(parse_rsp_header(&rsp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_SUCCESS));

    let rnd = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_GET_RANDOM, &16u16.to_be_bytes());
    let rnd_rsp = crb_transact(&crb, &rnd);
    assert_eq!(parse_rsp_header(&rnd_rsp), (TPM_ST_NO_SESSIONS, 12 + 16, TPM_RC_SUCCESS));
    assert_eq!(u16::from_be_bytes([rnd_rsp[10], rnd_rsp[11]]), 16);

    // Shut down cleanly; subsequent execute returns TPM_RC_FAILURE cleanly.
    crb.shutdown();
    let after_shut = crb_transact(&crb, &rnd);
    assert_eq!(parse_rsp_header(&after_shut), (TPM_ST_NO_SESSIONS, 10, TPM_RC_FAILURE));
    drop(crb);

    let (log, data_thread) = server_thread.join().unwrap();
    let served = data_thread.join().unwrap();
    assert_eq!(served, 2);
    assert_eq!(
        log,
        vec!["GET_CAPABILITY", "SET_DATAFD", "SET_BUFFERSIZE(4096)", "INIT", "SET_LOCALITY(0)", "SHUTDOWN",]
    );
}

#[test]
fn tpm_crb_routes_cleanly_at_layout_base_ipa() {
    use crate::layout::{TPM_CRB_BASE, TPM_CRB_CTRL_AREA_IPA, TPM_CRB_SIZE};
    use crate::mmio::MmioRouter;

    let crb = Arc::new(TpmCrb::new(Arc::new(BuiltinTpm2Backend::new())));
    let mut builder = MmioRouter::builder();
    builder.register(TPM_CRB_BASE, TPM_CRB_SIZE, crb);
    let router = builder.build().unwrap();

    assert_eq!(
        router.read(TPM_CRB_BASE + REG_INTF_ID, 8),
        Some((u64::from(CRB_INTF_ID_HIGH) << 32) | u64::from(CRB_INTF_ID_LOW))
    );
    assert_eq!(router.read(TPM_CRB_CTRL_AREA_IPA + 0x04, 4), Some(u64::from(CRB_CTRL_STS_TPM_IDLE)));
    assert_eq!(router.read(TPM_CRB_BASE + REG_CTRL_RSP_PA_LOW, 8), Some(TPM_CRB_DATA_BUFFER_IPA));
}

#[test]
fn tpm_crb_new_at_reports_configurable_x86_and_64bit_data_buffer_gpa() {
    // Standard x86_64 Q35 TPM CRB base GPA (`0xFED4_0000` -> data buffer at `0xFED4_0080`).
    const X86_BASE: u64 = 0xFED4_0000;
    const X86_DATA_BUF: u64 = X86_BASE + REG_DATA_BUFFER;
    let crb_x86 = TpmCrb::new_at(Arc::new(BuiltinTpm2Backend::new()), X86_BASE);
    assert_eq!(crb_x86.read(REG_CTRL_CMD_PA_LOW, 4), X86_DATA_BUF);
    assert_eq!(crb_x86.read(REG_CTRL_CMD_PA_HIGH, 4), 0);
    assert_eq!(crb_x86.read(REG_CTRL_CMD_PA_LOW, 8), X86_DATA_BUF);
    assert_eq!(crb_x86.read(REG_CTRL_RSP_PA_LOW, 4), X86_DATA_BUF);
    assert_eq!(crb_x86.read(REG_CTRL_RSP_PA_HIGH, 4), 0);
    assert_eq!(crb_x86.read(REG_CTRL_RSP_PA_LOW, 8), X86_DATA_BUF);

    // High 64-bit base GPA exercises non-zero `PA_HIGH` registers too.
    const HIGH_BASE: u64 = 0x0000_0002_FED4_0000;
    const HIGH_DATA_BUF: u64 = HIGH_BASE + REG_DATA_BUFFER;
    let crb_hi = TpmCrb::new_at(Arc::new(BuiltinTpm2Backend::new()), HIGH_BASE);
    assert_eq!(crb_hi.read(REG_CTRL_CMD_PA_LOW, 4), 0xFED4_0080);
    assert_eq!(crb_hi.read(REG_CTRL_CMD_PA_HIGH, 4), 0x0000_0002);
    assert_eq!(crb_hi.read(REG_CTRL_CMD_PA_LOW, 8), HIGH_DATA_BUF);
    assert_eq!(crb_hi.read(REG_CTRL_RSP_PA_LOW, 4), 0xFED4_0080);
    assert_eq!(crb_hi.read(REG_CTRL_RSP_PA_HIGH, 4), 0x0000_0002);
    assert_eq!(crb_hi.read(REG_CTRL_RSP_PA_LOW, 8), HIGH_DATA_BUF);
}

#[test]
fn t_teardown_1_unresponsive_swtpm_peer_returns_rc_failure_and_clamps_buffer_size() {
    use std::time::{Duration, Instant};

    // Part A: malicious peer negotiates `max_buffer_size = u32::MAX` and claims an oversized
    // 1 GiB TPM response header -> upper clamp rejects with `TPM_RC_FAILURE` without OOM!
    let dir = tempfile::tempdir().unwrap();
    let sock_clamp = dir.path().join("swtpm-clamp.sock");
    let listener_clamp = UnixListener::bind(&sock_clamp).unwrap();

    let clamp_server = thread::spawn(move || {
        let (mut ctrl, _) = listener_clamp.accept().unwrap();
        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_GET_CAPABILITY);
        ctrl.write_all(&[0u32.to_be_bytes(), SWTPM_REQUIRED_CAPS.to_be_bytes()].concat()).unwrap();

        let (cmd, mut data_sock) = recv_cmd_with_fd(&mut ctrl).unwrap();
        assert_eq!(cmd, CMD_SET_DATAFD);
        ctrl.write_all(&0u32.to_be_bytes()).unwrap();

        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_SET_BUFFERSIZE);
        let _ = swtpm_read_u32_be(&mut ctrl).unwrap();
        // Advertise u32::MAX buffer size to test upper clamp.
        let mut buf_rsp = Vec::with_capacity(16);
        buf_rsp.extend_from_slice(&0u32.to_be_bytes());
        buf_rsp.extend_from_slice(&u32::MAX.to_be_bytes());
        buf_rsp.extend_from_slice(&1024u32.to_be_bytes());
        buf_rsp.extend_from_slice(&u32::MAX.to_be_bytes());
        ctrl.write_all(&buf_rsp).unwrap();

        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_INIT);
        let _ = swtpm_read_u32_be(&mut ctrl).unwrap();
        ctrl.write_all(&0u32.to_be_bytes()).unwrap();

        // Acknowledge CMD_SET_LOCALITY(0).
        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_SET_LOCALITY);
        let mut loc = [0u8; 4];
        ctrl.read_exact(&mut loc).unwrap();
        ctrl.write_all(&0u32.to_be_bytes()).unwrap();

        // Read command header, then reply with an oversized 1 GiB response length header!
        let mut hdr = [0u8; TPM2_HEADER_SIZE];
        data_sock.read_exact(&mut hdr).unwrap();
        let mut evil_rsp_hdr = [0u8; TPM2_HEADER_SIZE];
        evil_rsp_hdr[0..2].copy_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
        evil_rsp_hdr[2..6].copy_from_slice(&(1u32 << 30).to_be_bytes());
        evil_rsp_hdr[6..10].copy_from_slice(&TPM_RC_SUCCESS.to_be_bytes());
        let _ = data_sock.write_all(&evil_rsp_hdr);
    });

    let swtpm_clamp =
        Arc::new(SwtpmBackend::connect_with_timeout(&sock_clamp, Duration::from_millis(500)).unwrap());
    let crb_clamp = TpmCrb::new(swtpm_clamp);
    let startup = build_tpm2_cmd(TPM_ST_NO_SESSIONS, TPM2_CC_STARTUP, &TPM_SU_CLEAR.to_be_bytes());
    let rsp_clamp = crb_transact(&crb_clamp, &startup);
    assert_eq!(parse_rsp_header(&rsp_clamp), (TPM_ST_NO_SESSIONS, 10, TPM_RC_FAILURE));
    crb_clamp.shutdown();
    drop(crb_clamp);
    clamp_server.join().unwrap();

    // Part B: unresponsive peer hangs forever on data socket -> CRB command returns
    // `TPM_RC_FAILURE` within bounded timeout and shutdown/drop return immediately!
    let sock_hang = dir.path().join("swtpm-hang.sock");
    let listener_hang = UnixListener::bind(&sock_hang).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

    let hang_server = thread::spawn(move || {
        let (mut ctrl, _) = listener_hang.accept().unwrap();
        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_GET_CAPABILITY);
        ctrl.write_all(&[0u32.to_be_bytes(), SWTPM_REQUIRED_CAPS.to_be_bytes()].concat()).unwrap();

        let (cmd, _data_sock_held) = recv_cmd_with_fd(&mut ctrl).unwrap();
        assert_eq!(cmd, CMD_SET_DATAFD);
        ctrl.write_all(&0u32.to_be_bytes()).unwrap();

        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_SET_BUFFERSIZE);
        let _ = swtpm_read_u32_be(&mut ctrl).unwrap();
        ctrl.write_all(&[0u32, 4096, 1024, 4096].map(u32::to_be_bytes).concat()).unwrap();

        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_INIT);
        let _ = swtpm_read_u32_be(&mut ctrl).unwrap();
        ctrl.write_all(&0u32.to_be_bytes()).unwrap();

        // Acknowledge CMD_SET_LOCALITY(0), then stall forever without answering data commands!
        assert_eq!(swtpm_read_u32_be(&mut ctrl).unwrap(), CMD_SET_LOCALITY);
        let mut loc = [0u8; 4];
        ctrl.read_exact(&mut loc).unwrap();
        ctrl.write_all(&0u32.to_be_bytes()).unwrap();

        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let swtpm_hang =
        Arc::new(SwtpmBackend::connect_with_timeout(&sock_hang, Duration::from_millis(150)).unwrap());
    let crb_hang = TpmCrb::new(swtpm_hang);

    let t0 = Instant::now();
    let rsp_hang = crb_transact(&crb_hang, &startup);
    let elapsed = t0.elapsed();
    assert_eq!(parse_rsp_header(&rsp_hang), (TPM_ST_NO_SESSIONS, 10, TPM_RC_FAILURE));
    assert!(elapsed < Duration::from_secs(1), "hung swtpm did not time out promptly: {elapsed:?}");

    let t_shut = Instant::now();
    crb_hang.shutdown();
    drop(crb_hang);
    assert!(t_shut.elapsed() < Duration::from_secs(1), "swtpm shutdown/drop hung");

    let _ = done_tx.send(());
    hang_server.join().unwrap();
}

#[test]
fn builtin_tpm2_rng_fails_closed_without_fallback_on_getentropy_error() {
    let mut buf = [0xAAu8; 32];
    let res = super::builtin::fill_random_with(&mut buf, |_| -1);
    assert_eq!(res, Err(TPM_RC_FAILURE));
    assert_eq!(buf, [0xAAu8; 32], "failed CSPRNG must not synthesize fallback output");

    let mut ok_buf = [0u8; 32];
    let ok = super::builtin::fill_random_with(&mut ok_buf, |chunk| {
        chunk.fill(0x55);
        0
    });
    assert_eq!(ok, Ok(()));
    assert_eq!(ok_buf, [0x55u8; 32]);
}
