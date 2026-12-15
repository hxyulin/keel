use keel_link::{Dylib, Executable, Input, ObjectInput, Options};
use object::{Object, ObjectSection, ObjectSymbol};

fn options(icf: bool, dead_strip: bool) -> Options {
    Options {
        icf,
        dead_strip,
        dylibs: vec![Dylib {
            install_name: "/usr/lib/libSystem.B.dylib".into(),
            exports: ["_puts", "_p0", "_p1", "_typeinfo"].into_iter().collect(),
            weak_exports: Default::default(),
        }],
        ..Default::default()
    }
}
fn link_with(sources: &[&str], options: Options) -> Executable {
    let objects: Vec<_> = sources
        .iter()
        .map(|source| {
            keel_asm::assemble_object(&format!(".subsections_via_symbols\n{source}")).unwrap()
        })
        .collect();
    let inputs: Vec<_> = objects
        .iter()
        .map(|bytes| Input {
            name: "icf.o",
            bytes,
        })
        .collect();
    keel_link::link(&inputs, options).unwrap()
}
fn link(sources: &[&str], icf: bool) -> Executable {
    link_with(sources, options(icf, true))
}
fn symbol(exe: &Executable, name: &str) -> u64 {
    object::File::parse(exe.bytes.as_slice())
        .unwrap()
        .symbols()
        .find(|s| s.name() == Ok(name))
        .unwrap_or_else(|| panic!("{name} missing"))
        .address()
}
fn section(exe: &Executable, name: &str) -> Vec<u8> {
    object::File::parse(exe.bytes.as_slice())
        .unwrap()
        .section_by_name(name)
        .map_or(Vec::new(), |s| s.data().unwrap().to_vec())
}
fn same(exe: &Executable, a: &str, b: &str) -> bool {
    symbol(exe, a) == symbol(exe, b)
}
/// The addresses in `LC_FUNCTION_STARTS`.
fn function_starts(exe: &Executable) -> Vec<u64> {
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let object::File::MachO64(macho) = &file else {
        panic!("not a Mach-O image");
    };
    use object::read::macho::{LoadCommandVariant, MachHeader};
    let endian = macho.endian();
    let mut commands = macho
        .macho_header()
        .load_commands(endian, exe.bytes.as_slice(), 0)
        .unwrap();
    let mut starts = Vec::new();
    while let Some(command) = commands.next().unwrap() {
        if let LoadCommandVariant::LinkeditData(data) = command.variant().unwrap()
            && command.cmd() == object::macho::LC_FUNCTION_STARTS
        {
            let at = data.dataoff.get(endian) as usize;
            let table = &exe.bytes[at..at + data.datasize.get(endian) as usize];
            let mut address = 0x1_0000_0000u64;
            let (mut delta, mut shift) = (0u64, 0);
            for &byte in table {
                delta |= u64::from(byte & 127) << shift;
                shift += 7;
                if byte & 128 == 0 {
                    if delta == 0 {
                        break;
                    }
                    address += delta;
                    starts.push(address);
                    (delta, shift) = (0, 0);
                }
            }
        }
    }
    starts
}
/// `_main` calls every function in `names`, so that each is live.
fn main_calling(names: &[&str]) -> String {
    let calls: String = names.iter().map(|n| format!("bl {n}\n")).collect();
    format!(
        ".globl _main\n_main:\nstp x29,x30,[sp,#-16]!\n{calls}ldp x29,x30,[sp],#16\nmov w0,#0\nret\n"
    )
}

const BODY: &str = "ldr x10,[x0]\nadd x0,x10,#31\nret\n";

/// Identical functions share one copy, in one object and across objects.
/// Every name stays and takes the address of the first copy. Folding is
/// off unless asked for, with or without dead stripping.
#[test]
fn identical_functions_share_the_first_copy() {
    let first = format!(
        "{}.globl _first\n_first:\n{BODY}.globl _second\n_second:\n{BODY}_local:\n{BODY}.globl _other\n_other:\nldr x10,[x0]\nadd x0,x10,#32\nret\n.data\n.globl _table\n.no_dead_strip _table\n_table:\n.quad _first, _second, _local, _other, _third\n",
        main_calling(&["_first", "_second", "_local", "_other", "_third"])
    );
    let second = format!(".globl _third\n_third:\n{BODY}");
    let sources = [first.as_str(), second.as_str()];
    for dead_strip in [false, true] {
        let off = link_with(&sources, options(false, dead_strip));
        let on = link_with(&sources, options(true, dead_strip));
        for name in ["_second", "_local", "_third"] {
            assert!(!same(&off, "_first", name), "{name}");
            assert!(same(&on, "_first", name), "{name}");
        }
        assert!(!same(&on, "_first", "_other"));
        assert_eq!(section(&off, "__text").len(), 36 + 5 * 12);
        assert_eq!(section(&on, "__text").len(), 36 + 2 * 12);
        // Pointers to folded functions hold the address of the copy.
        let table = section(&on, "__data");
        let entry = |i: usize| {
            u64::from_le_bytes(table[i * 8..i * 8 + 8].try_into().unwrap()) & 0xffff_ffff
        };
        let kept = symbol(&on, "_first") - 0x1_0000_0000;
        assert_eq!([entry(0), entry(1), entry(2), entry(4)], [kept; 4]);
        assert_ne!(entry(3), kept);
    }
}

/// Functions that differ only in calls to functions that fold also fold,
/// as do identical recursive functions and identical cycles. A difference
/// further down the calls keeps the callers apart.
#[test]
fn folding_follows_the_functions_that_fold() {
    let pair = |n: u32| {
        format!(
            "_leaf{n}:\nadd x0,x0,#1\nret\n_mid{n}:\nb _leaf{n}\n_top{n}:\nmov x1,#3\nb _mid{n}\n\
             _rec{n}:\ncbz x0,Lrec{n}\nsub x0,x0,#1\nb _rec{n}\nLrec{n}:\nret\n\
             _ping{n}:\nmov x1,#1\nb _pong{n}\n_pong{n}:\nmov x1,#2\nb _ping{n}\n\
             _end{n}:\nsub x0,x0,#{n}\nret\n_via{n}:\nmov x2,#5\nb _end{n}\n_far{n}:\nmov x2,#6\nb _via{n}\n"
        )
    };
    let names: Vec<String> = [1, 2]
        .iter()
        .flat_map(|n| {
            ["_top", "_rec", "_ping", "_far"]
                .iter()
                .map(move |name| format!("{name}{n}"))
        })
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let source = format!("{}{}{}", main_calling(&names), pair(1), pair(2));
    let exe = link(&[&source], true);
    for name in ["_leaf", "_mid", "_top", "_rec", "_ping", "_pong"] {
        assert!(
            same(&exe, &format!("{name}1"), &format!("{name}2")),
            "{name}"
        );
    }
    assert!(!same(&exe, "_ping1", "_pong1"));
    for name in ["_end", "_via", "_far"] {
        assert!(
            !same(&exe, &format!("{name}1"), &format!("{name}2")),
            "{name}"
        );
    }
    let off = link(&[&source], false);
    assert_eq!(
        section(&off, "__text").len() - section(&exe, "__text").len(),
        4 * (2 + 1 + 2 + 4 + 2 + 2)
    );
}

