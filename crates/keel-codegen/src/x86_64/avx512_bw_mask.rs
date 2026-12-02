//! BW mask results stay scalar SSA values; K1 is transient scratch.
use super::*;
use keel_ir::intrinsic::X86Avx512BwMaskKind;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_bw_mask(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let d = id.x86_avx512_bw_mask().expect("BW mask descriptor");
        let width = (d.vector.bytes() * 8) as u16;
        let predicate = avx512_mask::k1();
        match d.kind {
            X86Avx512BwMaskKind::Compare | X86Avx512BwMaskKind::Test => {
                self.avx512_stage_vector(args[0], FS0);
                self.avx512_stage_vector(args[1], FS1);
                self.avx512_bw_stage_mask(args[2]);
                let instruction = avx512_mask::opcode(d.opcode, true);
                if d.kind == X86Avx512BwMaskKind::Compare {
                    self.emit(
                        instruction,
                        [
                            asm_arg(predicate),
                            asm_arg(simd_width(FS0, width)),
                            asm_arg(simd_width(FS1, width)),
                            asm_arg(iconst(self.func, args[3]).expect("validated predicate")),
                        ],
                    );
                } else {
                    self.emit(
                        instruction,
                        [
                            asm_arg(predicate),
                            asm_arg(simd_width(FS0, width)),
                            asm_arg(simd_width(FS1, width)),
                        ],
                    );
                }
            }
            X86Avx512BwMaskKind::ToMask => {
                self.avx512_stage_vector(args[0], FS0);
                self.emit(
                    avx512_mask::opcode(d.opcode, false),
                    [asm_arg(predicate), asm_arg(simd_width(FS0, width))],
                );
            }
            X86Avx512BwMaskKind::FromMask => {
                self.avx512_bw_stage_mask(args[0]);
                self.emit(
                    avx512_mask::opcode(d.opcode, false),
                    [asm_arg(simd_width(FS0, width)), asm_arg(predicate)],
                );
                self.def_vector_from_fs0(result, Type::Vector(d.vector));
                return;
            }
        }
        let destination = self.def_reg(result);
        let (opcode, register) = match d.mask {
            Type::I64 => (op::KMOVQ, r64(destination)),
            Type::I32 => (op::KMOVD, r32(destination)),
            Type::I8 | Type::I16 => (op::KMOVW, r32(destination)),
            _ => unreachable!("BW lane mask type"),
        };
        self.emit(opcode, [asm_arg(register), asm_arg(predicate)]);
        self.def_done(result, destination);
    }
}
