//! Masked widening uses low source elements in explicit 128-bit containers.
use super::avx512_forms::{form_name, masked_shape};
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512VlWiden {
    pub name: &'static str,
    pub opcode: EvexMnemonic,
    pub destination: VectorType,
    pub source: VectorType,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    pub fn x86_avx512_vl_widen(self) -> Option<X86Avx512VlWiden> {
        macro_rules! descriptor {
            ($name:expr, $opcode:ident, $dest:ident, $src:ident, $width:literal) => {{
                const DEST: VectorType = masked_shape($width, Type::$dest).0;
                const SOURCE: VectorType = masked_shape(128, Type::$src).0;
                const D: Type = Type::Vector(DEST);
                const S: Type = Type::Vector(SOURCE);
                X86Avx512VlWiden {
                    name: $name,
                    opcode: EvexMnemonic::$opcode,
                    destination: DEST,
                    source: SOURCE,
                    params: &[D, Type::I8, S],
                    returns: &[D],
                }
            }};
        }
        macro_rules! forms {
            ($(
                $source:ident => $dest:ident {
                    $($opcode:ident, $stem:literal => ($id128:ident, $id256:ident),)+
                }
            )+) => {
                Some(match self {
                    $($(
                        Self::$id128 => descriptor!(form_name!($stem, 128), $opcode, $dest, $source, 128),
                        Self::$id256 => descriptor!(form_name!($stem, 256), $opcode, $dest, $source, 256),
                    )+)+
                    _ => return None,
                })
            };
        }
        forms! {
            I8 => I32 {
                Vpmovsxbd, "pmovsxbd" => (X86Avx512VlPmovsxbd128, X86Avx512VlPmovsxbd256),
                Vpmovzxbd, "pmovzxbd" => (X86Avx512VlPmovzxbd128, X86Avx512VlPmovzxbd256),
            }
            I8 => I64 {
                Vpmovsxbq, "pmovsxbq" => (X86Avx512VlPmovsxbq128, X86Avx512VlPmovsxbq256),
                Vpmovzxbq, "pmovzxbq" => (X86Avx512VlPmovzxbq128, X86Avx512VlPmovzxbq256),
            }
            I16 => I32 {
                Vpmovsxwd, "pmovsxwd" => (X86Avx512VlPmovsxwd128, X86Avx512VlPmovsxwd256),
                Vpmovzxwd, "pmovzxwd" => (X86Avx512VlPmovzxwd128, X86Avx512VlPmovzxwd256),
            }
            I16 => I64 {
                Vpmovsxwq, "pmovsxwq" => (X86Avx512VlPmovsxwq128, X86Avx512VlPmovsxwq256),
                Vpmovzxwq, "pmovzxwq" => (X86Avx512VlPmovzxwq128, X86Avx512VlPmovzxwq256),
            }
            I32 => I64 {
                Vpmovsxdq, "pmovsxdq" => (X86Avx512VlPmovsxdq128, X86Avx512VlPmovsxdq256),
                Vpmovzxdq, "pmovzxdq" => (X86Avx512VlPmovzxdq128, X86Avx512VlPmovzxdq256),
            }
        }
    }
}
