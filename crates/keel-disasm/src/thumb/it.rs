use super::{Condition, Encoding, Instruction, Operation};

/// The remaining condition sequence for an IT block.
/// Start with a fresh state at each new code region. Branches are not followed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ItState(u8);

impl Iterator for ItState {
    type Item = Condition;

    /// Consume one slot, regardless of the width of its instruction.
    fn next(&mut self) -> Option<Self::Item> {
        if self.0 == 0 {
            return None;
        }
        let condition = match self.0 >> 4 {
            14 => Condition::Al,
            bits => Condition::decode(u16::from(bits))?,
        };
        // Arm DDI 0403E.e §A7.3.3. The lowest set bit terminates the mask.
        self.0 = if self.0 & 7 == 0 {
            0
        } else {
            (self.0 & 0xe0) | ((self.0 << 1) & 0x1f)
        };
        Some(condition)
    }
}

impl ItState {
    /// The ITSTATE byte, split between xPSR bits 26:25 and 15:10 on exception entry.
    pub fn bits(self) -> u8 {
        self.0
    }

    /// Restore an ITSTATE byte, including the inactive state.
    pub fn from_bits(bits: u8) -> Option<Self> {
        if bits == 0 {
            Some(Self::default())
        } else {
            Self::decode(bits)
        }
    }

    pub(super) fn decode(bits: u8) -> Option<Self> {
        // Arm DDI 0403E.e §A7.7.38. AL permits only Then slots.
        let mask = bits & 15;
        match bits >> 4 {
            0..=13 if mask != 0 => Some(Self(bits)),
            14 if mask.is_power_of_two() => Some(Self(bits)),
            _ => None,
        }
    }

    pub(super) fn mnemonic(mut self) -> String {
        let mut name = String::from("it");
        if let Some(first) = self.next() {
            for slot in self {
                name.push(if slot == first { 't' } else { 'e' });
            }
            name.push(' ');
            name.push_str(first.suffix());
        }
        name
    }

    /// Format the next instruction and advance by one slot, including for unknown opcodes.
    pub fn assembly(&mut self, instruction: &Instruction) -> String {
        let mut text = instruction.assembly();
        let narrow = match instruction.encoding {
            Encoding::Narrow(bytes) => Some(u16::from_le_bytes(bytes)),
            Encoding::Wide(_) => None,
        };
        let Some(condition) = self.next() else {
            if let Some(0xbf00..=0xbfff) = narrow
                && let Some(Operation::It(state)) = instruction.operation()
            {
                *self = state;
            }
            return text;
        };
        let suffix = if condition == Condition::Al {
            ""
        } else {
            condition.suffix()
        };
        if text.starts_with('.') || matches!(narrow, Some(0xbe00..=0xbeff)) {
            return text;
        }
        // Insert before width or type suffixes. Narrow arithmetic that sets flags
        // outside an IT block generally leaves them unchanged inside the block.
        let end = text.find([' ', '.']).unwrap_or(text.len());
        let start = if matches!(narrow, Some(0..=0x43ff)) && text[..end].ends_with('s') {
            end - 1
        } else {
            end
        };
        text.replace_range(start..end, suffix);
        text
    }
}

#[cfg(test)]
mod tests {
    use super::ItState;
    use crate::thumb::decode;

    #[test]
    fn an_unsupported_wide_instruction_consumes_one_it_slot() {
        let mut state = ItState::default();
        let mut address = 0;
        for (bytes, expected) in [
            (&[0x0a, 0xbf][..], "itet eq"),
            (&[0xff, 0xff, 0xff, 0xff], ".inst.w 0xffffffff"),
            (&[0x01, 0x21], "movne r1, #1"),
            (&[0x02, 0x21], "moveq r1, #2"),
            (&[0x03, 0x21], "movs r1, #3"),
        ] {
            let instruction = decode(bytes, address).unwrap();
            assert_eq!(state.assembly(&instruction), expected);
            address += instruction.len() as u64;
        }
    }
}
