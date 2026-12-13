//! Operand matching and emission driven by the shared generated ISA forms.
use super::*;
use keel_asm_ir::x86::{
    CoreOpcode, Repeat,
    isa::{ImplicitRegister, IsaForm, IsaOperand, OperandEncoding, OperandKind, OperandSizeRule},
};
use smallvec::SmallVec;

const JCC_ISA_NAMES: [&str; 16] = [
    "jo", "jno", "jb", "jnb", "jz", "jnz", "jbe", "jnbe", "js", "jns", "jp", "jnp", "jl", "jnl",
    "jle", "jnle",
];
const SETCC_ISA_NAMES: [&str; 16] = [
    "seto", "setno", "setb", "setnb", "setz", "setnz", "setbe", "setnbe", "sets", "setns", "setp",
    "setnp", "setl", "setnl", "setle", "setnle",
];
const CMOVCC_ISA_NAMES: [&str; 16] = [
    "cmovo", "cmovno", "cmovb", "cmovnb", "cmovz", "cmovnz", "cmovbe", "cmovnbe", "cmovs",
    "cmovns", "cmovp", "cmovnp", "cmovl", "cmovnl", "cmovle", "cmovnle",
];

struct Dialect {
    name: &'static str,
    /// `movabs`: a 64-bit immediate or absolute address form.
    movabs: bool,
    byte: Option<u8>,
    direction: Option<usize>,
    size: Option<u16>,
    control: Option<u8>,
    wait: bool,
    address32: bool,
    repeat: u8,
    segment: Option<u8>,
    group: Option<u8>,
    /// Whether the instruction needs APX (REX2) whatever the form.
    apx: bool,
    /// Whether the instruction selects a VEX form.
    vex: bool,
}

fn dialect(i: &Instruction) -> Dialect {
    let raw = match i.opcode {
        Jcc(c) => JCC_ISA_NAMES.get(usize::from(c)).copied().unwrap_or(""),
        Setcc(c) => SETCC_ISA_NAMES.get(usize::from(c)).copied().unwrap_or(""),
        Cmovcc(c) => CMOVCC_ISA_NAMES.get(usize::from(c)).copied().unwrap_or(""),
        op => op.mnemonic_parts().0,
    };
    let mut d = Dialect {
        name: raw,
        movabs: false,
        byte: None,
        direction: None,
        size: None,
        control: None,
        wait: false,
        address32: false,
        repeat: 0,
        segment: None,
        group: None,
        apx: false,
        vex: false,
    };
    if let Core(op) = i.opcode {
        match op {
            CoreOpcode::String {
                repeat,
                address32,
                segment,
                ..
            } => {
                d.address32 = address32;
                d.segment = segment;
                d.repeat = match repeat {
                    Repeat::None => 0,
                    Repeat::Rep => 0xf3,
                    Repeat::Repne => 0xf2,
                };
            }
            CoreOpcode::Loop { address32, .. } => d.address32 = address32,
            CoreOpcode::Xlat { address32, segment } => {
                d.address32 = address32;
                d.segment = segment;
            }
            CoreOpcode::Enter { operand16 } => d.size = Some(if operand16 { 16 } else { 64 }),
            CoreOpcode::RetFar { width } => {
                d.name = "ret";
                d.size = Some(width);
            }
            CoreOpcode::CallFar | CoreOpcode::JmpFar => {
                if let Some(M(m)) = i.operands.first() {
                    d.size = Some(match m.width {
                        32 => 16,
                        48 => 32,
                        80 => 64,
                        _ => 0,
                    });
                }
            }
            CoreOpcode::Pushw | CoreOpcode::Popw => {
                d.name = &raw[..raw.len() - 1];
                d.size = Some(16);
            }
            CoreOpcode::Int => {
                if matches!(i.operands.as_slice(),[I(a)] if constant(a)==Some(3)) {
                    d.name = "int3";
                }
            }
            _ => {}
        }
    }
    if let Fixed(op) = i.opcode {
        let (name, size, wait) = op.source();
        d.name = name;
        d.size = size;
        d.wait = wait;
    }
    if let Some((base, suffix)) = raw.split_once('.') {
        d.name = base;
        match suffix {
            "load" => d.direction = Some(0),
            "store" => d.direction = Some(1),
            "imm" => {
                // ModRM immediate selection below preserves both byte and
                // wider exact forms without duplicating their opcode bytes.
            }
            "6e" => d.byte = Some(0x6e),
            "7e" => d.byte = Some(0x7e),
            "d6" => d.byte = Some(0xd6),
            "7f" => d.byte = Some(0x7f),
            "s" => {
                if let V2(op) = i.opcode {
                    d.byte = Some(op.spec().byte)
                }
            }
            "short" => {}
            _ => {
                if base == "nop" {
                    let (byte, group) = suffix.split_once('.').unwrap_or((suffix, "0"));
                    d.byte = u8::from_str_radix(byte, 16).ok();
                    d.group = group.parse().ok();
                }
            }
        }
    }
    if raw == "movabs" || raw == "movabs32" {
        d.name = "mov";
        d.movabs = true;
        d.address32 = raw == "movabs32";
    }
    if matches!(i.opcode, Movq6e | Movq7e) {
        d.direction = Some(if i.opcode == Movq6e { 0 } else { 1 });
    }
    if matches!(
        i.opcode,
        Push | Pop | Core(CoreOpcode::PushRm | CoreOpcode::PopRm)
    ) {
        d.size = Some(
            if i.operands
                .iter()
                .any(|o| width(o) == 16 && !matches!(o,R(r) if r.class==RegisterClass::Segment))
            {
                16
            } else {
                64
            },
        );
    }
    if raw.ends_with("64") && (raw.starts_with("pcmp") || raw.starts_with("vpcmp")) {
        d.name = &raw[..raw.len() - 2];
        d.size = Some(64);
    }
    match raw {
        "fstcw" => {
            d.name = "fnstcw";
            d.wait = true;
        }
        "fstsw" => {
            d.name = "fnstsw";
            d.wait = true;
        }
        "fstenv" => {
            d.name = "fnstenv";
            d.wait = true;
        }
        "fsave" => {
            d.name = "fnsave";
            d.wait = true;
        }
        _ => {}
    }
    if let Some((predicate, shape)) = raw
        .strip_prefix("cmp")
        .and_then(|name| name.split_at_checked(name.len().checked_sub(2)?))
        && let Some(canonical) = match shape {
            "ps" => Some("cmpps"),
            "pd" => Some("cmppd"),
            "ss" => Some("cmpss"),
            "sd" => Some("cmpsd"),
            _ => None,
        }
        && let Some(control) = ["eq", "lt", "le", "unord", "neq", "nlt", "nle", "ord"]
            .iter()
            .position(|&name| name == predicate)
    {
        d.name = canonical;
        d.control = Some(control as u8);
    }
    d.name = match d.name {
        "callf" => "call",
        "jmpf" => "jmp",
        "xlatb" => "xlat",
        "sal" => "shl",
        other => other,
    };
    d.apx = i.required_features().apx_f;
    d.vex = i.opcode.required_features().amx_tile
        || d.name.starts_with('v') && !matches!(d.name, "verr" | "verw")
        || matches!(
            i.opcode,
            Andn | Bextr
                | Blsi
                | Blsmsk
                | Blsr
                | Shlx
                | Shrx
                | Sarx
                | Rorx
                | Bzhi
                | Pext
                | Pdep
                | Mulx
        );
    d
}

