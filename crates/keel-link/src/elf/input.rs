//! Input ordering and demand-driven archive extraction. No filesystem access.
use super::Machine;
use super::dynamic::Library;
use super::groups::{Metadata, Plan, Strings};
use crate::fx::Map;
use crate::{
    Input, Result,
    elf_selection::{Request, Selection},
};
use object::Object;
use object::read::elf::{ElfFile64, FileHeader};
use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasherDefault, Hasher};

pub(super) struct Named<'a> {
    pub name: String,
    pub bytes: &'a [u8],
    pub file: ElfFile64<'a, object::Endianness>,
    pub strings: Strings<'a>,
    pub groups: Plan,
    pub renames: Renames<'a>,
    /// The number of each global symbol's name in [`Names`], by symbol index.
    pub ids: Vec<u32>,
}

/// A global name with its hash, which the workers that decode inputs compute.
/// The table of names never reads a name again when it grows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Name<'a> {
    hash: u64,
    pub text: &'a str,
}
impl<'a> Name<'a> {
    pub fn new(text: &'a str) -> Self {
        let mut hasher = crate::fx::FxHasher::default();
        hasher.write(text.as_bytes());
        Self {
            hash: hasher.finish(),
            text,
        }
    }
}
impl std::hash::Hash for Name<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}
/// Passes on the hash in a [`Name`].
#[derive(Default)]
pub(super) struct NameHasher(u64);
impl Hasher for NameHasher {
    fn write(&mut self, _: &[u8]) {
        unreachable!("a name hashes as one u64")
    }
    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Every global name of the selected inputs, numbered.
#[derive(Clone, Default)]
pub(super) struct Names<'a> {
    ids: HashMap<Name<'a>, u32, BuildHasherDefault<NameHasher>>,
    list: Vec<Name<'a>>,
}
impl<'a> Names<'a> {
    /// The number of a name, which is new when it equals the old length.
    pub fn id(&mut self, name: Name<'a>) -> u32 {
        let next = self.list.len() as u32;
        let id = *self.ids.entry(name).or_insert(next);
        if id == next {
            self.list.push(name);
        }
        id
    }
    pub fn get(&self, name: Name<'_>) -> Option<u32> {
        self.ids.get(&name).copied()
    }
    pub fn list(&self) -> &[Name<'a>] {
        &self.list
    }
    fn reserve(&mut self, names: usize) {
        self.ids.reserve(names);
        self.list.reserve(names);
    }
}
/// New names for undefined symbols, from `--wrap`.
pub(super) type Renames<'a> = std::sync::Arc<Map<&'a str, &'a str>>;
impl Named<'_> {
    pub(super) fn section_contents<'a>(
        &'a self,
        index: usize,
        bytes: &'a [u8],
        size: u64,
    ) -> (&'a [u8], u64) {
        self.groups
            .frames
            .get(&index)
            .map_or((bytes, size), |frame| {
                (&frame.data, frame.data.len() as u64)
            })
    }
}

pub(super) fn read_object<'a, 'b>(
    input: &'b Named<'a>,
    machine: Machine,
    partial: bool,
) -> Result<&'b ElfFile64<'a, object::Endianness>> {
    let file = &input.file;
    let (architecture, name) = match machine {
        Machine::X86_64 => (object::Architecture::X86_64, "x86-64"),
        Machine::Aarch64 => (object::Architecture::Aarch64, "AArch64"),
    };
    if file.architecture() != architecture
        || (!partial && !file.is_64())
        || !file.is_little_endian()
        || file.kind() != object::ObjectKind::Relocatable
    {
        return Err(if partial {
            format!(
                "{}: expected a little-endian {architecture:?} ELF64 relocatable object",
                input.name
            )
        } else {
            format!("expected a little-endian {name} ELF64 relocatable object")
        }
        .into());
    }
    let header = file.elf_header();
    if !matches!(header.e_ident().os_abi, 0 | 3) || header.e_flags(file.endian()) != 0 {
        const MESSAGE: &str = "unsupported ELF OS ABI or machine flags";
        return Err(if partial {
            format!("{}: {MESSAGE}", input.name).into()
        } else {
            MESSAGE.into()
        });
    }
    Ok(file)
}

#[derive(Default)]
/// The global symbols of an object, as `(index, name)`.
struct Symbols<'data> {
    defined: Vec<Defined<'data>>,
    /// Undefined ones that extract archive members.
    required: Vec<(u32, Name<'data>)>,
    /// Other undefined ones, such as weak references.
    optional: Vec<(u32, Name<'data>)>,
    /// The size of the symbol table.
    count: usize,
}
struct Defined<'data> {
    index: u32,
    name: Name<'data>,
    /// See [`super::definition_rank`].
    rank: u8,
}
fn symbols<'a>(metadata: &Metadata<'a>, plan: &Plan, renames: &Renames<'a>) -> Result<Symbols<'a>> {
    let mut out = Symbols {
        count: metadata.symbols.last().map_or(0, |s| s.index + 1),
        ..Symbols::default()
    };
    for symbol in &metadata.symbols {
        if plan.dead_symbol(symbol.index, symbol.section) {
            if plan.live.contains(&symbol.index)
                && let Some(name) = *symbol.name.as_ref().map_err(Clone::clone)?
            {
                if symbol.weak {
                    out.optional.push((symbol.index as u32, Name::new(name)));
                } else {
                    out.required.push((symbol.index as u32, Name::new(name)));
                }
            }
            continue;
        }
        let Some(name) = *symbol.name.as_ref().map_err(Clone::clone)? else {
            continue;
        };
        if symbol.common && name == "__gnu_lto_slim" {
            return Err(
                "GCC LTO object without machine code is unsupported; compile without -flto or with -ffat-lto-objects"
                    .into(),
            );
        }
        if symbol.section == object::SymbolSection::Undefined {
            let name = renames.get(name).copied().unwrap_or(name);
            if symbol.weak || super::linker_owned(name) {
                out.optional.push((symbol.index as u32, Name::new(name)));
            } else {
                out.required.push((symbol.index as u32, Name::new(name)));
            }
        } else {
            out.defined.push(Defined {
                index: symbol.index as u32,
                name: Name::new(name),
                rank: super::definition_rank(symbol.weak, symbol.common),
            });
        }
    }
    Ok(out)
}

