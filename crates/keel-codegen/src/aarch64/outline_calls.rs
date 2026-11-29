//! Share repeated instruction sequences immediately before direct calls.
use super::{DebugScope, Function, Output, outline_sequences};
use crate::emission::Sink;
use crate::metadata::Sink as _;
use keel_asm_ir::{Cfi, Directive, SectionKind};
use keel_ir::Module;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::ops::Range;

const MAX_SETUP_INSTRUCTIONS: usize = 24;
const INSTRUCTION_BYTES: usize = 4;
// Require a text saving in addition to paying for the helper's outgoing branch.
const MIN_ENTRY_SAVINGS: usize = 8;
// Price the unwind data and linker metadata once per callee's atom.
const MIN_ATOM_SAVINGS: usize = 12;
// Mach-O branch relocations support signed 24-bit addends.
const ATOM_ENTRY_OFFSET_LIMIT: usize = 1 << 23;

pub(super) type CompiledFunction = (Vec<(String, Option<DebugScope>)>, Sites);
pub(super) type Unit = (Output, Sites);
pub(super) type Edits = Vec<(Range<usize>, String)>;

#[derive(Default)]
pub(super) struct Sites {
    calls: Vec<Call>,
    pub(super) instructions: Vec<outline_sequences::Step>,
}

impl Sites {
    pub(super) fn shift(&mut self, offset: usize) {
        if offset == 0 {
            return;
        }
        for call in &mut self.calls {
            call.end += offset;
            for instruction in &mut call.setup {
                instruction.position.start += offset;
                instruction.position.end += offset;
            }
        }
        for step in &mut self.instructions {
            step.shift(offset);
        }
    }
}

pub(super) struct Call {
    target: String,
    setup: Vec<SetupInstruction>,
    end: usize,
}

struct SetupInstruction {
    position: Range<usize>,
    word: u32,
    can_enter: bool,
}

#[derive(Default)]
pub(super) struct Recorder {
    active: bool,
    copies: VecDeque<SetupInstruction>,
    calls: Vec<Call>,
    pub(super) sequences: Option<outline_sequences::Recorder>,
}

impl Recorder {
    pub(super) fn new(func: &Function) -> Self {
        Self {
            sequences: outline_sequences::eligible(func)
                .then(|| outline_sequences::Recorder::new(func)),
            ..Self::default()
        }
    }

    pub(super) fn active(&self) -> bool {
        self.active
    }

    pub(super) fn begin_call(&mut self) {
        self.copies.clear();
        self.active = true;
    }

    pub(super) fn record(&mut self, start: usize, end: usize, dst: u8, src: u8) {
        // The linker may insert a branch island that clobbers x16 and x17.
        // The helper's BL also changed x30 from the value in the caller.
        if [dst, src].iter().any(|&r| matches!(r, 16 | 17 | 29..)) {
            self.copies.clear();
            return;
        }
        if self
            .copies
            .back()
            .is_some_and(|last| last.position.end != start)
        {
            self.copies.clear();
        }
        if self.copies.len() == MAX_SETUP_INSTRUCTIONS {
            self.copies.pop_front();
        }
        let instruction = super::output::register_copy(dst, src);
        let word = keel_asm::encode_instruction(&instruction, Default::default())
            .expect("register copies are encodable");
        self.copies.push_back(SetupInstruction {
            position: start..end,
            word,
            can_enter: true,
        });
    }

    pub(super) fn end_call(&mut self, start: usize, end: usize, target: &str) {
        self.active = false;
        let copy_suffix = self
            .copies
            .back()
            .is_some_and(|last| last.position.end == start);
        let sequence = self.sequences.as_ref().map_or(&[][..], |recorder| {
            recorder.call_setup(start, MAX_SETUP_INSTRUCTIONS)
        });
        let setup = if !sequence.is_empty() && (!copy_suffix || sequence.len() > self.copies.len())
        {
            // Preserve the copy-only entries. The copies neither read nor
            // write the linker scratch registers, even when the setup above
            // them used one to resolve an earlier copy cycle.
            let copy_start = if copy_suffix {
                sequence.len() - self.copies.len()
            } else {
                sequence.len()
            };
            sequence
                .iter()
                .enumerate()
                .map(|(index, step)| SetupInstruction {
                    position: step.position.clone(),
                    word: step.word,
                    can_enter: step.can_enter || index >= copy_start,
                })
                .collect()
        } else if copy_suffix {
            self.copies.drain(..).collect()
        } else {
            Vec::new()
        };
        if !setup.is_empty() {
            self.calls.push(Call {
                target: target.into(),
                setup,
                end,
            });
        }
    }

    pub(super) fn finish(self, offset: usize) -> Sites {
        let mut sites = Sites {
            calls: self.calls,
            instructions: self.sequences.map_or_else(Vec::new, |r| r.finish()),
        };
        sites.shift(offset);
        sites
    }
}

pub(super) fn finish_unit(
    out: &mut Output,
    sink: &mut Sink<'_>,
    outline: bool,
    functions: &mut Vec<Unit>,
    calls: Sites,
) {
    if outline {
        let next = Output::new(out.structured());
        functions.push((std::mem::replace(out, next), calls));
    } else {
        out.flush(sink);
    }
}

struct Site {
    unit: usize,
    call: usize,
    first_instruction: usize,
}

#[derive(Default)]
struct Group {
    length: usize,
    sites: Vec<Site>,
}

impl Group {
    fn savings(&self) -> usize {
        (self.length * self.sites.len().saturating_sub(1) * INSTRUCTION_BYTES)
            .saturating_sub(INSTRUCTION_BYTES)
    }
}

