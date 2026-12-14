use super::*;
use read::{COMPACT_UNWIND_SIZE, Operation, Reader};
use write::u32le;

const REGULAR_ENTRIES: usize = 511;
const PAGE_SIZE: usize = 4096;
/// ld64's cap on the shared encoding table; compressed entries index it and
/// the page's own encodings with 8 bits.
const MAX_COMMON: usize = 127;

/// The size of regular pages for every range, which the serialized table
/// never exceeds: it falls back to that form when compression would not
/// pay for the shared encoding table.
fn bound(ranges: usize, personalities: usize, lsdas: usize) -> Result<usize> {
    let pages = ranges.div_ceil(REGULAR_ENTRIES);
    let size = [
        (1, 28),
        (personalities, 4),
        (pages + 1, 12),
        (lsdas, 8),
        (pages, 8),
        (ranges, 8),
    ]
    .into_iter()
    .try_fold(0usize, |size, (count, width)| {
        size.checked_add(count.checked_mul(width)?)
    })
    .ok_or("unwind size overflow")?;
    u32::try_from(size).map_err(|_| "unwind section exceeds 32-bit offsets")?;
    if size > 512 * 1024 * 1024 {
        return fail("unwind section exceeds 512 MiB");
    }
    Ok(size)
}

fn is_dwarf(encoding: u32) -> bool {
    encoding & 0x0f00_0000 == 0x0300_0000
}

enum Page {
    Regular(std::ops::Range<usize>),
    /// Page-local encodings and each entry's encoding index.
    Compressed(std::ops::Range<usize>, Vec<u32>, Vec<u8>),
}
impl Page {
    fn range(&self) -> std::ops::Range<usize> {
        match self {
            Page::Regular(r) | Page::Compressed(r, _, _) => r.clone(),
        }
    }
    fn size(&self) -> usize {
        match self {
            Page::Regular(r) => 8 + 8 * r.len(),
            Page::Compressed(r, encodings, _) => 12 + 4 * (r.len() + encodings.len()),
        }
    }
}

/// Merge adjacent ranges that unwind the same way, as ld64 does. DWARF
/// encodings name one FDE each, and LSDAs belong to one function.
fn fold(ranges: Vec<Entry>) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::with_capacity(ranges.len());
    for e in ranges {
        if let Some(last) = out.last_mut()
            && last.encoding == e.encoding
            && last.lsda == 0
            && e.lsda == 0
            && !is_dwarf(e.encoding)
        {
            last.end = e.end;
            continue;
        }
        out.push(e);
    }
    out
}

/// Encodings that two or more entries use, most used first, then in order of
/// first use.
fn common_encodings(entries: &[Entry]) -> Vec<u32> {
    let mut counts: Vec<(u32, usize)> = Vec::new();
    let mut seen = BTreeMap::new();
    for e in entries.iter().filter(|e| !is_dwarf(e.encoding)) {
        let at = *seen.entry(e.encoding).or_insert_with(|| {
            counts.push((e.encoding, 0));
            counts.len() - 1
        });
        counts[at].1 += 1;
    }
    counts.retain(|&(_, count)| count > 1);
    counts.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    counts.truncate(MAX_COMMON);
    counts.into_iter().map(|(encoding, _)| encoding).collect()
}

/// Fill pages front to back. A page is compressed when that holds more
/// entries than a regular page, or as many in no more bytes. A compressed
/// page is bounded by its size, 256 encoding indexes and 24-bit offsets.
fn paginate(entries: &[Entry], common: &[u32]) -> Vec<Page> {
    let common_index: BTreeMap<u32, u8> = (0u8..).zip(common).map(|(i, &e)| (e, i)).collect();
    let mut pages = Vec::new();
    let mut i = 0;
    while i < entries.len() {
        let first = entries[i].start;
        let mut local = Vec::new();
        let mut local_index = BTreeMap::new();
        let mut indexes = Vec::new();
        for e in &entries[i..] {
            if e.start - first >= 1 << 24 {
                break;
            }
            let known = if is_dwarf(e.encoding) {
                None
            } else {
                common_index
                    .get(&e.encoding)
                    .or_else(|| local_index.get(&e.encoding))
                    .copied()
            };
            let new = usize::from(known.is_none());
            if common.len() + local.len() + new > 256
                || 12 + 4 * (indexes.len() + 1 + local.len() + new) > PAGE_SIZE
            {
                break;
            }
            let index = known.unwrap_or_else(|| {
                let index = (common.len() + local.len()) as u8;
                local.push(e.encoding);
                if !is_dwarf(e.encoding) {
                    local_index.insert(e.encoding, index);
                }
                index
            });
            indexes.push(index);
        }
        let regular = (entries.len() - i).min(REGULAR_ENTRIES);
        let n = indexes.len();
        let page = if n > regular || n == regular && 12 + 4 * (n + local.len()) <= 8 + 8 * n {
            Page::Compressed(i..i + n, local, indexes)
        } else {
            Page::Regular(i..i + regular)
        };
        i = page.range().end;
        pages.push(page);
    }
    pages
}

