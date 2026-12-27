//! Expression lowering: values, conditions, arithmetic and conversions.

use super::*;

impl<'g, 'p, 'f> FnGen<'g, 'p, 'f> {
    /// Branches to `t` if `cond` is true (non-zero), else to `f`, without
    /// materializing `&&`, `||` and `!` as values.
    pub(super) fn branch(&mut self, cond: &Expr<'p>, t: Block, f: Block) -> R<()> {
        self.branch_ending(cond, t, f, None)
    }

    /// [`Self::branch`]. With `ends`, the condition is a single test: the
    /// temporaries started since that mark end just before its branch.
    pub(super) fn branch_ending(
        &mut self,
        cond: &Expr<'p>,
        t: Block,
        f: Block,
        ends: Option<usize>,
    ) -> R<()> {
        self.emit_branch(cond, t, f, ends, None)
    }

    fn emit_branch(
        &mut self,
        cond: &Expr<'p>,
        t: Block,
        f: Block,
        ends: Option<usize>,
        cold: Option<Block>,
    ) -> R<()> {
        let cold = expect_truth(cond, self.g.p.c_layout)
            .map(|expected| if expected { f } else { t })
            .or(cold);
        match &cond.kind {
            ExprKind::LogAnd(a, b) | ExprKind::LogOr(a, b) => {
                let mid = self.new_block();
                let (yes, no) = if matches!(cond.kind, ExprKind::LogAnd(..)) {
                    (mid, f)
                } else {
                    (t, mid)
                };
                self.emit_branch(a, yes, no, None, cold)?;
                self.b.seal_block(mid);
                self.switch_to(mid);
                self.emit_branch(b, t, f, None, cold)
            }
            ExprKind::Unary(UnOp::Not, a) => self.emit_branch(a, f, t, ends, cold),
            _ if (!self.g.debug || self.g.optimized_debug)
                && let Some((op, a, b)) =
                    super::fold::expected_fallthrough(cond, self.g.p.c_layout) =>
            {
                let c = self.compare(op, a, b)?;
                self.finish_branch(c, f, t, ends, cold);
                Ok(())
            }
            _ if let Some(inner) = same_truth(cond, self.g.p.c_layout) => {
                self.emit_branch(inner, t, f, ends, cold)
            }
            _ if let Some((ne, x)) = zero_test(cond) => {
                let (yes, no) = if ne { (t, f) } else { (f, t) };
                self.emit_branch(x, yes, no, ends, cold)
            }
            // A literal condition (`if (sizeof(long) == 8)`): one constant.
            // Both edges stay: code built into the other block would
            // otherwise be an unreached predecessor of the join, passing
            // it values of its own.
            _ if let Some(v) = fold_int(cond, FOLD_DEPTH, self.g.p.c_layout) => {
                let c = self.b.ins().iconst(Type::I8, i64::from(v != 0));
                self.finish_branch(c, t, f, None, None);
                Ok(())
            }
            _ => {
                let c = self.truth(cond)?;
                self.finish_branch(c, t, f, ends, cold);
                Ok(())
            }
        }
    }

    fn finish_branch(
        &mut self,
        cond: Value,
        yes: Block,
        no: Block,
        ends: Option<usize>,
        cold: Option<Block>,
    ) {
        if let Some(mark) = ends {
            let slots = self.temporaries.split_off(mark);
            self.end_slots(&slots);
        }
        let branch = self.b.ins().brif(cond, yes, &[], no, &[]);
        if let Some(block) = cold.filter(|&block| yes != no && (block == yes || block == no)) {
            for dest in self
                .b
                .function_mut()
                .inst_data_mut(branch)
                .branch_dests_mut()
            {
                dest.cold = dest.block == block;
            }
            if self.g.share_inline_regions && self.b.function().attrs.alwaysinline {
                self.g
                    .branch_hints
                    .entry(self.b.function().name.clone())
                    .or_default()
                    .push((branch, block));
            }
        }
        self.terminated = true;
    }

    /// A value that is non-zero exactly when `e` is true. Comparisons give
    /// their `i8` directly; integers are their own truth value.
    pub(super) fn truth(&mut self, e: &Expr<'p>) -> R<Value> {
        if let ExprKind::Binary(op, a, b) = &e.kind
            && op.is_comparison()
        {
            return self.compare(*op, a, b);
        }
        if let Ty::Complex(elem) = e.ty {
            let (r, i) = self.emit_complex(e)?;
            return Ok(self.complex_nonzero(r, i, elem));
        }
        let v = self.val(e)?;
        Ok(match &e.ty {
            Ty::Int(k) if k.size_with_layout(self.g.p.c_layout) <= 8 => v,
            ty => self.nonzero(v, ty),
        })
    }

    /// `v != 0` as an `i8`.
    pub(super) fn nonzero(&mut self, v: Value, ty: &Ty) -> Value {
        if let Ty::Complex(elem) = ty {
            let (r, i) = self.complex_parts(v, elem);
            return self.complex_nonzero(r, i, elem);
        }
        let z = self.zero(ty.ir_with_layout(self.g.p.c_layout));
        if ty.is_float() {
            self.b.ins().fcmp(FloatCC::Ne, v, z)
        } else {
            self.b.ins().icmp(IntCC::Ne, v, z)
        }
    }

    fn complex_nonzero(&mut self, r: Value, i: Value, elem: &Ty) -> Value {
        let r = self.nonzero(r, elem);
        let i = self.nonzero(i, elem);
        self.b.ins().or(r, i)
    }

    // ---- expressions ----

    /// The value of a non-void expression; for aggregates, their address.
    pub(super) fn val(&mut self, e: &Expr<'p>) -> R<Value> {
        if let Ty::Complex(elem) = e.ty {
            // Complex is a C scalar: compute in SSA and materialize only at
            // address-backed boundaries (calls, union casts, etc.).
            let (r, i) = self.emit_complex(e)?;
            return Ok(self.complex_pair(r, i, elem));
        }
        match self.emit(e)? {
            Some(v) => Ok(v),
            None => Err(Error::new(e.loc, "a void expression has no value")),
        }
    }

    pub(super) fn is_aggregate(ty: &Ty) -> bool {
        matches!(
            ty,
            Ty::Struct(_) | Ty::Complex(_) | Ty::Array(..) | Ty::Func(_)
        )
    }

