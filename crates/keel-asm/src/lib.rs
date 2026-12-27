//! Native AArch64, Thumb and x86-64 assemblers.
//!
//! The root API targets AArch64; [`x86`] assembles Intel and AT&T source and
//! structured x86 programs, and also writes AArch64 ELF objects through the
//! shared ELF writer. [`thumb`] emits Arm ELF32 from a subset of unified Thumb syntax.
//!
//! AArch64 instruction bit layouts come from Arm's machine-readable specification.
//! Syntax, operand transformations, and object layout are implemented here.
//! DWARF 4 line tables, debug data, and ordinary call-frame directives are
//! supported, including Darwin exception personality/LSDA references.
//! Symbol-defined subsections support linker reordering and dead stripping.
//! Unsupported instructions/directives are errors.
mod dwarf_frame;
mod dwarf_line;
pub(crate) mod elf;
mod fxhash;
mod generated;
mod macho;
mod parser;
pub mod thumb;
mod unit;
pub mod x86;

use std::fmt;

/// LLVM/GNU assembler integer spellings; signs are handled by the caller.
fn integer_radix(digits: &str) -> (&str, u32) {
    if let Some(value) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        (value, 16)
    } else if let Some(value) = digits
        .strip_prefix("0b")
        .or_else(|| digits.strip_prefix("0B"))
    {
        (value, 2)
    } else if digits.len() > 1 && digits.starts_with('0') {
        (&digits[1..], 8)
    } else {
        (digits, 10)
    }
}

// Data directives accept either a signed value or the same-width unsigned bits.
fn fits_data_integer(value: i128, bits: u32) -> bool {
    (-(1i128 << (bits - 1))..1i128 << bits).contains(&value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ErrorKind {
    #[default]
    General,
    /// A directive handled by the optional textual preprocessor.
    PreprocessDirective,
}

/// An assembly diagnostic with a one-based source line (zero for object errors).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub line: usize,
    pub message: String,
    pub(crate) kind: ErrorKind,
}

impl Error {
    fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
            kind: ErrorKind::General,
        }
    }

    fn preprocess_directive(line: usize, directive: &str) -> Self {
        Self {
            line,
            message: format!("unsupported directive `{directive}`"),
            kind: ErrorKind::PreprocessDirective,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line != 0 {
            write!(f, "line {}: ", self.line)?;
        }
        f.write_str(&self.message)
    }
}
impl std::error::Error for Error {}

/// A defined text symbol or an undefined external symbol. Names are preserved, including Darwin's `_` prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    /// Offset within the defining section; `None` for undefined symbols.
    pub offset: Option<u64>,
    /// Zero is __TEXT,__text; subsequent indices address Assembly::sections.
    pub section: Option<usize>,
    pub global: bool,
    /// Mach-O linkage-unit visibility (N_PEXT); requires an external symbol.
    pub private_extern: bool,
    /// Mach-O N_WEAK_DEF: a definition that can be coalesced or overridden.
    pub weak_definition: bool,
    pub no_dead_strip: bool,
    /// Optional undefined external reference, N_WEAK_REF.
    pub weak_reference: bool,
    /// Mach-O N_WEAK_REF on a weak definition: the linker may hide it.
    pub weak_can_be_hidden: bool,
    /// Tentative common definition: byte size and power-of-two alignment.
    pub common: Option<(u64, u8)>,
}

/// Darwin arm64 instruction relocation types (Apple's arm64/reloc.h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RelocationKind {
    Unsigned = 0,
    Branch26 = 2,
    Page21 = 3,
    PageOff12 = 4,
    GotPage21 = 5,
    GotPageOff12 = 6,
    /// PC-relative 32-bit data pointer to a linker-created GOT slot.
    PointerToGot = 7,
    TlvpPage21 = 8,
    TlvpPageOff12 = 9,
}
impl RelocationKind {
    fn pc_relative(self) -> bool {
        matches!(
            self,
            Self::Branch26 | Self::Page21 | Self::GotPage21 | Self::TlvpPage21 | Self::PointerToGot
        )
    }
    fn accepts_addend(self) -> bool {
        matches!(self, Self::Branch26 | Self::Page21 | Self::PageOff12)
    }
}

/// A symbol reference to be resolved by the linker. Instruction addends use
/// ARM64_RELOC_ADDEND pairs; data addends are serialized into the data word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relocation {
    pub section: usize,
    /// Number of relocated bytes: 4 for instructions, 4/8 for data.
    pub size: u8,
    /// A data difference uses SUBTRACTOR(subtract_symbol) then UNSIGNED(symbol).
    pub subtract_symbol: Option<String>,
    pub offset: u32,
    pub symbol: String,
    pub kind: RelocationKind,
    pub addend: i64,
}

pub use keel_asm_ir::SectionKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SectionContents {
    Bytes(Vec<u8>),
    ZeroFill(u64),
}

/// An additional section. The text section remains in Assembly::text;
/// this vector has no duplicate copy of its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// Whether instruction statements contributed bytes (S_ATTR_SOME_INSTRUCTIONS).
    pub contains_instructions: bool,
    pub segment: String,
    pub name: String,
    pub alignment: u32,
    pub kind: SectionKind,
    pub contents: SectionContents,
}
impl Section {
    pub fn size(&self) -> u64 {
        match &self.contents {
            SectionContents::Bytes(bytes) => bytes.len() as u64,
            SectionContents::ZeroFill(size) => *size,
        }
    }
    pub fn data(&self) -> &[u8] {
        match &self.contents {
            SectionContents::Bytes(bytes) => bytes,
            SectionContents::ZeroFill(_) => &[],
        }
    }
}

/// Mach-O LC_BUILD_VERSION deployment target and SDK (packed xxxx.yy.zz).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildVersion {
    pub platform: u32,
    pub minimum: u32,
    pub sdk: u32,
}
impl Default for BuildVersion {
    fn default() -> Self {
        Self {
            platform: 1,
            minimum: 11 << 16,
            sdk: 0,
        }
    }
}

