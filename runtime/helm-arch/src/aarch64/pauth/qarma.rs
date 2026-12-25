//! The architected PAC algorithms: QARMA5 (FEAT_PACQARMA5) and QARMA3
//! (FEAT_PACQARMA3), Arm ARM `ComputePAC` / `ComputePACQARMA`. Issue #294.

/// Which architected block cipher `ComputePAC` uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacAlgorithm {
    /// QARMA5 (ID_AA64ISAR1_EL1.APA / GPA).
    Qarma5,
    /// QARMA3 (ID_AA64ISAR2_EL1.APA3 / GPA3).
    Qarma3,
}

/// Arm ARM `ComputePAC(data, modifier, key0, key1)`: the QARMA-64 tweakable
/// block cipher with `key0` the whitening key and `key1` the core key. QARMA5
/// runs 5 forward rounds with S-box sigma2 (`PACSub`/`PACInvSub`); QARMA3 runs
/// 3 with the involutory sigma1 (`PACSub1`).
pub fn compute_pac(data: u64, modifier: u64, key0: u64, key1: u64, alg: PacAlgorithm) -> u64 {
    let (iterations, fwd_sub, inv_sub_fn): (usize, fn(u64) -> u64, fn(u64) -> u64) = match alg {
        PacAlgorithm::Qarma5 => (4, sub, inv_sub),
        PacAlgorithm::Qarma3 => (2, sub1, sub1),
    };
    // modk0 = key0<0>:key0<63:2>:(key0<63> EOR key0<1>)
    let modk0 = (key0 << 63) | ((key0 >> 2) << 1) | ((key0 >> 63) ^ ((key0 >> 1) & 1));
    let mut runningmod = modifier;
    let mut workingval = data ^ key0;
    for (i, rc) in RC.iter().enumerate().take(iterations + 1) {
        workingval ^= key1 ^ runningmod;
        workingval ^= rc;
        if i > 0 {
            workingval = mult(cell_shuffle(workingval));
        }
        workingval = fwd_sub(workingval);
        runningmod = tweak_shuffle(runningmod);
    }
    workingval ^= modk0 ^ runningmod;
    workingval = fwd_sub(mult(cell_shuffle(workingval)));
    workingval = mult(cell_shuffle(workingval));
    workingval ^= key1;
    workingval = cell_inv_shuffle(workingval);
    workingval = inv_sub_fn(workingval);
    workingval = mult(workingval);
    workingval = cell_inv_shuffle(workingval);
    workingval ^= key0;
    workingval ^= runningmod;
    for i in 0..=iterations {
        workingval = inv_sub_fn(workingval);
        if i < iterations {
            workingval = cell_inv_shuffle(mult(workingval));
        }
        runningmod = tweak_inv_shuffle(runningmod);
        workingval ^= RC[iterations - i];
        workingval ^= key1 ^ runningmod;
        workingval ^= ALPHA;
    }
    workingval ^ modk0
}

const ALPHA: u64 = 0xC0AC_29B7_C97C_50DD;
const RC: [u64; 5] = [
    0x0000_0000_0000_0000,
    0x1319_8A2E_0370_7344,
    0xA409_3822_299F_31D0,
    0x082E_FA98_EC4E_6C89,
    0x4528_21E6_38D0_1377,
];

/// `PACCellShuffle`: output cell `i` (bits `4i+3:4i`) takes input cell
/// `CELL_SHUFFLE[i]`. This is QARMA's tau with Arm's little-endian cell
/// numbering.
const CELL_SHUFFLE: [usize; 16] = [13, 6, 11, 0, 7, 12, 1, 10, 8, 3, 14, 5, 2, 9, 4, 15];
/// `PACCellInvShuffle`: the inverse permutation.
const CELL_INV_SHUFFLE: [usize; 16] = [3, 6, 12, 9, 14, 11, 1, 4, 8, 13, 7, 2, 5, 0, 10, 15];
/// `PACSub` (sigma2) and `PACInvSub`.
const SBOX: [u8; 16] = [
    0xB, 0x6, 0x8, 0xF, 0xC, 0x0, 0x9, 0xE, 0x3, 0x7, 0x4, 0x5, 0xD, 0x2, 0x1, 0xA,
];
const INV_SBOX: [u8; 16] = [
    0x5, 0xE, 0xD, 0x8, 0xA, 0xB, 0x1, 0x9, 0x2, 0x6, 0xF, 0x0, 0x4, 0xC, 0x7, 0x3,
];
/// `PACSub1` (sigma1), an involution.
const SBOX1: [u8; 16] = [
    0xA, 0xD, 0xE, 0x6, 0xF, 0x7, 0x3, 0x5, 0x9, 0x8, 0x0, 0xC, 0xB, 0x1, 0x2, 0x4,
];
/// `TweakShuffle`: output cell `i` takes input cell `TWEAK_SHUFFLE[i]`, passed
/// through `TweakCellRot` when bit `i` of `TWEAK_ROT_OUT` is set.
const TWEAK_SHUFFLE: [usize; 16] = [4, 5, 6, 7, 11, 2, 3, 8, 12, 13, 14, 15, 0, 1, 10, 9];
const TWEAK_ROT_OUT: u16 =
    (1 << 2) | (1 << 4) | (1 << 7) | (1 << 11) | (1 << 12) | (1 << 14) | (1 << 15);
