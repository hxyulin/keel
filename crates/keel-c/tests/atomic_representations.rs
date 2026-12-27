use keel_ir::Target;
const SOURCE: &str = include_str!("programs/atomic_representations.c");
#[test]
fn representations_both_targets() {
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        for debug_info in [false, true] {
            for optimize in [false, true] {
                let mut m = keel_c::compile(
                    SOURCE,
                    "atomic.c",
                    keel_c::Options {
                        target,
                        debug_info,
                        ..Default::default()
                    },
                )
                .unwrap();
                keel_ir::verify_module(&m).unwrap();
                if optimize {
                    keel_opt::optimize(&mut m).unwrap();
                }
                keel_ir::verify_module(&m).unwrap();
                keel_codegen::compile(&m, target).unwrap();
                keel_codegen::compile_program(&m, target).unwrap();
            }
        }
    }
}
#[test]
fn unsupported_representations() {
    for src in [
        "struct S { long a, b; }; void f(struct S *p, struct S *q){__atomic_load(p,q,5);}",
        "struct __attribute__((aligned(32))) S { long x[4]; }; void f(struct S *p, struct S *q){__atomic_load(p,q,5);}",
        "void f(int *p){__atomic_load(p,5);}",
        "void f(void){__atomic_thread_fence(6);}",
        "void f(void){__c11_atomic_signal_fence(-1);}",
        "void f(_Atomic float *p){__c11_atomic_load(p,3);}",
        "void f(_Atomic float *p, float *e){__c11_atomic_compare_exchange_strong(p,e,1.0f,0,2);}",
        "void f(int *p,int *q){__atomic_compare_exchange(p,q,q,0,5,3);}",
        "_Atomic(struct { int x; }) a;",
        "struct S { char x[3]; }; void f(struct S *p, struct S *q){__atomic_load(p,q,5);}",
        "struct S { char x[8]; }; void f(struct S *p, struct S *q){__atomic_store(p,q,5);}",
        "struct __attribute__((packed)) S { char c; int x; }; void f(struct S *p, struct S *q){__atomic_exchange(p,q,q,5);}",
        "void f(int *p, short *q){__atomic_load(p,q,5);}",
        "void f(int *p, _Atomic int *q){__atomic_load(p,q,5);}",
        "void f(_Atomic int *p, _Atomic int *q){__c11_atomic_compare_exchange_strong(p,q,1,5,2);}",
        "struct __attribute__((packed)) S { char c; int x; }; void f(struct S *p, int *q){__atomic_load(&p->x,q,5);}",
    ] {
        assert!(
            keel_c::compile(src, "reject.c", Default::default()).is_err(),
            "{src}"
        );
    }
}
/// Each level has two members of the one before, so a walk over the members
/// would take 2^60 steps.
#[test]
fn atomic_members_are_found_in_deeply_nested_records() {
    for (bottom, aligned) in [("int", true), ("_Atomic int", false)] {
        let mut source = format!("union U0 {{ {bottom} x; }};");
        for i in 0..60 {
            source += &format!("union U{} {{ union U{i} a, b; }};", i + 1);
        }
        source += "struct __attribute__((packed)) S { char c; union U60 u; };";
        let result = keel_c::compile(&source, "nested.c", Default::default());
        assert_eq!(result.is_ok(), aligned, "{bottom}");
    }
}
#[test]
fn floating_operands_do_not_become_integers_first() {
    // 1 + -0.5 becomes 0, and 1 + (int)-0.5 is 1.
    for op in ["+=", "-=", "*=", "/="] {
        let m = keel_c::compile(
            &format!("_Atomic int a; void f(double x) {{ a {op} x; }}"),
            "floating.c",
            Default::default(),
        )
        .unwrap();
        let text = m.to_string();
        assert!(
            text.contains("atomic_cas") && !text.contains("rmw"),
            "{text}"
        );
    }
}
#[test]
fn sixteen_byte_atomics_need_cx16_on_x86() {
    use keel_codegen::{
        CodegenPipeline, SelectionTier,
        regalloc::AllocationTier,
        x86_features::{CpuLevel, FeatureSelector, Features},
    };
    let wide = "typedef struct __attribute__((aligned(16))) { long a, b; } Pair;\n\
                _Static_assert(__atomic_always_lock_free(16, 0), \"\");\n\
                _Atomic(__int128) counter;\n\
                __int128 add(void) { return counter += 1; }\n\
                int cas(unsigned __int128 *p, unsigned __int128 *e) { return __atomic_compare_exchange_n(p, e, 0, 1, 4, 2); }\n\
                void copy(Pair *p, Pair *q) { __atomic_load(p, q, 5); }\n";
    let compile = |src: &str, target, x86_baseline| {
        keel_c::compile(
            src,
            "wide.c",
            keel_c::Options {
                target,
                x86_baseline,
                ..Default::default()
            },
        )
    };
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        let m = compile(wide, target, None).unwrap();
        keel_ir::verify_module(&m).unwrap();
        keel_codegen::compile(&m, target).unwrap();
    }
    let v2 = Features::for_level(CpuLevel::V2);
    let m = compile(wide, Target::X86_64LinuxGnu, Some(v2)).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let selector = FeatureSelector {
        inner: &SelectionTier::Full,
        features: v2,
    };
    let pipeline = CodegenPipeline {
        selector: &selector,
        allocator: &AllocationTier::Full,
    };
    keel_codegen::compile_with_pipeline(&m, Target::X86_64LinuxGnu, &pipeline).unwrap();
    // Without CX16, 16-byte objects are not lock-free and each use names the option.
    let v1 = Some(Features::for_level(CpuLevel::V1));
    compile(
        "_Static_assert(!__atomic_always_lock_free(16, 0), \"\");",
        Target::X86_64LinuxGnu,
        v1,
    )
    .unwrap();
    for src in [
        "_Atomic(__int128) a;",
        "__int128 f(__int128 *p){return __atomic_load_n(p,5);}",
        "typedef struct __attribute__((aligned(16))) { long a, b; } Pair; void f(Pair *p, Pair *q){__atomic_load(p,q,5);}",
    ] {
        for baseline in [None, v1] {
            let error = compile(src, Target::X86_64LinuxGnu, baseline).unwrap_err();
            assert!(
                error
                    .message
                    .contains("`--cpu-level v2` or `--target-features cx16`"),
                "{src}: {}",
                error.message
            );
        }
    }
}

