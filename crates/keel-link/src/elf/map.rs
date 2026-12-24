//! The link map (`-Map`), in LLD's format: one line per output section, input
//! section and symbol, each level indented further than the one above it.
use super::{Placed, debug};
use crate::Result;
use object::{Object, ObjectSection, SymbolSection, elf};
use std::fmt::Write;

const SECTION: &str = "        ";
const SYMBOL: &str = "                ";

fn line(map: &mut String, address: u64, size: u64, align: u64, what: std::fmt::Arguments<'_>) {
    // Without a linker script, load addresses are the virtual ones.
    let _ = writeln!(
        map,
        "{address:16x} {address:16x} {size:8x} {align:5} {what}"
    );
}

/// The file an output section's bytes come from, when it is only one.
#[derive(Clone, Copy)]
enum Owner<'a> {
    None,
    Input(&'a str),
    Several,
}

/// Describe the finished output file `bytes`.
pub(super) fn write(
    placed: &Placed<'_>,
    debug: &debug::Layout<'_>,
    bytes: &[u8],
) -> Result<String> {
    let mut owners = vec![Owner::None; placed.sections.len()];
    let mut symbols: Vec<Vec<(u64, u64, &str)>> = vec![Vec::new(); placed.sections.len()];
    for (ui, unit) in placed.units.iter().enumerate() {
        for &section in unit.sections.values() {
            owners[section] = match owners[section] {
                Owner::None => Owner::Input(&unit.name),
                _ => Owner::Several,
            };
        }
        for (si, symbol) in unit.symbols.iter() {
            let kind = symbol.info & 15;
            if symbol.name.is_empty()
                || matches!(kind, elf::STT_SECTION | elf::STT_FILE)
                || symbol.global() && symbol.global_definition(placed.globals) != Some((ui, si))
            {
                continue;
            }
            let section = match symbol.section {
                SymbolSection::Common => placed.common_locations.get(symbol.name).map(|c| c.0),
                _ => symbol.mapped_section(&unit.sections),
            };
            if let Some(section) = section {
                let common = placed.common_sizes.get(symbol.name).copied();
                let size = common.filter(|_| symbol.global()).unwrap_or(symbol.size);
                let address = placed.definition_address(ui, symbol)?;
                symbols[section].push((address, size, symbol.name));
            }
        }
    }
    let mut map = format!(
        "{:>16} {:>16} {:>8} {:>5} {:7} {:7} Symbol\n",
        "VMA", "LMA", "Size", "Align", "Out", "In"
    );
    let file = object::read::elf::ElfFile64::<object::Endianness>::parse(bytes)
        .map_err(|e| e.to_string())?;
    // The object crate skips the null section header.
    for (index, output) in file.sections().enumerate() {
        let name = output.name().map_err(|e| e.to_string())?;
        let (address, size, align) = (output.address(), output.size(), output.align());
        line(&mut map, address, size, align, format_args!("{name}"));
        let Some(members) = placed.headers.groups.get(index) else {
            let mut found = false;
            for (offset, input, unit) in debug.inputs(placed.units, name) {
                found = true;
                let size = input.data.len() as u64;
                let what = format_args!("{SECTION}{unit}:({name})");
                line(&mut map, offset, size, input.align, what);
            }
            if !found {
                let what = format_args!("{SECTION}<internal>:({name})");
                line(&mut map, address, size, align, what);
            }
            continue;
        };
        for &member in members {
            let section = &placed.sections[member];
            let owner = match owners[member] {
                Owner::Input(name) => name,
                Owner::None | Owner::Several => "<internal>",
            };
            let name = match owners[member] {
                Owner::None if section.name == ".bss.common" => "COMMON",
                _ => &section.name,
            };
            line(
                &mut map,
                placed.base + section.offset,
                section.size,
                section.align,
                format_args!("{SECTION}{owner}:({name})"),
            );
            symbols[member].sort_by_key(|&(address, ..)| address);
            for &(address, size, name) in &symbols[member] {
                line(&mut map, address, size, 1, format_args!("{SYMBOL}{name}"));
            }
        }
    }
    Ok(map)
}
