//! Long-mode byte decoding from the same generated forms as the assembler.
use keel_asm_ir::x86::{
    EvexOptions, Register, RegisterClass, Rounding,
    evex::{self, EvexForm, EvexFunctionality, EvexMaskMode, EvexOperandStyle},
    isa::{self, ImplicitRegister, IsaForm, IsaOperand, OperandEncoding, OperandKind},
};
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operand {
    Register(String),
    Immediate(i128),
    Target(u64),
    Memory {
        bits: u16,
        address_bits: u16,
        base: Option<String>,
        index: Option<String>,
        scale: u8,
        displacement: i64,
        segment: Option<&'static str>,
    },
}
#[derive(Clone, Debug)]
pub struct Instruction {
    pub address: u64,
    pub bytes: Vec<u8>,
    pub form: &'static IsaForm,
    pub operand_size: u16,
    pub operands: Vec<Operand>,
    pub lock: bool,
    pub repeat: u8,
    /// Segment override of a memory operand that the operand list leaves out.
    pub segment: Option<&'static str>,
    /// Whether an operand that the list leaves out uses a 32-bit address.
    pub address32: bool,
    pub evex: Option<EvexOptions>,
}
impl fmt::Display for Operand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Register(name) => f.write_str(name),
            Self::Immediate(value) => write!(f, "{value}"),
            Self::Target(address) => write!(f, "0x{address:x}"),
            Self::Memory {
                bits,
                base,
                index,
                scale,
                displacement,
                segment,
                ..
            } => {
                if let Some(prefix) = keel_asm_ir::x86::memory_size_prefix(*bits) {
                    f.write_str(prefix)?;
                }
                if let Some(segment) = segment {
                    write!(f, "{segment}:")?;
                }
                f.write_str("[")?;
                let mut has_address = false;
                if let Some(base) = base {
                    f.write_str(base)?;
                    has_address = !base.is_empty();
                }
                if let Some(index) = index {
                    if has_address {
                        f.write_str(" + ")?;
                    }
                    f.write_str(index)?;
                    has_address |= !index.is_empty();
                    if *scale != 1 {
                        write!(f, "*{scale}")?;
                        has_address = true;
                    }
                }
                if !has_address {
                    write!(f, "{displacement}")?;
                } else if *displacement != 0 {
                    f.write_str(if *displacement < 0 { " - " } else { " + " })?;
                    write!(f, "{}", displacement.unsigned_abs())?;
                }
                f.write_str("]")
            }
        }
    }
}

impl fmt::Display for Instruction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(options) = self.evex {
            if options.address32 {
                f.write_str("addr32 ")?;
            }
            f.write_str("{evex} ")?;
        }
        if let Some(segment) = self.segment {
            write!(f, "{segment} ")?;
        }
        if self.address32 {
            f.write_str("addr32 ")?;
        }
        if self.lock {
            f.write_str("lock ")?;
        }
        match self.repeat {
            0xf3 => f.write_str("rep ")?,
            0xf2 => f.write_str("repne ")?,
            _ => {}
        }
        let mnemonic = if self.form.far {
            match self.form.mnemonic {
                "call" => "callf",
                "jmp" => "jmpf",
                "ret" => match self.operand_size {
                    16 => "retfw",
                    64 => "retfq",
                    _ => "retf",
                },
                name => name,
            }
        } else {
            isa::fixed_width_mnemonic(self.form.mnemonic, self.operand_size)
                .unwrap_or(self.form.mnemonic)
        };
        f.write_str(mnemonic)?;
        let options = self.evex.unwrap_or_default();
        let round_before_last = options.rounding.is_some()
            && match self.operands.last() {
                Some(Operand::Immediate(_)) => true,
                Some(Operand::Register(name)) => Register::parse(name)
                    .is_some_and(|register| register.class == RegisterClass::Gpr),
                _ => false,
            };
        evex::write_operands(
            f,
            options,
            &self.operands,
            EvexOperandStyle::Disassembly,
            round_before_last,
            |operand| matches!(operand, Operand::Memory { .. }),
            |w, operand| write!(w, "{operand}"),
        )
    }
}