/// A Mach-O linker optimization hint referencing text instruction offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkerOptimizationHint {
    /// Section containing all referenced instructions (zero is __text).
    pub section: usize,
    pub kind: u8,
    pub offsets: [u64; 3],
}
impl LinkerOptimizationHint {
    fn argument_count(&self) -> Result<usize, Error> {
        match self.kind {
            1 | 2 | 7 | 8 => Ok(2),
            3..=6 => Ok(3),
            _ => Err(Error::new(0, "invalid linker optimization hint kind")),
        }
    }
}

/// Encoded text, extra data sections, and symbols before writing the object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assembly {
    pub build_version: BuildVersion,
    pub linker_optimization_hints: Vec<LinkerOptimizationHint>,
    /// Permit the Mach-O linker to reorder/dead-strip symbol-defined atoms.
    pub subsections_via_symbols: bool,
    pub text: Vec<u8>,
    /// Section alignment as a power of two (at least 2 for A64).
    pub text_alignment: u32,
    pub symbols: Vec<Symbol>,
    pub relocations: Vec<Relocation>,
    /// Extra sections, indexed from one in symbols and relocations.
    pub sections: Vec<Section>,
}

impl Assembly {
    /// Prepare an owned AArch64 Darwin linker/cache input without Mach-O encoding.
    ///
    /// # Errors
    /// Returns an error for invalid sections, symbols or relocations.
    pub fn into_object(self) -> Result<keel_object::Object, Error> {
        unit::prepare(self)
    }

    /// Write a little-endian arm64 Mach-O relocatable object.
    pub fn to_macho(&self) -> Result<Vec<u8>, Error> {
        macho::write(self)
    }
}

/// Assemble A64 syntax, resolving local branches/ADR and retaining linker relocations.
pub fn assemble(source: &str) -> Result<Assembly, Error> {
    parser::assemble(source, false, TargetFeatures::default()).map(|(assembly, _)| assembly)
}

/// A source instruction's location in the assembled text (excluding padding/data).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstructionLocation {
    /// Defining section (zero is Assembly::text; others index sections from one).
    pub section: usize,
    pub line: usize,
    pub offset: usize,
}

/// Assemble while retaining instruction locations for metrics and CPU modeling.
/// Words must be read from the final defining section after branch/address fixups.
pub fn assemble_with_metrics(source: &str) -> Result<(Assembly, Vec<InstructionLocation>), Error> {
    parser::assemble(source, true, TargetFeatures::default())
}

/// Assemble source directly into an Apple arm64 `.o` file.
pub fn assemble_object(source: &str) -> Result<Vec<u8>, Error> {
    assemble(source)?.to_macho()
}

use keel_asm_ir::FieldId;

#[allow(non_upper_case_globals)]
pub(crate) mod feat {
    // Fixed Apple Silicon baseline: scalar FP, Advanced SIMD, and LSE atomics.
    pub(crate) const FEAT_FP: u64 = 1 << 0;
    pub(crate) const FEAT_AdvSIMD: u64 = 1 << 1;
    pub(crate) const FEAT_LSE: u64 = 1 << 2;
    pub(crate) const BASELINE: u64 = FEAT_FP | FEAT_AdvSIMD | FEAT_LSE;

    // Scalable extensions.
    pub(crate) const FEAT_SVE: u64 = 1 << 3;
    pub(crate) const FEAT_SME: u64 = 1 << 4;

    // SME matrix extensions.
    pub(crate) const FEAT_SME2: u64 = 1 << 5;
    pub(crate) const FEAT_SME_F64F64: u64 = 1 << 6;
    pub(crate) const FEAT_SME_I16I64: u64 = 1 << 7;
    pub(crate) const FEAT_SME_F16F16: u64 = 1 << 8;
    pub(crate) const FEAT_SME_B16B16: u64 = 1 << 9;

    // Numeric extensions.
    pub(crate) const FEAT_FP16: u64 = 1 << 10;
    pub(crate) const FEAT_FHM: u64 = 1 << 11;
    pub(crate) const FEAT_BF16: u64 = 1 << 12;
    pub(crate) const FEAT_DotProd: u64 = 1 << 13;
    pub(crate) const FEAT_I8MM: u64 = 1 << 14;
    pub(crate) const FEAT_RDM: u64 = 1 << 15;
    pub(crate) const FEAT_FCMA: u64 = 1 << 16;
    pub(crate) const FEAT_JSCVT: u64 = 1 << 17;
    pub(crate) const FEAT_FRINTTS: u64 = 1 << 18;

    // Compatibility / crypto / memory-ordering extensions.
    pub(crate) const FEAT_PAuth: u64 = 1 << 19;
    pub(crate) const FEAT_BTI: u64 = 1 << 20;
    pub(crate) const FEAT_AES: u64 = 1 << 21;
    pub(crate) const FEAT_SHA1: u64 = 1 << 22;
    pub(crate) const FEAT_SHA256: u64 = 1 << 23;
    pub(crate) const FEAT_CRC32: u64 = 1 << 24;
    pub(crate) const FEAT_PMULL: u64 = 1 << 25;
    pub(crate) const FEAT_CSSC: u64 = 1 << 26;
    pub(crate) const FEAT_LRCPC: u64 = 1 << 27;
    pub(crate) const FEAT_LRCPC2: u64 = 1 << 28;

    pub(crate) const ALL_NUMERIC: u64 = FEAT_FP16
        | FEAT_FHM
        | FEAT_BF16
        | FEAT_DotProd
        | FEAT_I8MM
        | FEAT_RDM
        | FEAT_FCMA
        | FEAT_JSCVT
        | FEAT_FRINTTS;
    pub(crate) const ALL_MATRIX: u64 =
        FEAT_SME2 | FEAT_SME_F64F64 | FEAT_SME_I16I64 | FEAT_SME_F16F16 | FEAT_SME_B16B16;
    pub(crate) const ALL_COMPAT: u64 = FEAT_PAuth
        | FEAT_BTI
        | FEAT_AES
        | FEAT_SHA1
        | FEAT_SHA256
        | FEAT_CRC32
        | FEAT_PMULL
        | FEAT_CSSC
        | FEAT_LRCPC
        | FEAT_LRCPC2;

