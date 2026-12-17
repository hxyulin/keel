//! Copies of a branch edge that run before the branch.
use crate::native_oracle::PreparedOracle;
use keel_codegen::regalloc::{AllocationTier, CallSiteAllocator};
use keel_codegen::{CodegenPipeline, EmissionOptions, Request, SelectionTier, Target};

/// Each loop passes `a <- b, b <- a + b` back to its header.
const SOURCE: &str = "decl @step(i64) -> i64
func @after(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0, v1, v2)
block1(v3: i64, v4: i64, v5: i64):
    v6 = iadd v3, v4
    v7 = iconst.i64 1
    v8 = isub v5, v7
    v9 = icmp.ugt v5, v7
    brif v9, block1(v4, v6, v8), block2
block2:
    v10 = imul v6, v6
    return v10
}
func @before(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0, v1)
block1(v3: i64, v4: i64):
    v5 = iadd v3, v4
    v6 = icmp.ult v5, v2
    brif v6, block1(v4, v5), block2
block2:
    v7 = imul v5, v5
    return v7
}
func @untouched_test(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0, v1, v2)
block1(v3: i64, v4: i64, v5: i64):
    v6 = iadd v3, v4
    v7 = iconst.i64 1
    v8 = isub v5, v7
    brif v8, block1(v4, v6, v8), block2
block2:
    v9 = imul v6, v6
    return v9
}
func @read_by_exit(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0, v1, v2)
block1(v3: i64, v4: i64, v5: i64):
    v6 = iadd v3, v4
    v7 = iconst.i64 1
    v8 = isub v5, v7
    v9 = icmp.ugt v5, v7
    brif v9, block1(v4, v6, v8), block2
block2:
    v10 = imul v3, v4
    return v10
}
func @passed_to_exit(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0, v1, v2)
block1(v3: i64, v4: i64, v5: i64):
    v6 = iadd v3, v4
    v7 = iconst.i64 1
    v8 = isub v5, v7
    v9 = icmp.ugt v5, v7
    brif v9, block1(v4, v6, v8), block2(v3)
block2(v10: i64):
    return v10
}
func @tested(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0, v1, v2)
block1(v3: i64, v4: i64, v5: i64):
    v6 = iadd v3, v4
    v7 = ushr v5, v6
    brif v4, block1(v7, v3, v6), block2
block2:
    return v6
}
func @renamed(i64, i64, i64) -> i64 {
    ss0 = stack_slot 8, align 8
block0(v0: i64, v1: i64, v2: i64):
    v3 = stack_addr ss0
    store v2, v3
    jump block1(v0, v1)
block1(v4: i64, v5: i64):
    v6 = call @step(v4)
    v7 = load.i64 v3
    v8 = iadd v6, v7
    v9 = ushr v8, v4
    store v9, v3
    brif v5, block1(v8, v9), block2
block2:
    return v8
}
";

const ORACLE: &str = r#"#include <stdint.h>
#include <stdio.h>
uint64_t after(uint64_t, uint64_t, uint64_t);
uint64_t before(uint64_t, uint64_t, uint64_t);
uint64_t untouched_test(uint64_t, uint64_t, uint64_t);
uint64_t read_by_exit(uint64_t, uint64_t, uint64_t);
uint64_t passed_to_exit(uint64_t, uint64_t, uint64_t);
uint64_t tested(uint64_t, uint64_t, uint64_t);
uint64_t renamed(uint64_t, uint64_t, uint64_t);
uint64_t step(uint64_t x) { return x + 1; }
int main(void) {
    for (uint64_t n = 1; n < 40; n++) {
        uint64_t a = 3, b = n, c = 0, last = 0, product = 0;
        for (uint64_t i = 0; i < n; i++) {
            last = a, product = a * b, c = a + b, a = b, b = c;
        }
        if (after(3, n, n) != c * c || untouched_test(3, n, n) != c * c
            || read_by_exit(3, n, n) != product || passed_to_exit(3, n, n) != last) {
            printf("loops %llu\n", (unsigned long long)n);
            return 1;
        }
        for (a = 3, b = n; (c = a + b) < n * 1000; a = b, b = c);
        if (before(3, n, n * 1000) != c * c) {
            printf("before %llu\n", (unsigned long long)n);
            return 1;
        }
        uint64_t x = n, y = 1, z = n * 12345;
        for (;;) {
            uint64_t sum = x + y, shifted = z >> (sum & 63);
            if (!y) {
                c = sum;
                break;
            }
            y = x, x = shifted, z = sum;
        }
        if (tested(n, 1, n * 12345) != c) {
            printf("tested %llu\n", (unsigned long long)n);
            return 1;
        }
        uint64_t kept = n * 12345;
        for (x = n, y = 1;; x = c, y = kept) {
            c = x + 1 + kept, kept = c >> (x & 63);
            if (!y) break;
        }
        if (renamed(n, 1, n * 12345) != c) {
            printf("renamed %llu\n", (unsigned long long)n);
            return 1;
        }
    }
    return 0;
}
"#;

