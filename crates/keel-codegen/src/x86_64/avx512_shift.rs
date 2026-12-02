//! Native shifts retain full saturating counts. Rotations use lane-width bits.
use super::*;
use keel_ir::VectorType;

enum Family {
    Word,
    DwordQword,
}

struct Shift {
    family: Family,
    opcode: EvexMnemonic,
    vector: VectorType,
    params: &'static [Type],
}

fn descriptor(id: Intrinsic) -> Shift {
    if let Some(shift) = id.x86_avx512_bw_shift() {
        Shift {
            family: Family::Word,
            opcode: shift.opcode,
            vector: shift.vector,
            params: shift.params,
        }
    } else {
        let shift = id.x86_avx512_vl_shift().expect("VL shift descriptor");
        Shift {
            family: Family::DwordQword,
            opcode: shift.opcode,
            vector: shift.vector,
            params: shift.params,
        }
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_shift(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let shift = descriptor(id);
        let vector = Type::Vector(shift.vector);
        let count_type = shift.params[3];
        self.avx512_stage_merge(args, count_type.is_vector());
        match shift.family {
            Family::Word => self.avx512_bw_stage_mask(args[1]),
            Family::DwordQword => self.avx512_stage_mask(args[1]),
        }
        let count = if count_type == Type::I32 {
            asm_arg(iconst(self.func, args[3]).expect("validated immediate"))
        } else {
            asm_arg(simd(FS2, count_type))
        };
        self.emit(
            avx512_mask::opcode(shift.opcode, true),
            [
                asm_arg(simd(FS0, vector)),
                asm_arg(simd(FS1, vector)),
                count,
            ],
        );
        self.def_vector_from_fs0(result, vector);
    }
}
