use keel_asm_ir::aarch64::CONDITION_NAMES;
use keel_asm_ir::{Instruction, Item, Program, macho};
use std::fmt::{self, Write};

use super::native::{self, Arg};

/// A label or branch target, written straight into text; only a structured
/// program needs it as a string of its own.
#[derive(Clone, Copy)]
pub(super) enum Name<'a> {
    /// `{prefix}{function}_block{n}`.
    Block(&'a str, &'a str, keel_ir::Block),
    /// `_{name}`, the symbol of a C name.
    Symbol(&'a str),
    Text(&'a str),
}
impl Name<'_> {
    fn write(self, out: &mut crate::text::Text, macho_output: bool) {
        if macho_output {
            match self {
                Self::Text(name) => {
                    macho::write_symbol(out, name).unwrap();
                    return;
                }
                Self::Block(_, name, _) | Self::Symbol(name) if !macho::is_bare_symbol(name) => {
                    macho::write_symbol(out, &self.to_owned()).unwrap();
                    return;
                }
                _ => {}
            }
        }
        match self {
            Self::Block(prefix, function, block) => {
                use keel_ir::EntityRef;
                out.push_str(prefix);
                out.push_str(function);
                crate::text::write_decimal(out, "_block", block.index() as i128).unwrap();
            }
            Self::Symbol(name) => {
                out.push('_');
                out.push_str(name);
            }
            Self::Text(text) => out.push_str(text),
        }
    }
    fn to_owned(self) -> String {
        match self {
            Self::Block(prefix, function, block) => {
                crate::text::block_label(prefix, function, block)
            }
            Self::Symbol(name) => ["_", name].concat(),
            Self::Text(text) => text.to_owned(),
        }
    }
}

pub(super) fn register_copy(dst: u8, src: u8) -> Instruction {
    use keel_asm_ir::{FieldId as F, Opcode};
    super::native::instruction(
        Opcode::ORR_64_log_shift,
        [
            (F::Rd, dst.into()),
            (F::Rn, 31),
            (F::Rm, src.into()),
            (F::shift, 0),
            (F::imm6, 0),
        ],
    )
}

/// Compiler instructions and metadata have typed emission paths. Only explicit
/// user inline assembly is permitted to enter a structured program as text.
pub(crate) enum Output {
    Text(crate::text::Text),
    ElfText(crate::text::Text),
    Structured(Program),
}
impl Output {
    pub(super) fn new(structured: bool) -> Self {
        if structured {
            Self::Structured(Program::new())
        } else {
            Self::Text(Default::default())
        }
    }
    pub(super) fn structured(&self) -> bool {
        matches!(self, Self::Structured(_))
    }
    /// The structured program so far, leaving this output empty.
    pub(super) fn take_program(&mut self) -> Option<Program> {
        match self {
            Self::Structured(program) => Some(std::mem::take(program)),
            Self::Text(_) | Self::ElfText(_) => None,
        }
    }
    pub(super) fn position(&self) -> usize {
        match self {
            Self::Text(out) | Self::ElfText(out) => out.len(),
            Self::Structured(out) => out.items.len(),
        }
    }
    pub(super) fn copy_outline_instruction(
        &mut self,
        source: &Self,
        range: std::ops::Range<usize>,
    ) {
        match (self, source) {
            (Self::Text(out), Self::Text(text)) => out.push_str(&text[range]),
            (Self::Structured(out), Self::Structured(program)) => {
                let [item @ Item::Instruction(_)] = &program.items[range] else {
                    unreachable!("an outline step is one native instruction");
                };
                out.items.push(item.clone());
            }
            _ => unreachable!("outlining keeps the source output format"),
        }
    }
    pub(super) fn register_copy(&mut self, dst: u8, src: u8) {
        use super::native::{self, Piece::*};
        self.native(
            || register_copy(dst, src),
            |out| {
                native::write_pieces(
                    out,
                    &[Text("mov\t"), Class('x', dst), Text(", "), Class('x', src)],
                )
            },
        );
    }
    pub(super) fn push_str(&mut self, text: &str) {
        self.write_str(text).unwrap();
    }
    pub(super) fn inline_assembly(&mut self, text: &str) {
        let precise = std::env::var_os("KEEL_AARCH64_PRECISE_BRANCHES").is_some();
        let mut normalized = String::new();
        if precise {
            normalized.push_str("\t; keel-inline-boundary\n");
        }
        for line in text.lines() {
            let line = line.trim();
            // A user comment cannot end the relaxer's opaque inline range.
            let line = if precise && line == "; keel-inline-boundary" {
                "; user: keel-inline-boundary"
            } else {
                line
            };
            writeln!(normalized, "\t{line}").unwrap();
        }
        if precise {
            normalized.push_str("\t; keel-inline-boundary\n");
        }
        match self {
            Self::Text(out) | Self::ElfText(out) => out.push_str(&normalized),
            Self::Structured(out) => out.text(&normalized),
        }
    }
    pub(super) fn native(
        &mut self,
        instruction: impl FnOnce() -> Instruction,
        text: impl FnOnce(&mut crate::text::Text) -> fmt::Result,
    ) {
        match self {
            Self::Text(out) | Self::ElfText(out) => {
                out.push('\t');
                text(out).unwrap();
                out.push('\n');
            }
            Self::Structured(out) => out.instruction(instruction()),
        }
    }

