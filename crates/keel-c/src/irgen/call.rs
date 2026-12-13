//! Calls, including library builtins, overflow builtins and checked memory builtins.

use super::*;
use crate::int_const::IntTy;
use crate::library_builtins::{LibraryBuiltin, StandardLibraryCall};
use keel_ir::UnaryOp;
use std::ops::RangeInclusive;

impl<'g, 'p, 'f> FnGen<'g, 'p, 'f> {
    /// The signature to call global function `g` with.
    /// Function `g` (of type `fty`), imported into this function under its
    /// symbol. Once imported, later imports find it by name, so a fixed
    /// signature need not be built again.
    pub(super) fn import_global(
        &mut self,
        g: usize,
        fty: &FuncTy,
        args: Option<&[Ty]>,
    ) -> R<keel_ir::FuncRef> {
        let fixed = fty.has_prototype() || self.g.p.globals[g].func.is_some();
        if fixed && let Some(&fref) = self.callees.get(&g) {
            return Ok(fref);
        }
        let sig = self.callee_signature(g, fty, args)?;
        let fref = self
            .b
            .import_function(self.g.p.globals[g].symbol, sig.clone());
        // A preceding address-of may have imported an unspecified empty
        // signature. The first unprototyped call supplies its promoted ABI.
        if !fixed {
            self.b.function_mut().callee_mut(fref).sig = sig;
        }
        if fixed {
            self.callees.insert(g, fref);
        }
        Ok(fref)
    }

    fn callee_signature(&mut self, g: usize, fty: &FuncTy, args: Option<&[Ty]>) -> R<Signature> {
        let global = &self.g.p.globals[g];
        let final_ty = global.ty.func().unwrap();
        if global.func.is_some() || final_ty.has_prototype() {
            return self.g.signature(final_ty, g, &[]);
        }
        if fty.has_prototype() {
            return self.g.signature(fty, g, &[]);
        }
        if let Some(deferred) = &mut self.g.deferred {
            // An earlier reached body may already have fixed this signature.
            deferred.needs_module = true;
            return Err(Error::new(
                Loc::default(),
                "unprototyped call needs module state",
            ));
        }
        if let Some(sig) = self.g.unprototyped.get(&g) {
            return Ok(sig.clone());
        }
        let sig = self.g.signature(fty, g, args.unwrap_or(&[]))?;
        // An actual zero-argument call fixes the signature too. Address-only
        // imports do not, and are completed after all bodies are lowered.
        if args.is_some() {
            self.g.unprototyped.insert(g, sig.clone());
        }
        Ok(sig)
    }

    /// Proof used only to defer ordinary aggregate argument copying. Any
    /// unknown effect, volatile access, call or initialization is a barrier.
    fn may_change_memory(&self, e: &Expr<'p>) -> bool {
        if self.object_flags(&e.ty, &e.sugar).volatile {
            return true;
        }
        match &e.kind {
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Str(_)
            | ExprKind::LabelAddr(_)
            | ExprKind::Local(_)
            | ExprKind::Global(_) => false,
            ExprKind::Unary(_, a)
            | ExprKind::Cast(a)
            | ExprKind::Deref(a)
            | ExprKind::Addr(a) => self.may_change_memory(a),
            ExprKind::Member(m) => self.may_change_memory(m.base),
            ExprKind::VectorIndex(a, b)
            | ExprKind::Binary(_, a, b)
            | ExprKind::PtrAdd(a, b, _)
            | ExprKind::PtrDiff(a, b, _)
            | ExprKind::LogAnd(a, b)
            | ExprKind::LogOr(a, b)
            | ExprKind::Comma(a, b) => self.may_change_memory(a) || self.may_change_memory(b),
            ExprKind::Cond(a, b, c) => {
                self.may_change_memory(a) || self.may_change_memory(b) || self.may_change_memory(c)
            }
            _ => true,
        }
    }

