//! Typed operands used by codegen. Formatting is confined to assembly output;
//! structured emission lowers these values directly to generated encoding IDs.
pub(super) use keel_asm_ir::aarch64::logical_immediate;
use keel_asm_ir::aarch64::{
    AddressMode, CONDITION_NAMES, atomic_opcode, encoding, extension_option, memory_opcodes,
    pair_opcode, parse_condition, signed_scaled_offset,
};
use keel_asm_ir::{FieldId as F, Instruction, Opcode as O};
use std::fmt;

pub(super) fn write_operation(out: &mut impl fmt::Write, op: &str, args: &[Arg]) -> fmt::Result {
    out.write_str(op)?;
    for (i, arg) in args.iter().enumerate() {
        out.write_str(if i == 0 { "\t" } else { ", " })?;
        arg.write_to(out)?;
    }
    Ok(())
}

pub(super) trait Number {
    fn number(self) -> i128;
}
macro_rules! numbers { ($($t:ty),*) => {$ (impl Number for $t { fn number(self)->i128 {self as i128} } impl Number for &$t {fn number(self)->i128{*self as i128}})*}; }
numbers!(u8, u16, u32, u64, usize, i8, i16, i32, i64, i128, isize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Reg {
    pub number: u32,
    pub class: char,
}
impl Reg {
    pub fn scalar(class: impl Prefix, number: impl Number) -> Self {
        Self {
            number: number.number() as u32,
            class: class.prefix(),
        }
    }
    pub fn x(n: impl Number) -> Self {
        Self::scalar('x', n)
    }
    pub fn w(n: impl Number) -> Self {
        Self::scalar('w', n)
    }
    pub fn s(n: impl Number) -> Self {
        Self::scalar('s', n)
    }
    pub fn q(n: impl Number) -> Self {
        Self::scalar('q', n)
    }
    pub fn d(n: impl Number) -> Self {
        Self::scalar('d', n)
    }
    pub fn b(n: impl Number) -> Self {
        Self::scalar('b', n)
    }
    pub fn v8b(n: impl Number) -> Self {
        Self::scalar('v', n)
    }
    pub const SP: Self = Self {
        number: 31,
        class: 'p',
    };
    pub const XZR: Self = Self {
        number: 31,
        class: 'x',
    };
    pub const WZR: Self = Self {
        number: 31,
        class: 'w',
    };
    pub fn bits(self) -> u32 {
        match self.class {
            'q' => 128,
            'w' | 's' => 32,
            'h' => 16,
            'b' => 8,
            _ => 64,
        }
    }
    pub fn fp(self) -> bool {
        matches!(self.class, 'h' | 's' | 'd' | 'b' | 'v' | 'q')
    }
}
pub(super) trait Prefix {
    fn prefix(self) -> char;
}
impl Prefix for char {
    fn prefix(self) -> char {
        self
    }
}
impl Prefix for &str {
    fn prefix(self) -> char {
        match self {
            "x" => 'x',
            "w" => 'w',
            "s" => 's',
            "d" => 'd',
            _ => panic!("invalid codegen register class"),
        }
    }
}
impl From<&str> for Reg {
    fn from(s: &str) -> Self {
        match s {
            "sp" => Self::SP,
            "x19" => Self::x(19),
            "x29" => Self::x(29),
            "xzr" => Self::XZR,
            "wzr" => Self::WZR,
            _ => panic!("untyped register in codegen: {s}"),
        }
    }
}
impl Reg {
    /// The `Display` text, written without entering `fmt::write`.
    pub fn write_to<W: fmt::Write + ?Sized>(&self, f: &mut W) -> fmt::Result {
        match (self.class, self.number) {
            ('p', _) => f.write_str("sp"),
            ('x', 31) => f.write_str("xzr"),
            ('w', 31) => f.write_str("wzr"),
            ('v', n) => {
                crate::text::write_decimal(f, "v", n.into())?;
                f.write_str(".8b")
            }
            (class, n) => crate::text::write_class(f, class, n.into()),
        }
    }
}
impl fmt::Display for Reg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_to(f)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Offset {
    Immediate(Option<i128>),
    Index {
        reg: Reg,
        extend: &'static str,
        shift: Option<u32>,
    },
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Address {
    pub base: Reg,
    pub offset: Offset,
    pub pre: bool,
}
impl Address {
    pub fn base(base: impl Into<Reg>) -> Self {
        Self {
            base: base.into(),
            offset: Offset::Immediate(None),
            pre: false,
        }
    }
    pub fn offset(base: impl Into<Reg>, offset: impl Number) -> Self {
        Self {
            base: base.into(),
            offset: Offset::Immediate(Some(offset.number())),
            pre: false,
        }
    }
    pub fn index(base: Reg, reg: Reg, extend: &'static str, shift: Option<u32>) -> Self {
        Self {
            base,
            offset: Offset::Index { reg, extend, shift },
            pre: false,
        }
    }
}
impl Address {
    /// The `Display` text, written without entering `fmt::write`.
    pub fn write_to<W: fmt::Write + ?Sized>(&self, f: &mut W) -> fmt::Result {
        f.write_str("[")?;
        self.base.write_to(f)?;
        match self.offset {
            Offset::Immediate(Some(n)) => crate::text::write_decimal(f, ", #", n)?,
            Offset::Immediate(None) => {}
            Offset::Index { reg, extend, shift } => {
                f.write_str(", ")?;
                reg.write_to(f)?;
                if !extend.is_empty() {
                    f.write_str(", ")?;
                    f.write_str(extend)?;
                }
                if let Some(s) = shift {
                    crate::text::write_decimal(f, " #", s.into())?;
                }
            }
        }
        f.write_str(if self.pre { "]!" } else { "]" })
    }
}
impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_to(f)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Arg {
    Reg(Reg),
    Imm(i128),
    Memory(Address),
    Modifier(&'static str, Option<u32>),
    Cond(u32),
    Barrier(u32),
}
impl Arg {
    pub fn imm(n: impl Number) -> Self {
        Self::Imm(n.number())
    }
    pub fn shift(kind: &'static str, n: impl Number) -> Self {
        Self::Modifier(kind, Some(n.number() as u32))
    }
    pub fn condition(s: &str) -> Self {
        Self::Cond(condition(s))
    }
    pub fn reg(self) -> Reg {
        match self {
            Self::Reg(r) => r,
            _ => panic!("expected typed register"),
        }
    }
    pub fn number(self) -> i128 {
        match self {
            Self::Imm(n) => n,
            _ => panic!("expected typed immediate"),
        }
    }
}
impl From<Reg> for Arg {
    fn from(r: Reg) -> Self {
        Self::Reg(r)
    }
}
impl From<Address> for Arg {
    fn from(a: Address) -> Self {
        Self::Memory(a)
    }
}
impl From<&'static str> for Arg {
    fn from(s: &'static str) -> Self {
        match s {
            "sp" | "x19" | "xzr" | "wzr" => Reg::from(s).into(),
            "uxtb" | "uxth" | "uxtw" | "uxtx" | "sxtb" | "sxth" | "sxtw" | "sxtx" => {
                Self::Modifier(s, None)
            }
            _ => Self::condition(s),
        }
    }
}
pub(super) fn condition(s: &str) -> u32 {
    parse_condition(s).unwrap_or_else(|| panic!("invalid codegen condition: {s}"))
}
impl Arg {
    /// The `Display` text, written without entering `fmt::write`.
    pub fn write_to<W: fmt::Write + ?Sized>(&self, f: &mut W) -> fmt::Result {
        match self {
            Self::Reg(r) => r.write_to(f),
            Self::Imm(n) => crate::text::write_decimal(f, "#", *n),
            Self::Memory(a) => a.write_to(f),
            Self::Modifier(kind, Some(n)) => {
                f.write_str(kind)?;
                crate::text::write_decimal(f, " #", (*n).into())
            }
            Self::Modifier(kind, None) => f.write_str(kind),
            Self::Cond(n) => f.write_str(CONDITION_NAMES[*n as usize]),
            Self::Barrier(9) => f.write_str("ishld"),
            Self::Barrier(11) => f.write_str("ish"),
            Self::Barrier(n) => crate::text::write_decimal(f, "#", (*n).into()),
        }
    }
}
/// A piece of instruction text, for writing a line without `fmt::write`.
#[derive(Clone, Copy)]
pub(super) enum Piece<'a> {
    Text(&'a str),
    Number(i128),
    /// A register class and number, such as `x9`.
    Class(char, u8),
    /// `{:#x}`.
    Hex(u64),
    Reg(Reg),
}

/// Writes `pieces` one after the other.
pub(super) fn write_pieces(out: &mut crate::text::Text, pieces: &[Piece<'_>]) -> fmt::Result {
    for piece in pieces {
        match *piece {
            Piece::Text(text) => out.push_str(text),
            Piece::Number(n) => crate::text::write_decimal(out, "", n)?,
            Piece::Class(class, n) => crate::text::write_class(out, class, n.into())?,
            Piece::Hex(n) => {
                out.push_str("0x");
                let digits = (64 - (n | 1).leading_zeros()).div_ceil(4);
                for shift in (0..digits).rev() {
                    let digit = (n >> (4 * shift)) as u8 & 0xf;
                    out.push(char::from(if digit < 10 {
                        b'0' + digit
                    } else {
                        b'a' + digit - 10
                    }));
                }
            }
            Piece::Reg(r) => r.write_to(out)?,
        }
    }
    Ok(())
}

impl fmt::Display for Arg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_to(f)
    }
}

/// [`Instruction::new`], copying the fields in one piece rather than
/// collecting them one at a time.
pub(super) fn instruction<const N: usize>(opcode: O, fields: [(F, u32); N]) -> Instruction {
    let mut instruction = Instruction {
        opcode,
        fields: Default::default(),
    };
    instruction.fields.extend_from_slice(&fields);
    instruction
}
fn tag(r: Reg) -> &'static str {
    match r.class {
        'q' => "Q",
        'h' => "H",
        's' => "S",
        'd' => "D",
        'w' => "32",
        _ => "64",
    }
}
fn modifier(a: Option<&Arg>) -> (&'static str, u32) {
    match a {
        Some(Arg::Modifier(k, n)) => (*k, n.unwrap_or(0)),
        None => ("lsl", 0),
        _ => panic!("expected modifier"),
    }
}
fn extension(s: &str) -> u32 {
    extension_option(if s == "lsl" { "uxtx" } else { s }).expect("invalid extension")
}
fn cc(a: Arg) -> u32 {
    match a {
        Arg::Cond(n) => n,
        _ => panic!("expected condition"),
    }
}
fn zero(r: Reg) -> Arg {
    if r.bits() == 64 { Reg::XZR } else { Reg::WZR }.into()
}
// Keep the existing emitter's failure contract for invalid internal callers.
fn bitmask(value: u64, bits: u32) -> (u32, u32, u32) {
    let plan = logical_immediate(value, bits).expect("invalid codegen logical immediate");
    (plan.n, plan.immr, plan.imms)
}

