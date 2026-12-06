//! Data objects as assembler directives, shared by the targets.

use crate::Format;
use crate::metadata::{Directive, Expression, SectionKind, Sink};
use keel_ir::{DataInit, DataItem, DataObject};

/// Emits a data object into the section its contents call for:
///
/// - mutable and all zero: zero-fill (`__bss`), which takes no file space;
/// - mutable: `__DATA,__data`;
/// - constant with pointers: `__DATA,__const`, since the loader writes the
///   pointers at startup and then makes the pages read-only;
/// - constant without pointers: `__TEXT,__const`, read-only from the start;
/// - a literal C string: `__TEXT,__cstring`, where the linker merges equal
///   strings.
///
/// Objects are exported (`.globl`) unless local, like functions; hidden ones
/// are also `.private_extern`.
pub(crate) fn emit_macho(
    out: &mut impl Sink,
    data: &DataObject,
    init: &DataInit,
    symbols: &crate::symbols::Symbols<'_>,
) {
    let name = Format::MachO.symbol(&data.name);
    let alignment = init.align.trailing_zeros();
    if data.retain {
        out.directive(Directive::NoDeadStrip(name.clone()));
    }
    if data.thread_local {
        // The template is private implementation storage. An asm-renamed user
        // definition or import may legitimately use its customary spelling.
        // Appended '$' cannot collide with another template's unsuffixed name,
        // which always ends in '$tlv$init'. Check imports as well as definitions.
        let mut initial = format!("{}$tlv$init", data.name);
        while symbols.contains(&initial) {
            initial.push('$');
        }
        let initial = Format::MachO.symbol(&initial);
        if data.retain {
            out.directive(Directive::NoDeadStrip(initial.clone()));
        }
        if let Some(section) = data.section {
            let (segment, section) = section.as_str().split_once(',').unwrap();
            let kind = if init.is_zero() {
                SectionKind::ThreadZeroFill
            } else {
                SectionKind::ThreadData
            };
            out.section(segment, section, kind);
            out.align(alignment);
            out.label(initial.clone());
            if init.is_zero() {
                out.directive(Directive::Space(init.size()));
            } else {
                emit_items(out, init, Format::MachO);
            }
        } else if init.is_zero() {
            out.directive(Directive::ZeroFill {
                symbol: initial.clone(),
                size: init.size(),
                alignment: alignment as u8,
                thread_local: true,
            });
        } else {
            out.section("__DATA", "__thread_data", SectionKind::ThreadData);
            out.align(alignment);
            out.label(initial.clone());
            emit_items(out, init, Format::MachO);
        }
        out.section("__DATA", "__thread_vars", SectionKind::ThreadVariables);
        if !data.local {
            out.directive(Directive::Global(name.clone()));
        }
        if data.hidden {
            out.directive(Directive::PrivateExtern(name.clone()));
        }
        out.align(3);
        out.label(name);
        out.integer(8, Expression::symbol("__tlv_bootstrap"));
        out.number(8, 0);
        out.integer(8, Expression::symbol(initial));
        return;
    }
    if !data.local {
        out.directive(Directive::Global(name.clone()));
    }
    if data.hidden {
        out.directive(Directive::PrivateExtern(name.clone()));
    }
    if data.weak || data.weak_odr {
        out.directive(Directive::WeakDefinition(name.clone()));
    }
    if data.section.is_none() && !data.weak && !data.weak_odr && !init.constant && init.is_zero() {
        out.directive(Directive::ZeroFill {
            symbol: name,
            size: init.size(),
            alignment: alignment as u8,
            thread_local: false,
        });
        return;
    }
    let (segment, section) = match (init.constant, init.has_relocations()) {
        (false, _) => ("__DATA", "__data"),
        (true, true) => ("__DATA", "__const"),
        (true, false) => ("__TEXT", "__const"),
    };
    let (segment, section) = data
        .section
        .as_ref()
        .map(|s| s.as_str().split_once(',').unwrap())
        .unwrap_or((segment, section));
    if string_unit(data, init) == Some(1) {
        out.section("__TEXT", "__cstring", SectionKind::CString);
    } else {
        out.section(segment, section, SectionKind::Data);
    }
    out.align(alignment);
    out.label(name);
    emit_items(out, init, Format::MachO);
}
/// The character size of a literal that is one string of 1-, 2- or 4-byte
/// units ending in its only zero unit, as string-merging sections require.
fn string_unit(data: &DataObject, init: &DataInit) -> Option<u32> {
    let [DataItem::Bytes(bytes)] = init.items.as_slice() else {
        return None;
    };
    let unit = init.align as usize;
    if !data.literal || !matches!(unit, 1 | 2 | 4) || !bytes.len().is_multiple_of(unit) {
        return None;
    }
    let mut units = bytes.chunks(unit);
    let last = units.next_back()?;
    let zero = |u: &[u8]| u.iter().all(|&b| b == 0);
    (zero(last) && !units.any(zero)).then_some(init.align)
}
fn emit_items(out: &mut impl Sink, init: &DataInit, format: Format) {
    for item in &init.items {
        match item {
            DataItem::Bytes(bytes) => out.bytes(bytes),
            DataItem::Int { ty, value } => {
                let width = ty.bytes().unwrap_or(8);
                let bits = 8 * width;
                out.number(width as u8, (*value as u64) & (u64::MAX >> (64 - bits)));
            }
            DataItem::Zero(0) if format == Format::MachO => {}
            DataItem::Zero(n) => out.directive(Directive::Space(u64::from(*n))),
            DataItem::Ptr { symbol, addend } => out.integer(
                8,
                Expression::symbol(format.symbol(symbol)).with_addend(i128::from(*addend)),
            ),
            DataItem::RttiName { symbol } => match format {
                Format::MachO => out.integer(
                    8,
                    // Signed spelling encodes exactly the same modulo-2^64 addition.
                    Expression::symbol(format.symbol(symbol)).with_addend(i128::from(i64::MIN)),
                ),
                Format::Elf => unreachable!("RTTI tagging is rejected for ELF"),
            },
        }
    }
}

