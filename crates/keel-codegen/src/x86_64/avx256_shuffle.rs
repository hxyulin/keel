//! Single-instruction AVX2 byte permutations.
use super::*;

/// One instruction that reads `inputs` of the shuffle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Recipe {
    pub opcode: Opcode,
    pub inputs: [usize; 2],
    pub imm: Option<u8>,
}

const UNPACK: [[Opcode; 2]; 4] = [
    [op::VPUNPCKLBW, op::VPUNPCKHBW],
    [op::VPUNPCKLWD, op::VPUNPCKHWD],
    [op::VPUNPCKLDQ, op::VPUNPCKHDQ],
    [op::VPUNPCKLQDQ, op::VPUNPCKHQDQ],
];

/// Finds an instruction that gives result byte `i` the value of byte
/// `bytes[i]` of the concatenated inputs. Each candidate states the byte it
/// selects for every result byte, with an immediate read from `bytes`.
pub(super) fn recipe(bytes: &[u8; 32]) -> Option<Recipe> {
    let bytes = bytes.map(usize::from);
    let only = [0, 1].map(|input| bytes.iter().all(|b| b / 32 == input));
    let (orders, inputs) = match only {
        [true, _] => (1, [0, 0]),
        [_, true] => (1, [1, 1]),
        _ => (2, [0, 1]),
    };
    // Both operands name the one input, so only the offset in it matters.
    let single = inputs[0] == inputs[1];
    for order in 0..orders {
        let inputs = [inputs[order], inputs[1 - order]];
        let byte = |i: usize| {
            if single {
                bytes[i] % 32
            } else {
                bytes[i] ^ (order * 32)
            }
        };
        let matches = |expected: &dyn Fn(usize) -> usize| {
            (0..32).all(|i| byte(i) == expected(i) % if single { 32 } else { 64 })
        };
        let found = |opcode, imm| {
            Some(Recipe {
                opcode,
                inputs,
                imm,
            })
        };
        // Bits `width` wide taken from every `step`th result byte.
        let imm = |count: usize, width: usize, field: &dyn Fn(usize) -> usize| {
            (0..count).fold(0, |imm, n| imm | (field(n) << (n * width)))
        };

        let blend = imm(8, 1, &|n| byte(4 * n) / 32);
        if matches(&|i| i + 32 * ((blend >> (i / 4)) & 1)) {
            return found(op::VPBLENDD, Some(blend as u8));
        }
        for (log, forms) in UNPACK.into_iter().enumerate() {
            let width = 1 << log;
            for (high, opcode) in forms.into_iter().enumerate() {
                if matches(&|i| {
                    let lane = i % 16 / width;
                    lane % 2 * 32 + i / 16 * 16 + (lane / 2 * width + high * 8) + i % width
                }) {
                    return found(opcode, None);
                }
            }
        }
        let dwords = imm(4, 2, &|n| byte(4 * n) / 4 % 4);
        if matches(&|i| {
            let lane = i % 16 / 4;
            lane / 2 * 32 + i / 16 * 16 + ((dwords >> (2 * lane)) & 3) * 4 + i % 4
        }) {
            return found(op::VSHUFPS, Some(dwords as u8));
        }
        let qwords = imm(4, 1, &|n| byte(8 * n) / 8 % 2);
        if matches(&|i| i / 8 % 2 * 32 + i / 16 * 16 + ((qwords >> (i / 8)) & 1) * 8 + i % 8) {
            return found(op::VSHUFPD, Some(qwords as u8));
        }
        // The second operand supplies the low bytes of each half.
        let shift = byte(0) % 16;
        if matches(&|i| {
            let at = i % 16 + shift;
            i / 16 * 16 + at % 16 + if at < 16 { 32 } else { 0 }
        }) {
            return found(op::VPALIGNR, Some(shift as u8));
        }
        let halves = imm(2, 4, &|n| byte(16 * n) / 16);
        if matches(&|i| ((halves >> (i / 16 * 4)) & 3) * 16 + i % 16) {
            return found(op::VPERM2I128, Some(halves as u8));
        }
        let qwords = imm(4, 2, &|n| byte(8 * n) / 8 % 4);
        if single && matches(&|i| ((qwords >> (i / 8 * 2)) & 3) * 8 + i % 8) {
            return found(op::VPERMQ, Some(qwords as u8));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dword_masks_select_the_documented_instruction() {
        for (lanes, opcode, inputs, imm) in [
            ([0, 8, 1, 9, 4, 12, 5, 13], op::VPUNPCKLDQ, [0, 1], None),
            ([10, 2, 11, 3, 14, 6, 15, 7], op::VPUNPCKHDQ, [1, 0], None),
            (
                [0, 9, 2, 11, 4, 13, 6, 15],
                op::VPBLENDD,
                [0, 1],
                Some(0xaa),
            ),
            (
                [1, 0, 11, 8, 5, 4, 15, 12],
                op::VSHUFPS,
                [0, 1],
                Some(0b00_11_00_01),
            ),
            ([1, 2, 3, 8, 5, 6, 7, 12], op::VPALIGNR, [1, 0], Some(4)),
            (
                [4, 5, 6, 7, 8, 9, 10, 11],
                op::VPERM2I128,
                [0, 1],
                Some(0x21),
            ),
            (
                [14, 15, 8, 9, 10, 11, 8, 9],
                op::VPERMQ,
                [1, 1],
                Some(0b00_01_00_11),
            ),
        ] {
            let bytes = std::array::from_fn(|i| lanes[i / 4] * 4 + (i % 4) as u8);
            assert_eq!(
                recipe(&bytes),
                Some(Recipe {
                    opcode,
                    inputs,
                    imm
                }),
                "{lanes:?}"
            );
        }
        let reversed = std::array::from_fn(|i| 31 - i as u8);
        assert_eq!(recipe(&reversed), None);
    }
}
