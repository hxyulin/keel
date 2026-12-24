//! IR → Apple arm64 assembly text, with values in registers chosen by the
//! linear-scan allocator in [`crate::regalloc`].
//!
//! # Registers
//!
//! ```text
//! x0–x7    arguments and results of calls; never allocated
//! x8       address of a struct returned in memory (`sret`), both for
//!          calls and on entry; otherwise scratch, once the prologue has
//!          copied an incoming address out
//! x9–x15   allocatable, caller-saved: for values not live across a call
//! x16–x17  scratch (IP0/IP1, which the ABI already lets veneers clobber)
//! x18      reserved by Apple; never touched
//! x19–x28  allocatable, callee-saved: saved in the prologue if used
//! x29–x30  frame pointer and return address
//!
//! v0–v7    float arguments and results; never allocated
//! v8–v15   allocatable, callee-saved (only the low 64 bits, d8–d15,
//!          which is all a scalar float uses)
//! v16–v18  scratch
//! v19–v31  allocatable, caller-saved
//! ```
//!
//! Floats live in the SIMD/FP registers, named `s<n>` as f32 and `d<n>` as
//! f64; the same rules apply as for integers, with v16–v18 as the scratch
//! registers.
//!
//! Keeping x0–x7 out of the pool means setting up a call never has to move
//! a live value out of the way, and a spilled operand can always be
//! reloaded into a scratch register. Each instruction is lowered with its
//! operands in their allocated registers (or reloaded into x16, x17, x8 if
//! spilled) and computes straight into its result's register (or into x16
//! and stores it, if the result is spilled).
//!
//! A result may share a register with an operand that dies at the same
//! instruction (see the regalloc docs on program points), so **a lowering
//! must read every operand before it writes the destination**. Lowerings
//! that need several steps build intermediate values in scratch registers
//! and write the destination last.
//!
//! Values narrower than 64 bits have unspecified upper bits. Operations
//! whose result depends on those bits (comparisons, division, right shifts,
//! extensions) extend their operands first, into a scratch register.
//!
//! # Frame
//!
//! From the stack pointer up:
//!
//! ```text
//! sp + 0              outgoing stack arguments, for the call that needs most
//! ...                 copies of big structs that calls pass by value
//! ...                 a slot keeping a call's sret address across the call
//! ...                 struct parameters and an sret result held in registers
//! ...                 spill slots, 8 bytes each
//! ...                 IR stack slots, each at its alignment
//! ...                 padding to 16 bytes
//! ...                 callee-saved FP registers this function uses, in pairs
//! x29 - 16 * pairs    callee-saved general registers it uses, in pairs
//! x29                 saved x29 (frame pointer), saved x30 (return address)
//! x29 + 16            incoming stack arguments, in the caller's frame
//! ```
//!
//! On Darwin the save area holds whole pairs in the order that compact
//! unwind encodes; see `saved_pairs`.
//!
//! Calls store their stack arguments at `sp` directly: the area is part of
//! the fixed frame, so `sp` never moves after the prologue, except in a
//! function that allocates stack dynamically (`stack_alloc`,
//! `stack_restore`). There, x19 is the *base pointer*: it keeps the value
//! `sp` had after the prologue, and everything in the fixed frame but the
//! outgoing arguments is addressed from it. The outgoing arguments stay at
//! the bottom, at whatever `sp` is: `stack_alloc` moves `sp` down by the
//! size, rounded to 16, and returns the memory just above the outgoing
//! area, part of which held the old outgoing area.
//!
//! # Symbols
//!
//! Code may not contain absolute addresses: the executable is loaded at a
//! random address. A symbol's address is computed relative to the program
//! counter: `adrp` gives its 4 KiB page, `add` the offset within the page.
//! Symbols defined in another image (libc, a dylib) are only known at load
//! time, so their addresses come from the global offset table (GOT), a table
//! of pointers the loader fills in: `adrp` + `ldr` reads the GOT entry.
//!
//! # Debug info
//!
//! By default, every function has call frame information (`.cfi_*`), which unwinders
//! and debuggers need to walk through its frame. The frame is addressed
//! from x29, so the CFA is `x29 + 16` from the end of `mov x29, sp` on,
//! and the saved registers sit at fixed offsets from it.
//!
//! If the module names source files, instructions with a location get a
//! `.loc` directive, from which the assembler builds the DWARF line table.
//! The prologue takes the function's `dloc`, or else the first location
//! in the function, with column 0,
//! and the first located instruction is marked `prologue_end`, where a
//! debugger stops for a breakpoint on the function. An instruction
//! without a location continues the previous one's. `__debug_info` has
//! a compile unit and a subprogram per function, which makes the linker
//! record the object in the executable's debug map, which is how lldb
//! finds the line table; and the module's debug types, globals and
//! variables, which are in stack slots at fixed offsets from x29.

use crate::abi::{self, ArgKind, ArgLoc, Slot, StructClass};
use crate::data;
use crate::dwarf::{self, FrameDebug};
use crate::fold::{self, iconst};
use crate::integer_division::{reducible_divisor, signed_reciprocal, unsigned_reciprocal};
use crate::lowering::{self, BranchTarget, EdgeCopies};
use crate::metadata::{Cfi, Directive, Expression, SectionKind, Sink};
use crate::parallel_copy::for_each_move;
use crate::regalloc::{self, Allocation, Loc, Pools, RematRecipe};
use crate::{CodegenError, Format, loc_reg, pieces};
use keel_ir::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};
use keel_ir::{
    AbiParam, ArgExt, AsmClobber, AsmOperand, BinaryOp, Block, BlockCall, CallConv, Clause,
    ConvertOp, DataRef, EntityRef, FloatCC, Function, InlineAsm, Inst, InstData, IntCC, Intrinsic,
    Layout, Module, Ordering, OverflowOp, PhysReg, Purpose, RmwOp, Signature, Type, UnaryOp, Value,
    ValueDef,
};
use std::fmt::Write;
mod absolute_diff;
pub(crate) mod address_offsets;
mod aggregate_inputs;
mod aggregate_outputs;
mod compare_chain;
mod compare_neon;
mod constant_copies;
mod constant_plan;
mod copy_runs;
mod direct;
mod dispatch_tail;
mod early_copies;
mod entry_shortcut;
mod extended_add;
mod guarded_reduction;
pub(crate) mod indexed_address;
mod integer_neon;
mod intrinsic;
mod leaf_calls;
mod linux;
mod local_copies;
mod loop_constants;
mod loop_registers;
mod lower_control;
mod lower_memory;
mod lower_scalar;
mod lower_vector;
mod native;
mod neon;
mod neon_encoding;
mod outline_calls;
mod outline_sequences;
mod output;
mod overflow_branch;
mod packed_minmax;
mod plan;
mod scalar_neon;
mod shifted_test;
mod spill_tails;
mod structured;
mod vector;
use keel_asm_ir::{FieldId, Opcode};
use keel_asm_ir::{PageKind, SymbolicInstruction as Symbolic};
use native::Piece::{Class, Hex, Number, Reg as R, Text};
use native::{Address, Arg, Reg};
use outline_calls::CompiledFunction;
use output::Name;
pub(crate) use output::Output;

/// The largest offset an `ldp` or `stp` of 8-byte registers encodes.
const MAX_PAIR_OFFSET: usize = 504;

/// Where the frame keeps callee-saved pair `k`.
fn saved_pair_address(k: usize) -> Address {
    Address::offset("x29", -16 * (k as i64 + 1))
}

fn function_entry(func: &Function, out: &mut Output, linux: bool, function_sections: bool) {
    if linux {
        crate::metadata::elf_function_entry(out, func, function_sections, 4, false);
        return;
    }
    let name = &func.name;
    let symbol = Format::MachO.symbol(name);
    if let Some(section) = func.attrs.section {
        let (segment, name) = section
            .as_str()
            .split_once(',')
            .unwrap_or(("__TEXT", section.as_str()));
        let kind = if name == "__text" {
            SectionKind::Data
        } else {
            SectionKind::Code
        };
        out.section(segment, name, kind);
    } else {
        out.section("__TEXT", "__text", SectionKind::Data);
    }
    if func.attrs.retain {
        out.directive(Directive::NoDeadStrip(symbol.clone()));
    }
    if !func.local {
        out.directive(Directive::Global(symbol.clone()));
    }
    if func.hidden {
        out.directive(Directive::PrivateExtern(symbol.clone()));
    }
    if func.attrs.weak || func.weak_odr {
        out.directive(Directive::WeakDefinition(symbol.clone()));
    }
    out.align(func.attrs.align.unwrap_or_default().max(4).trailing_zeros());
    out.label(symbol);
    out.label(["L", name, "_begin"].concat());
}

/// The registers values are allocated to.
pub const REGISTERS: Pools = Pools {
    caller_saved: &[9, 10, 11, 12, 13, 14, 15],
    callee_saved: &[19, 20, 21, 22, 23, 24, 25, 26, 27, 28],
    float_caller_saved: &[19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31],
    float_callee_saved: &[8, 9, 10, 11, 12, 13, 14, 15],
};

/// Scratch registers, never allocated. Spilled operands are reloaded into
/// them in this order, a spilled result is computed in `S0`, and lowerings
/// use them for intermediate values.
const S0: u8 = 16;
const S1: u8 = 17;
const S2: u8 = 8;

/// Address scratch reserved only in functions with far spill slots.
const FAR_SPILL: u8 = 28;

/// The base pointer of functions that move `sp`; see "Frame".
const BASE: u8 = 19;

/// FP scratch registers, used like `S0`–`S2` for floats.
const FS0: u8 = 16;
const FS1: u8 = 17;
const FS2: u8 = 18;

/// The registers inline assembly operands go in: the argument and scratch
/// registers, which are never allocated, so moving operands in and out of
/// them disturbs no value.
const ASM_REGS: [u8; 11] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 16, 17];
const ASM_FREGS: [u8; 11] = [0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18];

/// Compiles a module into one assembly file for `clang`/`as`. Declared
/// functions are left as undefined symbols for the linker to resolve.
pub fn compile(module: &Module) -> Result<String, CodegenError> {
    compile_with(module, &REGISTERS)
}

/// Like [`compile`], allocating only from `pools`, which must be drawn from
/// [`REGISTERS`]. Tests use a tiny set to force spills.
pub fn compile_with(module: &Module, pools: &Pools) -> Result<String, CodegenError> {
    let selector = crate::OptionsSelector(crate::SelectionOptions::default());
    compile_with_pipeline(
        module,
        pools,
        &crate::CodegenPipeline {
            selector: &selector,
            allocator: &regalloc::AllocationTier::Full,
        },
    )
}

fn request<'a>(pools: &'a Pools<'a>, pipeline: &crate::CodegenPipeline<'a>) -> crate::Request<'a> {
    crate::Request::new(crate::Target::Aarch64AppleDarwin, *pipeline).pools(pools)
}

/// Compile using independently replaceable selection and allocation stages.
pub fn compile_with_pipeline(
    module: &Module,
    pools: &Pools,
    pipeline: &crate::CodegenPipeline<'_>,
) -> Result<String, CodegenError> {
    request(pools, pipeline).text(module)
}

/// Emit structured assembly, with explicit source fragments for unmigrated
/// instruction/directive paths and user inline assembly.
pub fn compile_program_with_pipeline(
    module: &Module,
    pools: &Pools,
    pipeline: &crate::CodegenPipeline<'_>,
) -> Result<keel_asm_ir::Program, CodegenError> {
    request(pools, pipeline).program(module)
}

/// Orders instructions, places long constants and widens copies before
/// allocation. The size goal sinks steps and places constants without the
/// pressure schedule: both take instructions out of loops, and together they
/// do not grow the code.
fn schedule(func: &Function, emission: crate::EmissionOptions) -> std::borrow::Cow<'_, Function> {
    let size = emission.goal == crate::CodegenGoal::Size;
    let func = if size && !emission.pressure_schedule {
        crate::schedule::sink(func)
    } else {
        crate::schedule::prepare(func, emission.pressure_schedule)
    };
    let func = if emission.pressure_schedule && emission.goal == crate::CodegenGoal::Speed {
        guarded_reduction::prepare(func)
    } else {
        func
    };
    let func = loop_constants::hoist(func, size || emission.pressure_schedule, emission.goal);
    let preset =
        size && crate::emission::function_goal(&func.attrs, emission.goal) == emission.goal;
    let pairs = pairs_memory(&func, preset || emission.pressure_schedule);
    copy_runs::widen(func, pairs)
}

/// Whether adjacent accesses of `func` may become one paired access, where
/// the size preset or the pressure schedule has `enabled` pairs. A dense
/// dispatch executes tight, latency-sensitive case bodies.
fn pairs_memory(func: &Function, enabled: bool) -> bool {
    enabled
        && !func.attrs.optnone
        && !func.attrs.preserve_memory_faults
        && !crate::dispatch_tail::has_large_dense_switch(func)
}

pub(crate) fn compile_output<'module>(
    module: &'module Module,
    pools: &'module Pools<'module>,
    pipeline: &crate::CodegenPipeline<'_>,
    output: crate::emission::OutputOptions<'_, 'module>,
    mut sink: crate::emission::Sink<'_>,
    linux: bool,
    emission: crate::EmissionOptions,
) -> Result<Output, CodegenError> {
    let structured = output.structured;
    let parallel = output.parallel.is_some();
    crate::validate_function_entries(module)?;
    if let Some((name, _)) = module.x86_target_feature_request() {
        return Err(CodegenError {
            func: name.to_owned(),
            message: "x86 function target features require x86_64-unknown-linux-gnu".into(),
        });
    }
    let selector = crate::emission::FunctionSelector(pipeline.selector);
    let pipeline = &crate::CodegenPipeline {
        selector: &selector,
        allocator: pipeline.allocator,
    };
    let target = if linux {
        crate::Target::Aarch64LinuxGnu
    } else {
        crate::Target::Aarch64AppleDarwin
    };
    let mut tagged_va_arg = None;
    for f in &module.functions {
        for (_, inst) in f.layout_insts() {
            let data = f.inst_data(inst);
            if matches!(data, InstData::AggregateVaArg { .. })
                || data.call_args().is_some_and(|args| args.has_explicit_abi())
            {
                return Err(CodegenError {
                    func: f.name.clone(),
                    message: "explicit call operand ABI and aggregate va_arg homes are unsupported by AArch64".into(),
                });
            }
            if let InstData::VaArg {
                x86_vector_abi: Some(_),
                ..
            } = data
            {
                tagged_va_arg.get_or_insert(&f.name);
            }
        }
    }
    crate::reject_x86_vector_abi_signatures(module, "AArch64")?;
    if let Some(name) = tagged_va_arg {
        return Err(CodegenError {
            func: name.clone(),
            message: "explicit x86 vector ABI transport is not implemented on AArch64".into(),
        });
    }
    crate::reject_f80(module, "AArch64")?;
    crate::validate_vector_width_per_function(module, 8, &[], |_, _| Ok(16), |_, _, _| false)?;
    crate::validate_sections_and_linkage(module, target)?;
    backend_scope!(Module);
    pipeline.validate_target(target)?;
    pools.assert_subset_of(&REGISTERS);
    let new_output = move || {
        if linux && !structured {
            Output::ElfText(Default::default())
        } else {
            Output::new(structured)
        }
    };
    let mut out = new_output();
    if linux {
        out.directive(Directive::ElfSection {
            name: ".text".into(),
            flags: 6,
            nobits: false,
        });
    } else {
        out.section("__TEXT", "__text", SectionKind::Data);
    }
    let debug = dwarf::emit_files(&mut out, module);
    let symbols = std::sync::Arc::new(crate::symbols::Symbols::new(module));
    let (leaf_summaries, prepared_leaves) = if linux
        || emission.backend_mode == crate::BackendMode::CompileSpeed
        || emission.replaceable_functions
    {
        (
            leaf_calls::Summaries::default(),
            leaf_calls::Prepared::default(),
        )
    } else {
        let request = crate::Request::new(target, *pipeline)
            .pools(pools)
            .emission(emission);
        leaf_calls::prepare(&symbols, &request, structured)?
    };
    let outline = !linux && crate::emission::can_outline_calls(module, emission);
    let mut functions = Vec::new();
    let function_symbols = std::sync::Arc::clone(&symbols);
    let compile_function = move |original: &Function,
                                 pipeline: crate::CodegenPipeline<'_>,
                                 out: &mut Output|
          -> Result<_, CodegenError> {
        // Direct emission sizes every call as one `bl`.
        if emission.backend_mode == crate::BackendMode::CompileSpeed
            && !debug
            && !emission.replaceable_functions
            && let Some(static_bytes) =
                direct::emit(original, &function_symbols, out, linux, emission)
        {
            return Ok((
                FrameDebug {
                    static_bytes,
                    ..Default::default()
                },
                Default::default(),
            ));
        }
        let homes = dwarf::needs_debug_frame(module, original);
        let pieces = aggregate_inputs::register_pieces;
        let mut promoted = crate::aggregate_results::promote(original, homes, pieces);
        crate::aggregate_results::promote_exits(&mut promoted, homes, emission.goal, pieces);
        aggregate_inputs::promote(&mut promoted, homes, linux, emission.pressure_schedule);
        crate::aggregate_outputs::promote(&mut promoted, homes, |sig| {
            aggregate_outputs::plan(
                sig,
                linux,
                emission.goal == crate::CodegenGoal::Size && !original.attrs.optnone,
            )
        });
        let lowered = vector::lower(&promoted);
        let func = schedule(&lowered, emission);
        let request = crate::Request::new(target, pipeline)
            .pools(pools)
            .emission(emission);
        let mut compiler = FunctionCompiler::new(
            &func,
            &function_symbols,
            &request,
            structured,
            &leaf_summaries,
        )?;
        compiler.debug = debug;
        compiler.unwind_tables = emission.unwind_tables;
        compiler.function_sections = emission.function_sections;
        compiler.replaceable_functions = emission.replaceable_functions;
        let (frame_register, slots) = if debug {
            compiler.slot_frame_offsets()
        } else {
            (None, Vec::new())
        };
        let static_bytes = if emission.stack_frame_warning.is_some() {
            compiler.static_frame_bytes()
        } else {
            0
        };
        let mut values = None;
        if debug && !func.debug_values.is_empty() {
            let base = compiler.frame_base().1;
            let spill_base = compiler.spill_base as i64;
            values = compiler.source_locs.plan_values(
                &func,
                &compiler.alloc,
                &compiler.order,
                &compiler.selection,
                |r| r,
                64,
                |slot| Some(base + spill_base + 8 * i64::from(slot)),
            );
        }
        let (scope_marks, calls) = compiler.compile(out, outline);
        Ok((
            FrameDebug {
                static_bytes,
                slots,
                scope_marks,
                values,
                frame_register,
            },
            calls,
        ))
    };
    // Outlining compares the functions' programs, so it keeps them as they are.
    let map = output
        .parallel
        .and_then(|parallel| Some((parallel.map.clone()?, parallel.lag())))
        .filter(|_| !outline);
    let frames = output.emit_functions(
        module,
        *pipeline,
        crate::emission::FunctionOutputs {
            destination: &mut out,
            prepared: prepared_leaves,
            collect_frames: debug || emission.stack_frame_warning.is_some(),
        },
        new_output,
        move |function, pipeline, out| {
            let (frame, calls) = compile_function(function, pipeline, out)?;
            // While the calling thread keeps up, it takes the program as
            // it is. A worker's output holds its function alone.
            let mapped = map
                .as_ref()
                .filter(|(_, lag)| lag.behind())
                .and_then(|(map, _)| Some(map(out.take_program()?)));
            Ok((frame, (calls, mapped)))
        },
        |out, body, (mut calls, mapped)| {
            if let Some(mapped) = mapped {
                if out.position() != 0 {
                    out.flush(&mut sink);
                }
                sink.mapped(mapped);
                return Ok(());
            }
            if let Some(body) = body {
                if outline && parallel {
                    // Worker-local positions start at zero.
                    calls.shift(out.position());
                }
                out.append(body);
            }
            outline_calls::finish_unit(out, &mut sink, outline, &mut functions, calls);
            Ok(())
        },
    )?;
    if outline {
        outline_calls::run(module, &mut out, &mut sink, functions);
    }
    if let Some(warning) = emission.stack_frame_warning {
        warning.check(module, &frames);
    }
    crate::metadata::finish_module(
        &mut out,
        &symbols,
        target,
        emission,
        debug.then_some(&frames),
        |out, object, init| {
            if linux {
                data::emit_elf(out, object, init, emission.data_sections);
            } else {
                data::emit_macho(out, object, init, &symbols);
            }
        },
        |out| out.flush(&mut sink),
    )?;
    Ok(out)
}

/// How far a conditional branch (`b.cond`, `cbz`, `cbnz`) reaches: a
/// signed 19-bit count of instructions, ±1 MiB.
const COND_BRANCH_RANGE: usize = 1 << 20;

/// Makes the conditional branches of a function too big for them to be
/// sure to reach their targets into a branch on the opposite condition
/// over a `b`, which reaches ±128 MiB. Interpreter loops get that big.
/// `adr` has the same range and becomes `adrp` and `add`: a shared dispatch
/// tail can be far from the table it loads.
/// Relaxes the function whose text is `out[start..]`. New labels start with
/// `local`.
fn relax_branches(out: &mut String, start: usize, local: &str, test_bits: bool) {
    if test_bits || std::env::var_os("KEEL_AARCH64_PRECISE_BRANCHES").is_some() {
        let mut text = out.split_off(start);
        output::precise::relax_source(&mut text, local);
        out.push_str(&text);
        return;
    }
    // An upper bound on the size: every line that is not a label, a
    // comment or a directive is one instruction; data in the code is
    // jump table entries, four bytes each. Each counted line takes at least
    // one byte of text, so short functions need no line scan at all.
    if (out.len() - start).saturating_mul(4) < COND_BRANCH_RANGE {
        return;
    }
    let size: usize = out[start..]
        .lines()
        .filter(|l| l.starts_with('\t') && !l.starts_with("\t;"))
        .filter(|l| !l.starts_with("\t.") || l.starts_with("\t.long"))
        .count()
        * 4;
    if size < COND_BRANCH_RANGE {
        return;
    }
    let mut text = out.split_off(start);
    relax_text(&mut text, local, &mut 0);
    out.push_str(&text);
}
fn relax_text(out: &mut String, local: &str, n: &mut usize) {
    let mut relaxed = String::with_capacity(out.len() + out.len() / 8);
    for line in out.lines() {
        // The inverted branch up to its target, which skips the `b`.
        let far = |inverse: String, target: &str| {
            let near = format!("{local}_near{n}");
            let near = keel_asm_ir::macho::Symbol(&near);
            format!("\t{inverse}{near}\n\tb\t{target}\n{near}:\n")
        };
        let rewritten = if let Some((cond, target)) = line
            .strip_prefix("\tb.")
            .and_then(|rest| rest.split_once('\t'))
        {
            Some(far(format!("b.{}\t", invert_cond(cond)), target))
        } else if let Some((op, rest)) = line
            .strip_prefix("\tcbz\t")
            .map(|r| ("cbnz", r))
            .or_else(|| line.strip_prefix("\tcbnz\t").map(|r| ("cbz", r)))
        {
            let (reg, target) = rest.split_once(", ").expect("cbz reg, label");
            Some(far(format!("{op}\t{reg}, "), target))
        } else if let Some((reg, target)) = line
            .strip_prefix("\tadr\t")
            .and_then(|rest| rest.split_once(", "))
            .filter(|(_, target)| target.trim_matches('"').starts_with(local))
        {
            Some(page_address(reg, target, local))
        } else {
            None
        };
        match rewritten {
            Some(code) => {
                relaxed.push_str(&code);
                *n += 1;
            }
            None => {
                relaxed.push_str(line);
                relaxed.push('\n');
            }
        }
    }
    *out = relaxed;
}

/// `adr reg, target` for a target anywhere in the section.
fn page_address(reg: &str, target: &str, local: &str) -> String {
    if local.starts_with(Format::Elf.local()) {
        format!("\tadrp\t{reg}, {target}\n\tadd\t{reg}, {reg}, :lo12:{target}\n")
    } else {
        format!("\tadrp\t{reg}, {target}@PAGE\n\tadd\t{reg}, {reg}, {target}@PAGEOFF\n")
    }
}

/// The DWARF number of an `x` or `d` register.
fn dwarf_register(class: char, register: u8) -> u8 {
    register + if class == 'd' { 64 } else { 0 }
}

/// The condition code that holds when `cond` does not.
fn invert_cond(cond: &str) -> &'static str {
    match cond {
        "eq" => "ne",
        "ne" => "eq",
        "hs" | "cs" => "lo",
        "lo" | "cc" => "hs",
        "mi" => "pl",
        "pl" => "mi",
        "vs" => "vc",
        "vc" => "vs",
        "hi" => "ls",
        "ls" => "hi",
        "ge" => "lt",
        "lt" => "ge",
        "gt" => "le",
        "le" => "gt",
        _ => panic!("unknown condition `{cond}`"),
    }
}

/// The stack address that an access of type `ty` at `addr` needs no
/// register for, and the offset of the access from the frame base. `addr`
/// is the address of a slot, or a constant offset from one that selection
/// recorded in `addresses`. The access must be able to encode the offset:
/// `ldr`/`str`'s immediate is 12 bits unsigned, scaled by the access size.
fn folded_offset(
    func: &Function,
    offsets: &crate::stack_frame::SlotOffsets,
    addresses: &HashMap<Value, (Value, i64)>,
    addr: Value,
    ty: Type,
) -> Option<(Value, usize)> {
    let addr = func.resolve(addr);
    let (base, field) = match addresses.get(&addr) {
        Some(&(base, offset)) => (func.resolve(base), offset),
        None => (addr, 0),
    };
    let ValueDef::Result(inst, _) = func.value_def(base) else {
        return None;
    };
    let InstData::StackAddr { slot } = *func.inst_data(inst) else {
        return None;
    };
    let offset = usize::try_from((offsets[slot.index()] as i64).checked_add(field)?).ok()?;
    let size = if ty == Type::Ptr {
        8
    } else {
        ty.bytes()? as usize
    };
    ((size <= 8 || ty.is_vector()) && offset.is_multiple_of(size) && offset / size < 4096)
        .then_some((base, offset))
}

/// The 8-bit `fmov` immediate encoding `value`, if there is one: a sign,
/// an exponent from -3 to 4 and four fraction bits.
fn fmov_imm8(value: f64) -> Option<u32> {
    let bits = value.to_bits();
    let exponent = (bits >> 52) & 0x7ff;
    if bits & ((1 << 48) - 1) != 0 || !(0x3fc..=0x403).contains(&exponent) {
        return None;
    }
    let sign = (bits >> 63) as u32;
    let fraction = ((bits >> 48) & 15) as u32;
    Some(sign << 7 | ((exponent >> 9) as u32 & 1) << 6 | (exponent as u32 & 3) << 4 | fraction)
}

/// One checked plan shared by preallocation folding and emission. Narrow
/// comparisons expect their input extended to 32 bits like the constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AddSubImmediate {
    constant: Value,
    input: Value,
    imm12: u32,
    shift: u8,
    subtract: bool,
}

fn addsub_immediate(
    func: &Function,
    data: &InstData,
    size_comparisons: bool,
) -> Option<AddSubImmediate> {
    let (args, subtract, commute, positive_only) = match *data {
        InstData::Binary {
            op: BinaryOp::Iadd,
            args,
        } => (args, false, true, false),
        InstData::Binary {
            op: BinaryOp::Isub,
            args,
        } => (args, true, false, false),
        InstData::Binary {
            op: BinaryOp::Ptradd,
            args,
        } => (args, false, false, false),
        InstData::Icmp { cond, args } => (
            args,
            true,
            false,
            !size_comparisons && !matches!(cond, IntCC::Eq | IntCC::Ne),
        ),
        _ => return None,
    };
    let ty = func.value_type(func.resolve(args[0]));
    let offset = matches!(
        data,
        InstData::Binary {
            op: BinaryOp::Ptradd,
            ..
        }
    );
    if !(matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64) || offset && ty == Type::Ptr) {
        return None;
    }
    // Only the low bits of narrow arithmetic are defined.
    let unsigned = matches!(data, InstData::Icmp { cond, .. } if !is_signed(*cond));
    for side in if commute { &[1, 0][..] } else { &[1][..] } {
        let constant = func.resolve(args[*side]);
        let Some(raw) = iconst(func, constant) else {
            continue;
        };
        let signed = match ty {
            Type::I8 | Type::I16 => extended_constant(ty, raw, !unsigned),
            Type::I32 => raw as i32 as i64,
            _ => raw,
        };
        if positive_only && signed < 0 && !is_narrow(ty) {
            continue;
        }
        let magnitude = signed.unsigned_abs();
        // CMP against a negative constant subtracts via its complement plus
        // a carry-in. Both sums match CMN by the positive magnitude in the
        // signed and unsigned domains. Zero keeps CMP, and neither signed
        // minimum fits the immediate encoding below.
        let (imm12, shift) = if magnitude < 4096 {
            (magnitude as u32, 0)
        } else if magnitude & 4095 == 0 && magnitude >> 12 < 4096 {
            ((magnitude >> 12) as u32, 12)
        } else {
            continue;
        };
        return Some(AddSubImmediate {
            constant,
            input: func.resolve(args[1 - *side]),
            imm12,
            shift,
            subtract: subtract ^ (signed < 0),
        });
    }
    None
}

/// The constant `k` of type `ty` as an immediate of AND, ORR and EOR. The
/// upper bits of a narrow constant may be anything. Zeros come first, because
/// they keep the result zero-extended.
fn logical_immediate(ty: Type, k: i64) -> Option<keel_asm_ir::aarch64::LogicalImmediate> {
    let width = if fits_w(ty) { 32 } else { 64 };
    [false, true].into_iter().find_map(|signed| {
        native::logical_immediate(extended_constant(ty, k, signed) as u64, width)
    })
}

