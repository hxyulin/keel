//! AArch64 assembler layout passes and the arena each pass allocates from.
//!
//! One local `Bump` owns scratch for each layout pass, with no global allocator,
//! thread-local state, unsafe lifetime extension, or storage shared across calls.
//! Source names borrow the caller's UTF-8 source; synthesized names and rewritten
//! GOT expressions live in the pass arena. Labels, globals, assignments, atom
//! ownership and expressions share these references instead of cloning names.
//! Branch/data/address fixup queues, label order, LEB checks, sorted/deduplicated
//! symbol-name lists, debug rows/frames and CFI rules/events/bytes use bumpalo
//! collections. Ordered maps retain their ordering and diagnostics.
//!
//! The arena is declared before its users. Collections stay ordinary stack-owned
//! values: bumpalo Vec and its consuming iterator drop their elements, including
//! nested collections or heap-owning modifier Strings, even on early returns.
//! We never place a heap-owning value directly in `Bump::alloc`, whose reset/drop
//! would not run that value's destructor. Scratch is destroyed at each pass end;
//! the owned previous-layout map survives separately for symbolic LEB convergence.
//!
//! This is deliberately a substantial slice, not an all-arena allocator. Remaining
//! transient system allocations include BTreeMap nodes (stable std BTreeMap has no
//! stable custom-allocator interface), the previous-layout map and name copies,
//! operand overflow/normalization scratch, parsed string and scalar-data byte
//! buffers, modifier/addend formatting, debug file tables/directive operands,
//! compact-unwind/CIE bookkeeping, and Mach-O writer scratch. Vector growth may
//! retain superseded arena capacity until the pass ends, increasing peak memory.
//!
//! Assembly text/sections/relocations/symbols and Error messages remain normal
//! owned public values. Names are promoted to Strings when they enter output;
//! section buffers are built directly in their escaping Vecs to avoid copying
//! an entire arena-backed assembly. Nonfinal LEB passes still build and discard
//! owned Assemblies. `assemble_object` still writes via Assembly and returns an
//! independently owned Vec, paying that existing intermediate-output cost.
use self::text::Trim;
use crate::FieldId;
mod arithmetic;
mod atomic;
mod atoms;
mod compact;
mod control;
mod data;
pub(crate) use data::shift_value;
mod debug;
pub(crate) mod elf;
mod float;
mod memory;
pub(crate) mod preprocess;
mod program;
pub(crate) use debug::dwarf_register;
pub(crate) use program::Compact;
mod relocate;
mod scalable;
mod scanning;
mod storage;
mod system;
mod text;
mod vector;

use super::{Assembly, Error, InstructionLocation, Symbol, encode};
use crate::fxhash::{FxHashMap, FxHashSet};
use bumpalo::{Bump, collections::Vec as BumpVec};
use keel_asm_ir::Opcode;
use keel_asm_ir::macho::{is_bare_symbol as is_symbol, validate_symbol as validate_macho_symbol};
use keel_util::leb128;
use std::collections::BTreeMap;

/// Label locations by name. Only looked up: wherever their order matters,
/// names are collected and sorted.
type Labels<'a> = FxHashMap<&'a str, data::Location>;
use storage::{Operands, encode_opcode, lower};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    General,
    Sp,
    Zero,
}
#[derive(Clone, Copy)]
struct Reg {
    number: u32,
    bits: u32,
    kind: Kind,
}

fn reg(s: &str, sp: bool, zero: bool) -> Result<Reg, String> {
    let s = lower(s);
    let r = match s.as_ref() {
        "sp" | "wsp" => Reg {
            number: 31,
            bits: if s == "sp" { 64 } else { 32 },
            kind: Kind::Sp,
        },
        "xzr" | "wzr" | "x31" | "w31" => Reg {
            number: 31,
            bits: if s.starts_with('x') { 64 } else { 32 },
            kind: Kind::Zero,
        },
        "fp" => Reg {
            number: 29,
            bits: 64,
            kind: Kind::General,
        },
        "lr" => Reg {
            number: 30,
            bits: 64,
            kind: Kind::General,
        },
        _ => {
            let bits = match s.as_bytes().first() {
                Some(b'x') => 64,
                Some(b'w') => 32,
                _ => return Err(format!("expected register, got `{s}`")),
            };
            let number = s[1..]
                .parse::<u32>()
                .map_err(|_| format!("invalid register `{s}`"))?;
            if number > 30 {
                return Err(format!("invalid register `{s}`; use sp or zr explicitly"));
            }
            Reg {
                number,
                bits,
                kind: Kind::General,
            }
        }
    };
    if (r.kind == Kind::Sp && !sp) || (r.kind == Kind::Zero && !zero) {
        return Err(format!("register `{s}` is not allowed in this operand"));
    }
    Ok(r)
}
fn same_width(a: Reg, b: Reg) -> Result<(), String> {
    if a.bits != b.bits {
        Err("register widths must match".into())
    } else {
        Ok(())
    }
}
fn integer(s: &str) -> Result<i64, String> {
    let s = s.trim_fast().strip_prefix('#').unwrap_or(s.trim_fast());
    let (negative, digits) = if let Some(s) = s.strip_prefix('-') {
        (true, s)
    } else {
        (false, s.strip_prefix('+').unwrap_or(s))
    };
    let (digits, radix) = crate::integer_radix(digits);
    if digits.starts_with(['-', '+']) {
        return Err(format!("invalid integer `{s}`"));
    }
    let magnitude =
        u64::from_str_radix(digits, radix).map_err(|_| format!("invalid integer `{s}`"))?;
    let value = if negative {
        -i128::from(magnitude)
    } else {
        i128::from(magnitude)
    };
    i64::try_from(value).map_err(|_| format!("invalid integer `{s}`"))
}
fn unsigned(s: &str, max: i64) -> Result<u32, String> {
    let n = integer(s)?;
    if !(0..=max).contains(&n) {
        return Err(format!("immediate must be in 0..={max}"));
    }
    Ok(n as u32)
}
fn shift(s: &str) -> Result<(&str, u32), String> {
    let mut parts = s.split_whitespace();
    let kind = parts.next().ok_or("expected shift")?;
    let amount = unsigned(parts.next().ok_or("shift needs an amount")?, 63)?;
    if parts.next().is_some() {
        return Err("unexpected shift operand".into());
    }
    let kind = match lower(kind).as_ref() {
        "lsl" => "lsl",
        "lsr" => "lsr",
        "asr" => "asr",
        "ror" => "ror",
        _ => kind,
    };
    Ok((kind, amount))
}
fn count(args: &[&str], min: usize, max: usize) -> Result<(), String> {
    if args.len() < min || args.len() > max || args.iter().any(|a| a.is_empty()) {
        Err(format!(
            "expected {} operand(s)",
            if min == max {
                min.to_string()
            } else {
                format!("{min}..={max}")
            }
        ))
    } else {
        Ok(())
    }
}
fn is_integer(s: &str) -> bool {
    s.starts_with(['#', '-', '+']) || s.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

fn move_wide_opcode(op: &str, bits: u32) -> Opcode {
    use Opcode::*;
    match (op, bits) {
        ("movz", 32) => MOVZ_32_movewide,
        ("movz", _) => MOVZ_64_movewide,
        ("movn", 32) => MOVN_32_movewide,
        ("movn", _) => MOVN_64_movewide,
        ("movk", 32) => MOVK_32_movewide,
        ("movk", _) => MOVK_64_movewide,
        _ => unreachable!("move-wide dispatch"),
    }
}

/// Encode an instruction without a symbolic operand.
fn concrete_instruction(
    op: &str,
    args: &[&str],
    features: crate::TargetFeatures,
) -> Result<u32, String> {
    if let Some(word) = scalable::instruction(op, args, features)? {
        return Ok(word);
    }
    match vector::numeric(op, args, features)? {
        Some(word) => Ok(word),
        None => instruction_with_features(op, args, features),
    }
}
fn instruction(op: &str, a: &[&str]) -> Result<u32, String> {
    instruction_with_features(op, a, crate::TargetFeatures::default())
}
fn instruction_with_features(
    op: &str,
    a: &[&str],
    features: crate::TargetFeatures,
) -> Result<u32, String> {
    if (op.starts_with("aes")
        || op.starts_with("sha")
        || matches!(op, "pmull" | "pmull2")
            && a.first()
                .is_some_and(|s| s.ends_with(".1q") || s.ends_with(".1Q")))
        && let Some(word) = system::instruction(op, a, features)?
    {
        return Ok(word);
    }
    if let Some(word) = vector::extra(op, a)? {
        return Ok(word);
    }
    if let Some(word) = atomic::instruction(op, a)? {
        return Ok(word);
    }
    match op {
        "ldr" | "str" | "ldrb" | "strb" | "ldrh" | "strh" | "ldrsb" | "ldrsh" | "ldrsw"
        | "ldur" | "stur" | "ldurb" | "sturb" | "ldurh" | "sturh" | "ldursb" | "ldursh"
        | "ldursw" | "ldp" | "stp" | "ldpsw" | "ldar" | "ldarb" | "ldarh" | "stlr" | "stlrb"
        | "stlrh" => memory::instruction(op, a),
        "movz" | "movk" | "movn" => {
            count(a, 2, 3)?;
            let d = reg(a[0], false, true)?;
            let imm = unsigned(a[1], 65535)?;
            let (kind, amount) = if a.len() == 3 {
                shift(a[2])?
            } else {
                ("lsl", 0)
            };
            if kind != "lsl" || amount % 16 != 0 || amount >= d.bits {
                return Err(
                    "move-wide shift must be lsl by 0, 16, 32, or 48 within the register width"
                        .into(),
                );
            }
            encode_opcode(
                move_wide_opcode(op, d.bits),
                &[
                    (FieldId::Rd, d.number),
                    (FieldId::imm16, imm),
                    (FieldId::hw, amount / 16),
                ],
            )
        }
        "add" | "sub" | "adds" | "subs" => {
            count(a, 3, 4)?;
            let flags = op.ends_with('s');
            let immediate = is_integer(a[2]);
            if !immediate
                && (a[..2]
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case("sp") || s.eq_ignore_ascii_case("wsp"))
                    || a.get(3).is_some_and(|s| {
                        let s = lower(s);
                        s.starts_with("uxt") || s.starts_with("sxt")
                    }))
            {
                return arithmetic::extended(op, a);
            }
            let d = reg(a[0], immediate && !flags, !immediate || flags)?;
            let n = reg(a[1], immediate, !immediate)?;
            same_width(d, n)?;
            let (word32, word64) = {
                use Opcode::*;
                match (op, immediate) {
                    ("add", true) => (ADD_32_addsub_imm, ADD_64_addsub_imm),
                    ("adds", true) => (ADDS_32S_addsub_imm, ADDS_64S_addsub_imm),
                    ("sub", true) => (SUB_32_addsub_imm, SUB_64_addsub_imm),
                    ("subs", true) => (SUBS_32S_addsub_imm, SUBS_64S_addsub_imm),
                    ("add", false) => (ADD_32_addsub_shift, ADD_64_addsub_shift),
                    ("adds", false) => (ADDS_32_addsub_shift, ADDS_64_addsub_shift),
                    ("sub", false) => (SUB_32_addsub_shift, SUB_64_addsub_shift),
                    ("subs", false) => (SUBS_32_addsub_shift, SUBS_64_addsub_shift),
                    _ => unreachable!("add/sub dispatch"),
                }
            };
            let opcode = if d.bits == 32 { word32 } else { word64 };
            if immediate {
                let imm = unsigned(a[2], 4095)?;
                let (kind, amount) = if a.len() == 4 {
                    shift(a[3])?
                } else {
                    ("lsl", 0)
                };
                if kind != "lsl" || ![0, 12].contains(&amount) {
                    return Err("add/sub immediate shift must be lsl #0 or lsl #12".into());
                }
                encode_opcode(
                    opcode,
                    &[
                        (FieldId::Rd, d.number),
                        (FieldId::Rn, n.number),
                        (FieldId::imm12, imm),
                        (FieldId::sh, amount / 12),
                    ],
                )
            } else {
                let m = reg(a[2], false, true)?;
                same_width(d, m)?;
                let (kind, amount) = if a.len() == 4 {
                    shift(a[3])?
                } else {
                    ("lsl", 0)
                };
                let shift = match kind {
                    "lsl" => 0,
                    "lsr" => 1,
                    "asr" => 2,
                    _ => return Err("expected lsl, lsr, or asr".into()),
                };
                if amount >= d.bits {
                    return Err("shift exceeds register width".into());
                }
                encode_opcode(
                    opcode,
                    &[
                        (FieldId::Rd, d.number),
                        (FieldId::Rn, n.number),
                        (FieldId::Rm, m.number),
                        (FieldId::shift, shift),
                        (FieldId::imm6, amount),
                    ],
                )
            }
        }
        "cmp" | "cmn" => {
            count(a, 2, 3)?;
            let n = reg(a[0], true, true)?;
            let mut args = Operands::new();
            args.push(if n.bits == 64 { "xzr" } else { "wzr" });
            for arg in a {
                args.push(arg);
            }
            instruction(if op == "cmp" { "subs" } else { "adds" }, &args)
        }
        "mov" => {
            count(a, 2, 2)?;
            if is_integer(a[1]) {
                return arithmetic::move_immediate(a);
            }
            let d = reg(a[0], true, true)?;
            let n = reg(a[1], true, true)?;
            same_width(d, n)?;
            if d.kind == Kind::Sp || n.kind == Kind::Sp {
                instruction("add", &[a[0], a[1], "#0"])
            } else {
                encode_opcode(
                    if d.bits == 32 {
                        Opcode::ORR_32_log_shift
                    } else {
                        Opcode::ORR_64_log_shift
                    },
                    &[
                        (FieldId::Rd, d.number),
                        (FieldId::Rn, 31),
                        (FieldId::Rm, n.number),
                        (FieldId::shift, 0),
                        (FieldId::imm6, 0),
                    ],
                )
            }
        }
        "ret" => {
            count(a, 0, 1)?;
            let n = reg(a.first().copied().unwrap_or("x30"), false, true)?;
            if n.bits != 64 {
                return Err("ret requires a 64-bit register".into());
            }
            encode("RET_64R_branch_reg", &[(FieldId::Rn, n.number)])
        }
        "nop" => {
            count(a, 0, 0)?;
            encode("NOP_HI_hints", &[])
        }
        "movi" => vector::move_immediate(a),
        "br" | "blr" | "brk" | "svc" => control::instruction(op, a),
        _ => {
            let form = float::Form::of(op);
            if form.scalar() {
                float::instruction(form, op, a)
            } else {
                match system::instruction(op, a, features)? {
                    Some(word) => Ok(word),
                    None => arithmetic::instruction(op, a),
                }
            }
        }
    }
}

