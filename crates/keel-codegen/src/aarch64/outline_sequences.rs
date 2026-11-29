//! Share repeated, straight-line instructions in framed Darwin functions.
use super::outline_calls::{Edits, Unit};
use super::{Function, Output};
use crate::metadata::Sink as _;
use keel_asm_ir::{Cfi, Directive, FieldId, Instruction, Opcode, SectionKind};
use keel_ir::Block;
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::loops::LoopInfo;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Range;

const MAX_FUNCTION_IR: usize = 12_288;
const MAX_MODULE_STEPS: usize = 120_000;
// In compact units the instruction footprint is already small. Avoid
// fragmenting short straight-line regions with a call and return.
pub(super) const COMPACT_UNIT_STEPS: usize = 2_048;
const MIN_LONG_SEQUENCE: usize = 6;
// Large functions can accumulate hundreds of new calls across otherwise
// profitable groups. Keep their longer outlines and leave short ones inline.
const DENSE_FUNCTION_SITES: usize = 128;
const LENGTHS: [usize; 13] = [2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24];
// Each Darwin helper keeps its own unwind record and linker atom.
const MIN_TEXT_SAVINGS: usize = 4;
const MIN_MODULE_SAVINGS: usize = 32;
const MIN_LOOP_SAVINGS: usize = 24;
const MIN_LOOP_PAIR_SAVINGS: usize = 64;

pub(super) fn eligible(func: &Function) -> bool {
    !func.attrs.preserve_memory_faults
        && (func.attrs.cold
            || func.layout_insts().take(MAX_FUNCTION_IR + 1).count() <= MAX_FUNCTION_IR)
}

pub(super) fn mnemonic(op: &str) -> bool {
    matches!(
        op,
        "mov"
            | "movz"
            | "movn"
            | "movk"
            | "add"
            | "adds"
            | "sub"
            | "subs"
            | "and"
            | "ands"
            | "eor"
            | "orr"
            | "mvn"
            | "ldr"
            | "ldrsw"
            | "str"
            | "strb"
            | "ldrb"
            | "ldp"
            | "stp"
            | "lsl"
            | "lsr"
            | "asr"
            | "cmp"
            | "cmn"
            | "csel"
            | "cset"
            | "ubfx"
            | "ubfiz"
            | "tst"
            | "sxtw"
            | "sxth"
            | "sxtb"
            | "uxtw"
            | "uxth"
            | "uxtb"
            | "mul"
            | "madd"
            | "msub"
            | "fmov"
            | "fcmp"
    )
}

pub(super) fn opcode(op: Opcode) -> bool {
    let Some((mnemonic, form)) = op.name().split_once('_') else {
        return false;
    };
    match mnemonic {
        "LDR" | "LDRSW" | "LDUR" | "STR" | "STUR" | "STRB" | "STURB" | "LDRB" | "LDURB" | "LDP"
        | "STP" => {
            // Reject writeback, literals and other forms which depend on the PC
            // or would change the caller's SP.
            form.ends_with("_ldst_pos")
                || form.ends_with("_ldst_regoff")
                || form.ends_with("_ldst_unscaled")
                || form.ends_with("_ldstpair_off")
        }
        "ADD" | "ADDS" | "SUB" | "SUBS" | "AND" | "ANDS" | "EOR" | "ORR" | "ORN" | "MOVZ"
        | "MOVN" | "MOVK" | "LSLV" | "LSRV" | "ASRV" | "CSEL" | "CSINC" | "UBFM" | "SBFM"
        | "MADD" | "MSUB" => form.starts_with("32") || form.starts_with("64"),
        "FMOV" | "FCMP" => {
            form.starts_with("D_")
                || form.starts_with("S_")
                || form.starts_with("64D_")
                || form.starts_with("D64_")
                || form.starts_with("32S_")
                || form.starts_with("S32_")
        }
        _ => false,
    }
}

pub(super) struct Step {
    pub(super) position: Range<usize>,
    pub(super) word: u32,
    begins_run: bool,
    pub(super) can_enter: bool,
    reads_flags: bool,
    in_loop: bool,
}

impl Step {
    pub(super) fn shift(&mut self, offset: usize) {
        self.position.start += offset;
        self.position.end += offset;
    }
}

