//! Bounded, module-local preservation proofs for finalized integer call chains.
//!
//! x9-x15 have no implicit uses in integer lowering: every use belongs to the
//! allocation (including sparse transfers). Local ABI shuffles and lowering
//! scratch use reserved x0-x8/x16/x17. Nested calls additionally clobber the
//! bank and require finalized proofs; helpers are excluded. FP is unchanged.
use super::*;
use keel_ir::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};

pub(super) type Summaries = HashMap<String, (Signature, u64)>;
pub(super) type Prepared = HashMap<usize, (Output, FrameDebug)>;

pub(super) fn eligible(func: &Function, symbols: &crate::symbols::Symbols<'_>) -> bool {
    let module = symbols.module;
    func.local
        && !func.attrs.frame_pointer
        && !func.attrs.weak && !func.weak_odr
        && func.sig.cc == CallConv::Fast
        && !func.sig.variadic
        && !func.sig.returns_twice
        && func.sig.params.len() <= 8
        && func.sig.returns.len() <= 1
        && module.files.is_empty()
        && func.personality.is_none()
        && func.num_stack_slots() == 0
        && func.sig.params.iter().chain(&func.sig.returns).all(|p| p.purpose == Purpose::Normal)
        && (0..func.num_values()).all(|i| matches!(func.value_type(Value::new(i)), Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr))
        && !func.layout_insts().any(|(_, i)| {
            let data = func.inst_data(i);
            (is_call(func, data) && !matches!(data, InstData::Call { .. }))
                || matches!(data, InstData::Intrinsic { .. } | InstData::InlineAsm { .. } | InstData::ReturnCall { .. } | InstData::ReturnCallIndirect { .. } | InstData::LandingPad { .. })
                || matches!(data, InstData::SymbolAddr { symbol } if symbols.data_object(func.symbol_name(*symbol)).is_some_and(|d| d.thread_local))
        })
}

pub(super) fn prepare(
    symbols: &crate::symbols::Symbols<'_>,
    request: &crate::Request<'_>,
    structured: bool,
) -> Result<(Summaries, Prepared), CodegenError> {
    let (summaries, mut prepared) =
        prepare_with_chain_output_limits(symbols, request, structured, 8 * 1024 * 1024, 65_536)?;
    // Charge the existing output budgets with CFI present. Metadata policy must
    // not admit extra call-chain proofs and thereby change register allocation.
    // Eligibility excludes user assembly and personalities, so every CFI line
    // in these cached bodies belongs to the compiler.
    if request.emission.unwind_tables == crate::UnwindTables::RequiredOnly {
        for (body, _) in prepared.values_mut() {
            match body {
                Output::Text(text) | Output::ElfText(text) => {
                    let filtered: String = text
                        .split_inclusive('\n')
                        .filter(|line| !line.trim_start().starts_with(".cfi_"))
                        .collect();
                    text.clear();
                    text.push_str(&filtered);
                }
                Output::Structured(program) => program.items.retain(|item| {
                    !matches!(item, keel_asm_ir::Item::Directive(Directive::Cfi(_)))
                }),
            }
        }
    }
    Ok((summaries, prepared))
}

