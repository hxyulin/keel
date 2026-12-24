//! Whether a callee body can be copied into another function at all.
use super::cost::HARD_STACK;
use keel_ir::{Function, Inst, Intrinsic, Purpose};

pub(super) fn eligibility_reason(
    f: &Function,
    admit_noninterposable: bool,
) -> Option<&'static str> {
    eligibility_reason_with_frames(f, admit_noninterposable, FrameSemantics::Preserve)
}

#[derive(Clone, Copy)]
pub(super) enum FrameSemantics {
    Preserve,
    CRequiredInline,
}

pub(super) fn eligibility_reason_with_frames(
    f: &Function,
    admit_noninterposable: bool,
    frames: FrameSemantics,
) -> Option<&'static str> {
    // Every copy of a weak-ODR definition has an equivalent body, so with a
    // binding promise it is admitted like a strong one. Only the caller
    // changes; the definition keeps its linkage, signature and body.
    // An inline-only body exists to be copied.
    if f.attrs.weak
        || (!f.local
            && !f.is_inline_only()
            && !(admit_noninterposable
                && (f.attrs.noninterposable || f.attrs.no_semantic_interposition)))
    {
        return Some("public_definition");
    }
    body_eligibility_reason(f, frames)
}

// The intrinsic registry marks the operations that refer only to SSA operands
// and architectural state. Cloning their arguments preserves their existing
// pinning/effects. Frame observers, nonlocal control flow and owned regions
// keep their separate restrictions.
fn inlineable_target_intrinsic(id: Intrinsic) -> bool {
    id.inlineable()
}

pub(super) fn body_eligibility_reason(
    f: &Function,
    frames: FrameSemantics,
) -> Option<&'static str> {
    if f.attrs.noinline || f.attrs.optnone {
        return Some("noinline");
    }
    if f.attrs.naked || f.attrs.interrupt {
        return Some("special_entry");
    }
    if !f.attrs.alwaysinline
        && keel_ir::FunctionPolicy::resolve(&f.attrs)
            .is_ok_and(|p| p.disabled() || p.inline == Some(false))
    {
        return Some("function_optimization_policy");
    }
    if f.sig.variadic {
        return Some("variadic_callee");
    }
    if f.sig.returns_twice {
        return Some("returns_twice_callee");
    }
    if f.entry_block().is_none() {
        return Some("callee_without_entry");
    }
    if f.stack_slots().map(|(_, s)| u64::from(s.size)).sum::<u64>() > HARD_STACK {
        return Some("callee_hard_stack_declaration_bytes");
    }
    if f.sig
        .params
        .iter()
        .any(|p| matches!(&p.purpose, Purpose::ByVal(l) if l.size() > 128))
    {
        return Some("byval_snapshot_size");
    }
    use keel_ir::InstCloneClass;
    let mut typeids = false;
    for (_, i) in f.layout_insts() {
        let reason = match f.inst_data(i).clone_class() {
            InstCloneClass::Ordinary => None,
            InstCloneClass::DirectCall(func) => f
                .callee(func)
                .sig
                .returns_twice
                .then_some("callee_calls_returns_twice"),
            InstCloneClass::IndirectCall(sig) => f
                .signature(sig)
                .returns_twice
                .then_some("callee_calls_returns_twice"),
            InstCloneClass::Intrinsic(id) => {
                if !matches!(
                    id,
                    Intrinsic::Memcpy
                        | Intrinsic::Memmove
                        | Intrinsic::Memset
                        | Intrinsic::Memcmp
                        | Intrinsic::Debugtrap
                        | Intrinsic::LifetimeStart
                        | Intrinsic::LifetimeEnd
                ) && !inlineable_target_intrinsic(id)
                    && !(matches!(frames, FrameSemantics::CRequiredInline)
                        && matches!(id, Intrinsic::FrameAddress | Intrinsic::StackSave))
                {
                    Some("unsupported_callee_intrinsic")
                } else {
                    None
                }
            }
            InstCloneClass::VaArg => (!f.attrs.alwaysinline).then_some("callee_va_arg"),
            // Exception handling is copied with its personality: see
            // `exception_site_reason`. Without one the body is not valid IR.
            InstCloneClass::Invoke if f.personality.is_none() => Some("callee_invoke"),
            InstCloneClass::Invoke => f
                .call_signature(i)
                .is_some_and(|sig| sig.returns_twice)
                .then_some("callee_calls_returns_twice"),
            InstCloneClass::Exception if f.personality.is_none() => {
                Some("callee_exception_instruction")
            }
            InstCloneClass::Exception => {
                typeids |= matches!(f.inst_data(i), keel_ir::InstData::EhTypeid { .. });
                None
            }
            InstCloneClass::TailCall => Some("callee_tail_call"),
            InstCloneClass::X86RflagsRegion => Some("callee_owned_flags_region"),
            InstCloneClass::InlineAsm(asm) => {
                (!f.attrs.alwaysinline && !asm_is_duplicable(asm)).then_some("callee_inline_asm")
            }
        };
        if reason.is_some() {
            return reason;
        }
    }
    // A copy holds the reachable blocks only, and each `eh_typeid` in it
    // needs a landing pad in it that catches its type.
    if typeids {
        let analysis = crate::analysis::get(f);
        let reachable = analysis.dom.rpo().len();
        if reachable != f.blocks().count() {
            return Some("callee_unreachable_block_with_typeid");
        }
    }
    None
}

