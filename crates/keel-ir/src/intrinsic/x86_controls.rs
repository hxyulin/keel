//! Literal operand contracts shared by the IR verifier and x86 codegen.
use super::{
    Intrinsic, X86Avx512BwMaskAluKind, X86Avx512BwMaskKind, X86Avx512BwMiscKind,
    X86Avx512BwShiftKind, X86Avx512DqMaskAluKind, X86Avx512VlShiftKind, X86Family as F,
};
use crate::Type;
use keel_asm_ir::x86::EvexMnemonic;

impl Intrinsic {
    pub(crate) fn verify_x86_controls(
        self,
        literal: impl FnMut(usize, Type) -> Option<i64>,
        mut report: impl FnMut(&'static str),
    ) {
        self.check_x86_controls(literal, false, |message| {
            report(message);
            Ok(())
        })
        .expect("the verifier collects all control errors");
    }

    /// Check x86 control values using the backend's integer literal reader.
    #[doc(hidden)]
    pub fn check_x86_codegen_controls(
        self,
        mut literal: impl FnMut(usize) -> Option<i64>,
    ) -> Result<(), &'static str> {
        self.check_x86_controls(|index, _| literal(index), true, Err)
    }

    fn check_x86_controls(
        self,
        mut literal: impl FnMut(usize, Type) -> Option<i64>,
        codegen: bool,
        mut report: impl FnMut(&'static str) -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        // Verifier and codegen callers may observe different diagnostic text.
        macro_rules! message {
            ($ir:expr) => {
                $ir
            };
            ($ir:expr, $target:expr) => {
                if codegen { $target } else { $ir }
            };
        }
        macro_rules! require {
            (@typed $ty:expr, $index:expr, $valid:expr; $ir:expr $(, $target:expr)?) => {
                if !literal($index, $ty).is_some_and($valid) {
                    report(message!($ir $(, $target)?))?;
                }
            };
            (@valid $index:expr, $valid:expr; $ir:expr $(, $target:expr)?) => {
                require!(@typed Type::I32, $index, $valid; $ir $(, $target)?)
            };
            ($index:expr, $max:expr; $ir:expr $(, $target:expr)?) => {
                require!(@valid $index, |value| (0..=$max).contains(&value); $ir $(, $target)?)
            };
        }

        let Some(family) = self.x86_family() else {
            return Ok(());
        };
        match family {
            F::Aes if self == Self::X86Aeskeygenassist128 => {
                require!(1, 255;
                    "AESKEYGENASSIST control must be iconst.i32 in0..255",
                    "AESKEYGENASSIST requires iconst.i32 in0..255");
            }
            F::PortIo
                if self
                    .x86_port_io()
                    .is_some_and(|(_, _, immediate)| immediate) =>
            {
                require!(@typed Type::I16, 0, |value| (0..=255).contains(&value);
                    "port I/O immediate requires iconst.i16 in0..=255");
            }
            F::PackedSearch if self.x86_packed_search().is_some_and(|(_, _, sad)| sad) => {
                require!(2, 255; "MPSADBW requires iconst.i32 in0..255");
            }
            F::PackedShift if self.x86_byte_shift().is_some() => {
                require!(1, 255; "packed byte shift requires iconst.i32 in0..255");
            }
            F::FpCompare => {
                require!(2, 31; "AVX compare predicate must be iconst.i32 in0..=31");
            }
            F::FpMisc if self.has_x86_round_control() => {
                require!(1, 15; "AVX round control must be iconst.i32 in0..=15");
            }
            F::FpMisc if self.has_x86_dot_control() => {
                require!(2, 255;
                    "AVX dot control must be iconst.i32 in 0..=255",
                    "AVX dot control must be iconst.i32 in0..=255");
            }
            F::LegacyFpMisc if self.is_x86_legacy_fp_compare() => {
                require!(2, 7; "legacy SSE compare predicate must be iconst.i32 in0..=7");
            }
            F::LegacyFpMisc => {
                if let Some((index, limit)) = self.x86_legacy_fp_v2_control() {
                    let error = match limit {
                        16 => "legacy FP control must be iconst.i32 in0..15",
                        256 => "legacy FP control must be iconst.i32 in0..255",
                        _ => unreachable!("SSE rounding and dot product control widths"),
                    };
                    require!(index, limit - 1; error);
                }
            }
            F::String => {
                if let Some((_, index, _)) = self.x86_string_info() {
                    require!(index, 255;
                        "packed string control must be iconst.i32 in 0..=255",
                        "packed string control must be iconst.i32 in0..=255");
                }
            }
            F::Pclmul => {
                require!(2, 255;
                    "PCLMULQDQ control must be iconst.i32 in 0..=255",
                    "PCLMULQDQ control must be iconst.i32 in0..=255");
            }
            F::F16c if self.has_f16c_rounding() => {
                require!(1, 7; "F16C rounding control must be iconst.i32 in0..=7");
            }
            F::Gather | F::Avx512Indexed => {
                require!(@valid 4, |value| matches!(value, 1 | 2 | 4 | 8);
                "indexed memory scale must be iconst.i32 in 1, 2, 4, 8",
                if family == F::Gather {
                    "AVX2 gather scale must be iconst.i32 in1,2,4,8"
                } else {
                    "indexed memory scale must be iconst.i32 in 1, 2, 4, 8"
                });
            }
            F::Avx512Special => {
                let (_, immediate, control) =
                    self.x86_avx512_special().expect("special descriptor");
                for index in immediate.into_iter().chain(control) {
                    require!(@valid index, |n| self.valid_x86_avx512_special_control(index, n);
                        "invalid AVX512 floating immediate or SAE/rounding control",
                        "invalid AVX512 floating special immediate or SAE/rounding control");
                }
            }
            F::Avx512DqSpecial => {
                let d = self.x86_avx512_dq_special().expect("DQ special descriptor");
                for index in Some(d.immediate).into_iter().chain(d.sae) {
                    require!(@valid index, |n| d.valid_control(index, n);
                        "invalid DQ floating-special immediate or SAE control",
                        "invalid DQ special immediate or SAE control");
                }
            }
            F::Avx512Lane => {
                if let Some((index, max)) = self.x86_avx512_lane_control() {
                    require!(index, max;
                        "AVX512 lane control must be constant in its instruction range",
                        "AVX512 lane control is not a constant in its instruction range");
                }
            }
            F::Avx512DqLane => {
                if let Some((index, max)) = self.x86_avx512_dq_lane().and_then(|d| d.control) {
                    require!(index, max;
                        "DQ lane immediate must be constant in its instruction range",
                        "DQ lane immediate must be a constant in its instruction range");
                }
            }
            F::Avx512VlLane => {
                if let Some(index) = self.x86_avx512_vl_lane().and_then(|d| d.control) {
                    require!(index, 1; "VL lane index must be a constant zero or one");
                }
            }
            F::Avx512BwMisc
                if self
                    .x86_avx512_bw_misc()
                    .is_some_and(|d| d.kind == X86Avx512BwMiscKind::Dbsad) =>
            {
                require!(4, 255; "BW DBSAD requires an imm8 constant in 0..=255", "BW DBSAD requires an imm8 constant");
            }
            F::Avx512BwMaskAlu
                if self
                    .x86_avx512_bw_mask_alu()
                    .is_some_and(|d| d.kind == X86Avx512BwMaskAluKind::Shift) =>
            {
                require!(1, 255; "BW mask shift requires a constant in 0..=255", "BW mask shift requires an imm8 constant");
            }
            F::Avx512DqMaskAlu
                if self
                    .x86_avx512_dq_mask_alu()
                    .is_some_and(|d| d.kind == X86Avx512DqMaskAluKind::Shift) =>
            {
                require!(1, 255; "DQ mask shift requires a constant in0..=255", "DQ byte shift requires an imm8 constant");
            }
            F::Avx512MaskAlu if self.has_x86_avx512_mask_shift_control() => {
                require!(1, 255;
                    "word mask shift control must be iconst.i32 in 0..=255",
                    "word mask shift control must be iconst.i32 in0..=255");
            }
            F::Avx512Integer | F::Avx512VlInteger => {
                if let Some(index) = self.x86_avx512_integer_control() {
                    require!(index, 255;
                    "AVX512 integer control must be iconst.i32 in 0..=255",
                    if family == F::Avx512Integer {
                        "AVX512 integer control must be iconst.i32 in0..=255"
                    } else {
                        "VL ternary truth table must be iconst.i32 in 0..=255"
                    });
                }
            }
            F::Avx512Packed => {
                if let Some(index) = self.x86_avx512_packed_control() {
                    require!(@valid index, |n| self.valid_x86_avx512_packed_control(n);
                        "invalid packed AVX512 SAE/rounding control");
                }
            }
            F::Avx512ScalarConvert => {
                let (_, index) = self.x86_avx512_scalar_convert().expect("scalar conversion");
                require!(@valid index, |n| self.valid_x86_avx512_scalar_convert_control(n);
                    "invalid scalar EVEX conversion/flag rounding or SAE control");
            }
            F::Avx512Scalar => {
                let (_, immediate, control) =
                    self.x86_avx512_scalar().expect("scalar EVEX descriptor");
                for index in immediate.into_iter().chain(control) {
                    require!(@valid index, |value| self.valid_x86_avx512_scalar_control(index, value);
                        "invalid scalar EVEX immediate or SAE/rounding control");
                }
            }
            F::Avx512Permute => {
                if let Some(index) = self
                    .x86_avx512_permute()
                    .and_then(|(_, kind)| kind.control_index())
                {
                    require!(index, 255; "AVX512 permutation control must be iconst.i32 in 0..=255");
                }
            }
            F::Avx512Fma | F::Avx512ScalarFma if self.x86_avx512_vl_fma().is_none() => {
                require!(@valid 5, |n| matches!(n, 4 | 8..=11); "AVX512 FMA control must be iconst.i32 4 or8..=11");
            }
            F::Avx512VlConvert
                if self
                    .x86_avx512_vl_convert()
                    .is_some_and(|(op, _, _, _)| op == EvexMnemonic::Vcvtps2ph) =>
            {
                require!(3, 255; "AVX512VL half conversion requires an imm8");
            }
            F::Avx512DqConvert
                if self
                    .x86_avx512_dq_convert()
                    .is_some_and(|(_, width, _, _)| width == 512) =>
            {
                require!(@valid 3, |n| self.valid_x86_avx512_dq_convert_control(n);
                    "invalid AVX512DQ conversion rounding/SAE control",
                    "invalid DQ conversion rounding/SAE control");
            }
            F::Avx512Convert => {
                require!(@valid 3, |n| self.valid_x86_avx512_convert_control(n);
                    "invalid AVX512 conversion rounding/SAE control");
            }
            F::Avx512Mask => {
                let name = self
                    .x86_avx512_mask_opcode()
                    .expect("masked vector opcode")
                    .mnemonic();
                let integer = name.starts_with("vpcmp");
                if integer || name.starts_with("vcmp") {
                    let arity = self.info().params.len();
                    let index = if arity == 3 { 2 } else { 3 };
                    let maximum = if integer { 7 } else { 31 };
                    let error = if index == 2 {
                        "AVX512 integer predicate must be iconst.i32 in0..=7"
                    } else if self.is_x86_avx512_vl_core() {
                        "invalid AVX512VL comparison predicate"
                    } else {
                        "AVX512 floating predicate must be iconst.i32 in0..=31"
                    };
                    require!(index, maximum; error, "AVX512 comparison requires a constant predicate in its declared range");
                    if arity == 5 {
                        require!(@valid 4, |n| matches!(n, 4 | 8); "AVX512 comparison SAE control must be iconst.i32 4 or 8");
                    }
                }
            }
            F::Avx512BwPermute => {
                if let Some(index) = self
                    .x86_avx512_bw_permute()
                    .and_then(|d| d.kind.control_index())
                {
                    require!(index, 255;
                        "BW shuffle control must be iconst.i32 in 0..=255",
                        "BW permutation control must be iconst.i32 in 0..=255");
                }
            }
            F::Avx512BwShift
                if self
                    .x86_avx512_bw_shift()
                    .is_some_and(|d| d.kind == X86Avx512BwShiftKind::Immediate) =>
            {
                require!(3, 255;
                    "AVX512 immediate shift or rotation count must be iconst.i32 in 0..=255",
                    "AVX512BW immediate word shift count must be iconst.i32 in 0..=255");
            }
            F::Avx512VlShift
                if self
                    .x86_avx512_vl_shift()
                    .is_some_and(|d| d.kind == X86Avx512VlShiftKind::Immediate) =>
            {
                require!(3, 255;
                    "AVX512 immediate shift or rotation count must be iconst.i32 in 0..=255",
                    "AVX512VL immediate shift or rotation count must be iconst.i32 in 0..=255");
            }
            F::Avx512BwMask
                if self
                    .x86_avx512_bw_mask()
                    .is_some_and(|d| d.kind == X86Avx512BwMaskKind::Compare) =>
            {
                require!(3, 7; "AVX512BW comparison predicate must be iconst.i32 in 0..=7");
            }
            _ => {}
        }
        Ok(())
    }
}