    /// Evaluates `e` for its effects only. Literals, and reads of local
    /// variables that are not volatile, have none.
    pub(super) fn discard(&mut self, e: &Expr<'p>) -> R<()> {
        let mut inner = e;
        while let ExprKind::Cast(a) = &inner.kind
            && convertible(&a.ty, &inner.ty)
        {
            inner = a;
        }
        match &inner.kind {
            ExprKind::Comma(a, b) => {
                self.discard(a)?;
                self.discard(b)
            }
            ExprKind::Local(_) if !self.object_flags(&inner.ty, &inner.sugar).volatile => Ok(()),
            _ if inert(inner, self.g.p.c_layout) => Ok(()),
            _ if e.ty.is_complex() => self.emit_complex(e).map(drop),
            _ => self.emit(e).map(drop),
        }
    }

    /// Evaluates a `_Complex` expression in SSA `(real, imag)` form, avoiding
    /// temporary stack slots for pure complex arithmetic chains.
    pub(super) fn emit_complex(&mut self, e: &Expr<'p>) -> R<(Value, Value)> {
        let Ty::Complex(elem) = e.ty else {
            unreachable!("emit_complex requires a complex expression")
        };
        match &e.kind {
            ExprKind::Builtin(Builtin::Complex, args) => {
                let r = self.val(&args[0])?;
                let i = self.val(&args[1])?;
                Ok((r, i))
            }
            ExprKind::Unary(op, a) => match op {
                UnOp::Neg => {
                    let (r, i) = self.emit_complex(a)?;
                    Ok((self.b.ins().fneg(r), self.b.ins().fneg(i)))
                }
                UnOp::BitNot => {
                    let (r, i) = self.emit_complex(a)?;
                    Ok((r, self.b.ins().fneg(i)))
                }
                _ => Err(Error::new(e.loc, "unsupported complex unary operation")),
            },
            ExprKind::Binary(op, a, b) => {
                let lhs = self.emit_complex_operand(a)?;
                let rhs = self.emit_complex_operand(b)?;
                self.complex_arith_ssa(*op, &a.ty, &b.ty, lhs, rhs, e.loc)
            }
            ExprKind::Cast(inner) => {
                if let Ty::Complex(src) = inner.ty {
                    let (r, i) = self.emit_complex(inner)?;
                    Ok((
                        self.convert(r, src, elem, e.loc)?,
                        self.convert(i, src, elem, e.loc)?,
                    ))
                } else {
                    let v = self.val(inner)?;
                    let r = self.convert(v, &inner.ty, elem, e.loc)?;
                    let i = self.zero(elem.ir_with_layout(self.g.p.c_layout));
                    Ok((r, i))
                }
            }
            ExprKind::Comma(a, b) => {
                self.discard(a)?;
                self.emit_complex(b)
            }
            ExprKind::Cond(..) if let Some((_, arm)) = selected_arm(e, self.g.p.c_layout) => {
                self.emit_complex(arm)
            }
            ExprKind::Cond(c, a, b) => {
                let (t, f, end) = (self.new_block(), self.new_block(), self.new_block());
                self.branch(c, t, f)?;
                self.b.seal_block(t);
                self.b.seal_block(f);
                let ir = elem.ir_with_layout(self.g.p.c_layout);
                let var_r = self.b.declare_var(ir);
                let var_i = self.b.declare_var(ir);
                for (block, arm) in [(t, a), (f, b)] {
                    self.switch_to(block);
                    let (r, i) = self.emit_complex(arm)?;
                    self.b.def_var(var_r, r);
                    self.b.def_var(var_i, i);
                    self.jump_to(end);
                }
                self.b.seal_block(end);
                self.switch_to(end);
                Ok((self.b.use_var(var_r), self.b.use_var(var_i)))
            }
            ExprKind::StmtExpr(stmt_expr) => {
                let StmtExpr {
                    scope,
                    stmts,
                    value,
                } = **stmt_expr;
                let depth = self.exit_actions.len();
                let outer = self.scope;
                self.set_scope(self.scopes.get(scope).copied().flatten());
                for s in stmts.iter() {
                    self.stmt(s)?;
                }
                let pair = match value {
                    Some(v) => {
                        self.ensure_block();
                        self.emit_complex(v)?
                    }
                    None => return Err(Error::new(e.loc, "a void expression has no value")),
                };
                self.set_scope(outer);
                self.leave_scope(depth)?;
                Ok(pair)
            }
            ExprKind::Assign(lhs, rhs) => {
                let place = self.place(lhs)?.unwrap();
                let (r, i) = self.emit_complex(rhs)?;
                self.store_complex_place(&place, r, i, elem);
                Ok((r, i))
            }
            ExprKind::OpAssign { op, lhs, rhs } => {
                let place = self.place(lhs)?.unwrap();
                let (old_r, old_i) = self.load_complex_place(&place, elem);
                let calc = crate::expr::usual_with_layout(&lhs.ty, &rhs.ty, self.g.p.c_layout);
                let Ty::Complex(calc_elem) = calc else {
                    unreachable!()
                };
                let lt = crate::expr::arithmetic_domain(calc, lhs.ty);
                let old_r = self.convert(old_r, elem, calc_elem, e.loc)?;
                let old_i = self.convert(old_i, elem, calc_elem, e.loc)?;
                let rhs_val = self.emit_complex_operand(rhs)?;
                let (new_r, new_i) = self.complex_arith_ssa(
                    *op,
                    &lt,
                    &rhs.ty,
                    (old_r, Some(old_i)),
                    rhs_val,
                    e.loc,
                )?;
                let new_r = self.convert(new_r, calc_elem, elem, e.loc)?;
                let new_i = self.convert(new_i, calc_elem, elem, e.loc)?;
                self.store_complex_place(&place, new_r, new_i, elem);
                Ok((new_r, new_i))
            }
            ExprKind::Local(_)
            | ExprKind::Global(_)
            | ExprKind::Deref(_)
            | ExprKind::Member(_)
            | ExprKind::CompoundLit(..) => {
                let place = self.place(e)?.unwrap();
                Ok(self.load_complex_place(&place, elem))
            }
            _ => {
                let addr = self
                    .emit(e)?
                    .ok_or_else(|| Error::new(e.loc, "a void expression has no value"))?;
                Ok(self.complex_parts(addr, elem))
            }
        }
    }

    fn emit_complex_operand(&mut self, e: &Expr<'p>) -> R<(Value, Option<Value>)> {
        if e.ty.is_complex() {
            let (r, i) = self.emit_complex(e)?;
            Ok((r, Some(i)))
        } else {
            Ok((self.val(e)?, None))
        }
    }

