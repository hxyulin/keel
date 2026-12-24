//! IR → typed x86-64 Linux (System V, ELF) assembly or Intel source, with
//! values in registers chosen by the linear-scan allocator in
//! [`crate::regalloc`].
//!
//! The output is for the GNU assembler (`.intel_syntax noprefix`):
//! destination first, as in the Intel manuals and keel's arm64 output.
//! The legacy baseline uses SSE4.1 `roundsd` and `popcnt`; explicit v1 uses
//! software fallbacks. CPU feature legality is independent of tuning tiers.
//!
//! # Registers
//!
//! ```text
//! rax, rcx, rdx   scratch: S0, S1, S2. Also the fixed registers of the
//!                 instructions that need them: rdx:rax for mul and div,
//!                 cl for shift counts, rax for results, al for variadic
//!                 calls, rcx and rdx as the 4th and 3rd arguments
//! rbx, r12–r15    allocatable, callee-saved
//! rsi, rdi, r8, r9  allocatable, caller-saved; also arguments
//! r10             holds the target of indirect calls
//! r11             breaks cycles in parallel copies
//! rbp, rsp        frame pointer and stack pointer
//!
//! xmm0–xmm12      allocatable, caller-saved (SysV has no callee-saved
//!                 vector registers); xmm0–xmm7 are also arguments
//! xmm13–xmm15     scratch
//! ```
//! Eligible size-mode functions can also allocate r10. Scalar leaves may
//! additionally allocate r11 and rdx.
//! Bounded allocation prefers available scalar ABI registers for entry,
//! call and return operands. In eligible speed functions, rax, rcx and rdx
//! join the caller-saved pool, and rbp joins the callee-saved pool when the
//! frame uses rsp. Each lowering sequence either claims the
//! default scratch bank or declares its GPR writes. Audited sequences use
//! r10 and r11 for reloads, and copies keep r11 as the cycle temporary.
//! Switch dispatch uses those scratch registers for the offset and table base,
//! including replicas that share the original jump table.
//! Scalar selects use reserved scratch for eligible condition and arm reloads.
//! Trailing-zero counts use reserved scratch for the zero-input fallback.
//!
//! The default pool allocates four argument registers. A call's arguments
//! move into place as one parallel copy, which
//! handles a value that is itself in an argument register (`f(b, a)` with
//! `a` in rdi and `b` in rsi is a swap). A value live across a call is
//! never in one, since they are caller-saved.
//!
//! **Two-address instructions.** `add rdi, rsi` overwrites its first
//! operand, so `d = a + b` is `mov d, a; add d, b`. A result may share a
//! register with an operand that dies at the same instruction (see the
//! regalloc docs on program points): if `d` is `b`'s register, the copy
//! would overwrite `b` before it is read. Commutative operations, scalar and
//! packed, instead use `op d, a`; integer subtraction runs in rax and moves
//! the result to `d` after. **A lowering must read every operand before it
//! writes the destination.**
//!
//! Values narrower than 64 bits have unspecified upper bits. Arithmetic on
//! them uses the 32-bit registers (`add eax, ecx`), whose low bits are
//! right whatever is above; compares and stores use the exact width
//! (`cmp dil, sil`); division and right shifts extend first.
//!
//! # Frame
//!
//! ```text
//! rbp + 16          incoming stack arguments, in the caller's frame
//! rbp + 8           return address
//! rbp               saved rbp
//! rbp - 8 * k       the callee-saved registers this function uses
//! ...               IR stack slots, spill slots
//! rsp               outgoing stack arguments, for the call needing most
//! ```
//!
//! With a frame pointer, rbp keeps the fixed frame reachable when rsp
//! moves for a dynamic allocation. The outgoing argument area is always at
//! rsp. Eligible speed-preset functions address the whole frame from rsp
//! and describe each stack adjustment in their unwind rows.
//! The stack is 16-byte aligned at calls by
//! default. An explicit 8-byte boundary is available for the Linux kernel ABI.
//! Bounded allocation can omit rbp and padding in a leaf that only saves
//! callee-saved registers. Its unwind rows track those saves and restores
//! relative to rsp.
//!
//! # Symbols
//!
//! Linux executables are position independent (PIE) by default: code may
//! not contain absolute addresses. A symbol defined in this module is
//! `rip`-relative (`lea rax, [rip + counter]`); one defined elsewhere (in
//! libc) comes from the global offset table (`[rip + stdout@GOTPCREL]`),
//! which the loader fills in, and calls to it go through the procedure
//! linkage table (`call puts@PLT`).

mod address_folding;
mod aes;
mod aggregate_boundary;
mod aggregate_inputs;
mod aggregate_outputs;
mod aggregate_va_arg;
mod biased_frame;
mod byte_ranges;
mod byte_shuffle;
mod cache_stream;
mod constant_division;
mod constant_reuse;
mod cpu_control;
mod cx16;
mod descriptor_queries;
mod dispatch_tail;
mod epilogue_cfi;
mod f80;
mod flags_state;
mod inline_asm;
mod intrinsic_family;
pub mod iretq;
mod jump_tables;
mod late_moves;
mod late_tails;
mod legacy_x87_images;
pub mod linux_syscall;
mod lower_control;
mod lower_memory;
mod lower_scalar;
mod lower_vector;
mod outline;
mod outline_calls;
mod outline_sequences;
mod owned_x87_stack;
mod packed_pair;
mod packed_search;
mod packed_shift;
mod pclmul;
mod plan;
mod port_io;
mod raw_div;
mod raw_rflags;
mod rflags_region;
mod selector_queries;
mod sha256;
mod sign_blend;
mod spill_reuse;
mod string_port_io;
mod system_lowering;
mod x87_basic;
mod x87_bcd;
mod x87_binary;
mod x87_compare;
mod x87_constants;
mod x87_fi_arithmetic;
mod x87_integer;
mod x87_numerical;
mod x87_region;
mod x87_state;
mod xstate;

use crate::aggregate_results::Pieces;
use crate::dwarf::{self, FrameDebug};
use crate::fold::{self, iconst};
use crate::integer_division::{reducible_divisor, signed_reciprocal, unsigned_reciprocal};
use crate::lowering::{self, BranchTarget, EdgeCopies};
use crate::metadata::{Cfi, Directive, Expression, Sink};
use crate::parallel_copy::for_each_move;
use crate::regalloc::{self, Allocation, Loc, Pools};
use crate::sysv::{self, ArgKind, ArgLoc, RAX, RCX, RDI, RDX, Slot};
use crate::{CodegenError, data, loc_reg, pieces};
use keel_asm_ir::x86::{
    EvexMnemonic, EvexOpcode, Memory, Modifier, Opcode, Operand as AsmOperand, Register,
    RegisterClass, op,
};
use keel_ir::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};
use keel_ir::{
    AbiParam, ArgExt, BinaryOp, Block, BlockCall, CallConv, ConvertOp, DebugScope, EntityRef,
    FloatCC, Function, Inst, InstData, IntCC, Intrinsic, Layout, Module, Ordering, OverflowOp,
    Purpose, RmwOp, Type, UnaryOp, Value, ValueDef,
};
use std::collections::BTreeSet;
use std::fmt::Write;
mod avx256;
mod avx256_shuffle;
mod avx512;
mod avx512_bw;
mod avx512_bw_binary;
mod avx512_bw_mask;
mod avx512_bw_misc;
mod avx512_bw_permute;
mod avx512_convert;
mod avx512_dq_bridge;
mod avx512_dq_special;
mod avx512_float;
mod avx512_fma;
mod avx512_indexed;
mod avx512_integer_convert;
mod avx512_integer_intrinsics;
mod avx512_lane;
mod avx512_mask;
mod avx512_mask_alu;
mod avx512_pack;
mod avx512_packed;
mod avx512_permute;
mod avx512_reduce;
mod avx512_scalar;
mod avx512_scalar_convert;
mod avx512_scalar_fma;
mod avx512_scalar_move;
mod avx512_shift;
mod avx512_special;
mod avx512_vl_integer;
mod avx512_vl_widen;
mod direct;
mod gather;
mod mmx_value;
mod mxcsr_access;
mod numeric;
mod output;
mod packed_and_not;
mod packed_load;
mod packed_positive;
mod packed_sign;
mod raw_fma;
mod strings;
mod vector;
mod wide_integer;
pub use output::BinaryInputs;
use output::*;
pub(crate) use output::{Output, Stream};

fn function_entry(
    func: &Function,
    out: &mut Output,
    function_sections: bool,
    goal: crate::CodegenGoal,
) {
    let minimum_alignment = if goal == crate::CodegenGoal::Size {
        1
    } else {
        16
    };
    crate::metadata::elf_function_entry(out, func, function_sections, minimum_alignment, true);
}

/// The registers values are allocated to.
pub const REGISTERS: Pools = Pools {
    caller_saved: &[6, 7, 8, 9],
    callee_saved: &[3, 12, 13, 14, 15],
    float_caller_saved: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
    float_callee_saved: &[],
};

/// Scratch registers, never allocated. Spilled operands are reloaded into
/// them, a spilled result is computed in `S0`.
const S0: u8 = RAX;
const S1: u8 = RCX;
const S2: u8 = RDX;
/// Breaks cycles in parallel copies.
const S3: u8 = 11;
/// Holds the target of an indirect call while the arguments move.
const R10: u8 = 10;
const RBP: u8 = 5;

/// Vector scratch registers.
const FS0: u8 = 13;
const FS1: u8 = 14;
const FS2: u8 = 15;

/// Whether `name` resolves within this DSO on ELF x86-64 without GOT/PLT indirection.
pub(super) fn symbol_is_dso_local(
    symbols: &crate::symbols::Symbols<'_>,
    name: &str,
    shared_library: bool,
) -> bool {
    if !symbols.defines(name) || symbols.exports_weak_odr(name) {
        return false;
    }
    if !shared_library {
        return true;
    }
    if let Some(func) = symbols.function(name) {
        return func.local || func.hidden;
    }
    if let Some(data) = symbols.data_object(name) {
        return data.local || data.hidden;
    }
    false
}

/// Compiles a module into one assembly file for `as`/`gcc`. Declared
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

/// Address materialization for an x86-64 ELF image. Independent of CPU features.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodeModel {
    /// RIP-relative definitions and GOT-bound external addresses for userspace.
    #[default]
    PositionIndependent,
    /// Static low-address image. Symbol addresses use zero-extended 32-bit relocations.
    /// Code and directly referenced symbols must obey small-model address/reach limits.
    Small,
    /// Static image in the negative 2 GiB. Symbol addresses use sign-extended
    /// 32-bit relocations; direct calls still require signed 32-bit reach.
    /// Does not establish a no-SIMD, unwind, red-zone or interrupt-safe ABI.
    Kernel,
}

/// Minimum alignment of RSP immediately before an x86-64 call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StackAlignment {
    /// Eight-byte call boundary, as used by the x86-64 Linux kernel.
    Align8,
    /// Standard System V call boundary.
    #[default]
    Align16,
}

impl StackAlignment {
    pub(super) const fn bytes(self) -> usize {
        match self {
            Self::Align8 => 8,
            Self::Align16 => 16,
        }
    }
}

fn request<'a>(pools: &'a Pools<'a>, pipeline: &crate::CodegenPipeline<'a>) -> crate::Request<'a> {
    crate::Request::new(crate::Target::X86_64LinuxGnu, *pipeline).pools(pools)
}

/// Compile using independently replaceable selection and allocation stages.
pub fn compile_with_pipeline(
    module: &Module,
    pools: &Pools,
    pipeline: &crate::CodegenPipeline<'_>,
) -> Result<String, CodegenError> {
    request(pools, pipeline).text(module)
}

pub fn compile_program_with_pipeline(
    module: &Module,
    pools: &Pools,
    pipeline: &crate::CodegenPipeline<'_>,
) -> Result<keel_asm_ir::Program, CodegenError> {
    request(pools, pipeline).program(module)
}

fn lower_aggregate_boundary(
    func: &Function,
    debug: bool,
    call_alignment: u32,
    goal: crate::CodegenGoal,
) -> Option<Function> {
    if debug {
        return None;
    }
    // Virtual result words already collected at returns need no i128
    // pack or split. Leave less regular aggregate wrappers to the ABI lowerer.
    let mut words = std::borrow::Cow::Borrowed(func);
    crate::aggregate_results::promote_exits(&mut words, false, goal, Pieces::pair);
    if let std::borrow::Cow::Owned(words) = words {
        return Some(words);
    }
    aggregate_boundary::lower(func, call_alignment)
}

// A load and its i64 conversion can share a register. If a successor
// converts the same load again, keeping both values live across a call
// can cost a second callee-saved register or a spill.
fn share_load_conversions(func: &mut std::borrow::Cow<'_, Function>) {
    if func.num_blocks() < 2 || func.attrs.optnone || func.sig.returns_twice {
        return;
    }
    let mut wide_casts = HashMap::default();
    let mut cross_block = Vec::new();
    for (block, inst) in func.layout_insts() {
        let InstData::Convert { op, ty, arg } = *func.inst_data(inst) else {
            continue;
        };
        let arg = func.resolve(arg);
        let ValueDef::Result(load, _) = func.value_def(arg) else {
            continue;
        };
        let other_width = match (op, func.inst_data(load)) {
            (
                ConvertOp::Uext,
                InstData::Load {
                    ty: Type::I8 | Type::I16,
                    ..
                },
            ) => Type::I32,
            (ConvertOp::PtrToInt, InstData::Load { ty: Type::Ptr, .. }) => Type::I64,
            _ => continue,
        };
        if func.inst_facts(inst).is_some()
            || func.inst_loc(inst).is_some()
            || func.resolve(func.first_result(inst)) != func.first_result(inst)
        {
            continue;
        }
        if func.inst_block(load) == block {
            if ty == Type::I64 {
                wide_casts.insert(arg, (load, inst));
            }
        } else if ty == other_width {
            cross_block.push((arg, inst));
        }
    }
    let mut uses = None;
    for (arg, inst) in cross_block {
        let Some(&(load, cast)) = wide_casts.get(&arg) else {
            continue;
        };
        let wide = func.first_result(cast);
        // Keep a single-use extension local. Lengthening its live range
        // can displace other values in a dispatch loop. Identical pointer
        // casts need no truncation, so they can always share the result.
        if func.value_type(arg) != Type::Ptr
            && uses.get_or_insert_with(|| crate::fold::use_counts(func))[wide.index()] < 2
        {
            continue;
        }
        // The load dominates every other block that uses it. Move only
        // the pure conversion, keeping the original memory access in place.
        let f = func.to_mut();
        let next = f.block_insts(f.inst_block(load))[f.inst_index(load) + 1];
        if next != cast {
            f.move_inst(cast, keel_ir::InsertPoint::Before(next));
        }
        let result = f.first_result(inst);
        if f.value_type(result) == Type::I64 {
            f.replace_all_uses(result, wide);
            f.remove_inst(inst);
        } else {
            f.replace_inst(
                inst,
                InstData::Convert {
                    op: ConvertOp::Trunc,
                    ty: Type::I32,
                    arg: wide,
                },
            );
        }
    }
}

/// Hand the program to `sink` in order, at least once per function.
pub fn compile_program_chunks_with_pipeline(
    module: &Module,
    pools: &Pools,
    pipeline: &crate::CodegenPipeline<'_>,
    sink: &mut dyn FnMut(keel_asm_ir::Program),
) -> Result<(), CodegenError> {
    request(pools, pipeline).program_chunks(module, sink)
}

pub(crate) fn compile_output<'module>(
    module: &'module Module,
    pools: &'module Pools<'module>,
    pipeline: &crate::CodegenPipeline<'_>,
    emission: crate::EmissionOptions,
    output: crate::emission::OutputOptions<'_, 'module>,
    sink: crate::emission::Sink<'_>,
) -> Result<Output, CodegenError> {
    let structured = output.structured;
    let parallel = output.parallel.is_some();
    crate::validate_function_entries(module)?;
    let selector = crate::emission::FunctionSelector(pipeline.selector);
    let pipeline = &crate::CodegenPipeline {
        selector: &selector,
        allocator: pipeline.allocator,
    };
    let code_model = emission.x86_code_model.unwrap_or_default();
    let call_alignment = emission.x86_stack_alignment.unwrap_or_default().bytes() as u32;
    if code_model == CodeModel::Kernel && module.data.iter().any(|d| d.thread_local) {
        return Err(CodegenError {
            func: String::new(),
            message: "kernel code model does not support userspace TLS".into(),
        });
    }
    crate::validate_sections_and_linkage(module, crate::Target::X86_64LinuxGnu)?;
    let abi_insts = validate_vector_abi(module)?;
    f80::validate(module)?;
    crate::validate_vector_width_per_function(
        module,
        8,
        &abi_insts,
        |name, attrs| {
            crate::x86_features::function_features(name, attrs, pipeline.selector.x86_features())
                .map(|features| {
                    if features.avx512f {
                        64
                    } else if features.avx {
                        32
                    } else {
                        16
                    }
                })
        },
        |producer, layout, unnamed| {
            producer.and_then(|p| sysv::producer_aggregate(layout,p)).is_some_and(|policy| {
            matches!(policy, sysv::ProducerAggregate::Memory)
                || (unnamed && matches!(policy, sysv::ProducerAggregate::Vector(ty) if ty.bytes().is_some_and(|n| n>=32)))
        })
        },
    )?;

    pipeline.validate_target(crate::Target::X86_64LinuxGnu)?;
    pools.assert_subset_of(&REGISTERS);
    let (mut out, mut sink) = match sink {
        crate::emission::Sink::X86Assembler(stream) => {
            (Output::Stream(stream), crate::emission::Sink::None)
        }
        sink => (Output::new(structured), sink),
    };
    if !structured {
        out.write_str("\t.intel_syntax noprefix\n").unwrap();
    }
    let debug = dwarf::emit_files(&mut out, module);
    let mut source_validator = keel_asm::x86::SourceValidator::new();
    let mut validated_items = 0;
    out.module_assembly(&module.assembly, pipeline.selector.x86_features());
    out.validate_sources(&mut source_validator, &mut validated_items)?;
    let symbols = std::sync::Arc::new(crate::symbols::Symbols::new(module));
    let function_symbols = std::sync::Arc::clone(&symbols);
    let mut deferred = (code_model != CodeModel::Kernel
        && crate::emission::can_outline_calls(module, emission))
    .then(Vec::new);
    let outline = deferred.is_some();
    let worker_encoding = match &out {
        Output::Stream(stream) if parallel && !outline => Some(stream.assembler.features()),
        _ => None,
    };
    let destination = outline.then(|| std::mem::replace(&mut out, Output::new(true)));
    let emit_comments = !structured && outline;
    let structured = structured || outline;
    let compile_function = move |original: &Function,
                                 pipeline: crate::CodegenPipeline<'_>,
                                 out: &mut Output|
          -> Result<_, CodegenError> {
        let features = crate::x86_features::function_features(
            &original.name,
            &original.attrs,
            pipeline.selector.x86_features(),
        )?;
        for (_, inst) in original.layout_insts() {
            if let InstData::Convert {
                op: ConvertOp::Fpext | ConvertOp::Fptrunc,
                ty,
                arg,
            } = original.inst_data(inst)
            {
                let from = original.value_type(*arg);
                let narrow = if from.bytes() < ty.bytes() { from } else { *ty };
                let lane = narrow.vector().map_or(narrow, |s| s.lane_type());
                let wide = from.bytes().max(ty.bytes());
                let error = match lane {
                    Type::F16
                        if !(features.avx512f && (wide == Some(64) || features.avx512vl)
                            || features.avx && features.f16c && wide != Some(64)) =>
                    {
                        Some(
                            "f16 conversion requires AVX and F16C or AVX512F with VL for narrow forms",
                        )
                    }
                    Type::BF16
                        if wide > Some(16)
                            && !(features.avx512f
                                && (wide == Some(64) || features.avx512vl)
                                && (*ty != narrow || features.avx512_bf16)
                                || wide == Some(32) && features.avx2) =>
                    {
                        Some(
                            "BF16 conversion requires AVX2 for eight lanes or AVX512F with BF16 for narrowing and VL for eight lanes",
                        )
                    }
                    _ => None,
                };
                if let Some(message) = error {
                    return Err(CodegenError {
                        func: original.name.clone(),
                        message: message.into(),
                    });
                }
            }
        }
        if emission.backend_mode == crate::BackendMode::CompileSpeed
            && !debug
            && let Some(static_bytes) = direct::emit(original, &function_symbols, out, emission)
        {
            return Ok((
                FrameDebug {
                    static_bytes,
                    ..Default::default()
                },
                false,
            ));
        }
        let selector = crate::x86_features::FeatureSelector {
            inner: pipeline.selector,
            features,
        };
        let local_pipeline = crate::CodegenPipeline {
            selector: &selector,
            allocator: pipeline.allocator,
        };
        let homes = dwarf::needs_debug_frame(module, original);
        let boundary = lower_aggregate_boundary(original, debug, call_alignment, emission.goal);
        let func = boundary.as_ref().unwrap_or(original);
        let pieces = aggregate_inputs::register_pieces;
        let mut promoted = crate::aggregate_results::promote(func, homes, pieces);
        crate::aggregate_results::promote_exits(&mut promoted, homes, emission.goal, pieces);
        aggregate_inputs::promote(&mut promoted, homes, call_alignment);
        crate::aggregate_outputs::promote(&mut promoted, homes, |sig| {
            aggregate_outputs::plan(
                sig,
                call_alignment,
                emission.goal == crate::CodegenGoal::Size && !func.attrs.optnone,
            )
        });
        let lowered = vector::lower(&promoted, features);
        let mut func = crate::schedule::prepare(&lowered, emission.pressure_schedule);
        let bounded_speed = emission.goal == crate::CodegenGoal::Speed
            && pipeline.allocator.uses_bounded_allocation();
        if bounded_speed && !debug {
            share_load_conversions(&mut func);
        }
        let func = crate::loop_constants::hoist(
            func,
            bounded_speed,
            // A movabs is one instruction. Keep its extra live range
            // within a loop header and at most one latch block.
            2,
            0,
            |data| match *data {
                InstData::Iconst { ty: Type::I64, imm }
                    if i32::try_from(imm).is_err() && u32::try_from(imm).is_err() =>
                {
                    Some((Type::I64, imm as u64))
                }
                _ => None,
            },
        );
        let mut compiler = FunctionCompiler::new(
            &func,
            &function_symbols,
            pools,
            &local_pipeline,
            structured,
            emission,
        )?;
        compiler.debug = debug;
        compiler.code_model = code_model;
        compiler.shared_library = emission.shared_library;
        compiler.unwind_tables = emission.unwind_tables;
        compiler.function_sections = emission.function_sections;
        let slots = if debug {
            compiler.slot_frame_offsets()
        } else {
            Vec::new()
        };
        let frame_register = if compiler.rsp_frame {
            // rsp_frame_blocker proves RSP stays at the post-prologue floor.
            Some(dwarf_register(4))
        } else {
            compiler.frame_register.map(dwarf_register)
        };
        let static_bytes = if outline || emission.stack_frame_warning.is_some() {
            compiler.static_frame_bytes()
        } else {
            0
        };
        let mut values = None;
        if debug && !func.debug_values.is_empty() {
            let base = compiler.debug_frame_base();
            values = compiler.source_locs.plan_values(
                &func,
                &compiler.alloc,
                &compiler.order,
                &compiler.selection,
                dwarf_register,
                17,
                |slot| {
                    if compiler.frameless && !compiler.rsp_frame {
                        return None;
                    }
                    let offset = compiler
                        .packed_scalar_homes
                        .get(slot as usize)
                        .map_or(compiler.spill_base + 8 * slot as usize, |&(o, _)| o);
                    Some(base + offset as i64)
                },
            );
        }
        let scope_marks = compiler.compile(out, emit_comments)?;
        Ok((
            FrameDebug {
                static_bytes,
                slots,
                scope_marks,
                values,
                frame_register,
            },
            true,
        ))
    };
    let frames = output.emit_functions(
        module,
        *pipeline,
        crate::emission::FunctionOutputs {
            destination: &mut out,
            prepared: Default::default(),
            collect_frames: debug || outline || emission.stack_frame_warning.is_some(),
        },
        move || Output::new(structured),
        move |function, pipeline, out| {
            let (frame, validate) = compile_function(function, pipeline, out)?;
            let encoded = worker_encoding.and_then(|features| out.encode(features));
            Ok((frame, (validate, encoded)))
        },
        |out, body, (needs_source_validation, encoded)| {
            if let Some(encoded) = encoded {
                out.place(*encoded);
                return Ok(());
            }
            if let Some(mut body) = body {
                if worker_encoding.is_some() {
                    body.validate_sources(&mut source_validator, &mut 0)?;
                }
                out.append(body);
            }
            if parallel || needs_source_validation {
                out.validate_sources(&mut source_validator, &mut validated_items)?;
            }
            if out.finish_unit(&mut sink, deferred.as_mut()) {
                validated_items = 0;
            }
            Ok(())
        },
    )?;
    if let Some(mut destination) = destination {
        let mut functions = deferred.expect("outlined function output");
        let helpers = outline_calls::run(module, &mut functions, &frames);
        let sequences = outline_sequences::run(module, &mut functions, &frames);
        for function in functions {
            destination.append(Output::Structured(function));
            destination.flush(&mut sink);
        }
        destination.append(Output::Structured(helpers));
        destination.append(Output::Structured(sequences));
        out = destination;
    }
    if let Some(warning) = emission.stack_frame_warning {
        warning.check(module, &frames);
    }
    crate::metadata::finish_module(
        &mut out,
        &symbols,
        crate::Target::X86_64LinuxGnu,
        emission,
        debug.then_some(&frames),
        |out, object, init| data::emit_elf(out, object, init, emission.data_sections),
        |out| {
            out.flush(&mut sink);
        },
    )?;
    source_validator.finish().map_err(|e| CodegenError {
        func: "<module asm>".into(),
        message: e.to_string(),
    })?;
    Ok(out)
}

// Vector scalars and single-vector aggregate wrappers share one physical SIMD
// register. Larger mixed vector aggregates use the MEMORY convention.
fn validate_vector_abi(module: &Module) -> Result<Vec<Vec<Inst>>, CodegenError> {
    fn contains(l: &Layout) -> bool {
        match l {
            Layout::Scalar(t) => t.is_vector(),
            Layout::Struct(fields) | Layout::Packed(fields) => fields.iter().any(contains),
            Layout::Array(elem, _) => contains(elem),
        }
    }
    const F64X1_ABI: &str = "f64x1 SysV C ABI is unsupported: observed GCC and Clang use stack arguments, with GCC hidden-sret versus Clang XMM scalar returns; use pointer/scalar f64 boundaries or private cc(fast)";
    let f64x1 = Type::Vector(keel_ir::VectorType::F64x1);
    fn contains_zmm(layout: &Layout) -> bool {
        match layout {
            Layout::Scalar(t) => t.vector().is_some_and(|shape| shape.bytes() == 64),
            Layout::Struct(fields) | Layout::Packed(fields) => fields.iter().any(contains_zmm),
            Layout::Array(element, _) => contains_zmm(element),
        }
    }
    fn contains_f64x1(layout: &Layout) -> bool {
        match layout {
            Layout::Scalar(ty) => *ty == Type::Vector(keel_ir::VectorType::F64x1),
            Layout::Struct(fields) | Layout::Packed(fields) => fields.iter().any(contains_f64x1),
            Layout::Array(element, _) => contains_f64x1(element),
        }
    }
    let check = |name: &str, sig: &keel_ir::Signature, extra: &[&AbiParam]| {
        if sig.returns.len() > 1 {
            sysv::multi_result_locs(sig).map_err(|message| CodegenError {
                func: name.into(),
                message,
            })?;
        }
        let params = || {
            sig.params
                .iter()
                .chain(&sig.returns)
                .chain(extra.iter().copied())
        };
        let mut aggregate_bytes = 0u64;
        for layout in params().filter_map(|p| p.layout()) {
            let Some(size) = layout.checked_size() else {
                return Err(CodegenError {
                    func: name.into(),
                    message: "aggregate ABI layout size overflows u64".into(),
                });
            };
            aggregate_bytes = aggregate_bytes
                .checked_add(size)
                .filter(|n| *n <= sysv::MAX_AGGREGATE_ABI_BYTES)
                .ok_or_else(|| CodegenError {
                    func: name.into(),
                    message: "aggregate ABI contract exceeds backend frame range".into(),
                })?;
        }

        if sig.x86_vector_abi.is_some() && sig.cc != CallConv::C {
            return Err(CodegenError {
                func: name.into(),
                message: "x86_vector_abi requires cc(c), excluding private Fast".into(),
            });
        }
        // Untagged C f64x1 remains ambiguous. Tagged natural aggregate
        // layouts must satisfy the independently established producer policy.
        if sig.cc == CallConv::C
            && params().any(|p| {
                (p.ty == f64x1 && sig.x86_vector_abi.is_none())
                    || p.layout().is_some_and(|layout| {
                        contains_f64x1(layout)
                            && (sig.x86_vector_abi.is_none()
                                || sig
                                    .x86_vector_abi
                                    .and_then(|p| sysv::producer_aggregate(layout, p))
                                    .is_none())
                    })
            })
        {
            return Err(CodegenError {
                func: name.into(),
                message: F64X1_ABI.into(),
            });
        }
        if params().any(|p| {
            p.layout().is_some_and(|l| {
                sig.x86_vector_abi
                    .and_then(|p| sysv::producer_aggregate(l, p))
                    .is_none()
                    && sysv::ambiguous_vector_wrapper(l)
            })
        }) {
            return Err(CodegenError {func:name.into(),message:"wide vector wrapper with empty aggregate members has compiler-dependent SysV ABI; use x86_vector_abi or a true single-member wrapper".into()});
        }
        // Independent 125-layout GCC/Clang/expected-register primary probes
        // establish recursive natural D8 fixed and named-variadic boundaries.
        // Unnamed operands carry the same classifier contract on CallArgs.
        if params().any(|p| {
            p.layout().is_some_and(|l| {
                l.size() <= 16
                    && contains(l)
                    && sysv::vector_wrapper(l).is_none()
                    && !(sig.cc == CallConv::C
                        && (sysv::natural_d8_aggregate(l)
                            || sig
                                .x86_vector_abi
                                .and_then(|p| sysv::producer_aggregate(l, p))
                                .is_some()))
            })
        }) {
            Err(CodegenError {func:name.into(),message:"SIMD vector fields in byval/sret aggregates require SSEUP ABI classification and are not supported yet".into()})
        } else {
            Ok(())
        }
    };
    for d in &module.decls {
        check(&d.name, &d.sig, &[])?;
    }
    let mut abi_insts = Vec::with_capacity(module.functions.len());
    for f in &module.functions {
        let mut abi = Vec::new();
        check(&f.name, &f.sig, &[])?;
        for (_, d) in f.callees() {
            check(&f.name, &d.sig, &[])?;
        }
        for (_, s) in f.signatures() {
            check(&f.name, s, &[])?;
        }
        for (_, inst) in f.layout_insts() {
            if let InstData::VaArg {
                ty, x86_vector_abi, ..
            } = f.inst_data(inst)
            {
                if *ty == f64x1 {
                    if !x86_vector_abi.is_some_and(|abi| f.has_x86_va_arg_provenance(inst, abi)) {
                        return Err(CodegenError {
                            func: f.name.clone(),
                            message:
                                "f64x1 va_arg requires explicit matching local variadic provenance"
                                    .into(),
                        });
                    }
                } else if x86_vector_abi.is_some() {
                    return Err(CodegenError {
                        func: f.name.clone(),
                        message: "x86_vector_abi VaArg metadata requires f64x1".into(),
                    });
                }
            }
            if let Some((args, sig)) = lowering::call_operands(f, inst) {
                if args.has_explicit_abi() {
                    abi.push(inst);
                    let extra: Vec<_> = (0..args.len()).filter_map(|i| args.abi(i)).collect();
                    check(&f.name, sig, &extra)?;
                }
                if sig.cc == CallConv::C
                    && sig.x86_vector_abi.is_none()
                    && args
                        .iter()
                        .skip(sig.params.len())
                        .any(|&v| f.value_type(f.resolve(v)) == f64x1)
                {
                    return Err(CodegenError {
                        func: f.name.clone(),
                        message: F64X1_ABI.into(),
                    });
                }
            }
            if let InstData::AggregateVaArg {
                layout,
                x86_vector_abi,
                ..
            } = f.inst_data(inst)
            {
                abi.push(inst);
                let param = AbiParam {
                    ty: Type::Ptr,
                    ext: ArgExt::None,
                    purpose: Purpose::ByVal(layout.clone()),
                };
                check(&f.name, &f.sig, &[&param])?;
                if contains_f64x1(layout) || (x86_vector_abi.is_some() && contains_zmm(layout)) {
                    if !x86_vector_abi.is_some_and(|p| {
                        sysv::producer_aggregate(layout, p).is_some()
                            && f.has_x86_va_arg_provenance(inst, p)
                    }) {
                        return Err(CodegenError { func: f.name.clone(), message: "producer-sensitive aggregate va_arg requires explicit matching current-signature local provenance".into() });
                    }
                } else if x86_vector_abi.is_some() {
                    return Err(CodegenError {
                        func: f.name.clone(),
                        message:
                            "aggregate producer metadata requires an f64x1 or 512-bit vector layout"
                                .into(),
                    });
                }
            }
        }
        abi_insts.push(abi);
    }
    Ok(abi_insts)
}

/// What this backend does not handle yet, if `inst` needs it.
fn unsupported(func: &Function, inst: Inst) -> Option<&'static str> {
    let data = func.inst_data(inst);
    let wide = |v: Value| func.value_type(func.resolve(v)) == Type::I128;
    Some(match data {
        InstData::Binary {
            op: BinaryOp::Umulhi | BinaryOp::Smulhi,
            args,
        } if wide(args[0]) => "i128 umulhi/smulhi",
        InstData::Overflow {
            op: OverflowOp::Umul | OverflowOp::Smul,
            args,
        } if wide(args[0]) => "i128 overflow multiplication",
        InstData::Convert { ty, arg, .. } if (*ty == Type::I128) != wide(*arg) => match data {
            InstData::Convert {
                op: ConvertOp::Sext | ConvertOp::Uext | ConvertOp::Trunc,
                ..
            } => return None,
            _ => "conversions between i128 and floats",
        },
        InstData::Switch { arg, .. } if wide(*arg) => "switch on i128",
        InstData::Invoke { .. } | InstData::LandingPad { .. } | InstData::EhTypeid { .. } => {
            "exceptions"
        }
        InstData::Neon { .. } => "ARM NEON architectural intrinsic",
        _ => return None,
    })
}

fn native_fma_legal(ty: Type, features: keel_asm_ir::x86::Features) -> bool {
    ty != Type::F80
        && if ty.vector().is_some_and(|s| s.bytes() == 64) {
            features.avx512f
        } else {
            features.avx && features.fma
        }
}

/// Instructions that clobber the caller-saved registers: the shared
/// [`lowering::is_call`] set, FMA without native support, which calls libm,
/// and the x86 intrinsics and inline assembly that act as calls.
fn is_call(func: &Function, data: &InstData, features: keel_asm_ir::x86::Features) -> bool {
    match data {
        // The reserved-stack dependency permits balanced template calls.
        // Treat those calls as ABI barriers even when a template's explicit
        // clobbers name only the GPRs used by a reduced kernel call sequence.
        InstData::InlineAsm { asm, .. } => asm.inputs.contains(&keel_ir::AsmOperand::StackPointer),
        InstData::Fma { args } => {
            !native_fma_legal(func.value_type(func.resolve(args[0])), features)
        }
        InstData::Intrinsic {
            id: Intrinsic::X86AvxVzeroall | Intrinsic::X86Xrstor64 | Intrinsic::X86Fxrstor64,
            ..
        } => true,
        _ => lowering::is_call(func, data),
    }
}

