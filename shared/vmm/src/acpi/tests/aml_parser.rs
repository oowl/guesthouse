// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Recursive AML structural parser for end-to-end DSDT verification.

use std::collections::BTreeMap;

use super::acpi_sum;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ParsedField {
    pub(super) region: String,
    pub(super) flags: u8,
    pub(super) entries: Vec<(String, usize)>,
}

#[derive(Debug, Default)]
pub(super) struct ParsedAmlSummary {
    pub(super) devices: Vec<String>,
    pub(super) methods: Vec<(String, u8)>,
    pub(super) op_regions: Vec<(String, u8, u64, u64)>,
    pub(super) fields: Vec<ParsedField>,
    pub(super) string_names: BTreeMap<String, String>,
    pub(super) int_names: BTreeMap<String, u64>,
    pub(super) buffer_names: BTreeMap<String, Vec<u8>>,
    pub(super) resource_templates: BTreeMap<String, Vec<u8>>,
    pub(super) prt_entries: Vec<(u64, u64, String, u64)>,
    pub(super) notifies: Vec<(String, u64)>,
    pub(super) method_returns: BTreeMap<String, u64>,
}

pub(super) struct AmlCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> AmlCursor<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(super) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn peek(&self) -> u8 {
        self.data[self.pos]
    }

    fn take(&mut self) -> u8 {
        let b = self.data[self.pos];
        self.pos += 1;
        b
    }

    fn take_slice(&mut self, n: usize) -> &'a [u8] {
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        s
    }

    fn read_pkg_length(&mut self, include_self: bool) -> usize {
        let start = self.pos;
        let lead = self.take();
        let follow = usize::from(lead >> 6);
        let val = if follow == 0 {
            usize::from(lead & 0x3F)
        } else {
            assert_eq!(lead & 0x30, 0, "reserved PkgLength bits set at offset {start}");
            let mut acc = usize::from(lead & 0x0F);
            for i in 0..follow {
                acc |= usize::from(self.take()) << (4 + 8 * i);
            }
            acc
        };
        if include_self {
            let hdr_len = 1 + follow;
            assert!(val >= hdr_len, "PkgLength {val} smaller than header {hdr_len}");
            val - hdr_len
        } else {
            val
        }
    }

    fn read_nameseg(&mut self) -> String {
        let raw = self.take_slice(4);
        std::str::from_utf8(raw).expect("non-ASCII NameSeg").to_owned()
    }

    fn read_namestring(&mut self) -> String {
        let mut out = String::new();
        while self.remaining() > 0 && (self.peek() == b'\\' || self.peek() == b'^') {
            out.push(self.take() as char);
        }
        match self.peek() {
            0x00 => {
                self.take();
            }
            0x2E => {
                self.take();
                out.push_str(&self.read_nameseg());
                out.push('.');
                out.push_str(&self.read_nameseg());
            }
            0x2F => {
                self.take();
                let count = usize::from(self.take());
                for i in 0..count {
                    if i > 0 {
                        out.push('.');
                    }
                    out.push_str(&self.read_nameseg());
                }
            }
            _ => out.push_str(&self.read_nameseg()),
        }
        out
    }

    fn read_int(&mut self) -> u64 {
        match self.take() {
            0x00 => 0,
            0x01 => 1,
            0x0A => u64::from(self.take()),
            0x0B => u64::from(u16::from_le_bytes(self.take_slice(2).try_into().unwrap())),
            0x0C => u64::from(u32::from_le_bytes(self.take_slice(4).try_into().unwrap())),
            0x0E => u64::from_le_bytes(self.take_slice(8).try_into().unwrap()),
            other => panic!("expected AML integer opcode, got 0x{other:02x}"),
        }
    }

    fn read_string(&mut self) -> String {
        assert_eq!(self.take(), 0x0D);
        let start = self.pos;
        while self.take() != 0 {}
        std::str::from_utf8(&self.data[start..self.pos - 1]).unwrap().to_owned()
    }

    fn read_buffer(&mut self) -> Vec<u8> {
        assert_eq!(self.take(), 0x11);
        let payload_len = self.read_pkg_length(true);
        let end = self.pos + payload_len;
        let declared_len = self.read_int() as usize;
        let bytes = self.take_slice(end - self.pos).to_vec();
        assert_eq!(bytes.len(), declared_len, "DefBuffer size mismatch");
        bytes
    }

    fn parse_term_arg(&mut self) {
        match self.peek() {
            0x00 | 0x01 | 0x0A | 0x0B | 0x0C | 0x0E => {
                let _ = self.read_int();
            }
            0x0D => {
                let _ = self.read_string();
            }
            0x11 => {
                let _ = self.read_buffer();
            }
            0x60..=0x6F => {
                self.take(); // Local0..7 or Arg0..6
            }
            0x7B | 0x7D => {
                self.take(); // And / Or
                self.parse_term_arg();
                self.parse_term_arg();
                self.parse_target();
            }
            0x92 => {
                self.take(); // LNot
                self.parse_term_arg();
            }
            0x93 => {
                self.take(); // LEqual
                self.parse_term_arg();
                self.parse_term_arg();
            }
            _ => {
                let _ = self.read_namestring();
            }
        }
    }

    fn parse_target(&mut self) {
        match self.peek() {
            0x00 => {
                self.take(); // NullName
            }
            0x60..=0x6F => {
                self.take(); // Local / Arg
            }
            _ => {
                let _ = self.read_namestring();
            }
        }
    }

    pub(super) fn parse_block(&mut self, end: usize, scope: &str, out: &mut ParsedAmlSummary) {
        while self.pos < end {
            let op = self.take();
            match op {
                0x10 => {
                    // ScopeOp
                    let payload_len = self.read_pkg_length(true);
                    let sub_end = self.pos + payload_len;
                    let name = self.read_namestring();
                    let next_scope = if name.starts_with('\\') { name } else { format!("{scope}.{name}") };
                    self.parse_block(sub_end, &next_scope, out);
                    assert_eq!(self.pos, sub_end, "Scope {next_scope} did not end cleanly");
                }
                0x5B => {
                    let ext = self.take();
                    match ext {
                        0x82 => {
                            // DeviceOp
                            let payload_len = self.read_pkg_length(true);
                            let sub_end = self.pos + payload_len;
                            let name = self.read_namestring();
                            let dev_path = format!("{scope}.{name}");
                            out.devices.push(dev_path.clone());
                            self.parse_block(sub_end, &dev_path, out);
                            assert_eq!(self.pos, sub_end, "Device {dev_path} length mismatch");
                        }
                        0x80 => {
                            // OpRegionOp
                            let name = self.read_namestring();
                            let space = self.take();
                            let off = self.read_int();
                            let len = self.read_int();
                            out.op_regions.push((format!("{scope}.{name}"), space, off, len));
                        }
                        0x81 => {
                            // FieldOp
                            let payload_len = self.read_pkg_length(true);
                            let sub_end = self.pos + payload_len;
                            let region = self.read_namestring();
                            let flags = self.take();
                            let mut entries = Vec::new();
                            while self.pos < sub_end {
                                let fname = self.read_nameseg();
                                let bits = self.read_pkg_length(false);
                                entries.push((fname, bits));
                            }
                            assert_eq!(self.pos, sub_end);
                            out.fields.push(ParsedField {
                                region: format!("{scope}.{region}"),
                                flags,
                                entries,
                            });
                        }
                        other => panic!("unexpected ExtOp 0x5B 0x{other:02x}"),
                    }
                }
                0x08 => {
                    // NameOp
                    let name = self.read_namestring();
                    let full = format!("{scope}.{name}");
                    match self.peek() {
                        0x0D => {
                            let s = self.read_string();
                            out.string_names.insert(full, s);
                        }
                        0x00 | 0x01 | 0x0A | 0x0B | 0x0C | 0x0E => {
                            let v = self.read_int();
                            out.int_names.insert(full, v);
                        }
                        0x11 => {
                            let buf = self.read_buffer();
                            if name == "_CRS" || name == "_PRS" {
                                validate_resource_template(&full, &buf);
                                out.resource_templates.insert(full, buf);
                            } else {
                                out.buffer_names.insert(full, buf);
                            }
                        }
                        0x12 | 0x13 => {
                            let is_var = self.take() == 0x13;
                            let payload_len = self.read_pkg_length(true);
                            let sub_end = self.pos + payload_len;
                            let count =
                                if is_var { self.read_int() as usize } else { usize::from(self.take()) };
                            if name == "_PRT" {
                                for _ in 0..count {
                                    assert_eq!(self.take(), 0x12);
                                    let el_len = self.read_pkg_length(true);
                                    let el_end = self.pos + el_len;
                                    assert_eq!(self.take(), 4);
                                    let addr = self.read_int();
                                    let pin = self.read_int();
                                    let src = self.read_namestring();
                                    let idx = self.read_int();
                                    assert_eq!(self.pos, el_end);
                                    out.prt_entries.push((addr, pin, src, idx));
                                }
                                assert_eq!(self.pos, sub_end);
                            } else {
                                self.pos = sub_end;
                            }
                        }
                        other => panic!("unexpected Name value opcode 0x{other:02x} for {full}"),
                    }
                }
                0x14 => {
                    // MethodOp
                    let payload_len = self.read_pkg_length(true);
                    let sub_end = self.pos + payload_len;
                    let name = self.read_namestring();
                    let flags = self.take();
                    out.methods.push((format!("{scope}.{name}"), flags));
                    self.parse_block(sub_end, &format!("{scope}.{name}"), out);
                    assert_eq!(self.pos, sub_end, "Method {scope}.{name} length mismatch");
                }
                0x8A => {
                    // CreateDWordFieldOp
                    self.parse_term_arg();
                    let _ = self.read_int();
                    let _ = self.read_namestring();
                }
                0x70 => {
                    // StoreOp
                    self.parse_term_arg();
                    self.parse_target();
                }
                0x7B | 0x7D => {
                    // AndOp / OrOp
                    self.parse_term_arg();
                    self.parse_term_arg();
                    self.parse_target();
                }
                0xA0 => {
                    // IfOp
                    let payload_len = self.read_pkg_length(true);
                    let sub_end = self.pos + payload_len;
                    self.parse_term_arg();
                    self.parse_block(sub_end, scope, out);
                    assert_eq!(self.pos, sub_end);
                }
                0xA1 => {
                    // ElseOp
                    let payload_len = self.read_pkg_length(true);
                    let sub_end = self.pos + payload_len;
                    self.parse_block(sub_end, scope, out);
                    assert_eq!(self.pos, sub_end);
                }
                0x86 => {
                    // NotifyOp
                    let target = self.read_namestring();
                    let val = self.read_int();
                    out.notifies.push((target, val));
                }
                0xA4 => {
                    // ReturnOp
                    if matches!(self.peek(), 0x00 | 0x01 | 0x0A | 0x0B | 0x0C | 0x0E) {
                        let v = self.read_int();
                        out.method_returns.insert(scope.to_owned(), v);
                    } else {
                        self.parse_term_arg();
                    }
                }
                other => {
                    panic!("unexpected AML opcode 0x{other:02x} at pos {} in {scope}", self.pos - 1)
                }
            }
        }
        assert_eq!(self.pos, end, "AML block overrun in {scope}");
    }
}

/// Walk every resource descriptor inside a `_CRS`/`_PRS` buffer and assert exact
/// descriptor boundaries, `EndTag` (`0x79`) termination, and 8-bit sum == 0.
fn validate_resource_template(name: &str, buf: &[u8]) {
    assert!(buf.len() >= 2, "{name}: resource template too short");
    assert_eq!(acpi_sum(buf), 0, "{name}: EndTag checksum sum != 0");
    let mut pos = 0;
    let mut saw_end = false;
    while pos < buf.len() {
        let tag = buf[pos];
        if tag == 0x79 {
            assert_eq!(pos + 2, buf.len(), "{name}: trailing bytes after EndTag");
            saw_end = true;
            break;
        }
        assert_ne!(tag & 0x80, 0, "{name}: unexpected small descriptor tag 0x{tag:02x}");
        let len = usize::from(u16::from_le_bytes([buf[pos + 1], buf[pos + 2]]));
        pos += 3 + len;
        assert!(pos <= buf.len(), "{name}: large descriptor overflows template");
    }
    assert!(saw_end, "{name}: missing EndTag");
}
