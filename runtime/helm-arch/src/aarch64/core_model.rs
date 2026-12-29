//! ARM core model table — maps core name to ID registers and feature bits.
//!
//! Usage:
//! ```no_run
//! use helm_arch::{Aarch64ArchState, ArmCoreModel};
//!
//! let models = ArmCoreModel::list_models();
//! let model = ArmCoreModel::from_name("cortex-a55").unwrap_or_default();
//! let mut arch_state = Aarch64ArchState::new();
//! model.apply(&mut arch_state);
//! ```

use super::arch_state::Aarch64ArchState;
use super::pauth::PacAlgorithm;

/// ID_AA64ISAR0_EL1 baseline for every model: advertise only what the
/// interpreter executes. Beyond the per-model DP field (see
/// [`ArmCoreModel::has_dotprod`]) that is CRC32 (field 1) and nothing else: AES, PMULL, SHA1/2/3,
/// SM3/4 and RDM all fault as illegal instructions, and a feature the guest
/// believes in but cannot run crashes it (issue #43). Atomic stays 0 on
/// purpose: Linux ignores the present value 1, and reporting 2 would change
/// which code Linux runs, which is a separate decision.
pub const ID_AA64ISAR0_ADVERTISED: u64 = 0x0000_0000_0001_0000;

const ID_AA64ISAR0_DP_SHIFT: u64 = 44;
const ID_AA64PFR0_GIC_SHIFT: u64 = 24;
const ID_AA64PFR0_GIC_MASK: u64 = 0xF << ID_AA64PFR0_GIC_SHIFT;
const ID_AA64PFR0_DIT_SHIFT: u64 = 48;
const ID_AA64PFR0_DIT_MASK: u64 = 0xF << ID_AA64PFR0_DIT_SHIFT;
const ID_AA64ISAR1_FCMA_SHIFT: u64 = 16;
const ID_AA64PFR0_EL2_EL3_MASK: u64 = 0xFF00;

// Pointer-authentication ID fields: ID_AA64ISAR1_EL1 APA/API/GPA/GPI and
// ID_AA64ISAR2_EL1 APA3/GPA3. Issue #296.
const ID_AA64ISAR1_APA_SHIFT: u64 = 4;
const ID_AA64ISAR1_API_SHIFT: u64 = 8;
const ID_AA64ISAR1_GPA_SHIFT: u64 = 24;
const ID_AA64ISAR1_GPI_SHIFT: u64 = 28;
const ID_AA64ISAR2_GPA3_SHIFT: u64 = 8;
const ID_AA64ISAR2_APA3_SHIFT: u64 = 12;
const ID_AA64ISAR1_PAUTH_MASK: u64 = (0xF << ID_AA64ISAR1_APA_SHIFT)
    | (0xF << ID_AA64ISAR1_API_SHIFT)
    | (0xF << ID_AA64ISAR1_GPA_SHIFT)
    | (0xF << ID_AA64ISAR1_GPI_SHIFT);
const ID_AA64ISAR2_PAUTH_MASK: u64 =
    (0xF << ID_AA64ISAR2_APA3_SHIFT) | (0xF << ID_AA64ISAR2_GPA3_SHIFT);

/// Whether `version` may advertise `alg`: QARMA3 (FEAT_PACQARMA3) is
/// selectable wherever pointer authentication is advertised, from Armv8.3.
pub fn check_pauth_algorithm(version: ArmArchVersion, alg: PacAlgorithm) -> Result<(), String> {
    if alg == PacAlgorithm::Qarma3 && version.v8_level() < 3 {
        return Err(format!(
            "QARMA3 pointer authentication needs Armv8.3 or later, not {version}"
        ));
    }
    Ok(())
}

/// The pointer-authentication ID fields an Armv`version` core with `alg`
/// advertises, as (ID_AA64ISAR1_EL1 bits, ID_AA64ISAR2_EL1 bits):
/// nothing before v8.3 (FEAT_PAuth), FEAT_PAuth (level 1) from v8.3, and
/// FEAT_PAuth2 + FEAT_FPAC + FEAT_FPACCOMBINE (level 5) from v8.6, where
/// PAuth2 becomes mandatory. Generic authentication is advertised with the same algorithm.
/// Only the architected algorithms are offered.
pub fn pauth_id_fields(version: ArmArchVersion, alg: PacAlgorithm) -> (u64, u64) {
    let v8 = version.v8_level();
    if v8 < 3 {
        return (0, 0);
    }
    let level = if v8 >= 6 { 5 } else { 1 };
    match alg {
        PacAlgorithm::Qarma5 => (
            (level << ID_AA64ISAR1_APA_SHIFT) | (1 << ID_AA64ISAR1_GPA_SHIFT),
            0,
        ),
        PacAlgorithm::Qarma3 => (
            0,
            (level << ID_AA64ISAR2_APA3_SHIFT) | (1 << ID_AA64ISAR2_GPA3_SHIFT),
        ),
    }
}

