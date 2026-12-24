//! Which definitions other modules can see and replace: version scripts,
//! dynamic lists, `--exclude-libs` and `-Bsymbolic`.
use super::{Globals, Symbol, Symbolic, Unit};
use crate::fx::Map;
use crate::{ErrorKind, Result, fail_kind};
use object::{SymbolSection, elf};

/// The version index of a definition without a named version.
pub(super) const GLOBAL_VERSION: u16 = elf::VER_NDX_GLOBAL;

/// Names and glob patterns, as version scripts and dynamic lists hold them.
#[derive(Debug, Default)]
struct Patterns {
    exact: Vec<String>,
    globs: Vec<String>,
    /// The pattern `*`, which yields to every other pattern.
    all: bool,
}

impl Patterns {
    fn add(&mut self, token: Token) {
        match token {
            Token::Word(word) if word == "*" => self.all = true,
            Token::Word(word) if word.contains(['*', '?', '[']) => self.globs.push(word),
            Token::Word(name) | Token::Quoted(name) => self.exact.push(name),
        }
    }

    fn is_empty(&self) -> bool {
        !self.all && self.exact.is_empty() && self.globs.is_empty()
    }

    fn matches(&self, name: &str) -> bool {
        self.all
            || self.exact.iter().any(|n| n == name)
            || self
                .globs
                .iter()
                .any(|g| glob(g.as_bytes(), name.as_bytes()))
    }
}

/// A `NAME { global: ...; local: ...; } PARENT;` node.
#[derive(Debug)]
pub(super) struct Node {
    /// Empty for the anonymous node, which only selects what to export.
    pub name: String,
    pub parent: Option<String>,
    global: Patterns,
    local: Patterns,
}

/// The parsed export options.
#[derive(Debug, Default)]
pub(super) struct Policy {
    nodes: Vec<Node>,
    undefined_version: bool,
    /// `--dynamic-list`, when given.
    list: Option<Patterns>,
    /// `--export-dynamic-symbol`.
    symbols: Patterns,
    exclude_libs: Vec<String>,
    symbolic: Symbolic,
}

impl Policy {
    pub fn new(options: &super::Options) -> Result<Self> {
        let nodes = match &options.version_script {
            Some(text) => {
                version_script(text).map_err(|e| invalid(format!("version script: {e}")))?
            }
            None => Vec::new(),
        };
        let mut list = None;
        for text in &options.dynamic_lists {
            dynamic_list(text, list.get_or_insert_default())
                .map_err(|e| invalid(format!("dynamic list: {e}")))?;
        }
        let mut symbols = Patterns::default();
        for pattern in &options.export_dynamic_symbols {
            symbols.add(Token::Word(pattern.clone()));
        }
        Ok(Self {
            nodes,
            undefined_version: !options.no_undefined_version,
            list,
            symbols,
            exclude_libs: options.exclude_libs.clone(),
            symbolic: options.symbolic,
        })
    }

    /// The version nodes to define, in script order. Node `i` has version
    /// index `i + 2`.
    pub fn versions(&self) -> &[Node] {
        match self.nodes.as_slice() {
            [only] if only.name.is_empty() => &[],
            nodes => nodes,
        }
    }

    /// Whether options name any dynamic symbol.
    pub fn selects(&self) -> bool {
        !self.symbols.is_empty() || self.list.is_some()
    }

    /// Whether an option names `name` as a dynamic symbol.
    pub fn exports(&self, name: &str) -> bool {
        self.symbols.matches(name) || self.list.as_ref().is_some_and(|l| l.matches(name))
    }

    /// Whether another module may replace a shared library's exported
    /// definition.
    pub fn preemptible(&self, name: &str, symbol: &Symbol<'_>) -> bool {
        let function = matches!(symbol.info & 15, elf::STT_FUNC | elf::STT_GNU_IFUNC);
        let bound = self.list.is_some()
            || match self.symbolic {
                Symbolic::None => false,
                Symbolic::NonWeakFunctions => function && !symbol.weak(),
                Symbolic::Functions => function,
                Symbolic::All => true,
            };
        !bound || self.exports(name)
    }