/// The constant operand of `data` encoded in the instruction itself, and
/// the immediate to write. x86 immediates are 32 bits, sign-extended to 64
/// for 64-bit operations; a narrower operation only uses the low bits.
fn folded_imm(func: &Function, data: &InstData) -> Option<(Value, i64)> {
    let ty_of = |v: Value| func.value_type(func.resolve(v));
    // The immediate for an operation of type `ty`, if `v` is one.
    let imm = |v: Value, ty: Type| {
        let k = iconst(func, v)?;
        match ty {
            Type::I64 | Type::Ptr => i32::try_from(k).is_ok().then_some(k),
            Type::I128 => None,
            _ => Some(k & mask(ty) as i64),
        }
    };
    match *data {
        InstData::Binary { op, args } => {
            let ty = ty_of(args[0]);
            match op {
                BinaryOp::Iadd
                | BinaryOp::Ptradd
                | BinaryOp::Isub
                | BinaryOp::Imul
                | BinaryOp::And
                | BinaryOp::Or
                | BinaryOp::Xor => imm(args[1], ty).map(|k| (args[1], k)),
                BinaryOp::Shl
                | BinaryOp::Ushr
                | BinaryOp::Sshr
                | BinaryOp::Rotl
                | BinaryOp::Rotr
                    if ty != Type::I128 =>
                {
                    let bits = 8 * i64::from(ty.bytes()?);
                    iconst(func, args[1]).map(|k| (args[1], k & (bits - 1)))
                }
                _ => None,
            }
        }
        InstData::Intrinsic { id, ref args }
            if id.x86_family() == Some(keel_ir::X86Family::PackedShift) =>
        {
            let count = func.resolve(*args.get(1)?);
            packed_shift::immediate(func, count).map(|k| (count, k))
        }
        InstData::Icmp { args, .. } => imm(args[1], ty_of(args[0])).map(|k| (args[1], k)),
        InstData::Store { value, .. } if !ty_of(value).is_float() && !ty_of(value).is_vector() => {
            imm(value, ty_of(value)).map(|k| (value, k))
        }
        _ => None,
    }
}

/// The operands of `data` folded into it: the stack address of a load or
/// store, which addresses the slot as `[rbp - n]`, and a [`folded_imm`].
fn folds(func: &Function, data: &InstData) -> Vec<Value> {
    let mut out = Vec::new();
    fold_into(func, data, &mut out);
    out
}

/// [`folds`], appended to `out`.
fn fold_into(func: &Function, data: &InstData, out: &mut Vec<Value>) {
    let wide = |v: Value| func.value_type(func.resolve(v)) == Type::I128;
    let addr = match *data {
        InstData::Load { ty, addr, .. } if ty != Type::I128 => Some(addr),
        InstData::Store { value, addr, .. } if !wide(value) => Some(addr),
        _ => None,
    }
    .filter(|&addr| stack_slot(func, addr).is_some());
    out.extend(addr);
    out.extend(folded_imm(func, data).map(|(v, _)| v));
    out.extend(fold::null_input(func, data));
    out.extend(wide_integer::literal_count(func, data).map(|(v, _)| v));
    if let InstData::Intrinsic { id, args } = data
        && id.x86_avx512_fma_opcode().is_some()
    {
        // The rounding control is encoded. An all-ones mask needs no k register.
        out.extend(args.get(5).map(|&v| func.resolve(v)));
        if iconst(func, args[1]) == Some(-1) {
            out.push(func.resolve(args[1]));
        }
    }
    out.extend(match *data {
        InstData::Binary { args, .. } if reducible_divisor(func, data).is_some() => {
            Some(func.resolve(args[1]))
        }
        _ => None,
    });
}

/// The stack slot whose address `addr` is, if a `stack_addr` defines it.
fn stack_slot(func: &Function, addr: Value) -> Option<usize> {
    let ValueDef::Result(inst, _) = func.value_def(func.resolve(addr)) else {
        return None;
    };
    match *func.inst_data(inst) {
        InstData::StackAddr { slot } => Some(slot.index()),
        _ => None,
    }
}

struct StackField {
    base: Value,
    slot: usize,
    offset: usize,
}

fn fixed_stack_offset(func: &Function, base: Value, offset: i64) -> Option<StackField> {
    let slot = stack_slot(func, base)?;
    let offset = usize::try_from(offset).ok()?;
    let size = func.stack_slot(keel_ir::StackSlot::new(slot)).size as usize;
    (offset < size).then_some(StackField { base, slot, offset })
}

fn integer_pair_registers(regs: &[sysv::RegPiece], layout: &Layout) -> Option<[u8; 2]> {
    match regs {
        [
            sysv::RegPiece {
                offset: 0,
                loc: Loc::Reg(lo),
            },
            sysv::RegPiece {
                offset: 8,
                loc: Loc::Reg(hi),
            },
        ] if layout.size() == 16 => Some([*lo, *hi]),
        _ => None,
    }
}

enum AggregateResult<'a> {
    /// The pieces, the layout, and the frame offset of a fixed destination,
    /// whose address is computed again after the call instead of being kept
    /// in the call's save slot.
    Registers(Vec<sysv::RegPiece>, &'a Layout, Option<usize>),
    X87,
    ScalarMemory,
}

/// A float-to-integer cast of `xmm<source>` into rax.
#[derive(Clone, Copy)]
struct Saturation {
    inst: Inst,
    signed: bool,
    from: Type,
    to: Type,
    source: u8,
}

struct FunctionCompiler<'a> {
    goal: crate::CodegenGoal,
    size_preset: bool,
    fast_allocation: bool,
    scalar_leaf_copy_scratch: Option<u8>,
    short_frame: bool,
    late_tail_merge: bool,
    compact_flags: bool,
    cast_cfg: std::cell::OnceCell<keel_ir::dominators::ControlFlowGraph>,
    /// The spilled base already in RCX across scalar memory and ALU operations.
    load_base: Option<(Value, u32)>,
    size_immediates: plan::SizeImmediates,
    forwarded_returns: HashSet<Inst>,
    forwarded_branches: HashMap<Inst, (Value, Option<Inst>)>,
    guarded_ctz: HashSet<Inst>,
    /// One return site owns the epilogue when sharing beats even near jumps.
    shared_return: Option<Inst>,
    code_model: CodeModel,
    shared_library: bool,
    features: keel_asm_ir::x86::Features,
    feature_error: Option<String>,
    func: &'a Function,
    symbols: &'a crate::symbols::Symbols<'a>,
    alloc: Allocation,
    current_inst: Option<Inst>,
    audited_scratch: bool,
    allocation_index: Option<usize>,
    dispatch_tails: HashMap<Inst, Inst>,
    byte_fetches: HashMap<Inst, dispatch_tail::ByteFetch>,
    jump_tables: Vec<String>,
    address_tables: Vec<(String, Vec<String>)>,
    switch_loops: std::cell::OnceCell<keel_ir::loops::LoopInfo>,
    fold_frame_address_calls: bool,
    selection: crate::select::Selection,
    stack_fields: HashMap<Value, StackField>,
    /// The condition of the last fused select, for `Selection::select_flags`.
    select_condition: &'static str,
    packed_absolute_values: HashMap<Inst, Value>,
    packed_low_loads: HashMap<Inst, Value>,
    packed_sign_values: HashMap<Inst, packed_sign::Plan>,
    packed_and_not: HashMap<Inst, [Value; 2]>,
    /// The other operand and the literal of each claimed float operation.
    literal_operands: HashMap<Inst, (Value, u64)>,
    wide_integers: wide_integer::Plans,
    packed_positive_values: HashMap<Inst, Value>,
    /// Offset from `rsp` of each IR stack slot.
    stack_slot_offsets: crate::stack_frame::SlotOffsets,
    /// `stack_addr` and `iconst` results folded into every use, which
    /// need no code.
    folded_values: fold::ValueSet,
    fused_compares: HashSet<Value>,
    /// Bytes at the bottom of the frame for outgoing stack arguments,
    /// rounded to the frame alignment; memory from `stack_alloc` starts above.
    outgoing: usize,
    direct_integer_pairs: bool,
    /// Offset from `rsp` of spill slot 0. Slots past the allocator's are
    /// staging for struct arguments in registers; see [`Self::move_args`].
    spill_base: usize,
    packed_scalar_homes: Vec<(usize, u16)>,
    /// Full-copy capacities, independent of a slot's currently live type.
    vector_spills: HashMap<u32, u16>,
    wide_vectors: bool,
    has_i128: bool,
    has_f80: bool,
    simd_bits: u16,
    frame_align: usize,
    frame_register: Option<u8>,
    copy_temp: Option<u32>,
    /// Offset from `rsp` of an 8-byte slot keeping a call's `sret` address
    /// across the call, for results that come back in registers.
    sret_save: Option<usize>,
    /// Isolated eight-byte object for an outgoing GNU scalar result.
    scalar_result: Option<usize>,
    /// Private MXCSR readback slot for strict-v1 floating rounding.
    mxcsr_save: Option<usize>,
    /// Dedicated aligned old/new raw architectural MXCSR slots.
    mxcsr_access: Option<usize>,
    x87_state: Option<usize>,
    /// Preserve an allocated RBX for fixed-register CX16 and CPUID operations.
    cx16_save: Option<usize>,
    string_io_home: Option<usize>,
    string_io_programs: HashMap<Inst, keel_asm_ir::Program>,
    inline_asm_home: Option<usize>,
    inline_asm_plans: HashMap<Inst, inline_asm::Plan>,
    direct_asm_switch: Option<Inst>,
    /// Emission consumes `inline_asm_plans`; this keeps whether there were any.
    has_inline_asm: bool,
    /// Physical inputs of typed calls, indexed by their emitted program item.
    late_call_inputs: Vec<(usize, u64)>,
    rflags_home: Option<usize>,
    rflags_programs: HashMap<Inst, keel_asm_ir::Program>,
    /// Offset from `rsp` of the slot keeping this function's own `sret`
    /// address, which it returns in rax.
    sret_ptr: Option<usize>,
    /// Offset from `rsp` of the memory behind each `byval` parameter that
    /// arrived in registers, and behind an `sret` result returned in them.
    param_areas: Vec<Option<usize>>,
    /// Offset from `rsp` of a variadic function's register save area:
    /// rdi–r9 (48 bytes), then xmm0–xmm7 (16 bytes each).
    reg_save: Option<usize>,
    /// The named parameters' registers and stack, where `va_start` begins.
    named: sysv::Placement,
    /// Outgoing arguments, spill slots and IR stack slots: what `sub rsp`
    /// allocates below the saved registers.
    frame_size: usize,
    /// The prologue does not establish an RBP frame.
    frameless: bool,
    /// The fixed frame and unwind rows are relative to RSP.
    rsp_frame: bool,
    /// Callee-save pushes with an RSP-based unwind row and no local storage.
    register_only_frame: bool,
    /// Late passes rewrite this function, so [`epilogue_cfi`] describes its
    /// epilogues afterwards.
    buffered: bool,
    /// The callee-saved registers pushed, in order.
    saved: Vec<u8>,
    /// The block emitted after the current one, which a branch can fall
    /// through to.
    next_block: Option<Block>,
    /// One more than the position of each emitted block, or zero.
    emitted: Vec<u32>,
    /// The order in which the blocks are emitted.
    order: Vec<Block>,
    out: Output,
    uses_trap: bool,
    /// Float-to-integer casts whose saturation follows the function's blocks.
    saturations: Vec<Saturation>,
    /// Scalar magnitude/sign masks referenced by this function (f32, f64).
    float_masks: u8,
    /// The single (`true`) and double precision literals the code reads.
    float_literals: BTreeSet<(bool, u64)>,
    /// 256-bit constants emitted after the function.
    vector_constants: Vec<[u8; 32]>,
    /// Whether to emit `.loc` directives.
    debug: bool,
    unwind_tables: crate::UnwindTables,
    /// Whether a function gets a section of its own.
    function_sections: bool,
    source_locs: dwarf::SourceLocations,
    /// The moves of a call's arguments or an edge's block arguments, kept
    /// between parallel copies rather than allocated for each.
    copies: Vec<(Loc, Loc)>,
    /// Where a call's arguments go, kept between calls likewise.
    arg_places: sysv::Placement,
    /// Whether the function's name is written in its labels as it is,
    /// without quotes or escapes.
    bare_name: bool,
}

lowering::impl_edge_copies!(FunctionCompiler);

