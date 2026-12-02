//! SSE, AVX and AVX2 packed register forms with shared lane and operand shapes.
use super::avx512_forms::masked_shape;
use super::{Intrinsic, IntrinsicInfo, Type};
use keel_asm_ir::x86::{Opcode, op};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Binary,
    Unary,
    SharedShift,
    VariableShift,
    ByteShift,
    Sad,
    Minimum,
    Blend,
}

/// Order matches the public packed-pair and packed-search feature tiers.
#[derive(Clone, Copy)]
enum Feature {
    Sse2,
    Ssse3,
    Sse41,
    Avx,
    Avx2,
}

impl Feature {
    fn vex_tier(self) -> u8 {
        match self {
            Self::Sse2 | Self::Ssse3 | Self::Sse41 => 0,
            Self::Avx => 1,
            Self::Avx2 => 2,
        }
    }
}

struct Form {
    kind: Kind,
    feature: Feature,
    opcode: Opcode,
    info: IntrinsicInfo,
}

macro_rules! spelling {
    (Sse2, $stem:literal, $width:literal) => {
        concat!("x86_sse2_", $stem, stringify!($width))
    };
    (Ssse3, $stem:literal, $width:literal) => {
        concat!("x86_ssse3_", $stem, stringify!($width))
    };
    (Sse41, $stem:literal, $width:literal) => {
        concat!("x86_sse41_", $stem, stringify!($width))
    };
    (Avx, $stem:literal, $width:literal) => {
        concat!("x86_avx_v", $stem, stringify!($width))
    };
    (Avx2, $stem:literal, $width:literal) => {
        concat!("x86_avx2_v", $stem, stringify!($width))
    };
}

macro_rules! operands {
    (Binary, $v:ident) => {
        &[$v; 2]
    };
    (Unary, $v:ident) => {
        &[$v]
    };
    (SharedShift, $v:ident) => {
        &[$v, Type::I64]
    };
    (VariableShift, $v:ident) => {
        &[$v; 2]
    };
    (ByteShift, $v:ident) => {
        &[$v, Type::I32]
    };
    (Sad, $v:ident) => {
        &[$v, $v, Type::I32]
    };
    (Minimum, $v:ident) => {
        &[$v]
    };
    (Blend, $v:ident) => {
        &[$v; 3]
    };
}

// Each operation lists only the encodings and widths it supports.
macro_rules! forms {
    ($id:expr; $(
        $kind:ident $input:ident -> $output:ident, $stem:literal {
            $($opcode:expr => [$($feature:ident $width:literal: $variant:ident),+];)+
        }
    )+) => {
        Some(match $id {
            $($($(
                Intrinsic::$variant => {
                    const V: Type = Type::Vector(masked_shape($width, Type::$input).0);
                    const R: Type = Type::Vector(masked_shape($width, Type::$output).0);
                    &Form {
                        kind: Kind::$kind,
                        feature: Feature::$feature,
                        opcode: $opcode,
                        info: IntrinsicInfo {
                            name: spelling!($feature, $stem, $width),
                            params: operands!($kind, V),
                            returns: &[R],
                            pure: true,
                        },
                    }
                }
            )+)+)+
            _ => return None,
        })
    };
}

