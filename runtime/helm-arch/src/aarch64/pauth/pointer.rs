//! Arm ARM `AddPAC`, `Auth`, `Strip` and `AddPACGA`, with the Enable bits,
//! the `HCR_EL2.API` / `SCR_EL3.API` traps and the FEAT_FPAC failure
//! exception, keyed on what the vCPU's ID registers advertise. Issue #295.
//!
//! What a vCPU implements is read from ID_AA64ISAR1_EL1 (APA/API/GPA/GPI) and
//! ID_AA64ISAR2_EL1 (APA3/GPA3) on every use, so a model change takes effect
//! at once and nothing here needs checkpointing.

use super::{compute_pac, PacAlgorithm};
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::mmu::regime_el;

const HCR_TGE: u64 = 1 << 27;
const HCR_E2H: u64 = 1 << 34;
const HCR_API: u64 = 1 << 41;
const SCR_NS: u64 = 1;
const SCR_API: u64 = 1 << 17;
const SCR_EEL2: u64 = 1 << 18;

/// ESR_ELx.IL: a 32-bit instruction.
const ESR_IL: u32 = 1 << 25;
/// Exception class of a trapped PAuth instruction (`TrapPACUse`).
pub const EC_PAC_TRAP: u32 = 0x09 << 26;
/// Exception class of a failed authentication under FEAT_FPAC.
pub const EC_PAC_FAIL: u32 = 0x1C << 26;

/// How a vCPU implements one half (address or generic) of pointer
/// authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauthImpl {
    /// Not implemented: the hint forms are NOPs, everything else UNDEFINED.
    None,
    /// An IMPLEMENTATION DEFINED algorithm (API/GPI). helm keeps its legacy
    /// behaviour here: every PAC and AUT returns the pointer unchanged, PACGA
    /// returns 0, and nothing traps.
    ImpDef,
    /// An architected algorithm at an ID-register `level`: 1 FEAT_PAuth,
    /// 2 FEAT_EPAC, 3 FEAT_PAuth2, 4 FEAT_FPAC, 5 FEAT_FPACCOMBINE.
    Architected { alg: PacAlgorithm, level: u8 },
}

/// What the vCPU's ID registers advertise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PauthFeatures {
    /// Address authentication: PAC*, AUT*, XPAC*, the combined forms.
    pub addr: PauthImpl,
    /// Generic authentication: PACGA.
    pub generic: PauthImpl,
}

fn nibble(reg: u64, shift: u32) -> u8 {
    ((reg >> shift) & 0xF) as u8
}

impl PauthFeatures {
    /// Read the advertisement from ID_AA64ISAR1_EL1 and ID_AA64ISAR2_EL1.
    pub fn of(a: &Aarch64ArchState) -> Self {
        let pick = |q5: u8, q3: u8, imp: u8| match (q5, q3, imp) {
            (0, 0, 0) => PauthImpl::None,
            (0, 0, _) => PauthImpl::ImpDef,
            (0, l, _) => PauthImpl::Architected {
                alg: PacAlgorithm::Qarma3,
                level: l.min(5),
            },
            (l, _, _) => PauthImpl::Architected {
                alg: PacAlgorithm::Qarma5,
                level: l.min(5),
            },
        };
        let isar1 = a.id_aa64isar1_el1;
        let isar2 = a.id_aa64isar2_el1;
        Self {
            addr: pick(nibble(isar1, 4), nibble(isar2, 12), nibble(isar1, 8)),
            generic: pick(nibble(isar1, 24), nibble(isar2, 8), nibble(isar1, 28)),
        }
    }

    /// Whether either half runs an architected algorithm, so the PAC hints are
    /// real instructions and not NOPs.
    pub fn is_architected(&self) -> bool {
        matches!(self.addr, PauthImpl::Architected { .. })
            || matches!(self.generic, PauthImpl::Architected { .. })
    }
}

/// One of the four address keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacKey {
    Ia,
    Ib,
    Da,
    Db,
}

impl PacKey {
    /// The key an instruction names: `data` picks D over I, `b` picks B over A.
    pub fn from_bits(data: bool, b: bool) -> Self {
        match (data, b) {
            (false, false) => Self::Ia,
            (false, true) => Self::Ib,
            (true, false) => Self::Da,
            (true, true) => Self::Db,
        }
    }

    fn is_data(self) -> bool {
        matches!(self, Self::Da | Self::Db)
    }