    pub(super) fn emit(&mut self, e: &Expr<'p>) -> R<Option<Value>> {
        // Operations on literals that macros leave outside constant
        // expressions: one constant instead of the operands and the
        // operation.
        if matches!(
            e.kind,
            ExprKind::Unary(..) | ExprKind::Binary(..) | ExprKind::Cast(_)
        ) && let Some(v) = fold_int(e, FOLD_DEPTH, self.g.p.c_layout)
        {
            return Ok(Some(
                self.b
                    .ins()
                    .iconst(e.ty.ir_with_layout(self.g.p.c_layout), v),
            ));
        }
        let v = match &e.kind {
            ExprKind::LabelAddr(n) => {
                let n = self.b.ins().iconst(Type::I64, *n as i64);
                self.b.ins().convert(ConvertOp::IntToPtr, Type::Ptr, n)
            }
            ExprKind::Int(v) => match &e.ty {
                Ty::Ptr(_) => {
                    let bits = crate::eval::wrap_literal(*v, &e.ty, self.g.p.c_layout);
                    let n = self.b.ins().iconst(Type::I64, bits);
                    self.b.ins().convert(ConvertOp::IntToPtr, Type::Ptr, n)
                }
                ty => self
                    .b
                    .ins()
                    .iconst(ty.ir_with_layout(self.g.p.c_layout), *v),
            },
            ExprKind::Float(f) => match e.ty {
                Ty::Float => self.b.ins().f32const(crate::eval::f32_literal(*f)),
                _ => self.b.ins().f64const(*f),
            },
            ExprKind::Member(m)
                if matches!(m.base.ty, Ty::Complex(_))
                    && m.bits.is_none()
                    && !matches!(
                        m.base.kind,
                        ExprKind::Local(_)
                            | ExprKind::Global(_)
                            | ExprKind::Deref(_)
                            | ExprKind::Member(_)
                            | ExprKind::CompoundLit(..)
                    ) =>
            {
                let (r, i) = self.emit_complex(m.base)?;
                if m.offset == 0 { r } else { i }
            }
            ExprKind::Str(_)
            | ExprKind::Global(_)
            | ExprKind::Deref(_)
            | ExprKind::Member(_)
            | ExprKind::CompoundLit(..) => match self.place(e)? {
                Some(place) => self.load_place(&place),
                None => return Ok(None),
            },
            ExprKind::VectorIndex(base, index) => {
                let vector = self.val(base)?;
                let lanes = match base.ty {
                    Ty::Vector(_, shape) => u64::from(shape.lanes()),
                    _ => unreachable!("vector subscript base is a vector"),
                };
                if let Some(lane) = fold_int(index, FOLD_DEPTH, self.g.p.c_layout)
                    && 0 <= lane
                    && (lane as u64) < lanes
                {
                    self.b.ins().vextract(vector, lane as u8)
                } else {
                    let size = self.size(&base.ty) as u32;
                    let align = self.g.types().align(&base.ty) as u32;
                    let slot = self.b.create_stack_slot(size, align);
                    let base = self.start_temporary(slot);
                    self.b.ins().store(vector, base);
                    let offset = self.scaled(index, self.size(&e.ty))?;
                    let address = self.b.ins().ptradd(base, offset);
                    let lane = self
                        .b
                        .ins()
                        .load(e.ty.ir_with_layout(self.g.p.c_layout), address);
                    self.end_temporary(base);
                    lane
                }
            }
            ExprKind::Local(id) => match self.locals[*id] {
                Storage::Var(var) => self.b.use_var(var),
                _ => {
                    let place = self.place(e)?.unwrap();
                    self.load_place(&place)
                }
            },
            // `!(a < b)` is `a >= b` for integers and pointers.
            ExprKind::Unary(UnOp::Not, a)
                if let Some((op, x, y)) = int_comparison(a, self.g.p.c_layout) =>
            {
                let c = self.compare(negated(op), x, y)?;
                self.b.ins().uext(Type::I32, c)
            }
            ExprKind::Unary(op, a) if a.ty.is_complex() => {
                let Ty::Complex(elem) = a.ty else {
                    unreachable!()
                };
                match op {
                    UnOp::Neg | UnOp::BitNot => {
                        let (r, i) = self.emit_complex(e)?;
                        self.complex_pair(r, i, elem)
                    }
                    UnOp::Not => {
                        let (r, i) = self.emit_complex(a)?;
                        let c = self.complex_nonzero(r, i, elem);
                        let one = self.b.ins().iconst(Type::I8, 1);
                        let c = self.b.ins().xor(c, one);
                        self.b.ins().uext(Type::I32, c)
                    }
                }
            }
            ExprKind::Unary(op, a) if a.ty.is_vector() => {
                let v = self.val(a)?;
                let Ty::Vector(elem, _) = a.ty else {
                    unreachable!()
                };
                let op = match op {
                    UnOp::Neg if elem.is_float() => keel_ir::UnaryOp::Fneg,
                    UnOp::Neg => keel_ir::UnaryOp::Ineg,
                    UnOp::BitNot => keel_ir::UnaryOp::Bnot,
                    _ => return Err(Error::new(e.loc, "unsupported vector unary operation")),
                };
                self.b.ins().vector_unary(op, v)
            }
            ExprKind::Unary(op, a) => {
                let v = self.val(a)?;
                match op {
                    UnOp::Neg if a.ty.is_float() => self.b.ins().fneg(v),
                    UnOp::Neg => self.b.ins().ineg(v),
                    UnOp::BitNot => self.b.ins().bnot(v),
                    UnOp::Not => {
                        let z = self.zero(a.ty.ir_with_layout(self.g.p.c_layout));
                        let c = if a.ty.is_float() {
                            self.b.ins().fcmp(FloatCC::Eq, v, z)
                        } else {
                            self.b.ins().icmp(IntCC::Eq, v, z)
                        };
                        self.b.ins().uext(Type::I32, c)
                    }
                }
            }
            ExprKind::Binary(op, a, b) if op.is_comparison() => {
                let c = self.compare(*op, a, b)?;
                if a.ty.is_vector() {
                    c
                } else {
                    self.b.ins().uext(Type::I32, c)
                }
            }
            // `n * sizeof(char)`, `x << 0`, `0 | x` from macros: no
            // operation, and no evaluation skipped but the literal's.
            ExprKind::Binary(op, a, b)
                if small_int(&e.ty, self.g.p.c_layout)
                    && fold_int(b, FOLD_DEPTH, self.g.p.c_layout)
                        .is_some_and(|k| right_identity(*op, k, &e.ty, self.g.p.c_layout)) =>
            {
                self.val(a)?
            }
            ExprKind::Binary(op, a, b)
                if small_int(&e.ty, self.g.p.c_layout)
                    && fold_int(a, FOLD_DEPTH, self.g.p.c_layout)
                        .is_some_and(|k| left_identity(*op, k, &e.ty, self.g.p.c_layout)) =>
            {
                self.val(b)?
            }
            ExprKind::Binary(op, a, b) => {
                if let Ty::Complex(elem) = e.ty {
                    let lhs = self.emit_complex_operand(a)?;
                    let rhs = self.emit_complex_operand(b)?;
                    let (r, i) = self.complex_arith_ssa(*op, &a.ty, &b.ty, lhs, rhs, e.loc)?;
                    self.complex_pair(r, i, elem)
                } else {
                    let x = self.val(a)?;
                    let y = if matches!(op, BinOp::Shl | BinOp::Shr)
                        && !e.ty.is_vector()
                        && b.ty != e.ty
                    {
                        // C promotes the operands independently. Keel IR needs
                        // matching widths, even for an immediate shift count.
                        let ty = e.ty.ir_with_layout(self.g.p.c_layout);
                        if let Some(n) = fold_int(b, FOLD_DEPTH, self.g.p.c_layout)
                            && (0..8 * i64::from(ty.bytes().unwrap())).contains(&n)
                        {
                            self.b.ins().iconst(ty, n)
                        } else {
                            let count = self.val(b)?;
                            self.convert(count, &b.ty, &e.ty, e.loc)?
                        }
                    } else {
                        self.val(b)?
                    };
                    self.arith(*op, &e.ty, x, y, e.loc)?
                }
            }
            ExprKind::PtrAdd(p, n, size) => {
                if fold_int(n, FOLD_DEPTH, self.g.p.c_layout).is_some() {
                    let (base, off) = self.ptr_parts(e)?;
                    self.offset_by(base, off)
                } else {
                    let (base, off) = self.ptr_parts(p)?;
                    let base = self.offset_by(base, off);
                    let offset = self.scaled(n, *size)?;
                    self.b.ins().ptradd(base, offset)
                }
            }
            ExprKind::PtrDiff(a, b, size) => {
                let (x, y) = (self.val(a)?, self.val(b)?);
                let x = self.b.ins().convert(ConvertOp::PtrToInt, Type::I64, x);
                let y = self.b.ins().convert(ConvertOp::PtrToInt, Type::I64, y);
                if self.g.p.target == keel_ir::Target::Thumbv7emNoneEabi {
                    // The magnitude in bytes can exceed INT_MAX even when
                    // the signed distance in elements fits ptrdiff_t.
                    let x = self.b.ins().trunc(Type::I32, x);
                    let y = self.b.ins().trunc(Type::I32, y);
                    let bytes = self.b.ins().isub(x, y);
                    if *size <= 1 {
                        return Ok(Some(bytes));
                    }
                    let negative = self.b.ins().icmp(IntCC::Ult, x, y);
                    let reverse = self.b.ins().ineg(bytes);
                    let magnitude = self.b.ins().select(negative, reverse, bytes);
                    let stride = self.b.ins().iconst(Type::I32, *size as i32 as i64);
                    let elements = self.b.ins().udiv(magnitude, stride);
                    let negated = self.b.ins().ineg(elements);
                    return Ok(Some(self.b.ins().select(negative, negated, elements)));
                }
                let d = self.b.ins().isub(x, y);
                // The difference is an exact multiple of the size.
                let difference = if *size <= 1 {
                    d
                } else if size.is_power_of_two() {
                    let s = self.b.ins().iconst(Type::I64, size.trailing_zeros() as i64);
                    self.b.ins().sshr(d, s)
                } else {
                    let s = self.b.ins().iconst(Type::I64, *size as i64);
                    self.b.ins().sdiv(d, s)
                };
                if self.g.p.profile().is_ilp32() {
                    self.b.ins().trunc(Type::I32, difference)
                } else {
                    difference
                }
            }
            ExprKind::LogAnd(..) | ExprKind::LogOr(..) => {
                let var = self.b.declare_var(Type::I32);
                let (t, f, end) = (self.new_block(), self.new_block(), self.new_block());
                self.branch(e, t, f)?;
                self.b.seal_block(t);
                self.b.seal_block(f);
                for (block, value) in [(t, 1), (f, 0)] {
                    self.switch_to(block);
                    let v = self.b.ins().iconst(Type::I32, value);
                    self.b.def_var(var, v);
                    self.jump_to(end);
                }
                self.b.seal_block(end);
                self.switch_to(end);
                self.b.use_var(var)
            }
            ExprKind::Assign(lhs, rhs) => {
                let place = self.place(lhs)?.unwrap();
                let v = self.val(rhs)?;
                // Normalize bit-fields without rereading volatile storage.
                self.store_place(&place, v)
            }
            ExprKind::OpAssign { op, lhs, rhs } => {
                let place = self.place(lhs)?.unwrap();
                let calc = if lhs.ty.is_complex() || rhs.ty.is_complex() {
                    crate::expr::usual_with_layout(&lhs.ty, &rhs.ty, self.g.p.c_layout)
                } else {
                    rhs.ty
                };
                let lt = crate::expr::arithmetic_domain(calc, lhs.ty);
                if let Ty::Complex(calc_elem) = calc {
                    let old_pair = if let Ty::Complex(lhs_elem) = lhs.ty {
                        let (r, i) = self.load_complex_place(&place, lhs_elem);
                        let r = self.convert(r, lhs_elem, calc_elem, e.loc)?;
                        let i = self.convert(i, lhs_elem, calc_elem, e.loc)?;
                        (r, Some(i))
                    } else {
                        let old = self.load_place(&place);
                        let old = self.convert(old, &lhs.ty, &lt, e.loc)?;
                        (old, None)
                    };
                    let rhs_pair = self.emit_complex_operand(rhs)?;
                    let (new_r, new_i) =
                        self.complex_arith_ssa(*op, &lt, &rhs.ty, old_pair, rhs_pair, e.loc)?;
                    if let Ty::Complex(lhs_elem) = lhs.ty {
                        let new_r = self.convert(new_r, calc_elem, lhs_elem, e.loc)?;
                        let new_i = self.convert(new_i, calc_elem, lhs_elem, e.loc)?;
                        self.store_complex_place(&place, new_r, new_i, lhs_elem);
                        self.complex_pair(new_r, new_i, lhs_elem)
                    } else {
                        let new = if lhs.ty == Ty::Int(IntKind::Bool) {
                            self.complex_nonzero(new_r, new_i, calc_elem)
                        } else {
                            self.convert(new_r, calc_elem, &lhs.ty, e.loc)?
                        };
                        self.store_place(&place, new)
                    }
                } else {
                    let old = self.load_place(&place);
                    let old = self.convert(old, &lhs.ty, &lt, e.loc)?;
                    let r = self.val(rhs)?;
                    let new = self.arith(*op, &calc, old, r, e.loc)?;
                    let new = self.convert(new, &calc, &lhs.ty, e.loc)?;
                    self.store_place(&place, new)
                }
            }
            ExprKind::PtrOpAssign { lhs, rhs, size } => {
                let place = self.place(lhs)?.unwrap();
                let old = self.load_place(&place);
                let offset = self.scaled(rhs, *size)?;
                let new = self.b.ins().ptradd(old, offset);
                self.store_place(&place, new)
            }
            ExprKind::IncDec { lhs, inc, prefix } => {
                let place = self.place(lhs)?.unwrap();
                let old = self.load_place(&place);
                let new = match &lhs.ty {
                    Ty::Ptr(_) => {
                        let elem = lhs.ty.pointee().unwrap();
                        let size = if elem.runtime_sized() {
                            self.runtime_size(elem)?
                        } else {
                            let size = self.size(elem);
                            self.b.ins().iconst(Type::I64, size as i64)
                        };
                        let d = if *inc { size } else { self.b.ins().ineg(size) };
                        self.b.ins().ptradd(old, d)
                    }
                    Ty::Float | Ty::Double | Ty::LongDouble => {
                        let one = if lhs.ty == Ty::Float {
                            self.b.ins().f32const(1.0)
                        } else {
                            self.b.ins().f64const(1.0)
                        };
                        if *inc {
                            self.b.ins().fadd(old, one)
                        } else {
                            self.b.ins().fsub(old, one)
                        }
                    }
                    Ty::Int(IntKind::Bool) => {
                        if *inc {
                            self.b.ins().iconst(Type::I8, 1)
                        } else {
                            let one = self.b.ins().iconst(Type::I8, 1);
                            self.b.ins().xor(old, one)
                        }
                    }
                    ty => {
                        let one = self.b.ins().iconst(ty.ir_with_layout(self.g.p.c_layout), 1);
                        if *inc {
                            self.b.ins().iadd(old, one)
                        } else {
                            self.b.ins().isub(old, one)
                        }
                    }
                };
                let stored = self.store_place(&place, new);
                if *prefix { stored } else { old }
            }
            // `sizeof(x) == sizeof(float) ? f(x) : g(x)`, as <math.h>
            // macros dispatch on the type: only the selected arm. The other
            // is never evaluated, and has no statement a jump could reach.
            ExprKind::Cond(..) if let Some((_, arm)) = selected_arm(e, self.g.p.c_layout) => {
                if e.ty == Ty::Void {
                    self.emit(arm)?;
                    return Ok(None);
                }
                self.val(arm)?
            }
            ExprKind::Cond(c, a, b) => {
                let (t, f, end) = (self.new_block(), self.new_block(), self.new_block());
                self.branch(c, t, f)?;
                self.b.seal_block(t);
                self.b.seal_block(f);
                let var = (e.ty != Ty::Void).then(|| {
                    let ir = if Self::is_aggregate(&e.ty) {
                        Type::Ptr
                    } else {
                        e.ty.ir_with_layout(self.g.p.c_layout)
                    };
                    self.b.declare_var(ir)
                });
                for (block, arm) in [(t, a), (f, b)] {
                    self.switch_to(block);
                    if let Some(var) = var {
                        let v = self.val(arm)?;
                        self.b.def_var(var, v);
                    } else {
                        self.emit(arm)?;
                    }
                    self.jump_to(end);
                }
                self.b.seal_block(end);
                self.switch_to(end);
                return Ok(var.map(|var| self.b.use_var(var)));
            }
            ExprKind::Comma(a, b) => {
                self.discard(a)?;
                return self.emit(b);
            }
            ExprKind::StmtExpr(stmt_expr) => {
                let StmtExpr {
                    scope,
                    stmts,
                    value,
                } = **stmt_expr;
                let depth = self.exit_actions.len();
                let outer = self.scope;
                self.set_scope(self.scopes.get(scope).copied().flatten());
                for s in stmts.iter() {
                    self.stmt(s)?;
                }
                let v = match value {
                    Some(v) => {
                        self.ensure_block();
                        let value = self.emit(v)?;
                        // Aggregate values are represented by addresses. Freeze
                        // the bytes before callbacks change them or VLA restores
                        // release their storage.
                        if self.exit_actions.len() > depth
                            && Self::is_aggregate(&v.ty)
                            && let Some(value) = value
                        {
                            let layout =
                                self.aggregate_place(value, &v.ty, MemoryFlags::default(), v.loc)?;
                            let Place::Aggregate { size, align, .. } = layout else {
                                unreachable!()
                            };
                            let slot = self.b.create_stack_slot(size.max(1), align.min(16));
                            let copy = self.full_temporary(slot);
                            self.copy(copy, value, &v.ty);
                            Some(copy)
                        } else {
                            value
                        }
                    }
                    None => None,
                };
                self.set_scope(outer);
                self.leave_scope(depth)?;
                return Ok(v);
            }
            ExprKind::Call(f, args) => return self.call(f, args, e),
            ExprKind::UnionCast(inner, bits) => {
                let size = u32::try_from(self.size(&e.ty)).map_err(|_| {
                    Error::new(e.loc, "union cast exceeds the IR stack-slot size limit")
                })?;
                let align = self.g.types().align(&e.ty) as u32;
                let slot = self.b.create_stack_slot(size.max(1), align.min(16));
                let addr = self.full_temporary(slot);
                self.zero_bytes_with_flags(addr, u64::from(size), MemoryFlags::default());
                let value = self.val(inner)?;
                let place = if let Some(field) = bits {
                    Place::Bits {
                        flags: MemoryFlags::default(),
                        addr,
                        unit: inner.ty.ir_with_layout(self.g.p.c_layout),
                        field: *field,
                        signed: inner.ty.is_signed(),
                    }
                } else if Self::is_aggregate(&inner.ty) {
                    self.aggregate_place(addr, &inner.ty, MemoryFlags::default(), inner.loc)?
                } else {
                    Place::Mem(
                        addr,
                        inner.ty.ir_with_layout(self.g.p.c_layout),
                        MemoryFlags::default(),
                    )
                };
                self.store_place(&place, value);
                addr
            }
            ExprKind::Cast(inner) => {
                if e.ty == Ty::Void {
                    self.discard(inner)?;
                    return Ok(None);
                }
                // Null pointers and other integer constants made pointers:
                // normalize to the compilation model before the i64 IR conversion.
                if e.ty.is_ptr()
                    && let Some(n) = fold_int(inner, FOLD_DEPTH, self.g.p.c_layout)
                {
                    let bits = crate::eval::wrap_literal(n, &e.ty, self.g.p.c_layout);
                    let n = self.b.ins().iconst(Type::I64, bits);
                    let p = self.b.ins().convert(ConvertOp::IntToPtr, Type::Ptr, n);
                    return Ok(Some(p));
                }
                // `x > 0` with a floating `x`: the converted constant,
                // rounded once to nearest as the conversion rounds.
                if e.ty.is_real_float()
                    && let Some(n) = fold_int(inner, FOLD_DEPTH, self.g.p.c_layout)
                {
                    let signed = inner.ty.is_signed();
                    return Ok(Some(match (&e.ty, signed) {
                        (Ty::Float, true) => self.b.ins().f32const(n as f32),
                        (Ty::Float, false) => self.b.ins().f32const(n as u64 as f32),
                        (_, true) => self.b.ins().f64const(n as f64),
                        (_, false) => self.b.ins().f64const(n as u64 as f64),
                    }));
                }
                if let Ty::Complex(elem) = e.ty {
                    let (r, i) = self.emit_complex(e)?;
                    return Ok(Some(self.complex_pair(r, i, elem)));
                }
                if let Ty::Complex(src) = inner.ty {
                    let (r, i) = self.emit_complex(inner)?;
                    let v = if e.ty == Ty::Int(IntKind::Bool) {
                        self.complex_nonzero(r, i, src)
                    } else {
                        self.convert(r, src, &e.ty, e.loc)?
                    };
                    return Ok(Some(v));
                }
                let v = self.emit(inner)?;
                let v = v.ok_or_else(|| Error::new(e.loc, "a void expression has no value"))?;
                self.convert(v, &inner.ty, &e.ty, e.loc)?
            }
            ExprKind::Addr(inner) => self.addr(inner)?,
            ExprKind::VaStart(ap) => {
                let addr = self.val(ap)?;
                self.b.ins().intrinsic(Intrinsic::VaStart, &[addr]);
                return Ok(None);
            }
            ExprKind::VaArg(ap) => {
                if e.ty.is_pair_or_struct() {
                    return Err(Error::new(e.loc, "va_arg of an aggregate is not supported"));
                }
                let addr = self.val(ap)?;
                match &e.ty {
                    Ty::Int(k) if k.size_with_layout(self.g.p.c_layout) < 4 => {
                        let v = self.b.ins().va_arg(Type::I32, addr);
                        self.b
                            .ins()
                            .trunc(e.ty.ir_with_layout(self.g.p.c_layout), v)
                    }
                    Ty::Int(k)
                        if k.size_with_layout(self.g.p.c_layout) == 16
                            && !self.g.p.profile().supports_varargs_int128() =>
                    {
                        return Err(Error::new(e.loc, "`va_arg` of `__int128`"));
                    }
                    Ty::Float => {
                        let v = self.b.ins().va_arg(Type::F64, addr);
                        self.b.ins().convert(ConvertOp::Fptrunc, Type::F32, v)
                    }
                    ty => self
                        .b
                        .ins()
                        .va_arg(ty.ir_with_layout(self.g.p.c_layout), addr),
                }
            }
            ExprKind::Builtin(op, args) => return self.builtin(*op, args, e),
        };
        Ok(Some(v))
    }

