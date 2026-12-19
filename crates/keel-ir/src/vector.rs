//! Fixed-width SIMD value shapes and lane-wise arithmetic.
use crate::{BinaryOp, Type};
use std::str::FromStr;

// Spellings and shapes are in lane-type order, with widths increasing within each lane type.
macro_rules! vector_shapes {
    ($($lane:ident => $mask:ident { $($shape:ident => $text:literal,)+ })+) => {
        text_enum! {
            /// Fixed 64-, 128-, 256- or 512-bit shapes. Lane zero occupies the lowest-addressed bytes in memory.
            /// Signedness belongs to operations, as it does for scalar integer types.
            #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
            pub enum VectorType {
                $($($shape => $text,)+)+
            }
        }

        impl VectorType {
            $(const $lane: [Self; Self::WIDTHS] = [$(Self::$shape),+];)+
            const SHAPES: [[Self; Self::WIDTHS]; 8] = [$(Self::$lane),+];
            const MASKS: [[Self; Self::WIDTHS]; 8] = [$(Self::$mask),+];
            const LANE_TYPES: [Type; 8] = [$(Type::$lane),+];

            /// Returns the shape for a scalar lane type and total vector size in bytes.
            pub const fn for_lane(lane: Type, bytes: u32) -> Option<Self> {
                let width = match bytes {
                    8 => 0,
                    16 => 1,
                    32 => 2,
                    64 => 3,
                    _ => return None,
                };
                let row = match lane {
                    $(Type::$lane => Self::$lane,)+
                    _ => return None,
                };
                Some(row[width])
            }
        }
    };
}

vector_shapes! {
    I8 => I8 {
        I8x8 => "i8x8",
        I8x16 => "i8x16",
        I8x32 => "i8x32",
        I8x64 => "i8x64",
    }
    I16 => I16 {
        I16x4 => "i16x4",
        I16x8 => "i16x8",
        I16x16 => "i16x16",
        I16x32 => "i16x32",
    }
    I32 => I32 {
        I32x2 => "i32x2",
        I32x4 => "i32x4",
        I32x8 => "i32x8",
        I32x16 => "i32x16",
    }
    I64 => I64 {
        I64x1 => "i64x1",
        I64x2 => "i64x2",
        I64x4 => "i64x4",
        I64x8 => "i64x8",
    }
    F32 => I32 {
        F32x2 => "f32x2",
        F32x4 => "f32x4",
        F32x8 => "f32x8",
        F32x16 => "f32x16",
    }
    F64 => I64 {
        F64x1 => "f64x1",
        F64x2 => "f64x2",
        F64x4 => "f64x4",
        F64x8 => "f64x8",
    }
    F16 => I16 {
        F16x4 => "f16x4",
        F16x8 => "f16x8",
        F16x16 => "f16x16",
        F16x32 => "f16x32",
    }
    BF16 => I16 {
        BF16x4 => "bf16x4",
        BF16x8 => "bf16x8",
        BF16x16 => "bf16x16",
        BF16x32 => "bf16x32",
    }
}

impl VectorType {
    const WIDTHS: usize = 4;
    pub const REDUCED: [Self; 8] = [
        Self::F16x4,
        Self::F16x8,
        Self::F16x16,
        Self::F16x32,
        Self::BF16x4,
        Self::BF16x8,
        Self::BF16x16,
        Self::BF16x32,
    ];
    // Baseline shapes supported by generic vector arithmetic.
    pub const ALL_64: [Self; 6] = Self::shapes_at_width(0);
    pub const ALL_128: [Self; 6] = Self::shapes_at_width(1);
    pub const ALL_256: [Self; 6] = Self::shapes_at_width(2);
    pub const ALL_512: [Self; 6] = Self::shapes_at_width(3);
    pub const ALL: [Self; 24] = {
        let mut shapes = [Self::I8x8; 24];
        let mut i = 0;
        while i < shapes.len() {
            shapes[i] = Self::SHAPES[i % 6][i / 6];
            i += 1;
        }
        shapes
    };

    const fn shapes_at_width(width: usize) -> [Self; 6] {
        let mut shapes = [Self::I8x8; 6];
        let mut lane = 0;
        while lane < shapes.len() {
            shapes[lane] = Self::SHAPES[lane][width];
            lane += 1;
        }
        shapes
    }

    const fn lane_index(self) -> usize {
        self as usize / Self::WIDTHS
    }

    const fn width_index(self) -> usize {
        self as usize % Self::WIDTHS
    }

    pub const fn bytes(self) -> u32 {
        8 << self.width_index()
    }

    pub fn lane_type(self) -> Type {
        Self::LANE_TYPES[self.lane_index()]
    }

    pub fn lanes(self) -> u8 {
        (self.bytes() / self.lane_type().bytes().unwrap()) as u8
    }

    /// Returns the shape with the given scalar lane type and number of lanes.
    pub fn for_lanes(lane: Type, lanes: u32) -> Option<Self> {
        Self::for_lane(lane, lane.bytes()?.checked_mul(lanes)?)
    }

    /// Returns the shape with the given integer lane and total vector sizes in bytes.
    pub const fn for_integer_lane(lane_bytes: u32, bytes: u32) -> Option<Self> {
        let lane = match lane_bytes {
            1 => Type::I8,
            2 => Type::I16,
            4 => Type::I32,
            8 => Type::I64,
            _ => return None,
        };
        Self::for_lane(lane, bytes)
    }