impl<'a> FunctionCompiler<'a> {
    lowering::copy_abi_results!(sysv, AggregateResult<'_>);
    lowering::control_edges!(&'static str);

    fn local_prefix(&self) -> &'static str {
        crate::Format::Elf.local()
    }

    fn jump_edge(&mut self, target: BranchTarget<'_>) {
        self.edge_branch(Opcode::Jmp, target);
    }

    fn conditional_edge(&mut self, test: &'static str, truth: bool, target: BranchTarget<'_>) {
        let cc = Opcode::Jcc(condition(if truth { invert_cond(test) } else { test }));
        self.edge_branch(cc, target);
    }

    fn edge_branch(&mut self, opcode: Opcode, target: BranchTarget<'_>) {
        match target {
            BranchTarget::Block(block) => self.jump_to_block(opcode, block),
            BranchTarget::Label(label) => {
                self.emit(opcode, [asm_arg(symbol_address(label, Modifier::None))]);
            }
        }
    }

    fn branch_unless_next(&mut self, target: Block) {
        if self.next_block != Some(target) {
            self.jump_edge(BranchTarget::Block(target));
        }
    }

    fn cfi(&mut self, directive: Cfi) {
        if self.unwind_tables == crate::UnwindTables::All || self.func.personality.is_some() {
            self.out.directive(Directive::Cfi(directive));
        }
    }

    fn debug_frame_base(&self) -> i64 {
        if self.rsp_frame || self.frame_register.is_some() {
            0
        } else {
            -((self.frame_size + 8 * self.saved.len()) as i64)
        }
    }

    /// The offset of each stack slot from rbp, where debuggers find the
    /// variables in them: rbp stays put while `rsp` may move.
    fn slot_frame_offsets(&self) -> Vec<i64> {
        if self.func.debug_vars.is_empty() {
            return Vec::new();
        }
        let base = self.debug_frame_base();
        self.stack_slot_offsets
            .debug_offsets()
            .map(|offset| offset as i64 + base)
            .collect()
    }

    /// Checks the function, then plans it in phases: vector shape, call
    /// area, selection and covers, allocation, spill area, system slots,
    /// inline assembly, IR stack slots and the frame size.
    fn new(
        func: &'a Function,
        symbols: &'a crate::symbols::Symbols<'a>,
        pools: &Pools,
        pipeline: &crate::CodegenPipeline<'_>,
        structured: bool,
        emission: crate::EmissionOptions,
    ) -> Result<Self, CodegenError> {
        let module = symbols.module;
        let goal = crate::emission::function_goal(&func.attrs, emission.goal);
        // Cold functions already use compact layout in other presets. Keep
        // the new runtime tuning scoped to a requested Size compilation.
        let size_preset =
            goal == crate::CodegenGoal::Size && emission.goal == crate::CodegenGoal::Size;
        let call_alignment = emission.x86_stack_alignment.unwrap_or_default().bytes();
        let features = pipeline.selector.x86_features();
        let err = |message: String| CodegenError {
            func: func.name.clone(),
            message,
        };
        plan::preflight(func, features).map_err(err)?;
        let named = sysv::signature_arg_locs(&func.sig, &param_kinds(&func.sig));
        // One walk finds which (mostly rare) instruction kinds occur, so the
        // checks and covers below only scan functions that can match.
        let mut facts = crate::kinds::FunctionFacts::new(func);
        let present = facts.kinds;
        let mut shape = plan::FunctionShape::of(func, &facts, call_alignment);
        // The bounded allocator can use its ordinary scratch and argument
        // registers when locations are derived from allocation afterwards.
        let debug_frame = dwarf::needs_debug_frame(module, func);
        let optimized = !debug_frame || !func.debug_values.is_empty();
        let rsp_frame = emission.x86_omit_frame_pointer
            && goal == crate::CodegenGoal::Speed
            && emission.x86_code_model != Some(CodeModel::Kernel)
            && !debug_frame
            && plan::rsp_frame_blocker(func, &facts, &shape).is_none();
        // R12 needs a SIB byte as a memory base. R13 needs a displacement
        // byte even at offset zero. Prefer other callee-saved homes first.
        let prefer_short_callee =
            size_preset && !func.attrs.optnone && pools.callee_saved == REGISTERS.callee_saved;
        let callee_saved = if prefer_short_callee {
            &[3, 14, 15, 13, 12]
        } else {
            pools.callee_saved
        };
        let saved_pool = callee_saved
            .iter()
            .copied()
            .filter(|r| shape.frame_register != Some(*r))
            .collect::<Vec<_>>();
        let simd_pool = pools
            .float_caller_saved
            .iter()
            .copied()
            .filter(|r| !shape.wide_vectors || *r != 12)
            .collect::<Vec<_>>();
        let compact_leaf = size_preset
            && !func.attrs.optnone
            && pools.caller_saved == REGISTERS.caller_saved
            && pools.callee_saved == REGISTERS.callee_saved
            && !present.call
            && plan::compact_scalar_body(func, false);
        // Reserve R10 for indirect targets and lowering that borrows it as
        // scratch. Direct calls still clobber R10 through the caller-save mask.
        let add_r10 = size_preset
            && !func.attrs.optnone
            && !func.attrs.naked
            && !func.attrs.interrupt
            && !func.sig.variadic
            && pools.caller_saved == REGISTERS.caller_saved
            && pools.callee_saved == REGISTERS.callee_saved
            && !present.inline_asm
            && !present.intrinsic
            && !present.aggregate_va_arg
            && !present.atomic_cas
            && !present.return_call
            && !present.landing_pad
            && (!present.atomic
                || !func
                    .layout_insts()
                    .any(|(_, inst)| lowering::wide_atomic(func, func.inst_data(inst))))
            && !facts.calls.iter().any(|&inst| {
                matches!(
                    func.inst_data(inst),
                    InstData::CallIndirect { .. } | InstData::Invoke { .. }
                )
            });
        plan::check_guaranteed_tails(&facts, &named, call_alignment).map_err(err)?;
        let calls = plan::CallArea::plan(func, &facts, &named, shape.frame_align);
        let direct_integer_pairs = size_preset
            && !func.attrs.optnone
            && !func.attrs.preserve_memory_faults
            && !present.inline_asm;
        let bounded_speed = goal == crate::CodegenGoal::Speed
            && pipeline.allocator.uses_bounded_allocation()
            && optimized;
        let compact_inputs = goal == crate::CodegenGoal::Size
            && pools
                .caller_saved
                .iter()
                .chain(pools.callee_saved)
                .all(|&r| r != S0 && r != S1);
        let mut covers = plan::Covers::select(
            func,
            pipeline,
            &facts,
            bounded_speed,
            goal,
            size_preset,
            compact_inputs,
        );
        covers.selection.dispatch_spill_optimizations =
            bounded_speed && !func.attrs.optnone && covers.selection.large_dispatch_allocation;
        covers.selection.group_spill_homes = bounded_speed && !func.attrs.optnone;
        let add_rdx = compact_leaf && covers.selection.indexed_addresses.is_empty();
        let scalar_call_rdx = add_r10
            && present.call
            && !func.sig.returns_twice
            && covers.selection.indexed_addresses.is_empty()
            && plan::compact_scalar_body(func, true);
        let width_pools = Pools {
            caller_saved: if scalar_call_rdx {
                // R11 remains the parallel-copy temporary for calls.
                &[6, 7, RDX, 8, 9, R10]
            } else if add_rdx {
                &[6, 7, RDX, 8, 9, R10, S3]
            } else if compact_leaf {
                &[6, 7, 8, 9, R10, S3]
            } else if add_r10 {
                &[6, 7, 8, 9, R10]
            } else {
                pools.caller_saved
            },
            float_caller_saved: &simd_pool,
            callee_saved: &saved_pool,
            ..*pools
        };
        let pools = if shape.frame_register.is_some() || compact_leaf || prefer_short_callee {
            &width_pools
        } else {
            pools
        };
        let call_site_base = pipeline.allocator.call_site_base();
        let compact_abi = call_site_base == Some(regalloc::AllocationTier::Compact);
        let bounded_allocation = call_site_base == Some(regalloc::AllocationTier::Bounded)
            || pipeline.allocator.name() == "bounded";
        let widened_pools = Pools {
            caller_saved: &[8, 9, 6, 7, RDX, RCX, RAX],
            // Keep the existing allocation order until the extra register is
            // needed. Like R13, an RBP base with zero offset needs a disp8.
            callee_saved: if rsp_frame {
                &[3, 12, 13, 14, 15, RBP]
            } else {
                pools.callee_saved
            },
            ..*pools
        };
        let pools = if bounded_allocation
            && pools.caller_saved == REGISTERS.caller_saved
            && pools.callee_saved == REGISTERS.callee_saved
            && optimized
            && goal == crate::CodegenGoal::Speed
            && !func.attrs.optnone
            && !func.attrs.interrupt
            && !func.attrs.naked
        {
            covers.selection.default_gpr_effect = (1 << RAX) | (1 << RCX) | (1 << RDX);
            plan::audit_boundaries(func, &named, &mut covers.selection);
            plan::audit_scalar(func, &mut covers, features);
            &widened_pools
        } else {
            pools
        };
        if !func.attrs.optnone && (compact_abi || bounded_allocation) {
            if compact_abi && size_preset {
                covers.selection.hints.rank_abi_gprs();
            }
            plan::prefer_abi_gprs(func, &named, &mut covers.selection);
        }
        let size_optimized = goal == crate::CodegenGoal::Size && !func.attrs.optnone;
        let size_immediates = if size_optimized && module.files.is_empty() {
            plan::SizeImmediates::select(
                func,
                symbols,
                &facts,
                &shape,
                emission.x86_code_model.unwrap_or_default(),
                size_preset,
                &mut covers.selection,
            )
        } else {
            plan::SizeImmediates::default()
        };
        let mut forwarded = if size_optimized && !shape.wide_vectors && module.files.is_empty() {
            plan::forwarded_returns(func, &facts, &mut covers.selection, pipeline, size_preset)
        } else {
            Vec::new()
        };
        let mut forwarded_branches = if size_optimized
            && size_preset
            && !shape.wide_vectors
            && module.files.is_empty()
            && (pipeline.allocator.name() == "compact"
                || pipeline.allocator.call_site_base() == Some(regalloc::AllocationTier::Compact))
        {
            plan::forwarded_branches(func, &facts, &mut covers)
        } else {
            Vec::new()
        };
        crate::backend_profile::count_covers(&covers.selection);
        let allocation = plan::allocate(func, pools, &covers.selection, pipeline);
        let (mut alloc, f80_homes) = match allocation {
            Ok(allocation)
                if plan::preserves_forwarded_returns(&allocation.0, &forwarded)
                    && forwarded_branches
                        .iter()
                        .all(|site| site.preserves_result(&allocation.0)) =>
            {
                allocation
            }
            other if forwarded.is_empty() && forwarded_branches.is_empty() => other.map_err(err)?,
            _ => {
                // A transfer between a call and its return may use result registers. Restore
                // the ordinary live range so the allocator can preserve the value.
                for site in forwarded.drain(..) {
                    for value in func.inst_results(site.call) {
                        covers.selection.omitted_defs.remove(value);
                    }
                    covers.selection.clear_operand_override(site.ret);
                }
                for site in forwarded_branches.drain(..) {
                    site.restore(&mut covers.selection);
                }
                plan::allocate(func, pools, &covers.selection, pipeline).map_err(err)?
            }
        };
        // RBP-relative spill accesses become shorter near the high end of
        // the frame. Move declared objects below them while keeping the
        // call area in its ABI positions.
        let spills_near_rbp = size_preset
            && size_optimized
            && alloc.spill_slots >= 4
            && shape.frame_register.is_none()
            && !func.attrs.naked
            && !func.attrs.interrupt
            && !present.inline_asm
            && module.files.is_empty()
            && module.assembly.is_empty();
        let early_slots = spills_near_rbp.then(|| {
            crate::stack_frame::SlotOffsets::layout_with(
                func,
                &facts.slots,
                calls.end,
                false,
                emission.separate_slots,
            )
        });
        let spill_start = early_slots.as_ref().map_or(calls.end, |(_, end)| *end);
        let spills = plan::SpillArea::plan(
            func,
            &alloc,
            f80_homes,
            &shape,
            &calls,
            spill_start,
            compact_leaf,
        );
        let system = plan::SystemSlots::plan(func, present, features, spills.end);
        let scratch_mask = (1 << S0) | (1 << S1) | (1 << S2);
        let asm_context = ((size_optimized || covers.selection.trees && !func.attrs.optnone)
            && present.inline_asm)
            .then_some(inline_asm::DirectContext {
                allocation: &alloc,
                facts: &facts,
                selection: &covers.selection,
                scratch_unused: alloc.mentioned_gprs() & scratch_mask == 0,
                size_forms: size_optimized && module.files.is_empty() && bare_label(&func.name),
            });
        let inline_asm_plans = plan::plan_inline_asm(
            symbols,
            func,
            present,
            &shape,
            features,
            inline_asm::Policy {
                compact_inputs,
                size_preset,
            },
            asm_context.as_ref(),
        )
        .map_err(err)?;
        let asm_bytes = inline_asm_plans
            .values()
            .map(inline_asm::Plan::bytes)
            .max()
            .unwrap_or(0);
        let mut offset = system.end;
        let inline_asm_home =
            (asm_bytes != 0).then(|| crate::stack_frame::reserve(&mut offset, 8, asm_bytes));
        let (stack_slot_offsets, offset) = if let Some((slots, _)) = early_slots {
            (slots, offset)
        } else {
            crate::stack_frame::SlotOffsets::layout_with(
                func,
                &facts.slots,
                offset,
                debug_frame,
                emission.separate_slots,
            )
        };
        let simple_leaf = plan::simple_leaf(func, symbols, present, features);
        // Reserve the alignment register until allocation proves there are
        // no vector spills or fixed slots to align.
        if shape.wide_vectors && simple_leaf && offset == 0 && !present.stack_alloc {
            shape.frame_register = None;
        }
        let saved = plan::saved_registers(
            &alloc,
            system.cx16_save.is_some(),
            &inline_asm_plans,
            shape.frame_register,
        );
        let register_only_leaf = (size_preset
            || (goal == crate::CodegenGoal::Speed
                && bounded_allocation
                && !func.attrs.naked
                && !func.attrs.interrupt
                && !func.sig.returns_twice))
            && !func.attrs.optnone
            && !func.attrs.frame_pointer
            && simple_leaf
            && offset == 0
            && named.stack == 0
            && !saved.is_empty()
            && func.sig.params.iter().all(|p| p.purpose == Purpose::Normal);
        let register_only_size = size_preset
            && module.files.is_empty()
            && plan::register_only_size_frame(func, present, &named, offset);
        let register_only_frame = shape.frame_register.is_none()
            && (register_only_leaf
                || register_only_size
                || (goal == crate::CodegenGoal::Speed
                    && pipeline.allocator.uses_bounded_allocation()
                    && module.files.is_empty()
                    && !symbols.has_thread_locals()
                    && plan::register_only_frame(func, &facts, &named, &saved, offset)));
        let frame_size = if register_only_frame {
            if register_only_size && !simple_leaf {
                let pushed = 8 * (1 + saved.len());
                pushed.next_multiple_of(call_alignment) - pushed
            } else {
                0
            }
        } else {
            plan::frame_size(
                goal,
                &shape,
                simple_leaf,
                rsp_frame,
                &saved,
                offset,
                call_alignment,
            )
            .map_err(err)?
        };
        let frameless = rsp_frame
            || register_only_frame
            || plan::frameless(
                func,
                goal == crate::CodegenGoal::Size || covers.selection.trees,
                simple_leaf,
                spills.has_vectors,
                frame_size,
                &named,
                &saved,
            );
        let rbp_frame = (!features.avx512f || func.attrs.x86_no_sse)
            && !frameless
            && shape.frame_register.is_none();
        let short_frame = size_optimized && rbp_frame && plan::has_fixed_frame(func, present);
        // Dynamic allocations move RSP, but RBP remains the unwind anchor.
        // Shared tails keep both registers at their values on the source edge.
        let late_tail_merge = size_preset
            && size_optimized
            && rbp_frame
            && !present.inline_asm
            && module.assembly.is_empty()
            && module.files.is_empty()
            && func.num_blocks() >= 4
            && (short_frame
                || (present.stack_alloc
                    && !func.attrs.naked
                    && !func.attrs.interrupt
                    && !func.attrs.preserve_memory_faults
                    && !func.sig.returns_twice
                    && func.personality.is_none()
                    && !present.landing_pad
                    && func.num_blocks() >= 64
                    && func
                        .blocks()
                        .filter_map(|block| func.block_insts(block).last())
                        .any(|&inst| crate::dispatch_tail::is_large_dense_switch(func, inst))));
        if size_preset
            && (short_frame || spills_near_rbp && late_tail_merge)
            && !present.inline_asm
            && module.files.is_empty()
        {
            spills.shorten_displacements(
                func,
                &mut alloc,
                &covers.selection,
                frame_size + 8 * saved.len(),
                short_frame,
            );
        }
        let shared_return =
            plan::shared_return(func, goal, &alloc, &saved, register_only_frame, frame_size);
        let plan::Covers {
            selection,
            stack_fields,
            compact_flags,
            fused_compares,
            packed_absolute_values,
            packed_positive_values,
            packed_sign_values,
            packed_and_not,
            packed_low_loads,
            literal_operands,
            wide_integers,
        } = covers;
        let dispatch_tails = crate::dispatch_tail::plan(
            func,
            module,
            &alloc,
            &selection,
            goal != crate::CodegenGoal::Size && pipeline.allocator.uses_bounded_allocation(),
        );
        let mut compiler = Self {
            dispatch_tails,
            byte_fetches: HashMap::default(),
            jump_tables: Vec::new(),
            address_tables: Vec::new(),
            switch_loops: std::cell::OnceCell::new(),
            fold_frame_address_calls: bounded_speed && !present.inline_asm,
            goal,
            size_preset,
            fast_allocation: pipeline.allocator.name() == "fast",
            compact_flags: compact_flags && !func.attrs.optnone,
            cast_cfg: std::cell::OnceCell::new(),
            load_base: None,
            scalar_leaf_copy_scratch: compact_leaf.then_some(if add_rdx { S1 } else { S2 }),
            shared_return,
            code_model: CodeModel::default(),
            shared_library: false,
            func,
            symbols,
            order: crate::block_layout::order(
                func,
                &alloc.order,
                emission.place_blocks && goal == crate::CodegenGoal::Speed && !func.attrs.optnone,
            ),
            alloc,
            current_inst: None,
            audited_scratch: false,
            allocation_index: None,
            folded_values: fold::folded_values(
                func,
                &selection,
                std::mem::take(&mut facts.fold_candidates),
                |data, out| fold_into(func, data, out),
            ),
            select_condition: "ne",
            fused_compares,
            packed_low_loads,
            packed_positive_values,
            packed_sign_values,
            packed_and_not,
            literal_operands,
            wide_integers,
            packed_absolute_values,
            selection,
            stack_fields,
            stack_slot_offsets,
            outgoing: calls.outgoing,
            direct_integer_pairs,
            spill_base: spills.spill_base,
            packed_scalar_homes: spills.packed_scalar_homes,
            vector_spills: spills.vector_spills,
            wide_vectors: shape.wide_vectors,
            has_i128: shape.has_i128,
            has_f80: shape.has_f80,
            simd_bits: shape.simd_bits,
            frame_align: shape.frame_align,
            frame_register: shape.frame_register,
            copy_temp: spills.copy_temp,
            sret_save: calls.sret_save,
            scalar_result: calls.scalar_result,
            mxcsr_save: system.mxcsr_save,
            mxcsr_access: system.mxcsr_access,
            x87_state: system.x87_state,
            cx16_save: system.cx16_save,
            string_io_home: system.string_io_home,
            string_io_programs: HashMap::default(),
            inline_asm_home,
            has_inline_asm: !inline_asm_plans.is_empty(),
            late_call_inputs: Vec::new(),
            inline_asm_plans,
            direct_asm_switch: None,
            rflags_home: system.rflags_home,
            rflags_programs: HashMap::default(),
            sret_ptr: calls.sret_ptr,
            param_areas: calls.param_areas,
            reg_save: calls.reg_save,
            named,
            frame_size,
            frameless,
            rsp_frame,
            short_frame,
            late_tail_merge,
            size_immediates,
            forwarded_returns: forwarded.into_iter().map(|site| site.ret).collect(),
            forwarded_branches: forwarded_branches
                .into_iter()
                .map(|site| (site.branch, (site.value, site.compare)))
                .collect(),
            guarded_ctz: if size_preset
                && !func.attrs.optnone
                && !features.bmi1
                && !present.inline_asm
                && present.brif
                && present.trailing_zeros
            {
                plan::guarded_trailing_zeros(func)
            } else {
                HashSet::default()
            },
            register_only_frame,
            buffered: false,
            saved,
            next_block: None,
            emitted: Vec::new(),
            features,
            feature_error: None,
            out: Output::new(structured),
            uses_trap: false,
            saturations: Vec::new(),
            float_masks: 0,
            float_literals: BTreeSet::new(),
            vector_constants: Vec::new(),
            debug: false,
            unwind_tables: crate::UnwindTables::All,
            function_sections: false,
            source_locs: dwarf::SourceLocations::default(),
            copies: Vec::new(),
            arg_places: sysv::Placement::default(),
            bare_name: bare_label(&func.name),
        };
        compiler.prepare_rflags_regions().map_err(err)?;
        compiler.prepare_string_port_io().map_err(err)?;
        if !compiler.dispatch_tails.is_empty()
            && compiler.selection.dispatch_spill_optimizations
            && !func.attrs.preserve_memory_faults
        {
            compiler.plan_byte_fetches(facts.raw_uses());
        }
        Ok(compiler)
    }

    fn static_frame_bytes(&self) -> usize {
        if !self.debug
            && !self.func.attrs.frame_pointer
            && crate::lowering::identity_tail_callee(self.func).is_some()
        {
            return 0;
        }
        self.frame_size + 8 * (self.saved.len() + usize::from(!self.frameless))
    }

    /// Appends the function's assembly to `out`; gives where its lexical
    /// scopes begin and end.
    fn compile(
        mut self,
        out: &mut Output,
        emit_comments: bool,
    ) -> Result<Vec<(String, Option<DebugScope>)>, CodegenError> {
        profiling::scope!("instruction-lowering");
        let func = self.func;
        let name = &func.name;
        let symbol = name.clone();
        function_entry(func, out, self.function_sections, self.goal);
        let merge_tails = self.late_tail_merge && !self.debug;
        // Copy, reload and constant cleanup after allocation. Optimized speed
        // code also runs it; only Size biases the frame.
        let compact_moves = (self.size_preset || self.selection.trees)
            && !func.attrs.optnone
            && !self.debug
            // Each pass keeps the template in place and all registers live
            // into it. Size also moves the frame base that templates may name.
            && !(self.size_preset && self.has_inline_asm)
            && self.symbols.module.assembly.is_empty();
        let bias_frame = compact_moves
            && self.size_preset
            && self.frame_size >= 128
            && !self.frameless
            && self.frame_register.is_none()
            && (!self.features.avx512f || func.attrs.x86_no_sse)
            && !func.attrs.frame_pointer
            && !func.attrs.naked
            && !func.attrs.interrupt
            && !func.attrs.preserve_memory_faults
            && !func.sig.returns_twice
            && !func.sig.variadic
            && func.personality.is_none()
            && func.layout_insts().all(|(_, i)| {
                let data = func.inst_data(i);
                match data {
                    InstData::Intrinsic { id, .. } => matches!(
                        id,
                        Intrinsic::Memcpy
                            | Intrinsic::Memmove
                            | Intrinsic::Memset
                            | Intrinsic::Memcmp
                            | Intrinsic::LifetimeStart
                            | Intrinsic::LifetimeEnd
                            | Intrinsic::StackAlloc
                    ),
                    InstData::ReturnCall { .. }
                    | InstData::ReturnCallIndirect { .. }
                    | InstData::X86RflagsRegion { .. } => false,
                    _ => !crate::lowering::returns_twice(func, data),
                }
            });
        // Jump tables shrink in the finished function, whatever the output is.
        let shorten_tables = self.size_preset
            && !func.attrs.optnone
            && !self.debug
            && !self.has_inline_asm
            && func
                .blocks()
                .filter_map(|block| func.block_insts(block).last())
                .any(|&inst| matches!(func.inst_data(inst), InstData::Switch { .. }));
        let buffer_code = merge_tails || compact_moves || shorten_tables;
        let mut comment = (emit_comments || (buffer_code && matches!(out, Output::Text(..))))
            .then(crate::text::Text::default);
        self.buffered = buffer_code;
        if buffer_code {
            // Allow one machine instruction and, for assembly, one comment
            // per IR instruction, plus room for the function prologue.
            let count = func.layout_insts().size_hint().0;
            self.out = Output::Structured(keel_asm_ir::Program {
                items: Vec::with_capacity(8 + count * (1 + usize::from(comment.is_some()))),
            });
        } else {
            self.out.begin_function(out);
        }
        if self.debug {
            self.source_locs.prologue(&mut self.out, func, ".L");
        }
        self.cfi(Cfi::Start);
        if let Some(callee) = (!self.debug && !func.attrs.frame_pointer)
            .then(|| crate::lowering::identity_tail_callee(func))
            .flatten()
        {
            self.cfi(Cfi::DefCfa {
                register: 7,
                offset: 8,
            });
            self.call_function(Opcode::Jmp, callee);
        } else {
            if self.frameless {
                self.cfi(Cfi::DefCfa {
                    register: 7,
                    offset: 8,
                });
                if compact_moves && self.rsp_frame {
                    self.guarded_identity_tail();
                }
            } else {
                self.emit(Opcode::Push, [asm_arg(r64(5))]);
                self.cfi(Cfi::DefCfaOffset(16));
                self.cfi(Cfi::Offset {
                    register: 6,
                    offset: -16,
                });
                self.emit(Opcode::Mov, [asm_arg(r64(5)), asm_arg(r64(4))]);
                self.cfi(Cfi::DefCfaRegister(6));
            }
            for k in 0..self.saved.len() {
                let r = self.saved[k];
                self.emit(Opcode::Push, [asm_arg(r64(r))]);
                let cfa_offset = if self.frameless {
                    let offset = 16 + 8 * k as u64;
                    self.cfi(Cfi::DefCfaOffset(offset));
                    offset
                } else {
                    24 + 8 * k as u64
                };
                self.cfi(Cfi::Offset {
                    register: dwarf_register(r),
                    offset: -(cfa_offset as i64),
                });
            }
            if self.frame_size > 0 {
                if self.register_only_frame {
                    debug_assert_eq!(self.frame_size, 8);
                    // Account for the return address and callee-saved pushes at calls.
                    self.emit(Opcode::Push, [asm_arg(r64(RAX))]);
                    self.cfi(Cfi::DefCfaOffset(self.rsp_cfa_offset()));
                } else {
                    self.emit(Opcode::Sub, [asm_arg(r64(4)), asm_arg(self.frame_size)]);
                    if self.rsp_frame {
                        self.cfi(Cfi::DefCfaOffset(self.rsp_cfa_offset()));
                    }
                }
            }
            if let Some(r) = self.frame_register {
                self.emit(
                    Opcode::And,
                    [asm_arg(r64(4)), asm_arg(-(self.frame_align as i64))],
                );
                self.emit(Opcode::Mov, [asm_arg(r64(r)), asm_arg(r64(4))]);
            }
            if compact_moves && self.selection.dispatch_spill_optimizations {
                self.rematerialize_frame_addresses();
            }
            self.entry();

            // Only reachable blocks, in the order the allocator numbered them.
            let order = std::mem::take(&mut self.order);
            let aligned_loops =
                if self.goal == crate::CodegenGoal::Size || func.attrs.x86_no_loop_alignment {
                    Default::default()
                } else {
                    crate::word_compare_loops::headers(func, &self.selection)
                };
            self.emitted = vec![0; func.num_blocks()];
            for (i, &block) in order.iter().enumerate() {
                self.load_base = None;
                self.next_block = order.get(i + 1).copied();
                self.emitted[block.index()] = i as u32 + 1;
                if aligned_loops.contains(&block) {
                    // A 32-byte fetch boundary costs at most 31 bytes per header.
                    self.out.align(5);
                }
                self.out.block_label(&func.name, self.bare_name, block);
                for &inst in func.block_insts(block) {
                    self.out.inst_comment(func, inst, comment.as_mut());
                    if self.debug {
                        self.source_locs
                            .instruction(&mut self.out, func, ".L", inst);
                    }
                    self.allocated_inst(inst);
                }
            }
            self.current_inst = None;
            self.audited_scratch = false;
            for saturation in std::mem::take(&mut self.saturations) {
                self.saturate(saturation);
            }
            if self.uses_trap {
                self.out.label(format!(".L{name}_trap"));
                self.emit(Opcode::Ud2, []);
            }
        }
        self.out.label(format!(".L{name}_end"));
        self.cfi(Cfi::End);
        self.out.directive(Directive::Size {
            name: symbol.clone(),
            expression: Expression::difference(".", symbol),
        });
        // Keep masks with their function, including function sections and COMDATs.
        // They follow the size and unwind range and are never executed.
        for (flag, suffix, bits) in [
            (1, "fabs32", 0x7fff_ffff_7fff_ffffu64),
            (2, "fabs64", 0x7fff_ffff_ffff_ffffu64),
            (4, "sign32", 0x8000_0000_8000_0000u64),
            (8, "sign64", 0x8000_0000_0000_0000u64),
        ] {
            if self.float_masks & flag != 0 {
                self.out.align(4);
                self.out.label(format!(".L{name}_{suffix}"));
                self.out.bytes(&bits.to_le_bytes());
                self.out.bytes(&bits.to_le_bytes());
            }
        }
        let mut align = 0;
        for &(single, bits) in &self.float_literals {
            let bytes = &bits.to_le_bytes()[..if single { 4 } else { 8 }];
            if align != bytes.len() {
                align = bytes.len();
                self.out.align(align.trailing_zeros());
            }
            self.out.label(float_literal_label(name, single, bits));
            self.out.bytes(bytes);
        }
        for (i, bytes) in self.vector_constants.iter().enumerate() {
            self.out.align(5);
            self.out.label(format!(".L{name}_vector{i}"));
            self.out.bytes(bytes);
        }
        if let Some(message) = self.feature_error {
            return Err(CodegenError {
                func: name.clone(),
                message,
            });
        }
        let spill_frame = (compact_moves
            && self.alloc.spill_slots != 0
            && (!self.frameless || self.rsp_frame)
            && self.frame_register.is_none()
            && !func.attrs.naked
            && !func.attrs.interrupt
            && !func.attrs.preserve_memory_faults
            && !func.layout_insts().any(|(_, i)| {
                matches!(
                    func.inst_data(i),
                    InstData::Intrinsic {
                        id: Intrinsic::FrameAddress | Intrinsic::StackSave,
                        ..
                    }
                )
            }))
        .then(|| spill_reuse::Frame {
            rbp_to_rsp: (!self.rsp_frame)
                .then_some((self.frame_size + 8 * self.saved.len()) as i128),
            start: self.spill_base as i128,
            end: self.packed_scalar_homes.last().map_or(
                self.spill_base + 8 * self.alloc.spill_slots as usize,
                |&(offset, bits)| offset + usize::from(bits / 8),
            ) as i128,
            rsp_relative: self.short_frame || self.rsp_frame,
        });
        if let Output::Structured(program) = &mut self.out {
            if compact_moves || merge_tails {
                keel_asm::x86::InstructionSizer::with_reused(self.features, |sizer| {
                    if compact_moves {
                        let call_inputs = late_moves::call_inputs(program, &self.late_call_inputs);
                        constant_reuse::shorten(program, sizer);
                        spill_reuse::shorten(program, func, spill_frame, sizer);
                        let forward_copies = !func.attrs.naked
                            && !func.attrs.interrupt
                            && !func.attrs.preserve_memory_faults;
                        let across_blocks = forward_copies
                            && func.personality.is_none()
                            && !func.sig.returns_twice
                            && !func.layout_insts().any(|(_, inst)| {
                                lowering::returns_twice(func, func.inst_data(inst))
                            });
                        let mut return_gprs = late_moves::C_RETURN_GPRS;
                        if func.sig.cc == CallConv::Fast && func.sig.returns.len() > 2 {
                            for loc in
                                sysv::multi_result_locs(&func.sig).expect("preflight checked it")
                            {
                                if let Loc::Reg(register) = loc {
                                    return_gprs |= 1 << register;
                                }
                            }
                        }
                        if forward_copies {
                            late_moves::forward(
                                program,
                                sizer,
                                across_blocks,
                                return_gprs,
                                &call_inputs,
                            );
                        }
                        late_moves::compact(program, across_blocks, return_gprs, &call_inputs);
                        if forward_copies {
                            late_moves::shorten_zero_extended(program);
                        }
                        if across_blocks {
                            late_moves::fold_loads(
                                program,
                                sizer,
                                return_gprs,
                                &call_inputs,
                                !self.fast_allocation,
                            );
                            if self.goal == crate::CodegenGoal::Speed && func.num_blocks() >= 5 {
                                byte_ranges::fold(program, func);
                            }
                            if self.selection.mask_tests.values().any(|(source, _)| {
                                matches!(source, crate::select::MaskTestSource::EqualBytes { .. })
                            }) {
                                late_moves::hoist_scan_words(program, func);
                            }
                            if !self.fast_allocation {
                                late_moves::reuse_result_flags(program);
                            }
                        }
                    }
                    // Finish fixed-frame displacement changes before pricing short jumps.
                    if bias_frame && self.short_frame {
                        biased_frame::shorten(
                            program,
                            self.frame_size + 8 * self.saved.len(),
                            &self.saved,
                        );
                    }
                    if merge_tails {
                        let share_calls = !func.attrs.naked
                            && !func.attrs.interrupt
                            && !func.attrs.preserve_memory_faults
                            && !func.layout_insts().any(|(_, inst)| {
                                lowering::returns_twice(func, func.inst_data(inst))
                            });
                        late_tails::merge(program, name, sizer, !self.short_frame, share_calls);
                    }
                });
            }
            if bias_frame && !self.short_frame {
                biased_frame::shorten(program, self.frame_size + 8 * self.saved.len(), &self.saved);
            }
            jump_tables::shorten(program, &self.jump_tables);
            if buffer_code
                && !self.frameless
                && !self.register_only_frame
                && (self.unwind_tables == crate::UnwindTables::All || func.personality.is_some())
            {
                epilogue_cfi::add(program);
            }
        }
        self.out.end_function(out);
        if !self.address_tables.is_empty() {
            // Separate tables follow the same collection boundary as their code.
            let section = if crate::metadata::leaves_elf_text(func, self.function_sections, true) {
                format!(".data.rel.ro.keel.jumptable.{name}")
            } else {
                ".data.rel.ro".into()
            };
            out.directive(Directive::ElfSection {
                name: section,
                flags: 3,
                nobits: false,
            });
            out.align(3);
            for (table, labels) in self.address_tables {
                out.label(table);
                for label in labels {
                    out.integer(8, Expression::symbol(label));
                }
            }
        }
        Ok(self.source_locs.scope_marks)
    }

    /// Moves the parameters to their places. Arguments arrive in
    /// registers, some of which are allocatable, so they move as one
    /// parallel copy; before it, nothing may write an argument register,
    /// so what is read from them directly comes first:
    ///
    /// - a variadic function saves every argument register to its save
    ///   area, where `va_arg` finds them (the vector ones only if `al`,
    ///   the count the caller passes, is non-zero);
    /// - an `sret` address in rdi is kept, to return in rax;
    /// - a struct in registers is stored to memory, and its parameter is
    ///   that memory's address.
    ///
    /// Stack parameters are in the caller's frame, above the return
    /// address, and load after the copy: one may be allocated to an
    /// argument register.
    fn entry(&mut self) {
        let func = self.func;
        let Some(entry) = func.entry_block() else {
            return;
        };
        if let Some(area) = self.reg_save {
            for (k, &r) in sysv::INT_ARGS.iter().enumerate() {
                let at = self.frame(area + 8 * k);
                self.emit(Opcode::Mov, [asm_arg(sized(at, 64)), asm_arg(r64(r))]);
            }
            if !func.attrs.x86_no_sse {
                let skip = format!(".L{}_saved", func.name);
                self.emit(Opcode::Test, [asm_arg(r8(0)), asm_arg(r8(0))]);
                self.emit(Opcode::Jcc(4), [asm_arg(&skip)]);
                for k in 0..8 {
                    let at = self.frame(area + 48 + 16 * k);
                    self.emit(
                        Opcode::Movaps,
                        [asm_arg(sized(at, 128)), asm_arg(xmm(k as u8))],
                    );
                }
                self.out.label(skip);
            }
        }
        if let Some(slot) = self.sret_ptr {
            let at = self.frame(slot);
            self.emit(Opcode::Mov, [asm_arg(sized(at, 64)), asm_arg(r64(7))]);
        }
        let params = func.block_params(entry).to_vec();
        let locs = self.named.locs.clone();
        // What happens after the copy: a stack parameter loads, a struct's
        // parameter gets the address of its bytes.
        enum Later {
            Load(Loc, Type, Memory),
            Address(Loc, Memory),
        }
        let (mut moves, mut later) = (Vec::new(), Vec::new());
        for (i, (param, loc)) in params.into_iter().zip(locs).enumerate() {
            let Some(dst) = self
                .alloc
                .param_loc(entry, crate::regalloc::ValuePart::low(param))
            else {
                continue;
            };
            let abi_param = &func.sig.params[i];
            match loc {
                ArgLoc::Value(Slot::Regs(lo, high)) => {
                    moves.push((dst, lo));
                    if let Some(hi) = self
                        .alloc
                        .param_loc(entry, crate::regalloc::ValuePart::high(param))
                    {
                        moves.push((hi, high.expect("an i128 in two registers")));
                    }
                }
                ArgLoc::Value(Slot::Stack(offset)) => {
                    let at = |o: u32| self.incoming_stack(offset + o);
                    match self
                        .alloc
                        .param_loc(entry, crate::regalloc::ValuePart::high(param))
                    {
                        Some(hi) => {
                            later.push(Later::Load(dst, Type::I64, at(0)));
                            later.push(Later::Load(hi, Type::I64, at(8)));
                        }
                        None => later.push(Later::Load(dst, abi_param.ty, at(0))),
                    }
                }
                ArgLoc::SretX87 => {
                    let area = self.param_areas[i].expect("planned x87 result object");
                    later.push(Later::Address(dst, self.frame(area)));
                }
                ArgLoc::SretMemory => moves.push((dst, Loc::Reg(RDI))),
                ArgLoc::InRegs(regs)
                    if abi_param.layout().and_then(sysv::register_vector).is_some() =>
                {
                    let ty = abi_param.layout().and_then(sysv::register_vector).unwrap();
                    let area = self.param_areas[i].expect("planned");
                    self.emit(
                        movs(ty),
                        [
                            asm_arg(sized(self.frame(area), ptr(ty))),
                            asm_arg(simd(loc_reg(regs[0].loc), ty)),
                        ],
                    );
                    later.push(Later::Address(dst, self.frame(area)));
                }
                ArgLoc::InRegs(regs) => {
                    let area = self.param_areas[i].expect("planned");
                    for sysv::RegPiece { offset, loc: r } in regs {
                        let at = sized(self.frame(area + offset as usize), 64);
                        match r {
                            Loc::Reg(r) => self.emit(Opcode::Mov, [asm_arg(at), asm_arg(r64(r))]),
                            _ => self.emit(Opcode::Movsd, [asm_arg(at), asm_arg(xmm(loc_reg(r)))]),
                        }
                    }
                    later.push(Later::Address(dst, self.frame(area)));
                }
                ArgLoc::SretRegs(_) => {
                    let area = self.param_areas[i].expect("planned");
                    later.push(Later::Address(dst, self.frame(area)));
                }
                ArgLoc::OnStack(offset) => {
                    later.push(Later::Address(dst, self.incoming_stack(offset)));
                }
            }
        }
        self.parallel_copy(&moves);
        for step in later {
            match step {
                Later::Load(dst, ty, at) => self.load_into(dst, ty, &at),
                Later::Address(Loc::Remat(_), _) => {}
                Later::Address(dst, at) => self.address(dst, &at),
            }
        }
    }

    fn selected(&mut self, result: Option<Value>, matched: crate::select::Match) {
        let ty = self.ty(matched.args[0]);
        let a = self.use_reg(matched.args[0], self.scratch0());
        // Reuse the same register for both address terms, including a single
        // reload when the input spills. LEA itself neither reads nor sets flags.
        if let crate::select::Machine::LeaMul3 { displacement } = matched.machine {
            let mut at = memory(r64(a), i128::from(displacement));
            at.index = Some(r64(a));
            at.scale = 2;
            let d = self.def_reg(result);
            self.emit(Opcode::Lea, [asm_arg(wide(d, ty)), asm_arg(&at)]);
            self.def_done(result, d);
            return;
        }
        let b = if matched.args[0] == matched.args[1] {
            a
        } else {
            self.use_reg(matched.args[1], self.scratch1())
        };
        let d = self.def_reg(result);
        self.emit(
            Opcode::Lea,
            [
                asm_arg(wide(d, ty)),
                asm_arg(indexed(r64(a), r64(b), 1u8 << matched.shift)),
            ],
        );
        self.def_done(result, d);
    }

    #[inline]
    fn allocated_inst(&mut self, inst: Inst) {
        self.current_inst = Some(inst);
        self.audited_scratch = self.selection.declared_gpr_effect(inst).is_some();
        self.allocation_index = self.alloc.edits.instruction_index(inst);
        if self.load_base.is_some() && !self.selection.covered(inst) {
            match self.func.inst_data(inst) {
                InstData::Load { .. } | InstData::Store { .. }
                    if self.selection.owner(inst).is_none() => {}
                // These only use RCX through the ordinary scratch reloads.
                InstData::Iconst { .. } => {}
                InstData::Binary {
                    op:
                        BinaryOp::Iadd
                        | BinaryOp::Isub
                        | BinaryOp::And
                        | BinaryOp::Or
                        | BinaryOp::Xor
                        | BinaryOp::Imul,
                    ..
                } if self.selection.owner(inst).is_none() => {}
                _ => self.load_base = None,
            }
        }
        self.with_instruction_moves(|this| this.inst(inst));
    }

    /// Lowers an instruction that selection or a backend cover claimed;
    /// gives whether there was one.
    fn cover(&mut self, inst: Inst, result: Option<Value>) -> bool {
        use crate::cover::Cover;
        let func = self.func;
        if self.selection.covered(inst) {
            return true;
        }
        match self.selection.owner(inst) {
            Some(Cover::PackedAbs) => {
                let value = self.packed_absolute_values[&inst];
                self.vector_absolute(value, result);
            }
            Some(Cover::X86PackedSign) => match self.packed_sign_values[&inst] {
                packed_sign::Plan::Positive(x) => self.vector_positive64(x, result),
                packed_sign::Plan::Select { x, otherwise } => {
                    self.vector_sign_select(x, otherwise, result)
                }
            },
            Some(Cover::X86PackedAndNot) => {
                let args = self.packed_and_not[&inst];
                self.vector_and_not(args, result);
            }
            Some(Cover::X86FloatLiteral) => {
                let InstData::Binary { op, .. } = *func.inst_data(inst) else {
                    unreachable!("selected float arithmetic")
                };
                self.float_literal_binary(op, self.literal_operands[&inst], result);
            }
            Some(Cover::X86WideExtend) => {
                let InstData::Binary { op, args } = *func.inst_data(inst) else {
                    unreachable!("selected i128 operation")
                };
                self.extended_i128(op, args, self.wide_integers.extended[&inst], result);
            }
            Some(Cover::X86WideExtract) => {
                self.wide_extract(self.wide_integers.extracts[&inst], result);
            }
            Some(Cover::X86PackedPositive) => {
                let addr = self.packed_positive_values[&inst];
                self.vector_positive32(addr, result);
            }
            Some(Cover::X86ExtendedLoad) => {
                let (addr, ty, signed) = self.selection.extended_loads[&inst];
                self.extended_load(addr, ty, signed, result);
            }
            Some(Cover::X86PackedWideLoad) => {
                // Materialize every address leaf before writing the allocated
                // full YMM destination; normal completion handles spills.
                let addr = self.packed_low_loads[&inst];
                let at = self.mem(addr, S0, Type::Vector(keel_ir::VectorType::I32x4));
                let d = self.def_freg(result);
                self.emit(
                    Opcode::V3(keel_asm_ir::x86::V3Opcode::Vpmovsxdq),
                    [asm_arg(simd_width(d, 256)), asm_arg(&at)],
                );
                self.def_done(result, d);
            }
            Some(Cover::X86PackedLowLoad) => {
                let addr = self.packed_low_loads[&inst];
                let at = self.mem(addr, S0, Type::I64);
                let d = self.def_freg(result);
                let opcode = if matches!(
                    func.inst_data(inst),
                    InstData::Convert {
                        op: ConvertOp::SwidenLow,
                        ..
                    }
                ) {
                    Opcode::V2(keel_asm_ir::x86::V2Opcode::Pmovsxdq)
                } else {
                    Opcode::Movq
                };
                self.emit(opcode, [asm_arg(xmm(d)), asm_arg(&at)]);
                self.def_done(result, d);
            }
            Some(Cover::X86LeaMul3 | Cover::X86ScaledShiftCount) => {
                let matched = self.selection.matches[&inst].clone();
                self.selected(result, matched);
            }
            // The root's own lowering reads these covers' plans. Address
            // covers own the covered `ptradd`, which never reaches here.
            Some(
                Cover::OffsetAddress
                | Cover::BoundedSwitch
                | Cover::IndexedAddress
                | Cover::ZeroTest
                | Cover::X86DivisionRemainder
                | Cover::X86MemoryIncrement
                | Cover::X86BinaryMemory
                | Cover::X86CompareMemory
                | Cover::CompareBranch
                | Cover::X86MaskTest
                | Cover::X86SelectCompare,
            ) => return false,
            Some(
                cover @ (Cover::Aarch64MaskTest
                | Cover::Aarch64RotateImmediate
                | Cover::Aarch64Bfi
                | Cover::Aarch64Ubfx
                | Cover::Aarch64MultiplyShift
                | Cover::Aarch64Abs
                | Cover::Aarch64AbsDiff
                | Cover::Aarch64PackedMinmax
                | Cover::Aarch64CompareChain
                | Cover::Aarch64ExtendedAdd
                | Cover::Aarch64SelectCompare
                | Cover::Aarch64PackedLowLoad
                | Cover::Aarch64ExtendedLoad
                | Cover::Aarch64ReplicateLoad
                | Cover::Aarch64VectorImmediate
                | Cover::Aarch64AddCarry
                | Cover::Aarch64VectorMla
                | Cover::Aarch64WideningAdd),
            ) => unreachable!("AArch64 cover {} on x86", cover.name()),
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

    /// Lowers one instruction: through a cover that claimed it, a wide or
    /// target-specific family, or its instruction family.
    fn inst(&mut self, inst: Inst) {
        let func = self.func;
        let result = func.inst_results(inst).first().copied();
        let data = func.inst_data(inst);
        if self.cover(inst, result)
            || (self.has_i128 && self.lower_i128(inst, data, result))
            || (self.wide_vectors
                && (self.avx512_float(data, result)
                    || self.avx512_reduce(data, result)
                    || self.avx512(inst, data, result)
                    || self.avx256(inst, data, result)))
            || (self.has_f80 && self.f80_inst(inst, result))
        {
            return;
        }
        crate::lowering::dispatch_instruction!(self, inst, result, *data, {
            InstData::Intrinsic { id, ref args } => self.intrinsic(inst, id, args, result),
            InstData::InlineAsm { ref args, .. } => self.native_inline_asm(inst, args),
            InstData::X86RflagsRegion { ref args, .. } => self.native_rflags_region(inst, args),
            InstData::VaArg { ty, list, .. } => self.va_arg(inst, ty, list, result),
            InstData::AggregateVaArg {
                ref layout,
                list,
                home,
                x86_vector_abi,
            } => self.aggregate_va_arg(inst, layout, list, home, x86_vector_abi, result),
            InstData::Invoke { .. }
            | InstData::LandingPad { .. }
            | InstData::EhTypeid { .. }
            | InstData::Neon { .. } => unreachable!("rejected in `new`"),
        });
    }

    /// The next variadic argument from the `va_list` at `list`: from the
    /// register save area while registers of its class are left (the
    /// offset is below 48 for general ones, 176 for vector ones), then from
    /// the stack, 8 bytes each. Its address ends up in rax.
    fn va_arg(&mut self, inst: Inst, ty: Type, list: Value, result: Option<Value>) {
        if ty.bytes().is_some_and(|bytes| bytes >= 32)
            || ty == Type::Vector(keel_ir::VectorType::F64x1)
        {
            // __m256 and explicitly proven producer f64x1 are overflow-only.
            // Preflight requires explicit matching local va_start provenance.
            let bytes = ty.bytes().expect("sized overflow vector");
            let p = r64(self.use_reg(list, S2));
            self.emit(
                Opcode::Mov,
                [asm_arg(r64(S0)), asm_arg(sized(memory(p, 8), 64))],
            );
            if bytes >= 32 {
                self.emit(
                    Opcode::Add,
                    [asm_arg(r64(S0)), asm_arg(i64::from(bytes - 1))],
                );
                self.emit(Opcode::And, [asm_arg(r64(S0)), asm_arg(-i64::from(bytes))]);
            }
            self.emit(
                Opcode::Lea,
                [
                    asm_arg(r64(S1)),
                    asm_arg(memory(r64(S0), i128::from(bytes))),
                ],
            );
            self.emit(
                Opcode::Mov,
                [asm_arg(sized(memory(p, 8), 64)), asm_arg(r64(S1))],
            );
            let d = self.def_freg(result);
            self.load_into(Loc::FReg(d), ty, &memory(r64(S0), 0));
            self.def_done(result, d);
            return;
        }
        let p = r64(self.use_reg(list, S2));
        let (field, end, step) = if ty.is_float() || ty.is_vector() {
            (4, 176, 16)
        } else {
            (0, 48, 8)
        };
        let (stack, load) = (
            self.inst_label(inst, "stack"),
            self.inst_label(inst, "load"),
        );
        self.emit(
            Opcode::Mov,
            [
                asm_arg(r32(1)),
                asm_arg(sized(memory(p, (field) as i128), 32)),
            ],
        );
        self.emit(Opcode::Cmp, [asm_arg(r32(1)), asm_arg(end)]);
        self.emit(Opcode::Jcc(3), [asm_arg(&stack)]);
        self.emit(
            Opcode::Mov,
            [asm_arg(r64(0)), asm_arg(sized(memory(p, 16i128), 64))],
        );
        self.emit(Opcode::Add, [asm_arg(r64(0)), asm_arg(r64(1))]);
        self.emit(Opcode::Add, [asm_arg(r32(1)), asm_arg(step)]);
        self.emit(
            Opcode::Mov,
            [
                asm_arg(sized(memory(p, (field) as i128), 32)),
                asm_arg(r32(1)),
            ],
        );
        self.emit(Opcode::Jmp, [asm_arg(&load)]);
        self.out.label(stack);
        self.emit(
            Opcode::Mov,
            [asm_arg(r64(0)), asm_arg(sized(memory(p, 8i128), 64))],
        );
        if ty.is_vector() && ty.bytes() == Some(16) {
            self.emit(Opcode::Add, [asm_arg(r64(S0)), asm_arg(15)]);
            self.emit(Opcode::And, [asm_arg(r64(S0)), asm_arg(-16)]);
        }
        self.emit(
            Opcode::Lea,
            [
                asm_arg(r64(S1)),
                asm_arg(memory(
                    r64(S0),
                    if ty.is_vector() {
                        i128::from(ty.bytes().unwrap())
                    } else {
                        8
                    },
                )),
            ],
        );
        self.emit(
            Opcode::Mov,
            [asm_arg(sized(memory(p, 8i128), 64)), asm_arg(r64(1))],
        );
        self.out.label(load);
        if ty.is_vector() {
            let d = self.def_freg(result);
            self.load_into(Loc::FReg(d), ty, &memory(r64(S0), 0));
            self.def_done(result, d);
        } else if ty.is_float() {
            let d = self.def_freg(result);
            self.emit(
                Opcode::Movsd,
                [asm_arg(xmm(d)), asm_arg(sized(memory(r64(0), 0), 64))],
            );
            self.def_done(result, d);
        } else {
            let d = self.def_reg(result);
            self.emit(
                Opcode::Mov,
                [
                    asm_arg(reg(d, ty)),
                    asm_arg(sized(memory(r64(0), 0), ptr(ty))),
                ],
            );
            self.def_done(result, d);
        }
    }

    /// Lowers `data` if it takes or makes an `i128`, and returns whether it
    /// did. An `i128` is a pair of 64-bit halves, each in its own register
    /// or spill slot. x86 instructions take their second operand from
    /// either, so the halves are read where they are ([`Self::half`]); the
    /// result is built in rax (low) and rdx (high) and moved out last, so
    /// every operand is read before the result is written.
    fn lower_i128(&mut self, inst: Inst, data: &InstData, result: Option<Value>) -> bool {
        let wide = |this: &Self, v: Value| this.ty(v) == Type::I128;
        let wide_result = result.is_some_and(|r| self.func.value_type(r) == Type::I128);
        match *data {
            InstData::Iconst {
                ty: Type::I128,
                imm,
            } => {
                self.materialize(S0, imm, Type::I64);
                self.materialize(S2, imm >> 63, Type::I64);
                self.pair_out(result);
            }
            InstData::Binary { op, args } if wide_result => {
                self.binary_i128(inst, op, args, result);
            }
            InstData::Unary { op, arg } if wide_result => {
                self.unary_i128(inst, op, arg);
                self.pair_out(result);
            }
            InstData::Icmp { cond, args } if wide(self, args[0]) => {
                let [a0, a1] = self.halves(args[0]);
                let [b0, b1] = self.halves(args[1]);
                let (cond, swap) = lowering::wide_compare(cond);
                match cond {
                    // Equal if both halves are: their XORs are zero.
                    IntCC::Eq | IntCC::Ne => {
                        self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(a0)]);
                        self.emit(Opcode::Xor, [asm_arg(r64(0)), asm_arg(b0)]);
                        self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(a1)]);
                        self.emit(Opcode::Xor, [asm_arg(r64(2)), asm_arg(b1)]);
                        self.emit(Opcode::Or, [asm_arg(r64(0)), asm_arg(r64(2))]);
                    }
                    // a - b, with the borrow of the low halves feeding the
                    // high: the flags compare all 128 bits. a > b is b < a,
                    // and a <= b is b >= a: compare swapped.
                    _ => {
                        let ((x0, x1), (y0, y1)) = if swap {
                            ((b0, b1), (a0, a1))
                        } else {
                            ((a0, a1), (b0, b1))
                        };
                        self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(x0)]);
                        self.emit(Opcode::Cmp, [asm_arg(r64(0)), asm_arg(y0)]);
                        self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(x1)]);
                        self.emit(Opcode::Sbb, [asm_arg(r64(2)), asm_arg(y1)]);
                    }
                }
                let d = self.def_reg(result);
                self.emit(Opcode::Setcc(condition(cond_code(cond))), [asm_arg(r8(d))]);
                self.def_done(result, d);
            }
            InstData::Select { args } if wide(self, args[1]) => {
                if wide(self, args[0]) {
                    let [c0, c1] = self.halves(args[0]);
                    self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(c0)]);
                    self.emit(Opcode::Or, [asm_arg(r64(0)), asm_arg(c1)]);
                } else {
                    self.test_condition(inst, args[0]);
                }
                let [t0, t1] = self.halves(args[1]);
                let [f0, f1] = self.halves(args[2]);
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(f0)]);
                self.emit(Opcode::Cmovcc(5), [asm_arg(r64(0)), asm_arg(t0)]);
                self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(f1)]);
                self.emit(Opcode::Cmovcc(5), [asm_arg(r64(2)), asm_arg(t1)]);
                self.pair_out(result);
            }
            InstData::Convert {
                op: op @ (ConvertOp::Sext | ConvertOp::Uext),
                ty: Type::I128,
                arg,
            } => {
                let from = self.ty(arg);
                let a = self.use_reg(arg, S0);
                let signed = op == ConvertOp::Sext;
                match (from, signed) {
                    (Type::I64, _) => self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(r64(a))]),
                    (Type::I32, true) => {
                        self.emit(Opcode::Movsxd, [asm_arg(r64(0)), asm_arg(r32(a))])
                    }
                    (Type::I32, false) => {
                        self.emit(Opcode::Mov, [asm_arg(r32(0)), asm_arg(r32(a))])
                    }
                    (_, true) => self.emit(Opcode::Movsx, [asm_arg(r64(0)), asm_arg(reg(a, from))]),
                    (_, false) => {
                        self.emit(Opcode::Movzx, [asm_arg(r32(0)), asm_arg(reg(a, from))])
                    }
                }
                if signed {
                    self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(r64(0))]);
                    self.emit(Opcode::Sar, [asm_arg(r64(2)), asm_arg(63i128)]);
                } else {
                    self.emit(Opcode::Xor, [asm_arg(r32(2)), asm_arg(r32(2))]);
                }
                self.pair_out(result);
            }
            InstData::Load {
                ty: Type::I128,
                addr,
                ..
            } => {
                let a = r64(self.use_reg(addr, S1));
                self.emit(
                    Opcode::Mov,
                    [asm_arg(r64(0)), asm_arg(sized(memory(a, 0), 64))],
                );
                self.emit(
                    Opcode::Mov,
                    [asm_arg(r64(2)), asm_arg(sized(memory(a, 8i128), 64))],
                );
                self.pair_out(result);
            }
            InstData::Store { value, addr, .. } if wide(self, value) => {
                let [v0, v1] = self.halves(value);
                let a = r64(self.use_reg(addr, S1));
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(v0)]);
                self.emit(
                    Opcode::Mov,
                    [asm_arg(sized(memory(a, 0), 64)), asm_arg(r64(0))],
                );
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(v1)]);
                self.emit(
                    Opcode::Mov,
                    [asm_arg(sized(memory(a, 8i128), 64)), asm_arg(r64(0))],
                );
            }
            // The carry or borrow of the low halves feeds the high; the
            // flags then describe the whole 128 bits. Multiplication is
            // rejected in `new`.
            InstData::Overflow { op, args } if wide(self, args[0]) => {
                let [a0, a1] = self.halves(args[0]);
                let [b0, b1] = self.halves(args[1]);
                let (lo, hi, code) = match op {
                    OverflowOp::Uadd => (Opcode::Add, Opcode::Adc, "c"),
                    OverflowOp::Sadd => (Opcode::Add, Opcode::Adc, "o"),
                    OverflowOp::Usub => (Opcode::Sub, Opcode::Sbb, "c"),
                    OverflowOp::Ssub => (Opcode::Sub, Opcode::Sbb, "o"),
                    OverflowOp::Umul | OverflowOp::Smul => unreachable!("rejected"),
                };
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(a0)]);
                self.emit(lo, [asm_arg(r64(0)), asm_arg(b0)]);
                self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(a1)]);
                self.emit(hi, [asm_arg(r64(2)), asm_arg(b1)]);
                self.emit(Opcode::Setcc(condition(code)), [asm_arg(r8(1))]);
                self.pair_out(result);
                let flag = self.func.inst_results(inst)[1];
                if let Some(loc) = self.defined(flag) {
                    self.emit_move(loc, Loc::Reg(S1));
                }
            }
            _ if crate::lowering::wide_atomic(self.func, data) => {
                self.atomic_i128(inst, data, result)
            }
            _ => return false,
        }
        true
    }

    /// The halves of `i128` operand `value`, low first, as operands: a
    /// register or a spill slot.
    fn halves(&self, value: Value) -> [AsmOperand; 2] {
        [self.loc(value), self.hi(value)].map(|loc| self.operand(loc))
    }

    /// Integer location `loc` as a 64-bit operand.
    fn operand(&self, loc: Loc) -> AsmOperand {
        match loc {
            Loc::Reg(r) => asm_arg(r64(r)),
            Loc::Stack(s) => asm_arg(self.slot(s)),
            Loc::FReg(_) => unreachable!("not an integer"),
            Loc::Remat(_) => unreachable!("i128 halves are not rematerialized"),
        }
    }

    /// Moves an `i128` result from rax (low) and rdx (high) to its places.
    fn pair_out(&mut self, result: Option<Value>) {
        let Some(value) = result else { return };
        if let Some(loc) = self.defined(value) {
            self.emit_move(loc, Loc::Reg(S0));
        }
        if let Some(loc) = self.defined_hi(value) {
            self.emit_move(loc, Loc::Reg(S2));
        }
    }

    /// `args[0] op args[1]` on `i128`s. A shift amount may be narrower; only
    /// its low bits count.
    fn binary_i128(&mut self, inst: Inst, op: BinaryOp, args: [Value; 2], result: Option<Value>) {
        let [a0, a1] = self.halves(args[0]);
        if let Some((_, count)) = wide_integer::literal_count(self.func, self.func.inst_data(inst))
        {
            self.shift_i128(op, [a0, a1], count);
            self.pair_out(result);
            return;
        }
        let [b0, b1] = if self.ty(args[1]) == Type::I128 {
            self.halves(args[1])
        } else {
            // A scalar shift/rotate count can be rematerialized, unlike
            // the i128 halves accepted by `operand`.
            let count = match self.loc(args[1]) {
                Loc::Remat(value) => {
                    self.rematerialize(S1, value);
                    asm_arg(r64(S1))
                }
                loc => self.operand(loc),
            };
            [count, asm_arg(0i128)]
        };
        if let Some(halves) = wide_integer::pair_opcodes(op) {
            self.pair_arithmetic(halves, [a0, a1], [b0, b1], result);
            return;
        }
        match op {
            // (a1:a0)(b1:b0) mod 2^128 = a0 b0 + 2^64 (a0 b1 + a1 b0); `mul`
            // gives the full 128-bit a0 b0 in rdx:rax.
            BinaryOp::Imul => {
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(&a0)]);
                self.emit(Opcode::Mul, [asm_arg(&b0)]);
                self.emit(Opcode::Mov, [asm_arg(r64(1)), asm_arg(a0)]);
                self.emit(Opcode::Imul, [asm_arg(r64(1)), asm_arg(b1)]);
                self.emit(Opcode::Add, [asm_arg(r64(2)), asm_arg(r64(1))]);
                self.emit(Opcode::Mov, [asm_arg(r64(1)), asm_arg(a1)]);
                self.emit(Opcode::Imul, [asm_arg(r64(1)), asm_arg(b0)]);
                self.emit(Opcode::Add, [asm_arg(r64(2)), asm_arg(r64(1))]);
            }
            // `shld`/`shrd` shift one half while filling from the other,
            // by the count modulo 64; at 64 or more (bit 6 of the count),
            // the result is the other half shifted, and zeros or the sign.
            BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr => {
                let done = self.inst_label(inst, "shifted");
                self.emit(Opcode::Mov, [asm_arg(r64(1)), asm_arg(b0)]);
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(a0)]);
                self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(a1)]);
                let (joined, other, double, single) = match op {
                    BinaryOp::Shl => (2, 0, Opcode::Shld, Opcode::Shl),
                    BinaryOp::Sshr => (0, 2, Opcode::Shrd, Opcode::Sar),
                    _ => (0, 2, Opcode::Shrd, Opcode::Shr),
                };
                self.emit(
                    double,
                    [asm_arg(r64(joined)), asm_arg(r64(other)), asm_arg(r8(1))],
                );
                self.emit(single, [asm_arg(r64(other)), asm_arg(r8(1))]);
                self.emit(Opcode::Test, [asm_arg(r8(1)), asm_arg(64i128)]);
                self.emit(Opcode::Jcc(4), [asm_arg(&done)]);
                self.emit(Opcode::Mov, [asm_arg(r64(joined)), asm_arg(r64(other))]);
                if op == BinaryOp::Sshr {
                    self.emit(Opcode::Sar, [asm_arg(r64(other)), asm_arg(63i128)]);
                } else {
                    self.emit(Opcode::Xor, [asm_arg(r32(other)), asm_arg(r32(other))]);
                }
                self.out.label(done);
            }
            // Rotating by 64 swaps the halves; then each half rotates by the
            // rest, filling from the other's original bits.
            BinaryOp::Rotl | BinaryOp::Rotr => {
                let swapped = self.inst_label(inst, "swapped");
                self.emit(Opcode::Mov, [asm_arg(r64(1)), asm_arg(b0)]);
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(a0)]);
                self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(a1)]);
                self.emit(Opcode::Test, [asm_arg(r8(1)), asm_arg(64i128)]);
                self.emit(Opcode::Jcc(4), [asm_arg(&swapped)]);
                self.emit(Opcode::Xchg, [asm_arg(r64(0)), asm_arg(r64(2))]);
                self.out.label(swapped);
                let fill = if op == BinaryOp::Rotl {
                    Opcode::Shld
                } else {
                    Opcode::Shrd
                };
                self.emit(Opcode::Mov, [asm_arg(r64(11)), asm_arg(r64(0))]);
                self.emit(fill, [asm_arg(r64(0)), asm_arg(r64(2)), asm_arg(r8(1))]);
                self.emit(fill, [asm_arg(r64(2)), asm_arg(r64(11)), asm_arg(r8(1))]);
            }
            // libgcc takes the pairs in rdi:rsi and rdx:rcx and returns
            // rdx:rax. Traps first, as for narrower types.
            BinaryOp::Udiv | BinaryOp::Sdiv | BinaryOp::Urem | BinaryOp::Srem => {
                let trap = self.trap_label();
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(&b0)]);
                self.emit(Opcode::Or, [asm_arg(r64(0)), asm_arg(&b1)]);
                self.emit(Opcode::Jcc(4), [asm_arg(&trap)]);
                if op == BinaryOp::Sdiv {
                    // MIN / -1: the divisor's halves are both all ones and
                    // the dividend is 2^127.
                    let ok = self.inst_label(inst, "divok");
                    self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(b0)]);
                    self.emit(Opcode::And, [asm_arg(r64(0)), asm_arg(b1)]);
                    self.emit(Opcode::Cmp, [asm_arg(r64(0)), asm_arg(-1i128)]);
                    self.emit(Opcode::Jcc(5), [asm_arg(&ok)]);
                    self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(a0)]);
                    self.emit(Opcode::Test, [asm_arg(r64(0)), asm_arg(r64(0))]);
                    self.emit(Opcode::Jcc(5), [asm_arg(&ok)]);
                    self.emit(
                        Opcode::Movabs,
                        [asm_arg(r64(0)), asm_arg(0x8000000000000000i128)],
                    );
                    self.emit(Opcode::Cmp, [asm_arg(r64(0)), asm_arg(a1)]);
                    self.emit(Opcode::Jcc(4), [asm_arg(trap)]);
                    self.out.label(ok);
                }
                let moves = [
                    (Loc::Reg(RDI), self.loc(args[0])),
                    (Loc::Reg(6), self.hi(args[0])),
                    (Loc::Reg(RDX), self.loc(args[1])),
                    (Loc::Reg(RCX), self.hi(args[1])),
                ];
                self.parallel_copy(&moves);
                let function = lowering::wide_division_symbol(op);
                self.call_function(Opcode::Call, function);
            }
            _ => unreachable!("{op} on i128 is rejected or not an integer operation"),
        }
        self.pair_out(result);
    }

    /// `op` on an `i128` into rdx:rax.
    fn unary_i128(&mut self, inst: Inst, op: UnaryOp, arg: Value) {
        let [a0, a1] = self.halves(arg);
        match op {
            // -x = ~x + 1: `neg` the low half sets the carry unless it was
            // zero, which the high half then absorbs.
            UnaryOp::Ineg => {
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(a0)]);
                self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(a1)]);
                self.emit(Opcode::Neg, [asm_arg(r64(0))]);
                self.emit(Opcode::Adc, [asm_arg(r64(2)), asm_arg(0i128)]);
                self.emit(Opcode::Neg, [asm_arg(r64(2))]);
            }
            UnaryOp::Bnot => {
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(a0)]);
                self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(a1)]);
                self.emit(Opcode::Not, [asm_arg(r64(0))]);
                self.emit(Opcode::Not, [asm_arg(r64(2))]);
            }
            // Scan the nearer half first. If both halves are zero, the
            // conditional move supplies the scan index that yields 128.
            UnaryOp::Clz | UnaryOp::Ctz => {
                let leading = op == UnaryOp::Clz;
                let (near, far, scan, fallback, zero_index) = if leading {
                    (a1, a0, Opcode::Bsr, "low", 127i128)
                } else {
                    (a0, a1, Opcode::Bsf, "high", 64i128)
                };
                let (fallback, done) = (
                    self.inst_label(inst, fallback),
                    self.inst_label(inst, "counted"),
                );
                self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(near)]);
                self.emit(Opcode::Test, [asm_arg(r64(2)), asm_arg(r64(2))]);
                self.emit(Opcode::Jcc(4), [asm_arg(&fallback)]);
                self.emit(scan, [asm_arg(r64(0)), asm_arg(r64(2))]);
                if leading {
                    self.emit(Opcode::Xor, [asm_arg(r32(0)), asm_arg(63i128)]);
                }
                self.emit(Opcode::Jmp, [asm_arg(&done)]);
                self.out.label(fallback);
                self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(far)]);
                self.emit(scan, [asm_arg(r64(0)), asm_arg(r64(2))]);
                self.emit(Opcode::Mov, [asm_arg(r32(1)), asm_arg(zero_index)]);
                self.emit(Opcode::Cmovcc(4), [asm_arg(r32(0)), asm_arg(r32(1))]);
                if leading {
                    self.emit(Opcode::Xor, [asm_arg(r32(0)), asm_arg(63i128)]);
                }
                self.emit(Opcode::Add, [asm_arg(r32(0)), asm_arg(64i128)]);
                self.out.label(done);
                self.emit(Opcode::Xor, [asm_arg(r32(2)), asm_arg(r32(2))]);
            }
            UnaryOp::Popcnt if !self.features.popcnt && self.func.attrs.x86_no_sse => {
                // `software_popcount` only touches S0..S2, so `a1` survives and
                // scratch S3 preserves the first limb's count without XMM.
                self.emit(Opcode::Mov, [asm_arg(r64(S0)), asm_arg(a0)]);
                self.software_popcount();
                self.emit(Opcode::Mov, [asm_arg(r64(S3)), asm_arg(r64(S0))]);
                self.emit(Opcode::Mov, [asm_arg(r64(S0)), asm_arg(a1)]);
                self.software_popcount();
                self.emit(Opcode::Add, [asm_arg(r64(S0)), asm_arg(r64(S3))]);
                self.emit(Opcode::Xor, [asm_arg(r32(S2)), asm_arg(r32(S2))]);
            }
            UnaryOp::Popcnt if !self.features.popcnt => {
                // Preserve the second limb and first count outside the GPR scratch set.
                self.emit(Opcode::Movq, [asm_arg(xmm(FS1)), asm_arg(a1)]);
                self.emit(Opcode::Mov, [asm_arg(r64(S0)), asm_arg(a0)]);
                self.software_popcount();
                self.emit(Opcode::Movq, [asm_arg(xmm(FS2)), asm_arg(r64(S0))]);
                self.emit(Opcode::Movq, [asm_arg(r64(S0)), asm_arg(xmm(FS1))]);
                self.software_popcount();
                self.emit(Opcode::Movq, [asm_arg(r64(S1)), asm_arg(xmm(FS2))]);
                self.emit(Opcode::Add, [asm_arg(r64(S0)), asm_arg(r64(S1))]);
                self.emit(Opcode::Xor, [asm_arg(r32(S2)), asm_arg(r32(S2))]);
            }
            UnaryOp::Popcnt => {
                self.emit(Opcode::Popcnt, [asm_arg(r64(0)), asm_arg(a0)]);
                self.emit(Opcode::Popcnt, [asm_arg(r64(2)), asm_arg(a1)]);
                self.emit(Opcode::Add, [asm_arg(r64(0)), asm_arg(r64(2))]);
                self.emit(Opcode::Xor, [asm_arg(r32(2)), asm_arg(r32(2))]);
            }
            UnaryOp::Bswap => {
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(a1)]);
                self.emit(Opcode::Mov, [asm_arg(r64(2)), asm_arg(a0)]);
                self.emit(Opcode::Bswap, [asm_arg(r64(0))]);
                self.emit(Opcode::Bswap, [asm_arg(r64(2))]);
            }
            _ => unreachable!("{op} is not an integer operation"),
        }
    }

    /// A `call` or `jmp` to function `name`: through the PLT if it is in
    /// another module or interposable.
    fn call_function(&mut self, opcode: Opcode, name: &str) {
        let plt = !symbol_is_dso_local(self.symbols, name, self.shared_library);
        self.out.branch_to_function(opcode, name, plt);
    }

    fn record_call_inputs(&mut self, inputs: Option<u64>) {
        if let Some(inputs) = inputs
            && let Output::Structured(program) = &self.out
            && let Some(index) = program.items.len().checked_sub(1)
        {
            self.late_call_inputs.push((index, inputs));
        }
    }

    /// Moves call arguments into their registers and the stack, for
    /// signature `sig`; any arguments past its parameters are variadic.
    /// `callee`, for an indirect call, moves into r10 in the same parallel
    /// copy, since it may be in an argument register. A tail call (`tail`)
    /// stages stack arguments locally, then copies them to the incoming area
    /// after every source has been captured.
    ///
    /// Stack arguments and struct copies come first: their sources are
    /// allocated locations, and storing them only uses the scratch
    /// registers. A struct passed in registers is loaded into staging
    /// slots, from which the parallel copy fills the registers along with
    /// the scalars: loading it straight into them could overwrite another
    /// argument's source. The XMM registers are loaded after the copy
    /// instead, if it keeps the struct's address. Values live across the call are in callee-saved
    /// registers or spill slots, so nothing needs saving.
    ///
    /// Narrow arguments marked `sext`/`uext` are extended to 32 bits in
    /// their register, which clang relies on.
    ///
    /// Returns the register result layout for `sret` and, in Size mode,
    /// the physical register inputs of an emitted ordinary call.
    fn move_args<'s>(
        &mut self,
        args: &'s keel_ir::CallArgs,
        sig: &'s keel_ir::Signature,
        callee: Option<Value>,
        tail: bool,
    ) -> (Option<AggregateResult<'s>>, Option<u64>) {
        let func = self.func;
        // Live wide values crossing a call have spill homes. Keep upper halves
        // intact whenever an argument still needs its YMM source.
        if self.wide_vectors
            && !args
                .iter()
                .any(|&v| self.ty(v).bytes().is_some_and(|bytes| bytes >= 32))
        {
            self.emit(Opcode::Vzeroupper, []);
        }
        let kind = |i: usize, arg: Value| arg_kind(func, sig, args, i, arg);
        let mut placement = std::mem::take(&mut self.arg_places);
        placement.fill_signature(sig, args.iter().enumerate().map(|(i, &arg)| kind(i, arg)));
        let compact = self.size_preset && !self.func.attrs.optnone;
        let inputs = (compact && !tail && matches!(self.out, Output::Structured(_)))
            .then(|| self.call_argument_reads(sig, args, &placement.locs));
        let mut moves = std::mem::take(&mut self.copies);
        let mut extend = Vec::new();
        let mut narrow = 0u32;
        let mut pair_loads = [None; 16];
        let mut last_pair_loads = Vec::new();
        let mut last_float_loads = Vec::new();
        let overwritten = &sysv::INT_ARGS[..usize::from(placement.ints)];
        self.vector_spills
            .retain(|&slot, _| slot < self.alloc.spill_slots || Some(slot) == self.copy_temp);
        let mut staged = self.alloc.spill_slots;
        let mut sret = None;
        // Capture every stack source below our frame before writing any
        // incoming argument byte. Byval pointers may alias or reorder those
        // bytes, or point into local homes that disappear at the jump.
        let stack_base = memory(r64(4), 0);
        let stack_bytes = placement.stack;
        for (i, (&arg, loc)) in args.iter().zip(placement.locs.drain(..)).enumerate() {
            let layout = match kind(i, arg) {
                ArgKind::ByVal(layout)
                | ArgKind::Sret(layout)
                | ArgKind::MemoryByVal(layout)
                | ArgKind::ProducerByVal(layout, _)
                | ArgKind::ProducerSret(layout, _) => Some(layout),
                ArgKind::Value(_) | ArgKind::StackValue(_) => None,
            };
            match loc {
                ArgLoc::Value(Slot::Regs(lo, high)) => {
                    if compact
                        && narrow_abi_int(self.ty(arg))
                        && let Loc::Reg(r) = lo
                    {
                        narrow |= 1 << r;
                    }
                    moves.push((lo, self.loc(arg)));
                    if self.ty(arg) == Type::I128 {
                        moves.push((high.expect("an i128 in two registers"), self.hi(arg)));
                    }
                    // Only an extension needs a register's argument again.
                    if let (Some(param), Loc::Reg(r)) =
                        (args.abi(i).or_else(|| sig.params.get(i)), lo)
                        && param.ext != ArgExt::None
                    {
                        extend.push((r, param.ty, param.ext));
                    }
                }
                ArgLoc::Value(Slot::Stack(offset)) => {
                    let at = |o: u32| offset_memory(&stack_base, i128::from(offset + o));
                    if self.ty(arg) == Type::F80 {
                        self.f80_copy(&at(0), &self.f80_home(arg));
                    } else if self.ty(arg) == Type::I128 {
                        self.store_stack_arg(self.loc(arg), &at(0));
                        self.store_stack_arg(self.hi(arg), &at(8));
                    } else if self.ty(arg).is_vector() {
                        let r = self.use_freg(arg, FS0);
                        self.emit(
                            movs(self.ty(arg)),
                            [
                                asm_arg(sized(at(0), ptr(self.ty(arg)))),
                                asm_arg(simd(r, self.ty(arg))),
                            ],
                        );
                    } else {
                        self.store_stack_arg(self.loc(arg), &at(0));
                    }
                }
                ArgLoc::OnStack(offset) => {
                    let p = self.use_reg(arg, S1);
                    let size = layout.expect("a struct").size();
                    self.copy_bytes(&memory(r64(4), i128::from(offset)), p, size);
                }
                ArgLoc::InRegs(regs) if layout.and_then(sysv::register_vector).is_some() => {
                    let ty = layout.and_then(sysv::register_vector).unwrap();
                    let p = self.use_reg(arg, S1);
                    self.emit(
                        movs(ty),
                        [
                            asm_arg(simd(FS0, ty)),
                            asm_arg(sized(memory(r64(p), 0), ptr(ty))),
                        ],
                    );
                    self.emit(
                        movs(ty),
                        [
                            asm_arg(sized(self.slot(staged), ptr(ty))),
                            asm_arg(simd(FS0, ty)),
                        ],
                    );
                    self.vector_spills.insert(staged, ptr(ty));
                    moves.push((regs[0].loc, Loc::Stack(staged)));
                    staged += ty.bytes().unwrap() / 8;
                }
                ArgLoc::InRegs(regs) => {
                    let layout = layout.expect("a struct");
                    if self.direct_integer_pairs
                        && let Some(registers) = integer_pair_registers(&regs, layout)
                    {
                        if let Some(frame) = self.fixed_pair_offset(arg) {
                            for (i, dst) in registers.into_iter().enumerate() {
                                last_pair_loads.push((dst, self.frame(frame + 8 * i)));
                            }
                        } else {
                            let base = self.loc(arg);
                            for (i, dst) in registers.into_iter().enumerate() {
                                if base == Loc::Reg(dst) {
                                    // The solver ignores self copies. Read the
                                    // unchanged base after its other consumers.
                                    last_pair_loads.push((dst, memory(r64(dst), (8 * i) as i128)));
                                } else {
                                    pair_loads[dst as usize] = Some((8 * i) as i128);
                                    moves.push((Loc::Reg(dst), base));
                                }
                            }
                        }
                        continue;
                    }
                    if let Some(registers) = integer_pair_registers(&regs, layout)
                        && let Some(slot) = self.fixed_pair_source(arg)
                    {
                        // A fixed local home is disjoint from outgoing
                        // arguments and copy staging. The parallel copy can
                        // read its two words directly into ABI registers.
                        moves.push((Loc::Reg(registers[0]), Loc::Stack(slot)));
                        moves.push((Loc::Reg(registers[1]), Loc::Stack(slot + 1)));
                        continue;
                    }
                    let size = layout.size();
                    let keeps_address =
                        !matches!(self.loc(arg), Loc::Reg(r) if overwritten.contains(&r));
                    let mut address = None;
                    for sysv::RegPiece { offset, loc: r } in regs {
                        let bytes = (size - offset).min(8);
                        if let Loc::FReg(r) = r
                            && keeps_address
                            && matches!(bytes, 4 | 8)
                        {
                            last_float_loads.push((arg, offset, bytes, r));
                            continue;
                        }
                        self.assert_default_gpr_effect();
                        let p = *address.get_or_insert_with(|| self.use_reg(arg, S1));
                        self.load_chunk(S0, p, offset, bytes);
                        self.emit(Opcode::Mov, [asm_arg(self.slot(staged)), asm_arg(r64(0))]);
                        moves.push((r, Loc::Stack(staged)));
                        staged += 1;
                    }
                }
                ArgLoc::SretMemory => moves.push((Loc::Reg(RDI), self.loc(arg))),
                ArgLoc::SretX87 if tail => {}
                ArgLoc::SretX87 => {
                    let p = self.use_reg(arg, S1);
                    let save = self.frame(self.sret_save.expect("planned x87 result destination"));
                    self.emit(Opcode::Mov, [asm_arg(sized(save, 64)), asm_arg(r64(p))]);
                    sret = Some(AggregateResult::X87);
                }
                ArgLoc::SretRegs(_) if tail => {}
                ArgLoc::SretRegs(regs) => {
                    let fixed = self.fixed_result_offset(arg);
                    if fixed.is_none() {
                        let p = self.use_reg(arg, S1);
                        let save = self.frame(self.sret_save.expect("planned"));
                        self.emit(Opcode::Mov, [asm_arg(sized(save, 64)), asm_arg(r64(p))]);
                    }
                    sret = Some(AggregateResult::Registers(
                        regs,
                        layout.expect("a struct"),
                        fixed,
                    ));
                }
            }
        }
        if let Some(callee) = callee {
            moves.push((Loc::Reg(R10), self.loc(callee)));
        }
        if pair_loads.iter().any(Option::is_some) {
            // Model an indirect load as a register copy from its address.
            // The solver preserves that address for both loads, including
            // when another argument overwrites it or a copy cycle moves it.
            self.parallel_copy_with(&moves, |this, dst, src| {
                if let Loc::Reg(dst) = dst
                    && let Some(offset) = pair_loads[dst as usize]
                {
                    let base = if let Loc::Reg(base) = src {
                        base
                    } else {
                        this.emit_move(Loc::Reg(S0), src);
                        S0
                    };
                    this.emit(
                        Opcode::Mov,
                        [
                            asm_arg(r64(dst)),
                            asm_arg(sized(memory(r64(base), offset), 64)),
                        ],
                    );
                } else {
                    this.emit_abi_arg_move(dst, src, narrow);
                }
            });
        } else if narrow != 0 {
            self.parallel_copy_with(&moves, |this, dst, src| {
                this.emit_abi_arg_move(dst, src, narrow);
            });
        } else {
            self.parallel_copy(&moves);
        }
        for (dst, at) in last_pair_loads {
            self.emit(Opcode::Mov, [asm_arg(r64(dst)), asm_arg(sized(at, 64))]);
        }
        for (arg, offset, bytes, r) in last_float_loads {
            let base = match self.fixed_pair_offset(arg) {
                Some(frame) => self.frame(frame),
                None => memory(r64(self.use_reg(arg, S0)), 0),
            };
            let ty = if bytes == 4 { Type::F32 } else { Type::F64 };
            let from = sized(offset_memory(&base, i128::from(offset)), ptr(ty));
            self.emit(movs(ty), [asm_arg(simd(r, ty)), asm_arg(from)]);
        }
        moves.clear();
        self.copies = moves;
        if tail {
            // All sources (including the indirect target and register pieces)
            // have now been captured. RAX is not an argument register; using
            // it here preserves RCX/RDX arguments and R10. The two areas are
            // disjoint, so this is safe for arbitrary incoming-source overlap.
            for offset in (0..stack_bytes).step_by(8) {
                self.assert_default_gpr_effect();
                self.emit(
                    Opcode::Mov,
                    [
                        asm_arg(r64(RAX)),
                        asm_arg(sized(memory(r64(4), i128::from(offset)), 64)),
                    ],
                );
                self.emit(
                    Opcode::Mov,
                    [
                        asm_arg(sized(self.incoming_stack(offset), 64)),
                        asm_arg(r64(RAX)),
                    ],
                );
            }
        }
        if sysv::scalar_memory_result(sig) {
            if tail {
                // A guaranteed GNU scalar tail forwards the original caller's
                // result object. A local temporary would die with this frame.
                let saved =
                    self.frame(self.sret_ptr.expect("matching incoming GNU result pointer"));
                self.emit(Opcode::Mov, [asm_arg(r64(RDI)), asm_arg(sized(saved, 64))]);
            } else {
                let area = self.frame(self.scalar_result.expect("planned GNU scalar result"));
                self.emit(Opcode::Mov, [asm_arg(sized(area.clone(), 64)), asm_arg(0)]);
                self.emit(Opcode::Lea, [asm_arg(r64(RDI)), asm_arg(area)]);
                sret = Some(AggregateResult::ScalarMemory);
            }
        }
        for (r, ty, ext) in extend {
            self.extend_in_place(r, ty, ext);
        }
        // A variadic callee saves this many vector registers.
        if sig.variadic && (!self.func.attrs.x86_skip_rax_setup || placement.floats != 0) {
            if compact && !self.has_inline_asm {
                if placement.floats == 0 && self.compact_flags {
                    self.emit(Opcode::Xor, [asm_arg(r32(RAX)), asm_arg(r32(RAX))]);
                } else {
                    self.emit(
                        Opcode::Mov,
                        [asm_arg(gpr(RAX, 8)), asm_arg(placement.floats)],
                    );
                }
            } else {
                self.emit(Opcode::Mov, [asm_arg(r32(RAX)), asm_arg(placement.floats)]);
            }
        }
        self.arg_places = placement;
        (sret, inputs)
    }

    fn call_argument_reads(
        &self,
        sig: &keel_ir::Signature,
        args: &keel_ir::CallArgs,
        locs: &[ArgLoc],
    ) -> u64 {
        let full = |r| late_moves::gpr_read(r, true);
        let mut inputs = if sig.variadic {
            late_moves::gpr_read(RAX, false)
        } else {
            0
        };
        if sysv::scalar_memory_result(sig) {
            inputs |= full(RDI);
        }
        for (&arg, loc) in args.iter().zip(locs) {
            match loc {
                ArgLoc::Value(Slot::Regs(Loc::Reg(lo), high)) => {
                    inputs |= late_moves::gpr_read(*lo, !narrow_abi_int(self.ty(arg)));
                    if let Some(Loc::Reg(hi)) = high {
                        inputs |= full(*hi);
                    }
                }
                ArgLoc::InRegs(pieces) => {
                    for piece in pieces {
                        if let Loc::Reg(reg) = piece.loc {
                            inputs |= full(reg);
                        }
                    }
                }
                ArgLoc::SretMemory => inputs |= full(RDI),
                _ => {}
            }
        }
        inputs
    }

    fn emit_abi_arg_move(&mut self, dst: Loc, src: Loc, narrow: u32) {
        let use_word = matches!(dst, Loc::Reg(reg) if narrow & (1 << reg) != 0);
        self.emit_abi_move(dst, src, use_word);
    }

    fn emit_abi_move(&mut self, dst: Loc, src: Loc, narrow: bool) {
        match (dst, src) {
            (Loc::Reg(d), Loc::Reg(s)) if d != s && narrow => {
                self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(s))]);
            }
            _ => self.emit_move(dst, src),
        }
    }

    /// The frame offset of the stack slot that `sret` addresses. Inline
    /// assembly keeps the saved pointer, as on AArch64.
    fn fixed_result_offset(&self, sret: Value) -> Option<usize> {
        if self.has_inline_asm {
            return None;
        }
        stack_slot(self.func, sret).map(|slot| self.stack_slot_offsets[slot])
    }

    fn fixed_pair_offset(&self, addr: Value) -> Option<usize> {
        let slot = stack_slot(self.func, addr)?;
        if self.func.stack_slot(keel_ir::StackSlot::new(slot)).size < 16 {
            return None;
        }
        Some(self.stack_slot_offsets[slot])
    }

    fn fixed_pair_source(&self, addr: Value) -> Option<u32> {
        let offset = self.fixed_pair_offset(addr)?.checked_sub(self.spill_base)?;
        (offset.is_multiple_of(8))
            .then(|| u32::try_from(offset / 8).ok())
            .flatten()
    }

    /// Moves a call's result, if it has one, from rax or xmm0 to its place,
    /// and stores a struct result that came back in registers to its
    /// `sret` address.
    fn call_result(&mut self, result: Option<Value>, sret: Option<AggregateResult<'_>>) {
        if matches!(sret, Some(AggregateResult::ScalarMemory)) {
            if let Some(value) = result
                && let Some(loc) = self.defined(value)
            {
                let area = self.frame(self.scalar_result.expect("planned GNU scalar result"));
                self.emit(Opcode::Movsd, [asm_arg(xmm(FS0)), asm_arg(sized(area, 64))]);
                self.emit_move(loc, Loc::FReg(FS0));
            }
        } else if let Some(value) = result.filter(|&v| self.func.value_type(v) == Type::F80) {
            self.f80_pop_result(Some(value));
        } else if let Some(value) = result
            && let Some(loc) = self.defined(value)
        {
            let ty = self.func.value_type(value);
            let narrow = self.size_preset && !self.func.attrs.optnone && narrow_abi_int(ty);
            self.emit_abi_move(loc, sysv::return_loc(ty), narrow);
            if let Some(hi) = self.defined_hi(value) {
                self.emit_move(hi, Loc::Reg(RDX));
            }
        }
        if matches!(sret, Some(AggregateResult::X87)) {
            let save = self.frame(self.sret_save.expect("planned"));
            self.emit(Opcode::Mov, [asm_arg(r64(S3)), asm_arg(sized(save, 64))]);
            self.emit(Opcode::Fstp, [asm_arg(sized(memory(r64(S3), 0), 80))]);
        }
        if let Some(AggregateResult::Registers(regs, layout, fixed)) = sret {
            if let Some(home) = fixed
                && let Some([lo, hi]) = integer_pair_registers(&regs, layout)
            {
                self.emit(
                    Opcode::Mov,
                    [asm_arg(sized(self.frame(home), 64)), asm_arg(r64(lo))],
                );
                self.emit(
                    Opcode::Mov,
                    [asm_arg(sized(self.frame(home + 8), 64)), asm_arg(r64(hi))],
                );
                return;
            }
            if let Some(offset) = fixed {
                let at = self.frame(offset);
                self.emit(Opcode::Lea, [asm_arg(r64(S3)), asm_arg(at)]);
            } else {
                let save = self.frame(self.sret_save.expect("planned"));
                self.emit(Opcode::Mov, [asm_arg(r64(S3)), asm_arg(sized(save, 64))]);
            }
            if let Some(ty) = sysv::register_vector(layout) {
                self.emit(
                    movs(ty),
                    [
                        asm_arg(sized(memory(r64(S3), 0), ptr(ty))),
                        asm_arg(simd(loc_reg(regs[0].loc), ty)),
                    ],
                );
            } else {
                for sysv::RegPiece { offset, loc: r } in regs {
                    let n = (layout.size() - offset).min(8);
                    match r {
                        Loc::Reg(r) => self.store_chunk(r, S3, offset, n),
                        Loc::FReg(x) if !matches!(n, 4 | 8) => {
                            // RCX cannot hold another SysV result piece.
                            self.emit(Opcode::Movq, [asm_arg(r64(S1)), asm_arg(xmm(x))]);
                            self.store_chunk(S1, S3, offset, n);
                        }
                        _ => {
                            let mov = if n == 4 { Opcode::Movss } else { Opcode::Movsd };
                            let size = if n == 4 { 32 } else { 64 };
                            let x = xmm(loc_reg(r));
                            self.emit(
                                mov,
                                [
                                    asm_arg(sized(memory(r64(11), offset as i128), size)),
                                    asm_arg(x),
                                ],
                            );
                        }
                    }
                }
            }
        }
    }

    /// Loads the `n` bytes (1 to 8) at `[p + offset]` into register `d`,
    /// zero-extended, without reading past them: a struct may end at the
    /// end of a page. Odd sizes are pieced together through rdx.
    fn load_chunk(&mut self, d: u8, p: u8, offset: u64, n: u64) {
        for (at, size) in pieces(n) {
            let target = if at == 0 { d } else { S2 };
            let bits = (8 * size) as u16;
            let dst = gpr(target, bits.max(32));
            let src = sized(memory(r64(p), i128::from(offset + at)), bits);
            let opcode = if size >= 4 {
                Opcode::Mov
            } else {
                Opcode::Movzx
            };
            self.emit(opcode, [asm_arg(dst), asm_arg(src)]);
            if at != 0 {
                self.emit(Opcode::Shl, [asm_arg(r64(S2)), asm_arg(8 * at)]);
                self.emit(Opcode::Or, [asm_arg(r64(d)), asm_arg(r64(S2))]);
            }
        }
    }

    /// Stores the low `n` (1 to 8) bytes of register `r` at
    /// `[p + offset]`. `r` is shifted down as pieces are written.
    fn store_chunk(&mut self, r: u8, p: u8, offset: u64, n: u64) {
        let mut shifted = 0;
        for (at, size) in pieces(n) {
            if at != 0 {
                self.emit(Opcode::Shr, [asm_arg(r64(r)), asm_arg(8 * (at - shifted))]);
                shifted = at;
            }
            let bits = (8 * size) as u16;
            let dst = sized(memory(r64(p), i128::from(offset + at)), bits);
            self.emit(Opcode::Mov, [asm_arg(dst), asm_arg(gpr(r, bits))]);
        }
    }

    /// Copies `size` bytes from `[src]` to `[to]` through rax. A large struct
    /// takes a loop of 32-byte steps, with rax as its index.
    fn copy_bytes(&mut self, to: &Memory, src: u8, size: u64) {
        let mut copied = 0;
        let limit = lowering::inline_copy_limit(self.goal == crate::CodegenGoal::Size);
        if size > limit && !self.func.attrs.x86_no_sse {
            copied = size & !31;
            let vector = Type::Vector(keel_ir::VectorType::I8x16);
            let label = self.copy_label(to.displacement.expression.constant);
            self.emit(Opcode::Mov, [asm_arg(r32(RAX)), asm_arg(copied)]);
            self.out.label(label.clone());
            let chunk = |m: &Memory, offset: i128| {
                let mut m = offset_memory(m, offset - 32);
                m.index = Some(r64(RAX));
                asm_arg(sized(m, 128))
            };
            for offset in [0, 16] {
                let data = || asm_arg(simd(FS0, vector));
                let source = chunk(&memory(r64(src), 0), offset);
                self.emit(movs(vector), [data(), source]);
                self.emit(movs(vector), [chunk(to, offset), data()]);
            }
            self.emit(Opcode::Sub, [asm_arg(r64(RAX)), asm_arg(32)]);
            self.emit(Opcode::Jcc(5), [asm_arg(&label)]);
        }
        for (at, size) in pieces(size - copied) {
            let bits = (8 * size) as u16;
            let rax = gpr(RAX, bits);
            let at = i128::from(copied + at);
            let source = sized(memory(r64(src), at), bits);
            let dest = sized(offset_memory(to, at), bits);
            self.emit(Opcode::Mov, [asm_arg(rax), asm_arg(source)]);
            self.emit(Opcode::Mov, [asm_arg(dest), asm_arg(rax)]);
        }
    }

    /// Sets `dst` to the address of memory operand `at` (`[rbp - 16]`).
    fn address(&mut self, dst: Loc, at: &Memory) {
        match dst {
            Loc::Reg(r) => self.emit(Opcode::Lea, [asm_arg(r64(r)), asm_arg(at)]),
            _ => {
                let scratch = self.copy_scratch();
                self.emit(Opcode::Lea, [asm_arg(r64(scratch)), asm_arg(at)]);
                self.emit_move(dst, Loc::Reg(scratch));
            }
        }
    }

    /// Extends the narrow value in register `r` to 32 bits, if `ext` asks.
    fn extend_in_place(&mut self, r: u8, ty: Type, ext: ArgExt) {
        let op = match ext {
            ArgExt::None => return,
            ArgExt::Sext => Opcode::Movsx,
            ArgExt::Uext => Opcode::Movzx,
        };
        if matches!(ty, Type::I8 | Type::I16) {
            self.emit(op, [asm_arg(r32(r)), asm_arg(reg(r, ty))]);
        }
    }

    /// Stores an argument from `src` at memory `at`, a stack argument's
    /// slot. Each has 8 bytes, so all 64 bits of an integer can go.
    fn store_stack_arg(&mut self, src: Loc, at: &Memory) {
        match src {
            Loc::Reg(r) => self.emit(
                Opcode::Mov,
                [asm_arg(sized((at).clone(), 64)), asm_arg(r64(r))],
            ),
            Loc::FReg(r) => self.emit(
                Opcode::Movsd,
                [asm_arg(sized((at).clone(), 64)), asm_arg(xmm(r))],
            ),
            Loc::Stack(s) => {
                self.assert_default_gpr_effect();
                self.emit(
                    Opcode::Mov,
                    [asm_arg(r64(0)), asm_arg(sized(self.slot(s), 64))],
                );
                self.emit(
                    Opcode::Mov,
                    [asm_arg(sized((at).clone(), 64)), asm_arg(r64(0))],
                );
            }
            Loc::Remat(value) => {
                self.assert_default_gpr_effect();
                self.rematerialize(S0, value);
                self.emit(
                    Opcode::Mov,
                    [asm_arg(sized(at.clone(), 64)), asm_arg(r64(S0))],
                );
            }
        }
    }

    /// Loads a value of type `ty` from memory `src` into `dst`.
    fn load_into(&mut self, dst: Loc, ty: Type, src: &Memory) {
        if ty == Type::F80 {
            let Loc::Stack(slot) = dst else {
                unreachable!("F80 has a stack home")
            };
            self.f80_copy(&self.slot(slot), src);
            return;
        }
        match dst {
            Loc::Reg(r) => self.emit(
                Opcode::Mov,
                [asm_arg(r64(r)), asm_arg(sized((src).clone(), 64))],
            ),
            Loc::FReg(r) if matches!(ty, Type::F16 | Type::BF16) => {
                self.load_half(r, sized(src.clone(), 16))
            }
            Loc::FReg(r) => self.emit(
                movs(ty),
                [asm_arg(simd(r, ty)), asm_arg(sized((src).clone(), ptr(ty)))],
            ),
            Loc::Stack(_) => {
                let tmp = if ty.is_float() || ty.is_vector() {
                    Loc::FReg(FS0)
                } else {
                    Loc::Reg(self.copy_scratch())
                };
                self.load_into(tmp, ty, src);
                self.emit_move(dst, tmp);
            }
            Loc::Remat(_) => unreachable!("rematerialized locations cannot be load destinations"),
        }
    }

    /// Restores the callee-saved registers, rsp and rbp.
    fn epilogue(&mut self) {
        if self.register_only_frame || self.rsp_frame {
            if self.frame_size != 0 {
                if self.register_only_frame {
                    // R10 is outside the C and Fast result register banks.
                    self.emit(Opcode::Pop, [asm_arg(r64(R10))]);
                } else {
                    self.emit(Opcode::Add, [asm_arg(r64(4)), asm_arg(self.frame_size)]);
                }
                self.cfi(Cfi::DefCfaOffset(8 + 8 * self.saved.len() as u64));
            }
            for k in (0..self.saved.len()).rev() {
                let r = self.saved[k];
                self.emit(Opcode::Pop, [asm_arg(r64(r))]);
                self.cfi(Cfi::DefCfaOffset(8 + 8 * k as u64));
                self.cfi(Cfi::Restore(dwarf_register(r)));
            }
            return;
        }
        if self.frameless {
            return;
        }
        if self.saved.is_empty() {
            if self.size_preset && self.short_frame && self.frame_size == 0 && !self.has_inline_asm
            {
                // RSP still points at the saved RBP. POP is the same length
                // as LEAVE and does not copy the frame pointer to RSP.
                self.emit(Opcode::Pop, [asm_arg(r64(5))]);
                self.epilogue_cfa();
                return;
            }
            if self.goal == crate::CodegenGoal::Size {
                self.emit(Opcode::Leave, []);
                self.epilogue_cfa();
                return;
            }
            self.emit(Opcode::Mov, [asm_arg(r64(4)), asm_arg(r64(5))]);
        } else {
            if !(self.short_frame && self.frame_size == 0 && !self.has_inline_asm) {
                self.emit(
                    Opcode::Lea,
                    [
                        asm_arg(r64(4)),
                        asm_arg(memory(r64(5), -((8 * self.saved.len()) as i128))),
                    ],
                );
            }
            for k in (0..self.saved.len()).rev() {
                let r = self.saved[k];
                self.emit(Opcode::Pop, [asm_arg(r64(r))]);
            }
        }
        self.emit(Opcode::Pop, [asm_arg(r64(5))]);
        self.epilogue_cfa();
    }

    /// The caller's rbp is back, so the CFA is relative to rsp.
    fn epilogue_cfa(&mut self) {
        if !self.buffered {
            self.cfi(epilogue_cfi::RETURNING);
        }
    }

    /// Unwind rows for the code after an epilogue, which still has the frame.
    fn resume_frame(&mut self) {
        if self.next_block.is_none() && !self.uses_trap && self.saturations.is_empty() {
            return;
        }
        if self.register_only_frame || self.rsp_frame {
            self.cfi(Cfi::DefCfaOffset(self.rsp_cfa_offset()));
            for k in 0..self.saved.len() {
                let r = self.saved[k];
                self.cfi(Cfi::Offset {
                    register: dwarf_register(r),
                    offset: -((16 + 8 * k) as i64),
                });
            }
        } else if !self.frameless && !self.buffered {
            self.cfi(epilogue_cfi::FRAMED);
        }
    }

    fn rsp_cfa_offset(&self) -> u64 {
        (8 + self.frame_size + 8 * self.saved.len()) as u64
    }

    /// Computes `args[0] op args[1]` into `d`.
    fn binary(&mut self, inst: Inst, op: BinaryOp, args: [Value; 2], d: u8) {
        let ty = self.ty(args[0]);
        if let Some(&addr) = self.selection.binary_memory.get(&inst) {
            let a = self.use_reg(args[0], self.scratch0());
            let copy_bits = self.integer_copy_bits(ty);
            // A coalesced lhs already holds the accumulator. mem only reloads
            // The address scratch registers, and the ALU reads the address before writing its result,
            // so d == a is safe even when lhs also supplies an address leaf.
            // Otherwise compute in scratch and copy the result after reading the address.
            let accumulator = if d == a { a } else { self.scratch0() };
            if a != accumulator {
                self.emit(
                    Opcode::Mov,
                    [
                        asm_arg(gpr(accumulator, copy_bits)),
                        asm_arg(gpr(a, copy_bits)),
                    ],
                );
            }
            let at = self.mem(addr, self.scratch1(), ty);
            let mnemonic = match op {
                BinaryOp::Iadd => Opcode::Add,
                BinaryOp::Isub => Opcode::Sub,
                BinaryOp::And => Opcode::And,
                BinaryOp::Or => Opcode::Or,
                BinaryOp::Xor => Opcode::Xor,
                BinaryOp::Imul => Opcode::Imul,
                _ => unreachable!("selected integer memory RHS"),
            };
            self.emit(mnemonic, [asm_arg(reg(accumulator, ty)), asm_arg(&at)]);
            // IR narrow arithmetic is modular. Normalize the partial-register
            // result explicitly before any subsequent extension or spill.
            if matches!(ty, Type::I8 | Type::I16) {
                self.emit(
                    Opcode::Movzx,
                    [asm_arg(r32(accumulator)), asm_arg(reg(accumulator, ty))],
                );
            }
            if d != accumulator {
                self.emit(
                    Opcode::Mov,
                    [
                        asm_arg(gpr(d, copy_bits)),
                        asm_arg(gpr(accumulator, copy_bits)),
                    ],
                );
            }
            return;
        }
        let imm = folded_imm(self.func, self.func.inst_data(inst)).map(|(_, k)| k);
        if op == BinaryOp::And
            && self.compact_flags
            && matches!(ty, Type::I32 | Type::I64)
            && let Some(mask @ (255 | 65535)) = imm
        {
            let from = if mask == 255 { Type::I8 } else { Type::I16 };
            let source = self.use_reg(args[0], d);
            // MOVZX is shorter than AND with an immediate that cannot use
            // the sign-extended imm8 encoding. The 32-bit write also
            // clears the high half of a 64-bit result.
            self.emit(Opcode::Movzx, [asm_arg(r32(d)), asm_arg(reg(source, from))]);
            return;
        }
        let simple = match op {
            BinaryOp::Iadd | BinaryOp::Ptradd => Some(Opcode::Add),
            BinaryOp::Isub => Some(Opcode::Sub),
            BinaryOp::And => Some(Opcode::And),
            BinaryOp::Or => Some(Opcode::Or),
            BinaryOp::Xor => Some(Opcode::Xor),
            BinaryOp::Imul if imm.is_none() => Some(Opcode::Imul),
            _ => None,
        };
        if let Some(mnemonic) = simple {
            let fold_spill = self.size_preset
                && !self.func.attrs.optnone
                && self.rflags_home.is_none()
                && imm.is_none()
                && matches!(ty, Type::I32 | Type::I64 | Type::Ptr);
            let [lhs, rhs] = if fold_spill
                && !matches!(op, BinaryOp::Isub | BinaryOp::Ptradd)
                && matches!(self.loc(args[0]), Loc::Stack(_))
                && matches!(self.loc(args[1]), Loc::Reg(_))
            {
                [args[1], args[0]]
            } else {
                args
            };
            // A spilled lhs can reload straight into the accumulator unless
            // that would overwrite the register holding the rhs.
            let scratch = if self.size_preset
                && !self.func.attrs.optnone
                && (imm.is_some() || !matches!(self.loc(rhs), Loc::Reg(r) if r == d))
            {
                d
            } else {
                self.scratch0()
            };
            let a = self.use_reg(lhs, scratch);
            let b = match imm {
                Some(k) => Operand::Imm(k),
                None => match self.loc(rhs) {
                    Loc::Stack(slot) if fold_spill => Operand::Spill(slot),
                    _ => Operand::Reg(self.use_reg(rhs, self.scratch1())),
                },
            };
            self.two_address(mnemonic, ty, d, a, b);
            return;
        }
        let a = self.use_reg(args[0], self.scratch0());
        match op {
            // The three-operand form writes a fresh destination.
            BinaryOp::Imul => {
                let k = imm.expect("register form handled above");
                if k == -1 || wide_ty(ty) != Type::I64 && k as i32 == -1 {
                    if a != d {
                        let bits = self.integer_copy_bits(ty);
                        self.emit(Opcode::Mov, [asm_arg(gpr(d, bits)), asm_arg(gpr(a, bits))]);
                    }
                    self.emit(Opcode::Neg, [asm_arg(wide(d, ty))]);
                    return;
                }
                self.emit(
                    Opcode::Imul,
                    [asm_arg(wide(d, ty)), asm_arg(wide(a, ty)), asm_arg(k)],
                );
            }
            BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr | BinaryOp::Rotl | BinaryOp::Rotr => {
                if self.features.bmi2 {
                    if imm.is_none()
                        && matches!(op, BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr)
                    {
                        let mut b = self.use_reg(args[1], self.scratch1());
                        // Only narrow types need an explicit modulo mask. Copy
                        // the count before masking, preserving any live input.
                        if let Some(bits) = narrow_bits(ty) {
                            if b != self.scratch1() {
                                self.emit(
                                    Opcode::Mov,
                                    [asm_arg(r32(self.scratch1())), asm_arg(r32(b))],
                                );
                            }
                            self.emit(
                                Opcode::And,
                                [asm_arg(r32(self.scratch1())), asm_arg(bits - 1)],
                            );
                            b = self.scratch1();
                        }
                        let a = match op {
                            BinaryOp::Ushr => self.extend(self.scratch0(), a, ty, false),
                            BinaryOp::Sshr => self.extend(self.scratch0(), a, ty, true),
                            _ => a,
                        };
                        let mnemonic = match op {
                            BinaryOp::Shl => Opcode::Shlx,
                            BinaryOp::Ushr => Opcode::Shrx,
                            _ => Opcode::Sarx,
                        };
                        self.emit(
                            mnemonic,
                            [
                                asm_arg(wide(d, ty)),
                                asm_arg(wide(a, ty)),
                                asm_arg(wide(b, ty)),
                            ],
                        );
                        return;
                    }
                    if let Some(k) = imm
                        && narrow_bits(ty).is_none()
                        && matches!(op, BinaryOp::Rotl | BinaryOp::Rotr)
                    {
                        let bits = if wide_ty(ty) == Type::I64 { 64 } else { 32 };
                        let count = if op == BinaryOp::Rotl { -k } else { k } & (bits - 1);
                        self.emit(
                            Opcode::Rorx,
                            [asm_arg(wide(d, ty)), asm_arg(wide(a, ty)), asm_arg(count)],
                        );
                        return;
                    }
                }
                let mnemonic = match op {
                    BinaryOp::Shl => Opcode::Shl,
                    BinaryOp::Ushr => Opcode::Shr,
                    BinaryOp::Sshr => Opcode::Sar,
                    BinaryOp::Rotl => Opcode::Rol,
                    _ => Opcode::Ror,
                };
                // The count goes in cl. Shifts take it modulo 32 or 64; a
                // narrower type needs its own mask. Rotates of narrow
                // registers already rotate modulo their width.
                let count = match imm {
                    Some(k) => asm_arg(k),
                    None => {
                        let b = self.use_reg(args[1], self.scratch1());
                        if b != RCX {
                            self.emit(Opcode::Mov, [asm_arg(r32(1)), asm_arg(r32(b))]);
                        }
                        let rotate = matches!(op, BinaryOp::Rotl | BinaryOp::Rotr);
                        if let (Some(bits), false) = (narrow_bits(ty), rotate) {
                            self.emit(Opcode::And, [asm_arg(r32(1)), asm_arg(bits - 1)]);
                        }
                        asm_arg(r8(1))
                    }
                };
                // Right shifts read the upper bits, so a narrow value is
                // extended first; rotates work at the type's own width.
                let (a, width) = match op {
                    BinaryOp::Ushr => (self.extend(self.scratch0(), a, ty, false), wide_ty(ty)),
                    BinaryOp::Sshr => (self.extend(self.scratch0(), a, ty, true), wide_ty(ty)),
                    BinaryOp::Shl => (a, wide_ty(ty)),
                    _ => (a, ty),
                };
                if a != d {
                    let copy_bits = self.integer_copy_bits(ty);
                    self.emit(
                        Opcode::Mov,
                        [asm_arg(gpr(d, copy_bits)), asm_arg(gpr(a, copy_bits))],
                    );
                }
                self.emit(mnemonic, [asm_arg(reg(d, width)), asm_arg(count)]);
            }
            // The double-width product of the extended operands: rdx:rax
            // from a one-operand `mul`/`imul` for 32 and 64 bits; for
            // narrower types, the product fits 32 bits, shifted down.
            BinaryOp::Umulhi | BinaryOp::Smulhi => {
                let signed = op == BinaryOp::Smulhi;
                let b = self.use_reg(args[1], self.scratch1());
                match narrow_bits(ty) {
                    None => {
                        if a != RAX {
                            self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(r64(a))]);
                        }
                        let mnemonic = if signed { Opcode::Imul } else { Opcode::Mul };
                        self.emit(mnemonic, [asm_arg(reg(b, ty))]);
                        self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(2))]);
                    }
                    Some(bits) => {
                        let x = self.extend(RAX, a, ty, signed);
                        let y = self.extend(self.scratch1(), b, ty, signed);
                        if x != RAX {
                            self.emit(Opcode::Mov, [asm_arg(r32(0)), asm_arg(r32(x))]);
                        }
                        self.emit(Opcode::Imul, [asm_arg(r32(0)), asm_arg(r32(y))]);
                        let shr = if signed { Opcode::Sar } else { Opcode::Shr };
                        self.emit(shr, [asm_arg(r32(0)), asm_arg(bits)]);
                        self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(0))]);
                    }
                }
            }
            BinaryOp::Udiv | BinaryOp::Urem | BinaryOp::Sdiv | BinaryOp::Srem => {
                self.divide(inst, op, args, a, d);
            }
            _ => unreachable!("{op} is not an integer operation"),
        }
    }

    /// Division: the dividend in rax (edx:eax or rdx:rax extended from
    /// it), the divisor in a register; the quotient comes back in rax, the
    /// remainder in rdx. Narrow types are extended to 32 bits first.
    fn divide(&mut self, inst: Inst, op: BinaryOp, args: [Value; 2], a: u8, d: u8) {
        let ty = self.ty(args[0]);
        let signed = matches!(op, BinaryOp::Sdiv | BinaryOp::Srem);
        let width = wide_ty(ty);
        if let Some(divisor) = reducible_divisor(self.func, self.func.inst_data(inst)) {
            self.constant_division(op, ty, a, divisor, d);
            return;
        }
        let b = self.use_reg(args[1], self.scratch1());
        let b = self.extend(self.scratch1(), b, ty, signed);
        let x = self.extend(S0, a, ty, signed);
        if x != S0 {
            self.emit(
                Opcode::Mov,
                [asm_arg(reg(S0, width)), asm_arg(reg(x, width))],
            );
        }
        let rb = reg(b, width);
        let (nonzero, not_minus_one) = if self.compact_flags {
            plan::divisor_facts(self.func, args[1])
        } else {
            (false, false)
        };
        let check_minus_one = signed && !not_minus_one;
        let trap =
            (!nonzero || (check_minus_one && op == BinaryOp::Sdiv)).then(|| self.trap_label());
        // Hardware division faults on a zero divisor; the IR traps.
        if !nonzero {
            let trap = trap.as_ref().expect("zero divisors need a trap");
            self.emit(Opcode::Test, [asm_arg(rb), asm_arg(rb)]);
            self.emit(Opcode::Jcc(4), [asm_arg(trap)]);
        }
        let done = self.inst_label(inst, "div");
        if check_minus_one {
            // MIN / -1 overflows, which faults too. The IR traps on the
            // quotient and gives 0 for the remainder.
            self.emit(Opcode::Cmp, [asm_arg(rb), asm_arg(-1i128)]);
            let go = self.inst_label(inst, "divide");
            self.emit(Opcode::Jcc(5), [asm_arg(&go)]);
            if op == BinaryOp::Sdiv {
                let min = min_value(ty);
                if width == Type::I64 {
                    self.emit(Opcode::Movabs, [asm_arg(r64(2)), asm_arg(min)]);
                    self.emit(Opcode::Cmp, [asm_arg(r64(0)), asm_arg(r64(2))]);
                } else {
                    self.emit(Opcode::Cmp, [asm_arg(r32(0)), asm_arg(min as u32 as i32)]);
                }
                self.emit(
                    Opcode::Jcc(4),
                    [asm_arg(
                        trap.as_ref()
                            .expect("signed division overflow needs a trap"),
                    )],
                );
            } else {
                self.emit(Opcode::Xor, [asm_arg(r32(2)), asm_arg(r32(2))]);
                self.emit(Opcode::Jmp, [asm_arg(&done)]);
            }
            self.out.label(go);
        }
        if signed {
            self.emit(
                if width == Type::I64 {
                    Opcode::Cqo
                } else {
                    Opcode::Cdq
                },
                [],
            );
            self.emit(Opcode::Idiv, [asm_arg(rb)]);
        } else {
            self.emit(Opcode::Xor, [asm_arg(r32(2)), asm_arg(r32(2))]);
            self.emit(Opcode::Div, [asm_arg(rb)]);
        }
        self.out.label(done);
        let src = match op {
            BinaryOp::Udiv | BinaryOp::Sdiv => S0,
            _ => S2,
        };
        self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(src))]);
    }

    /// `d = a op b` with a two-address instruction `op d, b`, for an
    /// integer operation of type `ty`, on 32 or 64 bits.
    fn two_address(&mut self, mnemonic: Opcode, ty: Type, d: u8, a: u8, b: Operand) {
        let width = wide_ty(ty);
        // IR integer arithmetic leaves no live carry flag. Keep its usual
        // encoding around inline assembly and explicit FLAGS consumers.
        let unit_adjustment = match (mnemonic, &b) {
            (Opcode::Add, Operand::Imm(1)) | (Opcode::Sub, Operand::Imm(-1)) => Some(Opcode::Inc),
            (Opcode::Sub, Operand::Imm(1)) | (Opcode::Add, Operand::Imm(-1)) => Some(Opcode::Dec),
            _ => None,
        };
        if let Some(opcode) = unit_adjustment
            && self.size_preset
            && !self.func.attrs.optnone
            && !self.has_inline_asm
            && self.rflags_home.is_none()
            && matches!(ty, Type::I32 | Type::I64 | Type::Ptr)
            && d == a
        {
            self.emit(opcode, [asm_arg(reg(d, width))]);
            return;
        }
        // These integer operations commute at the emitted width, including
        // their defined flags (IMUL defines only CF/OF). If b already occupies
        // d, operate on it directly instead of saving a through a scratch register. Keep this
        // allowlist explicit: subtraction and other two-address ops cannot swap.
        if matches!(b, Operand::Reg(r) if r == d)
            && a != d
            && matches!(
                mnemonic,
                Opcode::Add | Opcode::And | Opcode::Or | Opcode::Xor | Opcode::Imul
            )
        {
            self.emit(mnemonic, [asm_arg(reg(d, width)), asm_arg(reg(a, width))]);
            return;
        }
        // A sum into a third register is one LEA. Nothing reads an IR add's
        // flags, and a 32-bit LEA truncates like a 32-bit ADD, so a 32-bit
        // constant may be taken as signed.
        if mnemonic == Opcode::Add && a != d {
            let at = match b {
                Operand::Reg(r) if r != d => Some(indexed(r64(a), r64(r), 1)),
                Operand::Imm(k) if width != Type::I64 => Some(memory(r64(a), (k as i32).into())),
                Operand::Imm(k) => i32::try_from(k).ok().map(|k| memory(r64(a), k.into())),
                Operand::Reg(_) | Operand::Spill(_) => None,
            };
            if let Some(at) = at {
                self.emit(Opcode::Lea, [asm_arg(reg(d, width)), asm_arg(&at)]);
                return;
            }
        }
        // So is a constant subtracted into a third register. That is smaller.
        // It did not make speed code faster on Zen 5.
        if mnemonic == Opcode::Sub
            && self.size_preset
            && a != d
            && let Operand::Imm(k) = b
            && let Some(k) = i32::try_from(k).ok().and_then(i32::checked_neg)
        {
            let d = asm_arg(reg(d, width));
            if k == 0 {
                self.emit(Opcode::Mov, [d, asm_arg(reg(a, width))]);
            } else {
                self.emit(Opcode::Lea, [d, asm_arg(memory(r64(a), k.into()))]);
            }
            return;
        }
        // `mov d, a` would overwrite b.
        let copy_bits = self.integer_copy_bits(ty);
        let dst = match b {
            Operand::Reg(r) if r == d && r != a => self.scratch0(),
            _ => d,
        };
        if dst != a {
            self.emit(
                Opcode::Mov,
                [asm_arg(gpr(dst, copy_bits)), asm_arg(gpr(a, copy_bits))],
            );
        }
        let b = match b {
            Operand::Reg(r) => asm_arg(reg(r, width)),
            Operand::Imm(k) => asm_arg(k),
            Operand::Spill(slot) => asm_arg(sized(self.slot(slot), ptr(width))),
        };
        self.emit(mnemonic, [asm_arg(reg(dst, width)), asm_arg(b)]);
        if dst != d {
            self.emit(
                Opcode::Mov,
                [asm_arg(gpr(d, copy_bits)), asm_arg(gpr(dst, copy_bits))],
            );
        }
    }

    fn unary(&mut self, op: UnaryOp, arg: Value, d: u8) {
        let ty = self.ty(arg);
        let scratch = self.scratch0();
        let a = self.use_reg(arg, scratch);
        let width = wide_ty(ty);
        match op {
            UnaryOp::Ineg | UnaryOp::Bnot => {
                if a != d {
                    self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(a))]);
                }
                let mnemonic = if op == UnaryOp::Ineg {
                    Opcode::Neg
                } else {
                    Opcode::Not
                };
                self.emit(mnemonic, [asm_arg(reg(d, width))]);
            }
            // `bsr` gives the index of the highest set bit, i, and leaves
            // ZF set for zero. The count is (bits - 1) - i, which is
            // (bits - 1) ^ i; for zero, (2 * bits - 1) ^ (bits - 1) = bits.
            // Narrow values count as 32 bits, less the bits above them.
            UnaryOp::Clz => {
                let x = self.extend(S0, a, ty, false);
                let bits = if width == Type::I64 { 64 } else { 32 };
                let (rx, rax) = (reg(x, width), reg(S0, width));
                self.emit(Opcode::Bsr, [asm_arg(rax), asm_arg(rx)]);
                self.emit(Opcode::Mov, [asm_arg(r32(1)), asm_arg(2 * bits - 1)]);
                self.emit(Opcode::Cmovcc(4), [asm_arg(rax), asm_arg(reg(S1, width))]);
                self.emit(Opcode::Xor, [asm_arg(r32(0)), asm_arg(bits - 1)]);
                if let Some(narrow) = narrow_bits(ty) {
                    self.emit(Opcode::Sub, [asm_arg(r32(0)), asm_arg(32 - narrow)]);
                }
                self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(0))]);
            }
            // `bsf` gives the index of the lowest set bit. A narrow value
            // gets a bit set just above it, which is the answer for zero.
            UnaryOp::Ctz
                if self
                    .current_inst
                    .is_some_and(|i| self.guarded_ctz.contains(&i)) =>
            {
                self.emit(
                    Opcode::Bsf,
                    [asm_arg(reg(d, width)), asm_arg(reg(a, width))],
                );
            }
            UnaryOp::Ctz if self.features.bmi1 => {
                if let Some(bits) = narrow_bits(ty) {
                    // Sentinel forces zero to return the IR type's width;
                    // bits above it cannot influence the first set bit.
                    self.emit(Opcode::Mov, [asm_arg(r32(scratch)), asm_arg(r32(a))]);
                    self.emit(Opcode::Or, [asm_arg(r32(scratch)), asm_arg(1u32 << bits)]);
                    self.emit(Opcode::Tzcnt, [asm_arg(r32(d)), asm_arg(r32(scratch))]);
                } else {
                    self.emit(
                        Opcode::Tzcnt,
                        [asm_arg(reg(d, width)), asm_arg(reg(a, width))],
                    );
                }
            }
            UnaryOp::Ctz => match narrow_bits(ty) {
                Some(bits) => {
                    self.emit(Opcode::Mov, [asm_arg(r32(scratch)), asm_arg(r32(a))]);
                    self.emit(Opcode::Or, [asm_arg(r32(scratch)), asm_arg(1u32 << bits)]);
                    self.emit(Opcode::Bsf, [asm_arg(r32(scratch)), asm_arg(r32(scratch))]);
                    self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(scratch))]);
                }
                None => {
                    let bits = if width == Type::I64 { 64 } else { 32 };
                    let fallback = self.scratch1();
                    self.emit(
                        Opcode::Bsf,
                        [asm_arg(reg(scratch, width)), asm_arg(reg(a, width))],
                    );
                    self.emit(Opcode::Mov, [asm_arg(r32(fallback)), asm_arg(bits)]);
                    self.emit(
                        Opcode::Cmovcc(4),
                        [asm_arg(reg(scratch, width)), asm_arg(reg(fallback, width))],
                    );
                    self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(scratch))]);
                }
            },
            UnaryOp::Popcnt if !self.features.popcnt => {
                let x = self.extend(S0, a, ty, false);
                // A 32-bit write also removes the unspecified upper half of i32.
                self.emit(
                    Opcode::Mov,
                    [asm_arg(reg(S0, width)), asm_arg(reg(x, width))],
                );
                self.software_popcount();
                self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(S0))]);
            }
            UnaryOp::Popcnt => {
                let x = self.extend(S0, a, ty, false);
                self.emit(
                    Opcode::Popcnt,
                    [asm_arg(reg(d, width)), asm_arg(reg(x, width))],
                );
            }
            UnaryOp::Bswap => {
                if a != d {
                    self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(a))]);
                }
                match ty {
                    Type::I8 => {}
                    Type::I16 => self.emit(Opcode::Rol, [asm_arg(r16(d)), asm_arg(8i128)]),
                    _ => self.emit(Opcode::Bswap, [asm_arg(reg(d, ty))]),
                }
            }
            _ => unreachable!("{op} is not an integer operation"),
        }
    }

    /// SWAR population count. Only reserved GPRs are clobbered; result is in rax.
    fn software_popcount(&mut self) {
        self.emit(Opcode::Mov, [asm_arg(r64(S1)), asm_arg(r64(S0))]);
        self.emit(Opcode::Shr, [asm_arg(r64(S1)), asm_arg(1)]);
        self.emit(
            Opcode::Movabs,
            [asm_arg(r64(S2)), asm_arg(0x5555555555555555i128)],
        );
        self.emit(Opcode::And, [asm_arg(r64(S1)), asm_arg(r64(S2))]);
        self.emit(Opcode::Sub, [asm_arg(r64(S0)), asm_arg(r64(S1))]);
        self.emit(Opcode::Mov, [asm_arg(r64(S1)), asm_arg(r64(S0))]);
        self.emit(Opcode::Shr, [asm_arg(r64(S1)), asm_arg(2)]);
        self.emit(
            Opcode::Movabs,
            [asm_arg(r64(S2)), asm_arg(0x3333333333333333i128)],
        );
        self.emit(Opcode::And, [asm_arg(r64(S0)), asm_arg(r64(S2))]);
        self.emit(Opcode::And, [asm_arg(r64(S1)), asm_arg(r64(S2))]);
        self.emit(Opcode::Add, [asm_arg(r64(S0)), asm_arg(r64(S1))]);
        self.emit(Opcode::Mov, [asm_arg(r64(S1)), asm_arg(r64(S0))]);
        self.emit(Opcode::Shr, [asm_arg(r64(S1)), asm_arg(4)]);
        self.emit(Opcode::Add, [asm_arg(r64(S0)), asm_arg(r64(S1))]);
        self.emit(
            Opcode::Movabs,
            [asm_arg(r64(S2)), asm_arg(0x0f0f0f0f0f0f0f0fi128)],
        );
        self.emit(Opcode::And, [asm_arg(r64(S0)), asm_arg(r64(S2))]);
        for shift in [8, 16, 32] {
            self.emit(Opcode::Mov, [asm_arg(r64(S1)), asm_arg(r64(S0))]);
            self.emit(Opcode::Shr, [asm_arg(r64(S1)), asm_arg(shift)]);
            self.emit(Opcode::Add, [asm_arg(r64(S0)), asm_arg(r64(S1))]);
        }
        self.emit(Opcode::And, [asm_arg(r32(S0)), asm_arg(127)]);
    }

    /// Round IEEE binary32/binary64 by manipulating the significand. No integer
    /// conversion, floating rounding-mode dependence, or hidden library call.
    /// Preserve the sign of zero and pass NaNs through SSE arithmetic to quiet
    /// signaling inputs with the same invalid exception behavior as ROUNDSS/SD.
    fn software_round(&mut self, inst: Inst, op: UnaryOp, ty: Type, a: u8, d: u8) {
        let (mantissa, bias, sign, mov) = if ty == Type::F32 {
            (23, 127, 31, Opcode::Movd)
        } else {
            (52, 1023, 63, Opcode::Movq)
        };
        let bits_reg = |n| if ty == Type::F32 { r32(n) } else { r64(n) };
        let [small, truncate, increment, sign_result, done, nan] = [
            "round_small",
            "round_truncate",
            "round_increment",
            "round_sign",
            "round_done",
            "round_nan",
        ]
        .map(|suffix| self.inst_label(inst, suffix));
        // FS1 retains the original bits, FS2 the unsigned magnitude.
        self.emit(Opcode::Movaps, [asm_arg(xmm(FS1)), asm_arg(xmm(a))]);
        self.emit(mov, [asm_arg(bits_reg(S0)), asm_arg(xmm(FS1))]);
        self.emit(Opcode::Btr, [asm_arg(r64(S0)), asm_arg(sign)]);
        self.emit(mov, [asm_arg(xmm(FS2)), asm_arg(bits_reg(S0))]);
        self.emit(Opcode::Mov, [asm_arg(r64(S1)), asm_arg(r64(S0))]);
        self.emit(Opcode::Shr, [asm_arg(r64(S1)), asm_arg(mantissa)]);
        // Large finite values and infinities are integral. NaNs use SSE below.
        self.emit(Opcode::Cmp, [asm_arg(r64(S1)), asm_arg(2 * bias + 1)]);
        self.emit(Opcode::Jcc(4), [asm_arg(&nan)]);
        self.emit(Opcode::Cmp, [asm_arg(r64(S1)), asm_arg(bias + mantissa)]);
        self.emit(Opcode::Jcc(3), [asm_arg(&sign_result)]); // unsigned >=
        self.emit(Opcode::Cmp, [asm_arg(r64(S1)), asm_arg(bias)]);
        self.emit(Opcode::Jcc(2), [asm_arg(&small)]);
        // unit = 1 << (mantissa - unbiased_exponent).
        self.emit(Opcode::Neg, [asm_arg(r64(S1))]);
        self.emit(Opcode::Add, [asm_arg(r64(S1)), asm_arg(bias + mantissa)]);
        self.emit(Opcode::Mov, [asm_arg(r32(S2)), asm_arg(1)]);
        self.emit(Opcode::Shl, [asm_arg(r64(S2)), asm_arg(r8(S1))]);
        self.emit(Opcode::Sub, [asm_arg(r64(S2)), asm_arg(1)]);
        self.emit(Opcode::And, [asm_arg(r64(S0)), asm_arg(r64(S2))]); // remainder
        self.emit(Opcode::Add, [asm_arg(r64(S2)), asm_arg(1)]); // unit
        self.emit(Opcode::Test, [asm_arg(r64(S0)), asm_arg(r64(S0))]);
        self.emit(Opcode::Jcc(4), [asm_arg(&truncate)]);
        match op {
            UnaryOp::Fnearest => {
                self.emit(Opcode::Mov, [asm_arg(r64(S1)), asm_arg(r64(S2))]);
                self.emit(Opcode::Shr, [asm_arg(r64(S1)), asm_arg(1)]);
                self.emit(Opcode::Cmp, [asm_arg(r64(S0)), asm_arg(r64(S1))]);
                self.emit(Opcode::Jcc(7), [asm_arg(&increment)]);
                self.emit(Opcode::Jcc(2), [asm_arg(&truncate)]);
                self.emit(mov, [asm_arg(bits_reg(S0)), asm_arg(xmm(FS2))]);
                self.emit(Opcode::Test, [asm_arg(r64(S0)), asm_arg(r64(S2))]);
                self.emit(Opcode::Jcc(5), [asm_arg(&increment)]); // ties to even
            }
            UnaryOp::Ffloor | UnaryOp::Fceil => {
                self.emit(mov, [asm_arg(bits_reg(S0)), asm_arg(xmm(FS1))]);
                self.emit(Opcode::Bt, [asm_arg(r64(S0)), asm_arg(sign)]);
                self.emit(
                    Opcode::Jcc(if op == UnaryOp::Ffloor { 2 } else { 3 }),
                    [asm_arg(&increment)],
                );
            }
            _ => {}
        }
        self.emit(Opcode::Jmp, [asm_arg(&truncate)]);
        self.out.label(increment);
        self.emit(mov, [asm_arg(bits_reg(S0)), asm_arg(xmm(FS2))]);
        self.emit(Opcode::Add, [asm_arg(r64(S0)), asm_arg(r64(S2))]);
        self.emit(mov, [asm_arg(xmm(FS2)), asm_arg(bits_reg(S0))]);
        self.out.label(truncate);
        self.emit(mov, [asm_arg(bits_reg(S0)), asm_arg(xmm(FS2))]);
        self.emit(Opcode::Neg, [asm_arg(r64(S2))]); // -unit clears fractional bits
        self.emit(Opcode::And, [asm_arg(r64(S0)), asm_arg(r64(S2))]);
        self.emit(Opcode::Jmp, [asm_arg(&sign_result)]);
        self.out.label(small);
        // ROUND treats subnormal input as signed zero when MXCSR.DAZ is set.
        // Read MXCSR without modifying it, using a private fixed-frame slot.
        // This leaves stack/unwind state unchanged at the operation.
        let normal_small = self.inst_label(inst, "round_normal_small");
        self.emit(Opcode::Test, [asm_arg(r64(S1)), asm_arg(r64(S1))]);
        self.emit(Opcode::Jcc(5), [asm_arg(&normal_small)]);
        let mxcsr = sized(self.frame(self.mxcsr_save.expect("planned MXCSR slot")), 32);
        self.emit(Opcode::Stmxcsr, [asm_arg(mxcsr.clone())]);
        self.emit(Opcode::Mov, [asm_arg(r32(S1)), asm_arg(mxcsr)]);
        self.emit(Opcode::Test, [asm_arg(r32(S1)), asm_arg(64)]);
        self.emit(Opcode::Jcc(4), [asm_arg(&normal_small)]);
        self.emit(Opcode::Xor, [asm_arg(r32(S0)), asm_arg(r32(S0))]);
        self.emit(Opcode::Jmp, [asm_arg(&sign_result)]);
        self.out.label(normal_small);
        // For |x| < 1, the result is signed zero or signed one.
        self.emit(Opcode::Mov, [asm_arg(r64(S1)), asm_arg(r64(S0))]);
        self.emit(Opcode::Xor, [asm_arg(r32(S0)), asm_arg(r32(S0))]);
        let small_done = self.inst_label(inst, "round_small_done");
        if op == UnaryOp::Fnearest {
            self.emit(
                Opcode::Movabs,
                [asm_arg(r64(S2)), asm_arg(((bias - 1) as i128) << mantissa)],
            );
            self.emit(Opcode::Cmp, [asm_arg(r64(S1)), asm_arg(r64(S2))]);
            self.emit(Opcode::Jcc(6), [asm_arg(&small_done)]); // <= half, including tie
        } else if op == UnaryOp::Ftrunc {
            self.emit(Opcode::Jmp, [asm_arg(&small_done)]);
        } else {
            self.emit(Opcode::Test, [asm_arg(r64(S1)), asm_arg(r64(S1))]);
            self.emit(Opcode::Jcc(4), [asm_arg(&small_done)]);
            self.emit(mov, [asm_arg(bits_reg(S1)), asm_arg(xmm(FS1))]);
            self.emit(Opcode::Bt, [asm_arg(r64(S1)), asm_arg(sign)]);
            self.emit(
                Opcode::Jcc(if op == UnaryOp::Ffloor { 3 } else { 2 }),
                [asm_arg(&small_done)],
            );
        }
        self.emit(
            Opcode::Movabs,
            [asm_arg(r64(S0)), asm_arg((bias as i128) << mantissa)],
        );
        self.out.label(small_done);
        self.out.label(sign_result);
        self.emit(mov, [asm_arg(bits_reg(S1)), asm_arg(xmm(FS1))]);
        self.emit(Opcode::Shr, [asm_arg(r64(S1)), asm_arg(sign)]);
        self.emit(Opcode::Shl, [asm_arg(r64(S1)), asm_arg(sign)]);
        self.emit(Opcode::Or, [asm_arg(r64(S0)), asm_arg(r64(S1))]);
        self.emit(mov, [asm_arg(xmm(d)), asm_arg(bits_reg(S0))]);
        self.emit(Opcode::Jmp, [asm_arg(&done)]);
        self.out.label(nan);
        self.emit(Opcode::Movaps, [asm_arg(xmm(FS0)), asm_arg(xmm(FS1))]);
        self.emit(
            scalar(Opcode::Addsd, ty),
            [asm_arg(xmm(FS0)), asm_arg(xmm(FS1))],
        );
        self.emit(Opcode::Movaps, [asm_arg(xmm(d)), asm_arg(xmm(FS0))]);
        self.out.label(done);
    }

    /// A 16-byte mask kept with the current function. `sign` selects sign-only
    /// bits; otherwise every magnitude bit is set.
    fn float_mask(&mut self, ty: Type, sign: bool) -> Memory {
        let (flag, suffix) = match (ty == Type::F32, sign) {
            (true, false) => (1, "fabs32"),
            (false, false) => (2, "fabs64"),
            (true, true) => (4, "sign32"),
            (false, true) => (8, "sign64"),
        };
        self.float_masks |= flag;
        let label = format!(".L{}_{suffix}", self.func.name);
        sized(symbol_memory(rip(), &label, Modifier::None), 128)
    }

    /// The literal `bits` of scalar type `ty`, kept with the function like the
    /// masks above.
    fn float_literal(&mut self, ty: Type, bits: u64) -> Memory {
        let single = ty == Type::F32;
        self.float_literals.insert((single, bits));
        let label = float_literal_label(&self.func.name, single, bits);
        let width = if single { 32 } else { 64 };
        sized(symbol_memory(rip(), &label, Modifier::None), width)
    }

    /// Float negation, absolute value and copysign flip or clear the sign
    /// bit; the rest are SSE instructions (`roundsd` is SSE4.1).
    fn float_unary(&mut self, inst: Inst, op: UnaryOp, arg: Value, d: u8) {
        let ty = self.ty(arg);
        let a = self.use_freg(arg, FS0);
        let (gpr, sign) = if ty == Type::F32 {
            (r32(0), 31)
        } else {
            (r64(0), 63)
        };
        let mov = if ty == Type::F32 {
            Opcode::Movd
        } else {
            Opcode::Movq
        };
        match op {
            UnaryOp::Fabs | UnaryOp::Fneg if self.goal != crate::CodegenGoal::Size => {
                let mask = self.float_mask(ty, op == UnaryOp::Fneg);
                let (legacy, avx) = match (ty == Type::F32, op == UnaryOp::Fneg) {
                    (true, false) => (Opcode::Andps, Opcode::Vandps),
                    (false, false) => (Opcode::Andpd, Opcode::Vandpd),
                    (true, true) => (Opcode::Xorps, Opcode::Vxorps),
                    (false, true) => (Opcode::Xorpd, Opcode::Vxorpd),
                };
                if self.features.avx {
                    self.emit(avx, [asm_arg(xmm(d)), asm_arg(xmm(a)), asm_arg(mask)]);
                } else {
                    if d != a {
                        self.emit(Opcode::Movaps, [asm_arg(xmm(d)), asm_arg(xmm(a))]);
                    }
                    self.emit(legacy, [asm_arg(xmm(d)), asm_arg(mask)]);
                }
            }
            UnaryOp::Fneg | UnaryOp::Fabs => {
                let bit_op = if op == UnaryOp::Fneg {
                    Opcode::Btc
                } else {
                    Opcode::Btr
                };
                self.emit(mov, [asm_arg(gpr), asm_arg(xmm(a))]);
                self.emit(bit_op, [asm_arg(gpr), asm_arg(sign)]);
                self.emit(mov, [asm_arg(xmm(d)), asm_arg(gpr)]);
            }
            UnaryOp::Fsqrt if self.features.avx => self.emit(
                if ty == Type::F32 {
                    Opcode::Vsqrtss
                } else {
                    Opcode::Vsqrtsd
                },
                [asm_arg(xmm(d)), asm_arg(xmm(a)), asm_arg(xmm(a))],
            ),
            UnaryOp::Fsqrt => self.emit(
                scalar(Opcode::Sqrtsd, ty),
                [asm_arg(xmm(d)), asm_arg(xmm(a))],
            ),
            _ if !self.features.sse41 => self.software_round(inst, op, ty, a, d),
            _ => {
                // Bit 3 suppresses the inexact exception; bits 1:0 are the
                // rounding mode.
                let mode = match op {
                    UnaryOp::Fnearest => 8,
                    UnaryOp::Ffloor => 9,
                    UnaryOp::Fceil => 10,
                    UnaryOp::Ftrunc => 11,
                    _ => unreachable!("{op} is not a float operation"),
                };
                self.emit(
                    scalar(Opcode::Roundsd, ty),
                    [asm_arg(xmm(d)), asm_arg(xmm(a)), asm_arg(mode)],
                );
            }
        }
    }

    /// Arithmetic of `other` with a literal as the second source.
    fn float_literal_binary(
        &mut self,
        op: BinaryOp,
        (other, bits): (Value, u64),
        result: Option<Value>,
    ) {
        let ty = self.ty(other);
        let d = self.def_freg(result);
        let a = self.use_freg(other, FS0);
        let literal = self.float_literal(ty, bits);
        let (legacy, avx) = float_arithmetic(op, ty).expect("selected float arithmetic");
        if self.features.avx {
            self.emit(avx, [asm_arg(xmm(d)), asm_arg(xmm(a)), asm_arg(literal)]);
        } else {
            if d != a {
                self.emit(Opcode::Movaps, [asm_arg(xmm(d)), asm_arg(xmm(a))]);
            }
            self.emit(legacy, [asm_arg(xmm(d)), asm_arg(literal)]);
        }
        self.def_done(result, d);
    }

    fn float_binary(&mut self, inst: Inst, op: BinaryOp, args: [Value; 2], d: u8) {
        let ty = self.ty(args[0]);
        let arithmetic = float_arithmetic(op, ty);
        if let Some(&addr) = self.selection.binary_memory.get(&inst) {
            let (legacy, avx) = arithmetic.expect("selected float arithmetic");
            let loaded = |v| {
                matches!(self.func.value_def(self.func.resolve(v)),
                    ValueDef::Result(load, 0) if self.selection.covered(load))
            };
            let other = if loaded(args[1]) { args[0] } else { args[1] };
            let a = self.use_freg(other, FS0);
            let at = self.mem(addr, self.scratch0(), ty);
            if self.features.avx {
                self.emit(avx, [asm_arg(xmm(d)), asm_arg(xmm(a)), asm_arg(at)]);
            } else {
                if d != a {
                    self.emit(Opcode::Movaps, [asm_arg(xmm(d)), asm_arg(xmm(a))]);
                }
                self.emit(legacy, [asm_arg(xmm(d)), asm_arg(at)]);
            }
            return;
        }
        let a = self.use_freg(args[0], FS0);
        let b = self.use_freg(args[1], FS1);

        if self.features.avx
            && let Some((_, opcode)) = arithmetic
        {
            self.emit(opcode, [asm_arg(xmm(d)), asm_arg(xmm(a)), asm_arg(xmm(b))]);
            return;
        }

        if op == BinaryOp::Fcopysign && self.goal != crate::CodegenGoal::Size {
            let magnitude = self.float_mask(ty, false);
            let sign = self.float_mask(ty, true);
            let (and, or, vand, vor) = if ty == Type::F32 {
                (Opcode::Andps, Opcode::Orps, Opcode::Vandps, Opcode::Vorps)
            } else {
                (Opcode::Andpd, Opcode::Orpd, Opcode::Vandpd, Opcode::Vorpd)
            };
            // Stage the donor sign before overwriting either source, including
            // a destination coalesced with the donor or a spilled source.
            if self.features.avx {
                self.emit(vand, [asm_arg(xmm(FS2)), asm_arg(xmm(b)), asm_arg(sign)]);
                self.emit(vand, [asm_arg(xmm(d)), asm_arg(xmm(a)), asm_arg(magnitude)]);
                self.emit(vor, [asm_arg(xmm(d)), asm_arg(xmm(d)), asm_arg(xmm(FS2))]);
            } else {
                self.emit(Opcode::Movaps, [asm_arg(xmm(FS2)), asm_arg(xmm(b))]);
                self.emit(and, [asm_arg(xmm(FS2)), asm_arg(sign)]);
                if d != a {
                    self.emit(Opcode::Movaps, [asm_arg(xmm(d)), asm_arg(xmm(a))]);
                }
                self.emit(and, [asm_arg(xmm(d)), asm_arg(magnitude)]);
                self.emit(or, [asm_arg(xmm(d)), asm_arg(xmm(FS2))]);
            }
            return;
        }

        // Two-address, computed in xmm13 unless d is free to overwrite.
        let commutes = matches!(op, BinaryOp::Fadd | BinaryOp::Fmul);
        let (a, b) = if b == d && commutes { (b, a) } else { (a, b) };
        let dst = if b == d && a != d { FS0 } else { d };
        let (xd, xb) = (xmm(dst), xmm(b));
        if dst != a {
            self.emit(Opcode::Movaps, [asm_arg(xd), asm_arg(xmm(a))]);
        }
        match op {
            BinaryOp::Fadd | BinaryOp::Fsub | BinaryOp::Fmul | BinaryOp::Fdiv => {
                let (opcode, _) = arithmetic.expect("float arithmetic");
                self.emit(opcode, [asm_arg(xd), asm_arg(xb)]);
            }
            // `minsd`/`maxsd` give the second operand for a NaN or two
            // zeros. IEEE minimum wants NaN, and -0 below +0: for equal
            // operands, OR the bits (min) or AND them (max), which only
            // differs from either operand for zeros of opposite signs.
            BinaryOp::Fmin | BinaryOp::Fmax => {
                let min = op == BinaryOp::Fmin;
                let (nan, ne, done) = (
                    self.inst_label(inst, "nan"),
                    self.inst_label(inst, "ne"),
                    self.inst_label(inst, "done"),
                );

                self.emit(scalar(Opcode::Ucomisd, ty), [asm_arg(xd), asm_arg(xb)]);
                self.emit(Opcode::Jcc(10), [asm_arg(&nan)]);
                self.emit(Opcode::Jcc(5), [asm_arg(&ne)]);
                let bits = if min { Opcode::Or } else { Opcode::And };
                self.emit(packed(bits, ty), [asm_arg(xd), asm_arg(xb)]);
                self.emit(Opcode::Jmp, [asm_arg(&done)]);
                self.out.label(ne);
                let pick = scalar(if min { Opcode::Minsd } else { Opcode::Maxsd }, ty);
                self.emit(pick, [asm_arg(xd), asm_arg(xb)]);
                self.emit(Opcode::Jmp, [asm_arg(&done)]);
                // Adding gives a quiet NaN.
                self.out.label(nan);
                self.emit(scalar(Opcode::Addsd, ty), [asm_arg(xd), asm_arg(xb)]);
                self.out.label(done);
            }
            // The sign bit of b with the rest of a, spliced in rax.
            BinaryOp::Fcopysign => {
                let (mov, ra, rc, sign) = if ty == Type::F32 {
                    (Opcode::Movd, r32(0), r32(1), 31)
                } else {
                    (Opcode::Movq, r64(0), r64(1), 63)
                };
                self.emit(mov, [asm_arg(ra), asm_arg(xd)]);
                self.emit(mov, [asm_arg(rc), asm_arg(xb)]);
                self.emit(Opcode::Btr, [asm_arg(ra), asm_arg(sign)]);
                self.emit(Opcode::Shr, [asm_arg(rc), asm_arg(sign)]);
                self.emit(Opcode::Shl, [asm_arg(rc), asm_arg(sign)]);
                self.emit(Opcode::Or, [asm_arg(ra), asm_arg(rc)]);
                self.emit(mov, [asm_arg(xd), asm_arg(ra)]);
            }
            _ => unreachable!("{op} is not a float operation"),
        }
        if dst != d {
            self.emit(Opcode::Movaps, [asm_arg(xmm(d)), asm_arg(xd)]);
        }
    }

    fn float_convert(
        &mut self,
        inst: Inst,
        op: ConvertOp,
        to: Type,
        arg: Value,
        result: Option<Value>,
    ) {
        let from = self.ty(arg);
        match op {
            ConvertOp::Fpext | ConvertOp::Fptrunc => {
                let d = self.def_freg(result);
                let a = self.use_freg(arg, FS0);
                let narrow = if op == ConvertOp::Fpext { from } else { to };
                let lane = narrow.vector().map_or(narrow, |s| s.lane_type());
                if lane == Type::F16 {
                    let evex = !self.features.f16c || from.bytes().max(to.bytes()) == Some(64);
                    if op == ConvertOp::Fpext {
                        let code = if evex {
                            Opcode::Evex(EvexOpcode::new(EvexMnemonic::Vcvtph2ps))
                        } else {
                            op::VCVTPH2PS
                        };
                        self.emit(code, [asm_arg(simd(d, to)), asm_arg(simd(a, from))]);
                    } else {
                        let code = if evex {
                            Opcode::Evex(EvexOpcode::new(EvexMnemonic::Vcvtps2ph))
                        } else {
                            op::VCVTPS2PH
                        };
                        self.emit(
                            code,
                            [asm_arg(simd(d, to)), asm_arg(simd(a, from)), asm_arg(0i64)],
                        );
                    }
                    self.def_done(result, d);
                    return;
                }
                if lane == Type::BF16 {
                    if op == ConvertOp::Fptrunc
                        && self.features.avx512_bf16
                        && (from.bytes() == Some(64) || self.features.avx512vl)
                    {
                        self.emit(
                            op::VCVTNEPS2BF16,
                            [asm_arg(simd(d, to)), asm_arg(simd(a, from))],
                        );
                    } else if op == ConvertOp::Fptrunc && from.bytes() == Some(32) {
                        self.bfloat_narrow_avx2(a, d);
                    } else if op == ConvertOp::Fpext && to.bytes() > Some(16) {
                        let (expand, shift) = if to.bytes() == Some(32) && self.features.avx2 {
                            (op::VPMOVZXWD, op::VPSLLD)
                        } else {
                            (
                                Opcode::Evex(EvexOpcode::new(EvexMnemonic::Vpmovzxwd)),
                                Opcode::Evex(EvexOpcode::new(EvexMnemonic::Vpslld)),
                            )
                        };
                        self.emit(expand, [asm_arg(simd(d, to)), asm_arg(simd(a, from))]);
                        self.emit(
                            shift,
                            [asm_arg(simd(d, to)), asm_arg(simd(d, to)), asm_arg(16i64)],
                        );
                    } else {
                        self.bfloat_convert(a, d, op == ConvertOp::Fpext);
                    }
                    self.def_done(result, d);
                    return;
                }
                let mnemonic = if op == ConvertOp::Fpext {
                    Opcode::Cvtss2sd
                } else {
                    Opcode::Cvtsd2ss
                };
                self.emit(mnemonic, [asm_arg(xmm(d)), asm_arg(xmm(a))]);
                self.def_done(result, d);
            }
            // `cvtsi2sd` reads a signed 32- or 64-bit integer. Narrow and
            // unsigned 32-bit values are extended to 64 bits first, which
            // makes them non-negative where needed.
            ConvertOp::Sitofp | ConvertOp::Uitofp => {
                let signed = op == ConvertOp::Sitofp;
                let d = self.def_freg(result);
                let a = self.use_reg(arg, S0);

                let xd = xmm(d);
                // `cvtsi2sd` only writes the low lane; clearing the
                // register first breaks the dependency on its old value.
                self.emit(Opcode::Xorps, [asm_arg(xd), asm_arg(xd)]);
                match (from, signed) {
                    (Type::I64, true) => {
                        self.emit(scalar(Opcode::Cvtsi2sd, to), [asm_arg(xd), asm_arg(r64(a))])
                    }
                    (_, true) => {
                        let x = self.extend(S0, a, from, true);
                        self.emit(scalar(Opcode::Cvtsi2sd, to), [asm_arg(xd), asm_arg(r32(x))]);
                    }
                    (Type::I64, false) => {
                        // Below 2^63 the signed conversion is right. Above,
                        // halve (keeping the low bit, so rounding is still
                        // right), convert and double.
                        let (big, done) =
                            (self.inst_label(inst, "big"), self.inst_label(inst, "done"));
                        if a != S0 {
                            self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(r64(a))]);
                        }
                        self.emit(Opcode::Test, [asm_arg(r64(0)), asm_arg(r64(0))]);
                        self.emit(Opcode::Jcc(8), [asm_arg(&big)]);
                        self.emit(scalar(Opcode::Cvtsi2sd, to), [asm_arg(xd), asm_arg(r64(0))]);
                        self.emit(Opcode::Jmp, [asm_arg(&done)]);
                        self.out.label(big);
                        self.emit(Opcode::Mov, [asm_arg(r64(1)), asm_arg(r64(0))]);
                        self.emit(Opcode::Shr, [asm_arg(r64(1)), asm_arg(1i128)]);
                        self.emit(Opcode::And, [asm_arg(r32(0)), asm_arg(1i128)]);
                        self.emit(Opcode::Or, [asm_arg(r64(1)), asm_arg(r64(0))]);
                        self.emit(scalar(Opcode::Cvtsi2sd, to), [asm_arg(xd), asm_arg(r64(1))]);
                        self.emit(scalar(Opcode::Addsd, to), [asm_arg(xd), asm_arg(xd)]);
                        self.out.label(done);
                    }
                    (_, false) => {
                        let x = self.extend(S0, a, from, false);
                        // A 32-bit move zero-extends to 64.
                        self.emit(Opcode::Mov, [asm_arg(r32(0)), asm_arg(r32(x))]);
                        self.emit(scalar(Opcode::Cvtsi2sd, to), [asm_arg(xd), asm_arg(r64(0))]);
                    }
                }
                self.def_done(result, d);
            }
            ConvertOp::Fptosi | ConvertOp::Fptoui => {
                let d = self.def_reg(result);
                let a = self.use_freg(arg, FS0);
                if op == ConvertOp::Fptosi
                    && self.compact_flags
                    && self.mxcsr_access.is_none()
                    && plan::guarded_signed_cast(
                        self.func,
                        self.cast_cfg.get_or_init(|| {
                            keel_ir::dominators::ControlFlowGraph::compute(self.func)
                        }),
                        inst,
                        arg,
                        to,
                    )
                {
                    self.emit(
                        scalar(Opcode::Cvttsd2si, from),
                        [asm_arg(reg(d, to)), asm_arg(xmm(a))],
                    );
                } else {
                    self.float_to_int(inst, op == ConvertOp::Fptosi, from, to, a);
                    self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(0))]);
                }
                self.def_done(result, d);
            }
            // The same bits in the other register class.
            ConvertOp::Bitcast => {
                let mov = if from.bytes() <= Some(4) {
                    Opcode::Movd
                } else {
                    Opcode::Movq
                };
                if to.is_float() {
                    let d = self.def_freg(result);
                    let a = self.use_reg(arg, S0);
                    self.emit(mov, [asm_arg(xmm(d)), asm_arg(reg(a, wide_ty(from)))]);
                    self.def_done(result, d);
                } else {
                    let d = self.def_reg(result);
                    let a = self.use_freg(arg, FS0);
                    self.emit(mov, [asm_arg(reg(d, wide_ty(to))), asm_arg(xmm(a))]);
                    self.def_done(result, d);
                }
            }
            _ => unreachable!("{op} is not a float conversion"),
        }
    }

    /// Float `xmm<a>` to an integer of type `to` in rax, rounding toward
    /// zero and saturating, with NaN giving 0. `cvttsd2si` gives the minimum
    /// for NaN and out-of-range values. Outside Size, one branch on such a
    /// result leaves the saturation to [`Self::saturate`].
    fn float_to_int(&mut self, inst: Inst, signed: bool, from: Type, to: Type, a: u8) {
        if self.goal == crate::CodegenGoal::Size {
            self.saturating_float_to_int(inst, signed, from, to, a);
            return;
        }
        let saturation = Saturation {
            inst,
            signed,
            from,
            to,
            source: a,
        };
        self.saturations.push(saturation);
        let saturate = self.inst_label(inst, "saturate");
        // An unsigned 32-bit value is an in-range signed 64-bit one.
        let rax = if signed { reg(S0, to) } else { r64(S0) };
        self.emit(
            scalar(Opcode::Cvttsd2si, from),
            [asm_arg(rax), asm_arg(xmm(a))],
        );
        let cc = match (signed, to == Type::I64) {
            // Only the minimum minus one overflows.
            (true, _) => {
                self.emit(Opcode::Cmp, [asm_arg(rax), asm_arg(1i128)]);
                0
            }
            (false, true) => {
                self.emit(Opcode::Test, [asm_arg(rax), asm_arg(rax)]);
                8
            }
            (false, false) => {
                self.emit(Opcode::Mov, [asm_arg(r32(S1)), asm_arg(r32(S0))]);
                self.emit(Opcode::Cmp, [asm_arg(rax), asm_arg(r64(S1))]);
                5
            }
        };
        self.emit(Opcode::Jcc(cc), [asm_arg(&saturate)]);
        self.out.label(self.inst_label(inst, "converted"));
    }

    /// Converts again, with saturation, and returns to the cast.
    fn saturate(&mut self, saturation: Saturation) {
        let Saturation {
            inst,
            signed,
            from,
            to,
            source,
        } = saturation;
        self.out.label(self.inst_label(inst, "saturate"));
        self.saturating_float_to_int(inst, signed, from, to, source);
        self.emit(Opcode::Jmp, [asm_arg(self.inst_label(inst, "converted"))]);
    }

    /// [`Self::float_to_int`] without the branch: compares correct the result.
    fn saturating_float_to_int(&mut self, inst: Inst, signed: bool, from: Type, to: Type, a: u8) {
        let xa = xmm(a);
        let to64 = to == Type::I64;
        // The bits of 2^n as a float of type `from`, in xmm14.
        let power = |this: &mut Self, n: i32| {
            let bits = if from == Type::F32 {
                u64::from(2f32.powi(n).to_bits())
            } else {
                2f64.powi(n).to_bits()
            };
            this.emit(Opcode::Movabs, [asm_arg(r64(11)), asm_arg(bits)]);
            this.emit(Opcode::Movq, [asm_arg(xmm(FS1)), asm_arg(r64(11))]);
        };
        if signed {
            let (rax, rcx) = if to64 {
                (r64(0), r64(1))
            } else {
                (r32(0), r32(1))
            };
            let bits = if to64 { 63 } else { 31 };
            self.emit(scalar(Opcode::Cvttsd2si, from), [asm_arg(rax), asm_arg(xa)]);
            power(self, bits);
            self.emit(
                scalar(Opcode::Ucomisd, from),
                [asm_arg(xa), asm_arg(xmm(FS1))],
            );
            // At or above 2^bits (and not NaN): the maximum.
            self.emit(
                Opcode::Movabs,
                [asm_arg(r64(1)), asm_arg((1u64 << bits) - 1)],
            );
            self.emit(Opcode::Cmovcc(3), [asm_arg(rax), asm_arg(rcx)]);
            self.emit(Opcode::Mov, [asm_arg(r32(1)), asm_arg(0i128)]);
            self.emit(Opcode::Cmovcc(10), [asm_arg(rax), asm_arg(rcx)]);
            return;
        }
        if !to64 {
            // Every u32 is an in-range i64. Negative (or NaN, or huge,
            // which convert to the minimum) gives 0; then clamp above.
            self.emit(
                scalar(Opcode::Cvttsd2si, from),
                [asm_arg(r64(0)), asm_arg(xa)],
            );
            self.emit(Opcode::Mov, [asm_arg(r32(1)), asm_arg(0i128)]);
            self.emit(Opcode::Test, [asm_arg(r64(0)), asm_arg(r64(0))]);
            self.emit(Opcode::Cmovcc(8), [asm_arg(r64(0)), asm_arg(r64(1))]);
            self.emit(Opcode::Mov, [asm_arg(r32(1)), asm_arg(0xffffffffi128)]);
            self.emit(Opcode::Cmp, [asm_arg(r64(0)), asm_arg(r64(1))]);
            self.emit(Opcode::Cmovcc(7), [asm_arg(r64(0)), asm_arg(r64(1))]);
            power(self, 32);
            self.emit(
                scalar(Opcode::Ucomisd, from),
                [asm_arg(xa), asm_arg(xmm(FS1))],
            );
            self.emit(Opcode::Cmovcc(3), [asm_arg(r64(0)), asm_arg(r64(1))]);
            return;
        }
        // Below 2^63 (or NaN) the signed conversion, clamped at 0. At or
        // above, convert x - 2^63 and set the top bit back, unless that
        // overflows too, which is the maximum.
        let [big, max, done] = ["big", "max", "done"].map(|suffix| self.inst_label(inst, suffix));
        power(self, 63);
        self.emit(
            scalar(Opcode::Ucomisd, from),
            [asm_arg(xa), asm_arg(xmm(FS1))],
        );
        self.emit(Opcode::Jcc(3), [asm_arg(&big)]);
        self.emit(
            scalar(Opcode::Cvttsd2si, from),
            [asm_arg(r64(0)), asm_arg(xa)],
        );
        self.emit(Opcode::Mov, [asm_arg(r32(1)), asm_arg(0i128)]);
        self.emit(Opcode::Test, [asm_arg(r64(0)), asm_arg(r64(0))]);
        self.emit(Opcode::Cmovcc(8), [asm_arg(r64(0)), asm_arg(r64(1))]);
        self.emit(Opcode::Jmp, [asm_arg(&done)]);
        self.out.label(big);
        self.emit(Opcode::Movaps, [asm_arg(xmm(FS2)), asm_arg(xa)]);
        self.emit(
            scalar(Opcode::Subsd, from),
            [asm_arg(xmm(FS2)), asm_arg(xmm(FS1))],
        );
        self.emit(
            scalar(Opcode::Cvttsd2si, from),
            [asm_arg(r64(0)), asm_arg(xmm(FS2))],
        );
        self.emit(Opcode::Test, [asm_arg(r64(0)), asm_arg(r64(0))]);
        self.emit(Opcode::Jcc(8), [asm_arg(&max)]);
        self.emit(Opcode::Btc, [asm_arg(r64(0)), asm_arg(63i128)]);
        self.emit(Opcode::Jmp, [asm_arg(&done)]);
        self.out.label(max);
        self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(-1i128)]);
        self.out.label(done);
    }

    /// The value and overflow flag of `op`. The value is computed in rax
    /// and the flag in cl, then both move to their places.
    fn overflow(&mut self, inst: Inst, op: OverflowOp, args: [Value; 2]) {
        let ty = self.ty(args[0]);
        let signed = matches!(op, OverflowOp::Sadd | OverflowOp::Ssub | OverflowOp::Smul);
        let a = self.use_reg(args[0], S0);
        let a = self.extend(S0, a, ty, signed);
        let b = self.use_reg(args[1], S1);
        let b = self.extend(S1, b, ty, signed);
        let width = wide_ty(ty);
        if a != S0 {
            self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(r64(a))]);
        }
        let rb = reg(b, width);
        match op {
            OverflowOp::Umul => self.emit(Opcode::Mul, [asm_arg(rb)]),
            OverflowOp::Smul => self.emit(Opcode::Imul, [asm_arg(reg(S0, width)), asm_arg(rb)]),
            OverflowOp::Uadd | OverflowOp::Sadd => {
                self.emit(Opcode::Add, [asm_arg(reg(S0, width)), asm_arg(rb)])
            }
            OverflowOp::Usub | OverflowOp::Ssub => {
                self.emit(Opcode::Sub, [asm_arg(reg(S0, width)), asm_arg(rb)])
            }
        }
        match narrow_bits(ty) {
            // The 32-bit result of the extended operands overflows the
            // narrow type if it differs from its own extension.
            Some(_) => {
                let x = self.extend(S1, S0, ty, signed);
                self.emit(Opcode::Cmp, [asm_arg(r32(0)), asm_arg(r32(x))]);
                self.emit(Opcode::Setcc(5), [asm_arg(r8(1))]);
            }
            None => {
                let cc = match op {
                    OverflowOp::Uadd | OverflowOp::Usub | OverflowOp::Umul => "c",
                    _ => "o",
                };
                self.emit(Opcode::Setcc(condition(cc)), [asm_arg(r8(1))]);
            }
        }
        let results = self.func.inst_results(inst);
        let (value, flag) = (results[0], results[1]);
        if let Some(loc) = self.defined(value) {
            self.emit_move(loc, Loc::Reg(S0));
        }
        if let Some(loc) = self.defined(flag) {
            self.emit_move(loc, Loc::Reg(S1));
        }
    }

    /// Without a use of the old value, one locked instruction does most
    /// operations. `lock xadd` adds and gives the old value; `xchg` exchanges. The
    /// other operations have no instruction that gives the old value, so
    /// they loop: compute the new value from the old one in rax, and
    /// `lock cmpxchg` it in if memory still holds the old one (else rax
    /// gets the current value and it tries again).
    fn atomic_rmw(&mut self, inst: Inst, op: RmwOp, args: [Value; 2], result: Option<Value>) {
        let ty = self.ty(args[1]);
        let a = self.use_reg(args[0], S2);
        let v = self.use_reg(args[1], S3);
        let at = sized(memory(r64(a), 0), ptr(ty));
        let old = result.and_then(|r| self.defined(r));
        let locked = match op {
            RmwOp::Add => Some(Opcode::Add),
            RmwOp::Sub => Some(Opcode::Sub),
            RmwOp::And => Some(Opcode::And),
            RmwOp::Or => Some(Opcode::Or),
            RmwOp::Xor => Some(Opcode::Xor),
            _ => None,
        };
        if old.is_none()
            && let Some(opcode) = locked
        {
            self.emit_locked(opcode, [asm_arg(at), asm_arg(reg(v, ty))]);
            return;
        }
        match op {
            RmwOp::Add | RmwOp::Sub | RmwOp::Xchg => {
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(r64(v))]);
                if op == RmwOp::Sub {
                    self.emit(Opcode::Neg, [asm_arg(reg(S0, ty))]);
                }
                let operands = [asm_arg(&at), asm_arg(reg(S0, ty))];
                if op == RmwOp::Xchg {
                    self.emit(Opcode::Xchg, operands);
                } else {
                    self.emit_locked(Opcode::Xadd, operands);
                }
            }
            _ => {
                let retry = self.inst_label(inst, "retry");
                match ty {
                    Type::I8 | Type::I16 => {
                        self.emit(Opcode::Movzx, [asm_arg(r32(0)), asm_arg(&at)])
                    }
                    _ => self.emit(Opcode::Mov, [asm_arg(reg(S0, ty)), asm_arg(&at)]),
                }
                self.out.label(retry.clone());
                self.emit(Opcode::Mov, [asm_arg(r64(1)), asm_arg(r64(0))]);
                let (rc, rv) = (reg(S1, ty), reg(v, ty));
                let w = wide_ty(ty);
                let (wc, wv) = (reg(S1, w), reg(v, w));
                match op {
                    RmwOp::And => self.emit(Opcode::And, [asm_arg(wc), asm_arg(wv)]),
                    RmwOp::Or => self.emit(Opcode::Or, [asm_arg(wc), asm_arg(wv)]),
                    RmwOp::Xor => self.emit(Opcode::Xor, [asm_arg(wc), asm_arg(wv)]),
                    // Replace the old value by v where v wins, comparing at
                    // the type's width (`cmov` has no 8-bit form, but the
                    // low bits are what matter).
                    _ => {
                        let cc = match op {
                            RmwOp::Umin => "a",
                            RmwOp::Umax => "b",
                            RmwOp::Smin => "g",
                            _ => "l",
                        };
                        self.emit(Opcode::Cmp, [asm_arg(rc), asm_arg(rv)]);
                        self.emit(Opcode::Cmovcc(condition(cc)), [asm_arg(wc), asm_arg(wv)]);
                    }
                }
                self.emit_locked(Opcode::Cmpxchg, [asm_arg(at), asm_arg(rc)]);
                self.emit(Opcode::Jcc(5), [asm_arg(retry)]);
            }
        }
        if let Some(loc) = old {
            self.emit_move(loc, Loc::Reg(S0));
        }
    }

    fn switch(
        &mut self,
        inst: Inst,
        arg: Value,
        dests: &[BlockCall],
        cases: &[i64],
        replica: bool,
        byte_index: Option<u8>,
    ) {
        let offset = self.scratch0();
        let table_base = self.scratch1();
        let allow_large_padding =
            self.goal == crate::CodegenGoal::Speed && !self.func.attrs.optnone;
        let (ty, x, plan, bounded) =
            self.prepare_switch(inst, arg, cases, offset, allow_large_padding);
        // A fused fetch has already zero-extended the byte into the
        // handler's register. The switch key has no other uses.
        let x = byte_index.unwrap_or(x);
        let width = wide_ty(ty);
        let (min, span) = (plan.min, plan.span);
        // A value that fits a sign-extended 32-bit immediate.
        let imm = |this: &mut Self, value: u64| -> AsmOperand {
            if width == Type::I64 && i32::try_from(value as i64).is_err() {
                this.emit(Opcode::Movabs, [asm_arg(r64(table_base)), asm_arg(value)]);
                asm_arg(r64(table_base))
            } else {
                asm_arg(value as i64)
            }
        };
        let size = self.size_preset && !self.func.attrs.optnone;
        let inst_name = self.func.inst_name(inst);
        let targets = self.switch_targets(inst_name, dests);
        let short = if size
            && !replica
            && plan.jump_table()
            && plan.values.len() <= 16
            && plan.values.iter().all(|&value| value <= 127)
        {
            let edges: Vec<_> = (0..dests.len())
                .map(|i| {
                    (0..i)
                        .find(|&j| {
                            targets[i].label == targets[j].label
                                || (dests[i] == dests[j]
                                    && self.edge_moves(i) == self.edge_moves(j))
                        })
                        .unwrap_or(i)
                })
                .collect();
            plan::short_switch_ranges(&plan.values, &edges)
                .filter(|_| {
                    use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
                    let loops = self.switch_loops.get_or_init(|| {
                        let cfg = ControlFlowGraph::compute(self.func);
                        let dom = DominatorTree::compute(self.func, &cfg);
                        keel_ir::loops::LoopInfo::compute(self.func, &cfg, &dom)
                    });
                    loops.loop_at(self.func.inst_block(inst)).is_some()
                })
                .map(|ranges| (ranges, edges))
        } else {
            None
        };
        let local_tables = size && self.dispatch_tails.is_empty() && !self.debug;
        let address_table = bounded
            && allow_large_padding
            && plan.values.len() >= 32
            && !self.func.weak_odr
            && self.code_model != CodeModel::Kernel;
        let compact_table = (self.goal == crate::CodegenGoal::Size
            && !self.func.attrs.optnone
            && (self.func.attrs.cold || local_tables)
            && !replica
            && plan.jump_table()
            && short.is_none()
            && span >= 31)
            .then(|| lowering::index_switch_targets(plan.table_labels(&targets)))
            .flatten()
            .filter(|(targets, indices)| {
                (self.func.attrs.cold && targets.len() * 4 + 8 < indices.len() * 3)
                    || (local_tables && targets.len() * 2 + 8 < indices.len())
            });
        let table = if plan.jump_table() && short.is_none() {
            // idx = x - min, unsigned; anything above the span is default.
            // A 32-bit index is zero-extended by writing it. An index whose
            // upper half is already clear (64 bits wide, zero-extended from a
            // narrow type, or written by a 32-bit instruction) indexes the
            // table in place, unless the table address would overwrite it.
            let offset_reg = reg(offset, width);
            let in_place = min == 0
                && x != table_base
                && (width == Type::I64 || narrow_bits(ty).is_some() || self.zero_extended_i32(arg));
            let index = if in_place { x } else { offset };
            if in_place {
            } else if min == 0 {
                self.emit(Opcode::Mov, [asm_arg(offset_reg), asm_arg(reg(x, width))]);
            } else if x != offset
                && let Some(displacement) = if width == Type::I64 {
                    i32::try_from(min as i64).ok().and_then(i32::checked_neg)
                } else {
                    Some((min as i32).wrapping_neg())
                }
            {
                // Keep the source register intact for edge arguments. A 32-bit
                // LEA clears the upper half of x - min.
                self.emit(
                    Opcode::Lea,
                    [
                        asm_arg(offset_reg),
                        asm_arg(memory(r64(x), displacement.into())),
                    ],
                );
            } else {
                let sub = imm(self, min);
                if x != offset {
                    self.emit(Opcode::Mov, [asm_arg(offset_reg), asm_arg(reg(x, width))]);
                }
                self.emit(Opcode::Sub, [asm_arg(offset_reg), asm_arg(sub)]);
            }
            if !bounded {
                self.emit(Opcode::Cmp, [asm_arg(reg(index, width)), asm_arg(span)]);
                self.emit(Opcode::Jcc(7), [asm_arg(&targets[0].label)]);
            }
            let table = self.local_label(inst_name, "table");
            self.emit(
                Opcode::Lea,
                [
                    asm_arg(r64(table_base)),
                    asm_arg(symbol_memory(rip(), &table, Modifier::None)),
                ],
            );
            if address_table {
                self.emit(
                    Opcode::Jmp,
                    [asm_arg(sized(indexed(r64(table_base), r64(index), 8), 64))],
                );
            } else {
                let mut index = index;
                if let Some((targets, _)) = &compact_table {
                    let byte = offset_memory(
                        &indexed(r64(table_base), r64(index), 1),
                        (targets.len() * 4) as i128,
                    );
                    self.emit(
                        Opcode::Movzx,
                        [asm_arg(r32(offset)), asm_arg(sized(byte, 8))],
                    );
                    index = offset;
                }
                self.emit(
                    Opcode::Movsxd,
                    [
                        asm_arg(r64(offset)),
                        asm_arg(sized(indexed(r64(table_base), r64(index), 4), 32)),
                    ],
                );
                self.emit(
                    Opcode::Add,
                    [asm_arg(r64(offset)), asm_arg(r64(table_base))],
                );
                self.emit(Opcode::Jmp, [asm_arg(r64(offset))]);
            }
            if replica {
                return;
            }
            Some(table)
        } else {
            debug_assert!(!replica);
            None
        };
        if let Some(table) = table {
            if address_table {
                let labels = plan.table_labels(&targets).map(str::to_owned).collect();
                self.address_tables.push((table, labels));
            } else {
                if local_tables && matches!(self.out, Output::Structured(_)) {
                    self.jump_tables.push(table.clone());
                }
                self.out.align(2);
                self.out.label(table.clone());
                if let Some((unique, indices)) = compact_table {
                    lowering::switch_offsets(&mut self.out, &table, unique);
                    self.out.bytes(&indices);
                } else {
                    lowering::switch_offsets(&mut self.out, &table, plan.table_labels(&targets));
                }
            }
        } else {
            if let Some((ranges, _)) = &short {
                for &(first, last, target) in ranges {
                    let (register, immediate, condition) = if first == last {
                        (reg(x, width), first, 4)
                    } else {
                        let index = if first == 0 {
                            reg(x, width)
                        } else {
                            let scratch =
                                reg(if x == table_base { offset } else { table_base }, width);
                            let address = memory(r64(x), -i128::from(first));
                            self.emit(Opcode::Lea, [asm_arg(scratch), asm_arg(address)]);
                            scratch
                        };
                        (index, last - first, 6)
                    };
                    self.emit(Opcode::Cmp, [asm_arg(register), asm_arg(immediate)]);
                    self.emit(Opcode::Jcc(condition), [asm_arg(&targets[target].label)]);
                }
            } else {
                for (i, &value) in plan.values.iter().enumerate() {
                    let operand = imm(self, value);
                    self.emit(Opcode::Cmp, [asm_arg(reg(x, width)), asm_arg(operand)]);
                    // Let the final match fall through only if no argument
                    // copies need a landing pad after the comparison chain.
                    if i + 1 == plan.values.len()
                        && self.next_block == Some(dests[i + 1].block)
                        && !targets.iter().any(|target| target.copies)
                        && !self.debug
                        && !self.func.attrs.optnone
                    {
                        self.emit(Opcode::Jcc(5), [asm_arg(&targets[0].label)]);
                        return;
                    }
                    self.emit(Opcode::Jcc(4), [asm_arg(&targets[i + 1].label)]);
                }
            }
            self.switch_default(dests[0].block, &targets);
        }
        self.switch_pads(
            dests,
            targets,
            short.as_ref().map(|(_, edges)| edges.as_slice()),
        );
    }

    fn emit_mask_test(&mut self, inst: Inst) -> bool {
        let Some(&(source, mask)) = self.selection.mask_tests.get(&inst) else {
            return false;
        };
        match source {
            crate::select::MaskTestSource::EqualBytes { word, addr } => {
                let a = self.use_reg(word, self.scratch0());
                self.emit(Opcode::Movq, [asm_arg(xmm(FS0)), asm_arg(r64(a))]);
                let at = self.mem(addr, self.scratch0(), Type::I64);
                self.emit(Opcode::Movq, [asm_arg(xmm(FS1)), asm_arg(&at)]);
                self.emit(Opcode::Pcmpeqb, [asm_arg(xmm(FS0)), asm_arg(xmm(FS1))]);
                let bits = self.scratch0();
                self.emit(Opcode::Pmovmskb, [asm_arg(r32(bits)), asm_arg(xmm(FS0))]);
                // MOVQ zeroes both high halves, so ignore their matches.
                self.emit(Opcode::Test, [asm_arg(gpr(bits, 8)), asm_arg(gpr(bits, 8))]);
            }
            crate::select::MaskTestSource::Registers(lhs, rhs) => {
                let a = self.use_reg(lhs, self.scratch0());
                let b = self.use_reg(rhs, self.scratch1());
                self.emit(Opcode::Test, [asm_arg(r64(a)), asm_arg(r64(b))]);
            }
            crate::select::MaskTestSource::Register(value) => {
                let ty = plan::mask_test_type(self.ty(value), mask, self.goal)
                    .expect("selected mask test has an encodable immediate");
                let a = self.use_reg(value, self.scratch0());
                self.emit(Opcode::Test, [asm_arg(reg(a, ty)), asm_arg(mask as i32)]);
            }
            crate::select::MaskTestSource::Memory { addr, ty } => {
                // Test only the byte that holds the bits. It needs no wide
                // immediate, whose 16-bit form decodes slowly on Intel.
                let width = 8 * ty.bytes().unwrap();
                let bits = mask as u64 & (u64::MAX >> (64 - width));
                let byte = bits.trailing_zeros().min(width - 1) / 8;
                let at = self.mem(addr, self.scratch0(), ty);
                let offset = at.displacement.expression.constant + i128::from(byte);
                if ty != Type::I8 && bits >> (8 * byte) <= 0xff && i32::try_from(offset).is_ok() {
                    let mut at = sized(at, ptr(Type::I8));
                    at.displacement.expression.constant = offset;
                    let bits = (bits >> (8 * byte)) as i32;
                    self.emit(Opcode::Test, [asm_arg(&at), asm_arg(bits)]);
                } else {
                    self.emit(Opcode::Test, [asm_arg(&at), asm_arg(mask as i32)]);
                }
            }
        }
        true
    }

    /// Emits the compare of `icmp`/`fcmp` `inst`, returning the condition
    /// code that holds when its condition does.
    ///
    /// `ucomisd a, b` sets ZF, PF and CF like an unsigned compare, and all
    /// three for unordered (NaN). So `a > b` is `a` (above: CF and ZF
    /// clear), false for NaN, and `a < b` is `b > a`. Equality needs two
    /// flags (ZF set, PF clear), combined into al and tested.
    fn compare(&mut self, inst: Inst) -> &'static str {
        if self.emit_mask_test(inst) {
            let InstData::Icmp {
                cond: cond @ (IntCC::Eq | IntCC::Ne),
                ..
            } = *self.func.inst_data(inst)
            else {
                unreachable!("ZF-only mask test")
            };
            return cond_code(cond);
        }
        if let Some(&(source, invert)) = self.selection.conditions.get(&inst) {
            let cc = self.compare(source);
            return if invert { invert_cond(cc) } else { cc };
        }
        match *self.func.inst_data(inst) {
            InstData::Icmp { cond, args } => {
                if self.emit_memory_compare_immediate(inst) {
                    return cond_code(cond);
                }
                let ty = self.ty(args[0]);
                let imm = folded_imm(self.func, self.func.inst_data(inst)).map(|(_, k)| k);
                if self.size_preset
                    && !self.func.attrs.optnone
                    && !self.selection.compare_memory.contains_key(&inst)
                    && matches!(ty, Type::I32 | Type::I64 | Type::Ptr)
                {
                    let rhs = imm.is_none().then(|| self.loc(args[1]));
                    match (self.loc(args[0]), imm, rhs) {
                        (Loc::Stack(slot), Some(k), _) => {
                            self.emit(
                                Opcode::Cmp,
                                [asm_arg(sized(self.slot(slot), ptr(ty))), asm_arg(k)],
                            );
                            return cond_code(cond);
                        }
                        (Loc::Stack(slot), None, Some(Loc::Reg(r))) => {
                            self.emit(
                                Opcode::Cmp,
                                [
                                    asm_arg(sized(self.slot(slot), ptr(ty))),
                                    asm_arg(reg(r, ty)),
                                ],
                            );
                            return cond_code(cond);
                        }
                        (_, None, Some(Loc::Stack(slot))) => {
                            let a = self.use_reg(args[0], self.scratch0());
                            self.emit(
                                Opcode::Cmp,
                                [
                                    asm_arg(reg(a, ty)),
                                    asm_arg(sized(self.slot(slot), ptr(ty))),
                                ],
                            );
                            return cond_code(cond);
                        }
                        _ => {}
                    }
                }
                let a = self.use_reg(args[0], self.scratch0());
                if let Some(&addr) = self.selection.compare_memory.get(&inst) {
                    let at = self.mem(addr, self.scratch1(), ty);
                    self.emit(Opcode::Cmp, [asm_arg(reg(a, ty)), asm_arg(&at)]);
                    return cond_code(cond);
                }
                if imm == Some(0) && self.compact_flags {
                    // The flags used by integer conditions match CMP reg, 0.
                    self.emit(Opcode::Test, [asm_arg(reg(a, ty)), asm_arg(reg(a, ty))]);
                    return cond_code(cond);
                }
                let b = match imm {
                    Some(k) => asm_arg(k),
                    None => asm_arg(reg(self.use_reg(args[1], self.scratch1()), ty)),
                };
                self.emit(Opcode::Cmp, [asm_arg(reg(a, ty)), asm_arg(b)]);
                cond_code(cond)
            }
            InstData::Fcmp { cond, args } => {
                let ty = self.ty(args[0]);
                if ty == Type::F80 {
                    return self.f80_compare(cond, args);
                }
                let a = self.use_freg(args[0], FS0);
                let b = self.use_freg(args[1], FS1);
                let (xa, xb) = (xmm(a), xmm(b));
                let ucomi = scalar(Opcode::Ucomisd, ty);
                let (first, second, cc) = match cond {
                    FloatCC::Gt => (xa, xb, "a"),
                    FloatCC::Ge => (xa, xb, "ae"),
                    FloatCC::Lt => (xb, xa, "a"),
                    FloatCC::Le => (xb, xa, "ae"),
                    FloatCC::Ord => (xa, xb, "np"),
                    FloatCC::Uno => (xa, xb, "p"),
                    FloatCC::Eq | FloatCC::Ne => {
                        self.emit(ucomi, [asm_arg(xa), asm_arg(xb)]);
                        if self.func.resolve(args[0]) == self.func.resolve(args[1]) {
                            return if cond == FloatCC::Eq { "np" } else { "p" };
                        }
                        if cond == FloatCC::Eq {
                            self.emit(Opcode::Setcc(4), [asm_arg(r8(0))]);
                            self.emit(Opcode::Setcc(11), [asm_arg(r8(1))]);
                            self.emit(Opcode::And, [asm_arg(r8(0)), asm_arg(r8(1))]);
                        } else {
                            self.emit(Opcode::Setcc(5), [asm_arg(r8(0))]);
                            self.emit(Opcode::Setcc(10), [asm_arg(r8(1))]);
                            self.emit(Opcode::Or, [asm_arg(r8(0)), asm_arg(r8(1))]);
                        }
                        // AND/OR already set ZF from canonical al.
                        return "ne";
                    }
                };
                self.emit(ucomi, [asm_arg(first), asm_arg(second)]);
                cc
            }
            _ => unreachable!("not a compare"),
        }
    }

    fn emit_memory_compare_immediate(&mut self, inst: Inst) -> bool {
        let Some(&(addr, ty, imm)) = self.selection.compare_memory_immediate.get(&inst) else {
            return false;
        };
        let at = self.mem(addr, self.scratch0(), ty);
        self.emit(Opcode::Cmp, [asm_arg(&at), asm_arg(imm)]);
        true
    }

    /// Like [`Self::test_value`] for `value`, the condition of the select `inst`.
    fn test_condition(&mut self, inst: Inst, value: Value) {
        if !self.emit_mask_test(inst) {
            self.test_value(value);
        }
    }

    /// Sets flags so that `ne` means `value` is non-zero, at its width; an
    /// `i128` is non-zero if either half is.
    fn test_value(&mut self, value: Value) {
        let ty = self.ty(value);
        if ty == Type::I128 {
            let [lo, hi] = self.halves(value);
            self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(lo)]);
            self.emit(Opcode::Or, [asm_arg(r64(0)), asm_arg(hi)]);
            return;
        }
        if self.selection.dispatch_spill_optimizations
            && matches!(ty, Type::I32 | Type::I64 | Type::Ptr)
            && let Loc::Stack(slot) = self.loc(value)
        {
            self.emit(
                Opcode::Cmp,
                [asm_arg(sized(self.slot(slot), ptr(ty))), asm_arg(0)],
            );
            return;
        }
        let c = self.use_reg(value, self.scratch0());
        let r = reg(c, ty);
        self.emit(Opcode::Test, [asm_arg(r), asm_arg(r)]);
    }

    fn bank_active(&self) -> bool {
        self.selection.default_gpr_effect != 0
    }

    /// Checks that the current instruction keeps the default GPR effect.
    /// Sequences that name rax, rcx or rdx outside an audited recipe rely on
    /// the allocator keeping live values out of those registers.
    fn assert_default_gpr_effect(&self) {
        debug_assert!(
            self.current_inst
                .is_none_or(|inst| self.selection.declared_gpr_effect(inst).is_none()),
            "{}: {:?} names fixed scratch registers under a declared GPR effect",
            self.func.name,
            self.current_inst,
        );
    }

    fn scratch0(&self) -> u8 {
        if self.audited_scratch { R10 } else { S0 }
    }

    fn scratch1(&self) -> u8 {
        if self.audited_scratch { S3 } else { S1 }
    }

    fn copy_scratch(&self) -> u8 {
        if self.bank_active() { R10 } else { S0 }
    }

    /// Emits `moves`, each `(dst, src)`, as if they all happened at once.
    /// Integer copies usually break cycles through r11. SIMD copies use reserved
    /// xmm14/ymm14/zmm14, preserving every lane without reserving frame storage.
    /// Slot copies use a different GPR and xmm15/ymm15/zmm15, so they
    /// cannot clobber either cycle temporary while draining a chain.
    fn parallel_copy(&mut self, moves: &[(Loc, Loc)]) {
        self.parallel_copy_with(moves, Self::emit_move);
    }

    fn parallel_copy_with(
        &mut self,
        moves: &[(Loc, Loc)],
        mut emit: impl FnMut(&mut Self, Loc, Loc),
    ) {
        let temp = if lowering::moves_use_simd(moves, &self.vector_spills) {
            Loc::FReg(FS1)
        } else if let Some(scratch) = self.scalar_leaf_copy_scratch {
            // Incoming copies only read registers, so they never need rax
            // for a stack-to-stack move. Body copies only use allocated
            // locations and can use the remaining reserved register.
            Loc::Reg(if self.current_inst.is_none() {
                S0
            } else {
                scratch
            })
        } else {
            Loc::Reg(S3)
        };
        for_each_move(moves, temp, |dst, src| {
            if dst == Loc::Reg(S1) {
                self.load_base = None;
            }
            emit(self, dst, src);
        });
    }

    /// Copy between allocated locations. Scalar slots carry 64 bits; vector
    /// slots and vector register copies preserve all 128 bits.
    fn emit_move(&mut self, dst: Loc, src: Loc) {
        use crate::backend_profile::{Counter, count};
        if dst == Loc::Reg(S1)
            || matches!(dst, Loc::Stack(s) if self.load_base.is_some_and(|(_, cached)| cached == s))
        {
            self.load_base = None;
        }
        if crate::lowering::is_register_move(dst, src) {
            count(Counter::RegisterMoves);
        } else if dst != src {
            if matches!(src, Loc::Stack(_)) {
                count(Counter::Reloads);
            }
            if matches!(dst, Loc::Stack(_)) {
                count(Counter::SpillStores);
            }
        }
        match (dst, src) {
            (Loc::Remat(_), _) => unreachable!("rematerialized locations are source-only"),
            _ if dst == src => {}
            (Loc::Reg(d), Loc::Remat(value)) => self.rematerialize(d, value),
            (Loc::FReg(d), Loc::Remat(value)) => {
                self.rematerialize(self.copy_scratch(), value);
                self.emit(
                    Opcode::Movq,
                    [asm_arg(xmm(d)), asm_arg(r64(self.copy_scratch()))],
                );
            }
            (Loc::Stack(d), Loc::Remat(value)) => {
                // Keep the parallel-copy cycle temporary intact.
                self.rematerialize(self.copy_scratch(), value);
                self.store_spill(d, self.copy_scratch());
            }
            (Loc::Reg(d), Loc::Reg(s)) => {
                self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(s))])
            }
            (Loc::FReg(d), Loc::FReg(s)) => self.emit(
                if self.wide_vectors {
                    Opcode::Vmovups
                } else {
                    Opcode::Movaps
                },
                [
                    asm_arg(simd_width(d, self.simd_bits)),
                    asm_arg(simd_width(s, self.simd_bits)),
                ],
            ),
            (Loc::Reg(d), Loc::FReg(s)) => {
                self.emit(Opcode::Movq, [asm_arg(r64(d)), asm_arg(xmm(s))])
            }
            (Loc::FReg(d), Loc::Reg(s)) => {
                self.emit(Opcode::Movq, [asm_arg(xmm(d)), asm_arg(r64(s))])
            }
            (Loc::Reg(d), Loc::Stack(s)) => self.load_spill(d, s),
            (Loc::FReg(d), Loc::Stack(s)) => {
                let bits = self.vector_spills.get(&s).copied().unwrap_or(64);
                self.emit(
                    move_bits(bits),
                    [asm_arg(simd_width(d, bits)), asm_arg(self.copy_slot(s))],
                );
            }
            (Loc::Stack(d), Loc::Reg(s)) => self.store_spill(d, s),
            (Loc::Stack(d), Loc::FReg(s)) => {
                let bits = self.vector_spills.get(&d).copied().unwrap_or(64);
                self.emit(
                    move_bits(bits),
                    [asm_arg(self.copy_slot(d)), asm_arg(simd_width(s, bits))],
                );
            }
            (Loc::Stack(d), Loc::Stack(s)) if self.vector_spills.contains_key(&d) => {
                let bits = self.vector_spills[&d];
                let source_bits = self.vector_spills.get(&s).copied().unwrap_or(64);
                self.emit(
                    move_bits(source_bits),
                    [
                        asm_arg(simd_width(FS2, source_bits)),
                        asm_arg(self.copy_slot(s)),
                    ],
                );
                self.emit(
                    move_bits(bits),
                    [asm_arg(self.copy_slot(d)), asm_arg(simd_width(FS2, bits))],
                );
            }
            (Loc::Stack(d), Loc::Stack(s)) => {
                self.load_spill(self.copy_scratch(), s);
                self.store_spill(d, self.copy_scratch());
            }
        }
    }

    /// A jump (`jmp` or `jcc`) to `block`.
    fn jump_to_block(&mut self, opcode: Opcode, block: Block) {
        let function = &self.func.name;
        self.out
            .jump_to_block(opcode, function, self.bare_name, block);
    }

    fn zero_extended_narrow(&self, value: Value) -> bool {
        let target = crate::fold::NarrowTarget::X86;
        crate::fold::zero_extended_narrow(self.func, &self.selection, &self.alloc, value, target)
    }

    /// An i32 whose producer wrote its full register with a 32-bit ALU
    /// instruction or load, which clears the upper 32 bits. Every scalar
    /// register and spill copy moves 64 bits, so the zeros survive to each
    /// use. Parameters and call results come from other code, whose upper
    /// bits the ABI leaves undefined.
    fn zero_extended_i32(&self, value: Value) -> bool {
        use crate::regalloc::{OperandKind, ValuePart};
        let value = self.func.resolve(value);
        if self.func.value_type(value) != Type::I32 {
            return false;
        }
        let ValueDef::Result(inst, 0) = self.func.value_def(value) else {
            return false;
        };
        if self.selection.covered(inst) || self.selection.matches.contains_key(&inst) {
            return false;
        }
        if !matches!(
            self.alloc.operand_loc(
                self.alloc.edits.instruction_index(inst),
                ValuePart::low(value),
                OperandKind::Def
            ),
            Some(Loc::Reg(_) | Loc::Stack(_))
        ) {
            return false;
        }
        match *self.func.inst_data(inst) {
            InstData::Load { ty, .. } => ty == Type::I32,
            InstData::Convert {
                op: ConvertOp::Sext | ConvertOp::Uext,
                ..
            } => true,
            InstData::Binary { op, args } => {
                self.ty(args[0]) == Type::I32
                    && matches!(
                        op,
                        BinaryOp::Iadd
                            | BinaryOp::Isub
                            | BinaryOp::And
                            | BinaryOp::Or
                            | BinaryOp::Xor
                            | BinaryOp::Shl
                            | BinaryOp::Ushr
                            | BinaryOp::Sshr
                    )
                    && !self.selection.division_remainders.contains_key(&inst)
            }
            _ => false,
        }
    }

    /// Sign- or zero-extends a narrow value in `src` to 32 bits in
    /// `scratch` and returns `scratch`; returns `src` unchanged for 32-
    /// and 64-bit types. Extending in place would clobber the operand's
    /// register.
    fn extend(&mut self, scratch: u8, src: u8, ty: Type, signed: bool) -> u8 {
        if narrow_bits(ty).is_none() {
            return src;
        }
        let op = if signed { Opcode::Movsx } else { Opcode::Movzx };
        self.emit(op, [asm_arg(r32(scratch)), asm_arg(reg(src, ty))]);
        scratch
    }

    /// Loads constant `imm` of type `ty`: a 32-bit `mov` zero-extends, a
    /// 64-bit one sign-extends its 32-bit immediate, and `movabs` takes
    /// any 64 bits.
    fn materialize(&mut self, d: u8, imm: i64, ty: Type) {
        let bits = imm as u64 & mask(ty);
        if bits == 0 {
            self.emit(Opcode::Xor, [asm_arg(r32(d)), asm_arg(r32(d))]);
        } else {
            self.materialize_preserving_flags(d, bits);
        }
    }

    /// Materialize all 64 bits without disturbing a pending comparison.
    fn materialize_preserving_flags(&mut self, d: u8, bits: u64) {
        if bits <= u64::from(u32::MAX) {
            self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(bits)]);
        } else if i32::try_from(bits as i64).is_ok() {
            self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(bits as i64)]);
        } else {
            // MOV r32 zero-extends; NOT r64 reconstructs a high-ones mask.
            // Both instructions preserve flags. Compare concrete encodings
            // after allocation, including any extended-register prefixes.
            if self.goal == crate::CodegenGoal::Size && u32::try_from(!bits).is_ok() {
                let size = |opcode, operands| {
                    keel_asm::x86::instruction_size_with_features(
                        &keel_asm_ir::x86::Instruction {
                            opcode,
                            operands,
                            lock: false,
                        },
                        self.features,
                    )
                    .ok()
                    .flatten()
                };
                let full = size(Opcode::Movabs, vec![asm_arg(r64(d)), asm_arg(bits)]);
                let short = size(Opcode::Mov, vec![asm_arg(r32(d)), asm_arg(!bits)])
                    .zip(size(Opcode::Not, vec![asm_arg(r64(d))]))
                    .map(|(load, invert)| load + invert);
                // Unknown or rejected encodings retain the original lowering.
                if matches!((short, full), (Some(short), Some(full)) if short < full) {
                    self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(!bits)]);
                    self.emit(Opcode::Not, [asm_arg(r64(d))]);
                    return;
                }
            }
            self.emit(Opcode::Movabs, [asm_arg(r64(d)), asm_arg(bits)]);
        }
    }

    // At emission the ABI areas have fixed offsets. Unlike an arbitrary
    // pointer, their addresses can be reconstructed even after a call.
    fn rematerialize_frame_addresses(&mut self) {
        let f = self.func;
        let alloc = &mut self.alloc;
        if alloc.spill_slots == 0
            || !self.selection.constraints().is_empty()
            || f.attrs.preserve_memory_faults
            || f.attrs.naked
            || f.attrs.interrupt
            || f.sig.returns_twice
            || f.personality.is_some()
            || !f.debug_vars.is_empty()
        {
            return;
        }
        let Some(entry) = f.entry_block() else { return };
        if f.layout_insts().any(|(_, i)| {
            f.inst_data(i)
                .branch_dests()
                .iter()
                .any(|dest| dest.block == entry)
        }) {
            return;
        }
        // A physical reload can use a recipe only when its slot has one
        // owner and no independent writer. Include sparse allocation edits.
        let mut owners = vec![0u8; alloc.spill_slots as usize];
        let mut note = |loc| {
            if let Loc::Stack(s) = loc {
                let count = &mut owners[s as usize];
                *count = count.saturating_add(1);
            }
        };
        for &loc in alloc.locs.iter().flatten().flatten() {
            note(loc);
        }
        alloc.edits.for_each_binding(|_, loc| note(loc));
        alloc.edits.for_each_transfer(|(dst, _)| note(dst));
        let mut recipes = HashMap::default();
        for (i, loc) in alloc.locs[0].iter_mut().enumerate() {
            let Some(Loc::Stack(slot)) = *loc else {
                continue;
            };
            if owners[slot as usize] != 1 {
                continue;
            }
            let value = Value::new(i);
            let fixed = match f.value_def(value) {
                ValueDef::Param(block, index) if block == entry => matches!(
                    self.named.locs[index as usize],
                    ArgLoc::InRegs(_) | ArgLoc::SretRegs(_) | ArgLoc::OnStack(_)
                ),
                _ => stack_slot(f, value).is_some(),
            };
            if fixed {
                recipes.insert(Loc::Stack(slot), Loc::Remat(value));
                *loc = Some(Loc::Remat(value));
            }
        }
        if !recipes.is_empty() {
            alloc
                .edits
                .map_locations(|loc| recipes.get(&loc).copied().unwrap_or(loc));
        }
    }

    /// Recreates a pure value without changing flags: some lowering
    /// sequences load operands between a comparison and its conditional move.
    fn rematerialize(&mut self, d: u8, value: Value) {
        use crate::regalloc::{RematRecipe, remat_recipe};
        if let ValueDef::Param(_, index) = self.func.value_def(value) {
            crate::backend_profile::count(crate::backend_profile::Counter::RematStackAddresses);
            let at = match self.named.locs[index as usize] {
                ArgLoc::OnStack(offset) => self.incoming_stack(offset),
                _ => self.frame(self.param_areas[index as usize].expect("planned ABI area")),
            };
            self.emit(Opcode::Lea, [asm_arg(r64(d)), asm_arg(at)]);
            return;
        }
        match remat_recipe(self.func, value).expect("valid rematerialization recipe") {
            RematRecipe::Iconst(bits) => {
                crate::backend_profile::count(crate::backend_profile::Counter::RematConstants);
                self.materialize_preserving_flags(d, bits);
            }
            RematRecipe::NullPtr => {
                crate::backend_profile::count(crate::backend_profile::Counter::RematConstants);
                self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(0u32)]);
            }
            RematRecipe::StackAddr(slot) => {
                crate::backend_profile::count(crate::backend_profile::Counter::RematStackAddresses);
                let at = self.frame(self.stack_slot_offsets[slot.index()]);
                self.emit(Opcode::Lea, [asm_arg(r64(d)), asm_arg(&at)]);
            }
            RematRecipe::SymbolAddr(symbol) => self.materialize_symbol(d, symbol),
        }
    }

    fn trap_label(&mut self) -> String {
        self.uses_trap = true;
        format!(".L{}_trap", self.func.name)
    }

    /// Resolve every address leaf before the destination write, including
    /// an address/result register alias. Complete the ordinary spill home.
    fn extended_load(&mut self, addr: Value, from: Type, signed: bool, result: Option<Value>) {
        let at = self.mem(addr, self.scratch0(), from);
        let d = self.def_reg(result);
        let to = result.map_or(Type::I32, |v| self.ty(v));
        self.load_extended(d, to, at, from, signed);
        self.def_done(result, d);
    }

    /// Load the `from` at `at` into register `d` and extend it to `to`.
    fn load_extended(&mut self, d: u8, to: Type, at: Memory, from: Type, signed: bool) {
        // Writing a 32-bit register clears the upper 32 bits.
        let to = reg(d, if signed { to } else { Type::I32 });
        let op = match (signed, from) {
            (true, Type::I32) => Opcode::Movsxd,
            (true, _) => Opcode::Movsx,
            (false, Type::I32) => Opcode::Mov,
            (false, _) => Opcode::Movzx,
        };
        self.emit(op, [asm_arg(to), asm_arg(at)]);
    }

    /// The memory operand for an access of type `ty` at `addr`: the stack
    /// slot itself if `addr` is one's address, else the address in a
    /// register.
    fn mem(&mut self, addr: Value, scratch: u8, ty: Type) -> Memory {
        if let Some(offset) = self.frame_offset_of_address(addr) {
            return sized(self.frame(offset), ptr(ty));
        }
        if let Some(&address) = self
            .selection
            .indexed_addresses
            .get(&self.func.resolve(addr))
        {
            // Both leaves can spill. The memory instruction consumes them
            // before it writes a result, but an input in R10 must survive.
            let [base_scratch, index_scratch] = if !self.audited_scratch {
                [S1, S2]
            } else if scratch == R10 {
                [R10, S3]
            } else {
                debug_assert!(
                    self.current_inst
                        .is_some_and(|inst| self.selection.gpr_effect(inst) & (1 << RDX) != 0)
                );
                [S3, RDX]
            };
            let displacement = i128::from(address.displacement);
            let mut at = if let Some(slot) = stack_slot(self.func, address.base) {
                let mut at = self.frame(self.stack_slot_offsets[slot]);
                at.displacement.expression.constant += displacement;
                at
            } else {
                memory(r64(self.use_reg(address.base, base_scratch)), displacement)
            };
            let index = self.use_reg(address.index, index_scratch);
            at.index = Some(r64(index));
            at.scale = 1u8 << address.shift;
            return sized(at, ptr(ty));
        }
        if let Some(&(base, offset)) = self.selection.addresses.get(&self.func.resolve(addr)) {
            let base = self.use_reg(base, scratch);
            return sized(memory(r64(base), i128::from(offset)), ptr(ty));
        }
        sized(memory(r64(self.use_reg(addr, scratch)), 0), ptr(ty))
    }

    fn frame_offset_of_address(&self, addr: Value) -> Option<usize> {
        if let Some(slot) = stack_slot(self.func, addr) {
            return Some(self.stack_slot_offsets[slot]);
        }
        let field = self.stack_fields.get(&self.func.resolve(addr))?;
        Some(self.stack_slot_offsets[field.slot] + field.offset)
    }

    /// The register holding operand `value`: its own, or `scratch` after
    /// reloading it from its spill slot.
    fn use_reg(&mut self, value: Value, scratch: u8) -> u8 {
        match self.loc(value) {
            Loc::Reg(r) => r,
            Loc::Stack(s) => {
                crate::backend_profile::count(crate::backend_profile::Counter::Reloads);
                self.load_spill(scratch, s);
                scratch
            }
            Loc::Remat(value) => {
                if scratch == S1 {
                    self.load_base = None;
                }
                self.rematerialize(scratch, value);
                scratch
            }
            Loc::FReg(_) => unreachable!("{value} is a float"),
        }
    }

    /// [`Self::use_reg`] for floats.
    fn use_freg(&mut self, value: Value, scratch: u8) -> u8 {
        match self.loc(value) {
            Loc::FReg(r) => r,
            Loc::Stack(s) => {
                crate::backend_profile::count(crate::backend_profile::Counter::Reloads);
                let ty = self.ty(value);
                let bits = if ty.is_vector() { ptr(ty) } else { 64 };
                self.emit(
                    if ty.is_vector() {
                        movs(ty)
                    } else {
                        Opcode::Movsd
                    },
                    [
                        asm_arg(simd(scratch, ty)),
                        asm_arg(sized(self.slot(s), bits)),
                    ],
                );
                scratch
            }
            Loc::Reg(_) | Loc::Remat(_) => unreachable!("{value} is not a float"),
        }
    }

    /// The register to compute `result` into: its own, or scratch if it is
    /// spilled (or an alias, whose value is never read).
    fn def_reg(&self, result: Option<Value>) -> u8 {
        let value = result.expect("instruction has a result");
        match self.defined(value) {
            Some(Loc::Reg(r)) => r,
            _ => self.scratch0(),
        }
    }

    /// [`Self::def_reg`] for floats: the result's register, or xmm13.
    fn def_freg(&self, result: Option<Value>) -> u8 {
        let value = result.expect("instruction has a result");
        match self.defined(value) {
            Some(Loc::FReg(r)) => r,
            _ => FS0,
        }
    }

    /// Stores a spilled result computed into `reg` by [`Self::def_reg`] or
    /// [`Self::def_freg`].
    fn def_done(&mut self, result: Option<Value>, reg: u8) {
        let Some(value) = result else { return };
        if let Some(Loc::Stack(s)) = self.defined(value) {
            crate::backend_profile::count(crate::backend_profile::Counter::SpillStores);
            let ty = self.func.value_type(value);
            let bits = if ty.is_vector() { ptr(ty) } else { 64 };
            if ty.is_float() || ty.is_vector() {
                self.emit(
                    if ty.is_vector() {
                        movs(ty)
                    } else {
                        Opcode::Movsd
                    },
                    [asm_arg(sized(self.slot(s), bits)), asm_arg(simd(reg, ty))],
                );
            } else {
                self.store_spill(s, reg);
            }
        }
    }

    /// Defines `result` from FS0, the scratch register an intrinsic lowering
    /// computes into, copying it when the allocator chose another register.
    fn def_vector_from_fs0(&mut self, result: Option<Value>, ty: Type) {
        self.def_vector_from_scratch(result, ty, FS0);
    }

    fn def_vector_from_scratch(&mut self, result: Option<Value>, ty: Type, scratch: u8) {
        self.def_simd_from_scratch(result, scratch, movs(ty), ptr(ty));
    }

    fn def_simd_from_scratch(&mut self, result: Option<Value>, scratch: u8, op: Opcode, bits: u16) {
        let destination = self.def_freg(result);
        if destination != scratch {
            self.emit(
                op,
                [
                    asm_arg(simd_width(destination, bits)),
                    asm_arg(simd_width(scratch, bits)),
                ],
            );
        }
        self.def_done(result, destination);
    }

    /// The fixed frame at `offset` from the stack floor set by the prologue.
    fn frame(&self, offset: usize) -> Memory {
        if let Some(r) = self.frame_register {
            return memory(r64(r), offset as i128);
        }
        if self.rsp_frame {
            return memory(r64(4), offset as i128);
        }
        let top = self.frame_size + 8 * self.saved.len();
        if self.short_frame
            && offset <= 127
            && top - offset > 128
            && self
                .current_inst
                .is_some_and(|i| !matches!(self.func.inst_data(i), InstData::InlineAsm { .. }))
        {
            return memory(r64(4), offset as i128);
        }
        memory(r64(5), -((top - offset) as i128))
    }

    /// The caller's outgoing argument area starts at the CFA.
    fn incoming_stack(&self, offset: u32) -> Memory {
        if self.rsp_frame {
            memory(
                r64(4),
                i128::from(self.rsp_cfa_offset()) + i128::from(offset),
            )
        } else {
            memory(r64(5), 16 + i128::from(offset))
        }
    }

    /// Spill address with the scalar transport width. A home may hold
    /// different types at different times; copy capacity is not its type.
    fn slot(&self, index: u32) -> Memory {
        if let Some(&(offset, bits)) = self.packed_scalar_homes.get(index as usize) {
            return sized(self.frame(offset), bits);
        }
        sized(self.frame(self.spill_base + 8 * index as usize), 64)
    }

    fn integer_copy_bits(&self, ty: Type) -> u16 {
        if ty == Type::I32 && self.size_preset && !self.func.attrs.optnone {
            32
        } else {
            64
        }
    }

    fn load_spill(&mut self, register: u8, slot: u32) {
        if register == S1 {
            self.load_base = None;
        }
        let home = self.slot(slot);
        self.emit(
            Opcode::Mov,
            [asm_arg(gpr(register, home.width)), asm_arg(home)],
        );
    }

    fn store_spill(&mut self, slot: u32, register: u8) {
        if self.load_base.is_some_and(|(_, cached)| cached == slot) {
            self.load_base = None;
        }
        let home = self.slot(slot);
        let source = gpr(register, home.width);
        self.emit(Opcode::Mov, [asm_arg(home), asm_arg(source)]);
    }

    /// Full-payload width for untyped transfers and dedicated copy staging.
    fn copy_slot(&self, index: u32) -> Memory {
        sized(
            self.slot(index),
            self.vector_spills.get(&index).copied().unwrap_or(64),
        )
    }

    fn emit<const N: usize>(&mut self, opcode: Opcode, operands: [AsmOperand; N]) {
        self.emit_instruction(opcode, operands, false);
    }
    fn emit_locked<const N: usize>(&mut self, opcode: Opcode, operands: [AsmOperand; N]) {
        self.emit_instruction(opcode, operands, true);
    }
    fn emit_instruction<const N: usize>(
        &mut self,
        opcode: Opcode,
        operands: [AsmOperand; N],
        lock: bool,
    ) {
        // A legacy SSE instruction between 256-bit ones costs a state
        // transition on some cores, or merges with the dirty upper half.
        if self.wide_vectors
            && let Some((opcode, repeat)) = keel_asm_ir::x86::vex_form(opcode, &operands)
        {
            match (repeat, &operands[..]) {
                (false, _) => self.emit_encoded(opcode, operands, lock),
                (true, [d, s]) => {
                    self.emit_encoded(opcode, [d.clone(), d.clone(), s.clone()], lock);
                }
                (true, [d, s, control]) => self.emit_encoded(
                    opcode,
                    [d.clone(), d.clone(), s.clone(), control.clone()],
                    lock,
                ),
                _ => unreachable!("SSE instruction with {N} operands"),
            }
            return;
        }
        self.emit_encoded(opcode, operands, lock);
    }
    #[cfg(debug_assertions)]
    fn check_audited_gpr_writes(&self, opcode: Opcode, operands: &[AsmOperand]) {
        const WIDENED: u16 = (1 << RAX) | (1 << RCX) | (1 << RDX);
        let Some(inst) = self.current_inst else {
            return;
        };
        let declared = self.selection.declared_gpr_effect(inst);
        let watched = if declared.is_some() { WIDENED } else { 0 }
            | if self.rsp_frame { 1 << RBP } else { 0 };
        if watched == 0 {
            return;
        }
        let declared = declared.unwrap_or(0);
        let gpr = |op: &AsmOperand| match *op {
            AsmOperand::Register(reg) if reg.class == RegisterClass::Gpr => {
                1u16 << (reg.number - 4 * u8::from(reg.high_byte))
            }
            _ => 0,
        };
        let written = match opcode {
            Opcode::Call => WIDENED,
            Opcode::Leave => 1 << RBP,
            Opcode::Cqo | Opcode::Cdq => 1 << RDX,
            Opcode::Div | Opcode::Idiv | Opcode::Mul => (1 << RAX) | (1 << RDX),
            Opcode::Imul if operands.len() == 1 => (1 << RAX) | (1 << RDX),
            // The compare loads the old value into rax when it fails.
            Opcode::Cmpxchg => (1 << RAX) | operands.first().map_or(0, gpr),
            Opcode::Xchg | Opcode::Xadd => operands.iter().map(gpr).fold(0, |all, bit| all | bit),
            Opcode::Cmp
            | Opcode::Test
            | Opcode::Bt
            | Opcode::Push
            | Opcode::Jmp
            | Opcode::Jcc(_) => 0,
            _ => operands.first().map_or(0, gpr),
        } & watched;
        if written & !declared == 0 {
            return;
        }
        let data = self.func.inst_data(inst);
        let mut allowed = declared;
        if data.call_args().is_some() || matches!(data, InstData::Return { .. }) {
            // The boundary audit covers ABI-register writes. Calls may write
            // these for argument setup and again when executing CALL.
            allowed |= WIDENED;
        }
        if opcode == Opcode::Pop
            && self.saved.contains(&RBP)
            && matches!(
                data,
                InstData::Return { .. }
                    | InstData::ReturnCall { .. }
                    | InstData::ReturnCallIndirect { .. }
            )
        {
            allowed |= 1 << RBP;
        }
        for &value in self.func.inst_results(inst) {
            for loc in [self.defined(value), self.defined_hi(value)]
                .into_iter()
                .flatten()
            {
                if let Loc::Reg(reg) = loc {
                    allowed |= 1 << reg;
                }
            }
        }
        for (edge, dest) in data.branch_dests().iter().enumerate() {
            for &param in self.func.block_params(dest.block) {
                for part in [
                    regalloc::ValuePart::low(param),
                    regalloc::ValuePart::high(param),
                ] {
                    if let Some(Loc::Reg(reg)) = self.alloc.param_loc(dest.block, part) {
                        allowed |= 1 << reg;
                    }
                }
            }
            for &(destination, _) in self.alloc.edits.edge(inst, edge) {
                if let Loc::Reg(reg) = destination {
                    allowed |= 1 << reg;
                }
            }
        }
        if let Some(index) = self.allocation_index {
            let edit = self.alloc.edits.instruction(index);
            for &(destination, _) in edit.before.iter().chain(&edit.after) {
                if let Loc::Reg(reg) = destination {
                    allowed |= 1 << reg;
                }
            }
        }
        assert_eq!(
            written & !allowed,
            0,
            "{}: {inst:?} ({data:?}) emitted {opcode:?} with undeclared GPR writes",
            self.func.name,
        );
    }

    fn emit_encoded<const N: usize>(
        &mut self,
        opcode: Opcode,
        mut operands: [AsmOperand; N],
        lock: bool,
    ) {
        // A sign-extended byte spells the same 32-bit operand as these
        // unsigned literals. Keep the IR's numeric form until emission.
        if self.size_preset
            && !self.func.attrs.optnone
            && matches!(
                opcode,
                Opcode::Add
                    | Opcode::Sub
                    | Opcode::Adc
                    | Opcode::Sbb
                    | Opcode::And
                    | Opcode::Or
                    | Opcode::Xor
                    | Opcode::Cmp
                    | Opcode::Imul
            )
            && let [dst, .., AsmOperand::Immediate(imm)] = &mut operands[..]
            && (matches!(dst, AsmOperand::Register(r) if r.class == RegisterClass::Gpr && r.width == 32)
                || matches!(dst, AsmOperand::Memory(m) if m.width == 32))
            && imm.modifier == Modifier::None
            && imm.expression.add.is_none()
            && imm.expression.subtract.is_none()
            && (0xffff_ff80..=0xffff_ffff).contains(&imm.expression.constant)
        {
            imm.expression.constant = i128::from(imm.expression.constant as i32);
        }
        // Keep the legality guard in release builds and on the text path too.
        // AVX forms can require AVX2 depending on the borrowed operands.
        if self.feature_error.is_none() {
            if self.func.attrs.x86_no_sse
                && (opcode == Opcode::Vzeroupper
                    || operands.iter().any(|operand| {
                        matches!(operand, AsmOperand::Register(r) if matches!(
                            r.class, RegisterClass::Xmm | RegisterClass::Ymm | RegisterClass::Zmm
                                | RegisterClass::Mmx | RegisterClass::Mask | RegisterClass::Tile
                        ))
                    }))
            {
                self.feature_error = Some(format!("x86 SIMD register use is disabled: {opcode:?}"));
            }
            let required = keel_asm_ir::x86::required_features(opcode, &operands);
            // Most instructions require nothing. Comparing with NONE costs
            // far less than `contains`, which packs both sets into bits.
            if required != keel_asm_ir::x86::Features::NONE && !self.features.contains(required) {
                self.feature_error = Some(format!(
                    "instruction {opcode:?} requires target features: {}",
                    required.names().collect::<Vec<_>>().join(", ")
                ));
            }
        }
        #[cfg(debug_assertions)]
        self.check_audited_gpr_writes(opcode, &operands);
        self.out.instruction(opcode, operands, lock);
    }
}

