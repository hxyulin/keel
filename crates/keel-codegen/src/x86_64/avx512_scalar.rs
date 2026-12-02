//! Scalar EVEX operations retain independent low-lane merge and upper passthrough.
use super::*;
use keel_asm_ir::x86::evex::{EvexOpcode, Rounding};

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_scalar(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let (name, immediate, control) = id.x86_avx512_scalar().expect("scalar EVEX intrinsic");
        let compare = name.mnemonic().starts_with("vcmp");
        if compare {
            self.avx512_stage_xmm(args[0], FS1);
            self.avx512_stage_xmm(args[1], FS2);
            self.avx512_stage_mask(args[2]);
        } else {
            self.avx512_stage_xmm(args[0], FS0);
            self.avx512_stage_xmm(args[2], FS1);
            self.avx512_stage_xmm(args[3], FS2);
            self.avx512_stage_mask(args[1]);
        }
        let mut op = EvexOpcode::new(name);
        op.options.mask = Some(1);
        if let Some(index) = control {
            let value = iconst(self.func, args[index]).expect("validated control");
            if value != 4 {
                op.options.rounding = Some(if id.x86_avx512_scalar_embedded_rounding() {
                    avx512_mask::rounding_from_bits(value - 8)
                } else {
                    Rounding::Sae
                });
            }
        }
        if compare {
            self.emit(
                Opcode::Evex(op),
                [
                    asm_arg(avx512_mask::k1()),
                    asm_arg(xmm(FS1)),
                    asm_arg(xmm(FS2)),
                    asm_arg(iconst(self.func, args[3]).expect("validated predicate")),
                ],
            );
            self.avx512_mask_result(result);
            return;
        }
        let immediate =
            immediate.map(|index| iconst(self.func, args[index]).expect("validated immediate"));
        self.avx512_emit_vectors(Opcode::Evex(op), 128, true, immediate);
        self.def_simd_from_scratch(result, FS0, Opcode::Movups, 128);
    }
}
