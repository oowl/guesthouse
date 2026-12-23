// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM PrimeCell PL011 UART0 (`0x0900_0000`, GIC SPI 33) with line-buffered
//! `<run_dir>/console.log` capture, interactive `<run_dir>/serial.sock` Unix stream
//! server, and host-to-guest RX injection.

mod socket;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex};

use socket::SerialTxHub;
pub use socket::{MAX_CLIENT_TX_BUF, MAX_SERIAL_CLIENTS, Pl011SerialSocket};

use crate::layout::INTID_PL011;
use crate::traits::{IrqSink, MmioDevice};

// Register offsets (PL011 TRM Table 3-1).
const UARTDR: u64 = 0x000;
const UARTRSR_ECR: u64 = 0x004;
const UARTFR: u64 = 0x018;
const UARTILPR: u64 = 0x020;
const UARTIBRD: u64 = 0x024;
const UARTFBRD: u64 = 0x028;
const UARTLCR_H: u64 = 0x02c;
const UARTCR: u64 = 0x030;
const UARTIFLS: u64 = 0x034;
const UARTIMSC: u64 = 0x038;
const UARTRIS: u64 = 0x03c;
const UARTMIS: u64 = 0x040;
const UARTICR: u64 = 0x044;
const UARTDMACR: u64 = 0x048;

// Flag register bits (`UARTFR`).
const FR_RXFE: u32 = 1 << 4;
const FR_TXFF: u32 = 1 << 5;
const FR_RXFF: u32 = 1 << 6;
const FR_TXFE: u32 = 1 << 7;

// Interrupt bits (`UARTIMSC` / `UARTRIS` / `UARTMIS` / `UARTICR`).
const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;
const INT_RT: u32 = 1 << 6;
const INT_MASK_ALL: u32 = 0x7ff;