fn register_matches(spec: IsaOperand, r: Register, size: u16, address: u16) -> bool {
    if let Some(bits) = spec.gpr_width(size, address) {
        return r.class == RegisterClass::Gpr && r.width == bits;
    }
    match spec.kind {
        OperandKind::ImplicitReg => spec.register.matches(r, size, address),
        kind => kind.register_class() == Some(r.class),
    }
}
fn matches_operand(spec: IsaOperand, o: &Operand, size: u16, address: u16) -> bool {
    match o {
        R(r) => register_matches(spec, *r, size, address),
        M(m) => {
            if !matches!(
                spec.kind,
                OperandKind::Mem
                    | OperandKind::MemVsibX
                    | OperandKind::MemVsibY
                    | OperandKind::Agen
                    | OperandKind::AgenNoRel
                    | OperandKind::Moffs
            ) {
                return false;
            }
            if spec.kind == OperandKind::Moffs && (m.base.is_some() || m.index.is_some()) {
                return false;
            }
            if spec.kind == OperandKind::AgenNoRel
                && m.base.is_some_and(|r| r.class == RegisterClass::Rip)
            {
                return false;
            }
            if let Some(class) = spec.vsib_index_class()
                && !m.index.is_some_and(|r| r.class == class)
            {
                return false;
            }
            m.width == 0
                || spec.bytes(size) == 0
                || m.width == spec.bytes(size) * 8
                || matches!(spec.kind, OperandKind::Agen | OperandKind::AgenNoRel)
        }
        I(a) => {
            if spec.kind == OperandKind::ImplicitImm1 {
                return constant(a) == Some(1);
            }
            if spec.kind == OperandKind::Rel {
                return true;
            }
            if !matches!(spec.kind, OperandKind::Imm | OperandKind::Abs) {
                return false;
            }
            let bytes = spec.bytes(size);
            if bytes == 0 {
                return false;
            }
            let signed = spec.encoding.is_signed_imm() && bytes * 8 < size;
            match constant(a) {
                None => bytes >= 4,
                Some(n) => {
                    let n = if signed { signed_word(n, size) } else { n };
                    full_byte_pattern(n, bytes, size)
                        || (n >= -(1i128 << (bytes * 8 - 1))
                            && n < (1i128 << (bytes * 8 - u16::from(signed))))
                }
            }
        }
    }
}

