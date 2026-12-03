//! Compare/consumer fusion must preserve NaNs, operand lifetimes and spills.
use crate::codegen::{Case, EMPTY as SPILLED};
use keel_codegen::{
    SelectionTier,
    regalloc::{AllocationTier, Pools},
};
const ONE: Pools = Pools {
    caller_saved: &[7],
    ..SPILLED
};
fn compile(
    src: &str,
    selection: SelectionTier,
    allocation: AllocationTier,
    pools: &Pools,
) -> (String, Vec<u8>) {
    let m = crate::codegen::parse(src);
    let out = Case::x86(&m)
        .selector(&selection)
        .allocator(&allocation)
        .pools(pools)
        .compile();
    (out.text, out.object)
}
fn select(name: &str, ty: &str, cmp: &str, shared: bool) -> String {
    format!(
        "func @{name}({ty}, {ty}, i64, i64) -> i64 cc(c) {{
block0(v0: {ty}, v1: {ty}, v2: i64, v3: i64):
 v4 = {cmp} v0, v1
 v5 = select v4, v2, v3
 {}
}}",
        if shared {
            "v6 = uext.i64 v4\n v7 = xor v5, v6\n return v7"
        } else {
            "return v5"
        }
    )
}
#[test]
fn adjacent_single_use_compare_selects_keep_flags_without_boolean() {
    for ty in ["i8", "i16", "i32", "i64", "f32", "f64"] {
        let cmp = if ty.starts_with('f') {
            "fcmp.ne"
        } else {
            "icmp.slt"
        };
        for (sel, alloc, pools) in crate::codegen::matrix(
            &[SelectionTier::Trees, SelectionTier::Full],
            &[&SPILLED, &ONE, &keel_codegen::x86_64::REGISTERS],
        ) {
            let (text, _) = compile(&select("f", ty, cmp, false), sel, alloc, pools);
            assert!(text.contains("\tcmov"), "{text}");
            if ty.starts_with('i') {
                assert!(!text.contains("\tset"), "{text}");
            }
            assert!(!text.contains("\ttest\t"), "{text}");
        }
    }
}
#[test]
fn select_replaces_one_arm_in_the_result_register() {
    // Both orders: the loop value is the true arm or the false arm.
    for (arms, jump) in [("v7, v4", "l"), ("v4, v7", "ge")] {
        let src = format!(
            "func @f(ptr, i64, i64) -> i64 cc(c) {{
block0(v0: ptr, v1: i64, v2: i64):
 jump block1(v1, v2)
block1(v3: i64, v4: i64):
 v5 = iconst.i64 8
 v6 = ptradd v0, v3
 v7 = load.i64 v6
 v8 = icmp.slt v4, v7
 v9 = select v8, {arms}
 v10 = isub v3, v5
 brif v10, block1(v10, v9), block2
block2:
 return v9
}}"
        );
        let (text, _) = compile(
            &src,
            SelectionTier::Full,
            AllocationTier::Full,
            &keel_codegen::x86_64::REGISTERS,
        );
        let (_, after) = text.split_once("\tcmp\t").expect("a compare");
        let after: Vec<_> = after
            .lines()
            .skip(1)
            .map(str::trim)
            .filter(|l| !l.starts_with('#'))
            .collect();
        assert!(after[0].starts_with(&format!("cmov{jump}\t")), "{text}");
    }
}
#[test]
fn compare_select_crosses_integer_negation_without_materializing_boolean() {
    for ty in ["i32", "i64"] {
        let src = format!(
            "func @f({ty}) -> {ty} cc(c) {{
block0(v0: {ty}):
 v1 = iconst.{ty} 0
 v2 = icmp.slt v0, v1
 v3 = ineg v0
 v4 = select v2, v3, v0
 return v4
}}"
        );
        for (sel, alloc, pools) in crate::codegen::matrix(
            &[SelectionTier::Trees, SelectionTier::Full],
            &[&SPILLED, &ONE, &keel_codegen::x86_64::REGISTERS],
        ) {
            let (text, _) = compile(&src, sel, alloc, pools);
            assert!(text.contains("\tcmov"), "{text}");
            assert!(!text.contains("\tsetl\t"), "{text}");
            assert_eq!(text.matches("\ttest\t").count(), 1, "{text}");
        }
    }
}
#[test]
fn selects_share_one_compare_and_other_uses_keep_the_boolean() {
    let text = |src: &str| compile(src, SelectionTier::Full, AllocationTier::Full, &SPILLED).0;
    let shared = text(&select("f", "i64", "icmp.slt", true));
    assert!(shared.contains("\tsetl\t"), "{shared}");
    // A small definition between the compare and the select clobbers the
    // flags, so the compare moves down to the select.
    let delayed = text(&select("f", "i64", "icmp.slt", false).replace(
        " v5 = select v4, v2",
        " v9 = iadd v2, v3\n v5 = select v4, v9",
    ));
    assert!(!delayed.contains("\tsetl\t"), "{delayed}");
    let src = "func @f(i64, i64, i64, i64, ptr) cc(c) {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: ptr):
 v5 = icmp.slt v0, v1
 v6 = select v5, v2, v3
 store v6, v4
 v7 = select v5, v3, v2
 store v7, v4
 return
}";
    let pair = text(src);
    assert_eq!(pair.matches("\tcmp\t").count(), 1, "{pair}");
    assert_eq!(pair.matches("\tcmov").count(), 2, "{pair}");
    assert!(!pair.contains("\tset"), "{pair}");
    // The sum overwrites the flags.
    let split = text(&src.replace(
        " v7 = select v5, v3",
        " v8 = iadd v6, v3\n v7 = select v5, v8",
    ));
    assert!(split.contains("\tsetl\t"), "{split}");
}
#[test]
fn float_selects_use_min_max_or_a_mask() {
    for (ty, suffix) in [("f32", "ss"), ("f64", "sd")] {
        for (cond, arms, expected) in [
            ("lt", "v0, v1", "min"),
            ("gt", "v1, v0", "min"),
            ("gt", "v0, v1", "max"),
            ("lt", "v1, v0", "max"),
            // These pick another operand for equal zeros or a NaN.
            ("le", "v0, v1", "cmp"),
            ("ge", "v1, v0", "cmp"),
            ("eq", "v0, v1", "cmp"),
            ("lt", "v0, v2", "cmp"),
        ] {
            let source = format!(
                "func @f({ty}, {ty}, {ty}) -> {ty} cc(c) {{
block0(v0: {ty}, v1: {ty}, v2: {ty}):
 v3 = fcmp.{cond} v0, v1
 v4 = select v3, {arms}
 return v4
}}"
            );
            for pools in [&SPILLED, &keel_codegen::x86_64::REGISTERS] {
                let (text, _) = compile(&source, SelectionTier::Full, AllocationTier::Full, pools);
                assert!(text.contains(&format!("\t{expected}{suffix}\t")), "{text}");
                assert!(!text.contains("\tj"), "{text}");
                assert!(!text.contains("\tucomis"), "{text}");
            }
        }
    }
}
#[test]
fn compare_select_does_not_cross_effects_or_consume_shared_negated_condition() {
    for middle in ["v9 = load.i64 v4", "v9 = ineg v0"] {
        let shared = middle.contains("ineg");
        let src = format!(
            "func @f(i64, i64, i64, i64, ptr) -> i64 cc(c) {{
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: ptr):
 v5 = icmp.slt v0, v1
 {middle}
 v6 = select v5, v9, v3
 {}
}}",
            if shared {
                "v7 = uext.i64 v5\n v8 = xor v6, v7\n return v8"
            } else {
                "return v6"
            }
        );
        let (text, _) = compile(&src, SelectionTier::Full, AllocationTier::Full, &SPILLED);
        assert!(text.contains("\tsetl\t"), "{text}");
    }
}
#[test]
fn self_fp_comparisons_use_parity_and_general_eq_ne_avoid_renormalization() {
    for ty in ["f32", "f64"] {
        for cc in ["eq", "ne"] {
            for same in [false, true] {
                let src = format!(
                    "func @f({ty}, {ty}) -> i64 cc(c) {{\nblock0(v0: {ty}, v1: {ty}):\n v2 = fcmp.{cc} v0, {}\n v3 = uext.i64 v2\n return v3\n}}",
                    if same { "v0" } else { "v1" }
                );
                let (text, _) = compile(&src, SelectionTier::Full, AllocationTier::Full, &SPILLED);
                if same {
                    let expected = if cc == "eq" { "setnp" } else { "setp" };
                    assert!(text.contains(&format!("\t{expected}\t")), "{text}");
                    assert!(!text.contains("\ttest\t"), "{text}");
                } else {
                    assert_eq!(
                        text.matches("\tsetne\t").count(),
                        usize::from(cc == "ne"),
                        "{text}"
                    );
                }
            }
        }
    }
}
#[test]
fn memory_comparison_does_not_overwrite_staged_select_arm() {
    let src = "func @f(ptr, i64, i64, i64) -> i64 cc(c) {
block0(v0: ptr, v1: i64, v2: i64, v3: i64):
 v4 = load.i64 v0
 v5 = icmp.slt v1, v4
 v6 = select v5, v2, v3
 return v6
}";
    let (text, _) = compile(src, SelectionTier::Full, AllocationTier::Full, &SPILLED);
    assert!(text.contains("\tsetl\t"), "{text}");
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn native_comparisons_match_c_with_nan_signed_zero_spills_and_shared_conditions() {
    use std::{fs, process::Command};
    let mut ir = String::new();
    let mut c = String::from("#include <stdint.h>\n#include <math.h>\n#include <stdio.h>\n");
    let mut checks = String::new();
    let mut n = 0;
    for ty in ["i8", "i16", "i32", "i64", "f32", "f64"] {
        let width = ty[1..].parse::<u32>().unwrap();
        let float = ty.starts_with('f');
        let comparisons: &[(&str, &str)] = if float {
            &[
                ("eq", "a==b"),
                ("ne", "a!=b"),
                ("lt", "a<b"),
                ("le", "a<=b"),
                ("gt", "a>b"),
                ("ge", "a>=b"),
                ("ord", "!isunordered(a,b)"),
                ("uno", "isunordered(a,b)"),
            ]
        } else {
            &[
                ("eq", "a==b"),
                ("ne", "a!=b"),
                ("slt", "a<b"),
                ("sle", "a<=b"),
                ("sgt", "a>b"),
                ("sge", "a>=b"),
                ("ult", "ua<ub"),
                ("ule", "ua<=ub"),
                ("ugt", "ua>ub"),
                ("uge", "ua>=ub"),
            ]
        };
        let ct = if float {
            if width == 32 {
                "float".into()
            } else {
                "double".into()
            }
        } else {
            format!("int{width}_t")
        };
        for &(cc, expression) in comparisons {
            for shared in [false, true] {
                let name = format!("f{n}");
                n += 1;
                ir += &select(
                    &name,
                    ty,
                    &format!("{}.{cc}", if float { "fcmp" } else { "icmp" }),
                    shared,
                );
                c += &format!("extern uint64_t {name}({ct}, {ct}, uint64_t, uint64_t);\n");
                let setup = if float {
                    format!(
                        "const {ct} vals[]={{NAN,INFINITY,-INFINITY,0.0,-0.0,1.0,-1.0,1e-20,-1e20}}; for(unsigned i=0;i<9;i++) for(unsigned j=0;j<9;j++) {{ {ct} a=vals[i],b=vals[j];"
                    )
                } else {
                    format!(
                        "for(unsigned i=0;i<40;i++) for(unsigned j=0;j<40;j++) {{ {ct} a=({ct})(0x9e3779b97f4a7c15ULL*i),b=({ct})(0xa0761d6478bd642fULL*j); uint{width}_t ua=(uint{width}_t)a,ub=(uint{width}_t)b;"
                    )
                };
                checks += &format!(
                    "{{ {setup} uint64_t x=0x123456789abcdef0ULL+i,y=0xfedcba9876543210ULL-j; uint64_t e=({expression})?x:y; {} if({name}(a,b,x,y)!=e) {{ puts(\"{name}\"); return 1; }} }} }}\n",
                    if shared {
                        format!("e ^= !!({expression});")
                    } else {
                        String::new()
                    }
                );
                if !float && !shared {
                    let delayed = format!("delayed_{name}");
                    ir += &select(&delayed, ty, &format!("icmp.{cc}"), false).replace(
                        "v5 = select v4, v2, v3",
                        "v9 = ineg v2\n v5 = select v4, v9, v3",
                    );
                    c += &format!("extern uint64_t {delayed}({ct}, {ct}, uint64_t, uint64_t);\n");
                    checks += &format!(
                        "{{ {setup} uint64_t x=0x123456789abcdef0ULL+i,y=0xfedcba9876543210ULL-j; uint64_t e=({expression})?-x:y; if({delayed}(a,b,x,y)!=e) {{ puts(\"{delayed}\"); return 4; }} }} }}\n"
                    );
                }
            }
        }
    }
    for ty in ["f32", "f64"] {
        let ct = if ty == "f32" { "float" } else { "double" };
        for cc in ["eq", "ne"] {
            let name = format!("self_{ty}_{cc}");
            ir += &format!(
                "func @{name}({ty}) -> i64 cc(c) {{\nblock0(v0: {ty}):\n v1 = fcmp.{cc} v0, v0\n v2 = uext.i64 v1\n return v2\n}}\n"
            );
            c += &format!("extern uint64_t {name}({ct});\n");
            checks += &format!(
                "{{ {ct} vals[]={{NAN,INFINITY,-INFINITY,0.0,-0.0,1,-1}}; for(unsigned i=0;i<7;i++) if({name}(vals[i]) != (uint64_t)({}isnan(vals[i]))) return 2; }}\n",
                if cc == "eq" { "!" } else { "!!" }
            );
        }
    }
    for bits in [32, 64] {
        let name = format!("abs{bits}");
        ir += &format!(
            "func @{name}(i{bits}) -> i{bits} cc(c) {{
block0(v0: i{bits}):
 v1 = iconst.i{bits} 0
 v2 = icmp.slt v0, v1
 v3 = ineg v0
 v4 = select v2, v3, v0
 return v4
}}\n"
        );
        c += &format!("extern uint{bits}_t {name}(uint{bits}_t);\n");
        checks += &format!(
            "{{ const uint{bits}_t vals[]={{0,1,2,UINT{bits}_MAX,UINT{bits}_MAX-1,(uint{bits}_t)1<<({bits}-1),((uint{bits}_t)1<<({bits}-1))-1}}; for(unsigned i=0;i<7;i++) {{ uint{bits}_t x=vals[i],e=(x>>({bits}-1))?(uint{bits}_t)(0-x):x; if({name}(x)!=e) return 3; }} }}\n"
        );
    }
    c += &format!("int main(void) {{ {checks} return 0; }}");
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("compare-select-native");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("oracle.c"), c).unwrap();
    let out = Command::new("clang")
        .args(["-O2", "-c"])
        .arg(dir.join("oracle.c"))
        .arg("-o")
        .arg(dir.join("oracle.o"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    for (sel, alloc, pools) in crate::codegen::matrix(
        &[SelectionTier::Baseline, SelectionTier::Full],
        &[&SPILLED, &ONE, &keel_codegen::x86_64::REGISTERS],
    ) {
        let (_, obj) = compile(&ir, sel, alloc, pools);
        fs::write(dir.join("test.o"), obj).unwrap();
        let out = Command::new("clang")
            .arg(dir.join("oracle.o"))
            .arg(dir.join("test.o"))
            .arg("-o")
            .arg(dir.join("test"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let out = Command::new(dir.join("test")).output().unwrap();
        assert!(out.status.success(), "{sel:?} {alloc:?}: {out:?}");
    }
}
