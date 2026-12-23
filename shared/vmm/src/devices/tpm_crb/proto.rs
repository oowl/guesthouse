// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! TCG TPM 2.0 wire protocol constants and simple response builder.

pub(super) const TPM2_HEADER_SIZE: usize = 10;

pub(super) const TPM_ST_NO_SESSIONS: u16 = 0x8001;
pub(super) const TPM_ST_SESSIONS: u16 = 0x8002;
pub(super) const TPM_ST_CREATION: u16 = 0x8021;

pub(super) const TPM2_CC_CREATE_PRIMARY: u32 = 0x0000_0131;
pub(super) const TPM2_CC_SELF_TEST: u32 = 0x0000_0143;
pub(super) const TPM2_CC_STARTUP: u32 = 0x0000_0144;
pub(super) const TPM2_CC_SHUTDOWN: u32 = 0x0000_0145;
pub(super) const TPM2_CC_CONTEXT_LOAD: u32 = 0x0000_0161;
pub(super) const TPM2_CC_CONTEXT_SAVE: u32 = 0x0000_0162;
pub(super) const TPM2_CC_FLUSH_CONTEXT: u32 = 0x0000_0165;
pub(super) const TPM2_CC_READ_PUBLIC: u32 = 0x0000_0173;
pub(super) const TPM2_CC_START_AUTH_SESSION: u32 = 0x0000_0176;
pub(super) const TPM2_CC_GET_CAPABILITY: u32 = 0x0000_017A;
pub(super) const TPM2_CC_GET_RANDOM: u32 = 0x0000_017B;
pub(super) const TPM2_CC_PCR_READ: u32 = 0x0000_017E;
pub(super) const TPM2_CC_READ_CLOCK: u32 = 0x0000_0181;
pub(super) const TPM2_CC_PCR_EXTEND: u32 = 0x0000_0182;
pub(super) const TPM2_CC_TEST_PARMS: u32 = 0x0000_018A;

pub(super) const TPM_RC_SUCCESS: u32 = 0x0000_0000;
pub(super) const TPM_RC_BAD_TAG: u32 = 0x0000_001E;
pub(super) const TPM_RC_ATTRIBUTES: u32 = 0x0000_0082;
pub(super) const TPM_RC_HASH: u32 = 0x0000_0083;
pub(super) const TPM_RC_VALUE: u32 = 0x0000_0084;
pub(super) const TPM_RC_HIERARCHY: u32 = 0x0000_0085;
pub(super) const TPM_RC_TYPE: u32 = 0x0000_008A;
pub(super) const TPM_RC_HANDLE: u32 = 0x0000_008B;
pub(super) const TPM_RC_SCHEME: u32 = 0x0000_0092;
pub(super) const TPM_RC_SIZE: u32 = 0x0000_0095;
pub(super) const TPM_RC_SYMMETRIC: u32 = 0x0000_0096;
pub(super) const TPM_RC_INTEGRITY: u32 = 0x0000_009F;
pub(super) const TPM_RC_BAD_AUTH: u32 = 0x0000_00A2;
pub(super) const TPM_RC_CURVE: u32 = 0x0000_00A6;
pub(super) const TPM_RC_ECC_POINT: u32 = 0x0000_00A7;
pub(super) const TPM_RC_INITIALIZE: u32 = 0x0000_0100;
pub(super) const TPM_RC_FAILURE: u32 = 0x0000_0101;
pub(super) const TPM_RC_COMMAND_SIZE: u32 = 0x0000_0142;
pub(super) const TPM_RC_COMMAND_CODE: u32 = 0x0000_0143;
pub(super) const TPM_RC_S: u32 = 0x0000_0800;
pub(super) const TPM_RC_OBJECT_MEMORY: u32 = 0x0000_0902;
pub(super) const TPM_RC_SESSION_MEMORY: u32 = 0x0000_0903;
pub(super) const TPM_RC_REFERENCE_H0: u32 = 0x0000_0910;
pub(super) const TPM_RC_REFERENCE_S0: u32 = 0x0000_0918;

pub(super) const TPM_SU_CLEAR: u16 = 0x0000;
pub(super) const TPM_SU_STATE: u16 = 0x0001;

