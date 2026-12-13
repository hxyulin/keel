//! Source-level descriptions for debuggers: the types of a source
//! language, its variables and where they live. Code generation turns
//! them into DWARF. Written
//!
//! ```text
//! dtype dt0 = base "int" signed 4
//! dtype dt1 = pointer dt0
//! dtype dt2 = struct "point" 8 { "x" dt0 0, "y" dt0 4 }
//! dtype dt3 = array dt2 10
//! dtype dt4 = typedef "point_t" dt2
//! dtype dt5 = const dt4
//! dtype dt6 = enum "color" dt0 { "red" 0, "green" 1 }
//! dglobal "origin" dt5 @origin
//! dlanguage c11
//!
//! func @f(i32) -> i32 cc(c) {
//!     ss0 = stack_slot 4, align 4
//!     ss1 = stack_slot 4, align 4
//!     dreturn dt0
//!     dscope ds0
//!     dparam "n" dt0 ss0
//!     dvar "i" dt0 ss1 in ds0
//! block0(v0: i32):
//!     v1 = stack_addr ss1 !f0:3:10 ds0
//! ```
//!
//! A dvar or dparam has a fixed home in the frame. A dvalue instead
//! observes a possibly short-lived SSA value, e.g. dvalue "x" dt0 v3
//! or dvalue "n" dt0 v0 param 0. A pair such as dvalue "p" dt2 v1, v2
//! describes adjacent pieces in memory order. If any piece disappears, the
//! binding prints as dvalue "x" dt0 unavailable. Both forms can name
//! a lexical scope with an optional trailing in ds0.
//!
//! **Scopes.** A variable is visible to the debugger where its scope's
//! code is: a `dscope`, nested in the function (`dscope ds0`) or in
//! another (`dscope ds1 in ds0`), is the instructions whose location
//! names it, wherever they end up, and those of the scopes nested in it.
//! A variable without `in` is visible in the whole function.

use crate::{EntityRef, StackSlot, Value};
use std::fmt;

crate::entity!(
    /// A source-level type in the module's table.
    DebugType,
    "dt"
);

crate::entity!(
    /// A lexical scope of a function, such as a C block.
    DebugScope,
    "ds"
);

/// The source language, which tells a debugger how to read expressions
/// and print values: `dlanguage c11`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Language {
    C89,
    C99,
    C11,
}

/// How a debugger reads a base type's bits.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Encoding {
    Signed,
    Unsigned,
    SignedChar,
    UnsignedChar,
    Bool,
    Float,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DebugTypeData {
    /// `base "unsigned int" unsigned 4`
    Base {
        name: String,
        encoding: Encoding,
        size: u32,
    },
    /// `pointer dt0`, or `pointer void`.
    Pointer(Option<DebugType>),
    /// `struct "point" 8 { "x" dt0 0, .. }`, also `union`; no name for an
    /// anonymous one; `struct "s" declared` for one never completed.
    Struct {
        name: Option<String>,
        union: bool,
        /// `None` for a declaration without a body.
        size: Option<u64>,
        members: Vec<DebugMember>,
    },
    /// `array dt0 10`, or `array dt0` with no length.
    Array { elem: DebugType, count: Option<u64> },
    /// `typedef "size_t" dt1`, or `typedef "v" void`.
    Typedef { name: String, ty: Option<DebugType> },
    /// `function dt0 (dt1, dt2, ...)`: a function type, which only appears
    /// behind a pointer, with its return type (or `void`) and parameters.
    Function {
        ret: Option<DebugType>,
        params: Vec<DebugType>,
        /// Takes more arguments than `params`.
        variadic: bool,
    },
    /// `const dt0`, or `const void`.
    Const(Option<DebugType>),
    /// `volatile dt0`, or `volatile void`.
    Volatile(Option<DebugType>),
    /// `enum "color" dt0 { "red" 0, "green" 1 }`, with no name for an
    /// anonymous one: values of base type `ty` with names for some.
    Enum {
        name: Option<String>,
        ty: DebugType,
        values: Vec<(String, i64)>,
    },
}

/// A struct member: `"x" dt0 4`, a byte offset; `"a" dt0 bits 35 5`, a
/// bit-field 5 bits wide starting 35 bits into the struct; `_ dt3 8`, an
/// anonymous struct or union whose members are found as if they were this
/// struct's.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DebugMember {
    pub name: Option<String>,
    pub ty: DebugType,
    pub location: MemberLocation,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum MemberLocation {
    Byte(u64),
    Bits { offset: u64, size: u32 },
}