    /// `n * size` as an `i64`, for pointer arithmetic.
    pub(super) fn scaled(&mut self, n: &Expr<'p>, size: u64) -> R<Value> {
        if let Some(k) = fold_int(n, FOLD_DEPTH, self.g.p.c_layout) {
            return Ok(self.b.ins().iconst(Type::I64, k.wrapping_mul(size as i64)));
        }
        let v = self.val(n)?;
        let from = self.b.function().value_type(v);
        let v = self.int_cast(v, from, Type::I64, n.ty.is_signed());
        if size == 1 {
            return Ok(v);
        }
        let s = self.b.ins().iconst(Type::I64, size as i64);
        Ok(self.b.ins().imul(v, s))
    }

    fn compare(&mut self, op: BinOp, a: &Expr<'p>, b: &Expr<'p>) -> R<Value> {
        // `(x < y) != 0` (as `__builtin_expect` and `!!` spell it) is
        // `x < y`, and `(x < y) == 0` is `x >= y`.
        if let Some(ne) = zero_test_op(op, a, b)
            && let Some((inner, x, y)) = int_comparison(a, self.g.p.c_layout)
        {
            return self.compare(if ne { inner } else { negated(inner) }, x, y);
        }
        if a.ty.is_complex() {
            let (xr, xi) = self.emit_complex(a)?;
            let (yr, yi) = self.emit_complex(b)?;
            let cc = if op == BinOp::Eq {
                FloatCC::Eq
            } else {
                FloatCC::Ne
            };
            let r = self.b.ins().fcmp(cc, xr, yr);
            let i = self.b.ins().fcmp(cc, xi, yi);
            return Ok(if op == BinOp::Eq {
                self.b.ins().and(r, i)
            } else {
                self.b.ins().or(r, i)
            });
        }
        let (x, y) = (self.val(a)?, self.val(b)?);
        let ty = &a.ty;
        let elem = match ty {
            Ty::Vector(elem, _) => *elem,
            _ => ty,
        };
        if elem.is_float() {
            let cc = match op {
                BinOp::Eq => FloatCC::Eq,
                BinOp::Ne => FloatCC::Ne,
                BinOp::Lt => FloatCC::Lt,
                BinOp::Le => FloatCC::Le,
                BinOp::Gt => FloatCC::Gt,
                _ => FloatCC::Ge,
            };
            return Ok(if ty.is_vector() {
                self.b.ins().vfcmp(cc, x, y)
            } else {
                self.b.ins().fcmp(cc, x, y)
            });
        }
        let signed = elem.is_signed();
        let cc = match op {
            BinOp::Eq => IntCC::Eq,
            BinOp::Ne => IntCC::Ne,
            BinOp::Lt if signed => IntCC::Slt,
            BinOp::Le if signed => IntCC::Sle,
            BinOp::Gt if signed => IntCC::Sgt,
            BinOp::Ge if signed => IntCC::Sge,
            BinOp::Lt => IntCC::Ult,
            BinOp::Le => IntCC::Ule,
            BinOp::Gt => IntCC::Ugt,
            _ => IntCC::Uge,
        };
        Ok(if ty.is_vector() {
            self.b.ins().vicmp(cc, x, y)
        } else {
            self.b.ins().icmp(cc, x, y)
        })
    }

