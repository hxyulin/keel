//! DWARF line programs and call-frame records. Addresses are section-relative
//! until the Mach-O linker applies the ordinary pointer/difference relocations.
use super::compact::{self, Rule};
use super::data::{self, Location};
use crate::dwarf_frame::{self, Rule as FrameRule, advance};
use crate::dwarf_line::{self, File, Format, IS_STMT, PROLOGUE_END, Row, StringOffsets};
use crate::{Assembly, Error, Relocation, RelocationKind, SectionKind};
use bumpalo::{Bump, collections::Vec as BumpVec};
use std::collections::BTreeMap;

pub(super) struct Debug<'a> {
    arena: &'a Bump,
    files: BTreeMap<u32, File>,
    /// Include directories after the implicit entry 0, in first-use order;
    /// entry `n` is index `n + 1`. DWARF 4 has no entry 0 in the table; in
    /// DWARF 5 entry 0 is the compilation directory from `.file 0`.
    directories: Vec<Vec<u8>>,
    /// `.file 0`, as in LLVM, selects a version 5 line table. It holds the
    /// compilation directory and the root (primary source) file.
    root: Option<(Vec<u8>, File)>,
    /// Numbered DWARF 5 files LLVM folds into the root file without
    /// allocating their number, kept only to explain later `.loc` errors.
    folded: Vec<u32>,
    /// Whether any DWARF 5 entry carries `source`; then every entry has one.
    source: bool,
    /// LLVM carries only is_stmt from one `.loc` to the next; it starts set.
    is_stmt: bool,
    rows: BumpVec<'a, Row>,
    frames: BumpVec<'a, Frame<'a>>,
    active: Option<ActiveFrame<'a>>,
    events: Vec<(u64, Event)>,
    rules: Vec<Rule>,
    personalities: crate::CompactPersonalities,
}
struct Frame<'a> {
    section: usize,
    start: u64,
    end: u64,
    line: usize,
    events: &'a [(u64, Event)],
    encoding: Option<u32>,
    personality: Option<&'a str>,
    lsda: Option<&'a str>,
}
struct ActiveFrame<'a> {
    section: usize,
    start: u64,
    line: usize,
    saved: usize,
    personality: Option<&'a str>,
    lsda: Option<&'a str>,
}

#[derive(Clone, Copy)]
enum Event {
    Rule(FrameRule),
    Byte(u8),
}