    const NAMES: &[(u64, &str)] = &[
        (FEAT_FP, "FEAT_FP"),
        (FEAT_AdvSIMD, "FEAT_AdvSIMD"),
        (FEAT_LSE, "FEAT_LSE"),
        (FEAT_SVE, "FEAT_SVE"),
        (FEAT_SME, "FEAT_SME"),
        (FEAT_SME2, "FEAT_SME2"),
        (FEAT_SME_F64F64, "FEAT_SME_F64F64"),
        (FEAT_SME_I16I64, "FEAT_SME_I16I64"),
        (FEAT_SME_F16F16, "FEAT_SME_F16F16"),
        (FEAT_SME_B16B16, "FEAT_SME_B16B16"),
        (FEAT_FP16, "FEAT_FP16"),
        (FEAT_FHM, "FEAT_FHM"),
        (FEAT_BF16, "FEAT_BF16"),
        (FEAT_DotProd, "FEAT_DotProd"),
        (FEAT_I8MM, "FEAT_I8MM"),
        (FEAT_RDM, "FEAT_RDM"),
        (FEAT_FCMA, "FEAT_FCMA"),
        (FEAT_JSCVT, "FEAT_JSCVT"),
        (FEAT_FRINTTS, "FEAT_FRINTTS"),
        (FEAT_PAuth, "FEAT_PAuth"),
        (FEAT_BTI, "FEAT_BTI"),
        (FEAT_AES, "FEAT_AES"),
        (FEAT_SHA1, "FEAT_SHA1"),
        (FEAT_SHA256, "FEAT_SHA256"),
        (FEAT_CRC32, "FEAT_CRC32"),
        (FEAT_PMULL, "FEAT_PMULL"),
        (FEAT_CSSC, "FEAT_CSSC"),
        (FEAT_LRCPC, "FEAT_LRCPC"),
        (FEAT_LRCPC2, "FEAT_LRCPC2"),
    ];

    pub(crate) fn name(bit: u64) -> &'static str {
        NAMES
            .iter()
            .find_map(|&(mask, name)| (mask == bit).then_some(name))
            .unwrap_or("FEAT_UNKNOWN")
    }

    pub(crate) fn fmt_mask(mask: u64, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut first = true;
        for &(bit, label) in NAMES {
            if mask & bit != 0 {
                if !first {
                    f.write_str(" and ")?;
                }
                f.write_str(label)?;
                first = false;
            }
        }
        if first {
            f.write_str("FEAT_UNKNOWN")?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn bit_by_name(name: &str) -> Option<u64> {
        NAMES
            .iter()
            .find_map(|&(mask, label)| (label == name).then_some(mask))
    }
}

/// Optional ISA features added to the fixed Apple FP/NEON/LSE baseline.
///
/// Selection permits encoding; it does not detect hardware, enable OS support,
/// or manage streaming mode/ZA state. In particular, SME does not imply SVE
/// outside streaming mode on Apple CPUs. Callers must arrange execution safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetFeatures {
    bits: u64,
}
impl Default for TargetFeatures {
    fn default() -> Self {
        Self {
            bits: feat::BASELINE,
        }
    }
}
impl TargetFeatures {
    /// Permit SVE encodings. This does not imply SME.
    pub const fn with_sve(mut self) -> Self {
        self.bits |= feat::FEAT_SVE;
        self
    }
    /// Permit SME and instructions available in streaming SVE mode through SME.
    /// This does not enable non-streaming SVE or SME2.
    pub const fn with_sme(mut self) -> Self {
        self.bits |= feat::FEAT_SME;
        self
    }
    /// Permit SME2, including SME and streaming vector instructions.
    pub const fn with_sme2(mut self) -> Self {
        self.bits |= feat::FEAT_SME | feat::FEAT_SME2;
        self
    }
    /// Permit double-precision SME arithmetic, independently of SME2.
    pub const fn with_sme_f64f64(mut self) -> Self {
        self.bits |= feat::FEAT_SME | feat::FEAT_SME_F64F64;
        self
    }
    /// Permit 16-bit integer outer products into 64-bit SME tiles.
    pub const fn with_sme_i16i64(mut self) -> Self {
        self.bits |= feat::FEAT_SME | feat::FEAT_SME_I16I64;
        self
    }
    /// Permit non-widening FP16 SME arithmetic, including SME2.
    pub const fn with_sme_f16f16(mut self) -> Self {
        self = self.with_sme2();
        self.bits |= feat::FEAT_SME_F16F16;
        self
    }
    /// Permit non-widening BF16 SME arithmetic, including SME2.
    pub const fn with_sme_b16b16(mut self) -> Self {
        self = self.with_sme2();
        self.bits |= feat::FEAT_SME_B16B16;
        self
    }
    /// Permit half-precision arithmetic.
    pub const fn with_fp16(mut self) -> Self {
        self.bits |= feat::FEAT_FP16;
        self
    }
    /// Permit widening FP16 multiply-accumulate.
    pub const fn with_fhm(mut self) -> Self {
        self.bits |= feat::FEAT_FHM;
        self
    }
    /// Permit BF16 conversions and arithmetic.
    pub const fn with_bf16(mut self) -> Self {
        self.bits |= feat::FEAT_BF16;
        self
    }
    /// Permit integer dot products.
    pub const fn with_dotprod(mut self) -> Self {
        self.bits |= feat::FEAT_DotProd;
        self
    }
    /// Permit integer matrix multiply and mixed-sign dot products.
    pub const fn with_i8mm(mut self) -> Self {
        self.bits |= feat::FEAT_I8MM;
        self
    }
    /// Permit rounding doubling multiply-accumulate.
    pub const fn with_rdm(mut self) -> Self {
        self.bits |= feat::FEAT_RDM;
        self
    }
    /// Permit complex arithmetic (H forms also require FP16).
    pub const fn with_fcma(mut self) -> Self {
        self.bits |= feat::FEAT_FCMA;
        self
    }
    /// Permit JavaScript-compatible floating-point conversion.
    pub const fn with_jscvt(mut self) -> Self {
        self.bits |= feat::FEAT_JSCVT;
        self
    }
    /// Permit bounded 32/64-bit FP rounding.
    pub const fn with_frintts(mut self) -> Self {
        self.bits |= feat::FEAT_FRINTTS;
        self
    }
    /// Select the M5 features currently modeled by this assembler: the Apple
    /// baseline, numeric extensions, SME/SME2 and optional matrix element types,
    /// PAC/BTI, AES/PMULL, SHA-1/SHA-256, CRC32, CSSC and LRCPC/LRCPC2. This does
    /// not enable ordinary SVE or claim coverage of unimplemented M5 families.
    /// Selection is for encoding only; execution still needs OS/hardware checks.
    pub const fn apple_m5() -> Self {
        Self {
            bits: feat::BASELINE
                | feat::FEAT_SME
                | feat::ALL_NUMERIC
                | feat::ALL_COMPAT
                | feat::ALL_MATRIX,
        }
    }
    /// Permit pointer authentication encodings (without enabling an ABI).
    pub const fn with_pauth(mut self) -> Self {
        self.bits |= feat::FEAT_PAuth;
        self
    }
    /// Permit branch target identification.
    pub const fn with_bti(mut self) -> Self {
        self.bits |= feat::FEAT_BTI;
        self
    }
    /// Permit AES round instructions.
    pub const fn with_aes(mut self) -> Self {
        self.bits |= feat::FEAT_AES;
        self
    }
    /// Permit SHA-1 instructions.
    pub const fn with_sha1(mut self) -> Self {
        self.bits |= feat::FEAT_SHA1;
        self
    }
    /// Permit SHA-256 instructions.
    pub const fn with_sha256(mut self) -> Self {
        self.bits |= feat::FEAT_SHA256;
        self
    }
    /// Permit CRC32 and CRC32C instructions.
    pub const fn with_crc32(mut self) -> Self {
        self.bits |= feat::FEAT_CRC32;
        self
    }
    /// Permit 64-bit polynomial multiply long.
    pub const fn with_pmull(mut self) -> Self {
        self.bits |= feat::FEAT_PMULL;
        self
    }
    /// Permit common short sequence compression instructions.
    pub const fn with_cssc(mut self) -> Self {
        self.bits |= feat::FEAT_CSSC;
        self
    }
    /// Permit RCpc acquire loads.
    pub const fn with_lrcpc(mut self) -> Self {
        self.bits |= feat::FEAT_LRCPC;
        self
    }
    /// Permit LRCPC2 unscaled RCpc acquire loads and release stores, including
    /// sign-extending loads. Also permits the LRCPC base-only acquire loads.
    /// This does not permit LRCPC3 SIMD transfers.
    pub const fn with_lrcpc2(mut self) -> Self {
        self.bits |= feat::FEAT_LRCPC | feat::FEAT_LRCPC2;
        self
    }
    #[inline]
    pub(crate) const fn has(self, req: u64) -> bool {
        (self.bits & req) == req
    }
    #[cfg(test)]
    fn supports(self, feature: &str) -> bool {
        feat::bit_by_name(feature).is_some_and(|bit| self.has(bit))
    }
}

