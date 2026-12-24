//! DWARF and other nonallocated sections in the output.
//!
//! Each `.debug_*` output section is the concatenation, in input order, of the
//! input sections of that name, the way GNU ld and LLD combine them. Offsets
//! between debug sections are section-symbol relocations, so concatenation
//! keeps every unit self-consistent. Equal strings in `SHF_MERGE |
//! SHF_STRINGS` sections such as `.debug_str` are stored once. Debug
//! relocations neither extract archive members nor keep sections alive; a
//! field whose target was discarded holds a tombstone instead of an address.
//! Compressed inputs are inflated first, and the output is uncompressed.
use super::{Reloc, Unit, string};
use crate::Result;
use std::borrow::Cow;
use std::collections::HashMap;

/// One input section, kept until the output is written.
pub(super) struct Input<'a> {
    /// The section index in its input object.
    pub section: usize,
    pub name: &'a str,
    /// `SHF_MERGE | SHF_STRINGS`, the only flags an output keeps.
    pub flags: u64,
    pub entsize: u64,
    pub align: u64,
    /// The contents, or a zlib stream until [`inflate`] when `compressed`.
    pub data: Cow<'a, [u8]>,
    pub compressed: bool,
    /// The size of the uncompressed contents.
    pub size: u64,
    /// Relocations, whose `section` field is unused.
    pub relocs: Vec<Reloc>,
}

impl Input<'_> {
    /// Whether `--strip-debug` removes the section.
    pub fn debug_info(&self) -> bool {
        self.name.starts_with(".debug")
    }
}

/// The zlib stream, uncompressed size and alignment of a section with
/// `SHF_COMPRESSED`.
pub(super) fn compression(data: &[u8]) -> std::result::Result<(&[u8], u64, u64), String> {
    let (header, stream) = data
        .split_at_checked(24)
        .ok_or("has no compression header")?;
    let word = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap());
    match word(0) as u32 {
        object::elf::ELFCOMPRESS_ZLIB => {}
        object::elf::ELFCOMPRESS_ZSTD => return Err("is compressed with zstd, not zlib".into()),
        kind => return Err(format!("has unknown compression type {kind}")),
    }
    // Deflate shrinks data at most 1032 times, so a larger size is wrong and
    // must not be allocated.
    if word(8) > stream.len() as u64 * 1032 {
        return Err("has an invalid uncompressed size".into());
    }
    Ok((stream, word(8), word(16)))
}

/// Replace compressed contents. Like any other debug section that cannot be
/// kept, one that does not inflate drops its unit's debug sections with a
/// warning.
pub(super) fn inflate(units: &mut [Unit], warnings: &mut Vec<String>) {
    const BYTES_PER_WORKER: usize = 1 << 20;
    let units = units
        .iter_mut()
        .filter(|unit| unit.debug.iter().any(|d| d.compressed));
    let failures = super::parallel_map(
        units.collect(),
        |unit| unit.debug.iter().map(|d| d.data.len()).sum(),
        BYTES_PER_WORKER,
        |unit| {
            for input in unit.debug.iter_mut().filter(|input| input.compressed) {
                let mut contents = vec![0; input.size as usize];
                let stream = std::iter::once(&*input.data);
                let size = miniz_oxide::inflate::decompress_slice_iter_to_slice(
                    &mut contents,
                    stream,
                    true,
                    false,
                );
                if size != Ok(contents.len()) {
                    let name = input.name;
                    unit.debug.retain(|input| !input.debug_info());
                    return Some(format!(
                        "{}: omitted debug sections: {name} has invalid compressed contents",
                        unit.name
                    ));
                }
                input.data = contents.into();
                input.compressed = false;
            }
            None
        },
    );
    warnings.extend(failures.into_iter().flatten());
}

/// Whether a debug section relocation of `kind` can be applied.
pub(super) fn supported(kind: u32, arm: bool) -> bool {
    use object::elf::*;
    if arm {
        matches!(kind, R_AARCH64_ABS64 | R_AARCH64_ABS32)
    } else {
        matches!(
            kind,
            R_X86_64_64 | R_X86_64_32 | R_X86_64_32S | R_X86_64_DTPOFF64 | R_X86_64_DTPOFF32
        )
    }
}

