//! Thumb and Thumb-2 assembly for little-endian Arm ELF32.
//!
//! Local branches target labels in .text. Calls and addresses can use Arm REL relocations.

mod it;
mod operands;
mod output;

use crate::{Error, integer_radix};
use object::{SymbolKind, elf};
use operands::{low_pair, memory, scaled, stack};
use std::collections::BTreeMap;

/// Assemble unified Thumb syntax into an EABI5 relocatable object.
///
/// Global code definitions and labels marked with `.thumb_func` or `.type name,%function`
/// are Thumb functions. See the crate README for supported instructions.
///
/// # Errors
///
/// Reports a source line for unsupported syntax, invalid operands, duplicate labels,
/// unresolved narrow branches and displacements that do not fit. Object errors use line zero.
pub fn assemble(source: &str) -> Result<Vec<u8>, Error> {
    let mut assembly = Assembly::default();
    for (index, line) in source.lines().enumerate() {
        let line = line.split_once('@').map_or(line, |(code, _)| code);
        let line = line.split_once("//").map_or(line, |(code, _)| code);
        for statement in line.split(';') {
            assembly.statement(statement.trim(), index + 1)?;
        }
    }
    assembly.finish()
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Area {
    #[default]
    Text,
    Data,
    Bss,
}

#[derive(Default)]
struct Label {
    location: Option<(Area, u32)>,
    global: bool,
    kind: Option<SymbolKind>,
}

struct Reference<'a> {
    area: Area,
    offset: u32,
    name: &'a str,
    r_type: u32,
}

#[derive(Default)]
struct Assembly<'a> {
    area: Area,
    align: [u32; 3],
    text: Vec<u8>,
    data: Vec<u8>,
    bss: u32,
    references: Vec<Reference<'a>>,
    it: it::It,
    symbols: BTreeMap<&'a str, Label>,
    branches: Vec<Branch<'a>>,
    thumb_func: Option<usize>,
    vfp_args: bool,
}

struct Branch<'a> {
    line: usize,
    offset: usize,
    target: &'a str,
    kind: BranchKind,
}

enum BranchKind {
    Conditional(u16),
    Always,
    Call,
}

