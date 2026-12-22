//! SIMD/FP instruction tests -- ported from helm.git exec_simd.rs.
//!
//! Covers: CCMP immediate, SIMD Q/D register loads/stores, FMOV GPR<->FP,
//! vector EOR/CMEQ/INS/UMOV/MOVI/CMLT/ADD/DUP, string-processing patterns.
#![allow(dead_code)]
use super::harness::{cpu_with_code, step, CODE_BASE, DATA_BASE};

const BASE: u64 = CODE_BASE;

// -- CCMP immediate variant --------------------------------------------------

#[test]
fn ccmp_imm_eq_taken() {
    let (mut a, mut m) = cpu_with_code(&[
        0xF100_003F, // CMP X1, #0
        0x7A42_1800, // CCMP W0, #2, #0, NE
    ]);
    a.x[0] = 2;
    a.x[1] = 5;
    step(&mut a, &mut m).unwrap();
    step(&mut a, &mut m).unwrap();
    assert!(a.flag_z(), "CCMP W0=#2 vs W0=2 should set Z");
    assert!(a.flag_c(), "CCMP W0=#2 vs W0=2 should set C");
}

#[test]
fn ccmp_imm_gt_taken() {
    let (mut a, mut m) = cpu_with_code(&[
        0xF100_003F, // CMP X1, #0
        0x7A42_1800, // CCMP W0, #2, #0, NE
    ]);
    a.x[0] = 5;
    a.x[1] = 3;
    step(&mut a, &mut m).unwrap();
    step(&mut a, &mut m).unwrap();
    assert!(!a.flag_z(), "5 != 2, Z should be clear");
    assert!(a.flag_c(), "5 > 2 unsigned, C should be set");
}

#[test]
fn ccmp_imm_cond_false_uses_nzcv() {
    let (mut a, mut m) = cpu_with_code(&[
        0xF100_003F, // CMP X1, #0 -> sets Z if X1==0
        0x7A42_180A, // CCMP W0, #2, #0xA, NE -> NE=false when Z=1
    ]);
    a.x[0] = 5;
    a.x[1] = 0;
    step(&mut a, &mut m).unwrap();
    step(&mut a, &mut m).unwrap();
    assert_eq!(
        a.nzcv >> 28,
        0xA,
        "When cond=NE is false, NZCV should be set to imm=0xA"
    );
}

#[test]
fn ccmp_reg_variant() {
    let (mut a, mut m) = cpu_with_code(&[
        0xF100_003F, // CMP X1, #0
        0x7A42_1000, // CCMP W0, W2, #0, NE (register variant)
    ]);
    a.x[0] = 10;
    a.x[1] = 1;
    a.x[2] = 10;
    step(&mut a, &mut m).unwrap();
    step(&mut a, &mut m).unwrap();
    assert!(a.flag_z(), "CCMP W0=10, W2=10 should set Z");
}

// -- SIMD Q-register load/store ----------------------------------------------

#[test]
fn stur_q_stores_correctly() {
    let (mut a, mut m) = cpu_with_code(&[
        0x3C80_03E0, // STUR Q0, [SP]
    ]);
    a.v[0] = 0xDEAD_BEEF_CAFE_BABE_1234_5678_9ABC_DEF0;
    step(&mut a, &mut m).unwrap();
    let lo = m.read_u64(a.sp);
    let hi = m.read_u64(a.sp + 8);
    let stored = (lo as u128) | ((hi as u128) << 64);
    assert_eq!(stored, 0xDEAD_BEEF_CAFE_BABE_1234_5678_9ABC_DEF0);
}

#[test]
fn ldur_q_loads_correctly() {
    let (mut a, mut m) = cpu_with_code(&[
        0x3CC0_03E0, // LDUR Q0, [SP]
    ]);
    let val: u128 = 0x1111_2222_3333_4444_5555_6666_7777_8888;
    m.load(a.sp, &val.to_le_bytes());
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], val);
}

#[test]
fn ned_style_q_copy_fragment_preserves_all_72_bytes() {
    let src = 0x10_0000u64;
    let dst = 0x10_1000u64;
    let (mut a, mut m) = cpu_with_code(&[
        0x3DC0_02BF, // LDR  Q31, [X21]
        0xF940_0AA0, // LDR  X0, [X21, #16]
        0xF900_0A80, // STR  X0, [X20, #16]
        0x3D80_029F, // STR  Q31, [X20]
        0x3CC1_82BF, // LDUR Q31, [X21, #24]
        0x3C81_829F, // STUR Q31, [X20, #24]
        0x3CC2_82BF, // LDUR Q31, [X21, #40]
        0x3C82_829F, // STUR Q31, [X20, #40]
        0x3CC3_82BF, // LDUR Q31, [X21, #56]
        0x3C83_829F, // STUR Q31, [X20, #56]
    ]);

    a.x[20] = dst;
    a.x[21] = src;

    let mut bytes = [0u8; 72];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(3).wrapping_add(1);
    }
    m.load(src, &bytes);
    m.load(dst, &[0u8; 72]);

    for _ in 0..10 {
        step(&mut a, &mut m).unwrap();
    }

    for i in 0..72u64 {
        assert_eq!(
            m.read_u8(dst + i),
            bytes[i as usize],
            "byte offset {i} must match after Ned-style Q copy"
        );
    }
}

#[test]
fn stur_d_stores_correctly() {
    let (mut a, mut m) = cpu_with_code(&[
        0xFC00_03E0, // STUR D0, [SP]
    ]);
    a.v[0] = 0xCAFE_BABE_DEAD_BEEF;
    step(&mut a, &mut m).unwrap();
    let stored = m.read_u64(a.sp);
    assert_eq!(stored, 0xCAFE_BABE_DEAD_BEEF);
}

// -- SIMD pair D-register ----------------------------------------------------

#[test]
fn stp_d_pair() {
    let (mut a, mut m) = cpu_with_code(&[
        0x6D00_03E0, // STP D0, D0, [SP]
    ]);
    a.v[0] = 0xAAAA_BBBB_CCCC_DDDDu128;
    step(&mut a, &mut m).unwrap();
    let lo = m.read_u64(a.sp);
    let hi = m.read_u64(a.sp + 8);
    assert_eq!(lo, 0xAAAA_BBBB_CCCC_DDDD);
    assert_eq!(hi, 0xAAAA_BBBB_CCCC_DDDD);
}

#[test]
fn ldp_d_pair() {
    let (mut a, mut m) = cpu_with_code(&[
        0x6D40_07E0, // LDP D0, D1, [SP]
    ]);
    m.load_u64(a.sp, 42);
    m.load_u64(a.sp + 8, 99);
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, 42);
    assert_eq!(a.v[1] as u64, 99);
}

// -- FMOV between FP and GP -------------------------------------------------

#[test]
fn fmov_x_to_d() {
    let (mut a, mut m) = cpu_with_code(&[0x9E67_0020]); // FMOV D0, X1
    a.x[1] = 0xDEAD_BEEF_CAFE_BABE;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, 0xDEAD_BEEF_CAFE_BABE);
}

#[test]
fn fmov_d_to_x() {
    let (mut a, mut m) = cpu_with_code(&[0x9E66_0020]); // FMOV X0, D1
    a.v[1] = 0x1234_5678_9ABC_DEF0u128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.x[0], 0x1234_5678_9ABC_DEF0);
}

#[test]
fn cmge_d_zero_followed_by_fmov_x_preserves_all_one_bits() {
    let (mut a, mut m) = cpu_with_code(&[
        0xFD41_A29F, // LDR D31, [X20, #832]
        0x7EE0_8BFF, // CMGE D31, D31, #0
        0x9E66_03E2, // FMOV X2, D31
    ]);
    let src = 0x4000_0000_0000_0000u64;
    a.x[20] = 0x10_0000;
    m.load_u64(a.x[20] + 832, src);

    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[31] as u64, src, "LDR D31 should preserve raw bits");

    step(&mut a, &mut m).unwrap();
    assert_eq!(
        a.v[31] as u64,
        u64::MAX,
        "CMGE D31, D31, #0 should set all bits for a non-negative D lane"
    );

    step(&mut a, &mut m).unwrap();
    assert_eq!(a.x[2], u64::MAX, "FMOV X2, D31 should move raw bits");
}

