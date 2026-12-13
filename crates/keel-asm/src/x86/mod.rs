//! Native x86-64 instruction encoding, relaxation, sizing, and ELF assembly facade.
//!
//! Shared ELF section, symbol, DWARF, CFI, and object-writing infrastructure
//! lives in [`crate::elf`]; this module owns x86-64 encoding/relaxation and
//! re-exports the x86-64 ELF assembly API for backwards compatibility.
pub(crate) mod chunk;
pub(crate) mod encode;
pub(crate) mod relax;
pub(crate) mod reloc;
pub(crate) mod symbolic;

use crate::Error;
pub use crate::elf::{
    BinaryInputResolver, BranchEncoding, EncodingRegion, EncodingReport, EncodingSection, Profile,
    ProgramAssembler, RegionKind, RelocationField, Request, SourceValidator, SymbolKey,
    assemble_object, assemble_object_with_features, assemble_object_with_syntax_and_features,
    assemble_program_object, assemble_program_object_with_features, profile_object,
    profile_object_with_features,
};
use crate::fxhash::FxHashMap;
pub use chunk::{ChunkEncoder, EncodedChunk};
use keel_asm_ir::x86;
pub use keel_asm_ir::x86::{CpuLevel, Features, Syntax};
pub use reloc::RelocKind;
use std::borrow::Cow;
use std::hash::{Hash, Hasher};

/// Exact encoded byte length of a concrete baseline x86-64 instruction.
///
/// See [`instruction_size_with_features`] for layout requirements and errors.
pub fn instruction_size(instruction: &x86::Instruction) -> Result<Option<usize>, Error> {
    instruction_size_with_features(instruction, Features::default())
}

/// Exact encoded byte length using the assembler's encoder and target features.
///
/// Returns `Some(bytes)` for a concrete instruction needing no fixups. Registers,
/// immediate values, prefixes, and displacement compression affect this length.
/// The query does not parse source, assemble an object, or run layout.
///
/// Returns `None` for symbolic operands or encoder fixups, including direct
/// PC-relative branches. This first checks feature permissions, but defers
/// validation of symbolic operand forms to object assembly. Even fixed-width
/// symbolic encodings are conservatively deferred. Use object assembly for
/// branch relaxation, alignment, relocation validation, and final section sizes.
///
/// # Errors
/// Returns an error for an invalid feature set, missing target features, or an
/// invalid concrete encoding. Diagnostics have line zero because there is no
/// source position.
pub fn instruction_size_with_features(
    instruction: &x86::Instruction,
    features: Features,
) -> Result<Option<usize>, Error> {
    features
        .validate()
        .map_err(|message| Error::new(0, message))?;
    let instruction = promoted_instruction(instruction);
    check_instruction_features(&instruction, features, None)
        .map_err(|message| Error::new(0, message))?;
    if !concrete_operands(&instruction) {
        return Ok(None);
    }
    let encoding = encode::encode(&instruction, false).map_err(|message| Error::new(0, message))?;
    Ok(encoding.fixups.is_empty().then_some(encoding.bytes.len()))
}

/// Reuse exact encoding sizes for a fixed set of instruction permissions.
#[derive(Debug)]
pub struct InstructionSizer {
    features: Features,
    sizes: FxHashMap<Concrete, usize>,
}

impl InstructionSizer {
    /// Create an empty cache for the function's instruction permissions.
    pub fn new(features: Features) -> Self {
        Self {
            features,
            sizes: FxHashMap::default(),
        }
    }

    /// Run a sizing pass and keep a bounded cache for other functions on this thread.
    pub fn with_reused<R>(features: Features, run: impl FnOnce(&mut Self) -> R) -> R {
        thread_local! {
            static SIZER: std::cell::Cell<Option<InstructionSizer>> =
                const { std::cell::Cell::new(None) };
        }
        let mut sizer = SIZER
            .try_with(std::cell::Cell::take)
            .ok()
            .flatten()
            .filter(|sizer| sizer.features == features)
            .unwrap_or_else(|| Self::new(features));
        let result = run(&mut sizer);
        const KEPT_BYTES: usize = 1 << 18;
        if sizer.sizes.capacity() <= KEPT_BYTES / std::mem::size_of::<(Concrete, usize)>() {
            let _ = SIZER.try_with(|cell| cell.set(Some(sizer)));
        }
        result
    }