impl<'a> Assembly<'a> {
    fn statement(&mut self, mut code: &'a str, line: usize) -> Result<(), Error> {
        // A relocation operand such as #:lower16:counter also contains colons.
        while let Some((name, rest)) = code.split_once(':')
            && !name.trim().contains(char::is_whitespace)
        {
            if self.it.active() {
                return Err(Error::new(line, "label inside IT block"));
            }
            self.define(name.trim(), line)?;
            code = rest.trim_start();
        }
        if code.is_empty() {
            return Ok(());
        }
        let (name, args) = code.split_once(char::is_whitespace).unwrap_or((code, ""));
        let name = name.to_ascii_lowercase();
        let args = args.trim();
        let operands: Vec<_> = args.split(',').map(str::trim).collect();
        let mut op = name.as_str();
        if op.starts_with('.') {
            if self.it.active() {
                return Err(Error::new(line, "directive inside IT block"));
            }
            if !matches!(op, ".inst.n" | ".inst.w") {
                return self.directive(op, &operands, line);
            }
        }
        if self.area != Area::Text {
            return Err(Error::new(line, "instructions require .text"));
        }
        if let Some(tail) = op.strip_prefix("it") {
            let half = self.it.begin(tail, args, line)?;
            self.halfword(half);
            return Ok(());
        }
        if self.it.active() {
            op = self.it.consume(op, &operands, line)?;
        }
        let half = match (op, operands.as_slice()) {
            ("push" | "pop", _) => {
                let half = stack(op, args, line)?;
                if self.it.active() && half & 0xff00 == 0xbd00 {
                    return Err(Error::new(line, "pop to pc must end its IT block"));
                }
                half
            }
            ("ldr" | "str" | "ldrb" | "strb" | "ldrh" | "strh", _) => {
                memory(op, args, &mut self.align[Area::Text as usize], line)?
            }
            ("add" | "sub", [sp, imm]) if sp.eq_ignore_ascii_case("sp") => {
                let base = if op == "add" { 0xb000 } else { 0xb080 };
                base | scaled(imm, 127, 4, line)?
            }
            ("add", [rd, sp, imm]) if sp.eq_ignore_ascii_case("sp") => {
                0xa800 | (low(rd, line)? << 8) | scaled(imm, 255, 4, line)?
            }
            (_, [rd, rm])
                if !rm.starts_with('#')
                    && let Some(base) = low_pair(op) =>
            {
                base | (low(rm, line)? << 3) | low(rd, line)?
            }
            ("sdiv" | "udiv", [rd, rn, rm]) => {
                let base = if op == "sdiv" { 0xfb90 } else { 0xfbb0 };
                self.halfword(base | register(rn, line)?);
                0xf0f0 | (register(rd, line)? << 8) | register(rm, line)?
            }
            ("muls", [rd, rm, rn]) => {
                let rd = low(rd, line)?;
                if rd != low(rn, line)? {
                    return Err(Error::new(
                        line,
                        "last MULS operand must match its destination",
                    ));
                }
                0x4340 | (low(rm, line)? << 3) | rd
            }
            (".inst.n", [arg]) => number(arg, 0xe7ff, line)? as u16,
            (".inst.w", [arg]) => {
                let word = number(arg, u32::MAX, line)?;
                if word < 0xe800_0000 {
                    return Err(Error::new(line, "expected a wide Thumb encoding"));
                }
                self.halfword((word >> 16) as u16);
                word as u16
            }
            ("movs" | "cmp" | "adds" | "subs", [rd, imm]) => {
                let base = match op {
                    "movs" => 0x2000,
                    "cmp" => 0x2800,
                    "adds" => 0x3000,
                    _ => 0x3800,
                };
                base | (low(rd, line)? << 8) | immediate(imm, 255, line)?
            }
            ("adds" | "subs", [rd, rn, rm]) => {
                let base = if op == "adds" { 0x1800 } else { 0x1a00 };
                base | (low(rm, line)? << 6) | (low(rn, line)? << 3) | low(rd, line)?
            }
            ("mov" | "add", [rd, rm]) => {
                let rd = register(rd, line)?;
                let base = if op == "mov" { 0x4600 } else { 0x4400 };
                base | ((rd & 8) << 4) | (register(rm, line)? << 3) | (rd & 7)
            }
            ("movw" | "movt", [rd, imm]) => {
                let rd = register(rd, line)?;
                let (prefix, r_type) = if op == "movw" {
                    ("#:lower16:", elf::R_ARM_THM_MOVW_ABS_NC)
                } else {
                    ("#:upper16:", elf::R_ARM_THM_MOVT_ABS)
                };
                let imm = if let Some(name) = imm.strip_prefix(prefix) {
                    self.reference(name, r_type, line)?;
                    0
                } else {
                    immediate(imm, u16::MAX, line)?
                };
                let base = if op == "movw" { 0xf240 } else { 0xf2c0 };
                // imm4:i:imm3:imm8 spans both halfwords (Arm DDI 0403E.e §A7).
                self.halfword(base | (imm >> 12) | ((imm >> 1) & 0x400));
                ((imm & 0x700) << 4) | (rd << 8) | (imm & 255)
            }
            ("bkpt", [imm]) => 0xbe00 | immediate(imm, 255, line)?,
            ("nop", [""]) => 0xbf00,
            ("bx", [reg]) if reg.eq_ignore_ascii_case("lr") => 0x4770,
            (_, [target]) if let Some(kind) = branch_kind(op) => {
                let target = identifier(target, line)?;
                let size = if matches!(kind, BranchKind::Call) {
                    4
                } else {
                    2
                };
                self.branches.push(Branch {
                    line,
                    offset: self.text.len(),
                    target,
                    kind,
                });
                self.text.resize(self.text.len() + size, 0);
                return Ok(());
            }
            _ => {
                return Err(Error::new(
                    line,
                    format!("unsupported Thumb statement `{code}`"),
                ));
            }
        };
        self.halfword(half);
        Ok(())
    }

    fn halfword(&mut self, value: u16) {
        self.text.extend(value.to_le_bytes());
    }
}

fn identifier(name: &str, line: usize) -> Result<&str, Error> {
    if name.is_empty()
        || name == "."
        || name.starts_with(|c: char| c.is_ascii_digit())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
    {
        return Err(Error::new(line, format!("invalid symbol `{name}`")));
    }
    Ok(name)
}

fn number(value: &str, max: u32, line: usize) -> Result<u32, Error> {
    magnitude(value.strip_prefix('+').unwrap_or(value), max, line)
}

