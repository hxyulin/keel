//! Native x86-64 ELF assembler. Intel/AT&T source is parsed once into `keel-asm-ir`.
//! Parsed items are laid out until optimistic short branches fit their final layout.
mod arm;
mod chunk;
mod dwarf;
mod encode;
mod inputs;
mod metadata;
mod metrics;
mod relax;
mod reloc;
mod sections;
pub(crate) mod source;
mod symbolic;
use crate::Error;
use crate::fxhash::{FxHashMap, FxHashSet, FxHasher};
pub use chunk::{ChunkEncoder, EncodedChunk};
pub use inputs::BinaryInputResolver;
pub(crate) use inputs::unavailable as unavailable_input;
pub use keel_asm_ir::x86::{CpuLevel, Features, Syntax};
use keel_asm_ir::{
    Directive, Expression, Item, Program,
    x86::{self, Address, Modifier},
};
use keel_util::string_table::StringTable;
pub use metrics::{
    BranchEncoding, EncodingRegion, EncodingReport, EncodingSection, RegionKind, RelocationField,
};
use object::elf;
use object::write::{Comdat, Object, Relocation, SectionId, Symbol, SymbolId, SymbolSection};
use object::{
    Architecture, BinaryFormat, ComdatKind, Endianness, RelocationFlags, SectionFlags, SectionKind,
    SymbolFlags, SymbolKind, SymbolScope,
};
pub use reloc::RelocKind;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::hash::{Hash, Hasher};

struct Section {
    name: String,
    flags: u64,
    nobits: bool,
    entry_size: u64,
    group: Option<String>,
    section_type: u32,
    unique: Option<u64>,
    align: u64,
    data: Vec<u8>,
    size: u64,
}
#[derive(Clone)]
struct Sym {
    section: Option<usize>,
    value: u64,
    global: bool,
    local: bool,
    weak: bool,
    /// ELF `st_other` visibility: 1 internal, 2 hidden, 3 protected.
    visibility: u8,
    kind: SymbolKind,
    // Boxed: most symbols are plain labels, and one table entry exists per name.
    size: Option<Box<Expr>>,
    alias: Option<Box<Expr>>,
    common: Option<(u64, u64)>,
}
impl Sym {
    fn make_weak(&mut self) {
        self.weak = true;
        self.local = false;
        self.global = true;
    }
}

impl Default for Sym {
    fn default() -> Self {
        Self {
            section: None,
            value: 0,
            global: false,
            local: false,
            weak: false,
            visibility: 0,
            kind: SymbolKind::Unknown,
            size: None,
            alias: None,
            common: None,
        }
    }
}
/// An interned symbol name: an index into the names and symbol tables.
type SymId = u32;
type Names = StringTable<{ u32::MAX as usize }>;

fn name_hash(name: &str) -> u32 {
    let mut h = FxHasher::default();
    h.write(name.as_bytes());
    h.finish() as u32
}
/// A symbol expression over interned names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Expr {
    add: Option<SymId>,
    subtract: Option<SymId>,
    constant: i128,
}
impl Expr {
    fn constant(constant: i128) -> Self {
        Self {
            constant,
            ..Self::default()
        }
    }
    fn symbol(id: SymId) -> Self {
        Self {
            add: Some(id),
            ..Self::default()
        }
    }
    fn symbolic(&self) -> bool {
        self.add.is_some() || self.subtract.is_some()
    }
}
/// Symbols by interned id, in a dense table. Layout passes declare the same
/// names, so [`Self::clear`] keeps names and slots: a slot is visible once
/// declared in the current pass. Collection only interns names; the table
/// grows to cover them when layout first declares a symbol.
struct Symbols {
    names: Names,
    table: Vec<Sym>,
    /// The pass that last declared each slot. Passes count from one, so a
    /// zero (new) slot is undeclared.
    declared: Vec<u32>,
    pass: u32,
    len: usize,
}
impl Default for Symbols {
    fn default() -> Self {
        Self {
            names: Names::default(),
            table: Vec::new(),
            declared: Vec::new(),
            pass: 1,
            len: 0,
        }
    }
}
impl Symbols {
    fn len(&self) -> usize {
        self.len
    }
    fn intern(&mut self, name: &str) -> SymId {
        self.names.intern(name, name_hash).0
    }
    fn lookup(&self, name: &str) -> Option<SymId> {
        self.names.get(name, name_hash)
    }
    fn name(&self, id: SymId) -> &str {
        self.names.name(id)
    }
    fn expr(&mut self, e: &Expression) -> Expr {
        Expr {
            add: e.add.as_deref().map(|n| self.intern(n)),
            subtract: e.subtract.as_deref().map(|n| self.intern(n)),
            constant: e.constant,
        }
    }
    fn get(&self, id: SymId) -> Option<&Sym> {
        let i = id as usize;
        (self.declared.get(i) == Some(&self.pass)).then(|| &self.table[i])
    }
    fn get_mut(&mut self, id: SymId) -> Option<&mut Sym> {
        let i = id as usize;
        (self.declared.get(i) == Some(&self.pass)).then(|| &mut self.table[i])
    }
    /// The symbol, declared with default attributes on first use.
    fn entry(&mut self, id: SymId) -> &mut Sym {
        let i = id as usize;
        if i >= self.table.len() {
            self.table.resize_with(self.names.len(), Sym::default);
            self.declared.resize(self.names.len(), 0);
        }
        if self.declared[i] != self.pass {
            self.declared[i] = self.pass;
            self.table[i] = Sym::default();
            self.len += 1;
        }
        &mut self.table[i]
    }
    fn insert(&mut self, id: SymId, sym: Sym) {
        *self.entry(id) = sym;
    }
    /// Declared symbols in id order.
    fn iter(&self) -> impl Iterator<Item = (SymId, &Sym)> {
        self.table
            .iter()
            .zip(&self.declared)
            .enumerate()
            .filter(|&(_, (_, &pass))| pass == self.pass)
            .map(|(id, (sym, _))| (id as SymId, sym))
    }
    fn values(&self) -> impl Iterator<Item = &Sym> {
        self.iter().map(|(_, sym)| sym)
    }
    /// Begin the next pass with no symbols declared.
    fn clear(&mut self) {
        self.pass += 1;
        self.len = 0;
    }
}
impl std::ops::Index<SymId> for Symbols {
    type Output = Sym;
    fn index(&self, id: SymId) -> &Sym {
        self.get(id).expect("no such symbol")
    }
}
enum AlignFill {
    Default,
    Byte(u8),
    Nop,
}
struct Fix {
    section: usize,
    offset: u64,
    width: u8,
    modifier: Modifier,
    right_shift: Option<u8>,
    expr: Expr,
    kind: u32,
    line: usize,
}
struct Space {
    section: usize,
    offset: u64,
    expression: x86::expression::Expr,
    line: usize,
    element_size: u8,
    negative_is_zero: bool,
}
#[derive(Default)]
struct Assembler {
    metrics: Option<metrics::Collector>,
    arm: Option<crate::TargetFeatures>,
    sections: Vec<Section>,
    symbols: Symbols,
    /// Aliases declared so far in this pass.
    aliases: usize,
    fixes: Vec<Fix>,
    current: usize,
    previous: Option<usize>,
    section_stack: Vec<usize>,
    cfi: Option<metadata::Frame>,
    frames: Vec<metadata::Frame>,
    debug: dwarf::Debug,
    source_files: Vec<Vec<u8>>,
    addrsig: Option<Vec<String>>,
    leb_widths: Vec<usize>,
    lebs: Vec<(usize, u64, Expr, bool, usize)>,
    space_widths: Vec<u64>,
    spaces: Vec<Space>,
    pref_powers: Vec<u32>,
    /// Section sizes from the previous layout pass, which declares the same
    /// sections in the same order: reserve them instead of regrowing.
    size_hints: Vec<u64>,
    prefs: Vec<(usize, u64, u64, u32, SymId, usize)>,
    /// Sections by a hash of name, group, unique ID and retain flag, in
    /// declaration order. Hashes may collide, so each match is rechecked.
    section_index: FxHashMap<u64, Vec<usize>>,
}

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

fn promoted_instruction(instruction: &x86::Instruction) -> Cow<'_, x86::Instruction> {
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

