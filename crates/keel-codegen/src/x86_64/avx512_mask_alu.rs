//! Mask algebra uses scalar SSA homes and transient K1..K3.
use super::{avx512_mask::mask, *};
use keel_ir::intrinsic::{X86Avx512BwMaskAluKind as Bw, X86Avx512DqMaskAluKind as Dq};

enum Operation {
    Unary(Opcode),
    Binary(Opcode),
    Shift(Opcode),
    Test(Opcode),
    WordTest,
}

struct MaskAlu {
    operation: Operation,
    transfer: Opcode,
}

fn descriptor(id: Intrinsic) -> MaskAlu {
    use Operation::{Binary, Shift, Test, Unary, WordTest};
    if let Some(d) = id.x86_avx512_bw_mask_alu() {
        return MaskAlu {
            operation: match d.kind {
                Bw::Unary => Unary(d.opcode),
                Bw::Binary => Binary(d.opcode),
                Bw::Shift => Shift(d.opcode),
                Bw::Test => Test(d.opcode),
            },
            transfer: if d.ty == Type::I64 {
                op::KMOVQ
            } else {
                op::KMOVD
            },
        };
    }
    if let Some(d) = id.x86_avx512_dq_mask_alu() {
        return MaskAlu {
            operation: match d.kind {
                Dq::Unary => Unary(d.opcode),
                Dq::Binary => Binary(d.opcode),
                Dq::Shift => Shift(d.opcode),
                Dq::Test => Test(d.opcode),
            },
            transfer: op::KMOVW,
        };
    }
    use Intrinsic::*;
    MaskAlu {
        operation: match id {
            X86Avx512Kandw => Binary(op::KANDW),
            X86Avx512Kandnw => Binary(op::KANDNW),
            X86Avx512Korw => Binary(op::KORW),
            X86Avx512Kxorw => Binary(op::KXORW),
            X86Avx512Kxnorw => Binary(op::KXNORW),
            X86Avx512Knotw => Unary(op::KNOTW),
            X86Avx512Kshiftlw => Shift(op::KSHIFTLW),
            X86Avx512Kshiftrw => Shift(op::KSHIFTRW),
            X86Avx512Kunpckbw => Binary(op::KUNPCKBW),
            X86Avx512Ktestw => WordTest,
            X86Avx512Kortestw => Test(op::KORTESTW),
            _ => unreachable!("word mask operation"),
        },
        transfer: op::KMOVW,
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_mask_alu(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        use Operation::{Binary, Shift, Test, Unary, WordTest};
        let alu = descriptor(id);
        let gpr: fn(u8) -> Register = if alu.transfer == op::KMOVQ { r64 } else { r32 };
        let a = self.use_reg(args[0], S0);
        self.emit(alu.transfer, [asm_arg(mask(1)), asm_arg(gpr(a))]);
        if matches!(alu.operation, Binary(_) | Test(_) | WordTest) {
            let b = self.use_reg(args[1], S1);
            self.emit(alu.transfer, [asm_arg(mask(2)), asm_arg(gpr(b))]);
        }
        match alu.operation {
            Unary(opcode) => self.emit(opcode, [asm_arg(mask(3)), asm_arg(mask(1))]),
            Binary(opcode) => self.emit(
                opcode,
                [asm_arg(mask(3)), asm_arg(mask(1)), asm_arg(mask(2))],
            ),
            Shift(opcode) => self.emit(
                opcode,
                [
                    asm_arg(mask(3)),
                    asm_arg(mask(1)),
                    asm_arg(iconst(self.func, args[1]).expect("validated imm8")),
                ],
            ),
            Test(opcode) => {
                self.emit(opcode, [asm_arg(mask(1)), asm_arg(mask(2))]);
                // Capture both flags before integer instructions change them.
                self.emit(Opcode::Setcc(4), [asm_arg(r8(S0))]);
                self.emit(Opcode::Setcc(2), [asm_arg(r8(S1))]);
                self.def_mask_test(result);
                return;
            }
            WordTest => {
                // KTESTW needs AVX512DQ. Foundation word operations can
                // compute the same two zero predicates on AVX512F.
                for (opcode, scratch) in [(op::KANDW, S0), (op::KANDNW, S1)] {
                    self.emit(
                        opcode,
                        [asm_arg(mask(3)), asm_arg(mask(1)), asm_arg(mask(2))],
                    );
                    self.emit(op::KORTESTW, [asm_arg(mask(3)), asm_arg(mask(3))]);
                    self.emit(Opcode::Setcc(4), [asm_arg(r8(scratch))]);
                }
                self.def_mask_test(result);
                return;
            }
        }
        let destination = self.def_reg(result);
        self.emit(alu.transfer, [asm_arg(gpr(destination)), asm_arg(mask(3))]);
        self.def_done(result, destination);
    }

    fn def_mask_test(&mut self, result: Option<Value>) {
        self.emit(Opcode::Movzx, [asm_arg(r32(S0)), asm_arg(r8(S0))]);
        self.emit(Opcode::Movzx, [asm_arg(r32(S1)), asm_arg(r8(S1))]);
        self.emit(Opcode::Shl, [asm_arg(r32(S1)), asm_arg(1)]);
        self.emit(Opcode::Or, [asm_arg(r32(S0)), asm_arg(r32(S1))]);
        let destination = self.def_reg(result);
        if destination != S0 {
            self.emit(Opcode::Mov, [asm_arg(r32(destination)), asm_arg(r32(S0))]);
        }
        self.def_done(result, destination);
    }
}