/// ARM PrimeCell Peripheral ID (0xFE0..0xFEC) and PrimeCell ID (0xFF0..0xFFC).
const PL011_IDS: [u8; 8] = [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

/// Maximum RX FIFO capacity (generous for host serial injection bursts).
const RX_FIFO_CAP: usize = 1024;
/// Flush TX buffer automatically once it reaches this byte count (or on `\n`).
const TX_FLUSH_THRESHOLD: usize = 256;
/// Default upper cap on `<run_dir>/console.log` growth (16 MiB) preventing host disk exhaustion.
pub const DEFAULT_CONSOLE_LOG_MAX_BYTES: u64 = 16 * 1024 * 1024;

struct Pl011Inner {
    rx_fifo: VecDeque<u8>,
    tx_buf: Vec<u8>,
    log_sink: Option<Box<dyn Write + Send>>,
    tx_hub: Option<Arc<SerialTxHub>>,
    bytes_written: u64,
    max_log_bytes: u64,
    log_capped: bool,
    rsr: u32,
    ilpr: u32,
    ibrd: u32,
    fbrd: u32,
    lcr_h: u32,
    cr: u32,
    ifls: u32,
    imsc: u32,
    ris: u32,
    dmacr: u32,
    irq_level: bool,
}

impl Pl011Inner {
    fn new(log_sink: Option<Box<dyn Write + Send>>, max_log_bytes: u64) -> Self {
        Self {
            rx_fifo: VecDeque::with_capacity(64),
            tx_buf: Vec::with_capacity(TX_FLUSH_THRESHOLD),
            log_sink,
            tx_hub: None,
            bytes_written: 0,
            max_log_bytes,
            log_capped: false,
            rsr: 0,
            ilpr: 0,
            ibrd: 0,
            fbrd: 0,
            lcr_h: 0,
            cr: 0x0300, // TXE | RXE enabled by default on reset
            ifls: 0x12, // 1/2 full TX and RX FIFO trigger levels
            imsc: 0,
            ris: INT_TX, // TX FIFO starts empty
            dmacr: 0,
            irq_level: false,
        }
    }

    fn flags(&self) -> u32 {
        let mut fr = FR_TXFE;
        if self.rx_fifo.is_empty() {
            fr |= FR_RXFE;
        }
        if self.rx_fifo.len() >= RX_FIFO_CAP {
            fr |= FR_RXFF;
        }
        // TX drains immediately, so FR_TXFF is never set.
        let _ = FR_TXFF;
        fr
    }

    fn flush_tx(&mut self) {
        if self.tx_buf.is_empty() {
            return;
        }
        if !self.log_capped
            && let Some(ref mut sink) = self.log_sink
        {
            let remaining = self.max_log_bytes.saturating_sub(self.bytes_written);
            if remaining == 0 {
                self.log_capped = true;
            } else {
                let take = (self.tx_buf.len() as u64).min(remaining) as usize;
                if sink.write_all(&self.tx_buf[..take]).is_ok() {
                    self.bytes_written += take as u64;
                }
                let _ = sink.flush();
                if take < self.tx_buf.len() || self.bytes_written >= self.max_log_bytes {
                    self.log_capped = true;
                }
            }
        }
        self.tx_buf.clear();
    }

    fn update_irq(&mut self, irq_sink: &dyn IrqSink) {
        let level = (self.ris & self.imsc) != 0;
        if level != self.irq_level {
            self.irq_level = level;
            let _ = irq_sink.set_spi(INTID_PL011, level);
        }
    }
}

/// ARM PrimeCell PL011 UART device.
pub struct Pl011 {
    irq_sink: Arc<dyn IrqSink>,
    inner: Mutex<Pl011Inner>,
}

impl Pl011 {
    /// Create a PL011 UART writing guest TX output to an optional log file path capped at
    /// [`DEFAULT_CONSOLE_LOG_MAX_BYTES`] (16 MiB).
    pub fn new(irq_sink: Arc<dyn IrqSink>, console_log: Option<&Path>) -> io::Result<Self> {
        Self::new_with_cap(irq_sink, console_log, DEFAULT_CONSOLE_LOG_MAX_BYTES)
    }

    /// Create a PL011 UART writing guest TX output to an optional log file path capped at
    /// `max_log_bytes` bytes, opened with `0600` permissions and `O_NOFOLLOW | O_CLOEXEC`.
    /// Output is added to what the file holds: a guest that restarts gets a new process, and what
    /// it said before is still wanted. Whoever starts the machine removes the last run's file.
    pub fn new_with_cap(
        irq_sink: Arc<dyn IrqSink>,
        console_log: Option<&Path>,
        mut max_log_bytes: u64,
    ) -> io::Result<Self> {
        let sink: Option<Box<dyn Write + Send>> = match console_log {
            Some(path) => {
                let file: File = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(path)?;
                file.set_permissions(Permissions::from_mode(0o600))?;
                max_log_bytes = max_log_bytes.saturating_sub(file.metadata()?.len());
                Some(Box::new(file))
            }
            None => None,
        };
        Ok(Self::with_writer_and_cap(irq_sink, sink, max_log_bytes))
    }

    /// Create a PL011 UART backed by an arbitrary [`Write`] sink (e.g. for tests).
    pub fn with_writer(irq_sink: Arc<dyn IrqSink>, writer: Option<Box<dyn Write + Send>>) -> Self {
        Self::with_writer_and_cap(irq_sink, writer, DEFAULT_CONSOLE_LOG_MAX_BYTES)
    }

    /// Create a PL011 UART backed by an arbitrary [`Write`] sink capped at `max_log_bytes`.
    pub fn with_writer_and_cap(
        irq_sink: Arc<dyn IrqSink>,
        writer: Option<Box<dyn Write + Send>>,
        max_log_bytes: u64,
    ) -> Self {
        Self { irq_sink, inner: Mutex::new(Pl011Inner::new(writer, max_log_bytes)) }
    }

    /// Attach a quiescent interactive Unix stream socket server (`<run_dir>/serial.sock`)
    /// providing non-blocking bidirectional console I/O independent of `console_log`.
    pub fn attach_socket(self: &Arc<Self>, socket_path: &Path) -> io::Result<Pl011SerialSocket> {
        socket::attach_serial_socket(self, socket_path)
    }

    fn has_tx_hub(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).tx_hub.is_some()
    }

    fn install_tx_hub(&self, hub: Arc<SerialTxHub>) -> io::Result<()> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.tx_hub.is_some() {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "a serial socket is already attached to this PL011",
            ));
        }
        st.tx_hub = Some(hub);
        Ok(())
    }

    fn detach_tx_hub(&self, hub: &Arc<SerialTxHub>) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.tx_hub.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, hub)) {
            st.tx_hub = None;
        }
    }

    /// Inject host bytes into the guest RX FIFO and assert SPI 33 if `RXIM` is unmasked.
    pub fn inject_rx(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &b in bytes {
            if st.rx_fifo.len() < RX_FIFO_CAP {
                st.rx_fifo.push_back(b);
            }
        }
        if !st.rx_fifo.is_empty() {
            st.ris |= INT_RX | INT_RT;
            st.update_irq(self.irq_sink.as_ref());
        }
    }

    /// Number of unread bytes currently queued in the guest RX FIFO.
    pub fn rx_pending(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).rx_fifo.len()
    }

    /// Flush any buffered guest TX output to the underlying log sink.
    pub fn flush(&self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.flush_tx();
    }
}

