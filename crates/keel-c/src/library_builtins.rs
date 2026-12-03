//! Frontend provenance for supported standard-library operations.
use crate::types::{IntKind, Ty, ULONG};
use keel_ir::Intrinsic;

/// A standard-library operation that ordinary direct calls may use as a builtin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryBuiltin {
    /// Absolute value of an `int`.
    Abs,
    /// Absolute value of a `long`.
    Labs,
    /// Absolute value of a `long long`.
    Llabs,
    /// Absolute value of a `double`.
    Fabs,
    /// Absolute value of a `float`.
    Fabsf,
    /// Absolute value of a `long double` with the `double` format.
    Fabsl,
    /// Copy the sign of a `double`.
    Copysign,
    /// Copy the sign of a `float`.
    Copysignf,
    /// Copy the sign of a `long double` with the `double` format.
    Copysignl,
    /// Copy bytes between nonoverlapping regions.
    Memcpy,
    /// Copy bytes while allowing overlap.
    Memmove,
    /// Fill bytes with a converted unsigned character.
    Memset,
    /// Square root of a `double`.
    Sqrt,
    /// Square root of a `float`.
    Sqrtf,
    /// Square root of a `long double`, where it has the `double` format.
    Sqrtl,
    /// Compare the object representations of two memory regions.
    Memcmp,
}

impl LibraryBuiltin {
    /// Every operation, in the order of their `-fno-builtin-` names.
    pub const ALL: [Self; 16] = [
        Self::Abs,
        Self::Labs,
        Self::Llabs,
        Self::Fabs,
        Self::Fabsf,
        Self::Fabsl,
        Self::Copysign,
        Self::Copysignf,
        Self::Copysignl,
        Self::Memcpy,
        Self::Memmove,
        Self::Memset,
        Self::Sqrt,
        Self::Sqrtf,
        Self::Sqrtl,
        Self::Memcmp,
    ];

    /// The library function's name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Abs => "abs",
            Self::Labs => "labs",
            Self::Llabs => "llabs",
            Self::Fabs => "fabs",
            Self::Fabsf => "fabsf",
            Self::Fabsl => "fabsl",
            Self::Copysign => "copysign",
            Self::Copysignf => "copysignf",
            Self::Copysignl => "copysignl",
            Self::Memcpy => "memcpy",
            Self::Memmove => "memmove",
            Self::Memset => "memset",
            Self::Sqrt => "sqrt",
            Self::Sqrtf => "sqrtf",
            Self::Sqrtl => "sqrtl",
            Self::Memcmp => "memcmp",
        }
    }

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|operation| operation.name() == name)
    }

    const fn bit(self) -> u32 {
        1 << self as u8
    }

    /// The memory intrinsic, for the memory operations.
    pub(crate) const fn intrinsic(self) -> Option<Intrinsic> {
        match self {
            Self::Memcpy => Some(Intrinsic::Memcpy),
            Self::Memmove => Some(Intrinsic::Memmove),
            Self::Memset => Some(Intrinsic::Memset),
            Self::Memcmp => Some(Intrinsic::Memcmp),
            _ => None,
        }
    }

    pub(crate) fn prototype(self, ty: &Ty<'_>) -> bool {
        let Ty::Func(f) = ty else {
            return false;
        };
        if self.intrinsic().is_none() {
            let scalar = match self {
                Self::Abs => Ty::Int(IntKind::Int),
                Self::Labs => Ty::Int(IntKind::Long),
                Self::Llabs => Ty::Int(IntKind::LLong),
                Self::Fabsf | Self::Sqrtf | Self::Copysignf => Ty::Float,
                // A type of its own exactly where it has the `double` format.
                Self::Fabsl | Self::Sqrtl | Self::Copysignl => Ty::LongDouble,
                _ => Ty::Double,
            };
            let arity = if matches!(self, Self::Copysign | Self::Copysignf | Self::Copysignl) {
                2
            } else {
                1
            };
            return f.has_prototype()
                && !f.variadic
                && !f.microsoft_x64
                && f.ret == scalar
                && f.params.len() == arity
                && f.params.iter().all(|ty| *ty == scalar)
                && f.param_quals.len() == arity
                && f.param_quals.iter().all(|q| q.is_empty());
        }
        const COPY_QUALIFIERS: &[&[u8]] = &[&[0], &[1], &[]];
        const FILL_QUALIFIERS: &[&[u8]] = &[&[0], &[], &[]];
        let void_ptr = |ty: &Ty<'_>| matches!(ty, Ty::Ptr(p) if **p == Ty::Void);
        if self == Self::Memcmp {
            const COMPARE_QUALIFIERS: &[&[u8]] = &[&[1], &[1], &[]];
            return f.has_prototype()
                && !f.variadic
                && !f.microsoft_x64
                && f.ret == Ty::Int(IntKind::Int)
                && f.params.len() == 3
                && void_ptr(&f.params[0])
                && void_ptr(&f.params[1])
                && f.params[2] == ULONG
                && f.param_quals == COMPARE_QUALIFIERS;
        }
        f.has_prototype()
            && !f.variadic
            && !f.microsoft_x64
            && void_ptr(&f.ret)
            && f.params.len() == 3
            && void_ptr(&f.params[0])
            && if self == Self::Memset {
                f.params[1] == Ty::Int(IntKind::Int)
            } else {
                void_ptr(&f.params[1])
            }
            && f.params[2] == ULONG
            && f.param_quals
                == if self == Self::Memset {
                    FILL_QUALIFIERS
                } else {
                    COPY_QUALIFIERS
                }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum StandardLibraryCall {
    Builtin(LibraryBuiltin),
    DecimalSnprintf,
}

impl StandardLibraryCall {
    pub(crate) fn named(name: &str) -> Option<Self> {
        if name == "snprintf" {
            Some(Self::DecimalSnprintf)
        } else {
            LibraryBuiltin::named(name).map(Self::Builtin)
        }
    }

    pub(crate) fn allowed(self, policy: LibraryBuiltins, target: keel_ir::Target) -> bool {
        match self {
            Self::Builtin(operation) => {
                policy.allows(operation)
                    && (!matches!(
                        operation,
                        LibraryBuiltin::Sqrtl | LibraryBuiltin::Fabsl | LibraryBuiltin::Copysignl
                    ) || target == keel_ir::Target::Aarch64AppleDarwin)
            }
            Self::DecimalSnprintf => policy.decimal_snprintf,
        }
    }

    pub(crate) fn prototype(self, ty: &Ty<'_>) -> bool {
        if let Self::Builtin(operation) = self {
            return operation.prototype(ty);
        }
        let Ty::Func(f) = ty else {
            return false;
        };
        let char_ptr = |ty: &Ty<'_>| {
            matches!(ty, Ty::Ptr(p)
                if matches!(**p, Ty::Int(IntKind::Char | IntKind::UPlainChar)))
        };
        f.has_prototype()
            && f.variadic
            && !f.microsoft_x64
            && f.ret == Ty::Int(IntKind::Int)
            && f.params.len() == 3
            && char_ptr(&f.params[0])
            && f.params[1] == ULONG
            && char_ptr(&f.params[2])
            && f.param_quals == [&[0][..], &[], &[1]]
    }
}

