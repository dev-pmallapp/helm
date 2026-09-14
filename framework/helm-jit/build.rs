//! Build script for helm-jit: compiles C stencil source files and extracts
//! stencil bytes + relocations into generated Rust source files.
//!
//! Only runs when the `backend-stencil` feature is enabled.

#[cfg(feature = "backend-stencil")]
#[allow(
    clippy::doc_markdown,
    clippy::cast_possible_truncation,
    clippy::manual_let_else,
    clippy::uninlined_format_args
)]
mod stencil_build {
    use object::{
        Object, ObjectSection, ObjectSymbol, RelocationFlags, RelocationTarget, SymbolKind,
    };
    use std::collections::{BTreeMap, HashMap};
    use std::fmt::Write as FmtWrite;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// A relocation found in the .text section referencing a HOLE_* symbol.
    struct HoleReloc {
        /// Byte offset within the function's code.
        offset: u32,
        /// The HOLE_* symbol name (e.g. "HOLE_RD_OFF").
        symbol_name: String,
        /// Reloc shape — used to pick `RelocKind::{Abs32,PcRel32,Abs64}`.
        kind: RelocKindCode,
    }

    /// Compact tag for the reloc shape extracted from the ELF.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RelocKindCode {
        /// R_X86_64_32S — sign-extended at the instruction.
        Abs32,
        /// R_X86_64_32 — zero-extended at the instruction. Distinct from
        /// `Abs32`: the two impose different range limits on a patched value,
        /// and collapsing them truncated wide immediates (issue #678).
        Abs32U,
        PcRel32,
        Abs64,
    }

    /// Extracted stencil from an object file.
    struct ExtractedStencil {
        /// Function name (e.g. "stencil_add_imm").
        name: String,
        /// Raw x86-64 bytes.
        bytes: Vec<u8>,
        /// Relocations referencing HOLE_* symbols.
        relocs: Vec<HoleReloc>,
    }

    /// x86-64 near return instruction (`ret`).
    ///
    /// The stencil extractor reasons about raw machine-code bytes from the
    /// host object file, so this stays ISA-specific by design.
    const X86_RET_OPCODE: u8 = 0xC3;

    /// Map a HOLE_* symbol name to its Rust HoleKind representation.
    fn hole_kind_rust(name: &str) -> Option<String> {
        Some(match name {
            "HOLE_RD_OFF" => "HoleKind::RegOffset(RegField::Rd)".to_string(),
            "HOLE_RN_OFF" => "HoleKind::RegOffset(RegField::Rn)".to_string(),
            "HOLE_RM_OFF" => "HoleKind::RegOffset(RegField::Rm)".to_string(),
            "HOLE_RA_OFF" => "HoleKind::RegOffset(RegField::Ra)".to_string(),
            "HOLE_RT_OFF" => "HoleKind::RegOffset(RegField::Rt)".to_string(),
            "HOLE_RT2_OFF" => "HoleKind::RegOffset(RegField::Rt2)".to_string(),
            "HOLE_IMM" => "HoleKind::ImmZext".to_string(),
            "HOLE_SIMM" => "HoleKind::Simm".to_string(),
            "HOLE_SHAMT" => "HoleKind::Shamt".to_string(),
            "HOLE_TARGET" => "HoleKind::BranchTarget".to_string(),
            "HOLE_NEXT_PC" => "HoleKind::NextPc".to_string(),
            "HOLE_MEM_READ" => "HoleKind::Helper(HelperFn::MemRead)".to_string(),
            "HOLE_MEM_WRITE" => "HoleKind::Helper(HelperFn::MemWrite)".to_string(),
            _ => return None,
        })
    }

    /// Whether a stencil is a pure leaf function (no push/call/jmp to helpers).
    /// Detected by checking if first byte is NOT push (0x53=push rbx, 0x41=REX prefix for push r1x)
    /// and the function contains no `call` (0xFF with modrm) or `jmp *reg` instructions.
    fn is_leaf(bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        // Non-leaf indicators: push rbx (0x53), push r12-r15 (0x41 0x54-0x57)
        if bytes[0] == 0x53 {
            return false;
        }
        if bytes.len() >= 2 && bytes[0] == 0x41 && (0x54..=0x57).contains(&bytes[1]) {
            return false;
        }
        // Also check for indirect jmp *rax (0xFF 0xE0) which stores use for tail-call
        for i in 0..bytes.len().saturating_sub(1) {
            if bytes[i] == 0xFF && bytes[i + 1] == 0xE0 {
                return false; // jmp *rax (tail call)
            }
        }
        true
    }

    /// Whether a leaf stencil can be safely inlined into a chained block body.
    ///
    /// The current block compiler only knows how to strip a single trailing
    /// `ret`. If the generated object contains an earlier `ret`, control can
    /// return before the shared PC-advance epilogue runs, so the stencil must
    /// be wrapped by the trampoline path instead of being concatenated inline.
    fn can_inline_leaf_body(bytes: &[u8]) -> bool {
        matches!(bytes.last(), Some(&X86_RET_OPCODE))
            && bytes[..bytes.len().saturating_sub(1)]
                .iter()
                .all(|byte| *byte != X86_RET_OPCODE)
    }

    /// Whether a stencil function is a terminator (returns exit code).
    fn is_terminator(name: &str) -> bool {
        let terminators = [
            "stencil_b",
            "stencil_bl",
            "stencil_br",
            "stencil_blr",
            "stencil_ret",
            "stencil_cbz",
            "stencil_cbnz",
            "stencil_bcond",
            "stencil_tbz",
            "stencil_tbnz",
            "stencil_svc",
            "stencil_rv_beq",
            "stencil_rv_bne",
            "stencil_rv_blt",
            "stencil_rv_bge",
            "stencil_rv_bltu",
            "stencil_rv_bgeu",
            "stencil_rv_jal",
            "stencil_rv_jalr",
            "stencil_rv_ecall",
        ];
        terminators.contains(&name)
    }

    /// Whether a stencil reports a memory fault through its return value.
    ///
    /// These templates return `MEM_OK`/`MEM_FAULT` (see `stencil_gen/common.h`)
    /// instead of `void`, and the block compiler wraps them in a trampoline
    /// that turns a non-zero return into an `EXIT_EXCEPTION` block exit
    /// carrying the faulting instruction's PC (issue #698).
    ///
    /// The list is explicit rather than inferred: reading rax from a template
    /// that does not set it would invent faults out of leftover register
    /// contents.
    fn can_fault(name: &str) -> bool {
        let faulting = [
            // AArch64 scaled/unscaled loads and stores
            "stencil_ldr64",
            "stencil_ldr32",
            "stencil_ldr16",
            "stencil_ldr8",
            "stencil_ldrsw",
            "stencil_ldrsh",
            "stencil_ldrsb",
            "stencil_str64",
            "stencil_str32",
            "stencil_str16",
            "stencil_str8",
            "stencil_ldur64",
            "stencil_ldur32",
            "stencil_stur64",
            "stencil_stur32",
            // AArch64 load/store pair
            "stencil_ldp64",
            "stencil_ldp32",
            "stencil_ldpsw",
            "stencil_stp64",
            "stencil_stp32",
            // RISC-V64 loads and stores
            "stencil_rv_lb",
            "stencil_rv_lh",
            "stencil_rv_lw",
            "stencil_rv_ld",
            "stencil_rv_lbu",
            "stencil_rv_lhu",
            "stencil_rv_lwu",
            "stencil_rv_sb",
            "stencil_rv_sh",
            "stencil_rv_sw",
            "stencil_rv_sd",
        ];
        faulting.contains(&name)
    }

    /// Compile a C file to an object file using the cc crate's compiler detection
    /// but with manual invocation for full control over output location.
    fn compile_c_manual(src: &Path, out_dir: &Path) -> PathBuf {
        let stem = src.file_stem().unwrap().to_str().unwrap();
        let obj_path = out_dir.join(format!("{stem}.o"));
        let include_dir = src.parent().unwrap();

        let status = std::process::Command::new("cc")
            .arg("-c")
            .arg("-O2")
            .arg("-fno-pic")
            .arg("-fno-PIC")
            .arg("-fomit-frame-pointer")
            .arg("-fno-stack-protector")
            .arg("-fno-asynchronous-unwind-tables")
            .arg("-fno-exceptions")
            .arg("-fno-jump-tables")
            .arg(format!("-I{}", include_dir.display()))
            .arg("-o")
            .arg(&obj_path)
            .arg(src)
            .status()
            .expect("failed to invoke C compiler");

        assert!(status.success(), "C compiler failed for {}", src.display());

        obj_path
    }

    /// Extract stencils from an ELF object file.
    fn extract_stencils(obj_path: &Path) -> Vec<ExtractedStencil> {
        let data = fs::read(obj_path).expect("failed to read object file");
        let obj = object::File::parse(&*data).expect("failed to parse object file");

        // Build a map from symbol index (as usize) to symbol name for HOLE_* symbols.
        let mut hole_symbols: HashMap<usize, String> = HashMap::new();
        for sym in obj.symbols() {
            let name = match sym.name() {
                Ok(n) => n,
                Err(_) => continue,
            };
            if name.starts_with("HOLE_") {
                hole_symbols.insert(sym.index().0, name.to_string());
            }
        }

        // Build a map from symbol name to (section_index, offset, size) for functions.
        let mut functions: BTreeMap<String, (object::SectionIndex, u64, u64)> = BTreeMap::new();
        for sym in obj.symbols() {
            if sym.kind() != SymbolKind::Text {
                continue;
            }
            let name = match sym.name() {
                Ok(n) if n.starts_with("stencil_") => n.to_string(),
                _ => continue,
            };
            if let Some(section_idx) = sym.section_index() {
                functions.insert(name, (section_idx, sym.address(), sym.size()));
            }
        }

        // Get .text section data and relocations.
        let text_section = obj
            .section_by_name(".text")
            .expect("no .text section in object file");
        let text_data = text_section.data().expect("failed to read .text data");
        let text_addr = text_section.address();

        // Collect relocations by offset. Store (sym_idx, addend, kind).
        // R_X86_64_64    (type 1)  — absolute 64-bit (movabs reg, imm64).
        // R_X86_64_PC32  (type 2)  — PC-relative 32-bit.
        // R_X86_64_PLT32 (type 4)  — PC-relative 32-bit (call rel32).
        // R_X86_64_32    (type 10) — absolute 32-bit unsigned.
        // R_X86_64_32S   (type 11) — absolute 32-bit signed.
        let mut relocs_by_offset:
            BTreeMap<u64, (object::SymbolIndex, i64, RelocKindCode)> = BTreeMap::new();
        for (offset, reloc) in text_section.relocations() {
            if let RelocationTarget::Symbol(sym_idx) = reloc.target() {
                let kind = match reloc.flags() {
                    RelocationFlags::Elf { r_type } => match r_type {
                        1 => RelocKindCode::Abs64,
                        2 | 4 => RelocKindCode::PcRel32,
                        10 => RelocKindCode::Abs32U,
                        _ => RelocKindCode::Abs32,
                    },
                    _ => RelocKindCode::Abs32,
                };
                relocs_by_offset.insert(offset, (sym_idx, reloc.addend(), kind));
            }
        }

        // Extract each function.
        let mut stencils = Vec::new();
        for (name, (_, sym_addr, sym_size)) in &functions {
            let func_offset = (*sym_addr - text_addr) as usize;
            let func_size = *sym_size as usize;

            if func_size == 0 || func_offset + func_size > text_data.len() {
                continue;
            }

            let bytes = text_data[func_offset..func_offset + func_size].to_vec();

            // Find relocations within this function's range.
            let mut func_relocs = Vec::new();
            for (&offset, &(sym_idx, _addend, kind)) in &relocs_by_offset {
                if offset >= *sym_addr && offset < sym_addr + sym_size {
                    if let Some(hole_name) = hole_symbols.get(&sym_idx.0) {
                        func_relocs.push(HoleReloc {
                            offset: (offset - sym_addr) as u32,
                            symbol_name: hole_name.clone(),
                            kind,
                        });
                    }
                }
            }

            stencils.push(ExtractedStencil {
                name: name.clone(),
                bytes,
                relocs: func_relocs,
            });
        }

        stencils
    }

    /// Generate a Rust source file from extracted stencils.
    fn generate_rust(stencils: &[ExtractedStencil], prefix: &str) -> String {
        let mut out = String::new();
        // NOTE: No `use` statements here — the host file (data/aarch64.rs or
        // data/riscv64.rs) provides all necessary imports before `include!()`.
        writeln!(
            out,
            "// Auto-generated stencil data for {prefix}. DO NOT EDIT."
        )
        .unwrap();
        writeln!(out, "// Generated by build.rs from stencil_gen/{prefix}.c").unwrap();
        writeln!(out).unwrap();

        for s in stencils {
            let upper = s.name.to_uppercase();

            // Emit bytes array.
            write!(out, "static BYTES_{upper}: [u8; {}] = [", s.bytes.len()).unwrap();
            for (i, b) in s.bytes.iter().enumerate() {
                if i % 16 == 0 {
                    write!(out, "\n    ").unwrap();
                }
                write!(out, "0x{b:02x}, ").unwrap();
            }
            writeln!(out, "\n];").unwrap();
            writeln!(out).unwrap();

            // Emit relocs array.
            writeln!(
                out,
                "static RELOCS_{upper}: [StencilReloc; {}] = [",
                s.relocs.len()
            )
            .unwrap();
            for r in &s.relocs {
                if let Some(kind) = hole_kind_rust(&r.symbol_name) {
                    let reloc_kind = match r.kind {
                        RelocKindCode::Abs32 => "RelocKind::Abs32",
                        RelocKindCode::Abs32U => "RelocKind::Abs32U",
                        RelocKindCode::PcRel32 => "RelocKind::PcRel32",
                        RelocKindCode::Abs64 => "RelocKind::Abs64",
                    };
                    writeln!(
                        out,
                        "    StencilReloc {{ byte_offset: {}, hole: {kind}, kind: {reloc_kind} }},",
                        r.offset
                    )
                    .unwrap();
                }
            }
            writeln!(out, "];").unwrap();
            writeln!(out).unwrap();

            // Emit Stencil struct.
            // Non-terminators: strip trailing x86-64 `ret` so stencils chain
            // without premature return. The block compiler appends its own
            // epilogue (PC update + mov rax,0 + ret) after the last stencil.
            let is_term = is_terminator(&s.name);
            let faults = can_fault(&s.name);
            let detected_leaf = is_leaf(&s.bytes);
            // A fault-reporting stencil must go through the call trampoline:
            // that is where the return-value check and the EXIT_EXCEPTION exit
            // live. Inlining it into a chained body would drop the check and
            // let the block run on past the fault (issue #698), so never trust
            // the leaf heuristic for those.
            let leaf = !faults
                && if is_term {
                    detected_leaf
                } else {
                    detected_leaf && can_inline_leaf_body(&s.bytes)
                };
            // Leaf non-terminators: strip trailing ret so they can chain.
            let body_len = if leaf && !is_term {
                s.bytes.len() - 1
            } else {
                s.bytes.len()
            };
            writeln!(out, "pub static {upper}: Stencil = Stencil {{").unwrap();
            writeln!(out, "    bytes: &BYTES_{upper},").unwrap();
            writeln!(out, "    body_len: {body_len},").unwrap();
            writeln!(out, "    relocs: &RELOCS_{upper},").unwrap();
            writeln!(out, "    is_terminator: {is_term},").unwrap();
            writeln!(out, "    is_leaf: {leaf},").unwrap();
            writeln!(out, "    can_fault: {faults},").unwrap();
            writeln!(out, "}};").unwrap();
            writeln!(out).unwrap();
        }

        out
    }

    pub fn run() {
        let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());

        let stencil_dir = manifest_dir.join("stencil_gen");
        let a64_src = stencil_dir.join("aarch64.c");
        let rv64_src = stencil_dir.join("riscv64.c");

        // Rerun if C sources change.
        println!("cargo:rerun-if-changed=stencil_gen/aarch64.c");
        println!("cargo:rerun-if-changed=stencil_gen/riscv64.c");
        println!("cargo:rerun-if-changed=stencil_gen/common.h");

        // Compile C files.
        let a64_obj = compile_c_manual(&a64_src, &out_dir);
        let rv64_obj = compile_c_manual(&rv64_src, &out_dir);

        // Extract stencils.
        let a64_stencils = extract_stencils(&a64_obj);
        let rv64_stencils = extract_stencils(&rv64_obj);

        // Generate Rust source files.
        let a64_rust = generate_rust(&a64_stencils, "aarch64");
        let rv64_rust = generate_rust(&rv64_stencils, "riscv64");

        let gen_a64_path = out_dir.join("generated_a64.rs");
        let gen_rv64_path = out_dir.join("generated_rv64.rs");

        fs::write(&gen_a64_path, a64_rust).expect("failed to write generated_a64.rs");
        fs::write(&gen_rv64_path, rv64_rust).expect("failed to write generated_rv64.rs");
    }
}

fn main() {
    #[cfg(feature = "backend-stencil")]
    stencil_build::run();
}
