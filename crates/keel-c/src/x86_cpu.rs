//! Bounded runtime capability queries. AVX permissions include OS vector state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Register {
    Ebx,
    Ecx,
    Edx,
}
impl Register {
    const fn index(self) -> usize {
        match self {
            Self::Ebx => 1,
            Self::Ecx => 2,
            Self::Edx => 3,
        }
    }

    pub(crate) const fn shift(self) -> i64 {
        self.index() as i64 * 32
    }
}
/// Executable vector state required in addition to the queried CPUID bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VectorState {
    None,
    Avx,
    Avx512,
}
impl VectorState {
    pub(crate) const fn xcr0_mask(self) -> Option<u64> {
        match self {
            Self::None => None,
            Self::Avx => Some(0x06),
            Self::Avx512 => Some(0xe6),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Feature {
    pub(crate) name: &'static str,
    pub(crate) leaf: u32,
    pub(crate) register: Register,
    pub(crate) mask: u32,
    pub(crate) state: VectorState,
}
/// CPUID leaf1 ECX must admit saving and executing AVX before XCR0 can grant it.
pub(crate) const AVX_CPUID: u32 = (1 << 26) | (1 << 27) | (1 << 28);
impl Feature {
    const fn new(
        name: &'static str,
        leaf: u32,
        register: Register,
        mask: u32,
        state: VectorState,
    ) -> Self {
        Self {
            name,
            leaf,
            register,
            mask,
            state,
        }
    }

    const fn leaf1(name: &'static str, register: Register, mask: u32) -> Self {
        Self::new(name, 1, register, mask, VectorState::None)
    }

    const fn leaf7(name: &'static str, mask: u32, state: VectorState) -> Self {
        Self::new(name, 7, Register::Ebx, mask, state)
    }

    const fn avx(name: &'static str, bit: u32) -> Self {
        Self::new(name, 1, Register::Ecx, 1 << bit, VectorState::Avx)
    }

    const fn avx512(name: &'static str, extension: u32) -> Self {
        Self::leaf7(name, (1 << 16) | extension, VectorState::Avx512)
    }
}

pub(crate) const FEATURES: &[Feature] = &[
    Feature::leaf1("monitor", Register::Ecx, 1 << 3),
    Feature::leaf1("sse", Register::Edx, 1 << 25),
    Feature::leaf1("sse2", Register::Edx, 1 << 26),
    Feature::leaf1("sse3", Register::Ecx, 1),
    Feature::leaf1("ssse3", Register::Ecx, 1 << 9),
    Feature::leaf1("sse4.1", Register::Ecx, 1 << 19),
    Feature::leaf1("sse4.2", Register::Ecx, 1 << 20),
    Feature::avx("avx", 28),
    Feature::leaf7("avx2", 1 << 5, VectorState::Avx),
    Feature::avx512("avx512f", 0),
    Feature::avx512("avx512vl", 1 << 31),
    Feature::avx512("avx512dq", 1 << 17),
    Feature::avx512("avx512bw", 1 << 30),
    Feature::avx512("avx512cd", 1 << 28),
    Feature::leaf1("aes", Register::Ecx, 1 << 25),
    Feature::leaf1("pclmul", Register::Ecx, 1 << 1),
    Feature::leaf1("popcnt", Register::Ecx, 1 << 23),
    Feature::leaf7("bmi", 1 << 3, VectorState::None),
    Feature::leaf7("bmi2", 1 << 8, VectorState::None),
    Feature::leaf1("cx16", Register::Ecx, 1 << 13),
    Feature::leaf1("movbe", Register::Ecx, 1 << 22),
    Feature::new(
        "lzcnt",
        0x8000_0001,
        Register::Ecx,
        1 << 5,
        VectorState::None,
    ),
    Feature::leaf1("xsave", Register::Ecx, (1 << 26) | (1 << 27)),
    Feature::avx("fma", 12),
    Feature::avx("f16c", 29),
];
#[cfg(test)]
pub(crate) fn lookup(name: &str) -> Option<&'static Feature> {
    lookup_index(name).map(|index| &FEATURES[index as usize])
}

pub(crate) fn lookup_index(name: &str) -> Option<u8> {
    FEATURES
        .iter()
        .position(|feature| feature.name == name)
        .map(|index| u8::try_from(index).expect("x86 CPU feature count fits in u8"))
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Snapshot {
        basic_max: u32,
        extended_max: u32,
        leaf1: [u32; 4],
        leaf7: [u32; 4],
        extended: [u32; 4],
        xcr0: u64,
    }
    impl Snapshot {
        fn supports(&self, name: &str) -> bool {
            let feature = lookup(name).unwrap();
            let maximum = if feature.leaf >= 0x8000_0000 {
                self.extended_max
            } else {
                self.basic_max
            };
            if maximum < feature.leaf {
                return false;
            }
            let row = match feature.leaf {
                1 => self.leaf1,
                7 => self.leaf7,
                0x8000_0001 => self.extended,
                _ => unreachable!(),
            };
            let register = feature.register.index();
            row[register] & feature.mask == feature.mask
                && feature.state.xcr0_mask().is_none_or(|mask| {
                    self.basic_max >= 1
                        && self.leaf1[2] & AVX_CPUID == AVX_CPUID
                        && self.xcr0 & mask == mask
                })
        }
    }
    fn all() -> Snapshot {
        Snapshot {
            basic_max: 7,
            extended_max: 0x8000_0001,
            leaf1: [u32::MAX; 4],
            leaf7: [u32::MAX; 4],
            extended: [u32::MAX; 4],
            xcr0: 0xe6,
        }
    }
    #[test]
    fn avx_requires_cpu_and_os_state_for_every_dependent_feature() {
        for name in ["avx", "avx2", "fma", "f16c"] {
            assert!(all().supports(name));
            for xcr0 in [0, 2, 4] {
                let mut snapshot = all();
                snapshot.xcr0 = xcr0;
                assert!(!snapshot.supports(name), "{name} xcr0={xcr0}");
            }
            for bit in [26, 27, 28] {
                let mut snapshot = all();
                snapshot.leaf1[2] &= !(1 << bit);
                assert!(!snapshot.supports(name), "{name} CPUID bit {bit}");
            }
        }
        let mut snapshot = all();
        snapshot.xcr0 = 0;
        assert!(snapshot.supports("bmi2"));
        assert!(snapshot.supports("aes"));
    }
    #[test]
    fn absent_leaves_and_unset_bits_do_not_grant_capabilities() {
        for feature in FEATURES {
            assert!(all().supports(feature.name));
            let mut snapshot = all();
            if feature.leaf >= 0x8000_0000 {
                snapshot.extended_max = 0x8000_0000;
            } else {
                snapshot.basic_max = feature.leaf - 1;
            }
            assert!(
                !snapshot.supports(feature.name),
                "{} missing leaf",
                feature.name
            );
            let mut snapshot = all();
            let row = match feature.leaf {
                1 => &mut snapshot.leaf1,
                7 => &mut snapshot.leaf7,
                _ => &mut snapshot.extended,
            };
            let reg = feature.register.index();
            row[reg] &= !feature.mask;
            assert!(
                !snapshot.supports(feature.name),
                "{} missing bit",
                feature.name
            );
        }
        assert_eq!(lookup("avx512f").unwrap().state, VectorState::Avx512);
        assert_eq!(lookup("avx512vl").unwrap().state, VectorState::Avx512);
        assert!(lookup("arbitrary").is_none());
    }
    #[test]
    fn foundation_and_extensions_require_every_vector_state_component() {
        for name in ["avx512f", "avx512vl", "avx512dq", "avx512bw", "avx512cd"] {
            assert!(all().supports(name));
            for bit in [1, 2, 5, 6, 7] {
                let mut snapshot = all();
                snapshot.xcr0 &= !(1 << bit);
                assert!(!snapshot.supports(name), "{name}: missing XCR0 bit {bit}");
            }
            for bit in [26, 27, 28] {
                let mut snapshot = all();
                snapshot.leaf1[2] &= !(1 << bit);
                assert!(
                    !snapshot.supports(name),
                    "{name}: missing CPUID.1 ECX bit {bit}"
                );
            }
            let mut snapshot = all();
            snapshot.xcr0 = 6;
            assert!(snapshot.supports("avx2"));
            assert!(
                !snapshot.supports(name),
                "AVX state alone cannot grant AVX-512"
            );
        }
        let mut snapshot = all();
        snapshot.leaf7[1] &= !(1 << 16);
        assert!(!snapshot.supports("avx512f"));
        for name in ["avx512vl", "avx512dq", "avx512bw", "avx512cd"] {
            assert!(!snapshot.supports(name), "{name} also requires foundation");
        }
        let mut snapshot = all();
        snapshot.leaf7[1] &= !(1 << 31);
        assert!(snapshot.supports("avx512f"));
        assert!(!snapshot.supports("avx512vl"));
    }
    #[test]
    fn avx512_extension_bits_are_independent() {
        let extensions = [
            ("avx512vl", 31),
            ("avx512dq", 17),
            ("avx512bw", 30),
            ("avx512cd", 28),
        ];
        for (name, bit) in extensions {
            assert_eq!(lookup(name).unwrap().state, VectorState::Avx512);
            let mut snapshot = all();
            snapshot.leaf7[1] = (1 << 16) | (1 << bit);
            assert!(snapshot.supports("avx512f"));
            assert!(snapshot.supports(name), "{name}");
            for (other, _) in extensions {
                assert_eq!(
                    snapshot.supports(other),
                    other == name,
                    "{name} must not imply {other}"
                );
            }
            snapshot.leaf7[1] = 1 << 16;
            assert!(!snapshot.supports(name), "{name}: missing own bit {bit}");
            assert!(snapshot.supports("avx512f"));
            snapshot.leaf7[1] = 1 << bit;
            assert!(!snapshot.supports(name), "{name}: missing foundation bit");
        }
    }
}