    /// `keynumber`: 0 for an A key, 1 for a B key.
    fn number(self) -> u64 {
        u64::from(matches!(self, Self::Ib | Self::Db))
    }

    /// SCTLR_ELx.EnIA / EnIB / EnDA / EnDB.
    fn enable_bit(self) -> u64 {
        match self {
            Self::Ia => 1 << 31,
            Self::Ib => 1 << 30,
            Self::Da => 1 << 27,
            Self::Db => 1 << 13,
        }
    }

    /// (`K<127:64>`, `K<63:0>`) = (KeyHi, KeyLo).
    fn key(self, a: &Aarch64ArchState) -> (u64, u64) {
        let k = match self {
            Self::Ia => a.apia_key,
            Self::Ib => a.apib_key,
            Self::Da => a.apda_key,
            Self::Db => a.apdb_key,
        };
        (k[1], k[0])
    }
}

/// An exception an authentication instruction takes instead of completing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacException {
    pub target_el: u8,
    /// The full ESR value.
    pub syndrome: u32,
}

/// The translation-regime state AddPAC/Auth/Strip read.
#[derive(Debug, Clone, Copy)]
pub struct Regime {
    /// The regime has an upper and a lower VA range (EL1&0, or EL2&0 with E2H).
    pub two_ranges: bool,
    /// TCR_ELx of the regime.
    pub tcr: u64,
}

impl Regime {
    fn of(a: &Aarch64ArchState) -> (Self, u64) {
        match regime_el(a.current_el, a.hcr_el2) {
            0 | 1 => (
                Self {
                    two_ranges: true,
                    tcr: a.tcr_el1,
                },
                a.sctlr_el1,
            ),
            2 => (
                Self {
                    two_ranges: a.hcr_el2 & HCR_E2H != 0,
                    tcr: a.tcr_el2,
                },
                a.sctlr_el2,
            ),
            _ => (
                Self {
                    two_ranges: false,
                    tcr: a.tcr_el3,
                },
                a.sctlr_el3,
            ),
        }
    }

    fn bit(&self, n: u32) -> bool {
        (self.tcr >> n) & 1 != 0
    }

    /// `EffectiveTBI(ptr, IsInstr, el)`.
    fn effective_tbi(&self, ptr: u64, is_instr: bool) -> bool {
        let (tbi, tbid) = if self.two_ranges {
            if ptr >> 55 & 1 != 0 {
                (self.bit(38), self.bit(52))
            } else {
                (self.bit(37), self.bit(51))
            }
        } else {
            (self.bit(20), self.bit(29))
        };
        tbi && (!tbid || !is_instr)
    }

    /// `CalculateBottomPACBit(top_bit)`. An out-of-range TxSZ is forced into
    /// 16..=48, the Constraint_FORCE choice (as QEMU makes it).
    fn bottom_pac_bit(&self, top_bit: bool) -> u32 {
        let tsz = if self.two_ranges && top_bit {
            (self.tcr >> 16) & 0x3F
        } else {
            self.tcr & 0x3F
        };
        64 - tsz.clamp(16, 48) as u32
    }

    /// The AddPAC `selbit`: which range the pointer belongs to.
    fn selbit(&self, ptr: u64, data: bool, tbi: bool) -> bool {
        if self.two_ranges {
            let use55 = if data {
                self.bit(38) || self.bit(37)
            } else {
                (self.bit(38) && !self.bit(52)) || (self.bit(37) && !self.bit(51))
            };
            ptr >> if use55 { 55 } else { 63 } & 1 != 0
        } else {
            ptr >> if tbi { 55 } else { 63 } & 1 != 0
        }
    }
}

/// Bits `hi..=lo` set.
fn field(hi: u32, lo: u32) -> u64 {
    debug_assert!(hi >= lo && hi < 64);
    (u64::MAX >> (63 - hi)) & !((1u64 << lo) - 1)
}

/// `ptr` with its PAC field replaced by copies of `ext`: the bits from
/// `bottom` up to bit 55 (with TBI) or bit 63 (without).
fn extend(ptr: u64, ext: bool, bottom: u32, tbi: bool) -> u64 {
    let f = field(if tbi { 55 } else { 63 }, bottom);
    (ptr & !f) | if ext { f } else { 0 }
}