    pub(super) fn arith(&mut self, op: BinOp, ty: &Ty, x: Value, y: Value, loc: Loc) -> R<Value> {
        use BinaryOp as B;
        let elem = match ty {
            Ty::Vector(elem, _) => *elem,
            _ => ty,
        };
        let vector = ty.is_vector();
        let float = elem.is_float();
        let signed = elem.is_signed();
        let op = match op {
            BinOp::Add if float => B::Fadd,
            BinOp::Sub if float => B::Fsub,
            BinOp::Mul if float => B::Fmul,
            BinOp::Div if float => B::Fdiv,
            _ if float && !vector => return Err(Error::new(loc, "invalid float operation")),
            BinOp::Add => B::Iadd,
            BinOp::Sub => B::Isub,
            BinOp::Mul => B::Imul,
            BinOp::Div if signed => B::Sdiv,
            BinOp::Div => B::Udiv,
            BinOp::Rem if signed => B::Srem,
            BinOp::Rem => B::Urem,
            BinOp::Shl => B::Shl,
            BinOp::Shr if signed => B::Sshr,
            BinOp::Shr => B::Ushr,
            BinOp::And => B::And,
            BinOp::Or => B::Or,
            BinOp::Xor => B::Xor,
            _ if vector => return Err(Error::new(loc, "unsupported vector arithmetic")),
            _ => unreachable!("comparison in arith"),
        };
        let ins = self.b.ins();
        Ok(if vector {
            let op = keel_ir::VectorBinaryOp::from_scalar(op)
                .ok_or_else(|| Error::new(loc, "unsupported vector arithmetic"))?;
            ins.vector_binary(op, x, y)
        } else {
            ins.binary(op, x, y)
        })
    }