#[derive(Default)]
pub(super) struct Recorder {
    steps: Vec<Step>,
    next: usize,
    in_body: bool,
    begins_run: bool,
    scratch_dead: bool,
    flags_live: bool,
    in_loop: bool,
    loop_blocks: FxHashSet<Block>,
}

impl Recorder {
    pub(super) fn new(func: &Function) -> Self {
        let cfg = ControlFlowGraph::compute(func);
        let dom = DominatorTree::compute(func, &cfg);
        let loops = LoopInfo::compute(func, &cfg, &dom);
        Self {
            loop_blocks: dom
                .rpo()
                .iter()
                .copied()
                .filter(|&block| loops.depth(block) != 0)
                .collect(),
            ..Self::default()
        }
    }

    pub(super) fn begin_block(&mut self, block: Block) {
        self.in_loop = self.loop_blocks.contains(&block);
        self.in_body = false;
    }

    pub(super) fn begin_instruction(
        &mut self,
        before_comment: usize,
        after_comment: usize,
        incoming_flags_live: bool,
    ) {
        self.begins_run |= self.next != before_comment || !self.in_body;
        self.in_body = true;
        self.next = after_comment;
        // IP0 and IP1 are reserved scratch on this backend. A lowering can
        // use them within one IR instruction, including allocation edits.
        self.scratch_dead = true;
        self.flags_live = incoming_flags_live;
    }

    pub(super) fn record(&mut self, start: usize, end: usize, instruction: &Instruction) {
        if !self.in_body || !opcode(instruction.opcode) {
            return;
        }
        if start != self.next {
            // Something other than a recorded instruction or an IR comment
            // intervened. Its effects within this lowering are unknown.
            self.begins_run = true;
            self.scratch_dead = false;
        }
        let mut touches_scratch = false;
        for &(field, register) in &instruction.fields {
            if !matches!(
                field,
                FieldId::Rd | FieldId::Rn | FieldId::Rm | FieldId::Ra | FieldId::Rt | FieldId::Rt2
            ) {
                continue;
            }
            if register == 30
                || (register == 29 && matches!(field, FieldId::Rd | FieldId::Rt | FieldId::Rt2))
                || (register == 31
                    && field == FieldId::Rd
                    && (instruction.opcode.name().starts_with("ADD_")
                        || instruction.opcode.name().starts_with("SUB_")))
            {
                // The helper needs LR for RET and the unwinder needs the
                // caller's frame pointer. SP can be read but not changed.
                return;
            }
            touches_scratch |= matches!(register, 16 | 17);
        }
        let Ok(word) = keel_asm::encode_instruction(instruction, Default::default()) else {
            return;
        };
        let name = instruction.opcode.name();
        let reads_flags = name.starts_with("CSEL_") || name.starts_with("CSINC_");
        let writes_flags = ["ADDS_", "SUBS_", "ANDS_", "FCMP_"]
            .iter()
            .any(|prefix| name.starts_with(prefix));
        self.steps.push(Step {
            position: start..end,
            word,
            begins_run: std::mem::take(&mut self.begins_run),
            // An entry veneer may clobber NZCV before the helper runs.
            can_enter: self.scratch_dead && !reads_flags && (!self.flags_live || writes_flags),
            reads_flags,
            in_loop: self.in_loop,
        });
        self.flags_live |= writes_flags;
        self.next = end;
        self.scratch_dead &= !touches_scratch;
    }

    pub(super) fn finish(self) -> Vec<Step> {
        self.steps
    }

    pub(super) fn call_setup(&self, end: usize, max: usize) -> &[Step] {
        if self
            .steps
            .last()
            .is_none_or(|step| step.position.end != end)
        {
            return &[];
        }
        let mut start = self.steps.len();
        for (index, step) in self.steps.iter().enumerate().rev().take(max) {
            // A linker veneer can clobber NZCV when entering the helper.
            if step.reads_flags {
                break;
            }
            if step.can_enter {
                start = index;
            }
            if step.begins_run {
                break;
            }
        }
        &self.steps[start..]
    }
}

#[derive(Clone, Copy)]
struct Site {
    unit: u32,
    start: u32,
}

struct Group {
    len: usize,
    sites: Vec<Site>,
}

