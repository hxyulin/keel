//! AArch64 encoding fields and opcode selection shared by structured codegen
//! and textual assembly.

pub use super::{FieldId, Instruction, Opcode, PageKind, SymbolicInstruction};

pub const CONDITION_NAMES: [&str; 16] = [
    "eq", "ne", "hs", "lo", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le", "al", "nv",
];

/// Parse a condition suffix in lowercase, including the CS and CC aliases.
#[inline]
pub fn parse_condition(s: &str) -> Option<u32> {
    let name = match s {
        "cs" => "hs",
        "cc" => "lo",
        _ => s,
    };
    CONDITION_NAMES
        .iter()
        .position(|&cc| cc == name)
        .map(|code| code as u32)
}

/// Register extension field for a lowercase UXT or SXT modifier.
pub fn extension_option(s: &str) -> Option<u32> {
    match s {
        "uxtb" => Some(0),
        "uxth" => Some(1),
        "uxtw" => Some(2),
        "uxtx" => Some(3),
        "sxtb" => Some(4),
        "sxth" => Some(5),
        "sxtw" => Some(6),
        "sxtx" => Some(7),
        _ => None,
    }
}

/// Checked logical-immediate plan. `value` is normalized to the execution
/// width; only 32 and 64 are accepted. Work is bounded by six element sizes,
/// with no search over rotations or encoded masks. Zero/all-ones return None.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogicalImmediate {
    pub value: u64,
    pub n: u32,
    pub immr: u32,
    pub imms: u32,
}

#[inline]
pub fn logical_immediate(value: u64, bits: u32) -> Option<LogicalImmediate> {
    if !matches!(bits, 32 | 64) {
        return None;
    }
    let width_mask = u64::MAX >> (64 - bits);
    let value = value & width_mask;
    for size in [2, 4, 8, 16, 32, 64] {
        if size > bits {
            break;
        }
        let mask = u64::MAX >> (64 - size);
        let element = value & mask;
        let ones = element.count_ones();
        if ones == 0 || ones == size || element * (width_mask / mask) != value {
            continue;
        }
        // A run either starts above bit zero or wraps through it. In the
        // latter case the high run length is its right rotation from bit zero.
        let rotation = if element & 1 == 0 {
            size - element.trailing_zeros()
        } else {
            (element << (64 - size)).leading_ones()
        };
        let run = (1u64 << ones) - 1;
        let rotated = if rotation == 0 {
            run
        } else {
            ((run >> rotation) | (run << (size - rotation))) & mask
        };
        if rotated == element {
            return Some(LogicalImmediate {
                value,
                n: u32::from(size == 64),
                immr: rotation,
                imms: ((-(2 * size as i32)) as u32 | (ones - 1)) & 63,
            });
        }
    }
    None
}

/// Resolve an encoding name while building a compile-time opcode table.
///
/// # Panics
/// Panics if the assembled name exceeds 32 bytes or is absent from the inventory.
pub const fn encoding(parts: &[&str]) -> Opcode {
    let mut name = [0; 32];
    let mut len = 0;
    let mut part = 0;
    while part < parts.len() {
        let bytes = parts[part].as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            name[len] = bytes[index];
            len += 1;
            index += 1;
        }
        part += 1;
    }

    let mut start = 0;
    let mut end = Opcode::ALL.len();
    while start < end {
        let mid = (start + end) / 2;
        let code = Opcode::ALL[mid];
        let known = code.name().as_bytes();
        let mut i = 0;
        while i < len && i < known.len() && name[i] == known[i] {
            i += 1;
        }
        if i == len && i == known.len() {
            return code;
        }
        if i == len || (i < known.len() && name[i] < known[i]) {
            end = mid;
        } else {
            start = mid + 1;
        }
    }
    panic!("unknown AArch64 encoding")
}

const fn atomic_widths(root: &str, order: &str, tags: [&str; 2], form: &str) -> [Opcode; 4] {
    let [narrow, wide] = tags;
    [
        encoding(&[root, order, "B_", narrow, "_", form]),
        encoding(&[root, order, "H_", narrow, "_", form]),
        encoding(&[root, order, "_", narrow, "_", form]),
        encoding(&[root, order, "_", wide, "_", form]),
    ]
}

const fn atomic_orders(root: &str, tags: [&str; 2], form: &str) -> [[Opcode; 4]; 4] {
    [
        atomic_widths(root, "", tags, form),
        atomic_widths(root, "A", tags, form),
        atomic_widths(root, "L", tags, form),
        atomic_widths(root, "AL", tags, form),
    ]
}

struct LseOpcodes {
    root: &'static str,
    store_alias: Option<&'static str>,
    opcodes: [[Opcode; 4]; 4],
}

const fn lse(root: &'static str, store: &'static str, name: &str) -> LseOpcodes {
    LseOpcodes {
        root,
        store_alias: Some(store),
        opcodes: atomic_orders(name, ["32", "64"], "memop"),
    }
}

