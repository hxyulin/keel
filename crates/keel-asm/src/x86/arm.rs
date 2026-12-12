//! A64 instructions sharing the ELF metadata, layout, DWARF and object writer.
use super::*;
use keel_asm_ir::{PageKind, SymbolicInstruction as S};

pub(super) fn tls_relocation(kind: u32) -> bool {
    use object::elf::*;
    matches!(
        kind,
        R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21
            | R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC
            | R_AARCH64_TLSLE_ADD_TPREL_HI12
            | R_AARCH64_TLSLE_ADD_TPREL_LO12_NC
    )
}

/// Map the x86-64 kinds that shared data directives record onto AArch64.
pub(super) fn relocation(kind: u32) -> Result<u32, String> {
    use object::elf::*;
    match kind {
        R_X86_64_64 => Ok(R_AARCH64_ABS64),
        R_X86_64_32 => Ok(R_AARCH64_ABS32),
        R_X86_64_16 => Ok(R_AARCH64_ABS16),
        R_X86_64_PC32 => Ok(R_AARCH64_PREL32),
        R_AARCH64_ABS64..=R_AARCH64_TLSLD_LDST128_DTPREL_LO12_NC => Ok(kind),
        _ => Err(format!("unsupported AArch64 ELF relocation {kind}")),
    }
}
pub(super) fn resolve(kind: u32, delta: i128, bytes: &mut [u8]) -> Result<(), String> {
    let (bits, scale, shift) = match kind {
        273 | 280 => (19, 2, 5),
        274 => (21, 0, 0),
        279 => (14, 2, 5),
        _ => (26, 2, 0),
    };
    if delta % (1 << scale) != 0
        || delta < -(1i128 << (bits + scale - 1))
        || delta >= 1i128 << (bits + scale - 1)
    {
        return Err("AArch64 local branch/address overflow or misalignment".into());
    }
    let imm = ((delta >> scale) & ((1 << bits) - 1)) as u32;
    let mut word = u32::from_le_bytes(bytes.try_into().unwrap());
    if kind == 274 {
        word = (word & !((3 << 29) | (0x7ffff << 5))) | (imm & 3) << 29 | (imm >> 2) << 5;
    } else {
        word = (word & !(((1u32 << bits) - 1) << shift)) | imm << shift;
    }
    bytes.copy_from_slice(&word.to_le_bytes());
    Ok(())
}
pub(super) fn word(
    a: &mut Assembler,
    w: &crate::parser::elf::Word,
    line: usize,
) -> Result<(), String> {
    if !a.offset().is_multiple_of(4)
        || a.sections[a.current].nobits
        || a.sections[a.current].flags & 4 == 0
    {
        return Err("AArch64 instruction requires aligned executable PROGBITS data".into());
    }
    let section = &mut a.sections[a.current];
    section.align = section.align.max(4);
    if let Some((kind, name, addend)) = &w.relocation {
        let mut expr = Expr {
            constant: i128::from(*addend),
            ..Expr::symbol(a.symbols.intern(name))
        };
        if name == "." {
            expr = a.capture_dot(expr)?;
        }
        a.fixes.push(Fix {
            section: a.current,
            offset: a.offset(),
            width: 4,
            modifier: Modifier::None,
            right_shift: None,
            expr,
            kind: *kind,
            line,
        });
    }
    a.encoded(&w.word.to_le_bytes())
}
pub(super) fn item(a: &mut Assembler, item: &Item, line: usize) -> Result<(), String> {
    let features = a.arm.unwrap();
    let (instruction, relocation) = match item {
        Item::Instruction(i) => {
            return word(
                a,
                &crate::parser::elf::Word {
                    word: crate::encode_instruction(i, features)?,
                    relocation: None,
                },
                line,
            );
        }
        Item::Branch { link, target } => {
            return word(
                a,
                &crate::parser::elf::Word {
                    word: if *link { 0x94000000 } else { 0x14000000 },
                    relocation: Some((if *link { 283 } else { 282 }, target.clone(), 0)),
                },
                line,
            );
        }
        Item::Symbolic(s) => {
            s.validate()?;
            let kind = match s {
                S::Conditional { .. } | S::Compare { .. } => 280,
                S::TestBit { .. } => 279,
                S::Address { .. } => 274,
                S::PageAddress { kind, .. } => match kind {
                    PageKind::Direct => 275,
                    PageKind::Got => 311,
                    PageKind::ThreadLocal => 541,
                },
                S::PageOffset { kind, load, .. } => match kind {
                    PageKind::Direct => {
                        if *load {
                            286
                        } else {
                            277
                        }
                    }
                    PageKind::Got => 312,
                    PageKind::ThreadLocal => 542,
                },
            };
            (s.zero_instruction(), Some((kind, s.target().to_owned(), 0)))
        }
        _ => return Err("non-AArch64 instruction in ARM ELF program".into()),
    };
    word(
        a,
        &crate::parser::elf::Word {
            word: crate::encode_instruction(&instruction, features)?,
            relocation,
        },
        line,
    )
}
/// Collect one expanded source statement: a label, directive or instruction.
pub(super) fn statement(
    items: &mut Items,
    text: &str,
    features: crate::TargetFeatures,
    line: usize,
    resolver: &mut BinaryInputResolver<'_>,
) -> Result<(), String> {
    let text = text.trim();
    if let Some(label) = text.strip_suffix(':') {
        items.item(Item::Label(x86::symbol(label)?), line);
        return Ok(());
    }
    if !text.starts_with('.') {
        let index = index32(items.arm_words.len());
        items
            .arm_words
            .push(crate::parser::elf::instruction(text, features)?);
        items.push(Entry::ArmWord {
            index,
            line: line32(line),
        });
        return Ok(());
    }
    // The shared directives use the x86 widths of these names.
    let (op, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let op = match op {
        ".word" => ".long",
        ".hword" => ".short",
        ".xword" | ".dword" => ".quad",
        ".align" => ".p2align",
        _ => return items.directive(text, line, resolver),
    };
    items.directive(&format!("{op} {args}"), line, resolver)
}
