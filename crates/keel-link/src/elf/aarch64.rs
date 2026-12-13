//! AArch64 ELF relocation fields. All arithmetic is checked before insertion.
use crate::{Error, ErrorKind, Result, aarch64_fields};

pub(crate) fn width(kind: u32) -> Result<u64> {
    match kind {
        512..=573 => Ok(4),
        257 | 260 => Ok(8),
        258 | 261 | 273..=280 | 282..=286 | 299 | 311 | 312 => Ok(4),
        _ => Err(Error::new(
            ErrorKind::Unsupported,
            format!("unsupported AArch64 relocation {kind}"),
        )),
    }
}
pub(super) fn got(kind: u32) -> bool {
    matches!(kind, 311 | 312)
}

pub(super) fn apply(kind: u32, value: i128, place: i128, field: &[u8]) -> Result<Vec<u8>> {
    // TLS GOT-address fields use the ordinary instruction encodings.
    let alias = match kind {
        512 | 517 | 561 => Some(274),
        513 | 518 | 541 | 562 => Some(275),
        514 | 519 | 564 => Some(277),
        522 | 543 | 560 => Some(273),
        542 | 563 => Some(312),
        528..=530 => Some(kind + 21),
        _ => None,
    };
    if let Some(alias) = alias {
        return apply(alias, value, place, field);
    }
    let overflow = || {
        Error::new(
            ErrorKind::RelocationOverflow,
            format!("AArch64 relocation {kind} overflow or misalignment"),
        )
    };
    let signed = |delta, bits, scale| {
        aarch64_fields::signed_immediate(delta, bits, scale).ok_or_else(overflow)
    };
    // Data fields use 64-bit address arithmetic, which wraps. The 32-bit ones
    // accept both signed and unsigned values.
    if matches!(kind, 257 | 258 | 260 | 261) {
        let relative = matches!(kind, 260 | 261);
        let data = if relative { value - place } else { value } as i64;
        return match kind {
            257 | 260 => Ok(data.to_le_bytes().to_vec()),
            _ if (-(1 << 31)..1 << 32).contains(&data) => Ok((data as u32).to_le_bytes().to_vec()),
            _ => Err(overflow()),
        };
    }
    let mut word = u32::from_le_bytes(field[..4].try_into().unwrap());
    let instruction = |valid: bool| -> Result<()> {
        if valid {
            Ok(())
        } else {
            Err(format!("AArch64 relocation {kind} does not match instruction").into())
        }
    };
    match kind {
        515 | 516 | 520 | 521 | 523..=527 | 539 | 540 | 544..=548 | 565 | 566 => {
            let (group, checked) = match kind {
                515 | 520 | 539 | 565 | 524 | 545 => (1, true),
                523 | 544 => (2, true),
                525 | 546 => (1, false),
                526 | 547 => (0, true),
                _ => (0, false),
            };
            instruction(word & 0x1f800000 == 0x12800000 && word >> 29 & 3 != 1)?;
            if checked
                && (value < -(1i128 << (16 * (group + 1))) || value >= 1i128 << (16 * (group + 1)))
            {
                return Err(overflow());
            }
            let immediate = (((if checked && value < 0 { !value } else { value }) >> (16 * group))
                & 65535) as u32;
            if checked {
                word = (word & !(3 << 29)) | if value < 0 { 0 } else { 2 << 29 }; // MOVN or MOVZ
            }
            word = (word & !((65535 << 5) | (3 << 21))) | immediate << 5 | group << 21;
        }
        531..=538 | 552..=559 | 570..=573 => {
            let (scale, checked) = match kind {
                531..=538 => ((kind - 531) / 2, !kind.is_multiple_of(2)),
                552..=559 => ((kind - 552) / 2, kind.is_multiple_of(2)),
                570..=573 => (4, kind.is_multiple_of(2)),
                _ => unreachable!(),
            };
            if checked && !(0..4096).contains(&value) {
                return Err(overflow());
            }
            return apply(
                match scale {
                    0 => 278,
                    1 => 284,
                    2 => 285,
                    3 => 286,
                    _ => 299,
                },
                value,
                place,
                field,
            );
        }
        567 => {
            instruction(word & 0xffc00000 == 0xf9400000)?;
        }
        568 => {
            instruction(word & 0xffc00000 == 0x91000000)?;
        }
        569 => {
            instruction(word & 0xfffffc1f == 0xd63f0000)?;
        }
        549..=551 => {
            instruction(word & 0x7f000000 == 0x11000000)?;
            if value < 0 || (kind != 551 && value >= 1 << 24) || (kind == 550 && value >= 4096) {
                return Err(overflow());
            }
            let immediate = if kind == 549 {
                (value >> 12) & 4095
            } else {
                value & 4095
            };
            word = aarch64_fields::imm12(word & !(1 << 22), immediate as u32)
                | if kind == 549 { 1 << 22 } else { 0 };
        }
        282 | 283 => {
            instruction(word & 0xfc000000 == if kind == 283 { 0x94000000 } else { 0x14000000 })?;
            word = aarch64_fields::branch26(word, value - place).ok_or_else(overflow)?;
        }
        273 | 280 => {
            instruction(if kind == 273 {
                word & 0x3b000000 == 0x18000000
            } else {
                word & 0xff000010 == 0x54000000 || word & 0x7e000000 == 0x34000000
            })?;
            word = (word & !(0x7ffff << 5)) | signed(value - place, 19, 2)? << 5;
        }
        279 => {
            instruction(word & 0x7e000000 == 0x36000000)?;
            word = (word & !(0x3fff << 5)) | signed(value - place, 14, 2)? << 5;
        }
        274 | 275 | 276 | 311 => {
            let page = kind != 274;
            instruction(word & 0x9f000000 == if page { 0x90000000 } else { 0x10000000 })?;
            let delta = if page {
                (value & !4095) - (place & !4095)
            } else {
                value - place
            };
            let imm = if kind == 276 {
                ((delta >> 12) & 0x1fffff) as u32
            } else {
                signed(delta, 21, if page { 12 } else { 0 })?
            };
            word = aarch64_fields::adr(word, imm);
        }
        277 => {
            instruction(word & 0x7fc00000 == 0x11000000)?;
            word = aarch64_fields::imm12(word, (value & 4095) as u32);
        }
        278 | 284..=286 | 299 | 312 => {
            let scale = match kind {
                278 => 0,
                284 => 1,
                285 => 2,
                299 => 4,
                _ => 3,
            };
            instruction(
                aarch64_fields::load_store_scale(word) == Some(scale)
                    && (kind != 312 || word & 0xffc00000 == 0xf9400000),
            )?;
            word = aarch64_fields::scaled_low12(word, value, scale).ok_or_else(overflow)?;
        }
        _ => return Err(format!("unsupported AArch64 relocation {kind}").into()),
    }
    Ok(word.to_le_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::apply;

    #[test]
    fn data_fields_wrap_and_check_32_bit_ranges() {
        let wide = |kind, value, place| apply(kind, value, place, &[0; 8]).unwrap();
        assert_eq!(wide(257, -4, 0), (-4i64).to_le_bytes());
        assert_eq!(wide(257, 1 << 64, 0), [0; 8]);
        assert_eq!(wide(260, 0, 8), (-8i64).to_le_bytes());
        for (kind, place) in [(258, 0), (261, 0x400000)] {
            for value in [-(1i128 << 31), -1, (1 << 32) - 1] {
                let field = apply(kind, value + place, place, &[0; 4]).unwrap();
                assert_eq!(field, (value as u32).to_le_bytes());
            }
            // An absolute symbol -1 arrives as an unsigned 64-bit address.
            let wrapped = apply(kind, (1 << 64) - 1 + place, place, &[0; 4]).unwrap();
            assert_eq!(wrapped, [0xff; 4]);
            assert!(apply(kind, place - (1 << 31) - 1, place, &[0; 4]).is_err());
            assert!(apply(kind, place + (1 << 32), place, &[0; 4]).is_err());
        }
    }

    #[test]
    fn tls_local_exec_add_fields_and_overflow() {
        let add = 0x91000000u32.to_le_bytes();
        let hi = apply(549, 0x123456, 0, &add).unwrap();
        let lo = apply(551, 0x123456, 0, &add).unwrap();
        assert_eq!(u32::from_le_bytes(hi.try_into().unwrap()), 0x91448c00);
        assert_eq!(u32::from_le_bytes(lo.try_into().unwrap()), 0x91115800);
        assert!(apply(549, 1 << 24, 0, &add).is_err());
        assert!(apply(550, 4096, 0, &add).is_err());
        assert!(apply(550, 4095, 0, &add).is_ok());
        assert!(apply(549, 16, 0, &[0; 4]).is_err());
    }
}