/// Two chains in which each function calls the next one fold from their far
/// ends back, however long they are. A difference at the far end keeps every
/// link of the chains apart.
#[test]
fn chains_fold_at_any_depth() {
    const DEPTH: usize = 5000;
    let chain = |name: &str, last: u32| {
        let mut source = String::new();
        for i in 0..DEPTH {
            source += &format!("{name}{i}:\nb {name}{}\n", i + 1);
        }
        source + &format!("{name}{DEPTH}:\nmov w0,#{last}\nret\n")
    };
    for (last, folds) in [(1, true), (2, false)] {
        let source = format!(
            "{}{}{}",
            main_calling(&["_a0", "_b0"]),
            chain("_a", 1),
            chain("_b", last)
        );
        let on = link(&[&source], true);
        assert!(on.warnings.is_empty(), "{:?}", on.warnings);
        for i in [0, 1, DEPTH - 1, DEPTH] {
            assert_eq!(
                same(&on, &format!("_a{i}"), &format!("_b{i}")),
                folds,
                "{i}"
            );
        }
        assert!(!same(&on, "_a0", "_a1"));
        let off = link(&[&source], false);
        assert_eq!(
            section(&off, "__text").len() - section(&on, "__text").len(),
            if folds { 4 * DEPTH + 8 } else { 0 }
        );
    }
}

/// Equal bytes are not enough: the fixups must have the same kinds and
/// addends and reach the same imports, data and unfolded code.
#[test]
fn different_targets_and_addends_do_not_fold() {
    let names = [
        "_import1", "_import2", "_import3", "_data1", "_data2", "_data3", "_datum1", "_datum2",
        "_got1", "_got2",
    ];
    let source = format!(
        "{}_import1:\nb _puts\n_import2:\nb _p0\n_import3:\nb _puts\n\
         _data1:\nadrp x0,_data@PAGE\nadd x0,x0,_data@PAGEOFF\nret\n\
         _data2:\nadrp x0,_data@PAGE+8\nadd x0,x0,_data@PAGEOFF+8\nret\n\
         _data3:\nadrp x0,_data@PAGE\nadd x0,x0,_data@PAGEOFF\nret\n\
         _datum1:\nadrp x0,_one@PAGE\nadd x0,x0,_one@PAGEOFF\nret\n\
         _datum2:\nadrp x0,_two@PAGE\nadd x0,x0,_two@PAGEOFF\nret\n\
         _got1:\nadrp x0,_one@GOTPAGE\nldr x0,[x0,_one@GOTPAGEOFF]\nret\n\
         _got2:\nadrp x0,_one@GOTPAGE\nldr x0,[x0,_one@GOTPAGEOFF]\nret\n\
         .section __TEXT,__const\n_one:\n.quad 7\n_two:\n.quad 7\n\
         .data\n_data:\n.quad 1, 2\n",
        main_calling(&names)
    );
    let exe = link(&[&source], true);
    assert!(same(&exe, "_import1", "_import3"));
    assert!(!same(&exe, "_import1", "_import2"));
    assert!(same(&exe, "_data1", "_data3"));
    assert!(!same(&exe, "_data1", "_data2"));
    // Named constants keep their own addresses, and so do the functions
    // that name them.
    assert!(!same(&exe, "_one", "_two"));
    assert!(!same(&exe, "_datum1", "_datum2"));
    assert!(same(&exe, "_got1", "_got2"));
}

/// A public weak definition is reached by name, through a slot that dyld
/// may bind to another image's copy. Callers of two equal ones therefore
/// stay apart. A private one is reached directly, so its callers fold.
#[test]
fn callers_of_public_weak_definitions_stay_apart() {
    let twins = |a: &str, b: &str, visibility: &str| {
        format!(
            "{visibility} {a}, {b}\n.weak_definition {a}\n.weak_definition {b}\n{a}:\n{BODY}{b}:\n{BODY}"
        )
    };
    let source = format!(
        "{}{}{}_public1:\nmov x1,#3\nb _wa\n_public2:\nmov x1,#3\nb _wb\n\
         _private1:\nmov x1,#4\nb _ha\n_private2:\nmov x1,#4\nb _hb\n",
        main_calling(&["_public1", "_public2", "_private1", "_private2"]),
        twins("_wa", "_wb", ".globl"),
        twins("_ha", "_hb", ".private_extern"),
    );
    let exe = link(&[&source], true);
    assert!(!same(&exe, "_public1", "_public2"));
    assert!(same(&exe, "_private1", "_private2"));
    // A strong definition in another object replaces one of the twins.
    let strong = ".globl _wb\n_wb:\nmov w0,#77\nret\n";
    let exe = link(&[&source, strong], true);
    assert!(!same(&exe, "_public1", "_public2"));
    assert!(!same(&exe, "_wa", "_wb"));
}

/// An import is bound weakly only while every reference to it is weak.
/// Folding a strong reference into a weak one would lose the strong one.
#[test]
fn weak_and_strong_references_to_an_import_stay_apart() {
    let caller = |name: &str| format!(".globl {name}\n{name}:\nmov x1,#5\nb _p1\n");
    let weak = format!(
        "{}.weak_reference _p1\n{}",
        main_calling(&["_weak", "_strong1", "_strong2"]),
        caller("_weak")
    );
    let exe = link(&[&weak, &caller("_strong1"), &caller("_strong2")], true);
    assert!(!same(&exe, "_weak", "_strong1"));
    assert!(same(&exe, "_strong1", "_strong2"));
}

/// Equal code with equal unwind records still differs when the records
/// describe different instructions of it.
#[test]
fn unwind_records_at_different_function_offsets_stay_apart() {
    // Each record covers two instructions: the first two, or the last two.
    let early = |name: &str| {
        format!("{name}:\n.cfi_startproc\nadd x0,x0,#1\nadd x0,x0,#2\n.cfi_endproc\nret\n")
    };
    let late = |name: &str| {
        format!("{name}:\nadd x0,x0,#1\n.cfi_startproc\nadd x0,x0,#2\nret\n.cfi_endproc\n")
    };
    let source = format!(
        "{}{}{}{}{}",
        main_calling(&["_early1", "_early2", "_late1", "_late2"]),
        early("_early1"),
        late("_late1"),
        early("_early2"),
        late("_late2"),
    );
    for dead_strip in [false, true] {
        let off = link_with(&[&source], options(false, dead_strip));
        let on = link_with(&[&source], options(true, dead_strip));
        assert!(same(&on, "_early1", "_early2"));
        assert!(same(&on, "_late1", "_late2"));
        assert!(!same(&on, "_early1", "_late1"));
        assert_eq!(
            section(&off, "__text").len() - section(&on, "__text").len(),
            2 * 12
        );
    }
}