// A full-width byte immediate is an eight-bit pattern. GNU accepts negative
// spellings down to -256; sign-extending immediates of wider operations keep
// their strict signed range instead.
fn full_byte_pattern(n: i128, bytes: u16, size: u16) -> bool {
    bytes == 1 && size == 8 && (-256..=255).contains(&n)
}

/// Whether source may name the XMM0 operand that this instruction implies.
fn implicit_xmm0(name: &str) -> bool {
    matches!(name, "blendvps" | "blendvpd" | "pblendvb" | "sha256rnds2")
}

/// Reject forms that cannot consume the operands in order. Instructions
/// with implicit operands can skip some form fields. For a register encoded
/// in the opcode, only one of the eight register numbers is possible.
fn may_match(form: &IsaForm, mut operands: &[Operand]) -> bool {
    for spec in form.operands {
        let Some((op, rest)) = operands.split_first() else {
            return true;
        };
        let matches = match spec.kind {
            OperandKind::Mem
            | OperandKind::MemVsibX
            | OperandKind::MemVsibY
            | OperandKind::Agen
            | OperandKind::AgenNoRel
            | OperandKind::Moffs => matches!(op, M(_)),
            OperandKind::Imm | OperandKind::Abs | OperandKind::Rel | OperandKind::ImplicitImm1 => {
                matches!(op, I(_))
            }
            _ => {
                matches!(op, R(r) if spec.encoding != OperandEncoding::Opcode || r.number & 7 == form.byte & 7)
            }
        };
        if matches {
            operands = rest;
        }
    }
    operands.is_empty()
}

struct NameFlags {
    is_env_mem: bool,
    is_call_jmp_ret: bool,
    zero_extend: bool,
    address_only: bool,
    is_lar_lsl: bool,
    is_mov: bool,
    is_x87_implicit_st1: bool,
    is_implicit_xmm0: bool,
}

impl NameFlags {
    fn from_name(name: &str) -> Self {
        Self {
            is_env_mem: matches!(name, "fnstenv" | "fldenv" | "fnsave" | "frstor"),
            is_call_jmp_ret: matches!(name, "call" | "jmp" | "ret"),
            zero_extend: matches!(
                name,
                "pmovmskb" | "movmskps" | "movmskpd" | "pextrw" | "pinsrw"
            ),
            address_only: matches!(name, "clflush" | "invlpg") || name.starts_with("prefetch"),
            is_lar_lsl: matches!(name, "lar" | "lsl"),
            is_mov: name == "mov",
            is_x87_implicit_st1: matches!(
                name,
                "fxch"
                    | "fucomi"
                    | "fucomip"
                    | "fcom"
                    | "fcomp"
                    | "fucom"
                    | "fucomp"
                    | "faddp"
                    | "fmulp"
                    | "fsubp"
                    | "fsubrp"
                    | "fdivp"
                    | "fdivrp"
            ),
            is_implicit_xmm0: implicit_xmm0(name),
        }
    }
}

struct Choice<'a> {
    form: &'static IsaForm,
    size: u16,
    p66: bool,
    w: bool,
    operands: SmallVec<[Option<&'a Operand>; 4]>,
}

struct FormContext {
    short: bool,
    size: u16,
    p66: bool,
    w: bool,
    address: u16,
}

