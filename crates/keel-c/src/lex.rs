//! Tokens of preprocessed C.
//!
//! The input is the output of a preprocessor (`clang -E`), so there are no
//! directives left except line markers, `# 12 "file.c"`, which say where
//! the following lines came from; they give tokens their locations, and
//! `#pragma pack`, which limits struct member alignment from there on (as
//! Apple's Mach headers do); each token records the limit. Other `#` lines
//! are skipped.

use crate::strings::Strings;
use crate::{Error, Loc};
use keel_ir::fxhash::FxHashMap as HashMap;
use std::collections::VecDeque;
use std::sync::mpsc::Receiver;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Prefix {
    Ordinary,
    Utf8,
    Utf16,
    Utf32,
    Wide,
}

impl Prefix {
    pub fn wide(self) -> bool {
        matches!(self, Self::Utf16 | Self::Utf32 | Self::Wide)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tok<'a> {
    /// Identifiers and keywords alike; the parser tells them apart.
    Ident(&'a str),
    /// An integer constant: its value, and whether it was decimal, which
    /// changes the types it may get.
    Int {
        value: u64,
        decimal: bool,
        unsigned: bool,
        /// 0, 1 (`l`) or 2 (`ll`).
        longs: u8,
    },
    Float {
        value: f64,
        /// `f` suffix: the value is already rounded to `f32`.
        single: bool,
        /// `l` suffix.
        long: bool,
    },
    /// GNU floating imaginary constant, with a positive-zero real component.
    Imaginary {
        value: f64,
        single: bool,
    },
    Char(i64, Prefix),
    /// Encoded code units, without the terminating zero.
    Str {
        bytes: &'a [u8],
        prefix: Prefix,
        /// Numeric escapes above ASCII cannot be transcoded as source UTF-8.
        high_escape: bool,
    },
    Punct(&'static str),
    /// A preprocessing number that is not a valid constant, like the
    /// `10.12.1` in `availability(macos, introduced=10.12.1)`: only an
    /// error if an expression uses it.
    BadNumber(&'a str),
    Eof,
}

#[derive(Clone, Copy, Debug)]
pub struct Token<'a> {
    pub tok: Tok<'a>,
    pub loc: Loc,
    /// The `#pragma pack` alignment limit in force, by index for
    /// [`Lexer::pack_limit`].
    pub pack: u32,
}

#[cfg(test)]
const PUNCTS: [&str; 48] = [
    "...", "<<=", ">>=", "->", "++", "--", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "*=",
    "/=", "%=", "+=", "-=", "&=", "^=", "|=", "##", "[", "]", "(", ")", "{", "}", ".", "&", "*",
    "+", "-", "~", "!", "/", "%", "<", ">", "^", "|", "?", ":", ";", "=", ",", "#",
];

// Longest-match dispatch reads at most three bounded bytes. A punctuation
// token never walks unrelated spellings or calls a general string comparator.
#[inline(always)]
pub(crate) fn punctuation(bytes: &[u8]) -> Option<&'static str> {
    let (a, b, c) = match bytes {
        [a, b, c, ..] => (*a, *b, *c),
        [a, b] => (*a, *b, 0),
        [a] => (*a, 0, 0),
        [] => return None,
    };
    Some(match a {
        b'.' if b == b'.' && c == b'.' => "...",
        b'<' if b == b'<' => {
            if c == b'=' {
                "<<="
            } else {
                "<<"
            }
        }
        b'>' if b == b'>' => {
            if c == b'=' {
                ">>="
            } else {
                ">>"
            }
        }
        b'-' if b == b'>' => "->",
        b'+' if b == b'+' => "++",
        b'-' if b == b'-' => "--",
        b'<' if b == b'=' => "<=",
        b'>' if b == b'=' => ">=",
        b'=' if b == b'=' => "==",
        b'!' if b == b'=' => "!=",
        b'&' if b == b'&' => "&&",
        b'|' if b == b'|' => "||",
        b'*' if b == b'=' => "*=",
        b'/' if b == b'=' => "/=",
        b'%' if b == b'=' => "%=",
        b'+' if b == b'=' => "+=",
        b'-' if b == b'=' => "-=",
        b'&' if b == b'=' => "&=",
        b'^' if b == b'=' => "^=",
        b'|' if b == b'=' => "|=",
        b'#' if b == b'#' => "##",
        b'.' => ".",
        b'&' => "&",
        b'*' => "*",
        b'+' => "+",
        b'-' => "-",
        b'!' => "!",
        b'/' => "/",
        b'%' => "%",
        b'<' => "<",
        b'>' => ">",
        b'^' => "^",
        b'|' => "|",
        b'=' => "=",
        b'#' => "#",
        _ if !SINGLE[a as usize].is_empty() => SINGLE[a as usize],
        _ => return None,
    })
}

const IDENT_START: u8 = 1;
const IDENT_CONTINUE: u8 = 2;
const NUMBER_CONTINUE: u8 = 4;
const NON_ASCII_BYTE: u8 = 8;
const DOLLAR_BYTE: u8 = 16;

// Raw preprocessing keeps non-ASCII bytes together. The parser retains its
// ASCII token boundaries for text supplied by an external preprocessor.
const BYTE_CLASS: [u8; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let b = i as u8;
        table[i] = match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => IDENT_START | IDENT_CONTINUE | NUMBER_CONTINUE,
            b'0'..=b'9' => IDENT_CONTINUE | NUMBER_CONTINUE,
            b'.' => NUMBER_CONTINUE,
            128.. => NON_ASCII_BYTE,
            b'$' => DOLLAR_BYTE,
            _ => 0,
        };
        i += 1;
    }
    table
};

pub(crate) fn pp_identifier_start(byte: u8) -> bool {
    BYTE_CLASS[byte as usize] & (IDENT_START | NON_ASCII_BYTE | DOLLAR_BYTE) != 0
}

#[inline(always)]
pub(crate) fn is_ident_start(byte: u8) -> bool {
    BYTE_CLASS[byte as usize] & (IDENT_START | DOLLAR_BYTE) != 0
}

#[inline(always)]
pub(crate) fn single_punct(byte: u8) -> Option<&'static str> {
    let punct = SINGLE[byte as usize];
    (!punct.is_empty()).then_some(punct)
}

#[inline]
pub(crate) fn identifier_len<const RAW: bool>(bytes: &[u8]) -> usize {
    let mask = const { IDENT_CONTINUE | DOLLAR_BYTE | if RAW { NON_ASCII_BYTE } else { 0 } };
    bytes
        .iter()
        .position(|&b| BYTE_CLASS[b as usize] & mask == 0)
        .unwrap_or(bytes.len())
}

/// `bytes` starts with a digit or a dot followed by a digit.
#[inline]
pub(crate) fn number_len<const NON_ASCII: bool>(bytes: &[u8]) -> usize {
    let mask = const { NUMBER_CONTINUE | if NON_ASCII { NON_ASCII_BYTE } else { 0 } };
    let mut end = 1;
    while let Some(&b) = bytes.get(end) {
        if BYTE_CLASS[b as usize] & mask == 0
            && !(matches!(b, b'+' | b'-') && matches!(bytes[end - 1], b'e' | b'E' | b'p' | b'P'))
        {
            break;
        }
        end += 1;
    }
    end
}

