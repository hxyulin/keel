//! Narrow Thumb addressing modes and register lists.

use super::{Error, immediate, low};

pub(super) fn scaled(arg: &str, units: u16, scale: u16, line: usize) -> Result<u16, Error> {
    let imm = immediate(arg, units * scale, line)?;
    if !imm.is_multiple_of(scale) {
        return Err(Error::new(line, format!("expected a multiple of {scale}")));
    }
    Ok(imm / scale)
}

pub(super) fn memory(
    op: &str,
    args: &str,
    text_align: &mut u32,
    line: usize,
) -> Result<u16, Error> {
    let bad = || Error::new(line, "expected Rt, [Rn] or Rt, [Rn, offset]");
    let (rt, address) = args.split_once(',').ok_or_else(bad)?;
    let rt = low(rt.trim(), line)?;
    let fields = address
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(bad)?;
    let (rn, offset) = fields
        .split_once(',')
        .map_or((fields.trim(), "#0"), |(n, offset)| {
            (n.trim(), offset.trim())
        });
    if rn.eq_ignore_ascii_case("sp") || rn.eq_ignore_ascii_case("pc") {
        let base = match (op, rn.eq_ignore_ascii_case("sp")) {
            ("ldr", false) => {
                // LDR (literal) uses Align(PC, 4). Linking must preserve PC modulo four.
                *text_align = (*text_align).max(4);
                0x4800
            }
            ("str", true) => 0x9000,
            ("ldr", true) => 0x9800,
            _ => return Err(Error::new(line, "invalid SP or PC transfer")),
        };
        return Ok(base | (rt << 8) | scaled(offset, 255, 4, line)?);
    }
    let rn = low(rn, line)?;
    let (imm_base, scale, reg_base) = match op {
        "str" => (0x6000, 4, 0x5000),
        "ldr" => (0x6800, 4, 0x5800),
        "strb" => (0x7000, 1, 0x5400),
        "ldrb" => (0x7800, 1, 0x5c00),
        "strh" => (0x8000, 2, 0x5200),
        "ldrh" => (0x8800, 2, 0x5a00),
        _ => return Err(bad()),
    };
    let prefix = if offset.starts_with('#') {
        imm_base | (scaled(offset, 31, scale, line)? << 6)
    } else {
        reg_base | (low(offset, line)? << 6)
    };
    Ok(prefix | (rn << 3) | rt)
}

pub(super) fn stack(op: &str, args: &str, line: usize) -> Result<u16, Error> {
    let (base, extra) = if op == "push" {
        (0xb400, "lr")
    } else {
        (0xbc00, "pc")
    };
    let list = args
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| Error::new(line, "expected a register list in braces"))?;
    let mut mask = 0;
    for item in list.split(',').map(str::trim) {
        let bits = if item.eq_ignore_ascii_case(extra) {
            1 << 8
        } else if let Some((first, last)) = item.split_once('-') {
            let first = low(first.trim(), line)?;
            let last = low(last.trim(), line)?;
            if first > last {
                return Err(Error::new(line, "backwards register range"));
            }
            ((1 << (last + 1)) - 1) & !((1 << first) - 1)
        } else {
            1 << low(item, line)?
        };
        if mask & bits != 0 {
            return Err(Error::new(line, "duplicate register in stack operation"));
        }
        mask |= bits;
    }
    Ok(base | mask)
}

pub(super) fn low_pair(op: &str) -> Option<u16> {
    Some(match op {
        "ands" => 0x4000,
        "eors" => 0x4040,
        "lsls" => 0x4080,
        "lsrs" => 0x40c0,
        "asrs" => 0x4100,
        "cmp" => 0x4280,
        "orrs" => 0x4300,
        "sxth" => 0xb200,
        "sxtb" => 0xb240,
        "uxth" => 0xb280,
        "uxtb" => 0xb2c0,
        _ => return None,
    })
}
