use super::{object as obj, value};
use keel_link::elf;
use object::{Object, ObjectSection, ObjectSymbol};

fn link(objects: &[Vec<u8>]) -> Result<elf::Executable, keel_link::Error> {
    super::link_with("crt.o", objects, Default::default())
}
fn word(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}
fn pointer(exe: &[u8], file: &object::File<'_>, name: &str) -> u64 {
    word(exe, super::file_at(exe, value(file, name)))
}
fn interface() -> Vec<u8> {
    let mut image=link(&[obj(".text\n.globl _start\n_start: ret\n.data\n.globl _DYNAMIX\n_DYNAMIX: .quad 0\n.section .dynamic,\"aw\",@progbits\n.quad 0,0\n")]).unwrap().bytes;
    let f = object::File::parse(image.as_slice()).unwrap();
    let dynamic = f.section_by_name(".dynamic").unwrap().index().0;
    let sym = f.section_by_name(".symtab").unwrap().index().0;
    let strings = f.section_by_name(".strtab").unwrap().index().0;
    let shoff = word(&image, 40) as usize;
    image[16..18].copy_from_slice(&3u16.to_le_bytes());
    image[shoff + sym * 64 + 4..shoff + sym * 64 + 8].copy_from_slice(&11u32.to_le_bytes());
    image[shoff + dynamic * 64 + 4..shoff + dynamic * 64 + 8].copy_from_slice(&6u32.to_le_bytes());
    image[shoff + dynamic * 64 + 40..shoff + dynamic * 64 + 44]
        .copy_from_slice(&(strings as u32).to_le_bytes());
    image[shoff + dynamic * 64 + 56..shoff + dynamic * 64 + 64]
        .copy_from_slice(&16u64.to_le_bytes());
    image
}
fn archive(member: Vec<u8>) -> Vec<u8> {
    let mut bytes = b"!<arch>\n".to_vec();
    bytes.extend_from_slice(
        format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            "fake.o/",
            0,
            0,
            0,
            "100644",
            member.len()
        )
        .as_bytes(),
    );
    bytes.extend_from_slice(&member);
    if !bytes.len().is_multiple_of(2) {
        bytes.push(b'\n');
    }
    bytes
}
#[test]
fn got_declarations_and_supported_references_use_a_hidden_internal_anchor() {
    let source = obj(
        ".text\n.globl _start\n_start:\nmov rax,qword ptr [rip+_GLOBAL_OFFSET_TABLE_@GOTPCREL]\nret\n.data\n.globl got_pointer\ngot_pointer: .quad _GLOBAL_OFFSET_TABLE_\n",
    );
    for objects in [vec![source.clone()], vec![source, interface()]] {
        let exe = link(&objects).unwrap();
        let f = object::File::parse(exe.bytes.as_slice()).unwrap();
        let got = f.section_by_name(".got").unwrap();
        assert_eq!(pointer(&exe.bytes, &f, "got_pointer"), got.address());
        assert_eq!(word(got.data().unwrap(), 0), got.address());
        assert_eq!(value(&f, "_GLOBAL_OFFSET_TABLE_"), got.address());
        let s = f
            .symbols()
            .find(|s| s.name().unwrap() == "_GLOBAL_OFFSET_TABLE_")
            .unwrap();
        assert!(matches!(
            s.flags(),
            object::SymbolFlags::Elf { st_other: 2, .. }
        ));
        assert!(
            !f.dynamic_symbols()
                .any(|s| s.name().unwrap() == "_GLOBAL_OFFSET_TABLE_")
        );
    }
    let decl = obj(".text\n.globl _start\n_start: ret\n.globl _GLOBAL_OFFSET_TABLE_\n");
    assert!(link(&[decl]).is_ok());
}
#[test]
fn dynamic_anchor_is_nonpreemptible_and_static_weak_reference_stays_zero() {
    let source = obj(
        ".text\n.globl _start\n_start:\nmov rax,qword ptr [rip+_DYNAMIC@GOTPCREL]\nret\n.hidden _DYNAMIC\n.data\n.globl dynamic_pointer\ndynamic_pointer: .quad _DYNAMIC\n",
    );
    let err = link(std::slice::from_ref(&source)).unwrap_err();
    assert!(err.contains("requires dynamically linked output"), "{err}");
    let exe = link(&[source, interface()]).unwrap();
    let f = object::File::parse(exe.bytes.as_slice()).unwrap();
    let dynamic = f.section_by_name(".dynamic").unwrap();
    let debug: Vec<_> = dynamic
        .data()
        .unwrap()
        .as_chunks::<16>()
        .0
        .iter()
        .filter(|tag| word(*tag, 0) == u64::from(object::elf::DT_DEBUG))
        .collect();
    assert_eq!(debug.len(), 1);
    assert_eq!(word(debug[0], 8), 0);
    assert!(matches!(
        dynamic.flags(),
        object::SectionFlags::Elf { sh_flags: 3 }
    ));
    assert_eq!(
        pointer(&exe.bytes, &f, "dynamic_pointer"),
        dynamic.address()
    );
    assert_eq!(
        word(f.section_by_name(".got").unwrap().data().unwrap(), 0),
        dynamic.address()
    );
    assert_eq!(value(&f, "_DYNAMIC"), dynamic.address());
    assert!(!f.dynamic_symbols().any(|s| s.name().unwrap() == "_DYNAMIC"));
    let weak = obj(
        ".text\n.globl _start\n_start: ret\n.weak _DYNAMIC\n.data\n.globl weak_pointer\nweak_pointer: .quad _DYNAMIC\n",
    );
    let exe = link(&[weak]).unwrap();
    let f = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(pointer(&exe.bytes, &f, "weak_pointer"), 0);
}
#[test]
fn linker_owned_names_neither_pull_archive_members_nor_accept_input_definitions() {
    let main = obj(".text\n.globl _start\n_start: ret\n.globl _GLOBAL_OFFSET_TABLE_\n");
    let fake = archive(obj(
        ".text\n.globl _start,_GLOBAL_OFFSET_TABLE_\n_start: ret\n_GLOBAL_OFFSET_TABLE_: ret\n",
    ));
    assert!(link(&[main.clone(), fake]).is_ok());
    for name in ["_GLOBAL_OFFSET_TABLE_", "_DYNAMIC"] {
        for declaration in [
            format!(".globl {name}\n.set {name},42\n"),
            format!(".comm {name},8,8\n"),
            format!(".text\n.weak {name}\n{name}: ret\n"),
        ] {
            let err = link(&[main.clone(), obj(&declaration)]).unwrap_err();
            assert!(err.contains("reserved linker-owned symbol"), "{err}");
        }
    }
}
#[test]
fn unsupported_got_base_relocations_are_not_enabled_by_the_new_anchor() {
    let mut input = obj(
        ".text\n.globl _start\n_start: mov rax,qword ptr [rip+_GLOBAL_OFFSET_TABLE_@GOTPCREL]\nret\n",
    );
    let f = object::File::parse(input.as_slice()).unwrap();
    let at = f
        .section_by_name(".rela.text")
        .unwrap()
        .file_range()
        .unwrap()
        .0 as usize;
    input[at + 8..at + 12].copy_from_slice(&26u32.to_le_bytes());
    let err = link(&[input]).unwrap_err();
    assert!(err.contains("unsupported x86-64 relocation 26"), "{err}");
}
#[test]
fn empty_clone_tables_share_one_address_despite_intervening_arrays_and_data() {
    let a = obj(
        ".text\n.globl _start\n_start: ret\n.section .tm_clone_table,\"aw\",@progbits\n.p2align 3\nlist:\n.data\n.globl list_pointer\nlist_pointer: .quad list\n.section .init_array,\"aw\",@init_array\n.p2align 3\n.quad _start\n",
    );
    let b = obj(
        ".data\n.zero 120\n.section .tm_clone_table,\"aw\",@progbits\n.p2align 3\n.globl __TMC_END__\n.hidden __TMC_END__\n__TMC_END__:\n",
    );
    let exe = link(&[a, b, interface()]).unwrap();
    let f = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(
        pointer(&exe.bytes, &f, "list_pointer"),
        value(&f, "__TMC_END__")
    );
    // Both empty contributions share one empty output section.
    let tables: Vec<_> = f
        .sections()
        .filter(|s| s.name().unwrap() == ".tm_clone_table")
        .collect();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].size(), 0);
    assert_eq!(tables[0].address(), value(&f, "__TMC_END__"));
    let bad = obj(
        ".text\n.globl _start\n_start: ret\n.section .tm_clone_table,\"aw\",@progbits\n.p2align 3\n.quad 0,0\n",
    );
    assert!(
        link(&[bad])
            .unwrap_err()
            .contains("currently requires empty")
    );
}

