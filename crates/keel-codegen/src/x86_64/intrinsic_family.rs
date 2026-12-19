//! One exhaustive dispatch per x86 intrinsic family. Every [`X86Family`]
//! variant needs a validation arm and a lowering arm, so a new family
//! does not compile until it has both. The target-independent intrinsics
//! (libc memory calls, stack and frame access, `va_start`) are lowered
//! here too.
use super::*;
use keel_ir::X86Family;
use keel_ir::X86Family as F;

pub(super) fn args_match(func: &Function, args: &[Value], params: &[Type]) -> bool {
    args_have_types(args, params, |value| func.value_type(value))
}

pub(super) fn resolved_args_match(func: &Function, args: &[Value], params: &[Type]) -> bool {
    args_have_types(args, params, |value| func.value_type(func.resolve(value)))
}

fn args_have_types(args: &[Value], params: &[Type], type_of: impl Fn(Value) -> Type) -> bool {
    args.len() == params.len()
        && args
            .iter()
            .zip(params)
            .all(|(&arg, &ty)| type_of(arg) == ty)
}

/// Target f, operand types and immediate ranges, checked before
/// frame planning so an unsupported intrinsic fails with a message.
pub(super) fn validate(
    family: X86Family,
    func: &Function,
    id: Intrinsic,
    args: &[Value],
    f: keel_asm_ir::x86::Features,
) -> Result<(), String> {
    let controls = || {
        id.check_x86_codegen_controls(|index| args.get(index).and_then(|&v| iconst(func, v)))
            .map_err(str::to_owned)
    };
    let width_enabled = |bytes| bytes >= 64 || f.avx512vl;
    let bw_enabled = |bytes| f.avx512bw && width_enabled(bytes);
    let dq_enabled = |bytes| f.avx512dq && width_enabled(bytes);
    let avx512 = |enabled: bool, feature_error, signature_error| {
        if !f.avx512f || !enabled {
            return Err(feature_error);
        }
        let params = id.info().params;
        // These families check the argument types before resolving SSA aliases.
        let signature_matches = match family {
            F::Avx512Convert | F::Avx512Fma | F::Avx512Indexed => args_match(func, args, params),
            _ => resolved_args_match(func, args, params),
        };
        if !signature_matches {
            return Err(signature_error);
        }
        Ok(())
    };
    match family {
        F::Aes => {
            if !f.aes {
                return Err(format!("{id} requires AES"));
            }
            let params = id.info().params;
            if !resolved_args_match(func, args, params) {
                return Err(format!("{id} operand types or arity mismatch"));
            }
        }
        F::Avx512BwConvert => {
            let d = id
                .x86_avx512_bw_convert()
                .expect("BW conversion descriptor");
            avx512(
                bw_enabled(u32::from(d.encoded_bits / 8)),
                "BW conversions require AVX512F plus AVX512BW; encoded 128/256-bit forms require AVX512VL",
                "AVX512BW conversion signature mismatch",
            )?;
        }
        F::Avx512BwCore => {
            let d = id.x86_avx512_bw_core().expect("BW core descriptor");
            avx512(
                bw_enabled(d.vector.bytes()),
                "byte/word operations require AVX512F plus AVX512BW, and narrow forms require AVX512VL",
                "AVX512BW core signature mismatch",
            )?;
        }
        F::Avx512BwMask => {
            let d = id.x86_avx512_bw_mask().expect("BW mask descriptor");
            avx512(
                bw_enabled(d.vector.bytes()),
                "BW mask operations require AVX512F plus AVX512BW, and narrow forms require AVX512VL",
                "AVX512BW mask signature mismatch",
            )?;
        }
        F::Avx512BwMaskAlu => avx512(
            f.avx512bw,
            "BW mask algebra requires AVX512F+BW",
            "BW mask algebra signature mismatch",
        )?,
        F::Avx512BwMisc => {
            let d = id
                .x86_avx512_bw_misc()
                .expect("BW miscellaneous descriptor");
            avx512(
                bw_enabled(d.result.bytes()),
                "BW miscellaneous operations require F+BW; narrow forms also require VL",
                "BW miscellaneous signature mismatch",
            )?;
        }
        F::Avx512BwMul => {
            let d = id.x86_avx512_bw_mul().expect("BW multiply descriptor");
            avx512(
                bw_enabled(d.result.bytes()),
                "BW multiply and average operations require AVX512F plus AVX512BW, and narrow forms require AVX512VL",
                "AVX512BW multiply signature mismatch",
            )?;
        }
        F::Avx512BwPack => {
            let d = id.x86_avx512_bw_pack().expect("BW pack/unpack descriptor");
            avx512(
                bw_enabled(d.result.bytes()),
                "BW pack and unpack operations require AVX512F plus AVX512BW, and narrow forms require AVX512VL",
                "AVX512BW pack/unpack signature mismatch",
            )?;
        }
        F::Avx512BwPermute => {
            let d = id
                .x86_avx512_bw_permute()
                .expect("BW permutation descriptor");
            avx512(
                bw_enabled(d.vector.bytes()),
                "BW permutations require AVX512F plus AVX512BW, and narrow forms require AVX512VL",
                "BW permutation signature mismatch",
            )?;
        }
        F::Avx512BwShift => {
            let d = id.x86_avx512_bw_shift().expect("BW shift descriptor");
            avx512(
                bw_enabled(d.vector.bytes()),
                "BW word shifts require AVX512F plus AVX512BW, and narrow forms require AVX512VL",
                "AVX512BW word-shift signature mismatch",
            )?;
        }
        F::Avx512Convert => avx512(
            true,
            "AVX512 conversion requires AVX512F",
            "AVX512 conversion signature mismatch",
        )?,
        F::Avx512DqBridge => {
            let (_, shape) = id
                .x86_avx512_dq_bridge()
                .expect("DQ mask bridge descriptor");
            avx512(
                dq_enabled(shape.bytes()),
                "DQ mask bridge requires AVX512F+DQ and narrow forms require AVX512VL",
                "DQ mask bridge signature mismatch",
            )?;
        }
        F::Avx512DqConvert => {
            let (_, width, _, _) = id
                .x86_avx512_dq_convert()
                .expect("DQ conversion descriptor");
            avx512(
                dq_enabled(u32::from(width / 8)),
                "qword/FP conversion requires AVX512F+DQ and narrow forms require AVX512VL",
                "DQ conversion signature mismatch",
            )?;
        }
        F::Avx512DqLane => {
            let d = id.x86_avx512_dq_lane().expect("DQ lane descriptor");
            avx512(
                dq_enabled(u32::from(d.width / 8)),
                "DQ lane operation requires AVX512F+DQ and narrow encodings require AVX512VL",
                "DQ lane intrinsic signature mismatch",
            )?;
        }
        F::Avx512DqMaskAlu => avx512(
            f.avx512dq,
            "DQ mask algebra requires AVX512F+DQ",
            "DQ mask algebra signature mismatch",
        )?,
        F::Avx512DqSpecial => {
            let d = id.x86_avx512_dq_special().expect("DQ special descriptor");
            avx512(
                f.avx512dq && (d.scalar || width_enabled(d.vector.bytes())),
                "DQ floating special requires F+DQ and narrow packed forms require VL",
                "DQ special signature mismatch",
            )?;
        }
        F::Avx512Fma => avx512(
            f.avx512vl || id.x86_avx512_vl_fma().is_none(),
            "packed AVX512 FMA requires AVX512F and narrow forms require AVX512VL",
            "packed AVX512 FMA signature mismatch",
        )?,
        F::Avx512Indexed => avx512(
            f.avx512vl || id.x86_avx512_vl_indexed().is_none(),
            "AVX512 indexed memory requires AVX512F and narrow forms require AVX512VL",
            "AVX512 indexed memory signature mismatch",
        )?,
        F::Avx512Integer => avx512(
            true,
            "AVX512 integer intrinsic requires AVX512F",
            "AVX512 integer intrinsic signature mismatch",
        )?,
        F::Avx512IntegerConvert => avx512(
            true,
            "integer conversion intrinsic requires AVX512F",
            "AVX512 integer conversion signature mismatch",
        )?,
        F::Avx512Lane => avx512(
            true,
            "AVX512 lane intrinsic requires AVX512F",
            "AVX512 lane intrinsic signature mismatch",
        )?,
        F::Avx512Mask => {
            let enabled = f.avx512vl
                || !(id.is_x86_avx512_vl_core()
                    || id.x86_avx512_vl_float_arithmetic().is_some()
                    || id.x86_avx512_vl_integer_move().is_some());
            if f.avx512f && enabled {
                if id
                    .x86_avx512_dq_opcode()
                    .is_some_and(|(_, shape)| !dq_enabled(shape.bytes()))
                {
                    return Err(
                        "DQ vector operation requires AVX512DQ and narrow forms require AVX512VL"
                            .into(),
                    );
                }
                if id
                    .x86_avx512_cd()
                    .is_some_and(|(_, shape)| !f.avx512cd || !width_enabled(shape.bytes()))
                {
                    return Err(
                        "CD vector operation requires AVX512CD and narrow forms require AVX512VL"
                            .into(),
                    );
                }
            }
            avx512(
                enabled,
                "masked vector operation requires AVX512F and, for 128/256-bit packed forms, AVX512VL",
                "AVX512 mask intrinsic signature mismatch",
            )?;
        }
        F::Avx512MaskAlu => avx512(
            true,
            "word mask intrinsic requires AVX512F",
            "word mask intrinsic signature mismatch",
        )?,
        F::Avx512Pack => avx512(
            f.avx512vl || id.x86_avx512_vl_pack().is_none(),
            "AVX512 compression/expansion requires AVX512F and narrow forms require AVX512VL",
            "AVX512 compression/expansion signature mismatch",
        )?,
        F::Avx512Packed => avx512(
            true,
            "packed AVX512 operation requires AVX512F",
            "packed AVX512 signature mismatch",
        )?,
        F::Avx512Permute => avx512(
            f.avx512vl || id.x86_avx512_vl_permute().is_none(),
            "AVX512 permutation requires AVX512F and narrow forms require AVX512VL",
            "AVX512 permutation signature mismatch",
        )?,
        F::Avx512Scalar => avx512(
            true,
            "scalar EVEX operation requires AVX512F",
            "scalar EVEX signature mismatch",
        )?,
        F::Avx512ScalarConvert => avx512(
            true,
            "scalar EVEX conversion/flags require AVX512F",
            "scalar EVEX conversion/flag signature mismatch",
        )?,
        F::Avx512ScalarFma => avx512(
            true,
            "scalar AVX512 FMA requires AVX512F",
            "scalar AVX512 FMA signature mismatch",
        )?,
        F::Avx512ScalarMove => avx512(
            true,
            "scalar EVEX move requires AVX512F",
            "scalar EVEX move signature mismatch",
        )?,
        F::Avx512Special => avx512(
            f.avx512vl || id.x86_avx512_vl_special().is_none(),
            "AVX512 floating special requires AVX512F and narrow forms require AVX512VL",
            "AVX512 floating special signature mismatch",
        )?,
        F::Avx512VlConvert => avx512(
            f.avx512vl,
            "narrow conversion requires AVX512F and AVX512VL",
            "AVX512VL conversion signature mismatch",
        )?,
        F::Avx512VlInteger => avx512(
            f.avx512vl,
            "VL integer operation requires AVX512F plus AVX512VL",
            "VL integer signature mismatch",
        )?,
        F::Avx512VlLane => avx512(
            f.avx512vl,
            "VL lane operation requires AVX512F plus AVX512VL",
            "VL lane signature mismatch",
        )?,
        F::Avx512VlNarrow => avx512(
            f.avx512vl,
            "VL narrowing conversions require AVX512F plus AVX512VL",
            "VL narrowing conversion signature mismatch",
        )?,
        F::Avx512VlShift => avx512(
            f.avx512vl,
            "VL dword/qword shifts and rotations require AVX512F plus AVX512VL",
            "AVX512VL shift signature mismatch",
        )?,
        F::Avx512VlWiden => avx512(
            f.avx512vl,
            "VL widening requires AVX512F plus AVX512VL",
            "VL widening signature mismatch",
        )?,
        F::Bmi => {
            let bmi1 = matches!(id, Intrinsic::X86Bmi1Bextr32 | Intrinsic::X86Bmi1Bextr64);
            if !(if bmi1 { f.bmi1 } else { f.bmi2 }) {
                return Err(format!("{id} requires BMI{}", if bmi1 { 1 } else { 2 }));
            }
        }
        F::ByteMaskStore => {
            if id == Intrinsic::X86AvxVmaskmovdqu && !f.avx {
                return Err(format!("{id} requires AVX"));
            }
        }
        F::ByteShuffle => {
            let enabled = match id {
                Intrinsic::X86Ssse3Pshufb128 => f.ssse3,
                Intrinsic::X86AvxVpshufb128 => f.avx,
                Intrinsic::X86Avx2Vpshufb256 => f.avx && f.avx2,
                _ => unreachable!(),
            };
            if !enabled {
                return Err(format!("{id} requires its SSSE3/AVX/AVX2 feature"));
            }
        }
        F::CacheStream => {
            let name = id.info().name;
            if id == Intrinsic::X86Clflush && !f.clflush {
                return Err(format!("{id} requires CLFSH (+clflush)"));
            }
            if name.starts_with("x86_avx2_") && !(f.avx && f.avx2) {
                return Err(format!("{id} requires AVX2"));
            }
            if name.starts_with("x86_avx_") && !f.avx {
                return Err(format!("{id} requires AVX"));
            }
            if id == Intrinsic::X86Sse41Movntdqa128 && !f.sse41 {
                return Err(format!("{id} requires SSE4.1"));
            }
        }
        F::CpuControl => {
            if id == Intrinsic::X86Xgetbv0 && !(f.xsave && f.osxsave) {
                return Err(format!("{id} requires XSAVE and OSXSAVE"));
            }
        }
        F::Crc32 => {
            if !f.sse42 {
                return Err(format!("{id} requires SSE4.2"));
            }
        }
        F::Cx16 => {
            if !f.cx16 {
                return Err(format!("{id} requires CX16"));
            }
        }
        F::Ml => {
            let code = id.x86_ml_opcode().unwrap();
            let info = id.info();
            if !resolved_args_match(func, args, info.params) {
                return Err(format!("invalid operands for {id}"));
            }
            let mut required = code.required_features();
            if matches!(code, Opcode::Evex(_)) && info.params[0].bytes() != Some(64) {
                required.avx512vl = true;
            }
            if !f.contains(required) {
                return Err(format!(
                    "{id} requires {}",
                    required.names().collect::<Vec<_>>().join(",")
                ));
            }
        }
        F::F16c => {
            if !(f.avx && f.f16c || f.avx512f && f.avx512vl) {
                return Err(
                    "half conversion requires AVX and F16C, or AVX512F and AVX512VL".into(),
                );
            }
        }
        F::FlagsState => {
            if !f.lahf_sahf {
                return Err(format!("{id} requires LAHF/SAHF"));
            }
        }
        F::FpCompare => {
            if !f.avx {
                return Err(format!("{id} requires AVX"));
            }
        }
        F::FpMisc => {
            if (id.is_x86_fp_misc() || id.is_x86_fp_horizontal_dot()) && !f.avx {
                return Err(format!("{id} requires AVX"));
            }
        }
        F::Gather => {
            if !(f.avx && f.avx2) {
                return Err("AVX2 gather requires AVX and AVX2 f".into());
            }
        }
        F::LegacyFpMisc => {
            if id.is_x86_legacy_fp_v2() {
                let sse3 = id.info().name.starts_with("x86_sse3_");
                if !(if sse3 { f.sse3 } else { f.sse41 }) {
                    return Err(format!(
                        "{id} requires {}",
                        if sse3 { "SSE3" } else { "SSE4.1" }
                    ));
                }
            }
        }
        F::MaskedMem => {
            let avx2 = id.info().name.starts_with("x86_avx2_");
            if !f.avx || avx2 && !f.avx2 {
                return Err(format!("{id} requires AVX{}", if avx2 { "2" } else { "" }));
            }
        }
        F::PackedPair => {
            if let Some((_, tier)) = id.x86_packed_pair() {
                let supported = match tier {
                    0 => true,
                    1 => f.ssse3,
                    2 => f.sse41,
                    3 => f.avx,
                    4 => f.avx && f.avx2,
                    _ => unreachable!(),
                };
                if !supported {
                    return Err(format!("{id} requires its SSSE3/SSE4.1/AVX/AVX2 feature"));
                }
            }
        }
        F::PackedSearch => {
            if let Some((_, tier, _)) = id.x86_packed_search()
                && !match tier {
                    2 => f.sse41,
                    3 => f.avx,
                    4 => f.avx && f.avx2,
                    _ => false,
                }
            {
                return Err(format!("{id} requires its SSE4.1/AVX/AVX2 feature"));
            }
        }
        F::PackedShift => {
            // Byte shifts report an invalid control before a missing feature.
            controls()?;
            let tier = id
                .x86_packed_shift()
                .map(|(_, _, tier)| tier)
                .or_else(|| id.x86_byte_shift().map(|(_, tier)| tier))
                .expect("packed shift descriptor");
            if (tier == 1 && !f.avx) || (tier == 2 && !(f.avx && f.avx2)) {
                return Err(format!("{id} requires its AVX/AVX2 feature"));
            }
            return Ok(());
        }
        F::Pclmul => pclmul::validate(func, id, args, f)?,
        F::PortIo => {
            if id.x86_port_io().is_some() && !args_match(func, args, id.info().params) {
                return Err("port I/O operand types or arity mismatch".into());
            }
        }
        F::PureBits => {
            if id.is_x86_pure_bits() {
                let avx2 = id.info().name.starts_with("x86_avx2_");
                if !f.avx || avx2 && !f.avx2 {
                    return Err(format!("{id} requires AVX{}", if avx2 { "2" } else { "" }));
                }
            }
            if id.is_x86_legacy_ptest() && !f.sse41 {
                return Err(format!("{id} requires SSE4.1"));
            }
        }
        F::RawFma => {
            if !f.avx || !f.fma {
                return Err(format!("{id} requires AVX+FMA"));
            }
        }
        F::RawFpConvert => {
            if !f.avx {
                return Err(format!("{id} requires AVX"));
            }
        }
        F::RflagsSwap => {
            return Err(raw_rflags::SWAP_BLOCKER.into());
        }
        F::Sha256 => {
            if !f.sha {
                return Err(format!("{id} requires SHA"));
            }
            if !resolved_args_match(func, args, id.info().params) {
                return Err(format!("{id} operand types or arity mismatch"));
            }
        }
        F::SignBlend => {
            let (_, tier) = id.x86_sign_blend().expect("sign blend descriptor");
            if !match tier {
                0 => f.sse41,
                1 => f.avx,
                2 => f.avx && f.avx2,
                _ => false,
            } {
                return Err(format!("{id} requires its SSE4.1/AVX/AVX2 feature"));
            }
        }
        F::String => {
            if let Some((opcode, _, _)) = id.x86_string_info() {
                // The VEX forms; the SSE4.2 forms are V2 opcodes.
                let avx = matches!(opcode, Opcode::V3(_));
                if !(if avx { f.avx } else { f.sse42 }) {
                    return Err(format!(
                        "{id} requires {}",
                        if avx { "AVX" } else { "SSE4.2" }
                    ));
                }
            }
        }
        F::Vzeroall => {
            if !f.avx {
                return Err("VZEROALL requires AVX".into());
            }
        }
        F::X87Numerical => {
            if id.is_x86_x87_fisttp() && !f.sse3 {
                return Err(format!("{id} requires SSE3"));
            }
        }
        F::X87Region => {
            let control = iconst(func, args[1])
                .and_then(keel_ir::x87_region_control)
                .ok_or("x87 region control must be a valid iconst.i32")?;
            if control.0.opcode == op::FISTTP && !f.sse3 {
                return Err("x87 region FISTTP requires SSE3".into());
            }
        }
        F::Xstate => {
            if !(f.xsave && f.osxsave) {
                return Err(format!("{id} requires XSAVE and OSXSAVE"));
            }
        }
        F::DescriptorQuery
        | F::Fxstate
        | F::LegacyRawFpConvert
        | F::LegacyX87Image
        | F::MmxValueConvert
        | F::MxcsrAccess
        | F::OwnedX87Stack
        | F::RawDiv
        | F::RflagsRead
        | F::SelectorQuery
        | F::StringPortIo
        | F::System
        | F::X87State => {}
    }
    controls()
}

