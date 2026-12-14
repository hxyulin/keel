#[path = "link/dead_strip.rs"]
mod dead_strip;
#[path = "link/dylib.rs"]
mod dylib;
#[path = "link/file_output.rs"]
mod file_output;
#[path = "link/icf.rs"]
mod icf;
#[path = "link/native.rs"]
mod native;
#[path = "link/owned.rs"]
mod owned;
#[path = "link/private_extern.rs"]
mod private_extern;
#[path = "link/section_bounds.rs"]
mod section_bounds;
#[path = "link/unwind.rs"]
mod unwind;
use keel_link::{Dylib, Input, Options};
fn options() -> Options {
    Options {
        dylibs: vec![Dylib {
            install_name: "/usr/lib/libSystem.B.dylib".into(),
            exports: ["_puts"].into_iter().collect(),
            weak_exports: Default::default(),
        }],
        ..Options::default()
    }
}
fn object(s: &str) -> Vec<u8> {
    keel_asm::assemble(s).unwrap().to_macho().unwrap()
}
#[test]
fn malformed_inputs_never_panic() {
    for n in 0..128 {
        let bytes = vec![0; n];
        assert!(
            keel_link::link(
                &[Input {
                    name: "bad",
                    bytes: &bytes
                }],
                options()
            )
            .is_err()
        );
    }
    let valid = object(".globl _main\n_main:\nmov w0, #0\nret\n");
    for n in 0..valid.len() {
        assert!(
            keel_link::link(
                &[Input {
                    name: "truncated",
                    bytes: &valid[..n]
                }],
                options()
            )
            .is_err()
        );
    }
}
#[test]
fn undefined_and_duplicate_are_diagnostics() {
    let bad = object(".globl _main\n_main:\nb _missing\n");
    assert!(
        keel_link::link(
            &[Input {
                name: "missing.o",
                bytes: &bad
            }],
            options()
        )
        .err()
        .unwrap()
        .contains("_missing")
    );
    let main = object(".globl _main\n_main:\nret\n");
    assert!(
        keel_link::link(
            &[
                Input {
                    name: "a",
                    bytes: &main
                },
                Input {
                    name: "b",
                    bytes: &main
                }
            ],
            options()
        )
        .err()
        .unwrap()
        .contains("duplicate")
    );
}
#[test]
fn executable_layout_and_eager_imports_are_deterministic() {
    let main = object(
        ".globl _main\n_main:\n.cfi_startproc\nstp x29,x30,[sp,#-16]!\nmov x29,sp\n.cfi_def_cfa x29,16\n.cfi_offset x29,-16\n.cfi_offset x30,-8\nadrp x0, Lmsg@PAGE\nadd x0,x0,Lmsg@PAGEOFF\nbl _puts\nmov w0,#0\nldp x29,x30,[sp],#16\nret\n.cfi_endproc\n.section __TEXT,__cstring,cstring_literals\nLmsg:\n.asciz \"hello\"\n",
    );
    let build = || {
        keel_link::link(
            &[Input {
                name: "main.o",
                bytes: &main,
            }],
            options(),
        )
        .unwrap()
    };
    let a = build();
    let b = build();
    assert_eq!(a.bytes, b.bytes);
    assert_eq!(&a.bytes[..4], &0xfeedfacfu32.to_le_bytes());
    assert!(a.bytes.windows(6).any(|s| s == b"_puts\0"));
    assert!(a.bytes.windows(13).any(|s| s == b"__unwind_info"));
}

#[test]
fn tls_zero_fill_is_accepted_and_branch_overflow_is_explicit() {
    let tls = object(".globl _main\n_main:\nret\n.tbss _thread,8,3\n");
    keel_link::link(
        &[Input {
            name: "tls.o",
            bytes: &tls,
        }],
        options(),
    )
    .unwrap();
    let mut branch =
        object(".subsections_via_symbols\n.globl _main\n_main:\nb _far\n.globl _far\n_far:\nret\n");
    // Make the branch destination an absolute address far below the PIE.
    let word = |at: usize, b: &[u8]| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let mut at = 32;
    while word(at, &branch) != 2 {
        at += word(at + 4, &branch);
    }
    let (offset, count, strings) = (
        word(at + 8, &branch),
        word(at + 12, &branch),
        word(at + 16, &branch),
    );
    for i in 0..count {
        let at = offset + i * 16;
        let name = strings + word(at, &branch);
        if branch[name..].starts_with(b"_far\0") {
            branch[at + 4] = 3;
            branch[at + 5] = 0;
            branch[at + 8..at + 16].fill(0);
        }
    }
    assert!(
        keel_link::link(
            &[Input {
                name: "range.o",
                bytes: &branch
            }],
            options()
        )
        .is_err()
    );
}

/// A file that keeps only its 64 KiB pages that are not all zero.
#[derive(Default)]
struct SparseFile {
    pages: std::collections::BTreeMap<u64, Vec<u8>>,
    at: u64,
    len: u64,
}
impl SparseFile {
    const PAGE: u64 = 1 << 16;
    /// The stretch of one page that starts at the cursor, at most `len` long.
    fn stretch(&self, len: usize) -> (u64, usize, usize) {
        let within = (self.at % Self::PAGE) as usize;
        let len = len.min(Self::PAGE as usize - within);
        (self.at / Self::PAGE, within, len)
    }
}
impl std::io::Write for SparseFile {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let (page, within, len) = self.stretch(data.len());
        let data = &data[..len];
        if self.pages.contains_key(&page) || data.iter().any(|&b| b != 0) {
            let page = self.pages.entry(page);
            page.or_insert_with(|| vec![0; Self::PAGE as usize])[within..within + len]
                .copy_from_slice(data);
        }
        self.at += len as u64;
        self.len = self.len.max(self.at);
        Ok(len)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl std::io::Read for SparseFile {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        let (page, within, len) = self.stretch(data.len());
        let len = len.min(self.len.saturating_sub(self.at) as usize);
        match self.pages.get(&page) {
            Some(page) => data[..len].copy_from_slice(&page[within..within + len]),
            None => data[..len].fill(0),
        }
        self.at += len as u64;
        Ok(len)
    }
}
impl std::io::Seek for SparseFile {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.at = match to {
            std::io::SeekFrom::Start(at) => at,
            std::io::SeekFrom::End(by) => self.len.checked_add_signed(by).unwrap(),
            std::io::SeekFrom::Current(by) => self.at.checked_add_signed(by).unwrap(),
        };
        Ok(self.at)
    }
}