/// Folding alone reports the errors of the atom graph under its own name,
/// and leaves an input's name alone when that holds the other option's.
#[test]
fn errors_name_the_option_that_was_asked_for() {
    // A compact unwind record whose function field has no relocation.
    let object = keel_asm::assemble_object(
        ".subsections_via_symbols\n.globl _main\n_main:\nret\n\
         .section __LD,__compact_unwind\n.quad 0\n.long 4\n.long 0x02000000\n.quad 0\n.quad 0\n",
    )
    .unwrap();
    let message = |icf, dead_strip| {
        let inputs = [Input {
            name: "dead_strip: icf.o",
            bytes: &object,
        }];
        let error = keel_link::link(&inputs, options(icf, dead_strip))
            .err()
            .unwrap();
        error.message().to_owned()
    };
    let problem = "compact unwind ownership requires one UNSIGNED function pointer";
    assert_eq!(
        message(true, false),
        format!("dead_strip: icf.o: icf: {problem}")
    );
    for icf in [false, true] {
        assert_eq!(
            message(icf, true),
            format!("dead_strip: icf.o: dead_strip: {problem}")
        );
    }
}

fn framed(name: &str, cfi: &str, callee: &str) -> String {
    format!(
        ".globl {name}\n{name}:\n.cfi_startproc\n{cfi}stp x29,x30,[sp,#-16]!\nmov x29,sp\n.cfi_def_cfa x29,16\n.cfi_offset x29,-16\n.cfi_offset x30,-8\nbl {callee}\nldp x29,x30,[sp],#16\nret\n.cfi_endproc\n"
    )
}
/// A function that needs a DWARF FDE, with a personality and an LSDA that
/// names one caught type.
fn landing(name: &str, personality: &str, action: u8) -> String {
    let l = name.trim_start_matches('_');
    format!(
        ".section __TEXT,__text\n.globl {name}\n{name}:\nL{l}_begin:\n.cfi_startproc\n.cfi_personality 155,{personality}\n.cfi_lsda 16,L{l}_lsda\n\
         stp x29,x30,[sp,#-16]!\nmov x29,sp\n.cfi_def_cfa x29,16\n.cfi_offset x29,-16\n.cfi_offset x30,-8\n\
         L{l}_call:\nbl _puts\nL{l}_after:\nldp x29,x30,[sp],#16\nret\nL{l}_pad:\nb L{l}_after\nL{l}_end:\n.cfi_endproc\n\
         .section __TEXT,__gcc_except_tab\n.p2align 2\nGCC_except_table_{l}:\nL{l}_lsda:\n.byte 255\n.byte 155\n.uleb128 L{l}_ttbase-L{l}_ttref\nL{l}_ttref:\n.byte 1\n\
         .uleb128 L{l}_cst_end-L{l}_cst_begin\nL{l}_cst_begin:\n.uleb128 L{l}_call-L{l}_begin\n.uleb128 L{l}_after-L{l}_call\n.uleb128 L{l}_pad-L{l}_begin\n.uleb128 1\nL{l}_cst_end:\n\
         .byte {action}\n.byte 0\n.p2align 2\nL{l}_tt0:\n.long _typeinfo@GOT-L{l}_tt0\nL{l}_ttbase:\n.section __TEXT,__text\n"
    )
}

/// Functions fold with their unwind records. The copy that stays keeps its
/// compact entry, FDE and LSDA, and the folded copies' records go. Code
/// with different unwind information stays apart.
#[test]
fn unwind_records_fold_with_their_functions() {
    let dwarf = ".cfi_remember_state\n.cfi_restore_state\n";
    let functions = [
        // Compact entries.
        framed("_compact1", "", "_puts"),
        framed("_compact2", "", "_puts"),
        // The same bytes with no unwind record, and with another frame.
        "_bare:\nstp x29,x30,[sp,#-16]!\nmov x29,sp\nbl _puts\nldp x29,x30,[sp],#16\nret\n".into(),
        ".globl _frameless\n_frameless:\n.cfi_startproc\nstp x29,x30,[sp,#-16]!\nmov x29,sp\n.cfi_def_cfa_offset 16\nbl _puts\nldp x29,x30,[sp],#16\nret\n.cfi_endproc\n".into(),
        // DWARF entries.
        framed("_dwarf1", dwarf, "_p0"),
        framed("_dwarf2", dwarf, "_p0"),
        framed("_dwarf3", ".cfi_remember_state\n.cfi_restore_state\n.cfi_offset x19,-24\n", "_p0"),
        // Personalities and LSDAs.
        landing("_catch1", "_p0", 1),
        landing("_catch2", "_p0", 1),
        landing("_cleanup", "_p0", 0),
        landing("_foreign", "_p1", 1),
    ];
    let names = [
        "_compact1",
        "_compact2",
        "_bare",
        "_frameless",
        "_dwarf1",
        "_dwarf2",
        "_dwarf3",
        "_catch1",
        "_catch2",
        "_cleanup",
        "_foreign",
    ];
    let program = |skip: &[&str]| {
        let mut source = main_calling(&names);
        for (name, function) in names.iter().zip(&functions) {
            if !skip.contains(name) {
                source += function;
            }
        }
        source
    };
    let source = program(&[]);
    let exe = link(&[&source], true);
    for (a, b) in [
        ("_compact1", "_compact2"),
        ("_dwarf1", "_dwarf2"),
        ("_catch1", "_catch2"),
    ] {
        assert!(same(&exe, a, b), "{a} {b}");
    }
    for (a, b) in [
        ("_compact1", "_bare"),
        ("_compact1", "_frameless"),
        ("_bare", "_frameless"),
        ("_dwarf1", "_dwarf3"),
        ("_catch1", "_cleanup"),
        ("_catch1", "_foreign"),
    ] {
        assert!(!same(&exe, a, b), "{a} {b}");
    }
    // The image has the code, unwind tables and LSDAs of a program in which
    // each folded function was only ever another name for the first copy.
    let aliases = program(&["_compact2", "_dwarf2", "_catch2"])
        .replace(
            ".globl _compact1\n",
            ".globl _compact1\n.globl _compact2\n_compact2:\n",
        )
        .replace(
            ".globl _dwarf1\n",
            ".globl _dwarf1\n.globl _dwarf2\n_dwarf2:\n",
        )
        .replace(
            ".globl _catch1\n",
            ".globl _catch1\n.globl _catch2\n_catch2:\n",
        );
    let aliased = link(&[&aliases], false);
    for name in ["__text", "__unwind_info", "__eh_frame", "__gcc_except_tab"] {
        assert!(!section(&exe, name).is_empty(), "{name}");
        assert_eq!(section(&exe, name), section(&aliased, name), "{name}");
    }
    let off = link(&[&source], false);
    assert!(section(&off, "__eh_frame").len() > section(&exe, "__eh_frame").len());
    assert!(section(&off, "__gcc_except_tab").len() > section(&exe, "__gcc_except_tab").len());
}