fn match_form<'a>(
    form: &'static IsaForm,
    i: &'a Instruction,
    d: &Dialect,
    name: &str,
    flags: &NameFlags,
    context: FormContext,
) -> Option<Choice<'a>> {
    let FormContext {
        short,
        size,
        p66,
        w,
        address,
    } = context;
    let rex2 = form.rex2 == 1 || d.apx;
    if rex2 && (form.rex2 == -1 || form.vex || form.map > 1) {
        return None;
    }
    if !form.allows_size(size)
        || form.addresses & if address == 32 { 2 } else { 4 } == 0
        || d.size.is_some_and(|n| n != size)
        || (form.w >= 0 && (form.w == 1) != w)
        || (i.lock && !form.lock)
        || d.byte.is_some_and(|b| b != form.byte)
    {
        return None;
    }
    if p66 && w && form.prefix != 0x66 {
        return None;
    }
    if w && form.w < 0
        && matches!(
            form.osz,
            OperandSizeRule::Default64 | OperandSizeRule::Force64
        )
    {
        return None;
    }
    if d.group.is_some_and(|g| form.reg_mask != 1 << g) {
        return None;
    }
    if matches!(i.opcode, Nop)
        && !i.operands.is_empty()
        && (form.byte != 0x1f || form.reg_mask != 1)
    {
        return None;
    }
    if matches!(i.opcode, Xchg) && form.mod_mask == 0 {
        return None;
    }
    if matches!(i.opcode, Core(CoreOpcode::XchgAcc)) && form.mod_mask != 0 {
        return None;
    }
    if matches!(i.opcode, Core(CoreOpcode::Ud0 | CoreOpcode::Ud1)) && i.operands.len() != 2 {
        return None;
    }
    if form.vex != d.vex {
        return None;
    }
    if flags.is_env_mem {
        let wanted = if matches!(i.operands.first(),Some(M(m)) if m.width==16) {
            16
        } else {
            32
        };
        if size != wanted {
            return None;
        }
    }
    if form.prefix > 0 && d.repeat != 0 && form.prefix != d.repeat as i16 {
        return None;
    }
    if d.repeat == 0 && form.prefix > 0 && matches!(i.opcode, Core(CoreOpcode::String { .. })) {
        return None;
    }
    if d.repeat != 0
        && form.prefix <= 0
        && !(if d.repeat == 0xf3 {
            form.rep
        } else {
            form.repne
        })
    {
        return None;
    }
    let far = matches!(
        i.opcode,
        Core(CoreOpcode::CallFar | CoreOpcode::JmpFar | CoreOpcode::RetFar { .. })
    );
    if flags.is_call_jmp_ret && form.far != far {
        return None;
    }
    let rel = form.operands.iter().find(|o| o.kind == OperandKind::Rel);
    if let Some(spec) = rel {
        let required = if matches!(i.opcode, Jmp | Jcc(_)) {
            if short { 1 } else { 4 }
        } else if matches!(i.opcode, Call) {
            4
        } else {
            1
        };
        if spec.bytes(size) != required {
            return None;
        }
    }
    if d.movabs {
        if i.operands.iter().any(|o| matches!(o, M(_))) {
            if !form.operands.iter().any(|s| s.kind == OperandKind::Moffs) {
                return None;
            }
        } else if form
            .operands
            .iter()
            .find(|s| s.kind == OperandKind::Imm)
            .is_none_or(|s| s.bytes(size) != 8)
        {
            return None;
        }
    } else if form.operands.iter().any(|s| s.kind == OperandKind::Moffs) {
        return None;
    }
    if let Some(direction) = d.direction
        && form
            .operands
            .get(direction)
            .is_none_or(|s| s.encoding != OperandEncoding::ModrmReg)
    {
        return None;
    }
    if matches!(i.opcode, Core(CoreOpcode::PushRm | CoreOpcode::PopRm)) && form.mod_mask == 0 {
        return None;
    }
    if matches!(i.opcode, Core(CoreOpcode::MovImm)) && form.mod_mask == 0 {
        return None;
    }
    if matches!(i.opcode, Movq6e | Movq7e) && !w {
        return None;
    }
    if matches!(i.opcode, Core(CoreOpcode::RclImm | CoreOpcode::RcrImm))
        && !form.operands.iter().any(|o| o.kind == OperandKind::Imm)
    {
        return None;
    }
    if matches!(i.opcode, Core(CoreOpcode::Int)) && name == "int3" {
        return Some(Choice {
            form,
            size,
            p66,
            w,
            operands: SmallVec::new(),
        });
    }
    let mut operands = SmallVec::new();
    let mut used = 0;
    for (index, spec) in form.operands.iter().enumerate() {
        if matches!(i.opcode, Imul)
            && i.operands.len() == 2
            && matches!(&i.operands[1], I(_))
            && form.operands.len() == 3
            && index == 1
            && spec.encoding == OperandEncoding::ModrmRm
        {
            operands.push(Some(&i.operands[0]));
            continue;
        }
        if matches!(i.operands.get(used),Some(M(m)) if m.width==0)
            && spec.widths.windows(2).any(|w| w[0] != w[1])
            && !i.operands.iter().any(gpr)
            && !matches!(
                i.opcode,
                Push | Pop
                    | Call
                    | Jmp
                    | Core(
                        CoreOpcode::PushRm
                            | CoreOpcode::PopRm
                            | CoreOpcode::Pushw
                            | CoreOpcode::Popw
                    )
            )
        {
            return None;
        }
        if matches!(i.operands.get(used),Some(M(m)) if m.width==0)
            && spec.kind == OperandKind::Mem
            && matches!(
                i.opcode,
                Mov | Add
                    | Or
                    | Adc
                    | Sbb
                    | And
                    | Sub
                    | Xor
                    | Cmp
                    | Test
                    | Neg
                    | Not
                    | Mul
                    | Imul
                    | Div
                    | Idiv
                    | Inc
                    | Dec
                    | Shl
                    | Shr
                    | Sar
                    | Rol
                    | Ror
                    | Core(
                        CoreOpcode::Rcl | CoreOpcode::Rcr | CoreOpcode::RclImm | CoreOpcode::RcrImm
                    )
            )
            && !i.operands.iter().any(gpr)
        {
            return None;
        }
        let compatible = flags.zero_extend
            && matches!(spec.kind, OperandKind::Gpr32 | OperandKind::Gpr32_32_64)
            && matches!(i.operands.get(used),Some(R(r)) if r.class==RegisterClass::Gpr&&r.width==64);
        let compatible = compatible
            || flags.address_only
                && spec.kind == OperandKind::Mem
                && matches!(i.operands.get(used),Some(M(m)) if matches!(m.width,0|8));
        let compatible = compatible
            || flags.is_env_mem
                && spec.kind == OperandKind::Mem
                && matches!(i.operands.get(used),Some(M(m)) if matches!(m.width,0|16|32));
        // Pinned Zydis/XED describe the decoded register view (GPRv for
        // LAR, GPRz for LSL). GNU/Clang also accept a 16-bit selector
        // spelling; only the destination selects the encoded operand size.
        let compatible = compatible
            || flags.is_lar_lsl
                && index == 1
                && spec.encoding == OperandEncoding::ModrmRm
                && matches!(
                    spec.kind,
                    OperandKind::Gpr16_32_64 | OperandKind::Gpr16_32_32
                )
                && matches!(i.operands.get(used),Some(R(r)) if r.class==RegisterClass::Gpr && (r.width==16 || r.width==size));
        let compatible = compatible
            || flags.is_mov
                && form.byte == 0x8e
                && spec.kind == OperandKind::Gpr16
                && matches!(i.operands.get(used),Some(R(r)) if r.class==RegisterClass::Gpr && r.width==32);
        let skip_st0 = spec.kind == OperandKind::ImplicitReg
            && spec.register == ImplicitRegister::St0
            && i.operands.len() < form.operands.len();
        if !skip_st0
            && used < i.operands.len()
            && (compatible || matches_operand(*spec, &i.operands[used], size, address))
        {
            if spec.encoding == OperandEncoding::Opcode
                && !matches!(&i.operands[used],R(r) if r.number&7==form.byte&7)
            {
                return None;
            }
            operands.push(Some(&i.operands[used]));
            used += 1;
        } else if (spec.kind == OperandKind::ImplicitReg
            && spec.register == ImplicitRegister::St0
            && form.extension == "X87")
            || (spec.encoding == OperandEncoding::ModrmReg
                && form.reg_mask.count_ones() == 1
                && used == i.operands.len())
            || (spec.kind == OperandKind::ImplicitImm1 && used == i.operands.len())
            || (spec.kind == OperandKind::Imm
                && d.control.is_some()
                && index + 1 == form.operands.len())
            || (spec.kind == OperandKind::Fpr && i.operands.is_empty() && flags.is_x87_implicit_st1)
        {
            operands.push(None);
        } else {
            return None;
        }
    }
    if flags.is_implicit_xmm0 {
        if used + 1 == i.operands.len()
            && matches!(i.operands.last(),Some(R(r)) if r.class==RegisterClass::Xmm&&r.number==0)
        {
            used += 1;
        } else if used != i.operands.len() {
            return None;
        }
    }
    if used != i.operands.len() {
        return None;
    }
    if form.rm_mask == 1 << 4
        && form.isa.starts_with("AMX_")
        && i.operands
            .iter()
            .any(|o| matches!(o, M(m) if m.base.is_some_and(|r| r.class == RegisterClass::Rip)))
    {
        return None;
    }
    if form.gather {
        let registers: SmallVec<[u8; 3]> = i
            .operands
            .iter()
            .filter_map(|o| match o {
                R(r) => Some(r.number),
                M(m) => m.index.map(|r| r.number),
                _ => None,
            })
            .collect();
        if registers
            .iter()
            .enumerate()
            .any(|(n, r)| registers[n + 1..].contains(r))
        {
            return None;
        }
    }
    Some(Choice {
        form,
        size,
        p66,
        w,
        operands,
    })
}

