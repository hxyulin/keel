//! Loading C units compiled by keel and running them in this process.
#![cfg(any(
    all(target_arch = "aarch64", target_os = "macos"),
    all(target_arch = "x86_64", target_os = "linux")
))]
#[cfg(target_os = "linux")]
const TARGET: keel_ir::Target = keel_ir::Target::X86_64LinuxGnu;
#[cfg(target_os = "macos")]
const TARGET: keel_ir::Target = keel_ir::Target::Aarch64AppleDarwin;

fn native(name: &str) -> &str {
    if cfg!(target_os = "linux") {
        name.strip_prefix('_').unwrap_or(name)
    } else {
        name
    }
}
use keel_jit::compile::CompileOptions;
use keel_jit::lazy::{Functions, Source};
use keel_jit::{Calls, Jit, Options, Unit};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn small_jit() -> Jit {
    Jit::new(Options {
        arena_size: 256 * 1024,
        ..Options::default()
    })
    .unwrap()
}

fn object(name: &str, source: &str) -> keel_jit::compile::Object {
    let mut module = keel_c::compile(
        source,
        name,
        keel_c::Options {
            target: TARGET,
            ..Default::default()
        },
    )
    .expect("C compiles");
    keel_opt::optimize(&mut module).expect("optimizes");
    keel_jit::compile::module(&module, &Default::default()).expect("codegen")
}

fn unit(name: &str, source: &str) -> Unit<'static> {
    Unit::Object {
        name: name.into(),
        object: object(name, source),
    }
}

fn function<T: Copy>(jit: &Jit, name: &str) -> T {
    let address = jit
        .lookup(native(name))
        .unwrap_or_else(|| panic!("`{name}` defined"));
    assert_eq!(std::mem::size_of::<T>(), 8);
    // SAFETY: tests name C functions whose signature matches T.
    unsafe { std::mem::transmute_copy(&(address as usize)) }
}

// Programs that set process-wide arguments must run outside the test runner.
#[cfg(target_os = "macos")]
fn run_in_child(test: &str) -> bool {
    const CHILD: &str = "KEEL_JIT_TEST_STANDALONE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    true
}

#[test]
#[cfg(target_os = "macos")]
fn standalone_main_keeps_symbols_for_dladdr() {
    if run_in_child("standalone_main_keeps_symbols_for_dladdr") {
        return;
    }
    let program = unit(
        "standalone.c",
        r#"
        struct info {
            const char *filename;
            void *base;
            const char *name;
            void *address;
        };
        int dladdr(const void *, struct info *);
        int strcmp(const char *, const char *);
        int definition(void) { return 42; }
        int main(int argc, char **argv) {
            struct info info;
            if (argc != 2 || strcmp(argv[1], "argument") != 0) return 1;
            if (!dladdr((void *)definition, &info)) return 2;
            if (!info.name || strcmp(info.name, "definition") != 0) return 3;
            return definition() == 42 ? 0 : 4;
        }
        "#,
    );
    let jit = small_jit();
    let status = jit
        .run_executable(vec![program], &["program".into(), "argument".into()])
        .unwrap();
    assert_eq!(status, 0);
}

#[test]
#[cfg(target_os = "macos")]
fn nested_main_preserves_process_arguments() {
    if run_in_child("nested_main_preserves_process_arguments") {
        return;
    }
    static INNER: std::sync::OnceLock<Jit> = std::sync::OnceLock::new();
    extern "C" fn enter() -> i32 {
        let result = INNER.get().unwrap().run_main(&["child".into()]);
        i32::from(result.is_err_and(|e| e == "another JIT main is active"))
    }
    struct Host;
    impl keel_jit::Hooks for Host {
        fn lookup(&self, name: &str) -> Option<u64> {
            (name == "_enter").then_some(enter as *const () as u64)
        }
    }
    let inner = small_jit();
    inner
        .load(vec![unit("inner.c", "int main(void) { return 37; }")])
        .unwrap();
    INNER.set(inner).unwrap();
    let outer = small_jit();
    outer.set_hooks(Arc::new(Host));
    outer
        .load(vec![unit(
            "outer.c",
            r#"
        int enter(void);
        char ***_NSGetArgv(void);
        int *_NSGetArgc(void);
        int main(int argc, char **argv) {
            return enter() && *_NSGetArgv() == argv && *_NSGetArgc() == argc;
        }
    "#,
        )])
        .unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        send.send(outer.run_main(&["outer".into(), "arg".into()]))
            .unwrap();
    });
    let status = receive
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("nested main blocked");
    assert_eq!(status.unwrap(), 1);
    assert_eq!(
        INNER.get().unwrap().run_main(&["child".into()]).unwrap(),
        37
    );
}