/// The second operand of a two-address instruction.
#[derive(Copy, Clone)]
enum Operand {
    Reg(u8),
    Imm(i64),
    Spill(u32),
}

/// The convention's view of a function's own parameters.
fn narrow_abi_int(ty: Type) -> bool {
    matches!(ty, Type::I8 | Type::I16 | Type::I32)
}

fn param_kinds(sig: &keel_ir::Signature) -> Vec<ArgKind<'_>> {
    sig.params
        .iter()
        .map(|p| sysv::signature_param_kind(sig, p))
        .collect()
}

/// The convention's view of a call's arguments: the parameters `params`,
/// then any variadic arguments by their types.
fn arg_kinds<'s>(
    func: &Function,
    sig: &'s keel_ir::Signature,
    args: &'s keel_ir::CallArgs,
) -> Vec<ArgKind<'s>> {
    (args.iter().enumerate())
        .map(|(i, &arg)| arg_kind(func, sig, args, i, arg))
        .collect()
}

/// How argument `i`, `arg`, of a call with `params` crosses it.
fn arg_kind<'s>(
    func: &Function,
    sig: &'s keel_ir::Signature,
    args: &'s keel_ir::CallArgs,
    i: usize,
    arg: Value,
) -> ArgKind<'s> {
    if sig.x86_vector_abi.is_some()
        && func.value_type(func.resolve(arg)) == Type::Vector(keel_ir::VectorType::F64x1)
    {
        return ArgKind::StackValue(Type::Vector(keel_ir::VectorType::F64x1));
    }
    if i >= sig.params.len()
        && let Some(p) = args.abi(i)
        && let Purpose::ByVal(layout) = &p.purpose
    {
        if sysv::register_vector(layout).is_some_and(|t| t.bytes().is_some_and(|bytes| bytes >= 32))
        {
            return ArgKind::MemoryByVal(layout);
        }
        return sysv::signature_param_kind(sig, p);
    }
    match args.abi(i).or_else(|| sig.params.get(i)) {
        Some(p) => sysv::signature_param_kind(sig, p),
        None => {
            let ty = func.value_type(func.resolve(arg));
            if ty.bytes().is_some_and(|bytes| bytes >= 32) {
                ArgKind::StackValue(ty)
            } else {
                ArgKind::Value(ty)
            }
        }
    }
}

