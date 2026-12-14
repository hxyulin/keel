//! Branch islands for arm64 `b` and `bl`.
//!
//! A `b` or `bl` reaches 128 MiB either way. In a larger image, a branch
//! that cannot reach its destination goes to an island instead: three
//! instructions that load the destination into x16 and jump to it, which
//! reaches 4 GiB either way. The procedure call standard lets a linker use
//! x16 between a branch and its destination; import stubs use it the same
//! way.
//!
//! Islands stand in groups between the contributions of code sections, as
//! ld64 puts its island regions between atoms. A group may follow the first
//! contribution, and each later one that ends a quarter of the reach or
//! more past the previous group. A first contribution that long has a
//! group before it too. A branch uses the group nearest to it, and the
//! branches that share a group share one island per destination. ld64
//! instead spaces its regions almost a full reach apart and chains `b`
//! instructions through them.
//!
//! Adding islands moves the code after them, which can put more branches
//! out of reach. Each round therefore also makes room for the branches
//! that its own growth will put out of reach, and planning repeats until a
//! round asks for no more room than the groups already have. A group never
//! shrinks and holds at most one island per branch, so this ends.
use super::*;
use crate::aarch64_fields;
use read::{Fixup, Operation, Reader, Reloc};

/// How far a `b` or `bl` reaches either way.
pub(super) const REACH: u64 = 1 << 27;
/// Two groups are at least the reach divided by this apart. A branch is
/// then at most that far, plus one contribution, from a group.
const STEP: u64 = 4;
/// `adrp x16`, `add x16, x16`, `br x16`.
const ISLAND: usize = 12;
/// Planning watches the branches within the reach divided by this of the
/// end of their reach: 1 MiB, the room of 87,381 islands.
const WATCH: u64 = 128;
/// Passes over the watched branches in one forecast. More growth than
/// these follow is left to the next round.
const SWEEPS: usize = 8;

#[derive(Default)]
pub(super) struct Islands {
    /// In address order.
    groups: Vec<Group>,
    /// Each island's index in its group, by group and destination.
    islands: crate::fx::Map<(usize, u64), usize>,
}

struct Group {
    output: usize,
    /// The contribution that the group follows, as (object, section), or
    /// `None` for a group before every contribution.
    after: Option<(usize, usize)>,
    /// Where that contribution ends in the output section.
    end: usize,
    /// How far the group has moved what follows it.
    room: usize,
    /// Islands in the group.
    count: usize,
    address: u64,
}

impl Group {
    /// Where the first island starts in the output section.
    fn offset(&self) -> usize {
        align(self.end, 4)
    }
}

impl Islands {
    fn nearest(&self, location: u64) -> Option<usize> {
        let after = self.groups.partition_point(|g| g.address <= location);
        [after.checked_sub(1), Some(after)]
            .into_iter()
            .flatten()
            .filter(|&g| g < self.groups.len())
            .min_by_key(|&g| self.groups[g].address.abs_diff(location))
    }

    /// The address of the island that takes a branch at `location` to
    /// `destination`.
    pub(super) fn island(&self, location: u64, destination: u64) -> Option<u64> {
        let group = self.nearest(location)?;
        let index = *self.islands.get(&(group, destination))?;
        Some(self.groups[group].address + (index * ISLAND) as u64)
    }