/// Assemble with explicit optional ISA features; default APIs retain the baseline.
///
/// ```
/// use keel_asm::{TargetFeatures, assemble, assemble_with_features};
/// let source = "smstart\nsmstop";
/// assert!(assemble(source).is_err());
/// let features = TargetFeatures::default().with_sme();
/// assert!(assemble_with_features(source, features).is_ok());
/// ```
pub fn assemble_with_features(source: &str, features: TargetFeatures) -> Result<Assembly, Error> {
    parser::assemble(source, false, features).map(|(assembly, _)| assembly)
}

/// Assemble an Apple arm64 object with explicit optional ISA features.
pub fn assemble_object_with_features(
    source: &str,
    features: TargetFeatures,
) -> Result<Vec<u8>, Error> {
    assemble_with_features(source, features)?.to_macho()
}

/// Encode an exact shared instruction without mnemonic/operand parsing or a
/// name lookup. The same range, reserved-bit and feature checks still apply.
pub fn encode_instruction(
    instruction: &keel_asm_ir::Instruction,
    features: TargetFeatures,
) -> Result<u32, String> {
    encode_record(
        &generated::ENCODINGS[instruction.opcode.index()],
        &instruction.fields,
        features,
    )
}

/// Assemble a structured program in-process. Explicit text items alone use the
/// source parser; typed instructions directly use the generated encoder.
pub fn assemble_program(
    program: &keel_asm_ir::Program,
    features: TargetFeatures,
) -> Result<Assembly, Error> {
    parser::assemble_program(program, features)
}

pub fn assemble_program_object(
    program: &keel_asm_ir::Program,
    features: TargetFeatures,
) -> Result<Vec<u8>, Error> {
    assemble_program(program, features)?.to_macho()
}

/// Which personality routines a function may name and still get a compact
/// unwind encoding in place of a DWARF frame entry.
///
/// A linked image has three compact personality slots. A function with a
/// DWARF entry takes none of them, because its CIE names the personality.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompactPersonalities {
    /// `___gxx_personality_v0` and `___objc_personality_v0`, as the system
    /// assembler chooses. Objects that follow this rule link together
    /// whatever other personalities they use.
    #[default]
    Canonical,
    /// Every personality. Use this when at most three distinct personalities
    /// with compact encodings reach one image; the link fails beyond that.
    Any,
}