static LSE_OPCODES: [LseOpcodes; 10] = [
    lse("ldadd", "stadd", "LDADD"),
    lse("ldclr", "stclr", "LDCLR"),
    lse("ldset", "stset", "LDSET"),
    lse("ldeor", "steor", "LDEOR"),
    lse("ldsmin", "stsmin", "LDSMIN"),
    lse("ldsmax", "stsmax", "LDSMAX"),
    lse("ldumin", "stumin", "LDUMIN"),
    lse("ldumax", "stumax", "LDUMAX"),
    LseOpcodes {
        root: "swp",
        store_alias: None,
        opcodes: atomic_orders("SWP", ["32", "64"], "memop"),
    },
    LseOpcodes {
        root: "cas",
        store_alias: None,
        opcodes: atomic_orders("CAS", ["C32", "C64"], "comswap"),
    },
];

/// Split a lowercase scalar LSE mnemonic into its root and suffix, reporting
/// whether it is a store-only alias. The caller validates the suffix.
pub fn parse_lse_mnemonic(op: &str) -> Option<(&'static str, &str, bool)> {
    for row in &LSE_OPCODES {
        if let Some(suffix) = op.strip_prefix(row.root) {
            return Some((row.root, suffix, false));
        }
        if let Some(alias) = row.store_alias
            && let Some(suffix) = op.strip_prefix(alias)
        {
            return Some((row.root, suffix, true));
        }
    }
    None
}