impl Instruction {
    /// Return the canonical assembly spelling, including EVEX decorators.
    pub fn assembly(&self) -> String {
        self.to_string()
    }
}

#[derive(Clone, Copy)]
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}
impl Reader<'_> {
    fn byte(&mut self) -> Option<u8> {
        if self.pos >= 15 {
            return None;
        }
        let value = *self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(value)
    }
    fn number(&mut self, n: usize, signed: bool) -> Option<i128> {
        if n == 0 || n > 8 {
            return None;
        }
        let mut value = 0u64;
        for shift in 0..n {
            value |= u64::from(self.byte()?) << (shift * 8);
        }
        Some(if signed {
            ((value as i64) << (64 - n * 8) >> (64 - n * 8)) as i128
        } else {
            value as i128
        })
    }
}
#[derive(Clone, Copy)]
struct EvexPrefix {
    ll: u8,
    r_high: u8,
    b: bool,
    zero: bool,
    mask: u8,
}
#[derive(Clone, Copy, Default)]
struct Prefix {
    p66: bool,
    address32: bool,
    rex: u8,
    rex2: bool,
    rex2_high: u8,
    rep: u8,
    lock: bool,
    segment: Option<&'static str>,
    vex: bool,
    evex: Option<EvexPrefix>,
    map: u8,
    l: bool,
    source: u8,
}
impl Prefix {
    fn w(self) -> bool {
        self.rex & 8 != 0
    }
    fn b(self) -> u8 {
        (self.rex & 1) | ((self.rex2_high >> 3) & 2)
    }
    fn x(self) -> u8 {
        ((self.rex >> 1) & 1) | ((self.rex2_high >> 4) & 2)
    }
    fn r(self) -> u8 {
        ((self.rex >> 2) & 1) | ((self.rex2_high >> 5) & 2)
    }
    fn address(self) -> u16 {
        if self.address32 { 32 } else { 64 }
    }
}

