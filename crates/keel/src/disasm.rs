//! Object-file presentation; the byte decoder has no object or compiler dependency.
use object::{Architecture, BinaryFormat, Object, ObjectSection, ObjectSymbol, SymbolKind};
use std::collections::BTreeMap;
use std::fmt::Write;

pub(super) fn run(args: &[String]) -> Result<(), String> {
    let opts = super::parse_options(args, super::OptionCommand::Disasm)?;
    let input = opts
        .input
        .as_ref()
        .ok_or("usage: keel disasm <input.o> [-o output.txt]")?;
    let source = super::input::Source::open(input).map_err(|e| format!("{input}: {e}"))?;
    let file = object::File::parse(source.bytes()).map_err(|e| format!("{input}: {e}"))?;
    let arch = file.architecture();
    let supported = match arch {
        Architecture::Arm => file.format() == BinaryFormat::Elf && !file.is_64(),
        Architecture::Aarch64 | Architecture::X86_64 => {
            matches!(file.format(), BinaryFormat::Elf | BinaryFormat::MachO)
        }
        _ => false,
    };
    if !supported || !file.is_little_endian() {
        return Err(
            "disasm supports little-endian Thumb ELF32 and AArch64 or x86-64 Mach-O/ELF".into(),
        );
    }
    let mut output = String::new();
    for section in file
        .sections()
        .filter(|s| s.kind() == object::SectionKind::Text)
    {
        let bytes = section.data().map_err(|e| format!("{input}: {e}"))?;
        if bytes.is_empty() {
            continue;
        }
        let name = section.name().map_err(|e| e.to_string())?;
        writeln!(output, "\n{name}:").unwrap();
        let mut symbols = Vec::new();
        let mut mappings = BTreeMap::new();
        for symbol in file
            .symbols()
            .filter(|s| s.section_index() == Some(section.index()))
        {
            let Ok(label) = symbol.name() else { continue };
            if label.is_empty() || !matches!(symbol.kind(), SymbolKind::Text | SymbolKind::Unknown)
            {
                continue;
            }
            let mut address = symbol.address();
            if arch == Architecture::Arm {
                if symbol.kind() == SymbolKind::Text {
                    // AAELF32 §5.5.3. Thumb function values have bit zero set.
                    address &= !1;
                } else if symbol.is_local() && arm_mapping(&mut mappings, address, label)? {
                    continue;
                }
            } else if label.starts_with("$x") || label.starts_with("$d") {
                continue;
            }
            symbols.push((address, label));
        }
        symbols.sort_unstable();
        symbols.dedup();
        let mut symbols = symbols.into_iter().peekable();
        let mut mappings = mappings.into_iter().peekable();
        let mut thumb = false;
        let mut it = keel_disasm::thumb::ItState::default();
        let mut offset = 0;
        let mut x86_code = true;
        while offset < bytes.len() {
            let address = section.address().wrapping_add(offset as u64);
            let (length, assembly) = if arch == Architecture::Arm {
                while let Some((_, state)) = mappings.next_if(|(value, _)| *value <= address) {
                    thumb = state;
                    it = keel_disasm::thumb::ItState::default();
                }
                // Never feed literal pool bytes to a truncated wide instruction.
                let remaining = &bytes[offset..];
                let end = mappings.peek().map_or(remaining.len(), |(next, _)| {
                    remaining.len().min((*next - address) as usize)
                });
                let span = &remaining[..end];
                if thumb && let Some(op) = keel_disasm::thumb::decode(span, address) {
                    (op.len(), Some(it.assembly(&op)))
                } else {
                    (span.len().min(4), None)
                }
            } else if arch == Architecture::Aarch64 {
                let length = (bytes.len() - offset).min(4);
                let assembly = <[u8; 4]>::try_from(&bytes[offset..offset + length])
                    .ok()
                    .map(|word| keel_disasm::decode_word(word, address).assembly());
                (length, assembly)
            } else if x86_code {
                if let Some(instruction) = keel_disasm::x86::decode(&bytes[offset..], address) {
                    (instruction.bytes.len(), Some(instruction.assembly()))
                } else {
                    // An unknown x86 instruction has no trustworthy length.
                    // Keep the rest as data rather than invent boundaries.
                    x86_code = false;
                    ((bytes.len() - offset).min(15), None)
                }
            } else {
                ((bytes.len() - offset).min(15), None)
            };
            let chunk = &bytes[offset..offset + length];
            while let Some((value, name)) = symbols.next_if(|(value, _)| *value <= address) {
                // A symbol inside the previous instruction has no line.
                if value == address {
                    writeln!(output, "{address:016x} <{name}>:").unwrap();
                }
            }
            write!(output, "  {address:016x}: ").unwrap();
            for index in 0..if arch == Architecture::X86_64 { 15 } else { 4 } {
                if let Some(byte) = chunk.get(index) {
                    write!(output, "{byte:02x} ").unwrap();
                } else {
                    output.push_str("   ");
                }
            }
            if let Some(assembly) = assembly {
                writeln!(output, " {assembly}").unwrap();
            } else {
                let values: Vec<_> = chunk.iter().map(|b| format!("0x{b:02x}")).collect();
                writeln!(output, " .byte {}", values.join(", ")).unwrap();
            }
            offset += length;
        }
    }
    // Release mapped input before writing, including when input == output.
    drop(file);
    drop(source);
    super::write_output(&opts, &output)
}

// AAELF32 §5.5.5. Local mapping symbols mark region boundaries. Omit them from labels.
// Entries may have a dot suffix and need not arrive in address order.
fn arm_mapping(
    mappings: &mut BTreeMap<u64, bool>,
    address: u64,
    label: &str,
) -> Result<bool, String> {
    let thumb = match label.split('.').next() {
        Some("$t") => true,
        Some("$d" | "$a") => false,
        _ => return Ok(false),
    };
    if thumb && !address.is_multiple_of(2) {
        return Err(format!("unaligned Thumb mapping at {address:#x}"));
    }
    if let Some(old) = mappings.insert(address, thumb)
        && old != thumb
    {
        return Err(format!("conflicting Arm mappings at {address:#x}"));
    }
    Ok(true)
}
