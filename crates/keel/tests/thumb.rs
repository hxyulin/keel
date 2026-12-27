use keel_test_support::TempDir;
use object::{Object, ObjectSection};
use std::{fs, process::Command};

const TARGET: &str = "thumbv7em-none-eabi";

fn invoke(dir: &TempDir, args: &[&str]) -> Result<String, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_keel"))
        .current_dir(dir.path())
        .args(args)
        .env("PATH", "")
        .output()
        .unwrap();
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).unwrap())
    } else {
        assert!(output.status.code().is_some(), "{args:?} crashed");
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(!message.contains("panicked"), "{message}");
        Err(message)
    }
}

#[test]
fn a_call_between_thumb_objects_runs_in_both_link_orders_without_host_tools() {
    let dir = TempDir::new("thumb-call");
    fs::write(
        dir.join("start.s"),
        r#"
        .syntax unified
        .thumb
        .global _start
        _start: movs r0, #0
                movs r1, #6
        loop:   bl accumulate
                subs r1, #1
                bne loop
                cmp r0, #21
                bne failed
                bkpt #0
        failed: bkpt #1
    "#,
    )
    .unwrap();
    fs::write(
        dir.join("add.s"),
        ".global accumulate\naccumulate: add r0, r1\nbx lr",
    )
    .unwrap();
    invoke(
        &dir,
        &[
            "asm",
            "--target",
            TARGET,
            "start.s",
            "add.s",
            "--out-dir",
            ".",
        ],
    )
    .unwrap();
    for (first, second, entry, target) in [
        ("start.o", "add.o", 0x0800_0001, 0x0800_0014),
        ("add.o", "start.o", 0x0800_0005, 0x0800_0000),
    ] {
        invoke(
            &dir,
            &["link", "--target", TARGET, first, second, "-o", "sum.elf"],
        )
        .unwrap();
        let image = fs::read(dir.join("sum.elf")).unwrap();
        let elf = object::File::parse(image.as_slice()).unwrap();
        assert_eq!(elf.entry(), entry);
        let listing = invoke(&dir, &["disasm", "sum.elf"]).unwrap();
        assert!(listing.contains(&format!("bl {target:#x}")), "{listing}");
        assert!(listing.contains("08 44        add r0, r1"), "{listing}");
        assert!(!listing.contains(".byte"), "{listing}");
        let output = invoke(&dir, &["emulate", "--max-steps", "35", "sum.elf"]).unwrap();
        assert!(
            output.contains(&format!("bkpt #0 at {:#010x} after 35 steps", entry + 15)),
            "{output}"
        );
        assert!(output.contains("r0=0x00000015 r1=0x00000000"), "{output}");
        assert!(output.contains("NZCV=0110"), "{output}");
        let err = invoke(&dir, &["emulate", "--max-steps", "34", "sum.elf"]).unwrap_err();
        assert!(err.contains("step limit"), "{err}");
    }
}

#[test]
fn unsupported_targets_and_broken_calls_do_not_create_outputs() {
    let dir = TempDir::new("thumb-options");
    fs::write(dir.join("start.s"), ".globl start\nstart: bl missing").unwrap();
    fs::write(dir.join("test.c"), "long long answer(void) { return 42; }").unwrap();
    for args in [
        ["cc", "--target", TARGET, "test.c", "-o", "output"].as_slice(),
        &[
            "asm", "--target", TARGET, "--cpu", "apple-m5", "start.s", "-o", "output",
        ],
        &[
            "asm",
            "--target",
            TARGET,
            "--x86-syntax",
            "att",
            "start.s",
            "-o",
            "output",
        ],
    ] {
        assert!(invoke(&dir, args).is_err(), "{args:?}");
        assert!(!dir.join("output").exists());
    }
    invoke(
        &dir,
        &[
            "asm",
            "--target=thumbv7em-none-eabi",
            "start.s",
            "-o",
            "start.o",
        ],
    )
    .unwrap();
    let err = invoke(
        &dir,
        &[
            "link", "--target", TARGET, "-e", "start", "start.o", "-o", "output",
        ],
    )
    .unwrap_err();
    assert!(err.contains("missing"), "{err}");
    assert!(!dir.join("output").exists());
    let err = invoke(&dir, &["emulate", "start.o"]).unwrap_err();
    assert!(err.contains("executable"), "{err}");
}

