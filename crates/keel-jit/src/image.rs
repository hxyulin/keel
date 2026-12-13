//! The parts of a JIT image the loader reads: segments, sections and the
//! symbols it defines. The image comes from `keel_link::link_jit`, so this
//! reads only what that writer produces and checks bounds as it goes.

use crate::{Calls, Symbol};
use std::collections::HashMap;

#[derive(Debug)]
pub(crate) struct Segment {
    pub name: String,
    pub address: usize,
    pub vm_size: usize,
    pub file_offset: usize,
    pub file_size: usize,
}

#[derive(Debug)]
pub(crate) struct Section {
    pub segment: String,
    pub name: String,
    pub address: usize,
    pub end: usize,
    pub flags: u32,
    pub alignment: usize,
}

impl Section {
    pub fn kind(&self) -> u32 {
        self.flags & 0xff
    }
}

#[derive(Debug)]
pub(crate) struct Image {
    pub segments: Vec<Segment>,
    pub sections: Vec<Section>,
    pub definitions: Vec<(String, Symbol)>,
    /// The symbol table: file offsets of the entries and the strings, and
    /// the number of entries.
    pub symtab: Symtab,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Symtab {
    pub symbols: usize,
    pub count: usize,
    pub strings: usize,
    pub strings_size: usize,
}

/// Whether an `nlist` type byte describes a definition in a section rather
/// than a debugging entry, an undefined or an absolute symbol.
pub(crate) fn in_section(kind: u8) -> bool {
    kind & 0xe0 == 0 && kind & 0x0e == 0x0e
}

fn u32_at(b: &[u8], at: usize) -> Result<u32, String> {
    b.get(at..at + 4)
        .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
        .ok_or_else(|| "truncated JIT image".into())
}
fn u64_at(b: &[u8], at: usize) -> Result<u64, String> {
    b.get(at..at + 8)
        .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
        .ok_or_else(|| "truncated JIT image".into())
}
fn name_at(b: &[u8], at: usize, len: usize) -> Result<String, String> {
    let bytes = b.get(at..at + len).ok_or("truncated JIT image")?;
    let end = bytes.iter().position(|&c| c == 0).unwrap_or(len);
    String::from_utf8(bytes[..end].to_vec()).map_err(|_| "non-UTF-8 name in JIT image".into())
}

/// Validate the linker's final definitions before allocating image pages.
/// The header, symbols and strings each occupy one of its disjoint file spans.
pub(crate) fn parse(
    spans: &[(usize, &[u8])],
    executable: bool,
    calls: Calls,
    published: &HashMap<String, Symbol>,
) -> Result<Image, String> {
    let file = |offset: usize| {
        let i = spans.partition_point(|&(start, _)| start <= offset);
        let &(start, bytes) = spans.get(i.checked_sub(1)?)?;
        bytes.get(offset - start..)
    };
    let header = file(0).ok_or("truncated JIT image")?;
    if u32_at(header, 0)? != 0xfeedfacf {
        return Err("JIT image is not a 64-bit Mach-O".into());
    }
    let count = u32_at(header, 16)? as usize;
    let b = header
        .get(..32 + u32_at(header, 20)? as usize)
        .ok_or("truncated JIT load commands")?;
    let mut at = 32;
    let mut segments = Vec::new();
    let mut sections = Vec::new();
    let mut symtab = None;
    let mut external = None;
    for _ in 0..count {
        let (cmd, size) = (u32_at(b, at)?, u32_at(b, at + 4)? as usize);
        match cmd {
            0x19 => {
                let segment = Segment {
                    name: name_at(b, at + 8, 16)?,
                    address: u64_at(b, at + 24)? as usize,
                    vm_size: u64_at(b, at + 32)? as usize,
                    file_offset: u64_at(b, at + 40)? as usize,
                    file_size: u64_at(b, at + 48)? as usize,
                };
                let limit = segment
                    .address
                    .checked_add(segment.vm_size)
                    .ok_or("JIT segment address overflow")?;
                for i in 0..u32_at(b, at + 64)? as usize {
                    let s = at + 72 + i * 80;
                    let address = u64_at(b, s + 32)? as usize;
                    let size = u64_at(b, s + 40)? as usize;
                    let end = address
                        .checked_add(size)
                        .ok_or("JIT section address overflow")?;
                    let alignment = 1usize
                        .checked_shl(u32_at(b, s + 52)?)
                        .ok_or("JIT section alignment overflow")?;
                    let flags = u32_at(b, s + 64)?;
                    if address < segment.address || end > limit {
                        return Err("JIT section outside its segment".into());
                    }
                    // Reject partial records before claiming pages or registering TLS.
                    match flags & 255 {
                        0x13 if !address.is_multiple_of(8) || !size.is_multiple_of(24) => {
                            return Err("invalid JIT thread-local descriptor section".into());
                        }
                        9 if !address.is_multiple_of(8) || !size.is_multiple_of(8) => {
                            return Err("invalid JIT initializer section".into());
                        }
                        0x15 => {
                            return Err("thread-local initializer functions are unsupported".into());
                        }
                        _ => {}
                    }
                    sections.push(Section {
                        name: name_at(b, s, 16)?,
                        segment: name_at(b, s + 16, 16)?,
                        address,
                        end,
                        alignment,
                        flags,
                    });
                }
                segments.push(segment);
            }
            2 => {
                symtab = Some([
                    u32_at(b, at + 8)?,
                    u32_at(b, at + 12)?,
                    u32_at(b, at + 16)?,
                    u32_at(b, at + 20)?,
                ])
            }
            // LC_DYSYMTAB: the defined external symbols' range.
            0xb => external = Some((u32_at(b, at + 16)?, u32_at(b, at + 20)?)),
            _ => {}
        }
        at = at.checked_add(size).ok_or("bad load command size")?;
    }
    let mut definitions = Vec::new();
    let [symoff, nsyms, stroff, strsize] = symtab.ok_or("JIT image has no symbol table")?;
    // Only the external definitions; locals stay in the image for
    // debuggers and `dladdr`.
    let (first, defined) = external.ok_or("JIT image has no dynamic symbol table")?;
    if first.checked_add(defined).is_none_or(|end| end > nsyms) {
        return Err("JIT dynamic symbol table outside the symbol table".into());
    }
    // The file size includes zero padding after the last string. The
    // linker omits this padding from its borrowed spans.
    let strings = file(stroff as usize).ok_or("truncated JIT string table")?;
    let strings = &strings[..strings.len().min(strsize as usize)];
    let b = file(symoff as usize + first as usize * 16)
        .and_then(|bytes| bytes.get(..defined as usize * 16))
        .ok_or("truncated JIT symbol table")?;
    let name = |i: usize| -> Result<&[u8], String> {
        let strx = u32_at(b, i * 16)? as usize;
        let tail = strings.get(strx..).ok_or("bad JIT symbol name")?;
        let end = tail
            .iter()
            .position(|&c| c == 0)
            .ok_or("unterminated JIT symbol name")?;
        Ok(&tail[..end])
    };
    let count = defined as usize;
    // The linker puts standalone main first. The full table stays in the
    // image for debuggers and dladdr.
    let registered = if executable { count.min(1) } else { count };
    for i in 0..registered {
        let n = i * 16;
        let kind = b[n + 4];
        if !in_section(kind) || kind & 1 == 0 {
            continue;
        }
        let name = name(i)?;
        if executable && name != b"_main" {
            continue;
        }
        let name = std::str::from_utf8(name).map_err(|_| "non-UTF-8 symbol in JIT image")?;
        if crate::is_linker_name(name) {
            continue;
        }
        let section = usize::from(b[n + 5]);
        let code = sections
            .get(section.wrapping_sub(1))
            .is_some_and(|s| s.flags & 0x8000_0400 != 0);
        let weak = b[n + 6] & 0x80 != 0;
        if let Some(old) = published.get(name) {
            if old.weak || weak {
                // Across images the first weak definition wins.
                continue;
            }
            if !(calls == Calls::Slots && code && old.code) {
                return Err(format!("duplicate definition `{name}`"));
            }
        }
        definitions.push((
            name.to_owned(),
            Symbol {
                address: u64_at(b, n + 8)?,
                code,
                weak,
            },
        ));
    }
    if executable && !definitions.first().is_some_and(|(_, symbol)| symbol.code) {
        return Err("no loaded image defines `main`".into());
    }
    Ok(Image {
        segments,
        sections,
        definitions,
        symtab: Symtab {
            symbols: symoff as usize,
            count: nsyms as usize,
            strings: stroff as usize,
            strings_size: strsize as usize,
        },
    })
}
