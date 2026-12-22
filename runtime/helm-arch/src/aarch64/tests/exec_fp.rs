//! Scalar FP and SIMD tests. Ported from exec_fp.rs.
//! These tests exercise features that may be partially stubbed.
use super::harness::*;

#[test]
fn fmov_gp_to_d() {
    // FMOV D0, X1  =>  0x9E670020
    let (mut c, mut m) = cpu_with_code(&[0x9E670020]);
    c.x[1] = 0xDEAD_BEEF_CAFE_BABE;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0] as u64, 0xDEAD_BEEF_CAFE_BABE);
}
#[test]
fn fmov_d_to_gp() {
    // FMOV X0, D1  =>  0x9E660020
    let (mut c, mut m) = cpu_with_code(&[0x9E660020]);
    c.v[1] = 0xCAFE_BABE_DEAD_BEEF;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0xCAFE_BABE_DEAD_BEEF);
}
#[test]
fn fmov_gp_to_s() {
    // FMOV S0, W1  =>  0x1E270020
    let (mut c, mut m) = cpu_with_code(&[0x1E270020]);
    c.x[1] = 0x40000000;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0] as u32, 0x40000000);
}
#[test]
fn fmov_s_to_gp() {
    // FMOV W0, S1  =>  0x1E260020
    let (mut c, mut m) = cpu_with_code(&[0x1E260020]);
    c.v[1] = 0x40000000;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0x40000000);
}
#[test]
#[ignore = "SIMD vector AND may be stubbed"]
fn and_v16b() {
    let (mut c, mut m) = cpu_with_code(&[0x4E221C20]);
    c.v[1] = 0xFF00_FF00_FF00_FF00_FF00_FF00_FF00_FF00;
    c.v[2] = 0x0F0F_0F0F_0F0F_0F0F_0F0F_0F0F_0F0F_0F0F;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0], 0x0F00_0F00_0F00_0F00_0F00_0F00_0F00_0F00);
}
#[test]
#[ignore = "SIMD vector ORR may be stubbed"]
fn orr_v16b() {
    let (mut c, mut m) = cpu_with_code(&[0x4EA21C20]);
    c.v[1] = 0xFF00_0000_0000_0000_0000_0000_0000_0000u128;
    c.v[2] = 0x00FF_0000_0000_0000_0000_0000_0000_0000u128;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0], 0xFFFF_0000_0000_0000_0000_0000_0000_0000u128);
}
#[test]
#[ignore = "SIMD vector NOT may be stubbed"]
fn not_v16b() {
    let (mut c, mut m) = cpu_with_code(&[0x6E205820]);
    c.v[1] = 0;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0], u128::MAX);
}

// ── FP<->integer conversion decode + execute tests ──────────────────────────

#[test]
fn scvtf_d0_w1() {
    // SCVTF D0, W1 => 0x1E620020
    let (mut c, mut m) = cpu_with_code(&[0x1E620020]);
    c.x[1] = 505; // W1 = 505
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0] as u64, 505.0f64.to_bits());
}

#[test]
fn scvtf_d0_x1() {
    // SCVTF D0, X1 => 0x9E620020
    let (mut c, mut m) = cpu_with_code(&[0x9E620020]);
    c.x[1] = 505;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0] as u64, 505.0f64.to_bits());
}

#[test]
fn scvtf_d0_w1_negative() {
    // SCVTF D0, W1 => 0x1E620020, W1 = -1 (0xFFFFFFFF)
    let (mut c, mut m) = cpu_with_code(&[0x1E620020]);
    c.x[1] = 0x00000000_FFFFFFFF; // W1 = -1 as u32
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0] as u64, (-1.0f64).to_bits());
}

#[test]
fn scvtf_s0_w1() {
    // SCVTF S0, W1 => 0x1E220020
    let (mut c, mut m) = cpu_with_code(&[0x1E220020]);
    c.x[1] = 42;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0] as u32, 42.0f32.to_bits());
}

#[test]
fn fcvtzs_w0_d1() {
    // FCVTZS W0, D1 => 0x1E780020
    let (mut c, mut m) = cpu_with_code(&[0x1E780020]);
    c.v[1] = 42.7f64.to_bits() as u128;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 42); // truncated toward zero
}

