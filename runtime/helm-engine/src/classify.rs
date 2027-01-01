//! Instruction classification for probes, timing and plugins.

use helm_probe::BranchKind as ProbeBranchKind;
use helm_timing::TimingInsnClass;

/// Classify an AArch64 opcode for the plugin system.
/// Returns (InsnClass, opcode_name, is_stub).
pub(crate) fn classify_aarch64_opcode(
    op: helm_arch::aarch64::insn::Opcode,
) -> (helm_plugin::runtime::InsnClass, &'static str, bool) {
    use helm_arch::aarch64::insn::Opcode::*;
    use helm_plugin::runtime::InsnClass;

    match op {
        // Data processing
        Adr | Adrp | AddImm | SubImm | AddsImm | SubsImm | AndImm | OrrImm | EorImm | AndsImm
        | Movn | Movz | Movk | Sbfm | Bfm | Ubfm | Extr | AddReg | SubReg | AddsReg | SubsReg
        | AddExt | SubExt | AddsExt | SubsExt | AndReg | OrrReg | EorReg | AndsReg | BicReg
        | OrnReg | EonReg | BicsReg | Adc | Adcs | Sbc | Sbcs | Lsl | Lsr | Asr | Ror | Cls
        | Clz | Rev | Rev16 | Rev32 | Rbit | Csel | Csinc | Csinv | Csneg | Ccmn | Ccmp => {
            (InsnClass::IntAlu, "IntAlu", false)
        }

        Mul | Madd | Msub | Mneg | Smulh | Umulh | Sdiv | Udiv | Smaddl | Smsubl | Umaddl
        | Umsubl => (InsnClass::IntMul, "IntMul", false),

        Crc32 | Crc32c => (InsnClass::IntAlu, "Crc32", true), // stub

        // Branch
        B | Bl | Br | Blr | Ret | BCond | Cbz | Cbnz | Tbz | Tbnz | Svc | Hvc | Smc | Eret => {
            (InsnClass::Branch, "Branch", false)
        }

        // Load/Store
        Ldr | Ldrb | Ldrh | Ldrsb | Ldrsh | Ldrsw | LdrLit | LdrswLit | Ldp | Ldur | Ldurb
        | Ldurh | Ldursb | Ldursh | Ldursw | Ldxr | Ldaxr | Ldxp | Ldaxp | Ldar | LdrSimd
        | LdpSimd | LdurSimd => (InsnClass::Load, "Load", false),

        Str | Strb | Strh | Stp | Stur | Sturb | Sturh | Stxr | Stlxr | Stxp | Stlxp | Stlr
        | StrSimd | StpSimd | SturSimd => (InsnClass::Store, "Store", false),

        // Atomics
        Ldadd | Ldclr | Ldeor | Ldset | LdSmax | LdSmin | LdUmax | LdUmin | Swp | Cas | Casp => {
            (InsnClass::Atomic, "Atomic", false)
        }

        // FP
        FmovImm | FmovReg | FmovGpr | Fadd | Fsub | Fmul | Fdiv | Fsqrt | Fabs | Fneg | Fnmul
        | Fmax | Fmin | Fmaxnm | Fminnm | Fmadd | Fmsub | Fnmadd | Fnmsub | Fcmp | Fcmpe
        | Fccmp | Fccmpe | Fcvt | Fsel | FcvtzsGpr | FcvtzuGpr | ScvtfGpr | UcvtfGpr
        | FcvtnsGpr | FcvtnuGpr | FcvtmsGpr | FcvtmuGpr | FcvtpsGpr | FcvtpuGpr | FcvtasGpr
        | FcvtauGpr | ScalarScvtf | ScalarUcvtf | ScalarFcvtzs | ScalarFcvtzu | Frint
        | ScvtfFixed | UcvtfFixed | FcvtzsFixed | FcvtzuFixed => (InsnClass::FpAlu, "FpAlu", false),

        // System
        Nop | Wfi | Wfe | Sev | Sevl | Yield | Dmb | Dsb | Isb | Esb | Sb | Brk | Mrs | Msr
        | MsrImm | Sys | Clrex | Prfm => (InsnClass::System, "System", false),

        DcZva => (InsnClass::System, "DcZva", false),

        // SIMD — implemented
        SimdDup | SimdDupElem | SimdDupScalar | SimdIns | SimdInsElem | SimdUmov | SimdSmov
        | SimdMovi | SimdAdd | SimdSub | SimdMul | SimdAnd | SimdOrr | SimdEor | SimdBic
        | SimdNot | SimdNeg | SimdAbs | SimdCmeq | SimdCmgt | SimdCmge | SimdCmhi | SimdCmhs
        | SimdUmaxv | SimdUminv | SimdSmaxv | SimdRbit => (InsnClass::SimdAlu, "SimdImpl", false),

        // SIMD — stubs (silently skipped)
        SimdOther => (InsnClass::SimdAlu, "SimdOther", true),
        SimdBif | SimdBit | SimdBsl | SimdOrn | SimdOrrImm | SimdBicImm => {
            (InsnClass::SimdAlu, "SimdLogic", false)
        }
        SimdCmgt0 | SimdCmeq0 | SimdCmlt0 | SimdCmge0 | SimdCmle0 => {
            (InsnClass::SimdAlu, "SimdCmpZero", false)
        }
        SimdCmtst => (InsnClass::SimdAlu, "SimdCmp", false),
        SimdAddp => (InsnClass::SimdAlu, "SimdReduce", false),
        SimdAddv => (InsnClass::SimdAlu, "SimdReduce", true),
        SimdUmaxp | SimdSmaxp | SimdUminp | SimdSminp => (InsnClass::SimdAlu, "SimdReduce", false),
        SimdSshl | SimdUshl | SimdSshr | SimdUshr | SimdShl | SimdSli | SimdSri | SimdShrn => {
            (InsnClass::SimdAlu, "SimdShift", false)
        }
        SimdTbl | SimdTbx => (InsnClass::SimdAlu, "SimdTbl", false),
        SimdZip1 | SimdZip2 | SimdUzp1 | SimdUzp2 | SimdTrn1 | SimdTrn2 => {
            (InsnClass::SimdAlu, "SimdPermute", false)
        }
        SimdExt => (InsnClass::SimdAlu, "SimdExt", false),
        SimdRev64 | SimdRev32 | SimdRev16 => (InsnClass::SimdAlu, "SimdRev", false),
        SimdCnt | SimdClz => (InsnClass::SimdAlu, "SimdBitCount", true),
        SimdSxtl | SimdUxtl => (InsnClass::SimdAlu, "SimdExtend", true),
        SimdSmin | SimdUmin | SimdSmax | SimdUmax => (InsnClass::SimdAlu, "SimdMinMax", true),
        SimdFadd | SimdFsub | SimdFmul | SimdFdiv | SimdFabs | SimdFneg | SimdFsqrt | SimdFcmeq
        | SimdFcmgt | SimdFcmge | SimdFcvtzs | SimdFcvtzu | SimdScvtf | SimdUcvtf | SimdFrintm
        | SimdFrintn | SimdFrintp | SimdFrintz | SimdFcvtl | SimdFcvtn | SimdFpThreeSame
        | SimdFpByElement | SimdFpFixedConvert => (InsnClass::SimdAlu, "SimdFp", true),
        SimdMvni | SimdFmov => (InsnClass::SimdAlu, "SimdMov", true),
        SimdLd1 | SimdSt1 => (InsnClass::Load, "SimdLd1St1", false),
        SimdXtn => (InsnClass::SimdAlu, "SimdXtn", false),
        SimdLd2 | SimdSt2 | SimdLd3 | SimdSt3 | SimdLd4 | SimdSt4 | SimdLd1r => {
            (InsnClass::SimdAlu, "SimdMultiStruct", true)
        }

        FcvtzsVec | FcvtzuVec => (InsnClass::SimdAlu, "SimdVecCvt", true),

        SimdLongDiff | SimdLongElem => (InsnClass::SimdAlu, "SimdLong", true),
        ScalarFabd => (InsnClass::SimdAlu, "SimdFp", true),
        ScalarUqsub => (InsnClass::SimdAlu, "SimdSat", true),
        ScalarAddp => (InsnClass::SimdAlu, "ScalarAddp", false),
        // v8.3/v8.4 new opcodes
        Ldapr | Ldaprh | Ldaprb => (InsnClass::Load, "LdaprRcpc", false),
        LdapurB | LdapurH | Ldapur | LdapursB | LdapursH | LdapursW => {
            (InsnClass::Load, "LdapurRcpc2", false)
        }
        StlurB | StlurH | Stlur => (InsnClass::Store, "StlurRcpc2", false),
        Fjcvtzs => (InsnClass::FpAlu, "Fjcvtzs", false),
        Fcadd | Fcmla | FcmlaElem => (InsnClass::SimdAlu, "FcmaComplex", false),
        Sdot | Udot | SdotElem | UdotElem => (InsnClass::SimdAlu, "DotProduct", false),
        Setf8 | Setf16 | Cfinv | Rmif | Xaflag | Axflag => (InsnClass::IntAlu, "FlagM", false),
        Bti => (InsnClass::System, "Bti", false),
        PacHint | PacReg | PacRegZ | AutReg | AutRegZ | Xpac => (InsnClass::System, "PAC", false),
        Pacga => (InsnClass::IntAlu, "Pacga", false),
        Ldra => (InsnClass::Load, "Ldra", false),
        RetAut => (InsnClass::Branch, "RetAut", false),
        BrAut | BrAutZ => (InsnClass::Branch, "BrAut", false),
        BlrAut | BlrAutZ => (InsnClass::Branch, "BlrAut", false),
        EretAut => (InsnClass::Branch, "EretAut", false),
        Sha3 | Sha512 | Sm3 | Sm4 => (InsnClass::SimdAlu, "CryptoStub", true),

        Undefined => (InsnClass::Unknown, "Undefined", false),
    }
}

