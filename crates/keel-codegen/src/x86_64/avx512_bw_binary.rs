//! Masked BW multiply, average, pack and interleave use the same SIMD operand layout.
use super::*;
use keel_ir::VectorType;

fn operation(id: Intrinsic) -> (EvexMnemonic, VectorType) {
    if let Some(d) = id.x86_avx512_bw_mul() {
        (d.opcode, d.result)
    } else {
        let d = id.x86_avx512_bw_pack().expect("BW pack/unpack descriptor");
        (d.opcode, d.result)
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_bw_binary(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let (opcode, shape) = operation(id);
        let ty = Type::Vector(shape);
        self.avx512_stage_merge(args, true);
        self.avx512_bw_stage_mask(args[1]);
        self.avx512_emit_vectors(avx512_mask::opcode(opcode, true), ptr(ty), true, None);
        self.def_vector_from_fs0(result, ty);
    }
}