    /// Hides the selected definitions that a version script or
    /// `--exclude-libs` makes local. Returns the version index of each one
    /// that a named version exports.
    pub fn apply<'a>(
        &self,
        units: &mut [Unit<'a>],
        globals: &Globals<'a>,
    ) -> Result<Map<&'a str, u16>> {
        let mut versions = Map::default();
        if !self.exclude_libs.is_empty() {
            for (_, (ui, si)) in globals.iter() {
                if self.excluded(&units[ui].name) {
                    hide(units, (ui, si));
                }
            }
        }
        if self.nodes.is_empty() {
            return Ok(versions);
        }
        // Exact names win over globs, a later node's glob over an earlier
        // one's, and `*` matches what is left.
        let mut exact: Map<&str, u16> = Map::default();
        for (index, node) in self.nodes.iter().enumerate() {
            let version = if node.name.is_empty() {
                GLOBAL_VERSION
            } else {
                index as u16 + 2
            };
            for name in &node.global.exact {
                if !self.undefined_version && !globals.contains_key(name.as_str()) {
                    return fail_kind(
                        ErrorKind::UndefinedSymbol,
                        format!("version script assigns a version to undefined symbol `{name}`"),
                    );
                }
                exact.entry(name).or_insert(version);
            }
            for name in &node.local.exact {
                exact.entry(name).or_insert(elf::VER_NDX_LOCAL);
            }
        }
        for (name, key) in globals.iter() {
            let version = exact
                .get(name)
                .copied()
                .or_else(|| {
                    self.pattern_version(|p| {
                        p.globs.iter().any(|g| glob(g.as_bytes(), name.as_bytes()))
                    })
                })
                .or_else(|| self.pattern_version(|p| p.all))
                .unwrap_or(GLOBAL_VERSION);
            match version {
                elf::VER_NDX_LOCAL => hide(units, key),
                GLOBAL_VERSION => {}
                version => {
                    versions.insert(name, version);
                }
            }
        }
        Ok(versions)
    }

    fn pattern_version(&self, matches: impl Fn(&Patterns) -> bool) -> Option<u16> {
        self.nodes.iter().enumerate().rev().find_map(|(i, node)| {
            if matches(&node.global) {
                Some(if node.name.is_empty() {
                    GLOBAL_VERSION
                } else {
                    i as u16 + 2
                })
            } else {
                matches(&node.local).then_some(elf::VER_NDX_LOCAL)
            }
        })
    }

    /// Whether `--exclude-libs` names the archive of the member `unit`.
    fn excluded(&self, unit: &str) -> bool {
        let Some((archive, _)) = unit.strip_suffix(')').and_then(|u| u.rsplit_once('(')) else {
            return false;
        };
        let archive = archive.rsplit('/').next().unwrap_or(archive);
        self.exclude_libs.iter().any(|l| l == "ALL" || l == archive)
    }
}

fn hide(units: &mut [Unit<'_>], (ui, si): (usize, usize)) {
    let symbol = units[ui].symbols.get_mut(&si).expect("selected definition");
    // An absolute or common definition is hidden like any other.
    debug_assert_ne!(symbol.section, SymbolSection::Undefined);
    if !matches!(symbol.other & 3, elf::STV_INTERNAL | elf::STV_HIDDEN) {
        symbol.other = symbol.other & !3 | elf::STV_HIDDEN;
    }
}

fn invalid(message: String) -> crate::Error {
    crate::Error::new(ErrorKind::InvalidOption, message)
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    /// A quoted name, which holds no patterns.
    Quoted(String),
}

impl Token {
    fn is(&self, text: &str) -> bool {
        matches!(self, Self::Word(word) if word == text)
    }
}

fn tokens(text: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        let Some(first) = rest.chars().next() else {
            return Ok(tokens);
        };
        if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").ok_or("unterminated comment")?.1;
        } else if first == '#' {
            rest = rest.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(quoted) = rest.strip_prefix('"') {
            let (name, after) = quoted.split_once('"').ok_or("unterminated string")?;
            tokens.push(Token::Quoted(name.into()));
            rest = after;
        } else {
            let end = if "{};:".contains(first) {
                1
            } else {
                rest.find(|c: char| c.is_whitespace() || "{};:\"#".contains(c))
                    .unwrap_or(rest.len())
            };
            tokens.push(Token::Word(rest[..end].into()));
            rest = &rest[end..];
        }
    }
}