/// Incremental form of [`assemble_program_object`]: programs pushed in order
/// assemble exactly like their concatenation, including diagnostic positions.
/// Plain instructions are encoded as they arrive and retain only their word,
/// so a whole module's structured program never needs to be resident at once.
#[derive(Debug)]
pub struct ProgramAssembler(parser::Compact);
impl ProgramAssembler {
    pub fn new(features: TargetFeatures) -> Self {
        Self(parser::Compact::new(features))
    }
    /// Chooses which personalities keep a function out of `__eh_frame`.
    /// The default is [`CompactPersonalities::Canonical`].
    #[must_use]
    pub fn with_compact_personalities(mut self, personalities: CompactPersonalities) -> Self {
        self.0.personalities = personalities;
        self
    }
    pub fn push(&mut self, program: keel_asm_ir::Program) {
        self.0.push(program)
    }
    /// [`Self::push`] for a program that [`EncodedProgram::encode`] encoded
    /// on another thread. The assembly is the same as for pushing the
    /// program itself.
    ///
    /// # Panics
    /// Panics if the program was encoded for different target features.
    pub fn push_encoded(&mut self, program: EncodedProgram) {
        self.0.append(program.0)
    }
    /// Finish without object-file encoding.
    ///
    /// # Errors
    /// Returns an assembly or layout error.
    pub fn finish_assembly(self) -> Result<Assembly, Error> {
        parser::assemble_compact(&self.0)
    }
    pub fn finish(self) -> Result<Vec<u8>, Error> {
        self.finish_assembly()?.to_macho()
    }
}

/// A program as [`ProgramAssembler`] keeps it: plain instructions encoded,
/// every other item retained. Encoding is the larger part of
/// [`ProgramAssembler::push`] and depends only on the program, so workers
/// can encode the functions of a module while one thread pushes the results
/// in order with [`ProgramAssembler::push_encoded`].
#[derive(Debug)]
pub struct EncodedProgram(parser::Compact);
impl EncodedProgram {
    /// Encode `program` for an assembler created with the same `features`.
    pub fn encode(program: keel_asm_ir::Program, features: TargetFeatures) -> Self {
        let mut compact = parser::Compact::new(features);
        compact.push(program);
        Self(compact)
    }
}

struct Field {
    id: FieldId,
    start: u8,
    width: u8,
}
#[derive(Debug)]
enum Requirement {
    Feature(u64),
    NotEqual(FieldId, u32),
    MaskedEqual(FieldId, u32, u32),
    All(&'static [Requirement]),
    Any(&'static [Requirement]),
    Not(&'static Requirement),
}

impl fmt::Display for Requirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Feature(mask) => feat::fmt_mask(*mask, f),
            Self::NotEqual(field, value) => write!(f, "{field} != {value}"),
            Self::MaskedEqual(field, value, mask) => {
                write!(f, "({field} & {mask:#b}) == {value:#b}")
            }
            Self::Not(term) => write!(f, "not ({term})"),
            Self::All(terms) | Self::Any(terms) => {
                let separator = if matches!(self, Self::All(_)) {
                    " and "
                } else {
                    " or "
                };
                f.write_str("(")?;
                for (index, term) in terms.iter().enumerate() {
                    if index != 0 {
                        f.write_str(separator)?;
                    }
                    write!(f, "{term}")?;
                }
                f.write_str(")")
            }
        }
    }
}

impl Requirement {
    #[inline]
    fn satisfied(&self, values: &[(FieldId, u32)], features: TargetFeatures) -> bool {
        match self {
            Self::Feature(req) => features.has(*req),
            Self::NotEqual(field, excluded) => {
                values.iter().any(|(n, v)| n == field && v != excluded)
            }
            Self::MaskedEqual(field, value, mask) => {
                values.iter().any(|(n, v)| n == field && v & mask == *value)
            }
            Self::All(terms) => terms.iter().all(|r| r.satisfied(values, features)),
            Self::Any(terms) => terms.iter().any(|r| r.satisfied(values, features)),
            Self::Not(term) => !term.satisfied(values, features),
        }
    }
}

#[cfg(test)]
const NUMERIC_FEATURES: &[&str] = &[
    "FEAT_FP16",
    "FEAT_FHM",
    "FEAT_BF16",
    "FEAT_DotProd",
    "FEAT_I8MM",
    "FEAT_RDM",
    "FEAT_FCMA",
    "FEAT_JSCVT",
    "FEAT_FRINTTS",
];

struct Encoding {
    name: &'static str,
    base: u32,
    mask: u32,
    fields: &'static [Field],
    requirements: &'static [Requirement],
}

/// Every variable field must be supplied once. Fixed bits within partially
/// variable fields (e.g. MOVZ wN's `hw`) remain constrained by the ISA mask.
fn encode(name: &str, values: &[(FieldId, u32)]) -> Result<u32, String> {
    encode_with_features(name, values, TargetFeatures::default())
}

fn encode_with_features(
    name: &str,
    values: &[(FieldId, u32)],
    features: TargetFeatures,
) -> Result<u32, String> {
    let encoding =
        generated::encoding(name).ok_or_else(|| format!("unsupported encoding `{name}`"))?;
    encode_record(encoding, values, features)
}

fn encode_record(
    encoding: &Encoding,
    values: &[(FieldId, u32)],
    features: TargetFeatures,
) -> Result<u32, String> {
    let name = encoding.name;
    if values.len() != encoding.fields.len() {
        return Err(format!("wrong number of fields for `{name}`"));
    }
    let mut word = encoding.base;
    // The common compiler forms supply fields from low to high bit. The
    // generated records for these forms list them in the opposite order.
    // Matching the lists in lockstep also establishes field uniqueness.
    let ordered = values
        .iter()
        .zip(encoding.fields.iter().rev())
        .try_for_each(|(&(id, value), field)| {
            if field.id != id {
                return None;
            }
            word = field.insert(word, value)?;
            Some(())
        });
    if ordered.is_none() {
        word = encode_unordered_fields(encoding, values)?;
    }
    if word & encoding.mask != encoding.base {
        return Err(format!("reserved field value for `{name}`"));
    }
    for requirement in encoding.requirements {
        if !requirement.satisfied(values, features) {
            return Err(format!("`{name}` requires {requirement}"));
        }
    }
    Ok(word)
}

impl Field {
    #[inline]
    fn insert(&self, word: u32, value: u32) -> Option<u32> {
        let limit = 1u64 << self.width;
        if u64::from(value) >= limit {
            return None;
        }
        let span = ((limit - 1) as u32) << self.start;
        Some((word & !span) | (value << self.start))
    }
}

