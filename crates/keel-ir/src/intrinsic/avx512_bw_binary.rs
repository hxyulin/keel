//! Masked BW binary operations use output-lane masks and immutable input vectors.
use super::avx512_forms::{form_name, masked_shape};
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;

macro_rules! descriptor {
    ($descriptor:ident, $name:expr, $opcode:ident, $input:ident, $result:ident, $width:literal) => {{
        const INPUT: VectorType = masked_shape($width, Type::$input).0;
        const RESULT: (VectorType, Type) = masked_shape($width, Type::$result);
        const V: Type = Type::Vector(INPUT);
        const R: Type = Type::Vector(RESULT.0);
        const M: Type = RESULT.1;
        $descriptor {
            name: $name,
            input: INPUT,
            result: RESULT.0,
            mask: M,
            opcode: EvexMnemonic::$opcode,
            params: &[R, M, V, V],
            returns: &[R],
        }
    }};
}

macro_rules! binary_forms {
    (
        $descriptor:ident, $method:ident;
        $(
            $input:ident => $result:ident {
                $($opcode:ident, $stem:literal => [
                    $id128:ident, $id256:ident, $id512:ident $(,)?
                ],)+
            }
        )+
    ) => {
        #[derive(Clone, Copy, Debug)]
        pub struct $descriptor {
            pub name: &'static str,
            pub input: VectorType,
            pub result: VectorType,
            pub mask: Type,
            pub opcode: EvexMnemonic,
            pub params: &'static [Type],
            pub returns: &'static [Type],
        }

        impl Intrinsic {
            pub fn $method(self) -> Option<$descriptor> {
                Some(match self {
                    $($(
                        Self::$id128 => descriptor!($descriptor, form_name!(bw, $stem, 128), $opcode, $input, $result, 128),
                        Self::$id256 => descriptor!($descriptor, form_name!(bw, $stem, 256), $opcode, $input, $result, 256),
                        Self::$id512 => descriptor!($descriptor, form_name!(bw, $stem, 512), $opcode, $input, $result, 512),
                    )+)+
                    _ => return None,
                })
            }
        }
    };
}

binary_forms! {
    X86Avx512BwMul, x86_avx512_bw_mul;
    I16 => I16 {
        Vpmullw, "mullw" => [
            X86Avx512BwMullw128,
            X86Avx512BwMullw256,
            X86Avx512BwMullw512,
        ],
        Vpmulhw, "mulhw" => [
            X86Avx512BwMulhw128,
            X86Avx512BwMulhw256,
            X86Avx512BwMulhw512,
        ],
        Vpmulhuw, "mulhuw" => [
            X86Avx512BwMulhuw128,
            X86Avx512BwMulhuw256,
            X86Avx512BwMulhuw512,
        ],
        Vpmulhrsw, "mulhrsw" => [
            X86Avx512BwMulhrsw128,
            X86Avx512BwMulhrsw256,
            X86Avx512BwMulhrsw512,
        ],
        Vpavgw, "avgw" => [
            X86Avx512BwAvgw128,
            X86Avx512BwAvgw256,
            X86Avx512BwAvgw512,
        ],
    }
    I16 => I32 {
        Vpmaddwd, "maddwd" => [
            X86Avx512BwMaddwd128,
            X86Avx512BwMaddwd256,
            X86Avx512BwMaddwd512,
        ],
    }
    I8 => I16 {
        Vpmaddubsw, "maddubsw" => [
            X86Avx512BwMaddubsw128,
            X86Avx512BwMaddubsw256,
            X86Avx512BwMaddubsw512,
        ],
    }
    I8 => I8 {
        Vpavgb, "avgb" => [
            X86Avx512BwAvgb128,
            X86Avx512BwAvgb256,
            X86Avx512BwAvgb512,
        ],
    }
}

binary_forms! {
    X86Avx512BwPack, x86_avx512_bw_pack;
    I16 => I8 {
        Vpacksswb, "packsswb" => [
            X86Avx512BwPacksswb128,
            X86Avx512BwPacksswb256,
            X86Avx512BwPacksswb512,
        ],
        Vpackuswb, "packuswb" => [
            X86Avx512BwPackuswb128,
            X86Avx512BwPackuswb256,
            X86Avx512BwPackuswb512,
        ],
    }
    I32 => I16 {
        Vpackssdw, "packssdw" => [
            X86Avx512BwPackssdw128,
            X86Avx512BwPackssdw256,
            X86Avx512BwPackssdw512,
        ],
        Vpackusdw, "packusdw" => [
            X86Avx512BwPackusdw128,
            X86Avx512BwPackusdw256,
            X86Avx512BwPackusdw512,
        ],
    }
    I8 => I8 {
        Vpunpcklbw, "unpcklbw" => [
            X86Avx512BwUnpcklbw128,
            X86Avx512BwUnpcklbw256,
            X86Avx512BwUnpcklbw512,
        ],
        Vpunpckhbw, "unpckhbw" => [
            X86Avx512BwUnpckhbw128,
            X86Avx512BwUnpckhbw256,
            X86Avx512BwUnpckhbw512,
        ],
    }
    I16 => I16 {
        Vpunpcklwd, "unpcklwd" => [
            X86Avx512BwUnpcklwd128,
            X86Avx512BwUnpcklwd256,
            X86Avx512BwUnpcklwd512,
        ],
        Vpunpckhwd, "unpckhwd" => [
            X86Avx512BwUnpckhwd128,
            X86Avx512BwUnpckhwd256,
            X86Avx512BwUnpckhwd512,
        ],
    }
}
