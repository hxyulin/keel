//! Constants of i8 and i16 operations are encoded in the instruction, and
//! results known to be zero-extended are not extended again.
use super::*;

fn extensions(text: &str) -> usize {
    ["\tuxtb\t", "\tuxth\t", "\tsxtb\t", "\tsxth\t"]
        .iter()
        .map(|op| text.matches(op).count())
        .sum()
}

#[test]
fn narrow_constants_need_no_register() {
    for (body, expected) in [
        ("v2 = iconst.i8 32\n v3 = or v1, v2", ["orr", "#0x20"]),
        // Only a mask with ones above bit 7 encodes.
        (
            "v2 = iconst.i8 -33\n v3 = and v1, v2",
            ["and", "#0xffffffdf"],
        ),
        ("v2 = iconst.i8 -65\n v3 = iadd v1, v2", ["sub", "#65"]),
        ("v2 = iconst.i8 -128\n v3 = icmp.eq v1, v2", ["cmp", "#128"]),
        (
            "v2 = iconst.i8 -128\n v3 = icmp.uge v1, v2",
            ["cmp", "#128"],
        ),
        ("v2 = iconst.i8 -5\n v3 = icmp.slt v1, v2", ["cmn", "#5"]),
        (
            "v2 = iconst.i8 2\n v4 = and v1, v2\n v5 = iconst.i8 0\n v3 = icmp.ne v4, v5",
            ["tst", "#2"],
        ),
    ] {
        let text = compile(
            &format!("func @f(ptr) cc(c) {{\nblock0(v0: ptr):\n v1 = load.i8 v0\n {body}\n store v3, v0\n return\n}}"),
            SelectionTier::Full,
            AllocationTier::Full,
            &keel_codegen::aarch64::REGISTERS,
        )
        .0;
        let [op, constant] = expected;
        assert!(
            text.lines()
                .any(|l| l.starts_with(&format!("\t{op}\t")) && l.ends_with(constant)),
            "{expected:?}: {text}"
        );
        assert!(
            !text.contains("\tmovz") && !text.contains("\tmovn"),
            "{text}"
        );
    }
}