fn width(kind: u32) -> usize {
    use object::elf::*;
    match kind {
        R_X86_64_64 | R_X86_64_DTPOFF64 | R_AARCH64_ABS64 => 8,
        _ => 4,
    }
}

struct Output<'a> {
    name: String,
    flags: u64,
    entsize: u64,
    align: u64,
    size: u64,
    /// The pooled contents of a string output.
    strings: Option<Pool<'a>>,
}

/// Each distinct string stored once, with its offset in `bytes`.
#[derive(Default)]
struct Pool<'a> {
    bytes: Vec<u8>,
    seen: HashMap<&'a [u8], u64>,
}

/// Where an input debug section's bytes went.
enum Placement {
    /// Copied whole at this output offset.
    Copied(u64),
    /// Split into strings: `(input offset, output offset)` of each, by input offset.
    Strings(Vec<(u64, u64)>),
}

/// Where each input debug section goes.
pub(super) struct Layout<'a> {
    outputs: Vec<Output<'a>>,
    /// `(output, placement)` of each unit's debug inputs, in `Unit::debug` order.
    placement: Vec<Vec<(usize, Placement)>>,
}

const STRINGS: u64 = (object::elf::SHF_MERGE | object::elf::SHF_STRINGS) as u64;

/// Whether an input can be split into strings: NUL-terminated single-byte
/// strings with no relocations inside them.
fn splittable(input: &Input) -> bool {
    input.flags == STRINGS
        && input.entsize == 1
        && input.relocs.is_empty()
        && input.data.last().is_none_or(|&b| b == 0)
}

