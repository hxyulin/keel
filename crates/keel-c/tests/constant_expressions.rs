//! Pure byte swaps and single-symbol integer address addends are static constants.
use keel_ir::{DataItem, Target};
use std::{fs, path::Path, process::Command};

const SWAPS: &str = r#"
enum { IP = __builtin_bswap16(0x0800), IPV6 = __builtin_bswap16(0x86dd) };
_Static_assert(IP == 8 && IPV6 == 0xdd86,"network constants");
_Static_assert(__builtin_bswap16(0x123456) == 0x5634,"truncate first");
_Static_assert(__builtin_bswap32(0x123456789UL) == 0x89674523U,"32-bit truncate");
_Static_assert(__builtin_bswap64(0x0123456789abcdefUL) == 0xefcdab8967452301UL,"64 bits");
_Static_assert(__builtin_bswap16(-2) == 0xfeff,"negative conversion");
_Static_assert(__builtin_bswap32(-2) == 0xfeffffffU,"negative conversion 32");
_Static_assert(__builtin_bswap64(-2) == 0xfeffffffffffffffUL,"negative conversion 64");
_Static_assert(__builtin_bswap16(__builtin_bswap16(0x1234)) == 0x1234,"nested");
_Static_assert(__builtin_bswap16(1 ? 0x0800 : 0) == 8,"selected value");
unsigned short stored16=__builtin_bswap16(0x1234);
unsigned int stored32=__builtin_bswap32(0x12345678);
unsigned long stored64=__builtin_bswap64(0x0123456789abcdefUL);
int bounded[__builtin_bswap16(0x0400)];
struct Bits { unsigned flag:__builtin_bswap16(0x0100); };
static unsigned effects;
static unsigned effect(void) {++effects;return 0x1234;}
unsigned short runtime16(unsigned short n){return __builtin_bswap16(n);}
unsigned int runtime32(unsigned int n){return __builtin_bswap32(n);}
unsigned long runtime64(unsigned long n){return __builtin_bswap64(n);}
int protocol(unsigned short p){switch(p){case IP:return 1;case IPV6:return 2;default:return 0;}}
int large_case(unsigned long x){switch(x){case __builtin_bswap64(0x0123456789abcdefUL):return 1;default:return 0;}}
int check_swaps(void) {
    if(stored16!=0x3412 || stored32!=0x78563412 || stored64!=0xefcdab8967452301UL) return 1;
    if(sizeof(bounded)!=4*sizeof(int) || sizeof(struct Bits)!=sizeof(unsigned)) return 2;
    if(protocol(8)!=1 || protocol(0xdd86)!=2 || protocol(0)!=0 || !large_case(stored64)) return 3;
    unsigned long inputs[]={0,1,0x80,0xffff,0x80000000UL,0x0123456789abcdefUL,0xffffffffffffffffUL};
    for(unsigned i=0;i<7;++i) {
        unsigned long n=inputs[i],expected=0;
        for(unsigned j=0;j<8;++j) expected=(expected<<8)|((n>>(8*j))&255);
        if(runtime64(n)!=expected || runtime32(n)!=(unsigned int)(expected>>32) || runtime16(n)!=(unsigned short)(expected>>48)) return 4;
    }
    effects=0;
    if(__builtin_constant_p(__builtin_bswap16((effect(),0x0800))) || effects) return 5;
    if(!__builtin_constant_p(__builtin_bswap16(0x0800))) return 6;
    if(__builtin_bswap16((effect(),0x0800))!=8 || effects!=1) return 7;
    return 0;
}
"#;
const ADDRESSES: &str = r#"
unsigned long stack[4];
unsigned long top=(unsigned long)&stack + sizeof(stack) - 0;
unsigned long backtracked=(unsigned long)&stack + sizeof(stack) - 8;
unsigned long commuted=16 + (unsigned long)&stack;
unsigned long *through_pointer=(unsigned long *)((unsigned long)&stack+8)+1;
int check_addresses(void) {
    if(top!=(unsigned long)(stack+4) || backtracked!=(unsigned long)(stack+3) || commuted!=(unsigned long)(stack+2) || through_pointer!=stack+2) return 10;
    return 0;
}
"#;
const SIGNALING_NANS: &str = r#"
#if !__has_builtin(__builtin_nans) || !__has_builtin(__builtin_nansf) || !__has_builtin(__builtin_nansl)
#error missing signaling NaN builtin
#endif
float make_float(void) { return -__builtin_nansf("0x123"); }
double make_double(void) { return __builtin_nans("0x1234"); }
int check_signaling(void) {
    float f = make_float();
    double d = make_double();
    unsigned u;
    unsigned long l;
    __builtin_memcpy(&u, &f, sizeof u);
    __builtin_memcpy(&l, &d, sizeof l);
    return u == 0xff800123U && l == 0x7ff0000000001234UL ? 0 : 11;
}
"#;
fn compile(source: &str, target: Target, debug: bool) -> keel_ir::Module {
    let m = keel_c::compile(
        source,
        "constant-expressions.c",
        keel_c::Options {
            target,
            debug_info: debug,
            ..Default::default()
        },
    )
    .unwrap();
    keel_ir::verify_module(&m).unwrap();
    m
}
#[test]
fn byte_swaps_are_integer_constants_on_native_targets() {
    for target in Target::NATIVE {
        compile(SWAPS, target, false);
    }
}
#[test]
fn integer_addresses_preserve_single_symbol_relocations() {
    for target in Target::NATIVE {
        let m = compile(ADDRESSES, target, false);
        for (name, addend) in [
            ("top", 32),
            ("backtracked", 24),
            ("commuted", 16),
            ("through_pointer", 16),
        ] {
            let data = m.data.iter().find(|d| d.name == name).unwrap();
            assert!(
                matches!(&data.init.as_ref().unwrap().items[..],[DataItem::Ptr{symbol,addend:a}] if symbol=="stack" && *a==addend),
                "{target:?}: {name}"
            );
        }
    }
}
#[test]
fn direct_pointer_truth_and_weak_relocation_binding_stay_distinct() {
    let source = "struct S{int a,b;};struct S object;int direct=&object.b?1:0;extern long optional __attribute__((weak));unsigned long plus=(unsigned long)&optional+4;";
    for target in Target::NATIVE {
        let m = compile(source, target, false);
        let optional = m.data.iter().find(|d| d.name == "optional").unwrap();
        assert!(optional.weak && optional.init.is_none());
        let plus = m.data.iter().find(|d| d.name == "plus").unwrap();
        assert!(
            matches!(&plus.init.as_ref().unwrap().items[..],[DataItem::Ptr{symbol,addend:4}] if symbol=="optional")
        );
    }
}
#[test]
fn effects_variables_wide_intermediates_and_unrepresentable_addresses_reject() {
    for source in [
        "unsigned effect(void);int x=__builtin_bswap16((effect(),0x0800));",
        "unsigned n;int x=__builtin_bswap16(n);",
        "unsigned effect(void);int f(int n){switch(n){case __builtin_bswap16((effect(),0x0800)):return 1;}return 0;}",
        "int x;int v=__builtin_bswap16((unsigned long)&x);",
        "int a,b;unsigned long value=(unsigned long)&a+(unsigned long)&b;",
        "int a;unsigned long value=(unsigned long)&a-8;",
        "int a;struct S{unsigned long bits:1;};struct S value={(unsigned long)&a+4};",
        "int a;unsigned long value=(unsigned long)&a+4294967296UL;",
        "int a;unsigned int value=(unsigned int)&a+4;",
        "int a;unsigned long value=((unsigned long)&a+4)&~7UL;",
        "int a;int value=((unsigned long)&a+4)?1:0;",
        "int a;int value=!((unsigned long)&a+4);",
        "int a;int value=(void *)((unsigned long)&a+4)?1:0;",
        "void *f(void *p){return __builtin_assume_aligned(p,__builtin_bswap16((0,0x0800)));}",
        "int a;extern int weak __attribute__((weak));unsigned long value=&weak?(unsigned long)&a+4:0;",
        "int a;void effect(void);unsigned long value=(effect(),(unsigned long)&a+4);",
    ] {
        assert!(
            keel_c::compile(
                source,
                "not-constant.c",
                keel_c::Options {
                    target: Target::X86_64LinuxGnu,
                    debug_info: false,
                    ..Default::default()
                }
            )
            .is_err(),
            "accepted {source}"
        );
    }
}
#[test]
fn constants_and_runtime_operations_match_clang_and_native_execution() {
    let source = format!(
        "{SWAPS}\n{ADDRESSES}\n{SIGNALING_NANS}\nint test(void){{int n=check_swaps();if(!n)n=check_addresses();return n?n:check_signaling();}}"
    );
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("constant-expressions");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("source.c"), &source).unwrap();
    fs::write(
        dir.join("main.c"),
        "extern int test(void);int main(void){return test();}",
    )
    .unwrap();
    for target in Target::NATIVE {
        for debug in [false, true] {
            let mut m = compile(&source, target, debug);
            for optimize in [false, true] {
                if optimize {
                    keel_opt::optimize(&mut m).unwrap();
                }
                let assembly = keel_codegen::compile(&m, target).unwrap();
                if Some(target) == Target::host() {
                    fs::write(dir.join("generated.s"), &assembly).unwrap();
                    let output = Command::new("clang")
                        .arg(dir.join("generated.s"))
                        .arg(dir.join("main.c"))
                        .arg("-o")
                        .arg(dir.join("run"))
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    assert!(
                        Command::new(dir.join("run")).status().unwrap().success(),
                        "{target:?}: debug={debug}, optimize={optimize}"
                    );
                }
                if target == Target::X86_64LinuxGnu {
                    let object = format!("constant-{debug}-{optimize}.o");
                    keel_test_support::native_program!(format!("constant-{debug}-{optimize}"))
                        .file(
                            "main.c",
                            "extern int test(void);int main(void){return test();}",
                        )
                        .file(&*object, keel_asm::x86::assemble_object(&assembly).unwrap())
                        .link(["main.c", &object])
                        .check();
                }
            }
        }
    }
    let result = Command::new("clang")
        .args(["-O2"])
        .arg(dir.join("source.c"))
        .arg(dir.join("main.c"))
        .arg("-o")
        .arg(dir.join("reference"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        Command::new(dir.join("reference"))
            .status()
            .unwrap()
            .success()
    );
}
/// The little-endian bytes stored for a static object.
fn stored(m: &keel_ir::Module, name: &str) -> Vec<u8> {
    let data = m.data.iter().find(|d| d.name == name).unwrap();
    let mut out = Vec::new();
    for item in &data.init.as_ref().unwrap().items {
        match item {
            DataItem::Bytes(b) => out.extend_from_slice(b),
            DataItem::Zero(n) => out.resize(out.len() + *n as usize, 0),
            DataItem::Int { ty, value } => {
                out.extend_from_slice(&value.to_le_bytes()[..ty.bytes().unwrap() as usize])
            }
            other => panic!("{name}: {other:?}"),
        }
    }
    out
}

