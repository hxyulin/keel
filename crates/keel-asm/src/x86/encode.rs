mod evex;
mod mnemonics;
mod tables;

use super::RelocKind;
use Operand::{Immediate as I, Memory as M, Register as R};
use keel_asm_ir::x86::{
    Address, Instruction, Memory, Modifier, Opcode::*, Operand, Register, RegisterClass,
};

/// A field for the operand address it borrows, which keeps its own
/// constant: `adjust` is added to it (PC-relative fields count from the
/// end of the whole instruction), so no symbol name is copied.
#[derive(Debug)]
pub(crate) struct Fixup<'a> {
    pub offset: usize,
    pub width: u8,
    pub address: &'a Address,
    pub adjust: i128,
    pub kind: RelocKind,
}
/// Bytes holding the constant of the operand address it borrows, truncated
/// to `width` bytes. Scaled EVEX displacements are not recorded.
#[derive(Debug)]
pub(crate) struct Constant<'a> {
    pub offset: u8,
    pub width: u8,
    pub address: &'a Address,
}
#[derive(Default)]
pub(crate) struct Encoding<'a> {
    // x86 instructions are at most 15 bytes: never allocate.
    pub bytes: smallvec::SmallVec<[u8; 16]>,
    // Rarely more than one symbolic operand.
    pub fixups: smallvec::SmallVec<[Fixup<'a>; 1]>,
    pub constants: smallvec::SmallVec<[Constant<'a>; 2]>,
}
fn width(o: &Operand) -> u16 {
    match o {
        R(r) => r.width,
        M(m) => m.width,
        _ => 0,
    }
}
fn gpr(o: &Operand) -> bool {
    matches!(o, R(r) if r.class == RegisterClass::Gpr)
}
fn xmm(o: &Operand) -> bool {
    matches!(o, R(r) if r.class == RegisterClass::Xmm)
}
fn constant(a: &Address) -> Option<i128> {
    if a.expression.add.is_none() && a.expression.subtract.is_none() && a.modifier == Modifier::None
    {
        Some(a.expression.constant)
    } else {
        None
    }
}
/// Interpret an unsigned spelling of a `bits`-wide bit pattern. Values outside
/// that width are left intact so range checks still reject them.
pub(crate) fn signed_word(n: i128, bits: u16) -> i128 {
    if (1i128 << (bits - 1)..1i128 << bits).contains(&n) {
        n - (1i128 << bits)
    } else {
        n
    }
}
fn address32(m: &Memory) -> bool {
    m.base.into_iter().chain(m.index).any(|r| r.width == 32)
}

fn needs_rex(r: Register) -> bool {
    r.width == 8 && r.number >= 4 && !r.high_byte
}

fn mandatory_prefix_bits(prefix: i16) -> u8 {
    match prefix {
        0x66 => 1,
        0xf3 => 2,
        0xf2 => 3,
        _ => 0,
    }
}

#[derive(Clone, Copy)]
enum ModRm<'a> {
    Register(Register),
    Memory(&'a Memory),
}

impl<'a> ModRm<'a> {
    fn from_operand(operand: &'a Operand) -> Option<Self> {
        match operand {
            R(r) => Some(Self::Register(*r)),
            M(m) => Some(Self::Memory(m)),
            _ => None,
        }
    }

    fn extensions(self) -> (u8, u8) {
        match self {
            Self::Register(r) => (r.number >> 3, 0),
            Self::Memory(m) => (
                m.base
                    .filter(|r| r.class != RegisterClass::Rip)
                    .map_or(0, |r| r.number >> 3),
                m.index.map_or(0, |r| r.number >> 3),
            ),
        }
    }

    fn address_prefix(self, out: &mut Encoding<'a>, address32: bool) {
        if let Self::Memory(m) = self
            && let Some(segment) = m.segment
        {
            out.bytes.push(segment);
        }
        if address32 {
            out.bytes.push(0x67);
        }
    }

    fn emit(
        self,
        out: &mut Encoding<'a>,
        field: u8,
        scale: u16,
        address32: bool,
        force_sib: bool,
    ) -> Result<(), String> {
        match self {
            Self::Register(r) => out.bytes.push(0xc0 | ((field & 7) << 3) | (r.number & 7)),
            Self::Memory(m) => out.memory_scaled_address(field, m, scale, address32, force_sib)?,
        }
        Ok(())
    }
}

struct LegacyPrefix {
    mandatory: u8,
    operand16: bool,
    wide: bool,
    rex2: bool,
}

impl<'a> Encoding<'a> {
    fn finish(&mut self) -> Result<(), String> {
        if self.bytes.len() > 15 {
            return Err("instruction exceeds 15 bytes".into());
        }
        for fix in &mut self.fixups {
            if fix.kind.pc_relative() {
                fix.adjust -= (self.bytes.len() - fix.offset) as i128;
            }
        }
        Ok(())
    }
    fn number(&mut self, n: i128, bytes: u8) {
        self.bytes
            .extend_from_slice(&n.to_le_bytes()[..usize::from(bytes)]);
    }
    /// [`Self::number`] for `a`'s constant, whose low bytes `n` keeps.
    fn operand_constant(&mut self, a: &'a Address, n: i128, bytes: u8) {
        self.constants.push(Constant {
            // Within one instruction.
            offset: self.bytes.len() as u8,
            width: bytes,
            address: a,
        });
        self.number(n, bytes);
    }
    fn relocation(&mut self, address: &'a Address, width: u8, kind: RelocKind) {
        self.fixups.push(Fixup {
            offset: self.bytes.len(),
            width,
            address,
            adjust: 0,
            kind,
        });
        self.number(0, width);
    }
    fn imm(&mut self, a: &'a Address, bytes: u8, signed: bool) -> Result<(), String> {
        if let Some(n) = constant(a) {
            let n = if signed { signed_word(n, 64) } else { n };
            let bits = 8 * u32::from(bytes);
            if n < -(1i128 << (bits - 1)) || n >= (1i128 << (bits - u32::from(signed))) {
                return Err(format!(
                    "immediate {n} does not fit {} bits{}",
                    bits,
                    if signed { " signed" } else { "" }
                ));
            }
            self.operand_constant(a, n, bytes);
        } else {
            let kind = match (a.modifier, bytes, signed) {
                (Modifier::None, 8, _) => RelocKind::Abs64,
                (Modifier::None, 4, false) => RelocKind::Abs32,
                (Modifier::None, 4, true) => RelocKind::Abs32S,
                (Modifier::TpOff, 4, _) => RelocKind::TpOff32,
                (Modifier::DtpOff, 8, _) => RelocKind::DtpOff64,
                (Modifier::DtpOff, 4, _) => RelocKind::DtpOff32,
                _ => return Err("unsupported immediate relocation".into()),
            };
            self.relocation(a, bytes, kind);
        }
        Ok(())
    }
    fn branch(&mut self, a: &'a Address, width: u8) -> Result<(), String> {
        if !matches!(a.modifier, Modifier::None | Modifier::Plt) {
            return Err("invalid branch relocation modifier".into());
        }
        let kind = if width == 1 {
            RelocKind::Pc8
        } else {
            // A linker may route any branch to an external symbol through
            // the PLT, which PC32 does not permit in a shared object.
            RelocKind::Plt32
        };
        self.relocation(a, width, kind);
        Ok(())
    }
    fn legacy_opcode(
        &mut self,
        prefix: LegacyPrefix,
        opcode: &[u8],
        [r, x, b]: [u8; 3],
        force_rex: bool,
        high_byte: bool,
    ) -> Result<(), String> {
        if prefix.mandatory != 0 {
            self.bytes.push(prefix.mandatory);
        }
        if prefix.operand16 && prefix.mandatory != 0x66 {
            self.bytes.push(0x66);
        }
        let rex = 0x40 | (u8::from(prefix.wide) << 3) | ((r & 1) << 2) | ((x & 1) << 1) | (b & 1);
        let mut skip = 0;
        if prefix.rex2 || rex != 0x40 || force_rex {
            if high_byte {
                return Err("high-byte register cannot be encoded with REX".into());
            }
            if prefix.rex2 {
                let map1 = opcode.len() == 2 && opcode[0] == 0x0f;
                if opcode.len() != 1 && !map1 {
                    return Err("REX2 only supports legacy opcode maps 0 and 1".into());
                }
                self.bytes.extend([
                    0xd5,
                    (u8::from(map1) << 7)
                        | ((r >> 1) << 6)
                        | ((x >> 1) << 5)
                        | ((b >> 1) << 4)
                        | (rex & 15),
                ]);
                skip = usize::from(map1);
            } else {
                self.bytes.push(rex);
            }
        }
        self.bytes.extend_from_slice(&opcode[skip..]);
        Ok(())
    }

    fn rm(
        &mut self,
        prefix: LegacyPrefix,
        opcode: &[u8],
        field: u8,
        operand: &'a Operand,
        field_byte: Option<Register>,
    ) -> Result<(), String> {
        let rm = ModRm::from_operand(operand)
            .filter(|rm| !matches!(rm, ModRm::Register(r) if r.class == RegisterClass::Rip))
            .ok_or("expected register or memory")?;
        let address32 = matches!(rm, ModRm::Memory(m) if address32(m));
        rm.address_prefix(self, address32);
        let (b, x) = rm.extensions();
        let mut registers = field_byte.into_iter().chain(match rm {
            ModRm::Register(r) => Some(r),
            ModRm::Memory(_) => None,
        });
        self.legacy_opcode(
            prefix,
            opcode,
            [field >> 3, x, b],
            registers.clone().any(needs_rex),
            registers.any(|r| r.high_byte),
        )?;
        rm.emit(self, field, 1, address32, false)
    }

    fn memory_scaled_address(
        &mut self,
        field: u8,
        m: &'a Memory,
        scale: u16,
        force_address32: bool,
        force_sib: bool,
    ) -> Result<(), String> {
        let address32 = force_address32 || address32(m);
        let a = &m.displacement;
        let symbolic = a.expression.add.is_some()
            || a.expression.subtract.is_some()
            || a.modifier != Modifier::None;
        let raw_displacement = a.expression.constant;
        // Address arithmetic wraps at 32 bits. Canonicalize its signed view
        // before choosing disp8, while preserving symbolic relocation addends.
        let d = if address32 && !symbolic && (0..=u32::MAX as i128).contains(&raw_displacement) {
            raw_displacement as u32 as i32 as i128
        } else {
            raw_displacement
        };
        if m.base.is_some_and(|r| r.class == RegisterClass::Rip) {
            if a.expression.subtract.is_some() {
                return Err("symbol differences in RIP-relative operands are unsupported".into());
            }
            self.bytes.push(((field & 7) << 3) | 5);
            if symbolic {
                let kind = match a.modifier {
                    Modifier::None => RelocKind::Pc32,
                    Modifier::GotPcRel => RelocKind::GotPcRel,
                    Modifier::GotTpOff => RelocKind::GotTpOff,
                    Modifier::TlsGd => RelocKind::TlsGd,
                    Modifier::TlsLd => RelocKind::TlsLd,
                    Modifier::TlsDesc => RelocKind::TlsDesc,
                    _ => return Err("invalid RIP-relative modifier".into()),
                };
                self.relocation(a, 4, kind);
            } else {
                // Numeric IP-relative displacements use the selected address size.
                self.imm(a, 4, !address32)?;
            }
            return Ok(());
        }
        let base = m.base.map(|r| r.number & 7);
        let mode = if base.is_none() || (!symbolic && d == 0 && base != Some(5)) {
            0
        } else if !symbolic
            && d % i128::from(scale) == 0
            && (-128..128).contains(&(d / i128::from(scale)))
        {
            1
        } else {
            2
        };
        let sib = force_sib || m.index.is_some() || base == Some(4) || base.is_none();
        self.bytes
            .push((mode << 6) | ((field & 7) << 3) | if sib { 4 } else { base.unwrap() });
        if sib {
            self.bytes.push(
                (m.scale.trailing_zeros() as u8) << 6
                    | (m.index.map_or(4, |r| r.number & 7) << 3)
                    | base.unwrap_or(5),
            );
        }
        if mode == 1 && scale == 1 {
            self.operand_constant(a, d, 1)
        } else if mode == 1 {
            self.number(d / i128::from(scale), 1)
        } else if mode == 2 || base.is_none() {
            self.imm(a, 4, !address32)?
        }
        Ok(())
    }
}

struct VexPrefix {
    map: u8,
    pp: u8,
    field: u8,
    source: Option<u8>,
    vector256: bool,
    wide: bool,
    force_sib: bool,
}

impl<'a> Encoding<'a> {
    fn vex(
        &mut self,
        prefix: VexPrefix,
        byte: u8,
        operand: Option<&'a Operand>,
        address32: bool,
    ) -> Result<(), String> {
        let VexPrefix {
            map,
            pp,
            field,
            source,
            vector256: l,
            wide: w,
            force_sib,
        } = prefix;
        let rm = operand
            .map(|o| ModRm::from_operand(o).ok_or("expected XMM register or memory"))
            .transpose()?;
        let (b, x) = rm.map_or((0, 0), ModRm::extensions);
        if let Some(rm) = rm {
            rm.address_prefix(self, address32);
        }
        // An absent source leaves all four encoded vvvv bits set.
        let v = source.map_or(0x78, |r| (!r & 15) << 3) | (u8::from(l) << 2) | (u8::from(w) << 7);
        let r = if rm.is_some() {
            ((!field >> 3) & 1) << 7
        } else {
            0x80
        };
        if map == 1 && b == 0 && x == 0 && !w {
            self.bytes.extend([0xc5, r | v | pp]);
        } else {
            self.bytes
                .extend([0xc4, r | ((!x & 1) << 6) | ((!b & 1) << 5) | map, v | pp]);
        }
        self.bytes.push(byte);
        if let Some(rm) = rm {
            rm.emit(self, field, 1, address32, force_sib)?;
        }
        Ok(())
    }
}

pub(crate) fn encode(i: &Instruction, short: bool) -> Result<Encoding<'_>, String> {
    if matches!(i.opcode, Evex(_)) {
        return evex::encode(i);
    }
    validate(i)?;
    tables::encode(i, short)
}
fn validate(i: &Instruction) -> Result<(), String> {
    fn register(r: Register) -> bool {
        // Only legacy REX2 forms can extend GPRs; form matching rejects
        // unsupported VEX/EVEX encodings after this structural check.
        (r.class == RegisterClass::Gpr || r.number < 16) && r.is_valid()
    }
    let vsib = if keel_asm_ir::x86::isa::v3_has_vsib(i.opcode) {
        keel_asm_ir::x86::isa::v3_forms(i.opcode)
            .iter()
            .find(|f| f.matches(i))
            .map_or(0, |f| f.vsib)
    } else {
        0
    };
    for o in &i.operands {
        match o {
            R(r) if !register(*r) || r.class == RegisterClass::Rip => {
                return Err("invalid operand register".into());
            }
            M(m) => {
                // GOTTPOFF is an instruction-sensitive TLS relaxation, not a
                // generic SIMD load/store relocation. GNU rejects these forms.
                if m.displacement.modifier == Modifier::GotTpOff
                    && (tables::vector_or_state(i)
                        || i.operands
                            .iter()
                            .any(|o| xmm(o) || matches!(o, R(r) if matches!(r.class, RegisterClass::Mmx | RegisterClass::Ymm)))
                        || matches!(i.opcode, Ldmxcsr | Stmxcsr | V3(_)))
                {
                    return Err("GOTTPOFF is not supported on SIMD/state or v3 operands".into());
                }
                if !(matches!(m.width, 0 | 8 | 16 | 32 | 64 | 128 | 256)
                    || m.width == 512 && i.opcode.required_features().amx_tile
                    || matches!(i.opcode, Fld | Fstp) && m.width == 80
                    || matches!(
                        i.opcode,
                        Core(
                            keel_asm_ir::x86::CoreOpcode::Lfs
                                | keel_asm_ir::x86::CoreOpcode::Lgs
                                | keel_asm_ir::x86::CoreOpcode::Lss
                        )
                    ) && matches!(m.width, 48 | 80)
                    || matches!(
                        i.opcode,
                        Core(
                            keel_asm_ir::x86::CoreOpcode::Sgdt
                                | keel_asm_ir::x86::CoreOpcode::Sidt
                                | keel_asm_ir::x86::CoreOpcode::Lgdt
                                | keel_asm_ir::x86::CoreOpcode::Lidt
                        )
                    ) && m.width == 80
                    || matches!(
                        i.opcode,
                        Core(
                            keel_asm_ir::x86::CoreOpcode::CallFar
                                | keel_asm_ir::x86::CoreOpcode::JmpFar
                        )
                    ) && matches!(m.width, 48 | 80)
                    || matches!(
                        i.opcode,
                        X87(keel_asm_ir::x86::X87Opcode::Fbld | keel_asm_ir::x86::X87Opcode::Fbstp)
                    ) && m.width == 80)
                    || !matches!(m.scale, 1 | 2 | 4 | 8)
                    || m.segment.is_some_and(|s| !matches!(s, 0x64 | 0x65))
                {
                    return Err("invalid memory width/scale/segment".into());
                }
                let address32 = address32(m);
                let features = i.opcode.required_features();
                // VEX/VSIB encoders have their own prefix paths. Keep their
                // existing address-size contract until those paths support 67.
                if address32 && m.displacement.modifier == Modifier::GotTpOff {
                    return Err("GOTTPOFF relaxation requires a 64-bit address".into());
                }
                if address32
                    && (features.avx || features.bmi1 || features.bmi2 || matches!(i.opcode, V3(_)))
                {
                    return Err("32-bit addresses are not supported on VEX/v3 forms".into());
                }
                if m.mixed_address_widths() {
                    return Err("mixed address register widths".into());
                }
                for (is_index, r) in [(false, m.base), (true, m.index)]
                    .into_iter()
                    .filter_map(|(index, r)| r.map(|r| (index, r)))
                {
                    if is_index
                        && vsib != 0
                        && register(r)
                        && r.width == vsib
                        && matches!(r.class, RegisterClass::Xmm | RegisterClass::Ymm)
                    {
                        continue;
                    }
                    if !register(r)
                        || !matches!(r.width, 32 | 64)
                        || !matches!(r.class, RegisterClass::Gpr | RegisterClass::Rip)
                    {
                        return Err("invalid address register".into());
                    }
                }
                if m.invalid_address_index() {
                    return Err("invalid address index".into());
                }
            }
            _ => {}
        }
    }
    Ok(())
}