fn symbol(s: &str) -> Result<(), String> {
    // `.` is the current location.
    if is_symbol(s) && s != "." {
        Ok(())
    } else {
        Err(format!("invalid symbol `{s}`"))
    }
}
fn macho_symbol<'a>(token: &'a str, arena: &'a Bump) -> Result<&'a str, String> {
    if !token.starts_with('"') {
        return symbol(token).map(|()| token);
    }
    let (quoted, rest) = crate::dwarf_line::quoted(token)?;
    if !rest.trim_fast().is_empty() {
        return Err(format!("invalid symbol `{token}`"));
    }
    let name = &quoted[1..quoted.len() - 1];
    let name = if name.contains('\\') {
        let mut decoded = bumpalo::collections::String::with_capacity_in(name.len(), arena);
        let mut chars = name.chars().peekable();
        while let Some(ch) = chars.next() {
            decoded.push(if ch == '\\' {
                chars.next_if(|ch| matches!(ch, '\\' | '"')).unwrap_or(ch)
            } else {
                ch
            });
        }
        decoded.into_bump_str()
    } else {
        name
    };
    validate_macho_symbol(name)?;
    Ok(name)
}

fn symbol_separator(s: &str, separator: char) -> Result<Option<(&str, &str)>, String> {
    if s.starts_with('"') {
        let (token, rest) = crate::dwarf_line::quoted(s)?;
        return Ok(rest
            .trim_start()
            .strip_prefix(separator)
            .map(|rest| (token, rest)));
    }
    Ok(s.split_once(separator))
}

// Only the slower quoted path needs to look past escaped quotes.
fn split_unquoted<'a>(s: &'a str, separator: &str) -> Result<Option<(&'a str, &'a str)>, String> {
    // Most operands have no separator, and a string search is costly to set up.
    if !s.as_bytes().contains(&separator.as_bytes()[0]) {
        return Ok(None);
    }
    let Some((head, tail)) = s.split_once(separator) else {
        return Ok(None);
    };
    if !head.contains('"') {
        return Ok(Some((head, tail)));
    }
    let mut tail = s;
    while let Some(index) = tail.find(['"', separator.as_bytes()[0] as char]) {
        let at = &tail[index..];
        if let Some(rest) = at.strip_prefix(separator) {
            return Ok(Some((&s[..s.len() - at.len()], rest)));
        }
        if at.starts_with('"') {
            // The quoting helper trims its input, so keep the original tail length.
            let (token, _) = crate::dwarf_line::quoted(at)?;
            tail = &at[token.len()..];
        } else {
            tail = &at[1..];
        }
    }
    Ok(None)
}

/// Leave a jump table's shift outside the linear expression until layout
/// has resolved both labels.
fn data_shift(expression: &str) -> Result<Option<(&str, u8)>, String> {
    let Some((inner, shift)) = split_unquoted(expression, ">>")? else {
        return Ok(None);
    };
    let inner = inner
        .trim_fast()
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or("shifted data requires a parenthesized expression")?;
    Ok(Some((inner, unsigned(shift.trim_fast(), 63)? as u8)))
}

struct Branch<'a> {
    section: usize,
    line: usize,
    offset: usize,
    spec: BranchSpec<'a>,
}

enum BranchSpec<'a> {
    Text(control::Branch<'a>),
    /// An encoded B, BL, conditional, compare or test-bit branch whose
    /// immediate is still zero. Its target is already a decoded symbol.
    Encoded {
        word: u32,
        width: u32,
        target: &'a str,
    },
}

struct DataFixup<'a> {
    line: usize,
    location: data::Location,
    width: u8,
    expression: data::Expression<'a>,
    got: bool,
    right_shift: u8,
}

impl<'a> DataFixup<'a> {
    fn emit(self, assembly: &mut Assembly, pending: &mut BumpVec<'a, Self>) -> Result<(), String> {
        let section = self.location.section;
        let width = self.width;
        if self.expression.add.is_none() {
            let value = data::shift_value(self.expression.constant, self.right_shift)?;
            return data::append(assembly, section, &data::value(value, width)?);
        }
        data::bytes_mut(assembly, section)?;
        pending.push(self);
        data::reserve(assembly, section, u64::from(width), 0)
    }
}

pub(super) fn assemble(
    source: &str,
    metrics: bool,
    features: crate::TargetFeatures,
) -> Result<(Assembly, Vec<InstructionLocation>), Error> {
    assemble_text(source, metrics, features, Default::default())
}

