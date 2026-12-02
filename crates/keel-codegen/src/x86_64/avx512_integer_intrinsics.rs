//! Raw AVX512F integer controls retain hardware count and mask semantics.
use super::*;

fn name(id: Intrinsic) -> EvexMnemonic {
    use Intrinsic::*;
    match id {
        X86Avx512MaskTernlogd => EvexMnemonic::Vpternlogd,
        X86Avx512MaskTernlogq => EvexMnemonic::Vpternlogq,
        X86Avx512MaskRold => EvexMnemonic::Vprold,
        X86Avx512MaskRolq => EvexMnemonic::Vprolq,
        X86Avx512MaskRord => EvexMnemonic::Vprord,
        X86Avx512MaskRorq => EvexMnemonic::Vprorq,
        X86Avx512MaskRolvd => EvexMnemonic::Vprolvd,
        X86Avx512MaskRolvq => EvexMnemonic::Vprolvq,
        X86Avx512MaskRorvd => EvexMnemonic::Vprorvd,
        X86Avx512MaskRorvq => EvexMnemonic::Vprorvq,
        X86Avx512MaskSllvd => EvexMnemonic::Vpsllvd,
        X86Avx512MaskSllvq => EvexMnemonic::Vpsllvq,
        X86Avx512MaskSrlvd => EvexMnemonic::Vpsrlvd,
        X86Avx512MaskSrlvq => EvexMnemonic::Vpsrlvq,
        X86Avx512MaskSravd => EvexMnemonic::Vpsravd,
        X86Avx512MaskSravq => EvexMnemonic::Vpsravq,
        X86Avx512Testd => EvexMnemonic::Vptestmd,
        X86Avx512Testq => EvexMnemonic::Vptestmq,
        X86Avx512Testnd => EvexMnemonic::Vptestnmd,
        X86Avx512Testnq => EvexMnemonic::Vptestnmq,
        X86Avx512MaskAbsd => EvexMnemonic::Vpabsd,
        X86Avx512MaskAbsq => EvexMnemonic::Vpabsq,
        X86Avx512MaskMuldq => EvexMnemonic::Vpmuldq,
        X86Avx512MaskMuludq => EvexMnemonic::Vpmuludq,
        _ => unreachable!("AVX512 integer intrinsic"),
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_integer_intrinsic(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let opcode = name(id);
        if id.is_x86_avx512_integer_test() {
            self.avx512_stage_vector(args[0], FS0);
            self.avx512_stage_vector(args[1], FS1);
            self.avx512_stage_mask(args[2]);
            self.emit(
                avx512_mask::opcode(opcode, true),
                [
                    asm_arg(avx512_mask::k1()),
                    asm_arg(simd_width(FS0, 512)),
                    asm_arg(simd_width(FS1, 512)),
                ],
            );
            self.avx512_mask_result(result);
            return;
        }
        let control = id.x86_avx512_integer_control();
        let output = if control == Some(5) {
            // Ternary logic overwrites its first input. Compute in scratch,
            // then merge separately so the passthrough can be independent of A.
            self.avx512_stage_vector(args[2], FS0);
            self.avx512_stage_vector(args[3], FS1);
            self.avx512_stage_vector(args[4], FS2);
            let immediate = iconst(self.func, args[5]).expect("verified ternary control");
            self.avx512_emit_vectors(
                avx512_mask::opcode(opcode, false),
                512,
                true,
                Some(immediate),
            );
            self.avx512_stage_vector(args[0], FS1);
            self.avx512_stage_mask(args[1]);
            self.emit(
                avx512_mask::opcode(
                    if id.info().returns[0] == Type::Vector(keel_ir::VectorType::I64x8) {
                        EvexMnemonic::Vmovdqu64
                    } else {
                        EvexMnemonic::Vmovdqu32
                    },
                    true,
                ),
                [asm_arg(simd_width(FS1, 512)), asm_arg(simd_width(FS0, 512))],
            );
            FS1
        } else {
            let binary = args.len() == 4 && control.is_none();
            self.avx512_stage_merge(args, binary);
            self.avx512_stage_mask(args[1]);
            let immediate = control
                .map(|index| iconst(self.func, args[index]).expect("verified rotation control"));
            self.avx512_emit_vectors(avx512_mask::opcode(opcode, true), 512, binary, immediate);
            FS0
        };
        self.def_simd_from_scratch(result, output, Opcode::Vmovups, 512);
    }
}