/// Convert an AArch64 opcode to a `helm_probe::BranchKind`.
pub(crate) fn probe_branch_kind(op: helm_arch::aarch64::insn::Opcode) -> ProbeBranchKind {
    use helm_arch::aarch64::insn::Opcode::*;
    match op {
        B => ProbeBranchKind::DirectUncond,
        Bl => ProbeBranchKind::Call,
        Ret | Eret | RetAut | EretAut => ProbeBranchKind::Return,
        Br | BrAut | BrAutZ => ProbeBranchKind::IndirectJump,
        Blr | BlrAut | BlrAutZ => ProbeBranchKind::IndirectCall,
        BCond | Cbz | Cbnz | Tbz | Tbnz => ProbeBranchKind::DirectCond,
        _ => ProbeBranchKind::DirectUncond,
    }
}

/// Map a helm-plugin InsnClass to helm-probe InsnClass.
pub(crate) fn to_probe_class(c: helm_plugin::runtime::InsnClass) -> helm_probe::InsnClass {
    use helm_plugin::runtime::InsnClass as P;
    use helm_probe::InsnClass as H;
    match c {
        P::IntAlu => H::IntAlu,
        P::IntMul => H::IntMul,
        P::Branch => H::Branch,
        P::Load => H::Load,
        P::Store => H::Store,
        P::FpAlu => H::FpAlu,
        P::SimdAlu => H::SimdAlu,
        P::System => H::System,
        P::Nop => H::Nop,
        P::Atomic => H::Atomic,
        P::Unknown => H::Unknown,
    }
}

