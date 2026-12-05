//! DWARF line-table encoding shared by the Mach-O and ELF assemblers.
use crate::fxhash::FxHashMap;
use keel_util::leb128;
use std::collections::BTreeMap;

/// The line-program header fields after `header_length`: a minimum
/// instruction length of 1, one operation per instruction, `default_is_stmt`
/// set, `line_base` -5, `line_range` 14, `opcode_base` 13, and the operand
/// counts of standard opcodes 1 through 12.
const PROGRAM_PARAMETERS: [u8; 18] = [
    1,
    1,
    1,
    (-5i8) as u8,
    14,
    13,
    0,
    1,
    1,
    1,
    1,
    0,
    0,
    0,
    1,
    0,
    0,
    1,
];

#[derive(Clone)]
pub(crate) struct File {
    pub name: Vec<u8>,
    pub directory: u32,
    pub md5: Option<[u8; 16]>,
    pub source: Option<Vec<u8>>,
}

pub(crate) struct Row {
    pub section: usize,
    pub address: u64,
    pub file: u32,
    pub line: u32,
    pub column: u32,
    pub flags: u8,
    pub isa: u32,
    pub discriminator: u32,
}

pub(crate) const IS_STMT: u8 = 1;
pub(crate) const BASIC_BLOCK: u8 = 2;
pub(crate) const PROLOGUE_END: u8 = 4;
pub(crate) const EPILOGUE_BEGIN: u8 = 8;

pub(crate) fn header(has_root: bool) -> (Vec<u8>, usize) {
    let mut out = vec![0; 4];
    let version = if has_root { 5u16 } else { 4u16 };
    out.extend(version.to_le_bytes());
    if has_root {
        out.extend([8, 0]); // Address size and segment selector size.
    }
    let length_at = out.len();
    out.extend([0; 4]);
    out.extend(PROGRAM_PARAMETERS);
    (out, length_at)
}

/// The DWARF 4 `include_directories` and `file_names` tables. Each file is a
/// name and a directory index; modification time and length are zero.
pub(crate) fn v4_tables<'a>(
    out: &mut Vec<u8>,
    directories: &[Vec<u8>],
    files: impl IntoIterator<Item = (&'a [u8], u32)>,
) {
    for directory in directories {
        out.extend_from_slice(directory);
        out.push(0);
    }
    out.push(0);
    for (name, directory) in files {
        out.extend_from_slice(name);
        out.push(0);
        leb128::unsigned(out, directory.into());
        out.extend_from_slice(&[0, 0]);
    }
    out.push(0);
}