    /// Return the exact size with the same interpretation as
    /// [`instruction_size_with_features`].
    ///
    /// # Errors
    /// Returns the same diagnostics as [`instruction_size_with_features`].
    pub fn size(&mut self, instruction: &x86::Instruction) -> Result<Option<usize>, Error> {
        use std::collections::hash_map::Entry;

        let Some(key) = Concrete::of(instruction.into()) else {
            return instruction_size_with_features(instruction, self.features);
        };
        match self.sizes.entry(key) {
            Entry::Occupied(entry) => Ok(Some(*entry.get())),
            Entry::Vacant(entry) => {
                let size = instruction_size_with_features(instruction, self.features)?;
                if let Some(size) = size {
                    entry.insert(size);
                }
                Ok(size)
            }
        }
    }
}

pub(crate) fn promoted_instruction(instruction: &x86::Instruction) -> Cow<'_, x86::Instruction> {
    let opcode = x86::evex::promote(instruction.opcode, &instruction.operands);
    if opcode == instruction.opcode {
        Cow::Borrowed(instruction)
    } else {
        Cow::Owned(x86::Instruction {
            opcode,
            ..instruction.clone()
        })
    }
}

pub(crate) fn concrete_operands(instruction: &x86::Instruction) -> bool {
    instruction.operands.iter().all(|operand| match operand {
        x86::Operand::Register(_) => true,
        x86::Operand::Immediate(address) => crate::elf::symbol_free(address),
        x86::Operand::Memory(memory) => crate::elf::symbol_free(&memory.displacement),
    })
}

