//! Architectural F16C access uses raw half bits and explicit rounding controls.
use crate::common;
use keel_asm_ir::x86::{CpuLevel, Features};
use keel_codegen::{
    CodegenPipeline, SelectionTier,
    regalloc::{AllocationTier, Pools},
    x86_features::FeatureSelector,
};
use keel_test_support::{native, native_program};
use std::{fs, process::Command};
const EMPTY: Pools = Pools {
    caller_saved: &[],
    callee_saved: &[],
    float_caller_saved: &[],
    float_callee_saved: &[],
};
fn source() -> String {
    let mut s = String::new();
    for wide in [false, true] {
        let (width, raw, fp) = if wide {
            (256, "i16x8", "f32x8")
        } else {
            (128, "i64", "f32x4")
        };
        s += &format!(
            "func @from_half{width}(ptr,ptr) {{\nblock0(v0:ptr,v1:ptr):\n v2 = load.{raw} align 1 v0\n v3 = intrinsic x86_f16c_ph_to_ps{width}(v2)\n store align 1 v3,v1\n return\n}}\n"
        );
        for mode in 0..8 {
            s += &format!(
                "func @to_half{width}_{mode}(ptr,ptr) {{\nblock0(v0:ptr,v1:ptr):\n v2 = load.{fp} align 1 v0\n v3 = iconst.i32 {mode}\n v4 = intrinsic x86_f16c_ps_to_ph{width}(v2,v3)\n store align 1 v4,v1\n return\n}}\n"
            );
        }
    }
    s
}
fn harness() -> String {
    let mut c = String::from(
        "#include <immintrin.h>\n#include <stdint.h>\nextern void *memcpy(void*,const void*,__SIZE_TYPE__);\nextern int memcmp(const void*,const void*,__SIZE_TYPE__);\n",
    );
    let mut main = String::from(
        "int main(void){unsigned saved=_mm_getcsr();_mm_setcsr((saved|0x1f80)&~0x8040);\n",
    );
    for wide in [false, true] {
        let (width, n, rawbytes) = if wide { (256, 8, 16) } else { (128, 4, 8) };
        c += &format!("extern void from_half{width}(const void*,void*);\n");
        for mode in 0..8 {
            c += &format!("extern void to_half{width}_{mode}(const void*,void*);\n");
        }
        let from = if wide {
            "_mm256_cvtph_ps(_mm_loadu_si128((const __m128i*)a))"
        } else {
            "_mm_cvtph_ps(_mm_loadl_epi64((const __m128i*)a))"
        };
        let vtype = if wide { "__m256" } else { "__m128" };
        main += &format!(
            "{{uint16_t a[8];unsigned char out[66];for(unsigned k=0;k<65536;k+={n}){{for(unsigned i=0;i<{n};i++)a[i]=k+i;for(unsigned i=0;i<66;i++)out[i]=0x5a;unsigned csr=_mm_getcsr()&~63u;_mm_setcsr(csr);volatile {vtype} e={from};unsigned ef=_mm_getcsr()&63;_mm_setcsr(csr);from_half{width}(a,out+1);unsigned rf=_mm_getcsr()&63;if(memcmp(out+1,(const void*)&e,{n}*4)||ef!=rf)return 10;if(out[0]!=0x5a||out[1+{n}*4]!=0x5a)return 11;}}}}\n"
        );
        for mode in 0..8 {
            let to = if wide {
                format!("_mm256_cvtps_ph(_mm256_loadu_ps(a),{mode})")
            } else {
                format!("_mm_cvtps_ph(_mm_loadu_ps(a),{mode})")
            };
            main += &format!(
                "{{float a[8];unsigned char out[34];uint32_t edges[]={{0,0x80000000,0x7f800000,0xff800000,0x7fc00001,0x7f800001,0x33800000,0x33000000,0x477fe000,0x477ff000,0x387fc000,0x38800000,0x3f801000,0x3f803000,0x80000001,1}};uint32_t rng=12345;for(unsigned round=0;round<4;round++)for(unsigned k=0;k<2048;k++){{for(unsigned i=0;i<{n};i++){{rng=rng*1664525u+1013904223u;uint32_t b=k<16?edges[(k+i)%16]:rng;memcpy(&a[i],&b,4);}}for(unsigned i=0;i<34;i++)out[i]=0x5a;unsigned csr=((saved|0x1f80)&~(0x8040|0x603f))|(round<<13);_mm_setcsr(csr);volatile __m128i e={to};unsigned ef=_mm_getcsr()&63;_mm_setcsr(csr);to_half{width}_{mode}(a,out+1);unsigned rf=_mm_getcsr()&63;if(memcmp(out+1,(const void*)&e,{rawbytes})||ef!=rf)return 20+{mode};if(out[0]!=0x5a||out[1+{rawbytes}]!=0x5a)return 30;}}}}\n"
            );
        }
    }
    c + &main + "_mm_setcsr(saved);return 0;}\n"
}
fn object(
    source: &str,
    s: SelectionTier,
    a: AllocationTier,
    empty: bool,
    features: Features,
) -> Result<(Vec<u8>, String), keel_codegen::CodegenError> {
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    if s == SelectionTier::Full {
        keel_opt::optimize(&mut m).unwrap();
    }
    let selector = FeatureSelector {
        inner: &s,
        features,
    };
    let pipeline = CodegenPipeline {
        selector: &selector,
        allocator: &a,
    };
    let pools = if empty {
        &EMPTY
    } else {
        &keel_codegen::x86_64::REGISTERS
    };
    let text = keel_codegen::x86_64::compile_with_pipeline(&m, pools, &pipeline)?;
    let p = keel_codegen::x86_64::compile_program_with_pipeline(&m, pools, &pipeline)?;
    assert_eq!(p.stats().text_bytes, 0);
    let b = keel_asm::x86::assemble_program_object_with_features(&p, features).unwrap();
    assert_eq!(
        b,
        keel_asm::x86::assemble_object_with_features(&text, features).unwrap()
    );
    Ok((b, text))
}
#[test]
fn f16c_typed_storage_rounding_and_exports() {
    let source = source();
    let m = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    assert_eq!(
        m.to_string(),
        keel_ir::parse(&m.to_string()).unwrap().to_string()
    );
    let d = common::temp("f16c-syntax");
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("f16c.c"), harness()).unwrap();
    common::command(
        Command::new("clang")
            .args([
                "-target",
                "x86_64-unknown-linux-gnu",
                "-ffreestanding",
                "-mf16c",
                "-mavx",
                "-fsyntax-only",
            ])
            .arg(d.join("f16c.c")),
    );
    fs::remove_dir_all(d).unwrap();
    for s in [
        SelectionTier::Baseline,
        SelectionTier::Trees,
        SelectionTier::Full,
    ] {
        for a in [AllocationTier::Fast, AllocationTier::Full] {
            for empty in [false, true] {
                let (_, text) =
                    object(&source, s, a, empty, Features::for_level(CpuLevel::V3)).unwrap();
                assert!(text.contains("vcvtph2ps"));
                assert!(text.contains("vcvtps2ph"));
            }
        }
    }
}
#[test]
fn f16c_requires_features_and_well_typed_constant_rounding() {
    let s = source();
    let mut minimal = Features::NONE;
    minimal = minimal.with_features("avx").unwrap();
    minimal.f16c = true;
    object(&s, SelectionTier::Full, AllocationTier::Full, true, minimal).unwrap();
    let evex = Features::NONE.with_features("avx512f,avx512vl").unwrap();
    assert!(!evex.f16c);
    object(&s, SelectionTier::Full, AllocationTier::Full, true, evex).unwrap();
    for disabled in ["-avx512vl", "-avx512vl,-avx512f"] {
        assert!(
            object(
                &s,
                SelectionTier::Full,
                AllocationTier::Full,
                true,
                evex.with_features(disabled).unwrap(),
            )
            .is_err()
        );
    }
    for missing in [0, 1] {
        let mut features = Features::for_level(CpuLevel::V3);
        if missing == 0 {
            features.f16c = false;
        } else {
            features.avx = false;
            features.avx2 = false;
            features.fma = false;
        }
        assert!(
            object(
                &s,
                SelectionTier::Baseline,
                AllocationTier::Full,
                false,
                features
            )
            .is_err()
        );
    }
    for bad in [
        s.replace("iconst.i32 0", "iconst.i32 8"),
        s.replace("iconst.i32 0", "iconst.i32 -1"),
        s.replace("load.i64 align 1", "load.i32 align 1"),
    ] {
        let m = keel_ir::parse(&bad).unwrap();
        assert!(keel_ir::verify_module(&m).is_err());
    }
    let dynamic = "func @bad(f32x4,i32)->i64 {\nblock0(v0:f32x4,v1:i32):\n v2 = intrinsic x86_f16c_ps_to_ph128(v0,v1)\n return v2\n}\n";
    assert!(keel_ir::verify_module(&keel_ir::parse(dynamic).unwrap()).is_err());
    let narrow = s.split("func @from_half256").next().unwrap();
    assert!(
        keel_codegen::aarch64::compile(&keel_ir::parse(narrow).unwrap())
            .unwrap_err()
            .message
            .contains("F16C")
    );
    let mut m = keel_ir::parse(narrow).unwrap();
    let count=m.functions.iter().map(|f|f.layout_insts().filter(|(_,i)|matches!(f.inst_data(*i),keel_ir::InstData::Intrinsic{id,..}if id.is_x86_f16c())).count()).sum::<usize>();
    keel_opt::optimize(&mut m).unwrap();
    assert_eq!(count,m.functions.iter().map(|f|f.layout_insts().filter(|(_,i)|matches!(f.inst_data(*i),keel_ir::InstData::Intrinsic{id,..}if id.is_x86_f16c())).count()).sum::<usize>());
}
#[test]
fn native_f16c_all_half_patterns_rounding_and_flags() {
    if !native::active() {
        keel_test_support::skip!(native::NOT_X86_LINUX);
    }
    let f16c_c = harness();
    let v3 = Features::for_level(CpuLevel::V3);
    let avx512 = Features::NONE.with_features("avx512f,avx512vl").unwrap();
    for (label, features, s, required) in [
        ("v3", v3, SelectionTier::Baseline, &["f16c", "avx"][..]),
        ("v3", v3, SelectionTier::Trees, &["f16c", "avx"]),
        ("v3", v3, SelectionTier::Full, &["f16c", "avx"]),
        (
            "avx512",
            avx512,
            SelectionTier::Full,
            &["f16c", "avx", "avx512f", "avx512vl"],
        ),
    ] {
        for a in [AllocationTier::Fast, AllocationTier::Full] {
            for empty in [false, true] {
                let (b, _) = object(&source(), s, a, empty, features).unwrap();
                native_program!(format!("f16c-{label}-{s:?}-{a:?}-{empty}"))
                    .requires(required)
                    .file("f16c.c", &f16c_c)
                    .file("f16c.o", b)
                    .link([
                        "-O2",
                        "-mavx",
                        "-mf16c",
                        "-fno-fast-math",
                        "-ffp-contract=off",
                        "f16c.c",
                        "f16c.o",
                    ])
                    .check();
            }
        }
    }
}

