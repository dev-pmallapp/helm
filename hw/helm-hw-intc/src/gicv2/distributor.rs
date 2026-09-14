//! GICv2 Distributor (GICD) — thin wrapper around shared distributor state.

use std::sync::{Arc, Mutex};

use helm_devices::Device;

use super::{GicSharedState, MAX_IRQS, NUM_REGS};

// ── Gicv2Distributor ─────────────────────────────────────────────────────────

/// GICv2 Distributor device.
///
/// When built via [`build_gicv2`](super::build_gicv2) the state is shared
/// with `Gicv2CpuInterface` and an `Arc<AtomicBool>` IRQ line is wired so
/// the CPU step loop sees real interrupt assertions.
///
/// For standalone testing, use `Gicv2Distributor::new(n)` which creates an
/// unshared instance with no IRQ line.
pub struct Gicv2Distributor(pub Arc<Mutex<GicSharedState>>);

impl Gicv2Distributor {
    /// Create a standalone (unshared) distributor for unit tests.
    pub fn new(num_irqs: u32) -> Self {
        let (gicd, _gicc, _line, _shared) = super::build_gicv2(num_irqs);
        gicd
    }

    /// Create from a pre-built shared state (used by `build_gicv2`).
    pub fn from_shared(state: Arc<Mutex<GicSharedState>>) -> Self {
        Self(state)
    }

    // ── Helpers preserved for existing API consumers ──────────────────────

    /// Assert a peripheral interrupt (sets it pending).
    pub fn assert_irq(&mut self, irq: u32) {
        self.0.lock().unwrap().assert_irq(irq);
    }

    /// Deassert a peripheral interrupt.
    pub fn deassert_irq(&mut self, irq: u32) {
        self.0.lock().unwrap().deassert_irq(irq);
    }

    /// Return the highest pending+enabled interrupt, or `None`.
    pub fn highest_pending(&self) -> Option<(u32, u8)> {
        let s = self.0.lock().unwrap();
        s.highest_pending_for_cpu(0)
            .map(|id| (id, s.dist.priority[id as usize]))
    }

    /// Acknowledge an interrupt: mark it active, clear pending.
    /// (Legacy helper; prefer `cpu_acknowledge` via GICC_IAR.)
    pub fn acknowledge(&mut self, irq: u32) {
        let mut s = self.0.lock().unwrap();
        if irq as usize >= MAX_IRQS {
            return;
        }
        let bit = 1u32 << (irq & 31);
        if irq < 32 {
            s.set_private_active(0, bit);
            s.clear_private_pending(0, bit);
        } else {
            let reg = (irq / 32) as usize;
            s.dist.active[reg] |= bit;
            s.dist.pending[reg] &= !bit;
        }
        // no update_irq_line here — matches original acknowledge() semantics
    }

    /// End-of-interrupt: clear the active bit.
    pub fn eoi(&mut self, irq: u32) {
        self.0.lock().unwrap().cpu_eoi(0, irq);
    }

    /// Legacy: set an IRQ-update callback (no-op; real wiring uses irq_line).
    pub fn set_irq_update_fn(&mut self, _f: Box<dyn FnMut(bool) + Send>) {}
}

// ── Device trait ─────────────────────────────────────────────────────────────

