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
mod decl;
mod labels;
mod registers;
mod stmt;
mod types;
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

    pub(crate) fn profile(&self) -> crate::target::TargetProfile {
        crate::target::TargetProfile::with_layout(self.target, self.c_layout)
    }

    pub(crate) fn require_native_layout(&self, loc: Loc, subject: &str) -> R<()> {
        if !self.profile().has_native_layout() {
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
        if self.profile().is_wasm() {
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

    pub(crate) fn array_type(&mut self, elem: Ty<'a>, len: Option<u64>) -> Ty<'a> {
        self.type_nodes.array(elem, len, None)
    }

    pub(crate) fn sugar_ref(&mut self, sugar: Sugar<'a>) -> &'a Sugar<'a> {
        self.type_nodes.sugar(sugar)
    }

    /// `Plain` when nothing is known, else `wrap` of `sugar`.
    pub(crate) fn wrap_sugar(
        &mut self,
        sugar: Sugar<'a>,
        wrap: fn(&'a Sugar<'a>) -> Sugar<'a>,
    ) -> Sugar<'a> {
        self.type_nodes.wrap_sugar(sugar, wrap)
    }

    pub(crate) fn array_element_sugar(&mut self, sugar: Sugar<'a>) -> Sugar<'a> {
        sugar.array_element_interned(&self.typedefs, &mut self.type_nodes)
    }

    pub(crate) fn merge_sugar(&mut self, a: Sugar<'a>, b: Sugar<'a>) -> Sugar<'a> {
        let a = *a.unqualified(&self.typedefs);
        let b = *b.unqualified(&self.typedefs);
        a.merge_interned(&b, &self.typedefs, &mut self.type_nodes)
    }

    pub(crate) fn types(&self) -> Types<'_> {
        Types::new(&self.structs, self.c_layout).with_max_atomic(self.max_atomic)
    }

    pub(crate) fn size_of(&self, ty: &Ty<'a>) -> u64 {
        self.types().size(ty)
    }

    /// Check completed dimensions before layout or initializer offsets use them.
    pub(crate) fn checked_array_size(&self, elem: &Ty<'a>, len: u64, loc: Loc) -> R<u64> {
        let ilp32 = self.profile().is_ilp32();
        let overflow = if ilp32 {
            "non-native array storage exceeds wasm32 bounds"
        } else {
            "type size overflow"
        };
        let size = self
            .types()
            .checked_size(elem)
            .and_then(|size| size.checked_mul(len).ok_or(overflow))
            .map_err(|_| Error::new(loc, overflow))?;
        if ilp32 && size > u32::MAX as u64 {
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
        let a = p.sugar_ref(Sugar::Plain);
        let b = p.sugar_ref(Sugar::Plain);
        assert!(std::ptr::eq(a, b));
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