fn gpr(n: u8, width: u16) -> Register {
    Register {
        class: RegisterClass::Gpr,
        number: n,
        width,
        high_byte: false,
    }
}
fn r64(n: u8) -> Register {
    gpr(n, 64)
}
fn r32(n: u8) -> Register {
    gpr(n, 32)
}
fn r16(n: u8) -> Register {
    gpr(n, 16)
}
fn r8(n: u8) -> Register {
    gpr(n, 8)
}
fn reg(n: u8, ty: Type) -> Register {
    gpr(n, ptr(ty))
}

/// The width integer arithmetic on `ty` runs at: 64 bits for 64-bit
/// types, else 32.
fn wide_ty(ty: Type) -> Type {
    match ty {
        Type::I64 | Type::Ptr => Type::I64,
        _ => Type::I32,
    }
}

/// Register `n` at the width arithmetic on `ty` runs at.
fn wide(n: u8, ty: Type) -> Register {
    reg(n, wide_ty(ty))
}

fn simd_width(n: u8, bits: u16) -> Register {
    if bits >= 256 {
        Register {
            class: if bits == 512 {
                RegisterClass::Zmm
            } else {
                RegisterClass::Ymm
            },
            number: n,
            width: bits,
            high_byte: false,
        }
    } else {
        xmm(n)
    }
}
fn simd(n: u8, ty: Type) -> Register {
    simd_width(n, ptr(ty))
}
fn xmm(n: u8) -> Register {
    Register {
        class: RegisterClass::Xmm,
        number: n,
        width: 128,
        high_byte: false,
    }
}