pub(crate) fn block_comment_end(contents: &[u8]) -> Option<usize> {
    static FINDER: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memchr::memmem::Finder::new(b"*/"));
    FINDER.find(contents)
}

#[inline]
pub(crate) fn line_end<const NUL_ENDS_INPUT: bool>(bytes: &[u8]) -> usize {
    let end = if NUL_ENDS_INPUT {
        memchr::memchr2(b'\n', 0, bytes)
    } else {
        memchr::memchr(b'\n', bytes)
    };
    end.unwrap_or(bytes.len())
}

/// What a token's first byte starts.
#[derive(Clone, Copy)]
enum Start {
    Ident,
    /// An identifier, or the prefix of a wide or UTF-8 literal.
    Prefix,
    Digit,
    /// A number if a digit follows, else punctuation.
    Dot,
    Quote,
    /// The end of the input.
    Nul,
    Other,
    Single,
}

const START: [Start; 256] = {
    let mut table = [Start::Other; 256];
    let mut i = 0;
    while i < 256 {
        let c = i as u8;
        table[i] = if matches!(c, b'L' | b'u' | b'U') {
            Start::Prefix
        } else if BYTE_CLASS[i] & (IDENT_START | DOLLAR_BYTE) != 0 {
            Start::Ident
        } else if c.is_ascii_digit() {
            Start::Digit
        } else {
            match c {
                b'.' => Start::Dot,
                b'"' | b'\'' => Start::Quote,
                0 => Start::Nul,
                _ if !SINGLE[i].is_empty() => Start::Single,
                _ => Start::Other,
            }
        };
        i += 1;
    }
    table
};

const SINGLE: [&str; 256] = {
    let mut t = [""; 256];
    t[b'[' as usize] = "[";
    t[b']' as usize] = "]";
    t[b'(' as usize] = "(";
    t[b')' as usize] = ")";
    t[b'{' as usize] = "{";
    t[b'}' as usize] = "}";
    t[b'~' as usize] = "~";
    t[b'?' as usize] = "?";
    t[b':' as usize] = ":";
    t[b';' as usize] = ";";
    t[b',' as usize] = ",";
    t
};
/// Bytes that may start whitespace, a comment or a directive.
const SPACE: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = matches!(
            i as u8,
            b' ' | b'\t' | b'\r' | b'\x0c' | b'\x0b' | b'\n' | b'\\' | b'/' | b'#'
        );
        i += 1;
    }
    table
};

/// Splits all of `src` into tokens. `files` receives the file names line
/// markers mention; a token's `Loc::file` indexes it. The parser instead
/// pulls tokens from a [`Lexer`] as it goes.
#[cfg(test)]
pub fn tokenize<'a>(
    src: &'a str,
    path: &str,
    files: &mut Vec<&'a str>,
    text: &mut Strings<'a>,
) -> Result<Vec<Token<'a>>, Error> {
    let mut lx = Lexer::new(src, path, text);
    let mut out = Vec::new();
    loop {
        let tok = lx.token(text)?;
        let end = tok.tok == Tok::Eof;
        out.push(tok);
        if end {
            *files = lx.files;
            return Ok(out);
        }
    }
}

/// Read a quoted file name, leaving any trailing line-marker flags alone.
/// Most paths have no escapes and can be interned directly.
pub(super) fn line_marker_name(text: &str) -> Option<std::borrow::Cow<'_, str>> {
    let name = text.strip_prefix('"')?;
    let first = memchr::memchr2(b'"', b'\\', name.as_bytes())?;
    if name.as_bytes()[first] == b'"' {
        return Some(name[..first].into());
    }
    let mut decoded = name[..first].to_owned();
    let mut chars = name[first..].chars();
    while let Some(c) = chars.next() {
        decoded.push(match c {
            '"' => return Some(decoded.into()),
            '\\' => match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                c => c,
            },
            c => c,
        });
    }
    None
}

/// Byte span into [`TokenBatch::strings`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Span {
    pub(crate) start: u32,
    pub(crate) len: u32,
}

impl Span {
    #[inline(always)]
    fn slice(self, strings: &str) -> &str {
        let start = self.start as usize;
        &strings[start..start + self.len as usize]
    }
}

/// Preprocessed token ready for direct consumption by [`Lexer`] without
/// formatting to UTF-8 text and re-scanning.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StreamTok {
    Ident(Span),
    Int {
        value: u64,
        decimal: bool,
        unsigned: bool,
        longs: u8,
    },
    Float {
        value: f64,
        single: bool,
        long: bool,
    },
    Imaginary {
        value: f64,
        single: bool,
    },
    Literal(Span),
    Punct(&'static str),
    BadNumber(Span),
    Pragma(Span),
    /// Fallback for rare pragmas whose body embeds a newline and exposes
    /// trailing text after the pragma line.
    RawText(Span),
    InvalidChar(u8),
    Eof,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamToken {
    pub(crate) tok: StreamTok,
    pub(crate) loc: Loc,
}

/// A self-contained batch of preprocessed tokens sent from the preprocessor
/// directly to [`Lexer`].
#[derive(Default)]
pub(crate) struct TokenBatch {
    /// Newly encountered file names in ascending [`Loc::file`] order.
    pub(crate) new_files: Vec<String>,
    /// Contiguous UTF-8 storage for spans referenced by [`Self::tokens`].
    pub(crate) strings: String,
    pub(crate) tokens: Vec<StreamToken>,
}

impl TokenBatch {
    pub(crate) fn with_capacity(tokens: usize) -> Self {
        Self {
            new_files: Vec::new(),
            strings: String::with_capacity(tokens * 4),
            tokens: Vec::with_capacity(tokens),
        }
    }

    #[inline]
    pub(crate) fn push_str(&mut self, text: &str) -> Span {
        let start = u32::try_from(self.strings.len()).expect("token batch string size fits in u32");
        let len = u32::try_from(text.len()).expect("token spelling fits in u32");
        self.strings.push_str(text);
        Span { start, len }
    }
}

struct TokenStream<'a> {
    source: Receiver<TokenBatch>,
    batch: TokenBatch,
    index: usize,
    eof: bool,
    last_loc: Loc,
    /// Queued tokens from a rare multiline pragma fallback.
    fallback: VecDeque<Token<'a>>,
}

struct PackState<'a> {
    /// The `#pragma pack` limit in force, `None` for none.
    pack: Option<u64>,
    /// Labels and limits that `#pragma pack(push, ..)` saved.
    saved: Vec<(&'a str, Option<u64>)>,
    /// Each limit put in force, the first none; tokens index it.
    limits: Vec<Option<u64>>,
}

impl<'a> PackState<'a> {
    fn new() -> Self {
        Self {
            pack: None,
            saved: Vec::new(),
            limits: vec![None],
        }
    }

    #[inline(always)]
    fn current_id(&self) -> u32 {
        self.limits.len() as u32 - 1
    }

    #[inline(always)]
    fn limit(&self, id: u32) -> Option<u64> {
        self.limits[id as usize]
    }

