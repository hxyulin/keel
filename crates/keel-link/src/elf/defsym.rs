//! `--defsym` definitions: a name for an address or for another symbol's
//! definition.
use super::{Globals, Symbol, Unit};
use crate::{Error, ErrorKind, Result};
use object::{SymbolSection, elf};

/// The target of `--defsym=NAME=VALUE`: a symbol plus an offset, or an
/// absolute address without a symbol.
struct Value<'a> {
    symbol: Option<&'a str>,
    offset: u64,
}

fn number(text: &str) -> Option<u64> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn parse(text: &str) -> Option<Value<'_>> {
    let text = text.trim();
    if let Some(offset) = number(text) {
        return Some(Value {
            symbol: None,
            offset,
        });
    }
    let (symbol, offset) = match text.rfind(['+', '-']) {
        Some(at) => {
            let offset = number(text[at + 1..].trim())?;
            let negative = text.as_bytes()[at] == b'-';
            let offset = if negative {
                offset.wrapping_neg()
            } else {
                offset
            };
            (text[..at].trim_end(), offset)
        }
        None => (text, 0),
    };
    let name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '$' | '@');
    (!symbol.is_empty() && symbol.chars().all(name)).then_some(Value {
        symbol: Some(symbol),
        offset,
    })
}

/// The symbols that the definitions refer to, for archive selection.
pub(super) fn targets(definitions: &[(String, String)]) -> impl Iterator<Item = &str> {
    definitions
        .iter()
        .filter_map(|(_, value)| parse(value)?.symbol)
}

/// Adds each definition, in order, in place of any other of its name.
pub(super) fn apply<'a>(
    definitions: &'a [(String, String)],
    units: &mut [Unit<'a>],
    globals: &mut Globals<'a>,
) -> Result<()> {
    for (name, text) in definitions {
        let error =
            |kind, message: &str| Error::new(kind, format!("--defsym={name}={text}: {message}"));
        let value = parse(text).filter(|_| !name.is_empty()).ok_or_else(|| {
            error(
                ErrorKind::InvalidOption,
                "expected an address, or a symbol with an optional offset",
            )
        })?;
        if super::linker_owned(name) {
            return Err(error(ErrorKind::InvalidOption, "the name is reserved"));
        }
        let (unit, definition) = match value.symbol {
            None => (
                0,
                Symbol {
                    name,
                    section: SymbolSection::Absolute,
                    value: value.offset,
                    size: 0,
                    info: elf::STB_GLOBAL << 4,
                    other: 0,
                    id: globals.id(name),
                },
            ),
            Some(symbol) => {
                let (ui, si) = globals.get(symbol).ok_or_else(|| {
                    error(
                        ErrorKind::UndefinedSymbol,
                        "no input object defines the symbol",
                    )
                })?;
                let target = &units[ui].symbols[&si];
                if target.section == SymbolSection::Common {
                    return Err(error(
                        ErrorKind::Unsupported,
                        "common symbols are unsupported here",
                    ));
                }
                (
                    ui,
                    Symbol {
                        name,
                        value: target.value.wrapping_add(value.offset),
                        size: 0,
                        info: elf::STB_GLOBAL << 4 | target.info & 15,
                        other: 0,
                        id: globals.id(name),
                        ..target.clone()
                    },
                )
            }
        };
        let symbols = &mut units[unit].symbols;
        let index = symbols.bound();
        symbols.insert(index, definition);
        globals.insert(name, (unit, index));
    }
    Ok(())
}
