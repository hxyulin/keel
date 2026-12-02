//! BW shuffles use reserved scratch views and keep merge independent of tied A.
use super::*;
use keel_ir::intrinsic::X86Avx512BwPermuteKind as K;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_bw_permute(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let d = id
            .x86_avx512_bw_permute()
            .expect("BW permutation descriptor");
        let width = (d.vector.bytes() * 8) as u16;
        let v = |r| asm_arg(simd_width(r, width));
        let output = if d.kind.unmasked() {
            self.avx512_stage_vector(args[0], FS0);
            self.emit(
                avx512_mask::opcode(d.opcode, false),
                [
                    v(FS1),
                    v(FS0),
                    asm_arg(iconst(self.func, args[1]).expect("validated byte shift")),
                ],
            );
            FS1
        } else if d.kind == K::TwoTable {
            self.avx512_stage_vector(args[2], FS0);
            self.avx512_stage_vector(args[3], FS1);
            self.avx512_stage_vector(args[4], FS2);
            self.avx512_emit_vectors(avx512_mask::opcode(d.opcode, false), width, true, None);
            self.avx512_stage_vector(args[0], FS1);
            self.avx512_bw_stage_mask(args[1]);
            self.emit(
                avx512_mask::opcode(EvexMnemonic::Vmovdqu16, true),
                [v(FS1), v(FS0)],
            );
            FS1
        } else {
            let binary = matches!(d.kind, K::ByteShuffle | K::Align | K::Permute);
            self.avx512_stage_merge(args, binary);
            self.avx512_bw_stage_mask(args[1]);
            let immediate = match d.kind {
                K::ByteShuffle | K::Permute => None,
                K::Align => Some(iconst(self.func, args[4]).expect("validated alignment")),
                K::HalfHigh | K::HalfLow => {
                    Some(iconst(self.func, args[3]).expect("validated word shuffle"))
                }
                _ => unreachable!("BW permutation recipe"),
            };
            self.avx512_emit_vectors(
                avx512_mask::opcode(d.opcode, true),
                width,
                binary,
                immediate,
            );
            FS0
        };
        self.def_vector_from_scratch(result, Type::Vector(d.vector), output);
    }
}
