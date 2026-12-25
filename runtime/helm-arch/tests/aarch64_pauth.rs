//! Pointer authentication executes as the Arm ARM specifies (#295).
//!
//! helm ran every PAC/AUT/XPAC instruction as identity, left PACGA and
//! LDRAA/LDRAB undecoded, ignored SCTLR_ELx.EnIA/EnIB/EnDA/EnDB and the
//! HCR_EL2.API / SCR_EL3.API traps, and mis-decoded the combined branches
//! (RETAA ran as RET through X31, i.e. a jump to 0). The ID registers
//! advertised an IMPLEMENTATION DEFINED algorithm, so nothing exercised a real
//! one.
//!
//! Expected values come from QEMU 11.1.4 TCG (`-cpu max,pauth-qarma5=on` /
//! `pauth-qarma3=on`, which implement FEAT_FPACCOMBINE) on a bare-metal EL1
//! probe, or follow from them through the Arm ARM `AddPAC`/`Auth` pseudocode
//! (noted per case). Never from helm.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_core::{AccessType, MemFault, MemInterface};

struct Mem(Vec<u8>);
impl MemInterface for Mem {
    fn read(&mut self, addr: u64, size: usize, _: AccessType) -> Result<u64, MemFault> {
        let off = (addr & 0xFF_FFFF) as usize;
        let mut b = [0u8; 8];
        b[..size].copy_from_slice(
            self.0
                .get(off..off + size)
                .ok_or(MemFault::AccessFault { addr })?,
        );
        Ok(u64::from_le_bytes(b))
    }
    fn write(&mut self, addr: u64, size: usize, v: u64, _: AccessType) -> Result<(), MemFault> {
        let off = (addr & 0xFF_FFFF) as usize;
        self.0
            .get_mut(off..off + size)
            .ok_or(MemFault::AccessFault { addr })?
            .copy_from_slice(&v.to_le_bytes()[..size]);
        Ok(())
    }
}

const K_HI: u64 = 0x84be_85ce_9804_e94b;
const K_LO: u64 = 0xec28_02d4_e0a4_88e9;
const MODIFIER: u64 = 0x477d_469d_ec0b_8762;
const LOW_PTR: u64 = 0x0000_aaaa_bbbb_ccc0;
const HIGH_PTR: u64 = 0xffff_8000_1234_5670;
const TCR_48BIT: u64 = 0x10 | (0x10 << 16); // T0SZ = T1SZ = 16
const TCR_48BIT_TBI: u64 = TCR_48BIT | (1 << 37) | (1 << 38);
const TCR_39BIT: u64 = 0x19 | (0x19 << 16); // T0SZ = T1SZ = 25
const CODE: u64 = 0x40_0000;
const VBAR: u64 = 0x20_0000;

/// ID_AA64ISAR1_EL1 with APA = `level` (QARMA5) and GPA = 1.
fn isar1_qarma5(level: u64) -> u64 {
    (level << 4) | (1 << 24)
}

/// An EL1 vCPU with QARMA5 at `apa_level`, all four keys set as on the QEMU
/// probe, every Enable bit on, the MMU off and TCR_EL1 = `tcr`.
fn cpu(apa_level: u64, tcr: u64) -> (Aarch64ArchState, Mem) {
    let mut a = Aarch64ArchState::new();
    a.current_el = 1;
    a.spsel = true;
    a.pc = CODE;
    a.vbar_el1 = VBAR;
    a.vbar_el2 = VBAR + 0x1_0000;
    a.id_aa64isar1_el1 = isar1_qarma5(apa_level);
    a.id_aa64isar2_el1 = 0;
    a.apia_key = [K_LO, K_HI];
    a.apib_key = [K_LO ^ 0x2222, K_HI ^ 0x1111];
    a.apda_key = [K_LO ^ 0x4444, K_HI ^ 0x3333];
    a.apdb_key = [K_LO ^ 0x6666, K_HI ^ 0x5555];
    a.apga_key = [K_LO, K_HI];
    a.sctlr_el1 |= (1 << 31) | (1 << 30) | (1 << 27) | (1 << 13);
    a.tcr_el1 = tcr;
    (a, Mem(vec![0; 16 << 20]))
}