impl Device for Gicv2Distributor {
    fn read(&mut self, offset: u64, _size: usize) -> u64 {
        let s = self.0.lock().unwrap();
        let active_cpu_idx = s.active_cpu_idx.min(s.cpus.len().saturating_sub(1));
        match offset {
            0x000 => u64::from(s.dist.dist_ctlr),
            0x004 => {
                // GICD_TYPER: ITLinesNumber[4:0] | CPUNumber[7:5] | SecurityExtn[10] | LSPI[15:11]
                let it_lines = if s.dist.num_irqs > 32 {
                    (s.dist.num_irqs / 32) - 1
                } else {
                    0
                };
                let cpu_number = (s.cpus.len().saturating_sub(1).min(7) as u32) << 5;
                // SecurityExtn[10]: set because EL3/Secure state is implemented.
                let security_extn: u32 = 1 << 10;
                u64::from(it_lines | cpu_number | security_extn)
            }
            0x008 => 0x0102_0043,
            o @ 0x080..=0x09C => {
                if !s.current_is_secure {
                    return 0xFFFF_FFFFu64;
                }
                let n = ((o - 0x080) / 4) as usize;
                u64::from(if n == 0 {
                    s.private_group_for_cpu(active_cpu_idx)
                } else if n < NUM_REGS {
                    s.dist.group[n]
                } else {
                    0
                })
            }
            o @ 0x100..=0x11C => {
                let n = ((o - 0x100) / 4) as usize;
                u64::from(if n == 0 {
                    s.private_enabled_for_cpu(active_cpu_idx)
                } else if n < NUM_REGS {
                    s.dist.enabled[n]
                } else {
                    0
                })
            }
            o @ 0x180..=0x19C => {
                let n = ((o - 0x180) / 4) as usize;
                u64::from(if n == 0 {
                    s.private_enabled_for_cpu(active_cpu_idx)
                } else if n < NUM_REGS {
                    s.dist.enabled[n]
                } else {
                    0
                })
            }
            o @ 0x200..=0x21C => {
                let n = ((o - 0x200) / 4) as usize;
                u64::from(if n == 0 {
                    s.private_pending_for_cpu(active_cpu_idx)
                } else if n < NUM_REGS {
                    s.dist.pending[n]
                } else {
                    0
                })
            }
            o @ 0x280..=0x29C => {
                let n = ((o - 0x280) / 4) as usize;
                u64::from(if n == 0 {
                    s.private_pending_for_cpu(active_cpu_idx)
                } else if n < NUM_REGS {
                    s.dist.pending[n]
                } else {
                    0
                })
            }
            o @ 0x300..=0x31C => {
                let n = ((o - 0x300) / 4) as usize;
                u64::from(if n == 0 {
                    s.private_active_for_cpu(active_cpu_idx)
                } else if n < NUM_REGS {
                    s.dist.active[n]
                } else {
                    0
                })
            }
            // GICD_ICACTIVERn (0x380–0x39C): reads same active state as ISACTIVERn.
            o @ 0x380..=0x39C => {
                let n = ((o - 0x380) / 4) as usize;
                u64::from(if n == 0 {
                    s.private_active_for_cpu(active_cpu_idx)
                } else if n < NUM_REGS {
                    s.dist.active[n]
                } else {
                    0
                })
            }
            o @ 0x400..=0x4FC => {
                let base = (o - 0x400) as usize;
                let mut val = 0u32;
                for i in 0..4 {
                    let idx = base + i;
                    if idx < 32 {
                        val |= u32::from(s.cpus[active_cpu_idx].private_priority[idx]) << (i * 8);
                    } else if idx < MAX_IRQS {
                        val |= u32::from(s.dist.priority[idx]) << (i * 8);
                    }
                }
                u64::from(val)
            }
            o @ 0x800..=0x8FC => {
                let base = (o - 0x800) as usize;
                let mut val = 0u32;
                for i in 0..4 {
                    let idx = base + i;
                    if idx < 32 {
                        val |= u32::from(1u8 << active_cpu_idx.min(7)) << (i * 8);
                    } else if idx < MAX_IRQS {
                        val |= u32::from(s.dist.targets[idx]) << (i * 8);
                    }
                }
                u64::from(val)
            }
            o @ 0xC00..=0xC3C => {
                let n = ((o - 0xC00) / 4) as usize;
                u64::from(if n < 2 {
                    s.cpus[active_cpu_idx].private_config[n]
                } else {
                    s.dist.config.get(n).copied().unwrap_or(0)
                })
            }
            // GICD_CPENDSGIRn (0xF10–0xF1C): SGI clear-pending, one byte per source CPU per SGI.
            // 4 regs × 4 SGIs each = SGIs 0..15; byte[n] = pending mask from CPU n.
            o @ 0xF10..=0xF1C => {
                let base_sgi = ((o - 0xF10) / 4 * 4) as usize;
                let mut val = 0u32;
                for i in 0..4usize {
                    let sgi = base_sgi + i;
                    if sgi < 16 {
                        val |= u32::from(s.cpus[active_cpu_idx].sgi_pending_src[sgi]) << (i * 8);
                    }
                }
                u64::from(val)
            }
            // GICD_SPENDSGIRn (0xF20–0xF2C): same layout as CPENDSGIRn.
            o @ 0xF20..=0xF2C => {
                let base_sgi = ((o - 0xF20) / 4 * 4) as usize;
                let mut val = 0u32;
                for i in 0..4usize {
                    let sgi = base_sgi + i;
                    if sgi < 16 {
                        val |= u32::from(s.cpus[active_cpu_idx].sgi_pending_src[sgi]) << (i * 8);
                    }
                }
                u64::from(val)
            }
            // PIDR/CIDR at 4KB-page mirror (0xFE0–0xFFC) and 64KB-page mirror (0xFFD0–0xFFFC).
            0xFE0 | 0xFFE0 => 0x90, // PIDR0
            0xFE4 | 0xFFE4 => 0xB4, // PIDR1
            0xFE8 | 0xFFE8 => 0x2B, // PIDR2 — GICv2 arch revision
            0xFEC | 0xFFEC => 0x00, // PIDR3
            0xFF0 | 0xFFF0 => 0x0D, // CIDR0
            0xFF4 | 0xFFF4 => 0xF0, // CIDR1
            0xFF8 | 0xFFF8 => 0x05, // CIDR2
            0xFFC | 0xFFFC => 0xB1, // CIDR3
            0xFD0 | 0xFFD0 => 0x04, // PIDR4
            0xFD4 | 0xFFD4 => 0,    // PIDR5
            0xFD8 | 0xFFD8 => 0,    // PIDR6
            0xFDC | 0xFFDC => 0,    // PIDR7
            // All other offsets in the 64 KB GICD region: RAZ per ARM IHI0048B.
            // Covers SPISR, NSACR, reserved, extended ranges, and any gaps between
            // implemented register groups. Software scanning the full region must see
            // clean RAZ, not stub noise.
            _ => 0,
        }
    }

