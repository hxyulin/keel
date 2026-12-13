//! dyld chained fixups (`LC_DYLD_CHAINED_FIXUPS`), as declared in dyld's
//! `mach-o/fixup-chains.h`. Each pointer that dyld must fix holds a 64-bit
//! record in place: a rebase target or an import index, plus the distance to
//! the next record on its page. The linkedit table lists where each page's
//! chain starts and the imports that binds name.
use crate::{Result, fail};

/// `DYLD_CHAINED_PTR_64_OFFSET`: rebase targets are offsets from the image
/// base. ld64 writes this format for arm64 macOS 12 and later.
const POINTER_FORMAT: u16 = 6;
const PAGE: u64 = 0x4000;
/// Records chain in 4-byte steps, with 12 bits for the step count.
const STRIDE: u64 = 4;
/// `page_start` value for a page without fixups.
const NO_START: u16 = 0xffff;
/// Rebase targets have 36 bits.
const TARGET_LIMIT: u64 = 1 << 36;
/// A rebase record keeps the pointer's top byte in `high8`, bits 36-43,
/// which dyld puts back above the rebased address. On arm64 Apple, clang
/// sets the top bit of a type-info name pointer to mark a non-unique name.
const HIGH8_SHIFT: u32 = 56;

pub(crate) enum Fixup<'a> {
    /// The pointer currently holds this absolute address.
    Rebase(u64),
    Bind(Import<'a>),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Import<'a> {
    pub name: &'a str,
    /// A dylib ordinal, or a negative special ordinal: -2 for flat lookup
    /// and -3 for weak-definition coalescing.
    pub ordinal: i32,
    pub weak: bool,
    pub addend: i64,
}

pub(crate) struct Chains {
    /// The `LC_DYLD_CHAINED_FIXUPS` payload.
    pub table: Vec<u8>,
    /// Each fixup address with the record to store there.
    pub records: Vec<(u64, u64)>,
}

/// Encodes `fixups`, sorted by address, for an image based at `base` with
/// `segments` given as (address, VM size) in load-command order. Returns
/// `None` when a fixup is not 4-byte aligned, which chains cannot express.
pub(crate) fn encode<'a>(
    fixups: &[(u64, Fixup<'a>)],
    segments: &[(u64, u64)],
    base: u64,
) -> Result<Option<Chains>> {
    if fixups.iter().any(|(address, _)| address % STRIDE != 0) {
        return Ok(None);
    }
    // Bind records carry an 8-bit addend. Larger or negative addends move
    // into 64-bit import entries, one per distinct (import, addend).
    let inline = fixups.iter().all(|(_, fixup)| match fixup {
        Fixup::Bind(import) => (0..256).contains(&import.addend),
        Fixup::Rebase(_) => true,
    });
    let key = |import: &Import<'a>| -> (Import<'a>, i64) {
        if inline {
            (
                Import {
                    addend: 0,
                    ..*import
                },
                import.addend,
            )
        } else {
            (*import, 0)
        }
    };
    let mut imports: Vec<Import<'a>> = Vec::new();
    let mut index = std::collections::BTreeMap::new();
    for (_, fixup) in fixups {
        if let Fixup::Bind(import) = fixup {
            let (entry, _) = key(import);
            index.entry(entry).or_insert_with(|| {
                imports.push(entry);
                imports.len() - 1
            });
        }
    }
    if imports.len() >= 1 << 24 {
        return fail("too many chained-fixup imports");
    }
    let mut records = Vec::with_capacity(fixups.len());
    for (i, (address, fixup)) in fixups.iter().enumerate() {
        let next = match fixups.get(i + 1) {
            Some(&(following, _)) if following / PAGE == address / PAGE => {
                (following - address) / STRIDE
            }
            _ => 0,
        };
        let record = match fixup {
            Fixup::Rebase(target) => {
                let high8 = target >> HIGH8_SHIFT;
                let offset = (target & ((1 << HIGH8_SHIFT) - 1))
                    .checked_sub(base)
                    .filter(|&offset| offset < TARGET_LIMIT)
                    .ok_or_else(|| format!("pointer at {address:#x} targets outside the image"))?;
                offset | high8 << 36
            }
            Fixup::Bind(import) => {
                let (entry, addend) = key(import);
                index[&entry] as u64 | (addend as u64) << 24 | 1 << 63
            }
        };
        records.push((*address, record | next << 51));
    }

    let mut table = vec![0; 32];
    let starts = table.len();
    put32(&mut table, 0, 0); // fixups_version
    put32(&mut table, 4, starts as u32);
    // dyld_chained_starts_in_image: a count, then one offset per segment.
    let image = table.len();
    table.extend_from_slice(&(segments.len() as u32).to_le_bytes());
    table.resize(image + 4 + 4 * segments.len(), 0);
    let mut remaining = fixups;
    for (i, &(address, size)) in segments.iter().enumerate() {
        let end = address + size;
        let count = remaining.partition_point(|(at, _)| *at < end);
        let (here, rest) = remaining.split_at(count);
        remaining = rest;
        if here.is_empty() {
            continue;
        }
        if here[0].0 < address {
            return fail("chained fixup outside every segment");
        }
        table.resize(table.len().next_multiple_of(8), 0);
        let at = table.len();
        put32(&mut table, image + 4 + 4 * i, (at - image) as u32);
        // End the page list at the last page with a fixup, as ld64 does.
        // Listing the zero-fill pages after it, even as NO_START, left a
        // nonzero word in a SQLite `__bss` page before `main`.
        let pages = ((here[here.len() - 1].0 - address) / PAGE + 1) as usize;
        if pages > u16::MAX as usize {
            return fail("segment has too many pages for chained fixups");
        }
        let mut page_starts = vec![NO_START; pages];
        for (fixup, _) in here.iter().rev() {
            let offset = fixup - address;
            page_starts[(offset / PAGE) as usize] = (offset % PAGE) as u16;
        }
        // dyld_chained_starts_in_segment
        table.extend_from_slice(&((22 + 2 * pages) as u32).to_le_bytes());
        table.extend_from_slice(&(PAGE as u16).to_le_bytes());
        table.extend_from_slice(&POINTER_FORMAT.to_le_bytes());
        table.extend_from_slice(&(address - base).to_le_bytes());
        table.extend_from_slice(&0u32.to_le_bytes()); // max_valid_pointer
        table.extend_from_slice(&(pages as u16).to_le_bytes());
        for start in page_starts {
            table.extend_from_slice(&start.to_le_bytes());
        }
    }
    if !remaining.is_empty() {
        return fail("chained fixup outside every segment");
    }
    table.resize(table.len().next_multiple_of(8), 0);
    let imports_offset = table.len();
    let mut names = Vec::new();
    for import in &imports {
        let name = names.len();
        names.extend_from_slice(import.name.as_bytes());
        names.push(0);
        if inline {
            // DYLD_CHAINED_IMPORT: lib_ordinal:8, weak_import:1, name_offset:23
            if name >= 1 << 23 {
                return fail("chained-fixup symbol names exceed 8 MiB");
            }
            let ordinal = import.ordinal as i8 as u8 as u32;
            let entry = ordinal | u32::from(import.weak) << 8 | (name as u32) << 9;
            table.extend_from_slice(&entry.to_le_bytes());
        } else {
            // DYLD_CHAINED_IMPORT_ADDEND64: lib_ordinal:16, weak_import:1,
            // reserved:15, name_offset:32, then the addend.
            let ordinal = import.ordinal as i16 as u16 as u64;
            let entry = ordinal | u64::from(import.weak) << 16 | (name as u64) << 32;
            table.extend_from_slice(&entry.to_le_bytes());
            table.extend_from_slice(&import.addend.to_le_bytes());
        }
    }
    let symbols_offset = table.len();
    table.extend_from_slice(&names);
    put32(&mut table, 8, imports_offset as u32);
    put32(&mut table, 12, symbols_offset as u32);
    put32(&mut table, 16, imports.len() as u32);
    put32(&mut table, 20, if inline { 1 } else { 3 });
    put32(&mut table, 24, 0); // uncompressed symbol names
    Ok(Some(Chains { table, records }))
}

fn put32(table: &mut [u8], at: usize, value: u32) {
    table[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn import(name: &str, addend: i64) -> Fixup<'_> {
        Fixup::Bind(Import {
            name,
            ordinal: 1,
            weak: false,
            addend,
        })
    }

    #[test]
    fn chains_link_records_within_pages() {
        let base = 0x1_0000_0000;
        let data = base + 0x8000;
        let fixups = [
            (data, Fixup::Rebase(base + 0x4abc)),
            (data + 8, Fixup::Rebase((base + 0x10) | (1 << 63))),
            (data + 16, import("_puts", 8)),
            (data + 0x4000, import("_puts", 0)),
        ];
        // The data segment's VM size reaches two zero-fill pages past the
        // last fixup; the page list stops before them.
        let segments = [(base, 0x8000), (data, 0x10000)];
        let chains = encode(&fixups, &segments, base).unwrap().unwrap();
        assert_eq!(
            chains.records,
            [
                (data, 0x4abc | 2 << 51),
                (data + 8, 0x10 | 0x80 << 36 | 2 << 51),
                (data + 16, 1 << 63 | 8 << 24),
                (data + 0x4000, 1 << 63),
            ]
        );
        let t = &chains.table;
        let u32at = |at: usize| u32::from_le_bytes(t[at..at + 4].try_into().unwrap());
        assert_eq!(u32at(16), 1, "one import shared by both addends");
        assert_eq!(u32at(20), 1, "DYLD_CHAINED_IMPORT");
        let image = u32at(4) as usize;
        assert_eq!(u32at(image), 2);
        assert_eq!(u32at(image + 4), 0, "no fixups in the first segment");
        let segment = image + u32at(image + 8) as usize;
        assert_eq!(u32at(segment), 22 + 4);
        assert_eq!(&t[segment + 20..segment + 26], [2, 0, 0, 0, 0, 0]);
        let symbols = u32at(12) as usize;
        assert_eq!(&t[symbols..], b"_puts\0");
    }

    #[test]
    fn large_addends_use_import_entries_and_misalignment_declines() {
        let base = 0;
        let fixups = [
            (0x4000, import("_table", 4096)),
            (0x4008, import("_table", -8)),
        ];
        let chains = encode(&fixups, &[(0, 0x8000)], base).unwrap().unwrap();
        let t = &chains.table;
        let u32at = |at: usize| u32::from_le_bytes(t[at..at + 4].try_into().unwrap());
        assert_eq!((u32at(16), u32at(20)), (2, 3));
        assert_eq!(chains.records[1].1, 1 << 63 | 1);
        assert!(
            encode(&[(0x4002, Fixup::Rebase(0))], &[(0, 0x8000)], 0)
                .unwrap()
                .is_none()
        );
        assert!(encode(&[(0x4000, Fixup::Rebase(1 << 40))], &[(0, 0x8000)], 0).is_err());
    }
}