/// Arm ARM `AddPAC(ptr, modifier, K, data)` for an architected algorithm.
pub fn add_pac_raw(
    regime: Regime,
    ptr: u64,
    modifier: u64,
    key: (u64, u64),
    data: bool,
    alg: PacAlgorithm,
    level: u8,
) -> u64 {
    let tbi = regime.effective_tbi(ptr, !data);
    let top_bit = if tbi { 55 } else { 63 };
    let selbit = regime.selbit(ptr, data, tbi);
    let bottom = regime.bottom_pac_bit(selbit);
    let ext_ptr = extend(ptr, selbit, bottom, tbi);
    let mut pac = compute_pac(ext_ptr, modifier, key.0, key.1, alg);
    let ext = ptr & field(top_bit, bottom);
    if ext != 0 && ext != field(top_bit, bottom) {
        if level == 2 {
            pac = 0; // FEAT_EPAC: PAC = Zeros(64), top byte included
        } else if level < 3 {
            pac ^= 1 << (top_bit - 1); // FEAT_PAuth
        }
    }
    let mid = field(54, bottom);
    let top = field(63, 56);
    let sel = u64::from(selbit) << 55;
    let low = ptr & ((1u64 << bottom) - 1);
    if level < 3 {
        let hi = if tbi { ptr & top } else { pac & top };
        hi | sel | (pac & mid) | low
    } else {
        // FEAT_PAuth2 XORs the PAC into the pointer.
        let hi = if tbi { ptr & top } else { (ptr ^ pac) & top };
        hi | sel | ((ptr ^ pac) & mid) | low
    }
}

/// Arm ARM `Auth(ptr, modifier, K, data, keynumber, is_combined)` for an
/// architected algorithm. `Err(error_code)` is a FEAT_FPAC failure, with
/// `error_code` = data:keynumber for ESR_ELx.ISS<1:0>.
#[allow(clippy::too_many_arguments)]
pub fn auth_raw(
    regime: Regime,
    ptr: u64,
    modifier: u64,
    key: (u64, u64),
    data: bool,
    keynumber: u64,
    is_combined: bool,
    alg: PacAlgorithm,
    level: u8,
) -> Result<u64, u32> {
    let tbi = regime.effective_tbi(ptr, !data);
    let b55 = ptr >> 55 & 1 != 0;
    let bottom = regime.bottom_pac_bit(b55);
    let original = extend(ptr, b55, bottom, tbi);
    let pac = compute_pac(original, modifier, key.0, key.1, alg);
    let mid = field(54, bottom);
    let top = field(63, 56);
    if level < 3 {
        let good = (pac & mid) == (ptr & mid) && (tbi || (pac & top) == (ptr & top));
        if good {
            return Ok(original);
        }
        let error_code = (keynumber << 1) | (keynumber ^ 1);
        return Ok(if tbi {
            (original & !field(54, 53)) | (error_code << 53)
        } else {
            (original & !field(62, 61)) | (error_code << 61)
        });
    }
    let mut result = ptr ^ (pac & mid);
    if !tbi {
        result ^= pac & top;
    }
    let fpac = level >= 5 || (level == 4 && !is_combined);
    if fpac {
        let r55 = result >> 55 & 1 != 0;
        let want_mid = if r55 { field(54, bottom) } else { 0 };
        let want_top = if r55 { top } else { 0 };
        if result & mid != want_mid || (!tbi && result & top != want_top) {
            return Err(((u32::from(data)) << 1) | keynumber as u32);
        }
    }
    Ok(result)
}

/// Arm ARM `Strip(A, data)`.
pub fn strip_raw(regime: Regime, ptr: u64, data: bool) -> u64 {
    let tbi = regime.effective_tbi(ptr, !data);
    let b55 = ptr >> 55 & 1 != 0;
    extend(ptr, b55, regime.bottom_pac_bit(b55), tbi)
}

fn have_el2(a: &Aarch64ArchState) -> bool {
    (a.id_aa64pfr0_el1 >> 8) & 0xF != 0
}

fn have_el3(a: &Aarch64ArchState) -> bool {
    (a.id_aa64pfr0_el1 >> 12) & 0xF != 0
}

fn el2_enabled(a: &Aarch64ArchState) -> bool {
    have_el2(a) && (!have_el3(a) || a.scr_el3 & (SCR_NS | SCR_EEL2) != 0)
}

