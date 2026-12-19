//! Explicit baseline ARM Advanced SIMD semantics, including architectural state.
//!
//! These operations execute with the current FPCR and update FPSR as the named
//! ARM instruction specifies. In particular saturating operations accumulate
//! FPSR.QC, and floating operations may accumulate exception flags. They are
//! pinned state barriers, even when the value result is unused. This separates
//! them from portable pure clamping and modulo-width shift operations.
use crate::{Type, VectorType};
use std::{fmt, str::FromStr};

macro_rules! operations {
    ($($op:ident => ($name:literal, $operands:expr, $quad:ident, $scalar:ident)),* $(,)?) => {
        #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
        pub enum NeonIntrinsic { $($op),* }

        static FORMS: &[Form] = &[$(Form {
            name: $name,
            operands: $operands,
            quad: LaneSet::$quad,
            scalar: LaneSet::$scalar,
        }),*];

        impl NeonIntrinsic {
            pub const ALL: &'static [Self] = &[$(Self::$op),*];

            fn form(self) -> &'static Form {
                &FORMS[self as usize]
            }

            pub fn name(self) -> &'static str {
                self.form().name
            }
        }

        impl fmt::Display for NeonIntrinsic {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.name())
            }
        }

        impl FromStr for NeonIntrinsic {
            type Err = ();

            fn from_str(s: &str) -> Result<Self, ()> {
                match s {
                    $($name => Ok(Self::$op),)*
                    _ => Err(()),
                }
            }
        }
    };
}

struct Form {
    name: &'static str,
    operands: Operands,
    quad: LaneSet,
    scalar: LaneSet,
}

#[derive(Clone, Copy)]
enum LaneSet {
    Empty,
    All,
    Integers,
    I8ToI32,
    I16ToI64,
    I16OrI32,
    I32OrI64,
    I8,
    I16,
    I32,
    I64,
    Floats,
    F32,
    F64,
}

impl LaneSet {
    fn accepts(self, ty: Type) -> bool {
        use Type::*;
        match self {
            Self::Empty => false,
            Self::All => matches!(ty, I8 | I16 | I32 | I64 | F32 | F64),
            Self::Integers => matches!(ty, I8 | I16 | I32 | I64),
            Self::I8ToI32 => matches!(ty, I8 | I16 | I32),
            Self::I16ToI64 => matches!(ty, I16 | I32 | I64),
            Self::I16OrI32 => matches!(ty, I16 | I32),
            Self::I32OrI64 => matches!(ty, I32 | I64),
            Self::I8 => ty == I8,
            Self::I16 => ty == I16,
            Self::I32 => ty == I32,
            Self::I64 => ty == I64,
            Self::Floats => matches!(ty, F32 | F64),
            Self::F32 => ty == F32,
            Self::F64 => ty == F64,
        }
    }
}

use Operands::*;
use ShiftKind::*;
use Transfer::*;