#[test]
fn fcvtzs_x0_d1() {
    // FCVTZS X0, D1 => 0x9E780020
    let (mut c, mut m) = cpu_with_code(&[0x9E780020]);
    c.v[1] = (-99.9f64).to_bits() as u128;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0] as i64, -99); // truncated toward zero
}

#[test]
fn ucvtf_d0_w1() {
    // UCVTF D0, W1 => 0x1E630020
    let (mut c, mut m) = cpu_with_code(&[0x1E630020]);
    c.x[1] = 1000;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.v[0] as u64, 1000.0f64.to_bits());
}

// ── Scalar FP defects (issue #48) ───────────────────────────────────────────
//
// Each test names the defect. Expected values come from the Arm ARM pseudocode
// (VFPExpandImm, FPRound, FPToFixed, FPToFixedJS), not from running the code.

use crate::aarch64::Aarch64ArchState;

const ALL_ONES: u128 = u128::MAX;

fn run(raw: u32, setup: impl FnOnce(&mut Aarch64ArchState)) -> Aarch64ArchState {
    let (mut c, mut m) = cpu_with_code(&[raw]);
    setup(&mut c);
    step(&mut c, &mut m).unwrap();
    c
}

fn run_err(raw: u32) -> bool {
    let (mut c, mut m) = cpu_with_code(&[raw]);
    matches!(
        step(&mut c, &mut m),
        Err(helm_core::HartException::IllegalInstruction { .. })
    )
}

fn dbits(x: f64) -> u128 {
    x.to_bits() as u128
}
fn sbits(x: f32) -> u128 {
    x.to_bits() as u128
}

// Row: FMOV Dd/Sd, #imm. exec used bits 7:4 (sign included) as the exponent.
#[test]
fn fmov_d_imm_expands_the_vfp_imm8() {
    let cases: [(u32, f64); 4] = [
        (0x1e6e1000, 1.0),
        (0x1e701000, -2.0),
        (0x1e681000, 0.125),
        (0x1e67f000, 31.0),
    ];
    for (raw, want) in cases {
        let c = run(raw, |c| c.v[0] = ALL_ONES);
        assert_eq!(c.v[0], dbits(want), "{raw:#x}");
    }
}

#[test]
fn fmov_s_imm_expands_the_vfp_imm8() {
    let cases: [(u32, f32); 2] = [(0x1e2e1000, 1.0), (0x1e3c1000, -0.5)];
    for (raw, want) in cases {
        let c = run(raw, |c| c.v[0] = ALL_ONES);
        assert_eq!(c.v[0], sbits(want), "{raw:#x}");
    }
}

// Row: FCMP/FCMPE #0.0 compared with V0 (Rm = 0) instead of +0.0.
#[test]
fn fcmp_zero_form_compares_with_zero_not_v0() {
    // V0 = -5.0 so a compare against V0 gives "greater" (C), not "less" (N).
    for raw in [0x1e602028u32, 0x1e602038] {
        let c = run(raw, |c| {
            c.v[0] = dbits(-5.0);
            c.v[1] = dbits(-1.0);
        });
        assert_eq!(c.nzcv >> 28, 0b1000, "D less than 0.0, {raw:#x}");
        let c = run(raw, |c| {
            c.v[0] = dbits(7.0);
            c.v[1] = dbits(0.0);
        });
        assert_eq!(c.nzcv >> 28, 0b0110, "D equal to 0.0, {raw:#x}");
    }
    for raw in [0x1e202028u32, 0x1e202038] {
        let c = run(raw, |c| {
            c.v[0] = sbits(-5.0);
            c.v[1] = sbits(-1.0);
        });
        assert_eq!(c.nzcv >> 28, 0b1000, "S less than 0.0, {raw:#x}");
    }
}

#[test]
fn fcmp_register_form_still_compares_two_registers() {
    let c = run(0x1e622020, |c| {
        c.v[1] = dbits(1.0);
        c.v[2] = dbits(2.0);
    });
    assert_eq!(c.nzcv >> 28, 0b1000);
}