/// The `TrapEL2` / `TrapEL3` checks of AddPAC, Auth and AddPACGA.
fn check_trap(a: &Aarch64ArchState) -> Result<(), PacException> {
    let hcr = a.hcr_el2;
    let trap_el2 = match a.current_el {
        0 => el2_enabled(a) && hcr & HCR_API == 0 && (hcr & HCR_TGE == 0 || hcr & HCR_E2H == 0),
        1 => el2_enabled(a) && hcr & HCR_API == 0,
        _ => false,
    };
    let trap_el3 = a.current_el < 3 && have_el3(a) && a.scr_el3 & SCR_API == 0;
    let target_el = if trap_el2 {
        2
    } else if trap_el3 {
        3
    } else {
        return Ok(());
    };
    Err(PacException {
        target_el,
        syndrome: EC_PAC_TRAP | ESR_IL,
    })
}

/// `PACFailException(syndrome)`.
fn pac_fail(a: &Aarch64ArchState, error_code: u32) -> PacException {
    let target_el = match a.current_el {
        0 if el2_enabled(a) && a.hcr_el2 & HCR_TGE != 0 => 2,
        0 => 1,
        el => el,
    };
    PacException {
        target_el,
        syndrome: EC_PAC_FAIL | ESR_IL | error_code,
    }
}

/// `AddPACxx(ptr, modifier)`: PACIA, PACIZA, PACIASP, ... and their B/D forms.
pub fn add_pac(
    a: &Aarch64ArchState,
    ptr: u64,
    modifier: u64,
    key: PacKey,
) -> Result<u64, PacException> {
    let PauthImpl::Architected { alg, level } = PauthFeatures::of(a).addr else {
        return Ok(ptr);
    };
    let (regime, sctlr) = Regime::of(a);
    if sctlr & key.enable_bit() == 0 {
        return Ok(ptr);
    }
    check_trap(a)?;
    Ok(add_pac_raw(
        regime,
        ptr,
        modifier,
        key.key(a),
        key.is_data(),
        alg,
        level,
    ))
}

/// `AuthXX(ptr, modifier, is_combined)`: AUTIA, AUTIASP, RETAA, LDRAA, ...
pub fn auth(
    a: &Aarch64ArchState,
    ptr: u64,
    modifier: u64,
    key: PacKey,
    is_combined: bool,
) -> Result<u64, PacException> {
    let PauthImpl::Architected { alg, level } = PauthFeatures::of(a).addr else {
        return Ok(ptr);
    };
    let (regime, sctlr) = Regime::of(a);
    if sctlr & key.enable_bit() == 0 {
        return Ok(ptr);
    }
    check_trap(a)?;
    auth_raw(
        regime,
        ptr,
        modifier,
        key.key(a),
        key.is_data(),
        key.number(),
        is_combined,
        alg,
        level,
    )
    .map_err(|code| pac_fail(a, code))
}

/// `Strip(ptr, data)`: XPACI, XPACD, XPACLRI. Neither enabled nor trapped.
pub fn strip(a: &Aarch64ArchState, ptr: u64, data: bool) -> u64 {
    match PauthFeatures::of(a).addr {
        PauthImpl::Architected { .. } => strip_raw(Regime::of(a).0, ptr, data),
        _ => ptr,
    }
}

/// `AddPACGA(x, y)`: PACGA. No Enable bit.
pub fn add_pac_ga(a: &Aarch64ArchState, x: u64, y: u64) -> Result<u64, PacException> {
    let PauthImpl::Architected { alg, .. } = PauthFeatures::of(a).generic else {
        return Ok(0);
    };
    check_trap(a)?;
    let pac = compute_pac(x, y, a.apga_key[1], a.apga_key[0], alg);
    Ok(pac & 0xFFFF_FFFF_0000_0000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_masks_are_inclusive() {
        assert_eq!(field(63, 56), 0xFF00_0000_0000_0000);
        assert_eq!(field(54, 48), 0x007F_0000_0000_0000);
        assert_eq!(field(0, 0), 1);
    }

    #[test]
    fn the_architected_level_and_algorithm_come_from_the_id_registers() {
        let mut a = Aarch64ArchState::new();
        a.id_aa64isar1_el1 = (3 << 4) | (1 << 8) | (1 << 24);
        a.id_aa64isar2_el1 = 0;
        let f = PauthFeatures::of(&a);
        assert_eq!(
            f.addr,
            PauthImpl::Architected {
                alg: PacAlgorithm::Qarma5,
                level: 3
            }
        );
        a.id_aa64isar1_el1 = 1 << 8;
        assert_eq!(PauthFeatures::of(&a).addr, PauthImpl::ImpDef);
        assert!(!PauthFeatures::of(&a).is_architected());
        a.id_aa64isar1_el1 = 0;
        assert_eq!(PauthFeatures::of(&a).addr, PauthImpl::None);
    }
}