/// This links a 136 MiB image, because `__TEXT` cannot hold zero-fill
/// sections. It is the one test of that size. The output goes to a file that
/// drops zero pages and nothing goes to disk; the input and the linker's
/// copy of it make the test peak near 300 MiB of memory.
#[test]
fn branches_past_128_mib_go_through_islands() {
    use object::{Object, ObjectSection, ObjectSymbol};
    const GAP: usize = 136 << 20;
    let near = object(
        ".subsections_via_symbols\n.globl _main, _near\n_main:\nstp x29,x30,[sp,#-16]!\n\
         bl _far\nbl _puts\nldp x29,x30,[sp],#16\nret\n_near:\nret\n",
    );
    let far = object(".subsections_via_symbols\n.globl _far\n_far:\nadd w0,w0,#1\nb _near\n");
    // An object whose `__text` is `GAP` zero bytes after the file's end.
    let small = object(".text\n.space 4\n");
    let field = |at: usize| u32::from_le_bytes(small[at..at + 4].try_into().unwrap());
    // The segment command follows the header, and its one section follows it.
    assert_eq!([field(32), field(96)], [0x19, 1]);
    let start = small.len().next_multiple_of(16);
    let mut gap = vec![0; start + GAP];
    gap[..small.len()].copy_from_slice(&small);
    let segment_start = u64::from_le_bytes(small[72..80].try_into().unwrap()) as usize;
    gap[64..72].copy_from_slice(&(GAP as u64).to_le_bytes());
    gap[80..88].copy_from_slice(&((start + GAP - segment_start) as u64).to_le_bytes());
    gap[144..152].copy_from_slice(&(GAP as u64).to_le_bytes());
    gap[152..156].copy_from_slice(&(start as u32).to_le_bytes());

    let inputs = [("near.o", &near), ("gap.o", &gap), ("far.o", &far)]
        .map(|(name, bytes)| Input { name, bytes });
    let mut image = SparseFile::default();
    keel_link::link_to(&inputs, options(), &mut image).unwrap();
    let image = object::ReadCache::new(image);
    let file = object::File::parse(&image).unwrap();
    let symbol = |name: &str| {
        let symbol = file.symbols().find(|s| s.name() == Ok(name));
        symbol.unwrap().address()
    };
    let text = file.section_by_name("__text").unwrap();
    let word = |address: u64| {
        let bytes = text.data_range(address, 4).unwrap().unwrap();
        u32::from_le_bytes(bytes.try_into().unwrap())
    };
    // Where the `b` or `bl` at `address` leads through its island.
    let lands = |address: u64| {
        let branch = word(address);
        assert_eq!(branch & 0x7c00_0000, 0x1400_0000);
        let island = address.wrapping_add_signed(i64::from((branch << 6) as i32 >> 4));
        let [adrp, add, br] = [0, 4, 8].map(|at| word(island + at));
        assert_eq!(
            [adrp & 0x9f00_001f, add & 0xffc0_03ff, br],
            [0x9000_0010, 0x9100_0210, 0xd61f_0200]
        );
        let pages = (((adrp >> 5) & 0x7ffff) << 2 | (adrp >> 29) & 3) as i32;
        (island & !4095).wrapping_add_signed(i64::from(pages << 11 >> 11) << 12)
            + u64::from((add >> 10) & 4095)
    };
    let [main, near, far] = ["_main", "_near", "_far"].map(symbol);
    assert!(far - main > 128 << 20);
    assert_eq!(word(far), 0x1100_0400);
    assert_eq!(lands(main + 4), far);
    assert_eq!(
        lands(main + 8),
        file.section_by_name("__stubs").unwrap().address()
    );
    assert_eq!(lands(far + 4), near);
}

fn archive(members: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut a = b"!<arch>\n".to_vec();
    for (name, bytes) in members {
        a.extend_from_slice(
            format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                format!("{name}/"),
                0,
                0,
                0,
                "100644",
                bytes.len()
            )
            .as_bytes(),
        );
        a.extend_from_slice(bytes);
        if !a.len().is_multiple_of(2) {
            a.push(b'\n');
        }
    }
    a
}

fn assert_archive_image(inputs: &[(&str, &[u8])], extracted: &[(&str, &[u8])]) {
    let build = |inputs: &[(&str, &[u8])]| {
        keel_link::link(
            &inputs
                .iter()
                .map(|&(name, bytes)| Input { name, bytes })
                .collect::<Vec<_>>(),
            options(),
        )
        .unwrap()
    };
    let actual = build(inputs);
    let expected = build(extracted);
    assert_eq!(actual.bytes, expected.bytes);
    assert_eq!(actual.warnings, expected.warnings);
}

#[test]
fn archive_cycles_reverse_chains_and_cross_archive_order_preserve_image() {
    let main = object(".globl _main\n_main: b _a\n");
    let a = object(".globl _a\n_a: b _b\nb _c\n");
    let b = object(".globl _b\n_b: b _a\n");
    let c = object(".globl _c\n_c: ret\n");
    let alternative = object(".globl _b\n_b: mov w0,#99\nret\n");
    let early = archive(&[
        ("b.o", b.clone()),
        ("c.o", c.clone()),
        ("unused.o", main.clone()),
    ]);
    let late = archive(&[("a.o", a.clone()), ("other-b.o", alternative)]);
    let expected = [("main", main.as_slice()), ("a", &a), ("b", &b), ("c", &c)];
    // Ordinary objects are included before extraction, even when placed after
    // archives; later archives can pull from earlier ones at the fixed point.
    for inputs in [
        vec![
            ("early.a", early.as_slice()),
            ("late.a", &late),
            ("main", &main),
        ],
        vec![
            ("main", main.as_slice()),
            ("early.a", &early),
            ("late.a", &late),
        ],
    ] {
        assert_archive_image(&inputs, &expected);
    }
    let entry = archive(&[
        ("c.o", c.clone()),
        ("b.o", b.clone()),
        ("a.o", a.clone()),
        ("main.o", main.clone()),
    ]);
    assert_archive_image(
        &[("entry.a", &entry)],
        &[("main", &main), ("a", &a), ("c", &c), ("b", &b)],
    );
}