    /// How many islands each group should have room for: its own, and those
    /// of the `watched` branches, as (location, destination), that reach now
    /// but will not once the groups have grown. `room` gives the bytes that
    /// a group needs for a number of islands, and `reaches` whether a branch
    /// reaches a distance.
    ///
    /// This only saves rounds. A forecast that is too low costs another
    /// round, and one that is too high leaves padding after a group.
    fn forecast(
        &self,
        watched: &[(u64, u64)],
        room: impl Fn(&Group, usize) -> usize,
        reaches: impl Fn(i128) -> bool,
    ) -> Vec<usize> {
        let mut counts: Vec<usize> = self.groups.iter().map(|g| g.count).collect();
        let growth = |g: &Group, count: usize| room(g, count).saturating_sub(g.room) as u64;
        let mut grown: Vec<u64> = self
            .groups
            .iter()
            .map(|g| if g.count == 0 { 0 } else { growth(g, g.count) })
            .collect();
        // Whatever stands after a group moves by what the group grows.
        let moved = |address: u64, grown: &[u64]| {
            let after = self.groups.partition_point(|g| g.address <= address);
            address + grown[..after].iter().sum::<u64>()
        };
        let distance = |&(location, destination): &(u64, u64), grown: &[u64]| {
            i128::from(moved(destination, grown)) - i128::from(moved(location, grown))
        };
        // The branches nearest the end of their reach leave it first.
        let none = vec![0; grown.len()];
        let mut near: Vec<&(u64, u64)> = watched
            .iter()
            .filter(|branch| reaches(distance(branch, &none)))
            .collect();
        near.sort_unstable_by_key(|&&(location, destination)| {
            std::cmp::Reverse(location.abs_diff(destination))
        });
        let mut planned = crate::fx::Set::default();
        for _ in 0..SWEEPS {
            let before = near.len();
            near.retain(|&branch| {
                if reaches(distance(branch, &grown)) {
                    return true;
                }
                if let Some(g) = self.nearest(branch.0)
                    && !self.islands.contains_key(&(g, branch.1))
                    && planned.insert((g, branch.1))
                {
                    counts[g] += 1;
                    grown[g] = growth(&self.groups[g], counts[g]);
                }
                false
            });
            if near.len() == before {
                break;
            }
        }
        counts
    }

    /// The addresses at which runs of islands start.
    pub(super) fn starts(&self) -> impl Iterator<Item = u64> + '_ {
        self.groups
            .iter()
            .filter(|g| g.count != 0)
            .map(|g| g.address)
    }

    /// Takes the group addresses from a finished layout.
    pub(super) fn settle(&mut self, outputs: &[OutputSection]) {
        for g in &mut self.groups {
            g.address = outputs[g.output].address + g.offset() as u64;
        }
    }
}

impl<'data> Linker<'data> {
    /// Whether a `b` or `bl` reaches `delta` bytes away.
    pub(super) fn reaches(&self, delta: i128) -> bool {
        let reach = i128::from(self.reach);
        (-reach..reach).contains(&delta)
    }

    /// Where a `b` or `bl` in a file image lands: at its target, or at the
    /// stub that reaches an imported or coalesced one. `word` is the
    /// instruction, which holds the addend of a foreign relocation.
    fn branch_destination(&self, oi: usize, r: &Reloc, extra: i64, word: u32) -> Result<i128> {
        let symbol = r.symbol as usize;
        let (target, mut value) = self.reloc_target(oi, r)?;
        let name: &str = &self.objects[oi].symbols[symbol].name;
        if matches!(target, Some(Target::Import(_)))
            || target.is_some_and(|t| self.coalesces(t, name))
        {
            let stub = *self.stubs.get(name).ok_or("missing stub")?;
            value = self.outputs[self.stub_section].address + stub as u64 * 12;
        }
        let encoded = if r.operation != Operation::Foreign {
            0
        } else {
            (((word & 0x3ffffff) as i32) << 6 >> 4) as i64
        };
        Ok(i128::from(value) + i128::from(extra) + i128::from(encoded))
    }

    /// Every live branch that cannot reach its destination at the current
    /// addresses, or would not if it were `margin` further away, as
    /// (location, destination), in input order.
    fn watched_branches(&self, margin: u64) -> Result<Vec<(u64, u64)>> {
        let margin = i128::from(margin);
        let mut watched = Vec::new();
        for (oi, o) in self.objects.iter().enumerate() {
            for (si, s) in o.sections.iter().enumerate() {
                let Some(output) = s.output else { continue };
                if self.discarded.contains(&(oi, si)) || s.name == "__eh_frame" {
                    continue;
                }
                let base = self.outputs[output].address;
                let mut offset_for = s.relocation_offsets();
                for fixup in read::fixups_from(s.relocations(), 0..usize::MAX) {
                    let (r, extra) = match fixup? {
                        Fixup::Single { reloc, addend } => (reloc, addend),
                        Fixup::Native(reloc) if reloc.operation == Operation::Single => {
                            let addend = reloc.addend;
                            (reloc, addend)
                        }
                        _ => continue,
                    };
                    if r.kind != 2 || !r.external {
                        continue;
                    }
                    let Some(offset) = offset_for(r.offset as usize) else {
                        continue;
                    };
                    let location = base + offset as u64;
                    let word = if r.operation == Operation::Foreign {
                        Reader(&s.data).u32(r.offset as usize)?
                    } else {
                        0
                    };
                    let destination = self.branch_destination(oi, &r, extra, word)?;
                    let delta = destination - i128::from(location);
                    if !(self.reaches(delta - margin) && self.reaches(delta + margin))
                        && let Ok(destination) = u64::try_from(destination)
                    {
                        watched.push((location, destination));
                    }
                }
            }
        }
        Ok(watched)
    }