fn assemble_text(
    source: &str,
    metrics: bool,
    features: crate::TargetFeatures,
    personalities: crate::CompactPersonalities,
) -> Result<(Assembly, Vec<InstructionLocation>), Error> {
    let plain = |source| {
        assemble_plain(
            program::Input::Text(source),
            metrics,
            features,
            personalities,
        )
    };
    match plain(source) {
        Err(error) if preprocess::required(&error) => {
            let expanded = preprocess::expand(source)?;
            let (assembly, mut locations) =
                plain(&expanded.source).map_err(|error| expanded.remap(error))?;
            for location in &mut locations {
                location.line = expanded.original_line(location.line);
            }
            Ok((assembly, locations))
        }
        result => result,
    }
}

pub(super) fn assemble_program(
    source: &keel_asm_ir::Program,
    features: crate::TargetFeatures,
) -> Result<Assembly, Error> {
    assemble_structured(
        program::Input::Program(source),
        features,
        Default::default(),
    )
}

pub(super) fn assemble_compact(source: &program::Compact) -> Result<Assembly, Error> {
    assemble_structured(
        program::Input::Compact(source),
        source.features(),
        source.personalities,
    )
}

fn assemble_structured(
    source: program::Input<'_>,
    features: crate::TargetFeatures,
    personalities: crate::CompactPersonalities,
) -> Result<Assembly, Error> {
    match assemble_plain(source, false, features, personalities) {
        Err(e) if preprocess::required(&e) => {
            // Rare inline-assembly macro fallback, explicit and fully validated.
            let text = program::materialize(source, features)?;
            assemble_text(&text, false, features, personalities).map(|(assembly, _)| assembly)
        }
        result => result.map(|(assembly, _)| assembly),
    }
}

fn assemble_plain(
    source: program::Input<'_>,
    metrics: bool,
    features: crate::TargetFeatures,
    personalities: crate::CompactPersonalities,
) -> Result<(Assembly, Vec<InstructionLocation>), Error> {
    let mut previous = None;
    // Populate only on a second pass: ordinary single-pass input retains no
    // extra representation. Each entry packs a statement ordinal and a fixed
    // instruction word into eight bytes. Symbolic instructions are excluded.
    let mut fixed_words = Vec::new();
    // Symbolic LEB widths never shrink, so every pass after the first either
    // reproduces the previous layout or widens a field, and no field exceeds
    // ten bytes. That bounds the passes without capping acyclic chains.
    let mut leb_widths = Vec::new();
    let mut pass = 0;
    loop {
        pass += 1;
        let (assembly, symbolic_leb, locations) = assemble_pass(
            source,
            previous.as_ref(),
            metrics,
            features,
            personalities,
            &mut fixed_words,
            &mut leb_widths,
        )?;
        if !symbolic_leb {
            return Ok((assembly, locations));
        }
        let symbol_locations: BTreeMap<_, _> = assembly
            .symbols
            .iter()
            .filter_map(|s| {
                Some((
                    s.name.clone(),
                    data::Location {
                        section: s.section?,
                        offset: s.offset?,
                    },
                ))
            })
            .collect();
        if previous.as_ref() == Some(&symbol_locations) {
            return Ok((assembly, locations));
        }
        if pass > 1 + 9 * leb_widths.len() {
            return Err(Error::new(0, "symbolic LEB128 layout did not converge"));
        }
        previous = Some(symbol_locations);
    }
}
struct LebLayout<'a, 'layout> {
    previous: Option<&'layout BTreeMap<String, data::Location>>,
    widths: &'layout mut Vec<u8>,
    index: usize,
    differences: BumpVec<'a, (usize, &'a str, &'a str)>,
}

impl<'a> LebLayout<'a, '_> {
    fn append(
        &mut self,
        assembly: &mut Assembly,
        section: usize,
        line: usize,
        signed: bool,
        expression: &data::Expression<'a>,
    ) -> Result<(), String> {
        let mut bytes = Vec::new();
        let value = self.value(assembly, section, line, expression)?;
        if signed {
            let value = i64::try_from(value).map_err(|_| "signed LEB128 value out of range")?;
            leb128::signed(&mut bytes, value.into());
        } else {
            let value = u64::try_from(value).map_err(|_| "unsigned LEB128 value out of range")?;
            leb128::unsigned(&mut bytes, value.into());
        }
        if expression.add.is_some() {
            let width = self.width(bytes.len());
            leb128::pad(&mut bytes, 0, width, value < 0);
        }
        data::append(assembly, section, &bytes)
    }

    fn value(
        &mut self,
        assembly: &Assembly,
        section: usize,
        line: usize,
        expr: &data::Expression<'a>,
    ) -> Result<i128, String> {
        let Some(add) = expr.add else {
            return Ok(expr.constant);
        };
        if let Some(sub) = expr.subtract
            && !data::is_debug(assembly, section)
        {
            self.differences.push((line, add, sub));
        }
        let Some(previous) = self.previous else {
            return Ok(0);
        };
        let same_section = "LEB128 requires a same-section symbol difference";
        let sub = expr.subtract.ok_or(same_section)?;
        let a = previous
            .get(add)
            .ok_or_else(|| format!("undefined LEB128 symbol `{add}`"))?;
        let b = previous
            .get(sub)
            .ok_or_else(|| format!("undefined LEB128 symbol `{sub}`"))?;
        if a.section != b.section {
            return Err(same_section.into());
        }
        expr.constant
            .checked_add(i128::from(a.offset) - i128::from(b.offset))
            .ok_or_else(|| "LEB128 expression overflow".into())
    }

    // Once a field widens, keep that width in later passes so layout converges.
    fn width(&mut self, needed: usize) -> usize {
        if self.widths.len() == self.index {
            self.widths.push(1);
        }
        let width = &mut self.widths[self.index];
        *width = (*width).max(needed as u8);
        self.index += 1;
        usize::from(*width)
    }
}

type Assignments<'a> = BTreeMap<&'a str, (usize, data::Expression<'a>)>;

#[derive(Default)]
struct Global {
    line: usize,
    private: bool,
}

#[derive(Default)]
struct Bindings<'a> {
    globals: FxHashMap<&'a str, Global>,
    // A weak definition may also be hidden.
    weak_definitions: FxHashMap<&'a str, bool>,
    weak_references: FxHashMap<&'a str, usize>,
    no_dead_strip: FxHashMap<&'a str, usize>,
    temporary_globals: bool,
}

impl<'a> Bindings<'a> {
    fn mark(&mut self, name: &'a str, line: usize, directive: &str) -> Result<(), String> {
        let local = name.starts_with('L');
        match directive {
            ".globl" | ".global" | ".private_extern" => {
                let private = directive == ".private_extern";
                if local && private {
                    return Err("private extern requires a non-local symbol".into());
                }
                let global = self.globals.entry(name).or_default();
                global.line = line;
                global.private |= private;
                self.temporary_globals |= local;
            }
            ".weak_definition" | ".weak_def_can_be_hidden" => {
                if local {
                    return Err("weak definition requires a non-local symbol".into());
                }
                *self.weak_definitions.entry(name).or_default() |=
                    directive == ".weak_def_can_be_hidden";
            }
            ".weak_reference" => {
                if local {
                    return Err("weak reference requires a non-local symbol".into());
                }
                self.weak_references.insert(name, line);
            }
            ".no_dead_strip" => {
                self.no_dead_strip.insert(name, line);
            }
            // LLVM MC ignores .extern; a later definition retains local binding.
            ".extern" => {}
            _ => unreachable!("symbol binding directive"),
        }
        Ok(())
    }

    fn is_temporary(&self, name: &str) -> bool {
        name.starts_with('L') && !(self.temporary_globals && self.globals.contains_key(name))
    }
}

struct Definitions<'a> {
    /// Starts the names of generated labels. No source name contains it.
    prefix: &'a str,
    labels: Labels<'a>,
    order: BumpVec<'a, (&'a str, data::Location)>,
    aliases: Assignments<'a>,
}

impl<'a> Definitions<'a> {
    /// Parse an expression, in which `.` is a temporary label at `location`.
    fn expression(
        &mut self,
        text: &'a str,
        location: data::Location,
    ) -> Result<data::Expression<'a>, String> {
        let arena = self.order.bump();
        data::expression_with_symbols(text, |name| {
            if name != "." {
                return macho_symbol(name, arena);
            }
            let name = bumpalo::format!(in arena, "{}dot{}", self.prefix, self.order.len());
            let name = name.into_bump_str();
            self.label(name, location)?;
            Ok(name)
        })
    }

    fn label(&mut self, name: &'a str, location: data::Location) -> Result<(), String> {
        if self.labels.insert(name, location).is_some() {
            return Err(format!("duplicate label `{name}`"));
        }
        self.order.push((name, location));
        Ok(())
    }

    fn assign(
        &mut self,
        name: &'a str,
        line: usize,
        expression: data::Expression<'a>,
    ) -> Result<(), String> {
        if self.aliases.insert(name, (line, expression)).is_some() {
            return Err("duplicate symbol assignment".into());
        }
        Ok(())
    }

    fn zero_fill(
        &mut self,
        result: &mut Assembly,
        section_name: &str,
        name: &'a str,
        size: u64,
        alignment: u32,
        thread_local: bool,
    ) -> Result<(), String> {
        if self.labels.contains_key(name) {
            return Err(format!("duplicate label `{name}`"));
        }
        let kind = if thread_local {
            crate::SectionKind::ThreadZeroFill
        } else {
            crate::SectionKind::ZeroFill
        };
        let section = data::select(result, "__DATA", section_name, kind)?;
        data::align(result, section, alignment)?;
        self.label(name, data::Location::at(result, section))?;
        data::reserve(result, section, size, 0)
    }
}