impl Event {
    fn emit(self, out: &mut Vec<u8>) {
        match self {
            Self::Rule(rule) => rule.emit(out),
            Self::Byte(byte) => out.push(byte),
        }
    }
}
/// The DWARF number of an AArch64 register name or number.
pub(crate) fn dwarf_register(s: &str) -> Result<u8, String> {
    let s = &*super::storage::lower(s);
    if matches!(s, "sp" | "wsp") {
        return Ok(31);
    }
    if s == "fp" {
        return Ok(29);
    }
    if s == "lr" {
        return Ok(30);
    }
    if let Some(n) = s.strip_prefix('x').or_else(|| s.strip_prefix('w')) {
        let n: u8 = n.parse().map_err(|_| "invalid CFI register")?;
        if n <= 30 {
            return Ok(n);
        }
    }
    if let Some(n) = s.strip_prefix(['b', 'h', 's', 'd', 'q', 'v']) {
        let n: u8 = n.parse().map_err(|_| "invalid CFI register")?;
        if n <= 31 {
            return Ok(n + 64);
        }
    }
    let n: u8 = s.parse().map_err(|_| "invalid CFI register")?;
    if n <= 95 {
        Ok(n)
    } else {
        Err("invalid CFI register".into())
    }
}
impl<'a> Debug<'a> {
    pub(super) fn new(
        arena: &'a Bump,
        frames: usize,
        rows: usize,
        personalities: crate::CompactPersonalities,
    ) -> Self {
        Self {
            arena,
            files: BTreeMap::new(),
            directories: Vec::new(),
            root: None,
            folded: Vec::new(),
            source: false,
            is_stmt: true,
            rows: BumpVec::with_capacity_in(rows, arena),
            frames: BumpVec::with_capacity_in(frames, arena),
            active: None,
            events: Vec::new(),
            rules: Vec::new(),
            personalities,
        }
    }
    pub(super) fn file(&mut self, index: u32, path: Vec<u8>) -> Result<(), String> {
        if self.root.is_some() && index != 0 {
            return self.file5(index, None, path, None, None);
        }
        self.file_in(index, None, path)
    }
    /// `.file 0 "directory" "name"`: LLVM's `setRootFile`. The name is kept
    /// unsplit with directory index 0, and the directory becomes entry 0.
    /// LLVM substitutes the assembler's working directory for a missing or
    /// empty one; that is not reproducible, so it is an error here.
    fn root(
        &mut self,
        directory: Option<Vec<u8>>,
        name: Vec<u8>,
        md5: Option<[u8; 16]>,
        source: Option<Vec<u8>>,
    ) -> Result<(), String> {
        if self.root.is_some() {
            return Err("duplicate .file 0".into());
        }
        if !self.files.is_empty() || !self.rows.is_empty() {
            return Err(".file 0 must precede numbered .file and .loc directives".into());
        }
        let directory = directory
            .filter(|d| !d.is_empty())
            .ok_or(".file 0 requires a nonempty compilation directory string")?;
        if name.is_empty() {
            return Err(".file 0 requires a nonempty file name".into());
        }
        if name.contains(&0) || directory.contains(&0) {
            return Err("file path contains NUL".into());
        }
        if source.as_ref().is_some_and(|s| s.contains(&0)) {
            return Err(".file source contains NUL".into());
        }
        self.source = source.is_some();
        self.root = Some((
            directory,
            File {
                directory: 0,
                name,
                md5,
                source,
            },
        ));
        Ok(())
    }
    /// A numbered `.file` after `.file 0`, following LLVM's `tryGetFile`: a
    /// directory equal to the compilation directory becomes index 0, a file
    /// without a directory is split at its last `/`, and an entry whose name
    /// and checksum equal the root file's is folded into file 0 without
    /// allocating its number. Inconsistent checksums are retained here for
    /// file identity; like LLVM, the emitted table then omits its MD5 column.
    fn file5(
        &mut self,
        index: u32,
        directory: Option<Vec<u8>>,
        mut name: Vec<u8>,
        md5: Option<[u8; 16]>,
        source: Option<Vec<u8>>,
    ) -> Result<(), String> {
        let (compilation, root) = self.root.as_ref().expect("DWARF 5 root file");
        if self.files.contains_key(&index) {
            return Err("duplicate or zero file number".into());
        }
        if name.contains(&0) || directory.as_ref().is_some_and(|d| d.contains(&0)) {
            return Err("file path contains NUL".into());
        }
        if source.as_ref().is_some_and(|s| s.contains(&0)) {
            return Err(".file source contains NUL".into());
        }
        let mut directory = directory.filter(|d| d != compilation).unwrap_or_default();
        if name.is_empty() {
            name = b"<stdin>".to_vec();
            directory.clear();
        }
        if name == root.name && md5 == root.md5 {
            // LLVM keeps the root's source; a different one would be lost.
            if source.is_some() && source != root.source {
                return Err(".file source differs from the matching .file 0 entry".into());
            }
            if self.files.is_empty() {
                self.source |= source.is_some();
            }
            self.folded.push(index);
            return Ok(());
        }
        if directory.is_empty() {
            (directory, name) = dwarf_line::split_path(Format::MachO, name)?;
        }
        let directory = dwarf_line::directory_index(&mut self.directories, directory, 1);
        self.source |= source.is_some();
        self.files.insert(
            index,
            File {
                directory,
                name,
                md5,
                source,
            },
        );
        Ok(())
    }
    /// Like Clang's DWARF 4 tables, an explicit directory is kept verbatim as
    /// an include directory and the name is stored unsplit. An empty directory
    /// string means none, so the name keeps directory index 0.
    fn file_in(
        &mut self,
        index: u32,
        directory: Option<Vec<u8>>,
        name: Vec<u8>,
    ) -> Result<(), String> {
        if index == 0 || self.files.contains_key(&index) {
            return Err("duplicate or zero file number".into());
        }
        if name.contains(&0) || directory.as_ref().is_some_and(|d| d.contains(&0)) {
            return Err("file path contains NUL".into());
        }
        let directory =
            dwarf_line::directory_index(&mut self.directories, directory.unwrap_or_default(), 1);
        self.files.insert(
            index,
            File {
                directory,
                name,
                md5: None,
                source: None,
            },
        );
        Ok(())
    }
    pub(super) fn loc(
        &mut self,
        file: u32,
        row: u32,
        column: u32,
        prologue: bool,
        section: usize,
        assembly: &Assembly,
    ) -> Result<(), String> {
        if !data::is_code(assembly, section) {
            return Err(".loc requires an executable section".into());
        }
        self.row(Row {
            section,
            address: data::position(assembly, section),
            file,
            line: row,
            column,
            flags: if prologue { PROLOGUE_END } else { 0 },
            isa: 0,
            discriminator: 0,
        })
    }
    fn check_root_file(&self, file: u32) -> Result<(), String> {
        if file == 0 && self.root.is_none() {
            return Err(".loc file number must be at least one without .file 0".into());
        }
        Ok(())
    }