/// The operand of `data` that is a constant encoded in the instruction
/// itself, and that immediate: typed add/sub/compare plans can reverse the
/// operation and shift a 12-bit magnitude; pointer forms stay unsigned and
/// unshifted. Logical masks use the execution width, a shift amount is taken
/// modulo the width, a stored zero is the zero register, and a NEON shift
/// always has its amount in the instruction.
fn folded_imm(func: &Function, data: &InstData, size_comparisons: bool) -> Option<(Value, i64)> {
    if let Some(plan) = addsub_immediate(func, data, size_comparisons) {
        return Some((plan.constant, i64::from(plan.imm12) << plan.shift));
    }
    let fits = |v| iconst(func, v).filter(|k| (0..4096).contains(k));
    match *data {
        InstData::Binary { op, args } if func.value_type(func.resolve(args[0])) != Type::I128 => {
            let ty = func.value_type(func.resolve(args[0]));
            match op {
                BinaryOp::Iadd | BinaryOp::Ptradd | BinaryOp::Isub => {
                    fits(args[1]).map(|k| (args[1], k))
                }
                BinaryOp::And | BinaryOp::Or | BinaryOp::Xor
                    if matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64) =>
                {
                    // These operations commute. Prefer the RHS, but also fold
                    // raw IR with a constant on the LHS, without an IR rewrite.
                    [args[1], args[0]].into_iter().find_map(|v| {
                        let k = iconst(func, v)?;
                        logical_immediate(ty, k).map(|plan| (func.resolve(v), plan.value as i64))
                    })
                }
                BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr => {
                    let bits = 8 * ty.bytes()? as i64;
                    iconst(func, args[1]).map(|k| (args[1], k & (bits - 1)))
                }
                _ => None,
            }
        }
        InstData::Icmp { args, .. } if func.value_type(func.resolve(args[0])) == Type::Ptr => {
            fits(args[1]).map(|k| (args[1], k))
        }
        InstData::Store { value, .. } => (iconst(func, value) == Some(0)
            && !func.value_type(func.resolve(value)).is_float())
        .then_some((value, 0)),
        // The verifier asks for a constant in the range of the instruction.
        InstData::Neon { op, ty, ref args }
            if op.memory().is_none() && op.immediate_range(ty).is_some() =>
        {
            let shift = *args.last()?;
            iconst(func, shift).map(|k| (shift, k))
        }
        _ => None,
    }
}

/// An integer select with an arm of 0, 1 or -1, which `csel`, `csinc` and
/// `csinv` read from the zero register.
struct ConstantSelect {
    op: &'static str,
    /// The arm that stays in a register. Without one both arms are constants.
    kept: Option<Value>,
    /// The instruction takes the kept arm when the select's condition fails.
    inverted: bool,
    folded: [Option<Value>; 2],
}

fn constant_select(func: &Function, data: &InstData) -> Option<ConstantSelect> {
    let InstData::Select { args } = *data else {
        return None;
    };
    let [a, b] = [args[1], args[2]].map(|v| func.resolve(v));
    if !matches!(
        func.value_type(a),
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
    ) {
        return None;
    }
    let op = |v| match iconst(func, v)? {
        0 => Some("csel"),
        1 => Some("csinc"),
        -1 => Some("csinv"),
        _ => None,
    };
    let zero = |v| iconst(func, v) == Some(0);
    match (op(a), op(b)) {
        (Some(op), _) if zero(b) => Some(ConstantSelect {
            op,
            kept: None,
            inverted: true,
            folded: [Some(a), Some(b)],
        }),
        (_, Some(op)) => {
            let kept = (!zero(a)).then_some(a);
            Some(ConstantSelect {
                op,
                kept,
                inverted: false,
                folded: [kept.is_none().then_some(a), Some(b)],
            })
        }
        (Some(op), None) => Some(ConstantSelect {
            op,
            kept: Some(b),
            inverted: true,
            folded: [Some(a), None],
        }),
        (None, None) => None,
    }
}

/// The constant operand of an atomic update of one register, and its value.
/// The LSE lowering builds what the instruction takes, negated or
/// complemented for a subtraction or an and, in a scratch register.
fn atomic_constant(func: &Function, data: &InstData) -> Option<(Value, i64)> {
    let InstData::AtomicRmw { args, .. } = *data else {
        return None;
    };
    let operand = func.resolve(args[1]);
    iconst(func, operand).map(|k| (operand, k))
}

/// The constants `data` uses without a register for them, besides a
/// [`folded_imm`]: the arms of a [`constant_select`] and, without the Linux
/// exclusive-pair sequences, an [`atomic_constant`].
fn folded_constants(func: &Function, data: &InstData, linux: bool) -> impl Iterator<Item = Value> {
    let arms = constant_select(func, data).map_or([None; 2], |select| select.folded);
    let atomic = (!linux)
        .then(|| atomic_constant(func, data))
        .flatten()
        .map(|(v, _)| v);
    arms.into_iter().flatten().chain(atomic)
}

/// Appends the operands of `data` folded into it: a stack address
/// [`folded_offset`] addresses directly, a [`folded_imm`] and the
/// [`folded_constants`].
fn folds(
    func: &Function,
    offsets: &crate::stack_frame::SlotOffsets,
    addresses: &HashMap<Value, (Value, i64)>,
    data: &InstData,
    out: &mut Vec<Value>,
    size_comparisons: bool,
    linux: bool,
) {
    let addr = match *data {
        InstData::Load { ty, addr, .. } => Some((addr, ty)),
        InstData::Store { value, addr, .. } => Some((addr, func.value_type(func.resolve(value)))),
        _ => None,
    }
    .and_then(|(addr, ty)| folded_offset(func, offsets, addresses, addr, ty))
    .map(|(slot, _)| slot);
    out.extend(addr);
    out.extend(folded_imm(func, data, size_comparisons).map(|(v, _)| v));
    out.extend(folded_constants(func, data, linux));
    out.extend(fold::null_input(func, data));
    out.extend(folded_divisor(func, data));
    out.extend(lowering::wide_shift_count(func, data).map(|(v, _)| v));
}

/// A quotient by a [`reducible_divisor`] never reads the divisor's register.
fn folded_divisor(func: &Function, data: &InstData) -> Option<Value> {
    match *data {
        InstData::Binary {
            op: BinaryOp::Sdiv | BinaryOp::Udiv,
            args,
        } if reducible_divisor(func, data).is_some() => Some(func.resolve(args[1])),
        _ => None,
    }
}

/// Instructions that clobber the caller-saved registers: the shared
/// [`lowering::is_call`] set, and inline assembly that says so.
fn is_call(func: &Function, data: &InstData) -> bool {
    match data {
        // Inline assembly that clobbers allocatable caller-saved registers
        // is treated like a call, which keeps values out of all of them.
        InstData::InlineAsm { asm, .. } => asm.clobbers.iter().any(|c| match c {
            AsmClobber::Reg(PhysReg {
                float: false, num, ..
            }) => REGISTERS.caller_saved.contains(num),
            AsmClobber::Reg(PhysReg {
                float: true, num, ..
            }) => REGISTERS.float_caller_saved.contains(num),
            AsmClobber::Memory | AsmClobber::Flags => false,
        }),
        _ => lowering::is_call(func, data),
    }
}

/// The largest offset `ldr x, [sp, #imm]` can encode (12 bits, scaled by 8).
/// Spill slots are addressed this way, so they must fit below it.
const MAX_SLOT_OFFSET: usize = 4095 * 8;

/// The largest frame `sub sp` can allocate in two instructions (24 bits).
const MAX_FRAME_SIZE: usize = (1 << 24) - 16;

/// The predicate for taking a Brif's false edge. Keep fused comparisons on
/// NZCV; ordinary full-width integer truth tests can branch on the register.
///
/// `Zero` and `Bit` branch without setting NZCV. That is sound because no
/// generated sequence reads flags set outside itself: every NZCV consumer here
/// (fused branches, CSET, CSEL/FCSEL, the i128 compare, arithmetic and shift
/// helpers, overflow results, division guards and switch) is preceded by its own
/// defining instruction on every path through its lowering, and
/// `aarch64/vector.rs` has no NZCV consumers. A new flag-consuming lowering must
/// keep that property. Inline assembly can read NZCV without declaring it, so a
/// function with any opaque template keeps CMP and B.cond for every Brif.
enum BrifTest {
    Flags(&'static str),
    Zero(Reg),
    Nonzero(Reg),
    Bit { register: u8, bit: u8, set: bool },
}

fn mask_bit(ty: Type, mask: i64) -> Option<u8> {
    let mask = match ty {
        Type::I8 | Type::I16 => extended_constant(ty, mask, false) as u64,
        Type::I32 => u64::from(mask as u32),
        Type::I64 => mask as u64,
        _ => return None,
    };
    mask.is_power_of_two().then(|| mask.trailing_zeros() as u8)
}

struct RegisterSret<'a> {
    regs: Vec<Loc>,
    layout: &'a Layout,
    /// A fixed object can be addressed again after the call without keeping
    /// its pointer in the call's private save slot.
    stack_offset: Option<usize>,
}

struct FunctionCompiler<'a> {
    linux: bool,
    variadic_area: Option<usize>,
    func: &'a Function,
    symbols: &'a crate::symbols::Symbols<'a>,
    alloc: Allocation,
    dispatch_tails: HashMap<Inst, Inst>,
    entry_shortcut: Option<entry_shortcut::TaggedConversion>,
    #[cfg(feature = "experimental-dispatch")]
    independent_dispatch_tails: HashMap<Inst, Inst>,
    current_inst: Option<Inst>,
    allocation_index: Option<usize>,
    selection: crate::select::Selection,
    /// The condition of the last fused select, for `Selection::select_flags`.
    select_condition: &'static str,
    /// The edges that [`early_copies`] found.
    early_edges: early_copies::Edges,
    replicate_loads: HashMap<Inst, Value>,
    /// Vector shifts by a splatted constant, with the count.
    shifted_tests: HashMap<Inst, shifted_test::Test>,
    constant_shifts: HashMap<Inst, u32>,
    packed_absolute_values: HashMap<Inst, Value>,
    paired_memory_second: Option<Inst>,
    /// The result of `find_lone_stores`, once a load asks for it.
    lone_stores: std::cell::OnceCell<HashSet<lower_memory::Word>>,
    memory_pairs: bool,
    aggregate_pairs: bool,
    size_optimized: bool,
    bit_branches: bool,
    call_setup: Option<outline_calls::Recorder>,
    spill_tails: Option<spill_tails::Recorder>,
    packed_low_loads: HashMap<Inst, Value>,
    packed_minmax: HashMap<Inst, packed_minmax::MinMax>,
    extended_adds: HashMap<Inst, extended_add::ExtendedAdd>,
    absolute_values: HashMap<Inst, Value>,
    widening_adds: HashMap<Inst, vector::WideningAdd>,
    absolute_differences: HashMap<Inst, absolute_diff::ExactSabal>,
    /// Offset from `sp` of each IR stack slot.
    stack_slot_offsets: crate::stack_frame::SlotOffsets,
    /// `stack_addr` results only used as the address of loads and stores
    /// that address the slot directly (`[sp, #offset]`): the address
    /// itself is never computed.
    folded_values: fold::ValueSet,
    fused_compares: HashSet<Value>,
    /// Inline assembly has no declared flag inputs. Preserve the old NZCV
    /// definitions throughout such functions, including across block edges.
    has_opaque_asm: bool,
    asm_plans: HashMap<Inst, AsmPlan>,
    call_layouts: HashMap<Inst, abi::CallLayout>,
    /// Offset from `sp` of the area where calls put copies of big structs
    /// passed by value.
    copy_base: usize,
    /// Offset from `sp` of an 8-byte slot keeping a call's `sret` address
    /// across the call, for results that come back in registers.
    sret_save: Option<usize>,
    /// Offset from `sp` of the memory behind each `byval` parameter that
    /// arrived in registers, and behind an `sret` result returned in them.
    param_areas: Vec<Option<usize>>,
    /// Offset from `sp` of spill slot 0, above the areas for calls.
    spill_base: usize,
    /// Width of each vector spill home. The allocator keeps one-, two- and
    /// four-unit homes in separate pools, so a D home cannot alias a Q home.
    vector_spills: HashMap<u32, u32>,
    copy_temp: Option<u32>,
    /// The register the fixed frame is addressed from: `sp`, or x19 in a
    /// function that moves `sp`.
    base: &'static str,
    /// The slot alignment the prologue rounds `sp` down to, when above 16.
    realign: Option<u32>,
    /// The epilogue addresses the frame from `sp` instead of x29. A callee
    /// reloads x29 from memory just before it returns, so a frame that finds
    /// its record through x29 waits for that load, and its own reload of x29
    /// waits in turn: calls in a loop form one chain of loads. The prologue
    /// of the next call computes `sp` without any load. Set where `sp` stays
    /// put after the prologue. Size-optimized functions keep x29, whose
    /// epilogues do not depend on the frame size and so outline better.
    epilogue_from_sp: bool,
    /// Offset from x29 of the first variadic argument: the next 8-byte slot
    /// after the named stack parameters.
    variadic_offset: usize,
    /// Outgoing arguments, spill slots and IR stack slots; the
    /// callee-saved area is separate.
    frame_size: usize,
    /// A private leaf that neither needs nor observes a stack frame.
    frameless: bool,
    inline_copies: bool,
    extended_arguments: bool,
    /// Share ordinary return restoration after allocation, leaving value homes
    /// and the first return path unchanged. Tiny epilogues stay duplicated.
    share_returns: bool,
    return_epilogue_emitted: bool,
    /// The block emitted after the current one, which a branch can fall
    /// through to.
    next_block: Option<Block>,
    /// One more than the position of each emitted block, or zero.
    emitted: Vec<u32>,
    /// The order in which the blocks are emitted.
    order: Vec<Block>,
    out: Output,
    uses_trap: bool,
    /// Exception handling, for a function with a personality.
    eh: ExceptionTable,
    /// Whether to emit `.loc` directives.
    debug: bool,
    unwind_tables: crate::UnwindTables,
    /// Whether an ELF function gets a section of its own.
    function_sections: bool,
    /// Call global functions through the GOT: [`crate::EmissionOptions`].
    replaceable_functions: bool,
    source_locs: dwarf::SourceLocations,
    /// The moves of a call's arguments or an edge's block arguments, kept
    /// between parallel copies rather than allocated for each.
    copies: Vec<(Loc, Loc)>,
}

lowering::impl_edge_copies!(FunctionCompiler);

impl<'a> FunctionCompiler<'a> {
    lowering::copy_abi_results!(abi, RegisterSret<'_>);
    lowering::control_edges!(BrifTest);

    /// Starts a label that never becomes a symbol of the object. On ELF an
    /// `L` label shares its name space with C identifiers.
    fn local_prefix(&self) -> &'static str {
        if self.linux {
            Format::Elf.local()
        } else {
            Format::MachO.local()
        }
    }

    fn jump_edge(&mut self, target: BranchTarget<'_>) {
        match target {
            BranchTarget::Block(block) => self.out.branch_name(false, self.block_name(block)),
            BranchTarget::Label(label) => self.out.branch(false, label.to_owned()),
        }
    }

    fn conditional_edge(&mut self, test: BrifTest, truth: bool, target: BranchTarget<'_>) {
        let name = match target {
            BranchTarget::Block(block) => self.block_name(block),
            BranchTarget::Label(label) => Name::Text(label),
        };
        self.brif_branch(&test, truth, name);
    }

    /// The edge whose copies should run before the branch, so that the branch
    /// itself reaches its block. That is the back edge of a loop, or an edge
    /// that the other one would otherwise have to jump over. `read` has the
    /// general registers that are read after the copies.
    fn early_edge(&self, inst: Inst, dests: &[BlockCall; 2], read: u64) -> Option<usize> {
        // Copies also work in the scratch registers.
        let scratch = 1 << S0 | 1 << S1 | 1 << S2;
        [0, 1].into_iter().find(|&edge| {
            let (block, other) = (dests[edge].block, dests[1 - edge].block);
            self.early_edges.contains(&(inst, edge))
                && self.next_block != Some(block)
                && (self.emitted[block.index()] != 0 || self.next_block == Some(other))
                && early_copies::written_registers(self.func, &self.alloc, inst, &dests[edge])
                    .is_some_and(|written| (written | scratch) & read == 0)
        })
    }

    fn branch_unless_next(&mut self, target: Block) {
        if self.next_block != Some(target) {
            let at = self.spill_tails.is_some().then(|| self.out.position());
            self.jump_edge(BranchTarget::Block(target));
            if let Some(start) = at
                && let Some(tails) = &mut self.spill_tails
            {
                tails.branch(target, start..self.out.position());
            }
        }
    }

    fn cfi(&mut self, directive: Cfi) {
        if self.unwind_tables == crate::UnwindTables::All || self.func.personality.is_some() {
            self.out.directive(Directive::Cfi(directive));
        }
    }

    /// The offset of each stack slot from `x29`, the frame pointer. The
    /// prologue sets `x29` to `sp` on entry, less the 16 bytes of its own
    /// pair, and then lowers `sp` by 16 per pair of saved registers and
    /// by the frame size; slots are at fixed offsets from that `sp`.
    /// Dynamic allocations move `sp` further, but `x29` stays put, which
    /// is why debuggers address variables from it.
    ///
    /// A realigned frame has no fixed distance from `x29`, so its slots are
    /// addressed from the base register instead, returned as a DWARF register.
    fn frame_base(&self) -> (Option<u8>, i64) {
        if self.realign.is_some() {
            (Some(if self.base == "x19" { 19 } else { 31 }), 0)
        } else {
            let pairs = self.alloc.callee_saved_used.len().div_ceil(2)
                + self.alloc.float_callee_saved_used.len().div_ceil(2);
            (None, -((16 * pairs + self.frame_size) as i64))
        }
    }

    fn slot_frame_offsets(&self) -> (Option<u8>, Vec<i64>) {
        let (register, base) = self.frame_base();
        let offsets = if self.func.debug_vars.is_empty() {
            Vec::new()
        } else {
            self.stack_slot_offsets
                .debug_offsets()
                .map(|offset| base + offset as i64)
                .collect()
        };
        (register, offsets)
    }

    /// Checks the function, then plans it in phases: call area, inline
    /// assembly, allocation pools, selection and covers, allocation, spill
    /// area, IR stack slots and the frame size.
    fn new(
        func: &'a Function,
        symbols: &'a crate::symbols::Symbols<'a>,
        request: &crate::Request<'_>,
        structured: bool,
        leaf_summaries: &leaf_calls::Summaries,
    ) -> Result<Self, CodegenError> {
        let pools = request.pools.unwrap_or(&REGISTERS);
        let pipeline = &request.pipeline;
        let linux = request.target == crate::Target::Aarch64LinuxGnu;
        let separate_slots = request.emission.separate_slots;
        let module = symbols.module;
        let err = |message: String| CodegenError {
            func: func.name.clone(),
            message,
        };
        plan::preflight(func, symbols, linux).map_err(err)?;
        let param_kinds = param_kinds(&func.sig.params);
        let (param_locs, incoming) = abi::arg_locs_for(&param_kinds, param_kinds.len(), linux);
        // One walk finds which (mostly rare) instruction kinds occur, so the
        // checks and covers below only scan functions that can match. Raw IR
        // use counts never change while selecting this function.
        let facts = crate::kinds::FunctionFacts::new(func);
        let present = facts.kinds;
        plan::check_instructions(func, present).map_err(err)?;
        let eh = if present.landing_pad || present.eh_typeid {
            ExceptionTable::new(func).map_err(err)?
        } else {
            ExceptionTable::default()
        };
        plan::check_tail_calls(&facts, linux).map_err(err)?;
        let calls = plan::CallArea::plan(func, &facts, &param_locs, linux).map_err(err)?;
        let moves_sp = present.intrinsic
            && func.layout_insts().any(|(_, inst)| {
                matches!(
                    func.inst_data(inst),
                    InstData::Intrinsic {
                        id: Intrinsic::StackAlloc | Intrinsic::StackRestore,
                        ..
                    }
                )
            });
        let asm = plan::InlineAsmPlans::plan(func, present, moves_sp).map_err(err)?;
        let goal = crate::emission::function_goal(&func.attrs, request.emission.goal);
        let size_preset =
            request.emission.goal == crate::CodegenGoal::Size && goal == crate::CodegenGoal::Size;
        let size_optimized = size_preset && !func.attrs.optnone;
        let inline_copies = size_preset
            && !func.attrs.optnone
            && !func.attrs.naked
            && !func.attrs.interrupt
            && !func.attrs.preserve_memory_faults
            && !present.inline_asm
            && present.intrinsic;
        let has_tls_getter = plan::has_tls_getter(func, symbols, present);
        let private_bank =
            plan::argument_bank(func, module, pools, incoming, has_tls_getter, linux);
        let compact_allocator =
            pipeline.allocator.call_site_base() == Some(crate::regalloc::AllocationTier::Compact);
        // On Linux admit only scalar register ABIs. Normal leaves and
        // register-only callbacks need no Linux-specific argument staging.
        let linux_size_register_abi = linux
            && compact_allocator
            && size_preset
            && incoming == 0
            && !present.return_call
            && (!present.intrinsic
                || (inline_copies
                    && func.layout_insts().all(|(_, inst)| {
                        let data = func.inst_data(inst);
                        !matches!(data, InstData::Intrinsic { .. })
                            || intrinsic::inline_copy(func, data).is_some()
                    })))
            && !present.atomic
            && plan::scalar_register_signature(&func.sig)
            && facts.calls.iter().all(|&inst| {
                matches!(func.inst_data(inst), InstData::CallIndirect { sig, args, .. }
                    if !args.has_explicit_abi()
                        && args.len() == func.signature(*sig).params.len()
                        && plan::scalar_register_signature(func.signature(*sig)))
            })
            && (0..func.num_values()).all(|i| {
                matches!(
                    func.value_type(Value::new(i)),
                    Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
                )
            });
        let reusable_arguments = plan::extended_argument_bank(func, pools, has_tls_getter, linux);
        let extended_bank = !private_bank
            && (!linux || linux_size_register_abi)
            && pipeline.allocator.call_site_base().is_some()
            && reusable_arguments;
        let allocation_pools =
            plan::AllocationPools::plan(pools, private_bank, extended_bank, &asm, moves_sp);
        let pools = allocation_pools.pools(pools);
        let mut covers = plan::Covers::select(
            asm.has_opaque_asm,
            pipeline,
            &facts,
            leaf_summaries,
            inline_copies,
            size_preset,
            linux,
        );
        if !linux && reusable_arguments && !facts.calls.is_empty() {
            covers.selection.segment_gprs = 0xff;
        }
        if reusable_arguments {
            plan::declare_fixed_gprs(func, &asm, &mut covers.selection);
        }
        if extended_bank {
            plan::prefer_abi_gprs(func, &param_locs, &calls, &mut covers.selection, linux);
        }
        crate::backend_profile::count_covers(&covers.selection);
        let bank = extended_bank.then(|| pipeline.allocator.call_site_base().unwrap());
        let dense = size_preset || request.emission.pressure_schedule;
        let copies = plan::Copies {
            call_layouts: &calls.call_layouts,
            param_locs: (dense && reusable_arguments).then_some(&param_locs[..]),
            constants: dense && !func.attrs.optnone,
            linux,
        };
        let mut alloc = plan::allocate(
            func,
            &pools,
            &covers.selection,
            pipeline,
            bank,
            inline_copies,
            copies,
        )
        .map_err(err)?;
        let mut spills = plan::SpillArea::plan(func, &alloc, calls.spill_base);
        let plan::InlineAsmPlans {
            mut asm_saved,
            asm_float_saved,
            has_opaque_asm,
            asm_plans,
        } = asm;
        if spills.end > MAX_SLOT_OFFSET {
            // Far spill accesses can run while the ordinary scratch registers
            // are holding operands or parallel-copy values.
            if pools.callee_saved.contains(&FAR_SPILL) {
                let callee_saved: Vec<_> = pools
                    .callee_saved
                    .iter()
                    .copied()
                    .filter(|&reg| reg != FAR_SPILL)
                    .collect();
                let pools = Pools {
                    callee_saved: &callee_saved,
                    ..pools
                };
                alloc = plan::allocate(
                    func,
                    &pools,
                    &covers.selection,
                    pipeline,
                    bank,
                    inline_copies,
                    copies,
                )
                .map_err(err)?;
                spills = plan::SpillArea::plan(func, &alloc, calls.spill_base);
            }
            asm_saved.push(FAR_SPILL);
        }
        // Slot offsets are aligned, so an `sp` aligned to the largest slot
        // alignment gives aligned addresses. `sp` is 16-byte aligned; the
        // prologue rounds it down further for slots aligned above that.
        let debug_frame = dwarf::needs_debug_frame(module, func);
        let (stack_slot_offsets, offset) = crate::stack_frame::SlotOffsets::layout_with(
            func,
            &facts.slots,
            spills.end,
            debug_frame,
            separate_slots,
        );
        let realign = Some(stack_slot_offsets.align(func)).filter(|&align| align > 16);
        let frame_size = offset.next_multiple_of(16);
        let plan::Covers {
            selection,
            absolute_values,
            absolute_differences,
            packed_absolute_values,
            packed_minmax,
            extended_adds,
            packed_low_loads,
            replicate_loads,
            shifted_tests,
            constant_shifts,
            widening_adds,
            fused_compares,
        } = covers;
        let folded_values = {
            backend_scope!(Folding);

            {
                backend_scope!(FoldValues);
                fold::folded_values(func, &selection, facts.fold_candidates, |data, out| {
                    let addresses = &selection.addresses;
                    folds(
                        func,
                        &stack_slot_offsets,
                        addresses,
                        data,
                        out,
                        size_optimized,
                        linux,
                    );
                    if inline_copies {
                        out.extend(intrinsic::inline_copy(func, data).map(|(length, _)| length));
                    }
                })
            }
        };
        let mut early_edges = early_copies::Edges::default();
        if dense
            && !func.attrs.optnone
            && !func.attrs.naked
            && !func.sig.returns_twice
            && func.debug_vars.is_empty()
            && !has_opaque_asm
        {
            let is_call = |data: &InstData| is_call(func, data);
            let returns_twice = |data: &InstData| lowering::returns_twice(func, data);
            let input = regalloc::AllocationInput {
                func,
                pools: &pools,
                selection: &selection,
                is_call: &is_call,
                returns_twice: &returns_twice,
            };
            let thread_local = |symbol| {
                (symbols.data_object(func.symbol_name(symbol))).is_some_and(|d| d.thread_local)
            };
            let reserved = loop_registers::place(
                &input,
                &folded_values,
                thread_local,
                reusable_arguments && !linux,
                &mut alloc,
            );
            if size_preset || request.emission.place_blocks {
                early_edges = early_copies::plan(&input, &alloc, &reserved);
            }
        }
        // The folds come first: a value folded into every use has a register
        // that no instruction names, and the frame does not save it. That
        // holds where `lower_constant!` skips the definition. A cover or a
        // tree rule that owns the definition lowers it its own way, and the
        // `i128` lowering builds a constant whether or not anything reads it.
        if !linux {
            let unwritten = |value: Value| {
                folded_values.contains(&value)
                    && func.value_type(value) != Type::I128
                    && matches!(
                        func.value_def(value),
                        ValueDef::Result(inst, _) if selection.owner(inst).is_none()
                            && !selection.matches.contains_key(&inst)
                    )
            };
            plan::pack_saved_registers(
                &mut alloc,
                &pools,
                unwritten,
                &asm_saved,
                &asm_float_saved,
                moves_sp,
            );
        }
        plan::add_saved_registers(&mut alloc, asm_saved, asm_float_saved, moves_sp, !linux);
        let pairs = alloc.callee_saved_used.len().div_ceil(2)
            + alloc.float_callee_saved_used.len().div_ceil(2);
        let total_frame = frame_size.saturating_add(16 * pairs);
        if total_frame > MAX_FRAME_SIZE {
            return Err(err(format!("frame of {total_frame} bytes is too large")));
        }
        let entry_shortcut = (goal == crate::CodegenGoal::Speed
            && pipeline.allocator.uses_bounded_allocation()
            && frame_size != 0
            && !has_opaque_asm
            && module.files.is_empty()
            && func.debug_loc.is_none()
            && func.debug_vars.is_empty())
        .then(|| entry_shortcut::TaggedConversion::analyze(func))
        .flatten();
        let struct_homes = calls.param_areas.iter().any(Option::is_some);
        let frameless = !struct_homes
            && plan::frameless(
                func,
                has_tls_getter || debug_frame || func.debug_loc.is_some(),
                frame_size,
                incoming,
                &alloc,
                goal == crate::CodegenGoal::Size || selection.trees,
                inline_copies,
            );
        let share_returns = !func.attrs.optnone
            && !frameless
            && !has_opaque_asm
            && func.personality.is_none()
            && !func.attrs.naked
            && !func.attrs.interrupt
            && !func.sig.returns_twice
            && func.debug_loc.is_none()
            && func.debug_vars.is_empty()
            && (frame_size != 0
                || !alloc.callee_saved_used.is_empty()
                || !alloc.float_callee_saved_used.is_empty())
            && func
                .blocks()
                .filter(|&b| {
                    func.block_insts(b)
                        .last()
                        .is_some_and(|&i| matches!(func.inst_data(i), InstData::Return { .. }))
                })
                .take(2)
                .count()
                == 2;
        let dispatch_tails = crate::dispatch_tail::plan(
            func,
            module,
            &alloc,
            &selection,
            goal != crate::CodegenGoal::Size && pipeline.allocator.uses_bounded_allocation(),
        );
        let aggregate_pairs = goal == crate::CodegenGoal::Speed
            && selection.trees
            && !func.attrs.optnone
            && !func.attrs.preserve_memory_faults;
        let memory_pairs = pairs_memory(func, size_preset || request.emission.pressure_schedule);
        #[cfg(feature = "experimental-dispatch")]
        let independent_dispatch_tails = dispatch_tail::plan(
            func,
            module,
            &alloc,
            &selection,
            pipeline.selector.experimental_aarch64_dispatch_tails()
                && pipeline.allocator.name() != "fast",
        );
        Ok(Self {
            linux,
            variadic_area: calls.variadic_area,
            dispatch_tails,
            entry_shortcut,
            #[cfg(feature = "experimental-dispatch")]
            independent_dispatch_tails,
            func,
            symbols,
            order: crate::block_layout::order(
                func,
                &alloc.order,
                request.emission.place_blocks
                    && goal == crate::CodegenGoal::Speed
                    && !func.attrs.optnone,
            ),
            alloc,
            current_inst: None,
            allocation_index: None,
            folded_values,
            select_condition: "ne",
            early_edges,
            fused_compares,
            has_opaque_asm,
            asm_plans,
            call_layouts: calls.call_layouts,
            selection,
            replicate_loads,
            shifted_tests,
            constant_shifts,
            paired_memory_second: None,
            lone_stores: Default::default(),
            memory_pairs,
            aggregate_pairs,
            size_optimized,
            bit_branches: false,
            call_setup: None,
            spill_tails: None,
            packed_low_loads,
            packed_minmax,
            extended_adds,
            packed_absolute_values,
            absolute_values,
            widening_adds,
            absolute_differences,
            stack_slot_offsets,
            copy_base: calls.copy_base,
            sret_save: calls.sret_save,
            param_areas: calls.param_areas,
            spill_base: calls.spill_base,
            vector_spills: spills.vector_spills,
            copy_temp: spills.copy_temp,
            base: if moves_sp { "x19" } else { "sp" },
            realign,
            epilogue_from_sp: !linux
                && goal == crate::CodegenGoal::Speed
                && !moves_sp
                && realign.is_none()
                && !has_opaque_asm,
            variadic_offset: 16 + (incoming as usize).next_multiple_of(8),
            frame_size,
            frameless,
            inline_copies,
            extended_arguments: extended_bank,
            share_returns,
            return_epilogue_emitted: false,
            next_block: None,
            emitted: Vec::new(),
            out: if linux && !structured {
                Output::ElfText(Default::default())
            } else {
                Output::new(structured)
            },
            uses_trap: false,
            eh,
            debug: false,
            unwind_tables: crate::UnwindTables::All,
            function_sections: false,
            replaceable_functions: false,
            source_locs: dwarf::SourceLocations::default(),
            copies: Vec::new(),
        })
    }