#[test]
fn cmge_d_register_form_compares_single_scalar_lane() {
    let (mut a, mut m) = cpu_with_code(&[0x5EE2_3C20]); // CMGE D0, D1, D2
    a.v[1] = 7u128;
    a.v[2] = 3u128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, u64::MAX);

    let (mut a, mut m) = cpu_with_code(&[0x5EE2_3C20]); // CMGE D0, D1, D2
    a.v[1] = (-5i64 as u64) as u128;
    a.v[2] = 1u128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, 0);
}

#[test]
fn cmgt_d_zero_compares_single_scalar_lane() {
    let (mut a, mut m) = cpu_with_code(&[0x5EE0_8820]); // CMGT D0, D1, #0
    a.v[1] = 1u128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, u64::MAX);

    let (mut a, mut m) = cpu_with_code(&[0x5EE0_8820]); // CMGT D0, D1, #0
    a.v[1] = 0u128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, 0);
}

#[test]
fn abs_d_scalar_uses_single_signed_lane() {
    let (mut a, mut m) = cpu_with_code(&[0x5EE0_B820]); // ABS D0, D1
    a.v[1] = (-9i64 as u64) as u128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, 9);
}

#[test]
fn neg_d_scalar_uses_single_signed_lane() {
    let (mut a, mut m) = cpu_with_code(&[0x7EE0_B820]); // NEG D0, D1
    a.v[1] = 9u128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, (-9i64 as u64));
}

#[test]
fn fmov_w_to_s() {
    let (mut a, mut m) = cpu_with_code(&[0x1E27_0020]); // FMOV S0, W1
    a.x[1] = 0xDEAD_BEEF;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u32, 0xDEAD_BEEF);
}

#[test]
fn fmov_s_to_w() {
    let (mut a, mut m) = cpu_with_code(&[0x1E26_0020]); // FMOV W0, S1
    a.v[1] = 0xCAFE_BABEu128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.x[0], 0xCAFE_BABE);
}

// -- SIMD vector operations --------------------------------------------------

#[test]
fn eor_v16b() {
    let (mut a, mut m) = cpu_with_code(&[0x6E21_1C00]); // EOR V0.16B, V0.16B, V1.16B
    a.v[0] = 0xFF00_FF00_FF00_FF00_FF00_FF00_FF00_FF00;
    a.v[1] = 0x0F0F_0F0F_0F0F_0F0F_0F0F_0F0F_0F0F_0F0F;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], 0xF00F_F00F_F00F_F00F_F00F_F00F_F00F_F00F);
}

#[test]
fn cmeq_v8b_eq() {
    let (mut a, mut m) = cpu_with_code(&[0x2E21_8C20]); // CMEQ V0.8B, V1.8B, V1.8B
    a.v[1] = 0x0102030405060708;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, 0xFFFF_FFFF_FFFF_FFFF);
}

#[test]
fn cmeq_v8b_neq() {
    let (mut a, mut m) = cpu_with_code(&[0x2E22_8C20]); // CMEQ V0.8B, V1.8B, V2.8B
    a.v[1] = 0x0102030405060708;
    a.v[2] = 0x0102030400060708;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, 0xFFFFFFFF00FFFFFF);
}

#[test]
fn ins_d0_from_x() {
    let (mut a, mut m) = cpu_with_code(&[0x4E08_1C00]); // INS V0.D[0], X0
    a.v[0] = 0xAAAA_BBBB_CCCC_DDDD_0000_0000_0000_0000;
    a.x[0] = 0x1234_5678_9ABC_DEF0;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], 0xAAAA_BBBB_CCCC_DDDD_1234_5678_9ABC_DEF0);
}

#[test]
fn umov_x_from_d() {
    let (mut a, mut m) = cpu_with_code(&[0x4E08_3C20]); // UMOV X0, V1.D[0]
    a.v[1] = 0xAAAA_BBBB_1234_5678u128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.x[0], 0xAAAA_BBBB_1234_5678);
}

#[test]
fn movi_v0_2d_zero() {
    let (mut a, mut m) = cpu_with_code(&[0x6F00_E400]); // MOVI V0.2D, #0
    a.v[0] = 0xDEAD_BEEF_CAFE_BABEu128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], 0);
}

#[test]
fn movi_v0_2d_allones() {
    let (mut a, mut m) = cpu_with_code(&[0x6F07_E7E0]); // MOVI V0.2D, #0xFF...FF
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], u128::MAX);
}

#[test]
fn mvni_v31_2s_zero_imm_sets_all_ones_in_low_64() {
    let (mut a, mut m) = cpu_with_code(&[0x2F00_041F]); // MVNI V31.2S, #0
    a.v[31] = 0;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[31], 0xFFFF_FFFF_FFFF_FFFFu128);
}

#[test]
fn cmlt_v8b_zero() {
    let (mut a, mut m) = cpu_with_code(&[0x0E20_A820]); // CMLT V0.8B, V1.8B, #0
    a.v[1] = 0x00FF_0180_7F01_FE00;
    step(&mut a, &mut m).unwrap();
    let r = a.v[0] as u64;
    assert_eq!(r & 0xFF, 0x00, "byte 0 (0x00) is not < 0");
    assert_eq!((r >> 8) & 0xFF, 0xFF, "byte 1 (0xFE) is < 0 (signed)");
    assert_eq!((r >> 48) & 0xFF, 0xFF, "byte 6 (0xFF) is < 0 (signed)");
}

#[test]
fn add_v2d() {
    let (mut a, mut m) = cpu_with_code(&[0x4EE1_8400]); // ADD V0.2D, V0.2D, V1.2D
    a.v[0] = ((100u128) << 64) | 200u128;
    a.v[1] = ((300u128) << 64) | 400u128;
    step(&mut a, &mut m).unwrap();
    let lo = a.v[0] as u64;
    let hi = (a.v[0] >> 64) as u64;
    assert_eq!(lo, 600);
    assert_eq!(hi, 400);
}

#[test]
fn scalar_addp_d() {
    let (mut a, mut m) = cpu_with_code(&[0x5EF1_B800]); // ADDP D0, V0.2D
    a.v[0] = ((100u128) << 64) | 200u128;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, 300);
}

#[test]
#[ignore = "SimdUshr is not yet implemented (silently skipped in Phase 0)"]
fn ushr_v2d_63() {
    let (mut a, mut m) = cpu_with_code(&[0x6F41_0420]); // USHR V0.2D, V1.2D, #63
    a.v[1] = ((0x8000_0000_0000_0000u128) << 64) | 0x4000_0000_0000_0000u128;
    step(&mut a, &mut m).unwrap();
    let lo = a.v[0] as u64;
    let hi = (a.v[0] >> 64) as u64;
    assert_eq!(lo, 0, "0x4000...>>63 = 0");
    assert_eq!(hi, 1, "0x8000...>>63 = 1");
}

// -- DUP element size handling -----------------------------------------------

#[test]
fn dup_v16b_byte() {
    let (mut a, mut m) = cpu_with_code(&[0x4E01_0C00]); // DUP V0.16B, W0
    a.x[0] = 0xDEAD_BEEF_CAFE_BA42;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], 0x42424242424242424242424242424242);
}

#[test]
fn dup_v4s_word() {
    let (mut a, mut m) = cpu_with_code(&[0x4E04_0C00]); // DUP V0.4S, W0
    a.x[0] = 0xDEAD_BEEF;
    step(&mut a, &mut m).unwrap();
    let lo = a.v[0] as u64;
    let hi = (a.v[0] >> 64) as u64;
    assert_eq!(lo, 0xDEAD_BEEF_DEAD_BEEF);
    assert_eq!(hi, 0xDEAD_BEEF_DEAD_BEEF);
}

#[test]
fn dup_v2d_doubleword() {
    let (mut a, mut m) = cpu_with_code(&[0x4E08_0C00]); // DUP V0.2D, X0
    a.x[0] = 0xCAFE_BABE_DEAD_BEEF;
    step(&mut a, &mut m).unwrap();
    let lo = a.v[0] as u64;
    let hi = (a.v[0] >> 64) as u64;
    assert_eq!(lo, 0xCAFE_BABE_DEAD_BEEF);
    assert_eq!(hi, 0xCAFE_BABE_DEAD_BEEF);
}