/// Translate a QEMU `qcode` key name into ANSI/VT100 serial bytes for pre-OS UEFI console input
/// (`ArmVirtQemu` `TerminalDxe` reads PL011 RX bytes when Kosm-Input is not yet active).
pub fn uefi_qcode_to_bytes(qcode: &str) -> Option<&'static [u8]> {
    match qcode.trim().to_ascii_lowercase().as_str() {
        "spc" | "space" => Some(b" "),
        "ret" | "enter" | "return" | "kp_enter" => Some(b"\r"),
        "esc" | "escape" => Some(b"\x1b"),
        "tab" => Some(b"\t"),
        "backspace" => Some(b"\x08"),
        "up" => Some(b"\x1b[A"),
        "down" => Some(b"\x1b[B"),
        "right" => Some(b"\x1b[C"),
        "left" => Some(b"\x1b[D"),
        "home" => Some(b"\x1b[H"),
        "end" => Some(b"\x1b[F"),
        "delete" | "del" => Some(b"\x1b[3~"),
        "pgup" | "pageup" | "page_up" => Some(b"\x1b[5~"),
        "pgdn" | "pagedown" | "page_down" => Some(b"\x1b[6~"),
        "f1" => Some(b"\x1bOP"),
        "f2" => Some(b"\x1bOQ"),
        "f3" => Some(b"\x1bOR"),
        "f4" => Some(b"\x1bOS"),
        "f5" => Some(b"\x1b[15~"),
        "f6" => Some(b"\x1b[17~"),
        "f7" => Some(b"\x1b[18~"),
        "f8" => Some(b"\x1b[19~"),
        "f9" => Some(b"\x1b[20~"),
        "f10" => Some(b"\x1b[21~"),
        "f11" => Some(b"\x1b[23~"),
        "f12" => Some(b"\x1b[24~"),
        "a" => Some(b"a"),
        "b" => Some(b"b"),
        "c" => Some(b"c"),
        "d" => Some(b"d"),
        "e" => Some(b"e"),
        "f" => Some(b"f"),
        "g" => Some(b"g"),
        "h" => Some(b"h"),
        "i" => Some(b"i"),
        "j" => Some(b"j"),
        "k" => Some(b"k"),
        "l" => Some(b"l"),
        "m" => Some(b"m"),
        "n" => Some(b"n"),
        "o" => Some(b"o"),
        "p" => Some(b"p"),
        "q" => Some(b"q"),
        "r" => Some(b"r"),
        "s" => Some(b"s"),
        "t" => Some(b"t"),
        "u" => Some(b"u"),
        "v" => Some(b"v"),
        "w" => Some(b"w"),
        "x" => Some(b"x"),
        "y" => Some(b"y"),
        "z" => Some(b"z"),
        "0" | "kp_0" => Some(b"0"),
        "1" | "kp_1" => Some(b"1"),
        "2" | "kp_2" => Some(b"2"),
        "3" | "kp_3" => Some(b"3"),
        "4" | "kp_4" => Some(b"4"),
        "5" | "kp_5" => Some(b"5"),
        "6" | "kp_6" => Some(b"6"),
        "7" | "kp_7" => Some(b"7"),
        "8" | "kp_8" => Some(b"8"),
        "9" | "kp_9" => Some(b"9"),
        "minus" | "kp_subtract" => Some(b"-"),
        "equal" | "kp_equals" => Some(b"="),
        "kp_add" => Some(b"+"),
        "kp_multiply" => Some(b"*"),
        "bracket_left" => Some(b"["),
        "bracket_right" => Some(b"]"),
        "backslash" => Some(b"\\"),
        "semicolon" => Some(b";"),
        "apostrophe" => Some(b"'"),
        "grave_accent" => Some(b"`"),
        "comma" | "kp_comma" => Some(b","),
        "dot" | "kp_decimal" => Some(b"."),
        "slash" | "kp_divide" => Some(b"/"),
        "less" => Some(b"<"),
        _ => None,
    }
}

