//! The parser: declarations and statements. Expressions are in
//! `expr.rs`, initializers in `init.rs`.
//!
//! C cannot be parsed without knowing which names are types (`T * x;` is a
//! declaration if `T` is a typedef, a multiplication otherwise), so the
//! parser keeps the scopes, and since it already knows every name's type
//! it type-checks as it goes, producing the typed tree in `ast.rs`.
//!
//! Beyond ISO C it accepts what Apple's headers use: `__attribute__((..))`
//! (`aligned`, `packed`, `returns_twice`, `noreturn` and `visibility` have
//! semantics), `__asm` labels that rename a symbol, `__inline`, `__restrict`,
//! nullability qualifiers, `__extension__`, `__int128` and a few `__builtin_`s.

mod aliases;
mod asm;
mod labels;
mod registers;
mod unused;

use crate::arena::{FrozenBodyArena, ParserBodyArena};
use crate::ast::*;
use crate::int_const::{IntConst, IntTy};
use crate::lex::{Lexer, Tok, Token};
use crate::strings::Strings;
use crate::types::*;
use crate::{Error, Loc};
use keel_ir::Target;
use keel_ir::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};
use labels::{Barrier, Labels};
pub(crate) use labels::{LabelDepths, LabelUse};
use smallvec::SmallVec;

pub type R<T> = Result<T, Error>;

/// Pointer/array qualifiers in const, volatile, atomic, restrict order.
type TypeQualifiers = (bool, bool, bool, bool);

/// A string literal's bytes, including its terminator, and element width.
#[derive(Clone, Debug)]
pub struct StrLit<'a> {
    pub bytes: &'a [u8],
    pub unit: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Sym {
    Local(LocalId),
    Global(usize),
    /// Read-only hardware RSP, without an addressable global object.
    StackPointer,
    /// By index in the typedef table.
    Typedef(usize),
    Enum(i64, IntKind, Option<usize>),
}

#[derive(Default)]
struct Scope<'a> {
    /// Names first bound in this scope, restored in reverse order on exit.
    names: Vec<&'a str>,
    /// GNU local labels, in their separate lexical namespace.
    local_labels: HashMap<&'a str, &'a str>,
    /// Struct and union definitions, or `None` for an enum tag.
    tags: HashMap<&'a str, Option<usize>>,
    /// Enum tags, by index in the enum table, for debug info.
    enums: HashMap<&'a str, usize>,
}

impl Scope<'_> {
    fn is_empty(&self) -> bool {
        self.names.is_empty() && self.tags.is_empty()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum StatementSite {
    Controlled,
    Block,
    StatementExpr,
}

#[derive(Clone, Copy, PartialEq)]
enum Storage {
    None,
    Typedef,
    Extern,
    Static,
}

struct DeclSpec<'a> {
    ty: Ty<'a>,
    sugar: Sugar<'a>,
    infer: bool,
    implicit_int: bool,
    /// A struct or union defined here without a tag.
    untagged_record: bool,
    storage: Storage,
    auto_storage: bool,
    register_storage: bool,
    is_const: bool,
    is_volatile: bool,
    inline: bool,
    thread_local: bool,
    attrs: Attrs,
}

/// The weight of a nested statement, block, record, declarator or operand.
pub(crate) const BRACKET: u32 = 4;
/// The weight of a right operand of `?:` or `=`, which uses less stack.
pub(crate) const RIGHT_OPERAND: u32 = 1;
/// 1,024 levels of [`BRACKET`]. An 8 MiB stack holds at least that many in
/// the parser and in lowering.
const MAX_NESTING: u32 = 1024 * BRACKET;

#[derive(Clone, Copy, PartialEq)]
pub enum TypeMode {
    Integer(u64),
    ComplexBinary128,
}

#[derive(Default, Clone, PartialEq)]
pub struct Attrs {
    pub nonstring: bool,
    pub unused: bool,
    pub uninitialized: bool,
    pub mode: Option<(TypeMode, Loc)>,
    pub vector_size: Option<(u64, Loc)>,
    pub aligned: Option<u64>,
    pub alignas: Option<u64>,
    pub packed: bool,
    pub designated_init: Option<Loc>,
    pub transparent_union: Option<Loc>,
    pub microsoft_x64: Option<Loc>,
    pub gnu_inline: bool,
    pub returns_twice: bool,
    pub noreturn: bool,
    pub function_attrs: Sparse<keel_ir::FunctionAttrs>,
    pub function_policy: Option<Loc>,
    pub symbol: Sparse<SymbolAttrs>,
}

/// A set of attributes for which merging with the default set leaves the
/// other operand unchanged.
pub trait SparseAttrs: Default + PartialEq + 'static {
    /// The default set, read in place of an absent one.
    fn empty() -> &'static Self;
    fn merge(&mut self, other: Self);
}

/// Attributes that most declarators do not write. The set is allocated by
/// the first write; an absent set equals the default.
#[derive(Default, Clone)]
pub struct Sparse<T>(Option<Box<T>>);

impl<T: SparseAttrs> Sparse<T> {
    fn merge(&mut self, other: Self) {
        match (&mut self.0, other.0) {
            (_, None) => {}
            (None, other) => self.0 = other,
            (Some(attrs), Some(other)) => attrs.merge(*other),
        }
    }

    /// The set, if it has been written, without allocating it.
    fn written(&mut self) -> Option<&mut T> {
        self.0.as_deref_mut()
    }
}

impl<T: SparseAttrs> std::ops::Deref for Sparse<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.0.as_deref().unwrap_or(T::empty())
    }
}

impl<T: SparseAttrs> std::ops::DerefMut for Sparse<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0.get_or_insert_default()
    }
}

impl<T: SparseAttrs> PartialEq for Sparse<T> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

/// Linkage, placement and cleanup attributes of the declared symbol.
#[derive(Default, Clone, PartialEq)]
pub struct SymbolAttrs {
    pub alias: Option<(usize, Loc)>,
    pub alias_conflict: Option<Loc>,
    /// `visibility(..)` and where it was written; see `Global::visibility`.
    pub visibility: Option<(Visibility, Loc)>,
    /// Where a different visibility than `visibility` was written.
    pub visibility_conflict: Option<Loc>,
    /// Where `weak` was written; see `Global::weak`.
    pub weak: Option<Loc>,
    pub lifecycle: Option<Loc>,
    pub used: Option<Loc>,
    pub retain: Option<Loc>,
    pub section: Option<(keel_ir::SectionName, Loc)>,
    pub section_conflict: Option<Loc>,
    pub cleanup: Option<(usize, Loc)>,
    pub cleanup_conflict: Option<Loc>,
}

impl SymbolAttrs {
    const EMPTY: Self = Self {
        alias: None,
        alias_conflict: None,
        visibility: None,
        visibility_conflict: None,
        weak: None,
        lifecycle: None,
        used: None,
        retain: None,
        section: None,
        section_conflict: None,
        cleanup: None,
        cleanup_conflict: None,
    };

    fn set_visibility(&mut self, visibility: Visibility, loc: Loc) {
        match self.visibility {
            None => self.visibility = Some((visibility, loc)),
            Some((v, _)) if v != visibility => {
                self.visibility_conflict.get_or_insert(loc);
            }
            Some(_) => {}
        }
    }
}

impl SparseAttrs for SymbolAttrs {
    fn empty() -> &'static Self {
        &Self::EMPTY
    }

    fn merge(&mut self, other: Self) {
        if let Some((visibility, loc)) = other.visibility {
            self.set_visibility(visibility, loc);
        }
        self.visibility_conflict = self.visibility_conflict.or(other.visibility_conflict);
        if self.alias.is_some() && other.alias.is_some() {
            self.alias_conflict = other.alias.map(|(_, loc)| loc);
        }
        self.alias_conflict = self.alias_conflict.or(other.alias_conflict);
        self.alias = self.alias.or(other.alias);
        self.weak = self.weak.or(other.weak);
        self.lifecycle = self.lifecycle.or(other.lifecycle);
        self.used = self.used.or(other.used);
        self.retain = self.retain.or(other.retain);
        if self
            .section
            .zip(other.section)
            .is_some_and(|(a, b)| a.0 != b.0)
        {
            self.section_conflict = other.section.map(|s| s.1);
        }
        self.section_conflict = self.section_conflict.or(other.section_conflict);
        self.section = self.section.or(other.section);
        if self.cleanup.is_some() && other.cleanup.is_some() {
            self.cleanup_conflict = other.cleanup.map(|(_, loc)| loc);
        }
        self.cleanup_conflict = self.cleanup_conflict.or(other.cleanup_conflict);
        self.cleanup = other.cleanup.or(self.cleanup);
    }
}

impl SparseAttrs for keel_ir::FunctionAttrs {
    fn empty() -> &'static Self {
        static EMPTY: std::sync::LazyLock<keel_ir::FunctionAttrs> =
            std::sync::LazyLock::new(keel_ir::FunctionAttrs::default);
        &EMPTY
    }

    /// Attribute parsing builds sorted contract lists, so merging with the
    /// default leaves them unchanged.
    fn merge(&mut self, other: Self) {
        keel_ir::FunctionAttrs::merge(self, other);
    }
}

impl Attrs {
    fn merge(&mut self, other: Self) {
        self.symbol.merge(other.symbol);
        self.mode = other.mode.or(self.mode);
        self.vector_size = other.vector_size.or(self.vector_size);
        if let Some(a) = other.aligned {
            self.aligned = Some(self.aligned.unwrap_or(1).max(a));
        }
        if let Some(a) = other.alignas {
            self.alignas = Some(self.alignas.unwrap_or(0).max(a));
        }
        self.nonstring |= other.nonstring;
        self.unused |= other.unused;
        self.uninitialized |= other.uninitialized;
        self.packed |= other.packed;
        self.designated_init = self.designated_init.or(other.designated_init);
        self.transparent_union = self.transparent_union.or(other.transparent_union);
        self.microsoft_x64 = self.microsoft_x64.or(other.microsoft_x64);
        self.gnu_inline |= other.gnu_inline;
        self.returns_twice |= other.returns_twice;
        self.noreturn |= other.noreturn;
        self.function_attrs.merge(other.function_attrs);
        self.function_policy = self.function_policy.or(other.function_policy);
    }
    /// Rejects the attributes that only a function or an object with
    /// linkage can carry, written where no such symbol is declared.
    fn no_type_attrs(&self) -> R<()> {
        if let Some(loc) = self.microsoft_x64 {
            return Err(unsupported_attribute(loc, "ms_abi"));
        }
        self.no_cleanup()?;
        if self.nonstring {
            return Err(Error::new(
                Loc::default(),
                "nonstring requires a character array or pointer declaration",
            ));
        }
        if let Some(loc) = self
            .mode
            .map(|(_, loc)| loc)
            .or(self.vector_size.map(|(_, loc)| loc))
        {
            return Err(Error::new(
                loc,
                "type-changing attribute is not supported in this position",
            ));
        }
        Ok(())
    }
    fn no_cleanup(&self) -> R<()> {
        if let Some((_, loc)) = self.symbol.cleanup {
            return Err(Error::new(
                loc,
                "cleanup applies only to automatic local objects",
            ));
        }
        Ok(())
    }
    fn no_symbol_attrs(&self) -> R<()> {
        if let Some(loc) = self.function_policy {
            return Err(Error::new(
                loc,
                "function policy attributes require a function declaration",
            ));
        }
        if let Some(loc) = self.microsoft_x64 {
            return Err(unsupported_attribute(loc, "ms_abi"));
        }
        self.no_cleanup()?;
        let symbol = &*self.symbol;
        if let Some((_, loc)) = symbol.alias {
            return Err(Error::new(
                loc,
                "alias requires a file-scope function declaration",
            ));
        }
        if let Some(loc) = symbol
            .lifecycle
            .or(symbol.used)
            .or(symbol.retain)
            .or(symbol.section.map(|s| s.1))
        {
            return Err(Error::new(
                loc,
                "lifecycle/used/retain/section attributes require a function or static-storage object",
            ));
        }
        if let Some(loc) = symbol.weak {
            return Err(Error::new(
                loc,
                "weak applies only to functions and variables with external linkage",
            ));
        }
        if let Some(loc) = symbol.visibility_conflict.or(symbol
            .visibility
            .filter(|(v, _)| v.hidden())
            .map(|(_, loc)| loc))
        {
            return Err(Error::new(
                loc,
                "non-default visibility applies only to functions and variables with linkage",
            ));
        }
        Ok(())
    }
    fn alignment(&self) -> Option<u64> {
        self.aligned
            .into_iter()
            .chain(self.alignas.filter(|a| *a != 0))
            .max()
    }
}

/// Known nonlocal calls cannot participate in lexical cleanup unwinding.
pub(crate) fn nonlocal_exit(global: &Global<'_>) -> bool {
    let known = |name| {
        matches!(
            name,
            "setjmp"
                | "_setjmp"
                | "sigsetjmp"
                | "__sigsetjmp"
                | "savectx"
                | "vfork"
                | "longjmp"
                | "_longjmp"
                | "siglongjmp"
                | "__longjmp_chk"
                | "__builtin_longjmp"
                | "__builtin_setjmp"
        )
    };
    // A local C name can still call a known nonlocal runtime entry through
    // an asm linker label, including one supplied by a later declaration.
    global.returns_twice || known(global.name) || known(global.symbol)
}

pub(crate) fn unsupported_attribute(loc: Loc, name: &str) -> Error {
    Error::new(
        loc,
        format!("attribute `{name}` requires semantics that are not supported"),
    )
}

/// A parsed declarator: the name (if not abstract) and the full type.
pub struct Declarator<'a> {
    pub name: Option<(&'a str, Loc)>,
    pub ty: Ty<'a>,
    pub sugar: Sugar<'a>,
    /// `const` or `volatile` on the declared object itself.
    pub is_const: bool,
    pub is_volatile: bool,
    pub attrs: Attrs,
}

pub(crate) struct SwitchCtx<'a> {
    region: usize,
    pub ty: Ty<'a>,
    pub cases: Vec<SwitchCase>,
    /// Disjoint case ranges, keyed by the ordered start key, for overlap checks.
    pub case_ranges: std::collections::BTreeMap<u64, (i64, i64)>,
    pub default: Option<usize>,
    pub labels: usize,
}

/// Per-function state.
pub(crate) struct FuncState<'a> {
    pub locals: Vec<Local<'a>>,
    unused_objects: Option<unused::Objects>,
    labels: Labels<'a>,
    /// How many loop bodies enclose the statement being parsed.
    loops: usize,
    /// Pending captures, consumed by the declaration or type-name expression.
    pub vla_bounds: Vec<(LocalId, Expr<'a>)>,
    pub has_vm: bool,
    has_cleanup: bool,
    pub cleanup_unsupported_exit: Option<(Loc, &'static str)>,
    /// Direct calls retained for cleanup contract checks after all redeclarations.
    pub direct_calls: Vec<(usize, Loc)>,
    /// Block scopes, by their parent, and the one being parsed.
    pub scopes: Vec<Option<usize>>,
    pub scope: Option<usize>,
    pub static_locals: Vec<(usize, Option<usize>)>,
    pub label_addrs: Vec<&'a str>,
    /// Each `label_addrs` entry's number, from 1.
    pub label_addr_numbers: HashMap<&'a str, usize>,
    pub ret: Ty<'a>,
    ret_enum: Option<usize>,
    pub name: &'a str,
    pub switches: Vec<SwitchCtx<'a>>,
    /// The function's resolved x86 features, when x86 builtin calls in it are
    /// checked against them.
    pub x86_features: Option<keel_asm_ir::x86::Features>,
    /// The first builtin call those features do not permit.
    pub x86_feature_error: Option<Error>,
}

struct Parameter<'a> {
    name: Option<&'a str>,
    id: LocalId,
    loc: Loc,
}

/// The scope and locals of a completed function declarator, reusable by a
/// definition. Parsing another declarator can replace this slot.
struct ParameterList<'a> {
    function: &'a FuncTy<'a>,
    scope: Scope<'a>,
    bindings: Vec<(&'a str, Sym)>,
    state: FuncState<'a>,
    parameters: Vec<Parameter<'a>>,
    star: bool,
}

/// A parsed function definition awaiting its [`FrozenBodyArena`] when the
/// parser's current [`ParserBodyArena`] group is frozen.
struct PendingFunc<'a> {
    global: usize,
    ty: &'a FuncTy<'a>,
    params: Vec<LocalId>,
    locals: Vec<Local<'a>>,
    has_vm: bool,
    has_cleanup: bool,
    label_depths: LabelDepths<'a>,
    direct_calls: Vec<(usize, Loc)>,
    scopes: Vec<Option<usize>>,
    static_locals: Vec<(usize, Option<usize>)>,
    label_addrs: Vec<&'a str>,
    x86_feature_error: Option<Error>,
    body: &'a [Stmt<'a>],
    loc: Loc,
}

impl<'a> PendingFunc<'a> {
    fn into_func_def(self, nodes: FrozenBodyArena) -> FuncDef<'a> {
        FuncDef {
            global: self.global,
            ty: self.ty,
            params: self.params,
            locals: self.locals,
            has_vm: self.has_vm,
            has_cleanup: self.has_cleanup,
            label_depths: self.label_depths,
            direct_calls: self.direct_calls,
            scopes: self.scopes,
            static_locals: self.static_locals,
            label_addrs: self.label_addrs,
            x86_feature_error: self.x86_feature_error,
            body: self.body,
            loc: self.loc,
            nodes,
        }
    }
}