/// Write DWARF 5 directory and file tables. The caller emits each line_strp
/// either as an offset or as a relocation.
pub(crate) fn v5_tables<E>(
    out: &mut Vec<u8>,
    compilation: Option<&[u8]>,
    directories: &[Vec<u8>],
    root: &File,
    files: &BTreeMap<u32, File>,
    source: bool,
    mut strp: impl FnMut(&[u8], &mut Vec<u8>) -> Result<(), E>,
) -> Result<(), E> {
    out.extend([1, 1, 0x1f]); // One directory column, path as line_strp.
    leb128::unsigned(
        out,
        (directories.len() + usize::from(compilation.is_some())) as u128,
    );
    for directory in compilation
        .into_iter()
        .chain(directories.iter().map(Vec::as_slice))
    {
        strp(directory, out)?;
    }
    // LLVM drops the checksum column when any file lacks a checksum.
    let md5 = root.md5.is_some() && files.values().all(|f| f.md5.is_some());
    out.push(2 + u8::from(md5) + u8::from(source));
    out.extend([1, 0x1f, 2, 0x0f]); // Path and directory index.
    if md5 {
        out.extend([5, 0x1e]);
    }
    if source {
        leb128::unsigned(out, 0x2001); // DW_LNCT_LLVM_source
        out.push(0x1f);
    }
    leb128::unsigned(out, files.len() as u128 + 1);
    for file in std::iter::once(root).chain(files.values()) {
        strp(&file.name, out)?;
        leb128::unsigned(out, file.directory.into());
        if md5 {
            out.extend(file.md5.expect("consistent MD5 usage"));
        }
        if source {
            strp(
                match file.source.as_deref() {
                    None => b"",
                    Some([]) => b"\n",
                    Some(text) => text,
                },
                out,
            )?;
        }
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct StringOffsets(FxHashMap<Vec<u8>, usize>);

impl StringOffsets {
    pub(crate) fn intern(&mut self, table: &mut Vec<u8>, text: &[u8]) -> usize {
        if let Some(&offset) = self.0.get(text) {
            return offset;
        }
        let offset = table.len();
        table.extend_from_slice(text);
        table.push(0);
        self.0.insert(text.to_vec(), offset);
        offset
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Format {
    MachO,
    Elf,
}

pub(crate) struct FileDirective {
    pub index: u32,
    pub directory: Option<Vec<u8>>,
    pub name: Vec<u8>,
    pub md5: Option<[u8; 16]>,
    pub source: Option<Vec<u8>>,
}

/// A numbered `.file` takes a path or a directory and name, then optional
/// checksum and source operands.
pub(crate) fn parse_file(format: Format, args: &str) -> Result<FileDirective, String> {
    let macho = matches!(format, Format::MachO);
    let decode: fn(&str) -> Result<Vec<u8>, String> = if macho {
        keel_asm_ir::macho::unquote
    } else {
        keel_asm_ir::x86::unquote
    };
    let args = if macho { args.trim() } else { args };
    if macho && args.starts_with('"') {
        return Err("unnumbered .file is unsupported; expected .file number and path".into());
    }
    let (index, rest) = args.split_once(char::is_whitespace).ok_or(if macho {
        "expected .file number and path"
    } else {
        "expected file index and path"
    })?;
    let index = index.parse().map_err(|_| {
        if macho {
            "invalid file number"
        } else {
            "invalid file index"
        }
    })?;
    let (first, rest) = quoted(rest)?;
    let (directory, name, mut rest) = if rest.trim().starts_with('"') {
        let (name, rest) = quoted(rest)?;
        (Some(decode(first)?), decode(name)?, rest)
    } else {
        (None, decode(first)?, rest)
    };
    let (mut md5, mut source) = (None, None);
    while !rest.trim().is_empty() {
        rest = rest.trim();
        let (keyword, tail) = match rest.split_once(char::is_whitespace) {
            Some(parts) => parts,
            None if macho => (rest, ""),
            None => return Err("missing .file operand".into()),
        };
        match keyword {
            "md5" if md5.is_none() => {
                let tail = tail.trim();
                let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
                md5 = Some(file_checksum(format, &tail[..end])?);
                rest = &tail[end..];
            }
            "source" if source.is_none() => {
                let (text, tail) = quoted(tail)?;
                source = Some(decode(text)?);
                rest = tail;
            }
            "md5" | "source" if macho => return Err(format!("duplicate .file {keyword} operand")),
            _ if macho => return Err("unexpected token in .file directive".into()),
            _ => return Err(format!("unsupported or duplicate .file operand {keyword}")),
        }
    }
    Ok(FileDirective {
        index,
        directory,
        name,
        md5,
        source,
    })
}

fn file_checksum(format: Format, token: &str) -> Result<[u8; 16], String> {
    let macho = matches!(format, Format::MachO);
    let (digits, radix) = if macho {
        let (digits, radix) = crate::integer_radix(token);
        if digits.is_empty()
            || !token.as_bytes()[0].is_ascii_digit()
            || !digits.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err("expected integer md5 checksum".into());
        }
        (digits, radix)
    } else if let Some(digits) = token.strip_prefix("0x") {
        (digits, 16)
    } else if token.starts_with('0') && token.len() > 1 {
        (&token[1..], 8)
    } else {
        (token, 10)
    };
    u128::from_str_radix(digits, radix)
        .map(u128::to_be_bytes)
        .map_err(|_| {
            if macho {
                "md5 checksum is not an integer of at most 128 bits".into()
            } else {
                "invalid 128-bit MD5 checksum".into()
            }
        })
}

/// Split a path with no explicit directory. Mach-O strips repeated
/// separators before the basename while ELF preserves them.
pub(crate) fn split_path(format: Format, path: Vec<u8>) -> Result<(Vec<u8>, Vec<u8>), String> {
    let macho = matches!(format, Format::MachO);
    if path.ends_with(b"/") || path.starts_with(b"//") {
        return Err(if macho {
            "DWARF 5 .file path must not end with `/` or start with `//`"
        } else {
            "unsupported ambiguous .file path"
        }
        .into());
    }
    let Some(at) = path.iter().rposition(|&b| b == b'/') else {
        return Ok((Vec::new(), path));
    };
    let mut end = at;
    while macho && end > 0 && path[end - 1] == b'/' {
        end -= 1;
    }
    Ok((path[..end.max(1)].to_vec(), path[at + 1..].to_vec()))
}

pub(crate) fn directory_index(directories: &mut Vec<Vec<u8>>, path: Vec<u8>, first: u32) -> u32 {
    if path.is_empty() {
        return 0;
    }
    let index = directories
        .iter()
        .position(|d| *d == path)
        .unwrap_or_else(|| {
            let index = directories.len();
            directories.push(path);
            index
        });
    index as u32 + first
}

/// A parsed `.loc`: its row, any `is_stmt` value and, on ELF, the GNU
/// location view operand.
pub(crate) type Location<'a> = (Row, Option<bool>, Option<&'a str>);

pub(crate) fn location<'a>(
    order: Format,
    operands: &'a str,
    section: usize,
    address: u64,
    check_file: impl FnOnce(u32) -> Result<(), String>,
) -> Result<Location<'a>, String> {
    let mut args = operands.split_whitespace().peekable();
    let number = |token: Option<&str>, what: &str| match order {
        Format::MachO => token
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("invalid .loc {what}")),
        Format::Elf => token
            .ok_or("missing .loc operand")?
            .parse()
            .map_err(|_| "invalid .loc number".into()),
    };
    let file = number(args.next(), "file number")?;
    check_file(file)?;
    let mut position = [0; 2];
    for slot in &mut position {
        if args
            .peek()
            .and_then(|s| s.as_bytes().first())
            .is_some_and(|c| c.is_ascii_digit() || (matches!(order, Format::MachO) && *c == b'-'))
        {
            *slot = number(args.next(), "line or column")?;
        }
    }
    let (mut flags, mut isa, mut discriminator, mut is_stmt, mut view) = (0, 0, 0, None, None);
    while let Some(op) = args.next() {
        match op {
            "basic_block" => flags |= BASIC_BLOCK,
            "prologue_end" => flags |= PROLOGUE_END,
            "epilogue_begin" => flags |= EPILOGUE_BEGIN,
            "is_stmt" => {
                is_stmt = Some(match args.next() {
                    Some("0") => false,
                    Some("1") => true,
                    _ => {
                        return Err(match order {
                            Format::MachO => ".loc is_stmt value must be 0 or 1",
                            Format::Elf => "is_stmt requires 0 or 1",
                        }
                        .into());
                    }
                });
            }
            "isa" => isa = number(args.next(), "isa value")?,
            "discriminator" => discriminator = number(args.next(), "discriminator")?,
            "view" if matches!(order, Format::Elf) => {
                view = Some(args.next().ok_or("view requires a number or symbol")?);
            }
            _ => {
                return Err(match order {
                    Format::MachO => format!("unknown .loc sub-directive `{op}`"),
                    Format::Elf => format!("unsupported .loc operand {op}"),
                });
            }
        }
    }
    Ok((
        Row {
            section,
            address,
            file,
            line: position[0],
            column: position[1],
            flags,
            isa,
            discriminator,
        },
        is_stmt,
        view,
    ))
}

