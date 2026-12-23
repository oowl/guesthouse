// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Event tag encoding for Kosm-Net.

const TAG_SHIFT: usize = 56;
const TAG_MASK: usize = (1usize << TAG_SHIFT) - 1;

pub(super) const TAG_STOP: usize = 1;
pub(super) const TAG_DOORBELL: usize = 2;
pub(super) const TAG_HOSTFWD_TCP: usize = 3;
pub(super) const TAG_HOSTFWD_UDP: usize = 4;
pub(super) const TAG_TCP_CONN: usize = 5;
pub(super) const TAG_UDP_NAT: usize = 6;
pub(super) const TAG_DNS_UDP: usize = 7;
pub(super) const TAG_ICMP_PING: usize = 8;

#[inline]
pub(super) const fn make_tag(kind: usize, id: usize) -> usize {
    (kind << TAG_SHIFT) | (id & TAG_MASK)
}

#[inline]
pub(super) const fn split_tag(tag: usize) -> (usize, usize) {
    (tag >> TAG_SHIFT, tag & TAG_MASK)
}