pub(super) fn lower(op: &str, a: &[Arg]) -> Instruction {
    if op == "dmb" {
        let Arg::Barrier(n) = a[0] else {
            panic!("barrier")
        };
        return Instruction::new(O::DMB_BO_barriers, [(F::CRm, n)]);
    }
    if op == "brk" {
        return Instruction::new(O::BRK_EX_exception, [(F::imm16, a[0].number() as u32)]);
    }
    let d = a[0].reg();
    let bits = d.bits();
    let by_word = |codes: [O; 2]| codes[usize::from(d.class != 'w')];
    let by_float = |codes: [O; 2]| codes[usize::from(d.class != 's')];
    match op {
        "cmp" | "cmn" => {
            let mut args = [zero(d); 4];
            args[1..a.len() + 1].copy_from_slice(a);
            return lower(
                if op == "cmp" { "subs" } else { "adds" },
                &args[..a.len() + 1],
            );
        }
        "tst" => return lower("ands", &[zero(d), a[0], a[1]]),
        "neg" | "negs" | "mvn" | "ngc" => {
            return lower(
                match op {
                    "neg" => "sub",
                    "negs" => "subs",
                    "mvn" => "orn",
                    _ => "sbc",
                },
                &[a[0], zero(d), a[1]],
            );
        }
        "mov" => {
            if let Arg::Imm(value) = a[1] {
                let mask = u64::MAX >> (64 - bits);
                let value = value as u64 & mask;
                for (invert, pattern) in [(false, value), (true, !value & mask)] {
                    for lane in (0..bits).step_by(16) {
                        if pattern & !(0xffffu64 << lane) == 0 {
                            return Instruction::new(
                                match (bits, invert) {
                                    (64, false) => O::MOVZ_64_movewide,
                                    (64, true) => O::MOVN_64_movewide,
                                    (_, false) => O::MOVZ_32_movewide,
                                    (_, true) => O::MOVN_32_movewide,
                                },
                                [
                                    (F::Rd, d.number),
                                    (F::hw, lane / 16),
                                    (F::imm16, (pattern >> lane) as u32),
                                ],
                            );
                        }
                    }
                }
                return lower("orr", &[a[0], zero(d), a[1]]);
            }
            let n = a[1].reg();
            return if d.class == 'p' || n.class == 'p' {
                lower("add", &[a[0], a[1], Arg::imm(0)])
            } else {
                lower("orr", &[a[0], zero(d), a[1]])
            };
        }
        _ => {}
    }
    if matches!(
        op,
        "ldr"
            | "str"
            | "ldrb"
            | "strb"
            | "ldrh"
            | "strh"
            | "ldrsb"
            | "ldrsh"
            | "ldrsw"
            | "ldp"
            | "stp"
    ) {
        return memory(op, a);
    }
    let n = a
        .get(1)
        .and_then(|a| if let Arg::Reg(r) = a { Some(*r) } else { None });
    let rn = n.map_or(0, |r| r.number);
    let m = a
        .get(2)
        .and_then(|a| if let Arg::Reg(r) = a { Some(*r) } else { None });
    let rm = m.map_or(0, |r| r.number);
    let regs = [(F::Rd, d.number), (F::Rn, rn), (F::Rm, rm)];
    match op {
        "add" | "sub" | "adds" | "subs" => {
            let [immediate, extended, shifted] = match op {
                "add" => const { add_sub("ADD", ["32", "64"]) },
                "sub" => const { add_sub("SUB", ["32", "64"]) },
                "adds" => const { add_sub("ADDS", ["32S", "64S"]) },
                _ => const { add_sub("SUBS", ["32S", "64S"]) },
            };
            let (kind, amount) = modifier(a.get(3));
            if let Arg::Imm(imm) = a[2] {
                return Instruction::new(
                    by_word(immediate),
                    [
                        (F::Rd, d.number),
                        (F::Rn, rn),
                        (F::imm12, imm as u32),
                        (F::sh, amount / 12),
                    ],
                );
            }
            let uses_extension =
                d.class == 'p' || n.unwrap().class == 'p' || kind.starts_with(['u', 's']);
            if uses_extension {
                let option = if kind == "lsl" {
                    if m.unwrap().bits() == 64 { 3 } else { 2 }
                } else {
                    extension(kind)
                };
                return Instruction::new(
                    by_word(extended),
                    [
                        (F::Rd, d.number),
                        (F::Rn, rn),
                        (F::Rm, rm),
                        (F::option, option),
                        (F::imm3, amount),
                    ],
                );
            }
            Instruction::new(
                by_word(shifted),
                regs.into_iter().chain([
                    (
                        F::shift,
                        match kind {
                            "lsl" => 0,
                            "lsr" => 1,
                            "asr" => 2,
                            _ => unreachable!(),
                        },
                    ),
                    (F::imm6, amount),
                ]),
            )
        }
        "and" | "ands" | "orr" | "eor" | "orn" | "bic" => {
            let (immediate, shifted) = match op {
                "and" => const { logical("AND", ["32", "64"]) },
                "ands" => const { logical("ANDS", ["32S", "64S"]) },
                "orr" => const { logical("ORR", ["32", "64"]) },
                "eor" => const { logical("EOR", ["32", "64"]) },
                "bic" => (None, const { word("BIC", "log_shift") }),
                _ => (None, const { word("ORN", "log_shift") }),
            };
            if let Arg::Imm(value) = a[2] {
                let value = (value as u64) & (u64::MAX >> (64 - bits));
                let (bit, immr, imms) = bitmask(value, bits);
                let mut i = Instruction::new(
                    by_word(immediate.expect("logical immediate opcode")),
                    [
                        (F::Rd, d.number),
                        (F::Rn, rn),
                        (F::immr, immr),
                        (F::imms, imms),
                    ],
                );
                if bits == 64 {
                    i.fields.push((F::N, bit));
                }
                return i;
            }
            let (kind, amount) = modifier(a.get(3));
            Instruction::new(
                by_word(shifted),
                regs.into_iter().chain([
                    (
                        F::shift,
                        match kind {
                            "lsl" => 0,
                            "lsr" => 1,
                            "asr" => 2,
                            "ror" => 3,
                            _ => unreachable!(),
                        },
                    ),
                    (F::imm6, amount),
                ]),
            )
        }
        "adc" | "adcs" | "sbc" | "sbcs" => {
            let opcodes = match op {
                "adc" => [O::ADC_32_addsub_carry, O::ADC_64_addsub_carry],
                "adcs" => [O::ADCS_32_addsub_carry, O::ADCS_64_addsub_carry],
                "sbc" => [O::SBC_32_addsub_carry, O::SBC_64_addsub_carry],
                "sbcs" => [O::SBCS_32_addsub_carry, O::SBCS_64_addsub_carry],
                _ => unreachable!(),
            };
            Instruction::new(by_word(opcodes), regs)
        }
        "sdiv" | "udiv" => {
            let opcodes = match op {
                "sdiv" => [O::SDIV_32_dp_2src, O::SDIV_64_dp_2src],
                "udiv" => [O::UDIV_32_dp_2src, O::UDIV_64_dp_2src],
                _ => unreachable!(),
            };
            Instruction::new(by_word(opcodes), regs)
        }
        "clz" | "rbit" | "rev" | "rev16" => {
            let opcodes = match op {
                "clz" => [O::CLZ_32_dp_1src, O::CLZ_64_dp_1src],
                "rbit" => [O::RBIT_32_dp_1src, O::RBIT_64_dp_1src],
                "rev" => [O::REV_32_dp_1src, O::REV_64_dp_1src],
                "rev16" => [O::REV16_32_dp_1src, O::REV16_64_dp_1src],
                _ => unreachable!(),
            };
            Instruction::new(by_word(opcodes), regs[..2].iter().copied())
        }
        "mul" | "madd" | "msub" => Instruction::new(
            by_word(if op == "msub" {
                [O::MSUB_32A_dp_3src, O::MSUB_64A_dp_3src]
            } else {
                [O::MADD_32A_dp_3src, O::MADD_64A_dp_3src]
            }),
            regs.into_iter()
                .chain([(F::Ra, if op == "mul" { 31 } else { a[3].reg().number })]),
        ),
        "smulh" | "umulh" => Instruction::new(
            if op == "smulh" {
                O::SMULH_64_dp_3src
            } else {
                O::UMULH_64_dp_3src
            },
            regs,
        ),
        "smull" | "umull" => Instruction::new(
            if op == "smull" {
                O::SMADDL_64WA_dp_3src
            } else {
                O::UMADDL_64WA_dp_3src
            },
            regs.into_iter().chain([(F::Ra, 31)]),
        ),
        "extr" => Instruction::new(
            by_word([O::EXTR_32_extract, O::EXTR_64_extract]),
            regs.into_iter().chain([(F::imms, a[3].number() as u32)]),
        ),
        "csel" | "cset" | "csinc" | "csinv" => Instruction::new(
            by_word(match op {
                "cset" | "csinc" => [O::CSINC_32_condsel, O::CSINC_64_condsel],
                "csinv" => [O::CSINV_32_condsel, O::CSINV_64_condsel],
                _ => [O::CSEL_32_condsel, O::CSEL_64_condsel],
            }),
            [
                (F::Rd, d.number),
                (F::Rn, if op == "cset" { 31 } else { rn }),
                (F::Rm, if op == "cset" { 31 } else { rm }),
                (F::cond, cc(*a.last().unwrap()) ^ u32::from(op == "cset")),
            ],
        ),
        "ccmp" | "ccmn" => {
            let (opcodes, right) = match (op, a[1]) {
                ("ccmp", Arg::Reg(_)) => (
                    [O::CCMP_32_condcmp_reg, O::CCMP_64_condcmp_reg],
                    (F::Rm, rn),
                ),
                ("ccmp", imm) => (
                    [O::CCMP_32_condcmp_imm, O::CCMP_64_condcmp_imm],
                    (F::imm5, imm.number() as u32),
                ),
                (_, imm) => (
                    [O::CCMN_32_condcmp_imm, O::CCMN_64_condcmp_imm],
                    (F::imm5, imm.number() as u32),
                ),
            };
            Instruction::new(
                by_word(opcodes),
                [
                    (F::Rn, d.number),
                    right,
                    (F::nzcv, a[2].number() as u32),
                    (F::cond, cc(a[3])),
                ],
            )
        }
        "fccmp" => Instruction::new(
            if d.class == 's' {
                O::FCCMP_S_floatccmp
            } else {
                O::FCCMP_D_floatccmp
            },
            [
                (F::Rn, d.number),
                (F::Rm, rn),
                (F::nzcv, a[2].number() as u32),
                (F::cond, cc(a[3])),
            ],
        ),
        "lsl" | "lsr" | "asr" | "ror" if matches!(a[2], Arg::Reg(_)) => Instruction::new(
            by_word(match op {
                "lsl" => [O::LSLV_32_dp_2src, O::LSLV_64_dp_2src],
                "lsr" => [O::LSRV_32_dp_2src, O::LSRV_64_dp_2src],
                "asr" => [O::ASRV_32_dp_2src, O::ASRV_64_dp_2src],
                _ => [O::RORV_32_dp_2src, O::RORV_64_dp_2src],
            }),
            regs,
        ),
        "lsl" | "lsr" | "asr" | "ror" | "sxtb" | "sxth" | "sxtw" | "uxtb" | "uxth" | "bfxil" => {
            let first = a.get(2).map_or(0, |a| a.number() as u32);
            if op == "ror" {
                return Instruction::new(
                    by_word([O::EXTR_32_extract, O::EXTR_64_extract]),
                    regs[..2]
                        .iter()
                        .copied()
                        .chain([(F::Rm, rn), (F::imms, first)]),
                );
            }
            let unsigned = [O::UBFM_32M_bitfield, O::UBFM_64M_bitfield];
            let signed = [O::SBFM_32M_bitfield, O::SBFM_64M_bitfield];
            let (opcodes, immr, imms) = match op {
                "lsl" => (unsigned, (bits - first) % bits, bits - 1 - first),
                "lsr" => (unsigned, first, bits - 1),
                "asr" => (signed, first, bits - 1),
                "bfxil" => (
                    [O::BFM_32M_bitfield, O::BFM_64M_bitfield],
                    first,
                    first + a[3].number() as u32 - 1,
                ),
                _ => (
                    if op.starts_with('s') {
                        signed
                    } else {
                        unsigned
                    },
                    0,
                    match op {
                        "sxtb" | "uxtb" => 7,
                        "sxth" | "uxth" => 15,
                        _ => 31,
                    },
                ),
            };
            Instruction::new(
                opcodes[usize::from(bits == 64)],
                [
                    (F::Rd, d.number),
                    (F::Rn, rn),
                    (F::immr, immr),
                    (F::imms, imms),
                ],
            )
        }
        "fmov" => {
            let n = n.unwrap();
            let opcode = if d.fp() && n.fp() {
                by_float([O::FMOV_S_floatdp1, O::FMOV_D_floatdp1])
            } else {
                match (d.class, n.class) {
                    ('h', _) => O::FMOV_H32_float2int,
                    (_, 'h') => O::FMOV_32H_float2int,
                    ('s', _) => O::FMOV_S32_float2int,
                    ('d', _) => O::FMOV_D64_float2int,
                    (_, 's') => O::FMOV_32S_float2int,
                    (_, 'd') => O::FMOV_64D_float2int,
                    _ => unreachable!(),
                }
            };
            Instruction::new(opcode, regs[..2].iter().copied())
        }
        "fcvt" => Instruction::new(
            by_float([O::FCVT_SD_floatdp1, O::FCVT_DS_floatdp1]),
            regs[..2].iter().copied(),
        ),
        "scvtf" | "ucvtf" | "fcvtzs" | "fcvtzu" => {
            let [w_s, w_d, x_s, x_d] = match op {
                "scvtf" => const { variants("SCVTF", ["S32", "D32", "S64", "D64"], "float2int") },
                "ucvtf" => const { variants("UCVTF", ["S32", "D32", "S64", "D64"], "float2int") },
                "fcvtzs" => const { variants("FCVTZS", ["32S", "32D", "64S", "64D"], "float2int") },
                _ => const { variants("FCVTZU", ["32S", "32D", "64S", "64D"], "float2int") },
            };
            let int_to_float = matches!(op, "scvtf" | "ucvtf");
            let (integer, float) = if int_to_float {
                (n.unwrap(), d)
            } else {
                (d, n.unwrap())
            };
            let opcode = match (integer.class, float.class) {
                ('w', 's') => w_s,
                ('w', _) => w_d,
                (_, 's') => x_s,
                _ => x_d,
            };
            Instruction::new(opcode, regs[..2].iter().copied())
        }
        "fabs" | "fneg" | "fsqrt" | "frintn" | "frintp" | "frintm" | "frintz" => {
            let opcodes = match op {
                "fabs" => [O::FABS_S_floatdp1, O::FABS_D_floatdp1],
                "fneg" => [O::FNEG_S_floatdp1, O::FNEG_D_floatdp1],
                "fsqrt" => [O::FSQRT_S_floatdp1, O::FSQRT_D_floatdp1],
                "frintn" => [O::FRINTN_S_floatdp1, O::FRINTN_D_floatdp1],
                "frintp" => [O::FRINTP_S_floatdp1, O::FRINTP_D_floatdp1],
                "frintm" => [O::FRINTM_S_floatdp1, O::FRINTM_D_floatdp1],
                "frintz" => [O::FRINTZ_S_floatdp1, O::FRINTZ_D_floatdp1],
                _ => unreachable!(),
            };
            Instruction::new(by_float(opcodes), regs[..2].iter().copied())
        }
        "fadd" | "fsub" | "fmul" | "fdiv" | "fmin" | "fmax" => {
            let opcodes = match op {
                "fadd" => [O::FADD_S_floatdp2, O::FADD_D_floatdp2],
                "fsub" => [O::FSUB_S_floatdp2, O::FSUB_D_floatdp2],
                "fmul" => [O::FMUL_S_floatdp2, O::FMUL_D_floatdp2],
                "fdiv" => [O::FDIV_S_floatdp2, O::FDIV_D_floatdp2],
                "fmin" => [O::FMIN_S_floatdp2, O::FMIN_D_floatdp2],
                "fmax" => [O::FMAX_S_floatdp2, O::FMAX_D_floatdp2],
                _ => unreachable!(),
            };
            Instruction::new(by_float(opcodes), regs)
        }
        "fmadd" => Instruction::new(
            by_float([O::FMADD_S_floatdp3, O::FMADD_D_floatdp3]),
            regs.into_iter().chain([(F::Ra, a[3].reg().number)]),
        ),
        "fcmp" => Instruction::new(
            by_float([O::FCMP_S_floatcmp, O::FCMP_D_floatcmp]),
            [(F::Rn, d.number), (F::Rm, rn)],
        ),
        "fcsel" => Instruction::new(
            by_float([O::FCSEL_S_floatsel, O::FCSEL_D_floatsel]),
            regs.into_iter().chain([(F::cond, cc(a[3]))]),
        ),
        "cnt" => Instruction::new(
            O::CNT_asimdmisc_R,
            [(F::Rd, d.number), (F::Rn, rn), (F::Q, 0), (F::size, 0)],
        ),
        "addv" => Instruction::new(
            O::ADDV_asimdall_only,
            [(F::Rd, d.number), (F::Rn, rn), (F::Q, 0), (F::size, 0)],
        ),
        "br" | "blr" => Instruction::new(
            if op == "br" {
                O::BR_64_branch_reg
            } else {
                O::BLR_64_branch_reg
            },
            [(F::Rn, d.number)],
        ),
        _ => panic!("missing native lowering: {op} {a:?}"),
    }
}