#[test]
fn dup_v2d_not_truncated_to_byte() {
    let (mut a, mut m) = cpu_with_code(&[0x4E08_0C00]); // DUP V0.2D, X0
    a.x[0] = 0x1234_5678_9ABC_DEF0;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] as u64, 0x1234_5678_9ABC_DEF0);
}

// -- SIMD string-processing pattern ------------------------------------------

#[test]
fn cmeq_zero_finds_nul_byte() {
    let (mut a, mut m) = cpu_with_code(&[0x4E20_9800]); // CMEQ V0.16B, V0.16B, #0
    let data: [u8; 16] = [
        b'h', b'e', b'l', b'l', b'o', 0, b'X', b'X', b'X', b'X', b'X', b'X', b'X', b'X', b'X', b'X',
    ];
    a.v[0] = u128::from_le_bytes(data);
    step(&mut a, &mut m).unwrap();
    let result = a.v[0].to_le_bytes();
    assert_eq!(result[0], 0x00, "h != 0");
    assert_eq!(result[5], 0xFF, "NUL byte should match");
    assert_eq!(result[6], 0x00, "X != 0");
}

#[test]
fn umaxv_detects_nul_after_cmeq() {
    let (mut a, mut m) = cpu_with_code(&[
        0x4E20_9800, // CMEQ V0.16B, V0.16B, #0
        0x6E30_A800, // UMAXV B0, V0.16B
        0x1E26_0000, // FMOV W0, S0
    ]);
    let data: [u8; 16] = [
        b'h', b'e', b'l', b'l', b'o', 0, b'X', b'X', b'X', b'X', b'X', b'X', b'X', b'X', b'X', b'X',
    ];
    a.v[0] = u128::from_le_bytes(data);
    step(&mut a, &mut m).unwrap();
    step(&mut a, &mut m).unwrap();
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.x[0], 0xFF, "UMAXV should find the 0xFF NUL-match byte");
}

#[test]
fn umaxv_no_nul_in_string() {
    let (mut a, mut m) = cpu_with_code(&[
        0x4E20_9800, // CMEQ V0.16B, V0.16B, #0
        0x6E30_A800, // UMAXV B0, V0.16B
        0x1E26_0000, // FMOV W0, S0
    ]);
    let data: [u8; 16] = *b"abcdefghijklmnop";
    a.v[0] = u128::from_le_bytes(data);
    step(&mut a, &mut m).unwrap();
    step(&mut a, &mut m).unwrap();
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.x[0], 0, "No NUL bytes means UMAXV should be 0");
}

#[test]
fn umaxp_4s_pairwise_max() {
    // UMAXP V0.4S, V1.4S, V2.4S => 0x6EA2A420
    let (mut a, mut m) = cpu_with_code(&[0x6EA2_A420]);
    // V1 = [10, 30, 20, 40] (4 x 32-bit), V2 = [5, 15, 25, 35]
    a.v[1] = 10u128 | (30u128 << 32) | (20u128 << 64) | (40u128 << 96);
    a.v[2] = 5u128 | (15u128 << 32) | (25u128 << 64) | (35u128 << 96);
    step(&mut a, &mut m).unwrap();
    // Result lower half: max(10,30)=30, max(20,40)=40
    // Result upper half: max(5,15)=15, max(25,35)=35
    let r0 = (a.v[0] >> 0) as u32;
    let r1 = (a.v[0] >> 32) as u32;
    let r2 = (a.v[0] >> 64) as u32;
    let r3 = (a.v[0] >> 96) as u32;
    assert_eq!(r0, 30, "max(10,30)");
    assert_eq!(r1, 40, "max(20,40)");
    assert_eq!(r2, 15, "max(5,15)");
    assert_eq!(r3, 35, "max(25,35)");
}

#[test]
fn ld1_single_d_element_index1() {
    // LD1 {V31.D}[1], [X19]  →  0x4D40867F
    let (mut a, mut m) = cpu_with_code(&[0x4D40_867F]);
    a.x[19] = 0x1000;
    a.v[31] = 0xDEAD_BEEF_CAFE_BABEu128; // lower 64 bits pre-set
                                         // Write 8 bytes at address 0x1000
    m.load_u64(0x1000, 0x1234_5678_9ABC_DEF0);
    step(&mut a, &mut m).unwrap();
    // Upper 64 bits should be loaded, lower 64 bits preserved
    assert_eq!(a.v[31] & 0xFFFF_FFFF_FFFF_FFFF, 0xDEAD_BEEF_CAFE_BABE);
    assert_eq!(a.v[31] >> 64, 0x1234_5678_9ABC_DEF0);
}

#[test]
fn st1_single_s_element_index0() {
    // ST1 {V0.S}[0], [X1]  →  0x0D008020
    // Q=0, L=0, opcode=100, S=0, size=00 → S element, index = 0
    let (mut a, mut m) = cpu_with_code(&[0x0D00_8020]);
    a.x[1] = 0x2000;
    a.v[0] = 0xAAAA_BBBB_CCCC_DDDDu128 | (0x1111_2222_3333_4444u128 << 64);
    step(&mut a, &mut m).unwrap();
    let stored = m.read_u32(0x2000) as u64;
    assert_eq!(stored, 0xCCCC_DDDD); // S[0] = lowest 32 bits
}

// -- EXT (vector extract) ----------------------------------------------------
//
// EXT concatenates Vm:Vn (Vn low, Vm high) and takes `datasize` bytes starting
// at byte `#index`. Optimised libc string/memcpy routines lean on it heavily;
// the L4Linux guest's /sbin/init died with SIGILL on `ext v31.16b, v31.16b,
// v31.16b, #8` before this was decoded.

const VN: u128 = 0x0F0E_0D0C_0B0A_0908_0706_0504_0302_0100;
const VM: u128 = 0x1F1E_1D1C_1B1A_1918_1716_1514_1312_1110;

#[test]
fn ext_16b_index8_swaps_halves() {
    // EXT V0.16B, V1.16B, V2.16B, #8  →  0x6E02_4020
    let (mut a, mut m) = cpu_with_code(&[0x6E02_4020]);
    a.v[1] = VN;
    a.v[2] = VM;
    step(&mut a, &mut m).unwrap();
    // Bytes 8..24 of Vm:Vn — the top half of Vn followed by the low half of Vm.
    assert_eq!(a.v[0], (VM << 64) | (VN >> 64));
}

#[test]
fn ext_16b_index0_is_identity() {
    // EXT V0.16B, V1.16B, V2.16B, #0  →  0x6E02_0020
    let (mut a, mut m) = cpu_with_code(&[0x6E02_0020]);
    a.v[1] = VN;
    a.v[2] = VM;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], VN);
}

#[test]
fn ext_16b_index1_shifts_in_one_byte_of_vm() {
    // EXT V0.16B, V1.16B, V2.16B, #1  →  0x6E02_0820
    let (mut a, mut m) = cpu_with_code(&[0x6E02_0820]);
    a.v[1] = VN;
    a.v[2] = VM;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], (VN >> 8) | (VM << 120));
}

#[test]
fn ext_8b_index3_clears_upper_half() {
    // EXT V0.8B, V1.8B, V2.8B, #3  →  0x2E02_1820
    let (mut a, mut m) = cpu_with_code(&[0x2E02_1820]);
    a.v[0] = u128::MAX;
    a.v[1] = VN;
    a.v[2] = VM;
    step(&mut a, &mut m).unwrap();
    let vn_lo = (VN & u64::MAX as u128) as u64;
    let vm_lo = (VM & u64::MAX as u128) as u64;
    let want = (vn_lo >> 24) | (vm_lo << 40);
    assert_eq!(a.v[0], want as u128, "64-bit form must zero bits [127:64]");
}

#[test]
fn ext_same_register_rotates() {
    // EXT V31.16B, V31.16B, V31.16B, #8  →  0x6E1F_43FF (the /sbin/init one)
    let (mut a, mut m) = cpu_with_code(&[0x6E1F_43FF]);
    a.v[31] = VN;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[31], (VN << 64) | (VN >> 64));
}

