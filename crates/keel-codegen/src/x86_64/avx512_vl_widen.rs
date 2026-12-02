//! VL widening reads an immutable XMM source, then applies its independent merge.
use super::*;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_vl_widen(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let d = id.x86_avx512_vl_widen().expect("VL widen descriptor");
        let width = (d.destination.bytes() * 8) as u16;
        self.avx512_stage_vector(args[2], FS0);
        self.emit(
            avx512_mask::opcode(d.opcode, false),
            [
                asm_arg(simd_width(FS0, width)),
                asm_arg(simd_width(FS0, 128)),
            ],
        );
        self.avx512_stage_vector(args[0], FS1);
        self.avx512_stage_mask(args[1]);
        self.emit(
            avx512_mask::opcode(
                if d.destination.lane_type() == Type::I32 {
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
        self.def_vector_from_scratch(result, Type::Vector(d.destination), FS1);
    }
}