    /// The places where islands may stand, at the current addresses.
    fn island_groups(&self) -> Vec<Group> {
        let mut ends = Vec::new();
        for (oi, o) in self.objects.iter().enumerate() {
            for (si, s) in o.sections.iter().enumerate() {
                let Some(output) = s.output else { continue };
                let out = &self.outputs[output];
                if self.discarded.contains(&(oi, si))
                    || out.segment != "__TEXT"
                    || out.flags & 0x8000_0000 == 0
                    || out.flags & 255 != 0
                {
                    continue;
                }
                let end = if s.atoms.is_empty() {
                    s.offset + s.size
                } else if let Some(last) = s.atoms.iter().rfind(|a| a.live) {
                    last.offset + (last.end - last.start)
                } else {
                    continue;
                };
                ends.push((out.address + end as u64, output, (oi, si), end));
            }
        }
        ends.sort_unstable();
        let mut groups: Vec<Group> = Vec::new();
        // A long first contribution leaves its first branches far from the
        // group after it, so one more stands where its output section starts.
        if let Some(&(address, output, _, _)) = ends.first() {
            let start = self.outputs[output].address;
            if address - start >= self.reach / STEP {
                groups.push(Group {
                    output,
                    after: None,
                    end: 0,
                    room: 0,
                    count: 0,
                    address: start,
                });
            }
        }
        for (address, output, after, end) in ends {
            if groups
                .last()
                .is_none_or(|g| address - g.address >= self.reach / STEP)
            {
                groups.push(Group {
                    output,
                    after: Some(after),
                    end,
                    room: 0,
                    count: 0,
                    address,
                });
            }
        }
        groups
    }

    /// Gives every branch that cannot reach its destination an island, and
    /// moves the code after each group of islands to make room. An image in
    /// which every branch reaches is left as it is.
    pub(super) fn plan_islands(&mut self) -> Result<()> {
        if self.jit.is_some() {
            return Ok(());
        }
        // Nothing in an image no larger than the reach is out of reach.
        let (_, _, end) = self.layout()?;
        if end - self.base() <= self.reach {
            return Ok(());
        }
        let far = |linker: &Self, &(location, destination): &(u64, u64)| {
            !linker.reaches(i128::from(destination) - i128::from(location))
        };
        let margin = self.reach / WATCH;
        let mut watched = self.watched_branches(margin)?;
        if !watched.iter().any(|branch| far(self, branch)) {
            return Ok(());
        }
        let mut islands = Islands {
            groups: self.island_groups(),
            islands: Default::default(),
        };
        loop {
            islands.settle(&self.outputs);
            islands.islands.clear();
            for g in &mut islands.groups {
                g.count = 0;
            }
            for &(location, destination) in watched.iter().filter(|branch| far(self, branch)) {
                let Some(group) = islands.nearest(location) else {
                    break;
                };
                let next = islands.groups[group].count;
                if *islands.islands.entry((group, destination)).or_insert(next) == next {
                    islands.groups[group].count += 1;
                }
            }
            // Code after a group keeps its alignment.
            let room = |group: &Group, count: usize| {
                let used = group.offset() - group.end + count * ISLAND;
                align(used, 1 << self.outputs[group.output].alignment.max(2))
            };
            let counts = islands.forecast(&watched, room, |delta| self.reaches(delta));
            let rooms: Vec<usize> = (islands.groups.iter().zip(&counts))
                .map(|(group, &count)| room(group, count))
                .collect();
            let mut grew = false;
            for g in 0..islands.groups.len() {
                let group = &islands.groups[g];
                if counts[g] == 0 {
                    continue;
                }
                let room = rooms[g];
                let out = &mut self.outputs[group.output];
                out.alignment = out.alignment.max(2);
                if room <= group.room {
                    continue;
                }
                let (output, after, by) = (group.output, group.after, room - group.room);
                out.size = out
                    .size
                    .checked_add(by)
                    .filter(|&size| size <= 512 * 1024 * 1024)
                    .ok_or("merged section exceeds 512 MiB")?;
                let first = after.map_or(0, |(oi, _)| oi);
                for (oi, o) in self.objects.iter_mut().enumerate().skip(first) {
                    for (si, s) in o.sections.iter_mut().enumerate() {
                        if after.is_none_or(|after| (oi, si) > after) && s.output == Some(output) {
                            s.offset += by;
                            for a in s.atoms.iter_mut().filter(|a| a.live) {
                                a.offset += by;
                            }
                        }
                    }
                }
                islands.groups[g].room = room;
                for later in &mut islands.groups[g + 1..] {
                    if later.output == output {
                        later.end += by;
                    }
                }
                grew = true;
            }
            if !grew {
                self.islands = islands;
                return Ok(());
            }
            self.place_folds()?;
            for oi in 0..self.symbol_offsets.len() {
                if !self.symbol_offsets[oi].is_empty() {
                    self.symbol_offsets[oi] = self.placed_symbols(oi);
                }
            }
            self.layout()?;
            watched = self.watched_branches(margin)?;
        }
    }

