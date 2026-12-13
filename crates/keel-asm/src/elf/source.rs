//! GNU statement scanning and numeric local names, before instruction parsing.
use crate::{Error, parser::preprocess::Line};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

/// Whose instructions a source holds. They share GNU statements, directives
/// and macros.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum Machine {
    #[default]
    X86,
    Aarch64,
}

/// Preserve physical lines while removing comments and separating statements.
pub(crate) fn statements(source: &str, machine: Machine) -> Result<Vec<Line<'_>>, Error> {
    let bytes = source.as_bytes();
    let newline = |at: usize| 1 + usize::from(bytes[at..].starts_with(b"\r\n"));
    let mut result = Vec::new();
    // The statement is `text` and then the source from `from`.
    let mut text = Cow::Borrowed("");
    let (mut from, mut at) = (0, 0);
    let (mut line, mut start) = (1, 1);
    let (mut quoted, mut escaped) = (false, false);
    while let Some(&c) = bytes.get(at) {
        match c {
            b'\n' | b'\r' => {
                append(&mut text, &source[from..at]);
                push_statement(&mut result, start, std::mem::take(&mut text));
                at += newline(at);
                from = at;
                line += 1;
                start = line;
                continue;
            }
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            _ if quoted => {}
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                append(&mut text, &source[from..at]);
                append(&mut text, " ");
                at += 2;
                while !bytes[at..].starts_with(b"*/") {
                    match bytes.get(at) {
                        None => return Err(Error::new(line, "unterminated block comment")),
                        Some(b'\n' | b'\r') => {
                            at += newline(at);
                            line += 1;
                            if text.trim().is_empty() {
                                start = line;
                            }
                        }
                        Some(_) => at += 1,
                    }
                }
                at += 2;
                from = at;
                continue;
            }
            // In A64 operands, a hash introduces an immediate.
            b'#' if machine == Machine::Aarch64
                && !(text.trim().is_empty() && source[from..at].trim().is_empty()) => {}
            b'#' | b'/' if c == b'#' || bytes.get(at + 1) == Some(&b'/') => {
                append(&mut text, &source[from..at]);
                at = memchr::memchr2(b'\n', b'\r', &bytes[at..]).map_or(bytes.len(), |n| at + n);
                from = at;
                continue;
            }
            b';' => {
                append(&mut text, &source[from..at]);
                push_statement(&mut result, start, std::mem::take(&mut text));
                start = line;
                from = at + 1;
            }
            _ => {}
        }
        at += 1;
    }
    append(&mut text, &source[from..]);
    push_statement(&mut result, start, text);
    Ok(result)
}

/// Add a piece of a statement, without copying the only piece that has text.
fn append<'s>(text: &mut Cow<'s, str>, piece: &'s str) {
    if text.trim().is_empty() {
        *text = Cow::Borrowed(piece);
    } else if !piece.is_empty() {
        text.to_mut().push_str(piece);
    }
}

fn push_statement<'s>(result: &mut Vec<Line<'s>>, line: usize, text: Cow<'s, str>) {
    let mut push = |text| result.push(Line::new(line, text));
    match text {
        Cow::Borrowed(text) => split_labels(text, |part| push(part.into())),
        Cow::Owned(text) => split_labels(&text, |part| push(part.to_owned().into())),
    }
}

// Split leading labels before expansion as well: a GNU macro invocation may
// follow a label, and multiple labels can name the same instruction.
fn split_labels<'s>(text: &'s str, mut push: impl FnMut(&'s str)) {
    let mut rest = text.trim();
    loop {
        let labels = keel_asm_ir::x86::split_inline(rest, ':');
        if labels.len() <= 1
            || (!labels[0].starts_with('"') && labels[0].trim().contains(char::is_whitespace))
        {
            break;
        }
        let prefix = labels[0].len();
        let end = prefix + rest[prefix..].find(':').unwrap() + 1;
        push(&rest[..end]);
        rest = rest[end..].trim();
    }
    push(rest);
}

