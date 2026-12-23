mod context;
mod events;
mod fetch;
mod host;
mod interp;
mod run;
#[cfg(feature = "jit-stencil")]
mod run_rv64;
mod sim_api;
mod verify;

#[cfg(test)]
thread_local! {
    /// How many times an FS dispatch rebuilt its register image and helper
    /// context from architectural state on this thread. Lets a test tell a
    /// dispatch loop that re-derives everything per block from one that
    /// carries it across plain block exits (#10).
    pub(crate) static FS_JIT_CONTEXT_REBUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How many times FS wrote the flat register image back into
    /// architectural state on this thread (#10).
    pub(crate) static FS_JIT_COMMITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How many times an FS dispatch translated its fetch address through the
    /// MMU (as opposed to reusing a translation it already had) on this thread
    /// (#116).
    pub(crate) static FS_JIT_FETCH_TRANSLATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Whether a refused FS block start is one of the system-register
/// instructions the dispatcher interprets alone and may carry its context
/// past (#111): `MRS`, `MSR` (register and immediate forms) and `SYS`
/// (`TLBI`, `DC`, `IC`, `AT`). `ERET`, `WFI` and the rest always take the
/// full path. `opcode` is the refused instruction's `Opcode` as recorded by
/// the block cache.
fn is_lone_fs_sysreg(opcode: Option<&str>) -> bool {
    matches!(opcode, Some("Mrs" | "Msr" | "MsrImm" | "Sys"))
}

/// See [`HelmEngine::lone_fs_sysreg_snapshot`].
struct LoneSysregSnapshot {
    pc: u64,
    vcpu: usize,
    scr_el3: u64,
    events_drained: u64,
}