    /// Integer lanes of the same width, used for comparison masks.
    pub const fn mask(self) -> Self {
        Self::MASKS[self.lane_index()][self.width_index()]
    }
}
impl FromStr for VectorType {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        Self::parse_name(s).ok_or(())
    }
}
text_enum! {
    /// Pure, lane-wise operations. Integer arithmetic wraps at lane width;
    /// shift counts are reduced modulo lane width independently per lane.
    /// Float operations have the corresponding scalar IEEE semantics.
    ///
    /// Integer-family semantics beyond ordinary wrapping arithmetic:
    /// - min/max compare lanes with the named signedness;
    /// - ABD computes the mathematical absolute difference and returns its low W bits;
    /// - HADD/HSUB compute floor((a +/- b)/2) in W+1 bits, then keep W bits;
    /// - RHADD computes floor((a+b+1)/2) in W+1 bits, then keeps W bits;
    /// - *_sat clamps the exact mathematical result to the named W-bit range.
    ///
    /// These portable operations do not read or update architectural FPSR.QC.
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum VectorBinaryOp {
        Iadd => "viadd",
        Isub => "visub",
        Imul => "vimul",
        And => "vand",
        Or => "vor",
        Xor => "vxor",
        Shl => "vshl",
        Ushr => "vushr",
        Sshr => "vsshr",
        Padd => "vpadd",
        Psmin => "vpsmin",
        Psmax => "vpsmax",
        Pumin => "vpumin",
        Pumax => "vpumax",
        Fpadd => "vfpadd",
        Fpmin => "vfpmin",
        Fpmax => "vfpmax",
        Smin => "vsmin",
        Smax => "vsmax",
        Umin => "vumin",
        Umax => "vumax",
        Sabd => "vsabd",
        Uabd => "vuabd",
        Shadd => "vshadd",
        Uhadd => "vuhadd",
        Srhadd => "vsrhadd",
        Urhadd => "vurhadd",
        Shsub => "vshsub",
        Uhsub => "vuhsub",
        SaddSat => "vsadd_sat",
        UaddSat => "vuadd_sat",
        SsubSat => "vssub_sat",
        UsubSat => "vusub_sat",
        Fadd => "vfadd",
        Fsub => "vfsub",
        Fmul => "vfmul",
        Fdiv => "vfdiv",
        Fmin => "vfmin",
        Fmax => "vfmax",
        Fcopysign => "vfcopysign",
    }
}

impl FromStr for VectorBinaryOp {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        Self::parse_name(s).ok_or(())
    }
}

macro_rules! lane_binary_ops {
    ($($op:ident),* $(,)?) => {
        impl VectorBinaryOp {
            /// The vector operation with the same semantics in each lane.
            pub const fn from_scalar(op: BinaryOp) -> Option<Self> {
                match op {
                    $(BinaryOp::$op => Some(Self::$op),)*
                    _ => None,
                }
            }

            /// The operation for one lane, where it has a direct scalar equivalent.
            pub const fn to_scalar(self) -> Option<BinaryOp> {
                match self {
                    $(Self::$op => Some(BinaryOp::$op),)*
                    _ => None,
                }
            }
        }
    };
}
lane_binary_ops!(
    Iadd, Isub, Imul, And, Or, Xor, Shl, Ushr, Sshr, Fadd, Fsub, Fmul, Fdiv, Fmin, Fmax, Fcopysign,
);

impl VectorBinaryOp {
    pub fn is_float(self) -> bool {
        matches!(
            self,
            Self::Fadd
                | Self::Fsub
                | Self::Fmul
                | Self::Fdiv
                | Self::Fmin
                | Self::Fmax
                | Self::Fcopysign
                | Self::Fpadd
                | Self::Fpmin
                | Self::Fpmax
        )
    }
}

text_enum! {
    /// Horizontal integer reductions. Add wraps at the input lane width; bitwise
    /// operations combine all lanes. Min/max use the named lane signedness.
    /// The scalar result has the input lane type; no reassociation of FP is implied.
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum VectorReduceOp {
        Add => "vreduce_add",
        And => "vreduce_and",
        Or => "vreduce_or",
        Xor => "vreduce_xor",
        Smin => "vreduce_smin",
        Smax => "vreduce_smax",
        Umin => "vreduce_umin",
        Umax => "vreduce_umax",
    }
}
impl VectorReduceOp {
    pub const ALL: [Self; 8] = [
        Self::Add,
        Self::And,
        Self::Or,
        Self::Xor,
        Self::Smin,
        Self::Smax,
        Self::Umin,
        Self::Umax,
    ];
    pub fn binary(self) -> VectorBinaryOp {
        match self {
            Self::Add => VectorBinaryOp::Iadd,
            Self::And => VectorBinaryOp::And,
            Self::Or => VectorBinaryOp::Or,
            Self::Xor => VectorBinaryOp::Xor,
            Self::Smin => VectorBinaryOp::Smin,
            Self::Smax => VectorBinaryOp::Smax,
            Self::Umin => VectorBinaryOp::Umin,
            Self::Umax => VectorBinaryOp::Umax,
        }
    }
}
impl FromStr for VectorReduceOp {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        Self::parse_name(s).ok_or(())
    }
}
impl VectorBinaryOp {
    /// Pair adjacent lanes of the concatenation a,b: `result[i] =
    /// binary(concat[2*i], concat[2*i+1])`. Floating operations preserve that
    /// operand order and scalar IEEE NaN/signed-zero behavior.
    pub fn pairwise_binary(self) -> Option<Self> {
        Some(match self {
            Self::Padd => Self::Iadd,
            Self::Psmin => Self::Smin,
            Self::Psmax => Self::Smax,
            Self::Pumin => Self::Umin,
            Self::Pumax => Self::Umax,
            Self::Fpadd => Self::Fadd,
            Self::Fpmin => Self::Fmin,
            Self::Fpmax => Self::Fmax,
            _ => return None,
        })
    }
}