/// Translate a Linux evdev `KEY_*` code into ANSI/VT100 serial bytes for pre-OS UEFI console input.
pub fn uefi_evdev_to_bytes(code: u16) -> Option<&'static [u8]> {
    match code {
        1 => Some(b"\x1b"),
        2 | 79 => Some(b"1"),
        3 | 80 => Some(b"2"),
        4 | 81 => Some(b"3"),
        5 | 75 => Some(b"4"),
        6 | 76 => Some(b"5"),
        7 | 77 => Some(b"6"),
        8 | 71 => Some(b"7"),
        9 | 72 => Some(b"8"),
        10 | 73 => Some(b"9"),
        11 | 82 => Some(b"0"),
        12 | 74 => Some(b"-"),
        13 | 117 => Some(b"="),
        14 => Some(b"\x08"),
        15 => Some(b"\t"),
        16 => Some(b"q"),
        17 => Some(b"w"),
        18 => Some(b"e"),
        19 => Some(b"r"),
        20 => Some(b"t"),
        21 => Some(b"y"),
        22 => Some(b"u"),
        23 => Some(b"i"),
        24 => Some(b"o"),
        25 => Some(b"p"),
        26 => Some(b"["),
        27 => Some(b"]"),
        28 | 96 => Some(b"\r"),
        30 => Some(b"a"),
        31 => Some(b"s"),
        32 => Some(b"d"),
        33 => Some(b"f"),
        34 => Some(b"g"),
        35 => Some(b"h"),
        36 => Some(b"j"),
        37 => Some(b"k"),
        38 => Some(b"l"),
        39 => Some(b";"),
        40 => Some(b"'"),
        41 => Some(b"`"),
        43 => Some(b"\\"),
        44 => Some(b"z"),
        45 => Some(b"x"),
        46 => Some(b"c"),
        47 => Some(b"v"),
        48 => Some(b"b"),
        49 => Some(b"n"),
        50 => Some(b"m"),
        51 | 121 => Some(b","),
        52 | 83 => Some(b"."),
        53 | 98 => Some(b"/"),
        55 => Some(b"*"),
        57 => Some(b" "),
        59 => Some(b"\x1bOP"),
        60 => Some(b"\x1bOQ"),
        61 => Some(b"\x1bOR"),
        62 => Some(b"\x1bOS"),
        63 => Some(b"\x1b[15~"),
        64 => Some(b"\x1b[17~"),
        65 => Some(b"\x1b[18~"),
        66 => Some(b"\x1b[19~"),
        67 => Some(b"\x1b[20~"),
        68 => Some(b"\x1b[21~"),
        78 => Some(b"+"),
        86 => Some(b"<"),
        87 => Some(b"\x1b[23~"),
        88 => Some(b"\x1b[24~"),
        102 => Some(b"\x1b[H"),
        103 => Some(b"\x1b[A"),
        104 => Some(b"\x1b[5~"),
        105 => Some(b"\x1b[D"),
        106 => Some(b"\x1b[C"),
        107 => Some(b"\x1b[F"),
        108 => Some(b"\x1b[B"),
        109 => Some(b"\x1b[6~"),
        111 => Some(b"\x1b[3~"),
        _ => None,
    }
}