#[test]
fn archive_candidates_recheck_satisfied_names_and_prioritize_new_earlier_members() {
    let main = object(".globl _main\n_main: b _a\nb _b\n");
    let c = object(".globl _c\n_c: ret\n");
    let a = object(".globl _a\n_a: b _c\n.globl _b\n_b: ret\n");
    let duplicate = object(".globl _b\n_b: ret\n");
    let ar = archive(&[
        ("__.SYMDEF", b"intentionally unusable index".to_vec()),
        ("c.o", c.clone()),
        ("a.o", a.clone()),
        ("duplicate.o", duplicate),
    ]);
    assert_archive_image(
        &[("main", &main), ("lib.a", &ar)],
        &[("main", &main), ("a", &a), ("c", &c)],
    );
}

#[test]
fn archive_weak_references_pull_members_and_included_weak_definitions_satisfy_names() {
    let mut main = object(".globl _main\n_main: b _f\n");
    weak_symbol(&mut main, "_f", 0x40);
    let mut weak = object(".globl _f\n_f: mov w0,#17\nret\n");
    weak_symbol(&mut weak, "_f", 0x80);
    let strong = object(".globl _f\n_f: mov w0,#29\nret\n.globl _g\n_g: ret\n");
    let ar = archive(&[("weak.o", weak.clone()), ("strong.o", strong.clone())]);
    // Matching Apple ld64, weak undefined references pull archive members.
    assert_archive_image(
        &[("main", &main), ("lib.a", &ar)],
        &[("main", &main), ("weak", &weak)],
    );
    let force = object(".globl _force\n_force: b _g\n");
    assert_archive_image(
        &[
            ("main", &main),
            ("weak", &weak),
            ("force", &force),
            ("lib.a", &ar),
        ],
        &[
            ("main", &main),
            ("weak", &weak),
            ("force", &force),
            ("strong", &strong),
        ],
    );
}

#[test]
fn archive_commons_satisfy_names_but_cannot_trigger_extraction() {
    let main = object(".globl _main\n_main: b _f\n");
    let common = object(".comm _f,8,3\n");
    let ar = archive(&[("common.o", common.clone())]);
    let error = keel_link::link(
        &[
            Input {
                name: "main",
                bytes: &main,
            },
            Input {
                name: "common.a",
                bytes: &ar,
            },
        ],
        options(),
    )
    .err()
    .unwrap();
    assert_eq!(
        error,
        "undefined symbol `_f`: absent from input definitions and selected macOS arm64 TBD interfaces"
    );

    let strong = object(".globl _f\n_f: ret\n.globl _g\n_g: ret\n");
    let ar = archive(&[("strong.o", strong.clone())]);
    assert_archive_image(
        &[("main", &main), ("common", &common), ("lib.a", &ar)],
        &[("main", &main), ("common", &common)],
    );
    let with_common = object(".globl _a\n_a: ret\n.comm _f,16,4\n");
    let both = object(".globl _main\n_main: b _a\nb _f\n");
    let common_ar = archive(&[("a.o", with_common.clone()), ("strong.o", strong.clone())]);
    assert_archive_image(
        &[("main", &both), ("lib.a", &common_ar)],
        &[("main", &both), ("a", &with_common)],
    );
    let force = object(".globl _force\n_force: b _g\n");
    assert_archive_image(
        &[
            ("main", &main),
            ("common", &common),
            ("force", &force),
            ("lib.a", &ar),
        ],
        &[
            ("main", &main),
            ("common", &common),
            ("force", &force),
            ("strong", &strong),
        ],
    );
}

#[test]
fn a_common_extracts_the_member_with_its_data_definition() {
    let main = object(
        ".globl _main\n_main: adrp x0, _v@PAGE\nadd x0, x0, _v@PAGEOFF\nret\n.comm _v,4,2\n",
    );
    let code = object(".globl _v\n_v: ret\n");
    let data = object(".data\n.globl _v\n_v: .long 5\n");
    let later = object(".data\n.globl _v\n_v: .long 7\n");
    // One member, then several: the first data definition wins over code.
    let one = archive(&[("data.o", data.clone())]);
    let many = archive(&[
        ("code.o", code),
        ("data.o", data.clone()),
        ("later.o", later),
    ]);
    for ar in [&one, &many] {
        assert_archive_image(
            &[("main", &main), ("lib.a", ar)],
            &[("main", &main), ("data", &data)],
        );
    }
    // The common may itself come from a member that a reference extracts, and
    // a member needed for another name supplies the definition first.
    let caller = object(".globl _main\n_main: b _a\n");
    let common = object(".globl _a\n_a: ret\n.comm _v,4,2\n");
    let ar = archive(&[("data.o", data.clone()), ("common.o", common.clone())]);
    assert_archive_image(
        &[("main", &caller), ("lib.a", &ar)],
        &[("main", &caller), ("common", &common), ("data", &data)],
    );
    let wanted = object(".globl _a\n_a: ret\n.data\n.globl _v\n_v: .long 9\n");
    let both = object(".globl _main\n_main: b _a\n.comm _v,4,2\n");
    let ar = archive(&[("data.o", data), ("wanted.o", wanted.clone())]);
    assert_archive_image(
        &[("main", &both), ("lib.a", &ar)],
        &[("main", &both), ("wanted", &wanted)],
    );
}