operations! {
    // IR name, operand layout, legal Q result lanes and legal scalar result types.
    Cls => ("neon_cls", IntegerMisc(1), I8ToI32, Empty),
    Rbit => ("neon_rbit", IntegerMisc(1), I8, Empty),
    Mla => ("neon_mla", IntegerMisc(3), I8ToI32, Empty),
    Mls => ("neon_mls", IntegerMisc(3), I8ToI32, Empty),
    Saba => ("neon_saba", IntegerMisc(3), I8ToI32, Empty),
    Uaba => ("neon_uaba", IntegerMisc(3), I8ToI32, Empty),
    Sadalp => ("neon_sadalp", PairwiseLong, I16ToI64, Empty),
    Uadalp => ("neon_uadalp", PairwiseLong, I16ToI64, Empty),
    Ld1 => ("neon_ld1", Interleaved.load(1), All, Empty),
    Ld1Lane => ("neon_ld1_lane", Lane.load(1), All, Empty),
    Ld1R => ("neon_ld1r", Replicate.load(1), All, Empty),
    Ld2 => ("neon_ld2", Interleaved.load(2), All, Empty),
    Ld2Lane => ("neon_ld2_lane", Lane.load(2), All, Empty),
    Ld2R => ("neon_ld2r", Replicate.load(2), All, Empty),
    Ld3 => ("neon_ld3", Interleaved.load(3), All, Empty),
    Ld3Lane => ("neon_ld3_lane", Lane.load(3), All, Empty),
    Ld3R => ("neon_ld3r", Replicate.load(3), All, Empty),
    Ld4 => ("neon_ld4", Interleaved.load(4), All, Empty),
    Ld4Lane => ("neon_ld4_lane", Lane.load(4), All, Empty),
    Ld4R => ("neon_ld4r", Replicate.load(4), All, Empty),
    Ld1x2 => ("neon_ld1x2", Contiguous.load(2), All, Empty),
    Ld1x3 => ("neon_ld1x3", Contiguous.load(3), All, Empty),
    Ld1x4 => ("neon_ld1x4", Contiguous.load(4), All, Empty),
    St1 => ("neon_st1", Interleaved.store(1), All, Empty),
    St1Lane => ("neon_st1_lane", Lane.store(1), All, Empty),
    St2 => ("neon_st2", Interleaved.store(2), All, Empty),
    St2Lane => ("neon_st2_lane", Lane.store(2), All, Empty),
    St3 => ("neon_st3", Interleaved.store(3), All, Empty),
    St3Lane => ("neon_st3_lane", Lane.store(3), All, Empty),
    St4 => ("neon_st4", Interleaved.store(4), All, Empty),
    St4Lane => ("neon_st4_lane", Lane.store(4), All, Empty),
    St1x2 => ("neon_st1x2", Contiguous.store(2), All, Empty),
    St1x3 => ("neon_st1x3", Contiguous.store(3), All, Empty),
    St1x4 => ("neon_st1x4", Contiguous.store(4), All, Empty),
    Sqadd => ("neon_sqadd", Same(2), Integers, Integers),
    Uqadd => ("neon_uqadd", Same(2), Integers, Integers),
    Sqsub => ("neon_sqsub", Same(2), Integers, Integers),
    Uqsub => ("neon_uqsub", Same(2), Integers, Integers),
    Suqadd => ("neon_suqadd", Same(2), Integers, Integers),
    Usqadd => ("neon_usqadd", Same(2), Integers, Integers),
    Sqabs => ("neon_sqabs", Same(1), Integers, Integers),
    Sqneg => ("neon_sqneg", Same(1), Integers, Integers),
    Sqshl => ("neon_sqshl", Same(2), Integers, Integers),
    Uqshl => ("neon_uqshl", Same(2), Integers, Integers),
    Sqrshl => ("neon_sqrshl", Same(2), Integers, Integers),
    Uqrshl => ("neon_uqrshl", Same(2), Integers, Integers),
    Srshl => ("neon_srshl", Same(2), Integers, I64),
    Urshl => ("neon_urshl", Same(2), Integers, I64),
    Sqdmulh => ("neon_sqdmulh", Same(2), I16OrI32, I16OrI32),
    Sqrdmulh => ("neon_sqrdmulh", Same(2), I16OrI32, I16OrI32),
    Fmla => ("neon_fmla", Same(3), Floats, Floats),
    Fmls => ("neon_fmls", Same(3), Floats, Floats),
    Fmulx => ("neon_fmulx", Same(2), Floats, Floats),
    Fabd => ("neon_fabd", Same(2), Floats, Floats),
    Frecpx => ("neon_frecpx", Same(1), Empty, Floats),
    Frecpe => ("neon_frecpe", Same(1), Floats, Floats),
    Frsqrte => ("neon_frsqrte", Same(1), Floats, Floats),
    Frecps => ("neon_frecps", Same(2), Floats, Floats),
    Frsqrts => ("neon_frsqrts", Same(2), Floats, Floats),
    Urecpe => ("neon_urecpe", Same(1), I32, Empty),
    Ursqrte => ("neon_ursqrte", Same(1), I32, Empty),
    Frinta => ("neon_frinta", Same(1), Floats, Floats),
    Frintx => ("neon_frintx", Same(1), Floats, Floats),
    Frinti => ("neon_frinti", Same(1), Floats, Empty),
    Fminnm => ("neon_fminnm", Same(2), Floats, Floats),
    Fmaxnm => ("neon_fmaxnm", Same(2), Floats, Floats),
    Pmul => ("neon_pmul", Same(2), I8, Empty),
    ReadFpsr => ("neon_read_fpsr", Status(0), Empty, Empty),
    SwapFpsr => ("neon_swap_fpsr", Status(1), Empty, Empty),
    ReadFpcr => ("neon_read_fpcr", Status(0), Empty, Empty),
    SwapFpcr => ("neon_swap_fpcr", Status(1), Empty, Empty),
    Saddl => ("neon_saddl", Long(2), I16ToI64, Empty),
    Uaddl => ("neon_uaddl", Long(2), I16ToI64, Empty),
    Ssubl => ("neon_ssubl", Long(2), I16ToI64, Empty),
    Usubl => ("neon_usubl", Long(2), I16ToI64, Empty),
    Smull => ("neon_smull", Long(2), I16ToI64, Empty),
    Umull => ("neon_umull", Long(2), I16ToI64, Empty),
    Sabdl => ("neon_sabdl", Long(2), I16ToI64, Empty),
    Uabdl => ("neon_uabdl", Long(2), I16ToI64, Empty),
    Sqdmull => ("neon_sqdmull", Long(2), I32OrI64, I32OrI64),
    Pmull => ("neon_pmull", Long(2), I16, Empty),
    Smlal => ("neon_smlal", Long(3), I16ToI64, Empty),
    Umlal => ("neon_umlal", Long(3), I16ToI64, Empty),
    Smlsl => ("neon_smlsl", Long(3), I16ToI64, Empty),
    Umlsl => ("neon_umlsl", Long(3), I16ToI64, Empty),
    Sabal => ("neon_sabal", Long(3), I16ToI64, Empty),
    Uabal => ("neon_uabal", Long(3), I16ToI64, Empty),
    Sqdmlal => ("neon_sqdmlal", Long(3), I32OrI64, I32OrI64),
    Sqdmlsl => ("neon_sqdmlsl", Long(3), I32OrI64, I32OrI64),
    Saddw => ("neon_saddw", WideAndNarrow, I16ToI64, Empty),
    Uaddw => ("neon_uaddw", WideAndNarrow, I16ToI64, Empty),
    Ssubw => ("neon_ssubw", WideAndNarrow, I16ToI64, Empty),
    Usubw => ("neon_usubw", WideAndNarrow, I16ToI64, Empty),
    Sqxtn => ("neon_sqxtn", Narrow(1), I8ToI32, I8ToI32),
    Uqxtn => ("neon_uqxtn", Narrow(1), I8ToI32, I8ToI32),
    Sqxtun => ("neon_sqxtun", Narrow(1), I8ToI32, I8ToI32),
    Addhn => ("neon_addhn", Narrow(2), I8ToI32, Empty),
    Raddhn => ("neon_raddhn", Narrow(2), I8ToI32, Empty),
    Subhn => ("neon_subhn", Narrow(2), I8ToI32, Empty),
    Rsubhn => ("neon_rsubhn", Narrow(2), I8ToI32, Empty),
    Shrn => ("neon_shrn", Shift(1, Narrowing), I8ToI32, Empty),
    Rshrn => ("neon_rshrn", Shift(1, Narrowing), I8ToI32, Empty),
    Sqshrn => ("neon_sqshrn", Shift(1, Narrowing), I8ToI32, I8ToI32),
    Uqshrn => ("neon_uqshrn", Shift(1, Narrowing), I8ToI32, I8ToI32),
    Sqrshrn => ("neon_sqrshrn", Shift(1, Narrowing), I8ToI32, I8ToI32),
    Uqrshrn => ("neon_uqrshrn", Shift(1, Narrowing), I8ToI32, I8ToI32),
    Sqshrun => ("neon_sqshrun", Shift(1, Narrowing), I8ToI32, I8ToI32),
    Sqrshrun => ("neon_sqrshrun", Shift(1, Narrowing), I8ToI32, I8ToI32),
    SshrImm => ("neon_sshr_imm", Shift(1, Right), Integers, I64),
    UshrImm => ("neon_ushr_imm", Shift(1, Right), Integers, I64),
    SrshrImm => ("neon_srshr_imm", Shift(1, Right), Integers, I64),
    UrshrImm => ("neon_urshr_imm", Shift(1, Right), Integers, I64),
    Sri => ("neon_sri", Shift(2, Right), Integers, I64),
    ShlImm => ("neon_shl_imm", Shift(1, Left), Integers, I64),
    SqshlImm => ("neon_sqshl_imm", Shift(1, Left), Integers, Integers),
    UqshlImm => ("neon_uqshl_imm", Shift(1, Left), Integers, Integers),
    Sqshlu => ("neon_sqshlu", Shift(1, Left), Integers, Integers),
    Sli => ("neon_sli", Shift(2, Left), Integers, I64),
    Ssra => ("neon_ssra", Shift(2, Right), Integers, I64),
    Usra => ("neon_usra", Shift(2, Right), Integers, I64),
    Srsra => ("neon_srsra", Shift(2, Right), Integers, I64),
    Ursra => ("neon_ursra", Shift(2, Right), Integers, I64),
    Sshl => ("neon_sshl", Same(2), Integers, I64),
    Ushl => ("neon_ushl", Same(2), Integers, I64),
    Scvtf => ("neon_scvtf", IntToFloat(false), Floats, Floats),
    Ucvtf => ("neon_ucvtf", IntToFloat(false), Floats, Floats),
    Fcvtas => ("neon_fcvtas", FloatToInt(false), I32OrI64, I32OrI64),
    Fcvtau => ("neon_fcvtau", FloatToInt(false), I32OrI64, I32OrI64),
    Fcvtms => ("neon_fcvtms", FloatToInt(false), I32OrI64, I32OrI64),
    Fcvtmu => ("neon_fcvtmu", FloatToInt(false), I32OrI64, I32OrI64),
    Fcvtns => ("neon_fcvtns", FloatToInt(false), I32OrI64, I32OrI64),
    Fcvtnu => ("neon_fcvtnu", FloatToInt(false), I32OrI64, I32OrI64),
    Fcvtps => ("neon_fcvtps", FloatToInt(false), I32OrI64, I32OrI64),
    Fcvtpu => ("neon_fcvtpu", FloatToInt(false), I32OrI64, I32OrI64),
    Fcvtzs => ("neon_fcvtzs", FloatToInt(false), I32OrI64, I32OrI64),
    Fcvtzu => ("neon_fcvtzu", FloatToInt(false), I32OrI64, I32OrI64),
    ScvtfFixed => ("neon_scvtf_fixed", IntToFloat(true), Floats, Floats),
    UcvtfFixed => ("neon_ucvtf_fixed", IntToFloat(true), Floats, Floats),
    FcvtzsFixed => ("neon_fcvtzs_fixed", FloatToInt(true), I32OrI64, I32OrI64),
    FcvtzuFixed => ("neon_fcvtzu_fixed", FloatToInt(true), I32OrI64, I32OrI64),
    Fcvtl => ("neon_fcvtl", FloatWiden(VectorType::F32x4), F64, Empty),
    Fcvtn => ("neon_fcvtn", FloatNarrow(VectorType::F64x2), F32, Empty),
    Fcvtxn => ("neon_fcvtxn", FloatNarrow(VectorType::F64x2), F32, F32),
    Fcvthl => ("neon_fcvthl", FloatWiden(VectorType::I16x8), F32, Empty),
    Fcvthn => ("neon_fcvthn", FloatNarrow(VectorType::F32x4), I16, Empty),
    Sdot => ("neon_sdot", Same(3), Empty, Empty),
    Udot => ("neon_udot", Same(3), Empty, Empty),
    SdotLane => ("neon_sdot_lane", Same(4), Empty, Empty),
    UdotLane => ("neon_udot_lane", Same(4), Empty, Empty),
    Smmla => ("neon_smmla", Same(3), Empty, Empty),
    Ummla => ("neon_ummla", Same(3), Empty, Empty),
    Usmmla => ("neon_usmmla", Same(3), Empty, Empty),
    Bfdot => ("neon_bfdot", Same(3), Empty, Empty),
    Bfmmla => ("neon_bfmmla", Same(3), Empty, Empty),
    Bfcvtn => ("neon_bfcvtn", Same(1), Empty, Empty),
    Bfcvtn2 => ("neon_bfcvtn2", Same(2), Empty, Empty),
    Faddv => ("neon_faddv", FloatReduce, Empty, Empty),
    Fminv => ("neon_fminv", FloatReduce, Empty, Empty),
    Fmaxv => ("neon_fmaxv", FloatReduce, Empty, Empty),
    Fminnmv => ("neon_fminnmv", FloatReduce, Empty, Empty),
    Fmaxnmv => ("neon_fmaxnmv", FloatReduce, Empty, Empty),
    Saddlv => ("neon_saddlv", IntReduce, Empty, Empty),
    Uaddlv => ("neon_uaddlv", IntReduce, Empty, Empty),
    Fabs => ("neon_fabs", Same(1), Floats, Floats),
    Fneg => ("neon_fneg", Same(1), Floats, Floats),
    Fsqrt => ("neon_fsqrt", Same(1), Floats, Floats),
    Frintn => ("neon_frintn", Same(1), Floats, Floats),
    Frintp => ("neon_frintp", Same(1), Floats, Floats),
    Frintm => ("neon_frintm", Same(1), Floats, Floats),
    Frintz => ("neon_frintz", Same(1), Floats, Floats),
    Fadd => ("neon_fadd", Same(2), Floats, Floats),
    Fsub => ("neon_fsub", Same(2), Floats, Floats),
    Fmul => ("neon_fmul", Same(2), Floats, Floats),
    Fdiv => ("neon_fdiv", Same(2), Floats, Floats),
    Fmin => ("neon_fmin", Same(2), Floats, Floats),
    Fmax => ("neon_fmax", Same(2), Floats, Floats),
    Faddp => ("neon_faddp", FloatPair, Floats, Floats),
    Fminp => ("neon_fminp", FloatPair, Floats, Floats),
    Fmaxp => ("neon_fmaxp", FloatPair, Floats, Floats),
    Fminnmp => ("neon_fminnmp", FloatPair, Floats, Floats),
    Fmaxnmp => ("neon_fmaxnmp", FloatPair, Floats, Floats),
    Fcmeq => ("neon_fcmeq", FloatCompare, I32OrI64, I32OrI64),
    Fcmge => ("neon_fcmge", FloatCompare, I32OrI64, I32OrI64),
    Fcmgt => ("neon_fcmgt", FloatCompare, I32OrI64, I32OrI64),
    Facge => ("neon_facge", FloatCompare, I32OrI64, I32OrI64),
    Facgt => ("neon_facgt", FloatCompare, I32OrI64, I32OrI64),
    Tbl1 => ("neon_tbl1", Table { registers: 1, extend: false }, I8, Empty),
    Tbl2 => ("neon_tbl2", Table { registers: 2, extend: false }, I8, Empty),
    Tbl3 => ("neon_tbl3", Table { registers: 3, extend: false }, I8, Empty),
    Tbl4 => ("neon_tbl4", Table { registers: 4, extend: false }, I8, Empty),
    Tbx1 => ("neon_tbx1", Table { registers: 1, extend: true }, I8, Empty),
    Tbx2 => ("neon_tbx2", Table { registers: 2, extend: true }, I8, Empty),
    Tbx3 => ("neon_tbx3", Table { registers: 3, extend: true }, I8, Empty),
    Tbx4 => ("neon_tbx4", Table { registers: 4, extend: true }, I8, Empty),
}

