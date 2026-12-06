//! Loading C units compiled by keel and running them in this process.
#![cfg(all(target_arch = "aarch64", target_os = "macos"))]
use keel_jit::{Calls, Jit, Options, Unit};

fn object(name: &str, source: &str) -> keel_object::Object {
    let mut module = keel_c::compile(source, name, Default::default()).expect("C compiles");
    keel_opt::optimize(&mut module).expect("optimizes");
    keel_jit::compile::module(&module, &Default::default()).expect("codegen")
}

fn unit(name: &str, source: &str) -> Unit {
    Unit::Object {
        name: name.into(),
        object: object(name, source),
    }
}

fn function<T: Copy>(jit: &Jit, name: &str) -> T {
    let address = jit
        .lookup(name)
        .unwrap_or_else(|| panic!("`{name}` defined"));
    assert_eq!(std::mem::size_of::<T>(), 8);
    // SAFETY: tests name C functions whose signature matches T.
    unsafe { std::mem::transmute_copy(&(address as usize)) }
}

#[test]
fn libc_calls_data_and_function_pointers() {
    let jit = Jit::new(Options::default()).unwrap();
    jit.load(vec![unit(
        "data.c",
        r#"
        typedef unsigned long size_t;
        int snprintf(char *, size_t, const char *, ...);
        size_t strlen(const char *);
        static int counter;
        int initialized = 40;
        const char *const names[] = {"zero", "one", "two"};
        static size_t (*const measure)(const char *) = strlen;
        static int add(int a, int b) { return a + b; }
        int (*const adder)(int, int) = add;
        int format(char *buffer, int n) {
            counter += 1;
            return snprintf(buffer, 64, "%s=%d:%d", names[n], adder(initialized, n), counter);
        }
        int length(const char *s) { return (int)measure(s); }
        "#,
    )])
    .unwrap();
    let format: extern "C" fn(*mut u8, i32) -> i32 = function(&jit, "_format");
    let mut buffer = [0u8; 64];
    let n = format(buffer.as_mut_ptr(), 2);
    assert_eq!(&buffer[..n as usize], b"two=42:1");
    let n = format(buffer.as_mut_ptr(), 1);
    assert_eq!(&buffer[..n as usize], b"one=41:2");
    let length: extern "C" fn(*const u8) -> i32 = function(&jit, "_length");
    assert_eq!(length(c"keel".as_ptr().cast()), 4);
}

#[test]
fn thread_locals_are_per_thread() {
    let jit = Jit::new(Options::default()).unwrap();
    jit.load(vec![unit(
        "tls.c",
        r#"
        _Thread_local int counter = 5;
        _Thread_local long zeroed[4];
        long bump(void) { zeroed[3] += 2; return ++counter + zeroed[3]; }
        "#,
    )])
    .unwrap();
    let bump: extern "C" fn() -> i64 = function(&jit, "_bump");
    assert_eq!(bump(), 8);
    assert_eq!(bump(), 11);
    let other = std::thread::spawn(move || (bump(), bump())).join().unwrap();
    assert_eq!(other, (8, 11));
    assert_eq!(bump(), 14);
}

#[test]
fn later_loads_resolve_earlier_images() {
    let jit = Jit::new(Options::default()).unwrap();
    jit.load(vec![unit(
        "a.c",
        "int base = 7; int twice(int x) { return 2 * x + base; }",
    )])
    .unwrap();
    jit.load(vec![unit(
        "b.c",
        "extern int base; int twice(int); int both(int x) { base = 1; return twice(x); }",
    )])
    .unwrap();
    let both: extern "C" fn(i32) -> i32 = function(&jit, "_both");
    assert_eq!(both(20), 41);
    let error = jit
        .load(vec![unit("c.c", "int twice(int x) { return x; }")])
        .unwrap_err();
    assert!(error.contains("duplicate definition `_twice`"), "{error}");
    let error = jit
        .load(vec![unit(
            "d.c",
            "int missing(void); int f(void) { return missing(); }",
        )])
        .unwrap_err();
    assert!(error.contains("undefined symbol `_missing`"), "{error}");
    // The failed loads defined nothing.
    assert!(jit.symbol("_f").is_none());
}