/// The `__unwind_info` section for sorted, gap-filled ranges.
fn serialize(ranges: Vec<Entry>, personalities: &[u32]) -> Result<Vec<u8>> {
    let sentinel = ranges.last().map_or(0, |e| e.end);
    let entries = fold(ranges);
    let lsdas = entries.iter().filter(|e| e.lsda != 0).count();
    let mut common = common_encodings(&entries);
    let mut pages = paginate(&entries, &common);
    let regular: Vec<_> = (0..entries.len())
        .step_by(REGULAR_ENTRIES)
        .map(|i| Page::Regular(i..(i + REGULAR_ENTRIES).min(entries.len())))
        .collect();
    let pages_size = |pages: &[Page]| pages.iter().map(Page::size).sum::<usize>();
    if 4 * common.len() + pages_size(&pages) > pages_size(&regular) {
        common.clear();
        pages = regular;
    }
    let personality_off = 28 + 4 * common.len();
    let index_off = personality_off + 4 * personalities.len();
    let lsda_off = index_off + 12 * (pages.len() + 1);
    let pages_off = lsda_off + 8 * lsdas;
    let size = pages_off + pages.iter().map(Page::size).sum::<usize>();
    if size > bound(entries.len(), personalities.len(), lsdas)? {
        return fail("internal unwind table exceeds its bound");
    }
    let mut out = Vec::with_capacity(size);
    for n in [
        1,
        28,
        common.len(),
        personality_off,
        personalities.len(),
        index_off,
        pages.len() + 1,
    ] {
        u32le(&mut out, n as u32);
    }
    for &n in common.iter().chain(personalities) {
        u32le(&mut out, n);
    }
    let mut lsda_cursor = lsda_off;
    let mut page_cursor = pages_off;
    for page in &pages {
        let range = page.range();
        for n in [
            entries[range.start].start,
            page_cursor as u32,
            lsda_cursor as u32,
        ] {
            u32le(&mut out, n);
        }
        lsda_cursor += entries[range].iter().filter(|e| e.lsda != 0).count() * 8;
        page_cursor += page.size();
    }
    for n in [sentinel, 0, lsda_cursor as u32] {
        u32le(&mut out, n);
    }
    for e in entries.iter().filter(|e| e.lsda != 0) {
        u32le(&mut out, e.start);
        u32le(&mut out, e.lsda);
    }
    let u16le = |out: &mut Vec<u8>, n: usize| out.extend_from_slice(&(n as u16).to_le_bytes());
    for page in &pages {
        match page {
            Page::Regular(range) => {
                u32le(&mut out, 2);
                u16le(&mut out, 8);
                u16le(&mut out, range.len());
                for e in &entries[range.clone()] {
                    u32le(&mut out, e.start);
                    u32le(&mut out, e.encoding);
                }
            }
            Page::Compressed(range, local, indexes) => {
                u32le(&mut out, 3);
                u16le(&mut out, 12);
                u16le(&mut out, range.len());
                u16le(&mut out, 12 + 4 * range.len());
                u16le(&mut out, local.len());
                let first = entries[range.start].start;
                for (e, &index) in entries[range.clone()].iter().zip(indexes) {
                    u32le(&mut out, u32::from(index) << 24 | (e.start - first));
                }
                for &encoding in local {
                    u32le(&mut out, encoding);
                }
            }
        }
    }
    debug_assert_eq!(out.len(), size);
    Ok(out)
}
#[derive(Clone)]
struct Entry {
    start: u32,
    end: u32,
    encoding: u32,
    lsda: u32,
}
impl Entry {
    fn unencoded(start: u32, end: u32) -> Self {
        Self {
            start,
            end,
            encoding: 0,
            lsda: 0,
        }
    }
}

fn compact_records(data: &[u8]) -> Result<&[[u8; COMPACT_UNWIND_SIZE]]> {
    let (records, tail) = data.as_chunks();
    if !tail.is_empty() {
        return fail("compact unwind size is not a multiple of 32");
    }
    Ok(records)
}

fn dwarf_unwind_bytes(o: &read::Object<'_>) -> usize {
    o.sections
        .iter()
        .filter(|s| s.name == "__eh_frame")
        .map(|s| s.data.len())
        .sum()
}

