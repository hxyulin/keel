//! Centralized target and C data-layout capabilities for the C frontend.

use crate::types::CDataLayout;
use keel_ir::Target;

/// Target ABI, platform, and C data-model capabilities for one compilation.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct TargetProfile {
    pub target: Target,
    pub layout: CDataLayout,
}

impl TargetProfile {
    pub(crate) const fn new(target: Target) -> Self {
        let layout = match target {
            Target::Thumbv7emNoneEabi | Target::Wasm32UnknownUnknown => CDataLayout::ILP32,
            Target::Aarch64AppleDarwin | Target::Aarch64LinuxGnu | Target::X86_64LinuxGnu => {
                CDataLayout::NATIVE_LP64
            }
        };
        Self { target, layout }
    }

    pub(crate) const fn with_layout(target: Target, layout: CDataLayout) -> Self {
        Self { target, layout }
    }

    pub(crate) const fn is_wasm(self) -> bool {
        matches!(self.target, Target::Wasm32UnknownUnknown)
    }

    pub(crate) const fn is_native(self) -> bool {
        !self.target.is_freestanding()
    }

    pub(crate) const fn is_x86_64(self) -> bool {
        matches!(self.target, Target::X86_64LinuxGnu)
    }

    pub(crate) const fn is_darwin(self) -> bool {
        matches!(self.target, Target::Aarch64AppleDarwin)
    }

    pub(crate) const fn is_aarch64_linux(self) -> bool {
        matches!(self.target, Target::Aarch64LinuxGnu)
    }

    pub(crate) const fn is_elf(self) -> bool {
        matches!(
            self.target,
            Target::X86_64LinuxGnu | Target::Aarch64LinuxGnu
        )
    }

    /// Whether this compilation uses the 32-bit ILP32 C data model.
    pub(crate) const fn is_ilp32(self) -> bool {
        self.layout.pointer_bytes() == 4
    }

    /// Whether this compilation uses the native LP64 C data model.
    pub(crate) const fn has_native_layout(self) -> bool {
        self.layout.pointer_bytes() == 8
    }

    pub(crate) const fn pointer_bytes(self) -> u64 {
        self.layout.pointer_bytes()
    }

    /// Whether plain `char` is signed by default on this target.
    pub(crate) const fn default_signed_char(self) -> bool {
        !self.default_unsigned_wchar()
    }

    /// Whether `wchar_t` is unsigned by default on this target.
    pub(crate) const fn default_unsigned_wchar(self) -> bool {
        (self.has_native_layout() && self.is_aarch64_linux())
            || matches!(self.target, Target::Thumbv7emNoneEabi)
    }

    /// Whether `long double` shares the 64-bit IEEE `double` representation.
    pub(crate) const fn long_double_is_double(self) -> bool {
        self.is_darwin() || matches!(self.target, Target::Thumbv7emNoneEabi)
    }

    /// Whether `__int128` is supported in variadic calls and `va_arg`.
    pub(crate) const fn supports_varargs_int128(self) -> bool {
        self.is_darwin() || self.is_aarch64_linux()
    }

    /// Whether this target uses AAPCS64 aggregate classification.
    pub(crate) const fn uses_aapcs64(self) -> bool {
        self.is_aarch64_linux()
    }

    /// Whether this target uses x86-64 SysV aggregate classification.
    pub(crate) const fn uses_sysv_x86_64(self) -> bool {
        self.is_x86_64()
    }

    /// Whether fieldless GNU structs are omitted in the native x86-64 SysV ABI.
    pub(crate) const fn omits_empty_sysv_aggregates(self) -> bool {
        self.is_x86_64() && self.has_native_layout()
    }

    /// Whether GNU inline assembly statements are supported on this target.
    pub(crate) const fn supports_inline_asm(self) -> bool {
        self.is_x86_64() || self.is_darwin()
    }

    /// Whether x86-64 target features, attributes, and builtins are enabled.
    pub(crate) const fn supports_x86_features(self) -> bool {
        self.is_x86_64()
    }

    /// Whether 32+ byte AVX/AVX-512 vector widths are supported.
    pub(crate) const fn supports_wide_vectors(self) -> bool {
        self.is_x86_64()
    }

    /// Whether ELF `SHF_GNU_RETAIN` / linker retain flag applies.
    pub(crate) const fn uses_elf_retain(self) -> bool {
        !self.is_darwin()
    }

    /// Whether math library builtins can fold without setting `errno` by default.
    pub(crate) const fn math_no_errno_default(self) -> bool {
        self.is_darwin()
    }

    /// Minimum alignment for large (>= 16-byte) arrays under this data model.
    pub(crate) const fn large_array_align(self, base_align: u64, size: u64) -> u64 {
        if self.is_ilp32() && !matches!(self.target, Target::Thumbv7emNoneEabi) && size >= 16 {
            if base_align < 16 { 16 } else { base_align }
        } else {
            base_align
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_profiles_capture_abi_and_layout_invariants() {
        let darwin = TargetProfile::new(Target::Aarch64AppleDarwin);
        assert!(darwin.is_native() && darwin.is_darwin() && !darwin.is_elf());
        assert!(darwin.has_native_layout() && !darwin.is_ilp32());
        assert!(darwin.default_signed_char() && !darwin.default_unsigned_wchar());
        assert!(darwin.long_double_is_double());
        assert!(darwin.supports_inline_asm() && !darwin.supports_x86_features());

        let linux_arm = TargetProfile::new(Target::Aarch64LinuxGnu);
        assert!(linux_arm.is_native() && linux_arm.is_aarch64_linux() && linux_arm.is_elf());
        assert!(!linux_arm.default_signed_char() && linux_arm.default_unsigned_wchar());
        assert!(linux_arm.supports_varargs_int128() && linux_arm.uses_aapcs64());
        assert!(!linux_arm.long_double_is_double());

        let linux_x86 = TargetProfile::new(Target::X86_64LinuxGnu);
        assert!(linux_x86.is_native() && linux_x86.is_x86_64() && linux_x86.is_elf());
        assert!(linux_x86.supports_x86_features() && linux_x86.supports_wide_vectors());
        assert!(linux_x86.omits_empty_sysv_aggregates());

        let wasm = TargetProfile::new(Target::Wasm32UnknownUnknown);
        assert!(
            wasm.is_wasm() && !wasm.is_native() && wasm.is_ilp32() && !wasm.has_native_layout()
        );
        assert_eq!(wasm.pointer_bytes(), 4);
        assert_eq!(wasm.large_array_align(4, 16), 16);
        assert_eq!(linux_x86.large_array_align(4, 16), 4);
    }
}
