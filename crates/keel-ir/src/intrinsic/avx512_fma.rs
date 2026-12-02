//! Signatures and exact opcodes for masked AVX-512 FMA forms.
use super::{Intrinsic, IntrinsicInfo};
use crate::{Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Encoding {
    PackedVl,
    Packed512,
    Scalar,
}

struct Form {
    opcode: EvexMnemonic,
    shape: VectorType,
    encoding: Encoding,
    info: IntrinsicInfo,
}

// Operands are merge, mask, a, b and c. The 512-bit and scalar encodings
// also take an embedded rounding control.
macro_rules! form {
    ($opcode:ident, $name:expr, $shape:ident, $encoding:ident, $mask:ident $(, $control:ident)?) => {
        &Form {
            opcode: EvexMnemonic::$opcode,
            shape: VectorType::$shape,
            encoding: Encoding::$encoding,
            info: IntrinsicInfo {
                name: $name,
                params: &[
                    Type::Vector(VectorType::$shape),
                    Type::$mask,
                    Type::Vector(VectorType::$shape),
                    Type::Vector(VectorType::$shape),
                    Type::Vector(VectorType::$shape),
                    $(Type::$control,)?
                ],
                returns: &[Type::Vector(VectorType::$shape)],
                pure: false,
            },
        }
    };
}

macro_rules! forms {
    (
        $(packed ($xmm:ident, $ymm:ident, $zmm:ident, $mask:ident) {
            $($packed:ident, $packed_name:literal => [$vl128:ident, $vl256:ident, $wide:ident $(,)?]),+ $(,)?
        })+
        $(scalar $scalar_shape:ident {
            $($scalar:ident, $scalar_name:literal => $narrow:ident),+ $(,)?
        })+
    ) => {
        fn descriptor(id: Intrinsic) -> Option<&'static Form> {
            Some(match id {
                $($(
                    Intrinsic::$vl128 => form!(
                        $packed, concat!("x86_avx512vl_", $packed_name, "128"), $xmm, PackedVl, I8
                    ),
                    Intrinsic::$vl256 => form!(
                        $packed, concat!("x86_avx512vl_", $packed_name, "256"), $ymm, PackedVl, I8
                    ),
                    Intrinsic::$wide => form!(
                        $packed, concat!("x86_avx512_", $packed_name), $zmm, Packed512, $mask, I32
                    ),
                )+)+
                $($(
                    Intrinsic::$narrow => form!(
                        $scalar, concat!("x86_avx512_", $scalar_name), $scalar_shape, Scalar, I8, I32
                    ),
                )+)+
                _ => return None,
            })
        }
    };
}

impl Intrinsic {
    /// Encoded FMA opcode and packed width, requiring AVX512F and AVX512VL.
    pub fn x86_avx512_vl_fma(self) -> Option<(EvexMnemonic, VectorType)> {
        let form = descriptor(self)?;
        (form.encoding == Encoding::PackedVl).then_some((form.opcode, form.shape))
    }

    /// Raw FMA operands retain their encoded positions, including NaN priority.
    /// 132 computes a*c+b, 213 computes b*a+c, and 231 computes b*c+a.
    /// Alternating add/sub families select their architectural lane signs.
    pub fn x86_avx512_fma_opcode(self) -> Option<EvexMnemonic> {
        let form = descriptor(self)?;
        (form.encoding != Encoding::Scalar).then_some(form.opcode)
    }

    /// Scalar FMA keeps encoded operand positions and destination-a upper lanes.
    pub fn x86_avx512_scalar_fma_opcode(self) -> Option<EvexMnemonic> {
        let form = descriptor(self)?;
        (form.encoding == Encoding::Scalar).then_some(form.opcode)
    }

    pub(super) fn avx512_fma_info(self) -> IntrinsicInfo {
        let form = descriptor(self).expect("AVX-512 FMA descriptor");
        let IntrinsicInfo {
            name,
            params,
            returns,
            pure,
        } = form.info;
        IntrinsicInfo {
            name,
            params,
            returns,
            pure,
        }
    }
}