/// Recognition policy for ordinary C library calls. Explicit `__builtin_` calls
/// retain their semantics regardless of this policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LibraryBuiltins {
    enabled: u32,
    math_errno: bool,
    decimal_snprintf: bool,
}

impl Default for LibraryBuiltins {
    fn default() -> Self {
        Self::hosted()
    }
}

impl LibraryBuiltins {
    const OPERATION_COUNT: usize = LibraryBuiltin::ALL.len();
    /// Recognize supported canonical library declarations in hosted C.
    pub const fn hosted() -> Self {
        Self {
            enabled: (1 << Self::OPERATION_COUNT) - 1,
            math_errno: true,
            decimal_snprintf: false,
        }
    }

    /// Preserve ordinary calls, as required by the freestanding default.
    pub const fn disabled() -> Self {
        Self {
            enabled: 0,
            math_errno: true,
            decimal_snprintf: false,
        }
    }

    /// Enable one operation without changing the other operation policies.
    #[must_use]
    pub const fn enable(mut self, operation: LibraryBuiltin) -> Self {
        self.enabled |= operation.bit();
        self
    }

    /// Disable one operation without changing explicit builtin calls.
    #[must_use]
    pub const fn disable(mut self, operation: LibraryBuiltin) -> Self {
        self.enabled &= !operation.bit();
        self
    }

    /// Permit recognized square roots to omit the library's errno side effect.
    /// This leaves disabled operations as ordinary calls and does not grant
    /// floating-point reassociation or approximation permissions.
    #[must_use]
    pub const fn without_math_errno(mut self) -> Self {
        self.math_errno = false;
        self
    }

    /// Allow small signed decimal `snprintf` calls to use a private formatter.
    #[must_use]
    pub const fn with_decimal_snprintf(mut self) -> Self {
        self.decimal_snprintf = true;
        self
    }

    pub(crate) const fn preserves_math_errno(self) -> bool {
        self.math_errno
    }

    pub(crate) const fn allows(self, operation: LibraryBuiltin) -> bool {
        self.enabled & operation.bit() != 0
    }
}

