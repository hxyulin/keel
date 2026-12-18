//! UBFX covers must publish their only leaf before allocation.
use crate::codegen::{Case, EMPTY};
use keel_codegen::{
    SelectionTier,
    regalloc::{AllocationTier, Pools},
};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::native_oracle;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use native_oracle::PreparedOracle;

fn source(bits: u32, shift: i64, mask: i64, left: bool, shared: bool) -> String {
    let args = if left { "v3, v2" } else { "v2, v3" };
    let tail = if shared {
        "v5 = xor v4, v2\nreturn v5"
    } else {
        "return v4"
    };
    // USHR and masking produce unsigned narrow results.
    let result_attr = if bits < 32 { " uext" } else { "" };
    format!(
        "func @f(i{bits}) -> i{bits}{result_attr} {{\nblock0(v0: i{bits}):\n v1 = iconst.i{bits} {shift}\n v2 = ushr v0, v1\n v3 = iconst.i{bits} {mask}\n v4 = and {args}\n {tail}\n}}"
    )
}

fn compile(
    src: &str,
    tier: SelectionTier,
    allocation: AllocationTier,
    pools: &Pools,
) -> (String, Vec<u8>) {
    let module = crate::codegen::parse(src);
    let out = Case::aarch64(&module)
        .selector(&tier)
        .allocator(&allocation)
        .pools(pools)
        .compile();
    (out.text, out.object)
}

#[test]
fn modulo_shift_fields_and_spills_have_native_text_parity() {
    for bits in [32u32, 64] {
        for shift in [0i64, 7, -1, i64::from(bits), i64::from(bits) + 7] {
            let lsb = shift as u64 & u64::from(bits - 1);
            let width = 8u64.min(u64::from(bits) - lsb);
            for left in [false, true] {
                let src = source(bits, shift, ((1u64 << width) - 1) as i64, left, false);
                for (tier, allocation, pools) in crate::codegen::matrix(
                    &[SelectionTier::Baseline, SelectionTier::Full],
                    &[&EMPTY, &keel_codegen::aarch64::REGISTERS],
                ) {
                    let (text, _) = compile(&src, tier, allocation, pools);
                    assert_eq!(
                        text.contains("\tubfx\t"),
                        matches!(tier, SelectionTier::Full),
                        "{text}"
                    );
                    if matches!(tier, SelectionTier::Full) {
                        assert!(text.contains(&format!("#{lsb}, #{width}")), "{text}");
                        assert!(!text.contains("\tlsr\t"), "{text}");
                    }
                }
            }
        }
    }
}

#[test]
fn shared_producers_nonruns_zero_allones_and_overlong_fields_fall_back() {
    for bits in [32u32, 64] {
        for (shift, mask, shared) in [
            (7, 255, true),
            (7, 0, false),
            (7, -1, false),
            (7, 0x55, false),
            (i64::from(bits) - 4, 255, false),
        ] {
            let (text, _) = compile(
                &source(bits, shift, mask, false, shared),
                SelectionTier::Full,
                AllocationTier::Full,
                &EMPTY,
            );
            assert!(!text.contains("\tubfx\t"), "{text}");
            assert!(text.contains("\tlsr\t"), "{text}");
        }
    }
}