impl FunctionCompiler<'_> {
    pub(super) fn x86_intrinsic(
        &mut self,
        inst: Inst,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let family = id.x86_family().expect("an x86 intrinsic");
        match family {
            F::Aes => self.native_aes(id, args, result),
            F::Avx512BwCore => self.native_avx512_bw(id, args, result),
            F::Avx512BwMask => self.native_avx512_bw_mask(id, args, result),
            F::Avx512BwMisc => self.native_avx512_bw_misc(id, args, result),
            F::Avx512BwMul | F::Avx512BwPack => self.native_avx512_bw_binary(id, args, result),
            F::Avx512BwPermute => self.native_avx512_bw_permute(id, args, result),
            F::Avx512BwShift | F::Avx512VlShift => self.native_avx512_shift(id, args, result),
            F::Avx512Convert | F::Avx512DqConvert | F::Avx512VlConvert => {
                self.native_avx512_convert(id, args, result)
            }
            F::Avx512DqBridge => self.native_avx512_dq_bridge(id, args, result),
            F::Avx512DqSpecial => self.native_avx512_dq_special(id, args, result),
            F::Avx512Fma => self.native_avx512_fma(id, args, result),
            F::Avx512Indexed => self.native_avx512_indexed(id, args, result),
            F::Avx512Integer => self.native_avx512_integer_intrinsic(id, args, result),
            F::Avx512IntegerConvert | F::Avx512BwConvert | F::Avx512VlNarrow => {
                self.native_avx512_integer_convert(id, args, result)
            }
            F::Avx512Lane | F::Avx512DqLane | F::Avx512VlLane => {
                self.native_avx512_lane(id, args, result)
            }
            F::Avx512Mask => self.native_avx512_mask(id, args, result),
            F::Avx512MaskAlu | F::Avx512BwMaskAlu | F::Avx512DqMaskAlu => {
                self.native_avx512_mask_alu(id, args, result)
            }
            F::Avx512Pack => self.native_avx512_pack(id, args, result),
            F::Avx512Packed => self.native_avx512_packed(id, args, result),
            F::Avx512Permute => self.native_avx512_permute(id, args, result),
            F::Avx512Scalar => self.native_avx512_scalar(id, args, result),
            F::Avx512ScalarConvert => self.native_avx512_scalar_convert(id, args, result),
            F::Avx512ScalarFma => self.native_avx512_scalar_fma(id, args, result),
            F::Avx512ScalarMove => self.native_avx512_scalar_move(id, args, result),
            F::Avx512Special => self.native_avx512_special(id, args, result),
            F::Avx512VlInteger => self.native_avx512_vl_integer(id, args, result),
            F::Avx512VlWiden => self.native_avx512_vl_widen(id, args, result),
            F::Bmi => self.native_bmi(id, args, result),
            F::ByteMaskStore => self.native_byte_mask_store(id, args),
            F::ByteShuffle => self.native_byte_shuffle(id, args, result),
            F::CacheStream => self.native_cache_stream(id, args, result),
            F::CpuControl => self.native_cpu_control(id, args, result),
            F::Crc32 => self.native_crc32(args, result),
            F::Cx16 => self.native_cx16(args, result),
            F::DescriptorQuery => self.native_descriptor_query(id, args, result),
            F::Ml => {
                let code = id.x86_ml_opcode().unwrap();
                let ty = id.info().returns[0];
                let dst = asm_arg(simd(FS0, ty));
                if args.len() == 3 {
                    self.avx512_stage_vector(args[0], FS0);
                }
                let sources = &args[args.len().saturating_sub(2)..];
                self.avx512_stage_vector(sources[0], FS1);
                let a = asm_arg(simd(FS1, self.ty(sources[0])));
                if let Some(&arg) = sources.get(1) {
                    self.avx512_stage_vector(arg, FS2);
                    self.emit(code, [dst, a, asm_arg(simd(FS2, self.ty(arg)))]);
                } else {
                    self.emit(code, [dst, a]);
                }
                self.def_vector_from_fs0(result, ty);
            }
            F::F16c => self.native_f16c(id, args, result),
            F::FlagsState => self.native_flags_state(id, args, result),
            F::FpCompare => self.native_fp_compare(id, args, result),
            F::FpMisc => self.native_fp_misc(id, args, result),
            F::Fxstate => self.native_fxstate(id, args),
            F::Gather => self.native_gather(id, args, result),
            F::LegacyFpMisc => self.native_legacy_fp_misc(id, args, result),
            F::LegacyX87Image => self.native_legacy_x87_image(id, args),
            F::MaskedMem => self.native_masked_mem(id, args, result),
            F::MmxValueConvert => self.native_mmx_value_convert(id, args, result),
            F::MxcsrAccess => self.native_mxcsr_access(id, args, result),
            F::OwnedX87Stack => self.native_owned_x87_stack(id),
            F::PackedPair => self.native_packed_pair(id, args, result),
            F::PackedSearch => self.native_packed_search(id, args, result),
            F::PackedShift => self.native_packed_shift(id, args, result),
            F::Pclmul => self.native_pclmul(id, args, result),
            F::PortIo => self.native_port_io(id, args, result),
            F::PureBits => self.native_pure_bits(id, args, result),
            F::RawDiv => self.native_raw_div(inst, id, args),
            F::RawFma => self.native_raw_fma(id, args, result),
            F::LegacyRawFpConvert | F::RawFpConvert => self.native_raw_fp_convert(id, args, result),
            F::RflagsRead => self.native_rflags_read(result),
            F::RflagsSwap => unreachable!("validation rejects {id}"),
            F::SelectorQuery => self.native_selector_query(inst, id, args),
            F::Sha256 => self.native_sha256(id, args, result),
            F::SignBlend => self.native_sign_blend(id, args, result),
            F::String => self.native_string(id, args, result),
            F::StringPortIo => self.native_string_port_io(inst, id, args),
            F::System => self.native_generated_system(id, args, result),
            F::Vzeroall => {
                self.emit(op::VZEROALL, []);
            }
            F::X87Numerical => self.native_x87_numerical(inst, id, args),
            F::X87Region => self.native_x87_region(inst, args),
            F::X87State => self.native_x87_state(id, args, result),
            F::Xstate => self.native_xstate(id, args),
        }
    }

    /// Lowers an intrinsic: an x86 one by its family, the others here.
    fn move_memory_args(&mut self, args: &[Value], immediates: [Option<Value>; 3]) {
        let registers = [RDI, sysv::RSI, RDX];
        let moves: Vec<_> = registers
            .into_iter()
            .zip(args.iter().zip(immediates))
            .filter(|(_, (_, immediate))| immediate.is_none())
            .map(|(register, (&arg, _))| (Loc::Reg(register), self.loc(arg)))
            .collect();
        // Move live sources before an immediate can overwrite one of them.
        self.parallel_copy(&moves);
        for (register, value) in registers.into_iter().zip(immediates) {
            let Some(value) = value else { continue };
            let ValueDef::Result(source, _) = self.func.value_def(value) else {
                unreachable!("planned immediate")
            };
            match *self.func.inst_data(source) {
                InstData::Iconst { ty, imm } => self.materialize(register, imm, ty),
                InstData::SymbolAddr { symbol } => self.materialize_symbol(register, symbol),
                _ => unreachable!("planned immediate"),
            }
        }
    }

    pub(super) fn intrinsic(
        &mut self,
        inst: Inst,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        if id.is_x86_target() {
            return self.x86_intrinsic(inst, id, args, result);
        }
        match id {
            keel_ir::x86_intrinsics!() => unreachable!("dispatched x86 intrinsic"),
            Intrinsic::Aarch64Sha256h
            | Intrinsic::Aarch64Sha256h2
            | Intrinsic::Aarch64Sha256su0
            | Intrinsic::Aarch64Sha256su1 => unreachable!("rejected AArch64 intrinsic"),
            // The libc functions take the same arguments in the same
            // order. memset's `int c` only uses its low byte, so the
            // unspecified upper bits of the i8 are harmless.
            Intrinsic::Memcpy | Intrinsic::Memmove | Intrinsic::Memset | Intrinsic::Memcmp => {
                if let Some(immediates) = self.size_immediates.memory_args.get(&inst).copied() {
                    self.move_memory_args(args, immediates);
                } else {
                    let sig = keel_ir::Signature {
                        params: id.info().params.iter().map(|&t| AbiParam::new(t)).collect(),
                        returns: id
                            .info()
                            .returns
                            .iter()
                            .map(|&t| AbiParam::new(t))
                            .collect(),
                        cc: CallConv::C,
                        x86_vector_abi: None,
                        variadic: false,
                        returns_twice: false,
                    };
                    self.move_args(&args.to_vec().into(), &sig, None, false);
                }
                self.emit(
                    Opcode::Call,
                    [asm_arg(symbol_address(&id.to_string(), Modifier::Plt))],
                );
                if id == Intrinsic::Memcmp {
                    self.call_result(result, None);
                }
            }
            // What clang emits for __builtin_debugtrap; a debugger can
            // continue past it.
            Intrinsic::Debugtrap => self.emit(Opcode::Int3, []),
            // Round up to keep rsp aligned for the frame; the memory starts
            // above the outgoing arguments, which stay at rsp.
            Intrinsic::StackAlloc => {
                let size = self.use_reg(args[0], S0);
                self.emit(
                    Opcode::Lea,
                    [
                        asm_arg(r64(0)),
                        asm_arg(memory(r64(size), (self.frame_align - 1) as i128)),
                    ],
                );
                self.emit(
                    Opcode::And,
                    [asm_arg(r64(0)), asm_arg(-(self.frame_align as i128))],
                );
                self.emit(Opcode::Sub, [asm_arg(r64(4)), asm_arg(r64(0))]);
                let d = self.def_reg(result);
                self.emit(
                    Opcode::Lea,
                    [
                        asm_arg(r64(d)),
                        asm_arg(memory(r64(4), (self.outgoing) as i128)),
                    ],
                );
                self.def_done(result, d);
            }
            Intrinsic::StackSave => {
                let d = self.def_reg(result);
                self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(4))]);
                self.def_done(result, d);
            }
            // Lifetime markers constrain IR transformations but change no runtime state.
            Intrinsic::LifetimeStart | Intrinsic::LifetimeEnd => {}
            Intrinsic::StackRestore => {
                let mark = self.use_reg(args[0], S0);
                self.emit(Opcode::Mov, [asm_arg(r64(4)), asm_arg(r64(mark))]);
            }
            // Where the prologue points rbp: the saved rbp, with the
            // return address above it.
            Intrinsic::FrameAddress => {
                let d = self.def_reg(result);
                self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(5))]);
                self.def_done(result, d);
            }
            // SysV's va_list: the offsets of the next general and vector
            // register in the save area (vector registers are 16 bytes,
            // after the 48 of the general ones), the next stack argument
            // and the save area.
            Intrinsic::VaStart => {
                let p = self.use_reg(args[0], S1);
                let p = r64(p);
                let (ints, floats) = (self.named.ints, self.named.floats);
                self.emit(
                    Opcode::Mov,
                    [
                        asm_arg(sized(memory(p, 0), 32)),
                        asm_arg(8 * u32::from(ints)),
                    ],
                );
                self.emit(
                    Opcode::Mov,
                    [
                        asm_arg(sized(memory(p, 4i128), 32)),
                        asm_arg(if self.func.attrs.x86_no_sse {
                            176
                        } else {
                            48 + 16 * u32::from(floats)
                        }),
                    ],
                );
                self.emit(
                    Opcode::Lea,
                    [
                        asm_arg(r64(0)),
                        asm_arg(self.incoming_stack(self.named.stack)),
                    ],
                );
                self.emit(
                    Opcode::Mov,
                    [asm_arg(sized(memory(p, 8i128), 64)), asm_arg(r64(0))],
                );
                let save = self.frame(self.reg_save.expect("a variadic function"));
                self.emit(Opcode::Lea, [asm_arg(r64(0)), asm_arg(save)]);
                self.emit(
                    Opcode::Mov,
                    [asm_arg(sized(memory(p, 16i128), 64)), asm_arg(r64(0))],
                );
            }
        }
    }
}
