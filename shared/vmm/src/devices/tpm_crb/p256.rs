// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Pure-Rust NIST P-256 (`secp256r1`) Montgomery field & Jacobian point arithmetic.

// Prime p = 2^256 - 2^224 + 2^192 + 2^96 - 1 (little-endian 64-bit limbs).
const P256_P: [u64; 4] =
    [0xFFFF_FFFF_FFFF_FFFF, 0x0000_0000_FFFF_FFFF, 0x0000_0000_0000_0000, 0xFFFF_FFFF_0000_0001];

// p - 2 (Fermat inversion exponent).
const P256_P_MINUS_2: [u64; 4] =
    [0xFFFF_FFFF_FFFF_FFFD, 0x0000_0000_FFFF_FFFF, 0x0000_0000_0000_0000, 0xFFFF_FFFF_0000_0001];

// Group order n.
const P256_N: [u64; 4] =
    [0xF3B9_CAC2_FC63_2551, 0xBCE6_FAAD_A717_9E84, 0xFFFF_FFFF_FFFF_FFFF, 0xFFFF_FFFF_0000_0000];

// Curve constant b in y^2 = x^3 - 3x + b (mod p).
const P256_B: [u64; 4] =
    [0x3BCE_3C3E_27D2_604B, 0x651D_06B0_CC53_B0F6, 0xB3EB_BD55_7698_86BC, 0x5AC6_35D8_AA3A_93E7];

// Generator G = (Gx, Gy).
pub(super) const P256_GX: [u64; 4] =
    [0xF4A1_3945_D898_C296, 0x7703_7D81_2DEB_33A0, 0xF8BC_E6E5_63A4_40F2, 0x6B17_D1F2_E12C_4247];
const P256_GY: [u64; 4] =
    [0xCBB6_4068_37BF_51F5, 0x2BCE_3357_6B31_5ECE, 0x8EE7_EB4A_7C0F_9E16, 0x4FE3_42E2_FE1A_7F9B];

// R mod p = 2^256 - p (Montgomery representation of 1).
const P256_R_MOD_P: [u64; 4] =
    [0x0000_0000_0000_0001, 0xFFFF_FFFF_0000_0000, 0xFFFF_FFFF_FFFF_FFFF, 0x0000_0000_FFFF_FFFE];