/// Map a helm-plugin InsnClass to helm-timing's TimingInsnClass.
pub(crate) fn to_timing_class(c: helm_plugin::runtime::InsnClass) -> TimingInsnClass {
    use helm_plugin::runtime::InsnClass as P;
    use TimingInsnClass as T;

    match c {
        P::IntAlu => T::IntAlu,
        P::IntMul => T::IntMul,
        P::Branch => T::Branch,
        P::Load => T::Load,
        P::Store => T::Store,
        P::FpAlu => T::FpAlu,
        P::SimdAlu => T::SimdAlu,
        P::System => T::System,
        P::Nop => T::Nop,
        P::Atomic => T::Atomic,
        P::Unknown => T::Unknown,
    }
}

/// Map a `TimingInsnClass` to a `helm_probe::InsnClass`.
pub(crate) fn timing_to_probe_class(c: TimingInsnClass) -> helm_probe::InsnClass {
    use helm_probe::InsnClass as H;
    match c {
        TimingInsnClass::IntAlu => H::IntAlu,
        TimingInsnClass::IntMul => H::IntMul,
        TimingInsnClass::Branch => H::Branch,
        TimingInsnClass::Load => H::Load,
        TimingInsnClass::Store => H::Store,
        TimingInsnClass::FpAlu => H::FpAlu,
        TimingInsnClass::SimdAlu => H::SimdAlu,
        TimingInsnClass::System => H::System,
        TimingInsnClass::Nop => H::Nop,
        TimingInsnClass::Atomic => H::Atomic,
        TimingInsnClass::Unknown => H::Unknown,
    }
}