/// ELF puts a data object in the section its contents call for, as on
/// Mach-O: `.bss` (zero-fill), `.data`, `.data.rel.ro` (constant, but
/// with pointers the loader writes before making it read-only) or
/// `.rodata`. A thread-local goes in `.tbss` or `.tdata`, the image each
/// thread's copy is made from; the code finds its copy from the thread
/// pointer. Each symbol gets its type and size, which debuggers and
/// `nm` show. With `own`, a non-thread-local object without a section
/// attribute gets a section of its own, named after it. A literal string of
/// N-byte units goes in the mergeable `.rodata.strN.N`, as with clang.
pub(crate) fn emit_elf(out: &mut impl Sink, data: &DataObject, init: &DataInit, own: bool) {
    let name = data.name.clone();
    let (section, mut flags, mut nobits) = match (data.thread_local, init.constant, init.is_zero())
    {
        (true, _, true) => (".tbss", 0x403, true),
        (true, _, false) => (".tdata", 0x403, false),
        (false, false, true) => (".bss", 3, true),
        (false, false, false) => (".data", 3, false),
        (false, true, _) if init.has_relocations() => (".data.rel.ro", 3, false),
        _ => (".rodata", 2, false),
    };
    if let Some(section) = data.section {
        use keel_ir::section::Placement;
        match section.initialized_storage(Placement::for_object(data.thread_local, init)) {
            Placement::Data => nobits = false,
            Placement::ReadOnly => {
                flags = 2;
                nobits = false;
            }
            _ => {}
        }
    }
    let custom = data.section.map(|s| s.as_str().to_owned());
    let section = custom.unwrap_or_else(|| {
        if data.retain {
            format!("{section}.keel.retain.{}", data.name)
        } else if own && !data.thread_local && !data.weak_odr {
            format!("{section}.{}", data.name)
        } else {
            section.into()
        }
    });
    let note = data.section.is_some_and(|section| {
        section.initialized_storage(keel_ir::section::Placement::for_object(
            data.thread_local,
            init,
        )) == keel_ir::section::Placement::Note
    });
    if let Some(unit) = string_unit(data, init) {
        out.directive(Directive::ElfSectionMetadata {
            name: format!(".rodata.str{unit}.{unit}"),
            // SHF_ALLOC | SHF_MERGE | SHF_STRINGS
            flags: 0x32,
            nobits: false,
            entry_size: unit.into(),
            group: None,
        });
    } else if note {
        out.directive(Directive::ElfNoteSection {
            name: section,
            retain: data.retain,
        });
        nobits = false;
    } else if data.weak_odr {
        out.directive(Directive::ElfSectionMetadata {
            name: format!("{section}.{}", data.name),
            flags: flags | 0x200,
            nobits,
            entry_size: 0,
            group: Some(data.name.clone()),
        });
    } else {
        out.directive(Directive::ElfSection {
            name: section,
            flags: flags | if data.retain { 0x200000 } else { 0 },
            nobits,
        });
    }
    // `.weak` alone makes the symbol global.
    if !data.local && !data.weak && !data.weak_odr {
        out.directive(Directive::Global(name.clone()));
    }
    if data.hidden {
        out.directive(Directive::ElfHidden(name.clone()));
    }
    if data.weak || data.weak_odr {
        out.directive(Directive::ElfWeak(name.clone()));
    }
    out.directive(Directive::ElfType {
        name: name.clone(),
        function: false,
    });
    out.directive(Directive::Size {
        name: name.clone(),
        expression: Expression::constant(init.size().into()),
    });
    out.align(init.align.trailing_zeros());
    out.label(name);
    if nobits {
        out.directive(Directive::Space(init.size()));
    } else {
        emit_items(out, init, Format::Elf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_ir::Type;

    #[test]
    fn item_directives_preserve_format_specific_zero_and_symbol_spelling() {
        let init = DataInit {
            constant: true,
            align: 1,
            items: vec![
                DataItem::Bytes(vec![0, 255]),
                DataItem::Int {
                    ty: Type::I8,
                    value: -1,
                },
                DataItem::Int {
                    ty: Type::I16,
                    value: -2,
                },
                DataItem::Zero(0),
                DataItem::Zero(3),
                DataItem::Ptr {
                    symbol: "value".into(),
                    addend: 7,
                },
            ],
        };
        let mut macho = String::new();
        emit_items(&mut macho, &init, Format::MachO);
        assert_eq!(
            macho,
            "\t.byte\t0, 255\n\t.byte\t255\n\t.short\t65534\n\t.space\t3\n\t.quad\t_value+7\n"
        );
        let mut elf = String::new();
        emit_items(&mut elf, &init, Format::Elf);
        assert_eq!(
            elf,
            "\t.byte\t0, 255\n\t.byte\t255\n\t.short\t65534\n\t.space\t0\n\t.space\t3\n\t.quad\tvalue+7\n"
        );
    }

    #[test]
    fn literal_strings_go_in_merging_sections_with_private_labels() {
        let literal = |bytes: &[u8], align| DataObject {
            name: ".L.str.0".into(),
            local: true,
            literal: true,
            init: Some(DataInit {
                constant: true,
                align,
                items: vec![DataItem::Bytes(bytes.to_vec())],
            }),
            ..DataObject::default()
        };
        let module = keel_ir::Module::default();
        let symbols = crate::symbols::Symbols::new(&module);
        let macho = |data: DataObject| {
            let mut out = String::new();
            emit_macho(&mut out, &data, data.init.as_ref().unwrap(), &symbols);
            out
        };
        let elf = |data: DataObject| {
            let mut out = String::new();
            emit_elf(&mut out, &data, data.init.as_ref().unwrap(), true);
            out
        };
        let text = macho(literal(b"hi\0", 1));
        assert!(text.contains("__TEXT,__cstring,cstring_literals"), "{text}");
        assert!(text.contains("l_.str.0:"), "{text}");
        // An interior NUL, a missing terminator or a plain constant stays in
        // __const.
        for data in [
            literal(b"a\0b\0", 1),
            literal(b"ab", 1),
            DataObject {
                literal: false,
                ..literal(b"hi\0", 1)
            },
        ] {
            let text = macho(data);
            assert!(text.contains("__TEXT,__const"), "{text}");
        }
        let text = elf(literal(b"hi\0", 1));
        assert!(
            text.contains(".rodata.str1.1\",\"aMS\",@progbits,1"),
            "{text}"
        );
        assert!(text.contains(".L.str.0:"), "{text}");
        let text = elf(literal(b"h\0i\0\0\0", 2));
        assert!(
            text.contains(".rodata.str2.2\",\"aMS\",@progbits,2"),
            "{text}"
        );
        let text = elf(literal(b"h\0\0\0i\0", 2));
        assert!(text.contains(".rodata..L.str.0\""), "{text}");
    }
}