/// A symbol-free instruction as an encoding-cache key: its opcode, lock
/// flag and operands packed into words. Hashing and comparing a few words
/// costs far less than walking the instruction's operand structs.
///
/// A [classified](Self::classified) key holds each constant's
/// [`constant_class`] instead: instructions that differ only in constants of
/// one class select the same form and hold each constant in the same bytes,
/// so one encoding serves them all with those bytes patched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Concrete {
    opcode: x86::Opcode,
    lock: bool,
    len: u8,
    /// `words[..len]`; the rest stay zero.
    words: [u64; 7],
}
impl Hash for Concrete {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.opcode.hash(state);
        for &word in &self.words[..usize::from(self.len)] {
            state.write_u64(word);
        }
    }
}
/// Value boundaries of the encoder's choices: `int3`, the implicit 1 of
/// shifts, zero and 8-bit displacements, signed and unsigned immediate
/// widths, full byte patterns, words read as signed and 32-bit addresses read
/// as signed (from 2^31).
const CLASS_BOUNDS: [i128; 26] = [
    -(1 << 63),
    -(1 << 31),
    -(1 << 15),
    -256,
    -128,
    0,
    1,
    2,
    3,
    4,
    128,
    256,
    1 << 15,
    (1 << 16) - 128,
    1 << 16,
    1 << 31,
    (1 << 32) - 128,
    1 << 32,
    1 << 63,
    (1 << 64) - (1 << 31),
    (1 << 64) - (1 << 15),
    (1 << 64) - 256,
    (1 << 64) - 128,
    1 << 64,
    (1 << 64) + 1,
    i128::MAX,
];
/// The range of [`CLASS_BOUNDS`] holding `c`. Within one range the encoder
/// selects the same form and writes `c` as its low bytes, or not at all.
fn constant_class(c: i128) -> usize {
    // Most constants are small.
    match c {
        -128..=-1 => 5,
        0..=3 => 6 + c as usize,
        4..=127 => 10,
        _ => CLASS_BOUNDS.partition_point(|&bound| bound <= c),
    }
}
/// Whether [`constant_class`] `class` holds a single value.
fn single_value_class(class: usize) -> bool {
    (1..CLASS_BOUNDS.len()).contains(&class) && CLASS_BOUNDS[class] - CLASS_BOUNDS[class - 1] == 1
}
impl Concrete {
    /// `None` when an operand names a symbol, or the operands need more
    /// words than a key holds. Each operand's first word gives its kind and
    /// how many words follow, so equal words mean equal operands.
    pub(crate) fn of(i: Parts<'_>) -> Option<Self> {
        Self::key::<false>(i)
    }
    /// The classified key, as [`Self::of`]. Also `None` for EVEX forms,
    /// which scale displacements by the operand size, and instructions with
    /// more operands than a [`Field`] names.
    pub(crate) fn classified(i: Parts<'_>) -> Option<Self> {
        if matches!(i.opcode, x86::Opcode::Evex(_)) || i.operands.len() > 8 {
            return None;
        }
        Self::key::<true>(i)
    }
    #[inline(always)]
    fn key<const CLASSIFIED: bool>(i: Parts<'_>) -> Option<Self> {
        fn register(r: x86::Register) -> u64 {
            // Twelve classes fit below the high-byte bit.
            u64::from(r.class as u8 | u8::from(r.high_byte) << 7)
                | u64::from(r.number) << 8
                | u64::from(r.width) << 16
        }
        /// As [`x86::evex::promote`] reads operands.
        fn wide(r: x86::Register) -> bool {
            use x86::RegisterClass::{Mask, Xmm, Ymm, Zmm};
            matches!(r.class, Zmm | Mask) || matches!(r.class, Xmm | Ymm) && r.number >= 16
        }
        let mut key = Self {
            opcode: i.opcode,
            lock: i.lock,
            len: 0,
            words: [0; 7],
        };
        for o in i.operands {
            let (header, address) = match o {
                x86::Operand::Register(r) => {
                    if CLASSIFIED && wide(*r) {
                        return None;
                    }
                    (register(*r) << 8, None)
                }
                x86::Operand::Immediate(a) => (1, Some(a)),
                x86::Operand::Memory(m) => {
                    if CLASSIFIED && (m.width == 512 || m.index.is_some_and(wide)) {
                        return None;
                    }
                    (
                        2 | u64::from(m.base.is_some()) << 12
                            | u64::from(m.index.is_some()) << 13
                            | u64::from(m.segment.is_some()) << 14
                            | u64::from(m.scale) << 16
                            | u64::from(m.segment.unwrap_or(0)) << 24
                            | u64::from(m.width) << 32,
                        Some(&m.displacement),
                    )
                }
            };
            let Some(a) = address else {
                key.push(header)?;
                continue;
            };
            if !crate::elf::symbol_free(a) {
                return None;
            }
            let c = a.expression.constant;
            // Modifier uses bits 8..12 (currently 0..=8); bit 15 is free in both modes.
            let header = header | (a.modifier as u64) << 8;
            let wide = !CLASSIFIED && i64::try_from(c).is_err();
            key.push(if CLASSIFIED {
                header | (constant_class(c) as u64) << 48
            } else {
                header | u64::from(wide) << 15
            })?;
            if let x86::Operand::Memory(m) = o {
                key.push(m.base.map_or(0, register) | m.index.map_or(0, register) << 32)?;
            }
            if !CLASSIFIED {
                key.push(c as u64)?;
                if wide {
                    key.push((c >> 64) as u64)?;
                }
            }
        }
        Some(key)
    }
    fn push(&mut self, word: u64) -> Option<()> {
        *self.words.get_mut(usize::from(self.len))? = word;
        self.len += 1;
        Some(())
    }
}

/// An instruction by parts, as codegen holds one.
#[derive(Clone, Copy)]
pub(crate) struct Parts<'a> {
    pub(crate) opcode: x86::Opcode,
    pub(crate) operands: &'a [x86::Operand],
    pub(crate) lock: bool,
}
impl<'a> From<&'a x86::Instruction> for Parts<'a> {
    fn from(i: &'a x86::Instruction) -> Self {
        Self {
            opcode: i.opcode,
            operands: &i.operands,
            lock: i.lock,
        }
    }
}
impl Parts<'_> {
    pub(crate) fn instruction(self) -> x86::Instruction {
        x86::Instruction {
            opcode: self.opcode,
            operands: self.operands.to_vec(),
            lock: self.lock,
        }
    }
}

