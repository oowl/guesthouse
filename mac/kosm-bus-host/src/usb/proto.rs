// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Length-prefixed binary wire protocol for `usb-helper` (`guesthouse-vmm` <-> `guesthouse-kosm-helper`).

use std::io::{self, ErrorKind, Read, Write};

use super::{UsbDeviceSpeed, UsbEvent, UsbTransferReply};

/// Hard ceiling for a single length-prefixed `usb-helper` message (4 MiB).
pub const MAX_USB_MSG_BYTES: usize = 4 * 1024 * 1024;

/// Non-EP0 request overhead is opcode, handle, endpoint, IN limit and OUT length.
/// A Data reply needs an opcode and length, and in an event also its opcode, handle and endpoint. The outer
/// frame length is separate.
pub const MAX_USB_TRANSFER_PAYLOAD_BYTES: usize = MAX_USB_MSG_BYTES - (2 + 3 * size_of::<u32>());
/// Control requests carry an eight-byte setup packet, handle, opcode and OUT length.
pub const MAX_USB_CONTROL_PAYLOAD_BYTES: usize = MAX_USB_MSG_BYTES - (1 + 8 + 2 * size_of::<u32>());

// Request opcodes.
const REQ_OPEN: u8 = 1;
const REQ_CLOSE: u8 = 2;
const REQ_RESET: u8 = 3;
const REQ_CONTROL: u8 = 4;
const REQ_TRANSFER: u8 = 5;
const REQ_CANCEL: u8 = 6;
const REQ_WAIT: u8 = 7;
const REQ_KICK: u8 = 8;

// Response opcodes.
const RSP_OPENED: u8 = 1;
const RSP_OK: u8 = 2;
const RSP_DATA: u8 = 3;
const RSP_NAK: u8 = 4;
const RSP_STALL: u8 = 5;
const RSP_ERR: u8 = 6;
const RSP_PENDING: u8 = 7;
const RSP_GONE: u8 = 8;
const RSP_DONE: u8 = 9;
const RSP_UNPLUGGED: u8 = 10;
const RSP_IDLE: u8 = 11;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbRequest {
    Open {
        device_id: String,
        vendor_id: u16,
        product_id: u16,
    },
    Close {
        handle: u32,
    },
    Reset {
        handle: u32,
    },
    Control {
        handle: u32,
        setup: [u8; 8],
        data_out: Vec<u8>,
    },
    Transfer {
        handle: u32,
        ep_addr: u8,
        data_out: Vec<u8>,
        max_in_len: u32,
    },
    Cancel {
        handle: u32,
        ep_addr: u8,
        keep: bool,
    },
    /// Answered with the next [`UsbEvent`], or `Idle` after `millis` or when another request arrives.
    Wait {
        millis: u32,
    },
    /// Ends a `Wait`. It has no answer of its own.
    Kick,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbResponse {
    Opened { handle: u32, speed: UsbDeviceSpeed },
    Ok,
    Data(Vec<u8>),
    Nak,
    Stall,
    Err(String),
    Pending,
    Gone,
    Event(UsbEvent),
}

impl UsbRequest {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        match self {
            Self::Open { device_id, vendor_id, product_id } => {
                let id_b = device_id.as_bytes();
                let id_len = u16::try_from(id_b.len())
                    .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "device_id too long"))?;
                buf.push(REQ_OPEN);
                buf.extend_from_slice(&vendor_id.to_le_bytes());
                buf.extend_from_slice(&product_id.to_le_bytes());
                buf.extend_from_slice(&id_len.to_le_bytes());
                buf.extend_from_slice(id_b);
            }
            Self::Close { handle } => {
                buf.push(REQ_CLOSE);
                buf.extend_from_slice(&handle.to_le_bytes());
            }
            Self::Reset { handle } => {
                buf.push(REQ_RESET);
                buf.extend_from_slice(&handle.to_le_bytes());
            }
            Self::Control { handle, setup, data_out } => {
                let len = u32::try_from(data_out.len())
                    .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "control payload too large"))?;
                buf.push(REQ_CONTROL);
                buf.extend_from_slice(&handle.to_le_bytes());
                buf.extend_from_slice(setup);
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(data_out);
            }
            Self::Transfer { handle, ep_addr, data_out, max_in_len } => {
                let len = u32::try_from(data_out.len())
                    .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "transfer payload too large"))?;
                buf.push(REQ_TRANSFER);
                buf.extend_from_slice(&handle.to_le_bytes());
                buf.push(*ep_addr);
                buf.extend_from_slice(&max_in_len.to_le_bytes());
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(data_out);
            }
            Self::Cancel { handle, ep_addr, keep } => {
                buf.push(REQ_CANCEL);
                buf.extend_from_slice(&handle.to_le_bytes());
                buf.extend_from_slice(&[*ep_addr, u8::from(*keep)]);
            }
            Self::Wait { millis } => {
                buf.push(REQ_WAIT);
                buf.extend_from_slice(&millis.to_le_bytes());
            }
            Self::Kick => buf.push(REQ_KICK),
        }
        if buf.len() > MAX_USB_MSG_BYTES {
            return Err(io::Error::new(ErrorKind::InvalidInput, "USB RPC request exceeds 4 MiB cap"));
        }
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut r = Cursor::new(bytes);
        match r.u8()? {
            REQ_OPEN => {
                let vendor_id = r.u16()?;
                let product_id = r.u16()?;
                let id_len = r.u16()? as usize;
                let id_bytes = r.slice(id_len)?;
                let device_id = std::str::from_utf8(id_bytes)
                    .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid UTF-8 device_id"))?
                    .to_owned();
                Ok(Self::Open { device_id, vendor_id, product_id })
            }
            REQ_CLOSE => Ok(Self::Close { handle: r.u32()? }),
            REQ_RESET => Ok(Self::Reset { handle: r.u32()? }),
            REQ_CONTROL => {
                let handle = r.u32()?;
                let mut setup = [0u8; 8];
                setup.copy_from_slice(r.slice(8)?);
                let len = r.u32()? as usize;
                let data_out = r.slice(len)?.to_vec();
                Ok(Self::Control { handle, setup, data_out })
            }
            REQ_TRANSFER => {
                let handle = r.u32()?;
                let ep_addr = r.u8()?;
                let max_in_len = r.u32()?;
                let len = r.u32()? as usize;
                let data_out = r.slice(len)?.to_vec();
                Ok(Self::Transfer { handle, ep_addr, data_out, max_in_len })
            }
            REQ_CANCEL => Ok(Self::Cancel { handle: r.u32()?, ep_addr: r.u8()?, keep: r.u8()? != 0 }),
            REQ_WAIT => Ok(Self::Wait { millis: r.u32()? }),
            REQ_KICK => Ok(Self::Kick),
            op => Err(io::Error::new(ErrorKind::InvalidData, format!("unknown USB request opcode {op}"))),
        }
    }
}

