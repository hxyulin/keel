//! DWARF 4 debug info as assembler directives, shared by the targets: a
//! compile unit with the module's functions, variables and types. The
//! line table is the assembler's, from the `.loc` directives.

mod values;

use crate::Format;
use crate::metadata::{Directive, Expression, Sink};
use crate::text::numbered_label;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    DebugScope, DebugType, DebugTypeData, Encoding, EntityRef, Function, Inst, InstData, Language,
    MemberLocation, Module, SourceFile, SourceLoc,
};

/// Line directives and lexical scope labels for one function.
#[derive(Default)]
pub(crate) struct SourceLocations {
    value_marks: Vec<bool>,
    previous: Option<SourceLoc>,
    prologue_end: bool,
    scope: Option<DebugScope>,
    pub scope_marks: Vec<(String, Option<DebugScope>)>,
    /// Jumps emitted even to the next block, see [`statement_jumps`].
    statement_jumps: FxHashSet<Inst>,
}

/// Jumps that are the only code of their line, such as a `continue;` before
/// the loop's next step. Without an instruction a debugger cannot stop there.
/// Only for functions described to a debugger.
fn statement_jumps(func: &Function) -> FxHashSet<Inst> {
    let mut jumps = FxHashSet::default();
    if func.debug_vars.is_empty() && func.debug_return.is_none() {
        return jumps;
    }
    let line = |inst| func.inst_loc(inst).map(|loc| (loc.file, loc.line));
    let mut check = |before, jump| {
        if matches!(func.inst_data(jump), InstData::Jump { .. })
            && line(before).is_some()
            && line(jump).is_some()
            && line(before) != line(jump)
        {
            jumps.insert(jump);
        }
    };
    for block in func.blocks() {
        let insts = func.block_insts(block);
        if let [.., before, last] = *insts {
            check(before, last);
        }
        let Some(&last) = insts.last() else { continue };
        for dest in func.inst_data(last).branch_dests() {
            if let [only] = *func.block_insts(dest.block) {
                check(last, only);
            }
        }
    }
    jumps
}

impl SourceLocations {
    /// Use the function's location or its first located instruction for the
    /// prologue. The next instruction with a location ends the prologue.
    pub fn prologue(&mut self, out: &mut impl Sink, func: &Function, prefix: &str) {
        let first = func.debug_loc.or_else(|| func.first_inst_loc());
        self.emit(
            out,
            &func.name,
            prefix,
            Some(SourceLoc {
                file: first.map_or(SourceFile::new(0), |loc| loc.file),
                line: first.map_or(0, |loc| loc.line),
                col: 0,
                scope: None,
            }),
        );
        self.prologue_end = true;
        self.statement_jumps = statement_jumps(func);
    }

    pub fn keeps_jump(&self, jump: Inst) -> bool {
        self.statement_jumps.contains(&jump)
    }

    pub fn emit(
        &mut self,
        out: &mut impl Sink,
        function: &str,
        prefix: &str,
        loc: Option<SourceLoc>,
    ) {
        let Some(loc) = loc else { return };
        if loc.scope != self.scope {
            let label = numbered_label(prefix, function, "_ds", self.scope_marks.len());
            out.label(label.clone());
            self.scope_marks.push((label, loc.scope));
            self.scope = loc.scope;
        }
        if self.previous.is_some_and(|previous| {
            (previous.file, previous.line, previous.col) == (loc.file, loc.line, loc.col)
        }) && !self.prologue_end
        {
            return;
        }
        out.directive(Directive::Loc {
            file: (loc.file.index() + 1) as u32,
            line: loc.line,
            column: loc.col,
            prologue_end: self.prologue_end,
        });
        self.previous = Some(loc);
        self.prologue_end = false;
    }
}

const SUBPROGRAMS_PER_CHUNK: usize = 256;

/// Frame layout and debug information for a compiled function.
#[derive(Default)]
pub(crate) struct FrameDebug {
    pub values: Option<Box<values::Locations>>,
    pub static_bytes: usize,
    pub frame_register: Option<u8>,
    /// Where each stack slot is, from the frame base register.
    pub slots: Vec<i64>,
    /// The labels where the code's lexical scope changes, and the new
    /// scope. The function starts in its own (`None`).
    pub scope_marks: Vec<(String, Option<DebugScope>)>,
}

/// Clients that only attach files to IR historically get a debug frame.
/// C line tables and explicit SSA observations let the backend decide
/// locations after allocation. Fixed stack variables still need their homes.
pub(crate) fn needs_debug_frame(module: &Module, f: &Function) -> bool {
    !module.files.is_empty()
        && (!f.debug_vars.is_empty()
            || f.debug_values.is_empty()
                && (module.debug_language.is_none()
                    || f.debug_loc.is_some()
                    || f.debug_return.is_some()))
}