#[test]
fn typed_reduced_conversions() {
    for (small, large) in [
        ("f16", "f32"),
        ("bf16", "f32"),
        ("f16x4", "f32x4"),
        ("bf16x4", "f32x4"),
        ("f16x8", "f32x8"),
        ("f16x16", "f32x16"),
        ("bf16x8", "f32x8"),
        ("bf16x16", "f32x16"),
    ] {
        let src = format!(
            "func @convert(ptr,ptr,ptr) {{\nblock0(v0:ptr,v1:ptr,v2:ptr):\n v3 = load.{large} align 1 v0\n v4 = fptrunc.{small} v3\n store align 1 v4,v1\n v5 = fpext.{large} v4\n store align 1 v5,v2\n return\n}}\n"
        );
        for names in [
            "avx,f16c",
            "avx2,f16c",
            "avx512f,avx512vl",
            "avx512_bf16,avx512vl",
        ] {
            if matches!(small, "bf16x8" | "bf16x16")
                && !names.contains("bf16")
                && !names.contains("avx2")
            {
                continue;
            }
            if large == "f32x16" && !names.contains("512") {
                continue;
            }
            let (_, text) = object(
                &src,
                SelectionTier::Full,
                AllocationTier::Full,
                false,
                Features::NONE.with_features(names).unwrap(),
            )
            .unwrap();
            assert!(
                text.contains(if small.starts_with('b') && names.contains("bf16") {
                    "vcvtneps2bf16"
                } else if small.starts_with('b') {
                    "packssdw"
                } else {
                    "vcvtps2ph"
                }),
                "{text}"
            );
        }
    }
}