fn emit<'a>(
    choice: &Choice<'a>,
    i: &'a Instruction,
    d: &Dialect,
    address: u16,
) -> Result<Encoding<'a>, String> {
    let f = choice.form;
    let mut e = Encoding::default();
    if d.wait {
        e.bytes.push(0x9b);
    }
    if i.lock {
        e.bytes.push(0xf0);
    }
    let segment = d.segment.or_else(|| {
        f.operands.iter().zip(&choice.operands).find_map(|(s, o)| {
            if s.kind == OperandKind::Moffs
                && let Some(M(m)) = o
            {
                return m.segment;
            }
            None
        })
    });
    if let Some(segment) = segment {
        e.bytes.push(segment);
    }
    let mut field = f.reg_mask.trailing_zeros() as u8;
    let mut rm = None;
    let mut rm_number = f.rm_mask.trailing_zeros() as u8;
    let mut opcode_reg = 0;
    let mut source = None;
    let mut field_byte = None;
    for (spec, op) in f.operands.iter().zip(&choice.operands) {
        let r = match op {
            Some(R(r)) => Some(*r),
            _ => None,
        };
        let number = r.map_or(if spec.kind == OperandKind::Fpr { 1 } else { 0 }, |r| {
            r.number
        });
        match spec.encoding {
            OperandEncoding::ModrmReg => {
                field = number;
                field_byte = r;
            }
            OperandEncoding::ModrmRm => {
                rm = *op;
                rm_number = number;
            }
            OperandEncoding::Opcode => opcode_reg = number,
            OperandEncoding::NdsNdd => source = Some(number),
            _ => {}
        }
    }
    let mut prefix = if f.prefix > 0 { f.prefix as u8 } else { 0 };
    if d.repeat != 0 {
        prefix = d.repeat;
    }
    let (mut code, n) = f.opcode();
    code[n - 1] |= opcode_reg & 7;
    if f.vex {
        if d.address32 && !f.isa.starts_with("AMX_") {
            return Err("32-bit addresses are not supported on VEX forms".into());
        }
        e.vex(
            VexPrefix {
                map: f.map,
                pp: mandatory_prefix_bits(i16::from(prefix)),
                field,
                source,
                vector256: f.vector == 256,
                wide: choice.w,
                force_sib: f.rm_mask == 1 << 4,
            },
            f.byte,
            rm,
            address == 32,
        )?;
    } else {
        let legacy = LegacyPrefix {
            mandatory: prefix,
            operand16: choice.p66 && (rm.is_none() || !choice.w),
            wide: choice.w,
            rex2: f.rex2 == 1 || d.apx,
        };
        if let Some(rm) = rm {
            e.rm(legacy, &code[..n], field, rm, field_byte)?;
        } else {
            if address == 32 {
                e.bytes.push(0x67);
            }
            let force = choice
                .operands
                .iter()
                .any(|o| matches!(o, Some(R(r)) if needs_rex(*r)));
            e.legacy_opcode(legacy, &code[..n], [0, 0, opcode_reg >> 3], force, false)?;
        }
    }
    if rm.is_none() && f.mod_mask != 0 {
        e.bytes.push(0xc0 | (field << 3) | rm_number);
    }
    for (spec, op) in f.operands.iter().zip(&choice.operands) {
        if spec.kind == OperandKind::Rel {
            let Some(I(a)) = op else {
                return Err("branch requires target".into());
            };
            e.branch(a, spec.bytes(choice.size) as u8)?;
        } else if matches!(spec.kind, OperandKind::Imm | OperandKind::Abs) {
            if let Some(I(a)) = op {
                let bytes = spec.bytes(choice.size);
                let signed = spec.encoding.is_signed_imm() && bytes * 8 < choice.size;
                match constant(a) {
                    Some(n) if full_byte_pattern(n, bytes, choice.size) => {
                        e.operand_constant(a, n, 1);
                    }
                    Some(n) if signed => {
                        e.operand_constant(a, signed_word(n, choice.size), bytes as u8);
                    }
                    _ => e.imm(a, bytes as u8, signed)?,
                }
            } else {
                e.number(
                    d.control.unwrap_or(0) as i128,
                    spec.bytes(choice.size) as u8,
                );
            }
        } else if spec.encoding == OperandEncoding::Is4 {
            let Some(R(r)) = op else {
                return Err("is4 requires register".into());
            };
            e.bytes.push(r.number << 4);
        } else if spec.kind == OperandKind::Moffs {
            let Some(M(m)) = op else {
                return Err("moffs requires memory".into());
            };
            e.imm(&m.displacement, (address / 8) as u8, false)?;
        }
    }
    e.finish()?;
    // LLVM/GAS canonicalize operand size before F2/F3, and LOCK after the
    // segment/address/operand-size prefixes. Fixup offsets are unchanged.
    // Only the leading prefix bytes are searched: ModRM, displacement and
    // immediate bytes can spell the same pair.
    let prefixes = (e.bytes.iter())
        .take_while(|&&b| matches!(b, 0x9b | 0xf0 | 0xf2 | 0xf3 | 0x64..=0x67))
        .count();
    if (prefix == 0xf2 || prefix == 0xf3)
        && let Some(p) = e.bytes[..prefixes]
            .windows(2)
            .position(|p| p == [prefix, 0x66])
    {
        e.bytes.swap(p, p + 1);
    }
    if i.lock {
        let end = 1 + e.bytes[1..]
            .iter()
            .take_while(|b| matches!(b, 0x64..=0x67))
            .count();
        e.bytes[..end].rotate_left(1);
    }
    Ok(e)
}