/// Source operands for a Q result. D and scalar results adjust this shape
/// where the encoding uses a shorter vector or a different scalar lane.
#[derive(Clone, Copy)]
enum Operands {
    Same(usize),
    Status(usize),
    IntegerMisc(usize),
    PairwiseLong,
    Table { registers: usize, extend: bool },
    FloatPair,
    FloatCompare,
    FloatToInt(bool),
    IntToFloat(bool),
    FloatWiden(VectorType),
    FloatNarrow(VectorType),
    FloatReduce,
    IntReduce,
    Shift(usize, ShiftKind),
    Long(usize),
    WideAndNarrow,
    Narrow(usize),
    Memory(NeonMemory),
}

#[derive(Clone, Copy)]
enum ShiftKind {
    Left,
    Right,
    Narrowing,
}

impl Operands {
    fn arity(self) -> usize {
        match self {
            Self::Same(n)
            | Self::Status(n)
            | Self::IntegerMisc(n)
            | Self::Long(n)
            | Self::Narrow(n) => n,
            Self::FloatWiden(_) | Self::FloatNarrow(_) | Self::FloatReduce | Self::IntReduce => 1,
            Self::FloatToInt(scale) | Self::IntToFloat(scale) => 1 + usize::from(scale),
            Self::PairwiseLong | Self::FloatPair | Self::FloatCompare | Self::WideAndNarrow => 2,
            Self::Table { registers, extend } => registers + 1 + usize::from(extend),
            Self::Shift(inputs, _) => inputs + 1,
            Self::Memory(m) => {
                1 + if m.store || m.lane {
                    usize::from(m.count)
                } else {
                    0
                } + usize::from(m.lane)
            }
        }
    }
}