    /// Address-backed pairs share aggregate ABI machinery, but retain a
    /// distinct C type.
    pub(super) fn complex_pair(&mut self, r: Value, i: Value, elem: &Ty) -> Value {
        let size = self.size(elem) as u32;
        let slot = self.b.create_stack_slot(2 * size, size);
        let addr = self.full_temporary(slot);
        self.store_complex_parts(addr, r, i, elem, MemoryFlags::default());
        addr
    }

    fn complex_parts(&mut self, addr: Value, elem: &Ty) -> (Value, Value) {
        self.load_complex_parts(addr, elem, MemoryFlags::default())
    }

    fn load_complex_parts(&mut self, addr: Value, elem: &Ty, flags: MemoryFlags) -> (Value, Value) {
        let ir = elem.ir_with_layout(self.g.p.c_layout);
        let r = self.b.ins().load_with_flags(ir, addr, flags);
        let imag = self.offset(addr, self.size(elem));
        let i = self.b.ins().load_with_flags(ir, imag, flags);
        (r, i)
    }

    pub(super) fn store_complex_parts(
        &mut self,
        addr: Value,
        r: Value,
        i: Value,
        elem: &Ty,
        flags: MemoryFlags,
    ) {
        self.b.ins().store_with_flags(r, addr, flags);
        let imag = self.offset(addr, self.size(elem));
        self.b.ins().store_with_flags(i, imag, flags);
    }