pub(super) fn encode(i: &Instruction, short: bool) -> Result<Encoding<'_>, String> {
    let d = dialect(i);
    let unsized_operand = |o: &Operand| matches!(o, M(m) if m.width == 0);
    let unsized_memory = || i.operands.iter().any(unsized_operand);
    if matches!(i.opcode, Core(CoreOpcode::PushRm | CoreOpcode::PopRm)) && unsized_memory() {
        return Err("exact r/m stack form needs a width".into());
    }
    if d.control.is_some() && i.operands.len() != 2 {
        return Err("comparison alias requires exactly two operands".into());
    }
    if matches!(i.opcode, Core(_))
        && i.operands
            .iter()
            .any(|o| matches!(o,M(m) if m.displacement.modifier==Modifier::GotTpOff))
    {
        return Err("GOTTPOFF is not valid on core alternate forms".into());
    }
    if let Core(CoreOpcode::String { kind, segment, .. }) = i.opcode {
        use keel_asm_ir::x86::StringKind;
        if segment.is_some()
            && !matches!(
                kind,
                StringKind::Movs | StringKind::Lods | StringKind::Cmps | StringKind::Outs
            )
        {
            return Err("string form does not accept segment override".into());
        }
    }
    if d.segment.is_some_and(|s| !matches!(s, 0x64 | 0x65)) {
        return Err("invalid segment override".into());
    }
    if let Core(CoreOpcode::Loop { .. }) = i.opcode
        && !matches!(i.operands.as_slice(),[I(a)] if a.expression.add.is_some()&&a.expression.subtract.is_none()&&a.modifier==Modifier::None)
    {
        return Err("loop requires a plain symbol target".into());
    }
    if matches!(i.opcode, Bswap) && i.operands.iter().any(|o| width(o) == 16) {
        return Err("the result of a 16-bit BSWAP is undefined".into());
    }
    let tile = |o: &Operand| matches!(o, R(r) if r.class == RegisterClass::Tile);
    if let [a, b, c] = i.operands.as_slice()
        && tile(a)
        && (a == b || a == c || b == c)
    {
        return Err("tile operands must be distinct registers".into());
    }
    if matches!(i.opcode, Mov)
        && matches!(i.operands.first(),Some(R(r)) if r.class==RegisterClass::Segment&&r.number==1)
    {
        return Err("MOV cannot load CS".into());
    }
    if matches!(i.opcode, V2(keel_asm_ir::x86::V2Opcode::Crc32)) && unsized_memory() {
        return Err("CRC32 memory operand needs a width".into());
    }
    if matches!(i.opcode, Fldcw | Fnstcw) && unsized_memory() {
        return Err("x87 control word needs explicit word width".into());
    }
    if matches!(
        i.opcode,
        V2(keel_asm_ir::x86::V2Opcode::Fisttp) | Fld | Fstp | Fild | Fistp | Fadd | Fmul | X87(_)
    ) && unsized_memory()
        && !matches!(
            d.name,
            "fnstenv" | "fldenv" | "fnsave" | "frstor" | "fnstsw" | "fnstcw" | "fbld" | "fbstp"
        )
    {
        return Err("x87 memory operand needs a width".into());
    }
    let address = if d.address32 || i.operands.iter().any(|o| matches!(o, M(m) if address32(m))) {
        32
    } else {
        64
    };
    let mut best: Option<((usize, u16, bool), Encoding<'_>)> = None;
    let has16 = d.size == Some(16) || i.operands.iter().any(|o| width(o) == 16);
    let infer = unsized_memory();
    let has64 = infer || d.size == Some(64) || i.operands.iter().any(|o| width(o) == 64);
    // The memory bytes that the forms matched so far read or write.
    let mut inferred = None;
    if i.operands.iter().any(|o|matches!(o,I(a) if constant(a).is_some_and(|n|n<0)))
        && (i.opcode.required_features().avx||i.opcode.required_features().bmi2||matches!(i.opcode,V2(_)|Core(CoreOpcode::RetFar{..}|CoreOpcode::Rcl|CoreOpcode::Rcr|CoreOpcode::RclImm|CoreOpcode::RcrImm|CoreOpcode::Enter{..}|CoreOpcode::Int|CoreOpcode::IntImm|CoreOpcode::In|CoreOpcode::Out))
            || i.operands.iter().any(|o|matches!(o,R(r) if matches!(r.class,RegisterClass::Xmm|RegisterClass::Mmx|RegisterClass::Ymm)))){return Err("control requires an unsigned immediate".into());}
    // Precompute name-dependent predicates once outside the form loop.
    let name = d.name;
    let flags = NameFlags::from_name(name);
    // `int3` matches before its operands, and an explicit implicit XMM0 has
    // no form operand, so neither can be filtered.
    let filter = !matches!(i.opcode, Core(CoreOpcode::Int)) && !flags.is_implicit_xmm0;
    for f in mnemonics::forms(i.opcode, name) {
        if filter && !may_match(f, &i.operands) {
            continue;
        }
        for p66 in [false, true] {
            for w in [false, true] {
                if p66 && !has16 && f.sizes != 1 {
                    continue;
                }
                if w && !has64 && f.w != 1 && f.sizes != 4 {
                    continue;
                }
                let size = f.operand_size(p66, w);
                let Some(mut choice) = match_form(
                    f,
                    i,
                    &d,
                    name,
                    &flags,
                    FormContext {
                        short,
                        size,
                        p66,
                        w,
                        address,
                    },
                ) else {
                    continue;
                };
                if matches!(i.opcode, Vandps | Vandpd | Vorps | Vorpd | Vxorps | Vxorpd) {
                    let src = f
                        .operands
                        .iter()
                        .position(|o| o.encoding == OperandEncoding::NdsNdd);
                    let rm = f
                        .operands
                        .iter()
                        .position(|o| o.encoding == OperandEncoding::ModrmRm);
                    if let (Some(src), Some(rm)) = (src, rm)
                        && matches!((choice.operands[src],choice.operands[rm]),(Some(R(a)),Some(R(b))) if a.number<8&&b.number>=8)
                    {
                        choice.operands.swap(src, rm);
                    }
                }
                let Ok(encoded) = emit(&choice, i, &d, address) else {
                    continue;
                };
                // A register can match forms of several memory widths, as
                // the count of `shl [rax], cl` does.
                if infer
                    && let Some((spec, _)) = f
                        .operands
                        .iter()
                        .zip(&choice.operands)
                        .find(|(_, o)| o.is_some_and(unsized_operand))
                    && *inferred.get_or_insert(spec.bytes(size)) != spec.bytes(size)
                {
                    return Err("ambiguous memory operand size; write an explicit width".into());
                }
                let immediate = f
                    .operands
                    .iter()
                    .filter(|o| o.kind == OperandKind::Imm)
                    .map(|o| o.bytes(size))
                    .sum();
                let score = (encoded.bytes.len(), immediate, w);
                if best.as_ref().is_none_or(|(old, _)| score < *old) {
                    best = Some((score, encoded));
                }
            }
        }
    }
    best.map(|(_, e)| e).ok_or_else(|| {
        use std::fmt::Write;
        let mut text = String::new();
        if write!(text, "{i}").is_err() {
            // A typed instruction with invalid fields has no spelling.
            text = format!("{:?}", i.opcode);
        }
        let text = text.replace('\t', " ");
        let hint = if unsized_memory() && !i.operands.iter().any(|o| matches!(o, R(_))) {
            "; write an explicit memory operand width"
        } else {
            ""
        };
        format!("no encoding for `{text}`{hint}")
    })
}

