//! Pure VL integers use three reserved vector scratches and a scalar SSA mask.
use super::*;
use keel_ir::intrinsic::X86Avx512VlIntegerKind as Kind;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_vl_integer(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let d = id.x86_avx512_vl_integer().expect("VL integer descriptor");
        let width = (d.vector.bytes() * 8) as u16;
        if d.kind == Kind::Test {
            self.avx512_stage_vector(args[0], FS0);
            self.avx512_stage_vector(args[1], FS1);
            self.avx512_stage_mask(args[2]);
            self.emit(
                avx512_mask::opcode(d.opcode, true),
                [
                    asm_arg(avx512_mask::k1()),
                    asm_arg(simd_width(FS0, width)),
                    asm_arg(simd_width(FS1, width)),
                ],
            );
            self.avx512_mask_result(result);
            return;
        }
        // Compute first, then stage the independent merge. This keeps even a
        // three-input destructive ternary operation within XMM13..15.
        self.avx512_stage_vector(args[2], FS0);
        if d.kind != Kind::Abs {
            self.avx512_stage_vector(args[3], FS1);
        }
        match d.kind {
            Kind::Abs => self.emit(
                avx512_mask::opcode(d.opcode, false),
                [
                    asm_arg(simd_width(FS0, width)),
                    asm_arg(simd_width(FS0, width)),
                ],
            ),
            Kind::Multiply => self.emit(
                avx512_mask::opcode(d.opcode, false),
                [
                    asm_arg(simd_width(FS0, width)),
                    asm_arg(simd_width(FS0, width)),
                    asm_arg(simd_width(FS1, width)),
                ],
            ),
            Kind::Ternary => {
                self.avx512_stage_vector(args[4], FS2);
                let immediate = iconst(self.func, args[5]).expect("validated ternary control");
                self.avx512_emit_vectors(
                    avx512_mask::opcode(d.opcode, false),
                    width,
                    true,
                    Some(immediate),
                );
            }
            Kind::Test => unreachable!(),
        }
        self.avx512_stage_vector(args[0], FS1);
        self.avx512_stage_mask(args[1]);
        self.emit(
            avx512_mask::opcode(
                if d.vector.lane_type() == Type::I32 {
                    EvexMnemonic::Vmovdqa32
                } else {
                    EvexMnemonic::Vmovdqa64
                },
                true,
            ),
            [
                asm_arg(simd_width(FS1, width)),
                asm_arg(simd_width(FS0, width)),
            ],
        );
        self.def_vector_from_scratch(result, Type::Vector(d.vector), FS1);
    }
}