/// A reference past the start of a folded function moves with it, and the
/// function starts list the copy once.
#[test]
fn offsets_and_function_starts_follow_the_copy() {
    let body = |n: u32| format!("_host{n}:\nadd x0,x0,#1\nadd x0,x0,#2\nret\n");
    let source = format!(
        "{}{}{}.data\n.globl _inner\n_inner:\n.quad _host2+4\n",
        main_calling(&["_host1", "_host2"]),
        body(1),
        body(2)
    );
    let exe = link_with(&[&source], options(true, false));
    assert!(same(&exe, "_host1", "_host2"));
    let inner = section(&exe, "__data");
    assert_eq!(
        u64::from_le_bytes(inner[..8].try_into().unwrap()) & 0xffff_ffff,
        symbol(&exe, "_host1") + 4 - 0x1_0000_0000
    );
    assert_eq!(
        function_starts(&exe),
        [symbol(&exe, "_main"), symbol(&exe, "_host1")]
    );
    // The copy that stays has a linker-private name, which starts no
    // function. The public name of the folded copy does.
    let body = |name: &str| format!("{name}:\nmov w0,#7\nadd w0,w0,#1\nret\n");
    let source = format!(
        "{}{}{}",
        main_calling(&["l_private", "_public"]),
        body("l_private"),
        body("_public")
    );
    for icf in [false, true] {
        let exe = link_with(&[&source], options(icf, false));
        // `_main` is 24 bytes and each copy 12.
        let folded = symbol(&exe, "_public") - symbol(&exe, "_main") == 24;
        assert_eq!(folded, icf);
        assert_eq!(section(&exe, "__text").len(), if icf { 36 } else { 48 });
        assert_eq!(
            function_starts(&exe),
            [symbol(&exe, "_main"), symbol(&exe, "_public")]
        );
    }
}

/// Owned units fold like the Mach-O objects made from the same assembly.
#[test]
fn owned_units_fold_like_objects() {
    let dwarf = ".cfi_remember_state\n.cfi_restore_state\n";
    let source = format!(
        ".subsections_via_symbols\n{}{}{}{}{}{}",
        main_calling(&["_a1", "_a2", "_b1", "_b2", "_c"]),
        framed("_a1", "", "_puts"),
        framed("_a2", "", "_puts"),
        framed("_b1", dwarf, "_puts"),
        framed("_b2", dwarf, "_puts"),
        framed("_c", "", "_p0"),
    );
    let assembly = keel_asm::assemble(&source).unwrap();
    let bytes = assembly.to_macho().unwrap();
    let expected = keel_link::link(
        &[Input {
            name: "unit",
            bytes: &bytes,
        }],
        options(true, true),
    )
    .unwrap();
    let unit = ObjectInput {
        name: "unit".into(),
        object: assembly.into_object().unwrap(),
    };
    let actual = keel_link::link_objects(vec![unit], &[], options(true, true)).unwrap();
    for exe in [&expected, &actual] {
        assert!(same(exe, "_a1", "_a2") && same(exe, "_b1", "_b2"));
        assert!(!same(exe, "_a1", "_b1") && !same(exe, "_a1", "_c"));
    }
    // The routes number their stubs in different orders, so compare sizes.
    for name in ["__text", "__unwind_info", "__eh_frame"] {
        assert_eq!(
            section(&expected, name).len(),
            section(&actual, name).len(),
            "{name}"
        );
    }
    assert_eq!(section(&actual, "__text").len(), 4 * (9 + 3 * 5));
}

/// The bytes of section `name` in `segment`.
fn section_in(exe: &Executable, segment: &str, name: &str) -> Vec<u8> {
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    file.sections()
        .find(|s| s.segment_name() == Ok(Some(segment)) && s.name() == Ok(name))
        .map_or(Vec::new(), |s| s.data().unwrap().to_vec())
}
/// The address of section `name` in `segment`.
fn section_address(exe: &Executable, segment: &str, name: &str) -> u64 {
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let mut sections = file.sections();
    let section = sections.find(|s| s.segment_name() == Ok(Some(segment)) && s.name() == Ok(name));
    section.unwrap().address()
}
/// The addresses that the pointers at symbol `table` hold.
fn pointers<const N: usize>(exe: &Executable, table: &str) -> [u64; N] {
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let address = symbol(exe, table);
    let section = file
        .sections()
        .find(|s| (s.address()..s.address() + s.size()).contains(&address))
        .unwrap();
    let data = section.data().unwrap();
    let at = (address - section.address()) as usize;
    std::array::from_fn(|i| {
        let raw = u64::from_le_bytes(data[at + i * 8..at + i * 8 + 8].try_into().unwrap());
        0x1_0000_0000 + (raw & 0xffff_ffff)
    })
}
/// A table `name` that is a root and points at each of `targets`.
fn table(name: &str, targets: &[&str]) -> String {
    format!(
        ".data\n.globl {name}\n.no_dead_strip {name}\n{name}:\n.quad {}\n.section __TEXT,__text\n",
        targets.join(", ")
    )
}

const WORDS: &str = ".quad 0x1122334455667788, 0x99aabbccddeeff00\n";

/// Constants without a name share one copy, in `__TEXT,__const` and, with
/// pointers that agree, in `__DATA,__const`. Every reference reaches the
/// copy, and functions that differ only in which copy they read fold too.
/// Nothing folds unless asked for.
#[test]
fn anonymous_constants_share_one_copy() {
    let unit = |n: u32| {
        format!(
            ".globl _read{n}\n_read{n}:\nadrp x0,l_words@PAGE\nldr x0,[x0,l_words@PAGEOFF]\nret\n{}\
             .section __TEXT,__const\n.p2align 3\nl_words:\n{WORDS}\
             .section __DATA,__const\n.p2align 3\nl_pointers:\n.quad _shared, l_words+8\n",
            table(&format!("_table{n}"), &["l_words", "l_pointers"])
        )
    };
    let first = format!(
        "{}.globl _shared\n_shared:\nret\n{}",
        main_calling(&["_read1", "_read2", "_shared"]),
        unit(1)
    );
    // Something with a name between the copies shows which one stays.
    let second = unit(2).replace(
        "l_words:\n",
        ".no_dead_strip _between\n_between:\n.quad 5, 6\nl_words:\n",
    );
    let sources = [first.as_str(), second.as_str()];
    for dead_strip in [false, true] {
        let off = link_with(&sources, options(false, dead_strip));
        assert_eq!(section_in(&off, "__TEXT", "__const").len(), 48);
        assert_eq!(section_in(&off, "__DATA_CONST", "__const").len(), 32);
        assert!(!same(&off, "_read1", "_read2"));
        assert_ne!(
            pointers::<2>(&off, "_table1"),
            pointers::<2>(&off, "_table2")
        );

        let on = link_with(&sources, options(true, dead_strip));
        // Equally aligned copies: the first in input order stays.
        let words = section_in(&on, "__TEXT", "__const");
        assert_eq!(words, section_in(&off, "__TEXT", "__const")[..32]);
        assert!(same(&on, "_read1", "_read2"));
        let [text, data] = pointers(&on, "_table1");
        assert_eq!([text, data], pointers(&on, "_table2"));
        assert_eq!(text, section_address(&on, "__TEXT", "__const"));
        assert_eq!(data, section_address(&on, "__DATA_CONST", "__const"));
        // The copy that stays still points at the function and the words.
        assert_eq!(section_in(&on, "__DATA_CONST", "__const").len(), 16);
        let kept: [u64; 2] = std::array::from_fn(|i| {
            let raw = section_in(&on, "__DATA_CONST", "__const");
            0x1_0000_0000
                + (u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap()) & 0xffff_ffff)
        });
        assert_eq!(kept, [symbol(&on, "_shared"), text + 8]);
    }
}