fn memory(op: &str, a: &[Arg]) -> Instruction {
    let r = a[0].reg();
    let pair = op == "ldp" || op == "stp";
    let at = if pair { 2 } else { 1 };
    let Arg::Memory(address) = a[at] else {
        panic!("expected address")
    };
    let offset = match address.offset {
        Offset::Immediate(n) => n.unwrap_or(0),
        _ => 0,
    };
    let post = a.get(at + 1).map(|a| a.number());
    let offset = post.unwrap_or(offset);
    let mode = if post.is_some() {
        AddressMode::Post
    } else if address.pre {
        AddressMode::Pre
    } else {
        AddressMode::Offset
    };
    if pair {
        let scale = r.bits() / 8;
        assert_eq!(offset % i128::from(scale), 0);
        let imm = signed_scaled_offset(offset, scale, 7).expect("codegen pair offset out of range");
        let opcode = pair_opcode(op, tag(r), mode)
            .unwrap_or_else(|| panic!("missing pair encoding: {op} {}", tag(r)));
        return Instruction::new(
            opcode,
            [
                (F::Rt, r.number),
                (F::Rt2, a[1].reg().number),
                (F::Rn, address.base.number),
                (F::imm7, imm),
            ],
        );
    }
    let bytes = match op {
        "ldrb" | "strb" | "ldrsb" => 1,
        "ldrh" | "strh" | "ldrsh" => 2,
        "ldrsw" => 4,
        _ => r.bits() / 8,
    };
    let opcodes = memory_opcodes(op, tag(r))
        .unwrap_or_else(|| panic!("missing memory encoding: {op} {}", tag(r)));
    if let Offset::Index { reg, extend, shift } = address.offset {
        let option = extension(extend);
        let fixed = opcodes.byte_lsl.filter(|_| option == 3);
        return Instruction::new(
            fixed.unwrap_or(opcodes.indexed),
            [
                (F::Rt, r.number),
                (F::Rn, address.base.number),
                (F::Rm, reg.number),
                (F::option, option),
                (
                    F::S,
                    u32::from(shift.is_some() && shift.unwrap() == bytes.trailing_zeros()),
                ),
            ]
            .into_iter()
            .filter(|&(field, _)| fixed.is_none() || field != F::option),
        );
    }
    let (opcode, field) = opcodes
        .immediate(mode, offset, bytes, true)
        .expect("codegen memory offset out of range");
    Instruction::new(
        opcode,
        [(F::Rt, r.number), (F::Rn, address.base.number), field],
    )
}

