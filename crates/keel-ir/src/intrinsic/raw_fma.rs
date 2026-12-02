//! Exact x86 FMA3 signatures and opcodes.
use super::{Intrinsic, IntrinsicInfo};
use crate::{Type, VectorType};
use keel_asm_ir::x86::{Opcode, op};

// Each form has three operands and one result of the same type. The operations
// observe MXCSR and may update its exception flags, so they stay pinned.
macro_rules! forms {
    ($($ty:expr => { $($id:ident => ($name:literal, $opcode:ident)),+ $(,)? })+) => {
        impl Intrinsic {
            pub(super) fn raw_fma_info(self) -> Option<IntrinsicInfo> {
                Some(match self {
                    $($(Self::$id => IntrinsicInfo {
                        name: $name,
                        params: &[$ty; 3],
                        returns: &[$ty],
                        pure: false,
                    },)+)+
                    _ => return None,
                })
            }

            /// Exact architectural opcode; no commuting, sign rewriting or order selection.
            pub fn x86_raw_fma_opcode(self) -> Option<Opcode> {
                match self {
                    $($(Self::$id => Some(op::$opcode),)+)+
                    _ => None,
                }
            }
        }
    };
}

forms! {
    Type::Vector(VectorType::F64x2) => {
        X86FmaVfmadd132pd128 => ("x86_fma_vfmadd132pd128", VFMADD132PD),
        X86FmaVfmadd213pd128 => ("x86_fma_vfmadd213pd128", VFMADD213PD),
        X86FmaVfmadd231pd128 => ("x86_fma_vfmadd231pd128", VFMADD231PD),
        X86FmaVfmaddsub132pd128 => ("x86_fma_vfmaddsub132pd128", VFMADDSUB132PD),
        X86FmaVfmaddsub213pd128 => ("x86_fma_vfmaddsub213pd128", VFMADDSUB213PD),
        X86FmaVfmaddsub231pd128 => ("x86_fma_vfmaddsub231pd128", VFMADDSUB231PD),
        X86FmaVfmsubadd132pd128 => ("x86_fma_vfmsubadd132pd128", VFMSUBADD132PD),
        X86FmaVfmsubadd213pd128 => ("x86_fma_vfmsubadd213pd128", VFMSUBADD213PD),
        X86FmaVfmsubadd231pd128 => ("x86_fma_vfmsubadd231pd128", VFMSUBADD231PD),
        X86FmaVfmsub132pd128 => ("x86_fma_vfmsub132pd128", VFMSUB132PD),
        X86FmaVfmsub213pd128 => ("x86_fma_vfmsub213pd128", VFMSUB213PD),
        X86FmaVfmsub231pd128 => ("x86_fma_vfmsub231pd128", VFMSUB231PD),
        X86FmaVfnmadd132pd128 => ("x86_fma_vfnmadd132pd128", VFNMADD132PD),
        X86FmaVfnmadd213pd128 => ("x86_fma_vfnmadd213pd128", VFNMADD213PD),
        X86FmaVfnmadd231pd128 => ("x86_fma_vfnmadd231pd128", VFNMADD231PD),
        X86FmaVfnmsub132pd128 => ("x86_fma_vfnmsub132pd128", VFNMSUB132PD),
        X86FmaVfnmsub213pd128 => ("x86_fma_vfnmsub213pd128", VFNMSUB213PD),
        X86FmaVfnmsub231pd128 => ("x86_fma_vfnmsub231pd128", VFNMSUB231PD),
    }
    Type::Vector(VectorType::F64x4) => {
        X86FmaVfmadd132pd256 => ("x86_fma_vfmadd132pd256", VFMADD132PD),
        X86FmaVfmadd213pd256 => ("x86_fma_vfmadd213pd256", VFMADD213PD),
        X86FmaVfmadd231pd256 => ("x86_fma_vfmadd231pd256", VFMADD231PD),
        X86FmaVfmaddsub132pd256 => ("x86_fma_vfmaddsub132pd256", VFMADDSUB132PD),
        X86FmaVfmaddsub213pd256 => ("x86_fma_vfmaddsub213pd256", VFMADDSUB213PD),
        X86FmaVfmaddsub231pd256 => ("x86_fma_vfmaddsub231pd256", VFMADDSUB231PD),
        X86FmaVfmsubadd132pd256 => ("x86_fma_vfmsubadd132pd256", VFMSUBADD132PD),
        X86FmaVfmsubadd213pd256 => ("x86_fma_vfmsubadd213pd256", VFMSUBADD213PD),
        X86FmaVfmsubadd231pd256 => ("x86_fma_vfmsubadd231pd256", VFMSUBADD231PD),
        X86FmaVfmsub132pd256 => ("x86_fma_vfmsub132pd256", VFMSUB132PD),
        X86FmaVfmsub213pd256 => ("x86_fma_vfmsub213pd256", VFMSUB213PD),
        X86FmaVfmsub231pd256 => ("x86_fma_vfmsub231pd256", VFMSUB231PD),
        X86FmaVfnmadd132pd256 => ("x86_fma_vfnmadd132pd256", VFNMADD132PD),
        X86FmaVfnmadd213pd256 => ("x86_fma_vfnmadd213pd256", VFNMADD213PD),
        X86FmaVfnmadd231pd256 => ("x86_fma_vfnmadd231pd256", VFNMADD231PD),
        X86FmaVfnmsub132pd256 => ("x86_fma_vfnmsub132pd256", VFNMSUB132PD),
        X86FmaVfnmsub213pd256 => ("x86_fma_vfnmsub213pd256", VFNMSUB213PD),
        X86FmaVfnmsub231pd256 => ("x86_fma_vfnmsub231pd256", VFNMSUB231PD),
    }
    Type::Vector(VectorType::F32x4) => {
        X86FmaVfmadd132ps128 => ("x86_fma_vfmadd132ps128", VFMADD132PS),
        X86FmaVfmadd213ps128 => ("x86_fma_vfmadd213ps128", VFMADD213PS),
        X86FmaVfmadd231ps128 => ("x86_fma_vfmadd231ps128", VFMADD231PS),
        X86FmaVfmaddsub132ps128 => ("x86_fma_vfmaddsub132ps128", VFMADDSUB132PS),
        X86FmaVfmaddsub213ps128 => ("x86_fma_vfmaddsub213ps128", VFMADDSUB213PS),
        X86FmaVfmaddsub231ps128 => ("x86_fma_vfmaddsub231ps128", VFMADDSUB231PS),
        X86FmaVfmsubadd132ps128 => ("x86_fma_vfmsubadd132ps128", VFMSUBADD132PS),
        X86FmaVfmsubadd213ps128 => ("x86_fma_vfmsubadd213ps128", VFMSUBADD213PS),
        X86FmaVfmsubadd231ps128 => ("x86_fma_vfmsubadd231ps128", VFMSUBADD231PS),
        X86FmaVfmsub132ps128 => ("x86_fma_vfmsub132ps128", VFMSUB132PS),
        X86FmaVfmsub213ps128 => ("x86_fma_vfmsub213ps128", VFMSUB213PS),
        X86FmaVfmsub231ps128 => ("x86_fma_vfmsub231ps128", VFMSUB231PS),
        X86FmaVfnmadd132ps128 => ("x86_fma_vfnmadd132ps128", VFNMADD132PS),
        X86FmaVfnmadd213ps128 => ("x86_fma_vfnmadd213ps128", VFNMADD213PS),
        X86FmaVfnmadd231ps128 => ("x86_fma_vfnmadd231ps128", VFNMADD231PS),
        X86FmaVfnmsub132ps128 => ("x86_fma_vfnmsub132ps128", VFNMSUB132PS),
        X86FmaVfnmsub213ps128 => ("x86_fma_vfnmsub213ps128", VFNMSUB213PS),
        X86FmaVfnmsub231ps128 => ("x86_fma_vfnmsub231ps128", VFNMSUB231PS),
    }
    Type::Vector(VectorType::F32x8) => {
        X86FmaVfmadd132ps256 => ("x86_fma_vfmadd132ps256", VFMADD132PS),
        X86FmaVfmadd213ps256 => ("x86_fma_vfmadd213ps256", VFMADD213PS),
        X86FmaVfmadd231ps256 => ("x86_fma_vfmadd231ps256", VFMADD231PS),
        X86FmaVfmaddsub132ps256 => ("x86_fma_vfmaddsub132ps256", VFMADDSUB132PS),
        X86FmaVfmaddsub213ps256 => ("x86_fma_vfmaddsub213ps256", VFMADDSUB213PS),
        X86FmaVfmaddsub231ps256 => ("x86_fma_vfmaddsub231ps256", VFMADDSUB231PS),
        X86FmaVfmsubadd132ps256 => ("x86_fma_vfmsubadd132ps256", VFMSUBADD132PS),
        X86FmaVfmsubadd213ps256 => ("x86_fma_vfmsubadd213ps256", VFMSUBADD213PS),
        X86FmaVfmsubadd231ps256 => ("x86_fma_vfmsubadd231ps256", VFMSUBADD231PS),
        X86FmaVfmsub132ps256 => ("x86_fma_vfmsub132ps256", VFMSUB132PS),
        X86FmaVfmsub213ps256 => ("x86_fma_vfmsub213ps256", VFMSUB213PS),
        X86FmaVfmsub231ps256 => ("x86_fma_vfmsub231ps256", VFMSUB231PS),
        X86FmaVfnmadd132ps256 => ("x86_fma_vfnmadd132ps256", VFNMADD132PS),
        X86FmaVfnmadd213ps256 => ("x86_fma_vfnmadd213ps256", VFNMADD213PS),
        X86FmaVfnmadd231ps256 => ("x86_fma_vfnmadd231ps256", VFNMADD231PS),
        X86FmaVfnmsub132ps256 => ("x86_fma_vfnmsub132ps256", VFNMSUB132PS),
        X86FmaVfnmsub213ps256 => ("x86_fma_vfnmsub213ps256", VFNMSUB213PS),
        X86FmaVfnmsub231ps256 => ("x86_fma_vfnmsub231ps256", VFNMSUB231PS),
    }
    Type::F64 => {
        X86FmaVfmadd132sd128 => ("x86_fma_vfmadd132sd128", VFMADD132SD),
        X86FmaVfmadd213sd128 => ("x86_fma_vfmadd213sd128", VFMADD213SD),
        X86FmaVfmadd231sd128 => ("x86_fma_vfmadd231sd128", VFMADD231SD),
        X86FmaVfmsub132sd128 => ("x86_fma_vfmsub132sd128", VFMSUB132SD),
        X86FmaVfmsub213sd128 => ("x86_fma_vfmsub213sd128", VFMSUB213SD),
        X86FmaVfmsub231sd128 => ("x86_fma_vfmsub231sd128", VFMSUB231SD),
        X86FmaVfnmadd132sd128 => ("x86_fma_vfnmadd132sd128", VFNMADD132SD),
        X86FmaVfnmadd213sd128 => ("x86_fma_vfnmadd213sd128", VFNMADD213SD),
        X86FmaVfnmadd231sd128 => ("x86_fma_vfnmadd231sd128", VFNMADD231SD),
        X86FmaVfnmsub132sd128 => ("x86_fma_vfnmsub132sd128", VFNMSUB132SD),
        X86FmaVfnmsub213sd128 => ("x86_fma_vfnmsub213sd128", VFNMSUB213SD),
        X86FmaVfnmsub231sd128 => ("x86_fma_vfnmsub231sd128", VFNMSUB231SD),
    }
    Type::F32 => {
        X86FmaVfmadd132ss128 => ("x86_fma_vfmadd132ss128", VFMADD132SS),
        X86FmaVfmadd213ss128 => ("x86_fma_vfmadd213ss128", VFMADD213SS),
        X86FmaVfmadd231ss128 => ("x86_fma_vfmadd231ss128", VFMADD231SS),
        X86FmaVfmsub132ss128 => ("x86_fma_vfmsub132ss128", VFMSUB132SS),
        X86FmaVfmsub213ss128 => ("x86_fma_vfmsub213ss128", VFMSUB213SS),
        X86FmaVfmsub231ss128 => ("x86_fma_vfmsub231ss128", VFMSUB231SS),
        X86FmaVfnmadd132ss128 => ("x86_fma_vfnmadd132ss128", VFNMADD132SS),
        X86FmaVfnmadd213ss128 => ("x86_fma_vfnmadd213ss128", VFNMADD213SS),
        X86FmaVfnmadd231ss128 => ("x86_fma_vfnmadd231ss128", VFNMADD231SS),
        X86FmaVfnmsub132ss128 => ("x86_fma_vfnmsub132ss128", VFNMSUB132SS),
        X86FmaVfnmsub213ss128 => ("x86_fma_vfnmsub213ss128", VFNMSUB213SS),
        X86FmaVfnmsub231ss128 => ("x86_fma_vfnmsub231ss128", VFNMSUB231SS),
    }
}