// Row: decode matched FCMP on bits 13:10 = 1000/1001. 1001 is FCCMP with
// cond = CS, so it decoded as FCMPE and ran the wrong instruction.
#[test]
fn fccmp_with_cs_condition_is_not_decoded_as_fcmpe() {
    // fccmp d1, d2, #5, hs. Condition true (C set): compare 1.0 with 2.0.
    let c = run(0x1e622425, |c| {
        c.nzcv = 1 << 29;
        c.v[1] = dbits(1.0);
        c.v[2] = dbits(2.0);
    });
    assert_eq!(c.nzcv >> 28, 0b1000);
    // Condition false: NZCV comes from the immediate (5 = 0b0101).
    let c = run(0x1e622425, |c| {
        c.nzcv = 0;
        c.v[1] = dbits(1.0);
        c.v[2] = dbits(2.0);
    });
    assert_eq!(c.nzcv >> 28, 0b0101);
}

#[test]
fn fccmp_single_precision_compares_when_the_condition_holds() {
    // fccmp s1, s2, #5, eq with Z set.
    let c = run(0x1e220425, |c| {
        c.nzcv = 1 << 30;
        c.v[1] = sbits(2.0);
        c.v[2] = sbits(1.0);
    });
    assert_eq!(c.nzcv >> 28, 0b0010);
}

// Row: FMOV Vd.D[1], Xn / FMOV Xd, Vn.D[1] used the low half.
#[test]
fn fmov_to_d1_writes_the_upper_half_and_keeps_the_lower() {
    let c = run(0x9eaf0020, |c| {
        c.v[0] = 0x1111_2222_3333_4444_5555_6666_7777_8888;
        c.x[1] = 0xAAAA_BBBB_CCCC_DDDD;
    });
    assert_eq!(c.v[0], 0xAAAA_BBBB_CCCC_DDDD_5555_6666_7777_8888);
}

#[test]
fn fmov_from_d1_reads_the_upper_half() {
    let c = run(0x9eae0020, |c| {
        c.v[1] = 0x1111_2222_3333_4444_5555_6666_7777_8888;
    });
    assert_eq!(c.x[0], 0x1111_2222_3333_4444);
}

#[test]
fn fmov_d_from_x_still_zeroes_the_upper_half() {
    let c = run(0x9e670020, |c| {
        c.v[0] = ALL_ONES;
        c.x[1] = 0xAAAA_BBBB_CCCC_DDDD;
    });
    assert_eq!(c.v[0], 0xAAAA_BBBB_CCCC_DDDD);
}

// Row: scalar writes must zero the bits above the element.
#[test]
fn fmov_reg_and_fcsel_zero_the_bits_above_the_element() {
    let src = 0x1111_2222_3333_4444_5555_6666_7777_8888u128;
    // fmov s0, s1 / fmov d0, d1
    let c = run(0x1e204020, |c| {
        c.v[0] = ALL_ONES;
        c.v[1] = src;
    });
    assert_eq!(c.v[0], 0x7777_8888);
    let c = run(0x1e604020, |c| {
        c.v[0] = ALL_ONES;
        c.v[1] = src;
    });
    assert_eq!(c.v[0], 0x5555_6666_7777_8888);
    // fcsel s0, s1, s2, eq: taken (Z set) and not taken.
    for (z, want) in [(true, 0x7777_8888u128), (false, 0x0000_00ABu128)] {
        let c = run(0x1e220c20, |c| {
            c.nzcv = if z { 1 << 30 } else { 0 };
            c.v[0] = ALL_ONES;
            c.v[1] = src;
            c.v[2] = 0xFFFF_FFFF_FFFF_FFFF_FFFF_FFFF_0000_00AB;
        });
        assert_eq!(c.v[0], want, "fcsel s z={z}");
    }
    // fcsel d0, d1, d2, eq
    for (z, want) in [(true, 0x5555_6666_7777_8888u128), (false, 0xAB)] {
        let c = run(0x1e620c20, |c| {
            c.nzcv = if z { 1 << 30 } else { 0 };
            c.v[0] = ALL_ONES;
            c.v[1] = src;
            c.v[2] = 0xFFFF_FFFF_FFFF_FFFF_0000_0000_0000_00AB;
        });
        assert_eq!(c.v[0], want, "fcsel d z={z}");
    }
}

