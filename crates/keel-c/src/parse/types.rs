//! Type specifiers, declarators, parameter lists, structs, unions, and enums.

use super::*;

impl<'a> Parser<'a> {
    // ---- types ----

    pub(super) fn check_nonstring(&self, ty: Ty<'a>, attrs: &Attrs, loc: Loc) -> R<()> {
        if !attrs.nonstring {
            return Ok(());
        }
        let element = match ty {
            Ty::Array(a) => Some(a.elem),
            Ty::Ptr(t) => Some(*t),
            _ => None,
        };
        if !matches!(
            element,
            Some(Ty::Int(
                IntKind::Char | IntKind::UPlainChar | IntKind::SChar | IntKind::UChar
            ))
        ) {
            return Err(Error::new(
                loc,
                "nonstring requires a character array or pointer declaration",
            ));
        }
        Ok(())
    }

    pub(super) fn alignment_constant(&mut self, allow_zero: bool) -> R<u64> {
        let loc = self.loc();
        let e = self.conditional()?;
        let Some(n) = crate::eval::eval_constant_with_layout(&e, false, self.c_layout)
            .and_then(crate::eval::Const::int)
        else {
            return Err(Error::new(loc, "alignment must be an integer constant"));
        };
        if !e.ty.is_integer()
            || n < 0
            || (n == 0 && !allow_zero)
            || (n != 0 && !(n as u64).is_power_of_two())
        {
            return Err(Error::new(loc, "alignment must be a power of two"));
        }
        if n > i64::from(keel_ir::MAX_DATA_ALIGN) {
            return Err(Error::new(
                loc,
                format!(
                    "alignment above {} is not supported",
                    keel_ir::MAX_DATA_ALIGN
                ),
            ));
        }
        Ok(n as u64)
    }

    pub(super) fn decl_spec(&mut self) -> R<DeclSpec<'a>> {
        const VOID: u32 = 1;
        const BOOL: u32 = 1 << 2;
        const CHAR: u32 = 1 << 4;
        const SHORT: u32 = 1 << 6;
        const INT: u32 = 1 << 8;
        const LONG: u32 = 1 << 10;
        const FLOAT: u32 = 1 << 12;
        const DOUBLE: u32 = 1 << 14;
        const OTHER: u32 = 1 << 16;
        const SIGNED: u32 = 1 << 17;
        const UNSIGNED: u32 = 1 << 18;
        const INT128: u32 = 1 << 19;
        const HALF: u32 = 1 << 20;
        const AUTO: u32 = 1 << 21;