    fn static_frame_bytes(&self) -> usize {
        if !self.debug && crate::lowering::identity_tail_callee(self.func).is_some() {
            return 0;
        }
        self.planned_frame_bytes()
    }

    fn planned_frame_bytes(&self) -> usize {
        self.frame_size
            + 16 * (self.alloc.callee_saved_used.len().div_ceil(2)
                + self.alloc.float_callee_saved_used.len().div_ceil(2)
                + usize::from(!self.frameless))
    }

    /// Appends the function's assembly to `out`; gives where its lexical
    /// scopes begin and end.
    fn compile(mut self, out: &mut Output, outline: bool) -> CompiledFunction {
        profiling::scope!("instruction-lowering");
        backend_scope!(Lowering);
        let func = self.func;
        let name = &func.name;
        if outline
            && !self.frameless
            && !func.attrs.optnone
            && !func.attrs.hot
            && func.attrs.section.is_none()
            && func.personality.is_none()
            && crate::emission::function_goal(&func.attrs, crate::CodegenGoal::Size)
                == crate::CodegenGoal::Size
        {
            let dense_dispatch = func.num_blocks() >= 64
                && func
                    .layout_insts()
                    .any(|(_, inst)| crate::dispatch_tail::is_large_dense_switch(func, inst));
            if !dense_dispatch {
                self.call_setup = Some(outline_calls::Recorder::new(func));
            } else if self.base == "x19" && !func.attrs.preserve_memory_faults {
                self.spill_tails = Some(spill_tails::Recorder::default());
            }
        }
        function_entry(func, out, self.linux, self.function_sections);
        #[cfg(feature = "backend-profile")]
        let entry_profile =
            crate::backend_profile::scope(crate::backend_profile::Stage::LoweringEntry);
        let start = self.out.begin_function(out);
        self.allocation_comment();

        if self.debug {
            let prefix = self.local_prefix();
            self.source_locs.prologue(&mut self.out, func, prefix);
        }
        self.cfi(Cfi::Start);
        // 155 is an indirect, pc-relative 4-byte pointer (through the GOT,
        // as the personality may be in a dylib), 16 a pc-relative one.
        if let Some(personality) = &func.personality {
            self.cfi(Cfi::Personality(["_", personality.as_str()].concat()));
            self.cfi(Cfi::Lsda(["L", name, "_lsda"].concat()));
        }
        if let Some(callee) = (!self.debug)
            .then(|| crate::lowering::identity_tail_callee(func))
            .flatten()
        {
            // The arguments are already in place: jump with no frame.
            self.cfi(Cfi::DefCfaOffset(0));
            self.branch_to_function(false, callee);
            return self.finish(out, start);
        }
        let saves = self.saved_pairs();
        let pairs = saves.len();
        let total = 16 * pairs + self.frame_size;
        let fixed = self.sp_relative_record(total);
        if self.frameless {
            // The AArch64 CIE starts at CFA = sp. Keep LR and FP untouched;
            // offset zero also has the standard frameless compact encoding.
            self.cfi(Cfi::DefCfaOffset(0));
        } else {
            if !self.debug
                && let Some(shortcut) = self.entry_shortcut.take()
            {
                shortcut.emit(&mut self);
            }
            if fixed {
                // Allocate once. Neither the pair stores nor the frame record
                // need to wait for the new frame pointer.
                self.sub_sp(total + 16);
                for (k, (class, pair)) in saves.iter().enumerate().rev() {
                    let offset = total - 16 * (k + 1);
                    self.saved_pair_access(
                        true,
                        *class,
                        pair,
                        Address::offset("sp", offset as i64),
                    );
                }
                self.mach(
                    "stp",
                    [
                        Reg::x(29).into(),
                        Reg::x(30).into(),
                        Address::offset("sp", total as i64).into(),
                    ],
                );
                self.mach(
                    "add",
                    [Reg::x(29).into(), Reg::SP.into(), Arg::imm(total as i64)],
                );
            } else {
                self.frame_record(true);
                if self.linux {
                    self.cfi(Cfi::DefCfaOffset(16));
                    self.frame_record_cfi();
                }
                self.native(
                    Opcode::ADD_64_addsub_imm,
                    [
                        (FieldId::Rd, 29),
                        (FieldId::Rn, 31),
                        (FieldId::imm12, 0),
                        (FieldId::sh, 0),
                    ],
                    |out| out.write_str("mov\tx29, sp"),
                );
            }
            self.cfi(Cfi::DefCfa {
                register: 29,
                offset: 16,
            });
            if !self.linux {
                // Compact unwind describes the body only.
                self.frame_record_cfi();
            }
        }
        // Save the callee-saved registers in pairs at `x29 - 16 * (k + 1)`.
        // On Linux an odd one out still takes 16 bytes; Darwin frames hold
        // whole pairs, see `saved_pairs`. One `sp` adjustment allocates
        // the save area and the frame, so no store waits on another's
        // writeback. Without a local frame, the lowest pair's pre-indexed
        // store makes that adjustment. A frameless function saves nothing.
        if pairs > 0 && self.frame_size == 0 {
            let (class, pair) = &saves[pairs - 1];
            let address = Address {
                pre: true,
                ..Address::offset("sp", -16 * pairs as i64)
            };
            self.saved_pair_access(true, *class, pair, address);
        } else if !fixed && total > 0 {
            self.sub_sp(total);
        }
        for (k, (class, pair)) in saves.into_iter().enumerate() {
            if !fixed && (k + 1 < pairs || self.frame_size > 0) {
                self.saved_pair_access(true, class, &pair, saved_pair_address(k));
            }
            self.saved_pair_cfi(k, class, &pair);
        }
        if let Some(align) = self.realign {
            // AND can write `sp` but not read it. x16 holds no value on entry.
            // The epilogue restores `sp` from x29, which also drops the padding.
            let plan = native::logical_immediate((align as u64).wrapping_neg(), 64)
                .expect("a power-of-two mask");
            self.native(
                Opcode::ADD_64_addsub_imm,
                [
                    (FieldId::Rd, 16),
                    (FieldId::Rn, 31),
                    (FieldId::imm12, 0),
                    (FieldId::sh, 0),
                ],
                |out| out.write_str("mov\tx16, sp"),
            );
            self.native(
                Opcode::AND_64_log_imm,
                [
                    (FieldId::Rd, 31),
                    (FieldId::Rn, 16),
                    (FieldId::immr, plan.immr),
                    (FieldId::imms, plan.imms),
                    (FieldId::N, plan.n),
                ],
                |out| write!(out, "and\tsp, x16, #0x{:x}", plan.value),
            );
        }
        if self.base != "sp" {
            self.mach("mov", [(self.base).into(), (Reg::SP).into()]);
        }
        if let Some(area) = self.variadic_area {
            // x16 is free here; see below.
            let (base, area) = if area + 56 > MAX_SLOT_OFFSET {
                self.address(Loc::Reg(S0), self.base, area);
                (Reg::x(S0), 0)
            } else {
                (Reg::from(self.base), area)
            };
            for r in 0..8 {
                self.mach(
                    "str",
                    [
                        Reg::x(r).into(),
                        Address::offset(base, area + r as usize * 8).into(),
                    ],
                );
                self.mach(
                    "str",
                    [
                        Reg::q(r).into(),
                        Address::offset(base, area + 64 + r as usize * 16).into(),
                    ],
                );
            }
        }
        // Arguments arrive in x0–x7 and v0–v7. Scalar private leaves
        // may allocate the integer argument bank, so use a parallel copy
        // that also handles cycles; it may still store to spill slots.
        // Stack arguments are in the caller's frame, just above ours. An
        // `sret` address arrives in x8, which is also a scratch register,
        // so nothing may use scratch registers before it is copied: only
        // `load_stack_param` does, and it uses x16.
        if let Some(entry) = func.entry_block() {
            let params = func.block_params(entry).to_vec();
            let kinds = param_kinds(&func.sig.params);
            let (locs, _) = abi::arg_locs_for(&kinds, kinds.len(), self.linux);
            let mut moves = Vec::new();
            let mut addresses = Vec::new();
            let mut stack_params = Vec::new();
            let postpone_stack_params = self.extended_arguments;
            for (i, (param, loc)) in params.into_iter().zip(locs).enumerate() {
                let Some(dst) = self
                    .alloc
                    .param_loc(entry, crate::regalloc::ValuePart::low(param))
                else {
                    continue;
                };
                let abi_param = &func.sig.params[i];
                let hi = self
                    .alloc
                    .param_loc(entry, crate::regalloc::ValuePart::high(param));
                match loc {
                    ArgLoc::Value(Slot::Reg(src)) | ArgLoc::Copy(Slot::Reg(src)) => {
                        moves.push((dst, src));
                        if let Some(hi) = hi {
                            moves.push((hi, Loc::Reg(loc_reg(src) + 1)));
                        }
                    }
                    ArgLoc::Value(Slot::Stack(offset)) | ArgLoc::Copy(Slot::Stack(offset)) => {
                        if let Some(hi) = hi {
                            if postpone_stack_params {
                                stack_params.push((dst, Type::I64, 16 + offset as usize));
                                stack_params.push((hi, Type::I64, 24 + offset as usize));
                            } else {
                                self.load_stack_param(dst, Type::I64, 16 + offset as usize);
                                self.load_stack_param(hi, Type::I64, 24 + offset as usize);
                            }
                        } else {
                            if postpone_stack_params {
                                stack_params.push((dst, abi_param.ty, 16 + offset as usize));
                            } else {
                                self.load_stack_param(dst, abi_param.ty, 16 + offset as usize);
                            }
                        }
                    }
                    ArgLoc::SretMemory => moves.push((dst, Loc::Reg(8))),
                    // The struct's address is where its bytes are now.
                    ArgLoc::InRegs(regs) => {
                        let area = self.param_areas[i].expect("planned");
                        let layout = abi_param.layout().expect("a struct");
                        self.store_struct_regs(&regs, layout, area);
                        addresses.push((dst, self.base, area));
                    }
                    ArgLoc::OnStack(offset) => addresses.push((dst, "x29", 16 + offset as usize)),
                    ArgLoc::SretRegs(_) => {
                        addresses.push((dst, self.base, self.param_areas[i].expect("planned")))
                    }
                }
            }
            self.parallel_copy(&moves);
            for (dst, ty, offset) in stack_params {
                self.load_stack_param(dst, ty, offset);
            }
            for (dst, base, offset) in addresses {
                self.address(dst, base, offset);
            }
        }
        #[cfg(feature = "backend-profile")]
        drop(entry_profile);
        {
            // Includes instruction comments, debug locations and return epilogues.
            // Time the whole traversal rather than taking a clock sample per instruction.
            backend_scope!(LoweringBody);
            // Only reachable blocks, in the order the allocator numbered them.
            let order = std::mem::take(&mut self.order);
            self.emitted = vec![0; func.num_blocks()];
            for (i, &block) in order.iter().enumerate() {
                self.next_block = order.get(i + 1).copied();
                self.emitted[block.index()] = i as u32 + 1;
                self.out.label_name(self.block_name(block));
                let flags_producer = if let Some(sequences) = self.sequence_recorder() {
                    sequences.begin_block(block);
                    func.block_insts(block)
                        .last()
                        .and_then(|branch| self.branch_flags_producer(*branch))
                } else {
                    None
                };
                let mut incoming_flags_live = false;
                for &inst in func.block_insts(block) {
                    let position = self
                        .call_setup
                        .as_ref()
                        .and_then(|setup| setup.sequences.as_ref().map(|_| self.out.position()));
                    if let Output::Text(text) | Output::ElfText(text) = &mut self.out {
                        text.push_str(if self.linux { "\t// " } else { "\t; " });
                        func.write_inst_to(text, inst).unwrap();
                        text.push('\n');
                    }
                    if let Some(start) = position {
                        let end = self.out.position();
                        if let Some(sequences) = self.sequence_recorder() {
                            sequences.begin_instruction(start, end, incoming_flags_live);
                        }
                    }
                    if self.debug {
                        let prefix = self.local_prefix();
                        self.source_locs
                            .instruction(&mut self.out, func, prefix, inst);
                    }
                    self.allocated_inst(inst);
                    incoming_flags_live |= flags_producer == Some(inst);
                }
            }
        }
        self.finish(out, start)
    }

    /// Ends the function that `begin_function` started at `start`.
    fn finish(mut self, out: &mut Output, start: usize) -> CompiledFunction {
        let func = self.func;
        let name = &func.name;
        {
            backend_scope!(LoweringFinish);
            if self.uses_trap {
                let trap = self.trap_label();
                self.out.label(trap);
                self.native(Opcode::BRK_EX_exception, [(FieldId::imm16, 1)], |out| {
                    out.write_str("brk\t#1")
                });
            }
            self.unwind_stubs();
            let local = [self.local_prefix(), name].concat();
            self.out.label([&local, "_end"].concat());
            if self.linux {
                self.out.directive(Directive::Size {
                    name: name.clone(),
                    expression: Expression::difference(format!(".L{name}_end"), name),
                });
            }
            let position = self.out.position();
            {
                backend_scope!(Relaxation);
                self.out.relax(&local, start, self.bit_branches);
            }
            if self.out.position() != position {
                self.call_setup = None;
            } else if position - start < 1 << 20
                && let Some(tails) = self.spill_tails.take()
            {
                // These local branches fit within the function's Mach-O atom.
                // They neither need a linker island nor clobber a scratch.
                let empty = Output::new(self.out.structured());
                self.out = tails.rewrite(std::mem::replace(&mut self.out, empty), name);
            }
            self.cfi(Cfi::End);
            if func.personality.is_some() {
                self.eh.emit(&mut self.out, name);
            }
            let preceding_items = if self.out.structured() {
                out.position()
            } else {
                0
            };
            self.out.end_function(out);
            (
                self.source_locs.scope_marks,
                self.call_setup
                    .map_or_else(Default::default, |setup| setup.finish(preceding_items)),
            )
        }
    }

    /// A comment listing where each value lives, to make the output
    /// readable.
    fn allocation_comment(&mut self) {
        // Write straight into the output text, set aside while the locations
        // are read, rather than building the line in its own string.
        let Output::Text(out) = &mut self.out else {
            return;
        };
        backend_scope!(AllocationAnnotations);
        let mut out = std::mem::take(out);
        out.push_str("\t; regalloc:");
        for value in (0..self.func.num_values()).map(Value::new) {
            if let Some(loc) = self.alloc.loc(value) {
                crate::text::write_decimal(&mut out, " v", value.index() as i128).unwrap();
                out.push('=');
                self.write_loc_name(&mut out, loc);
            }
            if let Some(hi) = self.alloc.hi_loc(value) {
                out.push(':');
                self.write_loc_name(&mut out, hi);
            }
        }
        out.push('\n');
        self.out = Output::Text(out);
    }

    fn selected(&mut self, result: Option<Value>, matched: crate::select::Match) {
        use crate::select::Machine;
        let ty = self.ty(matched.args[0]);
        let a = self.use_reg(matched.args[0], S0);
        if let Machine::RorImmediate { amount } = matched.machine {
            let d = self.def_reg(result);
            self.mach(
                "ror",
                [reg(d, ty).into(), reg(a, ty).into(), Arg::imm(amount)],
            );
            self.def_done(result, d);
            return;
        }
        if let Machine::Ubfx { lsb, width } = matched.machine {
            let d = self.def_reg(result);
            self.native(
                if ty == Type::I64 {
                    Opcode::UBFM_64M_bitfield
                } else {
                    Opcode::UBFM_32M_bitfield
                },
                [
                    (FieldId::Rd, d.into()),
                    (FieldId::Rn, a.into()),
                    (FieldId::immr, lsb.into()),
                    (FieldId::imms, u32::from(lsb) + u32::from(width) - 1),
                ],
                |out| {
                    write!(
                        out,
                        "ubfx\t{}, {}, #{lsb}, #{width}",
                        reg(d, ty),
                        reg(a, ty)
                    )
                },
            );
            self.def_done(result, d);
            return;
        }
        let b = self.use_reg(matched.args[1], S1);
        let d = self.def_reg(result);
        let (ra, rb, rd) = (reg(a, ty), reg(b, ty), reg(d, ty));
        match matched.machine {
            Machine::Bfi { lsb } => {
                // BFI reads its destination. Save the source if allocation
                // gave its dying register to the result.
                let source = if d == b && a != d {
                    self.move_gp(S1, b, ty == Type::I64);
                    S1
                } else {
                    b
                };
                if d != a {
                    self.move_gp(d, a, ty == Type::I64);
                }
                let width = (if ty == Type::I64 { 64 } else { 32 }) - lsb;
                self.native(
                    if ty == Type::I64 {
                        Opcode::BFM_64M_bitfield
                    } else {
                        Opcode::BFM_32M_bitfield
                    },
                    [
                        (FieldId::Rd, d.into()),
                        (FieldId::Rn, source.into()),
                        (FieldId::immr, width.into()),
                        (FieldId::imms, (width - 1).into()),
                    ],
                    |out| write!(out, "bfi\t{}, {}, #{lsb}, #{width}", rd, reg(source, ty)),
                );
            }
            Machine::Bic => self.mach("bic", [rd.into(), ra.into(), rb.into()]),
            Machine::Madd | Machine::Msub => {
                let c = self.use_reg(matched.args[2], S2);
                let rc = reg(c, ty);
                let op = if matches!(matched.machine, Machine::Madd) {
                    "madd"
                } else {
                    "msub"
                };
                self.mach(op, [(rd).into(), (rb).into(), (rc).into(), (ra).into()]);
            }
            machine => {
                let (op, shift) = match machine {
                    Machine::ShiftAdd => ("add", "lsl"),
                    Machine::ShiftRightAdd => ("add", "lsr"),
                    Machine::ShiftSub => ("sub", "lsl"),
                    Machine::ShiftAnd => ("and", "lsl"),
                    Machine::ShiftOr => ("orr", "lsl"),
                    Machine::ShiftXor => ("eor", "lsl"),
                    Machine::RotateXor => ("eor", "ror"),
                    _ => unreachable!(),
                };
                self.mach(
                    op,
                    [
                        (rd).into(),
                        (ra).into(),
                        (rb).into(),
                        Arg::shift(shift, matched.shift),
                    ],
                );
            }
        }
        self.def_done(result, d);
    }

    #[inline]
    fn allocated_inst(&mut self, inst: Inst) {
        self.current_inst = Some(inst);
        self.allocation_index = self.alloc.edits.instruction_index(inst);
        self.with_instruction_moves(|this| this.inst(inst));
    }

    /// Lowers an instruction that selection or a backend cover claimed;
    /// gives whether there was one.
    fn cover(&mut self, inst: Inst, result: Option<Value>) -> bool {
        use crate::cover::Cover;
        if self.selection.covered(inst) {
            return true;
        }
        match self.selection.owner(inst) {
            Some(Cover::Aarch64ExtendedAdd) => {
                let p = self.extended_adds[&inst];
                let a = self.use_reg(p.base, S0);
                let b = self.use_reg(p.index, S1);
                let d = self.def_reg(result);
                let b = if p.extend == "lsl" {
                    Reg::x(b)
                } else {
                    Reg::w(b)
                };
                self.mach(
                    if p.subtract { "sub" } else { "add" },
                    [
                        Reg::x(d).into(),
                        Reg::x(a).into(),
                        b.into(),
                        Arg::shift(p.extend, p.shift),
                    ],
                );
                self.def_done(result, d);
            }
            Some(Cover::Aarch64Abs) => {
                let value = self.absolute_values[&inst];
                let ty = self.ty(value);
                let source = self.use_reg(value, S0);
                let d = self.def_reg(result);
                self.mach("cmp", [reg(source, ty).into(), Arg::imm(0)]);
                self.native(
                    if ty == Type::I64 {
                        Opcode::CSNEG_64_condsel
                    } else {
                        Opcode::CSNEG_32_condsel
                    },
                    [
                        (FieldId::Rd, d.into()),
                        (FieldId::Rn, source.into()),
                        (FieldId::Rm, source.into()),
                        (FieldId::cond, 10),
                    ],
                    |out| {
                        write!(
                            out,
                            "csneg\t{}, {}, {}, ge",
                            reg(d, ty),
                            reg(source, ty),
                            reg(source, ty)
                        )
                    },
                );
                self.def_done(result, d);
            }
            Some(Cover::Aarch64AbsDiff) => {
                let difference = self.absolute_differences[&inst];
                self.vector_absolute_difference(difference, result);
            }
            Some(Cover::PackedAbs) => {
                let value = self.packed_absolute_values[&inst];
                self.vector_absolute(value, result);
            }
            Some(Cover::Aarch64PackedMinmax) => {
                let minmax = self.packed_minmax[&inst];
                self.vector_minmax(minmax, result);
            }
            Some(Cover::Aarch64PackedLowLoad) => {
                let addr = self.packed_low_loads[&inst];
                let at = self.mem(addr, S0, Type::F64);
                let d = self.def_freg(result);
                self.mach("ldr", [Reg::d(d).into(), at.into()]);
                self.def_done(result, d);
            }
            Some(Cover::Aarch64ExtendedLoad) => {
                let (addr, ty, signed) = self.selection.extended_loads[&inst];
                let at = self.mem(addr, S0, ty);
                let d = self.def_reg(result);
                let op = match (signed, ty) {
                    (true, Type::I8) => "ldrsb",
                    (true, Type::I16) => "ldrsh",
                    (true, _) => "ldrsw",
                    (false, Type::I8) => "ldrb",
                    (false, Type::I16) => "ldrh",
                    (false, _) => "ldr",
                };
                // Writing a W register clears the upper 32 bits.
                let to = if signed {
                    self.ty(self.func.first_result(inst))
                } else {
                    Type::I32
                };
                self.mach(op, [reg(d, to).into(), at.into()]);
                self.def_done(result, d);
            }
            Some(Cover::Aarch64ReplicateLoad) => {
                let addr = self.replicate_loads[&inst];
                self.vector_replicate_load(addr, result);
            }
            Some(Cover::Aarch64AddCarry) => {
                let args = self.selection.operands(self.func, inst);
                let a = self.use_reg(args[0], S0);
                let b = self.use_reg(args[1], S1);
                self.mach(
                    "adds",
                    [Reg::XZR.into(), Reg::x(a).into(), Reg::x(b).into()],
                );
                let c = self.use_reg(args[2], S0);
                let d = self.def_reg(result);
                self.mach("adc", [Reg::x(d).into(), Reg::x(c).into(), Reg::XZR.into()]);
                self.def_done(result, d);
            }
            Some(Cover::Aarch64VectorMla) => {
                let args = self.selection.operands(self.func, inst);
                self.vector_mla(args.try_into().unwrap(), result);
            }
            Some(Cover::Aarch64WideningAdd) => {
                let add = self.widening_adds[&inst];
                self.vector_widening_add(add, result);
            }
            Some(
                Cover::Aarch64Bfi
                | Cover::Aarch64Ubfx
                | Cover::Aarch64MultiplyShift
                | Cover::Aarch64RotateImmediate,
            ) => {
                let matched = self.selection.matches[&inst].clone();
                self.selected(result, matched);
            }
            Some(Cover::Aarch64CompareChain) => {
                let cc = self.compare(inst);
                let d = self.def_reg(result);
                self.mach("cset", [Reg::w(d).into(), cc.into()]);
                self.def_done(result, d);
            }
            // The root's own lowering reads these covers' plans. Address
            // covers own the covered `ptradd`, which never reaches here.
            Some(
                Cover::OffsetAddress
                | Cover::BoundedSwitch
                | Cover::IndexedAddress
                | Cover::ZeroTest
                | Cover::CompareBranch
                | Cover::Aarch64SelectCompare
                | Cover::Aarch64MaskTest
                | Cover::Aarch64VectorImmediate,
            ) => return false,
            Some(
                cover @ (Cover::X86DivisionRemainder
                | Cover::X86ScaledShiftCount
                | Cover::X86LeaMul3
                | Cover::X86MemoryIncrement
                | Cover::X86BinaryMemory
                | Cover::X86FloatLiteral
                | Cover::X86WideExtend
                | Cover::X86WideExtract
                | Cover::X86CompareMemory
                | Cover::X86MaskTest
                | Cover::X86SelectCompare
                | Cover::X86PackedPositive
                | Cover::X86PackedSign
                | Cover::X86PackedAndNot
                | Cover::X86PackedLowLoad
                | Cover::X86PackedWideLoad
                | Cover::X86ExtendedLoad),
            ) => unreachable!("x86 cover {} on AArch64", cover.name()),
            // Generated tree rules and custom selectors.
            None => {
                let Some(matched) = self.selection.matches.get(&inst).cloned() else {
                    return false;
                };
                self.selected(result, matched);
            }
        }
        true
    }

    /// Lowers one instruction: through a cover that claimed it, the i128
    /// lowering, or its instruction family.
    fn inst(&mut self, inst: Inst) {
        if self.paired_memory_second == Some(inst) {
            self.paired_memory_second = None;
            return;
        }
        let func = self.func;
        let result = func.inst_results(inst).first().copied();
        let data = func.inst_data(inst);
        if self.cover(inst, result) || self.lower_i128(inst, data, result) {
            return;
        }
        crate::lowering::dispatch_instruction!(self, inst, result, *data, {
            InstData::Neon { .. } => self.vector_inst(inst, result),
            InstData::VaArg { .. } | InstData::AggregateVaArg { .. } => self.memory_inst(inst, result),
            InstData::Invoke { .. } | InstData::LandingPad { .. } | InstData::EhTypeid { .. } =>
                self.control_inst(inst, result),
            InstData::Intrinsic { .. } => self.intrinsic(inst, result),
            InstData::X86RflagsRegion { .. } => unreachable!("rejected x86 FLAGS region"),
            InstData::InlineAsm { ref args, .. } => {
                let plan = self.asm_plans.remove(&inst).expect("asm was planned");
                if plan.passthrough {
                    if let Some(dst) = self.defined(func.first_result(inst)) {
                        self.emit_move(dst, self.loc(args[0]));
                    }
                    self.out.inline_assembly(&plan.text);
                    return;
                }
                for (r, i) in plan.initializers {
                    self.emit_move(asm_loc(r), self.loc(args[i]));
                }
                self.out.inline_assembly(&plan.text);
                for (k, r) in plan.outputs {
                    if let Some(dst) = self.defined(func.inst_results(inst)[k]) {
                        self.emit_move(dst, asm_loc(r));
                    }
                }
            },
        });
    }