// -- glibc strrchr: the /sbin/init "applet not found" regression --------------
//
// busybox resolves its applet from `bb_basename(argv[0])`, which is a bare
// `strrchr(name, '/')`. glibc's AArch64 strrchr builds a 4-bit-per-byte
// syndrome out of `cmeq`/`bit`/`shrn`, so a single mis-decoded lane op makes it
// return NULL for every path. That is what made L4Linux's PID 1 print
// "/sbin/init: applet not found" (rather than "init: ...") and exit 127.
//
// The body below is the real glibc routine lifted verbatim from the busybox in
// the L4Linux ramdisk (0x401404..0x4014ac); the layout is preserved so the
// relative branches stay correct.
#[rustfmt::skip]
const GLIBC_STRRCHR: &[u32] = &[
    0x927C_EC02, // and   x2, x0, #0xfffffffffffffff0
    0x4E01_0C20, // dup   v0.16b, w1
    0x4F01_E664, // movi  v4.16b, #0x33
    0x4C40_7041, // ld1   { v1.16b }, [x2]
    0x4E20_9822, // cmeq  v2.16b, v1.16b, #0
    0x6E20_8C23, // cmeq  v3.16b, v1.16b, v0.16b
    0x6EA4_1C62, // bit   v2.16b, v3.16b, v4.16b
    0x0F0C_8445, // shrn  v5.8b, v2.8h, #4
    0xD37E_F404, // lsl   x4, x0, #2
    0x9E66_00A3, // fmov  x3, d5
    0x9AC4_2463, // lsr   x3, x3, x4
    0x9AC4_2063, // lsl   x3, x3, x4
    0xF202_E465, // ands  x5, x3, #0xcccccccccccccccc
    0x5400_02C1, // b.ne  +0x58                        (match/NUL in first chunk)
    0xB500_03E3, // cbnz  x3, +0x7c
    0x3DC0_0441, // ldr   q1, [x2, #0x10]
    0x6E20_8C23, // cmeq  v3.16b, v1.16b, v0.16b
    0x6E21_3C62, // cmhs  v2.16b, v3.16b, v1.16b
    0x6E22_A445, // umaxp v5.16b, v2.16b, v2.16b
    0x9E66_00A3, // fmov  x3, d5
    0xB500_0103, // cbnz  x3, +0x20
    0x3CC2_0C41, // ldr   q1, [x2, #0x20]!
    0x6E20_8C23, // cmeq  v3.16b, v1.16b, v0.16b
    0x6E21_3C62, // cmhs  v2.16b, v3.16b, v1.16b
    0x6E22_A445, // umaxp v5.16b, v2.16b, v2.16b
    0x9E66_00A3, // fmov  x3, d5
    0xB4FF_FEA3, // cbz   x3, -0x30
    0xD100_4042, // sub   x2, x2, #0x10
    0x9100_4042, // add   x2, x2, #0x10
    0x4E20_9822, // cmeq  v2.16b, v1.16b, #0
    0x6EA4_1C62, // bit   v2.16b, v3.16b, v4.16b
    0x0F0C_8445, // shrn  v5.8b, v2.8h, #4
    0x9E66_00A3, // fmov  x3, d5
    0xF202_E465, // ands  x5, x3, #0xcccccccccccccccc
    0x5400_0160, // b.eq  +0x2c
    0xD100_04A5, // sub   x5, x5, #1
    0x9200_E466, // and   x6, x3, #0x3333333333333333
    0xEA05_00C6, // ands  x6, x6, x5
    0x9100_3C40, // add   x0, x2, #0xf
    0xDAC0_10C3, // clz   x3, x6
    0xCB43_0800, // sub   x0, x0, x3, lsr #2
    0x9A9F_1000, // csel  x0, x0, xzr, ne
    0xD65F_03C0, // ret
];

/// Run the real glibc `strrchr` over `s` placed at `addr`, returning x0.
fn run_strrchr(s: &str, c: u8, addr: u64) -> u64 {
    let (mut a, mut m) = cpu_with_code(GLIBC_STRRCHR);
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    m.load(addr, &bytes);
    a.x[0] = addr;
    a.x[1] = u64::from(c);

    // `ret` is the terminator; bail out if the routine runs away.
    for _ in 0..200 {
        if a.pc == CODE_BASE + (GLIBC_STRRCHR.len() as u64 - 1) * 4 {
            return a.x[0];
        }
        step(&mut a, &mut m).expect("strrchr body must not fault");
    }
    panic!("glibc strrchr did not reach `ret` within 200 steps");
}

#[test]
fn glibc_strrchr_finds_last_slash_in_sbin_init() {
    // The exact call busybox makes: bb_basename("/sbin/init").
    let addr = DATA_BASE + 3;
    let got = run_strrchr("/sbin/init", b'/', addr);
    assert_eq!(
        got,
        addr + 5,
        "strrchr(\"/sbin/init\", '/') must point at the slash before \"init\", \
         so that basename() yields \"init\" and busybox finds its applet"
    );
}

#[test]
fn glibc_strrchr_returns_null_when_absent() {
    let addr = DATA_BASE + 3;
    assert_eq!(
        run_strrchr("init", b'/', addr),
        0,
        "strrchr must return NULL when the character never occurs"
    );
}

#[test]
fn glibc_strrchr_matches_first_byte() {
    let addr = DATA_BASE + 3;
    assert_eq!(run_strrchr("/init", b'/', addr), addr);
}

// -- AdvSIMD three-same: bitwise group (opcode 0b00011, size = opcode ext) ----
//
// AND/BIC/ORR/ORN and EOR/BSL/BIT/BIF all share opcode 0b00011 and are told
// apart only by `size`, so a decoder that ignores `size` collapses each group
// onto its first member.

const LOG_A: u128 = 0x0F0F_0F0F_0F0F_0F0F_FFFF_0000_1234_5678;
const LOG_B: u128 = 0x00FF_00FF_00FF_00FF_0F0F_F0F0_AAAA_5555;
const LOG_D: u128 = 0xDEAD_BEEF_CAFE_BABE_0123_4567_89AB_CDEF;

fn logical_op(raw: u32) -> u128 {
    let (mut a, mut m) = cpu_with_code(&[raw]);
    a.v[0] = LOG_D;
    a.v[1] = LOG_A;
    a.v[2] = LOG_B;
    step(&mut a, &mut m).unwrap();
    a.v[0]
}

#[test]
fn three_same_bitwise_group_honours_size_field() {
    assert_eq!(logical_op(0x4E22_1C20), LOG_A & LOG_B, "AND (size=00)");
    assert_eq!(logical_op(0x4E62_1C20), LOG_A & !LOG_B, "BIC (size=01)");
    assert_eq!(logical_op(0x4EA2_1C20), LOG_A | LOG_B, "ORR (size=10)");
    assert_eq!(logical_op(0x4EE2_1C20), LOG_A | !LOG_B, "ORN (size=11)");
    assert_eq!(logical_op(0x6E22_1C20), LOG_A ^ LOG_B, "EOR (size=00)");
    // BSL: Vd is the mask (Vn where set, Vm where clear).
    assert_eq!(
        logical_op(0x6E62_1C20),
        (LOG_A & LOG_D) | (LOG_B & !LOG_D),
        "BSL (size=01)"
    );
    // BIT: insert Vn into Vd where Vm is set.
    assert_eq!(
        logical_op(0x6EA2_1C20),
        (LOG_A & LOG_B) | (LOG_D & !LOG_B),
        "BIT (size=10)"
    );
    // BIF: insert Vn into Vd where Vm is clear.
    assert_eq!(
        logical_op(0x6EE2_1C20),
        (LOG_A & !LOG_B) | (LOG_D & LOG_B),
        "BIF (size=11)"
    );
}

// -- AdvSIMD three-same: signed vs unsigned compares --------------------------

fn cmp_bytes(raw: u32, n: [u8; 4], m_: [u8; 4]) -> [u8; 4] {
    let (mut a, mut mem) = cpu_with_code(&[raw]);
    let pack = |b: [u8; 4]| -> u128 {
        b.iter()
            .enumerate()
            .fold(0u128, |acc, (i, &v)| acc | ((v as u128) << (i * 8)))
    };
    a.v[1] = pack(n);
    a.v[2] = pack(m_);
    step(&mut a, &mut mem).unwrap();
    let r = a.v[0];
    [0, 1, 2, 3].map(|i| ((r >> (i * 8)) & 0xFF) as u8)
}

