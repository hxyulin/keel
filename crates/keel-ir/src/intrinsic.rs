//! Intrinsics: operations with known meaning that behave like calls, written
//! `intrinsic memcpy(v0, v1, v2)`.
//!
//! Pure arithmetic belongs in the instruction set, where the optimizer sees
//! it directly. Intrinsics are for call-like operations (memory functions)
//! and target-specific ones. A signature lives in its [`IntrinsicInfo`]. Memory
//! effects, trap possibility, inlining and the x86 lowering family come from
//! `tools/x86-isa/intrinsic-registry.json`, or from the metadata family that
//! owns the declaration. Reviewed x86 system declarations come from
//! `tools/x86-isa/system-intrinsics.json`; their lowering stays in the backends.

use crate::{Type, VectorType};
use keel_asm_ir::x86::{EvexMnemonic, Opcode, op};
use std::fmt;

#[path = "intrinsic/dq_vl_conversions.rs"]
mod dq_vl_conversions;
#[path = "intrinsic/raw_fma.rs"]
mod raw_fma;
mod x86_controls;
mod x86_float;
mod x86_packed;

#[macro_use]
#[path = "generated/x86_system_intrinsics.rs"]
mod generated_system;

#[macro_use]
#[path = "generated/x86_query_intrinsics.rs"]
mod generated_query;

mod avx512_forms;
mod avx512_masked;
mod avx512_scalar;

#[path = "intrinsic/avx512_foundation.rs"]
mod avx512_foundation;
#[path = "intrinsic/signatures.rs"]
mod signatures;

#[path = "generated/intrinsic_registry.rs"]
mod generated_registry;
pub use generated_registry::{Intrinsic, X86Family};
#[path = "intrinsic/avx512_vl_lane.rs"]
mod avx512_vl_lane;
pub use avx512_vl_lane::{X86Avx512VlLane, X86Avx512VlLaneKind};
#[path = "intrinsic/avx512_bw_misc.rs"]
mod avx512_bw_misc;
pub use avx512_bw_misc::{X86Avx512BwMisc, X86Avx512BwMiscKind};
#[path = "intrinsic/avx512_bw_mask_alu.rs"]
mod avx512_bw_mask_alu;
pub use avx512_bw_mask_alu::{X86Avx512BwMaskAlu, X86Avx512BwMaskAluKind};
#[path = "intrinsic/avx512_dq_mask_alu.rs"]
mod avx512_dq_mask_alu;
pub use avx512_dq_mask_alu::{X86Avx512DqMaskAlu, X86Avx512DqMaskAluKind};
#[path = "intrinsic/avx512_dq_special.rs"]
mod avx512_dq_special;
pub use avx512_dq_special::{X86Avx512DqSpecial, X86Avx512DqSpecialKind};
#[path = "intrinsic/avx512_dq_lane.rs"]
mod avx512_dq_lane;
pub use avx512_dq_lane::{X86Avx512DqLane, X86Avx512DqLaneKind};
#[path = "intrinsic/avx512_bw.rs"]
mod avx512_bw;
#[path = "intrinsic/avx512_fma.rs"]
mod avx512_fma;
#[path = "intrinsic/avx512_special.rs"]
mod avx512_special;
pub use avx512_bw::{X86Avx512BwCore, X86Avx512BwKind};
#[path = "intrinsic/avx512_bw_mask.rs"]
mod avx512_bw_mask;
pub use avx512_bw_mask::{X86Avx512BwMask, X86Avx512BwMaskKind};
#[path = "intrinsic/avx512_bw_permute.rs"]
mod avx512_bw_permute;
#[path = "intrinsic/avx512_bw_shift.rs"]
mod avx512_bw_shift;
pub use avx512_bw_permute::{X86Avx512BwPermute, X86Avx512BwPermuteKind};
#[path = "intrinsic/avx512_vl_indexed.rs"]
mod avx512_vl_indexed;
#[path = "intrinsic/avx512_vl_pack.rs"]
mod avx512_vl_pack;
pub use avx512_vl_indexed::X86Avx512VlIndexed;
#[path = "intrinsic/avx512_vl_permute.rs"]
mod avx512_vl_permute;
pub use avx512_vl_pack::{X86Avx512VlPack, X86Avx512VlPackKind};
#[path = "intrinsic/avx512_vl_shift.rs"]
mod avx512_vl_shift;
pub use avx512_bw_shift::{X86Avx512BwShift, X86Avx512BwShiftKind};
pub use avx512_vl_permute::X86Avx512VlPermute;
#[path = "intrinsic/avx512_vl_narrow.rs"]
mod avx512_vl_narrow;
pub use avx512_vl_narrow::X86Avx512VlNarrow;
#[path = "intrinsic/avx512_bw_convert.rs"]
mod avx512_bw_convert;
pub use avx512_bw_convert::{X86Avx512BwConvert, X86Avx512BwConvertKind};
pub use avx512_vl_shift::{X86Avx512VlShift, X86Avx512VlShiftKind};
#[path = "intrinsic/avx512_bw_binary.rs"]
mod avx512_bw_binary;
pub use avx512_bw_binary::{X86Avx512BwMul, X86Avx512BwPack};

#[path = "intrinsic/avx512_vl_integer.rs"]
mod avx512_vl_integer;
pub use avx512_vl_integer::{X86Avx512VlInteger, X86Avx512VlIntegerKind};

