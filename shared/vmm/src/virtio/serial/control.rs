// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The messages of the control queues, with which both sides tell the other about their ports.

use std::collections::VecDeque;
use std::sync::Arc;

pub(super) const DEVICE_READY: u16 = 0;
pub(super) const PORT_ADD: u16 = 1;
pub(super) const PORT_READY: u16 = 3;
pub(super) const PORT_OPEN: u16 = 6;
pub(super) const PORT_NAME: u16 = 7;

/// `id: le32`, `event: le16`, `value: le16`.
pub(super) const HEADER_LEN: usize = 8;
/// A guest that has us say more than it takes gets no further answer until it has taken some. One message
/// from it is answered by one or two for each port at most.
const MOST_WAITING: usize = 128;

/// A message from the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Said {
    pub port: u32,
    pub event: u16,
    pub value: u16,
}

impl Said {
    pub fn parse(bytes: [u8; HEADER_LEN]) -> Self {
        let [a, b, c, d, e, f, g, h] = bytes;
        Self {
            port: u32::from_le_bytes([a, b, c, d]),
            event: u16::from_le_bytes([e, f]),
            value: u16::from_le_bytes([g, h]),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Message {
    port: u32,
    event: u16,
    value: u16,
    name: Option<Arc<str>>,
}

/// What the guest has yet to be told.
#[derive(Default)]
pub(super) struct ToGuest(VecDeque<Message>);

impl ToGuest {
    pub fn has_room(&self) -> bool {
        self.0.len() < MOST_WAITING
    }

    pub fn add_port(&mut self, port: u32) {
        self.0.push_back(Message { port, event: PORT_ADD, value: 1, name: None });
    }

    pub fn name_port(&mut self, port: u32, name: &Arc<str>) {
        self.0.push_back(Message { port, event: PORT_NAME, value: 1, name: Some(Arc::clone(name)) });
    }

    /// A client can come and go for as long as the guest takes nothing. Of what waits for a port, the
    /// guest needs one hang-up and how it stands now.
    pub fn open_port(&mut self, port: u32, open: bool) {
        let waits = |m: &Message| m.port == port && m.event == PORT_OPEN;
        let last = self.0.iter().rposition(waits);
        match last {
            Some(last) if self.0[last].value == u16::from(open) => {}
            Some(last) if self.0.iter().filter(|m| waits(m)).count() > 1 => {
                self.0.remove(last);
            }
            _ => self.0.push_back(Message { port, event: PORT_OPEN, value: open.into(), name: None }),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The next message as the guest reads it. A name ends with a nul, as QEMU's does.
    pub fn pop(&mut self) -> Option<Vec<u8>> {
        let message = self.0.pop_front()?;
        let mut bytes = Vec::with_capacity(HEADER_LEN);
        bytes.extend_from_slice(&message.port.to_le_bytes());
        bytes.extend_from_slice(&message.event.to_le_bytes());
        bytes.extend_from_slice(&message.value.to_le_bytes());
        if let Some(name) = message.name {
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(0);
        }
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(mut waiting: ToGuest) -> Vec<Said> {
        std::iter::from_fn(|| waiting.pop())
            .map(|bytes| Said::parse(bytes[..HEADER_LEN].try_into().unwrap()))
            .collect()
    }

    #[test]
    fn a_client_that_comes_and_goes_keeps_the_queue_short_and_its_end_true() {
        for toggles in 1..9 {
            let mut waiting = ToGuest::default();
            waiting.open_port(2, true);
            for at in 0..toggles {
                waiting.open_port(1, at % 2 == 0);
            }
            let ones: Vec<u16> =
                all(waiting).into_iter().filter(|said| said.port == 1).map(|said| said.value).collect();
            assert!(ones.len() <= 2, "{toggles}: {ones:?}");
            assert_eq!(ones.last(), Some(&u16::from(toggles % 2 == 1)), "{toggles}: {ones:?}");
        }
    }

    #[test]
    fn a_name_ends_with_a_nul() {
        let mut waiting = ToGuest::default();
        waiting.name_port(3, &"ab".into());
        assert_eq!(waiting.pop().unwrap(), [3, 0, 0, 0, 7, 0, 1, 0, b'a', b'b', 0]);
        assert!(waiting.pop().is_none());
    }
}
