//! GDB target adapter, `Inspectable` impl and debug-connection labels for `HelmSim`.

use crate::sim::{DebugArchDispatch, HelmSim};
use crate::{session, ExecMode, Isa, StopReason};
use std::cell::RefCell;

pub(crate) struct HelmSimGdbTarget<'a> {
    sim: RefCell<&'a mut HelmSim>,
}

impl<'a> HelmSimGdbTarget<'a> {
    pub(crate) fn new(sim: &'a mut HelmSim) -> Self {
        Self {
            sim: RefCell::new(sim),
        }
    }

    fn active_arch(&self) -> Option<DebugArchDispatch> {
        let sim = self.sim.borrow();
        match sim.active_debug_arch() {
            Some(Isa::AArch64) => Some(DebugArchDispatch::Aarch64),
            Some(Isa::RiscV) => Some(DebugArchDispatch::RiscV),
            _ => None,
        }
    }
}

impl helm_debug::GdbTarget for HelmSimGdbTarget<'_> {
    fn read_register(&self, reg_num: usize) -> Option<u64> {
        let sim = self.sim.borrow();
        if reg_num == 32 {
            Some(sim.debug_pc())
        } else {
            sim.debug_read_gpr(reg_num)
        }
    }

    fn write_register(&mut self, reg_num: usize, val: u64) -> bool {
        let mut sim = self.sim.borrow_mut();
        if reg_num == 32 {
            return sim.debug_set_pc(val);
        }
        sim.debug_write_gpr(reg_num, val)
    }

    fn read_memory(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        // GDB hands us the addresses the guest itself uses, so translate.
        self.sim.borrow_mut().inspect_memory_ex(addr, len, true)
    }

    fn write_memory(&mut self, addr: u64, data: &[u8]) -> bool {
        self.sim.borrow_mut().write_memory_ex(addr, data, true)
    }

    fn step(&mut self) -> u64 {
        let mut sim = self.sim.borrow_mut();
        let _ = sim.run(1);
        sim.pc()
    }

    fn continue_exec(&mut self) -> helm_debug::StopReason {
        let mut sim = self.sim.borrow_mut();
        loop {
            #[cfg(feature = "jit")]
            let stop = if sim.jit_enabled() {
                sim.run_jit(100_000)
            } else {
                sim.run(100_000)
            };
            #[cfg(not(feature = "jit"))]
            let stop = sim.run(100_000);

            match stop {
                StopReason::Quantum => continue,
                StopReason::Exit { code } => return helm_debug::StopReason::Exited(code),
                StopReason::Breakpoint => return helm_debug::StopReason::Breakpoint(sim.pc()),
                StopReason::JitVerifyMismatch { .. } => {
                    return helm_debug::StopReason::Breakpoint(sim.pc())
                }
                StopReason::Exception(_) => return helm_debug::StopReason::Signal(5),
                StopReason::Unsupported => return helm_debug::StopReason::Signal(4),
            }
        }
    }

    fn set_breakpoint(&mut self, addr: u64) -> bool {
        #[cfg(feature = "jit")]
        {
            return self.sim.borrow_mut().add_jit_breakpoint(addr);
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = addr;
            false
        }
    }

    fn remove_breakpoint(&mut self, addr: u64) -> bool {
        #[cfg(feature = "jit")]
        {
            return self.sim.borrow_mut().remove_jit_breakpoint(addr);
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = addr;
            false
        }
    }

    fn num_registers(&self) -> usize {
        match self.active_arch() {
            Some(DebugArchDispatch::Aarch64) | Some(DebugArchDispatch::RiscV) => 33,
            None => 0,
        }
    }

    fn read_pc(&self) -> u64 {
        self.sim.borrow().pc()
    }
}

impl helm_debug::Inspectable for HelmSim {
    fn inspect(&self) -> helm_debug::InspectionResult {
        let arch = match self.active_debug_arch() {
            Some(arch) => arch,
            None => self.isa(),
        };
        let mut out = helm_debug::InspectionResult::new(self.debug_pc());
        out.set_arch(match arch {
            Isa::AArch64 => "aarch64",
            Isa::RiscV => "riscv64",
            Isa::AArch32 => "aarch32",
        });

        match arch {
            Isa::AArch64 => {
                for reg in 0..31 {
                    if let Some(value) = self.debug_read_gpr(reg) {
                        out.add_reg(format!("x{reg}"), value);
                    }
                }
                if let Some(sp) = self.debug_sp() {
                    out.add_reg("sp", sp);
                }
                if let Some(nzcv) = self.debug_nzcv() {
                    out.add_extra("nzcv", format!("{nzcv:#010x}"));
                }
                if let Some(current_el) = self.debug_current_el() {
                    out.add_extra("current_el", current_el.to_string());
                }
                if let Some(daif) = self.debug_daif() {
                    out.add_extra("daif", format!("{daif:#010x}"));
                }
            }
            Isa::RiscV => {
                for reg in 0..32 {
                    if let Some(value) = self.debug_read_gpr(reg) {
                        out.add_reg(format!("x{reg}"), value);
                    }
                }
            }
            Isa::AArch32 => {}
        }

        for symbol in self.symbols() {
            out.add_symbol(symbol.name.clone(), symbol.addr, symbol.size);
        }
        if let Some(tx_count) = self.uart_tx_count() {
            out.add_device_field("uart", "tx_count", tx_count.to_string());
        }
        if let Some(rx_count) = self.uart_rx_count() {
            out.add_device_field("uart", "rx_count", rx_count.to_string());
        }
        if let Some(is_tx_full) = self.uart_is_tx_full() {
            out.add_device_field("uart", "tx_full", is_tx_full.to_string());
        }
        if let Some(is_rx_empty) = self.uart_is_rx_empty() {
            out.add_device_field("uart", "rx_empty", is_rx_empty.to_string());
        }
        for reg_index in 0..=1 {
            if let Some(mask) = self.gic_pending_mask(0, reg_index) {
                out.add_device_field(
                    "gicv2",
                    format!("pending_mask_{reg_index}"),
                    format!("{mask:#010x}"),
                );
            }
            if let Some(mask) = self.gic_enabled_mask(0, reg_index) {
                out.add_device_field(
                    "gicv2",
                    format!("enabled_mask_{reg_index}"),
                    format!("{mask:#010x}"),
                );
            }
            if let Some(mask) = self.gic_active_mask(0, reg_index) {
                out.add_device_field(
                    "gicv2",
                    format!("active_mask_{reg_index}"),
                    format!("{mask:#010x}"),
                );
            }
        }

        out
    }

    fn inspect_memory(&mut self, addr: u64, len: usize) -> Option<Vec<u8>> {
        self.inspect_memory_ex(addr, len, true)
    }
}

pub(crate) fn debug_connection_arch_label(isa: Isa) -> String {
    match isa {
        Isa::AArch64 => "aarch64",
        Isa::RiscV => "riscv64",
        Isa::AArch32 => "aarch32",
    }
    .to_string()
}

pub(crate) fn debug_connection_mode_label(mode: ExecMode) -> String {
    match mode {
        ExecMode::Functional => "functional",
        ExecMode::Syscall => "syscall",
        ExecMode::System => "system",
    }
    .to_string()
}

pub(crate) fn debug_connection_role_label(role: session::HelmCoreRole) -> String {
    match role {
        session::HelmCoreRole::PrimaryCpu => "primary_cpu",
        session::HelmCoreRole::Cpu => "cpu",
        session::HelmCoreRole::Accelerator => "accelerator",
        session::HelmCoreRole::Service => "service",
    }
    .to_string()
}