struct Parser(std::iter::Peekable<std::vec::IntoIter<Token>>);

impl Parser {
    fn new(text: &str) -> Result<Self> {
        Ok(Self(tokens(text)?.into_iter().peekable()))
    }

    fn eat(&mut self, text: &str) -> bool {
        self.0.next_if(|t| t.is(text)).is_some()
    }

    fn expect(&mut self, text: &str) -> Result<()> {
        if self.eat(text) {
            return Ok(());
        }
        Err(match self.0.peek() {
            Some(Token::Word(found) | Token::Quoted(found)) => {
                format!("expected `{text}`, found `{found}`")
            }
            None => format!("expected `{text}` at the end"),
        }
        .into())
    }

    fn word(&mut self) -> Result<Token> {
        self.0
            .next_if(|t| !matches!(t, Token::Word(w) if "{};:".contains(w.as_str())))
            .ok_or_else(|| "expected a name".into())
    }

    /// The body of a node after `{`, up to and including `}`.
    fn body(&mut self, global: &mut Patterns, local: &mut Patterns) -> Result<()> {
        let mut in_local = false;
        while !self.eat("}") {
            let token = self.word()?;
            if matches!(&token, Token::Word(w) if w == "global" || w == "local") && self.eat(":") {
                in_local = token.is("local");
                continue;
            }
            let patterns = if in_local { &mut *local } else { &mut *global };
            if token.is("extern") {
                let Token::Quoted(language) = self.word()? else {
                    return Err("expected a quoted language after `extern`".into());
                };
                if language != "C" {
                    return Err(format!(
                        "extern \"{language}\" patterns are unsupported; list mangled names"
                    )
                    .into());
                }
                self.expect("{")?;
                while !self.eat("}") {
                    let token = self.word()?;
                    patterns.add(token);
                    self.end_of_pattern()?;
                }
            } else {
                patterns.add(token);
            }
            self.end_of_pattern()?;
        }
        Ok(())
    }

    /// `;`, which the last pattern of a list may leave out.
    fn end_of_pattern(&mut self) -> Result<()> {
        if self.0.peek().is_some_and(|t| t.is("}")) {
            return Ok(());
        }
        self.expect(";")
    }
}

fn version_script(text: &str) -> Result<Vec<Node>> {
    let mut parser = Parser::new(text)?;
    let mut nodes: Vec<Node> = Vec::new();
    while parser.0.peek().is_some() {
        let name = if parser.0.peek().is_some_and(|t| t.is("{")) {
            String::new()
        } else {
            let (Token::Word(name) | Token::Quoted(name)) = parser.word()?;
            name
        };
        parser.expect("{")?;
        let mut node = Node {
            name,
            parent: None,
            global: Patterns::default(),
            local: Patterns::default(),
        };
        parser.body(&mut node.global, &mut node.local)?;
        if !parser.eat(";") {
            let (Token::Word(parent) | Token::Quoted(parent)) = parser.word()?;
            if !nodes.iter().any(|n| n.name == parent) {
                return Err(format!("version `{parent}` is not defined before its use").into());
            }
            node.parent = Some(parent);
            parser.expect(";")?;
        }
        if nodes.iter().any(|n| n.name == node.name) {
            return Err(format!("version `{}` is defined twice", node.name).into());
        }
        nodes.push(node);
    }
    if nodes.is_empty() {
        return Err("no version nodes".into());
    }
    if nodes.len() > 1 && nodes.iter().any(|n| n.name.is_empty()) {
        return Err("an anonymous version cannot be combined with others".into());
    }
    if nodes.len() > 0x7000 {
        return Err("too many versions".into());
    }
    Ok(nodes)
}