#[test]
fn archive_members_load_on_demand() {
    let jit = Jit::new(Options::default()).unwrap();
    let member = |name: &str, source: &str| {
        let mut module = keel_c::compile(source, name, Default::default()).unwrap();
        keel_opt::optimize(&mut module).unwrap();
        let program = keel_codegen::Request::new(
            keel_asm_ir::Target::Aarch64AppleDarwin,
            keel_codegen::CodegenPipeline {
                selector: &keel_codegen::SelectionTier::default(),
                allocator: &keel_codegen::regalloc::AllocationTier::default(),
            },
        )
        .program(&module)
        .unwrap();
        let mut assembler =
            keel_asm::ObjectAssembler::for_target(keel_asm_ir::Target::Aarch64AppleDarwin).unwrap();
        assembler.push(program);
        assembler.finish().unwrap()
    };
    let used = member("used.c", "int used(int x) { return x * 3; }");
    let unused = member("unused.c", "int unused(void) { return 1; }");
    let archive = keel_link::archive::build(
        &[
            keel_link::Input {
                name: "used.o",
                bytes: &used,
            },
            keel_link::Input {
                name: "unused.o",
                bytes: &unused,
            },
        ],
        keel_asm_ir::Target::Aarch64AppleDarwin,
    )
    .unwrap();
    jit.add_archive("libparts.a", archive);
    jit.load(vec![unit(
        "main.c",
        "int used(int); int run(int x) { return used(x) + 1; }",
    )])
    .unwrap();
    let run: extern "C" fn(i32) -> i32 = function(&jit, "_run");
    assert_eq!(run(5), 16);
    assert!(jit.symbol("_used").is_some());
    assert!(jit.symbol("_unused").is_none());
    // A later load reuses the loaded member instead of extracting it again.
    jit.load(vec![unit(
        "again.c",
        "int used(int); int again(int x) { return used(x); }",
    )])
    .unwrap();
    let again: extern "C" fn(i32) -> i32 = function(&jit, "_again");
    assert_eq!(again(2), 6);
}

#[test]
fn rust_panics_unwind_through_jit_frames() {
    let jit = Jit::new(Options::default()).unwrap();
    jit.load(vec![unit(
        "frames.c",
        r#"
        int depth;
        int inner(void (*f)(int), int x) { int y = x * 2; f(y); depth = y; return y + 1; }
        int outer(void (*f)(int), int x) { int r = inner(f, x + 1); depth += r; return r * 3; }
        "#,
    )])
    .unwrap();
    extern "C-unwind" fn callback(x: i32) {
        if x > 10 {
            panic!("panic {x}");
        }
    }
    let outer: extern "C-unwind" fn(extern "C-unwind" fn(i32), i32) -> i32 =
        function(&jit, "_outer");
    assert_eq!(outer(callback, 2), 21);
    let caught = std::panic::catch_unwind(|| outer(callback, 7)).unwrap_err();
    assert_eq!(caught.downcast_ref::<String>().unwrap(), "panic 16");
    // The panic unwound past the stores after the call.
    assert_eq!(outer(callback, 1), 15);
}

#[test]
fn slots_mode_asks_hooks_for_entries() {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    /// Entries are the bodies themselves here; the test checks the calls.
    #[derive(Default)]
    struct Recorder {
        defined: Mutex<HashMap<String, u64>>,
    }
    impl keel_jit::Hooks for Recorder {
        fn lookup(&self, name: &str) -> Option<u64> {
            (name == "_lazy").then_some(lazy as *const () as u64)
        }
        fn define(&self, name: &str, body: u64) {
            self.defined.lock().unwrap().insert(name.into(), body);
        }
    }
    extern "C" fn lazy(x: i32) -> i32 {
        x + 100
    }
    let jit = Jit::new(Options {
        calls: Calls::Slots,
        ..Options::default()
    })
    .unwrap();
    let hooks = Arc::new(Recorder::default());
    jit.set_hooks(hooks.clone());
    jit.load(vec![unit(
        "lazy.c",
        "int lazy(int); int g(int x) { return lazy(x); }",
    )])
    .unwrap();
    let g: extern "C" fn(i32) -> i32 = function(&jit, "_g");
    assert_eq!(g(1), 101);
    // Without entries, nothing is redirected or defined through the hooks.
    assert!(hooks.defined.lock().unwrap().is_empty());
}
