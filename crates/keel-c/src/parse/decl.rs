//! Translation unit, declarations, function bodies, and GNU/C attributes.

use super::*;

impl<'a> Parser<'a> {
    // ---- translation unit ----

    pub fn translation_unit(&mut self) -> R<()> {
        let parsed = self.declarations();
        self.freeze_body_arena();
        // A lexical error anywhere comes first, as if the whole input had
        // been lexed before parsing.
        if parsed.is_err() && !self.lexed_all {
            loop {
                match self.lexer.token(&mut self.text) {
                    Ok(t) if t.tok == Tok::Eof => break,
                    Ok(_) => {}
                    Err(e) => {
                        self.lex_error = Some(e);
                        break;
                    }
                }
            }
        }
        self.toks = Vec::new();
        if let Some(e) = self.lex_error.take() {
            return Err(e);
        }
        parsed?;
        for &(g, loc) in &self.incomplete_objects {
            let global = &self.globals[g];
            if self.incomplete(&global.ty) {
                let message = format!("`{}` has an incomplete type", global.name);
                return Err(Error::new(loc, message));
            }
        }
        // Until now `internal` records explicit static linkage only. C99
        // inline-only emission depends on all file-scope declarations in this
        // unit, including declarations that follow the definition.
        for f in &self.funcs {
            if self.globals[f.global].gnu_inline_only {
                let global = &self.globals[f.global];
                if global.internal
                    || global.weak.is_some()
                    || global.visibility.is_some_and(Visibility::hidden)
                    || global.used
                    || global.retain.is_some()
                    || global.lifecycle.is_some()
                {
                    return Err(Error::new(
                        f.loc,
                        "GNU extern-inline bodies with binding or retention attributes are not supported",
                    ));
                }
                self.globals[f.global].internal = true;
            } else if !self.external_def.contains(&f.global) {
                self.globals[f.global].internal = true;
            }
        }
        self.resolve_aliases()?;
        if let Some(objects) = self.unused_globals.take() {
            objects.global_warnings(self.language.unused, &self.globals, &mut self.warnings);
        }
        if let Some(typedefs) = self.unused_typedefs.take() {
            typedefs.emit(&self.typedefs, &mut self.warnings);
        }
        Ok(())
    }

    fn declarations(&mut self) -> R<()> {
        while self.peek() != Tok::Eof {
            if self.is("asm") || self.is("__asm") || self.is("__asm__") {
                self.asm_declaration()?;
            } else if !self.eat(";") {
                // File-scope declarations initialize no locals.
                self.declaration(true, &mut Vec::new())?;
            }
            self.release_tokens();
        }
        Ok(())
    }

    /// A declaration, at file scope or in a block. Adds the statements
    /// initializing the locals it declares to `out`.
    pub(crate) fn declaration(&mut self, file_scope: bool, out: &mut Vec<Stmt<'a>>) -> R<()> {
        if self.static_assert()? {
            return Ok(());
        }
        let spec = self.decl_spec()?;
        if file_scope && spec.register_storage && !self.profile().is_x86_64() {
            return Err(Error::new(
                self.loc(),
                "global register variables require x86-64 Linux",
            ));
        }
        if spec.infer && spec.storage == Storage::Typedef {
            return Err(Error::new(
                self.loc(),
                "`__auto_type` cannot declare a typedef",
            ));
        }
        if !spec.infer && self.eat(";") {
            if spec.attrs.nonstring {
                return Err(Error::new(
                    self.loc(),
                    "nonstring requires a character array or pointer declaration",
                ));
            }
            spec.attrs.no_symbol_attrs()?;
            return Ok(());
        }
        // A block-scope `static` or `extern` declares a global, whose
        // initializer must outlive the function's body arena.
        let nodes = self.nodes;
        if !file_scope && matches!(spec.storage, Storage::Static | Storage::Extern) {
            self.nodes = self.arena;
        }
        let declared = self.declarators(file_scope, &spec, out);
        self.nodes = nodes;
        declared
    }

    /// A buffer for the statements of a block, from those recycled.
    /// Parses a construct inside another one. The parser and the passes over
    /// its tree recurse, so the total weight is limited.
    #[inline(always)]
    pub(crate) fn nested<T>(&mut self, weight: u32, parse: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
        self.nesting += weight;
        if self.nesting > MAX_NESTING {
            return Err(Error::new(self.loc(), "constructs are nested too deeply"));
        }
        let result = parse(self);
        self.nesting -= weight;
        result
    }