    fn write(&mut self, offset: u64, _size: usize, val: u64) {
        let val32 = val as u32;
        let mut s = self.0.lock().unwrap();
        let active_cpu_idx = s.active_cpu_idx.min(s.cpus.len().saturating_sub(1));
        match offset {
            0x000 => {
                s.dist.dist_ctlr = val32 & 1;
                s.update_all_irq_lines();
            }
            o @ 0x080..=0x09C => {
                if !s.current_is_secure {
                    return;
                }
                let n = ((o - 0x080) / 4) as usize;
                if n == 0 {
                    if let Some(cpu) = s.cpus.get_mut(active_cpu_idx) {
                        cpu.private_group = val32;
                    }
                } else if n < NUM_REGS {
                    s.dist.group[n] = val32;
                }
            }
            o @ 0x100..=0x11C => {
                let n = ((o - 0x100) / 4) as usize;
                if n == 0 {
                    if let Some(cpu) = s.cpus.get_mut(active_cpu_idx) {
                        cpu.private_enabled |= val32;
                    }
                    s.update_irq_line(active_cpu_idx);
                } else if n < NUM_REGS {
                    s.dist.enabled[n] |= val32;
                    s.update_all_irq_lines();
                }
            }
            o @ 0x180..=0x19C => {
                let n = ((o - 0x180) / 4) as usize;
                if n == 0 {
                    if let Some(cpu) = s.cpus.get_mut(active_cpu_idx) {
                        cpu.private_enabled &= !val32;
                    }
                    s.update_irq_line(active_cpu_idx);
                } else if n < NUM_REGS {
                    s.dist.enabled[n] &= !val32;
                    s.update_all_irq_lines();
                }
            }
            o @ 0x200..=0x21C => {
                let n = ((o - 0x200) / 4) as usize;
                if n == 0 {
                    s.set_private_pending(active_cpu_idx, val32);
                    s.update_irq_line(active_cpu_idx);
                } else if n < NUM_REGS {
                    s.dist.pending[n] |= val32;
                    s.update_all_irq_lines();
                }
            }
            o @ 0x280..=0x29C => {
                let n = ((o - 0x280) / 4) as usize;
                if n == 0 {
                    s.clear_private_pending(active_cpu_idx, val32);
                    s.update_irq_line(active_cpu_idx);
                } else if n < NUM_REGS {
                    s.dist.pending[n] &= !val32;
                    s.update_all_irq_lines();
                }
            }
            // GICD_ISACTIVERn (0x300–0x31C): set-active (firmware context restore).
            o @ 0x300..=0x31C => {
                let n = ((o - 0x300) / 4) as usize;
                if n == 0 {
                    s.set_private_active(active_cpu_idx, val32);
                } else if n < NUM_REGS {
                    s.dist.active[n] |= val32;
                }
            }
            o @ 0x380..=0x39C => {
                let n = ((o - 0x380) / 4) as usize;
                if n == 0 {
                    s.clear_private_active(active_cpu_idx, val32);
                } else if n < NUM_REGS {
                    s.dist.active[n] &= !val32;
                }
            }
            o @ 0x400..=0x4FC => {
                let base = (o - 0x400) as usize;
                for i in 0..4 {
                    let idx = base + i;
                    if idx < 32 {
                        s.cpus[active_cpu_idx].private_priority[idx] =
                            ((val32 >> (i * 8)) & 0xFF) as u8;
                    } else if idx < MAX_IRQS {
                        s.dist.priority[idx] = ((val32 >> (i * 8)) & 0xFF) as u8;
                    }
                }
            }
            o @ 0x800..=0x8FC => {
                let base = (o - 0x800) as usize;
                for i in 0..4 {
                    let idx = base + i;
                    if idx >= 32 && idx < MAX_IRQS {
                        s.dist.targets[idx] = ((val32 >> (i * 8)) & 0xFF) as u8;
                    }
                }
                s.update_all_irq_lines();
            }
            o @ 0xC00..=0xC3C => {
                let n = ((o - 0xC00) / 4) as usize;
                if n < 2 {
                    s.cpus[active_cpu_idx].private_config[n] = val32;
                } else if n < s.dist.config.len() {
                    s.dist.config[n] = val32;
                }
            }
            0xF00 => {
                let sgintid = val32 & 0xF;
                let target_mask = ((val32 >> 16) & 0xFF) as u8;
                let target_filter = (val32 >> 24) & 0x3;
                s.generate_sgi(active_cpu_idx, sgintid, target_mask, target_filter);
            }
            o @ 0xF10..=0xF1C => {
                let base_sgi = ((o - 0xF10) / 4 * 4) as usize;
                for i in 0..4usize {
                    let sgi = base_sgi + i;
                    if sgi < 16 {
                        let clear_mask = ((val32 >> (i * 8)) & 0xFF) as u8;
                        s.cpus[active_cpu_idx].sgi_pending_src[sgi] &= !clear_mask;
                        if s.cpus[active_cpu_idx].sgi_pending_src[sgi] == 0 {
                            s.clear_private_pending(active_cpu_idx, 1u32 << sgi);
                        }
                    }
                }
                s.update_irq_line(active_cpu_idx);
            }
            o @ 0xF20..=0xF2C => {
                let base_sgi = ((o - 0xF20) / 4 * 4) as usize;
                for i in 0..4usize {
                    let sgi = base_sgi + i;
                    if sgi < 16 {
                        let set_mask = ((val32 >> (i * 8)) & 0xFF) as u8;
                        s.cpus[active_cpu_idx].sgi_pending_src[sgi] |= set_mask;
                        if set_mask != 0 {
                            s.set_private_pending(active_cpu_idx, 1u32 << sgi);
                        }
                    }
                }
                s.update_irq_line(active_cpu_idx);
            }
            _ => {}
        }
    }