pub(super) const TPM_ALG_SHA1: u16 = 0x0004;
pub(super) const TPM_ALG_HMAC: u16 = 0x0005;
pub(super) const TPM_ALG_AES: u16 = 0x0006;
pub(super) const TPM_ALG_KEYEDHASH: u16 = 0x0008;
pub(super) const TPM_ALG_XOR: u16 = 0x000A;
pub(super) const TPM_ALG_SHA256: u16 = 0x000B;
pub(super) const TPM_ALG_SHA384: u16 = 0x000C;
pub(super) const TPM_ALG_SHA512: u16 = 0x000D;
pub(super) const TPM_ALG_NULL: u16 = 0x0010;
pub(super) const TPM_ALG_SM3_256: u16 = 0x0012;
pub(super) const TPM_ALG_ECDSA: u16 = 0x0018;
pub(super) const TPM_ALG_ECDH: u16 = 0x0019;
pub(super) const TPM_ALG_ECDAA: u16 = 0x001A;
pub(super) const TPM_ALG_SM2: u16 = 0x001B;
pub(super) const TPM_ALG_ECSCHNORR: u16 = 0x001C;
pub(super) const TPM_ALG_ECMQV: u16 = 0x001D;
pub(super) const TPM_ALG_KDF1_SP800_56A: u16 = 0x0020;
pub(super) const TPM_ALG_KDF2: u16 = 0x0021;
pub(super) const TPM_ALG_KDF1_SP800_108: u16 = 0x0022;
pub(super) const TPM_ALG_ECC: u16 = 0x0023;
pub(super) const TPM_ALG_SYMCIPHER: u16 = 0x0025;
pub(super) const TPM_ALG_CFB: u16 = 0x0043;

pub(super) const TPM_ECC_NIST_P256: u16 = 0x0003;

pub(super) const TPM_CAP_ALGS: u32 = 0x0000_0000;
pub(super) const TPM_CAP_HANDLES: u32 = 0x0000_0001;
pub(super) const TPM_CAP_COMMANDS: u32 = 0x0000_0002;
pub(super) const TPM_CAP_PP_COMMANDS: u32 = 0x0000_0003;
pub(super) const TPM_CAP_AUDIT_COMMANDS: u32 = 0x0000_0004;
pub(super) const TPM_CAP_PCRS: u32 = 0x0000_0005;
pub(super) const TPM_CAP_TPM_PROPERTIES: u32 = 0x0000_0006;
pub(super) const TPM_CAP_PCR_PROPERTIES: u32 = 0x0000_0007;
pub(super) const TPM_CAP_ECC_CURVES: u32 = 0x0000_0008;

pub(super) const TPM_RH_OWNER: u32 = 0x4000_0001;
pub(super) const TPM_RH_NULL: u32 = 0x4000_0007;
pub(super) const TPM_RS_PW: u32 = 0x4000_0009;
pub(super) const TPM_RH_ENDORSEMENT: u32 = 0x4000_000B;
pub(super) const TPM_RH_PLATFORM: u32 = 0x4000_000C;

pub(super) const TPM_HT_HMAC_SESSION: u32 = 0x02;
pub(super) const TPM_HT_POLICY_SESSION: u32 = 0x03;
pub(super) const TPM_HT_TRANSIENT: u32 = 0x80;

pub(super) const TPM_SE_HMAC: u8 = 0x00;
pub(super) const TPM_SE_POLICY: u8 = 0x01;
pub(super) const TPM_SE_TRIAL: u8 = 0x03;

pub(super) const TPMA_SESSION_CONTINUESESSION: u8 = 1 << 0;
pub(super) const TPMA_SESSION_AUDITEXCLUSIVE: u8 = 1 << 1;
pub(super) const TPMA_SESSION_DECRYPT: u8 = 1 << 5;
pub(super) const TPMA_SESSION_ENCRYPT: u8 = 1 << 6;
pub(super) const TPMA_SESSION_AUDIT: u8 = 1 << 7;

pub(super) const TPM_PCR_COUNT: usize = 24;
pub(super) const TPM_SHA256_DIGEST_SIZE: usize = 32;
pub(super) const TPM_MAX_GET_RANDOM_BYTES: usize = 48;
pub(super) const TPM_MAX_LOADED_OBJECTS: usize = 16;
pub(super) const TPM_MAX_ACTIVE_SESSIONS: usize = 64;

/// Build a 10-byte `TPM_ST_NO_SESSIONS` response (used for simple success and all error codes).
pub(super) fn tpm2_simple_response(rc: u32) -> Vec<u8> {
    let mut rsp = Vec::with_capacity(TPM2_HEADER_SIZE);
    rsp.extend_from_slice(&TPM_ST_NO_SESSIONS.to_be_bytes());
    rsp.extend_from_slice(&(TPM2_HEADER_SIZE as u32).to_be_bytes());
    rsp.extend_from_slice(&rc.to_be_bytes());
    rsp
}
