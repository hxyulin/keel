//! Worker collection and ordered assembly of typed x86-64 chunks.
use super::symbolic;
use crate::Error;
use crate::elf::{Entry, Expr, Items, Names, ProgramAssembler, SymId, index32, line32};
use keel_asm_ir::{Item, Program, x86::Features};
use std::{fmt, mem};

/// Encoded instructions and layout records for one chunk of typed assembly.
pub struct EncodedChunk {
    features: Features,
    lines: usize,
    entries: Vec<Entry>,
    encoded: Vec<u8>,
    symbolic: symbolic::Cache,
    sizes: Vec<(SymId, Expr)>,
    items: Vec<Item>,
    names: Names,
    unsupported: Option<Error>,
}

impl fmt::Debug for EncodedChunk {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("EncodedChunk")
            .field("lines", &self.lines)
            .field("entries", &self.entries.len())
            .field("encoded_bytes", &self.encoded.len())
            .finish_non_exhaustive()
    }
}

/// Collects typed assembly on a worker and reuses encodings across functions.
pub struct ChunkEncoder(Items);

impl fmt::Debug for ChunkEncoder {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("ChunkEncoder")
            .field("features", &self.0.features)
            .finish_non_exhaustive()
    }
}

impl Default for ChunkEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkEncoder {
    /// Creates a collector with an initially empty cache.
    pub fn new() -> Self {
        Self(Items::new(Features::default()))
    }

    /// Encodes a typed program for later placement with the same features.
    ///
    /// # Errors
    /// Returns the original program if it contains source that must be parsed
    /// in order with the rest of the module.
    pub fn encode(
        &mut self,
        program: Program,
        features: Features,
    ) -> Result<EncodedChunk, Program> {
        if program
            .items
            .iter()
            .any(|item| matches!(item, Item::Text(_) | Item::X86Source(_)))
        {
            return Err(program);
        }
        let items = &mut self.0;
        // A worker may process inputs with different permissions. Also bound
        // the retained cache when an unusually large function populates it.
        if items.features != features || items.cache_bytes.len() > 256 * 1024 {
            *items = Items::new(features);
        }
        let lines = program.items.len();
        for (index, item) in program.items.into_iter().enumerate() {
            let line = index + 1;
            if let Item::X86Instruction(i) = &item {
                items.x86_parts::<true>(i.into(), Some(i), line);
            } else {
                items.item(item, line);
            }
        }
        debug_assert_eq!(items.parsed, lines);
        items.parsed = 0;
        Ok(EncodedChunk {
            features,
            lines,
            entries: mem::take(&mut items.entries),
            encoded: mem::take(&mut items.encoded),
            symbolic: items.symbolic.take_records(),
            sizes: mem::take(&mut items.sizes),
            items: mem::take(&mut items.items),
            names: mem::take(&mut items.symbols.names),
            unsupported: items.unsupported.take(),
        })
    }
}

impl ProgramAssembler {
    /// Places a worker's encodings as the next chunk in program order.
    ///
    /// # Panics
    /// Panics if the chunk was encoded with a different feature set.
    pub fn push_encoded_chunk(&mut self, chunk: EncodedChunk) {
        if self.error.is_some() {
            return;
        }
        let EncodedChunk {
            features,
            lines,
            entries,
            mut encoded,
            symbolic,
            sizes,
            mut items,
            names,
            unsupported,
        } = chunk;
        let dest = &mut self.items;
        assert_eq!(features, dest.features, "encoded chunk feature mismatch");
        let first = self.next_line - 1;
        let line_offset = line32(first);
        let symbols: Vec<_> = (0..index32(names.len()))
            .map(|id| dest.symbols.intern(names.name(id)))
            .collect();
        let symbol = |id: SymId| symbols[id as usize];
        let bytes_offset = index32(dest.encoded.len());
        let symbolic_offset = dest.symbolic.append(symbolic, &symbols);
        let size_offset = index32(dest.sizes.len());
        let item_offset = index32(dest.items.len());
        dest.encoded.append(&mut encoded);
        dest.items.append(&mut items);
        dest.sizes.extend(sizes.into_iter().map(|(id, mut expr)| {
            expr.add = expr.add.map(symbol);
            expr.subtract = expr.subtract.map(symbol);
            (symbol(id), expr)
        }));
        let mut entries = entries.into_iter();
        if let (Some(Entry::Encoded { end, .. }), Some(Entry::Encoded { end: next, .. })) =
            (dest.entries.last_mut(), entries.as_slice().first())
        {
            *end = bytes_offset + next;
            entries.next();
        }
        dest.entries.extend(entries.map(|mut entry| {
            let line = match &mut entry {
                Entry::Encoded { end, line } => {
                    *end += bytes_offset;
                    line
                }
                Entry::Symbolic { index, line } => {
                    *index += symbolic_offset;
                    line
                }
                Entry::Label { sym, line } | Entry::Type { sym, line, .. } => {
                    *sym = symbol(*sym);
                    line
                }
                Entry::Size { index, line } => {
                    *index += size_offset;
                    line
                }
                Entry::Item { index, line } => {
                    *index += item_offset;
                    line
                }
                Entry::Loc { line, .. }
                | Entry::LiteralData { line, .. }
                | Entry::Align { line, .. }
                | Entry::Cfi { line, .. } => line,
                _ => unreachable!("only typed x86 items can be encoded on a worker"),
            };
            *line = line.saturating_add(line_offset);
            entry
        }));
        self.next_line += lines;
        dest.parsed += lines;
        if dest.unsupported.is_none() {
            dest.unsupported =
                unsupported.map(|error| Error::new(first + error.line, error.message));
        }
    }
}