    fn region_size(&self) -> u64 {
        0x1_0000
    } // 64KB — matches arm-virt DTB
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use helm_devices::Device;
    use std::sync::Arc;

    #[test]
    fn typer_reports_irq_count() {
        let mut gicd = Gicv2Distributor::new(128);
        let typer = gicd.read(0x004, 4) as u32;
        assert_eq!(typer & 0x1F, 3); // ITLinesNumber = (128/32) - 1 = 3
        assert_ne!(typer & (1 << 10), 0); // SecurityExtn set
    }

    #[test]
    fn enable_and_pending() {
        let mut gicd = Gicv2Distributor::new(128);
        gicd.write(0x000, 4, 1); // GICD_CTLR enable
        gicd.write(0x104, 4, 0x2); // ISENABLER[1] bit 1 = IRQ 33
        gicd.assert_irq(33);
        assert_ne!(gicd.read(0x204, 4) & 0x2, 0);
        let (id, _prio) = gicd.highest_pending().unwrap();
        assert_eq!(id, 33);
    }

    #[test]
    fn acknowledge_and_eoi() {
        let mut gicd = Gicv2Distributor::new(128);
        gicd.write(0x000, 4, 1);
        gicd.write(0x104, 4, 0x2);
        gicd.assert_irq(33);
        gicd.acknowledge(33);
        assert!(gicd.highest_pending().is_none());
        assert_ne!(gicd.read(0x304, 4) & 0x2, 0); // ISACTIVER
        gicd.eoi(33);
        assert_eq!(gicd.read(0x304, 4) & 0x2, 0);
    }