fn encode_unordered_fields(encoding: &Encoding, values: &[(FieldId, u32)]) -> Result<u32, String> {
    let mut word = encoding.base;
    let mut seen = 0u128;
    for &(id, value) in values {
        let Some((index, field)) = encoding
            .fields
            .iter()
            .enumerate()
            .find(|(_, field)| field.id == id)
        else {
            return encode_invalid_fields(encoding, values);
        };
        let bit = 1u128 << index;
        if seen & bit != 0 {
            return encode_invalid_fields(encoding, values);
        }
        seen |= bit;
        let Some(updated) = field.insert(word, value) else {
            // Keep diagnostics in encoding-field order for invalid operands.
            return encode_invalid_fields(encoding, values);
        };
        word = updated;
    }
    Ok(word)
}

/// Cold validation path preserving field-order diagnostics for malformed inputs.
#[cold]
fn encode_invalid_fields(encoding: &Encoding, values: &[(FieldId, u32)]) -> Result<u32, String> {
    for field in encoding.fields {
        let mut matches = values.iter().filter(|(n, _)| *n == field.id);
        let (_, value) = matches
            .next()
            .ok_or_else(|| format!("missing field `{}`", field.id))?;
        if matches.next().is_some() {
            return Err(format!("duplicate field `{}`", field.id));
        }
        if u64::from(*value) >= 1u64 << field.width {
            return Err(format!("field `{}` is out of range", field.id));
        }
    }
    unreachable!("invalid field list passed valid field validation")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_opcode_ids_match_generated_encoder_record_order() {
        assert_eq!(keel_asm_ir::Opcode::ALL.len(), generated::ENCODINGS.len());
        for opcode in keel_asm_ir::Opcode::ALL {
            assert_eq!(generated::ENCODINGS[opcode.index()].name, opcode.name());
        }
    }

    #[test]
    fn encoding_fields_accept_any_order() {
        for encoding in generated::ENCODINGS {
            let mut fields: Vec<_> = encoding
                .fields
                .iter()
                .map(|field| {
                    let mask = ((1u64 << field.width) - 1) as u32;
                    (field.id, (encoding.base >> field.start) & mask)
                })
                .collect();
            let expected = encode(encoding.name, &fields);
            for _ in 0..fields.len() {
                fields.rotate_left(1);
                assert_eq!(
                    encode(encoding.name, &fields),
                    expected,
                    "{}",
                    encoding.name
                );
            }
        }
    }

    #[test]
    fn numeric_fields_preserve_validation_and_diagnostic_names() {
        use FieldId::*;
        assert_eq!(std::mem::size_of::<Field>(), 4);
        for encoding in generated::ENCODINGS {
            for field in encoding.fields {
                assert_eq!(field.id.name(), field.id.to_string());
                assert!(encoding.fields.len() <= 128);
            }
        }
        let name = "MOVZ_64_movewide";
        let fields = generated::encoding(name).unwrap().fields;
        let mut duplicate: Vec<_> = fields.iter().map(|field| (field.id, 0)).collect();
        duplicate.pop();
        duplicate.push((fields[0].id, 0));
        assert_eq!(
            encode(name, &duplicate).unwrap_err(),
            format!("duplicate field `{}`", fields[0].id)
        );
        assert!(
            encode(name, &[(Rd, 0), (imm12, 0), (hw, 0)])
                .unwrap_err()
                .contains("missing field `imm16`")
        );
        assert!(
            encode(name, &[(Rd, 32), (imm16, 0), (hw, 0)])
                .unwrap_err()
                .contains("field `Rd` is out of range")
        );
        assert!(
            encode("MOVZ_32_movewide", &[(Rd, 0), (imm16, 0), (hw, 2)])
                .unwrap_err()
                .contains("reserved field value")
        );
    }

    #[test]
    fn m5_profile_models_numeric_features_and_streaming_sme_without_sve() {
        let m5 = TargetFeatures::apple_m5();
        for feature in NUMERIC_FEATURES {
            assert!(m5.supports(feature), "{feature}");
        }
        assert!(m5.supports("FEAT_SME"));
        assert!(!m5.supports("FEAT_SVE"));
        assert!(m5.supports("FEAT_SME2"));
        assert!(!m5.supports("FEAT_SME2p1"));
        for feature in NUMERIC_FEATURES {
            assert!(!TargetFeatures::default().supports(feature));
        }
    }

    #[test]
    fn streaming_cases_match_each_selected_generated_form() {
        let mut seen = std::collections::BTreeSet::new();
        for line in include_str!("../tests/streaming-cases.txt")
            .lines()
            .filter(|s| !s.starts_with('#'))
        {
            let (name, source) = line.split_once('\t').unwrap();
            assert!(seen.insert(name));
            let e = generated::encoding(name).unwrap();
            let bytes = assemble_with_features(source, TargetFeatures::apple_m5())
                .unwrap()
                .text;
            let word = u32::from_le_bytes(bytes.try_into().unwrap());
            assert_eq!(word & e.mask, e.base, "{name}");
        }
        assert_eq!(seen.len(), 46);
    }

    #[test]
    fn every_selected_sme_record_has_a_matching_gated_case() {
        use std::collections::BTreeSet;
        let expected: BTreeSet<_> = include_str!("../isa/sme.txt")
            .lines()
            .filter(|s| !s.starts_with('#'))
            .collect();
        let mut covered = BTreeSet::new();
        for line in include_str!("../tests/sme-cases.txt")
            .lines()
            .filter(|s| !s.starts_with('#'))
        {
            let (name, source) = line.split_once('\t').unwrap();
            assert!(covered.insert(name), "duplicate SME case {name}");
            let bytes = assemble_with_features(source, TargetFeatures::apple_m5())
                .unwrap_or_else(|e| panic!("{name}: {source}: {e}"))
                .text;
            let word = u32::from_le_bytes(bytes.try_into().unwrap());
            let encoding = generated::encoding(name).unwrap();
            assert_eq!(word & encoding.mask, encoding.base, "{name}: {source}");
            assert!(assemble(source).is_err(), "SME leaked into default: {name}");
            assert!(
                assemble_with_features(source, TargetFeatures::default().with_sve()).is_err(),
                "SME leaked into SVE: {name}"
            );
        }
        assert_eq!(covered, expected);
        assert_eq!(covered.len(), 123);
    }

    #[test]
    fn every_m5_numeric_record_has_a_matching_gated_case() {
        use std::collections::BTreeSet;
        let expected: BTreeSet<_> = include_str!("../isa/m5-numeric.txt")
            .lines()
            .filter(|s| !s.starts_with('#'))
            .collect();
        let mut covered = BTreeSet::new();
        for line in include_str!("../tests/numeric-cases.txt")
            .lines()
            .filter(|s| !s.starts_with('#'))
        {
            let (name, source) = line.split_once('\t').unwrap();
            assert!(covered.insert(name), "duplicate numeric case {name}");
            let bytes = assemble_with_features(source, TargetFeatures::apple_m5())
                .unwrap_or_else(|e| panic!("{name}: {source}: {e}"))
                .text;
            assert_eq!(bytes.len(), 4, "{name}");
            let word = u32::from_le_bytes(bytes.try_into().unwrap());
            let encoding = generated::encoding(name).unwrap();
            assert_eq!(word & encoding.mask, encoding.base, "{name}: {source}");
            assert!(
                assemble(source).is_err(),
                "numeric feature leaked into default: {name}"
            );
        }
        assert_eq!(covered, expected);
        assert_eq!(covered.len(), 217);
    }

    #[test]
    fn every_baseline_neon_record_has_a_matching_assembled_case() {
        use std::collections::BTreeSet;
        let expected: BTreeSet<_> = include_str!("../isa/neon.txt")
            .lines()
            .filter(|s| !s.starts_with('#'))
            .collect();
        let mut covered = BTreeSet::new();
        for line in include_str!("../tests/neon-cases.txt")
            .lines()
            .filter(|s| !s.starts_with('#'))
        {
            let (name, source) = line.split_once('\t').unwrap();
            assert!(covered.insert(name), "duplicate NEON case: {name}");
            let bytes = assemble(source)
                .unwrap_or_else(|e| panic!("{name}: {source}: {e}"))
                .text;
            assert_eq!(bytes.len(), 4, "{name}");
            let word = u32::from_le_bytes(bytes.try_into().unwrap());
            let encoding = generated::encoding(name).unwrap();
            assert_eq!(
                word & encoding.mask,
                encoding.base,
                "wrong encoding form for {name}: {source}"
            );
        }
        assert_eq!(covered, expected);
        assert_eq!(covered.len(), 519);
    }

    #[test]
    fn imported_alias_conditions_preserve_masks_negation_and_feature_checks() {
        let features = TargetFeatures::default().with_sme();
        for (name, bit) in [("SMSTART", 1), ("SMSTOP", 0)] {
            for op1 in 0..8 {
                for op2 in 0..8 {
                    let fields = [
                        (FieldId::op1, op1),
                        (FieldId::op2, op2),
                        (FieldId::CRm, 6 | bit),
                    ];
                    // The first alias requirement is the parent's exclusion
                    // of MSR encodings belonging to other instruction classes.
                    let parent = &generated::encoding(name).unwrap().requirements[0];
                    assert_eq!(parent.satisfied(&fields, features), !(op1 == 0 && op2 <= 2));
                    assert_eq!(
                        encode_with_features(name, &fields, features).is_ok(),
                        op1 == 3 && op2 == 3
                    );
                    assert!(encode(name, &fields).is_err());
                }
            }
            for crm in 0..16 {
                let fields = [(FieldId::op1, 3), (FieldId::op2, 3), (FieldId::CRm, crm)];
                assert_eq!(
                    encode_with_features(name, &fields, features).is_ok(),
                    crm < 8 && crm & 1 == bit
                );
            }
        }
    }

    #[test]
    fn generated_lookup_returns_every_encoding_record() {
        for expected in generated::ENCODINGS {
            let actual = generated::encoding(expected.name).unwrap();
            assert!(std::ptr::eq(actual, expected), "{}", expected.name);
        }
        for unsupported in [
            "",
            "add",
            "ADD_64_addsub_imm ",
            "add_64_addsub_imm",
            "UNKNOWN",
        ] {
            assert!(generated::encoding(unsupported).is_none());
            assert_eq!(
                encode(unsupported, &[]),
                Err(format!("unsupported encoding `{unsupported}`"))
            );
        }
    }
}

