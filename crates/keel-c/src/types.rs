//! C type identities and explicit compilation-local storage queries.
//! Native targets use LP64; the freestanding Thumb and Wasm targets use ILP32.

use bumpalo::Bump;
use keel_ir::fxhash::FxHashMap as HashMap;
use keel_ir::{Layout, Type, VectorType};

/// Validated C storage models, independent of host and IR/backend selection.
/// This controls long/pointer storage only, not char, extended FP or call ABI.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct CDataLayout {
    long_bytes: u64,
    pointer_bytes: u64,
}

impl CDataLayout {
    pub(crate) const NATIVE_LP64: Self = Self {
        long_bytes: 8,
        pointer_bytes: 8,
    };
    #[cfg(test)]
    pub(crate) const WASM32: Self = Self::ILP32;
    pub(crate) const ILP32: Self = Self {
        long_bytes: 4,
        pointer_bytes: 4,
    };

    pub(crate) const fn pointer_bytes(self) -> u64 {
        self.pointer_bytes
    }
    pub(crate) const fn pointer_align(self) -> u64 {
        self.pointer_bytes
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum IntKind {
    Bool,
    Char,
    SChar,
    UChar,
    Short,
    UShort,
    Int,
    UInt,
    Long,
    ULong,
    LLong,
    ULLong,
    Int128,
    UInt128,
    /// Distinct plain char on targets where it is unsigned.
    UPlainChar,
}

impl IntKind {
    /// Compatibility query for native LP64, independent of any `Types` instance.
    pub fn size(self) -> u64 {
        self.size_with_layout(CDataLayout::NATIVE_LP64)
    }

    pub fn size_with_layout(self, layout: CDataLayout) -> u64 {
        match self {
            IntKind::Bool
            | IntKind::Char
            | IntKind::SChar
            | IntKind::UChar
            | IntKind::UPlainChar => 1,
            IntKind::Short | IntKind::UShort => 2,
            IntKind::Int | IntKind::UInt => 4,
            IntKind::Long | IntKind::ULong => layout.long_bytes,
            IntKind::LLong | IntKind::ULLong => 8,
            IntKind::Int128 | IntKind::UInt128 => 16,
        }
    }

    pub fn signed(self) -> bool {
        matches!(
            self,
            IntKind::Char
                | IntKind::SChar
                | IntKind::Short
                | IntKind::Int
                | IntKind::Long
                | IntKind::LLong
                | IntKind::Int128
        )
    }

    /// The conversion rank: which of two types wins the usual arithmetic
    /// conversions.
    pub fn rank(self) -> u8 {
        match self {
            IntKind::Bool => 0,
            IntKind::Char | IntKind::SChar | IntKind::UChar | IntKind::UPlainChar => 1,
            IntKind::Short | IntKind::UShort => 2,
            IntKind::Int | IntKind::UInt => 3,
            IntKind::Long | IntKind::ULong => 4,
            IntKind::LLong | IntKind::ULLong => 5,
            IntKind::Int128 | IntKind::UInt128 => 6,
        }
    }

    pub fn to_unsigned(self) -> IntKind {
        match self {
            IntKind::Char | IntKind::SChar | IntKind::UPlainChar => IntKind::UChar,
            IntKind::Short => IntKind::UShort,
            IntKind::Int => IntKind::UInt,
            IntKind::Long => IntKind::ULong,
            IntKind::LLong => IntKind::ULLong,
            IntKind::Int128 => IntKind::UInt128,
            k => k,
        }
    }
}

/// A C type. Composite types refer to nodes in the compilation's arena, so
/// a type is two words and copies freely.
#[derive(Copy, Clone, PartialEq, Debug)]
pub enum Ty<'a> {
    Void,
    Int(IntKind),
    Float,
    /// C complex pair, real first, with the component's alignment.
    Complex(&'a Ty<'a>),
    /// GNU fixed vector: C lane identity and the supported IR shape.
    Vector(&'a Ty<'a>, VectorType),
    Double,
    /// `long double` where it has the `double` format: a distinct type with the
    /// same representation.
    LongDouble,
    /// `_Float16`: only so headers declaring functions with it parse.
    Half,
    /// A type keel only knows the declaration layout of, so headers declaring functions
    /// and typedefs with it parse: `__float128`, extended `_Complex`, and
    /// `long double` on x86-64. Its values cannot be used.
    Opaque(&'a OpaqueTy),
    Ptr(&'a Ty<'a>),
    Array(&'a ArrayTy<'a>),
    Func(&'a FuncTy<'a>),
    /// A struct or union, by its index in the struct table.
    Struct(usize),
    /// `_Atomic(T)`, of an integer or pointer: reading the object is an
    /// atomic load, assigning it an atomic store, `+=` and `++` atomic
    /// read-modify-writes, all seq_cst. A value of it has type `T`.
    Atomic(&'a Ty<'a>),
}

#[derive(PartialEq, Debug)]
pub struct OpaqueTy {
    pub name: &'static str,
    pub size: u64,
    pub align: u64,
}

// Canonical GNU binary128 identities; neither has a value/IR capability.
pub const BINARY128: Ty<'static> = Ty::Opaque(&OpaqueTy {
    name: "__float128",
    size: 16,
    align: 16,
});
pub const COMPLEX_BINARY128: Ty<'static> = Ty::Opaque(&OpaqueTy {
    name: "_Complex __float128",
    size: 32,
    align: 16,
});

/// Element type and length. An absent length is incomplete unless `vla`
/// identifies a captured runtime element count.
#[derive(PartialEq, Debug)]
pub struct ArrayTy<'a> {
    pub elem: Ty<'a>,
    pub len: Option<u64>,
    /// Captured runtime element count, in a hidden function local.
    pub vla: Option<usize>,
}

/// Which parameter contract a function declaration or definition carries.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FunctionForm {
    /// An `f()` declaration with no parameter information.
    Unspecified,
    /// A prototype, including `f(void)`.
    Prototype,
    /// An identifier-list or empty old-style definition; parameters are promoted ABI types.
    OldStyleDefinition,
}

#[derive(Debug)]
pub struct FuncTy<'a> {
    /// Foreign ABI type metadata only; evaluated calls and definitions reject.
    pub microsoft_x64: bool,
    pub ret: Ty<'a>,
    pub params: &'a [Ty<'a>],
    /// Qualifiers below each parameter's top level, in pointer/array order.
    /// Top-level parameter qualifiers do not participate in compatibility.
    pub param_quals: &'a [&'a [u8]],
    /// Top-level enum identities for source diagnostics.
    pub param_enums: &'a [Option<usize>],
    pub variadic: bool,
    pub form: FunctionForm,
}

impl PartialEq for FuncTy<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.microsoft_x64 == other.microsoft_x64
            && self.ret == other.ret
            && self.params == other.params
            && self.param_quals == other.param_quals
            && self.variadic == other.variadic
            && self.form == other.form
    }
}

impl FuncTy<'_> {
    /// Calls convert fixed arguments to parameter types instead of default promotions.
    pub fn has_prototype(&self) -> bool {
        self.form == FunctionForm::Prototype
    }

    /// Compare parameter contracts without changing the parser's separate
    /// policy for unrelated return-type redeclarations.
    pub(crate) fn parameters_compatible(&self, other: &Self) -> bool {
        let (a, b) = (self, other);
        if a.microsoft_x64 != b.microsoft_x64 {
            return false;
        }
        if a.form != FunctionForm::Unspecified && b.form != FunctionForm::Unspecified {
            a.variadic == b.variadic
                && a.params.len() == b.params.len()
                && a.params.iter().zip(b.params).all(|(a, b)| a.compatible(b))
                && a.param_quals == b.param_quals
        } else {
            let known = if a.has_prototype() { a } else { b };
            !known.has_prototype()
                || (!known.variadic
                    && known
                        .params
                        .iter()
                        .all(|t| t.compatible(&t.default_promoted())))
        }
    }
}

/// What a declaration says about a type that [`Ty`] does not keep, for
/// debuggers and access semantics: typedef names, enums and qualifiers. It has the shape of
/// the `Ty` it goes with, down to where it stops saying more (`Plain`).
/// Type checking only looks at the `Ty`.
#[derive(Copy, Clone, PartialEq, Debug, Default)]
pub enum Sugar<'a> {
    #[default]
    Plain,
    /// The typedef by its index in the typedef table.
    Typedef(usize),
    /// The enum by its index in the enum table.
    Enum(usize),
    /// An enumeration constant with integer type and a source enum identity.
    Enumerator(usize),
    Const(&'a Sugar<'a>),
    Volatile(&'a Sugar<'a>),
    /// C restrict qualification on this type layer.
    Restrict(&'a Sugar<'a>),
    /// A pointer, an array, or a function (its return type).
    Ptr(&'a Sugar<'a>),
    Array(&'a Sugar<'a>),
    Func(&'a Sugar<'a>),
}

/// The shared `Plain` node that sugar wrapping nothing refers to.
pub static PLAIN_SUGAR: Sugar<'static> = Sugar::Plain;

impl<'a> Sugar<'a> {
    const CONST: u8 = 1;
    const VOLATILE: u8 = 2;
    const RESTRICT: u8 = 4;