/// Group rows in first-seen section order. The caller writes the start
/// address and returns the section size for the end_sequence opcode.
pub(crate) fn sequences(
    out: &mut Vec<u8>,
    rows: impl IntoIterator<Item = Row>,
    order: Format,
    mut start: impl FnMut(&mut Vec<u8>, usize) -> u64,
) -> Result<(), &'static str> {
    let mut indices = FxHashMap::default();
    let mut sections: Vec<(usize, Vec<Row>)> = Vec::new();
    for row in rows {
        let at = *indices.entry(row.section).or_insert(sections.len());
        if at == sections.len() {
            sections.push((row.section, Vec::new()));
        }
        sections[at].1.push(row);
    }
    for (section, rows) in sections {
        out.extend([0, 9, 2]);
        let end = start(out, section);
        let (mut address, mut file, mut line, mut column, mut isa) = (0, 1, 1, 0, 0);
        let mut is_stmt = true;
        for row in rows {
            let delta = row
                .address
                .checked_sub(address)
                .ok_or("line addresses must be monotonic within a section")?;
            if delta != 0 {
                out.push(2);
                leb128::unsigned(out, delta.into());
                address = row.address;
            }
            change(out, 4, &mut file, row.file);
            // The existing Mach-O and ELF writers use different opcode
            // orders when several registers change in the same row.
            match order {
                Format::MachO => {
                    advance_line(out, &mut line, row.line);
                    change(out, 5, &mut column, row.column);
                    discriminator(out, row.discriminator);
                    change(out, 12, &mut isa, row.isa);
                    flags(out, &mut is_stmt, row.flags);
                }
                Format::Elf => {
                    change(out, 5, &mut column, row.column);
                    advance_line(out, &mut line, row.line);
                    flags(out, &mut is_stmt, row.flags);
                    change(out, 12, &mut isa, row.isa);
                    discriminator(out, row.discriminator);
                }
            }
            out.push(1);
        }
        out.push(2);
        leb128::unsigned(out, (end - address).into());
        out.extend([0, 1, 1]);
    }
    Ok(())
}

