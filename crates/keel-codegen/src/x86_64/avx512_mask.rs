//! Scalar SSA masks live in GPRs. K1 is scratch between each mask transfer and use.
use super::*;
use keel_asm_ir::x86::evex::{EvexOpcode, Rounding};

pub(super) fn k1() -> Register {
    mask(1)
}

pub(super) fn mask(number: u8) -> Register {
    Register {
        class: RegisterClass::Mask,
        number,
        high_byte: false,
        width: 64,
    }
}
pub(super) fn opcode(mnemonic: EvexMnemonic, masked: bool) -> Opcode {
    let mut op = EvexOpcode::new(mnemonic);
    if masked {
        op.options.mask = Some(1);
    }
    Opcode::Evex(op)
}

pub(super) fn rounding_from_bits(bits: i64) -> Rounding {
    match bits {
        0 => Rounding::Nearest,
        1 => Rounding::Down,
        2 => Rounding::Up,
        3 => Rounding::Zero,
        _ => unreachable!("validated rounding"),
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn avx512_stage_vector(&mut self, value: Value, scratch: u8) {
        let source = self.use_freg(value, scratch);
        if source != scratch {
            let ty = self.ty(value);
            self.emit(
                movs(ty),
                [asm_arg(simd(scratch, ty)), asm_arg(simd(source, ty))],
            );
        }
    }
    pub(super) fn avx512_stage_mask(&mut self, value: Value) {
        let source = self.use_reg(value, S0);
        // KMOVW belongs to AVX512F and covers every mask in this family.
        self.emit(op::KMOVW, [asm_arg(k1()), asm_arg(r32(source))]);
    }

    pub(super) fn avx512_mask_result(&mut self, result: Option<Value>) {
        let dest = self.def_reg(result);
        self.emit(op::KMOVW, [asm_arg(r32(dest)), asm_arg(k1())]);
        self.def_done(result, dest);
    }

    /// Stage a merge and its vector inputs before assigning the mask in K1.
    /// The argument order is merge, mask, left, and optionally right.
    pub(super) fn avx512_stage_merge(&mut self, args: &[Value], binary: bool) {
        self.avx512_stage_vector(args[0], FS0);
        self.avx512_stage_vector(args[2], FS1);
        if binary {
            self.avx512_stage_vector(args[3], FS2);
        }
    }

    /// Emit a uniform-width vector operation using the staged FS0–FS2 operands.
    pub(super) fn avx512_emit_vectors(
        &mut self,
        opcode: Opcode,
        width: u16,
        binary: bool,
        immediate: Option<i64>,
    ) {
        let v = |r| asm_arg(simd_width(r, width));
        let (d, a) = (v(FS0), v(FS1));
        match (binary, immediate) {
            (false, None) => self.emit(opcode, [d, a]),
            (false, Some(imm)) => self.emit(opcode, [d, a, asm_arg(imm)]),
            (true, None) => self.emit(opcode, [d, a, v(FS2)]),
            (true, Some(imm)) => self.emit(opcode, [d, a, v(FS2), asm_arg(imm)]),
        }
    }

    pub(super) fn avx512_move_memory(
        &mut self,
        opcode: Opcode,
        width: u16,
        address: Value,
        store: bool,
    ) {
        let base = self.use_reg(address, S1);
        let memory = asm_arg(sized(memory(r64(base), 0), width));
        let vector = asm_arg(simd_width(FS0, width));
        self.emit(
            opcode,
            if store {
                [memory, vector]
            } else {
                [vector, memory]
            },
        );
    }

    pub(super) fn avx512_stage_xmm(&mut self, value: Value, scratch: u8) {
        let source = self.use_freg(value, scratch);
        if source != scratch {
            self.emit(
                Opcode::Movups,
                [asm_arg(xmm(scratch)), asm_arg(xmm(source))],
            );
        }
    }
    pub(super) fn native_avx512_mask(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let info = id.info();
        let ty = *info
            .params
            .iter()
            .find(|ty| ty.is_vector())
            .or_else(|| info.returns.iter().find(|ty| ty.is_vector()))
            .expect("vector operand or result");
        let width = (ty.bytes().expect("vector width") * 8) as u16;
        let name = id.x86_avx512_mask_opcode().expect("masked vector opcode");
        let compare = name.mnemonic().starts_with("vcmp") || name.mnemonic().starts_with("vpcmp");
        if compare {
            self.avx512_stage_vector(args[0], FS0);
            self.avx512_stage_vector(args[1], FS1);
            let masked = args.len() != 3;
            if masked {
                self.avx512_stage_mask(args[2]);
            }
            let mut instruction = opcode(name, masked);
            if args.len() == 5 && iconst(self.func, args[4]) == Some(8) {
                let Opcode::Evex(ref mut op) = instruction else {
                    unreachable!()
                };
                op.options.rounding = Some(keel_asm_ir::x86::evex::Rounding::Sae);
            }
            let index = if masked { 3 } else { 2 };
            self.emit(
                instruction,
                [
                    asm_arg(k1()),
                    asm_arg(simd_width(FS0, width)),
                    asm_arg(simd_width(FS1, width)),
                    asm_arg(iconst(self.func, args[index]).expect("validated predicate")),
                ],
            );
            self.avx512_mask_result(result);
            return;
        }
        if args.len() == 1 {
            // The instruction zero-extends its low eight or sixteen K-source bits.
            // KMOVW preserves the live scalar input and requires no DQ permission.
            self.avx512_stage_mask(args[0]);
            self.emit(
                opcode(name, false),
                [asm_arg(simd_width(FS0, width)), asm_arg(k1())],
            );
        } else if info.params[0] == Type::Ptr {
            self.avx512_stage_vector(args[1], FS0);
            self.avx512_stage_mask(args[2]);
            let store = info.returns.is_empty();
            self.avx512_move_memory(opcode(name, true), width, args[0], store);
            if store {
                return;
            }
        } else {
            let binary = args.len() == 4;
            self.avx512_stage_merge(args, binary);
            self.avx512_stage_mask(args[1]);
            self.avx512_emit_vectors(opcode(name, true), width, binary, None);
        }
        self.def_vector_from_fs0(result, ty);
    }
}