/// `TweakInvShuffle`: output cell `i` takes input cell `TWEAK_INV_SHUFFLE[i]`,
/// through `TweakCellInvRot` when bit `i` of `TWEAK_INV_ROT_OUT` is set.
const TWEAK_INV_SHUFFLE: [usize; 16] = [12, 13, 5, 6, 0, 1, 2, 3, 7, 15, 14, 4, 8, 9, 10, 11];
const TWEAK_INV_ROT_OUT: u16 =
    (1 << 0) | (1 << 6) | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 15);

#[inline]
fn cell(x: u64, i: usize) -> u64 {
    (x >> (4 * i)) & 0xF
}

fn permute(x: u64, map: &[usize; 16]) -> u64 {
    map.iter()
        .enumerate()
        .fold(0, |o, (i, &src)| o | (cell(x, src) << (4 * i)))
}

fn substitute(x: u64, sbox: &[u8; 16]) -> u64 {
    (0..16).fold(0, |o, i| {
        o | (u64::from(sbox[cell(x, i) as usize]) << (4 * i))
    })
}

fn cell_shuffle(x: u64) -> u64 {
    permute(x, &CELL_SHUFFLE)
}
fn cell_inv_shuffle(x: u64) -> u64 {
    permute(x, &CELL_INV_SHUFFLE)
}
fn sub(x: u64) -> u64 {
    substitute(x, &SBOX)
}
fn inv_sub(x: u64) -> u64 {
    substitute(x, &INV_SBOX)
}
fn sub1(x: u64) -> u64 {
    substitute(x, &SBOX1)
}

/// `RotCell(incell, amount)`: rotate a 4-bit cell left.
#[inline]
fn rot_cell(c: u64, amount: u32) -> u64 {
    ((c << amount) | (c >> (4 - amount))) & 0xF
}

/// `PACMult`: QARMA-64's involutory MixColumns, circ(0, rho, rho^2, rho).
fn mult(x: u64) -> u64 {
    let mut o = 0;
    for i in 0..4 {
        let (c0, c4, c8, c12) = (cell(x, i), cell(x, i + 4), cell(x, i + 8), cell(x, i + 12));
        let t0 = rot_cell(c8, 1) ^ rot_cell(c4, 2) ^ rot_cell(c0, 1);
        let t1 = rot_cell(c12, 1) ^ rot_cell(c4, 1) ^ rot_cell(c0, 2);
        let t2 = rot_cell(c12, 2) ^ rot_cell(c8, 1) ^ rot_cell(c0, 1);
        let t3 = rot_cell(c12, 1) ^ rot_cell(c8, 2) ^ rot_cell(c4, 1);
        o |= t3 << (4 * i) | t2 << (4 * (i + 4)) | t1 << (4 * (i + 8)) | t0 << (4 * (i + 12));
    }
    o
}

/// `TweakCellRot`: outcell<3> = cell<0> EOR cell<1>; outcell<2:0> = cell<3:1>.
#[inline]
fn tweak_cell_rot(c: u64) -> u64 {
    (((c ^ (c >> 1)) & 1) << 3) | (c >> 1)
}

/// `TweakCellInvRot`: outcell<3:1> = cell<2:0>; outcell<0> = cell<0> EOR cell<3>.
#[inline]
fn tweak_cell_inv_rot(c: u64) -> u64 {
    ((c << 1) & 0xE) | ((c ^ (c >> 3)) & 1)
}