        let loc = self.loc();
        let mut spec = DeclSpec {
            ty: Ty::Int(IntKind::Int),
            sugar: Sugar::Plain,
            infer: false,
            implicit_int: false,
            untagged_record: false,
            storage: Storage::None,
            auto_storage: false,
            register_storage: false,
            is_const: false,
            is_volatile: false,
            inline: false,
            thread_local: false,
            attrs: Attrs::default(),
        };
        let mut counter = 0u32;
        let mut other: Option<Ty<'a>> = None;
        let mut is_atomic = false;
        let mut is_restrict = false;
        let mut is_complex = false;
        while let Tok::Ident(word) = self.peek() {
            let storage = match word {
                "typedef" => Some(Storage::Typedef),
                "extern" => Some(Storage::Extern),
                "static" => Some(Storage::Static),
                "auto" | "register" => Some(Storage::None),
                _ => None,
            };
            if let Some(s) = storage {
                if (word == "register" && spec.storage != Storage::None)
                    || (spec.register_storage && s != Storage::None)
                {
                    return Err(Error::new(
                        loc,
                        "register cannot be combined with another storage class",
                    ));
                }
                self.advance();
                spec.storage = s;
                spec.auto_storage |= word == "auto";
                spec.register_storage |= word == "register";
                continue;
            }
            match word {
                "const" | "__const" => spec.is_const = true,
                "volatile" | "__volatile" | "__volatile__" => spec.is_volatile = true,
                "inline" | "__inline" | "__inline__" => spec.inline = true,
                "_Thread_local" | "__thread" => spec.thread_local = true,
                "_Noreturn" => spec.attrs.noreturn = true,
                "restrict" | "__restrict" | "__restrict__" => is_restrict = true,
                w if IGNORED_QUALIFIERS.contains(&w) => {}
                "_Atomic" if !matches!(self.peek_at(1), Tok::Punct("(")) => is_atomic = true,
                "_Complex" => is_complex = true,
                "__attribute__" | "__attribute" => {
                    self.attributes(&mut spec.attrs)?;
                    continue;
                }
                "_Alignas" => {
                    self.advance();
                    self.expect("(")?;
                    let n = if self.is_typename() {
                        let (ty, sugar) = self.type_name_sugar()?;
                        self.type_alignment(&ty, &sugar)
                    } else {
                        self.alignment_constant(true)?
                    };
                    self.expect(")")?;
                    spec.attrs.alignas = Some(spec.attrs.alignas.unwrap_or(0).max(n));
                    continue;
                }
                _ => {
                    // A type specifier. A typedef name only counts if no
                    // other type specifier came before it (`T x` vs a
                    // redeclaration `int T`).
                    let ty = match word {
                        "struct" | "union" => {
                            self.advance();
                            let ty = self.nested(BRACKET, |p| p.struct_spec(word == "union"))?;
                            spec.untagged_record = matches!(ty, Ty::Struct(id)
                                if self.structs[id].tag.is_none());
                            Some(ty)
                        }
                        "enum" => {
                            self.advance();
                            let (ty, sugar) = self.enum_spec()?;
                            spec.sugar = sugar;
                            Some(ty)
                        }
                        "_Atomic" => {
                            self.advance();
                            self.expect("(")?;
                            let (ty, sugar) = self.type_name_sugar()?;
                            spec.sugar = sugar;
                            self.expect(")")?;
                            Some(self.atomic_type(ty, loc)?)
                        }
                        "typeof" | "__typeof__" | "__typeof" => {
                            self.advance();
                            self.expect("(")?;
                            let (ty, sugar) = if self.is_typename() {
                                self.type_name_sugar()?
                            } else {
                                let e = self.expr()?;
                                (e.ty, e.sugar)
                            };
                            if ty.variably_modified() {
                                return Err(Error::new(
                                    loc,
                                    "typeof of a variably modified type is not supported yet",
                                ));
                            }
                            spec.sugar = sugar;
                            self.expect(")")?;
                            Some(ty)
                        }
                        "__builtin_va_list" => {
                            if self.profile().is_native() {
                                self.require_native_layout(loc, "va_list")?;
                            }
                            self.advance();
                            Some(self.va_list())
                        }
                        "__SVFloat32_t" | "__SVFloat64_t" | "__SVBool_t"
                            if self.profile().is_aarch64_linux() =>
                        {
                            self.advance();
                            let name = match word {
                                "__SVFloat32_t" => "__SVFloat32_t",
                                "__SVFloat64_t" => "__SVFloat64_t",
                                _ => "__SVBool_t",
                            };
                            Some(Ty::Opaque(self.arena.alloc(OpaqueTy {
                                name,
                                size: 0,
                                align: 1,
                            })))
                        }
                        "__float128" => {
                            self.advance();
                            Some(BINARY128)
                        }
                        "__int128_t" => {
                            self.advance();
                            Some(Ty::Int(IntKind::Int128))
                        }
                        "__uint128_t" => {
                            self.advance();
                            Some(Ty::Int(IntKind::UInt128))
                        }
                        _ if counter == 0 && other.is_none() => {
                            if let Some(Sym::Typedef(i)) = self.lookup(word) {
                                let i = *i;
                                if let Some(typedefs) = &mut self.unused_typedefs {
                                    typedefs.reference(i);
                                }
                                self.advance();
                                spec.sugar = Sugar::Typedef(i);
                                Some(self.typedefs[i].ty)
                            } else if word == "_Float32" && self.lookup(word).is_none() {
                                // glibc's Clang path can typedef this spelling to
                                // float. GCC's builtin is a distinct type; do not
                                // accept it via implicit int or invent an alias.
                                return Err(Error::new(
                                    self.loc(),
                                    "unsupported extended floating type `_Float32`",
                                ));
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    if let Some(ty) = ty {
                        if counter != 0 || other.is_some() {
                            return Err(Error::new(loc, "two types in one declaration"));
                        }
                        other = Some(ty);
                        counter += OTHER;
                        continue;
                    }
                    let bit = match word {
                        "void" => VOID,
                        "_Bool" => BOOL,
                        "char" => CHAR,
                        "short" => SHORT,
                        "int" => INT,
                        "long" => LONG,
                        "float" => FLOAT,
                        "double" => DOUBLE,
                        "signed" | "__signed" | "__signed__" => SIGNED,
                        "unsigned" => UNSIGNED,
                        "__int128" => INT128,
                        "_Float16" => HALF,
                        "__auto_type" => AUTO,
                        _ => break,
                    };
                    if other.is_some() {
                        return Err(Error::new(loc, "two types in one declaration"));
                    }
                    if matches!(bit, SIGNED | UNSIGNED) {
                        // As in GCC and Clang, a repetition has no effect.
                        counter |= bit;
                    } else if counter & bit == 0 || (bit == LONG && counter & (2 * LONG) == 0) {
                        counter += bit;
                    } else {
                        return Err(Error::new(loc, "invalid combination of type specifiers"));
                    }
                }
            }
            self.advance();
        }
        use IntKind::*;
        spec.infer = counter == AUTO;
        spec.implicit_int = counter == 0;
        if spec.implicit_int && self.language.error_implicit_int {
            return Err(Error::new(
                loc,
                "declaration requires a type specifier [-Wimplicit-int]",
            ));
        }
        spec.ty = match counter {
            AUTO => Ty::Int(Int), // Replaced after parsing the initializer.
            OTHER => other.unwrap(),
            0 => {
                if spec.storage == Storage::None && !spec.is_const && !spec.inline {
                    return Err(self.unexpected("a type"));
                }
                if self.language.warn_implicit_int {
                    self.warnings.push(Error::new(
                        loc,
                        "declaration defaults to int [-Wimplicit-int]",
                    ));
                }
                Ty::Int(Int)
            }
            VOID => Ty::Void,
            BOOL => Ty::Int(Bool),
            CHAR => self.plain_char(),
            c if c == SIGNED + CHAR => Ty::Int(SChar),
            c if c == UNSIGNED + CHAR => Ty::Int(UChar),
            c if c == SHORT
                || c == SHORT + INT
                || c == SIGNED + SHORT
                || c == SIGNED + SHORT + INT =>
            {
                Ty::Int(Short)
            }
            c if c == UNSIGNED + SHORT || c == UNSIGNED + SHORT + INT => Ty::Int(UShort),
            INT | SIGNED => Ty::Int(Int),
            c if c == SIGNED + INT => Ty::Int(Int),
            UNSIGNED => Ty::Int(UInt),
            c if c == UNSIGNED + INT => Ty::Int(UInt),
            c if c == LONG || c == LONG + INT || c == SIGNED + LONG || c == SIGNED + LONG + INT => {
                Ty::Int(Long)
            }
            c if c == UNSIGNED + LONG || c == UNSIGNED + LONG + INT => Ty::Int(ULong),
            c if c == 2 * LONG
                || c == 2 * LONG + INT
                || c == SIGNED + 2 * LONG
                || c == SIGNED + 2 * LONG + INT =>
            {
                Ty::Int(LLong)
            }
            c if c == UNSIGNED + 2 * LONG || c == UNSIGNED + 2 * LONG + INT => Ty::Int(ULLong),
            c if c == INT128 || c == SIGNED + INT128 => Ty::Int(Int128),
            c if c == UNSIGNED + INT128 => Ty::Int(UInt128),
            FLOAT => Ty::Float,
            DOUBLE => Ty::Double,
            // On x86-64 Linux it is the x87 80-bit format, which keel does
            // not have: its values are refused rather than miscompiled.
            c if c == LONG + DOUBLE => {
                let profile = self.profile();
                if profile.is_native() {
                    self.require_native_layout(loc, "long double declarations")?;
                }
                if profile.long_double_is_double() {
                    Ty::LongDouble
                } else {
                    Ty::Opaque(&OpaqueTy {
                        name: "long double",
                        size: 16,
                        align: 16,
                    })
                }
            }
            HALF => Ty::Half,
            _ => return Err(Error::new(loc, "invalid combination of type specifiers")),
        };
        if is_complex {
            if spec.infer {
                return Err(Error::new(
                    loc,
                    "`__auto_type` cannot be combined with `_Complex`",
                ));
            }
            if matches!(spec.ty, Ty::Float | Ty::Double) && counter != LONG + DOUBLE {
                spec.ty = Ty::Complex(self.type_ref(spec.ty));
            } else if counter == LONG + DOUBLE {
                let size = 2 * Types::new(&self.structs, self.c_layout).size(&spec.ty);
                let align = Types::new(&self.structs, self.c_layout).align(&spec.ty);
                spec.ty = Ty::Opaque(self.arena.alloc(OpaqueTy {
                    name: "_Complex long double",
                    size,
                    align,
                }));
            } else {
                return Err(Error::new(
                    loc,
                    "_Complex requires float or double components",
                ));
            }
        }
        spec.ty = self.apply_type_attrs(spec.ty, &mut spec.attrs)?;
        if is_atomic {
            spec.ty = self.atomic_type(spec.ty, loc)?;
        }
        if is_restrict {
            spec.sugar = Sugar::Restrict(self.sugar_ref(spec.sugar));
        }
        if spec.is_volatile {
            spec.sugar = Sugar::Volatile(self.sugar_ref(spec.sugar));
        }
        if spec.is_const {
            spec.sugar = Sugar::Const(self.sugar_ref(spec.sugar));
        }
        Ok(spec)
    }

    /// Type-changing attributes are consumed once, before layout and compatibility.
    /// Preserve foreign function-pointer declarations without authorizing calls.
    fn microsoft_function_type(&mut self, ty: Ty<'a>) -> Option<Ty<'a>> {
        match ty {
            Ty::Func(function) => Some(Ty::Func(self.arena.alloc(FuncTy {
                microsoft_x64: true,
                ..*function
            }))),
            Ty::Ptr(inner) => {
                let annotated = self.microsoft_function_type(*inner)?;
                Some(self.ptr_type(annotated))
            }
            Ty::Array(array) => {
                let elem = self.microsoft_function_type(array.elem)?;
                Some(self.type_nodes.array(elem, array.len, array.vla))
            }
            _ => None,
        }
    }

    pub(super) fn apply_type_attrs(&mut self, ty: Ty<'a>, attrs: &mut Attrs) -> R<Ty<'a>> {
        let mut ty = ty;
        if let Some(loc) = attrs.designated_init.take()
            && self.language.error_designated_init
        {
            match ty {
                Ty::Struct(id) if !self.structs[id].is_union => {
                    self.structs[id].designated_init = true;
                }
                _ => return Err(Error::new(loc, "designated_init requires a struct type")),
            }
        }
        if attrs.microsoft_x64.is_some()
            && let Some(annotated) = self.microsoft_function_type(ty)
        {
            ty = annotated;
            attrs.microsoft_x64 = None;
        }
        if let Some(loc) = attrs.transparent_union.take() {
            self.require_native_layout(loc, "transparent unions")?;
            let Ty::Struct(id) = ty else {
                return Err(Error::new(loc, "transparent_union requires a union type"));
            };
            let def = &self.structs[id];
            if !def.is_union
                || !def.complete
                || def.members.is_empty()
                || def.size != 8
                || def.align != 8
                || def
                    .members
                    .iter()
                    .any(|m| !m.ty.is_ptr() || m.bits.is_some())
            {
                return Err(Error::new(
                    loc,
                    "transparent_union requires a complete naturally aligned pointer-only union",
                ));
            }
            self.structs[id].transparent_union = true;
        }
        if let Some((mode, loc)) = attrs.mode.take() {
            match mode {
                TypeMode::ComplexBinary128 => {
                    self.require_native_layout(loc, "TC mode")?;
                    if !self.profile().is_x86_64() {
                        return Err(Error::new(
                            loc,
                            "TC mode declaration layout requires x86-64 Linux",
                        ));
                    }
                    if !matches!(ty, Ty::Complex(_))
                        && ty != COMPLEX_BINARY128
                        && !matches!(ty, Ty::Opaque(o) if o.name == "_Complex long double")
                    {
                        return Err(Error::new(
                            loc,
                            "TC mode requires a complex floating base type",
                        ));
                    }
                    ty = COMPLEX_BINARY128;
                }
                TypeMode::Integer(bytes) => {
                    let Ty::Int(kind) = ty else {
                        return Err(Error::new(
                            loc,
                            "integer mode requires an integer base type",
                        ));
                    };
                    if kind == IntKind::Bool {
                        return Err(Error::new(loc, "integer mode does not support _Bool"));
                    }
                    let signed = match bytes {
                        1 => IntKind::SChar,
                        2 => IntKind::Short,
                        4 => IntKind::Int,
                        8 if IntKind::Long.size_with_layout(self.c_layout) == 8 => IntKind::Long,
                        8 => IntKind::LLong,
                        _ => IntKind::Int128,
                    };
                    ty = Ty::Int(if kind.signed() {
                        signed
                    } else {
                        signed.to_unsigned()
                    });
                }
            }
        }
        if let Some((bytes, loc)) = attrs.vector_size.take() {
            ty = self.vector_type(ty, bytes, loc)?;
        }
        Ok(ty)
    }

    fn vector_type(&mut self, ty: Ty<'a>, bytes: u64, loc: Loc) -> R<Ty<'a>> {
        self.require_native_layout(loc, "C vector types")?;
        // Declaration-specifier attributes have already changed the base type.
        // A final declarator attribute requires a scalar subject, like Clang.
        if bytes >= 32 && !self.profile().supports_wide_vectors() {
            return Err(Error::new(loc, "wide C vectors require the x86-64 target"));
        }
        match ty {
            Ty::Int(IntKind::Bool | IntKind::Int128 | IntKind::UInt128) => {
                Err(Error::new(loc, "unsupported vector_size element type"))
            }
            t if t.is_integer() || t.is_real_float() => {
                let shape = keel_ir::VectorType::for_lane(t.ir(), bytes as u32)
                    .ok_or_else(|| Error::new(loc, "unsupported vector_size element type"))?;
                Ok(Ty::Vector(self.type_ref(t), shape))
            }
            _ => Err(Error::new(
                loc,
                "vector_size requires a supported scalar element type",
            )),
        }
    }

    pub(crate) fn vm_bound_mark(&self) -> usize {
        self.fs.as_ref().map_or(0, |fs| fs.vla_bounds.len())
    }

    pub(crate) fn take_vm_bounds(&mut self, mark: usize) -> Vec<(LocalId, Expr<'a>)> {
        self.fs
            .as_mut()
            .map_or_else(Vec::new, |fs| fs.vla_bounds.split_off(mark))
    }

    /// A type name, as in casts and `sizeof`: specifiers and an abstract
    /// declarator.
    pub(crate) fn type_name(&mut self) -> R<Ty<'a>> {
        Ok(self.type_name_sugar()?.0)
    }

    pub(crate) fn type_name_sugar(&mut self) -> R<(Ty<'a>, Sugar<'a>)> {
        self.type_name_sugar_mode(false)
    }

    pub(crate) fn type_name_sugar_mode(&mut self, runtime: bool) -> R<(Ty<'a>, Sugar<'a>)> {
        let spec = self.decl_spec()?;
        if spec.infer {
            return Err(Error::new(
                self.loc(),
                "`__auto_type` is only allowed in variable declarations",
            ));
        }
        let outer = self.vla_allowed;
        self.vla_allowed = runtime && self.fs.is_some() && !self.in_parameter_list;
        let result = self.declarator_sugar(spec.ty, spec.sugar, false);
        self.vla_allowed = outer;
        let d = result?;
        if !runtime && d.ty.variably_modified() {
            return Err(Error::new(
                self.loc(),
                "variably modified type in this type-name context is not supported yet",
            ));
        }
        spec.attrs.no_symbol_attrs()?;
        d.attrs.no_symbol_attrs()?;
        if spec.attrs.nonstring || d.attrs.nonstring {
            return Err(Error::new(
                self.loc(),
                "nonstring cannot annotate a type name",
            ));
        }
        if spec.attrs.alignment().is_some()
            || d.attrs.alignment().is_some()
            || spec.attrs.alignas.is_some()
            || d.attrs.alignas.is_some()
        {
            return Err(Error::new(
                self.loc(),
                "alignment attributes on type names are not supported",
            ));
        }
        let mut attrs = d.attrs;
        Ok((self.apply_type_attrs(d.ty, &mut attrs)?, d.sugar))
    }

    /// `_Atomic(ty)`, with native-width scalar representations.
    pub(super) fn atomic_type(&mut self, ty: Ty<'a>, loc: Loc) -> R<Ty<'a>> {
        if ty.variably_modified() {
            return Err(Error::new(
                loc,
                "atomic variably modified pointers are not supported yet",
            ));
        }
        match ty {
            Ty::Atomic(_) => Ok(ty),
            ty if (ty.is_integer() || ty.is_ptr() || ty.is_real_float())
                && self
                    .types()
                    .atomic_size(&ty, self.types().align(&ty))
                    .is_some() =>
            {
                Ok(Ty::Atomic(self.type_ref(ty)))
            }
            _ => {
                let wide = ty
                    .is_integer()
                    .then(|| self.wide_atomic_error(&ty, self.types().align(&ty), loc));
                Err(wide.flatten().unwrap_or_else(|| {
                    Error::new(
                        loc,
                        "`_Atomic` requires a supported 1/2/4/8/16-byte integer, pointer, \
                         float or double",
                    )
                }))
            }
        }
    }

    /// Pointer qualifiers after a `*`. Returns (const, volatile, atomic, restrict).
    fn qualifiers(&mut self, attrs: &mut Attrs) -> R<TypeQualifiers> {
        let (mut c, mut v, mut a, mut r) = (false, false, false, false);
        loop {
            match self.peek() {
                Tok::Ident("_Atomic") => a = true,
                Tok::Ident("restrict" | "__restrict" | "__restrict__") => r = true,
                Tok::Ident(w) if w == "const" || w == "__const" => c = true,
                Tok::Ident(w) if w == "volatile" || w == "__volatile__" || w == "__volatile" => {
                    v = true
                }
                Tok::Ident(w) if IGNORED_QUALIFIERS.contains(&w) => {}
                Tok::Ident(w) if w == "__attribute__" || w == "__attribute" => {
                    self.attributes(attrs)?;
                    continue;
                }
                _ => return Ok((c, v, a, r)),
            }
            self.advance();
        }
    }

    /// A declarator applied to the specifiers' type and its sugar. Without
    /// `named`, as in a parameter or a type name, it may be abstract.
    pub(super) fn declarator_sugar(
        &mut self,
        ty: Ty<'a>,
        sugar: Sugar<'a>,
        named: bool,
    ) -> R<Declarator<'a>> {
        let mut d = self.declarator_layer(ty, sugar, named, None)?;
        // Declaration attributes belong to the final named function, regardless
        // of the intervening pointer/array/function layers. Do not decide this
        // while composing those layers. Pointer objects, typedefs and parameters
        // do not acquire indirect-call contracts.
        if !matches!(d.ty, Ty::Func(_)) {
            d.attrs.returns_twice = false;
            d.attrs.function_attrs = Sparse::default();
        }
        Ok(d)
    }

    fn declarator_layer(
        &mut self,
        mut ty: Ty<'a>,
        mut sugar: Sugar<'a>,
        named: bool,
        inherited_owner: Option<&'a FuncTy<'a>>,
    ) -> R<Declarator<'a>> {
        // Only functions constructed by enclosing declarator layers supply
        // inherited ownership. A typedef's hidden function is not that layer.
        let ambiguous_base = inherited_owner.is_none()
            && !matches!(ty, Ty::Func(_))
            && Self::contract_owner(&ty).is_some();
        let (mut is_const, mut is_volatile) = (false, false);
        let mut attrs = Attrs::default();
        self.attributes(&mut attrs)?;
        // `^` is a block pointer (Apple's closures, in headers when
        // `__BLOCKS__` is defined); as a value it is just a pointer.
        while self.eat("*") || self.eat("^") {
            let loc = self.loc();
            ty = self.ptr_type(ty);
            sugar = self.wrap_sugar(sugar, Sugar::Ptr);
            let (is_atomic, is_restrict);
            (is_const, is_volatile, is_atomic, is_restrict) = self.qualifiers(&mut attrs)?;
            if is_atomic {
                ty = self.atomic_type(ty, loc)?;
            }
            if is_restrict {
                sugar = Sugar::Restrict(self.sugar_ref(sugar));
            }
            if is_volatile {
                sugar = Sugar::Volatile(self.sugar_ref(sugar));
            }
            if is_const {
                sugar = Sugar::Const(self.sugar_ref(sugar));
            }
        }
        self.attributes(&mut attrs)?;
        if ambiguous_base
            && (attrs.returns_twice
                || attrs.noreturn
                || *attrs.function_attrs != keel_ir::FunctionAttrs::default())
        {
            return Err(Error::new(
                self.loc(),
                "ambiguous function attribute ownership through a function-pointer typedef; use declaration-specifier or final named-declarator attributes",
            ));
        }
        if self.is("(") && (named || self.nested_declarator_follows()) {
            // `(*name)[3]`: the suffix after the parentheses applies first,
            // so skip the inner declarator, read the suffix, and come back.
            self.advance();
            let start = self.pos;
            self.pinned += 1;
            self.skip_parens()?;
            let (ty, sugar) = self.type_suffix(ty, sugar, &mut attrs)?;
            // The current layer's attributes retain their incoming owner.
            // A newly constructed suffix becomes the incoming owner for the
            // nested layer, which may carry separate named-function promises.
            let nested_owner = Self::named_contract_owner(&ty).or(inherited_owner);
            let owner = inherited_owner.or_else(|| Self::named_contract_owner(&ty));
            let end = self.pos;
            self.pos = start;
            let mut d = self.nested(BRACKET, |p| {
                p.declarator_layer(ty, sugar, named, nested_owner)
            })?;
            // A purely grouping layer constructs no function of its own;
            // its attributes follow the nested declarator's owner instead.
            let owner = owner.or_else(|| Self::named_contract_owner(&d.ty));
            Self::merge_declarator_attrs(&mut d.attrs, attrs, owner, &d.ty);
            self.expect(")")?;
            self.pos = end;
            self.pinned -= 1;
            return Ok(d);
        }
        let name = match self.peek() {
            Tok::Ident(s) if !is_keyword(s) => {
                let loc = self.loc();
                self.advance();
                Some((s, loc))
            }
            _ => None,
        };
        let (ty, sugar) = self.type_suffix(ty, sugar, &mut attrs)?;
        let owner = inherited_owner.or_else(|| Self::named_contract_owner(&ty));
        let named_attrs = Self::layer_attrs(attrs, owner, &ty);
        if !matches!(ty.unatomic(), Ty::Ptr(_)) {
            // Qualifiers apply to the pointer only when it is the object.
            is_const = false;
            is_volatile = false;
        }
        Ok(Declarator {
            name,
            ty,
            sugar,
            is_const,
            is_volatile,
            attrs: named_attrs,
        })
    }

    /// For the supported function-type promise `noreturn`, a declarator layer
    /// inherits the function constructed by its enclosing
    /// layer, or otherwise owns the function constructed by its own suffix (or nested
    /// declarator when this is a purely grouping layer). Parentheses apply
    /// that suffix before parsing the nested layer. Thus `* attr h(void)` owns
    /// h when returning a scalar pointer, but owns the returned function in
    /// `(* attr h(void))(void)`. Node identity (not ABI equality) distinguishes
    /// those functions through arbitrary parenthesized composition.
    fn named_contract_owner(ty: &Ty<'a>) -> Option<&'a FuncTy<'a>> {
        match *ty {
            Ty::Func(f) => Some(f),
            _ => None,
        }
    }

    fn contract_owner(ty: &Ty<'a>) -> Option<&'a FuncTy<'a>> {
        match *ty {
            Ty::Func(f) => Some(f),
            Ty::Ptr(t) | Ty::Atomic(t) => Self::contract_owner(t),
            Ty::Array(a) => Self::contract_owner(&a.elem),
            _ => None,
        }
    }

    fn merge_declarator_attrs(
        named: &mut Attrs,
        layer: Attrs,
        owner: Option<&'a FuncTy<'a>>,
        declared: &Ty<'a>,
    ) {
        named.merge(Self::layer_attrs(layer, owner, declared));
    }

    /// A layer's attributes as the declarator `declared` receives them.
    fn layer_attrs(mut layer: Attrs, owner: Option<&'a FuncTy<'a>>, declared: &Ty<'a>) -> Attrs {
        // GNU noreturn can qualify a function type, including the returned
        // function of a factory. Only that promise uses function-node identity.
        // Policies, returns_twice and nothrow are declaration attributes here:
        // keep them until the complete declarator identifies the named subject.
        // Layout attributes merge independently of either contract category.
        let is_named =
            matches!((owner, declared), (Some(owner), Ty::Func(f)) if std::ptr::eq(owner, *f));
        if !is_named {
            layer.noreturn = false;
        }
        layer
    }

    /// After `(` in a declarator that may be abstract: a nested declarator, or
    /// parameters?
    fn nested_declarator_follows(&self) -> bool {
        match self.peek_at(1) {
            Tok::Punct("*") | Tok::Punct("(") | Tok::Punct("[") | Tok::Punct("^") => true,
            Tok::Ident(s) => !is_type_keyword(s) && !self.is_typedef(s) || s == "__attribute__",
            _ => false,
        }
    }

    fn type_suffix(
        &mut self,
        ty: Ty<'a>,
        sugar: Sugar<'a>,
        attrs: &mut Attrs,
    ) -> R<(Ty<'a>, Sugar<'a>)> {
        if self.eat("(") {
            let outer = self.vla_allowed;
            self.vla_allowed = true;
            let outer_parameter = self.in_parameter_list;
            self.in_parameter_list = true;
            let result = self.params(ty);
            self.in_parameter_list = outer_parameter;
            self.vla_allowed = outer;
            return Ok((Ty::Func(result?), self.wrap_sugar(sugar, Sugar::Func)));
        }
        if self.eat("[") {
            let mut array_attrs = Attrs::default();
            let mut has_static = self.eat("static");
            let quals = self.qualifiers(&mut array_attrs)?;
            if self.eat("static") {
                if has_static {
                    return Err(Error::new(self.loc(), "duplicate static array modifier"));
                }
                has_static = true;
            }
            if (has_static || quals != (false, false, false, false)) && !self.in_parameter_list {
                return Err(Error::new(
                    self.loc(),
                    "array static and qualifiers require a parameter",
                ));
            }
            if quals.2 {
                return Err(Error::new(
                    self.loc(),
                    "atomic array parameter qualification is not supported",
                ));
            }
            array_attrs.no_symbol_attrs()?;
            array_attrs.no_type_attrs()?;
            if array_attrs.alignment().is_some() || array_attrs.alignas.is_some() {
                return Err(Error::new(
                    self.loc(),
                    "alignment attributes in array declarators are not supported",
                ));
            }
            // Attributes in an already supported array suffix are still part
            // of this declarator, not the element type or an enclosing parameter.
            attrs.merge(Attrs {
                returns_twice: array_attrs.returns_twice,
                noreturn: array_attrs.noreturn,
                function_attrs: array_attrs.function_attrs,
                ..Default::default()
            });
            let loc = self.loc();
            let mut vla = None;
            let len = if self.is("]") {
                None
            } else if self.is("*") && matches!(self.peek_at(1), Tok::Punct("]")) {
                if !self.in_parameter_list || has_static {
                    return Err(Error::new(
                        loc,
                        "VLA star bounds require a prototype parameter without static",
                    ));
                }
                self.advance();
                self.parameter_star = true;
                // A disposable capture identity lets nested star dimensions
                // participate in completeness checks, without an expression.
                let name = self.unique_name(".prototype.star");
                vla = Some(self.new_local(name, ULONG, Sugar::Plain, false));
                None
            } else {
                let e = self.assign()?;
                if !e.ty.is_integer() {
                    return Err(Error::new(loc, "array bound must have integer type"));
                }
                // General constant folding can discard comma operands. Bounds
                // must retain runtime side effects even if the result is known.
                match crate::eval::eval_constant_with_layout(&e, false, self.c_layout) {
                    Some(crate::eval::Const::Int(n)) if n.is_negative() => {
                        return Err(Error::new(loc, "array size is negative"));
                    }
                    Some(crate::eval::Const::Int(n)) => Some(
                        n.to_u64()
                            .ok_or_else(|| Error::new(loc, "array is too large"))?,
                    ),
                    _ => {
                        if !self.vla_allowed || self.fs.is_none() {
                            return Err(Error::new(
                                loc,
                                "runtime array bounds require a supported block declaration, parameter or type name",
                            ));
                        }
                        let e = self.cast(e, ULONG);
                        let name = self.unique_name(".vla.length");
                        let id = self.new_local(name, ULONG, Sugar::Plain, false);
                        self.fs.as_mut().unwrap().vla_bounds.push((id, e));
                        self.fs.as_mut().unwrap().has_vm = true;
                        vla = Some(id);
                        None
                    }
                }
            };
            if has_static && len.is_none() && vla.is_none() {
                return Err(Error::new(loc, "static array parameter requires a bound"));
            }
            if self.language.warn_vla && vla.is_some() {
                self.warnings
                    .push(Error::new(loc, "variable length array [-Wvla]"));
            }
            self.expect("]")?;
            let (elem, sugar) = self.type_suffix(ty, sugar, attrs)?;
            if !self.complete_vm_element(&elem) {
                let message = if vla.is_some() || elem.runtime_sized() {
                    "variable-length array element type must be a complete object type"
                } else {
                    "array element type must be a complete object type"
                };
                return Err(Error::new(loc, message));
            }
            // Bound each completed dimension before an enclosing dimension,
            // record layout or sizeof query can multiply through Types::size.
            if let Some(len) = len {
                self.checked_array_size(&elem, len, loc)?;
            }
            if !self
                .size_of(&elem)
                .is_multiple_of(self.type_alignment(&elem, &sugar))
            {
                return Err(Error::new(
                    self.loc(),
                    "array element size is not a multiple of its alignment",
                ));
            }
            let array = if has_static || quals != (false, false, false, false) {
                // Parameter-qualified arrays are matched by pointer identity against
                // the outermost declarator layer, so keep a distinct arena node.
                let array: &'a ArrayTy<'a> = self.arena.alloc(ArrayTy { elem, len, vla });
                self.parameter_arrays.push((array, quals));
                array
            } else {
                self.type_nodes.array_node(elem, len, vla)
            };
            return Ok((Ty::Array(array), self.wrap_sugar(sugar, Sugar::Array)));
        }
        Ok((ty, sugar))
    }

    /// A parameter list, after the `(`.
    fn params(&mut self, ret: Ty<'a>) -> R<&'a FuncTy<'a>> {
        let mut outer = self.fs.take();
        // Bounds can refer to the enclosing function's locals, so those of
        // the list follow them until it ends.
        let locals = outer
            .as_mut()
            .map_or_else(Vec::new, |fs| std::mem::take(&mut fs.locals));
        let outer_locals = locals.len();
        let nodes = self.nodes;
        // Prototype expressions never live in an ephemeral enclosing body arena.
        self.nodes = self.arena;
        self.fs = Some(FuncState {
            locals,
            unused_objects: self.language.unused.track_locals().then(Default::default),
            labels: Default::default(),
            loops: 0,
            vla_bounds: Vec::new(),
            has_vm: false,
            has_cleanup: false,
            cleanup_unsupported_exit: None,
            direct_calls: Vec::new(),
            scopes: Vec::new(),
            scope: None,
            static_locals: Vec::new(),
            label_addrs: Vec::new(),
            label_addr_numbers: HashMap::default(),
            ret,
            ret_enum: None,
            name: "",
            switches: Vec::new(),
            x86_features: outer.as_ref().and_then(|fs| fs.x86_features),
            x86_feature_error: None,
        });
        let arrays = std::mem::take(&mut self.parameter_arrays);
        let star = std::mem::replace(&mut self.parameter_star, false);
        self.push_scope();
        let mut parameters = Vec::new();
        let result = self.params_inner(ret, &mut parameters).and_then(|fty| {
            if fty.form == FunctionForm::OldStyleDefinition
                && (outer.is_some()
                    || !(self.is("{")
                        || self.is_typename()
                        || self.is(")")
                        || self.is("__attribute__")
                        || self.is("__attribute")))
            {
                Err(Error::new(
                    self.loc(),
                    "identifier list requires a function definition",
                ))
            } else {
                Ok(fty)
            }
        });
        let result = result.map(|fty| {
            let fty = &*self.arena.alloc(fty);
            if outer.is_none() {
                self.save_parameter_list(fty, parameters, self.parameter_star);
            }
            fty
        });
        if result.is_err() || outer.is_some() {
            self.pop_scope();
        }
        if let Some(outer) = &mut outer {
            outer.locals = self.fs.take().unwrap().locals;
            outer.locals.truncate(outer_locals);
        }
        self.parameter_arrays = arrays;
        self.parameter_star = star;
        self.fs = outer;
        self.nodes = nodes;
        result
    }

    /// Remove function-local bound identities from persistent ABI types.
    fn parameter_signature(&mut self, ty: Ty<'a>) -> Ty<'a> {
        match ty {
            Ty::Array(a) => {
                let elem = self.parameter_signature(a.elem);
                self.type_nodes.array(elem, a.len, None)
            }
            Ty::Ptr(t) => {
                let inner = self.parameter_signature(*t);
                self.ptr_type(inner)
            }
            _ => ty,
        }
    }

    /// Canonical qualifier identity for a function parameter. Typedefs and
    /// adjusted arrays retain their pointee qualifiers; only the parameter
    /// object's own qualifiers are ignored by C function compatibility.
    pub(crate) fn parameter_qualifiers(&self, mut ty: Ty<'a>, mut sugar: Sugar<'a>) -> &'a [u8] {
        let mut quals = SmallVec::<[u8; 4]>::new();
        loop {
            match ty {
                Ty::Ptr(t) => {
                    ty = *t;
                    sugar = sugar.pointee(&self.typedefs);
                }
                Ty::Array(a) => {
                    ty = a.elem;
                    sugar = sugar.array_element(&self.typedefs, self.arena);
                }
                _ => break,
            }
            quals.push(sugar.qualifier_bits(&self.typedefs));
        }
        self.arena.alloc_slice_copy(&quals)
    }

    pub(super) fn check_parameter_array(&self, ty: &Ty<'a>, loc: Loc) -> R<()> {
        if let Ty::Array(array) = ty
            && !self.complete_vm_element(&array.elem)
        {
            return Err(Error::new(
                loc,
                "parameter array element must be a complete object type",
            ));
        }
        Ok(())
    }

    pub(super) fn parameter_attrs(
        &mut self,
        mut attrs: Attrs,
        d: &mut Declarator<'a>,
        loc: Loc,
    ) -> R<Attrs> {
        attrs.merge(std::mem::take(&mut d.attrs));
        self.attributes(&mut attrs)?;
        d.ty = self.apply_type_attrs(d.ty, &mut attrs)?;
        attrs.no_symbol_attrs()?;
        if attrs.alignment().is_some() || attrs.alignas.is_some() {
            return Err(Error::new(
                loc,
                "alignment attributes on parameters are not supported",
            ));
        }
        Ok(attrs)
    }

    /// Array and function parameters are passed as pointers.
    pub(super) fn adjust_parameter(&mut self, ty: Ty<'a>, sugar: Sugar<'a>) -> (Ty<'a>, Sugar<'a>) {
        match ty {
            Ty::Array(array) => {
                let elem_sugar = self.array_element_sugar(sugar);
                (Ty::Ptr(&array.elem), Sugar::Ptr(self.sugar_ref(elem_sugar)))
            }
            Ty::Func(_) => (self.ptr_type(ty), self.wrap_sugar(sugar, Sugar::Ptr)),
            _ => (ty, sugar),
        }
    }

    fn params_inner(&mut self, ret: Ty<'a>, parameters: &mut Vec<Parameter<'a>>) -> R<FuncTy<'a>> {
        if ret.variably_modified() {
            return Err(Error::new(
                self.loc(),
                "variably modified function return types are not supported yet",
            ));
        }
        let mut fty = FuncTy {
            microsoft_x64: false,
            ret,
            params: &[],
            param_quals: &[],
            param_enums: &[],
            variadic: false,
            form: FunctionForm::Prototype,
        };
        let mut params = SmallVec::<[Ty<'a>; 4]>::new();
        let mut param_quals = SmallVec::<[&'a [u8]; 4]>::new();
        if self.language.error_strict_prototypes && (self.is(")") || !self.is_typename()) {
            return Err(Error::new(
                self.loc(),
                "function declaration requires a prototype [-Wstrict-prototypes]",
            ));
        }
        if self.eat(")") {
            fty.form = FunctionForm::Unspecified;
            return Ok(fty);
        }
        if self.is("void") && matches!(self.peek_at(1), Tok::Punct(")")) {
            self.advance();
            self.advance();
            return Ok(fty);
        }
        // A typedef-name starts a prototype, even if followed by a declaration
        // list. Never backtrack and reinterpret it as an identifier.
        if !self.is_typename() {
            fty.form = FunctionForm::OldStyleDefinition;
            loop {
                let loc = self.loc();
                if self.is_typename() {
                    return Err(Error::new(
                        loc,
                        "typedef-name or type in identifier-list parameters",
                    ));
                }
                let name = self.ident()?;
                if parameters.iter().any(|p| p.name == Some(name)) {
                    return Err(Error::new(loc, "duplicate parameter name"));
                }
                // The identifier list establishes order, not visibility. A
                // parameter enters scope only after its declaration's declarator.
                let fs = self.fs.as_mut().unwrap();
                let id = fs.locals.len();
                fs.locals.push(Local {
                    asm_register: None,
                    nonstring: false,
                    zero_init: false,
                    name,
                    ty: INT,
                    sugar: Sugar::Plain,
                    align: 4,
                    scope: fs.scope,
                    in_memory: false,
                    compound_literal: false,
                    cleanup: None,
                });
                parameters.push(Parameter {
                    name: Some(name),
                    id,
                    loc,
                });
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            return Ok(fty);
        }
        loop {
            if self.eat("...") {
                fty.variadic = true;
                break;
            }
            let loc = self.loc();
            if !self.is_typename() {
                return Err(Error::new(
                    loc,
                    "old-style parameter names cannot appear in a prototype parameter list",
                ));
            }
            let spec = self.decl_spec()?;
            if spec.infer {
                return Err(Error::new(loc, "`__auto_type` cannot declare a parameter"));
            }
            let mut d = self.declarator_sugar(spec.ty, spec.sugar, false)?;
            self.check_parameter_array(&d.ty, loc)?;
            let arrays = std::mem::take(&mut self.parameter_arrays);
            let mut array_quals = (false, false, false, false);
            for (array, quals) in arrays {
                if !matches!(d.ty, Ty::Array(a) if std::ptr::eq(a, array)) {
                    return Err(Error::new(
                        loc,
                        "static and qualifiers require the outermost parameter array",
                    ));
                }
                array_quals = quals;
            }
            if spec.storage != Storage::None
                || spec.thread_local
                || spec.auto_storage
                || spec.inline
            {
                return Err(Error::new(loc, "invalid parameter storage class"));
            }
            let attrs = self.parameter_attrs(spec.attrs, &mut d, loc)?;
            if d.ty == Ty::Void {
                if d.sugar.qualifier_bits(&self.typedefs) != 0 {
                    return Err(Error::new(
                        loc,
                        "void parameter must not have type qualifiers",
                    ));
                }
                if d.name.is_none() && params.is_empty() && self.eat(")") {
                    return Ok(fty);
                }
                return Err(Error::new(loc, "parameter cannot have void type"));
            }
            let (ty, mut sugar) = self.adjust_parameter(d.ty, d.sugar);
            if array_quals.0 {
                sugar = Sugar::Const(self.sugar_ref(sugar));
            }
            if array_quals.1 {
                sugar = Sugar::Volatile(self.sugar_ref(sugar));
            }
            if array_quals.3 {
                sugar = Sugar::Restrict(self.sugar_ref(sugar));
            }
            if let Some((name, _)) = d.name {
                let key = self.name_key(name);
                if self
                    .names
                    .get(&key)
                    .is_some_and(|b| b.last().unwrap().0 == self.scopes.len() - 1)
                {
                    return Err(Error::new(loc, "duplicate parameter name"));
                }
            }
            let name = d
                .name
                .map(|(n, _)| n)
                .unwrap_or_else(|| self.unique_name(".parameter"));
            self.check_nonstring(ty, &attrs, loc)?;
            let id = self.new_local(name, ty, sugar, array_quals.1);
            if let Some((_, loc)) = d.name {
                self.unused_local_declaration(id, loc, &attrs);
            }
            self.fs.as_mut().unwrap().locals[id].nonstring = attrs.nonstring;
            params.push(self.parameter_signature(ty));
            param_quals.push(self.parameter_qualifiers(ty, sugar));
            parameters.push(Parameter {
                name: d.name.map(|(n, _)| n),
                id,
                loc,
            });
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        if self.language.warn_enum_conversion {
            let locals = &self.fs.as_ref().unwrap().locals;
            fty.param_enums = self.arena.alloc_slice_fill_iter(
                parameters
                    .iter()
                    .map(|p| self.enum_identity(locals[p.id].sugar)),
            );
        }
        fty.params = self.arena.alloc_slice_copy(&params);
        fty.param_quals = self.arena.alloc_slice_copy(&param_quals);
        Ok(fty)
    }

    fn struct_spec(&mut self, is_union: bool) -> R<Ty<'a>> {
        let mut attrs = Attrs::default();
        self.attributes(&mut attrs)?;
        attrs.no_type_attrs()?;
        let loc = self.loc();
        let tag = match self.peek() {
            Tok::Ident(s) if !is_keyword(s) => {
                self.advance();
                Some(s)
            }
            _ => None,
        };
        let new_struct = |p: &mut Parser<'a>, tag: Option<&'a str>| {
            p.structs.push(StructDef {
                tag,
                is_union,
                align: 1,
                ..StructDef::default()
            });
            p.structs.len() - 1
        };
        let record_tag = |p: &Parser<'a>, tag: &str, id: Option<usize>| match id {
            None => Err(Error::new(loc, format!("`{tag}` is an enum"))),
            Some(id) if p.structs[id].is_union != is_union => {
                let kind = if is_union { "struct" } else { "union" };
                Err(Error::new(loc, format!("`{tag}` is a {kind}")))
            }
            Some(id) => Ok(id),
        };
        if !self.is("{") {
            let Some(tag) = tag else {
                return Err(Error::new(loc, "struct needs a tag or a body"));
            };
            // `struct S;` declares the tag in this scope.
            let depth = if self.is(";") { 1 } else { self.scopes.len() };
            let mut scopes = self.scopes.iter().rev().take(depth);
            if let Some(&id) = scopes.find_map(|s| s.tags.get(&tag)) {
                let id = record_tag(self, tag, id)?;
                return self.apply_type_attrs(Ty::Struct(id), &mut attrs);
            }
            let id = new_struct(self, Some(tag));
            self.scopes.last_mut().unwrap().tags.insert(tag, Some(id));
            attrs.no_symbol_attrs()?;
            attrs.no_type_attrs()?;
            return self.apply_type_attrs(Ty::Struct(id), &mut attrs);
        }
        let pack = self.lexer.pack_limit(self.toks[self.pos].pack);
        self.advance();
        let id = match &tag {
            Some(t) => match self.scopes.last().unwrap().tags.get(t) {
                Some(&id) => {
                    let id = record_tag(self, t, id)?;
                    if self.structs[id].complete {
                        return Err(Error::new(loc, format!("`{t}` is already defined")));
                    }
                    id
                }
                None => {
                    let id = new_struct(self, Some(*t));
                    self.scopes.last_mut().unwrap().tags.insert(*t, Some(id));
                    id
                }
            },
            None => new_struct(self, None),
        };
        let mut fields = Vec::new();
        while !self.eat("}") {
            if self.eat(";") {
                continue;
            }
            if self.static_assert()? {
                continue;
            }
            let floc = self.loc();
            let spec = self.decl_spec()?;
            if spec.infer {
                return Err(Error::new(
                    floc,
                    "`__auto_type` cannot declare a struct member",
                ));
            }
            if self.eat(";") {
                // An anonymous struct or union member, or only a type.
                spec.attrs.no_symbol_attrs()?;
                if spec.untagged_record {
                    self.object_alignment(&spec.ty, &spec.sugar, &spec.attrs, floc)?;
                    fields.push((
                        None,
                        spec.ty,
                        spec.sugar,
                        None,
                        spec.attrs.alignment(),
                        spec.attrs.packed,
                        false,
                    ));
                }
                continue;
            }
            loop {
                let mut member_attrs = spec.attrs.clone();
                let (name, mut ty, sugar) = if self.is(":") {
                    (None, spec.ty, spec.sugar)
                } else {
                    let outer = self.vla_allowed;
                    self.vla_allowed = false;
                    let result = self.declarator_sugar(spec.ty, spec.sugar, true);
                    self.vla_allowed = outer;
                    let d = result?;
                    member_attrs.merge(d.attrs);
                    (d.name.map(|(n, _)| n), d.ty, d.sugar)
                };
                if ty.variably_modified() {
                    return Err(Error::new(
                        floc,
                        "variably modified structure members are not supported",
                    ));
                }
                let width = if self.eat(":") {
                    let w = self.const_int()?.to_i64().unwrap_or(-1);
                    if !ty.is_integer() || !(0..=self.size_of(&ty) as i64 * 8).contains(&w) {
                        return Err(Error::new(floc, "invalid bit-field"));
                    }
                    if w == 0 && name.is_some() {
                        return Err(Error::new(floc, "a named bit-field cannot have no width"));
                    }
                    Some(w as u32)
                } else {
                    if self.incomplete(&ty) {
                        return Err(Error::new(floc, "member has an incomplete type"));
                    }
                    None
                };
                self.attributes(&mut member_attrs)?;
                ty = self.apply_type_attrs(ty, &mut member_attrs)?;
                // Clang and GCC make an enum without negative enumerators
                // unsigned. Ordinary enum objects are `int` here, but a
                // bit-field must hold every enumerator that fits its width.
                if width.is_some()
                    && ty == INT
                    && self.enum_identity(sugar).is_some_and(|id| {
                        let def = &self.enums[id];
                        !def.fixed && def.values.iter().all(|&(_, value)| value >= 0)
                    })
                {
                    ty = UINT;
                }
                if let Some(width) = width
                    && (!ty.is_integer() || u64::from(width) > self.size_of(&ty) * 8)
                {
                    return Err(Error::new(
                        floc,
                        "invalid bit-field after type-changing attribute",
                    ));
                }
                member_attrs.no_symbol_attrs()?;
                self.check_nonstring(ty, &member_attrs, floc)?;
                self.object_alignment(&ty, &sugar, &member_attrs, floc)?;
                if width.is_some() && member_attrs.alignas.is_some() {
                    return Err(Error::new(floc, "`_Alignas` cannot apply to a bit-field"));
                }
                fields.push((
                    name,
                    ty,
                    sugar,
                    width,
                    member_attrs.alignment(),
                    member_attrs.packed,
                    member_attrs.nonstring,
                ));
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(";")?;
        }
        self.attributes(&mut attrs)?;
        attrs.no_symbol_attrs()?;
        attrs.no_type_attrs()?;
        for field in &mut fields {
            field.5 |= attrs.packed;
        }
        if let [first @ .., _] = fields.as_slice()
            && !is_union
            && (first.iter()).any(|f| matches!(f.1, Ty::Array(a) if a.len.is_none()))
        {
            return Err(Error::new(
                loc,
                "a flexible array member must be the last member",
            ));
        }
        let (members, mut size, mut align) = layout_struct(
            &self.types(),
            &self.typedefs,
            is_union,
            fields,
            pack,
            self.profile().uses_aapcs64(),
        )
        .map_err(|message| Error::new(loc, message))?;
        align = align.max(attrs.aligned.unwrap_or(1));
        size = size
            .checked_next_multiple_of(align)
            .ok_or_else(|| Error::new(loc, "record size overflow"))?;
        let mut names = Vec::with_capacity(members.len());
        self.member_names(&members, &mut names);
        names.sort_unstable_by_key(|name| name.as_ptr());
        if let Some(pair) = names.windows(2).find(|p| std::ptr::eq(p[0], p[1])) {
            return Err(Error::new(loc, format!("duplicate member `{}`", pair[0])));
        }
        let const_member = members.iter().any(|m| {
            let mut ty = &m.ty;
            while let Ty::Array(array) = ty {
                ty = &array.elem;
            }
            m.sugar.is_const(&self.typedefs)
                || matches!(ty, Ty::Struct(id) if self.structs[*id].const_member)
        });
        let contents = self.types().record_contents(is_union, &members);
        let mut by_name = HashMap::default();
        if members.len() > 32 {
            let mut position = 0;
            for (i, member) in members.iter().enumerate() {
                names.clear();
                self.member_names(std::slice::from_ref(member), &mut names);
                by_name.extend(names.iter().map(|n| (n.as_ptr().addr(), (i, position))));
                position += usize::from(member.takes_initializer());
            }
        }
        let def = &mut self.structs[id];
        if def.complete {
            return Err(Error::new(loc, "a record is defined inside itself"));
        }
        def.const_member = const_member;
        def.contents = contents;
        def.by_name = by_name;
        def.members = members;
        def.size = size;
        def.align = align;
        def.complete = true;
        self.apply_type_attrs(Ty::Struct(id), &mut attrs)
    }

    /// The names that member access finds in `members`.
    fn member_names(&self, members: &[Member<'a>], names: &mut Vec<&'a str>) {
        for member in members {
            match (member.name, member.ty) {
                (Some(name), _) => names.push(name),
                (None, Ty::Struct(id)) => self.member_names(&self.structs[id].members, names),
                _ => {}
            }
        }
    }

    /// An enum specifier: its values' type, and the enum for debug info.
    fn enum_spec(&mut self) -> R<(Ty<'a>, Sugar<'a>)> {
        let loc = self.loc();
        let mut attrs = Attrs::default();
        self.attributes(&mut attrs)?;
        let tag = if let Tok::Ident(name) = self.peek()
            && !is_keyword(name)
        {
            self.advance();
            Some(name)
        } else {
            None
        };
        self.attributes(&mut attrs)?;
        if let Some(loc) = attrs.transparent_union {
            return Err(Error::new(loc, "transparent_union requires a union type"));
        }
        // Not the colon of a `_Generic` association or an unnamed bit-field.
        let fixed = if self.is(":") && self.names_type(self.peek_at(1)) {
            self.advance();
            let ty = self.type_name()?;
            if !ty.is_integer() || self.size_of(&ty) > 8 {
                return Err(Error::new(
                    loc,
                    "enum underlying type must be an integer of at most 64 bits",
                ));
            }
            Some(ty)
        } else {
            None
        };
        if !self.eat("{") {
            if attrs.packed {
                return Err(Error::new(loc, "packed requires an enum definition"));
            }
            if let Some(tag) = tag {
                for scope in self.scopes.iter().rev() {
                    if let Some(kind) = scope.tags.get(tag) {
                        if kind.is_some() {
                            return Err(Error::new(loc, format!("`{tag}` is not an enum")));
                        }
                        if let Some(&id) = scope.enums.get(tag) {
                            let ty = self.enums[id].ty;
                            if fixed.is_some_and(|fixed| fixed != ty) {
                                return Err(Error::new(loc, "conflicting enum underlying type"));
                            }
                            return Ok((ty, Sugar::Enum(id)));
                        }
                        break;
                    }
                }
                // The frontend represents incomplete ordinary enum extensions as int.
                // Do not let a later packed definition change already emitted types.
                self.scopes.last_mut().unwrap().tags.insert(tag, None);
            }
            if fixed.is_some() {
                return Err(Error::new(
                    loc,
                    "fixed enum forward declarations are not supported",
                ));
            }
            return Ok((INT, Sugar::Plain));
        }
        let prior_incomplete = tag.is_some_and(|tag| {
            self.scopes.last().unwrap().tags.get(tag) == Some(&None)
                && !self.scopes.last().unwrap().enums.contains_key(tag)
        });
        if let Some(tag) = tag
            && self.scopes.last().unwrap().tags.contains_key(tag)
            && !prior_incomplete
        {
            return Err(Error::new(loc, "enum tag is already defined in this scope"));
        }
        let mut values = Vec::new();
        let id = self.enums.len();
        self.enums.push(EnumDef {
            tag,
            ty: INT,
            fixed: fixed.is_some(),
            values: Vec::new(),
        });
        let mut next = 0_i128;
        let mut next_kind = IntKind::Int;
        let mut minimum = 0_i128;
        let mut maximum = 0_i128;
        while !self.eat("}") {
            let name_loc = self.loc();
            let name = self.ident()?;
            if self.bound_here(name).is_some() && !self.block_externs.contains_key(name) {
                return Err(Error::new(
                    name_loc,
                    format!("enumerator `{name}` is already declared in this scope"),
                ));
            }
            self.ignored_attributes()?;
            if self.eat("=") {
                let expr = self.conditional()?;
                let value = crate::eval::eval_constant_with_layout(&expr, true, self.c_layout);
                let Some(crate::eval::Const::Int(value)) = value else {
                    return Err(Error::new(
                        expr.loc,
                        "expected an integer constant enumerator",
                    ));
                };
                if !expr.ty.is_integer() {
                    return Err(Error::new(
                        expr.loc,
                        "expected an integer constant enumerator",
                    ));
                }
                // A 128-bit value is represented in a 64-bit type of its
                // signedness; the range check below rejects wider values.
                next_kind = match expr.ty.int_kind().expect("integer enumerator was checked") {
                    IntKind::Int128 => IntKind::LLong,
                    IntKind::UInt128 => IntKind::ULLong,
                    kind => kind,
                };
                next = value.to_i128().unwrap_or(i128::MAX);
            }
            if !(i128::from(i64::MIN)..=i128::from(u64::MAX)).contains(&next) {
                return Err(Error::new(
                    loc,
                    "enumerator exceeds the supported 64-bit range",
                ));
            }
            if values.is_empty() {
                minimum = next;
                maximum = next;
            } else {
                minimum = minimum.min(next);
                maximum = maximum.max(next);
            }
            values.push((name, next as i64));
            let bits = next_kind.size_with_layout(self.c_layout) * 8;
            let fits_previous = if next_kind.signed() {
                (-(1_i128 << (bits - 1))..(1_i128 << (bits - 1))).contains(&next)
            } else {
                (0..(1_i128 << bits)).contains(&next)
            };
            let kind = if let Some(ty) = fixed {
                ty.int_kind()
            } else if i32::try_from(next).is_ok() {
                None
            } else if fits_previous {
                Some(next_kind)
            } else if i64::try_from(next).is_ok() {
                Some(if IntKind::Long.size_with_layout(self.c_layout) == 8 {
                    IntKind::Long
                } else {
                    IntKind::LLong
                })
            } else {
                Some(IntKind::ULLong)
            };
            next_kind = kind.unwrap_or(IntKind::Int);
            self.bind(name, Sym::Enum(next as i64, next_kind, Some(id)));
            next += 1;
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        self.attributes(&mut attrs)?;
        if let Some(loc) = attrs.transparent_union {
            return Err(Error::new(loc, "transparent_union requires a union type"));
        }
        attrs.no_type_attrs()?;
        attrs.no_symbol_attrs()?;
        if attrs.aligned.is_some() {
            return Err(Error::new(loc, "aligned enum types are not supported"));
        }
        let ty = if let Some(ty) = fixed {
            let (low, high) = if ty == Ty::Int(IntKind::Bool) {
                (0, 1)
            } else {
                let bits = self.size_of(&ty) * 8;
                if ty.is_signed() {
                    (-(1_i128 << (bits - 1)), (1_i128 << (bits - 1)) - 1)
                } else {
                    (0, (1_i128 << bits) - 1)
                }
            };
            if minimum < low || maximum > high {
                return Err(Error::new(
                    loc,
                    "enumerator does not fit the fixed underlying type",
                ));
            }
            ty
        } else {
            let candidates = if minimum < 0 {
                [
                    IntKind::SChar,
                    IntKind::Short,
                    IntKind::Int,
                    IntKind::Long,
                    IntKind::LLong,
                ]
            } else {
                [
                    IntKind::UChar,
                    IntKind::UShort,
                    IntKind::UInt,
                    IntKind::ULong,
                    IntKind::ULLong,
                ]
            };
            let kind = candidates
                .into_iter()
                .find(|kind| {
                    let bits = kind.size_with_layout(self.c_layout) * 8;
                    let (low, high) = if kind.signed() {
                        (-(1_i128 << (bits - 1)), (1_i128 << (bits - 1)) - 1)
                    } else {
                        (0, (1_i128 << bits) - 1)
                    };
                    (attrs.packed || bits >= 32) && minimum >= low && maximum <= high
                })
                .ok_or_else(|| Error::new(loc, "enum range needs more than 64 bits"))?;
            // Preserve the existing ordinary int representation for small enums.
            if !attrs.packed && minimum >= i128::from(i32::MIN) && maximum <= i128::from(i32::MAX) {
                INT
            } else {
                Ty::Int(kind)
            }
        };
        if prior_incomplete && ty != INT {
            return Err(Error::new(
                loc,
                "enum definition changes an incomplete enum representation",
            ));
        }
        for &(name, value) in &values {
            if fixed.is_some() || i32::try_from(value).is_err() || (minimum >= 0 && value < 0) {
                self.bind(
                    name,
                    Sym::Enum(
                        value,
                        ty.int_kind().expect("enum representation is integer"),
                        Some(id),
                    ),
                );
            }
        }
        self.enums[id] = EnumDef {
            tag,
            ty,
            fixed: fixed.is_some(),
            values,
        };
        if let Some(tag) = tag {
            let scope = self.scopes.last_mut().unwrap();
            scope.tags.insert(tag, None);
            scope.enums.insert(tag, id);
        }
        Ok((ty, Sugar::Enum(id)))
    }

    /// An integer constant expression, with its exact value and type.
    pub(crate) fn const_int(&mut self) -> R<IntConst> {
        let loc = self.loc();
        let e = self.conditional()?;
        if e.ty.is_integer()
            && let Some(crate::eval::Const::Int(value)) =
                crate::eval::eval_constant_with_layout(&e, true, self.c_layout)
        {
            return Ok(value);
        }
        Err(Error::new(loc, "expected a constant expression"))
    }
}

/// A flexible array member, or GNU's zero-length array used as one.
impl<'a> Parser<'a> {
    fn complete_vm_element(&self, ty: &Ty<'a>) -> bool {
        match ty {
            Ty::Void | Ty::Func(_) => false,
            Ty::Struct(id) => self.structs[*id].complete,
            Ty::Array(a) => {
                (a.len.is_some() || a.vla.is_some()) && self.complete_vm_element(&a.elem)
            }
            _ => true,
        }
    }

    /// A type a member cannot have. A struct or union of size 0 is
    /// complete (GNU allows empty ones, and zero-length arrays); an array
    /// with no length is a flexible array member if its element is.
    pub(super) fn incomplete(&self, ty: &Ty<'a>) -> bool {
        match ty {
            Ty::Void | Ty::Func(_) => true,
            Ty::Struct(id) => !self.structs[*id].complete,
            Ty::Array(a) => self.incomplete(&a.elem),
            _ => false,
        }
    }
}