/// An Arm A-profile architecture version, v8.0 to v9.5.
///
/// The variants are listed in name order, but Armv9.x includes Armv8.(x+5):
/// v9.0 has the v8.5 features, v9.1 the v8.6 ones, and so on. Compare
/// versions by feature level with [`ArmArchVersion::v8_level`], never by
/// variant order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArmArchVersion {
    V8_0,
    V8_1,
    V8_2,
    V8_3,
    V8_4,
    V8_5,
    V8_6,
    V8_7,
    V8_8,
    V8_9,
    V9_0,
    V9_1,
    V9_2,
    V9_3,
    V9_4,
    V9_5,
}

impl ArmArchVersion {
    /// Every version, in name order.
    pub const ALL: [Self; 16] = [
        Self::V8_0,
        Self::V8_1,
        Self::V8_2,
        Self::V8_3,
        Self::V8_4,
        Self::V8_5,
        Self::V8_6,
        Self::V8_7,
        Self::V8_8,
        Self::V8_9,
        Self::V9_0,
        Self::V9_1,
        Self::V9_2,
        Self::V9_3,
        Self::V9_4,
        Self::V9_5,
    ];

    /// The canonical name: `"v8.3"`, `"v9.0"`.
    pub fn name(self) -> &'static str {
        [
            "v8.0", "v8.1", "v8.2", "v8.3", "v8.4", "v8.5", "v8.6", "v8.7", "v8.8", "v8.9", "v9.0",
            "v9.1", "v9.2", "v9.3", "v9.4", "v9.5",
        ][self as usize]
    }

    /// Parse `"v8.3"`, `"8.3"`, `"armv8.3"` or `"armv8.3-a"` (case-insensitive).
    pub fn from_name(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        let s = s.strip_suffix("-a").unwrap_or(&s);
        let s = s
            .strip_prefix("armv")
            .or_else(|| s.strip_prefix('v'))
            .unwrap_or(s);
        Self::ALL.into_iter().find(|v| &v.name()[1..] == s)
    }

    /// The Armv8 feature level this version includes: v8.n is n, v9.n is n + 5.
    pub fn v8_level(self) -> u8 {
        let i = self as u8;
        if i >= Self::V9_0 as u8 {
            i - Self::V9_0 as u8 + 5
        } else {
            i
        }
    }
}

impl std::fmt::Display for ArmArchVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Known ARM core models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArmCoreModel {
    /// Generic ARMv8.0 baseline.
    #[default]
    Generic,
    /// Cortex-A53 — ARMv8.0 in-order.
    CortexA53,
    /// Cortex-A55 — ARMv8.2+LRCPC+DotProd.
    CortexA55,
    /// Cortex-A73 — ARMv8.0+CRC32+Atomics.
    CortexA73,
    /// Neoverse N1 — ARMv8.2.
    NeoverseN1,
    /// Cortex-A78 — ARMv8.2.
    CortexA78,
    /// Cortex-X1 — ARMv8.2, high-performance.
    CortexX1,
    /// Cortex-A510 — ARMv9.0 (treated as v8.5 for simulation).
    CortexA510,
    /// Cortex-A710 — ARMv9.0 (treated as v8.5 for simulation).
    CortexA710,
    /// Neoverse V1 — ARMv8.4, pointer authentication (issue #301).
    NeoverseV1,
    /// Neoverse N2 — ARMv9.0, pointer authentication (issue #301).
    NeoverseN2,
    /// Cortex-A76 — ARMv8.2 (issue #301).
    CortexA76,
    /// Cortex-A720 — ARMv9.2, pointer authentication level 5 (issue #301).
    CortexA720,
}

