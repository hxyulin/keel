//! Monotone branch relaxation using final instruction and data offsets.
use super::*;
use keel_ir::fxhash::FxHashMap;

const TEST_BIT_RANGE: u64 = 1 << 15;

fn branch(line: &str, range: u64) -> Option<(&str, u64)> {
    let line = line.trim();
    let (op, args) = line.split_once(char::is_whitespace)?;
    if op.starts_with("b.") {
        Some((args.trim(), range))
    } else if matches!(op, "cbz" | "cbnz" | "adr") {
        args.split_once(',').map(|(_, label)| (label.trim(), range))
    } else if matches!(op, "tbz" | "tbnz") {
        args.splitn(3, ',')
            .nth(2)
            .map(|label| (label.trim(), range.min(TEST_BIT_RANGE)))
    } else {
        None
    }
}

// Unknown directives or compound inline-asm statements break the known layout.
// Branches crossing one must use the conservative long form. Alignment is
// bounded by its maximum padding, since the function's section offset is unknown.
fn size(line: &str) -> Option<u64> {
    let line = line.trim();
    if line == "; keel-inline-boundary" {
        return None;
    }
    if line.is_empty()
        || line.ends_with(':')
        || line.starts_with([';', '#'])
        || line.starts_with("//")
    {
        return Some(0);
    }
    if line.contains(';') || line.contains("//") {
        return None;
    }
    let (op, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let args = args.trim();
    match op {
        ".byte" | ".short" | ".long" | ".quad" => {
            let width = match op {
                ".byte" => 1,
                ".short" => 2,
                ".long" => 4,
                _ => 8,
            };
            Some(width * args.split(',').count() as u64)
        }
        ".space" | ".zero" => args.split(',').next()?.trim().parse().ok(),
        ".p2align" => {
            let power: u32 = args.parse().ok()?;
            1u64.checked_shl(power).map(|n| n - 1)
        }
        op if op.starts_with(".cfi_") || matches!(op, ".loc" | ".globl" | ".type" | ".size") => {
            Some(0)
        }
        op if op.starts_with('.') => None,
        _ => Some(4),
    }
}

fn plan(lines: &[String], range: u64) -> Vec<bool> {
    let mut long = vec![false; lines.len()];
    loop {
        let mut labels = FxHashMap::default();
        let mut positions = Vec::with_capacity(lines.len());
        let (mut offset, mut epoch) = (0u64, 0usize);
        for (i, line) in lines.iter().enumerate() {
            positions.push((epoch, offset));
            if let Some(label) = line.trim().strip_suffix(':') {
                labels.insert(label, (epoch, offset));
            }
            match size(line) {
                Some(bytes) => offset = offset.saturating_add(bytes + if long[i] { 4 } else { 0 }),
                None => {
                    epoch += 1;
                    offset = 0;
                }
            }
        }
        let mut changed = false;
        let mut inline = false;
        for (i, line) in lines.iter().enumerate() {
            if line.trim() == "; keel-inline-boundary" {
                inline = !inline;
                continue;
            }
            // A template may contain numeric labels, unconditional conditions,
            // and several statements on one line. Only compiler branches may
            // be rewritten; inline assembly remains an opaque distance barrier.
            if inline || long[i] {
                continue;
            }
            if let Some((target, range)) = branch(line, range) {
                let (epoch, from) = positions[i];
                let fits = labels.get(target).is_some_and(|&(to_epoch, to)| {
                    if epoch != to_epoch {
                        return false;
                    }
                    // The positive limit is four bytes short of the negative limit.
                    if to >= from {
                        to - from <= range - 4
                    } else {
                        from - to <= range
                    }
                });
                if !fits {
                    long[i] = true;
                    changed = true;
                }
            }
        }
        if !changed {
            return long;
        }
    }
}

fn rewrite(lines: &[String], long: &[bool], local: &str, n: &mut usize) -> String {
    let mut out = String::new();
    for (line, &expand) in lines.iter().zip(long) {
        if line.trim() == "; keel-inline-boundary" {
            continue;
        }
        if expand {
            let (target, _) = branch(line, 1 << 20).expect("only conditional branches expand");
            let (op, args) = line
                .trim()
                .split_once(char::is_whitespace)
                .expect("branch operands");
            if op == "adr" {
                let (reg, _) = args.split_once(',').expect("adr operands");
                out.push_str(&super::super::page_address(reg.trim(), target, local));
                continue;
            }
            let near = format!("{local}_near{n}");
            *n += 1;
            let near = macho::Symbol(&near);
            if let Some(cond) = op.strip_prefix("b.") {
                writeln!(out, "\tb.{}\t{near}", super::super::invert_cond(cond)).unwrap();
            } else {
                let (inverse, fields) = match op {
                    "cbz" => ("cbnz", 1),
                    "cbnz" => ("cbz", 1),
                    "tbz" => ("tbnz", 2),
                    "tbnz" => ("tbz", 2),
                    _ => unreachable!("conditional branch opcode"),
                };
                let destination = args.splitn(fields + 1, ',').nth(fields).unwrap();
                let operands = &args[..args.len() - destination.len() - 1];
                writeln!(out, "\t{inverse}\t{}, {near}", operands.trim()).unwrap();
            }
            writeln!(out, "\tb\t{target}\n{near}:").unwrap();
        } else {
            writeln!(out, "{line}").unwrap();
        }
    }
    out
}

pub(crate) fn relax_source(text: &mut String, local: &str) {
    let lines: Vec<_> = text.lines().map(str::to_owned).collect();
    let long = plan(&lines, 1 << 20);
    if long.iter().any(|&v| v)
        || lines
            .iter()
            .any(|line| line.trim() == "; keel-inline-boundary")
    {
        *text = rewrite(&lines, &long, local, &mut 0);
    }
}

pub(super) fn relax_program(program: &mut Program, local: &str) {
    // Only metadata and symbolic operands need formatting for layout analysis.
    let mut lines = Vec::new();
    let mut spans = Vec::new();
    for item in &program.items {
        let start = lines.len();
        match item {
            Item::Label(label) => lines.push(format!("{}:", macho::Symbol(label))),
            Item::Symbolic(s) => lines.push(s.to_string()),
            Item::Directive(d) => {
                let mut text = String::new();
                d.write_macho_to(&mut text).unwrap();
                lines.push(text);
            }
            Item::Text(text) => lines.extend(text.lines().map(str::to_owned)),
            _ => lines.push("nop".into()),
        }
        spans.push(start..lines.len());
    }
    let long = plan(&lines, 1 << 20);
    if !long.iter().any(|&expand| expand)
        && !lines
            .iter()
            .any(|line| line.trim() == "; keel-inline-boundary")
    {
        return;
    }
    let mut n = 0;
    let mut items = Vec::new();
    for (item, span) in std::mem::take(&mut program.items).into_iter().zip(spans) {
        match item {
            Item::Symbolic(keel_asm_ir::SymbolicInstruction::Address { register, target })
                if long[span.start] =>
            {
                items.extend(page_address(register, target));
            }
            Item::Symbolic(s) if long[span.start] => {
                let near = format!("{local}_near{n}");
                n += 1;
                items.push(Item::Symbolic(
                    s.inverted_to(near.clone()).expect("conditional branch"),
                ));
                items.push(Item::Branch {
                    link: false,
                    target: s.target().into(),
                });
                items.push(Item::Label(near));
            }
            Item::Text(_) => items.push(Item::Text(rewrite(
                &lines[span.clone()],
                &long[span],
                local,
                &mut n,
            ))),
            other => items.push(other),
        }
    }
    program.items = items;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_boundaries_and_local_branches_in_large_functions() {
        for (space, expected) in [(24, false), (28, true)] {
            let lines = [
                "b.eq far".into(),
                format!(".space {space}"),
                "far:".into(),
                "cbz x0, far".into(),
            ];
            assert_eq!(plan(&lines, 32), [expected, false, false, false]);
        }
        let lines = ["back:".into(), ".space 32".into(), "b.ne back".into()];
        assert!(!plan(&lines, 32)[2]);
    }
    #[test]
    fn expansion_can_push_another_branch_out_of_range() {
        let lines = ["b.eq end", "b.ne missing", ".space 20", "end:"].map(str::to_owned);
        assert_eq!(plan(&lines, 28), [true, true, false, false]);
    }
    #[test]
    fn unknown_asm_and_alignment_are_conservative() {
        let lines = ["b.eq end", ".unknown 200", "end:", "b.eq end"].map(str::to_owned);
        assert_eq!(plan(&lines, 32), [true, false, false, false]);
        let lines = ["b.eq end", ".p2align 5", "end:"].map(str::to_owned);
        assert!(plan(&lines, 32)[0]);
    }
}

#[cfg(test)]
mod routes {
    use super::*;
    #[test]
    fn bit_branches_use_their_own_signed_range_in_both_routes() {
        use keel_asm_ir::{Directive, SymbolicInstruction as S};
        for (space, expands) in [(32760, false), (32764, true)] {
            let mut program = Program::new();
            program.symbolic(S::TestBit {
                register: 1,
                bit: 63,
                nonzero: true,
                target: "far".into(),
            });
            program.directive(Directive::Space(space));
            program.label("far");
            relax_program(&mut program, "Ltest");
            let mut text = format!("\ttbnz\tx1, #63, far\n\t.space {space}\nfar:\n");
            relax_source(&mut text, "Ltest");
            assert_eq!(text.contains("\ttbz\tx1, #63, Ltest_near0"), expands);
            assert_eq!(text.contains("\tb\tfar"), expands);
            assert_eq!(program.items.len(), if expands { 5 } else { 3 });
            assert!(matches!(
                &program.items[0],
                Item::Symbolic(S::TestBit { bit: 63, nonzero, .. }) if *nonzero != expands
            ));
            let _ = keel_asm::assemble_program_object(&program, Default::default()).unwrap();
            let _ = keel_asm::assemble_object(&text).unwrap();
        }
        for (space, expands) in [(32768, false), (32772, true)] {
            let lines = [
                "back:".into(),
                format!(".space {space}"),
                "tbz w0, #7, back".into(),
            ];
            assert_eq!(plan(&lines, 1 << 20)[2], expands);
        }
    }

    #[test]
    fn distant_addresses_use_two_instructions_in_both_routes() {
        use keel_asm_ir::{Directive, SymbolicInstruction as S};
        for (space, expands) in [(1048568, false), (1048576, true)] {
            let mut program = Program::new();
            program.symbolic(S::Address {
                register: 17,
                target: "Ltest_table".into(),
            });
            program.directive(Directive::Space(space));
            program.label("Ltest_table");
            let mut text = format!("\tadr\tx17, Ltest_table\n\t.space {space}\nLtest_table:\n");
            let source = text.clone();
            relax_program(&mut program, "Ltest");
            relax_source(&mut text, "Ltest");
            assert_eq!(text != source, expands, "{text}");
            assert_eq!(program.items.len(), if expands { 4 } else { 3 });
            assert_eq!(
                keel_asm::assemble_program_object(&program, Default::default()).unwrap(),
                keel_asm::assemble_object(&text).unwrap()
            );
        }
    }

    #[test]
    fn inline_branches_stay_opaque_in_both_routes() {
        for branch in ["b.ne 1f; mov x0, #7", "b.al 1f"] {
            let original = format!("\tcmp xzr, xzr\n\t{branch}\n1:\n");
            let marked = format!("\t; keel-inline-boundary\n{original}\t; keel-inline-boundary\n");
            let mut text = marked.clone();
            relax_source(&mut text, "Ltest");
            assert_eq!(text, original, "text route: {branch}");
            let mut program = Program::new();
            program.text(&marked);
            relax_program(&mut program, "Ltest");
            assert!(
                matches!(&program.items[..], [Item::Text(text)] if text == &original),
                "structured route: {branch}"
            );
        }
    }

    #[test]
    fn structured_and_text_make_the_same_relaxation_choice() {
        use keel_asm_ir::{Directive, SymbolicInstruction as S};
        let mut p = Program::new();
        p.symbolic(S::Conditional {
            condition: 0,
            target: "far".into(),
        });
        p.directive(Directive::Space(1 << 20));
        p.label("far");
        p.symbolic(S::Compare {
            register: 1,
            is64: true,
            nonzero: false,
            target: "far".into(),
        });
        relax_program(&mut p, "Ltest");
        assert_eq!(p.items.len(), 6);
        assert!(matches!(
            &p.items[5],
            Item::Symbolic(S::Compare { nonzero: false, .. })
        ));
        let mut text = "\tb.eq\tfar\n\t.space 1048576\nfar:\n\tcbz\tx1, far\n".to_owned();
        relax_source(&mut text, "Ltest");
        assert_eq!(
            text,
            "\tb.ne\tLtest_near0\n\tb\tfar\nLtest_near0:\n\t.space 1048576\nfar:\n\tcbz\tx1, far\n"
        );
    }
}