    /// Writes the islands into their output sections.
    pub(super) fn write_islands(&mut self) -> Result<()> {
        for (&(group, destination), &index) in &self.islands.islands {
            let group = &self.islands.groups[group];
            let at = group.offset() + index * ISLAND;
            let address = group.address + (index * ISLAND) as u64;
            let adrp = aarch64_fields::adrp(0x9000_0010, destination.into(), address.into())
                .ok_or("branch island ADRP out of range")?;
            let add = aarch64_fields::imm12(0x9100_0210, destination as u32 & 4095);
            let out = self.outputs[group.output]
                .data
                .get_mut(at..at + ISLAND)
                .ok_or("internal: branch island outside its section")?;
            for (i, word) in [adrp, add, 0xd61f_0200].into_iter().enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object::{Object as _, ObjectSection as _, ObjectSymbol as _};

    const REACH: u64 = 1 << 16;

    fn link(sources: &[String], options: Options) -> Result<Vec<u8>> {
        let objects: Vec<_> = sources
            .iter()
            .map(|s| keel_asm::assemble_object(&format!(".subsections_via_symbols\n{s}")).unwrap())
            .collect();
        let inputs: Vec<_> = objects
            .iter()
            .map(|bytes| Input {
                name: "island.o",
                bytes,
            })
            .collect();
        let options = Options {
            dylibs: vec![Dylib {
                install_name: "/usr/lib/libSystem.B.dylib".into(),
                exports: ["_puts"].into_iter().collect(),
                weak_exports: Default::default(),
            }],
            ..options
        };
        let mut linker = prepare_linker(&inputs, options)?;
        linker.reach = REACH;
        let mut image = std::io::Cursor::new(Vec::new());
        linker.emit_to(&mut image, |_, _, _| Ok(()))?;
        Ok(image.into_inner())
    }

    struct Image<'a>(object::File<'a>);

    impl Image<'_> {
        fn symbol(&self, name: &str) -> u64 {
            let symbol = self.0.symbols().find(|s| s.name() == Ok(name));
            symbol.unwrap_or_else(|| panic!("{name} missing")).address()
        }
        fn word(&self, address: u64) -> u32 {
            let bytes = self
                .0
                .sections()
                .find_map(|s| s.data_range(address, 4).ok().flatten())
                .unwrap();
            u32::from_le_bytes(bytes.try_into().unwrap())
        }
        /// Where the `b` or `bl` at `address` goes first, and where control
        /// ends up if that is an island.
        fn branch(&self, address: u64) -> (u64, u64) {
            let word = self.word(address);
            assert_eq!(word & 0x7c00_0000, 0x1400_0000, "{address:#x}");
            let delta = i64::from((word << 6) as i32 >> 4);
            assert!(
                (-(REACH as i64)..REACH as i64).contains(&delta),
                "{address:#x}"
            );
            let first = address.wrapping_add_signed(delta);
            let [adrp, add, br] = [0, 4, 8].map(|at| self.word(first + at));
            if adrp & 0x9f00_001f != 0x9000_0010 {
                return (first, first);
            }
            assert_eq!(add & 0xffc0_03ff, 0x9100_0210);
            assert_eq!(br, 0xd61f_0200);
            let pages = (((adrp >> 5) & 0x7ffff) << 2 | (adrp >> 29) & 3) as i32;
            let page = (first & !4095).wrapping_add_signed(i64::from(pages << 11 >> 11) << 12);
            (first, page + u64::from((add >> 10) & 4095))
        }
    }