pub(super) fn run(module: &Module, out: &mut Output, sink: &mut Sink<'_>, mut units: Vec<Unit>) {
    let steps = units
        .iter()
        .map(|(_, sites)| sites.instructions.len())
        .sum();
    let mut groups = collect(&units);
    // Compact units need less instruction sharing to fit in the cache.
    // Avoid adding a branch just to share one setup instruction there.
    groups.retain(|group| {
        group.savings() >= MIN_ENTRY_SAVINGS
            && (steps > outline_sequences::COMPACT_UNIT_STEPS || group.length >= 2)
    });
    groups.sort_unstable_by_key(|group| {
        let first = &group.sites[0];
        (
            Reverse(group.savings()),
            first.unit,
            first.call,
            first.first_instruction,
        )
    });

    let names: FxHashSet<_> = module
        .functions
        .iter()
        .map(|function| function.name.as_str())
        .chain(module.decls.iter().map(|decl| decl.name.as_str()))
        .chain(module.data.iter().map(|data| data.name.as_str()))
        .collect();
    let mut claimed = FxHashSet::default();
    let mut atom_indices = FxHashMap::default();
    let mut atoms: Vec<Vec<Group>> = Vec::new();
    for mut group in groups {
        group
            .sites
            .retain(|site| !claimed.contains(&(site.unit, site.call)));
        if group.savings() < MIN_ENTRY_SAVINGS {
            continue;
        }
        let first = &group.sites[0];
        let call = &units[first.unit].1.calls[first.call];
        let atom_index = *atom_indices
            .entry(call.target.as_str())
            .or_insert(atoms.len());
        if atom_index == atoms.len() {
            atoms.push(Vec::new());
        }
        claimed.extend(group.sites.iter().map(|site| (site.unit, site.call)));
        atoms[atom_index].push(group);
    }

    let mut edits = vec![Vec::new(); units.len()];
    let mut helpers = Output::new(out.structured());
    let mut count = 0;
    for groups in atoms {
        if groups.iter().map(Group::savings).sum::<usize>() < MIN_ATOM_SAVINGS {
            continue;
        }
        if count == 0 {
            helpers.section("__TEXT", "__text", SectionKind::Data);
        }
        let atom = loop {
            let name = format!("keel$call_setup_{count}");
            count += 1;
            if !names.contains(name.as_str()) {
                break format!("_{name}");
            }
        };
        // One register-only unwind rule covers every entry and the whole atom
        // references the same callee. Keep the default SP base for compact unwind.
        helpers.label(atom.clone());
        helpers.directive(Directive::Cfi(Cfi::Start));
        helpers.directive(Directive::Cfi(Cfi::DefCfaOffset(0)));
        let mut offset = 0;
        for group in groups {
            if offset >= ATOM_ENTRY_OFFSET_LIMIT {
                break;
            }
            let target = if offset == 0 {
                atom.clone()
            } else if helpers.structured() {
                // The structured assembler rebases the label onto the atom.
                let label = format!("L{atom}_{offset}");
                helpers.label(label.clone());
                label
            } else {
                // Darwin's assembler can resolve a temporary label without a
                // relocation, which would hide the dependency from dead strip.
                format!("{atom}+{offset}")
            };
            let first = &group.sites[0];
            let call = &units[first.unit].1.calls[first.call];
            for instruction in &call.setup[first.first_instruction..] {
                helpers
                    .copy_outline_instruction(&units[first.unit].0, instruction.position.clone());
            }
            helpers.branch(false, format!("_{}", call.target));
            offset += (group.length + 1) * INSTRUCTION_BYTES;

            for site in group.sites {
                let call = &units[site.unit].1.calls[site.call];
                let start = call.setup[site.first_instruction].position.start;
                edits[site.unit].push((start..call.end, target.clone()));
            }
        }
        helpers.directive(Directive::Cfi(Cfi::End));
    }
    outline_sequences::select(&names, &units, &mut edits, &mut helpers, steps);
    for ((unit, _), mut edits) in units.drain(..).zip(edits) {
        edits.sort_unstable_by_key(|(range, _)| range.start);
        out.append(rewrite(unit, edits));
        out.flush(sink);
    }
    out.append(helpers);
}

fn collect(units: &[Unit]) -> Vec<Group> {
    let mut targets = FxHashMap::default();
    let mut suffixes = FxHashMap::default();
    let mut groups = Vec::<Group>::new();
    for (unit, (_, sites)) in units.iter().enumerate() {
        for (call, site) in sites.calls.iter().enumerate() {
            let next_target = targets.len();
            let target = *targets.entry(site.target.as_str()).or_insert(next_target);
            let mut suffix = None;
            for (first_instruction, instruction) in site.setup.iter().enumerate().rev() {
                let id = *suffixes
                    .entry((target, suffix, instruction.word))
                    .or_insert_with(|| {
                        let id = groups.len();
                        groups.push(Group {
                            length: site.setup.len() - first_instruction,
                            sites: vec![],
                        });
                        id
                    });
                suffix = Some(id);
                if instruction.can_enter {
                    groups[id].sites.push(Site {
                        unit,
                        call,
                        first_instruction,
                    });
                }
            }
        }
    }
    groups
}

fn rewrite(unit: Output, edits: Edits) -> Output {
    if edits.is_empty() {
        return unit;
    }
    unit.rewrite(edits, |out, target| {
        if let Output::Text(text) = out {
            // These are generated symbols with an optional numeric addend.
            text.push_str("\tbl\t");
            text.push_str(&target);
            text.push('\n');
        } else {
            out.branch(true, target);
        }
    })
}
