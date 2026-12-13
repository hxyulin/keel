use super::{Assembler, Expr, Fix, RelocKind, Sym, SymId};
use crate::dwarf_frame::{self, Rule};
use keel_asm_ir::x86::{self, Modifier, RegisterClass};
use keel_util::leb128;

pub(super) struct Frame {
    section: usize,
    start: u64,
    end: u64,
    last: u64,
    code: Vec<u8>,
    cfa_offset: i128,
    saved_offsets: Vec<i128>,
    personality: Option<String>,
    lsda: Option<String>,
}

impl Frame {
    fn advance(&mut self, at: u64) -> Result<(), String> {
        dwarf_frame::advance(at - self.last, &mut self.code)
            .map_err(|_| "CFI advance exceeds 32 bits")?;
        self.last = at;
        Ok(())
    }

    fn define_cfa(&mut self, register: Option<u8>, offset: i128) -> Result<(), String> {
        self.cfa_offset = offset;
        let offset = u128::try_from(offset).map_err(|_| "negative unsigned LEB128")?;
        let rule = match register {
            Some(register) => Rule::Cfa(register, offset),
            None => Rule::CfaOffset(offset),
        };
        rule.emit(&mut self.code);
        Ok(())
    }

    fn save(&mut self, register: u8, offset: i128) -> Result<(), String> {
        if offset > 0 || offset % 8 != 0 {
            return Err("CFI offset must be a nonpositive multiple of eight".into());
        }
        Rule::Save(register, offset.unsigned_abs() / 8).emit(&mut self.code);
        Ok(())
    }
}

