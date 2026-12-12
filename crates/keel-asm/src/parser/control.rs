use super::storage::{encode_named, lower, upper};
use super::{count, reg, unsigned};
use crate::FieldId;
use crate::encode;
use bumpalo::{Bump, collections::Vec as BumpVec};

pub(super) fn condition(text: &str) -> Result<u32, String> {
    keel_asm_ir::aarch64::parse_condition(&lower(text))
        .ok_or_else(|| format!("invalid condition `{text}`"))
}

fn branch_condition(op: &str) -> Result<Option<u32>, String> {
    if let Some(cc) = op.strip_prefix("b.") {
        return condition(cc).map(Some);
    }
    // Only recognized suffixes are aliases. Leave e.g. BLR and BTI alone.
    Ok(op
        .strip_prefix('b')
        .and_then(keel_asm_ir::aarch64::parse_condition))
}

pub(super) struct Branch<'a> {
    pub encoding: keel_asm_ir::Opcode,
    pub field: FieldId,
    pub width: u32,
    pub fields: BumpVec<'a, (FieldId, u32)>,
    pub target: &'a str,
}
impl Branch<'_> {
    pub fn encode(mut self, delta: i64, features: crate::TargetFeatures) -> Result<u32, String> {
        let immediate = branch_immediate(delta, self.width, Kind(self.encoding))?;
        self.fields.push((self.field, immediate));
        crate::encode_instruction(
            &keel_asm_ir::Instruction::new(self.encoding, self.fields),
            features,
        )
    }
}

pub(super) fn branch_immediate(delta: i64, width: u32, kind: Kind) -> Result<u32, String> {
    let bound = 1i64 << (width + 1);
    if delta % 4 != 0 || !(-bound..bound).contains(&delta) {
        return Err(format!(
            "{kind} displacement must be 4-byte aligned and in {}..={} bytes",
            -bound,
            bound - 4
        ));
    }
    Ok((delta / 4) as u32 & ((1 << width) - 1))
}

/// A branch's description in diagnostics, named only when one is reported.
pub(super) struct Kind(pub keel_asm_ir::Opcode);
impl Kind {
    pub fn literal_load(&self) -> bool {
        self.0.name().ends_with("_loadlit")
    }
}
impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.literal_load() {
            "literal load"
        } else {
            "branch"
        })
    }
}

pub(super) fn branch<'a>(
    op: &str,
    args: &[&'a str],
    arena: &'a Bump,
) -> Result<Option<Branch<'a>>, String> {
    let (encoding, field, width, fields, target) = if op == "b" || op == "bl" {
        count(args, 1, 1)?;
        (
            if op == "bl" {
                keel_asm_ir::Opcode::BL_only_branch_imm
            } else {
                keel_asm_ir::Opcode::B_only_branch_imm
            },
            FieldId::imm26,
            26,
            bumpalo::vec![in arena;],
            args[0],
        )
    } else if let Some(cc) = branch_condition(op)? {
        count(args, 1, 1)?;
        (
            keel_asm_ir::Opcode::B_only_condbranch,
            FieldId::imm19,
            19,
            bumpalo::vec![in arena; (FieldId::cond, cc)],
            args[0],
        )
    } else if op == "cbz" || op == "cbnz" {
        count(args, 2, 2)?;
        let r = reg(args[0], false, true)?;
        (
            match (op, r.bits) {
                ("cbz", 64) => keel_asm_ir::Opcode::CBZ_64_compbranch,
                ("cbz", _) => keel_asm_ir::Opcode::CBZ_32_compbranch,
                (_, 64) => keel_asm_ir::Opcode::CBNZ_64_compbranch,
                _ => keel_asm_ir::Opcode::CBNZ_32_compbranch,
            },
            FieldId::imm19,
            19,
            bumpalo::vec![in arena; (FieldId::Rt, r.number)],
            args[1],
        )
    } else if op == "tbz" || op == "tbnz" {
        count(args, 3, 3)?;
        let r = reg(args[0], false, true)?;
        let bit = unsigned(args[1], i64::from(r.bits - 1))?;
        (
            if op == "tbz" {
                keel_asm_ir::Opcode::TBZ_only_testbranch
            } else {
                keel_asm_ir::Opcode::TBNZ_only_testbranch
            },
            FieldId::imm14,
            14,
            bumpalo::vec![in arena; (FieldId::Rt, r.number), (FieldId::b5, bit >> 5), (FieldId::b40, bit & 31)],
            args[2],
        )
    } else {
        return super::memory::literal(op, args, arena);
    };
    Ok(Some(Branch {
        encoding,
        field,
        width,
        fields,
        target,
    }))
}

pub(super) fn instruction(op: &str, args: &[&str]) -> Result<u32, String> {
    count(args, 1, 1)?;
    if op == "brk" || op == "svc" {
        return encode(
            if op == "brk" {
                "BRK_EX_exception"
            } else {
                "SVC_EX_exception"
            },
            &[(FieldId::imm16, unsigned(args[0], 65535)?)],
        );
    }
    let r = reg(args[0], false, true)?;
    if r.bits != 64 {
        return Err("indirect branches require an X register".into());
    }
    encode_named(
        format_args!("{}_64_branch_reg", upper(op)),
        &[(FieldId::Rn, r.number)],
    )
}
