use keel_link::{Dylib, Input, Options};
use object::{Object, ObjectSymbol};
use std::collections::BTreeSet;

fn options() -> Options {
    Options {
        dylibs: vec![Dylib {
            install_name: "/usr/lib/libSystem.B.dylib".into(),
            exports: Default::default(),
            weak_exports: Default::default(),
        }],
        ..Options::default()
    }
}
fn object(source: &str) -> Vec<u8> {
    keel_asm::assemble_object(source).unwrap()
}
// Read the dynamic export trie; object::Object::exports uses LC_DYSYMTAB instead,
// which also contains non-exported private externs in Keel executables.
fn exports(bytes: &[u8]) -> BTreeSet<String> {
    fn u32le(b: &[u8], at: usize) -> usize {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize
    }
    fn uleb(b: &[u8], at: &mut usize) -> usize {
        let mut result = 0;
        let mut shift = 0;
        loop {
            let v = b[*at];
            *at += 1;
            result |= usize::from(v & 127) << shift;
            if v & 128 == 0 {
                return result;
            }
            shift += 7;
            assert!(shift < 64);
        }
    }
    fn visit(trie: &[u8], offset: usize, prefix: String, out: &mut BTreeSet<String>, depth: usize) {
        assert!(depth < 1024);
        let mut at = offset;
        let size = uleb(trie, &mut at);
        if size != 0 {
            out.insert(prefix.clone());
        }
        at += size;
        let count = trie[at];
        at += 1;
        for _ in 0..count {
            let end = at + trie[at..].iter().position(|b| *b == 0).unwrap();
            let edge = std::str::from_utf8(&trie[at..end]).unwrap();
            at = end + 1;
            let child = uleb(trie, &mut at);
            visit(trie, child, format!("{prefix}{edge}"), out, depth + 1);
        }
    }
    let mut at = 32;
    for _ in 0..u32le(bytes, 16) {
        let cmd = u32le(bytes, at);
        let pair = match cmd {
            0x22 | 0x80000022 => Some((u32le(bytes, at + 40), u32le(bytes, at + 44))),
            0x80000033 => Some((u32le(bytes, at + 8), u32le(bytes, at + 12))),
            _ => None,
        };
        if let Some((offset, size)) = pair
            && size != 0
        {
            let mut out = BTreeSet::new();
            visit(&bytes[offset..offset + size], 0, String::new(), &mut out, 0);
            return out;
        }
        at += u32le(bytes, at + 4);
    }
    panic!("missing export trie");
}
fn fixtures() -> (Vec<u8>, Vec<u8>) {
    (
        object(".globl _main\n_main: b _helper\n"),
        object(
            ".private_extern _helper, _hidden_data\n_helper:\nadrp x9,_hidden_data@PAGE\nldr w0,[x9,_hidden_data@PAGEOFF]\nadd w0,w0,#37\nret\n.comm _hidden_data,4,2\n",
        ),
    )
}

#[test]
fn private_definitions_and_commons_resolve_but_are_not_exported() {
    let (a, b) = fixtures();
    let exe = keel_link::link(
        &[
            Input {
                name: "caller.o",
                bytes: &a,
            },
            Input {
                name: "hidden.o",
                bytes: &b,
            },
        ],
        options(),
    )
    .unwrap();
    let exported = exports(&exe.bytes);
    assert!(exported.contains("_main"));
    assert!(!exported.contains("_helper"));
    assert!(!exported.contains("_hidden_data"));
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    for name in ["_helper", "_hidden_data"] {
        let symbol = file.symbols().find(|s| s.name() == Ok(name)).unwrap();
        assert!(!symbol.is_undefined());
        assert_eq!(symbol.scope(), object::SymbolScope::Linkage);
    }
    // Linkage-unit visibility still participates in duplicate checking.
    let duplicate = object(".private_extern _helper\n_helper: ret\n");
    let error = keel_link::link(
        &[
            Input {
                name: "caller.o",
                bytes: &a,
            },
            Input {
                name: "hidden.o",
                bytes: &b,
            },
            Input {
                name: "duplicate.o",
                bytes: &duplicate,
            },
        ],
        options(),
    )
    .err()
    .unwrap();
    assert!(error.contains("duplicate definition `_helper`"), "{error}");
}

#[test]
fn hidden_and_public_weak_definitions_link_in_any_order() {
    let main = object(".globl _main\n_main: b _use\n");
    let public = object(
        ".globl _get\n_get: adrp x0,_v@GOTPAGE\nldr x0,[x0,_v@GOTPAGEOFF]\nret\n\
         .data\n.globl _v\n.weak_definition _v\n_v: .long 7\n",
    );
    let hidden = object(
        ".globl _use\n_use: adrp x9,_v@PAGE\nldr w0,[x9,_v@PAGEOFF]\nret\n\
         .data\n.private_extern _v\n.weak_definition _v\n_v: .long 7\n",
    );
    for objects in [[&main, &public, &hidden], [&main, &hidden, &public]] {
        let inputs = objects.map(|bytes| Input {
            name: "input.o",
            bytes,
        });
        let exe = keel_link::link(&inputs, options()).unwrap();
        assert!(exports(&exe.bytes).contains("_v"));
    }
    // Without a private copy, a direct reference still cannot coalesce.
    let direct = object(".globl _use\n_use: adrp x9,_v@PAGE\nldr w0,[x9,_v@PAGEOFF]\nret\n");
    let inputs = [&main, &public, &direct].map(|bytes| Input {
        name: "input.o",
        bytes,
    });
    let error = keel_link::link(&inputs, options()).err().unwrap();
    assert!(error.contains("coalesced symbol `_v`"), "{error}");
}