#[test]
fn libc_calls_data_and_function_pointers() {
    let jit = small_jit();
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
#[cfg(target_os = "macos")]
fn executable_path_is_settable_for_jit_code() {
    let jit = small_jit();
    jit.load(vec![unit(
        "exe.c",
        r#"
        int _NSGetExecutablePath(char *buf, unsigned *bufsize);
        int executable_path(char *buf, unsigned *bufsize) {
            return _NSGetExecutablePath(buf, bufsize);
        }
        "#,
    )])
    .unwrap();
    let path: extern "C" fn(*mut u8, *mut u32) -> i32 = function(&jit, "_executable_path");
    let host = std::env::current_exe().unwrap();
    let mut buffer = [0u8; 4096];
    let mut size = buffer.len() as u32;
    assert_eq!(path(buffer.as_mut_ptr(), &mut size), 0);
    let unset = std::ffi::CStr::from_bytes_until_nul(&buffer)
        .unwrap()
        .to_owned();
    assert_eq!(
        std::fs::canonicalize(unset.to_str().unwrap()).unwrap(),
        std::fs::canonicalize(&host).unwrap()
    );

    let image = std::path::Path::new("/tmp/keel jit/program.image");
    jit.set_executable_path(Some(image)).unwrap();
    let needed = image.as_os_str().len() as u32 + 1;
    let mut size = needed - 1;
    assert_eq!(path(buffer.as_mut_ptr(), &mut size), -1);
    assert_eq!(size, needed);
    assert_eq!(path(buffer.as_mut_ptr(), &mut size), 0);
    assert_eq!(&buffer[..needed as usize], b"/tmp/keel jit/program.image\0");
    // Code outside JIT images keeps the process's path.
    assert_eq!(std::env::current_exe().unwrap(), host);

    jit.set_executable_path(None).unwrap();
    let mut size = buffer.len() as u32;
    assert_eq!(path(buffer.as_mut_ptr(), &mut size), 0);
    assert_eq!(
        std::ffi::CStr::from_bytes_until_nul(&buffer).unwrap(),
        &*unset
    );
}

#[test]
fn units_borrow_from_a_mapped_file_at_any_offset() {
    #[cfg(target_os = "linux")]
    let object = object("seven.c", "int seven(void){return 7;}");
    #[cfg(target_os = "macos")]
    let object = keel_asm::assemble_object(".globl _seven\n_seven:\nmov w0, #7\nret\n").unwrap();
    let dir = keel_test_support::TempDir::new("jit-mapped");
    let path = dir.join("image");
    // One leading byte leaves the object unaligned.
    std::fs::write(&path, [&[0xff][..], &object].concat()).unwrap();
    // SAFETY: the temporary test file is immutable for the lifetime of `file`.
    let file = unsafe { keel_jit::MappedFile::open(&path) }.unwrap();
    assert_eq!(&file.bytes()[1..], &object[..]);
    let jit = small_jit();
    let bytes = file.bytes()[1..].into();
    let name = "seven.o".into();
    #[cfg(target_os = "macos")]
    let unit = Unit::MachO { name, bytes };
    #[cfg(target_os = "linux")]
    let unit = Unit::Elf { name, bytes };
    jit.load(vec![unit]).unwrap();
    let seven: extern "C" fn() -> i32 = function(&jit, "_seven");
    assert_eq!(seven(), 7);

    let empty = dir.join("empty");
    std::fs::write(&empty, []).unwrap();
    assert!(
        // SAFETY: `empty` is an immutable test file for the duration of the mapping.
        unsafe { keel_jit::MappedFile::open(&empty) }
            .unwrap()
            .bytes()
            .is_empty()
    );
    // SAFETY: opening a non-existent file returns an error without creating a mapping.
    assert!(unsafe { keel_jit::MappedFile::open(&dir.join("missing")) }.is_err());
}

#[test]
#[cfg(target_os = "macos")]
fn rejected_initializer_leaves_the_arena_and_symbols_untouched() {
    let jit = small_jit();
    let valid = object("retry.c", "int retry(void) { return 42; }");
    let mut partial = valid.clone();
    partial.sections.push(keel_object::Section {
        segment: "__DATA".into(),
        name: "__mod_init_func".into(),
        flags: 9,
        alignment: 3,
        size: 4,
        data: vec![0; 4],
        fixups: Vec::new(),
    });
    let load = |object| {
        jit.load(vec![Unit::Object {
            name: "retry.o".into(),
            object,
        }])
    };
    let error = load(partial).unwrap_err();
    assert!(error.contains("initializer"), "{error}");
    assert!(jit.symbol(native("_retry")).is_none());
    let id = load(valid).unwrap();
    assert_eq!(jit.image_range(id).unwrap().0, jit.arena().start());
}

#[test]
#[cfg(target_os = "macos")]
fn aligned_tls_descriptors_keep_their_templates_after_reordering() {
    let jit = small_jit();
    let descriptor = |name: &str, value: i32, alignment| {
        let mut object = object(
            name,
            &format!(
                "_Thread_local int {name} = {value}; int get_{name}(void) {{ return {name}; }}"
            ),
        );
        object
            .sections
            .iter_mut()
            .find(|s| s.flags & 255 == 0x13)
            .unwrap()
            .alignment = alignment;
        Unit::Object {
            name: name.into(),
            object,
        }
    };
    let load = |align| jit.load(vec![descriptor("a", 31, align), descriptor("b", 47, 4)]);
    // Two 24-byte records cannot both start on a 16-byte boundary.
    let error = load(4).unwrap_err();
    assert!(error.contains("TLS descriptors"), "{error}");
    let id = load(3).unwrap();
    assert_eq!(jit.image_range(id).unwrap().0, jit.arena().start());
    let a: extern "C" fn() -> i32 = function(&jit, "_get_a");
    let b: extern "C" fn() -> i32 = function(&jit, "_get_b");
    assert_eq!((a(), b()), (31, 47));
}

#[test]
fn thread_locals_are_per_thread() {
    let jit = small_jit();
    jit.load(vec![unit(
        "tls.c",
        r#"
        _Alignas(32) _Thread_local int counter = 5;
        _Alignas(32) _Thread_local long zeroed[4];
        unsigned long initialized_address(void) { return (unsigned long)&counter; }
        unsigned long zeroed_address(void) { return (unsigned long)zeroed; }
        long bump(void) { zeroed[3] += 2; return ++counter + zeroed[3]; }
        "#,
    )])
    .unwrap();
    let bump: extern "C" fn() -> i64 = function(&jit, "_bump");
    let initialized: extern "C" fn() -> usize = function(&jit, "_initialized_address");
    let zeroed: extern "C" fn() -> usize = function(&jit, "_zeroed_address");
    let check = move || {
        assert_eq!(initialized() % 32, 0);
        assert_eq!(zeroed() % 32, 0);
        #[cfg(target_os = "linux")]
        assert_eq!(initialized().abs_diff(zeroed()), 32);
        assert_eq!(bump(), 8);
        assert_eq!(bump(), 11);
    };
    check();
    std::thread::spawn(check).join().unwrap();
    assert_eq!(bump(), 14);
}

#[test]
fn later_loads_resolve_earlier_images() {
    let jit = small_jit();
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
    let duplicate = object("c.c", "int twice(int x) { return x; }");
    for _ in 0..8 {
        let error = jit
            .load(vec![Unit::Object {
                name: "c.c".into(),
                object: duplicate.clone(),
            }])
            .unwrap_err();
        assert!(
            error.contains(&format!("duplicate definition `{}`", native("_twice"))),
            "{error}"
        );
    }
    let error = jit
        .load(vec![unit(
            "d.c",
            "int missing(void); int f(void) { return missing(); }",
        )])
        .unwrap_err();
    assert!(
        error.contains(&format!("undefined symbol `{}`", native("_missing"))),
        "{error}"
    );
    // The failed loads defined nothing.
    assert!(jit.symbol(native("_f")).is_none());
    jit.load(vec![unit("good.c", "int f(void) { return 7; }")])
        .unwrap();
    drop(jit);
    assert_eq!(both(20), 41);
}

#[test]
fn weak_definitions_do_not_replace_published_symbols() {
    let jit = small_jit();
    let first = unit("first.c", "int choice(void) { return 1; }");
    jit.load(vec![first]).unwrap();
    #[cfg(target_os="linux")]
    jit.load(vec![elf(".text\n.weak choice\nchoice: mov eax, 2\nret\n.globl local_choice\nlocal_choice: jmp choice\n")]).unwrap();
    #[cfg(target_os="macos")]
    let weak = keel_asm::assemble_object(
        ".globl _choice\n.weak_definition _choice\n_choice:\nmov w0, #2\nret\n.globl _local_choice\n_local_choice:\nb _choice\n",
    ).unwrap();
    #[cfg(target_os = "macos")]
    jit.load(vec![Unit::MachO {
        name: "weak.o".into(),
        bytes: weak.into(),
    }])
    .unwrap();
    let choice: extern "C" fn() -> i32 = function(&jit, "_choice");
    let local: extern "C" fn() -> i32 = function(&jit, "_local_choice");
    assert_eq!(choice(), 1);
    assert_eq!(local(), 2);
}

#[test]
fn archive_members_load_on_demand() {
    let jit = small_jit();
    let member = |name: &str, source: &str| {
        let mut module = keel_c::compile(
            source,
            name,
            keel_c::Options {
                target: TARGET,
                ..Default::default()
            },
        )
        .unwrap();
        keel_opt::optimize(&mut module).unwrap();
        let program = keel_codegen::Request::new(
            TARGET,
            keel_codegen::CodegenPipeline {
                selector: &keel_codegen::SelectionTier::default(),
                allocator: &keel_codegen::regalloc::AllocationTier::default(),
            },
        )
        .program(&module)
        .unwrap();
        let mut assembler = keel_asm::ObjectAssembler::for_target(TARGET).unwrap();
        assembler.push(program);
        assembler.finish().unwrap()
    };
    let used = member("used.c", "int used(int x) { return x * 3; }");
    let unused = member(
        "unused.c",
        "int used(int); int main(void) { return used(7); }",
    );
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
        TARGET,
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
    assert!(jit.symbol(native("_used")).is_some());
    assert!(jit.symbol(native("_main")).is_none());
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
    let jit = small_jit();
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

fn ir(name: &str, source: &str) -> keel_ir::Module {
    let mut module = keel_c::compile(
        source,
        name,
        keel_c::Options {
            target: TARGET,
            ..Default::default()
        },
    )
    .expect("C compiles");
    keel_opt::optimize(&mut module).expect("optimizes");
    module
}

fn slots(options: CompileOptions) -> (Arc<Jit>, Arc<Functions>) {
    let jit = Arc::new(
        Jit::new(Options {
            calls: Calls::Slots,
            arena_size: 4 * 1024 * 1024,
        })
        .unwrap(),
    );
    let functions = Functions::attach(&jit, options).unwrap();
    (jit, functions)
}

fn entry<T: Copy>(functions: &Functions, name: &str) -> T {
    let address = functions
        .entry(name)
        .unwrap_or_else(|| panic!("`{name}` has an entry"));
    assert_eq!(std::mem::size_of::<T>(), 8);
    // SAFETY: tests name C functions whose signature matches T.
    unsafe { std::mem::transmute_copy(&(address as usize)) }
}

#[test]
fn replacing_a_function_redirects_a_running_loop() {
    // Callers compiled either way see the replacement: through the slot, or
    // with a direct call to the entry.
    for options in [CompileOptions::replaceable(), CompileOptions::default()] {
        let (jit, functions) = slots(options);
        functions
            .replace(&ir("value.c", "int value(void) { return 1; }"))
            .unwrap();
        functions
            .replace(&ir(
                "spin.c",
                "int value(void);
                void *address(void) { return (void *)value; }
                long spin(void) { long n = 0; while (value() != 2) n++; return n; }",
            ))
            .unwrap();
        let address: extern "C" fn() -> u64 = entry(&functions, "address");
        let spin: extern "C" fn() -> i64 = entry(&functions, "spin");
        let identity = address();
        assert_eq!(identity, functions.entry("value").unwrap());
        let old = jit.symbol(native("_value")).unwrap().address;
        let running = std::thread::spawn(move || spin());
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(
            !running.is_finished(),
            "spin returned before the replacement"
        );
        functions
            .replace(&ir("value2.c", "int value(void) { return 2; }"))
            .unwrap();
        assert!(running.join().unwrap() > 0);
        // The function keeps its address, and the old body stays mapped.
        assert_eq!(address(), identity);
        assert_ne!(jit.symbol(native("_value")).unwrap().address, old);
        // SAFETY: `old` is the first body of `int value(void)`.
        let old: extern "C" fn() -> i32 = unsafe { std::mem::transmute(old as usize) };
        assert_eq!(old(), 1);
    }
}

/// C sources by function name, lowered on demand.
struct Program {
    sources: HashMap<&'static str, &'static str>,
    lowered: Mutex<Vec<String>>,
}

impl Source for Program {
    fn lower(&self, name: &str) -> Result<keel_ir::Module, String> {
        self.lowered.lock().unwrap().push(name.to_owned());
        let source = self.sources.get(name).ok_or("no such function")?;
        Ok(ir(&format!("{name}.c"), source))
    }
}

#[test]
fn a_new_table_imports_prior_bodies_until_it_replaces_them() {
    let (jit, first) = slots(CompileOptions::replaceable());
    first
        .replace(&ir("first.c", "int value(void) { return 1; }"))
        .unwrap();
    let second = Functions::attach(&jit, CompileOptions::replaceable()).unwrap();
    second
        .replace(&ir(
            "ask.c",
            "int value(void); int ask(void) { return value(); }",
        ))
        .unwrap();
    let imported = second.entry("value").unwrap();
    assert_eq!(
        second.ensure(imported).unwrap(),
        jit.symbol(native("_value")).unwrap().address
    );
    let ask: extern "C" fn() -> i32 = entry(&second, "ask");
    let original: extern "C" fn() -> i32 = entry(&first, "value");
    assert_eq!(ask(), 1);
    second
        .replace(&ir("second.c", "int value(void) { return 2; }"))
        .unwrap();
    assert_eq!(ask(), 2);
    assert_eq!(original(), 1);
}

#[test]
fn source_loads_stay_with_the_declaring_table_after_hook_replacement() {
    let (jit, first) = slots(CompileOptions::replaceable());
    let source = Arc::new(Program {
        sources: HashMap::from([
            ("ask", "int value(void); int ask(void) { return value(); }"),
            ("value", "int value(void) { return 29; }"),
        ]),
        lowered: Mutex::new(Vec::new()),
    });
    let weak = Arc::downgrade(&source);
    first.set_source(source).unwrap();
    let ask = first.declare("ask").unwrap();
    first.declare("value").unwrap();

    let second = Functions::attach(&jit, CompileOptions::replaceable()).unwrap();
    second
        .replace(&ir("second.c", "int value(void) { return 7; }"))
        .unwrap();
    first.ensure(ask).unwrap();
    assert!(second.entry("ask").is_none());
    let ask: extern "C" fn() -> i32 = entry(&first, "ask");
    let other: extern "C" fn() -> i32 = entry(&second, "value");
    drop(first);
    // The callee still needs the original source on the first call.
    let source = weak.upgrade().unwrap();
    assert_eq!(ask(), 29);
    assert_eq!(other(), 7);
    assert_eq!(*source.lowered.lock().unwrap(), ["ask", "value"]);
    drop(source);
    assert!(weak.upgrade().is_none());
    drop(jit);
    assert_eq!(ask(), 29);
}

#[test]
fn a_program_compiles_lazily_from_main() {
    let program = Arc::new(Program {
        sources: HashMap::from([
            (
                "main",
                "int fib(int); int twice(int); unsigned long strlen(const char *);
                int main(void) { return twice(fib(20)) == 13530 && strlen(\"keel\") == 4 ? 0 : 1; }",
            ),
            (
                "fib",
                "int add(int, int); int fib(int n) { return n < 2 ? n : add(fib(n - 1), fib(n - 2)); }",
            ),
            ("add", "int add(int a, int b) { return a + b; }"),
            ("twice", "int add(int, int); int twice(int x) { return add(x, x); }"),
            ("unused", "int unused(void) { return 7; }"),
        ]),
        lowered: Mutex::new(Vec::new()),
    });
    for options in [CompileOptions::replaceable(), CompileOptions::default()] {
        program.lowered.lock().unwrap().clear();
        let (_jit, functions) = slots(options);
        functions.set_source(program.clone()).unwrap();
        for name in program.sources.keys() {
            functions.declare(name).unwrap();
        }
        let main: extern "C" fn() -> i32 = entry(&functions, "main");
        assert_eq!(main(), 0);
        assert_eq!(main(), 0);
        // Each called function compiled once, in call order; `unused` never.
        assert_eq!(
            *program.lowered.lock().unwrap(),
            ["main", "fib", "add", "twice"]
        );
    }
}

#[cfg(target_os = "linux")]
fn elf(assembly: &str) -> Unit<'static> {
    Unit::Elf {
        name: "fixture.o".into(),
        bytes: keel_asm::x86::assemble_object(assembly).unwrap().into(),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn elf_initializers_and_permissions() {
    let jit = small_jit();
    let bad = elf(".section .init_array,\"aw\",@init_array\n.long 0\n");
    assert!(jit.load(vec![bad]).unwrap_err().contains("initializer"));
    let id = jit
        .load(vec![elf(r#"
.text
.globl read_value
.globl got_address, tls_address
got_address: lea rax, [rip + value@GOTPCREL]
ret
tls_address: lea rax, [rip + counter@TLSGD]
ret
read_value: mov eax, dword ptr [rip + value]
ret
first: mov dword ptr [rip + value], 40
ret
second: add dword ptr [rip + value], 2
ret
.data
.globl value
value: .long 0
.section .tdata,"awT",@progbits
counter: .long 1
.section .init_array,"aw",@init_array
.quad second
.section .init_array.101,"aw",@init_array
.quad first
"#)])
        .unwrap();
    assert_eq!(jit.image_range(id).unwrap().0, jit.arena().start());
    let read: extern "C" fn() -> i32 = function(&jit, "read_value");
    assert_eq!(read(), 42);
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    let got: extern "C" fn() -> u64 = function(&jit, "got_address");
    let tls: extern "C" fn() -> u64 = function(&jit, "tls_address");
    for (address, expected) in [
        (got(), "r--p"),
        (tls(), "r--p"),
        (jit.lookup("read_value").unwrap(), "r-xp"),
        (jit.lookup("value").unwrap(), "rw-p"),
    ] {
        let permissions = maps.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            let (lo, hi) = words.next()?.split_once('-')?;
            let range = u64::from_str_radix(lo, 16).ok()?..u64::from_str_radix(hi, 16).ok()?;
            range.contains(&address).then(|| words.next().unwrap())
        });
        assert_eq!(permissions, Some(expected));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn elf_hooks_precede_archives_and_tls_crosses_images() {
    struct Host;
    extern "C" fn host() -> i32 {
        40
    }
    impl keel_jit::Hooks for Host {
        fn lookup(&self, name: &str) -> Option<u64> {
            (name == "host").then_some(host as *const () as u64)
        }
    }
    let jit = small_jit();
    jit.set_hooks(Arc::new(Host));
    let member = object("host.c", "int host(void){return 0;}");
    let archive = keel_link::archive::build(
        &[keel_link::Input {
            name: "host.o",
            bytes: &member,
        }],
        TARGET,
    )
    .unwrap();
    jit.add_archive("host.a", archive);
    jit.load(vec![unit("data.c", "_Thread_local int count=1;")])
        .unwrap();
    jit.load(vec![unit(
        "use.c",
        "extern _Thread_local int count; int host(void); int next(void){return host()+ ++count;}",
    )])
    .unwrap();
    let next: extern "C" fn() -> i32 = function(&jit, "next");
    assert_eq!(next(), 42);
    assert_eq!(next(), 43);
    assert_eq!(std::thread::spawn(move || next()).join().unwrap(), 42);
    assert!(jit.symbol("host").is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn elf_standalone_extracts_main() {
    let jit = small_jit();
    let main = object(
        "main.c",
        "int main(int argc,char **argv){return argc+argv[0][0];}",
    );
    jit.add_archive(
        "main.a",
        keel_link::archive::build(
            &[keel_link::Input {
                name: "main.o",
                bytes: &main,
            }],
            TARGET,
        )
        .unwrap(),
    );
    assert_eq!(jit.run_executable(vec![], &["A".into()]).unwrap(), 66);
}

#[cfg(target_os = "linux")]
#[test]
fn clang_pic_object_runs_constructor_and_dynamic_tls() {
    let dir = keel_test_support::TempDir::new("jit-elf");
    let source = dir.join("test.c");
    let object = dir.join("test.o");
    std::fs::write(
        &source,
        r#"
        static volatile int base;
        static _Thread_local int count = 1;
        __attribute__((constructor)) static void init(void) { base = 40; }
        int bump(void) { return base + ++count; }
    "#,
    )
    .unwrap();
    let Some(clang) = keel_test_support::clang() else {
        keel_test_support::record_skip(
            "keel-jit",
            "clang_pic_object_runs_constructor_and_dynamic_tls",
            keel_test_support::NO_CLANG,
        );
        return;
    };
    assert!(
        clang
            .command()
            .args(["-O2", "-fPIC", "-c"])
            .arg(source)
            .arg("-o")
            .arg(&object)
            .status()
            .unwrap()
            .success()
    );
    let jit = small_jit();
    jit.load(vec![Unit::Elf {
        name: "test.o".into(),
        bytes: std::fs::read(object).unwrap().into(),
    }])
    .unwrap();
    let bump: extern "C" fn() -> i32 = function(&jit, "bump");
    assert_eq!(bump(), 42);
    assert_eq!(bump(), 43);
    assert_eq!(std::thread::spawn(move || bump()).join().unwrap(), 42);
}

#[cfg(target_os = "linux")]
#[test]
fn elf_failed_placement_releases_pages_and_staged_entries() {
    let (jit, functions) = slots(CompileOptions::default());
    let base = jit.arena().start();
    for (suffix, reason) in [
        (
            ".section .init_array,\"aw\",@init_array\n.quad 1\n",
            "initializer",
        ),
        (".data\n.long retry\n", "relocation"),
    ] {
        let code = format!(".text\n.globl retry\n.type retry,@function\nretry: ret\n{suffix}");
        let error = jit.load(vec![elf(&code)]).unwrap_err();
        assert!(error.contains(reason), "{error}");
        assert!(jit.symbol("retry").is_none());
        assert!(functions.entry("retry").is_none());
        assert!(jit.image_range(keel_jit::ImageId(0)).is_none());
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        for line in maps.lines() {
            let mut words = line.split_whitespace();
            let (lo, hi) = words.next().unwrap().split_once('-').unwrap();
            if usize::from_str_radix(lo, 16).unwrap() < base + jit.options().arena_size
                && usize::from_str_radix(hi, 16).unwrap() > base
            {
                assert_eq!(words.next(), Some("---p"), "{line}");
            }
        }
    }
    let id = jit
        .load(vec![unit("retry.c", "int retry(void){return 42;}")])
        .unwrap();
    assert_eq!(jit.image_range(id).unwrap().0, base);
    let retry: extern "C" fn() -> i32 = entry(&functions, "retry");
    assert_eq!(retry(), 42);
}

#[cfg(target_os = "linux")]
#[test]
fn elf_arena_limits_and_missing_entries_are_errors() {
    assert!(
        Jit::new(Options {
            arena_size: (2 << 30) + 1,
            ..Default::default()
        })
        .unwrap_err()
        .contains("2 GiB")
    );
    let jit = Arc::new(
        Jit::new(Options {
            arena_size: 32 * 1024,
            calls: Calls::Slots,
        })
        .unwrap(),
    );
    let functions = Functions::attach(&jit, CompileOptions::default()).unwrap();
    let load = || jit.load(vec![unit("f.c", "int f(void){return 1;}")]);
    assert!(load().unwrap_err().contains("arena is full"));
    assert!(functions.entry("f").is_none());
    struct Refuse;
    impl keel_jit::Hooks for Refuse {}
    jit.set_hooks(Arc::new(Refuse));
    assert!(load().unwrap_err().contains("cannot allocate JIT entry"));
    assert!(jit.symbol("f").is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn elf_first_weak_definition_survives_later_strong_definition() {
    let jit = small_jit();
    jit.load(vec![elf(".text\n.weak choice\nchoice: mov eax, 1\nret\n")])
        .unwrap();
    jit.load(vec![unit("strong.c", "int choice(void){return 2;}")])
        .unwrap();
    let choice: extern "C" fn() -> i32 = function(&jit, "choice");
    assert_eq!(choice(), 1);
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[test]
fn jit_executes_ml_f16_bf16_neon_ir() {
    if !(std::arch::is_aarch64_feature_detected!("fp16")
        && std::arch::is_aarch64_feature_detected!("bf16"))
    {
        return;
    }
    let ir = r#"
func @ml_reduce_and_dot(ptr, ptr, ptr, ptr) -> f32 {
entry(v0: ptr, v1: ptr, v2: ptr, v3: ptr):
    v4 = load.f16x8 align 2 v0
    v5 = neon_faddv.f16(v4)
    v6 = fpext.f32 v5
    v7 = load.f32x4 align 4 v1
    v8 = load.bf16x8 align 2 v2
    v9 = load.bf16x8 align 2 v3
    v10 = neon_bfdot.f32x4(v7, v8, v9)
    v11 = neon_faddv.f32(v10)
    v12 = fadd v6, v11
    return v12
}
"#;
    let module = keel_ir::parse(ir).expect("IR parses");
    keel_ir::verify_module(&module).expect("IR verifies");
    let object = keel_jit::compile::module(&module, &Default::default()).expect("JIT codegen");
    let jit = small_jit();
    jit.load(vec![Unit::Object {
        name: "ml_neon.o".into(),
        object,
    }])
    .expect("JIT loads");
    let ml_reduce_and_dot: extern "C" fn(*const u16, *const f32, *const u16, *const u16) -> f32 =
        function(&jit, "_ml_reduce_and_dot");
    // f16: 8 lanes of 1.5 (0x3e00) -> faddv.f16 = 12.0.
    let f16_in = [0x3e00u16; 8];
    // bf16 dot: acc=[1, 2, 3, 4], a=[2.0; 8] (0x4000), b=[0.5; 8] (0x3f00)
    // adds 2.0 per lane -> [3, 4, 5, 6], faddv.f32 = 18.0.
    let acc = [1.0f32, 2.0, 3.0, 4.0];
    let bf_a = [0x4000u16; 8];
    let bf_b = [0x3f00u16; 8];
    let result = ml_reduce_and_dot(f16_in.as_ptr(), acc.as_ptr(), bf_a.as_ptr(), bf_b.as_ptr());
    assert_eq!(result, 30.0);
}