    /// Moves call arguments into x0–x8, v0–v7 and the bottom of the frame,
    /// for parameters `params` (any further arguments are variadic). Values
    /// live across the call are in callee-saved registers or spill slots
    /// (the allocator sees to that), so nothing needs saving here.
    ///
    /// Stack arguments and struct copies come first, then the register
    /// moves, then the registers filled from memory: struct bytes, struct
    /// addresses and x8. None of them overwrites another's source, since
    /// arguments are never allocated to x0–x8, v0–v7 or the bottom of the
    /// frame.
    ///
    /// Narrow arguments marked `sext`/`uext` are extended to 32 bits in
    /// their register, as Apple's ABI has the caller do. On the stack they
    /// take their own size, so there is nothing to extend.
    ///
    /// Returns the registers and layout of an `sret` result that comes back
    /// in registers, for [`Self::call_result`] to store.
    fn move_args<'s>(
        &mut self,
        args: &[Value],
        params: &'s [AbiParam],
    ) -> Option<RegisterSret<'s>> {
        let func = self.func;
        let kind = |i: usize, arg: Value| arg_kind(func, params, i, arg);
        let layout = self
            .current_inst
            .and_then(|inst| self.call_layouts.remove(&inst))
            .unwrap_or_else(|| {
                abi::CallLayout::new(&arg_kinds(func, params, args), params.len(), self.linux)
            });
        let mut moves = std::mem::take(&mut self.copies);
        let mut extend = Vec::new();
        // Registers filled after the moves.
        enum Late<'l> {
            Address(Loc, usize),
            Sret(Value),
            Struct(Vec<Loc>, &'l Layout, Value),
        }
        let mut late = Vec::new();
        let mut sret = None;
        let copy_offsets = layout.copy_offsets;
        for (i, (&arg, loc)) in args.iter().zip(layout.locations).enumerate() {
            let layout = match kind(i, arg) {
                ArgKind::ByVal(layout) | ArgKind::Sret(layout) => Some(layout),
                ArgKind::Value(_) => None,
            };
            match loc {
                ArgLoc::Value(Slot::Reg(dst)) => {
                    moves.push((dst, self.loc(arg)));
                    if self.ty(arg) == Type::I128 {
                        moves.push((Loc::Reg(loc_reg(dst) + 1), self.hi(arg)));
                    }
                    // Only an extension needs a register's argument again.
                    if let (Some(param), Loc::Reg(r)) = (params.get(i), dst)
                        && param.ext != ArgExt::None
                        && (param.ext != ArgExt::Uext || !self.zero_extended_narrow(arg))
                    {
                        extend.push((r, param.ty, param.ext));
                    }
                }
                ArgLoc::Value(Slot::Stack(offset)) => {
                    self.store_stack_arg(arg, self.ty(arg), offset)
                }
                ArgLoc::OnStack(offset) => {
                    let src = self.use_reg(arg, S0);
                    let size = layout.expect("a struct").size();
                    self.copy_bytes("sp", offset as usize, src, size);
                }
                ArgLoc::Copy(slot) => {
                    let size = layout.expect("a struct").size();
                    let at = self.copy_base + copy_offsets[i].expect("copy placement") as usize;
                    let src = self.use_reg(arg, S0);
                    self.copy_bytes(self.base, at, src, size);
                    match slot {
                        Slot::Reg(dst) => late.push(Late::Address(dst, at)),
                        Slot::Stack(offset) => {
                            self.address(Loc::Reg(S0), self.base, at);
                            let address = self.stack_arg_address(Reg::SP, offset as usize, 8, S1);
                            self.mach("str", [(Reg::x(S0)).into(), address.into()]);
                        }
                    }
                }
                ArgLoc::InRegs(regs) => {
                    late.push(Late::Struct(regs, layout.expect("a struct"), arg))
                }
                ArgLoc::SretMemory => late.push(Late::Sret(arg)),
                ArgLoc::SretRegs(regs) => {
                    let stack_offset = self.fixed_sret_stack_offset(arg);
                    if stack_offset.is_none() {
                        let p = self.use_reg(arg, S0);
                        let save = self.sret_save.expect("planned");
                        let address = self.stack_arg_address(Reg::from(self.base), save, 8, S1);
                        self.mach("str", [(Reg::x(p)).into(), address.into()]);
                    }
                    sret = Some(RegisterSret {
                        regs,
                        layout: layout.expect("a struct"),
                        stack_offset,
                    });
                }
            }
        }
        self.parallel_copy(&moves);
        moves.clear();
        self.copies = moves;
        for (r, ty, ext) in extend {
            self.extend_in_place(r, ty, ext);
        }
        for step in late {
            match step {
                Late::Address(dst, at) => self.address(dst, self.base, at),
                Late::Sret(arg) => {
                    let p = self.use_reg(arg, S0);
                    self.mach("mov", [(Reg::x(8)).into(), (Reg::x(p)).into()]);
                }
                Late::Struct(regs, layout, arg) => {
                    let p = self.use_reg(arg, S0);
                    self.load_struct_exact(&regs, layout, p);
                }
            }
        }
        sret
    }

    /// Extends the narrow value in `w<r>` to 32 bits, if `ext` asks.
    fn extend_in_place(&mut self, r: u8, ty: Type, ext: ArgExt) {
        let signed = match ext {
            ArgExt::None => return,
            ArgExt::Sext => true,
            ArgExt::Uext => false,
        };
        let extended = self.extend(r, r, ty, signed);
        debug_assert_eq!(extended, r);
    }

    /// Uses a scaled immediate when it fits, otherwise forms the address in
    /// the caller-selected scratch register. The scratch must not hold data
    /// or an argument whose parallel move is still pending.
    fn stack_arg_address(
        &mut self,
        base: Reg,
        offset: usize,
        width: usize,
        scratch: u8,
    ) -> Address {
        if offset.is_multiple_of(width) && offset / width <= 4095 {
            return Address::offset(base, offset);
        }
        self.materialize(scratch, offset as u64, true);
        self.mach(
            "add",
            [Reg::x(scratch).into(), base.into(), Reg::x(scratch).into()],
        );
        Address::base(Reg::x(scratch))
    }

    fn word_pair(&mut self, op: &str, [lo, hi]: [u8; 2], address: Address) {
        self.mach(op, [Reg::x(lo).into(), Reg::x(hi).into(), address.into()]);
    }

    fn word_pair_address(base: Reg, offset: usize) -> Option<Address> {
        (offset.is_multiple_of(8) && offset / 8 < 64).then(|| Address::offset(base, offset))
    }

    /// Stores `arg` at `[sp, #offset]` with its own width.
    fn store_stack_arg(&mut self, arg: Value, ty: Type, offset: u32) {
        if ty == Type::I128 {
            let lo = self.use_reg(arg, S1);
            let address = self.stack_arg_address(Reg::SP, offset as usize, 8, S0);
            self.mach("str", [(Reg::x(lo)).into(), address.into()]);
            let hi = self.use_reg_hi(arg, S1);
            let address = self.stack_arg_address(Reg::SP, offset as usize + 8, 8, S0);
            self.mach("str", [(Reg::x(hi)).into(), address.into()]);
        } else if ty.is_float() || ty.is_vector() {
            let r = self.use_freg(arg, FS1);
            let address = self.stack_arg_address(
                Reg::SP,
                offset as usize,
                ty.bytes().unwrap_or(8) as usize,
                S0,
            );
            self.mach("str", [(freg(r, ty)).into(), address.into()]);
        } else {
            let r = self.use_reg(arg, S1);
            let op = match ty {
                Type::I8 => "strb",
                Type::I16 => "strh",
                _ => "str",
            };
            let address = self.stack_arg_address(
                Reg::SP,
                offset as usize,
                ty.bytes().unwrap_or(8) as usize,
                S0,
            );
            self.mach(op, [(reg(r, ty)).into(), address.into()]);
        }
    }

    /// Loads a stack parameter at `[x29, #offset]` into `dst`.
    fn load_stack_param(&mut self, dst: Loc, ty: Type, offset: usize) {
        let (r, scratch) = match dst {
            Loc::Reg(r) | Loc::FReg(r) => (r, None),
            Loc::Stack(s) => (
                if ty.is_float() || ty.is_vector() {
                    FS0
                } else {
                    S0
                },
                Some(s),
            ),
            Loc::Remat(_) => unreachable!("a parameter cannot define a recipe"),
        };
        let op = match ty {
            Type::I8 => "ldrb",
            Type::I16 => "ldrh",
            _ => "ldr",
        };
        let rd = if ty.is_float() || ty.is_vector() {
            freg(r, ty)
        } else {
            reg(r, ty)
        };
        // x8 may still hold an incoming sret pointer; x17 is never allocated.
        let address =
            self.stack_arg_address(Reg::x(29), offset, ty.bytes().unwrap_or(8) as usize, S1);
        self.mach(op, [(rd).into(), address.into()]);
        if let Some(s) = scratch {
            if ty.is_vector() {
                self.vector_spill(true, r, s, ty.bytes().unwrap());
                return;
            }
            let class = if ty.is_float() { 'd' } else { 'x' };
            let address = self.spill_address(s);
            self.mach("str", [Reg::scalar(class, r).into(), address.into()]);
        }
    }

    /// Lowers `data` if it takes or makes an `i128`, and returns whether it
    /// did. Operands are first copied into x0–x7 (which hold nothing
    /// outside calls) in order, an `i128` as a pair with its low half
    /// first; the result is built in x4:x5 (or wherever the lowering says)
    /// and moved out last, so every operand is read before the result is
    /// written.
    fn lower_i128(&mut self, inst: Inst, data: &InstData, result: Option<Value>) -> bool {
        let wide = |this: &Self, v: Value| this.ty(v) == Type::I128;
        let wide_result = result.is_some_and(|r| self.func.value_type(r) == Type::I128);
        match *data {
            InstData::Iconst {
                ty: Type::I128,
                imm,
            } => {
                self.materialize(4, imm as u64, true);
                self.materialize(5, (imm >> 63) as u64, true);
                self.pair_out(result, 4, 5);
            }
            InstData::Binary { op, args } if wide_result => {
                let count = lowering::wide_shift_count(self.func, data);
                self.operands(&args[..if count.is_some() { 1 } else { 2 }]);
                let (lo, hi) = match count {
                    Some((_, count)) => self.shift_i128_literal(op, count),
                    None => self.binary_i128(inst, op, args),
                };
                self.pair_out(result, lo, hi);
            }
            InstData::Unary { op, arg } if wide_result => {
                self.operands(&[arg]);
                self.unary_i128(op);
                self.pair_out(result, 4, 5);
            }
            InstData::Icmp { cond, args } if wide(self, args[0]) => {
                self.operands(&args);
                let (cond, swap) = lowering::wide_compare(cond);
                match cond {
                    IntCC::Eq | IntCC::Ne => {
                        self.mach("cmp", [(Reg::x(0)).into(), (Reg::x(2)).into()]);
                        self.mach(
                            "ccmp",
                            [
                                (Reg::x(1)).into(),
                                (Reg::x(3)).into(),
                                Arg::imm(0),
                                Arg::from("eq"),
                            ],
                        );
                    }
                    // a > b is b < a, and a <= b is b >= a: compare
                    // swapped. The borrow of the low halves feeds the high.
                    _ => {
                        let (x, y) = if swap { (2, 0) } else { (0, 2) };
                        self.mach("cmp", [(Reg::x(x)).into(), (Reg::x(y)).into()]);
                        self.mach(
                            "sbcs",
                            [
                                (Reg::XZR).into(),
                                (Reg::x(x + 1)).into(),
                                (Reg::x(y + 1)).into(),
                            ],
                        );
                    }
                }
                if result.is_some_and(|r| self.fused_compares.contains(&r)) {
                    return true;
                }
                let d = self.def_reg(result);
                let code = cond_code(cond);
                self.mach("cset", [(Reg::w(d)).into(), (code).into()]);
                self.def_done(result, d);
            }
            InstData::Select { args } if wide(self, args[1]) => {
                // x0:x1 and x2:x3 are the arms, x4 (or x4:x5) the condition.
                self.operands(&[args[1], args[2], args[0]]);
                if wide(self, args[0]) {
                    self.mach(
                        "orr",
                        [(Reg::x(6)).into(), (Reg::x(4)).into(), (Reg::x(5)).into()],
                    );
                    self.mach("cmp", [(Reg::x(6)).into(), Arg::imm(0)]);
                } else {
                    self.test_nonzero(4, self.ty(args[0]));
                }
                self.mach(
                    "csel",
                    [
                        (Reg::x(6)).into(),
                        (Reg::x(0)).into(),
                        (Reg::x(2)).into(),
                        Arg::from("ne"),
                    ],
                );
                self.mach(
                    "csel",
                    [
                        (Reg::x(7)).into(),
                        (Reg::x(1)).into(),
                        (Reg::x(3)).into(),
                        Arg::from("ne"),
                    ],
                );
                self.pair_out(result, 6, 7);
            }
            InstData::Convert {
                op: op @ (ConvertOp::Sext | ConvertOp::Uext),
                ty: Type::I128,
                arg,
            } => {
                self.operands(&[arg]);
                let signed = op == ConvertOp::Sext;
                match (self.ty(arg), signed) {
                    (Type::I64, _) => self.mach("mov", [(Reg::x(4)).into(), (Reg::x(0)).into()]),
                    (Type::I32, true) => {
                        self.mach("sxtw", [(Reg::x(4)).into(), (Reg::w(0)).into()])
                    }
                    (Type::I32, false) => {
                        self.mach("mov", [(Reg::w(4)).into(), (Reg::w(0)).into()])
                    }
                    (Type::I16, true) => {
                        self.mach("sxth", [(Reg::x(4)).into(), (Reg::w(0)).into()])
                    }
                    (Type::I16, false) => {
                        self.mach("uxth", [(Reg::w(4)).into(), (Reg::w(0)).into()])
                    }
                    (_, true) => self.mach("sxtb", [(Reg::x(4)).into(), (Reg::w(0)).into()]),
                    (_, false) => self.mach("uxtb", [(Reg::w(4)).into(), (Reg::w(0)).into()]),
                }
                if signed {
                    self.mach(
                        "asr",
                        [(Reg::x(5)).into(), (Reg::x(4)).into(), Arg::imm(63)],
                    );
                } else {
                    self.mach("mov", [(Reg::x(5)).into(), Arg::imm(0)]);
                }
                self.pair_out(result, 4, 5);
            }
            InstData::Load {
                ty: Type::I128,
                addr,
                ..
            } => {
                let a = self.use_reg(addr, S0);
                self.word_pair("ldp", [4, 5], Address::base(Reg::x(a)));
                self.pair_out(result, 4, 5);
            }
            InstData::Store { value, addr, .. } if wide(self, value) => {
                self.operands(&[value, addr]);
                self.word_pair("stp", [0, 1], Address::base(Reg::x(2)));
            }
            // Multiplication is rejected in `new`. The carry or borrow of
            // the low halves feeds the high; the flags then describe the
            // whole 128 bits.
            InstData::Overflow { op, args } if wide(self, args[0]) => {
                self.operands(&args);
                let (lo, hi, code) = match op {
                    OverflowOp::Uadd => ("adds", "adcs", "hs"),
                    OverflowOp::Sadd => ("adds", "adcs", "vs"),
                    OverflowOp::Usub => ("subs", "sbcs", "lo"),
                    OverflowOp::Ssub => ("subs", "sbcs", "vs"),
                    OverflowOp::Umul | OverflowOp::Smul => unreachable!("rejected"),
                };
                self.mach(
                    lo,
                    [(Reg::x(4)).into(), (Reg::x(0)).into(), (Reg::x(2)).into()],
                );
                self.mach(
                    hi,
                    [(Reg::x(5)).into(), (Reg::x(1)).into(), (Reg::x(3)).into()],
                );
                self.mach("cset", [(Reg::w(6)).into(), (code).into()]);
                self.pair_out(result, 4, 5);
                let flag = self.func.inst_results(inst)[1];
                if let Some(loc) = self.defined(flag) {
                    self.emit_move(loc, Loc::Reg(6));
                }
            }
            _ if self.linux && crate::lowering::wide_atomic(self.func, data) => {
                self.linux_atomic_i128(inst, data, result)
            }
            // LSE2, which every Apple CPU has, makes an aligned 16-byte
            // `ldp` or `stp` single-copy atomic. CASP does the rest.
            InstData::AtomicLoad {
                ty: Type::I128,
                ordering,
                addr,
            } if !self.linux => {
                let a = self.use_reg(addr, S0);
                if ordering == Ordering::SeqCst {
                    // A plain `ldp` may pass an earlier seq_cst store, an
                    // `stlr`; an `ldar` may not, and the `ldp` may not pass
                    // the `ldar`.
                    self.atomic(
                        "ldar",
                        "",
                        Type::I64,
                        [Reg::x(6).into(), Address::base(Reg::x(a)).into()],
                    );
                }
                self.word_pair("ldp", [4, 5], Address::base(Reg::x(a)));
                if ordering != Ordering::Relaxed {
                    self.mach("dmb", [Arg::Barrier(9)]);
                }
                self.pair_out(result, 4, 5);
            }
            InstData::AtomicStore {
                ordering,
                value,
                addr,
            } if wide(self, value) && !self.linux => {
                self.operands(&[value, addr]);
                if ordering != Ordering::Relaxed {
                    self.mach("dmb", [Arg::Barrier(11)]);
                }
                self.word_pair("stp", [0, 1], Address::base(Reg::x(2)));
                if ordering == Ordering::SeqCst {
                    self.mach("dmb", [Arg::Barrier(11)]);
                }
            }
            // x0:x1 the expected value, then the old one; x2:x3 the new
            // value; x4 the address; x5:x6 the expected value again.
            InstData::AtomicCas {
                success,
                failure,
                args,
                ..
            } if wide(self, args[1]) && !self.linux => {
                self.operands(&[args[1], args[2], args[0], args[1]]);
                self.casp(Ordering::merge(success, failure));
                let flag = self.func.inst_results(inst)[1];
                let fused = self.fused_compares.contains(&flag);
                let flag = self.defined(flag);
                if flag.is_some() || fused {
                    self.compare_pair(0, 5);
                }
                if flag.is_some() {
                    self.mach("cset", [Reg::w(7).into(), "eq".into()]);
                }
                self.pair_out(result, 0, 1);
                if let Some(loc) = flag {
                    self.emit_move(loc, Loc::Reg(7));
                }
            }
            InstData::AtomicRmw { op, ordering, args } if wide(self, args[1]) && !self.linux => {
                self.rmw_i128(inst, op, ordering, args);
                self.pair_out(result, 0, 1);
            }
            _ => return false,
        }
        true
    }

    /// `casp` of the pair x0:x1 with x2:x3 at [x4], with `ordering`'s
    /// suffix.
    fn casp(&mut self, ordering: Ordering) {
        let suffix = ordering_suffix(ordering);
        let opcode =
            keel_asm_ir::aarch64::atomic_opcode("casp", suffix, "", 64).expect("CASP ordering");
        self.native(
            opcode,
            [(FieldId::Rs, 0), (FieldId::Rt, 2), (FieldId::Rn, 4)],
            |out| write!(out, "casp{suffix}\tx0, x1, x2, x3, [x4]"),
        );
    }

    /// Sets eq when the pair at `x<a>` equals the pair at `x<b>`.
    pub(super) fn compare_pair(&mut self, a: u8, b: u8) {
        self.mach("cmp", [Reg::x(a).into(), Reg::x(b).into()]);
        self.mach(
            "ccmp",
            [
                Reg::x(a + 1).into(),
                Reg::x(b + 1).into(),
                Arg::imm(0),
                Arg::from("eq"),
            ],
        );
    }

    /// An i128 read-modify-write as a CASP loop: x4 the address, x6:x7 the
    /// operand, x0:x1 the guess and then the old value, x2:x3 the new
    /// value. A plain `ldp` gives the first guess; `casp` checks it.
    fn rmw_i128(&mut self, inst: Inst, op: RmwOp, ordering: Ordering, args: [Value; 2]) {
        let moves = [
            (Loc::Reg(4), self.loc(args[0])),
            (Loc::Reg(6), self.loc(args[1])),
            (Loc::Reg(7), self.hi(args[1])),
        ];
        self.parallel_copy(&moves);
        let x = |r: u8| -> Arg { Reg::x(r).into() };
        self.word_pair("ldp", [0, 1], Address::base(Reg::x(4)));
        // `casp` never writes x2:x3, so an exchange sets them once.
        if op == RmwOp::Xchg {
            self.move_gp(2, 6, true);
            self.move_gp(3, 7, true);
        }
        let retry = self.inst_label(inst, "retry");
        self.out.label(retry.clone());
        self.move_gp(S0, 0, true);
        self.move_gp(S1, 1, true);
        let pair = |this: &mut Self, lo: &str, hi: &str| {
            this.mach(lo, [x(2), x(0), x(6)]);
            this.mach(hi, [x(3), x(1), x(7)]);
        };
        match op {
            RmwOp::Add => pair(self, "adds", "adc"),
            RmwOp::Sub => pair(self, "subs", "sbc"),
            RmwOp::And => pair(self, "and", "and"),
            RmwOp::Or => pair(self, "orr", "orr"),
            RmwOp::Xor => pair(self, "eor", "eor"),
            RmwOp::Xchg => {}
            RmwOp::Umin | RmwOp::Umax | RmwOp::Smin | RmwOp::Smax => {
                // Keep the old value when the condition holds for old
                // compared with the operand.
                let keep = match op {
                    RmwOp::Umin => "lo",
                    RmwOp::Umax => "hs",
                    RmwOp::Smin => "lt",
                    _ => "ge",
                };
                self.mach("cmp", [x(0), x(6)]);
                self.mach("sbcs", [Reg::XZR.into(), x(1), x(7)]);
                self.mach("csel", [x(2), x(0), x(6), keep.into()]);
                self.mach("csel", [x(3), x(1), x(7), keep.into()]);
            }
        }
        self.casp(ordering);
        self.compare_pair(0, S0);
        self.out.symbolic(Symbolic::Conditional {
            condition: 1,
            target: retry,
        });
    }

    /// Copies `values` into x0, x1, ... in order, an `i128` taking two.
    fn operands(&mut self, values: &[Value]) {
        let mut moves = Vec::new();
        let mut next = 0;
        for &v in values {
            moves.push((Loc::Reg(next), self.loc(v)));
            next += 1;
            if self.ty(v) == Type::I128 {
                moves.push((Loc::Reg(next), self.hi(v)));
                next += 1;
            }
        }
        self.parallel_copy(&moves);
    }

    /// Moves an `i128` result from `x<lo>`:`x<hi>` to its locations.
    fn pair_out(&mut self, result: Option<Value>, lo: u8, hi: u8) {
        let Some(value) = result else { return };
        if let Some(loc) = self.defined(value) {
            self.emit_move(loc, Loc::Reg(lo));
        }
        if let Some(loc) = self.defined_hi(value) {
            self.emit_move(loc, Loc::Reg(hi));
        }
    }

    /// `x0:x1 op x2:x3` (or `x0:x1 op x2` for a shift amount), returning
    /// the registers of the result.
    fn binary_i128(&mut self, inst: Inst, op: BinaryOp, args: [Value; 2]) -> (u8, u8) {
        let pair = |this: &mut Self, lo: &str, hi: &str| {
            this.mach(lo, [Reg::x(4).into(), Reg::x(0).into(), Reg::x(2).into()]);
            this.mach(hi, [Reg::x(5).into(), Reg::x(1).into(), Reg::x(3).into()]);
        };
        match op {
            BinaryOp::Iadd => pair(self, "adds", "adc"),
            BinaryOp::Isub => pair(self, "subs", "sbc"),
            BinaryOp::And => pair(self, "and", "and"),
            BinaryOp::Or => pair(self, "orr", "orr"),
            BinaryOp::Xor => pair(self, "eor", "eor"),
            // (a1:a0)(b1:b0) mod 2^128 = a0 b0 + 2^64 (a0 b1 + a1 b0)
            BinaryOp::Imul => {
                self.mach(
                    "mul",
                    [(Reg::x(4)).into(), (Reg::x(0)).into(), (Reg::x(2)).into()],
                );
                self.mach(
                    "umulh",
                    [(Reg::x(5)).into(), (Reg::x(0)).into(), (Reg::x(2)).into()],
                );
                // The cross product of a zero high half adds nothing.
                for (high, arg, low) in [(3, args[1], 0), (1, args[0], 2)] {
                    if !lowering::zero_high_half(self.func, arg) {
                        self.mach("madd", [5, low, high, 5].map(|r| Reg::x(r).into()));
                    }
                }
            }
            BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr => {
                self.mach(
                    "and",
                    [(Reg::x(2)).into(), (Reg::x(2)).into(), Arg::imm(127)],
                );
                self.shift_i128(op, 2, (4, 5), [3, 6, 7]);
            }
            // rotl(x, n) = (x << n) | (x >> (-n mod 128)), and the mirror.
            BinaryOp::Rotl | BinaryOp::Rotr => {
                self.mach(
                    "and",
                    [(Reg::x(2)).into(), (Reg::x(2)).into(), Arg::imm(127)],
                );
                self.mach("neg", [(Reg::x(3)).into(), (Reg::x(2)).into()]);
                self.mach(
                    "and",
                    [(Reg::x(3)).into(), (Reg::x(3)).into(), Arg::imm(127)],
                );
                let (first, second) = match op {
                    BinaryOp::Rotl => (BinaryOp::Shl, BinaryOp::Ushr),
                    _ => (BinaryOp::Ushr, BinaryOp::Shl),
                };
                self.shift_i128(first, 2, (4, 5), [6, 7, 8]);
                self.shift_i128(second, 3, (6, 7), [8, 16, 17]);
                self.mach(
                    "orr",
                    [(Reg::x(4)).into(), (Reg::x(4)).into(), (Reg::x(6)).into()],
                );
                self.mach(
                    "orr",
                    [(Reg::x(5)).into(), (Reg::x(5)).into(), (Reg::x(7)).into()],
                );
            }
            // compiler-rt takes and returns the pairs in x0:x1 and x2:x3,
            // where they already are. Traps first, as for narrower types.
            BinaryOp::Udiv | BinaryOp::Sdiv | BinaryOp::Urem | BinaryOp::Srem => {
                let trap = self.trap_label();
                self.mach(
                    "orr",
                    [(Reg::x(S0)).into(), (Reg::x(2)).into(), (Reg::x(3)).into()],
                );
                self.compare_branch(Reg::x(S0), false, Name::Text(&trap));
                if op == BinaryOp::Sdiv {
                    // MIN / -1: the divisor's halves are both all ones and
                    // the dividend is 2^127.
                    let ok = self.inst_label(inst, "divok");
                    self.mach(
                        "and",
                        [(Reg::x(S0)).into(), (Reg::x(2)).into(), (Reg::x(3)).into()],
                    );
                    self.mach("cmn", [(Reg::x(S0)).into(), Arg::imm(1)]);
                    self.conditional("ne", Name::Text(&ok));
                    self.compare_branch(Reg::x(0), true, Name::Text(&ok));
                    self.materialize(S0, 1 << 63, true);
                    self.mach("cmp", [(Reg::x(1)).into(), (Reg::x(S0)).into()]);
                    self.conditional("eq", Name::Text(&trap));
                    self.out.label(ok.clone());
                }
                self.out
                    .branch(true, self.symbol(lowering::wide_division_symbol(op)));
                return (0, 1);
            }
            _ => unreachable!("{op} on i128 is rejected or not an integer operation"),
        }
        (4, 5)
    }

    /// A 128-bit shift of x0:x1 by a literal below 128, and its result.
    fn shift_i128_literal(&mut self, op: BinaryOp, count: u8) -> (u8, u8) {
        let left = op == BinaryOp::Shl;
        let shift = match op {
            BinaryOp::Shl => "lsl",
            BinaryOp::Ushr => "lsr",
            _ => "asr",
        };
        // `joined` takes bits from both input halves, `other` from one.
        let (joined, other) = if left { (5, 4) } else { (4, 5) };
        let source = |result: u8| Reg::x(result - 4);
        let part = Arg::imm(i64::from(count % 64));
        if count >= 64 {
            self.mach(shift, [Reg::x(joined).into(), source(other).into(), part]);
            if op == BinaryOp::Sshr {
                let sign = [Reg::x(other).into(), source(other).into(), Arg::imm(63)];
                self.mach("asr", sign);
            } else {
                self.mach("mov", [Reg::x(other).into(), Arg::imm(0)]);
            }
        } else if count == 0 {
            return (0, 1);
        } else {
            // `extr` takes 64 bits of x1:x0 from the given position.
            let from = if left { 64 - count } else { count };
            let from = Arg::imm(i64::from(from));
            let halves = [
                Reg::x(joined).into(),
                Reg::x(1).into(),
                Reg::x(0).into(),
                from,
            ];
            self.mach("extr", halves);
            self.mach(shift, [Reg::x(other).into(), source(other).into(), part]);
        }
        (4, 5)
    }

    /// A 128-bit shift of x0:x1 by `x<n>` (already in 0..128) into
    /// `out`, using three temporaries; x0, x1 and `x<n>` are left alone.
    /// The halves shift by `n mod 64`; when `n >= 64` the result comes from
    /// the other half. The bits crossing between halves are `x >> (64 - n)`,
    /// computed as `(x >> 1) >> (63 - n)` so that `n = 0` gives 0.
    fn shift_i128(&mut self, op: BinaryOp, n: u8, (ol, oh): (u8, u8), [a, b, c]: [u8; 3]) {
        let left = op == BinaryOp::Shl;
        let (carry, other, joined, remaining, shift, reverse) = if left {
            (0, 1, oh, ol, "lsl", "lsr")
        } else {
            (1, 0, ol, oh, "lsr", "lsl")
        };
        let [carry, other, joined, remaining, count, mixed, bits] =
            [carry, other, joined, remaining, n, a, c].map(Reg::x);
        self.mach(shift, [mixed, other, count].map(Arg::from));
        self.mach("mvn", [Reg::w(b), Reg::w(n)].map(Arg::from));
        self.mach(reverse, [bits.into(), carry.into(), Arg::imm(1)]);
        self.mach(reverse, [bits, bits, Reg::x(b)].map(Arg::from));
        self.mach("orr", [mixed, mixed, bits].map(Arg::from));
        let signed = op == BinaryOp::Sshr;
        self.mach(
            if signed { "asr" } else { shift },
            [bits, carry, count].map(Arg::from),
        );
        let fill = if left {
            Reg::XZR
        } else {
            let fill = Reg::x(b);
            if signed {
                self.mach("asr", [fill.into(), carry.into(), Arg::imm(63)]);
            } else {
                self.mach("mov", [fill.into(), Arg::imm(0)]);
            }
            fill
        };
        self.mach("tst", [count.into(), Arg::imm(64)]);
        self.mach(
            "csel",
            [joined.into(), bits.into(), mixed.into(), "ne".into()],
        );
        self.mach(
            "csel",
            [remaining.into(), fill.into(), bits.into(), "ne".into()],
        );
    }

    /// `op x0:x1` into x4:x5.
    fn unary_i128(&mut self, op: UnaryOp) {
        match op {
            UnaryOp::Ineg => {
                self.mach("negs", [(Reg::x(4)).into(), (Reg::x(0)).into()]);
                self.mach("ngc", [(Reg::x(5)).into(), (Reg::x(1)).into()]);
            }
            UnaryOp::Bnot => {
                self.mach("mvn", [(Reg::x(4)).into(), (Reg::x(0)).into()]);
                self.mach("mvn", [(Reg::x(5)).into(), (Reg::x(1)).into()]);
            }
            // Count from the nearer half, or add 64 and count from the farther half.
            UnaryOp::Clz | UnaryOp::Ctz => {
                let trailing = op == UnaryOp::Ctz;
                let halves = if trailing { [0, 1] } else { [1, 0] };
                let [near, far] = halves.map(Reg::x);
                self.mach("cmp", [near.into(), Arg::imm(0)]);
                for (dst, src) in [(Reg::x(4), near), (Reg::x(5), far)] {
                    let src = if trailing {
                        self.mach("rbit", [dst, src].map(Arg::from));
                        dst
                    } else {
                        src
                    };
                    self.mach("clz", [dst, src].map(Arg::from));
                }
                self.mach("add", [Reg::x(5).into(), Reg::x(5).into(), Arg::imm(64)]);
                self.mach(
                    "csel",
                    [
                        Reg::x(4).into(),
                        Reg::x(4).into(),
                        Reg::x(5).into(),
                        "ne".into(),
                    ],
                );
                self.mach("mov", [Reg::x(5).into(), Arg::imm(0)]);
            }
            UnaryOp::Popcnt => {
                self.mach("fmov", [(Reg::d(0)).into(), (Reg::x(0)).into()]);
                self.mach("fmov", [(Reg::d(1)).into(), (Reg::x(1)).into()]);
                self.mach("cnt", [(Reg::v8b(0)).into(), (Reg::v8b(0)).into()]);
                self.mach("cnt", [(Reg::v8b(1)).into(), (Reg::v8b(1)).into()]);
                self.mach("addv", [(Reg::b(0)).into(), (Reg::v8b(0)).into()]);
                self.mach("addv", [(Reg::b(1)).into(), (Reg::v8b(1)).into()]);
                self.mach("fmov", [(Reg::w(4)).into(), (Reg::s(0)).into()]);
                self.mach("fmov", [(Reg::w(5)).into(), (Reg::s(1)).into()]);
                self.mach(
                    "add",
                    [(Reg::x(4)).into(), (Reg::x(4)).into(), (Reg::x(5)).into()],
                );
                self.mach("mov", [(Reg::x(5)).into(), Arg::imm(0)]);
            }
            UnaryOp::Bswap => {
                self.mach("rev", [(Reg::x(4)).into(), (Reg::x(1)).into()]);
                self.mach("rev", [(Reg::x(5)).into(), (Reg::x(0)).into()]);
            }
            _ => unreachable!("{op} is not an integer operation"),
        }
    }

    fn fixed_sret_stack_offset(&self, arg: Value) -> Option<usize> {
        if self.has_opaque_asm {
            return None;
        }
        let value = self.func.resolve(arg);
        let ValueDef::Result(inst, 0) = self.func.value_def(value) else {
            return None;
        };
        let InstData::StackAddr { slot } = *self.func.inst_data(inst) else {
            return None;
        };
        (self.func.first_result(inst) == value).then(|| self.stack_slot_offsets[slot.index()])
    }

    /// Moves a call's result, if it has one, from x0 or v0 to its place,
    /// and stores a struct result that came back in registers to its
    /// `sret` address.
    fn call_result(&mut self, result: Option<Value>, sret: Option<RegisterSret<'_>>) {
        if let Some(value) = result
            && let Some(loc) = self.defined(value)
        {
            self.emit_move(loc, return_loc(self.func.value_type(value)));
            if let Some(hi) = self.defined_hi(value) {
                self.emit_move(hi, Loc::Reg(1));
            }
        }
        if let Some(RegisterSret {
            regs,
            layout,
            stack_offset,
        }) = sret
        {
            let pair = match regs.as_slice() {
                [Loc::Reg(lo), Loc::Reg(hi)] if self.memory_pairs && layout.size() == 16 => {
                    Some((*lo, *hi))
                }
                _ => None,
            };
            if let Some((lo, hi)) = pair
                && let Some(offset) = stack_offset
                && let Some(address) = Self::word_pair_address(Reg::from(self.base), offset)
            {
                self.word_pair("stp", [lo, hi], address);
                return;
            }
            if let Some(offset) = stack_offset {
                self.address(Loc::Reg(S0), self.base, offset);
            } else {
                let save = self.sret_save.expect("planned");
                let address = self.stack_arg_address(Reg::from(self.base), save, 8, S0);
                self.mach("ldr", [(Reg::x(S0)).into(), address.into()]);
            }
            if let Some((lo, hi)) = pair {
                self.word_pair("stp", [lo, hi], Address::base(Reg::x(S0)));
                return;
            }
            match abi::classify(layout) {
                StructClass::Hfa { ty, .. } => {
                    let width = u64::from(ty.bytes().expect("homogeneous member"));
                    for (i, &r) in regs.iter().enumerate() {
                        let offset = i as u64 * width;
                        self.mach(
                            "str",
                            [
                                (freg(loc_reg(r), ty)).into(),
                                Address::offset(Reg::x(S0), offset).into(),
                            ],
                        );
                    }
                }
                _ => {
                    for (k, &r) in regs.iter().enumerate() {
                        let offset = 8 * k as u64;
                        let n = (layout.size() - offset).min(8);
                        self.store_chunk(loc_reg(r), S0, offset, n);
                    }
                }
            }
        }
    }

    /// Stores struct registers `regs` (as passed or returned) into the
    /// frame at `area`, which is rounded up to 8 bytes, so whole registers
    /// fit.
    fn store_struct_regs(&mut self, regs: &[Loc], layout: &Layout, area: usize) {
        let base = Reg::from(self.base);
        if self.memory_pairs
            && let [Loc::Reg(lo), Loc::Reg(hi)] = regs
            && let Some(address) = Self::word_pair_address(base, area)
        {
            self.word_pair("stp", [*lo, *hi], address);
            return;
        }
        match abi::classify(layout) {
            StructClass::Hfa { ty, .. } => {
                let width = ty.bytes().expect("a float") as usize;
                for (i, &r) in regs.iter().enumerate() {
                    let fr = freg(loc_reg(r), ty);
                    let address = self.stack_arg_address(base, area + i * width, width, S0);
                    self.mach("str", [(fr).into(), address.into()]);
                }
            }
            _ => {
                for (k, &r) in regs.iter().enumerate() {
                    let r = loc_reg(r);
                    let address = self.stack_arg_address(base, area + 8 * k, 8, S0);
                    self.mach("str", [(Reg::x(r)).into(), address.into()]);
                }
            }
        }
    }

    /// Loads the registers a struct of `layout` is returned in from the
    /// frame at `area`.
    fn load_struct_regs(&mut self, layout: &Layout, area: usize) {
        let base = Reg::from(self.base);
        match abi::classify(layout) {
            StructClass::Hfa { ty, count } => {
                let width = ty.bytes().expect("a float") as usize;
                for i in 0..count as usize {
                    let fr = freg(i as u8, ty);
                    let address = self.stack_arg_address(base, area + i * width, width, S0);
                    self.mach("ldr", [(fr).into(), address.into()]);
                }
            }
            StructClass::Gprs { count } => {
                if self.memory_pairs
                    && count == 2
                    && let Some(address) = Self::word_pair_address(base, area)
                {
                    self.word_pair("ldp", [0, 1], address);
                    return;
                }
                for k in 0..count as usize {
                    let address = self.stack_arg_address(base, area + 8 * k, 8, S0);
                    self.mach("ldr", [(Reg::x(k)).into(), address.into()]);
                }
            }
            StructClass::Indirect => unreachable!("returned through memory"),
        }
    }

    /// Loads a struct at `[x<p>]` into argument registers `regs`, reading
    /// exactly its bytes (reading past its end could fault).
    fn load_struct_exact(&mut self, regs: &[Loc], layout: &Layout, p: u8) {
        if self.memory_pairs
            && layout.size() == 16
            && let [Loc::Reg(lo), Loc::Reg(hi)] = regs
        {
            self.word_pair("ldp", [*lo, *hi], Address::base(Reg::x(p)));
            return;
        }
        match abi::classify(layout) {
            StructClass::Hfa { ty, .. } => {
                let width = u64::from(ty.bytes().expect("homogeneous member"));
                for (i, &r) in regs.iter().enumerate() {
                    let offset = i as u64 * width;
                    self.mach(
                        "ldr",
                        [
                            (freg(loc_reg(r), ty)).into(),
                            Address::offset(Reg::x(p), offset).into(),
                        ],
                    );
                }
            }
            _ => {
                for (k, &r) in regs.iter().enumerate() {
                    let offset = 8 * k as u64;
                    let n = (layout.size() - offset).min(8);
                    self.load_chunk(loc_reg(r), p, offset, n);
                }
            }
        }
    }

    /// Loads `n` (1 to 8) bytes at `[x<p>, #offset]` into `x<r>`, zero
    /// above them, piece by piece through x17. `r` and `p` are not x17.
    fn load_chunk(&mut self, r: u8, p: u8, offset: u64, n: u64) {
        for (i, (at, size)) in pieces(n).enumerate() {
            let (op, _) = piece_ops(size);
            let target = if i == 0 { r } else { S1 };
            let wide = if size == 8 { 'x' } else { 'w' };
            self.mach(
                op,
                [
                    (Reg::scalar(wide, target)).into(),
                    Address::offset(Reg::x(p), offset + at).into(),
                ],
            );
            if i > 0 {
                self.mach(
                    "orr",
                    [
                        (Reg::x(r)).into(),
                        (Reg::x(r)).into(),
                        (Reg::x(S1)).into(),
                        Arg::shift("lsl", 8 * at),
                    ],
                );
            }
        }
    }

    /// Stores the low `n` (1 to 8) bytes of `x<r>` at `[x<p>, #offset]`.
    fn store_chunk(&mut self, r: u8, p: u8, offset: u64, n: u64) {
        for (at, size) in pieces(n) {
            let (_, op) = piece_ops(size);
            let wide = if size == 8 { 'x' } else { 'w' };
            let src = if at == 0 {
                r
            } else {
                self.mach(
                    "lsr",
                    [(Reg::x(S1)).into(), (Reg::x(r)).into(), Arg::imm(8 * at)],
                );
                S1
            };
            self.mach(
                op,
                [
                    (Reg::scalar(wide, src)).into(),
                    Address::offset(Reg::x(p), offset + at).into(),
                ],
            );
        }
    }

    /// Copies `size` bytes from `[x<src>]` to `[<base>, #to]` through the
    /// scratch registers. A large struct takes a loop of 32-byte steps.
    fn copy_bytes(&mut self, base: &str, mut to: usize, mut src: u8, mut size: u64) {
        let mut dst = Reg::from(base);
        let inline_limit = lowering::inline_copy_limit(self.size_optimized);
        let mut copied = 0;
        if !matches!(src, S1 | S2)
            && ((self.aggregate_pairs && size <= inline_limit) || (self.memory_pairs && size == 16))
        {
            while copied + 16 <= size {
                let offset = copied as usize;
                let Some(address) = Self::word_pair_address(dst, to + offset) else {
                    break;
                };
                self.word_pair("ldp", [S1, S2], Address::offset(Reg::x(src), offset));
                self.word_pair("stp", [S1, S2], address);
                copied += 16;
            }
        }
        if size > inline_limit {
            let label = self.copy_label(to);
            self.address(Loc::Reg(S2), base, to);
            if src != S0 {
                self.move_gp(S0, src, true);
            }
            self.materialize(S1, size & !31, true);
            self.out.label(label.clone());
            for (op, address) in [("ldp", S0), ("stp", S2)] {
                self.mach(
                    op,
                    [
                        Reg::q(FS0).into(),
                        Reg::q(FS1).into(),
                        Address::base(Reg::x(address)).into(),
                        Arg::imm(32),
                    ],
                );
            }
            self.mach("sub", [Reg::x(S1).into(), Reg::x(S1).into(), Arg::imm(32)]);
            self.compare_branch(Reg::x(S1), true, Name::Text(&label));
            (dst, to, src, size) = (Reg::x(S2), 0, S0, size & 31);
        }
        for (at, n) in pieces(size - copied) {
            let at = (copied + at) as usize;
            let (load, store) = piece_ops(n);
            let wide = if n == 8 { 'x' } else { 'w' };
            let address = self.stack_arg_address(Reg::x(src), at, n as usize, S2);
            self.mach(load, [Reg::scalar(wide, S1).into(), address.into()]);
            let address = self.stack_arg_address(dst, to + at, n as usize, S2);
            self.mach(store, [(Reg::scalar(wide, S1)).into(), address.into()]);
        }
    }

    /// Puts the address `base + offset` in `dst`.
    fn address(&mut self, dst: Loc, base: &str, offset: usize) {
        let r = match dst {
            Loc::Reg(r) => r,
            Loc::Remat(_) => unreachable!("an address destination cannot be a recipe"),
            _ => S0,
        };
        // `add` takes a 12-bit immediate, optionally shifted by 12.
        self.mach(
            "add",
            [
                (Reg::x(r)).into(),
                Reg::from(base).into(),
                Arg::imm(offset & 0xfff),
            ],
        );
        let mut high = offset >> 12;
        while high != 0 {
            let chunk = high.min(4095);
            high -= chunk;
            self.mach(
                "add",
                [
                    (Reg::x(r)).into(),
                    (Reg::x(r)).into(),
                    Arg::imm(chunk),
                    Arg::shift("lsl", 12),
                ],
            );
        }
        if let Loc::Stack(s) = dst {
            let address = self.spill_address(s);
            self.mach("str", [Reg::x(r).into(), address.into()]);
        }
    }

    /// Lowers a conversion to, from or between floats.
    fn float_convert(
        &mut self,
        _inst: Inst,
        op: ConvertOp,
        to: Type,
        arg: Value,
        result: Option<Value>,
    ) {
        let from = self.ty(arg);
        if matches!(op, ConvertOp::Fpext | ConvertOp::Fptrunc)
            && (from.is_vector() || from.bytes() == Some(2) || to.bytes() == Some(2))
        {
            use FieldId::{Q, Rd, Rn, size};
            use keel_ir::{NeonIntrinsic as N, VectorType as V};
            match (from, to) {
                (Type::Vector(V::F16x4), _) => self.neon_convert(N::Fcvthl, to, &[arg], result),
                (_, Type::Vector(V::F16x4)) => self.neon_convert(N::Fcvthn, to, &[arg], result),
                (_, Type::Vector(V::BF16x4)) => self.neon_ml(N::Bfcvtn, &[arg], result),
                (Type::BF16 | Type::Vector(V::BF16x4), _) => {
                    let n = self.use_freg(arg, FS0);
                    let d = self.def_freg(result);
                    self.native(
                        Opcode::SHLL_asimdmisc_S,
                        [(Q, 0), (size, 1), (Rd, d.into()), (Rn, n.into())],
                        |out| write!(out, "shll\tv{d}.4s, v{n}.4h, #16"),
                    );
                    self.def_done(result, d);
                }
                _ => {
                    let n = self.use_freg(arg, FS0);
                    let d = self.def_freg(result);
                    let (code, name, dc, nc) = match to {
                        Type::BF16 => (Opcode::BFCVT_BS_floatdp1, "bfcvt", "h", "s"),
                        Type::F16 => (Opcode::FCVT_HS_floatdp1, "fcvt", "h", "s"),
                        _ => (Opcode::FCVT_SH_floatdp1, "fcvt", "s", "h"),
                    };
                    self.native(code, [(Rd, d.into()), (Rn, n.into())], |out| {
                        write!(out, "{name}\t{dc}{d}, {nc}{n}")
                    });
                    self.def_done(result, d);
                }
            }
            return;
        }
        if to.is_float() {
            let d = self.def_freg(result);
            let fd = if to.bytes() == Some(2) {
                Reg::s(d)
            } else {
                freg(d, to)
            };
            if from.is_float() {
                // fpext, fptrunc
                let a = self.use_freg(arg, FS0);
                self.mach("fcvt", [(fd).into(), (freg(a, from)).into()]);
            } else {
                let a = self.use_reg(arg, S0);
                match op {
                    ConvertOp::Bitcast => self.mach("fmov", [(fd).into(), (reg(a, from)).into()]),
                    _ => {
                        let signed = op == ConvertOp::Sitofp;
                        let x = reg(self.extend(S0, a, from, signed), from);
                        let mnemonic = if signed { "scvtf" } else { "ucvtf" };
                        self.mach(mnemonic, [(fd).into(), (x).into()]);
                    }
                }
            }
            self.def_done(result, d);
        } else {
            // fptosi, fptoui, bitcast to an integer
            let d = self.def_reg(result);
            let a = self.use_freg(arg, FS0);
            let mnemonic = match op {
                ConvertOp::Fptosi => "fcvtzs",
                ConvertOp::Fptoui => "fcvtzu",
                _ => "fmov",
            };
            let src = if from.bytes() == Some(2) {
                Reg::s(a)
            } else {
                freg(a, from)
            };
            self.mach(mnemonic, [(reg(d, to)).into(), src.into()]);
            self.def_done(result, d);
        }
    }

    /// Lowers `*_overflow` on up to 64 bits: the result into x16, the flag
    /// into x8, both moved out at the end. `i8` and `i16` compute in 32
    /// bits from extended operands, which cannot overflow there, and check
    /// that the result fits.
    fn overflow(&mut self, inst: Inst, op: OverflowOp, args: [Value; 2]) {
        let results = self.func.inst_results(inst);
        let fused = self.selection.omitted_defs.contains(&results[1]);
        let destination = if fused {
            self.def_reg(Some(results[0]))
        } else {
            S0
        };
        let ty = self.ty(args[0]);
        let signed = matches!(op, OverflowOp::Sadd | OverflowOp::Ssub | OverflowOp::Smul);
        let a = self.use_reg(args[0], S0);
        let a = self.extend(S0, a, ty, signed);
        let b = self.use_reg(args[1], S1);
        let b = self.extend(S1, b, ty, signed);
        match narrow_bits(ty) {
            Some(bits) => {
                let mnemonic = match op {
                    OverflowOp::Uadd | OverflowOp::Sadd => "add",
                    OverflowOp::Usub | OverflowOp::Ssub => "sub",
                    OverflowOp::Umul | OverflowOp::Smul => "mul",
                };
                self.mach(
                    mnemonic,
                    [(Reg::w(S0)).into(), (Reg::w(a)).into(), (Reg::w(b)).into()],
                );
                if signed {
                    let ext = if bits == 8 { "sxtb" } else { "sxth" };
                    self.mach(
                        "cmp",
                        [(Reg::w(S0)).into(), (Reg::w(S0)).into(), (ext).into()],
                    );
                } else {
                    let high = !((1u32 << bits) - 1);
                    self.mach("tst", [(Reg::w(S0)).into(), Arg::imm(high)]);
                }
                self.mach("cset", [(Reg::w(S2)).into(), Arg::from("ne")]);
            }
            None => {
                let (ra, rb, rd) = (reg(a, ty), reg(b, ty), reg(destination, ty));
                match (op, ty) {
                    (OverflowOp::Uadd | OverflowOp::Sadd, _) => {
                        self.mach("adds", [(rd).into(), (ra).into(), (rb).into()])
                    }
                    (OverflowOp::Usub | OverflowOp::Ssub, _) => {
                        self.mach("subs", [(rd).into(), (ra).into(), (rb).into()])
                    }
                    // The full product's high half must be zero, or the
                    // sign extension of the low half.
                    (OverflowOp::Umul, Type::I64) => {
                        self.mach(
                            "umulh",
                            [(Reg::x(S2)).into(), (Reg::x(a)).into(), (Reg::x(b)).into()],
                        );
                        self.mach(
                            "mul",
                            [(Reg::x(S0)).into(), (Reg::x(a)).into(), (Reg::x(b)).into()],
                        );
                        self.mach("cmp", [(Reg::x(S2)).into(), Arg::imm(0)]);
                    }
                    (OverflowOp::Smul, Type::I64) => {
                        self.mach(
                            "smulh",
                            [(Reg::x(S2)).into(), (Reg::x(a)).into(), (Reg::x(b)).into()],
                        );
                        self.mach(
                            "mul",
                            [(Reg::x(S0)).into(), (Reg::x(a)).into(), (Reg::x(b)).into()],
                        );
                        self.mach(
                            "cmp",
                            [
                                (Reg::x(S2)).into(),
                                (Reg::x(S0)).into(),
                                Arg::shift("asr", 63),
                            ],
                        );
                    }
                    (OverflowOp::Umul, _) => {
                        self.mach(
                            "umull",
                            [(Reg::x(S0)).into(), (Reg::w(a)).into(), (Reg::w(b)).into()],
                        );
                        self.mach(
                            "cmp",
                            [
                                (Reg::XZR).into(),
                                (Reg::x(S0)).into(),
                                Arg::shift("lsr", 32),
                            ],
                        );
                    }
                    (OverflowOp::Smul, _) => {
                        self.mach(
                            "smull",
                            [(Reg::x(S0)).into(), (Reg::w(a)).into(), (Reg::w(b)).into()],
                        );
                        self.mach(
                            "cmp",
                            [(Reg::x(S0)).into(), (Reg::w(S0)).into(), Arg::from("sxtw")],
                        );
                    }
                }
                let code = match op {
                    OverflowOp::Uadd => "hs",
                    OverflowOp::Usub => "lo",
                    OverflowOp::Sadd | OverflowOp::Ssub => "vs",
                    OverflowOp::Umul | OverflowOp::Smul => "ne",
                };
                if !fused {
                    self.mach("cset", [(Reg::w(S2)).into(), (code).into()]);
                }
            }
        }
        let results = self.func.inst_results(inst);
        let (value, flag) = (results[0], results[1]);
        if let Some(loc) = self.defined(value) {
            self.emit_move(loc, Loc::Reg(destination));
        }
        if let Some(loc) = self.defined(flag) {
            self.emit_move(loc, Loc::Reg(S2));
        }
    }

    /// Pushes or pops the frame record.
    fn frame_record(&mut self, save: bool) {
        let (x29, x30) = (Arg::from(Reg::x(29)), Arg::from(Reg::x(30)));
        if save {
            let address = Address {
                pre: true,
                ..Address::offset("sp", -16)
            };
            self.out.machine("stp", &[x29, x30, address.into()]);
        } else {
            let address = Address::base("sp").into();
            self.out.machine("ldp", &[x29, x30, address, Arg::imm(16)]);
        }
    }

    /// Stores or loads one callee-saved pair, or a single register.
    fn saved_pair_access(&mut self, save: bool, class: char, regs: &[u8], address: Address) {
        let op = match (save, regs.len()) {
            (true, 2) => "stp",
            (true, _) => "str",
            (false, 2) => "ldp",
            (false, _) => "ldr",
        };
        let mut args: Vec<Arg> = regs.iter().map(|&r| Reg::scalar(class, r).into()).collect();
        args.push(address.into());
        self.out.machine(op, &args);
    }

    /// Use one adjustment for the record, saves and local frame when all
    /// three are present and the record fits a pair's signed displacement.
    /// With saves alone the lowest store already adjusts sp for free.
    fn sp_relative_record(&self, total: usize) -> bool {
        self.epilogue_from_sp
            && self.frame_size != 0
            && total > self.frame_size
            && total <= MAX_PAIR_OFFSET
    }

    /// Restores the callee-saved registers, `sp` and the frame pointer.
    fn epilogue(&mut self) {
        if self.frameless {
            return;
        }
        let saves = self.saved_pairs();
        let total = 16 * saves.len() + self.frame_size;
        let from_sp = self.epilogue_from_sp && (1..1 << 12).contains(&total);
        // Load each pair from its fixed offset, so no load waits on
        // another's writeback. The loads read above `sp`, where a signal
        // frame cannot overwrite them; `sp` then moves up to the frame
        // record in one step.
        for (k, (class, pair)) in saves.iter().enumerate().rev() {
            let above_sp = total - 16 * (k + 1);
            let address = if from_sp && above_sp <= MAX_PAIR_OFFSET {
                Address::offset("sp", above_sp as i64)
            } else {
                saved_pair_address(k)
            };
            self.saved_pair_access(false, *class, pair, address);
            if self.linux {
                for &register in pair {
                    self.cfi(Cfi::Restore(dwarf_register(*class, register)));
                }
            }
        }
        if self.sp_relative_record(total) {
            self.mach(
                "ldp",
                [
                    Reg::x(29).into(),
                    Reg::x(30).into(),
                    Address::offset("sp", total as i64).into(),
                ],
            );
            self.mach(
                "add",
                [
                    Reg::SP.into(),
                    Reg::SP.into(),
                    Arg::imm((total + 16) as i64),
                ],
            );
            return;
        }
        // With no saves and no frame, `sp` still points at the frame record.
        // Only a dynamic allocation moves it, and that saves x19.
        if from_sp {
            let total = Arg::imm(total as i64);
            self.mach("add", [Reg::SP.into(), Reg::SP.into(), total]);
        } else if !saves.is_empty() || self.frame_size > 0 || self.has_opaque_asm {
            self.native(
                Opcode::ADD_64_addsub_imm,
                [
                    (FieldId::Rd, 31),
                    (FieldId::Rn, 29),
                    (FieldId::imm12, 0),
                    (FieldId::sh, 0),
                ],
                |out| out.write_str("mov\tsp, x29"),
            );
        }
        self.frame_record(false);
        if self.linux {
            self.cfi(Cfi::DefCfa {
                register: 31,
                offset: 0,
            });
            self.cfi(Cfi::Restore(29));
            self.cfi(Cfi::Restore(30));
        }
    }

    /// The callee-saved registers in the order the prologue pushes them.
    /// The first register of a pair gets the lower address.
    ///
    /// Darwin's compact unwind encodings fix the layout: x19/x20 to x27/x28
    /// and then d8/d9 to d14/d15 directly below the frame record, each pair
    /// whole and with its lower-numbered register at the higher address.
    /// `plan::add_saved_registers` completes the pairs, so the sorted lists
    /// split into them.
    fn saved_pairs(&self) -> Vec<(char, Vec<u8>)> {
        let pairs = |class, registers: &[u8]| {
            let pairs = registers.chunks(2).map(|pair| {
                let mut pair = pair.to_vec();
                if !self.linux {
                    pair.reverse();
                }
                (class, pair)
            });
            pairs.collect::<Vec<_>>()
        };
        let mut saves = pairs('x', &self.alloc.callee_saved_used);
        saves.extend(pairs('d', &self.alloc.float_callee_saved_used));
        saves
    }

    /// Where the frame keeps pair `k`: at `x29 - 16 * (k + 1)`, which is 16
    /// bytes further from the CFA. On Darwin the rules run from the higher
    /// address down, the only order from which the system assembler derives
    /// a compact encoding.
    fn saved_pair_cfi(&mut self, k: usize, class: char, pair: &[u8]) {
        let mut rules: Vec<_> = (pair.iter().enumerate())
            .map(|(i, &register)| Cfi::Offset {
                register: dwarf_register(class, register),
                offset: -((32 + 16 * k - 8 * i) as i64),
            })
            .collect();
        if !self.linux {
            rules.reverse();
        }
        for rule in rules {
            self.cfi(rule);
        }
    }

    /// Unwind rows for the code after an epilogue, which still has the frame.
    fn resume_frame(&mut self) {
        if self.linux && !self.frameless && (self.next_block.is_some() || self.uses_trap) {
            self.cfi(Cfi::DefCfa {
                register: 29,
                offset: 16,
            });
            self.frame_record_cfi();
            for (k, (class, pair)) in self.saved_pairs().into_iter().enumerate() {
                self.saved_pair_cfi(k, class, &pair);
            }
        }
    }

    /// Where the frame record keeps x29 and x30.
    fn frame_record_cfi(&mut self) {
        self.cfi(Cfi::Offset {
            register: 30,
            offset: -8,
        });
        self.cfi(Cfi::Offset {
            register: 29,
            offset: -16,
        });
    }

    /// Computes `args[0] op args[1]` into `d`.
    fn binary(&mut self, _inst: Inst, op: BinaryOp, args: [Value; 2], d: u8) {
        let ty = self.ty(args[0]);
        let data = InstData::Binary { op, args };
        if let Some(plan) = addsub_immediate(self.func, &data, self.size_optimized) {
            let a = self.use_reg(plan.input, S0);
            let mnemonic = if plan.subtract { "sub" } else { "add" };
            if plan.shift == 0 {
                self.mach(
                    mnemonic,
                    [reg(d, ty).into(), reg(a, ty).into(), Arg::imm(plan.imm12)],
                );
            } else {
                self.mach(
                    mnemonic,
                    [
                        reg(d, ty).into(),
                        reg(a, ty).into(),
                        Arg::imm(plan.imm12),
                        Arg::shift("lsl", plan.shift),
                    ],
                );
            }
            return;
        }
        if matches!(op, BinaryOp::And | BinaryOp::Or | BinaryOp::Xor)
            && let Some((folded, k)) = folded_imm(self.func, &data, self.size_optimized)
        {
            let is64 = ty == Type::I64;
            // Use the very same width normalization and checked encoding as
            // eligibility. Only one operand occurrence is folded, even for k op k.
            if let Some(plan) = native::logical_immediate(k as u64, if is64 { 64 } else { 32 }) {
                let input = if self.func.resolve(args[1]) == folded {
                    args[0]
                } else {
                    args[1]
                };
                let a = self.use_reg(input, S0);
                let (mnemonic, opcode) = match (op, is64) {
                    (BinaryOp::And, false) => ("and", Opcode::AND_32_log_imm),
                    (BinaryOp::And, true) => ("and", Opcode::AND_64_log_imm),
                    (BinaryOp::Or, false) => ("orr", Opcode::ORR_32_log_imm),
                    (BinaryOp::Or, true) => ("orr", Opcode::ORR_64_log_imm),
                    (BinaryOp::Xor, false) => ("eor", Opcode::EOR_32_log_imm),
                    (BinaryOp::Xor, true) => ("eor", Opcode::EOR_64_log_imm),
                    _ => unreachable!(),
                };
                let text = |out: &mut crate::text::Text| {
                    write!(
                        out,
                        "{mnemonic}\t{}, {}, #0x{:x}",
                        reg(d, ty),
                        reg(a, ty),
                        plan.value
                    )
                };
                if is64 {
                    self.native(
                        opcode,
                        [
                            (FieldId::Rd, d.into()),
                            (FieldId::Rn, a.into()),
                            (FieldId::immr, plan.immr),
                            (FieldId::imms, plan.imms),
                            (FieldId::N, plan.n),
                        ],
                        text,
                    );
                } else {
                    self.native(
                        opcode,
                        [
                            (FieldId::Rd, d.into()),
                            (FieldId::Rn, a.into()),
                            (FieldId::immr, plan.immr),
                            (FieldId::imms, plan.imms),
                        ],
                        text,
                    );
                }
                return;
            }
        }
        let a = self.use_reg(args[0], S0);
        if let Some((_, k)) = folded_imm(self.func, &data, self.size_optimized) {
            let rd = reg(d, ty);
            let mnemonic = match op {
                BinaryOp::Iadd | BinaryOp::Ptradd => "add",
                BinaryOp::Isub => "sub",
                BinaryOp::Shl => "lsl",
                BinaryOp::Ushr => "lsr",
                BinaryOp::Sshr => "asr",
                _ => unreachable!("folded binary opcode must have explicit emission"),
            };
            let a = match op {
                BinaryOp::Ushr => self.extend(S0, a, ty, false),
                BinaryOp::Sshr => self.extend(S0, a, ty, true),
                _ => a,
            };
            let is64 = ty.bytes().is_none_or(|n| n > 4);
            let bits = if is64 { 64 } else { 32 };
            let opcode = match (mnemonic, is64) {
                ("add", true) => Opcode::ADD_64_addsub_imm,
                ("add", false) => Opcode::ADD_32_addsub_imm,
                ("sub", true) => Opcode::SUB_64_addsub_imm,
                ("sub", false) => Opcode::SUB_32_addsub_imm,
                ("asr", true) => Opcode::SBFM_64M_bitfield,
                ("asr", false) => Opcode::SBFM_32M_bitfield,
                (_, true) => Opcode::UBFM_64M_bitfield,
                (_, false) => Opcode::UBFM_32M_bitfield,
            };
            if matches!(mnemonic, "add" | "sub") {
                self.native(
                    opcode,
                    [
                        (FieldId::Rd, d.into()),
                        (FieldId::Rn, a.into()),
                        (FieldId::imm12, k as u32),
                        (FieldId::sh, 0),
                    ],
                    |out| {
                        native::write_pieces(
                            out,
                            &[
                                Text(mnemonic),
                                Text("\t"),
                                R(rd),
                                Text(", "),
                                R(reg(a, ty)),
                                Text(", #"),
                                Number(k.into()),
                            ],
                        )
                    },
                );
            } else {
                let amount = k as u32;
                let (immr, imms) = if mnemonic == "lsl" {
                    ((bits - amount) % bits, bits - 1 - amount)
                } else {
                    (amount, bits - 1)
                };
                self.native(
                    opcode,
                    [
                        (FieldId::Rd, d.into()),
                        (FieldId::Rn, a.into()),
                        (FieldId::immr, immr),
                        (FieldId::imms, imms),
                    ],
                    |out| {
                        native::write_pieces(
                            out,
                            &[
                                Text(mnemonic),
                                Text("\t"),
                                R(rd),
                                Text(", "),
                                R(reg(a, ty)),
                                Text(", #"),
                                Number(k.into()),
                            ],
                        )
                    },
                );
            }
            return;
        }
        if let Some(divisor) = reducible_divisor(self.func, &data) {
            self.constant_division(op, ty, a, args[1], divisor, d);
            return;
        }
        let b = self.use_reg(args[1], S1);
        let (ra, rb, rd) = (reg(a, ty), reg(b, ty), reg(d, ty));
        let simple = match op {
            BinaryOp::Iadd | BinaryOp::Ptradd => Some("add"),
            BinaryOp::Isub => Some("sub"),
            BinaryOp::Imul => Some("mul"),
            BinaryOp::And => Some("and"),
            BinaryOp::Or => Some("orr"),
            BinaryOp::Xor => Some("eor"),
            _ => None,
        };
        if let Some(mnemonic) = simple {
            let is64 = ty.bytes().is_none_or(|n| n > 4);
            let opcode = match (mnemonic, is64) {
                ("add", true) => Opcode::ADD_64_addsub_shift,
                ("add", false) => Opcode::ADD_32_addsub_shift,
                ("sub", true) => Opcode::SUB_64_addsub_shift,
                ("sub", false) => Opcode::SUB_32_addsub_shift,
                ("and", true) => Opcode::AND_64_log_shift,
                ("and", false) => Opcode::AND_32_log_shift,
                ("orr", true) => Opcode::ORR_64_log_shift,
                ("orr", false) => Opcode::ORR_32_log_shift,
                ("eor", true) => Opcode::EOR_64_log_shift,
                ("eor", false) => Opcode::EOR_32_log_shift,
                ("mul", true) => Opcode::MADD_64A_dp_3src,
                ("mul", false) => Opcode::MADD_32A_dp_3src,
                _ => unreachable!(),
            };
            if mnemonic == "mul" {
                self.native(
                    opcode,
                    [
                        (FieldId::Rd, d.into()),
                        (FieldId::Rn, a.into()),
                        (FieldId::Rm, b.into()),
                        (FieldId::Ra, 31),
                    ],
                    |out| {
                        native::write_pieces(
                            out,
                            &[
                                Text(mnemonic),
                                Text("\t"),
                                R(rd),
                                Text(", "),
                                R(ra),
                                Text(", "),
                                R(rb),
                            ],
                        )
                    },
                );
            } else {
                self.native(
                    opcode,
                    [
                        (FieldId::Rd, d.into()),
                        (FieldId::Rn, a.into()),
                        (FieldId::Rm, b.into()),
                        (FieldId::shift, 0),
                        (FieldId::imm6, 0),
                    ],
                    |out| {
                        native::write_pieces(
                            out,
                            &[
                                Text(mnemonic),
                                Text("\t"),
                                R(rd),
                                Text(", "),
                                R(ra),
                                Text(", "),
                                R(rb),
                            ],
                        )
                    },
                );
            }
            return;
        }
        match op {
            BinaryOp::Rotl | BinaryOp::Rotr => match narrow_bits(ty) {
                // `ror` takes its amount modulo the width; rotating left by
                // n is rotating right by -n.
                None => {
                    if op == BinaryOp::Rotl {
                        let neg = reg(S1, ty);
                        self.mach("neg", [(neg).into(), (rb).into()]);
                        self.mach("ror", [(rd).into(), (ra).into(), (neg).into()]);
                    } else {
                        self.mach("ror", [(rd).into(), (ra).into(), (rb).into()]);
                    }
                }
                // No narrow rotate instruction: (x << n) | (x >> (bits - n))
                // on the zero-extended value. n = 0 shifts right by `bits`,
                // which gives 0 in a 32-bit register, as needed.
                Some(bits) => {
                    let x = self.extend(S0, a, ty, false);
                    // w17 = n, w8 = bits - n
                    self.mach(
                        "and",
                        [(Reg::w(S1)).into(), (Reg::w(b)).into(), Arg::imm(bits - 1)],
                    );
                    self.mach("mov", [(Reg::w(S2)).into(), Arg::imm(bits)]);
                    self.mach(
                        "sub",
                        [
                            (Reg::w(S2)).into(),
                            (Reg::w(S2)).into(),
                            (Reg::w(S1)).into(),
                        ],
                    );
                    let (first, second) = match op {
                        BinaryOp::Rotl => ("lsl", "lsr"),
                        _ => ("lsr", "lsl"),
                    };
                    self.mach(
                        first,
                        [(Reg::w(S1)).into(), (Reg::w(x)).into(), (Reg::w(S1)).into()],
                    );
                    self.mach(
                        second,
                        [(Reg::w(S2)).into(), (Reg::w(x)).into(), (Reg::w(S2)).into()],
                    );
                    self.mach(
                        "orr",
                        [(Reg::w(d)).into(), (Reg::w(S1)).into(), (Reg::w(S2)).into()],
                    );
                }
            },
            BinaryOp::Umulhi | BinaryOp::Smulhi => {
                let signed = op == BinaryOp::Smulhi;
                match ty {
                    Type::I64 => {
                        let mnemonic = if signed { "smulh" } else { "umulh" };
                        self.mach(
                            mnemonic,
                            [(Reg::x(d)).into(), (Reg::x(a)).into(), (Reg::x(b)).into()],
                        );
                    }
                    // Widening 32x32 -> 64 multiply, then take the top half.
                    Type::I32 => {
                        let (mul, shr) = if signed {
                            ("smull", "asr")
                        } else {
                            ("umull", "lsr")
                        };
                        self.mach(
                            mul,
                            [(Reg::x(d)).into(), (Reg::w(a)).into(), (Reg::w(b)).into()],
                        );
                        self.mach(shr, [(Reg::x(d)).into(), (Reg::x(d)).into(), Arg::imm(32)]);
                    }
                    // The full product of two extended i8/i16 fits in 32 bits.
                    _ => {
                        let bits = narrow_bits(ty).expect("i8 or i16");
                        let a = self.extend(S0, a, ty, signed);
                        let b = self.extend(S1, b, ty, signed);
                        self.mach(
                            "mul",
                            [(Reg::w(d)).into(), (Reg::w(a)).into(), (Reg::w(b)).into()],
                        );
                        let shr = if signed { "asr" } else { "lsr" };
                        self.mach(
                            shr,
                            [(Reg::w(d)).into(), (Reg::w(d)).into(), Arg::imm(bits)],
                        );
                    }
                }
            }
            BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr => {
                // Shift amounts are taken modulo the bit width. The hardware
                // does that for 32 and 64 bits; narrower types need a mask.
                let b = match narrow_bits(ty) {
                    Some(bits) => {
                        self.mach(
                            "and",
                            [(Reg::w(S1)).into(), (Reg::w(b)).into(), Arg::imm(bits - 1)],
                        );
                        S1
                    }
                    None => b,
                };
                let (mnemonic, a) = match op {
                    BinaryOp::Shl => ("lsl", a),
                    BinaryOp::Ushr => ("lsr", self.extend(S0, a, ty, false)),
                    _ => ("asr", self.extend(S0, a, ty, true)),
                };
                self.mach(
                    mnemonic,
                    [(rd).into(), (reg(a, ty)).into(), (reg(b, ty)).into()],
                );
            }
            BinaryOp::Udiv | BinaryOp::Urem | BinaryOp::Sdiv | BinaryOp::Srem => {
                let signed = matches!(op, BinaryOp::Sdiv | BinaryOp::Srem);
                let a = reg(self.extend(S0, a, ty, signed), ty);
                let b = reg(self.extend(S1, b, ty, signed), ty);
                let width = ty.bytes().unwrap() * 8;
                let mask = u64::MAX >> (64 - width);
                // Iconst's immediate wraps to the IR width, even if it spells
                // zero or -1 with a noncanonical bit pattern.
                let divisor = iconst(self.func, args[1]).map(|n| n as u64 & mask);
                // Hardware division returns 0 for a zero divisor; the IR traps.
                if divisor.is_none_or(|n| n == 0) {
                    let trap = self.trap_label();
                    self.compare_branch(b, false, Name::Text(&trap));
                }
                if op == BinaryOp::Sdiv && divisor.is_none_or(|n| n == mask) {
                    // MIN / -1 overflows. Hardware wraps; the IR traps.
                    let min = reg(S2, ty);
                    self.materialize(S2, min_value(ty), ty == Type::I64);
                    self.mach("cmn", [(b).into(), Arg::imm(1)]);
                    self.mach(
                        "ccmp",
                        [(a).into(), (min).into(), Arg::imm(0), Arg::from("eq")],
                    );
                    let trap = self.trap_label();
                    self.conditional("eq", Name::Text(&trap));
                }
                let div = if signed { "sdiv" } else { "udiv" };
                match op {
                    // remainder = a - (a / b) * b, with the quotient in a
                    // scratch register since `a` and `b` are read again.
                    BinaryOp::Urem | BinaryOp::Srem => {
                        let q = reg(S2, ty);
                        self.mach(div, [(q).into(), (a).into(), (b).into()]);
                        self.mach("msub", [(rd).into(), (q).into(), (b).into(), (a).into()]);
                    }
                    _ => self.mach(div, [(rd).into(), (a).into(), (b).into()]),
                }
            }
            _ => unreachable!("handled above"),
        }
    }

    /// Divides by a [`reducible_divisor`] without `sdiv`/`udiv`: shifts for
    /// a power of two, else a multiply by a fixed-point reciprocal (Hacker's
    /// Delight, chapter 10).
    ///
    /// Narrow operands are extended to 32 bits and divided as i32, which
    /// gives the same register bits as `sdiv`/`udiv` on extended operands.
    /// Intermediate values use reserved scratch registers. The result may
    /// alias the dividend or the divisor. Only a remainder reads the divisor.
    fn constant_division(
        &mut self,
        op: BinaryOp,
        ty: Type,
        a: u8,
        divisor_value: Value,
        divisor: i64,
        d: u8,
    ) {
        let signed = matches!(op, BinaryOp::Sdiv | BinaryOp::Srem);
        let remainder = matches!(op, BinaryOp::Urem | BinaryOp::Srem);
        let is64 = ty == Type::I64;
        let bits = if is64 { 64 } else { 32 };
        let magnitude = if signed {
            divisor.unsigned_abs()
        } else {
            divisor as u64
        };
        let r = |n: u8| if is64 { Reg::x(n) } else { Reg::w(n) };
        let a = self.extend(S0, a, ty, signed);
        // The quotient's register: a remainder still reads `a` afterwards.
        let q = if remainder { S2 } else { d };
        if magnitude.is_power_of_two() {
            let k = magnitude.trailing_zeros();
            if !signed {
                if remainder {
                    self.mach("and", [r(d).into(), r(a).into(), Arg::imm(magnitude - 1)]);
                } else {
                    self.mach("lsr", [r(d).into(), r(a).into(), Arg::imm(k)]);
                }
                return;
            }
            // Add |d| - 1 to a negative dividend so the shift rounds toward
            // zero. Neither the bias nor the negation overflows, d = MIN too.
            if k == 1 {
                self.mach(
                    "add",
                    [
                        r(S2).into(),
                        r(a).into(),
                        r(a).into(),
                        Arg::shift("lsr", bits - 1),
                    ],
                );
            } else {
                self.mach("asr", [r(S2).into(), r(a).into(), Arg::imm(bits - 1)]);
                self.mach(
                    "add",
                    [
                        r(S2).into(),
                        r(a).into(),
                        r(S2).into(),
                        Arg::shift("lsr", bits - k),
                    ],
                );
            }
            if divisor > 0 {
                self.mach("asr", [r(q).into(), r(S2).into(), Arg::imm(k)]);
            } else {
                let zero = if is64 { Reg::XZR } else { Reg::WZR };
                self.mach(
                    "sub",
                    [r(q).into(), zero.into(), r(S2).into(), Arg::shift("asr", k)],
                );
            }
        } else if signed {
            let (multiplier, shift) = signed_reciprocal(bits, divisor);
            // The multiplier is used as signed; when its sign differs from
            // the divisor's, the dividend corrects the high product.
            let correction = match (divisor > 0, multiplier >> (bits - 1) == 1) {
                (true, true) => Some("add"),
                (false, false) => Some("sub"),
                _ => None,
            };
            self.materialize(S2, multiplier, is64);
            if is64 {
                self.mach(
                    "smulh",
                    [(Reg::x(S2)).into(), (Reg::x(a)).into(), (Reg::x(S2)).into()],
                );
                if let Some(c) = correction {
                    self.mach(
                        c,
                        [(Reg::x(S2)).into(), (Reg::x(S2)).into(), (Reg::x(a)).into()],
                    );
                }
                if shift > 0 {
                    self.mach(
                        "asr",
                        [(Reg::x(S2)).into(), (Reg::x(S2)).into(), Arg::imm(shift)],
                    );
                }
            } else {
                self.mach(
                    "smull",
                    [(Reg::x(S2)).into(), (Reg::w(a)).into(), (Reg::w(S2)).into()],
                );
                match correction {
                    // The high-half and final shifts combine.
                    None => self.mach(
                        "asr",
                        [
                            (Reg::x(S2)).into(),
                            (Reg::x(S2)).into(),
                            Arg::imm(32 + shift),
                        ],
                    ),
                    Some(c) => {
                        self.mach(
                            "asr",
                            [(Reg::x(S2)).into(), (Reg::x(S2)).into(), Arg::imm(32)],
                        );
                        self.mach(
                            c,
                            [(Reg::w(S2)).into(), (Reg::w(S2)).into(), (Reg::w(a)).into()],
                        );
                        if shift > 0 {
                            self.mach(
                                "asr",
                                [(Reg::w(S2)).into(), (Reg::w(S2)).into(), Arg::imm(shift)],
                            );
                        }
                    }
                }
            }
            // The shifts round down; a negative quotient rounds up by one.
            self.mach(
                "add",
                [
                    r(q).into(),
                    r(S2).into(),
                    r(S2).into(),
                    Arg::shift("lsr", bits - 1),
                ],
            );
        } else {
            let reciprocal = unsigned_reciprocal(bits, magnitude);
            self.materialize(S2, reciprocal.multiplier, is64);
            if is64 {
                self.mach(
                    "umulh",
                    [(Reg::x(S2)).into(), (Reg::x(a)).into(), (Reg::x(S2)).into()],
                );
                if reciprocal.add {
                    // hi + (n - hi) / 2 averages without overflowing.
                    self.mach(
                        "sub",
                        [(Reg::x(S1)).into(), (Reg::x(a)).into(), (Reg::x(S2)).into()],
                    );
                    self.mach(
                        "add",
                        [
                            (Reg::x(S2)).into(),
                            (Reg::x(S2)).into(),
                            (Reg::x(S1)).into(),
                            Arg::shift("lsr", 1),
                        ],
                    );
                }
                self.mach(
                    "lsr",
                    [
                        (Reg::x(q)).into(),
                        (Reg::x(S2)).into(),
                        Arg::imm(reciprocal.shift),
                    ],
                );
            } else {
                self.mach(
                    "umull",
                    [(Reg::x(S2)).into(), (Reg::w(a)).into(), (Reg::w(S2)).into()],
                );
                if reciprocal.add {
                    // hi + n fits in 64 bits, so average it directly.
                    self.mach(
                        "lsr",
                        [(Reg::x(S2)).into(), (Reg::x(S2)).into(), Arg::imm(32)],
                    );
                    self.mach(
                        "add",
                        [
                            (Reg::x(S2)).into(),
                            (Reg::x(S2)).into(),
                            (Reg::w(a)).into(),
                            Arg::from("uxtw"),
                        ],
                    );
                    self.mach(
                        "lsr",
                        [
                            (Reg::x(q)).into(),
                            (Reg::x(S2)).into(),
                            Arg::imm(reciprocal.shift + 1),
                        ],
                    );
                } else {
                    self.mach(
                        "lsr",
                        [
                            (Reg::x(q)).into(),
                            (Reg::x(S2)).into(),
                            Arg::imm(32 + reciprocal.shift),
                        ],
                    );
                }
            }
        }
        if remainder {
            // remainder = a - q * d, reading the divisor only now.
            let b = self.use_reg(divisor_value, S1);
            let b = self.extend(S1, b, ty, signed);
            self.mach(
                "msub",
                [r(d).into(), r(S2).into(), r(b).into(), r(a).into()],
            );
        }
    }

    /// Computes `op arg` into `d`.
    fn unary(&mut self, op: UnaryOp, arg: Value, d: u8) {
        let ty = self.ty(arg);
        let a = self.use_reg(arg, S0);
        let (ra, rd) = (reg(a, ty), reg(d, ty));
        match op {
            UnaryOp::Ineg => self.mach("neg", [(rd).into(), (ra).into()]),
            UnaryOp::Bnot => self.mach("mvn", [(rd).into(), (ra).into()]),
            UnaryOp::Clz => {
                // Count in 32 bits, then drop the zeros above the narrow width.
                let x = reg(self.extend(S0, a, ty, false), ty);
                self.mach("clz", [(rd).into(), (x).into()]);
                if let Some(bits) = narrow_bits(ty) {
                    self.mach(
                        "sub",
                        [(Reg::w(d)).into(), (Reg::w(d)).into(), Arg::imm(32 - bits)],
                    );
                }
            }
            UnaryOp::Ctz => {
                // ctz = clz of the bit-reversed value. For narrow types, a
                // set bit just above the width caps the count at the width
                // and hides the unspecified upper bits.
                let x = reg(S0, ty);
                match narrow_bits(ty) {
                    Some(bits) => {
                        self.mach("orr", [(x).into(), (ra).into(), Arg::imm(1u32 << bits)]);
                        self.mach("rbit", [(x).into(), (x).into()]);
                    }
                    None => self.mach("rbit", [(x).into(), (ra).into()]),
                }
                self.mach("clz", [(rd).into(), (x).into()]);
            }
            UnaryOp::Popcnt => {
                // No scalar popcount: count bits per byte in a SIMD register
                // (`cnt`), then add the byte counts (`addv`).
                let x = self.extend(S0, a, ty, false);
                if ty == Type::I64 {
                    self.mach("fmov", [(Reg::d(0)).into(), (Reg::x(x)).into()]);
                } else {
                    self.mach("fmov", [(Reg::s(0)).into(), (Reg::w(x)).into()]);
                }
                self.mach("cnt", [(Reg::v8b(0)).into(), (Reg::v8b(0)).into()]);
                self.mach("addv", [(Reg::b(0)).into(), (Reg::v8b(0)).into()]);
                self.mach("fmov", [(Reg::w(d)).into(), (Reg::s(0)).into()]);
            }
            UnaryOp::Bswap => match ty {
                // Swaps the bytes within each halfword; the low one is ours.
                Type::I16 => self.mach("rev16", [(Reg::w(d)).into(), (Reg::w(a)).into()]),
                _ => self.mach("rev", [(rd).into(), (ra).into()]),
            },
            _ => unreachable!("float operations are lowered in `inst`"),
        }
    }

    /// Lowers `switch`: a jump table if the cases are dense, else a chain of
    /// compares. Like `brif`, a target with block arguments gets a landing
    /// pad that copies them.
    fn switch(
        &mut self,
        inst: Inst,
        arg: Value,
        dests: &[BlockCall],
        cases: &[i64],
        site: dispatch_tail::SwitchSite,
    ) {
        // Allocation identity remains `inst`, even with independent tables.
        let allocation_inst = inst;
        let inst = match site {
            dispatch_tail::SwitchSite::Original | dispatch_tail::SwitchSite::Shared => {
                self.func.inst_name(inst).to_string()
            }
            #[cfg(feature = "experimental-dispatch")]
            dispatch_tail::SwitchSite::Independent(site) => format!(
                "{}_tail{}",
                self.func.inst_name(inst),
                self.func.inst_name(site)
            ),
        };
        let (ty, x, plan, bounded) = self.prepare_switch(allocation_inst, arg, cases, S0, false);
        let is64 = ty == Type::I64;
        let targets = self.switch_targets(
            inst.as_str(),
            if site == dispatch_tail::SwitchSite::Shared {
                &dests[..1]
            } else {
                dests
            },
        );
        let (min, span) = (plan.min, plan.span);
        if plan.jump_table() {
            // idx = x - min, unsigned; anything above the span is default.
            let idx = if min == 0 {
                x
            } else {
                let sub = self.operand(S1, min, is64);
                self.mach("sub", [(reg(S0, ty)).into(), (reg(x, ty)).into(), (sub)]);
                S0
            };
            if !bounded {
                self.mach("cmp", [(reg(idx, ty)).into(), Arg::imm(span)]);
                self.conditional("hi", Name::Text(&targets[0].label));
            }
            let table = self.local_label(&inst, "table");
            let compact = (self.size_optimized
                && !self.func.attrs.hot
                && site == dispatch_tail::SwitchSite::Original
                && span >= 15)
                .then(|| lowering::index_switch_targets(plan.table_labels(&targets)))
                .flatten()
                .filter(|(unique, indices)| {
                    // Pay for the byte map and its two extra instructions.
                    // Require more than a few bytes to offset the extra load.
                    4 * unique.len() + indices.len().next_multiple_of(4) + 8 + 24
                        <= 4 * indices.len()
                });
            let extension = if is64 { "lsl" } else { "uxtw" };
            let base = Reg::x(S1);
            self.out.symbolic(Symbolic::Address {
                register: S1,
                target: table.clone(),
            });
            let index = if let Some((_, indices)) = &compact {
                let byte_index = Address::index(base, reg(idx, ty), extension, Some(0));
                self.mach("ldrb", [Reg::w(S0).into(), byte_index.into()]);
                let size = indices.len().next_multiple_of(4);
                // A jump table has at most 4,096 cases. The endpoint fits
                // the shifted twelve-bit immediate form.
                if size == 4096 {
                    self.mach(
                        "add",
                        [base.into(), base.into(), Arg::imm(1), Arg::shift("lsl", 12)],
                    );
                } else {
                    self.mach("add", [base.into(), base.into(), Arg::imm(size as u32)]);
                }
                Address::index(base, Reg::w(S0), "uxtw", Some(2))
            } else {
                Address::index(base, reg(idx, ty), extension, Some(2))
            };
            self.mach("ldrsw", [(Reg::x(S0)).into(), index.into()]);
            self.mach(
                "add",
                [
                    (Reg::x(S1)).into(),
                    (Reg::x(S1)).into(),
                    (Reg::x(S0)).into(),
                ],
            );
            self.mach("br", [(Reg::x(S1)).into()]);
            if site == dispatch_tail::SwitchSite::Shared {
                return;
            }
            // Offsets from the table to each target, never executed.
            self.out.label(table.clone());
            if let Some((unique, mut indices)) = compact {
                indices.resize(indices.len().next_multiple_of(4), 0);
                self.out.bytes(&indices);
                let offsets = format!("{table}_offsets");
                self.out.label(offsets.clone());
                lowering::switch_offsets(&mut self.out, &offsets, unique);
            } else {
                lowering::switch_offsets(&mut self.out, &table, plan.table_labels(&targets));
            }
        } else {
            for (i, &value) in plan.values.iter().enumerate() {
                let operand = self.operand(S1, value, is64);
                self.mach("cmp", [(reg(x, ty)).into(), (operand)]);
                self.conditional("eq", Name::Text(&targets[i + 1].label));
            }
            self.switch_default(dests[0].block, &targets);
        }
        self.switch_pads(dests, targets, None);
    }

    /// Emits the compare of `icmp`/`fcmp` `inst`, returning the condition
    /// code that holds when its condition does.
    fn compare(&mut self, inst: Inst) -> &'static str {
        if let Some(&(crate::select::MaskTestSource::Register(source), mask)) =
            self.selection.mask_tests.get(&inst)
        {
            let InstData::Icmp {
                cond: cond @ (IntCC::Eq | IntCC::Ne),
                ..
            } = *self.func.inst_data(inst)
            else {
                unreachable!("equality-only mask test")
            };
            let ty = self.ty(source);
            let a = self.use_reg(source, S0);
            self.mach("tst", [reg(a, ty).into(), Arg::imm(mask)]);
            return cond_code(cond);
        }
        if let Some(links) = self.selection.compare_chains.get(&inst) {
            let links = links.clone();
            return self.compare_chain(&links);
        }
        if let Some(&(source, invert)) = self.selection.conditions.get(&inst) {
            let cc = self.compare(source);
            return if invert { invert_cond(cc) } else { cc };
        }
        match *self.func.inst_data(inst) {
            InstData::Icmp { cond, args } => {
                let ty = self.ty(args[0]);
                let data = self.func.inst_data(inst);
                if let Some(plan) = addsub_immediate(self.func, data, self.size_optimized) {
                    let a = self.use_reg(plan.input, S0);
                    let a = if self.extended_range_test(data) {
                        a
                    } else {
                        self.extend_operand(S0, plan.input, a, is_signed(cond))
                    };
                    let mnemonic = if plan.subtract { "cmp" } else { "cmn" };
                    if plan.shift == 0 {
                        self.mach(mnemonic, [reg(a, ty).into(), Arg::imm(plan.imm12)]);
                    } else {
                        self.mach(
                            mnemonic,
                            [
                                reg(a, ty).into(),
                                Arg::imm(plan.imm12),
                                Arg::shift("lsl", plan.shift),
                            ],
                        );
                    }
                    return cond_code(cond);
                }
                let a = self.use_reg(args[0], S0);
                let a = self.extend_operand(S0, args[0], a, is_signed(cond));
                let b = match folded_imm(self.func, data, self.size_optimized) {
                    Some((_, k)) => Arg::imm(k),
                    None => {
                        let b = self.use_reg(args[1], S1);
                        let b = self.extend_operand(S1, args[1], b, is_signed(cond));
                        reg(b, ty).into()
                    }
                };
                self.mach("cmp", [(reg(a, ty)).into(), (b)]);
                cond_code(cond)
            }
            InstData::Fcmp { cond, args } => {
                let ty = self.ty(args[0]);
                let a = self.use_freg(args[0], FS0);
                let b = self.use_freg(args[1], FS1);
                self.mach("fcmp", [(freg(a, ty)).into(), (freg(b, ty)).into()]);
                float_cond_code(cond)
            }
            _ => unreachable!("not a compare"),
        }
    }

    /// `value` as the second operand of `cmp`/`sub`: an immediate if it fits
    /// in 12 bits, else materialized in `scratch`.
    fn operand(&mut self, scratch: u8, value: u64, is64: bool) -> Arg {
        if value < 4096 {
            return Arg::imm(value);
        }
        self.materialize(scratch, value, is64);
        if is64 {
            Reg::x(scratch).into()
        } else {
            Reg::w(scratch).into()
        }
    }

    /// Sets flags so that `ne` means the value in `reg` is non-zero.
    fn test_nonzero(&mut self, reg: u8, ty: Type) {
        match ty {
            // Only the low bits of a narrow value are defined.
            Type::I8 => self.mach("tst", [(Reg::w(reg)).into(), Arg::imm(0xff)]),
            Type::I16 => self.mach("tst", [(Reg::w(reg)).into(), Arg::imm(0xffff)]),
            Type::I32 => self.mach("cmp", [(Reg::w(reg)).into(), Arg::imm(0)]),
            _ => self.mach("cmp", [(Reg::x(reg)).into(), Arg::imm(0)]),
        }
    }

    /// Emits `moves`, each `(dst, src)`, as if they all happened at once.
    /// Pure FP-register copies in vector functions can use reserved v18 for
    /// full-width cycles. Other copies that touch an FP register or a vector
    /// stack slot in a vector function need the 16-byte stack temporary;
    /// otherwise x16 suffices for either register class.
    fn parallel_copy(&mut self, moves: &[(Loc, Loc)]) {
        // FS2 is outside the supported allocation pools. Check even self-copies
        // for its presence: the sequentializer requires an absent temporary.
        // Only FReg-to-FReg moves are safe while it holds a cycle value;
        // notably, vector stack-to-stack emit_move uses FS2 itself.
        let register_only = self.copy_temp.is_some()
            && moves.iter().all(|&(dst, src)| {
                dst != Loc::FReg(FS2)
                    && src != Loc::FReg(FS2)
                    && (dst == src || matches!((dst, src), (Loc::FReg(_), Loc::FReg(_))))
            });
        // In a vector function an FP register may hold a full vector, which
        // a 64-bit x16 round trip would truncate.
        let temp = if register_only {
            Loc::FReg(FS2)
        } else if !lowering::moves_use_simd(moves, &self.vector_spills) {
            Loc::Reg(S0)
        } else {
            self.copy_temp.map_or(Loc::Reg(S0), Loc::Stack)
        };
        if !self.memory_pairs || moves.len() < 2 {
            for_each_move(moves, temp, |dst, src| self.emit_move(dst, src));
            return;
        }
        let mut previous = None;
        for_each_move(moves, temp, |dst, src| {
            if let Some((before_dst, before_src)) = previous.take() {
                if self.pair_spill_reloads((before_dst, before_src), (dst, src)) {
                    return;
                }
                self.emit_move(before_dst, before_src);
            }
            previous = Some((dst, src));
        });
        if let Some((dst, src)) = previous {
            self.emit_move(dst, src);
        }
    }

    fn pair_spill_reloads(&mut self, first: (Loc, Loc), second: (Loc, Loc)) -> bool {
        let ((Loc::Reg(a), Loc::Stack(i)), (Loc::Reg(b), Loc::Stack(j))) = (first, second) else {
            return false;
        };
        let (a, b, low, high) = if i <= j { (a, b, i, j) } else { (b, a, j, i) };
        let offset = self.spill_offset(low);
        let base = Reg::from(self.base);
        // Two loads can share the original address only when neither
        // overwrites the frame base.
        if high - low != 1
            || !offset.is_multiple_of(8)
            || offset / 8 >= 64
            || a == b
            || u32::from(a) == base.number
            || u32::from(b) == base.number
        {
            return false;
        }
        crate::backend_profile::count(crate::backend_profile::Counter::Reloads);
        crate::backend_profile::count(crate::backend_profile::Counter::Reloads);
        self.native(
            Opcode::LDP_64_ldstpair_off,
            [
                (FieldId::Rt, a.into()),
                (FieldId::Rt2, b.into()),
                (FieldId::Rn, base.number),
                (FieldId::imm7, (offset / 8) as u32),
            ],
            |out| {
                let a = Reg::x(a);
                let b = Reg::x(b);
                write!(out, "ldp\t{a}, {b}, [{base}, #{offset}]")
            },
        );
        true
    }

    /// Whether the prologue saves `loc`, where it is a callee-saved register.
    /// The prologue takes its list from the allocation, before lowering, so
    /// lowering must write no callee-saved register outside it.
    fn frame_saves(&self, loc: Loc) -> bool {
        match loc {
            Loc::Reg(r) if REGISTERS.callee_saved.contains(&r) => {
                self.alloc.callee_saved_used.contains(&r)
            }
            Loc::FReg(r) if REGISTERS.float_callee_saved.contains(&r) => {
                self.alloc.float_callee_saved_used.contains(&r)
            }
            _ => true,
        }
    }

    /// Moves a value between locations. A register copy may also copy
    /// the unspecified upper bits of a narrow value.
    fn emit_move(&mut self, dst: Loc, src: Loc) {
        debug_assert!(self.frame_saves(dst), "the frame does not save {dst:?}");
        if crate::lowering::is_register_move(dst, src) {
            crate::backend_profile::count(crate::backend_profile::Counter::RegisterMoves);
        }
        match (dst, src) {
            (Loc::Remat(_), _) => unreachable!("a move cannot define a recipe"),
            _ if dst == src => {}
            (Loc::Reg(d), Loc::Remat(value)) => self.rematerialize(d, value),
            (Loc::FReg(d), Loc::Remat(value)) => {
                self.rematerialize(S1, value);
                self.emit_move(Loc::FReg(d), Loc::Reg(S1));
            }
            (Loc::Stack(d), Loc::Remat(value)) => {
                // x16 may contain a pending parallel-copy cycle value.
                self.rematerialize(S1, value);
                self.spill(true, false, S1, d);
            }
            (Loc::Reg(d), Loc::Reg(s)) => {
                let sequence_at = self
                    .sequence_recorder()
                    .is_some()
                    .then(|| self.out.position());
                if let Some(setup) = &mut self.call_setup
                    && setup.active()
                {
                    let start = self.out.position();
                    self.out.register_copy(d, s);
                    setup.record(start, self.out.position(), d, s);
                } else {
                    self.out.register_copy(d, s);
                }
                if let Some(at) = sequence_at {
                    self.record_sequence(at, &output::register_copy(d, s));
                }
            }
            (Loc::FReg(d), Loc::FReg(s)) => self.move_vector(d, s),
            (Loc::Reg(d), Loc::FReg(s)) => self.native(
                Opcode::FMOV_64D_float2int,
                [(FieldId::Rd, d.into()), (FieldId::Rn, s.into())],
                |out| {
                    native::write_pieces(
                        out,
                        &[Text("fmov\t"), Class('x', d), Text(", "), Class('d', s)],
                    )
                },
            ),
            (Loc::FReg(d), Loc::Reg(s)) => self.native(
                Opcode::FMOV_D64_float2int,
                [(FieldId::Rd, d.into()), (FieldId::Rn, s.into())],
                |out| {
                    native::write_pieces(
                        out,
                        &[Text("fmov\t"), Class('d', d), Text(", "), Class('x', s)],
                    )
                },
            ),
            (Loc::Reg(d), Loc::Stack(s)) => self.spill(false, false, d, s),
            (Loc::FReg(d), Loc::Stack(s)) => self.spill(false, true, d, s),
            (Loc::Stack(d), Loc::Reg(s)) => self.spill(true, false, s, d),
            (Loc::Stack(d), Loc::FReg(s)) => self.spill(true, true, s, d),
            (Loc::Stack(d), Loc::Stack(s)) if self.vector_spills.contains_key(&d) => {
                self.spill(false, true, FS2, s);
                self.spill(true, true, FS2, d);
            }
            (Loc::Stack(d), Loc::Stack(s)) => {
                self.spill(false, false, S1, s);
                self.spill(true, false, S1, d);
            }
        }
    }

    fn zero_extended_narrow(&self, value: Value) -> bool {
        let target = narrow_target(self.linux);
        crate::fold::zero_extended_narrow(self.func, &self.selection, &self.alloc, value, target)
    }

    /// [`Self::extend`] for `value` in `w<src>`, unless it is extended already.
    fn extend_operand(&mut self, scratch: u8, value: Value, src: u8, signed: bool) -> u8 {
        if !signed && self.zero_extended_narrow(value) {
            return src;
        }
        self.extend(scratch, src, self.ty(value), signed)
    }

    /// `x - c` compared with a constant, for a zero-extended narrow `x`, where
    /// the 32-bit difference gives the same answer as the narrow one. Below
    /// `c`, the first wraps to at least `1 << 31`, and the second to at least
    /// `(1 << bits) - c`. Both must be above the constant.
    fn extended_range_test(&self, compare: &InstData) -> bool {
        let InstData::Icmp {
            cond: cond @ (IntCC::Ult | IntCC::Ule | IntCC::Ugt | IntCC::Uge),
            args,
        } = *compare
        else {
            return false;
        };
        let ty = self.ty(args[0]);
        let difference = self.func.resolve(args[0]);
        let (Some(bits), Some(k), ValueDef::Result(inst, 0)) = (
            narrow_bits(ty),
            iconst(self.func, args[1]),
            self.func.value_def(difference),
        ) else {
            return false;
        };
        let k =
            extended_constant(ty, k, false) + i64::from(matches!(cond, IntCC::Ule | IntCC::Ugt));
        // `zero_extended_narrow` looks at the difference itself, whose producer
        // must be the plain subtraction.
        !self.selection.covered(inst)
            && !self.selection.matches.contains_key(&inst)
            && addsub_immediate(self.func, self.func.inst_data(inst), self.size_optimized)
                .is_some_and(|plan| {
                    plan.subtract
                        && k + (i64::from(plan.imm12) << plan.shift) <= 1 << bits
                        && self.zero_extended_narrow(plan.input)
                })
    }

    /// Sign- or zero-extends a narrow value in `w<src>` into `w<scratch>`
    /// and returns `scratch`; returns `src` unchanged for 32- and 64-bit
    /// types. Extending in place would clobber the operand's register.
    fn extend(&mut self, scratch: u8, src: u8, ty: Type, signed: bool) -> u8 {
        let op = match (ty, signed) {
            (Type::I8, true) => "sxtb",
            (Type::I8, false) => "uxtb",
            (Type::I16, true) => "sxth",
            (Type::I16, false) => "uxth",
            _ => return src,
        };
        self.mach(op, [(Reg::w(scratch)).into(), (Reg::w(src)).into()]);
        scratch
    }

    /// Loads the exact requested width without changing NZCV, including when
    /// rematerializing between a compare and its branch during parallel copies.
    /// A W plan (`is64` false) writes the low 32 bits and zeroes the rest,
    /// which defines every value of 32 bits or fewer. It is never longer than
    /// the X plan of the same low bits.
    fn materialize(&mut self, reg: u8, bits: u64, is64: bool) {
        let plan = constant_plan::Plan::new(bits, is64);
        let class = if is64 { 'x' } else { 'w' };
        let (seed_lane, seed_imm) = plan.seed();
        let opcode = match (is64, plan.inverted()) {
            (true, false) => Opcode::MOVZ_64_movewide,
            (false, false) => Opcode::MOVZ_32_movewide,
            (true, true) => Opcode::MOVN_64_movewide,
            (false, true) => Opcode::MOVN_32_movewide,
        };
        let mnemonic = if plan.inverted() { "movn" } else { "movz" };
        self.native(
            opcode,
            [
                (FieldId::Rd, reg.into()),
                (FieldId::imm16, seed_imm.into()),
                (FieldId::hw, seed_lane.into()),
            ],
            |out| {
                native::write_pieces(
                    out,
                    &[
                        Text(mnemonic),
                        Text("\t"),
                        Class(class, reg),
                        Text(", #"),
                        Hex(seed_imm.into()),
                    ],
                )?;
                if seed_lane != 0 {
                    native::write_pieces(
                        out,
                        &[Text(", lsl #"), Number(16 * i128::from(seed_lane))],
                    )?;
                }
                Ok(())
            },
        );
        for (lane, imm) in plan.patches() {
            self.native(
                if is64 {
                    Opcode::MOVK_64_movewide
                } else {
                    Opcode::MOVK_32_movewide
                },
                [
                    (FieldId::Rd, reg.into()),
                    (FieldId::imm16, imm.into()),
                    (FieldId::hw, lane.into()),
                ],
                |out| {
                    native::write_pieces(
                        out,
                        &[
                            Text("movk\t"),
                            Class(class, reg),
                            Text(", #"),
                            Hex(imm.into()),
                            Text(", lsl #"),
                            Number(16 * i128::from(lane)),
                        ],
                    )
                },
            );
        }
    }

    fn sub_sp(&mut self, bytes: usize) {
        if bytes >> 12 != 0 {
            self.native(
                Opcode::SUB_64_addsub_imm,
                [
                    (FieldId::Rd, 31),
                    (FieldId::Rn, 31),
                    (FieldId::imm12, (bytes >> 12) as u32),
                    (FieldId::sh, 1),
                ],
                |out| write!(out, "sub\tsp, sp, #{}, lsl #12", bytes >> 12),
            );
        }
        if bytes & 0xfff != 0 {
            self.native(
                Opcode::SUB_64_addsub_imm,
                [
                    (FieldId::Rd, 31),
                    (FieldId::Rn, 31),
                    (FieldId::imm12, (bytes & 0xfff) as u32),
                    (FieldId::sh, 0),
                ],
                |out| write!(out, "sub\tsp, sp, #{}", bytes & 0xfff),
            );
        }
    }

    fn trap_label(&mut self) -> String {
        self.uses_trap = true;
        [self.local_prefix(), &self.func.name, "_trap"].concat()
    }

    /// The register holding operand `value`: its own, or `scratch` after
    /// reloading it from its spill slot.
    /// The memory operand for an access of type `ty` at `addr`: the stack
    /// slot itself if `addr` is one's address and the offset is encodable,
    /// else the address in a register.
    fn mem(&mut self, addr: Value, scratch: u8, ty: Type) -> Address {
        let addresses = &self.selection.addresses;
        if let Some((_, offset)) =
            folded_offset(self.func, &self.stack_slot_offsets, addresses, addr, ty)
        {
            return Address::offset(self.base, offset);
        }
        if let Some(&(base, offset)) = self.selection.addresses.get(&self.func.resolve(addr)) {
            let base = self.use_reg(base, scratch);
            return Address::offset(Reg::x(base), offset);
        }
        if let Some(&address) = self
            .selection
            .indexed_addresses
            .get(&self.func.resolve(addr))
        {
            let base = self.use_reg(address.base, scratch);
            // Stores may already hold a spilled value in S0 and use S1 for
            // their base. S2 is distinct from both and from allocated GPRs.
            let index = self.use_reg(address.index, S2);
            let (index, extend) = match address.extend {
                None => (Reg::x(index), "lsl"),
                Some(true) => (Reg::w(index), "sxtw"),
                Some(false) => (Reg::w(index), "uxtw"),
            };
            return Address::index(Reg::x(base), index, extend, Some(address.shift.into()));
        }
        Address::base(Reg::x(self.use_reg(addr, scratch)))
    }

    /// Recreates a pure scalar value without changing NZCV. This also runs
    /// during parallel copies, where flags may hold a pending branch result.
    fn rematerialize(&mut self, scratch: u8, value: Value) {
        match regalloc::remat_recipe(self.func, value).expect("validated recipe") {
            RematRecipe::Iconst(bits) => {
                crate::backend_profile::count(crate::backend_profile::Counter::RematConstants);
                let ty = self.func.value_type(value);
                let bits = extended_constant(ty, bits as i64, false) as u64;
                self.materialize(scratch, bits, !fits_w(ty));
            }
            RematRecipe::NullPtr => {
                crate::backend_profile::count(crate::backend_profile::Counter::RematConstants);
                self.materialize(scratch, 0, true);
            }
            RematRecipe::StackAddr(slot) => {
                crate::backend_profile::count(crate::backend_profile::Counter::RematStackAddresses);
                let offset = self.stack_slot_offsets[slot.index()];
                self.address(Loc::Reg(scratch), self.base, offset);
            }
            RematRecipe::SymbolAddr(symbol) => self.materialize_symbol(scratch, symbol),
        }
    }

    fn use_reg(&mut self, value: Value, scratch: u8) -> u8 {
        match self.loc(value) {
            Loc::Reg(r) => r,
            Loc::Stack(s) => {
                self.spill(false, false, scratch, s);
                scratch
            }
            Loc::Remat(value) => {
                self.rematerialize(scratch, value);
                scratch
            }
            Loc::FReg(_) => unreachable!("{value} is a float"),
        }
    }

    /// The high half of `i128` operand `value`, like [`Self::use_reg`].
    fn use_reg_hi(&mut self, value: Value, scratch: u8) -> u8 {
        match self.hi(value) {
            Loc::Reg(r) => r,
            Loc::Stack(s) => {
                self.spill(false, false, scratch, s);
                scratch
            }
            Loc::FReg(_) | Loc::Remat(_) => unreachable!("an integer half"),
        }
    }

    /// Sets flags so that `ne` means `value` is non-zero; an `i128` is
    /// non-zero if either half is.
    fn test_value(&mut self, value: Value) {
        if self.ty(value) == Type::I128 {
            let lo = self.use_reg(value, S0);
            let hi = self.use_reg_hi(value, S1);
            self.mach(
                "orr",
                [
                    (Reg::x(S0)).into(),
                    (Reg::x(lo)).into(),
                    (Reg::x(hi)).into(),
                ],
            );
            self.mach("cmp", [(Reg::x(S0)).into(), Arg::imm(0)]);
        } else {
            let c = self.use_reg(value, S0);
            self.test_nonzero(c, self.ty(value));
        }
    }

    /// [`Self::use_reg`] for floats: the FP register holding `value`.
    fn use_freg(&mut self, value: Value, scratch: u8) -> u8 {
        match self.loc(value) {
            Loc::FReg(r) => r,
            Loc::Stack(s) => {
                self.spill(false, true, scratch, s);
                scratch
            }
            Loc::Reg(_) | Loc::Remat(_) => unreachable!("{value} is not a float"),
        }
    }

    /// The register to compute `result` into: its own, or x16 if it is
    /// spilled (or an alias, whose value is never read).
    fn def_reg(&self, result: Option<Value>) -> u8 {
        let value = result.expect("instruction has a result");
        match self.defined(value) {
            Some(Loc::Reg(r)) => {
                debug_assert!(
                    self.frame_saves(Loc::Reg(r)),
                    "the frame does not save x{r}"
                );
                r
            }
            Some(Loc::Remat(_)) => unreachable!("a lowered instruction cannot define a recipe"),
            _ => S0,
        }
    }

    /// [`Self::def_reg`] for floats: the result's FP register, or v16.
    fn def_freg(&self, result: Option<Value>) -> u8 {
        let value = result.expect("instruction has a result");
        match self.defined(value) {
            Some(Loc::FReg(r)) => {
                debug_assert!(
                    self.frame_saves(Loc::FReg(r)),
                    "the frame does not save v{r}"
                );
                r
            }
            Some(Loc::Remat(_)) => unreachable!("a float instruction cannot define a recipe"),
            _ => FS0,
        }
    }

    /// Stores a spilled result computed into `reg` by [`Self::def_reg`] or
    /// [`Self::def_freg`].
    fn def_done(&mut self, result: Option<Value>, reg: u8) {
        let Some(value) = result else { return };
        match self.defined(value) {
            Some(Loc::Stack(s)) => {
                self.spill(
                    true,
                    self.func.value_type(value).is_float()
                        || self.func.value_type(value).is_vector(),
                    reg,
                    s,
                );
            }
            Some(Loc::Remat(_)) => unreachable!("a lowered instruction cannot define a recipe"),
            _ => {}
        }
    }

    /// The frame-relative location of spill slot `index`.
    fn slot(&self, index: u32) -> Address {
        Address::offset(self.base, self.spill_offset(index))
    }

    fn spill_offset(&self, index: u32) -> usize {
        self.spill_base + 8 * index as usize
    }

    fn spill_address(&mut self, index: u32) -> Address {
        let offset = self.spill_offset(index);
        if offset > MAX_SLOT_OFFSET {
            self.address(Loc::Reg(FAR_SPILL), self.base, offset);
            Address::base(Reg::x(FAR_SPILL))
        } else {
            self.slot(index)
        }
    }

    fn write_loc_name<W: Write + ?Sized>(&self, out: &mut W, loc: Loc) {
        match loc {
            Loc::Reg(r) => crate::text::write_class(out, 'x', r.into()),
            Loc::FReg(r) => crate::text::write_class(out, 'd', r.into()),
            Loc::Stack(s) => self.slot(s).write_to(out),
            Loc::Remat(value) => {
                crate::text::write_decimal(out, "remat(v", value.index() as i128).unwrap();
                out.write_str(")")
            }
        }
        .unwrap();
    }

    /// The label of `block`.
    fn block_name(&self, block: Block) -> Name<'a> {
        Name::Block(self.local_prefix(), &self.func.name, block)
    }

    fn conditional(&mut self, condition: &str, target: Name<'_>) {
        self.out
            .conditional(native::condition(condition) as u8, target);
    }
    fn brif_branch(&mut self, test: &BrifTest, truth: bool, target: Name<'_>) {
        match *test {
            BrifTest::Flags(condition) => {
                self.conditional(
                    if truth {
                        invert_cond(condition)
                    } else {
                        condition
                    },
                    target,
                );
            }
            BrifTest::Zero(register) => self.compare_branch(register, truth, target),
            BrifTest::Nonzero(register) => self.compare_branch(register, !truth, target),
            BrifTest::Bit { register, bit, set } => {
                self.bit_branches = true;
                self.out
                    .test_bit_branch(register, bit, truth == set, target);
            }
        }
    }
    fn compare_branch(&mut self, r: Reg, nonzero: bool, target: Name<'_>) {
        self.out
            .compare_branch(r.number as u8, r.bits() == 64, nonzero, target);
    }
    fn atomic<const N: usize>(&mut self, root: &str, order: &str, ty: Type, args: [Arg; N]) {
        let width = width_suffix(ty);
        if self.out.structured() {
            let i = native::atomic(root, order, width, &args);
            self.out.native(|| i, |_| unreachable!());
        } else {
            write!(self.out, "\t{root}{order}{width}\t").unwrap();
            for (i, arg) in args.iter().enumerate() {
                if i > 0 {
                    self.out.push_str(", ");
                }
                write!(self.out, "{arg}").unwrap();
            }
            self.out.push_str("\n");
        }
    }

    fn mach<const N: usize>(&mut self, op: &str, args: [Arg; N]) {
        if outline_sequences::mnemonic(op) && self.sequence_recorder().is_some() {
            let at = self.out.position();
            let instruction = native::lower(op, &args);
            self.out.native(
                || instruction.clone(),
                |out| native::write_operation(out, op, &args),
            );
            self.record_sequence(at, &instruction);
        } else {
            self.out.machine(op, &args);
        }
    }

    fn native<const N: usize>(
        &mut self,
        opcode: Opcode,
        fields: [(FieldId, u32); N],
        text: impl FnOnce(&mut crate::text::Text) -> std::fmt::Result,
    ) {
        if self.sequence_recorder().is_some() && outline_sequences::opcode(opcode) {
            let start = self.out.position();
            let instruction = native::instruction(opcode, fields);
            self.out.native(|| instruction.clone(), text);
            self.record_sequence(start, &instruction);
        } else {
            self.out
                .native(|| native::instruction(opcode, fields), text);
        }
    }

    fn sequence_recorder(&mut self) -> Option<&mut outline_sequences::Recorder> {
        self.call_setup.as_mut()?.sequences.as_mut()
    }

    /// The condition of an `i128` compare.
    fn wide_compare(&self, inst: Inst) -> Option<IntCC> {
        match *self.func.inst_data(inst) {
            InstData::Icmp { cond, args } if self.ty(args[0]) == Type::I128 => Some(cond),
            _ => None,
        }
    }

    // These fused branches read NZCV set by an earlier IR instruction.
    fn branch_flags_producer(&self, branch: Inst) -> Option<Inst> {
        if let Some(&(producer, _)) = self.selection.overflow_branches.get(&branch) {
            return Some(producer);
        }
        let InstData::Brif { cond, .. } = *self.func.inst_data(branch) else {
            return None;
        };
        let condition = self.func.resolve(cond);
        if self.fused_compares.contains(&condition)
            && let ValueDef::Result(producer, _) = self.func.value_def(condition)
            && (matches!(self.func.inst_data(producer), InstData::AtomicCas { .. })
                || self.wide_compare(producer).is_some())
        {
            return Some(producer);
        }
        None
    }

    fn record_sequence(&mut self, start: usize, instruction: &keel_asm_ir::Instruction) {
        let end = self.out.position();
        if let Some(recorder) = self.sequence_recorder() {
            recorder.record(start, end, instruction);
        }
    }

    fn spill(&mut self, store: bool, float: bool, register: u8, slot: u32) {
        crate::backend_profile::count(if store {
            crate::backend_profile::Counter::SpillStores
        } else {
            crate::backend_profile::Counter::Reloads
        });
        if float && let Some(&bytes) = self.vector_spills.get(&slot) {
            self.vector_spill(store, register, slot, bytes);
            return;
        }
        let offset = self.spill_offset(slot);
        if offset > MAX_SLOT_OFFSET {
            let address = self.spill_address(slot);
            let reg = Reg::scalar(if float { 'd' } else { 'x' }, register);
            self.mach(
                if store { "str" } else { "ldr" },
                [reg.into(), address.into()],
            );
            return;
        }
        let opcode = match (store, float) {
            (false, false) => Opcode::LDR_64_ldst_pos,
            (false, true) => Opcode::LDR_D_ldst_pos,
            (true, false) => Opcode::STR_64_ldst_pos,
            (true, true) => Opcode::STR_D_ldst_pos,
        };
        let base = self.base;
        let at = self.spill_tails.is_some().then(|| self.out.position());
        self.native(
            opcode,
            [
                (FieldId::Rt, register.into()),
                (FieldId::Rn, if base == "sp" { 31 } else { 19 }),
                (FieldId::imm12, (offset / 8) as u32),
            ],
            |out| {
                native::write_pieces(
                    out,
                    &[
                        Text(if store { "str\t" } else { "ldr\t" }),
                        Class(if float { 'd' } else { 'x' }, register),
                        Text(", ["),
                        Text(base),
                        Text(", #"),
                        Number(offset as i128),
                        Text("]"),
                    ],
                )
            },
        );
        if let Some(start) = at
            && !float
            && let Some(tails) = &mut self.spill_tails
        {
            tails.transfer(start..self.out.position(), store, register, slot);
        }
    }

    fn move_gp(&mut self, d: u8, n: u8, is64: bool) {
        self.native(
            if is64 {
                Opcode::ORR_64_log_shift
            } else {
                Opcode::ORR_32_log_shift
            },
            [
                (FieldId::Rd, d.into()),
                (FieldId::Rn, 31),
                (FieldId::Rm, n.into()),
                (FieldId::shift, 0),
                (FieldId::imm6, 0),
            ],
            |out| {
                write!(
                    out,
                    "mov\t{}{d}, {}{n}",
                    if is64 { 'x' } else { 'w' },
                    if is64 { 'x' } else { 'w' }
                )
            },
        );
    }
}