/// A constant with a name keeps its own address: a local name, an exported
/// one, a private extern, a name beside a linker-private label, and a
/// linker-private label that is marked to stay. An equal constant without
/// a name does not fold into any of them. A name that only looks
/// linker-private, on an exported or private extern symbol, counts as a name.
#[test]
fn named_constants_keep_their_addresses() {
    let first = format!(
        "{}{}.section __TEXT,__const\n.p2align 3\n\
         _local:\n{WORDS}\
         .globl _exported\n_exported:\n{WORDS}\
         .private_extern _hidden\n_hidden:\n{WORDS}\
         l_beside:\n_aliased:\n{WORDS}\
         .no_dead_strip l_marked\nl_marked:\n{WORDS}\
         .globl l_exported\nl_exported:\n{WORDS}\
         .private_extern l_hidden\nl_hidden:\n{WORDS}\
         l_anonymous:\n{WORDS}",
        main_calling(&[]),
        table(
            "_table1",
            &[
                "_local",
                "_exported",
                "_hidden",
                "l_beside",
                "l_marked",
                "l_exported",
                "l_hidden",
                "l_anonymous"
            ]
        )
    );
    let second = format!(
        "{}.section __TEXT,__const\n.p2align 3\nl_anonymous:\n{WORDS}",
        table("_table2", &["l_anonymous"])
    );
    for dead_strip in [false, true] {
        let exe = link_with(&[&first, &second], options(true, dead_strip));
        let mut addresses = pointers::<8>(&exe, "_table1").to_vec();
        assert_eq!(pointers::<1>(&exe, "_table2"), [addresses[7]]);
        addresses.dedup();
        assert_eq!(addresses.len(), 8, "{addresses:x?}");
        assert_eq!(section_in(&exe, "__TEXT", "__const").len(), 8 * 16);
    }
}

/// The offsets of symbol `name`'s entry in the symbol table of `object`
/// and of its name in the string table.
fn symbol_entry(object: &[u8], name: &str) -> (usize, usize) {
    let u32le = |at: usize| u32::from_le_bytes(object[at..at + 4].try_into().unwrap()) as usize;
    let mut at = 32;
    while u32le(at) != 2 {
        at += u32le(at + 4);
    }
    let (symbols, count, strings) = (u32le(at + 8), u32le(at + 12), u32le(at + 16));
    (0..count)
        .map(|i| (symbols + 16 * i, strings + u32le(symbols + 16 * i)))
        .find(|&(_, at)| object[at..].starts_with(format!("{name}\0").as_bytes()))
        .unwrap_or_else(|| panic!("{name} missing"))
}

/// Two names that resemble a linker-private label and are not one keep
/// their constants apart: an assembler-local `L` label that the assembler
/// was asked to keep, and a private extern after a relocatable link, which
/// clears `N_EXT` and leaves `N_PEXT`. The assembler writes neither, so the
/// objects are edited.
#[test]
fn names_that_resemble_private_labels_keep_their_addresses() {
    let first = format!(
        ".subsections_via_symbols\n{}{}.section __TEXT,__const\n.p2align 3\n\
         l_upper:\n{WORDS}\
         .private_extern l_relinked\nl_relinked:\n{WORDS}\
         l_anonymous:\n{WORDS}",
        main_calling(&[]),
        table("_table1", &["l_upper", "l_relinked", "l_anonymous"])
    );
    let second = format!(
        ".subsections_via_symbols\n{}.section __TEXT,__const\n.p2align 3\nl_anonymous:\n{WORDS}",
        table("_table2", &["l_anonymous"])
    );
    let mut first = keel_asm::assemble_object(&first).unwrap();
    let (_, name) = symbol_entry(&first, "l_upper");
    first[name] = b'L';
    let (entry, _) = symbol_entry(&first, "l_relinked");
    assert_eq!(first[entry + 4], 0x1f);
    first[entry + 4] = 0x1e;
    let second = keel_asm::assemble_object(&second).unwrap();
    for dead_strip in [false, true] {
        let inputs = [&first, &second].map(|bytes| Input {
            name: "names.o",
            bytes,
        });
        let exe = keel_link::link(&inputs, options(true, dead_strip)).unwrap();
        let mut addresses = pointers::<3>(&exe, "_table1").to_vec();
        assert_eq!(pointers::<1>(&exe, "_table2"), [addresses[2]]);
        addresses.dedup();
        assert_eq!(addresses.len(), 3, "{addresses:x?}");
        assert_eq!(section_in(&exe, "__TEXT", "__const").len(), 3 * 16);
    }
}

/// An object without `MH_SUBSECTIONS_VIA_SYMBOLS` is one atom per section,
/// and code may reach a constant from its neighbour. Its constants stay
/// apart, where the same sources with the flag share one copy.
#[test]
fn constants_of_objects_without_subsections_stay_apart() {
    let unit = |n: u32, flag: &str| {
        let source = format!(
            "{flag}{}{}.section __TEXT,__const\n.p2align 3\nl_words:\n{WORDS}",
            if n == 1 {
                main_calling(&[])
            } else {
                String::new()
            },
            table(&format!("_table{n}"), &["l_words"])
        );
        keel_asm::assemble_object(&source).unwrap()
    };
    for (flag, copies) in [("", 2), (".subsections_via_symbols\n", 1)] {
        let objects = [unit(1, flag), unit(2, flag)];
        let inputs = objects.each_ref().map(|bytes| Input {
            name: "unsplit.o",
            bytes,
        });
        let exe = keel_link::link(&inputs, options(true, false)).unwrap();
        assert_eq!(section_in(&exe, "__TEXT", "__const").len(), copies * 16);
        let same = pointers::<1>(&exe, "_table1") == pointers::<1>(&exe, "_table2");
        assert_eq!(same, copies == 1);
    }
}

/// A label after the last constant of a section starts an empty atom. Two
/// of them have nothing to compare, and each keeps its own address: a
/// program walks a table up to such a label.
#[test]
fn end_labels_of_constants_keep_their_addresses() {
    let unit = |n: usize| {
        format!(
            "{}.section __TEXT,__const\n.p2align 3\n.globl _list{n}\n.no_dead_strip _list{n}\n\
             _list{n}:\n{}l_end:\n",
            table(&format!("_end{n}"), &["l_end"]),
            ".quad 7\n".repeat(n)
        )
    };
    let first = format!("{}{}", main_calling(&[]), unit(1));
    let second = unit(2);
    for dead_strip in [false, true] {
        let exe = link_with(&[&first, &second], options(true, dead_strip));
        for n in 1..=2 {
            let [end] = pointers(&exe, &format!("_end{n}"));
            assert_eq!(end, symbol(&exe, &format!("_list{n}")) + 8 * n as u64);
        }
    }
}