fn prefixes(r: &mut Reader<'_>) -> Option<Prefix> {
    let mut p = Prefix::default();
    let mut had_rex = false;
    loop {
        match *r.bytes.get(r.pos)? {
            0x66 => {
                p.p66 = true;
                p.rex = 0;
            }
            0x67 => {
                p.address32 = true;
                p.rex = 0;
            }
            0xf0 => {
                p.lock = true;
                p.rex = 0;
            }
            n @ (0xf2 | 0xf3) => {
                p.rep = n;
                p.rex = 0;
            }
            n @ (0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65) => {
                p.segment = Some(match n {
                    0x26 => "es",
                    0x2e => "cs",
                    0x36 => "ss",
                    0x3e => "ds",
                    0x64 => "fs",
                    _ => "gs",
                });
                p.rex = 0;
            }
            n @ 0x40..=0x4f => {
                p.rex = n;
                had_rex = true;
            }
            _ => break,
        }
        r.byte()?;
    }
    let first = *r.bytes.get(r.pos)?;
    if first == 0xd5 {
        // REX2 must be the final prefix and cannot follow any REX prefix.
        if had_rex {
            return None;
        }
        r.byte()?;
        let payload = r.byte()?;
        p.rex2 = true;
        p.rex2_high = payload & 0x70;
        p.rex = 0x40 | (payload & 15);
        p.map = payload >> 7;
    } else if first == 0x62 {
        if had_rex || p.p66 || p.rep != 0 || p.lock {
            return None;
        }
        r.byte()?;
        let a = r.byte()?;
        let b = r.byte()?;
        let c = r.byte()?;
        if !matches!(a & 15, 1..=3 | 5 | 6) || b & 4 == 0 {
            return None;
        }
        p.map = a & 7;
        p.rex = ((!a >> 5) & 7) | ((b >> 4) & 8);
        p.source = ((!b >> 3) & 15) | ((!c & 8) << 1);
        p.evex = Some(EvexPrefix {
            ll: (c >> 5) & 3,
            r_high: (!a >> 4) & 1,
            b: c & 16 != 0,
            zero: c & 128 != 0,
            mask: c & 7,
        });
        match b & 3 {
            1 => p.p66 = true,
            2 => p.rep = 0xf3,
            3 => p.rep = 0xf2,
            _ => {}
        }
    } else if first == 0xc4 || first == 0xc5 {
        if had_rex || p.p66 || p.rep != 0 || p.lock {
            return None;
        }
        r.byte()?;
        p.vex = true;
        let a = r.byte()?;
        let b = if first == 0xc5 {
            p.map = 1;
            p.rex = (!a >> 5) & 4;
            a
        } else {
            p.map = a & 31;
            p.rex = (!a >> 5) & 7;
            r.byte()?
        };
        if first == 0xc4 {
            p.rex |= (b >> 4) & 8;
        }
        p.source = (!b >> 3) & 15;
        p.l = b & 4 != 0;
        match b & 3 {
            1 => p.p66 = true,
            2 => p.rep = 0xf3,
            3 => p.rep = 0xf2,
            _ => {}
        }
    }
    Some(p)
}
fn gpr(n: u8, bits: u16, rex: bool) -> String {
    // Legacy and VEX fields have four bits; REX2 adds a fifth (r16-r31).
    keel_asm_ir::x86::Register {
        class: keel_asm_ir::x86::RegisterClass::Gpr,
        number: n,
        width: if matches!(bits, 8 | 16 | 32) {
            bits
        } else {
            64
        },
        high_byte: bits == 8 && !rex && (4..8).contains(&n),
    }
    .to_string()
}
fn register(spec: IsaOperand, n: u8, size: u16, p: Prefix) -> Option<String> {
    if let Some(bits) = spec.gpr_width(size, p.address()) {
        return Some(gpr(
            n,
            bits,
            spec.kind != OperandKind::Gpr8 || p.rex != 0 || p.vex,
        ));
    }
    Some(match spec.kind {
        OperandKind::ImplicitReg => match spec.register {
            ImplicitRegister::OszAx => gpr(0, size, true),
            ImplicitRegister::AszAx => gpr(0, p.address(), true),
            other => other.as_str().into(),
        },
        kind => keel_asm_ir::x86::isa::register_name(kind.as_str(), n)?,
    })
}
#[derive(Clone, Copy)]
struct Memory {
    base: Option<u8>,
    index: Option<u8>,
    scale: u8,
    disp: i64,
    ip: bool,
    sib: bool,
}
fn memory(r: &mut Reader<'_>, m: u8, p: Prefix) -> Option<Memory> {
    let mode = m >> 6;
    let rm = m & 7;
    let mut out = Memory {
        base: Some(rm + 8 * p.b()),
        index: None,
        scale: 1,
        disp: 0,
        ip: false,
        sib: false,
    };
    if rm == 4 {
        let sib = r.byte()?;
        out.sib = true;
        out.scale = 1 << (sib >> 6);
        out.index = Some(((sib >> 3) & 7) + 8 * p.x());
        out.base = Some((sib & 7) + 8 * p.b());
        if mode == 0 && sib & 7 == 5 {
            out.base = None;
            out.disp = r.number(4, true)? as i64;
        }
    } else if mode == 0 && rm == 5 {
        out.base = None;
        out.ip = true;
        out.disp = r.number(4, true)? as i64;
    }
    if mode == 1 {
        out.disp = r.number(1, true)? as i64;
    } else if mode == 2 {
        out.disp = r.number(4, true)? as i64;
    }
    Some(out)
}

/// Whether a form reads memory it does not list as an operand through a segment
/// that a prefix can replace, and whether the address size changes the form.
fn implicit_memory(f: &IsaForm) -> (bool, bool) {
    match (f.map, f.byte) {
        // movs, cmps, lods, outs and xlat
        (0, 0xa4..=0xa7 | 0xac | 0xad | 0x6e | 0x6f | 0xd7) => (true, true),
        // stos, scas and ins always use es; loop counts in ecx or rcx
        (0, 0xaa | 0xab | 0xae | 0xaf | 0x6c | 0x6d | 0xe0..=0xe2) => (false, true),
        // maskmovq, maskmovdqu and vmaskmovdqu
        (1, 0xf7) => (true, true),
        _ => (false, false),
    }
}

