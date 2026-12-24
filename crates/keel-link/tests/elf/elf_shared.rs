use super::object;
use keel_link::{Input, elf};
use object::{Object, ObjectSection, ObjectSymbol};

fn shared(objects: &[Vec<u8>], soname: Option<&str>) -> Result<Vec<u8>, keel_link::Error> {
    let inputs = objects
        .iter()
        .map(|bytes| Input {
            name: "lib.o",
            bytes,
        })
        .collect::<Vec<_>>();
    elf::link(
        &inputs,
        elf::Options {
            shared: true,
            soname: soname.map(str::to_owned),
            ..Default::default()
        },
    )
    .map(|e| e.bytes)
}

/// `.rela.dyn` records as (offset, symbol name, type, addend).
fn relocations(file: &object::File<'_>) -> Vec<(u64, String, u32, i64)> {
    let names = file
        .dynamic_symbols()
        .map(|s| (s.index().0 as u32, s.name().unwrap().to_owned()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let data = file.section_by_name(".rela.dyn").unwrap().data().unwrap();
    data.as_chunks::<24>()
        .0
        .iter()
        .map(|r| {
            let info = u64::from_le_bytes(r[8..16].try_into().unwrap());
            let symbol = (info >> 32) as u32;
            (
                u64::from_le_bytes(r[..8].try_into().unwrap()),
                names.get(&symbol).cloned().unwrap_or_default(),
                info as u32,
                i64::from_le_bytes(r[16..].try_into().unwrap()),
            )
        })
        .collect()
}

fn dynamic_tag(bytes: &[u8], file: &object::File<'_>, tag: u32) -> Option<u64> {
    let (offset, size) = file
        .section_by_name(".dynamic")
        .unwrap()
        .file_range()
        .unwrap();
    bytes[offset as usize..(offset + size) as usize]
        .as_chunks::<16>()
        .0
        .iter()
        .map(|e| {
            (
                u64::from_le_bytes(e[..8].try_into().unwrap()),
                u64::from_le_bytes(e[8..].try_into().unwrap()),
            )
        })
        .find(|&(t, _)| t == u64::from(tag))
        .map(|(_, v)| v)
}

#[test]
fn shared_libraries_bind_default_definitions_at_run_time() {
    let library = object(
        ".text\n.globl api, internal, guarded\n.hidden internal\n.protected guarded\n\
         api:\ncall internal\ncall guarded\ncall api\nmov rax, qword ptr [rip + counter@GOTPCREL]\nmov rax, qword ptr [rip + external@GOTPCREL]\ncall missing\nret\n\
         internal: ret\nguarded: ret\nlocal_function: ret\n\
         .data\n.globl counter\ncounter: .quad 5\n\
         .section .data.rel.ro,\"aw\"\ntable: .quad api, local_function, internal\n",
    );
    let bytes = shared(&[library], Some("libapi.so.1")).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert_eq!(
        u16::from_le_bytes(bytes[16..18].try_into().unwrap()),
        object::elf::ET_DYN
    );
    let phnum = u16::from_le_bytes(bytes[56..58].try_into().unwrap()) as usize;
    assert!((0..phnum).all(|i| {
        u32::from_le_bytes(bytes[64 + 56 * i..68 + 56 * i].try_into().unwrap())
            != object::elf::PT_INTERP
    }));
    assert!(file.section_by_name(".interp").is_none());
    let soname = dynamic_tag(&bytes, &file, object::elf::DT_SONAME).unwrap();
    let dynstr = file.section_by_name(".dynstr").unwrap().data().unwrap();
    assert!(dynstr[soname as usize..].starts_with(b"libapi.so.1\0"));
    assert!(dynamic_tag(&bytes, &file, object::elf::DT_DEBUG).is_none());
    // Visible definitions are exported; hidden ones are not.
    let exported = |name: &str| {
        file.dynamic_symbols()
            .find(|s| s.name().unwrap() == name)
            .map(|s| !s.is_undefined())
    };
    for name in ["api", "guarded", "counter"] {
        assert_eq!(exported(name), Some(true), "{name}");
    }
    assert_eq!(exported("internal"), None);
    assert_eq!(exported("external"), Some(false));
    assert_eq!(exported("missing"), Some(false));
    // Preemptible references bind through symbolic relocations; the protected
    // and hidden calls and the local pointer bind inside the library.
    let relocations = relocations(&file);
    let named = |name: &str, kind: u32| {
        relocations
            .iter()
            .filter(|r| r.1 == name && r.2 == kind)
            .count()
    };
    assert_eq!(named("api", object::elf::R_X86_64_GLOB_DAT), 1);
    assert_eq!(named("api", object::elf::R_X86_64_64), 1);
    assert_eq!(named("counter", object::elf::R_X86_64_GLOB_DAT), 1);
    assert_eq!(named("external", object::elf::R_X86_64_GLOB_DAT), 1);
    assert_eq!(named("missing", object::elf::R_X86_64_GLOB_DAT), 1);
    assert_eq!(named("guarded", object::elf::R_X86_64_GLOB_DAT), 0);
    assert_eq!(named("", object::elf::R_X86_64_RELATIVE), 2);
    // Calls to `api` and `missing` go through stubs; the rest are direct.
    assert_eq!(file.section_by_name(".plt").unwrap().size(), 16);
    let text = file.section_by_name(".text").unwrap();
    let code = text.data().unwrap();
    let target = |at: usize| {
        (text.address() + at as u64 + 5).wrapping_add_signed(i64::from(i32::from_le_bytes(
            code[at + 1..at + 5].try_into().unwrap(),
        )))
    };
    let address = |name: &str| file.symbol_by_name(name).unwrap().address();
    assert_eq!(target(0), address("internal"));
    assert_eq!(target(5), address("guarded"));
    let plt = file.section_by_name(".plt").unwrap();
    assert!((plt.address()..plt.address() + plt.size()).contains(&target(10)));
    // `.gnu.hash` covers every definition, including the preemptible ones.
    let gnu_hash = file.section_by_name(".gnu.hash").unwrap().data().unwrap();
    let first = u32::from_le_bytes(gnu_hash[4..8].try_into().unwrap()) as usize;
    for symbol in file.dynamic_symbols() {
        assert_eq!(symbol.index().0 >= first, !symbol.is_undefined());
    }
}

#[test]
fn shared_libraries_reject_non_pic_references_and_local_exec_tls() {
    let direct = object(
        ".text\n.globl api\napi: mov eax, dword ptr [rip + counter]\nret\n.data\n.globl counter\ncounter: .long 1\n",
    );
    let error = shared(&[direct], None).unwrap_err().to_string();
    assert!(error.contains("compile with -fPIC"), "{error}");
    let external = object(".text\n.globl api\napi: mov eax, dword ptr [rip + external]\nret\n");
    let error = shared(&[external], None).unwrap_err().to_string();
    assert!(error.contains("compile with -fPIC"), "{error}");
    let local_exec = object(
        ".text\n.globl api\napi: mov eax, dword ptr fs:[value@TPOFF]\nret\n\
         .section .tbss,\"awT\",@nobits\nvalue: .zero 4\n",
    );
    let error = shared(&[local_exec], None).unwrap_err().to_string();
    assert!(error.contains("local-exec"), "{error}");
}

#[test]
fn shared_library_tls_uses_loader_module_and_offsets() {
    let library = object(
        ".text\n.globl api\napi:\n\
         .byte 0x66\nlea rdi, [rip + shared_tls@TLSGD]\n.byte 0x66, 0x66, 0x48\ncall __tls_get_addr@PLT\n\
         lea rdi, [rip + local_tls@TLSLD]\ncall __tls_get_addr@PLT\nmov eax, dword ptr [rax + local_tls@DTPOFF]\n\
         mov rax, qword ptr [rip + hidden_tls@GOTTPOFF]\nret\n\
         .section .tdata,\"awT\",@progbits\n.globl shared_tls, hidden_tls\n.hidden hidden_tls\n\
         .type shared_tls,@object\nshared_tls: .long 1\n.type local_tls,@object\nlocal_tls: .long 2\n.type hidden_tls,@object\nhidden_tls: .long 3\n",
    );
    let bytes = shared(&[library], None).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let relocations = relocations(&file);
    let kinds = |name: &str| {
        let mut kinds = relocations
            .iter()
            .filter(|r| r.1 == name)
            .map(|r| (r.2, r.3))
            .collect::<Vec<_>>();
        kinds.sort();
        kinds
    };
    assert_eq!(
        kinds("shared_tls"),
        [
            (object::elf::R_X86_64_DTPMOD64, 0),
            (object::elf::R_X86_64_DTPOFF64, 0)
        ]
    );
    // Symbol 0 names the library's own module, with the offset as addend.
    let mut own = kinds("")
        .into_iter()
        .filter(|&(kind, _)| kind != object::elf::R_X86_64_GLOB_DAT)
        .collect::<Vec<_>>();
    own.sort();
    assert_eq!(
        own,
        [
            (object::elf::R_X86_64_DTPMOD64, 0),
            (object::elf::R_X86_64_TPOFF64, 8)
        ]
    );
    assert!(
        file.dynamic_symbols()
            .any(|s| s.is_undefined() && s.name().unwrap() == "__tls_get_addr")
    );
}

#[test]
fn invalid_soname_and_malformed_dynbss_alignment_are_rejected() {
    let obj = object(".text\n.globl answer\nanswer: ret\n");
    for bad in ["", "lib\0bad.so"] {
        let err = shared(std::slice::from_ref(&obj), Some(bad)).unwrap_err();
        assert!(err.contains("soname"), "{err}");
    }
    // Build a shared library exporting `value`, then corrupt its `.data` section
    // alignment to a non-power-of-two so copy-relocation layout must fail cleanly.
    let provider =
        object(".data\n.globl value\n.type value,@object\n.size value,8\nvalue: .quad 7\n");
    let mut dso = shared(&[provider], Some("libbad.so")).unwrap();
    let f = object::File::parse(dso.as_slice()).unwrap();
    let data_idx = f.section_by_name(".data").unwrap().index().0;
    let shoff = u64::from_le_bytes(dso[40..48].try_into().unwrap()) as usize;
    dso[shoff + data_idx * 64 + 48..shoff + data_idx * 64 + 56]
        .copy_from_slice(&3u64.to_le_bytes());
    let main = object(".text\n.globl _start\n_start:\nmov eax,dword ptr [rip+value]\nret\n");
    let err = elf::link(
        &[
            Input {
                name: "main.o",
                bytes: &main,
            },
            Input {
                name: "libbad.so",
                bytes: &dso,
            },
        ],
        elf::Options::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("unsupported alignment"), "{err}");
}

/// The `DT_NEEDED` names of a dynamic image, in order.
fn needed(bytes: &[u8]) -> Vec<String> {
    let file = object::File::parse(bytes).unwrap();
    let dynstr = file.section_by_name(".dynstr").unwrap().data().unwrap();
    let table = file.section_by_name(".dynamic").unwrap().data().unwrap();
    let word = |b: &[u8]| u64::from_le_bytes(b.try_into().unwrap());
    table
        .as_chunks::<16>()
        .0
        .iter()
        .take_while(|e| word(&e[..8]) != 0)
        .filter(|e| word(&e[..8]) == u64::from(object::elf::DT_NEEDED))
        .map(|e| {
            let name = &dynstr[word(&e[8..]) as usize..];
            let end = name.iter().position(|&b| b == 0).unwrap();
            String::from_utf8(name[..end].to_vec()).unwrap()
        })
        .collect()
}

#[test]
fn as_needed_libraries_are_recorded_only_when_a_strong_reference_uses_them() {
    use keel_link::elf_selection::{Request, Selection};
    let library = |name: &str| {
        let code = object(&format!(".text\n.globl {name}\n{name}: ret\n"));
        shared(&[code], Some(&format!("lib{name}.so"))).unwrap()
    };
    let [used, weak, unused, plain] = ["used", "weak", "unused", "plain"].map(library);
    let main =
        object(".text\n.globl _start\n_start: call used@PLT\ncall weak@PLT\nret\n.weak weak\n");
    let file = |name, bytes| Request::File { name, bytes };
    let link = |requests: &[Request<'_>]| {
        let selection = Selection::prepare(requests, "_start").unwrap();
        needed(
            &elf::link_selected(&selection, elf::Options::default())
                .unwrap()
                .bytes,
        )
    };
    let requests = [
        file("main.o", &main),
        Request::PushState,
        Request::AsNeeded,
        file("used.so", &used),
        file("weak.so", &weak),
        file("unused.so", &unused),
        Request::PopState,
        file("plain.so", &plain),
    ];
    assert_eq!(link(&requests), ["libused.so", "libplain.so"]);
    // An unconditional mention of the same library wins in either order.
    let mut again = requests.to_vec();
    again.push(file("unused.so", &unused));
    assert_eq!(link(&again), ["libused.so", "libunused.so", "libplain.so"]);
    assert_eq!(
        Selection::prepare(&[Request::PopState], "_start").unwrap_err(),
        "--pop-state without --push-state"
    );
}

#[test]
fn aarch64_shared_libraries_bind_like_x86_64_ones() {
    let arm = |source: &str| {
        let bytes = keel_asm::assemble_elf_object(source).unwrap();
        elf::link(
            &[Input {
                name: "lib.o",
                bytes: &bytes,
            }],
            elf::Options {
                shared: true,
                machine: elf::Machine::Aarch64,
                ..Default::default()
            },
        )
        .map(|e| e.bytes)
    };
    let bytes = arm(".text\n.globl api, internal\n.hidden internal\n\
         api:\nbl internal\nbl api\nadrp x0, :got:counter\nldr x0, [x0, :got_lo12:counter]\nret\n\
         internal: ret\nlocal_function: ret\n\
         .data\n.globl counter\ncounter: .quad 5\ntable: .quad api, local_function\n")
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert_eq!(bytes[16], object::elf::ET_DYN as u8);
    let mut kinds: Vec<_> = relocations(&file).into_iter().map(|r| (r.1, r.2)).collect();
    kinds.sort();
    assert_eq!(
        kinds,
        [
            (String::new(), object::elf::R_AARCH64_RELATIVE),
            ("api".into(), object::elf::R_AARCH64_ABS64),
            ("api".into(), object::elf::R_AARCH64_GLOB_DAT),
            ("counter".into(), object::elf::R_AARCH64_GLOB_DAT),
        ]
    );
    let error = arm(
        ".text\n.globl api\napi:\nadrp x0, counter\nldr x0, [x0, :lo12:counter]\nret\n\
         .data\n.globl counter\ncounter: .quad 5\n",
    )
    .unwrap_err();
    assert!(error.contains("compile with -fPIC"), "{error}");
    let error = arm(
        ".text\n.globl api\napi:\nmrs x0, tpidr_el0\nadd x0, x0, :tprel_hi12:value\n\
         add x0, x0, :tprel_lo12_nc:value\nret\n\
         .section .tbss,\"awT\",@nobits\n.type value,@object\nvalue: .zero 4\n",
    )
    .unwrap_err();
    assert!(error.contains("local-exec"), "{error}");
}

/// Three functions that call each other through the PLT.
const CHAIN: &str = ".text\n.globl first, second, third\n.type first, @function\n.type second, @function\n.type third, @function\n\
     first: call second@PLT\nret\nsecond: call third@PLT\nret\n.weak third\nthird: ret\n";

fn shared_with(source: &str, options: elf::Options) -> Result<Vec<u8>, keel_link::Error> {
    let options = elf::Options {
        shared: true,
        ..options
    };
    super::link_with("lib.o", &[object(source)], options).map(|e| e.bytes)
}

/// Defined dynamic symbols as (name, version, default version).
fn versions(bytes: &[u8]) -> Vec<(String, Option<String>, bool)> {
    use object::read::elf::{ElfFile64, FileHeader, SectionHeader};
    let file = ElfFile64::<object::Endianness>::parse(bytes).unwrap();
    let endian = file.endian();
    let table = file
        .elf_section_table()
        .versions(endian, bytes)
        .unwrap()
        .unwrap();
    assert_eq!(file.elf_header().e_type(endian), object::elf::ET_DYN);
    assert!(
        file.elf_section_table()
            .iter()
            .any(|s| s.sh_type(endian) == object::elf::SHT_GNU_VERDEF)
    );
    let mut symbols: Vec<_> = file
        .dynamic_symbols()
        .filter(|s| s.is_definition())
        .map(|s| {
            let index = table.version_index(endian, s.index());
            let version = table
                .version(index)
                .unwrap()
                .map(|v| String::from_utf8(v.name().to_vec()).unwrap());
            (s.name().unwrap().to_owned(), version, !index.is_hidden())
        })
        .collect();
    symbols.sort();
    symbols
}

fn defined(bytes: &[u8]) -> Vec<String> {
    let file = object::File::parse(bytes).unwrap();
    let mut names: Vec<_> = file
        .dynamic_symbols()
        .filter(|s| !s.is_undefined())
        .map(|s| s.name().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

/// The symbols that the loader binds for the library's own references.
fn bound_by_loader(bytes: &[u8]) -> Vec<String> {
    let file = object::File::parse(bytes).unwrap();
    let mut names: Vec<_> = relocations(&file).into_iter().map(|r| r.1).collect();
    names.sort();
    names
}

#[test]
fn version_scripts_define_versions_and_hide_local_names() {
    let script = |text: &str| elf::Options {
        version_script: Some(text.into()),
        soname: Some("libchain.so".into()),
        ..Default::default()
    };
    let bytes = shared_with(
        CHAIN,
        script("V1 { global: first; local: *; }; # old\nV2 { sec*; } V1; /* new */"),
    )
    .unwrap();
    let named = |name: &str, version: &str| (name.to_owned(), Some(version.to_owned()), true);
    assert_eq!(
        versions(&bytes),
        [named("first", "V1"), named("second", "V2")]
    );
    // `third` is hidden, so the call to it needs no loader.
    assert_eq!(bound_by_loader(&bytes), ["second"]);
    // A program that uses the library requires the versions it binds to.
    let main = object(".text\n.globl _start\n_start: call first@PLT\nret\n");
    let program = super::link_with("main.o", &[main, bytes], Default::default())
        .unwrap()
        .bytes;
    let file = object::File::parse(program.as_slice()).unwrap();
    let strings = file.section_by_name(".dynstr").unwrap().data().unwrap();
    assert!(strings.windows(4).any(|w| w == b"\0V1\0"));
    assert!(!strings.windows(4).any(|w| w == b"\0V2\0"));

    // An anonymous script only selects names. Exact names win over patterns.
    let bytes = shared_with(CHAIN, script("{ global: *; local: second; t[a-h]*; };")).unwrap();
    assert_eq!(defined(&bytes), ["first"]);
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert!(file.section_by_name(".gnu.version_d").is_none());

    let strict = elf::Options {
        no_undefined_version: true,
        ..script("{ global: first; missing; };")
    };
    let error = shared_with(CHAIN, strict).unwrap_err();
    assert!(error.contains("undefined symbol `missing`"), "{error}");
    shared_with(CHAIN, script("{ global: first; missing; };")).unwrap();
    let error = shared_with(CHAIN, script("{ first }")).unwrap_err();
    assert!(error.contains("version script: expected"), "{error}");
}

#[test]
fn symbolic_options_and_dynamic_lists_bind_references_inside_the_library() {
    use elf::Symbolic;
    let symbolic = |symbolic| elf::Options {
        symbolic,
        ..Default::default()
    };
    let list = elf::Options {
        dynamic_lists: vec!["{ second; };".into()],
        ..Default::default()
    };
    let except = elf::Options {
        export_dynamic_symbols: vec!["th*".into()],
        ..symbolic(Symbolic::All)
    };
    for (options, bound, flag) in [
        (symbolic(Symbolic::None), &["second", "third"][..], false),
        (symbolic(Symbolic::NonWeakFunctions), &["third"], false),
        (symbolic(Symbolic::Functions), &[], false),
        (symbolic(Symbolic::All), &[], true),
        (list, &["second"], false),
        (except, &["third"], false),
    ] {
        let bytes = shared_with(CHAIN, options).unwrap();
        assert_eq!(defined(&bytes), ["first", "second", "third"]);
        assert_eq!(bound_by_loader(&bytes), bound);
        let file = object::File::parse(bytes.as_slice()).unwrap();
        let flags = dynamic_tag(&bytes, &file, object::elf::DT_FLAGS).unwrap();
        assert_eq!(flags & u64::from(object::elf::DF_SYMBOLIC) != 0, flag);
    }
    // An executable exports what the options name.
    let options = elf::Options {
        pie: true,
        dynamic_lists: vec!["{ sec*; };".into()],
        export_dynamic_symbols: vec!["third".into()],
        entry: "first".into(),
        ..Default::default()
    };
    let bytes = super::link_with("main.o", &[object(CHAIN)], options)
        .unwrap()
        .bytes;
    assert_eq!(defined(&bytes), ["second", "third"]);
}

#[test]
fn archive_symbols_can_be_excluded_or_requested() {
    let used = object(".text\n.globl used\nused: ret\n");
    let extra = object(".text\n.globl extra\nextra: ret\n");
    let archive = super::archive(&[("used.o", used), ("extra.o", extra)]);
    let main = object(".text\n.globl api\napi: call used@PLT\nret\n");
    let link = |options: elf::Options| {
        let inputs = [("main.o", &main), ("dir/libparts.a", &archive)]
            .map(|(name, bytes)| Input { name, bytes });
        let options = elf::Options {
            shared: true,
            gc_sections: true,
            ..options
        };
        defined(&elf::link(&inputs, options).unwrap().bytes)
    };
    let exclude = |name: &str| elf::Options {
        exclude_libs: vec![name.into()],
        ..Default::default()
    };
    assert_eq!(link(Default::default()), ["api", "used"]);
    assert_eq!(link(exclude("libother.a")), ["api", "used"]);
    assert_eq!(link(exclude("libparts.a")), ["api"]);
    assert_eq!(link(exclude("ALL")), ["api"]);
    let undefined = elf::Options {
        undefined: vec!["extra".into(), "absent".into()],
        ..Default::default()
    };
    assert_eq!(link(undefined), ["api", "extra", "used"]);
}

#[test]
fn undefined_symbols_and_loader_flags_follow_the_z_options() {
    let source = ".text\n.globl api\napi: call missing@PLT\nret\n";
    shared_with(source, Default::default()).unwrap();
    let strict = elf::Options {
        no_undefined: true,
        ..Default::default()
    };
    let error = shared_with(source, strict).unwrap_err();
    assert!(error.contains("undefined symbol `missing`"), "{error}");
    let options = elf::Options {
        loader_flags: elf::LoaderFlags {
            no_delete: true,
            origin: true,
        },
        runpath: vec!["$ORIGIN".into()],
        legacy_rpath: true,
        stack_size: 0x20000,
        ..Default::default()
    };
    let bytes = shared_with(source, options).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert!(dynamic_tag(&bytes, &file, object::elf::DT_RPATH).is_some());
    assert!(dynamic_tag(&bytes, &file, object::elf::DT_RUNPATH).is_none());
    let headers = bytes[64..].as_chunks::<56>().0;
    let stack = headers
        .iter()
        .find(|h| h[..4] == object::elf::PT_GNU_STACK.to_le_bytes())
        .unwrap();
    assert_eq!(stack[40..48], 0x20000u64.to_le_bytes());
    use object::elf::{DF_1_NODELETE, DF_1_ORIGIN, DF_BIND_NOW, DF_ORIGIN, DT_FLAGS, DT_FLAGS_1};
    assert_eq!(
        dynamic_tag(&bytes, &file, DT_FLAGS),
        Some(u64::from(DF_BIND_NOW | DF_ORIGIN))
    );
    assert_eq!(
        dynamic_tag(&bytes, &file, DT_FLAGS_1),
        Some(u64::from(DF_1_NODELETE | DF_1_ORIGIN))
    );
}