/// A function's language-specific data area (LSDA), the table its
/// personality reads while unwinding, in the format of GCC's
/// `__gcc_except_tab`:
///
/// - a **call-site table**: for every range of code that can throw, the
///   landing pad to enter and the first action. It must cover every call,
///   so the gaps between invokes are listed with no landing pad, meaning
///   "keep unwinding" (a call missing from the table terminates).
/// - an **action table**: per landing pad, a chain of records (filter,
///   offset to the next). A filter `n > 0` catches the type in entry `n`
///   of the type table, and 0 is a cleanup. The personality enters the
///   pad with the first matching filter as the selector.
/// - a **type table** of typeinfo pointers, indexed backwards from its
///   end; a null entry catches everything.
#[derive(Default)]
struct ExceptionTable {
    /// Typeinfos in the type table, in order of first appearance; `None`
    /// catches any exception.
    types: Vec<Option<DataRef>>,
    /// Typeinfo names, for the type table.
    type_names: Vec<String>,
    /// The action table, as single-byte filter and next fields.
    actions: Vec<i8>,
    /// Each landing pad's first action, 1-based (0: cleanup only).
    pad_actions: HashMap<Block, u32>,
    /// Each invoke's call: its label prefix, the label the unwinder enters
    /// and its landing pad's block, in code order. The label is the pad's
    /// own unless the unwind edge copies arguments first.
    sites: Vec<(String, String, Block)>,
    /// The invokes whose unwind edge copies arguments, each with the label
    /// of the copies. They follow the function's last block.
    stubs: Vec<(String, Inst)>,
}

