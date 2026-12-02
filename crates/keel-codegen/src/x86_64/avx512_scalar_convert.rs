//! Scalar AVX512F conversions and comparisons expose rounding, SAE and raw flags.
use super::*;
use keel_asm_ir::x86::evex::{EvexOpcode, Rounding};

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_scalar_convert(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let (name, index) = id.x86_avx512_scalar_convert().expect("scalar conversion");
        let mut op = EvexOpcode::new(name);
        let control = iconst(self.func, args[index]).expect("validated control");
        if control != 4 {
            op.options.rounding = Some(if id.x86_avx512_scalar_convert_embedded_rounding() {
                avx512_mask::rounding_from_bits(control - 8)
            } else {
                Rounding::Sae
            });
        }
        if name.mnemonic().contains("comis") {
            self.avx512_stage_xmm(args[0], FS1);
            self.avx512_stage_xmm(args[1], FS2);
            self.emit_fp_compare_flags(Opcode::Evex(op), result);
            return;
        }
        let target = id.info().returns[0];
        if target.is_int() {
            self.avx512_stage_xmm(args[0], FS1);
            let d = self.def_reg(result);
            self.emit(
                Opcode::Evex(op),
                [asm_arg(reg(d, target)), asm_arg(xmm(FS1))],
            );
            self.def_done(result, d);
            return;
        }
        if index == 2 {
            self.avx512_stage_xmm(args[0], FS1);
            let a = self.use_reg(args[1], S0);
            let d = self.def_freg(result);
            self.emit(
                Opcode::Evex(op),
                [
                    asm_arg(xmm(d)),
                    asm_arg(xmm(FS1)),
                    asm_arg(reg(a, self.ty(args[1]))),
                ],
            );
            self.def_done(result, d);
            return;
        }
        self.avx512_stage_xmm(args[0], FS0);
        self.avx512_stage_xmm(args[2], FS1);
        self.avx512_stage_xmm(args[3], FS2);
        self.avx512_stage_mask(args[1]);
        op.options.mask = Some(1);
        self.emit(
            Opcode::Evex(op),
            [asm_arg(xmm(FS0)), asm_arg(xmm(FS1)), asm_arg(xmm(FS2))],
        );
        let d = self.def_freg(result);
        if d != FS0 {
            self.emit(Opcode::Movups, [asm_arg(xmm(d)), asm_arg(xmm(FS0))]);
        }
        self.def_done(result, d);
    }
}
