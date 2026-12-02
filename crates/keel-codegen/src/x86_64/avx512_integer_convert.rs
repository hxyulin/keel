//! Masked integer widening and narrowing, including shortened memory operands.
use super::*;
use keel_ir::X86Family as F;
use keel_ir::intrinsic::X86Avx512BwConvertKind as Bw;

enum Source {
    Register,
    Memory { bytes: u16, store: bool },
}

fn encoding(id: Intrinsic) -> (EvexMnemonic, Source) {
    if let Some(d) = id.x86_avx512_bw_convert() {
        let source = match d.kind {
            Bw::Widen | Bw::Narrow => Source::Register,
            Bw::WidenLoad | Bw::NarrowStore => Source::Memory {
                bytes: d.memory_bytes,
                store: d.kind == Bw::NarrowStore,
            },
        };
        return (d.opcode, source);
    }
    if let Some(d) = id.x86_avx512_vl_narrow() {
        let source = if d.store {
            Source::Memory {
                bytes: d.memory_bytes,
                store: true,
            }
        } else {
            Source::Register
        };
        return (d.opcode, source);
    }
    let name = id
        .x86_avx512_integer_convert_opcode()
        .expect("integer conversion opcode");
    let source = match id.x86_avx512_integer_convert_memory_bytes() {
        Some(bytes) => Source::Memory {
            bytes,
            store: id.is_x86_avx512_integer_convert_store(),
        },
        None => Source::Register,
    };
    (name, source)
}

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_integer_convert(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let (name, source) = encoding(id);
        let instruction = avx512_mask::opcode(name, true);
        let stage_mask = if id.x86_family() == Some(F::Avx512BwConvert) {
            Self::avx512_bw_stage_mask
        } else {
            Self::avx512_stage_mask
        };
        match source {
            Source::Register => {
                // Capture both operands at their own widths before writing the merge.
                self.avx512_stage_vector(args[0], FS0);
                self.avx512_stage_vector(args[2], FS1);
                stage_mask(self, args[1]);
                self.emit(
                    instruction,
                    [
                        asm_arg(simd(FS0, self.ty(args[0]))),
                        asm_arg(simd(FS1, self.ty(args[2]))),
                    ],
                );
            }
            Source::Memory { bytes, store } => {
                self.avx512_stage_vector(args[1], FS0);
                stage_mask(self, args[2]);
                let base = self.use_reg(args[0], S1);
                let address = asm_arg(sized(memory(r64(base), 0), bytes * 8));
                let vector = asm_arg(simd(FS0, self.ty(args[1])));
                if store {
                    self.emit(instruction, [address, vector]);
                    return;
                }
                self.emit(instruction, [vector, address]);
            }
        }
        let ty = self.ty(result.expect("integer conversion result"));
        self.def_vector_from_fs0(result, ty);
    }
}