fn concrete_operands(instruction: &x86::Instruction) -> bool {
    instruction.operands.iter().all(|operand| match operand {
        x86::Operand::Register(_) => true,
        x86::Operand::Immediate(address) => symbol_free(address),
        x86::Operand::Memory(memory) => symbol_free(&memory.displacement),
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
struct Concrete {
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
    fn of(i: Parts<'_>) -> Option<Self> {
        Self::key::<false>(i)
    }
    /// The classified key, as [`Self::of`]. Also `None` for EVEX forms,
    /// which scale displacements by the operand size, and instructions with
    /// more operands than a [`Field`] names.
    fn classified(i: Parts<'_>) -> Option<Self> {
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
            if !symbol_free(a) {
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
struct Parts<'a> {
    opcode: x86::Opcode,
    operands: &'a [x86::Operand],
    lock: bool,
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
    fn instruction(self) -> x86::Instruction {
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
struct Template {
    start: u32,
    end: u32,
    fields: [Field; 3],
}
/// `width` bytes at `offset` hold the constant of operand `operand`. A zero
/// width ends the list.
#[derive(Clone, Copy, Default)]
struct Field {
    operand: u8,
    offset: u8,
    width: u8,
}
impl Template {
    /// The template of `e`, encoded from `i` into `encoded[start..end]`.
    /// `None` when other constants of the same classes would not encode as
    /// patched: a constant the encoding does not hold, unless it is its
    /// class's only value.
    fn new(i: &x86::Instruction, e: &encode::Encoding<'_>, start: u32, end: u32) -> Option<Self> {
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

fn check_instruction_features(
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

/// One x86-64 ELF assembly: the initial source dialect, the permitted
/// features and `.incbin` resolution. The `assemble_*` functions are
/// shorthands for common requests.
pub struct Request<'r, 'a> {
    syntax: Syntax,
    features: Features,
    resolver: Option<&'r mut BinaryInputResolver<'a>>,
}

impl fmt::Debug for Request<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("syntax", &self.syntax)
            .field("features", &self.features)
            .field("binary_inputs", &self.resolver.is_some())
            .finish()
    }
}

impl<'r, 'a> Request<'r, 'a> {
    /// Intel syntax, and `.incbin` reports a missing resolver.
    pub fn new(features: Features) -> Self {
        Self {
            syntax: Syntax::Intel,
            features,
            resolver: None,
        }
    }

    /// The initial dialect of source text. In-source syntax directives
    /// override it.
    pub fn syntax(mut self, syntax: Syntax) -> Self {
        self.syntax = syntax;
        self
    }

    /// Resolve `.incbin` names. The resolver owns path lookup and I/O;
    /// resolved bytes are retained before layout begins.
    pub fn binary_inputs(mut self, resolver: &'r mut BinaryInputResolver<'a>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    fn items(
        self,
        metrics: bool,
        fill: impl FnOnce(&mut Items, &mut BinaryInputResolver<'_>) -> Result<(), Error>,
    ) -> Result<Items, Error> {
        let mut items = Items::new(self.features);
        items.parser = x86::SourceParser::new(self.syntax);
        items.register_aliases = source::RegisterAliases::new(self.syntax == Syntax::Att);
        items.preprocessor.set_syntax(self.syntax);
        items.metrics = metrics.then(Vec::new);
        let mut unavailable = inputs::unavailable;
        fill(&mut items, self.resolver.unwrap_or(&mut unavailable))?;
        items.finish()
    }

    fn source_items(self, source: &str, metrics: bool) -> Result<Items, Error> {
        self.items(metrics, |items, resolver| items.parse(source, 1, resolver))
    }

    fn program_items(self, program: &Program, metrics: bool) -> Result<Items, Error> {
        self.items(metrics, |items, resolver| {
            items.entries.reserve(program.items.len());
            for (index, item) in program.items.iter().enumerate() {
                match item {
                    Item::Text(source) => items.parse(source, index + 1, resolver)?,
                    Item::X86Source(source) => items.scoped_source(source, index + 1, resolver)?,
                    Item::X86Instruction(i) => items.x86_instruction(i, index + 1),
                    item => items.item(item.clone(), index + 1),
                }
            }
            Ok(())
        })
    }

    /// Assemble source as a Linux relocatable ELF64 object.
    ///
    /// # Errors
    /// Returns an error for unresolved inputs, invalid ranges, or invalid assembly.
    pub fn assemble(self, source: &str) -> Result<Vec<u8>, Error> {
        assemble_items(self.source_items(source, false)?)
    }

    /// Consume x86 instructions and shared directives. Diagnostic positions
    /// refer to program items; positions inside explicit text refer to its
    /// source lines.
    ///
    /// # Errors
    /// Returns an error for unresolved inputs, invalid ranges, or an invalid program.
    pub fn assemble_program(self, program: &Program) -> Result<Vec<u8>, Error> {
        assemble_items(self.program_items(program, false)?)
    }

    /// [`Self::assemble`], also reporting the final encoding layout.
    ///
    /// The returned object is byte-identical to ordinary assembly. Metrics
    /// distinguish parsed instructions from alignment and data, including data
    /// in executable sections. Relocation fields contain object bytes, not
    /// linked addresses.
    ///
    /// # Errors
    /// Returns the same parse, feature, layout and relocation errors as object assembly.
    pub fn assemble_with_metrics(self, source: &str) -> Result<(Vec<u8>, EncodingReport), Error> {
        assemble_metrics(self.source_items(source, true)?)
    }

    /// [`Self::assemble_program`], also reporting the final encoding layout.
    ///
    /// # Errors
    /// Returns an error for invalid instructions, directives, features or layout.
    pub fn assemble_program_with_metrics(
        self,
        program: &Program,
    ) -> Result<(Vec<u8>, EncodingReport), Error> {
        assemble_metrics(self.program_items(program, true)?)
    }
}

/// Assemble x86 source (initially Intel) as a Linux relocatable ELF64 object.
pub fn assemble_object(source: &str) -> Result<Vec<u8>, Error> {
    assemble_object_with_features(source, x86::Features::default())
}
pub fn assemble_object_with_features(
    source: &str,
    features: x86::Features,
) -> Result<Vec<u8>, Error> {
    Request::new(features).assemble(source)
}
/// Assemble source with an explicit initial dialect. In-source syntax directives
/// override this selection. Existing APIs retain their Intel default.
pub fn assemble_object_with_syntax_and_features(
    source: &str,
    syntax: Syntax,
    features: x86::Features,
) -> Result<Vec<u8>, Error> {
    Request::new(features).syntax(syntax).assemble(source)
}
/// See [`Request::assemble_program`].
pub fn assemble_program_object(program: &Program) -> Result<Vec<u8>, Error> {
    assemble_program_object_with_features(program, x86::Features::default())
}
pub fn assemble_program_object_with_features(
    program: &Program,
    features: x86::Features,
) -> Result<Vec<u8>, Error> {
    Request::new(features).assemble_program(program)
}

fn assemble_metrics(mut items: Items) -> Result<(Vec<u8>, EncodingReport), Error> {
    let mut report = EncodingReport::default();
    let object =
        assemble_items_inner::<false>(&mut items, &mut Profile::default(), Some(&mut report))?;
    Ok((object, report))
}

/// Stateful validation of compiler-owned scoped source fragments.
/// Shares GNU preprocessing, syntax, register aliases and numeric labels across
/// fragments; forward symbols remain symbolic until final object assembly.
pub struct SourceValidator {
    items: Items,
}
impl fmt::Debug for SourceValidator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceValidator").finish_non_exhaustive()
    }
}
impl SourceValidator {
    pub fn new() -> Self {
        let mut items = Items::new(x86::Features::all_known());
        items.source_validation = true;
        Self { items }
    }
    /// Validate expanded instructions under this fragment's permissions.
    ///
    /// # Errors
    /// Returns syntax, preprocessing, or instruction feature errors.
    pub fn push(&mut self, source: &keel_asm_ir::X86Source) -> Result<(), Error> {
        self.items
            .scoped_source(source, 1, &mut inputs::unavailable)
    }
    /// Finish numeric-local-label validation after the last fragment.
    ///
    /// # Errors
    /// Returns unresolved numeric-local-label errors.
    pub fn finish(self) -> Result<(), Error> {
        self.items.finish().map(|_| ())
    }
}
impl Default for SourceValidator {
    fn default() -> Self {
        Self::new()
    }
}

/// A symbol name interned by a [`ProgramAssembler`], valid in that
/// assembly only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SymbolKey(SymId);

/// Incremental form of [`assemble_program_object_with_features`]: programs
/// pushed in order assemble exactly like their concatenation, with the same
/// item positions in diagnostics. Each chunk is consumed as it arrives, so a
/// whole module's structured program never needs to be resident at once.
pub struct ProgramAssembler {
    items: Items,
    next_line: usize,
    error: Option<Error>,
}

impl fmt::Debug for ProgramAssembler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProgramAssembler")
            .field("entries", &self.items.entries.len())
            .field("encoded_bytes", &self.items.encoded.len())
            .field("next_line", &self.next_line)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}
impl ProgramAssembler {
    pub fn new(features: x86::Features) -> Self {
        Self {
            items: Items::new(features),
            next_line: 1,
            error: None,
        }
    }
    /// Feature permissions for typed instructions and worker-encoded chunks.
    pub fn features(&self) -> x86::Features {
        self.items.features
    }
    pub(crate) fn new_aarch64(features: crate::TargetFeatures) -> Self {
        let mut out = Self::new(x86::Features::default());
        out.items.arm = Some(features);
        out
    }
    pub fn push(&mut self, program: Program) {
        self.push_with_binary_inputs(program, &mut inputs::unavailable);
    }

    /// Push a chunk with explicit `.incbin` resolution. Names already resolved
    /// by earlier chunks retain their original bytes.
    /// Errors are retained and returned by [`Self::finish`].
    pub fn push_with_binary_inputs(
        &mut self,
        program: Program,
        resolver: &mut BinaryInputResolver<'_>,
    ) {
        for item in program.items {
            if self.error.is_some() {
                break;
            }
            if let Item::X86Instruction(instruction) = item {
                self.items.x86_instruction(&instruction, self.next_line);
                self.next_line += 1;
            } else {
                self.push_item(item, resolver);
            }
        }
    }
    /// Push one item as the next of the program pushed so far, with
    /// explicit `.incbin` resolution as [`Self::push_with_binary_inputs`].
    pub fn push_item_with_binary_inputs(
        &mut self,
        item: Item,
        resolver: &mut BinaryInputResolver<'_>,
    ) {
        if self.error.is_none() {
            self.push_item(item, resolver);
        }
    }

    fn push_item(&mut self, item: Item, resolver: &mut BinaryInputResolver<'_>) {
        let items = &mut self.items;
        let line = self.next_line;
        self.next_line += 1;
        let result = match item {
            Item::Text(source) => items.parse(&source, line, resolver),
            Item::X86Source(source) => items.scoped_source(&source, line, resolver),
            Item::X86Instruction(i) => {
                items.x86_instruction(&i, line);
                Ok(())
            }
            item => {
                items.item(item, line);
                Ok(())
            }
        };
        if let Err(e) = result {
            self.error = Some(e);
        }
    }
    /// Push an x86 instruction by its parts as the next item, as
    /// [`Self::push_item_with_binary_inputs`] would push it as
    /// [`Item::X86Instruction`], without building it.
    pub fn push_x86_instruction(
        &mut self,
        opcode: x86::Opcode,
        operands: &[x86::Operand],
        lock: bool,
    ) {
        if self.error.is_some() {
            return;
        }
        let line = self.next_line;
        self.next_line += 1;
        let parts = Parts {
            opcode,
            operands,
            lock,
        };
        self.items.x86_parts::<false>(parts, None, line);
    }
    /// The symbol named `name` in this assembly.
    pub fn symbol(&mut self, name: &str) -> SymbolKey {
        SymbolKey(self.items.symbols.intern(name))
    }
    /// Push a label as the next item, as [`Item::Label`] of its name.
    pub fn push_label(&mut self, symbol: SymbolKey) {
        if self.error.is_some() {
            return;
        }
        let line = line32(self.next_line);
        self.next_line += 1;
        self.items.push(Entry::Label {
            sym: symbol.0,
            line,
        });
    }
    /// Push `jmp`, `jcc` or `call` to `target` with `modifier` as the next
    /// item, as [`Self::push_x86_instruction`] would push it with one
    /// immediate operand naming `target`.
    ///
    /// # Panics
    /// Panics for any other opcode.
    pub fn push_x86_branch(
        &mut self,
        opcode: x86::Opcode,
        target: SymbolKey,
        modifier: x86::Modifier,
    ) {
        assert!(
            matches!(
                opcode,
                x86::Opcode::Jmp | x86::Opcode::Jcc(_) | x86::Opcode::Call
            ),
            "{opcode:?} is not a branch"
        );
        if self.error.is_some() {
            return;
        }
        let line = self.next_line;
        self.next_line += 1;
        self.items
            .x86_branch::<false>(opcode, target.0, modifier, line);
    }
    pub fn finish(self) -> Result<Vec<u8>, Error> {
        match self.error {
            Some(e) => Err(e),
            None => assemble_items(self.items.finish()?),
        }
    }
}

/// One layout unit, kept to 16 bytes. Diagnostics use `line`.
enum Entry {
    /// Consecutive symbol-free instructions, encoded once at collection: their
    /// bytes are `encoded[previous run end..end]`. `line` is the first one's;
    /// only it can fail layout, as the section cannot change within a run.
    Encoded {
        end: u32,
        line: u32,
    },
    /// An instruction with symbolic operands: `symbolic.entries[index]`.
    Symbolic {
        index: u32,
        line: u32,
    },
    Label {
        sym: SymId,
        line: u32,
    },
    /// A literal data operand, decoded once. Keep bytes rather
    /// than i128 so this variant does not increase Entry's alignment or size.
    LiteralData {
        bytes: [u8; 8],
        width: u8,
        line: u32,
    },
    /// Keep common typed locations inline. Larger file numbers use Item.
    Loc {
        file: u16,
        source_line: u32,
        column: u32,
        prologue_end: bool,
        line: u32,
    },
    /// Directive lines from explicit text (`texts[index]`), applied in order.
    Text {
        index: u32,
        line: u32,
    },
    Align {
        power: u8,
        line: u32,
    },
    /// A register-only CFI directive, packed by [`pack_cfi`].
    Cfi {
        op: u8,
        register: u8,
        value: u64,
        line: u32,
    },
    /// ELF STT_FUNC when `function`, otherwise STT_OBJECT.
    Type {
        sym: SymId,
        function: bool,
        line: u32,
    },
    /// `sizes[index]`: a symbol and its size expression.
    Size {
        index: u32,
        line: u32,
    },
    ArmWord {
        index: u32,
        line: u32,
    },
    /// Any other shared item: `items[index]`.
    Item {
        index: u32,
        line: u32,
    },
}
const _: () = assert!(std::mem::size_of::<Entry>() == 16);
/// A register-only CFI directive as an operation, register and value.
fn pack_cfi(c: &keel_asm_ir::Cfi) -> Option<(u8, u8, u64)> {
    use keel_asm_ir::Cfi;
    Some(match *c {
        Cfi::Start => (0, 0, 0),
        Cfi::End => (1, 0, 0),
        Cfi::DefCfaOffset(n) => (2, 0, n),
        Cfi::DefCfaRegister(r) => (3, r, 0),
        Cfi::DefCfa { register, offset } => (4, register, offset),
        Cfi::Offset { register, offset } => (5, register, offset as u64),
        Cfi::Restore(register) => (6, register, 0),
        Cfi::Personality(_) | Cfi::Lsda(_) => return None,
    })
}
fn unpack_cfi(op: u8, register: u8, value: u64) -> keel_asm_ir::Cfi {
    use keel_asm_ir::Cfi;
    match op {
        0 => Cfi::Start,
        1 => Cfi::End,
        2 => Cfi::DefCfaOffset(value),
        3 => Cfi::DefCfaRegister(register),
        4 => Cfi::DefCfa {
            register,
            offset: value,
        },
        6 => Cfi::Restore(register),
        _ => Cfi::Offset {
            register,
            offset: value as i64,
        },
    }
}
fn line32(line: usize) -> u32 {
    // Diagnostics only; no input has four billion items or lines.
    u32::try_from(line).unwrap_or(u32::MAX)
}
fn index32(len: usize) -> u32 {
    u32::try_from(len).expect("assembly input exceeds 4 GiB")
}
/// Layout input. Most instructions in ordinary assembly are symbol-free and
/// encode identically on every relaxation pass; retaining their parsed
/// operands for each pass would cost far more than their bytes. Symbolic
/// instructions keep a cached encoding and a compact operand record.
struct Items {
    metrics: Option<Vec<x86::Instruction>>,
    arm: Option<crate::TargetFeatures>,
    arm_words: Vec<crate::parser::elf::Word>,
    entries: Vec<Entry>,
    encoded: Vec<u8>,
    symbolic: symbolic::Cache,
    texts: Vec<Box<str>>,
    sizes: Vec<(SymId, Expr)>,
    items: Vec<Item>,
    /// Names interned during collection; layout passes extend and reuse it.
    symbols: Symbols,
    features: x86::Features,
    parser: x86::SourceParser,
    locals: source::Locals,
    register_aliases: source::RegisterAliases,
    binary_inputs: inputs::Cache,
    preprocessor: crate::parser::preprocess::Processor,
    // Parse errors anywhere take precedence over feature errors.
    unsupported: Option<Error>,
    parsed: usize,
    source_validation: bool,
    source_features: Option<x86::Features>,
    /// Byte ranges in `encoded` of symbol-free instructions already encoded,
    /// keyed before EVEX promotion. Every entry passed the feature check; the
    /// bytes depend only on the instruction value, including its selected
    /// encoding form.
    encodings: FxHashMap<Concrete, (u32, u32)>,
    /// The same encodings by classified key. The feature check reads no
    /// constants outside EVEX forms, which have no classified key.
    templates: FxHashMap<Concrete, Template>,
    /// A worker sends its output bytes away but keeps bytes named by its cache.
    cache_bytes: Vec<u8>,
}
impl Items {
    fn new(features: x86::Features) -> Self {
        Self {
            metrics: None,
            arm: None,
            arm_words: Vec::new(),
            entries: Vec::new(),
            encoded: Vec::new(),
            symbolic: symbolic::Cache::default(),
            texts: Vec::new(),
            sizes: Vec::new(),
            items: Vec::new(),
            symbols: Symbols::default(),
            features,
            parser: x86::SourceParser::default(),
            locals: source::Locals::default(),
            register_aliases: source::RegisterAliases::default(),
            binary_inputs: inputs::Cache::default(),
            preprocessor: crate::parser::preprocess::Processor::default(),
            unsupported: None,
            parsed: 0,
            source_validation: false,
            source_features: None,
            encodings: FxHashMap::default(),
            templates: FxHashMap::default(),
            cache_bytes: Vec::new(),
        }
    }
    fn scoped_source(
        &mut self,
        source: &keel_asm_ir::X86Source,
        line: usize,
        resolver: &mut BinaryInputResolver<'_>,
    ) -> Result<(), Error> {
        source
            .features
            .validate()
            .map_err(|e| Error::new(line, e))?;
        let previous = self.source_features.replace(source.features);
        let result = self.parse(&source.text, line, resolver);
        self.source_features = previous;
        result.map_err(|e| Error::new(e.line, format!("{}: {}", source.owner, e.message)))?;
        if let Some(error) = &mut self.unsupported {
            error.message = format!("{}: {}", source.owner, error.message);
            return Err(error.clone());
        }
        Ok(())
    }
    fn parse(
        &mut self,
        source: &str,
        first: usize,
        resolver: &mut BinaryInputResolver<'_>,
    ) -> Result<(), Error> {
        let machine = if self.arm.is_some() {
            source::Machine::Aarch64
        } else {
            source::Machine::X86
        };
        let mut statements = source::statements(source, machine).map_err(|mut e| {
            e.line += first - 1;
            e
        })?;
        for statement in &mut statements {
            statement.line += first - 1;
        }
        // Move syntax state out while the callback collects directly into self.
        let mut parser = std::mem::take(&mut self.parser);
        let mut preprocessor = std::mem::take(&mut self.preprocessor);
        let result = preprocessor.expand_statements(&statements, machine, &mut |statement| {
            if statement.text.is_empty() {
                return Ok(());
            }
            let line = statement.line;
            let source = self.locals.rewrite(&statement.text, line)?;
            if let Some(features) = self.arm {
                return arm::statement(self, &source, features, line, resolver)
                    .map_err(|e| statement.error(e));
            }
            let Some(source) = self
                .register_aliases
                .rewrite(&source)
                .map_err(|e| Error::new(line, e))?
            else {
                return Ok(());
            };
            let mut input_error = None;
            parser
                .parse_with(&source, |_, item| match item {
                    x86::SourceItem::Instruction(mut i) => {
                        self.capture_dot(&mut i, line);
                        self.x86_instruction(&i, line);
                    }
                    x86::SourceItem::Label(name) => {
                        let sym = self.symbols.intern(&name);
                        self.push(Entry::Label {
                            sym,
                            line: line32(line),
                        })
                    }
                    x86::SourceItem::Text(text) => {
                        if let Err(error) = self.directive(text, line, resolver) {
                            input_error = Some(Error::new(line, error));
                        }
                    }
                })
                .map_err(|e| statement.error(e.strip_prefix("line 1: ").unwrap_or(&e)))?;
            input_error.map_or(Ok(()), Err)
        });
        self.parser = parser;
        self.preprocessor = preprocessor;
        result
    }
    /// Replace `.` in the operands with a label before the instruction.
    fn capture_dot(&mut self, i: &mut x86::Instruction, line: usize) {
        let mut label = None;
        for operand in &mut i.operands {
            let expression = match operand {
                x86::Operand::Immediate(address) => &mut address.expression,
                x86::Operand::Memory(memory) => &mut memory.displacement.expression,
                _ => continue,
            };
            for name in [&mut expression.add, &mut expression.subtract] {
                if name.as_deref() == Some(".") {
                    let label = label
                        .get_or_insert_with(|| format!(".Lkeel.operand.{}", self.entries.len()));
                    *name = Some(label.clone());
                }
            }
        }
        if let Some(label) = label {
            self.item(Item::Label(label), line);
        }
    }
    /// Collect a source directive, resolving `.incbin`.
    fn directive(
        &mut self,
        text: &str,
        line: usize,
        resolver: &mut BinaryInputResolver<'_>,
    ) -> Result<(), String> {
        // Binary contents do not carry instruction permissions.
        // Resolution and range validation belong to object assembly.
        if self.source_validation && text.split_whitespace().next() == Some(".incbin") {
            return Ok(());
        }
        if let Some(bytes) = self.binary_inputs.include(text, resolver)? {
            self.item(Item::Directive(Directive::Bytes(bytes)), line);
            return Ok(());
        }
        let line = line32(line);
        let entry = if let Some((bytes, width)) = literal_data(text) {
            Entry::LiteralData { bytes, width, line }
        } else {
            self.texts.push(text.into());
            Entry::Text {
                index: index32(self.texts.len() - 1),
                line,
            }
        };
        self.push(entry);
        Ok(())
    }
    fn push(&mut self, entry: Entry) {
        self.parsed += 1;
        self.entries.push(entry);
    }
    /// A shared non-instruction item, stored compactly where common.
    fn item(&mut self, item: Item, line: usize) {
        let line = line32(line);
        let entry = match item {
            Item::Label(name) => Entry::Label {
                sym: self.symbols.intern(&name),
                line,
            },
            Item::Directive(Directive::Loc {
                file,
                line: source_line,
                column,
                prologue_end,
            }) if let Ok(file) = u16::try_from(file) => Entry::Loc {
                file,
                source_line,
                column,
                prologue_end,
                line,
            },
            Item::Directive(Directive::Integer {
                width: width @ (1 | 2 | 4 | 8),
                expression:
                    Expression {
                        add: None,
                        subtract: None,
                        constant,
                    },
                got: false,
            }) => Entry::LiteralData {
                bytes: (constant as u64).to_le_bytes(),
                width,
                line,
            },
            Item::Directive(Directive::Align(power)) => Entry::Align { power, line },
            Item::Directive(Directive::Cfi(cfi))
                if let Some((op, register, value)) = pack_cfi(&cfi) =>
            {
                Entry::Cfi {
                    op,
                    register,
                    value,
                    line,
                }
            }
            Item::Directive(Directive::ElfType { name, function }) => Entry::Type {
                sym: self.symbols.intern(&name),
                function,
                line,
            },
            Item::Directive(Directive::Size { name, expression }) => {
                let e = self.symbols.expr(&expression);
                self.sizes.push((self.symbols.intern(&name), e));
                Entry::Size {
                    index: index32(self.sizes.len() - 1),
                    line,
                }
            }
            item => {
                self.items.push(item);
                Entry::Item {
                    index: index32(self.items.len() - 1),
                    line,
                }
            }
        };
        self.push(entry);
    }
    fn x86_instruction(&mut self, source: &x86::Instruction, line: usize) {
        self.x86_parts::<false>(source.into(), Some(source), line);
    }
    /// [`Self::x86_instruction`] of `parts`, which `instruction` holds if
    /// given.
    fn x86_parts<const WORKER: bool>(
        &mut self,
        parts: Parts<'_>,
        instruction: Option<&x86::Instruction>,
        line: usize,
    ) {
        if WORKER
            && !parts.lock
            && matches!(
                parts.opcode,
                x86::Opcode::Jmp | x86::Opcode::Jcc(_) | x86::Opcode::Call
            )
            && let [x86::Operand::Immediate(address)] = parts.operands
            && let Expression {
                add: Some(name),
                subtract: None,
                constant: 0,
            } = &address.expression
        {
            let target = self.symbols.intern(name);
            self.x86_branch::<true>(parts.opcode, target, address.modifier, line);
            return;
        }
        // An instruction of the same key passed the feature check under the
        // same target features. A scoped source can only narrow them, so only
        // there does a cached instruction need its promotion and check again.
        let concrete = match self.metrics {
            None => Concrete::of(parts),
            Some(_) => None,
        };
        let scoped = self.source_features.is_some();
        if !scoped && self.cached::<WORKER>(concrete.as_ref(), parts, line) {
            return;
        }
        let owned;
        let source = match instruction {
            Some(i) => i,
            None => {
                owned = parts.instruction();
                &owned
            }
        };
        let promoted = promoted_instruction(source);
        let i = promoted.as_ref();
        self.check_features(i, line);
        if let Some(instructions) = &mut self.metrics {
            instructions.push(i.clone());
            let index = self.symbolic.push::<false>(i, &mut self.symbols);
            self.push(Entry::Symbolic {
                index,
                line: line32(line),
            });
            return;
        }
        if scoped && self.cached::<WORKER>(concrete.as_ref(), parts, line) {
            return;
        }
        let start = index32(self.encoded.len());
        match self.encode(i, line) {
            Some(template) => {
                let end = index32(self.encoded.len());
                if let Some(key) = concrete {
                    let (start, end) = self.cache_range::<WORKER>(start, end);
                    self.encodings.insert(key, (start, end));
                    if let (Some(key), Some(mut template)) = (Concrete::classified(parts), template)
                    {
                        template.start = start;
                        template.end = end;
                        self.templates.insert(key, template);
                    }
                }
            }
            None => {
                let index = self.symbolic.push::<WORKER>(i, &mut self.symbols);
                self.push(Entry::Symbolic {
                    index,
                    line: line32(line),
                });
            }
        }
    }
    /// [`Self::x86_instruction`] of `opcode` (`jmp`, `jcc` or `call`) with
    /// one immediate operand naming `target` with `modifier`.
    fn x86_branch<const WORKER: bool>(
        &mut self,
        opcode: x86::Opcode,
        target: SymId,
        modifier: x86::Modifier,
        line: usize,
    ) {
        // Branches need no feature and do not promote; collection for
        // metrics keeps whole instructions.
        if !WORKER
            && (self.metrics.is_some()
                || self.source_features.is_some()
                || opcode.required_features() != Features::NONE)
        {
            let name = self.symbols.name(target).to_owned();
            let operand = x86::Operand::Immediate(x86::Address {
                expression: keel_asm_ir::Expression::symbol(name),
                modifier,
            });
            let i = x86::Instruction {
                opcode,
                operands: vec![operand],
                lock: false,
            };
            return self.x86_instruction(&i, line);
        }
        let index = self
            .symbolic
            .push_branch::<WORKER>(opcode, target, modifier);
        self.push(Entry::Symbolic {
            index,
            line: line32(line),
        });
    }
    /// Append the cached encoding of `source`, if there is one, from its key
    /// or else its classified key with its constants patched in.
    fn cached<const WORKER: bool>(
        &mut self,
        key: Option<&Concrete>,
        source: Parts<'_>,
        line: usize,
    ) -> bool {
        let Some(key) = key else {
            return false;
        };
        if self.unsupported.is_some() {
            return false;
        }
        if let Some(&(start, end)) = self.encodings.get(key) {
            self.append_cached::<WORKER>(start, end);
            self.extend_run(line);
            return true;
        }
        let Some(&t) = Concrete::classified(source).and_then(|key| self.templates.get(&key)) else {
            return false;
        };
        let at = self.encoded.len();
        self.append_cached::<WORKER>(t.start, t.end);
        for f in t.fields.iter().take_while(|f| f.width != 0) {
            let constant = match &source.operands[usize::from(f.operand)] {
                x86::Operand::Immediate(a) => a.expression.constant,
                x86::Operand::Memory(m) => m.displacement.expression.constant,
                x86::Operand::Register(_) => unreachable!("a field holds an address constant"),
            };
            let (offset, width) = (at + usize::from(f.offset), usize::from(f.width));
            self.encoded[offset..offset + width].copy_from_slice(&constant.to_le_bytes()[..width]);
        }
        if cfg!(debug_assertions) {
            let source = source.instruction();
            let i = promoted_instruction(&source);
            let encoding = encode::encode(&i, false).map(|e| e.bytes.into_vec());
            assert_eq!(
                encoding.as_deref(),
                Ok(&self.encoded[at..]),
                "patched encoding of {source:?}"
            );
        }
        let (start, end) = self.cache_range::<WORKER>(index32(at), index32(self.encoded.len()));
        self.encodings.insert(key.clone(), (start, end));
        self.extend_run(line);
        true
    }
    fn append_cached<const WORKER: bool>(&mut self, start: u32, end: u32) {
        let range = start as usize..end as usize;
        if WORKER {
            self.encoded.extend_from_slice(&self.cache_bytes[range]);
        } else {
            self.encoded.extend_from_within(range);
        }
    }
    fn cache_range<const WORKER: bool>(&mut self, start: u32, end: u32) -> (u32, u32) {
        if WORKER {
            let at = index32(self.cache_bytes.len());
            self.cache_bytes
                .extend_from_slice(&self.encoded[start as usize..end as usize]);
            (at, index32(self.cache_bytes.len()))
        } else {
            (start, end)
        }
    }
    fn check_features(&mut self, i: &x86::Instruction, line: usize) {
        if let Err(message) = check_instruction_features(i, self.features, self.source_features) {
            self.unsupported
                .get_or_insert_with(|| Error::new(line, message));
        }
    }
    /// Encode a symbol-free instruction into the current run, if possible,
    /// and give its [`Template`] if it has one. Otherwise the caller retains
    /// it for per-pass layout.
    fn encode(&mut self, i: &x86::Instruction, line: usize) -> Option<Option<Template>> {
        if self.unsupported.is_some() || !concrete_operands(i) {
            return None;
        }
        // Without a symbol nothing folds and no branch is short, so layout
        // would reencode exactly this. Failures are left for layout to report.
        let e = encode::encode(i, false).ok()?;
        if !e.fixups.is_empty() {
            return None;
        }
        let start = index32(self.encoded.len());
        self.encoded.extend_from_slice(&e.bytes);
        self.extend_run(line);
        let end = index32(self.encoded.len());
        Some(Template::new(i, &e, start, end))
    }
    /// Close the run of encoded bytes over the instruction just appended.
    fn extend_run(&mut self, line: usize) {
        self.parsed += 1;
        let end = index32(self.encoded.len());
        match self.entries.last_mut() {
            Some(Entry::Encoded { end: run, .. }) => *run = end,
            _ => self.entries.push(Entry::Encoded {
                end,
                line: line32(line),
            }),
        }
    }
    fn finish(mut self) -> Result<Self, Error> {
        // Layout encodes no new symbol-free instruction.
        self.encodings = FxHashMap::default();
        self.templates = FxHashMap::default();
        self.locals.finish()?;
        self.features
            .validate()
            .map_err(|message| Error::new(1, message))?;
        match self.unsupported {
            Some(e) => Err(e),
            None => Ok(self),
        }
    }
}
// Separate sign and radix without allocating diagnostics for the literal fast path.
fn literal_parts(text: &str) -> (bool, u32, &str) {
    let (negative, digits) = if let Some(s) = text.strip_prefix('-') {
        (true, s)
    } else {
        (false, text.strip_prefix('+').unwrap_or(text))
    };
    let (digits, radix) = crate::integer_radix(digits);
    (negative, radix, digits)
}

// `.octa` extends literal width without widening the shared expression model.
// Arithmetic retains the existing checked 64-bit-magnitude expression rules.
fn octa_value(text: &str) -> Result<u128, String> {
    let text = text.trim();
    let (negative, radix, digits) = literal_parts(text);
    if !digits.starts_with(['+', '-'])
        && let Ok(value) = u128::from_str_radix(digits, radix)
    {
        return Ok(if negative {
            value.wrapping_neg()
        } else {
            value
        });
    }
    x86::integer(text).map(|value| value as u128).map_err(|_| {
        ".octa requires a 128-bit integer literal or a checked constant expression".into()
    })
}

// ELF64 stores addends as signed words. GNU treats a full-width positive or
// negative integer spelling as the same 64-bit bit pattern, independently of
// the eventual relocation field width. Values wider than one word still fail.
fn relocation_addend(value: i128) -> Result<i64, String> {
    if (-i128::from(u64::MAX)..=i128::from(u64::MAX)).contains(&value) {
        Ok(value as u64 as i64)
    } else {
        Err("relocation addend exceeds 64 bits".into())
    }
}

fn symbol_free(a: &Address) -> bool {
    a.expression.add.is_none() && a.expression.subtract.is_none()
}

/// Parse a nonnegative integer directive operand.
fn num(s: &str) -> Result<u64, String> {
    u64::try_from(x86::integer(s)?).map_err(|_| "expected nonnegative integer".into())
}
/// The little-endian bytes of a GNU floating literal: decimal, optionally
/// behind a `0f`, `0d` or `0e` prefix, or `inf` and `nan`, rounded once to
/// the directive's precision.
fn float_bytes(text: &str, double: bool) -> Result<Vec<u8>, String> {
    let text = text.trim();
    let digits = ["0f", "0F", "0d", "0D", "0e", "0E"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        .unwrap_or(text);
    let invalid = |_| format!("invalid floating-point literal `{text}`");
    Ok(if double {
        digits
            .parse::<f64>()
            .map_err(invalid)?
            .to_le_bytes()
            .to_vec()
    } else {
        digits
            .parse::<f32>()
            .map_err(invalid)?
            .to_le_bytes()
            .to_vec()
    })
}
fn unsupported_directive(op: &str) -> String {
    format!("unsupported ELF directive `{op}`")
}
/// Recognize only single literals whose address parsing and width check would
/// succeed. Every other spelling stays on the text path, including errors:
/// collection must not change parse/feature/layout diagnostic precedence.
fn literal_data(text: &str) -> Option<([u8; 8], u8)> {
    let (op, args) = text.trim().split_once(char::is_whitespace)?;
    let width = match op {
        ".byte" => 1,
        ".short" | ".word" => 2,
        ".long" | ".int" => 4,
        ".quad" => 8,
        _ => return None,
    };
    // Additional signs and expressions fall back to the full parser.
    let (negative, radix, digits) = literal_parts(args.trim());
    if digits.starts_with(['+', '-']) {
        return None;
    }
    let magnitude = u64::from_str_radix(digits, radix).ok()?;
    let value = if negative {
        -i128::from(magnitude)
    } else {
        i128::from(magnitude)
    };
    crate::fits_data_integer(value, u32::from(width) * 8)
        .then(|| ((value as u64).to_le_bytes(), width))
}

/// In-process diagnostic timings. Normal assembly compiles out stage timing.
#[derive(Default, Debug)]
pub struct Profile {
    pub parse_ms: f64,
    pub layout_ms: Vec<f64>,
    pub branch_check_ms: Vec<f64>,
    pub discard_ms: Vec<f64>,
    pub widened: Vec<usize>,
    pub object_ms: f64,
    /// Parsed instructions, labels and retained directives before layout.
    /// Each inline directive counts separately, just like newline-separated
    /// directives. Syntax-mode directives consumed by the source parser do not
    /// contribute. Older versions coalesced adjacent inline directive texts.
    pub items: usize,
}
/// Assemble once and collect stage timings, excluding file I/O.
pub fn profile_object(source: &str) -> Result<(Vec<u8>, Profile), Error> {
    profile_object_with_features(source, Features::default())
}
pub fn profile_object_with_features(
    source: &str,
    features: Features,
) -> Result<(Vec<u8>, Profile), Error> {
    let mut profile = Profile::default();
    let start = std::time::Instant::now();
    let mut items = Items::new(features);
    items.parse(source, 1, &mut inputs::unavailable)?;
    let mut items = items.finish()?;
    profile.parse_ms = start.elapsed().as_secs_f64() * 1000.0;
    profile.items = items.parsed;
    let object = assemble_items_inner::<true>(&mut items, &mut profile, None)?;
    Ok((object, profile))
}
fn assemble_items(mut items: Items) -> Result<Vec<u8>, Error> {
    assemble_items_inner::<false>(&mut items, &mut Profile::default(), None)
}
fn assemble_items_inner<const PROFILE: bool>(
    items: &mut Items,
    profile: &mut Profile,
    report: Option<&mut EncodingReport>,
) -> Result<Vec<u8>, Error> {
    // Start optimistically short, then only widen. Alignment (especially max-skip)
    // is not monotonic: recheck *every* remaining short branch after each layout.
    // Branches only widen. Variable-size directives may need extra passes;
    // diagnose a cyclic directive layout without capping branch relaxation.
    let mut leb_widths = Vec::new();
    let mut pref_powers = Vec::new();
    let mut space_widths = Vec::new();
    // Brent's cycle detector retains one directive state, not a history per
    // pass. A branch widening changes the transition function, so reset it.
    let mut checkpoint = None;
    let (mut period, mut distance) = (1usize, 0usize);
    let mut variable_work = 0usize;
    // Every pass defines the same symbols and fixups: later passes reuse the
    // previous pass's (cleared) tables, and size their sections from it.
    let mut recycled = (std::mem::take(&mut items.symbols), Vec::new());
    let mut size_hints = Vec::new();
    let mut first = true;
    loop {
        let start = PROFILE.then(std::time::Instant::now);
        let mut a = Assembler::new()?;
        a.metrics = items
            .metrics
            .as_ref()
            .map(|_| metrics::Collector::default());
        a.arm = items.arm;
        (a.symbols, a.fixes) = std::mem::take(&mut recycled);
        a.leb_widths = leb_widths.clone();
        a.pref_powers = pref_powers.clone();
        a.space_widths = space_widths.clone();
        a.size_hints = std::mem::take(&mut size_hints);
        let mut branches = Vec::new();
        let mut run = 0;
        // Only the first pass records positions for offset-only relaxation.
        let mut trace = first.then(|| relax::Trace::new(&items.symbolic, a.symbols.names.len()));
        for entry in &items.entries {
            let section = a.current;
            let offset = a.offset();
            let fix_start = a.fixes.len();
            let metric_start = a.metrics.as_ref().map_or(0, |metrics| metrics.spans.len());
            let (result, line) = match *entry {
                Entry::Encoded { end, line } => {
                    let bytes = &items.encoded[run..end as usize];
                    run = end as usize;
                    (a.encoded(bytes), line)
                }
                Entry::Symbolic { index, line } => {
                    if items.symbolic.entries[index as usize].short {
                        branches.push((index, a.fixes.len()));
                    }
                    if let Some(trace) = &mut trace {
                        trace.symbolic(&items.symbolic, index, a.current, a.offset());
                    }
                    (a.symbolic(&items.symbolic, index, line as usize), line)
                }
                Entry::Label { sym, line } => {
                    if let Some(trace) = &mut trace {
                        trace.label(sym, a.current, a.offset());
                    }
                    (a.label(sym), line)
                }
                Entry::Loc {
                    file,
                    source_line,
                    column,
                    prologue_end,
                    line,
                } => (
                    a.shared_directive(
                        &Directive::Loc {
                            file: file.into(),
                            line: source_line,
                            column,
                            prologue_end,
                        },
                        line as usize,
                    ),
                    line,
                ),
                Entry::LiteralData { bytes, width, line } => {
                    (a.data_bytes(&bytes[..usize::from(width)]), line)
                }
                Entry::Text { index, line } => {
                    if let Some(trace) = &mut trace {
                        trace.invalidate();
                    }
                    (
                        items.texts[index as usize]
                            .lines()
                            .try_for_each(|directive| a.directive(directive, line as usize)),
                        line,
                    )
                }
                Entry::Align { power, line } => {
                    let at = a.offset();
                    let result = a.align(power.into(), None);
                    if let Some(trace) = &mut trace {
                        trace.align(power, a.current, at, a.offset() - at);
                    }
                    (result, line)
                }
                Entry::Cfi {
                    op,
                    register,
                    value,
                    line,
                } => (
                    metadata::shared_cfi(&mut a, &unpack_cfi(op, register, value)),
                    line,
                ),
                Entry::Type {
                    sym,
                    function,
                    line,
                } => {
                    a.symbols.entry(sym).kind = if function {
                        SymbolKind::Text
                    } else {
                        SymbolKind::Data
                    };
                    (Ok(()), line)
                }
                Entry::Size { index, line } => {
                    let (sym, e) = items.sizes[index as usize];
                    (a.size(sym, e), line)
                }
                Entry::ArmWord { index, line } => (
                    arm::word(&mut a, &items.arm_words[index as usize], line as usize),
                    line,
                ),
                Entry::Item { index, line } => {
                    (a.item(&items.items[index as usize], line as usize), line)
                }
            };
            result.map_err(|e| Error::new(line as usize, e))?;
            if let Some(metrics) = &mut a.metrics {
                for span in &mut metrics.spans[metric_start..] {
                    span.line = line as usize;
                }
            }
            if let Some(instructions) = &items.metrics {
                let size = if section == a.current {
                    a.offset() - offset
                } else {
                    0
                };
                let instruction = match *entry {
                    Entry::Symbolic { index, .. } => Some(&instructions[index as usize]),
                    _ => None,
                };
                if size != 0 {
                    a.metrics.as_mut().unwrap().record(
                        section,
                        offset,
                        size,
                        line as usize,
                        instruction,
                        fix_start..a.fixes.len(),
                    );
                }
            }
        }
        if let Some(start) = start {
            profile
                .layout_ms
                .push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let start = PROFILE.then(std::time::Instant::now);
        size_hints = a.sections.iter().map(|s| s.data.len() as u64).collect();
        let mut changed = 0;
        for (index, fix) in branches {
            let f = &a.fixes[fix];
            let fits = a.local_symbol(f.expr.add.unwrap(), 0)
                && a.try_eval(&f.expr, 0).is_some_and(|(section, value)| {
                    section == Some(f.section)
                        && (-128..=127).contains(&(value - i128::from(f.offset)))
                });
            if !fits {
                items.symbolic.widen(index, &mut a.symbols);
                changed += 1;
            }
        }
        if let Some(start) = start {
            profile
                .branch_check_ms
                .push(start.elapsed().as_secs_f64() * 1000.0);
            profile.widened.push(changed);
        }
        let start = PROFILE.then(std::time::Instant::now);
        let mut variable_changed = false;
        let mut pending_leb_error = None;
        for (i, (section, offset, expression, signed, line)) in a.lebs.iter().enumerate() {
            let (sec, value) = a.eval(expression, 0).map_err(|e| Error::new(*line, e))?;
            if sec.is_some() {
                return Err(Error::new(
                    *line,
                    "LEB128 requires an absolute same-section difference",
                ));
            }
            let mut bytes = Vec::new();
            let width = a.leb_widths.get(i).copied().unwrap_or(1);
            if leb_widths.len() <= i {
                leb_widths.resize(i + 1, 1);
            }
            // Unsigned values may be provisionally negative while another
            // directive or branch still changes layout. Keep this width until
            // the layout is stable before reporting the domain error.
            if let Err(e) = metadata::leb(&mut bytes, value, *signed) {
                pending_leb_error.get_or_insert_with(|| Error::new(*line, e));
                continue;
            }
            // Widths only grow, so layout converges even when alignment
            // after the field would let it shrink and grow again.
            if bytes.len() > width {
                leb_widths[i] = bytes.len();
                variable_changed = true;
            } else {
                keel_util::leb128::pad(&mut bytes, 0, width, value < 0);
                let at = *offset as usize;
                a.sections[*section].data[at..at + width].copy_from_slice(&bytes);
            }
        }
        for (i, space) in a.spaces.iter().enumerate() {
            let Space {
                section,
                offset,
                expression,
                line,
                ..
            } = space;
            let value = expression
                .eval(&mut |name| {
                    if name == "." {
                        return Ok(x86::expression::Value {
                            section: Some(*section),
                            number: i128::from(*offset),
                        });
                    }
                    let name = x86::symbol(name)?;
                    let id = a
                        .symbols
                        .lookup(&name)
                        .ok_or_else(|| format!("undefined symbol `{name}` in space expression"))?;
                    let (section, number) = a.eval_symbol(id, 0)?;
                    Ok(x86::expression::Value { section, number })
                })
                .map_err(|e| Error::new(*line, e))?;
            if value.section.is_some() {
                return Err(Error::new(
                    *line,
                    "space size requires an absolute expression",
                ));
            }
            let number = if space.negative_is_zero {
                value.number.max(0)
            } else {
                value.number
            };
            let Ok(count) = u64::try_from(number) else {
                pending_leb_error.get_or_insert_with(|| {
                    Error::new(*line, "space size requires a nonnegative value")
                });
                continue;
            };
            let size = count
                .checked_mul(u64::from(space.element_size))
                .ok_or_else(|| Error::new(*line, "space size overflow"))?;
            if size > 64 * 1024 * 1024 {
                return Err(Error::new(*line, "deferred space exceeds 64 MiB"));
            }
            if space_widths.len() <= i {
                space_widths.resize(i + 1, 0);
            }
            space_widths[i] = size;
            variable_changed |= a.space_widths.get(i).copied().unwrap_or(0) != size;
        }
        for (i, (section, start, padding, preferred, end, line)) in a.prefs.iter().enumerate() {
            let (sec, value) = a.eval_symbol(*end, 0).map_err(|e| Error::new(*line, e))?;
            if sec != Some(*section) || value < i128::from(start + padding) {
                return Err(Error::new(
                    *line,
                    ".prefalign end must follow its body in the same section",
                ));
            }
            let size = u64::try_from(value - i128::from(start + padding))
                .map_err(|_| Error::new(*line, ".prefalign body too large"))?;
            let power = size
                .min(1u64 << preferred)
                .next_power_of_two()
                .trailing_zeros();
            if pref_powers.len() <= i {
                pref_powers.resize(i + 1, 0);
            }
            pref_powers[i] = power;
            variable_changed |= a.pref_powers.get(i).copied().unwrap_or(0) != power;
        }
        if changed == 0 && !variable_changed {
            if let Some(e) = pending_leb_error {
                return Err(e);
            }
            // The layout is final: release the collected program before
            // the object writer allocates its own tables and output.
            *items = Items::new(items.features);
            let object = a.object(report)?;
            if let Some(start) = start {
                profile.object_ms = start.elapsed().as_secs_f64() * 1000.0;
            }
            return Ok(object);
        }
        // Settle the remaining relaxation over the first pass's positions,
        // leaving one layout pass to confirm it, rather than a pass per step.
        if changed != 0
            && !variable_changed
            && let Some(trace) = trace
        {
            relax::relax(&trace, &mut a, &mut items.symbolic);
        }
        first = false;
        if changed != 0 {
            checkpoint = None;
            period = 1;
            distance = 0;
        } else if variable_changed {
            // Bound repeated layout work explicitly, rather than treating a
            // pass count as proof of a cycle. Ordinary fixed layouts pay none
            // of this state-storage cost. This permits long acyclic chains.
            variable_work = variable_work.saturating_add(items.entries.len());
            if variable_work > 100_000_000 {
                return Err(Error::new(
                    0,
                    "variable-length directive layout resource limit (100 million item visits)",
                ));
            }
            distance += 1;
            if checkpoint.as_ref().is_some_and(|(lebs, prefs, spaces)| {
                lebs == &leb_widths && prefs == &pref_powers && spaces == &space_widths
            }) {
                return Err(Error::new(0, "cyclic variable-length directive layout"));
            }
            if checkpoint.is_none() || distance == period {
                checkpoint = Some((
                    leb_widths.clone(),
                    pref_powers.clone(),
                    space_widths.clone(),
                ));
                period = period.saturating_mul(2);
                distance = 0;
            }
        }
        a.symbols.clear();
        a.fixes.clear();
        recycled = (std::mem::take(&mut a.symbols), std::mem::take(&mut a.fixes));
        drop(a);
        if let Some(start) = start {
            profile
                .discard_ms
                .push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
}
const SHF_GNU_RETAIN: u64 = 0x200000;
fn section_key(name: &str, group: Option<&str>, unique: Option<u64>, retain: bool) -> u64 {
    let mut h = FxHasher::default();
    name.hash(&mut h);
    group.hash(&mut h);
    unique.hash(&mut h);
    retain.hash(&mut h);
    h.finish()
}
impl Assembler {
    fn new() -> Result<Self, Error> {
        let mut a = Self::default();
        a.section(".text", Some(6), false)
            .map_err(|e| Error::new(0, e))?;
        a.previous = None;
        Ok(a)
    }
    // Binding-sensitive expressions must reach the linker, including aliases
    // whose underlying definition is interposable.
    fn local_symbol(&self, id: SymId, depth: usize) -> bool {
        if depth > 64 {
            return false;
        }
        self.symbols.get(id).is_some_and(|s| {
            !s.global
                && !s.weak
                && s.alias.as_ref().is_none_or(|e| {
                    e.add.is_none_or(|n| self.local_symbol(n, depth + 1))
                        && e.subtract.is_none_or(|n| self.local_symbol(n, depth + 1))
                })
        })
    }
    fn item(&mut self, item: &Item, line: usize) -> Result<(), String> {
        match item {
            Item::Label(n) => {
                let id = self.symbols.intern(n);
                self.label(id)
            }
            Item::Directive(d) => self.shared_directive(d, line),
            _ if self.arm.is_some() => arm::item(self, item, line),
            _ => Err("AArch64 instruction/branch in x86 program".into()),
        }
    }
    fn object(mut self, report: Option<&mut EncodingReport>) -> Result<Vec<u8>, Error> {
        if self.cfi.is_some() {
            return Err(Error::new(0, "unterminated .cfi_startproc"));
        }
        metadata::finish(&mut self).map_err(|e| Error::new(0, e))?;
        self.finish(report)
    }
    fn offset(&self) -> u64 {
        self.sections[self.current].size
    }
    fn section(&mut self, name: &str, flags: Option<u64>, nobits: bool) -> Result<(), String> {
        self.section_metadata(name, flags, nobits, 0, None)
    }
    fn section_metadata(
        &mut self,
        name: &str,
        flags: Option<u64>,
        nobits: bool,
        entry_size: u64,
        group: Option<String>,
    ) -> Result<(), String> {
        self.section_full(sections::Declaration {
            name,
            flags,
            nobits,
            entry_size,
            group,
            section_type: None,
            unique: None,
        })
    }
    fn section_full(
        &mut self,
        declaration: sections::Declaration<impl AsRef<str>>,
    ) -> Result<(), String> {
        let sections::Declaration {
            name,
            flags,
            nobits,
            entry_size,
            group,
            section_type,
            unique,
        } = declaration;
        let name = name.as_ref();
        let nobits = nobits || matches!(name, ".bss" | ".tbss");
        let section_type = section_type.unwrap_or(if nobits {
            8
        } else if name == ".eh_frame" && self.arm.is_none() {
            0x7000_0001
        } else if name == ".note" || (name.starts_with(".note.") && name != ".note.GNU-stack") {
            // GNU as types notes by name, except the stack marker; GCC
            // declares `.note.gnu.property` with flags only.
            7
        } else {
            1
        });
        // GNU as gives retained and ordinary contributions distinct input
        // sections, even when their names match (including the default .text).
        // A bare name matches either; the earlier declaration wins.
        let find = |retain: bool| {
            let key = section_key(name, group.as_deref(), unique, retain);
            self.section_index.get(&key)?.iter().copied().find(|&i| {
                let s = &self.sections[i];
                s.name == name
                    && s.group == group
                    && s.unique == unique
                    && (s.flags & SHF_GNU_RETAIN != 0) == retain
            })
        };
        let found = match flags {
            Some(f) => find(f & SHF_GNU_RETAIN != 0),
            None => match (find(false), find(true)) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        };
        if let Some(i) = found {
            let s = &self.sections[i];
            // A bare .section name switches back without redeclaring attributes.
            if flags.is_some_and(|f| {
                f != s.flags
                    || nobits != s.nobits
                    || entry_size != s.entry_size
                    || section_type != s.section_type
            }) {
                return Err(format!("conflicting section attributes for {name}"));
            }
            self.previous = Some(self.current);
            self.current = i;
            return Ok(());
        }
        let flags = flags.unwrap_or_else(|| sections::default_flags(name));
        sections::validate(name, flags, nobits, entry_size, group.as_deref())?;
        self.previous = Some(self.current);
        self.current = self.sections.len();
        let key = section_key(name, group.as_deref(), unique, flags & SHF_GNU_RETAIN != 0);
        self.section_index
            .entry(key)
            .or_default()
            .push(self.current);
        self.sections.push(Section {
            name: name.into(),
            flags,
            nobits,
            entry_size,
            group,
            section_type,
            unique,
            align: 1,
            data: Vec::with_capacity(
                self.size_hints
                    .get(self.sections.len())
                    .map_or(0, |&n| n as usize),
            ),
            size: 0,
        });
        Ok(())
    }
    // Explicit data in executable sections can contain instructions. Padding
    // uses the raw byte/fill helpers so it does not consume a pending .loc.
    fn data_location(&mut self, size: u64) {
        if size != 0 && self.sections[self.current].flags & 4 != 0 {
            self.debug.emit(self.current, self.offset());
        }
    }
    fn data_bytes(&mut self, data: &[u8]) -> Result<(), String> {
        self.data_location(data.len() as u64);
        self.bytes(data)
    }
    fn data_zero(&mut self, size: u64, fill: u8) -> Result<(), String> {
        self.data_location(size);
        self.zero(size, fill)
    }
    fn data_fill(&mut self, size: u64, element_size: u8, value: i128) -> Result<(), String> {
        if size == 0 || element_size == 0 {
            return Ok(());
        }
        let pattern = u64::from(value as u32).to_le_bytes();
        let pattern = &pattern[..usize::from(element_size)];
        if self.sections[self.current].nobits && pattern.iter().any(|&b| b != 0) {
            return Err("nonzero fill in NOBITS section".into());
        }
        let start = self.sections[self.current].data.len();
        self.data_zero(size, 0)?;
        if !self.sections[self.current].nobits {
            for chunk in self.sections[self.current].data[start..].chunks_exact_mut(pattern.len()) {
                chunk.copy_from_slice(pattern);
            }
        }
        Ok(())
    }
    fn bytes(&mut self, data: &[u8]) -> Result<(), String> {
        let s = &mut self.sections[self.current];
        if s.nobits && data.iter().any(|b| *b != 0) {
            return Err("nonzero initializer in NOBITS section".into());
        }
        s.size = s
            .size
            .checked_add(data.len() as u64)
            .ok_or("section size overflow")?;
        if !s.nobits {
            s.data.extend_from_slice(data)
        }
        Ok(())
    }
    fn zero(&mut self, n: u64, fill: u8) -> Result<(), String> {
        let s = &mut self.sections[self.current];
        if s.nobits && fill != 0 {
            return Err("nonzero fill in NOBITS section".into());
        }
        s.size = s.size.checked_add(n).ok_or("section size overflow")?;
        if !s.nobits {
            let len = usize::try_from(s.size).map_err(|_| "section too large")?;
            s.data
                .try_reserve(len - s.data.len())
                .map_err(|_| "section too large")?;
            s.data.resize(len, fill)
        }
        Ok(())
    }
    fn label(&mut self, id: SymId) -> Result<(), String> {
        let value = self.offset();
        let sym = self.symbols.entry(id);
        if sym.section.is_some() || sym.alias.is_some() || sym.common.is_some() {
            return Err(format!("duplicate symbol `{}`", self.symbols.name(id)));
        }
        sym.section = Some(self.current);
        sym.value = value;
        Ok(())
    }
    fn encoded(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.sections[self.current].nobits {
            return Err("instruction in NOBITS section".into());
        }
        self.debug.emit(self.current, self.offset());
        self.bytes(bytes)
    }
    /// Lay out a symbolic instruction from its cached encoding, unless an
    /// operand folds to a constant on this pass.
    fn symbolic(&mut self, cache: &symbolic::Cache, index: u32, line: usize) -> Result<(), String> {
        if let Some((bytes, fixups)) = cache.cached(index)
            && !fixups.iter().any(|f| {
                f.may_fold(self.aliases) && matches!(self.try_eval(&f.expr(), 0), Some((None, _)))
            })
        {
            if self.sections[self.current].nobits {
                return Err("instruction in NOBITS section".into());
            }
            self.debug.emit(self.current, self.offset());
            let at = self.offset();
            for f in fixups {
                self.fixes.push(Fix {
                    section: self.current,
                    offset: at + u64::from(f.offset),
                    width: f.width,
                    modifier: f.modifier,
                    right_shift: None,
                    expr: f.expr(),
                    kind: f.kind.r_type(),
                    line,
                })
            }
            return self.bytes(bytes);
        }
        let short = cache.entries[index as usize].short;
        let i = cache.instruction(index, &self.symbols);
        self.instruction(&i, line, short)
    }
    fn instruction(
        &mut self,
        i: &x86::Instruction,
        line: usize,
        short: bool,
    ) -> Result<(), String> {
        if self.sections[self.current].nobits {
            return Err("instruction in NOBITS section".into());
        }
        self.debug.emit(self.current, self.offset());
        // Intel operands known to be absolute at this point are constants.
        // Forward references remain symbolic, including later absolute aliases.
        let mut folded: Option<x86::Instruction> = None;
        for (index, operand) in i.operands.iter().enumerate() {
            let address = match operand {
                x86::Operand::Immediate(address) => address,
                x86::Operand::Memory(memory) => &memory.displacement,
                _ => continue,
            };
            // Only a difference or an alias (none yet, usually) is absolute.
            if address.modifier == Modifier::None
                && address.expression.add.is_some()
                && (self.aliases != 0 || address.expression.subtract.is_some())
                && let Some((None, value)) = {
                    let e = self.symbols.expr(&address.expression);
                    self.try_eval(&e, 0)
                }
            {
                if i.opcode.is_direct_branch() && matches!(operand, x86::Operand::Immediate(_)) {
                    return Err("direct branch target cannot be absolute".into());
                }
                let operand = &mut folded.get_or_insert_with(|| i.clone()).operands[index];
                let address = match operand {
                    x86::Operand::Immediate(address) => address,
                    x86::Operand::Memory(memory) => &mut memory.displacement,
                    _ => unreachable!(),
                };
                address.expression = Expression::constant(value);
            }
        }
        // Symbolic instructions are reencoded on each pass: folded absolute
        // expressions and short branches can depend on layout.
        let e = encode::encode(folded.as_ref().unwrap_or(i), short)?;
        let at = self.offset();
        for f in e.fixups {
            let mut expr = self.symbols.expr(&f.address.expression);
            expr.constant = i128::from(relocation_addend(expr.constant)?);
            expr.constant += f.adjust;
            self.fixes.push(Fix {
                section: self.current,
                offset: at + f.offset as u64,
                width: f.width,
                modifier: f.address.modifier,
                right_shift: None,
                expr,
                kind: f.kind.r_type(),
                line,
            })
        }
        self.bytes(&e.bytes)
    }
    /// Replace `.` with a label at the current position.
    fn capture_dot(&mut self, mut e: Expr) -> Result<Expr, String> {
        let Some(dot) = self.symbols.lookup(".") else {
            return Ok(e);
        };
        if e.add == Some(dot) || e.subtract == Some(dot) {
            let name = format!(".Lkeel.dot.{}", self.symbols.len());
            let id = self.symbols.intern(&name);
            self.label(id)?;
            if e.add == Some(dot) {
                e.add = Some(id)
            }
            if e.subtract == Some(dot) {
                e.subtract = Some(id)
            }
        }
        Ok(e)
    }
    fn integer(
        &mut self,
        width: u8,
        e: Expr,
        modifier: Modifier,
        right_shift: Option<u8>,
        line: usize,
    ) -> Result<(), String> {
        self.data_location(u64::from(width));
        let e = self.capture_dot(e)?;
        if !e.symbolic() {
            return self.bytes(&e.constant.to_le_bytes()[..width as usize]);
        }
        if self.sections[self.current].nobits {
            return Err("symbolic initializer in NOBITS section".into());
        }
        let kind = match (modifier, width) {
            (Modifier::None, 8) => RelocKind::Abs64,
            (Modifier::None, 4) => RelocKind::Abs32,
            (Modifier::None, 2) => RelocKind::Abs16,
            (Modifier::None, 1) => RelocKind::Abs8,
            (Modifier::DtpOff, 8) => RelocKind::DtpOff64,
            (Modifier::DtpOff, 4) => RelocKind::DtpOff32,
            (Modifier::TpOff, 4) => RelocKind::TpOff32,
            _ => return Err("unsupported data relocation".into()),
        }
        .r_type();
        self.fixes.push(Fix {
            section: self.current,
            offset: self.offset(),
            width,
            modifier,
            right_shift,
            expr: e,
            kind,
            line,
        });
        self.zero(u64::from(width), 0)
    }
    fn shared_directive(&mut self, d: &Directive, line: usize) -> Result<(), String> {
        match d {
            Directive::X86Integer { width, address } if matches!(width, 1 | 2 | 4 | 8) => {
                let e = self.symbols.expr(&address.expression);
                self.integer(*width, e, address.modifier, None, line)
            }
            Directive::ElfNoteSection { name, retain } => {
                self.section_full(sections::Declaration {
                    name,
                    flags: Some(2 | if *retain { 0x200000 } else { 0 }),
                    nobits: false,
                    entry_size: 0,
                    group: None,
                    section_type: Some(7),
                    unique: None,
                })
            }
            Directive::ElfLifecycleArray { fini } => self.section_full(sections::Declaration {
                name: if *fini { ".fini_array" } else { ".init_array" },
                flags: Some(3),
                nobits: false,
                entry_size: 0,
                group: None,
                section_type: Some(if *fini { 15 } else { 14 }),
                unique: None,
            }),
            Directive::ElfSection {
                name,
                flags,
                nobits,
            } => self.section(name, Some(*flags), *nobits),
            Directive::ElfSectionMetadata {
                name,
                flags,
                nobits,
                entry_size,
                group,
            } => self.section_metadata(name, Some(*flags), *nobits, *entry_size, group.clone()),
            Directive::ElfType { name, function } => {
                let id = self.symbols.intern(name);
                self.symbols.entry(id).kind = if *function {
                    SymbolKind::Text
                } else {
                    SymbolKind::Data
                };
                Ok(())
            }
            Directive::ElfWeak(name) => {
                let id = self.symbols.intern(name);
                self.symbols.entry(id).make_weak();
                Ok(())
            }
            Directive::ElfHidden(name) => {
                let id = self.symbols.intern(name);
                self.symbols.entry(id).visibility = 2;
                Ok(())
            }
            Directive::Size { name, expression } => {
                let e = self.symbols.expr(expression);
                let id = self.symbols.intern(name);
                self.size(id, e)
            }

            Directive::Section {
                segment,
                name,
                kind,
            } if segment.is_empty() => {
                use keel_asm_ir::SectionKind::*;
                let (flags, nobits) = match kind {
                    Debug => (0, false),
                    ThreadData => (0x403, false),
                    ThreadZeroFill => (0x403, true),
                    ZeroFill => (3, true),
                    EhFrame => (2, false),
                    Data => (
                        if name == ".text" {
                            6
                        } else if name == ".rodata" {
                            2
                        } else {
                            3
                        },
                        false,
                    ),
                    _ => return Err("unsupported shared ELF section kind".into()),
                };
                self.section(name, Some(flags), nobits)
            }
            Directive::File { index, path } => {
                self.debug.file(*index, None, path.clone(), None, None)
            }
            Directive::Loc {
                file,
                line,
                column,
                prologue_end,
            } => self.debug.typed_loc(crate::dwarf_line::Row {
                section: self.current,
                address: self.offset(),
                file: *file,
                line: *line,
                column: *column,
                flags: if *prologue_end {
                    crate::dwarf_line::PROLOGUE_END
                } else {
                    0
                },
                isa: 0,
                discriminator: 0,
            }),
            Directive::Cfi(cfi) => metadata::shared_cfi(self, cfi),
            Directive::ZeroFill {
                symbol,
                size,
                alignment,
                thread_local,
            } => {
                let old = self.current;
                let previous = self.previous;
                self.section(if *thread_local { ".tbss" } else { ".bss" }, None, true)?;
                self.align(u32::from(*alignment), None)?;
                let id = self.symbols.intern(symbol);
                self.label(id)?;
                self.symbols.get_mut(id).unwrap().size =
                    Some(Box::new(Expr::constant(i128::from(*size))));
                self.zero(*size, 0)?;
                self.current = old;
                self.previous = previous;
                Ok(())
            }
            Directive::Global(s) => {
                let id = self.symbols.intern(s);
                self.global(id)
            }
            Directive::Bytes(b) => self.data_bytes(b),
            Directive::CString(b) => {
                self.data_bytes(b)?;
                self.data_bytes(&[0])
            }
            Directive::Integer {
                width,
                expression,
                got: false,
            } if matches!(width, 1 | 2 | 4 | 8) => {
                let e = self.symbols.expr(expression);
                self.integer(*width, e, Modifier::None, None, line)
            }
            Directive::Space(n) => self.data_zero(*n, 0),
            Directive::Align(n) => self.align(u32::from(*n), None),
            Directive::Set { name, expression } => {
                let e = self.symbols.expr(expression);
                let e = self.capture_dot(e)?;
                let id = self.symbols.intern(name);
                self.set(id, e)
            }
            Directive::Leb { signed, expression } => {
                let e = self.symbols.expr(expression);
                self.leb_expression(e, *signed, line)
            }
            _ => Err(format!(
                "unsupported shared directive for ELF: {d:?}; use ELF text spelling"
            )),
        }
    }
    fn align(&mut self, power: u32, max: Option<u64>) -> Result<(), String> {
        self.align_fill(power, max, AlignFill::Default)
    }
    fn align_fill(&mut self, power: u32, max: Option<u64>, fill: AlignFill) -> Result<(), String> {
        if power > 30 {
            return Err("alignment exceeds 2^30".into());
        }
        let at = self.offset();
        let align = 1u64 << power;
        let n = self.offset().wrapping_neg() & (align - 1);
        let section = &mut self.sections[self.current];
        section.align = section.align.max(align);
        let nops = match fill {
            AlignFill::Default => !section.nobits && section.flags & 4 != 0,
            AlignFill::Nop => true,
            AlignFill::Byte(_) => false,
        };
        if max.is_none_or(|m| n <= m) {
            if nops {
                self.nops(n)?;
            } else {
                self.zero(
                    n,
                    match fill {
                        AlignFill::Byte(byte) => byte,
                        _ => 0,
                    },
                )?;
            }
        }
        let size = self.offset() - at;
        if let Some(metrics) = &mut self.metrics {
            metrics.alignment(self.current, at, size);
        }
        Ok(())
    }
    fn nops(&mut self, mut n: u64) -> Result<(), String> {
        if self.arm.is_some() {
            // Zero bytes before the next aligned instruction, then A64 NOPs.
            let prefix = ((4 - self.offset() % 4) % 4).min(n);
            self.zero(prefix, 0)?;
            n -= prefix;
            while n >= 4 {
                self.bytes(&0xd503201fu32.to_le_bytes())?;
                n -= 4;
            }
            return self.zero(n, 0);
        }
        // LLVM's generic x86-64 backend uses NOPs of at most ten bytes.
        const NOPS: [&[u8]; 11] = [
            &[],
            &[0x90],
            &[0x66, 0x90],
            &[0x0f, 0x1f, 0x00],
            &[0x0f, 0x1f, 0x40, 0x00],
            &[0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x0f, 0x1f, 0x80, 0, 0, 0, 0],
            &[0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0],
            &[0x66, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0],
            &[0x66, 0x2e, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0],
        ];
        while n > 0 {
            let size = n.min(10) as usize;
            self.bytes(NOPS[size])?;
            n -= size as u64;
        }
        Ok(())
    }
    fn size(&mut self, id: SymId, e: Expr) -> Result<(), String> {
        let e = self.capture_dot(e)?;
        self.symbols.entry(id).size = Some(Box::new(e));
        Ok(())
    }
    fn global(&mut self, id: SymId) -> Result<(), String> {
        let s = self.symbols.entry(id);
        if s.weak {
            return Err("weak symbol changed binding to global".into());
        }
        s.local = false;
        s.global = true;
        Ok(())
    }
    fn set(&mut self, id: SymId, e: Expr) -> Result<(), String> {
        if self.symbols.entry(id).alias.is_some() {
            let depends = |e: &Expr| e.add == Some(id) || e.subtract == Some(id);
            if self.fixes.iter().any(|f| depends(&f.expr))
                || self.symbols.iter().any(|(_, s)| {
                    s.alias.as_deref().is_some_and(depends)
                        || s.size.as_deref().is_some_and(depends)
                })
            {
                return Err("cannot redefine an alias referenced by a deferred expression".into());
            }
        }
        let sym = self.symbols.entry(id);
        if sym.section.is_some()
            || sym
                .alias
                .as_ref()
                .is_some_and(|old| old.symbolic() || e.symbolic())
        {
            return Err(format!("duplicate symbol `{}`", self.symbols.name(id)));
        }
        sym.alias = Some(Box::new(e));
        self.aliases += 1;
        Ok(())
    }
    fn leb(&mut self, n: i128, signed: bool) -> Result<(), String> {
        let mut b = Vec::new();
        metadata::leb(&mut b, n, signed)?;
        self.bytes(&b)
    }
    fn leb_expression(&mut self, e: Expr, signed: bool, line: usize) -> Result<(), String> {
        self.data_location(1);
        if !e.symbolic() {
            return self.leb(e.constant, signed);
        }
        if self.sections[self.current].nobits {
            return Err("symbolic LEB128 in NOBITS section".into());
        }
        let e = self.capture_dot(e)?;
        let width = self.leb_widths.get(self.lebs.len()).copied().unwrap_or(1);
        self.lebs
            .push((self.current, self.offset(), e, signed, line));
        self.zero(width as u64, 0)
    }
    fn directive(&mut self, s: &str, line: usize) -> Result<(), String> {
        let assignment = x86::split_inline(s, '=');
        if assignment.len() == 2 {
            let name = x86::symbol(assignment[0])?;
            let e = self.symbols.expr(&x86::address(assignment[1])?.expression);
            let e = self.capture_dot(e)?;
            let id = self.symbols.intern(&name);
            return self.set(id, e);
        }
        let (op, args) = s
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((s.trim(), ""));
        let args = args.trim();
        let parts = x86::split_inline(args, ',');
        match op {
            "" => Ok(()),
            ".intel_syntax" if args == "noprefix" => Ok(()),
            ".code64" if args.is_empty() && self.arm.is_none() => Ok(()),
            ".code16" | ".code32" | ".code16gcc" => Err(format!(
                "{op} is unsupported; only 64-bit x86 assembly is supported"
            )),
            ".text" | ".data" | ".bss" | ".popsection" | ".previous" | ".section"
            | ".pushsection" => self.section_directive(op, args, &parts),
            ".globl" | ".global" | ".local" | ".weak" | ".hidden" | ".internal" | ".protected"
            | ".type" | ".size" | ".set" | ".equ" | ".comm" | ".lcomm" => {
                self.symbol_directive(op, &parts)
            }
            ".p2align" | ".align" | ".balign" | ".prefalign" => {
                self.alignment_directive(op, &parts, line)
            }
            ".octa" | ".byte" | ".short" | ".word" | ".value" | ".2byte" | ".long" | ".int"
            | ".4byte" | ".quad" | ".8byte" | ".float" | ".single" | ".double" | ".org"
            | ".fill" | ".zero" | ".space" | ".skip" | ".ascii" | ".asciz" | ".string"
            | ".uleb128" | ".sleb128" => self.data_directive(op, &parts, line),
            ".file"
            | ".loc"
            | ".ident"
            | ".addrsig"
            | ".addrsig_sym"
            | ".cfi_startproc"
            | ".cfi_endproc"
            | ".cfi_def_cfa_offset"
            | ".cfi_def_cfa_register"
            | ".cfi_def_cfa"
            | ".cfi_offset"
            | ".cfi_restore"
            | ".cfi_same_value"
            | ".cfi_remember_state"
            | ".cfi_restore_state"
            | ".cfi_adjust_cfa_offset"
            | ".cfi_escape"
            | ".cfi_personality"
            | ".cfi_lsda" => self.metadata_directive(op, args),
            _ => Err(unsupported_directive(op)),
        }
    }
    /// `.text`, `.data`, `.bss`, `.section` and the section stack.
    fn section_directive(&mut self, op: &str, args: &str, parts: &[&str]) -> Result<(), String> {
        match op {
            ".text" | ".data" | ".bss" if args.is_empty() => self.section(op, None, op == ".bss"),
            ".popsection" if args.is_empty() => {
                let section = self
                    .section_stack
                    .pop()
                    .ok_or(".popsection without .pushsection")?;
                self.previous = Some(self.current);
                self.current = section;
                Ok(())
            }
            ".previous" if args.is_empty() => {
                let section = self
                    .previous
                    .ok_or(".previous without a previous section")?;
                self.previous = Some(self.current);
                self.current = section;
                Ok(())
            }
            ".section" | ".pushsection" => {
                if op == ".pushsection" {
                    self.section_stack.push(self.current);
                }
                let section = sections::parse(parts)?;
                self.section_full(section)
            }
            _ => Err(unsupported_directive(op)),
        }
    }
    /// Symbol binding, type, size, value and common definitions.
    fn symbol_directive(&mut self, op: &str, parts: &[&str]) -> Result<(), String> {
        match op {
            ".globl" | ".global" | ".local" | ".weak" | ".hidden" | ".internal" | ".protected" => {
                for name in parts {
                    let id = self.symbols.intern(&x86::symbol(name)?);
                    if matches!(op, ".globl" | ".global") {
                        self.global(id)?;
                        continue;
                    }
                    let s = self.symbols.entry(id);
                    match op {
                        ".local" => {
                            if s.weak || s.global || s.common.is_some() {
                                return Err("symbol changed binding to local".into());
                            }
                            s.global = false;
                            s.local = true;
                        }
                        ".internal" => s.visibility = 1,
                        ".hidden" => s.visibility = 2,
                        ".protected" => s.visibility = 3,
                        ".weak" => s.make_weak(),
                        _ => unreachable!(),
                    }
                }
                Ok(())
            }
            ".type" => {
                let (name, kind) = match parts {
                    [name, kind] => Some((*name, *kind)),
                    [args] => args.rsplit_once(char::is_whitespace),
                    _ => None,
                }
                .ok_or(".type expects a symbol and a type")?;
                let name = x86::symbol(name)?;
                let kind = match kind.trim() {
                    "@function" | "%function" | "STT_FUNC" => SymbolKind::Text,
                    "@object" | "%object" | "STT_OBJECT" => SymbolKind::Data,
                    "@tls_object" | "STT_TLS" => SymbolKind::Tls,
                    "@notype" | "%notype" | "STT_NOTYPE" => SymbolKind::Unknown,
                    _ => return Err("unsupported ELF symbol type".into()),
                };
                let id = self.symbols.intern(&name);
                self.symbols.entry(id).kind = kind;
                Ok(())
            }
            ".size" if parts.len() == 2 => {
                let name = x86::symbol(parts[0])?;
                let e = self.symbols.expr(&x86::address(parts[1])?.expression);
                let e = self.capture_dot(e)?;
                let id = self.symbols.intern(&name);
                self.symbols.entry(id).size = Some(Box::new(e));
                Ok(())
            }
            ".set" | ".equ" if parts.len() == 2 => {
                let name = x86::symbol(parts[0])?;
                let e = self.symbols.expr(&x86::address(parts[1])?.expression);
                let e = self.capture_dot(e)?;
                let id = self.symbols.intern(&name);
                self.set(id, e)
            }
            ".comm" | ".lcomm" if parts.len() == 2 || parts.len() == 3 => {
                let name = x86::symbol(parts[0])?;
                let size = num(parts[1])?;
                let align = if parts.len() == 3 {
                    num(parts[2])?
                } else {
                    size.checked_next_power_of_two().unwrap_or(16).min(16)
                };
                if !align.is_power_of_two() {
                    return Err("common alignment must be a power of two".into());
                }
                let id = self.symbols.intern(&name);
                let sym = self.symbols.entry(id);
                if sym.section.is_some() || sym.common.is_some() {
                    return Err("duplicate common symbol".into());
                }
                sym.common = Some((size, align));
                sym.kind = SymbolKind::Data;
                let local = sym.local || op == ".lcomm";
                if local && sym.weak {
                    return Err("weak local common symbols are unsupported".into());
                }
                sym.global = !local;
                if local {
                    let old = self.current;
                    let previous = self.previous;
                    self.section(".bss", None, true)?;
                    self.align(align.trailing_zeros(), None)?;
                    self.symbols.get_mut(id).unwrap().common = None;
                    self.label(id)?;
                    self.symbols.get_mut(id).unwrap().size =
                        Some(Box::new(Expr::constant(size.into())));
                    self.zero(size, 0)?;
                    self.current = old;
                    self.previous = previous;
                }
                Ok(())
            }
            _ => Err(unsupported_directive(op)),
        }
    }
    /// `.p2align`, `.align`, `.balign` and `.prefalign`.
    fn alignment_directive(&mut self, op: &str, parts: &[&str], line: usize) -> Result<(), String> {
        match op {
            ".p2align" | ".align" | ".balign" => {
                if parts.len() > 3 {
                    return Err("too many alignment operands".into());
                }
                let n = num(parts[0])?;
                let power = if op == ".p2align" {
                    u32::try_from(n).map_err(|_| "alignment too large")?
                } else {
                    if !n.is_power_of_two() {
                        return Err("alignment must be a power of two".into());
                    }
                    n.trailing_zeros()
                };
                let max = parts.get(2).map(|s| num(s)).transpose()?;
                let fill = parts
                    .get(1)
                    .filter(|s| !s.is_empty())
                    .map(|s| x86::integer(s).map(|n| n as u8))
                    .transpose()?;
                self.align_fill(power, max, fill.map_or(AlignFill::Default, AlignFill::Byte))
            }
            ".prefalign" if parts.len() == 3 => {
                let preferred = u32::try_from(num(parts[0])?).map_err(|_| "alignment too large")?;
                if preferred > 30 {
                    return Err("alignment exceeds 2^30".into());
                }
                let end = self.symbols.intern(&x86::symbol(parts[1])?);
                let fill = if parts[2] == "nop" {
                    AlignFill::Nop
                } else {
                    AlignFill::Byte(
                        u8::try_from(num(parts[2])?).map_err(|_| "fill exceeds a byte")?,
                    )
                };
                let power = self.pref_powers.get(self.prefs.len()).copied().unwrap_or(0);
                let start = self.offset();
                self.align_fill(power, None, fill)?;
                self.prefs.push((
                    self.current,
                    start,
                    self.offset() - start,
                    preferred,
                    end,
                    line,
                ));
                Ok(())
            }
            _ => Err(unsupported_directive(op)),
        }
    }
    fn symbolic_space(
        &mut self,
        expr: &str,
        line: usize,
        element_size: u8,
        negative_is_zero: bool,
    ) -> Result<u64, String> {
        let expression = x86::expression::parse(expr)?;
        let width = self
            .space_widths
            .get(self.spaces.len())
            .copied()
            .unwrap_or(0);
        self.spaces.push(Space {
            section: self.current,
            offset: self.offset(),
            expression,
            line,
            element_size,
            negative_is_zero,
        });
        Ok(width)
    }

    /// Data emission: integers, strings, LEB128, fills and `.org`.
    fn data_directive(&mut self, op: &str, parts: &[&str], line: usize) -> Result<(), String> {
        match op {
            ".octa" => {
                for part in parts {
                    self.data_bytes(&octa_value(part)?.to_le_bytes())?;
                }
                Ok(())
            }
            ".float" | ".single" | ".double" => {
                for part in parts {
                    self.data_bytes(&float_bytes(part, op == ".double")?)?;
                }
                Ok(())
            }
            ".byte" | ".short" | ".word" | ".value" | ".2byte" | ".long" | ".int" | ".4byte"
            | ".quad" | ".8byte" => {
                let width = match op {
                    ".byte" => 1,
                    ".short" | ".word" | ".value" | ".2byte" => 2,
                    ".long" | ".int" | ".4byte" => 4,
                    _ => 8,
                };
                for p in parts {
                    let (address, right_shift) = if self.arm.is_some() {
                        crate::parser::elf::data_address(p)?
                    } else {
                        (x86::address(p)?, None)
                    };
                    let e = self.symbols.expr(&address.expression);
                    // LLVM accepts a literal that fits the width as either signed or
                    // unsigned. Values it would wrap at 64 bits are rejected here.
                    let bits = u32::from(width) * 8;
                    if !e.symbolic() && !crate::fits_data_integer(e.constant, bits) {
                        return Err(format!("out of range literal value for `{op}`"));
                    }
                    self.integer(width, e, address.modifier, right_shift, line)?
                }
                Ok(())
            }
            ".org" if parts.len() == 1 || parts.len() == 2 => {
                let address = x86::address(parts[0])?;
                if address.modifier != Modifier::None {
                    return Err(".org relocation modifiers are unsupported".into());
                }
                let e = self.symbols.expr(&address.expression);
                let e = self.capture_dot(e)?;
                // ELF section names denote their section's origin, even before
                // a relocation has caused a section symbol to be materialized.
                for id in e.add.into_iter().chain(e.subtract) {
                    if self.symbols.get(id).is_none()
                        && let Some(section) = self
                            .sections
                            .iter()
                            .position(|s| s.name == self.symbols.name(id))
                    {
                        let sym = self.symbols.entry(id);
                        sym.section = Some(section);
                        sym.kind = SymbolKind::Section;
                    }
                }
                let (section, value) = self.eval(&e, 0)?;
                if section.is_some_and(|s| s != self.current) {
                    return Err(".org requires the current section or an absolute offset".into());
                }
                let target =
                    u64::try_from(value).map_err(|_| ".org requires a nonnegative offset")?;
                let size = target
                    .checked_sub(self.offset())
                    .ok_or(".org cannot move backwards")?;
                let fill = parts
                    .get(1)
                    .map(|s| x86::integer(s))
                    .transpose()?
                    .unwrap_or(0) as u8;
                // GNU ignores an .org fill in NOBITS sections.
                self.zero(
                    size,
                    if self.sections[self.current].nobits {
                        0
                    } else {
                        fill
                    },
                )
            }
            ".fill" => {
                if parts.is_empty() || parts.len() > 3 {
                    return Err(".fill expects repeat[, size[, value]]".into());
                }
                let size = parts
                    .get(1)
                    .map(|s| x86::integer(s))
                    .transpose()?
                    .unwrap_or(1)
                    .clamp(0, 8) as u8;
                let value = parts
                    .get(2)
                    .map(|s| x86::integer(s))
                    .transpose()?
                    .unwrap_or(0);
                if size == 0 {
                    return Ok(());
                }
                if let Ok(count) = x86::integer(parts[0]) {
                    let total = u64::try_from(count.max(0))
                        .ok()
                        .and_then(|n| n.checked_mul(u64::from(size)))
                        .filter(|&n| n <= 64 * 1024 * 1024)
                        .ok_or("fill size exceeds 64 MiB")?;
                    return self.data_fill(total, size, value);
                }
                let width = self.symbolic_space(parts[0], line, size, true)?;
                self.data_fill(width, size, value)
            }
            ".zero" | ".space" | ".skip" => {
                if parts.len() > 2 {
                    return Err("too many space operands".into());
                }
                let fill = parts.get(1).map(|s| num(s)).transpose()?.unwrap_or(0);
                let fill = u8::try_from(fill).map_err(|_| "fill exceeds a byte")?;
                if let Ok(n) = num(parts[0]) {
                    if n > 64 * 1024 * 1024 {
                        return Err("space size exceeds 64 MiB".into());
                    }
                    return self.data_zero(n, fill);
                }
                let width = self.symbolic_space(parts[0], line, 1, false)?;
                self.data_zero(width, fill)
            }
            ".ascii" | ".asciz" | ".string" => {
                for p in parts {
                    self.data_bytes(&x86::unquote(p)?)?;
                    if op != ".ascii" {
                        self.data_bytes(&[0])?
                    }
                }
                Ok(())
            }
            ".uleb128" | ".sleb128" => {
                for p in parts {
                    let address = x86::address(p)?;
                    if address.modifier != Modifier::None {
                        return Err("LEB128 relocation modifiers are unsupported".into());
                    }
                    let e = self.symbols.expr(&address.expression);
                    self.leb_expression(e, op == ".sleb128", line)?
                }
                Ok(())
            }
            _ => Err(unsupported_directive(op)),
        }
    }
    /// Source files, line rows, `.ident`, address significance and CFI.
    fn metadata_directive(&mut self, op: &str, args: &str) -> Result<(), String> {
        match op {
            ".file" if args.starts_with('"') => {
                let file = x86::unquote(args)?;
                if file.contains(&0) {
                    return Err("file name contains NUL".into());
                }
                self.source_files.push(file);
                Ok(())
            }
            ".file" => self.debug.parse_file(args),
            ".loc" => {
                if let Some((symbol, number)) = self.debug.loc(self.current, self.offset(), args)? {
                    let id = self.symbols.intern(&x86::symbol(symbol)?);
                    let e = self
                        .symbols
                        .expr(&x86::address(&number.to_string())?.expression);
                    self.set(id, e)?;
                }
                Ok(())
            }
            ".ident" => {
                let value = x86::unquote(args)?;
                let old = self.current;
                let previous = self.previous;
                self.section_metadata(".comment", Some(0x30), false, 1, None)?;
                if self.offset() == 0 {
                    self.bytes(&[0])?;
                }
                self.bytes(&value)?;
                self.bytes(&[0])?;
                self.current = old;
                self.previous = previous;
                Ok(())
            }
            ".addrsig" if args.is_empty() => {
                self.addrsig.get_or_insert_with(Vec::new);
                Ok(())
            }
            ".addrsig_sym" => {
                let name = x86::symbol(args)?;
                self.addrsig.get_or_insert_with(Vec::new).push(name);
                Ok(())
            }
            ".cfi_startproc"
            | ".cfi_endproc"
            | ".cfi_def_cfa_offset"
            | ".cfi_def_cfa_register"
            | ".cfi_def_cfa"
            | ".cfi_offset"
            | ".cfi_restore"
            | ".cfi_same_value"
            | ".cfi_remember_state"
            | ".cfi_restore_state"
            | ".cfi_adjust_cfa_offset"
            | ".cfi_escape"
            | ".cfi_personality"
            | ".cfi_lsda" => metadata::cfi(self, op, args),
            _ => Err(unsupported_directive(op)),
        }
    }
    /// [`Self::eval_symbol`] for callers that discard why it fails, without
    /// formatting a diagnostic: forward references fail on every early pass.
    fn try_eval_symbol(&self, id: SymId, depth: usize) -> Option<(Option<usize>, i128)> {
        if depth > 64 {
            return None;
        }
        let s = self.symbols.get(id)?;
        if let Some(e) = &s.alias {
            return self.try_eval(e, depth + 1);
        }
        Some((Some(s.section?), s.value.into()))
    }
    fn try_eval(&self, e: &Expr, depth: usize) -> Option<(Option<usize>, i128)> {
        let (mut section, mut value) = (None, e.constant);
        if let Some(n) = e.add {
            let (s, v) = self.try_eval_symbol(n, depth)?;
            section = s;
            value += v
        }
        if let Some(n) = e.subtract {
            let (s, v) = self.try_eval_symbol(n, depth)?;
            if s.is_some() {
                if s != section {
                    return None;
                }
                section = None;
            }
            value -= v
        }
        Some((section, value))
    }
    fn eval_symbol(&self, id: SymId, depth: usize) -> Result<(Option<usize>, i128), String> {
        if depth > 64 {
            return Err("cyclic or excessively nested symbol alias".into());
        }
        let undefined = || format!("undefined symbol `{}` in expression", self.symbols.name(id));
        let s = self.symbols.get(id).ok_or_else(undefined)?;
        if let Some(e) = &s.alias {
            return self.eval(e, depth + 1);
        }
        if let Some(section) = s.section {
            Ok((Some(section), s.value.into()))
        } else {
            Err(undefined())
        }
    }
    fn eval(&self, e: &Expr, depth: usize) -> Result<(Option<usize>, i128), String> {
        let (mut section, mut value) = (None, e.constant);
        if let Some(n) = e.add {
            let (s, v) = self.eval_symbol(n, depth)?;
            section = s;
            value += v
        }
        if let Some(n) = e.subtract {
            let (s, v) = self.eval_symbol(n, depth)?;
            if s.is_some() {
                if s != section {
                    return Err("symbol difference requires the same section".into());
                }
                section = None;
            }
            value -= v
        }
        Ok((section, value))
    }
    fn symbol_attributes(&self, id: SymId, depth: usize) -> (SymbolKind, Option<&Expr>) {
        let Some(s) = self.symbols.get(id) else {
            return (SymbolKind::Unknown, None);
        };
        let inherited = if depth < 64 {
            s.alias
                .as_deref()
                .filter(|e| e.subtract.is_none())
                .and_then(|e| e.add)
                .map(|n| self.symbol_attributes(n, depth + 1))
                .unwrap_or((SymbolKind::Unknown, None))
        } else {
            (SymbolKind::Unknown, None)
        };
        (
            if s.kind == SymbolKind::Unknown {
                inherited.0
            } else {
                s.kind
            },
            s.size.as_deref().or(inherited.1),
        )
    }
    fn finish(mut self, report: Option<&mut EncodingReport>) -> Result<Vec<u8>, Error> {
        let err = |s: String| Error::new(0, s);
        self.reference_symbols();
        let (groups, synthetic_signatures) = self.comdat_groups();
        let mut object = Object::new(
            BinaryFormat::Elf,
            if self.arm.is_some() {
                Architecture::Aarch64
            } else {
                Architecture::X86_64
            },
            Endianness::Little,
        );
        for file in &self.source_files {
            object.add_file_symbol(file.clone());
        }
        let sections = self.add_sections(&mut object);
        let identity = self.relocation_identities();
        let symbols = self.add_symbols(
            &mut object,
            &sections,
            &identity,
            &groups,
            &synthetic_signatures,
        )?;
        let symbol = |id: SymId| symbols[id as usize].expect("no such symbol");
        for (signature, members) in &groups {
            object.add_comdat(Comdat {
                kind: ComdatKind::Any,
                symbol: symbol(self.symbols.lookup(signature).unwrap()),
                sections: members.iter().map(|&i| sections[i]).collect(),
            });
        }
        self.add_relocations(&mut object, &sections, &identity, &symbols)?;
        if let (Some(metrics), Some(report)) = (self.metrics.take(), report) {
            *report = metrics.finish(&self.sections, &self.fixes);
        }
        // Move rather than copy the patched data: large sections would
        // otherwise be resident twice before serialization makes a third copy.
        for (i, s) in self.sections.iter_mut().enumerate() {
            if !s.nobits {
                object.set_section_data(sections[i], std::mem::take(&mut s.data), s.align);
            }
        }
        let mut bytes = object.write().map_err(|e| err(e.to_string()))?;
        sections::finalize(
            &mut bytes,
            &self.sections,
            &groups,
            &synthetic_signatures,
            self.addrsig.as_deref(),
        )
        .map_err(err)?;
        Ok(bytes)
    }
    /// Give every relocation target a symbol table entry. A target named like
    /// a section and otherwise undefined becomes that section's symbol.
    fn reference_symbols(&mut self) {
        // Ensure even undefined references receive symbol table entries.
        // Map each name to its first section, as a search in order would.
        let mut section_names = FxHashMap::default();
        for (i, s) in self.sections.iter().enumerate() {
            if let Some(n) = self.symbols.lookup(&s.name) {
                section_names.entry(n).or_insert(i);
            }
        }
        for f in &self.fixes {
            if let Some(n) = f.expr.add {
                let section = section_names.get(&n).copied();
                let sym = self.symbols.entry(n);
                if sym.section.is_none()
                    && sym.alias.is_none()
                    && sym.common.is_none()
                    && let Some(i) = section
                {
                    sym.section = Some(i);
                    sym.kind = SymbolKind::Section;
                }
                if self.arm.is_some() && arm::tls_relocation(f.kind) {
                    sym.kind = SymbolKind::Tls;
                }
                if matches!(
                    f.modifier,
                    Modifier::TpOff
                        | Modifier::GotTpOff
                        | Modifier::DtpOff
                        | Modifier::TlsGd
                        | Modifier::TlsLd
                        | Modifier::TlsDesc
                ) {
                    sym.kind = SymbolKind::Tls;
                }
            }
        }
    }
    /// COMDAT group members by signature, and the signatures that need a
    /// synthetic definition because no other symbol or reference uses the name.
    fn comdat_groups(&mut self) -> (BTreeMap<String, Vec<usize>>, BTreeSet<String>) {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, section) in self.sections.iter().enumerate() {
            if let Some(signature) = &section.group {
                groups.entry(signature.clone()).or_default().push(i);
            }
        }
        // A signature may also be an ordinary external relocation target.
        // Only group-only names may receive a synthetic .group definition.
        let ordinary_references: FxHashSet<_> = if groups.is_empty() {
            FxHashSet::default()
        } else {
            self.fixes
                .iter()
                .map(|f| &f.expr)
                .chain(
                    self.symbols
                        .values()
                        .flat_map(|s| s.alias.iter().chain(s.size.iter()))
                        .map(|e| &**e),
                )
                .flat_map(|e| e.add.into_iter().chain(e.subtract))
                .collect()
        };
        let synthetic_signatures: BTreeSet<_> = groups
            .keys()
            .filter(|name| {
                self.symbols.lookup(name).is_none_or(|id| {
                    !ordinary_references.contains(&id)
                        && self.symbols.get(id).is_none_or(|s| {
                            s.section.is_none() && s.alias.is_none() && s.common.is_none()
                        })
                })
            })
            .cloned()
            .collect();
        for signature in groups.keys() {
            let id = self.symbols.intern(signature);
            self.symbols.entry(id);
        }
        (groups, synthetic_signatures)
    }
    /// Add every section to `object`. Initialized data is attached after
    /// relocation patching.
    fn add_sections(&self, object: &mut Object<'_>) -> Vec<SectionId> {
        let mut sections = Vec::new();
        for s in &self.sections {
            let kind = if s.nobits {
                if s.flags & 0x400 != 0 {
                    SectionKind::UninitializedTls
                } else {
                    SectionKind::UninitializedData
                }
            } else if s.flags & 4 != 0 {
                SectionKind::Text
            } else if s.flags & 0x400 != 0 {
                SectionKind::Tls
            } else if s.flags & 1 != 0 {
                SectionKind::Data
            } else if s.flags & 2 != 0 {
                SectionKind::ReadOnlyData
            } else {
                SectionKind::Other
            };
            let id = object.add_section(Vec::new(), s.name.as_bytes().to_vec(), kind);
            object.section_mut(id).flags = SectionFlags::Elf { sh_flags: s.flags };
            // Initialized data moves in after relocation patching below.
            if s.nobits {
                object.append_section_bss(id, s.size, s.align);
            }
            sections.push(id);
        }
        sections
    }
    /// Symbols that relocations must reference by name rather than through
    /// their section symbol.
    fn relocation_identities(&self) -> FxHashSet<SymId> {
        let identity: FxHashSet<_> = self
            .fixes
            .iter()
            .filter(|f| {
                // A 32-bit data difference against this section becomes PC32
                // below. An absolute positive symbol still needs its identity
                // in that relocation, just like an explicit PC-relative fixup.
                let pc_relative = matches!(f.kind, elf::R_X86_64_PC32 | elf::R_X86_64_PLT32)
                    || matches!(f.kind, elf::R_X86_64_32 | elf::R_X86_64_32S)
                        && f.width == 4
                        && f.expr.subtract.is_some_and(|id| {
                            self.try_eval_symbol(id, 0)
                                .is_some_and(|(section, _)| section == Some(f.section))
                        });
                let merge_target = f.expr.add.is_some_and(|id| {
                    self.try_eval_symbol(id, 0).is_some_and(|(section, _)| {
                        section.is_some_and(|i| self.sections[i].flags & 0x12 == 0x12)
                    })
                });
                merge_target
                    || self.arm.is_some()
                        && (matches!(f.kind, 311 | 312) || arm::tls_relocation(f.kind))
                    || f.modifier != Modifier::None
                    || pc_relative
                        && f.expr.add.is_some_and(|id| {
                            self.try_eval_symbol(id, 0)
                                .is_some_and(|(section, _)| section.is_none())
                        })
            })
            .filter_map(|f| f.expr.add)
            .collect();
        identity
    }
    /// Add the symbol table in name order, dropping temporary local labels.
    /// Returns the object symbol of each [`SymId`] that has one.
    fn add_symbols(
        &self,
        object: &mut Object<'_>,
        sections: &[SectionId],
        identity: &FxHashSet<SymId>,
        groups: &BTreeMap<String, Vec<usize>>,
        synthetic_signatures: &BTreeSet<String>,
    ) -> Result<Vec<Option<SymbolId>>, Error> {
        let err = |s: String| Error::new(0, s);
        let mut retained = identity.clone();
        if let Some(names) = &self.addrsig {
            retained.extend(names.iter().filter_map(|n| self.symbols.lookup(n)));
        }
        let mut symbols = vec![None; self.symbols.names.len()];
        // Temporary local labels without an ELF symbol table entry.
        let discard = |id: SymId, name: &str, s: &Sym, section: Option<usize>, tls: bool| {
            name.starts_with(".L")
                && !s.global
                && !s.weak
                && s.visibility == 0
                && s.common.is_none()
                && !tls
                && !retained.contains(&id)
                && !groups.contains_key(name)
                && (section.is_some() || s.alias.is_some())
                && self.local_symbol(id, 0)
        };
        // Most symbols are plain local labels that cannot fail evaluation
        // below and are discarded there; only the rest need ordering.
        let mut entries: Vec<_> = self
            .symbols
            .iter()
            .map(|(id, s)| (self.symbols.name(id), id, s))
            .filter(|&(name, id, s)| {
                let tls = s.kind == SymbolKind::Tls
                    || s.section
                        .is_some_and(|i| self.sections[i].flags & 0x400 != 0);
                s.kind == SymbolKind::Section
                    || s.alias.is_some()
                    || s.size.is_some()
                    || !discard(id, name, s, s.section, tls)
            })
            .collect();
        entries.sort_unstable_by_key(|&(name, _, _)| name);
        for (name, id, s) in entries {
            if s.kind == SymbolKind::Section {
                symbols[id as usize] = Some(object.section_symbol(sections[s.section.unwrap()]));
                continue;
            }
            let (section, value) = if s.alias.is_some() {
                let (sec, value) = self.eval_symbol(id, 0).map_err(err)?;
                // An absolute ELF64 symbol may spell a negative machine word.
                // Section offsets and values wider than one word still fail.
                let value = if sec.is_none()
                    && (i128::from(i64::MIN)..=i128::from(u64::MAX)).contains(&value)
                {
                    value as u64
                } else {
                    u64::try_from(value).map_err(|_| err("alias value out of range".into()))?
                };
                (sec, value)
            } else {
                (s.section, s.value)
            };
            let (kind, size_expression) = self.symbol_attributes(id, 0);
            let size = if let Some(e) = size_expression {
                let (sec, n) = self.eval(e, 0).map_err(err)?;
                if sec.is_some() {
                    return Err(err("symbol size must be absolute".into()));
                }
                u64::try_from(n).map_err(|_| err("symbol size out of range".into()))?
            } else {
                0
            };
            let tls = kind == SymbolKind::Tls
                || section.is_some_and(|i| self.sections[i].flags & 0x400 != 0);
            if discard(id, name, s, section, tls) {
                continue;
            }
            let synthetic = synthetic_signatures.contains(name);
            let undefined = section.is_none() && s.alias.is_none() && !synthetic;
            let symbol = Symbol {
                name: name.as_bytes().to_vec(),
                value,
                size,
                kind: if tls { SymbolKind::Tls } else { kind },
                scope: if s.global || s.weak || undefined {
                    SymbolScope::Linkage
                } else {
                    SymbolScope::Compilation
                },
                weak: s.weak,
                section: match section {
                    Some(i) => SymbolSection::Section(sections[i]),
                    // A temporary placeholder, patched to the generated .group
                    // section after serialization. Keep it out of layout/evaluation.
                    None if synthetic || s.alias.is_some() => SymbolSection::Absolute,
                    None => SymbolSection::Undefined,
                },
                flags: SymbolFlags::Elf {
                    st_info: ((if s.weak {
                        2
                    } else if s.global || undefined {
                        1
                    } else {
                        0
                    }) << 4)
                        | (if tls {
                            6
                        } else {
                            match kind {
                                SymbolKind::Text => 2,
                                SymbolKind::Data => 1,
                                _ => 0,
                            }
                        }),
                    st_other: s.visibility,
                },
            };
            let symbol_id = if let Some((size, align)) = s.common {
                // ELF common symbols store alignment in st_value. The writer's
                // add_common_symbol API only applies `align` for Mach-O BSS.
                let mut symbol = symbol;
                symbol.value = align;
                object.add_common_symbol(symbol, size, align)
            } else {
                object.add_symbol(symbol)
            };
            symbols[id as usize] = Some(symbol_id);
        }
        Ok(symbols)
    }
    /// Resolve each fixup in place when it is local and absolute or
    /// PC-relative within its section, and otherwise add a relocation.
    fn add_relocations(
        &mut self,
        object: &mut Object<'_>,
        sections: &[SectionId],
        identity: &FxHashSet<SymId>,
        symbols: &[Option<SymbolId>],
    ) -> Result<(), Error> {
        let symbols = |id: SymId| symbols[id as usize].expect("no such symbol");
        for f in &self.fixes {
            let expr = &f.expr;
            let mut kind = f.kind;
            let mut addend = if self.arm.is_none() {
                i128::from(relocation_addend(expr.constant).map_err(|e| Error::new(f.line, e))?)
            } else {
                expr.constant
            };
            let name = expr
                .add
                .ok_or_else(|| Error::new(f.line, "relocation requires a positive symbol"))?;
            let defined = self.try_eval_symbol(name, 0);
            let mut subtract = expr.subtract;
            if let Some(sub) = subtract
                && let Some((None, value)) = self.try_eval_symbol(sub, 0)
            {
                addend -= value;
                subtract = None;
            }
            if self.arm.is_some()
                && subtract.is_none()
                && matches!(kind, 273 | 274 | 279 | 280 | 282 | 283)
                && defined.is_some_and(|(s, _)| s == Some(f.section))
                && self.local_symbol(name, 0)
            {
                let delta = defined.unwrap().1 + addend - i128::from(f.offset);
                let bytes =
                    &mut self.sections[f.section].data[f.offset as usize..f.offset as usize + 4];
                arm::resolve(kind, delta, bytes).map_err(|e| Error::new(f.line, e))?;
                continue;
            }
            let absolute = if let Some(shift) = f.right_shift {
                // ELF cannot represent a shifted relocation. Resolve both
                // labels against the final layout before checking the width.
                let (section, value) = self.eval(expr, 0).map_err(|e| Error::new(f.line, e))?;
                if section.is_some() {
                    return Err(Error::new(
                        f.line,
                        "shifted data requires an absolute difference",
                    ));
                }
                Some(crate::parser::shift_value(value, shift).map_err(|e| Error::new(f.line, e))?)
            } else if subtract.is_some() {
                self.try_eval(expr, 0)
                    .filter(|(s, _)| s.is_none())
                    .map(|(_, n)| n)
            } else if matches!(
                kind,
                elf::R_X86_64_64
                    | elf::R_X86_64_32
                    | elf::R_X86_64_32S
                    | elf::R_X86_64_16
                    | elf::R_X86_64_8
            ) && defined.is_some_and(|(s, _)| s.is_none())
            {
                defined.map(|(_, n)| n + addend)
            } else if matches!(
                kind,
                elf::R_X86_64_PC32 | elf::R_X86_64_PLT32 | elf::R_X86_64_PC8
            ) && defined.is_some_and(|(s, _)| s == Some(f.section))
                && self.local_symbol(name, 0)
            {
                defined.map(|(_, n)| n + addend - i128::from(f.offset))
            } else {
                None
            };
            if let Some(value) = absolute {
                let value = if self.arm.is_none() {
                    relocation_addend(value).map_or(value, i128::from)
                } else if kind == elf::R_X86_64_32S {
                    encode::signed_word(value, 64)
                } else {
                    value
                };
                let bits = u32::from(f.width) * 8;
                let signed = matches!(
                    kind,
                    elf::R_X86_64_PC32
                        | elf::R_X86_64_PLT32
                        | elf::R_X86_64_PC8
                        | elf::R_X86_64_32S
                        | elf::R_X86_64_TPOFF32
                );
                if value < -(1i128 << (bits - 1)) || value >= (1i128 << (bits - u32::from(signed)))
                {
                    return Err(Error::new(
                        f.line,
                        "resolved value does not fit relocation field",
                    ));
                }
                let offset = usize::try_from(f.offset)
                    .map_err(|_| Error::new(f.line, "offset too large"))?;
                self.sections[f.section].data[offset..offset + usize::from(f.width)]
                    .copy_from_slice(&value.to_le_bytes()[..usize::from(f.width)]);
                continue;
            }
            if let Some(sub) = subtract {
                let (sec, value) = self
                    .eval_symbol(sub, 0)
                    .map_err(|e| Error::new(f.line, e))?;
                if sec != Some(f.section)
                    || f.width != 4
                    || !matches!(kind, elf::R_X86_64_32 | elf::R_X86_64_32S)
                {
                    return Err(Error::new(
                        f.line,
                        "unsupported cross-section symbol difference",
                    ));
                }
                kind = elf::R_X86_64_PC32;
                addend += i128::from(f.offset) - value;
            }
            // Relocations against section-relative aliases use their underlying section symbol.
            let debug_reference = self.sections[f.section].name.starts_with(".debug_");
            let symbol = if defined.is_some()
                && (debug_reference || !identity.contains(&name))
                && f.modifier == Modifier::None
                && self.local_symbol(name, 0)
                && self.symbols[name].kind != SymbolKind::Tls
                && !defined.is_some_and(|(section, _)| {
                    section.is_some_and(|sec| self.sections[sec].flags & 0x400 != 0)
                }) {
                let (sec, value) = defined.ok_or_else(|| Error::new(f.line, "unresolved alias"))?;
                if let Some(sec) = sec {
                    addend += value;
                    object.section_symbol(sections[sec])
                } else {
                    // GOT/TLS modifiers still require a linker relocation
                    // even when the referenced symbol is absolute.
                    symbols(name)
                }
            } else {
                symbols(name)
            };
            object
                .add_relocation(
                    sections[f.section],
                    Relocation {
                        offset: f.offset,
                        symbol,
                        addend: if self.arm.is_none() {
                            relocation_addend(addend).map_err(|e| Error::new(f.line, e))?
                        } else {
                            i64::try_from(addend)
                                .map_err(|_| Error::new(f.line, "relocation addend exceeds i64"))?
                        },
                        flags: RelocationFlags::Elf {
                            r_type: if self.arm.is_some() {
                                arm::relocation(kind).map_err(|e| Error::new(f.line, e))?
                            } else {
                                kind
                            },
                        },
                    },
                )
                .map_err(|e| Error::new(f.line, e.to_string()))?;
            if let Some(metrics) = &mut self.metrics {
                let kind = RelocKind::from_r_type(kind).ok_or_else(|| {
                    Error::new(f.line, format!("unsupported x86-64 relocation {kind}"))
                })?;
                metrics
                    .unresolved
                    .push((f.section, f.offset, f.width, kind));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_probe_only_retains_valid_single_operands() {
        for (op, width) in [
            (".byte", 1),
            (".short", 2),
            (".word", 2),
            (".long", 4),
            (".int", 4),
            (".quad", 8),
        ] {
            for literal in ["0", "+1", "-1", "010", "0Xf", "0b11", "0B1"] {
                let (bytes, actual_width) = literal_data(&format!("{op} {literal}\n")).unwrap();
                let address = x86::address(literal).unwrap();
                assert_eq!(actual_width, width);
                assert_eq!(
                    &bytes[..usize::from(width)],
                    &address.expression.constant.to_le_bytes()[..usize::from(width)]
                );
            }
        }
        for text in [
            ".byte symbol",
            ".byte .",
            ".byte 1,2",
            ".byte 1+0",
            ".byte --1",
            ".byte + 1",
            ".byte 0x+1",
            ".byte 0X+1",
            ".byte 0b+1",
            ".byte 0B+1",
            ".byte 08",
            ".byte 256",
            ".byte -129",
            ".short -32769",
            ".quad 18446744073709551616",
            ".quad -9223372036854775809",
            ".byte 1\n.byte 2\n",
            ".byte",
            ".ascii \"a\"",
        ] {
            assert!(literal_data(text).is_none(), "{text}");
        }
        assert_eq!(x86::integer("0B101").unwrap(), 5);
        assert_eq!(x86::integer("0Xff").unwrap(), 255);
        for invalid in ["0x+1", "0X+1", "0b+1", "0B+1"] {
            assert!(x86::integer(invalid).is_err(), "{invalid}");
        }
    }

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