const fn variants<const N: usize>(mnemonic: &str, tags: [&str; N], form: &str) -> [O; N] {
    let mut variants = [encoding(&[mnemonic, "_", tags[0], "_", form]); N];
    let mut i = 1;
    while i < N {
        variants[i] = encoding(&[mnemonic, "_", tags[i], "_", form]);
        i += 1;
    }
    variants
}

const fn word(mnemonic: &str, form: &str) -> [O; 2] {
    variants(mnemonic, ["32", "64"], form)
}

const fn add_sub(mnemonic: &str, tags: [&str; 2]) -> [[O; 2]; 3] {
    [
        variants(mnemonic, tags, "addsub_imm"),
        variants(mnemonic, tags, "addsub_ext"),
        word(mnemonic, "addsub_shift"),
    ]
}

const fn logical(mnemonic: &str, tags: [&str; 2]) -> (Option<[O; 2]>, [O; 2]) {
    (
        Some(variants(mnemonic, tags, "log_imm")),
        word(mnemonic, "log_shift"),
    )
}

pub(super) fn atomic(root: &str, order: &str, width: &str, a: &[Arg]) -> Instruction {
    let r = a[0].reg();
    let Arg::Memory(address) = *a.last().unwrap() else {
        panic!("atomic memory")
    };
    if root == "ldr" || root == "str" {
        return memory(
            match (root, width) {
                ("ldr", "b") => "ldrb",
                ("ldr", "h") => "ldrh",
                ("str", "b") => "strb",
                ("str", "h") => "strh",
                _ => root,
            },
            a,
        );
    }
    let opcode = atomic_opcode(root, order, width, r.bits()).expect("invalid atomic encoding");
    if a.len() == 2 {
        Instruction::new(opcode, [(F::Rt, r.number), (F::Rn, address.base.number)])
    } else {
        Instruction::new(
            opcode,
            [
                (F::Rs, r.number),
                (F::Rt, a[1].reg().number),
                (F::Rn, address.base.number),
            ],
        )
    }
}
#[cfg(test)]
mod logical_immediate_tests {
    use super::logical_immediate;