impl NeonIntrinsic {
    fn operands(self) -> Operands {
        self.form().operands
    }

    pub fn arity(self) -> usize {
        self.operands().arity()
    }

    /// Dot products, matrix products and BF16 narrowing require optional CPU features.
    pub fn is_ml(self) -> bool {
        matches!(
            self,
            Self::Sdot
                | Self::Udot
                | Self::SdotLane
                | Self::UdotLane
                | Self::Smmla
                | Self::Ummla
                | Self::Usmmla
                | Self::Bfdot
                | Self::Bfmmla
                | Self::Bfcvtn
                | Self::Bfcvtn2
        )
    }

    pub fn is_status(self) -> bool {
        matches!(self.operands(), Operands::Status(_))
    }
    /// State swaps return
    /// the previous register value, then write the low architecturally defined
    /// bits of the i64 operand. Reserved bits follow the ARM register rules.
    pub fn accepts(self, ty: Type) -> bool {
        if ty == Type::F16 {
            return self == Self::Faddv;
        }
        if matches!(ty, Type::Vector(VectorType::F16x4 | VectorType::F16x8)) {
            return matches!(
                self,
                Self::Fadd
                    | Self::Fsub
                    | Self::Fmul
                    | Self::Fmla
                    | Self::Fmls
                    | Self::Fmax
                    | Self::Fmin
            );
        }
        if self.is_ml() {
            return ty
                == Type::Vector(match self {
                    Self::Bfcvtn => VectorType::BF16x4,
                    Self::Bfcvtn2 => VectorType::BF16x8,
                    Self::Bfdot | Self::Bfmmla => VectorType::F32x4,
                    _ => VectorType::I32x4,
                });
        }
        let form = self.form();
        match form.operands {
            Status(_) => return ty == Type::I64,
            FloatReduce => return ty == Type::F32,
            IntReduce => return matches!(ty, Type::I16 | Type::I32 | Type::I64),
            _ => {}
        }
        let Some(shape) = ty.vector() else {
            return form.scalar.accepts(ty);
        };
        if shape.bytes() == 8 && !matches!(form.operands, Memory(_) | IntegerMisc(_) | PairwiseLong)
        {
            // A one-lane 64-bit value requires the scalar encoding.
            if shape.lanes() == 1 {
                return form.scalar.accepts(shape.lane_type());
            }
            // Widening produces Q; narrowing can return an exact D half.
            if matches!(form.operands, Long(_) | WideAndNarrow | FloatWiden(_)) {
                return false;
            }
        }
        matches!(shape.bytes(), 8 | 16) && form.quad.accepts(shape.lane_type())
    }
}