impl ExceptionTable {
    fn new(func: &Function) -> Result<Self, String> {
        let mut table = ExceptionTable {
            types: Vec::new(),
            type_names: Vec::new(),
            actions: Vec::new(),
            pad_actions: HashMap::default(),
            sites: Vec::new(),
            stubs: Vec::new(),
        };
        for (block, inst) in func.layout_insts() {
            let InstData::LandingPad { clauses } = func.inst_data(inst) else {
                continue;
            };
            if clauses == &[Clause::Cleanup] {
                table.pad_actions.insert(block, 0);
                continue;
            }
            let first = table.actions.len() as u32 + 1;
            table.pad_actions.insert(block, first);
            for (i, clause) in clauses.iter().enumerate() {
                let filter = match *clause {
                    Clause::Catch(typeinfo) => {
                        if !table.types.contains(&typeinfo) {
                            table.types.push(typeinfo);
                            let name = typeinfo.map_or(String::new(), |t| {
                                func.symbol_name(keel_ir::Symbol::Data(t)).to_string()
                            });
                            table.type_names.push(name);
                        }
                        table.type_index(typeinfo)
                    }
                    Clause::Cleanup => 0,
                };
                // Both fields are SLEB128, one byte while they are below
                // 64; the next record follows directly, one byte on.
                if filter >= 64 {
                    return Err("more than 63 caught types in one function".into());
                }
                table.actions.push(filter as i8);
                table
                    .actions
                    .push(if i + 1 < clauses.len() { 1 } else { 0 });
            }
        }
        // The type table is complete only after all landing pads, including
        // those later in layout than the query, have been visited.
        for (_, inst) in func.layout_insts() {
            if let InstData::EhTypeid { typeinfo } = func.inst_data(inst)
                && !table.types.contains(&Some(*typeinfo))
            {
                return Err(format!(
                    "@{} is not caught by any landing pad in this function",
                    func.symbol_name(keel_ir::Symbol::Data(*typeinfo))
                ));
            }
        }
        Ok(table)
    }