#[test]
fn shared_library_imports_cannot_use_hidden_executable_anchors() {
    let mut library = interface();
    let f = object::File::parse(library.as_slice()).unwrap();
    let sym = f
        .dynamic_symbols()
        .find(|s| s.name().unwrap() == "_DYNAMIX")
        .unwrap();
    let index = sym.index().0;
    let at = f
        .section_by_name(".symtab")
        .unwrap()
        .file_range()
        .unwrap()
        .0 as usize
        + index * 24;
    library[at + 6..at + 8].copy_from_slice(&0u16.to_le_bytes());
    let name = library.windows(9).position(|w| w == b"_DYNAMIX\0").unwrap();
    library[name..name + 9].copy_from_slice(b"_DYNAMIC\0");
    let err = link(&[obj(".text\n.globl _start\n_start: ret\n"), library]).unwrap_err();
    assert!(
        err.contains("shared library requires reserved linker-owned symbol `_DYNAMIC`"),
        "{err}"
    );
}

// Keel's assembler does not emit GNU symbol types or bindings.
fn gnu_object(source: &str, name: &str, info: u8) -> Vec<u8> {
    let mut bytes = obj(source);
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let symtab = file
        .section_by_name(".symtab")
        .unwrap()
        .file_range()
        .unwrap()
        .0 as usize;
    let index = file.symbol_by_name(name).unwrap().index().0;
    bytes[symtab + index * 24 + 4] = info;
    bytes[7] = object::elf::ELFOSABI_GNU;
    bytes
}