impl ArmCoreModel {
    /// Parse a core model name (case-insensitive).
    ///
    /// Accepts names like `"cortex-a55"`, `"neoverse-n1"`, `"generic"`, etc.
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "generic" | "arm" => Some(Self::Generic),
            "cortex-a53" | "cortexa53" | "a53" => Some(Self::CortexA53),
            "cortex-a55" | "cortexa55" | "a55" => Some(Self::CortexA55),
            "cortex-a73" | "cortexa73" | "a73" => Some(Self::CortexA73),
            "neoverse-n1" | "neoversen1" | "n1" => Some(Self::NeoverseN1),
            "cortex-a78" | "cortexa78" | "a78" => Some(Self::CortexA78),
            "cortex-x1" | "cortexx1" | "x1" => Some(Self::CortexX1),
            "cortex-a510" | "cortexa510" | "a510" => Some(Self::CortexA510),
            "cortex-a710" | "cortexa710" | "a710" => Some(Self::CortexA710),
            "neoverse-v1" | "neoversev1" | "v1" => Some(Self::NeoverseV1),
            "neoverse-n2" | "neoversen2" | "n2" => Some(Self::NeoverseN2),
            "cortex-a76" | "cortexa76" | "a76" => Some(Self::CortexA76),
            "cortex-a720" | "cortexa720" | "a720" => Some(Self::CortexA720),
            _ => None,
        }
    }

    /// Canonical CLI name for this model.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::CortexA53 => "cortex-a53",
            Self::CortexA55 => "cortex-a55",
            Self::CortexA73 => "cortex-a73",
            Self::NeoverseN1 => "neoverse-n1",
            Self::CortexA78 => "cortex-a78",
            Self::CortexX1 => "cortex-x1",
            Self::CortexA510 => "cortex-a510",
            Self::CortexA710 => "cortex-a710",
            Self::NeoverseV1 => "neoverse-v1",
            Self::NeoverseN2 => "neoverse-n2",
            Self::CortexA76 => "cortex-a76",
            Self::CortexA720 => "cortex-a720",
        }
    }

    /// Human-readable description.
    pub fn description(&self) -> &'static str {
        match self {
            Self::Generic => "ARMv8.0 baseline (generic)",
            Self::CortexA53 => "Cortex-A53 in-order (ARMv8.0)",
            Self::CortexA55 => "Cortex-A55 in-order (ARMv8.2)",
            Self::CortexA73 => "Cortex-A73 OoO (ARMv8.0)",
            Self::NeoverseN1 => "Neoverse N1 server-class OoO (ARMv8.2)",
            Self::CortexA78 => "Cortex-A78 OoO (ARMv8.2)",
            Self::CortexX1 => "Cortex-X1 high-perf OoO (ARMv8.2)",
            Self::CortexA510 => "Cortex-A510 in-order (ARMv9.0)",
            Self::CortexA710 => "Cortex-A710 OoO (ARMv9.0)",
            Self::NeoverseV1 => "Neoverse V1 server-class OoO (ARMv8.4, PAuth)",
            Self::NeoverseN2 => "Neoverse N2 server-class OoO (ARMv9.0, PAuth)",
            Self::CortexA76 => "Cortex-A76 OoO (ARMv8.2)",
            Self::CortexA720 => "Cortex-A720 OoO (ARMv9.2, PAuth2+FPAC+FPACCOMBINE)",
        }
    }

    /// All known models as `(name, description)` pairs, suitable for `--cpu help`.
    pub fn list_models() -> Vec<(&'static str, &'static str)> {
        [
            Self::Generic,
            Self::CortexA53,
            Self::CortexA55,
            Self::CortexA73,
            Self::NeoverseN1,
            Self::CortexA78,
            Self::CortexX1,
            Self::CortexA510,
            Self::CortexA710,
            Self::NeoverseV1,
            Self::NeoverseN2,
            Self::CortexA76,
            Self::CortexA720,
        ]
        .iter()
        .map(|m| (m.name(), m.description()))
        .collect()
    }

    /// The architecture version the model implements.
    pub fn arch_version(&self) -> ArmArchVersion {
        match self {
            Self::Generic | Self::CortexA53 | Self::CortexA73 => ArmArchVersion::V8_0,
            Self::CortexA55
            | Self::NeoverseN1
            | Self::CortexA78
            | Self::CortexX1
            | Self::CortexA76 => ArmArchVersion::V8_2,
            Self::NeoverseV1 => ArmArchVersion::V8_4,
            Self::CortexA510 | Self::CortexA710 | Self::NeoverseN2 => ArmArchVersion::V9_0,
            Self::CortexA720 => ArmArchVersion::V9_2,
        }
    }

    /// Whether the model advertises FEAT_DotProd (ID_AA64ISAR0_EL1.DP) at
    /// `version`: mandatory from Armv8.4, and implemented by these Armv8.2
    /// cores according to their TRMs (#322).
    fn has_dotprod(&self, version: ArmArchVersion) -> bool {
        version.v8_level() >= 4
            || version.v8_level() >= 2
                && matches!(
                    self,
                    Self::CortexA55
                        | Self::CortexA76
                        | Self::NeoverseN1
                        | Self::CortexA78
                        | Self::CortexX1
                )
    }

    /// Apply the model's ID registers as [`apply`](Self::apply) does, but with
    /// the pointer-authentication fields of `version` and `alg`.
    pub fn apply_with(
        &self,
        a: &mut Aarch64ArchState,
        version: ArmArchVersion,
        alg: PacAlgorithm,
    ) -> Result<(), String> {
        check_pauth_algorithm(version, alg)?;
        self.apply_base(a);
        if self.has_dotprod(version) {
            a.id_aa64isar0_el1 |= 1 << ID_AA64ISAR0_DP_SHIFT;
        }
        let (isar1, isar2) = pauth_id_fields(version, alg);
        a.id_aa64isar1_el1 = (a.id_aa64isar1_el1 & !ID_AA64ISAR1_PAUTH_MASK) | isar1;
        a.id_aa64isar2_el1 = (a.id_aa64isar2_el1 & !ID_AA64ISAR2_PAUTH_MASK) | isar2;
        // FEAT_FCMA is mandatory from Armv8.3 with FP/AdvSIMD (#320):
        // ISAR1.FCMA, bits [19:16].
        a.id_aa64isar1_el1 &= !(0xF << ID_AA64ISAR1_FCMA_SHIFT);
        if version.v8_level() >= 3 {
            a.id_aa64isar1_el1 |= 1 << ID_AA64ISAR1_FCMA_SHIFT;
        }
        // FEAT_DIT is mandatory from Armv8.4 (#315): PFR0.DIT, bits [51:48].
        a.id_aa64pfr0_el1 &= !ID_AA64PFR0_DIT_MASK;
        if version.v8_level() >= 4 {
            a.id_aa64pfr0_el1 |= 1 << ID_AA64PFR0_DIT_SHIFT;
        }
        Ok(())
    }

    /// Apply this core model's ID registers to `arch_state`, at the model's
    /// own architecture version with QARMA5 pointer authentication if that
    /// version has it.
    ///
    /// Sets MIDR_EL1, ID_AA64ISAR0/1/2_EL1, ID_AA64PFR0/1_EL1, ID_AA64MMFR0_EL1.
    pub fn apply(&self, a: &mut Aarch64ArchState) {
        self.apply_with(a, self.arch_version(), PacAlgorithm::Qarma5)
            .expect("a model's own version supports QARMA5");
    }

    /// Everything but the pointer-authentication fields.
    fn apply_base(&self, a: &mut Aarch64ArchState) {
        let existing_gic = a.id_aa64pfr0_el1 & ID_AA64PFR0_GIC_MASK;
        let existing_el2_el3 = a.id_aa64pfr0_el1 & ID_AA64PFR0_EL2_EL3_MASK;
        match self {
            Self::Generic => {
                // ARMv8.0 baseline — non-ARM implementer to avoid Spectre MIDR matching
                a.midr_el1 = 0x480F_D034; // implementer=0x48 ('H'), part=A53
                a.id_aa64isar0_el1 = ID_AA64ISAR0_ADVERTISED;
                a.id_aa64isar1_el1 = 0x0000_0000_0000_0000;
                // EL0=AArch64, EL1=AArch64, FP+AdvSIMD=present, GIC=1
                a.id_aa64pfr0_el1 = 0x0000_0000_0100_0011;
                a.id_aa64pfr1_el1 = 0;
                // PARange=5 (48-bit PA) so Linux 48-bit VA kernels work
                a.id_aa64mmfr0_el1 = 0x0000_0000_0F00_1025;
            }
            Self::CortexA53 => {
                // Cortex-A53 feature set (ARMv8.0) — non-ARM implementer
                a.midr_el1 = 0x480F_D034;
                a.id_aa64isar0_el1 = ID_AA64ISAR0_ADVERTISED;
                a.id_aa64isar1_el1 = 0x0000_0000_0000_0000;
                // EL0=AArch64, EL1=AArch64, FP+AdvSIMD=present, GIC=1
                a.id_aa64pfr0_el1 = 0x0000_0000_0100_0011;
                a.id_aa64pfr1_el1 = 0;
                // PARange=5 (48-bit PA) so Linux 48-bit VA kernels work
                a.id_aa64mmfr0_el1 = 0x0000_0000_0F00_1025;
            }
            Self::CortexA55 => {
                // Cortex-A55 feature set (ARMv8.2 + LRCPC + DotProd) with a
                // non-ARM implementer so Linux doesn't match our MIDR against
                // its Spectre-BHB vulnerability table. The simulator has no
                // speculative execution and cannot suffer BHB attacks.
                a.midr_el1 = 0x4810_D050; // implementer=0x48 ('H'), part=A55
                a.id_aa64isar0_el1 = ID_AA64ISAR0_ADVERTISED;
                // DPB=1 (DC CVAP is a no-op). JSCVT stays clear (issue #321);
                // FCMA is set by `apply_with` from Armv8.3.
                a.id_aa64isar1_el1 = 0x0000_0000_0000_0001;
                // EL0=AArch64, EL1=AArch64, EL2/EL3=not impl, FP+AdvSIMD=present, GIC=1 (GICv3 sysreg)
                a.id_aa64pfr0_el1 = 0x0000_0000_0100_0011;
                a.id_aa64pfr1_el1 = 0;
                // PARange=5 (48-bit PA), TGran4=0
                a.id_aa64mmfr0_el1 = 0x0000_0000_0F00_1025;
            }
            Self::CortexA73 => {
                // Cortex-A73 r0p2 — ARMv8.0 + CRC32 + Atomics
                a.midr_el1 = 0x4800_D092; // non-ARM implementer
                a.id_aa64isar0_el1 = ID_AA64ISAR0_ADVERTISED;
                a.id_aa64isar1_el1 = 0x0000_0000_0000_0000;
                // EL0=AArch64, EL1=AArch64, EL2/EL3=not impl, FP+AdvSIMD=present, GIC=1 (GICv3 sysreg)
                a.id_aa64pfr0_el1 = 0x0000_0000_0100_0011;
                a.id_aa64pfr1_el1 = 0;
                a.id_aa64mmfr0_el1 = 0x0000_0000_0F00_1024;
            }
            Self::NeoverseN1 | Self::CortexA78 | Self::CortexX1 => {
                // ARMv8.2
                let midr = match self {
                    Self::NeoverseN1 => 0x4800_D0C1, // non-ARM implementer
                    Self::CortexA78 => 0x4800_D410,
                    Self::CortexX1 => 0x4800_D440,
                    _ => unreachable!(),
                };
                a.midr_el1 = midr;
                a.id_aa64isar0_el1 = ID_AA64ISAR0_ADVERTISED;
                // DPB=2 (DC CVAP/CVADP are no-ops); JSCVT/FCMA, see A55.
                a.id_aa64isar1_el1 = 0x0000_0000_0000_0002;
                // EL0=AArch64, EL1=AArch64, EL2/EL3=not impl, FP+AdvSIMD=present, GIC=1 (GICv3 sysreg)
                a.id_aa64pfr0_el1 = 0x0000_0000_0100_0011;
                // BT=0: BTI executes as a NOP, no BTYPE/GP/BT0/BT1 (#360, #386). SSBS=1
                a.id_aa64pfr1_el1 = 0x0000_0000_0000_0010;
                // PARange=5, ASIDBits=2, BigEnd=0, TGran16=0, TGran64=0xF (the stage-1 walker is 4KB-only; #359), TGran4=0
                a.id_aa64mmfr0_el1 = 0x0000_0000_0F00_1025;
            }
            Self::CortexA510 | Self::CortexA710 => {
                // ARMv9.0 — simulated as ARMv8.5 feature set
                let midr = match self {
                    Self::CortexA510 => 0x4800_D460, // non-ARM implementer
                    Self::CortexA710 => 0x4800_D470,
                    _ => unreachable!(),
                };
                a.midr_el1 = midr;
                a.id_aa64isar0_el1 = ID_AA64ISAR0_ADVERTISED;
                a.id_aa64isar1_el1 = 0x0000_0000_0000_0002;
                // EL0=AArch64, EL1=AArch64, EL2/EL3=not impl, FP+AdvSIMD=present, GIC=1 (GICv3 sysreg)
                a.id_aa64pfr0_el1 = 0x0000_0000_0100_0011;
                // BT=0: BTI executes as a NOP (#360, #386). SSBS=1
                a.id_aa64pfr1_el1 = 0x0000_0000_0000_0010;
                a.id_aa64mmfr0_el1 = 0x0000_0000_0F00_1025;
            }
            Self::NeoverseV1 | Self::NeoverseN2 | Self::CortexA76 | Self::CortexA720 => {
                // Issue #301: the models added for a PAuth default (cortex-a76 is
                // v8.2 and advertises none). Non-ARM implementer so
                // Linux doesn't match the MIDR against its Spectre-BHB table.
                a.midr_el1 = match self {
                    Self::NeoverseV1 => 0x4800_D400,
                    Self::NeoverseN2 => 0x4800_D490,
                    Self::CortexA76 => 0x4800_D0B0,
                    Self::CortexA720 => 0x4800_D810,
                    _ => unreachable!(),
                };
                a.id_aa64isar0_el1 = ID_AA64ISAR0_ADVERTISED;
                // DPB=2; JSCVT/FCMA, see A55. The PAuth fields are
                // filled in by `apply_with` from the model's version.
                a.id_aa64isar1_el1 = 0x0000_0000_0000_0002;
                // EL0=AArch64, EL1=AArch64, EL2/EL3=not impl, FP+AdvSIMD=present, GIC=1 (GICv3 sysreg)
                a.id_aa64pfr0_el1 = 0x0000_0000_0100_0011;
                // BT=0: helm does not enforce BTI (#303, #386). SSBS=0 is
                // unchanged from before #361, which modelled PSTATE.SSBS; matching
                // these cores' TRM value belongs to story #300.
                a.id_aa64pfr1_el1 = 0;
                // PARange=5, ASIDBits=2, BigEnd=0, TGran16=0, TGran64=0xF (the stage-1 walker is 4KB-only; #359), TGran4=0
                a.id_aa64mmfr0_el1 = 0x0000_0000_0F00_1025;
            }
        }
        a.id_aa64pfr0_el1 = (a.id_aa64pfr0_el1
            & !(ID_AA64PFR0_GIC_MASK | ID_AA64PFR0_EL2_EL3_MASK))
            | existing_gic
            | existing_el2_el3;
        // CSV2=1, CSV3=1 (PFR0 bits [59:56] and [63:60]): this simulator has
        // no speculative execution, so Spectre-v2/v3 are impossible. CSV2=2
        // (FEAT_CSV2_2) would promise SCXTNUM_ELx, which are not modelled (#362).
        a.id_aa64pfr0_el1 = (a.id_aa64pfr0_el1 & !(0xFFu64 << 56)) | (1u64 << 56) | (1u64 << 60);
        // ECBHB=1 (MMFR1 bits [63:60]): advertise hardware BHB clearing so
        // the kernel skips the software BHB mitigation that patches exception
        // vectors with trampoline branches. Those trampolines compute offsets
        // relative to the real CPU's vector layout and produce incorrect
        // branches on our functional-only simulator.
        a.id_aa64mmfr1_el1 |= 1u64 << 60;
        a.id_aa64isar2_el1 = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nibble(val: u64, shift: u64) -> u64 {
        (val >> shift) & 0xF
    }

    #[test]
    fn apply_preserves_existing_gic_field() {
        let mut a = Aarch64ArchState::new();
        a.id_aa64pfr0_el1 = 1 << ID_AA64PFR0_GIC_SHIFT;

        ArmCoreModel::CortexA55.apply(&mut a);

        assert_eq!(nibble(a.id_aa64pfr0_el1, ID_AA64PFR0_GIC_SHIFT), 1);
    }

    #[test]
    fn apply_preserves_existing_el2_field() {
        let mut a = Aarch64ArchState::new();
        a.id_aa64pfr0_el1 = 1 << 8;

        ArmCoreModel::CortexA55.apply(&mut a);

        assert_eq!(nibble(a.id_aa64pfr0_el1, 8), 1);
    }

    // Issue #315: FEAT_DIT is mandatory from Armv8.4, but no model advertised
    // it, so guests never saw ID_AA64PFR0_EL1.DIT (bits [51:48]).
    #[test]
    fn dit_is_advertised_only_by_models_at_v8_4_or_later() {
        for (name, _) in ArmCoreModel::list_models() {
            let m = ArmCoreModel::from_name(name).unwrap();
            let mut a = Aarch64ArchState::new();
            m.apply(&mut a);
            let want = u64::from(m.arch_version().v8_level() >= 4);
            assert_eq!(
                nibble(a.id_aa64pfr0_el1, 48),
                want,
                "{}: PFR0.DIT at {}",
                m.name(),
                m.arch_version()
            );
        }
    }

    // Issue #322: every model shared one ISAR0 constant, so none advertised
    // FEAT_DotProd (DP, bits [47:44]), mandatory from Armv8.4 and implemented
    // by the v8.2 cores listed here according to their TRMs.
    #[test]
    fn dotprod_is_advertised_by_v8_4_models_and_the_v8_2_cores_that_have_it() {
        const V8_2_WITH_DOTPROD: [&str; 5] = [
            "cortex-a55",
            "cortex-a76",
            "neoverse-n1",
            "cortex-a78",
            "cortex-x1",
        ];
        for (name, _) in ArmCoreModel::list_models() {
            let m = ArmCoreModel::from_name(name).unwrap();
            let mut a = Aarch64ArchState::new();
            m.apply(&mut a);
            let want = m.arch_version().v8_level() >= 4 || V8_2_WITH_DOTPROD.contains(&name);
            assert_eq!(
                nibble(a.id_aa64isar0_el1, 44),
                u64::from(want),
                "{name}: ISAR0.DP"
            );
            // Setting DP leaves the other ISAR0 fields as they were.
            assert_eq!(
                a.id_aa64isar0_el1 & !(0xF << 44),
                ID_AA64ISAR0_ADVERTISED,
                "{name}: ISAR0"
            );
        }
    }

    // #322 review: the five Armv8.2 DotProd cores were matched by name
    // alone, so a version override below v8.2 still advertised DP even
    // though FEAT_DotProd does not exist before Armv8.2. The other version-
    // gated fields (PAuth, DIT) follow the override, and DP must too.
    #[test]
    fn dotprod_is_not_advertised_when_a_v8_2_core_is_forced_below_v8_2() {
        use crate::aarch64::pauth::PacAlgorithm;
        let a55 = ArmCoreModel::from_name("cortex-a55").unwrap();
        for (version, want) in [
            (ArmArchVersion::V8_0, 0),
            (ArmArchVersion::V8_1, 0),
            (ArmArchVersion::V8_2, 1),
        ] {
            let mut a = Aarch64ArchState::new();
            a55.apply_with(&mut a, version, PacAlgorithm::Qarma5)
                .expect("valid version");
            assert_eq!(
                nibble(a.id_aa64isar0_el1, 44),
                want,
                "cortex-a55 at {version}: DP"
            );
        }
    }

    // Issue #320: ISAR1.FCMA (bits [19:16]) was hard-cleared for every model
    // because FCADD/FCMLA faulted. FEAT_FCMA is mandatory from Armv8.3, so it
    // follows the applied version, override included. JSCVT (bits [15:12]) is
    // still unimplemented (#321) and stays clear.
    #[test]
    fn fcma_is_advertised_from_armv8_3_and_follows_a_version_override() {
        for (name, _) in ArmCoreModel::list_models() {
            let m = ArmCoreModel::from_name(name).unwrap();
            for v in ArmArchVersion::ALL {
                let mut a = Aarch64ArchState::new();
                m.apply_with(&mut a, v, PacAlgorithm::Qarma5)
                    .expect("valid version");
                assert_eq!(
                    nibble(a.id_aa64isar1_el1, 16),
                    u64::from(v.v8_level() >= 3),
                    "{name} at {v}: ISAR1.FCMA"
                );
                assert_eq!(
                    nibble(a.id_aa64isar1_el1, 12),
                    0,
                    "{name} at {v}: ISAR1.JSCVT"
                );
            }
        }
    }

    use crate::aarch64::pauth::PacAlgorithm;

    /// (APA, API, GPA, GPI) from ISAR1 and (APA3, GPA3) from ISAR2.
    fn pauth_fields(a: &Aarch64ArchState) -> (u64, u64, u64, u64, u64, u64) {
        (
            nibble(a.id_aa64isar1_el1, ID_AA64ISAR1_APA_SHIFT),
            nibble(a.id_aa64isar1_el1, ID_AA64ISAR1_API_SHIFT),
            nibble(a.id_aa64isar1_el1, ID_AA64ISAR1_GPA_SHIFT),
            nibble(a.id_aa64isar1_el1, ID_AA64ISAR1_GPI_SHIFT),
            nibble(a.id_aa64isar2_el1, 12),
            nibble(a.id_aa64isar2_el1, 8),
        )
    }

    fn applied(m: ArmCoreModel, v: ArmArchVersion, alg: PacAlgorithm) -> Aarch64ArchState {
        let mut a = Aarch64ArchState::new();
        m.apply_with(&mut a, v, alg).expect("valid version");
        a
    }

    /// Every model advertised an IMPLEMENTATION DEFINED PAuth (API=1, GPI=1),
    /// although FEAT_PAuth arrives with Armv8.3 and none of the v8.0/v8.2
    /// models has it. Issue #296.
    #[test]
    fn models_before_armv8_3_advertise_no_pointer_authentication() {
        for m in [
            ArmCoreModel::Generic,
            ArmCoreModel::CortexA53,
            ArmCoreModel::CortexA55,
            ArmCoreModel::CortexA73,
            ArmCoreModel::NeoverseN1,
            ArmCoreModel::CortexA78,
            ArmCoreModel::CortexX1,
        ] {
            let mut a = Aarch64ArchState::new();
            m.apply(&mut a);
            assert_eq!(pauth_fields(&a), (0, 0, 0, 0, 0, 0), "{}", m.name());
        }
        // The v8.2 cores keep their other ISAR1 fields (DPB).
        let mut a = Aarch64ArchState::new();
        ArmCoreModel::CortexA55.apply(&mut a);
        assert_eq!(a.id_aa64isar1_el1 & 0xF, 1);
    }

    #[test]
    fn armv8_3_advertises_qarma5_pauth_and_armv9_0_counts_as_armv8_5() {
        let a = applied(
            ArmCoreModel::CortexA55,
            ArmArchVersion::V8_3,
            PacAlgorithm::Qarma5,
        );
        assert_eq!(pauth_fields(&a), (1, 0, 1, 0, 0, 0));
        let mut a = Aarch64ArchState::new();
        ArmCoreModel::CortexA710.apply(&mut a); // its own v9.0
        assert_eq!(pauth_fields(&a), (1, 0, 1, 0, 0, 0));
    }

    // Issue #296: user decision recorded on #296 -- from Armv8.6 (and v9.1+)
    // a core advertises level 5 (FEAT_PAuth2 + FEAT_FPAC + FEAT_FPACCOMBINE),
    // not 4; v8.3..v8.5 (v9.0 included) stay at FEAT_PAuth (level 1).
    #[test]
    fn armv8_6_and_armv9_1_advertise_pauth2_fpac_and_fpaccombine() {
        for v in [
            ArmArchVersion::V8_6,
            ArmArchVersion::V9_1,
            ArmArchVersion::V9_5,
        ] {
            let a = applied(ArmCoreModel::Generic, v, PacAlgorithm::Qarma5);
            assert_eq!(pauth_fields(&a), (5, 0, 1, 0, 0, 0), "{v}");
        }
        for v in [ArmArchVersion::V8_5, ArmArchVersion::V9_0] {
            let a = applied(ArmCoreModel::Generic, v, PacAlgorithm::Qarma5);
            assert_eq!(pauth_fields(&a), (1, 0, 1, 0, 0, 0), "{v}");
        }
    }

    // Issue #296: user decision recorded on #296 -- QARMA3 is selectable
    // wherever PAuth is advertised, i.e. from Armv8.3.
    #[test]
    fn qarma3_moves_the_fields_to_isar2_and_is_allowed_from_armv8_3() {
        let a = applied(
            ArmCoreModel::Generic,
            ArmArchVersion::V8_3,
            PacAlgorithm::Qarma3,
        );
        assert_eq!(pauth_fields(&a), (0, 0, 0, 0, 1, 1));
        let a = applied(
            ArmCoreModel::Generic,
            ArmArchVersion::V8_6,
            PacAlgorithm::Qarma3,
        );
        assert_eq!(pauth_fields(&a), (0, 0, 0, 0, 5, 1));
        let a = applied(
            ArmCoreModel::Generic,
            ArmArchVersion::V9_2,
            PacAlgorithm::Qarma3,
        );
        assert_eq!(pauth_fields(&a), (0, 0, 0, 0, 5, 1));
        let mut a = Aarch64ArchState::new();
        assert!(ArmCoreModel::Generic
            .apply_with(&mut a, ArmArchVersion::V8_2, PacAlgorithm::Qarma3)
            .is_err());
    }

    #[test]
    fn a_lower_version_clears_what_a_higher_one_advertised() {
        let mut a = applied(
            ArmCoreModel::Generic,
            ArmArchVersion::V8_7,
            PacAlgorithm::Qarma3,
        );
        ArmCoreModel::Generic
            .apply_with(&mut a, ArmArchVersion::V8_2, PacAlgorithm::Qarma5)
            .unwrap();
        assert_eq!(pauth_fields(&a), (0, 0, 0, 0, 0, 0));
    }

    #[test]
    fn arch_version_names_parse_and_order_by_feature_level() {
        for v in ArmArchVersion::ALL {
            assert_eq!(ArmArchVersion::from_name(v.name()), Some(v));
        }
        assert_eq!(
            ArmArchVersion::from_name("armv8.3-a"),
            Some(ArmArchVersion::V8_3)
        );
        assert_eq!(ArmArchVersion::from_name("9.3"), Some(ArmArchVersion::V9_3));
        assert_eq!(ArmArchVersion::from_name("v8.10"), None);
        assert_eq!(ArmArchVersion::V9_0.v8_level(), 5);
        assert_eq!(ArmArchVersion::V9_3.v8_level(), 8);
        assert_eq!(ArmCoreModel::CortexA55.arch_version(), ArmArchVersion::V8_2);
        assert_eq!(
            ArmCoreModel::CortexA510.arch_version(),
            ArmArchVersion::V9_0
        );
    }

    // Issue #301: every model was Armv8.0, v8.2 or v9.0 with no PAuth after
    // #296, so the default core advertised no pointer authentication. These
    // four models fill the gap; each row is (name, version, MIDR, PAuth fields).
    fn new_models() -> [(
        &'static str,
        ArmArchVersion,
        u64,
        (u64, u64, u64, u64, u64, u64),
    ); 4] {
        [
            (
                "neoverse-v1",
                ArmArchVersion::V8_4,
                0x4800_D400,
                (1, 0, 1, 0, 0, 0),
            ),
            (
                "neoverse-n2",
                ArmArchVersion::V9_0,
                0x4800_D490,
                (1, 0, 1, 0, 0, 0),
            ),
            (
                "cortex-a76",
                ArmArchVersion::V8_2,
                0x4800_D0B0,
                (0, 0, 0, 0, 0, 0),
            ),
            (
                "cortex-a720",
                ArmArchVersion::V9_2,
                0x4800_D810,
                (5, 0, 1, 0, 0, 0),
            ),
        ]
    }

    fn new_model(name: &str) -> ArmCoreModel {
        ArmCoreModel::from_name(name).unwrap_or_else(|| panic!("{name} is not a model (#301)"))
    }

    #[test]
    fn the_new_core_models_parse_and_round_trip_their_names() {
        for (name, ..) in new_models() {
            assert_eq!(new_model(name).name(), name);
        }
    }

    #[test]
    fn the_new_core_models_are_listed_with_their_arm_version() {
        let list = ArmCoreModel::list_models();
        for (name, ..) in new_models() {
            let (_, desc) = list
                .iter()
                .find(|(n, _)| *n == name)
                .unwrap_or_else(|| panic!("{name} is not listed (#301)"));
            assert!(!desc.is_empty());
        }
    }

    #[test]
    fn the_new_core_models_have_their_arch_version_midr_and_pauth_level() {
        for (name, v, midr, pauth) in new_models() {
            let m = new_model(name);
            assert_eq!(m.arch_version(), v, "{name}");
            let mut a = Aarch64ArchState::new();
            m.apply(&mut a);
            assert_eq!(a.midr_el1, midr, "{name} MIDR");
            assert_eq!(pauth_fields(&a), pauth, "{name} PAuth");
            assert_eq!(nibble(a.id_aa64pfr1_el1, 0), 0, "{name} BT");
        }
    }

    #[test]
    fn neoverse_v1_is_an_armv8_4_core_with_qarma5_pauth() {
        let m = new_model("neoverse-v1");
        assert_eq!(m.arch_version(), ArmArchVersion::V8_4);
        let mut a = Aarch64ArchState::new();
        m.apply(&mut a);
        assert_eq!(pauth_fields(&a), (1, 0, 1, 0, 0, 0));
    }

    // Neighbour: adding models must not give the A55 a PAuth or a new MIDR.
    #[test]
    fn cortex_a55_still_advertises_no_pauth_and_keeps_its_midr() {
        let mut a = Aarch64ArchState::new();
        ArmCoreModel::CortexA55.apply(&mut a);
        assert_eq!(a.midr_el1, 0x4810_D050);
        assert_eq!(pauth_fields(&a), (0, 0, 0, 0, 0, 0));
    }
}