// The audit half of the row: these already wrote only the element.
#[test]
fn scalar_fp_arithmetic_zeroes_the_bits_above_the_element() {
    let junk = 0xFFFFu128 << 100;
    let (s1, s2, s3) = (sbits(1.5) | junk, sbits(2.0) | junk, sbits(0.5) | junk);
    let (d1, d2, d3) = (dbits(1.5) | junk, dbits(2.0) | junk, dbits(0.5) | junk);
    let cases: [(u32, u128); 8] = [
        (0x1e20c020, sbits(1.5)),           // fabs s0, s1
        (0x1e60c020, dbits(1.5)),           // fabs d0, d1
        (0x1e214020, sbits(-1.5)),          // fneg s0, s1
        (0x1e21c020, sbits(1.5f32.sqrt())), // fsqrt s0, s1
        (0x1e222820, sbits(3.5)),           // fadd s0, s1, s2
        (0x1e622820, dbits(3.5)),           // fadd d0, d1, d2
        (0x1e228820, sbits(-3.0)),          // fnmul s0, s1, s2
        (0x1f020c20, sbits(3.5)),           // fmadd s0, s1, s2, s3
    ];
    for (raw, want) in cases {
        let c = run(raw, |c| {
            c.v[0] = ALL_ONES;
            let d = (raw >> 22) & 1 == 1;
            c.v[1] = if d { d1 } else { s1 };
            c.v[2] = if d { d2 } else { s2 };
            c.v[3] = if d { d3 } else { s3 };
        });
        assert_eq!(c.v[0], want, "{raw:#x}");
    }
}

// Row: FRINT* were unimplemented (decoded as FCVT and ignored).
fn frint_raw(double: bool, op: u32) -> u32 {
    (if double { 0x1e604020 } else { 0x1e204020 }) | (op << 15)
}
const FRINTN: u32 = 0b001000;
const FRINTP: u32 = 0b001001;
const FRINTM: u32 = 0b001010;
const FRINTZ: u32 = 0b001011;
const FRINTA: u32 = 0b001100;
const FRINTX: u32 = 0b001110;
const FRINTI: u32 = 0b001111;

#[test]
fn frint_rounds_per_instruction_in_double_and_single() {
    // (op, input, expected)
    let cases: [(u32, f64, f64); 17] = [
        (FRINTN, 2.5, 2.0),
        (FRINTN, 3.5, 4.0),
        (FRINTN, -2.5, -2.0),
        (FRINTA, 2.5, 3.0),
        (FRINTA, -2.5, -3.0),
        (FRINTA, 0.5, 1.0),
        (FRINTA, 2.4, 2.0),
        (FRINTP, 1.2, 2.0),
        (FRINTP, -1.2, -1.0),
        (FRINTM, 1.2, 1.0),
        (FRINTM, -1.2, -2.0),
        (FRINTZ, 1.9, 1.0),
        (FRINTZ, -1.9, -1.0),
        (FRINTZ, -0.5, -0.0),
        (FRINTP, -0.5, -0.0),
        (FRINTX, 2.5, 2.0),
        (FRINTI, 3.5, 4.0),
    ];
    for (op, x, want) in cases {
        let c = run(frint_raw(true, op), |c| {
            c.v[0] = ALL_ONES;
            c.v[1] = dbits(x);
        });
        assert_eq!(c.v[0], dbits(want), "D op={op:#b} x={x}");
        let c = run(frint_raw(false, op), |c| {
            c.v[0] = ALL_ONES;
            c.v[1] = sbits(x as f32);
        });
        assert_eq!(c.v[0], sbits(want as f32), "S op={op:#b} x={x}");
    }
}