    /// `#pragma pack([push | pop][, label][, limit])`. A malformed one has no
    /// effect, as in Clang.
    fn apply_pragma(&mut self, rest: &str, strings: &mut Strings<'a>) {
        let Some(args) = rest
            .trim_start()
            .strip_prefix("pack")
            .and_then(|rest| rest.trim_start().strip_prefix('('))
            .and_then(|rest| rest.split_once(')'))
        else {
            return;
        };
        let mut args = args.0.split(',').map(str::trim);
        let mut next = args.next().unwrap_or_default();
        let action = matches!(next, "push" | "pop").then(|| {
            let action = next;
            next = args.next().unwrap_or_default();
            action
        });
        let mut label = "";
        if action.is_some() && next.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            label = next;
            next = args.next().unwrap_or_default();
        }
        let limit = if next.is_empty() {
            None
        } else {
            match parse_integer(next) {
                Some(Tok::Int { value: 0, .. }) => Some(None),
                Some(Tok::Int {
                    value: value @ (1 | 2 | 4 | 8 | 16),
                    ..
                }) => Some(Some(value)),
                _ => return,
            }
        };
        if args.next().is_some() {
            return;
        }
        match action {
            Some("push") => self.saved.push((strings.intern(label), self.pack)),
            Some(_) => {
                let saved = if label.is_empty() {
                    self.saved.len().checked_sub(1)
                } else {
                    self.saved.iter().rposition(|(name, _)| *name == label)
                };
                if let Some(index) = saved {
                    self.pack = self.saved[index].1;
                    self.saved.truncate(index);
                }
            }
            None if limit.is_none() => self.pack = None,
            None => {}
        }
        if let Some(limit) = limit {
            self.pack = limit;
        }
        if self.limits.last() != Some(&self.pack) {
            self.limits.push(self.pack);
        }
    }
}

