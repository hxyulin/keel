//! Register and scalar mask shapes for explicitly admitted AVX-512 widths.
use super::{Type, VectorType};

pub(super) const fn masked_shape(width: u16, lane: Type) -> (VectorType, Type) {
    use Type::{F32, F64, I8, I16, I32, I64};
    use VectorType::*;
    match (width, lane) {
        (128, I8) => (I8x16, I16),
        (256, I8) => (I8x32, I32),
        (512, I8) => (I8x64, I64),
        (128, I16) => (I16x8, I8),
        (256, I16) => (I16x16, I16),
        (512, I16) => (I16x32, I32),
        (128, I64) => (I64x2, I8),
        (256, I64) => (I64x4, I8),
        (512, I64) => (I64x8, I8),
        (128, I32) => (I32x4, I8),
        (256, I32) => (I32x8, I8),
        (512, I32) => (I32x16, I16),
        (128, F32) => (F32x4, I8),
        (256, F32) => (F32x8, I8),
        (512, F32) => (F32x16, I16),
        (128, F64) => (F64x2, I8),
        (256, F64) => (F64x4, I8),
        (512, F64) => (F64x8, I8),
        _ => unreachable!(),
    }
}

macro_rules! form_name {
    (bw, $stem:literal, $width:tt) => {
        concat!("x86_avx512bw_", $stem, stringify!($width))
    };
    (f, $stem:literal, $width:tt) => {
        $crate::intrinsic::avx512_forms::form_name!($stem, $width)
    };
    ($stem:literal, 512) => {
        concat!("x86_avx512_", $stem)
    };
    ($stem:literal, $width:tt) => {
        concat!("x86_avx512vl_", $stem, stringify!($width))
    };
}
pub(super) use form_name;

// List only the widths the instruction family actually supports.
macro_rules! forms {
    ($intrinsic:expr, $descriptor:ident, $family:ident; $(
        $lane:ident {
            $($kind:ident, $opcode:ident, $stem:literal =>
                [ $($width:tt : $id:ident),+ ];)+
        }
    )+) => {
        Some(match $intrinsic {
            $($($(
                Intrinsic::$id => $descriptor!(
                    $kind, $crate::intrinsic::avx512_forms::form_name!($family, $stem, $width),
                    $lane, $width, $opcode
                ),
            )+)+)+
            _ => return None,
        })
    };
}
pub(super) use forms;

// Bind the full-width vector and its scalar mask for the signature expressions.
macro_rules! masked_descriptor {
    (
        $descriptor:ident, $kind:expr;
        $name:expr, $lane:ident, $width:literal, $opcode:ident;
        $vector_field:ident = ($shape:ident, $vector:ident, $mask:ident);
        $params:expr => $returns:expr
        $(, $field:ident: $value:expr)* $(,)?
    ) => {{
        const SHAPE: (VectorType, Type) =
            $crate::intrinsic::avx512_forms::masked_shape($width, Type::$lane);
        const $shape: VectorType = SHAPE.0;
        const $vector: Type = Type::Vector($shape);
        const $mask: Type = SHAPE.1;
        $descriptor {
            name: $name,
            kind: $kind,
            $vector_field: $shape,
            opcode: keel_asm_ir::x86::EvexMnemonic::$opcode,
            params: $params,
            returns: $returns,
            $($field: $value,)*
        }
    }};
}
pub(super) use masked_descriptor;

macro_rules! shift_params {
    ($kind:ident, $vector:ident, $mask:ident) => {
        match $kind {
            Immediate => &[$vector, $mask, $vector, Type::I32],
            Shared => &[$vector, $mask, $vector, Type::Vector(VectorType::I64x2)],
            Variable => &[$vector, $mask, $vector, $vector],
        }
    };
}
pub(super) use shift_params;
