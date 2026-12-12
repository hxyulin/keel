//! Common metadata emission for source assembly and the in-process API.
use crate::{CodegenError, EmissionOptions, Format, Target, dwarf};
pub(crate) use keel_asm_ir::{Cfi, Directive, Expression, SectionKind};
use keel_ir::{DataInit, DataObject, Function, Module};
use std::fmt::Write;

fn elf_lifecycle(out: &mut impl Sink, module: &Module) {
    for f in &module.functions {
        for (enabled, fini) in [(f.attrs.constructor, false), (f.attrs.destructor, true)] {
            if enabled {
                out.directive(Directive::ElfLifecycleArray { fini });
                out.align(3);
                out.integer(8, Expression::symbol(&f.name));
            }
        }
    }
}

fn weak_externals(out: &mut impl Sink, module: &Module, format: Format) {
    let functions = module
        .decls
        .iter()
        .filter(|d| d.attrs.weak)
        .map(|d| &d.name);
    let data = module
        .data
        .iter()
        .filter(|d| d.weak && d.init.is_none())
        .map(|d| &d.name);
    for name in functions.chain(data) {
        out.directive(match format {
            Format::MachO => Directive::WeakReference(format.symbol(name)),
            Format::Elf => Directive::ElfWeak(name.clone()),
        });
    }
}

fn elf_nonexecutable_stack(out: &mut impl Sink) {
    out.directive(Directive::ElfSection {
        name: ".note.GNU-stack".into(),
        flags: 0,
        nobits: false,
    });
}

/// Whether [`elf_function_entry`] puts `func` outside the common `.text`.
pub(crate) fn leaves_elf_text(func: &Function, own_section: bool, x86: bool) -> bool {
    x86 && func.weak_odr
        || crate::emission::elf_text_section(&func.attrs, &func.name, own_section) != ".text"
}

pub(crate) fn elf_function_entry(
    out: &mut impl Sink,
    func: &Function,
    own_section: bool,
    minimum_alignment: u32,
    x86: bool,
) {
    let name = &func.name;
    let weak = func.attrs.weak || func.weak_odr;
    out.directive(if x86 && func.weak_odr {
        Directive::ElfSectionMetadata {
            name: format!(".text.{name}"),
            flags: 6 | 0x200,
            nobits: false,
            entry_size: 0,
            group: Some(name.clone()),
        }
    } else {
        Directive::ElfSection {
            name: crate::emission::elf_text_section(&func.attrs, name, own_section),
            flags: 6 | if func.attrs.retain { 0x200000 } else { 0 },
            nobits: false,
        }
    });
    // ELF's weak binding already exports the symbol.
    if !func.local && !weak {
        out.directive(Directive::Global(name.clone()));
    }
    let binding = weak.then(|| Directive::ElfWeak(name.clone()));
    let visibility = func.hidden.then(|| Directive::ElfHidden(name.clone()));
    let directives = if x86 {
        [binding, visibility]
    } else {
        [visibility, binding]
    };
    for directive in directives.into_iter().flatten() {
        out.directive(directive);
    }
    out.align(
        func.attrs
            .align
            .unwrap_or_default()
            .max(minimum_alignment)
            .trailing_zeros(),
    );
    let ty = Directive::ElfType {
        name: name.clone(),
        function: true,
    };
    // Keep the target's existing directive order, including its text output.
    if x86 {
        out.directive(ty);
        out.label(name.clone());
    } else {
        out.label(name.clone());
        out.directive(ty);
    }
    out.label(format!(".L{name}_begin"));
}

pub(crate) fn finish_module<O: Sink>(
    out: &mut O,
    symbols: &crate::symbols::Symbols<'_>,
    target: Target,
    emission: EmissionOptions,
    debug_frames: Option<&[dwarf::FrameDebug]>,
    mut emit_data: impl FnMut(&mut O, &DataObject, &DataInit),
    flush_debug: impl FnMut(&mut O),
) -> Result<(), CodegenError> {
    let module = symbols.module;
    let format = if target == Target::Aarch64AppleDarwin {
        Format::MachO
    } else {
        Format::Elf
    };
    if format == Format::Elf {
        elf_lifecycle(out, module);
    } else {
        for f in &module.functions {
            if f.attrs.destructor {
                return Err(CodegenError {
                    func: f.name.clone(),
                    message: "Darwin destructor requires frontend atexit lowering".into(),
                });
            }
            if f.attrs.constructor {
                out.section("__DATA", "__mod_init_func", SectionKind::ModuleInit);
                out.align(3);
                out.integer(8, Expression::symbol(format.symbol(&f.name)));
            }
        }
    }
    weak_externals(out, module, format);
    {
        #[cfg(feature = "backend-profile")]
        let _profile = (target != Target::X86_64LinuxGnu)
            .then(|| crate::backend_profile::scope(crate::backend_profile::Stage::Data));
        for data in &module.data {
            if let Some(init) = &data.init {
                emit_data(out, data, init);
            }
        }
    }
    if let Some(frames) = debug_frames {
        #[cfg(feature = "backend-profile")]
        let _profile = (target != Target::X86_64LinuxGnu)
            .then(|| crate::backend_profile::scope(crate::backend_profile::Stage::Debug));
        let frame_register = if target == Target::X86_64LinuxGnu {
            6
        } else {
            29
        };
        dwarf::emit_debug_info(
            out,
            format,
            frame_register,
            symbols,
            frames,
            emission.function_sections,
            flush_debug,
        );
    }
    match format {
        Format::Elf => elf_nonexecutable_stack(out),
        Format::MachO => out.directive(Directive::SubsectionsViaSymbols),
    }
    Ok(())
}

pub(crate) trait Sink: Write {
    fn directive(&mut self, d: Directive);
    fn label(&mut self, name: String);
    fn section(&mut self, segment: &str, name: &str, kind: SectionKind) {
        self.directive(Directive::Section {
            segment: segment.into(),
            name: name.into(),
            kind,
        });
    }
    fn debug_section(&mut self, format: Format, name: &str) {
        if format == Format::Elf {
            self.directive(Directive::ElfSection {
                name: format!(".debug_{name}"),
                flags: 0,
                nobits: false,
            });
        } else {
            self.section("__DWARF", &format!("__debug_{name}"), SectionKind::Debug);
        }
    }
    fn integer(&mut self, width: u8, expression: Expression) {
        self.directive(Directive::Integer {
            width,
            expression,
            got: false,
        });
    }
    fn number(&mut self, width: u8, value: impl Value) {
        self.integer(width, Expression::constant(value.value()));
    }
    fn bytes(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.directive(Directive::Bytes(bytes.to_vec()));
        }
    }
    fn cstring(&mut self, value: &str) {
        self.directive(Directive::CString(value.as_bytes().to_vec()));
    }
    fn leb(&mut self, signed: bool, expression: Expression) {
        self.directive(Directive::Leb { signed, expression });
    }
    fn align(&mut self, power: u32) {
        self.directive(Directive::Align(power.try_into().expect("valid alignment")));
    }
}
pub(crate) trait Value {
    fn value(self) -> i128;
}
macro_rules! values{($($t:ty),*)=>{$(impl Value for $t{fn value(self)->i128{self as i128}}impl Value for &$t{fn value(self)->i128{*self as i128}})*};}
values!(u8, u16, u32, u64, usize, i8, i16, i32, i64, i128, isize);
impl Sink for String {
    fn directive(&mut self, d: Directive) {
        writeln!(self, "\t{d}").unwrap();
    }
    fn label(&mut self, name: String) {
        writeln!(self, "{name}:").unwrap();
    }
}