pub struct Lexer<'a> {
    source: &'a str,
    token_stream: Option<TokenStream<'a>>,
    pos: usize,
    line: u32,
    line_start: usize,
    file: u32,
    /// The file names line markers mention; a token's `Loc::file` indexes
    /// it.
    pub files: Vec<&'a str>,
    file_ids: HashMap<&'a str, u32>,
    pack: PackState<'a>,
    /// A string literal's bytes, as they are decoded.
    scratch: Vec<u8>,
    character_types: crate::CharacterTypes,
    wide_char_unsigned: bool,
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str, path: &str, text: &mut Strings<'a>) -> Self {
        let path = text.intern(path);
        let mut file_ids = HashMap::default();
        file_ids.insert(path, 0);
        Lexer {
            source: src,
            token_stream: None,
            pos: 0,
            line: 1,
            line_start: 0,
            file: 0,
            files: vec![path],
            file_ids,
            pack: PackState::new(),
            scratch: Vec::new(),
            character_types: crate::CharacterTypes::default(),
            wide_char_unsigned: false,
        }
    }

    pub(crate) fn with_token_stream(mut self, source: Receiver<TokenBatch>) -> Self {
        debug_assert!(self.source.is_empty());
        self.token_stream = Some(TokenStream {
            source,
            batch: TokenBatch::default(),
            index: 0,
            eof: false,
            last_loc: Loc {
                file: 0,
                line: 1,
                col: 1,
            },
            fallback: VecDeque::new(),
        });
        self
    }

    pub(crate) fn close_input(&mut self) {
        self.token_stream = None;
    }

    #[allow(dead_code)]
    pub fn with_character_types(mut self, character_types: crate::CharacterTypes) -> Self {
        self.character_types = character_types;
        self.wide_char_unsigned = character_types.short_wchar;
        self
    }

    pub(crate) fn with_character_types_for_target(
        mut self,
        character_types: crate::CharacterTypes,
        target: keel_ir::Target,
    ) -> Self {
        let resolved = character_types.resolved_for_target(target);
        self.character_types = resolved;
        self.wide_char_unsigned = resolved.wide_char_unsigned_for_target(target);
        self
    }

    /// The `#pragma pack` limit of a token's `pack`.
    pub fn pack_limit(&self, pack: u32) -> Option<u64> {
        self.pack.limit(pack)
    }

    /// The next token. After `Eof`, `Eof` again.
    pub fn token(&mut self, text: &mut Strings<'a>) -> Result<Token<'a>, Error> {
        if self.token_stream.is_some() {
            return self.next_from_stream(text);
        }
        self.next(text)
    }

    /// Appends at least `n` more tokens to `out`, or fewer ending with
    /// `Eof`; returns whether `Eof` was reached. A batch keeps the lexer's
    /// position in registers from one token to the next.
    pub fn tokens(
        &mut self,
        text: &mut Strings<'a>,
        out: &mut Vec<Token<'a>>,
        n: usize,
    ) -> Result<bool, Error> {
        if self.token_stream.is_some() {
            return self.tokens_from_stream(text, out, n);
        }
        out.reserve(n);
        let mut left = n;
        while left > 0 {
            let tok = self.next(text)?;
            out.push(tok);
            if tok.tok == Tok::Eof {
                return Ok(true);
            }
            left -= 1;
        }
        Ok(false)
    }

    fn tokens_from_stream(
        &mut self,
        text: &mut Strings<'a>,
        out: &mut Vec<Token<'a>>,
        n: usize,
    ) -> Result<bool, Error> {
        out.reserve(n);
        let mut left = n;
        while left > 0 {
            let tok = self.next_from_stream(text)?;
            out.push(tok);
            if tok.tok == Tok::Eof {
                return Ok(true);
            }
            left -= 1;
        }
        Ok(false)
    }

    fn next_from_stream(&mut self, text: &mut Strings<'a>) -> Result<Token<'a>, Error> {
        loop {
            let stream = self.token_stream.as_mut().expect("token stream active");
            if let Some(tok) = stream.fallback.pop_front() {
                return Ok(tok);
            }
            if stream.eof {
                return Ok(Token {
                    tok: Tok::Eof,
                    loc: stream.last_loc,
                    pack: self.pack.current_id(),
                });
            }
            if stream.index >= stream.batch.tokens.len() {
                let Ok(mut next_batch) = stream.source.recv() else {
                    stream.eof = true;
                    return Ok(Token {
                        tok: Tok::Eof,
                        loc: stream.last_loc,
                        pack: self.pack.current_id(),
                    });
                };
                for name in next_batch.new_files.drain(..) {
                    let interned = text.intern(&name);
                    let id = self.files.len() as u32;
                    self.files.push(interned);
                    self.file_ids.entry(interned).or_insert(id);
                }
                stream.batch = next_batch;
                stream.index = 0;
                continue;
            }
            let item = stream.batch.tokens[stream.index];
            stream.index += 1;
            stream.last_loc = item.loc;
            let tok = match item.tok {
                StreamTok::Ident(span) => {
                    Tok::Ident(text.intern(span.slice(&stream.batch.strings)))
                }
                StreamTok::Int {
                    value,
                    decimal,
                    unsigned,
                    longs,
                } => Tok::Int {
                    value,
                    decimal,
                    unsigned,
                    longs,
                },
                StreamTok::Float {
                    value,
                    single,
                    long,
                } => Tok::Float {
                    value,
                    single,
                    long,
                },
                StreamTok::Imaginary { value, single } => Tok::Imaginary { value, single },
                StreamTok::Punct(p) => Tok::Punct(p),
                StreamTok::BadNumber(span) => {
                    Tok::BadNumber(text.intern(span.slice(&stream.batch.strings)))
                }
                StreamTok::Literal(span) => {
                    let raw = span.slice(&stream.batch.strings);
                    let mut scratch = std::mem::take(&mut self.scratch);
                    let decoded = decode_literal(
                        raw,
                        item.loc,
                        self.character_types,
                        self.wide_char_unsigned,
                        &mut scratch,
                        text,
                    );
                    self.scratch = scratch;
                    decoded?
                }
                StreamTok::Pragma(span) => {
                    let rest = span.slice(&stream.batch.strings);
                    self.pack.apply_pragma(rest, text);
                    continue;
                }
                StreamTok::RawText(span) => {
                    let raw = span.slice(&stream.batch.strings).to_owned();
                    self.lex_raw_fallback(&raw, item.loc, text)?;
                    continue;
                }
                StreamTok::InvalidChar(c) => {
                    return Err(Error::new(
                        item.loc,
                        format!("unexpected character `{}`", c as char),
                    ));
                }
                StreamTok::Eof => {
                    stream.eof = true;
                    Tok::Eof
                }
            };
            return Ok(Token {
                tok,
                loc: item.loc,
                pack: self.pack.current_id(),
            });
        }
    }

    #[cold]
    fn lex_raw_fallback(
        &mut self,
        raw: &str,
        loc: Loc,
        text: &mut Strings<'a>,
    ) -> Result<(), Error> {
        let mut sub = Lexer {
            source: "",
            token_stream: None,
            pos: 0,
            line: loc.line,
            line_start: 0,
            file: loc.file,
            files: std::mem::take(&mut self.files),
            file_ids: std::mem::take(&mut self.file_ids),
            pack: std::mem::replace(&mut self.pack, PackState::new()),
            scratch: std::mem::take(&mut self.scratch),
            character_types: self.character_types,
            wide_char_unsigned: self.wide_char_unsigned,
        };
        // Temporarily lex `raw` by interning any borrowed spellings into `text`.
        let arena_raw = text.intern(raw);
        sub.source = arena_raw;
        let mut queued = Vec::new();
        let res = loop {
            match sub.next(text) {
                Ok(t) if t.tok == Tok::Eof => break Ok(()),
                Ok(t) => queued.push(t),
                Err(e) => break Err(e),
            }
        };
        self.files = sub.files;
        self.file_ids = sub.file_ids;
        self.pack = sub.pack;
        self.scratch = sub.scratch;
        res?;
        let stream = self.token_stream.as_mut().expect("token stream active");
        stream.fallback.extend(queued);
        Ok(())
    }

    fn peek(&self, n: usize) -> u8 {
        self.source
            .as_bytes()
            .get(self.pos + n)
            .copied()
            .unwrap_or(0)
    }

    fn loc(&self) -> Loc {
        Loc {
            file: self.file,
            line: self.line,
            col: (self.pos - self.line_start + 1) as u32,
        }
    }

    fn error(&self, message: impl Into<String>) -> Error {
        Error::new(self.loc(), message)
    }

    fn newline(&mut self) {
        self.pos += 1;
        // A #line marker may already name the largest u32 line. Match
        // the preprocessor's conversion of mapped positions to u32.
        self.line = self.line.wrapping_add(1);
        self.line_start = self.pos;
    }

    /// Skips whitespace, comments (in case the preprocessor kept them) and
    /// `#` lines, applying line markers.
    #[inline]
    fn skip_space(&mut self, text: &mut Strings<'a>) -> Result<u8, Error> {
        // Most tokens follow the last directly, after one blank, or at the
        // start of the next line after its indentation.
        let bytes = self.source.as_bytes();
        let mut pos = self.pos;
        if bytes.get(pos) == Some(&b' ') {
            pos += 1;
        }
        if bytes.get(pos) == Some(&b'\n') {
            pos += 1;
            self.line = self.line.wrapping_add(1);
            self.line_start = pos;
            while bytes.get(pos) == Some(&b' ') {
                pos += 1;
            }
        }
        self.pos = pos;
        let c = bytes.get(pos).copied().unwrap_or(0);
        if !SPACE[c as usize] {
            return Ok(c);
        }
        self.skip_space_slow(text)?;
        Ok(self.peek(0))
    }

    #[inline(never)]
    fn skip_space_slow(&mut self, text: &mut Strings<'a>) -> Result<(), Error> {
        loop {
            match self.peek(0) {
                b'\n' => self.newline(),
                b' ' | b'\t' | b'\r' | b'\x0c' | b'\x0b' => {
                    self.pos += 1;
                    while matches!(self.peek(0), b' ' | b'\t' | b'\r' | b'\x0c' | b'\x0b') {
                        self.pos += 1;
                    }
                }
                b'\\' if self.peek(1) == b'\n' => {
                    self.pos += 1;
                    self.newline();
                }
                b'/' if self.peek(1) == b'/' => {
                    self.pos += line_end::<true>(&self.source.as_bytes()[self.pos..]);
                }
                b'/' if self.peek(1) == b'*' => {
                    self.pos += 2;
                    let rest = &self.source.as_bytes()[self.pos..];
                    let end = block_comment_end(rest);
                    let contents = &rest[..end.unwrap_or(rest.len())];
                    let nul = memchr::memchr(0, contents);
                    let consumed = &contents[..nul.unwrap_or(contents.len())];
                    for at in memchr::memchr_iter(b'\n', consumed) {
                        self.line = self.line.wrapping_add(1);
                        self.line_start = self.pos + at + 1;
                    }
                    self.pos += consumed.len();
                    if nul.is_some() || end.is_none() {
                        return Err(self.error("unterminated comment"));
                    }
                    self.pos += 2;
                }
                b'#' if self.source.as_bytes()[self.line_start..self.pos]
                    .iter()
                    .all(|c| c.is_ascii_whitespace()) =>
                {
                    self.directive(text);
                }
                _ => return Ok(()),
            }
        }
    }

    /// A `#` line: a line marker (`# 12 "file.c" 1 3`, or `#line 12
    /// "file.c"`) sets where the next line came from; anything else is
    /// ignored.
    fn directive(&mut self, strings: &mut Strings<'a>) {
        let start = self.pos + 1;
        self.pos += line_end::<true>(&self.source.as_bytes()[self.pos..]);
        let text = &self.source[start..self.pos];
        let text = text.trim_start();
        if let Some(rest) = text.strip_prefix("pragma") {
            self.pack.apply_pragma(rest, strings);
            return;
        }
        let text = text.strip_prefix("line").unwrap_or(text).trim_start();
        let end = text.bytes().take_while(u8::is_ascii_digit).count();
        let Ok(line) = text[..end].parse::<u32>() else {
            return;
        };
        let rest = text[end..].trim_start();
        if let Some(file) = line_marker_name(rest) {
            let name = file.as_ref();
            self.file = if let Some(&id) = self.file_ids.get(name) {
                id
            } else {
                let name = strings.intern(name);
                let id = self.files.len() as u32;
                self.files.push(name);
                self.file_ids.insert(name, id);
                id
            };
        }
        if self.peek(0) == b'\n' {
            self.newline();
        }
        // The marker names the line after it.
        self.line = line;
    }

    #[inline(always)]
    fn next(&mut self, text: &mut Strings<'a>) -> Result<Token<'a>, Error> {
        loop {
            let c = self.skip_space(text)?;
            let loc = self.loc();
            let tok = match START[c as usize] {
                Start::Prefix if matches!(self.peek(1), b'"' | b'\'') => {
                    self.pos += 1;
                    self.quoted(
                        match c {
                            b'u' => Prefix::Utf16,
                            b'U' => Prefix::Utf32,
                            _ => Prefix::Wide,
                        },
                        text,
                    )?
                }
                Start::Prefix if c == b'u' && self.peek(1) == b'8' && self.peek(2) == b'"' => {
                    self.pos += 2;
                    self.quoted(Prefix::Utf8, text)?
                }
                Start::Ident | Start::Prefix => {
                    let start = self.pos;
                    self.pos += identifier_len::<false>(&self.source.as_bytes()[start..]);
                    let spelling = &self.source[start..self.pos];
                    // GNU extension markers have no semantics; skip them before interning.
                    if spelling == "__extension__" {
                        continue;
                    }
                    Tok::Ident(text.intern_source(spelling))
                }
                Start::Digit => self.number(text)?,
                Start::Dot if self.peek(1).is_ascii_digit() => self.number(text)?,
                Start::Quote => self.quoted(Prefix::Ordinary, text)?,
                Start::Nul => Tok::Eof,
                Start::Single => {
                    self.pos += 1;
                    Tok::Punct(SINGLE[c as usize])
                }
                Start::Dot | Start::Other => {
                    let rest = &self.source.as_bytes()[self.pos..];
                    let Some(p) = punctuation(rest) else {
                        return Err(self.error(format!("unexpected character `{}`", c as char)));
                    };
                    self.pos += p.len();
                    Tok::Punct(p)
                }
            };
            let pack = self.pack.current_id();
            return Ok(Token { tok, loc, pack });
        }
    }

    /// A preprocessing number, then its value.
    fn number(&mut self, strings: &mut Strings<'a>) -> Result<Tok<'a>, Error> {
        let start = self.pos;
        self.pos += number_len::<false>(&self.source.as_bytes()[start..]);
        let text = &self.source[start..self.pos];
        // Most constants are short plain decimals, which cannot overflow.
        if text.len() < 20
            && (text.len() == 1 || !text.starts_with('0'))
            && text.bytes().all(|b| b.is_ascii_digit())
        {
            let value = text
                .bytes()
                .fold(0, |v: u64, b| v * 10 + u64::from(b - b'0'));
            return Ok(Tok::Int {
                value,
                decimal: true,
                unsigned: false,
                longs: 0,
            });
        }
        Ok(parse_number(text).unwrap_or_else(|| Tok::BadNumber(strings.intern(text))))
    }

    /// A character constant or string literal, the opening quote next.
    fn quoted(&mut self, prefix: Prefix, text: &mut Strings<'a>) -> Result<Tok<'a>, Error> {
        let loc = self.loc();
        let mut scratch = std::mem::take(&mut self.scratch);
        let decoded = decode_quoted(
            self.source.as_bytes(),
            Some(self.source),
            self.pos,
            loc,
            prefix,
            self.character_types,
            self.wide_char_unsigned,
            &mut scratch,
            text,
        );
        self.scratch = scratch;
        let (tok, next_pos) = decoded?;
        self.pos = next_pos;
        Ok(tok)
    }
}

fn decode_literal<'a>(
    raw: &str,
    loc: Loc,
    character_types: crate::CharacterTypes,
    wide_char_unsigned: bool,
    scratch: &mut Vec<u8>,
    text: &mut Strings<'a>,
) -> Result<Tok<'a>, Error> {
    let bytes = raw.as_bytes();
    let (prefix, quote_offset) = match bytes[0] {
        b'"' | b'\'' => (Prefix::Ordinary, 0),
        b'L' => (Prefix::Wide, 1),
        b'u' if bytes.get(1) == Some(&b'8') => (Prefix::Utf8, 2),
        b'u' => (Prefix::Utf16, 1),
        b'U' => (Prefix::Utf32, 1),
        _ => unreachable!("stream literal starts with prefix or quote"),
    };
    let quote_loc = Loc {
        file: loc.file,
        line: loc.line,
        col: loc.col.wrapping_add(quote_offset as u32),
    };
    let (tok, _) = decode_quoted(
        bytes,
        None,
        quote_offset,
        quote_loc,
        prefix,
        character_types,
        wide_char_unsigned,
        scratch,
        text,
    )?;
    Ok(tok)
}

#[expect(clippy::too_many_arguments, reason = "shared literal decoder")]
fn decode_quoted<'a>(
    input: &[u8],
    borrowed_source: Option<&'a str>,
    start_pos: usize,
    start_loc: Loc,
    prefix: Prefix,
    character_types: crate::CharacterTypes,
    wide_char_unsigned: bool,
    scratch: &mut Vec<u8>,
    text: &mut Strings<'a>,
) -> Result<(Tok<'a>, usize), Error> {
    let peek = |pos: usize, n: usize| input.get(pos + n).copied().unwrap_or(0);
    let error = |pos: usize, message: &str| {
        Error::new(
            Loc {
                file: start_loc.file,
                line: start_loc.line,
                col: start_loc.col.wrapping_add((pos - start_pos) as u32),
            },
            message,
        )
    };
    let mut pos = start_pos;
    let quote = peek(pos, 0);
    pos += 1;
    let string = quote == b'"';
    let wide = prefix.wide();
    let short_wide =
        prefix == Prefix::Utf16 || (prefix == Prefix::Wide && character_types.short_wchar);
    if string && !wide {
        let rest = &input[pos..];
        let n = memchr::memchr3(b'"', b'\\', b'\n', rest).unwrap_or(rest.len());
        if rest.get(n) == Some(&b'"') {
            if let Some(at) = memchr::memchr(0, &rest[..n]) {
                return Err(error(pos + at, "unterminated literal"));
            }
            let start = pos;
            pos += n + 1;
            return Ok((
                Tok::Str {
                    bytes: match borrowed_source {
                        Some(source) => text.bytes_source(&source.as_bytes()[start..start + n]),
                        None => text.bytes(&rest[..n]),
                    },
                    prefix,
                    high_escape: false,
                },
                pos,
            ));
        }
    }
    scratch.clear();
    let mut high_escape = false;
    let (mut count, mut first, mut packed) = (0usize, 0u32, 0u32);
    loop {
        let c = peek(pos, 0);
        let numeric_escape = c == b'\\' && matches!(peek(pos, 1), b'x' | b'0'..=b'7');
        let universal = c == b'\\' && matches!(peek(pos, 1), b'u' | b'U');
        let unit = match c {
            0 | b'\n' => return Err(error(pos, "unterminated literal")),
            c if c == quote => {
                pos += 1;
                break;
            }
            b'\\' => {
                pos += 1;
                decode_escape(input, &mut pos, &error)?
            }
            _ if wide => {
                // Decode only this scalar, never revalidate the remainder
                // of a potentially megabyte-sized translation unit.
                let width = match c {
                    0..=0x7f => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
                let end = (pos + width).min(input.len());
                let slice = std::str::from_utf8(&input[pos..end]).unwrap_or("\u{fffd}");
                let ch = slice.chars().next().unwrap_or('\u{fffd}');
                pos += ch.len_utf8();
                ch as u32
            }
            _ if string => {
                let rest = &input[pos..];
                let end = memchr::memchr3(quote, b'\\', b'\n', rest).unwrap_or(rest.len());
                let span = &rest[..end];
                if let Some(at) = memchr::memchr(0, span) {
                    return Err(error(pos + at, "unterminated literal"));
                }
                scratch.extend_from_slice(span);
                pos += end;
                continue;
            }
            c => {
                pos += 1;
                u32::from(c)
            }
        };
        if string {
            if short_wide {
                if let Ok(unit) = u16::try_from(unit) {
                    scratch.extend_from_slice(&unit.to_le_bytes());
                } else if !numeric_escape && let Some(ch) = char::from_u32(unit) {
                    for unit in ch.encode_utf16(&mut [0; 2]) {
                        scratch.extend_from_slice(&unit.to_le_bytes());
                    }
                } else {
                    return Err(error(pos, "escape exceeds 16 bits"));
                }
            } else if wide {
                scratch.extend_from_slice(&unit.to_le_bytes());
            } else if universal {
                let Some(ch) = char::from_u32(unit) else {
                    return Err(error(pos, "bad universal character name"));
                };
                scratch.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
            } else {
                high_escape |= numeric_escape && unit >= 0x80;
                scratch.push(unit as u8);
            }
        } else {
            first = if count == 0 { unit } else { first };
            count += 1;
            packed = (packed << 8) | (unit & 0xff);
        }
    }
    if string {
        let bytes_ref = text.bytes(scratch);
        return Ok((
            Tok::Str {
                bytes: bytes_ref,
                prefix,
                high_escape,
            },
            pos,
        ));
    }
    let value = match count {
        0 => return Err(error(pos, "empty character constant")),
        1 if !wide => {
            if character_types.plain_char_signed == Some(false) {
                i64::from(first as u8)
            } else {
                i64::from(first as u8 as i8)
            }
        }
        1 if short_wide && first > u32::from(u16::MAX) => {
            return Err(error(pos, "character exceeds 16 bits"));
        }
        1 if prefix == Prefix::Wide && !short_wide && !wide_char_unsigned => {
            i64::from(first as i32)
        }
        1 => i64::from(first),
        _ if short_wide || prefix == Prefix::Utf32 => {
            return Err(error(pos, "wide character literal has multiple characters"));
        }
        _ if prefix == Prefix::Wide && wide_char_unsigned => i64::from(packed),
        _ => i64::from(packed as i32),
    };
    Ok((Tok::Char(value, prefix), pos))
}

/// The escape after a backslash.
fn decode_escape(
    input: &[u8],
    pos: &mut usize,
    error: &impl Fn(usize, &str) -> Error,
) -> Result<u32, Error> {
    let peek = |p: usize| input.get(p).copied().unwrap_or(0);
    let c = peek(*pos);
    *pos += 1;
    Ok(match c {
        b'n' => 10,
        b't' => 9,
        b'r' => 13,
        b'a' => 7,
        b'b' => 8,
        b'f' => 12,
        b'v' => 11,
        b'e' => 27,
        b'0'..=b'7' => {
            let mut v = u32::from(c - b'0');
            for _ in 0..2 {
                match peek(*pos) {
                    d @ b'0'..=b'7' => {
                        v = v * 8 + u32::from(d - b'0');
                        *pos += 1;
                    }
                    _ => break,
                }
            }
            v
        }
        b'x' => {
            let mut v: u32 = 0;
            let mut any = false;
            while let Some(d) = (peek(*pos) as char).to_digit(16) {
                v = v.wrapping_mul(16).wrapping_add(d);
                *pos += 1;
                any = true;
            }
            if !any {
                return Err(error(*pos, "`\\x` needs hex digits"));
            }
            v
        }
        b'u' | b'U' => {
            let n = if c == b'u' { 4 } else { 8 };
            let mut v: u32 = 0;
            for _ in 0..n {
                let d = (peek(*pos) as char)
                    .to_digit(16)
                    .ok_or_else(|| error(*pos, "bad universal character name"))?;
                v = v * 16 + d;
                *pos += 1;
            }
            if char::from_u32(v).is_none() {
                return Err(error(*pos, "bad universal character name"));
            }
            v
        }
        0 => return Err(error(*pos, "unterminated literal")),
        c => u32::from(c),
    })
}

/// The value of an integer or floating constant.
pub(crate) fn parse_number(text: &str) -> Option<Tok<'static>> {
    // GNU accepts i/j before or after f. Deliberately exclude integer and
    // long-double imaginary constants rather than silently narrowing them.
    if text.bytes().any(|b| matches!(b, b'i' | b'I' | b'j' | b'J')) {
        let mut body = text.to_owned();
        let position = body.find(['i', 'I', 'j', 'J'])?;
        if position + 2 < body.len() {
            return None;
        }
        body.remove(position);
        if body.ends_with(['l', 'L']) {
            return None;
        }
        return match parse_number(&body)? {
            Tok::Float { value, single, .. } => Some(Tok::Imaginary { value, single }),
            _ => None,
        };
    }
    let hex = text.starts_with("0x") || text.starts_with("0X");
    let is_float = text.bytes().any(|b| {
        b == b'.'
            || if hex {
                matches!(b, b'p' | b'P')
            } else {
                matches!(b, b'e' | b'E')
            }
    });
    if is_float {
        let (body, single) = match text.as_bytes().last()? {
            b'f' | b'F' => (&text[..text.len() - 1], true),
            b'l' | b'L' => (&text[..text.len() - 1], false),
            _ => (text, false),
        };
        let value = if hex {
            parse_hex_float_precision(&body[2..], single)?
        } else if single {
            f64::from(body.parse::<f32>().ok()?)
        } else {
            body.parse::<f64>().ok()?
        };
        let value = if single && hex {
            f64::from(value as f32)
        } else {
            value
        };
        return Some(Tok::Float {
            value,
            single,
            long: text.ends_with(['l', 'L']),
        });
    }
    parse_integer(text)
}

/// Decode an integer spelling before the caller chooses its C or #if type.
pub(crate) fn parse_integer(text: &str) -> Option<Tok<'static>> {
    let end = text.find(['u', 'U', 'l', 'L']).unwrap_or(text.len());
    let (digits, suffix) = text.split_at(end);
    // Only the at-most-three suffix bytes need folding; numeric tokens never
    // allocate a lowercase copy of the full spelling.
    if suffix.len() > 3 {
        return None;
    }
    let mut folded = [0; 3];
    for (to, from) in folded.iter_mut().zip(suffix.bytes()) {
        *to = from.to_ascii_lowercase();
    }
    let (unsigned, longs) = match &folded[..suffix.len()] {
        b"" => (false, 0),
        b"u" => (true, 0),
        b"l" => (false, 1),
        b"ul" | b"lu" => (true, 1),
        b"ll" => (false, 2),
        b"ull" | b"llu" => (true, 2),
        _ => return None,
    };
    let (radix, body) = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        (16, hex)
    } else if let Some(binary) = digits
        .strip_prefix("0b")
        .or_else(|| digits.strip_prefix("0B"))
    {
        (2, binary)
    } else if digits.len() > 1 && digits.starts_with('0') {
        (8, &digits[1..])
    } else {
        (10, digits)
    };
    let value = u64::from_str_radix(body, radix).ok()?;
    Some(Tok::Int {
        value,
        decimal: radix == 10,
        unsigned,
        longs,
    })
}