/// The caught types that `f` names, for the limit of one function's type
/// table. `None` is the catch-all clause.
pub(super) fn caught_types(f: &Function) -> Vec<Option<&str>> {
    let mut types = Vec::new();
    for (_, i) in f.layout_insts() {
        if let keel_ir::InstData::LandingPad { clauses } = f.inst_data(i) {
            for clause in clauses {
                if let keel_ir::Clause::Catch(typeinfo) = clause {
                    let name = typeinfo.map(|t| f.symbol_name(keel_ir::Symbol::Data(t)));
                    if !types.contains(&name) {
                        types.push(name);
                    }
                }
            }
        }
    }
    types
}

/// The most caught types code generation puts in one function's type table.
const MAX_CAUGHT_TYPES: usize = 63;

/// What [`exception_site_reason`] reads from a callee with a personality.
/// A template's body does not change, so the scheduler keeps one per template.
pub(super) struct ExceptionUse {
    /// Whether the callee has an invoke, a landing pad or an `eh_typeid`. A
    /// personality alone can outlive them.
    handles: bool,
    /// Its [`caught_types`].
    caught: Vec<Option<Box<str>>>,
}

impl ExceptionUse {
    pub(super) fn of(callee: &Function) -> Self {
        let caught = caught_types(callee).into_iter();
        Self {
            handles: handles_exceptions(callee),
            caught: caught.map(|name| name.map(Box::from)).collect(),
        }
    }
}

/// Why a callee with exception handling of its own cannot be copied into
/// `caller` at a plain call. The copy keeps the callee's invokes and landing
/// pads, and the caller's frame takes over the callee's personality, so the
/// two must agree. A pad that resumes then leaves the caller's frame as it
/// left the callee's: the copied `_Unwind_Resume` is a plain call.
pub(super) fn exception_site_reason(
    caller: &Function,
    callee: &Function,
    uses: &ExceptionUse,
) -> Option<&'static str> {
    let personality = callee.personality.as_ref()?;
    if caller
        .personality
        .as_ref()
        .is_some_and(|own| own != personality)
        && uses.handles
    {
        return Some("personality_mismatch");
    }
    if !uses.caught.is_empty() {
        let mut types = caught_types(caller);
        for name in &uses.caught {
            let name = name.as_deref();
            if !types.contains(&name) {
                types.push(name);
            }
        }
        if types.len() > MAX_CAUGHT_TYPES {
            return Some("caught_type_limit");
        }
    }
    None
}

/// Which invokes can take a copy of an eligible callee.
#[derive(Clone, Copy)]
pub(super) enum InvokeSite {
    Any,
    /// Those whose landing pad only runs cleanups.
    CleanupPad,
    None(&'static str),
}

impl InvokeSite {
    /// There, each copied call that can unwind becomes an invoke of the site's
    /// landing pad, and the IR has no invoke through a pointer. A direct call to
    /// a `nounwind` callee stays a call. An eligible callee has no tail call.
    ///
    /// The search for a handler reads one landing pad per call site. A copied
    /// invoke names the copied pad, so that pad must say all that the search
    /// needs: the handlers of the site's pad would be missing from it, and an
    /// exception that the copied pad does not take would pass the site's pad
    /// by. A site's pad without handlers, behind copied pads that take every
    /// exception, loses nothing. When a copied pad resumes unwinding, that call
    /// is an invoke of the site's pad, where the unwinder goes on.
    pub(super) fn of(callee: &Function) -> Self {
        use keel_ir::{Clause, InstCloneClass, InstData};
        let mut site = Self::Any;
        for (_, i) in callee.layout_insts() {
            let data = callee.inst_data(i);
            match data.clone_class() {
                InstCloneClass::IndirectCall(_) => {
                    return Self::None("callee_indirect_call_at_invoke");
                }
                InstCloneClass::Invoke | InstCloneClass::Exception => site = Self::CleanupPad,
                _ => {}
            }
            if let InstData::LandingPad { clauses } = data
                && !clauses
                    .iter()
                    .any(|c| matches!(c, Clause::Cleanup | Clause::Catch(None)))
            {
                return Self::None(EXCEPTION_HANDLING_AT_INVOKE);
            }
        }
        site
    }

