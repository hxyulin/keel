//! Narrowing conversions retain encoded source width and zero unused result bytes.
use super::avx512_forms::masked_shape;
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512VlNarrow {
    pub name: &'static str,
    pub encoded_bits: u16,
    pub source: VectorType,
    pub result: VectorType,
    pub store: bool,
    pub memory_bytes: u16,
    pub opcode: EvexMnemonic,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    pub fn x86_avx512_vl_narrow(self) -> Option<X86Avx512VlNarrow> {
        macro_rules! row {
            ($name:expr, $source:ident, $result:ident, $store:literal, $opcode:ident, $width:literal) => {{
                const SOURCE: VectorType = masked_shape($width, Type::$source).0;
                const RESULT: VectorType = masked_shape(128, Type::$result).0;
                const S: Type = Type::Vector(SOURCE);
                const R: Type = Type::Vector(RESULT);
                let lane_bytes = Type::$result.bytes().expect("integer vector lane");
                X86Avx512VlNarrow {
                    name: $name,
                    encoded_bits: $width,
                    source: SOURCE,
                    result: RESULT,
                    store: $store,
                    memory_bytes: u16::from(SOURCE.lanes()) * lane_bytes as u16,
                    opcode: EvexMnemonic::$opcode,
                    params: if $store {
                        &[Type::Ptr, S, Type::I8]
                    } else {
                        &[R, Type::I8, S]
                    },
                    returns: if $store { &[] } else { &[R] },
                }
            }};
        }
        macro_rules! forms {
            ($(
                $source:ident => $result:ident {
                    $($opcode:ident, $stem:literal => [
                        ($reg128:ident, $store128:ident),
                        ($reg256:ident, $store256:ident),
                    ],)+
                }
            )+) => {
                Some(match self {
                    $($(
                        Self::$reg128 => row!(concat!("x86_avx512vl_", $stem, "128"), $source, $result, false, $opcode, 128),
                        Self::$store128 => row!(concat!("x86_avx512vl_", $stem, "store128"), $source, $result, true, $opcode, 128),
                        Self::$reg256 => row!(concat!("x86_avx512vl_", $stem, "256"), $source, $result, false, $opcode, 256),
                        Self::$store256 => row!(concat!("x86_avx512vl_", $stem, "store256"), $source, $result, true, $opcode, 256),
                    )+)+
                    _ => return None,
                })
            };
        }
        forms! {
            I32 => I8 {
                Vpmovdb, "pmovdb" => [
                    (X86Avx512VlPmovdb128, X86Avx512VlPmovdbStore128),
                    (X86Avx512VlPmovdb256, X86Avx512VlPmovdbStore256),
                ],
                Vpmovsdb, "pmovsdb" => [
                    (X86Avx512VlPmovsdb128, X86Avx512VlPmovsdbStore128),
                    (X86Avx512VlPmovsdb256, X86Avx512VlPmovsdbStore256),
                ],
                Vpmovusdb, "pmovusdb" => [
                    (X86Avx512VlPmovusdb128, X86Avx512VlPmovusdbStore128),
                    (X86Avx512VlPmovusdb256, X86Avx512VlPmovusdbStore256),
                ],
            }
            I32 => I16 {
                Vpmovdw, "pmovdw" => [
                    (X86Avx512VlPmovdw128, X86Avx512VlPmovdwStore128),
                    (X86Avx512VlPmovdw256, X86Avx512VlPmovdwStore256),
                ],
                Vpmovsdw, "pmovsdw" => [
                    (X86Avx512VlPmovsdw128, X86Avx512VlPmovsdwStore128),
                    (X86Avx512VlPmovsdw256, X86Avx512VlPmovsdwStore256),
                ],
                Vpmovusdw, "pmovusdw" => [
                    (X86Avx512VlPmovusdw128, X86Avx512VlPmovusdwStore128),
                    (X86Avx512VlPmovusdw256, X86Avx512VlPmovusdwStore256),
                ],
            }
            I64 => I8 {
                Vpmovqb, "pmovqb" => [
                    (X86Avx512VlPmovqb128, X86Avx512VlPmovqbStore128),
                    (X86Avx512VlPmovqb256, X86Avx512VlPmovqbStore256),
                ],
                Vpmovsqb, "pmovsqb" => [
                    (X86Avx512VlPmovsqb128, X86Avx512VlPmovsqbStore128),
                    (X86Avx512VlPmovsqb256, X86Avx512VlPmovsqbStore256),
                ],
                Vpmovusqb, "pmovusqb" => [
                    (X86Avx512VlPmovusqb128, X86Avx512VlPmovusqbStore128),
                    (X86Avx512VlPmovusqb256, X86Avx512VlPmovusqbStore256),
                ],
            }
            I64 => I16 {
                Vpmovqw, "pmovqw" => [
                    (X86Avx512VlPmovqw128, X86Avx512VlPmovqwStore128),
                    (X86Avx512VlPmovqw256, X86Avx512VlPmovqwStore256),
                ],
                Vpmovsqw, "pmovsqw" => [
                    (X86Avx512VlPmovsqw128, X86Avx512VlPmovsqwStore128),
                    (X86Avx512VlPmovsqw256, X86Avx512VlPmovsqwStore256),
                ],
                Vpmovusqw, "pmovusqw" => [
                    (X86Avx512VlPmovusqw128, X86Avx512VlPmovusqwStore128),
                    (X86Avx512VlPmovusqw256, X86Avx512VlPmovusqwStore256),
                ],
            }
            I64 => I32 {
                Vpmovqd, "pmovqd" => [
                    (X86Avx512VlPmovqd128, X86Avx512VlPmovqdStore128),
                    (X86Avx512VlPmovqd256, X86Avx512VlPmovqdStore256),
                ],
                Vpmovsqd, "pmovsqd" => [
                    (X86Avx512VlPmovsqd128, X86Avx512VlPmovsqdStore128),
                    (X86Avx512VlPmovsqd256, X86Avx512VlPmovsqdStore256),
                ],
                Vpmovusqd, "pmovusqd" => [
                    (X86Avx512VlPmovusqd128, X86Avx512VlPmovusqdStore128),
                    (X86Avx512VlPmovusqd256, X86Avx512VlPmovusqdStore256),
                ],
            }
        }
    }
}
