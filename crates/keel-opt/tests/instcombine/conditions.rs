//! Conditions built from literals that comparisons choose between.
use crate::support;
use std::fmt::Write;

const CONDITIONS: [&str; 10] = [
    "eq", "ne", "ult", "ule", "ugt", "uge", "slt", "sle", "sgt", "sge",
];
const VALUES: [u64; 7] = [0, 1, 2, 127, 128, 254, 255];

/// Appends a random `i8` expression and returns its value.
struct Expressions {
    text: String,
    next: usize,
    seed: u64,
}
impl Expressions {
    fn pick(&mut self, n: usize) -> usize {
        self.seed = self
            .seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.seed >> 33) as usize % n
    }
    fn push(&mut self, data: &str) -> usize {
        writeln!(self.text, " v{} = {data}", self.next).unwrap();
        self.next += 1;
        self.next - 1
    }
    fn literal(&mut self) -> usize {
        let imm = [-1, 0, 1, 2, -128][self.pick(5)];
        self.push(&format!("iconst.i8 {imm}"))
    }
    fn value(&mut self, depth: usize) -> usize {
        if depth == 0 {
            return self.literal();
        }
        match self.pick(8) {
            0 => self.literal(),
            1 => {
                let wide = self.value(depth - 1);
                let op = ["sext", "uext"][self.pick(2)];
                let wide = self.push(&format!("{op}.i32 v{wide}"));
                self.push(&format!("trunc.i8 v{wide}"))
            }
            2 => {
                let (a, b) = (self.value(depth - 1), self.literal());
                let op = ["and", "or", "xor"][self.pick(3)];
                self.push(&format!("{op} v{a}, v{b}"))
            }
            3 => self.condition(depth - 1),
            _ => {
                let cond = self.condition(depth - 1);
                let (a, b) = (self.value(depth - 1), self.value(depth - 1));
                self.push(&format!("select v{cond}, v{a}, v{b}"))
            }
        }
    }
    fn condition(&mut self, depth: usize) -> usize {
        let cond = CONDITIONS[self.pick(10)];
        match self.pick(if depth == 0 { 2 } else { 4 }) {
            0 => self.push(&format!("icmp.{cond} v0, v1")),
            1 => self.push(&format!("icmp.{cond} v1, v0")),
            2 => {
                let (a, b) = (self.value(depth - 1), self.literal());
                self.push(&format!("icmp.{cond} v{a}, v{b}"))
            }
            _ => 2,
        }
    }
}

#[test]
fn nested_conditions_match_the_interpreter_for_every_use() {
    for seed in 0..3000 {
        let mut e = Expressions {
            text: String::new(),
            next: 3,
            seed,
        };
        let root = e.value(4);
        let end = match e.pick(3) {
            0 => format!(" brif v{root}, block1, block2\n"),
            1 => format!(" switch v{root}, block1, [-1: block2, 0: block3, 1: block1]\n"),
            _ => {
                let selected = e.push(&format!("select v{root}, v0, v1"));
                format!(" return v{selected}\n")
            }
        };
        let mut blocks = String::new();
        for block in 1..4 {
            let v = e.next + block;
            writeln!(
                blocks,
                "block{block}:\n v{v} = iconst.i8 {block}\n return v{v}"
            )
            .unwrap();
        }
        let source = format!(
            "func @f(i8, i8, i8) -> i8 {{\nblock0(v0: i8, v1: i8, v2: i8):\n{}{end}{blocks}}}",
            e.text
        );
        let original = keel_ir::parse(&source).unwrap();
        let mut module = original.clone();
        let passes = [
            "canonicalize",
            "instcombine",
            "simplify-cfg",
            "gvn",
            "branch-facts",
        ];
        keel_opt::run_passes(&mut module, &passes).unwrap();
        keel_ir::verify_module(&module).unwrap();
        for a in VALUES {
            for b in VALUES {
                for flag in [0, 1, 2] {
                    assert_eq!(
                        support::execute(&original.functions[0], &[a, b, flag]),
                        support::execute(&module.functions[0], &[a, b, flag]),
                        "{a} {b} {flag}\n{source}\n{module}"
                    );
                }
            }
        }
    }
}

fn three_way(less: &str, end: &str) -> keel_ir::Module {
    let mut module = keel_ir::parse(&format!(
        "func @f(i32, i32) -> i32 {{
block0(v0: i32, v1: i32):
 v2 = icmp.{less} v0, v1
 v3 = icmp.eq v0, v1
 v4 = iconst.i8 -1
 v5 = iconst.i8 0
 v6 = iconst.i8 1
 v7 = select v3, v5, v6
 v8 = select v2, v4, v7
 {end}
block1:
 return v0
block2:
 return v1
block3:
 v9 = iconst.i32 7
 return v9
}}"
    ))
    .unwrap();
    let passes = ["instcombine", "simplify-cfg", "dce"];
    keel_opt::run_passes(&mut module, &passes).unwrap();
    keel_ir::verify_module(&module).unwrap();
    module
}

#[test]
fn a_match_on_a_three_way_comparison_is_one_or_two_branches() {
    for less in ["ult", "slt"] {
        let (gt, le) = (less.replace("lt", "gt"), less.replace("lt", "le"));
        for (cases, expected) in [
            ("[-1: block2]", vec![less]),
            ("[0: block2]", vec!["eq"]),
            ("[1: block2]", vec![&*gt]),
            ("[-1: block2, 0: block2]", vec![&*gt]),
            ("[-1: block2, 0: block3]", vec![less, "eq"]),
        ] {
            let text = three_way(less, &format!("switch v8, block1, {cases}")).to_string();
            assert!(
                !text.contains("switch") && !text.contains("select"),
                "{text}"
            );
            assert_eq!(text.matches("icmp").count(), expected.len(), "{text}");
            assert!(expected.iter().all(|cond| text.contains(cond)), "{text}");
        }
        for (cond, literal, expected) in [("eq", 4, less), ("ne", 6, &*le), ("eq", 5, "eq")] {
            let end = format!("v10 = icmp.{cond} v8, v{literal}\n brif v10, block1, block2");
            let text = three_way(less, &end).to_string();
            assert!(text.contains(&format!("icmp.{expected} v0, v1")), "{text}");
            assert_eq!(text.matches("icmp").count(), 1, "{text}");
        }
    }
}
