//! Raw masked conversions expose hardware rounding, indefinite results and SAE.
use super::*;
use keel_ir::X86Family as F;

fn mnemonic(id: Intrinsic) -> EvexMnemonic {
    use Intrinsic::*;
    match id {
        X86Avx512Vcvtdq2ps => EvexMnemonic::Vcvtdq2ps,
        X86Avx512Vcvtudq2ps => EvexMnemonic::Vcvtudq2ps,
        X86Avx512Vcvtdq2pd => EvexMnemonic::Vcvtdq2pd,
        X86Avx512Vcvtudq2pd => EvexMnemonic::Vcvtudq2pd,
        X86Avx512Vcvtps2dq => EvexMnemonic::Vcvtps2dq,
        X86Avx512Vcvtps2udq => EvexMnemonic::Vcvtps2udq,
        X86Avx512Vcvttps2dq => EvexMnemonic::Vcvttps2dq,
        X86Avx512Vcvttps2udq => EvexMnemonic::Vcvttps2udq,
        X86Avx512Vcvtpd2dq => EvexMnemonic::Vcvtpd2dq,
        X86Avx512Vcvtpd2udq => EvexMnemonic::Vcvtpd2udq,
        X86Avx512Vcvttpd2dq => EvexMnemonic::Vcvttpd2dq,
        X86Avx512Vcvttpd2udq => EvexMnemonic::Vcvttpd2udq,
        X86Avx512Vcvtps2pd => EvexMnemonic::Vcvtps2pd,
        X86Avx512Vcvtpd2ps => EvexMnemonic::Vcvtpd2ps,
        X86Avx512Vcvtph2ps => EvexMnemonic::Vcvtph2ps,
        X86Avx512Vcvtps2ph => EvexMnemonic::Vcvtps2ph,
        _ => unreachable!("AVX512F conversion intrinsic"),
    }
}
use keel_asm_ir::x86::evex::{EvexOpcode, Rounding};

fn controls(
    func: &Function,
    id: Intrinsic,
    args: &[Value],
) -> (EvexMnemonic, Option<Rounding>, Option<i64>) {
    let control = || iconst(func, args[3]).expect("validated conversion control");
    match id.x86_family() {
        Some(F::Avx512DqConvert) => {
            let (name, width, _, _) = id
                .x86_avx512_dq_convert()
                .expect("DQ conversion descriptor");
            let rounding = (width == 512)
                .then(control)
                .filter(|&bits| bits != 4)
                .map(|bits| {
                    if name.mnemonic().starts_with("vcvtt") {
                        Rounding::Sae
                    } else {
                        avx512_mask::rounding_from_bits(bits & 3)
                    }
                });
            (name, rounding, None)
        }
        Some(F::Avx512VlConvert) => {
            let (name, _, _, _) = id
                .x86_avx512_vl_convert()
                .expect("VL conversion descriptor");
            // Bits 3..7 are ignored by the instruction, not SAE decorators.
            (name, None, (name == EvexMnemonic::Vcvtps2ph).then(control))
        }
        _ => {
            use Intrinsic::*;
            let bits = control();
            let rounding = (bits & 8 != 0).then(|| {
                if matches!(
                    id,
                    X86Avx512Vcvtdq2ps
                        | X86Avx512Vcvtudq2ps
                        | X86Avx512Vcvtps2dq
                        | X86Avx512Vcvtps2udq
                        | X86Avx512Vcvtpd2dq
                        | X86Avx512Vcvtpd2udq
                        | X86Avx512Vcvtpd2ps
                ) {
                    avx512_mask::rounding_from_bits(bits & 3)
                } else {
                    Rounding::Sae
                }
            });
            (
                mnemonic(id),
                rounding,
                (id == X86Avx512Vcvtps2ph).then_some(bits & 7),
            )
        }
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_convert(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        self.avx512_stage_vector(args[2], FS1);
        self.avx512_stage_vector(args[0], FS0);
        self.avx512_stage_mask(args[1]);
        let (name, rounding, immediate) = controls(self.func, id, args);
        let mut opcode = EvexOpcode::new(name);
        opcode.options.mask = Some(1);
        opcode.options.rounding = rounding;
        let output = self.ty(args[0]);
        let dest = asm_arg(simd(FS0, output));
        let source = asm_arg(simd(FS1, self.ty(args[2])));
        if let Some(imm) = immediate {
            self.emit(Opcode::Evex(opcode), [dest, source, asm_arg(imm)]);
        } else {
            self.emit(Opcode::Evex(opcode), [dest, source]);
        }
        self.def_vector_from_fs0(result, output);
    }
}