fn change(out: &mut Vec<u8>, opcode: u8, previous: &mut u32, next: u32) {
    if *previous != next {
        out.push(opcode);
        leb128::unsigned(out, next.into());
        *previous = next;
    }
}

fn advance_line(out: &mut Vec<u8>, previous: &mut u32, next: u32) {
    if *previous != next {
        out.push(3);
        leb128::signed(out, i128::from(next) - i128::from(*previous));
        *previous = next;
    }
}

fn discriminator(out: &mut Vec<u8>, value: u32) {
    if value != 0 {
        let mut operand = vec![4];
        leb128::unsigned(&mut operand, value.into());
        out.push(0);
        leb128::unsigned(out, operand.len() as u128);
        out.extend(operand);
    }
}

fn flags(out: &mut Vec<u8>, is_stmt: &mut bool, bits: u8) {
    if (bits & IS_STMT != 0) != *is_stmt {
        out.push(6);
        *is_stmt = !*is_stmt;
    }
    for (flag, opcode) in [(BASIC_BLOCK, 7), (PROLOGUE_END, 10), (EPILOGUE_BEGIN, 11)] {
        if bits & flag != 0 {
            out.push(opcode);
        }
    }
}

/// Split one leading quoted string from `s`, honoring backslash escapes.
/// Returns the string with its quotes, and the rest of `s`.
pub(crate) fn quoted(s: &str) -> Result<(&str, &str), String> {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return Err("expected quoted string".into());
    }
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Ok((&s[..=i], &s[i + 1..])),
            _ => i += 1,
        }
    }
    Err("unterminated string".into())
}