fn instruction_position(assembly: &Assembly, section: usize) -> Result<u64, String> {
    let offset = data::position(assembly, section);
    if !data::is_code(assembly, section) || !offset.is_multiple_of(4) {
        return Err("instructions require a four-byte-aligned executable section".into());
    }
    Ok(offset)
}

fn assemble_pass(
    source: program::Input<'_>,
    previous: Option<&BTreeMap<String, data::Location>>,
    metrics: bool,
    features: crate::TargetFeatures,
    personalities: crate::CompactPersonalities,
    fixed_words: &mut Vec<u64>,
    leb_widths: &mut Vec<u8>,
) -> Result<(Assembly, bool, Vec<InstructionLocation>), Error> {
    let record_words = previous.is_some() && fixed_words.is_empty();
    let mut next_word = 0;
    let mut locations = Vec::new();
    let mut record_instructions = |line, section, offset: u64, count| {
        if metrics {
            locations.extend((0..count).map(|i| InstructionLocation {
                section,
                line: line + i,
                offset: offset as usize + 4 * i,
            }));
        }
    };
    // Declare scratch first so every collection (including nested owners) drops
    // before its backing arena, on success and on every early error return.
    // Each symbolic LEB pass gets a fresh arena; `previous` is independently owned.
    let arena = Bump::new();
    let mut has_build_version = false;
    let mut leb = LebLayout {
        previous,
        widths: leb_widths,
        index: 0,
        differences: BumpVec::new_in(&arena),
    };
    let reservations = source.reservations();
    let (label_count, branch_count) = (reservations.labels, reservations.branches);
    let mut result = Assembly {
        build_version: crate::BuildVersion::default(),
        linker_optimization_hints: Vec::new(),
        subsections_via_symbols: false,
        text: Vec::new(),
        text_alignment: 2,
        symbols: Vec::new(),
        relocations: Vec::new(),
        sections: Vec::new(),
    };
    let mut debug = debug::Debug::new(
        &arena,
        reservations.frames,
        reservations.rows,
        personalities,
    );
    let mut prefix = String::from("Lkeel_metadata_");
    while source.contains(&prefix) {
        prefix.push('_');
    }
    let prefix: &str = arena.alloc_str(&prefix);
    let mut current = 0;
    let mut definitions = Definitions {
        prefix,
        labels: FxHashMap::default(),
        order: BumpVec::with_capacity_in(label_count, &arena),
        aliases: BTreeMap::new(),
    };
    // Unwind tables add a label for each procedure after layout.
    definitions
        .labels
        .reserve(label_count + reservations.frames);
    let mut bindings = Bindings::default();
    let mut common = BTreeMap::new();
    let mut branches = BumpVec::with_capacity_in(branch_count, &arena);
    let mut loh = BumpVec::new_in(&arena);
    let mut addresses = BumpVec::new_in(&arena);
    let mut data_fixups = BumpVec::with_capacity_in(reservations.fixups, &arena);
    // Lines are needed only for relocations that name an undefined local.
    let mut relocation_lines = FxHashMap::default();
    for (statement, raw) in source.lines(&arena).enumerate() {
        let (line, raw) = raw?;
        let err = |message| Error::new(line, message);
        let raw = match raw {
            program::Entry::X86Instruction => {
                return Err(err("x86 instruction in AArch64 program".into()));
            }
            program::Entry::Loc {
                file,
                line: row,
                column,
                prologue_end,
            } => {
                debug
                    .loc(file.into(), row, column, prologue_end, current, &result)
                    .map_err(err)?;
                continue;
            }
            program::Entry::Integer(width, value) => {
                let bytes = data::value(value.into(), width).map_err(err)?;
                data::append(&mut result, current, &bytes).map_err(err)?;
                continue;
            }
            program::Entry::Cfi(cfi) => {
                cfi.validate_macho().map_err(err)?;
                if !data::is_code(&result, current) {
                    return Err(err("CFI requires an executable section".into()));
                }
                debug
                    .cfi(cfi, current, data::position(&result, current), line)
                    .map_err(err)?;
                continue;
            }
            program::Entry::Directive(d) => {
                use keel_asm_ir::Directive as D;
                d.validate_macho().map_err(err)?;
                match d {
                    D::ElfNoteSection { .. }
                    | D::ElfLifecycleArray { .. }
                    | D::ElfSection { .. }
                    | D::ElfSectionMetadata { .. }
                    | D::ElfType { .. }
                    | D::ElfWeak(_)
                    | D::ElfHidden(_)
                    | D::Size { .. }
                    | D::X86Integer { .. } => {
                        return Err(err("ELF directive in AArch64 Mach-O program".into()));
                    }
                    D::Section {
                        segment,
                        name,
                        kind,
                    } => current = data::select(&mut result, segment, name, *kind).map_err(err)?,
                    D::Global(name) => bindings.mark(name, line, ".globl").map_err(err)?,
                    D::WeakReference(name) => {
                        bindings.mark(name, line, ".weak_reference").map_err(err)?
                    }
                    D::NoDeadStrip(name) => {
                        bindings.mark(name, line, ".no_dead_strip").map_err(err)?
                    }
                    D::WeakDefinition(name) => {
                        bindings.mark(name, line, ".weak_definition").map_err(err)?
                    }
                    D::PrivateExtern(name) => {
                        bindings.mark(name, line, ".private_extern").map_err(err)?
                    }
                    D::SubsectionsViaSymbols => result.subsections_via_symbols = true,
                    D::Align(power) => {
                        data::align(&mut result, current, u32::from(*power)).map_err(err)?
                    }
                    D::CString(bytes) => {
                        data::append(&mut result, current, bytes).map_err(err)?;
                        data::append(&mut result, current, &[0]).map_err(err)?;
                    }
                    D::Bytes(bytes) => data::append(&mut result, current, bytes).map_err(err)?,
                    D::Space(size) => data::reserve(&mut result, current, *size, 0).map_err(err)?,
                    D::Set { name, expression } => definitions
                        .assign(name, line, native_expression(expression))
                        .map_err(err)?,
                    D::Integer {
                        width,
                        expression,
                        got,
                    } => {
                        let expression = native_expression(expression);
                        if *got && expression.add.is_none() {
                            return Err(err("GOT pointer requires a symbol".into()));
                        }
                        DataFixup {
                            line,
                            location: data::Location::at(&result, current),
                            width: *width,
                            expression,
                            right_shift: 0,
                            got: *got,
                        }
                        .emit(&mut result, &mut data_fixups)
                        .map_err(err)?;
                    }
                    D::Leb { signed, expression } => leb
                        .append(
                            &mut result,
                            current,
                            line,
                            *signed,
                            &native_expression(expression),
                        )
                        .map_err(err)?,
                    D::ZeroFill {
                        symbol,
                        size,
                        alignment,
                        thread_local,
                    } => definitions
                        .zero_fill(
                            &mut result,
                            if *thread_local {
                                "__thread_bss"
                            } else {
                                "__bss"
                            },
                            symbol,
                            *size,
                            u32::from(*alignment),
                            *thread_local,
                        )
                        .map_err(err)?,
                    D::File { index, path } => debug.file(*index, path.clone()).map_err(err)?,
                    D::Loc {
                        file,
                        line: row,
                        column,
                        prologue_end,
                    } => {
                        debug
                            .loc(*file, *row, *column, *prologue_end, current, &result)
                            .map_err(err)?;
                    }
                    D::Cfi(_) => unreachable!("CFI uses its own entry"),
                }
                continue;
            }
            program::Entry::Symbolic(spec, word) => {
                use keel_asm_ir::{PageKind as P, SymbolicInstruction as S};
                spec.validate().map_err(err)?;
                validate_macho_symbol(spec.target()).map_err(err)?;
                let offset = instruction_position(&result, current).map_err(err)?;
                let word = match word {
                    Some(word) => word,
                    None => crate::encode_instruction(&spec.zero_instruction(), features)
                        .map_err(err)?,
                };
                record_instructions(line, current, offset, 1);
                let offset = offset as usize;
                match spec {
                    S::Conditional { .. } | S::Compare { .. } | S::TestBit { .. } => {
                        branches.push(Branch {
                            section: current,
                            line,
                            offset,
                            spec: BranchSpec::Encoded {
                                word,
                                width: if matches!(spec, S::TestBit { .. }) {
                                    14
                                } else {
                                    19
                                },
                                target: spec.target(),
                            },
                        });
                    }
                    S::Address { register, .. } => addresses.push((
                        current,
                        line,
                        offset,
                        u32::from(*register),
                        relocate::Expression {
                            name: spec.target(),
                            modifier: None,
                            addend: 0,
                        },
                    )),
                    S::PageAddress { kind, .. } | S::PageOffset { kind, .. } => {
                        let page = matches!(spec, S::PageAddress { .. });
                        let kind = match (kind, page) {
                            (P::Direct, true) => crate::RelocationKind::Page21,
                            (P::Direct, false) => crate::RelocationKind::PageOff12,
                            (P::Got, true) => crate::RelocationKind::GotPage21,
                            (P::Got, false) => crate::RelocationKind::GotPageOff12,
                            (P::ThreadLocal, true) => crate::RelocationKind::TlvpPage21,
                            (P::ThreadLocal, false) => crate::RelocationKind::TlvpPageOff12,
                        };
                        let offset = u32::try_from(offset)
                            .map_err(|_| err("relocation offset exceeds 32 bits".into()))?;
                        if spec.target().starts_with('L') {
                            relocation_lines.insert((current, offset), line);
                        }
                        result.relocations.push(crate::Relocation {
                            section: current,
                            size: 4,
                            subtract_symbol: None,
                            offset,
                            symbol: spec.target().into(),
                            kind,
                            addend: 0,
                        });
                    }
                }
                data::instruction(&mut result, current, &word.to_le_bytes()).map_err(err)?;
                continue;
            }
            program::Entry::Branch(link, target) => {
                validate_macho_symbol(target).map_err(err)?;
                let offset = instruction_position(&result, current).map_err(err)?;
                record_instructions(line, current, offset, 1);
                let opcode = if link {
                    keel_asm_ir::Opcode::BL_only_branch_imm
                } else {
                    keel_asm_ir::Opcode::B_only_branch_imm
                };
                branches.push(Branch {
                    section: current,
                    line,
                    offset: offset as usize,
                    spec: BranchSpec::Encoded {
                        word: crate::generated::ENCODINGS[opcode.index()].base,
                        width: 26,
                        target,
                    },
                });
                data::instruction(&mut result, current, &[0; 4]).map_err(err)?;
                continue;
            }
            program::Entry::Instruction(instruction) => {
                let offset = instruction_position(&result, current).map_err(err)?;
                let word = crate::encode_instruction(instruction, features).map_err(err)?;
                record_instructions(line, current, offset, 1);
                data::instruction(&mut result, current, &word.to_le_bytes()).map_err(err)?;
                continue;
            }
            program::Entry::Words(words) => {
                // One statement per word, from `line`. Each keeps the
                // section and its alignment, so only the first can fail.
                let offset = instruction_position(&result, current).map_err(err)?;
                record_instructions(line, current, offset, words.len());
                data::instructions(&mut result, current, words, line)?;
                continue;
            }
            program::Entry::Label(name) => {
                validate_macho_symbol(name).map_err(err)?;
                definitions
                    .label(name, data::Location::at(&result, current))
                    .map_err(err)?;
                continue;
            }
            program::Entry::Text(raw) => raw,
        };
        let mut s = raw.trim_fast();
        while let Some((name, rest)) = symbol_separator(s, ':').map_err(err)?.filter(|(name, _)| {
            name.starts_with('"') || !name.trim_fast().contains(['"', ' ', '\t'])
        }) {
            let name = macho_symbol(name.trim_fast(), &arena).map_err(err)?;
            definitions
                .label(name, data::Location::at(&result, current))
                .map_err(err)?;
            s = rest.trim_fast();
        }
        if s.is_empty() {
            continue;
        }
        if let Some((name, expression)) = symbol_separator(s, '=')
            .map_err(err)?
            .filter(|(name, _)| name.starts_with('"') || is_symbol(name.trim_fast()))
        {
            let name = macho_symbol(name.trim_fast(), &arena).map_err(err)?;
            let expression = definitions
                .expression(expression, data::Location::at(&result, current))
                .map_err(err)?;
            definitions.assign(name, line, expression).map_err(err)?;
            continue;
        }
        if !record_words
            && let Some(&cached) = fixed_words.get(next_word)
            && cached >> 32 == statement as u64
        {
            next_word += 1;
            // Layout may have moved since encoding. Keep the same executable
            // section/alignment checks and final metric positions on replay.
            let offset = instruction_position(&result, current).map_err(err)?;
            record_instructions(line, current, offset, 1);
            data::instruction(&mut result, current, &(cached as u32).to_le_bytes()).map_err(err)?;
            continue;
        }
        let (op, operands) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
        let operands = operands.trim_fast();
        let op = lower(op);
        if (op == ".loc" || op.starts_with(".cfi_")) && !data::is_code(&result, current) {
            return Err(err(if op == ".loc" {
                ".loc requires __text or another executable section".into()
            } else {
                "CFI directives require __text or another executable section".into()
            }));
        }
        if debug
            .directive(
                &op,
                operands,
                current,
                data::position(&result, current),
                line,
            )
            .map_err(err)?
        {
            continue;
        }
        if op == ".loh" {
            let (kind, operands) = operands
                .split_once(char::is_whitespace)
                .ok_or_else(|| err("expected LOH kind and symbols".into()))?;
            let kind = match kind {
                "AdrpAdrp" | "1" => 1,
                "AdrpLdr" | "2" => 2,
                "AdrpAddLdr" | "3" => 3,
                "AdrpLdrGotLdr" | "4" => 4,
                "AdrpAddStr" | "5" => 5,
                "AdrpLdrGotStr" | "6" => 6,
                "AdrpAdd" | "7" => 7,
                "AdrpLdrGot" | "8" => 8,
                _ => return Err(err("invalid LOH kind".into())),
            };
            let args = memory::operands(operands.trim_fast()).map_err(err)?;
            let arity = if matches!(kind, 1 | 2 | 7 | 8) { 2 } else { 3 };
            count(&args, arity, arity).map_err(err)?;
            let mut names = [""; 3];
            for (out, name) in names.iter_mut().zip(args.iter()) {
                *out = macho_symbol(name, &arena).map_err(err)?;
            }
            loh.push((line, kind, names, arity));
            continue;
        }
        if op == ".build_version" {
            if has_build_version {
                return Err(err("duplicate .build_version".into()));
            }
            result.build_version = data::build_version(operands).map_err(err)?;
            has_build_version = true;
            continue;
        }
        if op == ".ascii" || op == ".asciz" {
            let mut bytes = keel_asm_ir::macho::unquote(operands).map_err(err)?;
            if op == ".asciz" {
                bytes.push(0);
            }
            data::append(&mut result, current, &bytes).map_err(err)?;
            continue;
        }
        let args = memory::operands(operands).map_err(err)?;
        if op == ".uleb128" || op == ".sleb128" {
            count(&args, 1, usize::MAX).map_err(err)?;
            for arg in args.iter() {
                let expression = definitions
                    .expression(arg, data::Location::at(&result, current))
                    .map_err(err)?;
                leb.append(&mut result, current, line, op == ".sleb128", &expression)
                    .map_err(err)?;
            }
            continue;
        }
        if op == ".set" {
            count(&args, 2, 2).map_err(err)?;
            let name = macho_symbol(args[0], &arena).map_err(err)?;
            let expression = definitions
                .expression(args[1], data::Location::at(&result, current))
                .map_err(err)?;
            definitions.assign(name, line, expression).map_err(err)?;
            continue;
        }
        if let Some(width) = data::width(&op) {
            count(&args, 1, usize::MAX).map_err(err)?;
            for argument in args.iter().copied() {
                let modifier = split_unquoted(argument, "@GOT").map_err(err)?;
                let got = modifier.is_some();
                if let Some((_, suffix)) = modifier
                    && suffix
                        .chars()
                        .next()
                        .is_some_and(|c| !c.is_whitespace() && c != '+' && c != '-')
                {
                    return Err(err("data GOT pointers require the @GOT modifier".into()));
                }
                let expression: &str = if let Some((head, tail)) = modifier {
                    let mut text = bumpalo::collections::String::with_capacity_in(
                        head.len() + tail.len(),
                        &arena,
                    );
                    text.push_str(head);
                    text.push_str(tail);
                    text.into_bump_str()
                } else {
                    argument
                };
                let (expression, right_shift) = data_shift(expression)
                    .map_err(err)?
                    .unwrap_or((expression, 0));
                let location = data::Location::at(&result, current);
                DataFixup {
                    line,
                    location,
                    width,
                    expression: definitions.expression(expression, location).map_err(err)?,
                    right_shift,
                    got,
                }
                .emit(&mut result, &mut data_fixups)
                .map_err(err)?;
            }
            continue;
        }
        match op.as_ref() {
            ".comm" => {
                count(&args, 2, 3).map_err(err)?;
                let name = macho_symbol(args[0], &arena).map_err(err)?;
                let size = u64::try_from(integer(args[1]).map_err(err)?)
                    .map_err(|_| err("invalid common size".into()))?;
                let alignment = args
                    .get(2)
                    .map_or(Ok(0), |s| unsigned(s, 15))
                    .map_err(err)? as u8;
                if size == 0 || common.insert(name, (size, alignment)).is_some() {
                    return Err(err("empty or duplicate common definition".into()));
                }
                bindings.mark(name, line, ".globl").map_err(err)?;
                continue;
            }
            ".subsections_via_symbols" => {
                count(&args, 0, 0).map_err(err)?;
                result.subsections_via_symbols = true;
                continue;
            }
            ".text" | ".data" | ".const" | ".const_data" | ".bss" => {
                count(&args, 0, 0).map_err(err)?;
                current = match op.as_ref() {
                    ".text" => 0,
                    ".const" => {
                        data::select(&mut result, "__TEXT", "__const", crate::SectionKind::Data)
                            .map_err(err)?
                    }
                    ".const_data" => {
                        data::select(&mut result, "__DATA", "__const", crate::SectionKind::Data)
                            .map_err(err)?
                    }
                    ".bss" => {
                        data::select(&mut result, "__DATA", "__bss", crate::SectionKind::ZeroFill)
                            .map_err(err)?
                    }
                    _ => data::select(&mut result, "__DATA", "__data", crate::SectionKind::Data)
                        .map_err(err)?,
                };
                continue;
            }
            ".section" => {
                current = data::section(&mut result, &args).map_err(err)?;
                continue;
            }
            ".globl"
            | ".global"
            | ".extern"
            | ".private_extern"
            | ".weak_reference"
            | ".weak_definition"
            | ".weak_def_can_be_hidden"
            | ".no_dead_strip" => {
                count(&args, 1, usize::MAX).map_err(err)?;
                for name in args.iter().copied() {
                    let name = macho_symbol(name, &arena).map_err(err)?;
                    bindings.mark(name, line, &op).map_err(err)?;
                }
                continue;
            }
            ".p2align" => {
                if args.is_empty() || args.len() > 3 {
                    return Err(err("expected 1..=3 alignment operands".into()));
                }
                let power = unsigned(args[0], 16).map_err(err)?;
                let fill = args
                    .get(1)
                    .filter(|s| !s.is_empty())
                    .map(|s| unsigned(s, 255))
                    .transpose()
                    .map_err(err)?
                    .map(|n| n as u8);
                let maximum = args
                    .get(2)
                    .map(|s| unsigned(s, u32::MAX as i64))
                    .transpose()
                    .map_err(err)?
                    .map(u64::from);
                if maximum == Some(0) {
                    return Err(err("alignment maximum byte count must be positive".into()));
                }
                data::align_with(&mut result, current, power, fill, maximum).map_err(err)?;
                continue;
            }
            ".space" | ".zero" => {
                count(&args, 1, 2).map_err(err)?;
                let amount = u64::from(unsigned(args[0], u32::MAX as i64).map_err(err)?);
                let fill = args
                    .get(1)
                    .map(|s| unsigned(s, 255))
                    .transpose()
                    .map_err(err)?
                    .unwrap_or(0) as u8;
                data::reserve(&mut result, current, amount, fill).map_err(err)?;
                continue;
            }
            ".zerofill" | ".tbss" => {
                let tls = op == ".tbss";
                let (section_name, name, size, alignment) =
                    data::allocation(&args, tls, &arena).map_err(err)?;
                definitions
                    .zero_fill(&mut result, section_name, name, size, alignment, tls)
                    .map_err(err)?;
                continue;
            }
            _ if op.starts_with('.') => {
                return Err(if preprocess::is_directive(&op) {
                    Error::preprocess_directive(line, &op)
                } else {
                    err(format!("unsupported directive `{op}`"))
                });
            }
            _ => {}
        }
        let offset = instruction_position(&result, current).map_err(err)?;
        let (op, args) = if op.contains('.')
            || op == "mov"
                && args
                    .first()
                    .is_some_and(|s| s.starts_with(['b', 'h', 's', 'd']))
                && args
                    .get(1)
                    .is_some_and(|s| s.contains('[') && !s.contains('.'))
        {
            vector::apple_syntax(&op, args, &arena).map_err(err)?
        } else {
            (op.as_ref(), args)
        };
        record_instructions(line, current, offset, 1);
        if let Some(spec) = control::branch(op, &args, &arena).map_err(err)? {
            if relocate::displacement(spec.target).map_err(err)?.is_none() {
                let expression = relocate::expression(spec.target, &arena).map_err(err)?;
                if expression.modifier.is_some() {
                    return Err(err("branch targets do not accept symbol modifiers".into()));
                }
            }
            branches.push(Branch {
                section: current,
                line,
                offset: offset as usize,
                spec: BranchSpec::Text(spec),
            });
            data::instruction(&mut result, current, &[0; 4]).map_err(err)?;
            continue;
        }
        if let Some((word, mut relocation)) =
            relocate::instruction(op, &args, &arena).map_err(err)?
        {
            relocation.section = current;
            relocation.offset = offset
                .try_into()
                .map_err(|_| err("text offset exceeds 32 bits".into()))?;
            if relocation.symbol.starts_with('L') {
                relocation_lines.insert((current, relocation.offset), line);
            }
            result.relocations.push(relocation);
            data::instruction(&mut result, current, &word.to_le_bytes()).map_err(err)?;
            continue;
        }
        if op == "adr" || op == "adrp" {
            count(&args, 2, 2).map_err(err)?;
            let word = if let Some(delta) = relocate::displacement(args[1]).map_err(err)? {
                relocate::address_word(op, args[0], delta).map_err(err)?
            } else {
                let expr = relocate::expression(args[1], &arena).map_err(err)?;
                if expr.modifier.is_some() {
                    return Err(err("adr does not accept symbol modifiers".into()));
                }
                addresses.push((
                    current,
                    line,
                    offset as usize,
                    reg(args[0], false, true).map_err(err)?.number,
                    expr,
                ));
                relocate::address_word("adr", args[0], 0).map_err(err)?
            };
            data::instruction(&mut result, current, &word.to_le_bytes()).map_err(err)?;
            continue;
        }
        let word = concrete_instruction(op, &args, features).map_err(err)?;
        if record_words && let Ok(statement) = u32::try_from(statement) {
            fixed_words.push((u64::from(statement) << 32) | u64::from(word));
        }
        data::instruction(&mut result, current, &word.to_le_bytes()).map_err(err)?;
    }
    let Definitions {
        prefix: _,
        mut labels,
        order: mut label_order,
        aliases,
    } = definitions;
    let symbolic_leb = leb.index != 0;
    // Resolve assignments before instruction fixups so function aliases (including
    // Clang's TLS initialization wrapper aliases) retain their defining section.
    // Iteration admits forward/chained assignments and diagnoses unresolved cycles.
    let (constants, alias_definitions) =
        resolve_assignments(aliases, &mut labels, &mut label_order, &bindings)?;
    let mut atoms = atoms::Atoms::new(
        &arena,
        &label_order,
        &bindings,
        &mut labels,
        prefix,
        result.subsections_via_symbols,
    );
    if result.subsections_via_symbols {
        for (line, add, sub) in leb.differences {
            if let (Some(a), Some(b)) = (labels.get(&add), labels.get(&sub))
                && !atoms.same((add, *a), (sub, *b))
            {
                return Err(Error::new(
                    line,
                    "LEB128 symbol differences must stay within one linker atom",
                ));
            }
        }
    }
    fix_branches(
        branches,
        &labels,
        &bindings,
        &atoms,
        &mut result,
        &mut relocation_lines,
        features,
    )?;
    fix_addresses(addresses, &labels, &atoms, &mut result)?;
    debug.finish(&mut result, &mut labels, prefix)?;
    fix_data(
        data_fixups,
        &constants,
        &labels,
        &atoms,
        &mut result,
        &mut relocation_lines,
    )?;
    link_hints(loh, &labels, &atoms, &mut result)?;
    if result.subsections_via_symbols {
        atoms.rebase(&mut result, &mut labels, &bindings, prefix)?;
    }
    let Bindings {
        globals,
        weak_definitions,
        weak_references,
        no_dead_strip,
        ..
    } = bindings;
    // A compact program's assembly goes straight to the Mach-O writer, which
    // drops temporary `L` labels that are neither global nor a relocation's
    // symbol, then orders the remaining (far fewer) symbols itself. Omit
    // those labels and skip sorting; other assemblies keep every symbol in
    // name order, as does a pass whose symbol locations seed another pass.
    let compact = matches!(source, program::Input::Compact(_)) && !symbolic_leb;
    // Label names are unique; dedupe the other (mostly repeated) references
    // here so that only distinct names are sorted.
    let mut names = if compact {
        // Look up only the global and relocated names, not every label.
        let mut names = BumpVec::from_iter_in(
            labels.keys().copied().filter(|n| !n.starts_with('L')),
            &arena,
        );
        let mut kept = FxHashSet::default();
        let referenced = result
            .relocations
            .iter()
            .flat_map(|r| std::iter::once(r.symbol.as_str()).chain(r.subtract_symbol.as_deref()));
        for name in globals.keys().copied().chain(referenced) {
            if name.starts_with('L')
                && let Some((&label, _)) = labels.get_key_value(name)
                && kept.insert(label)
            {
                names.push(label);
            }
        }
        names
    } else {
        BumpVec::from_iter_in(labels.keys().copied(), &arena)
    };
    let mut others = FxHashSet::default();
    let mut add = |name| {
        if !labels.contains_key(name) && others.insert(name) {
            names.push(name);
        }
    };
    for &name in globals
        .keys()
        .chain(weak_definitions.keys())
        .chain(weak_references.keys())
        .chain(no_dead_strip.keys())
    {
        add(name);
    }
    for relocation in &result.relocations {
        for name in std::iter::once(&relocation.symbol).chain(relocation.subtract_symbol.iter()) {
            if name.starts_with('L')
                && !labels.contains_key(name.as_str())
                && !globals.contains_key(name.as_str())
            {
                return Err(Error::new(
                    relocation_lines
                        .get(&(relocation.section, relocation.offset))
                        .copied()
                        .unwrap_or(0),
                    format!("undefined local symbol `{name}`"),
                ));
            }
            add(name.as_str());
        }
    }
    if !compact {
        names.sort_unstable_by(|a, b| name_order(a, b));
    }
    for name in common.keys() {
        if labels.contains_key(name) {
            return Err(Error::new(
                globals[name].line,
                "common symbol also has a section definition",
            ));
        }
    }
    result.symbols = names
        .into_iter()
        .map(|name| {
            let location = labels.get(&name);
            let definition = alias_definitions.get(name).copied().unwrap_or(name);
            let global = globals.get(name);
            let weak = weak_definitions.get(definition);
            Symbol {
                common: common.get(name).copied(),
                global: location.is_none() || global.is_some(),
                private_extern: global.is_some_and(|g| g.private),
                weak_reference: location.is_none() && weak_references.contains_key(name),
                weak_definition: weak.is_some(),
                no_dead_strip: no_dead_strip.contains_key(name),
                weak_can_be_hidden: weak.copied().unwrap_or(false),
                offset: location.map(|l| l.offset),
                section: location.map(|l| l.section),
                name: name.to_string(),
            }
        })
        .collect();
    Ok((result, symbolic_leb, locations))
}
/// The value of each constant `.set` assignment.
type Constants<'a> = BTreeMap<&'a str, i128>;
/// Resolve `.set` assignments in rounds, so forward and chained assignments
/// work, into label aliases and constants. Each alias joins `label_order`
/// beside its target. Returns the constants and each alias's defining symbol.
fn resolve_assignments<'a>(
    mut aliases: Assignments<'a>,
    labels: &mut Labels<'a>,
    label_order: &mut BumpVec<'_, (&'a str, data::Location)>,
    bindings: &Bindings<'a>,
) -> Result<(Constants<'a>, BTreeMap<&'a str, &'a str>), Error> {
    let mut constants = BTreeMap::new();
    let mut alias_definitions = BTreeMap::new();
    // Each alias with the one before it of the same target, and the last of each target.
    let mut names = Vec::new();
    let mut newest = FxHashMap::default();
    while !aliases.is_empty() {
        let mut resolved = Vec::new();
        for (&name, (line, expr)) in &aliases {
            let err = |message| Error::new(*line, message);
            if labels.contains_key(name) {
                return Err(err("assignment conflicts with label"));
            }
            if expr.subtract.is_none()
                && let Some(add) = expr.add
                && let Some(target) = labels.get(add).copied()
            {
                if expr.constant != 0 {
                    return Err(err(
                        "section-symbol aliases with nonzero addends require unsupported Mach-O alternate-entry semantics",
                    ));
                }
                labels.insert(name, target);
                // Exact aliases take the defining symbol's weak attributes,
                // replacing annotations on the alias itself. Keep this identity
                // separate from locations, visibility and linker-atom ownership.
                alias_definitions.insert(name, alias_definitions.get(add).copied().unwrap_or(add));
                let older = newest.insert(add, names.len());
                names.push((name, older));
                resolved.push(name);
                continue;
            }
            let value = match (expr.add, expr.subtract) {
                (Some(add), Some(sub)) => {
                    let (Some(a), Some(b)) = (labels.get(add), labels.get(sub)) else {
                        continue;
                    };
                    if a.section != b.section {
                        return Err(err("assignments require a same-section difference"));
                    }
                    expr.constant
                        .checked_add(i128::from(a.offset) - i128::from(b.offset))
                        .ok_or_else(|| err("assignment overflow"))?
                }
                (None, None) => expr.constant,
                (Some(add), None) => {
                    let Some(value) = constants.get(add).copied() else {
                        continue;
                    };
                    expr.constant
                        .checked_add(value)
                        .ok_or_else(|| err("assignment overflow"))?
                }
                _ => {
                    return Err(err(
                        "assignments require constants, symbol aliases or same-section differences",
                    ));
                }
            };
            if bindings.globals.contains_key(name) || bindings.weak_definitions.contains_key(name) {
                return Err(err(
                    "exported absolute symbol assignments require unsupported Mach-O N_ABS semantics",
                ));
            }
            constants.insert(name, value);
            resolved.push(name);
        }
        if resolved.is_empty() {
            let (_, (line, _)) = aliases.first_key_value().unwrap();
            return Err(Error::new(*line, "undefined or cyclic symbol assignment"));
        }
        for name in resolved {
            aliases.remove(name);
        }
    }
    // Source order is significant for temporary labels at atom ends. Keep aliases
    // beside their target, rather than assigning them to whichever function
    // happened to be parsed last.
    if !names.is_empty() {
        let bump = label_order.bump();
        let mut order = BumpVec::with_capacity_in(label_order.len() + names.len(), bump);
        let mut pending = Vec::<usize>::new();
        for &(label, location) in &*label_order {
            order.push((label, location));
            pending.extend(newest.get(label));
            while let Some(index) = pending.pop() {
                let (name, older) = names[index];
                order.push((name, location));
                pending.extend(older);
                pending.extend(newest.get(name));
            }
        }
        *label_order = order;
    }
    Ok((constants, alias_definitions))
}
/// Encode each branch and literal load against a local target, or record a
/// `Branch26` relocation when the target is external or in another atom.
fn fix_branches<'a>(
    branches: BumpVec<'a, Branch<'a>>,
    labels: &Labels<'a>,
    bindings: &Bindings<'a>,
    atoms: &atoms::Atoms<'a>,
    result: &mut Assembly,
    relocation_lines: &mut FxHashMap<(usize, u32), usize>,
    features: crate::TargetFeatures,
) -> Result<(), Error> {
    let arena = branches.bump();
    for branch in branches {
        let err = |message| Error::new(branch.line, message);
        let (kind, width, target, symbol) = match &branch.spec {
            BranchSpec::Text(spec) => {
                (control::Kind(spec.encoding), spec.width, spec.target, false)
            }
            BranchSpec::Encoded { width, target, .. } => (
                control::Kind(keel_asm_ir::Opcode::B_only_branch_imm),
                *width,
                *target,
                true,
            ),
        };
        let displacement = if symbol {
            None
        } else {
            relocate::displacement(target).map_err(err)?
        };
        let delta = if let Some(delta) = displacement {
            delta
        } else {
            let expr = if symbol {
                relocate::Expression {
                    name: target,
                    modifier: None,
                    addend: 0,
                }
            } else {
                relocate::expression(target, arena).map_err(err)?
            };
            let target = labels.get(expr.name);
            let same_atom = |target: &data::Location| {
                target.section == branch.section
                    && (!result.subsections_via_symbols
                        || atoms.contains(
                            data::Location {
                                section: branch.section,
                                offset: branch.offset as u64,
                            },
                            (expr.name, *target),
                        ))
            };
            let in_atom = target.is_some_and(same_atom);
            if width == 26
                && (target.is_some() && !in_atom
                    || target.is_none() && !bindings.is_temporary(expr.name))
            {
                if expr.addend % 4 != 0 {
                    return Err(err("branch addend must be 4-byte aligned".into()));
                }
                let offset = branch
                    .offset
                    .try_into()
                    .map_err(|_| err("text offset exceeds 32 bits".into()))?;
                if expr.name.starts_with('L') {
                    relocation_lines.insert((branch.section, offset), branch.line);
                }
                result.relocations.push(crate::Relocation {
                    section: branch.section,
                    size: 4,
                    subtract_symbol: None,
                    offset,
                    symbol: expr.name.to_string(),
                    kind: crate::RelocationKind::Branch26,
                    addend: expr.addend,
                });
                0
            } else {
                let target = target
                    .ok_or_else(|| err(format!("undefined local {kind} target `{}`", expr.name)))?;
                if target.section != branch.section {
                    return Err(err(format!(
                        "{kind} targets must be in the same executable section"
                    )));
                }
                if !in_atom {
                    return Err(err(format!(
                        "{kind} requires a target in the same linker atom"
                    )));
                }
                target.offset as i64 + expr.addend - branch.offset as i64
            }
        };
        let word = match branch.spec {
            BranchSpec::Text(spec) => spec.encode(delta, features).map_err(err)?,
            BranchSpec::Encoded { word, .. } => {
                // B/BL start imm26 at bit zero. Conditional, compare and
                // test-bit branches start their immediate at bit five.
                let shift = if width == 26 { 0 } else { 5 };
                word | (control::branch_immediate(delta, width, kind).map_err(err)? << shift)
            }
        };
        data::bytes_mut(result, branch.section).map_err(err)?[branch.offset..branch.offset + 4]
            .copy_from_slice(&word.to_le_bytes());
    }
    Ok(())
}
/// Encode each `adr` against its target in the same section and atom.
fn fix_addresses<'a>(
    addresses: BumpVec<'_, (usize, usize, usize, u32, relocate::Expression<'a>)>,
    labels: &Labels<'a>,
    atoms: &atoms::Atoms<'a>,
    result: &mut Assembly,
) -> Result<(), Error> {
    for (section, line, offset, destination, expr) in addresses {
        let target = labels.get(expr.name).ok_or_else(|| {
            Error::new(
                line,
                format!("adr requires a defined text symbol `{}`", expr.name),
            )
        })?;
        if target.section != section {
            return Err(Error::new(
                line,
                "adr requires a target in the same text section",
            ));
        }
        if result.subsections_via_symbols
            && !atoms.contains(
                data::Location {
                    section,
                    offset: offset as u64,
                },
                (expr.name, *target),
            )
        {
            return Err(Error::new(
                line,
                "adr requires a target in the same linker atom; use adrp/add across atoms",
            ));
        }
        let word = relocate::address_word_register(
            "adr",
            destination,
            target.offset as i64 + expr.addend - offset as i64,
        )
        .map_err(|e| Error::new(line, e))?;
        data::bytes_mut(result, section).map_err(|e| Error::new(line, e))?[offset..offset + 4]
            .copy_from_slice(&word.to_le_bytes());
    }
    Ok(())
}
/// Patch each data fixup that resolves to a constant or a same-atom
/// difference, and record a relocation for the rest.
fn fix_data<'a>(
    data_fixups: BumpVec<'_, DataFixup<'a>>,
    constants: &Constants<'a>,
    labels: &Labels<'a>,
    atoms: &atoms::Atoms<'a>,
    result: &mut Assembly,
    relocation_lines: &mut FxHashMap<(usize, u32), usize>,
) -> Result<(), Error> {
    for fixup in data_fixups {
        let mut expr = fixup.expression;
        if fixup.got {
            let target = expr
                .add
                .take()
                .ok_or_else(|| Error::new(fixup.line, "GOT pointer requires a symbol"))?;
            let sub = expr
                .subtract
                .as_ref()
                .and_then(|s| labels.get(s))
                .ok_or_else(|| {
                    Error::new(
                        fixup.line,
                        "GOT pointer requires a defined subtraction label",
                    )
                })?;
            if fixup.width != 4 || sub.section != fixup.location.section {
                return Err(Error::new(
                    fixup.line,
                    "GOT pointer requires .long symbol@GOT-label in the same section",
                ));
            }
            let addend = expr
                .constant
                .checked_add(i128::from(fixup.location.offset) - i128::from(sub.offset))
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| {
                    Error::new(fixup.line, "GOT pointer addend exceeds signed 32 bits")
                })?;
            if addend != 0 {
                return Err(Error::new(
                    fixup.line,
                    "GOT pointers require zero addend and subtraction of their own address",
                ));
            }
            let offset = u32::try_from(fixup.location.offset)
                .map_err(|_| Error::new(fixup.line, "GOT relocation offset exceeds 32 bits"))?;
            if target.starts_with('L') {
                relocation_lines.insert((fixup.location.section, offset), fixup.line);
            }
            result.relocations.push(crate::Relocation {
                section: fixup.location.section,
                size: 4,
                subtract_symbol: None,
                offset,
                symbol: target.to_string(),
                kind: crate::RelocationKind::PointerToGot,
                addend: i64::from(addend),
            });
            continue;
        }
        let overflow = || Error::new(fixup.line, "data expression overflow");
        for (symbol, sign) in [(&mut expr.add, 1), (&mut expr.subtract, -1)] {
            if let Some(value) = symbol.and_then(|name| constants.get(name)) {
                *symbol = None;
                expr.constant = value
                    .checked_mul(sign)
                    .and_then(|value| expr.constant.checked_add(value))
                    .ok_or_else(overflow)?;
            }
        }
        let resolved = match (expr.add, expr.subtract) {
            (None, None) => true,
            (None, Some(_)) => {
                return Err(Error::new(
                    fixup.line,
                    "constant assignment cannot be combined with a symbol difference",
                ));
            }
            (Some(_), None) => false,
            (Some(add), Some(subtract)) if add == subtract => true,
            (Some(add), Some(subtract)) => match (labels.get(add), labels.get(subtract)) {
                (Some(a), Some(b))
                    if a.section == b.section
                        && (!result.subsections_via_symbols
                            || atoms.same((add, *a), (subtract, *b))) =>
                {
                    expr.constant = expr
                        .constant
                        .checked_add(i128::from(a.offset) - i128::from(b.offset))
                        .ok_or_else(overflow)?;
                    true
                }
                _ => false,
            },
        };
        let constant = expr.constant;
        if resolved {
            let bytes = data::value(
                data::shift_value(constant, fixup.right_shift)
                    .map_err(|e| Error::new(fixup.line, e))?,
                fixup.width,
            )
            .map_err(|e| Error::new(fixup.line, e))?;
            let out = data::bytes_mut(result, fixup.location.section)
                .map_err(|e| Error::new(fixup.line, e))?;
            let offset = fixup.location.offset as usize;
            out[offset..offset + usize::from(fixup.width)].copy_from_slice(&bytes);
        } else {
            if fixup.right_shift != 0
                || fixup.width < 4
                || (fixup.width != 8 && expr.subtract.is_none())
            {
                return Err(Error::new(
                    fixup.line,
                    "symbolic data requires .quad pointers or .long/.quad differences",
                ));
            }
            data::value(constant, fixup.width).map_err(|e| Error::new(fixup.line, e))?;
            let offset =
                fixup.location.offset.try_into().map_err(|_| {
                    Error::new(fixup.line, "data relocation offset exceeds 32 bits")
                })?;
            let target = expr.add.unwrap();
            if target.starts_with('L') || expr.subtract.is_some_and(|name| name.starts_with('L')) {
                relocation_lines.insert((fixup.location.section, offset), fixup.line);
            }
            result.relocations.push(crate::Relocation {
                section: fixup.location.section,
                size: fixup.width,
                subtract_symbol: expr.subtract.map(str::to_string),
                offset,
                symbol: target.to_string(),
                kind: crate::RelocationKind::Unsigned,
                addend: constant as i64,
            });
        }
    }
    Ok(())
}
/// Check that each linker optimization hint names text instructions in one
/// section and atom, and record it.
fn link_hints<'a>(
    loh: BumpVec<'_, (usize, u8, [&'a str; 3], usize)>,
    labels: &Labels<'a>,
    atoms: &atoms::Atoms<'a>,
    result: &mut Assembly,
) -> Result<(), Error> {
    for (line, kind, names, arity) in loh {
        let mut offsets = [0; 3];
        let mut first = None;
        let mut hint_section = None;
        for (offset, name) in offsets.iter_mut().zip(&names[..arity]) {
            let location = *labels
                .get(name)
                .ok_or_else(|| Error::new(line, format!("undefined LOH symbol `{name}`")))?;
            if !data::is_code(result, location.section)
                || hint_section.is_some_and(|s| s != location.section)
                || location.offset % 4 != 0
                || location.offset >= data::position(result, location.section)
            {
                return Err(Error::new(
                    line,
                    "LOH symbols must reference text instructions",
                ));
            }
            if let Some((first_name, first_location)) = first {
                if result.subsections_via_symbols
                    && !atoms.same((first_name, first_location), (name, location))
                {
                    return Err(Error::new(
                        line,
                        "LOH symbols must belong to one linker atom",
                    ));
                }
            } else {
                first = Some((*name, location));
            }
            hint_section = Some(location.section);
            *offset = location.offset;
        }
        result
            .linker_optimization_hints
            .push(crate::LinkerOptimizationHint {
                section: hint_section.unwrap(),
                kind,
                offsets,
            });
    }
    Ok(())
}

