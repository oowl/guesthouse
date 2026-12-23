// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The controller's registers, as the guest reads and writes them.

use super::*;

impl PciDevice for XhciPci {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = &st.pci_cfg;
        let mut reg = [0u8; 4];
        let aligned = offset & !3;
        let word: u32 = match aligned {
            0x00 => u32::from(PCI_VENDOR_REDHAT) | (u32::from(PCI_DEVICE_XHCI) << 16),
            0x04 => {
                let mut status = PCI_STATUS_CAP_LIST;
                if st.pci_intx_pending {
                    status |= PCI_STATUS_INTERRUPT;
                }
                u32::from(status) << 16
            }
            0x08 => {
                u32::from(PCI_REVISION_XHCI)
                    | (u32::from(PCI_PROGIF_XHCI) << 8)
                    | (u32::from(PCI_SUBCLASS_USB) << 16)
                    | (u32::from(PCI_CLASS_SERIAL_BUS) << 24)
            }
            0x2c => u32::from(PCI_SUBSYS_VENDOR_QEMU) | (u32::from(PCI_SUBSYS_DEVICE_QEMU) << 16),
            0x34 => u32::from(CAP_PM_OFF),
            0x3c => u32::from(cfg.interrupt_line) | (1u32 << 8), // INTA#
            CAP_PM_OFF => {
                u32::from(PCI_CAP_ID_PM)
                    | (u32::from(CAP_MSIX_OFF) << 8)
                    | (u32::from(PCI_PM_CAP_VER_1_2) << 16)
            }
            0x44 => u32::from(cfg.pm_csr),
            CAP_MSIX_OFF..=0x5b => return self.core.msix.cap_read(offset - CAP_MSIX_OFF, size, 0),
            0x60 => u32::from(PCI_SBRN_USB3),
            _ => 0,
        };
        reg.copy_from_slice(&word.to_le_bytes());
        crate::pci::read_le_bytes(&reg, usize::from(offset - aligned), size)
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        if (CAP_MSIX_OFF..CAP_MSIX_OFF + MSIX_CAP_SIZE).contains(&offset) {
            self.core.msix.cap_write(offset - CAP_MSIX_OFF, size, val, self.core.irq_sink.as_ref());
            if self.core.msix.is_enabled() {
                self.core.deassert_intx(&mut st);
            }
            return;
        }
        let cfg = &mut st.pci_cfg;
        match offset {
            0x3c => cfg.interrupt_line = val as u8,
            0x44 => {
                let keep = cfg.pm_csr & !PCI_PM_CTRL_STATE_MASK;
                cfg.pm_csr = keep | ((val as u16) & PCI_PM_CTRL_STATE_MASK);
            }
            _ => {}
        }
    }

    fn on_command_changed(&self, command: u16) {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        st.intx_disabled = (command & PCI_COMMAND_INTX_DISABLE) != 0;
        if st.intx_disabled {
            self.core.deassert_intx(&mut st);
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }

    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64 {
        if bar != 0 || offset >= BAR0_SIZE {
            return 0;
        }
        if offset >= u64::from(MSIX_TABLE_OFF) && offset < u64::from(MSIX_PBA_OFF) {
            return self.core.msix.table_read(offset - u64::from(MSIX_TABLE_OFF), size);
        }
        if offset >= u64::from(MSIX_PBA_OFF) {
            return self.core.msix.pba_read(offset - u64::from(MSIX_PBA_OFF), size);
        }
        if (XECP_OFFSET..RTSOFF).contains(&offset) {
            let ports = self.core.state.lock().unwrap_or_else(|e| e.into_inner()).port_count();
            return u64::from(read_ext_caps(offset - XECP_OFFSET, ports));
        }
        let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        let val: u64 = match offset {
            CAP_CAPLENGTH => CAPLENGTH | (u64::from(HCIVERSION_1_1) << 16),
            0x02 => u64::from(HCIVERSION_1_1),
            CAP_HCSPARAMS1 => {
                (MAX_SLOTS as u64) | (1u64 << 8) | ((st.port_count() as u64) << 24) // 1 interrupter
            }
            CAP_HCSPARAMS2 => 0x40, // ERST Max = 2^4 (16 segments), IST = 0
            CAP_HCSPARAMS3 => 0,
            CAP_HCCPARAMS1 => 1 | ((XECP_OFFSET / 4) << 16), // AC64=1, CSZ=0
            CAP_DBOFF => DBOFF,
            CAP_RTSOFF => RTSOFF,
            CAP_HCCPARAMS2 => 0,
            OP_USBCMD => u64::from(st.usbcmd),
            OP_USBSTS => u64::from(st.usbsts),
            OP_PAGESIZE => 1, // 4 KiB pages
            OP_DNCTRL => u64::from(st.dnctrl),
            OP_CRCR_LO => st.crcr,
            OP_CRCR_HI => st.crcr >> 32,
            OP_DCBAAP_LO => st.dcbaap,
            OP_DCBAAP_HI => st.dcbaap >> 32,
            OP_CONFIG => u64::from(st.config),
            x if (PORT_REGS_BASE..PORT_REGS_END).contains(&x) => {
                let idx = ((x - PORT_REGS_BASE) / PORT_REGS_STRIDE) as usize;
                let off = (x - PORT_REGS_BASE) % PORT_REGS_STRIDE;
                match off {
                    PORT_OFF_PORTSC => u64::from(st.ports[idx].portsc),
                    PORT_OFF_PORTPMSC => u64::from(st.ports[idx].portpmsc),
                    PORT_OFF_PORTLI => u64::from(st.ports[idx].portli),
                    PORT_OFF_PORTHLPMC => 0,
                    _ => 0,
                }
            }
            RT_MFINDEX => 0,
            x if (RT_IR0_BASE..RT_IR0_BASE + 0x20).contains(&x) => match x - RT_IR0_BASE {
                IR_IMAN => u64::from(st.event_ring.iman),
                IR_IMOD => u64::from(st.event_ring.imod),
                IR_ERSTSZ => u64::from(st.event_ring.erstsz),
                IR_ERSTBA_LO => st.event_ring.erstba,
                IR_ERSTBA_HI => st.event_ring.erstba >> 32,
                IR_ERDP_LO => st.event_ring.erdp,
                IR_ERDP_HI => st.event_ring.erdp >> 32,
                _ => 0,
            },
            _ => 0,
        };
        match size {
            1 => val & 0xff,
            2 => val & 0xffff,
            4 => val & 0xffff_ffff,
            _ => val,
        }
    }

    fn bar_write(&self, bar: u8, offset: u64, size: usize, val: u64) {
        if bar != 0 || offset >= BAR0_SIZE {
            return;
        }
        if offset >= u64::from(MSIX_TABLE_OFF) && offset < u64::from(MSIX_PBA_OFF) {
            // Unmasking a vector can deliver a pending MSI-X message.
            let _st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            self.core.msix.table_write(
                offset - u64::from(MSIX_TABLE_OFF),
                size,
                val,
                self.core.irq_sink.as_ref(),
            );
            return;
        }
        if offset >= u64::from(MSIX_PBA_OFF) {
            return;
        }
        if offset >= DBOFF && offset < u64::from(MSIX_TABLE_OFF) {
            let slot = ((offset - DBOFF) / 4) as usize;
            self.ring_doorbell(slot, val as u32);
            return;
        }

        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        match offset {
            OP_USBCMD => {
                let v = val as u32;
                if (v & USBCMD_HCRST) != 0 {
                    st.hard_reset();
                    self.core.set_irq(&mut st, false);
                } else {
                    let was_running = (st.usbcmd & USBCMD_RS) != 0;
                    st.usbcmd =
                        v & (USBCMD_RS | USBCMD_INTE | USBCMD_HSEE | USBCMD_CSS | USBCMD_CRS | USBCMD_EWE);
                    if (st.usbcmd & USBCMD_RS) != 0 {
                        st.usbsts &= !USBSTS_HCH;
                        if !was_running {
                            self.emit_initial_port_events(&mut st);
                        }
                    } else {
                        st.halt_controller(&self.core.mem);
                    }
                }
            }
            OP_USBSTS => {
                st.usbsts &= !((val as u32) & USBSTS_W1C_MASK);
                if (st.usbsts & USBSTS_EINT) == 0 {
                    self.core.set_irq(&mut st, false);
                }
            }
            OP_DNCTRL => st.dnctrl = (val as u32) & 0xffff,
            OP_CRCR_LO => {
                let full =
                    if size == 8 { val } else { (st.crcr & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff) };
                st.crcr = full & (CRCR_PTR_MASK | CRCR_RCS | CRCR_CS | CRCR_CA);
                if (full & CRCR_PTR_MASK) != 0 {
                    st.cmd_cursor.dequeue = full & CRCR_PTR_MASK;
                    st.cmd_cursor.cycle = (full & CRCR_RCS) != 0;
                }
            }
            OP_CRCR_HI => {
                st.crcr = (st.crcr & 0xffff_ffff) | ((val & 0xffff_ffff) << 32);
                if (st.crcr & CRCR_PTR_MASK) != 0 {
                    st.cmd_cursor.dequeue = st.crcr & CRCR_PTR_MASK;
                    st.cmd_cursor.cycle = (st.crcr & CRCR_RCS) != 0;
                }
            }
            OP_DCBAAP_LO => {
                st.dcbaap = if size == 8 {
                    val & !0x3f
                } else {
                    ((st.dcbaap & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff)) & !0x3f
                };
            }
            OP_DCBAAP_HI => {
                st.dcbaap = (st.dcbaap & 0xffff_ffff) | ((val & 0xffff_ffff) << 32);
            }
            OP_CONFIG => st.config = (val as u32) & 0xff,
            x if (PORT_REGS_BASE..PORT_REGS_END).contains(&x) => {
                let idx = ((x - PORT_REGS_BASE) / PORT_REGS_STRIDE) as usize;
                let off = (x - PORT_REGS_BASE) % PORT_REGS_STRIDE;
                if off == PORT_OFF_PORTSC {
                    let w = val as u32;
                    let p = &mut st.ports[idx];
                    p.portsc &= !(w & PORTSC_W1C_MASK);
                    if (w & PORTSC_PP) != 0 {
                        p.portsc |= PORTSC_PP;
                    }
                    if (w & PORTSC_LWS) != 0 {
                        p.portsc = (p.portsc & !PORTSC_PLS_MASK) | (w & PORTSC_PLS_MASK);
                    }
                    if ((w & PORTSC_PR) != 0 || (w & PORTSC_WPR) != 0) && p.connected_speed.is_some() {
                        let speed = p.connected_speed.unwrap_or(SPEED_HIGH);
                        let keep_w1c = p.portsc & PORTSC_W1C_MASK;
                        let change = if (w & PORTSC_WPR) != 0 { PORTSC_WRC | PORTSC_PRC } else { PORTSC_PRC };
                        p.portsc = PORTSC_PP
                            | PORTSC_CCS
                            | PORTSC_PED
                            | PORTSC_PLS_U0
                            | keep_w1c
                            | change
                            | (speed << PORTSC_SPEED_SHIFT);
                        st.reset_device((idx + 1) as u8);
                        self.core.port_changed(&mut st, (idx + 1) as u8);
                    }
                } else if off == PORT_OFF_PORTPMSC {
                    st.ports[idx].portpmsc = val as u32;
                }
            }
            x if (RT_IR0_BASE..RT_IR0_BASE + 0x20).contains(&x) => match x - RT_IR0_BASE {
                IR_IMAN => {
                    let w = val as u32;
                    if (w & IMAN_IP) != 0 {
                        st.event_ring.iman &= !IMAN_IP;
                        self.core.set_irq(&mut st, false);
                    }
                    st.event_ring.iman = (st.event_ring.iman & !IMAN_IE) | (w & IMAN_IE);
                }
                IR_IMOD => st.event_ring.imod = val as u32,
                IR_ERSTSZ => st.event_ring.erstsz = (val as u32) & 0xffff,
                IR_ERSTBA_LO => {
                    let addr = if size == 8 {
                        val
                    } else {
                        (st.event_ring.erstba & 0xffff_ffff_0000_0000) | (val & 0xffff_ffff)
                    };
                    st.event_ring.set_erstba(&self.core.mem, addr);
                }
                IR_ERSTBA_HI => {
                    let addr = (st.event_ring.erstba & 0xffff_ffff) | ((val & 0xffff_ffff) << 32);
                    st.event_ring.set_erstba(&self.core.mem, addr);
                }
                IR_ERDP_LO => {
                    let ehb = (val & ERDP_EHB) != 0;
                    if size == 8 {
                        st.event_ring.erdp = val & ERDP_PTR_MASK;
                        st.event_ring.erdp_split = ErdpSplit::Idle;
                        if ehb {
                            self.core.finish_erdp_ehb(&mut st);
                        }
                    } else {
                        st.event_ring.erdp = (st.event_ring.erdp & 0xffff_ffff_0000_0000)
                            | ((val & 0xffff_ffff) & ERDP_PTR_MASK);
                        let hi_first = st.event_ring.erdp_split == ErdpSplit::HiFirst;
                        if ehb && !hi_first && st.event_ring.has_high_segments {
                            // Low-then-high 32-bit write on a ring with >= 4 GiB segments:
                            // wait for ERDP_HI so EHB evaluates against the completed 64-bit pointer.
                            st.event_ring.erdp_split = ErdpSplit::LoFirstWaitHiForEhb;
                        } else {
                            st.event_ring.erdp_split =
                                if hi_first { ErdpSplit::Idle } else { ErdpSplit::LoFirstDone };
                            if ehb {
                                self.core.finish_erdp_ehb(&mut st);
                            }
                        }
                    }
                }
                IR_ERDP_HI => {
                    st.event_ring.erdp = (st.event_ring.erdp & 0xffff_ffff) | ((val & 0xffff_ffff) << 32);
                    match st.event_ring.erdp_split {
                        ErdpSplit::LoFirstWaitHiForEhb => {
                            st.event_ring.erdp_split = ErdpSplit::Idle;
                            self.core.finish_erdp_ehb(&mut st);
                        }
                        ErdpSplit::LoFirstDone => {
                            st.event_ring.erdp_split = ErdpSplit::Idle;
                        }
                        ErdpSplit::Idle | ErdpSplit::HiFirst => {
                            st.event_ring.erdp_split = ErdpSplit::HiFirst;
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn reset(&self) {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        self.core.msix.reset();
        st.pci_cfg = PciConfigRegs::default();
        st.intx_disabled = false;
        st.hard_reset();
        self.core.set_irq(&mut st, false);
    }
}