fn dynamic_list(text: &str, patterns: &mut Patterns) -> Result<()> {
    let mut parser = Parser::new(text)?;
    let mut local = Patterns::default();
    parser.expect("{")?;
    parser.body(patterns, &mut local)?;
    parser.expect(";")?;
    if parser.0.peek().is_some() || !local.exact.is_empty() || !local.globs.is_empty() || local.all
    {
        return Err("expected one list of names".into());
    }
    Ok(())
}

/// Matches a shell pattern with `*`, `?`, `[a-z]`, `[!a-z]` and `\`.
fn glob(pattern: &[u8], name: &[u8]) -> bool {
    // The position after the last `*`, and the name position it matches to.
    let mut retry: Option<(usize, usize)> = None;
    let (mut p, mut n) = (0, 0);
    while n < name.len() {
        if pattern.get(p) == Some(&b'*') {
            p += 1;
            retry = Some((p, n));
            continue;
        }
        if let Some(length) = matches_one(&pattern[p..], name[n]) {
            p += length;
            n += 1;
            continue;
        }
        let Some((after, matched)) = &mut retry else {
            return false;
        };
        *matched += 1;
        (p, n) = (*after, *matched);
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

/// The length of the pattern element at the start of `pattern`, if it matches
/// `byte`.
fn matches_one(pattern: &[u8], byte: u8) -> Option<usize> {
    match *pattern.first()? {
        b'?' => Some(1),
        b'\\' if pattern.len() > 1 => (pattern[1] == byte).then_some(2),
        b'[' if let Some(length) = class_length(pattern) => {
            let class = &pattern[1..length - 1];
            let (negated, class) = match class[0] {
                b'!' | b'^' => (true, &class[1..]),
                _ => (false, class),
            };
            let mut found = false;
            let mut i = 0;
            while i < class.len() {
                if class.get(i + 1) == Some(&b'-') && i + 2 < class.len() {
                    found |= (class[i]..=class[i + 2]).contains(&byte);
                    i += 3;
                } else {
                    found |= class[i] == byte;
                    i += 1;
                }
            }
            (found != negated).then_some(length)
        }
        c => (c == byte).then_some(1),
    }
}

/// The length of a `[...]` class, whose first member may be `]`.
fn class_length(pattern: &[u8]) -> Option<usize> {
    let members = 1 + usize::from(matches!(pattern.get(1), Some(b'!' | b'^')));
    let close = pattern
        .get(members + 1..)?
        .iter()
        .position(|&c| c == b']')?;
    Some(members + 1 + close + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match_like_a_shell() {
        for (pattern, yes, no) in [
            ("v1_*", "v1_a", "v2_a"),
            ("*_v?", "a_b_v2", "a_v22"),
            ("a*b*c", "aXbYbZc", "aXbY"),
            ("[a-c]x", "bx", "dx"),
            ("[!a-c]x", "dx", "bx"),
            ("[]]", "]", "["),
            ("a\\*", "a*", "ab"),
            ("*", "", "\0unused"),
        ] {
            assert!(glob(pattern.as_bytes(), yes.as_bytes()), "{pattern} {yes}");
            if pattern != "*" {
                assert!(!glob(pattern.as_bytes(), no.as_bytes()), "{pattern} {no}");
            }
        }
    }

    #[test]
    fn version_scripts_report_what_they_cannot_express() {
        for (text, message) in [
            ("", "no version nodes"),
            ("{ a; }; V1 { b; };", "anonymous version"),
            ("V1 { a; }; V1 { b; };", "defined twice"),
            ("V2 { a; } V1;", "not defined before"),
            ("{ extern \"C++\" { ns::f; }; };", "extern \"C++\""),
            ("{ a; ", "expected a name"),
            ("{ a b; };", "expected `;`"),
            ("/* { a; };", "unterminated comment"),
        ] {
            let error = version_script(text).unwrap_err().to_string();
            assert!(error.contains(message), "{text}: {error}");
        }
    }
}