    /// Why this callee cannot be copied at the invoke `site` of `caller`.
    pub(super) fn reason(self, caller: &Function, site: Inst) -> Option<&'static str> {
        match self {
            Self::Any => None,
            Self::CleanupPad => {
                let pad = caller.inst_data(site).branch_dests()[1].block;
                let cleans_up = matches!(
                    caller.inst_data(caller.block_insts(pad)[0]),
                    keel_ir::InstData::LandingPad { clauses }
                        if clauses[..] == [keel_ir::Clause::Cleanup]
                );
                (!cleans_up).then_some(EXCEPTION_HANDLING_AT_INVOKE)
            }
            Self::None(reason) => Some(reason),
        }
    }
}

const EXCEPTION_HANDLING_AT_INVOKE: &str = "callee_exception_handling_at_invoke";

/// Whether `f` has an invoke, a landing pad or an `eh_typeid`. A personality
/// alone can outlive them.
fn handles_exceptions(f: &Function) -> bool {
    use keel_ir::InstCloneClass;
    f.layout_insts().any(|(_, i)| {
        matches!(
            f.inst_data(i).clone_class(),
            InstCloneClass::Invoke | InstCloneClass::Exception
        )
    })
}

/// Whether a copy of `asm` in another function assembles and allocates as it
/// does in its own. Every copy repeats the labels its template defines, so
/// only numeric local labels and labels made unique with `%=` are allowed.
/// Asm goto reaches the IR as a selector output whose labels use `%=`.
fn asm_is_duplicable(asm: &keel_ir::InlineAsm) -> bool {
    use keel_ir::{AsmArch, AsmClobber, AsmOperand, PhysReg};
    // A caller's frame can reserve a register the callee's did not: x19 is
    // the AArch64 base pointer of a function that allocates stack, and r15
    // the x86 base of an over-aligned frame, which leaves 13 x86 GPRs.
    let frame_base = |r: &PhysReg| {
        !r.float
            && match r.arch {
                AsmArch::Aarch64 => r.num == 19,
                AsmArch::X86 => r.num == 15,
            }
    };
    let operands = asm.outputs.iter().map(|(op, _)| op).chain(&asm.inputs);
    let registers = asm.outputs.len()
        + asm.inputs.len()
        + asm
            .clobbers
            .iter()
            .filter(|c| matches!(c, AsmClobber::Reg(_)))
            .count();
    registers <= 13
        && !asm
            .clobbers
            .iter()
            .any(|c| matches!(c, AsmClobber::Reg(r) if frame_base(r)))
        && !operands.into_iter().any(|op| match op {
            AsmOperand::Fixed(r) => frame_base(r),
            // A snapshot of the callee's stack pointer.
            AsmOperand::StackPointer => true,
            _ => false,
        })
        && asm_template_is_duplicable(&asm.template)
}