    pub(super) fn machine(&mut self, op: &str, args: &[Arg]) {
        self.native(
            || native::lower(op, args),
            |out| native::write_operation(out, op, args),
        );
    }
    pub(super) fn label(&mut self, label: String) {
        let macho_output = matches!(self, Self::Text(_));
        match self {
            Self::Text(out) | Self::ElfText(out) => {
                write_symbol(out, &label, macho_output);
                out.push_str(":\n");
            }
            Self::Structured(out) => out.label(label),
        }
    }
    pub(super) fn branch(&mut self, link: bool, target: String) {
        let macho_output = matches!(self, Self::Text(_));
        match self {
            Self::Text(out) | Self::ElfText(out) => {
                out.push_str(if link { "\tbl\t" } else { "\tb\t" });
                write_symbol(out, &target, macho_output);
                out.push('\n');
            }
            Self::Structured(out) => out.branch(link, target),
        }
    }
    /// [`Self::label`] by name.
    pub(super) fn label_name(&mut self, name: Name<'_>) {
        let macho_output = matches!(self, Self::Text(_));
        match self {
            Self::Text(out) | Self::ElfText(out) => {
                name.write(out, macho_output);
                out.push_str(":\n");
            }
            Self::Structured(out) => out.label(name.to_owned()),
        }
    }
    /// [`Self::branch`] by name.
    pub(super) fn branch_name(&mut self, link: bool, target: Name<'_>) {
        let macho_output = matches!(self, Self::Text(_));
        match self {
            Self::Text(out) | Self::ElfText(out) => {
                out.push_str(if link { "\tbl\t" } else { "\tb\t" });
                target.write(out, macho_output);
                out.push('\n');
            }
            Self::Structured(out) => out.branch(link, target.to_owned()),
        }
    }
    /// A conditional branch: [`keel_asm_ir::SymbolicInstruction::Conditional`].
    pub(super) fn conditional(&mut self, condition: u8, target: Name<'_>) {
        let macho_output = matches!(self, Self::Text(_));
        match self {
            Self::Text(out) | Self::ElfText(out) => {
                out.push_str("\tb.");
                out.push_str(CONDITION_NAMES[condition as usize]);
                out.push('\t');
                target.write(out, macho_output);
                out.push('\n');
            }
            Self::Structured(out) => out.items.push(Item::Symbolic(
                keel_asm_ir::SymbolicInstruction::Conditional {
                    condition,
                    target: target.to_owned(),
                },
            )),
        }
    }
    /// `cbz` or `cbnz`: [`keel_asm_ir::SymbolicInstruction::Compare`].
    pub(super) fn compare_branch(
        &mut self,
        register: u8,
        is64: bool,
        nonzero: bool,
        target: Name<'_>,
    ) {
        let macho_output = matches!(self, Self::Text(_));
        match self {
            Self::Text(out) | Self::ElfText(out) => {
                out.push_str(if nonzero { "\tcbnz\t" } else { "\tcbz\t" });
                out.push(if is64 { 'x' } else { 'w' });
                crate::text::write_decimal(out, "", register.into()).unwrap();
                out.push_str(", ");
                target.write(out, macho_output);
                out.push('\n');
            }
            Self::Structured(out) => {
                out.items
                    .push(Item::Symbolic(keel_asm_ir::SymbolicInstruction::Compare {
                        register,
                        is64,
                        nonzero,
                        target: target.to_owned(),
                    }))
            }
        }
    }
    pub(super) fn test_bit_branch(
        &mut self,
        register: u8,
        bit: u8,
        nonzero: bool,
        target: Name<'_>,
    ) {
        self.symbolic(keel_asm_ir::SymbolicInstruction::TestBit {
            register,
            bit,
            nonzero,
            target: target.to_owned(),
        });
    }
    pub(super) fn symbolic(&mut self, s: keel_asm_ir::SymbolicInstruction) {
        match self {
            Self::Text(out) => write_symbolic(out, &s),
            Self::ElfText(out) => write_elf_symbolic(out, &s),
            Self::Structured(out) => out.items.push(Item::Symbolic(s)),
        }
    }
    /// Continue `module`'s text in place instead of building the function in
    /// its own string and copying it over. Gives where the function begins.
    /// Structured functions keep their own program until [`Self::end_function`].
    pub(super) fn begin_function(&mut self, module: &mut Self) -> usize {
        if let (Self::Text(own), Self::Text(text)) | (Self::ElfText(own), Self::ElfText(text)) =
            (&mut *self, module)
        {
            debug_assert!(own.is_empty());
            std::mem::swap(own, text);
            return own.len();
        }
        0
    }
    /// Hands the module's output, now ending with this function, back.
    pub(super) fn end_function(self, module: &mut Self) {
        match (self, module) {
            (Self::Text(own), Self::Text(text)) | (Self::ElfText(own), Self::ElfText(text)) => {
                *text = own
            }
            (own, module) => module.append(own),
        }
    }
    pub(super) fn append(&mut self, other: Self) {
        match (self, other) {
            (Self::Text(out), Self::Text(other)) | (Self::ElfText(out), Self::ElfText(other)) => {
                out.push_str(&other)
            }
            (Self::Structured(out), Self::Structured(other)) => out.append(other),

            _ => unreachable!("structured output cannot be implicitly serialized"),
        }
    }