/// Emit file directives when the module has source locations or variables
/// to describe.
pub(crate) fn emit_files(out: &mut impl Sink, module: &Module) -> bool {
    if module.files.is_empty() || (module.functions.is_empty() && module.debug_globals.is_empty()) {
        return false;
    }
    for (i, path) in module.files.iter().enumerate() {
        out.directive(Directive::File {
            index: (i + 1) as u32,
            path: path.as_bytes().to_vec(),
        });
    }
    true
}

/// Emits the DWARF 4 compile unit: one subprogram per function and the
/// line table the assembler builds from the `.loc` directives. Relative
/// file names are taken relative to the directory of the compilation,
/// which, as for C compilers, is the current directory.
///
/// The module's debug types, variables and globals become DIEs too.
/// `frames[i]` has the offsets of function `i`'s stack slots: each
/// subprogram's frame base defaults to DWARF register `frame_reg`, and its stack homes are at fixed
/// offsets from it (`DW_OP_fbreg`).
pub(crate) fn emit_debug_info<T: Sink>(
    out: &mut T,
    format: Format,
    frame_reg: u8,
    symbols: &crate::symbols::Symbols<'_>,
    frames: &[FrameDebug],
    function_sections: bool,
    mut flush: impl FnMut(&mut T),
) {
    let module = symbols.module;
    let l = format.local();
    let elf = format == Format::Elf;
    // A compile-unit span cannot subtract addresses in different sections.
    let x86 = frame_reg != 29;
    let split_code = module.functions.iter().any(|f| {
        f.attrs.section.is_some()
            || elf && crate::metadata::leaves_elf_text(f, function_sections, x86)
    });

    out.debug_section(format, "abbrev");

    if elf {
        out.label(format!("{}debug_abbrev", l));
    }
    let has_values = module.functions.iter().any(|f| !f.debug_values.is_empty());
    // Line tables can still have inlined source scopes. With no types
    // there are no variables to put in those scopes or under a function.
    let lines_only = module.debug_language.is_some()
        && module.debug_types.is_empty()
        && module.functions.iter().all(|f| f.debug_loc.is_none());
    let compact = has_values || lines_only;
    for (code, (tag, children, attrs)) in ABBREVS.iter().enumerate() {
        if !compact && code + 1 == Abbrev::ValueParam as usize {
            break;
        }
        out.number(1, code + 1);
        out.number(1, tag);
        out.number(1, u8::from(*children));

        for (attr, form) in *attrs {
            out.number(1, attr);
            out.number(1, form);
        }

        out.number(1, 0);
        out.number(1, 0);
    }

    out.number(1, 0);

    if has_values {
        values::emit_lists(out, format, module, frames, &mut flush);
    }
    let comp_dir = std::env::current_dir().map_or(String::new(), |d| d.display().to_string());

    out.debug_section(format, "info");

    // Type references (`DW_FORM_ref4`) are offsets from here, the start
    // of the unit.

    let unit = format!("{l}debug_cu");
    out.label(unit.clone());

    out.integer(
        4,
        Expression::difference(
            format!("{}debug_info_end", l),
            format!("{}debug_info_start", l),
        ),
    );

    out.label(format!("{}debug_info_start", l));

    // DWARF 4, the abbreviations' offset in their section, 8-byte
    // addresses; then the compile unit. Mach-O debug info stays in the
    // object files, where each section starts at 0. An ELF linker
    // concatenates each `.debug_*` section of every object, so offsets
    // into them are labels, which it relocates.

    out.number(2, 4);

    if elf {
        out.integer(4, Expression::symbol(format!("{}debug_abbrev", l)));
    } else {
        out.number(4, 0);
    }

    out.number(1, 8);

    // A unit of data has neither code addresses nor a line table.
    let has_code = !module.functions.is_empty();
    let abbrev = match (module.debug_language, split_code) {
        (Some(_), _) if !has_code => Abbrev::CompileUnitLanguageData,
        (None, _) if !has_code => Abbrev::CompileUnitData,
        (Some(_), true) => Abbrev::CompileUnitLanguageRanges,
        (None, true) => Abbrev::CompileUnitRanges,
        (Some(_), false) => Abbrev::CompileUnitLanguage,
        (None, false) => Abbrev::CompileUnit,
    };

    out.number(1, abbrev as u8);

    out.cstring("keel");

    if let Some(language) = module.debug_language {
        // DW_LANG_C89, DW_LANG_C99, DW_LANG_C11.
        let code = match language {
            Language::C89 => 0x01,
            Language::C99 => 0x0c,
            Language::C11 => 0x1d,
        };

        out.number(2, code);
    }

    out.cstring(&module.files[0]);

    out.cstring(&comp_dir);

    // The assembler's line table is all of `__debug_line`; on ELF it
    // starts at a label in `.debug_line`, added below.
    if has_code {
        if elf {
            out.integer(4, Expression::symbol(format!("{}debug_line", l)));
        } else {
            out.number(4, 0);
        }
    }
    if split_code {
        if elf {
            out.integer(4, Expression::symbol(format!("{l}debug_cu_ranges")));
        } else {
            out.integer(
                4,
                Expression::difference(format!("{l}debug_cu_ranges"), format!("{l}debug_ranges")),
            );
        }
    } else if let [first, ..] = module.functions.as_slice() {
        let first = &first.name;
        let last = &module.functions[module.functions.len() - 1].name;
        // The unit's size spans several functions, which `.subsections_via_
        // symbols` makes separate atoms: written directly, the difference
        // becomes a relocation pair dsymutil does not support ("unsupported
        // relocation in __debug_info"). Through `.set` the assembler computes
        // it as a constant, as clang does.
        out.directive(Directive::Set {
            name: format!("{l}debug_unit_size"),
            expression: Expression::difference(
                format!("{l}{last}_end"),
                format!("{l}{first}_begin"),
            ),
        });
        out.integer(8, Expression::symbol(format!("{l}{first}_begin")));
        out.integer(4, Expression::symbol(format!("{l}debug_unit_size")));
    }
    let die = |out: &mut T, abbrev: Abbrev| {
        out.number(1, abbrev as u8);
    };
    let string = |out: &mut T, s: &str| {
        out.cstring(s);
    };
    let type_ref = |out: &mut T, ty: DebugType| {
        out.integer(
            4,
            Expression::difference(numbered_label(l, "", "dt", ty.index()), unit.as_str()),
        );
    };
    let udata = |out: &mut T, n: u64| {
        out.leb(false, Expression::constant((n) as i128));
    };
    let static_var = |out: &mut T, global: &keel_ir::DebugGlobal| {
        let Some(data) = symbols.data_object(&global.symbol) else {
            return;
        };
        die(
            out,
            if data.local {
                Abbrev::LocalGlobal
            } else {
                Abbrev::Global
            },
        );
        string(out, &global.name);
        type_ref(out, global.ty);
        if data.thread_local && elf && frame_reg == 29 {
            // AAELF64 has no static DTPREL64 data relocation. Preserve the
            // DIE with an unavailable location, rather than emit a dynamic
            // loader relocation into .debug_info (GNU ld rejects it).
            out.number(1, 0);
        } else if data.thread_local && elf {
            // The variable's offset in its module's TLS block
            // (DW_OP_const8u), which DW_OP_GNU_push_tls_address turns into
            // this thread's copy, as GCC writes it.
            out.number(1, 10);
            out.number(1, 0x0e);
            out.directive(crate::metadata::Directive::X86Integer {
                width: 8,
                address: keel_asm_ir::x86::Address {
                    expression: Expression::symbol(&global.symbol),
                    modifier: keel_asm_ir::x86::Modifier::DtpOff,
                },
            });
            out.number(1, 0xe0);
        } else if data.thread_local {
            // The address of the thread-local's descriptor
            // (DW_OP_const8u), which DW_OP_form_tls_address turns into
            // this thread's copy, as clang writes it.

            out.number(1, 10);
            out.number(1, 0x0e);
            out.integer(8, Expression::symbol(format.symbol(&global.symbol)));
            out.number(1, 0x9b);
        } else {
            // Nine bytes: DW_OP_addr and the address.

            out.number(1, 9);
            out.number(1, 0x03);
            out.integer(8, Expression::symbol(format.symbol(&global.symbol)));
        }
    };
    // Static locals, by function and scope.
    let mut statics: FxHashMap<(&str, Option<DebugScope>), Vec<_>> = FxHashMap::default();
    for global in &module.debug_globals {
        if let Some(function) = &global.function {
            let place = (function.as_str(), global.scope);
            statics.entry(place).or_default().push(global);
        }
    }
    // Range lists of scopes whose code is not contiguous, for
    // `__debug_ranges`.
    let mut range_lists: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut location = Vec::new();
    for (index, (func, frame)) in module.functions.iter().zip(frames).enumerate() {
        // Keep a bounded batch of subprograms in the codegen buffer when
        // an incremental consumer can accept them now.
        if index != 0 && index.is_multiple_of(SUBPROGRAMS_PER_CHUNK) {
            flush(out);
        }
        let name = &func.name;
        let begin = [l, name, "_begin"].concat();
        let end = [l, name, "_end"].concat();
        let ranges = if lines_only {
            Vec::new()
        } else {
            scope_ranges(func, &frame.scope_marks, &end)
        };
        // A scope with no machine code contributes no variables. Preserve
        // the original abbreviation table for fixed-home debug objects.
        let visible =
            |scope: Option<DebugScope>| scope.is_none_or(|s| !ranges[s.index()].is_empty());
        let children = !compact
            || func.debug_vars.iter().any(|v| visible(v.scope))
            || func.debug_values.iter().any(|v| visible(v.scope))
            || !statics.is_empty()
                && (statics.contains_key(&(name.as_str(), None))
                    || ranges.iter().enumerate().any(|(i, r)| {
                        !r.is_empty()
                            && statics.contains_key(&(name.as_str(), Some(DebugScope::new(i))))
                    }));
        let abbrev = match (func.local, func.debug_return.is_some(), children) {
            (false, false, true) => Abbrev::Subprogram,
            (true, false, true) => Abbrev::LocalSubprogram,
            (false, true, true) => Abbrev::TypedSubprogram,
            (true, true, true) => Abbrev::LocalTypedSubprogram,
            (false, false, false) => Abbrev::BareSubprogram,
            (true, false, false) => Abbrev::LocalBareSubprogram,
            (false, true, false) => Abbrev::BareTypedSubprogram,
            (true, true, false) => Abbrev::LocalBareTypedSubprogram,
        };
        die(out, abbrev);
        string(out, name);
        if let Some(ty) = func.debug_return {
            type_ref(out, ty);
        }

        out.integer(8, Expression::symbol(begin.as_str()));
        out.integer(4, Expression::difference(end.as_str(), begin.as_str()));

        // The frame base: an expression of one byte, DW_OP_reg<n>.

        out.number(1, 1);
        out.number(1, 0x50 + frame.frame_register.unwrap_or(frame_reg));
        if !children {
            continue;
        }

        let mut var = |out: &mut T, var: &keel_ir::DebugVar| {
            die(
                out,
                if var.param {
                    Abbrev::Param
                } else {
                    Abbrev::Variable
                },
            );
            string(out, &var.name);
            type_ref(out, var.ty);
            // DW_OP_fbreg and the offset.
            location.clear();
            location.extend_from_slice(&[0, 0x91]);
            keel_util::leb128::signed(&mut location, frame.slots[var.slot.index()].into());
            if var.indirect {
                location.push(0x06);
            }
            location[0] = (location.len() - 1) as u8;
            out.bytes(&location);
        };
        let static_vars = |out: &mut T, scope: Option<DebugScope>| {
            for global in statics.get(&(name.as_str(), scope)).into_iter().flatten() {
                static_var(out, global);
            }
        };
        // Emit function-level variables now and group the others by scope.
        // Parameters precede locals in both cases.
        let mut scope_vars = vec![Vec::new(); func.debug_scopes.len()];
        let value = |out: &mut T, id: usize| {
            let v = &func.debug_values[id];
            let list = values::list_id(frame, id);
            die(
                out,
                match (v.param.is_some(), list.is_some()) {
                    (true, true) => Abbrev::ValueParam,
                    (false, true) => Abbrev::ValueVariable,
                    (true, false) => Abbrev::UnavailableParam,
                    (false, false) => Abbrev::UnavailableVariable,
                },
            );
            string(out, &v.name);
            type_ref(out, v.ty);
            if let Some(list) = list {
                values::location(out, format, name, list);
            }
        };
        let mut scope_values = Vec::new();
        let mut params = func
            .debug_vars
            .iter()
            .filter(|v| v.param && v.scope.is_none());
        let mut emitted = 0;
        for (id, v) in func.debug_values.iter().enumerate() {
            if let Some(scope) = v.scope {
                scope_values.resize_with(func.debug_scopes.len(), Vec::new);
                scope_values[scope.index()].push(id);
            } else if let Some(n) = v.param {
                for param in params.by_ref().take(n.saturating_sub(emitted) as usize) {
                    var(out, param);
                }
                value(out, id);
                emitted = n.saturating_add(1);
            }
        }
        for v in params {
            var(out, v);
        }
        for v in &func.debug_vars {
            if let Some(scope) = v.scope {
                scope_vars[scope.index()].push(v);
            } else if !v.param {
                var(out, v);
            }
        }
        for (id, v) in func.debug_values.iter().enumerate() {
            if v.scope.is_none() && v.param.is_none() {
                value(out, id);
            }
        }
        static_vars(out, None);
        if ranges.is_empty() {
            out.number(1, 0);
            continue;
        }
        // The children of the function itself (entry 0) and of each scope.
        let entry = |scope: Option<DebugScope>| scope.map_or(0, |s| s.index() + 1);
        let mut children = vec![Vec::new(); func.debug_scopes.len() + 1];
        for (i, &parent) in func.debug_scopes.iter().enumerate().rev() {
            let scope = DebugScope::new(i);
            // Inlining can leave empty scopes. Parents precede children
            // in the IR, so this walk already knows which children survive.
            if ranges[i].is_empty()
                || has_values
                    && children[i + 1].is_empty()
                    && scope_vars[i].is_empty()
                    && scope_values.get(i).is_none_or(Vec::is_empty)
                    && !statics.contains_key(&(name.as_str(), Some(scope)))
            {
                continue;
            }
            children[entry(parent)].push((scope, false));
        }
        // A stack of (scope, whether its children are next), depth first.
        let mut stack = std::mem::take(&mut children[0]);
        while let Some((scope, opened)) = stack.pop() {
            if opened {
                out.number(1, 0);

                continue;
            }
            let scope_ranges = &ranges[scope.index()];
            match scope_ranges.as_slice() {
                [(begin, end)] => {
                    die(out, Abbrev::LexicalBlock);

                    out.integer(8, Expression::symbol(*begin));
                    out.integer(4, Expression::difference(*end, *begin));
                }
                _ => {
                    die(out, Abbrev::LexicalBlockRanges);
                    let list = format!("{l}debug_ranges{}", range_lists.len());
                    if elf {
                        out.integer(4, Expression::symbol(list));
                    } else {
                        out.integer(
                            4,
                            Expression::difference(list, format!("{}debug_ranges", l)),
                        );
                    }
                    let owned = scope_ranges
                        .iter()
                        .map(|&(a, b)| (a.to_owned(), b.to_owned()))
                        .collect();
                    range_lists.push((begin.clone(), owned));
                }
            }
            for v in &scope_vars[scope.index()] {
                var(out, v);
            }
            if let Some(ids) = scope_values.get(scope.index()) {
                for &id in ids {
                    value(out, id);
                }
            }
            static_vars(out, Some(scope));
            stack.push((scope, true));
            stack.append(&mut children[entry(Some(scope))]);
        }

        out.number(1, 0);
    }
    for global in &module.debug_globals {
        if global.function.is_none() {
            static_var(out, global);
        }
    }
    for (i, ty) in module.debug_types.iter().enumerate() {
        out.label(numbered_label(l, "", "dt", i));

        match ty {
            DebugTypeData::Base {
                name,
                encoding,
                size,
            } => {
                die(out, Abbrev::BaseType);
                string(out, name);
                let ate = match encoding {
                    Encoding::Bool => 0x02,
                    Encoding::Float => 0x04,
                    Encoding::Signed => 0x05,
                    Encoding::SignedChar => 0x06,
                    Encoding::Unsigned => 0x07,
                    Encoding::UnsignedChar => 0x08,
                };

                out.number(1, ate);

                udata(out, u64::from(*size));
            }
            DebugTypeData::Pointer(Some(pointee)) => {
                die(out, Abbrev::Pointer);
                type_ref(out, *pointee);

                out.number(1, 8);
            }
            DebugTypeData::Pointer(None) => {
                die(out, Abbrev::VoidPointer);

                out.number(1, 8);
            }
            DebugTypeData::Struct {
                name,
                union,
                size: None,
                ..
            } => {
                die(
                    out,
                    if *union {
                        Abbrev::UnionDecl
                    } else {
                        Abbrev::StructDecl
                    },
                );
                string(out, name.as_deref().unwrap_or(""));
            }
            DebugTypeData::Struct {
                name,
                union,
                size: Some(size),
                members,
            } => {
                let abbrev = match (union, name.is_some()) {
                    (false, true) => Abbrev::Struct,
                    (false, false) => Abbrev::AnonStruct,
                    (true, true) => Abbrev::Union,
                    (true, false) => Abbrev::AnonUnion,
                };
                die(out, abbrev);
                if let Some(name) = name {
                    string(out, name);
                }
                udata(out, *size);
                for m in members {
                    match (&m.name, m.location) {
                        (Some(name), MemberLocation::Byte(offset)) => {
                            die(out, Abbrev::Member);
                            string(out, name);
                            type_ref(out, m.ty);
                            udata(out, offset);
                        }
                        (None, MemberLocation::Byte(offset)) => {
                            die(out, Abbrev::AnonMember);
                            type_ref(out, m.ty);
                            udata(out, offset);
                        }
                        (Some(name), MemberLocation::Bits { offset, size }) => {
                            die(out, Abbrev::BitField);
                            string(out, name);
                            type_ref(out, m.ty);
                            udata(out, u64::from(size));
                            udata(out, offset);
                        }
                        // An unnamed bit-field is padding.
                        (None, MemberLocation::Bits { .. }) => {}
                    }
                }

                out.number(1, 0);
            }
            DebugTypeData::Array { elem, count } => {
                die(out, Abbrev::Array);
                type_ref(out, *elem);
                match count {
                    Some(n) => {
                        die(out, Abbrev::Subrange);
                        udata(out, *n);
                    }
                    None => die(out, Abbrev::UnknownSubrange),
                }

                out.number(1, 0);
            }
            DebugTypeData::Typedef { name, ty } => {
                die(
                    out,
                    if ty.is_some() {
                        Abbrev::Typedef
                    } else {
                        Abbrev::VoidTypedef
                    },
                );
                string(out, name);
                if let Some(ty) = ty {
                    type_ref(out, *ty);
                }
            }
            DebugTypeData::Function {
                ret,
                params,
                variadic,
            } => {
                // C's `int f()` says nothing about its parameters.
                die(
                    out,
                    match (params.is_empty(), variadic, ret) {
                        (true, false, None) => Abbrev::Function,
                        (true, false, Some(_)) => Abbrev::TypedFunction,
                        (true, true, None) => Abbrev::OldFunction,
                        (true, true, Some(_)) => Abbrev::OldTypedFunction,
                        (false, _, None) => Abbrev::FunctionParams,
                        (false, _, Some(_)) => Abbrev::TypedFunctionParams,
                    },
                );
                if let Some(ret) = ret {
                    type_ref(out, *ret);
                }
                for param in params {
                    die(out, Abbrev::ParamType);
                    type_ref(out, *param);
                }
                if *variadic {
                    die(out, Abbrev::MoreParams);
                }
                if *variadic || !params.is_empty() {
                    out.number(1, 0);
                }
            }
            DebugTypeData::Const(inner) | DebugTypeData::Volatile(inner) => {
                let volatile = matches!(ty, DebugTypeData::Volatile(_));
                let abbrev = match (volatile, inner) {
                    (false, Some(_)) => Abbrev::Const,
                    (false, None) => Abbrev::VoidConst,
                    (true, Some(_)) => Abbrev::Volatile,
                    (true, None) => Abbrev::VoidVolatile,
                };
                die(out, abbrev);
                if let Some(inner) = inner {
                    type_ref(out, *inner);
                }
            }
            DebugTypeData::Enum { name, ty, values } => {
                die(
                    out,
                    if name.is_some() {
                        Abbrev::Enum
                    } else {
                        Abbrev::AnonEnum
                    },
                );
                if let Some(name) = name {
                    string(out, name);
                }
                type_ref(out, *ty);
                let DebugTypeData::Base { size, .. } = module.debug_types[ty.index()] else {
                    unreachable!("the verifier checks an enum's type")
                };
                udata(out, u64::from(size));
                for (name, value) in values {
                    die(out, Abbrev::Enumerator);
                    string(out, name);

                    out.leb(true, Expression::constant(i128::from(*value)));
                }

                out.number(1, 0);
            }
        }
    }

    out.number(1, 0);

    out.label(format!("{}debug_info_end", l));

    if !range_lists.is_empty() || split_code {
        // Each list starts from its function (a base address entry, -1
        // and the address), so the entries are differences within one
        // function, which the assembler computes.

        out.debug_section(format, "ranges");
        out.label(format!("{}debug_ranges", l));

        if split_code {
            out.label(format!("{l}debug_cu_ranges"));
            // Each function may occupy a different input section. Base entries
            // avoid cross-section differences and describe only real code.
            for f in &module.functions {
                out.number(8, -1);
                out.integer(8, Expression::symbol(format!("{l}{}_begin", f.name)));
                out.number(8, 0);
                out.integer(
                    8,
                    Expression::difference(
                        format!("{l}{}_end", f.name),
                        format!("{l}{}_begin", f.name),
                    ),
                );
            }
            out.number(8, 0);
            out.number(8, 0);
        }
        for (i, (base, ranges)) in range_lists.into_iter().enumerate() {
            out.label(format!("{}debug_ranges{}", l, i));
            out.number(8, -1);
            out.integer(8, Expression::symbol(base.as_str()));

            for (begin, end) in ranges {
                out.integer(8, Expression::difference(begin, base.as_str()));
                out.integer(8, Expression::difference(end, base.as_str()));
            }

            out.number(8, 0);
            out.number(8, 0);
        }
    }
    if elf && has_code {
        out.debug_section(format, "line");
        out.label(format!("{}debug_line", l));
    }
}

