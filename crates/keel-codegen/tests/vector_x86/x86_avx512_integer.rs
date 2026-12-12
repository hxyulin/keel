//! AVX-512 integer primitives need no AVX2 permission and preserve overlapping inputs.
use keel_asm_ir::x86::Features;
use keel_codegen::{
    CodegenPipeline, SelectionTier,
    regalloc::{AllocationTier, Pools},
    x86_features::FeatureSelector,
};
use std::{fs, process::Command};

#[test]
fn unmasked_integer512_native_and_spilled_oracle() {
    integer_oracle("avx512f");
}

#[test]
fn unmasked_bw_native_and_spilled_oracle() {
    integer_oracle("avx512bw");
}

fn integer_oracle(extension: &str) {
    let features = Features::parse(extension).unwrap();
    assert!(features.avx512f && !features.avx2 && !features.avx512vl && !features.avx512dq);
    let shapes = if features.avx512bw {
        [
            ("i8x64", "i8", "uint8_t", 64),
            ("i16x32", "i16", "uint16_t", 32),
        ]
    } else {
        [
            ("i32x16", "i32", "uint32_t", 16),
            ("i64x8", "i64", "uint64_t", 8),
        ]
    };
    let mut source = String::from(
        "func @difference(ptr,ptr) {
block0(v0:ptr,v1:ptr):
 v2 = load.i32x16 align 1 v0
 v3 = load.i32x16 align 1 v1
 v4 = visub v2,v3
 store align 1 v4,v1
 return
}\n",
    );
    let mut harness = String::from(
        "#include <stdint.h>\n#include <string.h>\nstatic uint32_t sar32(uint32_t a,unsigned n){n&=31;return(a>>n)|((a>>31)?~(UINT32_MAX>>n):0); }\nstatic uint64_t sar64(uint64_t a,unsigned n){n&=63;return(a>>n)|((a>>63)?~(UINT64_MAX>>n):0); }\n",
    );
    let operations = [
        ("viadd", "+"),
        ("visub", "-"),
        ("vand", "&"),
        ("vor", "|"),
        ("vxor", "^"),
        // Byte and AVX512F-only qword multiplication use lane lowering.
        ("vimul", "*"),
        ("vsmin", ""),
        ("vsmax", ""),
        ("vumin", ""),
        ("vumax", ""),
        ("vshl", ""),
        ("vushr", ""),
        ("vsshr", ""),
    ];
    harness += "extern void difference(void*,void*);\n";
    let mut cases = String::from(
        "{ unsigned char a[65], b[65]; memset(a,3,65); memset(b,1,65);
           difference(a+1,b+1);
           if(b[0]!=1)return 3;
           for(int i=1;i<=64;i++)if(b[i]!=2)return 4; }\n",
    );
    for (shape, scalar, ctype, lanes) in shapes {
        let bits = 512 / lanes;
        for (operation, symbol) in operations {
            if bits < 32 && matches!(operation, "vshl" | "vushr" | "vsshr") {
                continue;
            }
            for same in [false, true] {
                let name = format!("{shape}_{operation}_{same}");
                let b = if same { "v3" } else { "v4" };
                source += &format!(
                    "func @{name}(ptr,ptr,ptr) {{\nblock0(v0:ptr,v1:ptr,v2:ptr):\n v3 = load.{shape} align 1 v0\n v4 = load.{shape} align 1 v1\n v5 = {operation} v3,{b}\n store align 1 v5,v2\n v6 = iconst.i64 64\n v7 = ptradd v2,v6\n store align 1 v3,v7\n v8 = ptradd v7,v6\n store align 1 v4,v8\n return\n}}\n"
                );
                harness += &format!("extern void {name}(void*,void*,void*);\n");
                let rhs = if same { "a[i]" } else { "b[i]" };
                let sign = format!("(({ctype})1<<{})", bits - 1);
                let expect = match operation {
                    // The product of two uint16_t values can overflow a promoted signed int.
                    "vimul" if bits < 32 => format!("((unsigned)a[i]*{rhs})"),
                    "vsmin" | "vsmax" | "vumin" | "vumax" if same => "a[i]".to_owned(),
                    "vsmin" => format!("((a[i]^{sign})<({rhs}^{sign})?a[i]:{rhs})"),
                    "vsmax" => format!("((a[i]^{sign})>({rhs}^{sign})?a[i]:{rhs})"),
                    "vumin" => format!("(a[i]<{rhs}?a[i]:{rhs})"),
                    "vumax" => format!("(a[i]>{rhs}?a[i]:{rhs})"),
                    "vshl" => format!("(a[i]<<({rhs}&{}))", bits - 1),
                    "vushr" => format!("(a[i]>>({rhs}&{}))", bits - 1),
                    "vsshr" => format!("sar{bits}(a[i],(unsigned){rhs})"),
                    _ => format!("(a[i]{symbol}{rhs})"),
                };
                let counts = if matches!(operation, "vshl" | "vushr" | "vsshr") {
                    format!(
                        "const uint64_t counts[]={{0,{}, {bits},{},UINT64_MAX,1,0x8000000000000000ULL,0x8000000000000020ULL}};",
                        bits - 1,
                        bits + 1
                    )
                } else {
                    String::new()
                };
                let b_value = if counts.is_empty() {
                    format!("(({ctype})0xa5a5123456789abcULL-i*31)^((i&2)?{sign}:0)")
                } else {
                    "counts[i%8]".to_owned()
                };
                cases += &format!(
                    "{{ {counts} {ctype} a[{lanes}],b[{lanes}],out[{lanes}*3];for(unsigned i=0;i<{lanes};i++){{a[i]=(({ctype})0xdeadbeef92345678ULL+i*17)^((i&1)?{sign}:0);b[i]=({ctype})({b_value});}} {name}(a,b,out);for(unsigned i=0;i<{lanes};i++)if(out[i]!=({ctype}){expect}||out[i+{lanes}]!=a[i]||out[i+2*{lanes}]!=b[i])return 1; }}\n"
                );
            }
        }
        let name = format!("splat_{shape}");
        let other = if shape == "i32x16" { "i64x8" } else { "i32x16" };
        source += &format!(
            "func @{name}(ptr,ptr) {{\nblock0(v0:ptr,v1:ptr):\n v2 = load.{scalar} align 1 v0\n v3 = vsplat.{shape} v2\n v4 = bitcast.{other} v3\n store align 1 v4,v1\n return\n}}\n"
        );
        harness += &format!("extern void {name}(void*,void*);\n");
        cases += &format!(
            "{{ {ctype} a=({ctype})0x81abcdef12345678ULL,out[{lanes}];{name}(&a,out);for(unsigned i=0;i<{lanes};i++)if(out[i]!=a)return 2; }}\n"
        );
    }
    harness += &format!("int main(void){{\n{cases}return 0;}}\n");
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let empty = Pools {
        caller_saved: &[],
        callee_saved: &[],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    let one = Pools {
        caller_saved: &[],
        callee_saved: &[],
        float_caller_saved: &[0],
        float_callee_saved: &[],
    };
    let directory =
        std::env::temp_dir().join(format!("keel-{extension}-integer-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("harness.c"), harness).unwrap();
    for allocator in [AllocationTier::Fast, AllocationTier::Full] {
        for (pool_name, pools) in [
            ("normal", &keel_codegen::x86_64::REGISTERS),
            ("empty", &empty),
            ("one", &one),
        ] {
            let selector = FeatureSelector {
                inner: &SelectionTier::Full,
                features,
            };
            let pipeline = CodegenPipeline {
                selector: &selector,
                allocator: &allocator,
            };
            let text =
                keel_codegen::x86_64::compile_with_pipeline(&module, pools, &pipeline).unwrap();
            let difference = text.split(".cfi_endproc").next().unwrap();
            assert!(
                difference
                    .lines()
                    .any(|line| line.contains("vpsubd") && line.contains("zmmword ptr")),
                "{difference}"
            );
            assert_eq!(
                difference.contains("rsp"),
                pool_name != "normal",
                "{difference}"
            );
            let opcodes: &[&str] = if features.avx512bw {
                &[
                    "vpaddb",
                    "vpaddw",
                    "vpsubb",
                    "vpsubw",
                    "vpmullw",
                    "vpminsb",
                    "vpminsw",
                    "vpmaxsb",
                    "vpmaxsw",
                    "vpminub",
                    "vpminuw",
                    "vpmaxub",
                    "vpmaxuw",
                    "vpbroadcastb",
                    "vpbroadcastw",
                ]
            } else {
                &[
                    "vpmulld",
                    "vpminsd",
                    "vpminsq",
                    "vpmaxsd",
                    "vpmaxsq",
                    "vpminud",
                    "vpminuq",
                    "vpmaxud",
                    "vpmaxuq",
                    "vpsllvd",
                    "vpsllvq",
                    "vpsrlvd",
                    "vpsrlvq",
                    "vpsravd",
                    "vpsravq",
                    "vpaddd",
                    "vpaddq",
                    "vpsubd",
                    "vpsubq",
                    "vpbroadcastd",
                    "vpbroadcastq",
                ]
            };
            for opcode in opcodes.iter().copied().chain(["vpandd", "vpord", "vpxord"]) {
                assert!(text.contains(opcode), "missing {opcode}: {text}");
            }
            let program =
                keel_codegen::x86_64::compile_program_with_pipeline(&module, pools, &pipeline)
                    .unwrap();
            let object =
                keel_asm::x86::assemble_program_object_with_features(&program, features).unwrap();
            assert_eq!(
                object,
                keel_asm::x86::assemble_object_with_features(&text, features).unwrap()
            );
            let name = format!("{allocator:?}-{pool_name}");
            let path = directory.join(format!("{name}.o"));
            fs::write(&path, object).unwrap();
            if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
                #[cfg(target_arch = "x86_64")]
                if !std::is_x86_feature_detected!("avx512f")
                    || (features.avx512bw && !std::is_x86_feature_detected!("avx512bw"))
                {
                    keel_test_support::skip_part!("host lacks {extension}");
                    continue;
                }
                let executable = directory.join(name);
                let output = Command::new("cc")
                    .arg(directory.join("harness.c"))
                    .arg(path)
                    .arg("-o")
                    .arg(&executable)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(Command::new(executable).status().unwrap().success());
            }
        }
    }
}

#[test]
fn bw_bitwise_needs_only_avx512f() {
    let module = keel_ir::parse(
        "func @bytes(ptr,ptr,ptr) {
block0(v0:ptr,v1:ptr,v2:ptr):
 v3 = load.i8x64 align 1 v0
 v4 = load.i8x64 align 1 v1
 v5 = viadd v3,v4
 v6 = load.i8x64 volatile align 1 v1
 v7 = vxor v5,v6
 store align 1 v7,v2
 return
}",
    )
    .unwrap();
    let features = Features::parse("avx512f").unwrap();
    let selector = FeatureSelector {
        inner: &SelectionTier::Full,
        features,
    };
    let pipeline = CodegenPipeline {
        selector: &selector,
        allocator: &AllocationTier::Full,
    };
    let text = keel_codegen::x86_64::compile_with_pipeline(
        &module,
        &keel_codegen::x86_64::REGISTERS,
        &pipeline,
    )
    .unwrap();
    assert!(text.contains("vpxord") && !text.contains("vpaddb"));
    assert!(
        !text
            .lines()
            .any(|line| line.contains("vpxord") && line.contains("ptr")),
        "{text}"
    );
    keel_asm::x86::assemble_object_with_features(&text, features).unwrap();
}