#[test]
fn ml_intrinsics_lower_and_interpret() {
    use keel_ir::{Intrinsic, Type, X86Family};
    use keel_ir_interp::{Interpreter, Outcome, Val};
    let features = Features::parse(
        "avx_vnni,avx_vnni_int8,avx_vnni_int16,avx512vl,avx512_vnni,avx512_fp16,avx512_bf16",
    )
    .unwrap();
    let mut count = 0;
    for id in Intrinsic::ALL
        .into_iter()
        .filter(|id| id.x86_family() == Some(X86Family::Ml))
    {
        let info = id.info();
        let mut src =
            String::from("func @ml(ptr,ptr,ptr,ptr) {\nblock0(v0:ptr,v1:ptr,v2:ptr,v3:ptr):\n");
        let mut args = Vec::new();
        for (i, t) in info.params.iter().enumerate() {
            src += &format!(" v{} = load.{t} align 1 v{i}\n", 4 + i);
            args.push(format!("v{}", 4 + i));
        }
        src += &format!(
            " v7 = intrinsic {id}({})\n store align 1 v7,v3\n return\n}}\n",
            args.join(",")
        );
        let (_, asm) = object(
            &src,
            SelectionTier::Full,
            AllocationTier::Full,
            false,
            features,
        )
        .unwrap_or_else(|e| panic!("{id}: {e}"));
        let mnemonic = id.x86_ml_opcode().unwrap().to_string();
        assert!(asm.contains(&mnemonic), "{asm}");
        assert!(
            object(
                &src,
                SelectionTier::Baseline,
                AllocationTier::Fast,
                false,
                Features::NONE
            )
            .is_err()
        );
        let module = keel_ir::parse(&src).unwrap();
        let mut interp = Interpreter::new(&module);
        let params = [0, 1, 2, 3].map(|i| {
            let bits: u64 = match info
                .params
                .get(i)
                .and_then(|t| t.vector())
                .map(|s| s.lane_type())
            {
                Some(Type::F32) => 0x3f8000003f800000,
                Some(Type::BF16) => 0x4000400040004000,
                Some(Type::F16) => {
                    if i == 0 {
                        0x4400440044004400
                    } else {
                        0x4000400040004000
                    }
                }
                Some(Type::I8) => {
                    if i == 1 {
                        u64::MAX
                    } else {
                        0xfefefefefefefefe
                    }
                }
                Some(Type::I16) => {
                    if i == 1 {
                        u64::MAX
                    } else {
                        0xfffefffefffefffe
                    }
                }
                _ => 0,
            };
            Val::Ptr(
                interp
                    .memory_mut()
                    .alloc_bytes(&bits.to_le_bytes().repeat(8), 64),
            )
        });
        assert_eq!(interp.call("ml", &params), Outcome::Return(vec![]), "{id}");
        let Val::Ptr(out) = params[3] else {
            unreachable!()
        };
        let ty = info.returns[0];
        let bits: u64 = match mnemonic.as_str() {
            "vdpbf16ps" => 9f32.to_bits().into(),
            "vcvtneps2bf16" => 0x3f80,
            "vaddph" => 0x4600,
            "vmulph" => 0x4800,
            "vmaxph" => 0x4400,
            "vsubph" | "vminph" | "vdivph" => 0x4000,
            // All ones times all ones minus one. Mixed signedness distinguishes operand order.
            "vpdpbssd" | "vpdpbssds" => 8,
            "vpdpbsud" | "vpdpbsuds" => u64::from((-1016i32) as u32),
            "vpdpbusd" | "vpdpbusds" => u64::from((-2040i32) as u32),
            "vpdpbuud" | "vpdpbuuds" => 259080,
            "vpdpwssd" | "vpdpwssds" => 4,
            "vpdpwsud" | "vpdpwsuds" => u64::from((-131068i32) as u32),
            "vpdpwusd" | "vpdpwusds" => u64::from((-262140i32) as u32),
            "vpdpwuud" => 4_294_574_084,
            "vpdpwuuds" => u32::MAX as u64,
            _ => panic!("{id}"),
        };
        let width = ty.vector().unwrap().lane_type().bytes().unwrap() as usize;
        let expected = bits.to_le_bytes()[..width].repeat(ty.vector().unwrap().lanes().into());
        assert_eq!(
            interp.memory().read(out, expected.len() as u64).unwrap(),
            expected,
            "{id}"
        );
        count += 1;
    }
    assert_eq!(count, 68);
}