fn emitted() -> (String, Vec<u8>) {
    let module = keel_ir::parse(SOURCE).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &CallSiteAllocator {
            base: AllocationTier::Bounded,
        },
    };
    let mut emission = EmissionOptions::default();
    emission.pressure_schedule = true;
    emission.place_blocks = true;
    let request = Request::new(Target::Aarch64AppleDarwin, pipeline).emission(emission);
    let text = request.text(&module).unwrap();
    let object =
        keel_asm::assemble_program_object(&request.program(&module).unwrap(), Default::default())
            .unwrap();
    assert_eq!(object, keel_asm::assemble_object(&text).unwrap());
    (text, object)
}

fn body<'a>(text: &'a str, name: &str) -> &'a str {
    let start = text.find(&format!("_{name}:")).unwrap();
    let end = text[start..].find("\tret").unwrap();
    &text[start..start + end]
}

#[test]
fn a_back_edge_copies_before_its_branch() {
    let (text, object) = emitted();
    // The compare of `after` reads a register that the copies write. The others
    // leave nothing between the test and the branch.
    for (name, sequence) in [
        ("after", ["\tcmp\t", "\tmov\t", "\tb.hi\t"]),
        ("before", ["\tmov\t", "\tcmp\t", "\tb.lo\t"]),
        ("untouched_test", ["\tsub\t", "\tmov\t", "\tcbnz\t"]),
    ] {
        let body = body(&text, name);
        assert!(!body.contains("\tb\t"), "{body}");
        let places = sequence.map(|instruction| body.rfind(instruction).unwrap());
        assert!(places.is_sorted(), "{body}");
    }
    // The exit reads a register that the copies write, or the branch tests it.
    // `renamed` folds the slot's address, so its frame renames the registers.
    for name in ["read_by_exit", "passed_to_exit", "tested", "renamed"] {
        let body = body(&text, name);
        assert!(body.contains("\tb\t"), "{body}");
    }
    PreparedOracle::new("early-copies", ORACLE, &["-O2"]).run(&object, "early copies");
}

#[test]
fn the_edge_to_the_next_block_falls_through_after_its_copies() {
    // Both edges need copies, and block1 comes next.
    let module = keel_ir::parse(
        "func @f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    brif v0, block1(v1), block3(v2)
block1(v3: i64):
    v4 = udiv v3, v2
    v5 = isub v4, v1
    brif v5, block1(v5), block2
block2:
    jump block3(v4)
block3(v6: i64):
    v7 = imul v6, v2
    v8 = xor v7, v1
    return v8
}",
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Bounded,
    };
    for target in [Target::X86_64LinuxGnu, Target::Aarch64LinuxGnu] {
        let text = Request::new(target, pipeline).text(&module).unwrap();
        let (_, pad) = text.split_once("_else:\n").unwrap();
        let (copies, _) = pad.split_once("f_block1:").unwrap();
        for jump in ["\tjmp\t", "\tb\t"] {
            assert!(!copies.contains(jump), "{text}");
        }
    }
}
