//! Scalar FMA retains hardware upper lanes while merging the low lane independently.
use super::*;
use keel_asm_ir::x86::evex::EvexOpcode;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_scalar_fma(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        for (value, scratch) in [(args[2], FS0), (args[3], FS1), (args[4], FS2)] {
            self.avx512_stage_xmm(value, scratch);
        }
        self.avx512_stage_mask(args[1]);
        let name = id
            .x86_avx512_scalar_fma_opcode()
            .expect("scalar FMA intrinsic");
        let mut op = EvexOpcode::new(name);
        op.options.mask = Some(1);
        let control = iconst(self.func, args[5]).expect("validated FMA rounding");
        if control != 4 {
            op.options.rounding = Some(avx512_mask::rounding_from_bits(control & 3));
        }
        self.emit(
            Opcode::Evex(op),
            [asm_arg(xmm(FS0)), asm_arg(xmm(FS1)), asm_arg(xmm(FS2))],
        );
        // The arithmetic sources have been consumed. Reuse FS1 for the independent
        // merge and retain the FMA's upper lanes through VMOVSS/SD source one.
        self.avx512_stage_xmm(args[0], FS1);
        let move_name = if self.ty(args[0]) == Type::Vector(keel_ir::VectorType::F32x4) {
            EvexMnemonic::Vmovss
        } else {
            EvexMnemonic::Vmovsd
        };
        self.emit(
            avx512_mask::opcode(move_name, true),
            [asm_arg(xmm(FS1)), asm_arg(xmm(FS0)), asm_arg(xmm(FS0))],
        );
        self.def_simd_from_scratch(result, FS1, Opcode::Movups, 128);
    }
}