    /// Apply ordered, disjoint edits in the output's own position units.
    pub(super) fn rewrite<T>(
        self,
        edits: impl IntoIterator<Item = (std::ops::Range<usize>, T)>,
        mut emit: impl FnMut(&mut Self, T),
    ) -> Self {
        let mut result = Self::new(self.structured());
        let mut position = 0;
        match self {
            Self::Text(text) => {
                for (range, edit) in edits {
                    result.push_str(&text[position..range.start]);
                    emit(&mut result, edit);
                    position = range.end;
                }
                result.push_str(&text[position..]);
            }
            Self::Structured(program) => {
                let mut items = program.items.into_iter();
                for (range, edit) in edits {
                    let Self::Structured(out) = &mut result else {
                        unreachable!()
                    };
                    out.items
                        .extend(items.by_ref().take(range.start - position));
                    emit(&mut result, edit);
                    items.by_ref().take(range.len()).for_each(drop);
                    position = range.end;
                }
                let Self::Structured(out) = &mut result else {
                    unreachable!()
                };
                out.items.extend(items);
            }
            Self::ElfText(_) => unreachable!("edits are recorded for Darwin output"),
        }
        result
    }
    /// Hand everything so far to an incremental consumer.
    pub(super) fn flush(&mut self, sink: &mut crate::emission::Sink<'_>) {
        use crate::emission::Sink;
        match (sink, self) {
            (sink @ (Sink::Program(_) | Sink::Mapped(_)), Self::Structured(program)) => {
                sink.program(std::mem::take(program))
            }
            (Sink::Text(sink), Self::Text(text) | Self::ElfText(text)) => {
                sink(text);
                text.clear();
            }
            _ => {}
        }
    }
    /// Relaxes the function's branches; text before `start` is not its own.
    /// New labels start with `local`.
    pub(super) fn relax(&mut self, local: &str, start: usize, test_bits: bool) {
        if let Self::Text(text) | Self::ElfText(text) = self {
            super::relax_branches(text, start, local, test_bits);
            return;
        }
        if test_bits || std::env::var_os("KEEL_AARCH64_PRECISE_BRANCHES").is_some() {
            let Self::Structured(program) = self else {
                unreachable!()
            };
            precise::relax_program(program, local);
            return;
        }
        if !self.needs_relaxation() {
            return;
        }
        let Self::Structured(program) = self else {
            unreachable!()
        };
        let mut n = 0;
        let mut items = Vec::with_capacity(program.items.len());
        for item in std::mem::take(&mut program.items) {
            match item {
                Item::Symbolic(s)
                    if matches!(
                        s,
                        keel_asm_ir::SymbolicInstruction::Conditional { .. }
                            | keel_asm_ir::SymbolicInstruction::Compare { .. }
                    ) =>
                {
                    let near = format!("{local}_near{n}");
                    n += 1;
                    let inverse = s.inverted_to(near.clone()).unwrap();
                    let target = s.target().to_owned();
                    items.push(Item::Symbolic(inverse));
                    items.push(Item::Branch {
                        link: false,
                        target,
                    });
                    items.push(Item::Label(near));
                }
                Item::Symbolic(keel_asm_ir::SymbolicInstruction::Address { register, target }) => {
                    items.extend(page_address(register, target));
                }
                Item::Text(mut text) => {
                    super::relax_text(&mut text, local, &mut n);
                    items.push(Item::Text(text));
                }
                other => items.push(other),
            }
        }
        program.items = items;
    }
    fn needs_relaxation(&self) -> bool {
        let Self::Structured(program) = self else {
            return false;
        };
        let instructions = program
            .items
            .iter()
            .map(|item| match item {
                Item::Instruction(_)
                | Item::X86Instruction(_)
                | Item::Symbolic(_)
                | Item::Branch { .. } => 1,
                Item::Label(_) | Item::X86Source(_) => 0,
                Item::Directive(keel_asm_ir::Directive::Integer { width, .. }) => {
                    usize::from(*width).div_ceil(4)
                }
                Item::Directive(keel_asm_ir::Directive::Bytes(b)) => b.len().div_ceil(4),
                Item::Directive(keel_asm_ir::Directive::Space(n)) => (*n as usize).div_ceil(4),
                Item::Directive(_) => 0,
                Item::Text(s) => s
                    .lines()
                    .filter(|l| l.starts_with('\t') && !l.starts_with("\t;"))
                    .filter(|l| !l.starts_with("\t.") || l.starts_with("\t.long"))
                    .count(),
            })
            .sum::<usize>();
        instructions >= super::COND_BRANCH_RANGE / 4
    }
}
/// The structured form of [`super::page_address`].
fn page_address(register: u8, target: String) -> [Item; 2] {
    use keel_asm_ir::{PageKind, SymbolicInstruction as S};
    [
        Item::Symbolic(S::PageAddress {
            register,
            kind: PageKind::Direct,
            target: target.clone(),
        }),
        Item::Symbolic(S::PageOffset {
            register,
            base: register,
            load: false,
            kind: PageKind::Direct,
            target,
        }),
    ]
}
/// Exactly the `Display` text of `s` and a newline, without `fmt::write`.
fn write_symbolic(out: &mut crate::text::Text, s: &keel_asm_ir::SymbolicInstruction) {
    use keel_asm_ir::{PageKind, SymbolicInstruction as S};
    let suffix = |kind: PageKind, offset| match (kind, offset) {
        (PageKind::Direct, false) => "@PAGE",
        (PageKind::Direct, true) => "@PAGEOFF",
        (PageKind::Got, false) => "@GOTPAGE",
        (PageKind::Got, true) => "@GOTPAGEOFF",
        (PageKind::ThreadLocal, false) => "@TLVPPAGE",
        (PageKind::ThreadLocal, true) => "@TLVPPAGEOFF",
    };
    let x = |out: &mut crate::text::Text, register: u8| {
        crate::text::write_decimal(out, "x", register.into()).unwrap();
    };
    out.push('\t');
    match s {
        S::Conditional { condition, target } => {
            out.push_str("b.");
            out.push_str(CONDITION_NAMES[*condition as usize]);
            out.push('\t');
            macho::write_symbol(out, target).unwrap();
        }
        S::Compare {
            register,
            is64,
            nonzero,
            target,
        } => {
            out.push_str(if *nonzero { "cbnz\t" } else { "cbz\t" });
            out.push(if *is64 { 'x' } else { 'w' });
            crate::text::write_decimal(out, "", (*register).into()).unwrap();
            out.push_str(", ");
            macho::write_symbol(out, target).unwrap();
        }
        S::TestBit { .. } => write!(out, "{s}").unwrap(),
        S::Address { register, target } => {
            out.push_str("adr\t");
            x(out, *register);
            out.push_str(", ");
            macho::write_symbol(out, target).unwrap();
        }
        S::PageAddress {
            register,
            kind,
            target,
        } => {
            out.push_str("adrp\t");
            x(out, *register);
            out.push_str(", ");
            macho::write_symbol(out, target).unwrap();
            out.push_str(suffix(*kind, false));
        }
        S::PageOffset {
            register,
            base,
            load,
            kind,
            target,
        } => {
            out.push_str(if *load { "ldr\t" } else { "add\t" });
            x(out, *register);
            out.push_str(if *load { ", [" } else { ", " });
            x(out, *base);
            out.push_str(", ");
            macho::write_symbol(out, target).unwrap();
            out.push_str(suffix(*kind, true));
            if *load {
                out.push(']');
            }
        }
    }
    out.push('\n');
}

