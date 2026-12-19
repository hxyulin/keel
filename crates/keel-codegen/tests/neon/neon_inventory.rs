//! Exhaust the declared intrinsic signature/immediate space and record the
//! actual selected opcodes. This is an emission inventory, not a native value
//! oracle or a claim that every pinned baseline encoding is selected.
use keel_asm_ir::Item;
use keel_codegen::{CodegenPipeline, SelectionTier, regalloc::AllocationTier};
use keel_ir::{NeonIntrinsic as N, Type, VectorType};
use std::{collections::BTreeSet, fs};
struct Signature {
    op: N,
    ty: Type,
    inputs: Vec<Type>,
    range: Option<std::ops::RangeInclusive<i64>>,
    cases: usize,
    opcodes: BTreeSet<String>,
}
#[test]
fn enumerate_every_declared_neon_signature_and_immediate() {
    let mut ir = String::new();
    let mut signatures = Vec::new();
    let mut owners = Vec::new();
    let types: Vec<_> = [
        Type::I8,
        Type::I16,
        Type::I32,
        Type::I64,
        Type::F32,
        Type::F64,
        Type::F16,
    ]
    .into_iter()
    .chain(
        VectorType::ALL_64
            .into_iter()
            .chain(VectorType::ALL_128)
            .chain(VectorType::REDUCED)
            .map(Type::Vector),
    )
    .collect();
    for &op in N::ALL {
        for &ty in &types {
            let Some(inputs) = op.operand_types(ty) else {
                continue;
            };
            let range = op.immediate_range(ty);
            let counts: Vec<_> = range.clone().map_or(vec![None], |r| r.map(Some).collect());
            let index = signatures.len();
            signatures.push(Signature {
                op,
                ty,
                inputs: inputs.clone(),
                range,
                cases: counts.len(),
                opcodes: BTreeSet::new(),
            });
            for imm in counts {
                let id = owners.len();
                owners.push(index);
                ir += &format!(
                    "func @inventory_{id}(ptr,ptr,ptr,ptr,ptr,ptr,ptr) {{\nblock0(v0: ptr,v1: ptr,v2: ptr,v3: ptr,v4: ptr,v5: ptr,v6: ptr):\n"
                );
                let mut args = Vec::new();
                for (i, &input) in inputs.iter().enumerate() {
                    let n = 10 + i;
                    if let Some(immediate) = imm.filter(|_| i + 1 == inputs.len()) {
                        ir += &format!(" v{n} = iconst.i32 {immediate}\n");
                        args.push(format!("v{n}"));
                    } else if input == Type::Ptr {
                        args.push(format!("v{i}"));
                    } else {
                        ir += &format!(" v{n} = load.{input} align 1 v{i}\n");
                        args.push(format!("v{n}"));
                    }
                }
                let results = (0..op.result_count())
                    .map(|i| format!("v{}", 30 + i))
                    .collect::<Vec<_>>();
                ir += &format!(
                    " {}{op}.{ty}({})\n",
                    if results.is_empty() {
                        String::new()
                    } else {
                        format!("{} = ", results.join(","))
                    },
                    args.join(",")
                );
                for result in results {
                    ir += &format!(" store align 1 {result},v6\n");
                }
                ir += " return\n}\n";
            }
        }
    }
    let module = keel_ir::parse(&ir).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Baseline,
        allocator: &AllocationTier::Full,
    };
    let program = keel_codegen::aarch64::compile_program_with_pipeline(
        &module,
        &keel_codegen::aarch64::REGISTERS,
        &pipeline,
    )
    .unwrap();
    assert_eq!(program.stats().text_bytes, 0);
    keel_asm::assemble_program_object(
        &program,
        keel_asm::TargetFeatures::default()
            .with_dotprod()
            .with_i8mm()
            .with_bf16()
            .with_fp16(),
    )
    .unwrap();
    let mut owner = None;
    for item in &program.items {
        match item {
            Item::Label(name) if name.starts_with("_inventory_") => {
                let id: usize = name.trim_start_matches("_inventory_").parse().unwrap();
                owner = Some(owners[id]);
            }
            Item::Instruction(i) => {
                if let Some(index) = owner {
                    signatures[index]
                        .opcodes
                        .insert(i.opcode.name().to_string());
                }
            }
            _ => {}
        }
    }
    for signature in &signatures {
        assert!(
            !signature.opcodes.is_empty(),
            "{} {}",
            signature.op,
            signature.ty
        );
    }
    eprintln!(
        "{} declared signatures, {} exhaustive immediate cases",
        signatures.len(),
        owners.len()
    );
    if let Some(path) = std::env::var_os("KEEL_NEON_SIGNATURE_INVENTORY") {
        let rows=signatures.iter().map(|s|format!(
            "{{\"intrinsic\":\"{}\",\"result\":\"{}\",\"inputs\":[{}],\"immediate_range\":{},\"emitted_cases\":{},\"observed_opcodes\":[{}]}}",
            s.op,s.ty,s.inputs.iter().map(|t|format!("\"{t}\"")).collect::<Vec<_>>().join(","),
            s.range.as_ref().map_or("null".to_string(),|r|format!("[{},{}]",r.start(),r.end())),s.cases,
            s.opcodes.iter().map(|o|format!("\"{o}\"")).collect::<Vec<_>>().join(","))).collect::<Vec<_>>().join(",\n");
        fs::write(path,format!("{{\"schema_version\":1,\"signature_count\":{},\"emitted_case_count\":{},\"validation\":\"All declared signatures and immediates parsed, verified, compiled and assembled with Baseline/Full. Observed opcodes include transport and recipes; native numerical validation is separate.\",\"signatures\":[\n{rows}\n]}}\n",signatures.len(),owners.len())).unwrap();
    }
}