impl NeonIntrinsic {
    /// Typed input shapes; long operations consume the low half of their
    /// narrower inputs. Narrow operations write low lanes and zero all higher
    /// lanes. High placement/extraction can be expressed with vshuffle.
    pub fn operand_types(self, result: Type) -> Option<Vec<Type>> {
        if !self.accepts(result) {
            return None;
        }
        if self.is_ml() {
            use VectorType::*;
            let v = Type::Vector;
            return Some(match self {
                Self::Bfcvtn => vec![v(F32x4)],
                Self::Bfcvtn2 => vec![v(BF16x4), v(F32x4)],
                Self::Bfdot | Self::Bfmmla => vec![result, v(BF16x8), v(BF16x8)],
                Self::SdotLane | Self::UdotLane => vec![result, v(I8x16), v(I8x16), Type::I32],
                _ => vec![result, v(I8x16), v(I8x16)],
            });
        }
        if result == Type::F16 {
            return Some(vec![Type::Vector(VectorType::F16x8)]);
        }
        if self.is_integer_misc() {
            let v = result.vector().unwrap();
            return Some(if matches!(self.operands(), PairwiseLong) {
                let lane_bytes = v.lane_type().bytes().unwrap() / 2;
                let source = VectorType::for_integer_lane(lane_bytes, v.bytes()).unwrap();
                vec![result, Type::Vector(source)]
            } else {
                vec![result; self.arity()]
            });
        }
        if self.accepts_scalar(result) {
            return Some(self.scalar_operands(result));
        }
        if let Some(shape) = result.vector()
            && shape.lanes() == 1
            && self.accepts_scalar(shape.lane_type())
        {
            return Some(
                self.scalar_operands(shape.lane_type())
                    .into_iter()
                    .map(|t| {
                        if (t == Type::I32 && self.immediate_range(result).is_some())
                            || t.is_vector()
                        {
                            t
                        } else {
                            Type::Vector(VectorType::for_lane(t, 8).unwrap())
                        }
                    })
                    .collect(),
            );
        }
        if let Some(m) = self.memory() {
            let mut types = vec![Type::Ptr];
            if m.store || m.lane {
                types.extend(std::iter::repeat_n(result, m.count as usize));
            }
            if m.lane {
                types.push(Type::I32);
            }
            return Some(types);
        }
        if let Some(shape) = result.vector()
            && shape.bytes() == 8
        {
            let q = VectorType::for_lane(shape.lane_type(), 16).unwrap();
            let inputs = self.operand_types(Type::Vector(q))?;
            // Narrowing consumes Q. Table registers are always 16 bytes even
            // when indices, fallback and result have only eight lanes.
            return Some(
                inputs
                    .into_iter()
                    .enumerate()
                    .map(|(i, t)| {
                        if self.changes_width() || matches!(self.operands(), FloatNarrow(_)) {
                            return t;
                        }
                        if let Operands::Table { registers, extend } = self.operands() {
                            let start = usize::from(extend);
                            if (start..start + registers).contains(&i) {
                                return t;
                            }
                        }
                        if let Some(v) = t.vector() {
                            Type::Vector(VectorType::for_lane(v.lane_type(), 8).unwrap())
                        } else {
                            t
                        }
                    })
                    .collect(),
            );
        }
        let relative = |factor: u32, divide: bool| {
            let bytes = result.vector().unwrap().lane_type().bytes().unwrap();
            let bytes = if divide {
                bytes / factor
            } else {
                bytes * factor
            };
            Type::Vector(VectorType::for_integer_lane(bytes, 16).unwrap())
        };
        let float_vector = || {
            Type::Vector(if result == Type::Vector(VectorType::I32x4) {
                VectorType::F32x4
            } else {
                VectorType::F64x2
            })
        };
        Some(match self.operands() {
            FloatCompare => vec![float_vector(); 2],
            IntToFloat(scale) => with_scale(Type::Vector(result.vector().unwrap().mask()), scale),
            FloatToInt(scale) => with_scale(float_vector(), scale),
            FloatWiden(source) | FloatNarrow(source) => vec![Type::Vector(source)],
            FloatReduce => vec![Type::Vector(VectorType::F32x4)],
            IntReduce => vec![Type::Vector(match result {
                Type::I16 => VectorType::I8x16,
                Type::I32 => VectorType::I16x8,
                Type::I64 => VectorType::I32x4,
                _ => unreachable!(),
            })],
            Shift(inputs, kind) => {
                let source = if matches!(kind, Narrowing) {
                    relative(2, false)
                } else {
                    result
                };
                let mut types = vec![source; inputs];
                types.push(Type::I32);
                types
            }
            Long(2) => vec![relative(2, true); 2],
            Long(_) => vec![result, relative(2, true), relative(2, true)],
            WideAndNarrow => vec![result, relative(2, true)],
            Narrow(n) => vec![relative(2, false); n],
            form => vec![result; form.arity()],
        })
    }