forms! {
    packed (F32x4, F32x8, F32x16, I16) {
        Vfmadd132ps, "vfmadd132ps" => [
            X86Avx512VlVfmadd132ps128,
            X86Avx512VlVfmadd132ps256,
            X86Avx512Vfmadd132ps,
        ],
        Vfmadd213ps, "vfmadd213ps" => [
            X86Avx512VlVfmadd213ps128,
            X86Avx512VlVfmadd213ps256,
            X86Avx512Vfmadd213ps,
        ],
        Vfmadd231ps, "vfmadd231ps" => [
            X86Avx512VlVfmadd231ps128,
            X86Avx512VlVfmadd231ps256,
            X86Avx512Vfmadd231ps,
        ],
        Vfmsub132ps, "vfmsub132ps" => [
            X86Avx512VlVfmsub132ps128,
            X86Avx512VlVfmsub132ps256,
            X86Avx512Vfmsub132ps,
        ],
        Vfmsub213ps, "vfmsub213ps" => [
            X86Avx512VlVfmsub213ps128,
            X86Avx512VlVfmsub213ps256,
            X86Avx512Vfmsub213ps,
        ],
        Vfmsub231ps, "vfmsub231ps" => [
            X86Avx512VlVfmsub231ps128,
            X86Avx512VlVfmsub231ps256,
            X86Avx512Vfmsub231ps,
        ],
        Vfnmadd132ps, "vfnmadd132ps" => [
            X86Avx512VlVfnmadd132ps128,
            X86Avx512VlVfnmadd132ps256,
            X86Avx512Vfnmadd132ps,
        ],
        Vfnmadd213ps, "vfnmadd213ps" => [
            X86Avx512VlVfnmadd213ps128,
            X86Avx512VlVfnmadd213ps256,
            X86Avx512Vfnmadd213ps,
        ],
        Vfnmadd231ps, "vfnmadd231ps" => [
            X86Avx512VlVfnmadd231ps128,
            X86Avx512VlVfnmadd231ps256,
            X86Avx512Vfnmadd231ps,
        ],
        Vfnmsub132ps, "vfnmsub132ps" => [
            X86Avx512VlVfnmsub132ps128,
            X86Avx512VlVfnmsub132ps256,
            X86Avx512Vfnmsub132ps,
        ],
        Vfnmsub213ps, "vfnmsub213ps" => [
            X86Avx512VlVfnmsub213ps128,
            X86Avx512VlVfnmsub213ps256,
            X86Avx512Vfnmsub213ps,
        ],
        Vfnmsub231ps, "vfnmsub231ps" => [
            X86Avx512VlVfnmsub231ps128,
            X86Avx512VlVfnmsub231ps256,
            X86Avx512Vfnmsub231ps,
        ],
        Vfmaddsub132ps, "vfmaddsub132ps" => [
            X86Avx512VlVfmaddsub132ps128,
            X86Avx512VlVfmaddsub132ps256,
            X86Avx512Vfmaddsub132ps,
        ],
        Vfmaddsub213ps, "vfmaddsub213ps" => [
            X86Avx512VlVfmaddsub213ps128,
            X86Avx512VlVfmaddsub213ps256,
            X86Avx512Vfmaddsub213ps,
        ],
        Vfmaddsub231ps, "vfmaddsub231ps" => [
            X86Avx512VlVfmaddsub231ps128,
            X86Avx512VlVfmaddsub231ps256,
            X86Avx512Vfmaddsub231ps,
        ],
        Vfmsubadd132ps, "vfmsubadd132ps" => [
            X86Avx512VlVfmsubadd132ps128,
            X86Avx512VlVfmsubadd132ps256,
            X86Avx512Vfmsubadd132ps,
        ],
        Vfmsubadd213ps, "vfmsubadd213ps" => [
            X86Avx512VlVfmsubadd213ps128,
            X86Avx512VlVfmsubadd213ps256,
            X86Avx512Vfmsubadd213ps,
        ],
        Vfmsubadd231ps, "vfmsubadd231ps" => [
            X86Avx512VlVfmsubadd231ps128,
            X86Avx512VlVfmsubadd231ps256,
            X86Avx512Vfmsubadd231ps,
        ],
    }
    packed (F64x2, F64x4, F64x8, I8) {
        Vfmadd132pd, "vfmadd132pd" => [
            X86Avx512VlVfmadd132pd128,
            X86Avx512VlVfmadd132pd256,
            X86Avx512Vfmadd132pd,
        ],
        Vfmadd213pd, "vfmadd213pd" => [
            X86Avx512VlVfmadd213pd128,
            X86Avx512VlVfmadd213pd256,
            X86Avx512Vfmadd213pd,
        ],
        Vfmadd231pd, "vfmadd231pd" => [
            X86Avx512VlVfmadd231pd128,
            X86Avx512VlVfmadd231pd256,
            X86Avx512Vfmadd231pd,
        ],
        Vfmsub132pd, "vfmsub132pd" => [
            X86Avx512VlVfmsub132pd128,
            X86Avx512VlVfmsub132pd256,
            X86Avx512Vfmsub132pd,
        ],
        Vfmsub213pd, "vfmsub213pd" => [
            X86Avx512VlVfmsub213pd128,
            X86Avx512VlVfmsub213pd256,
            X86Avx512Vfmsub213pd,
        ],
        Vfmsub231pd, "vfmsub231pd" => [
            X86Avx512VlVfmsub231pd128,
            X86Avx512VlVfmsub231pd256,
            X86Avx512Vfmsub231pd,
        ],
        Vfnmadd132pd, "vfnmadd132pd" => [
            X86Avx512VlVfnmadd132pd128,
            X86Avx512VlVfnmadd132pd256,
            X86Avx512Vfnmadd132pd,
        ],
        Vfnmadd213pd, "vfnmadd213pd" => [
            X86Avx512VlVfnmadd213pd128,
            X86Avx512VlVfnmadd213pd256,
            X86Avx512Vfnmadd213pd,
        ],
        Vfnmadd231pd, "vfnmadd231pd" => [
            X86Avx512VlVfnmadd231pd128,
            X86Avx512VlVfnmadd231pd256,
            X86Avx512Vfnmadd231pd,
        ],
        Vfnmsub132pd, "vfnmsub132pd" => [
            X86Avx512VlVfnmsub132pd128,
            X86Avx512VlVfnmsub132pd256,
            X86Avx512Vfnmsub132pd,
        ],
        Vfnmsub213pd, "vfnmsub213pd" => [
            X86Avx512VlVfnmsub213pd128,
            X86Avx512VlVfnmsub213pd256,
            X86Avx512Vfnmsub213pd,
        ],
        Vfnmsub231pd, "vfnmsub231pd" => [
            X86Avx512VlVfnmsub231pd128,
            X86Avx512VlVfnmsub231pd256,
            X86Avx512Vfnmsub231pd,
        ],
        Vfmaddsub132pd, "vfmaddsub132pd" => [
            X86Avx512VlVfmaddsub132pd128,
            X86Avx512VlVfmaddsub132pd256,
            X86Avx512Vfmaddsub132pd,
        ],
        Vfmaddsub213pd, "vfmaddsub213pd" => [
            X86Avx512VlVfmaddsub213pd128,
            X86Avx512VlVfmaddsub213pd256,
            X86Avx512Vfmaddsub213pd,
        ],
        Vfmaddsub231pd, "vfmaddsub231pd" => [
            X86Avx512VlVfmaddsub231pd128,
            X86Avx512VlVfmaddsub231pd256,
            X86Avx512Vfmaddsub231pd,
        ],
        Vfmsubadd132pd, "vfmsubadd132pd" => [
            X86Avx512VlVfmsubadd132pd128,
            X86Avx512VlVfmsubadd132pd256,
            X86Avx512Vfmsubadd132pd,
        ],
        Vfmsubadd213pd, "vfmsubadd213pd" => [
            X86Avx512VlVfmsubadd213pd128,
            X86Avx512VlVfmsubadd213pd256,
            X86Avx512Vfmsubadd213pd,
        ],
        Vfmsubadd231pd, "vfmsubadd231pd" => [
            X86Avx512VlVfmsubadd231pd128,
            X86Avx512VlVfmsubadd231pd256,
            X86Avx512Vfmsubadd231pd,
        ],
    }
    scalar F32x4 {
        Vfmadd132ss, "vfmadd132ss" => X86Avx512Vfmadd132ss,
        Vfmadd213ss, "vfmadd213ss" => X86Avx512Vfmadd213ss,
        Vfmadd231ss, "vfmadd231ss" => X86Avx512Vfmadd231ss,
        Vfmsub132ss, "vfmsub132ss" => X86Avx512Vfmsub132ss,
        Vfmsub213ss, "vfmsub213ss" => X86Avx512Vfmsub213ss,
        Vfmsub231ss, "vfmsub231ss" => X86Avx512Vfmsub231ss,
        Vfnmadd132ss, "vfnmadd132ss" => X86Avx512Vfnmadd132ss,
        Vfnmadd213ss, "vfnmadd213ss" => X86Avx512Vfnmadd213ss,
        Vfnmadd231ss, "vfnmadd231ss" => X86Avx512Vfnmadd231ss,
        Vfnmsub132ss, "vfnmsub132ss" => X86Avx512Vfnmsub132ss,
        Vfnmsub213ss, "vfnmsub213ss" => X86Avx512Vfnmsub213ss,
        Vfnmsub231ss, "vfnmsub231ss" => X86Avx512Vfnmsub231ss,
    }
    scalar F64x2 {
        Vfmadd132sd, "vfmadd132sd" => X86Avx512Vfmadd132sd,
        Vfmadd213sd, "vfmadd213sd" => X86Avx512Vfmadd213sd,
        Vfmadd231sd, "vfmadd231sd" => X86Avx512Vfmadd231sd,
        Vfmsub132sd, "vfmsub132sd" => X86Avx512Vfmsub132sd,
        Vfmsub213sd, "vfmsub213sd" => X86Avx512Vfmsub213sd,
        Vfmsub231sd, "vfmsub231sd" => X86Avx512Vfmsub231sd,
        Vfnmadd132sd, "vfnmadd132sd" => X86Avx512Vfnmadd132sd,
        Vfnmadd213sd, "vfnmadd213sd" => X86Avx512Vfnmadd213sd,
        Vfnmadd231sd, "vfnmadd231sd" => X86Avx512Vfnmadd231sd,
        Vfnmsub132sd, "vfnmsub132sd" => X86Avx512Vfnmsub132sd,
        Vfnmsub213sd, "vfnmsub213sd" => X86Avx512Vfnmsub213sd,
        Vfnmsub231sd, "vfnmsub231sd" => X86Avx512Vfnmsub231sd,
    }
}