    fn load_complex_place(&mut self, place: &Place, elem: &Ty) -> (Value, Value) {
        match *place {
            Place::Aggregate { addr, flags, .. } => self.load_complex_parts(addr, elem, flags),
            _ => unreachable!("complex place is always an aggregate"),
        }
    }

    fn store_complex_place(&mut self, place: &Place, r: Value, i: Value, elem: &Ty) {
        match *place {
            Place::Aggregate { addr, flags, .. } => {
                self.store_complex_parts(addr, r, i, elem, flags);
            }
            _ => unreachable!("complex place is always an aggregate"),
        }
    }

    fn complex_arith_ssa(
        &mut self,
        op: BinOp,
        lt: &Ty,
        rt: &Ty,
        lhs: (Value, Option<Value>),
        rhs: (Value, Option<Value>),
        loc: Loc,
    ) -> R<(Value, Value)> {
        let ty = crate::expr::usual_with_layout(lt, rt, self.g.p.c_layout);
        let Ty::Complex(elem) = ty else {
            unreachable!()
        };
        let (xr, xi) = lhs;
        let (yr, yi) = rhs;
        if matches!(op, BinOp::Mul | BinOp::Div) {
            // Real multiplication and division by a real use scalar operations,
            // avoiding spurious 0*infinity and preserving component zero signs.
            let (a, b) = match (xi, yi) {
                (Some(i), None) => (i, yr),
                (None, Some(i)) if op == BinOp::Mul => (xr, i),
                _ => {
                    let zero = self.zero(elem.ir_with_layout(self.g.p.c_layout));
                    return self.complex_runtime(
                        op,
                        elem,
                        [xr, xi.unwrap_or(zero), yr, yi.unwrap_or(zero)],
                        loc,
                    );
                }
            };
            let r = self.arith(op, elem, xr, yr, loc)?;
            let i = self.arith(op, elem, a, b, loc)?;
            return Ok((r, i));
        }
        let r = self.arith(op, elem, xr, yr, loc)?;
        let i = match (xi, yi) {
            (Some(x), Some(y)) => self.arith(op, elem, x, y, loc)?,
            (Some(x), None) => x,
            (None, Some(y)) if op == BinOp::Sub => self.b.ins().fneg(y),
            (None, Some(y)) => y,
            _ => unreachable!(),
        };
        Ok((r, i))
    }