/// The size keyword of a memory operand of type `ty`.
fn ptr(ty: Type) -> u16 {
    match ty {
        Type::Vector(v) => (v.bytes() * 8) as u16,
        Type::I8 => 8,
        Type::I16 | Type::F16 | Type::BF16 => 16,
        Type::F80 => 80,
        Type::I32 | Type::F32 => 32,
        _ => 64,
    }
}

/// The scalar float or unaligned vector move.
fn movs(ty: Type) -> Opcode {
    if let Type::Vector(v) = ty {
        return match v.bytes() {
            8 => Opcode::Movq,
            16 => Opcode::Movups,
            32 | 64 => Opcode::Vmovups,
            _ => unreachable!(),
        };
    }
    if ty == Type::F32 {
        Opcode::Movss
    } else {
        Opcode::Movsd
    }
}

fn narrow_bits(ty: Type) -> Option<u32> {
    match ty {
        Type::I8 => Some(8),
        Type::I16 => Some(16),
        _ => None,
    }
}

/// The bits of a value of integer type `ty`.
fn mask(ty: Type) -> u64 {
    u64::MAX >> (64 - 8 * ty.bytes().unwrap_or(8).min(8))
}

/// The most negative value of `ty`, sign-extended to 64 bits.
fn min_value(ty: Type) -> u64 {
    let bits = 8 * ty.bytes().unwrap_or(8);
    u64::MAX << (bits - 1)
}