const IFUNC: u8 = (object::elf::STB_GLOBAL << 4) | object::elf::STT_GNU_IFUNC;

#[test]
fn static_ifunc_calls_and_pointers_share_one_slot_after_archive_selection() {
    let main = obj(
        ".text\n.globl _start\n_start:\ncall dispatch\nmov rax,qword ptr [rip+dispatch@GOTPCREL]\nret\n\
         .data\n.globl pointer\npointer: .quad dispatch,__rela_iplt_start,__rela_iplt_end\n",
    );
    let member = archive(gnu_object(
        ".text\n.globl dispatch\ndispatch: ret\n",
        "dispatch",
        IFUNC,
    ));
    let inputs = [main, member];
    for relax_got in [false, true] {
        let image = super::link_with(
            "ifunc.o",
            &inputs,
            elf::Options {
                relax_got,
                ..Default::default()
            },
        )
        .unwrap()
        .bytes;
        let f = object::File::parse(image.as_slice()).unwrap();
        let rela = f.section_by_name(".rela.plt").unwrap();
        let slot = f.section_by_name(".got.plt").unwrap();
        let plt = f.section_by_name(".plt").unwrap();
        assert_eq!(image[7], object::elf::ELFOSABI_GNU);
        assert!(f.section_by_name(".dynamic").is_none());
        assert_eq!(value(&f, "__rela_iplt_start"), rela.address());
        assert_eq!(value(&f, "__rela_iplt_end"), rela.address() + 24);
        assert_eq!(rela.size(), 24);
        let record = rela.data().unwrap();
        assert_eq!(word(record, 0), slot.address());
        assert_eq!(word(record, 8), u64::from(object::elf::R_X86_64_IRELATIVE));
        assert_eq!(word(record, 16), value(&f, "dispatch"));
        assert!(matches!(
            slot.flags(),
            object::SectionFlags::Elf { sh_flags: 3 }
        ));
        assert_eq!(slot.data().unwrap(), &[0; 8]);
        assert_eq!(pointer(&image, &f, "pointer"), plt.address());
        let target = |pc: u64| {
            let at = super::file_at(&image, pc);
            let disp = i32::from_le_bytes(image[at..at + 4].try_into().unwrap());
            (pc + 4).checked_add_signed(i64::from(disp)).unwrap()
        };
        assert_eq!(&plt.data().unwrap()[..2], &[0xff, 0x25]);
        assert_eq!(target(plt.address() + 2), slot.address());
        assert_eq!(target(f.entry() + 1), plt.address());
        let load = target(f.entry() + 8);
        assert_eq!(
            if relax_got {
                load
            } else {
                super::word(&image, load)
            },
            plt.address()
        );
    }
}