/// LLVM bitcode, plain or in its wrapper: what `clang -flto` writes.
pub(super) fn lto_input(bytes: &[u8]) -> Option<&'static str> {
    (bytes.starts_with(b"BC\xc0\xde") || bytes.starts_with(b"\xde\xc0\x17\x0b"))
        .then_some("LLVM bitcode is unsupported; compile without -flto")
}

struct Member<'a> {
    name: String,
    bytes: &'a [u8],
    metadata: Option<Metadata<'a>>,
    selection: Option<MemberSelection<'a>>,
    #[cfg(test)]
    preparations: usize,
}
struct MemberSelection<'a> {
    conflicts: Vec<bool>,
    symbols: Symbols<'a>,
    groups: Plan,
}
impl<'a> Member<'a> {
    fn new(name: String, bytes: &'a [u8]) -> Self {
        Self {
            name,
            bytes,
            metadata: None,
            selection: None,
            #[cfg(test)]
            preparations: 0,
        }
    }
    fn from_file(
        name: String,
        bytes: &'a [u8],
        file: ElfFile64<'a, object::Endianness>,
    ) -> Result<Self> {
        Ok(Self {
            name,
            bytes,
            metadata: Some(Metadata::from_file(file)?),
            selection: None,
            #[cfg(test)]
            preparations: 0,
        })
    }
    fn prepare(
        &mut self,
        signatures: &BTreeSet<String>,
        renames: &Renames<'a>,
    ) -> Result<&MemberSelection<'a>> {
        let metadata = match self.metadata.take() {
            Some(metadata) => metadata,
            None => Metadata::new(self.bytes)?,
        };
        let metadata = self.metadata.insert(metadata);
        if self
            .selection
            .as_ref()
            .is_none_or(|selection| !metadata.selection_matches(&selection.conflicts, signatures))
        {
            let conflicts = metadata.conflicts(signatures);
            self.choose(conflicts, renames)?;
        }
        Ok(self
            .selection
            .as_ref()
            .expect("member selection was prepared"))
    }
    /// Select the groups of a decoded member that `conflicts` does not discard.
    fn choose(&mut self, conflicts: Vec<bool>, renames: &Renames<'a>) -> Result<()> {
        #[cfg(test)]
        {
            self.preparations += 1;
        }
        let metadata = self.metadata.as_ref().expect("member metadata was decoded");
        let groups = metadata.select(&conflicts)?;
        let symbols = symbols(metadata, &groups, renames)?;
        self.selection = Some(MemberSelection {
            conflicts,
            symbols,
            groups,
        });
        Ok(())
    }
    fn select(self, renames: &Renames<'a>) -> (Named<'a>, Symbols<'a>) {
        let metadata = self.metadata.expect("selected member metadata was decoded");
        let selection = self.selection.expect("selected member was prepared");
        let (file, strings) = metadata.into_file();
        (
            Named {
                name: self.name,
                bytes: self.bytes,
                file,
                strings,
                groups: selection.groups,
                renames: renames.clone(),
                ids: Vec::new(),
            },
            selection.symbols,
        )
    }
}

/// Candidate member indices for one indexed archive symbol in ascending member
/// order, avoiding heap allocation for the common single-provider case.
enum ProviderList {
    One(usize),
    Many(Vec<usize>),
}

impl ProviderList {
    fn push(&mut self, index: usize) {
        match self {
            Self::One(first) => {
                if *first != index {
                    *self = Self::Many(vec![*first, index]);
                }
            }
            Self::Many(list) => list.push(index),
        }
    }

    fn normalize(&mut self) {
        if let Self::Many(list) = self {
            list.sort_unstable();
            list.dedup();
            if list.len() == 1 {
                *self = Self::One(list[0]);
            }
        }
    }

    fn first_available<T>(
        &self,
        min_exclusive: Option<usize>,
        members: &[Option<T>],
    ) -> Option<usize> {
        match self {
            Self::One(idx) => {
                (min_exclusive.is_none_or(|m| *idx > m) && members[*idx].is_some()).then_some(*idx)
            }
            Self::Many(list) => {
                let start = match min_exclusive {
                    Some(m) => list.partition_point(|&i| i <= m),
                    None => 0,
                };
                list[start..]
                    .iter()
                    .copied()
                    .find(|&i| members[i].is_some())
            }
        }
    }
}

type ArchiveIndex<'a> = HashMap<Name<'a>, ProviderList, BuildHasherDefault<NameHasher>>;

mod ahead;

struct ArchiveState<'a> {
    members: Vec<Option<Member<'a>>>,
    /// Parsed SysV `/` or `/SYM64` symbol table. `None` when absent or
    /// malformed (falling back to a full member scan).
    index: Option<ArchiveIndex<'a>>,
}