fn active_frame(a: &mut Assembler) -> Result<&mut Frame, String> {
    let f = a.cfi.as_mut().ok_or("CFI directive outside procedure")?;
    if f.section != a.current {
        return Err("CFI procedure crosses sections".into());
    }
    Ok(f)
}
pub(super) fn leb(out: &mut Vec<u8>, n: i128, signed: bool) -> Result<(), String> {
    if signed {
        leb128::signed(out, n);
    } else {
        let n = u128::try_from(n).map_err(|_| "negative unsigned LEB128")?;
        leb128::unsigned(out, n);
    }
    Ok(())
}
fn dwarf_register(s: &str, arm: bool) -> Result<u8, String> {
    if arm {
        return crate::parser::dwarf_register(s);
    }
    let s = s.strip_prefix('%').unwrap_or(s);
    if let Some(r) = x86::Register::parse(s) {
        if r.class != RegisterClass::Gpr {
            return Err("CFI requires general registers or DWARF numbers".into());
        }
        return Ok(match r.number {
            n @ 0..8 => [0, 2, 1, 3, 7, 6, 4, 5][usize::from(n)],
            n @ 8..16 => n,
            // The APX registers follow the AVX-512 ones.
            n => n - 16 + 130,
        });
    }
    u8::try_from(x86::integer(s)?).map_err(|_| "invalid DWARF register".into())
}
pub(super) fn cfi(a: &mut Assembler, op: &str, args: &str) -> Result<(), String> {
    let at = a.offset();
    if op == ".cfi_startproc" {
        if !args.is_empty() || a.cfi.is_some() {
            return Err("invalid or nested .cfi_startproc".into());
        }
        a.cfi = Some(Frame {
            section: a.current,
            start: at,
            end: at,
            last: at,
            code: Vec::new(),
            cfa_offset: if a.arm.is_some() { 0 } else { 8 },
            saved_offsets: Vec::new(),
            personality: None,
            lsda: None,
        });
        return Ok(());
    }
    let arm = a.arm.is_some();
    let f = active_frame(a)?;
    if op == ".cfi_endproc" {
        if !args.is_empty() || !f.saved_offsets.is_empty() {
            return Err("invalid CFI procedure end/state stack".into());
        }
        let mut f = a.cfi.take().unwrap();
        f.end = at;
        a.frames.push(f);
        return Ok(());
    }
    if !matches!(op, ".cfi_personality" | ".cfi_lsda") {
        f.advance(at)?;
    }
    let p = x86::split(args, ',');
    match op {
        ".cfi_def_cfa_offset" => {
            if p.len() != 1 {
                return Err("invalid .cfi_def_cfa_offset".into());
            }
            f.define_cfa(None, x86::integer(args)?)?;
        }
        ".cfi_def_cfa_register" => {
            if p.len() != 1 {
                return Err("invalid .cfi_def_cfa_register".into());
            }
            Rule::CfaRegister(dwarf_register(args, arm)?).emit(&mut f.code);
        }
        ".cfi_def_cfa" if p.len() == 2 => {
            f.define_cfa(Some(dwarf_register(p[0], arm)?), x86::integer(p[1])?)?;
        }
        ".cfi_offset" if p.len() == 2 => {
            f.save(dwarf_register(p[0], arm)?, x86::integer(p[1])?)?;
        }
        ".cfi_restore" if p.len() == 1 => {
            Rule::Restore(dwarf_register(args, arm)?).emit(&mut f.code);
        }
        ".cfi_same_value" if p.len() == 1 => {
            Rule::SameValue(dwarf_register(args, arm)?).emit(&mut f.code);
        }
        ".cfi_adjust_cfa_offset" if p.len() == 1 => {
            let offset = f
                .cfa_offset
                .checked_add(x86::integer(args)?)
                .ok_or("CFA offset overflow")?;
            f.define_cfa(None, offset)?;
        }
        ".cfi_personality" | ".cfi_lsda" if p.len() == 2 => {
            let personality = op == ".cfi_personality";
            let expected = if personality { 155 } else { 27 };
            if x86::integer(p[0])? != expected {
                return Err(format!("{op} currently requires encoding {expected}"));
            }
            let name = x86::symbol(p[1])?;
            let slot = if personality {
                &mut f.personality
            } else {
                &mut f.lsda
            };
            if slot.replace(name).is_some() {
                return Err(format!("duplicate {op}"));
            }
        }
        // Raw CFA instructions, such as GCC's DW_CFA_def_cfa_expression for
        // a realigned stack.
        ".cfi_escape" if !args.trim().is_empty() => {
            for byte in p {
                let value = x86::integer(byte)?;
                f.code.push(
                    u8::try_from(value)
                        .map_err(|_| format!(".cfi_escape byte {value} out of range"))?,
                );
            }
        }
        ".cfi_remember_state" if args.is_empty() => {
            f.code.push(0x0a);
            f.saved_offsets.push(f.cfa_offset);
        }
        ".cfi_restore_state" if args.is_empty() && !f.saved_offsets.is_empty() => {
            f.code.push(0x0b);
            f.cfa_offset = f.saved_offsets.pop().expect("saved CFA offset");
        }
        _ => return Err(format!("unsupported CFI directive/operands {op} {args}")),
    }
    Ok(())
}
fn u32_at(bytes: &mut [u8], at: usize, n: usize) -> Result<(), String> {
    bytes[at..at + 4].copy_from_slice(
        &u32::try_from(n)
            .map_err(|_| "DWARF record too large")?
            .to_le_bytes(),
    );
    Ok(())
}
fn symbol(a: &mut Assembler, section: usize, offset: u64) -> SymId {
    let id = a
        .symbols
        .intern(&format!(".Lkeel.metadata.{}", a.symbols.len()));
    a.symbols.insert(
        id,
        Sym {
            section: Some(section),
            value: offset,
            ..Sym::default()
        },
    );
    id
}
pub(super) fn finish(a: &mut Assembler) -> Result<(), String> {
    if !a.frames.is_empty() {
        a.section(".eh_frame", Some(2), false)?;
        a.align(3, None)?;
        if a.offset() != 0 {
            return Err("generated CFI conflicts with explicit .eh_frame data".into());
        }
        // CIEs are shared only when personality and LSDA augmentation agree.
        let mut cies = std::collections::BTreeMap::new();
        let mut frames = std::mem::take(&mut a.frames);
        frames.sort_by(|a, b| {
            (&a.personality, a.lsda.is_some()).cmp(&(&b.personality, b.lsda.is_some()))
        });
        let count = frames.len();
        for (index, f) in frames.into_iter().enumerate() {
            let key = (f.personality.clone(), f.lsda.is_some());
            let cie = if let Some(&cie) = cies.get(&key) {
                cie
            } else {
                let cie = a.offset();
                let mut bytes = Vec::new();
                let target = if a.arm.is_some() {
                    dwarf_frame::Target::Aarch64Elf
                } else {
                    dwarf_frame::Target::X86Elf
                };
                let slot = dwarf_frame::append_cie(
                    &mut bytes,
                    target,
                    f.personality.is_some(),
                    f.lsda.is_some(),
                );
                if let Some((name, offset)) = f.personality.as_ref().zip(slot) {
                    let id = a.symbols.intern(name);
                    a.fixes.push(Fix {
                        section: a.current,
                        offset: cie + offset as u64,
                        width: 4,
                        modifier: Modifier::None,
                        right_shift: None,
                        expr: Expr::symbol(id),
                        kind: RelocKind::Pc32.r_type(),
                        line: 0,
                    });
                }
                a.bytes(&bytes)?;
                cies.insert(key, cie);
                cie
            };
            let start = a.offset();
            let name = symbol(a, f.section, f.start);
            let mut b = vec![0; 4];
            b.extend(
                u32::try_from(start + 4 - cie)
                    .map_err(|_| "CIE offset too large")?
                    .to_le_bytes(),
            );
            b.extend([0; 4]);
            b.extend(
                u32::try_from(f.end - f.start)
                    .map_err(|_| "CFI function too large")?
                    .to_le_bytes(),
            );
            b.push(if f.lsda.is_some() { 4 } else { 0 });
            if let Some(name) = f.lsda {
                let id = a.symbols.intern(&name);
                a.fixes.push(Fix {
                    section: a.current,
                    offset: start + b.len() as u64,
                    width: 4,
                    modifier: Modifier::None,
                    right_shift: None,
                    expr: Expr::symbol(id),
                    kind: RelocKind::Pc32.r_type(),
                    line: 0,
                });
                b.extend([0; 4]);
            }
            b.extend(f.code);
            let alignment = if index + 1 == count { 8 } else { 4 };
            while !(start as usize + b.len()).is_multiple_of(alignment) {
                b.push(0)
            }
            let n = b.len() - 4;
            u32_at(&mut b, 0, n)?;
            a.fixes.push(Fix {
                section: a.current,
                offset: start + 8,
                width: 4,
                modifier: Modifier::None,
                right_shift: None,
                expr: Expr::symbol(name),
                kind: RelocKind::Pc32.r_type(),
                line: 0,
            });
            a.bytes(&b)?;
        }
    }
    super::dwarf::finish(a)?;
    if a.addrsig.is_some() {
        a.section_full(super::sections::Declaration {
            name: ".llvm_addrsig",
            flags: Some(0x8000_0000),
            nobits: false,
            entry_size: 0,
            group: None,
            section_type: Some(0x6fff4c03),
            unique: None,
        })?;
    }
    Ok(())
}

pub(super) fn shared_cfi(a: &mut Assembler, c: &keel_asm_ir::Cfi) -> Result<(), String> {
    use keel_asm_ir::Cfi;
    if matches!(c, Cfi::Start) {
        return cfi(a, ".cfi_startproc", "");
    }
    if matches!(c, Cfi::End) {
        return cfi(a, ".cfi_endproc", "");
    }
    let at = a.offset();
    let f = active_frame(a)?;
    f.advance(at)?;
    match c {
        Cfi::DefCfaOffset(n) => f.define_cfa(None, (*n).into()),
        Cfi::DefCfaRegister(r) => {
            Rule::CfaRegister(*r).emit(&mut f.code);
            Ok(())
        }
        Cfi::DefCfa { register, offset } => f.define_cfa(Some(*register), (*offset).into()),
        Cfi::Restore(register) => {
            if *register > 95 && !(130..=145).contains(register) {
                return Err("invalid CFI register".into());
            }
            Rule::Restore(*register).emit(&mut f.code);
            Ok(())
        }
        Cfi::Offset { register, offset } => f.save(*register, (*offset).into()),
        _ => Err("x86 exception personality/LSDA directives are unsupported".into()),
    }
}