/// Assemble GNU AArch64 syntax into a little-endian Linux ELF relocatable.
/// Unsupported ELF directives are diagnosed.
pub fn assemble_elf_object(source: &str) -> Result<Vec<u8>, Error> {
    assemble_elf_object_with_features(source, TargetFeatures::default())
}

pub fn assemble_elf_object_with_features(
    source: &str,
    features: TargetFeatures,
) -> Result<Vec<u8>, Error> {
    assemble_elf_object_with_binary_inputs(source, features, &mut elf::unavailable_input)
}

/// [`assemble_elf_object_with_features`], with `resolver` supplying the bytes
/// that `.incbin` names.
///
/// # Errors
/// Returns an error for unresolved inputs or invalid assembly.
pub fn assemble_elf_object_with_binary_inputs(
    source: &str,
    features: TargetFeatures,
    resolver: &mut elf::BinaryInputResolver<'_>,
) -> Result<Vec<u8>, Error> {
    let mut assembler = ElfProgramAssembler::new(features);
    let mut program = keel_asm_ir::Program::new();
    program.text(source);
    assembler.push_with_binary_inputs(program, resolver);
    assembler.finish()
}

/// Incremental AArch64 ELF assembly using the shared ELF metadata/DWARF writer.
#[derive(Debug)]
pub struct ElfProgramAssembler(elf::ProgramAssembler);
impl ElfProgramAssembler {
    pub fn new(features: TargetFeatures) -> Self {
        Self(elf::ProgramAssembler::new_aarch64(features))
    }
    pub fn push(&mut self, program: keel_asm_ir::Program) {
        self.0.push(program);
    }
    /// Push a chunk whose `.incbin` names `resolver` resolves.
    pub fn push_with_binary_inputs(
        &mut self,
        program: keel_asm_ir::Program,
        resolver: &mut elf::BinaryInputResolver<'_>,
    ) {
        self.0.push_with_binary_inputs(program, resolver);
    }
    pub fn finish(self) -> Result<Vec<u8>, Error> {
        self.0.finish()
    }
}