fn decode_form(
    mut r: Reader<'_>,
    p: Prefix,
    byte: u8,
    f: &'static IsaForm,
    ef: Option<&'static EvexForm>,
    address: u64,
) -> Option<Instruction> {
    if f.vex != p.vex
        || f.map != p.map
        || f.byte != byte
        || (f.rex2 == -1 && p.rex2)
        || (f.rex2 == 1 && !p.rex2)
    {
        return None;
    }
    if (f.w >= 0 && (f.w == 1) != p.w()) || (f.b >= 0 && f.b as u8 != p.b() & 1) {
        return None;
    }
    let mut evex_options = None;
    if let Some(e) = p.evex {
        let ef = ef?;
        if ef.evex_b >= 0 && (ef.evex_b == 1) != e.b {
            return None;
        }
        let mut options = EvexOptions {
            address32: p.address32,
            mask: (e.mask != 0).then_some(e.mask),
            zero: e.zero,
            ..EvexOptions::default()
        };
        if ef.mask == EvexMaskMode::Forbidden && e.mask != 0
            || ef.mask == EvexMaskMode::Required && e.mask == 0
            || e.zero && (!ef.zero || e.mask == 0)
        {
            return None;
        }
        if e.b && ef.functionality == EvexFunctionality::Rounding {
            options.rounding = Some(match e.ll {
                0 => Rounding::Nearest,
                1 => Rounding::Down,
                2 => Rounding::Up,
                _ => Rounding::Zero,
            });
        } else {
            if ef.ll_mask & (1 << e.ll) == 0 {
                return None;
            }
            if e.b {
                match ef.functionality {
                    EvexFunctionality::Sae => options.rounding = Some(Rounding::Sae),
                    EvexFunctionality::Broadcast => {
                        let spec = *f.operands.iter().find(|o| o.kind == OperandKind::Mem)?;
                        options.broadcast =
                            u8::try_from(ef.memory_bytes(spec, false) * 8 / ef.element).ok()?;
                    }
                    EvexFunctionality::None => {}
                    EvexFunctionality::Rounding => return None,
                }
            }
        }
        evex_options = Some(options);
    } else if f.vector != 0 && (f.vector == 256) != p.l {
        return None;
    }
    if f.prefix == 0 && (p.rep != 0 || p.p66) {
        return None;
    }
    if f.prefix == 0x66 && !p.p66
        || f.prefix == 0xf2 && p.rep != 0xf2
        || f.prefix == 0xf3 && p.rep != 0xf3
        || f.prefix == -2 && p.rep == 0xf3
    {
        return None;
    }
    // In the two- and three-byte maps, F2 and F3 select the instruction even
    // when 66 is also present.
    if f.prefix == 0x66 && p.map != 0 && p.rep != 0 {
        return None;
    }
    if p.lock && !f.lock {
        return None;
    }
    if f.group1 >= 0 && (f.group1 == 1) != (p.rep != 0) {
        return None;
    }
    let size = f.operand_size(p.p66, p.w());
    if !f.allows_size(size) || f.addresses & if p.address32 { 2 } else { 4 } == 0 {
        return None;
    }
    let m = if f.mod_mask != 0 {
        Some(r.byte()?)
    } else {
        None
    };
    if let Some(m) = m
        && ((!f.ignore_mod && f.mod_mask & (1 << (m >> 6)) == 0)
            || f.reg_mask & (1 << ((m >> 3) & 7)) == 0
            || f.rm_mask & (1 << (m & 7)) == 0)
    {
        return None;
    }
    if f.isa.starts_with("AMX_") {
        // AMX tile registers have only three number bits. The generic VEX
        // extensions remain available to the GPR base/index of memory forms.
        if f.operands
            .iter()
            .any(|o| o.kind == OperandKind::Tmm && o.encoding == OperandEncoding::ModrmReg)
            && p.r() != 0
            || f.operands
                .iter()
                .any(|o| o.kind == OperandKind::Tmm && o.encoding == OperandEncoding::ModrmRm)
                && p.b() != 0
            || f.operands
                .iter()
                .any(|o| o.kind == OperandKind::Tmm && o.encoding == OperandEncoding::NdsNdd)
                && p.source >= 8
        {
            return None;
        }
    }
    let mut mem = if let Some(m) = m {
        if m >> 6 != 3 && !f.ignore_mod {
            Some(memory(&mut r, m, p)?)
        } else {
            None
        }
    } else {
        None
    };
    if m.is_some_and(|m| m >> 6 == 1)
        && let (Some(ef), Some(mem)) = (ef, mem.as_mut())
    {
        mem.disp *=
            i64::from(ef.displacement_scale(evex_options.is_some_and(|o| o.broadcast != 0)));
    }
    let mut operands = Vec::new();
    let mut targets = Vec::new();
    for spec in f.operands {
        let n = match spec.encoding {
            OperandEncoding::ModrmReg => {
                ((m? >> 3) & 7) + p.r() * 8 + p.evex.map_or(0, |e| e.r_high * 16)
            }
            OperandEncoding::ModrmRm => {
                (m? & 7)
                    + p.b() * 8
                    + if p.evex.is_some() && m? >> 6 == 3 {
                        p.x() * 16
                    } else {
                        0
                    }
            }
            OperandEncoding::Opcode => (byte & 7) + p.b() * 8,
            OperandEncoding::NdsNdd => p.source,
            OperandEncoding::Is4 => r.byte()? >> 4,
            _ => 0,
        };
        let n = if p.rex2 && !spec.kind.is_gpr() {
            n & 15
        } else {
            n
        };
        let operand = match spec.kind {
            OperandKind::Mem
            | OperandKind::MemVsibX
            | OperandKind::MemVsibY
            | OperandKind::MemVsibZ
            | OperandKind::Agen
            | OperandKind::AgenNoRel => {
                let mem = mem?;
                let vsib = spec.vsib_index_kind();
                let index = mem.index.filter(|n| vsib.is_some() || *n != 4).map(|n| {
                    if let Some(kind) = vsib {
                        let n = n + if p.evex.is_some() {
                            (p.source >> 4) * 16
                        } else {
                            0
                        };
                        format!("{kind}{n}")
                    } else {
                        gpr(n, p.address(), true)
                    }
                });
                Operand::Memory {
                    bits: if matches!(f.mnemonic, "clflush" | "invlpg")
                        || f.mnemonic.starts_with("prefetch")
                    {
                        // These operands name an address, not a scalar/vector
                        // data access of the imported cache-line width.
                        8
                    } else {
                        ef.map_or(spec.bytes(size), |ef| {
                            ef.memory_bytes(*spec, evex_options.is_some_and(|o| o.broadcast != 0))
                        }) * 8
                    },
                    address_bits: p.address(),
                    base: if mem.ip {
                        Some(if p.address32 { "eip" } else { "rip" }.into())
                    } else {
                        mem.base.map(|n| gpr(n, p.address(), true))
                    },
                    index,
                    scale: mem.scale,
                    displacement: mem.disp,
                    segment: p.segment,
                }
            }
            OperandKind::Moffs => Operand::Memory {
                bits: spec.bytes(size) * 8,
                address_bits: p.address(),
                base: None,
                index: None,
                scale: 1,
                displacement: r.number((p.address() / 8) as usize, false)? as i64,
                segment: p.segment,
            },
            OperandKind::Imm | OperandKind::Abs => Operand::Immediate(
                r.number(spec.bytes(size) as usize, spec.encoding.is_signed_imm())?,
            ),
            OperandKind::ImplicitImm1 => Operand::Immediate(1),
            OperandKind::Rel => {
                targets.push(operands.len());
                Operand::Immediate(r.number(spec.bytes(size) as usize, true)?)
            }
            _ => {
                if ef.is_some() && n >= 16 && spec.kind.is_gpr() {
                    return None;
                }
                Operand::Register(register(*spec, n, size, p)?)
            }
        };
        operands.push(operand);
    }
    let vsib = f.operands.iter().any(|o| o.vsib_index_kind().is_some());
    if !f
        .operands
        .iter()
        .any(|o| o.encoding == OperandEncoding::NdsNdd)
        && (p.vex || p.evex.is_some())
        && (if vsib && p.evex.is_some() {
            p.source & 15
        } else {
            p.source
        }) != 0
    {
        return None;
    }
    if let Some(e) = p.evex {
        if !f
            .operands
            .iter()
            .any(|o| o.encoding == OperandEncoding::ModrmReg)
            && (p.r() != 0 || e.r_high != 0)
        {
            return None;
        }
        if f.gather {
            let number = |name: &str| keel_asm_ir::x86::Register::parse(name).map(|r| r.number);
            let dest = operands.iter().find_map(|o| match o {
                Operand::Register(r) => number(r),
                _ => None,
            });
            let index = operands.iter().find_map(|o| match o {
                Operand::Memory { index: Some(r), .. } => number(r),
                _ => None,
            });
            if dest.is_some() && dest == index {
                return None;
            }
        }
    }
    for index in targets {
        let Operand::Immediate(delta) = operands[index] else {
            unreachable!()
        };
        operands[index] = Operand::Target(
            address
                .wrapping_add(r.pos as u64)
                .wrapping_add_signed(delta as i64),
        );
    }
    let (implicit_source, implicit_address) = implicit_memory(f);
    Some(Instruction {
        address,
        bytes: r.bytes[..r.pos].to_vec(),
        form: f,
        operand_size: size,
        operands,
        lock: p.lock,
        segment: p
            .segment
            .filter(|segment| implicit_source && matches!(*segment, "fs" | "gs")),
        address32: p.address32 && implicit_address,
        evex: evex_options,
        repeat: if (p.rep == 0xf3 && f.rep) || (p.rep == 0xf2 && f.repne) {
            p.rep
        } else {
            0
        },
    })
}