#[test]
fn reduced_sysv_and_conversions() {
    for (label, features, lanes) in [
        ("sse2", Features::NONE, 4),
        ("avx2", Features::for_level(CpuLevel::V3), 8),
    ] {
        let mut ir = String::new();
        let mut c = String::from(
            r#"#include <stdint.h>
#include <string.h>
#include <assert.h>
#include <sys/mman.h>
#include <unistd.h>
__asm__(".text\n.globl echo_half\necho_half: ret");
int main(void){
    long page=sysconf(_SC_PAGESIZE);
    unsigned char *end=mmap(0,page*2,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0)+page;
    assert(!mprotect(end,page,PROT_NONE));
    uint16_t out[8];
    uint32_t wide[8];
    uint32_t input[]={0xffc10000,0x00010000,0x3f808000,0x3f818000,0x7f800000,0xff800000,0x80000000,0x3f800000};
"#,
        );
        for ty in ["f16", "bf16"] {
            let params = [ty; 9].join(",");
            let bindings = (0..9)
                .map(|n| format!("v{n}:{ty}"))
                .collect::<Vec<_>>()
                .join(",");
            ir += &format!(
                "func @stack_{ty}({params},ptr) {{\nentry({bindings},v9:ptr):\n v10 = vsplat.{ty}x8 v8\n store align 1 v10,v9\n return\n}}\n"
            );
            // Eight XMM arguments exhaust the SSE bank. The ninth double carries raw low bits.
            c += &format!(
                r#"
    extern void stack_{ty}(double,double,double,double,double,double,double,double,double,void*);
    {{
        union {{double d; uint64_t u;}} bits={{.u=0xa5a5a5a5a5a58234ULL}};
        stack_{ty}(0,0,0,0,0,0,0,0,bits.d,out);
        for(int i=0;i<8;i++) assert(out[i]==0x8234);
    }}
"#
            );
            for n in [1, 3] {
                let layout = vec![ty; n].join(",");
                ir += &format!(
                    "decl @echo_{ty}{n}(ptr sret {{{layout}}},ptr byval {{{layout}}})\nfunc @copy_{ty}{n}(ptr,ptr) {{\nentry(v0:ptr,v1:ptr):\n call @echo_{ty}{n}(v0,v1)\n return\n}}\n"
                );
                let size = 2 * n;
                c += &format!(
                    r#"
    asm(".globl echo_{ty}{n}\n.set echo_{ty}{n},echo_half");
    extern void copy_{ty}{n}(void*,void*);
    {{
        unsigned char *p=end-{size};
        memset(out,0,sizeof out);
        for(int i=0;i<{size};i++) p[i]=i+1;
        copy_{ty}{n}(out,p);
        assert(!memcmp(out,p,{size}));
        assert(out[{n}]==0);
        memset(p,0,{size});
        copy_{ty}{n}(p,out);
        assert(!memcmp(out,p,{size}));
    }}
"#
                );
            }
            if ty == "f16" && lanes == 4 {
                continue;
            }
            ir += &format!(
                "func @convert_{ty}(ptr,ptr,ptr) {{
entry(v0:ptr,v1:ptr,v2:ptr):
 v3 = load.f32x{lanes} align 1 v0
 v4 = fptrunc.{ty}x{lanes} v3
 store align 1 v4,v1
 v5 = fpext.f32x{lanes} v4
 store align 1 v5,v2
 return
}}\n"
            );
            let expected = if ty == "bf16" {
                "0xffc1,1,0x3f80,0x3f82,0x7f80,0xff80,0x8000,0x3f80"
            } else {
                "0xfe08,0,0x3c04,0x3c0c,0x7c00,0xfc00,0x8000,0x3c00"
            };
            let widened = if ty == "bf16" {
                "(uint32_t)out[i]<<16"
            } else {
                "i==1 ? 0 : input[i]"
            };
            c += &format!(
                r#"
    extern void convert_{ty}(void*,void*,void*);
    convert_{ty}(input,out,wide);
    assert(!memcmp(out,(uint16_t[]){{{expected}}},2*{lanes}));
    for(int i=0;i<{lanes};i++) assert(wide[i]==({widened}));
"#
            );
        }
        let (b, text) = object(
            &ir,
            SelectionTier::Baseline,
            AllocationTier::Full,
            false,
            features,
        )
        .unwrap();
        assert!(
            text.contains("pinsrw") && text.contains("pshuflw"),
            "{text}"
        );
        if native::active() {
            let required: &[&str] = if lanes == 4 { &[] } else { &["avx2", "f16c"] };
            native_program!(format!("reduced-{label}"))
                .requires(required)
                .file("driver.c", c + "return 0;}")
                .file("ml.o", b)
                .link(["-O0", "-mno-red-zone", "driver.c", "ml.o"])
                .check();
        }
    }
}