#[test]
fn public_common_or_definition_takes_precedence_over_private_common() {
    let (a, b) = fixtures();
    for source in [
        ".comm _hidden_data,8,3\n",
        ".globl _hidden_data\n.data\n_hidden_data: .long 0\n",
    ] {
        let public = object(source);
        for reverse in [false, true] {
            let mut inputs = vec![
                Input {
                    name: "caller.o",
                    bytes: &a,
                },
                Input {
                    name: "hidden.o",
                    bytes: &b,
                },
                Input {
                    name: "public.o",
                    bytes: &public,
                },
            ];
            if reverse {
                inputs.reverse();
            }
            let exe = keel_link::link(&inputs, options()).unwrap();
            assert!(exports(&exe.bytes).contains("_hidden_data"));
            assert!(!exports(&exe.bytes).contains("_helper"));
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn private_cross_object_call_runs_with_native_and_system_linkers() {
    let temp = std::env::temp_dir().join(format!("keel-private-extern-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let (a, b) = fixtures();
    let exe = keel_link::link(
        &[
            Input {
                name: "caller.o",
                bytes: &a,
            },
            Input {
                name: "hidden.o",
                bytes: &b,
            },
        ],
        options(),
    )
    .unwrap();
    let native = temp.join("native");
    keel_link::write_signed(&exe, &native).unwrap();
    let caller = temp.join("caller.o");
    let hidden = temp.join("hidden.o");
    std::fs::write(&caller, a).unwrap();
    std::fs::write(&hidden, b).unwrap();
    let system = temp.join("system");
    let out = std::process::Command::new("clang")
        .arg(&caller)
        .arg(&hidden)
        .arg("-Wl,-export_dynamic")
        .arg("-o")
        .arg(&system)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        exports(&std::fs::read(&system).unwrap()),
        exports(&exe.bytes)
    );
    for path in [&native, &system] {
        assert_eq!(
            std::process::Command::new(path).status().unwrap().code(),
            Some(37)
        );
    }
    std::fs::remove_dir_all(temp).unwrap();
}

/// The entries of the symbol table as (name, type, value), and the counts
/// that `LC_DYSYMTAB` gives for local, defined external and undefined ones.
fn symbol_table(bytes: &[u8]) -> (Vec<(String, u8, u64)>, [u32; 3]) {
    let u32le = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let (mut at, mut symbols, mut counts) = (32, Vec::new(), [0; 3]);
    for _ in 0..u32le(16) {
        match u32le(at) {
            2 => {
                let (symoff, count, stroff) = (u32le(at + 8), u32le(at + 12), u32le(at + 16));
                for i in 0..count as usize {
                    let entry = symoff as usize + 16 * i;
                    let name = &bytes[stroff as usize + u32le(entry) as usize..];
                    let name = &name[..name.iter().position(|&b| b == 0).unwrap()];
                    let value =
                        u64::from_le_bytes(bytes[entry + 8..entry + 16].try_into().unwrap());
                    symbols.push((
                        String::from_utf8(name.to_vec()).unwrap(),
                        bytes[entry + 4],
                        value,
                    ));
                }
            }
            0xb => {
                counts = [u32le(at + 12), u32le(at + 20), u32le(at + 28)];
                // Every indirect entry is local or names a symbol.
                let (indirect, count) = (u32le(at + 56) as usize, u32le(at + 60) as usize);
                for i in 0..count {
                    let index = u32le(indirect + 4 * i);
                    assert!(index == 0x8000_0000 || (index as usize) < symbols.len());
                }
            }
            _ => {}
        }
        at += u32le(at + 4) as usize;
    }
    (symbols, counts)
}
/// The bytes of the table that linkedit command `command` names.
fn linkedit_table(bytes: &[u8], command: u32) -> &[u8] {
    let u32le = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let mut at = 32;
    for _ in 0..u32le(16) {
        if u32le(at) == command {
            return &bytes[u32le(at + 8) as usize..][..u32le(at + 12) as usize];
        }
        at += u32le(at + 4) as usize;
    }
    panic!("missing command {command:#x}");
}

/// With `strip_local_symbols` the symbol table has the exports and the
/// imports and nothing else: no private extern, local symbol, private
/// common or section boundary. The code, the function starts and the
/// export trie are as without it. A debug map keeps its records.
#[test]
fn strip_local_symbols_leaves_exports_and_imports() {
    let main = object(
        ".globl _main\n_main:\nstp x29,x30,[sp,#-16]!\nbl _helper\nbl _static\nbl _puts\n\
         adrp x9,_hidden_pointer@GOTPAGE\nldr x9,[x9,_hidden_pointer@GOTPAGEOFF]\n\
         adrp x10,section$start$__DATA$__data@PAGE\n\
         ldp x29,x30,[sp],#16\nret\n_static:\nret\n\
         .globl _exported\n_exported:\nret\n\
         .globl _exported_data\n.comm _exported_common,8,3\n\
         .data\n_local_data:\n.quad _hidden_pointer\n_exported_data:\n.quad 1\n\
         .section __DWARF,__debug_str,regular,debug\n.asciz \"main\"\n.subsections_via_symbols\n",
    );
    let mut hidden = object(
        ".private_extern _helper, _hidden_data, _hidden_pointer, _hidden_absolute\n_helper:\nadrp x9,_hidden_data@PAGE\nldr w0,[x9,_hidden_data@PAGEOFF]\nret\n\
         .comm _hidden_data,4,2\n.data\n_hidden_pointer:\n.quad _helper\n_hidden_absolute:\n.quad 0\n\
         .section __DWARF,__debug_str,regular,debug\n.asciz \"hidden\"\n.subsections_via_symbols\n",
    );
    // Make the last one an absolute symbol, which the assembler cannot.
    let (symbols, _) = symbol_table(&hidden);
    let index = symbols
        .iter()
        .position(|(name, ..)| name == "_hidden_absolute")
        .unwrap();
    let u32le = |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let mut at = 32;
    while u32le(&hidden, at) != 2 {
        at += u32le(&hidden, at + 4) as usize;
    }
    let entry = u32le(&hidden, at + 8) as usize + 16 * index;
    assert_eq!(hidden[entry + 4], 0x1f);
    hidden[entry + 4..entry + 6].copy_from_slice(&[0x13, 0]);
    hidden[entry + 8..entry + 16].copy_from_slice(&42u64.to_le_bytes());
    let link = |strip: bool, debug: bool| {
        let mut options = options();
        options.dylibs[0].exports = ["_puts"].into_iter().collect();
        options.strip_local_symbols = strip;
        options.debug_directory = debug.then(|| "/debug".into());
        let inputs = [&main, &hidden].map(|bytes| Input {
            name: "strip.o",
            bytes,
        });
        keel_link::link(&inputs, options).unwrap().bytes
    };
    let (kept, stripped) = (link(false, false), link(true, false));
    let (symbols, counts) = symbol_table(&kept);
    let names: BTreeSet<&str> = symbols.iter().map(|(name, ..)| name.as_str()).collect();
    for name in [
        "_helper",
        "_static",
        "_hidden_data",
        "_hidden_pointer",
        "_hidden_absolute",
        "_local_data",
    ] {
        assert!(names.contains(name), "{name}");
    }
    assert!(counts[0] > 0);
    let (symbols, counts) = symbol_table(&stripped);
    let names: Vec<&str> = symbols.iter().map(|(name, ..)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "__mh_execute_header",
            "_exported",
            "_exported_common",
            "_exported_data",
            "_main",
            "_puts"
        ]
    );
    assert_eq!(counts, [0, 5, 1]);
    assert_eq!(exports(&stripped), exports(&kept));
    // LC_FUNCTION_STARTS and the code.
    assert_eq!(linkedit_table(&stripped, 0x26), linkedit_table(&kept, 0x26));
    let text = |bytes: &[u8]| {
        let file = object::File::parse(bytes).unwrap();
        use object::ObjectSection;
        file.section_by_name("__text")
            .unwrap()
            .data()
            .unwrap()
            .to_vec()
    };
    assert_eq!(text(&stripped), text(&kept));
    assert!(stripped.len() < kept.len());
    // N_FUN and N_STSYM records still describe what the table leaves out.
    // A private variable is N_GSYM only while the table has its address.
    let (symbols, _) = symbol_table(&link(true, true));
    for (name, kind) in [
        ("_helper", 0x24),
        ("_static", 0x24),
        ("_local_data", 0x26),
        ("_hidden_pointer", 0x26),
        ("_hidden_data", 0x26),
    ] {
        let found = symbols.iter().find(|(n, k, _)| n == name && *k == kind);
        assert_ne!(found.unwrap_or_else(|| panic!("{name}")).2, 0, "{name}");
        assert!(!symbols.iter().any(|(n, k, _)| n == name && k & 0xe0 == 0));
    }
    // An exported variable is in the table, so it stays N_GSYM.
    for name in ["_exported_data", "_exported_common"] {
        assert!(symbols.iter().any(|(n, k, _)| n == name && *k == 0x20));
        assert!(!symbols.iter().any(|(n, k, _)| n == name && *k == 0x26));
    }
    let (symbols, _) = symbol_table(&link(false, true));
    for name in ["_hidden_pointer", "_hidden_data"] {
        assert!(symbols.iter().any(|(n, k, _)| n == name && *k == 0x20));
        assert!(symbols.iter().any(|(n, k, _)| n == name && *k == 0x1f));
    }
}