/// Decode a hexadecimal significand with guard/sticky bits, then round once
/// directly to the destination IEEE precision, including the subnormal range.
fn parse_hex_float_precision(text: &str, single: bool) -> Option<f64> {
    // C hexadecimal floating constants require a binary exponent, including
    // when the token carries a GNU imaginary suffix.
    let (mantissa, exp) = text.split_once(['p', 'P'])?;
    let exp = exp.parse::<i32>().ok()? as i64;
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    let mut bits: u64 = 0;
    let mut shift = exp;
    let mut lost = false;
    for (i, c) in int.chars().chain(frac.chars()).enumerate() {
        let d = u64::from(c.to_digit(16)?);
        if bits >> 60 == 0 {
            bits = bits * 16 + d;
            if i >= int.len() {
                shift -= 4;
            }
        } else {
            lost |= d != 0;
            if i < int.len() {
                shift += 4;
            }
        }
    }
    if lost {
        bits |= 1;
    }
    if bits == 0 {
        return Some(0.0);
    }
    let (fraction, bias) = if single { (23, 127) } else { (52, 1023) };
    let high = 63 - bits.leading_zeros() as i64;
    let exponent = high + shift;
    if exponent > bias {
        return Some(f64::INFINITY);
    }
    let quantum = (exponent - fraction).max(1 - bias - fraction);
    let discard = quantum - shift;
    let rounded = if discard > 64 {
        0
    } else if discard == 64 {
        u64::from(bits > (1u64 << 63))
    } else if discard > 0 {
        let whole = bits >> discard;
        let remainder = bits & ((1u64 << discard) - 1);
        let half = 1u64 << (discard - 1);
        whole + u64::from(remainder > half || (remainder == half && whole & 1 != 0))
    } else {
        bits << -discard
    };
    if rounded == 0 {
        return Some(0.0);
    }
    let high = 63 - rounded.leading_zeros() as i64;
    let exponent = high + quantum;
    let payload = if exponent > bias {
        ((2 * bias + 1) as u64) << fraction
    } else if exponent < 1 - bias {
        rounded
    } else {
        let significand = if high > fraction {
            rounded >> (high - fraction)
        } else {
            rounded << (fraction - high)
        };
        (((exponent + bias) as u64) << fraction) | (significand & ((1u64 << fraction) - 1))
    };
    Some(if single {
        f64::from(f32::from_bits(payload as u32))
    } else {
        f64::from_bits(payload)
    })
}