#[test]
fn frinti_and_frintx_follow_fpcr_rounding_mode() {
    // FPCR.RMode = bits 23:22: 0 nearest-even, 1 +inf, 2 -inf, 3 zero.
    let cases: [(u32, f64, f64); 6] = [
        (0, 2.5, 2.0),
        (1, 1.2, 2.0),
        (2, -1.2, -2.0),
        (3, 1.9, 1.0),
        (3, -1.9, -1.0),
        (2, 1.9, 1.0),
    ];
    for op in [FRINTI, FRINTX] {
        for (rmode, x, want) in cases {
            let c = run(frint_raw(true, op), |c| {
                c.fpcr = rmode << 22;
                c.v[1] = dbits(x);
            });
            assert_eq!(c.v[0], dbits(want), "op={op:#b} rmode={rmode} x={x}");
        }
    }
}

#[test]
fn unallocated_frint_opcode_is_an_illegal_instruction() {
    // opcode 0b001101 is not allocated.
    assert!(run_err(frint_raw(true, 0b001101)));
}

// Row: SCVTF/UCVTF/FCVTZS/FCVTZU with #fbits were unimplemented.
#[test]
fn scvtf_ucvtf_fixed_point_scale_by_fbits() {
    // scvtf d0, w1, #4 : 0x50 -> 5.0; W1 = -80 -> -5.0
    let c = run(0x1e42f020, |c| c.x[1] = 0x50);
    assert_eq!(c.v[0], dbits(5.0));
    let c = run(0x1e42f020, |c| c.x[1] = 0xFFFF_FFB0);
    assert_eq!(c.v[0], dbits(-5.0));
    // ucvtf d0, w1, #4 : 0xFFFFFFB0 = 4294967216 -> /16
    let c = run(0x1e43f020, |c| c.x[1] = 0xFFFF_FFB0);
    assert_eq!(c.v[0], dbits(4294967216.0 / 16.0));
    // scvtf d0, x1, #4
    let c = run(0x9e42f020, |c| c.x[1] = (-80i64) as u64);
    assert_eq!(c.v[0], dbits(-5.0));
    // scvtf s0, w1, #4
    let c = run(0x1e02f020, |c| {
        c.v[0] = ALL_ONES;
        c.x[1] = 0x50;
    });
    assert_eq!(c.v[0], sbits(5.0));
    // scvtf s0, x1, #64 : i64::MIN / 2^64 = -0.5
    let c = run(0x9e020020, |c| c.x[1] = 1 << 63);
    assert_eq!(c.v[0], sbits(-0.5));
    // ucvtf s0, x1, #3 : 20 / 8 = 2.5
    let c = run(0x9e03f420, |c| c.x[1] = 20);
    assert_eq!(c.v[0], sbits(2.5));
}

#[test]
fn fcvtz_fixed_point_scales_truncates_and_saturates() {
    // fcvtzs w0, d1, #4
    let c = run(0x1e58f020, |c| {
        c.x[0] = u64::MAX;
        c.v[1] = dbits(2.5);
    });
    assert_eq!(c.x[0], 40);
    let c = run(0x1e58f020, |c| c.v[1] = dbits(-2.5));
    assert_eq!(c.x[0], 0xFFFF_FFD8, "W result is zero-extended");
    let c = run(0x1e58f020, |c| c.v[1] = dbits(1e10));
    assert_eq!(c.x[0], 0x7FFF_FFFF);
    let c = run(0x1e58f020, |c| c.v[1] = dbits(f64::NAN));
    assert_eq!(c.x[0], 0);
    // fcvtzs x0, d1, #4
    let c = run(0x9e58f020, |c| c.v[1] = dbits(-2.5));
    assert_eq!(c.x[0], (-40i64) as u64);
    // fcvtzs w0, s1, #4
    let c = run(0x1e18f020, |c| c.v[1] = sbits(2.5));
    assert_eq!(c.x[0], 40);
    // fcvtzs x0, s1, #62 : 1.5 * 2^62
    let c = run(0x9e180820, |c| c.v[1] = sbits(1.5));
    assert_eq!(c.x[0], 0x6000_0000_0000_0000);
    // fcvtzu w0, d1, #4
    let c = run(0x1e59f020, |c| c.v[1] = dbits(2.5));
    assert_eq!(c.x[0], 40);
    let c = run(0x1e59f020, |c| c.v[1] = dbits(-2.5));
    assert_eq!(c.x[0], 0);
    // fcvtzu w0, s1, #32 : 0.5 -> 0x80000000, 3.0 saturates
    let c = run(0x1e198020, |c| c.v[1] = sbits(0.5));
    assert_eq!(c.x[0], 0x8000_0000);
    let c = run(0x1e198020, |c| c.v[1] = sbits(3.0));
    assert_eq!(c.x[0], 0xFFFF_FFFF);
    // fcvtzu x0, s1, #4
    let c = run(0x9e19f020, |c| c.v[1] = sbits(2.5));
    assert_eq!(c.x[0], 40);
}

