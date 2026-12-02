//! FMA keeps encoded operand order and merges inactive bits independently.
use super::*;
use keel_asm_ir::x86::evex::EvexOpcode;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_fma(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        for (value, scratch) in [(args[2], FS0), (args[3], FS1), (args[4], FS2)] {
            self.avx512_stage_vector(value, scratch);
        }
        self.avx512_stage_mask(args[1]);
        let mut opcode = EvexOpcode::new(
            id.x86_avx512_fma_opcode()
                .expect("packed AVX512 FMA intrinsic"),
        );
        opcode.options.mask = Some(1);
        let width = (self.ty(args[0]).bytes().expect("FMA vector width") * 8) as u16;
        let control = if args.len() == 5 {
            4
        } else {
            iconst(self.func, args[5]).expect("validated FMA control")
        };
        if control != 4 {
            opcode.options.rounding = Some(avx512_mask::rounding_from_bits(control & 3));
        }
        self.emit(
            Opcode::Evex(opcode),
            [
                asm_arg(simd_width(FS0, width)),
                asm_arg(simd_width(FS1, width)),
                asm_arg(simd_width(FS2, width)),
            ],
        );
        // Hardware ties its inactive destination to arithmetic operand a. Copy
        // only active results into the separate merge value after the FMA, so
        // inactive arithmetic neither executes nor changes merge payloads.
        // FS1 is now free. XMM12 can hold a live value in a 128-bit function.
        self.avx512_stage_vector(args[0], FS1);
        let merge_move = if matches!(
            self.ty(args[0]),
            Type::Vector(
                keel_ir::VectorType::F64x2
                    | keel_ir::VectorType::F64x4
                    | keel_ir::VectorType::F64x8
            )
        ) {
            EvexMnemonic::Vmovupd
        } else {
            EvexMnemonic::Vmovups
        };
        self.emit(
            avx512_mask::opcode(merge_move, true),
            [
                asm_arg(simd_width(FS1, width)),
                asm_arg(simd_width(FS0, width)),
            ],
        );
        self.def_vector_from_scratch(result, self.ty(args[0]), FS1);
    }
}