/// Map a RISC-V instruction to a `helm_probe::BranchKind`.
pub(crate) fn riscv_probe_branch_kind(insn: &helm_arch::riscv::Instruction) -> ProbeBranchKind {
    use helm_arch::riscv::Instruction::*;
    match insn {
        BEQ { .. } | BNE { .. } | BLT { .. } | BGE { .. } | BLTU { .. } | BGEU { .. } => {
            ProbeBranchKind::DirectCond
        }
        JAL { rd, .. } if *rd == 1 || *rd == 5 => ProbeBranchKind::Call,
        JAL { .. } => ProbeBranchKind::DirectUncond,
        JALR { rd, rs1, .. } if *rd == 0 && (*rs1 == 1 || *rs1 == 5) => ProbeBranchKind::Return,
        JALR { rd, .. } if *rd == 1 || *rd == 5 => ProbeBranchKind::IndirectCall,
        JALR { .. } => ProbeBranchKind::IndirectJump,
        _ => ProbeBranchKind::DirectUncond,
    }
}

pub(crate) fn predict_riscv_branch(
    insn: &helm_arch::riscv::Instruction,
    pc: u64,
    target: u64,
) -> bool {
    use helm_arch::riscv::Instruction::*;

    match insn {
        BEQ { .. } | BNE { .. } | BLT { .. } | BGE { .. } | BLTU { .. } | BGEU { .. } => {
            target <= pc
        }
        _ => true,
    }
}

pub(crate) fn riscv_branch_taken(
    insn: &helm_arch::riscv::Instruction,
    next_pc: u64,
    fallthrough: u64,
) -> bool {
    use helm_arch::riscv::Instruction::*;

    match insn {
        BEQ { .. } | BNE { .. } | BLT { .. } | BGE { .. } | BLTU { .. } | BGEU { .. } => {
            next_pc != fallthrough
        }
        _ => true,
    }
}