#[test]
fn typed_mask_normalization_and_shared_mask_preserve_their_uses() {
    let src =
        source(32, 7, 0x1000000ff, false, false).replace("return v4", "v5 = xor v4, v3\nreturn v5");
    let (text, _) = compile(&src, SelectionTier::Full, AllocationTier::Full, &EMPTY);
    assert!(
        text.contains("\tubfx\t") && text.contains("#7, #8"),
        "{text}"
    );
    // The mask's XOR use remains independently encoded or materialized.
    assert!(text.contains("\teor\t"), "{text}");
    for bits in [8, 16] {
        let (text, _) = compile(
            &source(bits, 2, 7, false, false),
            SelectionTier::Full,
            AllocationTier::Full,
            &EMPTY,
        );
        assert!(!text.contains("\tubfx\t"), "{text}");
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn native_extraction_matches_independent_bits_with_spills() {
    let mut ir = String::new();
    let mut c = String::from("#include <stdint.h>\n");
    let mut main = String::from("int main(void) {\n");
    let mut case = 0;
    for bits in [32u32, 64] {
        for shift in [0i64, 7, -1, i64::from(bits) + 7] {
            let lsb = shift as u32 & (bits - 1);
            let width = 8.min(bits - lsb);
            let mask = (1u64 << width) - 1;
            case += 1;
            let name = format!("f{case}");
            let mut src =
                source(bits, shift, mask as i64, false, false).replace("@f(", &format!("@{name}("));
            if bits == 32 {
                // Truncation can leave dirty high bits in a 64-bit stack home.
                // The selected extraction must read the W execution width.
                src = src
                    .replace(&format!("func @{name}(i32)"), &format!("func @{name}(i64)"))
                    .replace("block0(v0: i32):", "block0(v10: i64):\n v0 = trunc.i32 v10");
            }
            ir += &src;
            ir += "\n";
            c += &format!("extern uint{bits}_t {name}(uint64_t);\n");
            main += &format!(
                " {{\n uint64_t x=0x123456789abcdef0ULL;\n for(int i=0;i<1000;i++) {{\n x^=x<<13;x^=x>>7;x^=x<<17;\n uint{bits}_t input=(uint{bits}_t)x;\n if({name}(x)!=((input >> {lsb}) & UINT64_C({mask}))) return {case};\n }}\n }}\n"
            );
        }
    }
    // Keep the low input live after the insert so the result may take
    // the source register. Exercise the same case with both inputs spilled.
    ir += "func @insert(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = iconst.i64 8796093022207
 v3 = and v1, v2
 v4 = iconst.i64 43
 v5 = shl v0, v4
 v6 = or v3, v5
 v7 = iadd v6, v1
 return v7
}
";
    c += "extern uint64_t insert(uint64_t,uint64_t);\n";
    main += "uint64_t x=0x987654321abcdef0ULL, y=0xfedcba9876543210ULL;\n
             if(insert(x,y)!=(((x<<43)|(y&((1ULL<<43)-1)))+y)) return 9;\n";
    c += &main;
    c += "return 0;\n}\n";
    // One image per allocation and pool runs all bitfield operations.
    let oracle = PreparedOracle::new("arm-ubfx", &c, &["-O2"]);
    for allocation in [AllocationTier::Fast, AllocationTier::Full] {
        for (pool, pools) in [
            ("empty", &EMPTY),
            ("normal", &keel_codegen::aarch64::REGISTERS),
        ] {
            let (_, object) = compile(&ir, SelectionTier::Full, allocation, pools);
            oracle.run(&object, &format!("{allocation:?} {pool}"));
        }
    }
}

#[test]
fn insert_high_bits_preserves_the_low_field() {
    for (bits, shift) in [(32, 7), (64, 43)] {
        for delta in [0, 1] {
            let mask = (1u64 << shift) - 1 + delta;
            let src = format!(
                "func @f(i{bits}, i{bits}) -> i{bits} {{
block0(v0: i{bits}, v1: i{bits}):
 v2 = iconst.i{bits} {mask}
 v3 = and v0, v2
 v4 = iconst.i{bits} {shift}
 v5 = shl v1, v4
 v6 = or v5, v3
 return v6
}}"
            );
            for (tier, allocation, pools) in crate::codegen::matrix(
                &[SelectionTier::Baseline, SelectionTier::Full],
                &[&EMPTY, &keel_codegen::aarch64::REGISTERS],
            ) {
                let (text, _) = compile(&src, tier, allocation, pools);
                assert_eq!(
                    text.contains("\tbfi\t"),
                    delta == 0 && matches!(tier, SelectionTier::Full),
                    "{text}"
                );
            }
        }
    }
}