fn form(id: Intrinsic) -> Option<&'static Form> {
    forms! { id;
        Binary I16 -> I8, "packsswb" {
            Opcode::Packsswb => [Sse2 128: X86Sse2Packsswb128];
            op::VPACKSSWB => [Avx 128: X86AvxVpacksswb128, Avx2 256: X86Avx2Vpacksswb256];
        }
        Binary I32 -> I16, "packssdw" {
            Opcode::Packssdw => [Sse2 128: X86Sse2Packssdw128];
            op::VPACKSSDW => [Avx 128: X86AvxVpackssdw128, Avx2 256: X86Avx2Vpackssdw256];
        }
        Binary I16 -> I8, "packuswb" {
            Opcode::Packuswb => [Sse2 128: X86Sse2Packuswb128];
            op::VPACKUSWB => [Avx 128: X86AvxVpackuswb128, Avx2 256: X86Avx2Vpackuswb256];
        }
        Binary I32 -> I16, "packusdw" {
            op::PACKUSDW => [Sse41 128: X86Sse41Packusdw128];
            op::VPACKUSDW => [Avx 128: X86AvxVpackusdw128, Avx2 256: X86Avx2Vpackusdw256];
        }
        Binary I16 -> I16, "phaddw" {
            op::PHADDW => [Ssse3 128: X86Ssse3Phaddw128];
            op::VPHADDW => [Avx 128: X86AvxVphaddw128, Avx2 256: X86Avx2Vphaddw256];
        }
        Binary I32 -> I32, "phaddd" {
            op::PHADDD => [Ssse3 128: X86Ssse3Phaddd128];
            op::VPHADDD => [Avx 128: X86AvxVphaddd128, Avx2 256: X86Avx2Vphaddd256];
        }
        Binary I16 -> I16, "phaddsw" {
            op::PHADDSW => [Ssse3 128: X86Ssse3Phaddsw128];
            op::VPHADDSW => [Avx 128: X86AvxVphaddsw128, Avx2 256: X86Avx2Vphaddsw256];
        }
        Binary I16 -> I16, "phsubw" {
            op::PHSUBW => [Ssse3 128: X86Ssse3Phsubw128];
            op::VPHSUBW => [Avx 128: X86AvxVphsubw128, Avx2 256: X86Avx2Vphsubw256];
        }
        Binary I32 -> I32, "phsubd" {
            op::PHSUBD => [Ssse3 128: X86Ssse3Phsubd128];
            op::VPHSUBD => [Avx 128: X86AvxVphsubd128, Avx2 256: X86Avx2Vphsubd256];
        }
        Binary I16 -> I16, "phsubsw" {
            op::PHSUBSW => [Ssse3 128: X86Ssse3Phsubsw128];
            op::VPHSUBSW => [Avx 128: X86AvxVphsubsw128, Avx2 256: X86Avx2Vphsubsw256];
        }
        Binary I8 -> I8, "paddsb" {
            Opcode::Paddsb => [Sse2 128: X86Sse2Paddsb128];
            op::VPADDSB => [Avx 128: X86AvxVpaddsb128, Avx2 256: X86Avx2Vpaddsb256];
        }
        Binary I16 -> I16, "paddsw" {
            Opcode::Paddsw => [Sse2 128: X86Sse2Paddsw128];
            op::VPADDSW => [Avx 128: X86AvxVpaddsw128, Avx2 256: X86Avx2Vpaddsw256];
        }
        Binary I8 -> I8, "paddusb" {
            Opcode::Paddusb => [Sse2 128: X86Sse2Paddusb128];
            op::VPADDUSB => [Avx 128: X86AvxVpaddusb128, Avx2 256: X86Avx2Vpaddusb256];
        }
        Binary I16 -> I16, "paddusw" {
            Opcode::Paddusw => [Sse2 128: X86Sse2Paddusw128];
            op::VPADDUSW => [Avx 128: X86AvxVpaddusw128, Avx2 256: X86Avx2Vpaddusw256];
        }
        Binary I8 -> I8, "psubsb" {
            Opcode::Psubsb => [Sse2 128: X86Sse2Psubsb128];
            op::VPSUBSB => [Avx 128: X86AvxVpsubsb128, Avx2 256: X86Avx2Vpsubsb256];
        }
        Binary I16 -> I16, "psubsw" {
            Opcode::Psubsw => [Sse2 128: X86Sse2Psubsw128];
            op::VPSUBSW => [Avx 128: X86AvxVpsubsw128, Avx2 256: X86Avx2Vpsubsw256];
        }
        Binary I8 -> I8, "psubusb" {
            Opcode::Psubusb => [Sse2 128: X86Sse2Psubusb128];
            op::VPSUBUSB => [Avx 128: X86AvxVpsubusb128, Avx2 256: X86Avx2Vpsubusb256];
        }
        Binary I16 -> I16, "psubusw" {
            Opcode::Psubusw => [Sse2 128: X86Sse2Psubusw128];
            op::VPSUBUSW => [Avx 128: X86AvxVpsubusw128, Avx2 256: X86Avx2Vpsubusw256];
        }
        Binary I8 -> I8, "pavgb" {
            Opcode::Pavgb => [Sse2 128: X86Sse2Pavgb128];
            op::VPAVGB => [Avx 128: X86AvxVpavgb128, Avx2 256: X86Avx2Vpavgb256];
        }
        Binary I16 -> I16, "pavgw" {
            Opcode::Pavgw => [Sse2 128: X86Sse2Pavgw128];
            op::VPAVGW => [Avx 128: X86AvxVpavgw128, Avx2 256: X86Avx2Vpavgw256];
        }
        Binary I8 -> I8, "psignb" {
            op::PSIGNB => [Ssse3 128: X86Ssse3Psignb128];
            op::VPSIGNB => [Avx 128: X86AvxVpsignb128, Avx2 256: X86Avx2Vpsignb256];
        }
        Binary I16 -> I16, "psignw" {
            op::PSIGNW => [Ssse3 128: X86Ssse3Psignw128];
            op::VPSIGNW => [Avx 128: X86AvxVpsignw128, Avx2 256: X86Avx2Vpsignw256];
        }
        Binary I32 -> I32, "psignd" {
            op::PSIGND => [Ssse3 128: X86Ssse3Psignd128];
            op::VPSIGND => [Avx 128: X86AvxVpsignd128, Avx2 256: X86Avx2Vpsignd256];
        }
        Unary I8 -> I8, "pabsb" {
            op::PABSB => [Ssse3 128: X86Ssse3Pabsb128];
            op::VPABSB => [Avx 128: X86AvxVpabsb128, Avx2 256: X86Avx2Vpabsb256];
        }
        Unary I16 -> I16, "pabsw" {
            op::PABSW => [Ssse3 128: X86Ssse3Pabsw128];
            op::VPABSW => [Avx 128: X86AvxVpabsw128, Avx2 256: X86Avx2Vpabsw256];
        }
        Unary I32 -> I32, "pabsd" {
            op::PABSD => [Ssse3 128: X86Ssse3Pabsd128];
            op::VPABSD => [Avx 128: X86AvxVpabsd128, Avx2 256: X86Avx2Vpabsd256];
        }
        Binary I16 -> I32, "pmaddwd" {
            Opcode::Pmaddwd => [Sse2 128: X86Sse2Pmaddwd128];
            op::VPMADDWD => [Avx 128: X86AvxVpmaddwd128, Avx2 256: X86Avx2Vpmaddwd256];
        }
        Binary I8 -> I16, "pmaddubsw" {
            op::PMADDUBSW => [Ssse3 128: X86Ssse3Pmaddubsw128];
            op::VPMADDUBSW => [Avx 128: X86AvxVpmaddubsw128, Avx2 256: X86Avx2Vpmaddubsw256];
        }
        Binary I16 -> I16, "pmulhw" {
            Opcode::Pmulhw => [Sse2 128: X86Sse2Pmulhw128];
            op::VPMULHW => [Avx 128: X86AvxVpmulhw128, Avx2 256: X86Avx2Vpmulhw256];
        }
        Binary I16 -> I16, "pmulhuw" {
            Opcode::Pmulhuw => [Sse2 128: X86Sse2Pmulhuw128];
            op::VPMULHUW => [Avx 128: X86AvxVpmulhuw128, Avx2 256: X86Avx2Vpmulhuw256];
        }
        Binary I16 -> I16, "pmulhrsw" {
            op::PMULHRSW => [Ssse3 128: X86Ssse3Pmulhrsw128];
            op::VPMULHRSW => [Avx 128: X86AvxVpmulhrsw128, Avx2 256: X86Avx2Vpmulhrsw256];
        }
        Binary I32 -> I64, "pmuldq" {
            op::PMULDQ => [Sse41 128: X86Sse41Pmuldq128];
            op::VPMULDQ => [Avx 128: X86AvxVpmuldq128, Avx2 256: X86Avx2Vpmuldq256];
        }
        Binary I32 -> I64, "pmuludq" {
            Opcode::Pmuludq => [Sse2 128: X86Sse2Pmuludq128];
            op::VPMULUDQ => [Avx 128: X86AvxVpmuludq128, Avx2 256: X86Avx2Vpmuludq256];
        }
        Binary I8 -> I64, "psadbw" {
            Opcode::Psadbw => [Sse2 128: X86Sse2Psadbw128];
            op::VPSADBW => [Avx 128: X86AvxVpsadbw128, Avx2 256: X86Avx2Vpsadbw256];
        }
        SharedShift I16 -> I16, "psllw" {
            Opcode::Psllw => [Sse2 128: X86Sse2Psllw128];
            op::VPSLLW => [Avx 128: X86AvxVpsllw128, Avx2 256: X86Avx2Vpsllw256];
        }
        SharedShift I32 -> I32, "pslld" {
            Opcode::Pslld => [Sse2 128: X86Sse2Pslld128];
            op::VPSLLD => [Avx 128: X86AvxVpslld128, Avx2 256: X86Avx2Vpslld256];
        }
        SharedShift I64 -> I64, "psllq" {
            Opcode::Psllq => [Sse2 128: X86Sse2Psllq128];
            op::VPSLLQ => [Avx 128: X86AvxVpsllq128, Avx2 256: X86Avx2Vpsllq256];
        }
        SharedShift I16 -> I16, "psrlw" {
            Opcode::Psrlw => [Sse2 128: X86Sse2Psrlw128];
            op::VPSRLW => [Avx 128: X86AvxVpsrlw128, Avx2 256: X86Avx2Vpsrlw256];
        }
        SharedShift I32 -> I32, "psrld" {
            Opcode::Psrld => [Sse2 128: X86Sse2Psrld128];
            op::VPSRLD => [Avx 128: X86AvxVpsrld128, Avx2 256: X86Avx2Vpsrld256];
        }
        SharedShift I64 -> I64, "psrlq" {
            Opcode::Psrlq => [Sse2 128: X86Sse2Psrlq128];
            op::VPSRLQ => [Avx 128: X86AvxVpsrlq128, Avx2 256: X86Avx2Vpsrlq256];
        }
        SharedShift I16 -> I16, "psraw" {
            Opcode::Psraw => [Sse2 128: X86Sse2Psraw128];
            op::VPSRAW => [Avx 128: X86AvxVpsraw128, Avx2 256: X86Avx2Vpsraw256];
        }
        SharedShift I32 -> I32, "psrad" {
            Opcode::Psrad => [Sse2 128: X86Sse2Psrad128];
            op::VPSRAD => [Avx 128: X86AvxVpsrad128, Avx2 256: X86Avx2Vpsrad256];
        }
        VariableShift I32 -> I32, "psllvd" {
            op::VPSLLVD => [Avx2 128: X86Avx2Vpsllvd128, Avx2 256: X86Avx2Vpsllvd256];
        }
        VariableShift I64 -> I64, "psllvq" {
            op::VPSLLVQ => [Avx2 128: X86Avx2Vpsllvq128, Avx2 256: X86Avx2Vpsllvq256];
        }
        VariableShift I32 -> I32, "psrlvd" {
            op::VPSRLVD => [Avx2 128: X86Avx2Vpsrlvd128, Avx2 256: X86Avx2Vpsrlvd256];
        }
        VariableShift I64 -> I64, "psrlvq" {
            op::VPSRLVQ => [Avx2 128: X86Avx2Vpsrlvq128, Avx2 256: X86Avx2Vpsrlvq256];
        }
        VariableShift I32 -> I32, "psravd" {
            op::VPSRAVD => [Avx2 128: X86Avx2Vpsravd128, Avx2 256: X86Avx2Vpsravd256];
        }
        ByteShift I8 -> I8, "pslldq" {
            Opcode::Pslldq => [Sse2 128: X86Sse2Pslldq128];
            op::VPSLLDQ => [Avx 128: X86AvxVpslldq128, Avx2 256: X86Avx2Vpslldq256];
        }
        ByteShift I8 -> I8, "psrldq" {
            Opcode::Psrldq => [Sse2 128: X86Sse2Psrldq128];
            op::VPSRLDQ => [Avx 128: X86AvxVpsrldq128, Avx2 256: X86Avx2Vpsrldq256];
        }
        Sad I8 -> I16, "mpsadbw" {
            op::MPSADBW => [Sse41 128: X86Sse41Mpsadbw128];
            op::VMPSADBW => [Avx 128: X86AvxVmpsadbw128, Avx2 256: X86Avx2Vmpsadbw256];
        }
        Minimum I16 -> I16, "phminposuw" {
            op::PHMINPOSUW => [Sse41 128: X86Sse41Phminposuw128];
            op::VPHMINPOSUW => [Avx 128: X86AvxVphminposuw128];
        }
        Blend F32 -> F32, "blendvps" {
            op::BLENDVPS => [Sse41 128: X86Sse41Blendvps128];
            op::VBLENDVPS => [Avx 128: X86AvxVblendvps128, Avx 256: X86AvxVblendvps256];
        }
        Blend F64 -> F64, "blendvpd" {
            op::BLENDVPD => [Sse41 128: X86Sse41Blendvpd128];
            op::VBLENDVPD => [Avx 128: X86AvxVblendvpd128, Avx 256: X86AvxVblendvpd256];
        }
        Blend I8 -> I8, "pblendvb" {
            op::PBLENDVB => [Sse41 128: X86Sse41Pblendvb128];
            op::VPBLENDVB => [Avx 128: X86AvxVpblendvb128, Avx2 256: X86Avx2Vpblendvb256];
        }
    }
}