// Leaves retain their original IR allowance; only newly admitted chains spend
// this output allowance. Separate limits keep boundary tests small.
fn prepare_with_chain_output_limits(
    symbols: &crate::symbols::Symbols<'_>,
    request: &crate::Request<'_>,
    structured: bool,
    mut chain_output_bytes: usize,
    mut chain_output_items: usize,
) -> Result<(Summaries, Prepared), CodegenError> {
    let module = symbols.module;
    let mut summaries = Summaries::default();
    let mut prepared = Prepared::default();
    if !module.files.is_empty()
        || !module
            .functions
            .iter()
            .any(|f| f.local && f.sig.cc == CallConv::Fast)
    {
        return Ok((summaries, prepared));
    }
    let called: HashSet<_> = module
        .functions
        .iter()
        .flat_map(|f| {
            f.layout_insts().filter_map(|(_, i)| {
                let InstData::Call { func: callee, .. } = f.inst_data(i) else {
                    return None;
                };
                let decl = f.callee(*callee);
                (decl.sig.cc == CallConv::Fast).then_some(decl.name.as_str())
            })
        })
        .collect();
    // Work is bounded independently of call-graph shape. Each round sees only
    // summaries finalized in earlier rounds, so source order cannot affect the
    // depth limit. Cycles (and their callers) never become ready. A chain with
    // an unknown, mismatched, or ineligible callee also retains ABI clobbers.
    const MAX_CHAIN_FUNCTIONS: usize = 512;
    const MAX_DEPTH: usize = 16;
    const MAX_INSTRUCTIONS: usize = 65_536;
    let mut budget = MAX_INSTRUCTIONS;
    let mut pending = Vec::new();
    let mut chains = Vec::new();
    for (index, original) in module.functions.iter().enumerate() {
        let count = original.layout_insts().take(129).count();
        if !called.contains(original.name.as_str())
            || count > 128
            || original.blocks().take(17).count() > 16
            || !eligible(original, symbols)
        {
            continue;
        }
        if original
            .layout_insts()
            .any(|(_, i)| matches!(original.inst_data(i), InstData::Call { .. }))
        {
            if chains.len() < MAX_CHAIN_FUNCTIONS {
                chains.push((index, count));
            }
        } else if count <= budget {
            // Preserve the previous leaf coverage before spending any budget
            // on newly eligible non-leaves. A module-wide candidate cap used
            // to drop late leaves and add saves to their existing callers.
            budget -= count;
            pending.push(index);
        }
    }
    for (index, count) in chains {
        if count <= budget {
            budget -= count;
            pending.push(index);
        }
    }
    let caller_mask = REGISTERS
        .caller_saved
        .iter()
        .fold(0, |mask, &r| mask | (1u64 << r));
    for _ in 0..MAX_DEPTH {
        let mut ready = Vec::new();
        pending.retain(|&index| {
            let original = &module.functions[index];
            let mut nested_clobbers = 0;
            let mut is_chain = false;
            for (_, inst) in original.layout_insts() {
                if let InstData::Call { func: callee, .. } = original.inst_data(inst) {
                    is_chain = true;
                    let decl = original.callee(*callee);
                    let Some((sig, preserved)) = summaries.get(&decl.name) else {
                        return true;
                    };
                    if &decl.sig != sig {
                        return true;
                    }
                    nested_clobbers |= caller_mask & !preserved;
                }
            }
            ready.push((index, nested_clobbers, is_chain));
            false
        });
        if ready.is_empty() {
            break;
        }
        for (index, nested_clobbers, is_chain) in ready {
            let original = &module.functions[index];
            let _function_profile = crate::backend_profile::function(&original.name);
            let lowered = vector::lower(original);
            let func = schedule(&lowered, request.emission);
            let compiler = FunctionCompiler::new(&func, symbols, request, structured, &summaries)?;
            // finish/validate have accounted for defs AND uses, including
            // allocation transfers. Integer ABI shuffles and lowering scratch
            // use x0-x8/x16/x17, outside this proof's x9-x15 bank. Calls are the
            // only admitted implicit clobbers and are covered transitively.
            let used = compiler.alloc.mentioned_gprs() | nested_clobbers;
            let preserved = caller_mask & !used;
            let mut output = Output::new(structured);
            // Candidates exclude identity tail calls, so they always use
            // their planned frame.
            let static_bytes = compiler.planned_frame_bytes();
            let (scope_marks, _) = compiler.compile(&mut output, false);
            if is_chain {
                let remaining = match &output {
                    Output::Text(_) | Output::ElfText(_) => &mut chain_output_bytes,
                    Output::Structured(_) => &mut chain_output_items,
                };
                let size = match &output {
                    Output::Text(text) | Output::ElfText(text) => text.len(),
                    Output::Structured(program) => program.items.len(),
                };
                if size > *remaining {
                    // A rejected body has no proof, so its callers cannot
                    // become ready. Keep trying independent, smaller chains.
                    // The main loop compiles it again.
                    crate::backend_profile::discard_function_counters();
                    continue;
                }
                *remaining -= size;
            }
            summaries.insert(original.name.clone(), (original.sig.clone(), preserved));
            prepared.insert(
                index,
                (
                    output,
                    FrameDebug {
                        static_bytes,
                        frame_register: None,
                        slots: Vec::new(),
                        scope_marks,
                    },
                ),
            );
        }
    }
    Ok((summaries, prepared))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> crate::Request<'static> {
        crate::Request::new(
            crate::Target::Aarch64AppleDarwin,
            crate::CodegenPipeline {
                selector: &crate::SelectionTier::Full,
                allocator: &crate::regalloc::AllocationTier::Full,
            },
        )
    }

    fn chain(count: usize) -> String {
        let mut source = String::new();
        for i in 0..count {
            let body = if i + 1 == count {
                "return v0".to_owned()
            } else {
                format!("v1 = call @f{}(v0)\n return v1", i + 1)
            };
            source.push_str(&format!(
                "func @f{i}(i64) -> i64 cc(fast) local {{\nblock0(v0:i64):\n {body}\n}}\n"
            ));
        }
        source
    }

    fn proof(source: &str) -> (Summaries, Prepared) {
        let module = keel_ir::parse(source).unwrap();
        // Also exercise defensive producer guards on verifier-rejected IR.
        prepare(&crate::symbols::Symbols::new(&module), &request(), false).unwrap()
    }

    #[test]
    fn bottom_up_depth_budget_and_body_identity() {
        let (summaries, prepared) = proof(&chain(20));
        assert_eq!(summaries.len(), 16);
        assert_eq!(prepared.len(), summaries.len());
        assert!(summaries.contains_key("f4"));
        assert!(!summaries.contains_key("f3"));
        for (index, (body, _)) in prepared {
            let Output::Text(text) = body else { panic!() };
            assert!(text.contains(&format!("_f{index}:\n")));
            assert!(summaries.contains_key(&format!("f{index}")));
        }
        let source = chain(4);
        let module = keel_ir::parse(&source).unwrap();
        let mut reversed = module.clone();
        reversed.functions.reverse();
        let emit = |m: &Module| {
            prepare(&crate::symbols::Symbols::new(m), &request(), false)
                .unwrap()
                .0
        };
        assert_eq!(emit(&module), emit(&reversed));
    }

    #[test]
    fn function_instruction_budgets_and_single_finalization() {
        let mut source = String::new();
        let mut calls = String::new();
        for i in 0..513 {
            source.push_str(&format!(
                "func @leaf{i}(i64) -> i64 cc(fast) local {{\nblock0(v0:i64):\n return v0\n}}\n"
            ));
            calls.push_str(&format!("v{} = call @leaf{i}(v0)\n", i + 1));
        }
        source.push_str(&format!(
            "func @root(i64) -> i64 {{\nblock0(v0:i64):\n {calls} return v0\n}}"
        ));
        let (summaries, prepared) = proof(&source);
        assert_eq!(summaries.len(), 513);
        assert_eq!(prepared.len(), 513);

        // New non-leaves must not crowd out old leaves, including leaves
        // appearing late in the module. Only the extension has a 512 cap.
        let mut source = String::new();
        let mut calls = String::new();
        for i in 0..513 {
            source.push_str(&format!(
                "func @wrapper{i}(i64) -> i64 cc(fast) local {{\nblock0(v0:i64):\n v1 = call @leaf{i}(v0)\n return v1\n}}\n"
            ));
            calls.push_str(&format!("v{} = call @wrapper{i}(v0)\n", i + 1));
        }
        for i in 0..513 {
            source.push_str(&format!(
                "func @leaf{i}(i64) -> i64 cc(fast) local {{\nblock0(v0:i64):\n return v0\n}}\n"
            ));
        }
        source.push_str(&format!(
            "func @root(i64) -> i64 {{\nblock0(v0:i64):\n {calls} return v0\n}}"
        ));
        let (summaries, prepared) = proof(&source);
        assert_eq!(summaries.len(), 513 + 512);
        assert_eq!(prepared.len(), summaries.len());
        assert!(summaries.contains_key("leaf512"));
        assert!(!summaries.contains_key("wrapper512"));

        let source = chain(3).replace(
            "return v0",
            &format!(
                "{}return v0",
                (1..130)
                    .map(|i| format!("v{i} = iconst.i64 {i}\n"))
                    .collect::<String>()
            ),
        );
        assert!(proof(&source).0.is_empty());

        struct Counting(std::cell::RefCell<HashMap<String, usize>>);
        impl crate::regalloc::RegisterAllocator for Counting {
            fn name(&self) -> &'static str {
                "count-finalizations"
            }
            fn allocate(
                &self,
                input: &crate::regalloc::AllocationInput<'_>,
            ) -> crate::regalloc::Allocation {
                *self
                    .0
                    .borrow_mut()
                    .entry(input.func.name.clone())
                    .or_default() += 1;
                crate::regalloc::AllocationTier::Full.allocate(input)
            }
        }
        let allocator = Counting(Default::default());
        let pipeline = crate::CodegenPipeline {
            selector: &crate::SelectionTier::Full,
            allocator: &allocator,
        };
        let module = keel_ir::parse(&chain(4)).unwrap();
        super::super::compile_with_pipeline(&module, &REGISTERS, &pipeline).unwrap();
        assert_eq!(allocator.0.borrow().len(), 4);
        assert!(allocator.0.borrow().values().all(|&count| count == 1));
        allocator.0.borrow_mut().clear();
        super::super::compile_program_with_pipeline(&module, &REGISTERS, &pipeline).unwrap();
        assert_eq!(allocator.0.borrow().len(), 4);
        assert!(allocator.0.borrow().values().all(|&count| count == 1));
    }

    #[test]
    fn chain_output_budget_preserves_leaves_and_cached_dependencies() {
        // Keep the leaves late in source order and make the first ready chain
        // too large, followed by an exact-fit chain and one that exhausts the
        // remaining allowance. An ancestor of the rejected chain stays unproved.
        let module = keel_ir::parse(
            "func @parent(i64) -> i64 cc(fast) local {
block0(v0:i64):
 v1 = call @large(v0)
 return v1
}
func @large(i64) -> i64 cc(fast) local {
block0(v0:i64):
 v1 = call @leaf0(v0)
 v2 = call @leaf1(v1)
 return v2
}
func @small(i64) -> i64 cc(fast) local {
block0(v0:i64):
 v1 = call @leaf0(v0)
 return v1
}
func @other(i64) -> i64 cc(fast) local {
block0(v0:i64):
 v1 = call @leaf1(v0)
 return v1
}
func @leaf0(i64) -> i64 cc(fast) local {
block0(v0:i64):
 return v0
}
func @leaf1(i64) -> i64 cc(fast) local {
block0(v0:i64):
 return v0
}
func @root(i64) -> i64 {
block0(v0:i64):
 v1 = call @parent(v0)
 v2 = call @small(v1)
 v3 = call @other(v2)
 return v3
}",
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        let symbols = crate::symbols::Symbols::new(&module);
        let request = request();
        for structured in [false, true] {
            let (all_summaries, all_prepared) = prepare(&symbols, &request, structured).unwrap();
            assert_eq!(all_summaries.len(), 6);
            let size = |body: &Output| match body {
                Output::Text(text) | Output::ElfText(text) => text.len(),
                Output::Structured(program) => program.items.len(),
            };
            let allowance = size(&all_prepared[&2].0);
            assert!(size(&all_prepared[&1].0) > allowance);
            for limit in [0, allowance - 1, allowance] {
                let (summaries, prepared) =
                    prepare_with_chain_output_limits(&symbols, &request, structured, limit, limit)
                        .unwrap();
                assert_eq!(summaries.len(), prepared.len());
                for name in ["parent", "large"] {
                    assert!(!summaries.contains_key(name));
                }
                assert!(!prepared.contains_key(&0));
                assert!(!prepared.contains_key(&1));
                assert_eq!(summaries.contains_key("small"), limit == allowance);
                assert_eq!(prepared.contains_key(&2), limit == allowance);
                if limit == 0 || limit == allowance {
                    assert!(!summaries.contains_key("other"));
                    assert!(!prepared.contains_key(&3));
                    assert_eq!(prepared.len(), if limit == 0 { 2 } else { 3 });
                }
                for index in [2, 4, 5] {
                    if index == 2 && limit != allowance {
                        continue;
                    }
                    let name = &module.functions[index].name;
                    assert_eq!(summaries.get(name), all_summaries.get(name));
                    // Accepted proofs retain the exact finalized body at its
                    // original module index, even after other bodies fail.
                    match (&prepared[&index].0, &all_prepared[&index].0) {
                        (Output::Text(actual), Output::Text(expected)) => {
                            assert_eq!(actual, expected);
                        }
                        (Output::Structured(actual), Output::Structured(expected)) => {
                            assert_eq!(actual, expected);
                        }
                        _ => panic!("output mode changed"),
                    }
                }
            }
        }
    }

    #[test]
    fn rejected_chain_bodies_leave_no_backend_counts() {
        let module = keel_ir::parse(
            "func @swap(i64, i64) -> i64 cc(fast) local {
block0(v0:i64, v1:i64):
 v2 = call @leaf(v1, v0)
 return v2
}
func @leaf(i64, i64) -> i64 cc(fast) local {
block0(v0:i64, v1:i64):
 v2 = isub v0, v1
 return v2
}
func @root(i64, i64) -> i64 {
block0(v0:i64, v1:i64):
 v2 = call @swap(v0, v1)
 return v2
}",
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        let symbols = crate::symbols::Symbols::new(&module);
        let request = request();
        let moves = |limit| {
            let ((_, prepared), report) = crate::backend_profile::capture(|| {
                prepare_with_chain_output_limits(&symbols, &request, false, limit, 0).unwrap()
            });
            let counter = crate::backend_profile::Counter::RegisterMoves as usize;
            let swap = report.functions.iter().find(|f| f.name == "swap").unwrap();
            assert_eq!(report.counters[counter], swap.counters[counter]);
            (prepared.contains_key(&0), swap.counters[counter])
        };
        let (accepted, kept) = moves(usize::MAX);
        assert!(accepted && kept > 0);
        assert_eq!(moves(0), (false, 0));
    }

    #[test]
    fn prepared_bodies_follow_the_emission_options() {
        // Speed moves the long constant before the loop.
        let called = "func @leaf(i64) -> i64 cc(fast) local {
block0(v0:i64):
 v1 = iconst.i64 0
 jump block1(v0, v1)
block1(v2:i64, v3:i64):
 v4 = iconst.i64 305419896
 v5 = xor v2, v4
 v6 = iconst.i64 -100
 v7 = iadd v3, v5
 v8 = icmp.slt v7, v6
 brif v8, block1(v5, v7), block2
block2:
 return v7
}
func @root(i64) -> i64 {
block0(v0:i64):
 v1 = call @leaf(v0)
 return v1
}";
        // Only called functions are prepared.
        let ordinary = called.replace("call @leaf(v0)", "iadd v0, v0");
        let mut bodies = Vec::new();
        for goal in [crate::CodegenGoal::Speed, crate::CodegenGoal::Size] {
            let options = crate::EmissionOptions {
                goal,
                pressure_schedule: goal == crate::CodegenGoal::Speed,
                ..Default::default()
            };
            let request = request().emission(options);
            let body = |source: &str| {
                let module = keel_ir::parse(source).unwrap();
                keel_ir::verify_module(&module).unwrap();
                let text = request.text(&module).unwrap();
                let (_, body) = text.split_once("_leaf:\n").unwrap();
                body.split_once("\tret").unwrap().0.to_owned()
            };
            assert_eq!(body(called), body(&ordinary));
            bodies.push(body(called));
        }
        assert_ne!(bodies[0], bodies[1]);
    }

    #[test]
    fn unknown_recursive_and_guarded_edges_never_publish_chain_proofs() {
        let source = chain(3);
        for modified in [
            source.replace("return v0", "v1 = call @f0(v0)\n return v1"),
            source.replace("return v0", "v1 = call @f2(v0)\n return v1"),
            format!(
                "decl @unknown(i64) -> i64\n{}",
                source.replace("return v0", "v1 = call @unknown(v0)\n return v1")
            ),
            source.replace("return v0", "asm \"nop\", \"\"()\n return v0"),
            source.replace(
                "@f2(i64) -> i64 cc(fast) local",
                "@f2(i64) -> i64 cc(fast) returns_twice local",
            ),
            source.replace(
                "@f2(i64) -> i64 cc(fast) local",
                "@f2(i64) -> i64 cc(fast) weak_odr",
            ),
            source.replace(
                "return v0",
                "v1 = inttoptr.ptr v0\n v2 = call_indirect v1(v0) : (i64) -> i64\n return v2",
            ),
            source.replace(
                "return v0",
                "v1 = inttoptr.ptr v0\n intrinsic memcpy(v1,v1,v0)\n return v0",
            ),
            source.replace("return v0", "return_call @f2(v0)"),
            format!(
                "data @tls = thread_local align 8 {{ i64 5 }}\n{}",
                source.replace("return v0", "v1 = symbol_addr @tls\n return v0")
            ),
            format!(
                "decl @personality()\n{}",
                source.replace(
                    "@f2(i64) -> i64 cc(fast) local",
                    "@f2(i64) -> i64 cc(fast) local personality @personality"
                )
            ),
            format!("file f0 = \"chain.keel\"\n{source}"),
        ] {
            assert!(proof(&modified).0.is_empty(), "{modified}");
        }
        // A declaration mismatch must not inherit a same-name definition's
        // summary, even before the module verifier rejects the malformed IR.
        let mut module = keel_ir::parse(&source).unwrap();
        let callee = module.functions[1].callees().next().unwrap().0;
        module.functions[1].callee_mut(callee).sig.returns[0].ext = keel_ir::ArgExt::Uext;
        let summaries = prepare(&crate::symbols::Symbols::new(&module), &request(), false)
            .unwrap()
            .0;
        assert!(summaries.contains_key("f2"));
        assert!(!summaries.contains_key("f1"));
    }
}