/// strip and install_name_tool reject any other order, and any gap.
#[test]
fn linkedit_tables_are_contiguous_and_in_the_order_apple_tools_require() {
    let main = object(
        ".globl _main\n_main: bl _puts\nbl _helper\nret\n_helper: ret\nLtemp: ret\n.data\n.globl _p\n_p: .quad _main\n.quad _puts\n",
    );
    // macOS 11 gets opcode streams, macOS 13 chained fixups.
    for minimum in [11 << 16, 13 << 16] {
        let image = keel_link::link(
            &[Input {
                name: "main.o",
                bytes: &main,
            }],
            Options {
                minimum_macos: minimum,
                ..options()
            },
        )
        .unwrap()
        .bytes;
        let u32le = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap()) as usize;
        let mut command = std::collections::BTreeMap::new();
        let mut at = 32;
        for _ in 0..u32le(16) {
            command.insert(u32le(at), at);
            at += u32le(at + 4);
        }
        let symtab = command[&2];
        let dysymtab = command[&0xb];
        let data = |kind: usize| {
            let at = command[&kind];
            (u32le(at + 8), u32le(at + 12))
        };
        let mut tables: Vec<_> = if let Some(&info) = command.get(&0x80000022) {
            [8, 16, 24, 40]
                .map(|field| (u32le(info + field), u32le(info + field + 4)))
                .into()
        } else {
            vec![data(0x80000034), data(0x80000033)]
        };
        assert_eq!(command.contains_key(&0x80000034), minimum >= 12 << 16);
        let (starts, size) = data(0x26);
        tables.push((starts, size));
        tables.push((u32le(symtab + 8), u32le(symtab + 12) * 16));
        tables.push((u32le(dysymtab + 56), u32le(dysymtab + 60) * 4));
        tables.push((u32le(symtab + 16), u32le(symtab + 20)));
        for pair in tables.windows(2) {
            assert!(pair[0].1 != 0, "{tables:x?}");
            let end = pair[0].0 + pair[0].1;
            assert_eq!(end.next_multiple_of(8), pair[1].0, "{tables:x?}");
        }
        // The strings end at 8 bytes; the signature goes at the next 16.
        let last = tables.last().unwrap();
        assert_eq!(last.1 % 8, 0);
        assert_eq!((last.0 + last.1).next_multiple_of(16), image.len());
        // Function starts name _main and _helper, not the Ltemp label.
        let file = object::File::parse(image.as_slice()).unwrap();
        let address = |name| {
            use object::{Object, ObjectSymbol};
            file.symbols()
                .find(|s| s.name() == Ok(name))
                .unwrap()
                .address()
        };
        let mut decoded = Vec::new();
        let (mut at, mut previous) = (starts, 0x1_0000_0000);
        loop {
            let (mut delta, mut shift) = (0u64, 0);
            loop {
                let byte = image[at];
                at += 1;
                delta |= u64::from(byte & 0x7f) << shift;
                shift += 7;
                if byte & 0x80 == 0 {
                    break;
                }
            }
            if delta == 0 {
                break;
            }
            previous += delta;
            decoded.push(previous);
        }
        assert_eq!(decoded, [address("_main"), address("_helper")]);
    }
}

#[test]
fn local_symbols_reach_the_symbol_table_before_the_globals() {
    use object::{Object, ObjectSymbol};
    let main = object(
        ".subsections_via_symbols\n.globl _main\n_main: bl _puts\nb _leaf\n_leaf: ret\n_dead: ret\nl_private: ret\n\
         .data\n_value: .quad 1\n",
    );
    for dead_strip in [false, true] {
        let image = keel_link::link(
            &[Input {
                name: "main.o",
                bytes: &main,
            }],
            Options {
                dead_strip,
                ..options()
            },
        )
        .unwrap()
        .bytes;
        let image = object::File::parse(&*image).unwrap();
        let symbols: Vec<_> = image
            .symbols()
            .map(|s| (s.name().unwrap(), s.is_local()))
            .collect();
        let locals: &[_] = if dead_strip {
            &["_leaf"]
        } else {
            &["_dead", "_leaf", "_value"]
        };
        let names = symbols[..locals.len()].iter().map(|s| s.0);
        assert!(names.eq(locals.iter().copied()), "{symbols:?}");
        assert!(
            symbols.iter().all(|s| s.1 == locals.contains(&s.0)),
            "{symbols:?}"
        );
    }
}

#[test]
fn extracted_archive_duplicates_keep_member_diagnostic_and_unused_inputs_are_validated() {
    let main = object(".globl _main\n_main: b _a\nb _b\n");
    let a = object(".globl _a\n_a: ret\n.globl _shared\n_shared: ret\n");
    let b = object(".globl _b\n_b: ret\n.globl _shared\n_shared: ret\n");
    let ar = archive(&[("a.o", a), ("b.o", b)]);
    let error = |bytes: &[u8]| {
        keel_link::link(
            &[
                Input {
                    name: "main",
                    bytes: &main,
                },
                Input {
                    name: "lib.a",
                    bytes,
                },
            ],
            options(),
        )
        .err()
        .unwrap()
    };
    assert_eq!(error(&ar), "lib.a(b.o): duplicate definition `_shared`");
    let ar = archive(&[("unused.o", vec![0; 64])]);
    assert_eq!(
        error(&ar),
        "lib.a(unused.o): expected a thin little-endian arm64 MH_OBJECT"
    );
}

#[test]
fn selected_archive_payload_and_debug_snapshot_match_direct_input() {
    let selected = object(
        ".globl _main\n_main: adrp x0, _value@PAGE\nadd x0, x0, _value@PAGEOFF\nret\n.data\n_value: .quad 42\n.section __DWARF,__debug_info,regular,debug\n.byte 1,2,3,4\n",
    );
    let unused = object(
        ".globl _unused\n_unused: ret\n.section __DWARF,__debug_info,regular,debug\n.byte 5,6,7,8\n",
    );
    let ar = archive(&[("unused.o", unused), ("selected.o", selected.clone())]);
    let link = |name, bytes| {
        let mut options = options();
        options.debug_directory = Some(std::env::temp_dir().join("keel-archive-snapshot"));
        keel_link::link(&[Input { name, bytes }], options).unwrap()
    };
    let direct = link("lib.a(selected.o)", &selected);
    let extracted = link("lib.a", &ar);
    assert_eq!(extracted.bytes, direct.bytes);
    assert_eq!(extracted.warnings, direct.warnings);
    assert_eq!(extracted.debug_objects.len(), 1);
    assert_eq!(extracted.debug_objects[0].bytes, selected);
    assert_eq!(
        extracted.debug_objects[0].path,
        direct.debug_objects[0].path
    );
}

#[test]
fn single_member_archive_paths_preserve_images_and_downstream_diagnostics() {
    let main = object(".globl _main\n_main: ret\n");
    let entry = archive(&[("entry.o", main.clone())]);
    assert_archive_image(&[("entry.a", &entry)], &[("main", &main)]);
    // The ordinary entry appears after the archive and leaves no demand.
    assert_archive_image(&[("entry.a", &entry), ("main", &main)], &[("main", &main)]);

    let caller = object(".globl _main\n_main: b _f\n");
    let member = object(".globl _f\n_f: b _missing\n");
    let ar = archive(&[("member.o", member.clone())]);
    let link_error = |inputs: &[(&str, &[u8])]| {
        keel_link::link(
            &inputs
                .iter()
                .map(|&(name, bytes)| Input { name, bytes })
                .collect::<Vec<_>>(),
            options(),
        )
        .err()
        .unwrap()
    };
    assert_eq!(
        link_error(&[("main", &caller), ("entry.a", &entry)]),
        link_error(&[("main", &caller)]),
    );
    assert_eq!(
        link_error(&[("main", &caller), ("lib.a", &ar)]),
        link_error(&[("main", &caller), ("lib.a(member.o)", &member)]),
    );
    let duplicate = object(".globl _main\n_main: ret\n.globl _f\n_f: ret\n");
    let ar = archive(&[("duplicate.o", duplicate)]);
    assert_eq!(
        link_error(&[("main", &caller), ("lib.a", &ar)]),
        "lib.a(duplicate.o): duplicate definition `_main`",
    );
}