    fn row(&mut self, mut row: Row) -> Result<(), String> {
        self.check_root_file(row.file)?;
        if row.file != 0 && !self.files.contains_key(&row.file) {
            if self.folded.contains(&row.file) {
                return Err(format!(
                    ".loc references file {}, which matched the .file 0 root file and, as in LLVM, was not allocated; use file 0",
                    row.file
                ));
            }
            return Err(".loc references undeclared file".into());
        }
        if self.is_stmt {
            row.flags |= IS_STMT;
        }
        self.rows.push(row);
        Ok(())
    }
    pub(super) fn cfi(
        &mut self,
        cfi: &keel_asm_ir::Cfi,
        section: usize,
        address: u64,
        line: usize,
    ) -> Result<(), String> {
        use keel_asm_ir::Cfi as C;
        if self
            .active
            .as_ref()
            .is_some_and(|frame| frame.section != section)
        {
            return Err("CFI procedure cannot span sections".into());
        }
        match cfi {
            C::Start => {
                if self.active.is_some() {
                    return Err("invalid or nested .cfi_startproc".into());
                }
                self.active = Some(ActiveFrame {
                    section,
                    start: address,
                    line,
                    saved: 0,
                    personality: None,
                    lsda: None,
                });
                return Ok(());
            }
            C::End => {
                let frame = self
                    .active
                    .take()
                    .ok_or(".cfi_endproc without .cfi_startproc")?;
                if frame.saved != 0 {
                    return Err("unbalanced CFI state stack".into());
                }
                let encoding =
                    compact::encoding(&self.rules, frame.personality, self.personalities);
                // Compact unwind needs no DWARF instructions. Keep only the
                // events of procedures that will need an FDE.
                let events: &[_] = if encoding.is_some() {
                    &[]
                } else {
                    self.arena.alloc_slice_copy(&self.events)
                };
                self.events.clear();
                self.rules.clear();
                self.frames.push(Frame {
                    section: frame.section,
                    start: frame.start,
                    end: address,
                    line: frame.line,
                    events,
                    encoding,
                    personality: frame.personality,
                    lsda: frame.lsda,
                });
                return Ok(());
            }
            _ => {}
        }
        let frame = self
            .active
            .as_mut()
            .ok_or("CFI directive outside a procedure")?;
        let (event, rule) = match cfi {
            C::Personality(name) | C::Lsda(name) => {
                keel_asm_ir::macho::validate_symbol(name)?;
                let slot = if matches!(cfi, C::Personality(_)) {
                    &mut frame.personality
                } else {
                    &mut frame.lsda
                };
                if slot.replace(self.arena.alloc_str(name)).is_some() {
                    return Err(format!(
                        "duplicate {}",
                        if matches!(cfi, C::Personality(_)) {
                            ".cfi_personality"
                        } else {
                            ".cfi_lsda"
                        }
                    ));
                }
                return Ok(());
            }
            C::DefCfaOffset(offset) => (
                Event::Rule(FrameRule::CfaOffset((*offset).into())),
                Rule::CfaOffset(*offset),
            ),
            C::DefCfaRegister(register) => {
                if *register > 95 {
                    return Err("invalid CFI register".into());
                }
                (Event::Rule(FrameRule::CfaRegister(*register)), Rule::Other)
            }
            C::DefCfa { register, offset } => {
                if *register > 95 {
                    return Err("invalid CFI register".into());
                }
                (
                    Event::Rule(FrameRule::Cfa(*register, (*offset).into())),
                    Rule::Cfa(u64::from(*register), *offset),
                )
            }
            C::Restore(register) => {
                if *register > 95 {
                    return Err("invalid CFI register".into());
                }
                (Event::Rule(FrameRule::Restore(*register)), Rule::Other)
            }
            C::Offset { register, offset } => {
                if *register > 95 {
                    return Err("invalid CFI register".into());
                }
                if *offset > 0 || offset % 8 != 0 {
                    return Err("CFI offset must be a nonpositive multiple of 8".into());
                }
                (
                    Event::Rule(FrameRule::Save(
                        *register,
                        (offset.unsigned_abs() / 8).into(),
                    )),
                    Rule::Offset(u64::from(*register), *offset),
                )
            }
            _ => unreachable!(),
        };
        self.rules.push(rule);
        self.events.push((address, event));
        Ok(())
    }
    pub(super) fn directive(
        &mut self,
        op: &str,
        operands: &'a str,
        section: usize,
        address: u64,
        line: usize,
    ) -> Result<bool, String> {
        if op == ".file" {
            let dwarf_line::FileDirective {
                index,
                directory,
                name,
                md5,
                source,
            } = dwarf_line::parse_file(Format::MachO, operands)?;
            if index == 0 {
                self.root(directory, name, md5, source)?;
            } else if self.root.is_some() {
                self.file5(index, directory, name, md5, source)?;
            } else if md5.is_some() || source.is_some() {
                return Err(".file md5/source operands require DWARF 5 line tables; declare the root file with .file 0 first".into());
            } else {
                self.file_in(index, directory, name)?;
            }
            return Ok(true);
        }
        if op == ".loc" {
            let (row, is_stmt, _) =
                dwarf_line::location(Format::MachO, operands, section, address, |file| {
                    self.check_root_file(file)
                })?;
            if let Some(is_stmt) = is_stmt {
                self.is_stmt = is_stmt;
            }
            self.row(row)?;
            return Ok(true);
        }
        if !op.starts_with(".cfi_") {
            return Ok(false);
        }
        use keel_asm_ir::Cfi as C;
        if op == ".cfi_startproc" || op == ".cfi_endproc" {
            if !operands.is_empty() {
                return Err(format!("{op} takes no operands"));
            }
            self.cfi(
                &if op == ".cfi_startproc" {
                    C::Start
                } else {
                    C::End
                },
                section,
                address,
                line,
            )?;
            return Ok(true);
        }
        let args: Vec<_> = super::memory::operands(operands)?
            .iter()
            .copied()
            .filter(|s| !s.is_empty())
            .collect();
        let typed = match (op, args.as_slice()) {
            (".cfi_personality", [encoding, name]) | (".cfi_lsda", [encoding, name]) => {
                let personality = op == ".cfi_personality";
                let expected = if personality { 155 } else { 16 };
                if super::unsigned(encoding, 255)? != expected {
                    return Err(format!("{op} currently requires encoding {expected}"));
                }
                let name = super::macho_symbol(name, self.arena)?;
                Some(if personality {
                    C::Personality(name.into())
                } else {
                    C::Lsda(name.into())
                })
            }
            (".cfi_def_cfa", [r, n]) => Some(C::DefCfa {
                register: dwarf_register(r)?,
                offset: n.parse().map_err(|_| "invalid CFA offset")?,
            }),
            (".cfi_offset", [r, n]) => Some(C::Offset {
                register: dwarf_register(r)?,
                offset: n.parse().map_err(|_| "invalid saved-register offset")?,
            }),
            _ => None,
        };
        if let Some(cfi) = typed {
            self.cfi(&cfi, section, address, line)?;
            return Ok(true);
        }
        let frame = self
            .active
            .as_mut()
            .ok_or("CFI directive outside a procedure")?;
        if frame.section != section {
            return Err("CFI procedure cannot span sections".into());
        }
        let mut rule = Rule::Other;
        let event = match (op, args.as_slice()) {
            (".cfi_def_cfa_register", [r]) => {
                Event::Rule(FrameRule::CfaRegister(dwarf_register(r)?))
            }
            (".cfi_def_cfa_offset", [n]) => {
                let n: u64 = n.parse().map_err(|_| "invalid CFA offset")?;
                rule = Rule::CfaOffset(n);
                Event::Rule(FrameRule::CfaOffset(n.into()))
            }
            (".cfi_restore", [r]) => Event::Rule(FrameRule::Restore(dwarf_register(r)?)),
            (".cfi_same_value", [r]) => Event::Rule(FrameRule::SameValue(dwarf_register(r)?)),
            (".cfi_undefined", [r]) => Event::Rule(FrameRule::Undefined(dwarf_register(r)?)),
            (".cfi_negate_ra_state", []) => {
                // DW_CFA_AARCH64_negate_ra_state. Rule::Other keeps the
                // signed return-address state in DWARF instead of discarding
                // it through compact-unwind selection.
                Event::Byte(0x2d)
            }
            (".cfi_remember_state", []) => {
                frame.saved += 1;
                Event::Byte(0x0a)
            }
            (".cfi_restore_state", []) => {
                if frame.saved == 0 {
                    return Err("CFI state stack underflow".into());
                }
                frame.saved -= 1;
                Event::Byte(0x0b)
            }
            _ => return Err(format!("unsupported CFI directive or operands `{op}`")),
        };
        self.rules.push(rule);
        self.events.push((address, event));
        Ok(true)
    }
    pub(super) fn finish(
        self,
        a: &mut Assembly,
        labels: &mut super::Labels<'a>,
        prefix: &str,
    ) -> Result<(), Error> {
        if let Some(frame) = self.active {
            return Err(Error::new(frame.line, "unterminated .cfi_startproc"));
        }
        let mut references = References {
            arena: self.arena,
            labels,
            prefix,
            counter: 0,
        };
        if !self.frames.is_empty() {
            if a.sections
                .iter()
                .any(|s| s.segment == "__TEXT" && s.name == "__eh_frame" && s.size() != 0)
            {
                return Err(Error::new(
                    0,
                    "cannot mix CFI with explicit __eh_frame contents",
                ));
            }
            // Darwin's linker builds its runtime unwind index from these
            // entries. DWARF mode asks it to find the corresponding FDE.
            let compact = data::select(a, "__LD", "__compact_unwind", SectionKind::Debug)
                .map_err(|s| Error::new(0, s))?;
            if a.sections[compact - 1].size() != 0 {
                return Err(Error::new(
                    0,
                    "cannot mix CFI with explicit compact unwind contents",
                ));
            }
            a.sections[compact - 1].alignment = 3;
            let mut index = Vec::with_capacity(self.frames.len() * 32);
            for frame in &self.frames {
                references.address(
                    &mut index,
                    compact,
                    Location {
                        section: frame.section,
                        offset: frame.start,
                    },
                    false,
                    a,
                );
                let length = u32::try_from(frame.end - frame.start).map_err(|_| {
                    Error::new(frame.line, "unwind function length exceeds 32 bits")
                })?;
                index.extend_from_slice(&length.to_le_bytes());
                let encoding = frame
                    .encoding
                    .map(|e| e | if frame.lsda.is_some() { 0x4000_0000 } else { 0 })
                    .unwrap_or(0x0300_0000);
                index.extend_from_slice(&encoding.to_le_bytes());
                if encoding & 0x0f00_0000 != 0x0300_0000 {
                    if let Some(personality) = &frame.personality {
                        references.symbol(&mut index, compact, personality.to_string(), false, a);
                    } else {
                        index.extend_from_slice(&[0; 8]);
                    }
                    if let Some(lsda) = &frame.lsda {
                        references.symbol(&mut index, compact, lsda.to_string(), false, a);
                    } else {
                        index.extend_from_slice(&[0; 8]);
                    }
                } else {
                    index.extend_from_slice(&[0; 16]);
                }
            }
            a.sections[compact - 1].contents = crate::SectionContents::Bytes(index);
            if self.frames.iter().any(|frame| frame.encoding.is_none()) {
                let section = data::select(a, "__TEXT", "__eh_frame", SectionKind::EhFrame)
                    .map_err(|s| Error::new(0, s))?;
                a.sections[section - 1].alignment = 3;
                let mut bytes = Vec::new();
                let mut cies = BTreeMap::new();
                for frame in self.frames {
                    if frame.encoding.is_some() {
                        continue;
                    }
                    let key = (frame.personality, frame.lsda.is_some());
                    let cie = if let Some(cie) = cies.get(&key) {
                        *cie
                    } else {
                        let cie = bytes.len();
                        let slot = dwarf_frame::append_cie(
                            &mut bytes,
                            dwarf_frame::Target::Aarch64MachO,
                            frame.personality.is_some(),
                            frame.lsda.is_some(),
                        );
                        if let Some((personality, offset)) = frame.personality.zip(slot) {
                            a.relocations.push(Relocation {
                                section,
                                size: 4,
                                subtract_symbol: None,
                                offset: offset as u32,
                                symbol: personality.to_string(),
                                kind: RelocationKind::PointerToGot,
                                addend: 0,
                            });
                        }
                        cies.insert(key, cie);
                        cie
                    };
                    let start = bytes.len();
                    bytes.extend_from_slice(&[0; 4]);
                    bytes.extend_from_slice(&((start + 4 - cie) as u32).to_le_bytes());
                    references.address(
                        &mut bytes,
                        section,
                        Location {
                            section: frame.section,
                            offset: frame.start,
                        },
                        true,
                        a,
                    );
                    bytes.extend_from_slice(&(frame.end - frame.start).to_le_bytes());
                    bytes.push(if frame.lsda.is_some() { 8 } else { 0 });
                    if let Some(lsda) = &frame.lsda {
                        references.symbol(&mut bytes, section, lsda.to_string(), true, a);
                    }
                    let mut position = frame.start;
                    for &(address, event) in frame.events {
                        let delta = address - position;
                        advance(delta, &mut bytes)
                            .map_err(|message| Error::new(frame.line, message))?;
                        event.emit(&mut bytes);
                        position = address;
                    }
                    while bytes.len() % 8 != 0 {
                        bytes.push(0);
                    }
                    let len = (bytes.len() - start - 4) as u32;
                    bytes[start..start + 4].copy_from_slice(&len.to_le_bytes());
                }
                a.sections[section - 1].contents = crate::SectionContents::Bytes(bytes);
            }
        }
        // LLVM emits a DWARF 5 table, possibly without rows, whenever a file
        // table exists; the DWARF 4 table keeps Keel's rows-only behavior.
        if self.root.is_none() && self.rows.is_empty() {
            return Ok(());
        }
        if self.files.keys().copied().ne(1..=self.files.len() as u32) {
            return Err(Error::new(
                0,
                "DWARF file numbers must be contiguous starting at 1",
            ));
        }
        let section = data::select(a, "__DWARF", "__debug_line", SectionKind::Debug)
            .map_err(|s| Error::new(0, s))?;
        if a.sections[section - 1].size() != 0 {
            return Err(Error::new(
                0,
                "cannot mix .loc with explicit __debug_line contents",
            ));
        }
        let (mut bytes, length_at) = dwarf_line::header(self.root.is_some());
        if let Some((compilation, root)) = &self.root {
            tables5(
                a,
                compilation,
                root,
                &self.directories,
                &self.files,
                self.source,
                &mut bytes,
            )?;
        } else {
            dwarf_line::v4_tables(
                &mut bytes,
                &self.directories,
                self.files.values().map(|f| (&f.name[..], f.directory)),
            );
        }
        let len = (bytes.len() - length_at - 4) as u32;
        bytes[length_at..length_at + 4].copy_from_slice(&len.to_le_bytes());
        dwarf_line::sequences(
            &mut bytes,
            self.rows,
            Format::MachO,
            |bytes, code_section| {
                references.address(
                    bytes,
                    section,
                    Location {
                        section: code_section,
                        offset: 0,
                    },
                    false,
                    a,
                );
                if code_section == 0 {
                    a.text.len() as u64
                } else {
                    a.sections[code_section - 1].size()
                }
            },
        )
        .map_err(|message| Error::new(0, message))?;
        let len = (bytes.len() - 4) as u32;
        bytes[..4].copy_from_slice(&len.to_le_bytes());
        a.sections[section - 1].contents = crate::SectionContents::Bytes(bytes);
        Ok(())
    }
}
/// DWARF 5 directory and file-name tables in LLVM's layout: every path
/// (and embedded source) is a `DW_FORM_line_strp` offset into
/// `__debug_line_str`, which on Mach-O needs no relocation. Strings are
/// deduplicated in first-use order; any explicit contents come first.
fn tables5(
    a: &mut Assembly,
    compilation: &[u8],
    root: &File,
    directories: &[Vec<u8>],
    files: &BTreeMap<u32, File>,
    source: bool,
    bytes: &mut Vec<u8>,
) -> Result<(), Error> {
    let section = data::select(a, "__DWARF", "__debug_line_str", SectionKind::Debug)
        .map_err(|s| Error::new(0, s))?;
    let crate::SectionContents::Bytes(table) = &mut a.sections[section - 1].contents else {
        unreachable!("debug sections are file-backed");
    };
    let mut offsets = StringOffsets::default();
    dwarf_line::v5_tables(
        bytes,
        Some(compilation),
        directories,
        root,
        files,
        source,
        |text, bytes| {
            let offset = u32::try_from(offsets.intern(table, text))
                .map_err(|_| Error::new(0, "__debug_line_str exceeds 32 bits"))?;
            bytes.extend_from_slice(&offset.to_le_bytes());
            Ok(())
        },
    )
}