/// A variable of a function, in one of its stack slots. Parameters
/// (`dparam`) are in declaration order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DebugVar {
    pub name: String,
    pub ty: DebugType,
    pub slot: StackSlot,
    /// The slot holds a pointer to the object, rather than the object.
    pub indirect: bool,
    pub param: bool,
    /// Where it is visible; `None` for the whole function.
    pub scope: Option<DebugScope>,
}

/// One SSA value or two adjacent values in increasing memory-address order.
/// The IR types give the byte widths. Neither piece is a source-level use.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum DebugBinding {
    Scalar(Value),
    Pair([Value; 2]),
}

impl DebugBinding {
    pub fn values(&self) -> &[Value] {
        match self {
            Self::Scalar(v) => std::slice::from_ref(v),
            Self::Pair(pair) => pair,
        }
    }

    pub fn remap(self, mut map: impl FnMut(Value) -> Option<Value>) -> Option<Self> {
        Some(match self {
            Self::Scalar(v) => Self::Scalar(map(v)?),
            Self::Pair([a, b]) => Self::Pair([map(a)?, map(b)?]),
        })
    }
}

/// A single source binding to SSA values. This is an observation,
/// never an operand: optimization may replace or eliminate the value.
/// An absent value still describes the variable's name and type.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub struct DebugValue {
    pub name: String,
    pub ty: DebugType,
    pub value: Option<DebugBinding>,
    /// Zero-based source parameter position, or None for a local.
    pub param: Option<u32>,
    pub scope: Option<DebugScope>,
}

impl DebugValue {
    /// A replacement can compute the same bits *before* this assignment.
    /// Only the original definition anchors the start of the location.
    pub fn live_value(&self, f: &crate::Function) -> Option<DebugBinding> {
        self.value.filter(|binding| {
            binding.values().iter().all(|&v| {
                !matches!(f.value_def(v), crate::ValueDef::Alias(_)) && f.is_value_defined(v)
            })
        })
    }
}

pub(crate) struct DebugValueLine<'a>(pub &'a DebugValue, pub Option<DebugBinding>);

impl fmt::Display for DebugValueLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("dvalue ")?;
        quoted(f, &self.0.name)?;
        write!(f, " {} ", self.0.ty)?;
        match self.1 {
            Some(DebugBinding::Scalar(v)) => write!(f, "{v}")?,
            Some(DebugBinding::Pair([a, b])) => write!(f, "{a}, {b}")?,
            None => f.write_str("unavailable")?,
        }
        if let Some(n) = self.0.param {
            write!(f, " param {n}")?;
        }
        if let Some(scope) = self.0.scope {
            write!(f, " in {scope}")?;
        }
        Ok(())
    }
}

/// A variable with static storage: `dglobal "count" dt0 @count`, at a data
/// object's address. `dglobal "count" dt0 @f.count in @f` is local to a
/// function, and `in @f ds1` to one of its scopes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DebugGlobal {
    pub name: String,
    pub ty: DebugType,
    pub symbol: String,
    /// The function it is local to. Without that function it is not described.
    pub function: Option<String>,
    /// Its scope in `function`, `None` for the outermost one.
    pub scope: Option<DebugScope>,
}

impl DebugTypeData {
    /// Every type this one refers to.
    pub fn refs(&self) -> Vec<DebugType> {
        match self {
            DebugTypeData::Base { .. } => Vec::new(),
            DebugTypeData::Function { ret, params, .. } => {
                ret.iter().chain(params).copied().collect()
            }
            DebugTypeData::Pointer(ty)
            | DebugTypeData::Typedef { ty, .. }
            | DebugTypeData::Const(ty)
            | DebugTypeData::Volatile(ty) => ty.iter().copied().collect(),
            DebugTypeData::Enum { ty, .. } => vec![*ty],
            DebugTypeData::Struct { members, .. } => members.iter().map(|m| m.ty).collect(),
            DebugTypeData::Array { elem, .. } => vec![*elem],
        }
    }
}

impl fmt::Display for Encoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Encoding::Signed => "signed",
            Encoding::Unsigned => "unsigned",
            Encoding::SignedChar => "signed_char",
            Encoding::UnsignedChar => "unsigned_char",
            Encoding::Bool => "bool",
            Encoding::Float => "float",
        })
    }
}

impl Encoding {
    pub fn from_name(name: &str) -> Option<Encoding> {
        Some(match name {
            "signed" => Encoding::Signed,
            "unsigned" => Encoding::Unsigned,
            "signed_char" => Encoding::SignedChar,
            "unsigned_char" => Encoding::UnsignedChar,
            "bool" => Encoding::Bool,
            "float" => Encoding::Float,
            _ => return None,
        })
    }
}

fn quoted(f: &mut fmt::Formatter<'_>, s: &str) -> fmt::Result {
    crate::data::write_quoted(f, s.as_bytes())
}

