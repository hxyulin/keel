//! Bit fields read by shifts, and tests of a field or of a narrow sign.
use super::optimize;
use crate::support::execute;

fn agrees(source: &str, inputs: impl Iterator<Item = u64>) -> String {
    let (before, after) = optimize(source);
    for input in inputs {
        assert_eq!(
            execute(&before.functions[0], &[input]),
            execute(&after.functions[0], &[input]),
            "{input:#x}\n{source}\n{after}"
        );
    }
    after.to_string()
}

/// The field `(v0 << up) >> down` in v4.
fn field(bits: u32, op: &str, up: u32, down: u32) -> String {
    format!(
        "func @f(i{bits}) -> i32 {{
block0(v0: i{bits}):
 v1 = iconst.i{bits} {up}
 v2 = shl v0, v1
 v3 = iconst.i{bits} {down}
 v4 = {op} v2, v3
"
    )
}

#[test]
fn an_i8_field_keeps_its_value_and_its_tests() {
    for op in ["ushr", "sshr"] {
        for up in [0, 1, 4, 7] {
            for down in [0, 1, 3, 6, 7] {
                let read = field(8, op, up, down);
                agrees(&format!("{read} v5 = uext.i32 v4\n return v5\n}}"), 0..256);
                for (cc, k) in [
                    ("eq", 0),
                    ("ne", 0),
                    ("eq", 1),
                    ("ne", 3),
                    ("eq", -1),
                    ("slt", 0),
                    ("sge", 0),
                ] {
                    agrees(
                        &format!(
                            "{read} v5 = iconst.i8 {k}\n v6 = icmp.{cc} v4, v5\n v7 = uext.i32 v6\n return v7\n}}"
                        ),
                        0..256,
                    );
                    // The sign of an extended field.
                    agrees(
                        &format!(
                            "{read} v5 = sext.i32 v4\n v6 = iconst.i32 {k}\n v7 = icmp.{cc} v5, v6\n v8 = uext.i32 v7\n return v8\n}}"
                        ),
                        0..256,
                    );
                }
                for tail in [
                    " brif v4, block1, block2\nblock1:\n v5 = iconst.i32 7\n return v5\nblock2:\n v6 = iconst.i32 9\n return v6\n}",
                    " v5 = iconst.i32 7\n v6 = iconst.i32 9\n v7 = select v4, v5, v6\n return v7\n}",
                ] {
                    agrees(&format!("{read}{tail}"), 0..256);
                }
            }
        }
    }
}

#[test]
fn wide_fields_are_tested_in_place_when_the_mask_is_an_immediate() {
    let single_bits = |bits: u32| {
        (0..bits)
            .flat_map(|n| [1u64 << n, !(1u64 << n)])
            .chain([0, u64::MAX])
            .map(move |x| x & (u64::MAX >> (64 - bits)))
    };
    for (bits, up, down, in_place) in [
        (16, 10, 15, true),
        (32, 5, 29, true),
        (32, 0, 31, true),
        (64, 40, 61, true),
        (64, 33, 63, true),
        // Bits 31 and 40 need a constant of their own.
        (64, 32, 63, false),
        (64, 23, 63, false),
    ] {
        for (cc, k) in [("ne", 0), ("eq", 1)] {
            let text = agrees(
                &format!(
                    "{} v5 = iconst.i{bits} {k}\n v6 = icmp.{cc} v4, v5\n v7 = uext.i32 v6\n return v7\n}}",
                    field(bits, "ushr", up, down)
                ),
                single_bits(bits),
            );
            assert_eq!(!text.contains("shl"), in_place, "{text}");
        }
    }
}

#[test]
fn a_shared_field_is_not_read_twice() {
    let source = "func @f(i32) -> i32 {
block0(v0: i32):
 v1 = iconst.i32 5
 v2 = shl v0, v1
 v3 = iconst.i32 29
 v4 = ushr v2, v3
 v5 = iconst.i32 2
 v6 = icmp.eq v4, v5
 v7 = uext.i32 v6
 v8 = iadd v7, v4
 return v8
}";
    let text = agrees(source, (0..8).map(|n| n << 24 | 0x00ff_ffff));
    assert!(!text.contains("and "), "{text}");
}