#[path = "intrinsic/avx512_vl_widen.rs"]
mod avx512_vl_widen;
pub use avx512_vl_widen::X86Avx512VlWiden;

#[derive(Debug)]
pub struct IntrinsicInfo {
    pub name: &'static str,
    pub params: &'static [Type],
    pub returns: &'static [Type],
    /// Pure intrinsics float like pure instructions; the rest are pinned.
    pub pure: bool,
}

/// Register input arrangement for the AVX512F permutation family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512PermuteKind {
    Full,
    Local,
    TwoIndex,
    TwoTable,
    Immediate,
    PairImmediate,
    Pair,
    Unary,
}
impl X86Avx512PermuteKind {
    pub const fn control_index(self) -> Option<usize> {
        match self {
            Self::Immediate => Some(3),
            Self::PairImmediate => Some(4),
            _ => None,
        }
    }
}

impl Intrinsic {
    /// The unmasked machine opcode. Widths come from the signature.
    pub fn x86_ml_opcode(self) -> Option<Opcode> {
        Some(match self {
            Self::X86AvxVpdpbssd128 | Self::X86AvxVpdpbssd256 => op::VPDPBSSD,
            Self::X86AvxVpdpbssds128 | Self::X86AvxVpdpbssds256 => op::VPDPBSSDS,
            Self::X86AvxVpdpbsud128 | Self::X86AvxVpdpbsud256 => op::VPDPBSUD,
            Self::X86AvxVpdpbsuds128 | Self::X86AvxVpdpbsuds256 => op::VPDPBSUDS,
            Self::X86AvxVpdpbusd128 | Self::X86AvxVpdpbusd256 => op::VPDPBUSD,
            Self::X86Avx512Vpdpbusd128
            | Self::X86Avx512Vpdpbusd256
            | Self::X86Avx512Vpdpbusd512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vpdpbusd))
            }
            Self::X86AvxVpdpbusds128 | Self::X86AvxVpdpbusds256 => op::VPDPBUSDS,
            Self::X86Avx512Vpdpbusds128
            | Self::X86Avx512Vpdpbusds256
            | Self::X86Avx512Vpdpbusds512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vpdpbusds))
            }
            Self::X86AvxVpdpbuud128 | Self::X86AvxVpdpbuud256 => op::VPDPBUUD,
            Self::X86AvxVpdpbuuds128 | Self::X86AvxVpdpbuuds256 => op::VPDPBUUDS,
            Self::X86AvxVpdpwssd128 | Self::X86AvxVpdpwssd256 => op::VPDPWSSD,
            Self::X86Avx512Vpdpwssd128
            | Self::X86Avx512Vpdpwssd256
            | Self::X86Avx512Vpdpwssd512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vpdpwssd))
            }
            Self::X86AvxVpdpwssds128 | Self::X86AvxVpdpwssds256 => op::VPDPWSSDS,
            Self::X86Avx512Vpdpwssds128
            | Self::X86Avx512Vpdpwssds256
            | Self::X86Avx512Vpdpwssds512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vpdpwssds))
            }
            Self::X86AvxVpdpwsud128 | Self::X86AvxVpdpwsud256 => op::VPDPWSUD,
            Self::X86AvxVpdpwsuds128 | Self::X86AvxVpdpwsuds256 => op::VPDPWSUDS,
            Self::X86AvxVpdpwusd128 | Self::X86AvxVpdpwusd256 => op::VPDPWUSD,
            Self::X86AvxVpdpwusds128 | Self::X86AvxVpdpwusds256 => op::VPDPWUSDS,
            Self::X86AvxVpdpwuud128 | Self::X86AvxVpdpwuud256 => op::VPDPWUUD,
            Self::X86AvxVpdpwuuds128 | Self::X86AvxVpdpwuuds256 => op::VPDPWUUDS,
            Self::X86Avx512Vdpbf16ps128
            | Self::X86Avx512Vdpbf16ps256
            | Self::X86Avx512Vdpbf16ps512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vdpbf16ps))
            }
            Self::X86Avx512Vcvtneps2bf16128
            | Self::X86Avx512Vcvtneps2bf16256
            | Self::X86Avx512Vcvtneps2bf16512 => Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(
                EvexMnemonic::Vcvtneps2bf16,
            )),
            Self::X86Avx512Vaddph128 | Self::X86Avx512Vaddph256 | Self::X86Avx512Vaddph512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vaddph))
            }
            Self::X86Avx512Vsubph128 | Self::X86Avx512Vsubph256 | Self::X86Avx512Vsubph512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vsubph))
            }
            Self::X86Avx512Vmulph128 | Self::X86Avx512Vmulph256 | Self::X86Avx512Vmulph512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vmulph))
            }
            Self::X86Avx512Vdivph128 | Self::X86Avx512Vdivph256 | Self::X86Avx512Vdivph512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vdivph))
            }
            Self::X86Avx512Vminph128 | Self::X86Avx512Vminph256 | Self::X86Avx512Vminph512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vminph))
            }
            Self::X86Avx512Vmaxph128 | Self::X86Avx512Vmaxph256 | Self::X86Avx512Vmaxph512 => {
                Opcode::Evex(keel_asm_ir::x86::EvexOpcode::new(EvexMnemonic::Vmaxph))
            }
            _ => return None,
        })
    }

    pub fn is_x86_pclmul(self) -> bool {
        matches!(
            self,
            Self::X86Pclmulqdq128 | Self::X86Vpclmulqdq256 | Self::X86Vpclmulqdq512
        )
    }

    /// AVX512F gathers/scatters preserve immutable SSA indices, data and masks.
    pub fn is_x86_avx512_indexed(self) -> bool {
        self.x86_avx512_indexed().is_some()
    }

    pub fn is_x86_avx512_scatter(self) -> bool {
        self.x86_avx512_indexed().is_some_and(|form| form.scatter)
    }

    /// AVX512F compression/expansion uses scalar masks and immutable SSA inputs.
    pub fn is_x86_avx512_pack(self) -> bool {
        self.x86_avx512_pack().is_some()
    }

    pub fn is_x86_avx512_compress_store(self) -> bool {
        self.x86_avx512_pack()
            .is_some_and(|form| form.kind == X86Avx512VlPackKind::CompressStore)
    }

    pub fn is_x86_avx512_expand_load(self) -> bool {
        self.x86_avx512_pack()
            .is_some_and(|form| form.kind == X86Avx512VlPackKind::ExpandLoad)
    }

    /// Raw qword/FP conversion opcode, encoded length and exact containers.
    pub fn x86_avx512_dq_convert(self) -> Option<(EvexMnemonic, u16, VectorType, VectorType)> {
        dq_vl_conversions::dq(self)
    }

    /// Narrow forms have no control. Wide rounded forms accept ER+SAE;
    /// wide truncating forms accept SAE only. Four uses normal hardware
    /// execution; truncating forms always round toward zero.
    pub fn valid_x86_avx512_dq_convert_control(self, control: i64) -> bool {
        self.x86_avx512_dq_convert()
            .is_some_and(|(op, width, _, _)| {
                width == 512
                    && if op.mnemonic().starts_with("vcvtt") {
                        matches!(control, 4 | 8)
                    } else {
                        matches!(control, 4 | 8..=11)
                    }
            })
    }

    /// Native opcode, encoded vector length and exact input/output containers.
    /// Narrow conversions have no ER or SAE. Only VCVTPS2PH has an imm8.
    pub fn x86_avx512_vl_convert(self) -> Option<(EvexMnemonic, u16, VectorType, VectorType)> {
        dq_vl_conversions::vl(self)
    }

    pub fn is_x86_avx512_convert(self) -> bool {
        matches!(self, crate::x86_intrinsics!(avx512_convert))
    }

    /// 4 uses MXCSR. RC forms accept 8..11 for static rounding with SAE;
    /// SAE-only forms accept 8. Half narrowing accepts imm8: bit 2 selects
    /// MXCSR rounding, bit 3 selects SAE, and bits 7:4 are ignored.
    /// Exact integer widening accepts only 4.
    pub fn valid_x86_avx512_convert_control(self, control: i64) -> bool {
        match self {
            Self::X86Avx512Vcvtdq2ps
            | Self::X86Avx512Vcvtudq2ps
            | Self::X86Avx512Vcvtps2dq
            | Self::X86Avx512Vcvtps2udq
            | Self::X86Avx512Vcvtpd2dq
            | Self::X86Avx512Vcvtpd2udq
            | Self::X86Avx512Vcvtpd2ps => matches!(control, 4 | 8..=11),
            Self::X86Avx512Vcvttps2dq
            | Self::X86Avx512Vcvttps2udq
            | Self::X86Avx512Vcvttpd2dq
            | Self::X86Avx512Vcvttpd2udq
            | Self::X86Avx512Vcvtps2pd
            | Self::X86Avx512Vcvtph2ps => matches!(control, 4 | 8),
            Self::X86Avx512Vcvtdq2pd | Self::X86Avx512Vcvtudq2pd => control == 4,
            Self::X86Avx512Vcvtps2ph => (0..=255).contains(&control),
            _ => false,
        }
    }

    /// Native opcode, optional immediate index and optional rounding/SAE index.
    pub fn x86_avx512_special(self) -> Option<(EvexMnemonic, Option<usize>, Option<usize>)> {
        let form = avx512_special::packed(self)?;
        Some((form.opcode, form.immediate, form.control))
    }

    pub fn valid_x86_avx512_special_control(self, index: usize, value: i64) -> bool {
        let Some((name, imm, control)) = self.x86_avx512_special() else {
            return false;
        };
        if Some(index) == imm {
            return (0..=if name.mnemonic().starts_with("vgetmant") {
                15
            } else {
                255
            })
                .contains(&value);
        }
        Some(index) == control
            && (value == 4
                || if name.mnemonic().starts_with("vscalef") {
                    (8..=11).contains(&value)
                } else {
                    value == 8
                })
    }

    /// Pure AVX512F integer controls, distinct from portable modulo shifts.
    pub fn is_x86_avx512_integer(self) -> bool {
        matches!(self, crate::x86_intrinsics!(avx512_integer))
    }

    /// The byte immediate operand, when the operation has one.
    pub fn x86_avx512_integer_control(self) -> Option<usize> {
        if self
            .x86_avx512_vl_integer()
            .is_some_and(|d| d.kind == X86Avx512VlIntegerKind::Ternary)
        {
            return Some(5);
        }
        match self {
            Self::X86Avx512MaskTernlogd | Self::X86Avx512MaskTernlogq => Some(5),
            Self::X86Avx512MaskRold
            | Self::X86Avx512MaskRolq
            | Self::X86Avx512MaskRord
            | Self::X86Avx512MaskRorq => Some(3),
            _ => None,
        }
    }

    pub fn is_x86_avx512_integer_test(self) -> bool {
        matches!(
            self,
            Self::X86Avx512Testd
                | Self::X86Avx512Testq
                | Self::X86Avx512Testnd
                | Self::X86Avx512Testnq
        )
    }

    /// Scalar EVEX opcode, optional immediate index and optional SAE/rounding index.
    pub fn x86_avx512_scalar(self) -> Option<(EvexMnemonic, Option<usize>, Option<usize>)> {
        let form = avx512_scalar::form(self)?;
        let (immediate, control) = form.kind.controls();
        Some((form.opcode, immediate.map(|(index, _)| index), control))
    }

    pub fn x86_avx512_scalar_embedded_rounding(self) -> bool {
        avx512_scalar::form(self).is_some_and(|form| form.kind.embedded_rounding())
    }

    pub fn valid_x86_avx512_scalar_control(self, index: usize, value: i64) -> bool {
        avx512_scalar::form(self).is_some_and(|form| form.kind.valid_control(index, value))
    }

    /// Foundation word mask algebra with scalar SSA masks and transient K registers.
    pub fn is_x86_avx512_mask_alu(self) -> bool {
        matches!(self, crate::x86_intrinsics!(avx512_mask_alu))
    }

    pub fn has_x86_avx512_mask_shift_control(self) -> bool {
        matches!(self, Self::X86Avx512Kshiftlw | Self::X86Avx512Kshiftrw)
    }

    /// Scalar conversion/flag opcode and rounding/SAE control index.
    pub fn x86_avx512_scalar_convert(self) -> Option<(EvexMnemonic, usize)> {
        Some(match self {
            Self::X86Avx512Vcvtsi2ss32 => (EvexMnemonic::Vcvtsi2ss, 2),
            Self::X86Avx512Vcvtsi2sd32 => (EvexMnemonic::Vcvtsi2sd, 2),
            Self::X86Avx512Vcvtsi2ss64 => (EvexMnemonic::Vcvtsi2ss, 2),
            Self::X86Avx512Vcvtsi2sd64 => (EvexMnemonic::Vcvtsi2sd, 2),
            Self::X86Avx512Vcvtusi2ss32 => (EvexMnemonic::Vcvtusi2ss, 2),
            Self::X86Avx512Vcvtusi2sd32 => (EvexMnemonic::Vcvtusi2sd, 2),
            Self::X86Avx512Vcvtusi2ss64 => (EvexMnemonic::Vcvtusi2ss, 2),
            Self::X86Avx512Vcvtusi2sd64 => (EvexMnemonic::Vcvtusi2sd, 2),
            Self::X86Avx512Vcvtss2si32 => (EvexMnemonic::Vcvtss2si, 1),
            Self::X86Avx512Vcvtss2si64 => (EvexMnemonic::Vcvtss2si, 1),
            Self::X86Avx512Vcvttss2si32 => (EvexMnemonic::Vcvttss2si, 1),
            Self::X86Avx512Vcvttss2si64 => (EvexMnemonic::Vcvttss2si, 1),
            Self::X86Avx512Vcvtss2usi32 => (EvexMnemonic::Vcvtss2usi, 1),
            Self::X86Avx512Vcvtss2usi64 => (EvexMnemonic::Vcvtss2usi, 1),
            Self::X86Avx512Vcvttss2usi32 => (EvexMnemonic::Vcvttss2usi, 1),
            Self::X86Avx512Vcvttss2usi64 => (EvexMnemonic::Vcvttss2usi, 1),
            Self::X86Avx512Vcvtsd2si32 => (EvexMnemonic::Vcvtsd2si, 1),
            Self::X86Avx512Vcvtsd2si64 => (EvexMnemonic::Vcvtsd2si, 1),
            Self::X86Avx512Vcvttsd2si32 => (EvexMnemonic::Vcvttsd2si, 1),
            Self::X86Avx512Vcvttsd2si64 => (EvexMnemonic::Vcvttsd2si, 1),
            Self::X86Avx512Vcvtsd2usi32 => (EvexMnemonic::Vcvtsd2usi, 1),
            Self::X86Avx512Vcvtsd2usi64 => (EvexMnemonic::Vcvtsd2usi, 1),
            Self::X86Avx512Vcvttsd2usi32 => (EvexMnemonic::Vcvttsd2usi, 1),
            Self::X86Avx512Vcvttsd2usi64 => (EvexMnemonic::Vcvttsd2usi, 1),
            Self::X86Avx512Vcvtss2sd => (EvexMnemonic::Vcvtss2sd, 4),
            Self::X86Avx512Vcvtsd2ss => (EvexMnemonic::Vcvtsd2ss, 4),
            Self::X86Avx512Vcomiss => (EvexMnemonic::Vcomiss, 2),
            Self::X86Avx512Vcomisd => (EvexMnemonic::Vcomisd, 2),
            Self::X86Avx512Vucomiss => (EvexMnemonic::Vucomiss, 2),
            Self::X86Avx512Vucomisd => (EvexMnemonic::Vucomisd, 2),
            _ => return None,
        })
    }
    pub fn x86_avx512_scalar_convert_embedded_rounding(self) -> bool {
        matches!(
            self,
            Self::X86Avx512Vcvtsi2ss32
                | Self::X86Avx512Vcvtsi2ss64
                | Self::X86Avx512Vcvtsi2sd64
                | Self::X86Avx512Vcvtusi2ss32
                | Self::X86Avx512Vcvtusi2ss64
                | Self::X86Avx512Vcvtusi2sd64
                | Self::X86Avx512Vcvtss2si32
                | Self::X86Avx512Vcvtss2si64
                | Self::X86Avx512Vcvtss2usi32
                | Self::X86Avx512Vcvtss2usi64
                | Self::X86Avx512Vcvtsd2si32
                | Self::X86Avx512Vcvtsd2si64
                | Self::X86Avx512Vcvtsd2usi32
                | Self::X86Avx512Vcvtsd2usi64
                | Self::X86Avx512Vcvtsd2ss
        )
    }
    pub fn valid_x86_avx512_scalar_convert_control(self, value: i64) -> bool {
        if self.x86_avx512_scalar_convert().is_none() {
            return false;
        }
        if matches!(
            self,
            Self::X86Avx512Vcvtsi2sd32 | Self::X86Avx512Vcvtusi2sd32
        ) {
            return value == 4;
        }
        value == 4
            || if self.x86_avx512_scalar_convert_embedded_rounding() {
                (8..=11).contains(&value)
            } else {
                value == 8
            }
    }

    /// Masked AVX512F integer conversions, excluding AVX512BW word/byte forms.
    pub fn is_x86_avx512_integer_convert(self) -> bool {
        avx512_foundation::integer_convert(self).is_some()
    }

    pub fn is_x86_avx512_integer_convert_load(self) -> bool {
        matches!(
            avx512_foundation::integer_convert(self).and_then(|form| form.memory),
            Some(avx512_foundation::Memory::Load(_))
        )
    }

    pub fn is_x86_avx512_integer_convert_store(self) -> bool {
        matches!(
            avx512_foundation::integer_convert(self).and_then(|form| form.memory),
            Some(avx512_foundation::Memory::Store(_))
        )
    }

    pub fn x86_avx512_integer_convert_opcode(self) -> Option<EvexMnemonic> {
        avx512_foundation::integer_convert(self).map(|form| form.opcode)
    }

    /// Full encoded memory capacity in bytes; inactive lanes suppress accesses.
    pub fn x86_avx512_integer_convert_memory_bytes(self) -> Option<u16> {
        avx512_foundation::integer_convert(self)?.memory_bytes()
    }

    pub fn x86_avx512_permute(self) -> Option<(EvexMnemonic, X86Avx512PermuteKind)> {
        let form = self.avx512_permute_form()?;
        Some((form.opcode, form.kind))
    }

    pub fn x86_avx512_packed_control(self) -> Option<usize> {
        self.x86_avx512_packed_opcode()?;
        let info = self.info();
        (info
            .returns
            .first()
            .is_some_and(|t| t.vector().is_some_and(|s| s.lane_type().is_float()))
            && info.params.last() == Some(&Type::I32))
        .then_some(info.params.len() - 1)
    }
    pub fn valid_x86_avx512_packed_control(self, value: i64) -> bool {
        let Some(name) = self.x86_avx512_packed_opcode() else {
            return false;
        };
        self.x86_avx512_packed_control().is_some()
            && (value == 4
                || if name.mnemonic().starts_with("vmin") || name.mnemonic().starts_with("vmax") {
                    value == 8
                } else {
                    (8..=11).contains(&value)
                })
    }

    /// Foundation immediate/shared shifts, broadcasts and quarter/half transfers.
    pub fn is_x86_avx512_lane(self) -> bool {
        avx512_foundation::lane(self).is_some()
    }

    pub fn is_x86_avx512_lane_load(self) -> bool {
        matches!(
            avx512_foundation::lane(self).and_then(|form| form.memory),
            Some(avx512_foundation::Memory::Load(_))
        )
    }

    pub fn is_x86_avx512_lane_store(self) -> bool {
        matches!(
            avx512_foundation::lane(self).and_then(|form| form.memory),
            Some(avx512_foundation::Memory::Store(_))
        )
    }

    pub fn x86_avx512_lane_opcode(self) -> Option<EvexMnemonic> {
        avx512_foundation::lane(self).map(|form| form.opcode)
    }

    pub fn x86_avx512_lane_control(self) -> Option<(usize, i64)> {
        avx512_foundation::lane(self)?.control
    }

    pub fn x86_avx512_lane_memory_bytes(self) -> Option<u16> {
        avx512_foundation::lane(self)?.memory_bytes()
    }

    /// These target operations observe MXCSR and may set floating exception
    /// flags. They are pinned even when their SSA result is unused.
    pub fn is_x86_f16c(self) -> bool {
        matches!(
            self,
            Self::X86F16cPhToPs128
                | Self::X86F16cPhToPs256
                | Self::X86F16cPsToPh128
                | Self::X86F16cPsToPh256
        )
    }
    pub fn has_f16c_rounding(self) -> bool {
        matches!(self, Self::X86F16cPsToPh128 | Self::X86F16cPsToPh256)
    }

    /// Single-step architectural numerical operations, with raw post-op status.
    pub fn is_x86_x87_constant(self) -> bool {
        matches!(
            self,
            Self::X86X87Fldpi
                | Self::X86X87Fldl2e
                | Self::X86X87Fldl2t
                | Self::X86X87Fldlg2
                | Self::X86X87Fldln2
        )
    }

    pub fn is_x86_x87_bcd(self) -> bool {
        matches!(self, Self::X86X87Fbld | Self::X86X87Fbstp)
    }

    pub fn is_x86_x87_integer(self) -> bool {
        matches!(
            self,
            Self::X86X87Fist16
                | Self::X86X87Fist32
                | Self::X86X87Fistp16
                | Self::X86X87Fistp32
                | Self::X86X87Fistp64
                | Self::X86X87Fisttp16
                | Self::X86X87Fisttp32
                | Self::X86X87Fisttp64
                | Self::X86X87Fild16
                | Self::X86X87Fild32
                | Self::X86X87Fild64
        )
    }
    pub fn is_x86_x87_fi_arithmetic(self) -> bool {
        matches!(
            self,
            Self::X86X87Fiadd16
                | Self::X86X87Fiadd32
                | Self::X86X87Fimul16
                | Self::X86X87Fimul32
                | Self::X86X87Fisub16
                | Self::X86X87Fisub32
                | Self::X86X87Fisubr16
                | Self::X86X87Fisubr32
                | Self::X86X87Fidiv16
                | Self::X86X87Fidiv32
                | Self::X86X87Fidivr16
                | Self::X86X87Fidivr32
        )
    }
    pub fn is_x86_x87_fisttp(self) -> bool {
        matches!(
            self,
            Self::X86X87Fisttp16 | Self::X86X87Fisttp32 | Self::X86X87Fisttp64
        )
    }
    /// Pinned raw relation/flags operations, with immediate post-op status.
    pub fn is_x86_x87_compare(self) -> bool {
        matches!(
            self,
            Self::X86X87Fcom
                | Self::X86X87Fcomp
                | Self::X86X87Fcompp
                | Self::X86X87Fucom
                | Self::X86X87Fucomp
                | Self::X86X87Fucompp
                | Self::X86X87Fcomi
                | Self::X86X87Fcomip
                | Self::X86X87Fucomi
                | Self::X86X87Fucomip
        )
    }
    pub fn is_x86_x87_binary(self) -> bool {
        matches!(
            self,
            Self::X86X87FaddSt1
                | Self::X86X87FmulSt1
                | Self::X86X87FsubSt1
                | Self::X86X87FsubrSt1
                | Self::X86X87FdivSt1
                | Self::X86X87FdivrSt1
                | Self::X86X87Fadd
                | Self::X86X87Fmul
                | Self::X86X87Fsub
                | Self::X86X87Fsubr
                | Self::X86X87Fdiv
                | Self::X86X87Fdivr
                | Self::X86X87Faddp
                | Self::X86X87Fmulp
                | Self::X86X87Fsubp
                | Self::X86X87Fsubrp
                | Self::X86X87Fdivp
                | Self::X86X87Fdivrp
        )
    }
    pub fn is_x86_x87_basic(self) -> bool {
        matches!(
            self,
            Self::X86X87Fabs
                | Self::X86X87Fchs
                | Self::X86X87Fsqrt
                | Self::X86X87Frndint
                | Self::X86X87Ftst
                | Self::X86X87Fxam
        )
    }
    pub fn is_x86_x87_numerical(self) -> bool {
        matches!(
            self,
            Self::X86X87Fsincos
                | Self::X86X87Fptan
                | Self::X86X87Fxtract
                | Self::X86X87Fsin
                | Self::X86X87Fcos
                | Self::X86X87F2xm1
                | Self::X86X87Fpatan
                | Self::X86X87Fyl2x
                | Self::X86X87Fyl2xp1
                | Self::X86X87Fscale
                | Self::X86X87Fprem
                | Self::X86X87Fprem1
        ) || self.is_x86_x87_basic()
            || self.is_x86_x87_binary()
            || self.is_x86_x87_integer()
            || self.is_x86_x87_bcd()
            || self.is_x86_x87_constant()
            || self.is_x86_x87_fi_arithmetic()
            || self.is_x86_x87_compare()
    }
    /// (opcode, operand-size bits, exact memory footprint). These are pinned raw
    /// operations under docs/targets/x86_64/f80/README.md, not FXSAVE-format adapters.
    pub fn x86_legacy_x87_image(self) -> Option<(Opcode, u16, usize)> {
        Some(match self {
            Self::X86X87Fnstenv16 => (op::FNSTENV, 16, 14),
            Self::X86X87Fnstenv32 => (op::FNSTENV, 32, 28),
            Self::X86X87Fstenv16 => (op::FSTENV, 16, 14),
            Self::X86X87Fstenv32 => (op::FSTENV, 32, 28),
            Self::X86X87Fldenv16 => (op::FLDENV, 16, 14),
            Self::X86X87Fldenv32 => (op::FLDENV, 32, 28),
            Self::X86X87Fnsave16 => (op::FNSAVE, 16, 94),
            Self::X86X87Fnsave32 => (op::FNSAVE, 32, 108),
            Self::X86X87Fsave16 => (op::FSAVE, 16, 94),
            Self::X86X87Fsave32 => (op::FSAVE, 32, 108),
            Self::X86X87Frstor16 => (op::FRSTOR, 16, 94),
            Self::X86X87Frstor32 => (op::FRSTOR, 32, 108),
            _ => return None,
        })
    }

    /// Raw 2w/w architectural division, quotient then remainder. See docs/targets/x86_64/intrinsics.md.
    pub fn x86_raw_div(self) -> Option<(u16, bool)> {
        match self {
            Self::X86DivU8 => Some((8, false)),
            Self::X86DivU16 => Some((16, false)),
            Self::X86DivU32 => Some((32, false)),
            Self::X86DivU64 => Some((64, false)),
            Self::X86DivS8 => Some((8, true)),
            Self::X86DivS16 => Some((16, true)),
            Self::X86DivS32 => Some((32, true)),
            Self::X86DivS64 => Some((64, true)),
            _ => None,
        }
    }

    /// (output, element bits, REP, explicit owned terminal FLAGS context).
    pub fn x86_string_port_io(self) -> Option<(bool, u16, bool, bool)> {
        Some(match self {
            Self::X86Ins8 => (false, 8, false, false),
            Self::X86Ins16 => (false, 16, false, false),
            Self::X86Ins32 => (false, 32, false, false),
            Self::X86Outs8 => (true, 8, false, false),
            Self::X86Outs16 => (true, 16, false, false),
            Self::X86Outs32 => (true, 32, false, false),
            Self::X86RepIns8 => (false, 8, true, false),
            Self::X86RepIns16 => (false, 16, true, false),
            Self::X86RepIns32 => (false, 32, true, false),
            Self::X86RepOuts8 => (true, 8, true, false),
            Self::X86RepOuts16 => (true, 16, true, false),
            Self::X86RepOuts32 => (true, 32, true, false),
            Self::X86Ins8OwnedTerminal => (false, 8, false, true),
            Self::X86Ins16OwnedTerminal => (false, 16, false, true),
            Self::X86Ins32OwnedTerminal => (false, 32, false, true),
            Self::X86Outs8OwnedTerminal => (true, 8, false, true),
            Self::X86Outs16OwnedTerminal => (true, 16, false, true),
            Self::X86Outs32OwnedTerminal => (true, 32, false, true),
            Self::X86RepIns8OwnedTerminal => (false, 8, true, true),
            Self::X86RepIns16OwnedTerminal => (false, 16, true, true),
            Self::X86RepIns32OwnedTerminal => (false, 32, true, true),
            Self::X86RepOuts8OwnedTerminal => (true, 8, true, true),
            Self::X86RepOuts16OwnedTerminal => (true, 16, true, true),
            Self::X86RepOuts32OwnedTerminal => (true, 32, true, true),
            _ => return None,
        })
    }

    pub fn is_x86_target(self) -> bool {
        self.x86_family().is_some()
    }

    /// Whether only the AArch64 backend lowers the intrinsic.
    pub fn is_aarch64_target(self) -> bool {
        matches!(
            self,
            Intrinsic::Aarch64Sha256h
                | Intrinsic::Aarch64Sha256h2
                | Intrinsic::Aarch64Sha256su0
                | Intrinsic::Aarch64Sha256su1
        )
    }

    /// Inactive sign-mask lanes do not access memory. Active lanes read exactly
    /// one scalar; faulting accesses may partially complete in hardware. SSA
    /// input vectors remain unchanged; no signal-frame register ABI is promised.
    /// QPS/QD128 gather two lanes and zero the result's upper64 bits.
    pub fn is_x86_gather(self) -> bool {
        matches!(self, crate::x86_intrinsics!(gather))
    }

    pub fn is_x86_masked_mem(self) -> bool {
        matches!(self, crate::x86_intrinsics!(masked_mem))
    }
    pub fn is_x86_masked_store(self) -> bool {
        matches!(
            self,
            Self::X86AvxVmaskmovpsStore128
                | Self::X86AvxVmaskmovpsStore256
                | Self::X86AvxVmaskmovpdStore128
                | Self::X86AvxVmaskmovpdStore256
                | Self::X86Avx2VpmaskmovdStore128
                | Self::X86Avx2VpmaskmovdStore256
                | Self::X86Avx2VpmaskmovqStore128
                | Self::X86Avx2VpmaskmovqStore256
        )
    }

    pub fn is_x86_raw_fp_convert(self) -> bool {
        self.x86_raw_fp_opcode().is_some()
    }
    pub fn is_x86_fp_compare(self) -> bool {
        self.x86_fp_compare_opcode().is_some()
    }
    pub fn x86_aes_opcode(self) -> Option<Opcode> {
        match self {
            Self::X86Aesenc128 => Some(op::AESENC),
            Self::X86Aesenclast128 => Some(op::AESENCLAST),
            Self::X86Aesdec128 => Some(op::AESDEC),
            Self::X86Aesdeclast128 => Some(op::AESDECLAST),
            Self::X86Aesimc128 => Some(op::AESIMC),
            Self::X86Aeskeygenassist128 => Some(op::AESKEYGENASSIST),
            _ => None,
        }
    }
    pub fn is_x86_pure_bits(self) -> bool {
        self.x86_pure_bits_opcode().is_some()
    }
    pub fn is_x86_fp_misc(self) -> bool {
        self.x86_fp_misc_opcode().is_some()
    }
    pub fn has_x86_round_control(self) -> bool {
        matches!(
            self.x86_fp_misc_opcode(),
            Some(op::VROUNDPS | op::VROUNDPD | Opcode::Vroundss | Opcode::Vroundsd)
        )
    }

    pub fn is_x86_legacy_raw_fp_convert(self) -> bool {
        self.x86_legacy_raw_fp_opcode().is_some()
    }
    pub fn is_x86_legacy_fp_misc(self) -> bool {
        self.x86_legacy_fp_misc_opcode().is_some()
    }
    pub fn is_x86_legacy_fp_compare(self) -> bool {
        self.x86_legacy_fp_compare_opcode().is_some()
    }
    pub fn is_x86_legacy_sign_mask(self) -> bool {
        self.x86_legacy_sign_mask_opcode().is_some()
    }
    pub fn is_x86_legacy_fp_v2(self) -> bool {
        self.x86_legacy_fp_v2_opcode().is_some()
    }
    pub fn x86_legacy_fp_v2_control(self) -> Option<(usize, i64)> {
        match self {
            Self::X86Sse41Roundps128 => Some((1, 16)),
            Self::X86Sse41Roundpd128 => Some((1, 16)),
            Self::X86Sse41Roundss => Some((1, 16)),
            Self::X86Sse41Roundsd => Some((1, 16)),
            Self::X86Sse41Dpps => Some((2, 256)),
            Self::X86Sse41Dppd => Some((2, 256)),
            _ => None,
        }
    }
    pub fn is_x86_crc32(self) -> bool {
        self.x86_crc32_opcode().is_some()
    }
    pub fn is_x86_legacy_ptest(self) -> bool {
        self == Self::X86Sse41Ptest128
    }
    pub fn x86_crc32_opcode(self) -> Option<&'static str> {
        match self {
            Self::X86Sse42Crc32b => Some("crc32"),
            Self::X86Sse42Crc32w => Some("crc32"),
            Self::X86Sse42Crc32d => Some("crc32"),
            Self::X86Sse42Crc32q => Some("crc32"),
            _ => None,
        }
    }
    pub fn is_x86_string(self) -> bool {
        self.x86_string_info().is_some()
    }
    /// Native opcode, immediate operand index, result kind (index0/mask1/flags2).
    pub fn x86_string_info(self) -> Option<(Opcode, usize, u8)> {
        match self {
            Self::X86AvxPcmpistriIndex => Some((op::VPCMPISTRI, 2, 0)),
            Self::X86AvxPcmpistri64Index => Some((op::VPCMPISTRI64, 2, 0)),
            Self::X86AvxPcmpistrmMask => Some((op::VPCMPISTRM, 2, 1)),
            Self::X86AvxPcmpistriFlags => Some((op::VPCMPISTRI, 2, 2)),
            Self::X86AvxPcmpestriIndex => Some((op::VPCMPESTRI, 4, 0)),
            Self::X86AvxPcmpestrmMask => Some((op::VPCMPESTRM, 4, 1)),
            Self::X86AvxPcmpestriFlags => Some((op::VPCMPESTRI, 4, 2)),
            Self::X86AvxPcmpestri64Index => Some((op::VPCMPESTRI64, 4, 0)),
            Self::X86AvxPcmpestrm64Mask => Some((op::VPCMPESTRM64, 4, 1)),
            Self::X86AvxPcmpestri64Flags => Some((op::VPCMPESTRI64, 4, 2)),
            Self::X86Sse42PcmpistriIndex => Some((op::PCMPISTRI, 2, 0)),
            Self::X86Sse42Pcmpistri64Index => Some((op::PCMPISTRI64, 2, 0)),
            Self::X86Sse42PcmpistrmMask => Some((op::PCMPISTRM, 2, 1)),
            Self::X86Sse42PcmpistriFlags => Some((op::PCMPISTRI, 2, 2)),
            Self::X86Sse42PcmpestriIndex => Some((op::PCMPESTRI, 4, 0)),
            Self::X86Sse42PcmpestrmMask => Some((op::PCMPESTRM, 4, 1)),
            Self::X86Sse42PcmpestriFlags => Some((op::PCMPESTRI, 4, 2)),
            Self::X86Sse42Pcmpestri64Index => Some((op::PCMPESTRI64, 4, 0)),
            Self::X86Sse42Pcmpestrm64Mask => Some((op::PCMPESTRM64, 4, 1)),
            Self::X86Sse42Pcmpestri64Flags => Some((op::PCMPESTRI64, 4, 2)),
            _ => None,
        }
    }
    pub fn is_x86_fp_horizontal_dot(self) -> bool {
        self.x86_fp_horizontal_dot_opcode().is_some()
    }
    pub fn has_x86_dot_control(self) -> bool {
        matches!(
            self,
            Self::X86AvxVdpps128 | Self::X86AvxVdpps256 | Self::X86AvxVdppd128
        )
    }
    pub fn from_name(name: &str) -> Option<Intrinsic> {
        // Sorted by name, keeping `ALL` order among equal names, so the
        // first match is the one a linear scan of `ALL` would find.
        static BY_NAME: std::sync::OnceLock<Vec<Intrinsic>> = std::sync::OnceLock::new();
        let by_name = BY_NAME.get_or_init(|| {
            let mut all = Intrinsic::ALL.to_vec();
            all.sort_by_key(|i| i.info().name);
            all
        });
        let first = by_name.partition_point(|i| i.info().name < name);
        by_name
            .get(first)
            .copied()
            .filter(|i| i.info().name == name)
    }
}

impl fmt::Display for Intrinsic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.info().name)
    }
}

#[cfg(test)]
mod from_name_tests {
    use super::Intrinsic;

    #[test]
    fn matches_a_linear_scan() {
        for &intrinsic in Intrinsic::ALL.iter() {
            let name = intrinsic.info().name;
            let scan = Intrinsic::ALL
                .iter()
                .copied()
                .find(|i| i.info().name == name);
            assert_eq!(Intrinsic::from_name(name), scan);
        }
        assert_eq!(Intrinsic::from_name(""), None);
        assert_eq!(Intrinsic::from_name("no_such_intrinsic"), None);
    }
}