#[test]
fn no_archive_demand_still_eagerly_validates_inputs_in_order() {
    let main = object(".globl _main\n_main: ret\n");
    let malformed = vec![0; 64];
    let bad_archive = archive(&[("unused.o", malformed.clone())]);
    for ordinary_first in [false, true] {
        let archive_input = Input {
            name: "bad.a",
            bytes: &bad_archive,
        };
        let ordinary_input = Input {
            name: "bad.o",
            bytes: &malformed,
        };
        let mut inputs = vec![Input {
            name: "main",
            bytes: &main,
        }];
        let expected = if ordinary_first {
            inputs.extend([ordinary_input, archive_input]);
            "bad.o: expected a thin little-endian arm64 MH_OBJECT"
        } else {
            inputs.extend([archive_input, ordinary_input]);
            "bad.a(unused.o): expected a thin little-endian arm64 MH_OBJECT"
        };
        assert_eq!(keel_link::link(&inputs, options()).err().unwrap(), expected,);
    }
}
#[test]
fn same_named_local_got_symbols_stay_object_local() {
    let first = object(
        ".globl _main\n_main:\nadrp x0,_local@GOTPAGE\nldr x0,[x0,_local@GOTPAGEOFF]\nret\n.data\n_local:\n.quad 1\n",
    );
    let second = object(
        ".globl _other\n_other:\nadrp x0,_local@GOTPAGE\nldr x0,[x0,_local@GOTPAGEOFF]\nret\n.data\n_local:\n.quad 2\n",
    );
    keel_link::link(
        &[
            Input {
                name: "one",
                bytes: &first,
            },
            Input {
                name: "two",
                bytes: &second,
            },
        ],
        options(),
    )
    .unwrap();
}

#[test]
fn tentative_common_alignment_and_strong_override() {
    let main = object(
        ".globl _main\n_main:\nadrp x0,_common@PAGE\nadd x0,x0,_common@PAGEOFF\nret\n.comm _common,32,4\n",
    );
    let other = object(".globl _other\n_other:\nret\n.comm _common,64,5\n");
    let strong = object(".data\n.globl _common\n.p2align 5\n_common:\n.space 128\n");
    for inputs in [
        vec![
            Input {
                name: "main",
                bytes: &main,
            },
            Input {
                name: "other",
                bytes: &other,
            },
        ],
        vec![
            Input {
                name: "main",
                bytes: &main,
            },
            Input {
                name: "strong",
                bytes: &strong,
            },
        ],
    ] {
        keel_link::link(&inputs, options()).unwrap();
    }
}

#[test]
fn multiple_bss_contributions_remain_zero_fill_without_file_copy() {
    let main = object(".globl _main\n_main:\nret\n.zerofill __DATA,__bss,_first,16,3\n");
    let other = object(".zerofill __DATA,__bss,_second,64,4\n");
    keel_link::link(
        &[
            Input {
                name: "first",
                bytes: &main,
            },
            Input {
                name: "second",
                bytes: &other,
            },
        ],
        options(),
    )
    .unwrap();
}

#[test]
fn pointer_to_got_ignores_apple_assembler_placeholder_words() {
    let base = object(
        ".globl _main\n_main:\nret\n.section __TEXT,__gcc_except_tab\nLref:\n.long _puts@GOT-Lref\n",
    );
    let mut placeholder = base.clone();
    let word = |at: usize, b: &[u8]| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    // Locate the data word through the serialized section header, independently
    // of the linker's reader. Apple uses a nonzero placeholder in this field.
    let count = word(32 + 64, &base);
    let section = (0..count)
        .map(|i| 32 + 72 + i * 80)
        .find(|&s| &base[s..s + 16] == b"__gcc_except_tab")
        .unwrap();
    let offset = word(section + 48, &base);
    placeholder[offset..offset + 4].copy_from_slice(&0xbfffffe0u32.to_le_bytes());
    let build = |bytes: &[u8]| {
        keel_link::link(
            &[Input {
                name: "got.o",
                bytes,
            }],
            options(),
        )
        .unwrap()
        .bytes
    };
    assert_eq!(build(&base), build(&placeholder));
}

#[test]
fn local_branch_target_can_share_an_imports_name() {
    let mut local = object(
        ".subsections_via_symbols\n.globl _main\n_main:\nb _puts\n.globl _puts\n_puts:\nret\n",
    );
    let word = |at: usize, b: &[u8]| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let mut at = 32;
    while word(at, &local) != 2 {
        at += word(at + 4, &local);
    }
    let (offset, count, strings) = (
        word(at + 8, &local),
        word(at + 12, &local),
        word(at + 16, &local),
    );
    for i in 0..count {
        let at = offset + i * 16;
        if local[strings + word(at, &local)..].starts_with(b"_puts\0") {
            local[at + 4] = 0xe;
        }
    }
    let imported = object(".globl _other\n_other:\nb _puts\n");
    keel_link::link(
        &[
            Input {
                name: "local",
                bytes: &local,
            },
            Input {
                name: "imported",
                bytes: &imported,
            },
        ],
        options(),
    )
    .unwrap();
}

fn symbol_entry(bytes: &[u8], name: &str) -> usize {
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    let mut at = 32;
    while word(at) != 2 {
        at += word(at + 4);
    }
    let (offset, count, strings) = (word(at + 8), word(at + 12), word(at + 16));
    (0..count)
        .map(|i| offset + i * 16)
        .find(|&at| {
            let start = strings + word(at);
            bytes[start..].starts_with(format!("{name}\0").as_bytes())
        })
        .unwrap()
}
fn weak_symbol(bytes: &mut [u8], name: &str, desc: u16) {
    let at = symbol_entry(bytes, name);
    bytes[at + 6..at + 8].copy_from_slice(&desc.to_le_bytes());
}