/// Parse a SysV `/` (32-bit BE) or `/SYM64` (64-bit BE) archive symbol table
/// when present as the archive's first member. Returns `None` if absent or
/// malformed so callers fall back to a full member scan.
fn parse_sysv_index<'a>(bytes: &'a [u8], data_offsets: &[u64]) -> Option<ArchiveIndex<'a>> {
    if !bytes.starts_with(b"!<arch>\n") {
        return None;
    }
    let first_header = bytes.get(8..68)?;
    if &first_header[58..60] != b"`\n" {
        return None;
    }
    let raw_name = first_header[..16].trim_ascii_end();
    let is_64 = match raw_name {
        b"/" => false,
        b"/SYM64/" | b"/SYM64" => true,
        _ => return None,
    };
    let symtab_size: usize = std::str::from_utf8(&first_header[48..58])
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let symtab_end = 68usize.checked_add(symtab_size)?;
    let body = bytes.get(68..symtab_end)?;

    let mut data_to_index = Map::<u64, usize>::default();
    data_to_index.reserve(data_offsets.len());
    for (i, &offset) in data_offsets.iter().enumerate() {
        data_to_index.insert(offset, i);
    }

    let mut header_to_index = Map::<u64, usize>::default();
    header_to_index.reserve(data_offsets.len());
    let mut at = (symtab_end + 1) & !1;
    while at < bytes.len() {
        let header = bytes.get(at..at.checked_add(60)?)?;
        if &header[58..60] != b"`\n" {
            return None;
        }
        let size: usize = std::str::from_utf8(&header[48..58])
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let data_start = at.checked_add(60)?;
        let data_end = data_start.checked_add(size)?;
        if data_end > bytes.len() {
            return None;
        }
        let payload_start = if let Some(rest) = header[..16].strip_prefix(b"#1/") {
            let len: usize = std::str::from_utf8(rest).ok()?.trim().parse().ok()?;
            data_start.checked_add(len)?
        } else {
            data_start
        };
        if let Some(&member_idx) = data_to_index.get(&(payload_start as u64)) {
            header_to_index.insert(at as u64, member_idx);
        }
        at = (data_end + 1) & !1;
    }
    if header_to_index.len() != data_offsets.len() {
        return None;
    }

    let (count, entry_size, offsets_start) = if is_64 {
        let count = usize::try_from(u64::from_be_bytes(body.get(0..8)?.try_into().ok()?)).ok()?;
        (count, 8usize, 8usize)
    } else {
        let count = u32::from_be_bytes(body.get(0..4)?.try_into().ok()?) as usize;
        (count, 4usize, 4usize)
    };
    let offsets_end = offsets_start.checked_add(count.checked_mul(entry_size)?)?;
    if offsets_end > body.len() {
        return None;
    }

    let mut index = ArchiveIndex::default();
    index.reserve(count);
    let mut str_pos = offsets_end;
    // Checking the encoding of all names at once costs less.
    let names = std::str::from_utf8(&body[offsets_end..]).ok();
    for i in 0..count {
        let off_at = offsets_start + i * entry_size;
        let member_offset = if is_64 {
            u64::from_be_bytes(body[off_at..off_at + 8].try_into().ok()?)
        } else {
            u64::from(u32::from_be_bytes(
                body[off_at..off_at + 4].try_into().ok()?,
            ))
        };
        let &member_idx = header_to_index.get(&member_offset)?;
        let nul = std::ffi::CStr::from_bytes_until_nul(body.get(str_pos..)?)
            .ok()?
            .count_bytes();
        let range = str_pos - offsets_end..str_pos - offsets_end + nul;
        let name = match names {
            Some(names) => &names[range],
            None => std::str::from_utf8(&body[str_pos..str_pos + nul]).ok()?,
        };
        str_pos += nul + 1;
        index
            .entry(Name::new(name))
            .and_modify(|list| list.push(member_idx))
            .or_insert(ProviderList::One(member_idx));
    }
    for list in index.values_mut() {
        list.normalize();
    }
    Some(index)
}

/// Active symbol demand and definition ranks across the link, by name number.
struct Demand<'a, 'd> {
    available: Option<&'d dyn Fn(&str) -> bool>,
    names: Names<'a>,
    states: Vec<State>,
    /// Every name that extracted or can still extract a member. The state
    /// tells whether it does.
    open: Vec<u32>,
}

#[derive(Clone, Copy, Default)]
struct State {
    /// The definition's rank, or 0 without one.
    rank: u8,
    /// Whether the name is required and not defined yet.
    unresolved: bool,
}
impl State {
    /// Whether an archive member that defines the name is wanted. A common
    /// symbol gives way to a real definition.
    fn wanted(self) -> bool {
        self.unresolved || self.rank == 2
    }
}

impl<'a, 'd> Demand<'a, 'd> {
    fn new(entry: &'a str, available: Option<&'d dyn Fn(&str) -> bool>) -> Self {
        let mut demand = Self {
            available,
            names: Names::default(),
            states: Vec::new(),
            open: Vec::new(),
        };
        let entry = demand.id(Name::new(entry));
        demand.states[entry as usize].unresolved = true;
        demand.open.push(entry);
        demand
    }

    fn id(&mut self, name: Name<'a>) -> u32 {
        let id = self.names.id(name);
        self.states
            .resize(self.names.list().len(), State::default());
        id
    }

    fn state(&self, name: Name<'_>) -> State {
        let id = self.names.get(name);
        id.map_or(State::default(), |id| self.states[id as usize])
    }

    fn wanted(&self, id: u32) -> bool {
        self.states[id as usize].wanted()
    }

    /// The names that archive members can still provide.
    fn open(&mut self) -> &[u32] {
        self.open.retain(|&id| self.states[id as usize].wanted());
        &self.open
    }

    fn require(&mut self, name: Name<'a>) -> u32 {
        let id = self.id(name);
        let state = self.states[id as usize];
        if state.rank != 0 || state.unresolved {
            return id;
        }
        let available = self.available.is_some_and(|available| available(name.text));
        if !available {
            self.states[id as usize].unresolved = true;
            self.open.push(id);
        }
        id
    }

    fn define(&mut self, name: Name<'a>, rank: u8) -> u32 {
        let id = self.id(name);
        let state = &mut self.states[id as usize];
        let old = state.rank;
        state.unresolved = false;
        state.rank = old.max(rank);
        if old != 2 && state.rank == 2 {
            self.open.push(id);
        }
        id
    }

    /// Absorb one selected object's symbols. Returns their name numbers by
    /// symbol index. The names that newly became unresolved or tentative
    /// commons, which can extract members, are at the end of `open`.
    fn absorb(&mut self, summary: Symbols<'a>) -> Vec<u32> {
        let mut ids = vec![super::UNBOUND; summary.count];
        for symbol in summary.defined {
            ids[symbol.index as usize] = self.define(symbol.name, symbol.rank);
        }
        for (index, name) in summary.required {
            ids[index as usize] = self.require(name);
        }
        for (index, name) in summary.optional {
            ids[index as usize] = self.id(name);
        }
        ids
    }

