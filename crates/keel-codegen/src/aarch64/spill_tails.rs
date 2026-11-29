//! Share identical frame transfers that end in a branch to the same block.
use super::Output;
use keel_ir::Block;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::ops::Range;

const MAX_TRANSFERS: usize = 24;
const MIN_SHARED_INSTRUCTIONS: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Transfer {
    store: bool,
    register: u8,
    slot: u32,
}

struct Group {
    transfers: usize,
    sites: Vec<Range<usize>>,
}

impl Group {
    fn savings(&self) -> usize {
        // The new branch replaces the old branch and all transfers at a site.
        self.transfers * self.sites.len().saturating_sub(1)
    }
}

#[derive(Default)]
pub(super) struct Recorder {
    pending: VecDeque<(Range<usize>, Transfer)>,
    suffixes: FxHashMap<(Block, Option<usize>, Transfer), usize>,
    groups: Vec<Group>,
}

impl Recorder {
    pub(super) fn transfer(&mut self, range: Range<usize>, store: bool, register: u8, slot: u32) {
        // A gap includes any intervening instruction, label or unwind row.
        if self
            .pending
            .back()
            .is_some_and(|(last, _)| last.end != range.start)
        {
            self.pending.clear();
        }
        if self.pending.len() == MAX_TRANSFERS {
            self.pending.pop_front();
        }
        self.pending.push_back((
            range,
            Transfer {
                store,
                register,
                slot,
            },
        ));
    }

    pub(super) fn branch(&mut self, target: Block, range: Range<usize>) {
        if self
            .pending
            .back()
            .is_some_and(|(last, _)| last.end == range.start)
        {
            let mut suffix = None;
            for (index, (transfer, key)) in self.pending.iter().rev().enumerate() {
                let id = *self
                    .suffixes
                    .entry((target, suffix, *key))
                    .or_insert_with(|| {
                        let id = self.groups.len();
                        self.groups.push(Group {
                            transfers: index + 1,
                            sites: Vec::new(),
                        });
                        id
                    });
                suffix = Some(id);
                self.groups[id].sites.push(transfer.start..range.end);
            }
        }
        self.pending.clear();
    }

    pub(super) fn rewrite(self, unit: Output, function: &str) -> Output {
        enum Edit {
            Label(String),
            Branch(String),
        }
        let mut groups = self.groups;
        groups.retain(|group| group.savings() >= MIN_SHARED_INSTRUCTIONS);
        groups.sort_unstable_by_key(|group| {
            (
                Reverse(group.savings()),
                group.sites[0].start,
                group.sites[0].end,
            )
        });
        let mut edits = Vec::new();
        let mut claimed = FxHashSet::default();
        let mut count = 0;
        for mut group in groups {
            // Suffixes ending at different branches cannot overlap.
            group.sites.retain(|site| !claimed.contains(&site.end));
            if group.savings() < MIN_SHARED_INSTRUCTIONS {
                continue;
            }
            let label = format!("L{function}_spill_tail_{count}");
            count += 1;
            let (first, rest) = group.sites.split_first().expect("profitable group");
            claimed.insert(first.end);
            edits.push((first.start..first.start, Edit::Label(label.clone())));
            for site in rest {
                claimed.insert(site.end);
                edits.push((site.clone(), Edit::Branch(label.clone())));
            }
        }
        if edits.is_empty() {
            return unit;
        }
        edits.sort_unstable_by_key(|(range, _)| range.start);
        unit.rewrite(edits, |out, edit| match edit {
            Edit::Label(label) => out.label(label),
            Edit::Branch(label) => out.branch(false, label),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::{FieldId, Instruction, Opcode};
    use keel_ir::EntityRef;
    use std::fmt::Write;

    fn emit(structured: bool) -> Output {
        let mut out = Output::new(structured);
        let mut recorder = Recorder::default();
        for (site, target) in [0, 0, 1, 0].into_iter().enumerate() {
            out.label(format!("Lsite{site}"));
            for slot in 0..6u32 {
                if site == 3 && slot == 3 {
                    out.label("Linterior".to_owned());
                }
                let start = out.position();
                out.native(
                    || {
                        Instruction::new(
                            Opcode::STR_64_ldst_pos,
                            [(FieldId::Rt, 17), (FieldId::Rn, 19), (FieldId::imm12, slot)],
                        )
                    },
                    |out| write!(out, "str\tx17, [x19, #{}]", slot * 8),
                );
                recorder.transfer(start..out.position(), true, 17, slot);
            }
            let start = out.position();
            out.branch(false, format!("Ltarget{target}"));
            recorder.branch(Block::new(target), start..out.position());
        }
        // This terminal instruction also gives each target a distinct address.
        for target in 0..2 {
            out.label(format!("Ltarget{target}"));
            out.native(
                || Instruction::new(Opcode::RET_64R_branch_reg, [(FieldId::Rn, 30)]),
                |out| out.write_str("ret"),
            );
        }
        recorder.rewrite(out, "fixture")
    }

    #[test]
    fn shares_complete_tails_to_the_same_target_in_each_output() {
        let Output::Text(text) = emit(false) else {
            unreachable!()
        };
        let Output::Structured(program) = emit(true) else {
            unreachable!()
        };
        let target = crate::Target::Aarch64AppleDarwin;
        assert!(text.contains("Lsite1:\n\tb\tLfixture_spill_tail_0\nLsite2:"));
        assert!(text.contains("\tb\tLtarget1"));
        assert!(text.contains("Linterior:\n\tstr"));
        assert_eq!(text.matches("\tstr\t").count(), 18);
        assert_eq!(
            keel_asm::assemble_source_for(target, &text).unwrap(),
            keel_asm::assemble_program_for(target, &program).unwrap(),
        );
    }
}