#[test]
fn three_same_compares_pick_correct_signedness() {
    // 0x80 is -128 signed but 128 unsigned; 0x01 is 1 either way.
    let n = [0x80, 0x01, 0x7F, 0x05];
    let m = [0x01, 0x80, 0x7F, 0x05];

    // CMGT (signed >): -128 > 1 false, 1 > -128 true, equal false, equal false
    assert_eq!(
        cmp_bytes(0x4E22_3420, n, m),
        [0x00, 0xFF, 0x00, 0x00],
        "CMGT"
    );
    // CMGE (signed >=)
    assert_eq!(
        cmp_bytes(0x4E22_3C20, n, m),
        [0x00, 0xFF, 0xFF, 0xFF],
        "CMGE"
    );
    // CMHI (unsigned >): 128 > 1 true, 1 > 128 false
    assert_eq!(
        cmp_bytes(0x6E22_3420, n, m),
        [0xFF, 0x00, 0x00, 0x00],
        "CMHI"
    );
    // CMHS (unsigned >=)
    assert_eq!(
        cmp_bytes(0x6E22_3C20, n, m),
        [0xFF, 0x00, 0xFF, 0xFF],
        "CMHS"
    );
}

#[test]
fn cmtst_tests_lane_bits() {
    // CMTST V0.4S, V1.4S, V2.4S  →  0x4EA2_8C20
    let (mut a, mut m) = cpu_with_code(&[0x4EA2_8C20]);
    a.v[1] = 0x0000_0001_0000_0000_FFFF_FFFF_0000_00F0;
    a.v[2] = 0x0000_0001_0000_0001_0000_0000_0000_000F;
    step(&mut a, &mut m).unwrap();
    // lane0: 0xF0 & 0x0F = 0 → 0; lane1: 0 & 0 = 0 → 0;
    // lane2: 0 & 1 = 0 → 0;      lane3: 1 & 1 = 1 → all ones
    assert_eq!(a.v[0], 0xFFFF_FFFF_0000_0000_0000_0000_0000_0000);
}

#[test]
fn addp_sums_adjacent_lanes_across_vn_vm() {
    // ADDP V0.4S, V1.4S, V2.4S  →  0x4EA2_BC20
    let (mut a, mut m) = cpu_with_code(&[0x4EA2_BC20]);
    a.v[1] = 0x0000_0004_0000_0003_0000_0002_0000_0001;
    a.v[2] = 0x0000_0008_0000_0007_0000_0006_0000_0005;
    step(&mut a, &mut m).unwrap();
    // Vd = [n0+n1, n2+n3, m0+m1, m2+m3] = [3, 7, 11, 15]
    assert_eq!(a.v[0], 0x0000_000F_0000_000B_0000_0007_0000_0003);
}

#[test]
fn sshl_ushl_use_signed_shift_amount_per_lane() {
    // SSHL V0.8H, V1.8H, V2.8H → 0x4E62_4420; USHL → 0x6E62_4420
    // Lane0 shifts left by 1, lane1 shifts right by 1 (amount = -1).
    let vn: u128 = 0x8000_8000_8000_8000_8000_8000_8000_0004;
    let vm: u128 = 0x0000_0000_0000_0000_0000_0000_00FF_0001;

    let (mut a, mut m) = cpu_with_code(&[0x4E62_4420]);
    a.v[1] = vn;
    a.v[2] = vm;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] & 0xFFFF, 0x0008, "SSHL lane0: 4 << 1");
    assert_eq!(
        (a.v[0] >> 16) & 0xFFFF,
        0xC000,
        "SSHL lane1: 0x8000 >> 1 arithmetic keeps the sign"
    );

    let (mut a, mut m) = cpu_with_code(&[0x6E62_4420]);
    a.v[1] = vn;
    a.v[2] = vm;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] & 0xFFFF, 0x0008, "USHL lane0: 4 << 1");
    assert_eq!(
        (a.v[0] >> 16) & 0xFFFF,
        0x4000,
        "USHL lane1: 0x8000 >> 1 logical"
    );
}

// -- AdvSIMD shift by immediate ----------------------------------------------
//
// This whole group shares bits[28:24] = 0b01111 with the modified-immediate
// group and is separated from it only by a non-zero `immh`. A decoder that
// tests bits[28:24] alone turns every one of these into a MOVI.

#[test]
fn shift_by_immediate_is_not_swallowed_by_modified_immediate() {
    let vn: u128 = 0x8000_0000_0000_0010_FFFF_FFFF_0000_0080;

    // SSHR V0.4S, V1.4S, #3  →  0x4F3D_0420
    let (mut a, mut m) = cpu_with_code(&[0x4F3D_0420]);
    a.v[1] = vn;
    step(&mut a, &mut m).unwrap();
    assert_eq!(
        a.v[0], 0xF000_0000_0000_0002_FFFF_FFFF_0000_0010,
        "SSHR must shift arithmetically, not become MOVI"
    );

    // USHR V0.4S, V1.4S, #3  →  0x6F3D_0420
    let (mut a, mut m) = cpu_with_code(&[0x6F3D_0420]);
    a.v[1] = vn;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], 0x1000_0000_0000_0002_1FFF_FFFF_0000_0010, "USHR");

    // SHL V0.4S, V1.4S, #3  →  0x4F23_5420
    let (mut a, mut m) = cpu_with_code(&[0x4F23_5420]);
    a.v[1] = vn;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], 0x0000_0000_0000_0080_FFFF_FFF8_0000_0400, "SHL");
}

#[test]
fn shrn_narrows_halfwords_to_bytes() {
    // SHRN V0.8B, V1.8H, #4  →  0x0F0C_8420 (the syndrome-packing step in
    // glibc's string routines).
    let vn: u128 = 0x0000_0000_0000_0000_33CC_0000_FFFF_1230;
    let (mut a, mut m) = cpu_with_code(&[0x0F0C_8420]);
    a.v[0] = u128::MAX;
    a.v[1] = vn;
    step(&mut a, &mut m).unwrap();
    // Each 16-bit lane >> 4, truncated to 8 bits: 0x1230→0x23, 0xFFFF→0xFF,
    // 0x0000→0x00, 0x33CC→0x3C. Q=0 zeroes the upper half.
    assert_eq!(a.v[0], 0x0000_0000_3C00_FF23);
}

#[test]
fn shrn2_writes_upper_half_and_keeps_lower() {
    // SHRN2 V0.16B, V1.8H, #4  →  0x4F0C_8420
    let (mut a, mut m) = cpu_with_code(&[0x4F0C_8420]);
    a.v[0] = 0xAAAA_AAAA_AAAA_AAAA_5555_5555_5555_5555;
    a.v[1] = 0x0000_0000_0000_0000_33CC_0000_FFFF_1230;
    step(&mut a, &mut m).unwrap();
    assert_eq!(
        a.v[0], 0x0000_0000_3C00_FF23_5555_5555_5555_5555,
        "SHRN2 must preserve bits [63:0] and write only the top half"
    );
}

#[test]
fn modified_immediate_orr_and_bic_are_distinguished_by_op() {
    // ORR V0.8H, #0xF0  →  0x4F07_9600
    let (mut a, mut m) = cpu_with_code(&[0x4F07_9600]);
    a.v[0] = 0;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], 0x00F0_00F0_00F0_00F0_00F0_00F0_00F0_00F0, "ORR imm");

    // BIC V0.8H, #0xF0  →  0x6F07_9600 (same encoding, op=1)
    let (mut a, mut m) = cpu_with_code(&[0x6F07_9600]);
    a.v[0] = u128::MAX;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0], 0xFF0F_FF0F_FF0F_FF0F_FF0F_FF0F_FF0F_FF0F, "BIC imm");

    // BIC V0.8H, #0xF, LSL #8  →  0x6F00_B5E0 (the shifted cmode)
    let (mut a, mut m) = cpu_with_code(&[0x6F00_B5E0]);
    a.v[0] = u128::MAX;
    step(&mut a, &mut m).unwrap();
    assert_eq!(
        a.v[0], 0xF0FF_F0FF_F0FF_F0FF_F0FF_F0FF_F0FF_F0FF,
        "BIC imm lsl 8"
    );
}

// -- LD1/ST1 (multiple structures) -------------------------------------------