fn magnitude(value: &str, max: u32, line: usize) -> Result<u32, Error> {
    let (digits, radix) = integer_radix(value);
    // from_str_radix accepts a leading '+' even after a radix prefix such as 0x.
    if digits.starts_with(['+', '-']) {
        return Err(Error::new(line, "expected unsigned digits"));
    }
    u32::from_str_radix(digits, radix)
        .ok()
        .filter(|&n| n <= max)
        .ok_or_else(|| {
            Error::new(
                line,
                format!("expected an integer in 0..={max}, got `{value}`"),
            )
        })
}

fn immediate(arg: &str, max: u16, line: usize) -> Result<u16, Error> {
    let value = arg
        .strip_prefix('#')
        .ok_or_else(|| Error::new(line, "expected #immediate"))?;
    Ok(number(value.trim_start(), u32::from(max), line)? as u16)
}

fn register(arg: &str, line: usize) -> Result<u16, Error> {
    if arg.eq_ignore_ascii_case("lr") {
        return Ok(14);
    }
    if let Some(digits) = arg.strip_prefix(['r', 'R'])
        && digits.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n @ (0..=12 | 14)) = digits.parse()
    {
        return Ok(n);
    }
    Err(Error::new(
        line,
        format!("expected r0-r12 or lr, got `{arg}`"),
    ))
}

fn low(arg: &str, line: usize) -> Result<u16, Error> {
    let n = register(arg, line)?;
    if n > 7 {
        return Err(Error::new(line, format!("expected r0-r7, got `{arg}`")));
    }
    Ok(n)
}

fn branch_kind(op: &str) -> Option<BranchKind> {
    if op == "bl" {
        return Some(BranchKind::Call);
    }
    let op = op.strip_suffix(".n").unwrap_or(op);
    let suffix = op.strip_prefix('b')?;
    if suffix.is_empty() {
        return Some(BranchKind::Always);
    }
    Some(BranchKind::Conditional(condition(suffix)?))
}

fn condition(suffix: &str) -> Option<u16> {
    Some(match suffix {
        "eq" => 0,
        "ne" => 1,
        "hs" | "cs" => 2,
        "lo" | "cc" => 3,
        "mi" => 4,
        "pl" => 5,
        "vs" => 6,
        "vc" => 7,
        "hi" => 8,
        "ls" => 9,
        "ge" => 10,
        "lt" => 11,
        "gt" => 12,
        "le" => 13,
        _ => return None,
    })
}

impl Branch<'_> {
    fn patch(&self, bytes: &mut [u8], delta: i64) -> Result<(), Error> {
        // Labels and sites are aligned. Branches encode signed halfword offsets.
        let out_of_range = || {
            Error::new(
                self.line,
                format!("branch to `{}` is out of range", self.target),
            )
        };
        let bits = delta as u32;
        let first = match self.kind {
            BranchKind::Conditional(cond) if (-256..256).contains(&delta) => {
                0xd000 | (cond << 8) | ((bits >> 1) & 0xff) as u16
            }
            BranchKind::Always if (-2048..2048).contains(&delta) => {
                0xe000 | ((bits >> 1) & 0x7ff) as u16
            }
            BranchKind::Call => {
                let encoded = keel_util::thumb::encode_bl(delta).ok_or_else(out_of_range)?;
                bytes[..4].copy_from_slice(&encoded);
                return Ok(());
            }
            _ => return Err(out_of_range()),
        };
        bytes[..2].copy_from_slice(&first.to_le_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Branch, BranchKind};

    #[test]
    fn long_calls_encode_each_high_displacement_bit_relative_to_the_sign() {
        let call = Branch {
            line: 1,
            offset: 0,
            target: "callee",
            kind: BranchKind::Call,
        };
        let mut bytes = [0; 4];
        // LLVM's BL immediate encodings, including the outermost aligned offsets.
        for (delta, first, second) in [
            (-16_777_216, 0xf400_u16, 0xd000_u16),
            (-8_388_608, 0xf400, 0xf000),
            (4_194_304, 0xf000, 0xf000),
            (8_388_608, 0xf000, 0xd800),
            (16_777_214, 0xf3ff, 0xd7ff),
        ] {
            call.patch(&mut bytes, delta).unwrap();
            assert_eq!(bytes[..2], first.to_le_bytes(), "{delta}");
            assert_eq!(bytes[2..], second.to_le_bytes(), "{delta}");
        }
        for delta in [-16_777_218, 16_777_216] {
            assert!(call.patch(&mut bytes, delta).is_err());
        }
    }
}
