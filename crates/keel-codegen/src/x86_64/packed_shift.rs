//! Architectural unsigned counts: zero/sign-fill beyond the lane width.
use super::*;

// Counts are unsigned and saturate. A count above 255 has the same effect
// as 255 on every packed lane, even if its low byte is zero.
pub(super) fn immediate(func: &Function, value: Value) -> Option<i64> {
    iconst(func, value).map(|count| i64::from(u8::try_from(count).unwrap_or(u8::MAX)))
}

impl FunctionCompiler<'_> {
    pub(super) fn native_packed_shift(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let (opcode, per_lane, tier) = id
            .x86_packed_shift()
            .or_else(|| id.x86_byte_shift().map(|(op, tier)| (op, false, tier)))
            .unwrap();
        let ty = self.ty(args[0]);
        let data = self.use_freg(args[0], FS0);
        let count = if per_lane {
            asm_arg(simd(self.use_freg(args[1], FS1), ty))
        } else if let Some(count) = immediate(self.func, args[1]) {
            asm_arg(count)
        } else {
            // The hardware consumes all low 64 count bits, even for word lanes.
            let count = self.use_reg(args[1], S0);
            self.emit(Opcode::Movq, [asm_arg(xmm(FS1)), asm_arg(r64(count))]);
            asm_arg(xmm(FS1))
        };
        let dst = self.def_freg(result);
        if tier == 0 {
            // SSE2 overwrites its data operand. Its count is an immediate or
            // the reserved FS1, so we can always stage the data in dst.
            if data != dst {
                self.emit(movs(ty), [asm_arg(simd(dst, ty)), asm_arg(simd(data, ty))]);
            }
            self.emit(opcode, [asm_arg(simd(dst, ty)), count]);
        } else {
            self.emit(
                opcode,
                [asm_arg(simd(dst, ty)), asm_arg(simd(data, ty)), count],
            );
        }
        self.def_done(result, dst);
    }
}