#[test]
fn ld1_multi_structure_loads_whole_registers() {
    use super::harness::DATA_BASE;
    let bytes: Vec<u8> = (0u8..64).collect();

    // LD1 { V3.16B }, [X1]  →  0x4C40_7023
    let (mut a, mut m) = cpu_with_code(&[0x4C40_7023]);
    m.load(DATA_BASE, &bytes);
    a.x[1] = DATA_BASE;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[3], 0x0F0E_0D0C_0B0A_0908_0706_0504_0302_0100);

    // LD1 { V3.16B, V4.16B }, [X1]  →  0x4C40_A023
    let (mut a, mut m) = cpu_with_code(&[0x4C40_A023]);
    m.load(DATA_BASE, &bytes);
    a.x[1] = DATA_BASE;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[3], 0x0F0E_0D0C_0B0A_0908_0706_0504_0302_0100);
    assert_eq!(a.v[4], 0x1F1E_1D1C_1B1A_1918_1716_1514_1312_1110);

    // LD1 { V3.16B..V6.16B }, [X1]  →  0x4C40_2023
    let (mut a, mut m) = cpu_with_code(&[0x4C40_2023]);
    m.load(DATA_BASE, &bytes);
    a.x[1] = DATA_BASE;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[6], 0x3F3E_3D3C_3B3A_3938_3736_3534_3332_3130);

    // LD1 { V3.8B }, [X1]  →  0x0C40_7023 — Q=0 zeroes bits [127:64]
    let (mut a, mut m) = cpu_with_code(&[0x0C40_7023]);
    m.load(DATA_BASE, &bytes);
    a.v[3] = u128::MAX;
    a.x[1] = DATA_BASE;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[3], 0x0706_0504_0302_0100);
}

#[test]
fn ld1_multi_structure_post_index() {
    use super::harness::DATA_BASE;
    let bytes: Vec<u8> = (0u8..64).collect();

    // LD1 { V3.16B }, [X1], #16  →  0x4CDF_7023
    let (mut a, mut m) = cpu_with_code(&[0x4CDF_7023]);
    m.load(DATA_BASE, &bytes);
    a.x[1] = DATA_BASE;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[3], 0x0F0E_0D0C_0B0A_0908_0706_0504_0302_0100);
    assert_eq!(
        a.x[1],
        DATA_BASE + 16,
        "immediate post-index advances by 16"
    );

    // LD1 { V3.16B }, [X1], X2  →  0x4CC2_7023
    let (mut a, mut m) = cpu_with_code(&[0x4CC2_7023]);
    m.load(DATA_BASE, &bytes);
    a.x[1] = DATA_BASE;
    a.x[2] = 32;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.x[1], DATA_BASE + 32, "register post-index advances by Xm");
}

#[test]
fn st1_multi_structure_stores_whole_registers() {
    use super::harness::DATA_BASE;

    // ST1 { V3.16B }, [X1]  →  0x4C00_7023
    let (mut a, mut m) = cpu_with_code(&[0x4C00_7023]);
    a.v[3] = 0x0F0E_0D0C_0B0A_0908_0706_0504_0302_0100;
    a.x[1] = DATA_BASE;
    step(&mut a, &mut m).unwrap();
    assert_eq!(m.read_u64(DATA_BASE), 0x0706_0504_0302_0100);
    assert_eq!(m.read_u64(DATA_BASE + 8), 0x0F0E_0D0C_0B0A_0908);

    // ST1 { V3.16B, V4.16B }, [X1], #32  →  0x4C9F_A023
    let (mut a, mut m) = cpu_with_code(&[0x4C9F_A023]);
    a.v[3] = 0x1111_1111_1111_1111_2222_2222_2222_2222;
    a.v[4] = 0x3333_3333_3333_3333_4444_4444_4444_4444;
    a.x[1] = DATA_BASE;
    step(&mut a, &mut m).unwrap();
    assert_eq!(m.read_u64(DATA_BASE), 0x2222_2222_2222_2222);
    assert_eq!(m.read_u64(DATA_BASE + 16), 0x4444_4444_4444_4444);
    assert_eq!(a.x[1], DATA_BASE + 32);
}

#[test]
fn uminp_sminp_reduce_pairs() {
    // glibc's strlen reduces two loaded vectors with
    // `uminp v0.16b, v1.16b, v2.16b`, so a missing UMINP stalls every strlen.
    // UMINP V0.16B, V1.16B, V2.16B  →  0x6E22_AC20
    let (mut a, mut m) = cpu_with_code(&[0x6E22_AC20]);
    a.v[1] = 0x0000_0000_0000_0000_0000_0000_0080_0102;
    a.v[2] = 0;
    step(&mut a, &mut m).unwrap();
    // Pairs from Vn: (0x02,0x01)→0x01, (0x80,0x00)→0x00, rest 0.
    assert_eq!(a.v[0] & 0xFFFF, 0x0001, "UMINP treats 0x80 as 128");

    // SMINP V0.16B, V1.16B, V2.16B  →  0x4E22_AC20
    let (mut a, mut m) = cpu_with_code(&[0x4E22_AC20]);
    a.v[1] = 0x0000_0000_0000_0000_0000_0000_0080_0102;
    a.v[2] = 0;
    step(&mut a, &mut m).unwrap();
    // Signed: (0x02,0x01)→0x01, (0x80,0x00)→0x80 (-128 < 0).
    assert_eq!(a.v[0] & 0xFFFF, 0x8001, "SMINP treats 0x80 as -128");
}

#[test]
fn umaxp_still_picks_maxima() {
    // Guard the shared min/max pairwise path against a sense inversion.
    // UMAXP V0.16B, V1.16B, V2.16B  →  0x6E22_A420
    let (mut a, mut m) = cpu_with_code(&[0x6E22_A420]);
    a.v[1] = 0x0000_0000_0000_0000_0000_0000_0080_0102;
    a.v[2] = 0;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[0] & 0xFFFF, 0x8002);
}

// -- Vector REV / RBIT / SMAXV (issues #36, #41) -----------------------------
//
// The two-register-misc and across-lanes groups share one decoder arm that
// keyed only on (U, bits[16:12]) and ignored bits[20:17] and `size`. That let
// REV32 (U=1, opcode 0) be taken for REV64, RBIT for NOT, and SMAXV for
// CMLT #0. Each encoding below comes from `llvm-mc`.

/// Bytes 00 11 22 .. ff, lane 0 first: sixteen distinct bytes so any wrong
/// lane order shows up.
const DISTINCT_BYTES: u128 = 0xffee_ddcc_bbaa_9988_7766_5544_3322_1100;

fn run_unary(raw: u32, src: u128) -> u128 {
    let (mut a, mut m) = cpu_with_code(&[raw]);
    a.v[1] = src;
    a.v[0] = u128::MAX; // proves the unwritten bits of Vd are cleared
    step(&mut a, &mut m).unwrap();
    a.v[0]
}

fn assert_illegal(raw: u32) {
    let (mut a, mut m) = cpu_with_code(&[raw]);
    assert!(
        matches!(
            step(&mut a, &mut m),
            Err(helm_core::HartException::IllegalInstruction { .. })
        ),
        "{raw:#010x} is unallocated and must be illegal"
    );
}

#[test]
fn rev64_reverses_elements_within_each_doubleword() {
    // Issue #41: only the U=1 opcode-0 slot was decoded, and as REV64.
    let b = DISTINCT_BYTES;
    // REV64 Vd.16B / .8H / .4S
    assert_eq!(
        run_unary(0x4e20_0820, b),
        0x8899_aabb_ccdd_eeff_0011_2233_4455_6677
    );
    assert_eq!(
        run_unary(0x4e60_0820, b),
        0x9988_bbaa_ddcc_ffee_1100_3322_5544_7766
    );
    assert_eq!(
        run_unary(0x4ea0_0820, b),
        0xbbaa_9988_ffee_ddcc_3322_1100_7766_5544
    );
    // 64-bit forms: .8B / .4H / .2S, upper half of Vd is zeroed.
    assert_eq!(run_unary(0x0e20_0820, b), 0x0011_2233_4455_6677);
    assert_eq!(run_unary(0x0e60_0820, b), 0x1100_3322_5544_7766);
    assert_eq!(run_unary(0x0ea0_0820, b), 0x3322_1100_7766_5544);
}

