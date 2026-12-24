//! What layout needs to know of each section's name, type and flags. A large
//! link has many sections, whose names lie all over the inputs, so threads
//! read them once.
use super::{Section, is_tls, lifecycle};
use crate::fx::Map;

/// The output sections that gather input sections with other names.
const OUTPUTS: [&str; 8] = [
    ".text",
    ".rodata",
    ".data.rel.ro",
    ".data",
    ".bss",
    ".tdata",
    ".tbss",
    ".gcc_except_table",
];

/// The output section an input section belongs to, following the GNU ld
/// default script: `.text.*` goes in `.text`, `.rodata.*` in `.rodata`, and so
/// on. Other names, including lifecycle arrays, are their own output section.
pub(super) fn output_name(name: &str) -> &str {
    output(name).map_or(name, |output| OUTPUTS[output])
}

/// The position in [`OUTPUTS`] of the output section, if it is one of them.
fn output(name: &str) -> Option<usize> {
    OUTPUTS.iter().position(|output| {
        name.strip_prefix(output)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

#[derive(Clone, Copy)]
struct Shape {
    output: Option<u8>,
    permissions: u8,
    bss: bool,
    tls: bool,
    relro: bool,
    lifecycle: bool,
}

impl Shape {
    fn new(section: &Section) -> Self {
        let output = output(&section.name);
        Self {
            output: output.map(|output| output as u8),
            permissions: section.permissions() as u8,
            bss: section.bss,
            tls: is_tls(section),
            relro: relro(
                section,
                output.map_or(&section.name, |output| OUTPUTS[output]),
            ),
            lifecycle: lifecycle::member(section),
        }
    }
}

/// Whether a writable section is only written while relocations are applied,
/// so the loader can make it read-only afterwards (GNU_RELRO). Imports bind
/// eagerly, so the import GOT qualifies.
fn relro(section: &Section, output: &str) -> bool {
    section.flags & 1 != 0
        && !section.bss
        && !is_tls(section)
        && (matches!(
            output,
            ".data.rel.ro" | ".dynamic" | ".got" | ".got.tls" | ".got.imports"
        ) || [
            ".init_array",
            ".fini_array",
            ".preinit_array",
            ".ctors",
            ".dtors",
        ]
        .iter()
        .any(|p| output == *p || output.strip_prefix(p).is_some_and(|r| r.starts_with('.'))))
}

/// The shape of every section, by index.
pub(super) struct Shapes(Vec<Shape>);

impl Shapes {
    pub fn new(sections: &[Section]) -> Self {
        Self(super::parallel_chunks(sections, |_, chunk| {
            chunk.iter().map(Shape::new).collect()
        }))
    }

    pub fn is_tls(&self, section: usize) -> bool {
        self.0[section].tls
    }

    pub fn is_relro(&self, section: usize) -> bool {
        self.0[section].relro
    }

    /// Whether two sections belong to the same output section.
    pub fn same_output(&self, sections: &[Section], a: usize, b: usize) -> bool {
        let (output, other) = (self.0[a].output, self.0[b].output);
        output == other && (output.is_some() || sections[a].name == sections[b].name)
    }

    /// The sections with these permissions, in the order of the output.
    /// Sections that share an output section gather at the first one's
    /// position, in input order. All indices, symbols and relocations still
    /// refer to their original section.
    pub fn order(&self, sections: &[Section], permissions: u32, bss: bool) -> Vec<usize> {
        let shapes = self.0.iter().enumerate();
        let mut indices: Vec<usize> = shapes
            .filter(|(_, shape)| u32::from(shape.permissions) == permissions && shape.bss == bss)
            .map(|(i, _)| i)
            .collect();
        if indices.iter().any(|&i| self.0[i].lifecycle) {
            indices = lifecycle::order(sections, indices);
        }
        // Number the outputs as they appear. Neighbours mostly share one.
        let mut known = [None; OUTPUTS.len()];
        let mut others = Map::<&str, usize>::default();
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for i in indices {
            let next = groups.len();
            let number = match self.0[i].output {
                Some(output) => *known[usize::from(output)].get_or_insert(next),
                None => *others.entry(&sections[i].name).or_insert(next),
            };
            if number == next {
                groups.push(Vec::new());
            }
            groups[number].push(i);
        }
        groups.concat()
    }
}