#[cfg(test)]
fn parse_hex_float(text: &str) -> Option<f64> {
    parse_hex_float_precision(text, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numeric_spellings_match_the_previous_decoder() {
        for value in [0, 1, 7, 255, 65536, u32::MAX as u64, u64::MAX] {
            for body in [
                format!("{value}"),
                format!("0{value:o}"),
                format!("0x{value:x}"),
                format!("0X{value:X}"),
                format!("0b{value:b}"),
                format!("0B{value:b}"),
            ] {
                for suffix in [
                    "", "U", "l", "LL", "ul", "Lu", "uLL", "LLu", "lL", "UU", "f", "invalid",
                ] {
                    let text = format!("{body}{suffix}");
                    assert_eq!(parse_number(&text), parse_number_reference(&text), "{text}");
                }
            }
        }
        for text in [
            "1.0",
            ".5f",
            "1E20F",
            "1e999L",
            "0x1.fp3",
            "0X1.FP-10L",
            "0x1.1",
            "12_34",
            "0x",
            "1.2.3",
            "0XFF",
            "0x1p0F",
        ] {
            assert_eq!(parse_number(text), parse_number_reference(text), "{text}");
        }
    }

    fn parse_number_reference<'a>(text: &str) -> Option<Tok<'a>> {
        let lower = text.to_ascii_lowercase();
        let hex = lower.starts_with("0x");
        let is_float = if hex {
            lower.contains('.') || lower.contains('p')
        } else {
            lower.contains('.') || lower.contains('e')
        };
        if is_float {
            let (body, single) = if let Some(b) = lower.strip_suffix('f') {
                (b, true)
            } else {
                (lower.strip_suffix('l').unwrap_or(&lower), false)
            };
            let value = if hex {
                parse_hex_float(&body[2..])?
            } else if single {
                f64::from(body.parse::<f32>().ok()?)
            } else {
                body.parse::<f64>().ok()?
            };
            let value = if single && hex {
                f64::from(value as f32)
            } else {
                value
            };
            return Some(Tok::Float {
                value,
                single,
                long: lower.ends_with('l'),
            });
        }
        let digits_end = lower.find(['u', 'l']).unwrap_or(lower.len());
        let (digits, suffix) = lower.split_at(digits_end);
        let (unsigned, longs) = match suffix {
            "" => (false, 0),
            "u" => (true, 0),
            "l" => (false, 1),
            "ul" | "lu" => (true, 1),
            "ll" => (false, 2),
            "ull" | "llu" => (true, 2),
            _ => return None,
        };
        let (radix, body) = if let Some(h) = digits.strip_prefix("0x") {
            (16, h)
        } else if let Some(b) = digits.strip_prefix("0b") {
            (2, b)
        } else if digits.len() > 1 && digits.starts_with('0') {
            (8, &digits[1..])
        } else {
            (10, digits)
        };
        let value = u64::from_str_radix(body, radix).ok()?;
        Some(Tok::Int {
            value,
            decimal: radix == 10,
            unsigned,
            longs,
        })
    }

    #[test]
    fn plain_decimal_tokens_match_the_general_decoder() {
        let text = "0 7 123 1234567890123456789 18446744073709551615 99999999999999999999 0123 00";
        let arena = bumpalo::Bump::new();
        let mut pool = Strings::new(&arena);
        let mut files = Vec::new();
        let tokens = tokenize(text, "numbers.c", &mut files, &mut pool).unwrap();
        for (spelling, token) in text.split(' ').zip(&tokens) {
            let expected = parse_number(spelling).unwrap_or(Tok::BadNumber(spelling));
            assert_eq!(token.tok, expected, "{spelling}");
        }
    }

    #[test]
    fn line_markers_can_name_the_last_line() {
        let arena = bumpalo::Bump::new();
        for separator in ["\n", "/*\n*/", "\t\n"] {
            let text = format!("# 4294967295 \"generated.c\"\nx{separator}y");
            let mut pool = Strings::new(&arena);
            let tokens = tokenize(&text, "test.i", &mut Vec::new(), &mut pool).unwrap();
            assert_eq!(tokens[0].loc.line, u32::MAX);
            assert_eq!(tokens[1].loc.line, 0);
        }
    }

    #[test]
    fn extension_markers_preserve_batch_counts_locations_and_partial_errors() {
        let source = "# 40 \"markers.c\"\n__extension__ int __extension__ x; __extension__suffix \"__extension__\" __extension__";
        for size in [1, 2, 7, 256] {
            let arena = bumpalo::Bump::new();
            let mut strings = Strings::new(&arena);
            let mut lexer = Lexer::new(source, "test.i", &mut strings);
            let mut tokens = Vec::new();
            assert!(!lexer.tokens(&mut strings, &mut tokens, 0).unwrap());
            assert!(tokens.is_empty());
            while !lexer.tokens(&mut strings, &mut tokens, size).unwrap() {}
            let kinds: Vec<_> = tokens.iter().map(|t| t.tok).collect();
            assert_eq!(
                kinds,
                [
                    Tok::Ident("int"),
                    Tok::Ident("x"),
                    Tok::Punct(";"),
                    Tok::Ident("__extension__suffix"),
                    Tok::Str {
                        bytes: b"__extension__",
                        prefix: Prefix::Ordinary,
                        high_escape: false
                    },
                    Tok::Eof,
                ]
            );
            assert_eq!(
                tokens[0].loc,
                Loc {
                    file: 1,
                    line: 40,
                    col: 15
                }
            );
            assert_eq!(lexer.files, ["test.i", "markers.c"]);
        }
        let arena = bumpalo::Bump::new();
        let mut strings = Strings::new(&arena);
        let mut lexer = Lexer::new("__extension__ x @", "bad.i", &mut strings);
        let mut tokens = Vec::new();
        let error = lexer.tokens(&mut strings, &mut tokens, 256).unwrap_err();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].tok, Tok::Ident("x"));
        assert_eq!(error.loc.col, 17);
    }

    #[test]
    fn raw_and_escaped_literal_spellings_share_bytes_in_either_order() {
        for source in [r#""ab" "a\x62" "ab""#, r#""a\x62" "ab" "a\x62""#] {
            let arena = bumpalo::Bump::new();
            let mut strings = Strings::new(&arena);
            let mut files = Vec::new();
            let tokens = tokenize(source, "strings.i", &mut files, &mut strings).unwrap();
            let bytes: Vec<_> = tokens
                .iter()
                .filter_map(|t| match t.tok {
                    Tok::Str {
                        bytes,
                        prefix: Prefix::Ordinary,
                        ..
                    } => Some(bytes),
                    _ => None,
                })
                .collect();
            assert_eq!(bytes.len(), 3);
            assert_eq!(bytes[0], b"ab");
            assert!(bytes.iter().all(|b| std::ptr::eq(*b, bytes[0])));
        }
    }

    #[test]
    fn spellings_and_pack_labels_survive_consumed_batches() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let loc = |line| Loc {
            file: 0,
            line,
            col: 1,
        };
        let mut b1 = TokenBatch::with_capacity(4);
        let first = b1.push_str("first");
        b1.tokens.push(StreamToken {
            tok: StreamTok::Ident(first),
            loc: loc(1),
        });
        sender.send(b1).unwrap();

        let mut b2 = TokenBatch::with_capacity(4);
        let push = b2.push_str("pack(push, saved, 4)");
        let name = b2.push_str("name");
        let val = b2.push_str("\"value\"");
        b2.tokens.push(StreamToken {
            tok: StreamTok::Pragma(push),
            loc: loc(2),
        });
        b2.tokens.push(StreamToken {
            tok: StreamTok::Ident(name),
            loc: loc(3),
        });
        b2.tokens.push(StreamToken {
            tok: StreamTok::Literal(val),
            loc: loc(3),
        });
        sender.send(b2).unwrap();

        let mut b3 = TokenBatch::with_capacity(4);
        let pop = b3.push_str("pack(pop, saved)");
        let name = b3.push_str("name");
        let val = b3.push_str("\"value\"");
        b3.tokens.push(StreamToken {
            tok: StreamTok::Pragma(pop),
            loc: loc(4),
        });
        b3.tokens.push(StreamToken {
            tok: StreamTok::Ident(name),
            loc: loc(5),
        });
        b3.tokens.push(StreamToken {
            tok: StreamTok::Literal(val),
            loc: loc(5),
        });
        sender.send(b3).unwrap();
        drop(sender);

        let arena = bumpalo::Bump::new();
        let mut strings = Strings::new(&arena);
        let mut lexer = Lexer::new("", "chunks.i", &mut strings).with_token_stream(receiver);
        let mut tokens = Vec::new();
        assert!(lexer.tokens(&mut strings, &mut tokens, 8).unwrap());
        lexer.close_input();
        assert_eq!(tokens[0].tok, Tok::Ident("first"));
        assert_eq!(tokens[1].tok, Tok::Ident("name"));
        assert_eq!(
            tokens[2].tok,
            Tok::Str {
                bytes: b"value",
                prefix: Prefix::Ordinary,
                high_escape: false
            }
        );
        assert_eq!(tokens[1].tok, tokens[3].tok);
        assert_eq!(tokens[2].tok, tokens[4].tok);
        assert_eq!(lexer.pack_limit(tokens[1].pack), Some(4));
        assert_eq!(lexer.pack_limit(tokens[3].pack), None);
    }

    #[test]
    fn literals_keep_width_escape_bytes_and_multibyte_scalars() {
        let arena = bumpalo::Bump::new();
        let mut pool = Strings::new(&arena);
        let mut files = Vec::new();
        let tokens = tokenize(
            r#""ab\0cd" "hé" L"λ中𐐀" '\xff' 'ab' L'λ' "h\u00e9""#,
            "literals.c",
            &mut files,
            &mut pool,
        )
        .unwrap();
        assert_eq!(
            tokens[0].tok,
            Tok::Str {
                bytes: b"ab\0cd",
                prefix: Prefix::Ordinary,
                high_escape: false
            }
        );
        assert_eq!(
            tokens[1].tok,
            Tok::Str {
                bytes: "hé".as_bytes(),
                prefix: Prefix::Ordinary,
                high_escape: false
            }
        );
        assert_eq!(tokens[6].tok, tokens[1].tok);
        let wide: Vec<u8> = "λ中𐐀"
            .chars()
            .flat_map(|c| (c as u32).to_le_bytes())
            .collect();
        assert_eq!(
            tokens[2].tok,
            Tok::Str {
                bytes: &wide,
                prefix: Prefix::Wide,
                high_escape: false
            }
        );
        assert_eq!(tokens[3].tok, Tok::Char(-1, Prefix::Ordinary));
        assert_eq!(tokens[4].tok, Tok::Char(0x6162, Prefix::Ordinary));
        assert_eq!(tokens[5].tok, Tok::Char('λ' as i64, Prefix::Wide));
    }

    #[test]
    fn punctuation_longest_match_on_all_spellings_and_boundaries() {
        for a in PUNCTS {
            for b in PUNCTS {
                let text = format!("{a}{b}");
                for end in 0..=text.len() {
                    let input = &text.as_bytes()[..end];
                    let expected = PUNCTS
                        .iter()
                        .find(|p| input.starts_with(p.as_bytes()))
                        .copied();
                    assert_eq!(punctuation(input), expected, "{text:?} at {end}");
                }
            }
        }
        for byte in 0..=255u8 {
            let input = [byte];
            let expected = PUNCTS
                .iter()
                .find(|p| input.starts_with(p.as_bytes()))
                .copied();
            assert_eq!(punctuation(&input), expected);
        }
    }
}