    #[test]
    fn far_branches_share_islands_near_them() {
        // Each pad differs, so that folding keeps them all.
        let pad = |i: usize| {
            format!(".globl _pad{i}\n.no_dead_strip _pad{i}\n_pad{i}:\nmov w0,#{i}\n.space 19996\n")
        };
        let sources = [
            // 0: `_main` at 0, `_near` at 28, `_other` at 32.
            ".globl _main, _near, _other\n_main:\nstp x29,x30,[sp,#-16]!\nbl _far\nbl _puts\n\
             bl _near\nbl _other\nbl _twin_a\nb _far\n_near:\nret\n_other:\nbl _far\nret\n"
                .into(),
            pad(1),
            pad(2),
            ".globl _twin_a\n_twin_a:\nmov w0,#7\nret\n".into(),
            pad(4),
            pad(5),
            pad(6),
            // 7: `_far` at 0, `_twin_b` at 12.
            ".globl _far, _twin_b\n_far:\nadd w0,w0,#1\nbl _twin_b\nb _near\n\
             _twin_b:\nmov w0,#7\nret\n"
                .into(),
        ];
        for (dead_strip, icf) in [(false, false), (true, false), (true, true)] {
            let options = Options {
                dead_strip,
                icf,
                ..Options::default()
            };
            let image = link(&sources, options).unwrap();
            let image = Image(object::File::parse(&*image).unwrap());
            let [main, near, other, far, twin_a, twin_b] =
                ["_main", "_near", "_other", "_far", "_twin_a", "_twin_b"].map(|n| image.symbol(n));
            assert_eq!([near - main, other - main], [28, 32]);
            assert_eq!(image.word(far), 0x1100_0400);
            assert_eq!(image.word(twin_a), 0x5280_00e0);
            assert_eq!(twin_a == twin_b, icf);
            let stubs = image.0.section_by_name("__stubs").unwrap().address();

            // Forward, to code and to a stub. Two branches share an island.
            let (island, landed) = image.branch(main + 4);
            assert_ne!(island, far);
            assert_eq!(landed, far);
            assert_eq!(image.branch(main + 24), (island, far));
            assert_eq!(image.branch(other), (island, far));
            let (island, landed) = image.branch(main + 8);
            assert_ne!(island, stubs);
            assert_eq!(landed, stubs);
            // Within reach, directly.
            assert_eq!(image.branch(main + 12), (near, near));
            assert_eq!(image.branch(main + 16), (other, other));
            assert_eq!(image.branch(main + 20).1, twin_a);
            // Backward, from past the code that the islands moved.
            let (island, landed) = image.branch(far + 8);
            assert_ne!(island, near);
            assert_eq!(landed, near);
            assert_eq!(image.branch(far + 4).1, twin_b);
        }
    }