impl Linker<'_> {
    // This bound includes all possible gaps and LSDAs. The personality count
    // depends only on symbol identities and stays fixed across layout passes.
    pub(crate) fn unwind_bound(&self) -> Result<(usize, usize)> {
        let mut records = 0usize;
        let mut personalities = BTreeSet::new();
        for (oi, o) in self.objects.iter().enumerate() {
            records = records
                .checked_add(o.unwind.len())
                .ok_or("unwind record count overflow")?;
            for si in o.unwind.iter().filter_map(|u| u.personality) {
                personalities.insert(self.got_key(oi, si)?);
            }
            for s in o.compact_unwind_sections() {
                records = records
                    .checked_add(compact_records(&s.data)?.len())
                    .ok_or("unwind record count overflow")?;
                for rel in s.compact_personalities().filter(|r| r.external) {
                    personalities.insert(self.got_key(oi, rel.symbol as usize)?);
                }
            }
        }
        let count = personalities.len();
        let ranges = records
            .checked_add(records.saturating_sub(1))
            .ok_or("unwind range count overflow")?;
        Ok((bound(ranges, count, records)?, count))
    }

    // Reuse a successful size calculation only for ordinary pointer records.
    // Lengths and encoding/LSDA flags cannot change in this subset, and the
    // personality keys are fixed. Only relocated function starts affect the
    // range/gap count. Input addends and section-relative bases remain fixed
    // while layout changes output addresses; compare every start's target.
    // Differences, instruction relocations and writes to other fields retain
    // the full relocation-based planner on every provisional layout.
    pub(crate) fn unwind_plan_key(&self) -> Option<Vec<u64>> {
        let mut starts = Vec::new();
        for (oi, o) in self.objects.iter().enumerate() {
            for u in &o.unwind {
                starts.push(self.native_unwind_start(oi, u).ok()?);
            }
            for s in o.compact_unwind_sections() {
                // UNSIGNED in a TLV descriptor can subtract a moving TLS
                // template base as well as adding the symbol target.
                if s.flags & 255 == 0x13 {
                    return None;
                }
                for r in s.relocations().iter() {
                    if r.operation == Operation::Difference
                        || r.kind != 0
                        || r.pc
                        || (r.width as usize) != 8
                        || !matches!((r.offset as usize) % COMPACT_UNWIND_SIZE, 0 | 16 | 24)
                    {
                        return None;
                    }
                    if (r.offset as usize).is_multiple_of(COMPACT_UNWIND_SIZE) {
                        starts.push(self.unwind_target(oi, &r).ok()?.1);
                    }
                }
            }
        }
        Some(starts)
    }

    // Preview compact unwind patches in input order with the final relocation
    // validator. No input or output state is changed by provisional layout.
    pub(crate) fn planned_unwind_size(&self, personalities: usize) -> Result<usize> {
        // Final encodings hold FDE offsets and GOT-based personality indexes
        // that layout has not fixed yet. The table's size depends only on
        // which encodings are equal, so stand-ins with the same equalities
        // give the same size: each DWARF entry is unique, and a personality is
        // its GOT key.
        let mut keys: Vec<String> = Vec::new();
        let mut dwarf = 0u32;
        let mut stand_in = |encoding: u32, personality: Option<String>| {
            if is_dwarf(encoding) {
                dwarf += 1;
                return 0x0300_0000 | (dwarf & 0xff_ffff);
            }
            let index = personality.map_or(0, |key| {
                let at = keys.iter().position(|k| *k == key).unwrap_or_else(|| {
                    keys.push(key);
                    keys.len() - 1
                });
                (at.min(2) + 1) as u32
            });
            encoding & !0x3000_0000 | index << 28
        };
        let parts = crate::parallel::map(
            (0..self.objects.len()).collect(),
            |&oi| {
                let object = &self.objects[oi];
                object.unwind.len()
                    + object
                        .compact_unwind_sections()
                        .map(|s| s.data.len() / COMPACT_UNWIND_SIZE)
                        .sum::<usize>()
            },
            2048,
            |oi| self.plan_object_unwind(oi),
        );
        let mut entries = Vec::new();
        for part in parts {
            entries.extend(part?.into_iter().map(|(mut entry, key)| {
                entry.encoding = stand_in(entry.encoding, key);
                entry
            }));
        }
        debug_assert!(keys.len() <= personalities);
        Ok(serialize(function_ranges(entries)?, &vec![0; personalities])?.len())
    }

    fn plan_object_unwind(&self, oi: usize) -> Result<Vec<(Entry, Option<String>)>> {
        let o = &self.objects[oi];
        let mut entries = Vec::new();
        for (si, s) in o.sections.iter().enumerate() {
            if !s.is_compact_unwind() {
                continue;
            }
            let data = self.preview_compact_unwind(oi, si)?;
            let mut keyed = BTreeMap::new();
            for rel in s.compact_personalities().filter(|r| r.external) {
                keyed
                    .entry(rel.offset as usize)
                    .or_insert(self.got_key(oi, rel.symbol as usize)?);
            }
            for (index, bytes) in compact_records(&data)?.iter().enumerate() {
                let r = Reader(bytes);
                let (start, end) = function_range(r.u64(0)?, r.u32(8)?, self.base())?;
                let encoding = r.u32(12)?;
                let key = keyed.get(&(index * COMPACT_UNWIND_SIZE + 16)).cloned();
                entries.push((
                    Entry {
                        start,
                        end,
                        encoding,
                        lsda: encoding >> 30 & 1,
                    },
                    key,
                ));
            }
        }
        for u in &o.unwind {
            let (start, end) =
                function_range(self.native_unwind_start(oi, u)?, u.length, self.base())?;
            let key = u.personality.map(|si| self.got_key(oi, si)).transpose()?;
            entries.push((
                Entry {
                    start,
                    end,
                    encoding: u.encoding,
                    lsda: u32::from(u.lsda.is_some()),
                },
                key,
            ));
        }
        Ok(entries)
    }

    pub(crate) fn unwind_workers(&self) -> usize {
        let bytes = self.objects.iter().map(dwarf_unwind_bytes).sum();
        crate::parallel::workers(bytes, 64 * 1024).min(self.objects.len())
    }

    pub(crate) fn unwind(&self, workers: usize) -> Result<Vec<u8>> {
        let fdes = self.unwind_fdes(workers)?;
        let (ranges, personalities) = self.unwind_entries(&fdes)?;
        serialize(ranges, &personalities)
    }

    // Decode independent object contributions before restoring input order.
    // A later FDE at the same function address wins, as in ordered map insertion.
    fn unwind_fdes(&self, workers: usize) -> Result<Vec<(u64, u32)>> {
        let parts = crate::parallel::map_with_workers(
            self.objects.iter().collect(),
            |o| dwarf_unwind_bytes(o),
            workers,
            |o| -> Result<Vec<(u64, u32)>> {
                let mut fdes = Vec::new();
                for s in &o.sections {
                    if s.name != "__eh_frame" || s.data.is_empty() {
                        continue;
                    }
                    let output = &self.outputs[s.output.ok_or("eh_frame discarded")?];
                    // Membership is by offset after filtering: an earlier foreign
                    // relocation at the same offset must not hide a native one.
                    let mut fde_starts: Vec<_> = s
                        .relocations()
                        .iter()
                        .filter(|rel| {
                            (rel.kind == 1 || rel.operation == Operation::Difference)
                                && (rel.width as usize) == 8
                        })
                        .map(|rel| rel.offset as usize)
                        .collect();
                    fde_starts.sort_unstable();
                    fde_starts.dedup();
                    const BAD_LENGTH: &str = "unsupported/malformed DWARF FDE length";
                    let mut at = 0;
                    let r = Reader(&s.data);
                    while at < s.data.len() {
                        let length = dwarf_length(&r, at, BAD_LENGTH)?;
                        if length == 0 {
                            at += 4;
                            continue;
                        }
                        if at + 4 + length > s.data.len() {
                            return fail(BAD_LENGTH);
                        }
                        let cie = r.u32(at + 4)?;
                        if cie != 0 {
                            // Keel emits explicit pointer differences with native
                            // width PC-relative FDE starts (DW_EH_PE_pcrel).
                            // Never silently copy implicit assembler FDE fixups.
                            if fde_starts.binary_search(&(at + 8)).is_err() {
                                return fail(format!(
                                    "{}: implicit/foreign eh_frame FDE fixups require the system linker",
                                    o.name
                                ));
                            }
                            validate_cie(&s.data, cie_offset(at, cie)?)?;
                            if length < 21 {
                                return fail("truncated native-width FDE");
                            }
                            let field = output.address + s.offset as u64 + at as u64 + 8;
                            let start = field.wrapping_add(r.u64(at + 8)?);
                            let offset = u32::try_from(
                                s.offset
                                    .checked_add(at)
                                    .ok_or("DWARF FDE offset overflow")?,
                            )
                            .map_err(|_| "DWARF unwind FDE offset exceeds 32 bits")?;
                            if offset >= 1 << 24 {
                                return fail("DWARF unwind FDE offset exceeds 24 bits");
                            }
                            fdes.push((start, offset));
                        }
                        at += 4 + length;
                    }
                }
                Ok(fdes)
            },
        );
        let mut fdes = Vec::new();
        for part in parts {
            fdes.extend(part?);
        }
        fdes.sort_by_key(|&(start, _)| start);
        fdes.dedup_by(|later, earlier| {
            if later.0 == earlier.0 {
                *earlier = *later;
                true
            } else {
                false
            }
        });
        Ok(fdes)
    }

    fn native_unwind_start(&self, oi: usize, u: &read::NativeUnwind) -> Result<u64> {
        let sym = &self.objects[oi].symbols[u.owner];
        self.symbol_address(oi, sym)
    }
    fn unwind_entries(&self, fdes: &[(u64, u32)]) -> Result<(Vec<Entry>, Vec<u32>)> {
        let mut personalities = Vec::new();
        let mut entries = Vec::new();
        for (oi, o) in self.objects.iter().enumerate() {
            for s in o.compact_unwind_sections() {
                let records = compact_records(&s.data)?;
                let mut personality_relocs = BTreeMap::new();
                for rel in s.compact_personalities() {
                    personality_relocs.entry(rel.offset as usize).or_insert(rel);
                }
                for (index, bytes) in records.iter().enumerate() {
                    let r = Reader(bytes);
                    let at = index * COMPACT_UNWIND_SIZE;
                    let personality = personality_relocs.get(&(at + 16));
                    let invalid_personality = personality.is_some_and(|r| {
                        r.operation == Operation::Difference
                            || !r.external
                            || r.kind != 0
                            || (r.width as usize) != 8
                    });
                    let raw = CompactEntry {
                        object: oi,
                        address: r.u64(0)?,
                        length: r.u32(8)?,
                        encoding: r.u32(12)?,
                        personality: personality.map(|r| r.symbol as usize),
                        invalid_personality,
                        lsda: r.u64(24)?,
                    };
                    entries.push(self.compact_entry(raw, fdes, &mut personalities)?);
                }
            }
            for u in &o.unwind {
                let lsda = if let Some(si) = u.lsda {
                    self.address(self.symbol_target(oi, si)?)?
                } else {
                    0
                };
                let raw = CompactEntry {
                    object: oi,
                    address: self.native_unwind_start(oi, u)?,
                    length: u.length,
                    encoding: u.encoding,
                    personality: u.personality,
                    invalid_personality: false,
                    lsda,
                };
                entries.push(self.compact_entry(raw, fdes, &mut personalities)?);
            }
        }
        Ok((function_ranges(entries)?, personalities))
    }
    fn compact_entry(
        &self,
        raw: CompactEntry,
        fdes: &[(u64, u32)],
        personalities: &mut Vec<u32>,
    ) -> Result<Entry> {
        let CompactEntry {
            object: oi,
            address,
            length,
            mut encoding,
            personality,
            invalid_personality,
            lsda,
        } = raw;
        let (start, end) = function_range(address, length, self.base())?;
        if encoding & 0x30000000 != 0 {
            return fail("input unwind encoding already has personality index");
        }
        if encoding & 0x0f000000 == 0x03000000 {
            encoding = (encoding & !0xffffff)
                | fdes
                    .binary_search_by_key(&address, |&(start, _)| start)
                    .map(|i| fdes[i].1)
                    .map_err(|_| "DWARF-mode compact unwind entry has no relocated FDE")?;
        } else if !matches!(encoding & 0x0f000000, 0 | 0x02000000 | 0x04000000) {
            return fail("unknown arm64 compact unwind mode");
        }
        if invalid_personality {
            return fail("unsupported compact personality relocation");
        }
        if let Some(si) = personality {
            let got = self.outputs[self.got_section].address
                + self.got[&self.got_key(oi, si)?] as u64 * 8;
            let offset = u32::try_from(got - self.base())
                .map_err(|_| "personality GOT offset exceeds 32 bits")?;
            let index = if let Some(i) = personalities.iter().position(|v| *v == offset) {
                i
            } else {
                personalities.push(offset);
                personalities.len() - 1
            };
            if index >= 3 {
                let object = &self.objects[oi];
                return fail(format!(
                    "{}: `{}` is a fourth compact unwind personality; an image holds three",
                    object.name, object.symbols[si].name
                ));
            }
            encoding |= ((index + 1) as u32) << 28;
        }
        if (lsda != 0) != (encoding & 0x40000000 != 0) {
            return fail("compact unwind LSDA flag/pointer mismatch");
        }
        let lsda = if lsda == 0 {
            0
        } else {
            u32::try_from(lsda.checked_sub(self.base()).ok_or("LSDA below image")?)
                .map_err(|_| "LSDA offset overflow")?
        };
        Ok(Entry {
            start,
            end,
            encoding,
            lsda,
        })
    }
}