#[test]
fn live_imports_match_emitted_names_and_suppliers_after_selection() {
    use object::Object;

    let main = object(
        r#"
.subsections_via_symbols
.globl _main
.globl _dead
.weak_reference _optional
_main:
adrp x0,_storage@PAGE
add x0,x0,_storage@PAGEOFF
adrp x0,section$start$__DATA$empty@PAGE
add x0,x0,section$start$__DATA$empty@PAGEOFF
bl _helper
bl _choice
bl _optional
b _shared
_dead:
bl _dead_candidate
b _dead_missing
"#,
    );
    let weak = object(
        ".subsections_via_symbols\n.globl _choice\n.weak_definition _choice\n_choice:\nb _loser\n",
    );
    let members = archive(&[
        (
            "selected.o",
            object(
                ".globl _helper\n.globl _choice\n_helper:\nb _candidate\n_choice:\nret\n.comm _storage,8,3\n",
            ),
        ),
        (
            "unused.o",
            object(".globl _unused\n_unused:\nb _unselected\n"),
        ),
    ]);
    let inputs = [
        Input {
            name: "main.o",
            bytes: &main,
        },
        Input {
            name: "weak.o",
            bytes: &weak,
        },
        Input {
            name: "helpers.a",
            bytes: &members,
        },
    ];
    let opts = || Options {
        dead_strip: true,
        dylibs: vec![
            Dylib {
                install_name: "/earlier.dylib".into(),
                exports: ["_shared", "_optional"].into_iter().collect(),
                weak_exports: ["_shared"].into_iter().collect(),
            },
            Dylib {
                install_name: "/strong.dylib".into(),
                exports: ["_shared"].into_iter().collect(),
                weak_exports: Default::default(),
            },
            Dylib {
                install_name: "/candidate.dylib".into(),
                exports: [
                    "_candidate",
                    "_shared",
                    "_dead_candidate",
                    "_helper",
                    "_storage",
                ]
                .into_iter()
                .collect(),
                weak_exports: [
                    "_candidate",
                    "_shared",
                    "_dead_candidate",
                    "_helper",
                    "_storage",
                ]
                .into_iter()
                .collect(),
            },
        ],
        ..Options::default()
    };
    let imports = keel_link::live_imports(&inputs, opts()).unwrap();
    let image = keel_link::link(&inputs, opts()).unwrap();
    let file = object::File::parse(image.bytes.as_slice()).unwrap();
    let emitted = file.imports().unwrap();
    let actual: Vec<_> = imports
        .iter()
        .map(|import| {
            (
                import.name.as_str(),
                import.install_name.as_deref(),
                import.weak,
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("_candidate", Some("/candidate.dylib"), false),
            ("_optional", Some("/earlier.dylib"), true),
            ("_shared", Some("/strong.dylib"), false),
        ]
    );
    assert_eq!(
        actual
            .iter()
            .map(|(name, library, _)| (name.as_bytes(), library.unwrap().as_bytes()))
            .collect::<Vec<_>>(),
        emitted
            .iter()
            .map(|import| (import.name(), import.library()))
            .collect::<Vec<_>>()
    );

    let required_dead_code = || Options {
        required_exports: vec!["_dead".into()],
        ..opts()
    };
    let error = keel_link::live_imports(&inputs, required_dead_code()).unwrap_err();
    assert!(
        error.contains("undefined symbol `_dead_missing`"),
        "{error}"
    );
    assert_eq!(
        error,
        keel_link::link(&inputs, required_dead_code()).unwrap_err()
    );
}

#[test]
fn strong_overrides_weak_in_both_orders_and_weak_keeps_first() {
    let main = object(".globl _main\n_main:\nb _f\n");
    let mut weak = object(".globl _f\n_f:\nmov w0,#17\nret\n");
    weak_symbol(&mut weak, "_f", 0x80);
    let strong = object(".globl _f\n_f:\nmov w0,#29\nret\n");
    for objects in [
        vec![&weak, &strong],
        vec![&strong, &weak],
        vec![&weak, &weak],
    ] {
        let mut inputs = vec![Input {
            name: "main",
            bytes: &main,
        }];
        inputs.extend(objects.iter().map(|bytes| Input {
            name: "memory",
            bytes,
        }));
        let exe = keel_link::link(&inputs, options()).unwrap();
        let at = symbol_entry(&exe.bytes, "_f");
        let address = u64::from_le_bytes(exe.bytes[at + 8..at + 16].try_into().unwrap());
        let offset = (address - 0x1_0000_0000) as usize;
        let word = u32::from_le_bytes(exe.bytes[offset..offset + 4].try_into().unwrap());
        let expected = if std::ptr::eq(objects[0], objects[1]) {
            17
        } else {
            29
        };
        assert_eq!((word >> 5) & 65535, expected);
    }
}
#[test]
fn missing_weak_import_is_permitted_but_a_strong_reference_still_fails() {
    let mut main = object(
        ".globl _main\n_main:\nadrp x0,_absent@GOTPAGE\nldr x0,[x0,_absent@GOTPAGEOFF]\nret\n",
    );
    weak_symbol(&mut main, "_absent", 0x40);
    let weak_input = Input {
        name: "weak",
        bytes: &main,
    };
    let weak_inputs = std::slice::from_ref(&weak_input);
    let image = keel_link::link(weak_inputs, options()).unwrap();
    assert_eq!(
        keel_link::live_imports(weak_inputs, options()).unwrap(),
        [keel_link::LiveImport {
            name: "_absent".into(),
            install_name: None,
            weak: true
        }]
    );
    let at = symbol_entry(&image.bytes, "_absent");
    assert_eq!(&image.bytes[at + 4..at + 8], &[1, 0, 0x40, 0xfe]);

    let strong = object(".globl _other\n_other:\nb _absent\n");
    let mixed = [
        weak_input,
        Input {
            name: "strong",
            bytes: &strong,
        },
    ];
    let error = keel_link::link(&mixed, options()).unwrap_err();
    assert!(error.contains("undefined symbol `_absent`"));
    assert_eq!(
        keel_link::live_imports(&mixed, options()).unwrap_err(),
        error
    );
}
#[test]
fn tls_descriptors_stay_contiguous_across_inputs() {
    use object::{Object, ObjectSection, ObjectSymbol};

    let a = object(
        ".globl _main\n_main: ret\n.section __DATA,__thread_vars,thread_local_variables\n.p2align 3\n.globl _a\n_a: .quad 0, 0, 0\n",
    );
    let b = object(
        ".section __DATA,__thread_vars,thread_local_variables\n.p2align 4\n.globl _b\n_b: .quad 0, 0, 0\n",
    );
    let a = Input {
        name: "a.o",
        bytes: &a,
    };
    let b = Input {
        name: "b.o",
        bytes: &b,
    };
    for inputs in [[a, b], [b, a]] {
        let image = keel_link::link(&inputs, options()).unwrap();
        let file = object::File::parse(&*image.bytes).unwrap();
        let descriptors = file.section_by_name("__thread_vars").unwrap();
        let address = |name| file.symbol_by_name(name).unwrap().address();
        assert_eq!(descriptors.size(), 48);
        assert_eq!(address("_b") % 16, 0);
        assert_eq!(address("_a").abs_diff(address("_b")), 24);
    }
}

#[test]
fn tlvp_requires_a_descriptor_and_debug_paths_are_explicit() {
    let main = object(
        ".globl _main\n_main:\nadrp x0,_ordinary@TLVPPAGE\nldr x0,[x0,_ordinary@TLVPPAGEOFF]\nret\n.data\n.globl _ordinary\n_ordinary:\n.quad 0\n",
    );
    assert!(
        keel_link::link(
            &[Input {
                name: "memory",
                bytes: &main
            }],
            options()
        )
        .err()
        .unwrap()
        .contains("TLS descriptor")
    );
    let mut opts = options();
    opts.debug_directory = Some("relative".into());
    assert!(
        keel_link::link(&[], opts)
            .err()
            .unwrap()
            .contains("absolute")
    );
}

#[test]
fn discarded_debug_payload_preserves_image_and_requested_archive_snapshots() {
    let source = ".text\n.globl _main\n_main:\nmov w0,#0\nret\n";
    let plain = object(source);
    let debug = object(&format!(
        "{source}.section __DWARF,__debug_str,regular,debug\n.asciz \"retained debug bytes\"\n"
    ));
    let build = |bytes: &[u8], opts| {
        keel_link::link(
            &[Input {
                name: "memory.o",
                bytes,
            }],
            opts,
        )
        .unwrap()
    };
    let expected = build(&plain, options());
    let omitted = build(&debug, options());
    assert_eq!(expected.bytes, omitted.bytes);
    assert!(omitted.debug_objects.is_empty());
    assert_eq!(omitted.warnings.len(), 1);

    let unused = object(
        ".text\n.globl _unused\n_unused:\nret\n.section __DWARF,__debug_str,regular,debug\n.asciz \"unused\"\n",
    );
    let ar = archive(&[("entry.o", debug.clone()), ("unused.o", unused)]);
    let mut opts = options();
    opts.debug_directory = Some(std::env::temp_dir().join("keel-memory-debug-snapshots"));
    let retained = build(&ar, opts);
    assert!(retained.warnings.is_empty());
    assert_eq!(retained.debug_objects.len(), 1);
    assert_eq!(retained.debug_objects[0].bytes, debug);
}

#[test]
fn embedded_bitcode_is_dropped_from_objects_and_archive_members() {
    let source = ".text\n.globl _main\n_main:\nmov w0,#0\nret\n";
    let bitcode = ".section __LLVM,__bitcode,regular\n.byte 0x42,0x43,0xc0,0xde\n.section __LLVM,__cmdline,regular\n.byte 0\n";
    let plain = object(source);
    let embedded = object(&format!("{source}{bitcode}"));
    let link = |bytes: &[u8], name| {
        keel_link::link(&[Input { name, bytes }], options())
            .unwrap()
            .bytes
    };
    let expected = link(&plain, "plain.o");
    assert_eq!(link(&embedded, "embedded.o"), expected);
    let member = object(&format!(".text\n.globl _helper\n_helper:\nret\n{bitcode}"));
    let caller = object(".text\n.globl _main\n_main:\nbl _helper\nret\n");
    let ar = archive(&[("helper.o", member)]);
    keel_link::link(
        &[
            Input {
                name: "main.o",
                bytes: &caller,
            },
            Input {
                name: "libhelper.a",
                bytes: &ar,
            },
        ],
        options(),
    )
    .unwrap();
}

#[test]
fn discarded_debug_payload_still_requires_valid_file_bounds() {
    let mut bytes = object(
        ".text\n.globl _main\n_main:\nret\n.section __DWARF,__debug_str,regular,debug\n.asciz \"debug\"\n",
    );
    let read =
        |bytes: &[u8], at| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    let mut at = 32;
    let mut found = false;
    for _ in 0..read(&bytes, 16) {
        if read(&bytes, at) == 0x19 {
            for i in 0..read(&bytes, at + 64) {
                let section = at + 72 + i * 80;
                if &bytes[section..section + 11] == b"__debug_str" {
                    bytes[section + 48..section + 52].copy_from_slice(&u32::MAX.to_le_bytes());
                    found = true;
                }
            }
        }
        at += read(&bytes, at + 4);
    }
    assert!(found);
    for retain in [false, true] {
        let mut opts = options();
        if retain {
            opts.debug_directory = Some(std::env::temp_dir().join("keel-invalid-debug"));
        }
        let error = keel_link::link(
            &[Input {
                name: "bad-debug.o",
                bytes: &bytes,
            }],
            opts,
        )
        .err()
        .unwrap();
        assert!(error.contains("truncated Mach-O input"), "{error}");
    }
}

#[test]
fn undersized_macho_commands_cannot_read_the_next_payload() {
    let original = object(".globl _main\n_main:\nmov w0, #0\nret\n");
    let ncmds = u32::from_le_bytes(original[16..20].try_into().unwrap());
    let mut at = 32;
    let mut version = None;
    for _ in 0..ncmds {
        let cmd = u32::from_le_bytes(original[at..at + 4].try_into().unwrap());
        let size = u32::from_le_bytes(original[at + 4..at + 8].try_into().unwrap()) as usize;
        if cmd == 0x32 {
            version = Some((at, size));
            break;
        }
        at += size;
    }
    let (at, size) = version.expect("assembler emits LC_BUILD_VERSION");
    assert_eq!(size, 24);
    for cmd in [0x24u32, 0x29] {
        let mut bytes = original.clone();
        bytes[16..20].copy_from_slice(&(ncmds + 1).to_le_bytes());
        bytes[at..at + 24].fill(0);
        bytes[at..at + 4].copy_from_slice(&cmd.to_le_bytes());
        bytes[at + 4..at + 8].copy_from_slice(&8u32.to_le_bytes());
        bytes[at + 8..at + 12].copy_from_slice(&0x2eu32.to_le_bytes());
        bytes[at + 12..at + 16].copy_from_slice(&16u32.to_le_bytes());
        let error = keel_link::link(
            &[Input {
                name: "undersized.o",
                bytes: &bytes,
            }],
            options(),
        )
        .expect_err("undersized command must be rejected");
        assert!(error.contains("load command size"), "cmd={cmd:#x}: {error}");
    }
}

/// Decode the weak-binding stream into names and the segment offsets bound
/// to each, in stream order.
fn weak_binds(bytes: &[u8]) -> Vec<(String, Vec<u64>)> {
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    let mut command = 32;
    let (offset, size) = loop {
        if u32_at(command) == 0x8000_0022 {
            break (u32_at(command + 24), u32_at(command + 28));
        }
        command += u32_at(command + 4);
    };
    let mut stream = bytes[offset..offset + size].iter().copied();
    let leb = |stream: &mut dyn Iterator<Item = u8>| {
        let (mut value, mut shift) = (0u64, 0);
        loop {
            let byte = stream.next().unwrap();
            value |= u64::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                return value;
            }
        }
    };
    let mut records: Vec<(String, Vec<u64>)> = Vec::new();
    let mut at = 0;
    while let Some(op) = stream.next() {
        match op & 0xf0 {
            0x00 => break,
            0x40 => {
                let name = stream.by_ref().take_while(|&b| b != 0).collect();
                records.push((String::from_utf8(name).unwrap(), Vec::new()));
            }
            0x50 => {}
            0x60 => _ = leb(&mut stream),
            0x70 => at = leb(&mut stream),
            0x90 => records.last_mut().unwrap().1.push(at),
            _ => panic!("unexpected weak-binding opcode {op:#x}"),
        }
    }
    records
}