    /// The outer type constructor, resolving typedefs and qualifiers.
    pub fn unqualified<'s>(&'s self, defs: &'s [TypedefDef<'a>]) -> &'s Sugar<'a> {
        match self {
            Self::Typedef(i) => defs[*i].sugar.unqualified(defs),
            Self::Const(inner) | Self::Volatile(inner) | Self::Restrict(inner) => {
                inner.unqualified(defs)
            }
            other => other,
        }
    }

    /// Alignment attached to an alias, inherited through qualifiers and arrays.
    pub fn alignment(&self, defs: &[TypedefDef<'_>]) -> Option<u64> {
        match self {
            Self::Typedef(i) => defs[*i].align.or_else(|| defs[*i].sugar.alignment(defs)),
            Self::Const(s) | Self::Volatile(s) | Self::Restrict(s) | Self::Array(s) => {
                s.alignment(defs)
            }
            _ => None,
        }
    }

    pub fn is_volatile(&self, defs: &[TypedefDef<'_>]) -> bool {
        Self::find_qualifiers::<true>(self, defs, Self::VOLATILE) != 0
    }

    /// Whether this type (or its array element type, since C array qualifiers
    /// apply to the element type) is `const`-qualified. Resolves typedefs and
    /// sibling qualifiers without crossing pointer or function layers.
    pub fn is_const(&self, defs: &[TypedefDef<'_>]) -> bool {
        Self::find_qualifiers::<true>(self, defs, Self::CONST) != 0
    }

    /// Whether this type layer itself is `const`-qualified, resolving typedefs
    /// and sibling qualifiers (`volatile`, `restrict`) without descending into
    /// array element types (`Array`) or pointer/function layers.
    pub fn is_top_level_const(&self, defs: &[TypedefDef<'_>]) -> bool {
        Self::find_qualifiers::<false>(self, defs, Self::CONST) != 0
    }

    pub fn is_restrict(&self, defs: &[TypedefDef<'_>]) -> bool {
        Self::find_qualifiers::<true>(self, defs, Self::RESTRICT) != 0
    }

    pub(crate) fn qualifier_bits(&self, defs: &[TypedefDef<'_>]) -> u8 {
        Self::find_qualifiers::<true>(self, defs, Self::CONST | Self::VOLATILE | Self::RESTRICT)
    }

    fn find_qualifiers<'s, const THROUGH_ARRAY: bool>(
        mut sugar: &'s Sugar<'s>,
        defs: &'s [TypedefDef<'s>],
        mut wanted: u8,
    ) -> u8 {
        let mut found = 0;
        while wanted != 0 {
            let (bit, inner) = match sugar {
                Sugar::Const(inner) => (Self::CONST, *inner),
                Sugar::Volatile(inner) => (Self::VOLATILE, *inner),
                Sugar::Restrict(inner) => (Self::RESTRICT, *inner),
                Sugar::Typedef(id) => (0, &defs[*id].sugar),
                Sugar::Array(inner) if THROUGH_ARRAY => {
                    wanted &= !Self::RESTRICT;
                    (0, *inner)
                }
                _ => break,
            };
            found |= wanted & bit;
            wanted &= !bit;
            sugar = inner;
        }
        found
    }

    pub fn pointee(&self, defs: &[TypedefDef<'a>]) -> Sugar<'a> {
        match *self.unqualified(defs) {
            Self::Ptr(inner) => *inner,
            Self::Array(inner) if self.is_volatile(defs) => Self::Volatile(inner),
            Self::Array(inner) => *inner,
            _ => Self::Plain,
        }
    }

    /// Array typedef qualifiers belong to their elements. Preserve const
    /// during parser decay/indexing as well as volatile during memory lowering.
    pub fn array_element(&self, defs: &[TypedefDef<'a>], arena: &'a Bump) -> Sugar<'a> {
        let mut target = self.pointee(defs);
        if self.is_volatile(defs) {
            target = Self::Volatile(arena.alloc(target));
        }
        if self.is_const(defs) {
            Self::Const(arena.alloc(target))
        } else {
            target
        }
    }

    pub(crate) fn array_element_interned(
        &self,
        defs: &[TypedefDef<'a>],
        nodes: &mut TypeNodes<'a>,
    ) -> Sugar<'a> {
        let mut target = self.pointee(defs);
        if self.is_volatile(defs) {
            target = Self::Volatile(nodes.sugar(target));
        }
        if self.is_const(defs) {
            Self::Const(nodes.sugar(target))
        } else {
            target
        }
    }

    pub fn function_return(&self, defs: &[TypedefDef<'a>]) -> Sugar<'a> {
        let target = self.pointee(defs);
        match *target.unqualified(defs) {
            Self::Func(ret) => *ret,
            _ => Self::Plain,
        }
    }

    /// Conditional pointers carry qualifiers from both operands. Expand
    /// aliases here so nested pointer/array qualifications merge by depth.
    pub(crate) fn merge_interned(
        &self,
        other: &Sugar<'a>,
        defs: &[TypedefDef<'a>],
        nodes: &mut TypeNodes<'a>,
    ) -> Sugar<'a> {
        let constant = self.is_const(defs) || other.is_const(defs);
        let volatile = self.is_volatile(defs) || other.is_volatile(defs);
        let merged = match (self.unqualified(defs), other.unqualified(defs)) {
            (Self::Ptr(a), Self::Ptr(b)) => {
                let inner = a.merge_interned(b, defs, nodes);
                Self::Ptr(nodes.sugar(inner))
            }
            (Self::Array(a), Self::Array(b)) => {
                let inner = a.merge_interned(b, defs, nodes);
                Self::Array(nodes.sugar(inner))
            }
            (Self::Func(a), Self::Func(b)) => {
                let inner = a.merge_interned(b, defs, nodes);
                Self::Func(nodes.sugar(inner))
            }
            (Self::Plain, b) => *b,
            (a, _) => *a,
        };
        let merged = if volatile {
            Self::Volatile(nodes.sugar(merged))
        } else {
            merged
        };
        if constant {
            Self::Const(nodes.sugar(merged))
        } else {
            merged
        }
    }
}

#[derive(Clone, Debug)]
pub struct TypedefDef<'a> {
    pub name: &'a str,
    pub ty: Ty<'a>,
    pub sugar: Sugar<'a>,
    /// GNU typedef alignment does not change size or type compatibility.
    pub align: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct EnumDef<'a> {
    pub tag: Option<&'a str>,
    /// The selected integer storage representation.
    pub ty: Ty<'a>,
    /// Whether the definition names its underlying type.
    pub fixed: bool,
    pub values: Vec<(&'a str, i64)>,
}

/// What an object contains, itself included. Array elements and record
/// members count, what pointers point to does not.
#[derive(Copy, Clone, Debug, Default)]
pub struct Contents {
    pub atomic: bool,
    pub vector: bool,
    /// A union with a vector in it.
    pub vector_union: bool,
    pub complex: bool,
    /// The name of a type whose values keel cannot use.
    pub unsupported: Option<&'static str>,
}

#[derive(Clone, Debug, Default)]
pub struct StructDef<'a> {
    /// Pointer-only GNU transparent union, passed using its first member ABI.
    pub transparent_union: bool,
    pub designated_init: bool,
    pub tag: Option<&'a str>,
    pub is_union: bool,
    /// A member, at any depth, is const, so no assignment can store the record.
    pub const_member: bool,
    pub members: Vec<Member<'a>>,
    pub size: u64,
    pub align: u64,
    pub complete: bool,
    pub contents: Contents,
    /// For a record with many members: where a search for the name at this
    /// address starts, as an index in `members` and a `Found::position`.
    pub by_name: HashMap<usize, (usize, usize)>,
}

#[derive(Copy, Clone, Debug)]
pub struct Member<'a> {
    pub nonstring: bool,
    /// `None` for an anonymous struct or union, whose members are found
    /// as if they were this struct's, and for unnamed bit-fields.
    pub name: Option<&'a str>,
    pub ty: Ty<'a>,
    pub sugar: Sugar<'a>,
    pub offset: u64,
    pub align: u64,
    pub bits: Option<BitField>,
}

/// Where a bit-field is: `width` bits from bit `shift` of the bytes at the
/// member's offset.
#[derive(Copy, Clone, PartialEq, Debug)]
pub struct BitField {
    pub shift: u32,
    pub width: u32,
    /// Size of the storage unit at the member's offset that accesses load and
    /// store. Without one they touch only the bytes that hold the field.
    pub unit: Option<u8>,
}

pub const INT: Ty<'static> = Ty::Int(IntKind::Int);
pub const UINT: Ty<'static> = Ty::Int(IntKind::UInt);
pub const LONG: Ty<'static> = Ty::Int(IntKind::Long);
pub const ULONG: Ty<'static> = Ty::Int(IntKind::ULong);
pub const CHAR: Ty<'static> = Ty::Int(IntKind::Char);

/// Scalar nodes, shared by every compilation.
static SCALAR_NODES: [Ty<'static>; IntKind::UPlainChar as usize + 6] = [
    Ty::Void,
    Ty::Int(IntKind::Bool),
    Ty::Int(IntKind::Char),
    Ty::Int(IntKind::SChar),
    Ty::Int(IntKind::UChar),
    Ty::Int(IntKind::Short),
    Ty::Int(IntKind::UShort),
    Ty::Int(IntKind::Int),
    Ty::Int(IntKind::UInt),
    Ty::Int(IntKind::Long),
    Ty::Int(IntKind::ULong),
    Ty::Int(IntKind::LLong),
    Ty::Int(IntKind::ULLong),
    Ty::Int(IntKind::Int128),
    Ty::Int(IntKind::UInt128),
    Ty::Int(IntKind::UPlainChar),
    Ty::Float,
    Ty::Double,
    Ty::LongDouble,
    Ty::Half,
];

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
struct ArrayKey {
    elem: usize,
    len: Option<u64>,
    vla: Option<usize>,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
enum SugarKey {
    Typedef(usize),
    Enum(usize),
    Enumerator(usize),
    Const(usize),
    Volatile(usize),
    Restrict(usize),
    Ptr(usize),
    Array(usize),
    Func(usize),
}

/// Type nodes, in the compilation's arena. Leaf nodes are shared; struct
/// nodes identify the mutable table by index, so sharing does not freeze
/// an incomplete tag's eventual definition. Pointer, array, and sugar nodes
/// are deduplicated by canonical child identity so repeated types reuse arena
/// storage.
pub(crate) struct TypeNodes<'a> {
    arena: &'a Bump,
    structs: Vec<Option<&'a Ty<'a>>>,
    ptrs: HashMap<usize, &'a Ty<'a>>,
    arrays: HashMap<ArrayKey, &'a ArrayTy<'a>>,
    array_nodes: HashMap<usize, &'a Ty<'a>>,
    sugars: HashMap<SugarKey, &'a Sugar<'a>>,
}

impl<'a> TypeNodes<'a> {
    pub fn new(arena: &'a Bump) -> Self {
        Self {
            arena,
            structs: Vec::new(),
            ptrs: HashMap::default(),
            arrays: HashMap::default(),
            array_nodes: HashMap::default(),
            sugars: HashMap::default(),
        }
    }

    pub fn node(&mut self, ty: Ty<'a>) -> &'a Ty<'a> {
        match ty {
            Ty::Void => &SCALAR_NODES[0],
            Ty::Int(kind) => &SCALAR_NODES[1 + kind as usize],
            Ty::Float => &SCALAR_NODES[IntKind::UPlainChar as usize + 2],
            Ty::Double => &SCALAR_NODES[IntKind::UPlainChar as usize + 3],
            Ty::LongDouble => &SCALAR_NODES[IntKind::UPlainChar as usize + 4],
            Ty::Half => &SCALAR_NODES[IntKind::UPlainChar as usize + 5],
            Ty::Struct(id) => {
                if self.structs.len() <= id {
                    self.structs.resize(id + 1, None);
                }
                let arena = self.arena;
                self.structs[id].get_or_insert_with(|| arena.alloc(ty))
            }
            Ty::Ptr(pointee) => {
                let pointee = self.node(*pointee);
                let key = pointee as *const Ty<'a> as usize;
                let arena = self.arena;
                self.ptrs
                    .entry(key)
                    .or_insert_with(|| arena.alloc(Ty::Ptr(pointee)))
            }
            Ty::Array(array) => {
                let array = self.array_node(array.elem, array.len, array.vla);
                let key = array as *const ArrayTy<'a> as usize;
                let arena = self.arena;
                self.array_nodes
                    .entry(key)
                    .or_insert_with(|| arena.alloc(Ty::Array(array)))
            }
            other => self.arena.alloc(other),
        }
    }

    pub fn array_node(
        &mut self,
        elem: Ty<'a>,
        len: Option<u64>,
        vla: Option<usize>,
    ) -> &'a ArrayTy<'a> {
        let elem_node = self.node(elem);
        let key = ArrayKey {
            elem: elem_node as *const Ty<'a> as usize,
            len,
            vla,
        };
        let arena = self.arena;
        self.arrays.entry(key).or_insert_with(|| {
            arena.alloc(ArrayTy {
                elem: *elem_node,
                len,
                vla,
            })
        })
    }

    pub fn array(&mut self, elem: Ty<'a>, len: Option<u64>, vla: Option<usize>) -> Ty<'a> {
        Ty::Array(self.array_node(elem, len, vla))
    }

    pub fn sugar(&mut self, sugar: Sugar<'a>) -> &'a Sugar<'a> {
        let (key, canonical) = match sugar {
            Sugar::Plain => return &PLAIN_SUGAR,
            Sugar::Typedef(id) => (SugarKey::Typedef(id), Sugar::Typedef(id)),
            Sugar::Enum(id) => (SugarKey::Enum(id), Sugar::Enum(id)),
            Sugar::Enumerator(id) => (SugarKey::Enumerator(id), Sugar::Enumerator(id)),
            Sugar::Const(inner) => {
                let inner = self.sugar(*inner);
                (
                    SugarKey::Const(inner as *const Sugar<'a> as usize),
                    Sugar::Const(inner),
                )
            }
            Sugar::Volatile(inner) => {
                let inner = self.sugar(*inner);
                (
                    SugarKey::Volatile(inner as *const Sugar<'a> as usize),
                    Sugar::Volatile(inner),
                )
            }
            Sugar::Restrict(inner) => {
                let inner = self.sugar(*inner);
                (
                    SugarKey::Restrict(inner as *const Sugar<'a> as usize),
                    Sugar::Restrict(inner),
                )
            }
            Sugar::Ptr(inner) => {
                let inner = self.sugar(*inner);
                (
                    SugarKey::Ptr(inner as *const Sugar<'a> as usize),
                    Sugar::Ptr(inner),
                )
            }
            Sugar::Array(inner) => {
                let inner = self.sugar(*inner);
                (
                    SugarKey::Array(inner as *const Sugar<'a> as usize),
                    Sugar::Array(inner),
                )
            }
            Sugar::Func(inner) => {
                let inner = self.sugar(*inner);
                (
                    SugarKey::Func(inner as *const Sugar<'a> as usize),
                    Sugar::Func(inner),
                )
            }
        };
        let arena = self.arena;
        self.sugars
            .entry(key)
            .or_insert_with(|| arena.alloc(canonical))
    }

    pub fn wrap_sugar(
        &mut self,
        sugar: Sugar<'a>,
        wrap: fn(&'a Sugar<'a>) -> Sugar<'a>,
    ) -> Sugar<'a> {
        match sugar {
            Sugar::Plain => Sugar::Plain,
            s => wrap(self.sugar(s)),
        }
    }
}

impl<'a> Ty<'a> {
    /// Whether this type depends on a captured runtime array bound.
    pub fn variably_modified(&self) -> bool {
        match self {
            Ty::Array(a) => a.vla.is_some() || a.elem.variably_modified(),
            Ty::Ptr(t) | Ty::Atomic(t) => t.variably_modified(),
            Ty::Func(f) => f.ret.variably_modified() || f.params.iter().any(Ty::variably_modified),
            _ => false,
        }
    }

    /// Check numeric type identity without broadening the frontend's existing
    /// policy for unrelated pointer/scalar and old-style redeclarations.
    pub fn numeric_redeclaration_conflict(&self, other: &Self) -> bool {
        match (self, other) {
            (Ty::Ptr(a), Ty::Ptr(b)) | (Ty::Atomic(a), Ty::Atomic(b)) => {
                a.numeric_redeclaration_conflict(b)
            }
            (Ty::Array(a), Ty::Array(b)) => {
                a.elem.numeric_redeclaration_conflict(&b.elem)
                    || matches!((a.len, b.len), (Some(a), Some(b)) if a != b)
            }
            (Ty::Struct(a), Ty::Struct(b)) => a != b,
            (Ty::Func(a), Ty::Func(b)) => {
                a.ret.numeric_redeclaration_conflict(&b.ret)
                    || (a.has_prototype()
                        && b.has_prototype()
                        && a.params
                            .iter()
                            .zip(b.params)
                            .any(|(a, b)| a.numeric_redeclaration_conflict(b)))
            }
            (Ty::Vector(..), _) | (_, Ty::Vector(..)) => !self.compatible(other),
            (a, b) if a.numeric_identity() && b.numeric_identity() => !a.compatible(b),
            _ => false,
        }
    }

    // Value support and numeric identity are separate: opaque extended floats
    // still must not acquire a different numeric type through a redeclaration.
    fn numeric_identity(&self) -> bool {
        self.is_arith()
            || matches!(self, Ty::Opaque(o) if matches!(o.name,
                "__float128" | "_Complex __float128" | "long double" | "_Complex long double"))
    }

    /// Compatibility for redeclarations, permitting incomplete arrays/prototypes.
    pub fn compatible(&self, other: &Self) -> bool {
        match (self, other) {
            (Ty::Ptr(a), Ty::Ptr(b)) | (Ty::Atomic(a), Ty::Atomic(b)) => a.compatible(b),
            (Ty::Array(a), Ty::Array(b)) => {
                a.elem.compatible(&b.elem) && (a.len.is_none() || b.len.is_none() || a.len == b.len)
            }
            (Ty::Func(a), Ty::Func(b)) => {
                if !a.ret.compatible(&b.ret) {
                    return false;
                }
                a.parameters_compatible(b)
            }
            _ => self == other,
        }
    }

    /// Type used at an unprototyped call or old-style definition boundary.
    pub(crate) fn default_promoted(&self) -> Self {
        if *self == Ty::Float {
            Ty::Double
        } else {
            crate::expr::promoted(self)
        }
    }

    /// An array object whose storage size depends on runtime bounds.
    /// Pointers to VM types still have a fixed object size.
    pub fn runtime_sized(&self) -> bool {
        matches!(self, Ty::Array(a) if a.vla.is_some() || a.elem.runtime_sized())
    }

    /// The type without `_Atomic`.
    pub fn unatomic(&self) -> &Ty<'a> {
        match self {
            Ty::Atomic(t) => t,
            t => t,
        }
    }

    pub fn int_kind(&self) -> Option<IntKind> {
        match self {
            Ty::Int(k) => Some(*k),
            _ => None,
        }
    }

    pub fn is_vector(&self) -> bool {
        matches!(self, Ty::Vector(..))
    }

    pub fn is_integer(&self) -> bool {
        matches!(self, Ty::Int(_))
    }

    pub fn is_float(&self) -> bool {
        self.is_real_float() || *self == Ty::Half
    }

    /// The real floating types keel has values of.
    pub fn is_real_float(&self) -> bool {
        *self == Ty::Float || self.is_double()
    }

    /// `double`, or a `long double` of the same format.
    pub fn is_double(&self) -> bool {
        matches!(self, Ty::Double | Ty::LongDouble)
    }

    pub fn is_complex(&self) -> bool {
        matches!(self, Ty::Complex(_))
    }

    /// Types represented by an address and classified through an ABI layout.
    pub fn is_pair_or_struct(&self) -> bool {
        self.is_complex() || self.is_struct()
    }

    pub fn is_arith(&self) -> bool {
        self.is_integer() || self.is_float() || self.is_complex()
    }

    pub fn is_ptr(&self) -> bool {
        matches!(self, Ty::Ptr(_))
    }

    pub fn is_scalar(&self) -> bool {
        self.is_arith() || self.is_ptr()
    }

    /// Whether a local of this type can be an SSA value. Other locals live
    /// in memory.
    pub fn fits_value(&self) -> bool {
        self.is_vector() || self.is_scalar() && !self.is_complex()
    }

    pub fn is_struct(&self) -> bool {
        matches!(self, Ty::Struct(_))
    }

    pub fn is_signed(&self) -> bool {
        self.int_kind().is_some_and(IntKind::signed)
    }

    /// What a pointer or array points to.
    pub fn pointee(&self) -> Option<&'a Ty<'a>> {
        match *self {
            Ty::Ptr(t) => Some(t),
            Ty::Array(a) => Some(&a.elem),
            _ => None,
        }
    }

    pub fn func(&self) -> Option<&'a FuncTy<'a>> {
        match *self {
            Ty::Func(f) => Some(f),
            _ => None,
        }
    }

    /// The keel type of a scalar.
    /// The name of a type whose values keel cannot use, if this is one:
    /// `_Float16` and the opaque types.
    pub fn unusable(&self) -> Option<&'static str> {
        match self {
            Ty::Half => Some("_Float16"),
            Ty::Opaque(o) => Some(o.name),
            _ => None,
        }
    }

    /// Compatibility query for native LP64, independent of any `Types` instance.
    pub fn ir(&self) -> Type {
        self.ir_with_layout(CDataLayout::NATIVE_LP64)
    }

    pub fn ir_with_layout(&self, layout: CDataLayout) -> Type {
        match self {
            Ty::Int(k) => match k.size_with_layout(layout) {
                1 => Type::I8,
                2 => Type::I16,
                4 => Type::I32,
                8 => Type::I64,
                _ => Type::I128,
            },
            Ty::Vector(_, shape) => Type::Vector(*shape),
            Ty::Float => Type::F32,
            Ty::Double | Ty::LongDouble => Type::F64,
            Ty::Ptr(_) => Type::Ptr,
            _ => panic!("{self:?} is not a scalar"),
        }
    }
}

/// A member found by name, maybe inside anonymous members.
pub struct Found<'a> {
    /// The place, among the record's own members that take an initializer,
    /// of the member or the anonymous one it is in.
    pub position: usize,
    pub offset: u64,
    pub member: Member<'a>,
}

impl<'a> StructDef<'a> {
    /// The member called `name`, looking inside anonymous members. `name`
    /// is interned, as member names are.
    pub fn find(
        &self,
        name: &str,
        structs: &[StructDef<'a>],
        defs: &[TypedefDef<'a>],
        arena: &'a Bump,
    ) -> Option<Found<'a>> {
        let (first, mut position) = match self.by_name.is_empty() {
            true => (0, 0),
            false => *self.by_name.get(&name.as_ptr().addr())?,
        };
        for m in &self.members[first..] {
            match m.name {
                Some(n) if std::ptr::eq(n, name) => {
                    return Some(Found {
                        position,
                        offset: m.offset,
                        member: *m,
                    });
                }
                None if m.bits.is_none() => {
                    if let Ty::Struct(id) = m.ty
                        && let Some(mut found) = structs[id].find(name, structs, defs, arena)
                    {
                        if m.sugar.is_volatile(defs) {
                            let sugar = &mut found.member.sugar;
                            *sugar = Sugar::Volatile(arena.alloc(*sugar));
                        }
                        if m.sugar.is_const(defs) {
                            let sugar = &mut found.member.sugar;
                            *sugar = Sugar::Const(arena.alloc(*sugar));
                        }
                        found.position = position;
                        found.offset += m.offset;
                        return Some(found);
                    }
                }
                _ => {}
            }
            position += usize::from(m.takes_initializer());
        }
        None
    }
}

impl Member<'_> {
    /// Unnamed bit-fields take none.
    pub fn takes_initializer(&self) -> bool {
        self.name.is_some() || self.bits.is_none()
    }
}

/// Sizes, alignments and ABI layouts need the struct table.
pub struct Types<'a> {
    structs: &'a [StructDef<'a>],
    layout: CDataLayout,
    max_atomic: u64,
}

impl<'a> Types<'a> {
    /// Completed records in `structs` must have been laid out with `layout`.
    /// Their stored sizes/offsets are authoritative; this does not relayout them.
    /// Atomics are at most 8 bytes until `with_max_atomic` raises the limit.
    pub fn new(structs: &'a [StructDef<'a>], layout: CDataLayout) -> Self {
        Self {
            structs,
            layout,
            max_atomic: 8,
        }
    }
    /// Allows atomics of up to `bytes` bytes, from `max_atomic_size`.
    pub fn with_max_atomic(self, bytes: u64) -> Self {
        Self {
            max_atomic: bytes,
            ..self
        }
    }
    /// Size queries after completed-type validation cannot overflow.
    pub fn size(&self, ty: &Ty) -> u64 {
        self.checked_size(ty)
            .expect("completed type size was validated")
    }

    /// Storage size before a completed array or record enters the type table.
    pub fn checked_size(&self, ty: &Ty) -> Result<u64, &'static str> {
        Ok(match ty {
            Ty::Void => 1,
            Ty::Int(k) => k.size_with_layout(self.layout),
            Ty::Vector(_, shape) => u64::from(shape.bytes()),
            Ty::Complex(t) => self
                .checked_size(t)?
                .checked_mul(2)
                .ok_or("type size overflow")?,
            Ty::Float => 4,
            Ty::Double | Ty::LongDouble => 8,
            Ty::Ptr(_) => self.layout.pointer_bytes(),
            Ty::Half => 2,
            Ty::Opaque(o) => o.size,
            Ty::Array(a) => self
                .checked_size(&a.elem)?
                .checked_mul(a.len.unwrap_or(0))
                .ok_or("type size overflow")?,
            Ty::Func(_) => 1,
            Ty::Struct(id) => self.structs[*id].size,
            Ty::Atomic(t) => self.checked_size(t)?,
        })
    }

    /// Native atomic representations shared by the two supported targets.
    /// The pointer's declared/proven alignment must cover the whole object.
    pub fn atomic_size(&self, ty: &Ty, align: u64) -> Option<u8> {
        if self.layout != CDataLayout::NATIVE_LP64 {
            return None;
        }
        let size = self.size(ty);
        if matches!(ty, Ty::Void | Ty::Func(_) | Ty::Array(_))
            || !matches!(size, 1 | 2 | 4 | 8 | 16)
            || size > self.max_atomic
            || align < size
        {
            None
        } else {
            Some(size as u8)
        }
    }

    pub fn align(&self, ty: &Ty) -> u64 {
        match ty {
            Ty::Ptr(_) => self.layout.pointer_align(),
            Ty::Complex(t) => self.align(t),
            Ty::Opaque(o) => o.align,
            Ty::Array(a) => self.align(&a.elem),
            Ty::Struct(id) => self.structs[*id].align,
            Ty::Atomic(t) => self.align(t),
            Ty::Void | Ty::Func(_) => 1,
            _ => self.size(ty),
        }
    }

    /// The layout the Darwin calling convention classifies a struct by. Only
    /// two things matter: the size, and whether it is a homogeneous float
    /// aggregate (one to four floats of one type). So an HFA is an array of
    /// its float, and anything else an array of integers as wide as its
    /// alignment, which has the same size and alignment. Darwin packs HFAs on
    /// the stack, whatever the alignment of the C type.
    pub fn abi_layout(&self, ty: &Ty) -> Result<Layout, &'static str> {
        assert_eq!(
            self.layout,
            CDataLayout::NATIVE_LP64,
            "native ABI layout only"
        );
        match self.hfa(ty) {
            Some(layout) => Ok(layout),
            None => self.integer_layout(ty, self.align(ty)),
        }
    }

    /// AAPCS64 ignores an aggregate's top-level over-alignment when
    /// allocating arguments, while retaining member alignment. One passed by
    /// address is aligned for its type.
    pub fn aapcs_layout(&self, ty: &Ty) -> Result<Layout, &'static str> {
        assert_eq!(
            self.layout,
            CDataLayout::NATIVE_LP64,
            "native ABI layout only"
        );
        let hfa = self.hfa(ty);
        let alignment = match ty {
            Ty::Struct(id) if hfa.is_some() || self.size(ty) <= 16 => self.structs[*id]
                .members
                .iter()
                .map(|m| m.align)
                .max()
                .unwrap_or(1),
            _ => self.align(ty),
        };
        match hfa {
            Some(layout) => Ok(over_aligned(layout, alignment)),
            None => self.integer_layout(ty, alignment),
        }
    }

    /// An array of integers with the size of `ty` and alignment `align`.
    fn integer_layout(&self, ty: &Ty, align: u64) -> Result<Layout, &'static str> {
        let n = self.checked_size(ty)? / align;
        let n = u32::try_from(n)
            .map_err(|_| "aggregate ABI layout element count exceeds the IR limit")?;
        Ok(Layout::Array(Box::new(Layout::Scalar(unit_type(align))), n))
    }

    /// The layout the SysV x86-64 convention classifies a struct by. The
    /// backend classes each eightbyte by the leaves in it, so a register
    /// struct becomes one leaf group per eightbyte: `f64`/`f32` units where
    /// the C object holds only floats (SSE), integers otherwise. This keeps
    /// unions and bit-fields, which a natural IR layout cannot express.
    /// Integer-only structs, HFAs and MEMORY structs keep [`Self::abi_layout`],
    /// with the alignment of the C type.
    pub fn sysv_layout(&self, ty: &Ty) -> Result<Layout, &'static str> {
        let (size, align) = (self.size(ty), self.align(ty));
        let layout = over_aligned(self.abi_layout(ty)?, align);
        if size > 16 || self.hfa(ty).is_some() {
            return Ok(layout);
        }
        if self.has_unaligned_fields(ty, 0) {
            // An unaligned leaf puts the record in memory. An unaligned scalar
            // field requires at least 3 bytes (non-zero offset plus >= 2-byte scalar).
            if size < 3 {
                return Ok(layout);
            }
            let rest = Layout::Array(Box::new(Layout::Scalar(Type::I8)), size as u32 - 3);
            return Ok(Layout::Packed(vec![
                Layout::Scalar(Type::I8),
                Layout::Scalar(Type::I16),
                rest,
            ]));
        }
        // Per eightbyte: whether any byte holds data, and whether any holds
        // an integer.
        let mut classes = [(false, false); 2];
        self.sysv_mark(ty, 0, &mut classes);
        let n = size.div_ceil(8) as usize;
        if classes[..n].iter().all(|&(used, int)| used && int) {
            return Ok(layout);
        }
        let unit = align.min(8);
        let mut fields = Vec::new();
        for (i, &(used, int)) in classes[..n].iter().enumerate() {
            let bytes = (size - 8 * i as u64).min(8);
            let scalar = match (used, int, unit) {
                // Only trailing padding: alignment and size supply it.
                (false, _, _) if i + 1 == n => continue,
                (false, ..) => return Err("SysV aggregate with an empty leading eightbyte"),
                (_, true, _) => unit_type(unit),
                (_, false, 4) => Type::F32,
                (_, false, 8) => Type::F64,
                _ if bytes == 8 => Type::F64,
                _ if bytes == 4 => Type::F32,
                _ => return Err("SysV aggregate with floats and padding under 4-byte alignment"),
            };
            let count = (bytes / Layout::Scalar(scalar).size()) as u32;
            fields.push(if count == 1 {
                Layout::Scalar(scalar)
            } else {
                Layout::Array(Box::new(Layout::Scalar(scalar)), count)
            });
        }
        // A packed record's floats can be wider than its alignment. It gets
        // an 8-byte aligned stack slot all the same.
        let layout = if unit < 4 {
            Layout::Packed(fields)
        } else {
            over_aligned(Layout::Struct(fields), align)
        };
        if layout.size() != size || unit >= 4 && layout.align() != align {
            return Err("SysV aggregate layout does not match its C layout");
        }
        Ok(layout)
    }

    /// Marks the eightbytes `ty` at `base` occupies, and those holding an
    /// integer, following union members and bit-fields.
    fn sysv_mark(&self, ty: &Ty, base: u64, classes: &mut [(bool, bool); 2]) {
        fn mark(classes: &mut [(bool, bool); 2], start: u64, end: u64, int: bool) {
            for eightbyte in &mut classes[(start / 8) as usize..end.div_ceil(8) as usize] {
                eightbyte.0 = true;
                eightbyte.1 |= int;
            }
        }
        match ty {
            Ty::Struct(id) => {
                for m in &self.structs[*id].members {
                    let at = base + m.offset;
                    match m.bits {
                        Some(b) if b.width == 0 => {}
                        Some(b) => mark(
                            classes,
                            at + u64::from(b.shift / 8),
                            at + u64::from((b.shift + b.width).div_ceil(8)),
                            true,
                        ),
                        None => self.sysv_mark(&m.ty, at, classes),
                    }
                }
            }
            Ty::Array(a) => {
                let stride = self.size(&a.elem);
                for i in 0..a.len.filter(|_| stride > 0).unwrap_or(0) {
                    self.sysv_mark(&a.elem, base + i * stride, classes);
                }
            }
            Ty::Atomic(t) => self.sysv_mark(t, base, classes),
            Ty::Float | Ty::Double | Ty::LongDouble => {
                mark(classes, base, base + self.size(ty), false)
            }
            _ => mark(classes, base, base + self.size(ty), true),
        }
    }

    /// SysV classifies aggregates with unaligned scalar fields as MEMORY.
    fn has_unaligned_fields(&self, ty: &Ty, base: u64) -> bool {
        match ty {
            Ty::Struct(id) => self.structs[*id]
                .members
                .iter()
                .any(|m| m.bits.is_none() && self.has_unaligned_fields(&m.ty, base + m.offset)),
            Ty::Array(a) => match a.len {
                None | Some(0) => false,
                Some(1) => self.has_unaligned_fields(&a.elem, base),
                Some(_) => {
                    self.has_unaligned_fields(&a.elem, base)
                        || self.has_unaligned_fields(&a.elem, base + self.size(&a.elem))
                }
            },
            _ => !base.is_multiple_of(self.align(ty)),
        }
    }

    pub fn contents(&self, ty: &Ty) -> Contents {
        let unsupported = ty.unusable();
        match ty {
            Ty::Struct(id) => self.structs[*id].contents,
            Ty::Array(array) => self.contents(&array.elem),
            Ty::Atomic(value) => Contents {
                atomic: true,
                unsupported: self.contents(value).unsupported,
                ..Contents::default()
            },
            Ty::Complex(part) => Contents {
                complex: true,
                unsupported: part.unusable(),
                ..Contents::default()
            },
            Ty::Opaque(o) => Contents {
                complex: o.name == "_Complex long double",
                unsupported,
                ..Contents::default()
            },
            _ => Contents {
                vector: ty.is_vector(),
                unsupported,
                ..Contents::default()
            },
        }
    }

    /// The contents of a record with these members.
    pub fn record_contents(&self, is_union: bool, members: &[Member]) -> Contents {
        let mut all = Contents::default();
        for member in members {
            let contents = self.contents(&member.ty);
            all.atomic |= contents.atomic;
            all.vector |= contents.vector;
            all.vector_union |= contents.vector_union;
            all.complex |= contents.complex;
            all.unsupported = all.unsupported.or(contents.unsupported);
        }
        all.vector_union |= is_union && all.vector;
        all
    }

    /// Exact natural layout for complex-containing call types. In particular,
    /// SysV merges SSE/INTEGER classes per eightbyte, not per entire struct.
    /// Fail closed for unions, bit-fields and explicit/packed layout changes.
    pub fn complex_abi_layout(&self, ty: &Ty) -> Option<Layout> {
        if self.layout != CDataLayout::NATIVE_LP64 {
            return None;
        }
        let layout = match ty {
            Ty::Atomic(elem) => self.complex_abi_layout(elem)?,
            Ty::Complex(elem) => Layout::Array(Box::new(Layout::Scalar(elem.ir())), 2),
            Ty::Struct(id) => {
                let def = &self.structs[*id];
                if def.is_union {
                    return None;
                }
                let mut fields = Vec::new();
                let mut offset: u64 = 0;
                for m in &def.members {
                    if m.bits.is_some() {
                        return None;
                    }
                    let field = self.complex_abi_layout(&m.ty)?;
                    offset = offset.next_multiple_of(field.align());
                    if m.offset != offset {
                        return None;
                    }
                    offset += field.size();
                    fields.push(field);
                }
                Layout::Struct(fields)
            }
            Ty::Array(a) => Layout::Array(
                Box::new(self.complex_abi_layout(&a.elem)?),
                a.len?.try_into().ok()?,
            ),
            Ty::Int(_) | Ty::Ptr(_) | Ty::Float | Ty::Double | Ty::LongDouble | Ty::Vector(..) => {
                Layout::Scalar(ty.ir())
            }
            _ => return None,
        };
        (layout.size() == self.size(ty) && layout.align() == self.align(ty)).then_some(layout)
    }

    /// The floats or short vectors of a homogeneous aggregate: one to four of
    /// one type and nothing else.
    fn hfa(&self, ty: &Ty) -> Option<Layout> {
        let (float, n) = self.floats(ty)?;
        (n <= 4).then(|| Layout::Array(Box::new(Layout::Scalar(float)), n as u32))
    }

    /// The float type and count if `ty` is made only of floats of one type.
    fn floats(&self, ty: &Ty) -> Option<(Type, u64)> {
        match ty {
            Ty::Vector(_, shape) => Some((Type::Vector(*shape), 1)),
            Ty::Complex(t) => self.floats(t).map(|(t, _)| (t, 2)),
            Ty::Float => Some((Type::F32, 1)),
            Ty::Double | Ty::LongDouble => Some((Type::F64, 1)),
            Ty::Array(ArrayTy {
                elem,
                len: Some(n @ 1..),
                ..
            }) => self
                .floats(elem)
                .and_then(|(t, k)| Some((t, k.checked_mul(*n)?))),
            Ty::Struct(id) => {
                let def = &self.structs[*id];
                let mut float = None;
                let mut count: u64 = 0;
                for m in &def.members {
                    if m.bits.is_some() {
                        return None;
                    }
                    // Members of an empty record type do not count.
                    let mut elem = &m.ty;
                    while let Ty::Array(a) = elem
                        && a.len != Some(0)
                    {
                        elem = &a.elem;
                    }
                    if elem.is_struct() && self.size(elem) == 0 {
                        continue;
                    }
                    let (t, k) = self.floats(&m.ty)?;
                    if float.is_some_and(|f: Type| {
                        f != t && !(f.is_vector() && t.is_vector() && f.bytes() == t.bytes())
                    }) {
                        return None;
                    }
                    float = Some(t);
                    count = if def.is_union {
                        count.max(k)
                    } else {
                        count.checked_add(k)?
                    };
                }
                // No padding: the floats must be all there is.
                let float = float?;
                (count.checked_mul(u64::from(float.bytes().unwrap()))? == def.size)
                    .then_some((float, count))
            }
            _ => None,
        }
    }
}