    pub fn changes_width(self) -> bool {
        matches!(
            self.operands(),
            Shift(_, Narrowing) | Operands::Long(_) | Operands::WideAndNarrow | Operands::Narrow(_)
        )
    }

    /// Architectural immediate shifts require a literal i32 SSA constant.
    /// Right shifts include the full lane width; left shifts include zero.
    pub fn immediate_range(self, result: Type) -> Option<std::ops::RangeInclusive<i64>> {
        if !self.accepts(result) {
            return None;
        }
        if matches!(self, Self::SdotLane | Self::UdotLane) {
            return Some(0..=3);
        }
        if self.memory().is_some_and(|m| m.lane) {
            return Some(0..=i64::from(result.vector()?.lanes() - 1));
        }
        let width = i64::from(result.vector().map_or(result, |v| v.lane_type()).bytes()? * 8);
        match self.operands() {
            Shift(_, Left) => Some(0..=width - 1),
            FloatToInt(true) | IntToFloat(true) | Shift(..) => Some(1..=width),
            _ => None,
        }
    }

    pub fn is_conversion(self) -> bool {
        matches!(
            self.operands(),
            Operands::FloatToInt(_) | Operands::IntToFloat(_) | FloatWiden(_) | FloatNarrow(_)
        )
    }

    pub fn is_reduction(self) -> bool {
        matches!(self.operands(), Operands::FloatReduce | Operands::IntReduce)
    }