fn cond_code(cond: IntCC) -> &'static str {
    match cond {
        IntCC::Eq => "e",
        IntCC::Ne => "ne",
        IntCC::Slt => "l",
        IntCC::Sle => "le",
        IntCC::Sgt => "g",
        IntCC::Sge => "ge",
        IntCC::Ult => "b",
        IntCC::Ule => "be",
        IntCC::Ugt => "a",
        IntCC::Uge => "ae",
    }
}

/// The condition code that holds when `cond` does not.
fn invert_cond(cond: &str) -> &'static str {
    match cond {
        "e" => "ne",
        "ne" => "e",
        "l" => "ge",
        "ge" => "l",
        "le" => "g",
        "g" => "le",
        "b" => "ae",
        "ae" => "b",
        "be" => "a",
        "a" => "be",
        "p" => "np",
        "np" => "p",
        _ => panic!("unknown condition `{cond}`"),
    }
}

fn dwarf_register(r: u8) -> u8 {
    [0, 2, 1, 3, 7, 6, 4, 5, 8, 9, 10, 11, 12, 13, 14, 15][usize::from(r)]
}

fn condition(cc: &str) -> u8 {
    match cc {
        "o" => 0,
        "no" => 1,
        "b" | "c" => 2,
        "ae" | "nc" => 3,
        "e" => 4,
        "ne" => 5,
        "be" => 6,
        "a" => 7,
        "s" => 8,
        "ns" => 9,
        "p" => 10,
        "np" => 11,
        "l" => 12,
        "ge" => 13,
        "le" => 14,
        "g" => 15,
        _ => unreachable!("compiler condition {cc}"),
    }
}

