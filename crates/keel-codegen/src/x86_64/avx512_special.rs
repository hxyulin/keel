//! Raw packed FP special operations retain MXCSR ordering and merge masking.
use super::*;
use keel_asm_ir::x86::evex::{EvexOpcode, Rounding};

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_special(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let (name, immediate, control) = id.x86_avx512_special().expect("special intrinsic");
        let width = (self.ty(args[0]).bytes().expect("floating vector width") * 8) as u16;
        let independent_fixup =
            id.x86_avx512_vl_special().is_some() && name.mnemonic().starts_with("vfixupimm");
        let binary =
            name.mnemonic().starts_with("vscalef") || name.mnemonic().starts_with("vfixupimm");
        if independent_fixup {
            self.avx512_stage_vector(args[2], FS0);
            self.avx512_stage_vector(args[3], FS1);
            self.avx512_stage_vector(args[4], FS2);
        } else {
            self.avx512_stage_merge(args, binary);
        }
        self.avx512_stage_mask(args[1]);
        let mut op = EvexOpcode::new(name);
        op.options.mask = Some(1);
        if let Some(index) = control {
            op.options.rounding = match iconst(self.func, args[index]).expect("validated control") {
                4 => None,
                value if name.mnemonic().starts_with("vscalef") => {
                    Some(avx512_mask::rounding_from_bits(value - 8))
                }
                8 => Some(Rounding::Sae),
                _ => unreachable!("validated SAE"),
            };
        }
        let immediate =
            immediate.map(|index| iconst(self.func, args[index]).expect("validated immediate"));
        self.avx512_emit_vectors(Opcode::Evex(op), width, binary, immediate);
        let result_scratch = if independent_fixup {
            // Original SSA operands remain in their allocated registers or spills.
            // Load merge after the instruction so only reserved scratch registers
            // are used, even in a function containing only 128-bit vectors.
            self.avx512_stage_vector(args[0], FS1);
            let move_opcode = if matches!(
                self.ty(args[0]),
                Type::Vector(keel_ir::VectorType::F64x2 | keel_ir::VectorType::F64x4)
            ) {
                EvexMnemonic::Vmovupd
            } else {
                EvexMnemonic::Vmovups
            };
            self.emit(
                avx512_mask::opcode(move_opcode, true),
                [
                    asm_arg(simd_width(FS1, width)),
                    asm_arg(simd_width(FS0, width)),
                ],
            );
            FS1
        } else {
            FS0
        };
        self.def_vector_from_scratch(result, self.ty(args[0]), result_scratch);
    }
}
