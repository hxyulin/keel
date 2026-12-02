//! ELF line tables. File paths, checksums, source text and every supported
//! location flag survive assembly; unsupported operands are diagnosed.
use super::{Assembler, Expr, Fix, RelocKind, Sym};
use crate::dwarf_line::{self, File, Format, IS_STMT, Row, StringOffsets};
use keel_asm_ir::x86::Modifier;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Debug {
    files: BTreeMap<u32, File>,
    directories: Vec<Vec<u8>>,
    root: Option<File>,
    rows: Vec<Row>,
    pending: Option<Row>,
    stmt_disabled: bool,
}
impl Debug {
    pub(super) fn parse_file(&mut self, args: &str) -> Result<(), String> {
        let dwarf_line::FileDirective {
            index,
            directory,
            name,
            md5,
            source,
        } = dwarf_line::parse_file(Format::Elf, args)?;
        self.file(index, directory, name, md5, source)
    }
    pub(super) fn file(
        &mut self,
        index: u32,
        directory: Option<Vec<u8>>,
        mut name: Vec<u8>,
        md5: Option<[u8; 16]>,
        source: Option<Vec<u8>>,
    ) -> Result<(), String> {
        if name.contains(&0)
            || directory.as_ref().is_some_and(|s| s.contains(&0))
            || source.as_ref().is_some_and(|s| s.contains(&0))
        {
            return Err(".file strings must not contain NUL".into());
        }
        if index == 0 {
            if self.root.is_some() || !self.files.is_empty() || !self.rows.is_empty() {
                return Err(".file 0 must precede numbered files and locations".into());
            }
            let dir = directory
                .filter(|d| !d.is_empty())
                .ok_or(".file 0 requires an explicit nonempty compilation directory")?;
            if name.is_empty() {
                return Err(".file 0 requires a nonempty name".into());
            }
            self.directories.push(dir);
            self.root = Some(File {
                name,
                directory: 0,
                md5,
                source,
            });
            return Ok(());
        }
        if self.files.contains_key(&index) {
            return Err("duplicate file index".into());
        }
        if self.root.is_none() && name.is_empty() {
            return Err("empty DWARF4 file name".into());
        }
        if self.root.is_none() && (md5.is_some() || source.is_some()) {
            return Err(".file md5/source requires .file 0 (DWARF5)".into());
        }
        let mut dir = directory.unwrap_or_default();
        if let Some(root) = &self.root {
            if name == root.name && md5 == root.md5 {
                if source.is_some() && source != root.source {
                    return Err("source differs from matching root file".into());
                }
                // LLVM does not allocate a numbered duplicate of the root file.
                return Ok(());
            }
            if dir == self.directories[0] {
                dir.clear();
            }
            if name.is_empty() {
                name = b"<stdin>".to_vec();
                dir.clear();
            }
            if dir.is_empty() {
                (dir, name) = dwarf_line::split_path(Format::Elf, name)?;
            }
        }
        let directory =
            dwarf_line::directory_index(&mut self.directories, dir, u32::from(self.root.is_none()));
        self.files.insert(
            index,
            File {
                name,
                directory,
                md5,
                source,
            },
        );
        Ok(())
    }
    pub(super) fn loc(&mut self, section: usize, offset: u64, args: &str) -> Result<(), String> {
        let (row, is_stmt) = dwarf_line::location(Format::Elf, args, section, offset, |file| {
            self.check_file(file)
        })?;
        if let Some(is_stmt) = is_stmt {
            self.stmt_disabled = !is_stmt;
        }
        self.record(row);
        Ok(())
    }

    pub(super) fn typed_loc(&mut self, row: Row) -> Result<(), String> {
        self.check_file(row.file)?;
        self.record(row);
        Ok(())
    }

    fn check_file(&self, file: u32) -> Result<(), String> {
        if !(file == 0 && self.root.is_some() || self.files.contains_key(&file)) {
            return Err("location references undeclared file".into());
        }
        Ok(())
    }

    fn record(&mut self, mut row: Row) {
        if !self.stmt_disabled {
            row.flags |= IS_STMT;
        }
        // MC commits a preceding .loc at the next .loc, or at the next
        // instruction. In particular alignment padding does not consume it.
        self.emit(row.section, row.address);
        self.pending = Some(row);
    }

    pub(super) fn emit(&mut self, section: usize, offset: u64) {
        if let Some(mut row) = self.pending.take() {
            row.section = section;
            row.address = offset;
            self.rows.push(row);
        }
    }
}
fn address(a: &mut Assembler, b: &mut Vec<u8>, section: usize, offset: u64, width: u8, kind: u32) {
    let id = a
        .symbols
        .intern(&format!(".Lkeel.line.{}", a.symbols.len()));
    a.symbols.insert(
        id,
        Sym {
            section: Some(section),
            value: offset,
            ..Sym::default()
        },
    );
    a.fixes.push(Fix {
        section: a.current,
        offset: b.len() as u64,
        width,
        modifier: Modifier::None,
        expr: Expr::symbol(id),
        kind,
        line: 0,
    });
    b.resize(b.len() + usize::from(width), 0);
}
fn patch32(b: &mut [u8], at: usize, n: usize) -> Result<(), String> {
    b[at..at + 4].copy_from_slice(
        &u32::try_from(n)
            .map_err(|_| "line table too large")?
            .to_le_bytes(),
    );
    Ok(())
}
pub(super) fn finish(a: &mut Assembler) -> Result<(), String> {
    let d = std::mem::take(&mut a.debug);
    if d.root.is_none() && d.rows.is_empty() {
        return Ok(());
    }
    if d.files.keys().copied().ne(1..=d.files.len() as u32) {
        return Err("file indices must be contiguous starting at 1".into());
    }
    a.section(".debug_line", Some(0), false)?;
    if a.offset() != 0 {
        return Err("generated line table conflicts with explicit .debug_line".into());
    }
    let line_section = a.current;
    let (mut b, length_at) = dwarf_line::header(d.root.is_some());
    if let Some(root) = &d.root {
        a.section_metadata(".debug_line_str", Some(0x30), false, 1, None)?;
        let string_section = a.current;
        if a.offset() != 0 {
            return Err("generated strings conflict with explicit .debug_line_str".into());
        }
        let mut strings = Vec::new();
        let mut offsets = StringOffsets::default();
        a.current = line_section;
        let source = root.source.is_some() || d.files.values().any(|f| f.source.is_some());
        dwarf_line::v5_tables(
            &mut b,
            None,
            &d.directories,
            root,
            &d.files,
            source,
            |text, b| {
                let offset = offsets.intern(&mut strings, text) as u64;
                address(a, b, string_section, offset, 4, RelocKind::Abs32.r_type());
                Ok::<_, String>(())
            },
        )?;
        a.current = string_section;
        a.bytes(&strings)?;
        a.current = line_section;
    } else {
        dwarf_line::v4_tables(
            &mut b,
            &d.directories,
            d.files.values().map(|f| (&f.name[..], f.directory)),
        );
    }
    let length = b.len() - length_at - 4;
    patch32(&mut b, length_at, length)?;
    dwarf_line::sequences(&mut b, d.rows, Format::Elf, |b, section| {
        address(a, b, section, 0, 8, RelocKind::Abs64.r_type());
        a.sections[section].size
    })?;
    let length = b.len() - 4;
    patch32(&mut b, 0, length)?;
    a.bytes(&b)
}
