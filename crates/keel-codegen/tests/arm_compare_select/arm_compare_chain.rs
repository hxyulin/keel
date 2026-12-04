//! Comparisons joined by AND and OR run as one CMP and conditional compares.
use super::*;

const FUSED: [&str; 3] = ["\tccmp\t", "\tccmn\t", "\tfccmp\t"];

fn full(source: &str) -> String {
    compile(
        source,
        SelectionTier::Full,
        AllocationTier::Full,
        &keel_codegen::aarch64::REGISTERS,
    )
    .0
}

fn chained(text: &str) -> usize {
    FUSED.iter().map(|op| text.matches(op).count()).sum()
}

#[test]
fn a_chain_needs_private_comparisons_in_one_block_without_calls() {
    let source = "decl @poll()
func @f(i64,i64,ptr)->i64 cc(c) {
block0(v0:i64,v1:i64,v2:ptr):
 v3 = iconst.i64 10
 v4 = icmp.ult v0,v3
 GAP
 v5 = icmp.ult v1,v3
 v6 = and v4,v5
 brif v6,block1,block2
block1:
 return v0
block2:
 return v1
}";
    let text = full(&source.replace("GAP", ""));
    assert_eq!(chained(&text), 1, "{text}");
    assert!(!text.contains("\tcset\t"), "{text}");
    for (from, to) in [
        // Another use of a comparison, or of the result.
        ("GAP", "store v4,v2"),
        (" brif v6", " store v5,v2\n brif v6"),
        ("GAP", "call @poll()"),
        ("GAP", "jump block3\nblock3:"),
        // A value that is not a comparison can be more than 0 or 1.
        ("icmp.ult v1,v3", "load.i8 v2"),
    ] {
        let text = full(&source.replace(from, to).replace("GAP", ""));
        assert_eq!(chained(&text), 0, "{to}: {text}");
    }
    // The flags are live past the comparisons in inline assembly.
    let asm = "v7 = asm \"cset %w0, eq\", \"=r\"() -> i32\n";
    assert_eq!(chained(&full(&source.replace("GAP", asm))), 0);
}

/// Compares chains with C for narrow values under unrelated upper bits, both
/// signednesses, every kind of constant, and NaN.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
fn native_chains_match_c() {
    use super::native_oracle::PreparedOracle;
    let operators = ["==", "!=", "<", "<=", ">", ">=", "<", "<=", ">", ">="];
    let constants = [
        0,
        1,
        5,
        31,
        32,
        127,
        128,
        255,
        4095,
        4096,
        -1,
        -31,
        -32,
        -128,
        0x1234_5678,
    ];
    let floats = [
        ("eq", "x == y"),
        ("ne", "x != y"),
        ("lt", "x < y"),
        ("le", "x <= y"),
        ("gt", "x > y"),
        ("ge", "x >= y"),
        ("ord", "x == x && y == y"),
        ("uno", "x != x || y != y"),
    ];
    let mut random = 1u64;
    let mut pick = move |n: usize| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        (random >> 8) as usize % n
    };
    let (mut ir, mut declarations, mut checks) = (String::new(), String::new(), String::new());
    for case in 0..600 {
        let (mut body, mut expected) = (String::new(), String::new());
        let links = 2 + pick(3);
        for link in 0..links {
            let v = 10 + 10 * link;
            let test = if pick(5) == 0 {
                let (cc, test) = floats[pick(floats.len())];
                body += &format!(" v{v} = fcmp.{cc} v2,v3\n");
                test.to_string()
            } else {
                let bits = [8, 16, 32, 64][pick(4)];
                let at = pick(10);
                let sign = if (2..6).contains(&at) { "" } else { "u" };
                let cast = format!("({sign}int{bits}_t)");
                for (i, from) in [(1, 0), (2, 1)] {
                    body += &if bits == 64 {
                        format!(" v{} = iadd v{from},v4\n", v + i)
                    } else {
                        format!(" v{} = trunc.i{bits} v{from}\n", v + i)
                    };
                }
                let right = if pick(3) == 0 {
                    format!("{cast}b")
                } else {
                    let k = constants[pick(constants.len())];
                    body += &format!(" v{} = iconst.i{bits} {k}\n", v + 2);
                    format!("{cast}{k}ll")
                };
                body = body.replace(
                    &format!(" v{} = trunc.i{bits} v1\n v{} = iconst", v + 2, v + 2),
                    &format!(" v{} = iconst", v + 2),
                );
                body = body.replace(
                    &format!(" v{} = iadd v1,v4\n v{} = iconst", v + 2, v + 2),
                    &format!(" v{} = iconst", v + 2),
                );
                body += &format!(" v{v} = icmp.{} v{},v{}\n", CCS[at], v + 1, v + 2);
                format!("{cast}a {} {right}", operators[at])
            };
            if link == 0 {
                expected = format!("({test})");
                continue;
            }
            // XOR cannot be part of a chain.
            let (op, c) = [("and", "&"), ("or", "|"), ("xor", "^")][pick(7) / 3];
            let previous = if link == 1 { 10 } else { 10 * link + 5 };
            // Either side can hold the rest of the chain.
            let args = if pick(2) == 0 {
                format!("v{previous},v{v}")
            } else {
                format!("v{v},v{previous}")
            };
            body += &format!(" v{} = {op} {args}\n", v + 5);
            expected = format!("({expected} {c} ({test}))");
        }
        let result = 10 * links + 5;
        let end = match pick(3) {
            0 => format!(" v5 = uext.i64 v{result}\n return v5\n"),
            1 => format!(" v5 = iconst.i64 1\n v6 = select v{result},v5,v4\n return v6\n"),
            _ => format!(
                " brif v{result},block1,block2\nblock1:\n v5 = iconst.i64 1\n return v5\nblock2:\n return v4\n"
            ),
        };
        ir += &format!(
            "func @f{case}(i64,i64,f64,f64)->i64 cc(c) {{\nblock0(v0:i64,v1:i64,v2:f64,v3:f64):\n v4 = iconst.i64 0\n{body}{end}}}\n"
        );
        declarations += &format!("uint64_t f{case}(uint64_t,uint64_t,double,double);\n");
        checks +=
            &format!("if(f{case}(a,b,x,y)!=(uint64_t){expected}){{puts(\"f{case}\");return 1;}}\n");
    }
    let oracle = format!(
        "#include <stdint.h>\n#include <stdio.h>\n#include <math.h>\n{declarations}
int main(void) {{
 uint64_t ks[]={{0,1,5,31,32,127,128,255,256,4095,4096,32768,65535,0x12345678,0x80000000,0xffffffff,0x7fffffffffffffff,0x8000000000000000,-1,-5,-31,-32,-128,0xabcdef0000000005,0xffffffff00000080}};
 double ds[]={{0,-0.0,1,-1,NAN}};
 int n=sizeof ks/sizeof*ks;
 for(int i=0;i<n;i++) for(int j=0;j<n;j++) for(int k=0;k<25;k+=1+(i+j)%3) {{
  uint64_t a=ks[i],b=ks[j]; double x=ds[k/5],y=ds[k%5];
{checks} }}
 return 0;
}}"
    );
    let oracle = PreparedOracle::new("arm-compare-chain", &oracle, &["-O1", "-w"]);
    for pools in [&EMPTY, &ONE, &keel_codegen::aarch64::REGISTERS] {
        let (text, object, _) = compile(&ir, SelectionTier::Full, AllocationTier::Full, pools);
        assert!(chained(&text) > 600, "{}", chained(&text));
        oracle.run(&object, "compare chains");
    }
}
