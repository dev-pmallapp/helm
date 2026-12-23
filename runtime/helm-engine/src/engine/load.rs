//! ELF and kernel loaders for `HelmEngine`.

use super::HelmEngine;
use crate::platform::arm_virt;
use crate::se::{LinuxAarch64SyscallHandler, LinuxRiscv64SyscallHandler};
use crate::session::{Aarch64Core, HelmCore, RiscvCore};
use crate::{loader, EngineLoadError, ExecMode, Isa};
use helm_arch::Aarch64ArchState;
use helm_timing::TimingModel;

impl<T: TimingModel> HelmEngine<T> {
    /// Load a static AArch64 ELF binary and set up the engine for SE mode.
    ///
    /// Initialises AArch64 SE-mode state and configures the syscall handler.
    pub fn load_aarch64_elf(
        &mut self,
        path: &str,
        argv: &[&str],
        envp: &[&str],
    ) -> Result<(), EngineLoadError> {
        use loader::load_elf;

        let loaded = load_elf(path, argv, envp, &mut self.memory)?;

        // Pre-map the initial brk page so musl can access it before calling brk()
        // Linux always has at least one page mapped at the brk base
        {
            let zeros = vec![0u8; 0x1000];
            self.memory.load_bytes(loaded.brk_base, &zeros);
        }

        let mut state = Aarch64ArchState::new();
        state.pc = loaded.entry_point;
        state.sp = loaded.initial_sp;

        let mut handler = LinuxAarch64SyscallHandler::new(loaded.brk_base);
        handler.binary_path = path.to_string();

        self.session
            .replace_primary(HelmCore::Aarch64(Aarch64Core::Syscall { state, handler }));
        self.mode = ExecMode::Syscall;
        self.symbols = loaded.symbols;

        self.plugins.fire_vcpu_init(0);
        Ok(())
    }

    /// Load a static RISC-V 64 ELF binary and configure the engine for SE mode.
    pub fn load_riscv64_elf(
        &mut self,
        path: &str,
        argv: &[&str],
        envp: &[&str],
    ) -> Result<(), EngineLoadError> {
        use loader::{load_elf, setup_riscv_tp};

        let loaded = load_elf(path, argv, envp, &mut self.memory)?;

        // Pre-map one page at brk so musl can touch it before calling brk()
        {
            let zeros = vec![0u8; 0x1000];
            self.memory.load_bytes(loaded.brk_base, &zeros);
        }

        // Set up the thread-local storage block and thread pointer (tp = x4)
        let tp = setup_riscv_tp(&loaded, &mut self.memory);

        // RISC-V: PC = entry, sp = x2, tp = x4
        self.session
            .replace_primary(HelmCore::Riscv(RiscvCore::default()));
        self.riscv_mut().pc = loaded.entry_point;
        self.riscv_mut().iregs[2] = loaded.initial_sp; // sp
        self.riscv_mut().iregs[4] = tp; // tp
        let _ = self.session.set_riscv_mode(ExecMode::Syscall);
        self.isa = Isa::RiscV;
        self.mode = ExecMode::Syscall;
        self.symbols = loaded.symbols;

        let mut handler = LinuxRiscv64SyscallHandler::new(loaded.brk_base);
        handler.binary_path = path.to_string();
        let _ = self
            .session
            .set_riscv_syscall_handler(Some(Box::new(handler)));

        self.plugins.fire_vcpu_init(0);
        Ok(())
    }

    /// Load an ARM64 Linux Image and configure the engine for FS mode on arm-virt.
    ///
    /// `append` overrides the DTB `/chosen/bootargs` (highest precedence).
    pub fn load_aarch64_kernel(
        &mut self,
        kernel_path: &str,
        dtb_path: &str,
        initrd_path: Option<&str>,
        append: Option<&str>,
        num_cpus: usize,
        gic_version: arm_virt::ArmVirtGicVersion,
        boot_el: Option<u8>,
    ) -> Result<(), EngineLoadError> {
        let boot_policy = arm_virt::arm_virt_boot_policy_from_override(boot_el)?;
        let built = arm_virt::build_loaded_arm_virt_system(
            kernel_path,
            dtb_path,
            initrd_path,
            append,
            self.mem_size / (1024 * 1024),
            num_cpus,
            gic_version,
            boot_policy,
            Box::new(arm_virt::StdioCharBackend::new()),
        )?;
        self.install_built_system(built)
            .map_err(EngineLoadError::BoardInstall)
    }

    /// Load an ARM64 Linux Image and configure the engine for FS mode on
    /// arm-virt using a Rust-generated baseline DTB.
    pub fn load_aarch64_kernel_auto_dtb(
        &mut self,
        kernel_path: &str,
        initrd_path: Option<&str>,
        append: Option<&str>,
        num_cpus: usize,
        gic_version: arm_virt::ArmVirtGicVersion,
        boot_el: Option<u8>,
    ) -> Result<(), EngineLoadError> {
        let boot_policy = arm_virt::arm_virt_boot_policy_from_override(boot_el)?;
        let built = arm_virt::build_loaded_arm_virt_system_auto_dtb(
            kernel_path,
            initrd_path,
            append,
            self.mem_size / (1024 * 1024),
            num_cpus,
            gic_version,
            boot_policy,
            Box::new(arm_virt::StdioCharBackend::new()),
        )?;
        self.install_built_system(built)
            .map_err(EngineLoadError::BoardInstall)
    }

    /// Load an ARM64 Linux Image and configure the engine for FS mode on arm-virt,
    /// using an in-memory DTB blob instead of a filesystem path.
    pub fn load_aarch64_kernel_dtb_bytes(
        &mut self,
        kernel_path: &str,
        dtb_data: &[u8],
        initrd_path: Option<&str>,
        append: Option<&str>,
        num_cpus: usize,
        gic_version: arm_virt::ArmVirtGicVersion,
        boot_el: Option<u8>,
    ) -> Result<(), EngineLoadError> {
        let boot_policy = arm_virt::arm_virt_boot_policy_from_override(boot_el)?;
        let built = arm_virt::build_loaded_arm_virt_system_dtb_bytes(
            kernel_path,
            dtb_data,
            initrd_path,
            append,
            self.mem_size / (1024 * 1024),
            num_cpus,
            gic_version,
            boot_policy,
            Box::new(arm_virt::StdioCharBackend::new()),
        )?;
        self.install_built_system(built)
            .map_err(EngineLoadError::BoardInstall)
    }
}