/// Execute one instruction. Returns the raw syndrome if it took an exception.
fn step(a: &mut Aarch64ArchState, m: &mut Mem, raw: u32) -> Option<u32> {
    let el = a.current_el;
    let pc = a.pc;
    let Ok(insn) = helm_arch::aarch64::decode::decode(raw, pc) else {
        panic!("{raw:#010x} did not decode");
    };
    let written = helm_arch::aarch64::execute::execute(&insn, a, m, None).expect("execute");
    if !written {
        a.pc += 4;
    }
    let took =
        a.current_el != el || (a.pc & !0xFFFF) == VBAR || (a.pc & !0xFFFF) == VBAR + 0x1_0000;
    let esr = match a.current_el {
        2 => a.esr_el2 as u32,
        _ => a.esr_el1 as u32,
    };
    took.then_some(esr)
}

fn ec(esr: u32) -> u32 {
    esr >> 26
}

// Encodings.
fn pacia(d: u32, n: u32) -> u32 {
    0xDAC1_0000 | (n << 5) | d
}
fn pacib(d: u32, n: u32) -> u32 {
    0xDAC1_0400 | (n << 5) | d
}
fn pacda(d: u32, n: u32) -> u32 {
    0xDAC1_0800 | (n << 5) | d
}
fn pacdb(d: u32, n: u32) -> u32 {
    0xDAC1_0C00 | (n << 5) | d
}
fn autia(d: u32, n: u32) -> u32 {
    0xDAC1_1000 | (n << 5) | d
}
fn autdb(d: u32, n: u32) -> u32 {
    0xDAC1_1C00 | (n << 5) | d
}
fn paciza(d: u32) -> u32 {
    0xDAC1_23E0 | d
}
fn pacdza(d: u32) -> u32 {
    0xDAC1_2BE0 | d
}
fn xpaci(d: u32) -> u32 {
    0xDAC1_43E0 | d
}
fn xpacd(d: u32) -> u32 {
    0xDAC1_47E0 | d
}
fn pacga(d: u32, n: u32, m: u32) -> u32 {
    0x9AC0_3000 | (m << 16) | (n << 5) | d
}
fn braa(n: u32, m: u32) -> u32 {
    0xD71F_0800 | (n << 5) | m
}
fn brabz(n: u32) -> u32 {
    0xD61F_0C1F | (n << 5)
}
fn blraaz(n: u32) -> u32 {
    0xD63F_081F | (n << 5)
}
fn ldraa(t: u32, n: u32, simm10: i32, wback: bool) -> u32 {
    let s = ((simm10 >> 9) & 1) as u32;
    let imm9 = (simm10 as u32) & 0x1FF;
    0xF820_0400 | (s << 22) | (imm9 << 12) | (u32::from(wback) << 11) | (n << 5) | t
}
fn ldrab(t: u32, n: u32, simm10: i32, wback: bool) -> u32 {
    ldraa(t, n, simm10, wback) | (1 << 23)
}
const RETAA: u32 = 0xD65F_0BFF;
const RETAB: u32 = 0xD65F_0FFF;
const ERETAA: u32 = 0xD69F_0BFF;
const PACIASP: u32 = 0xD503_233F;
const AUTIASP: u32 = 0xD503_23BF;
const PACIA1716: u32 = 0xD503_211F;
const XPACLRI: u32 = 0xD503_20FF;

// ── AddPAC: the QEMU known answers (FPACCOMBINE, so the PAuth2 XOR form) ──

#[test]
fn pacia_pacib_pacda_pacdb_insert_the_architected_qarma5_pac() {
    for (enc, want) in [
        (pacia as fn(u32, u32) -> u32, 0xc401_aaaa_bbbb_ccc0u64),
        (pacib, 0x5e50_aaaa_bbbb_ccc0),
        (pacda, 0x8a45_aaaa_bbbb_ccc0),
        (pacdb, 0xd749_aaaa_bbbb_ccc0),
    ] {
        let (mut a, mut m) = cpu(5, TCR_48BIT);
        a.x[0] = LOW_PTR;
        a.x[1] = MODIFIER;
        assert_eq!(step(&mut a, &mut m, enc(0, 1)), None);
        assert_eq!(a.x[0], want, "{:#010x}", enc(0, 1));
    }
}