    fn small_signed_decimal(&mut self, args: &[Expr<'p>], e: &Expr<'p>) -> R<Option<Value>> {
        if self.g.debug && !self.g.optimized_debug
            || keel_ir::FunctionPolicy::resolve(&self.b.function().attrs)
                .is_ok_and(keel_ir::FunctionPolicy::disabled)
        {
            return Ok(None);
        }
        let [dst, capacity, format, value] = args else {
            return Ok(None);
        };
        if value.ty != Ty::Int(crate::types::IntKind::Int)
            || !fold_int(capacity, FOLD_DEPTH, self.g.p.c_layout)
                .is_some_and(|n| (12..=i64::from(i32::MAX)).contains(&n))
        {
            return Ok(None);
        }
        let mut format = format;
        while let ExprKind::Cast(inner) = format.kind {
            format = inner;
        }
        let ExprKind::Addr(literal) = format.kind else {
            return Ok(None);
        };
        let ExprKind::Str(id) = literal.kind else {
            return Ok(None);
        };
        let literal = &self.g.p.strings[id];
        if literal.unit != 1 || literal.bytes != b"%d\0" {
            return Ok(None);
        }
        // The literal format has no other conversions, and every i32 and
        // its terminating zero fit in 12 bytes.
        const NAME: &str = "keel.c.format_i32";
        if self.g.p.globals.iter().any(|global| global.symbol == NAME) {
            return Ok(None);
        }
        let sig = Signature::new(&[Type::Ptr, Type::I32], &[Type::I32]);
        if !self.g.module.has_symbol(NAME) {
            let mut helpers = keel_ir::parse(include_str!("decimal_format.keel"))
                .expect("the internal decimal formatter is valid IR");
            self.g.module.functions.append(&mut helpers.functions);
        }
        self.set_loc(e.loc);
        let dst = self.val(dst)?;
        let value = self.val(value)?;
        let callee = self.b.import_function(NAME, sig);
        let call = self.b.ins().call(callee, &[dst, value]);
        Ok(Some(self.b.function().first_result(call)))
    }

    pub(super) fn call(
        &mut self,
        f: &Expr<'p>,
        args: &[Expr<'p>],
        e: &Expr<'p>,
    ) -> R<Option<Value>> {
        let fty = f.ty.pointee().and_then(Ty::func).unwrap();
        // The complete translation unit supplies symbol identity and all
        // declarations, including definitions after this call's source position.
        if self.g.p.target != keel_ir::Target::Wasm32UnknownUnknown
            && let ExprKind::Addr(inner) = f.kind
            && let ExprKind::Global(index) = inner.kind
        {
            let global = &self.g.p.globals[index];
            if let Some(operation) = StandardLibraryCall::named(global.name)
                && operation.allowed(self.g.library_builtins, self.g.p.target)
                && self.g.library_builtin_symbols[index]
                && global.library_builtin_compatible
                && operation.prototype(&Ty::Func(fty))
                && global.name == global.symbol
                && !global.defined
                && !global.internal
                && global.weak.is_none()
                && !global.returns_twice
                && !global.incompatible_return
            {
                match operation {
                    StandardLibraryCall::DecimalSnprintf => {
                        if let Some(value) = self.small_signed_decimal(args, e)? {
                            return Ok(Some(value));
                        }
                    }
                    StandardLibraryCall::Builtin(operation) => {
                        if let Some(value) = self.library_builtin(operation, index, fty, args, e)? {
                            return Ok(Some(value));
                        }
                    }
                }
            }
        }
        let mapping = self.g.abi_mapping(fty, usize::MAX, &[])?;
        self.set_loc(e.loc);
        let mut vals = Vec::with_capacity(
            args.len() + usize::from(matches!(mapping.result, ResultMapping::Indirect)),
        );
        let ret_slot = if fty.ret.is_pair_or_struct() {
            let slot = self.temporary_slot(&fty.ret, e.loc)?;
            if matches!(mapping.result, ResultMapping::Indirect) {
                vals.push(self.full_temporary(slot));
            }
            Some(slot)
        } else {
            None
        };
        // The ABI consumes aggregate addresses at the call instruction.
        // Freeze an argument's bytes now when later evaluation could change
        // them. With no intervening effects, immediate ABI copying suffices.
        let mut snapshots = Vec::new();
        // Snapshot addresses, whose lifetimes end after the call.
        let mut copies = Vec::new();
        if args.iter().any(|arg| arg.ty.is_pair_or_struct()) {
            snapshots.resize(args.len(), false);
            let mut later_effect = self.may_change_memory(f);
            for (index, arg) in args.iter().enumerate().rev() {
                snapshots[index] = later_effect;
                later_effect |= self.may_change_memory(arg);
            }
        }
        for (index, arg) in args.iter().enumerate() {
            if !fty.has_prototype() && arg.ty.is_pair_or_struct() {
                return Err(Error::new(arg.loc, "struct argument without a prototype"));
            }
            if index >= fty.params.len()
                && (arg.ty.is_pair_or_struct()
                    || arg
                        .ty
                        .int_kind()
                        .is_some_and(|k| k.size_with_layout(self.g.p.c_layout) == 16)
                        && self.g.p.target != keel_ir::Target::Aarch64LinuxGnu)
            {
                return Err(Error::new(
                    arg.loc,
                    "this variadic argument type is not supported",
                ));
            }
            let mut value = self.val(arg)?;
            if matches!(mapping.params.get(index), Some(ParamMapping::Omitted)) {
                continue;
            }
            if arg.ty.is_pair_or_struct() && snapshots[index] {
                let layout =
                    self.aggregate_place(value, &arg.ty, MemoryFlags::default(), arg.loc)?;
                let Place::Aggregate { size, align, .. } = layout else {
                    unreachable!()
                };
                let slot = self.b.create_stack_slot(size.max(1), align);
                let copy = self.start_temporary(slot);
                self.copy(copy, value, &arg.ty);
                copies.push(copy);
                value = copy;
            }
            vals.push(value);
        }
        // Argument types decide the signature only without a prototype.
        let extra: Vec<Ty> = if fty.has_prototype() {
            Vec::new()
        } else {
            args.iter().map(|a| a.ty).collect()
        };
        self.set_loc(e.loc);
        let direct = match &f.kind {
            ExprKind::Addr(inner) => match inner.kind {
                ExprKind::Global(g) if matches!(inner.ty, Ty::Func(_)) => Some(g),
                _ => None,
            },
            _ => None,
        };
        let inst = match direct {
            Some(g) => {
                let global = &self.g.p.globals[g];
                if self.has_cleanup() && crate::parse::nonlocal_exit(global) {
                    return Err(Error::new(
                        e.loc,
                        "nonlocal exit/returns-twice call in a function containing cleanup locals is not supported yet",
                    ));
                }
                self.g.use_global(g);
                let fref = self.import_global(g, fty, Some(&extra))?;
                let function = self.b.function();
                let sig = &function.callee(fref).sig;
                if !fty.has_prototype()
                    && (sig.params.len() != vals.len()
                        || sig
                            .params
                            .iter()
                            .zip(&vals)
                            .any(|(p, &v)| p.ty != function.value_type(function.resolve(v))))
                {
                    return Err(Error::new(
                        e.loc,
                        "unprototyped call arguments do not match the known function ABI",
                    ));
                }
                self.b.ins().build(InstData::Call {
                    func: fref,
                    args: vals.into(),
                })
            }
            None => {
                let callee = self.val(f)?;
                let unprototyped = FuncTy {
                    params: &[],
                    ..*fty
                };
                let sig = self.g.signature(
                    if fty.has_prototype() {
                        fty
                    } else {
                        &unprototyped
                    },
                    usize::MAX,
                    &extra,
                )?;
                let sig = self.b.import_signature(sig);
                self.b.ins().build(InstData::CallIndirect {
                    sig,
                    callee,
                    args: vals.into(),
                })
            }
        };
        for copy in copies {
            self.end_temporary(copy);
        }
        if direct.is_some_and(|g| self.g.p.globals[g].function_attrs.noreturn) {
            self.b.ins().trap();
            self.terminated = true;
            self.ensure_block();
            // A GNU noreturn function can have a non-void return type.
            // Its nominal result must not escape into this unreachable block.
            return Ok(if fty.ret == Ty::Void {
                None
            } else {
                Some(self.zero(if ret_slot.is_some() {
                    Type::Ptr
                } else {
                    fty.ret.ir_with_layout(self.g.p.c_layout)
                }))
            });
        }
        if let Some(slot) = ret_slot {
            return Ok(Some(self.b.ins().stack_addr(slot)));
        }
        Ok(self.b.function().inst_results(inst).first().copied())
    }

    /// The value of a recognized library call, or `None` where only the library
    /// can compute it.
    fn library_builtin(
        &mut self,
        operation: LibraryBuiltin,
        g: usize,
        fty: &FuncTy,
        args: &[Expr<'p>],
        e: &Expr<'p>,
    ) -> R<Option<Value>> {
        use LibraryBuiltin as L;
        let darwin = self.g.p.target == keel_ir::Target::Aarch64AppleDarwin;
        let op = match operation {
            L::Memcpy | L::Memmove | L::Memset | L::Memcmp => {
                return self.builtin(Builtin::Memory(operation.intrinsic().unwrap()), args, e);
            }
            L::Abs | L::Labs | L::Llabs => return self.builtin(Builtin::Abs, args, e),
            L::Fabs | L::Fabsf | L::Fabsl => return self.builtin(Builtin::Fabs, args, e),
            L::Copysign | L::Copysignf | L::Copysignl => {
                return self.builtin(Builtin::Copysign, args, e);
            }
            L::Sqrt | L::Sqrtf | L::Sqrtl => {
                return self.library_sqrt(g, fty, &args[0], e.loc).map(Some);
            }
            L::Strlen => {
                let string =
                    crate::eval::eval_constant_with_layout(&args[0], false, self.g.p.c_layout);
                let Some(Const::Addr(Base::Str(string), offset)) = string else {
                    return Ok(None);
                };
                let string = &self.g.p.strings[string];
                let bytes = usize::try_from(offset)
                    .ok()
                    .filter(|_| string.unit == 1)
                    .and_then(|offset| string.bytes.get(offset..));
                let Some(length) = bytes.and_then(|bytes| bytes.iter().position(|&b| b == 0))
                else {
                    return Ok(None);
                };
                return Ok(Some(self.b.ins().iconst(Type::I64, length as i64)));
            }
            // Baseline x86-64 has neither rounding nor fused instructions, and
            // its library selects the ones the CPU has.
            L::Floor
            | L::Floorf
            | L::Floorl
            | L::Ceil
            | L::Ceilf
            | L::Ceill
            | L::Trunc
            | L::Truncf
            | L::Truncl
            | L::Round
            | L::Roundf
            | L::Roundl
            | L::Fma
            | L::Fmaf
            | L::Fmal
                if self.g.p.target == keel_ir::Target::X86_64LinuxGnu =>
            {
                return Ok(None);
            }
            L::Lround | L::Lroundf | L::Lroundl | L::Llround | L::Llroundf | L::Llroundl
                if !darwin && self.math_errno(e.loc)? =>
            {
                return Ok(None);
            }
            L::Floor | L::Floorf | L::Floorl => Some(UnaryOp::Ffloor),
            L::Ceil | L::Ceilf | L::Ceill => Some(UnaryOp::Fceil),
            L::Trunc | L::Truncf | L::Truncl => Some(UnaryOp::Ftrunc),
            _ => None,
        };
        let vals = args
            .iter()
            .map(|arg| self.val(arg))
            .collect::<R<Vec<_>>>()?;
        self.set_loc(e.loc);
        if let Some(op) = op {
            return Ok(Some(self.b.ins().unary(op, vals[0])));
        }
        Ok(Some(match (operation, &vals[..]) {
            (_, &[a, b, c]) => self.b.ins().fma(a, b, c),
            (_, &[a, b]) => {
                // `fmin`/`fmax` preserve IEEE signed-zero ordering (-0.0 < +0.0);
                // C `fmin`/`fmax` return the non-NaN operand when only one is NaN.
                let min_max = match operation {
                    L::Fmin | L::Fminf | L::Fminl => self.b.ins().fmin(a, b),
                    _ => self.b.ins().fmax(a, b),
                };
                let b_nan = self.b.ins().fcmp(FloatCC::Ne, b, b);
                let with_a = self.b.ins().select(b_nan, a, min_max);
                let a_nan = self.b.ins().fcmp(FloatCC::Ne, a, a);
                self.b.ins().select(a_nan, b, with_a)
            }
            (_, &[mut x]) => {
                // Adding the largest value below one half carries exactly the
                // values that round up.
                let integer = fty.ret.is_integer();
                if integer && self.b.function().value_type(x) == Type::F32 {
                    x = self.b.ins().convert(ConvertOp::Fpext, Type::F64, x);
                }
                let half = if self.b.function().value_type(x) == Type::F32 {
                    self.b.ins().f32const(0.5f32.next_down())
                } else {
                    self.b.ins().f64const(0.5f64.next_down())
                };
                let half = self.b.ins().fcopysign(half, x);
                let sum = self.b.ins().fadd(x, half);
                if integer {
                    self.b.ins().convert(ConvertOp::Fptosi, Type::I64, sum)
                } else {
                    self.b.ins().unary(UnaryOp::Ftrunc, sum)
                }
            }
            _ => unreachable!("the prototype was checked"),
        }))
    }

    /// Whether library math functions must keep their `errno` effects here.
    fn math_errno(&self, loc: Loc) -> R<bool> {
        let policy = keel_ir::FunctionPolicy::resolve(&self.b.function().attrs)
            .map_err(|message| Error::new(loc, message))?;
        Ok(policy
            .math_errno
            .unwrap_or(self.g.library_builtins.preserves_math_errno()))
    }

    /// A recognized `sqrt`, `sqrtf` or `sqrtl` call. Darwin's libm never sets
    /// `errno`, so it is just `fsqrt`. Linux libm sets `errno` for negative
    /// inputs, so those and NaNs still call the library when preserving errno.
    /// An explicit no-errno policy permits direct hardware square root there too.
    fn library_sqrt(&mut self, g: usize, fty: &FuncTy, arg: &Expr<'p>, loc: Loc) -> R<Value> {
        let x = self.val(arg)?;
        self.set_loc(loc);
        let math_errno = self.math_errno(loc)?;
        if self.g.p.target == keel_ir::Target::Aarch64AppleDarwin || !math_errno {
            return Ok(self.b.ins().fsqrt(x));
        }
        let ty = fty.ret.ir_with_layout(self.g.p.c_layout);
        let zero = if ty == Type::F32 {
            self.b.ins().f32const(0.0)
        } else {
            self.b.ins().f64const(0.0)
        };
        // Ordered: false for NaN.
        let in_domain = self.b.ins().fcmp(FloatCC::Ge, x, zero);
        let fast = self.new_block();
        let slow = self.new_block();
        let done = self.new_block();
        let result = self.b.append_block_param(done, ty);
        self.b.ins().brif(in_domain, fast, &[], slow, &[]);
        self.b.seal_block(fast);
        self.b.seal_block(slow);
        self.switch_to(fast);
        let root = self.b.ins().fsqrt(x);
        self.b.ins().jump(done, &[root]);
        self.switch_to(slow);
        self.g.use_global(g);
        let fref = self.import_global(g, fty, Some(&[]))?;
        let call = self.b.ins().call(fref, &[x]);
        let root = self.b.function().inst_results(call)[0];
        self.b.ins().jump(done, &[root]);
        self.b.seal_block(done);
        self.switch_to(done);
        Ok(result)
    }

    /// The exact operation on the operands' values, stored in the type `args[2]`
    /// points to, and whether that type cannot hold it.
    pub(super) fn generic_overflow(
        &mut self,
        op: OverflowOp,
        args: &[Expr<'p>],
        vals: &[Value],
        loc: Loc,
    ) -> R<Value> {
        let result_ty = args[2].ty.pointee().unwrap();
        let (value, overflow) = self.overflow_value(op, args, vals, result_ty, loc)?;
        let flags = self.object_flags(result_ty, &args[2].sugar.pointee(self.g.p.typedefs));
        self.b.ins().store_with_flags(value, vals[2], flags);
        Ok(overflow)
    }

    fn overflow_value(
        &mut self,
        op: OverflowOp,
        args: &[Expr<'p>],
        vals: &[Value],
        result_ty: &Ty<'p>,
        loc: Loc,
    ) -> R<(Value, Value)> {
        let layout = self.g.p.c_layout;
        let int = |ty: &Ty| IntTy::of(ty, layout).unwrap();
        // Values of `ty`; only those an i128 can also hold.
        let limits = |ty: IntTy| {
            let min = ty.min().to_i128().unwrap();
            min..=ty.max().to_i128().unwrap_or(i128::MAX)
        };
        // Values the operand can have, unless some exceed i128.
        let range = |arg: &Expr| match crate::eval::eval_constant_with_layout(arg, false, layout) {
            Some(crate::eval::Const::Int(value)) => value.to_i128().map(|v| v..=v),
            _ => int(&arg.ty).max().to_i128().map(|_| limits(int(&arg.ty))),
        };
        let within = |inner: &RangeInclusive<i128>, outer: &RangeInclusive<i128>| {
            outer.contains(inner.start()) && outer.contains(inner.end())
        };
        let result = int(result_ty);
        let ranges = [range(&args[0]), range(&args[1])];
        let fits = |i: usize| {
            int(&args[i].ty) == result
                || ranges[i]
                    .as_ref()
                    .is_some_and(|r| within(r, &limits(result)))
        };
        if fits(0) && fits(1) && !(op == OverflowOp::Umul && result.width() == 128) {
            let a = self.convert(vals[0], &args[0].ty, result_ty, loc)?;
            let b = self.convert(vals[1], &args[1].ty, result_ty, loc)?;
            let op = match op {
                OverflowOp::Uadd if result.signed() => OverflowOp::Sadd,
                OverflowOp::Usub if result.signed() => OverflowOp::Ssub,
                OverflowOp::Umul if result.signed() => OverflowOp::Smul,
                op => op,
            };
            return Ok(self.b.ins().overflow(op, a, b));
        }
        // The operation is monotonic in each operand, so its extreme values
        // are at the ends of their ranges.
        let exact = if let [Some(a), Some(b)] = &ranges {
            let apply = match op {
                OverflowOp::Uadd => i128::checked_add,
                OverflowOp::Usub => i128::checked_sub,
                _ => i128::checked_mul,
            };
            [a.start(), a.end()]
                .into_iter()
                .flat_map(|&a| [b.start(), b.end()].map(|&b| apply(a, b)))
                .collect::<Option<Vec<_>>>()
        } else {
            None
        };
        if let Some(exact) = exact
            && let Some(wide) = [IntKind::Int, IntKind::LLong, IntKind::Int128]
                .map(Ty::Int)
                .into_iter()
                .find(|wide| {
                    let limits = limits(int(wide));
                    int(wide).width() >= result.width() && exact.iter().all(|v| limits.contains(v))
                })
        {
            let a = self.convert(vals[0], &args[0].ty, &wide, loc)?;
            let b = self.convert(vals[1], &args[1].ty, &wide, loc)?;
            let op = match op {
                OverflowOp::Uadd => BinaryOp::Iadd,
                OverflowOp::Usub => BinaryOp::Isub,
                _ => BinaryOp::Imul,
            };
            let exact = self.b.ins().binary(op, a, b);
            let value = self.convert(exact, &wide, result_ty, loc)?;
            let overflow = if int(&wide).width() == result.width() && !result.signed() {
                let zero = self.zero(wide.ir_with_layout(layout));
                self.b.ins().icmp(IntCC::Slt, exact, zero)
            } else {
                let held = self.convert(value, result_ty, &wide, loc)?;
                self.b.ins().icmp(IntCC::Ne, held, exact)
            };
            return Ok((value, overflow));
        }
        self.magnitude_overflow(op, args, vals, result_ty, loc)
    }

    /// Compute using unsigned magnitudes, retaining a carry beyond 128 bits.
    /// This avoids both signed overflow and an IR integer wider than i128.
    fn magnitude_overflow(
        &mut self,
        op: OverflowOp,
        args: &[Expr<'p>],
        vals: &[Value],
        result_ty: &Ty<'p>,
        loc: Loc,
    ) -> R<(Value, Value)> {
        let wide_ty = Ty::Int(IntKind::UInt128);
        let wide = Type::I128;
        let a = self.convert(vals[0], &args[0].ty, &wide_ty, loc)?;
        let b = self.convert(vals[1], &args[1].ty, &wide_ty, loc)?;
        let zero = self.b.ins().iconst(wide, 0);
        let no = self.b.ins().iconst(Type::I8, 0);
        let yes = self.b.ins().iconst(Type::I8, 1);
        let an = if args[0].ty.is_signed() {
            self.b.ins().icmp(IntCC::Slt, a, zero)
        } else {
            no
        };
        let bn = if args[1].ty.is_signed() {
            self.b.ins().icmp(IntCC::Slt, b, zero)
        } else {
            no
        };
        let na = self.b.ins().ineg(a);
        let nb = self.b.ins().ineg(b);
        let am = self.b.ins().select(an, na, a);
        let bm = self.b.ins().select(bn, nb, b);
        let (magnitude, negative, carry) = if op == OverflowOp::Umul {
            let negative = self.b.ins().xor(an, bn);
            let (product, carry) = if args[..2]
                .iter()
                .any(|a| a.ty.int_kind().unwrap().size() == 16)
            {
                // a0*b0 + (a0*b1 + a1*b0)*2^64. Detect every
                // discarded high limb and carry without computing i256.
                let shift = self.b.ins().iconst(wide, 64);
                let mask = self.b.ins().iconst(wide, -1);
                let mask = self.b.ins().ushr(mask, shift);
                let al = self.b.ins().and(am, mask);
                let bl = self.b.ins().and(bm, mask);
                let ah = self.b.ins().ushr(am, shift);
                let bh = self.b.ins().ushr(bm, shift);
                let ll = self.b.ins().imul(al, bl);
                let lh = self.b.ins().imul(al, bh);
                let hl = self.b.ins().imul(ah, bl);
                let ah_nonzero = self.b.ins().icmp(IntCC::Ne, ah, zero);
                let bh_nonzero = self.b.ins().icmp(IntCC::Ne, bh, zero);
                let hh_nonzero = self.b.ins().and(ah_nonzero, bh_nonzero);
                let lh_high = self.b.ins().ushr(lh, shift);
                let hl_high = self.b.ins().ushr(hl, shift);
                let high = self.b.ins().or(lh_high, hl_high);
                let high_nonzero = self.b.ins().icmp(IntCC::Ne, high, zero);
                let lh_low = self.b.ins().shl(lh, shift);
                let hl_low = self.b.ins().shl(hl, shift);
                let (sum, c1) = self.b.ins().overflow(OverflowOp::Uadd, ll, lh_low);
                let (product, c2) = self.b.ins().overflow(OverflowOp::Uadd, sum, hl_low);
                let c = self.b.ins().or(c1, c2);
                let high = self.b.ins().or(hh_nonzero, high_nonzero);
                (product, self.b.ins().or(c, high))
            } else {
                (self.b.ins().imul(am, bm), no)
            };
            (product, negative, carry)
        } else {
            // Subtraction is addition with the second mathematical sign
            // reversed; negative zero is harmless and normalized below.
            let bn = if op == OverflowOp::Usub {
                self.b.ins().xor(bn, yes)
            } else {
                bn
            };
            let same_sign = self.b.ins().icmp(IntCC::Eq, an, bn);
            let (sum, carry) = self.b.ins().overflow(OverflowOp::Uadd, am, bm);
            let a_larger = self.b.ins().icmp(IntCC::Uge, am, bm);
            let ab = self.b.ins().isub(am, bm);
            let ba = self.b.ins().isub(bm, am);
            let difference = self.b.ins().select(a_larger, ab, ba);
            let difference_sign = self.b.ins().select(a_larger, an, bn);
            let magnitude = self.b.ins().select(same_sign, sum, difference);
            let negative = self.b.ins().select(same_sign, an, difference_sign);
            (magnitude, negative, self.b.ins().and(same_sign, carry))
        };
        let nonzero = self.b.ins().icmp(IntCC::Ne, magnitude, zero);
        // A wrapped zero with carry is still a nonzero mathematical value.
        let nonzero = self.b.ins().or(nonzero, carry);
        let negative = self.b.ins().and(negative, nonzero);
        let kind = result_ty.int_kind().unwrap();
        let bits = kind.size_with_layout(self.g.p.c_layout) * 8;
        let all = self.b.ins().iconst(wide, -1);
        let wide_bits = wide.bytes().unwrap() * 8;
        let limit = if kind.signed() {
            let shift = self
                .b
                .ins()
                .iconst(wide, i64::from(wide_bits) - bits as i64 + 1);
            let positive_max = self.b.ins().ushr(all, shift);
            let one = self.b.ins().uext(wide, negative);
            self.b.ins().iadd(positive_max, one)
        } else if bits == u64::from(wide_bits) {
            all
        } else {
            let shift = self
                .b
                .ins()
                .iconst(wide, i64::from(wide_bits) - bits as i64);
            self.b.ins().ushr(all, shift)
        };
        let too_large = self.b.ins().icmp(IntCC::Ugt, magnitude, limit);
        let overflow = self.b.ins().or(carry, too_large);
        let overflow = if kind.signed() {
            overflow
        } else {
            self.b.ins().or(overflow, negative)
        };
        let negated = self.b.ins().ineg(magnitude);
        let wrapped = self.b.ins().select(negative, negated, magnitude);
        let value = self.convert(wrapped, &wide_ty, result_ty, loc)?;
        Ok((value, overflow))
    }

    /// Checked memory builtins carry a canonical C prototype even when a
    /// fortified header has not declared the runtime entry point.
    pub(super) fn checked_memory_builtin(
        &mut self,
        id: Intrinsic,
        args: &[Expr<'p>],
        vals: &[Value],
        e: &Expr<'p>,
    ) -> R<Value> {
        let name = match id {
            Intrinsic::Memcpy => "__memcpy_chk",
            Intrinsic::Memmove => "__memmove_chk",
            Intrinsic::Memset => "__memset_chk",
            _ => unreachable!(),
        };
        let params: Vec<_> = args.iter().map(|arg| arg.ty).collect();
        let mut declared = None;
        // Inspect the completed translation unit, including declarations
        // after the builtin's source position. Never use an incompatible
        // ordinary declaration to choose the builtin's ABI.
        for (g, global) in self.g.p.globals.iter().enumerate() {
            if global.name != name && global.symbol != name {
                continue;
            }
            if !crate::expr::checked_memory_prototype(id, &global.ty) {
                return Err(Error::new(
                    e.loc,
                    "invalid checked memory builtin prototype",
                ));
            }
            if global.returns_twice {
                return Err(Error::new(
                    e.loc,
                    "incompatible checked memory builtin attributes: returns_twice",
                ));
            }
            declared = Some(g);
        }
        // Prove the values actually emitted, after all argument evaluation.
        // The AST evaluator represents integers as i64 and is not a sound
        // proof for expression trees containing __int128 arithmetic. A
        // canonical size_t constant in IR already has its final 64-bit bits.
        fn constant(f: &Function, v: Value, depth: u8) -> Option<u64> {
            let depth = depth.checked_sub(1)?;
            let v = f.resolve(v);
            let ValueDef::Result(i, 0) = f.value_def(v) else {
                return None;
            };
            let mask = |ty: Type| match ty {
                Type::I8 => Some(0xff),
                Type::I16 => Some(0xffff),
                Type::I32 => Some(0xffff_ffff),
                Type::I64 => Some(u64::MAX),
                _ => None,
            };
            if f.inst_results(i) != [v] {
                return None;
            }
            match f.inst_data(i) {
                InstData::Iconst { ty, imm } => Some(*imm as u64 & mask(*ty)?),
                InstData::Convert {
                    op: op @ (ConvertOp::Uext | ConvertOp::Sext | ConvertOp::Trunc),
                    ty,
                    arg,
                } => {
                    let from = f.value_type(f.resolve(*arg));
                    let from_mask = mask(from)?;
                    let mut value = constant(f, *arg, depth)? & from_mask;
                    if *op == ConvertOp::Sext {
                        let shift = 64 - from.bytes()? * 8;
                        value = (((value << shift) as i64) >> shift) as u64;
                    }
                    Some(value & mask(*ty)?)
                }
                _ => None,
            }
        }
        let bound = constant(self.b.function(), vals[3], 32);
        let length = constant(self.b.function(), vals[2], 32);
        if bound
            .is_some_and(|bound| bound == u64::MAX || length.is_some_and(|length| length <= bound))
        {
            let mut ordinary = vals[..3].to_vec();
            if id == Intrinsic::Memset {
                ordinary[1] = self.b.ins().trunc(Type::I8, ordinary[1]);
            }
            self.b.ins().intrinsic(id, &ordinary);
            return Ok(vals[0]);
        }
        let sig = Signature::new(&params.iter().map(Ty::ir).collect::<Vec<_>>(), &[Type::Ptr]);
        let symbol = if let Some(g) = declared {
            self.g.use_global(g);
            self.g.p.globals[g].symbol
        } else {
            if !self.g.module.decls.iter().any(|decl| decl.name == name) {
                self.g.module.decls.push(FuncDecl {
                    name: name.to_owned(),
                    attrs: Default::default(),
                    sig: sig.clone(),
                });
            }
            name
        };
        let callee = self.b.import_function(symbol, sig);
        let call = self.b.ins().call(callee, vals);
        Ok(self.b.function().inst_results(call)[0])
    }
}