/// Functions other than [`MATH_FUNCTIONS`] that `__builtin_NAME` stands for, sorted.
static LIBRARY_FUNCTIONS: &[&str] = &[
    "_Exit",
    "_exit",
    "abort",
    "abs",
    "aligned_alloc",
    "bcmp",
    "bcopy",
    "bzero",
    "calloc",
    "execl",
    "execle",
    "execlp",
    "execv",
    "execve",
    "execvp",
    "exit",
    "fork",
    "fprintf",
    "fprintf_unlocked",
    "fputc",
    "fputc_unlocked",
    "fputs",
    "fputs_unlocked",
    "free",
    "fscanf",
    "fwrite",
    "fwrite_unlocked",
    "imaxabs",
    "index",
    "isalnum",
    "isalpha",
    "isascii",
    "isblank",
    "iscntrl",
    "isdigit",
    "isgraph",
    "islower",
    "isprint",
    "ispunct",
    "isspace",
    "isupper",
    "iswalnum",
    "iswalpha",
    "iswblank",
    "iswcntrl",
    "iswdigit",
    "iswgraph",
    "iswlower",
    "iswprint",
    "iswpunct",
    "iswspace",
    "iswupper",
    "iswxdigit",
    "isxdigit",
    "labs",
    "llabs",
    "malloc",
    "memccpy",
    "memchr",
    "memcmp",
    "memcpy",
    "memmove",
    "mempcpy",
    "memset",
    "posix_memalign",
    "printf",
    "printf_unlocked",
    "putchar",
    "putchar_unlocked",
    "puts",
    "puts_unlocked",
    "realloc",
    "rindex",
    "scanf",
    "snprintf",
    "sprintf",
    "sscanf",
    "stpcpy",
    "stpncpy",
    "strcasecmp",
    "strcat",
    "strchr",
    "strcmp",
    "strcpy",
    "strcspn",
    "strdup",
    "strftime",
    "strlcat",
    "strlcpy",
    "strlen",
    "strncasecmp",
    "strncat",
    "strncmp",
    "strncpy",
    "strndup",
    "strnlen",
    "strpbrk",
    "strrchr",
    "strspn",
    "strstr",
    "toascii",
    "tolower",
    "toupper",
    "towlower",
    "towupper",
    "vfprintf",
    "vfscanf",
    "vprintf",
    "vscanf",
    "vsnprintf",
    "vsprintf",
    "vsscanf",
    "wcschr",
    "wcscmp",
    "wcslen",
    "wcsncmp",
    "wmemchr",
    "wmemcmp",
    "wmemcpy",
    "wmemmove",
];

/// Functions that also exist with the suffixes `f` and `l`, sorted.
static MATH_FUNCTIONS: &[&str] = &[
    "acos",
    "acosh",
    "asin",
    "asinh",
    "atan",
    "atan2",
    "atanh",
    "cabs",
    "cacos",
    "cacosh",
    "carg",
    "casin",
    "casinh",
    "catan",
    "catanh",
    "cbrt",
    "ccos",
    "ccosh",
    "ceil",
    "cexp",
    "cimag",
    "clog",
    "conj",
    "copysign",
    "cos",
    "cosh",
    "cpow",
    "cproj",
    "creal",
    "csin",
    "csinh",
    "csqrt",
    "ctan",
    "ctanh",
    "erf",
    "erfc",
    "exp",
    "exp10",
    "exp2",
    "expm1",
    "fabs",
    "fdim",
    "floor",
    "fma",
    "fmax",
    "fmin",
    "fmod",
    "frexp",
    "hypot",
    "ilogb",
    "ldexp",
    "lgamma",
    "llrint",
    "llround",
    "log",
    "log10",
    "log1p",
    "log2",
    "logb",
    "lrint",
    "lround",
    "modf",
    "nearbyint",
    "nextafter",
    "nexttoward",
    "pow",
    "remainder",
    "remquo",
    "rint",
    "round",
    "roundeven",
    "scalbln",
    "scalbn",
    "sin",
    "sincos",
    "sinh",
    "sqrt",
    "tan",
    "tanh",
    "tgamma",
    "trunc",
];

/// Whether GCC or Clang define `__builtin_NAME` as another spelling of the
/// library function `NAME`. Other builtins have no library function, so a
/// function of their name belongs to the program.
pub(crate) fn is_library_function(name: &str) -> bool {
    let listed = |list: &[&str], name: &str| list.binary_search(&name).is_ok();
    listed(LIBRARY_FUNCTIONS, name)
        || listed(MATH_FUNCTIONS, name)
        || name
            .strip_suffix(['f', 'l'])
            .is_some_and(|base| listed(MATH_FUNCTIONS, base))
}

/// For the `NAME` of a fortified `__builtin___NAME_chk`, the positions of the
/// arguments that the plain function does not take.
pub(crate) fn fortified_arguments(name: &str) -> Option<std::ops::Range<usize>> {
    Some(match name {
        "stpcpy" | "strcat" | "strcpy" => 2..3,
        "mempcpy" | "stpncpy" | "strlcat" | "strlcpy" | "strncat" | "strncpy" => 3..4,
        "memccpy" => 4..5,
        "printf" | "vprintf" => 0..1,
        "fprintf" | "vfprintf" => 1..2,
        "sprintf" | "vsprintf" => 1..3,
        "snprintf" | "vsnprintf" => 2..4,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_function_names_are_sorted() {
        assert!(LIBRARY_FUNCTIONS.is_sorted());
        assert!(MATH_FUNCTIONS.is_sorted());
    }
}