    /// The selector for `typeinfo`: its 1-based type table index.
    fn type_index(&self, typeinfo: Option<DataRef>) -> u64 {
        let i = self.types.iter().position(|&t| t == typeinfo);
        i.expect("a caught type") as u64 + 1
    }

    /// Emits the LSDA after the function `name`, and returns to `__text`.
    fn emit<T: Sink>(&self, out: &mut T, name: &str) {
        let l = |what: &str| format!("L{name}_{what}");
        let begin = l("begin");
        out.section("__TEXT", "__gcc_except_tab", SectionKind::Data);
        out.align(2);
        out.label(format!("GCC_except_table_{name}"));
        out.label(l("lsda"));
        out.number(1, 255);
        if self.types.is_empty() {
            out.number(1, 255);
        } else {
            out.number(1, 155);
            out.leb(false, Expression::difference(l("ttbase"), l("ttref")));
            out.label(l("ttref"));
        }
        out.number(1, 1);
        out.leb(false, Expression::difference(l("cst_end"), l("cst_begin")));
        out.label(l("cst_begin"));
        let entry = |out: &mut T, from: &str, to: &str, pad: Option<(&str, u32)>| {
            out.leb(false, Expression::difference(from, &begin));
            out.leb(false, Expression::difference(to, from));
            if let Some((pad, action)) = pad {
                out.leb(false, Expression::difference(pad, &begin));
                out.leb(false, Expression::constant(i128::from(action)));
            } else {
                out.bytes(&[0, 0]);
            }
        };
        let mut covered = begin.clone();
        for (site, pad, block) in &self.sites {
            let (from, to) = (format!("{site}_begin"), format!("{site}_end"));
            entry(out, &covered, &from, None);
            let action = self.pad_actions.get(block).copied().unwrap_or(0);
            entry(out, &from, &to, Some((pad, action)));
            covered = to;
        }
        entry(out, &covered, &l("end"), None);
        out.label(l("cst_end"));
        out.bytes(&self.actions.iter().map(|&b| b as u8).collect::<Vec<_>>());
        if !self.types.is_empty() {
            out.align(2);
            for (i, name) in self.type_names.iter().enumerate().rev() {
                if name.is_empty() {
                    out.number(4, 0);
                } else {
                    let here = l(&format!("tt{i}"));
                    out.label(here.clone());
                    out.directive(Directive::Integer {
                        width: 4,
                        expression: Expression::difference(["_", name].concat(), here),
                        got: true,
                    });
                }
            }
            out.label(l("ttbase"));
        }
        out.section("__TEXT", "__text", SectionKind::Data);
    }
}