#[test]
fn a_loop_unsupported_instruction_or_bad_elf_stops_with_a_diagnostic() {
    let dir = TempDir::new("thumb-fault");
    for (body, expected) in [
        ("b main", "step limit"),
        (".inst.n 0xb650", "unsupported Thumb instruction"),
        (".inst.n 0xbf20", "waiting for an event"),
        (".inst.n 0xdefe", "UDF trap"),
        ("bx lr", "invalid Thumb target"),
        ("nop", "unmapped instruction"),
    ] {
        fs::write(dir.join("in.s"), format!(".global main\nmain: {body}")).unwrap();
        invoke(&dir, &["asm", "--target", TARGET, "in.s", "-o", "in.o"]).unwrap();
        invoke(
            &dir,
            &[
                "link", "--target", TARGET, "-e", "main", "in.o", "-o", "out",
            ],
        )
        .unwrap();
        let err = invoke(&dir, &["emulate", "--max-steps", "4", "out"]).unwrap_err();
        assert!(err.contains(expected), "{body}: {err}");
    }
    let image = fs::read(dir.join("out")).unwrap();
    let elf = object::File::parse(image.as_slice()).unwrap();
    let text = elf.section_by_name(".text").unwrap();
    assert_eq!(text.data().unwrap(), [0x00, 0xbf]);
    // Mutate the ELF32 entry, first segment flags and sizes independently.
    let phoff = u32::from_le_bytes(image[28..32].try_into().unwrap()) as usize;
    for (offset, value, expected) in [
        (24, 0x0800_0000_u32, "invalid Thumb target"),
        (24, 0x0800_0003, "outside the load segment"),
        (phoff + 24, 7, "read-execute"),
        (phoff + 20, 4, "read-execute"),
        (phoff + 4, 0xffff_fff0, "truncated Thumb segment"),
    ] {
        let mut malformed = image.clone();
        malformed[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        fs::write(dir.join("malformed"), malformed).unwrap();
        let err = invoke(&dir, &["emulate", "malformed"]).unwrap_err();
        assert!(err.contains(expected), "{err}");
    }
}

fn build_program(dir: &TempDir, source: &str, other: &str) {
    fs::write(
        dir.join("start.s"),
        ".global _start\n_start: movs r0, #6\nbl sum\nbkpt #0",
    )
    .unwrap();
    fs::write(dir.join("main.c"), source).unwrap();
    fs::write(dir.join("other.c"), other).unwrap();
    invoke(
        dir,
        &["asm", "--target", TARGET, "start.s", "-o", "start.o"],
    )
    .unwrap();
    invoke(dir, &["cc", "--target", TARGET, "-O0", "-c", "main.c"]).unwrap();
    invoke(
        dir,
        &[
            "cc",
            "--target=thumbv7em-none-eabi",
            "-S",
            "other.c",
            "-o",
            "other.s",
        ],
    )
    .unwrap();
    invoke(
        dir,
        &["asm", "--target", TARGET, "other.s", "-o", "other.o"],
    )
    .unwrap();
    invoke(
        dir,
        &[
            "link", "--target", TARGET, "start.o", "main.o", "other.o", "-o", "out",
        ],
    )
    .unwrap();
}

fn expect_result(dir: &TempDir, expected: u32) {
    let result = invoke(dir, &["emulate", "out"]).unwrap();
    assert!(result.contains("bkpt #0"), "{result}");
    assert!(
        result.contains(&format!("r0={expected:#010x} ")),
        "{result}"
    );
    assert!(result.contains("sp=0x20010000"), "{result}");
}

#[test]
fn c_calls_relocate_external_data_initialize_bss_and_carry_loop_values() {
    let dir = TempDir::new("thumb-data");
    build_program(
        &dir,
        r#"
        extern unsigned table[2];
        unsigned *bias = &table[1];
        unsigned total;
        unsigned add(unsigned, unsigned);
        unsigned sum(unsigned n) {
            unsigned value = 3 + total;
            while (n) { value = add(value, n); n--; }
            total = value + *bias;
            return total;
        }
    "#,
        "unsigned table[2] = {99, 5}; unsigned add(unsigned a, unsigned b) { return a + b; }",
    );
    expect_result(&dir, 29);
    let image = fs::read(dir.join("out")).unwrap();
    let phoff = u32::from_le_bytes(image[28..32].try_into().unwrap()) as usize;
    let rw = phoff + 32;
    for (offset, value, expected) in [
        (rw + 8, 0x2000_0004_u32, "read-write"),
        (rw + 24, 7, "read-write"),
        (rw + 20, 0, "read-write"),
        (rw + 20, 57345, "read-write"),
        (rw + 4, 0xffff_fff0, "truncated Thumb RAM"),
        (phoff + 8, 0x2000_0000, "read-execute"),
    ] {
        let mut malformed = image.clone();
        malformed[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        fs::write(dir.join("malformed"), malformed).unwrap();
        let err = invoke(&dir, &["emulate", "malformed"]).unwrap_err();
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn arm_c_types_recursion_stack_arguments_and_address_taken_locals_work_together() {
    let dir = TempDir::new("thumb-stack");
    build_program(
        &dir,
        r#"
        #include <stdint.h>
        #include <stddef.h>
        #if !defined(__thumb2__) || !defined(__ARM_ARCH_7EM__) || __STDC_HOSTED__ || defined(__wasm32__) || defined(__linux__)
        #error incorrect target
        #endif
        _Static_assert(sizeof(long)==4 && sizeof(void *)==4 && sizeof(size_t)==4, "ILP32");
        _Static_assert((char)-1 > 0 && (wchar_t)-1 > 0, "unsigned character types");
        _Static_assert(sizeof(long double)==8, "binary64");
        uint32_t fact(uint32_t a) { return a < 2 ? 1 : a * fact(a-1); }
        static void update(unsigned *p, unsigned n) { *p += n; }
        unsigned mix(unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned);
        unsigned sum(unsigned n) {
            unsigned x = fact(n);
            update(&x, 10);
            return mix(1,2,3,4,5,6,7,8) + x;
        }
    "#,
        r#"
        unsigned mix(unsigned a, unsigned b, unsigned c, unsigned d,
                     unsigned e, unsigned f, unsigned g, unsigned h) {
            return a + 2*b + 3*c + 4*d + 5*e + 6*f + 7*g + 8*h;
        }
    "#,
    );
    expect_result(&dir, 720 + 10 + 204);
}

#[test]
fn adjacent_byte_locals_have_distinct_addresses_across_a_call() {
    let dir = TempDir::new("thumb-byte-locals");
    build_program(
        &dir,
        "unsigned pair(unsigned char *, unsigned char *);
         unsigned sum(unsigned n) {
             unsigned char a = n, b = n + 1;
             return pair(&a, &b);
         }",
        "unsigned pair(unsigned char *a, unsigned char *b) {
             return ((unsigned)*a << 8) | *b;
         }",
    );
    expect_result(&dir, 0x0607);
}

#[test]
fn narrow_stores_sign_extension_and_both_kinds_of_division_preserve_values() {
    let dir = TempDir::new("thumb-narrow");
    build_program(
        &dir,
        r#"
        unsigned char a[3] = {255, 1, 5};
        short b[3] = {-254, 2, 3};
        short *p = b;
        unsigned mix(int, unsigned);
        unsigned sum(unsigned n) {
            unsigned j = n - 5;
            a[j] = (a[0] << 1) ^ n;
            p[j] = p[0] - a[2];
            return mix(b[j], a[j]);
        }
    "#,
        r#"
        unsigned mix(int x, unsigned y) {
            return (unsigned)(-x / 6 - x % 6) + y / 5 + y % 5 + (y >> 2) + (x < 0);
        }
    "#,
    );
    // x = -259 and y = 248 after narrowing.
    expect_result(&dir, 43 + 1 + 49 + 3 + 62 + 1);
}

#[test]
fn thumb_c_rejects_unsupported_modes_and_does_not_overwrite_an_existing_object() {
    let dir = TempDir::new("thumb-unsupported");
    fs::write(dir.join("a.c"), "double twice(double a) { return a+a; }").unwrap();
    fs::write(dir.join("out"), "unchanged").unwrap();
    for flag in ["-c", "-O2", "-fPIC", "-S"] {
        let err = invoke(&dir, &["cc", "--target", TARGET, flag, "a.c", "-o", "out"]).unwrap_err();
        assert!(err.contains("Thumb"), "{err}");
        assert_eq!(fs::read_to_string(dir.join("out")).unwrap(), "unchanged");
    }
}

#[test]
fn narrow_arguments_and_results_follow_the_base_arm_calling_convention() {
    let dir = TempDir::new("thumb-abi");
    build_program(
        &dir,
        r#"
        #include <stddef.h>
        #include <stdint.h>
        _Static_assert(__builtin_types_compatible_p(__typeof__(sizeof(1)), size_t), "sizeof");
        _Static_assert(__builtin_types_compatible_p(__typeof__((int*)0-(int*)0), ptrdiff_t), "ptrdiff");
        _Static_assert(__builtin_types_compatible_p(size_t, unsigned int), "size_t");
        _Static_assert(__builtin_types_compatible_p(uintptr_t, unsigned int), "uintptr_t");
        struct Pair { int a, b; };
        _Static_assert(__builtin_types_compatible_p(__typeof__(offsetof(struct Pair, b)), size_t), "offsetof");
        extern unsigned words[4];
        short fold(signed char, unsigned char, unsigned, int, short, unsigned short, int, unsigned);
        unsigned sum(unsigned n){
            unsigned *p = words + (n - 4);
            int back = words - p;
            int forward = p - words;
            int result = fold(-5, 254, n, back, -512, 65533, forward, *p);
            return (unsigned)result;
        }
    "#,
        r#"
        unsigned words[4] = {2, 4, 8, 16};
        short fold(signed char a, unsigned char b, unsigned c, int d,
                   short e, unsigned short f, int g, unsigned h) {
            return a + b + (int)c + d * 2 + e + f + g + (int)h;
        }
    "#,
    );
    expect_result(&dir, (-254_i32) as u32);
}

#[test]
fn a_loop_can_swap_live_values_and_write_to_a_bss_only_object() {
    let dir = TempDir::new("thumb-swap");
    build_program(
        &dir,
        r#"
        extern unsigned total;
        unsigned sum(unsigned n) {
            unsigned a = 7, b = 9;
            while (n > 1) {
                unsigned saved = a;
                a = b;
                b = saved;
                n--;
            }
            total += a * 10 + b;
            return total;
        }
    "#,
        "unsigned total;",
    );
    expect_result(&dir, 97);
}

#[test]
fn hard_float_is_an_explicit_thumb_c_option() {
    let dir = TempDir::new("thumb-f32");
    fs::write(
        dir.join("a.c"),
        r#"
        #if defined(__SOFTFP__) || defined(__ARM_PCS) || !defined(__ARM_PCS_VFP) || !(__ARM_FP & 4)
        #error expected Thumb hard float
        #endif
        float magnitude(float a) { return __builtin_sqrtf(__builtin_fabsf(a)); }
        int run(void) { return (int)magnitude(-4.0f); }
    "#,
    )
    .unwrap();
    let args = ["cc", "--target", TARGET, "-c", "a.c", "-o", "a.o"];
    assert!(
        invoke(&dir, &args)
            .unwrap_err()
            .contains("expected Thumb hard float")
    );
    let mut hard = args.to_vec();
    hard.push("-mfloat-abi=hard");
    invoke(&dir, &hard).unwrap();
    let bytes = fs::read(dir.join("a.o")).unwrap();
    let file = object::File::parse(&*bytes).unwrap();
    assert!(file.section_by_name(".ARM.attributes").is_some());
    let start = keel_asm::thumb::assemble(".global _start\n_start: bl run\n bkpt #0").unwrap();
    let image = keel_link::thumb::link(&[&start, &bytes], "_start", 0x0800_0000).unwrap();
    fs::write(dir.join("out"), image).unwrap();
    expect_result(&dir, 2);
}

// Above SP are two inputs, two persistent PID state words and a pattern for
// the GNU entry stub to load into S16–S31 and store back after the call.
fn run_step(code: &[u8], input: [u32; 2], state: &mut [u32; 2]) -> u32 {
    const BASE: u32 = 0x0800_0000;
    const RAM: u32 = 0x2000_0000;
    let mut cpu = keel_thumb_interp::Cpu::new(BASE | 1).unwrap();
    let mut ram = [0; 2128];
    for (i, byte) in ram[2064..].iter_mut().enumerate() {
        *byte = i as u8 + 1;
    }
    cpu.set_sp(RAM + 2048).unwrap();
    for (slot, word) in ram[2048..2064]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(input.iter().chain(state.iter()))
    {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    let stop = cpu.run_with_ram(BASE, code, RAM, &mut ram, 2000).unwrap();
    assert_eq!(stop.imm, 0);
    assert_eq!(cpu.registers()[13], RAM + 2048);
    for (word, slot) in state.iter_mut().zip(ram[2056..2064].as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*slot);
    }
    for (i, &byte) in ram[2064..].iter().enumerate() {
        assert_eq!(byte, i as u8 + 1, "s{} was clobbered", 16 + i / 4);
    }
    cpu.registers()[0]
}

fn ir_step(body: &str) -> Vec<u8> {
    use keel_codegen::thumb::{FloatAbi, compile_with_abi};
    let source = format!(
        "func @step(i32, i32) -> i32 cc(c) {{
        block0(v0: i32, v1: i32):
            v2 = bitcast.f32 v0
            v3 = bitcast.f32 v1
            {body}
        }}"
    );
    let module = keel_ir::parse(&source).unwrap();
    let asm = compile_with_abi(&module, FloatAbi::Hard).unwrap();
    let obj = keel_asm::thumb::assemble(&format!(
        "ldr r0, [sp, #0]\nldr r1, [sp, #4]\nbl step\nbkpt #0\n{asm}"
    ))
    .unwrap();
    object::File::parse(&*obj)
        .unwrap()
        .section_by_name(".text")
        .unwrap()
        .data()
        .unwrap()
        .to_vec()
}

#[test]
fn thumb_f32_matches_host_bits_and_unordered_predicates() {
    let values = [
        0,
        0x8000_0000,
        1,
        0x8000_0001,
        0x007f_ffff,
        0x0080_0000,
        0x3f80_0000,
        0x3f80_0001,
        0x3f7f_fffe,
        0x3380_0000,
        0xbfc0_0000,
        0x3fc0_0000,
        0x4eff_ffff,
        0x4f00_0000,
        0xcf00_0000,
        0xcf00_0001,
        0x4f7f_ffff,
        0x4f80_0000,
        0x7f7f_ffff,
        0x7f80_0000,
        0xff80_0000,
        0x7fc0_1234,
        0x7f80_0001,
        0x0100_0001,
        0x0100_0003,
        0x7fff_ffff,
        0xffff_ffff,
    ];
    type Case<T> = (&'static str, fn(f32, f32) -> T);
    let floats: &[Case<f32>] = &[
        ("fadd v2, v3", |a, b| a + b),
        ("fsub v2, v3", |a, b| a - b),
        ("fmul v2, v3", |a, b| a * b),
        ("fdiv v2, v3", |a, b| a / b),
        ("fneg v2", |a, _| -a),
        ("fabs v2", |a, _| a.abs()),
        ("fsqrt v2", |a, _| a.sqrt()),
        ("sitofp.f32 v0", |a, _| a.to_bits() as i32 as f32),
        ("uitofp.f32 v0", |a, _| a.to_bits() as f32),
        (
            "select v0, v2, v3",
            |a, b| if a.to_bits() != 0 { a } else { b },
        ),
    ];
    for &(expr, host) in floats {
        let code = ir_step(&format!("v4 = {expr}\n v7 = bitcast.i32 v4\n return v7"));
        for x in values {
            for y in values {
                let expected = host(f32::from_bits(x), f32::from_bits(y));
                let got = run_step(&code, [x, y], &mut [0; 2]);
                if expected.is_nan() {
                    assert!(f32::from_bits(got).is_nan(), "{expr} {x:x} {y:x}");
                } else {
                    assert_eq!(got, expected.to_bits(), "{expr} {x:x} {y:x}");
                }
            }
        }
    }
    // The exact product is just below one and rounds to one before subtraction.
    let code = ir_step(
        "v4 = fmul v2, v3\n v5 = fconst.f32 -1.0\n v6 = fadd v4, v5\n v7 = bitcast.i32 v6\n return v7",
    );
    assert_eq!(run_step(&code, [0x3f80_0001, 0x3f7f_fffe], &mut [0; 2]), 0);
    let integers: &[Case<u32>] = &[
        ("fptosi.i32 v2", |a, _| a as i32 as u32),
        ("fptoui.i32 v2", |a, _| a as u32),
        ("fcmp.eq v2, v3", |a, b| u32::from(a == b)),
        ("fcmp.ne v2, v3", |a, b| u32::from(a != b)),
        ("fcmp.lt v2, v3", |a, b| u32::from(a < b)),
        ("fcmp.le v2, v3", |a, b| u32::from(a <= b)),
        ("fcmp.gt v2, v3", |a, b| u32::from(a > b)),
        ("fcmp.ge v2, v3", |a, b| u32::from(a >= b)),
        ("fcmp.ord v2, v3", |a, b| {
            u32::from(a.partial_cmp(&b).is_some())
        }),
        ("fcmp.uno v2, v3", |a, b| {
            u32::from(a.partial_cmp(&b).is_none())
        }),
    ];
    for &(expr, host) in integers {
        let tail = if expr.starts_with("fcmp") {
            "v5 = uext.i32 v4\n return v5"
        } else {
            "return v4"
        };
        let code = ir_step(&format!("v4 = {expr}\n {tail}"));
        for x in values {
            for y in values {
                let expected = host(f32::from_bits(x), f32::from_bits(y));
                assert_eq!(
                    run_step(&code, [x, y], &mut [0; 2]),
                    expected,
                    "{expr} {x:x} {y:x}"
                );
            }
        }
    }
}

fn arm_gcc(dir: &TempDir, args: &[&str]) {
    let output = Command::new("arm-none-eabi-gcc")
        .current_dir(dir.path())
        .args([
            "-mcpu=cortex-m7",
            "-mthumb",
            "-mfpu=fpv5-d16",
            "-mfloat-abi=hard",
            "-ffp-contract=off",
            "-O2",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn gcc_image(dir: &TempDir, entry: &str, objects: &[&str]) -> Vec<u8> {
    fs::write(
        dir.join("start.s"),
        format!(
            r#"
        .syntax unified
        .thumb
        .global _start
        .thumb_func
        _start:
            add r0, sp, #8
            vldr s0, [sp]
            vldr s1, [sp, #4]
            add r1, sp, #16
            vldmia r1, {{s16-s31}}
            bl {entry}
            add r1, sp, #16
            vstmia r1, {{s16-s31}}
            vmov r0, s0
            bkpt #0
    "#
        ),
    )
    .unwrap();
    let mut args = vec![
        "-nostdlib",
        "-Ttext=0x08000000",
        "-o",
        "image.elf",
        "start.s",
    ];
    args.extend_from_slice(objects);
    arm_gcc(dir, &args);
    let bytes = fs::read(dir.join("image.elf")).unwrap();
    let image = object::File::parse(&*bytes).unwrap();
    assert_eq!(image.entry(), 0x0800_0001);
    image
        .section_by_name(".text")
        .unwrap()
        .data()
        .unwrap()
        .to_vec()
}

fn keel_hard_object(dir: &TempDir, source: &str) {
    invoke(
        dir,
        &[
            "cc",
            "--target",
            TARGET,
            "-mfloat-abi=hard",
            "-c",
            source,
            "-o",
            "keel.o",
        ],
    )
    .unwrap();
}

#[test]
#[ignore = "requires arm-none-eabi-gcc on PATH"]
fn thumb_pid_matches_arm_gcc_through_saturation_and_recovery() {
    let dir = TempDir::new("thumb-pid");
    fs::write(
        dir.join("pid.c"),
        r#"
        float pid(float *state, float target, float measured) {
            float error = target - measured;
            float next = state[0] + 0.0125f * error;
            float raw = 1.2f * error + next + 0.375f * (error - state[1]);
            state[1] = error;
            if (raw > 3.0f) return 3.0f;
            if (raw < -3.0f) return -3.0f;
            state[0] = next;
            return raw;
        }
    "#,
    )
    .unwrap();
    keel_hard_object(&dir, "pid.c");
    arm_gcc(&dir, &["-c", "pid.c", "-o", "gcc.o"]);
    let keel = gcc_image(&dir, "pid", &["keel.o"]);
    let gcc = gcc_image(&dir, "pid", &["gcc.o"]);
    let (mut actual, mut reference) = ([0; 2], [0; 2]);
    let mut seen = [false; 3];
    for i in 0..4096 {
        let target = [5.0_f32, 0.5, -5.0, -0.25][i / 64 % 4];
        let measured = ((i * 113 % 257) as f32 - 128.0) / 97.0;
        let input = [target.to_bits(), measured.to_bits()];
        let want = run_step(&gcc, input, &mut reference);
        let got = run_step(&keel, input, &mut actual);
        assert_eq!((got, actual), (want, reference), "step {i}");
        seen[match f32::from_bits(want) {
            3.0 => 0,
            -3.0 => 1,
            _ => 2,
        }] = true;
    }
    assert!(seen.into_iter().all(|hit| hit));
}

#[test]
#[ignore = "requires arm-none-eabi-gcc on PATH"]
fn thumb_mixed_arguments_cross_both_compiler_boundaries() {
    let dir = TempDir::new("thumb-mixed");
    let params = "int a, float f0, int b, int c, int d, int e, float f1, float f2,
        float f3, float f4, float f5, float f6, float f7, float f8, float f9, float f10,
        float f11, float f12, float f13, float f14, float f15, float f16, int z";
    fs::write(
        dir.join("caller.c"),
        format!(
            r#"
        float bridge({params});
        float start(float *state, float x, float y) {{
            return x + bridge(1,x,2,3,4,5,1.f,2.f,3.f,4.f,5.f,6.f,7.f,8.f,9.f,
                10.f,11.f,12.f,13.f,14.f,y,16.f,7);
        }}
        float leaf({params}) {{
            return a + 2*b + 3*c + 4*d + 5*e + 6*z + f0 + 2.f*f1 + 3.f*f2 + 4.f*f3
                + 5.f*f4 + 6.f*f5 + 7.f*f6 + 8.f*f7 + 9.f*f8 + 10.f*f9 + 11.f*f10
                + 12.f*f11 + 13.f*f12 + 14.f*f13 + 15.f*f14 + 16.f*f15 + 17.f*f16;
        }}
    "#
        ),
    )
    .unwrap();
    fs::write(
        dir.join("bridge.c"),
        format!(
            r#"
        float leaf({params});
        float bridge({params}) {{
            return f15 + leaf(z,f16,e,d,c,b,f15,f14,f13,f12,f11,f10,f9,f8,f7,f6,
                f5,f4,f3,f2,f1,f0,a);
        }}
    "#
        ),
    )
    .unwrap();
    keel_hard_object(&dir, "caller.c");
    arm_gcc(&dir, &["-c", "bridge.c", "-o", "gcc.o"]);
    let code = gcc_image(&dir, "start", &["keel.o", "gcc.o"]);
    let got = run_step(&code, [0.25_f32.to_bits(), 1.5_f32.to_bits()], &mut [0; 2]);
    let ints = [7, 5, 4, 3, 2, 1];
    let floats = [
        16.0, 1.5, 14.0, 13.0, 12.0, 11.0, 10.0, 9.0, 8.0, 7.0, 6.0, 5.0, 4.0, 3.0, 2.0, 1.0, 0.25,
    ];
    let mut expected = 0.25 + 1.5;
    for (i, x) in ints.into_iter().enumerate() {
        expected += (i + 1) as f32 * x as f32;
    }
    for (i, x) in floats.into_iter().enumerate() {
        expected += (i + 1) as f32 * x;
    }
    assert_eq!(f32::from_bits(got), expected);
}