#[test]
fn pacia_signs_an_upper_range_pointer_and_keeps_bit_55() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[0] = HIGH_PTR;
    a.x[1] = MODIFIER;
    step(&mut a, &mut m, pacia(0, 1));
    assert_eq!(a.x[0], 0xb2d5_8000_1234_5670);
}

#[test]
fn with_top_byte_ignore_the_pac_leaves_the_tag_byte_alone() {
    let (mut a, mut m) = cpu(5, TCR_48BIT_TBI);
    a.x[0] = LOW_PTR;
    a.x[1] = MODIFIER;
    step(&mut a, &mut m, pacia(0, 1));
    assert_eq!(a.x[0], 0x0001_aaaa_bbbb_ccc0);
    a.x[2] = LOW_PTR;
    step(&mut a, &mut m, pacda(2, 1));
    assert_eq!(a.x[2], 0x0045_aaaa_bbbb_ccc0);
}

#[test]
fn a_39_bit_va_widens_the_pac_and_pauth2_does_not_corrupt_a_bad_pointer() {
    let (mut a, mut m) = cpu(5, TCR_39BIT);
    a.x[0] = LOW_PTR; // bits 47:39 are not an extension of bit 38
    a.x[1] = MODIFIER;
    step(&mut a, &mut m, pacia(0, 1));
    assert_eq!(a.x[0], 0xf053_5c2a_bbbb_ccc0);
}

// ── Pre-PAuth2 insertion and corruption (Arm ARM AddPAC; derived from the
//    QEMU PAC values above, since PAuth2 XORs into all-zero or all-one bits) ──

#[test]
fn pauth1_inserts_the_pac_instead_of_xoring_it() {
    let (mut a, mut m) = cpu(1, TCR_48BIT);
    a.x[0] = HIGH_PTR;
    a.x[1] = MODIFIER;
    step(&mut a, &mut m, pacia(0, 1));
    // PAuth2 gave NOT(PAC) in the all-ones extension bits; PAuth1 gives PAC.
    assert_eq!(a.x[0], 0x4daa_8000_1234_5670);
}

#[test]
fn pauth1_flips_pac_bit_62_and_epac_zeroes_the_pac_for_a_bad_pointer() {
    let (mut a, mut m) = cpu(1, TCR_39BIT);
    a.x[0] = LOW_PTR;
    a.x[1] = MODIFIER;
    step(&mut a, &mut m, pacia(0, 1));
    assert_eq!(a.x[0], 0xb053_f6aa_bbbb_ccc0, "PAuth: PAC<62> inverted");
    let (mut a, mut m) = cpu(2, TCR_39BIT);
    a.x[0] = LOW_PTR;
    a.x[1] = MODIFIER;
    step(&mut a, &mut m, pacia(0, 1));
    // FEAT_EPAC: AddPAC sets PAC = Zeros(64) for a pointer with bad extension
    // bits, so nothing of the PAC reaches the top byte either: only bit 55
    // (0) and ptr<38:0> survive. The first version of this test asserted
    // 0x8000_002a_bbbb_ccc0, copied from an implementation that cleared only
    // PAC<62:39> and let PAC<63> through (review of PR #298, #295).
    assert_eq!(a.x[0], 0x0000_002a_bbbb_ccc0, "EPAC: PAC = Zeros(64)");
}

// ── Auth and Strip ──

#[test]
fn autia_restores_a_correctly_signed_pointer() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[0] = 0xc401_aaaa_bbbb_ccc0;
    a.x[1] = MODIFIER;
    assert_eq!(step(&mut a, &mut m, autia(0, 1)), None);
    assert_eq!(a.x[0], LOW_PTR);
}