    #[test]
    fn priority_ordering() {
        let mut gicd = Gicv2Distributor::new(128);
        gicd.write(0x000, 4, 1);
        gicd.write(0x104, 4, 0x3); // enable IRQ 32 and 33
                                   // Set priorities via GICD_IPRIORITYRn register writes:
                                   // IRQ 32 and 33 both live in register at offset 0x420 (IRQs 32-35)
                                   // byte 0 = IRQ 32 (0x80), byte 1 = IRQ 33 (0x10)
        gicd.write(0x420, 4, 0x0000_1080);
        gicd.assert_irq(32);
        gicd.assert_irq(33);
        let (id, prio) = gicd.highest_pending().unwrap();
        assert_eq!(id, 33); // priority 0x10 < 0x80
        assert_eq!(prio, 0x10);
    }

    #[test]
    fn igroupr_write_ignored_and_read_masked_when_non_secure() {
        let (mut gicd, _giccs, _lines, shared) = super::super::build_gicv2_mp(128, 1);

        // Secure world (the default) can program GICD_IGROUPR0.
        gicd.write(0x080, 4, 0xFFFF_FFFF);
        assert_eq!(gicd.read(0x080, 4), 0xFFFF_FFFF);

        // Reset, then verify a Non-secure CPU can neither write nor read it back.
        gicd.write(0x080, 4, 0);
        shared.lock().unwrap().set_current_is_secure(false);
        gicd.write(0x080, 4, 0xFFFF_FFFF);
        assert_eq!(gicd.read(0x080, 4), 0xFFFF_FFFF); // RAZ-as-all-1s to NS, not the real value
        shared.lock().unwrap().set_current_is_secure(true);
        assert_eq!(gicd.read(0x080, 4), 0); // the earlier NS write above never landed
    }