#[test]
fn fixed_point_convert_with_32_bit_register_and_fbits_over_32_is_illegal() {
    // fcvtzs w0, d1 with scale = 16 (fbits 48) is unallocated for sf = 0.
    assert!(run_err(0x1e584020));
}

// Row: a W destination must clear bits 63:32 of Xd.
#[test]
fn fcvt_to_w_register_zero_extends_negative_results() {
    let cases: [(u32, u128); 6] = [
        (0x1e780020, dbits(-1.0)), // fcvtzs w0, d1
        (0x1e380020, sbits(-1.0)), // fcvtzs w0, s1
        (0x1e200020, sbits(-1.0)), // fcvtns w0, s1
        (0x1e640020, dbits(-1.0)), // fcvtas w0, d1
        (0x1e700020, dbits(-1.0)), // fcvtms w0, d1
        (0x1e300020, sbits(-1.0)), // fcvtms w0, s1
    ];
    for (raw, v) in cases {
        let c = run(raw, |c| {
            c.x[0] = u64::MAX;
            c.v[1] = v;
        });
        assert_eq!(c.x[0], 0xFFFF_FFFF, "{raw:#x}");
    }
    // and the X form keeps the sign extension
    let c = run(0x9e780020, |c| c.v[1] = dbits(-1.0));
    assert_eq!(c.x[0], u64::MAX);
}

#[test]
fn smov_and_umov_to_w_register_zero_the_upper_half() {
    // smov w0, v1.b[3] ; byte 0x80 -> 0xFFFFFF80
    let c = run(0x0e072c20, |c| {
        c.x[0] = u64::MAX;
        c.v[1] = 0x80u128 << 24;
    });
    assert_eq!(c.x[0], 0xFFFF_FF80);
    // smov w0, v1.h[1] ; 0x8001 -> 0xFFFF8001
    let c = run(0x0e062c20, |c| {
        c.x[0] = u64::MAX;
        c.v[1] = 0x8001u128 << 16;
    });
    assert_eq!(c.x[0], 0xFFFF_8001);
    // umov w0, v1.b[3]
    let c = run(0x0e073c20, |c| {
        c.x[0] = u64::MAX;
        c.v[1] = 0x80u128 << 24;
    });
    assert_eq!(c.x[0], 0x80);
    // umov w0, v1.s[1]
    let c = run(0x0e0c3c20, |c| {
        c.x[0] = u64::MAX;
        c.v[1] = 0x8000_0001u128 << 32;
    });
    assert_eq!(c.x[0], 0x8000_0001);
    // smov x0, v1.b[3] sign-extends to 64 bits
    let c = run(0x4e072c20, |c| c.v[1] = 0x80u128 << 24);
    assert_eq!(c.x[0], 0xFFFF_FFFF_FFFF_FF80);
}

// Row: FJCVTZS saturated and set Z whenever the result was 0. (It also never
// decoded: the decoder looked for bits 21:16 = 011110, not 111110.)
#[test]
fn fjcvtzs_wraps_modulo_2_32_and_sets_z_only_for_exact_int32() {
    // (input, W result, Z)
    let cases: [(f64, u64, bool); 9] = [
        (1.0, 1, true),
        (1.5, 1, false),
        (4294967296.0 + 5.0, 5, false),
        (-1.0, 0xFFFF_FFFF, true),
        (0.0, 0, true),
        (-0.0, 0, false),
        (2147483648.0, 0x8000_0000, false),
        (-2147483648.0, 0x8000_0000, true),
        (f64::INFINITY, 0, false),
    ];
    for (x, want, z) in cases {
        let c = run(0x1e7e0020, |c| {
            c.x[0] = u64::MAX;
            c.nzcv = 0xF000_0000;
            c.v[1] = dbits(x);
        });
        assert_eq!(c.x[0], want, "fjcvtzs {x}");
        assert_eq!(c.nzcv >> 28, if z { 0b0100 } else { 0 }, "flags for {x}");
    }
    let c = run(0x1e7e0020, |c| c.v[1] = dbits(f64::NAN));
    assert_eq!((c.x[0], c.nzcv >> 28), (0, 0));
    // A huge value wraps rather than saturating: 2^40 + 7.
    let c = run(0x1e7e0020, |c| c.v[1] = dbits(1099511627776.0 + 7.0));
    assert_eq!(c.x[0], 7);
}

