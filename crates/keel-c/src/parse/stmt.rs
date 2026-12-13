//! Statements, blocks, labels, and control-flow conditions.

use super::*;

impl<'a> Parser<'a> {
    // ---- statements ----

    /// The items of a `{}` block, after the `{`, in a new scope.
    /// The statements of a block, through the `}`.
    pub(crate) fn block_items(&mut self, has_result: bool) -> R<&'a [Stmt<'a>]> {
        while self.eat("__label__") {
            loop {
                let loc = self.loc();
                let name = self.ident()?;
                if self.scopes.last().unwrap().local_labels.contains_key(name) {
                    return Err(Error::new(loc, "duplicate local label declaration"));
                }
                let unique = self.unique_name(".local_label");
                self.scopes
                    .last_mut()
                    .unwrap()
                    .local_labels
                    .insert(name, unique);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(";")?;
        }
        let site = if has_result {
            StatementSite::StatementExpr
        } else {
            StatementSite::Block
        };
        let mut out = self.stmt_buf();
        while !self.eat("}") {
            if self.is_declaration_start() {
                self.declaration(false, &mut out)?;
            } else {
                out.push(self.statement_item(site)?);
            }
            self.release_tokens();
        }
        Ok(self.finish_stmts(out))
    }

    pub(crate) fn resolve_label(&self, name: &'a str) -> &'a str {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.local_labels.get(name).copied())
            .unwrap_or(name)
    }

    fn is_declaration_start(&self) -> bool {
        if self.is("_Static_assert") {
            return true;
        }
        if self.is_fallthrough_attribute() {
            return false;
        }
        // `T:` is a label, even if `T` is a typedef name.
        self.is_typename() && !matches!(self.peek_at(1), Tok::Punct(":"))
    }

    fn is_fallthrough_attribute(&self) -> bool {
        matches!(self.peek(), Tok::Ident("__attribute__" | "__attribute"))
            && matches!(self.peek_at(1), Tok::Punct("("))
            && matches!(self.peek_at(2), Tok::Punct("("))
            && matches!(self.peek_at(3), Tok::Ident(name) if name.trim_matches('_') == "fallthrough")
    }

    /// The body of a selection or iteration statement, which is a block
    /// (C11 6.8.4p3, 6.8.5p5).
    fn statement(&mut self) -> R<Stmt<'a>> {
        self.push_scope();
        let body = self.nested(BRACKET, |p| p.statement_item(StatementSite::Controlled))?;
        self.pop_scope();
        Ok(body)
    }

    /// Defer discarded-value checks for direct items of a statement
    /// expression until the caller separates its result.
    fn statement_item(&mut self, site: StatementSite) -> R<Stmt<'a>> {
        let loc = self.loc();
        if self.is_fallthrough_attribute() {
            if self.fs.as_ref().is_none_or(|f| f.switches.is_empty()) {
                return Err(Error::new(loc, "fallthrough statement outside a switch"));
            }
            self.advance();
            self.expect("(")?;
            self.expect("(")?;
            self.advance();
            if self.is("(") {
                return Err(Error::new(
                    loc,
                    "fallthrough requires an attribute without arguments",
                ));
            }
            if self.eat(",") && !self.is(")") {
                return Err(Error::new(
                    loc,
                    "fallthrough must be the only statement attribute",
                ));
            }
            self.expect(")")?;
            self.expect(")")?;
            if !self.eat(";") {
                return Err(Error::new(
                    loc,
                    "fallthrough must annotate a null statement",
                ));
            }
            return Ok(Stmt::Fallthrough);
        }
        if let Tok::Ident(word) = self.peek() {
            match word {
                "if" => {
                    // An `else if` chain is as deep as it is long: loop over it.
                    let mut outer = Vec::new();
                    let (mut cond, mut then, mut els);
                    let depth = self.scopes.len();
                    loop {
                        // Each `if` is a block inside the one before it, which
                        // matters only if that one declared something.
                        if self.scopes.len() == depth || !self.scopes.last().unwrap().is_empty() {
                            self.push_scope();
                        }
                        self.advance();
                        self.expect("(")?;
                        cond = self.condition()?;
                        self.expect(")")?;
                        let empty_then = self.language.warn_empty_body && self.is(";");
                        let then_loc = self.loc();
                        let body = self.statement()?;
                        then = self.stmt_node(body);
                        els = None;
                        if !self.eat("else") {
                            if empty_then {
                                self.warnings
                                    .push(Error::new(then_loc, "empty if body [-Wempty-body]"));
                            }
                            break;
                        }
                        if self.is("if") {
                            outer.push((cond, then));
                            continue;
                        }
                        if self.language.warn_empty_body && self.is(";") {
                            self.warnings
                                .push(Error::new(self.loc(), "empty else body [-Wempty-body]"));
                        }
                        let body = self.statement()?;
                        els = Some(self.stmt_node(body));
                        break;
                    }
                    while self.scopes.len() > depth {
                        self.pop_scope();
                    }
                    let mut stmt = Stmt::If(self.node(cond), then, els);
                    for (cond, then) in outer.into_iter().rev() {
                        stmt = Stmt::If(self.node(cond), then, Some(self.stmt_node(stmt)));
                    }
                    return Ok(stmt);
                }
                "while" => {
                    self.push_scope();
                    self.advance();
                    self.expect("(")?;
                    let cond = self.condition()?;
                    self.expect(")")?;
                    let body = self.loop_body()?;
                    self.pop_scope();
                    return Ok(Stmt::While(self.node(cond), self.stmt_node(body)));
                }
                "do" => {
                    self.push_scope();
                    self.advance();
                    let body = self.loop_body()?;
                    self.expect("while")?;
                    self.expect("(")?;
                    let cond = self.condition()?;
                    self.expect(")")?;
                    self.expect(";")?;
                    self.pop_scope();
                    return Ok(Stmt::DoWhile(self.stmt_node(body), self.node(cond)));
                }
                "for" => {
                    self.advance();
                    self.expect("(")?;
                    let scope = self.push_block(false);
                    let init = if self.eat(";") {
                        None
                    } else if self.is_declaration_start() {
                        {
                            let mut decls = self.stmt_buf();
                            self.declaration(false, &mut decls)?;
                            let decls = self.finish_stmts(decls);
                            Some(self.stmt_node(Stmt::Block(decls)))
                        }
                    } else {
                        let e = self.expr()?;
                        self.expect(";")?;
                        let e = self.discarded(e);
                        Some(self.stmt_node(Stmt::Expr(self.node(e))))
                    };
                    let cond = if self.is(";") {
                        None
                    } else {
                        {
                            let c = self.condition()?;
                            Some(self.node(c))
                        }
                    };
                    self.expect(";")?;
                    let step = if self.is(")") {
                        None
                    } else {
                        {
                            let e = self.expr()?;
                            let e = self.discarded(e);
                            Some(self.node(e))
                        }
                    };
                    self.expect(")")?;
                    let body = self.loop_body()?;
                    self.pop_block();
                    let for_ = Stmt::For {
                        init,
                        cond,
                        step,
                        body: self.stmt_node(body),
                    };
                    return Ok(Stmt::Scoped(scope, self.slice(&[for_])));
                }
                "switch" => {
                    self.push_scope();
                    self.advance();
                    self.expect("(")?;
                    let cond = self.expr()?;
                    let cond = self.rvalue(cond);
                    if !cond.ty.is_integer() {
                        return Err(Error::new(loc, "switch needs an integer"));
                    }
                    let cond = self.promote(cond);
                    if self.size_of(&cond.ty) > 8 {
                        return Err(Error::new(
                            loc,
                            "switch on a 128-bit integer is not supported",
                        ));
                    }
                    self.expect(")")?;
                    let fs = self.fs.as_mut().unwrap();
                    fs.switches.push(SwitchCtx {
                        region: fs.labels.current,
                        ty: cond.ty,
                        cases: Vec::new(),
                        case_ranges: Default::default(),
                        default: None,
                        labels: 0,
                    });
                    let body = self.statement()?;
                    self.pop_scope();
                    let sw = self.fs.as_mut().unwrap().switches.pop().unwrap();
                    return Ok(Stmt::Switch(self.switch_node(SwitchStmt {
                        cond: self.node(cond),
                        body: self.stmt_node(body),
                        cases: self.slice(&sw.cases),
                        default: sw.default,
                        labels: sw.labels,
                    })));
                }
                "case" | "default" => return self.labeled_statements(site),
                "break" | "continue" => {
                    self.advance();
                    self.expect(";")?;
                    let state = self.fs.as_ref().unwrap();
                    return if word == "break" && state.loops + state.switches.len() > 0 {
                        Ok(Stmt::Break(loc))
                    } else if word == "continue" && state.loops > 0 {
                        Ok(Stmt::Continue(loc))
                    } else {
                        let places = if word == "break" {
                            "loop or switch"
                        } else {
                            "loop"
                        };
                        Err(Error::new(loc, format!("`{word}` outside a {places}")))
                    };
                }
                "return" => {
                    self.advance();
                    let ret = self.fs.as_ref().unwrap().ret;
                    if self.eat(";") {
                        if ret != Ty::Void {
                            self.bad_return(
                                loc,
                                "non-void function must return a value [-Wreturn-type]",
                            )?;
                        }
                        return Ok(Stmt::Return(None, loc));
                    }
                    let e = self.expr()?;
                    self.expect(";")?;
                    if ret == Ty::Void {
                        if e.ty != Ty::Void {
                            self.bad_return(
                                loc,
                                "void function cannot return a value [-Wreturn-type]",
                            )?;
                        }
                        // `return f();` in a void function, f returning void.
                        return Ok(Stmt::Block(
                            self.slice(&[Stmt::Expr(self.node(e)), Stmt::Return(None, loc)]),
                        ));
                    }
                    self.check_enum_conversion(e, self.fs.as_ref().unwrap().ret_enum);
                    let e = self.convert_for_assign(e, &ret)?;
                    return Ok(Stmt::Return(Some(self.node(e)), loc));
                }
                "goto" => {
                    self.advance();
                    if self.eat("*") {
                        let e = self.expr()?;
                        let e = self.rvalue(e);
                        if !e.ty.is_ptr() {
                            return Err(Error::new(loc, "`goto *` needs a pointer"));
                        }
                        self.expect(";")?;
                        let fs = self.fs.as_mut().unwrap();
                        if let ExprKind::LabelAddr(index) = e.kind {
                            let name = fs.label_addrs[index - 1];
                            fs.labels.reference(name, name, loc, LabelUse::Goto);
                        } else {
                            fs.labels.computed(loc)?;
                        }
                        return Ok(Stmt::GotoIndirect(self.node(e)));
                    }
                    let loc = self.loc();
                    let label = self.ident()?;
                    self.expect(";")?;
                    return Ok(Stmt::Goto(
                        self.reference_label(label, loc, LabelUse::Goto),
                        loc,
                    ));
                }
                "asm" | "__asm" | "__asm__" => {
                    self.require_native_layout(loc, "inline assembly")?;
                    return self.asm_statement();
                }
                _ if matches!(self.peek_at(1), Tok::Punct(":")) && !is_keyword(word) => {
                    return self.labeled_statements(site);
                }
                _ => {}
            }
        }
        if self.eat("{") {
            let scope = self.push_block(false);
            let items = self.nested(BRACKET, |p| p.block_items(false))?;
            self.pop_block();
            return Ok(Stmt::Scoped(scope, items));
        }
        if self.eat(";") {
            return Ok(Stmt::Block(&[]));
        }
        let e = self.expr()?;
        self.expect(";")?;
        let e = if site == StatementSite::StatementExpr {
            self.read_atomic(e)
        } else {
            self.discarded(e)
        };
        Ok(Stmt::Expr(self.node(e)))
    }

    fn loop_body(&mut self) -> R<Stmt<'a>> {
        self.fs.as_mut().unwrap().loops += 1;
        let body = self.statement()?;
        self.fs.as_mut().unwrap().loops -= 1;
        Ok(body)
    }

    fn bad_return(&mut self, loc: Loc, message: &str) -> R<()> {
        if self.language.error_return_type {
            return Err(Error::new(loc, message));
        }
        if self.language.warn_return_type {
            self.warnings.push(Error::new(loc, message));
        }
        Ok(())
    }

    /// In a compound statement C23 allows a label before any block item.
    /// A selection or loop body still requires a statement after its labels.
    fn labeled_statements(&mut self, site: StatementSite) -> R<Stmt<'a>> {
        let mut items = self.stmt_buf();
        while let Some(label) = self.label()? {
            items.push(label);
        }
        let stmt = if self.is("}") {
            Stmt::Block(&[])
        } else if self.is_declaration_start() {
            if site == StatementSite::Controlled {
                return Err(Error::new(
                    self.loc(),
                    "a declaration after a label requires a compound statement",
                ));
            }
            let mut decls = self.stmt_buf();
            self.declaration(false, &mut decls)?;
            Stmt::Block(self.finish_stmts(decls))
        } else {
            // Only named labels can precede a statement expression's result.
            let site = if site == StatementSite::StatementExpr
                && items.iter().any(|s| matches!(s, Stmt::Case(..)))
            {
                StatementSite::Block
            } else {
                site
            };
            self.statement_item(site)?
        };
        items.push(stmt);
        Ok(Stmt::Block(self.finish_stmts(items)))
    }

    /// A `case`, `default` or named label, if one comes next.
    fn label(&mut self) -> R<Option<Stmt<'a>>> {
        let loc = self.loc();
        let Tok::Ident(word) = self.peek() else {
            return Ok(None);
        };
        if !matches!(word, "case" | "default") {
            if is_keyword(word) || !matches!(self.peek_at(1), Tok::Punct(":")) {
                return Ok(None);
            }
            self.advance();
            self.advance();
            if self.is_fallthrough_attribute() {
                return Err(Error::new(loc, "fallthrough cannot annotate a label"));
            }
            let attrs = self.ignored_attributes()?;
            let label = self.resolve_label(word);
            if let Some(state) = &mut self.fs {
                state.labels.declaration(word, label, loc, attrs.unused);
            }
            return Ok(Some(Stmt::Label(label)));
        }
        self.advance();
        // Keep GNU case ranges compact, including full-width intervals.
        let values = if word == "case" {
            let v = self.const_int()?;
            let last = if self.eat("...") {
                self.const_int()?
            } else {
                v
            };
            Some((v, last))
        } else {
            None
        };
        self.expect(":")?;
        let fs = self.fs.as_mut().unwrap();
        let Some(sw) = fs.switches.last_mut() else {
            return Err(Error::new(loc, format!("`{word}` outside a switch")));
        };
        fs.labels.case(sw.region, loc)?;
        let label = sw.labels;
        sw.labels += 1;
        match values {
            Some((first, last)) => {
                // Convert the labels to the controlling type, whose
                // bits fit an i64.
                let ty = IntTy::of(&sw.ty, self.c_layout).expect("integer switch");
                let first = first.convert(ty).bits64();
                let last = last.convert(ty).bits64();
                // i64 stores unsigned constants as bits. Order those bits
                // according to the controlling type, after conversion.
                let key = |v: i64| (v as u64) ^ if sw.ty.is_signed() { 1 << 63 } else { 0 };
                if key(last) < key(first) {
                    return Err(Error::new(loc, "case range is empty"));
                }
                // Report the smallest value that an earlier case already uses.
                let ranges = &sw.case_ranges;
                let duplicate = match ranges.range(..=key(first)).next_back() {
                    Some((_, &(_, case_last))) if key(first) <= key(case_last) => Some(first),
                    _ => ranges
                        .range(key(first)..=key(last))
                        .next()
                        .map(|(_, &(case_first, _))| case_first),
                };
                if let Some(duplicate) = duplicate {
                    return Err(Error::new(loc, format!("duplicate case {duplicate}")));
                }
                sw.case_ranges.insert(key(first), (first, last));
                sw.cases.push(SwitchCase { first, last, label });
            }
            None => {
                if sw.default.is_some() {
                    return Err(Error::new(loc, "two `default` labels"));
                }
                sw.default = Some(label);
            }
        }
        Ok(Some(Stmt::Case(label, loc)))
    }

    /// A controlling expression: any scalar.
    fn condition(&mut self) -> R<Expr<'a>> {
        let loc = self.loc();
        let e = self.expr()?;
        let e = self.rvalue(e);
        if !e.ty.is_scalar() {
            return Err(Error::new(loc, "condition must be a scalar"));
        }
        Ok(e)
    }
}