    // Decode the architectural N:immr:imms fields independently of the
    // planner's run recognition. Enumerate all 8192 field triples per width.
    fn decode(n: u32, r: u32, s: u32, bits: u32) -> Option<u64> {
        let discriminator = (n << 6) | (!s & 63);
        let len = 31u32.checked_sub(discriminator.leading_zeros())?;
        if len < 1 {
            return None;
        }
        let size = 1 << len;
        if size > bits {
            return None;
        }
        let levels = size - 1;
        let ones = (s & levels) + 1;
        if ones == size {
            return None;
        }
        let mask = u64::MAX >> (64 - size);
        let run = (1u64 << ones) - 1;
        let rotation = r & levels;
        let element = if rotation == 0 {
            run
        } else {
            ((run >> rotation) | (run << (size - rotation))) & mask
        };
        let mut value = 0;
        for offset in (0..bits).step_by(size as usize) {
            value |= element << offset;
        }
        Some(value)
    }

    #[test]
    fn every_legal_field_encoding_round_trips_and_invalid_queries_are_total() {
        for bits in [32, 64] {
            for n in 0..=1 {
                for r in 0..64 {
                    for s in 0..64 {
                        if let Some(value) = decode(n, r, s, bits) {
                            let plan = logical_immediate(value, bits).unwrap();
                            assert_eq!(plan.value, value);
                            assert_eq!(decode(plan.n, plan.immr, plan.imms, bits), Some(value));
                            if bits == 32 {
                                assert_eq!(
                                    logical_immediate(value | 0xdeadbeef00000000, bits),
                                    Some(plan)
                                );
                            }
                        }
                    }
                }
            }
            for value in [0, u64::MAX, 0x1234567812345678] {
                assert!(logical_immediate(value, bits).is_none());
            }
        }
        for bits in [0, 1, 8, 16, 31, 33, 65, u32::MAX] {
            assert!(logical_immediate(63, bits).is_none());
        }
    }
}