/// Only the `__const` sections of the read-only segments fold. Equal
/// bytes stay apart in writable data, in a section that a program may walk
/// from end to end, in a literal section, and across two output segments.
#[test]
fn only_constant_sections_fold() {
    let places = [
        ("__DATA", "__data", ".data"),
        ("__DATA", "__registry", ".section __DATA,__registry"),
        ("__TEXT", "__registry", ".section __TEXT,__registry"),
        (
            "__TEXT",
            "__literal16",
            ".section __TEXT,__literal16,16byte_literals",
        ),
    ];
    let unit = |n: u32| {
        let mut source = String::new();
        let mut names = Vec::new();
        for (i, (_, _, directive)) in places.iter().enumerate() {
            source += &format!("{directive}\n.p2align 4\nl_copy{i}:\n{WORDS}");
            names.push(format!("l_copy{i}"));
        }
        // Both spellings of the second one name the same output section.
        let segment = ["__DATA", "__DATA_CONST"][n as usize - 1];
        source += &format!(
            ".section __TEXT,__const\n.p2align 4\nl_text:\n{WORDS}\
             .section {segment},__const\n.p2align 4\nl_data:\n{WORDS}"
        );
        names.extend(["l_text".to_owned(), "l_data".to_owned()]);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        source + &table(&format!("_table{n}"), &names)
    };
    let first = format!("{}{}", main_calling(&[]), unit(1));
    let second = unit(2);
    for dead_strip in [false, true] {
        let exe = link_with(&[&first, &second], options(true, dead_strip));
        let (one, two) = (
            pointers::<6>(&exe, "_table1"),
            pointers::<6>(&exe, "_table2"),
        );
        for (i, (segment, name, _)) in places.iter().enumerate() {
            assert_ne!(one[i], two[i], "{segment},{name}");
        }
        // The two `__const` sections each keep one copy, of their own.
        assert_eq!(one[4..], two[4..]);
        assert_ne!(one[4], one[5]);
        assert_eq!(section_in(&exe, "__TEXT", "__const").len(), 16);
        assert_eq!(section_in(&exe, "__DATA_CONST", "__const").len(), 16);
        // The name `__const` alone does not make a literal section fold.
        // The assembler keeps that name for regular sections, so the type
        // is set in the objects: the low byte of the section's flags.
        let literals = |n: u32| {
            let source = format!(
                ".subsections_via_symbols\n{}.section __TEXT,__const\nl_literal:\n{WORDS}{}",
                if n == 1 {
                    main_calling(&[])
                } else {
                    String::new()
                },
                table(&format!("_table{n}"), &["l_literal"])
            );
            let mut object = keel_asm::assemble_object(&source).unwrap();
            let name = object
                .windows(32)
                .position(|w| w[..16] == *b"__const\0\0\0\0\0\0\0\0\0" && w[16..22] == *b"__TEXT");
            object[name.unwrap() + 64] = 0xe;
            object
        };
        let objects = [literals(1), literals(2)];
        let inputs = objects.each_ref().map(|bytes| Input {
            name: "literals.o",
            bytes,
        });
        let exe = keel_link::link(&inputs, options(true, dead_strip)).unwrap();
        assert_eq!(section_in(&exe, "__TEXT", "__const").len(), 32);
    }
}

/// Constants fold by what their pointers reach, to a fixed point: tables of
/// functions that fold are one table, and a function and the table of
/// offsets into it fold as a pair. A table that names another function, or
/// the same function at another offset, stays apart.
#[test]
fn constants_fold_by_what_they_point_to() {
    let unit = |n: u32| {
        format!(
            "_first{n}:\nadd x0,x0,#1\nret\n_second{n}:\nadd x0,x0,#2\nret\n\
             .globl _switch{n}\n_switch{n}:\nadrp x1,l_offsets{n}@PAGE\nadd x1,x1,l_offsets{n}@PAGEOFF\nldr w2,[x1,x0,lsl #2]\nadd x1,x1,x2\nbr x1\nret\n\
             .section __DATA,__const\n.p2align 3\n\
             l_same{n}:\n.quad _first{n}, _second{n}\n\
             l_other{n}:\n.quad _first{n}, _switch{n}\n\
             l_offset{n}:\n.quad _first{n}, _second{n}+{}\n\
             .section __TEXT,__const\n.p2align 2\n\
             l_offsets{n}:\n.long _switch{n}-l_offsets{n}+20\n.long _switch{n}-l_offsets{n}+16\n{}",
            4 * (n - 1),
            table(
                &format!("_table{n}"),
                &[
                    &format!("l_same{n}"),
                    &format!("l_other{n}"),
                    &format!("l_offset{n}"),
                    &format!("l_offsets{n}")
                ]
            )
        )
    };
    let source = format!(
        "{}{}{}",
        main_calling(&["_switch1", "_switch2"]),
        unit(1),
        unit(2)
    );
    for dead_strip in [false, true] {
        let exe = link_with(&[&source], options(true, dead_strip));
        let (one, two) = (
            pointers::<4>(&exe, "_table1"),
            pointers::<4>(&exe, "_table2"),
        );
        assert!(same(&exe, "_first1", "_first2"));
        assert!(same(&exe, "_switch1", "_switch2"));
        assert_eq!(one[0], two[0]);
        assert_eq!(one[1], two[1]);
        assert_ne!(one[2], two[2]);
        assert_eq!(one[3], two[3]);
        // The same pairs of pointers at offset 0 fold within a unit too.
        assert_eq!(one[0], one[2]);
        assert_ne!(one[0], one[1]);
        assert_eq!(section_in(&exe, "__DATA_CONST", "__const").len(), 3 * 16);
        assert_eq!(section_in(&exe, "__TEXT", "__const").len(), 8);
        let off = link_with(&[&source], options(false, dead_strip));
        assert_eq!(section_in(&off, "__DATA_CONST", "__const").len(), 6 * 16);
    }
}