/// The code of each lexical scope of `func`, as (begin, end) labels: the
/// code marked with it, and that of the scopes nested in it.
fn scope_ranges<'a>(
    func: &Function,
    marks: &'a [(String, Option<DebugScope>)],
    function_end: &'a str,
) -> Vec<Vec<(&'a str, &'a str)>> {
    let mut ranges: Vec<Vec<(&str, &str)>> = vec![Vec::new(); func.debug_scopes.len()];
    for (i, (begin, scope)) in marks.iter().enumerate() {
        let end = marks
            .get(i + 1)
            .map_or(function_end, |(label, _)| label.as_str());
        let mut scope = *scope;
        while let Some(s) = scope {
            let list = &mut ranges[s.index()];
            match list.last_mut() {
                // Continues the range: the scope was only nested deeper.
                Some(last) if last.1 == begin => last.1 = end,
                _ => list.push((begin, end)),
            }
            scope = func.debug_scopes[s.index()];
        }
    }
    ranges
}

/// The DIE kinds keel writes, numbered from 1 as in [`ABBREVS`].
#[derive(Copy, Clone)]
enum Abbrev {
    CompileUnit = 1,
    Subprogram,
    LocalSubprogram,
    TypedSubprogram,
    LocalTypedSubprogram,
    Param,
    Variable,
    Global,
    LocalGlobal,
    BaseType,
    Pointer,
    VoidPointer,
    Struct,
    AnonStruct,
    Union,
    AnonUnion,
    StructDecl,
    UnionDecl,
    Member,
    AnonMember,
    BitField,
    Array,
    Subrange,
    UnknownSubrange,
    Typedef,
    VoidTypedef,
    Function,
    CompileUnitLanguage,
    LexicalBlock,
    LexicalBlockRanges,
    Const,
    VoidConst,
    Volatile,
    VoidVolatile,
    Enum,
    AnonEnum,
    Enumerator,
    CompileUnitRanges,
    CompileUnitLanguageRanges,
    TypedFunction,
    OldFunction,
    OldTypedFunction,
    FunctionParams,
    TypedFunctionParams,
    ParamType,
    MoreParams,
    CompileUnitData,
    CompileUnitLanguageData,
    ValueParam,
    ValueVariable,
    UnavailableParam,
    UnavailableVariable,
    BareSubprogram,
    LocalBareSubprogram,
    BareTypedSubprogram,
    LocalBareTypedSubprogram,
}