    pub fn is_table(self) -> bool {
        matches!(self.operands(), Operands::Table { .. })
    }

    pub fn is_float_comparison(self) -> bool {
        matches!(self.operands(), Operands::FloatCompare)
    }
}

fn with_scale(source: Type, scale: bool) -> Vec<Type> {
    if scale {
        vec![source, Type::I32]
    } else {
        vec![source]
    }
}

/// Exact-width structured transfers. Contiguous LD1 lists differ from
/// interleaved LD2/3/4; lane and replicate operations touch one element per
/// structure. Address writeback is explicit ptradd in SSA.
#[derive(Clone, Copy, Debug)]
pub struct NeonMemory {
    pub count: u8,
    pub store: bool,
    pub lane: bool,
    pub replicate: bool,
    pub interleaved: bool,
}
enum Transfer {
    Interleaved,
    Contiguous,
    Lane,
    Replicate,
}

impl Transfer {
    const fn load(self, count: u8) -> Operands {
        self.operands(count, false)
    }

    const fn store(self, count: u8) -> Operands {
        self.operands(count, true)
    }

    const fn operands(self, count: u8, store: bool) -> Operands {
        Memory(NeonMemory {
            count,
            store,
            lane: matches!(self, Self::Lane),
            replicate: matches!(self, Self::Replicate),
            interleaved: !matches!(self, Self::Contiguous),
        })
    }
}

