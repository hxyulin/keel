//! GNU bit-search and digit builtins keep their widths and evaluate once.
use keel_ir::Target;
use std::{fs, path::Path, process::Command};
const SOURCE: &str = r#"
_Static_assert(__builtin_ffs(0)==0,"zero");
_Static_assert(__builtin_ffs(0x80000000U)==32,"sign bit");
_Static_assert(__builtin_ffsl(1UL<<40)==41,"long");
_Static_assert(__builtin_ffsll(1ULL<<63)==64,"long long");
_Static_assert(__builtin_ffs(1ULL<<32)==0,"convert to int first");
_Static_assert(__builtin_ffsll(-8)==4,"signed conversion");
_Static_assert(__builtin_clz(1024)==21 && __builtin_clz(-1)==0 && __builtin_clzll(1)==63,"clz");
_Static_assert(__builtin_ctz(16)==4 && __builtin_ctzl(1L<<40)==40,"ctz");
_Static_assert(__builtin_popcount(-1)==32 && __builtin_popcountll(-1)==64 && __builtin_popcount(0)==0,"popcount");
_Static_assert(__builtin_parity(7)==1 && __builtin_parityl(3)==0 && __builtin_parityll(-1)==0,"parity");
_Static_assert(__builtin_clrsb(0)==31 && __builtin_clrsbl(-1)==63 && __builtin_clrsbll(1LL<<40)==22,"clrsb");
enum { LOG=31-__builtin_clz(1024) };
static int bits=__builtin_popcount(7);
static char slots[__builtin_ctz(16)];
_Static_assert(LOG==10 && sizeof slots==4,"constants");
_Static_assert(__builtin_isdigit('0') && __builtin_isdigit('9'),"digits");
_Static_assert(!__builtin_isdigit('/') && !__builtin_isdigit(':') && !__builtin_isdigit(-1),"non digits");
static int calls;
static long long next(void){++calls;return 1LL<<40;}
int find32(int n){return __builtin_ffs(n);}
int findlong(long n){return __builtin_ffsl(n);}
int find64(long long n){return __builtin_ffsll(n);}
int parity(unsigned n){return 42;}
int signbits(int n){return __builtin_clrsb(n);}
int digit(int n){return !!__builtin_isdigit(n);}
struct S{int n;};
typedef const struct S *ConstPointer;
_Static_assert(_Generic((ConstPointer)0,struct S *:0,ConstPointer:1),"typedef qualifiers");
_Static_assert(_Generic((struct S *const)0,struct S *:1,default:0),"outer qualifiers dropped");
_Static_assert(_Generic((volatile struct S *)0,struct S *:0,volatile struct S *:1),"volatile differs");
_Static_assert(_Generic((const struct S **)0,struct S **:0,const struct S **:1),"nested qualifier");
int generic_write(struct S *p){_Generic((p), const struct S *: (const struct S *)(p), default: (struct S *)(p))->n++;return p->n;}
_Static_assert(_Generic((struct S *)0,const struct S *:0,struct S *:1),"pointee const differs");
_Static_assert(_Generic((const struct S *)0,struct S *:0,const struct S *:1),"const pointee");
int test(void){
    unsigned long long samples[]={0,1,2,3,8,0x80000000ULL,0x100000000ULL,1ULL<<63,~0ULL};
    for(unsigned j=0;j<9;++j){
        unsigned long long n=samples[j]; int want=0;
        if(n){want=1;while(!(n&1)){++want;n>>=1;}}
        if(find64(samples[j])!=want || findlong(samples[j])!=want)return 1;
        unsigned m=samples[j];want=0;
        if(m){want=1;while(!(m&1)){++want;m>>=1;}}
        if(find32(samples[j])!=want)return 2;
    }
    for(int n=-1;n<256;++n)if(digit(n)!=(n>=48&&n<=57))return 3;
    calls=0;if(__builtin_ffsll(next())!=41||calls!=1)return 4;
    calls=0;if(__builtin_isdigit((calls++,'5'))==0||calls!=1)return 5;
    struct S s={12};if(generic_write(&s)!=13)return 7;
    calls=0;if(__builtin_constant_p(__builtin_ffsll((calls++,8)))||calls)return 6;
    if(bits!=3)return 8;
    calls=0;if(__builtin_parityll(next())!=1||calls!=1||__builtin_parity(0)!=0)return 9;
    calls=0;if(__builtin_clrsbll(next())!=22||calls!=1)return 10;
    if(signbits(0)!=31||signbits(-1)!=31||signbits(-2)!=30||signbits(0x80000000)!=0)return 11;
    return 0;
}
"#;
fn compile(source: &str, target: Target, debug: bool) -> keel_ir::Module {
    let m = keel_c::compile(
        source,
        "integer-builtins.c",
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
fn builtin_capabilities_and_invalid_calls_match_support() {
    let queries = "__has_builtin(__builtin_ffs) __has_builtin(__builtin_ffsl) __has_builtin(__builtin_ffsll) __has_builtin(__builtin_isdigit) __has_builtin(__builtin_parityll) __has_builtin(__builtin_clrsb)";
    for target in Target::ALL {
        let text = keel_c::preprocess(
            queries,
            "capabilities.c",
            &keel_c::PreprocessOptions {
                target,
                ..Default::default()
            },
        )
        .unwrap();
        let values: Vec<_> = text
            .lines()
            .filter(|line| !line.starts_with('#'))
            .flat_map(str::split_whitespace)
            .filter(|token| matches!(*token, "0" | "1"))
            .collect();
        assert_eq!(
            values,
            if target == Target::Wasm32UnknownUnknown {
                vec!["0"; 6]
            } else {
                vec!["1"; 6]
            },
            "{target:?}: {text}"
        );
    }
    for source in [
        "int f(void){return __builtin_ffs();}",
        "int f(void){return __builtin_isdigit(1,2);}",
        "int x;int value=__builtin_ffs(x);",
        "int value=__builtin_clz(0);",
        "int value=__builtin_ctzl(0);",
        "struct S{int n;};int f(const struct S *p){_Generic(p,struct S *:(struct S *)p,default:p)->n++;return 0;}",
        "int side(void);int value=__builtin_ffs((side(),8));",
    ] {
        assert!(
            keel_c::compile(
                source,
                "invalid.c",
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
    // Wide intermediates fold exactly: (2^64 >> 1) is bit 63.
    keel_c::compile(
        "_Static_assert(__builtin_ffsll((((unsigned __int128)1<<64)>>1)) == 64, \"\");\
         _Static_assert(__builtin_bswap16(1 ? 0x0800 : 0) == 8, \"\");",
        "wide.c",
        keel_c::Options {
            target: Target::X86_64LinuxGnu,
            ..Default::default()
        },
    )
    .unwrap();
}
#[test]
fn bit_search_and_digit_tests_match_native_reference() {
    let source = SOURCE.to_owned();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("integer-builtins");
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
                    let object = format!("integer-{debug}-{optimize}.o");
                    keel_test_support::native_program!(format!("integer-{debug}-{optimize}"))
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
    // Clang does not implement GCC's isdigit builtin. Its reference uses a
    // decimal-range expression; generated code is also checked for every byte.
    let result = Command::new("clang")
        .args(["-O2", "-D__builtin_isdigit(x)=((unsigned)(x)-48U<10U)"])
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

#[test]
fn builtins_call_only_library_functions() {
    let compile = |source: &str| {
        let options = keel_c::Options {
            target: Target::X86_64LinuxGnu,
            ..Default::default()
        };
        keel_c::compile(source, "library.c", options)
    };
    for source in [
        "int paritylll(unsigned x){return 42;} int f(unsigned x){return __builtin_paritylll(x);}",
        "static unsigned rotateleft32(unsigned x,unsigned n){return __builtin_rotateleft32(x,n);} unsigned f(void){return rotateleft32(1,2);}",
        "static int toupper(int c){return 1;} int f(int c){return __builtin_toupper(c);}",
        "static void *memcpy(void *d,const void *s,unsigned long n){return d;} void *f(void){return (void *)__builtin_memcpy;}",
    ] {
        let error = compile(source).unwrap_err().to_string();
        assert!(
            error.contains("is not supported") || error.contains("library function"),
            "{source}: {error}"
        );
    }
    // A fortified builtin drops the bound and the flag, wherever they are.
    let module = compile(
        "unsigned long strlen(const char *); float sinf(float);
         int snprintf(char *, unsigned long, const char *, ...);
         char *strcpy(char *, const char *);
         unsigned long f(const char *s) { return __builtin_strlen(s); }
         float g(float x) { return __builtin_sinf(x); }
         int h(char *d, int n) { return __builtin___snprintf_chk(d, 20, 1, 99, \"%d\", n); }
         char *i(char *d, char *s) { return __builtin___strcpy_chk(d, s, 99); }",
    )
    .unwrap();
    let text = module.to_string();
    for call in ["@strlen(v0)", "@sinf(v0)", "@strcpy(v0, v1)"] {
        assert!(text.contains(call), "{text}");
    }
    assert!(!text.contains(", 99"), "{text}");
    let h = module.functions.iter().find(|f| f.name == "h").unwrap();
    assert!(h.layout_insts().any(|(_, i)| matches!(
        h.inst_data(i),
        keel_ir::InstData::Call { args, .. } if args.len() == 4
    )));
}
