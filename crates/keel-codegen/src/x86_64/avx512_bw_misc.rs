//! Immutable inputs are staged before native BW operations use transient K1.
use super::*;
use keel_ir::intrinsic::X86Avx512BwMiscKind as Kind;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_bw_misc(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let d = id
            .x86_avx512_bw_misc()
            .expect("BW miscellaneous descriptor");
        let ty = Type::Vector(d.result);
        let width = ptr(ty);
        let masked = avx512_mask::opcode(d.opcode, true);
        match d.kind {
            Kind::Abs => {
                self.avx512_stage_merge(args, false);
                self.avx512_bw_stage_mask(args[1]);
                self.avx512_emit_vectors(masked, width, false, None);
            }
            Kind::Broadcast => {
                self.avx512_stage_vector(args[0], FS0);
                self.avx512_bw_stage_mask(args[1]);
                let scalar = self.use_reg(args[2], S0);
                self.emit(
                    masked,
                    [asm_arg(simd_width(FS0, width)), asm_arg(r32(scalar))],
                );
            }
            Kind::Blend => {
                self.avx512_stage_vector(args[1], FS1);
                self.avx512_stage_vector(args[2], FS2);
                self.avx512_bw_stage_mask(args[0]);
                self.avx512_emit_vectors(masked, width, true, None);
            }
            Kind::Sad => {
                self.avx512_stage_vector(args[0], FS1);
                self.avx512_stage_vector(args[1], FS2);
                // EVEX narrow selection must retain BW+VL rather than selecting legacy SAD.
                self.avx512_emit_vectors(avx512_mask::opcode(d.opcode, false), width, true, None);
            }
            Kind::Dbsad => {
                self.avx512_stage_merge(args, true);
                self.avx512_bw_stage_mask(args[1]);
                let immediate = iconst(self.func, args[4]).expect("validated immediate");
                self.avx512_emit_vectors(masked, width, true, Some(immediate));
            }
        }
        self.def_vector_from_fs0(result, ty);
    }
}