#[test]
fn static_ifunc_needs_a_resolver_and_startup_and_only_live_references_get_slots() {
    let dispatch = gnu_object(".text\n.globl dispatch\ndispatch: ret\n", "dispatch", IFUNC);
    let caller =
        obj(".text\n.globl _start\n_start: ret\n.data\n.quad dispatch,__rela_iplt_start\n");
    let inputs = [caller, dispatch.clone()];
    let error = link(&inputs).unwrap_err();
    assert!(error.contains("__rela_iplt_end"), "{error}");
    let image = super::link_with(
        "gc.o",
        &inputs,
        elf::Options {
            gc_sections: true,
            ..Default::default()
        },
    )
    .unwrap()
    .bytes;
    assert!(
        object::File::parse(image.as_slice())
            .unwrap()
            .section_by_name(".rela.plt")
            .is_none()
    );
    let bad = gnu_object(
        ".data\n.globl dispatch\ndispatch: .quad 0\n",
        "dispatch",
        IFUNC,
    );
    assert!(link(&[bad]).unwrap_err().contains("inside executable code"));
    assert!(
        link(&[gnu_object(
            ".text\n.globl _start\n_start: ret\n",
            "_start",
            IFUNC
        )])
        .unwrap_err()
        .contains("program entry")
    );
    for options in [
        elf::Options {
            pie: true,
            ..Default::default()
        },
        elf::Options {
            shared: true,
            ..Default::default()
        },
        elf::Options {
            script: Some("SECTIONS { .text : { *(.text) } }".into()),
            ..Default::default()
        },
    ] {
        let error = super::link_with("ifunc.o", &inputs, options).unwrap_err();
        assert!(error.contains("static x86-64"), "{error}");
    }
    let error = link(&[dispatch, interface()]).unwrap_err();
    assert!(error.contains("static x86-64"), "{error}");
}

#[test]
fn static_gnu_unique_objects_keep_their_binding_and_obey_strong_definition_rules() {
    let info = (object::elf::STB_GNU_UNIQUE << 4) | object::elf::STT_OBJECT;
    let unique = gnu_object(".data\n.globl value\nvalue: .quad 42\n", "value", info);
    let caller =
        obj(".text\n.globl _start\n_start: ret\n.data\n.globl pointer\npointer: .quad value\n");
    let image = link(&[caller.clone(), archive(unique.clone())])
        .unwrap()
        .bytes;
    let f = object::File::parse(image.as_slice()).unwrap();
    assert_eq!(image[7], object::elf::ELFOSABI_GNU);
    let symbol = f.symbol_by_name("value").unwrap();
    assert!(matches!(symbol.flags(), object::SymbolFlags::Elf { st_info, .. } if st_info == info));
    assert_eq!(pointer(&image, &f, "pointer"), symbol.address());
    assert_eq!(pointer(&image, &f, "value"), 42);
    let error = link(&[caller.clone(), unique.clone(), unique.clone()]).unwrap_err();
    assert!(error.contains("duplicate definition"), "{error}");
    let error = link(&[caller, unique, interface()]).unwrap_err();
    assert!(error.contains("static x86-64"), "{error}");
}

#[test]
fn static_startup_bounds_follow_priority_order_and_allow_empty_tables() {
    let image = link(&[obj(
        ".text\n.globl _start\n_start: ret\n\
         .data\n.quad __ehdr_start,__init_array_start,__init_array_end,__preinit_array_start,__preinit_array_end,__rela_iplt_start,__rela_iplt_end\n\
         .section .init_array,\"aw\",@init_array\n.p2align 3\n.quad 2\n\
         .section .init_array.42,\"aw\",@init_array\n.p2align 3\n.quad 1\n",
    )]).unwrap().bytes;
    let file = object::File::parse(image.as_slice()).unwrap();
    assert_eq!(super::file_at(&image, value(&file, "__ehdr_start")), 0);
    let start = value(&file, "__init_array_start");
    assert_eq!(value(&file, "__init_array_end"), start + 16);
    assert_eq!(super::word(&image, start), 1);
    assert_eq!(super::word(&image, start + 8), 2);
    for name in ["__preinit_array", "__rela_iplt"] {
        assert_eq!(
            value(&file, &format!("{name}_start")),
            value(&file, &format!("{name}_end"))
        );
    }
    assert!(file.section_by_name(".rela.plt").is_none());
}

#[test]
fn pie_and_shared_without_needed_resolve_strong_dynamic_symbol() {
    let input = obj(".text\n.globl _start\n_start: ret\n.data\n.globl ptr\nptr: .quad _DYNAMIC\n");
    for (pie, shared) in [(true, false), (false, true)] {
        let exe = super::link_with(
            "dyn.o",
            std::slice::from_ref(&input),
            elf::Options {
                pie,
                shared,
                ..Default::default()
            },
        )
        .unwrap();
        let f = object::File::parse(exe.bytes.as_slice()).unwrap();
        let dynamic = f.section_by_name(".dynamic").unwrap().address();
        assert_eq!(pointer(&exe.bytes, &f, "ptr"), dynamic);
    }
}