/// Rejects named label definitions and directives that define a symbol or
/// macro. Splitting at `;` as well as newlines can only reject more.
fn asm_template_is_duplicable(template: &str) -> bool {
    // The length of a leading symbol name, including `%` substitutions.
    let name_len = |text: &str| {
        let bytes = text.as_bytes();
        let mut end = 0;
        while end < bytes.len() {
            if bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'.' | b'$') {
                end += 1;
            } else if bytes[end] == b'%' {
                end += 1;
                while end < bytes.len() && matches!(bytes[end], b'=' | b'[' | b']') {
                    end += 1;
                }
            } else {
                break;
            }
        }
        end
    };
    template.split(['\n', ';']).all(|statement| {
        let mut rest = statement.trim_start();
        // Each leading `name:` defines a label.
        loop {
            let (name, after) = rest.split_at(name_len(rest));
            let after = after.trim_start();
            if !name.is_empty() && after.starts_with(':') {
                if !(name.bytes().all(|b| b.is_ascii_digit()) || name.contains("%=")) {
                    return false;
                }
                rest = after[1..].trim_start();
                continue;
            }
            // `name = value` assigns a symbol; `==` is a comparison.
            if !name.is_empty() && after.starts_with('=') && !after.starts_with("==") {
                return false;
            }
            let directive = name.to_ascii_lowercase();
            return !matches!(
                directive.as_str(),
                ".set" | ".equ" | ".equiv" | ".eqv" | ".macro" | ".comm" | ".lcomm" | ".symver"
            );
        }
    })
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use keel_ir::{EntityRef, InstData, Type};
    // Isolated guard fixtures may be structurally invalid whole functions: these
    // test exact decisions without implying the verifier accepts such inputs.
    #[test]
    fn eligibility_reports_each_unsupported_construct() {
        let source = "func @h(ptr) local {\nblock0(v0: ptr):\n return\n}";
        for (body, expected) in [
            ("v1 = va_arg.i64 v0\n return", "callee_va_arg"),
            (
                "v1, v2 = landingpad cleanup\n return",
                "callee_exception_instruction",
            ),
            (
                "v1 = eh_typeid @type\n return",
                "callee_exception_instruction",
            ),
            ("return_call @external(v0)", "callee_tail_call"),
            ("return_call_indirect v0(v0) : (ptr)", "callee_tail_call"),
            (
                "invoke @external(v0), block1, block2\nblock1:\n return\nblock2:\n trap",
                "callee_invoke",
            ),
        ] {
            let text = format!(
                "decl @external(ptr)\ndecl data @type\n{}",
                source.replace(" return", body)
            );
            let module = keel_ir::parse(&text).unwrap();
            assert_eq!(
                eligibility_reason(&module.functions[0], false),
                Some(expected),
                "{text}"
            );
        }
        let agg = keel_ir::parse(
            "func @h(ptr) local {\n ss0 = stack_slot 16, align 8\nblock0(v0: ptr):\n v1 = va_arg_aggregate [2 x i64], v0, ss0\n return\n}",
        )
        .unwrap();
        assert_eq!(
            eligibility_reason(&agg.functions[0], false),
            Some("callee_va_arg")
        );
        // A personality is legal in a template: `exception_site_reason`
        // decides each site.
        for (attrs, expected) in [
            ("returns_twice local", Some("returns_twice_callee")),
            ("local personality @p", None),
        ] {
            let text = source.replace("local {", &format!("{attrs} {{"));
            let module = keel_ir::parse(&text).unwrap();
            assert_eq!(eligibility_reason(&module.functions[0], false), expected);
        }
        let mut f = Function::new("empty", keel_ir::Signature::new(&[], &[]));
        f.local = true;
        assert_eq!(eligibility_reason(&f, false), Some("callee_without_entry"));
        let fields = vec!["i64"; 17].join(", ");
        let module = keel_ir::parse(&format!(
            "func @h(ptr byval {{{fields}}}) local {{\nblock0(v0: ptr):\n return\n}}"
        ))
        .unwrap();
        assert_eq!(
            eligibility_reason(&module.functions[0], false),
            Some("byval_snapshot_size")
        );
        for (template, constraints, inlinable) in [
            ("", "", true),
            ("cmp %1, %2\n\tcmova %3, %0", "=r,0,r,r,r", true),
            ("1:\n\tjnz 1b", "~{cc}", true),
            (".Lspin_%=: pause; jmp .Lspin_%=", "", true),
            ("lbl_%=: 1: nop", "~{x0}", true),
            ("a == 1", "", true),
            ("spin: jmp spin", "", false),
            ("nop\n  done :", "", false),
            ("1: x%0: nop", "", false),
            ("sym = 1", "", false),
            (".set sym, 1", "", false),
            ("  .MACRO m\n.endm", "", false),
            ("nop", "~{x19}", false),
            ("nop", "~{r15}", false),
            ("nop", "{r15}", false),
            ("nop", "rsp", false),
            ("nop", &vec!["r"; 14].join(","), false),
        ] {
            let mut module = keel_ir::parse(source).unwrap();
            let f = &mut module.functions[0];
            let inst = f.layout_insts().next().unwrap().1;
            let outputs = constraints.matches('=').count();
            let asm =
                keel_ir::InlineAsm::new(template, constraints, &vec![Type::I64; outputs]).unwrap();
            let args = vec![keel_ir::Value::new(0); asm.inputs.len()];
            *f.inst_data_mut(inst) = InstData::InlineAsm {
                asm: Box::new(asm),
                args,
            };
            let expected = (!inlinable).then_some("callee_inline_asm");
            assert_eq!(
                eligibility_reason(f, false),
                expected,
                "{template:?} {constraints}"
            );
        }
        for indirect in [false, true] {
            let mut module = keel_ir::parse(source).unwrap();
            let f = &mut module.functions[0];
            let mut sig = keel_ir::Signature::new(&[], &[]);
            sig.returns_twice = true;
            let call = if indirect {
                let sig = f.import_signature(sig);
                InstData::CallIndirect {
                    sig,
                    callee: keel_ir::Value::new(0),
                    args: vec![].into(),
                }
            } else {
                let func = f.import_function("external", sig);
                InstData::Call {
                    func,
                    args: vec![].into(),
                }
            };
            let inst = f.layout_insts().next().unwrap().1;
            *f.inst_data_mut(inst) = call;
            assert_eq!(
                eligibility_reason(f, false),
                Some("callee_calls_returns_twice")
            );
        }
    }
}
