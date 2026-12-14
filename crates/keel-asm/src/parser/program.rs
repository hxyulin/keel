//! Adapter for source and structured inputs sharing layout/fixup/object logic.
use super::{Error, scanning};
use bumpalo::Bump;
use keel_asm_ir::{Cfi, Directive, Instruction, Item, Program, SymbolicInstruction};
use std::fmt;

#[derive(Clone, Copy)]
pub(super) enum Input<'a> {
    Text(&'a str),
    Program(&'a Program),
    Compact(&'a Compact),
}
/// A statement borrowed from a program or reconstructed from its compact form.
#[derive(Clone, Copy)]
pub(super) enum Entry<'a> {
    Text(&'a str),
    Label(&'a str),
    Instruction(&'a Instruction),
    /// Consecutive instructions encoded when they entered a [`Compact`]
    /// program, one statement each.
    Words(&'a [[u8; 4]]),
    Directive(&'a Directive),
    Cfi(&'a Cfi),
    /// A symbolic instruction with its zero-displacement word, when encoded.
    Symbolic(&'a SymbolicInstruction, Option<u32>),
    Branch(bool, &'a str),
    Loc {
        file: u16,
        line: u32,
        column: u32,
        prologue_end: bool,
    },
    Integer(u8, i32),
    X86Instruction,
}
impl<'a> Entry<'a> {
    fn of(item: &'a Item) -> Self {
        match item {
            Item::Label(s) => Self::Label(s),
            Item::Branch { link, target } => Self::Branch(*link, target),
            Item::Symbolic(s) => Self::Symbolic(s, None),
            Item::Directive(Directive::Cfi(cfi)) => Self::Cfi(cfi),
            Item::Directive(d) => Self::Directive(d),
            Item::Instruction(i) => Self::Instruction(i),
            Item::Text(s) => Self::Text(s),
            Item::X86Instruction(_) | Item::X86Source(_) => Self::X86Instruction,
        }
    }
}
/// A structured input's items in order, with any encoded words before each.
#[derive(Clone)]
enum Items<'a> {
    Program(std::slice::Iter<'a, Item>),
    Compact {
        source: &'a Compact,
        words: &'a [[u8; 4]],
        index: usize,
        pending: u32,
    },
}
impl<'a> Iterator for Items<'a> {
    type Item = Entry<'a>;
    #[inline]
    fn next(&mut self) -> Option<Entry<'a>> {
        match self {
            Self::Program(items) => items.next().map(Entry::of),
            Self::Compact {
                source,
                words,
                index,
                pending,
            } => {
                // Each gap precedes its item. The final gap has no item.
                if *pending != 0 {
                    let count = std::mem::take(pending) as usize;
                    return Some(Entry::Words(
                        words.split_off(..count).expect("encoded word count"),
                    ));
                }
                let item = source.items.get(*index)?;
                *index += 1;
                *pending = source.gaps[*index];
                Some(source.item(item))
            }
        }
    }
}
impl<'a> Input<'a> {
    fn items(self) -> Items<'a> {
        match self {
            Self::Text(_) => Items::Program([].iter()),
            Self::Program(p) => Items::Program(p.items.iter()),
            Self::Compact(source) => Items::Compact {
                source,
                words: &source.words,
                index: 0,
                pending: source.gaps[0],
            },
        }
    }
    pub(super) fn contains(self, needle: &str) -> bool {
        match self {
            Self::Text(s) => s.contains(needle),
            Self::Compact(c) if !needle.contains(SEPARATOR) => c.contains(needle),
            Self::Program(_) | Self::Compact(_) => {
                // One searcher for the many short names, not one per name.
                let finder = memchr::memmem::Finder::new(needle);
                let found = |s: &str| finder.find(s.as_bytes()).is_some();
                self.items().any(|item| match item {
                    Entry::Text(s) | Entry::Label(s) | Entry::Branch(_, s) => found(s),
                    Entry::Instruction(_)
                    | Entry::X86Instruction
                    | Entry::Words(_)
                    | Entry::Loc { .. }
                    | Entry::Integer(..) => false,
                    Entry::Directive(d) => d.contains(needle),
                    Entry::Cfi(cfi) => cfi.contains(needle),
                    Entry::Symbolic(s, _) => found(s.target()),
                })
            }
        }
    }
    /// Reserve layout tables once for structured input. Growing them in the
    /// pass arena would retain the old buffers until layout completes.
    pub(super) fn reservations(self) -> Reservations {
        if let Self::Compact(c) = self {
            return c.reservations;
        }
        let mut r = Reservations::default();
        self.items().for_each(|item| r.count(item));
        r
    }
    pub(super) fn lines(self, arena: &'a Bump) -> Lines<'a> {
        Lines {
            current: match self {
                Self::Text(s) => Some((0, scanning::Lines::new(s, arena))),
                _ => None,
            },
            items: self.items(),
            arena,
            next_line: 1,
        }
    }
}

/// A structured program whose plain instructions were encoded as they arrived,
/// retaining four bytes instead of a whole item for each. Every other item is
/// kept, as is every statement position used by diagnostics: labels and
/// branch targets as spans of one name buffer, other items in typed tables.
pub(crate) struct Compact {
    items: Vec<Stored>,
    /// `gaps[i]` words precede `items[i]`; the last entry counts trailing words.
    gaps: Vec<u32>,
    words: Vec<[u8; 4]>,
    /// Label and branch names, each followed by [`SEPARATOR`] so that a
    /// search of the whole buffer finds only matches within one name.
    names: String,
    symbolic: Vec<(SymbolicInstruction, Option<u32>)>,
    directives: Vec<Directive>,
    cfi: Vec<Cfi>,
    other: Vec<Item>,
    /// [`Input::reservations`], counted as items arrive.
    reservations: Reservations,
    features: crate::TargetFeatures,
    pub(crate) personalities: crate::CompactPersonalities,
}

impl fmt::Debug for Compact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Compact")
            .field("items", &self.items.len())
            .field("words", &self.words.len())
            .field("features", &self.features)
            .finish_non_exhaustive()
    }
}
const SEPARATOR: char = '\0';

#[derive(Clone, Copy, Default)]
pub(super) struct Reservations {
    pub labels: usize,
    pub branches: usize,
    /// `.cfi_startproc` procedures: each gains at least one synthesized
    /// unwind label.
    pub frames: usize,
    pub rows: usize,
    pub fixups: usize,
}
impl Reservations {
    fn count(&mut self, item: Entry<'_>) {
        use keel_asm_ir::SymbolicInstruction as S;
        match item {
            Entry::Label(_) | Entry::Directive(Directive::ZeroFill { .. }) => self.labels += 1,
            Entry::Branch(..)
            | Entry::Symbolic(S::Conditional { .. } | S::Compare { .. } | S::TestBit { .. }, _) => {
                self.branches += 1
            }
            Entry::Cfi(Cfi::Start) => self.frames += 1,
            Entry::Directive(Directive::Loc { .. }) => self.rows += 1,
            Entry::Directive(Directive::Integer { expression, .. }) if expression.add.is_some() => {
                self.fixups += 1
            }
            _ => {}
        }
    }
}
/// A [`Compact`] item in twelve bytes.
enum Stored {
    /// `names[start..start + len]`.
    Label {
        start: u32,
        len: u32,
    },
    Branch {
        link: bool,
        start: u32,
        len: u32,
    },
    Symbolic(u32),
    Directive(u32),
    /// Larger file indices and constants use `Directive`. Preserve the
    /// original signed value for range checks and macro expansion.
    Loc {
        file: u16,
        line: u32,
        column: u32,
        prologue_end: bool,
    },
    Integer(u8, i32),
    Cfi(u32),
    Other(u32),
}
const _: () = assert!(std::mem::size_of::<Stored>() == 12);
fn index(len: usize) -> u32 {
    u32::try_from(len).expect("structured program exceeds 4 GiB")
}
impl Compact {
    pub(crate) fn new(features: crate::TargetFeatures) -> Self {
        Self {
            items: Vec::new(),
            gaps: vec![0],
            words: Vec::new(),
            names: String::new(),
            symbolic: Vec::new(),
            directives: Vec::new(),
            cfi: Vec::new(),
            other: Vec::new(),
            reservations: Reservations::default(),
            features,
            personalities: Default::default(),
        }
    }
    pub(crate) fn features(&self) -> crate::TargetFeatures {
        self.features
    }
    fn name(&mut self, name: &str) -> (u32, u32) {
        let start = index(self.names.len());
        self.names.push_str(name);
        self.names.push(SEPARATOR);
        (start, index(name.len()))
    }
    /// Whether any item mentions `needle`, which must not contain [`SEPARATOR`].
    fn contains(&self, needle: &str) -> bool {
        let finder = memchr::memmem::Finder::new(needle);
        let found = |s: &str| finder.find(s.as_bytes()).is_some();
        found(&self.names)
            || self.symbolic.iter().any(|(s, _)| found(s.target()))
            || self.directives.iter().any(|d| d.contains(needle))
            || self.cfi.iter().any(|cfi| cfi.contains(needle))
            || self
                .other
                .iter()
                .any(|item| matches!(item, Item::Text(s) if found(s)))
    }
    #[inline]
    fn item(&self, stored: &Stored) -> Entry<'_> {
        let name = |start: u32, len: u32| &self.names[start as usize..(start + len) as usize];
        match *stored {
            Stored::Label { start, len } => Entry::Label(name(start, len)),
            Stored::Branch { link, start, len } => Entry::Branch(link, name(start, len)),
            Stored::Symbolic(i) => {
                let (instruction, word) = &self.symbolic[i as usize];
                Entry::Symbolic(instruction, *word)
            }
            Stored::Loc {
                file,
                line,
                column,
                prologue_end,
            } => Entry::Loc {
                file,
                line,
                column,
                prologue_end,
            },
            Stored::Integer(width, value) => Entry::Integer(width, value),
            Stored::Directive(i) => Entry::Directive(&self.directives[i as usize]),
            Stored::Cfi(i) => Entry::Cfi(&self.cfi[i as usize]),
            Stored::Other(i) => Entry::of(&self.other[i as usize]),
        }
    }
    /// Encoding failures keep their item, to be diagnosed at its position.
    pub(crate) fn push(&mut self, program: Program) {
        let mut run = self.gaps.pop().expect("trailing word count");
        for item in program.items {
            let stored = match item {
                Item::Instruction(i) => match crate::encode_instruction(&i, self.features) {
                    Ok(word) => {
                        self.words.push(word.to_le_bytes());
                        run += 1;
                        continue;
                    }
                    Err(_) => {
                        self.other.push(Item::Instruction(i));
                        Stored::Other(index(self.other.len() - 1))
                    }
                },
                Item::Label(name) => {
                    self.reservations.labels += 1;
                    let (start, len) = self.name(&name);
                    Stored::Label { start, len }
                }
                Item::Branch { link, target } => {
                    self.reservations.branches += 1;
                    let (start, len) = self.name(&target);
                    Stored::Branch { link, start, len }
                }
                Item::Symbolic(s) => {
                    self.reservations.count(Entry::Symbolic(&s, None));
                    // Preserve validation order during layout. A failed
                    // speculative encoding is retried at its statement.
                    let word = crate::encode_instruction(&s.zero_instruction(), self.features).ok();
                    self.symbolic.push((s, word));
                    Stored::Symbolic(index(self.symbolic.len() - 1))
                }
                Item::Directive(Directive::Cfi(cfi)) => {
                    self.reservations.count(Entry::Cfi(&cfi));
                    self.cfi.push(cfi);
                    Stored::Cfi(index(self.cfi.len() - 1))
                }
                Item::Directive(Directive::Loc {
                    file,
                    line,
                    column,
                    prologue_end,
                }) if let Ok(file) = u16::try_from(file) => {
                    self.reservations.rows += 1;
                    Stored::Loc {
                        file,
                        line,
                        column,
                        prologue_end,
                    }
                }
                Item::Directive(Directive::Integer {
                    width: width @ (1 | 2 | 4 | 8),
                    expression:
                        keel_asm_ir::Expression {
                            add: None,
                            subtract: None,
                            constant,
                        },
                    got: false,
                }) if let Ok(value) = i32::try_from(constant) => Stored::Integer(width, value),
                Item::Directive(d) => {
                    self.reservations.count(Entry::Directive(&d));
                    self.directives.push(d);
                    Stored::Directive(index(self.directives.len() - 1))
                }
                item => {
                    self.other.push(item);
                    Stored::Other(index(self.other.len() - 1))
                }
            };
            self.items.push(stored);
            self.gaps.push(std::mem::take(&mut run));
        }
        self.gaps.push(run);
    }
    /// Appends `other` as if its program had been pushed here after this
    /// one's: the same items, words and statement positions.
    ///
    /// # Panics
    /// Panics if `other` was encoded with different features.
    pub(crate) fn append(&mut self, other: Self) {
        assert_eq!(
            self.features, other.features,
            "encoded program feature mismatch"
        );
        let names = index(self.names.len());
        let symbolic = index(self.symbolic.len());
        let directives = index(self.directives.len());
        let cfi = index(self.cfi.len());
        let others = index(self.other.len());
        // The capacity checks of `push` hold for the sum as well.
        index(self.names.len() + other.names.len());
        index(self.symbolic.len() + other.symbolic.len());
        index(self.directives.len() + other.directives.len());
        index(self.cfi.len() + other.cfi.len());
        index(self.other.len() + other.other.len());
        self.items
            .extend(other.items.into_iter().map(|item| match item {
                Stored::Label { start, len } => Stored::Label {
                    start: start + names,
                    len,
                },
                Stored::Branch { link, start, len } => Stored::Branch {
                    link,
                    start: start + names,
                    len,
                },
                Stored::Symbolic(i) => Stored::Symbolic(i + symbolic),
                Stored::Directive(i) => Stored::Directive(i + directives),
                Stored::Cfi(i) => Stored::Cfi(i + cfi),
                Stored::Other(i) => Stored::Other(i + others),
                item @ (Stored::Loc { .. } | Stored::Integer(..)) => item,
            }));
        // The words that end this program run on into the first of `other`.
        let mut gaps = other.gaps.into_iter();
        *self.gaps.last_mut().expect("trailing word count") +=
            gaps.next().expect("leading word count");
        self.gaps.extend(gaps);
        self.words.extend(other.words);
        self.names.push_str(&other.names);
        self.symbolic.extend(other.symbolic);
        self.directives.extend(other.directives);
        self.cfi.extend(other.cfi);
        self.other.extend(other.other);
        let Reservations {
            labels,
            branches,
            frames,
            rows,
            fixups,
        } = other.reservations;
        self.reservations.labels += labels;
        self.reservations.branches += branches;
        self.reservations.frames += frames;
        self.reservations.rows += rows;
        self.reservations.fixups += fixups;
    }
}

pub(super) struct Lines<'a> {
    current: Option<(usize, scanning::Lines<'a>)>,
    items: Items<'a>,
    arena: &'a Bump,
    next_line: usize,
}
impl<'a> Iterator for Lines<'a> {
    type Item = Result<(usize, Entry<'a>), Error>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((base, lines)) = &mut self.current {
                if let Some(result) = lines.next() {
                    return Some(
                        result
                            .map(|(line, text)| (line + *base, Entry::Text(text)))
                            .map_err(|mut e| {
                                e.line += *base;
                                e
                            }),
                    );
                }
                self.current = None;
            }
            let line = self.next_line;
            let item = self.items.next()?;
            match item {
                Entry::Text(text) => {
                    let bytes = text.as_bytes();
                    let endings = memchr::memchr2_iter(b'\r', b'\n', bytes)
                        .filter(|&i| bytes[i] == b'\r' || i == 0 || bytes[i - 1] != b'\r')
                        .count();
                    let unterminated = usize::from(
                        !bytes.is_empty() && !matches!(bytes.last(), Some(b'\r' | b'\n')),
                    );
                    self.next_line = line + endings + unterminated;
                    self.current = Some((line - 1, scanning::Lines::new(text, self.arena)));
                }
                _ => {
                    self.next_line += match item {
                        Entry::Words(words) => words.len(),
                        _ => 1,
                    };
                    return Some(Ok((line, item)));
                }
            }
        }
    }
}

pub(super) fn materialize(
    input: Input<'_>,
    features: crate::TargetFeatures,
) -> Result<String, Error> {
    use fmt::Write;
    use keel_asm_ir::macho::{Symbol, validate_symbol};
    let mut text = String::new();
    for item in input.items() {
        match item {
            Entry::Words(words) => {
                for word in words {
                    writeln!(text, ".long {}", u32::from_le_bytes(*word)).unwrap();
                }
            }
            Entry::Loc {
                file,
                line,
                column,
                prologue_end,
            } => {
                Directive::Loc {
                    file: file.into(),
                    line,
                    column,
                    prologue_end,
                }
                .write_macho_to(&mut text)
                .unwrap();
                text.push('\n');
            }
            Entry::Integer(width, value) => {
                Directive::Integer {
                    width,
                    expression: keel_asm_ir::Expression::constant(value.into()),
                    got: false,
                }
                .write_macho_to(&mut text)
                .unwrap();
                text.push('\n');
            }
            Entry::X86Instruction => {
                return Err(Error::new(0, "x86 instruction in AArch64 program"));
            }
            Entry::Text(s) => {
                text.push_str(s);
                if !s.ends_with('\n') {
                    text.push('\n');
                }
            }
            Entry::Label(s) => {
                validate_symbol(s).map_err(|e| Error::new(0, e))?;
                writeln!(text, "{}:", Symbol(s)).unwrap();
            }
            Entry::Directive(d) => {
                d.validate_macho().map_err(|e| Error::new(0, e))?;
                d.write_macho_to(&mut text).unwrap();
                text.push('\n');
            }
            Entry::Cfi(cfi) => {
                cfi.validate_macho().map_err(|e| Error::new(0, e))?;
                cfi.write_macho_to(&mut text).unwrap();
                text.push('\n');
            }
            Entry::Symbolic(s, word) => {
                s.validate().map_err(|e| Error::new(0, e))?;
                validate_symbol(s.target()).map_err(|e| Error::new(0, e))?;
                if word.is_none() {
                    crate::encode_instruction(&s.zero_instruction(), features)
                        .map_err(|e| Error::new(0, e))?;
                }
                writeln!(text, "{s}").unwrap();
            }
            Entry::Instruction(i) => {
                let word = crate::encode_instruction(i, features).map_err(|e| Error::new(0, e))?;
                writeln!(text, ".long {word}").unwrap();
            }
            Entry::Branch(link, target) => {
                validate_symbol(target).map_err(|e| Error::new(0, e))?;
                writeln!(text, "{} {}", if link { "bl" } else { "b" }, Symbol(target)).unwrap();
            }
        }
    }
    Ok(text)
}