#[test]
fn a_range_test_extends_unless_the_difference_decides_it() {
    for (subtracted, below, extends) in [(65, 26, 0), (65, 191, 0), (65, 192, 1), (-65, 26, 1)] {
        for load in ["load.i8 v0", "load.i8 v0\n v9 = iadd v1, v1"] {
            let dirty = load.contains("v9");
            let x = if dirty { "v9" } else { "v1" };
            let text = compile(
                &format!("func @f(ptr) cc(c) {{\nblock0(v0: ptr):\n v1 = {load}\n v2 = iconst.i8 {subtracted}\n v3 = isub {x}, v2\n v4 = iconst.i8 {}\n v5 = icmp.ult v3, v4\n store v5, v0\n return\n}}", below as u8 as i8),
                SelectionTier::Full,
                AllocationTier::Full,
                &keel_codegen::aarch64::REGISTERS,
            )
            .0;
            assert_eq!(extensions(&text), if dirty { 1 } else { extends }, "{text}");
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
fn native_narrow_expressions_match_c() {
    use super::native_oracle::PreparedOracle;
    let operators = ["==", "!=", "<", "<=", ">", ">=", "<", "<=", ">", ">="];
    let mut random = 7u64;
    let mut pick = move |n: usize| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        (random >> 8) as usize % n
    };
    let (mut ir, mut declarations, mut checks) = (String::new(), String::new(), String::new());
    for case in 0..1500 {
        let bits = [8, 16][pick(2)];
        let mut constant = || -> i64 {
            let k = match pick(4) {
                0 => [0, 1, -1, 127, -128, 32, -33, 64][pick(8)],
                1 => 1 << pick(bits),
                _ => pick(1 << bits) as i64,
            };
            if bits == 8 {
                k as i8 as i64
            } else {
                k as i16 as i64
            }
        };
        let consts = [constant(), constant(), constant(), constant()];
        let c = format!("uint{bits}_t");
        // A truncation leaves bits above the width, and a load clears them.
        let (mut body, clean) = (String::new(), pick(2) == 0);
        body += &format!(" v2 = trunc.i{bits} v0\n v3 = trunc.i{bits} v1\n");
        let (mut value, mut other) = ("v2".to_string(), "v3".to_string());
        if clean {
            body += &format!(
                " v4 = stack_addr ss0\n store v2, v4\n v5 = load.i{bits} v4\n store v3, v4\n v6 = load.i{bits} v4\n"
            );
            (value, other) = ("v5".into(), "v6".into());
        }
        let mut expected = format!("({c})a");
        for (step, k) in consts.iter().enumerate().take(pick(4)) {
            let v = 10 + 2 * step;
            let (op, sign) = [
                ("iadd", "+"),
                ("isub", "-"),
                ("and", "&"),
                ("or", "|"),
                ("xor", "^"),
            ][pick(5)];
            let (right, operand) = if pick(4) == 0 {
                (other.clone(), format!("({c})b"))
            } else {
                body += &format!(" v{} = iconst.i{bits} {}\n", v + 1, k);
                (format!("v{}", v + 1), format!("({c}){}", k))
            };
            body += &format!(" v{v} = {op} {value}, {right}\n");
            expected = format!("({c})({expected} {sign} {operand})");
            value = format!("v{v}");
        }
        if pick(5) == 0 {
            body += &format!(" v40 = uext.i64 {value}\n return v40\n");
        } else {
            let at = pick(10);
            let sign = if (2..6).contains(&at) { "" } else { "u" };
            let k = if at < 2 && pick(2) == 0 { 0 } else { consts[3] };
            body += &format!(
                " v30 = iconst.i{bits} {k}\n v31 = icmp.{} {value}, v30\n",
                CCS[at]
            );
            expected = format!(
                "(({sign}int{bits}_t){expected} {} ({sign}int{bits}_t){k})",
                operators[at]
            );
            body += match pick(3) {
                0 => " v40 = uext.i64 v31\n return v40\n",
                1 => {
                    " v41 = iconst.i64 1\n v42 = iconst.i64 0\n v40 = select v31, v41, v42\n return v40\n"
                }
                _ => {
                    " brif v31, block1, block2\nblock1:\n v41 = iconst.i64 1\n return v41\nblock2:\n v42 = iconst.i64 0\n return v42\n"
                }
            };
        }
        ir += &format!(
            "func @f{case}(i64, i64) -> i64 cc(c) {{\n ss0 = stack_slot 8, align 8\nblock0(v0: i64, v1: i64):\n{body}}}\n"
        );
        declarations += &format!("uint64_t f{case}(uint64_t, uint64_t);\n");
        checks += &format!(
            "if (f{case}(a, b) != (uint64_t){expected}) {{ printf(\"f{case} %llx %llx\\n\", a, b); return 1; }}\n"
        );
    }
    let oracle = format!(
        "#include <stdint.h>\n#include <stdio.h>\n{declarations}
int main(void) {{
 for (unsigned long long i = 0; i < 2048; i++) {{
  unsigned long long a = i < 256 ? i | 0xabcdef5500 : i * 0x9e3779b97f4a7c15, b = ~a * 0x2545f4914f6cdd1d;
{checks} }}
 return 0;
}}"
    );
    let oracle = PreparedOracle::new("arm-narrow-constants", &oracle, &["-O0", "-w"]);
    for selection in [SelectionTier::Baseline, SelectionTier::Full] {
        for pools in [&EMPTY, &keel_codegen::aarch64::REGISTERS] {
            let (_, object, _) = compile(&ir, selection, AllocationTier::Full, pools);
            oracle.run(&object, "narrow constants");
        }
    }
}