#[test]
fn ml_matches_interpreter() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    use std::process::Command;
    let mut ir = String::new();
    let mut c = String::from("#include <string.h>\n#include <stdio.h>\nint main(void){\n");
    let mut check = |name: &str, body: String, data: [[u8; 16]; 3]| {
        let module = keel_ir::parse(&body).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let mut interp = Interpreter::new(&module);
        let mut params = data
            .map(|bytes| Val::Ptr(interp.memory_mut().alloc_bytes(&bytes, 16)))
            .to_vec();
        let out = interp.memory_mut().alloc_bytes(&[0; 16], 16);
        params.push(Val::Ptr(out));
        assert_eq!(interp.call(name, &params), Outcome::Return(vec![]));
        let expected = interp.memory().read(out, 16).unwrap();
        let list = |bytes: &[u8]| {
            bytes
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        c += &format!(
            "{{extern void {name}(void*,void*,void*,void*); unsigned char a[]={{ {} }}, b[]={{ {} }}, d[]={{ {} }}, out[16]={{0}}, ref[]={{ {} }}; {name}(a,b,d,out); if(memcmp(out,ref,sizeof ref)){{fprintf(stderr,\"{name}: %08x expected %08x\\n\", *(unsigned*)out,*(unsigned*)ref);return __LINE__;}}}}\n",
            list(&data[0]),
            list(&data[1]),
            list(&data[2]),
            list(expected)
        );
        ir += &body;
    };
    // Keep the original accumulator live across a destructive operation
    // and use it as a multiplicand as well.
    check(
        "aliased_fmla",
        "func @aliased_fmla(ptr,ptr,ptr,ptr) {
entry(v0:ptr,v1:ptr,v2:ptr,v3:ptr):
 v4 = load.f16x8 align 1 v0
 v5 = load.f16x8 align 1 v1
 v6 = neon_fmla.f16x8(v4,v4,v5)
 v7 = neon_fmla.f16x8(v6,v5,v4)
 store align 1 v7,v3
 return
}
"
        .into(),
        [[0x3c; 16], [0x40; 16], [0; 16]],
    );
    for narrow in ["f16", "bf16", "f16x4", "bf16x4"] {
        let wide = if narrow.ends_with("x4") {
            "f32x4"
        } else {
            "f32"
        };
        let name = format!("convert_{narrow}");
        let mut data = [[0; 16]; 3];
        for (chunk, x) in
            data[0]
                .chunks_mut(4)
                .zip([0x3f809000u32, 0xc0808000, 0x00000001, 0x80000000])
        {
            chunk.copy_from_slice(&x.to_le_bytes());
        }
        check(
            &name,
            format!(
                "func @{name}(ptr,ptr,ptr,ptr) {{\nblock0(v0:ptr,v1:ptr,v2:ptr,v3:ptr):\n v4 = load.{wide} align 1 v0\n v5 = fptrunc.{narrow} v4\n v6 = fpext.{wide} v5\n store align 1 v6,v3\n return\n}}\n"
            ),
            data,
        );
    }
    for &op in N::ALL
        .iter()
        .filter(|op| op.is_ml() || **op == N::Faddv || op.accepts(Type::Vector(VectorType::F16x8)))
    {
        for ty in [
            Type::F32,
            Type::Vector(VectorType::I32x4),
            Type::Vector(VectorType::F32x4),
            Type::Vector(VectorType::BF16x4),
            Type::Vector(VectorType::BF16x8),
            Type::F16,
            Type::Vector(VectorType::F16x4),
            Type::Vector(VectorType::F16x8),
        ] {
            if !op.is_ml()
                && op != N::Faddv
                && !ty.vector().is_some_and(|v| v.lane_type() == Type::F16)
            {
                continue;
            }
            let Some(inputs) = op.operand_types(ty) else {
                continue;
            };
            for lane in op.immediate_range(ty).unwrap_or(0..=0) {
                let name = format!("{op}_{ty}_{lane}");
                let mut body = format!(
                    "func @{name}(ptr,ptr,ptr,ptr) {{\nblock0(v0: ptr,v1: ptr,v2: ptr,v3: ptr):\n"
                );
                let mut data = [[0u8; 16]; 3];
                let mut args = Vec::new();
                for (i, &input) in inputs.iter().enumerate() {
                    let v = format!("v{}", i + 4);
                    args.push(v.clone());
                    if input == Type::I32 {
                        body += &format!(" {v} = iconst.i32 {lane}\n");
                        continue;
                    }
                    body += &format!(" {v} = load.{input} align 1 v{i}\n");
                    for (j, byte) in data[i].iter_mut().enumerate() {
                        *byte = (j * 47 + i * 31 + 95) as u8;
                    }
                    if input == Type::Vector(VectorType::F32x4)
                        || input == Type::Vector(VectorType::BF16x8)
                        || input.vector().is_some_and(|s| s.lane_type() == Type::F16)
                    {
                        let width = if input == Type::Vector(VectorType::F32x4) {
                            4
                        } else {
                            2
                        };
                        for (j, chunk) in data[i].chunks_mut(width).enumerate() {
                            let x = (j as f32 - 2.5) * (i + 1) as f32;
                            if input.vector().unwrap().lane_type() == Type::F16 {
                                let bits = [
                                    0xc100u16, 0xbe00, 0xb800, 0x3800, 0x3e00, 0x4100, 0x4300,
                                    0x4480,
                                ];
                                chunk.copy_from_slice(&bits[(j + i) % 8].to_le_bytes());
                            } else {
                                chunk.copy_from_slice(&x.to_le_bytes()[4 - width..]);
                            }
                        }
                    }
                }
                body += &format!(
                    " v9 = {op}.{ty}({})\n store align 1 v9,v3\n return\n}}\n",
                    args.join(",")
                );
                if matches!(op, N::Bfdot | N::Bfmmla) {
                    // 1 + 2^-30 distinguishes round-to-odd from ties-to-even.
                    data[0] = [0; 16];
                    for src in &mut data[1..] {
                        for (i, chunk) in src.chunks_mut(2).enumerate() {
                            chunk.copy_from_slice(
                                &[
                                    0x3f80u16, 0x3800, 0x3a12, 0x3301, 0xbc20, 0x3777, 0xb900,
                                    0xc123,
                                ][i]
                                    .to_le_bytes(),
                            );
                        }
                    }
                }
                check(&name, body, data);
            }
        }
    }
    let module = keel_ir::parse(&ir).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let spill = keel_codegen::regalloc::Pools {
        caller_saved: &[9, 10],
        callee_saved: &[19],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    for pools in [&keel_codegen::aarch64::REGISTERS, &spill] {
        let program =
            keel_codegen::aarch64::compile_program_with_pipeline(&module, pools, &pipeline)
                .unwrap();
        let object = keel_asm::assemble_program_object(
            &program,
            keel_asm::TargetFeatures::default()
                .with_dotprod()
                .with_i8mm()
                .with_bf16()
                .with_fp16(),
        )
        .unwrap();
        assert!(!object.is_empty());
        #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
        if std::arch::is_aarch64_feature_detected!("dotprod")
            && std::arch::is_aarch64_feature_detected!("i8mm")
            && std::arch::is_aarch64_feature_detected!("bf16")
            && std::arch::is_aarch64_feature_detected!("fp16")
        {
            let dir = crate::common::temp("ml");
            fs::write(dir.join("ml.o"), object).unwrap();
            fs::write(dir.join("ml.c"), format!("{c}return 0;}}")).unwrap();
            crate::common::command(
                Command::new("clang")
                    .current_dir(&dir)
                    .args(["ml.c", "ml.o", "-o", "ml"]),
            );
            crate::common::command(&mut Command::new(dir.join("ml")));
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[test]
fn baseline_reduced_transport() {
    use keel_codegen::aarch64;
    let mut ir = String::new();
    let mut c = String::from(
        "#include <stdint.h>\n#include <assert.h>\nint main(void){uint16_t in[]={1,2,3,4,5,6,7,8}, mask[]={1,0,1,0,1,0,1,0},out[8];\n",
    );
    for lane in ["f16", "bf16"] {
        for n in [4, 8] {
            let ty = format!("{lane}x{n}");
            let shuffle = (0..n)
                .rev()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",");
            ir += &format!(
                "func @transport_{ty}(i16 uext,i16 uext,i32,ptr,ptr,ptr)->i16 uext {{
entry(v0:i16,v1:i16,v2:i32,v3:ptr,v4:ptr,v5:ptr):
 v6 = bitcast.{lane} v0
 v7 = bitcast.{lane} v1
 v8 = select v2,v6,v7
 v9 = vsplat.{ty} v8
 v10 = load.{ty} v3
 v11 = vshuffle v10,v9,[{shuffle}]
 v12 = load.i16x{n} v4
 v13 = vselect v12,v9,v11
 store v13,v5
 v14 = bitcast.i16 v8
 return v14
}}
"
            );
            c += &format!(
                "extern uint16_t transport_{ty}(uint16_t,uint16_t,int,void*,void*,void*); for(int k=0;k<2;k++){{uint16_t bits=k?0xfe01:0x8000;assert(transport_{ty}(0xfe01,0x8000,k,in,mask,out)==bits);for(int i=0;i<{n};i++)assert(out[i]==(i%2?{n}-i:bits));}}\n"
            );
        }
    }
    let module = keel_ir::parse(&ir).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let asm = aarch64::compile_with_pipeline(&module, &aarch64::REGISTERS, &pipeline).unwrap();
    let program =
        aarch64::compile_program_with_pipeline(&module, &aarch64::REGISTERS, &pipeline).unwrap();
    let bytes = keel_asm::assemble_program_object(&program, Default::default()).unwrap();
    assert_eq!(bytes, keel_asm::assemble_object(&asm).unwrap(), "{asm}");
    keel_codegen::compile(&module, keel_codegen::Target::Aarch64LinuxGnu).unwrap();
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        use std::process::Command;
        let dir = crate::common::temp("reduced-transport");
        fs::write(dir.join("kernels.o"), bytes).unwrap();
        fs::write(dir.join("driver.c"), c + "return 0;}").unwrap();
        crate::common::command(Command::new("clang").current_dir(&dir).args([
            "driver.c",
            "kernels.o",
            "-o",
            "test",
        ]));
        crate::common::command(&mut Command::new(dir.join("test")));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn linux_baseline_rejects_optional_ml() {
    for (op, ty, feature) in [
        ("sdot", "i32x4", "DotProd"),
        ("smmla", "i32x4", "I8MM"),
        ("bfdot", "f32x4", "BF16"),
        ("fmla", "f16x8", "FP16"),
    ] {
        let input = match op {
            "bfdot" => "bf16x8",
            "fmla" => "f16x8",
            _ => "i8x16",
        };
        let m=keel_ir::parse(&format!("func @f({ty},{input})->{ty} {{\nentry(v0:{ty},v1:{input}):\n v2 = neon_{op}.{ty}(v0,v1,v1)\n return v2\n}}")).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let err = keel_codegen::compile(&m, keel_codegen::Target::Aarch64LinuxGnu).unwrap_err();
        assert!(err.to_string().contains(feature), "{err}");
    }
}