impl NeonIntrinsic {
    pub fn memory(self) -> Option<NeonMemory> {
        match self.operands() {
            Memory(memory) => Some(memory),
            _ => None,
        }
    }

    pub fn arity_for(self, ty: Type) -> usize {
        let scalar = ty
            .vector()
            .filter(|v| v.lanes() == 1)
            .map_or(ty, VectorType::lane_type);
        if self.accepts_scalar(scalar) {
            self.scalar_operands(scalar).len()
        } else {
            self.arity()
        }
    }
    pub fn result_count(self) -> usize {
        self.memory()
            .map_or(1, |m| if m.store { 0 } else { m.count as usize })
    }
}

impl NeonIntrinsic {
    /// Scalar Advanced SIMD legal widths; integer SSA values travel through
    /// the low B/H/S/D register lane at the instruction boundary.
    pub fn accepts_scalar(self, ty: Type) -> bool {
        self.form().scalar.accepts(ty)
    }
    pub fn scalar_operands(self, ty: Type) -> Vec<Type> {
        use NeonIntrinsic::*;
        let int = if ty == Type::F32 {
            Type::I32
        } else {
            Type::I64
        };
        let float = if ty == Type::I32 {
            Type::F32
        } else {
            Type::F64
        };
        let wide = match ty {
            Type::I8 => Type::I16,
            Type::I16 => Type::I32,
            _ => Type::I64,
        };
        let narrow = if ty == Type::I32 {
            Type::I16
        } else {
            Type::I32
        };
        match self.operands() {
            IntToFloat(scale) => with_scale(int, scale),
            FloatToInt(scale) => with_scale(float, scale),
            FloatCompare => vec![float; 2],
            FloatNarrow(_) if self == Fcvtxn => vec![Type::F64],
            FloatPair => vec![Type::Vector(if ty == Type::F32 {
                VectorType::F32x2
            } else {
                VectorType::F64x2
            })],
            Narrow(1) => vec![wide],
            Shift(_, Narrowing) if !matches!(self, Shrn | Rshrn) => vec![wide, Type::I32],
            Long(_) if self == Sqdmull => vec![narrow; 2],
            Long(_) if matches!(self, Sqdmlal | Sqdmlsl) => vec![ty, narrow, narrow],
            Shift(inputs, Left | Right) => {
                let mut types = vec![ty; inputs];
                types.push(Type::I32);
                types
            }
            form => vec![ty; form.arity()],
        }
    }

    /// Additional baseline integer lane and accumulator families.
    pub fn is_integer_misc(self) -> bool {
        matches!(
            self.operands(),
            Operands::IntegerMisc(_) | Operands::PairwiseLong
        )
    }
}