/// The integer type of `bytes` bytes, which an alignment allows.
fn unit_type(bytes: u64) -> Type {
    match bytes {
        1 => Type::I8,
        2 => Type::I16,
        4 => Type::I32,
        8 => Type::I64,
        _ => Type::I128,
    }
}

/// `layout` with at least the alignment `align`, which adds no leaf.
fn over_aligned(layout: Layout, align: u64) -> Layout {
    if align <= layout.align() {
        return layout;
    }
    let marker = Layout::Array(Box::new(Layout::Scalar(unit_type(align))), 0);
    Layout::Struct(match layout {
        Layout::Struct(mut fields) => {
            fields.insert(0, marker);
            fields
        }
        layout => vec![marker, layout],
    })
}

pub(crate) fn stack_storage_size(size: u64, padding: u64) -> Result<u32, &'static str> {
    size.max(1)
        .checked_add(padding)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or("object exceeds the IR stack-slot size limit (including alignment padding)")
}

pub type StructField<'a> = (
    Option<&'a str>,
    Ty<'a>,
    Sugar<'a>,
    Option<u32>,
    Option<u64>,
    bool,
    bool,
);

/// Lays out a struct or union's members, including alignment and packing,
/// returning the members with their offsets, the size and the alignment.
/// `max_align` caps member alignment for `#pragma pack(n)`.
/// Ordinary bit-fields stay within a declared-type container. Packed fields
/// may cross containers; zero-width fields align the next field to their type.
/// `unnamed_align` says whether unnamed bit-fields align the record, which
/// only AAPCS64 asks for.
pub fn layout_struct<'a>(
    types: &Types,
    typedefs: &[TypedefDef<'a>],
    is_union: bool,
    fields: Vec<StructField<'a>>,
    max_align: Option<u64>,
    unnamed_align: bool,
) -> Result<(Vec<Member<'a>>, u64, u64), &'static str> {
    if types.layout != CDataLayout::NATIVE_LP64
        && (max_align.is_some() || fields.iter().any(|f| f.3.is_some() || f.5))
    {
        return Err("non-native packed records and bit-fields are not supported");
    }
    let mut members = Vec::new();
    // A representable u64 byte size can require more than u64 bits.
    let mut bit: u128 = 0;
    let mut size: u64 = 0;
    let mut align: u64 = 1;
    // The first member of the current run of adjacent bit-fields, and the
    // first byte of the run.
    let mut run = (0, 0);
    for (name, ty, sugar, width, requested_align, packed, nonstring) in fields {
        let natural = sugar
            .alignment(typedefs)
            .unwrap_or_else(|| types.align(&ty));
        // Explicit GNU alignment overrides packed layout, but pragma pack
        // caps even an explicitly aligned member.
        let falign = if packed { 1 } else { natural }
            .max(requested_align.unwrap_or(1))
            .min(max_align.unwrap_or(u64::MAX));
        let fsize = if types.layout != CDataLayout::NATIVE_LP64 {
            if falign > u32::MAX as u64 {
                return Err("non-native record alignment exceeds wasm32 bounds");
            }
            let size = types.checked_size(&ty)?;
            if size > u32::MAX as u64 {
                return Err("non-native record member storage exceeds wasm32 bounds");
            }
            size
        } else {
            types.checked_size(&ty)?
        };
        if is_union {
            bit = 0;
        }
        match width {
            Some(0) => {
                let falign = natural.max(requested_align.unwrap_or(1));
                bit = bit.next_multiple_of(u128::from(falign) * 8);
                if unnamed_align {
                    align = align.max(falign);
                }
                if !is_union {
                    let end = byte_offset(bit)?;
                    set_bit_field_units(&mut members[run.0..], run.1, end);
                    run = (members.len(), end);
                }
            }
            Some(w) => {
                // Unlike other members, a packed field under `#pragma pack`
                // keeps its alignment up to the pragma's limit.
                let falign = match max_align {
                    Some(max) if packed => natural.max(requested_align.unwrap_or(1)).min(max),
                    _ => falign,
                };
                let align_bits = if packed && requested_align.is_none() {
                    1
                } else {
                    u128::from(falign) * 8
                };
                if max_align.is_none() && bit % align_bits + u128::from(w) > u128::from(fsize) * 8 {
                    bit = bit.next_multiple_of(align_bits);
                } else if let Some(requested) = requested_align
                    && max_align.is_none_or(|max| requested <= max)
                {
                    bit = bit.next_multiple_of(u128::from(requested) * 8);
                }
                let falign = if name.is_some() || unnamed_align {
                    falign
                } else {
                    1
                };
                members.push(Member {
                    nonstring,
                    name,
                    ty,
                    sugar,
                    offset: byte_offset(bit)?,
                    align: falign,
                    bits: Some(BitField {
                        shift: (bit % 8) as u32,
                        width: w,
                        unit: (!packed && max_align.is_none()).then_some(fsize.min(8) as u8),
                    }),
                });
                bit += u128::from(w);
                align = align.max(falign);
            }
            None => {
                bit = bit.next_multiple_of(u128::from(falign) * 8);
                let offset = byte_offset(bit)?;
                if !is_union {
                    set_bit_field_units(&mut members[run.0..], run.1, offset);
                }
                members.push(Member {
                    nonstring,
                    name,
                    ty,
                    sugar,
                    offset,
                    align: falign,
                    bits: None,
                });
                bit += u128::from(fsize) * 8;
                if !is_union {
                    run = (members.len(), byte_offset(bit)?);
                }
                align = align.max(falign);
            }
        }
        size = size.max(byte_offset(bit.next_multiple_of(8))?);
        if types.layout != CDataLayout::NATIVE_LP64 && size > u32::MAX as u64 {
            return Err("non-native record storage exceeds wasm32 bounds");
        }
    }
    let size = size
        .checked_next_multiple_of(align)
        .ok_or("record size overflow")?;
    if types.layout != CDataLayout::NATIVE_LP64 && size > u32::MAX as u64 {
        return Err("non-native record storage exceeds wasm32 bounds");
    }
    set_bit_field_units(&mut members[run.0..], run.1, size);
    for m in &members {
        let natural = types.align(&m.ty);
        if types.contents(&m.ty).atomic && (m.align < natural || !m.offset.is_multiple_of(natural))
        {
            return Err("unaligned atomic members are not supported");
        }
    }
    Ok((members, size, align))
}

fn byte_offset(bit: u128) -> Result<u64, &'static str> {
    u64::try_from(bit / 8).map_err(|_| "record size overflow")
}