#[test]
fn unicode_literals_have_fixed_types_and_code_units() {
    let src = r#"
        _Static_assert(_Generic(u'x', unsigned short: 1, default: 0), "char16_t");
        _Static_assert(_Generic(U'x', unsigned int: 1, default: 0), "char32_t");
        _Static_assert(sizeof(u"hi") == 6 && sizeof(U"hi") == 12, "size");
        unsigned short a[] = "A" u"\0\U00010400" "é";
        unsigned int b[] = U"\U00010400";
    "#;
    for short_wchar in [false, true] {
        let module = keel_c::compile_with_language(
            src,
            "utf.c",
            Default::default(),
            Default::default(),
            Default::default(),
            keel_c::LanguageOptions {
                character_types: keel_c::CharacterTypes {
                    short_wchar,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            stored(&module, "a"),
            [65, 0, 0, 0, 1, 216, 0, 220, 233, 0, 0, 0]
        );
        assert_eq!(stored(&module, "b"), [0, 4, 1, 0, 0, 0, 0, 0]);
    }
    for src in [
        r#"int x = u'\U00010400';"#,
        r#"int x = sizeof(u"a" U"b");"#,
        r#"unsigned int a[] = u"x";"#,
        r#"unsigned short b[] = U"x";"#,
        r#"int x = sizeof(u"\ud800");"#,
        r#"int x = sizeof("\xc3\xa9" u"x");"#,
    ] {
        assert!(
            keel_c::compile(src, "bad.c", Default::default()).is_err(),
            "{src}"
        );
    }
}

#[test]
fn literal_runs_preserve_designators_and_integer_conversions() {
    let m = compile(
        r#"
        unsigned char bytes[] = {1, 258, 3, 4, [1]=11, 12, [4 ... 6]=9, 10, 2+5, 200};
        unsigned short nested[][2] = {{1, 258}, {65535, 4}};
        _Bool flags[] = {0, 256, 2};
    "#,
        Target::default(),
        false,
    );
    assert_eq!(stored(&m, "bytes"), [1, 11, 12, 4, 9, 9, 9, 10, 7, 200]);
    assert_eq!(stored(&m, "nested"), [1, 0, 2, 1, 255, 255, 4, 0]);
    assert_eq!(stored(&m, "flags"), [0, 1, 1]);
}

#[test]
fn nan_payloads_keep_low_bits_and_evaluate_dynamic_arguments_once() {
    let m = compile(
        r#"
        double d = __builtin_nan("0x1234");
        float f = __builtin_nanf("017");
        float high = __builtin_nanf("0x800001");
        float sf = __builtin_nansf("0x400000");
        double sd = __builtin_nans("");
        double sl = __builtin_nansl("0x8000000000001");
        double wide = __builtin_nansf("1");
        float narrow = __builtin_nans("1");
        double rounded = (double)(float)__builtin_nans("0x0123456789");
        double nan(const char *);
        float nansf(const char *);
        const char *probe(void);
        double dynamic(void) { return __builtin_nan(probe()); }
        float signal(void) { return __builtin_nansf(probe()); }
    "#,
        Target::default(),
        false,
    );
    assert_eq!(stored(&m, "d"), 0x7ff8_0000_0000_1234_u64.to_le_bytes());
    assert_eq!(stored(&m, "f"), 0x7fc0_000f_u32.to_le_bytes());
    assert_eq!(stored(&m, "high"), 0x7fc0_0001_u32.to_le_bytes());
    assert_eq!(stored(&m, "sf"), 0x7fa0_0000_u32.to_le_bytes());
    assert_eq!(stored(&m, "sd"), 0x7ff4_0000_0000_0000_u64.to_le_bytes());
    assert_eq!(stored(&m, "sl"), 0x7ff0_0000_0000_0001_u64.to_le_bytes());
    assert_eq!(stored(&m, "wide"), 0x7ff8_0000_2000_0000_u64.to_le_bytes());
    assert_eq!(stored(&m, "narrow"), 0x7fc0_0000_u32.to_le_bytes());
    assert_eq!(
        stored(&m, "rounded"),
        0x7ff8_0001_2000_0000_u64.to_le_bytes()
    );
    let ir = m.to_string();
    assert_eq!(ir.matches("call @probe()").count(), 2, "{ir}");
    assert_eq!(ir.matches("call @nansf(").count(), 1, "{ir}");
    assert_eq!(ir.matches("call @nan(").count(), 1, "{ir}");
    let invalid = "float f(const char *p) { return __builtin_nansf(p); }";
    assert!(keel_c::compile(invalid, "nan.c", Default::default()).is_err());
}

/// The zeros after the last initializer are one item, whatever their number.
#[test]
fn zero_storage_is_stored_by_size() {
    let m = compile(
        "char heap[4000000000u]; int a[100000000] = {1}; int b[4] = {1, 0}; struct { char c[3]; } e;",
        Target::default(),
        false,
    );
    for (name, want) in [
        ("heap", vec![DataItem::Zero(4_000_000_000)]),
        (
            "a",
            vec![DataItem::Bytes(vec![1]), DataItem::Zero(399_999_999)],
        ),
        ("b", vec![DataItem::Bytes(vec![1]), DataItem::Zero(15)]),
        ("e", vec![DataItem::Zero(3)]),
    ] {
        let data = m.data.iter().find(|d| d.name == name).unwrap();
        assert_eq!(data.init.as_ref().unwrap().items, want, "{name}");
    }
}
/// Members of small and large records are found in different ways.
#[test]
fn members_are_found_by_name_in_records_of_any_size() {
    for n in [1, 40] {
        let many = |prefix: &str| {
            (0..n)
                .map(|i| format!("char {prefix}{i};"))
                .collect::<String>()
        };
        let m = compile(
            &format!(
                "struct S {{ {} int : 8; struct {{ char x; union {{ char y; char z; }}; }}; {} char last; }};
                 struct S s = {{ .a0 = 1, .z = 2, 3, .last = 4 }};
                 int f(struct S *p) {{ return p->y + p->last; }}",
                many("a"),
                many("b")
            ),
            Target::default(),
            false,
        );
        let mut want = vec![0; 2 * n + 4];
        want[0] = 1;
        want[n + 2] = 2;
        want[n + 3] = 3;
        want[2 * n + 3] = 4;
        assert_eq!(stored(&m, "s"), want);
    }
    compile(
        "unsigned f(__builtin_va_list a) { return a->gp_offset; }",
        Target::X86_64LinuxGnu,
        false,
    );
}
#[test]
fn shift_counts_outside_the_width_are_not_constant() {
    for source in [
        "int x = 1 << 32;",
        "int x = 1 >> 32;",
        "enum { E = 1LL << 64 };",
        "long x = 1L << -1;",
        "unsigned x = 1u >> -1;",
        "int f(int n){switch(n){case 1 << -1:return 1;}return 0;}",
        "_Static_assert((1 << 40) == 0, \"\");",
        "char a[1 + (2 >> 33)];",
    ] {
        let result = keel_c::compile(source, "shift.c", keel_c::Options::default());
        assert!(result.is_err(), "accepted {source}");
    }
    let m = compile(
        "int min = 1 << 31; long top = 1L << 63; unsigned u = 1u << 31; int s = -8 >> 3;",
        Target::default(),
        false,
    );
    assert_eq!(stored(&m, "min"), i32::MIN.to_le_bytes());
    assert_eq!(stored(&m, "top"), i64::MIN.to_le_bytes());
    assert_eq!(stored(&m, "u"), (1u32 << 31).to_le_bytes());
    assert_eq!(stored(&m, "s"), (-1i32).to_le_bytes());
}
#[test]
fn out_of_range_float_conversions_saturate() {
    let m = compile(
        "_Static_assert((int)1e10 == 2147483647, \"\");\
         _Static_assert((int)-1e10 == -2147483647 - 1, \"\");\
         _Static_assert((unsigned)-1.0 == 0, \"\");\
         _Static_assert((int)(0.0 / 0.0) == 0, \"\");\
         _Static_assert((unsigned char)300.0 == 255, \"\");\
         _Static_assert((long)1e30 == 0x7fffffffffffffffL, \"\");\
         _Static_assert((unsigned long)1e30 == 0xffffffffffffffffUL, \"\");\
         int big = 1e10; unsigned neg = -1.0; int nan = 0.0 / 0.0; short low = -1e9;",
        Target::default(),
        false,
    );
    assert_eq!(stored(&m, "big"), i32::MAX.to_le_bytes());
    assert_eq!(stored(&m, "neg"), 0u32.to_le_bytes());
    assert_eq!(stored(&m, "nan"), 0i32.to_le_bytes());
    assert_eq!(stored(&m, "low"), i16::MIN.to_le_bytes());
}
#[test]
fn integer_constants_are_exact_at_128_bits() {
    let m = compile(
        "_Static_assert(__builtin_bswap64((((unsigned __int128)1 << 64) >> 1)) == 0x80, \"\");\
         unsigned __int128 ones = -1;\
         unsigned __int128 low = 0xffffffffffffffffull;\
         unsigned __int128 bit70 = (unsigned __int128)1 << 70;\
         unsigned __int128 third = ((unsigned __int128)1 << 64) / 3;\
         __int128 bit63 = (__int128)1 << 63;\
         __int128 shifted = ((__int128)-1 << 100) >> 64;\
         unsigned __int128 mixed = 0xffffffffffffffffull + (unsigned __int128)1;\
         double wide = (double)(unsigned __int128)-1;\
         float inf = (float)(unsigned __int128)-1;\
         unsigned __int128 from_double = (unsigned __int128)1e30;\
         __int128 negative = (__int128)-1e30;\
         unsigned long narrowed = (unsigned long)(((unsigned __int128)5 << 64) | 7);",
        Target::default(),
        false,
    );
    let le = |v: u128| v.to_le_bytes().to_vec();
    assert_eq!(stored(&m, "ones"), le(u128::MAX));
    assert_eq!(stored(&m, "low"), le(u64::MAX.into()));
    assert_eq!(stored(&m, "bit70"), le(1 << 70));
    assert_eq!(stored(&m, "third"), le((1 << 64) / 3));
    assert_eq!(stored(&m, "bit63"), le(1 << 63));
    assert_eq!(stored(&m, "shifted"), le((-1i128 << 36) as u128));
    assert_eq!(stored(&m, "mixed"), le(1 << 64));
    assert_eq!(stored(&m, "wide"), 2f64.powi(128).to_le_bytes());
    assert_eq!(stored(&m, "inf"), f32::INFINITY.to_le_bytes());
    assert_eq!(
        stored(&m, "from_double"),
        le(1_000_000_000_000_000_019_884_624_838_656)
    );
    assert_eq!(
        stored(&m, "negative"),
        le(-1_000_000_000_000_000_019_884_624_838_656i128 as u128)
    );
    assert_eq!(stored(&m, "narrowed"), 7u64.to_le_bytes());
}
#[test]
fn consumers_check_exact_128_bit_values() {
    compile(
        "_Static_assert(((unsigned __int128)1 << 64) > 1, \"\");\
         _Static_assert((unsigned __int128)1 << 64, \"\");\
         _Static_assert(!((unsigned __int128)1 << 64 >> 65), \"\");\
         char fits[((unsigned __int128)1 << 64) >> 60];\
         struct S { unsigned v : ((unsigned __int128)1 << 64) >> 59; };\
         int a[4] = { [((unsigned __int128)1 << 64) >> 63] = 1 };\
         typedef int v4 __attribute__((vector_size(((unsigned __int128)1 << 64) >> 60)));\
         _Static_assert(sizeof(fits) == 16 && sizeof(struct S) == 4 && sizeof(v4) == 16, \"\");",
        Target::default(),
        false,
    );
    for (source, expected) in [
        ("char a[(unsigned __int128)1 << 64];", "too large"),
        ("char a[-(__int128)1 << 64];", "negative"),
        (
            "_Static_assert((unsigned __int128)1 << 64 >> 65, \"\");",
            "failed",
        ),
        (
            "struct S { unsigned v : (unsigned __int128)1 << 64 | 1; };",
            "bit-field",
        ),
        (
            "int a[4] = { [((unsigned __int128)1 << 64) + 1] = 1 };",
            "designator",
        ),
        (
            "typedef int v __attribute__((vector_size(((unsigned __int128)1 << 64) + 16)));",
            "vector_size",
        ),
    ] {
        let err = keel_c::compile(source, "exact.c", keel_c::Options::default()).unwrap_err();
        assert!(err.message.contains(expected), "{source}: {err}");
    }
}

#[test]
fn correctness_soundness_regressions() {
    // 1 & 2. Target default char signedness and signed 32-bit wchar_t sign extension.
    compile(
        r#"
        _Static_assert('\xff' == 255, "aarch64 linux plain char is unsigned");
        _Static_assert(L'\xffffffff' > 0, "aarch64 linux wchar_t is unsigned");
        int f(void) { char c = '\xff'; return c == '\xff'; }
        "#,
        Target::Aarch64LinuxGnu,
        false,
    );
    for target in [Target::X86_64LinuxGnu, Target::Aarch64AppleDarwin] {
        compile(
            r#"
            _Static_assert('\xff' == -1, "signed plain char");
            _Static_assert(L'\xffffffff' < 0 && L'\xffffffff' == -1, "signed 32-bit wchar_t");
            "#,
            target,
            false,
        );
    }

    // 4. SysV packed zero-length array and array of packed structs compile cleanly.
    let sysv = compile(
        r#"
        struct __attribute__((packed)) Z { char a; int b[0]; };
        struct __attribute__((packed)) P { short s; char c; };
        struct A { struct P arr[2]; };
        struct Z id_z(struct Z z) { return z; }
        struct A id_a(struct A a) { return a; }
        "#,
        Target::X86_64LinuxGnu,
        false,
    );
    keel_codegen::compile(&sysv, Target::X86_64LinuxGnu).unwrap();

    // 5. _Bool 0/1 invariant: reject string init into _Bool[] and out-of-range enum : _Bool.
    compile(
        "enum B : _Bool { F = 0, T = 1 }; _Static_assert(F == 0 && T == 1, \"\");",
        Target::X86_64LinuxGnu,
        false,
    );
    for (src, expected) in [
        ("_Bool b[] = \"abc\";", "incompatible string element type"),
        ("enum B : _Bool { A = 2 };", "does not fit"),
        ("enum B : _Bool { A, B, C };", "does not fit"),
        ("enum B : _Bool { A = -1 };", "does not fit"),
    ] {
        for target in Target::NATIVE {
            let err = keel_c::compile(
                src,
                "bool-invariant.c",
                keel_c::Options {
                    target,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(err.message.contains(expected), "{target:?} {src}: {err}");
        }
    }

    // 7. Postfix bit-field ++/-- applies integer promotion just like prefix ++/--.
    compile(
        r#"
        struct S { unsigned bf : 4; unsigned full : 32; };
        void check_bf(struct S s) {
            _Static_assert(_Generic((s.bf++ + 0), int: 1, default: 0), "postfix inc");
            _Static_assert(_Generic((s.bf-- + 0), int: 1, default: 0), "postfix dec");
            _Static_assert(_Generic((++s.bf + 0), int: 1, default: 0), "prefix inc");
            _Static_assert(_Generic((s.full++ + 0), unsigned int: 1, default: 0), "32-bit");
        }
        "#,
        Target::X86_64LinuxGnu,
        false,
    );

    // 9. Out-of-bounds constant vector lane indices are rejected; in-bounds and
    // runtime indices compile and verify cleanly.
    for bad in [
        "typedef int v4 __attribute__((vector_size(16))); int f(v4 v) { return v[-1]; }",
        "typedef int v4 __attribute__((vector_size(16))); int f(v4 v) { return v[4]; }",
        "typedef int v4 __attribute__((vector_size(16))); int f(v4 v) { return v[256]; }",
    ] {
        let err = keel_c::compile(bad, "vec-oob.c", Default::default()).unwrap_err();
        assert!(err.message.contains("out of range"), "{bad}: {err}");
    }
    for target in Target::NATIVE {
        let m = compile(
            r#"
            typedef int v4 __attribute__((vector_size(16)));
            int lane(v4 v, int pick) {
                return pick ? v[pick] : v[2];
            }
            "#,
            target,
            false,
        );
        assert!(m.to_string().contains("vextract"), "{target:?}: {m}");
        keel_codegen::compile(&m, target).unwrap();
    }

    // 10.1 Shift rhs promotes independently of lhs without truncating.
    compile(
        r#"
        _Static_assert((1 << 2ULL) == 4, "valid wide shift count");
        int f(int x, unsigned long long n) { return x << n; }
        int g(int x, unsigned __int128 n) { return x >> n; }
        "#,
        Target::X86_64LinuxGnu,
        false,
    );
    assert!(
        keel_c::compile(
            "int x = 1 << (1ULL << 32);",
            "shift-oob.c",
            Default::default()
        )
        .is_err()
    );

    // 10.2 _Complex + long double usual arithmetic conversions preserve LongDouble
    // instead of collapsing to _Complex double.
    compile(
        r#"
        _Static_assert(_Generic((_Complex double)0 + 1.0L, _Complex double: 0, default: 1), "");
        _Static_assert(_Generic((_Complex float)0 + 1.0L, _Complex double: 0, _Complex float: 0, default: 1), "");
        "#,
        Target::Aarch64AppleDarwin,
        false,
    );

    // 10.3 eval.rs: float single-precision folding, checked 64-bit PtrAdd/Member,
    // and unsigned uintptr_t relocation comparisons.
    compile(
        r#"
        _Static_assert((1.0f / 3.0f) == (float)(1.0f / 3.0f), "");
        extern int g;
        _Static_assert(((unsigned long)&g + 8) == ((unsigned long)&g + 8), "same reloc eq");
        _Static_assert(((unsigned long)&g + 8) != (unsigned long)&g, "same reloc ne");
        "#,
        Target::X86_64LinuxGnu,
        false,
    );
    for src in [
        "extern char x; char *p = (&x + 0x7fffffffffffffffLL) + 1;",
        "extern int x; int c = ((unsigned long)&x + 0x8000000000000000UL) < (unsigned long)&x;",
        "extern int x; int c = ((unsigned long)&x + 8) < (unsigned long)&x;",
    ] {
        assert!(
            keel_c::compile(src, "eval-edge.c", Default::default()).is_err(),
            "unexpectedly folded: {src}"
        );
    }

    // 10.5 StructDef::find const propagation on anonymous struct/union members.
    compile(
        "struct S { const struct { int x; }; }; int rd(struct S *s) { return s->x; }",
        Target::X86_64LinuxGnu,
        false,
    );
    for src in [
        "struct S { const struct { int x; }; }; void wr(struct S *s) { s->x = 1; }",
        "struct S { const union { struct { int x; }; }; }; void wr(struct S *s) { s->x = 1; }",
    ] {
        assert!(
            keel_c::compile(src, "anon-const.c", Default::default()).is_err(),
            "accepted write to const anonymous member: {src}"
        );
    }

    // 10.6 Reject sizeof(s.bf) and stop sizeof((T){...}) from allocating live stack slots.
    for src in [
        "struct S { int bf : 3; }; unsigned long f(struct S s) { return sizeof(s.bf); }",
        "struct S { int bf : 3; }; unsigned long f(struct S s) { return sizeof((s.bf)); }",
    ] {
        let err = keel_c::compile(src, "bf-sizeof.c", Default::default()).unwrap_err();
        assert!(err.message.contains("bit-field"), "{src}: {err}");
    }
    let no_slot = compile(
        r#"
        unsigned long f(void) { return sizeof((char[1024]){0}); }
        unsigned long g(void) { return sizeof((char[1ULL << 33]){0}); }
        "#,
        Target::X86_64LinuxGnu,
        false,
    );
    for func in &no_slot.functions {
        assert_eq!(
            func.stack_slots().count(),
            0,
            "unevaluated compound literal allocated stack slot in {}",
            func.name
        );
    }

    // 10.9 __c11_atomic_fetch_{and,or,xor} reject _Atomic(T *) pointer operands.
    compile(
        r#"
        int *ok_add(_Atomic(int *) *p) { return __c11_atomic_fetch_add(p, 1, 5); }
        int *ok_sub(_Atomic(int *) *p) { return __c11_atomic_fetch_sub(p, 1, 5); }
        int *ok_gcc(int **p) { return __atomic_fetch_and(p, 1, 5); }
        "#,
        Target::X86_64LinuxGnu,
        false,
    );
    for op in ["and", "or", "xor"] {
        let src =
            format!("int *bad(_Atomic(int *) *p) {{ return __c11_atomic_fetch_{op}(p, 1, 5); }}");
        let err = keel_c::compile(&src, "c11-atomic-ptr.c", Default::default()).unwrap_err();
        assert!(err.message.contains("not a pointer"), "{src}: {err}");
    }
}