struct CompactEntry {
    object: usize,
    address: u64,
    length: u32,
    encoding: u32,
    personality: Option<usize>,
    invalid_personality: bool,
    lsda: u64,
}

fn function_range(address: u64, length: u32, base: u64) -> Result<(u32, u32)> {
    let start = u32::try_from(
        address
            .checked_sub(base)
            .ok_or("unwind function below image")?,
    )
    .map_err(|_| "unwind address exceeds 32 bits")?;
    let end = start
        .checked_add(length)
        .ok_or("unwind function range overflow")?;
    Ok((start, end))
}

fn function_ranges(mut entries: Vec<Entry>) -> Result<Vec<Entry>> {
    entries.sort_by_key(|e| e.start);
    let mut ranges: Vec<Entry> = Vec::new();
    for e in entries {
        if let Some(prev) = ranges.last() {
            if e.start < prev.end {
                return fail("overlapping compact unwind functions");
            }
            if e.start > prev.end {
                ranges.push(Entry::unencoded(prev.end, e.start));
            }
        }
        ranges.push(e);
    }
    Ok(ranges)
}

pub(crate) fn dwarf_length(r: &Reader<'_>, at: usize, bad_length: &'static str) -> Result<usize> {
    let length = r.u32(at)? as usize;
    if matches!(length, 1..=3 | 0xffffffff) {
        return fail(bad_length);
    }
    Ok(length)
}