/// Of equal constants the one whose address is known to be the most
/// aligned stays, wherever it is among the inputs, so that a reader which
/// needs that alignment still gets it.
#[test]
fn the_most_aligned_copy_stays() {
    // Byte 8 of a section aligned to 16, byte 4 of one aligned to 8, and
    // byte 16 of one aligned to 16.
    let loose = format!(
        ".section __TEXT,__const\n.p2align 4\n.no_dead_strip _pad1\n_pad1:\n.quad 1\nl_loose:\n{WORDS}"
    );
    let looser = format!(
        ".section __TEXT,__const\n.p2align 3\n.no_dead_strip _pad2\n_pad2:\n.long 2\nl_looser:\n{WORDS}"
    );
    let strict = format!(
        ".section __TEXT,__const\n.p2align 4\n.no_dead_strip _pad3\n_pad3:\n.quad 3, 4\nl_strict:\n{WORDS}"
    );
    let units = [
        format!("{loose}{}", table("_table1", &["l_loose"])),
        format!("{looser}{}", table("_table2", &["l_looser"])),
        format!("{strict}{}", table("_table3", &["l_strict"])),
    ];
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let mut sources = vec![main_calling(&[])];
        sources.extend(order.map(|i| units[i].clone()));
        let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
        for dead_strip in [false, true] {
            let off = link_with(&sources, options(false, dead_strip));
            let strict = pointers::<1>(&off, "_table3")[0];
            assert_eq!(strict % 16, 0);
            assert_ne!(pointers::<1>(&off, "_table1")[0] % 16, 0);
            let on = link_with(&sources, options(true, dead_strip));
            let kept = pointers::<1>(&on, "_table3")[0];
            assert_eq!(kept % 16, 0, "{order:?}");
            for name in ["_table1", "_table2"] {
                assert_eq!(pointers::<1>(&on, name), [kept], "{order:?} {name}");
            }
            // The copy that stays is where it was without the others.
            assert_eq!(kept - symbol(&on, "_pad3"), strict - symbol(&off, "_pad3"));
        }
    }
    // An offset says no more than the section's alignment does: byte 32 of
    // a section aligned to 8, placed after 8 other bytes, is at byte 40.
    let eight = ".section __TEXT,__const\n.p2align 3\n.no_dead_strip _pad4\n_pad4:\n.quad 5\n";
    let deep = format!(
        ".section __TEXT,__const\n.p2align 3\n.no_dead_strip _pad5\n_pad5:\n.quad 6, 7, 8, 9\nl_deep:\n{WORDS}{}",
        table("_table5", &["l_deep"])
    );
    let main = main_calling(&[]);
    for dead_strip in [false, true] {
        let sources = [main.as_str(), eight, deep.as_str(), units[2].as_str()];
        let off = link_with(&sources, options(false, dead_strip));
        assert_eq!(pointers::<1>(&off, "_table5")[0] % 16, 8);
        let on = link_with(&sources, options(true, dead_strip));
        let kept = pointers::<1>(&on, "_table3")[0];
        assert_eq!(kept % 16, 0);
        assert_eq!(pointers::<1>(&on, "_table5"), [kept]);
    }
}

/// An exception table that an unwind record names stays, even when it is
/// a constant without a name that equals another. Functions with equal
/// tables still fold, and the table of the removed copy goes.
#[test]
fn exception_tables_among_the_constants_stay() {
    let tabled = |name: &str| {
        landing(name, "_p0", 1)
            .replace(
                ".section __TEXT,__gcc_except_tab",
                ".section __TEXT,__const",
            )
            .replace("GCC_except_table_", "l_except_table_")
    };
    // The same table for a function with one more instruction at its end.
    let longer = tabled("_longer").replace("Llonger_end:\n", "mov x0,#7\nLlonger_end:\n");
    let source = format!(
        "{}{}{}{longer}",
        main_calling(&["_twin1", "_twin2", "_longer"]),
        tabled("_twin1"),
        tabled("_twin2")
    );
    let exe = link(&[&source], true);
    assert!(same(&exe, "_twin1", "_twin2"));
    assert!(!same(&exe, "_twin1", "_longer"));
    let off = link(&[&source], false);
    let all = section_in(&off, "__TEXT", "__const").len();
    assert_eq!(all % 3, 0);
    assert_eq!(section_in(&exe, "__TEXT", "__const").len(), all / 3 * 2);
}

/// A local symbol of a removed copy is listed once when the copy that
/// stays has the same name, as two objects with the same static function
/// have, or when an earlier removed copy has it. Every other name of a
/// removed copy stays.
#[test]
fn a_folded_copy_with_the_same_local_name_is_listed_once() {
    let unit = |n: u32| {
        format!(
            "_helper:\n{BODY}_unique{n}:\n{BODY}.globl _public{n}\n_public{n}:\n{BODY}{}",
            table(&format!("_table{n}"), &["_helper", &format!("_unique{n}")])
        )
    };
    // Two symbols that stay can also share a name and an address: a label
    // at the end of one object's code and one at the start of the next
    // object's. Both are listed, as without folding.
    let first = format!(
        "{}{}{}_edge:\n",
        main_calling(&["_public1", "_public2"]),
        unit(1),
        table("_edges1", &["_edge"])
    );
    // A name that the copy that stays does not have, in two removed copies.
    let twin = |n: u32| format!("_twin:\n{BODY}{}", table(&format!("_twins{n}"), &["_twin"]));
    let second = format!(
        "_edge:\nret\n{}{}{}",
        table("_edges2", &["_edge"]),
        unit(2),
        twin(2)
    );
    let third = format!("{}{}", unit(3), twin(3));
    let count = |exe: &Executable, name: &str| {
        let file = object::File::parse(exe.bytes.as_slice()).unwrap();
        file.symbols().filter(|s| s.name() == Ok(name)).count()
    };
    for dead_strip in [false, true] {
        let off = link_with(&[&first, &second, &third], options(false, dead_strip));
        assert_eq!(count(&off, "_helper"), 3);
        assert_eq!(count(&off, "_twin"), 2);
        let on = link_with(&[&first, &second, &third], options(true, dead_strip));
        assert_eq!(count(&on, "_helper"), 1);
        assert_eq!(count(&on, "_twin"), 1);
        for table in ["_twins2", "_twins3"] {
            assert_eq!(pointers::<1>(&on, table), [symbol(&on, "_helper")]);
        }
        assert_eq!(count(&on, "_edge"), 2);
        assert_eq!(pointers::<1>(&on, "_edges1"), pointers::<1>(&on, "_edges2"));
        for name in ["_unique1", "_unique2", "_unique3", "_public1", "_public2"] {
            assert_eq!(count(&on, name), 1, "{name}");
            assert_eq!(symbol(&on, name), symbol(&on, "_helper"), "{name}");
        }
        assert_eq!(pointers::<2>(&on, "_table3"), [symbol(&on, "_helper"); 2]);
    }
}

