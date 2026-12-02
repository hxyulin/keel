//! VSIB operations use reserved SIMD views and K1; destructive gather masks never
//! modify the immutable scalar SSA mask or a live index/source allocation.
use super::avx512_mask::opcode;
use super::*;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_indexed(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        self.avx512_stage_vector(args[1], FS1);
        self.avx512_stage_vector(args[2], FS0);
        self.avx512_stage_mask(args[3]);
        let base = self.use_reg(args[0], S1);
        let mut at = memory(r64(base), 0);
        at.index = Some(simd(FS1, self.ty(args[1])));
        at.scale = iconst(self.func, args[4]).expect("validated VSIB scale") as u8;
        let ty = self.ty(args[2]);
        let width = ty
            .vector()
            .expect("indexed data vector")
            .lane_type()
            .bytes()
            .expect("lane width") as u16
            * 8;
        let form = id.x86_avx512_indexed().expect("VSIB descriptor");
        let opcode = opcode(form.opcode, true);
        if form.scatter {
            self.emit(opcode, [asm_arg(sized(at, width)), asm_arg(simd(FS0, ty))]);
        } else {
            self.emit(opcode, [asm_arg(simd(FS0, ty)), asm_arg(sized(at, width))]);
            self.def_vector_from_fs0(result, ty);
        }
    }
}
