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

/// Arm ARM `ComputePAC(data, modifier, key0, key1)`.
pub fn compute_pac(_data: u64, _modifier: u64, _key0: u64, _key1: u64, _alg: PacAlgorithm) -> u64 {
    0
}

fn cell_shuffle(x: u64) -> u64 {
    x
}
fn cell_inv_shuffle(x: u64) -> u64 {
    x
}
fn sub(x: u64) -> u64 {
    x
}
fn inv_sub(x: u64) -> u64 {
    x
}
fn sub1(x: u64) -> u64 {
    x
}
fn tweak_shuffle(x: u64) -> u64 {
    x
}
fn tweak_inv_shuffle(x: u64) -> u64 {
    x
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
                assert_eq!(got, table[k][d], "{alg:?} key {k} data {d}: got {got:#010x}");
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
