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
    fs::write(dir.join("a.c"), "float twice(float a) { return a+a; }").unwrap();
    let args = ["cc", "--target", TARGET, "-c", "a.c", "-o", "a.o"];
    assert!(invoke(&dir, &args).unwrap_err().contains("Thumb"));
    let mut hard = args.to_vec();
    hard.push("-mfloat-abi=hard");
    invoke(&dir, &hard).unwrap();
    let bytes = fs::read(dir.join("a.o")).unwrap();
    assert!(object::File::parse(&*bytes).unwrap().section_by_name(".ARM.attributes").is_some());
}