/// A program whose functions fold still runs and unwinds: C++ templates
/// that throw and catch through folded code, linked from Clang objects.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn native_folded_programs_run_and_unwind() {
    use std::{fs, path::PathBuf, process::Command};
    fn run(command: &mut Command) -> std::process::Output {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
    let dir = std::env::temp_dir().join(format!("keel-icf-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("program.cpp"),
        r#"#include <cstdio>
struct Guard { int *count; ~Guard() { ++*count; } };
template <int N> struct Tag {};
template <int N> __attribute__((noinline)) long scale(long *p) { return p[0] * 31 + p[1]; }
namespace {
template <int N> __attribute__((noinline)) void raise(long value) { if (value > 40) throw value; }
template <int N> __attribute__((noinline)) long guarded(long value, int *count) {
    Guard guard{count};
    raise<N>(value);
    return value;
}
template <int N> __attribute__((noinline)) long attempt(long value, int *count) {
    try { return guarded<N>(value, count); } catch (long caught) { return -caught; }
}
}
int main(int argc, char **argv) {
    (void)argv;
    long x[2] = {argc, 2};
    int count = 0;
    long sum = scale<1>(x) + scale<2>(x) + scale<3>(x);
    sum += attempt<1>(argc + 40, &count) + attempt<2>(argc + 41, &count) + attempt<3>(argc + 6, &count);
    std::printf("%ld %d\n", sum, count);
    return sum == 99 - 83 + 7 && count == 3 ? 0 : 1;
}
"#,
    )
    .unwrap();
    let sdk = run(Command::new("xcrun").arg("--show-sdk-path"));
    let sdk = PathBuf::from(String::from_utf8(sdk.stdout).unwrap().trim());
    for flags in [&["-O1"][..], &["-O2", "-fno-inline"]] {
        run(Command::new("clang++")
            .args(flags)
            .args(["-std=c++17", "-c"])
            .arg(dir.join("program.cpp"))
            .arg("-o")
            .arg(dir.join("program.o")));
        let object = fs::read(dir.join("program.o")).unwrap();
        let mut sizes = Vec::new();
        for (icf, dead_strip) in [(false, true), (true, true), (true, false)] {
            let exe = keel_link::link(
                &[Input {
                    name: "program.o",
                    bytes: &object,
                }],
                Options {
                    icf,
                    dead_strip,
                    dylibs: ["libc++.tbd", "libSystem.tbd"]
                        .map(|name| Dylib::from_tbd(&sdk.join("usr/lib").join(name), &sdk).unwrap())
                        .into(),
                    ..Default::default()
                },
            )
            .unwrap();
            let path = dir.join(format!("program{}{}", u8::from(icf), u8::from(dead_strip)));
            keel_link::write_signed(&exe, &path).unwrap();
            let output = run(&mut Command::new(&path));
            assert_eq!(output.stdout, b"23 3\n", "{flags:?} icf {icf}");
            run(Command::new("codesign")
                .args(["--verify", "--strict"])
                .arg(&path));
            let nm = run(Command::new("nm").arg(&path));
            let nm = String::from_utf8(nm.stdout).unwrap();
            let address = |needle: &str| {
                let line = nm
                    .lines()
                    .find(|line| line.contains(needle))
                    .unwrap_or_else(|| panic!("{needle} missing"));
                line.split(' ').next().unwrap().to_owned()
            };
            // Each template has the same code under three names. The
            // callers differ only in which copy they call, and the ones
            // with landing pads have equal exception tables.
            for name in ["5scale", "5raise", "7guarded", "7attempt"] {
                let instance = |n: u32| address(&format!("{name}ILi{n}E"));
                assert_eq!(instance(1) == instance(2), icf, "{name} {flags:?}");
                assert_eq!(instance(1) == instance(3), icf, "{name} {flags:?}");
            }
            sizes.push(section(&exe, "__text").len());
        }
        assert!(sizes[1] < sizes[0], "{flags:?} {sizes:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}

/// A C program whose constants fold still runs: Clang gives the lookup
/// table of a switch and the initializer of a local array linker-private
/// labels, and two files with the same static functions have equal ones.
/// Named arrays with equal contents keep distinct addresses. The same
/// image without its local symbols runs too.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn native_programs_with_folded_constants_run() {
    use std::{fs, path::PathBuf, process::Command};
    fn run(command: &mut Command) -> std::process::Output {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
    let dir = std::env::temp_dir().join(format!("keel-icf-data-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let unit = |name: &str| {
        format!(
            r#"typedef int (*op)(int);
int f0(int), f1(int), f2(int), f3(int), f4(int);
__attribute__((noinline)) static op pick(unsigned i) {{
    switch (i) {{ case 0: return f0; case 1: return f1; case 2: return f2; case 3: return f3; default: return f4; }}
}}
__attribute__((noinline)) static long weigh(unsigned i) {{
    const long weights[8] = {{3, 1, 4, 1, 5, 9, 2, 6}};
    return weights[i & 7];
}}
const long named_{name}[2] = {{17, 23}};
long run_{name}(unsigned i, int x) {{ return pick(i)(x) * weigh(i) + named_{name}[i & 1]; }}
"#
        )
    };
    let sources = [
        ("one.c", unit("one")),
        ("two.c", unit("two")),
        (
            "shared.c",
            "int f0(int x) { return x + 1; }\nint f1(int x) { return x * 3; }\nint f2(int x) { return x - 7; }\n\
             int f3(int x) { return x ^ 21; }\nint f4(int x) { return -x; }\n\
             int differ(const void *a, const void *b) { return a != b; }\n"
                .to_owned(),
        ),
        (
            "main.c",
            "#include <stdio.h>\nlong run_one(unsigned, int), run_two(unsigned, int);\n\
             extern const long named_one[2], named_two[2];\nint differ(const void *, const void *);\n\
             int main(int argc, char **argv) {\n    (void)argv;\n    long sum = 0;\n\
             for (unsigned i = 0; i < 6; i++) sum += run_one(i, argc + 9) * 3 + run_two(i, argc + 4);\n\
             printf(\"%ld %d\\n\", sum, differ(named_one, named_two));\n    return 0;\n}\n"
                .to_owned(),
        ),
    ];
    let mut objects = Vec::new();
    for (name, source) in &sources {
        fs::write(dir.join(name), source).unwrap();
        let object = dir.join(name).with_extension("o");
        run(Command::new("clang")
            .args(["-O2", "-c"])
            .arg(dir.join(name))
            .arg("-o")
            .arg(&object));
        objects.push(fs::read(object).unwrap());
    }
    let sdk = run(Command::new("xcrun").arg("--show-sdk-path"));
    let sdk = PathBuf::from(String::from_utf8(sdk.stdout).unwrap().trim());
    let mut sizes = Vec::new();
    for (icf, dead_strip, strip) in [
        (false, true, false),
        (true, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let inputs: Vec<_> = objects
            .iter()
            .map(|bytes| Input {
                name: "unit.o",
                bytes,
            })
            .collect();
        let exe = keel_link::link(
            &inputs,
            Options {
                icf,
                dead_strip,
                strip_local_symbols: strip,
                dylibs: vec![Dylib::from_tbd(&sdk.join("usr/lib/libSystem.tbd"), &sdk).unwrap()],
                ..Default::default()
            },
        )
        .unwrap();
        let path = dir.join(format!(
            "program{}{}{}",
            u8::from(icf),
            u8::from(dead_strip),
            u8::from(strip)
        ));
        keel_link::write_signed(&exe, &path).unwrap();
        let output = run(&mut Command::new(&path));
        assert_eq!(output.stdout, b"349 1\n", "icf {icf} strip {strip}");
        run(Command::new("codesign")
            .args(["--verify", "--strict"])
            .arg(&path));
        let nm = run(Command::new("nm").arg(&path));
        let nm = String::from_utf8(nm.stdout).unwrap();
        assert_eq!(nm.contains(" _pick"), !strip);
        assert!(nm.contains(" _run_one"));
        sizes.push([
            section_in(&exe, "__TEXT", "__const").len(),
            section_in(&exe, "__DATA_CONST", "__const").len(),
        ]);
    }
    // One table of weights and one of functions go; the named arrays stay.
    assert_eq!(sizes[0], [2 * 16 + 2 * 64, 2 * 32]);
    assert_eq!(sizes[1..], [[2 * 16 + 64, 32]; 3]);
    fs::remove_dir_all(dir).unwrap();
}
