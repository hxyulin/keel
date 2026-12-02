//! Raw DQ specials preserve MXCSR ordering and independent scalar merge/source roles.
use super::*;
use keel_asm_ir::x86::evex::{EvexOpcode, Rounding};
use keel_ir::intrinsic::X86Avx512DqSpecialKind as Kind;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_dq_special(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let d = id.x86_avx512_dq_special().expect("DQ special descriptor");
        let ty = Type::Vector(d.vector);
        let immediate = iconst(self.func, args[d.immediate]).expect("validated DQ immediate");
        let mut opcode = EvexOpcode::new(d.opcode);
        opcode.options.mask = Some(1);
        if d.sae
            .is_some_and(|index| iconst(self.func, args[index]) == Some(8))
        {
            opcode.options.rounding = Some(Rounding::Sae);
        }
        if d.kind == Kind::Fpclass {
            self.avx512_stage_vector(args[0], FS0);
            self.avx512_stage_mask(args[1]);
            self.emit(
                Opcode::Evex(opcode),
                [
                    asm_arg(avx512_mask::k1()),
                    asm_arg(simd(FS0, ty)),
                    asm_arg(immediate),
                ],
            );
            self.avx512_mask_result(result);
            return;
        }
        // Keep original a.low intact for RANGE; scalar REDUCE uses a only
        // for upper-lane passthrough and computes its low result from b.
        let binary = d.scalar || d.kind == Kind::Range;
        self.avx512_stage_merge(args, binary);
        self.avx512_stage_mask(args[1]);
        self.avx512_emit_vectors(Opcode::Evex(opcode), ptr(ty), binary, Some(immediate));
        self.def_vector_from_fs0(result, ty);
    }
}