    /// A branch reaches `REACH - 4` forward and `REACH` backward, and takes
    /// an island one instruction further either way.
    #[test]
    fn a_branch_takes_an_island_only_past_its_reach() {
        // The island stands before `_main`, so it moves `_main` and `_fwd`
        // alike.
        let forward = [
            ".globl _pad\n_pad:\nret\n".into(),
            format!(
                ".globl _main, _fwd\n_main:\nbl _fwd\nbl _fwd\nret\n.space {}\n_fwd:\nret\n",
                REACH - 12
            ),
        ];
        let image = link(&forward, Options::default()).unwrap();
        let image = Image(object::File::parse(&*image).unwrap());
        let [main, fwd] = ["_main", "_fwd"].map(|n| image.symbol(n));
        assert_eq!(fwd - main, REACH);
        let (island, landed) = image.branch(main);
        assert_eq!((island, landed), (main - ISLAND as u64, fwd));
        assert_eq!(image.branch(main + 4), (fwd, fwd));

        // The island stands after `_main`, so it moves neither label.
        let backward = [format!(
            ".globl _main, _back\n_back:\nret\n.space {}\n_main:\nbl _back\nbl _back\nret\n",
            REACH - 4
        )];
        let image = link(&backward, Options::default()).unwrap();
        let image = Image(object::File::parse(&*image).unwrap());
        let [main, back] = ["_main", "_back"].map(|n| image.symbol(n));
        assert_eq!(main - back, REACH);
        assert_eq!(image.branch(main), (back, back));
        assert_eq!(image.branch(main + 4), (main + 12, back));
    }

    /// Only the last of 200 calls starts out of reach. Its island moves the
    /// targets, which puts the call before it out of reach, and so on back
    /// to the first. Planning has no round limit and forecasts that growth.
    #[test]
    fn each_island_can_put_another_branch_out_of_reach() {
        const CALLS: u64 = 200;
        let calls: String = (0..CALLS).map(|i| format!("bl _t{i}\n")).collect();
        let targets: String = (0..CALLS)
            .map(|i| format!(".globl _t{i}\n_t{i}:\nadd w9,w9,#1\nret\nnop\nnop\n"))
            .collect();
        // Call `i` is at `4 * i` and its target `16 * i` after the gap.
        let gap = REACH - 12 * (CALLS - 1) - 4 * CALLS - 4;
        let sources = [
            format!(".globl _main\n_main:\n{calls}ret\n"),
            format!(".globl _gap\n.no_dead_strip _gap\n_gap:\n.space {gap}\n"),
            targets,
        ];
        let image = link(&sources, Options::default()).unwrap();
        let image = Image(object::File::parse(&*image).unwrap());
        let main = image.symbol("_main");
        let islands: std::collections::BTreeSet<u64> = (0..CALLS)
            .map(|i| {
                let (island, landed) = image.branch(main + 4 * i);
                assert_eq!(landed, image.symbol(&format!("_t{i}")), "{i}");
                island
            })
            .collect();
        // One island for each call, in a row after `_main`.
        let group = main + 4 * CALLS + 4;
        assert!(
            islands
                .into_iter()
                .eq((0..CALLS).map(|i| group + ISLAND as u64 * i))
        );
        // No more room than the islands need.
        assert_eq!(
            image.symbol("_gap") - main,
            4 * CALLS + 4 + ISLAND as u64 * CALLS
        );
    }

    /// A first contribution longer than the reach starts with a branch past
    /// its end. The only group near that branch is the one before the
    /// contribution.
    #[test]
    fn an_island_group_can_precede_the_first_contribution() {
        let sources = [
            format!(".globl _main\n_main:\nb _far\n.space {REACH}\n"),
            ".globl _far\n_far:\nret\n".into(),
        ];
        let image = link(&sources, Options::default()).unwrap();
        let image = Image(object::File::parse(&*image).unwrap());
        let [main, far] = ["_main", "_far"].map(|n| image.symbol(n));
        let text = image.0.section_by_name("__text").unwrap().address();
        assert_eq!(image.branch(main), (text, far));
        assert_eq!(main, text + ISLAND as u64);
        assert_eq!(far, main + 4 + REACH);
    }

    #[test]
    fn a_branch_far_from_every_island_is_an_error() {
        let sources = [
            ".globl _main\n_main:\n.space 100000\nbl _far\n.space 100000\nret\n".into(),
            ".globl _far\n_far:\nret\n".into(),
        ];
        let error = link(&sources, Options::default()).unwrap_err();
        assert!(error.message().contains("BRANCH26 out of range"), "{error}");
    }
}