#[test]
fn weak_binding_groups_records_by_name_in_address_order() {
    let main = object(
        ".globl _main\n_main:\nret\n.globl _wb\n.weak_definition _wb\n_wb:\nret\n\
         .globl _wa\n.weak_definition _wa\n_wa:\nret\n\
         .data\n.quad _wb\n.quad _wa\n.quad _wb\n.quad _wa+8\n",
    );
    let exe = keel_link::link(
        &[Input {
            name: "weak.o",
            bytes: &main,
        }],
        options(),
    )
    .unwrap();
    let records = weak_binds(&exe.bytes);
    let names: Vec<_> = records.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["_wa", "_wb"]);
    let (wa, wb) = (&records[0].1, &records[1].1);
    assert_eq!(wa.len(), 2);
    assert_eq!(wb.len(), 2);
    // Pointers alternate _wb, _wa, _wb, _wa, eight bytes apart.
    assert_eq!(wb[0] + 8, wa[0]);
    assert_eq!(wb[1], wb[0] + 16);
    assert_eq!(wa[1], wa[0] + 16);
}

#[test]
fn debug_map_function_ends_use_the_next_symbol_by_address() {
    // Globals are not in address order in the symbol table, and local L
    // labels do not end a function.
    let main = object(
        ".globl _zfirst\n_zfirst:\nnop\nLinside:\nnop\n.globl _asecond\n_asecond:\nnop\n\
         .globl _main\n_main:\nmov w0,#0\nnop\nret\n\
         .section __DWARF,__debug_info,regular,debug\n.byte 0\n",
    );
    let mut opts = options();
    opts.debug_directory = Some(std::env::temp_dir().join("keel-debug-map-function-ends"));
    let exe = keel_link::link(
        &[Input {
            name: "ends.o",
            bytes: &main,
        }],
        opts,
    )
    .unwrap();
    use object::read::macho::{MachOFile64, Nlist};
    let file = MachOFile64::<object::Endianness>::parse(exe.bytes.as_slice()).unwrap();
    let endian = object::Endianness::Little;
    let table = file.macho_symbol_table();
    let entries: Vec<_> = table
        .iter()
        .filter(|n| n.n_type() == 0x24)
        .map(|n| {
            let name = n.name(endian, table.strings()).unwrap();
            (String::from_utf8(name.to_vec()).unwrap(), n.n_value(endian))
        })
        .collect();
    let mut sizes: Vec<_> = entries
        .chunks(2)
        .map(|pair| {
            assert_eq!(pair[1].0, "");
            (pair[0].0.as_str(), pair[1].1)
        })
        .collect();
    sizes.sort();
    assert_eq!(sizes, [("_asecond", 4), ("_main", 12), ("_zfirst", 8)]);
}