impl Group {
    fn savings(&self) -> usize {
        // Count linked instruction bytes. One copy and a return stay in the
        // helper. Unwind metadata is emitted separately.
        ((self.len - 1) * 4 * self.sites.len()).saturating_sub((self.len + 1) * 4)
    }

    fn steps<'a>(&self, units: &'a [Unit], site: Site) -> &'a [Step] {
        let start = site.start as usize;
        &units[site.unit as usize].1.instructions[start..start + self.len]
    }

    fn retain_profitable_sites(&mut self, units: &[Unit]) -> bool {
        let loop_savings = if self.len == 2 {
            MIN_LOOP_PAIR_SAVINGS
        } else {
            MIN_LOOP_SAVINGS
        };
        if self.savings() < loop_savings {
            self.sites.retain(|site| {
                !units[site.unit as usize].1.instructions[site.start as usize].in_loop
            });
        }
        self.savings() >= MIN_TEXT_SAVINGS
    }
}

pub(super) fn select(
    names: &FxHashSet<&str>,
    units: &[Unit],
    edits: &mut [Edits],
    helpers: &mut Output,
    steps: usize,
) {
    if steps > MAX_MODULE_STEPS {
        return;
    }
    let mut groups = collect(units);
    groups.retain(|group| {
        group.savings() >= MIN_TEXT_SAVINGS
            && (steps > COMPACT_UNIT_STEPS || group.len >= MIN_LONG_SEQUENCE)
    });
    groups.sort_unstable_by_key(|group| {
        let first = group.sites[0];
        (Reverse(group.savings()), first.unit, first.start, group.len)
    });
    if groups.is_empty() {
        return;
    }
    let mut used: Vec<BTreeMap<_, _>> = edits
        .iter()
        .map(|edits| {
            edits
                .iter()
                .map(|(span, _)| (span.start, span.end))
                .collect()
        })
        .collect();
    let mut site_counts = vec![0; units.len()];
    groups.retain_mut(|group| {
        let len = group.len;
        let mut previous = None;
        group.sites.retain(|site| {
            let unit = site.unit as usize;
            let steps = &units[unit].1.instructions;
            let start = steps[site.start as usize].position.start;
            let end = steps[site.start as usize + len - 1].position.end;
            if previous
                .is_some_and(|(marked_unit, marked_end)| marked_unit == unit && start < marked_end)
                || used[unit]
                    .range(..end)
                    .next_back()
                    .is_some_and(|(_, &last)| last > start)
            {
                return false;
            }
            previous = Some((unit, end));
            true
        });
        if !group.retain_profitable_sites(units) {
            return false;
        }
        for site in &group.sites {
            let steps = group.steps(units, *site);
            used[site.unit as usize].insert(steps[0].position.start, steps[len - 1].position.end);
            site_counts[site.unit as usize] += 1;
        }
        true
    });
    if site_counts
        .iter()
        .any(|&count| count >= DENSE_FUNCTION_SITES)
    {
        groups.retain_mut(|group| {
            if group.len < MIN_LONG_SEQUENCE {
                group
                    .sites
                    .retain(|site| site_counts[site.unit as usize] < DENSE_FUNCTION_SITES);
            }
            group.retain_profitable_sites(units)
        });
    }
    let total_savings: usize = groups.iter().map(Group::savings).sum();
    if total_savings < MIN_MODULE_SAVINGS {
        return;
    }
    let mut number = 0;
    helpers.section("__TEXT", "__text", SectionKind::Data);
    for group in groups {
        let label = loop {
            let candidate = format!("keel$sequence_{number}");
            number += 1;
            if !names.contains(candidate.as_str()) {
                break format!("_{candidate}");
            }
        };
        helpers.label(label.clone());
        helpers.directive(Directive::Cfi(Cfi::Start));
        helpers.directive(Directive::Cfi(Cfi::DefCfaOffset(0)));
        let first = group.sites[0];
        // A separate atom allows dead stripping and ordinary linker branch
        // islands. Sites can only be entered when both IP registers are dead.
        for step in group.steps(units, first) {
            helpers.copy_outline_instruction(
                &units[first.unit as usize].0,
                step.position.start..step.position.end,
            );
        }
        helpers.native(
            || Instruction::new(Opcode::RET_64R_branch_reg, [(FieldId::Rn, 30)]),
            |out| {
                out.push_str("ret");
                Ok(())
            },
        );
        helpers.directive(Directive::Cfi(Cfi::End));

        for site in group.sites.iter().copied() {
            let steps = group.steps(units, site);
            let start = steps[0].position.start;
            let end = steps[group.len - 1].position.end;
            edits[site.unit as usize].push((start..end, label.clone()));
        }
    }
}