    #[test]
    fn private_ppi_state_is_banked_per_cpu() {
        let (mut gicd, mut giccs, _lines, shared) = super::super::build_gicv2_mp(128, 2);

        gicd.write(0x000, 4, 1);
        giccs[0].write(0x000, 4, 1);
        giccs[0].write(0x004, 4, 0xFF);
        giccs[1].write(0x000, 4, 1);
        giccs[1].write(0x004, 4, 0xFF);

        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(0);
        }
        gicd.write(0x100, 4, 1 << 30);
        gicd.write(0x200, 4, 1 << 30);

        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(1);
        }
        gicd.write(0x100, 4, 1 << 30);

        let mut banked = super::super::Gicv2CpuInterface::from_banked_shared(Arc::clone(&shared));
        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(0);
        }
        assert_eq!(banked.read(0x00C, 4), 30);
        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(1);
        }
        assert_eq!(banked.read(0x00C, 4), super::super::SPURIOUS_IRQ as u64);
    }

    #[test]
    fn sgir_targets_secondary_cpu() {
        let (mut gicd, mut giccs, _lines, shared) = super::super::build_gicv2_mp(128, 2);

        gicd.write(0x000, 4, 1);
        giccs[0].write(0x000, 4, 1);
        giccs[0].write(0x004, 4, 0xFF);
        giccs[1].write(0x000, 4, 1);
        giccs[1].write(0x004, 4, 0xFF);

        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(1);
        }
        gicd.write(0x100, 4, 1 << 5);

        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(0);
        }
        gicd.write(0xF00, 4, u64::from((0b10u32 << 16) | 5));

        let mut banked = super::super::Gicv2CpuInterface::from_banked_shared(Arc::clone(&shared));
        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(0);
        }
        assert_eq!(banked.read(0x00C, 4), super::super::SPURIOUS_IRQ as u64);
        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(1);
        }
        assert_eq!(banked.read(0x00C, 4), 5);
    }

    #[test]
    fn igroupr_is_banked_for_private_irqs_and_shared_for_spis() {
        let (mut gicd, _giccs, _lines, shared) = super::super::build_gicv2_mp(128, 2);

        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(0);
        }
        gicd.write(0x080, 4, 0xA5A5_5A5A);
        gicd.write(0x084, 4, 0x1122_3344);

        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(1);
        }
        assert_eq!(gicd.read(0x080, 4), 0, "IGROUPR0 is banked per CPU");
        assert_eq!(gicd.read(0x084, 4), 0x1122_3344, "IGROUPR1 is shared");
        gicd.write(0x080, 4, 0x55AA_55AA);

        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(0);
        }
        assert_eq!(gicd.read(0x080, 4), 0xA5A5_5A5A);
        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(1);
        }
        assert_eq!(gicd.read(0x080, 4), 0x55AA_55AA);
    }

    #[test]
    fn cpendsgir_clears_sgi_pending_without_stubbed_offsets() {
        let (mut gicd, mut giccs, _lines, shared) = super::super::build_gicv2_mp(128, 1);

        gicd.write(0x000, 4, 1);
        giccs[0].write(0x000, 4, 1);
        giccs[0].write(0x004, 4, 0xFF);
        gicd.write(0x100, 4, 0xF);
        gicd.write(0xF20, 4, 0xFFFF_FFFF);
        assert_eq!(gicd.read(0x200, 4) & 0xF, 0xF, "SPENDSGIR sets SGI pending");
        assert_eq!(
            gicd.read(0xF10, 4),
            0xFFFF_FFFF,
            "CPENDSGIR reports pending SGIs"
        );

        {
            let mut s = shared.lock().unwrap();
            s.set_active_cpu(0);
        }
        gicd.write(0xF10, 4, 0xFFFF_0000);
        assert_eq!(
            gicd.read(0x200, 4) & 0xF,
            0x3,
            "selected SGIs are cleared by byte lane"
        );
        gicd.write(0xF10, 4, 0x0000_FFFF);
        assert_eq!(gicd.read(0x200, 4) & 0xF, 0, "selected SGIs are cleared");
        assert_eq!(
            gicd.read(0xF10, 4),
            0,
            "CPENDSGIR reads back clear after write"
        );
    }

    // ── Full-region conformance sweep ────────────────────────────────
    //
    // Regression coverage for the phase-1 postmortem (issue #669): the
    // original distributor matched RAZ/WI ranges as fragmented,
    // hand-enumerated patterns instead of defaulting unhandled offsets to
    // RAZ/WI, which took ~10 follow-up commits to close after a real guest
    // boot exercised offsets nobody had tested. This walks the entire 64KB
    // GICD region so a future gap panics or fails a test before merge
    // instead of surfacing mid-boot.

    /// Offset ranges (inclusive, word-aligned) this device implements --
    /// mirrors the `read()`/`write()` match arms above. Anything outside
    /// these must RAZ/WI per ARM IHI0048B.
    const DOCUMENTED_RANGES: &[(u64, u64)] = &[
        (0x000, 0x000),   // GICD_CTLR
        (0x004, 0x004),   // GICD_TYPER
        (0x008, 0x008),   // GICD_IIDR
        (0x080, 0x09C),   // GICD_IGROUPRn
        (0x100, 0x11C),   // GICD_ISENABLERn
        (0x180, 0x19C),   // GICD_ICENABLERn
        (0x200, 0x21C),   // GICD_ISPENDRn
        (0x280, 0x29C),   // GICD_ICPENDRn
        (0x300, 0x31C),   // GICD_ISACTIVERn
        (0x380, 0x39C),   // GICD_ICACTIVERn
        (0x400, 0x4FC),   // GICD_IPRIORITYRn
        (0x800, 0x8FC),   // GICD_ITARGETSRn
        (0xC00, 0xC3C),   // GICD_ICFGRn
        (0xF00, 0xF00),   // GICD_SGIR (write-only)
        (0xF10, 0xF1C),   // GICD_CPENDSGIRn
        (0xF20, 0xF2C),   // GICD_SPENDSGIRn
        (0xFD0, 0xFFC),   // PIDR4-7/PIDR0-3/CIDR0-3, 4KB-page mirror
        (0xFFD0, 0xFFFC), // same, 64KB-page mirror
    ];

    #[test]
    fn full_region_sweep_no_panic_and_undocumented_raz() {
        let mut gicd = Gicv2Distributor::new(256);
        let region_size = Device::region_size(&gicd);
        assert_eq!(region_size, 0x1_0000, "GICD region must be 64KB");

        let mut offset = 0u64;
        while offset < region_size {
            let documented = DOCUMENTED_RANGES
                .iter()
                .any(|&(lo, hi)| offset >= lo && offset <= hi);

            // No offset in the 64KB region may panic on read or write.
            let _ = gicd.read(offset, 4);
            gicd.write(offset, 4, 0xFFFF_FFFF);

            if !documented {
                assert_eq!(
                    gicd.read(offset, 4),
                    0,
                    "undocumented offset {offset:#x} must RAZ, and its write must be WI"
                );
            }
            offset += 4;
        }
    }
}