impl Drop for Pl011 {
    fn drop(&mut self) {
        if let Ok(mut st) = self.inner.lock() {
            st.flush_tx();
        }
    }
}

impl MmioDevice for Pl011 {
    fn read(&self, offset: u64, _size: usize) -> u64 {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let val: u32 = match offset {
            UARTDR => {
                let byte = st.rx_fifo.pop_front().unwrap_or(0);
                if st.rx_fifo.is_empty() {
                    st.ris &= !(INT_RX | INT_RT);
                    st.update_irq(self.irq_sink.as_ref());
                }
                u32::from(byte)
            }
            UARTRSR_ECR => st.rsr,
            UARTFR => st.flags(),
            UARTILPR => st.ilpr,
            UARTIBRD => st.ibrd,
            UARTFBRD => st.fbrd,
            UARTLCR_H => st.lcr_h,
            UARTCR => st.cr,
            UARTIFLS => st.ifls,
            UARTIMSC => st.imsc,
            UARTRIS => st.ris,
            UARTMIS => st.ris & st.imsc,
            UARTDMACR => st.dmacr,
            0xfe0..=0xffc if offset.is_multiple_of(4) => {
                let idx = ((offset - 0xfe0) >> 2) as usize;
                u32::from(PL011_IDS[idx])
            }
            _ => 0,
        };
        u64::from(val)
    }

    fn write(&self, offset: u64, _size: usize, value: u64) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let v = value as u32;
        match offset {
            UARTDR => {
                let byte = (v & 0xff) as u8;
                if !st.log_capped && st.log_sink.is_some() {
                    st.tx_buf.push(byte);
                    if byte == b'\n' || st.tx_buf.len() >= TX_FLUSH_THRESHOLD {
                        st.flush_tx();
                    }
                }
                if let Some(ref hub) = st.tx_hub {
                    hub.push_tx_byte(byte);
                }
                st.ris |= INT_TX;
                st.update_irq(self.irq_sink.as_ref());
            }
            UARTRSR_ECR => {
                st.rsr = 0;
            }
            UARTILPR => st.ilpr = v & 0xff,
            UARTIBRD => st.ibrd = v & 0xffff,
            UARTFBRD => st.fbrd = v & 0x3f,
            UARTLCR_H => {
                // Flushing RX FIFO when FEN transitions 1 -> 0 matches hardware.
                if (st.lcr_h & 0x10) != 0 && (v & 0x10) == 0 {
                    st.rx_fifo.clear();
                    st.ris &= !(INT_RX | INT_RT);
                }
                st.lcr_h = v & 0xff;
                st.update_irq(self.irq_sink.as_ref());
            }
            UARTCR => st.cr = v & 0xffff,
            UARTIFLS => st.ifls = v & 0x3f,
            UARTIMSC => {
                st.imsc = v & INT_MASK_ALL;
                st.update_irq(self.irq_sink.as_ref());
            }
            UARTICR => {
                st.ris &= !(v & INT_MASK_ALL);
                st.update_irq(self.irq_sink.as_ref());
            }
            UARTDMACR => st.dmacr = v & 0x7,
            _ => {}
        }
    }

    fn name(&self) -> &'static str {
        "pl011"
    }
}