#[test]
fn a_failed_aut_raises_the_fpac_exception_with_data_and_key_in_the_iss() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[0] = 0xc401_aaaa_bbbb_ccc0;
    a.x[1] = MODIFIER ^ 1;
    let esr = step(&mut a, &mut m, autia(0, 1)).expect("FPAC exception");
    assert_eq!((ec(esr), esr & 3), (0x1C, 0b00), "instruction key A");
    assert_eq!(a.elr_el1, CODE);
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[0] = 0xd749_aaaa_bbbb_ccc0;
    a.x[1] = MODIFIER ^ 1;
    let esr = step(&mut a, &mut m, autdb(0, 1)).expect("FPAC exception");
    assert_eq!((ec(esr), esr & 3), (0x1C, 0b11), "data key B");
}

#[test]
fn without_fpac_a_failed_aut_returns_a_pointer_carrying_the_error_code() {
    // PAuth (level 1): original_ptr<63>:error_code:original_ptr<60:0>, with
    // error_code = keynumber:NOT(keynumber) = '01' for key A.
    let (mut a, mut m) = cpu(1, TCR_48BIT);
    a.x[0] = 0xc401_aaaa_bbbb_ccc0;
    a.x[1] = MODIFIER ^ 1;
    assert_eq!(step(&mut a, &mut m, autia(0, 1)), None);
    assert_eq!(a.x[0], 0x2000_aaaa_bbbb_ccc0);
}

#[test]
fn xpaci_and_xpacd_strip_the_pac() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[0] = 0xc401_aaaa_bbbb_ccc0;
    a.x[1] = 0xb2d5_8000_1234_5670;
    step(&mut a, &mut m, xpaci(0));
    step(&mut a, &mut m, xpacd(1));
    assert_eq!((a.x[0], a.x[1]), (LOW_PTR, HIGH_PTR));
}

// ── PACGA ──

#[test]
fn pacga_returns_the_top_half_of_computepac() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[1] = 0xfb62_3599_da6e_8127;
    a.x[2] = MODIFIER;
    step(&mut a, &mut m, pacga(0, 1, 2));
    assert_eq!(a.x[0], 0xc003_b939_0000_0000);
}

#[test]
fn qarma3_advertised_in_isar2_selects_the_qarma3_cipher() {
    let (mut a, mut m) = cpu(0, TCR_48BIT);
    a.id_aa64isar1_el1 = 0;
    a.id_aa64isar2_el1 = (5 << 12) | (1 << 8); // APA3 = 5, GPA3 = 1
    a.x[1] = 0xfb62_3599_da6e_8127;
    a.x[2] = MODIFIER;
    step(&mut a, &mut m, pacga(0, 1, 2));
    assert_eq!(a.x[0], 0xc8b7_fdc1_0000_0000);
}

// ── Enables, traps, and no PAuth at all ──

#[test]
fn a_clear_enable_bit_returns_the_pointer_unchanged() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.sctlr_el1 &= !(1 << 31); // EnIA
    a.x[0] = LOW_PTR;
    a.x[1] = MODIFIER;
    step(&mut a, &mut m, pacia(0, 1));
    assert_eq!(a.x[0], LOW_PTR);
    a.x[2] = LOW_PTR;
    step(&mut a, &mut m, pacib(2, 1)); // EnIB still set
    assert_eq!(a.x[2], 0x5e50_aaaa_bbbb_ccc0);
}

#[test]
fn hcr_el2_api_clear_traps_pac_use_from_el1_to_el2() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.id_aa64pfr0_el1 |= 1 << 8; // EL2 implemented
    a.scr_el3 = 1;
    a.hcr_el2 = 0;
    a.x[0] = LOW_PTR;
    a.x[1] = MODIFIER;
    let esr = step(&mut a, &mut m, pacia(0, 1)).expect("trap");
    assert_eq!((a.current_el, ec(esr), a.x[0]), (2, 0x09, LOW_PTR));
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.id_aa64pfr0_el1 |= 1 << 8;
    a.scr_el3 = 1;
    a.hcr_el2 = 1 << 41; // API
    a.x[0] = LOW_PTR;
    a.x[1] = MODIFIER;
    assert_eq!(step(&mut a, &mut m, pacia(0, 1)), None);
    assert_eq!(a.x[0], 0xc401_aaaa_bbbb_ccc0);
}