pub(super) fn info(id: Intrinsic) -> IntrinsicInfo {
    IntrinsicInfo {
        ..form(id).expect("packed SSE or AVX descriptor").info
    }
}

impl Intrinsic {
    /// Exact pairwise/sliced integer operation; tier SSE2/SSSE3/SSE41/AVX/AVX2.
    pub fn x86_packed_pair(self) -> Option<(Opcode, u8)> {
        let form = form(self)?;
        matches!(form.kind, Kind::Binary | Kind::Unary).then_some((form.opcode, form.feature as u8))
    }

    /// Opcode, per-lane-count form, and feature tier (SSE2=0/AVX=1/AVX2=2).
    pub fn x86_packed_shift(self) -> Option<(Opcode, bool, u8)> {
        let form = form(self)?;
        matches!(form.kind, Kind::SharedShift | Kind::VariableShift).then_some((
            form.opcode,
            form.kind == Kind::VariableShift,
            form.feature.vex_tier(),
        ))
    }

    /// Byte-lane shifts take a verified immediate in 0..=255. The halves shift independently.
    pub fn x86_byte_shift(self) -> Option<(Opcode, u8)> {
        let form = form(self)?;
        (form.kind == Kind::ByteShift).then_some((form.opcode, form.feature.vex_tier()))
    }

    /// Pure numerical register contract: eight sliding four-byte SADs per 128-bit
    /// half, or unsigned minimum/lowest index with zero result padding. SAD imm8
    /// uses bits 2:0 in the low half and 5:3 in the high half; other bits ignored.
    /// Returns opcode, independent feature tier (2=SSE41,3=AVX,4=AVX+AVX2), SAD.
    pub fn x86_packed_search(self) -> Option<(Opcode, u8, bool)> {
        let form = form(self)?;
        matches!(form.kind, Kind::Sad | Kind::Minimum).then_some((
            form.opcode,
            form.feature as u8,
            form.kind == Kind::Sad,
        ))
    }

    /// Opcode and feature tier: SSE4.1 / AVX / AVX+AVX2.
    pub fn x86_sign_blend(self) -> Option<(Opcode, u8)> {
        let form = form(self)?;
        (form.kind == Kind::Blend).then_some((form.opcode, form.feature.vex_tier()))
    }
}