fn opt_type(f: &mut fmt::Formatter<'_>, ty: Option<DebugType>) -> fmt::Result {
    match ty {
        Some(ty) => write!(f, "{ty}"),
        None => f.write_str("void"),
    }
}

/// `dtype dt3 = ...`, for the module's type at `index`.
#[derive(Debug)]
pub struct DebugTypeLine<'a>(pub usize, pub &'a DebugTypeData);

impl fmt::Display for DebugTypeLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "dtype {} = ", DebugType::new(self.0))?;
        match self.1 {
            DebugTypeData::Base {
                name,
                encoding,
                size,
            } => {
                f.write_str("base ")?;
                quoted(f, name)?;
                write!(f, " {encoding} {size}")
            }
            DebugTypeData::Pointer(ty) => {
                f.write_str("pointer ")?;
                opt_type(f, *ty)
            }
            DebugTypeData::Struct {
                name,
                union,
                size,
                members,
            } => {
                f.write_str(if *union { "union" } else { "struct" })?;
                if let Some(name) = name {
                    f.write_str(" ")?;
                    quoted(f, name)?;
                }
                let Some(size) = size else {
                    return f.write_str(" declared");
                };
                write!(f, " {size} {{")?;
                for (i, m) in members.iter().enumerate() {
                    f.write_str(if i == 0 { " " } else { ", " })?;
                    match &m.name {
                        Some(name) => {
                            quoted(f, name)?;
                            f.write_str(" ")?;
                        }
                        None => f.write_str("_ ")?,
                    }
                    match m.location {
                        MemberLocation::Byte(offset) => write!(f, "{} {offset}", m.ty)?,
                        MemberLocation::Bits { offset, size } => {
                            write!(f, "{} bits {offset} {size}", m.ty)?
                        }
                    }
                }
                f.write_str(" }")
            }
            DebugTypeData::Array { elem, count } => {
                write!(f, "array {elem}")?;
                match count {
                    Some(n) => write!(f, " {n}"),
                    None => Ok(()),
                }
            }
            DebugTypeData::Typedef { name, ty } => {
                f.write_str("typedef ")?;
                quoted(f, name)?;
                f.write_str(" ")?;
                opt_type(f, *ty)
            }
            DebugTypeData::Function {
                ret,
                params,
                variadic,
            } => {
                f.write_str("function ")?;
                opt_type(f, *ret)?;
                f.write_str(" (")?;
                for (i, param) in params.iter().enumerate() {
                    write!(f, "{}{param}", if i == 0 { "" } else { ", " })?;
                }
                f.write_str(match (variadic, params.is_empty()) {
                    (false, _) => ")",
                    (true, true) => "...)",
                    (true, false) => ", ...)",
                })
            }
            DebugTypeData::Const(ty) => {
                f.write_str("const ")?;
                opt_type(f, *ty)
            }
            DebugTypeData::Volatile(ty) => {
                f.write_str("volatile ")?;
                opt_type(f, *ty)
            }
            DebugTypeData::Enum { name, ty, values } => {
                f.write_str("enum ")?;
                if let Some(name) = name {
                    quoted(f, name)?;
                    f.write_str(" ")?;
                }
                write!(f, "{ty} {{")?;
                for (i, (name, value)) in values.iter().enumerate() {
                    f.write_str(if i == 0 { " " } else { ", " })?;
                    quoted(f, name)?;
                    write!(f, " {value}")?;
                }
                f.write_str(if values.is_empty() { "}" } else { " }" })
            }
        }
    }
}

impl fmt::Display for DebugGlobal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("dglobal ")?;
        quoted(f, &self.name)?;
        write!(f, " {} {}", self.ty, crate::data::Global(&self.symbol))?;
        if let Some(function) = &self.function {
            write!(f, " in {}", crate::data::Global(function))?;
        }
        if let Some(scope) = self.scope {
            write!(f, " {scope}")?;
        }
        Ok(())
    }
}

impl fmt::Display for DebugVar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kw = if self.param { "dparam" } else { "dvar" };
        write!(f, "{kw} ")?;
        quoted(f, &self.name)?;
        write!(f, " {} {}", self.ty, self.slot)?;
        if self.indirect {
            f.write_str(" indirect")?;
        }
        if let Some(scope) = self.scope {
            write!(f, " in {scope}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Language::C89 => "c89",
            Language::C99 => "c99",
            Language::C11 => "c11",
        })
    }
}

impl Language {
    pub fn from_name(name: &str) -> Option<Language> {
        Some(match name {
            "c89" => Language::C89,
            "c99" => Language::C99,
            "c11" => Language::C11,
            _ => return None,
        })
    }
}