/// Lookup an LSE read/modify/write or acquire/release transfer by its encoding suffixes.
pub fn atomic_opcode(root: &str, order: &str, width: &str, bits: u32) -> Option<Opcode> {
    let order = match order {
        "" => 0,
        "a" => 1,
        "l" => 2,
        "al" => 3,
        _ => return None,
    };
    if root == "casp" {
        let column = match (width, bits) {
            ("", 32) => 0,
            ("", 64) => 1,
            _ => return None,
        };
        return Some(
            const {
                [
                    [Opcode::CASP_CP32_comswappr, Opcode::CASP_CP64_comswappr],
                    [Opcode::CASPA_CP32_comswappr, Opcode::CASPA_CP64_comswappr],
                    [Opcode::CASPL_CP32_comswappr, Opcode::CASPL_CP64_comswappr],
                    [Opcode::CASPAL_CP32_comswappr, Opcode::CASPAL_CP64_comswappr],
                ]
            }[order][column],
        );
    }
    let width = match (width, bits) {
        ("b", 32) => 0,
        ("h", 32) => 1,
        ("", 32) => 2,
        ("", 64) => 3,
        _ => return None,
    };
    match root {
        "ldar" if order == 0 => {
            Some(const { atomic_widths("LDAR", "", ["LR32", "LR64"], "ldstord") }[width])
        }
        "stlr" if order == 0 => {
            Some(const { atomic_widths("STLR", "", ["SL32", "SL64"], "ldstord") }[width])
        }
        _ => LSE_OPCODES
            .iter()
            .find(|row| row.root == root)
            .map(|row| row.opcodes[order][width]),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressMode {
    Offset,
    Pre,
    Post,
}

/// The immediate field for a nonnegative, aligned byte offset.
#[inline]
fn scaled_offset(offset: i128, bytes: u32) -> Option<u32> {
    let scale = i128::from(bytes);
    if bytes == 0 || offset < 0 || offset % scale != 0 {
        return None;
    }
    let field = offset / scale;
    (field <= 4095).then_some(field as u32)
}

/// Pack a signed byte offset divided by its scale into a two's-complement field.
#[inline]
pub fn signed_scaled_offset(offset: i128, bytes: u32, bits: u32) -> Option<u32> {
    let scale = i128::from(bytes);
    if bytes == 0 || !(1..=32).contains(&bits) || offset % scale != 0 {
        return None;
    }
    let bound = 1i128 << (bits - 1);
    let field = offset / scale;
    (-bound..bound)
        .contains(&field)
        .then_some((field as u32) & (u32::MAX >> (32 - bits)))
}

const fn pair(mnemonic: &str, tag: &str) -> [Opcode; 3] {
    [
        encoding(&[mnemonic, "_", tag, "_ldstpair_off"]),
        encoding(&[mnemonic, "_", tag, "_ldstpair_pre"]),
        encoding(&[mnemonic, "_", tag, "_ldstpair_post"]),
    ]
}

const fn pairs(mnemonic: &str) -> [[Opcode; 3]; 5] {
    [
        pair(mnemonic, "32"),
        pair(mnemonic, "64"),
        pair(mnemonic, "S"),
        pair(mnemonic, "D"),
        pair(mnemonic, "Q"),
    ]
}

/// Select the encoding of a register pair in the requested addressing mode.
pub fn pair_opcode(op: &str, tag: &str, mode: AddressMode) -> Option<Opcode> {
    let index = match tag {
        "32" => 0,
        "64" => 1,
        "S" => 2,
        "D" => 3,
        "Q" => 4,
        _ => return None,
    };
    const LOAD: [[Opcode; 3]; 5] = pairs("LDP");
    const STORE: [[Opcode; 3]; 5] = pairs("STP");
    let forms = match op {
        "ldp" => LOAD[index],
        "stp" => STORE[index],
        "ldpsw" if index == 1 => const { pair("LDPSW", "64") },
        _ => return None,
    };
    Some(forms[mode as usize])
}

#[derive(Clone, Copy, Debug)]
pub struct MemoryOpcodes {
    pub indexed: Opcode,
    /// The byte register-offset form with option=3 fixed in the opcode.
    pub byte_lsl: Option<Opcode>,
    scaled: Opcode,
    unscaled: Opcode,
    pre: Opcode,
    post: Opcode,
}

impl MemoryOpcodes {
    /// Choose and pack the offset. Explicit unscaled mnemonics disable the
    /// unsigned scaled form even when the offset fits it.
    pub fn immediate(
        self,
        mode: AddressMode,
        offset: i128,
        bytes: u32,
        allow_scaled: bool,
    ) -> Option<(Opcode, (FieldId, u32))> {
        if mode == AddressMode::Offset
            && allow_scaled
            && let Some(field) = scaled_offset(offset, bytes)
        {
            return Some((self.scaled, (FieldId::imm12, field)));
        }
        let opcode = match mode {
            AddressMode::Offset => self.unscaled,
            AddressMode::Pre => self.pre,
            AddressMode::Post => self.post,
        };
        Some((opcode, (FieldId::imm9, signed_scaled_offset(offset, 1, 9)?)))
    }
}

const fn load_store(mnemonic: &str, unscaled: &str, tag: &str, index_tag: &str) -> MemoryOpcodes {
    MemoryOpcodes {
        indexed: encoding(&[mnemonic, "_", index_tag, "_ldst_regoff"]),
        byte_lsl: None,
        scaled: encoding(&[mnemonic, "_", tag, "_ldst_pos"]),
        unscaled: encoding(&[unscaled, "_", tag, "_ldst_unscaled"]),
        pre: encoding(&[mnemonic, "_", tag, "_ldst_immpre"]),
        post: encoding(&[mnemonic, "_", tag, "_ldst_immpost"]),
    }
}

const fn byte_memory(mnemonic: &str, unscaled: &str, tag: &str, index: &str) -> MemoryOpcodes {
    MemoryOpcodes {
        byte_lsl: Some(encoding(&[mnemonic, "_", index, "L_ldst_regoff"])),
        ..load_store(mnemonic, unscaled, tag, index)
    }
}

const fn ordinary_memory(mnemonic: &str, unscaled: &str) -> [MemoryOpcodes; 7] {
    [
        load_store(mnemonic, unscaled, "32", "32"),
        load_store(mnemonic, unscaled, "64", "64"),
        byte_memory(mnemonic, unscaled, "B", "B"),
        load_store(mnemonic, unscaled, "H", "H"),
        load_store(mnemonic, unscaled, "S", "S"),
        load_store(mnemonic, unscaled, "D", "D"),
        load_store(mnemonic, unscaled, "Q", "Q"),
    ]
}

/// Select the encodings for a plain load/store mnemonic and a transfer register tag.
pub fn memory_opcodes(op: &str, tag: &str) -> Option<MemoryOpcodes> {
    Some(match (op, tag) {
        ("ldr" | "str", _) => {
            let index = match tag {
                "32" => 0,
                "64" => 1,
                "B" => 2,
                "H" => 3,
                "S" => 4,
                "D" => 5,
                "Q" => 6,
                _ => return None,
            };
            const LDR: [MemoryOpcodes; 7] = ordinary_memory("LDR", "LDUR");
            const STR: [MemoryOpcodes; 7] = ordinary_memory("STR", "STUR");
            if op == "ldr" { LDR[index] } else { STR[index] }
        }
        ("ldrb", "32") => const { byte_memory("LDRB", "LDURB", "32", "32B") },
        ("strb", "32") => const { byte_memory("STRB", "STURB", "32", "32B") },
        ("ldrh", "32") => const { load_store("LDRH", "LDURH", "32", "32") },
        ("strh", "32") => const { load_store("STRH", "STURH", "32", "32") },
        ("ldrsw", "64") => const { load_store("LDRSW", "LDURSW", "64", "64") },
        ("ldrsb", "32") => const { byte_memory("LDRSB", "LDURSB", "32", "32B") },
        ("ldrsb", "64") => const { byte_memory("LDRSB", "LDURSB", "64", "64B") },
        ("ldrsh", "32") => const { load_store("LDRSH", "LDURSH", "32", "32") },
        ("ldrsh", "64") => const { load_store("LDRSH", "LDURSH", "64", "64") },
        _ => return None,
    })
}
