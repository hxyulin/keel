use super::*;
use crate::aarch64_fields;
use keel_util::leb128;
use read::{Fixup, Operation, Reader, Reloc};

// Most object relocation lists run monotonically through the section (often
// backwards). Keep those disjoint ranges in a compact vector. Arbitrary input
// order falls back once to an interval tree, without changing validation order.
#[derive(Default)]
struct RelocationRanges {
    ordered: Vec<(usize, usize)>,
    descending: bool,
    unordered: Option<BTreeMap<usize, usize>>,
    previous_start: Option<usize>,
}
impl RelocationRanges {
    fn insert(&mut self, start: usize, end: usize) -> bool {
        if start == end {
            return true;
        }
        if let Some(previous) = &mut self.previous_start {
            let valid = end <= *previous;
            *previous = start;
            return valid;
        }
        if self.unordered.is_none() {
            let append = match self.ordered.as_slice() {
                [] => true,
                &[(first, last)] => {
                    if end <= first {
                        self.descending = true;
                        true
                    } else if start >= last {
                        true
                    } else {
                        return false;
                    }
                }
                ranges => {
                    let &(last_start, last_end) = ranges.last().unwrap();
                    if self.descending {
                        end <= last_start
                    } else {
                        start >= last_end
                    }
                }
            };
            if append {
                self.ordered.push((start, end));
                return true;
            }
            self.unordered = Some(std::mem::take(&mut self.ordered).into_iter().collect());
        }
        let ranges = self.unordered.as_mut().unwrap();
        // Existing ranges are disjoint. The last one starting before this end
        // is the only predecessor that can intersect the new half-open range.
        if ranges
            .range(..end)
            .next_back()
            .is_some_and(|(_, &last)| last > start)
        {
            return false;
        }
        ranges.insert(start, end);
        true
    }
}

pub(crate) fn u32le(v: &mut Vec<u8>, n: u32) {
    v.extend_from_slice(&n.to_le_bytes());
}
pub(crate) fn u64le(v: &mut Vec<u8>, n: u64) {
    v.extend_from_slice(&n.to_le_bytes());
}
fn name(v: &mut Vec<u8>, s: &str) {
    let mut n = [0; 16];
    n[..s.len()].copy_from_slice(s.as_bytes());
    v.extend_from_slice(&n);
}
fn cmd(v: &mut Vec<u8>, kind: u32, values: &[u32]) {
    u32le(v, kind);
    u32le(v, 8 + values.len() as u32 * 4);
    for x in values {
        u32le(v, *x);
    }
}
/// A load command holding one string. `versions` holds a dylib command's
/// current and compatibility versions; other commands have none.
fn string_cmd(v: &mut Vec<u8>, kind: u32, s: &str, versions: Option<(u32, u32)>) {
    let header = if versions.is_some() { 24 } else { 12 };
    let size = align(header + s.len() + 1, 8);
    u32le(v, kind);
    u32le(v, size as u32);
    u32le(v, header as u32);
    if let Some((current, compatibility)) = versions {
        for n in [0, current, compatibility] {
            u32le(v, n);
        }
    }
    v.extend_from_slice(s.as_bytes());
    v.resize(v.len() + size - header - s.len(), 0);
}
/// Header padding after the load commands, as ld64 and LLD leave by default,
/// besides the 16 bytes the signer needs for `LC_CODE_SIGNATURE`.
const HEADER_PAD: usize = 32;

/// The values load commands record. Command sizes do not depend on them, so
/// layout measures the header with `Tables::default()`.
#[derive(Default)]
struct Tables {
    /// (offset, size) of the fixup and export tables: rebase, bind,
    /// weak-bind and export for `LC_DYLD_INFO_ONLY`, or chained fixups and
    /// exports.
    fixups: Vec<(u32, u32)>,
    /// (offset, size) of the `LC_FUNCTION_STARTS` table.
    function_starts: (u32, u32),
    /// Symbol table offset and count, string table offset and size.
    symtab: [u32; 4],
    locals: u32,
    defined: u32,
    /// Indirect symbol table offset and count.
    indirect: [u32; 2],
    /// `LC_MAIN` entry offset from the image base.
    entry: u64,
}

pub(super) struct Segment {
    name: &'static str,
    address: u64,
    vm: usize,
    file: usize,
    size: usize,
    prot: u32,
    /// `SG_READ_ONLY` (0x10) asks dyld to protect the segment after fixups.
    flags: u32,
    sections: Vec<usize>,
}
impl Segment {
    fn write(&self, v: &mut Vec<u8>, out: &[OutputSection]) {
        u32le(v, 0x19);
        u32le(v, (72 + self.sections.len() * 80) as u32);
        name(v, self.name);
        for n in [
            self.address,
            self.vm as u64,
            self.file as u64,
            self.size as u64,
        ] {
            u64le(v, n);
        }
        for n in [self.prot, self.prot, self.sections.len() as u32, self.flags] {
            u32le(v, n);
        }
        for &id in &self.sections {
            let s = &out[id];
            name(v, &s.name);
            name(v, &s.segment);
            u64le(v, s.address);
            u64le(v, s.size as u64);
            for n in [
                if zero_fill(s.flags) { 0 } else { s.file as u32 },
                s.alignment,
                0,
                0,
                s.flags,
                if s.name == "__stubs" {
                    out.iter().find(|s| s.name == "__got").unwrap().size as u32 / 8
                } else {
                    0
                },
                if s.name == "__stubs" { 12 } else { 0 },
                0,
            ] {
                u32le(v, n);
            }
        }
    }
}
// Ordered contributions normally append. Keep overwrite support for callers
// that relocate a contribution again while planning metadata.
fn merge_bytes(out: &mut Vec<u8>, offset: usize, data: &[u8]) {
    let overlap = data.len().min(out.len().saturating_sub(offset));
    if overlap != 0 {
        out[offset..offset + overlap].copy_from_slice(&data[..overlap]);
    }
    if offset > out.len() {
        out.resize(offset, 0);
    }
    out.extend_from_slice(&data[overlap..]);
}

struct Patched<'data> {
    data: std::borrow::Cow<'data, [u8]>,
    start: usize,
    rebases: Vec<u64>,
    binds: Vec<(u64, (usize, i64))>,
    weak_binds: Vec<(u64, (String, i64))>,
}

struct RelocationJob<'data> {
    object: usize,
    section: usize,
    cost: usize,
    data: Option<std::borrow::Cow<'data, [u8]>>,
    bytes: std::ops::Range<usize>,
    fixups: std::ops::Range<usize>,
}
struct RelocationResult<'data> {
    object: usize,
    section: usize,
    patched: Result<Patched<'data>>,
}

fn relocates(
    section: &read::Section<'_>,
    discarded: &BTreeSet<(usize, usize)>,
    key: (usize, usize),
) -> bool {
    !discarded.contains(&key) && section.segment != "__DWARF"
}

struct PreparedJitTables {
    unwind: Vec<u8>,
    starts: Vec<u8>,
    symbols: SymbolTables,
}

/// Tables of a file image that depend only on the final layout. Helper
/// threads build them while workers relocate. Each result is read where the
/// serial link builds the table, so the first error stays the same.
struct LayoutTables {
    exports: Result<Vec<u8>>,
    starts: Result<Vec<u8>>,
    /// Absent with a debug map, whose entries come first in the table.
    symbols: Option<Result<SymbolTables>>,
    /// Present when the unwind metadata was relocated ahead of the rest.
    unwind: Option<Result<Vec<u8>>>,
}

/// What ran alongside relocation.
enum Early {
    Nothing,
    Jit(Result<PreparedJitTables>),
    File(LayoutTables),
}

struct SymbolTables {
    symbols: Vec<u8>,
    strings: Vec<u8>,
    indirect: Vec<u8>,
    locals: u32,
    defined: u32,
}

impl<'data> Linker<'data> {
    pub(crate) fn emit_to<W: std::io::Write + std::io::Seek>(
        self,
        output: &mut W,
        reserve: impl FnOnce(&mut W, &[crate::JitSegment], usize) -> Result<()>,
    ) -> Result<(LinkArtifacts, Vec<[u8; 32]>)> {
        self.emit_to_with(output, reserve, |_, _, _| Ok(false))
    }