/// Chooses the storage units that accesses to the bit-fields in `run` use.
/// Each is the largest aligned unit, up to the declared type and 8 bytes,
/// that holds the field and stays within `start..end`. Bytes outside are
/// other members, which another thread may write at the same time.
fn set_bit_field_units(run: &mut [Member], start: u64, end: u64) {
    for m in run {
        let Some(field) = &mut m.bits else { continue };
        let Some(largest) = field.unit.take() else {
            continue;
        };
        let last = m.offset + u64::from(field.shift + field.width - 1) / 8;
        let mut unit = u64::from(largest);
        while unit > 0 {
            let offset = m.offset - m.offset % unit;
            if offset >= start && offset + unit <= end && last < offset + unit {
                field.shift += (m.offset - offset) as u32 * 8;
                field.unit = Some(unit as u8);
                m.offset = offset;
                break;
            }
            unit /= 2;
        }
    }
}

#[cfg(test)]
mod node_tests {
    use super::*;

    #[test]
    fn common_nodes_share_storage_without_conflating_types() {
        let arena = Bump::new();
        let mut nodes = TypeNodes::new(&arena);
        let types = [
            Ty::Void,
            Ty::Int(IntKind::Bool),
            Ty::Int(IntKind::Char),
            Ty::Int(IntKind::SChar),
            Ty::Int(IntKind::UChar),
            Ty::Int(IntKind::Short),
            Ty::Int(IntKind::UShort),
            Ty::Int(IntKind::Int),
            Ty::Int(IntKind::UInt),
            Ty::Int(IntKind::Long),
            Ty::Int(IntKind::ULong),
            Ty::Int(IntKind::LLong),
            Ty::Int(IntKind::ULLong),
            Ty::Int(IntKind::Int128),
            Ty::Int(IntKind::UInt128),
            Ty::Int(IntKind::UPlainChar),
            Ty::Float,
            Ty::Double,
            Ty::LongDouble,
            Ty::Half,
            Ty::Struct(2),
            Ty::Struct(100),
        ];
        for ty in &types {
            let a = nodes.node(*ty);
            let b = nodes.node(*ty);
            assert!(std::ptr::eq(a, b));
            assert_eq!(a, ty);
        }
        for ty in &types {
            assert_eq!(nodes.node(*ty), ty);
        }
        let composite = Ty::Array(arena.alloc(ArrayTy {
            elem: *nodes.node(INT),
            len: Some(7),
            vla: None,
        }));
        assert_eq!(*nodes.node(composite), composite);
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    const MODELS: [CDataLayout; 2] = [CDataLayout::NATIVE_LP64, CDataLayout::WASM32];

    #[test]
    fn integer_storage_preserves_nominal_identity_and_rank() {
        use IntKind::*;
        let kinds = [
            Bool, Char, SChar, UChar, UPlainChar, Short, UShort, Int, UInt, Long, ULong, LLong,
            ULLong, Int128, UInt128,
        ];
        for layout in MODELS {
            let types = Types::new(&[], layout);
            for k in kinds {
                let ty = Ty::Int(k);
                let expected = match k {
                    Bool | Char | SChar | UChar | UPlainChar => 1,
                    Short | UShort => 2,
                    Int | UInt => 4,
                    Long | ULong => layout.long_bytes,
                    LLong | ULLong => 8,
                    Int128 | UInt128 => 16,
                };
                assert_eq!(k.size_with_layout(layout), expected);
                assert_eq!(types.size(&ty), expected);
                assert_eq!(types.align(&ty), expected);
                assert_eq!(
                    u64::from(ty.ir_with_layout(layout).bytes().unwrap()),
                    expected
                );
                assert_eq!(k.size(), k.size_with_layout(CDataLayout::NATIVE_LP64));
                assert_eq!(ty.ir(), ty.ir_with_layout(CDataLayout::NATIVE_LP64));
                assert_eq!(k.to_unsigned().size_with_layout(layout), expected);
            }
            assert!(Int.rank() < Long.rank() && Long.rank() < LLong.rank());
            assert!(!LONG.compatible(&Ty::Int(LLong)));
            assert!(!INT.compatible(&LONG));
        }
        assert_eq!(LONG.ir_with_layout(CDataLayout::WASM32), Type::I32);
        assert_eq!(
            Ty::Int(LLong).ir_with_layout(CDataLayout::WASM32),
            Type::I64
        );
    }

    fn field<'a>(ty: Ty<'a>) -> StructField<'a> {
        (None, ty, Sugar::Plain, None, None, false, false)
    }

    #[test]
    fn pointer_record_union_and_nested_array_storage() {
        let ptr = Ty::Ptr(&CHAR);
        for layout in MODELS {
            let types = Types::new(&[], layout);
            let p = layout.pointer_bytes();
            assert_eq!(types.size(&ptr), p);
            assert_eq!(types.align(&ptr), layout.pointer_align());
            // IR pointer identity is independent of its storage representation.
            assert_eq!(ptr.ir_with_layout(layout), Type::Ptr);
            let (members, size, align) = layout_struct(
                &types,
                &[],
                false,
                vec![field(CHAR), field(ptr), field(LONG)],
                None,
                false,
            )
            .unwrap();
            assert_eq!(
                members.iter().map(|m| m.offset).collect::<Vec<_>>(),
                vec![0, p, 2 * p]
            );
            assert_eq!((size, align), (3 * p, p));
            let record = StructDef {
                members,
                size,
                align,
                complete: true,
                ..StructDef::default()
            };
            let defs = [record];
            let types = Types::new(&defs, layout);
            let array = Ty::Array(&ArrayTy {
                elem: Ty::Struct(0),
                len: Some(3),
                vla: None,
            });
            let nested = Ty::Array(&ArrayTy {
                elem: array,
                len: Some(2),
                vla: None,
            });
            assert_eq!((types.size(&nested), types.align(&nested)), (18 * p, p));
            let (_, union_size, union_align) = layout_struct(
                &types,
                &[],
                true,
                vec![field(ptr), field(Ty::Int(IntKind::LLong))],
                None,
                false,
            )
            .unwrap();
            assert_eq!((union_size, union_align), (8, 8));
            let (_, outer_size, outer_align) = layout_struct(
                &types,
                &[],
                false,
                vec![field(CHAR), field(nested)],
                None,
                false,
            )
            .unwrap();
            assert_eq!((outer_size, outer_align), (19 * p, p));
            assert_eq!(types.size(&Ty::Atomic(&LONG)), layout.long_bytes);
        }
    }

    #[test]
    fn interleaved_models_do_not_change_shared_type_nodes() {
        let arena = Bump::new();
        let mut nodes = TypeNodes::new(&arena);
        let long = nodes.node(LONG);
        let ptr = nodes.node(Ty::Ptr(long));
        let array = Ty::Array(arena.alloc(ArrayTy {
            elem: Ty::Atomic(ptr),
            len: Some(3),
            vla: None,
        }));
        let native = Types::new(&[], CDataLayout::NATIVE_LP64);
        let wasm = Types::new(&[], CDataLayout::WASM32);
        // Reusing the same nodes must not cache either model's widths globally.
        for (types, bytes) in [(&native, 8), (&wasm, 4), (&native, 8), (&wasm, 4)] {
            assert_eq!(
                (types.size(&array), types.align(&array)),
                (3 * bytes, bytes)
            );
            assert_eq!(types.size(long), bytes);
            assert_eq!(ptr.ir_with_layout(types.layout), Type::Ptr);
            assert_eq!(long.ir(), Type::I64);
            assert_eq!(IntKind::Long.size(), 8);
        }
        assert!(!long.compatible(&Ty::Int(IntKind::LLong)));
    }

    #[test]
    fn aligned_record_keeps_model_stride_and_stops_at_recursive_pointer() {
        let longs = Ty::Array(&ArrayTy {
            elem: LONG,
            len: Some(2),
            vla: None,
        });
        let self_pointer = Ty::Ptr(&Ty::Struct(0));
        for (layout, offsets, expected) in [
            (CDataLayout::NATIVE_LP64, vec![0, 16, 32], (48, 16)),
            (CDataLayout::WASM32, vec![0, 16, 24], (32, 16)),
        ] {
            let mut aligned = field(longs);
            aligned.4 = Some(16);
            // The referenced record need not be complete to lay out its pointer.
            let (members, size, align) = layout_struct(
                &Types::new(&[], layout),
                &[],
                false,
                vec![field(CHAR), aligned, field(self_pointer)],
                None,
                false,
            )
            .unwrap();
            assert_eq!(
                members.iter().map(|m| m.offset).collect::<Vec<_>>(),
                offsets
            );
            assert_eq!((size, align), expected);
            let defs = [StructDef {
                members,
                size,
                align,
                complete: true,
                ..StructDef::default()
            }];
            let types = Types::new(&defs, layout);
            let records = Ty::Array(&ArrayTy {
                elem: Ty::Struct(0),
                len: Some(2),
                vla: None,
            });
            assert_eq!(
                (types.size(&records), types.align(&records)),
                (2 * size, 16)
            );
            assert!(!types.has_unaligned_fields(&records, 0));
            assert_eq!(types.contents(&Ty::Struct(0)).unsupported, None);
        }
    }

    #[test]
    fn wasm_storage_does_not_authorize_native_abi_or_bitfields() {
        let types = Types::new(&[], CDataLayout::WASM32);
        assert_eq!(types.atomic_size(&INT, 4), None);
        assert_eq!(types.complex_abi_layout(&Ty::Complex(&Ty::Double)), None);
        let mut bitfield = field(INT);
        bitfield.3 = Some(3);
        assert!(layout_struct(&types, &[], false, vec![bitfield], None, false).is_err());
        let mut packed = field(INT);
        packed.5 = true;
        assert!(layout_struct(&types, &[], false, vec![packed], None, false).is_err());
        assert!(layout_struct(&types, &[], false, vec![field(INT)], Some(1), false).is_err());
        // Native support remains available.
        let native = Types::new(&[], CDataLayout::NATIVE_LP64);
        assert!(layout_struct(&native, &[], false, vec![bitfield], None, false).is_ok());
        assert_eq!(native.atomic_size(&INT, 4), Some(4));
    }

    #[test]
    #[should_panic(expected = "native ABI layout only")]
    fn wasm_cannot_use_native_abi_classifier() {
        let _ = Types::new(&[], CDataLayout::WASM32).abi_layout(&LONG);
    }

    #[test]
    #[should_panic(expected = "native ABI layout only")]
    fn wasm_cannot_use_aapcs_classifier() {
        let _ = Types::new(&[], CDataLayout::WASM32).aapcs_layout(&LONG);
    }

    #[test]
    fn sysv_unaligned_fields_handles_zero_length_flexible_and_packed_arrays() {
        let layout = CDataLayout::NATIVE_LP64;
        // struct __attribute__((packed)) { char a; int b[0]; };
        let zero_arr = Ty::Array(&ArrayTy {
            elem: INT,
            len: Some(0),
            vla: None,
        });
        let flex_arr = Ty::Array(&ArrayTy {
            elem: INT,
            len: None,
            vla: None,
        });
        // struct __attribute__((packed)) P { short s; char c; }; (size 3, align 1)
        let packed_elem = StructDef {
            members: vec![
                Member {
                    name: Some("s"),
                    ty: Ty::Int(IntKind::Short),
                    sugar: Sugar::Plain,
                    offset: 0,
                    bits: None,
                    nonstring: false,
                    align: 1,
                },
                Member {
                    name: Some("c"),
                    ty: CHAR,
                    sugar: Sugar::Plain,
                    offset: 2,
                    bits: None,
                    nonstring: false,
                    align: 1,
                },
            ],
            size: 3,
            align: 1,
            complete: true,
            ..StructDef::default()
        };
        let packed_pair = Ty::Array(&ArrayTy {
            elem: Ty::Struct(2),
            len: Some(2),
            vla: None,
        });
        let defs = [
            StructDef {
                members: vec![
                    Member {
                        name: Some("a"),
                        ty: CHAR,
                        sugar: Sugar::Plain,
                        offset: 0,
                        bits: None,
                        nonstring: false,
                        align: 1,
                    },
                    Member {
                        name: Some("b"),
                        ty: zero_arr,
                        sugar: Sugar::Plain,
                        offset: 1,
                        bits: None,
                        nonstring: false,
                        align: 1,
                    },
                ],
                size: 1,
                align: 1,
                complete: true,
                ..StructDef::default()
            },
            StructDef {
                members: vec![
                    Member {
                        name: Some("a"),
                        ty: CHAR,
                        sugar: Sugar::Plain,
                        offset: 0,
                        bits: None,
                        nonstring: false,
                        align: 1,
                    },
                    Member {
                        name: Some("b"),
                        ty: flex_arr,
                        sugar: Sugar::Plain,
                        offset: 1,
                        bits: None,
                        nonstring: false,
                        align: 1,
                    },
                ],
                size: 1,
                align: 1,
                complete: true,
                ..StructDef::default()
            },
            packed_elem,
            StructDef {
                members: vec![Member {
                    name: Some("arr"),
                    ty: packed_pair,
                    sugar: Sugar::Plain,
                    offset: 0,
                    bits: None,
                    nonstring: false,
                    align: 1,
                }],
                size: 6,
                align: 1,
                complete: true,
                ..StructDef::default()
            },
        ];
        let types = Types::new(&defs, layout);
        assert!(!types.has_unaligned_fields(&Ty::Struct(0), 0));
        assert_eq!(types.sysv_layout(&Ty::Struct(0)).unwrap().size(), 1);
        assert!(!types.has_unaligned_fields(&Ty::Struct(1), 0));
        assert_eq!(types.sysv_layout(&Ty::Struct(1)).unwrap().size(), 1);
        // Element 0 has short at offset 0 (aligned), element 1 has short at offset 3 (unaligned).
        assert!(!types.has_unaligned_fields(&Ty::Struct(2), 0));
        assert!(types.has_unaligned_fields(&Ty::Struct(3), 0));
        assert!(matches!(
            types.sysv_layout(&Ty::Struct(3)).unwrap(),
            Layout::Packed(fields) if fields.len() == 3
        ));
    }

    #[test]
    fn sugar_const_methods_distinguish_array_and_pointer_layers() {
        let arena = Bump::new();
        let const_int = Sugar::Const(arena.alloc(Sugar::Plain));
        let ptr_to_const = Sugar::Ptr(arena.alloc(const_int));
        let const_ptr = Sugar::Const(arena.alloc(ptr_to_const));
        let array_of_const = Sugar::Array(arena.alloc(const_int));
        let volatile_array_of_const = Sugar::Volatile(arena.alloc(array_of_const));
        let defs = vec![
            TypedefDef {
                name: "cint",
                ty: INT,
                sugar: const_int,
                align: None,
            },
            TypedefDef {
                name: "carr",
                ty: INT,
                sugar: volatile_array_of_const,
                align: None,
            },
        ];

        assert!(const_int.is_const(&defs));
        assert!(const_int.is_top_level_const(&defs));

        assert!(!ptr_to_const.is_const(&defs));
        assert!(!ptr_to_const.is_top_level_const(&defs));

        assert!(const_ptr.is_const(&defs));
        assert!(const_ptr.is_top_level_const(&defs));

        // Array element constness propagates for `is_const`, not `is_top_level_const`.
        assert!(array_of_const.is_const(&defs));
        assert!(!array_of_const.is_top_level_const(&defs));
        assert!(Sugar::Typedef(0).is_const(&defs));
        assert!(Sugar::Typedef(0).is_top_level_const(&defs));
        assert!(Sugar::Typedef(1).is_const(&defs));
        assert!(!Sugar::Typedef(1).is_top_level_const(&defs));
    }

    #[test]
    fn type_nodes_intern_ptr_array_and_sugar() {
        let arena = Bump::new();
        let mut nodes = TypeNodes::new(&arena);

        // Pointer deduplication across static and interned pointees.
        let p1 = nodes.node(Ty::Ptr(&CHAR));
        let char_node = nodes.node(CHAR);
        let p2 = nodes.node(Ty::Ptr(char_node));
        assert!(std::ptr::eq(p1, p2));

        // Nested pointer deduplication (`char **` -> `char ***`).
        let pp1 = nodes.node(Ty::Ptr(p1));
        let pp2 = nodes.node(Ty::Ptr(p2));
        assert!(std::ptr::eq(pp1, pp2));

        // Array deduplication, including pointer-to-array (`int (*)[16]`).
        let a1 = nodes.array_node(INT, Some(16), None);
        let a2 = nodes.array_node(INT, Some(16), None);
        assert!(std::ptr::eq(a1, a2));
        let a3 = nodes.array_node(INT, Some(32), None);
        assert!(!std::ptr::eq(a1, a3));
        let pa1 = nodes.node(Ty::Array(a1));
        let pa2 = nodes.node(Ty::Array(a2));
        assert!(std::ptr::eq(pa1, pa2));

        // Sugar deduplication (`const char *` repeated).
        let c1 = nodes.sugar(Sugar::Const(&PLAIN_SUGAR));
        let c2 = nodes.sugar(Sugar::Const(&PLAIN_SUGAR));
        assert!(std::ptr::eq(c1, c2));
        let pc1 = nodes.sugar(Sugar::Ptr(c1));
        let pc2 = nodes.sugar(Sugar::Ptr(c2));
        assert!(std::ptr::eq(pc1, pc2));

        // Repeated interning allocates zero additional bytes in the bump arena.
        let bytes_before = arena.allocated_bytes();
        for _ in 0..64 {
            assert!(std::ptr::eq(nodes.node(Ty::Ptr(&CHAR)), p1));
            assert!(std::ptr::eq(nodes.array_node(INT, Some(16), None), a1));
            assert!(std::ptr::eq(nodes.sugar(Sugar::Ptr(c1)), pc1));
        }
        assert_eq!(arena.allocated_bytes(), bytes_before);
    }
}