#[test]
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn native_arm64_matches_clang_with_and_without_optimization() {
    use std::process::Command;
    fn run(cmd: &mut Command) -> std::process::Output {
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{cmd:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
    let dir =
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("atomic-representations-native");
    std::fs::create_dir_all(&dir).unwrap();
    let src = SOURCE;
    let c = dir.join("atomic_representations.c");
    std::fs::write(&c, src).unwrap();
    let reference = dir.join("clang");
    run(Command::new("clang")
        .arg("-O0")
        .arg(&c)
        .arg("-o")
        .arg(&reference));
    let want = run(&mut Command::new(&reference));
    // run.rs::programs runs this fixture without debug info.
    let debug_info = true;
    for optimize in [false, true] {
        let opts = keel_c::Options {
            debug_info,
            ..Default::default()
        };
        let mut m = keel_c::compile(src, "atomic_representations.c", opts).unwrap();
        keel_ir::verify_module(&m).unwrap();
        if optimize {
            keel_opt::optimize(&mut m).unwrap();
        }
        keel_ir::verify_module(&m).unwrap();
        let asm = keel_codegen::compile(&m, opts.target).unwrap();
        let path = dir.join(format!("keel-{debug_info}-{optimize}"));
        let asm_path = path.with_extension("s");
        std::fs::write(&asm_path, asm).unwrap();
        run(Command::new("clang").arg(&asm_path).arg("-o").arg(&path));
        let got = run(&mut Command::new(path));
        assert_eq!(
            got.stdout, want.stdout,
            "debug={debug_info}, optimize={optimize}"
        );
    }
}

#[test]
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn native_mixed_clang_keel_contention() {
    use std::process::Command;
    fn run(cmd: &mut Command) -> std::process::Output {
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{cmd:?}: {} {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        out
    }
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("atomic-contention");
    std::fs::create_dir_all(&dir).unwrap();
    let driver = dir.join("driver.c");
    std::fs::write(&driver, include_str!("fixtures/atomic_stress_driver.c")).unwrap();
    for optimize in [false, true] {
        let mut m = keel_c::compile(
            include_str!("fixtures/atomic_stress.c"),
            "stress.c",
            Default::default(),
        )
        .unwrap();
        keel_ir::verify_module(&m).unwrap();
        if optimize {
            keel_opt::optimize(&mut m).unwrap();
        }
        keel_ir::verify_module(&m).unwrap();
        let asm = keel_codegen::compile(&m, Target::Aarch64AppleDarwin).unwrap();
        let path = dir.join(format!("stress-{optimize}"));
        let assembly = path.with_extension("s");
        std::fs::write(&assembly, asm).unwrap();
        run(Command::new("clang")
            .arg("-O2")
            .arg("-pthread")
            .arg(&assembly)
            .arg(&driver)
            .arg("-o")
            .arg(&path));
        for _ in 0..3 {
            assert_eq!(
                run(&mut Command::new(&path)).stdout,
                b"80000 80000 80000 80000 80000 80000\n"
            );
        }
    }
}

#[test]
fn volatile_expected_is_written_only_on_failure() {
    use keel_ir::InstData;
    let source = "int scalar(_Atomic float *p, volatile float *e) { return __c11_atomic_compare_exchange_strong(p,e,1.0f,4,2); }\n\
                  int generic(int *p, volatile int *e, int *d) { return __atomic_compare_exchange(p,e,d,0,4,2); }";
    for target in Target::NATIVE {
        let mut m = keel_c::compile(
            source,
            "volatile-cas.c",
            keel_c::Options {
                target,
                debug_info: false,
                ..Default::default()
            },
        )
        .unwrap();
        for optimize in [false, true] {
            if optimize {
                keel_opt::optimize(&mut m).unwrap();
            }
            keel_ir::verify_module(&m).unwrap();
            for f in &m.functions {
                let stores: Vec<_> = f
                    .layout_insts()
                    .filter_map(|(block, i)| match f.inst_data(i) {
                        InstData::Store { flags, .. } if flags.volatile => Some(block),
                        _ => None,
                    })
                    .collect();
                assert_eq!(stores.len(), 1);
                assert!(f.layout_insts().any(|(_, i)| matches!(f.inst_data(i), InstData::Load { flags, .. } if flags.volatile)));
                // Success bypasses the observable write; failure enters it.
                assert!(f.layout_insts().any(|(_, i)| matches!(f.inst_data(i), InstData::Brif { dests, .. } if dests[0].block != stores[0] && dests[1].block == stores[0])));
            }
            keel_codegen::compile(&m, target).unwrap();
        }
    }
}

fn clang_syntax(source: &str, target: Target, accepted: bool) {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let triple = match target {
        keel_ir::Target::Thumbv7emNoneEabi | keel_ir::Target::Wasm32UnknownUnknown => {
            panic!("native-only test target")
        }
        Target::Aarch64AppleDarwin => "arm64-apple-macos11",
        Target::Aarch64LinuxGnu => "aarch64-unknown-linux-gnu",
        Target::X86_64LinuxGnu => "x86_64-unknown-linux-gnu",
    };
    let mut child = Command::new("clang")
        .args([
            "-target",
            triple,
            "-std=gnu11",
            "-Werror=atomic-memory-ordering",
            "-Werror=incompatible-pointer-types-discards-qualifiers",
            "-x",
            "c",
            "-fsyntax-only",
            "-",
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.success(),
        accepted,
        "{source}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn scalar_builtin_families_and_writable_buffers_match_clang() {
    // GCC and clang before 23 reject floating `_n` loads, stores and
    // exchanges; clang 23 accepts them. Keel follows GCC.
    for source in [
        "float f(float *p){return __atomic_load_n(p,5);}",
        "void f(double *p){__atomic_store_n(p,1.0,5);}",
        "float f(float *p){return __atomic_exchange_n(p,1.0f,5);}",
    ] {
        for target in Target::NATIVE {
            let options = keel_c::Options {
                target,
                debug_info: false,
                ..Default::default()
            };
            assert!(
                keel_c::compile(source, "atomic-review.c", options).is_err(),
                "accepted {source}"
            );
        }
    }
    for source in [
        "int f(float *p,float *e){return __atomic_compare_exchange_n(p,e,1.0f,0,5,2);}",
        "float f(float *p){return __sync_val_compare_and_swap(p,0,1);}",
        "int f(int *p){return __c11_atomic_load(p,5);}",
        "typedef int V __attribute__((vector_size(16))); V f(V *p){return __atomic_load_n(p,5);}",
        "void f(const int *p,int *q){__atomic_store(p,q,5);}",
        "void f(int *p,const int *q){__atomic_load(p,q,5);}",
        "void f(int *p,int *q,const int *r){__atomic_exchange(p,q,r,5);}",
        "void f(int *p,const int *e,int *d){__atomic_compare_exchange(p,e,d,0,5,2);}",
        "void f(_Atomic float *p,const float *e){__c11_atomic_compare_exchange_strong(p,e,1,5,2);}",
        "void f(const _Atomic float *p){__c11_atomic_store(p,1.0f,5);}",
        "void f(const int *p){__atomic_clear(p,5);}",
        "void f(int *p){__atomic_clear(p,2);}",
        "void f(int *p){__atomic_clear(p,4);}",
        "void f(int *p){__atomic_test_and_set(p,9);}",
    ] {
        for target in Target::NATIVE {
            clang_syntax(source, target, false);
            assert!(
                keel_c::compile(
                    source,
                    "atomic-review.c",
                    keel_c::Options {
                        target,
                        debug_info: false,
                        ..Default::default()
                    }
                )
                .is_err(),
                "accepted {source}"
            );
        }
    }
    for source in [
        "float f(const _Atomic float *p){return __c11_atomic_load(p,2);}",
        "float f(_Atomic float *p,float *e){return __c11_atomic_compare_exchange_strong(p,e,1,5,2);}",
        "void f(const float *p,float *q){__atomic_load(p,q,2);}",
        "typedef struct { int x,y; } S __attribute__((aligned(8))); void f(S *p,S *q){__atomic_load(p,q,5);}",
        "void f(float *p,float *q,float *r){__atomic_store(p,q,3); __atomic_exchange(p,q,r,4); __atomic_compare_exchange(p,q,r,0,5,2);}",
        "int f(int *p){return __atomic_load_n(p,2);}",
        "typedef unsigned int I __attribute__((mode(HI))); I f(I *p){return __atomic_exchange_n(p,1,4);}",
        "void f(int *p){__atomic_clear(p,3); __atomic_test_and_set(p,2);}",
    ] {
        for target in Target::NATIVE {
            clang_syntax(source, target, true);
            let m = keel_c::compile(
                source,
                "atomic-review.c",
                keel_c::Options {
                    target,
                    debug_info: false,
                    ..Default::default()
                },
            )
            .unwrap();
            keel_ir::verify_module(&m).unwrap();
            keel_codegen::compile(&m, target).unwrap();
        }
    }
}

#[test]
fn under_aligned_pointer_aliases_fail_closed() {
    for source in [
        "typedef int I __attribute__((aligned(1))); void f(I *p,int *q){__atomic_load(p,q,5);}",
        "typedef int I __attribute__((aligned(1))); int f(I *p){return __atomic_load_n(p,5);}",
        "typedef _Atomic float F __attribute__((aligned(1))); float f(F *p){return __c11_atomic_load(p,5);}",
        "typedef _Atomic float F __attribute__((aligned(1))); float f(F *p){return *p;}",
        "typedef _Atomic float F __attribute__((aligned(1))); void f(F *p){*p=1.0f;}",
        "typedef _Atomic float F __attribute__((aligned(1))); void f(F *p){*p+=1.0f;}",
        "typedef _Atomic float F __attribute__((aligned(1))); void f(F *p){(*p)++;}",
    ] {
        for target in Target::NATIVE {
            let error = keel_c::compile(
                source,
                "atomic-review.c",
                keel_c::Options {
                    target,
                    debug_info: false,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(error.to_string().contains("aligned"), "{source}: {error}");
        }
    }
}

#[test]
fn generic_buffers_preserve_volatile_members() {
    use keel_ir::InstData;
    let source = "struct S { volatile int x; };\n\
        void load(struct S *p, struct S *out){__atomic_load(p,out,5);}\n\
        void store(struct S *p, struct S *in){__atomic_store(p,in,5);}\n\
        void exchange(struct S *p, struct S *in, struct S *out){__atomic_exchange(p,in,out,5);}\n\
        int cas(struct S *p, struct S *e, struct S *d){return __atomic_compare_exchange(p,e,d,0,5,2);}";
    for target in Target::NATIVE {
        clang_syntax(source, target, true);
        let mut m = keel_c::compile(
            source,
            "atomic-volatile-members.c",
            keel_c::Options {
                target,
                debug_info: false,
                ..Default::default()
            },
        )
        .unwrap();
        for optimize in [false, true] {
            if optimize {
                keel_opt::optimize(&mut m).unwrap();
            }
            keel_ir::verify_module(&m).unwrap();
            for f in &m.functions {
                let mut loads = 0;
                let mut stores = 0;
                for (_, i) in f.layout_insts() {
                    match f.inst_data(i) {
                        InstData::Load { flags, .. } => {
                            assert!(flags.volatile, "{}", f.name);
                            loads += 1;
                        }
                        InstData::Store { flags, .. } => {
                            assert!(flags.volatile, "{}", f.name);
                            stores += 1;
                        }
                        _ => {}
                    }
                }
                assert_eq!(
                    (loads, stores),
                    match f.name.as_str() {
                        "load" => (0, 1),
                        "store" => (1, 0),
                        "exchange" => (1, 1),
                        "cas" => (2, 1),
                        _ => unreachable!(),
                    }
                );
            }
            keel_codegen::compile(&m, target).unwrap();
        }
    }
}

/// `_Atomic _Bool` read-modify-writes store 0 or 1 and give the values plain
/// `_Bool` gives. Clang's `_Atomic _Bool` lowering stores other values, so the
/// reference is the same program with plain `_Bool`, built by Clang.
#[test]
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn native_atomic_bool_rmw_matches_plain_bool() {
    use std::process::Command;
    fn run(cmd: &mut Command) -> std::process::Output {
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{cmd:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
    const BODY: &str = r#"
extern int printf(const char *, ...);
static void show(QUAL _Bool *b, int v) {
    printf("%d %u\n", v, *(unsigned char *)b);
}
int main(void) {
    QUAL _Bool b;
    for (int start = 0; start < 2; start++) {
        b = start; show(&b, b++);
        b = start; show(&b, ++b);
        b = start; show(&b, b--);
        b = start; show(&b, --b);
        b = start; show(&b, b += 1);
        b = start; show(&b, b -= 1);
        b = start; show(&b, b += 256);
        b = start; show(&b, b -= 0.5);
        b = start; show(&b, b &= 2);
        b = start; show(&b, b |= 2);
        b = start; show(&b, b ^= 3);
    }
    return 0;
}
"#;
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("atomic-bool-rmw");
    std::fs::create_dir_all(&dir).unwrap();
    let plain = dir.join("plain.c");
    std::fs::write(&plain, BODY.replace("QUAL ", "")).unwrap();
    let reference = dir.join("clang");
    run(Command::new("clang").arg(&plain).arg("-o").arg(&reference));
    let want = run(&mut Command::new(&reference)).stdout;
    let src = BODY.replace("QUAL", "_Atomic");
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        for optimize in [false, true] {
            let opts = keel_c::Options {
                target,
                ..Default::default()
            };
            let mut m = keel_c::compile(&src, "atomic_bool.c", opts).unwrap();
            keel_ir::verify_module(&m).unwrap();
            if optimize {
                keel_opt::optimize(&mut m).unwrap();
            }
            keel_ir::verify_module(&m).unwrap();
            let asm = keel_codegen::compile(&m, target).unwrap();
            if target != Target::Aarch64AppleDarwin {
                continue;
            }
            let path = dir.join(format!("keel-{optimize}"));
            let asm_path = path.with_extension("s");
            std::fs::write(&asm_path, asm).unwrap();
            run(Command::new("clang").arg(&asm_path).arg("-o").arg(&path));
            let got = run(&mut Command::new(path)).stdout;
            assert_eq!(
                String::from_utf8_lossy(&got),
                String::from_utf8_lossy(&want),
                "optimize={optimize}"
            );
        }
    }
}

/// Compare-exchange passes both orders and the weak form to the IR, and
/// branches on the compare-and-swap's flag. A failure order that is not a
/// constant is seq_cst.
#[test]
fn compare_exchange_keeps_failure_order_and_weak_form() {
    use keel_ir::{InstData, Ordering};
    let source = "\
int weak_c11(_Atomic int *p, int *e) { return __c11_atomic_compare_exchange_weak(p, e, 1, 4, 2); }
int strong_c11(_Atomic int *p, int *e) { return __c11_atomic_compare_exchange_strong(p, e, 1, 3, 0); }
int weak_gcc(int *p, int *e) { return __atomic_compare_exchange_n(p, e, 1, 1, 5, 0); }
int runtime_weak(int *p, int *e, int w) { return __atomic_compare_exchange_n(p, e, 1, w, 2, 2); }
int generic(int *p, int *e, int *d) { return __atomic_compare_exchange(p, e, d, 1, 2, 1); }
int runtime_failure(int *p, int *e, int f) { return __atomic_compare_exchange_n(p, e, 1, 0, 5, f); }
int boolean(int *p) { return __sync_bool_compare_and_swap(p, 0, 1); }";
    let m = keel_c::compile(
        source,
        "cas-orders.c",
        keel_c::Options {
            debug_info: false,
            ..Default::default()
        },
    )
    .unwrap();
    use Ordering::*;
    for (name, want) in [
        ("weak_c11", (AcqRel, Acquire, true)),
        ("strong_c11", (Release, Relaxed, false)),
        ("weak_gcc", (SeqCst, Relaxed, true)),
        ("runtime_weak", (Acquire, Acquire, false)),
        ("generic", (Acquire, Acquire, true)),
        ("runtime_failure", (SeqCst, SeqCst, false)),
        ("boolean", (SeqCst, SeqCst, false)),
    ] {
        let f = m.functions.iter().find(|f| f.name == name).unwrap();
        let (cas, data) = f
            .layout_insts()
            .find_map(|(_, i)| match *f.inst_data(i) {
                InstData::AtomicCas {
                    success,
                    failure,
                    weak,
                    ..
                } => Some((i, (success, failure, weak))),
                _ => None,
            })
            .unwrap();
        assert_eq!(data, want, "{name}");
        // Nothing compares the old value with the expected one again.
        let flag = f.inst_results(cas)[1];
        assert!(
            !f.layout_insts()
                .any(|(_, i)| matches!(f.inst_data(i), InstData::Icmp { .. })),
            "{name}"
        );
        assert!(
            f.layout_insts().any(|(_, i)| {
                let mut uses = false;
                f.inst_data(i)
                    .for_each_operand(|v| uses |= f.resolve(v) == flag);
                uses
            }),
            "{name}"
        );
    }
}