// DWARF attributes and forms.
const AT_NAME: u8 = 0x03;
const AT_LOCATION: u8 = 0x02;
const AT_BYTE_SIZE: u8 = 0x0b;
const AT_STMT_LIST: u8 = 0x10;
const AT_LOW_PC: u8 = 0x11;
const AT_HIGH_PC: u8 = 0x12;
const AT_COMP_DIR: u8 = 0x1b;
const AT_LANGUAGE: u8 = 0x13;
const AT_CONST_VALUE: u8 = 0x1c;
const AT_RANGES: u8 = 0x55;
const FORM_DATA2: u8 = 0x05;
const FORM_SDATA: u8 = 0x0d;
const AT_PROTOTYPED: u8 = 0x27;
const AT_PRODUCER: u8 = 0x25;
const AT_COUNT: u8 = 0x37;
const AT_MEMBER_LOCATION: u8 = 0x38;
const AT_DECLARATION: u8 = 0x3c;
const AT_ENCODING: u8 = 0x3e;
const AT_EXTERNAL: u8 = 0x3f;
const AT_FRAME_BASE: u8 = 0x40;
const AT_TYPE: u8 = 0x49;
const AT_BIT_SIZE: u8 = 0x0d;
const AT_DATA_BIT_OFFSET: u8 = 0x6b;
const FORM_ADDR: u8 = 0x01;
const FORM_DATA1: u8 = 0x0b;
const FORM_DATA4: u8 = 0x06;
const FORM_STRING: u8 = 0x08;
const FORM_UDATA: u8 = 0x0f;
const FORM_REF4: u8 = 0x13;
const FORM_SEC_OFFSET: u8 = 0x17;
const FORM_EXPRLOC: u8 = 0x18;
const FORM_FLAG_PRESENT: u8 = 0x19;