#[test]
fn without_pauth_the_register_forms_are_undefined_and_the_hints_are_nops() {
    let (mut a, mut m) = cpu(0, TCR_48BIT);
    a.id_aa64isar1_el1 = 0;
    a.x[30] = LOW_PTR;
    a.x[0] = LOW_PTR;
    assert_eq!(step(&mut a, &mut m, PACIASP), None);
    assert_eq!(a.x[30], LOW_PTR);
    let esr = step(&mut a, &mut m, pacia(0, 1)).expect("UNDEFINED");
    assert_eq!(ec(esr), 0x00);
    assert_eq!(a.x[0], LOW_PTR);
}

#[test]
fn the_implementation_defined_advertisement_keeps_its_identity_behaviour() {
    // The reset state advertises API=1/GPI=1; until #296 that stays an
    // identity transform so existing boots are unchanged.
    let (mut a, mut m) = cpu(0, TCR_48BIT);
    a.id_aa64isar1_el1 = (1 << 8) | (1 << 28);
    a.x[0] = LOW_PTR;
    a.x[1] = MODIFIER;
    step(&mut a, &mut m, pacia(0, 1));
    assert_eq!(a.x[0], LOW_PTR);
}

// ── Hint forms ──

#[test]
fn paciasp_and_autiasp_sign_and_check_lr_with_sp() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[30] = LOW_PTR;
    a.sp_el1 = MODIFIER;
    step(&mut a, &mut m, PACIASP);
    assert_eq!(a.x[30], 0xc401_aaaa_bbbb_ccc0);
    step(&mut a, &mut m, AUTIASP);
    assert_eq!(a.x[30], LOW_PTR);
}

#[test]
fn pacia1716_signs_x17_with_x16_and_xpaclri_strips_lr() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[17] = LOW_PTR;
    a.x[16] = MODIFIER;
    step(&mut a, &mut m, PACIA1716);
    assert_eq!(a.x[17], 0xc401_aaaa_bbbb_ccc0);
    a.x[30] = 0xc401_aaaa_bbbb_ccc0;
    step(&mut a, &mut m, XPACLRI);
    assert_eq!(a.x[30], LOW_PTR);
}

// ── Combined branches, ERETAA, LDRAA/LDRAB ──

#[test]
fn retaa_returns_to_the_authenticated_lr_not_to_address_zero() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[30] = 0xc401_aaaa_bbbb_ccc0;
    a.sp_el1 = MODIFIER;
    assert_eq!(step(&mut a, &mut m, RETAA), None);
    assert_eq!(a.pc, LOW_PTR);
}

#[test]
fn retab_with_the_wrong_key_faults_under_fpaccombine() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[30] = 0xc401_aaaa_bbbb_ccc0; // signed with key A
    a.sp_el1 = MODIFIER;
    let esr = step(&mut a, &mut m, RETAB).expect("FPAC exception");
    assert_eq!((ec(esr), esr & 3), (0x1C, 0b01), "instruction key B");
}

#[test]
fn braa_branches_to_the_authenticated_target() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[1] = 0xc401_aaaa_bbbb_ccc0;
    a.x[2] = MODIFIER;
    step(&mut a, &mut m, braa(1, 2));
    assert_eq!(a.pc, LOW_PTR);
}

#[test]
fn blraaz_links_and_branches_and_brabz_decodes() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[1] = LOW_PTR;
    step(&mut a, &mut m, paciza(1));
    let pc = a.pc;
    step(&mut a, &mut m, blraaz(1));
    assert_eq!((a.pc, a.x[30]), (LOW_PTR, pc + 4));
    // BRABZ on a key-A signature fails (FPACCOMBINE).
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[1] = LOW_PTR;
    step(&mut a, &mut m, paciza(1));
    let esr = step(&mut a, &mut m, brabz(1)).expect("FPAC exception");
    assert_eq!(ec(esr), 0x1C);
}