/// Rejects calls the C convention support cannot make yet. `external`
/// callees may be C code relying on the full ABI.
/// `what` describes the call, only when reporting an error.
fn check_call_signature(
    what: impl Fn() -> String,
    sig: &Signature,
    external: bool,
) -> Result<(), String> {
    let (CallConv::C | CallConv::Fast) = sig.cc;
    if sig.returns.len() > 1 {
        abi::multi_result_locs(sig).map_err(|e| format!("{}: {e}", what()))?;
    }
    // The Apple ABI has the caller extend narrow arguments to 32 bits by C
    // signedness. Keel functions do not rely on it, but external ones may,
    // so their signatures must say which.
    if external
        && sig.cc == CallConv::C
        && sig
            .params
            .iter()
            .any(|p| matches!(p.ty, Type::I8 | Type::I16) && p.ext == ArgExt::None)
    {
        return Err(format!(
            "{}: i8/i16 arguments to external code need `sext` or `uext`",
            what()
        ));
    }
    Ok(())
}

/// Checks the declarations `func` still uses. Inlining leaves the ones whose
/// calls it removed, and those may name functions that no longer exist.
fn check_callees(
    func: &Function,
    symbols: &crate::symbols::Symbols<'_>,
    linux: bool,
) -> Result<(), String> {
    for (id, callee) in func.callees() {
        let checked = check_call_signature(
            || format!("call to @{}", callee.name),
            &callee.sig,
            !linux && symbols.is_external(&callee.name),
        );
        if checked.is_err()
            && func
                .layout_insts()
                .any(|(_, inst)| func.inst_data(inst).func_ref() == Some(id))
        {
            return checked;
        }
    }
    Ok(())
}

/// The convention's view of a function's own parameters.
fn param_kinds(params: &[AbiParam]) -> Vec<ArgKind<'_>> {
    params
        .iter()
        .map(|p| ArgKind::of(p.ty, &p.purpose))
        .collect()
}

/// The convention's view of a call's arguments: the parameters `params`,
/// then any variadic arguments by their types.
fn arg_kinds<'s>(func: &Function, params: &'s [AbiParam], args: &[Value]) -> Vec<ArgKind<'s>> {
    (args.iter().enumerate())
        .map(|(i, &arg)| arg_kind(func, params, i, arg))
        .collect()
}

/// How argument `i`, `arg`, of a call with `params` crosses it.
fn arg_kind<'s>(func: &Function, params: &'s [AbiParam], i: usize, arg: Value) -> ArgKind<'s> {
    match params.get(i) {
        Some(p) => ArgKind::of(p.ty, &p.purpose),
        None => ArgKind::Value(func.value_type(func.resolve(arg))),
    }
}

/// Picks a register for each operand of `asm`, outputs then inputs, from
/// [`ASM_REGS`] and [`ASM_FREGS`]: the named ones, then the first free one
/// for each other operand, so no two operands share a register unless
/// tied (or an input names an output's register: it is read before the
/// output is written). A constant gets none.
fn asm_regs(
    func: &Function,
    asm: &InlineAsm,
    args: &[Value],
) -> Result<Vec<Option<PhysReg>>, String> {
    if asm
        .outputs
        .iter()
        .map(|(o, _)| o)
        .chain(&asm.inputs)
        .any(|o| matches!(o, AsmOperand::Fixed(r) if r.arch != keel_ir::AsmArch::Aarch64))
        || asm
            .clobbers
            .iter()
            .any(|c| matches!(c, AsmClobber::Reg(r) if r.arch != keel_ir::AsmArch::Aarch64))
    {
        return Err("x86 register in AArch64 inline assembly".into());
    }
    let n_out = asm.outputs.len();
    let operands: Vec<AsmOperand> = (asm.outputs.iter().map(|&(op, _)| op))
        .chain(asm.inputs.iter().copied())
        .collect();
    let clobbered: Vec<PhysReg> = (asm.clobbers.iter())
        .filter_map(|c| match *c {
            AsmClobber::Reg(r) => Some(r),
            _ => None,
        })
        .collect();
    let mut taken = clobbered.clone();
    let mut regs = vec![None; operands.len()];
    for (i, &op) in operands.iter().enumerate() {
        let AsmOperand::Fixed(r) = op else { continue };
        let pool: &[u8] = if r.float { &ASM_FREGS } else { &ASM_REGS };
        if !pool.contains(&r.num) {
            return Err(format!(
                "operand {i} names {r}, but asm operands can only be in x0–x8, x16, x17, v0–v7 and v16–v18"
            ));
        }
        if clobbered.contains(&r) {
            return Err(format!("{r} is both an operand and clobbered"));
        }
        if i < n_out && regs[..i].contains(&Some(r)) {
            return Err(format!("{r} is named by two outputs"));
        }
        regs[i] = Some(r);
        taken.push(r);
    }
    for (i, &op) in operands.iter().enumerate() {
        let float = match op {
            AsmOperand::RegImm
            | AsmOperand::RegSignedImm32
            | AsmOperand::RegShiftImm5
            | AsmOperand::PortImm8
            | AsmOperand::StackPointer
            | AsmOperand::Flag(_) => {
                return Err("x86 constraint in AArch64 inline assembly".into());
            }
            AsmOperand::Reg | AsmOperand::Mem => false,
            AsmOperand::MemWrite | AsmOperand::MemReadWrite => {
                return Err("memory output operands require the x86 backend".into());
            }
            AsmOperand::FloatReg => true,
            AsmOperand::Tied(out) => {
                regs[i] = regs[out as usize];
                continue;
            }
            AsmOperand::Fixed(_) | AsmOperand::Imm | AsmOperand::NumericImm => continue,
        };
        let pool: &[u8] = if float { &ASM_FREGS } else { &ASM_REGS };
        let r = (pool.iter())
            .map(|&num| PhysReg {
                arch: keel_ir::AsmArch::Aarch64,
                float,
                num,
            })
            .find(|r| !taken.contains(r))
            .ok_or("too many asm operands for the free registers")?;
        regs[i] = Some(r);
        taken.push(r);
    }
    for (i, &r) in regs.iter().enumerate().skip(n_out) {
        let Some(r) = r else { continue };
        for &out in &asm.early_clobbers {
            if regs[out as usize] == Some(r) && asm.inputs[i - n_out] != AsmOperand::Tied(out) {
                return Err(format!("{r} input overlaps an early-clobber output"));
            }
        }
        for j in n_out..i {
            if regs[j] == Some(r)
                && !keel_ir::asm::same_register_input(func, args[j - n_out], args[i - n_out])
            {
                return Err(format!("{r} has conflicting or unproven inputs"));
            }
        }
    }
    Ok(regs)
}

/// Operand copies and rendered text validated before allocation/emission.
struct AsmPlan {
    passthrough: bool,
    initializers: Vec<(PhysReg, usize)>,
    outputs: Vec<(usize, PhysReg)>,
    gprs: u16,
    text: String,
}

impl AsmPlan {
    fn new(func: &Function, asm: &InlineAsm, args: &[Value]) -> Result<Self, String> {
        let regs = asm_regs(func, asm, args)?;
        let text = asm_text(func, asm, args, &regs)?;
        // A single generic inout in an empty template or one plain comment
        // only carries its input through the compiler barrier. Keep the asm
        // in the IR and validate its modifiers before bypassing staging.
        let body = text.trim();
        let passthrough = matches!(
            asm.outputs.as_slice(),
            [(AsmOperand::Reg | AsmOperand::FloatReg, _)]
        ) && asm.inputs == [AsmOperand::Tied(0)]
            && !asm.clobbers.iter().any(|c| matches!(c, AsmClobber::Reg(_)))
            && (body.is_empty()
                || body
                    .strip_prefix("/*")
                    .and_then(|s| s.strip_suffix("*/"))
                    .is_some_and(|s| {
                        s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b' ' | b'\t' | b'_'))
                    }));
        if passthrough {
            return Ok(Self {
                passthrough,
                initializers: Vec::new(),
                outputs: Vec::new(),
                gprs: 0,
                text,
            });
        }
        let n_out = asm.outputs.len();
        let mut initializers =
            lowering::asm_initializers(func, args, &regs[n_out..], |_, _, _| Ok(()))?;
        // Vector spill addresses use x17. Stage SIMD inputs first and capture
        // GPR outputs first, before vector copies can overwrite that scratch.
        initializers.sort_by_key(|(r, _)| !r.float);
        let mut outputs: Vec<_> = regs[..n_out]
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.map(|r| (i, r)))
            .collect();
        outputs.sort_by_key(|(_, r)| r.float);
        let named = initializers
            .iter()
            .map(|&(r, _)| r)
            .chain(outputs.iter().map(|&(_, r)| r))
            .chain(asm.clobbers.iter().filter_map(|c| match *c {
                AsmClobber::Reg(r) => Some(r),
                _ => None,
            }));
        let gprs = named.filter(|r| !r.float).fold(0, |mask, r| {
            mask | 1u16.checked_shl(r.num.into()).unwrap_or(0)
        });
        Ok(Self {
            passthrough,
            initializers,
            outputs,
            gprs,
            text,
        })
    }

    /// The registers x0 to x15 that the assembly and its operands name.
    fn gprs(&self) -> u16 {
        self.gprs
    }
}

fn asm_loc(r: PhysReg) -> Loc {
    if r.float {
        Loc::FReg(r.num)
    } else {
        Loc::Reg(r.num)
    }
}

/// `asm`'s template with its operands substituted. `%N` is operand N:
/// a register named for its type (`x0` or `w0`, `d0` or `s0`), `[x0]` for
/// memory, or the number for a constant. A modifier picks another view of
/// a register (`%w0`, `%x0`; `%s0`, `%d0`, `%q0`, `%h0`, `%b0`, `%v0`), and `%c0`
/// is a constant; `%%` is `%`. `%[N]` (also `%c[N]`, etc.) delimits a number
/// when literal digits follow the reference.
fn asm_text(
    func: &Function,
    asm: &InlineAsm,
    args: &[Value],
    regs: &[Option<PhysReg>],
) -> Result<String, String> {
    let n_out = asm.outputs.len();
    lowering::asm_template(&asm.template, regs.len(), None, |out, n, modifier| {
        let (op, ty) = if n < n_out {
            asm.outputs[n]
        } else {
            let arg = func.resolve(args[n - n_out]);
            (asm.inputs[n - n_out], func.value_type(arg))
        };
        let bad = || {
            let shown = modifier.map_or(String::new(), String::from);
            format!("`%{shown}{n}` does not fit operand {n} (`{op}`)")
        };
        match (op, regs[n], modifier) {
            (AsmOperand::Imm | AsmOperand::NumericImm, _, None | Some('c')) => {
                let ValueDef::Result(def, _) = func.value_def(func.resolve(args[n - n_out])) else {
                    return Err("AArch64 asm immediate requires an iconst".into());
                };
                let InstData::Iconst { imm, .. } = func.inst_data(def) else {
                    return Err("AArch64 asm immediate requires an iconst".into());
                };
                write!(out, "{imm}").unwrap();
            }
            (AsmOperand::Mem, Some(r), None) => write!(out, "[x{}]", r.num).unwrap(),
            (AsmOperand::Imm | AsmOperand::NumericImm | AsmOperand::Mem, _, _) => return Err(bad()),
            (_, Some(r), None) if r.float => write!(out, "{}", freg(r.num, ty)).unwrap(),
            (_, Some(r), None) => write!(out, "{}", reg(r.num, ty)).unwrap(),
            (_, Some(r), Some(m @ ('s' | 'd' | 'q' | 'h' | 'b' | 'v'))) if r.float => {
                write!(out, "{m}{}", r.num).unwrap()
            }
            (_, Some(r), Some(m @ ('w' | 'x'))) if !r.float => write!(out, "{m}{}", r.num).unwrap(),
            _ => return Err(bad()),
        }
        Ok(())
    })
}

/// The register number of an argument register.
/// Load and store mnemonics for a piece of `size` bytes.
fn piece_ops(size: u64) -> (&'static str, &'static str) {
    match size {
        1 => ("ldrb", "strb"),
        2 => ("ldrh", "strh"),
        _ => ("ldr", "str"),
    }
}

/// Where a single return value of type `ty` goes: x0 or v0.
fn return_loc(ty: Type) -> Loc {
    if ty.is_float() || ty.is_vector() {
        Loc::FReg(0)
    } else {
        Loc::Reg(0)
    }
}

/// `w<n>` for types up to 32 bits, `x<n>` otherwise.
fn reg(n: u8, ty: Type) -> Reg {
    if fits_w(ty) { Reg::w(n) } else { Reg::x(n) }
}

/// Whether a `ty` value is held in a W register: types up to 32 bits.
fn fits_w(ty: Type) -> bool {
    ty.bytes().is_some_and(|bytes| bytes <= 4)
}

/// `s<n>` for f32, `d<n>` for f64, `q<n>` for vectors.
fn freg(n: u8, ty: Type) -> Reg {
    match ty {
        Type::Vector(v) if v.bytes() == 8 => Reg::d(n),
        Type::Vector(_) => Reg::q(n),
        Type::F16 | Type::BF16 => Reg::scalar('h', n),
        Type::F32 => Reg::s(n),
        _ => Reg::d(n),
    }
}

/// The suffix sizing a load, store or atomic to `ty`: `b`, `h` or none.
fn width_suffix(ty: Type) -> &'static str {
    match ty {
        Type::I8 => "b",
        Type::I16 => "h",
        _ => "",
    }
}

/// The suffix giving an LSE atomic its ordering: `a`cquire and/or
/// re`l`ease.
fn ordering_suffix(ordering: Ordering) -> &'static str {
    match ordering {
        Ordering::Relaxed => "",
        Ordering::Acquire => "a",
        Ordering::Release => "l",
        Ordering::AcqRel | Ordering::SeqCst => "al",
    }
}

fn is_narrow(ty: Type) -> bool {
    narrow_bits(ty).is_some()
}

fn is_signed(cond: IntCC) -> bool {
    matches!(cond, IntCC::Slt | IntCC::Sle | IntCC::Sgt | IntCC::Sge)
}

/// The constant `k` with its upper bits filled as a sign or zero extension
/// from a narrow `ty` would.
fn extended_constant(ty: Type, k: i64, signed: bool) -> i64 {
    match (ty, signed) {
        (Type::I8, false) => i64::from(k as u8),
        (Type::I8, true) => i64::from(k as i8),
        (Type::I16, false) => i64::from(k as u16),
        (Type::I16, true) => i64::from(k as i16),
        _ => k,
    }
}

fn narrow_target(linux: bool) -> crate::fold::NarrowTarget {
    if linux {
        crate::fold::NarrowTarget::Aarch64Linux
    } else {
        crate::fold::NarrowTarget::Aarch64Darwin
    }
}

fn narrow_bits(ty: Type) -> Option<u32> {
    match ty {
        Type::I8 => Some(8),
        Type::I16 => Some(16),
        _ => None,
    }
}

/// The most negative value of `ty`, sign-extended to the register width.
fn min_value(ty: Type) -> u64 {
    match ty {
        Type::I8 => i8::MIN as i32 as u32 as u64,
        Type::I16 => i16::MIN as i32 as u32 as u64,
        Type::I32 => i32::MIN as u32 as u64,
        _ => i64::MIN as u64,
    }
}

fn cond_code(cond: IntCC) -> &'static str {
    match cond {
        IntCC::Eq => "eq",
        IntCC::Ne => "ne",
        IntCC::Slt => "lt",
        IntCC::Sle => "le",
        IntCC::Sgt => "gt",
        IntCC::Sge => "ge",
        IntCC::Ult => "lo",
        IntCC::Ule => "ls",
        IntCC::Ugt => "hi",
        IntCC::Uge => "hs",
    }
}

/// Condition codes after `fcmp`, which sets N for less, Z for equal, C for
/// greater or equal *or unordered*, and V only for unordered. `lt` would also
/// be true when unordered, so less-than tests N (`mi`) and less-or-equal
/// tests "C clear or Z set" (`ls`).
fn float_cond_code(cond: FloatCC) -> &'static str {
    match cond {
        FloatCC::Eq => "eq",
        FloatCC::Ne => "ne",
        FloatCC::Lt => "mi",
        FloatCC::Le => "ls",
        FloatCC::Gt => "gt",
        FloatCC::Ge => "ge",
        FloatCC::Ord => "vc",
        FloatCC::Uno => "vs",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wraps to `width` bits, signed.
    fn wrap(width: u32, x: i128) -> i128 {
        let unused = 128 - width;
        x << unused >> unused
    }

    /// Prepare the multiply sequence once per divisor; powers of two only shift.
    fn signed_plan(width: u32, d: i64) -> Option<(u64, u32)> {
        (!d.unsigned_abs().is_power_of_two()).then(|| signed_reciprocal(width, d))
    }

    /// The emitted signed sequence in `width`-bit arithmetic.
    fn signed_quotient(width: u32, n: i128, d: i64, plan: Option<(u64, u32)>) -> i128 {
        let ad = d.unsigned_abs();
        if ad.is_power_of_two() {
            let k = ad.trailing_zeros();
            let mask = (1i128 << width) - 1;
            // asr by width - 1, then lsr by width - k, then add.
            let sign = (n >> (width - 1)) & mask;
            let t = wrap(width, n + (sign >> (width - k)));
            let q = t >> k;
            return if d > 0 { q } else { wrap(width, -q) };
        }
        let (m, shift) = plan.expect("non-power-of-two divisor has a reciprocal plan");
        let m = wrap(width, i128::from(m));
        let mut hi = (n * m) >> width;
        if d > 0 && m < 0 {
            hi = wrap(width, hi + n);
        } else if d < 0 && m > 0 {
            hi = wrap(width, hi - n);
        }
        let q = hi >> shift;
        q + i128::from(q < 0)
    }

    /// The emitted unsigned sequence, both the 64-bit averaging and the
    /// 32-bit wide-sum forms.
    fn unsigned_quotient(
        width: u32,
        n: u128,
        r: &crate::integer_division::UnsignedReciprocal,
    ) -> u128 {
        let hi = (n * u128::from(r.multiplier)) >> width;
        if !r.add {
            return hi >> r.shift;
        }
        let averaged = (hi + ((n - hi) >> 1)) >> r.shift;
        assert_eq!(averaged, (hi + n) >> (r.shift + 1));
        averaged
    }

    fn signed_divisors(width: u32) -> impl Iterator<Item = i64> {
        let half = 1i64 << (width - 1);
        (-half..half).filter(|d| !matches!(d, -1..=1))
    }

    #[test]
    fn signed_reciprocals_are_exact_for_small_widths() {
        for width in 3..=10 {
            let half = 1i128 << (width - 1);
            for d in signed_divisors(width) {
                let plan = signed_plan(width, d);
                for n in -half..half {
                    assert_eq!(
                        signed_quotient(width, n, d, plan),
                        n / i128::from(d),
                        "w={width} n={n} d={d}"
                    );
                }
            }
        }
    }

    #[test]
    fn unsigned_reciprocals_are_exact_for_small_widths() {
        for width in 3..=10 {
            for d in 3..1u64 << width {
                if d.is_power_of_two() {
                    continue;
                }
                let plan = unsigned_reciprocal(width, d);
                for n in 0..1u128 << width {
                    assert_eq!(unsigned_quotient(width, n, &plan), n / u128::from(d));
                }
            }
        }
    }

    /// i8 and i16 divide as i32 on extended values: every divisor, with all
    /// i8 dividends and a spread of i16 ones.
    #[test]
    fn narrow_divisions_through_32_bit_reciprocals() {
        for width in [8u32, 16] {
            let half = 1i64 << (width - 1);
            let dividends: Vec<i128> = if width == 8 {
                (-half..half).map(i128::from).collect()
            } else {
                (-half..half)
                    .step_by(97)
                    .chain([-half, -half + 1, -1, 0, 1, half - 1])
                    .map(i128::from)
                    .collect()
            };
            for d in signed_divisors(width) {
                let plan = signed_plan(32, d);
                let ud = (d as u64) & ((1 << width) - 1);
                let unsigned_plan =
                    (ud > 2 && !ud.is_power_of_two()).then(|| unsigned_reciprocal(32, ud));
                for &n in &dividends {
                    assert_eq!(
                        signed_quotient(32, n, d, plan),
                        n / i128::from(d),
                        "n={n} d={d}"
                    );
                    let un = (n as u128) & ((1 << width) - 1);
                    if let Some(plan) = &unsigned_plan {
                        assert_eq!(unsigned_quotient(32, un, plan), un / u128::from(ud));
                    }
                }
            }
        }
    }

    #[test]
    fn wide_reciprocals_at_quotient_boundaries() {
        let mut random = 0x9e37_79b9_7f4a_7c15u64;
        for width in [32u32, 64] {
            let half = 1i128 << (width - 1);
            let mask = (1u128 << width) - 1;
            for i in 0..20_000u64 {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let raw = match i {
                    0..=200 => i as i128 - 100,
                    201 => half - 1,
                    202 => -half,
                    203 => -half + 1,
                    204 => half / 3,
                    _ => wrap(width, i128::from(random >> (i % 61))),
                };
                let d = wrap(width, raw);
                if (-1..=1).contains(&d) {
                    continue;
                }
                let d = d as i64;
                let ad = i128::from(d.unsigned_abs());
                let boundary = (half - 1) / ad * ad;
                let r = wrap(width, i128::from(random.rotate_left(17)));
                let plan = signed_plan(width, d);
                for n in [
                    -half,
                    -half + 1,
                    -boundary,
                    -boundary - 1,
                    -1,
                    0,
                    1,
                    ad - 1,
                    ad,
                    boundary - 1,
                    boundary,
                    half - 1,
                    r,
                ] {
                    let n = wrap(width, n);
                    assert_eq!(
                        signed_quotient(width, n, d, plan),
                        n / i128::from(d),
                        "w={width} n={n} d={d}"
                    );
                }
                let ud = (d as u64) & mask as u64;
                if ud > 2 && !ud.is_power_of_two() {
                    let ubound = mask / u128::from(ud) * u128::from(ud);
                    let plan = unsigned_reciprocal(width, ud);
                    for n in [
                        0,
                        1,
                        u128::from(ud) - 1,
                        u128::from(ud),
                        ubound - 1,
                        ubound,
                        mask,
                        r as u128 & mask,
                    ] {
                        assert_eq!(
                            unsigned_quotient(width, n, &plan),
                            n / u128::from(ud),
                            "w={width} n={n} d={ud}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn known_reciprocals() {
        assert_eq!(signed_reciprocal(32, 3), (0x5555_5556, 0));
        assert_eq!(signed_reciprocal(32, -5), (0x9999_9999, 1));
        assert_eq!(signed_reciprocal(32, 7), (0x9249_2493, 2));
        assert_eq!(signed_reciprocal(64, 3), (0x5555_5555_5555_5556, 0));
    }

    #[test]
    fn frame_size_limit_accounts_for_saved_register_pairs() {
        // MAX_FRAME_SIZE bytes of local slot plus a live value across a call
        // (saving x19 -> +16 bytes) exceeds 16 MiB total and must error cleanly.
        let source = format!(
            "decl @callee(i64) -> i64
func @too_big_with_saves(i64) -> i64 {{
 ss0 = stack_slot {MAX_FRAME_SIZE}, align 16
block0(v0: i64):
 v1 = stack_addr ss0
 store v0, v1
 v2 = call @callee(v0)
 v3 = iadd v2, v0
 return v3
}}"
        );
        let module = keel_ir::parse(&source).unwrap();
        let err = compile(&module).unwrap_err();
        assert!(err.message.contains("is too large"), "{err:?}");

        // Without saved registers the largest encodable size is valid.
        let fits = source.replace("v3 = iadd v2, v0", "v3 = iadd v2, v2");
        let text = compile(&keel_ir::parse(&fits).unwrap()).unwrap();
        assert!(text.contains("sub\tsp, sp, #4095, lsl #12"), "{text}");
    }

    #[test]
    fn compile_speed_direct_rejects_naked_and_interrupt() {
        for policy in ["naked", "interrupt"] {
            let source = format!("func @entry() {policy} {{\nblock0:\n return\n}}");
            let module = keel_ir::parse(&source).unwrap();
            let pipeline = crate::CodegenPipeline {
                selector: &crate::SelectionTier::Baseline,
                allocator: &crate::regalloc::AllocationTier::Fast,
            };
            let emission = crate::EmissionOptions {
                backend_mode: crate::BackendMode::CompileSpeed,
                ..Default::default()
            };
            let req =
                crate::Request::new(crate::Target::Aarch64AppleDarwin, pipeline).emission(emission);
            let (result, report) = crate::backend_profile::capture(|| req.text(&module));
            let err = result.unwrap_err();
            assert!(err.message.contains(policy), "{err:?}");
            assert_eq!(
                report.counters[crate::backend_profile::Counter::DirectFunctions as usize],
                0
            );
        }
    }

    #[test]
    fn eh_typeid_requires_a_matching_catch() {
        let source = "decl @__gxx_personality_v0()
decl @may_throw()
decl data @ty_a
decl data @ty_b
func @uncaught() -> i32 personality @__gxx_personality_v0 {
block0:
 invoke @may_throw(), block1, block2
block1:
 v0 = eh_typeid @ty_b
 return v0
block2:
 v1, v2 = landingpad catch @ty_a
 return v2
}";
        for input in [
            source,
            "decl data @ty_b\nfunc @no_pad() -> i32 {\nblock0:\n v0 = eh_typeid @ty_b\n return v0\n}",
        ] {
            let module = keel_ir::parse(input).unwrap();
            let err = compile(&module).unwrap_err();
            assert!(err.message.contains("@ty_b is not caught"), "{err:?}");
        }
        let caught = keel_ir::parse(&source.replace("catch @ty_a", "catch @ty_b")).unwrap();
        keel_ir::verify_module(&caught).unwrap();
        compile(&caught).unwrap();
    }

    #[test]
    fn macho_function_entry_handles_section_without_comma() {
        let mut module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        module.functions[0].attrs.section = Some(keel_ir::SectionName::new("__custom").unwrap());
        let mut out = Output::new(false);
        function_entry(&module.functions[0], &mut out, false, false);
        let text = match out {
            Output::Text(t) => t.into_string(),
            _ => unreachable!(),
        };
        assert!(text.contains("__TEXT,__custom"), "{text}");
    }

    #[test]
    fn signature_checks_visit_occupied_array_types_in_order() {
        for (layout, expected) in [
            ("{[0 x f80], [1048576 x i8]}", None),
            ("[2 x {i64, f80}]", Some("f80")),
            ("{[0 x i32x16], [2 x i32x8], i32x16}", Some("i32x8")),
        ] {
            let module = keel_ir::parse(&format!("decl @sink(ptr byval {layout})")).unwrap();
            keel_ir::verify_module(&module).unwrap();
            match expected {
                Some(ty) => assert!(compile(&module).unwrap_err().message.contains(ty)),
                None => {
                    compile(&module).unwrap();
                }
            }
        }
    }

    #[test]
    fn empty_struct_byval_and_sret_compile_cleanly() {
        let source = "decl @sink(ptr sret {}, ptr byval {}, i64)
func @empty_roundtrip(ptr sret {}, ptr byval {}, i64) -> i64 {
 ss0 = stack_slot 1, align 1
block0(v0: ptr, v1: ptr, v2: i64):
 v3 = stack_addr ss0
 call @sink(v3, v1, v2)
 return v2
}";
        let module = keel_ir::parse(source).unwrap();
        let pipeline = crate::CodegenPipeline {
            selector: &crate::SelectionTier::Baseline,
            allocator: &crate::regalloc::AllocationTier::Full,
        };
        for target in [
            crate::Target::Aarch64AppleDarwin,
            crate::Target::Aarch64LinuxGnu,
        ] {
            crate::Request::new(target, pipeline).text(&module).unwrap();
        }
    }
}

#[cfg(test)]
mod parallel_copy_tests;
