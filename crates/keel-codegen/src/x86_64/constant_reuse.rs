//! Reuse integer constants held in physical registers in straight-line code.
use keel_asm_ir::x86::{Features, Instruction, Modifier, Opcode, Operand, Register, RegisterClass};
use keel_asm_ir::{Item, Program};

use super::{asm_arg, gpr, memory, r64};

pub(super) fn shorten(program: &mut Program, features: Features) {
    let mut known = [None; 16];
    program.items.retain_mut(|item| {
        let instruction = match item {
            Item::X86Instruction(instruction) if !instruction.lock => instruction,
            Item::Text(text) if text.starts_with("\t# ") => return true,
            _ => {
                known.fill(None);
                return true;
            }
        };
        let [dst, src, ..] = instruction.operands.as_slice() else {
            known.fill(None);
            return true;
        };
        let opcode = instruction.opcode;
        let literal = match src {
            Operand::Immediate(address)
                if address.modifier == Modifier::None
                    && address.expression.add.is_none()
                    && address.expression.subtract.is_none() =>
            {
                Some(address.expression.constant as u64)
            }
            _ => None,
        };
        let written = match (opcode, dst, src) {
            (Opcode::Cmp | Opcode::Test, _, _) => None,
            (Opcode::Mov | Opcode::Movabs, Operand::Register(dst), _) if whole_gpr(*dst) => {
                let value = literal.or_else(|| match src {
                    Operand::Register(src) if whole_gpr(*src) => known[usize::from(src.number)],
                    _ => None,
                });
                Some((*dst, value.map(|value| value & mask(dst.width))))
            }
            (Opcode::Xor | Opcode::Sub, Operand::Register(dst), Operand::Register(src))
                if dst == src && whole_gpr(*dst) =>
            {
                Some((*dst, Some(0)))
            }
            (
                Opcode::Mov
                | Opcode::Movabs
                | Opcode::Movzx
                | Opcode::Movsx
                | Opcode::Movsxd
                | Opcode::Lea
                | Opcode::Add
                | Opcode::Sub
                | Opcode::Adc
                | Opcode::Sbb
                | Opcode::And
                | Opcode::Or
                | Opcode::Xor
                | Opcode::Shl
                | Opcode::Shr
                | Opcode::Sar
                | Opcode::Cmovcc(_),
                Operand::Register(dst),
                _,
            ) if dst.class == RegisterClass::Gpr => Some((*dst, None)),
            (
                Opcode::Mov
                | Opcode::Add
                | Opcode::Sub
                | Opcode::Adc
                | Opcode::Sbb
                | Opcode::And
                | Opcode::Or
                | Opcode::Xor
                | Opcode::Shl
                | Opcode::Shr
                | Opcode::Sar,
                Operand::Memory(_),
                _,
            ) => None,
            _ => {
                known.fill(None);
                return true;
            }
        };
        if let Some(literal) = literal
            && known.iter().any(Option::is_some)
        {
            let change = if matches!(opcode, Opcode::Mov | Opcode::Movabs)
                && let Some((dst, Some(value))) = written
            {
                if known[usize::from(dst.number)] == Some(value)
                    && keel_asm::x86::instruction_size_with_features(instruction, features).is_ok()
                {
                    return false;
                }
                shorter(instruction, features, constant_sources(dst, value, &known))
            } else {
                shorter(
                    instruction,
                    features,
                    register_sources(opcode, dst, literal, &known),
                )
            };
            if let Some(replacement) = change {
                *instruction = replacement;
            }
        }
        if let Some((register, value)) = written {
            // AH..BH use encoding numbers 4..7 but alias RAX..RBX.
            let number = register.number - if register.high_byte { 4 } else { 0 };
            if !matches!(number, 4 | 5) {
                known[usize::from(number)] = value;
            }
        }
        true
    });
}

fn whole_gpr(reg: Register) -> bool {
    reg.class == RegisterClass::Gpr && matches!(reg.width, 32 | 64) && !matches!(reg.number, 4 | 5)
}

fn mask(width: u16) -> u64 {
    u64::MAX >> (64 - width)
}