    /// compiler-rt/libgcc ABI: four real arguments and a complex result. The
    /// existing Sret layout lowers to the platform FP return registers, not a
    /// foreign struct ABI. Linking requires the target compiler builtins runtime
    /// (Darwin also uses libSystem; see the complex implementation contract).
    fn complex_runtime(
        &mut self,
        op: BinOp,
        elem: &Ty,
        args: [Value; 4],
        loc: Loc,
    ) -> R<(Value, Value)> {
        let name = match (op, elem) {
            (BinOp::Mul, Ty::Float) => "__mulsc3",
            (BinOp::Mul, _) => "__muldc3",
            (BinOp::Div, Ty::Float) => "__divsc3",
            (BinOp::Div, _) => "__divdc3",
            _ => unreachable!(),
        };
        let ty = Ty::Complex(elem);
        // These reserved runtime names must never acquire an incompatible
        // source-selected ABI or weak/internal binding.
        for global in self.g.p.globals {
            if global.name == name || global.symbol == name {
                return Err(Error::new(
                    loc,
                    "complex runtime symbol is reserved for the compiler builtins ABI",
                ));
            }
        }
        let mut sig = Signature::new(&[], &[]);
        sig.params.push(AbiParam {
            ty: Type::Ptr,
            ext: ArgExt::None,
            purpose: Purpose::Sret(
                self.g
                    .aggregate_layout(&ty)
                    .map_err(|m| Error::new(loc, m))?,
            ),
        });
        sig.params
            .extend((0..4).map(|_| AbiParam::new(elem.ir_with_layout(self.g.p.c_layout))));
        if !self.g.module.decls.iter().any(|d| d.name == name) {
            self.g.module.decls.push(FuncDecl {
                name: name.to_owned(),
                attrs: Default::default(),
                sig: sig.clone(),
            });
        }
        let slot = self.temporary_slot(&ty, loc)?;
        let result = self.start_temporary(slot);
        let callee = self.b.import_function(name, sig);
        self.b
            .ins()
            .call(callee, &[result, args[0], args[1], args[2], args[3]]);
        let pair = self.complex_parts(result, elem);
        self.end_temporary(result);
        Ok(pair)
    }

    fn int_cast(&mut self, v: Value, from: Type, to: Type, signed: bool) -> Value {
        use std::cmp::Ordering;
        match from.bytes().unwrap().cmp(&to.bytes().unwrap()) {
            Ordering::Less if signed => self.b.ins().sext(to, v),
            Ordering::Less => self.b.ins().uext(to, v),
            Ordering::Greater => self.b.ins().trunc(to, v),
            Ordering::Equal => v,
        }
    }

    /// Converts `v` from C type `from` to `to`.
    pub(super) fn convert(&mut self, v: Value, from: &Ty, to: &Ty, loc: Loc) -> R<Value> {
        if from == to || (from.is_ptr() && to.is_ptr()) || to.is_struct() {
            return Ok(v);
        }
        if let Some(name) = from.unusable().or(to.unusable()) {
            return Err(Error::new(loc, format!("`{name}` is not supported")));
        }
        if *to == Ty::Int(IntKind::Bool) {
            let c = self.nonzero(v, from);
            return Ok(c);
        }
        if let Ty::Complex(elem) = to {
            let (r, i) = if let Ty::Complex(src) = from {
                let (r, i) = self.complex_parts(v, src);
                (
                    self.convert(r, src, elem, loc)?,
                    self.convert(i, src, elem, loc)?,
                )
            } else {
                let r = self.convert(v, from, elem, loc)?;
                (r, self.zero(elem.ir_with_layout(self.g.p.c_layout)))
            };
            return Ok(self.complex_pair(r, i, elem));
        }
        if let Ty::Complex(elem) = from {
            let (r, _) = self.complex_parts(v, elem);
            return self.convert(r, elem, to, loc);
        }
        let ins = self.b.ins();
        let (fi, ti) = (
            from.ir_with_layout(self.g.p.c_layout),
            to.ir_with_layout(self.g.p.c_layout),
        );
        if from.is_vector() || to.is_vector() {
            return Ok(if fi == ti {
                v
            } else {
                ins.convert(ConvertOp::Bitcast, ti, v)
            });
        }
        Ok(match (from, to) {
            (Ty::Int(_), Ty::Int(_)) => self.int_cast(v, fi, ti, from.is_signed()),
            (Ty::Int(k), _) if to.is_float() => {
                if k.size_with_layout(self.g.p.c_layout) == 16 {
                    return Err(Error::new(loc, "`__int128` to float is not supported"));
                }
                let op = if k.signed() {
                    ConvertOp::Sitofp
                } else {
                    ConvertOp::Uitofp
                };
                ins.convert(op, ti, v)
            }
            (_, Ty::Int(k)) if from.is_float() => {
                if k.size_with_layout(self.g.p.c_layout) == 16 {
                    return Err(Error::new(loc, "float to `__int128` is not supported"));
                }
                let op = if k.signed() {
                    ConvertOp::Fptosi
                } else {
                    ConvertOp::Fptoui
                };
                let wide = if k.size_with_layout(self.g.p.c_layout) == 8 {
                    Type::I64
                } else {
                    Type::I32
                };
                let r = ins.convert(op, wide, v);
                self.int_cast(r, wide, ti, false)
            }
            (Ty::Double | Ty::LongDouble, Ty::Double | Ty::LongDouble) => v,
            (Ty::Float, Ty::Double | Ty::LongDouble) => ins.convert(ConvertOp::Fpext, ti, v),
            (Ty::Double | Ty::LongDouble, Ty::Float) => ins.convert(ConvertOp::Fptrunc, ti, v),
            (Ty::Ptr(_), Ty::Int(_)) => {
                let n = ins.convert(ConvertOp::PtrToInt, Type::I64, v);
                self.int_cast(n, Type::I64, ti, false)
            }
            (Ty::Int(k), Ty::Ptr(_)) => {
                let n = self.int_cast(v, fi, Type::I64, k.signed());
                let n = if self.g.p.profile().is_ilp32() {
                    let low = self.b.ins().trunc(Type::I32, n);
                    self.b.ins().uext(Type::I64, low)
                } else {
                    n
                };
                self.b.ins().convert(ConvertOp::IntToPtr, Type::Ptr, n)
            }
            _ => return Err(Error::new(loc, "unsupported conversion")),
        })
    }

    // ---- places ----
}