/// The legacy and VEX opcodes of scalar float arithmetic.
fn float_arithmetic(op: BinaryOp, ty: Type) -> Option<(Opcode, Opcode)> {
    Some(match (op, ty == Type::F32) {
        (BinaryOp::Fadd, true) => (Opcode::Addss, Opcode::Vaddss),
        (BinaryOp::Fadd, false) => (Opcode::Addsd, Opcode::Vaddsd),
        (BinaryOp::Fsub, true) => (Opcode::Subss, Opcode::Vsubss),
        (BinaryOp::Fsub, false) => (Opcode::Subsd, Opcode::Vsubsd),
        (BinaryOp::Fmul, true) => (Opcode::Mulss, Opcode::Vmulss),
        (BinaryOp::Fmul, false) => (Opcode::Mulsd, Opcode::Vmulsd),
        (BinaryOp::Fdiv, true) => (Opcode::Divss, Opcode::Vdivss),
        (BinaryOp::Fdiv, false) => (Opcode::Divsd, Opcode::Vdivsd),
        _ => return None,
    })
}

fn float_literal_label(function: &str, single: bool, bits: u64) -> String {
    format!(".L{function}_f{}_{bits:x}", if single { 32 } else { 64 })
}

fn scalar(op: Opcode, ty: Type) -> Opcode {
    if ty != Type::F32 {
        return match op {
            Opcode::Add => Opcode::Addsd,
            Opcode::Sub => Opcode::Subsd,
            Opcode::Mul => Opcode::Mulsd,
            Opcode::Div => Opcode::Divsd,
            other => other,
        };
    }
    match op {
        Opcode::Add | Opcode::Addsd => Opcode::Addss,
        Opcode::Sub | Opcode::Subsd => Opcode::Subss,
        Opcode::Mul => Opcode::Mulss,
        Opcode::Div => Opcode::Divss,
        Opcode::Sqrtsd => Opcode::Sqrtss,
        Opcode::Roundsd => Opcode::Roundss,
        Opcode::Ucomisd => Opcode::Ucomiss,
        Opcode::Cmpsd => Opcode::Cmpss,
        Opcode::Minsd => Opcode::Minss,
        Opcode::Maxsd => Opcode::Maxss,
        Opcode::Cvtsi2sd => Opcode::Cvtsi2ss,
        Opcode::Cvttsd2si => Opcode::Cvttss2si,
        _ => unreachable!("compiler scalar opcode"),
    }
}
fn packed(op: Opcode, ty: Type) -> Opcode {
    match (op, ty == Type::F32) {
        (Opcode::Or, true) => Opcode::Orps,
        (Opcode::Or, false) => Opcode::Orpd,
        (Opcode::And, true) => Opcode::Andps,
        (Opcode::And, false) => Opcode::Andpd,
        _ => unreachable!("compiler packed opcode"),
    }
}

fn move_bits(bits: u16) -> Opcode {
    match bits {
        256 | 512 => Opcode::Vmovups,
        128 => Opcode::Movups,
        _ => Opcode::Movsd,
    }
}

#[cfg(test)]
mod bounded_unnamed_selection_tests {
    use super::*;
    #[test]
    fn huge_unnamed_memory_operand_selects_without_copy_or_frame_emission() {
        for producer in ["gnu", "clang"] {
            for indirect in [false, true] {
                let call = if indirect {
                    format!(
                        "call_indirect v1(v0 : ptr byval [100000000 x f64x1]) : (...) x86_vector_abi({producer})"
                    )
                } else {
                    "call @sink(v0 : ptr byval [100000000 x f64x1])".to_owned()
                };
                let module = keel_ir::parse(&format!(
                    "decl @sink(...) x86_vector_abi({producer})\nfunc @send(ptr,ptr) {{\nentry(v0:ptr,v1:ptr):\n {call}\n return\n}}"
                )).unwrap();
                keel_ir::verify_module(&module).unwrap();
                let func = &module.functions[0];
                let mut selected = 0;
                for (_, inst) in func.layout_insts() {
                    let (sig, args) = match func.inst_data(inst) {
                        InstData::Call { func: callee, args } => (&func.callee(*callee).sig, args),
                        InstData::CallIndirect { sig, args, .. } => (func.signature(*sig), args),
                        _ => continue,
                    };
                    let kinds = arg_kinds(func, sig, args);
                    assert_eq!(kinds.len(), 1);
                    let plan = sysv::arg_locs(&kinds);
                    assert_eq!(plan.locs, vec![ArgLoc::OnStack(0)]);
                    assert_eq!(plan.stack, 800_000_000);
                    selected += 1;
                }
                assert_eq!(selected, 1);
            }
        }
    }
}

#[cfg(test)]
mod feature_guard_tests {
    use super::*;
    use keel_asm_ir::x86::{CpuLevel, Features, Instruction};

    #[test]
    fn emission_reports_illegal_features_in_text_and_structured_modes() {
        let module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        let symbols = crate::symbols::Symbols::new(&module);
        for (features, source, missing) in [
            (
                Features::for_level(CpuLevel::V3),
                "pclmulqdq xmm0,xmm1,255",
                "pclmulqdq",
            ),
            (Features::for_level(CpuLevel::V3), "aesenc xmm0,xmm1", "aes"),
            (
                Features::for_level(CpuLevel::V1),
                "popcnt rax,rax",
                "popcnt",
            ),
            (
                Features::for_level(CpuLevel::V1),
                "roundsd xmm0,xmm0,8",
                "sse41",
            ),
            (
                Features::for_level(CpuLevel::V2),
                "vaddps xmm0,xmm1,xmm2",
                "avx",
            ),
            (
                Features::for_level(CpuLevel::V2),
                "vpaddd ymm0,ymm1,ymm2",
                "avx2",
            ),
            (
                Features::for_level(CpuLevel::V2),
                "andn rax,rcx,rdx",
                "bmi1",
            ),
            (
                Features::for_level(CpuLevel::V2),
                "pext rax,rcx,rdx",
                "bmi2",
            ),
            (
                Features::for_level(CpuLevel::V2),
                "vfmadd132ps xmm0,xmm1,xmm2",
                "fma",
            ),
            (
                Features::for_level(CpuLevel::V2),
                "vcvtph2ps xmm0,xmm1",
                "f16c",
            ),
            (Features::for_level(CpuLevel::V2), "lzcnt rax,rcx", "lzcnt"),
            (
                Features::for_level(CpuLevel::V2),
                "movbe rax,qword ptr [rcx]",
                "movbe",
            ),
            (
                Features::for_level(CpuLevel::V2),
                "clflush [rax]",
                "clflush",
            ),
            // Memory broadcasts need AVX; register broadcasts need AVX2.
            (
                Features::for_level(CpuLevel::V1)
                    .with_features("avx")
                    .unwrap(),
                "vbroadcastss ymm0,xmm1",
                "avx2",
            ),
        ] {
            for structured in [false, true] {
                let selector = crate::x86_features::FeatureSelector {
                    inner: &crate::SelectionTier::Baseline,
                    features,
                };
                let pipeline = crate::CodegenPipeline {
                    selector: &selector,
                    allocator: &crate::regalloc::AllocationTier::Full,
                };
                let mut compiler = FunctionCompiler::new(
                    &module.functions[0],
                    &symbols,
                    &REGISTERS,
                    &pipeline,
                    structured,
                    crate::EmissionOptions::default(),
                )
                .unwrap();
                let i = Instruction::parse_intel(source).unwrap();
                match i.operands.len() {
                    1 => compiler.emit(i.opcode, <[AsmOperand; 1]>::try_from(i.operands).unwrap()),
                    2 => compiler.emit(i.opcode, <[AsmOperand; 2]>::try_from(i.operands).unwrap()),
                    3 => compiler.emit(i.opcode, <[AsmOperand; 3]>::try_from(i.operands).unwrap()),
                    _ => unreachable!(),
                }
                // Start the function with an empty output as compile requires;
                // the diagnostic recorded by the emission guard must survive.
                compiler.out = Output::new(structured);
                let error = compiler
                    .compile(&mut Output::new(structured), false)
                    .unwrap_err();
                assert_eq!(error.func, "f");
                assert!(error.message.contains(missing), "{error:?}");
            }
        }
    }

    #[test]
    fn division_remainder_audit_declares_rdx_and_preserves_remainder() {
        let source = "func @divrem(i64, i64, i64, i64, i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64):
 v8 = sdiv v0, v1
 v9 = imul v8, v1
 v10 = isub v0, v9
 v11 = iadd v10, v2
 v12 = iadd v11, v3
 v13 = iadd v12, v4
 v14 = iadd v13, v5
 v15 = iadd v14, v6
 v16 = iadd v15, v7
 v17 = iadd v16, v2
 v18 = iadd v17, v2
 v19 = iadd v18, v8
 return v19
}";
        let module = keel_ir::parse(source).unwrap();
        let func = &module.functions[0];
        let insts = func.block_insts(func.entry_block().unwrap());
        let pipeline = crate::CodegenPipeline {
            selector: &crate::SelectionTier::Full,
            allocator: &crate::regalloc::AllocationTier::Bounded,
        };
        let facts = crate::kinds::FunctionFacts::new(func);
        let mut covers = plan::Covers::select(
            func,
            &pipeline,
            &facts,
            true,
            crate::CodegenGoal::Speed,
            false,
            false,
        );
        assert!(covers.selection.division_remainders.contains_key(&insts[2]));
        covers.selection.default_gpr_effect = (1 << RAX) | (1 << RCX) | (1 << RDX);
        plan::audit_scalar(func, &mut covers, keel_asm_ir::x86::Features::default());
        assert_eq!(
            covers.selection.declared_gpr_effect(insts[0]),
            Some((1 << RAX) | (1 << RDX))
        );
        assert_eq!(
            covers.selection.declared_gpr_effect(insts[2]),
            Some(1 << RDX)
        );
        let req = crate::Request::new(crate::Target::X86_64LinuxGnu, pipeline);
        let text = req.text(&module).unwrap();
        assert!(text.contains("idiv"), "{text}");
    }

    #[test]
    fn parallel_copy_cycle_and_emit_move_invalidate_load_base() {
        let module = keel_ir::parse(
            "func @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i64 v0\n return v1\n}",
        )
        .unwrap();
        let symbols = crate::symbols::Symbols::new(&module);
        let pipeline = crate::CodegenPipeline {
            selector: &crate::SelectionTier::Baseline,
            allocator: &crate::regalloc::AllocationTier::Full,
        };
        let mut compiler = FunctionCompiler::new(
            &module.functions[0],
            &symbols,
            &REGISTERS,
            &pipeline,
            false,
            crate::EmissionOptions::default(),
        )
        .unwrap();
        compiler.scalar_leaf_copy_scratch = Some(S1);
        compiler.current_inst =
            Some(module.functions[0].block_insts(module.functions[0].entry_block().unwrap())[0]);
        compiler.load_base = Some((Value::new(0), 0));
        // Cycle breaking through S1 (RCX) must invalidate load_base.
        compiler.parallel_copy(&[(Loc::Reg(6), Loc::Reg(7)), (Loc::Reg(7), Loc::Reg(6))]);
        assert!(compiler.load_base.is_none());

        compiler.load_base = Some((Value::new(0), 0));
        compiler.emit_move(Loc::Reg(S1), Loc::Reg(6));
        assert!(compiler.load_base.is_none());
    }

    #[test]
    fn x86_no_sse_avoids_xmm_in_avx_cx16_and_software_i128_popcnt() {
        // AVX + CX16 + x86_no_sse: atomic_load/store i128 must use cmpxchg16b, not vmovdqa/xmm.
        let atomic_src = "func @a(ptr, i128) -> i128 x86_no_sse {
block0(v0: ptr, v1: i128):
 atomic_store seq_cst v1, v0
 v2 = atomic_load.i128 seq_cst v0
 return v2
}";
        let atomic_mod = keel_ir::parse(atomic_src).unwrap();
        let avx_features = keel_asm_ir::x86::Features::for_level(keel_asm_ir::x86::CpuLevel::V3);
        let selector = crate::x86_features::FeatureSelector {
            inner: &crate::SelectionTier::Baseline,
            features: avx_features,
        };
        let pipeline = crate::CodegenPipeline {
            selector: &selector,
            allocator: &crate::regalloc::AllocationTier::Full,
        };
        let text = crate::Request::new(crate::Target::X86_64LinuxGnu, pipeline)
            .text(&atomic_mod)
            .unwrap();
        assert!(text.contains("cmpxchg16b"), "{text}");
        let has_vector_reg = text.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| {
            tok != "xmmword"
                && tok != "ymmword"
                && tok != "zmmword"
                && (tok.starts_with("xmm") || tok.starts_with("ymm") || tok.starts_with("zmm"))
        });
        assert!(!has_vector_reg && !text.contains("vmov"), "{text}");

        // Baseline (!popcnt) + x86_no_sse: popcnt.i128 must not touch XMM registers.
        let popcnt_src = "func @p(i128) -> i128 x86_no_sse {
block0(v0: i128):
 v1 = popcnt v0
 return v1
}";
        let popcnt_mod = keel_ir::parse(popcnt_src).unwrap();
        let baseline = crate::CodegenPipeline {
            selector: &crate::SelectionTier::Baseline,
            allocator: &crate::regalloc::AllocationTier::Full,
        };
        let text = crate::Request::new(crate::Target::X86_64LinuxGnu, baseline)
            .text(&popcnt_mod)
            .unwrap();
        assert!(!text.contains("xmm") && !text.contains("movq"), "{text}");
        keel_asm::x86::assemble_object(&text).unwrap();
    }

    #[test]
    fn dso_local_handles_shared_library_weak_odr_and_libcalls() {
        let source = "data @pub_data = align 8 { i64 1 }
data @loc_data = local align 8 { i64 2 }
data @hid_data = hidden align 8 { i64 3 }
data @odr_data = weak_odr align 8 { i64 4 }
data @hid_odr_data = weak_odr hidden align 8 { i64 5 }
func @pub_fn() -> i64 {
block0:
 v0 = iconst.i64 1
 return v0
}
func @loc_fn() -> i64 local {
block0:
 v0 = iconst.i64 2
 return v0
}
func @hid_fn() -> i64 hidden {
block0:
 v0 = iconst.i64 3
 return v0
}
func @odr_fn() -> i64 weak_odr {
block0:
 v0 = iconst.i64 4
 return v0
}
func @hid_odr_fn() -> i64 weak_odr hidden {
block0:
 v0 = iconst.i64 5
 return v0
}
func @use_all() -> i64 {
block0:
 v0 = symbol_addr @pub_data
 v1 = symbol_addr @loc_data
 v2 = symbol_addr @hid_data
 v3 = symbol_addr @odr_data
 v4 = symbol_addr @hid_odr_data
 v5 = call @pub_fn()
 v6 = call @loc_fn()
 v7 = call @hid_fn()
 v8 = call @odr_fn()
 v9 = call @hid_odr_fn()
 v10 = ptrtoint.i64 v0
 v11 = ptrtoint.i64 v1
 v12 = ptrtoint.i64 v2
 v13 = ptrtoint.i64 v3
 v14 = ptrtoint.i64 v4
 v15 = iadd v5, v6
 v16 = iadd v7, v8
 v17 = iadd v15, v16
 v18 = iadd v17, v9
 v19 = iadd v10, v11
 v20 = iadd v12, v13
 v21 = iadd v19, v20
 v22 = iadd v21, v14
 v23 = iadd v18, v22
 return v23
}";
        let module = keel_ir::parse(source).unwrap();
        let pipeline = crate::CodegenPipeline {
            selector: &crate::SelectionTier::Baseline,
            allocator: &crate::regalloc::AllocationTier::Full,
        };
        for mode in [
            crate::BackendMode::default(),
            crate::BackendMode::CompileSpeed,
        ] {
            // Non-shared executable/PIE: exported weak_odr still uses GOT/PLT;
            // pub_fn/pub_data and hidden weak_odr stay DSO-local.
            let mut em = crate::EmissionOptions {
                backend_mode: mode,
                ..Default::default()
            };
            let exe = crate::Request::new(crate::Target::X86_64LinuxGnu, pipeline)
                .emission(em)
                .text(&module)
                .unwrap();
            assert!(exe.contains("\"odr_data\"@GOTPCREL"), "{mode:?}\n{exe}");
            assert!(exe.contains("call\t\"odr_fn\"@PLT"), "{mode:?}\n{exe}");
            assert!(
                !exe.contains("\"hid_odr_data\"@GOTPCREL"),
                "{mode:?}\n{exe}"
            );
            assert!(exe.contains("call\t\"hid_odr_fn\"\n"), "{mode:?}\n{exe}");
            assert!(!exe.contains("\"pub_data\"@GOTPCREL"), "{mode:?}\n{exe}");
            assert!(exe.contains("call\t\"pub_fn\"\n"), "{mode:?}\n{exe}");

            // Shared library (-fPIC): non-local default-visibility symbols must use GOT/PLT,
            // while local and hidden symbols stay DSO-local.
            em.shared_library = true;
            let dso = crate::Request::new(crate::Target::X86_64LinuxGnu, pipeline)
                .emission(em)
                .text(&module)
                .unwrap();
            assert!(dso.contains("\"pub_data\"@GOTPCREL"), "{mode:?}\n{dso}");
            assert!(dso.contains("call\t\"pub_fn\"@PLT"), "{mode:?}\n{dso}");
            assert!(dso.contains("\"odr_data\"@GOTPCREL"), "{mode:?}\n{dso}");
            assert!(dso.contains("call\t\"odr_fn\"@PLT"), "{mode:?}\n{dso}");
            assert!(!dso.contains("\"loc_data\"@GOTPCREL"), "{mode:?}\n{dso}");
            assert!(dso.contains("call\t\"loc_fn\"\n"), "{mode:?}\n{dso}");
            assert!(!dso.contains("\"hid_data\"@GOTPCREL"), "{mode:?}\n{dso}");
            assert!(dso.contains("call\t\"hid_fn\"\n"), "{mode:?}\n{dso}");
            assert!(
                !dso.contains("\"hid_odr_data\"@GOTPCREL"),
                "{mode:?}\n{dso}"
            );
            assert!(dso.contains("call\t\"hid_odr_fn\"\n"), "{mode:?}\n{dso}");
        }

        // Defined __divti3 and fma libcalls route through call_function (no @PLT).
        let libcall_src = "func @__divti3(i128, i128) -> i128 {
block0(v0: i128, v1: i128):
 return v0
}
func @fma(f64, f64, f64) -> f64 {
block0(v0: f64, v1: f64, v2: f64):
 return v0
}
func @caller(i128, i128, f64, f64, f64) -> i128 {
block0(v0: i128, v1: i128, v2: f64, v3: f64, v4: f64):
 v5 = sdiv v0, v1
 v6 = fma v2, v3, v4
 return v5
}";
        let libcall_mod = keel_ir::parse(libcall_src).unwrap();
        let em = crate::EmissionOptions {
            x86_code_model: Some(CodeModel::Kernel),
            ..Default::default()
        };
        let text = crate::Request::new(crate::Target::X86_64LinuxGnu, pipeline)
            .emission(em)
            .text(&libcall_mod)
            .unwrap();
        assert!(text.contains("call\t\"__divti3\"\n"), "{text}");
        assert!(text.contains("call\t\"fma\"\n"), "{text}");
        assert!(!text.contains("\"__divti3\"@PLT"), "{text}");
        assert!(!text.contains("\"fma\"@PLT"), "{text}");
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
                crate::Request::new(crate::Target::X86_64LinuxGnu, pipeline).emission(emission);
            let (result, report) = crate::backend_profile::capture(|| req.text(&module));
            let err = result.unwrap_err();
            assert!(err.message.contains(policy), "{err:?}");
            assert_eq!(
                report.counters[crate::backend_profile::Counter::DirectFunctions as usize],
                0
            );
        }
    }
}