const fn u256_ge(a: [u64; 4], b: [u64; 4]) -> bool {
    let mut i = 4usize;
    while i > 0 {
        i -= 1;
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

const fn u256_sub_raw(a: [u64; 4], b: [u64; 4]) -> ([u64; 4], bool) {
    let mut out = [0u64; 4];
    let mut borrow = false;
    let mut i = 0usize;
    while i < 4 {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(borrow as u64);
        out[i] = d2;
        borrow = b1 || b2;
        i += 1;
    }
    (out, borrow)
}

const fn u256_add_raw(a: [u64; 4], b: [u64; 4]) -> ([u64; 4], bool) {
    let mut out = [0u64; 4];
    let mut carry = false;
    let mut i = 0usize;
    while i < 4 {
        let (s1, c1) = a[i].overflowing_add(b[i]);
        let (s2, c2) = s1.overflowing_add(carry as u64);
        out[i] = s2;
        carry = c1 || c2;
        i += 1;
    }
    (out, carry)
}

const fn fp_add_raw(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let (sum, carry) = u256_add_raw(a, b);
    if carry || u256_ge(sum, P256_P) { u256_sub_raw(sum, P256_P).0 } else { sum }
}

const fn p256_compute_r2_mod_p() -> [u64; 4] {
    let mut acc = P256_R_MOD_P;
    let mut i = 0usize;
    while i < 256 {
        acc = fp_add_raw(acc, acc);
        i += 1;
    }
    acc
}

// R^2 mod p (computed at compile time for Montgomery conversion).
const P256_R2_MOD_P: [u64; 4] = p256_compute_r2_mod_p();

/// Field element modulo `P256_P` stored in Montgomery form (`val * 2^256 mod p`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct P256Fp([u64; 4]);

impl P256Fp {
    const ZERO: Self = Self([0, 0, 0, 0]);
    pub(super) const ONE: Self = Self(P256_R_MOD_P);

    fn is_zero(self) -> bool {
        self.0 == [0, 0, 0, 0]
    }

    fn mont_reduce(mut t: [u64; 8]) -> Self {
        // Because P256_P[0] == 2^64 - 1, -P256_P[0]^(-1) mod 2^64 == 1, so m = t[i].
        let mut carry_hi = 0u64;
        for i in 0..4 {
            let m = t[i];
            let mut c = 0u128;
            for j in 0..4 {
                let v = u128::from(t[i + j]) + u128::from(m) * u128::from(P256_P[j]) + c;
                t[i + j] = v as u64;
                c = v >> 64;
            }
            for tk in &mut t[(i + 4)..8] {
                let v = u128::from(*tk) + c;
                *tk = v as u64;
                c = v >> 64;
            }
            carry_hi += c as u64;
        }
        let res = [t[4], t[5], t[6], t[7]];
        if carry_hi != 0 || u256_ge(res, P256_P) { Self(u256_sub_raw(res, P256_P).0) } else { Self(res) }
    }

    fn mul_raw(a: [u64; 4], b: [u64; 4]) -> [u64; 8] {
        let mut t = [0u64; 8];
        for i in 0..4 {
            let mut c = 0u128;
            for j in 0..4 {
                let v = u128::from(t[i + j]) + u128::from(a[i]) * u128::from(b[j]) + c;
                t[i + j] = v as u64;
                c = v >> 64;
            }
            t[i + 4] = c as u64;
        }
        t
    }

    pub(super) fn from_canonical(v: [u64; 4]) -> Self {
        Self::mont_reduce(Self::mul_raw(v, P256_R2_MOD_P))
    }

    pub(super) fn to_canonical(self) -> [u64; 4] {
        Self::mont_reduce([self.0[0], self.0[1], self.0[2], self.0[3], 0, 0, 0, 0]).0
    }

    fn from_be_bytes(bytes: &[u8; 32]) -> Option<Self> {
        let v = [
            u64::from_be_bytes(bytes[24..32].try_into().ok()?),
            u64::from_be_bytes(bytes[16..24].try_into().ok()?),
            u64::from_be_bytes(bytes[8..16].try_into().ok()?),
            u64::from_be_bytes(bytes[0..8].try_into().ok()?),
        ];
        if u256_ge(v, P256_P) {
            return None;
        }
        Some(Self::from_canonical(v))
    }

    fn to_be_bytes(self) -> [u8; 32] {
        let v = self.to_canonical();
        let mut out = [0u8; 32];
        out[0..8].copy_from_slice(&v[3].to_be_bytes());
        out[8..16].copy_from_slice(&v[2].to_be_bytes());
        out[16..24].copy_from_slice(&v[1].to_be_bytes());
        out[24..32].copy_from_slice(&v[0].to_be_bytes());
        out
    }

    fn add(self, rhs: Self) -> Self {
        Self(fp_add_raw(self.0, rhs.0))
    }

    fn sub(self, rhs: Self) -> Self {
        let (diff, borrow) = u256_sub_raw(self.0, rhs.0);
        if borrow { Self(u256_add_raw(diff, P256_P).0) } else { Self(diff) }
    }

    fn double(self) -> Self {
        self.add(self)
    }

    fn triple(self) -> Self {
        self.double().add(self)
    }

    pub(super) fn mul(self, rhs: Self) -> Self {
        Self::mont_reduce(Self::mul_raw(self.0, rhs.0))
    }

    fn sqr(self) -> Self {
        self.mul(self)
    }

    pub(super) fn inv(self) -> Self {
        let mut acc = Self::ONE;
        let mut base = self;
        for limb in P256_P_MINUS_2 {
            for bit in 0..64 {
                if ((limb >> bit) & 1) != 0 {
                    acc = acc.mul(base);
                }
                base = base.sqr();
            }
        }
        acc
    }
}

#[derive(Clone, Copy)]
pub(super) struct P256Jacobian {
    x: P256Fp,
    y: P256Fp,
    z: P256Fp,
}

impl P256Jacobian {
    const INFINITY: Self = Self { x: P256Fp::ZERO, y: P256Fp::ONE, z: P256Fp::ZERO };

    fn from_affine(x: P256Fp, y: P256Fp) -> Self {
        Self { x, y, z: P256Fp::ONE }
    }

    pub(super) fn generator() -> Self {
        Self::from_affine(P256Fp::from_canonical(P256_GX), P256Fp::from_canonical(P256_GY))
    }

    pub(super) fn is_infinity(self) -> bool {
        self.z.is_zero()
    }

    fn double(self) -> Self {
        if self.z.is_zero() || self.y.is_zero() {
            return Self::INFINITY;
        }
        // Optimized doubling for a = -3 (EFD dbl-2001-b).
        let delta = self.z.sqr();
        let gamma = self.y.sqr();
        let beta = self.x.mul(gamma);
        let alpha = self.x.sub(delta).mul(self.x.add(delta)).triple();
        let beta4 = beta.double().double();
        let beta8 = beta4.double();
        let x3 = alpha.sqr().sub(beta8);
        let z3 = self.y.add(self.z).sqr().sub(gamma).sub(delta);
        let gamma2_8 = gamma.sqr().double().double().double();
        let y3 = alpha.mul(beta4.sub(x3)).sub(gamma2_8);
        Self { x: x3, y: y3, z: z3 }
    }

    fn add(self, rhs: Self) -> Self {
        if self.is_infinity() {
            return rhs;
        }
        if rhs.is_infinity() {
            return self;
        }
        // General Jacobian addition (EFD add-2007-bl).
        let z1z1 = self.z.sqr();
        let z2z2 = rhs.z.sqr();
        let u1 = self.x.mul(z2z2);
        let u2 = rhs.x.mul(z1z1);
        let s1 = self.y.mul(rhs.z).mul(z2z2);
        let s2 = rhs.y.mul(self.z).mul(z1z1);
        if u1 == u2 {
            return if s1 == s2 { self.double() } else { Self::INFINITY };
        }
        let h = u2.sub(u1);
        let i = h.double().sqr();
        let j = h.mul(i);
        let r = s2.sub(s1).double();
        let v = u1.mul(i);
        let x3 = r.sqr().sub(j).sub(v.double());
        let y3 = r.mul(v.sub(x3)).sub(s1.mul(j).double());
        let z3 = self.z.add(rhs.z).sqr().sub(z1z1).sub(z2z2).mul(h);
        Self { x: x3, y: y3, z: z3 }
    }

    pub(super) fn to_affine(self) -> Option<([u8; 32], [u8; 32])> {
        if self.is_infinity() {
            return None;
        }
        let z_inv = self.z.inv();
        let z_inv2 = z_inv.sqr();
        let z_inv3 = z_inv2.mul(z_inv);
        let x = self.x.mul(z_inv2).to_be_bytes();
        let y = self.y.mul(z_inv3).to_be_bytes();
        Some((x, y))
    }
}

pub(super) fn p256_point_from_be_bytes(x_bytes: &[u8; 32], y_bytes: &[u8; 32]) -> Option<P256Jacobian> {
    let x = P256Fp::from_be_bytes(x_bytes)?;
    let y = P256Fp::from_be_bytes(y_bytes)?;
    // Verify y^2 == x^3 - 3x + b (mod p).
    let lhs = y.sqr();
    let b = P256Fp::from_canonical(P256_B);
    let rhs = x.sqr().mul(x).sub(x.triple()).add(b);
    if lhs != rhs {
        return None;
    }
    Some(P256Jacobian::from_affine(x, y))
}

pub(super) fn p256_scalar_mul(scalar_be: &[u8; 32], point: P256Jacobian) -> P256Jacobian {
    let mut acc = P256Jacobian::INFINITY;
    for &byte in scalar_be {
        for shift in (0..8).rev() {
            acc = acc.double();
            if ((byte >> shift) & 1) != 0 {
                acc = acc.add(point);
            }
        }
    }
    acc
}

pub(super) fn p256_derive_scalar(seed_32: &[u8; 32]) -> [u8; 32] {
    let mut v = [
        u64::from_be_bytes(seed_32[24..32].try_into().unwrap()),
        u64::from_be_bytes(seed_32[16..24].try_into().unwrap()),
        u64::from_be_bytes(seed_32[8..16].try_into().unwrap()),
        u64::from_be_bytes(seed_32[0..8].try_into().unwrap()),
    ];
    if u256_ge(v, P256_N) {
        v = u256_sub_raw(v, P256_N).0;
    }
    if v == [0, 0, 0, 0] {
        v[0] = 1;
    }
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&v[3].to_be_bytes());
    out[8..16].copy_from_slice(&v[2].to_be_bytes());
    out[16..24].copy_from_slice(&v[1].to_be_bytes());
    out[24..32].copy_from_slice(&v[0].to_be_bytes());
    out
}