fn collect(units: &[Unit]) -> Vec<Group> {
    let mut prefixes = FxHashMap::default();
    let mut groups = Vec::<Group>::new();
    for (unit, (_, sites)) in units.iter().enumerate() {
        for (start, step) in sites.instructions.iter().enumerate() {
            if !step.can_enter {
                continue;
            }
            let mut prefix = 0u32;
            for (offset, item) in sites.instructions[start..]
                .iter()
                .take(*LENGTHS.last().unwrap())
                .enumerate()
            {
                if offset != 0 && item.begins_run {
                    break;
                }
                let len = offset + 1;
                let id = *prefixes.entry((prefix, item.word)).or_insert_with(|| {
                    groups.push(Group {
                        len,
                        sites: Vec::new(),
                    });
                    groups.len() as u32
                });
                prefix = id;
                if LENGTHS.contains(&len) {
                    groups[id as usize - 1].sites.push(Site {
                        unit: unit as u32,
                        start: start as u32,
                    });
                }
            }
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_calls_require_dead_linker_scratch_registers() {
        let mut recorder = Recorder::default();
        let copy = super::super::output::register_copy;
        recorder.begin_instruction(0, 0, false);
        recorder.record(0, 1, &copy(16, 0));
        recorder.record(1, 2, &copy(0, 16));
        recorder.begin_instruction(2, 3, false); // The only intervening output is a comment.
        recorder.record(3, 4, &copy(1, 0));
        recorder.record(5, 6, &copy(2, 1)); // An opaque machine instruction intervened.
        let steps = recorder.finish();
        assert_eq!(
            steps
                .iter()
                .map(|step| (step.begins_run, step.can_enter))
                .collect::<Vec<_>>(),
            [(true, true), (false, false), (false, true), (true, false)]
        );
    }

    #[test]
    fn new_calls_cannot_enter_with_live_condition_flags() {
        let mut recorder = Recorder::default();
        let copy = super::super::output::register_copy;
        let compare = Instruction::new(
            Opcode::SUBS_64S_addsub_imm,
            [
                (FieldId::Rd, 31),
                (FieldId::Rn, 0),
                (FieldId::imm12, 0),
                (FieldId::sh, 0),
            ],
        );
        recorder.begin_instruction(0, 0, true);
        recorder.record(0, 1, &copy(1, 0));
        recorder.record(1, 2, &compare);
        recorder.record(2, 3, &copy(2, 1));
        recorder.begin_instruction(3, 3, false);
        recorder.record(3, 4, &copy(3, 2));
        let entries: Vec<_> = recorder
            .finish()
            .into_iter()
            .map(|step| step.can_enter)
            .collect();
        assert_eq!(entries, [false, true, false, true]);
    }

    #[test]
    fn call_setup_stops_at_flags_and_keeps_scratch_initialization() {
        let mut recorder = Recorder::default();
        let copy = super::super::output::register_copy;
        let select = Instruction::new(
            Opcode::CSEL_64_condsel,
            [
                (FieldId::Rd, 3),
                (FieldId::Rn, 4),
                (FieldId::Rm, 5),
                (FieldId::cond, 0),
            ],
        );
        recorder.begin_instruction(0, 0, false);
        recorder.record(0, 1, &copy(4, 7));
        recorder.record(1, 2, &select);
        recorder.begin_instruction(2, 2, false);
        recorder.record(2, 3, &copy(16, 3));
        recorder.record(3, 4, &copy(0, 16));
        let setup = recorder.call_setup(4, 24);
        assert_eq!(setup.len(), 2);
        assert!(setup[0].can_enter);
        assert!(!setup[1].can_enter);
        assert!(recorder.call_setup(4, 1).is_empty());
        assert!(recorder.call_setup(5, 24).is_empty());
    }
}