/// `str` order, comparing eight bytes at a time inline: labels share long
/// prefixes (`Lfunction_block12`), which a `memcmp` call per comparison
/// handles slowly.
fn name_order(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while let (Some((x, rest_a)), Some((y, rest_b))) =
        (a.split_first_chunk::<8>(), b.split_first_chunk::<8>())
    {
        if x != y {
            return u64::from_be_bytes(*x).cmp(&u64::from_be_bytes(*y));
        }
        (a, b) = (rest_a, rest_b);
    }
    for (x, y) in a.iter().zip(b) {
        if x != y {
            return x.cmp(y);
        }
    }
    a.len().cmp(&b.len())
}

fn native_expression(e: &keel_asm_ir::Expression) -> data::Expression<'_> {
    data::Expression {
        add: e.add.as_deref(),
        subtract: e.subtract.as_deref(),
        constant: e.constant,
    }
}

#[cfg(test)]
mod layout_replay_tests {
    use super::*;

    #[test]
    fn fixed_words_match_fresh_encoding_on_every_symbolic_layout_pass() {
        let source = ".text\n.globl _f\n_f: mov x0, #7\nLstart: add x0, x0, #1\n\
            b Lend\nadr x1, Lend\nadrp x2, _external@PAGE\n\
            ldr x2, [x2, _external@PAGEOFF]\nLend: ret\n\
            .section __TEXT,__cold,regular,pure_instructions\n\
            /* across\nlines */ Lcold: fadd d0, d0, d1\nret\n\
            .section __DWARF,__debug_info,regular,debug\n\
            Lbase: .uleb128 Lfinish-Lbase\n.space 127\n\
            .uleb128 Lfinish-Lbase\nLfinish: .sleb128 Lbase-Lfinish\n\
            .quad Lend-Lstart\n.text\n.p2align 2\nnop\n";
        let input = program::Input::Text(source);
        let mut previous = None;
        let mut words = Vec::new();
        let mut widths = Vec::new();
        let mut passes = 0;
        for _ in 0..32 {
            let cached = assemble_pass(
                input,
                previous.as_ref(),
                true,
                crate::TargetFeatures::default(),
                Default::default(),
                &mut words,
                &mut widths.clone(),
            )
            .unwrap();
            let fresh = assemble_pass(
                input,
                previous.as_ref(),
                true,
                crate::TargetFeatures::default(),
                Default::default(),
                &mut Vec::new(),
                &mut widths,
            )
            .unwrap();
            assert_eq!(cached, fresh);
            passes += 1;
            let symbols: BTreeMap<_, _> = cached
                .0
                .symbols
                .iter()
                .filter_map(|s| {
                    Some((
                        s.name.clone(),
                        data::Location {
                            section: s.section?,
                            offset: s.offset?,
                        },
                    ))
                })
                .collect();
            if previous.as_ref() == Some(&symbols) {
                break;
            }
            previous = Some(symbols);
        }
        assert!(passes >= 3);
        assert_eq!(words.len(), 6); // branches, ADR and symbol relocations excluded
    }
}

