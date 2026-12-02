//! Byte/word arithmetic and memory operations keep masks in scalar SSA.
use super::*;
use keel_ir::intrinsic::X86Avx512BwKind;

impl FunctionCompiler<'_> {
    pub(super) fn avx512_bw_stage_mask(&mut self, mask: Value) {
        let source = self.use_reg(mask, S0);
        let (name, register) = match self.ty(mask) {
            Type::I64 => (op::KMOVQ, r64(source)),
            Type::I32 => (op::KMOVD, r32(source)),
            Type::I8 | Type::I16 => (op::KMOVW, r32(source)),
            _ => unreachable!("BW masks have their declared scalar lane width"),
        };
        self.emit(name, [asm_arg(avx512_mask::k1()), asm_arg(register)]);
    }
    pub(super) fn native_avx512_bw(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let descriptor = id.x86_avx512_bw_core().expect("BW core descriptor");
        let ty = Type::Vector(descriptor.vector);
        let width = ptr(ty);
        let instruction = avx512_mask::opcode(descriptor.opcode, true);
        match descriptor.kind {
            X86Avx512BwKind::Binary | X86Avx512BwKind::Move => {
                let binary = descriptor.kind == X86Avx512BwKind::Binary;
                self.avx512_stage_merge(args, binary);
                self.avx512_bw_stage_mask(args[1]);
                self.avx512_emit_vectors(instruction, width, binary, None);
            }
            X86Avx512BwKind::Load | X86Avx512BwKind::Store => {
                self.avx512_stage_vector(args[1], FS0);
                self.avx512_bw_stage_mask(args[2]);
                let store = descriptor.kind == X86Avx512BwKind::Store;
                self.avx512_move_memory(instruction, width, args[0], store);
                if store {
                    return;
                }
            }
        }
        self.def_vector_from_fs0(result, ty);
    }
}