/// Decode one instruction, consuming at most 15 bytes. `None` means invalid,
/// truncated or outside the imported forms; it does not imply a known length.
pub fn decode(bytes: &[u8], address: u64) -> Option<Instruction> {
    let mut r = Reader { bytes, pos: 0 };
    let mut p = prefixes(&mut r)?;
    let mut byte = r.byte()?;
    if p.rex2 && byte == 0x0f {
        return None;
    }
    if !p.vex && p.evex.is_none() && !p.rex2 && byte == 0x0f {
        p.map = 1;
        byte = r.byte()?;
        if byte == 0x38 || byte == 0x3a {
            p.map = if byte == 0x38 { 2 } else { 3 };
            byte = r.byte()?;
        }
    }
    // The imported forms have no wbnoinvd, which would decode as wbinvd.
    if (p.map, byte, p.rep) == (1, 0x09, 0xf3) {
        return None;
    }
    if p.evex.is_some() {
        for ef in isa::evex_decode_forms(p.map, byte) {
            if let Some(instruction) = decode_form(r, p, byte, &ef.form, Some(ef), address) {
                return Some(instruction);
            }
        }
        return None;
    }
    let mut best: Option<(u8, Instruction)> = None;
    for f in isa::decode_forms(p.vex, p.map, byte) {
        if !f.decode || f.vex != p.vex || f.map != p.map || f.byte != byte {
            continue;
        }
        if let Some(instruction) = decode_form(r, p, byte, f, None, address) {
            let score = match f.prefix {
                // The tables also list rdssp and endbr encodings as NOPs.
                1.. => 2 + u8::from(f.mnemonic != "nop"),
                0 => 1,
                _ => 0,
            };
            if best.as_ref().is_none_or(|(old, _)| score > *old) {
                best = Some((score, instruction));
            }
        }
    }
    best.map(|(_, instruction)| instruction)
}
