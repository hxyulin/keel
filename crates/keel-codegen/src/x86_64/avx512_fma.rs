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
        // Only the first arithmetic input is overwritten. Keep the other
        // operands in their allocated registers, reserving FS1/FS2 for spills.
        let b = self.use_freg(args[3], FS1);
        let c = self.use_freg(args[4], FS2);
        let full = iconst(self.func, args[1]) == Some(-1);
        let direct = full || self.func.resolve(args[0]) == self.func.resolve(args[2]);
        // Staging the destructive input must not overwrite a pending source.
        let dest = self.def_freg(result);
        let a = if direct && dest != b && dest != c {
            dest
        } else {
            FS0
        };
        self.avx512_stage_vector(args[2], a);
        let mut opcode = EvexOpcode::new(
            id.x86_avx512_fma_opcode()
                .expect("packed AVX512 FMA intrinsic"),
        );
        if !full {
            self.avx512_stage_mask(args[1]);
            opcode.options.mask = Some(1);
        }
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
                asm_arg(simd_width(a, width)),
                asm_arg(simd_width(b, width)),
                asm_arg(simd_width(c, width)),
            ],
        );
        // Hardware already preserves a in inactive lanes. Only a distinct
        // merge input needs the masked copy.
        if direct {
            self.def_vector_from_scratch(result, self.ty(args[0]), a);
            return;
        }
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