pub(crate) fn classify_riscv_timing_class(insn: &helm_arch::riscv::Instruction) -> TimingInsnClass {
    use helm_arch::riscv::Instruction::*;

    match insn {
        LB { .. }
        | LH { .. }
        | LW { .. }
        | LD { .. }
        | LBU { .. }
        | LHU { .. }
        | LWU { .. }
        | FLW { .. }
        | FLD { .. } => TimingInsnClass::Load,

        SB { .. } | SH { .. } | SW { .. } | SD { .. } | FSW { .. } | FSD { .. } => {
            TimingInsnClass::Store
        }

        JAL { .. }
        | JALR { .. }
        | BEQ { .. }
        | BNE { .. }
        | BLT { .. }
        | BGE { .. }
        | BLTU { .. }
        | BGEU { .. }
        | ECALL
        | EBREAK
        | MRET
        | SRET => TimingInsnClass::Branch,

        MUL { .. }
        | MULH { .. }
        | MULHSU { .. }
        | MULHU { .. }
        | DIV { .. }
        | DIVU { .. }
        | REM { .. }
        | REMU { .. }
        | MULW { .. }
        | DIVW { .. }
        | DIVUW { .. }
        | REMW { .. }
        | REMUW { .. }
        | CLMUL { .. }
        | CLMULH { .. }
        | CLMULR { .. } => TimingInsnClass::IntMul,

        LR_W { .. }
        | SC_W { .. }
        | AMOSWAP_W { .. }
        | AMOADD_W { .. }
        | AMOXOR_W { .. }
        | AMOAND_W { .. }
        | AMOOR_W { .. }
        | AMOMIN_W { .. }
        | AMOMAX_W { .. }
        | AMOMINU_W { .. }
        | AMOMAXU_W { .. }
        | LR_D { .. }
        | SC_D { .. }
        | AMOSWAP_D { .. }
        | AMOADD_D { .. }
        | AMOXOR_D { .. }
        | AMOAND_D { .. }
        | AMOOR_D { .. }
        | AMOMIN_D { .. }
        | AMOMAX_D { .. }
        | AMOMINU_D { .. }
        | AMOMAXU_D { .. } => TimingInsnClass::Atomic,

        FMADD_S { .. }
        | FMSUB_S { .. }
        | FNMSUB_S { .. }
        | FNMADD_S { .. }
        | FADD_S { .. }
        | FSUB_S { .. }
        | FMUL_S { .. }
        | FDIV_S { .. }
        | FSQRT_S { .. }
        | FSGNJ_S { .. }
        | FSGNJN_S { .. }
        | FSGNJX_S { .. }
        | FMIN_S { .. }
        | FMAX_S { .. }
        | FCVT_W_S { .. }
        | FCVT_WU_S { .. }
        | FCVT_L_S { .. }
        | FCVT_LU_S { .. }
        | FMV_X_W { .. }
        | FEQ_S { .. }
        | FLT_S { .. }
        | FLE_S { .. }
        | FCLASS_S { .. }
        | FCVT_S_W { .. }
        | FCVT_S_WU { .. }
        | FCVT_S_L { .. }
        | FCVT_S_LU { .. }
        | FMV_W_X { .. }
        | FMADD_D { .. }
        | FMSUB_D { .. }
        | FNMSUB_D { .. }
        | FNMADD_D { .. }
        | FADD_D { .. }
        | FSUB_D { .. }
        | FMUL_D { .. }
        | FDIV_D { .. }
        | FSQRT_D { .. }
        | FSGNJ_D { .. }
        | FSGNJN_D { .. }
        | FSGNJX_D { .. }
        | FMIN_D { .. }
        | FMAX_D { .. }
        | FCVT_S_D { .. }
        | FCVT_D_S { .. }
        | FEQ_D { .. }
        | FLT_D { .. }
        | FLE_D { .. }
        | FCLASS_D { .. }
        | FCVT_W_D { .. }
        | FCVT_WU_D { .. }
        | FCVT_L_D { .. }
        | FCVT_LU_D { .. }
        | FMV_X_D { .. }
        | FCVT_D_W { .. }
        | FCVT_D_WU { .. }
        | FCVT_D_L { .. }
        | FCVT_D_LU { .. }
        | FMV_D_X { .. } => TimingInsnClass::FpAlu,

        VSETVLI { .. }
        | VSETIVLI { .. }
        | VSETVL { .. }
        | VECTOR_OP { .. }
        | VECTOR_CRYPTO_OP { .. } => TimingInsnClass::SimdAlu,

        FENCE { .. }
        | FENCE_I
        | CSRRW { .. }
        | CSRRS { .. }
        | CSRRC { .. }
        | CSRRWI { .. }
        | CSRRSI { .. }
        | CSRRCI { .. }
        | WFI
        | SFENCE_VMA { .. }
        | XTHEAD_OP { .. } => TimingInsnClass::System,

        _ => TimingInsnClass::IntAlu,
    }
}

/// Classify an AArch64 branch opcode into a `BranchKind`.
pub(crate) fn classify_branch_kind(
    op: helm_arch::aarch64::insn::Opcode,
) -> helm_plugin::runtime::BranchKind {
    use helm_arch::aarch64::insn::Opcode::*;
    use helm_plugin::runtime::BranchKind;

    match op {
        B => BranchKind::DirectUncond,
        Bl => BranchKind::Call,
        Ret | RetAut | Eret | EretAut => BranchKind::Return,
        Br | BrAut | BrAutZ => BranchKind::IndirectJump,
        Blr | BlrAut | BlrAutZ => BranchKind::IndirectCall,
        BCond | Cbz | Cbnz | Tbz | Tbnz => BranchKind::DirectCond,
        _ => BranchKind::DirectUncond,
    }
}