/// GNU register symbols are lexical operand aliases, not ELF data symbols.
/// Keep their definitions between chunks, just like macro definitions.
#[derive(Default)]
pub(super) struct RegisterAliases {
    names: BTreeMap<String, keel_asm_ir::x86::Register>,
    ordinary: BTreeSet<String>,
    prefix: bool,
}
impl RegisterAliases {
    pub fn new(prefix: bool) -> Self {
        Self {
            prefix,
            ..Self::default()
        }
    }
    pub fn rewrite<'s>(&mut self, source: &'s str) -> Result<Option<Cow<'s, str>>, String> {
        let source = source.trim();
        let (op, args) = source
            .split_once(char::is_whitespace)
            .unwrap_or((source, ""));
        if let Some(label) = source.strip_suffix(':') {
            let name = keel_asm_ir::x86::symbol(label)?;
            self.names.remove(&name);
            self.ordinary.insert(name);
            return Ok(Some(Cow::Borrowed(source)));
        }
        if matches!(
            op,
            ".globl"
                | ".global"
                | ".weak"
                | ".local"
                | ".hidden"
                | ".internal"
                | ".protected"
                | ".type"
                | ".size"
        ) {
            let names = keel_asm_ir::x86::split_inline(args, ',');
            let names = if matches!(op, ".type" | ".size") {
                &names[..names.len().min(1)]
            } else {
                &names
            };
            for name in names {
                if let Ok(name) = keel_asm_ir::x86::symbol(name) {
                    if self.names.contains_key(&name) {
                        return Err("register aliases cannot carry ELF symbol attributes".into());
                    }
                    self.ordinary.insert(name);
                }
            }
        }
        if matches!(op, ".att_syntax" | ".intel_syntax") {
            self.prefix = match args.trim() {
                "prefix" => true,
                "noprefix" => false,
                _ => op == ".att_syntax",
            };
        }
        if matches!(op, ".set" | ".equ")
            && let Some((name, value)) = args.split_once(',')
        {
            let name = keel_asm_ir::x86::symbol(name)?;
            let value = value.trim();
            let target = value
                .strip_prefix('%')
                .or((!self.prefix).then_some(value))
                .and_then(keel_asm_ir::x86::Register::parse)
                .or_else(|| self.names.get(value).copied());
            if let Some(target) = target {
                if self.ordinary.contains(&name) {
                    return Err(
                        "redefining an ordinary symbol as a register alias is unsupported".into(),
                    );
                }
                self.names.insert(name, target);
                return Ok(None);
            }
            self.names.remove(&name);
            self.ordinary.insert(name);
        }
        if op.starts_with('.') || source.ends_with(':') || args.is_empty() || self.names.is_empty()
        {
            return Ok(Some(Cow::Borrowed(source)));
        }
        let mut output = String::with_capacity(source.len());
        output.push_str(op);
        output.push(' ');
        let mut chars = args.char_indices().peekable();
        let mut quoted = false;
        let mut escaped = false;
        let mut previous = None;
        while let Some((start, c)) = chars.next() {
            if escaped {
                output.push(c);
                escaped = false;
            } else if quoted && c == '\\' {
                output.push(c);
                escaped = true;
            } else if c == '"' {
                output.push(c);
                quoted = !quoted;
            } else if !quoted && (c.is_ascii_alphabetic() || matches!(c, '_' | '.' | '$')) {
                let mut end = start + c.len_utf8();
                while let Some((i, next)) = chars.peek() {
                    if !next.is_ascii_alphanumeric() && !matches!(next, '_' | '.' | '$') {
                        break;
                    }
                    end = i + next.len_utf8();
                    chars.next();
                }
                let name = &args[start..end];
                if previous != Some('%')
                    && let Some(target) = self.names.get(name)
                {
                    if self.prefix {
                        output.push('%');
                    }
                    output.push_str(&target.to_string());
                } else {
                    output.push_str(name);
                }
            } else {
                output.push(c);
            }
            previous = Some(c);
        }
        Ok(Some(Cow::Owned(output)))
    }
}

#[derive(Default)]
pub(super) struct Locals {
    counts: BTreeMap<String, usize>,
    forward: Vec<(String, usize, usize)>,
}
impl Locals {
    pub fn finish(&self) -> Result<(), Error> {
        for (number, occurrence, line) in &self.forward {
            if self.counts.get(number).copied().unwrap_or(0) < *occurrence {
                return Err(Error::new(
                    *line,
                    format!("undefined numeric local label `{number}f`"),
                ));
            }
        }
        Ok(())
    }
    pub fn rewrite<'s>(&mut self, source: &'s str, line: usize) -> Result<Cow<'s, str>, Error> {
        // Floating-point data directives accept `0f`/`0d`/`0e` literal prefixes
        // (such as `0f-1.5`) and never reference numeric local labels.
        if let Some((op, _)) = source.trim_start().split_once(char::is_whitespace)
            && (op.eq_ignore_ascii_case(".float")
                || op.eq_ignore_ascii_case(".single")
                || op.eq_ignore_ascii_case(".double"))
        {
            return Ok(Cow::Borrowed(source));
        }
        let mut out = String::new();
        // `out` replaces the source before this position.
        let mut copied = 0;
        let bytes = source.as_bytes();
        let (mut i, mut quoted, mut escaped) = (0, false, false);
        while i < bytes.len() {
            let c = bytes[i];
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if quoted && c == b'\\' {
                escaped = true;
            }
            if c == b'"' {
                quoted = !quoted;
            }
            if !quoted
                && c.is_ascii_digit()
                && (i == 0
                    || !name_byte(bytes[i - 1])
                    || (bytes[i - 1] == b'$' && (i == 1 || !name_byte(bytes[i - 2]))))
            {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let digits = &source[start..i];
                let number = digits.trim_start_matches('0');
                let number = if number.is_empty() { "0" } else { number };
                let tail = &source[i..];
                let definition =
                    tail.trim_start().starts_with(':') && source[..start].trim().is_empty();
                let direction = bytes
                    .get(i)
                    .copied()
                    .filter(|c| matches!(c, b'b' | b'f'))
                    .filter(|_| bytes.get(i + 1).is_none_or(|c| !name_byte(*c)));
                if definition || direction.is_some() {
                    let count = self.counts.entry(number.to_owned()).or_default();
                    let occurrence = if definition {
                        *count += 1;
                        *count
                    } else if direction == Some(b'f') {
                        *count + 1
                    } else if *count == 0 {
                        return Err(Error::new(
                            line,
                            format!("undefined numeric local label `{number}b`"),
                        ));
                    } else {
                        *count
                    };
                    if direction == Some(b'f') {
                        self.forward.push((number.into(), occurrence, line));
                    }
                    // A quoted control character keeps these names disjoint from
                    // ordinary source identifiers. ELF discards .L local names.
                    out.push_str(&source[copied..start]);
                    out.push_str(&format!("\".Lkeel.numeric.\\001{number}.{occurrence}\""));
                    if direction.is_some() {
                        i += 1;
                    }
                    copied = i;
                }
                continue;
            }
            i += 1;
        }
        if copied == 0 {
            return Ok(Cow::Borrowed(source));
        }
        out.push_str(&source[copied..]);
        Ok(Cow::Owned(out))
    }
}
fn name_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"_.$".contains(&c)
}