/// Synthetic labels let the existing Mach-O difference relocation machinery
/// represent PC-relative native-width pointers without inventing a new kind.
struct References<'a, 'b> {
    arena: &'a Bump,
    labels: &'b mut super::Labels<'a>,
    prefix: &'b str,
    counter: usize,
}
impl References<'_, '_> {
    fn name(&mut self) -> String {
        let name = format!("{}ref{}", self.prefix, self.counter);
        self.counter += 1;
        name
    }
    fn address(
        &mut self,
        bytes: &mut Vec<u8>,
        section: usize,
        target: Location,
        relative: bool,
        a: &mut Assembly,
    ) {
        let name = self.name();
        self.labels.insert(self.arena.alloc_str(&name), target);
        self.symbol(bytes, section, name, relative, a);
    }
    fn symbol(
        &mut self,
        bytes: &mut Vec<u8>,
        section: usize,
        symbol: String,
        relative: bool,
        a: &mut Assembly,
    ) {
        let subtract_symbol = if relative {
            let name = self.name();
            self.labels.insert(
                self.arena.alloc_str(&name),
                Location {
                    section,
                    offset: bytes.len() as u64,
                },
            );
            Some(name)
        } else {
            None
        };
        a.relocations.push(Relocation {
            section,
            size: 8,
            subtract_symbol,
            offset: bytes.len() as u32,
            symbol,
            kind: RelocationKind::Unsigned,
            addend: 0,
        });
        bytes.extend_from_slice(&[0; 8]);
    }
}

#[cfg(test)]
mod tests {
    use super::advance;

    #[test]
    fn cfi_advances_use_the_narrowest_operand_and_reject_overflow() {
        for (delta, expected) in [
            (0, vec![]),
            (1, vec![0x41]),
            (63, vec![0x7f]),
            (64, vec![0x02, 64]),
            (255, vec![0x02, 255]),
            (256, vec![0x03, 0, 1]),
            (65535, vec![0x03, 255, 255]),
            (65536, vec![0x04, 0, 0, 1, 0]),
            (u32::MAX as u64, vec![0x04, 255, 255, 255, 255]),
        ] {
            let mut bytes = Vec::new();
            advance(delta, &mut bytes).unwrap();
            assert_eq!(bytes, expected, "delta {delta}");
        }
        let mut bytes = Vec::new();
        assert_eq!(
            advance(u32::MAX as u64 + 1, &mut bytes),
            Err("CFI address advance exceeds 32 bits")
        );
        assert!(bytes.is_empty());
    }
}