pub(crate) fn cie_offset(at: usize, id: u32) -> Result<usize> {
    (at + 4)
        .checked_sub(id as usize)
        .ok_or_else(|| "invalid FDE CIE pointer".into())
}

// Keel's supported CIE contract: version 1, AArch64 LR=30, code/data
// alignment 1/-8, native-width PC-relative FDE pointers. Personality uses an
// indirect PC-relative signed 32-bit GOT reference. Reject other encodings
// until they have their own relocation and runtime coverage.
pub(crate) fn validate_cie(bytes: &[u8], at: usize) -> Result<()> {
    let r = Reader(bytes);
    let len = r.u32(at)? as usize;
    if len < 9 || r.u32(at + 4)? != 0 {
        return fail("invalid FDE CIE");
    }
    let data = r.bytes(at + 8, len - 4)?;
    if data.first() != Some(&1) {
        return fail("only Keel's version-1 CIE contract is supported");
    }
    let nul = data[1..]
        .iter()
        .position(|b| *b == 0)
        .ok_or("unterminated CIE augmentation")?
        + 1;
    let aug = &data[1..nul];
    if aug.first() != Some(&b'z') {
        return fail("unsupported CIE augmentation");
    }
    let mut cursor = nul + 1;
    if data.get(cursor..cursor + 3) != Some(&[1, 0x78, 30][..]) {
        return fail("unsupported CIE alignment or return register");
    }
    cursor += 3;
    let augmentation_len = *data.get(cursor).ok_or("missing CIE augmentation size")? as usize;
    if augmentation_len >= 128 {
        return fail("extended CIE augmentation length unsupported");
    }
    cursor += 1;
    let end = cursor + augmentation_len;
    for &kind in &aug[1..] {
        let expected = match kind {
            b'P' => 0x9b,
            b'L' | b'R' => 0x10,
            _ => return fail("unsupported CIE augmentation field"),
        };
        if data.get(cursor) != Some(&expected) {
            return fail("unsupported CIE pointer encoding");
        }
        cursor += if kind == b'P' { 5 } else { 1 };
        if cursor > end {
            return fail("invalid CIE augmentation length");
        }
    }
    if !aug.contains(&b'R') || cursor != end || end > data.len() {
        return fail("invalid CIE augmentation layout");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personality_index_preserves_first_match_and_record_error_order() {
        let bytes = keel_asm::assemble_object(".text\n.globl _main\n_main:\nret\n.section __LD,__compact_unwind\n.quad _main\n.long 4\n.long 0x02001000\n.quad _p0\n.quad 0\n").unwrap();
        let mut l = prepare_linker(
            &[Input {
                name: "index.o",
                bytes: &bytes,
            }],
            Options {
                dylibs: vec![Dylib {
                    install_name: "/usr/lib/libSystem.B.dylib".into(),
                    exports: ["_p0"].into_iter().collect(),
                    weak_exports: Default::default(),
                }],
                ..Options::default()
            },
        )
        .unwrap();
        l.outputs[l.got_section].address = BASE + 0x1000;
        let si = l.objects[0]
            .sections
            .iter()
            .position(|s| s.name == "__compact_unwind")
            .unwrap();
        let s = &mut l.objects[0].sections[si];
        s.data.to_mut()[..8].copy_from_slice(&(BASE + 4).to_le_bytes());
        let valid = s
            .relocs
            .iter()
            .find(|r| (r.offset as usize) == 16)
            .unwrap()
            .clone();
        let mut invalid = valid.clone();
        invalid.width = 4;
        s.relocs = vec![valid.clone(), invalid];
        let expected = l.unwind_entries(&[]).unwrap();
        assert_eq!(expected.1, vec![0x1000]);
        l.objects[0].sections[si].relocs.reverse();
        assert_eq!(
            l.unwind_entries(&[]).err().unwrap(),
            "unsupported compact personality relocation"
        );
        l.objects[0].sections[si].data.to_mut()[12..16]
            .copy_from_slice(&0x05000000u32.to_le_bytes());
        assert_eq!(
            l.unwind_entries(&[]).err().unwrap(),
            "unknown arm64 compact unwind mode"
        );
        l.objects[0].sections[si].data.to_mut()[12..16]
            .copy_from_slice(&0x02001000u32.to_le_bytes());
        l.objects[0].sections[si].relocs = vec![valid];
        assert_eq!(l.unwind_entries(&[]).unwrap().1, expected.1);
    }

    #[test]
    fn fde_index_filters_before_matching_duplicate_offsets() {
        let bytes = keel_asm::assemble_object(
            ".text\n.globl _main\n_main:\n.cfi_startproc\n.cfi_def_cfa x28,16\nret\n.cfi_endproc\n",
        )
        .unwrap();
        let mut l = prepare_linker(
            &[Input {
                name: "fde.o",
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
        .unwrap();
        let si = l.objects[0]
            .sections
            .iter()
            .position(|s| s.name == "__eh_frame")
            .unwrap();
        let s = &mut l.objects[0].sections[si];
        let valid = s
            .relocs
            .iter()
            .find(|r| r.kind == 1 && (r.width as usize) == 8)
            .unwrap()
            .clone();
        let mut foreign = valid;
        foreign.kind = 0;
        s.relocs.insert(0, foreign.clone());
        // This fixture's compact record needs a relocated address, but the FDE
        // membership check runs first. Compare its later error with the oracle.
        let with_duplicate = l.unwind(1).err().unwrap();
        assert!(!with_duplicate.contains("implicit/foreign"));
        l.objects[0].sections[si].relocs.retain(|r| r.kind != 1);
        assert!(l.unwind(1).err().unwrap().contains("implicit/foreign"));
        foreign.kind = 1;
        foreign.width = 4;
        l.objects[0].sections[si].relocs.push(foreign);
        assert!(l.unwind(1).err().unwrap().contains("implicit/foreign"));
    }

    #[test]
    fn parallel_fde_index_preserves_duplicate_winners_and_first_error() {
        let sources = [
            ".globl _main\n_main:\n.cfi_startproc\n.cfi_def_cfa x28,16\nret\n.cfi_endproc\n",
            ".globl _helper\n_helper:\n.cfi_startproc\n.cfi_def_cfa x28,16\nret\n.cfi_endproc\n",
        ];
        let bytes: Vec<_> = sources
            .iter()
            .map(|s| keel_asm::assemble_object(s).unwrap())
            .collect();
        let inputs: Vec<_> = bytes
            .iter()
            .map(|bytes| Input {
                name: "fde.o",
                bytes,
            })
            .collect();
        let mut l = prepare_linker(
            &inputs,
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
        for output in &mut l.outputs {
            output.address = BASE + PAGE as u64;
        }
        let mut sections = Vec::new();
        for oi in 0..l.objects.len() {
            let si = l.objects[oi]
                .sections
                .iter()
                .position(|s| s.name == "__eh_frame")
                .unwrap();
            l.relocate_section(oi, si).unwrap();
            sections.push(si);
        }
        let distinct = l.unwind_fdes(1).unwrap();
        assert_eq!(distinct.len(), 2);
        for workers in [2, 8] {
            assert_eq!(l.unwind_fdes(workers).unwrap(), distinct);
        }
        // Both FDEs now describe the first function. Keep the later input's
        // offset even when decoding finishes in a different worker order.
        let second = &mut l.objects[1].sections[sections[1]];
        let at = second
            .relocs
            .iter()
            .find(|r| r.kind == 1 && r.width == 8)
            .unwrap()
            .offset as usize;
        let field = BASE + PAGE as u64 + second.offset as u64 + at as u64;
        second.data.to_mut()[at..at + 8]
            .copy_from_slice(&distinct[0].0.wrapping_sub(field).to_le_bytes());
        let expected = vec![(distinct[0].0, (second.offset + at - 8) as u32)];
        for workers in [1, 2, 8] {
            assert_eq!(l.unwind_fdes(workers).unwrap(), expected);
        }
        // The second input has an invalid CIE pointer, but the first input's
        // malformed length must win for every worker count.
        l.objects[1].sections[sections[1]].data.to_mut()[at - 4..at]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        l.objects[0].sections[sections[0]].data.to_mut()[..4]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        for workers in [1, 2, 8] {
            assert_eq!(
                l.unwind_fdes(workers).unwrap_err(),
                "unsupported/malformed DWARF FDE length"
            );
        }
    }

    #[test]
    fn plan_key_tracks_function_targets_but_not_lsda_addresses() {
        let bytes = keel_asm::assemble_object(".text\n.globl _main\n_main:\nret\n.data\n_lsda:\n.quad 0\n.section __LD,__compact_unwind\n.quad _main\n.long 4\n.long 0x42001000\n.quad _p0\n.quad _lsda\n").unwrap();
        let mut l = prepare_linker(
            &[Input {
                name: "key.o",
                bytes: &bytes,
            }],
            Options {
                dylibs: vec![Dylib {
                    install_name: "/usr/lib/libSystem.B.dylib".into(),
                    exports: ["_p0"].into_iter().collect(),
                    weak_exports: Default::default(),
                }],
                ..Options::default()
            },
        )
        .unwrap();
        let key = l.unwind_plan_key().unwrap();
        assert_eq!(key.len(), 1);
        let data = l.outputs.iter().position(|s| s.name == "__data").unwrap();
        l.outputs[data].address += PAGE as u64;
        l.outputs[l.got_section].address += PAGE as u64;
        assert_eq!(l.unwind_plan_key().unwrap(), key);
        let text = l.outputs.iter().position(|s| s.name == "__text").unwrap();
        l.outputs[text].address += PAGE as u64;
        assert_ne!(l.unwind_plan_key().unwrap(), key);

        let metadata = l.objects[0]
            .sections
            .iter()
            .position(|s| s.name == "__compact_unwind")
            .unwrap();
        let original = l.objects[0].sections[metadata].relocs[0].clone();
        // Encoding/length writes, differences and instruction fixups must use
        // the complete planner even when all function target addresses match.
        for (offset, kind, width, pc) in [
            (8, 0, 8, false),
            (12, 0, 8, false),
            (0, 1, 8, false),
            (0, 0, 4, false),
            (0, 0, 8, true),
        ] {
            let r = &mut l.objects[0].sections[metadata].relocs[0];
            *r = original.clone();
            r.offset = offset;
            r.kind = kind;
            r.width = width;
            r.pc = pc;
            assert!(l.unwind_plan_key().is_none());
        }
    }

    #[test]
    fn size_and_function_range_overflows_are_errors() {
        assert!(bound(usize::MAX, 0, 0).is_err());
        assert!(bound(0, usize::MAX, 0).is_err());
        assert!(bound(0, 0, usize::MAX).is_err());
        assert!(bound(1 << 29, 0, 0).is_err());
        assert!(function_range(BASE - 1, 0, BASE).is_err());
        assert!(function_range(BASE + u32::MAX as u64, 1, BASE).is_err());
    }

    fn entry(start: u32, encoding: u32, lsda: u32) -> Entry {
        Entry {
            start,
            end: start + 4,
            encoding,
            lsda,
        }
    }
    /// Contiguous 4-byte functions with the given encodings.
    fn entries(encodings: impl IntoIterator<Item = u32>) -> Vec<Entry> {
        (0u32..)
            .zip(encodings)
            .map(|(i, e)| entry(i * 4, e, 0))
            .collect()
    }
    /// Each page's kind and its decoded (start, encoding) entries.
    fn decode(b: &[u8]) -> Vec<(u32, Vec<(u32, u32)>)> {
        let word = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let half = |at: usize| u16::from_le_bytes(b[at..at + 2].try_into().unwrap()) as usize;
        let common: Vec<u32> = (0..word(8) as usize).map(|i| word(28 + 4 * i)).collect();
        let index = word(20) as usize;
        (0..word(24) as usize - 1)
            .map(|i| {
                let page = word(index + 12 * i + 4) as usize;
                let first = word(index + 12 * i);
                let kind = word(page);
                let (entries, count) = (page + half(page + 4), half(page + 6));
                let decoded = (0..count)
                    .map(|j| {
                        if kind == 2 {
                            return (word(entries + 8 * j), word(entries + 8 * j + 4));
                        }
                        let e = word(entries + 4 * j);
                        let k = (e >> 24) as usize;
                        let encoding = common.get(k).copied().unwrap_or_else(|| {
                            word(page + half(page + 8) + 4 * (k - common.len()))
                        });
                        (first + (e & 0xff_ffff), encoding)
                    })
                    .collect();
                (kind, decoded)
            })
            .collect()
    }

    #[test]
    fn adjacent_equal_encodings_fold_and_repeated_ones_are_common() {
        let mut ranges = entries([0x0400_0000, 0x0400_0000, 0x0200_0000, 0x0300_0010]);
        ranges.extend([entry(16, 0x0300_0020, 0), entry(20, 0x0200_0000, 0)]);
        ranges.extend([entry(24, 0x4200_0000, 8), entry(28, 0x4200_0000, 16)]);
        ranges.push(entry(32, 0x0200_1000, 0));
        let b = serialize(ranges, &[]).unwrap();
        // Ties keep first-use order. LSDA entries never fold, so theirs repeats.
        let common: Vec<_> = b[28..36]
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!((b[8], common), (2, vec![0x0200_0000, 0x4200_0000]));
        assert_eq!(
            decode(&b),
            [(
                3,
                vec![
                    (0, 0x0400_0000),
                    (8, 0x0200_0000),
                    (12, 0x0300_0010),
                    (16, 0x0300_0020),
                    (20, 0x0200_0000),
                    (24, 0x4200_0000),
                    (28, 0x4200_0000),
                    (32, 0x0200_1000),
                ]
            )]
        );
        // The sentinel ends the last function, folded or not.
        let sentinel = u32::from_le_bytes(b[48..52].try_into().unwrap());
        assert_eq!(sentinel, 36);
    }

    #[test]
    fn pages_pick_the_kind_that_holds_more_entries() {
        // Unique DWARF encodings fill a compressed page's 256 indexes, so a
        // regular page holds more; the last 89 cost fewer bytes regular too.
        let dwarf = serialize(entries((0..600).map(|i| 0x0300_0000 | i)), &[]).unwrap();
        let pages = decode(&dwarf);
        assert_eq!(
            pages.iter().map(|p| (p.0, p.1.len())).collect::<Vec<_>>(),
            [(2, 511), (2, 89)]
        );
        assert_eq!(dwarf.len(), bound(600, 0, 0).unwrap());
        // Alternating common encodings fit 1021 entries in one compressed page.
        let alternating = (0..1500).map(|i| 0x0200_0000 | (i % 2) << 12);
        let b = serialize(entries(alternating), &[]).unwrap();
        let pages = decode(&b);
        assert_eq!(
            pages.iter().map(|p| (p.0, p.1.len())).collect::<Vec<_>>(),
            [(3, 1021), (3, 479)]
        );
        assert!(b.len() < bound(1500, 0, 0).unwrap());
        // A compressed page's entry offsets are 24 bits.
        let far = vec![entry(0, 0x0200_0000, 0), entry(1 << 24, 0x0400_0000, 0)];
        let pages = decode(&serialize(far, &[]).unwrap());
        assert_eq!(pages, [(2, vec![(0, 0x0200_0000), (1 << 24, 0x0400_0000)])]);
    }
}