    pub(super) fn stmt_buf(&mut self) -> Vec<Stmt<'a>> {
        self.stmt_bufs.pop().unwrap_or_default()
    }

    /// The statements in `buf`, with the nodes; recycles `buf`.
    pub(super) fn finish_stmts(&mut self, mut buf: Vec<Stmt<'a>>) -> &'a [Stmt<'a>] {
        let stmts = self.slice(&buf);
        buf.clear();
        self.stmt_bufs.push(buf);
        stmts
    }

    /// The declarators of a declaration with specifiers `spec`, through
    /// the `;`.
    fn declarators(
        &mut self,
        file_scope: bool,
        spec: &DeclSpec<'a>,
        out: &mut Vec<Stmt<'a>>,
    ) -> R<()> {
        loop {
            let loc = self.loc();
            self.last_parameters = None;
            let bound_start = self.vm_bound_mark();
            let mut d = if spec.infer {
                let name = self.ident()?;
                Declarator {
                    name: Some((name, loc)),
                    ty: spec.ty,
                    sugar: spec.sugar,
                    is_const: false,
                    is_volatile: false,
                    attrs: Attrs::default(),
                }
            } else {
                let outer = self.vla_allowed;
                self.vla_allowed =
                    !file_scope && matches!(spec.storage, Storage::None | Storage::Typedef);
                let result = self.declarator_sugar(spec.ty, spec.sugar, true);
                self.vla_allowed = outer;
                result?
            };
            // Evaluate only bounds introduced here. A VM typedef reuses its
            // captured locals, even when its source variables have changed.
            let bounds = self.take_vm_bounds(bound_start);
            out.extend(
                bounds
                    .into_iter()
                    .map(|(id, bound)| Stmt::Init(id, self.expr_init(bound), loc)),
            );
            let mut attrs = spec.attrs.clone();
            attrs.merge(d.attrs);
            let label = self.asm_label_and_attrs(&mut attrs)?;
            d.ty = self.apply_type_attrs(d.ty, &mut attrs)?;
            let Some((name, name_loc)) = d.name else {
                return Err(Error::new(loc, "declaration needs a name"));
            };
            if file_scope
                && !spec.register_storage
                && matches!(self.lookup(name), Some(Sym::StackPointer))
            {
                return Err(Error::new(
                    name_loc,
                    "stack register variable cannot be redeclared as an ordinary symbol",
                ));
            }
            if self.names.get(&self.name_key(name)).is_some_and(|b|
                matches!(b.last(), Some((depth, Sym::Local(_))) if *depth == self.scopes.len() - 1)) {
                return Err(Error::new(name_loc, "duplicate local or parameter name"));
            }
            if match self.bound_here(name) {
                Some(Sym::Enum(..)) => true,
                Some(Sym::Typedef(_)) => spec.storage != Storage::Typedef,
                // A block-scope declaration can own this name's binding.
                Some(Sym::Global(_)) => {
                    spec.storage == Storage::Typedef && !self.block_externs.contains_key(name)
                }
                _ => false,
            } {
                return Err(Error::new(
                    name_loc,
                    format!("`{name}` is already another kind of name in this scope"),
                ));
            }
            let inferred_init = if spec.infer {
                if !self.eat("=") {
                    return Err(Error::new(
                        self.loc(),
                        "`__auto_type` needs an initializer and a plain identifier",
                    ));
                }
                // Unlike ordinary declarations, the name is not in scope
                // until after its initializer has been parsed.
                let expr = self.assign()?;
                if matches!(expr.kind, ExprKind::Member(m) if m.bits.is_some()) {
                    return Err(Error::new(
                        expr.loc,
                        "`__auto_type` cannot infer from a bit-field",
                    ));
                }
                let expr = self.rvalue(expr);
                if self.incomplete(&expr.ty) {
                    return Err(Error::new(
                        expr.loc,
                        "`__auto_type` initializer has an incomplete type",
                    ));
                }
                d.ty = if matches!(spec.ty, Ty::Atomic(_)) {
                    self.atomic_type(expr.ty, name_loc)?
                } else {
                    expr.ty
                };
                // Inference drops top-level object qualifiers but retains
                // qualified pointees. Explicit qualifiers remain outermost.
                let inferred = *expr.sugar.unqualified(&self.typedefs);
                d.sugar = if spec.is_volatile {
                    Sugar::Volatile(self.sugar_ref(inferred))
                } else {
                    inferred
                };
                if spec.is_const {
                    d.sugar = Sugar::Const(self.sugar_ref(d.sugar));
                }
                Some(self.expr_init(expr))
            } else {
                None
            };
            if d.ty.variably_modified() {
                if file_scope || !matches!(spec.storage, Storage::None | Storage::Typedef) {
                    return Err(Error::new(
                        loc,
                        "variably modified types require automatic block storage in this milestone",
                    ));
                }
                let fs = self.fs.as_mut().unwrap();
                fs.has_vm = true;
                let barrier = if spec.storage != Storage::Typedef && d.ty.runtime_sized() {
                    Barrier::Vla
                } else {
                    Barrier::Vm
                };
                fs.labels.enter(fs.scope, barrier);
            }
            // The specifiers' qualifiers are on the object only if the
            // declarator adds nothing but arrays: `const char *a[2]` is an
            // array of mutable pointers.
            let mut elem = &d.ty;
            while let Ty::Array(inner) = elem {
                elem = &inner.elem;
            }
            let base = spec.infer
                || *elem == spec.ty
                || ((elem.is_arith() || elem.is_vector())
                    && (spec.ty.is_arith() || spec.ty.is_vector()));
            if let Some(what) = self.types().contents(&d.ty).unsupported
                && spec.storage != Storage::Typedef
                && (spec.storage != Storage::Extern || self.is("="))
            {
                return Err(Error::new(
                    name_loc,
                    format!("`{name}`: objects of type `{what}` are not supported"),
                ));
            }
            // Array declarators clear the pointer-only flag above, but their
            // elements can still be const pointers (including through typedefs).
            let is_const =
                d.is_const || (spec.is_const && base) || d.sugar.is_const(&self.typedefs);
            let is_volatile = d.is_volatile || (spec.is_volatile && base);
            if file_scope && spec.register_storage {
                d.attrs = attrs;
                self.stack_pointer_declaration(spec, &d, label)?;
            } else if spec.storage == Storage::Typedef {
                if attrs.nonstring {
                    return Err(Error::new(name_loc, "nonstring cannot annotate a typedef"));
                }
                attrs.no_symbol_attrs()?;
                if attrs.alignas.is_some() {
                    return Err(Error::new(name_loc, "`_Alignas` cannot apply to a typedef"));
                }
                if let Some((depth, Sym::Typedef(id))) = self
                    .names
                    .get(&self.name_key(name))
                    .and_then(|bindings| bindings.last())
                    && *depth == self.scopes.len() - 1
                    && self.typedefs[*id].ty.numeric_redeclaration_conflict(&d.ty)
                {
                    return Err(Error::new(
                        name_loc,
                        "incompatible types in typedef redeclaration",
                    ));
                }
                self.typedefs.push(TypedefDef {
                    name,
                    ty: d.ty,
                    sugar: d.sugar,
                    align: attrs.aligned,
                });
                let id = self.typedefs.len() - 1;
                if !file_scope
                    && !attrs.unused
                    && let Some(typedefs) = &mut self.unused_typedefs
                {
                    typedefs.declaration(id, name_loc);
                }
                self.bind(name, Sym::Typedef(id));
            } else if let Ty::Func(mut fty) = d.ty {
                if spec.thread_local {
                    return Err(Error::new(
                        name_loc,
                        "thread-local storage requires an object",
                    ));
                }
                if fty.form == FunctionForm::Unspecified && file_scope && self.is("{") {
                    let new = self.arena.alloc(FuncTy {
                        form: FunctionForm::OldStyleDefinition,
                        ..*fty
                    });
                    if let Some(list) = &mut self.last_parameters
                        && std::ptr::eq(list.function, fty)
                    {
                        list.function = new;
                    }
                    fty = new;
                }
                if fty.form == FunctionForm::OldStyleDefinition {
                    if !file_scope
                        || !self
                            .last_parameters
                            .as_ref()
                            .is_some_and(|list| std::ptr::eq(list.function, fty))
                    {
                        return Err(Error::new(
                            name_loc,
                            "identifier list requires a function definition",
                        ));
                    }
                    fty = self.old_style_parameters(fty)?;
                } else if file_scope && self.is_typename() {
                    return Err(Error::new(
                        name_loc,
                        "parameter declaration list requires an identifier-list definition",
                    ));
                }
                self.check_nonstring(d.ty, &attrs, name_loc)?;
                if attrs.alignas.is_some() {
                    return Err(Error::new(
                        name_loc,
                        "`_Alignas` cannot apply to a function",
                    ));
                }
                let prior = if file_scope
                    && self.is("{")
                    && (self.language.warn_missing_declarations
                        || self.language.warn_missing_prototypes)
                {
                    match self.lookup(name) {
                        Some(Sym::Global(id)) => self.globals[*id].ty.func(),
                        _ => None,
                    }
                } else {
                    None
                };
                let g = self
                    .declare_function(name, label, fty, spec, &attrs, file_scope)
                    .map_err(|message| Error::new(name_loc, message))?;
                let returned = match d.sugar.unqualified(&self.typedefs) {
                    Sugar::Func(ret) => ret.pointee(&self.typedefs),
                    _ => Sugar::Plain,
                };
                self.globals[g].library_builtin_compatible &=
                    returned.qualifier_bits(&self.typedefs) == 0;
                self.globals[g].sugar = d.sugar;
                self.symbol_attrs(g, &attrs)?;
                if let Some(objects) = &mut self.unused_globals {
                    objects.declaration(g, name_loc, attrs.unused || spec.inline);
                }
                self.function_alias(g, attrs, file_scope)?;
                if file_scope && self.is("{") {
                    if !self.globals[g].internal && !spec.inline && name != "main" {
                        let warning = if self.language.warn_missing_prototypes
                            && !prior.is_some_and(FuncTy::has_prototype)
                        {
                            Some(("prototype", "missing-prototypes"))
                        } else if self.language.warn_missing_declarations && prior.is_none() {
                            Some(("declaration", "missing-declarations"))
                        } else {
                            None
                        };
                        if let Some((declaration, option)) = warning {
                            self.warnings.push(Error::new(
                                name_loc,
                                format!("no previous {declaration} for `{name}` [-W{option}]"),
                            ));
                        }
                    }
                    if fty.microsoft_x64 {
                        return Err(Error::new(
                            name_loc,
                            "ms_abi definitions require unsupported Microsoft x64 ABI lowering",
                        ));
                    }
                    self.globals[g].gnu_inline_only = self.globals[g].gnu_inline
                        && spec.inline
                        && spec.storage == Storage::Extern;
                    self.function_body(g, fty, name_loc)?;
                    return Ok(());
                }
            } else if !file_scope && spec.storage == Storage::None {
                let asm_register = label
                    .map(|label| self.local_register_declaration(spec, name_loc, &d.ty, label))
                    .transpose()?;
                let cleanup = attrs.symbol.written().and_then(|s| s.cleanup.take());
                if let Some((_, loc)) = cleanup
                    && spec.thread_local
                {
                    return Err(Error::new(
                        loc,
                        "cleanup applies only to automatic local objects",
                    ));
                }
                if spec.thread_local {
                    return Err(Error::new(
                        name_loc,
                        "block-scope thread-local storage requires static or extern",
                    ));
                }
                if let Some(loc) = attrs.symbol.cleanup_conflict {
                    return Err(Error::new(
                        loc,
                        "multiple cleanup attributes on one declaration",
                    ));
                }
                attrs.no_symbol_attrs()?;
                if self
                    .names
                    .get(&self.name_key(name))
                    .and_then(|b| b.last())
                    .is_some_and(|(depth, _)| *depth == self.scopes.len() - 1)
                {
                    return Err(Error::new(name_loc, "redeclaration of automatic local"));
                }
                // In scope from the end of its declarator: `T *p =
                // malloc(sizeof *p)` refers to itself.
                self.check_nonstring(d.ty, &attrs, name_loc)?;
                let id = self.new_local(name, d.ty, d.sugar, is_volatile);
                self.unused_local_declaration(id, name_loc, &attrs);
                self.fs.as_mut().unwrap().locals[id].asm_register = asm_register;
                self.fs.as_mut().unwrap().locals[id].nonstring = attrs.nonstring;
                self.fs.as_mut().unwrap().locals[id].zero_init =
                    self.language.zero_auto_vars && !attrs.uninitialized;
                let align = self.object_alignment(&d.ty, &d.sugar, &attrs, name_loc)?;
                self.fs.as_mut().unwrap().locals[id].align = align;
                let mut ty = d.ty;
                let mut init = inferred_init;
                if ty.runtime_sized() && self.is("=") {
                    return Err(Error::new(
                        name_loc,
                        "variable-length arrays cannot have initializers",
                    ));
                }
                if init.is_none() && self.eat("=") {
                    let (i, complete) = self.initializer(&ty, d.sugar, false)?;
                    ty = complete;
                    init = Some(i);
                }
                let incomplete = match &ty {
                    Ty::Array(ArrayTy {
                        len: None,
                        vla: None,
                        ..
                    })
                    | Ty::Void => true,
                    Ty::Struct(id) => !self.structs[*id].complete,
                    _ => false,
                };
                if incomplete {
                    return Err(Error::new(
                        name_loc,
                        format!("`{name}` has an incomplete type"),
                    ));
                }
                let local = &mut self.fs.as_mut().unwrap().locals[id];
                local.in_memory |= !ty.fits_value();
                local.ty = ty;
                if ty.runtime_sized() && align > 16 {
                    return Err(Error::new(
                        name_loc,
                        "VLA alignment greater than 16 bytes is not supported yet",
                    ));
                }
                if let Some((g, loc)) = cleanup {
                    let Ty::Func(fty) = self.globals[g].ty else {
                        unreachable!()
                    };
                    if !fty.has_prototype()
                        || fty.variadic
                        || fty.params.len() != 1
                        || !matches!(fty.params[0], Ty::Ptr(t) if *t == Ty::Void || t.compatible(&ty))
                    {
                        return Err(Error::new(
                            loc,
                            "cleanup function must have a prototype with exactly one compatible object pointer parameter",
                        ));
                    }
                    if self.globals[g].incompatible_return {
                        return Err(Error::new(
                            loc,
                            "cleanup function has incompatible return-type redeclarations",
                        ));
                    }
                    if fty.ret != Ty::Void && self.incomplete(&fty.ret) {
                        return Err(Error::new(
                            loc,
                            "cleanup function returns an incomplete type",
                        ));
                    }
                    if nonlocal_exit(&self.globals[g]) || self.globals[g].function_attrs.noreturn {
                        return Err(Error::new(loc, "cleanup callback must return normally"));
                    }
                    let fs = self.fs.as_mut().unwrap();
                    fs.has_cleanup = true;
                    fs.labels.enter(fs.scope, Barrier::Cleanup);
                    let local = &mut fs.locals[id];
                    local.in_memory = true;
                    local.cleanup = cleanup;
                }
                out.push(match init {
                    Some(init) => Stmt::Init(id, init, loc),
                    None => Stmt::Declare(id),
                });
            } else {
                d.attrs = attrs;
                self.object_declaration(spec, d, label, is_const, file_scope, inferred_init)?;
            }
            if spec.infer && self.is(",") {
                return Err(Error::new(
                    self.loc(),
                    "`__auto_type` declares only one variable",
                ));
            }
            if !self.eat(",") {
                break;
            }
        }
        self.expect(";")?;
        Ok(())
    }

    pub(super) fn static_assert(&mut self) -> R<bool> {
        if !self.eat("_Static_assert") {
            return Ok(false);
        }
        let loc = self.loc();
        self.expect("(")?;
        let value = self.const_int()?;
        if self.eat(",") {
            if !matches!(self.peek(), Tok::Str { .. }) {
                return Err(self.unexpected("a static assertion string literal"));
            }
            while matches!(self.peek(), Tok::Str { .. }) {
                self.advance();
            }
        }
        self.expect(")")?;
        self.expect(";")?;
        if value.is_zero() {
            return Err(Error::new(loc, "static assertion failed"));
        }
        Ok(true)
    }

    /// A file-scope object, a block-scope `extern`, or a `static` local.
    fn object_declaration(
        &mut self,
        spec: &DeclSpec<'a>,
        d: Declarator<'a>,
        label: Option<&'a str>,
        is_const: bool,
        file_scope: bool,
        inferred_init: Option<Init<'a>>,
    ) -> R<()> {
        let (name, name_loc) = *d.name.as_ref().unwrap();
        if d.attrs.symbol.alias.is_some() {
            return Err(Error::new(
                name_loc,
                "alias requires a file-scope function declaration",
            ));
        }
        self.check_nonstring(d.ty, &d.attrs, name_loc)?;
        let align = self.object_alignment(&d.ty, &d.sugar, &d.attrs, name_loc)?;
        let local_static = !file_scope && spec.storage == Storage::Static;
        let g = if local_static {
            if self.bound_here(name).is_some() {
                return Err(Error::new(name_loc, "redeclaration of a static local"));
            }
            let func = &self.fs.as_ref().unwrap().name;
            let symbol = self.text.intern(&format!("{func}.{name}"));
            let symbol = if self.dotted_symbols.insert(symbol) {
                symbol
            } else {
                self.unique_name(symbol)
            };
            self.globals.push(Global {
                symbol,
                sugar: d.sugar,
                align,
                internal: true,
                defined: true,
                is_const,
                thread_local: spec.thread_local,
                ..Global::new(name, d.ty)
            });
            let g = self.globals.len() - 1;
            self.bind(name, Sym::Global(g));
            let state = self.fs.as_mut().unwrap();
            state.static_locals.push((g, state.scope));
            g
        } else {
            let previous_count = self.globals.len();
            let g = self
                .global(name, label, d.ty)
                .map_err(|message| Error::new(d.name.as_ref().unwrap().1, message))?;
            let global = &mut self.globals[g];
            if g < previous_count && global.thread_local != spec.thread_local {
                return Err(Error::new(
                    name_loc,
                    "TLS and non-TLS object redeclarations conflict",
                ));
            }
            global.sugar = d.sugar;
            if g < previous_count
                && file_scope
                && match spec.storage {
                    Storage::Static => !global.internal,
                    Storage::None => global.internal,
                    _ => false,
                }
            {
                return Err(Error::new(
                    name_loc,
                    "static and non-static declarations conflict",
                ));
            }
            global.internal |= spec.storage == Storage::Static;
            global.thread_local |= spec.thread_local;
            global.is_const = is_const;
            if file_scope && spec.storage != Storage::Extern {
                // A tentative definition, unless an initializer follows.
                global.defined = true;
            }
            g
        };
        self.globals[g].nonstring |= d.attrs.nonstring;
        self.symbol_attrs(g, &d.attrs)?;
        if let Some(objects) = &mut self.unused_globals {
            objects.declaration(g, name_loc, d.attrs.unused);
        }
        self.globals[g].align = self.globals[g].align.max(align);
        if inferred_init.is_some() || self.eat("=") {
            let loc = self.loc();
            if !file_scope && !local_static {
                return Err(Error::new(
                    loc,
                    "a block-scope `extern` cannot be initialized",
                ));
            }
            if self.globals[g].init.is_some() {
                return Err(Error::new(
                    name_loc,
                    format!("`{name}` is already initialized"),
                ));
            }
            let ty = self.globals[g].ty;
            let (init, ty) = match inferred_init {
                Some(init) => (init, ty),
                None => self.initializer(&ty, d.sugar, true)?,
            };
            let init = self.static_initializer(init);
            let global = &mut self.globals[g];
            global.ty = ty;
            global.init = Some(init);
            global.defined = true;
        }
        if (local_static || (file_scope && spec.storage != Storage::Extern))
            && self.incomplete(&self.globals[g].ty)
        {
            self.incomplete_objects.push((g, name_loc));
        }
        Ok(())
    }

    /// Finds or adds the file-scope global `name`, merging this
    /// declaration's type into it (a later one may complete an array).
    pub(super) fn global(
        &mut self,
        name: &str,
        label: Option<&'a str>,
        ty: Ty<'a>,
    ) -> Result<usize, &'static str> {
        let existing = match self
            .names
            .get(&self.name_key(name))
            .and_then(|bindings| bindings.first())
        {
            Some((0, Sym::StackPointer)) => {
                return Err("stack register variable cannot be redeclared as an ordinary symbol");
            }
            Some((0, Sym::Global(g))) => Some(*g),
            _ => self.block_externs.get(name).copied(),
        };
        let checked = crate::expr::checked_memory_intrinsic(name)
            .or_else(|| label.and_then(crate::expr::checked_memory_intrinsic))
            .or_else(|| {
                existing.and_then(|g| crate::expr::checked_memory_intrinsic(self.globals[g].symbol))
            });
        if let Some(id) = checked
            && !crate::expr::checked_memory_prototype(id, &ty)
        {
            return Err("invalid checked memory builtin prototype");
        }
        let library_builtin_compatible = crate::library_builtins::StandardLibraryCall::named(name)
            .is_some_and(|operation| operation.prototype(&ty));
        let g = match existing {
            Some(g) => {
                let global = &mut self.globals[g];
                global.library_builtin_compatible &= library_builtin_compatible;
                let shape = |ty: &Ty| matches!(ty, Ty::Array(_) | Ty::Struct(_) | Ty::Func(_));
                if global.ty.numeric_redeclaration_conflict(&ty)
                    || ((shape(&global.ty) || shape(&ty))
                        && std::mem::discriminant(&global.ty) != std::mem::discriminant(&ty))
                    || matches!((global.ty, ty), (Ty::Func(a), Ty::Func(b))
                        if !a.parameters_compatible(b))
                {
                    return Err("incompatible types in redeclaration");
                }
                // Ordinary unrelated return-type redeclarations keep their existing
                // permissive policy; cleanup callbacks must use one compatible ABI.
                global.incompatible_return |= matches!((global.ty, ty),
                    (Ty::Func(a), Ty::Func(b)) if !a.ret.compatible(&b.ret));
                let more_complete = match (&global.ty, &ty) {
                    (
                        Ty::Array(ArrayTy { len: None, .. }),
                        Ty::Array(ArrayTy { len: Some(_), .. }),
                    ) => true,
                    (Ty::Func(old), Ty::Func(new)) => {
                        !old.has_prototype() && new.form != FunctionForm::Unspecified
                    }
                    _ => false,
                };
                if more_complete {
                    global.ty = ty;
                }
                g
            }
            None => {
                let name = self.text.intern(name);
                self.globals.push(Global {
                    library_builtin_compatible,
                    ..Global::new(name, ty)
                });
                let g = self.globals.len() - 1;
                // A declaration in a block has linkage but must not replace
                // the typedef or enumerator that its name is at file scope.
                let file_scope = self.scopes.len() == 1;
                if !file_scope {
                    self.block_externs.insert(name, g);
                }
                if file_scope
                    || !(self.names.get(&self.name_key(name)))
                        .is_some_and(|bindings| matches!(bindings.first(), Some((0, _))))
                {
                    self.bind_at(0, name, Sym::Global(g));
                }
                g
            }
        };
        if let Some(label) = label {
            self.globals[g].symbol = label;
            self.dotted_symbols.insert(label);
        }
        // A block-scope declaration is visible in its block only.
        if self.scopes.len() > 1 {
            let name = self.text.intern(name);
            self.bind(name, Sym::Global(g));
        }
        Ok(g)
    }

    fn declare_function(
        &mut self,
        name: &str,
        label: Option<&'a str>,
        fty: &'a FuncTy<'a>,
        spec: &DeclSpec<'a>,
        attrs: &Attrs,
        file_scope: bool,
    ) -> Result<usize, &'static str> {
        let previous_count = self.globals.len();
        let g = self.global(name, label, Ty::Func(fty))?;
        if spec.storage == Storage::Static {
            if g < previous_count && !self.globals[g].internal {
                return Err("static and non-static declarations conflict");
            }
            self.globals[g].internal = true;
        }
        self.globals[g].gnu_inline |= attrs.gnu_inline;
        if file_scope
            && (!spec.inline
                || (spec.storage == Storage::Extern && !self.globals[g].gnu_inline)
                || (self.globals[g].gnu_inline && spec.storage != Storage::Extern))
        {
            self.external_def.insert(g);
        }
        let returns_twice = attrs.returns_twice
            || matches!(
                name,
                "setjmp" | "_setjmp" | "sigsetjmp" | "__sigsetjmp" | "savectx" | "vfork"
            );
        self.globals[g].returns_twice |= returns_twice;
        if !attrs.function_attrs.contract.returns.is_empty() && !matches!(fty.ret, Ty::Ptr(_)) {
            return Err("malloc/returns_nonnull attributes require a pointer return type");
        }
        let mut policies = keel_ir::FunctionAttrs::clone(&attrs.function_attrs);
        policies.align = attrs.aligned.map(|a| a as u32);
        policies.inlinehint |= spec.inline;
        policies.noreturn |= attrs.noreturn;
        self.globals[g].function_attrs.merge(policies);
        self.globals[g]
            .function_attrs
            .validate(self.globals[g].returns_twice)?;
        Ok(g)
    }

    /// Merges a declaration's `visibility` and `weak` into those of the
    /// symbol it declares.
    fn symbol_attrs(&mut self, g: usize, attrs: &Attrs) -> R<()> {
        attrs.no_cleanup()?;
        let symbol = &*attrs.symbol;
        if let Some(loc) = symbol.visibility_conflict {
            return Err(Error::new(loc, "conflicting visibility attributes"));
        }
        if let Some(loc) = attrs.function_policy
            && !matches!(self.globals[g].ty, Ty::Func(_))
        {
            return Err(Error::new(
                loc,
                "function policy attributes require a function declaration",
            ));
        }
        let global = &mut self.globals[g];
        if let Some(loc) = symbol.lifecycle {
            if !matches!(global.ty, Ty::Func(_)) {
                return Err(Error::new(
                    loc,
                    "constructor/destructor requires a function",
                ));
            }
            global.lifecycle.get_or_insert(loc);
        }
        if let Some(loc) = symbol.section_conflict {
            return Err(Error::new(loc, "conflicting section attributes"));
        }
        if let Some((section, loc)) = symbol.section {
            if global.section.is_some_and(|s| s != section) {
                return Err(Error::new(loc, "conflicting section redeclarations"));
            }
            global.section = Some(section);
        }
        global.retain = global.retain.or(symbol.retain);
        global.used |= symbol.used.is_some();
        if matches!(global.ty, Ty::Func(_)) {
            global.function_attrs.used |= symbol.used.is_some();
            global.function_attrs.retain |= symbol.retain.is_some();
            global.function_attrs.section = global.section;
        }
        if let Some((visibility, loc)) = symbol.visibility {
            if global.visibility.is_some_and(|v| v != visibility) {
                return Err(Error::new(
                    loc,
                    format!(
                        "visibility of `{}` does not match a previous declaration",
                        global.name
                    ),
                ));
            }
            global.visibility = Some(visibility);
        }
        if let Some(loc) = symbol.weak {
            global.weak.get_or_insert(loc);
        }
        Ok(())
    }

    pub(super) fn save_parameter_list(
        &mut self,
        function: &'a FuncTy<'a>,
        parameters: Vec<Parameter<'a>>,
        star: bool,
    ) {
        let bindings = self
            .scopes
            .last()
            .unwrap()
            .names
            .iter()
            .map(|&name| (name, *self.lookup(name).unwrap()))
            .collect();
        let scope = self.take_scope();
        let state = self.fs.take().unwrap();
        self.last_parameters = Some(ParameterList {
            function,
            scope,
            bindings,
            state,
            parameters,
            star,
        });
    }

    fn enter_parameter_list(&mut self, list: ParameterList<'a>) -> Vec<Parameter<'a>> {
        self.fs = Some(list.state);
        self.scopes.push(Scope {
            local_labels: HashMap::default(),
            ..list.scope
        });
        for (name, sym) in list.bindings {
            self.bind(name, sym);
        }
        list.parameters
    }

    /// Restore the identifier-list scope while parsing the declaration list.
    /// Nested function declarators are free to replace the saved list.
    fn old_style_parameters(&mut self, fty: &'a FuncTy<'a>) -> R<&'a FuncTy<'a>> {
        let outer = self.fs.take();
        let list = self.last_parameters.take().unwrap();
        let params = self.enter_parameter_list(list);
        let mut declared = vec![false; params.len()];
        while !self.is("{") {
            if !self.is_typename() {
                return Err(Error::new(
                    self.loc(),
                    "identifier list requires a function definition and explicit parameter declarations",
                ));
            }
            let tags = self.structs.len();
            let enums = self.enums.len();
            let spec = self.decl_spec()?;
            if spec.implicit_int {
                return Err(Error::new(
                    self.loc(),
                    "old-style parameter needs an explicit type declaration",
                ));
            }
            if self.structs.len() != tags || self.enums.len() != enums {
                return Err(Error::new(
                    self.loc(),
                    "new tags and enumerators in old-style parameter declarations are not supported",
                ));
            }
            if spec.storage != Storage::None
                || spec.thread_local
                || spec.auto_storage
                || spec.inline
                || spec.infer
            {
                return Err(Error::new(
                    self.loc(),
                    "invalid old-style parameter storage class",
                ));
            }
            loop {
                // VM declaration-list bounds have different ordering semantics;
                // do not evaluate or capture them in this fixed-size milestone.
                let declaration_tags = self.structs.len();
                let declaration_enums = self.enums.len();
                let declaration_names: Vec<_> = self
                    .scopes
                    .last()
                    .unwrap()
                    .names
                    .iter()
                    .map(|&name| (name, *self.lookup(name).unwrap()))
                    .collect();
                let mut d = self.declarator_sugar(spec.ty, spec.sugar, true)?;
                // Nested callback prototypes own their tags and enumerators.
                // New bindings in this scope instead belong to the unsupported
                // declaration-list scope, which must not leak into the body.
                let current = self.scopes.last().unwrap();
                if current
                    .tags
                    .values()
                    .any(|id| id.is_some_and(|id| id >= declaration_tags))
                    || current.enums.values().any(|&id| id >= declaration_enums)
                    || current.names.len() != declaration_names.len()
                    || declaration_names
                        .iter()
                        .any(|(name, sym)| self.lookup(name) != Some(sym))
                {
                    return Err(Error::new(
                        self.loc(),
                        "new tags and enumerators in old-style parameter declarations are not supported",
                    ));
                }
                self.check_parameter_array(&d.ty, self.loc())?;
                let Some((name, ploc)) = d.name else {
                    return Err(Error::new(
                        self.loc(),
                        "old-style parameter declaration needs a name",
                    ));
                };
                let Some(index) = params.iter().position(|p| p.name == Some(name)) else {
                    return Err(Error::new(
                        ploc,
                        "declaration names no identifier-list parameter",
                    ));
                };
                if declared[index] {
                    return Err(Error::new(
                        ploc,
                        "duplicate old-style parameter declaration",
                    ));
                }
                let attrs = self.parameter_attrs(spec.attrs.clone(), &mut d, ploc)?;
                if d.ty.variably_modified() || !self.parameter_arrays.is_empty() {
                    return Err(Error::new(
                        ploc,
                        "VM or qualified array old-style parameters are not supported",
                    ));
                }
                let (ty, sugar) = self.adjust_parameter(d.ty, d.sugar);
                let supported =
                    matches!(ty, Ty::Int(k) if k.size() <= 8) || ty.is_real_float() || ty.is_ptr();
                if !supported || self.incomplete(&ty) {
                    return Err(Error::new(ploc, "unsupported old-style parameter type"));
                }
                if self.eat("=") {
                    return Err(Error::new(ploc, "parameter cannot have an initializer"));
                }
                self.check_nonstring(ty, &attrs, ploc)?;
                let id = params[index].id;
                self.unused_local_declaration(id, ploc, &attrs);
                let align = self.type_alignment(&ty, &sugar);
                let local = &mut self.fs.as_mut().unwrap().locals[id];
                local.nonstring = attrs.nonstring;
                local.ty = ty;
                local.sugar = sugar;
                local.align = align;
                local.in_memory = d.is_volatile || sugar.is_volatile(&self.typedefs);
                declared[index] = true;
                self.bind(name, Sym::Local(id));
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(";")?;
        }
        if let Some(index) = declared.iter().position(|d| !d) {
            return Err(Error::new(
                params[index].loc,
                "old-style parameter needs an explicit type declaration",
            ));
        }
        let locals = &self.fs.as_ref().unwrap().locals;
        let arguments = params.iter().map(|p| &locals[p.id]);
        let abi: Vec<_> = arguments.clone().map(|p| p.ty.default_promoted()).collect();
        let quals: Vec<_> = arguments
            .map(|p| self.parameter_qualifiers(p.ty, p.sugar))
            .collect();
        let fty = self.arena.alloc(FuncTy {
            params: self.arena.alloc_slice_copy(&abi),
            param_quals: self.arena.alloc_slice_copy(&quals),
            ..*fty
        });
        self.save_parameter_list(fty, params, false);
        self.fs = outer;
        Ok(fty)
    }

    fn function_body(&mut self, g: usize, fty: &'a FuncTy<'a>, loc: Loc) -> R<()> {
        if self.globals[g].func.is_some() {
            return Err(Error::new(
                loc,
                format!("`{}` is defined twice", self.globals[g].name),
            ));
        }
        let mut list = self
            .last_parameters
            .take_if(|list| std::ptr::eq(list.function, fty))
            .ok_or_else(|| {
                Error::new(loc, "function definition requires a direct parameter list")
            })?;
        if list.star {
            return Err(Error::new(
                loc,
                "VLA star bounds are only allowed in function prototypes",
            ));
        }
        let state = &mut list.state;
        state.ret = fty.ret;
        if self.language.warn_enum_conversion
            && let Sugar::Func(returned) = *self.globals[g].sugar.unqualified(&self.typedefs)
        {
            state.ret_enum = self.enum_identity(*returned);
        }
        state.name = self.globals[g].name;
        state.x86_features = self.function_x86_features(g, loc);
        let bounds = std::mem::take(&mut state.vla_bounds);
        let params = self.enter_parameter_list(list);
        let mut ids = Vec::with_capacity(params.len());
        for Parameter { name, id, loc } in params {
            let Some(name) = name else {
                return Err(Error::new(loc, "parameter needs a name"));
            };
            debug_assert_eq!(self.lookup(name), Some(&Sym::Local(id)));
            ids.push(id);
        }
        self.expect("{")?;
        if self
            .body_arena
            .as_ref()
            .is_some_and(ParserBodyArena::should_rotate)
        {
            self.freeze_body_arena();
        }
        let initial = self.funcs.is_empty() && self.pending_funcs.is_empty();
        let arena = self
            .body_arena
            .get_or_insert_with(|| ParserBodyArena::new(initial));
        // SAFETY: the parser alone allocates in `arena`, resets `self.nodes`
        // to `self.arena` before `freeze_body_arena` or drop, and `FuncDef`
        // keeps the frozen arena alive. Declarations that outlive the function
        // switch back to `self.arena` (see `declaration`).
        let (start_bytes, bump) = unsafe { arena.begin_body() };
        self.nodes = bump;
        let body = self.block_items(false).map(|body| {
            if bounds.is_empty() {
                return body;
            }
            let mut entry = Vec::with_capacity(bounds.len() + body.len());
            entry.extend(
                bounds
                    .into_iter()
                    .map(|(id, bound)| Stmt::Init(id, self.expr_init(bound), loc)),
            );
            entry.extend_from_slice(body);
            self.slice(&entry)
        });
        self.nodes = self.arena;
        let body = body?;
        let used_bytes = self
            .body_arena
            .as_mut()
            .expect("body arena active")
            .end_body(start_bytes);
        self.pop_scope();
        let fs = self.fs.take().unwrap();
        if let Some(objects) = fs.unused_objects {
            objects.local_warnings(self.language.unused, &ids, &fs.locals, &mut self.warnings);
        }
        let label_depths =
            fs.labels
                .check(body, self.language.unused.labels, &mut self.warnings)?;
        if fs.has_cleanup
            && let Some((loc, kind)) = fs.cleanup_unsupported_exit
        {
            return Err(Error::new(
                loc,
                format!("{kind} in a function containing cleanup locals is not supported yet"),
            ));
        }
        let def = PendingFunc {
            global: g,
            ty: fty,
            params: ids,
            locals: fs.locals,
            has_vm: fs.has_vm,
            has_cleanup: fs.has_cleanup,
            label_depths,
            direct_calls: if fs.has_cleanup {
                fs.direct_calls
            } else {
                Vec::new()
            },
            scopes: fs.scopes,
            static_locals: fs.static_locals,
            label_addrs: fs.label_addrs,
            x86_feature_error: fs.x86_feature_error,
            body,
            loc,
        };
        let func_index = self.funcs.len() + self.pending_funcs.len();
        self.pending_funcs.push((def, used_bytes));
        let global = &mut self.globals[g];
        global.func = Some(func_index);
        global.defined = true;
        Ok(())
    }

    fn freeze_body_arena(&mut self) {
        let Some(arena) = self.body_arena.take() else {
            debug_assert!(self.pending_funcs.is_empty());
            return;
        };
        let pending = std::mem::take(&mut self.pending_funcs);
        let frozen = arena.freeze(pending.iter().map(|&(_, bytes)| bytes));
        for ((def, _), nodes) in pending.into_iter().zip(frozen) {
            self.funcs.push(def.into_func_def(nodes));
        }
    }

    pub(super) fn adjacent_string_bytes(
        &mut self,
        wide_error: Option<(Loc, &'static str)>,
    ) -> R<Vec<u8>> {
        let mut text = Vec::new();
        while let Tok::Str { bytes, prefix, .. } = self.peek() {
            if prefix.wide()
                && let Some((loc, message)) = wide_error
            {
                return Err(Error::new(loc, message));
            }
            text.extend_from_slice(bytes);
            self.advance();
        }
        Ok(text)
    }

    /// `__asm("label")` and attributes after a declarator.
    fn asm_label_and_attrs(&mut self, attrs: &mut Attrs) -> R<Option<&'a str>> {
        let mut label = None;
        loop {
            if self.is("__asm") || self.is("__asm__") || self.is("asm") {
                self.require_native_layout(self.loc(), "asm labels")?;
                self.advance();
                self.expect("(")?;
                let text = self.adjacent_string_bytes(None)?;
                self.expect(")")?;
                let text = String::from_utf8_lossy(&text).into_owned();
                // Keel adds the `_` every Darwin symbol starts with; ELF
                // names are as written.
                let name = match self.target {
                    Target::Aarch64AppleDarwin => match text.strip_prefix('_') {
                        Some(name) => name,
                        None => {
                            return Err(Error::new(
                                self.loc(),
                                format!("asm label `{text}` does not start with `_`"),
                            ));
                        }
                    },
                    Target::X86_64LinuxGnu | Target::Aarch64LinuxGnu => &text,
                    Target::Thumbv7emNoneEabi | Target::Wasm32UnknownUnknown => {
                        return Err(Error::new(
                            self.loc(),
                            format!(
                                "unsupported target {}: asm labels are unavailable",
                                self.target.triple()
                            ),
                        ));
                    }
                };
                label = Some(self.text.intern(name));
            } else if !self.attributes(attrs)? {
                return Ok(label);
            }
        }
    }

    fn attribute_items(&mut self, mut item: impl FnMut(&mut Self) -> R<()>) -> R<()> {
        loop {
            item(self)?;
            if self.eat(")") {
                return Ok(());
            }
            self.expect(",")?;
        }
    }

    fn require_no_attribute_args(&self) -> R<()> {
        if self.is("(") {
            Err(self.unexpected("an attribute without arguments"))
        } else {
            Ok(())
        }
    }

    /// `__attribute__((..))` lists. Returns whether there were any.
    pub(crate) fn attributes(&mut self, attrs: &mut Attrs) -> R<bool> {
        let mut any = false;
        while self.is("__attribute__") || self.is("__attribute") {
            any = true;
            self.advance();
            self.expect("(")?;
            self.expect("(")?;
            while !self.is(")") {
                let loc = self.loc();
                let name = match self.advance() {
                    Tok::Ident(s) => s,
                    _ => return Err(self.unexpected("an attribute")),
                };
                let name = name.trim_matches('_');
                match name {
                    // Symbol metadata needs an explicit runtime import/export
                    // contract. Never discard it through the generic ignored
                    // attribute path, including on unused Wasm definitions.
                    "import_module" | "import_name" | "export_name" if self.profile().is_wasm() => {
                        return Err(unsupported_attribute(loc, name));
                    }
                    // These change types, linkage, retention, placement or execution.
                    // Accepting their syntax without implementing the contract
                    // would silently change the program, even on a prototype
                    // or on an otherwise unused declaration.
                    "ms_abi" if self.profile().is_x86_64() => {
                        attrs.microsoft_x64.get_or_insert(loc);
                    }
                    "weakref" | "weak_import" | "ifunc" | "ms_abi" | "sysv_abi" | "stdcall"
                    | "fastcall" | "thiscall" | "vectorcall" | "regcall" | "pcs"
                    | "aarch64_sve_pcs" | "aarch64_vector_pcs" | "preserve_most"
                    | "preserve_all" | "cdecl" | "regparm" | "sseregparm" | "swiftcall"
                    | "swiftasync" | "preserve_none" | "riscv_vector_cc" | "ext_vector_type" => {
                        return Err(unsupported_attribute(loc, name));
                    }
                    "target" => {
                        if !self.profile().supports_x86_features() {
                            return Err(unsupported_attribute(loc, name));
                        }
                        attrs.function_policy.get_or_insert(loc);
                        self.expect("(")?;
                        let mut requests = Vec::new();
                        self.attribute_items(|p| {
                            if !matches!(p.peek(), Tok::Str { .. }) {
                                return Err(p.unexpected("an x86 target feature string"));
                            }
                            let source = p.asm_string()?;
                            let mut edits = Vec::new();
                            for token in source.split(',') {
                                let token = token.trim();
                                if token.is_empty() {
                                    return Err(Error::new(loc, "empty x86 target feature"));
                                }
                                let (prefix, feature) = token
                                    .strip_prefix("no-")
                                    .map_or(("+", token), |name| ("-", name));
                                if matches!(feature, "sse" | "sse2" | "x87" | "fxsr" | "mmx") {
                                    if prefix == "-" {
                                        return Err(Error::new(
                                            loc,
                                            "cannot disable mandatory x86-64 baseline features",
                                        ));
                                    }
                                    continue;
                                }
                                let feature = match feature {
                                    "bmi" => "bmi1",
                                    "sse4.1" => "sse41",
                                    "sse4.2" => "sse42",
                                    _ => feature,
                                };
                                edits.push(format!("{prefix}{feature}"));
                            }
                            if !edits.is_empty() {
                                requests.push(edits.join(","));
                            }
                            Ok(())
                        })?;
                        let requests = keel_ir::X86TargetFeatures::new(requests)
                            .map_err(|message| Error::new(loc, message))?;
                        attrs.function_attrs.target_features.append(&requests);
                    }
                    "optimize" => {
                        attrs.function_policy.get_or_insert(loc);
                        self.expect("(")?;
                        let mut options = Vec::new();
                        if self.is(")") {
                            return Err(self.unexpected("an optimization option"));
                        }
                        self.attribute_items(|p| {
                            let option = if matches!(p.peek(), Tok::Str { .. }) {
                                keel_ir::OptimizationOption::Options(p.asm_string()?)
                            } else {
                                let expr = p.conditional()?;
                                let Some(n) = crate::eval::eval_constant_with_layout(
                                    &expr, false, p.c_layout,
                                )
                                .and_then(crate::eval::Const::int) else {
                                    return Err(Error::new(
                                        loc,
                                        "optimization level must be an integer constant",
                                    ));
                                };
                                let n = u32::try_from(n).map_err(|_| {
                                    Error::new(loc, "optimization level must fit u32")
                                })?;
                                keel_ir::OptimizationOption::Level(n)
                            };
                            options.push(option);
                            Ok(())
                        })?;
                        attrs
                            .function_attrs
                            .optimize
                            .append(&keel_ir::FunctionOptimization::new(options));
                    }
                    "cold"
                    | "hot"
                    | "optnone"
                    | "flatten"
                    | "naked"
                    | "interrupt"
                    | "no_instrument_function"
                    | "no_profile_instrument_function" => {
                        self.require_no_attribute_args()?;
                        attrs.function_policy.get_or_insert(loc);
                        let a = &mut attrs.function_attrs;
                        match name {
                            "cold" => a.cold = true,
                            "hot" => a.hot = true,
                            "optnone" => a.optnone = true,
                            "flatten" => a.flatten = true,
                            "naked" => a.naked = true,
                            "interrupt" => a.interrupt = true,
                            "no_instrument_function" => a.no_instrument_function = true,
                            _ => a.no_profile_instrument_function = true,
                        }
                    }
                    "pure" | "const" | "malloc" | "returns_nonnull" => {
                        // The argument-taking malloc spelling describes a deallocator,
                        // not allocation-like alias freedom. Keep its existing advisory
                        // handling without manufacturing a noalias promise.
                        if name == "malloc" && self.eat("(") {
                            self.skip_parens()?;
                        } else {
                            self.require_no_attribute_args()?;
                            attrs.function_policy.get_or_insert(loc);
                            let contract = &mut attrs.function_attrs.contract;
                            match name {
                                "pure" | "const" => {
                                    let access = if name == "const" {
                                        keel_ir::MemoryAccess::None
                                    } else {
                                        keel_ir::MemoryAccess::Read
                                    };
                                    contract.memory =
                                        contract.memory.intersect(keel_ir::MemorySummary {
                                            argmem: access,
                                            other: access,
                                            inaccessible: access,
                                        });
                                }
                                _ => {
                                    let facts = keel_ir::PointerContract {
                                        return_noalias: name == "malloc",
                                        nonnull: name == "returns_nonnull",
                                        ..Default::default()
                                    };
                                    let promise = keel_ir::CallContract {
                                        returns: vec![(0, facts)],
                                        ..Default::default()
                                    };
                                    *contract = contract.intersect(&promise);
                                }
                            }
                        }
                    }
                    "gnu_inline" => attrs.gnu_inline = true,
                    "designated_init" => attrs.designated_init = Some(loc),
                    "transparent_union" => {
                        attrs.transparent_union.get_or_insert(loc);
                    }
                    "alias" => {
                        self.expect("(")?;
                        let name = self.asm_string()?;
                        self.expect(")")?;
                        if attrs.symbol.alias.is_some() {
                            return Err(Error::new(loc, "duplicate alias attribute"));
                        }
                        let index = self.alias_names.len();
                        self.alias_names.push(self.text.intern(&name));
                        attrs.symbol.alias = Some((index, loc));
                    }
                    "constructor" | "destructor" => {
                        if self.eat("(") {
                            let expression = self.conditional()?;
                            self.expect(")")?;
                            let priority = match crate::eval::eval_constant_with_layout(
                                &expression,
                                false,
                                self.c_layout,
                            )
                            .and_then(crate::eval::Const::int)
                            {
                                Some(n) if expression.ty.is_integer() => n,
                                _ => {
                                    return Err(Error::new(
                                        loc,
                                        "lifecycle priority requires an integer constant expression",
                                    ));
                                }
                            };
                            if priority != 65535 {
                                return Err(Error::new(
                                    loc,
                                    "only default lifecycle priority 65535 is supported",
                                ));
                            }
                        }
                        attrs.symbol.lifecycle.get_or_insert(loc);
                        if name == "constructor" {
                            attrs.function_attrs.constructor = true;
                        } else {
                            attrs.function_attrs.destructor = true;
                        }
                    }
                    "section" => {
                        self.expect("(")?;
                        if !matches!(self.peek(), Tok::Str { .. }) {
                            return Err(self.unexpected("a section string"));
                        }
                        let bytes = self.adjacent_string_bytes(Some((
                            loc,
                            "section requires a narrow string",
                        )))?;
                        self.expect(")")?;
                        let name = std::str::from_utf8(&bytes)
                            .map_err(|_| Error::new(loc, "section requires ASCII"))?;
                        let section =
                            keel_ir::SectionName::new(name).map_err(|e| Error::new(loc, e))?;
                        let symbol = &mut *attrs.symbol;
                        if symbol.section.is_some_and(|s| s.0 != section) {
                            symbol.section_conflict = Some(loc);
                        }
                        symbol.section = Some((section, loc));
                    }
                    "retain" | "unused" | "used" | "weak" | "nonstring" | "uninitialized" => {
                        self.require_no_attribute_args()?;
                        match name {
                            "retain" => {
                                attrs.symbol.retain.get_or_insert(loc);
                            }
                            "used" => {
                                attrs.symbol.used.get_or_insert(loc);
                            }
                            "weak" => {
                                attrs.symbol.weak.get_or_insert(loc);
                            }
                            "unused" => attrs.unused = true,
                            "nonstring" => attrs.nonstring = true,
                            _ => attrs.uninitialized = true,
                        }
                    }
                    "cleanup" => {
                        self.expect("(")?;
                        let callback = self.ident()?;
                        let g = match self.lookup(callback) {
                            Some(Sym::Global(g)) if matches!(self.globals[*g].ty, Ty::Func(_)) => {
                                *g
                            }
                            _ => {
                                return Err(Error::new(
                                    loc,
                                    "cleanup argument must name a declared function",
                                ));
                            }
                        };
                        self.expect(")")?;
                        let symbol = &mut *attrs.symbol;
                        if symbol.cleanup.is_some() {
                            symbol.cleanup_conflict = Some(loc);
                        }
                        symbol.cleanup = Some((g, loc));
                    }
                    "visibility" => {
                        self.expect("(")?;
                        if !matches!(self.peek(), Tok::Str { .. }) {
                            return Err(self.unexpected("a visibility string"));
                        }
                        let visibility = self.adjacent_string_bytes(None)?;
                        self.expect(")")?;
                        let visibility = match &visibility[..] {
                            b"default" => Visibility::Default,
                            b"hidden" => Visibility::Hidden,
                            b"internal" => Visibility::Internal,
                            _ => {
                                return Err(Error::new(
                                    loc,
                                    "non-default visibility is supported only as \"hidden\" or \"internal\"",
                                ));
                            }
                        };
                        attrs.symbol.set_visibility(visibility, loc);
                    }
                    "vector_size" => {
                        self.expect("(")?;
                        let n = self.const_int()?.to_i64().unwrap_or(0);
                        self.expect(")")?;
                        if !matches!(n, 8 | 16 | 32 | 64) {
                            return Err(Error::new(
                                loc,
                                "vector_size supports only 8-, 16-, 32- and 64-byte vectors",
                            ));
                        }
                        attrs.vector_size = Some((n as u64, loc));
                    }
                    "mode" => {
                        self.expect("(")?;
                        let name = self.ident()?;
                        let mode = match name.trim_matches('_') {
                            "QI" | "byte" => TypeMode::Integer(1),
                            "HI" => TypeMode::Integer(2),
                            "SI" => TypeMode::Integer(4),
                            "DI" => TypeMode::Integer(8),
                            "word" | "pointer" => TypeMode::Integer(self.c_layout.pointer_bytes()),
                            "TI" => TypeMode::Integer(16),
                            "TC" => TypeMode::ComplexBinary128,
                            _ => {
                                return Err(Error::new(
                                    loc,
                                    format!("unsupported integer mode `{name}`"),
                                ));
                            }
                        };
                        self.expect(")")?;
                        if attrs.mode.is_some_and(|(old, _)| old != mode) {
                            return Err(Error::new(loc, "conflicting mode attributes"));
                        }
                        attrs.mode = Some((mode, loc));
                    }
                    "aligned" if self.eat("(") => {
                        let n = self.alignment_constant(false)?;
                        attrs.aligned = Some(attrs.aligned.unwrap_or(1).max(n));
                        self.expect(")")?;
                    }
                    "aligned" => attrs.aligned = Some(16),
                    // Other weak spellings/contracts cannot silently become strong.
                    name if name.starts_with("weak") => {
                        return Err(unsupported_attribute(loc, name));
                    }
                    "returns_twice"
                    | "noreturn"
                    | "keel_noninterposable"
                    | "always_inline"
                    | "noinline"
                    | "nothrow" => {
                        // These diagnostics point inside the rejected argument list.
                        if self.eat("(") {
                            return Err(self.unexpected("an attribute without arguments"));
                        }
                        match name {
                            "returns_twice" => attrs.returns_twice = true,
                            "noreturn" => attrs.noreturn = true,
                            "keel_noninterposable" => attrs.function_attrs.noninterposable = true,
                            "always_inline" => attrs.function_attrs.alwaysinline = true,
                            "noinline" => attrs.function_attrs.noinline = true,
                            _ => attrs.function_attrs.nounwind = true,
                        }
                    }
                    _ => {
                        attrs.packed |= name == "packed";
                        if self.eat("(") {
                            self.skip_parens()?;
                        }
                    }
                }
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            self.expect(")")?;
        }
        Ok(any)
    }

    /// Attributes without meaning where they are written.
    pub(super) fn ignored_attributes(&mut self) -> R<Attrs> {
        let mut attrs = Attrs::default();
        self.attributes(&mut attrs)?;
        if let Some(loc) = attrs
            .mode
            .map(|(_, loc)| loc)
            .or(attrs.vector_size.map(|(_, loc)| loc))
        {
            return Err(Error::new(
                loc,
                "type-changing attribute has no type subject",
            ));
        }
        attrs.no_symbol_attrs()?;
        Ok(attrs)
    }
}