/// The encoding `encoded[start..end]` of a classified key, and the bytes
/// of up to three operand constants to patch in.
#[derive(Clone, Copy)]
pub(crate) struct Template {
    pub(crate) start: u32,
    pub(crate) end: u32,
    pub(crate) fields: [Field; 3],
}
/// `width` bytes at `offset` hold the constant of operand `operand`. A zero
/// width ends the list.
#[derive(Clone, Copy, Default)]
pub(crate) struct Field {
    pub(crate) operand: u8,
    pub(crate) offset: u8,
    pub(crate) width: u8,
}
impl Template {
    /// The template of `e`, encoded from `i` into `encoded[start..end]`.
    /// `None` when other constants of the same classes would not encode as
    /// patched: a constant the encoding does not hold, unless it is its
    /// class's only value.
    pub(crate) fn new(
        i: &x86::Instruction,
        e: &encode::Encoding<'_>,
        start: u32,
        end: u32,
    ) -> Option<Self> {
        let mut fields = [Field::default(); 3];
        if e.constants.len() > fields.len() {
            return None;
        }
        let mut held = 0u8;
        for (field, constant) in fields.iter_mut().zip(&e.constants) {
            let operand = i.operands.iter().position(|o| match o {
                x86::Operand::Immediate(a) => std::ptr::eq(a, constant.address),
                x86::Operand::Memory(m) => std::ptr::eq(&m.displacement, constant.address),
                x86::Operand::Register(_) => false,
            })?;
            held |= 1 << operand;
            *field = Field {
                operand: operand as u8,
                offset: constant.offset,
                width: constant.width,
            };
        }
        for (n, o) in i.operands.iter().enumerate() {
            let a = match o {
                x86::Operand::Immediate(a) => a,
                x86::Operand::Memory(m) => &m.displacement,
                x86::Operand::Register(_) => continue,
            };
            if held & 1 << n == 0 && !single_value_class(constant_class(a.expression.constant)) {
                return None;
            }
        }
        Some(Self { start, end, fields })
    }
}

pub(crate) fn check_instruction_features(
    instruction: &x86::Instruction,
    features: Features,
    source_features: Option<Features>,
) -> Result<(), String> {
    let required = if matches!(instruction.opcode, x86::Opcode::Evex(_)) {
        let mut required = x86::evex::form(instruction)
            .ok_or_else(|| format!("{} has no supported x86 operand form", instruction.opcode))?
            .requirements();
        let egpr = |r: x86::Register| r.class == x86::RegisterClass::Gpr && r.number >= 16;
        if instruction.operands.iter().any(|operand| match operand {
            x86::Operand::Register(r) => egpr(*r),
            x86::Operand::Memory(m) => m.base.into_iter().chain(m.index).any(egpr),
            x86::Operand::Immediate(_) => false,
        }) {
            required.apx_f = true;
            required.xsave = true;
            required.osxsave = true;
        }
        required
    } else {
        instruction.required_features()
    };
    // Most instructions require nothing. Comparing with NONE costs far less
    // than `contains`, which packs both sets into bits.
    if required == Features::NONE {
        return Ok(());
    }
    if !features.contains(required)
        || source_features.is_some_and(|features| !features.contains(required))
    {
        return Err(format!(
            "{} requires x86 target features: {}",
            instruction.opcode,
            required.names().collect::<Vec<_>>().join(",")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::x86::{Address, Modifier};

    #[test]
    fn concrete_key_does_not_overlap_modifier_and_wide_constant_flag() {
        let wide_none = x86::Instruction {
            opcode: x86::Opcode::Mov,
            operands: vec![x86::Operand::Immediate(Address {
                expression: keel_asm_ir::Expression {
                    constant: i128::from(u64::MAX),
                    ..Default::default()
                },
                modifier: Modifier::None,
            })],
            lock: false,
        };
        let narrow_tlsdesc = x86::Instruction {
            opcode: x86::Opcode::Mov,
            operands: vec![x86::Operand::Immediate(Address {
                expression: keel_asm_ir::Expression {
                    constant: 0,
                    ..Default::default()
                },
                modifier: Modifier::TlsDesc,
            })],
            lock: false,
        };
        let a = Concrete::of((&wide_none).into()).unwrap();
        let b = Concrete::of((&narrow_tlsdesc).into()).unwrap();
        assert_ne!(a.words[0], b.words[0]);
        assert_ne!(a, b);
    }
}