/// Link failures convert into boxed errors, so `?` works in callers that
/// return `Box<dyn Error>` or another error type built on it.
#[test]
fn link_errors_are_std_errors() {
    fn link(bytes: &[u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        keel_link::link(
            &[keel_link::Input {
                name: "bad.o",
                bytes,
            }],
            keel_link::Options::default(),
        )?;
        Ok(())
    }
    let error = link(&[0; 4]).unwrap_err();
    let error = error.downcast_ref::<keel_link::Error>().unwrap();
    assert_eq!(*error, "explicit libSystem TBD interface is required");
}

#[test]
fn omitted_dwarf_warns_once_for_multiple_selected_archive_members() {
    let main = object(
        ".globl _main\n_main: b _helper\n.section __DWARF,__debug_str,regular,debug\n.asciz \"main\"\n",
    );
    let helper = object(
        ".globl _helper\n_helper: ret\n.section __DWARF,__debug_str,regular,debug\n.asciz \"helper\"\n",
    );
    let bytes = archive(&[("entry.o", main), ("helper.o", helper)]);
    let image = keel_link::link(
        &[Input {
            name: "lib.a",
            bytes: &bytes,
        }],
        options(),
    )
    .unwrap();
    assert_eq!(
        image
            .warnings
            .iter()
            .filter(|warning| warning.contains("DWARF input omitted"))
            .count(),
        1
    );
    let mut retained = options();
    retained.debug_directory = Some(std::env::temp_dir().join("keel-warning-debug"));
    let image = keel_link::link(
        &[Input {
            name: "lib.a",
            bytes: &bytes,
        }],
        retained,
    )
    .unwrap();
    assert!(
        !image
            .warnings
            .iter()
            .any(|warning| warning.contains("DWARF input omitted"))
    );
}
