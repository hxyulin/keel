//! GNU AArch64 instruction parsing for the shared ELF assembler.
use super::*;
use keel_asm_ir::x86::{self, Modifier};
use object::elf::*;

/// One A64 instruction plus an optional ELF RELA reference.
pub(crate) struct Word {
    pub word: u32,
    pub relocation: Option<(u32, String, i64)>,
}
impl From<u32> for Word {
    fn from(word: u32) -> Self {
        Self {
            word,
            relocation: None,
        }
    }
}

fn reference(kind: u32, text: &str) -> Result<Option<(u32, String, i64)>, String> {
    if is_symbol(text) {
        return Ok(Some((kind, text.into(), 0)));
    }
    let address = x86::address(text)?;
    let expression = address.expression;
    match (expression.add, i64::try_from(expression.constant)) {
        (Some(name), Ok(addend))
            if expression.subtract.is_none() && address.modifier == Modifier::None =>
        {
            Ok(Some((kind, name, addend)))
        }
        _ => Err(format!("expected a symbol and an addend, got `{text}`")),
    }
}

pub(crate) fn instruction(text: &str, features: crate::TargetFeatures) -> Result<Word, String> {
    let arena = Bump::new();
    let (op, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let op = lower(op);
    let args = memory::operands(rest.trim_fast())?;
    let (op, args) = vector::apple_syntax(&op, args, &arena)?;
    if let Some(branch) = control::branch(op, &args, &arena)? {
        if is_integer(branch.target) {
            let delta = integer(branch.target)?;
            return Ok(branch.encode(delta, features)?.into());
        }
        let kind = match branch.width {
            26 if op == "bl" => R_AARCH64_CALL26,
            26 => R_AARCH64_JUMP26,
            14 => R_AARCH64_TSTBR14,
            _ if control::Kind(branch.encoding).literal_load() => R_AARCH64_LD_PREL_LO19,
            _ => R_AARCH64_CONDBR19,
        };
        return Ok(Word {
            relocation: reference(kind, branch.target)?,
            word: branch.encode(0, features)?,
        });
    }
    if op == "adr" || op == "adrp" {
        count(&args, 2, 2)?;
        let target = args[1].strip_prefix('#').unwrap_or(args[1]);
        if is_integer(target) {
            return Ok(relocate::address_word(op, args[0], integer(target)?)?.into());
        }
        let (kind, target) = if op == "adr" {
            (R_AARCH64_ADR_PREL_LO21, target)
        } else if let Some(target) = target.strip_prefix(":gottprel:") {
            (R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21, target)
        } else if let Some(target) = target.strip_prefix(":got:") {
            (R_AARCH64_ADR_GOT_PAGE, target)
        } else {
            (R_AARCH64_ADR_PREL_PG_HI21, target)
        };
        return Ok(Word {
            relocation: reference(kind, target)?,
            word: relocate::address_word(op, args[0], 0)?,
        });
    }
    let modified = args.iter().enumerate().find_map(|(index, operand)| {
        let (prefix, rest) = operand.split_once(':')?;
        let (modifier, target) = rest.split_once(':')?;
        Some((index, prefix, modifier, target))
    });
    let Some((index, prefix, modifier, target)) = modified else {
        return Ok(concrete_instruction(op, &args, features)?.into());
    };
    // Encode the instruction with a zero immediate for the linker to fill.
    let prefix = prefix.strip_suffix('#').unwrap_or(prefix);
    let (target, close) = match target.strip_suffix(']') {
        Some(target) => (target, "]"),
        None => (target, ""),
    };
    let operand = format!("{prefix}#0{close}");
    let mut patched = args.to_vec();
    patched[index] = &operand;
    let word = concrete_instruction(op, &patched, features)?;
    let memory = op.starts_with("ldr") || op.starts_with("str") || op == "prfm";
    let kind = match modifier {
        "lo12" if op == "add" => R_AARCH64_ADD_ABS_LO12_NC,
        "lo12" if memory && word & 0x04800000 == 0x04800000 => R_AARCH64_LDST128_ABS_LO12_NC,
        "lo12" if memory => match word >> 30 {
            0 => R_AARCH64_LDST8_ABS_LO12_NC,
            1 => R_AARCH64_LDST16_ABS_LO12_NC,
            2 => R_AARCH64_LDST32_ABS_LO12_NC,
            _ => R_AARCH64_LDST64_ABS_LO12_NC,
        },
        "lo12" => return Err("unsupported low-12 relocation instruction".into()),
        "got_lo12" | "gottprel_lo12" if word & 0xffc00000 != 0xf9400000 => {
            return Err("GOT load requires ldr X register".into());
        }
        "got_lo12" => R_AARCH64_LD64_GOT_LO12_NC,
        "gottprel_lo12" => R_AARCH64_TLSIE_LD64_GOTTPREL_LO12_NC,
        _ => return Err(format!("unsupported relocation modifier `:{modifier}:`")),
    };
    Ok(Word {
        word,
        relocation: reference(kind, target)?,
    })
}