#[test]
fn rev32_reverses_elements_within_each_word() {
    // Issue #36: REV32 (U=1) was decoded as REV64 and then rejected as
    // illegal, panicking Linux in sha256_ce_transform.
    let b = DISTINCT_BYTES;
    // REV32 Vd.16B / .8H
    assert_eq!(
        run_unary(0x6e20_0820, b),
        0xccdd_eeff_8899_aabb_4455_6677_0011_2233
    );
    assert_eq!(
        run_unary(0x6e60_0820, b),
        0xddcc_ffee_9988_bbaa_5544_7766_1100_3322
    );
    // 64-bit forms: .8B / .4H
    assert_eq!(run_unary(0x2e20_0820, b), 0x4455_6677_0011_2233);
    assert_eq!(run_unary(0x2e60_0820, b), 0x5544_7766_1100_3322);
}

#[test]
fn rev32_v16_to_v16_from_the_sha256_ce_loop_executes() {
    // Issue #36: the exact word Linux faulted on, with Vd == Vn.
    let (mut a, mut m) = cpu_with_code(&[0x6e20_0a10]);
    a.v[16] = DISTINCT_BYTES;
    step(&mut a, &mut m).unwrap();
    assert_eq!(a.v[16], 0xccdd_eeff_8899_aabb_4455_6677_0011_2233);
}

#[test]
fn rev16_swaps_the_bytes_of_each_halfword() {
    // Issue #41: REV16 had an opcode but no decode path.
    let b = DISTINCT_BYTES;
    assert_eq!(
        run_unary(0x4e20_1820, b),
        0xeeff_ccdd_aabb_8899_6677_4455_2233_0011
    );
    assert_eq!(run_unary(0x0e20_1820, b), 0x6677_4455_2233_0011);
}

#[test]
fn rev_with_an_unallocated_element_size_is_illegal() {
    // Issue #36: `size` was ignored, so unallocated sizes decoded as valid.
    assert_illegal(0x4ee0_0820); // REV64, size 11
    assert_illegal(0x6ea0_0820); // REV32, size 10
    assert_illegal(0x6ee0_0820); // REV32, size 11
    assert_illegal(0x4e60_1820); // REV16, size 01
    assert_illegal(0x4ea0_1820); // REV16, size 10
    assert_illegal(0x4ee0_1820); // REV16, size 11
}

#[test]
fn rbit_reverses_the_bits_of_each_byte() {
    // Issue #41: RBIT (U=1, opcode 00101, size 01) was executed as NOT.
    let b = DISTINCT_BYTES;
    assert_eq!(
        run_unary(0x6e60_5820, b),
        0xff77_bb33_dd55_9911_ee66_aa22_cc44_8800
    );
    assert_eq!(run_unary(0x2e60_5820, b), 0xee66_aa22_cc44_8800);
}

#[test]
fn not_still_inverts_every_bit_and_is_not_confused_with_rbit() {
    // The neighbouring case of the RBIT fix: size 00 stays NOT.
    let b = DISTINCT_BYTES;
    assert_eq!(
        run_unary(0x6e20_5820, b),
        0x0011_2233_4455_6677_8899_aabb_ccdd_eeff
    );
    assert_eq!(run_unary(0x2e20_5820, b), 0x8899_aabb_ccdd_eeff);
    assert_illegal(0x6ea0_5820); // size 10 is unallocated
}

#[test]
fn smaxv_compares_lanes_as_signed() {
    // Issue #41: SMAXV (0x4e30a820) was executed as CMLT #0.
    // Fourteen -128 lanes, then -2 and +5: signed max is 5, unsigned is 0xfe.
    let mut bytes = [0x80u8; 16];
    bytes[14] = 0xfe;
    bytes[15] = 0x05;
    assert_eq!(run_unary(0x4e30_a820, u128::from_le_bytes(bytes)), 0x05);

    // 64-bit form ignores the upper half: lanes 0..8 are -128 except -2.
    let mut low = [0x80u8; 16];
    low[3] = 0xfe;
    low[8..].fill(0x7f);
    assert_eq!(run_unary(0x0e30_a820, u128::from_le_bytes(low)), 0xfe);
}

#[test]
fn smaxv_handles_halfword_and_word_elements() {
    // Halfwords: six 0x8000, then 0xfffe (-2) and 5.
    let mut h = [0x8000u16; 8];
    h[6] = 0xfffe;
    h[7] = 0x0005;
    let hv = h
        .iter()
        .enumerate()
        .fold(0u128, |acc, (i, x)| acc | (u128::from(*x) << (i * 16)));
    assert_eq!(run_unary(0x4e70_a820, hv), 0x0005);

    // Words, all negative: the maximum is the least negative, zero-extended.
    let w: [u32; 4] = [0x8000_0000, 0xffff_fff0, 0x9000_0000, 0x8000_0001];
    let wv = w
        .iter()
        .enumerate()
        .fold(0u128, |acc, (i, x)| acc | (u128::from(*x) << (i * 32)));
    assert_eq!(run_unary(0x4eb0_a820, wv), 0xffff_fff0);
}

#[test]
fn cmlt_zero_is_still_decoded_next_to_smaxv() {
    // The neighbouring case: bits[20:17] = 0000 stays two-register-misc.
    let mut bytes = [0u8; 16];
    bytes[0] = 0x80;
    bytes[1] = 0x01;
    bytes[2] = 0xff;
    assert_eq!(
        run_unary(0x4e20_a820, u128::from_le_bytes(bytes)),
        0x0000_0000_0000_0000_0000_0000_00ff_00ff
    );
}

#[test]
fn umaxv_still_uses_unsigned_order_and_clears_the_rest_of_vd() {
    let mut bytes = [0x80u8; 16];
    bytes[14] = 0xfe;
    bytes[15] = 0x05;
    assert_eq!(run_unary(0x6e30_a820, u128::from_le_bytes(bytes)), 0xfe);
}

// -- Vector/scalar compares and UMAXV/UMINV honour the element size (#46) ----
//
// CMEQ/CMGT/CMGE/CMHI/CMHS and UMAXV/UMINV walked the register one byte at a
// time and never read `size`, so a .4S or .2D compare produced a mix of
// per-byte results and UMAXV .4S returned the largest *byte*. The inputs
// below are chosen so that a byte-wise answer differs from the lane-wise one.
// Expected values are worked out from the Arm ARM pseudocode by hand.

/// AdvSIMD three-same, Vd=v0, Vn=v1, Vm=v2.
fn enc_cmp(q: u32, u: u32, size: u32, opcode5: u32) -> u32 {
    0x0E20_0400 | (q << 30) | (u << 29) | (size << 22) | (2 << 16) | (opcode5 << 11) | (1 << 5)
}

const OP_CMGT: u32 = 0b00110;
const OP_CMGE: u32 = 0b00111;
const OP_CMEQ: u32 = 0b10001; // U=1
const OP_CMHI: u32 = 0b00110; // U=1
const OP_CMHS: u32 = 0b00111; // U=1

fn run_cmp(raw: u32, n: u128, m: u128) -> u128 {
    let (mut a, mut m_) = cpu_with_code(&[raw]);
    a.v[1] = n;
    a.v[2] = m;
    a.v[0] = u128::MAX;
    step(&mut a, &mut m_).unwrap();
    a.v[0]
}

fn lanes32(l: [u32; 4]) -> u128 {
    l.iter()
        .enumerate()
        .fold(0, |acc, (i, &v)| acc | (v as u128) << (32 * i))
}

/// Sixteen byte lanes: [0x80 vs 0x01], [0x01 vs 0x01], [0x01 vs 0x80], then 0 vs 0.
fn byte_case() -> (u128, u128) {
    let mut n = [0u8; 16];
    let mut m = [0u8; 16];
    (n[0], m[0]) = (0x80, 0x01);
    (n[1], m[1]) = (0x01, 0x01);
    (n[2], m[2]) = (0x01, 0x80);
    (u128::from_le_bytes(n), u128::from_le_bytes(m))
}

fn bytes_from_flags(flags: [bool; 16]) -> u128 {
    let mut b = [0u8; 16];
    for (i, f) in flags.iter().enumerate() {
        b[i] = if *f { 0xFF } else { 0 };
    }
    u128::from_le_bytes(b)
}