/// Assemble a typed AArch64 Linux program into ELF, including CFI/DWARF.
pub fn assemble_elf_program_object(
    program: &keel_asm_ir::Program,
    features: TargetFeatures,
) -> Result<Vec<u8>, Error> {
    let mut assembler = ElfProgramAssembler::new(features);
    assembler.push(program.clone());
    assembler.finish()
}

pub use keel_asm_ir::Target;

fn unsupported_target(target: Target) -> Error {
    Error::new(
        0,
        format!(
            "unsupported target {}: native object emission is unavailable",
            target.triple()
        ),
    )
}

/// Incremental assembly into the native object format of one [`Target`]:
/// Mach-O for `aarch64-apple-darwin` and ELF for the Linux targets.
/// Programs pushed in order assemble exactly like their concatenation.
#[derive(Debug)]
pub struct ObjectAssembler(ObjectBackend);

#[derive(Debug)]
enum ObjectBackend {
    MachO(ProgramAssembler),
    Aarch64Elf(ElfProgramAssembler),
    X86Elf(x86::ProgramAssembler),
}

impl ObjectAssembler {
    /// An assembler with default ISA features.
    ///
    /// # Errors
    /// Returns an error for a target without a native object format (wasm32).
    pub fn for_target(target: Target) -> Result<Self, Error> {
        Self::with_features(target, TargetFeatures::default(), x86::Features::default())
    }

    /// An assembler with explicit ISA features. Each target uses the features
    /// of its own architecture and ignores the other set.
    ///
    /// # Errors
    /// Returns an error for a target without a native object format (wasm32).
    pub fn with_features(
        target: Target,
        aarch64: TargetFeatures,
        x86: x86::Features,
    ) -> Result<Self, Error> {
        Ok(Self(match target {
            Target::Aarch64AppleDarwin => ObjectBackend::MachO(ProgramAssembler::new(aarch64)),
            Target::Aarch64LinuxGnu => ObjectBackend::Aarch64Elf(ElfProgramAssembler::new(aarch64)),
            Target::X86_64LinuxGnu => ObjectBackend::X86Elf(x86::ProgramAssembler::new(x86)),
            Target::Thumbv7emNoneEabi | Target::Wasm32UnknownUnknown => {
                return Err(unsupported_target(target));
            }
        }))
    }

    pub fn push(&mut self, program: keel_asm_ir::Program) {
        match &mut self.0 {
            ObjectBackend::MachO(assembler) => assembler.push(program),
            ObjectBackend::Aarch64Elf(assembler) => assembler.push(program),
            ObjectBackend::X86Elf(assembler) => assembler.push(program),
        }
    }

    /// Push a chunk whose `.incbin` names `resolver` resolves. Only ELF
    /// assembly consults the resolver; Mach-O pushes as [`Self::push`].
    pub fn push_with_binary_inputs(
        &mut self,
        program: keel_asm_ir::Program,
        resolver: &mut x86::BinaryInputResolver<'_>,
    ) {
        match &mut self.0 {
            ObjectBackend::X86Elf(assembler) => {
                assembler.push_with_binary_inputs(program, resolver)
            }
            ObjectBackend::Aarch64Elf(assembler) => {
                assembler.push_with_binary_inputs(program, resolver)
            }
            ObjectBackend::MachO(assembler) => assembler.push(program),
        }
    }

    /// Finish an owned linker/cache unit without Mach-O encoding.
    ///
    /// # Errors
    /// Returns an assembly error, or an error for ELF targets, which do not yet
    /// support owned link inputs.
    pub fn finish_object(self) -> Result<keel_object::Object, Error> {
        match self.0 {
            ObjectBackend::MachO(assembler) => assembler.finish_assembly()?.into_object(),
            _ => Err(Error::new(
                0,
                "owned link inputs currently support AArch64 Mach-O only",
            )),
        }
    }

    /// # Errors
    /// Returns the first assembly, layout or object-writing error.
    pub fn finish(self) -> Result<Vec<u8>, Error> {
        match self.0 {
            ObjectBackend::MachO(assembler) => assembler.finish(),
            ObjectBackend::Aarch64Elf(assembler) => assembler.finish(),
            ObjectBackend::X86Elf(assembler) => assembler.finish(),
        }
    }
}

/// Assemble source for `target` with default ISA features: Apple or GNU
/// AArch64 syntax, unified syntax for Thumb, or Intel syntax for x86-64.
///
/// # Errors
/// Returns an assembly error, or an error for a target without a native
/// object format (wasm32).
pub fn assemble_source_for(target: Target, source: &str) -> Result<Vec<u8>, Error> {
    match target {
        Target::Aarch64AppleDarwin => assemble_object(source),
        Target::Aarch64LinuxGnu => assemble_elf_object(source),
        Target::X86_64LinuxGnu => x86::assemble_object(source),
        Target::Thumbv7emNoneEabi => thumb::assemble(source),
        Target::Wasm32UnknownUnknown => Err(unsupported_target(target)),
    }
}

/// Assemble one structured program for `target` with default ISA features.
///
/// # Errors
/// Returns an assembly error, or an error for a target without structured
/// assembly support (Thumb or wasm32).
pub fn assemble_program_for(
    target: Target,
    program: &keel_asm_ir::Program,
) -> Result<Vec<u8>, Error> {
    match target {
        Target::Aarch64AppleDarwin => assemble_program_object(program, TargetFeatures::default()),
        Target::Aarch64LinuxGnu => assemble_elf_program_object(program, TargetFeatures::default()),
        Target::X86_64LinuxGnu => x86::assemble_program_object(program),
        Target::Thumbv7emNoneEabi | Target::Wasm32UnknownUnknown => Err(unsupported_target(target)),
    }
}