impl Write for Output {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        match self {
            Self::Text(s) | Self::ElfText(s) => s.push_str(text),
            Self::Structured(_) => panic!("compiler-generated text must use a typed emission path"),
        }
        Ok(())
    }
    fn write_char(&mut self, c: char) -> fmt::Result {
        match self {
            Self::Text(s) | Self::ElfText(s) => s.push(c),
            Self::Structured(_) => panic!("compiler-generated text must use a typed emission path"),
        }
        Ok(())
    }
}

impl crate::metadata::Sink for Output {
    fn directive(&mut self, d: keel_asm_ir::Directive) {
        let macho_output = matches!(self, Self::Text(_));
        match self {
            Self::Text(text) | Self::ElfText(text) => {
                if !write_common_directive(text, &d, macho_output) {
                    text.push('\t');
                    if macho_output {
                        d.write_macho_to(text).unwrap();
                    } else {
                        d.write_to(text).unwrap();
                    }
                    text.push('\n');
                }
            }
            Self::Structured(p) => p.items.push(Item::Directive(d)),
        }
    }
    fn label(&mut self, name: String) {
        Output::label(self, name);
    }
    fn bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        match self {
            Self::Text(text) | Self::ElfText(text) => {
                crate::text::write_bytes(text, bytes);
                text.push('\n');
            }
            Self::Structured(p) => p.items.push(Item::Directive(keel_asm_ir::Directive::Bytes(
                bytes.to_vec(),
            ))),
        }
    }
}