#[test]
fn eretaa_returns_to_the_authenticated_elr() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.elr_el1 = 0xc401_aaaa_bbbb_ccc0;
    a.sp_el1 = MODIFIER;
    a.spsr_el1 = 0x3C5; // EL1h, DAIF masked
    step(&mut a, &mut m, ERETAA);
    assert_eq!(a.pc, LOW_PTR);
}

#[test]
fn ldraa_loads_through_the_authenticated_base_with_writeback() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    let base = 0x0010_0000u64;
    m.write(base + 16, 8, 0x1122_3344_5566_7788, AccessType::Store)
        .unwrap();
    a.x[1] = base;
    step(&mut a, &mut m, pacdza(1));
    assert_ne!(a.x[1], base);
    assert_eq!(step(&mut a, &mut m, ldraa(0, 1, 2, true)), None);
    assert_eq!((a.x[0], a.x[1]), (0x1122_3344_5566_7788, base + 16));
}

#[test]
fn ldrab_on_a_key_a_signature_faults_with_data_key_b() {
    let (mut a, mut m) = cpu(5, TCR_48BIT);
    a.x[1] = 0x0010_0000;
    step(&mut a, &mut m, pacdza(1));
    let esr = step(&mut a, &mut m, ldrab(0, 1, 0, false)).expect("FPAC exception");
    assert_eq!((ec(esr), esr & 3), (0x1C, 0b11));
}

// ── Decoding ──

#[test]
fn the_combined_branches_decode_with_a_in_bit_11_and_the_key_in_bit_10() {
    use helm_arch::aarch64::insn::Opcode::{self, *};
    let cases: [(u32, Opcode, u32, u32); 16] = [
        (RETAA, RetAut, 31, 31),
        (RETAB, RetAut, 31, 31),
        (0xD61F_083F, BrAutZ, 1, 31),  // BRAAZ X1
        (brabz(1), BrAutZ, 1, 31),     // BRABZ X1
        (braa(1, 2), BrAut, 1, 2),     // BRAA X1, X2
        (0xD71F_0C22, BrAut, 1, 2),    // BRAB X1, X2
        (blraaz(1), BlrAutZ, 1, 31),   // BLRAAZ X1
        (0xD63F_0C3F, BlrAutZ, 1, 31), // BLRABZ X1
        (0xD73F_0822, BlrAut, 1, 2),   // BLRAA X1, X2
        (0xD73F_0C22, BlrAut, 1, 2),   // BLRAB X1, X2
        (ERETAA, EretAut, 31, 31),
        (0xD69F_0FFF, EretAut, 31, 31), // ERETAB
        // The plain forms they sit next to.
        (0xD65F_03C0, Ret, 30, 0),
        (0xD61F_0020, Br, 1, 0),
        (0xD63F_0020, Blr, 1, 0),
        (0xD69F_03E0, Eret, 31, 0),
    ];
    for (raw, op, rn, rm) in cases {
        let i = helm_arch::aarch64::decode::decode(raw, 0).expect("decode");
        if op == Eret {
            assert_eq!(i.opcode, op, "{raw:#010x}"); // ERET has no operands
        } else {
            assert_eq!((i.opcode, i.rn, i.rm), (op, rn, rm), "{raw:#010x}");
        }
    }
}

#[test]
fn ldrab_with_a_positive_offset_is_not_a_prefetch_and_pacga_decodes() {
    use helm_arch::aarch64::insn::Opcode;
    let decode = |raw| {
        helm_arch::aarch64::decode::decode(raw, 0)
            .expect("decode")
            .opcode
    };
    assert_eq!(decode(ldrab(0, 1, 4, false)), Opcode::Ldra);
    assert_eq!(decode(ldraa(0, 1, -4, true)), Opcode::Ldra);
    assert_eq!(decode(pacga(0, 1, 2)), Opcode::Pacga);
    // PRFM (register offset) next to LDRAB stays a prefetch.
    assert_eq!(decode(0xF8A2_6820), Opcode::Prfm);
}