// Row: FMADD family. Already correct on main; kept as regression tests.
#[test]
fn fmadd_family_double_uses_the_documented_signs() {
    let set = |c: &mut Aarch64ArchState| {
        c.v[1] = dbits(2.0);
        c.v[2] = dbits(3.0);
        c.v[3] = dbits(10.0);
    };
    assert_eq!(run(0x1f420c20, set).v[0], dbits(16.0)); // fmadd  a + n*m
    assert_eq!(run(0x1f428c20, set).v[0], dbits(4.0)); // fmsub  a - n*m
    assert_eq!(run(0x1f620c20, set).v[0], dbits(-16.0)); // fnmadd -a - n*m
    assert_eq!(run(0x1f628c20, set).v[0], dbits(-4.0)); // fnmsub -a + n*m
}

#[test]
fn fmadd_family_single_uses_the_documented_signs() {
    let set = |c: &mut Aarch64ArchState| {
        c.v[0] = ALL_ONES;
        c.v[1] = sbits(2.0);
        c.v[2] = sbits(3.0);
        c.v[3] = sbits(10.0);
    };
    assert_eq!(run(0x1f020c20, set).v[0], sbits(16.0));
    assert_eq!(run(0x1f028c20, set).v[0], sbits(4.0));
    assert_eq!(run(0x1f220c20, set).v[0], sbits(-16.0));
    assert_eq!(run(0x1f228c20, set).v[0], sbits(-4.0));
}

#[test]
fn fmadd_rounds_once() {
    // n = m = 1 + 2^-30, a = -(1 + 2^-29): exact n*m + a = 2^-60.
    let n = 1.0 + 2f64.powi(-30);
    let c = run(0x1f420c20, |c| {
        c.v[1] = dbits(n);
        c.v[2] = dbits(n);
        c.v[3] = dbits(-(1.0 + 2f64.powi(-29)));
    });
    assert_eq!(c.v[0], dbits(2f64.powi(-60)));
    // single: n = m = 1 + 2^-12, a = -(1 + 2^-11): exact result 2^-24.
    let n = 1.0f32 + 2f32.powi(-12);
    let c = run(0x1f020c20, |c| {
        c.v[1] = sbits(n);
        c.v[2] = sbits(n);
        c.v[3] = sbits(-(1.0 + 2f32.powi(-11)));
    });
    assert_eq!(c.v[0], sbits(2f32.powi(-24)));
}

// Row: FCVT between precisions keeps working.
#[test]
fn fcvt_between_single_and_double_still_works() {
    let c = run(0x1e22c020, |c| c.v[1] = sbits(1.5)); // fcvt d0, s1
    assert_eq!(c.v[0], dbits(1.5));
    let c = run(0x1e624020, |c| {
        c.v[0] = ALL_ONES;
        c.v[1] = dbits(1.5);
    }); // fcvt s0, d1
    assert_eq!(c.v[0], sbits(1.5));
}

// Row: unallocated FP encodings fell into `Opcode::Fcvt` and did nothing.
#[test]
fn unallocated_scalar_fp_encodings_are_illegal_instructions() {
    // conversion rmode:opcode = 11:010 ; 2-source opcode 0b1001 ; 1-source 0b001101
    for raw in [0x1e7a0020u32, 0x1e629820, 0x1e6c8020] {
        assert!(run_err(raw), "{raw:#x}");
    }
}
