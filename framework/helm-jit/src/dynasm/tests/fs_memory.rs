use super::*;

/// LDPSW shares an opcode with LDP and differs only in `signed_load`, which
/// the emitter ignored: Linux computed a patch address 4 GiB too high.
/// Issue #28.
#[test]
fn ldpsw_sign_extends_both_registers() {
    assert_same_with_memory(0x6940_0c20, "LDPSW X0, X3, [X1]");
    assert_same_with_memory(0x2940_0c20, "LDP W0, W3, [X1]");
}

/// The W form of a signed load extends to 32 bits and clears the rest; the
/// emitter always extended to 64. Issue #28.
#[test]
fn signed_loads_extend_to_the_width_of_the_destination() {
    for (raw, label) in [
        (0x39c0_0020, "LDRSB W0, [X1]"),
        (0x3980_0020, "LDRSB X0, [X1]"),
        (0x79c0_0020, "LDRSH W0, [X1]"),
        (0x7980_0020, "LDRSH X0, [X1]"),
        (0xb980_0020, "LDRSW X0, [X1]"),
    ] {
        assert_same_with_memory(raw, label);
    }
}

/// The most negative value divided by -1 overflows. ARM returns the value
/// unchanged; x86 `idiv` traps, so a guest could kill the simulator.
/// Issue #29.
#[test]
fn signed_division_overflow_does_not_trap() {
    for (raw, dividend, label) in [
        (0x9ac2_0c20, 0x8000_0000_0000_0000u64, "SDIV X0, X1, X2"),
        (0x1ac2_0c20, 0x8000_0000, "SDIV W0, W1, W2"),
    ] {
        for divisor in [u64::MAX, 0xFFFF_FFFF, 1, 0] {
            let mut init = InitState::default();
            init.x[1] = dividend;
            init.x[2] = divisor;
            assert_jit_matches_interpreter(raw, 0x1000, &init, label);
        }
    }
}

/// Hand-picked operands let a wrong flag computation through (see the test
/// below), so run random instruction sequences instead. Sequences rather
/// than single instructions, because flags are computed lazily and a fault
/// may only show in a later reader. Issue #28 and #35.
#[test]
fn random_sequences_match_the_interpreter() {
    // Fixed seed: a failure reproduces. xorshift64*.
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rng = move || {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        seed.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    let mut seen = std::collections::BTreeMap::<String, u32>::new();
    let mut failures = std::collections::BTreeMap::<String, String>::new();

    // Single instructions first: their failures name the opcode at fault.
    for round in 0..30_000 {
        let len = if round < 20_000 { 1 } else { 4 };
        if round == 20_000 && !failures.is_empty() {
            break;
        }
        let pc = 0x40_0000u64;
        let mut insns: Vec<Instruction> = Vec::new();
        let mut tries = 0;
        while insns.len() < len && tries < 400 {
            tries += 1;
            let at = pc + insns.len() as u64 * 4;
            // Groups: data processing immediate, register, branches, and
            // loads and stores.
            const GROUPS: [u32; 10] = [
                0b1000, 0b1001, 0b0101, 0b1101, 0b1010, 0b1011, 0b0100, 0b0110, 0b1100, 0b1110,
            ];
            let group = GROUPS[rng() as usize % GROUPS.len()];
            let mut raw = (rng() as u32 & !(0xF << 25)) | (group << 25);
            if group & 0b0111 == 0b0101 && rng() % 2 == 0 {
                raw &= !(0x3F << 10); // otherwise most shifts are unallocated
            }
            let Ok(insn) = aarch64_decode(raw, at) else {
                continue;
            };
            // The sweep has no system state, so leave those instructions out.
            let system = interpreter_only_in_fs(insn.opcode)
                && !matches!(insn.opcode, Opcode::StrSimd | Opcode::StpSimd);
            if !system && is_allocated(raw, insn.opcode) && compile_block(at, &[insn]).is_some() {
                insns.push(insn);
            }
        }

        let mut init = Aarch64ArchState::default();
        for x in &mut init.x {
            *x = match rng() % 6 {
                0 => 0,
                1 => u64::MAX,
                2 => 1 << (rng() % 64),
                3 => u64::from(rng() as u32),
                _ => rng(),
            };
        }
        init.sp = rng() & !0xF;
        init.pc = pc;
        init.nzcv = (rng() as u32) & 0xF000_0000;
        for v in &mut init.v {
            *v = u128::from(rng()) << 64 | u128::from(rng());
        }
        let mem = WrapMem((0..512).flat_map(|_| rng().to_le_bytes()).collect());

        let ops: Vec<String> = insns
            .iter()
            .map(|i| format!("{:?}{}", i.opcode, if i.sf { ".x" } else { ".w" }))
            .collect();
        for op in &ops {
            *seen.entry(op.clone()).or_default() += 1;
        }
        // The same sequence for SE, and for FS with its inline TLB.
        for fs in [false, true] {
            if let Some(why) = difference(&insns, &init, &mem, fs) {
                failures.entry(ops.join(",")).or_insert(why);
            }
        }
    }

    let summary: Vec<String> = failures
        .iter()
        .take(40)
        .map(|(ops, why)| format!("{ops}: {why}"))
        .collect();
    assert!(
        failures.is_empty(),
        "{} distinct sequences differ:\n{}",
        failures.len(),
        summary.join("\n")
    );
    assert!(seen.len() >= 100, "too few opcodes covered: {seen:?}");
}

/// The flags of a register-form ANDS or BICS were saved as "result AND 0",
/// so Z was set whatever the result and `TST Xn, Xm; B.EQ` always branched.
/// The test above missed it: its operands have no common bit. Issue #28.
#[test]
fn register_logical_flags_follow_a_nonzero_result() {
    for (raw, label) in [
        (0xea02_0020, "ANDS X0, X1, X2"),
        (0x6a02_0020, "ANDS W0, W1, W2"),
        (0xea02_003f, "TST X1, X2"),
        (0xea22_0020, "BICS X0, X1, X2"),
        (0x6a22_0020, "BICS W0, W1, W2"),
    ] {
        for (a, b) in [
            (0b0110, 0b0011),
            (u64::MAX, 0x8000_0000_0000_0000),
            (u64::MAX, 0x8000_0000),
            (u64::MAX, 0),
            (0xFFFF_FFFF_0000_0000, u64::MAX),
            (0b0100, 0b0011),
        ] {
            let mut init = InitState::default();
            init.x[1] = a;
            init.x[2] = b;
            assert_jit_matches_interpreter(raw, 0x1000, &init, label);
        }
    }
}
