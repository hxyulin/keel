//! The parts of a JIT image the loader reads: segments, sections and the
//! symbols it defines. The image comes from `keel_link::link_jit`, so this
//! reads only what that writer produces and checks bounds as it goes.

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
    pub size: usize,
    pub flags: u32,
    pub alignment: u32,
}

impl Section {
    pub fn kind(&self) -> u32 {
        self.flags & 0xff
    }
}

/// An external definition in the image's symbol table.
#[derive(Debug)]
pub(crate) struct Definition {
    pub name: String,
    pub address: usize,
    /// One-based section ordinal.
    pub section: usize,
    pub weak: bool,
}

#[derive(Debug)]
pub(crate) struct Image {
    pub segments: Vec<Segment>,
    pub sections: Vec<Section>,
    pub definitions: Vec<Definition>,
    /// Every symbol defined in a section, local or external, with its
    /// address.
    pub symbols: Vec<(String, usize)>,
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

pub(crate) fn parse(b: &[u8]) -> Result<Image, String> {
    if u32_at(b, 0)? != 0xfeedfacf {
        return Err("JIT image is not a 64-bit Mach-O".into());
    }
    let count = u32_at(b, 16)? as usize;
    let mut at = 32;
    let mut segments = Vec::new();
    let mut sections = Vec::new();
    let mut symtab = None;
    for _ in 0..count {
        let (cmd, size) = (u32_at(b, at)?, u32_at(b, at + 4)? as usize);
        match cmd {
            0x19 => {
                segments.push(Segment {
                    name: name_at(b, at + 8, 16)?,
                    address: u64_at(b, at + 24)? as usize,
                    vm_size: u64_at(b, at + 32)? as usize,
                    file_offset: u64_at(b, at + 40)? as usize,
                    file_size: u64_at(b, at + 48)? as usize,
                });
                for i in 0..u32_at(b, at + 64)? as usize {
                    let s = at + 72 + i * 80;
                    sections.push(Section {
                        name: name_at(b, s, 16)?,
                        segment: name_at(b, s + 16, 16)?,
                        address: u64_at(b, s + 32)? as usize,
                        size: u64_at(b, s + 40)? as usize,
                        alignment: u32_at(b, s + 52)?,
                        flags: u32_at(b, s + 64)?,
                    });
                }
            }
            2 => {
                symtab = Some([
                    u32_at(b, at + 8)?,
                    u32_at(b, at + 12)?,
                    u32_at(b, at + 16)?,
                    u32_at(b, at + 20)?,
                ])
            }
            _ => {}
        }
        at = at.checked_add(size).ok_or("bad load command size")?;
    }
    let mut definitions = Vec::new();
    let mut symbols = Vec::new();
    if let Some([symoff, nsyms, stroff, strsize]) = symtab {
        let strings = b
            .get(stroff as usize..(stroff as usize).saturating_add(strsize as usize))
            .ok_or("truncated JIT string table")?;
        for i in 0..nsyms as usize {
            let n = symoff as usize + i * 16;
            let kind = *b.get(n + 4).ok_or("truncated JIT symbol table")?;
            // Symbols defined in a section, not debugging entries.
            if kind & 0xe0 != 0 || kind & 0x0e != 0x0e {
                continue;
            }
            let strx = u32_at(b, n)? as usize;
            let tail = strings.get(strx..).ok_or("bad JIT symbol name")?;
            let end = tail.iter().position(|&c| c == 0).unwrap_or(tail.len());
            let name = String::from_utf8(tail[..end].to_vec())
                .map_err(|_| "non-UTF-8 symbol in JIT image")?;
            let address = u64_at(b, n + 8)? as usize;
            if kind & 1 == 0 {
                symbols.push((name, address));
                continue;
            }
            symbols.push((name.clone(), address));
            let desc = u16::from_le_bytes(b[n + 6..n + 8].try_into().unwrap());
            definitions.push(Definition {
                name,
                address,
                section: usize::from(b[n + 5]),
                weak: desc & 0x80 != 0,
            });
        }
    }
    Ok(Image {
        segments,
        sections,
        definitions,
        symbols,
    })
}