impl UsbResponse {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        match self {
            Self::Opened { handle, speed } => {
                buf.push(RSP_OPENED);
                buf.extend_from_slice(&handle.to_le_bytes());
                buf.push(*speed as u8);
            }
            Self::Ok => buf.push(RSP_OK),
            Self::Data(data) => {
                let len = u32::try_from(data.len())
                    .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "data response too large"))?;
                buf.push(RSP_DATA);
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(data);
            }
            Self::Nak => buf.push(RSP_NAK),
            Self::Stall => buf.push(RSP_STALL),
            Self::Err(msg) => {
                let b = msg.as_bytes();
                let len = b.len().min(65535);
                buf.push(RSP_ERR);
                buf.extend_from_slice(&(len as u16).to_le_bytes());
                buf.extend_from_slice(&b[..len]);
            }
            Self::Pending => buf.push(RSP_PENDING),
            Self::Gone => buf.push(RSP_GONE),
            Self::Event(UsbEvent::Done { handle, ep_addr, reply }) => {
                buf.push(RSP_DONE);
                buf.extend_from_slice(&handle.to_le_bytes());
                buf.push(*ep_addr);
                match reply {
                    UsbTransferReply::Data(data) => {
                        buf.push(RSP_DATA);
                        buf.extend_from_slice(data);
                    }
                    // A transfer that is still open has not ended, so what else there is failed.
                    _ => buf.push(RSP_STALL),
                }
            }
            Self::Event(UsbEvent::Unplugged { handle }) => {
                buf.push(RSP_UNPLUGGED);
                buf.extend_from_slice(&handle.to_le_bytes());
            }
            Self::Event(UsbEvent::Idle) => buf.push(RSP_IDLE),
        }
        if buf.len() > MAX_USB_MSG_BYTES {
            return Err(io::Error::new(ErrorKind::InvalidInput, "USB RPC response exceeds 4 MiB cap"));
        }
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut r = Cursor::new(bytes);
        match r.u8()? {
            RSP_OPENED => Ok(Self::Opened { handle: r.u32()?, speed: UsbDeviceSpeed::from_wire(r.u8()?) }),
            RSP_OK => Ok(Self::Ok),
            RSP_DATA => {
                let len = r.u32()? as usize;
                Ok(Self::Data(r.slice(len)?.to_vec()))
            }
            RSP_NAK => Ok(Self::Nak),
            RSP_STALL => Ok(Self::Stall),
            RSP_ERR => {
                let len = r.u16()? as usize;
                let msg = String::from_utf8_lossy(r.slice(len)?).into_owned();
                Ok(Self::Err(msg))
            }
            RSP_PENDING => Ok(Self::Pending),
            RSP_GONE => Ok(Self::Gone),
            RSP_DONE => {
                let (handle, ep_addr) = (r.u32()?, r.u8()?);
                let reply = match r.u8()? {
                    RSP_DATA => UsbTransferReply::Data(r.rest().to_vec()),
                    RSP_STALL => UsbTransferReply::Stall,
                    op => {
                        let said = format!("unknown end of a USB transfer {op}");
                        return Err(io::Error::new(ErrorKind::InvalidData, said));
                    }
                };
                Ok(Self::Event(UsbEvent::Done { handle, ep_addr, reply }))
            }
            RSP_UNPLUGGED => Ok(Self::Event(UsbEvent::Unplugged { handle: r.u32()? })),
            RSP_IDLE => Ok(Self::Event(UsbEvent::Idle)),
            op => Err(io::Error::new(ErrorKind::InvalidData, format!("unknown USB response opcode {op}"))),
        }
    }
}

pub fn write_frame<W: Write>(w: &mut W, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_USB_MSG_BYTES {
        return Err(io::Error::new(ErrorKind::InvalidInput, "frame exceeds 4 MiB cap"));
    }
    // write_all retries interrupted writes without replaying bytes from a partial write.
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(payload)?;
    loop {
        match w.flush() {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_USB_MSG_BYTES {
        return Err(io::Error::new(ErrorKind::InvalidData, format!("invalid USB frame length {len}")));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn slice(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "cursor overflow"))?;
        if end > self.data.len() {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "truncated USB RPC frame"));
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn rest(&mut self) -> &'a [u8] {
        let s = &self.data[self.pos..];
        self.pos = self.data.len();
        s
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.slice(1)?[0])
    }

    fn u16(&mut self) -> io::Result<u16> {
        let b = self.slice(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> io::Result<u32> {
        let b = self.slice(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}