/// Writes `\t{d}\n` without `fmt::write` for the directives functions and
/// data use most, and returns whether `d` was one of them.
fn write_symbol(out: &mut crate::text::Text, name: &str, macho_output: bool) {
    if macho_output {
        macho::write_symbol(out, name).unwrap();
    } else {
        out.push_str(name);
    }
}

fn write_common_directive(
    out: &mut crate::text::Text,
    d: &keel_asm_ir::Directive,
    macho_output: bool,
) -> bool {
    use crate::text::write_decimal;
    use keel_asm_ir::{Cfi, Directive as D};
    // The DWARF register numbering of `.cfi` directives.
    let register = |out: &mut crate::text::Text, r: u8| match r {
        0..=30 => write_decimal(out, "x", r.into()),
        64..=95 => write_decimal(out, "d", (r - 64).into()),
        _ => write_decimal(out, "", r.into()),
    };
    match d {
        D::Align(n) => write_decimal(out, "\t.p2align\t", (*n).into()),
        D::Global(name) => {
            out.push_str("\t.globl\t");
            write_symbol(out, name, macho_output);
            Ok(())
        }
        D::Space(n) => write_decimal(out, "\t.space\t", (*n).into()),
        D::Bytes(bytes) if !bytes.is_empty() => {
            crate::text::write_bytes(out, bytes);
            out.push('\n');
            return true;
        }
        D::Integer {
            width,
            expression,
            got: false,
        } => {
            out.push_str(match width {
                1 => "\t.byte\t",
                2 => "\t.short\t",
                4 => "\t.long\t",
                8 => "\t.quad\t",
                _ => return false,
            });
            match &expression.add {
                Some(add) => {
                    write_symbol(out, add, macho_output);
                    if let Some(sub) = &expression.subtract {
                        out.push('-');
                        write_symbol(out, sub, macho_output);
                    }
                    match expression.constant {
                        0 => Ok(()),
                        n if n > 0 => write_decimal(out, "+", n),
                        n => write_decimal(out, "", n),
                    }
                }
                None => write_decimal(out, "", expression.constant),
            }
        }
        D::Cfi(Cfi::Start) => {
            out.push_str("\t.cfi_startproc");
            Ok(())
        }
        D::Cfi(Cfi::End) => {
            out.push_str("\t.cfi_endproc");
            Ok(())
        }
        D::Cfi(Cfi::DefCfa {
            register: r,
            offset,
        }) => {
            out.push_str("\t.cfi_def_cfa ");
            register(out, *r).and_then(|()| write_decimal(out, ", ", (*offset).into()))
        }
        D::Cfi(Cfi::Offset {
            register: r,
            offset,
        }) => {
            out.push_str("\t.cfi_offset ");
            register(out, *r).and_then(|()| write_decimal(out, ", ", (*offset).into()))
        }
        _ => return false,
    }
    .unwrap();
    out.push('\n');
    true
}

fn write_elf_symbolic(out: &mut crate::text::Text, s: &keel_asm_ir::SymbolicInstruction) {
    use keel_asm_ir::{PageKind, SymbolicInstruction as S};
    match s {
        S::PageAddress {
            register,
            kind,
            target,
        } => writeln!(
            out,
            "\tadrp\tx{register}, {}{target}",
            match kind {
                PageKind::Got => ":got:",
                PageKind::ThreadLocal => ":gottprel:",
                _ => "",
            }
        )
        .unwrap(),
        S::PageOffset {
            register,
            base,
            load,
            kind,
            target,
        } => {
            let modifier = match kind {
                PageKind::Got => ":got_lo12:",
                PageKind::ThreadLocal => ":gottprel_lo12:",
                _ => ":lo12:",
            };
            if *load {
                writeln!(out, "\tldr\tx{register}, [x{base}, {modifier}{target}]").unwrap();
            } else {
                writeln!(out, "\tadd\tx{register}, x{base}, {modifier}{target}").unwrap();
            }
        }
        _ => {
            writeln!(out, "\t{s}").unwrap();
        }
    }
}

pub(super) mod precise;