fn tweak_permute(x: u64, map: &[usize; 16], rot_out: u16, rot: fn(u64) -> u64) -> u64 {
    map.iter().enumerate().fold(0, |o, (i, &src)| {
        let c = cell(x, src);
        let c = if rot_out & (1 << i) != 0 { rot(c) } else { c };
        o | (c << (4 * i))
    })
}

fn tweak_shuffle(x: u64) -> u64 {
    tweak_permute(x, &TWEAK_SHUFFLE, TWEAK_ROT_OUT, tweak_cell_rot)
}
fn tweak_inv_shuffle(x: u64) -> u64 {
    tweak_permute(x, &TWEAK_INV_SHUFFLE, TWEAK_INV_ROT_OUT, tweak_cell_inv_rot)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Known answers from QEMU 11.1.4 TCG (`-cpu max,pauth-qarma5=on` and
    // `pauth-qarma3=on`), a bare-metal EL1 probe executing
    // `PACGA Xd, Xn, Xm` = ComputePAC(Xn, Xm, APGAKeyHi, APGAKeyLo)<63:32>.
    // helm had no ComputePAC at all, so it could not advertise an
    // architected PAC algorithm and ran every PAC instruction as identity.
    // Issue #294.
    const KEYS: [(u64, u64); 3] = [
        (0x84be_85ce_9804_e94b, 0xec28_02d4_e0a4_88e9),
        (0, 0),
        (0xffff_ffff_ffff_ffff, 0x0123_4567_89ab_cdef),
    ];
    const DATA: [(u64, u64); 3] = [
        (0xfb62_3599_da6e_8127, 0x477d_469d_ec0b_8762),
        (0, 0),
        (0x1234_5678_9abc_def0, 0xfedc_ba98_7654_3210),
    ];
    // [key][data] -> ComputePAC<63:32>
    const QARMA5_TOP32: [[u32; 3]; 3] = [
        [0xc003_b939, 0x4772_3a1b, 0x052d_33a8],
        [0x79b3_4d85, 0x7624_3b95, 0xadb1_35fe],
        [0xb826_e4e4, 0xb4bb_e37c, 0x1e2e_ab39],
    ];

    const QARMA3_TOP32: [[u32; 3]; 3] = [
        [0xc8b7_fdc1, 0x56ed_f791, 0xe426_16e5],
        [0xe7fe_eb3f, 0x10d0_58ee, 0x422b_332d],
        [0x4911_1a93, 0xc6ba_1b47, 0x5cec_d1c8],
    ];

    fn check(alg: PacAlgorithm, table: &[[u32; 3]; 3]) {
        for (k, &(hi, lo)) in KEYS.iter().enumerate() {
            for (d, &(n, m)) in DATA.iter().enumerate() {
                let got = (compute_pac(n, m, hi, lo, alg) >> 32) as u32;
                assert_eq!(
                    got, table[k][d],
                    "{alg:?} key {k} data {d}: got {got:#010x}"
                );
            }
        }
    }

    #[test]
    fn qarma5_compute_pac_matches_the_architected_known_answers() {
        check(PacAlgorithm::Qarma5, &QARMA5_TOP32);
    }

    #[test]
    fn qarma3_compute_pac_matches_the_architected_known_answers() {
        check(PacAlgorithm::Qarma3, &QARMA3_TOP32);
    }

    #[test]
    fn qarma3_and_qarma5_differ_on_the_same_input() {
        let (hi, lo) = KEYS[0];
        let (n, m) = DATA[0];
        assert_ne!(
            compute_pac(n, m, hi, lo, PacAlgorithm::Qarma5),
            compute_pac(n, m, hi, lo, PacAlgorithm::Qarma3)
        );
    }

    const SAMPLES: [u64; 4] = [0, u64::MAX, 0x0123_4567_89ab_cdef, 0xdead_beef_cafe_f00d];

    #[test]
    fn inverse_cell_shuffle_and_inverse_sbox_undo_the_forward_steps() {
        for v in SAMPLES {
            assert_eq!(cell_inv_shuffle(cell_shuffle(v)), v);
            assert_eq!(inv_sub(sub(v)), v);
            assert_eq!(sub1(sub1(v)), v, "PACSub1 is an involution");
            assert_eq!(tweak_inv_shuffle(tweak_shuffle(v)), v);
        }
    }
}
