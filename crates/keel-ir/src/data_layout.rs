//! Explicit memory storage properties, independent of the host and call ABI.

/// A validated pointer storage model. This does not authorize any value type,
/// instruction, target, or calling convention. Both models use little endian
/// storage and retain the existing non-pointer scalar layout rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataLayout {
    pointer_bytes: u64,
    pointer_align: u64,
}

impl DataLayout {
    /// The existing native targets' eight-byte pointer storage and alignment.
    pub const NATIVE64: Self = Self {
        pointer_bytes: 8,
        pointer_align: 8,
    };

    /// The wasm32 storage model.
    pub const WASM32: Self = Self::ILP32;

    /// Four-byte pointer storage shared by Thumb and wasm32.
    pub const ILP32: Self = Self {
        pointer_bytes: 4,
        pointer_align: 4,
    };

    /// Memory storage layout only; this does not select a frontend or call ABI.
    pub const fn for_target(target: crate::Target) -> Self {
        match target {
            crate::Target::Wasm32UnknownUnknown | crate::Target::Thumbv7emNoneEabi => Self::ILP32,
            crate::Target::Aarch64AppleDarwin
            | crate::Target::X86_64LinuxGnu
            | crate::Target::Aarch64LinuxGnu => Self::NATIVE64,
        }
    }

    pub const fn pointer_bytes(self) -> u64 {
        self.pointer_bytes
    }

    pub const fn pointer_align(self) -> u64 {
        self.pointer_align
    }
}
