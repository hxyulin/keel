//! ELF section syntax parsing and flag validation.
use keel_asm_ir::x86;

pub(super) struct Declaration<Name = String> {
    pub name: Name,
    pub flags: Option<u64>,
    pub nobits: bool,
    pub entry_size: u64,
    pub group: Option<String>,
    pub section_type: Option<u32>,
    pub unique: Option<u64>,
}

pub(super) fn validate(
    name: &str,
    flags: u64,
    nobits: bool,
    entry_size: u64,
    group: Option<&str>,
) -> Result<(), String> {
    if name.is_empty() || name.contains('\0') {
        return Err("invalid ELF section name".into());
    }
    if flags & !0x8020_0637 != 0 {
        return Err("unsupported ELF section flags".into());
    }
    if flags & 0x20 != 0 && flags & 0x10 == 0 {
        return Err("SHF_STRINGS requires SHF_MERGE (section flag M)".into());
    }
    if (flags & 0x10 != 0) != (entry_size != 0) {
        return Err("SHF_MERGE requires a positive entry size; entry sizes require flag M".into());
    }
    if nobits && flags & 0x30 != 0 {
        return Err("merge/string attributes are unsupported for NOBITS sections".into());
    }
    if (flags & 0x200 != 0) != group.is_some() {
        return Err("section flag G requires a COMDAT signature and comdat selection".into());
    }
    if group.is_some_and(|s| s.is_empty() || s.contains('\0')) {
        return Err("invalid COMDAT signature".into());
    }
    Ok(())
}

/// LLVM's `name` or `name.*` section-name prefix test.
fn has_prefix(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The flags LLVM MC infers from a section name. It ORs them into explicit
/// flags too. Array types use the same prefix test as their allocation flags.
pub(super) fn default_flags(name: &str) -> u64 {
    if has_prefix(name, ".rodata") || name == ".rodata1" {
        2
    } else if has_prefix(name, ".text") || matches!(name, ".init" | ".fini") {
        6
    } else if array_type(name).is_some()
        || has_prefix(name, ".data")
        || name == ".data1"
        || has_prefix(name, ".bss")
    {
        3
    } else if has_prefix(name, ".tdata") || has_prefix(name, ".tbss") {
        0x403
    } else {
        0
    }
}

/// LLVM MC makes `.bss`/`.tbss` sections NOBITS unless a type is given.
pub(super) fn default_nobits(name: &str) -> bool {
    has_prefix(name, ".bss") || has_prefix(name, ".tbss")
}

fn array_type(name: &str) -> Option<u32> {
    [
        (".init_array", 14),
        (".fini_array", 15),
        (".preinit_array", 16),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| has_prefix(name, prefix).then_some(kind))
}

pub(super) fn parse(parts: &[&str]) -> Result<Declaration, String> {
    let name = if parts[0].starts_with('"') {
        x86::symbol(parts[0])?
    } else if !parts[0].is_empty()
        && parts[0]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        parts[0].to_string()
    } else {
        return Err("invalid ELF section name".into());
    };
    let mut flags = None;
    if let Some(s) = parts.get(1) {
        let mut f = 0;
        for b in x86::unquote(s)? {
            f |= match b {
                b'a' => 2,
                b'w' => 1,
                b'x' => 4,
                b'M' => 0x10,
                b'S' => 0x20,
                b'G' => 0x200,
                b'T' => 0x400,
                b'R' => 0x200000,
                _ => return Err(format!("unsupported ELF section flag `{}`", b as char)),
            };
        }
        flags = Some(f | default_flags(&name));
    }
    let mut nobits = default_nobits(&name);
    let mut section_type = array_type(&name);
    if let Some(t) = parts.get(2) {
        match *t {
            "@progbits" | "%progbits" => {
                nobits = false;
                section_type = Some(1);
            }
            "@nobits" | "%nobits" => {
                nobits = true;
                section_type = Some(8);
            }
            "@init_array" | "%init_array" => {
                nobits = false;
                section_type = Some(14);
            }
            "@fini_array" | "%fini_array" => {
                nobits = false;
                section_type = Some(15);
            }
            "@preinit_array" | "%preinit_array" => {
                nobits = false;
                section_type = Some(16);
            }
            "@unwind" | "%unwind" => {
                nobits = false;
                section_type = Some(0x7000_0001);
            }
            "@note" | "%note" => {
                nobits = false;
                section_type = Some(7);
            }
            _ => return Err(format!("unsupported section type `{t}`")),
        }
    }
    let f = flags.unwrap_or(0);
    let mut next = 3;
    let entry_size = if f & 0x10 != 0 {
        let size = parts
            .get(next)
            .ok_or("SHF_MERGE requires a positive entry size")?;
        next += 1;
        u64::try_from(x86::integer(size).map_err(|e| format!("invalid merge entry size: {e}"))?)
            .ok()
            .filter(|&n| n != 0)
            .ok_or("merge entry size must be a positive u64")?
    } else {
        0
    };
    let group = if f & 0x200 != 0 {
        let signature = parts.get(next).ok_or("missing COMDAT group signature")?;
        if signature.is_empty() {
            return Err("missing COMDAT group signature".into());
        }
        let signature =
            x86::symbol(signature).map_err(|e| format!("invalid COMDAT signature: {e}"))?;
        next += 1;
        match parts.get(next) {
            Some(&"comdat") => {}
            Some(other) => {
                return Err(format!(
                    "unsupported section group selection `{other}`; expected comdat"
                ));
            }
            None => return Err("section group requires explicit comdat selection".into()),
        }
        next += 1;
        Some(signature)
    } else {
        None
    };
    let unique = if parts.get(next) == Some(&"unique") {
        next += 1;
        let id = parts.get(next).ok_or("missing unique section id")?;
        next += 1;
        Some(u64::try_from(x86::integer(id)?).map_err(|_| "invalid unique section id")?)
    } else {
        None
    };
    if parts.len() > next {
        return Err(
            "unexpected section arguments (entry sizes require M; COMDAT requires G)".into(),
        );
    }
    // Default attributes are selected by the assembler for bare section switches.
    if flags.is_some() {
        validate(&name, f, nobits, entry_size, group.as_deref())?;
    }
    Ok(Declaration {
        name,
        flags,
        nobits,
        entry_size,
        group,
        section_type,
        unique,
    })
}