    pub(crate) fn emit_to_with<W: std::io::Write + std::io::Seek>(
        mut self,
        output: &mut W,
        reserve: impl FnOnce(&mut W, &[crate::JitSegment], usize) -> Result<()>,
        write_image: impl FnOnce(&mut W, &[(usize, &[u8])], usize) -> Result<bool>,
    ) -> Result<(LinkArtifacts, Vec<[u8; 32]>)> {
        // Plan before committing any relocations. Gap entries can change when
        // later sections move as unwind shrinks. Iterate provisional layouts,
        // with a bounded fallback for unusual address-dependent inputs.
        let (bound, personalities) = self.unwind_bound()?;
        self.outputs[self.unwind_section].size = bound;
        self.plan_islands()?;
        let standalone = self.jit.as_ref().is_some_and(|state| state.standalone);
        let parallel_image = standalone
            && self.options.debug_directory.is_none()
            && crate::parallel::workers(
                self.objects.iter().map(|object| object.symbols.len()).sum(),
                16 * 1024,
            ) >= 4;
        let mut settled = false;
        let mut previous_plan = None;
        // Keep the image layout independent of worker and symbol counts.
        for _ in 0..8 {
            self.layout()?;
            let key = self.unwind_plan_key();
            let planned = if let (Some((previous_key, size)), Some(key)) = (&previous_plan, &key)
                && previous_key == key
            {
                Ok(*size)
            } else {
                self.planned_unwind_size(personalities)
            };
            let Ok(planned) = planned else {
                // A provisional shrink can create overlapping ranges. Restore
                // the bound and let final serialization validate that layout.
                break;
            };
            previous_plan = key.map(|key| (key, planned));
            if planned > bound {
                return fail("internal unwind plan exceeds bound");
            }
            if planned == self.outputs[self.unwind_section].size {
                settled = true;
                break;
            }
            self.outputs[self.unwind_section].size = planned;
        }
        // If sizing cannot settle, retain a proven bound before final layout.
        if !settled {
            self.outputs[self.unwind_section].size = bound;
        }
        let (mut segments, file, address) = self.layout()?;
        self.islands.settle(&self.outputs);
        if self.jit.as_ref().is_some_and(|state| state.standalone) && !self.options.dead_strip {
            let generated = [self.got_section, self.stub_section, self.unwind_section];
            for (id, section) in self.outputs.iter_mut().enumerate() {
                // C strings can share file offsets. The synthesized sections
                // have no input contributions.
                section.direct_contributions = !zero_fill(section.flags)
                    && section.flags & 255 != 2
                    && !generated.contains(&id);
            }
        }
        let early = self.relocate(parallel_image)?;
        self.make_got_stubs()?;
        self.write_islands()?;
        let mut prepared_exports = None;
        let (unwind, prepared_starts, prepared_tables) = if parallel_image {
            let PreparedJitTables {
                unwind,
                starts,
                symbols,
            } = match early {
                Early::Jit(prepared) => prepared?,
                _ => self.prepare_jit_tables(
                    self.unwind_workers()
                        .min(crate::parallel::available().saturating_sub(2).max(1)),
                )?,
            };
            (unwind, Some(Ok(starts)), Some(Ok(symbols)))
        } else if let Early::File(tables) = early {
            let unwind = match tables.unwind {
                Some(unwind) => unwind?,
                None => self.unwind(self.unwind_workers())?,
            };
            prepared_exports = Some(tables.exports);
            (unwind, Some(tables.starts), tables.symbols)
        } else {
            (self.unwind(self.unwind_workers())?, None, None)
        };
        let u = &mut self.outputs[self.unwind_section];
        if unwind.len() > u.size || (settled && unwind.len() != u.size) {
            return fail("internal unwind plan exhausted");
        }
        if parallel_image {
            u.data = unwind;
        } else {
            u.data[..unwind.len()].copy_from_slice(&unwind);
        }
        // Contributions append independently; dyld needs one record per
        // address in file order, so sort and deduplicate once after merging.
        self.rebases.sort_unstable();
        self.rebases.dedup();
        // ld64 switches to chained fixups at macOS 12. Chains cannot hold a
        // pointer that is not 4-byte aligned; such images keep the opcodes.
        // A JIT image is linked at its final address with every name
        // resolved, so it carries no fixups at all.
        if self.jit.is_some() {
            self.rebases.clear();
            self.binds.clear();
            self.weak_binds.clear();
        }
        let chains = if self.options.minimum_macos >= 12 << 16 && self.jit.is_none() {
            let fixups = self.fixups()?;
            let ranges: Vec<_> = segments
                .iter()
                .map(|s| (s.address, s.vm as u64))
                .chain([(address, 0)])
                .collect();
            chained::encode(&fixups, &ranges, self.base())?
        } else {
            None
        };
        let exports = if standalone {
            Vec::new()
        } else if let Some(exports) = prepared_exports {
            exports?
        } else {
            self.exports()?
        };
        let mut tables = if let Some(chains) = chains {
            self.store_records(&chains.records)?;
            vec![chains.table, exports]
        } else {
            let [rebase, binding, weak_binding] = self.dyld_info(&segments)?;
            vec![rebase, binding, weak_binding, exports]
        };
        tables.push(match prepared_starts {
            Some(starts) => starts?,
            None => self.function_starts()?,
        });
        let mut linkedit = Vec::new();
        let mut ranges = Vec::new();
        // strip, install_name_tool and codesign only edit a __LINKEDIT with
        // these tables in this order. Padding belongs to the table before it,
        // except that the strings start at the next multiple of 8.
        for data in &tables {
            let off = linkedit.len();
            linkedit.extend_from_slice(data);
            linkedit.resize(align(linkedit.len(), 8), 0);
            ranges.push(((file + off) as u32, (linkedit.len() - off) as u32));
        }
        drop(tables);
        let function_starts = ranges.pop().unwrap();
        let mut strings = vec![0];
        let mut symbols = Vec::new();
        let debug_objects = self.debug_map(&mut symbols, &mut strings)?;
        if prepared_tables.is_none() {
            self.local_symbols(&mut symbols, &mut strings)?;
        }
        let SymbolTables {
            symbols,
            strings,
            indirect,
            locals,
            defined,
        } = match prepared_tables {
            Some(tables) => tables?,
            None => self.symbol_tables(standalone, symbols, strings)?,
        };
        let symoff = file + linkedit.len();
        let indirectoff = symoff + symbols.len();
        let indirectcount = indirect.len() / 4;
        let stroff = align(indirectoff + indirect.len(), 8);
        // ld64 pads the strings to 8 bytes; the signature then starts at the
        // next multiple of 16, outside the string table.
        let strsize = align(strings.len(), 8);
        let image_size = align(
            stroff.checked_add(strsize).ok_or("image size overflow")?,
            16,
        );
        let linkedit_size = image_size - file;
        segments.push(Segment {
            name: "__LINKEDIT",
            address,
            vm: align(linkedit_size, PAGE),
            file,
            size: linkedit_size,
            prot: 1,
            flags: 0,
            sections: vec![],
        });
        let entry = if self.options.library.is_none() {
            let main = *self
                .globals
                .get("_main")
                .ok_or("missing entry symbol `_main`")?;
            let entry = self.address(main)?;
            if !self.outputs.iter().any(|s| {
                s.segment == "__TEXT"
                    && !zero_fill(s.flags)
                    && s.flags & 0x80000400 != 0
                    && entry >= s.address
                    && entry < s.address + s.size as u64
            }) {
                return fail("_main is not a text definition");
            }
            entry - BASE
        } else {
            0
        };
        let tables = Tables {
            fixups: ranges,
            function_starts,
            symtab: [
                symoff as u32,
                (symbols.len() / 16) as u32,
                stroff as u32,
                strsize as u32,
            ],
            locals,
            defined,
            indirect: [indirectoff as u32, indirectcount as u32],
            entry,
        };
        let (commands, count, uuid_offset) = self.load_commands(&segments, &tables);
        // Layout reserved this much, plus room for LC_CODE_SIGNATURE.
        if 32 + commands.len() + 16 > self.header_size() {
            return fail("internal load command size exceeds reserved header");
        }
        // The byte API can reserve exactly once; file sinks need no buffer.
        // A JIT output places the segments before any byte is written.
        let placed: Vec<_> = segments
            .iter()
            .filter(|s| s.name != "__PAGEZERO")
            .map(|s| crate::JitSegment {
                name: s.name,
                file_offset: s.file,
                file_size: s.size,
                address: s.address,
                vm_size: s.vm,
            })
            .collect();
        reserve(output, &placed, image_size)?;
        let mut bytes = Vec::with_capacity(32 + commands.len());
        // MH_NOUNDEFS | MH_DYLDLINK | MH_TWOLEVEL, then MH_PIE for an
        // executable or MH_NO_REEXPORTED_DYLIBS for a dylib.
        let mut flags = 0x85;
        flags |= if self.options.library.is_some() {
            0x100000
        } else {
            0x200000
        };
        if self
            .jit
            .as_ref()
            .is_some_and(|state| state.weak_definitions)
            || self
                .weak_names
                .iter()
                .any(|name| matches!(self.globals.get(name), Some(Target::Definition(_, _))))
        {
            // Also needed for NON_WEAK_DEFINITION records overriding dylib weak definitions.
            flags |= 0x8000; // MH_WEAK_DEFINES
        }
        if !self.weak_binds.is_empty() {
            flags |= 0x10000;
        } // MH_BINDS_TO_WEAK
        if self.outputs.iter().any(|s| s.flags & 255 == 0x13) {
            flags |= 0x800000;
        } // MH_HAS_TLV_DESCRIPTORS
        for n in [
            0xfeedfacf,
            0x100000c,
            0,
            if self.options.library.is_some() { 6 } else { 2 },
            count,
            commands.len() as u32,
            flags,
            0,
        ] {
            u32le(&mut bytes, n);
        }
        bytes.extend_from_slice(&commands);
        // Serialize and hash each page in file order. Padding is emitted in
        // bounded chunks, so file output never allocates another complete
        // image. The code signature reuses these page hashes.
        use sha2::{Digest, Sha256};
        let mut spans: Vec<_> = self
            .outputs
            .iter()
            .filter(|s| !zero_fill(s.flags) && !s.data.is_empty())
            .map(|s| (s.file, s.data.as_slice()))
            .collect();
        if self
            .outputs
            .iter()
            .any(|section| section.direct_contributions)
        {
            spans.extend(self.relocation_sections().filter_map(|section| {
                let output = &self.outputs[section.output?];
                (output.direct_contributions && !section.data.is_empty())
                    .then_some((output.file + section.offset, section.data.as_ref()))
            }));
        }
        spans.sort_by_key(|&(offset, _)| offset);
        spans.insert(0, (0, bytes.as_slice()));
        let linkedit_index = spans.len();
        // Keep these buffers at their separately planned offsets instead of
        // copying the symbol and string tables into a second allocation.
        spans.extend([
            (file, linkedit.as_slice()),
            (symoff, symbols.as_slice()),
            (indirectoff, indirect.as_slice()),
            (stroff, strings.as_slice()),
        ]);
        // A JIT image is never signed, so it skips the page hashes.
        let jit = self.jit.is_some();
        let parallel_pages = if jit {
            Some(Vec::new())
        } else {
            super::sign::parallel_hash(&spans, image_size)
        };
        let mut end = 0;
        for (i, &(offset, data)) in spans.iter().enumerate() {
            if offset < end {
                return fail(if i == linkedit_index {
                    "section exceeds output layout"
                } else {
                    "overlapping output sections"
                });
            }
            end = offset + data.len();
        }
        if end > image_size {
            return fail("section exceeds output layout");
        }
        let mut pages = super::sign::PageHashes::default();
        if !jit || !write_image(output, &spans, image_size)? {
            let mut write = |data: &[u8]| -> Result<()> {
                output.write_all(data).map_err(|e| e.to_string())?;
                if parallel_pages.is_none() {
                    pages.update(data);
                }
                Ok(())
            };
            // Keep padding bounded independently of section or image size.
            let zeros = [0u8; 16384];
            let mut position = 0;
            for (offset, data) in spans.into_iter().chain([(image_size, &[][..])]) {
                let mut gap = offset - position;
                while gap != 0 {
                    let count = gap.min(zeros.len());
                    write(&zeros[..count])?;
                    gap -= count;
                }
                write(data)?;
                position = offset + data.len();
            }
        }
        let pages = parallel_pages.unwrap_or_else(|| pages.finish());
        // The page hashes cover the image with a zero UUID, so they
        // determine it. A JIT image's address is unique in its process and
        // names it instead, so debuggers tell images apart.
        let digest = if jit {
            Sha256::digest(self.base().to_le_bytes())
        } else {
            Sha256::digest(pages.as_flattened())
        };
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&digest[..16]);
        uuid[6] = (uuid[6] & 15) | 0x80; // UUID version 8
        uuid[8] = (uuid[8] & 63) | 0x80;
        output
            .seek(std::io::SeekFrom::Start(uuid_offset as u64))
            .map_err(|e| e.to_string())?;
        output.write_all(&uuid).map_err(|e| e.to_string())?;
        output
            .seek(std::io::SeekFrom::Start(image_size as u64))
            .map_err(|e| e.to_string())?;
        Ok((
            LinkArtifacts {
                debug_objects,
                warnings: self.warnings,
            },
            pages,
        ))
    }

    fn prepare_jit_tables(&self, unwind_workers: usize) -> Result<PreparedJitTables> {
        std::thread::scope(|scope| {
            let starts = scope.spawn(|| self.function_starts());
            let symbols = scope.spawn(|| self.named_symbols(true));
            let unwind = self.unwind(unwind_workers)?;
            let starts = starts.join().expect("function starts worker panicked")?;
            let symbols = symbols.join().expect("symbol table worker panicked")?;
            Ok(PreparedJitTables {
                unwind,
                starts,
                symbols,
            })
        })
    }

    /// The symbol table of an image without a debug map.
    fn named_symbols(&self, standalone: bool) -> Result<SymbolTables> {
        let mut strings = vec![0];
        let mut symbols = Vec::new();
        self.local_symbols(&mut symbols, &mut strings)?;
        self.symbol_tables(standalone, symbols, strings)
    }

    fn symbol_tables(
        &self,
        standalone: bool,
        mut symbols: Vec<u8>,
        mut strings: Vec<u8>,
    ) -> Result<SymbolTables> {
        let locals = (symbols.len() / 16) as u32;
        // Only GOT and stub entries need symbol indices. When globals are
        // ordered by name, a sorted merge finds them. Standalone images
        // visit globals by ID, so mark the needed IDs up front.
        let mut wanted: Vec<&str> = self
            .got
            .keys()
            .chain(self.stubs.keys())
            .map(String::as_str)
            .collect();
        let wanted_ids = standalone.then(|| {
            let mut wanted_ids = vec![false; self.globals.id_count()];
            for name in &wanted {
                if let Some(id) = self.globals.id(name) {
                    wanted_ids[id.index()] = true;
                }
            }
            wanted_ids
        });
        if !standalone {
            wanted.sort_unstable();
            wanted.dedup();
        }
        let mut next_wanted = 0;
        let mut indices = BTreeMap::new();
        let mut defined = 0;
        for (index, symbol, &target) in self.globals.definitions(standalone) {
            if matches!(target, Target::Import(_)) {
                continue;
            }
            let mut private = false;
            let (kind, desc) = match target {
                Target::Definition(o, s) => {
                    let symbol = &self.objects[o].symbols[s];
                    private = symbol.kind & 0x10 != 0;
                    let kind = if symbol.section == 0 {
                        3
                    } else {
                        15 | (symbol.kind & 0x10)
                    };
                    (kind, symbol.desc & 0x80)
                }
                Target::Common(_) if self.private_commons.contains(symbol) => (0x1f, 0),
                Target::Header if !self.exported_header(symbol) => (0x1f, 0),
                Target::Common(_) | Target::Header => (15, 0),
                Target::SectionBoundary(..) => (0x1f, 0),
                Target::Import(_) => unreachable!(),
            };
            // A GOT slot or stub of a name that is left out is marked local.
            if self.options.strip_local_symbols && (private || kind & 0x10 != 0) {
                continue;
            }
            let addr = self.address(target)?;
            let sect = self.symbol_ordinal(target, "export in discarded section")?;
            let wanted = if let Some(wanted_ids) = &wanted_ids {
                wanted_ids[index]
            } else {
                while wanted.get(next_wanted).is_some_and(|w| *w < symbol) {
                    next_wanted += 1;
                }
                wanted.get(next_wanted) == Some(&symbol)
            };
            if wanted {
                indices.insert(symbol, locals + defined);
            }
            defined += 1;
            nlist(&mut symbols, &mut strings, symbol, kind, sect, desc, addr);
        }
        for (i, (symbol, ordinal)) in self.imports.iter().enumerate() {
            indices.insert(symbol.as_str(), locals + defined + i as u32);
            if *ordinal > 252 {
                return fail("more than 252 dylib ordinals unsupported");
            }
            nlist(
                &mut symbols,
                &mut strings,
                symbol,
                1,
                0,
                ((*ordinal as u16 & 255) << 8)
                    | if self.weak_imports.contains(&i) {
                        0x40
                    } else {
                        0
                    },
                0,
            );
        }
        let mut indirect = Vec::with_capacity((self.got.len() + self.stubs.len()) * 4);
        let mut got: Vec<_> = self.got.iter().collect();
        got.sort_by_key(|(_, i)| **i);
        let mut stubs: Vec<_> = self.stubs.iter().collect();
        stubs.sort_by_key(|(_, i)| **i);
        for (symbol, _) in got.into_iter().chain(stubs) {
            u32le(
                &mut indirect,
                *indices.get(symbol.as_str()).unwrap_or(&0x80000000),
            );
        }
        Ok(SymbolTables {
            symbols,
            strings,
            indirect,
            locals,
            defined,
        })
    }

    fn symbol_ordinal(&self, target: Target, discarded: &'static str) -> Result<u8> {
        let id = match target {
            Target::Definition(o, s) => {
                let ordinal = self.objects[o].symbols[s].section;
                if ordinal == 0 {
                    return Ok(0);
                }
                self.objects[o].sections[ordinal - 1]
                    .output
                    .ok_or(discarded)?
            }
            Target::Common(_) => self.common_section,
            Target::Header => return Ok(1),
            Target::SectionBoundary(id, _) => id,
            Target::Import(_) => return fail("debug common resolves to an import"),
        };
        Ok(self.outputs[id].ordinal)
    }

    /// Darwin's debug map relocates object DWARF via N_OSO/N_FUN/N_GSYM
    /// records. Retain exact input snapshots, including archive members, so the
    /// reusable byte-oriented API never depends on diagnostic input names.
    fn debug_map(
        &mut self,
        symbols: &mut Vec<u8>,
        strings: &mut Vec<u8>,
    ) -> Result<Vec<DebugObject>> {
        let mut debug_objects = Vec::new();
        // dsymutil looks an N_GSYM name up in the symbol table. A variable
        // that the table leaves out is described as a static one, with its
        // address in the record.
        let strip = self.options.strip_local_symbols;
        if let Some(directory) = &self.options.debug_directory {
            for oi in 0..self.objects.len() {
                let object = &self.objects[oi];
                let Some(bytes) = object.debug_bytes else {
                    continue;
                };
                use sha2::{Digest, Sha256};
                let hash: String = Sha256::digest(bytes)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let path = directory.join(format!("object-{oi:05}-{hash}.o"));
                nlist(symbols, strings, &object.name, 0x64, 0, 0, 0); // N_SO
                nlist(symbols, strings, path.to_str().unwrap(), 0x66, 0, 1, 0); // N_OSO; zero timestamp means no staleness check
                // Sorted symbol values per section, so each function's end is
                // the next value above its start.
                let mut starts = vec![Vec::new(); object.sections.len() + 1];
                for s in object.symbols.iter() {
                    if !super::gc::temporary_label(&s.name)
                        && let Some(values) = starts.get_mut(s.section)
                    {
                        values.push(s.value);
                    }
                }
                for values in &mut starts {
                    values.sort_unstable();
                }
                for (si, symbol) in object.symbols.iter().enumerate() {
                    let common =
                        symbol.kind & 0xe == 0 && symbol.kind & 1 != 0 && symbol.value != 0;
                    if common && self.globals.contains_key(&symbol.name) {
                        let target = self.symbol_target(oi, si)?;
                        let ordinal = self
                            .symbol_ordinal(target, "debug common resolves to discarded section")?;
                        let unlisted = strip && self.private_commons.contains(symbol.name.as_ref());
                        nlist(
                            symbols,
                            strings,
                            &symbol.name,
                            if unlisted { 0x26 } else { 0x20 },
                            ordinal,
                            0,
                            self.address(target)?,
                        );
                        continue;
                    }
                    if symbol.kind & 0xe != 0xe || super::gc::temporary_label(&symbol.name) {
                        continue;
                    }
                    if symbol.kind & 1 != 0
                        && !matches!(self.globals.get(&symbol.name), Some(Target::Definition(o,s)) if *o == oi && *s == si)
                    {
                        continue;
                    }
                    let section = &object.sections[symbol.section - 1];
                    let Some(out) = section.output else {
                        continue;
                    };
                    if !section.live_at((symbol.value - section.address) as usize) {
                        continue;
                    }
                    let code = section.flags & 0x80000400 != 0;
                    nlist(
                        symbols,
                        strings,
                        &symbol.name,
                        if code {
                            0x24
                        } else if symbol.kind & 1 != 0 && !(strip && symbol.kind & 0x10 != 0) {
                            0x20
                        } else {
                            0x26
                        },
                        self.outputs[out].ordinal,
                        0,
                        self.symbol_address(oi, symbol)?,
                    );
                    if code {
                        let values = &starts[symbol.section];
                        let end = values
                            .get(values.partition_point(|&v| v <= symbol.value))
                            .copied()
                            .unwrap_or(section.address + section.size as u64);
                        nlist(symbols, strings, "", 0x24, 0, 0, end - symbol.value);
                    }
                }
                nlist(symbols, strings, "", 0x64, 1, 0, 0);
                debug_objects.push(DebugObject {
                    path,
                    bytes: bytes.to_vec(),
                });
            }
        }
        Ok(debug_objects)
    }
    /// Static functions and private data, so that backtraces and profilers do
    /// not attribute their addresses to the preceding global. Assembler labels
    /// that start with `L` or `l` stay out, as in ld64.
    ///
    /// A copy that folding removed often has the names of the copy that
    /// stays, because both are one function compiled into two objects. Its
    /// symbol is left out when an earlier one has the same name and address.
    fn local_symbols(&self, symbols: &mut Vec<u8>, strings: &mut Vec<u8>) -> Result<()> {
        use std::collections::hash_map::Entry;
        if self.options.strip_local_symbols {
            return Ok(());
        }
        // The output sections that hold a copy other atoms folded into.
        let mut merged = vec![false; self.outputs.len()];
        for &([oi, si, _], _) in &self.folds {
            if let Some(out) = self.objects[oi].sections[si].output {
                merged[out] = true;
            }
        }
        // The first name listed at each address, and the other names of an
        // address that has several. Most addresses have one name, which keeps
        // the names themselves out of the hash.
        let mut first: crate::fx::Map<u64, &str> = Default::default();
        let mut others: crate::fx::Set<(u64, &str)> = Default::default();
        for (oi, object) in self.objects.iter().enumerate() {
            for (si, symbol) in object.symbols.iter().enumerate() {
                if symbol.kind & 0xf != 0xe
                    || symbol.name.is_empty()
                    || symbol.name.starts_with(['L', 'l'])
                    || self.discarded.contains(&(oi, symbol.section - 1))
                {
                    continue;
                }
                let section = &object.sections[symbol.section - 1];
                let Some(out) = section.output else {
                    continue;
                };
                let offset = (symbol.value - section.address) as usize;
                if section.placed_at(offset) {
                    let address = self.address(Target::Definition(oi, si))?;
                    if merged[out] {
                        let name: &str = symbol.name.as_ref();
                        let listed = match first.entry(address) {
                            Entry::Vacant(entry) => {
                                entry.insert(name);
                                false
                            }
                            Entry::Occupied(entry) => {
                                *entry.get() == name || !others.insert((address, name))
                            }
                        };
                        if listed && !section.live_at(offset) {
                            continue;
                        }
                    }
                    let ordinal = self.outputs[out].ordinal;
                    nlist(symbols, strings, &symbol.name, 0xe, ordinal, 0, address);
                }
            }
        }
        Ok(())
    }
    pub(crate) fn reloc_target(&self, oi: usize, r: &Reloc) -> Result<(Option<Target>, u64)> {
        if r.external {
            let t = self.symbol_target(oi, r.symbol as usize)?;
            Ok((
                Some(t),
                if self.jit.is_some() {
                    self.reference_address(t)?
                } else if matches!(t, Target::Import(_)) {
                    0
                } else {
                    self.address(t)?
                },
            ))
        } else {
            let s = self.objects[oi]
                .sections
                .get((r.symbol as usize).wrapping_sub(1))
                .ok_or("relocation section ordinal out of range")?;
            let out = &self.outputs[s.output.ok_or("reference to discarded section")?];
            Ok((None, out.address + s.offset as u64))
        }
    }
    /// Unwind metadata describes code in its own object, as ld64 attaches
    /// each record to that object's atom. A losing weak copy stays in the
    /// image, so its compact record and FDE keep naming that copy rather
    /// than the definition that won.
    pub(crate) fn unwind_target(&self, oi: usize, r: &Reloc) -> Result<(Option<Target>, u64)> {
        if r.external
            && self.objects[oi]
                .symbols
                .get(r.symbol as usize)
                .is_some_and(|s| s.kind & 0xe == 0xe)
        {
            let t = Target::Definition(oi, r.symbol as usize);
            return Ok((Some(t), self.address(t)?));
        }
        self.reloc_target(oi, r)
    }
    /// The `LC_DYLD_INFO_ONLY` rebase, bind and weak-bind opcode streams.
    fn dyld_info(&self, segments: &[Segment]) -> Result<[Vec<u8>; 3]> {
        let mut rebase = Vec::new();
        for &addr in &self.rebases {
            let (seg, off) = segment_offset(segments, addr)?;
            rebase.push(0x11);
            rebase.push(0x20 | seg);
            leb128::unsigned(&mut rebase, off.into());
            rebase.push(0x51);
        }
        rebase.push(0);
        let mut binding = Vec::new();
        for (&addr, &(import, addend)) in &self.binds {
            let (symbol, ordinal) = &self.imports[import];
            if *ordinal < 0 {
                binding.push(0x30 | (*ordinal as u8 & 15));
            } else {
                binding.push(0x20);
                leb128::unsigned(&mut binding, *ordinal as u128);
            }
            binding.push(0x40 | u8::from(self.weak_imports.contains(&import)));
            binding.extend_from_slice(symbol.as_bytes());
            binding.push(0);
            bind_at(&mut binding, segments, addr, addend)?;
        }
        binding.push(0);
        let mut weak_binding = Vec::new();
        let mut weak_binds: BTreeMap<&str, Vec<(u64, i64)>> = BTreeMap::new();
        for (&addr, (symbol, addend)) in &self.weak_binds {
            weak_binds.entry(symbol).or_default().push((addr, *addend));
        }
        // dyld requires weak binding records in symbol-name order.
        for name in &self.weak_names {
            let strong = matches!(self.globals.get(name), Some(Target::Definition(o, s)) if self.objects[*o].symbols[*s].desc & 0x80 == 0);
            weak_binding.push(0x40 | if strong { 8 } else { 0 });
            weak_binding.extend_from_slice(name.as_bytes());
            weak_binding.push(0);
            for &(addr, addend) in weak_binds.get(name.as_str()).into_iter().flatten() {
                bind_at(&mut weak_binding, segments, addr, addend)?;
            }
        }
        weak_binding.push(0);
        Ok([rebase, binding, weak_binding])
    }

    /// Every location dyld fixes, by address. A weak-coalescing binding
    /// replaces the rebase or bind at its address, as dyld's weak-bind pass
    /// would override it.
    fn fixups(&self) -> Result<Vec<(u64, chained::Fixup<'_>)>> {
        use chained::{Fixup, Import};
        let mut fixups = BTreeMap::new();
        let mut sections: Vec<_> = self
            .outputs
            .iter()
            .filter(|s| !zero_fill(s.flags) && s.size != 0)
            .collect();
        sections.sort_by_key(|s| s.address);
        for &address in &self.rebases {
            let i = sections.partition_point(|s| s.address <= address);
            let value = i
                .checked_sub(1)
                .map(|i| sections[i])
                .and_then(|s| {
                    let at = (address - s.address) as usize;
                    s.data.get(at..at + 8)
                })
                .ok_or("rebase outside file-backed sections")?;
            let value = u64::from_le_bytes(value.try_into().unwrap());
            fixups.insert(address, Fixup::Rebase(value));
        }
        for (&address, &(i, addend)) in &self.binds {
            let (name, ordinal) = &self.imports[i];
            let weak = self.weak_imports.contains(&i);
            let import = Import {
                name,
                ordinal: *ordinal,
                weak,
                addend,
            };
            fixups.insert(address, Fixup::Bind(import));
        }
        for (&address, (name, addend)) in &self.weak_binds {
            let import = Import {
                name,
                ordinal: -3, // BIND_SPECIAL_DYLIB_WEAK_LOOKUP
                weak: false,
                addend: *addend,
            };
            fixups.insert(address, Fixup::Bind(import));
        }
        Ok(fixups.into_iter().collect())
    }

    /// The `LC_FUNCTION_STARTS` table: ULEB128 deltas between the sorted
    /// starts of named functions in code sections, the first from the image
    /// base, ending with 0. Profilers and crash reporters use it to find
    /// functions in stripped images. Assembler temporaries are not functions.
    fn function_starts(&self) -> Result<Vec<u8>> {
        let code = |out: usize| {
            let s = &self.outputs[out];
            s.flags & 0x80000400 != 0 && s.name != "__stubs" && !zero_fill(s.flags)
        };
        let mut starts = Vec::new();
        for (oi, object) in self.objects.iter().enumerate() {
            for (si, symbol) in object.symbols.iter().enumerate() {
                // Owned inputs give atoms anonymous symbols; the symbol
                // table leaves them out too.
                if symbol.kind & 0xe != 0xe
                    || symbol.name.is_empty()
                    || symbol.name.starts_with(['L', 'l'])
                    || self.discarded.contains(&(oi, symbol.section - 1))
                {
                    continue;
                }
                let section = &object.sections[symbol.section - 1];
                // A folded function's names start the copy that stays, which
                // may have no name of its own that counts here.
                if section.output.is_some_and(code)
                    && section.placed_at((symbol.value - section.address) as usize)
                {
                    starts.push(self.address(Target::Definition(oi, si))?);
                }
            }
        }
        starts.extend(self.islands.starts());
        starts.sort_unstable();
        starts.dedup();
        let mut table = Vec::new();
        let mut previous = self.base();
        for start in starts {
            leb128::unsigned(&mut table, (start - previous).into());
            previous = start;
        }
        table.push(0);
        Ok(table)
    }

    /// Stores chained-fixup records in the output section data.
    fn store_records(&mut self, records: &[(u64, u64)]) -> Result<()> {
        let mut ids: Vec<_> = (0..self.outputs.len())
            .filter(|&id| !zero_fill(self.outputs[id].flags) && self.outputs[id].size != 0)
            .collect();
        ids.sort_by_key(|&id| self.outputs[id].address);
        for &(address, record) in records {
            let i = ids.partition_point(|&id| self.outputs[id].address <= address);
            let s = &mut self.outputs[ids[i.checked_sub(1).ok_or("fixup outside sections")?]];
            let at = (address - s.address) as usize;
            s.data
                .get_mut(at..at + 8)
                .ok_or("fixup outside file-backed sections")?
                .copy_from_slice(&record.to_le_bytes());
        }
        Ok(())
    }

    /// The load commands, their count and the file offset of the UUID.
    fn load_commands(&self, segments: &[Segment], t: &Tables) -> (Vec<u8>, u32, usize) {
        let mut commands = Vec::new();
        for seg in segments {
            seg.write(&mut commands, &self.outputs);
        }
        let mut count = segments.len() + 3;
        if let [(fixups, fixups_size), (exports, exports_size)] = t.fixups[..] {
            cmd(&mut commands, 0x80000034, &[fixups, fixups_size]); // LC_DYLD_CHAINED_FIXUPS
            cmd(&mut commands, 0x80000033, &[exports, exports_size]); // LC_DYLD_EXPORTS_TRIE
            count += 1;
        } else {
            let mut info = [0; 10];
            for (i, &(offset, size)) in t.fixups.iter().enumerate() {
                // The lazy-binding pair (words 6 and 7) stays empty.
                let at = if i == 3 { 8 } else { 2 * i };
                info[at] = offset;
                info[at + 1] = size;
            }
            cmd(&mut commands, 0x80000022, &info);
        }
        cmd(&mut commands, 2, &t.symtab);
        let imports = self.imports.len() as u32;
        let (locals, defined) = (t.locals, t.defined);
        let [indirect, indirect_count] = t.indirect;
        #[rustfmt::skip]
        cmd(&mut commands, 0xb, &[
            0, locals, locals, defined, locals + defined, imports,
            0, 0, 0, 0, 0, 0, indirect, indirect_count, 0, 0, 0, 0,
        ]);
        if let Some(library) = &self.options.library {
            let versions = (library.current_version, library.compatibility_version);
            string_cmd(&mut commands, 0xd, &library.install_name, Some(versions));
        } else {
            string_cmd(&mut commands, 0xe, "/usr/lib/dyld", None);
        }
        count += 1;
        for dylib in &self.options.dylibs {
            let versions = Some((0x10000, 0x10000));
            string_cmd(&mut commands, 0xc, &dylib.install_name, versions);
            count += 1;
        }
        for path in &self.options.rpaths {
            string_cmd(&mut commands, 0x8000001c, path, None);
            count += 1;
        }
        if self.options.library.is_none() {
            u32le(&mut commands, 0x80000028);
            u32le(&mut commands, 24);
            u64le(&mut commands, t.entry);
            u64le(&mut commands, 0);
            count += 1;
        }
        let (starts, starts_size) = t.function_starts;
        cmd(&mut commands, 0x26, &[starts, starts_size]); // LC_FUNCTION_STARTS
        cmd(&mut commands, 0x2a, &[0, 0]); // LC_SOURCE_VERSION 0
        count += 2;
        cmd(
            &mut commands,
            0x32,
            &[1, self.options.minimum_macos, self.options.sdk_version, 0],
        );
        // Current dyld requires LC_UUID even for small executables. Fill a
        // deterministic content-derived UUID after assembling the image.
        let uuid_offset = 32 + commands.len() + 8;
        cmd(&mut commands, 0x1b, &[0, 0, 0, 0]);
        count += 2;
        (commands, count as u32, uuid_offset)
    }

    /// Output sections by segment, in layout order. TLS template data
    /// precedes TLS zero fill, which precedes ordinary zero fill.
    fn segment_plan(&self) -> Vec<(&'static str, u32, u32, Vec<usize>)> {
        [
            ("__TEXT", 5, 0),
            ("__DATA_CONST", 3, 0x10),
            ("__DATA", 3, 0),
        ]
        .into_iter()
        .map(|(segment, prot, flags)| {
            // Like ld64, leave out linker-made sections with nothing in them.
            let empty = |id: usize| {
                self.outputs[id].size == 0
                    && [self.common_section, self.got_section, self.stub_section].contains(&id)
            };
            let mut ids: Vec<_> = (0..self.outputs.len())
                .filter(|&id| self.outputs[id].segment == segment && !empty(id))
                .collect();
            ids.sort_by_key(|&id| {
                let s = &self.outputs[id];
                let rank = match s.flags & 255 {
                    0x11 => 1,
                    0x12 => 2,
                    1 => 3,
                    _ => 0,
                };
                // ld64's __TEXT order: __text, other code, __stubs, the rest
                // in input order, then __unwind_info and __eh_frame.
                let text = match (segment, s.name.as_str()) {
                    ("__TEXT", "__text") => 0,
                    ("__TEXT", _) if id == self.stub_section => 2,
                    ("__TEXT", _) if id == self.unwind_section => 4,
                    ("__TEXT", "__eh_frame") => 5,
                    ("__TEXT", _) if s.flags & 0x8000_0000 != 0 => 1,
                    _ => 3,
                };
                (rank, text, id)
            });
            (segment, prot, flags, ids)
        })
        .collect()
    }

    /// Bytes reserved at the start of `__TEXT` for the Mach-O header, load
    /// commands, `LC_CODE_SIGNATURE` and padding. Code follows directly,
    /// as ld64 lays it out, rather than at the next page.
    fn header_size(&self) -> usize {
        let mut segments: Vec<_> = self
            .segment_plan()
            .into_iter()
            .map(|(name, prot, flags, sections)| Segment {
                name,
                address: 0,
                vm: 0,
                file: 0,
                size: 0,
                prot,
                flags,
                sections,
            })
            .collect();
        let extra = usize::from(self.options.library.is_none()) + 1; // __PAGEZERO, __LINKEDIT
        segments.extend((0..extra).map(|_| Segment {
            name: "__LINKEDIT",
            address: 0,
            vm: 0,
            file: 0,
            size: 0,
            prot: 1,
            flags: 0,
            sections: Vec::new(),
        }));
        // Opcode streams take one command and 16 more bytes than chained
        // fixups' two, so reserve for them whichever the image uses.
        let tables = Tables {
            fixups: vec![(0, 0); 4],
            ..Tables::default()
        };
        let (commands, _, _) = self.load_commands(&segments, &tables);
        32 + commands.len() + 16 + HEADER_PAD
    }

    pub(super) fn layout(&mut self) -> Result<(Vec<Segment>, usize, u64)> {
        let mut segments = Vec::new();
        if self.options.library.is_none() {
            segments.push(Segment {
                name: "__PAGEZERO",
                address: 0,
                vm: BASE as usize,
                file: 0,
                size: 0,
                prot: 0,
                flags: 0,
                sections: vec![],
            });
        }
        let mut file = 0;
        let mut address = self.base();
        let mut ordinal = 1u16;
        let header = self.header_size();
        if header > PAGE {
            return fail("load commands exceed the first page");
        }
        for (seg, prot, flags, ids) in self.segment_plan() {
            let start = file;
            let vmstart = address;
            if seg == "__TEXT" {
                file = header;
                address += header as u64;
            }
            let mut file_end = file;
            let tls_alignment = ids
                .iter()
                .filter(|&&id| matches!(self.outputs[id].flags & 255, 0x11 | 0x12))
                .map(|&id| self.outputs[id].alignment)
                .max()
                .unwrap_or(0);
            let mut tls_started = false;
            for &id in &ids {
                let s = &mut self.outputs[id];
                if !tls_started && matches!(s.flags & 255, 0x11 | 0x12) {
                    // dyld uses offsets into a malloc-backed TLS template.
                    // Preserve section alignment relative to the template base,
                    // not only relative to the executable's image base.
                    s.alignment = s.alignment.max(tls_alignment);
                    tls_started = true;
                }
                let a = 1 << s.alignment;
                // Segment starts are at least 16 KiB aligned, and all section
                // alignments above that are handled in VM and file together.
                let pad = align(address as usize, a) - address as usize;
                address += pad as u64;
                s.address = address;
                s.ordinal = ordinal as u8;
                ordinal += 1;
                if !zero_fill(s.flags) {
                    file += pad;
                    s.file = file;
                    file += s.size;
                    file_end = file;
                }
                address += s.size as u64;
            }
            file = align(file_end, PAGE);
            address = align(address as usize, PAGE) as u64;
            segments.push(Segment {
                name: seg,
                address: vmstart,
                vm: (address - vmstart) as usize,
                file: start,
                size: file - start,
                prot,
                flags,
                sections: ids,
            });
        }
        if ordinal > 256 {
            return fail("too many executable sections");
        }
        if file > 512 * 1024 * 1024 {
            return fail("basic executable exceeds 512 MiB file limit");
        }
        Ok((segments, file, address))
    }
    fn relocation_sections(&self) -> impl Iterator<Item = &read::Section<'data>> {
        let discarded = &self.discarded;
        self.objects.iter().enumerate().flat_map(move |(oi, o)| {
            o.sections
                .iter()
                .enumerate()
                .filter_map(move |(si, s)| relocates(s, discarded, (oi, si)).then_some(s))
        })
    }

    fn relocate(&mut self, parallel_image: bool) -> Result<Early> {
        // A worker needs enough fixups to amortize scoped-thread startup.
        let fixups: usize = self
            .relocation_sections()
            .map(|s| s.relocations().len())
            .sum();
        let workers = crate::parallel::workers(fixups, 32768);
        // A file image with this many symbols builds its layout tables on
        // helper threads while the workers relocate.
        let tables = self.jit.is_none()
            && workers > 1
            && crate::parallel::workers(
                self.objects.iter().map(|object| object.symbols.len()).sum(),
                16 * 1024,
            ) >= 4;
        let early = ((parallel_image || tables) && workers > 2)
            .then(|| self.relocate_early_unwind())
            .flatten();
        let prepared = self.relocate_jobs(workers, early.as_ref(), tables)?;
        for (index, out) in self.outputs.iter_mut().enumerate() {
            if !zero_fill(out.flags)
                && !out.direct_contributions
                && !(parallel_image && index == self.unwind_section)
            {
                out.data.resize(out.size, 0);
            }
        }
        Ok(prepared)
    }

    // Unwind generation reads relocated metadata plus finalized addresses.
    // Patch its inputs first so it can run alongside other relocations.
    // If a preview fails, ordinary relocation reports errors in input order.
    fn relocate_early_unwind(&mut self) -> Option<BTreeSet<(usize, usize)>> {
        let mut jobs = Vec::new();
        for (oi, object) in self.objects.iter().enumerate() {
            for (si, section) in object.sections.iter().enumerate() {
                if relocates(section, &self.discarded, (oi, si))
                    && (section.is_compact_unwind() || section.name == "__eh_frame")
                {
                    jobs.push((oi, si));
                }
            }
        }
        let parts = crate::parallel::map(
            jobs,
            |&(oi, si)| self.objects[oi].sections[si].data.len(),
            256 * 1024,
            |(oi, si)| {
                Some((
                    oi,
                    si,
                    self.patch_section(oi, si, self.objects[oi].sections[si].data.clone())
                        .ok()?,
                ))
            },
        )
        .into_iter()
        .collect::<Option<Vec<_>>>()?;
        let mut early = BTreeSet::new();
        for (oi, si, part) in parts {
            self.apply_section(oi, si, part);
            early.insert((oi, si));
        }
        Some(early)
    }

    #[cfg(test)]
    fn relocate_with_workers(&mut self, workers: usize) -> Result<()> {
        self.relocate_jobs(workers, None, false).map(drop)
    }

    fn relocate_jobs(
        &mut self,
        workers: usize,
        early: Option<&BTreeSet<(usize, usize)>>,
        tables: bool,
    ) -> Result<Early> {
        if workers <= 1 {
            return self.relocate_serial().map(|()| Early::Nothing);
        }
        let total: usize = self
            .relocation_sections()
            .map(|s| s.relocations().len().max(s.data.len() / 64).max(1))
            .sum();
        let target = total.div_ceil(workers.saturating_mul(2));
        let mut jobs = Vec::new();
        for (oi, o) in self.objects.iter_mut().enumerate() {
            for (si, s) in o.sections.iter_mut().enumerate() {
                if !relocates(s, &self.discarded, (oi, si))
                    || early.is_some_and(|early| early.contains(&(oi, si)))
                {
                    continue;
                }
                let count = s.relocations().len();
                let split = count > 4096
                    && count.max(s.data.len() / 64) > target
                    && s.name != "__eh_frame"
                    && s.name != "__compact_unwind"
                    && s.packed_relocs.is_empty()
                    && s.relocs.iter().all(|r| r.operation != Operation::Foreign);
                let grain = if split { 4096 } else { count.max(1) };
                let size = s.data.len();
                let mut data = if split {
                    None
                } else {
                    Some(std::mem::take(&mut s.data))
                };
                let mut first = 0;
                let mut start = 0;
                loop {
                    let last = (first + grain).min(count);
                    let end = if last == count {
                        size
                    } else {
                        s.relocs[last].offset as usize
                    };
                    jobs.push(RelocationJob {
                        object: oi,
                        section: si,
                        cost: (last - first).max((end - start) / 64).max(1),
                        data: data.take(),
                        bytes: start..end,
                        fixups: first..last,
                    });
                    if last == count {
                        break;
                    }
                    first = last;
                    start = end;
                }
            }
        }
        let patch = |workers| {
            crate::parallel::map_with_workers(
                jobs,
                |job| job.cost,
                workers,
                |mut job| {
                    let data = job.data.take().unwrap_or_else(|| {
                        self.objects[job.object].sections[job.section].data[job.bytes.clone()]
                            .to_vec()
                            .into()
                    });
                    RelocationResult {
                        object: job.object,
                        section: job.section,
                        patched: self.patch_range(&job, data),
                    }
                },
            )
        };
        let (results, prepared) = if tables {
            // Three helpers build the tables. As for a JIT image, frame
            // decoding and patching share the remaining capacity.
            let budget = crate::parallel::available().saturating_sub(3).max(2);
            let frames = if early.is_some() {
                self.unwind_workers().min(budget.div_ceil(2))
            } else {
                0
            };
            let debug_map = self.options.debug_directory.is_some();
            std::thread::scope(|scope| {
                let linker = &*self;
                let exports = scope.spawn(|| linker.exports());
                let starts = scope.spawn(|| linker.function_starts());
                let symbols = (!debug_map).then(|| scope.spawn(|| linker.named_symbols(false)));
                let unwind = early.map(|_| scope.spawn(move || linker.unwind(frames)));
                let results = patch(workers.min(budget - frames).max(1));
                let join = "layout table worker panicked";
                (
                    results,
                    Early::File(LayoutTables {
                        exports: exports.join().expect(join),
                        starts: starts.join().expect(join),
                        symbols: symbols.map(|symbols| symbols.join().expect(join)),
                        unwind: unwind.map(|unwind| unwind.join().expect(join)),
                    }),
                )
            })
        } else if early.is_some() {
            // Two helpers build starts and symbols. Share the remaining
            // capacity between frame decoding and patching, leaving spare
            // frame workers to patch when there is little DWARF data.
            let budget = crate::parallel::available().saturating_sub(2).max(2);
            let frames = self.unwind_workers().min(budget.div_ceil(2));
            std::thread::scope(|scope| {
                let linker = &self;
                let table = scope.spawn(|| linker.prepare_jit_tables(frames));
                let results = patch(workers.min(budget - frames));
                (
                    results,
                    Early::Jit(table.join().expect("JIT table worker panicked")),
                )
            })
        } else {
            (patch(workers), Early::Nothing)
        };
        // Input and chunk order select the first error and binding precedence.
        for result in results {
            let patched = result
                .patched
                .map_err(|e| self.relocation_error(result.object, result.section, e))?;
            self.apply_section(result.object, result.section, patched);
        }
        Ok(prepared)
    }
    fn relocation_error(&self, oi: usize, si: usize, error: Error) -> String {
        format!(
            "{}: {},{}: {error}",
            self.objects[oi].name,
            self.objects[oi].sections[si].segment,
            self.objects[oi].sections[si].name
        )
    }
    fn relocate_serial(&mut self) -> Result<()> {
        for oi in 0..self.objects.len() {
            for si in 0..self.objects[oi].sections.len() {
                if !relocates(&self.objects[oi].sections[si], &self.discarded, (oi, si)) {
                    continue;
                }
                self.relocate_section(oi, si)
                    .map_err(|e| self.relocation_error(oi, si, e))?;
            }
        }
        Ok(())
    }
    pub(crate) fn relocate_section(&mut self, oi: usize, si: usize) -> Result<()> {
        let data = std::mem::take(&mut self.objects[oi].sections[si].data);
        let patched = self.patch_section(oi, si, data)?;
        self.apply_section(oi, si, patched);
        Ok(())
    }
    pub(crate) fn preview_compact_unwind(
        &self,
        oi: usize,
        si: usize,
    ) -> Result<std::borrow::Cow<'data, [u8]>> {
        Ok(self
            .patch_section(oi, si, self.objects[oi].sections[si].data.clone())?
            .data)
    }

    /// Reads finalized symbol and layout tables; each contribution owns its
    /// patch buffer and binding records independently of other contributions.
    fn patch_section(
        &self,
        oi: usize,
        si: usize,
        data: std::borrow::Cow<'data, [u8]>,
    ) -> Result<Patched<'data>> {
        let job = RelocationJob {
            object: oi,
            section: si,
            cost: 0,
            data: None,
            bytes: 0..data.len(),
            fixups: 0..self.objects[oi].sections[si].relocations().len(),
        };
        self.patch_range(&job, data)
    }
    fn patch_range(
        &self,
        job: &RelocationJob<'data>,
        mut data: std::borrow::Cow<'data, [u8]>,
    ) -> Result<Patched<'data>> {
        let (oi, si) = (job.object, job.section);
        let mut rebases = Vec::new();
        let mut binds = Vec::new();
        let mut weak_binds = Vec::new();
        let s = &self.objects[oi].sections[si];
        let metadata = s.is_compact_unwind();
        let target_of = if metadata || s.name == "__eh_frame" {
            Self::unwind_target
        } else {
            Self::reloc_target
        };
        let mut offset_for = s.relocation_offsets();
        let mut patched = RelocationRanges {
            previous_start: s.descending_relocations.then_some(usize::MAX),
            ..RelocationRanges::default()
        };
        for fixup in read::fixups_from(s.relocations().slice(job.fixups.clone()), 0..usize::MAX) {
            let (r, extra, plus) = match fixup? {
                Fixup::Single { reloc, addend } => (reloc, addend, None),
                Fixup::Difference { minus, plus } => (minus, 0, Some(plus)),
                Fixup::Native(reloc) if reloc.operation == Operation::Difference => {
                    let mut minus = reloc.clone();
                    minus.symbol = reloc.aux;
                    minus.kind = 1;
                    (minus, 0, Some(reloc))
                }
                Fixup::Native(reloc) => {
                    let addend = reloc.addend;
                    (reloc, addend, None)
                }
            };
            let low = (r.operation == Operation::PagePair).then(|| {
                let mut low = r.clone();
                low.offset = r.aux;
                low.kind += 1;
                low.pc = false;
                low.operation = Operation::Single;
                low
            });
            let mut pair_target = None;
            for mut r in std::iter::once(r).chain(low) {
                // Dead code is not written, and its targets may not exist.
                let Some(offset) = offset_for(r.offset as usize) else {
                    if r.operation == Operation::Foreign
                        && !patched
                            .insert(r.offset as usize, (r.offset as usize) + (r.width as usize))
                    {
                        return fail("overlapping relocation locations");
                    }
                    continue;
                };
                let at = (r.offset as usize)
                    .checked_sub(job.bytes.start)
                    .ok_or("relocation precedes patch range")?;
                let location = if metadata {
                    0
                } else {
                    self.outputs[s.output.ok_or("missing output section")?].address + offset as u64
                };
                let (target, mut value) = if let Some(resolved) = pair_target {
                    resolved
                } else {
                    let resolved = target_of(self, oi, &r)?;
                    if r.operation == Operation::PagePair {
                        pair_target = Some(resolved);
                    }
                    resolved
                };
                let mut difference = false;
                if let Some(unsigned) = &plus {
                    let (positive_target, positive) = target_of(self, oi, unsigned)?;
                    if matches!(positive_target, Some(Target::Import(_))) {
                        return fail("cannot form a static difference with an imported symbol");
                    }
                    if matches!(target, Some(Target::Import(_))) {
                        return fail("cannot subtract an imported symbol");
                    }
                    value = positive.wrapping_sub(value);
                    r.kind = read::UNSIGNED;
                    difference = true;
                }
                if r.operation == Operation::Foreign
                    && !patched.insert(r.offset as usize, (r.offset as usize) + (r.width as usize))
                {
                    return fail("overlapping relocation locations");
                }
                match r.kind {
                    0 => {
                        if r.pc
                            || !matches!(r.width as usize, 4 | 8)
                            || (!difference && (r.width as usize) != 8)
                        {
                            return fail("unsupported UNSIGNED relocation width/flags");
                        }
                        let raw = if r.operation != Operation::Foreign {
                            r.addend as u64
                        } else if (r.width as usize) == 8 {
                            Reader(&data).u64(at)?
                        } else {
                            Reader(&data).u32(at)? as i32 as i64 as u64
                        };
                        if !r.external && !difference {
                            let t = &self.objects[oi].sections[(r.symbol as usize) - 1];
                            if t.atoms.is_empty() {
                                value = value.wrapping_sub(t.address).wrapping_add(raw);
                            } else {
                                // The pointer holds an input address. In a split
                                // section it moves with the atom there.
                                let offset = raw
                                    .checked_sub(t.address)
                                    .ok_or("local pointer precedes its input section")?;
                                value = value - t.offset as u64 + t.place(offset as usize)? as u64;
                            }
                        } else {
                            value = value.wrapping_add(raw);
                        }
                        // The third word of a TLV descriptor is an offset in the
                        // image's contiguous TLS template, never an ASLR pointer.
                        let tls_offset = s.flags & 255 == 0x13 && (r.offset as usize) % 24 == 16;
                        if tls_offset {
                            let template = self
                                .outputs
                                .iter()
                                .filter(|s| matches!(s.flags & 255, 0x11 | 0x12))
                                .map(|s| s.address)
                                .min()
                                .ok_or("TLV descriptor without template")?;
                            let target_section = if r.external {
                                match target {
                                    Some(Target::Definition(o, sym)) => self.objects[o]
                                        .sections
                                        .get(self.objects[o].symbols[sym].section.wrapping_sub(1))
                                        .ok_or("TLV template needs a section definition")?,
                                    _ => return fail("TLV template must be a local definition"),
                                }
                            } else {
                                &self.objects[oi].sections[(r.symbol as usize) - 1]
                            };
                            if !matches!(target_section.flags & 255, 0x11 | 0x12) {
                                return fail("TLV offset must reference TLS template data");
                            }
                            value = value
                                .checked_sub(template)
                                .ok_or("TLV offset precedes template")?;
                        }
                        if !metadata && !difference && !tls_offset && self.jit.is_none() {
                            if let Some(Target::Import(import)) = target {
                                binds.push((location, (import, raw as i64)));
                                value = 0;
                            } else {
                                let absolute = matches!(target,Some(Target::Definition(o,s)) if self.objects[o].symbols[s].kind&0xe==2);
                                if !absolute {
                                    if self.outputs[s.output.unwrap()].segment == "__TEXT" {
                                        return fail(
                                            "absolute pointer relocation in read-only __TEXT requires the system linker",
                                        );
                                    }
                                    rebases.push(location);
                                }
                            }
                            if r.external {
                                let name = &self.objects[oi].symbols[r.symbol as usize].name;
                                if target.is_some_and(|t| self.coalesces(t, name)) {
                                    weak_binds.push((location, (name.to_string(), raw as i64)));
                                }
                            }
                        }
                        if (r.width as usize) == 4
                            && !((value as i64) >= i32::MIN as i64
                                && (value as i64) <= u32::MAX as i64)
                        {
                            return fail_kind(
                                ErrorKind::RelocationOverflow,
                                "32-bit difference relocation overflow",
                            );
                        }
                        data.to_mut()[at..at + (r.width as usize)]
                            .copy_from_slice(&value.to_le_bytes()[..(r.width as usize)]);
                    }
                    2..=9 => {
                        if !r.external || (r.width as usize) != 4 {
                            return fail(
                                "instruction/GOT relocations require external symbol indexes and width 4",
                            );
                        }
                        if matches!(r.kind, 8 | 9)
                            && let Some(Target::Definition(o, sym)) = target
                        {
                            let definition = &self.objects[o].symbols[sym];
                            if self.objects[o]
                                .sections
                                .get(definition.section.wrapping_sub(1))
                                .is_none_or(|s| s.flags & 255 != 0x13)
                            {
                                return fail("TLVP relocation must reference a TLS descriptor");
                            }
                        }
                        let symbol: &str = &self.objects[oi].symbols[r.symbol as usize].name;
                        if matches!(r.kind, 2 | 3 | 5 | 7 | 8) != r.pc {
                            return fail("invalid PC-relative relocation flag");
                        }
                        let mut word = Reader(&data).u32(at)?;
                        let direct = matches!(r.kind, 5 | 6)
                            && self
                                .got_direct
                                .contains(&self.got_key(oi, r.symbol as usize)?);
                        if direct {
                            // `ldr xT, [xN, slot]` becomes `add xT, xN, target`.
                            if r.kind == 6 {
                                word = 0x9100_0000 | (word & 0x3ff);
                            }
                        } else if matches!(r.kind, 5..=9) {
                            let key = self.got_key(oi, r.symbol as usize)?;
                            value = if let Some(slot) = self.jit_slot(&key) {
                                slot
                            } else {
                                self.outputs[self.got_section].address
                                    + *self.got.get(&key).ok_or("missing GOT slot")? as u64 * 8
                            };
                        } else if self.jit.is_some()
                            && target.is_some_and(|t| {
                                matches!(t, Target::Import(_)) || self.redirected(t)
                            })
                        {
                            // `value` is the resolved address. A branch that
                            // cannot reach it goes through this image's stub.
                            let encoded = if r.operation != Operation::Foreign {
                                0
                            } else {
                                aarch64_fields::branch26_addend(word)
                            };
                            let delta = i128::from(value) + i128::from(extra) + i128::from(encoded)
                                - i128::from(location);
                            if r.kind == 2 && aarch64_fields::branch26(word, delta).is_none() {
                                value = self.outputs[self.stub_section].address
                                    + self.stubs[symbol] as u64 * 12;
                            }
                        } else if matches!(target, Some(Target::Import(_)))
                            || target.is_some_and(|t| self.coalesces(t, symbol))
                        {
                            // An object that sees a private weak copy of the
                            // name addresses this image's definition directly.
                            let direct = !matches!(target, Some(Target::Import(_)))
                                && self.symbol_globals[oi][r.symbol as usize]
                                    .is_some_and(|id| self.hidden_weak[id.index()]);
                            if r.kind == 2 {
                                value = self.outputs[self.stub_section].address
                                    + self.stubs[symbol] as u64 * 12;
                            } else if !direct {
                                return fail(format!(
                                    "direct page reference to imported/coalesced symbol `{symbol}` requires GOT relocation",
                                ));
                            }
                        }
                        let patched = match r.kind {
                            2 => {
                                if word & 0x7c000000 != 0x14000000 {
                                    return fail("BRANCH26 does not address B/BL");
                                }
                                let encoded = if r.operation != Operation::Foreign {
                                    0
                                } else {
                                    aarch64_fields::branch26_addend(word)
                                };
                                let delta =
                                    i128::from(value) + i128::from(extra) + i128::from(encoded)
                                        - i128::from(location);
                                let branch = |delta: i128| {
                                    aarch64_fields::branch26(word, delta)
                                        .filter(|_| self.reaches(delta))
                                };
                                branch(delta)
                                    .or_else(|| {
                                        // An island near the branch reaches the target.
                                        let island = self.islands.island(
                                            location,
                                            u64::try_from(delta + i128::from(location)).ok()?,
                                        )?;
                                        branch(i128::from(island) - i128::from(location))
                                    })
                                    .ok_or_else(|| {
                                        Error::new(
                                            ErrorKind::RelocationOverflow,
                                            "BRANCH26 out of range: no branch island reaches",
                                        )
                                    })?
                            }
                            3 | 5 | 8 => {
                                if word & 0x9f000000 != 0x90000000 {
                                    return fail("PAGE21 does not address ADRP");
                                }
                                aarch64_fields::adrp(
                                    word,
                                    i128::from(value) + i128::from(extra),
                                    i128::from(location),
                                )
                                .ok_or_else(|| {
                                    Error::new(ErrorKind::RelocationOverflow, "ADRP out of range")
                                })?
                            }
                            4 | 6 | 9 => {
                                let scale = if let Some(scale) =
                                    aarch64_fields::load_store_scale(word)
                                {
                                    scale
                                } else if word & 0x7f400000 == 0x11000000 {
                                    0
                                } else {
                                    return fail(
                                        "PAGEOFF12 requires unshifted ADD or unsigned-offset load/store",
                                    );
                                };
                                let old = ((word >> 10) & 4095) << scale;
                                aarch64_fields::scaled_low12(
                                    word,
                                    i128::from(value) + i128::from(extra) + i128::from(old),
                                    scale,
                                )
                                .ok_or("unaligned PAGEOFF12 target")?
                            }
                            7 => {
                                // POINTER_TO_GOT has no embedded addend. Apple assemblers
                                // may leave nonzero placeholder words in LSDA/CIE data.
                                let delta = i128::from(value) - i128::from(location);
                                let Ok(delta) = i32::try_from(delta) else {
                                    return fail_kind(
                                        ErrorKind::RelocationOverflow,
                                        "POINTER_TO_GOT overflow",
                                    );
                                };
                                delta as u32
                            }
                            _ => unreachable!(),
                        };
                        data.to_mut()[at..at + 4].copy_from_slice(&patched.to_le_bytes());
                    }
                    _ => {
                        return fail_kind(
                            ErrorKind::Unsupported,
                            format!(
                                "unsupported arm64 relocation type {} at {:#x} (unsupported TLS/authentication form)",
                                r.kind,
                                (r.offset as usize)
                            ),
                        );
                    }
                }
            }
        }
        Ok(Patched {
            data,
            start: job.bytes.start,
            rebases,
            binds,
            weak_binds,
        })
    }
    fn apply_section(&mut self, oi: usize, si: usize, patched: Patched<'data>) {
        let Patched {
            data,
            start,
            rebases,
            binds,
            weak_binds,
        } = patched;
        self.rebases.extend(rebases);
        self.binds.extend(binds);
        self.weak_binds.extend(weak_binds);
        let s = &self.objects[oi].sections[si];
        let metadata = s.is_compact_unwind();
        if s.output
            .is_some_and(|id| self.outputs[id].direct_contributions)
        {
            debug_assert!(s.atoms.is_empty());
            let whole = start == 0 && data.len() == s.size;
            let original = &mut self.objects[oi].sections[si].data;
            if whole {
                *original = data;
            } else {
                // Parallel relocation patches chunks of a large section.
                original.to_mut()[start..start + data.len()].copy_from_slice(&data);
            }
            return;
        }
        // A complete owned contribution can become its output buffer. Metadata
        // keeps its input payload because unwind generation reads it afterward.
        if !metadata
            && s.name != "__eh_frame"
            && let Some(id) = s.output
            && s.atoms.is_empty()
            && s.offset == 0
            && start == 0
            && data.len() == self.outputs[id].size
            && let std::borrow::Cow::Owned(bytes) = data
        {
            self.outputs[id].data = bytes;
            self.objects[oi].sections[si].data = Default::default();
            return;
        }
        if let Some(id) = s.output.filter(|_| !data.is_empty()) {
            let size = self.outputs[id].size;
            let out = &mut self.outputs[id].data;
            out.reserve(size.saturating_sub(out.len()));
            if s.atoms.is_empty() {
                merge_bytes(out, s.offset + start, &data);
            } else {
                for a in s.atoms.iter().filter(|a| a.live) {
                    let left = a.start.max(start);
                    let right = a.end.min(start + data.len());
                    if left < right {
                        let offset = a.offset + left - a.start;
                        merge_bytes(out, offset, &data[left - start..right - start]);
                    }
                }
            }
        }
        // Only the unwind builder reads relocated input payloads afterward.
        // All other bytes are now in their merged output sections.
        if metadata || s.name == "__eh_frame" {
            self.objects[oi].sections[si].data = data;
        } else {
            self.objects[oi].sections[si].data = Default::default();
        }
    }
    fn make_got_stubs(&mut self) -> Result<()> {
        for (symbol, &index) in &self.got {
            let addr = self.outputs[self.got_section].address + index as u64 * 8;
            let target = self.got_targets[symbol];
            let value = match target {
                Target::Import(i) if self.jit.is_none() => {
                    self.binds.insert(addr, (i, 0));
                    0
                }
                _ => {
                    if !matches!(target,Target::Definition(o,s) if self.objects[o].symbols[s].kind&0xe==2)
                    {
                        self.rebases.push(addr);
                    }
                    self.reference_address(target)?
                }
            };
            if self.coalesces(target, symbol) {
                self.weak_binds.insert(addr, (symbol.clone(), 0));
            }
            self.outputs[self.got_section].data[index * 8..index * 8 + 8]
                .copy_from_slice(&value.to_le_bytes());
        }
        for (symbol, &index) in &self.stubs {
            let addr = self.outputs[self.stub_section].address + index as u64 * 12;
            let got = match self.jit_slot(symbol) {
                Some(slot) => slot,
                None => self.outputs[self.got_section].address + self.got[symbol] as u64 * 8,
            };
            let adrp = aarch64_fields::adrp(0x90000010, i128::from(got), i128::from(addr))
                .ok_or("stub ADRP out of range")?;
            let ldr = aarch64_fields::imm12(0xf9400210, (got as u32 & 4095) / 8);
            let out = &mut self.outputs[self.stub_section].data;
            for (i, w) in [adrp, ldr, 0xd61f0200].into_iter().enumerate() {
                out[index * 12 + i * 4..index * 12 + i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
        }
        Ok(())
    }
    fn exports(&self) -> Result<Vec<u8>> {
        // `globals` iterates in byte order, which the trie construction needs.
        let mut entries: Vec<(&[u8], Vec<u8>)> = Vec::new();
        for (symbol, &target) in &self.globals {
            if matches!(target, Target::Import(_) | Target::SectionBoundary(_, _)) {
                continue;
            }
            if matches!(target, Target::Common(_)) && self.private_commons.contains(symbol) {
                continue;
            }
            if matches!(target, Target::Header) && !self.exported_header(symbol) {
                continue;
            }
            if let Target::Definition(o, s) = target
                && self.objects[o].symbols[s].kind & 0x10 != 0
            {
                continue;
            }
            let absolute =
                matches!(target,Target::Definition(o,s) if self.objects[o].symbols[s].kind&0xe==2);
            let mut term = Vec::new();
            let tls = matches!(target, Target::Definition(o, sym) if self.objects[o].symbols[sym].section != 0 && self.objects[o].sections[self.objects[o].symbols[sym].section - 1].flags & 255 == 0x13);
            let weak = matches!(target, Target::Definition(o,s) if self.objects[o].symbols[s].desc & 0x80 != 0);
            leb128::unsigned(
                &mut term,
                (if absolute {
                    2
                } else if tls {
                    1
                } else {
                    0
                }) | if weak { 4 } else { 0 },
            );
            leb128::unsigned(
                &mut term,
                (self.address(target)? - if absolute { 0 } else { self.base() }).into(),
            );
            entries.push((symbol.as_bytes(), term));
        }
        Ok(export_trie(&entries))
    }
}

/// Encodes a dyld export trie for `entries`, sorted by name with no
/// duplicates. Each edge carries the whole run of bytes up to the next branch
/// or terminal, so the trie has at most two nodes per entry.
fn export_trie(entries: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
    struct Node<'a> {
        terminal: &'a [u8],
        edges: Vec<(&'a [u8], usize)>,
    }
    let mut nodes = vec![Node {
        terminal: &[],
        edges: Vec::new(),
    }];
    // Each pending node owns the entries in `range`, which share their first
    // `depth` bytes. An explicit stack avoids host recursion on long names.
    let mut pending = vec![(0, 0..entries.len(), 0)];
    while let Some((node, range, depth)) = pending.pop() {
        let mut at = range.start;
        if at < range.end && entries[at].0.len() == depth {
            nodes[node].terminal = &entries[at].1;
            at += 1;
        }
        while at < range.end {
            let name = entries[at].0;
            let mut end = at + 1;
            while end < range.end && entries[end].0[depth] == name[depth] {
                end += 1;
            }
            // In sorted order the first and last names bound the group's
            // common prefix.
            let last = entries[end - 1].0;
            let shared = depth
                + name[depth..]
                    .iter()
                    .zip(&last[depth..])
                    .take_while(|(a, b)| a == b)
                    .count();
            let child = nodes.len();
            nodes.push(Node {
                terminal: &[],
                edges: Vec::new(),
            });
            nodes[node].edges.push((&name[depth..shared], child));
            pending.push((child, at..end, shared));
            at = end;
        }
    }
    // ld64's order: the root, then each other node after its children, so
    // most child offsets are small. Its root reserves 5-byte offsets and
    // pads what the ULEB128 leaves unused.
    let mut order = vec![0];
    let mut stack = vec![(0, 0)];
    while let Some((node, edge)) = stack.pop() {
        if let Some(&(_, child)) = nodes[node].edges.get(edge) {
            stack.push((node, edge + 1));
            stack.push((child, 0));
        } else if node != 0 {
            order.push(node);
        }
    }
    let root = &nodes[0];
    let mut root_size = Vec::new();
    leb128::unsigned(&mut root_size, root.terminal.len() as u128);
    let root_size = root_size.len()
        + root.terminal.len()
        + 1
        + root
            .edges
            .iter()
            .map(|(label, _)| label.len() + 6)
            .sum::<usize>();
    // Child offsets are ULEB128, so iterate until every node's offset is stable.
    let mut offsets = vec![0; nodes.len()];
    loop {
        let mut out = Vec::new();
        let mut new = vec![0; nodes.len()];
        for &id in &order {
            let n = &nodes[id];
            new[id] = out.len();
            leb128::unsigned(&mut out, n.terminal.len() as u128);
            out.extend_from_slice(n.terminal);
            out.push(n.edges.len() as u8);
            for &(label, child) in &n.edges {
                out.extend_from_slice(label);
                out.push(0);
                leb128::unsigned(&mut out, offsets[child] as u128);
            }
            if id == 0 {
                out.resize(root_size, 0);
            }
        }
        if new == offsets {
            return out;
        }
        offsets = new;
    }
}
fn segment_offset(segments: &[Segment], addr: u64) -> Result<(u8, u64)> {
    segments
        .iter()
        .enumerate()
        .find(|(_, s)| s.prot & 2 != 0 && addr >= s.address && addr < s.address + s.vm as u64)
        .map(|(i, s)| (i as u8, addr - s.address))
        .ok_or_else(|| "dyld fixup outside writable segment".into())
}
fn bind_at(out: &mut Vec<u8>, segments: &[Segment], addr: u64, addend: i64) -> Result<()> {
    let (seg, off) = segment_offset(segments, addr)?;
    out.extend_from_slice(&[0x51, 0x60]);
    leb128::signed(out, addend.into());
    out.push(0x70 | seg);
    leb128::unsigned(out, off.into());
    out.push(0x90);
    Ok(())
}
fn nlist(
    out: &mut Vec<u8>,
    strings: &mut Vec<u8>,
    symbol: &str,
    kind: u8,
    section: u8,
    desc: u16,
    value: u64,
) {
    u32le(out, strings.len() as u32);
    out.extend_from_slice(&[kind, section]);
    out.extend_from_slice(&desc.to_le_bytes());
    u64le(out, value);
    strings.extend_from_slice(symbol.as_bytes());
    strings.push(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_mach_relocations_match_decoded_relocations() {
        let source = ".text\n.globl _main\n_main:\nadrp x0,_data@PAGE\nadd x0,x0,_data@PAGEOFF\nret\n.data\n_data:\n.quad _main\n.quad _data-_main\n";
        let bytes = keel_asm::assemble_object(source).unwrap();
        let decoded = Object::parse("test.o", &bytes, false).unwrap();
        assert!(decoded.sections.iter().any(|s| !s.relocs.is_empty()));
        assert!(
            decoded
                .sections
                .iter()
                .all(|s| matches!(s.data, std::borrow::Cow::Borrowed(_)))
        );
        let packed = Object::parse_packed("test.o", &bytes, false).unwrap();
        let archive = crate::archive::build(
            &[Input {
                name: "test.o",
                bytes: &bytes,
            }],
            keel_util::Target::Aarch64AppleDarwin,
        )
        .unwrap();
        let archive = read::archive("libtest.a", &archive, false).unwrap();
        let mut selected = Vec::new();
        extract::archives(&mut selected, vec![archive], true, true, &mut |_| false).unwrap();
        let emit = |object| {
            let mut image = std::io::Cursor::new(Vec::new());
            prepare_with_objects(
                &[],
                vec![object],
                Options {
                    dylibs: vec![Dylib {
                        install_name: "/usr/lib/libSystem.B.dylib".into(),
                        exports: Default::default(),
                        weak_exports: Default::default(),
                    }],
                    ..Options::default()
                },
            )
            .unwrap()
            .emit_to(&mut image, |image, _, size| {
                image.get_mut().resize(size, 0);
                Ok(())
            })
            .unwrap();
            image.into_inner()
        };
        let expected = emit(decoded);
        for object in [packed, selected.pop().unwrap()] {
            assert!(
                object
                    .sections
                    .iter()
                    .any(|s| { s.descending_relocations && !s.packed_relocs.is_empty() })
            );
            assert!(object.sections.iter().all(|s| {
                s.relocs.is_empty() && matches!(s.data, std::borrow::Cow::Borrowed(_))
            }));
            assert_eq!(emit(object), expected);
        }
    }

    #[test]
    fn export_trie_round_trips_prefixes_branches_and_payloads() {
        fn uleb(b: &[u8], at: &mut usize) -> usize {
            let (mut value, mut shift) = (0, 0);
            loop {
                let byte = b[*at];
                *at += 1;
                value |= usize::from(byte & 127) << shift;
                if byte & 128 == 0 {
                    return value;
                }
                shift += 7;
            }
        }
        fn visit(trie: &[u8], node: usize, name: Vec<u8>, out: &mut Vec<(Vec<u8>, Vec<u8>)>) {
            let mut at = node;
            let size = uleb(trie, &mut at);
            if size != 0 {
                out.push((name.clone(), trie[at..at + size].to_vec()));
            }
            at += size;
            let count = trie[at];
            at += 1;
            for _ in 0..count {
                let end = at + trie[at..].iter().position(|&b| b == 0).unwrap();
                let mut child = name.clone();
                child.extend_from_slice(&trie[at..end]);
                at = end + 1;
                let offset = uleb(trie, &mut at);
                // Every node but the root follows its children.
                assert!(node == 0 || offset < node);
                visit(trie, offset, child, out);
            }
        }
        let names = [
            "",
            "_a",
            "_ab",
            "_abc",
            "_abd",
            "_b",
            "_bcd",
            "_bce_long_tail",
        ];
        let entries: Vec<(&[u8], Vec<u8>)> = names
            .iter()
            .enumerate()
            .map(|(i, name)| (name.as_bytes(), vec![0, 0x80 | i as u8, 1]))
            .collect();
        let trie = export_trie(&entries);
        let mut decoded = Vec::new();
        visit(&trie, 0, Vec::new(), &mut decoded);
        decoded.sort();
        let expected: Vec<_> = entries
            .iter()
            .map(|(n, t)| (n.to_vec(), t.clone()))
            .collect();
        assert_eq!(decoded, expected);
        // A run without branches is one edge: "_bce_long_tail" adds one node.
        assert_eq!(trie.windows(10).filter(|w| w == b"_long_tail").count(), 1);
        assert!(export_trie(&[]).len() <= 2);
        // ld64's root reserves a 5-byte offset for its one "_" edge.
        let underscored: Vec<(&[u8], Vec<u8>)> = vec![(b"_a", vec![0, 1]), (b"_b", vec![0, 2])];
        let trie = export_trie(&underscored);
        assert_eq!(&trie[..4], &[0, 1, b'_', 0]);
        assert_eq!(&trie[5..9], &[0; 4]);
        // The root, two 4-byte leaves, then their parent.
        assert_eq!(trie[4], 17);
    }

    #[test]
    fn relocation_intervals_match_byte_oracle_in_arbitrary_order() {
        let choices: Vec<_> = (0..5)
            .flat_map(|at| [0, 1, 2, 4, 8].map(|width| (at, at + width)))
            .collect();
        for a in &choices {
            for b in &choices {
                for c in &choices {
                    let mut ranges = RelocationRanges::default();
                    let mut bytes = BTreeSet::new();
                    for &(start, end) in [a, b, c] {
                        let expected = (start..end).all(|byte| bytes.insert(byte));
                        assert_eq!(ranges.insert(start, end), expected, "{a:?}, {b:?}, {c:?}");
                        if !expected {
                            break;
                        }
                    }
                }
            }
        }
        for offsets in [
            vec![0, 8, 16, 24, 32],
            vec![32, 24, 16, 8, 0],
            vec![0, 32, 8, 24, 16],
            vec![32, 0, 16, 8, 24],
        ] {
            let mut ranges = RelocationRanges::default();
            for start in offsets {
                assert!(ranges.insert(start, start + 8));
            }
            for (start, end) in [(0, 1), (7, 9), (16, 24), (39, 41)] {
                assert!(!ranges.insert(start, end));
            }
            assert!(ranges.insert(40, 48));
        }
    }

    #[test]
    fn overlap_checks_follow_pair_validation_and_precede_width_checks() {
        let source = ".text\n.globl _main\n_main:\nret\n.data\n.quad _main\n.quad _main\n";
        let bytes = keel_asm::assemble_object(source).unwrap();
        let make = || {
            prepare_linker(
                &[Input {
                    name: "pairs.o",
                    bytes: &bytes,
                }],
                Options {
                    dylibs: vec![Dylib {
                        install_name: "/usr/lib/libSystem.B.dylib".into(),
                        exports: Default::default(),
                        weak_exports: Default::default(),
                    }],
                    ..Options::default()
                },
            )
            .unwrap()
        };
        let l = make();
        let si = l.objects[0]
            .sections
            .iter()
            .position(|s| s.name == "__data")
            .unwrap();
        let mut pointer = l.objects[0].sections[si].relocs[0].clone();
        pointer.offset = 0;
        let check = |relocs, expected| {
            let mut l = make();
            l.objects[0].sections[si].descending_relocations = false;
            l.objects[0].sections[si].relocs = relocs;
            assert_eq!(l.relocate_section(0, si).err().unwrap(), expected);
        };
        let mut narrow = pointer.clone();
        narrow.width = 4;
        check(
            vec![pointer.clone(), narrow.clone()],
            "overlapping relocation locations",
        );
        narrow.offset = 8;
        check(
            vec![pointer.clone(), narrow],
            "unsupported UNSIGNED relocation width/flags",
        );
        let mut subtractor = pointer.clone();
        subtractor.kind = 1;
        check(
            vec![pointer.clone(), subtractor.clone()],
            "unpaired SUBTRACTOR",
        );
        check(
            vec![pointer.clone(), subtractor.clone(), pointer.clone()],
            "overlapping relocation locations",
        );
        // dead_strip and relocation share one pair decoder, so both reject
        // a difference narrower than 4 bytes as a malformed pair.
        let mut narrow_subtractor = subtractor.clone();
        narrow_subtractor.offset = 8;
        narrow_subtractor.width = 2;
        let mut narrow_unsigned = pointer.clone();
        narrow_unsigned.offset = 8;
        narrow_unsigned.width = 2;
        check(
            vec![pointer.clone(), narrow_subtractor, narrow_unsigned],
            "invalid SUBTRACTOR/UNSIGNED pair",
        );
        let mut bad_unsigned = pointer.clone();
        bad_unsigned.pc = true;
        check(
            vec![pointer.clone(), subtractor, bad_unsigned],
            "invalid SUBTRACTOR/UNSIGNED pair",
        );
        let mut addend = pointer.clone();
        addend.kind = 10;
        addend.symbol = 0;
        addend.external = false;
        addend.width = 4;
        check(vec![pointer.clone(), addend.clone()], "unpaired ADDEND");
        let mut branch = pointer.clone();
        branch.kind = 2;
        branch.pc = true;
        branch.width = 4;
        check(
            vec![pointer.clone(), addend.clone(), branch.clone()],
            "overlapping relocation locations",
        );
        addend.width = 8;
        check(vec![pointer, addend, branch], "invalid ARM64_RELOC_ADDEND");
    }
    #[test]
    fn complete_owned_contributions_move_into_output_and_empty_tails_pad() {
        let source = ".globl _main\n_main:\nb _main\n.data\n_pointer:\n.quad _main\n";
        let object = keel_asm::assemble(source).unwrap().into_object().unwrap();
        for aligned_tail in [false, true] {
            let mut objects = vec![Object::from_owned("main".into(), object.clone()).unwrap()];
            if aligned_tail {
                objects.push(
                    Object::from_owned(
                        "empty".into(),
                        keel_asm::assemble(".text\n.p2align 4\n.data\n.p2align 4\n")
                            .unwrap()
                            .into_object()
                            .unwrap(),
                    )
                    .unwrap(),
                );
            }
            let mut l = prepare_with_objects(
                &[],
                objects,
                Options {
                    dylibs: vec![Dylib {
                        install_name: "/usr/lib/libSystem.B.dylib".into(),
                        exports: Default::default(),
                        weak_exports: Default::default(),
                    }],
                    ..Options::default()
                },
            )
            .unwrap();
            let original: Vec<_> = l.objects[0]
                .sections
                .iter()
                .map(|s| (s.data.as_ptr(), s.output.unwrap()))
                .collect();
            l.layout().unwrap();
            let main = l.address(*l.globals.get("_main").unwrap()).unwrap();
            l.relocate(false).unwrap();
            for ((pointer, id), input) in original.into_iter().zip(&l.objects[0].sections) {
                let out = &l.outputs[id];
                if aligned_tail {
                    assert_eq!(out.data.len(), 16, "{},{}", out.segment, out.name);
                    assert!(out.data[input.size..].iter().all(|b| *b == 0));
                } else {
                    assert_eq!(out.data.as_ptr(), pointer, "owned payload must move");
                }
                assert!(input.data.is_empty());
                if out.name == "__data" {
                    assert_eq!(&out.data[..8], &main.to_le_bytes());
                }
            }
        }
    }

    #[test]
    fn got_and_stub_discovery_tracks_uses_independently() {
        let source = ".subsections_via_symbols\n.globl _main\n_main:\n\
            bl _local\nbl _local\n\
            adrp x0,_local@GOTPAGE\nldr x0,[x0,_local@GOTPAGEOFF]\n\
            adrp x0,_puts@GOTPAGE\nldr x0,[x0,_puts@GOTPAGEOFF]\n\
            bl _puts\nbl _puts\nbl _weak\nbl _weak\n\
            adrp x0,_weak@GOTPAGE\nldr x0,[x0,_weak@GOTPAGEOFF]\nret\n\
            _local:\nret\n.globl _weak\n.weak_definition _weak\n_weak:\nret\n\
            _dead:\nbl _missing\nret\n";
        let assembly = keel_asm::assemble(source).unwrap();
        let bytes = assembly.to_macho().unwrap();
        for native in [false, true] {
            let options = Options {
                dead_strip: true,
                dylibs: vec![Dylib {
                    install_name: "/usr/lib/libSystem.B.dylib".into(),
                    exports: ["_puts"].into_iter().collect(),
                    weak_exports: Default::default(),
                }],
                ..Options::default()
            };
            let mut linker = if native {
                prepare_with_objects(
                    &[],
                    vec![
                        Object::from_owned("uses".into(), assembly.clone().into_object().unwrap())
                            .unwrap(),
                    ],
                    options,
                )
                .unwrap()
            } else {
                prepare_linker(
                    &[Input {
                        name: "uses",
                        bytes: &bytes,
                    }],
                    options,
                )
                .unwrap()
            };
            // `_local`'s GOT load becomes `adrp` + `add`, so only the
            // import and the coalescing definition keep slots.
            assert_eq!(
                linker.got.keys().map(String::as_str).collect::<Vec<_>>(),
                ["_puts", "_weak"],
                "native={native}"
            );
            assert_eq!(
                linker.stubs.keys().map(String::as_str).collect::<Vec<_>>(),
                ["_puts", "_weak"]
            );
            assert_eq!(linker.imports.len(), 1, "dead imports stay absent");
            linker.layout().unwrap();
            linker.relocate(false).unwrap();
            linker.make_got_stubs().unwrap();
        }
    }

    const RELOCATION_SOURCES: [&str; 2] = [
        ".globl _main\n_main:\n.cfi_startproc\n.cfi_def_cfa x28,16\nbl _helper\nret\n.cfi_endproc\n.data\n_data:\n.quad _main\n.quad _puts\n.quad _weak\n",
        ".globl _helper\n_helper:\nbl _puts\nb _main\n.globl _weak\n.weak_definition _weak\n_weak:\nret\n.data\n_other:\n.quad _helper\n",
    ];

    #[test]
    fn standalone_archive_and_parallel_tables_preserve_serial_image() {
        struct Symbols;
        impl JitSymbols for Symbols {
            fn prior(&mut self, _: &str) -> Option<u64> {
                None
            }
            fn system(&mut self, name: &str) -> Option<u64> {
                (name == "_puts").then_some(BASE + 0x10000)
            }
            fn standalone(&self) -> bool {
                true
            }
        }
        let [main, helper] = RELOCATION_SOURCES.map(|s| keel_asm::assemble_object(s).unwrap());
        let objects = [
            Input {
                name: "main.o",
                bytes: &main,
            },
            Input {
                name: "helper.o",
                bytes: &helper,
            },
        ];
        let archive =
            crate::archive::build(&objects, keel_util::Target::Aarch64AppleDarwin).unwrap();
        let link = |inputs: &[Input<'_>], workers| {
            crate::parallel::FORCED_WORKERS.with(|limit| {
                let saved = limit.replace(Some(workers));
                let mut image = Vec::new();
                let linked = link_jit(Vec::new(), inputs, BASE, &mut Symbols, &mut image);
                limit.set(saved);
                linked.unwrap();
                image
            })
        };
        let serial = link(&objects, 1);
        assert!(
            link(&objects, 4) == serial,
            "parallel tables changed the image"
        );
        assert!(
            link(
                &[Input {
                    name: "libmain.a",
                    bytes: &archive
                }],
                8
            ) == serial,
            "archive extraction changed the image"
        );
    }

    /// A debug map lists every symbol, so the helper thread that lists
    /// them without one stands aside: the image built with helper threads
    /// is the serial image, records included.
    #[test]
    fn parallel_tables_keep_the_debug_map() {
        let debug = ".section __DWARF,__debug_str,regular,debug\n.asciz \"unit\"\n";
        let objects =
            RELOCATION_SOURCES.map(|s| keel_asm::assemble_object(&format!("{s}{debug}")).unwrap());
        let inputs = [
            Input {
                name: "main.o",
                bytes: &objects[0],
            },
            Input {
                name: "helper.o",
                bytes: &objects[1],
            },
        ];
        let link = |workers| {
            crate::parallel::FORCED_WORKERS.with(|limit| {
                let saved = limit.replace(Some(workers));
                let linked = crate::link(
                    &inputs,
                    Options {
                        dylibs: vec![Dylib {
                            install_name: "/usr/lib/libSystem.B.dylib".into(),
                            exports: ["_puts"].into_iter().collect(),
                            weak_exports: Default::default(),
                        }],
                        debug_directory: Some("/debug".into()),
                        ..Default::default()
                    },
                );
                limit.set(saved);
                linked.unwrap().bytes
            })
        };
        let serial = link(1);
        // The map names each object file, which nothing else in the image does.
        for name in [&b"main.o"[..], b"helper.o"] {
            assert!(serial.windows(name.len()).any(|w| w == name));
        }
        assert!(link(8) == serial, "helper threads changed the debug map");
    }

    fn relocation_fixture(workers: usize, invalid: bool) -> Result<Linker<'static>> {
        let sources = if invalid {
            [
                ".globl _main\n_main:\n.quad _data\n.data\n_data:\n.quad 0\n",
                ".globl _helper\n_helper:\n.quad _other\n.data\n_other:\n.quad 0\n",
            ]
        } else {
            RELOCATION_SOURCES
        };
        // The linker borrows its inputs; the fixture returns it.
        let bytes: &'static [Vec<u8>] = sources
            .iter()
            .map(|s| keel_asm::assemble_object(s).unwrap())
            .collect::<Vec<_>>()
            .leak();
        let inputs: Vec<_> = bytes
            .iter()
            .enumerate()
            .map(|(i, b)| Input {
                name: if i == 0 { "first.o" } else { "second.o" },
                bytes: b,
            })
            .collect();
        let mut linker = crate::parallel::FORCED_WORKERS.with(|limit| {
            let saved = limit.replace(Some(workers));
            let linker = super::prepare_linker(
                &inputs,
                Options {
                    dylibs: vec![Dylib {
                        install_name: "/usr/lib/libSystem.B.dylib".into(),
                        exports: ["_puts"].into_iter().collect(),
                        weak_exports: Default::default(),
                    }],
                    ..Default::default()
                },
            );
            limit.set(saved);
            linker
        })?;
        linker.layout()?;
        linker.relocate_with_workers(workers)?;
        Ok(linker)
    }

    #[test]
    fn parallel_relocation_preserves_payloads_bindings_and_metadata() {
        let serial = relocation_fixture(1, false).unwrap();
        for workers in [2, 8] {
            let parallel = relocation_fixture(workers, false).unwrap();
            assert_eq!(serial.got, parallel.got);
            assert_eq!(serial.stubs, parallel.stubs);
            assert_eq!(serial.rebases, parallel.rebases);
            assert_eq!(serial.binds, parallel.binds);
            assert_eq!(serial.weak_binds, parallel.weak_binds);
            for (left, right) in serial.outputs.iter().zip(&parallel.outputs) {
                assert_eq!(
                    left.data, right.data,
                    "{} with {workers} workers",
                    left.name
                );
            }
            for (left, right) in serial.objects.iter().zip(&parallel.objects) {
                for (left, right) in left.sections.iter().zip(&right.sections) {
                    assert_eq!(left.data, right.data, "retained {} payload", left.name);
                }
            }
        }
    }

    #[test]
    fn parallel_relocation_reports_the_first_input_error() {
        let error = relocation_fixture(1, true)
            .err()
            .expect("invalid text pointers");
        assert!(error.contains("first.o"), "{error}");
        for workers in [2, 8] {
            let parallel = relocation_fixture(workers, true)
                .err()
                .expect("invalid text pointers");
            assert_eq!(error, parallel);
        }
    }
    fn native_chunk_fixture(workers: usize, invalid: bool) -> Result<Linker<'static>> {
        let mut source = ".subsections_via_symbols\n.globl _main\n_main:\n".to_owned();
        for _ in 0..4095 {
            source.push_str("bl _helper\n");
        }
        source.push_str("adrp x0,_data@PAGE\nadd x0,x0,_data@PAGEOFF\nbl _helper\nadrp x0,_data@PAGE\nadd x0,x0,_data@PAGEOFF\nret\n_dead:\nbl _missing\n_helper:\nret\n.data\n_data:\n.quad _main\n");
        let mut object = keel_asm::assemble(&source).unwrap().into_object().unwrap();
        if invalid {
            object.sections[0].data[..4].fill(0);
            let at = object.sections[0].fixups[4097].offset as usize;
            object.sections[0].data[at..at + 4].fill(0);
        }
        let object = super::read::Object::from_owned("chunk.o".into(), object)?;
        let mut linker = super::prepare_with_objects(
            &[],
            vec![object],
            Options {
                dead_strip: true,
                dylibs: vec![Dylib {
                    install_name: "/usr/lib/libSystem.B.dylib".into(),
                    exports: Default::default(),
                    weak_exports: Default::default(),
                }],
                ..Default::default()
            },
        )?;
        linker.layout()?;
        linker.relocate_with_workers(workers)?;
        Ok(linker)
    }
    #[test]
    fn native_chunks_preserve_pairs_and_compacted_atom_offsets() {
        let serial = native_chunk_fixture(1, false).unwrap();
        let parallel = native_chunk_fixture(4, false).unwrap();
        assert_eq!(serial.rebases, parallel.rebases);
        for (a, b) in serial.outputs.iter().zip(&parallel.outputs) {
            assert_eq!(a.data, b.data, "{}", a.name);
        }
        let serial = native_chunk_fixture(1, true).err().expect("invalid branch");
        let parallel = native_chunk_fixture(4, true).err().expect("invalid branch");
        assert!(serial.contains("BRANCH26"), "{serial}");
        assert_eq!(serial, parallel);
    }

    #[test]
    fn direct_contribution_retains_each_relocated_chunk() {
        let mut source = ".text\n.globl _main\n_main:\nret\n.data\n".to_owned();
        source.push_str(&".quad _main\n".repeat(4608));
        let object = keel_asm::assemble(&source).unwrap().into_object().unwrap();
        let object = Object::from_owned("chunks.o".into(), object).unwrap();
        let mut linker = prepare_with_objects(
            &[],
            vec![object],
            Options {
                dylibs: vec![Dylib {
                    install_name: "/usr/lib/libSystem.B.dylib".into(),
                    exports: Default::default(),
                    weak_exports: Default::default(),
                }],
                ..Options::default()
            },
        )
        .unwrap();
        linker.layout().unwrap();
        let main = linker
            .address(*linker.globals.get("_main").unwrap())
            .unwrap();
        let data = linker.objects[0]
            .sections
            .iter()
            .position(|section| section.name == "__data")
            .unwrap();
        let output = linker.objects[0].sections[data].output.unwrap();
        linker.outputs[output].direct_contributions = true;
        linker.relocate_with_workers(4).unwrap();
        assert!(linker.outputs[output].data.is_empty());
        assert_eq!(
            linker.objects[0].sections[data].data,
            main.to_le_bytes().repeat(4608)
        );
    }
}