pub(super) fn vector_or_state(i: &Instruction) -> bool {
    let d = dialect(i);
    mnemonics::forms(i.opcode, d.name).iter().any(|f| {
        f.operands.iter().any(|o| {
            matches!(
                o.kind,
                OperandKind::Xmm | OperandKind::Ymm | OperandKind::Mmx
            )
        }) || matches!(f.extension, "SSE" | "SSE2" | "FXSAVE")
            || f.isa.starts_with("AMX_")
            || f.mnemonic.starts_with("fxsave")
            || f.mnemonic.starts_with("fxrstor")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::x86::isa;

    fn check_group(instruction: &Instruction) {
        let dialect = dialect(instruction);
        let actual = mnemonics::forms(instruction.opcode, dialect.name);
        let expected = isa::forms(dialect.name);
        assert_eq!(actual.len(), expected.len(), "{:?}", instruction.opcode);
        assert_eq!(
            actual.as_ptr(),
            expected.as_ptr(),
            "{:?}",
            instruction.opcode
        );
    }

    #[test]
    fn generated_opcode_groups_match_dialect_normalization() {
        for &opcode in mnemonics::CASES {
            check_group(&Instruction {
                opcode,
                operands: Vec::new(),
                lock: false,
            });
        }
    }

    #[test]
    fn payload_and_operand_dependent_groups_use_name_lookup() {
        use keel_asm_ir::x86::{LoopKind, StringKind};
        for opcode in [
            Core(CoreOpcode::String {
                kind: StringKind::Movs,
                width: 64,
                repeat: Repeat::Rep,
                address32: false,
                segment: None,
            }),
            Core(CoreOpcode::Loop {
                kind: LoopKind::Zero,
                address32: true,
            }),
            Core(CoreOpcode::RetFar { width: 64 }),
        ] {
            check_group(&Instruction {
                opcode,
                operands: Vec::new(),
                lock: false,
            });
        }
        for (value, name) in [(3, "int3"), (128, "int")] {
            let instruction = Instruction {
                opcode: Core(CoreOpcode::Int),
                operands: vec![I(Address {
                    expression: keel_asm_ir::Expression::constant(value),
                    ..Default::default()
                })],
                lock: false,
            };
            assert_eq!(dialect(&instruction).name, name);
            check_group(&instruction);
        }
    }
}
