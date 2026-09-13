//! Debug memory inspection in full-system mode.
//!
//! The hot-path `MemInterface` on `HelmEngine` always reads the SE-mode
//! `FlatMem`. In `ExecMode::System` the guest's memory is the board's
//! `HelmAddressSpace` instead, so every inspection path built on the SE
//! accessor used to return zeros during a full-system run.
//!
//! These tests pin the FS behaviour of `debug_read_memory` /
//! `debug_write_memory`: the right address space, MMU translation on request,
//! ranges that span a page boundary, and an honest `None` for an address that
//! does not translate.

use helm_devices::NullCharBackend;
use helm_engine::platform::arm_virt::ArmVirtGicVersion;
use helm_engine::{ExecMode, HelmEngine, Isa};
use helm_timing::VirtualTiming;

const RAM_BASE: u64 = 0x4000_0000;

fn build_fs_engine() -> HelmEngine<VirtualTiming> {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        RAM_BASE,
        4 * 1024 * 1024,
    );
    engine
        .install_arm_virt_board(1, 1, ArmVirtGicVersion::V2, Box::new(NullCharBackend))
        .expect("arm-virt board installation should succeed");
    engine
}

#[test]
fn fs_debug_read_returns_system_memory_not_se_flatmem() {
    let mut engine = build_fs_engine();
    let marker: [u8; 8] = [0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04];

    engine
        .with_system_memory_mut(|sys| sys.ram.load_bytes(RAM_BASE, &marker))
        .expect("system memory should be present");

    // MMU is off out of reset, so translation is the identity and both
    // `translate` settings must agree.
    let translated = engine
        .debug_read_memory(RAM_BASE, marker.len(), true)
        .expect("translated read should succeed with the MMU off");
    let raw = engine
        .debug_read_memory(RAM_BASE, marker.len(), false)
        .expect("untranslated read should succeed");

    assert_eq!(translated, marker, "debug read must see system memory");
    assert_eq!(raw, marker, "identity translation must match the raw read");
}

#[test]
fn fs_debug_read_spans_a_page_boundary() {
    let mut engine = build_fs_engine();

    // 16 bytes straddling the 4 KiB boundary the chunking loop splits on:
    // 8 below, 8 at and above.
    let base = RAM_BASE + 0x1000 - 8;
    let payload: Vec<u8> = (0u8..16).collect();
    engine
        .with_system_memory_mut(|sys| sys.ram.load_bytes(base, &payload))
        .expect("system memory should be present");

    let got = engine
        .debug_read_memory(base, payload.len(), true)
        .expect("page-spanning read should succeed");

    assert_eq!(
        got, payload,
        "read must not lose or reorder bytes at a page edge"
    );
}

#[test]
fn fs_debug_write_lands_in_system_memory_and_reads_back() {
    let mut engine = build_fs_engine();
    let payload: Vec<u8> = (0u8..24).rev().collect();
    let base = RAM_BASE + 0x2000 - 4;

    assert!(
        engine.debug_write_memory(base, &payload, true),
        "page-spanning write should succeed"
    );

    let got = engine
        .debug_read_memory(base, payload.len(), true)
        .expect("read-back should succeed");
    assert_eq!(got, payload, "write must be visible to a subsequent read");
}

#[test]
fn fs_debug_read_reports_translation_failure_instead_of_guessing() {
    let mut engine = build_fs_engine();

    // Turn the MMU on with TTBR0_EL1 pointing at a page of zeros, so every
    // walk hits an invalid descriptor. A debug read of a VA must then say it
    // could not translate rather than fall back to treating the VA as a PA --
    // a plausible-looking wrong answer is what this whole path replaced.
    let table = RAM_BASE + 0x10_0000;
    engine
        .with_system_memory_mut(|sys| sys.ram.load_bytes(table, &[0u8; 0x1000]))
        .expect("system memory should be present");
    engine
        .with_a64_state_mut(|a64| {
            a64.current_el = 1;
            a64.ttbr0_el1 = table;
            a64.tcr_el1 = 0x0000_0000_8010_1519; // 4 KiB granule, 48-bit VA
            a64.sctlr_el1 |= 1; // M
        })
        .expect("aarch64 state should be present");

    let got = engine.debug_read_memory(0x0000_1234_5678_9000, 8, true);
    assert!(
        got.is_none(),
        "an untranslatable VA must report failure, got {got:?}"
    );

    // The same address read as a physical one is a different question, and the
    // caller is allowed to ask it.
    assert!(
        engine.debug_read_memory(RAM_BASE, 8, false).is_some(),
        "an untranslated read of backed RAM should still succeed"
    );
}

#[test]
fn fs_debug_read_of_unbacked_physical_memory_yields_zeros() {
    // Documents an inherited limitation rather than asserting a desired one:
    // `HelmAddressSpace::read` answers 0 for an address with neither RAM nor a
    // device behind it, so a debug read of such an address cannot distinguish
    // "zero" from "nothing here". Translation failure *is* reported (see
    // above); this gap is only for addresses that translate to unbacked space.
    let mut engine = build_fs_engine();
    let got = engine.debug_read_memory(0x8000_0000_0000, 8, false);
    assert_eq!(
        got,
        Some(vec![0u8; 8]),
        "unbacked physical reads currently read as zeros"
    );
}

#[test]
fn se_mode_debug_read_still_uses_flat_memory() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Syscall,
        VirtualTiming::new(1.0),
        RAM_BASE,
        1024 * 1024,
    );
    let marker: [u8; 4] = [0xAA, 0xBB, 0xCC, 0xDD];
    engine.load_bytes(RAM_BASE, &marker);

    let got = engine
        .debug_read_memory(RAM_BASE, marker.len(), true)
        .expect("SE read should succeed");
    assert_eq!(got, marker, "SE mode must still read the flat memory");
}
