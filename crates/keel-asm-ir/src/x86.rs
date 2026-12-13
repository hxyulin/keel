//! x86 identities are independent of the pinned AArch64 encoding IDs.
use crate::Expression;
use smallvec::SmallVec;
use std::borrow::Cow;
pub mod evex;
pub mod expression;
pub mod isa;
pub use evex::{EvexMnemonic, EvexOpcode, EvexOptions, Rounding};

fn lowercase(s: &str) -> Cow<'_, str> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(s.to_ascii_lowercase())
    } else {
        Cow::Borrowed(s)
    }
}

include!("x86/isa/baseline_opcodes.rs");

/// Opcode constants for identities behind payload enums, such as `op::FNSTSW`
/// for `Opcode::X87(X87Opcode::Fnstsw)`. Unit variants such as `Opcode::Mov`
/// have no constant here.
pub mod op {
    include!("x86/isa/op.rs");
}

impl Opcode {
    /// Select the SSE4 memory-destination form without promoting the v1
    /// register-destination PEXTRW encoding. Explicit `pextrw.s` stays SSE4.
    fn with_operand_form(self, operands: &[Operand]) -> Self {
        if matches!(self, Self::Evex(_)) {
            return self;
        }
        let promoted = evex::promote(self, operands);
        if promoted != self {
            return promoted;
        }
        // Some operand lists have no VEX form, such as a broadcast from a
        // general register.
        if matches!(self, Self::V3(_)) && v3::form(self, operands).is_none() {
            let promoted = evex::promote_by_name(self);
            let i = Instruction {
                opcode: promoted,
                operands: operands.to_vec(),
                lock: false,
            };
            if evex::form(&i).is_some() {
                return promoted;
            }
        }
        if self == Self::Pextrw && matches!(operands.first(), Some(Operand::Memory(_))) {
            Self::V2(V2Opcode::PextrwSse4)
        } else {
            self
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        use Opcode::*;
        if let Some(op) = Self::parse_baseline(s) {
            return Some(op);
        }
        if let Some(op) = CoreOpcode::parse(s) {
            return Some(Core(op));
        }
        if let Some(op) = X87Opcode::parse(s) {
            return Some(X87(op));
        }
        if let Some(op) = FixedOpcode::parse(if s == "wait" { "fwait" } else { s }) {
            return Some(Fixed(op));
        }
        if let Some(op) = ExtensionOpcode::parse(s) {
            return Some(Extension(op));
        }
        if let Some(op) = V3Opcode::parse(s) {
            return Some(V3(op));
        }
        if let Some(op) = EvexOpcode::parse(s) {
            return Some(Evex(op));
        }
        if s == "pclmulqdq" {
            return Some(Pclmulqdq);
        }
        if let Some(op) = V2Opcode::parse(s) {
            return Some(V2(op));
        }
        let (kind, cc) = if let Some(cc) = s.strip_prefix("cmov") {
            (2, cc)
        } else if let Some(cc) = s.strip_prefix("set") {
            (1, cc)
        } else {
            (0, s.strip_prefix('j')?)
        };
        let cc = isa::parse_condition_code(cc)?;
        Some(match kind {
            0 => Jcc(cc),
            1 => Setcc(cc),
            _ => Cmovcc(cc),
        })
    }
}

include!("x86/isa/registers.rs");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Modifier {
    #[default]
    None,
    Plt,
    GotPcRel,
    TpOff,
    GotTpOff,
    DtpOff,
    /// General dynamic TLS: the `__tls_get_addr` argument (`R_X86_64_TLSGD`).
    TlsGd,
    /// Local dynamic TLS: the module's `__tls_get_addr` argument.
    TlsLd,
    /// TLS descriptor: its GOT slot (`R_X86_64_GOTPC32_TLSDESC`).
    TlsDesc,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Address {
    pub expression: Expression,
    pub modifier: Modifier,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Memory {
    /// Zero means infer from the other operand.
    pub width: u16,
    pub base: Option<Register>,
    pub index: Option<Register>,
    pub scale: u8,
    /// Optional FS (0x64) or GS (0x65) override.
    pub segment: Option<u8>,
    pub displacement: Address,
}
impl Memory {
    fn parsed(width: u16, segment: Option<u8>) -> Self {
        Self {
            width,
            base: None,
            index: None,
            scale: 1,
            segment,
            displacement: Address::default(),
        }
    }

    fn invalid_address_base(&self) -> bool {
        self.base.is_some_and(|r| {
            !matches!(r.width, 32 | 64)
                || !matches!(r.class, RegisterClass::Gpr | RegisterClass::Rip)
        })
    }

    /// Check whether a general-purpose index uses a different width from the base.
    pub fn mixed_address_widths(&self) -> bool {
        matches!((self.base, self.index), (Some(base), Some(index))
            if index.class == RegisterClass::Gpr && base.width != index.width)
    }

    /// Check index constraints common to all forms. Vector indexes also need
    /// validation against the instruction's VSIB form.
    pub fn invalid_address_index(&self) -> bool {
        self.index.is_some_and(|r| {
            self.base
                .is_some_and(|base| base.class == RegisterClass::Rip)
                || match r.class {
                    RegisterClass::Xmm | RegisterClass::Ymm | RegisterClass::Zmm => false,
                    RegisterClass::Gpr => !matches!(r.width, 32 | 64) || r.number == 4,
                    _ => true,
                }
        })
    }

    fn check_parsed_address(&self) -> Result<(), String> {
        if self.invalid_address_base() {
            return Err("addresses require 32-bit or 64-bit general base registers".into());
        }
        if self.mixed_address_widths() {
            return Err("mixed address register widths".into());
        }
        if self.invalid_address_index() {
            return Err("invalid address index".into());
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Operand {
    Register(Register),
    Immediate(Address),
    Memory(Memory),
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Instruction {
    pub opcode: Opcode,
    pub operands: Vec<Operand>,
    pub lock: bool,
}

/// Split at delimiters outside strings and address brackets.
pub fn split(s: &str, delimiter: char) -> Vec<&str> {
    split_inline(s, delimiter).into_vec()
}
/// Inline storage for the short operand/directive lists in ordinary assembly.
pub fn split_inline(s: &str, delimiter: char) -> SmallVec<[&str; 4]> {
    if !s.contains(delimiter) {
        return smallvec::smallvec![s.trim()];
    }
    split_with_brackets(s, delimiter, Brackets::Square).expect("Intel splitting is lenient")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Brackets {
    Square,
    Round,
    Both,
}

fn split_with_brackets(
    s: &str,
    delimiter: char,
    brackets: Brackets,
) -> Result<SmallVec<[&str; 4]>, &'static str> {
    use Brackets::{Both, Round, Square};
    let (mut quoted, mut escaped, mut depth, mut start) = (false, false, 0, 0);
    let mut parts = SmallVec::<[&str; 4]>::new();
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quoted && c == '\\' {
            escaped = true;
            continue;
        }
        if c == '"' {
            quoted = !quoted;
        }
        if quoted {
            continue;
        }
        match (brackets, c) {
            (Square | Both, '[') | (Round | Both, '(') => {
                depth += 1;
                if brackets == Round && depth > 64 {
                    return Err("AT&T operand nesting exceeds 64");
                }
            }
            (Square | Both, ']') | (Round | Both, ')') => {
                depth -= 1;
                if brackets == Round && depth < 0 {
                    return Err("unexpected address closing parenthesis");
                }
            }
            _ => {}
        }
        if c == delimiter && depth == 0 {
            parts.push(s[start..i].trim());
            start = i + c.len_utf8();
        }
    }
    if brackets == Round && (quoted || depth != 0) {
        return Err("unclosed AT&T operand");
    }
    parts.push(s[start..].trim());
    if brackets == Round && parts.iter().any(|part| part.is_empty()) {
        return Err("empty AT&T operand");
    }
    Ok(parts)
}
pub fn integer(s: &str) -> Result<i128, String> {
    integer_literal(s).or_else(|_| expression::constant(s))
}
fn integer_literal(s: &str) -> Result<i128, String> {
    let s = s.trim();
    let (sign, s) = if let Some(s) = s.strip_prefix('-') {
        (-1, s)
    } else {
        (1, s.strip_prefix('+').unwrap_or(s))
    };
    let (radix, s) = if let Some(s) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (16, s)
    } else if let Some(s) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        (2, s)
    } else if s.len() > 1 && s.starts_with('0') {
        // GAS and LLVM MC read a leading zero as octal, so `010` is 8 and `08` is invalid.
        (8, &s[1..])
    } else {
        (10, s)
    };
    // from_str_radix accepts its own sign; only the leading one parsed above is valid.
    if s.starts_with(['+', '-']) {
        return Err(format!("invalid integer `{s}`"));
    }
    let n = i128::from_str_radix(s, radix).map_err(|_| format!("invalid integer `{s}`"))?;
    // LLVM MC rejects integer literals wider than 64 bits in every expression.
    if n > i128::from(u64::MAX) {
        return Err(format!("integer literal `{s}` exceeds 64 bits"));
    }
    Ok(sign * n)
}
pub fn unquote(s: &str) -> Result<Vec<u8>, String> {
    crate::directive::unquote(s, true)
}
pub fn symbol(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.starts_with('"') {
        return String::from_utf8(unquote(s)?).map_err(|_| "symbol is not UTF-8".into());
    }
    if s.is_empty()
        || s.as_bytes().first().is_some_and(u8::is_ascii_digit)
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.$".contains(&b))
    {
        return Err(format!("invalid symbol `{s}`"));
    }
    Ok(s.into())
}
/// Parse the linear symbol expressions emitted by the compiler.
pub fn address(s: &str) -> Result<Address, String> {
    let mut out = Address::default();
    let (constant, terms) = expression::parse(s)?.linear()?;
    out.expression.constant = constant;
    for (term, sign) in terms {
        let parts = split_inline(&term, '@');
        let name = symbol(parts[0])?;
        if parts.len() > 2 {
            return Err("multiple relocation modifiers".into());
        }
        if let Some(modifier) = parts.get(1) {
            if out.modifier != Modifier::None {
                return Err("multiple relocation modifiers".into());
            }
            out.modifier = match lowercase(modifier).as_ref() {
                "plt" => Modifier::Plt,
                "gotpcrel" => Modifier::GotPcRel,
                "tpoff" => Modifier::TpOff,
                "gottpoff" => Modifier::GotTpOff,
                "dtpoff" => Modifier::DtpOff,
                "tlsgd" => Modifier::TlsGd,
                "tlsld" => Modifier::TlsLd,
                "tlsdesc" => Modifier::TlsDesc,
                _ => return Err(format!("unsupported relocation modifier `{modifier}`")),
            };
        }
        if sign != 1 && sign != -1 {
            return Err("expression has multiple symbols with the same sign".into());
        }
        let slot = if sign == 1 {
            &mut out.expression.add
        } else {
            &mut out.expression.subtract
        };
        if slot.replace(name).is_some() {
            return Err("expression has multiple symbols with the same sign".into());
        }
    }
    Ok(out)
}
fn intel_register(s: &str, prefix: bool) -> Option<Register> {
    Register::parse(if prefix { s.strip_prefix('%')? } else { s })
}
fn segment_prefix(s: &str, prefix: bool) -> (&str, Option<u8>) {
    let prefixes = if prefix {
        [("%fs:", 0x64), ("%gs:", 0x65)]
    } else {
        [("fs:", 0x64), ("gs:", 0x65)]
    };
    for (name, byte) in prefixes {
        if let Some(rest) = s.strip_prefix(name) {
            return (rest.trim(), Some(byte));
        }
    }
    (s, None)
}
/// The operand of a leading Intel `offset` operator, which takes a symbol's
/// address.
pub fn strip_offset(s: &str) -> Option<&str> {
    let (operator, address) = s.split_once(char::is_whitespace)?;
    operator
        .eq_ignore_ascii_case("offset")
        .then(|| address.trim_start())
}
fn operand(s: &str, prefix: bool, branch: bool) -> Result<Operand, String> {
    if let Some(reg) = intel_register(s, prefix) {
        return Ok(Operand::Register(reg));
    }
    let (width, s) = format::split_memory_size(s.trim(), |_| true);
    let (s, segment) = segment_prefix(s, prefix);
    if s.starts_with('[') || segment.is_some() || width != 0 {
        let body = if s.starts_with('[') {
            s.strip_prefix('[')
                .unwrap()
                .strip_suffix(']')
                .ok_or("unclosed memory operand")?
        } else {
            s
        };
        let mut mem = Memory::parsed(width, segment);
        // Split signed address terms outside quotes; registers cannot be subtracted.
        let (mut quote, mut escaped, mut start, mut sign, mut depth) = (false, false, 0, 1, 0);
        let mut terms = SmallVec::<[_; 4]>::new();
        for (i, c) in body.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if quote && c == '\\' {
                escaped = true;
                continue;
            }
            if c == '"' {
                quote = !quote
            }
            if !quote && c == '(' {
                depth += 1;
                if depth > 64 {
                    return Err("memory expression nesting exceeds 64".into());
                }
            }
            if !quote && c == ')' {
                depth -= 1;
                if depth < 0 {
                    return Err("unexpected memory expression closing parenthesis".into());
                }
            }
            if !quote && depth == 0 && (c == '+' || c == '-') {
                if !body[start..i].trim().is_empty() {
                    terms.push((sign, body[start..i].trim()));
                } else if i != 0 {
                    // Retain unary signs inside the term. The expression
                    // parser must distinguish rax--8 from rax-8.
                    continue;
                }
                sign = if c == '-' { -1 } else { 1 };
                start = i + 1;
            }
        }
        terms.push((sign, body[start..].trim()));
        let mut remaining = String::new();
        for (sign, term) in terms {
            let factors = split_inline(term, '*');
            let scaled = if factors.len() == 2 {
                if let Some(r) = intel_register(factors[0], prefix) {
                    Some((r, integer(factors[1])?))
                } else if let Some(r) = intel_register(factors[1], prefix) {
                    Some((r, integer(factors[0])?))
                } else {
                    None
                }
            } else if factors.len() > 2
                && factors.iter().any(|s| intel_register(s, prefix).is_some())
            {
                return Err("invalid address product".into());
            } else {
                None
            };
            if let Some((r, scale)) = scaled {
                if sign < 0 || ![1, 2, 4, 8].contains(&scale) || mem.index.is_some() {
                    return Err("invalid memory index/scale".into());
                }
                mem.index = Some(r);
                mem.scale = scale as u8;
            } else if let Some(r) = intel_register(term, prefix) {
                if sign < 0 {
                    return Err("cannot subtract an address register".into());
                }
                if matches!(
                    r.class,
                    RegisterClass::Xmm | RegisterClass::Ymm | RegisterClass::Zmm
                ) && mem.index.is_none()
                {
                    mem.index = Some(r)
                } else if mem.base.is_none() {
                    mem.base = Some(r)
                } else if mem.index.is_none() {
                    mem.index = Some(r)
                } else {
                    return Err("too many address registers".into());
                }
            } else {
                if sign < 0 {
                    remaining.push('-')
                } else if !remaining.is_empty() {
                    remaining.push('+')
                }
                remaining.push_str(term);
            }
        }
        if !remaining.is_empty() {
            if expression::has_unquoted_register(&expression::parse(&remaining)?) {
                return Err(
                    "grouped register arithmetic is not supported in memory expressions".into(),
                );
            }
            mem.displacement = address(&remaining)?
        }
        mem.check_parsed_address()?;
        return Ok(Operand::Memory(mem));
    }
    if let Some(s) = strip_offset(s) {
        return Ok(Operand::Immediate(address(s)?));
    }
    let a = address(s)?;
    // A symbol names its memory unless `offset` precedes it or it is a branch
    // target. A symbol difference is a number.
    if !branch && a.expression.add.is_some() && a.expression.subtract.is_none() {
        let mut memory = Memory::parsed(0, None);
        memory.displacement = a;
        return Ok(Operand::Memory(memory));
    }
    Ok(Operand::Immediate(a))
}
fn parse_instruction(s: &str, syntax: Syntax, prefix: bool) -> Result<Instruction, String> {
    let s = s.trim();
    if let Some(i) = evex::decorated(s, syntax, prefix)? {
        return Ok(i);
    }
    let (mnemonic, operands) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
    let name = lowercase(mnemonic);
    if let Some(i) = core::parse_string(&name, operands, syntax == Syntax::Att, prefix) {
        return i;
    }
    match name.as_ref() {
        "data16" => {
            let i = parse_instruction(operands, syntax, prefix)?;
            if matches!(i.opcode, Opcode::Core(_)) {
                i.core_prefix("data16")
            } else {
                i.x87_data16()
            }
        }
        name @ ("rep" | "repe" | "repz" | "repne" | "repnz" | "fs" | "gs" | "addr32") => {
            let mut i = parse_instruction(operands, syntax, prefix)?;
            // GCC spells `pause` this way.
            if name == "rep" && i.opcode == Opcode::Nop && i.operands.is_empty() {
                i.opcode = Opcode::Pause;
                return Ok(i);
            }
            i.core_prefix(name)
        }
        "rex64" => {
            let mut i = parse_instruction(operands, syntax, prefix)?;
            i.opcode = match i.opcode {
                Opcode::V3(v) if !i.lock => {
                    Opcode::V3(v.with_rex_w().ok_or("rex64 requires a PCMP string form")?)
                }
                Opcode::V2(v) if !i.lock => Opcode::V2(
                    v.with_rex_w()
                        .ok_or("rex64 is supported only for PCMP string forms")?,
                ),
                _ => return Err("rex64 is supported only for PCMP string forms".into()),
            };
            Ok(i)
        }
        _ => {
            let lock = name == "lock";
            let (mnemonic, operands) = if lock {
                let rest = operands.trim();
                if syntax == Syntax::Intel && rest.is_empty() {
                    return Err("lock requires an instruction".into());
                }
                rest.split_once(char::is_whitespace).unwrap_or((rest, ""))
            } else {
                (mnemonic, operands)
            };
            let parse = match syntax {
                Syntax::Intel => Instruction::parse_intel_body,
                Syntax::Att => att::parse_body,
            };
            if let Some((base, predicate)) = vector_comparison(&name) {
                let operands = match syntax {
                    Syntax::Intel => format!("{operands}, {predicate}"),
                    Syntax::Att => format!("${predicate}, {operands}"),
                };
                return parse(&base, &operands, prefix, lock);
            }
            let mut inst = parse(mnemonic, operands, prefix, lock)?;
            // Both dialects allow either order. ModRM.reg must hold the register.
            if matches!(inst.opcode, Opcode::Test | Opcode::Xchg)
                && matches!(
                    inst.operands.as_slice(),
                    [Operand::Register(_), Operand::Memory(_)]
                )
            {
                inst.operands.swap(0, 1);
            }
            Ok(inst)
        }
    }
}
/// The mnemonic and predicate immediate of a VEX or EVEX comparison that names
/// its predicate, such as `vcmpltps` or `vpcmpleud`.
fn vector_comparison(name: &str) -> Option<(String, usize)> {
    const FLOAT: [&str; 32] = [
        "eq", "lt", "le", "unord", "neq", "nlt", "nle", "ord", "eq_uq", "nge", "ngt", "false",
        "neq_oq", "ge", "gt", "true", "eq_os", "lt_oq", "le_oq", "unord_s", "neq_us", "nlt_uq",
        "nle_uq", "ord_s", "eq_us", "nge_uq", "ngt_uq", "false_os", "neq_os", "ge_oq", "gt_oq",
        "true_us",
    ];
    // Full spellings of the first sixteen.
    const FLOAT_FULL: [&str; 16] = [
        "eq_oq", "lt_os", "le_os", "unord_q", "neq_uq", "nlt_us", "nle_us", "ord_q", "eq_uq",
        "nge_us", "ngt_us", "false_oq", "neq_oq", "ge_os", "gt_os", "true_uq",
    ];
    // Predicates 3 and 7 are constants without a name.
    const INTEGER: [&str; 7] = ["eq", "lt", "le", "", "neq", "nlt", "nle"];
    let (stem, rest, shapes): (_, _, &[&str]) = if let Some(rest) = name.strip_prefix("vcmp") {
        ("vcmp", rest, &["ps", "pd", "ss", "sd"])
    } else {
        let rest = name.strip_prefix("vpcmp")?;
        // `vpcmpeqb` and the like are instructions of their own.
        if Opcode::parse(name).is_some() {
            return None;
        }
        ("vpcmp", rest, &["ub", "uw", "ud", "uq", "b", "w", "d", "q"])
    };
    let (predicate, shape) = shapes
        .iter()
        .find_map(|shape| Some((rest.strip_suffix(shape)?, shape)))?;
    let find = |names: &[&str]| names.iter().position(|&n| n == predicate);
    let control = if predicate.is_empty() {
        None
    } else if stem == "vcmp" {
        find(&FLOAT).or_else(|| find(&FLOAT_FULL))
    } else {
        find(&INTEGER)
    }?;
    Some((format!("{stem}{shape}"), control))
}
impl Instruction {
    pub fn parse_intel(s: &str) -> Result<Self, String> {
        parse_instruction(s, Syntax::Intel, false)
    }

    fn parse_intel_body(
        mnemonic: &str,
        operands: &str,
        prefix: bool,
        lock: bool,
    ) -> Result<Self, String> {
        let name = lowercase(mnemonic);
        let opcode = Opcode::parse(&name)
            .ok_or_else(|| format!("unsupported x86 instruction `{mnemonic}`"))?;
        let branch = opcode.is_direct_branch()
            || matches!(opcode, Opcode::Extension(ExtensionOpcode::Jmpabs));
        let operands = if operands.trim().is_empty() {
            Vec::new()
        } else {
            split_inline(operands, ',')
                .into_iter()
                .map(|s| operand(s, prefix, branch))
                .collect::<Result<_, _>>()?
        };
        if matches!(opcode, Opcode::X87(op) if op.environment())
            && operands
                .iter()
                .any(|o| matches!(o, Operand::Memory(m) if m.width != 0))
        {
            return Err(
                "use an unsized x87 environment/state operand, with data16 for its 16-bit layout"
                    .into(),
            );
        }
        let opcode = opcode.with_operand_form(&operands);
        Self {
            opcode,
            operands,
            lock,
        }
        .core_suffix(&name)
    }
}

/// Parse source (initially Intel) into shared program items. Directives retain their ELF
/// spelling; instructions have architecture-specific identities and operands.
pub fn parse_program(source: &str) -> Result<crate::Program, String> {
    SourceParser::default().parse(source)
}

/// A parsed source statement. Directive text borrows the input so consumers can
/// decode it without first allocating a temporary program or string.
#[derive(Debug)]
pub enum SourceItem<'a> {
    Instruction(Instruction),
    Label(String),
    Text(&'a str),
}

impl SourceParser {
    /// Parse a fragment while retaining syntax directives for the next fragment.
    pub fn parse(&mut self, source: &str) -> Result<crate::Program, String> {
        let mut p = crate::Program::new();
        self.parse_with(source, |_, item| match item {
            SourceItem::Instruction(i) => p.x86_instruction(i),
            SourceItem::Label(name) => p.label(name),
            SourceItem::Text(text) => {
                p.text(text);
                p.text("\n");
            }
        })?;
        Ok(p)
    }

    /// Emit statements in source order with one-based source lines. Syntax
    /// state and items preceding an error are consumed, as with `parse`.
    pub fn parse_with<'a>(
        &mut self,
        source: &'a str,
        mut emit: impl FnMut(usize, SourceItem<'a>),
    ) -> Result<(), String> {
        for (line, source) in source.lines().enumerate() {
            let mut quote = false;
            let mut escaped = false;
            let mut end = source.len();
            for (i, c) in source.char_indices() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if quote && c == '\\' {
                    escaped = true;
                    continue;
                }
                if c == '"' {
                    quote = !quote
                }
                if !quote && (c == '#' || source[i..].starts_with("//")) {
                    end = i;
                    break;
                }
            }
            for statement in split_inline(&source[..end], ';') {
                let mut s = statement.trim();
                if s.is_empty() {
                    continue;
                }
                // A colon in fs:/gs: is part of an instruction, not a label.
                let labels = split_inline(s, ':');
                if labels.len() > 1
                    && (labels[0].starts_with('"') || !labels[0].contains(char::is_whitespace))
                {
                    let name = symbol(labels[0]).map_err(|e| format!("line {}: {e}", line + 1))?;
                    emit(line + 1, SourceItem::Label(name));
                    let mut quote = false;
                    let mut escaped = false;
                    let colon = s
                        .char_indices()
                        .find_map(|(i, c)| {
                            if escaped {
                                escaped = false;
                                return None;
                            }
                            if quote && c == '\\' {
                                escaped = true;
                                return None;
                            }
                            if c == '"' {
                                quote = !quote
                            }
                            if c == ':' && !quote { Some(i) } else { None }
                        })
                        .unwrap();
                    s = s[colon + 1..].trim();
                }
                if s.is_empty() {
                    continue;
                }
                if self
                    .syntax_directive(s)
                    .map_err(|e| format!("line {}: {e}", line + 1))?
                {
                    continue;
                }
                if let Some(bytes) = standalone_prefix(s) {
                    emit(line + 1, SourceItem::Text(bytes));
                } else if s.starts_with('.') || split_inline(s, '=').len() == 2 {
                    emit(line + 1, SourceItem::Text(s));
                } else {
                    let instruction = match self.instruction(s) {
                        Ok(instruction) => instruction,
                        Err(e) => {
                            // GNU as emits a prefix the instruction does not
                            // take as its own byte first, as in GCC's
                            // `rep bsf` and `notrack jmp`.
                            let error = || format!("line {}: {e}", line + 1);
                            let (prefix, rest) =
                                s.split_once(char::is_whitespace).ok_or_else(error)?;
                            let rest = rest.trim();
                            // A second prefix of any kind is an error, as in GNU as.
                            let first = rest.split_whitespace().next().unwrap_or("");
                            if standalone_prefix(first).is_some() || lowercase(first) == "lock" {
                                return Err(error());
                            }
                            let instruction = self.instruction(rest).map_err(|_| error())?;
                            if !byte_prefix(prefix, &instruction) {
                                return Err(error());
                            }
                            emit(
                                line + 1,
                                SourceItem::Text(standalone_prefix(prefix).unwrap()),
                            );
                            instruction
                        }
                    };
                    emit(line + 1, SourceItem::Instruction(instruction));
                }
            }
        }
        Ok(())
    }
}

/// Whether GNU as accepts `prefix` before an instruction that does not take
/// it, emitting the prefix as its own byte: `rep ret`, `repne ret` and
/// `rep bsf`/`bsr` (TZCNT and LZCNT encodings), `notrack`, `cs` and `ds` on
/// branches, `data16`, and `rex64 call` from GCC's general
/// dynamic TLS sequence. A REX prefix must directly precede the opcode, which
/// holds for `call`.
fn byte_prefix(prefix: &str, instruction: &Instruction) -> bool {
    let indirect = matches!(
        instruction.operands.as_slice(),
        [Operand::Register(_) | Operand::Memory(_)]
    );
    match lowercase(prefix).as_ref() {
        "rep" | "repe" | "repz" => {
            matches!(instruction.opcode, Opcode::Ret | Opcode::Bsf | Opcode::Bsr)
        }
        "repne" | "repnz" => instruction.opcode == Opcode::Ret,
        "notrack" => matches!(instruction.opcode, Opcode::Call | Opcode::Jmp) && indirect,
        // Branch hints. `fs` and `gs` belong in a memory operand instead.
        "cs" | "ds" => matches!(instruction.opcode, Opcode::Call | Opcode::Jmp),
        "data16" => true,
        "rex64" => instruction.opcode == Opcode::Call,
        _ => false,
    }
}

// GNU standalone prefixes occupy their own byte positions. In particular,
// labels and directives after them must not move before the prefix byte.
fn standalone_prefix(s: &str) -> Option<&'static str> {
    if s.contains(char::is_whitespace) {
        return None;
    }
    Some(match lowercase(s).as_ref() {
        "rep" | "repe" | "repz" | "xrelease" => ".byte 0xf3",
        "repne" | "repnz" | "xacquire" => ".byte 0xf2",
        "lock" => ".byte 0xf0",
        "data16" => ".byte 0x66",
        "addr32" => ".byte 0x67",
        "rex" => ".byte 0x40",
        "rex64" => ".byte 0x48",
        "cs" => ".byte 0x2e",
        "ds" | "notrack" => ".byte 0x3e",
        "fs" => ".byte 0x64",
        "gs" => ".byte 0x65",
        _ => return None,
    })
}

mod att;
pub use att::{SourceParser, Syntax};

mod format;
pub use format::{memory_size_prefix, write_expression, write_instruction};

mod extensions;
mod features;
pub use extensions::ExtensionOpcode;
mod fixed;
pub use fixed::FixedOpcode;
mod x87_extra;
pub use features::{CpuLevel, Features};
pub use x87_extra::X87Opcode;

mod v2;
pub use v2::{V2Form, V2Opcode, V2Spec};

mod core;
pub use core::{CoreOpcode, LoopKind, Repeat, StringKind};
mod v3;
pub use v3::{V3_FORMS, V3Form, V3Opcode, V3Operand, vex_form};

fn apply_egpr_features(operands: &[Operand], required: &mut Features) {
    let egpr = |r: Register| r.class == RegisterClass::Gpr && r.number >= 16;
    if operands.iter().any(|operand| match operand {
        Operand::Register(r) => egpr(*r),
        Operand::Memory(m) => m.base.into_iter().chain(m.index).any(egpr),
        Operand::Immediate(_) => false,
    }) {
        required.apx_f = true;
        required.xsave = true;
        required.osxsave = true;
    }
}

/// Includes operand-specific requirements (e.g. AVX2 register broadcasts).
///
/// Like [`Instruction::required_features`], this is a feature query, not operand
/// validation: unmatched forms retain the opcode's requirements. Lock and
/// segment overrides do not participate in feature selection.
pub fn required_features(opcode: Opcode, operands: &[Operand]) -> Features {
    let opcode = evex::promote(opcode, operands);
    let mut required = if let Opcode::Evex(op) = opcode {
        evex::form(&Instruction {
            opcode,
            operands: operands.to_vec(),
            lock: false,
        })
        .map_or(op.kind.required_features(), |f| f.requirements())
    } else {
        let base = opcode.required_features();
        if base.avx {
            v3::form(opcode, operands).map_or(base, |f| v3::requirement(f.isa))
        } else {
            base
        }
    };
    apply_egpr_features(operands, &mut required);
    required
}

impl Instruction {
    /// Includes operand-specific requirements (e.g. AVX2 register broadcasts).
    pub fn required_features(&self) -> Features {
        let mut required = if let Opcode::Evex(op) = self.opcode {
            evex::form(self).map_or(op.kind.required_features(), |f| f.requirements())
        } else {
            return required_features(self.opcode, &self.operands);
        };
        apply_egpr_features(&self.operands, &mut required);
        required
    }
}