    fn wants(&self, defined: &[Defined<'_>]) -> bool {
        defined.iter().any(|symbol| {
            let state = self.state(symbol.name);
            state.unresolved || (symbol.rank == 3 && state.rank == 2)
        })
    }
}
/// Normal left-to-right archives, rescanned to a fixed point within each
/// archive. Undefined weak references do not cause extraction. Thin archives
/// would require filesystem access and are deliberately rejected.
pub(super) fn prepare<'a>(
    inputs: &[Input<'a>],
    entry: &'a str,
    undefined: &'a [String],
) -> Result<super::Prepared<'a>> {
    let requests = undefined
        .iter()
        .map(|name| Request::Undefined(name))
        .chain(inputs.iter().map(|input| Request::File {
            name: input.name,
            bytes: input.bytes,
        }))
        .collect::<Vec<_>>();
    let (prepared, _) = prepare_requests(&requests, entry, None)?;
    Ok(prepared)
}

impl<'a> ArchiveState<'a> {
    fn new(input: Input<'a>) -> Result<Self> {
        let archive =
            object::read::archive::ArchiveFile::parse(input.bytes).map_err(|e| e.to_string())?;
        if archive.is_thin() {
            return Err("thin archives are unsupported; use a regular archive".into());
        }
        let mut members = Vec::new();
        let mut data_offsets = Vec::new();
        for member in archive.members() {
            let member = member.map_err(|e| e.to_string())?;
            // `object` treats `/SYM64/` as a GNU64 index, but not `/SYM64` without
            // a trailing slash. Skip a leading `/SYM64` symbol table member too.
            if member.file_range().0 == 68 && member.name() == b"/SYM64" {
                continue;
            }
            let bytes = member.data(input.bytes).map_err(|e| e.to_string())?;
            let name = format!("{}({})", input.name, String::from_utf8_lossy(member.name()));
            data_offsets.push(member.file_range().0);
            members.push(Some(Member::new(name, bytes)));
        }
        let index = parse_sysv_index(input.bytes, &data_offsets);
        Ok(Self { members, index })
    }

    /// Prepare the members in `ready` that were not, together.
    fn prepare_ready(
        &mut self,
        ready: &BTreeSet<usize>,
        signatures: &BTreeSet<String>,
        renames: &Renames<'a>,
    ) {
        let mut batch = Vec::new();
        for &i in ready {
            if let Some(member) = self.members[i].take_if(|m| m.metadata.is_none()) {
                batch.push((i, member));
            }
        }
        let prepared = super::parallel_map(
            batch,
            |(_, member)| member.bytes.len(),
            DECODED_PER_WORKER,
            |(i, mut member)| {
                // Whoever needs the member prepares it again and reports this.
                let _ = member.prepare(signatures, renames);
                (i, member)
            },
        );
        for (i, member) in prepared {
            self.members[i] = Some(member);
        }
    }
}

/// Input bytes that keep one more thread busy while decoding.
const DECODED_PER_WORKER: usize = 1 << 19;

