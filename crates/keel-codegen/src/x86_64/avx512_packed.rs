//! Packed AVX512F primitives retain raw arithmetic, merge and memory contracts.
use super::*;
use keel_asm_ir::x86::evex::{EvexOpcode, Rounding};

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_packed(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let name = id.x86_avx512_packed_opcode().expect("packed AVX512 opcode");
        let info = id.info();
        let load = info.params[0] == Type::Ptr;
        let store = info.returns.is_empty();
        let stream = name.mnemonic().starts_with("vmovnt");
        let mut op = EvexOpcode::new(name);
        if load || store {
            if !stream {
                self.avx512_stage_vector(args[1], FS0);
                self.avx512_stage_mask(args[2]);
                op.options.mask = Some(1);
            } else if store {
                self.avx512_stage_vector(args[1], FS0);
            }
            self.avx512_move_memory(Opcode::Evex(op), 512, args[0], store);
            if store {
                return;
            }
        } else {
            let blend = info.params[0].is_int();
            let moved = !blend && info.params.len() == 3;
            if blend {
                self.avx512_stage_vector(args[1], FS0);
                self.avx512_stage_vector(args[2], FS1);
                self.avx512_stage_mask(args[0]);
            } else {
                let binary = !moved && info.params.get(3).is_some_and(|ty| ty.is_vector());
                self.avx512_stage_merge(args, binary);
                self.avx512_stage_mask(args[1]);
            }
            op.options.mask = Some(1);
            if let Some(index) = id.x86_avx512_packed_control() {
                let value = iconst(self.func, args[index]).expect("validated control");
                if value != 4 {
                    op.options.rounding = Some(
                        if name.mnemonic().starts_with("vmin")
                            || name.mnemonic().starts_with("vmax")
                        {
                            Rounding::Sae
                        } else {
                            avx512_mask::rounding_from_bits(value - 8)
                        },
                    );
                }
            }
            if blend {
                self.emit(
                    Opcode::Evex(op),
                    [
                        asm_arg(simd_width(FS0, 512)),
                        asm_arg(simd_width(FS0, 512)),
                        asm_arg(simd_width(FS1, 512)),
                    ],
                );
            } else {
                let binary = !moved && !name.mnemonic().starts_with("vsqrt");
                self.avx512_emit_vectors(Opcode::Evex(op), 512, binary, None);
            }
        }
        self.def_simd_from_scratch(result, FS0, Opcode::Vmovups, 512);
    }
}
