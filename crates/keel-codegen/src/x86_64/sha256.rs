//! SHA-256 operations preserve every live input, including implicit XMM0.
use super::*;

impl FunctionCompiler<'_> {
    pub(super) fn native_sha256(&mut self, id: Intrinsic, args: &[Value], result: Option<Value>) {
        let ty = self.ty(args[0]);
        for (&arg, scratch) in args[..2].iter().zip([FS0, FS1]) {
            let source = self.use_freg(arg, scratch);
            if source != scratch {
                self.emit(movs(ty), [asm_arg(xmm(scratch)), asm_arg(xmm(source))]);
            }
        }
        let rounds = id == Intrinsic::X86Sha256rnds2;
        // VEX moves clear the upper lanes, so wide functions save all of them.
        let save = if self.wide_vectors {
            Opcode::Vmovups
        } else {
            Opcode::Movdqu
        };
        let width = self.simd_bits;
        if rounds {
            // XMM0 can hold either explicit source or an unrelated live value.
            // Stage explicit sources first, then preserve the whole register.
            self.emit(
                save,
                [
                    asm_arg(simd_width(FS2, width)),
                    asm_arg(simd_width(0, width)),
                ],
            );
            let source = self.use_freg(args[2], 0);
            if source != 0 {
                self.emit(Opcode::Movdqu, [asm_arg(xmm(0)), asm_arg(xmm(source))]);
            }
        }
        let op = match id {
            Intrinsic::X86Sha256msg1 => op::SHA256MSG1,
            Intrinsic::X86Sha256msg2 => op::SHA256MSG2,
            Intrinsic::X86Sha256rnds2 => op::SHA256RNDS2,
            _ => unreachable!("SHA lowering requires a SHA intrinsic"),
        };
        self.emit(op, [asm_arg(xmm(FS0)), asm_arg(xmm(FS1))]);
        if rounds {
            self.emit(
                save,
                [
                    asm_arg(simd_width(0, width)),
                    asm_arg(simd_width(FS2, width)),
                ],
            );
        }
        let d = self.def_freg(result);
        if d != FS0 {
            self.emit(movs(ty), [asm_arg(xmm(d)), asm_arg(xmm(FS0))]);
        }
        self.def_done(result, d);
    }
}
