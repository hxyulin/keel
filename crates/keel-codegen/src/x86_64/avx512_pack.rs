//! AVX512F packed lane transfers. Memory forms access only the packed prefix.
use super::*;

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_pack(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        use keel_ir::intrinsic::X86Avx512VlPackKind::{CompressStore, ExpandLoad};
        let form = id.x86_avx512_pack().expect("packed transfer descriptor");
        let width = (form.vector.bytes() * 8) as u16;
        let opcode = avx512_mask::opcode(form.opcode, true);
        if matches!(form.kind, CompressStore | ExpandLoad) {
            self.avx512_stage_vector(args[1], FS0);
            self.avx512_stage_mask(args[2]);
            // The encoded capacity matches the vector width. Hardware accesses exactly
            // popcount(mask) contiguous elements, including none for mask zero.
            let store = form.kind == CompressStore;
            self.avx512_move_memory(opcode, width, args[0], store);
            if store {
                return;
            }
        } else {
            // Compression keeps the merge tail above popcount(mask); expansion
            // keeps merge lanes at inactive mask positions. Capture both inputs
            // before modifying either, even when allocation aliases locations.
            self.avx512_stage_merge(args, false);
            self.avx512_stage_mask(args[1]);
            self.avx512_emit_vectors(opcode, width, false, None);
        }
        self.def_simd_from_scratch(result, FS0, Opcode::Vmovups, width);
    }
}