pub struct Parser<'a> {
    lexer: Lexer<'a>,
    /// Tokens of the file-scope declaration being parsed, and those read
    /// ahead. Earlier ones are dropped between declarations; only
    /// backtracking within a declaration revisits tokens.
    toks: Vec<Token<'a>>,
    /// The lexer has given `Eof`, the last of `toks`.
    lexed_all: bool,
    /// The first lexical error, which wins over any parse error.
    lex_error: Option<Error>,
    /// Token positions are saved to come back to: earlier tokens must stay.
    pinned: u32,
    pub(crate) text: Strings<'a>,
    pos: usize,
    scopes: Vec<Scope<'a>>,
    /// Empty name lists from exited scopes.
    scope_names: Vec<Vec<&'a str>>,
    /// One spelling lookup, followed by its innermost binding. The short
    /// stack also supports file-scope declarations introduced inside blocks.
    /// Names are interned, so they are keyed by address (see `name_key`).
    names: HashMap<usize, SmallVec<[(usize, Sym); 2]>>,
    pub(crate) arena: &'a bumpalo::Bump,
    /// Where expressions and statements go: the body arena of the function
    /// being parsed, else `arena`.
    nodes: &'a bumpalo::Bump,
    body_arena: Option<ParserBodyArena>,
    /// Bodies allocated in the open `body_arena`, frozen into `funcs` on group
    /// rotation or at the end of parsing.
    pending_funcs: Vec<(PendingFunc<'a>, usize)>,
    type_nodes: TypeNodes<'a>,
    pub structs: Vec<StructDef<'a>>,
    pub typedefs: Vec<TypedefDef<'a>>,
    pub enums: Vec<EnumDef<'a>>,
    pub globals: Vec<Global<'a>>,
    pub funcs: Vec<FuncDef<'a>>,
    pub strings: Vec<StrLit<'a>>,
    pub(crate) assembly: Vec<String>,
    alias_names: Vec<&'a str>,
    aliases: HashMap<usize, (usize, Loc)>,
    literal_ids: [HashMap<&'a [u8], usize>; 3],
    /// Globals first declared in a block, by name.
    block_externs: HashMap<&'a str, usize>,
    /// Tentative definitions of a type that a later declaration must complete.
    incomplete_objects: Vec<(usize, Loc)>,
    /// Symbols that a static local's `function.name` could repeat.
    dotted_symbols: HashSet<&'a str>,
    /// The weight of the constructs being parsed; see [`Parser::nested`].
    nesting: u32,
    /// Emptied statement buffers, for blocks to reuse.
    stmt_bufs: Vec<Vec<Stmt<'a>>>,
    /// Emptied argument buffers, for calls to reuse.
    pub(crate) expr_bufs: Vec<Vec<Expr<'a>>>,
    pub(crate) fs: Option<FuncState<'a>>,
    /// Functions declared at file scope at least once without `inline` (or with
    /// `extern`), for which inline-only emission does not apply.
    /// Explicit static linkage, recorded in `Global::internal`, still wins.
    external_def: HashSet<usize>,
    /// Runtime bounds are admitted in automatic and parameter declarators.
    vla_allowed: bool,
    in_parameter_list: bool,
    last_parameters: Option<ParameterList<'a>>,
    parameter_arrays: Vec<(&'a ArrayTy<'a>, TypeQualifiers)>,
    parameter_star: bool,
    /// Counts names made up for static locals and compound literals.
    unique: usize,
    pub(crate) target: Target,
    pub(crate) c_layout: CDataLayout,
    pub(crate) language: crate::LanguageOptions,
    pub(crate) warnings: Vec<Error>,
    unused_globals: Option<unused::Objects>,
    unused_typedefs: Option<unused::Typedefs>,
    /// SysV's `struct __va_list_tag`, once a `va_list` needs it.
    va_list_tag: Option<usize>,
    /// The module's x86 feature baseline, when builtin calls are checked.
    x86_features: Option<keel_asm_ir::x86::Features>,
    /// The widest atomic object, in bytes, from `max_atomic_size`.
    pub(crate) max_atomic: u64,
}

/// A keyword that starts a type name or declaration.
const TYPE_WORD: u8 = 1;
/// A word that cannot be an identifier.
const RESERVED: u8 = 2;

/// Keywords and what they are. The few type keywords that are typedef-like
/// names (`__builtin_va_list`, `__int128_t`, `__uint128_t`) are not
/// reserved.
const KEYWORDS: [(&str, u8); 79] = [
    ("void", TYPE_WORD | RESERVED),
    ("_Bool", TYPE_WORD | RESERVED),
    ("char", TYPE_WORD | RESERVED),
    ("short", TYPE_WORD | RESERVED),
    ("int", TYPE_WORD | RESERVED),
    ("long", TYPE_WORD | RESERVED),
    ("float", TYPE_WORD | RESERVED),
    ("double", TYPE_WORD | RESERVED),
    ("signed", TYPE_WORD | RESERVED),
    ("unsigned", TYPE_WORD | RESERVED),
    ("__signed", TYPE_WORD | RESERVED),
    ("__signed__", TYPE_WORD | RESERVED),
    ("struct", TYPE_WORD | RESERVED),
    ("union", TYPE_WORD | RESERVED),
    ("enum", TYPE_WORD | RESERVED),
    ("typedef", TYPE_WORD | RESERVED),
    ("extern", TYPE_WORD | RESERVED),
    ("static", TYPE_WORD | RESERVED),
    ("auto", TYPE_WORD | RESERVED),
    ("register", TYPE_WORD | RESERVED),
    ("const", TYPE_WORD | RESERVED),
    ("volatile", TYPE_WORD | RESERVED),
    ("restrict", TYPE_WORD | RESERVED),
    ("__restrict", TYPE_WORD | RESERVED),
    ("__restrict__", TYPE_WORD | RESERVED),
    ("__const", TYPE_WORD | RESERVED),
    ("__volatile", TYPE_WORD | RESERVED),
    ("__volatile__", TYPE_WORD | RESERVED),
    ("__label__", RESERVED),
    ("inline", TYPE_WORD | RESERVED),
    ("__inline", TYPE_WORD | RESERVED),
    ("__inline__", TYPE_WORD | RESERVED),
    ("_Noreturn", TYPE_WORD | RESERVED),
    ("_Thread_local", TYPE_WORD | RESERVED),
    ("__thread", TYPE_WORD | RESERVED),
    ("_Alignas", TYPE_WORD | RESERVED),
    ("__attribute__", TYPE_WORD | RESERVED),
    ("__attribute", TYPE_WORD | RESERVED),
    ("_Nullable", TYPE_WORD | RESERVED),
    ("_Nonnull", TYPE_WORD | RESERVED),
    ("_Null_unspecified", TYPE_WORD | RESERVED),
    ("__nullable", TYPE_WORD | RESERVED),
    ("__nonnull", TYPE_WORD | RESERVED),
    ("__int128", TYPE_WORD | RESERVED),
    ("__int128_t", TYPE_WORD),
    ("__uint128_t", TYPE_WORD),
    ("_Float16", TYPE_WORD | RESERVED),
    ("__float128", TYPE_WORD | RESERVED),
    ("__builtin_va_list", TYPE_WORD),
    ("__SVFloat32_t", TYPE_WORD),
    ("__SVFloat64_t", TYPE_WORD),
    ("__SVBool_t", TYPE_WORD),
    ("typeof", TYPE_WORD | RESERVED),
    ("__typeof__", TYPE_WORD | RESERVED),
    ("__typeof", TYPE_WORD | RESERVED),
    ("__auto_type", TYPE_WORD | RESERVED),
    ("_Complex", TYPE_WORD | RESERVED),
    ("_Imaginary", RESERVED),
    ("_Atomic", TYPE_WORD | RESERVED),
    ("if", RESERVED),
    ("else", RESERVED),
    ("while", RESERVED),
    ("do", RESERVED),
    ("for", RESERVED),
    ("switch", RESERVED),
    ("case", RESERVED),
    ("default", RESERVED),
    ("break", RESERVED),
    ("continue", RESERVED),
    ("return", RESERVED),
    ("goto", RESERVED),
    ("sizeof", RESERVED),
    ("_Alignof", RESERVED),
    ("__alignof__", RESERVED),
    ("_Static_assert", RESERVED),
    ("_Generic", RESERVED),
    ("asm", RESERVED),
    ("__asm", RESERVED),
    ("__asm__", RESERVED),
];

// BEGIN GENERATED KEYWORD ASSOCIATIONS
// Regenerate with: python3 tools/gen_c_keywords.py
const MIN_KEYWORD_LEN: usize = 2;
const MAX_KEYWORD_LEN: usize = 17;
#[rustfmt::skip]
const ASSO0: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 233,
    0, 171, 196, 30, 4, 252, 219, 136, 0, 197, 0, 0, 75, 0, 0, 0,
    0, 0, 57, 82, 100, 18, 2, 35, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
#[rustfmt::skip]
const ASSO1: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 231, 0, 6, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 158,
    0, 0, 0, 41, 80, 236, 137, 217, 188, 0, 0, 118, 254, 76, 71, 236,
    0, 0, 253, 160, 165, 0, 0, 0, 162, 70, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
#[rustfmt::skip]
const ASSO2: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 126, 154, 0, 213, 0, 0, 0, 200, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 136, 148, 250, 148, 144, 94, 0, 165, 136, 0, 0, 115, 79, 188, 201,
    0, 0, 216, 0, 126, 10, 0, 0, 0, 174, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
// END GENERATED KEYWORD ASSOCIATIONS

/// A collision-free slot for known keywords. Other words still need comparison.
const fn keyword_slot(word: &[u8]) -> usize {
    let n = word.len();
    (n + ASSO0[word[0] as usize] as usize
        + ASSO1[word[n - 1] as usize] as usize
        + ASSO2[word[n.saturating_sub(3)] as usize] as usize)
        & 255
}

/// A keyword index plus one, or zero for an empty slot.
const KEYWORD_SLOTS: [u8; 256] = {
    assert!(
        KEYWORDS.len() <= u8::MAX as usize,
        "too many keyword indices"
    );
    let mut slots = [0u8; 256];
    let mut k = 0;
    while k < KEYWORDS.len() {
        let word = KEYWORDS[k].0.as_bytes();
        assert!(
            word.len() >= MIN_KEYWORD_LEN && word.len() <= MAX_KEYWORD_LEN,
            "keyword length changed; regenerate keyword associations"
        );
        let slot = keyword_slot(word);
        assert!(
            slots[slot] == 0,
            "keyword collision; regenerate keyword associations"
        );
        slots[slot] = k as u8 + 1;
        k += 1;
    }
    slots
};

/// What `s` is as a keyword: `TYPE_WORD` and `RESERVED` bits.
#[inline]
fn keyword_class(s: &str) -> u8 {
    if !(MIN_KEYWORD_LEN..=MAX_KEYWORD_LEN).contains(&s.len()) {
        return 0;
    }
    let k = KEYWORD_SLOTS[keyword_slot(s.as_bytes())];
    if k == 0 {
        return 0;
    }
    let (word, class) = KEYWORDS[k as usize - 1];
    if word == s { class } else { 0 }
}

fn is_type_keyword(s: &str) -> bool {
    keyword_class(s) & TYPE_WORD != 0
}

#[cfg(test)]
const TYPE_KEYWORDS: &[&str] = &[
    "void",
    "_Bool",
    "char",
    "short",
    "int",
    "long",
    "float",
    "double",
    "signed",
    "unsigned",
    "__signed",
    "__signed__",
    "struct",
    "union",
    "enum",
    "typedef",
    "extern",
    "static",
    "auto",
    "register",
    "const",
    "volatile",
    "restrict",
    "__restrict",
    "__restrict__",
    "__const",
    "__volatile",
    "__volatile__",
    "inline",
    "__inline",
    "__inline__",
    "_Noreturn",
    "_Thread_local",
    "__thread",
    "_Alignas",
    "__attribute__",
    "__attribute",
    "_Nullable",
    "_Nonnull",
    "_Null_unspecified",
    "__nullable",
    "__nonnull",
    "__int128",
    "__int128_t",
    "__uint128_t",
    "_Float16",
    "__float128",
    "__builtin_va_list",
    "__SVFloat32_t",
    "__SVFloat64_t",
    "__SVBool_t",
    "typeof",
    "__typeof__",
    "__typeof",
    "__auto_type",
    "_Complex",
    "_Atomic",
];

/// Qualifiers that change nothing for code generation.
const IGNORED_QUALIFIERS: &[&str] = &[
    "_Nullable",
    "_Nonnull",
    "_Null_unspecified",
    "__nullable",
    "__nonnull",
];

impl<'a> Parser<'a> {
    #[cfg(any(test, feature = "profile"))]
    pub fn new(src: &'a str, path: &str, target: Target, text: Strings<'a>) -> Self {
        Self::with_language(src, path, target, text, crate::LanguageOptions::default())
    }

    pub fn with_language(
        src: &'a str,
        path: &str,
        target: Target,
        mut text: Strings<'a>,
        language: crate::LanguageOptions,
    ) -> Self {
        let lexer = Lexer::new(src, path, &mut text);
        Self::with_lexer(lexer, target, text, language)
    }

    pub(crate) fn with_lexer(
        lexer: Lexer<'a>,
        target: Target,
        text: Strings<'a>,
        language: crate::LanguageOptions,
    ) -> Self {
        let lexer = lexer.with_character_types_for_target(language.character_types, target);
        let arena = text.arena();
        let mut p = Self {
            lexer,
            toks: Vec::new(),
            lexed_all: false,
            lex_error: None,
            pinned: 0,
            text,
            pos: 0,
            scopes: vec![Scope::default()],
            scope_names: Vec::new(),
            names: HashMap::default(),
            arena,
            nodes: arena,
            body_arena: None,
            pending_funcs: Vec::new(),
            type_nodes: TypeNodes::new(arena),
            structs: Vec::new(),
            typedefs: Vec::new(),
            enums: Vec::new(),
            globals: Vec::new(),
            funcs: Vec::new(),
            strings: Vec::new(),
            assembly: Vec::new(),
            alias_names: Vec::new(),
            aliases: HashMap::default(),
            literal_ids: Default::default(),
            block_externs: HashMap::default(),
            incomplete_objects: Vec::new(),
            dotted_symbols: HashSet::default(),
            nesting: 0,
            stmt_bufs: Vec::new(),
            expr_bufs: Vec::new(),
            fs: None,
            external_def: HashSet::default(),
            vla_allowed: false,
            in_parameter_list: false,
            last_parameters: None,
            parameter_arrays: Vec::new(),
            parameter_star: false,
            unique: 0,
            target,
            language,
            warnings: Vec::new(),
            unused_globals: language.unused.track_globals().then(Default::default),
            unused_typedefs: language.unused.local_typedefs.then(Default::default),
            c_layout: if target == Target::Wasm32UnknownUnknown {
                CDataLayout::WASM32
            } else {
                CDataLayout::NATIVE_LP64
            },
            va_list_tag: None,
            x86_features: None,
            max_atomic: crate::predefined::max_atomic_size(target, None),
        };
        p.fill();
        p
    }

    pub(crate) fn close_input(&mut self) {
        self.lexer.close_input();
    }

    pub(crate) fn plain_char(&self) -> Ty<'a> {
        let signed = self
            .language
            .character_types
            .plain_char_signed
            .unwrap_or(self.target != Target::Aarch64LinuxGnu);
        Ty::Int(if signed {
            IntKind::Char
        } else {
            IntKind::UPlainChar
        })
    }

    pub(crate) fn wide_char(&self) -> Ty<'a> {
        if self.language.character_types.short_wchar {
            Ty::Int(IntKind::UShort)
        } else if self.c_layout == CDataLayout::NATIVE_LP64
            && self.target == Target::Aarch64LinuxGnu
        {
            UINT
        } else {
            INT
        }
    }

    /// Private model seam for declaration tests and the separately validated
    /// integer-only lowering checkpoint. Never pass its AST to a native backend;
    /// production construction selects a model from the explicit target.
    #[cfg(test)]
    pub(crate) fn declarations_with_layout(
        src: &'a str,
        target: Target,
        text: Strings<'a>,
        layout: CDataLayout,
    ) -> R<Self> {
        let mut p = Self::new(src, "layout-declarations.c", target, text);
        p.c_layout = layout;
        p.translation_unit()?;
        Ok(p)
    }

    /// Check x86 builtin calls against `baseline` plus each function's own
    /// target features. Only x86-64 has x86 builtins.
    pub fn set_x86_features(&mut self, baseline: Option<keel_asm_ir::x86::Features>) {
        self.x86_features = baseline.filter(|_| self.target == Target::X86_64LinuxGnu);
    }

    /// Set the x86 features every function has, which decide whether
    /// 16-byte atomics are available.
    pub fn set_x86_baseline(&mut self, baseline: Option<keel_asm_ir::x86::Features>) {
        self.max_atomic = crate::predefined::max_atomic_size(self.target, baseline);
    }

    /// The error for an object of type `ty`, aligned to `align`, that is a
    /// valid 16-byte atomic except that x86-64 lacks CX16.
    pub(crate) fn wide_atomic_error(&self, ty: &Ty<'a>, align: u64, loc: Loc) -> Option<Error> {
        let types = self.types().with_max_atomic(16);
        (self.target == Target::X86_64LinuxGnu
            && self.max_atomic < 16
            && types.atomic_size(ty, align) == Some(16))
        .then(|| {
            Error::new(
                loc,
                "16-byte atomics require CX16: compile with `--cpu-level v2` or \
                     `--target-features cx16`",
            )
        })
    }

    /// The features x86 builtin calls in function `g`, defined at `loc`, may
    /// use. Compiler-owned header bodies are not checked: once inlined they
    /// take their caller's features, and the backend checks what remains.
    /// Features that fail to resolve are left to the backend to report.
    fn function_x86_features(&self, g: usize, loc: Loc) -> Option<keel_asm_ir::x86::Features> {
        let baseline = self.x86_features?;
        let file = self.lexer.files.get(loc.file as usize)?;
        if file.starts_with(crate::headers::ROOT) {
            return None;
        }
        self.globals[g]
            .function_attrs
            .target_features
            .resolve(baseline)
            .ok()
    }

    /// The file names line markers mentioned; a `Loc::file` indexes them.
    pub fn take_files(&mut self) -> Vec<&'a str> {
        std::mem::take(&mut self.lexer.files)
    }

    pub(crate) fn require_native_layout(&self, loc: Loc, subject: &str) -> R<()> {
        if self.c_layout != CDataLayout::NATIVE_LP64 {
            return Err(Error::new(
                loc,
                format!("{subject} requires the native C layout"),
            ));
        }
        Ok(())
    }

    /// `__builtin_va_list`. Apple's is a pointer to the next argument.
    /// SysV's is `struct __va_list_tag[1]`: the offsets of the next
    /// general and vector register in the callee's register save area,
    /// the next stack argument, and the save area. Being an array, it
    /// decays to a pointer when passed, and a `va_list` parameter is one.
    fn va_list(&mut self) -> Ty<'a> {
        if self.target == Target::Wasm32UnknownUnknown {
            // Declaration-only: do not borrow a native variadic representation.
            return Ty::Opaque(&OpaqueTy {
                name: "__builtin_va_list",
                size: 4,
                align: 4,
            });
        }
        if self.target == Target::Aarch64AppleDarwin {
            return self.ptr_type(crate::types::CHAR);
        }
        let id = *self.va_list_tag.get_or_insert_with(|| {
            let mut member = |name: &str, ty: Ty<'a>, offset| Member {
                nonstring: false,
                align: Types::new(&self.structs, self.c_layout).align(&ty),
                name: Some(self.text.intern(name)),
                ty,
                sugar: Sugar::Plain,
                offset,
                bits: None,
            };
            let void_ptr = Ty::Ptr(&Ty::Void);
            self.structs.push(StructDef {
                tag: Some("__va_list_tag"),
                members: if self.target == Target::Aarch64LinuxGnu {
                    vec![
                        member("__stack", void_ptr, 0),
                        member("__gr_top", void_ptr, 8),
                        member("__vr_top", void_ptr, 16),
                        member("__gr_offs", crate::types::INT, 24),
                        member("__vr_offs", crate::types::INT, 28),
                    ]
                } else {
                    vec![
                        member("gp_offset", crate::types::UINT, 0),
                        member("fp_offset", crate::types::UINT, 4),
                        member("overflow_arg_area", void_ptr, 8),
                        member("reg_save_area", void_ptr, 16),
                    ]
                },
                size: if self.target == Target::Aarch64LinuxGnu {
                    32
                } else {
                    24
                },
                align: 8,
                complete: true,
                ..StructDef::default()
            });
            self.structs.len() - 1
        });
        let elem = Ty::Struct(id);
        if self.target == Target::Aarch64LinuxGnu {
            elem
        } else {
            self.array_type(elem, Some(1))
        }
    }

    // ---- tokens ----

    pub(crate) fn peek(&self) -> Tok<'a> {
        self.toks[self.pos].tok
    }

    pub(crate) fn peek_at(&self, n: usize) -> Tok<'a> {
        self.toks[(self.pos + n).min(self.toks.len() - 1)].tok
    }

    pub(crate) fn loc(&self) -> Loc {
        self.toks[self.pos].loc
    }

    pub(crate) fn advance(&mut self) -> Tok<'a> {
        let tok = self.toks[self.pos].tok;
        self.bump();
        tok
    }

    /// Moves to the next token, staying on `Eof`. At least the token after
    /// the current one is always lexed.
    #[inline]
    fn bump(&mut self) {
        // Statement attributes inspect through the fourth token. Keep that
        // lookahead valid even when the lexer refills its token chunk.
        if self.pos + 4 < self.toks.len() {
            self.pos += 1;
        } else {
            self.bump_slow();
        }
    }

    #[cold]
    fn bump_slow(&mut self) {
        self.fill();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
    }

    /// Lexes the next tokens. A lexical error ends the input there, and
    /// is reported in place of whatever the parser makes of it.
    fn fill(&mut self) {
        const CHUNK: usize = 256;
        if self.lexed_all {
            return;
        }
        self.lexed_all = match self.lexer.tokens(&mut self.text, &mut self.toks, CHUNK) {
            Ok(eof) => eof,
            Err(e) => {
                self.toks.push(Token {
                    tok: Tok::Eof,
                    loc: e.loc,
                    pack: 0,
                });
                self.lex_error = Some(e);
                true
            }
        };
    }

    /// Drops the tokens before the current one, between declarations,
    /// statements and initializers, unless a position is saved.
    pub(crate) fn release_tokens(&mut self) {
        if self.pos >= 4096 && self.pinned == 0 {
            self.toks.drain(..self.pos);
            self.pos = 0;
        }
    }

    pub(crate) fn pos_save(&self) -> usize {
        self.pos
    }

    pub(crate) fn pos_restore(&mut self, pos: usize) {
        self.pos = pos;
    }

    // Inlined, so each comparison is with a known spelling and needs no
    // general string comparison.
    #[inline]
    pub(crate) fn is(&self, p: &str) -> bool {
        match self.peek() {
            Tok::Punct(q) => q == p,
            Tok::Ident(s) => s == p,
            _ => false,
        }
    }

    #[inline]
    pub(crate) fn eat(&mut self, p: &str) -> bool {
        if self.is(p) {
            self.bump();
            true
        } else {
            false
        }
    }

    #[inline]
    pub(crate) fn expect(&mut self, p: &str) -> R<()> {
        if self.eat(p) {
            Ok(())
        } else {
            Err(self.expected(p))
        }
    }

    #[cold]
    fn expected(&self, p: &str) -> Error {
        self.unexpected(&format!("`{p}`"))
    }

    pub(crate) fn unexpected(&self, wanted: &str) -> Error {
        let found = match self.peek() {
            Tok::Ident(s) => format!("`{s}`"),
            Tok::Punct(p) => format!("`{p}`"),
            Tok::Int { value, .. } => format!("`{value}`"),
            Tok::Float { value, .. } | Tok::Imaginary { value, .. } => format!("`{value}`"),
            Tok::Char(..) => "a character constant".into(),
            Tok::BadNumber(text) => format!("invalid number `{text}`"),
            Tok::Str { .. } => "a string".into(),
            Tok::Eof => "the end of the file".into(),
        };
        Error::new(self.loc(), format!("expected {wanted}, found {found}"))
    }

    pub(crate) fn ident(&mut self) -> R<&'a str> {
        match self.peek() {
            Tok::Ident(s) if !is_keyword(s) => {
                self.advance();
                Ok(s)
            }
            _ => Err(self.unexpected("an identifier")),
        }
    }

    /// Skips tokens up to and including the `)` matching the `(` just
    /// consumed.
    fn skip_parens(&mut self) -> R<()> {
        let mut depth = 1;
        while depth > 0 {
            match self.advance() {
                Tok::Punct("(") => depth += 1,
                Tok::Punct(")") => depth -= 1,
                Tok::Eof => return Err(self.unexpected("`)`")),
                _ => {}
            }
        }
        Ok(())
    }

    // ---- scopes ----

    pub(crate) fn push_scope(&mut self) {
        self.scopes.push(Scope {
            names: self.scope_names.pop().unwrap_or_default(),
            ..Scope::default()
        });
    }

    pub(crate) fn pop_scope(&mut self) {
        let scope = self.take_scope();
        self.scope_names.push(scope.names);
    }

    fn take_scope(&mut self) -> Scope<'a> {
        let depth = self.scopes.len() - 1;
        let mut scope = self.scopes.pop().unwrap();
        for name in scope.names.drain(..).rev() {
            let key = self.name_key(name);
            let bindings = self.names.get_mut(&key).unwrap();
            debug_assert_eq!(bindings.last().unwrap().0, depth);
            bindings.pop();
            if bindings.is_empty() {
                self.names.remove(&key);
            }
        }
        scope
    }

    /// Opens a block scope in a function, giving its index.
    pub(crate) fn push_block(&mut self, statement_expr: bool) -> usize {
        self.push_scope();
        let fs = self.fs.as_mut().unwrap();
        fs.scopes.push(fs.scope);
        let id = fs.scopes.len() - 1;
        fs.scope = Some(id);
        if statement_expr {
            fs.labels.enter(fs.scope, Barrier::StatementExpr);
        }
        id
    }

    pub(crate) fn pop_block(&mut self) {
        self.pop_scope();
        let fs = self.fs.as_mut().unwrap();
        let scope = fs.scope.unwrap();
        fs.labels.leave(scope);
        fs.scope = fs.scopes[scope];
    }

    /// The scope tables' key for interned `name`: interning gives each
    /// spelling one address.
    fn name_key(&self, name: &str) -> usize {
        debug_assert!(
            self.text.get(name).is_some_and(|n| std::ptr::eq(n, name)),
            "`{name}` is not interned"
        );
        name.as_ptr() as usize
    }

    fn lookup(&self, name: &str) -> Option<&Sym> {
        self.names
            .get(&self.name_key(name))
            .and_then(|bindings| bindings.last())
            .map(|(_, sym)| sym)
    }

    /// The global that `name` denotes in an expression.
    pub(crate) fn visible_global(&self, name: &str) -> Option<&Global<'a>> {
        match self.lookup(name) {
            Some(Sym::Global(g)) => Some(&self.globals[*g]),
            _ => None,
        }
    }

    /// What the innermost scope itself binds `name` to.
    fn bound_here(&self, name: &str) -> Option<&Sym> {
        let (depth, sym) = self.names.get(&self.name_key(name))?.last()?;
        (*depth == self.scopes.len() - 1).then_some(sym)
    }

    fn bind(&mut self, name: &'a str, sym: Sym) {
        self.bind_at(self.scopes.len() - 1, name, sym);
    }

    fn bind_at(&mut self, depth: usize, name: &'a str, sym: Sym) {
        let bindings = self.names.entry(self.name_key(name)).or_default();
        match bindings.binary_search_by_key(&depth, |&(depth, _)| depth) {
            Ok(i) => bindings[i].1 = sym,
            Err(i) => {
                bindings.insert(i, (depth, sym));
                self.scopes[depth].names.push(name);
            }
        }
    }

    pub(crate) fn type_ref(&mut self, ty: Ty<'a>) -> &'a Ty<'a> {
        self.type_nodes.node(ty)
    }

    pub(crate) fn ptr_type(&mut self, ty: Ty<'a>) -> Ty<'a> {
        Ty::Ptr(self.type_ref(ty))
    }

    /// An expression node, in the arena.
    pub(crate) fn node(&self, e: Expr<'a>) -> &'a Expr<'a> {
        self.nodes.alloc(e)
    }

    pub(crate) fn stmt_node(&self, s: Stmt<'a>) -> &'a Stmt<'a> {
        self.nodes.alloc(s)
    }

    pub(crate) fn member_node(&self, m: MemberExpr<'a>) -> &'a MemberExpr<'a> {
        self.nodes.alloc(m)
    }

    pub(crate) fn stmt_expr_node(&self, s: StmtExpr<'a>) -> &'a StmtExpr<'a> {
        self.nodes.alloc(s)
    }

    pub(crate) fn switch_node(&self, s: SwitchStmt<'a>) -> &'a SwitchStmt<'a> {
        self.nodes.alloc(s)
    }

    pub(crate) fn init_node(&self, init: Init<'a>) -> &'a Init<'a> {
        self.nodes.alloc(init)
    }

    pub(crate) fn expr_init(&self, expr: Expr<'a>) -> Init<'a> {
        Init {
            items: self.slice(&[InitItem::Expr {
                offset: 0,
                expr: self.node(expr),
                bits: None,
            }]),
        }
    }

    /// A copy of `items` (parts of the tree), with the nodes.
    pub(crate) fn slice<T: Copy>(&self, items: &[T]) -> &'a [T] {
        self.nodes.alloc_slice_copy(items)
    }

    pub(crate) fn array_type(&self, elem: Ty<'a>, len: Option<u64>) -> Ty<'a> {
        Ty::Array(self.arena.alloc(ArrayTy {
            elem,
            len,
            vla: None,
        }))
    }

    pub(crate) fn sugar_ref(&self, sugar: Sugar<'a>) -> &'a Sugar<'a> {
        match sugar {
            Sugar::Plain => &PLAIN_SUGAR,
            other => self.arena.alloc(other),
        }
    }

    /// `Plain` when nothing is known, else `wrap` of `sugar`.
    pub(crate) fn wrap_sugar(
        &self,
        sugar: Sugar<'a>,
        wrap: fn(&'a Sugar<'a>) -> Sugar<'a>,
    ) -> Sugar<'a> {
        sugar.wrap(wrap, self.arena)
    }

    pub(crate) fn types(&self) -> Types<'_> {
        Types::new(&self.structs, self.c_layout).with_max_atomic(self.max_atomic)
    }

    pub(crate) fn size_of(&self, ty: &Ty<'a>) -> u64 {
        self.types().size(ty)
    }

    /// Check completed dimensions before layout or initializer offsets use them.
    pub(crate) fn checked_array_size(&self, elem: &Ty<'a>, len: u64, loc: Loc) -> R<u64> {
        let overflow = if self.c_layout.pointer_bytes() == 4 {
            "non-native array storage exceeds wasm32 bounds"
        } else {
            "type size overflow"
        };
        let size = self
            .types()
            .checked_size(elem)
            .and_then(|size| size.checked_mul(len).ok_or(overflow))
            .map_err(|_| Error::new(loc, overflow))?;
        if self.c_layout.pointer_bytes() == 4 && size > u32::MAX as u64 {
            return Err(Error::new(
                loc,
                "non-native array storage exceeds wasm32 bounds",
            ));
        }
        Ok(size)
    }

    pub(crate) fn align_of(&self, ty: &Ty<'a>) -> u64 {
        self.types().align(ty)
    }

    pub(crate) fn type_alignment(&self, ty: &Ty<'a>, sugar: &Sugar<'a>) -> u64 {
        sugar
            .alignment(&self.typedefs)
            .unwrap_or_else(|| self.align_of(ty))
    }

    fn object_alignment(&self, ty: &Ty<'a>, sugar: &Sugar<'a>, attrs: &Attrs, loc: Loc) -> R<u64> {
        let natural = self.type_alignment(ty, sugar);
        if let Some(a) = attrs.alignas
            && a != 0
            && a < natural
        {
            return Err(Error::new(
                loc,
                "`_Alignas` cannot weaken natural alignment",
            ));
        }
        Ok(natural.max(attrs.alignment().unwrap_or(1)))
    }

    pub(crate) fn expr_alignment(&self, e: &Expr<'a>) -> u64 {
        match &e.kind {
            ExprKind::Local(id) | ExprKind::CompoundLit(id, _) => {
                self.fs.as_ref().unwrap().locals[*id].align
            }
            ExprKind::Global(g) => self.globals[*g].align,
            ExprKind::Member(m) => m.align,
            _ => self.type_alignment(&e.ty, &e.sugar),
        }
    }

    pub(crate) fn is_typedef(&self, name: &str) -> bool {
        matches!(self.lookup(name), Some(Sym::Typedef(_)))
    }

    /// Whether the next token starts a type name or declaration.
    pub(crate) fn is_typename(&self) -> bool {
        self.names_type(self.peek())
    }

    fn names_type(&self, tok: Tok<'a>) -> bool {
        match tok {
            Tok::Ident(s) => {
                is_type_keyword(s)
                    || self.is_typedef(s)
                    // Recognize the unsupported builtin only when no header
                    // typedef or ordinary identifier supplies this spelling.
                    || (s == "_Float32" && self.lookup(s).is_none())
            }
            _ => false,
        }
    }

    /// The value of an identifier in an expression.
    pub(crate) fn lookup_value(&mut self, name: &str, loc: Loc) -> R<Expr<'a>> {
        match self.lookup(name).cloned() {
            Some(Sym::Local(id)) => {
                let state = self.fs.as_mut().unwrap();
                if let Some(objects) = &mut state.unused_objects {
                    objects.reference(id);
                }
                let local = &state.locals[id];
                Ok(Expr {
                    kind: ExprKind::Local(id),
                    sugar: local.sugar,
                    ty: local.ty,
                    loc,
                })
            }
            Some(Sym::Global(g)) => {
                let global = &self.globals[g];
                if let Some(objects) = &mut self.unused_globals
                    && (global.ty.func().is_none()
                        || self
                            .fs
                            .as_ref()
                            .is_none_or(|state| state.name != global.name))
                {
                    objects.reference(g);
                }
                Ok(Expr {
                    kind: ExprKind::Global(g),
                    sugar: global.sugar,
                    ty: global.ty,
                    loc,
                })
            }
            Some(Sym::StackPointer) => Ok(Expr {
                kind: ExprKind::Builtin(Builtin::StackPointer, &[]),
                sugar: Sugar::Plain,
                ty: ULONG,
                loc,
            }),
            Some(Sym::Enum(v, kind, id)) => Ok(Expr {
                kind: ExprKind::Int(v),
                sugar: id
                    .filter(|_| {
                        self.language.warn_enum_conversion
                            || self.language.warn_enum_compare
                            || self.language.warn_enum_compare_conditional
                    })
                    .map_or(Sugar::Plain, Sugar::Enumerator),
                ty: Ty::Int(kind),
                loc,
            }),
            Some(Sym::Typedef(_)) => Err(Error::new(loc, format!("`{name}` is a type"))),
            None => Err(Error::new(loc, format!("`{name}` is not declared"))),
        }
    }

    pub(crate) fn mark_in_memory(&mut self, id: LocalId) {
        self.fs.as_mut().unwrap().locals[id].in_memory = true;
    }

    pub(crate) fn new_local(
        &mut self,
        name: &'a str,
        ty: Ty<'a>,
        sugar: Sugar<'a>,
        volatile: bool,
    ) -> LocalId {
        let in_memory = volatile || sugar.is_volatile(&self.typedefs) || !ty.fits_value();
        let align = self.type_alignment(&ty, &sugar);
        let fs = self.fs.as_mut().unwrap();
        fs.locals.push(Local {
            asm_register: None,
            nonstring: false,
            zero_init: false,
            name,
            ty,
            sugar,
            align,
            scope: fs.scope,
            in_memory,
            compound_literal: false,
            cleanup: None,
        });
        let id = fs.locals.len() - 1;
        self.bind(name, Sym::Local(id));
        id
    }

    /// A made-up global name, unique in this file.
    pub(crate) fn unique_name(&mut self, base: &str) -> &'a str {
        self.unique += 1;
        self.text.intern(&format!("{base}.{}", self.unique))
    }

    /// Adds an unnamed object with static storage, like a file-scope
    /// compound literal.
    pub(crate) fn add_static(
        &mut self,
        name: &'a str,
        ty: Ty<'a>,
        init: Init<'a>,
        is_const: bool,
    ) -> usize {
        self.globals.push(Global {
            align: self.align_of(&ty),
            internal: true,
            defined: true,
            compound_literal: true,
            init: Some(init),
            is_const,
            ..Global::new(name, ty)
        });
        self.globals.len() - 1
    }

    pub(crate) fn add_string(&mut self, bytes: Vec<u8>, unit: u8) -> usize {
        let ids = &mut self.literal_ids[unit.trailing_zeros() as usize];
        if let Some(&i) = ids.get(bytes.as_slice()) {
            return i;
        }
        let bytes = self.text.bytes(&bytes);
        let i = self.strings.len();
        ids.insert(bytes, i);
        self.strings.push(StrLit { bytes, unit });
        i
    }

    // ---- translation unit ----

    pub fn translation_unit(&mut self) -> R<()> {
        let parsed = self.declarations();
        self.freeze_body_arena();
        // A lexical error anywhere comes first, as if the whole input had
        // been lexed before parsing.
        if parsed.is_err() && !self.lexed_all {
            loop {
                match self.lexer.token(&mut self.text) {
                    Ok(t) if t.tok == Tok::Eof => break,
                    Ok(_) => {}
                    Err(e) => {
                        self.lex_error = Some(e);
                        break;
                    }
                }
            }
        }
        self.toks = Vec::new();
        if let Some(e) = self.lex_error.take() {
            return Err(e);
        }
        parsed?;
        for &(g, loc) in &self.incomplete_objects {
            let global = &self.globals[g];
            if self.incomplete(&global.ty) {
                let message = format!("`{}` has an incomplete type", global.name);
                return Err(Error::new(loc, message));
            }
        }
        // Until now `internal` records explicit static linkage only. C99
        // inline-only emission depends on all file-scope declarations in this
        // unit, including declarations that follow the definition.
        for f in &self.funcs {
            if self.globals[f.global].gnu_inline_only {
                let global = &self.globals[f.global];
                if global.internal
                    || global.weak.is_some()
                    || global.visibility.is_some_and(Visibility::hidden)
                    || global.used
                    || global.retain.is_some()
                    || global.lifecycle.is_some()
                {
                    return Err(Error::new(
                        f.loc,
                        "GNU extern-inline bodies with binding or retention attributes are not supported",
                    ));
                }
                self.globals[f.global].internal = true;
            } else if !self.external_def.contains(&f.global) {
                self.globals[f.global].internal = true;
            }
        }
        self.resolve_aliases()?;
        if let Some(objects) = self.unused_globals.take() {
            objects.global_warnings(self.language.unused, &self.globals, &mut self.warnings);
        }
        if let Some(typedefs) = self.unused_typedefs.take() {
            typedefs.emit(&self.typedefs, &mut self.warnings);
        }
        Ok(())
    }

    fn declarations(&mut self) -> R<()> {
        while self.peek() != Tok::Eof {
            if self.is("asm") || self.is("__asm") || self.is("__asm__") {
                self.asm_declaration()?;
            } else if !self.eat(";") {
                // File-scope declarations initialize no locals.
                self.declaration(true, &mut Vec::new())?;
            }
            self.release_tokens();
        }
        Ok(())
    }

    /// A declaration, at file scope or in a block. Adds the statements
    /// initializing the locals it declares to `out`.
    pub(crate) fn declaration(&mut self, file_scope: bool, out: &mut Vec<Stmt<'a>>) -> R<()> {
        if self.static_assert()? {
            return Ok(());
        }
        let spec = self.decl_spec()?;
        if file_scope && spec.register_storage && self.target != Target::X86_64LinuxGnu {
            return Err(Error::new(
                self.loc(),
                "global register variables require x86-64 Linux",
            ));
        }
        if spec.infer && spec.storage == Storage::Typedef {
            return Err(Error::new(
                self.loc(),
                "`__auto_type` cannot declare a typedef",
            ));
        }
        if !spec.infer && self.eat(";") {
            if spec.attrs.nonstring {
                return Err(Error::new(
                    self.loc(),
                    "nonstring requires a character array or pointer declaration",
                ));
            }
            spec.attrs.no_symbol_attrs()?;
            return Ok(());
        }
        // A block-scope `static` or `extern` declares a global, whose
        // initializer must outlive the function's body arena.
        let nodes = self.nodes;
        if !file_scope && matches!(spec.storage, Storage::Static | Storage::Extern) {
            self.nodes = self.arena;
        }
        let declared = self.declarators(file_scope, &spec, out);
        self.nodes = nodes;
        declared
    }

    /// A buffer for the statements of a block, from those recycled.
    /// Parses a construct inside another one. The parser and the passes over
    /// its tree recurse, so the total weight is limited.
    #[inline(always)]
    pub(crate) fn nested<T>(&mut self, weight: u32, parse: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
        self.nesting += weight;
        if self.nesting > MAX_NESTING {
            return Err(Error::new(self.loc(), "constructs are nested too deeply"));
        }
        let result = parse(self);
        self.nesting -= weight;
        result
    }

    fn stmt_buf(&mut self) -> Vec<Stmt<'a>> {
        self.stmt_bufs.pop().unwrap_or_default()
    }

    /// The statements in `buf`, with the nodes; recycles `buf`.
    fn finish_stmts(&mut self, mut buf: Vec<Stmt<'a>>) -> &'a [Stmt<'a>] {
        let stmts = self.slice(&buf);
        buf.clear();
        self.stmt_bufs.push(buf);
        stmts
    }

    /// The declarators of a declaration with specifiers `spec`, through
    /// the `;`.
    fn declarators(
        &mut self,
        file_scope: bool,
        spec: &DeclSpec<'a>,
        out: &mut Vec<Stmt<'a>>,
    ) -> R<()> {
        loop {
            let loc = self.loc();
            self.last_parameters = None;
            let bound_start = self.vm_bound_mark();
            let mut d = if spec.infer {
                let name = self.ident()?;
                Declarator {
                    name: Some((name, loc)),
                    ty: spec.ty,
                    sugar: spec.sugar,
                    is_const: false,
                    is_volatile: false,
                    attrs: Attrs::default(),
                }
            } else {
                let outer = self.vla_allowed;
                self.vla_allowed =
                    !file_scope && matches!(spec.storage, Storage::None | Storage::Typedef);
                let result = self.declarator_sugar(spec.ty, spec.sugar, true);
                self.vla_allowed = outer;
                result?
            };
            // Evaluate only bounds introduced here. A VM typedef reuses its
            // captured locals, even when its source variables have changed.
            let bounds = self.take_vm_bounds(bound_start);
            out.extend(
                bounds
                    .into_iter()
                    .map(|(id, bound)| Stmt::Init(id, self.expr_init(bound), loc)),
            );
            let mut attrs = spec.attrs.clone();
            attrs.merge(d.attrs);
            let label = self.asm_label_and_attrs(&mut attrs)?;
            d.ty = self.apply_type_attrs(d.ty, &mut attrs)?;
            let Some((name, name_loc)) = d.name else {
                return Err(Error::new(loc, "declaration needs a name"));
            };
            if file_scope
                && !spec.register_storage
                && matches!(self.lookup(name), Some(Sym::StackPointer))
            {
                return Err(Error::new(
                    name_loc,
                    "stack register variable cannot be redeclared as an ordinary symbol",
                ));
            }
            if self.names.get(&self.name_key(name)).is_some_and(|b|
                matches!(b.last(), Some((depth, Sym::Local(_))) if *depth == self.scopes.len() - 1)) {
                return Err(Error::new(name_loc, "duplicate local or parameter name"));
            }
            if match self.bound_here(name) {
                Some(Sym::Enum(..)) => true,
                Some(Sym::Typedef(_)) => spec.storage != Storage::Typedef,
                // A block-scope declaration can own this name's binding.
                Some(Sym::Global(_)) => {
                    spec.storage == Storage::Typedef && !self.block_externs.contains_key(name)
                }
                _ => false,
            } {
                return Err(Error::new(
                    name_loc,
                    format!("`{name}` is already another kind of name in this scope"),
                ));
            }
            let inferred_init = if spec.infer {
                if !self.eat("=") {
                    return Err(Error::new(
                        self.loc(),
                        "`__auto_type` needs an initializer and a plain identifier",
                    ));
                }
                // Unlike ordinary declarations, the name is not in scope
                // until after its initializer has been parsed.
                let expr = self.assign()?;
                if matches!(expr.kind, ExprKind::Member(m) if m.bits.is_some()) {
                    return Err(Error::new(
                        expr.loc,
                        "`__auto_type` cannot infer from a bit-field",
                    ));
                }
                let expr = self.rvalue(expr);
                if self.incomplete(&expr.ty) {
                    return Err(Error::new(
                        expr.loc,
                        "`__auto_type` initializer has an incomplete type",
                    ));
                }
                d.ty = if matches!(spec.ty, Ty::Atomic(_)) {
                    self.atomic_type(expr.ty, name_loc)?
                } else {
                    expr.ty
                };
                // Inference drops top-level object qualifiers but retains
                // qualified pointees. Explicit qualifiers remain outermost.
                let inferred = *expr.sugar.unqualified(&self.typedefs);
                d.sugar = if spec.is_volatile {
                    Sugar::Volatile(self.sugar_ref(inferred))
                } else {
                    inferred
                };
                if spec.is_const {
                    d.sugar = Sugar::Const(self.sugar_ref(d.sugar));
                }
                Some(self.expr_init(expr))
            } else {
                None
            };
            if d.ty.variably_modified() {
                if file_scope || !matches!(spec.storage, Storage::None | Storage::Typedef) {
                    return Err(Error::new(
                        loc,
                        "variably modified types require automatic block storage in this milestone",
                    ));
                }
                let fs = self.fs.as_mut().unwrap();
                fs.has_vm = true;
                let barrier = if spec.storage != Storage::Typedef && d.ty.runtime_sized() {
                    Barrier::Vla
                } else {
                    Barrier::Vm
                };
                fs.labels.enter(fs.scope, barrier);
            }
            // The specifiers' qualifiers are on the object only if the
            // declarator adds nothing but arrays: `const char *a[2]` is an
            // array of mutable pointers.
            let mut elem = &d.ty;
            while let Ty::Array(inner) = elem {
                elem = &inner.elem;
            }
            let base = spec.infer
                || *elem == spec.ty
                || ((elem.is_arith() || elem.is_vector())
                    && (spec.ty.is_arith() || spec.ty.is_vector()));
            if let Some(what) = self.types().contents(&d.ty).unsupported
                && spec.storage != Storage::Typedef
                && (spec.storage != Storage::Extern || self.is("="))
            {
                return Err(Error::new(
                    name_loc,
                    format!("`{name}`: objects of type `{what}` are not supported"),
                ));
            }
            // Array declarators clear the pointer-only flag above, but their
            // elements can still be const pointers (including through typedefs).
            let is_const =
                d.is_const || (spec.is_const && base) || d.sugar.is_const(&self.typedefs);
            let is_volatile = d.is_volatile || (spec.is_volatile && base);
            if file_scope && spec.register_storage {
                d.attrs = attrs;
                self.stack_pointer_declaration(spec, &d, label)?;
            } else if spec.storage == Storage::Typedef {
                if attrs.nonstring {
                    return Err(Error::new(name_loc, "nonstring cannot annotate a typedef"));
                }
                attrs.no_symbol_attrs()?;
                if attrs.alignas.is_some() {
                    return Err(Error::new(name_loc, "`_Alignas` cannot apply to a typedef"));
                }
                if let Some((depth, Sym::Typedef(id))) = self
                    .names
                    .get(&self.name_key(name))
                    .and_then(|bindings| bindings.last())
                    && *depth == self.scopes.len() - 1
                    && self.typedefs[*id].ty.numeric_redeclaration_conflict(&d.ty)
                {
                    return Err(Error::new(
                        name_loc,
                        "incompatible types in typedef redeclaration",
                    ));
                }
                self.typedefs.push(TypedefDef {
                    name,
                    ty: d.ty,
                    sugar: d.sugar,
                    align: attrs.aligned,
                });
                let id = self.typedefs.len() - 1;
                if !file_scope
                    && !attrs.unused
                    && let Some(typedefs) = &mut self.unused_typedefs
                {
                    typedefs.declaration(id, name_loc);
                }
                self.bind(name, Sym::Typedef(id));
            } else if let Ty::Func(mut fty) = d.ty {
                if spec.thread_local {
                    return Err(Error::new(
                        name_loc,
                        "thread-local storage requires an object",
                    ));
                }
                if fty.form == FunctionForm::Unspecified && file_scope && self.is("{") {
                    let new = self.arena.alloc(FuncTy {
                        form: FunctionForm::OldStyleDefinition,
                        ..*fty
                    });
                    if let Some(list) = &mut self.last_parameters
                        && std::ptr::eq(list.function, fty)
                    {
                        list.function = new;
                    }
                    fty = new;
                }
                if fty.form == FunctionForm::OldStyleDefinition {
                    if !file_scope
                        || !self
                            .last_parameters
                            .as_ref()
                            .is_some_and(|list| std::ptr::eq(list.function, fty))
                    {
                        return Err(Error::new(
                            name_loc,
                            "identifier list requires a function definition",
                        ));
                    }
                    fty = self.old_style_parameters(fty)?;
                } else if file_scope && self.is_typename() {
                    return Err(Error::new(
                        name_loc,
                        "parameter declaration list requires an identifier-list definition",
                    ));
                }
                self.check_nonstring(d.ty, &attrs, name_loc)?;
                if attrs.alignas.is_some() {
                    return Err(Error::new(
                        name_loc,
                        "`_Alignas` cannot apply to a function",
                    ));
                }
                let prior = if file_scope
                    && self.is("{")
                    && (self.language.warn_missing_declarations
                        || self.language.warn_missing_prototypes)
                {
                    match self.lookup(name) {
                        Some(Sym::Global(id)) => self.globals[*id].ty.func(),
                        _ => None,
                    }
                } else {
                    None
                };
                let g = self
                    .declare_function(name, label, fty, spec, &attrs, file_scope)
                    .map_err(|message| Error::new(name_loc, message))?;
                let returned = match d.sugar.unqualified(&self.typedefs) {
                    Sugar::Func(ret) => ret.pointee(&self.typedefs),
                    _ => Sugar::Plain,
                };
                self.globals[g].library_builtin_compatible &=
                    returned.qualifier_bits(&self.typedefs) == 0;
                self.globals[g].sugar = d.sugar;
                self.symbol_attrs(g, &attrs)?;
                if let Some(objects) = &mut self.unused_globals {
                    objects.declaration(g, name_loc, attrs.unused || spec.inline);
                }
                self.function_alias(g, attrs, file_scope)?;
                if file_scope && self.is("{") {
                    if !self.globals[g].internal && !spec.inline && name != "main" {
                        let warning = if self.language.warn_missing_prototypes
                            && !prior.is_some_and(FuncTy::has_prototype)
                        {
                            Some(("prototype", "missing-prototypes"))
                        } else if self.language.warn_missing_declarations && prior.is_none() {
                            Some(("declaration", "missing-declarations"))
                        } else {
                            None
                        };
                        if let Some((declaration, option)) = warning {
                            self.warnings.push(Error::new(
                                name_loc,
                                format!("no previous {declaration} for `{name}` [-W{option}]"),
                            ));
                        }
                    }
                    if fty.microsoft_x64 {
                        return Err(Error::new(
                            name_loc,
                            "ms_abi definitions require unsupported Microsoft x64 ABI lowering",
                        ));
                    }
                    self.globals[g].gnu_inline_only = self.globals[g].gnu_inline
                        && spec.inline
                        && spec.storage == Storage::Extern;
                    self.function_body(g, fty, name_loc)?;
                    return Ok(());
                }
            } else if !file_scope && spec.storage == Storage::None {
                let asm_register = label
                    .map(|label| self.local_register_declaration(spec, name_loc, &d.ty, label))
                    .transpose()?;
                let cleanup = attrs.symbol.written().and_then(|s| s.cleanup.take());
                if let Some((_, loc)) = cleanup
                    && spec.thread_local
                {
                    return Err(Error::new(
                        loc,
                        "cleanup applies only to automatic local objects",
                    ));
                }
                if spec.thread_local {
                    return Err(Error::new(
                        name_loc,
                        "block-scope thread-local storage requires static or extern",
                    ));
                }
                if let Some(loc) = attrs.symbol.cleanup_conflict {
                    return Err(Error::new(
                        loc,
                        "multiple cleanup attributes on one declaration",
                    ));
                }
                attrs.no_symbol_attrs()?;
                if self
                    .names
                    .get(&self.name_key(name))
                    .and_then(|b| b.last())
                    .is_some_and(|(depth, _)| *depth == self.scopes.len() - 1)
                {
                    return Err(Error::new(name_loc, "redeclaration of automatic local"));
                }
                // In scope from the end of its declarator: `T *p =
                // malloc(sizeof *p)` refers to itself.
                self.check_nonstring(d.ty, &attrs, name_loc)?;
                let id = self.new_local(name, d.ty, d.sugar, is_volatile);
                self.unused_local_declaration(id, name_loc, &attrs);
                self.fs.as_mut().unwrap().locals[id].asm_register = asm_register;
                self.fs.as_mut().unwrap().locals[id].nonstring = attrs.nonstring;
                self.fs.as_mut().unwrap().locals[id].zero_init =
                    self.language.zero_auto_vars && !attrs.uninitialized;
                let align = self.object_alignment(&d.ty, &d.sugar, &attrs, name_loc)?;
                self.fs.as_mut().unwrap().locals[id].align = align;
                let mut ty = d.ty;
                let mut init = inferred_init;
                if ty.runtime_sized() && self.is("=") {
                    return Err(Error::new(
                        name_loc,
                        "variable-length arrays cannot have initializers",
                    ));
                }
                if init.is_none() && self.eat("=") {
                    let (i, complete) = self.initializer(&ty, d.sugar, false)?;
                    ty = complete;
                    init = Some(i);
                }
                let incomplete = match &ty {
                    Ty::Array(ArrayTy {
                        len: None,
                        vla: None,
                        ..
                    })
                    | Ty::Void => true,
                    Ty::Struct(id) => !self.structs[*id].complete,
                    _ => false,
                };
                if incomplete {
                    return Err(Error::new(
                        name_loc,
                        format!("`{name}` has an incomplete type"),
                    ));
                }
                let local = &mut self.fs.as_mut().unwrap().locals[id];
                local.in_memory |= !ty.fits_value();
                local.ty = ty;
                if ty.runtime_sized() && align > 16 {
                    return Err(Error::new(
                        name_loc,
                        "VLA alignment greater than 16 bytes is not supported yet",
                    ));
                }
                if let Some((g, loc)) = cleanup {
                    let Ty::Func(fty) = self.globals[g].ty else {
                        unreachable!()
                    };
                    if !fty.has_prototype()
                        || fty.variadic
                        || fty.params.len() != 1
                        || !matches!(fty.params[0], Ty::Ptr(t) if *t == Ty::Void || t.compatible(&ty))
                    {
                        return Err(Error::new(
                            loc,
                            "cleanup function must have a prototype with exactly one compatible object pointer parameter",
                        ));
                    }
                    if self.globals[g].incompatible_return {
                        return Err(Error::new(
                            loc,
                            "cleanup function has incompatible return-type redeclarations",
                        ));
                    }
                    if fty.ret != Ty::Void && self.incomplete(&fty.ret) {
                        return Err(Error::new(
                            loc,
                            "cleanup function returns an incomplete type",
                        ));
                    }
                    if nonlocal_exit(&self.globals[g]) || self.globals[g].function_attrs.noreturn {
                        return Err(Error::new(loc, "cleanup callback must return normally"));
                    }
                    let fs = self.fs.as_mut().unwrap();
                    fs.has_cleanup = true;
                    fs.labels.enter(fs.scope, Barrier::Cleanup);
                    let local = &mut fs.locals[id];
                    local.in_memory = true;
                    local.cleanup = cleanup;
                }
                out.push(match init {
                    Some(init) => Stmt::Init(id, init, loc),
                    None => Stmt::Declare(id),
                });
            } else {
                d.attrs = attrs;
                self.object_declaration(spec, d, label, is_const, file_scope, inferred_init)?;
            }
            if spec.infer && self.is(",") {
                return Err(Error::new(
                    self.loc(),
                    "`__auto_type` declares only one variable",
                ));
            }
            if !self.eat(",") {
                break;
            }
        }
        self.expect(";")?;
        Ok(())
    }

    fn static_assert(&mut self) -> R<bool> {
        if !self.eat("_Static_assert") {
            return Ok(false);
        }
        let loc = self.loc();
        self.expect("(")?;
        let value = self.const_int()?;
        if self.eat(",") {
            if !matches!(self.peek(), Tok::Str { .. }) {
                return Err(self.unexpected("a static assertion string literal"));
            }
            while matches!(self.peek(), Tok::Str { .. }) {
                self.advance();
            }
        }
        self.expect(")")?;
        self.expect(";")?;
        if value.is_zero() {
            return Err(Error::new(loc, "static assertion failed"));
        }
        Ok(true)
    }

    /// A file-scope object, a block-scope `extern`, or a `static` local.
    fn object_declaration(
        &mut self,
        spec: &DeclSpec<'a>,
        d: Declarator<'a>,
        label: Option<&'a str>,
        is_const: bool,
        file_scope: bool,
        inferred_init: Option<Init<'a>>,
    ) -> R<()> {
        let (name, name_loc) = *d.name.as_ref().unwrap();
        if d.attrs.symbol.alias.is_some() {
            return Err(Error::new(
                name_loc,
                "alias requires a file-scope function declaration",
            ));
        }
        self.check_nonstring(d.ty, &d.attrs, name_loc)?;
        let align = self.object_alignment(&d.ty, &d.sugar, &d.attrs, name_loc)?;
        let local_static = !file_scope && spec.storage == Storage::Static;
        let g = if local_static {
            if self.bound_here(name).is_some() {
                return Err(Error::new(name_loc, "redeclaration of a static local"));
            }
            let func = &self.fs.as_ref().unwrap().name;
            let symbol = self.text.intern(&format!("{func}.{name}"));
            let symbol = if self.dotted_symbols.insert(symbol) {
                symbol
            } else {
                self.unique_name(symbol)
            };
            self.globals.push(Global {
                symbol,
                sugar: d.sugar,
                align,
                internal: true,
                defined: true,
                is_const,
                thread_local: spec.thread_local,
                ..Global::new(name, d.ty)
            });
            let g = self.globals.len() - 1;
            self.bind(name, Sym::Global(g));
            let state = self.fs.as_mut().unwrap();
            state.static_locals.push((g, state.scope));
            g
        } else {
            let previous_count = self.globals.len();
            let g = self
                .global(name, label, d.ty)
                .map_err(|message| Error::new(d.name.as_ref().unwrap().1, message))?;
            let global = &mut self.globals[g];
            if g < previous_count && global.thread_local != spec.thread_local {
                return Err(Error::new(
                    name_loc,
                    "TLS and non-TLS object redeclarations conflict",
                ));
            }
            global.sugar = d.sugar;
            if g < previous_count
                && file_scope
                && match spec.storage {
                    Storage::Static => !global.internal,
                    Storage::None => global.internal,
                    _ => false,
                }
            {
                return Err(Error::new(
                    name_loc,
                    "static and non-static declarations conflict",
                ));
            }
            global.internal |= spec.storage == Storage::Static;
            global.thread_local |= spec.thread_local;
            global.is_const = is_const;
            if file_scope && spec.storage != Storage::Extern {
                // A tentative definition, unless an initializer follows.
                global.defined = true;
            }
            g
        };
        self.globals[g].nonstring |= d.attrs.nonstring;
        self.symbol_attrs(g, &d.attrs)?;
        if let Some(objects) = &mut self.unused_globals {
            objects.declaration(g, name_loc, d.attrs.unused);
        }
        self.globals[g].align = self.globals[g].align.max(align);
        if inferred_init.is_some() || self.eat("=") {
            let loc = self.loc();
            if !file_scope && !local_static {
                return Err(Error::new(
                    loc,
                    "a block-scope `extern` cannot be initialized",
                ));
            }
            if self.globals[g].init.is_some() {
                return Err(Error::new(
                    name_loc,
                    format!("`{name}` is already initialized"),
                ));
            }
            let ty = self.globals[g].ty;
            let (init, ty) = match inferred_init {
                Some(init) => (init, ty),
                None => self.initializer(&ty, d.sugar, true)?,
            };
            let init = self.static_initializer(init);
            let global = &mut self.globals[g];
            global.ty = ty;
            global.init = Some(init);
            global.defined = true;
        }
        if (local_static || (file_scope && spec.storage != Storage::Extern))
            && self.incomplete(&self.globals[g].ty)
        {
            self.incomplete_objects.push((g, name_loc));
        }
        Ok(())
    }

    /// Finds or adds the file-scope global `name`, merging this
    /// declaration's type into it (a later one may complete an array).
    fn global(
        &mut self,
        name: &str,
        label: Option<&'a str>,
        ty: Ty<'a>,
    ) -> Result<usize, &'static str> {
        let existing = match self
            .names
            .get(&self.name_key(name))
            .and_then(|bindings| bindings.first())
        {
            Some((0, Sym::StackPointer)) => {
                return Err("stack register variable cannot be redeclared as an ordinary symbol");
            }
            Some((0, Sym::Global(g))) => Some(*g),
            _ => self.block_externs.get(name).copied(),
        };
        let checked = crate::expr::checked_memory_intrinsic(name)
            .or_else(|| label.and_then(crate::expr::checked_memory_intrinsic))
            .or_else(|| {
                existing.and_then(|g| crate::expr::checked_memory_intrinsic(self.globals[g].symbol))
            });
        if let Some(id) = checked
            && !crate::expr::checked_memory_prototype(id, &ty)
        {
            return Err("invalid checked memory builtin prototype");
        }
        let library_builtin_compatible = crate::library_builtins::StandardLibraryCall::named(name)
            .is_some_and(|operation| operation.prototype(&ty));
        let g = match existing {
            Some(g) => {
                let global = &mut self.globals[g];
                global.library_builtin_compatible &= library_builtin_compatible;
                let shape = |ty: &Ty| matches!(ty, Ty::Array(_) | Ty::Struct(_) | Ty::Func(_));
                if global.ty.numeric_redeclaration_conflict(&ty)
                    || ((shape(&global.ty) || shape(&ty))
                        && std::mem::discriminant(&global.ty) != std::mem::discriminant(&ty))
                    || matches!((global.ty, ty), (Ty::Func(a), Ty::Func(b))
                        if !a.parameters_compatible(b))
                {
                    return Err("incompatible types in redeclaration");
                }
                // Ordinary unrelated return-type redeclarations keep their existing
                // permissive policy; cleanup callbacks must use one compatible ABI.
                global.incompatible_return |= matches!((global.ty, ty),
                    (Ty::Func(a), Ty::Func(b)) if !a.ret.compatible(&b.ret));
                let more_complete = match (&global.ty, &ty) {
                    (
                        Ty::Array(ArrayTy { len: None, .. }),
                        Ty::Array(ArrayTy { len: Some(_), .. }),
                    ) => true,
                    (Ty::Func(old), Ty::Func(new)) => {
                        !old.has_prototype() && new.form != FunctionForm::Unspecified
                    }
                    _ => false,
                };
                if more_complete {
                    global.ty = ty;
                }
                g
            }
            None => {
                let name = self.text.intern(name);
                self.globals.push(Global {
                    library_builtin_compatible,
                    ..Global::new(name, ty)
                });
                let g = self.globals.len() - 1;
                // A declaration in a block has linkage but must not replace
                // the typedef or enumerator that its name is at file scope.
                let file_scope = self.scopes.len() == 1;
                if !file_scope {
                    self.block_externs.insert(name, g);
                }
                if file_scope
                    || !(self.names.get(&self.name_key(name)))
                        .is_some_and(|bindings| matches!(bindings.first(), Some((0, _))))
                {
                    self.bind_at(0, name, Sym::Global(g));
                }
                g
            }
        };
        if let Some(label) = label {
            self.globals[g].symbol = label;
            self.dotted_symbols.insert(label);
        }
        // A block-scope declaration is visible in its block only.
        if self.scopes.len() > 1 {
            let name = self.text.intern(name);
            self.bind(name, Sym::Global(g));
        }
        Ok(g)
    }

    fn declare_function(
        &mut self,
        name: &str,
        label: Option<&'a str>,
        fty: &'a FuncTy<'a>,
        spec: &DeclSpec<'a>,
        attrs: &Attrs,
        file_scope: bool,
    ) -> Result<usize, &'static str> {
        let previous_count = self.globals.len();
        let g = self.global(name, label, Ty::Func(fty))?;
        if spec.storage == Storage::Static {
            if g < previous_count && !self.globals[g].internal {
                return Err("static and non-static declarations conflict");
            }
            self.globals[g].internal = true;
        }
        self.globals[g].gnu_inline |= attrs.gnu_inline;
        if file_scope
            && (!spec.inline
                || (spec.storage == Storage::Extern && !self.globals[g].gnu_inline)
                || (self.globals[g].gnu_inline && spec.storage != Storage::Extern))
        {
            self.external_def.insert(g);
        }
        let returns_twice = attrs.returns_twice
            || matches!(
                name,
                "setjmp" | "_setjmp" | "sigsetjmp" | "__sigsetjmp" | "savectx" | "vfork"
            );
        self.globals[g].returns_twice |= returns_twice;
        if !attrs.function_attrs.contract.returns.is_empty() && !matches!(fty.ret, Ty::Ptr(_)) {
            return Err("malloc/returns_nonnull attributes require a pointer return type");
        }
        let mut policies = keel_ir::FunctionAttrs::clone(&attrs.function_attrs);
        policies.align = attrs.aligned.map(|a| a as u32);
        policies.inlinehint |= spec.inline;
        policies.noreturn |= attrs.noreturn;
        self.globals[g].function_attrs.merge(policies);
        self.globals[g]
            .function_attrs
            .validate(self.globals[g].returns_twice)?;
        Ok(g)
    }

    /// Merges a declaration's `visibility` and `weak` into those of the
    /// symbol it declares.
    fn symbol_attrs(&mut self, g: usize, attrs: &Attrs) -> R<()> {
        attrs.no_cleanup()?;
        let symbol = &*attrs.symbol;
        if let Some(loc) = symbol.visibility_conflict {
            return Err(Error::new(loc, "conflicting visibility attributes"));
        }
        if let Some(loc) = attrs.function_policy
            && !matches!(self.globals[g].ty, Ty::Func(_))
        {
            return Err(Error::new(
                loc,
                "function policy attributes require a function declaration",
            ));
        }
        let global = &mut self.globals[g];
        if let Some(loc) = symbol.lifecycle {
            if !matches!(global.ty, Ty::Func(_)) {
                return Err(Error::new(
                    loc,
                    "constructor/destructor requires a function",
                ));
            }
            global.lifecycle.get_or_insert(loc);
        }
        if let Some(loc) = symbol.section_conflict {
            return Err(Error::new(loc, "conflicting section attributes"));
        }
        if let Some((section, loc)) = symbol.section {
            if global.section.is_some_and(|s| s != section) {
                return Err(Error::new(loc, "conflicting section redeclarations"));
            }
            global.section = Some(section);
        }
        global.retain = global.retain.or(symbol.retain);
        global.used |= symbol.used.is_some();
        if matches!(global.ty, Ty::Func(_)) {
            global.function_attrs.used |= symbol.used.is_some();
            global.function_attrs.retain |= symbol.retain.is_some();
            global.function_attrs.section = global.section;
        }
        if let Some((visibility, loc)) = symbol.visibility {
            if global.visibility.is_some_and(|v| v != visibility) {
                return Err(Error::new(
                    loc,
                    format!(
                        "visibility of `{}` does not match a previous declaration",
                        global.name
                    ),
                ));
            }
            global.visibility = Some(visibility);
        }
        if let Some(loc) = symbol.weak {
            global.weak.get_or_insert(loc);
        }
        Ok(())
    }

    fn save_parameter_list(
        &mut self,
        function: &'a FuncTy<'a>,
        parameters: Vec<Parameter<'a>>,
        star: bool,
    ) {
        let bindings = self
            .scopes
            .last()
            .unwrap()
            .names
            .iter()
            .map(|&name| (name, *self.lookup(name).unwrap()))
            .collect();
        let scope = self.take_scope();
        let state = self.fs.take().unwrap();
        self.last_parameters = Some(ParameterList {
            function,
            scope,
            bindings,
            state,
            parameters,
            star,
        });
    }

    fn enter_parameter_list(&mut self, list: ParameterList<'a>) -> Vec<Parameter<'a>> {
        self.fs = Some(list.state);
        self.scopes.push(Scope {
            local_labels: HashMap::default(),
            ..list.scope
        });
        for (name, sym) in list.bindings {
            self.bind(name, sym);
        }
        list.parameters
    }

    /// Restore the identifier-list scope while parsing the declaration list.
    /// Nested function declarators are free to replace the saved list.
    fn old_style_parameters(&mut self, fty: &'a FuncTy<'a>) -> R<&'a FuncTy<'a>> {
        let outer = self.fs.take();
        let list = self.last_parameters.take().unwrap();
        let params = self.enter_parameter_list(list);
        let mut declared = vec![false; params.len()];
        while !self.is("{") {
            if !self.is_typename() {
                return Err(Error::new(
                    self.loc(),
                    "identifier list requires a function definition and explicit parameter declarations",
                ));
            }
            let tags = self.structs.len();
            let enums = self.enums.len();
            let spec = self.decl_spec()?;
            if spec.implicit_int {
                return Err(Error::new(
                    self.loc(),
                    "old-style parameter needs an explicit type declaration",
                ));
            }
            if self.structs.len() != tags || self.enums.len() != enums {
                return Err(Error::new(
                    self.loc(),
                    "new tags and enumerators in old-style parameter declarations are not supported",
                ));
            }
            if spec.storage != Storage::None
                || spec.thread_local
                || spec.auto_storage
                || spec.inline
                || spec.infer
            {
                return Err(Error::new(
                    self.loc(),
                    "invalid old-style parameter storage class",
                ));
            }
            loop {
                // VM declaration-list bounds have different ordering semantics;
                // do not evaluate or capture them in this fixed-size milestone.
                let declaration_tags = self.structs.len();
                let declaration_enums = self.enums.len();
                let declaration_names: Vec<_> = self
                    .scopes
                    .last()
                    .unwrap()
                    .names
                    .iter()
                    .map(|&name| (name, *self.lookup(name).unwrap()))
                    .collect();
                let mut d = self.declarator_sugar(spec.ty, spec.sugar, true)?;
                // Nested callback prototypes own their tags and enumerators.
                // New bindings in this scope instead belong to the unsupported
                // declaration-list scope, which must not leak into the body.
                let current = self.scopes.last().unwrap();
                if current
                    .tags
                    .values()
                    .any(|id| id.is_some_and(|id| id >= declaration_tags))
                    || current.enums.values().any(|&id| id >= declaration_enums)
                    || current.names.len() != declaration_names.len()
                    || declaration_names
                        .iter()
                        .any(|(name, sym)| self.lookup(name) != Some(sym))
                {
                    return Err(Error::new(
                        self.loc(),
                        "new tags and enumerators in old-style parameter declarations are not supported",
                    ));
                }
                self.check_parameter_array(&d.ty, self.loc())?;
                let Some((name, ploc)) = d.name else {
                    return Err(Error::new(
                        self.loc(),
                        "old-style parameter declaration needs a name",
                    ));
                };
                let Some(index) = params.iter().position(|p| p.name == Some(name)) else {
                    return Err(Error::new(
                        ploc,
                        "declaration names no identifier-list parameter",
                    ));
                };
                if declared[index] {
                    return Err(Error::new(
                        ploc,
                        "duplicate old-style parameter declaration",
                    ));
                }
                let attrs = self.parameter_attrs(spec.attrs.clone(), &mut d, ploc)?;
                if d.ty.variably_modified() || !self.parameter_arrays.is_empty() {
                    return Err(Error::new(
                        ploc,
                        "VM or qualified array old-style parameters are not supported",
                    ));
                }
                let (ty, sugar) = self.adjust_parameter(d.ty, d.sugar);
                let supported =
                    matches!(ty, Ty::Int(k) if k.size() <= 8) || ty.is_real_float() || ty.is_ptr();
                if !supported || self.incomplete(&ty) {
                    return Err(Error::new(ploc, "unsupported old-style parameter type"));
                }
                if self.eat("=") {
                    return Err(Error::new(ploc, "parameter cannot have an initializer"));
                }
                self.check_nonstring(ty, &attrs, ploc)?;
                let id = params[index].id;
                self.unused_local_declaration(id, ploc, &attrs);
                let align = self.type_alignment(&ty, &sugar);
                let local = &mut self.fs.as_mut().unwrap().locals[id];
                local.nonstring = attrs.nonstring;
                local.ty = ty;
                local.sugar = sugar;
                local.align = align;
                local.in_memory = d.is_volatile || sugar.is_volatile(&self.typedefs);
                declared[index] = true;
                self.bind(name, Sym::Local(id));
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(";")?;
        }
        if let Some(index) = declared.iter().position(|d| !d) {
            return Err(Error::new(
                params[index].loc,
                "old-style parameter needs an explicit type declaration",
            ));
        }
        let locals = &self.fs.as_ref().unwrap().locals;
        let arguments = params.iter().map(|p| &locals[p.id]);
        let abi: Vec<_> = arguments.clone().map(|p| p.ty.default_promoted()).collect();
        let quals: Vec<_> = arguments
            .map(|p| self.parameter_qualifiers(p.ty, p.sugar))
            .collect();
        let fty = self.arena.alloc(FuncTy {
            params: self.arena.alloc_slice_copy(&abi),
            param_quals: self.arena.alloc_slice_copy(&quals),
            ..*fty
        });
        self.save_parameter_list(fty, params, false);
        self.fs = outer;
        Ok(fty)
    }

    fn function_body(&mut self, g: usize, fty: &'a FuncTy<'a>, loc: Loc) -> R<()> {
        if self.globals[g].func.is_some() {
            return Err(Error::new(
                loc,
                format!("`{}` is defined twice", self.globals[g].name),
            ));
        }
        let mut list = self
            .last_parameters
            .take_if(|list| std::ptr::eq(list.function, fty))
            .ok_or_else(|| {
                Error::new(loc, "function definition requires a direct parameter list")
            })?;
        if list.star {
            return Err(Error::new(
                loc,
                "VLA star bounds are only allowed in function prototypes",
            ));
        }
        let state = &mut list.state;
        state.ret = fty.ret;
        if self.language.warn_enum_conversion
            && let Sugar::Func(returned) = *self.globals[g].sugar.unqualified(&self.typedefs)
        {
            state.ret_enum = self.enum_identity(*returned);
        }
        state.name = self.globals[g].name;
        state.x86_features = self.function_x86_features(g, loc);
        let bounds = std::mem::take(&mut state.vla_bounds);
        let params = self.enter_parameter_list(list);
        let mut ids = Vec::with_capacity(params.len());
        for Parameter { name, id, loc } in params {
            let Some(name) = name else {
                return Err(Error::new(loc, "parameter needs a name"));
            };
            debug_assert_eq!(self.lookup(name), Some(&Sym::Local(id)));
            ids.push(id);
        }
        self.expect("{")?;
        if self
            .body_arena
            .as_ref()
            .is_some_and(ParserBodyArena::should_rotate)
        {
            self.freeze_body_arena();
        }
        let initial = self.funcs.is_empty() && self.pending_funcs.is_empty();
        let arena = self
            .body_arena
            .get_or_insert_with(|| ParserBodyArena::new(initial));
        // SAFETY: the parser alone allocates in `arena`, resets `self.nodes`
        // to `self.arena` before `freeze_body_arena` or drop, and `FuncDef`
        // keeps the frozen arena alive. Declarations that outlive the function
        // switch back to `self.arena` (see `declaration`).
        let (start_bytes, bump) = unsafe { arena.begin_body() };
        self.nodes = bump;
        let body = self.block_items(false).map(|body| {
            if bounds.is_empty() {
                return body;
            }
            let mut entry = Vec::with_capacity(bounds.len() + body.len());
            entry.extend(
                bounds
                    .into_iter()
                    .map(|(id, bound)| Stmt::Init(id, self.expr_init(bound), loc)),
            );
            entry.extend_from_slice(body);
            self.slice(&entry)
        });
        self.nodes = self.arena;
        let body = body?;
        let used_bytes = self
            .body_arena
            .as_mut()
            .expect("body arena active")
            .end_body(start_bytes);
        self.pop_scope();
        let fs = self.fs.take().unwrap();
        if let Some(objects) = fs.unused_objects {
            objects.local_warnings(self.language.unused, &ids, &fs.locals, &mut self.warnings);
        }
        let label_depths =
            fs.labels
                .check(body, self.language.unused.labels, &mut self.warnings)?;
        if fs.has_cleanup
            && let Some((loc, kind)) = fs.cleanup_unsupported_exit
        {
            return Err(Error::new(
                loc,
                format!("{kind} in a function containing cleanup locals is not supported yet"),
            ));
        }
        let def = PendingFunc {
            global: g,
            ty: fty,
            params: ids,
            locals: fs.locals,
            has_vm: fs.has_vm,
            has_cleanup: fs.has_cleanup,
            label_depths,
            direct_calls: if fs.has_cleanup {
                fs.direct_calls
            } else {
                Vec::new()
            },
            scopes: fs.scopes,
            static_locals: fs.static_locals,
            label_addrs: fs.label_addrs,
            x86_feature_error: fs.x86_feature_error,
            body,
            loc,
        };
        let func_index = self.funcs.len() + self.pending_funcs.len();
        self.pending_funcs.push((def, used_bytes));
        let global = &mut self.globals[g];
        global.func = Some(func_index);
        global.defined = true;
        Ok(())
    }

    fn freeze_body_arena(&mut self) {
        let Some(arena) = self.body_arena.take() else {
            debug_assert!(self.pending_funcs.is_empty());
            return;
        };
        let pending = std::mem::take(&mut self.pending_funcs);
        let frozen = arena.freeze(pending.iter().map(|&(_, bytes)| bytes));
        for ((def, _), nodes) in pending.into_iter().zip(frozen) {
            self.funcs.push(def.into_func_def(nodes));
        }
    }

    fn adjacent_string_bytes(&mut self, wide_error: Option<(Loc, &'static str)>) -> R<Vec<u8>> {
        let mut text = Vec::new();
        while let Tok::Str { bytes, prefix, .. } = self.peek() {
            if prefix.wide()
                && let Some((loc, message)) = wide_error
            {
                return Err(Error::new(loc, message));
            }
            text.extend_from_slice(bytes);
            self.advance();
        }
        Ok(text)
    }

    /// `__asm("label")` and attributes after a declarator.
    fn asm_label_and_attrs(&mut self, attrs: &mut Attrs) -> R<Option<&'a str>> {
        let mut label = None;
        loop {
            if self.is("__asm") || self.is("__asm__") || self.is("asm") {
                self.require_native_layout(self.loc(), "asm labels")?;
                self.advance();
                self.expect("(")?;
                let text = self.adjacent_string_bytes(None)?;
                self.expect(")")?;
                let text = String::from_utf8_lossy(&text).into_owned();
                // Keel adds the `_` every Darwin symbol starts with; ELF
                // names are as written.
                let name = match self.target {
                    Target::Aarch64AppleDarwin => match text.strip_prefix('_') {
                        Some(name) => name,
                        None => {
                            return Err(Error::new(
                                self.loc(),
                                format!("asm label `{text}` does not start with `_`"),
                            ));
                        }
                    },
                    Target::X86_64LinuxGnu | Target::Aarch64LinuxGnu => &text,
                    Target::Wasm32UnknownUnknown => {
                        return Err(Error::new(
                            self.loc(),
                            "unsupported target wasm32-unknown-unknown: asm labels are unavailable",
                        ));
                    }
                };
                label = Some(self.text.intern(name));
            } else if !self.attributes(attrs)? {
                return Ok(label);
            }
        }
    }

    fn attribute_items(&mut self, mut item: impl FnMut(&mut Self) -> R<()>) -> R<()> {
        loop {
            item(self)?;
            if self.eat(")") {
                return Ok(());
            }
            self.expect(",")?;
        }
    }

    fn require_no_attribute_args(&self) -> R<()> {
        if self.is("(") {
            Err(self.unexpected("an attribute without arguments"))
        } else {
            Ok(())
        }
    }

    /// `__attribute__((..))` lists. Returns whether there were any.
    pub(crate) fn attributes(&mut self, attrs: &mut Attrs) -> R<bool> {
        let mut any = false;
        while self.is("__attribute__") || self.is("__attribute") {
            any = true;
            self.advance();
            self.expect("(")?;
            self.expect("(")?;
            while !self.is(")") {
                let loc = self.loc();
                let name = match self.advance() {
                    Tok::Ident(s) => s,
                    _ => return Err(self.unexpected("an attribute")),
                };
                let name = name.trim_matches('_');
                match name {
                    // Symbol metadata needs an explicit runtime import/export
                    // contract. Never discard it through the generic ignored
                    // attribute path, including on unused Wasm definitions.
                    "import_module" | "import_name" | "export_name"
                        if self.target == Target::Wasm32UnknownUnknown =>
                    {
                        return Err(unsupported_attribute(loc, name));
                    }
                    // These change types, linkage, retention, placement or execution.
                    // Accepting their syntax without implementing the contract
                    // would silently change the program, even on a prototype
                    // or on an otherwise unused declaration.
                    "ms_abi" if self.target == Target::X86_64LinuxGnu => {
                        attrs.microsoft_x64.get_or_insert(loc);
                    }
                    "weakref" | "weak_import" | "ifunc" | "ms_abi" | "sysv_abi" | "stdcall"
                    | "fastcall" | "thiscall" | "vectorcall" | "regcall" | "pcs"
                    | "aarch64_sve_pcs" | "aarch64_vector_pcs" | "preserve_most"
                    | "preserve_all" | "cdecl" | "regparm" | "sseregparm" | "swiftcall"
                    | "swiftasync" | "preserve_none" | "riscv_vector_cc" | "ext_vector_type" => {
                        return Err(unsupported_attribute(loc, name));
                    }
                    "target" => {
                        if self.target != Target::X86_64LinuxGnu {
                            return Err(unsupported_attribute(loc, name));
                        }
                        attrs.function_policy.get_or_insert(loc);
                        self.expect("(")?;
                        let mut requests = Vec::new();
                        self.attribute_items(|p| {
                            if !matches!(p.peek(), Tok::Str { .. }) {
                                return Err(p.unexpected("an x86 target feature string"));
                            }
                            let source = p.asm_string()?;
                            let mut edits = Vec::new();
                            for token in source.split(',') {
                                let token = token.trim();
                                if token.is_empty() {
                                    return Err(Error::new(loc, "empty x86 target feature"));
                                }
                                let (prefix, feature) = token
                                    .strip_prefix("no-")
                                    .map_or(("+", token), |name| ("-", name));
                                if matches!(feature, "sse" | "sse2" | "x87" | "fxsr" | "mmx") {
                                    if prefix == "-" {
                                        return Err(Error::new(
                                            loc,
                                            "cannot disable mandatory x86-64 baseline features",
                                        ));
                                    }
                                    continue;
                                }
                                let feature = match feature {
                                    "bmi" => "bmi1",
                                    "sse4.1" => "sse41",
                                    "sse4.2" => "sse42",
                                    _ => feature,
                                };
                                edits.push(format!("{prefix}{feature}"));
                            }
                            if !edits.is_empty() {
                                requests.push(edits.join(","));
                            }
                            Ok(())
                        })?;
                        let requests = keel_ir::X86TargetFeatures::new(requests)
                            .map_err(|message| Error::new(loc, message))?;
                        attrs.function_attrs.target_features.append(&requests);
                    }
                    "optimize" => {
                        attrs.function_policy.get_or_insert(loc);
                        self.expect("(")?;
                        let mut options = Vec::new();
                        if self.is(")") {
                            return Err(self.unexpected("an optimization option"));
                        }
                        self.attribute_items(|p| {
                            let option = if matches!(p.peek(), Tok::Str { .. }) {
                                keel_ir::OptimizationOption::Options(p.asm_string()?)
                            } else {
                                let expr = p.conditional()?;
                                let Some(n) = crate::eval::eval_constant_with_layout(
                                    &expr, false, p.c_layout,
                                )
                                .and_then(crate::eval::Const::int) else {
                                    return Err(Error::new(
                                        loc,
                                        "optimization level must be an integer constant",
                                    ));
                                };
                                let n = u32::try_from(n).map_err(|_| {
                                    Error::new(loc, "optimization level must fit u32")
                                })?;
                                keel_ir::OptimizationOption::Level(n)
                            };
                            options.push(option);
                            Ok(())
                        })?;
                        attrs
                            .function_attrs
                            .optimize
                            .append(&keel_ir::FunctionOptimization::new(options));
                    }
                    "cold"
                    | "hot"
                    | "optnone"
                    | "flatten"
                    | "naked"
                    | "interrupt"
                    | "no_instrument_function"
                    | "no_profile_instrument_function" => {
                        self.require_no_attribute_args()?;
                        attrs.function_policy.get_or_insert(loc);
                        let a = &mut attrs.function_attrs;
                        match name {
                            "cold" => a.cold = true,
                            "hot" => a.hot = true,
                            "optnone" => a.optnone = true,
                            "flatten" => a.flatten = true,
                            "naked" => a.naked = true,
                            "interrupt" => a.interrupt = true,
                            "no_instrument_function" => a.no_instrument_function = true,
                            _ => a.no_profile_instrument_function = true,
                        }
                    }
                    "pure" | "const" | "malloc" | "returns_nonnull" => {
                        // The argument-taking malloc spelling describes a deallocator,
                        // not allocation-like alias freedom. Keep its existing advisory
                        // handling without manufacturing a noalias promise.
                        if name == "malloc" && self.eat("(") {
                            self.skip_parens()?;
                        } else {
                            self.require_no_attribute_args()?;
                            attrs.function_policy.get_or_insert(loc);
                            let contract = &mut attrs.function_attrs.contract;
                            match name {
                                "pure" | "const" => {
                                    let access = if name == "const" {
                                        keel_ir::MemoryAccess::None
                                    } else {
                                        keel_ir::MemoryAccess::Read
                                    };
                                    contract.memory =
                                        contract.memory.intersect(keel_ir::MemorySummary {
                                            argmem: access,
                                            other: access,
                                            inaccessible: access,
                                        });
                                }
                                _ => {
                                    let facts = keel_ir::PointerContract {
                                        return_noalias: name == "malloc",
                                        nonnull: name == "returns_nonnull",
                                        ..Default::default()
                                    };
                                    let promise = keel_ir::CallContract {
                                        returns: vec![(0, facts)],
                                        ..Default::default()
                                    };
                                    *contract = contract.intersect(&promise);
                                }
                            }
                        }
                    }
                    "gnu_inline" => attrs.gnu_inline = true,
                    "designated_init" => attrs.designated_init = Some(loc),
                    "transparent_union" => {
                        attrs.transparent_union.get_or_insert(loc);
                    }
                    "alias" => {
                        self.expect("(")?;
                        let name = self.asm_string()?;
                        self.expect(")")?;
                        if attrs.symbol.alias.is_some() {
                            return Err(Error::new(loc, "duplicate alias attribute"));
                        }
                        let index = self.alias_names.len();
                        self.alias_names.push(self.text.intern(&name));
                        attrs.symbol.alias = Some((index, loc));
                    }
                    "constructor" | "destructor" => {
                        if self.eat("(") {
                            let expression = self.conditional()?;
                            self.expect(")")?;
                            let priority = match crate::eval::eval_constant_with_layout(
                                &expression,
                                false,
                                self.c_layout,
                            )
                            .and_then(crate::eval::Const::int)
                            {
                                Some(n) if expression.ty.is_integer() => n,
                                _ => {
                                    return Err(Error::new(
                                        loc,
                                        "lifecycle priority requires an integer constant expression",
                                    ));
                                }
                            };
                            if priority != 65535 {
                                return Err(Error::new(
                                    loc,
                                    "only default lifecycle priority 65535 is supported",
                                ));
                            }
                        }
                        attrs.symbol.lifecycle.get_or_insert(loc);
                        if name == "constructor" {
                            attrs.function_attrs.constructor = true;
                        } else {
                            attrs.function_attrs.destructor = true;
                        }
                    }
                    "section" => {
                        self.expect("(")?;
                        if !matches!(self.peek(), Tok::Str { .. }) {
                            return Err(self.unexpected("a section string"));
                        }
                        let bytes = self.adjacent_string_bytes(Some((
                            loc,
                            "section requires a narrow string",
                        )))?;
                        self.expect(")")?;
                        let name = std::str::from_utf8(&bytes)
                            .map_err(|_| Error::new(loc, "section requires ASCII"))?;
                        let section =
                            keel_ir::SectionName::new(name).map_err(|e| Error::new(loc, e))?;
                        let symbol = &mut *attrs.symbol;
                        if symbol.section.is_some_and(|s| s.0 != section) {
                            symbol.section_conflict = Some(loc);
                        }
                        symbol.section = Some((section, loc));
                    }
                    "retain" | "unused" | "used" | "weak" | "nonstring" | "uninitialized" => {
                        self.require_no_attribute_args()?;
                        match name {
                            "retain" => {
                                attrs.symbol.retain.get_or_insert(loc);
                            }
                            "used" => {
                                attrs.symbol.used.get_or_insert(loc);
                            }
                            "weak" => {
                                attrs.symbol.weak.get_or_insert(loc);
                            }
                            "unused" => attrs.unused = true,
                            "nonstring" => attrs.nonstring = true,
                            _ => attrs.uninitialized = true,
                        }
                    }
                    "cleanup" => {
                        self.expect("(")?;
                        let callback = self.ident()?;
                        let g = match self.lookup(callback) {
                            Some(Sym::Global(g)) if matches!(self.globals[*g].ty, Ty::Func(_)) => {
                                *g
                            }
                            _ => {
                                return Err(Error::new(
                                    loc,
                                    "cleanup argument must name a declared function",
                                ));
                            }
                        };
                        self.expect(")")?;
                        let symbol = &mut *attrs.symbol;
                        if symbol.cleanup.is_some() {
                            symbol.cleanup_conflict = Some(loc);
                        }
                        symbol.cleanup = Some((g, loc));
                    }
                    "visibility" => {
                        self.expect("(")?;
                        if !matches!(self.peek(), Tok::Str { .. }) {
                            return Err(self.unexpected("a visibility string"));
                        }
                        let visibility = self.adjacent_string_bytes(None)?;
                        self.expect(")")?;
                        let visibility = match &visibility[..] {
                            b"default" => Visibility::Default,
                            b"hidden" => Visibility::Hidden,
                            b"internal" => Visibility::Internal,
                            _ => {
                                return Err(Error::new(
                                    loc,
                                    "non-default visibility is supported only as \"hidden\" or \"internal\"",
                                ));
                            }
                        };
                        attrs.symbol.set_visibility(visibility, loc);
                    }
                    "vector_size" => {
                        self.expect("(")?;
                        let n = self.const_int()?.to_i64().unwrap_or(0);
                        self.expect(")")?;
                        if !matches!(n, 8 | 16 | 32 | 64) {
                            return Err(Error::new(
                                loc,
                                "vector_size supports only 8-, 16-, 32- and 64-byte vectors",
                            ));
                        }
                        attrs.vector_size = Some((n as u64, loc));
                    }
                    "mode" => {
                        self.expect("(")?;
                        let name = self.ident()?;
                        let mode = match name.trim_matches('_') {
                            "QI" | "byte" => TypeMode::Integer(1),
                            "HI" => TypeMode::Integer(2),
                            "SI" => TypeMode::Integer(4),
                            "DI" => TypeMode::Integer(8),
                            "word" | "pointer" => TypeMode::Integer(self.c_layout.pointer_bytes()),
                            "TI" => TypeMode::Integer(16),
                            "TC" => TypeMode::ComplexBinary128,
                            _ => {
                                return Err(Error::new(
                                    loc,
                                    format!("unsupported integer mode `{name}`"),
                                ));
                            }
                        };
                        self.expect(")")?;
                        if attrs.mode.is_some_and(|(old, _)| old != mode) {
                            return Err(Error::new(loc, "conflicting mode attributes"));
                        }
                        attrs.mode = Some((mode, loc));
                    }
                    "aligned" if self.eat("(") => {
                        let n = self.alignment_constant(false)?;
                        attrs.aligned = Some(attrs.aligned.unwrap_or(1).max(n));
                        self.expect(")")?;
                    }
                    "aligned" => attrs.aligned = Some(16),
                    // Other weak spellings/contracts cannot silently become strong.
                    name if name.starts_with("weak") => {
                        return Err(unsupported_attribute(loc, name));
                    }
                    "returns_twice"
                    | "noreturn"
                    | "keel_noninterposable"
                    | "always_inline"
                    | "noinline"
                    | "nothrow" => {
                        // These diagnostics point inside the rejected argument list.
                        if self.eat("(") {
                            return Err(self.unexpected("an attribute without arguments"));
                        }
                        match name {
                            "returns_twice" => attrs.returns_twice = true,
                            "noreturn" => attrs.noreturn = true,
                            "keel_noninterposable" => attrs.function_attrs.noninterposable = true,
                            "always_inline" => attrs.function_attrs.alwaysinline = true,
                            "noinline" => attrs.function_attrs.noinline = true,
                            _ => attrs.function_attrs.nounwind = true,
                        }
                    }
                    _ => {
                        attrs.packed |= name == "packed";
                        if self.eat("(") {
                            self.skip_parens()?;
                        }
                    }
                }
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            self.expect(")")?;
        }
        Ok(any)
    }

    /// Attributes without meaning where they are written.
    fn ignored_attributes(&mut self) -> R<Attrs> {
        let mut attrs = Attrs::default();
        self.attributes(&mut attrs)?;
        if let Some(loc) = attrs
            .mode
            .map(|(_, loc)| loc)
            .or(attrs.vector_size.map(|(_, loc)| loc))
        {
            return Err(Error::new(
                loc,
                "type-changing attribute has no type subject",
            ));
        }
        attrs.no_symbol_attrs()?;
        Ok(attrs)
    }

    // ---- types ----

    fn check_nonstring(&self, ty: Ty<'a>, attrs: &Attrs, loc: Loc) -> R<()> {
        if !attrs.nonstring {
            return Ok(());
        }
        let element = match ty {
            Ty::Array(a) => Some(a.elem),
            Ty::Ptr(t) => Some(*t),
            _ => None,
        };
        if !matches!(
            element,
            Some(Ty::Int(
                IntKind::Char | IntKind::UPlainChar | IntKind::SChar | IntKind::UChar
            ))
        ) {
            return Err(Error::new(
                loc,
                "nonstring requires a character array or pointer declaration",
            ));
        }
        Ok(())
    }

    fn alignment_constant(&mut self, allow_zero: bool) -> R<u64> {
        let loc = self.loc();
        let e = self.conditional()?;
        let Some(n) = crate::eval::eval_constant_with_layout(&e, false, self.c_layout)
            .and_then(crate::eval::Const::int)
        else {
            return Err(Error::new(loc, "alignment must be an integer constant"));
        };
        if !e.ty.is_integer()
            || n < 0
            || (n == 0 && !allow_zero)
            || (n != 0 && !(n as u64).is_power_of_two())
        {
            return Err(Error::new(loc, "alignment must be a power of two"));
        }
        if n > i64::from(keel_ir::MAX_DATA_ALIGN) {
            return Err(Error::new(
                loc,
                format!(
                    "alignment above {} is not supported",
                    keel_ir::MAX_DATA_ALIGN
                ),
            ));
        }
        Ok(n as u64)
    }

    fn decl_spec(&mut self) -> R<DeclSpec<'a>> {
        const VOID: u32 = 1;
        const BOOL: u32 = 1 << 2;
        const CHAR: u32 = 1 << 4;
        const SHORT: u32 = 1 << 6;
        const INT: u32 = 1 << 8;
        const LONG: u32 = 1 << 10;
        const FLOAT: u32 = 1 << 12;
        const DOUBLE: u32 = 1 << 14;
        const OTHER: u32 = 1 << 16;
        const SIGNED: u32 = 1 << 17;
        const UNSIGNED: u32 = 1 << 18;
        const INT128: u32 = 1 << 19;
        const HALF: u32 = 1 << 20;
        const AUTO: u32 = 1 << 21;

        let loc = self.loc();
        let mut spec = DeclSpec {
            ty: Ty::Int(IntKind::Int),
            sugar: Sugar::Plain,
            infer: false,
            implicit_int: false,
            untagged_record: false,
            storage: Storage::None,
            auto_storage: false,
            register_storage: false,
            is_const: false,
            is_volatile: false,
            inline: false,
            thread_local: false,
            attrs: Attrs::default(),
        };
        let mut counter = 0u32;
        let mut other: Option<Ty<'a>> = None;
        let mut is_atomic = false;
        let mut is_restrict = false;
        let mut is_complex = false;
        while let Tok::Ident(word) = self.peek() {
            let storage = match word {
                "typedef" => Some(Storage::Typedef),
                "extern" => Some(Storage::Extern),
                "static" => Some(Storage::Static),
                "auto" | "register" => Some(Storage::None),
                _ => None,
            };
            if let Some(s) = storage {
                if (word == "register" && spec.storage != Storage::None)
                    || (spec.register_storage && s != Storage::None)
                {
                    return Err(Error::new(
                        loc,
                        "register cannot be combined with another storage class",
                    ));
                }
                self.advance();
                spec.storage = s;
                spec.auto_storage |= word == "auto";
                spec.register_storage |= word == "register";
                continue;
            }
            match word {
                "const" | "__const" => spec.is_const = true,
                "volatile" | "__volatile" | "__volatile__" => spec.is_volatile = true,
                "inline" | "__inline" | "__inline__" => spec.inline = true,
                "_Thread_local" | "__thread" => spec.thread_local = true,
                "_Noreturn" => spec.attrs.noreturn = true,
                "restrict" | "__restrict" | "__restrict__" => is_restrict = true,
                w if IGNORED_QUALIFIERS.contains(&w) => {}
                "_Atomic" if !matches!(self.peek_at(1), Tok::Punct("(")) => is_atomic = true,
                "_Complex" => is_complex = true,
                "__attribute__" | "__attribute" => {
                    self.attributes(&mut spec.attrs)?;
                    continue;
                }
                "_Alignas" => {
                    self.advance();
                    self.expect("(")?;
                    let n = if self.is_typename() {
                        let (ty, sugar) = self.type_name_sugar()?;
                        self.type_alignment(&ty, &sugar)
                    } else {
                        self.alignment_constant(true)?
                    };
                    self.expect(")")?;
                    spec.attrs.alignas = Some(spec.attrs.alignas.unwrap_or(0).max(n));
                    continue;
                }
                _ => {
                    // A type specifier. A typedef name only counts if no
                    // other type specifier came before it (`T x` vs a
                    // redeclaration `int T`).
                    let ty = match word {
                        "struct" | "union" => {
                            self.advance();
                            let ty = self.nested(BRACKET, |p| p.struct_spec(word == "union"))?;
                            spec.untagged_record = matches!(ty, Ty::Struct(id)
                                if self.structs[id].tag.is_none());
                            Some(ty)
                        }
                        "enum" => {
                            self.advance();
                            let (ty, sugar) = self.enum_spec()?;
                            spec.sugar = sugar;
                            Some(ty)
                        }
                        "_Atomic" => {
                            self.advance();
                            self.expect("(")?;
                            let (ty, sugar) = self.type_name_sugar()?;
                            spec.sugar = sugar;
                            self.expect(")")?;
                            Some(self.atomic_type(ty, loc)?)
                        }
                        "typeof" | "__typeof__" | "__typeof" => {
                            self.advance();
                            self.expect("(")?;
                            let (ty, sugar) = if self.is_typename() {
                                self.type_name_sugar()?
                            } else {
                                let e = self.expr()?;
                                (e.ty, e.sugar)
                            };
                            if ty.variably_modified() {
                                return Err(Error::new(
                                    loc,
                                    "typeof of a variably modified type is not supported yet",
                                ));
                            }
                            spec.sugar = sugar;
                            self.expect(")")?;
                            Some(ty)
                        }
                        "__builtin_va_list" => {
                            if self.target != Target::Wasm32UnknownUnknown {
                                self.require_native_layout(loc, "va_list")?;
                            }
                            self.advance();
                            Some(self.va_list())
                        }
                        "__SVFloat32_t" | "__SVFloat64_t" | "__SVBool_t"
                            if self.target == Target::Aarch64LinuxGnu =>
                        {
                            self.advance();
                            let name = match word {
                                "__SVFloat32_t" => "__SVFloat32_t",
                                "__SVFloat64_t" => "__SVFloat64_t",
                                _ => "__SVBool_t",
                            };
                            Some(Ty::Opaque(self.arena.alloc(OpaqueTy {
                                name,
                                size: 0,
                                align: 1,
                            })))
                        }
                        "__float128" => {
                            self.advance();
                            Some(BINARY128)
                        }
                        "__int128_t" => {
                            self.advance();
                            Some(Ty::Int(IntKind::Int128))
                        }
                        "__uint128_t" => {
                            self.advance();
                            Some(Ty::Int(IntKind::UInt128))
                        }
                        _ if counter == 0 && other.is_none() => {
                            if let Some(Sym::Typedef(i)) = self.lookup(word) {
                                let i = *i;
                                if let Some(typedefs) = &mut self.unused_typedefs {
                                    typedefs.reference(i);
                                }
                                self.advance();
                                spec.sugar = Sugar::Typedef(i);
                                Some(self.typedefs[i].ty)
                            } else if word == "_Float32" && self.lookup(word).is_none() {
                                // glibc's Clang path can typedef this spelling to
                                // float. GCC's builtin is a distinct type; do not
                                // accept it via implicit int or invent an alias.
                                return Err(Error::new(
                                    self.loc(),
                                    "unsupported extended floating type `_Float32`",
                                ));
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    if let Some(ty) = ty {
                        if counter != 0 || other.is_some() {
                            return Err(Error::new(loc, "two types in one declaration"));
                        }
                        other = Some(ty);
                        counter += OTHER;
                        continue;
                    }
                    let bit = match word {
                        "void" => VOID,
                        "_Bool" => BOOL,
                        "char" => CHAR,
                        "short" => SHORT,
                        "int" => INT,
                        "long" => LONG,
                        "float" => FLOAT,
                        "double" => DOUBLE,
                        "signed" | "__signed" | "__signed__" => SIGNED,
                        "unsigned" => UNSIGNED,
                        "__int128" => INT128,
                        "_Float16" => HALF,
                        "__auto_type" => AUTO,
                        _ => break,
                    };
                    if other.is_some() {
                        return Err(Error::new(loc, "two types in one declaration"));
                    }
                    if matches!(bit, SIGNED | UNSIGNED) {
                        // As in GCC and Clang, a repetition has no effect.
                        counter |= bit;
                    } else if counter & bit == 0 || (bit == LONG && counter & (2 * LONG) == 0) {
                        counter += bit;
                    } else {
                        return Err(Error::new(loc, "invalid combination of type specifiers"));
                    }
                }
            }
            self.advance();
        }
        use IntKind::*;
        spec.infer = counter == AUTO;
        spec.implicit_int = counter == 0;
        if spec.implicit_int && self.language.error_implicit_int {
            return Err(Error::new(
                loc,
                "declaration requires a type specifier [-Wimplicit-int]",
            ));
        }
        spec.ty = match counter {
            AUTO => Ty::Int(Int), // Replaced after parsing the initializer.
            OTHER => other.unwrap(),
            0 => {
                if spec.storage == Storage::None && !spec.is_const && !spec.inline {
                    return Err(self.unexpected("a type"));
                }
                if self.language.warn_implicit_int {
                    self.warnings.push(Error::new(
                        loc,
                        "declaration defaults to int [-Wimplicit-int]",
                    ));
                }
                Ty::Int(Int)
            }
            VOID => Ty::Void,
            BOOL => Ty::Int(Bool),
            CHAR => self.plain_char(),
            c if c == SIGNED + CHAR => Ty::Int(SChar),
            c if c == UNSIGNED + CHAR => Ty::Int(UChar),
            c if c == SHORT
                || c == SHORT + INT
                || c == SIGNED + SHORT
                || c == SIGNED + SHORT + INT =>
            {
                Ty::Int(Short)
            }
            c if c == UNSIGNED + SHORT || c == UNSIGNED + SHORT + INT => Ty::Int(UShort),
            INT | SIGNED => Ty::Int(Int),
            c if c == SIGNED + INT => Ty::Int(Int),
            UNSIGNED => Ty::Int(UInt),
            c if c == UNSIGNED + INT => Ty::Int(UInt),
            c if c == LONG || c == LONG + INT || c == SIGNED + LONG || c == SIGNED + LONG + INT => {
                Ty::Int(Long)
            }
            c if c == UNSIGNED + LONG || c == UNSIGNED + LONG + INT => Ty::Int(ULong),
            c if c == 2 * LONG
                || c == 2 * LONG + INT
                || c == SIGNED + 2 * LONG
                || c == SIGNED + 2 * LONG + INT =>
            {
                Ty::Int(LLong)
            }
            c if c == UNSIGNED + 2 * LONG || c == UNSIGNED + 2 * LONG + INT => Ty::Int(ULLong),
            c if c == INT128 || c == SIGNED + INT128 => Ty::Int(Int128),
            c if c == UNSIGNED + INT128 => Ty::Int(UInt128),
            FLOAT => Ty::Float,
            DOUBLE => Ty::Double,
            // On x86-64 Linux it is the x87 80-bit format, which keel does
            // not have: its values are refused rather than miscompiled.
            c if c == LONG + DOUBLE => {
                if self.target != Target::Wasm32UnknownUnknown {
                    self.require_native_layout(loc, "long double declarations")?;
                }
                match self.target {
                    Target::Aarch64AppleDarwin => Ty::LongDouble,
                    Target::X86_64LinuxGnu
                    | Target::Aarch64LinuxGnu
                    | Target::Wasm32UnknownUnknown => Ty::Opaque(&OpaqueTy {
                        name: "long double",
                        size: 16,
                        align: 16,
                    }),
                }
            }
            HALF => Ty::Half,
            _ => return Err(Error::new(loc, "invalid combination of type specifiers")),
        };
        if is_complex {
            if spec.infer {
                return Err(Error::new(
                    loc,
                    "`__auto_type` cannot be combined with `_Complex`",
                ));
            }
            if matches!(spec.ty, Ty::Float | Ty::Double) && counter != LONG + DOUBLE {
                spec.ty = Ty::Complex(self.type_ref(spec.ty));
            } else if counter == LONG + DOUBLE {
                let size = 2 * Types::new(&self.structs, self.c_layout).size(&spec.ty);
                let align = Types::new(&self.structs, self.c_layout).align(&spec.ty);
                spec.ty = Ty::Opaque(self.arena.alloc(OpaqueTy {
                    name: "_Complex long double",
                    size,
                    align,
                }));
            } else {
                return Err(Error::new(
                    loc,
                    "_Complex requires float or double components",
                ));
            }
        }
        spec.ty = self.apply_type_attrs(spec.ty, &mut spec.attrs)?;
        if is_atomic {
            spec.ty = self.atomic_type(spec.ty, loc)?;
        }
        if is_restrict {
            spec.sugar = Sugar::Restrict(self.sugar_ref(spec.sugar));
        }
        if spec.is_volatile {
            spec.sugar = Sugar::Volatile(self.sugar_ref(spec.sugar));
        }
        if spec.is_const {
            spec.sugar = Sugar::Const(self.sugar_ref(spec.sugar));
        }
        Ok(spec)
    }

    /// Type-changing attributes are consumed once, before layout and compatibility.
    /// Preserve foreign function-pointer declarations without authorizing calls.
    fn microsoft_function_type(&mut self, ty: Ty<'a>) -> Option<Ty<'a>> {
        match ty {
            Ty::Func(function) => Some(Ty::Func(self.arena.alloc(FuncTy {
                microsoft_x64: true,
                ..*function
            }))),
            Ty::Ptr(inner) => {
                let annotated = self.microsoft_function_type(*inner)?;
                Some(self.ptr_type(annotated))
            }
            Ty::Array(array) => {
                let elem = self.microsoft_function_type(array.elem)?;
                Some(Ty::Array(self.arena.alloc(ArrayTy { elem, ..*array })))
            }
            _ => None,
        }
    }

    fn apply_type_attrs(&mut self, ty: Ty<'a>, attrs: &mut Attrs) -> R<Ty<'a>> {
        let mut ty = ty;
        if let Some(loc) = attrs.designated_init.take()
            && self.language.error_designated_init
        {
            match ty {
                Ty::Struct(id) if !self.structs[id].is_union => {
                    self.structs[id].designated_init = true;
                }
                _ => return Err(Error::new(loc, "designated_init requires a struct type")),
            }
        }
        if attrs.microsoft_x64.is_some()
            && let Some(annotated) = self.microsoft_function_type(ty)
        {
            ty = annotated;
            attrs.microsoft_x64 = None;
        }
        if let Some(loc) = attrs.transparent_union.take() {
            self.require_native_layout(loc, "transparent unions")?;
            let Ty::Struct(id) = ty else {
                return Err(Error::new(loc, "transparent_union requires a union type"));
            };
            let def = &self.structs[id];
            if !def.is_union
                || !def.complete
                || def.members.is_empty()
                || def.size != 8
                || def.align != 8
                || def
                    .members
                    .iter()
                    .any(|m| !m.ty.is_ptr() || m.bits.is_some())
            {
                return Err(Error::new(
                    loc,
                    "transparent_union requires a complete naturally aligned pointer-only union",
                ));
            }
            self.structs[id].transparent_union = true;
        }
        if let Some((mode, loc)) = attrs.mode.take() {
            match mode {
                TypeMode::ComplexBinary128 => {
                    self.require_native_layout(loc, "TC mode")?;
                    if self.target != Target::X86_64LinuxGnu {
                        return Err(Error::new(
                            loc,
                            "TC mode declaration layout requires x86-64 Linux",
                        ));
                    }
                    if !matches!(ty, Ty::Complex(_))
                        && ty != COMPLEX_BINARY128
                        && !matches!(ty, Ty::Opaque(o) if o.name == "_Complex long double")
                    {
                        return Err(Error::new(
                            loc,
                            "TC mode requires a complex floating base type",
                        ));
                    }
                    ty = COMPLEX_BINARY128;
                }
                TypeMode::Integer(bytes) => {
                    let Ty::Int(kind) = ty else {
                        return Err(Error::new(
                            loc,
                            "integer mode requires an integer base type",
                        ));
                    };
                    if kind == IntKind::Bool {
                        return Err(Error::new(loc, "integer mode does not support _Bool"));
                    }
                    let signed = match bytes {
                        1 => IntKind::SChar,
                        2 => IntKind::Short,
                        4 => IntKind::Int,
                        8 if IntKind::Long.size_with_layout(self.c_layout) == 8 => IntKind::Long,
                        8 => IntKind::LLong,
                        _ => IntKind::Int128,
                    };
                    ty = Ty::Int(if kind.signed() {
                        signed
                    } else {
                        signed.to_unsigned()
                    });
                }
            }
        }
        if let Some((bytes, loc)) = attrs.vector_size.take() {
            ty = self.vector_type(ty, bytes, loc)?;
        }
        Ok(ty)
    }

    fn vector_type(&mut self, ty: Ty<'a>, bytes: u64, loc: Loc) -> R<Ty<'a>> {
        self.require_native_layout(loc, "C vector types")?;
        // Declaration-specifier attributes have already changed the base type.
        // A final declarator attribute requires a scalar subject, like Clang.
        if bytes >= 32 && self.target != keel_ir::Target::X86_64LinuxGnu {
            return Err(Error::new(loc, "wide C vectors require the x86-64 target"));
        }
        match ty {
            Ty::Int(IntKind::Bool | IntKind::Int128 | IntKind::UInt128) => {
                Err(Error::new(loc, "unsupported vector_size element type"))
            }
            t if t.is_integer() || t.is_real_float() => {
                let shape = keel_ir::VectorType::for_lane(t.ir(), bytes as u32)
                    .ok_or_else(|| Error::new(loc, "unsupported vector_size element type"))?;
                Ok(Ty::Vector(self.type_ref(t), shape))
            }
            _ => Err(Error::new(
                loc,
                "vector_size requires a supported scalar element type",
            )),
        }
    }

    pub(crate) fn vm_bound_mark(&self) -> usize {
        self.fs.as_ref().map_or(0, |fs| fs.vla_bounds.len())
    }

    pub(crate) fn take_vm_bounds(&mut self, mark: usize) -> Vec<(LocalId, Expr<'a>)> {
        self.fs
            .as_mut()
            .map_or_else(Vec::new, |fs| fs.vla_bounds.split_off(mark))
    }

    /// A type name, as in casts and `sizeof`: specifiers and an abstract
    /// declarator.
    pub(crate) fn type_name(&mut self) -> R<Ty<'a>> {
        Ok(self.type_name_sugar()?.0)
    }

    pub(crate) fn type_name_sugar(&mut self) -> R<(Ty<'a>, Sugar<'a>)> {
        self.type_name_sugar_mode(false)
    }

    pub(crate) fn type_name_sugar_mode(&mut self, runtime: bool) -> R<(Ty<'a>, Sugar<'a>)> {
        let spec = self.decl_spec()?;
        if spec.infer {
            return Err(Error::new(
                self.loc(),
                "`__auto_type` is only allowed in variable declarations",
            ));
        }
        let outer = self.vla_allowed;
        self.vla_allowed = runtime && self.fs.is_some() && !self.in_parameter_list;
        let result = self.declarator_sugar(spec.ty, spec.sugar, false);
        self.vla_allowed = outer;
        let d = result?;
        if !runtime && d.ty.variably_modified() {
            return Err(Error::new(
                self.loc(),
                "variably modified type in this type-name context is not supported yet",
            ));
        }
        spec.attrs.no_symbol_attrs()?;
        d.attrs.no_symbol_attrs()?;
        if spec.attrs.nonstring || d.attrs.nonstring {
            return Err(Error::new(
                self.loc(),
                "nonstring cannot annotate a type name",
            ));
        }
        if spec.attrs.alignment().is_some()
            || d.attrs.alignment().is_some()
            || spec.attrs.alignas.is_some()
            || d.attrs.alignas.is_some()
        {
            return Err(Error::new(
                self.loc(),
                "alignment attributes on type names are not supported",
            ));
        }
        let mut attrs = d.attrs;
        Ok((self.apply_type_attrs(d.ty, &mut attrs)?, d.sugar))
    }

    /// `_Atomic(ty)`, with native-width scalar representations.
    fn atomic_type(&mut self, ty: Ty<'a>, loc: Loc) -> R<Ty<'a>> {
        if ty.variably_modified() {
            return Err(Error::new(
                loc,
                "atomic variably modified pointers are not supported yet",
            ));
        }
        match ty {
            Ty::Atomic(_) => Ok(ty),
            ty if (ty.is_integer() || ty.is_ptr() || ty.is_real_float())
                && self
                    .types()
                    .atomic_size(&ty, self.types().align(&ty))
                    .is_some() =>
            {
                Ok(Ty::Atomic(self.type_ref(ty)))
            }
            _ => {
                let wide = ty
                    .is_integer()
                    .then(|| self.wide_atomic_error(&ty, self.types().align(&ty), loc));
                Err(wide.flatten().unwrap_or_else(|| {
                    Error::new(
                        loc,
                        "`_Atomic` requires a supported 1/2/4/8/16-byte integer, pointer, \
                         float or double",
                    )
                }))
            }
        }
    }

    /// Pointer qualifiers after a `*`. Returns (const, volatile, atomic, restrict).
    fn qualifiers(&mut self, attrs: &mut Attrs) -> R<TypeQualifiers> {
        let (mut c, mut v, mut a, mut r) = (false, false, false, false);
        loop {
            match self.peek() {
                Tok::Ident("_Atomic") => a = true,
                Tok::Ident("restrict" | "__restrict" | "__restrict__") => r = true,
                Tok::Ident(w) if w == "const" || w == "__const" => c = true,
                Tok::Ident(w) if w == "volatile" || w == "__volatile__" || w == "__volatile" => {
                    v = true
                }
                Tok::Ident(w) if IGNORED_QUALIFIERS.contains(&w) => {}
                Tok::Ident(w) if w == "__attribute__" || w == "__attribute" => {
                    self.attributes(attrs)?;
                    continue;
                }
                _ => return Ok((c, v, a, r)),
            }
            self.advance();
        }
    }

    /// A declarator applied to the specifiers' type and its sugar. Without
    /// `named`, as in a parameter or a type name, it may be abstract.
    fn declarator_sugar(&mut self, ty: Ty<'a>, sugar: Sugar<'a>, named: bool) -> R<Declarator<'a>> {
        let mut d = self.declarator_layer(ty, sugar, named, None)?;
        // Declaration attributes belong to the final named function, regardless
        // of the intervening pointer/array/function layers. Do not decide this
        // while composing those layers. Pointer objects, typedefs and parameters
        // do not acquire indirect-call contracts.
        if !matches!(d.ty, Ty::Func(_)) {
            d.attrs.returns_twice = false;
            d.attrs.function_attrs = Sparse::default();
        }
        Ok(d)
    }

    fn declarator_layer(
        &mut self,
        mut ty: Ty<'a>,
        mut sugar: Sugar<'a>,
        named: bool,
        inherited_owner: Option<&'a FuncTy<'a>>,
    ) -> R<Declarator<'a>> {
        // Only functions constructed by enclosing declarator layers supply
        // inherited ownership. A typedef's hidden function is not that layer.
        let ambiguous_base = inherited_owner.is_none()
            && !matches!(ty, Ty::Func(_))
            && Self::contract_owner(&ty).is_some();
        let (mut is_const, mut is_volatile) = (false, false);
        let mut attrs = Attrs::default();
        self.attributes(&mut attrs)?;
        // `^` is a block pointer (Apple's closures, in headers when
        // `__BLOCKS__` is defined); as a value it is just a pointer.
        while self.eat("*") || self.eat("^") {
            let loc = self.loc();
            ty = self.ptr_type(ty);
            sugar = self.wrap_sugar(sugar, Sugar::Ptr);
            let (is_atomic, is_restrict);
            (is_const, is_volatile, is_atomic, is_restrict) = self.qualifiers(&mut attrs)?;
            if is_atomic {
                ty = self.atomic_type(ty, loc)?;
            }
            if is_restrict {
                sugar = Sugar::Restrict(self.sugar_ref(sugar));
            }
            if is_volatile {
                sugar = Sugar::Volatile(self.sugar_ref(sugar));
            }
            if is_const {
                sugar = Sugar::Const(self.sugar_ref(sugar));
            }
        }
        self.attributes(&mut attrs)?;
        if ambiguous_base
            && (attrs.returns_twice
                || attrs.noreturn
                || *attrs.function_attrs != keel_ir::FunctionAttrs::default())
        {
            return Err(Error::new(
                self.loc(),
                "ambiguous function attribute ownership through a function-pointer typedef; use declaration-specifier or final named-declarator attributes",
            ));
        }
        if self.is("(") && (named || self.nested_declarator_follows()) {
            // `(*name)[3]`: the suffix after the parentheses applies first,
            // so skip the inner declarator, read the suffix, and come back.
            self.advance();
            let start = self.pos;
            self.pinned += 1;
            self.skip_parens()?;
            let (ty, sugar) = self.type_suffix(ty, sugar, &mut attrs)?;
            // The current layer's attributes retain their incoming owner.
            // A newly constructed suffix becomes the incoming owner for the
            // nested layer, which may carry separate named-function promises.
            let nested_owner = Self::named_contract_owner(&ty).or(inherited_owner);
            let owner = inherited_owner.or_else(|| Self::named_contract_owner(&ty));
            let end = self.pos;
            self.pos = start;
            let mut d = self.nested(BRACKET, |p| {
                p.declarator_layer(ty, sugar, named, nested_owner)
            })?;
            // A purely grouping layer constructs no function of its own;
            // its attributes follow the nested declarator's owner instead.
            let owner = owner.or_else(|| Self::named_contract_owner(&d.ty));
            Self::merge_declarator_attrs(&mut d.attrs, attrs, owner, &d.ty);
            self.expect(")")?;
            self.pos = end;
            self.pinned -= 1;
            return Ok(d);
        }
        let name = match self.peek() {
            Tok::Ident(s) if !is_keyword(s) => {
                let loc = self.loc();
                self.advance();
                Some((s, loc))
            }
            _ => None,
        };
        let (ty, sugar) = self.type_suffix(ty, sugar, &mut attrs)?;
        let owner = inherited_owner.or_else(|| Self::named_contract_owner(&ty));
        let named_attrs = Self::layer_attrs(attrs, owner, &ty);
        if !matches!(ty.unatomic(), Ty::Ptr(_)) {
            // Qualifiers apply to the pointer only when it is the object.
            is_const = false;
            is_volatile = false;
        }
        Ok(Declarator {
            name,
            ty,
            sugar,
            is_const,
            is_volatile,
            attrs: named_attrs,
        })
    }

    /// For the supported function-type promise `noreturn`, a declarator layer
    /// inherits the function constructed by its enclosing
    /// layer, or otherwise owns the function constructed by its own suffix (or nested
    /// declarator when this is a purely grouping layer). Parentheses apply
    /// that suffix before parsing the nested layer. Thus `* attr h(void)` owns
    /// h when returning a scalar pointer, but owns the returned function in
    /// `(* attr h(void))(void)`. Node identity (not ABI equality) distinguishes
    /// those functions through arbitrary parenthesized composition.
    fn named_contract_owner(ty: &Ty<'a>) -> Option<&'a FuncTy<'a>> {
        match *ty {
            Ty::Func(f) => Some(f),
            _ => None,
        }
    }

    fn contract_owner(ty: &Ty<'a>) -> Option<&'a FuncTy<'a>> {
        match *ty {
            Ty::Func(f) => Some(f),
            Ty::Ptr(t) | Ty::Atomic(t) => Self::contract_owner(t),
            Ty::Array(a) => Self::contract_owner(&a.elem),
            _ => None,
        }
    }

    fn merge_declarator_attrs(
        named: &mut Attrs,
        layer: Attrs,
        owner: Option<&'a FuncTy<'a>>,
        declared: &Ty<'a>,
    ) {
        named.merge(Self::layer_attrs(layer, owner, declared));
    }

    /// A layer's attributes as the declarator `declared` receives them.
    fn layer_attrs(mut layer: Attrs, owner: Option<&'a FuncTy<'a>>, declared: &Ty<'a>) -> Attrs {
        // GNU noreturn can qualify a function type, including the returned
        // function of a factory. Only that promise uses function-node identity.
        // Policies, returns_twice and nothrow are declaration attributes here:
        // keep them until the complete declarator identifies the named subject.
        // Layout attributes merge independently of either contract category.
        let is_named =
            matches!((owner, declared), (Some(owner), Ty::Func(f)) if std::ptr::eq(owner, *f));
        if !is_named {
            layer.noreturn = false;
        }
        layer
    }

    /// After `(` in a declarator that may be abstract: a nested declarator, or
    /// parameters?
    fn nested_declarator_follows(&self) -> bool {
        match self.peek_at(1) {
            Tok::Punct("*") | Tok::Punct("(") | Tok::Punct("[") | Tok::Punct("^") => true,
            Tok::Ident(s) => !is_type_keyword(s) && !self.is_typedef(s) || s == "__attribute__",
            _ => false,
        }
    }

    fn type_suffix(
        &mut self,
        ty: Ty<'a>,
        sugar: Sugar<'a>,
        attrs: &mut Attrs,
    ) -> R<(Ty<'a>, Sugar<'a>)> {
        if self.eat("(") {
            let outer = self.vla_allowed;
            self.vla_allowed = true;
            let outer_parameter = self.in_parameter_list;
            self.in_parameter_list = true;
            let result = self.params(ty);
            self.in_parameter_list = outer_parameter;
            self.vla_allowed = outer;
            return Ok((Ty::Func(result?), self.wrap_sugar(sugar, Sugar::Func)));
        }
        if self.eat("[") {
            let mut array_attrs = Attrs::default();
            let mut has_static = self.eat("static");
            let quals = self.qualifiers(&mut array_attrs)?;
            if self.eat("static") {
                if has_static {
                    return Err(Error::new(self.loc(), "duplicate static array modifier"));
                }
                has_static = true;
            }
            if (has_static || quals != (false, false, false, false)) && !self.in_parameter_list {
                return Err(Error::new(
                    self.loc(),
                    "array static and qualifiers require a parameter",
                ));
            }
            if quals.2 {
                return Err(Error::new(
                    self.loc(),
                    "atomic array parameter qualification is not supported",
                ));
            }
            array_attrs.no_symbol_attrs()?;
            array_attrs.no_type_attrs()?;
            if array_attrs.alignment().is_some() || array_attrs.alignas.is_some() {
                return Err(Error::new(
                    self.loc(),
                    "alignment attributes in array declarators are not supported",
                ));
            }
            // Attributes in an already supported array suffix are still part
            // of this declarator, not the element type or an enclosing parameter.
            attrs.merge(Attrs {
                returns_twice: array_attrs.returns_twice,
                noreturn: array_attrs.noreturn,
                function_attrs: array_attrs.function_attrs,
                ..Default::default()
            });
            let loc = self.loc();
            let mut vla = None;
            let len = if self.is("]") {
                None
            } else if self.is("*") && matches!(self.peek_at(1), Tok::Punct("]")) {
                if !self.in_parameter_list || has_static {
                    return Err(Error::new(
                        loc,
                        "VLA star bounds require a prototype parameter without static",
                    ));
                }
                self.advance();
                self.parameter_star = true;
                // A disposable capture identity lets nested star dimensions
                // participate in completeness checks, without an expression.
                let name = self.unique_name(".prototype.star");
                vla = Some(self.new_local(name, ULONG, Sugar::Plain, false));
                None
            } else {
                let e = self.assign()?;
                if !e.ty.is_integer() {
                    return Err(Error::new(loc, "array bound must have integer type"));
                }
                // General constant folding can discard comma operands. Bounds
                // must retain runtime side effects even if the result is known.
                match crate::eval::eval_constant_with_layout(&e, false, self.c_layout) {
                    Some(crate::eval::Const::Int(n)) if n.is_negative() => {
                        return Err(Error::new(loc, "array size is negative"));
                    }
                    Some(crate::eval::Const::Int(n)) => Some(
                        n.to_u64()
                            .ok_or_else(|| Error::new(loc, "array is too large"))?,
                    ),
                    _ => {
                        if !self.vla_allowed || self.fs.is_none() {
                            return Err(Error::new(
                                loc,
                                "runtime array bounds require a supported block declaration, parameter or type name",
                            ));
                        }
                        let e = self.cast(e, ULONG);
                        let name = self.unique_name(".vla.length");
                        let id = self.new_local(name, ULONG, Sugar::Plain, false);
                        self.fs.as_mut().unwrap().vla_bounds.push((id, e));
                        self.fs.as_mut().unwrap().has_vm = true;
                        vla = Some(id);
                        None
                    }
                }
            };
            if has_static && len.is_none() && vla.is_none() {
                return Err(Error::new(loc, "static array parameter requires a bound"));
            }
            if self.language.warn_vla && vla.is_some() {
                self.warnings
                    .push(Error::new(loc, "variable length array [-Wvla]"));
            }
            self.expect("]")?;
            let (elem, sugar) = self.type_suffix(ty, sugar, attrs)?;
            if !self.complete_vm_element(&elem) {
                let message = if vla.is_some() || elem.runtime_sized() {
                    "variable-length array element type must be a complete object type"
                } else {
                    "array element type must be a complete object type"
                };
                return Err(Error::new(loc, message));
            }
            // Bound each completed dimension before an enclosing dimension,
            // record layout or sizeof query can multiply through Types::size.
            if let Some(len) = len {
                self.checked_array_size(&elem, len, loc)?;
            }
            if !self
                .size_of(&elem)
                .is_multiple_of(self.type_alignment(&elem, &sugar))
            {
                return Err(Error::new(
                    self.loc(),
                    "array element size is not a multiple of its alignment",
                ));
            }
            let array = self.arena.alloc(ArrayTy { elem, len, vla });
            if has_static || quals != (false, false, false, false) {
                self.parameter_arrays.push((array, quals));
            }
            return Ok((Ty::Array(array), self.wrap_sugar(sugar, Sugar::Array)));
        }
        Ok((ty, sugar))
    }

    /// A parameter list, after the `(`.
    fn params(&mut self, ret: Ty<'a>) -> R<&'a FuncTy<'a>> {
        let mut outer = self.fs.take();
        // Bounds can refer to the enclosing function's locals, so those of
        // the list follow them until it ends.
        let locals = outer
            .as_mut()
            .map_or_else(Vec::new, |fs| std::mem::take(&mut fs.locals));
        let outer_locals = locals.len();
        let nodes = self.nodes;
        // Prototype expressions never live in an ephemeral enclosing body arena.
        self.nodes = self.arena;
        self.fs = Some(FuncState {
            locals,
            unused_objects: self.language.unused.track_locals().then(Default::default),
            labels: Default::default(),
            loops: 0,
            vla_bounds: Vec::new(),
            has_vm: false,
            has_cleanup: false,
            cleanup_unsupported_exit: None,
            direct_calls: Vec::new(),
            scopes: Vec::new(),
            scope: None,
            static_locals: Vec::new(),
            label_addrs: Vec::new(),
            label_addr_numbers: HashMap::default(),
            ret,
            ret_enum: None,
            name: "",
            switches: Vec::new(),
            x86_features: outer.as_ref().and_then(|fs| fs.x86_features),
            x86_feature_error: None,
        });
        let arrays = std::mem::take(&mut self.parameter_arrays);
        let star = std::mem::replace(&mut self.parameter_star, false);
        self.push_scope();
        let mut parameters = Vec::new();
        let result = self.params_inner(ret, &mut parameters).and_then(|fty| {
            if fty.form == FunctionForm::OldStyleDefinition
                && (outer.is_some()
                    || !(self.is("{")
                        || self.is_typename()
                        || self.is(")")
                        || self.is("__attribute__")
                        || self.is("__attribute")))
            {
                Err(Error::new(
                    self.loc(),
                    "identifier list requires a function definition",
                ))
            } else {
                Ok(fty)
            }
        });
        let result = result.map(|fty| {
            let fty = &*self.arena.alloc(fty);
            if outer.is_none() {
                self.save_parameter_list(fty, parameters, self.parameter_star);
            }
            fty
        });
        if result.is_err() || outer.is_some() {
            self.pop_scope();
        }
        if let Some(outer) = &mut outer {
            outer.locals = self.fs.take().unwrap().locals;
            outer.locals.truncate(outer_locals);
        }
        self.parameter_arrays = arrays;
        self.parameter_star = star;
        self.fs = outer;
        self.nodes = nodes;
        result
    }

    /// Remove function-local bound identities from persistent ABI types.
    fn parameter_signature(&self, ty: Ty<'a>) -> Ty<'a> {
        match ty {
            Ty::Array(a) => Ty::Array(self.arena.alloc(ArrayTy {
                elem: self.parameter_signature(a.elem),
                len: a.len,
                vla: None,
            })),
            Ty::Ptr(t) => Ty::Ptr(self.arena.alloc(self.parameter_signature(*t))),
            _ => ty,
        }
    }

    /// Canonical qualifier identity for a function parameter. Typedefs and
    /// adjusted arrays retain their pointee qualifiers; only the parameter
    /// object's own qualifiers are ignored by C function compatibility.
    pub(crate) fn parameter_qualifiers(&self, mut ty: Ty<'a>, mut sugar: Sugar<'a>) -> &'a [u8] {
        let mut quals = SmallVec::<[u8; 4]>::new();
        loop {
            match ty {
                Ty::Ptr(t) => {
                    ty = *t;
                    sugar = sugar.pointee(&self.typedefs);
                }
                Ty::Array(a) => {
                    ty = a.elem;
                    sugar = sugar.array_element(&self.typedefs, self.arena);
                }
                _ => break,
            }
            quals.push(sugar.qualifier_bits(&self.typedefs));
        }
        self.arena.alloc_slice_copy(&quals)
    }

    fn check_parameter_array(&self, ty: &Ty<'a>, loc: Loc) -> R<()> {
        if let Ty::Array(array) = ty
            && !self.complete_vm_element(&array.elem)
        {
            return Err(Error::new(
                loc,
                "parameter array element must be a complete object type",
            ));
        }
        Ok(())
    }

    fn parameter_attrs(&mut self, mut attrs: Attrs, d: &mut Declarator<'a>, loc: Loc) -> R<Attrs> {
        attrs.merge(std::mem::take(&mut d.attrs));
        self.attributes(&mut attrs)?;
        d.ty = self.apply_type_attrs(d.ty, &mut attrs)?;
        attrs.no_symbol_attrs()?;
        if attrs.alignment().is_some() || attrs.alignas.is_some() {
            return Err(Error::new(
                loc,
                "alignment attributes on parameters are not supported",
            ));
        }
        Ok(attrs)
    }

    /// Array and function parameters are passed as pointers.
    fn adjust_parameter(&mut self, ty: Ty<'a>, sugar: Sugar<'a>) -> (Ty<'a>, Sugar<'a>) {
        match ty {
            Ty::Array(array) => (
                Ty::Ptr(&array.elem),
                Sugar::Ptr(self.sugar_ref(sugar.array_element(&self.typedefs, self.arena))),
            ),
            Ty::Func(_) => (self.ptr_type(ty), self.wrap_sugar(sugar, Sugar::Ptr)),
            _ => (ty, sugar),
        }
    }

    fn params_inner(&mut self, ret: Ty<'a>, parameters: &mut Vec<Parameter<'a>>) -> R<FuncTy<'a>> {
        if ret.variably_modified() {
            return Err(Error::new(
                self.loc(),
                "variably modified function return types are not supported yet",
            ));
        }
        let mut fty = FuncTy {
            microsoft_x64: false,
            ret,
            params: &[],
            param_quals: &[],
            param_enums: &[],
            variadic: false,
            form: FunctionForm::Prototype,
        };
        let mut params = SmallVec::<[Ty<'a>; 4]>::new();
        let mut param_quals = SmallVec::<[&'a [u8]; 4]>::new();
        if self.language.error_strict_prototypes && (self.is(")") || !self.is_typename()) {
            return Err(Error::new(
                self.loc(),
                "function declaration requires a prototype [-Wstrict-prototypes]",
            ));
        }
        if self.eat(")") {
            fty.form = FunctionForm::Unspecified;
            return Ok(fty);
        }
        if self.is("void") && matches!(self.peek_at(1), Tok::Punct(")")) {
            self.advance();
            self.advance();
            return Ok(fty);
        }
        // A typedef-name starts a prototype, even if followed by a declaration
        // list. Never backtrack and reinterpret it as an identifier.
        if !self.is_typename() {
            fty.form = FunctionForm::OldStyleDefinition;
            loop {
                let loc = self.loc();
                if self.is_typename() {
                    return Err(Error::new(
                        loc,
                        "typedef-name or type in identifier-list parameters",
                    ));
                }
                let name = self.ident()?;
                if parameters.iter().any(|p| p.name == Some(name)) {
                    return Err(Error::new(loc, "duplicate parameter name"));
                }
                // The identifier list establishes order, not visibility. A
                // parameter enters scope only after its declaration's declarator.
                let fs = self.fs.as_mut().unwrap();
                let id = fs.locals.len();
                fs.locals.push(Local {
                    asm_register: None,
                    nonstring: false,
                    zero_init: false,
                    name,
                    ty: INT,
                    sugar: Sugar::Plain,
                    align: 4,
                    scope: fs.scope,
                    in_memory: false,
                    compound_literal: false,
                    cleanup: None,
                });
                parameters.push(Parameter {
                    name: Some(name),
                    id,
                    loc,
                });
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            return Ok(fty);
        }
        loop {
            if self.eat("...") {
                fty.variadic = true;
                break;
            }
            let loc = self.loc();
            if !self.is_typename() {
                return Err(Error::new(
                    loc,
                    "old-style parameter names cannot appear in a prototype parameter list",
                ));
            }
            let spec = self.decl_spec()?;
            if spec.infer {
                return Err(Error::new(loc, "`__auto_type` cannot declare a parameter"));
            }
            let mut d = self.declarator_sugar(spec.ty, spec.sugar, false)?;
            self.check_parameter_array(&d.ty, loc)?;
            let arrays = std::mem::take(&mut self.parameter_arrays);
            let mut array_quals = (false, false, false, false);
            for (array, quals) in arrays {
                if !matches!(d.ty, Ty::Array(a) if std::ptr::eq(a, array)) {
                    return Err(Error::new(
                        loc,
                        "static and qualifiers require the outermost parameter array",
                    ));
                }
                array_quals = quals;
            }
            if spec.storage != Storage::None
                || spec.thread_local
                || spec.auto_storage
                || spec.inline
            {
                return Err(Error::new(loc, "invalid parameter storage class"));
            }
            let attrs = self.parameter_attrs(spec.attrs, &mut d, loc)?;
            if d.ty == Ty::Void {
                if d.sugar.qualifier_bits(&self.typedefs) != 0 {
                    return Err(Error::new(
                        loc,
                        "void parameter must not have type qualifiers",
                    ));
                }
                if d.name.is_none() && params.is_empty() && self.eat(")") {
                    return Ok(fty);
                }
                return Err(Error::new(loc, "parameter cannot have void type"));
            }
            let (ty, mut sugar) = self.adjust_parameter(d.ty, d.sugar);
            if array_quals.0 {
                sugar = Sugar::Const(self.sugar_ref(sugar));
            }
            if array_quals.1 {
                sugar = Sugar::Volatile(self.sugar_ref(sugar));
            }
            if array_quals.3 {
                sugar = Sugar::Restrict(self.sugar_ref(sugar));
            }
            if let Some((name, _)) = d.name {
                let key = self.name_key(name);
                if self
                    .names
                    .get(&key)
                    .is_some_and(|b| b.last().unwrap().0 == self.scopes.len() - 1)
                {
                    return Err(Error::new(loc, "duplicate parameter name"));
                }
            }
            let name = d
                .name
                .map(|(n, _)| n)
                .unwrap_or_else(|| self.unique_name(".parameter"));
            self.check_nonstring(ty, &attrs, loc)?;
            let id = self.new_local(name, ty, sugar, array_quals.1);
            if let Some((_, loc)) = d.name {
                self.unused_local_declaration(id, loc, &attrs);
            }
            self.fs.as_mut().unwrap().locals[id].nonstring = attrs.nonstring;
            params.push(self.parameter_signature(ty));
            param_quals.push(self.parameter_qualifiers(ty, sugar));
            parameters.push(Parameter {
                name: d.name.map(|(n, _)| n),
                id,
                loc,
            });
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        if self.language.warn_enum_conversion {
            let locals = &self.fs.as_ref().unwrap().locals;
            fty.param_enums = self.arena.alloc_slice_fill_iter(
                parameters
                    .iter()
                    .map(|p| self.enum_identity(locals[p.id].sugar)),
            );
        }
        fty.params = self.arena.alloc_slice_copy(&params);
        fty.param_quals = self.arena.alloc_slice_copy(&param_quals);
        Ok(fty)
    }

    fn struct_spec(&mut self, is_union: bool) -> R<Ty<'a>> {
        let mut attrs = Attrs::default();
        self.attributes(&mut attrs)?;
        attrs.no_type_attrs()?;
        let loc = self.loc();
        let tag = match self.peek() {
            Tok::Ident(s) if !is_keyword(s) => {
                self.advance();
                Some(s)
            }
            _ => None,
        };
        let new_struct = |p: &mut Parser<'a>, tag: Option<&'a str>| {
            p.structs.push(StructDef {
                tag,
                is_union,
                align: 1,
                ..StructDef::default()
            });
            p.structs.len() - 1
        };
        let record_tag = |p: &Parser<'a>, tag: &str, id: Option<usize>| match id {
            None => Err(Error::new(loc, format!("`{tag}` is an enum"))),
            Some(id) if p.structs[id].is_union != is_union => {
                let kind = if is_union { "struct" } else { "union" };
                Err(Error::new(loc, format!("`{tag}` is a {kind}")))
            }
            Some(id) => Ok(id),
        };
        if !self.is("{") {
            let Some(tag) = tag else {
                return Err(Error::new(loc, "struct needs a tag or a body"));
            };
            // `struct S;` declares the tag in this scope.
            let depth = if self.is(";") { 1 } else { self.scopes.len() };
            let mut scopes = self.scopes.iter().rev().take(depth);
            if let Some(&id) = scopes.find_map(|s| s.tags.get(&tag)) {
                let id = record_tag(self, tag, id)?;
                return self.apply_type_attrs(Ty::Struct(id), &mut attrs);
            }
            let id = new_struct(self, Some(tag));
            self.scopes.last_mut().unwrap().tags.insert(tag, Some(id));
            attrs.no_symbol_attrs()?;
            attrs.no_type_attrs()?;
            return self.apply_type_attrs(Ty::Struct(id), &mut attrs);
        }
        let pack = self.lexer.pack_limit(self.toks[self.pos].pack);
        self.advance();
        let id = match &tag {
            Some(t) => match self.scopes.last().unwrap().tags.get(t) {
                Some(&id) => {
                    let id = record_tag(self, t, id)?;
                    if self.structs[id].complete {
                        return Err(Error::new(loc, format!("`{t}` is already defined")));
                    }
                    id
                }
                None => {
                    let id = new_struct(self, Some(*t));
                    self.scopes.last_mut().unwrap().tags.insert(*t, Some(id));
                    id
                }
            },
            None => new_struct(self, None),
        };
        let mut fields = Vec::new();
        while !self.eat("}") {
            if self.eat(";") {
                continue;
            }
            if self.static_assert()? {
                continue;
            }
            let floc = self.loc();
            let spec = self.decl_spec()?;
            if spec.infer {
                return Err(Error::new(
                    floc,
                    "`__auto_type` cannot declare a struct member",
                ));
            }
            if self.eat(";") {
                // An anonymous struct or union member, or only a type.
                spec.attrs.no_symbol_attrs()?;
                if spec.untagged_record {
                    self.object_alignment(&spec.ty, &spec.sugar, &spec.attrs, floc)?;
                    fields.push((
                        None,
                        spec.ty,
                        spec.sugar,
                        None,
                        spec.attrs.alignment(),
                        spec.attrs.packed,
                        false,
                    ));
                }
                continue;
            }
            loop {
                let mut member_attrs = spec.attrs.clone();
                let (name, mut ty, sugar) = if self.is(":") {
                    (None, spec.ty, spec.sugar)
                } else {
                    let outer = self.vla_allowed;
                    self.vla_allowed = false;
                    let result = self.declarator_sugar(spec.ty, spec.sugar, true);
                    self.vla_allowed = outer;
                    let d = result?;
                    member_attrs.merge(d.attrs);
                    (d.name.map(|(n, _)| n), d.ty, d.sugar)
                };
                if ty.variably_modified() {
                    return Err(Error::new(
                        floc,
                        "variably modified structure members are not supported",
                    ));
                }
                let width = if self.eat(":") {
                    let w = self.const_int()?.to_i64().unwrap_or(-1);
                    if !ty.is_integer() || !(0..=self.size_of(&ty) as i64 * 8).contains(&w) {
                        return Err(Error::new(floc, "invalid bit-field"));
                    }
                    if w == 0 && name.is_some() {
                        return Err(Error::new(floc, "a named bit-field cannot have no width"));
                    }
                    Some(w as u32)
                } else {
                    if self.incomplete(&ty) {
                        return Err(Error::new(floc, "member has an incomplete type"));
                    }
                    None
                };
                self.attributes(&mut member_attrs)?;
                ty = self.apply_type_attrs(ty, &mut member_attrs)?;
                // Clang and GCC make an enum without negative enumerators
                // unsigned. Ordinary enum objects are `int` here, but a
                // bit-field must hold every enumerator that fits its width.
                if width.is_some()
                    && ty == INT
                    && self.enum_identity(sugar).is_some_and(|id| {
                        let def = &self.enums[id];
                        !def.fixed && def.values.iter().all(|&(_, value)| value >= 0)
                    })
                {
                    ty = UINT;
                }
                if let Some(width) = width
                    && (!ty.is_integer() || u64::from(width) > self.size_of(&ty) * 8)
                {
                    return Err(Error::new(
                        floc,
                        "invalid bit-field after type-changing attribute",
                    ));
                }
                member_attrs.no_symbol_attrs()?;
                self.check_nonstring(ty, &member_attrs, floc)?;
                self.object_alignment(&ty, &sugar, &member_attrs, floc)?;
                if width.is_some() && member_attrs.alignas.is_some() {
                    return Err(Error::new(floc, "`_Alignas` cannot apply to a bit-field"));
                }
                fields.push((
                    name,
                    ty,
                    sugar,
                    width,
                    member_attrs.alignment(),
                    member_attrs.packed,
                    member_attrs.nonstring,
                ));
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(";")?;
        }
        self.attributes(&mut attrs)?;
        attrs.no_symbol_attrs()?;
        attrs.no_type_attrs()?;
        for field in &mut fields {
            field.5 |= attrs.packed;
        }
        if let [first @ .., _] = fields.as_slice()
            && !is_union
            && (first.iter()).any(|f| matches!(f.1, Ty::Array(a) if a.len.is_none()))
        {
            return Err(Error::new(
                loc,
                "a flexible array member must be the last member",
            ));
        }
        let (members, mut size, mut align) = layout_struct(
            &self.types(),
            &self.typedefs,
            is_union,
            fields,
            pack,
            self.target == Target::Aarch64LinuxGnu,
        )
        .map_err(|message| Error::new(loc, message))?;
        align = align.max(attrs.aligned.unwrap_or(1));
        size = size
            .checked_next_multiple_of(align)
            .ok_or_else(|| Error::new(loc, "record size overflow"))?;
        let mut names = Vec::with_capacity(members.len());
        self.member_names(&members, &mut names);
        names.sort_unstable_by_key(|name| name.as_ptr());
        if let Some(pair) = names.windows(2).find(|p| std::ptr::eq(p[0], p[1])) {
            return Err(Error::new(loc, format!("duplicate member `{}`", pair[0])));
        }
        let const_member = members.iter().any(|m| {
            let mut ty = &m.ty;
            while let Ty::Array(array) = ty {
                ty = &array.elem;
            }
            m.sugar.is_const(&self.typedefs)
                || matches!(ty, Ty::Struct(id) if self.structs[*id].const_member)
        });
        let contents = self.types().record_contents(is_union, &members);
        let mut by_name = HashMap::default();
        if members.len() > 32 {
            let mut position = 0;
            for (i, member) in members.iter().enumerate() {
                names.clear();
                self.member_names(std::slice::from_ref(member), &mut names);
                by_name.extend(names.iter().map(|n| (n.as_ptr().addr(), (i, position))));
                position += usize::from(member.takes_initializer());
            }
        }
        let def = &mut self.structs[id];
        if def.complete {
            return Err(Error::new(loc, "a record is defined inside itself"));
        }
        def.const_member = const_member;
        def.contents = contents;
        def.by_name = by_name;
        def.members = members;
        def.size = size;
        def.align = align;
        def.complete = true;
        self.apply_type_attrs(Ty::Struct(id), &mut attrs)
    }

    /// The names that member access finds in `members`.
    fn member_names(&self, members: &[Member<'a>], names: &mut Vec<&'a str>) {
        for member in members {
            match (member.name, member.ty) {
                (Some(name), _) => names.push(name),
                (None, Ty::Struct(id)) => self.member_names(&self.structs[id].members, names),
                _ => {}
            }
        }
    }

    /// An enum specifier: its values' type, and the enum for debug info.
    fn enum_spec(&mut self) -> R<(Ty<'a>, Sugar<'a>)> {
        let loc = self.loc();
        let mut attrs = Attrs::default();
        self.attributes(&mut attrs)?;
        let tag = if let Tok::Ident(name) = self.peek()
            && !is_keyword(name)
        {
            self.advance();
            Some(name)
        } else {
            None
        };
        self.attributes(&mut attrs)?;
        if let Some(loc) = attrs.transparent_union {
            return Err(Error::new(loc, "transparent_union requires a union type"));
        }
        // Not the colon of a `_Generic` association or an unnamed bit-field.
        let fixed = if self.is(":") && self.names_type(self.peek_at(1)) {
            self.advance();
            let ty = self.type_name()?;
            if !ty.is_integer() || self.size_of(&ty) > 8 {
                return Err(Error::new(
                    loc,
                    "enum underlying type must be an integer of at most 64 bits",
                ));
            }
            Some(ty)
        } else {
            None
        };
        if !self.eat("{") {
            if attrs.packed {
                return Err(Error::new(loc, "packed requires an enum definition"));
            }
            if let Some(tag) = tag {
                for scope in self.scopes.iter().rev() {
                    if let Some(kind) = scope.tags.get(tag) {
                        if kind.is_some() {
                            return Err(Error::new(loc, format!("`{tag}` is not an enum")));
                        }
                        if let Some(&id) = scope.enums.get(tag) {
                            let ty = self.enums[id].ty;
                            if fixed.is_some_and(|fixed| fixed != ty) {
                                return Err(Error::new(loc, "conflicting enum underlying type"));
                            }
                            return Ok((ty, Sugar::Enum(id)));
                        }
                        break;
                    }
                }
                // The frontend represents incomplete ordinary enum extensions as int.
                // Do not let a later packed definition change already emitted types.
                self.scopes.last_mut().unwrap().tags.insert(tag, None);
            }
            if fixed.is_some() {
                return Err(Error::new(
                    loc,
                    "fixed enum forward declarations are not supported",
                ));
            }
            return Ok((INT, Sugar::Plain));
        }
        let prior_incomplete = tag.is_some_and(|tag| {
            self.scopes.last().unwrap().tags.get(tag) == Some(&None)
                && !self.scopes.last().unwrap().enums.contains_key(tag)
        });
        if let Some(tag) = tag
            && self.scopes.last().unwrap().tags.contains_key(tag)
            && !prior_incomplete
        {
            return Err(Error::new(loc, "enum tag is already defined in this scope"));
        }
        let mut values = Vec::new();
        let id = self.enums.len();
        self.enums.push(EnumDef {
            tag,
            ty: INT,
            fixed: fixed.is_some(),
            values: Vec::new(),
        });
        let mut next = 0_i128;
        let mut next_kind = IntKind::Int;
        let mut minimum = 0_i128;
        let mut maximum = 0_i128;
        while !self.eat("}") {
            let name_loc = self.loc();
            let name = self.ident()?;
            if self.bound_here(name).is_some() && !self.block_externs.contains_key(name) {
                return Err(Error::new(
                    name_loc,
                    format!("enumerator `{name}` is already declared in this scope"),
                ));
            }
            self.ignored_attributes()?;
            if self.eat("=") {
                let expr = self.conditional()?;
                let value = crate::eval::eval_constant_with_layout(&expr, true, self.c_layout);
                let Some(crate::eval::Const::Int(value)) = value else {
                    return Err(Error::new(
                        expr.loc,
                        "expected an integer constant enumerator",
                    ));
                };
                if !expr.ty.is_integer() {
                    return Err(Error::new(
                        expr.loc,
                        "expected an integer constant enumerator",
                    ));
                }
                // A 128-bit value is represented in a 64-bit type of its
                // signedness; the range check below rejects wider values.
                next_kind = match expr.ty.int_kind().expect("integer enumerator was checked") {
                    IntKind::Int128 => IntKind::LLong,
                    IntKind::UInt128 => IntKind::ULLong,
                    kind => kind,
                };
                next = value.to_i128().unwrap_or(i128::MAX);
            }
            if !(i128::from(i64::MIN)..=i128::from(u64::MAX)).contains(&next) {
                return Err(Error::new(
                    loc,
                    "enumerator exceeds the supported 64-bit range",
                ));
            }
            if values.is_empty() {
                minimum = next;
                maximum = next;
            } else {
                minimum = minimum.min(next);
                maximum = maximum.max(next);
            }
            values.push((name, next as i64));
            let bits = next_kind.size_with_layout(self.c_layout) * 8;
            let fits_previous = if next_kind.signed() {
                (-(1_i128 << (bits - 1))..(1_i128 << (bits - 1))).contains(&next)
            } else {
                (0..(1_i128 << bits)).contains(&next)
            };
            let kind = if let Some(ty) = fixed {
                ty.int_kind()
            } else if i32::try_from(next).is_ok() {
                None
            } else if fits_previous {
                Some(next_kind)
            } else if i64::try_from(next).is_ok() {
                Some(if IntKind::Long.size_with_layout(self.c_layout) == 8 {
                    IntKind::Long
                } else {
                    IntKind::LLong
                })
            } else {
                Some(IntKind::ULLong)
            };
            next_kind = kind.unwrap_or(IntKind::Int);
            self.bind(name, Sym::Enum(next as i64, next_kind, Some(id)));
            next += 1;
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        self.attributes(&mut attrs)?;
        if let Some(loc) = attrs.transparent_union {
            return Err(Error::new(loc, "transparent_union requires a union type"));
        }
        attrs.no_type_attrs()?;
        attrs.no_symbol_attrs()?;
        if attrs.aligned.is_some() {
            return Err(Error::new(loc, "aligned enum types are not supported"));
        }
        let ty = if let Some(ty) = fixed {
            let (low, high) = if ty == Ty::Int(IntKind::Bool) {
                (0, 1)
            } else {
                let bits = self.size_of(&ty) * 8;
                if ty.is_signed() {
                    (-(1_i128 << (bits - 1)), (1_i128 << (bits - 1)) - 1)
                } else {
                    (0, (1_i128 << bits) - 1)
                }
            };
            if minimum < low || maximum > high {
                return Err(Error::new(
                    loc,
                    "enumerator does not fit the fixed underlying type",
                ));
            }
            ty
        } else {
            let candidates = if minimum < 0 {
                [
                    IntKind::SChar,
                    IntKind::Short,
                    IntKind::Int,
                    IntKind::Long,
                    IntKind::LLong,
                ]
            } else {
                [
                    IntKind::UChar,
                    IntKind::UShort,
                    IntKind::UInt,
                    IntKind::ULong,
                    IntKind::ULLong,
                ]
            };
            let kind = candidates
                .into_iter()
                .find(|kind| {
                    let bits = kind.size_with_layout(self.c_layout) * 8;
                    let (low, high) = if kind.signed() {
                        (-(1_i128 << (bits - 1)), (1_i128 << (bits - 1)) - 1)
                    } else {
                        (0, (1_i128 << bits) - 1)
                    };
                    (attrs.packed || bits >= 32) && minimum >= low && maximum <= high
                })
                .ok_or_else(|| Error::new(loc, "enum range needs more than 64 bits"))?;
            // Preserve the existing ordinary int representation for small enums.
            if !attrs.packed && minimum >= i128::from(i32::MIN) && maximum <= i128::from(i32::MAX) {
                INT
            } else {
                Ty::Int(kind)
            }
        };
        if prior_incomplete && ty != INT {
            return Err(Error::new(
                loc,
                "enum definition changes an incomplete enum representation",
            ));
        }
        for &(name, value) in &values {
            if fixed.is_some() || i32::try_from(value).is_err() || (minimum >= 0 && value < 0) {
                self.bind(
                    name,
                    Sym::Enum(
                        value,
                        ty.int_kind().expect("enum representation is integer"),
                        Some(id),
                    ),
                );
            }
        }
        self.enums[id] = EnumDef {
            tag,
            ty,
            fixed: fixed.is_some(),
            values,
        };
        if let Some(tag) = tag {
            let scope = self.scopes.last_mut().unwrap();
            scope.tags.insert(tag, None);
            scope.enums.insert(tag, id);
        }
        Ok((ty, Sugar::Enum(id)))
    }

    /// An integer constant expression, with its exact value and type.
    pub(crate) fn const_int(&mut self) -> R<IntConst> {
        let loc = self.loc();
        let e = self.conditional()?;
        if e.ty.is_integer()
            && let Some(crate::eval::Const::Int(value)) =
                crate::eval::eval_constant_with_layout(&e, true, self.c_layout)
        {
            return Ok(value);
        }
        Err(Error::new(loc, "expected a constant expression"))
    }

    // ---- statements ----

    /// The items of a `{}` block, after the `{`, in a new scope.
    /// The statements of a block, through the `}`.
    pub(crate) fn block_items(&mut self, has_result: bool) -> R<&'a [Stmt<'a>]> {
        while self.eat("__label__") {
            loop {
                let loc = self.loc();
                let name = self.ident()?;
                if self.scopes.last().unwrap().local_labels.contains_key(name) {
                    return Err(Error::new(loc, "duplicate local label declaration"));
                }
                let unique = self.unique_name(".local_label");
                self.scopes
                    .last_mut()
                    .unwrap()
                    .local_labels
                    .insert(name, unique);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(";")?;
        }
        let site = if has_result {
            StatementSite::StatementExpr
        } else {
            StatementSite::Block
        };
        let mut out = self.stmt_buf();
        while !self.eat("}") {
            if self.is_declaration_start() {
                self.declaration(false, &mut out)?;
            } else {
                out.push(self.statement_item(site)?);
            }
            self.release_tokens();
        }
        Ok(self.finish_stmts(out))
    }

    pub(crate) fn resolve_label(&self, name: &'a str) -> &'a str {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.local_labels.get(name).copied())
            .unwrap_or(name)
    }

    fn is_declaration_start(&self) -> bool {
        if self.is("_Static_assert") {
            return true;
        }
        if self.is_fallthrough_attribute() {
            return false;
        }
        // `T:` is a label, even if `T` is a typedef name.
        self.is_typename() && !matches!(self.peek_at(1), Tok::Punct(":"))
    }

    fn is_fallthrough_attribute(&self) -> bool {
        matches!(self.peek(), Tok::Ident("__attribute__" | "__attribute"))
            && matches!(self.peek_at(1), Tok::Punct("("))
            && matches!(self.peek_at(2), Tok::Punct("("))
            && matches!(self.peek_at(3), Tok::Ident(name) if name.trim_matches('_') == "fallthrough")
    }

    /// The body of a selection or iteration statement, which is a block
    /// (C11 6.8.4p3, 6.8.5p5).
    fn statement(&mut self) -> R<Stmt<'a>> {
        self.push_scope();
        let body = self.nested(BRACKET, |p| p.statement_item(StatementSite::Controlled))?;
        self.pop_scope();
        Ok(body)
    }

    /// Defer discarded-value checks for direct items of a statement
    /// expression until the caller separates its result.
    fn statement_item(&mut self, site: StatementSite) -> R<Stmt<'a>> {
        let loc = self.loc();
        if self.is_fallthrough_attribute() {
            if self.fs.as_ref().is_none_or(|f| f.switches.is_empty()) {
                return Err(Error::new(loc, "fallthrough statement outside a switch"));
            }
            self.advance();
            self.expect("(")?;
            self.expect("(")?;
            self.advance();
            if self.is("(") {
                return Err(Error::new(
                    loc,
                    "fallthrough requires an attribute without arguments",
                ));
            }
            if self.eat(",") && !self.is(")") {
                return Err(Error::new(
                    loc,
                    "fallthrough must be the only statement attribute",
                ));
            }
            self.expect(")")?;
            self.expect(")")?;
            if !self.eat(";") {
                return Err(Error::new(
                    loc,
                    "fallthrough must annotate a null statement",
                ));
            }
            return Ok(Stmt::Fallthrough);
        }
        if let Tok::Ident(word) = self.peek() {
            match word {
                "if" => {
                    // An `else if` chain is as deep as it is long: loop over it.
                    let mut outer = Vec::new();
                    let (mut cond, mut then, mut els);
                    let depth = self.scopes.len();
                    loop {
                        // Each `if` is a block inside the one before it, which
                        // matters only if that one declared something.
                        if self.scopes.len() == depth || !self.scopes.last().unwrap().is_empty() {
                            self.push_scope();
                        }
                        self.advance();
                        self.expect("(")?;
                        cond = self.condition()?;
                        self.expect(")")?;
                        let empty_then = self.language.warn_empty_body && self.is(";");
                        let then_loc = self.loc();
                        let body = self.statement()?;
                        then = self.stmt_node(body);
                        els = None;
                        if !self.eat("else") {
                            if empty_then {
                                self.warnings
                                    .push(Error::new(then_loc, "empty if body [-Wempty-body]"));
                            }
                            break;
                        }
                        if self.is("if") {
                            outer.push((cond, then));
                            continue;
                        }
                        if self.language.warn_empty_body && self.is(";") {
                            self.warnings
                                .push(Error::new(self.loc(), "empty else body [-Wempty-body]"));
                        }
                        let body = self.statement()?;
                        els = Some(self.stmt_node(body));
                        break;
                    }
                    while self.scopes.len() > depth {
                        self.pop_scope();
                    }
                    let mut stmt = Stmt::If(self.node(cond), then, els);
                    for (cond, then) in outer.into_iter().rev() {
                        stmt = Stmt::If(self.node(cond), then, Some(self.stmt_node(stmt)));
                    }
                    return Ok(stmt);
                }
                "while" => {
                    self.push_scope();
                    self.advance();
                    self.expect("(")?;
                    let cond = self.condition()?;
                    self.expect(")")?;
                    let body = self.loop_body()?;
                    self.pop_scope();
                    return Ok(Stmt::While(self.node(cond), self.stmt_node(body)));
                }
                "do" => {
                    self.push_scope();
                    self.advance();
                    let body = self.loop_body()?;
                    self.expect("while")?;
                    self.expect("(")?;
                    let cond = self.condition()?;
                    self.expect(")")?;
                    self.expect(";")?;
                    self.pop_scope();
                    return Ok(Stmt::DoWhile(self.stmt_node(body), self.node(cond)));
                }
                "for" => {
                    self.advance();
                    self.expect("(")?;
                    let scope = self.push_block(false);
                    let init = if self.eat(";") {
                        None
                    } else if self.is_declaration_start() {
                        {
                            let mut decls = self.stmt_buf();
                            self.declaration(false, &mut decls)?;
                            let decls = self.finish_stmts(decls);
                            Some(self.stmt_node(Stmt::Block(decls)))
                        }
                    } else {
                        let e = self.expr()?;
                        self.expect(";")?;
                        let e = self.discarded(e);
                        Some(self.stmt_node(Stmt::Expr(self.node(e))))
                    };
                    let cond = if self.is(";") {
                        None
                    } else {
                        {
                            let c = self.condition()?;
                            Some(self.node(c))
                        }
                    };
                    self.expect(";")?;
                    let step = if self.is(")") {
                        None
                    } else {
                        {
                            let e = self.expr()?;
                            let e = self.discarded(e);
                            Some(self.node(e))
                        }
                    };
                    self.expect(")")?;
                    let body = self.loop_body()?;
                    self.pop_block();
                    let for_ = Stmt::For {
                        init,
                        cond,
                        step,
                        body: self.stmt_node(body),
                    };
                    return Ok(Stmt::Scoped(scope, self.slice(&[for_])));
                }
                "switch" => {
                    self.push_scope();
                    self.advance();
                    self.expect("(")?;
                    let cond = self.expr()?;
                    let cond = self.rvalue(cond);
                    if !cond.ty.is_integer() {
                        return Err(Error::new(loc, "switch needs an integer"));
                    }
                    let cond = self.promote(cond);
                    if self.size_of(&cond.ty) > 8 {
                        return Err(Error::new(
                            loc,
                            "switch on a 128-bit integer is not supported",
                        ));
                    }
                    self.expect(")")?;
                    let fs = self.fs.as_mut().unwrap();
                    fs.switches.push(SwitchCtx {
                        region: fs.labels.current,
                        ty: cond.ty,
                        cases: Vec::new(),
                        case_ranges: Default::default(),
                        default: None,
                        labels: 0,
                    });
                    let body = self.statement()?;
                    self.pop_scope();
                    let sw = self.fs.as_mut().unwrap().switches.pop().unwrap();
                    return Ok(Stmt::Switch(self.switch_node(SwitchStmt {
                        cond: self.node(cond),
                        body: self.stmt_node(body),
                        cases: self.slice(&sw.cases),
                        default: sw.default,
                        labels: sw.labels,
                    })));
                }
                "case" | "default" => return self.labeled_statements(site),
                "break" | "continue" => {
                    self.advance();
                    self.expect(";")?;
                    let state = self.fs.as_ref().unwrap();
                    return if word == "break" && state.loops + state.switches.len() > 0 {
                        Ok(Stmt::Break(loc))
                    } else if word == "continue" && state.loops > 0 {
                        Ok(Stmt::Continue(loc))
                    } else {
                        let places = if word == "break" {
                            "loop or switch"
                        } else {
                            "loop"
                        };
                        Err(Error::new(loc, format!("`{word}` outside a {places}")))
                    };
                }
                "return" => {
                    self.advance();
                    let ret = self.fs.as_ref().unwrap().ret;
                    if self.eat(";") {
                        if ret != Ty::Void {
                            self.bad_return(
                                loc,
                                "non-void function must return a value [-Wreturn-type]",
                            )?;
                        }
                        return Ok(Stmt::Return(None, loc));
                    }
                    let e = self.expr()?;
                    self.expect(";")?;
                    if ret == Ty::Void {
                        if e.ty != Ty::Void {
                            self.bad_return(
                                loc,
                                "void function cannot return a value [-Wreturn-type]",
                            )?;
                        }
                        // `return f();` in a void function, f returning void.
                        return Ok(Stmt::Block(
                            self.slice(&[Stmt::Expr(self.node(e)), Stmt::Return(None, loc)]),
                        ));
                    }
                    self.check_enum_conversion(e, self.fs.as_ref().unwrap().ret_enum);
                    let e = self.convert_for_assign(e, &ret)?;
                    return Ok(Stmt::Return(Some(self.node(e)), loc));
                }
                "goto" => {
                    self.advance();
                    if self.eat("*") {
                        let e = self.expr()?;
                        let e = self.rvalue(e);
                        if !e.ty.is_ptr() {
                            return Err(Error::new(loc, "`goto *` needs a pointer"));
                        }
                        self.expect(";")?;
                        let fs = self.fs.as_mut().unwrap();
                        if let ExprKind::LabelAddr(index) = e.kind {
                            let name = fs.label_addrs[index - 1];
                            fs.labels.reference(name, name, loc, LabelUse::Goto);
                        } else {
                            fs.labels.computed(loc)?;
                        }
                        return Ok(Stmt::GotoIndirect(self.node(e)));
                    }
                    let loc = self.loc();
                    let label = self.ident()?;
                    self.expect(";")?;
                    return Ok(Stmt::Goto(
                        self.reference_label(label, loc, LabelUse::Goto),
                        loc,
                    ));
                }
                "asm" | "__asm" | "__asm__" => {
                    self.require_native_layout(loc, "inline assembly")?;
                    return self.asm_statement();
                }
                _ if matches!(self.peek_at(1), Tok::Punct(":")) && !is_keyword(word) => {
                    return self.labeled_statements(site);
                }
                _ => {}
            }
        }
        if self.eat("{") {
            let scope = self.push_block(false);
            let items = self.nested(BRACKET, |p| p.block_items(false))?;
            self.pop_block();
            return Ok(Stmt::Scoped(scope, items));
        }
        if self.eat(";") {
            return Ok(Stmt::Block(&[]));
        }
        let e = self.expr()?;
        self.expect(";")?;
        let e = if site == StatementSite::StatementExpr {
            self.read_atomic(e)
        } else {
            self.discarded(e)
        };
        Ok(Stmt::Expr(self.node(e)))
    }

    fn loop_body(&mut self) -> R<Stmt<'a>> {
        self.fs.as_mut().unwrap().loops += 1;
        let body = self.statement()?;
        self.fs.as_mut().unwrap().loops -= 1;
        Ok(body)
    }

    fn bad_return(&mut self, loc: Loc, message: &str) -> R<()> {
        if self.language.error_return_type {
            return Err(Error::new(loc, message));
        }
        if self.language.warn_return_type {
            self.warnings.push(Error::new(loc, message));
        }
        Ok(())
    }

    /// In a compound statement C23 allows a label before any block item.
    /// A selection or loop body still requires a statement after its labels.
    fn labeled_statements(&mut self, site: StatementSite) -> R<Stmt<'a>> {
        let mut items = self.stmt_buf();
        while let Some(label) = self.label()? {
            items.push(label);
        }
        let stmt = if self.is("}") {
            Stmt::Block(&[])
        } else if self.is_declaration_start() {
            if site == StatementSite::Controlled {
                return Err(Error::new(
                    self.loc(),
                    "a declaration after a label requires a compound statement",
                ));
            }
            let mut decls = self.stmt_buf();
            self.declaration(false, &mut decls)?;
            Stmt::Block(self.finish_stmts(decls))
        } else {
            // Only named labels can precede a statement expression's result.
            let site = if site == StatementSite::StatementExpr
                && items.iter().any(|s| matches!(s, Stmt::Case(..)))
            {
                StatementSite::Block
            } else {
                site
            };
            self.statement_item(site)?
        };
        items.push(stmt);
        Ok(Stmt::Block(self.finish_stmts(items)))
    }

    /// A `case`, `default` or named label, if one comes next.
    fn label(&mut self) -> R<Option<Stmt<'a>>> {
        let loc = self.loc();
        let Tok::Ident(word) = self.peek() else {
            return Ok(None);
        };
        if !matches!(word, "case" | "default") {
            if is_keyword(word) || !matches!(self.peek_at(1), Tok::Punct(":")) {
                return Ok(None);
            }
            self.advance();
            self.advance();
            if self.is_fallthrough_attribute() {
                return Err(Error::new(loc, "fallthrough cannot annotate a label"));
            }
            let attrs = self.ignored_attributes()?;
            let label = self.resolve_label(word);
            if let Some(state) = &mut self.fs {
                state.labels.declaration(word, label, loc, attrs.unused);
            }
            return Ok(Some(Stmt::Label(label)));
        }
        self.advance();
        // Keep GNU case ranges compact, including full-width intervals.
        let values = if word == "case" {
            let v = self.const_int()?;
            let last = if self.eat("...") {
                self.const_int()?
            } else {
                v
            };
            Some((v, last))
        } else {
            None
        };
        self.expect(":")?;
        let fs = self.fs.as_mut().unwrap();
        let Some(sw) = fs.switches.last_mut() else {
            return Err(Error::new(loc, format!("`{word}` outside a switch")));
        };
        fs.labels.case(sw.region, loc)?;
        let label = sw.labels;
        sw.labels += 1;
        match values {
            Some((first, last)) => {
                // Convert the labels to the controlling type, whose
                // bits fit an i64.
                let ty = IntTy::of(&sw.ty, self.c_layout).expect("integer switch");
                let first = first.convert(ty).bits64();
                let last = last.convert(ty).bits64();
                // i64 stores unsigned constants as bits. Order those bits
                // according to the controlling type, after conversion.
                let key = |v: i64| (v as u64) ^ if sw.ty.is_signed() { 1 << 63 } else { 0 };
                if key(last) < key(first) {
                    return Err(Error::new(loc, "case range is empty"));
                }
                // Report the smallest value that an earlier case already uses.
                let ranges = &sw.case_ranges;
                let duplicate = match ranges.range(..=key(first)).next_back() {
                    Some((_, &(_, case_last))) if key(first) <= key(case_last) => Some(first),
                    _ => ranges
                        .range(key(first)..=key(last))
                        .next()
                        .map(|(_, &(case_first, _))| case_first),
                };
                if let Some(duplicate) = duplicate {
                    return Err(Error::new(loc, format!("duplicate case {duplicate}")));
                }
                sw.case_ranges.insert(key(first), (first, last));
                sw.cases.push(SwitchCase { first, last, label });
            }
            None => {
                if sw.default.is_some() {
                    return Err(Error::new(loc, "two `default` labels"));
                }
                sw.default = Some(label);
            }
        }
        Ok(Some(Stmt::Case(label, loc)))
    }

    /// A controlling expression: any scalar.
    fn condition(&mut self) -> R<Expr<'a>> {
        let loc = self.loc();
        let e = self.expr()?;
        let e = self.rvalue(e);
        if !e.ty.is_scalar() {
            return Err(Error::new(loc, "condition must be a scalar"));
        }
        Ok(e)
    }
}

/// A flexible array member, or GNU's zero-length array used as one.
impl<'a> Parser<'a> {
    fn complete_vm_element(&self, ty: &Ty<'a>) -> bool {
        match ty {
            Ty::Void | Ty::Func(_) => false,
            Ty::Struct(id) => self.structs[*id].complete,
            Ty::Array(a) => {
                (a.len.is_some() || a.vla.is_some()) && self.complete_vm_element(&a.elem)
            }
            _ => true,
        }
    }

    /// A type a member cannot have. A struct or union of size 0 is
    /// complete (GNU allows empty ones, and zero-length arrays); an array
    /// with no length is a flexible array member if its element is.
    fn incomplete(&self, ty: &Ty<'a>) -> bool {
        match ty {
            Ty::Void | Ty::Func(_) => true,
            Ty::Struct(id) => !self.structs[*id].complete,
            Ty::Array(a) => self.incomplete(&a.elem),
            _ => false,
        }
    }
}

/// Words that cannot be identifiers.
pub(crate) fn is_keyword(s: &str) -> bool {
    keyword_class(s) & RESERVED != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_dispatch_rejects_collisions_and_near_misses() {
        let check = |candidate: &str| {
            let expected = KEYWORDS
                .iter()
                .find(|(word, _)| *word == candidate)
                .map_or(0, |(_, class)| *class);
            assert_eq!(keyword_class(candidate), expected, "{candidate:?}");
        };
        for (word, _) in KEYWORDS {
            check(word);
            for index in 0..word.len() {
                for byte in 0..=127 {
                    let mut candidate = word.as_bytes().to_vec();
                    candidate[index] = byte;
                    check(std::str::from_utf8(&candidate).unwrap());
                }
                check(&format!("{}{}", &word[..index], &word[index + 1..]));
            }
            check(&format!("{word}_"));
            check(&format!("_{word}"));
        }
        for first in 0..=127 {
            for last in 0..=127 {
                check(std::str::from_utf8(&[first, last]).unwrap());
            }
        }
        for length in 0..=128 {
            check(&"x".repeat(length));
        }
        for candidate in ["é", "变量", "ｉｆ", "🦀", "inté", "éint"] {
            check(candidate);
        }
    }

    #[test]
    fn keyword_dispatch_preserves_membership_and_identifier_exceptions() {
        let other = [
            "if",
            "else",
            "while",
            "do",
            "for",
            "switch",
            "case",
            "default",
            "break",
            "continue",
            "return",
            "goto",
            "sizeof",
            "_Alignof",
            "__alignof__",
            "_Static_assert",
            "_Generic",
            "_Imaginary",
            "asm",
            "__asm",
            "__asm__",
        ];
        for word in
            TYPE_KEYWORDS
                .iter()
                .copied()
                .chain(other)
                .chain(["", "value", "T", "__builtin_custom"])
        {
            for candidate in [
                word.to_owned(),
                format!("{word}_"),
                format!("_{word}"),
                word.to_uppercase(),
            ] {
                assert_eq!(
                    is_type_keyword(&candidate),
                    TYPE_KEYWORDS.contains(&candidate.as_str())
                );
                let expected = (TYPE_KEYWORDS.contains(&candidate.as_str())
                    && !candidate.starts_with("__builtin")
                    && !candidate.ends_with("_t"))
                    || other.contains(&candidate.as_str());
                assert_eq!(is_keyword(&candidate), expected, "{candidate}");
            }
        }
        assert!(!is_keyword("__builtin_va_list"));
        assert!(!is_keyword("__int128_t"));
    }

    #[test]
    fn binding_stacks_match_scope_search_through_shadowing_and_root_insertions() {
        let arena = bumpalo::Bump::new();
        let mut p = Parser::new(
            "",
            "test.c",
            crate::Options::default().target,
            Strings::new(&arena),
        );
        let words = ["a", "b", "c", "d", "e", "f", "g"].map(|w| p.text.intern(w));
        let mut model = vec![HashMap::default()];
        let mut state = 7u32;
        for step in 0..3_000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let name = words[(state as usize >> 8) % words.len()];
            match (state >> 16) % 8 {
                0 if model.len() < 8 => {
                    p.push_scope();
                    model.push(HashMap::default());
                }
                1 if model.len() > 1 => {
                    p.pop_scope();
                    model.pop();
                }
                _ => {
                    let depth = if state.is_multiple_of(5) {
                        0
                    } else {
                        model.len() - 1
                    };
                    let sym = if step % 3 == 0 {
                        Sym::Typedef(step)
                    } else {
                        Sym::Enum(step as i64, IntKind::Int, None)
                    };
                    p.bind_at(depth, name, sym);
                    model[depth].insert(name, sym);
                }
            }
            for name in words {
                assert_eq!(
                    p.lookup(name),
                    model.iter().rev().find_map(|scope| scope.get(name))
                );
            }
        }
        while model.len() > 1 {
            p.pop_scope();
            model.pop();
        }
        for name in words {
            assert_eq!(p.lookup(name), model[0].get(name));
        }
    }

    #[test]
    fn inner_extern_restores_outer_shadow_and_file_binding() {
        let arena = bumpalo::Bump::new();
        let mut p = Parser::new(
            "",
            "test.c",
            crate::Options::default().target,
            Strings::new(&arena),
        );
        let object = p.text.intern("object");
        p.push_scope();
        p.bind(object, Sym::Local(3));
        p.push_scope();
        let global = p.global(object, None, INT).unwrap();
        assert_eq!(p.lookup(object), Some(&Sym::Global(global)));
        p.pop_scope();
        assert_eq!(p.lookup(object), Some(&Sym::Local(3)));
        p.pop_scope();
        assert_eq!(p.lookup(object), Some(&Sym::Global(global)));
        assert_eq!(p.global(object, None, INT).unwrap(), global);
        assert_eq!(p.globals.len(), 1);
        for depth in 0..6 {
            p.push_scope();
            p.bind(object, Sym::Enum(depth, IntKind::Int, None));
        }
        for depth in (0..6).rev() {
            assert_eq!(
                p.lookup(object),
                Some(&Sym::Enum(depth, IntKind::Int, None))
            );
            p.pop_scope();
        }
        assert_eq!(p.lookup(object), Some(&Sym::Global(global)));
        assert!(std::ptr::eq(
            p.sugar_ref(Sugar::Plain),
            p.sugar_ref(Sugar::Plain)
        ));
    }
}

#[cfg(test)]
mod declaration_layout_tests {
    use super::*;
    use crate::eval::{Const, eval_with_layout};
    use bumpalo::Bump;

    const FIXTURE: &str = include_str!("../tests/fixtures/wasm-scalar-declarations.c");

    fn declarations<'a>(src: &'a str, arena: &'a Bump, layout: CDataLayout) -> R<Parser<'a>> {
        Parser::declarations_with_layout(src, Target::default(), Strings::new(arena), layout)
    }

    #[test]
    fn maintained_declarations_build_records_under_each_model() {
        let arena = Bump::new();
        for (layout, sizes, offsets, bound, value) in [
            (
                CDataLayout::NATIVE_LP64,
                [24, 24, 80],
                [48, 64],
                2,
                4294967297,
            ),
            (CDataLayout::WASM32, [12, 16, 56], [32, 44], 3, 1),
            (
                CDataLayout::NATIVE_LP64,
                [24, 24, 80],
                [48, 64],
                2,
                4294967297,
            ),
        ] {
            let p = declarations(FIXTURE, &arena, layout).unwrap();
            for (record, size) in p.structs.iter().zip(sizes) {
                assert_eq!(record.size, size, "{:?}", record.tag);
            }
            let global = |name| p.globals.iter().find(|g| g.name == name).unwrap();
            assert_eq!(p.size_of(&global("grid").ty), 18 * layout.pointer_bytes());
            assert!(matches!(global("bounds").ty, Ty::Array(a) if a.len == Some(bound)));
            let items = global("initialized").init.unwrap().items;
            assert_eq!(items.len(), 2);
            for (item, offset) in items.iter().zip(offsets) {
                assert!(matches!(item, InitItem::Expr { offset: o, .. } if *o == offset));
            }
            let InitItem::Expr { expr, .. } = items[1] else {
                panic!("scalar item")
            };
            assert_eq!(expr.ty, LONG);
            assert_eq!(
                eval_with_layout(expr, layout).and_then(Const::int),
                Some(value)
            );
            let scalar = global("scalar_values").init.unwrap().items;
            assert!(matches!(scalar, [InitItem::Expr { offset, expr, .. }]
                if *offset == 2 * IntKind::Long.size_with_layout(layout)
                && eval_with_layout(expr, layout).and_then(Const::int) == Some(value)));
            for (name, size, bytes) in [("narrow", 4, 4), ("wide", 12, 12), ("clipped", 8, 8)] {
                let g = global(name);
                assert_eq!(p.size_of(&g.ty), size);
                assert!(
                    matches!(g.init.unwrap().items, [InitItem::Bytes { offset: 0, bytes: b }] if b.len() == bytes)
                );
            }
            assert!(matches!(global("wide").ty, Ty::Array(a) if a.elem == INT));
        }
    }

    #[test]
    fn modes_preserve_nominal_identity_signedness_and_attribute_positions() {
        use IntKind::*;
        let arena = Bump::new();
        for layout in [CDataLayout::WASM32, CDataLayout::NATIVE_LP64] {
            let p = declarations(
                "typedef unsigned int U __attribute__((mode(__DI__)));\n\
                 typedef signed char __attribute__((__mode__(word))) W;\n\
                 typedef unsigned short P __attribute__((mode(__pointer__)));\n\
                 typedef signed int H __attribute__((mode(__HI__)));\n\
                 typedef unsigned long Q __attribute__((mode(QI)));\n\
                 typedef unsigned int T __attribute__((mode(TI)));\n\
                 U object; U function(U parameter);\n\
                 _Static_assert(__builtin_types_compatible_p(U, __typeof__(object)), \"object identity\");",
                &arena, layout,
            ).unwrap();
            let wasm = layout == CDataLayout::WASM32;
            for (name, kind) in [
                ("U", if wasm { ULLong } else { ULong }),
                ("W", if wasm { Int } else { Long }),
                ("P", if wasm { UInt } else { ULong }),
                ("H", Short),
                ("Q", UChar),
                ("T", UInt128),
            ] {
                assert_eq!(
                    p.typedefs.iter().find(|t| t.name == name).unwrap().ty,
                    Ty::Int(kind)
                );
            }
            let Ty::Func(f) = p.globals.iter().find(|g| g.name == "function").unwrap().ty else {
                panic!("function type")
            };
            assert_eq!(f.ret, Ty::Int(if wasm { ULLong } else { ULong }));
            assert_eq!(f.params, &[f.ret]);
        }
        let aliases = "typedef int X __attribute__((mode(DI), mode(word)));";
        assert!(declarations(aliases, &arena, CDataLayout::NATIVE_LP64).is_ok());
        assert!(declarations(aliases, &arena, CDataLayout::WASM32).is_err());
        for layout in [CDataLayout::WASM32, CDataLayout::NATIVE_LP64] {
            assert!(
                declarations(
                    "typedef unsigned int X __attribute__((mode(__word__), __mode__(pointer)));",
                    &arena,
                    layout,
                )
                .is_ok()
            );
        }
        for src in [
            "typedef int X __attribute__((mode(DI))); typedef long X;",
            "typedef unsigned int X __attribute__((mode(pointer))); typedef int X;",
            "_Bool x __attribute__((mode(DI)));",
            "int *x __attribute__((mode(DI)));",
        ] {
            assert!(
                declarations(src, &arena, CDataLayout::WASM32).is_err(),
                "{src}"
            );
        }
    }

    #[test]
    fn nonnative_declarations_fence_native_contracts_and_string_identity() {
        let arena = Bump::new();
        for (src, message) in [
            (
                "typedef long V __attribute__((vector_size(16)));",
                "C vector types",
            ),
            ("__builtin_va_list ap;", "va_list"),
            (
                "int f(void) { return __builtin_ia32_aesimc128(0); }",
                "x86 builtins",
            ),
            ("long double x;", "long double"),
            ("_Complex double x __attribute__((mode(TC)));", "TC mode"),
            ("int f(void) { asm(\"\"); return 0; }", "inline assembly"),
            ("int x asm(\"x\");", "asm labels"),
            ("long text[] = L\"ab\";", "incompatible string"),
            ("unsigned int text[] = L\"ab\";", "incompatible string"),
            ("int text[] = \"ab\";", "wrong width"),
            ("char text[] = L\"ab\";", "wrong width"),
            ("_Bool text[] = \"ab\";", "incompatible string"),
            ("_Atomic(long) x;", "`_Atomic` requires"),
            ("long _Atomic x;", "`_Atomic` requires"),
            ("long * _Atomic x;", "`_Atomic` requires"),
            (
                "struct B { long :0; long x; };",
                "non-native packed records",
            ),
            ("union B { long bits:3; };", "non-native packed records"),
            (
                "struct B { long x __attribute__((packed)); };",
                "non-native packed records",
            ),
            (
                "#pragma pack(push, 1)\nstruct B { long x; };\n#pragma pack(pop)\n",
                "non-native packed records",
            ),
            ("struct B { long bits:3; };", "non-native packed records"),
            (
                "struct B { long x; } __attribute__((packed));",
                "non-native packed records",
            ),
        ] {
            let err = declarations(src, &arena, CDataLayout::WASM32)
                .err()
                .unwrap();
            assert!(err.message.contains(message), "{src}: {err:?}");
        }
        // Retain the existing permissive LP64 unsigned-wide initializer path.
        assert!(
            declarations(
                "unsigned int text[] = L\"ab\";",
                &arena,
                CDataLayout::NATIVE_LP64
            )
            .is_ok()
        );
        // A borrowed native target must not select its unsigned wchar_t in ILP32.
        let p = Parser::declarations_with_layout(
            "int text[] = L\"ab\";",
            Target::Aarch64LinuxGnu,
            Strings::new(&arena),
            CDataLayout::WASM32,
        )
        .unwrap();
        assert!(matches!(p.globals[0].ty, Ty::Array(a) if a.elem == INT));
    }

    #[test]
    fn recursive_records_and_nested_string_initializers_use_one_model() {
        let arena = Bump::new();
        for (layout, node_size, text_size, string_offsets) in [
            (CDataLayout::WASM32, 16, 24, [32, 44]),
            (CDataLayout::NATIVE_LP64, 32, 32, [48, 60]),
            (CDataLayout::WASM32, 16, 24, [32, 44]),
        ] {
            let p = declarations(FIXTURE, &arena, layout).unwrap();
            let global = |name| p.globals.iter().find(|g| g.name == name).unwrap();
            let nodes = global("nodes");
            assert_eq!(p.size_of(&nodes.ty), 2 * node_size);
            assert_eq!(p.align_of(&nodes.ty), 16);
            let Ty::Array(a) = nodes.ty else {
                panic!("node array")
            };
            let Ty::Struct(id) = a.elem else {
                panic!("node record")
            };
            let node = &p.structs[id];
            assert!(matches!(node.members[2].ty, Ty::Ptr(t) if *t == Ty::Struct(id)));
            for (item, offset) in nodes.init.unwrap().items.iter().zip([
                node_size + 2 * layout.pointer_bytes(),
                node_size + 3 * layout.pointer_bytes(),
            ]) {
                assert!(matches!(item, InitItem::Expr { offset: o, .. } if *o == offset));
            }
            assert_eq!(nodes.init.unwrap().items.len(), 2);
            let texts = global("texts");
            assert_eq!(p.size_of(&texts.ty), 2 * text_size);
            assert_eq!(texts.init.unwrap().items.len(), 2);
            for ((item, offset), len) in texts
                .init
                .unwrap()
                .items
                .iter()
                .zip(string_offsets)
                .zip([12, 4])
            {
                assert!(
                    matches!(item, InitItem::Bytes { offset: o, bytes } if *o == offset && bytes.len() == len)
                );
            }
        }
        // Native constructor provenance must remain independent of test parses
        // and of which native profile the private seam borrowed.
        for target in Target::NATIVE {
            let p = Parser::new("", "native.c", target, Strings::new(&arena));
            assert_eq!(p.c_layout, CDataLayout::NATIVE_LP64);
            assert!(p.structs.is_empty());
            assert_eq!(p.size_of(&LONG), 8);
        }
    }

    #[test]
    fn clang_checks_maintained_wasm_and_native_declaration_oracle() {
        for target in [Some("wasm32-unknown-unknown"), None] {
            let mut cmd = std::process::Command::new("clang");
            if let Some(target) = target {
                cmd.arg(format!("--target={target}"));
            }
            let output = cmd
                .args([
                    "-std=gnu11",
                    "-ffreestanding",
                    "-nostdinc",
                    "-Werror",
                    "-fsyntax-only",
                ])
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/wasm-scalar-declarations.c"
                ))
                .output()
                .expect("existing Clang is required for declaration oracle");
            assert!(
                output.status.success(),
                "{target:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
