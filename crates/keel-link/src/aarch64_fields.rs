//! AArch64 instruction fields used by both Mach-O and ELF relocations.

pub(crate) fn signed_immediate(delta: i128, bits: u32, scale: u32) -> Option<u32> {
    let limit = 1i128 << (bits + scale - 1);
    if delta % (1i128 << scale) != 0 || !(-limit..limit).contains(&delta) {
        return None;
    }
    Some(((delta >> scale) & ((1i128 << bits) - 1)) as u32)
}

pub(crate) fn branch26(word: u32, delta: i128) -> Option<u32> {
    Some((word & 0xfc00_0000) | signed_immediate(delta, 26, 2)?)
}

/// The byte offset that a `b` or `bl` holds, which is the addend of a
/// Mach-O BRANCH26 relocation.
pub(crate) fn branch26_addend(word: u32) -> i64 {
    i64::from(((word & 0x3ffffff) as i32) << 6 >> 4)
}

pub(crate) fn adr(word: u32, immediate: u32) -> u32 {
    (word & !0x60ff_ffe0) | (immediate & 3) << 29 | (immediate >> 2) << 5
}

pub(crate) fn adrp(word: u32, address: i128, place: i128) -> Option<u32> {
    let encoded = ((word >> 29) & 3) | ((word >> 3) & 0x1ffffc);
    let addend = i128::from((encoded as i32) << 11 >> 11);
    let pages = ((address & !4095) - (place & !4095)) / 4096 + addend;
    Some(adr(word, signed_immediate(pages, 21, 0)?))
}

pub(crate) fn load_store_scale(word: u32) -> Option<u32> {
    if word & 0x3b00_0000 != 0x3900_0000 {
        return None;
    }
    Some(if word & 0x0480_0000 == 0x0480_0000 {
        4
    } else {
        word >> 30
    })
}

pub(crate) fn imm12(word: u32, immediate: u32) -> u32 {
    (word & !0x003f_fc00) | immediate << 10
}

pub(crate) fn scaled_low12(word: u32, address: i128, scale: u32) -> Option<u32> {
    let low = (address & 4095) as u32;
    low.is_multiple_of(1 << scale)
        .then(|| imm12(word, low >> scale))
}

#[cfg(test)]
mod tests {
    use super::adrp;

    #[test]
    fn adrp_i128_rejects_large_overflow_without_wrapping() {
        let base = 0x1_0000_0000i128;
        let overflowed = base + i128::from(i64::MAX);
        assert!(adrp(0x9000_0000, overflowed, base).is_none());
        assert!(adrp(0x9000_0000, base + 0x4000, base).is_some());
    }
}