#[cfg(test)]
mod name_order_tests {
    #[test]
    fn matches_str_order() {
        let names = [
            "",
            "L",
            "La",
            "Lsqlite3VdbeExec_block447",
            "Lsqlite3VdbeExec_block45",
            "Lsqlite3VdbeExec_block4",
            "Lsqlite3VdbeExec",
            "Lsqlite3Vdbe",
            "_sqlite3",
            "_sqlite3_",
            "ltmp_section1",
            "Z",
            "a$b",
            "a.b",
            "abcdefgh",
            "abcdefghi",
            "abcdefgg",
            "abcdefgh\u{e9}",
            "abcdefgh\u{7f}",
        ];
        for a in names {
            for b in names {
                assert_eq!(super::name_order(a, b), a.cmp(b), "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn integer_accepts_i64_min_and_rejects_out_of_range() {
        assert_eq!(super::integer("-9223372036854775808").unwrap(), i64::MIN);
        assert_eq!(super::integer("#-9223372036854775808").unwrap(), i64::MIN);
        assert_eq!(super::integer("-0x8000000000000000").unwrap(), i64::MIN);
        assert_eq!(super::integer("9223372036854775807").unwrap(), i64::MAX);
        assert!(super::integer("9223372036854775808").is_err());
        assert!(super::integer("-9223372036854775809").is_err());
        assert!(super::integer("0x+1").is_err());
    }
}