type AbbrevDecl = (u8, bool, &'static [(u8, u8)]);

/// The abbreviation table, in [`Abbrev`] order: a DIE's tag, whether it
/// has children, and its attributes with their forms.
const ABBREVS: &[AbbrevDecl] = {
    const NAME: (u8, u8) = (AT_NAME, FORM_STRING);
    const TYPE: (u8, u8) = (AT_TYPE, FORM_REF4);
    const SIZE: (u8, u8) = (AT_BYTE_SIZE, FORM_UDATA);
    const PC: [(u8, u8); 2] = [(AT_LOW_PC, FORM_ADDR), (AT_HIGH_PC, FORM_DATA4)];
    const LOCATION: (u8, u8) = (AT_LOCATION, FORM_EXPRLOC);
    const EXTERNAL: (u8, u8) = (AT_EXTERNAL, FORM_FLAG_PRESENT);
    const DECLARATION: (u8, u8) = (AT_DECLARATION, FORM_FLAG_PRESENT);
    const MEMBER_LOCATION: (u8, u8) = (AT_MEMBER_LOCATION, FORM_UDATA);
    const FRAME_BASE: (u8, u8) = (AT_FRAME_BASE, FORM_EXPRLOC);
    const PROTOTYPED: (u8, u8) = (AT_PROTOTYPED, FORM_FLAG_PRESENT);
    const EXPORTED: &[(u8, u8)] = &[NAME, PC[0], PC[1], FRAME_BASE, PROTOTYPED, EXTERNAL];
    const LOCAL: &[(u8, u8)] = &[NAME, PC[0], PC[1], FRAME_BASE, PROTOTYPED];
    const TYPED_EXPORTED: &[(u8, u8)] =
        &[NAME, TYPE, PC[0], PC[1], FRAME_BASE, PROTOTYPED, EXTERNAL];
    const TYPED_LOCAL: &[(u8, u8)] = &[NAME, TYPE, PC[0], PC[1], FRAME_BASE, PROTOTYPED];
    &[
        (
            0x11, // DW_TAG_compile_unit
            true,
            &[
                (AT_PRODUCER, FORM_STRING),
                NAME,
                (AT_COMP_DIR, FORM_STRING),
                (AT_STMT_LIST, FORM_SEC_OFFSET),
                PC[0],
                PC[1],
            ],
        ),
        // DW_TAG_subprogram: exported or not, with a return type or not.
        // Prototyped, so a debugger calling one passes arguments as typed.
        (0x2e, true, EXPORTED),
        (0x2e, true, LOCAL),
        (0x2e, true, TYPED_EXPORTED),
        (0x2e, true, TYPED_LOCAL),
        (0x05, false, &[NAME, TYPE, LOCATION]), // DW_TAG_formal_parameter
        (0x34, false, &[NAME, TYPE, LOCATION]), // DW_TAG_variable
        (0x34, false, &[NAME, TYPE, EXTERNAL, LOCATION]),
        (0x34, false, &[NAME, TYPE, LOCATION]),
        (0x24, false, &[NAME, (AT_ENCODING, FORM_DATA1), SIZE]), // DW_TAG_base_type
        (0x0f, false, &[TYPE, (AT_BYTE_SIZE, FORM_DATA1)]),      // DW_TAG_pointer_type
        (0x0f, false, &[(AT_BYTE_SIZE, FORM_DATA1)]),
        (0x13, true, &[NAME, SIZE]), // DW_TAG_structure_type
        (0x13, true, &[SIZE]),
        (0x17, true, &[NAME, SIZE]), // DW_TAG_union_type
        (0x17, true, &[SIZE]),
        (0x13, false, &[NAME, DECLARATION]),
        (0x17, false, &[NAME, DECLARATION]),
        (0x0d, false, &[NAME, TYPE, MEMBER_LOCATION]), // DW_TAG_member
        (0x0d, false, &[TYPE, MEMBER_LOCATION]),
        (
            0x0d,
            false,
            &[
                NAME,
                TYPE,
                (AT_BIT_SIZE, FORM_UDATA),
                (AT_DATA_BIT_OFFSET, FORM_UDATA),
            ],
        ),
        (0x01, true, &[TYPE]),                    // DW_TAG_array_type
        (0x21, false, &[(AT_COUNT, FORM_UDATA)]), // DW_TAG_subrange_type
        (0x21, false, &[]),
        (0x16, false, &[NAME, TYPE]), // DW_TAG_typedef
        (0x16, false, &[NAME]),
        (0x15, false, &[PROTOTYPED]), // DW_TAG_subroutine_type
        (
            0x11,
            true,
            &[
                (AT_PRODUCER, FORM_STRING),
                (AT_LANGUAGE, FORM_DATA2),
                NAME,
                (AT_COMP_DIR, FORM_STRING),
                (AT_STMT_LIST, FORM_SEC_OFFSET),
                PC[0],
                PC[1],
            ],
        ),
        (0x0b, true, &[PC[0], PC[1]]), // DW_TAG_lexical_block
        (0x0b, true, &[(AT_RANGES, FORM_SEC_OFFSET)]),
        (0x26, false, &[TYPE]), // DW_TAG_const_type
        (0x26, false, &[]),
        (0x35, false, &[TYPE]), // DW_TAG_volatile_type
        (0x35, false, &[]),
        (0x04, true, &[NAME, TYPE, SIZE]), // DW_TAG_enumeration_type
        (0x04, true, &[TYPE, SIZE]),
        (0x28, false, &[NAME, (AT_CONST_VALUE, FORM_SDATA)]), // DW_TAG_enumerator
        (
            0x11,
            true,
            &[
                (AT_PRODUCER, FORM_STRING),
                NAME,
                (AT_COMP_DIR, FORM_STRING),
                (AT_STMT_LIST, FORM_SEC_OFFSET),
                (AT_RANGES, FORM_SEC_OFFSET),
            ],
        ),
        (
            0x11,
            true,
            &[
                (AT_PRODUCER, FORM_STRING),
                (AT_LANGUAGE, FORM_DATA2),
                NAME,
                (AT_COMP_DIR, FORM_STRING),
                (AT_STMT_LIST, FORM_SEC_OFFSET),
                (AT_RANGES, FORM_SEC_OFFSET),
            ],
        ),
        (0x15, false, &[PROTOTYPED, TYPE]),
        (0x15, true, &[]),
        (0x15, true, &[TYPE]),
        (0x15, true, &[PROTOTYPED]),
        (0x15, true, &[PROTOTYPED, TYPE]),
        (0x05, false, &[TYPE]), // DW_TAG_formal_parameter
        (0x18, false, &[]),     // DW_TAG_unspecified_parameters
        (
            0x11,
            true,
            &[(AT_PRODUCER, FORM_STRING), NAME, (AT_COMP_DIR, FORM_STRING)],
        ),
        (
            0x11,
            true,
            &[
                (AT_PRODUCER, FORM_STRING),
                (AT_LANGUAGE, FORM_DATA2),
                NAME,
                (AT_COMP_DIR, FORM_STRING),
            ],
        ),
        (0x05, false, &[NAME, TYPE, (AT_LOCATION, FORM_SEC_OFFSET)]),
        (0x34, false, &[NAME, TYPE, (AT_LOCATION, FORM_SEC_OFFSET)]),
        (0x05, false, &[NAME, TYPE]),
        (0x34, false, &[NAME, TYPE]),
        (0x2e, false, EXPORTED),
        (0x2e, false, LOCAL),
        (0x2e, false, TYPED_EXPORTED),
        (0x2e, false, TYPED_LOCAL),
    ]
};
