//! Thumb instruction fields shared by assembly and relocation.

/// Encode a Thumb BL relative to the instruction address plus four.
/// Armv7-M BL T1 encodes S:I1:I2:imm10:imm11:0 with Jn = NOT(In XOR S).
pub fn encode_bl(distance: i64) -> Option<[u8; 4]> {
    if !(-(1 << 24)..(1 << 24)).contains(&distance) || distance & 1 != 0 {
        return None;
    }
    let s = (distance >> 24) & 1;
    let j1 = 1 ^ s ^ ((distance >> 23) & 1);
    let j2 = 1 ^ s ^ ((distance >> 22) & 1);
    let hi = 0xf000 | (s << 10) | ((distance >> 12) & 0x3ff);
    let lo = 0xd000 | (j1 << 13) | (j2 << 11) | ((distance >> 1) & 0x7ff);
    let [a, b] = (hi as u16).to_le_bytes();
    let [c, d] = (lo as u16).to_le_bytes();
    Some([a, b, c, d])
}

#[cfg(test)]
mod tests {
    use super::encode_bl;

    #[test]
    fn branch_immediate_range_is_signed_and_even() {
        assert_eq!(encode_bl(-(1 << 24)).unwrap(), [0x00, 0xf4, 0x00, 0xd0]);
        assert_eq!(encode_bl((1 << 24) - 2).unwrap(), [0xff, 0xf3, 0xff, 0xd7]);
        for n in [-(1 << 24) - 2, -1, 1 << 24] {
            assert!(encode_bl(n).is_none());
        }
    }
}