fn flags3(first: [bool; 3], rest: bool) -> [bool; 16] {
    let mut f = [rest; 16];
    f[..3].copy_from_slice(&first);
    f
}

#[test]
fn cmeq_4s_compares_whole_words() {
    // Lane 1 differs only above its low byte; lane 3 differs only in its low byte.
    let n = lanes32([1, 0x0100, 0xdead_beef, 0]);
    let m = lanes32([1, 0x0200, 0xdead_beef, 1]);
    let r = run_cmp(enc_cmp(1, 1, 2, OP_CMEQ), n, m);
    assert_eq!(r, lanes32([!0, 0, !0, 0]));
}

#[test]
fn cmeq_16b_still_compares_bytes() {
    let (n, m) = byte_case();
    let r = run_cmp(enc_cmp(1, 1, 0, OP_CMEQ), n, m);
    assert_eq!(r, bytes_from_flags(flags3([false, true, false], true)));
}

#[test]
fn cmhi_2d_compares_whole_doublewords() {
    // Lane 0: the top byte of n is larger but the lower bytes make a byte-wise
    // scan disagree; as doublewords n > m. Lane 1 is equal, so not higher.
    let n = 0x0100_0000_0000_0000u128 | (5u128 << 64);
    let m = 0x00FF_FFFF_FFFF_FFFFu128 | (5u128 << 64);
    let r = run_cmp(enc_cmp(1, 1, 3, OP_CMHI), n, m);
    assert_eq!(r, 0x0000_0000_0000_0000_FFFF_FFFF_FFFF_FFFFu128);
}

#[test]
fn cmhi_4s_compares_unsigned_words() {
    let n = lanes32([0x100, 5, 0x8000_0000, 7]);
    let m = lanes32([0xFF, 5, 0x7FFF_FFFF, 0x0100_0000]);
    let r = run_cmp(enc_cmp(1, 1, 2, OP_CMHI), n, m);
    assert_eq!(r, lanes32([!0, 0, !0, 0]));
}

#[test]
fn cmhi_16b_still_compares_unsigned_bytes() {
    let (n, m) = byte_case();
    let r = run_cmp(enc_cmp(1, 1, 0, OP_CMHI), n, m);
    assert_eq!(r, bytes_from_flags(flags3([true, false, false], false)));
}

#[test]
fn cmhs_4s_compares_unsigned_words() {
    let n = lanes32([0x100, 5, 0x8000_0000, 7]);
    let m = lanes32([0xFF, 5, 0x7FFF_FFFF, 0x0100_0000]);
    let r = run_cmp(enc_cmp(1, 1, 2, OP_CMHS), n, m);
    assert_eq!(r, lanes32([!0, !0, !0, 0]));
}

#[test]
fn cmhs_16b_still_compares_unsigned_bytes() {
    let (n, m) = byte_case();
    let r = run_cmp(enc_cmp(1, 1, 0, OP_CMHS), n, m);
    assert_eq!(r, bytes_from_flags(flags3([true, true, false], true)));
}

#[test]
fn cmgt_4s_compares_signed_words() {
    // -1 > -2; 0x100 vs 0x1FF (a byte-wise signed scan would say greater);
    // INT_MIN > INT_MAX is false; equal lanes are not greater.
    let n = lanes32([0xFFFF_FFFF, 0x100, 0x8000_0000, 3]);
    let m = lanes32([0xFFFF_FFFE, 0x1FF, 0x7FFF_FFFF, 3]);
    let r = run_cmp(enc_cmp(1, 0, 2, OP_CMGT), n, m);
    assert_eq!(r, lanes32([!0, 0, 0, 0]));
}

#[test]
fn cmgt_2d_compares_signed_doublewords() {
    // Lane 0: -1 > 1 is false; lane 1: 1 > -1 is true (unsigned would flip both).
    let n = u64::MAX as u128 | (1u128 << 64);
    let m = 1u128 | ((u64::MAX as u128) << 64);
    let r = run_cmp(enc_cmp(1, 0, 3, OP_CMGT), n, m);
    assert_eq!(r, (u64::MAX as u128) << 64);
}

#[test]
fn cmgt_16b_still_compares_signed_bytes() {
    let (n, m) = byte_case();
    let r = run_cmp(enc_cmp(1, 0, 0, OP_CMGT), n, m);
    assert_eq!(r, bytes_from_flags(flags3([false, false, true], false)));
}

#[test]
fn cmge_4s_compares_signed_words() {
    let n = lanes32([0xFFFF_FFFF, 0x100, 0x8000_0000, 3]);
    let m = lanes32([0xFFFF_FFFE, 0x1FF, 0x7FFF_FFFF, 3]);
    let r = run_cmp(enc_cmp(1, 0, 2, OP_CMGE), n, m);
    assert_eq!(r, lanes32([!0, 0, 0, !0]));
}

#[test]
fn cmge_16b_still_compares_signed_bytes() {
    let (n, m) = byte_case();
    let r = run_cmp(enc_cmp(1, 0, 0, OP_CMGE), n, m);
    assert_eq!(r, bytes_from_flags(flags3([false, true, true], true)));
}

#[test]
fn scalar_cmhs_d_is_one_64bit_compare_with_upper_half_zero() {
    // 7ee73d74: cmhs d20, d11, d7. Upper halves of the sources are junk.
    let raw = 0x7ee7_3d74;
    let junk = 0xAAAA_AAAA_AAAA_AAAAu128 << 64;
    let go = |n: u64, m: u64| {
        let (mut a, mut mem) = cpu_with_code(&[raw]);
        a.v[11] = junk | n as u128;
        a.v[7] = junk | m as u128;
        a.v[20] = u128::MAX;
        step(&mut a, &mut mem).unwrap();
        a.v[20]
    };
    assert_eq!(
        go(0x0100_0000_0000_0000, 0x00FF_FFFF_FFFF_FFFF),
        u64::MAX as u128
    );
    assert_eq!(go(0x00FF_FFFF_FFFF_FFFF, 0x0100_0000_0000_0000), 0);
}

#[test]
fn umaxv_4s_returns_largest_word_not_largest_byte() {
    // Largest word 0x1_0000 has a zero low byte; the largest byte is 0xFF.
    let src = lanes32([0x05, 0x0001_0000, 0x10, 0xFF]);
    assert_eq!(run_unary(0x6eb0_a820, src), 0x1_0000);
}

#[test]
fn umaxv_8h_returns_largest_halfword() {
    let mut h = [0u16; 8];
    h[..4].copy_from_slice(&[0x00FF, 0x0100, 0x0003, 0x0001]);
    let src = h
        .iter()
        .enumerate()
        .fold(0u128, |a, (i, &v)| a | (v as u128) << (16 * i));
    assert_eq!(run_unary(0x6e70_a820, src), 0x0100);
}

#[test]
fn uminv_4s_returns_smallest_word_not_smallest_byte() {
    // Smallest word is 5; 0x0100 and 0x0200 have a zero low byte.
    let src = lanes32([0x0100, 0x05, 0x0200, 0x0001_0000]);
    assert_eq!(run_unary(0x6eb1_a820, src), 5);
}

#[test]
fn uminv_16b_still_scans_bytes() {
    let mut bytes = [0x80u8; 16];
    bytes[9] = 0x03;
    assert_eq!(run_unary(0x6e31_a820, u128::from_le_bytes(bytes)), 3);
}

#[test]
fn unallocated_umaxv_uminv_sizes_are_illegal() {
    assert_illegal(0x2eb0_a820); // umaxv s0, v1.2s
    assert_illegal(0x6ef0_a820); // umaxv with size 11
    assert_illegal(0x2eb1_a820); // uminv s0, v1.2s
    assert_illegal(0x6ef1_a820); // uminv with size 11
}

#[test]
fn vector_compare_1d_arrangement_is_illegal_but_scalar_d_is_not() {
    for (u, opc) in [
        (0, OP_CMGT),
        (0, OP_CMGE),
        (1, OP_CMEQ),
        (1, OP_CMHI),
        (1, OP_CMHS),
    ] {
        assert_illegal(enc_cmp(0, u, 3, opc));
    }
    // The scalar form of the same compare (size 11, bits[28:24]=11110) is valid.
    let (mut a, mut m) = cpu_with_code(&[0x7ee7_3d74]);
    step(&mut a, &mut m).unwrap();
}
