//! Frontend provenance for supported standard-library operations.
use crate::types::{IntKind, Ty, ULONG};
use keel_ir::Intrinsic;

macro_rules! library_builtins {
    ($($(#[$doc:meta])* $operation:ident = $name:literal,)*) => {
        /// A standard-library operation that ordinary direct calls may use as a builtin.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum LibraryBuiltin {
            $($(#[$doc])* $operation,)*
        }

        impl LibraryBuiltin {
            /// Every operation, in the order of their `-fno-builtin-` names.
            pub const ALL: [Self; [$($name,)*].len()] = [$(Self::$operation,)*];

            /// The library function's name.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$operation => $name,)*
                }
            }

            pub(crate) fn named(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$operation),)*
                    _ => None,
                }
            }
        }
    };
}

library_builtins! {
    /// Absolute value of an `int`.
    Abs = "abs",
    /// Absolute value of a `long`.
    Labs = "labs",
    /// Absolute value of a `long long`.
    Llabs = "llabs",
    /// Absolute value of a `double`.
    Fabs = "fabs",
    /// Absolute value of a `float`.
    Fabsf = "fabsf",
    /// Absolute value of a `long double` with the `double` format.
    Fabsl = "fabsl",
    /// Copy the sign of a `double`.
    Copysign = "copysign",
    /// Copy the sign of a `float`.
    Copysignf = "copysignf",
    /// Copy the sign of a `long double` with the `double` format.
    Copysignl = "copysignl",
    /// Copy bytes between nonoverlapping regions.
    Memcpy = "memcpy",
    /// Copy bytes while allowing overlap.
    Memmove = "memmove",
    /// Fill bytes with a converted unsigned character.
    Memset = "memset",
    /// Square root of a `double`.
    Sqrt = "sqrt",
    /// Square root of a `float`.
    Sqrtf = "sqrtf",
    /// Square root of a `long double`, where it has the `double` format.
    Sqrtl = "sqrtl",
    /// Compare the object representations of two memory regions.
    Memcmp = "memcmp",
    /// The largest integral `double` not above the argument.
    Floor = "floor",
    /// The largest integral `float` not above the argument.
    Floorf = "floorf",
    /// The largest integral `long double` not above the argument.
    Floorl = "floorl",
    /// The smallest integral `double` not below the argument.
    Ceil = "ceil",
    /// The smallest integral `float` not below the argument.
    Ceilf = "ceilf",
    /// The smallest integral `long double` not below the argument.
    Ceill = "ceill",
    /// A `double` rounded toward zero.
    Trunc = "trunc",
    /// A `float` rounded toward zero.
    Truncf = "truncf",
    /// A `long double` rounded toward zero.
    Truncl = "truncl",
    /// A `double` rounded to the nearest integral value, halfway cases away from zero.
    Round = "round",
    /// A `float` rounded to the nearest integral value, halfway cases away from zero.
    Roundf = "roundf",
    /// A `long double` rounded to the nearest integral value, halfway cases away from zero.
    Roundl = "roundl",
    /// The smaller `double`; a NaN counts as missing.
    Fmin = "fmin",
    /// The smaller `float`; a NaN counts as missing.
    Fminf = "fminf",
    /// The smaller `long double`; a NaN counts as missing.
    Fminl = "fminl",
    /// The larger `double`; a NaN counts as missing.
    Fmax = "fmax",
    /// The larger `float`; a NaN counts as missing.
    Fmaxf = "fmaxf",
    /// The larger `long double`; a NaN counts as missing.
    Fmaxl = "fmaxl",
    /// The sum of a `double` product and a third value, rounded once.
    Fma = "fma",
    /// The sum of a `float` product and a third value, rounded once.
    Fmaf = "fmaf",
    /// The sum of a `long double` product and a third value, rounded once.
    Fmal = "fmal",
    /// A `double` rounded like `round`, as a `long`.
    Lround = "lround",
    /// A `float` rounded like `round`, as a `long`.
    Lroundf = "lroundf",
    /// A `long double` rounded like `round`, as a `long`.
    Lroundl = "lroundl",
    /// A `double` rounded like `round`, as a `long long`.
    Llround = "llround",
    /// A `float` rounded like `round`, as a `long long`.
    Llroundf = "llroundf",
    /// A `long double` rounded like `round`, as a `long long`.
    Llroundl = "llroundl",
    /// The length of a string.
    Strlen = "strlen",
}

impl LibraryBuiltin {
    /// The type a floating-point operation works on: the suffixes `f` and `l`
    /// select `float` and `long double`.
    fn float(self) -> Ty<'static> {
        match self.name().as_bytes() {
            [.., b'f'] => Ty::Float,
            // A type of its own exactly where it has the `double` format.
            [.., b'l'] if self != Self::Ceil => Ty::LongDouble,
            _ => Ty::Double,
        }
    }

    const fn bit(self) -> u64 {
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
        let plain = f.has_prototype() && !f.variadic && !f.microsoft_x64;
        if self == Self::Strlen {
            return plain
                && f.ret == ULONG
                && matches!(f.params, [Ty::Ptr(p)]
                    if matches!(**p, Ty::Int(IntKind::Char | IntKind::UPlainChar)))
                && f.param_quals == [&[1]];
        }
        if self.intrinsic().is_none() {
            let (ret, param, arity) = match self {
                Self::Abs => (Ty::Int(IntKind::Int), Ty::Int(IntKind::Int), 1),
                Self::Labs => (Ty::Int(IntKind::Long), Ty::Int(IntKind::Long), 1),
                Self::Llabs => (Ty::Int(IntKind::LLong), Ty::Int(IntKind::LLong), 1),
                Self::Lround | Self::Lroundf | Self::Lroundl => {
                    (Ty::Int(IntKind::Long), self.float(), 1)
                }
                Self::Llround | Self::Llroundf | Self::Llroundl => {
                    (Ty::Int(IntKind::LLong), self.float(), 1)
                }
                Self::Copysign | Self::Copysignf | Self::Copysignl => {
                    (self.float(), self.float(), 2)
                }
                Self::Fmin | Self::Fminf | Self::Fminl => (self.float(), self.float(), 2),
                Self::Fmax | Self::Fmaxf | Self::Fmaxl => (self.float(), self.float(), 2),
                Self::Fma | Self::Fmaf | Self::Fmal => (self.float(), self.float(), 3),
                _ => (self.float(), self.float(), 1),
            };
            return plain
                && f.ret == ret
                && f.params.len() == arity
                && f.params.iter().all(|ty| *ty == param)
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
                    && (operation.float() != Ty::LongDouble
                        || crate::target::TargetProfile::new(target).long_double_is_double())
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
    enabled: u64,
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

    /// Whether ordinary calls to this function may use builtin semantics.
    pub const fn allows(self, operation: LibraryBuiltin) -> bool {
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