/// Decode an object or a shared library.
fn decode(input: Input<'_>) -> Result<Decoded<'_>> {
    let file = ElfFile64::<object::Endianness>::parse(input.bytes).map_err(|e| {
        if let Some(message) = lto_input(input.bytes) {
            message.into()
        } else if object::File::parse(input.bytes).is_err()
            && (input.bytes.windows(5).any(|w| w == b"GROUP")
                || input.bytes.windows(5).any(|w| w == b"INPUT"))
        {
            "GNU linker scripts are unsupported; pass concrete ELF libraries (e.g. -l:libc.so.6)"
                .into()
        } else {
            e.to_string()
        }
    })?;
    if file.kind() == object::ObjectKind::Dynamic {
        let library = Library::parse_file(input.name, input.bytes, file)?;
        return Ok(Decoded::Library(Box::new(library)));
    }
    let member = Member::from_file(input.name.into(), input.bytes, file)?;
    Ok(Decoded::Object(Box::new(member)))
}

/// An input decoded before selection reaches it.
enum Decoded<'a> {
    Archive(ArchiveState<'a>),
    Object(Box<Member<'a>>),
    Library(Box<Library<'a>>),
}

impl<'a> Decoded<'a> {
    /// `None` for an invalid input. Selection decodes it again in order, so it
    /// reports the first error of the command line.
    fn new(input: Input<'a>) -> Option<Self> {
        if input.bytes.starts_with(b"!<arch>\n") {
            return ArchiveState::new(input).ok().map(Self::Archive);
        }
        decode(input).ok()
    }

    /// The number of global definitions in the members chosen ahead.
    fn defined(&self) -> usize {
        let count = |member: &Member<'_>| {
            let selection = member.selection.as_ref();
            selection.map_or(0, |selection| selection.symbols.defined.len())
        };
        match self {
            Self::Archive(archive) => archive.members.iter().flatten().map(count).sum(),
            Self::Object(object) => count(object),
            Self::Library(_) => 0,
        }
    }

    /// The bytes that [`Decoded::new`] reads, roughly.
    fn cost(input: &Input<'_>) -> usize {
        let bytes = input.bytes;
        if bytes.starts_with(b"!<arch>\n") {
            // The size of the first member, the symbol table.
            let size = bytes.get(56..66).and_then(|s| std::str::from_utf8(s).ok());
            let size = size.and_then(|s| s.trim().parse::<usize>().ok());
            return size.unwrap_or(0).min(bytes.len());
        }
        let shared = bytes.get(16..18) == Some(&[3, 0]);
        if shared {
            bytes.len() / 16
        } else {
            bytes.len()
        }
    }

    fn all(requests: &[Request<'a>]) -> Vec<Option<Self>> {
        let inputs = requests.iter().map(|request| match *request {
            Request::File { name, bytes } => Some(Input { name, bytes }),
            _ => None,
        });
        super::parallel_map(
            inputs.collect(),
            |input| input.as_ref().map_or(0, Self::cost),
            DECODED_PER_WORKER,
            |input| Self::new(input?),
        )
    }
}

impl<'a> Selection<'a> {
    /// Select objects using lazy archives, whole-archive controls, and nested groups.
    ///
    /// Each archive occurrence extracts a member at most once. Group rescans
    /// continue only when a pass adds an object or shared library, bounding the
    /// fixed point by the input and archive-member counts. COMDAT signatures
    /// belong only to selected objects. Undefined weak references do not cause
    /// extraction. Every group must have matching start and end controls.
    ///
    /// # Errors
    /// Returns an error for unbalanced groups, malformed inputs, thin archives,
    /// or conflicting shared-library interfaces. This does not perform ET_REL
    /// output or resolve final link errors such as duplicate strong definitions.
    pub fn prepare(requests: &[Request<'a>], entry: &'a str) -> Result<Self> {
        let (prepared, inputs) = prepare_requests(requests, entry, None)?;
        Ok(Self {
            inputs,
            prepared,
            entry: entry.into(),
        })
    }
}

/// The selection, and every concrete input that it uses.
pub(super) type Prepared<'a> = (super::Prepared<'a>, Vec<(String, &'a [u8])>);

pub(super) fn prepare_requests<'a>(
    requests: &[Request<'a>],
    entry: &'a str,
    available: Option<&dyn Fn(&str) -> bool>,
) -> Result<Prepared<'a>> {
    let mut depth = 0usize;
    let mut whole = false;
    let mut as_needed = false;
    let mut states = Vec::new();
    let mut modes = Vec::with_capacity(requests.len());
    for request in requests {
        match request {
            Request::StartGroup => depth += 1,
            Request::EndGroup => {
                depth = depth
                    .checked_sub(1)
                    .ok_or("--end-group without --start-group")?;
            }
            Request::WholeArchive => whole = true,
            Request::NoWholeArchive => whole = false,
            Request::AsNeeded => as_needed = true,
            Request::NoAsNeeded => as_needed = false,
            Request::PushState => states.push((whole, as_needed)),
            Request::PopState => {
                (whole, as_needed) = states.pop().ok_or("--pop-state without --push-state")?;
            }
            Request::File { .. } | Request::Undefined(_) | Request::Wrap(_) => {}
        }
        modes.push((whole, as_needed));
    }
    if depth != 0 {
        return Err("--start-group without --end-group".into());
    }
    let mut concrete = Vec::new();
    let mut visited = vec![false; requests.len()];
    let mut remaining: Vec<Option<ArchiveState<'a>>> = (0..requests.len()).map(|_| None).collect();
    let mut groups = Vec::new();
    let mut position = 0;
    let mut selected = Vec::new();
    let mut signatures = BTreeSet::new();
    let mut libraries = Vec::new();
    let mut demand = Demand::new(entry, available);
    let mut renames = Map::default();
    for request in requests {
        match request {
            Request::Undefined(name) => {
                demand.require(Name::new(name));
            }
            Request::Wrap(wrap) => {
                renames.insert(wrap.symbol.as_str(), wrap.wrapper.as_str());
                renames.insert(wrap.real.as_str(), wrap.symbol.as_str());
            }
            _ => {}
        }
    }
    let renames = Renames::new(renames);
    let mut decoded = Decoded::all(requests);
    if available.is_none() {
        let roots = demand
            .open
            .iter()
            .map(|&id| demand.names.list()[id as usize]);
        ahead::decode(&mut decoded, &modes, roots, &renames);
    }
    ahead::choose(&mut decoded, &renames);
    let decoded_names = decoded.iter().flatten().map(Decoded::defined).sum();
    demand.names.reserve(decoded_names);
    demand.states.reserve(decoded_names);
    while position < requests.len() {
        let index = position;
        position += 1;
        let (name, bytes) = match requests[index] {
            Request::StartGroup => {
                groups.push((index, concrete.len()));
                continue;
            }
            Request::EndGroup => {
                let (start, before) = groups.pop().expect("group balance was validated");
                if concrete.len() != before {
                    position = start;
                }
                continue;
            }
            Request::WholeArchive
            | Request::NoWholeArchive
            | Request::AsNeeded
            | Request::NoAsNeeded
            | Request::PushState
            | Request::PopState
            | Request::Undefined(_)
            | Request::Wrap(_) => continue,
            Request::File { name, bytes } => (name, bytes),
        };
        let input = Input { name, bytes };
        let (whole_archive, as_needed) = modes[index];
        let result = (|| -> Result<()> {
            if input.bytes.starts_with(b"!<arch>\n") || input.bytes.starts_with(b"!<thin>\n") {
                if remaining[index].is_none() {
                    remaining[index] = Some(match decoded[index].take() {
                        Some(Decoded::Archive(state)) => state,
                        _ => ArchiveState::new(input)?,
                    });
                }
                let state = remaining[index].as_mut().expect("archive was parsed");
                if state.index.is_some() && !whole_archive {
                    let mut ready = BTreeSet::<usize>::new();
                    let mut waiting = Map::<usize, Vec<(Name<'a>, u32)>>::default();
                    let archive_index = state.index.take().expect("indexed archive");
                    let queue =
                        |(name, id): (Name<'a>, u32),
                         min_exclusive: Option<usize>,
                         members: &[Option<Member<'a>>],
                         ready: &mut BTreeSet<usize>,
                         waiting: &mut Map<usize, Vec<(Name<'a>, u32)>>| {
                            if let Some(list) = archive_index.get(&name)
                                && let Some(candidate) =
                                    list.first_available(min_exclusive, members)
                            {
                                ready.insert(candidate);
                                let entry = waiting.entry(candidate).or_default();
                                if !entry.contains(&(name, id)) {
                                    entry.push((name, id));
                                }
                            }
                        };
                    demand.open();
                    for &id in &demand.open {
                        let name = demand.names.list()[id as usize];
                        queue((name, id), None, &state.members, &mut ready, &mut waiting);
                    }
                    while let Some(&i) = ready.first() {
                        if state.members[i]
                            .as_ref()
                            .is_some_and(|m| m.metadata.is_none())
                        {
                            state.prepare_ready(&ready, &signatures, &renames);
                        }
                        ready.remove(&i);
                        let members = &mut state.members;
                        let names = waiting.remove(&i).unwrap_or_default();
                        if members[i].is_none() {
                            for name in names {
                                if demand.wanted(name.1) {
                                    queue(name, Some(i), members, &mut ready, &mut waiting);
                                }
                            }
                            continue;
                        }
                        if !names.iter().any(|&(_, id)| demand.wanted(id)) {
                            continue;
                        }
                        let member = members[i].as_mut().expect("occupied member");
                        if let Err(error) = member.prepare(&signatures, &renames) {
                            return Err(format!("{}: {error}", member.name).into());
                        }
                        let plan = member.selection.as_ref().expect("member was prepared");
                        if demand.wants(&plan.symbols.defined) {
                            let (mut member, summary) =
                                members[i].take().expect("occupied member").select(&renames);
                            concrete.push((member.name.clone(), member.bytes));
                            signatures.extend(member.groups.signatures.iter().cloned());
                            let old = demand.open.len();
                            member.ids = demand.absorb(summary);
                            for &id in &demand.open[old..] {
                                let name = demand.names.list()[id as usize];
                                queue((name, id), None, members, &mut ready, &mut waiting);
                            }
                            selected.push(member);
                        }
                        for name in names {
                            if demand.wanted(name.1) {
                                queue(name, Some(i), members, &mut ready, &mut waiting);
                            }
                        }
                    }
                    state.index = Some(archive_index);
                } else {
                    let members = &mut state.members;
                    // Fallback full member scan (unindexed archive, malformed
                    // symbol table, or --whole-archive). Keep the input-order
                    // frontier lazy: an earlier member needs another visit only
                    // for new demand, a common that can be replaced, or a change
                    // to its COMDAT selection.
                    let mut providers = Map::<&str, (usize, Option<usize>)>::default();
                    let mut groups_seen = BTreeSet::new();
                    let mut ready = BTreeSet::<usize>::new();
                    let mut unseen = 0..members.len();
                    while let Some(i) = ready.pop_first().or_else(|| unseen.next()) {
                        let Some(member) = &mut members[i] else {
                            continue;
                        };
                        if let Err(error) = member.prepare(&signatures, &renames) {
                            return Err(format!("{}: {error}", member.name).into());
                        }
                        let plan = member.selection.as_ref().expect("member was prepared");
                        if !whole_archive && !demand.wants(&plan.symbols.defined) {
                            groups_seen.extend(plan.groups.signatures.iter().cloned());
                            for symbol in &plan.symbols.defined {
                                let (_, strong) =
                                    providers.entry(symbol.name.text).or_insert((i, None));
                                if symbol.rank == 3 {
                                    strong.get_or_insert(i);
                                }
                            }
                            continue;
                        }
                        let (mut member, summary) =
                            members[i].take().expect("occupied member").select(&renames);
                        if member
                            .groups
                            .signatures
                            .iter()
                            .any(|s| groups_seen.contains(s))
                        {
                            // A discarded group can invalidate a cached provider.
                            // Rebuild in order to retain the first diagnostic too.
                            unseen = 0..members.len();
                            groups_seen.clear();
                            providers.clear();
                            ready.clear();
                        } else if !providers.is_empty() {
                            for &(_, name) in &summary.required {
                                if demand.state(name).rank == 0
                                    && let Some(&(provider, _)) = providers.get(name.text)
                                {
                                    ready.insert(provider);
                                }
                            }
                            for symbol in &summary.defined {
                                if symbol.rank == 2
                                    && let Some(&(_, Some(strong))) =
                                        providers.get(symbol.name.text)
                                {
                                    ready.insert(strong);
                                }
                            }
                        }
                        concrete.push((member.name.clone(), member.bytes));
                        signatures.extend(member.groups.signatures.iter().cloned());
                        member.ids = demand.absorb(summary);
                        selected.push(member);
                    }
                }
            } else {
                if visited[index] {
                    return Ok(());
                }
                visited[index] = true;
                let input_decoded = match decoded[index].take() {
                    Some(decoded) => decoded,
                    None => decode(input)?,
                };
                if let Decoded::Library(library) = input_decoded {
                    let mut library = *library;
                    library.as_needed = as_needed;
                    if let Some(existing) = libraries
                        .iter_mut()
                        .find(|l: &&mut Library| l.needed == library.needed)
                    {
                        if existing.exports != library.exports {
                            return Err(format!(
                                "conflicting interfaces for shared-library SONAME `{}`",
                                library.needed
                            )
                            .into());
                        }
                        existing.as_needed &= as_needed;
                        return Ok(());
                    }
                    if let Some(name) = library.required.iter().find(|n| super::linker_owned(n)) {
                        return Err(format!(
                            "shared library requires reserved linker-owned symbol `{name}`"
                        )
                        .into());
                    }
                    for &name in library.exports.keys() {
                        let name = Name::new(name);
                        if demand.state(name).rank == 0 {
                            demand.define(name, 3);
                        }
                    }
                    for &name in &library.required {
                        demand.require(Name::new(name));
                    }
                    libraries.push(library);
                    concrete.push((input.name.into(), input.bytes));
                } else if let Decoded::Object(mut member) = input_decoded {
                    member.prepare(&signatures, &renames)?;
                    let (mut member, summary) = member.select(&renames);
                    signatures.extend(member.groups.signatures.iter().cloned());
                    member.ids = demand.absorb(summary);
                    concrete.push((input.name.into(), input.bytes));
                    selected.push(member);
                }
            }
            Ok(())
        })();
        result.map_err(|e| format!("{}: {e}", input.name))?;
    }
    let prepared = super::Prepared {
        inputs: selected,
        libraries,
        names: demand.names,
    };
    Ok((prepared, concrete))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_member_reuses_metadata_until_its_comdat_selection_changes() {
        let bytes = keel_asm::x86::assemble_object(
            ".section .text.choice,\"axG\",@progbits,key,comdat\n.globl choice\nchoice: ret\n",
        )
        .unwrap();
        let mut member = Member::new("choice.o".into(), &bytes);
        let mut selected = BTreeSet::new();
        member.prepare(&selected, &Renames::default()).unwrap();
        assert_eq!(member.preparations, 1);
        assert!(
            member
                .selection
                .as_ref()
                .unwrap()
                .symbols
                .defined
                .iter()
                .any(|symbol| symbol.name.text == "choice")
        );
        assert!(
            selected.is_empty(),
            "unselected members do not reserve signatures"
        );
        selected.insert("unrelated".into());
        member.prepare(&selected, &Renames::default()).unwrap();
        member.prepare(&selected, &Renames::default()).unwrap();
        assert_eq!(
            member.preparations, 1,
            "unrelated selections retain the cached plan"
        );
        selected.insert("key".into());
        member.prepare(&selected, &Renames::default()).unwrap();
        assert_eq!(member.preparations, 2);
        assert!(
            !member
                .selection
                .as_ref()
                .unwrap()
                .symbols
                .defined
                .iter()
                .any(|symbol| symbol.name.text == "choice")
        );
        member.prepare(&selected, &Renames::default()).unwrap();
        assert_eq!(member.preparations, 2);
    }

    fn append_sysv_member(out: &mut Vec<u8>, label: &str, body: &[u8]) -> usize {
        let offset = out.len();
        out.extend_from_slice(
            format!(
                "{label:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                0,
                0,
                0,
                "100644",
                body.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(body);
        if !out.len().is_multiple_of(2) {
            out.push(b'\n');
        }
        offset
    }

    fn build_elf_archive(
        symtab: Option<&str>,
        members: &[(&str, &[u8])],
        symbols: &[(&str, usize)],
    ) -> Vec<u8> {
        let mut out = b"!<arch>\n".to_vec();
        let Some(symtab) = symtab else {
            for &(name, body) in members {
                append_sysv_member(&mut out, &format!("{name}/"), body);
            }
            return out;
        };
        let is_64 = symtab.starts_with("/SYM64");
        let strtab_size: usize = symbols.iter().map(|(s, _)| s.len() + 1).sum();
        let index_size = if is_64 {
            8 + symbols.len() * 8 + strtab_size
        } else {
            4 + symbols.len() * 4 + strtab_size
        };
        let symtab_header = append_sysv_member(&mut out, symtab, &vec![0u8; index_size]);
        let symtab_data = symtab_header + 60;

        let mut offsets = Vec::with_capacity(members.len());
        for &(name, body) in members {
            offsets.push(append_sysv_member(&mut out, &format!("{name}/"), body));
        }

        let mut index = Vec::with_capacity(index_size);
        if is_64 {
            index.extend_from_slice(&(symbols.len() as u64).to_be_bytes());
            for &(_, member) in symbols {
                index.extend_from_slice(&(offsets[member] as u64).to_be_bytes());
            }
        } else {
            index.extend_from_slice(&(symbols.len() as u32).to_be_bytes());
            for &(_, member) in symbols {
                index.extend_from_slice(&(offsets[member] as u32).to_be_bytes());
            }
        }
        for &(sym, _) in symbols {
            index.extend_from_slice(sym.as_bytes());
            index.push(0);
        }
        out[symtab_data..symtab_data + index_size].copy_from_slice(&index);
        out
    }

    #[test]
    fn members_decoded_ahead_match_the_ones_selected_alone() {
        let object = |text: &str| keel_asm::x86::assemble_object(text).unwrap();
        // Each member shares a group with the others and needs the next one.
        let member = |name: &str, next: &str| {
            object(&format!(
                ".text\n.globl {name}\n{name}: call {next}\nret\n\
                 .section .text.shared,\"axG\",@progbits,shared,comdat\n\
                 .weak shared\nshared: ret\n"
            ))
        };
        let main = object(".globl _start\n_start: call a\nret\n");
        let bodies = [
            member("c", "d"),
            member("a", "b"),
            member("unused", "a"),
            member("b", "c"),
        ];
        let names = ["c", "a", "unused", "b"];
        let members: Vec<_> = names
            .into_iter()
            .zip(bodies.iter().map(Vec::as_slice))
            .collect();
        let index: Vec<_> = names.into_iter().enumerate().map(|(i, n)| (n, i)).collect();
        let first = build_elf_archive(Some("/"), &members, &index);
        let last = member("d", "a");
        // Without an index, selection scans the members.
        let second = build_elf_archive(None, &[("d", &last)], &[]);
        let requests = [
            ("main.o", &main),
            ("first.a", &first),
            ("second.a", &second),
        ]
        .map(|(name, bytes)| Request::File { name, bytes });
        let select = |workers| {
            crate::parallel::FORCED_WORKERS.set(Some(workers));
            let (prepared, _) = prepare_requests(&requests, "_start", None).unwrap();
            crate::parallel::FORCED_WORKERS.set(None);
            let inputs = prepared.inputs.into_iter();
            let summary = inputs.map(|input| (input.name, input.groups.discarded, input.ids));
            (summary.collect::<Vec<_>>(), prepared.names.list().len())
        };
        let alone = select(1);
        let names: Vec<_> = alone.0.iter().map(|(name, ..)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "main.o",
                "first.a(a)",
                "first.a(b)",
                "first.a(c)",
                "second.a(d)"
            ]
        );
        // Only the first selected member keeps the group.
        let kept = alone
            .0
            .iter()
            .filter(|(_, discarded, _)| discarded.is_empty());
        assert_eq!(kept.count(), 2, "{alone:?}");
        for workers in [2, 4] {
            assert_eq!(select(workers), alone);
        }
    }

    #[test]
    fn sysv_and_sym64_lazy_extraction_skips_unreferenced_invalid_members() {
        let asm = |src: &str| keel_asm::x86::assemble_object(src).unwrap();
        let start = asm(".text\n.globl _start\n_start: call first\nret\n");
        let first = asm(".text\n.globl first\nfirst: jmp back\n");
        let back = asm(".text\n.globl back\nback: ret\n");
        let invalid = b"definitely not a valid ELF64 object";

        let unindexed = build_elf_archive(None, &[("back.o", &back), ("first.o", &first)], &[]);
        let full_scan = Selection::prepare(
            &[
                Request::File {
                    name: "start.o",
                    bytes: &start,
                },
                Request::File {
                    name: "lib.a",
                    bytes: &unindexed,
                },
            ],
            "_start",
        )
        .unwrap();
        let expected: Vec<_> = full_scan
            .inputs()
            .iter()
            .map(|i| i.name.to_owned())
            .collect();
        assert_eq!(expected, vec!["start.o", "lib.a(first.o)", "lib.a(back.o)"]);

        let members: &[(&str, &[u8])] = &[
            ("back.o", &back),
            ("unused_bad.o", invalid),
            ("first.o", &first),
        ];
        let symbols = &[("back", 0), ("unused", 1), ("first", 2)];

        for symtab in ["/", "/SYM64/", "/SYM64"] {
            let indexed = build_elf_archive(Some(symtab), members, symbols);
            let sel = Selection::prepare(
                &[
                    Request::File {
                        name: "start.o",
                        bytes: &start,
                    },
                    Request::File {
                        name: "lib.a",
                        bytes: &indexed,
                    },
                ],
                "_start",
            )
            .unwrap();
            let actual: Vec<_> = sel.inputs().iter().map(|i| i.name.to_owned()).collect();
            assert_eq!(actual, expected, "symtab={symtab}");

            // Demanding the invalid member still parses it and reports its error.
            let demand_bad = asm(".text\n.globl _start\n_start: call unused\nret\n");
            let err = Selection::prepare(
                &[
                    Request::File {
                        name: "start.o",
                        bytes: &demand_bad,
                    },
                    Request::File {
                        name: "lib.a",
                        bytes: &indexed,
                    },
                ],
                "_start",
            )
            .unwrap_err();
            assert!(err.contains("lib.a(unused_bad.o)"), "{symtab}: {err}");

            // --whole-archive still parses and includes every member.
            let err = Selection::prepare(
                &[
                    Request::File {
                        name: "start.o",
                        bytes: &start,
                    },
                    Request::WholeArchive,
                    Request::File {
                        name: "lib.a",
                        bytes: &indexed,
                    },
                    Request::NoWholeArchive,
                ],
                "_start",
            )
            .unwrap_err();
            assert!(err.contains("lib.a(unused_bad.o)"), "{symtab}: {err}");
        }
    }

    #[test]
    fn sysv_lazy_extraction_preserves_groups_common_overrides_and_fallback() {
        let asm = |src: &str| keel_asm::x86::assemble_object(src).unwrap();
        let start = asm(".text\n.globl _start\n_start: call from_a\nret\n.comm shared,8,8\n");
        let from_a = asm(".text\n.globl from_a\nfrom_a: call from_b\nret\n");
        let from_b = asm(".text\n.globl from_b\nfrom_b: call back_a\nret\n");
        let back_a = asm(".text\n.globl back_a\nback_a: ret\n");
        let common_shared = asm(".comm shared,8,8\n");
        let strong_shared = asm(".data\n.globl shared\nshared: .quad 42\n");
        let invalid = b"corrupt unreferenced member";

        let ar_a = build_elf_archive(
            Some("/"),
            &[
                ("back_a.o", &back_a),
                ("bad_a.o", invalid),
                ("from_a.o", &from_a),
            ],
            &[("back_a", 0), ("dead_a", 1), ("from_a", 2)],
        );
        let ar_b = build_elf_archive(
            Some("/SYM64/"),
            &[
                ("common_shared.o", &common_shared),
                ("bad_b.o", invalid),
                ("strong_shared.o", &strong_shared),
                ("from_b.o", &from_b),
            ],
            &[("shared", 0), ("dead_b", 1), ("shared", 2), ("from_b", 3)],
        );

        let sel = Selection::prepare(
            &[
                Request::File {
                    name: "start.o",
                    bytes: &start,
                },
                Request::StartGroup,
                Request::File {
                    name: "liba.a",
                    bytes: &ar_a,
                },
                Request::File {
                    name: "libb.a",
                    bytes: &ar_b,
                },
                Request::EndGroup,
            ],
            "_start",
        )
        .unwrap();
        let names: Vec<_> = sel.inputs().iter().map(|i| i.name.to_owned()).collect();
        assert_eq!(
            names,
            vec![
                "start.o",
                "liba.a(from_a.o)",
                "libb.a(strong_shared.o)",
                "libb.a(from_b.o)",
                "liba.a(back_a.o)",
            ]
        );

        // Malformed `/` symbol table (bogus member offset) falls back to full scan.
        let mut corrupt = b"!<arch>\n".to_vec();
        let mut bad_idx = Vec::new();
        bad_idx.extend_from_slice(&1u32.to_be_bytes());
        bad_idx.extend_from_slice(&99999u32.to_be_bytes());
        bad_idx.extend_from_slice(b"from_a\0");
        append_sysv_member(&mut corrupt, "/", &bad_idx);
        append_sysv_member(&mut corrupt, "from_a.o/", &from_a);
        append_sysv_member(&mut corrupt, "bad.o/", invalid);
        let err = Selection::prepare(
            &[
                Request::File {
                    name: "start.o",
                    bytes: &start,
                },
                Request::File {
                    name: "corrupt.a",
                    bytes: &corrupt,
                },
            ],
            "_start",
        )
        .unwrap_err();
        assert!(err.contains("corrupt.a(bad.o)"), "{err}");
    }
}
