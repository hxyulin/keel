use super::{link_with, object as assemble};
use keel_link::elf;
use object::{Object, ObjectSection, ObjectSymbol};

#[test]
fn map_lists_output_sections_input_sections_and_symbols() {
    let objects = [
        assemble(
            ".text\n.globl _start\n_start: call helper\nret\n.size _start,.-_start\n\
             .section .text.local,\"ax\",@progbits\nlocal: ret\n\
             .comm shared,8,8\n.data\n.globl value\nvalue: .quad shared\n.size value,8\n",
        ),
        assemble(".text\n.globl helper\nhelper: ret\n"),
    ];
    let options = |map| elf::Options {
        map,
        ..Default::default()
    };
    let linked = link_with("map.o", &objects, options(true)).unwrap();
    let plain = link_with("map.o", &objects, options(false)).unwrap();
    assert_eq!(linked.bytes, plain.bytes);
    assert_eq!(plain.map, None);
    let map = linked.map.unwrap();
    let mut lines = map.lines();
    assert_eq!(
        lines.next(),
        Some("             VMA              LMA     Size Align Out     In      Symbol")
    );
    // (depth, address, size, name) of each line.
    let lines: Vec<_> = lines
        .map(|line| {
            let mut fields = line.split_whitespace();
            let mut hex = || u64::from_str_radix(fields.next().unwrap(), 16).unwrap();
            let (address, load, size) = (hex(), hex(), hex());
            assert_eq!(address, load);
            let name = &line[49..];
            let depth = (name.len() - name.trim_start().len()) / 8;
            (depth, address, size, name.trim_start())
        })
        .collect();
    let file = object::File::parse(plain.bytes.as_slice()).unwrap();
    let sections: Vec<_> = file
        .sections()
        .map(|s| (0, s.address(), s.size(), s.name().unwrap().to_owned()))
        .collect();
    let outputs = lines.iter().filter(|l| l.0 == 0);
    let outputs: Vec<_> = outputs.map(|l| (l.0, l.1, l.2, l.3.to_owned())).collect();
    assert_eq!(outputs, sections);
    for name in ["_start", "helper", "local", "value", "shared"] {
        let symbol = file.symbols().find(|s| s.name() == Ok(name)).unwrap();
        let line = (2, symbol.address(), symbol.size(), name);
        assert!(lines.contains(&line), "{line:x?} in\n{map}");
    }
    let names: Vec<_> = lines.iter().map(|l| (l.0, l.3)).collect();
    let at = |line| names.iter().position(|n| *n == line).unwrap();
    assert_eq!(at((2, "local")), at((1, "map.o:(.text.local)")) + 1);
    assert_eq!(at((2, "shared")), at((1, "<internal>:(COMMON)")) + 1);
    assert!(names.contains(&(1, "<internal>:(.symtab)")));
}