impl<'a> Layout<'a> {
    pub fn new(units: &'a [Unit<'_>]) -> Self {
        let mut outputs: Vec<Output> = Vec::new();
        let mut assigned = Vec::with_capacity(units.len());
        for unit in units {
            let mut indices = Vec::with_capacity(unit.debug.len());
            for input in &unit.debug {
                let index = match outputs.iter().position(|o| o.name == input.name) {
                    Some(index) => index,
                    None => {
                        outputs.push(Output {
                            name: input.name.to_owned(),
                            flags: input.flags,
                            entsize: input.entsize,
                            align: 1,
                            size: 0,
                            strings: Some(Default::default()),
                        });
                        outputs.len() - 1
                    }
                };
                let output = &mut outputs[index];
                if (output.flags, output.entsize) != (input.flags, input.entsize) {
                    (output.flags, output.entsize) = (0, 0);
                }
                if !splittable(input) {
                    output.strings = None;
                }
                output.align = output.align.max(input.align);
                indices.push(index);
            }
            assigned.push(indices);
        }
        let mut placement = Vec::with_capacity(units.len());
        for (unit, indices) in units.iter().zip(assigned) {
            let mut placed = Vec::with_capacity(indices.len());
            for (input, index) in unit.debug.iter().zip(indices) {
                let output = &mut outputs[index];
                let Some(Pool { bytes: pool, seen }) = &mut output.strings else {
                    let offset = output.size.next_multiple_of(input.align);
                    output.size = offset + input.size;
                    placed.push((index, Placement::Copied(offset)));
                    continue;
                };
                let mut starts = Vec::new();
                let mut start = 0;
                for string in input.data.split_inclusive(|&b| b == 0) {
                    let at = *seen.entry(string).or_insert_with(|| {
                        pool.extend_from_slice(string);
                        (pool.len() - string.len()) as u64
                    });
                    starts.push((start, at));
                    start += string.len() as u64;
                }
                output.size = pool.len() as u64;
                placed.push((index, Placement::Strings(starts)));
            }
            placement.push(placed);
        }
        Self { outputs, placement }
    }

    /// The output offset of `offset` in input section `section` of unit `ui`,
    /// when that is a debug section.
    pub fn offset(&self, units: &[Unit], ui: usize, section: usize, offset: u64) -> Option<u64> {
        let at = units[ui].debug.iter().position(|d| d.section == section)?;
        Some(match &self.placement[ui][at].1 {
            Placement::Copied(start) => start + offset,
            Placement::Strings(starts) => {
                let i = starts
                    .partition_point(|&(start, _)| start <= offset)
                    .checked_sub(1)?;
                let (start, output) = starts[i];
                output + offset - start
            }
        })
    }

    /// `(output offset, input, unit name)` of the inputs copied whole into
    /// output section `name`.
    pub fn inputs<'b>(
        &'b self,
        units: &'b [Unit<'_>],
        name: &'b str,
    ) -> impl Iterator<Item = (u64, &'b Input<'b>, &'b str)> {
        units
            .iter()
            .zip(&self.placement)
            .flat_map(move |(unit, placement)| {
                let inputs = unit.debug.iter().zip(placement);
                inputs.filter_map(move |(input, (_, placement))| match placement {
                    Placement::Copied(offset) if input.name == name => {
                        Some((*offset, input, unit.name.as_str()))
                    }
                    _ => None,
                })
            })
    }

    /// Append the debug sections and their headers. `address` gives the value
    /// of symbol `si` of unit `ui` plus an addend, or `None` when its
    /// definition was discarded.
    pub fn emit(
        &self,
        units: &[Unit],
        bytes: &mut Vec<u8>,
        headers: &mut Vec<[u8; 64]>,
        names: &mut Vec<u8>,
        address: impl Fn(usize, usize, i64) -> Option<u64>,
    ) -> Result<()> {
        let mut starts = Vec::with_capacity(self.outputs.len());
        for output in &self.outputs {
            let start = super::align(bytes.len() as u64, output.align)? as usize;
            bytes.resize(start, 0);
            match &output.strings {
                Some(pool) => bytes.extend_from_slice(&pool.bytes),
                None => bytes.resize(start + output.size as usize, 0),
            }
            starts.push(start);
            headers.push(super::shdr(
                string(names, &output.name),
                object::elf::SHT_PROGBITS,
                output.flags,
                0,
                start as u64,
                output.size,
                0,
                0,
                output.align,
                output.entsize,
            ));
        }
        for (ui, unit) in units.iter().enumerate() {
            for (input, (output, placement)) in unit.debug.iter().zip(&self.placement[ui]) {
                if let Placement::Copied(offset) = placement {
                    let at = starts[*output] + *offset as usize;
                    bytes[at..at + input.data.len()].copy_from_slice(&input.data);
                }
            }
            let relocs = unit.debug.iter().enumerate();
            for (di, r) in relocs.flat_map(|(di, d)| d.relocs.iter().map(move |r| (di, r))) {
                // Only copied inputs have relocations.
                let (output, Placement::Copied(offset)) = &self.placement[ui][di] else {
                    unreachable!()
                };
                let name = &self.outputs[*output].name;
                let at = starts[*output] + (offset + r.offset) as usize;
                // Zero ends a pre-DWARF 5 range or location list, so those
                // sections mark discarded code with 1, as GNU ld does.
                let tombstone = u64::from(matches!(name.as_str(), ".debug_ranges" | ".debug_loc"));
                let value = address(ui, r.symbol, r.addend).unwrap_or(tombstone);
                let field = &mut bytes[at..at + width(r.kind)];
                if field.len() == 8 {
                    field.copy_from_slice(&value.to_le_bytes());
                    continue;
                }
                use object::elf::*;
                let narrow = match r.kind {
                    R_X86_64_32S | R_X86_64_DTPOFF32 => {
                        i32::try_from(value as i64).ok().map(|v| v as u32)
                    }
                    _ => u32::try_from(value).ok(),
                };
                let narrow = narrow.ok_or_else(|| {
                    format!(
                        "{}: relocation {} in {name} overflows its 4-byte field",
                        unit.name, r.kind
                    )
                })?;
                field.copy_from_slice(&narrow.to_le_bytes());
            }
        }
        Ok(())
    }
}