fn constant_sources(
    dst: Register,
    value: u64,
    known: &[Option<u64>; 16],
) -> impl Iterator<Item = (Opcode, Operand, Operand)> + '_ {
    // A 32-bit destination zero-extends to the full register. Its address
    // calculation needs only the low 32 bits of the known base.
    let width = if u32::try_from(value).is_ok() { 32 } else { 64 };
    let dst = asm_arg(gpr(dst.number, width));
    known.iter().enumerate().filter_map(move |(number, known)| {
        let delta = value.wrapping_sub((*known)?) & mask(width);
        let number = number as u8;
        let delta = if width == 32 {
            i64::from(delta as i32)
        } else {
            delta as i64
        };
        if delta == 0 {
            return Some((Opcode::Mov, dst.clone(), asm_arg(gpr(number, width))));
        }
        let delta = i8::try_from(delta).ok()?;
        Some((
            Opcode::Lea,
            dst.clone(),
            asm_arg(memory(r64(number), i128::from(delta))),
        ))
    })
}

fn register_sources<'a>(
    opcode: Opcode,
    dst: &'a Operand,
    literal: u64,
    known: &'a [Option<u64>; 16],
) -> impl Iterator<Item = (Opcode, Operand, Operand)> + 'a {
    let width = match dst {
        Operand::Register(dst) if dst.class == RegisterClass::Gpr => dst.width,
        Operand::Memory(dst) => dst.width,
        _ => 0,
    };
    let eligible = matches!(
        opcode,
        Opcode::Mov
            | Opcode::Cmp
            | Opcode::Test
            | Opcode::Add
            | Opcode::Sub
            | Opcode::Adc
            | Opcode::Sbb
            | Opcode::And
            | Opcode::Or
            | Opcode::Xor
    ) && matches!(width, 8 | 16 | 32 | 64);
    known.iter().enumerate().filter_map(move |(number, known)| {
        let value = (*known)?;
        (eligible && ((value ^ literal) & mask(width)) == 0)
            .then(|| (opcode, dst.clone(), asm_arg(gpr(number as u8, width))))
    })
}

fn shorter(
    original: &Instruction,
    features: Features,
    candidates: impl Iterator<Item = (Opcode, Operand, Operand)>,
) -> Option<Instruction> {
    let mut candidates = candidates.peekable();
    candidates.peek()?;
    let mut size = keel_asm::x86::instruction_size_with_features(original, features).ok()?;
    let mut best = None;
    for (opcode, dst, src) in candidates {
        let candidate = Instruction {
            opcode,
            operands: vec![dst, src],
            lock: false,
        };
        if let Ok(bytes) = keel_asm::x86::instruction_size_with_features(&candidate, features)
            && bytes < size
        {
            size = bytes;
            best = Some(candidate);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::x86::parse_program;

    fn check(input: &str, expected: &str) {
        let mut program = parse_program(input).unwrap();
        shorten(&mut program, Features::default());
        assert_eq!(program, parse_program(expected).unwrap());
    }

    #[test]
    fn reuses_values_and_preserves_flags_and_width() {
        check(
            "xor eax, eax\nmov rcx, 124\nmov ecx, 124\nmov r8d, 124\nmov dword ptr [rdi], 124\ncmp rbx, 124000",
            "xor eax, eax\nlea ecx, [rax + 124]\nmov r8d, ecx\nmov dword ptr [rdi], ecx\ncmp rbx, 124000",
        );
        check(
            "mov rax, -3\nmov rdx, -5\nmov ecx, -3\ncmp rbx, -3\ntest rbx, -5",
            "mov rax, -3\nlea rdx, [rax - 2]\nmov ecx, eax\ncmp rbx, rax\ntest rbx, rdx",
        );
    }

    #[test]
    fn forgets_values_at_joins_calls_and_partial_writes() {
        let input = concat!(
            "mov eax, 4000\nmov ah, 0\nmov ecx, 4000\n",
            ".Ledge:\nmov edx, 4000\ncall foo\nmov edi, 4000\n",
            "mov di, 0\nmov esi, 4000\n",
        );
        check(input, input);
    }
}
