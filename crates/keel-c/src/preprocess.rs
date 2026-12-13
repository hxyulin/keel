//! Token-based C preprocessing using Keel's target environment and headers.

use crate::ast::{BinOp, UnOp};
use crate::expr::{BinaryOperator, binary_operator};
use crate::int_const::{self, IntConst, IntTy, Policy, Ub};
use crate::lex::{
    StreamTok, StreamToken, Tok, TokenBatch, block_comment_end, identifier_len, is_ident_start,
    line_end, number_len, parse_number, pp_identifier_start, punctuation, single_punct,
};
use crate::{Diagnostic, Loc};
use bumpalo::{Bump, collections::Vec as BumpVec};
use keel_ir::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, mpsc::SyncSender};

// The two constants are also used for controlled profiling ablations.
const CACHE_HEADERS: bool = true;
/// Target tokens per chunk. Long lines of ordinary source can also split
/// between tokens, while directives and macro invocations stay intact.
const STREAM_CHUNK_TOKENS: usize = 4096;
const EXPANSION_LIMIT: usize = 1_000_000;

#[derive(Clone, Debug, Default)]
pub struct PreprocessOptions {
    /// Searched after the including file's directory, in order.
    pub include_dirs: Vec<PathBuf>,
    /// Explicit system search directories, after -I and before compiler headers.
    pub system_include_dirs: Vec<PathBuf>,
    /// Root of the target's SDK/filesystem. User -I/-isystem paths are not rebased.
    pub sysroot: Option<PathBuf>,
    /// macOS minimum deployment version. `None` means 11.0; the `keel` driver
    /// passes the SDK version when no flag or `MACOSX_DEPLOYMENT_TARGET` sets one.
    pub darwin_deployment: Option<String>,
    /// Definitions/undefinitions applied in order, after predefined macros.
    pub defines: Vec<(String, Option<String>)>,
    pub target: keel_ir::Target,
    /// The x86 features every function has. Only CX16 matters: it defines
    /// `__GCC_HAVE_SYNC_COMPARE_AND_SWAP_16`.
    pub x86_baseline: Option<keel_asm_ir::x86::Features>,
    /// Return the final macro definitions instead of preprocessed source (-dM).
    pub dump_macros: bool,
}

/// GCC and Clang dialect options for raw source preprocessing.
#[derive(Clone, Debug, Default)]
pub struct PreprocessDialect {
    /// Exclude the standard compiler and system header search directories.
    pub no_standard_includes: bool,
    /// Include these files in order, after command-line definitions.
    pub forced_includes: Vec<PathBuf>,
    /// Prefix replacements for names expanded by file-name macros.
    pub macro_prefix_maps: Vec<(String, String)>,
    /// Select the GNU C11 macro environment.
    pub gnu11: bool,
    /// Reject expansions of the three predefined date and time macros.
    pub error_date_time: bool,
    /// Report undefined identifiers used as zero in conditional expressions.
    pub warn_undefined: bool,
    /// Overrides also used by the language parser when compiling this input.
    pub character_types: crate::CharacterTypes,
}

/// A file name. The tokens of one file share it through a thin pointer.
type FileName<'a> = &'a &'a str;

#[derive(Default)]
struct Dependencies {
    seen: HashSet<FileId>,
    paths: Vec<PathBuf>,
}

// The longer alternative must precede its prefix.
const DIGRAPHS: [(&str, &str); 6] = [
    ("%:%:", "##"),
    ("%:", "#"),
    ("<:", "["),
    (":>", "]"),
    ("<%", "{"),
    ("%>", "}"),
];

#[derive(Clone, Copy, Debug)]
struct Token<'a> {
    /// The spelling, with a digraph replaced by the token it stands for.
    text: &'a str,
    file: FileName<'a>,
    line: u32,
    col: u32,
    space: bool,
    /// Whether the source spelled the token as a digraph.
    digraph: bool,
    emission: Emission,
    /// Whether the token named a macro during that macro's own expansion, so
    /// that it never expands.
    no_expand: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Emission {
    Plain,
    Newline,
    UnterminatedLiteral,
}
impl Emission {
    /// Text created during expansion has not passed through the scanner.
    fn of(text: &str) -> Self {
        let bytes = text.as_bytes();
        if matches!(bytes.first(), Some(b'"' | b'\''))
            && after_literal(bytes, 0) != Some(bytes.len())
        {
            Self::UnterminatedLiteral
        } else if text.contains('\n') {
            Self::Newline
        } else {
            Self::Plain
        }
    }
}
const _: () = assert!(std::mem::size_of::<Token<'static>>() == 40);
impl<'a> Token<'a> {
    fn error(&self, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            file: (*self.file).to_string(),
            line: self.line,
            col: self.col,
            message: message.into(),
        }
    }
    fn with_text(&self, arena: &'a Bump, text: impl AsRef<str>) -> Self {
        let mut t = *self;
        let text = text.as_ref();
        t.text = arena.alloc_str(text);
        t.digraph = false;
        t.emission = Emission::of(text);
        t
    }
    /// The source spelling.
    fn spelling(&self) -> &'a str {
        if self.digraph {
            DIGRAPHS
                .iter()
                .find(|(_, text)| *text == self.text)
                .expect("canonical digraph token")
                .0
        } else {
            self.text
        }
    }
}

#[derive(Clone)]
struct Macro<'a> {
    params: Option<&'a [&'a str]>,
    variadic: bool,
    body: &'a [Token<'a>],
    has_paste: bool,
    /// Whether the macro's replacement is being rescanned; see [`Rescan`].
    disabled: Cell<bool>,
}

/// A macro replacement being rescanned. The macro is disabled until the tokens
/// of the replacement are consumed, as in GCC and Clang, so a later scan may
/// expand it again.
#[derive(Copy, Clone)]
struct Rescan<'a> {
    name: &'a str,
    definition: &'a Macro<'a>,
    /// The length of the input's stack below the replacement.
    base: usize,
}

/// Caller-owned immutable header and lexical cache for sequential raw-source TUs.
/// No macros, expanded text, search results, guards or once state survive a call.
/// Disk headers are read again on first inclusion in each TU and compared byte for
/// byte, so edits (even with unchanged timestamps/length) invalidate lexical data.
/// Paths are resolved afresh per TU. Drop or clear the cache to release storage.
#[derive(Debug, Default)]
pub struct PreprocessCache {
    headers: HashMap<(PathBuf, bool), CachedHeader>,
    lexical_hits: usize,
}

#[derive(Debug)]
struct CachedHeader {
    source: Arc<str>,
    spellings: String,
    tokens: Vec<LexicalToken>,
}

#[derive(Debug)]
struct LexicalToken {
    text: Range<usize>,
    digraph: bool,
    emission: Emission,
    space: bool,
    line: u32,
    col: u32,
}

impl PreprocessCache {
    /// Creates an empty cache. Reuse it across calls to `preprocess`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Releases all cached headers and resets the reuse counter.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Number of header scans avoided across translation units.
    pub fn lexical_hits(&self) -> usize {
        self.lexical_hits
    }

    /// Preprocesses a raw-source TU with fresh macro and include state.
    ///
    /// # Errors
    /// Returns the same input, include and macro diagnostics as [`preprocess`].
    /// Included files must remain unchanged during each call, as for `preprocess`.
    pub fn preprocess(
        &mut self,
        src: &str,
        path: &str,
        options: &PreprocessOptions,
    ) -> Result<String, Diagnostic> {
        preprocess_text(src, path, options, Some(self))
    }

    pub(crate) fn preprocess_batches(
        &mut self,
        src: &str,
        path: &str,
        options: &PreprocessOptions,
    ) -> Result<VecDeque<TokenBatch>, Diagnostic> {
        let mut batches = VecDeque::new();
        preprocess_to::<false, true>(
            src,
            path,
            options,
            &PreprocessDialect::default(),
            Some(self),
            STREAM_CHUNK_TOKENS,
            None,
            Some(DirectSink::Collected(&mut batches)),
        )?;
        Ok(batches)
    }
}

impl CachedHeader {
    fn new(source: &str, tokens: &[Token<'_>]) -> Self {
        let mut spellings = String::new();
        let mut save = |text: &str| {
            let start = spellings.len();
            spellings.push_str(text);
            start..spellings.len()
        };
        let tokens = tokens
            .iter()
            .map(|t| LexicalToken {
                text: save(t.text),
                digraph: t.digraph,
                emission: t.emission,
                space: t.space,
                line: t.line,
                col: t.col,
            })
            .collect();
        Self {
            source: Arc::from(source),
            spellings,
            tokens,
        }
    }

    fn restore<'a>(&self, arena: &'a Bump, path: FileName<'a>) -> Box<[Token<'a>]> {
        let text = arena.alloc_str(&self.spellings);
        self.tokens
            .iter()
            .map(|t| Token {
                text: &text[t.text.clone()],
                digraph: t.digraph,
                emission: t.emission,
                space: t.space,
                file: path,
                line: t.line,
                col: t.col,
                no_expand: false,
            })
            .collect()
    }
}

/// Preprocess raw C to text accepted by [`crate::compile`], including line
/// markers and pragmas. With default options this needs no external compiler.
/// Included files and include search directories must remain unchanged until
/// this call completes. Sources and
/// lexical tokens are cached only within this invocation; large stable files
/// can be memory-mapped. The returned text owns its storage independently.
pub fn preprocess(
    src: &str,
    path: &str,
    options: &PreprocessOptions,
) -> Result<String, Diagnostic> {
    preprocess_text(src, path, options, None)
}

fn preprocess_text(
    src: &str,
    path: &str,
    options: &PreprocessOptions,
    cache: Option<&mut PreprocessCache>,
) -> Result<String, Diagnostic> {
    preprocess_inner::<false>(
        src,
        path,
        options,
        &PreprocessDialect::default(),
        cache,
        STREAM_CHUNK_TOKENS,
        None,
    )
    .map(|(text, _)| text)
}

/// Optional outputs from preprocessing one source file.
#[derive(Debug, Default)]
pub struct PreprocessArtifacts {
    /// The source and non-system includes for a Make-style dependency rule.
    pub dependencies: Option<Vec<PathBuf>>,
    pub warnings: Vec<Diagnostic>,
}

/// Preprocess C and collect diagnostics and requested dependencies.
pub fn preprocess_with_artifacts(
    src: &str,
    path: &str,
    options: &PreprocessOptions,
    dialect: &PreprocessDialect,
    cache: Option<&mut PreprocessCache>,
    collect_dependencies: bool,
) -> Result<(String, PreprocessArtifacts), Diagnostic> {
    let mut artifacts = PreprocessArtifacts {
        dependencies: collect_dependencies.then(|| vec![PathBuf::from(path)]),
        warnings: Vec::new(),
    };
    let (text, _) = preprocess_inner::<false>(
        src,
        path,
        options,
        dialect,
        cache,
        STREAM_CHUNK_TOKENS,
        Some(&mut artifacts),
    )?;
    Ok((text, artifacts))
}

/// Counters are collected only by the profiling entry point; the ordinary
/// entry point instantiates TRACK=false so instrumentation compiles away.
#[derive(Clone, Copy, Debug, Default)]
pub struct PreprocessStats {
    pub include_requests: usize,
    pub file_opens: usize,
    pub mapped_files: usize,
    pub source_cache_hits: usize,
    /// Inclusions that processed tokens kept from an earlier inclusion.
    pub token_cache_hits: usize,
    pub scanned_files: usize,
    pub guard_skips: usize,
    pub once_skips: usize,
    pub source_bytes: usize,
    pub arena_bytes: usize,
    /// Scanner, pending input and retained token storage.
    pub token_bytes: usize,
}
#[cfg(feature = "profile")]
pub fn preprocess_with_stats(
    src: &str,
    path: &str,
    options: &PreprocessOptions,
) -> Result<(String, PreprocessStats), Diagnostic> {
    preprocess_inner::<true>(
        src,
        path,
        options,
        &PreprocessDialect::default(),
        None,
        STREAM_CHUNK_TOKENS,
        None,
    )
}
fn preprocess_inner<const TRACK: bool>(
    src: &str,
    path: &str,
    options: &PreprocessOptions,
    dialect: &PreprocessDialect,
    batch_cache: Option<&mut PreprocessCache>,
    stream_chunk: usize,
    artifacts: Option<&mut PreprocessArtifacts>,
) -> Result<(String, PreprocessStats), Diagnostic> {
    preprocess_to::<TRACK, false>(
        src,
        path,
        options,
        dialect,
        batch_cache,
        stream_chunk,
        artifacts,
        None,
    )
}

pub(crate) fn preprocess_token_channel(
    src: &str,
    path: &str,
    options: &PreprocessOptions,
    dialect: &PreprocessDialect,
    sender: SyncSender<TokenBatch>,
) -> Result<Vec<Diagnostic>, Diagnostic> {
    let mut artifacts = PreprocessArtifacts::default();
    preprocess_to::<false, true>(
        src,
        path,
        options,
        dialect,
        None,
        STREAM_CHUNK_TOKENS,
        Some(&mut artifacts),
        Some(DirectSink::Channel(&sender)),
    )?;
    Ok(artifacts.warnings)
}

pub(crate) fn preprocess_token_batches(
    src: &str,
    path: &str,
    options: &PreprocessOptions,
    dialect: &PreprocessDialect,
) -> Result<(VecDeque<TokenBatch>, Vec<Diagnostic>), Diagnostic> {
    let mut artifacts = PreprocessArtifacts::default();
    let mut batches = VecDeque::new();
    preprocess_to::<false, true>(
        src,
        path,
        options,
        dialect,
        None,
        STREAM_CHUNK_TOKENS,
        Some(&mut artifacts),
        Some(DirectSink::Collected(&mut batches)),
    )?;
    Ok((batches, artifacts.warnings))
}

const TOKEN_BATCH_LEN: usize = 2048;

enum DirectSink<'a> {
    Channel(&'a SyncSender<TokenBatch>),
    Collected(&'a mut VecDeque<TokenBatch>),
}

struct TokenBatchWriter<'a> {
    sink: DirectSink<'a>,
    batch: TokenBatch,
    last_file: Option<(FileName<'a>, u32)>,
    file_ids: HashMap<&'a str, u32>,
    next_file_id: u32,
    /// Active `(file_id, line, next_col)` matching text-mode line layout so
    /// DWARF line/column tables and diagnostics are byte-identical to
    /// `preprocess()` + `Lexer::new()`.
    current_line: Option<(u32, u32, u32)>,
    discard: bool,
}

impl<'a> TokenBatchWriter<'a> {
    fn new(sink: DirectSink<'a>, root_path: &'a str) -> Self {
        let mut file_ids = HashMap::default();
        file_ids.insert(root_path, 0);
        Self {
            sink,
            batch: TokenBatch::with_capacity(TOKEN_BATCH_LEN),
            last_file: None,
            file_ids,
            next_file_id: 1,
            current_line: None,
            discard: false,
        }
    }

    #[inline]
    fn end_line(&mut self) {
        self.current_line = None;
    }

    #[inline]
    fn next_col(&mut self, file_id: u32, line: u32, text_len: usize) -> u32 {
        let col = match self.current_line {
            Some((f, l, next)) if f == file_id && l == line => next,
            _ => 1,
        };
        self.current_line = Some((file_id, line, col.wrapping_add(text_len as u32 + 1)));
        col
    }

    #[inline]
    fn file_id(&mut self, file: FileName<'a>) -> u32 {
        if let Some((last, id)) = self.last_file
            && same_file(last, file)
        {
            return id;
        }
        if let Some(&id) = self.file_ids.get(*file) {
            self.last_file = Some((file, id));
            return id;
        }
        let id = self.next_file_id;
        self.next_file_id += 1;
        self.file_ids.insert(*file, id);
        self.last_file = Some((file, id));
        if !self.discard {
            self.batch.new_files.push((*file).to_owned());
        }
        id
    }

    #[inline]
    fn push_item(&mut self, item: StreamToken) {
        self.batch.tokens.push(item);
        if self.batch.tokens.len() >= TOKEN_BATCH_LEN {
            self.flush_batch();
        }
    }

    fn flush_batch(&mut self) {
        if self.batch.tokens.is_empty() && self.batch.new_files.is_empty() {
            return;
        }
        if self.discard {
            self.batch.tokens.clear();
            self.batch.strings.clear();
            self.batch.new_files.clear();
            return;
        }
        let batch = std::mem::replace(&mut self.batch, TokenBatch::with_capacity(TOKEN_BATCH_LEN));
        match &mut self.sink {
            DirectSink::Channel(sender) => {
                self.discard = sender.send(batch).is_err();
            }
            DirectSink::Collected(queue) => {
                queue.push_back(batch);
            }
        }
    }

    fn push_pragma(&mut self, pragma: &str, file: FileName<'a>, line: u32, col: u32) {
        if self.discard {
            return;
        }
        self.end_line();
        let file_id = self.file_id(file);
        self.push_pragma_with_id(
            pragma,
            Loc {
                file: file_id,
                line,
                col,
            },
        );
    }

    fn push_pragma_with_id(&mut self, pragma: &str, loc: Loc) {
        if let Some((first, rest)) = pragma.split_once('\n') {
            let span = self.batch.push_str(first);
            self.push_item(StreamToken {
                tok: StreamTok::Pragma(span),
                loc,
            });
            if !rest.is_empty() {
                let raw_span = self.batch.push_str(rest);
                self.push_item(StreamToken {
                    tok: StreamTok::RawText(raw_span),
                    loc: Loc {
                        file: loc.file,
                        line: loc.line.wrapping_add(1),
                        col: 1,
                    },
                });
            }
        } else {
            let span = self.batch.push_str(pragma);
            self.push_item(StreamToken {
                tok: StreamTok::Pragma(span),
                loc,
            });
        }
    }

    #[inline]
    fn push_token(&mut self, text: &str, file_id: u32, line: u32, emission: Emission) {
        if self.discard || text.is_empty() {
            return;
        }
        let col = self.next_col(file_id, line, text.len());
        let loc = Loc {
            file: file_id,
            line,
            col,
        };
        if emission == Emission::Newline {
            self.end_line();
            if let Some(pragma) = text
                .strip_prefix("\n#pragma ")
                .and_then(|s| s.strip_suffix('\n'))
            {
                self.push_pragma_with_id(pragma, loc);
            } else {
                let span = self.batch.push_str(text);
                self.push_item(StreamToken {
                    tok: StreamTok::RawText(span),
                    loc,
                });
            }
            return;
        }
        if text == "__extension__" {
            return;
        }
        let bytes = text.as_bytes();
        let first = bytes[0];
        if bytes.len() == 1
            && let Some(p) = single_punct(first)
        {
            self.push_item(StreamToken {
                tok: StreamTok::Punct(p),
                loc,
            });
            return;
        }
        if matches!(first, b'"' | b'\'')
            || (matches!(first, b'L' | b'u' | b'U') && matches!(bytes.get(1), Some(b'"' | b'\'')))
            || (first == b'u' && bytes.get(1) == Some(&b'8') && bytes.get(2) == Some(&b'"'))
        {
            let span = self.batch.push_str(text);
            self.push_item(StreamToken {
                tok: StreamTok::Literal(span),
                loc,
            });
            return;
        }
        if first == b'u' && bytes.get(1) == Some(&b'8') && bytes.get(2) == Some(&b'\'') {
            let ident = self.batch.push_str("u8");
            self.push_item(StreamToken {
                tok: StreamTok::Ident(ident),
                loc,
            });
            let lit = self.batch.push_str(&text[2..]);
            self.push_item(StreamToken {
                tok: StreamTok::Literal(lit),
                loc: Loc {
                    file: loc.file,
                    line: loc.line,
                    col: loc.col.wrapping_add(2),
                },
            });
            return;
        }
        if is_ident_start(first) {
            let len = identifier_len::<false>(bytes);
            let span = self.batch.push_str(&text[..len]);
            self.push_item(StreamToken {
                tok: StreamTok::Ident(span),
                loc,
            });
            if len < bytes.len() {
                self.push_item(StreamToken {
                    tok: StreamTok::InvalidChar(bytes[len]),
                    loc: Loc {
                        file: loc.file,
                        line: loc.line,
                        col: loc.col.wrapping_add(len as u32),
                    },
                });
            }
            return;
        }
        if first.is_ascii_digit()
            || (first == b'.' && bytes.get(1).is_some_and(u8::is_ascii_digit))
        {
            let len = number_len::<false>(bytes);
            let num_text = &text[..len];
            let tok = if num_text.len() < 20
                && (num_text.len() == 1 || first != b'0')
                && num_text.bytes().all(|b| b.is_ascii_digit())
            {
                let value = num_text
                    .bytes()
                    .fold(0u64, |v, b| v * 10 + u64::from(b - b'0'));
                StreamTok::Int {
                    value,
                    decimal: true,
                    unsigned: false,
                    longs: 0,
                }
            } else {
                match parse_number(num_text) {
                    Some(Tok::Int {
                        value,
                        decimal,
                        unsigned,
                        longs,
                    }) => StreamTok::Int {
                        value,
                        decimal,
                        unsigned,
                        longs,
                    },
                    Some(Tok::Float {
                        value,
                        single,
                        long,
                    }) => StreamTok::Float {
                        value,
                        single,
                        long,
                    },
                    Some(Tok::Imaginary { value, single }) => {
                        StreamTok::Imaginary { value, single }
                    }
                    _ => StreamTok::BadNumber(self.batch.push_str(num_text)),
                }
            };
            self.push_item(StreamToken { tok, loc });
            if len < bytes.len() {
                self.push_item(StreamToken {
                    tok: StreamTok::InvalidChar(bytes[len]),
                    loc: Loc {
                        file: loc.file,
                        line: loc.line,
                        col: loc.col.wrapping_add(len as u32),
                    },
                });
            }
            return;
        }
        if let Some(p) = punctuation(bytes) {
            if p.len() == bytes.len() {
                self.push_item(StreamToken {
                    tok: StreamTok::Punct(p),
                    loc,
                });
            } else {
                let span = self.batch.push_str(text);
                self.push_item(StreamToken {
                    tok: StreamTok::RawText(span),
                    loc,
                });
            }
            return;
        }
        let tok = if first == 0 {
            StreamTok::Eof
        } else {
            StreamTok::InvalidChar(first)
        };
        self.push_item(StreamToken { tok, loc });
    }
}

#[expect(clippy::too_many_arguments, reason = "shared preprocessor setup")]
fn preprocess_to<const TRACK: bool, const TOKENS: bool>(
    src: &str,
    path: &str,
    options: &PreprocessOptions,
    dialect: &PreprocessDialect,
    batch_cache: Option<&mut PreprocessCache>,
    stream_chunk: usize,
    artifacts: Option<&mut PreprocessArtifacts>,
    direct: Option<DirectSink<'_>>,
) -> Result<(String, PreprocessStats), Diagnostic> {
    if options.target == keel_ir::Target::Wasm32UnknownUnknown && options.sysroot.is_some() {
        return Err(Diagnostic {
            file: path.into(),
            line: 1,
            col: 1,
            message:
                "unsupported target wasm32-unknown-unknown: freestanding C sysroot is unavailable"
                    .into(),
        });
    }
    // Reserve an initial chunk for predefined macros and their tokens.
    let arena = Bump::with_capacity(32 * 1024);
    let sources = typed_arena::Arena::new();
    let token_writer = direct.map(|sink| TokenBatchWriter::new(sink, arena.alloc_str(path)));
    let mut pp = Preprocessor::<TRACK, TOKENS> {
        arena: &arena,
        sources: &sources,
        stats: PreprocessStats::default(),
        batch_cache,
        options,
        dialect,
        stream_chunk,
        in_condition: false,
        // A TU that includes C library headers typically defines 1500 macros.
        macros: HashMap::with_capacity_and_hasher(2048, Default::default()),
        defined: NameFilter::default(),
        buffers: Vec::new(),
        rescans: Vec::new(),
        undefined: HashSet::default(),
        search_dirs: Vec::new(),
        framework_dirs: Vec::new(),
        include_stack: Vec::new(),
        system_header: false,
        dependencies: artifacts
            .as_ref()
            .and_then(|artifacts| artifacts.dependencies.as_ref())
            .map(|_| Dependencies::default()),
        warnings: Vec::new(),
        once: HashSet::default(),
        paths: Vec::new(),
        path_ids: HashMap::default(),
        canonical_paths: HashMap::default(),
        canonical_dirs: HashMap::default(),
        header_cache: HashMap::default(),
        builtin_dir_missing: None,
        file_sources: HashMap::default(),
        included: HashMap::default(),
        chunks: Vec::new(),
        continued: ContinuedLine::default(),
        counter: 0,
        output: String::new(),
        token_writer,
        output_next: None,
    };
    let predefined = arena.alloc_str(
        &crate::predefined::predefined_macros_with_character_types(
            options.target,
            options.darwin_deployment.as_deref(),
            options.x86_baseline,
            dialect.character_types,
        )
        .map_err(|e| pp.error(e))?,
    );
    let mut definition = Vec::new();
    for line in predefined.lines() {
        if dialect.gnu11 && line.starts_with("#define __STRICT_ANSI__ ") {
            continue;
        }
        definition.clear();
        Scanner::new(
            line.strip_prefix("#define ").unwrap(),
            &"<built-in>",
            &arena,
        )
        .fill(&mut definition, usize::MAX, false, &mut pp.continued)?;
        pp.define(&definition)?;
    }
    pp.native_paths();
    for (name, value) in &options.defines {
        if let Some(value) = value {
            let definition = arena.alloc_str(&format!("{name} {value}"));
            pp.define(&scan(definition, &"<command line>", &arena)?)?;
        } else {
            if !ident(name) {
                return Err(pp.error("expected macro name after -U"));
            }
            pp.macros.remove(name.as_str());
            pp.undefined.insert(arena.alloc_str(name));
        }
    }
    let canonical = pp.canonical_path(Path::new(path), false);
    if let Some(deps) = &mut pp.dependencies {
        deps.seen.insert(canonical);
    }
    if !dialect.forced_includes.is_empty() {
        // Forced includes resolve in the working directory first. Retain
        // the main file as the bottom of the include stack.
        pp.include_stack.push((path, None));
        let at = scan("\"-include\"", &"<command line>", &arena)?[0];
        for header in &dialect.forced_includes {
            let header_name = header.to_string_lossy();
            let include = if header.is_file() {
                Some(Include {
                    path: header.clone(),
                    metadata: None,
                    origin: None,
                    contents: None,
                })
            } else {
                pp.find_header(&header_name, false, false)
            }
            .ok_or_else(|| at.error(format!("forced include `{header_name}` not found")))?;
            pp.include_file(include, 1, &at, false)?;
        }
        pp.include_stack.pop();
    }
    pp.file(src, path, canonical, 0, None, false)?;
    if let Some(writer) = &mut pp.token_writer {
        writer.flush_batch();
    }
    if let Some(artifacts) = artifacts {
        if let (Some(paths), Some(dependencies)) =
            (&mut artifacts.dependencies, pp.dependencies.take())
        {
            paths.extend(dependencies.paths);
        }
        artifacts.warnings = std::mem::take(&mut pp.warnings);
    }
    let output = if options.dump_macros {
        pp.macro_dump()
    } else {
        std::mem::take(&mut pp.output)
    };
    if TRACK {
        pp.stats.arena_bytes = arena.allocated_bytes();
    }
    Ok((output, pp.stats))
}

struct Preprocessor<'a, const TRACK: bool, const TOKENS: bool> {
    batch_cache: Option<&'a mut PreprocessCache>,
    stats: PreprocessStats,
    arena: &'a Bump,
    sources: &'a typed_arena::Arena<FileSource>,
    options: &'a PreprocessOptions,
    dialect: &'a PreprocessDialect,
    /// [`STREAM_CHUNK_TOKENS`], or less in tests.
    stream_chunk: usize,
    system_header: bool,
    dependencies: Option<Dependencies>,
    warnings: Vec<Diagnostic>,
    in_condition: bool,
    macros: HashMap<&'a str, &'a Macro<'a>>,
    /// Every name `macros` has held.
    defined: NameFilter,
    /// Empty token buffers that expansions reuse.
    buffers: Vec<Vec<Token<'a>>>,
    /// The replacements being rescanned, innermost last.
    rescans: Vec<Rescan<'a>>,
    undefined: HashSet<&'a str>,
    search_dirs: Vec<PathBuf>,
    framework_dirs: Vec<PathBuf>,
    include_stack: Vec<(&'a str, Option<usize>)>,
    once: HashSet<FileId>,
    /// The canonical path of each file id.
    paths: Vec<PathBuf>,
    path_ids: HashMap<PathBuf, FileId>,
    /// The file id of each path, by the spelling that reached it.
    canonical_paths: HashMap<PathBuf, FileId>,
    canonical_dirs: HashMap<PathBuf, PathBuf>,
    header_cache: HashMap<HeaderContext<'a>, HashMap<String, Option<Include>>>,
    builtin_dir_missing: Option<bool>,
    file_sources: HashMap<(FileId, bool), &'a str>,
    /// Each header processed to its end.
    included: HashMap<(FileId, bool), Included<'a>>,
    /// Token buffers for the chunks of files being processed.
    chunks: Vec<Vec<Token<'a>>>,
    /// Reused between source files and header replays.
    continued: ContinuedLine,
    counter: u64,
    output: String,
    token_writer: Option<TokenBatchWriter<'a>>,
    /// The source file and line that the next `output` line continues, if
    /// known, so short forward gaps need newlines rather than a line marker.
    output_next: Option<(FileName<'a>, u32)>,
}

enum FileSource {
    Read(String),
    Embedded(&'static str),
    Shared(Arc<str>),
    Mapped(memmap2::Mmap),
}
/// A file, by its canonical path; see `Preprocessor::paths`.
type FileId = u32;

/// What later inclusions of a header reuse from its first inclusion.
#[derive(Clone)]
struct Included<'a> {
    /// The macro of the #ifndef / #define / #endif group that starts the
    /// header, if any. Its current state is checked on every inclusion: once
    /// defined, the group's lines are all inactive and need no processing.
    guard: Option<&'a str>,
    /// Whether the guard group is the whole header.
    whole: bool,
    /// The tokens after the guard group, or all of them without a guard;
    /// `None` for a whole guard group, or if they were not kept.
    rest: Option<Rc<Kept<'a>>>,
}

/// A header's tokens kept for later inclusions. A token with empty text
/// stands for the lines of an inactive group, unscanned, at the physical
/// byte offsets `line..col` in the original source.
struct Kept<'a> {
    source: &'a str,
    tokens: Vec<Token<'a>>,
    /// The tokens of the lines of each placeholder scanned so far, by the
    /// placeholder's start.
    scanned: RefCell<HashMap<usize, Rc<[Token<'a>]>>>,
}

/// A set of names that may report a name it does not hold, but never misses
/// one it holds. Few identifiers are macro names, and most of those that are
/// not differ from every macro name in length or first or last byte, so this
/// rules them out without hashing.
struct NameFilter(Box<[u64; 2048]>);
impl Default for NameFilter {
    fn default() -> Self {
        Self(Box::new([0; 2048]))
    }
}
impl NameFilter {
    /// The bit of a non-empty name.
    fn bit(name: &str) -> usize {
        let b = name.as_bytes();
        ((b.len() & 31) << 12)
            | ((usize::from(b[0]) & 63) << 6)
            | (usize::from(b[b.len() - 1]) & 63)
    }
    fn insert(&mut self, name: &str) {
        let bit = Self::bit(name);
        self.0[bit / 64] |= 1 << (bit % 64);
    }
    fn may_contain(&self, name: &str) -> bool {
        let bit = Self::bit(name);
        self.0[bit / 64] & (1 << (bit % 64)) != 0
    }
}

/// Recognizes the guard group that starts a header from the header's
/// non-empty physical lines. An outer #else/#elif rules it out.
struct GuardScan<'a> {
    state: GuardState<'a>,
    depth: usize,
    // Malformed nested conditionals rule out the guard, so skipping a group
    // never hides a diagnostic. Nesting deeper than 32 also rules it out.
    otherwise: [bool; 32],
}
#[derive(Clone, Copy)]
enum GuardState<'a> {
    /// Before the `#ifndef NAME` line.
    Start,
    /// After `#ifndef NAME`, before `#define NAME`.
    Ifndef(&'a str),
    /// Inside the guard group.
    Open(&'a str),
    /// After the group's `#endif`.
    Closed(&'a str),
    /// After a non-empty line following the group.
    Leading(&'a str),
    /// No guard group starts the header.
    Unguarded,
    /// The guard group's conditionals are malformed.
    Malformed,
}
impl<'a> GuardScan<'a> {
    fn new() -> Self {
        Self {
            state: GuardState::Start,
            depth: 0,
            otherwise: [false; 32],
        }
    }
    /// Takes the next non-empty physical line. Returns whether it closes the
    /// guard group.
    fn line(&mut self, line: &[Token<'a>]) -> bool {
        self.state = match self.state {
            GuardState::Start
                if line.len() == 3
                    && line[0].text == "#"
                    && line[1].text == "ifndef"
                    && ident(line[2].text) =>
            {
                GuardState::Ifndef(line[2].text)
            }
            GuardState::Ifndef(guard)
                if line.len() >= 3
                    && line[0].text == "#"
                    && line[1].text == "define"
                    && line[2].text == guard =>
            {
                self.depth = 1;
                GuardState::Open(guard)
            }
            GuardState::Start | GuardState::Ifndef(_) => GuardState::Unguarded,
            GuardState::Open(guard) => self.nested(line, guard),
            GuardState::Closed(guard) => GuardState::Leading(guard),
            state => state,
        };
        matches!(self.state, GuardState::Closed(_))
    }
    fn nested(&mut self, line: &[Token<'a>], guard: &'a str) -> GuardState<'a> {
        if line[0].text != "#" {
            return GuardState::Open(guard);
        }
        match line.get(1).map(|t| t.text) {
            Some("if" | "ifdef" | "ifndef") => {
                if self.depth == self.otherwise.len() {
                    return GuardState::Malformed;
                }
                self.otherwise[self.depth] = false;
                self.depth += 1;
            }
            Some(directive @ ("else" | "elif")) => {
                if self.depth == 1 || self.otherwise[self.depth - 1] {
                    return GuardState::Malformed;
                }
                self.otherwise[self.depth - 1] = directive == "else";
            }
            Some("endif") => {
                self.depth -= 1;
                if self.depth == 0 {
                    return GuardState::Closed(guard);
                }
            }
            _ => {}
        }
        GuardState::Open(guard)
    }
    /// Updates `kept`, the tokens a later inclusion processes, with the
    /// lines of `chunk`. The guard group closed at `closed_at` in `chunk`, if
    /// it did there, and the lines are `was` before it.
    fn keep(
        &self,
        was: GuardState<'a>,
        chunk: &[Token<'a>],
        closed_at: Option<usize>,
        kept: &mut Option<Vec<Token<'a>>>,
    ) {
        let Some(tokens) = kept else {
            return;
        };
        match self.state {
            GuardState::Start | GuardState::Ifndef(_) | GuardState::Unguarded => {
                tokens.extend_from_slice(chunk);
            }
            GuardState::Open(_) | GuardState::Closed(_) => tokens.clear(),
            GuardState::Leading(_) if matches!(was, GuardState::Leading(_)) => {
                tokens.extend_from_slice(chunk);
            }
            GuardState::Leading(_) => {
                tokens.clear();
                tokens.extend_from_slice(&chunk[closed_at.unwrap_or(0)..]);
            }
            GuardState::Malformed => *kept = None,
        }
    }
    /// What later inclusions reuse, given the tokens kept by [`Self::keep`].
    fn included(&self, kept: Option<Kept<'a>>) -> Included<'a> {
        let (guard, whole) = match self.state {
            GuardState::Closed(guard) => (Some(guard), true),
            GuardState::Leading(guard) => (Some(guard), false),
            _ => (None, false),
        };
        Included {
            guard,
            whole,
            rest: kept.filter(|_| !whole).map(Rc::new),
        }
    }
}
impl FileSource {
    fn open(path: &Path, length_hint: Option<u64>) -> std::io::Result<Self> {
        use std::io::Read;
        let file = std::fs::File::open(path)?;
        const MIN_MAP_BYTES: u64 = 64 * 1024;
        let length = match length_hint {
            Some(length) if length < MIN_MAP_BYTES => length,
            _ => {
                let metadata = file.metadata()?;
                if metadata.is_file() && metadata.len() >= MIN_MAP_BYTES {
                    // SAFETY: Included files remain stable during preprocessing, as
                    // documented on preprocess. The owning source arena retains the
                    // mapping until all borrowed tokens and cached &strs are dropped.
                    // COW does not protect against another process truncating a file.
                    let map = unsafe { memmap2::MmapOptions::new().map_copy_read_only(&file) };
                    if let Ok(map) = map {
                        return Ok(Self::Mapped(map));
                    }
                }
                metadata.len()
            }
        };
        let mut text = String::with_capacity(usize::try_from(length).unwrap_or(0));
        // `File::read_to_string` would ask for the size and position again.
        file.take(u64::MAX).read_to_string(&mut text)?;
        Ok(Self::Read(text))
    }
    fn text(&self) -> std::io::Result<&str> {
        match self {
            Self::Read(text) => Ok(text),
            Self::Embedded(text) => Ok(text),
            Self::Shared(text) => Ok(text),
            Self::Mapped(map) => simdutf8::basic::from_utf8(map).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream did not contain valid UTF-8",
                )
            }),
        }
    }
}

/// Whether two file names are equal, testing first whether they are the
/// same pointer, as for the tokens of one file.
fn same_file(a: FileName<'_>, b: FileName<'_>) -> bool {
    std::ptr::eq(a, b) || a == b
}

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    quoted_to(&mut out, s);
    out
}
fn quoted_to(out: &mut String, s: &str) {
    out.push('"');
    escaped_to(out, s);
    out.push('"');
}
fn escaped_to(out: &mut String, s: &str) {
    let mut from = 0;
    for offset in memchr::memchr2_iter(b'\\', b'"', s.as_bytes()) {
        out.push_str(&s[from..offset]);
        out.push('\\');
        out.push(s.as_bytes()[offset] as char);
        from = offset + 1;
    }
    out.push_str(&s[from..]);
}

fn ident(s: &str) -> bool {
    if s.is_ascii() {
        let b = s.as_bytes();
        return b.first().is_some_and(|&c| pp_identifier_start(c))
            && identifier_len::<true>(b) == b.len();
    }
    let mut c = s.chars();
    c.next()
        .is_some_and(|c| c == '_' || c == '$' || c.is_alphabetic())
        && c.all(|c| c == '_' || c == '$' || c.is_alphanumeric())
}

/// Phase 2 removes a backslash and newline, allowing blanks (including CR)
/// between them. Search the original bytes so removal never exposes a new
/// splice on a line that has already been visited.
fn next_splice(bytes: &[u8], mut from: usize) -> Option<Range<usize>> {
    while let Some(offset) = find_byte(b'\\', &bytes[from..]) {
        let start = from + offset;
        let after = start + 1;
        let newline = after + horizontal_space_end(&bytes[after..]);
        if bytes.get(newline) == Some(&b'\n') {
            return Some(start..newline + 1);
        }
        from = after;
    }
    None
}

/// Advances over physical offsets, including the newlines removed by phase 2.
struct Locations<'a> {
    source: &'a [u8],
    cursor: usize,
    line: u32,
    line_start: usize,
}
impl<'a> Locations<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source: source.as_bytes(),
            cursor: 0,
            line: 1,
            line_start: 0,
        }
    }

    /// Only comments, skipped input and continued lines need a separate
    /// search. Ordinary spans count newlines as the scanner consumes them.
    fn advance(&mut self, physical: usize) {
        if self.cursor < physical {
            for newline in memchr::memchr_iter(b'\n', &self.source[self.cursor..physical]) {
                self.line += 1;
                self.line_start = self.cursor + newline + 1;
            }
            self.cursor = physical;
        }
    }
}

// SIMD-backed searches use the portable memchr dispatch and bounded slices.
// Tiny token spans also use its word/scalar paths; no source padding is needed.
fn find_byte(needle: u8, bytes: &[u8]) -> Option<usize> {
    memchr::memchr(needle, bytes)
}
enum LiteralEnd {
    Closed(usize),
    Unterminated,
    EscapedNewline(u8),
}

fn literal_end<const SPAN: bool>(bytes: &[u8], quote: u8, mut pos: usize) -> LiteralEnd {
    while let Some(offset) = bytes
        .get(pos..)
        .and_then(|tail| memchr::memchr3(quote, b'\\', b'\n', tail))
    {
        pos += offset;
        match bytes[pos] {
            end if end == quote => return LiteralEnd::Closed(pos + 1),
            b'\\' => {
                pos += 2;
                if SPAN && pos == bytes.len() && bytes[pos - 1] == b'\n' {
                    return LiteralEnd::EscapedNewline(quote);
                }
            }
            _ => break,
        }
    }
    LiteralEnd::Unterminated
}

fn after_literal(bytes: &[u8], start: usize) -> Option<usize> {
    match literal_end::<false>(bytes, bytes[start], start + 1) {
        LiteralEnd::Closed(end) => Some(end),
        _ => None,
    }
}

fn digraph(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    matches!(bytes.first(), Some(b'%' | b'<' | b':'))
        .then(|| {
            DIGRAPHS
                .into_iter()
                .find(|(raw, _)| bytes.starts_with(raw.as_bytes()))
        })
        .flatten()
}

fn horizontal_space_end(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|&b| b == b'\n' || !b.is_ascii_whitespace())
        .unwrap_or(bytes.len())
}

/// Phase 2 splicing precedes phase 3 comments and preprocessing tokens.
fn scan<'a>(
    src: &'a str,
    file: FileName<'a>,
    arena: &'a Bump,
) -> Result<Vec<Token<'a>>, Diagnostic> {
    let mut scanner = Scanner::new(src, file, arena);
    let mut out = Vec::new();
    scanner.fill(&mut out, usize::MAX, false, &mut ContinuedLine::default())?;
    Ok(out)
}

/// Scans one file incrementally. Ordinary spans end before a continued line,
/// so they can use contiguous byte searches. Comments can cross spans.
struct Scanner<'a> {
    source: &'a str,
    file: FileName<'a>,
    arena: &'a Bump,
    position: ScanPosition<'a>,
    splice: Option<Range<usize>>,
    raw_end: usize,
    max_bytes: usize,
}

struct ScanPosition<'a> {
    locations: Locations<'a>,
    i: usize,
    space: bool,
}

#[derive(Default)]
struct ContinuedLine {
    text: String,
    /// Logical offsets and cumulative physical bytes removed at each one.
    removed: Vec<(usize, usize)>,
}

struct ScanSpan<'a, 's> {
    source: &'a str,
    arena: &'a Bump,
    text: &'s str,
    start: usize,
    removed: &'s [(usize, usize)],
}

struct FillChunk<'a, 'o> {
    out: &'o mut Vec<Token<'a>>,
    file: FileName<'a>,
    min: usize,
    split_conditionals: bool,
    max_bytes: usize,
    line_start: usize,
}

enum FillStop<'a> {
    Chunk(usize),
    Span,
    /// The opener is needed if no later span closes the comment.
    Comment(Token<'a>),
    Literal {
        start: usize,
        quote: u8,
    },
}

impl<'a> ScanSpan<'a, '_> {
    #[inline]
    fn physical<const SPLICED: bool>(&self, i: usize) -> usize {
        if SPLICED {
            let n = self.removed.partition_point(|&(offset, _)| offset <= i);
            self.start + i + n.checked_sub(1).map_or(0, |last| self.removed[last].1)
        } else {
            i
        }
    }

    fn fill<const SPLICED: bool>(
        &self,
        mut i: usize,
        position: &mut ScanPosition<'a>,
        chunk: &mut FillChunk<'a, '_>,
    ) -> Result<FillStop<'a>, Diagnostic> {
        let b = self.text.as_bytes();
        let file = chunk.file;
        let mut space = position.space;
        let locations = &mut position.locations;
        if !SPLICED {
            locations.advance(i);
        }
        // Use a byte budget so the hot loop still has a single end check.
        // The current token, comment or literal always scans to completion.
        let end = if SPLICED {
            b.len()
        } else {
            b.len().min(i.saturating_add(chunk.max_bytes))
        };
        while i < end {
            let first = b[i];
            // Whitespace needs no token location. Advance the cursor once for the
            // entire span; physical newlines remain explicit preprocessing tokens.
            if first != b'\n' && first.is_ascii_whitespace() {
                i += 1 + horizontal_space_end(&b[i + 1..]);
                space = true;
                continue;
            }
            let start = i;
            let physical = self.physical::<SPLICED>(i);
            if SPLICED {
                locations.advance(physical);
            }
            let line = locations.line;
            let col = (physical - locations.line_start + 1) as u32;
            let token = |text: &'a str, space| Token {
                text,
                space,
                digraph: false,
                no_expand: false,
                emission: Emission::Plain,
                file,
                line,
                col,
            };
            if first == b'\n' {
                chunk.out.push(Token {
                    emission: Emission::Newline,
                    ..token("\n", true)
                });
                i += 1;
                space = true;
                if !SPLICED {
                    locations.line += 1;
                    locations.line_start = i;
                    locations.cursor = i;
                }
                if chunk.out.len() >= chunk.min
                    || (chunk.split_conditionals && conditional(&chunk.out[chunk.line_start..]))
                {
                    position.i = self.physical::<SPLICED>(i);
                    position.space = space;
                    return Ok(FillStop::Chunk(chunk.out.len()));
                }
                chunk.line_start = chunk.out.len();
                continue;
            }
            if first == b'/' {
                match b.get(i + 1) {
                    Some(b'/') => {
                        i += line_end::<false>(&b[i..]);
                        space = true;
                        continue;
                    }
                    Some(b'*') => {
                        // A comment is one space, even if it spans lines: it
                        // ends neither a directive nor a line of text.
                        let content = i + 2;
                        let Some(end) = block_comment_end(&b[content..]) else {
                            position.i = self.physical::<SPLICED>(b.len());
                            position.space = true;
                            return Ok(FillStop::Comment(token("", false)));
                        };
                        i = content + end + 2;
                        if !SPLICED {
                            locations.cursor = content;
                            locations.advance(i);
                        }
                        space = true;
                        continue;
                    }
                    _ => {}
                }
            }
            let quote = match first {
                b'"' | b'\'' => Some(i),
                b'u' if b.get(i + 1) == Some(&b'8')
                    && matches!(b.get(i + 2), Some(b'"' | b'\'')) =>
                {
                    Some(i + 2)
                }
                b'L' | b'u' | b'U' if matches!(b.get(i + 1), Some(b'"' | b'\'')) => Some(i + 1),
                _ => None,
            };
            let mut normalized = None;
            let mut emission = Emission::Plain;
            let literal = quote.map(|q| literal_end::<SPLICED>(b, b[q], q + 1));
            if let Some(LiteralEnd::EscapedNewline(quote)) = literal
                && self.physical::<SPLICED>(b.len()) < self.source.len()
            {
                position.space = space;
                return Ok(FillStop::Literal { start, quote });
            }
            if let Some(LiteralEnd::Closed(end)) = literal {
                i = end;
            } else if quote == Some(i) {
                // Directives and inactive groups can contain unmatched quotes.
                // Emit the error only if this token reaches program text.
                emission = Emission::UnterminatedLiteral;
                i += b[i..i + line_end::<false>(&b[i..])].trim_ascii_end().len();
            } else if first.is_ascii_digit()
                || (first == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
            {
                i += number_len::<true>(&b[i..]);
            } else if pp_identifier_start(first) {
                i += 1 + identifier_len::<true>(&b[i + 1..]);
            } else if matches!(
                first,
                b'[' | b']' | b'(' | b')' | b'{' | b'}' | b'~' | b'?' | b';' | b','
            ) {
                i += 1;
            } else if first == b'<'
                && header_position(&chunk.out[chunk.line_start..])
                && let Some(end) = memchr::memchr2(b'>', b'\n', &b[i + 1..])
                && b[i + 1 + end] == b'>'
            {
                // A literal header is one preprocessing token. Commas, spaces
                // and macro names inside it are part of the file name.
                i += end + 2;
            } else if let Some((raw, canonical)) = digraph(&b[i..]) {
                i += raw.len();
                normalized = Some(canonical);
            } else {
                i += punctuation(&b[i..]).map_or(1, str::len);
            }
            let raw = if SPLICED {
                let physical_start = self.physical::<true>(start);
                let physical_end = self.physical::<true>(i - 1) + 1;
                if physical_end - physical_start == i - start {
                    self.source.get(physical_start..physical_end)
                } else {
                    self.text.get(start..i).map(|s| &*self.arena.alloc_str(s))
                }
            } else {
                self.source.get(start..i)
            }
            .ok_or_else(|| token("", false).error("invalid UTF-8 token"))?;
            let mut t = token(normalized.unwrap_or(raw), space);
            t.digraph = normalized.is_some();
            t.emission = emission;
            chunk.out.push(t);
            space = false;
        }
        position.i = self.physical::<SPLICED>(i);
        position.space = space;
        if !SPLICED {
            locations.cursor = i;
        }
        if i < b.len()
            && chunk.out.len() - chunk.line_start >= chunk.min.max(2)
            && chunk.out[chunk.line_start].text != "#"
        {
            return Ok(FillStop::Chunk(chunk.line_start));
        }
        Ok(FillStop::Span)
    }
}

impl<'a> Scanner<'a> {
    fn new(source: &'a str, file: FileName<'a>, arena: &'a Bump) -> Self {
        Self::at(source, file, arena, 0, false, Locations::new(source))
    }

    fn at(
        source: &'a str,
        file: FileName<'a>,
        arena: &'a Bump,
        i: usize,
        space: bool,
        locations: Locations<'a>,
    ) -> Self {
        let mut scanner = Self {
            source,
            file,
            arena,
            position: ScanPosition {
                locations,
                i,
                space,
            },
            splice: next_splice(source.as_bytes(), i),
            raw_end: 0,
            max_bytes: usize::MAX,
        };
        scanner.set_raw_end(i);
        scanner
    }

    /// Ordinary spans end after the newline before the next splice. A
    /// cursor inside a continued line has an empty ordinary span.
    fn set_raw_end(&mut self, from: usize) {
        self.raw_end = self.splice.as_ref().map_or(self.source.len(), |splice| {
            let prefix = &self.source.as_bytes()[from..splice.start];
            from + memchr::memrchr(b'\n', prefix).map_or(0, |n| n + 1)
        });
    }

    /// Returns the end of the last complete line in the chunk, or None
    /// at EOF. Incomplete lines can occur only in ordinary program text.
    fn fill(
        &mut self,
        out: &mut Vec<Token<'a>>,
        min: usize,
        split_conditionals: bool,
        continued: &mut ContinuedLine,
    ) -> Result<Option<usize>, Diagnostic> {
        let line_start = if split_conditionals { 0 } else { out.len() };
        let max_bytes = if split_conditionals {
            self.max_bytes
        } else {
            usize::MAX
        };
        let mut chunk = FillChunk {
            max_bytes,
            out,
            file: self.file,
            min,
            split_conditionals,
            line_start,
        };
        while self.position.i < self.source.len() {
            let stop = if self.position.i < self.raw_end {
                let span = ScanSpan {
                    text: &self.source[..self.raw_end],
                    source: self.source,
                    arena: self.arena,
                    start: 0,
                    removed: &[],
                };
                span.fill::<false>(self.position.i, &mut self.position, &mut chunk)?
            } else {
                self.fill_continued(&mut chunk, continued)?
            };
            match stop {
                FillStop::Chunk(end) => return Ok(Some(end)),
                FillStop::Span => {}
                FillStop::Literal { .. } => {
                    unreachable!("continued literals are handled within their span")
                }
                FillStop::Comment(opener) => {
                    if !self.finish_comment() {
                        return Err(opener.error("unterminated comment"));
                    }
                }
            }
        }
        Ok(None)
    }

    #[cold]
    fn fill_continued(
        &mut self,
        chunk: &mut FillChunk<'a, '_>,
        continued: &mut ContinuedLine,
    ) -> Result<FillStop<'a>, Diagnostic> {
        let start = self.position.i;
        continued.text.clear();
        continued.removed.clear();
        let mut end = self.append_continued_line(start, start, continued);
        let mut offset = 0;
        loop {
            let span = ScanSpan {
                source: self.source,
                arena: self.arena,
                text: &continued.text,
                start,
                removed: &continued.removed,
            };
            let stop = span.fill::<true>(offset, &mut self.position, chunk)?;
            let FillStop::Literal {
                start: token,
                quote,
            } = stop
            else {
                if self.position.i < end {
                    // A literal with a surviving escaped newline was still
                    // unterminated, so scanning may stop before its lookahead.
                    self.splice = next_splice(self.source.as_bytes(), self.position.i);
                }
                self.set_raw_end(self.position.i);
                return Ok(stop);
            };
            // Only an actual escape in a literal can join surviving logical
            // lines. Look at each added line once before rescanning the token.
            offset = token;
            loop {
                let previous = continued.text.len();
                end = self.append_continued_line(start, end, continued);
                if !matches!(
                    literal_end::<true>(&continued.text.as_bytes()[previous..], quote, 0),
                    LiteralEnd::EscapedNewline(_)
                ) {
                    break;
                }
            }
        }
    }

    fn append_continued_line(
        &mut self,
        start: usize,
        mut from: usize,
        continued: &mut ContinuedLine,
    ) -> usize {
        let source = self.source;
        // A splice starts and ends at ASCII bytes. The remaining fragments
        // can be concatenated as UTF-8 without revalidating the buffer.
        loop {
            let next = self.splice.as_ref().map_or(source.len(), |r| r.start);
            let fragment = &source[from..next];
            if let Some(newline) = find_byte(b'\n', fragment.as_bytes()) {
                continued.text.push_str(&fragment[..=newline]);
                return from + newline + 1;
            }
            continued.text.push_str(fragment);
            let Some(splice) = self.splice.take() else {
                return next;
            };
            from = splice.end;
            let logical = continued.text.len();
            continued.removed.push((logical, from - start - logical));
            self.splice = next_splice(source.as_bytes(), from);
        }
    }

    /// Continues searching a block comment after a span that ended at a
    /// newline. A closing delimiter can straddle one or more splices.
    #[cold]
    fn finish_comment(&mut self) -> bool {
        let mut i = self.position.i;
        let mut star = false;
        loop {
            let next = self.splice.as_ref().map_or(self.source.len(), |r| r.start);
            let bytes = &self.source.as_bytes()[i..next];
            let end = if star && bytes.first() == Some(&b'/') {
                Some(i + 1)
            } else {
                block_comment_end(bytes).map(|n| i + n + 2)
            };
            if let Some(end) = end {
                self.position.i = end;
                self.set_raw_end(end);
                return true;
            }
            if let Some(&last) = bytes.last() {
                star = last == b'*';
            }
            let Some(splice) = self.splice.take() else {
                return false;
            };
            i = splice.end;
            self.splice = next_splice(self.source.as_bytes(), i);
        }
    }

    /// Skips an inactive group up to a directive that may end it. Nested
    /// conditionals are scanned and kept. With `lazy`, placeholders stand
    /// for skipped lines so a later inclusion can scan them if needed.
    fn skip(
        &mut self,
        out: &mut Vec<Token<'a>>,
        lazy: bool,
        continued: &mut ContinuedLine,
    ) -> Result<Option<usize>, Diagnostic> {
        let lazy = lazy && u32::try_from(self.source.len()).is_ok();
        let mut from = self.position.i;
        let mut depth = 0usize;
        loop {
            let line = skip_plain_lines(self.source.as_bytes(), self.position.i, self.raw_end);
            if line == self.source.len() {
                self.skipped(lazy, from..line, out);
                self.position.i = line;
                self.position.space = true;
                return Ok(None);
            }
            let start = out.len();
            self.skipped(lazy, from..line, out);
            let directive = out.len();
            let end = self.fill_line(line, out, continued)?;
            let name = match out.get(directive..) {
                Some([marker, name, ..]) if marker.text == "#" => name.text,
                _ => "",
            };
            match name {
                "if" | "ifdef" | "ifndef" => depth += 1,
                "elif" | "else" | "endif" if depth == 0 => return Ok(end),
                "endif" => depth -= 1,
                "elif" | "else" => {}
                _ => out.truncate(start),
            }
            if out.len() != start {
                from = self.position.i;
            }
            if end.is_none() {
                self.skipped(lazy, from..self.position.i, out);
                return Ok(None);
            }
        }
    }

    /// With `lazy`, appends a placeholder for the skipped lines at `span`,
    /// if there are any.
    fn skipped(&self, lazy: bool, span: Range<usize>, out: &mut Vec<Token<'a>>) {
        if !lazy || span.is_empty() {
            return;
        }
        let placeholder = Token {
            text: "",
            file: self.file,
            line: span.start as u32,
            col: span.end as u32,
            space: true,
            digraph: false,
            no_expand: false,
            emission: Emission::Plain,
        };
        out.extend([
            placeholder,
            Token {
                text: "\n",
                emission: Emission::Newline,
                ..placeholder
            },
        ]);
    }

    /// Scans from `line`, the start of a line, with `fill` until a newline.
    fn fill_line(
        &mut self,
        line: usize,
        out: &mut Vec<Token<'a>>,
        continued: &mut ContinuedLine,
    ) -> Result<Option<usize>, Diagnostic> {
        self.position.i = line;
        self.position.space = true;
        self.fill(out, out.len() + 1, false, continued)
    }
}

/// Finds the first line that needs tokenization in an ordinary span.
fn skip_plain_lines(bytes: &[u8], mut i: usize, end: usize) -> usize {
    let b = &bytes[..end];
    'lines: while i < b.len() {
        let line = i;
        let mut leading = true;
        loop {
            if leading {
                i += horizontal_space_end(&b[i..]);
                let marker = match b.get(i) {
                    Some(b'#') if b.get(i + 1) != Some(&b'#') => 1,
                    Some(b'%') if b[i..].starts_with(b"%:") && !b[i..].starts_with(b"%:%:") => 2,
                    _ => 0,
                };
                if marker != 0 {
                    let after_marker = i + marker;
                    let name = after_marker + horizontal_space_end(&b[after_marker..]);
                    let j = name + identifier_len::<true>(&b[name..]);
                    // Other directives have no effect in an inactive group.
                    if name < j
                        && pp_identifier_start(b[name])
                        && !matches!(
                            &b[name..j],
                            b"if" | b"ifdef" | b"ifndef" | b"elif" | b"else" | b"endif"
                        )
                    {
                        i = j;
                        leading = false;
                        continue;
                    }
                    return line;
                }
            } else {
                let rest = &b[i..];
                let stop = memchr::memchr3(b'\n', b'"', b'\'', rest).unwrap_or(rest.len());
                i += find_byte(b'/', &rest[..stop]).unwrap_or(stop);
            }
            match b.get(i) {
                None => break 'lines,
                Some(b'\n') => {
                    i += 1;
                    continue 'lines;
                }
                Some(b'/') if b.get(i + 1) == Some(&b'/') => i += line_end::<false>(&b[i..]),
                Some(b'/') if b.get(i + 1) == Some(&b'*') => {
                    let content = i + 2;
                    let Some(end) = block_comment_end(&b[content..]) else {
                        return line;
                    };
                    i = content + end + 2;
                }
                Some(b'"' | b'\'') => {
                    i = after_literal(b, i).unwrap_or(i + line_end::<false>(&b[i..]));
                    leading = false;
                }
                Some(b'/') => {
                    i += 1;
                    leading = false;
                }
                Some(_) => leading = false,
            }
        }
    }
    end
}

/// Whether `line` starts with a directive that can begin an inactive group.
fn conditional(line: &[Token<'_>]) -> bool {
    line.first().is_some_and(|t| t.text == "#")
        && line
            .get(1)
            .is_some_and(|t| matches!(t.text, "if" | "ifdef" | "ifndef" | "elif" | "else"))
}

impl<'a, const TRACK: bool, const TOKENS: bool> Preprocessor<'a, TRACK, TOKENS> {
    fn macro_dump(&self) -> String {
        let mut names: Vec<_> = self.macros.keys().collect();
        names.sort();
        let mut out = String::new();
        for name in names {
            let m = &self.macros[name];
            out.push_str("#define ");
            out.push_str(name);
            if let Some(params) = &m.params {
                let mut params: Vec<String> = params.iter().map(|p| p.to_string()).collect();
                if m.variadic {
                    let last = params.last_mut().unwrap();
                    if last == "__VA_ARGS__" {
                        *last = "...".into();
                    } else {
                        last.push_str("...");
                    }
                }
                out.push('(');
                out.push_str(&params.join(","));
                out.push(')');
            }
            out.push(' ');
            out.push_str(&spelling(m.body));
            out.push('\n');
        }
        out
    }
    fn native_paths(&mut self) {
        self.search_dirs
            .extend(self.options.include_dirs.iter().cloned());
        self.search_dirs
            .extend(self.options.system_include_dirs.iter().cloned());
        if self.dialect.no_standard_includes {
            return;
        }
        self.search_dirs.push(crate::headers::ROOT.into());
        if self.options.target == keel_ir::Target::Wasm32UnknownUnknown {
            return;
        }
        // With an explicit root, never consult host system include directories.
        let root = self.options.sysroot.clone().or_else(|| {
            (self.options.target != keel_ir::Target::Aarch64AppleDarwin
                && keel_ir::Target::host() == Some(self.options.target))
            .then(|| PathBuf::from("/"))
        });
        let Some(root) = root else {
            return;
        };
        if self.options.target == keel_ir::Target::X86_64LinuxGnu {
            self.search_dirs
                .push(root.join("usr/include/x86_64-linux-gnu"));
        }
        if self.options.target == keel_ir::Target::Aarch64LinuxGnu {
            self.search_dirs
                .push(root.join("usr/include/aarch64-linux-gnu"));
        }
        self.search_dirs.push(root.join("usr/include"));
        if self.options.target == keel_ir::Target::Aarch64AppleDarwin {
            self.framework_dirs
                .push(root.join("System/Library/Frameworks"));
        }
    }
    fn quoted_macro_path(&self, path: &str) -> String {
        for (from, to) in self.dialect.macro_prefix_maps.iter().rev() {
            if let Some(suffix) = path.strip_prefix(from) {
                return quote(&format!("{to}{suffix}"));
            }
        }
        quote(path)
    }
    fn error(&self, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            file: "<preprocessor>".into(),
            line: 1,
            col: 1,
            message: message.into(),
        }
    }
    fn define(&mut self, ts: &[Token<'a>]) -> Result<(), Diagnostic> {
        let Some(name) = ts.first() else {
            return Err(self.error("expected macro name"));
        };
        if !ident(name.text) {
            return Err(name.error("expected macro name"));
        }
        let mut i = 1;
        let mut params: Option<&'a [&'a str]> = None;
        let mut variadic = false;
        if ts.get(i).is_some_and(|t| t.text == "(" && !t.space) {
            i += 1;
            let mut names = BumpVec::new_in(self.arena);
            while ts.get(i).is_some_and(|t| t.text != ")") {
                let p = &ts[i];
                if p.text == "..." {
                    variadic = true;
                    names.push("__VA_ARGS__");
                    i += 1;
                } else if ident(p.text) && !names.contains(&p.text) {
                    names.push(p.text);
                    i += 1;
                    if ts.get(i).is_some_and(|t| t.text == "...") {
                        variadic = true;
                        i += 1;
                    }
                } else {
                    return Err(p.error("invalid or duplicate macro parameter"));
                }
                if variadic || ts.get(i).is_some_and(|t| t.text == ")") {
                    break;
                }
                if !ts.get(i).is_some_and(|t| t.text == ",") {
                    return Err(p.error("expected ',' in macro parameters"));
                }
                i += 1;
                if ts.get(i).is_some_and(|t| t.text == ")") {
                    return Err(p.error("expected macro parameter after ','"));
                }
            }
            if !ts.get(i).is_some_and(|t| t.text == ")") {
                return Err(name.error("unterminated macro parameters"));
            }
            i += 1;
            params = Some(names.into_bump_slice());
        }
        let body: &'a [Token<'a>] = self.arena.alloc_slice_copy(&ts[i..]);
        if body.first().is_some_and(|t| t.text == "##")
            || body.last().is_some_and(|t| t.text == "##")
        {
            return Err(name.error("'##' cannot appear at either end of a macro"));
        }
        if let Some(params) = &params {
            for (i, t) in body.iter().enumerate() {
                if t.text == "#" && !body.get(i + 1).is_some_and(|t| params.contains(&t.text)) {
                    return Err(t.error("'#' must precede a macro parameter"));
                }
            }
        }
        self.defined.insert(name.text);
        self.macros.insert(
            name.text,
            self.arena.alloc(Macro {
                params,
                variadic,
                has_paste: body.iter().any(|t| t.text == "##"),
                body,
                disabled: Cell::new(false),
            }),
        );
        Ok(())
    }

    fn end_output_line(&mut self) {
        self.output.push('\n');
    }

    fn begin_output_line(&mut self, file: FileName<'a>, line: u32) {
        // Like Clang, write up to 8 newlines rather than a marker.
        match self.output_next {
            Some((path, next))
                if (next..=next.saturating_add(8)).contains(&line) && same_file(path, file) =>
            {
                for _ in next..line {
                    self.output.push('\n');
                }
            }
            _ => {
                write!(self.output, "# {} ", line).unwrap();
                quoted_to(&mut self.output, file);
                self.output.push('\n');
            }
        }
    }

    fn finish_output_line(&mut self, file: FileName<'a>, line: u32, end_line: bool) {
        if end_line {
            self.end_output_line();
        }
        self.output_next = Some((file, line.wrapping_add(u32::from(end_line))));
    }

    /// Direct input and closed replacements are in physical source order.
    /// Map a whole row at once, including runs split by line splices.
    fn emit_source(
        &mut self,
        mut ts: &[Token<'a>],
        state: &FileState<'a>,
        end_line: bool,
    ) -> Result<(), Diagnostic> {
        if TOKENS {
            let writer = self.token_writer.as_mut().expect("token writer active");
            let file_id = writer.file_id(state.logical_file);
            let delta = state.line_delta as u32;
            for t in ts {
                if t.emission == Emission::UnterminatedLiteral {
                    return Err(t.error("unterminated literal"));
                }
                writer.push_token(t.text, file_id, t.line.wrapping_add(delta), t.emission);
            }
            if end_line {
                writer.end_line();
            }
            return Ok(());
        }
        while let Some(first) = ts.first() {
            // Most rows have no splices or multiline comments.
            let count = if ts.last().is_some_and(|t| t.line == first.line) {
                ts.len()
            } else {
                ts.iter().take_while(|t| t.line == first.line).count()
            };
            let (row, rest) = ts.split_at(count);
            let line = first.line.wrapping_add(state.line_delta as u32);
            self.begin_output_line(state.logical_file, line);
            for t in row {
                if t.emission == Emission::UnterminatedLiteral {
                    return Err(t.error("unterminated literal"));
                }
                self.output.push_str(t.text);
                self.output.push(' ');
            }
            self.finish_output_line(state.logical_file, line, end_line || !rest.is_empty());
            ts = rest;
        }
        Ok(())
    }

    fn emit(&mut self, ts: &[Token<'a>]) -> Result<(), Diagnostic> {
        if TOKENS {
            let writer = self.token_writer.as_mut().expect("token writer active");
            for t in ts {
                if t.text.is_empty() {
                    continue;
                }
                if t.emission == Emission::UnterminatedLiteral {
                    return Err(t.error("unterminated literal"));
                }
                let file_id = writer.file_id(t.file);
                writer.push_token(t.text, file_id, t.line, t.emission);
            }
            writer.end_line();
            return Ok(());
        }
        let mut prev: Option<(FileName<'a>, u32)> = None;
        for t in ts {
            if t.text.is_empty() {
                continue;
            }
            if t.emission == Emission::UnterminatedLiteral {
                return Err(t.error("unterminated literal"));
            }
            if !prev.is_some_and(|(file, line)| line == t.line && same_file(file, t.file)) {
                if let Some((file, line)) = prev {
                    self.finish_output_line(file, line, true);
                }
                self.begin_output_line(t.file, t.line);
                prev = Some((t.file, t.line));
            }
            self.output.push_str(t.text);
            self.output.push(' ');
            if t.emission == Emission::Newline {
                prev = None;
                self.output_next = None;
            }
        }
        if let Some((file, line)) = prev {
            self.finish_output_line(file, line, true);
        }
        Ok(())
    }
    fn flush(&mut self, state: &mut FileState<'a>) -> Result<(), Diagnostic> {
        let budget = std::mem::take(&mut state.budget);
        state.batch_failed = false;
        if state.pending.is_empty() {
            return Ok(());
        }
        let expanded = self.expand_with_budget(&state.pending, 0, budget)?;
        self.emit(&expanded)?;
        state.pending.clear();
        self.recycle(expanded);
        Ok(())
    }
    fn buffer(&mut self) -> Vec<Token<'a>> {
        self.buffers.pop().unwrap_or_default()
    }
    /// Keeps a small buffer for reuse. Retaining large buffers would raise
    /// per-TU peak memory.
    fn recycle(&mut self, mut buffer: Vec<Token<'a>>) {
        if buffer.capacity() <= 4096 && self.buffers.len() < 16 {
            buffer.clear();
            self.buffers.push(buffer);
        }
    }
    fn file(
        &mut self,
        src: &'a str,
        path: &'a str,
        canonical: FileId,
        depth: usize,
        origin: Option<usize>,
        embedded: bool,
    ) -> Result<(), Diagnostic> {
        if depth > 200 {
            return Err(self.error("include nesting exceeds 200"));
        }
        // The caller-provided top-level text may differ from the on-disk file.
        // Only disk/embedded includes participate in the header caches.
        let key = (depth > 0 && CACHE_HEADERS).then_some((canonical, embedded));
        let known = key.as_ref().and_then(|key| self.included.get(key).cloned());
        let mut tokens = None;
        if let Some(known) = &known {
            match known.guard {
                Some(guard) if !self.macros.contains_key(guard) => {}
                Some(_) if known.whole => {
                    if TRACK {
                        self.stats.guard_skips += 1;
                    }
                    return Ok(());
                }
                _ => {
                    tokens = known.rest.clone();
                    if TRACK && tokens.is_some() {
                        self.stats.token_cache_hits += 1;
                    }
                }
            }
        }
        self.include_stack.push((path, origin));
        let name: FileName<'a> = self.arena.alloc(path);
        let mut state = FileState::new(name, canonical, depth);
        if key.is_some() && known.is_none() {
            state.guard = Some(GuardScan::new());
        }
        if tokens.is_none()
            && let Some(key) = &key
        {
            tokens = self.restore(*key, src, name).map(|tokens| {
                Rc::new(Kept {
                    source: src,
                    tokens: tokens.into_vec(),
                    scanned: RefCell::default(),
                })
            });
        }
        let mut kept = None;
        if let Some(rest) = tokens {
            if TRACK {
                self.stats.token_bytes += std::mem::size_of_val(rest.tokens.as_slice());
            }
            state.skipped = Some(Skipped {
                kept: Rc::clone(&rest),
                locations: None,
            });
            self.lines(&rest.tokens, &mut state)?;
        } else {
            if TRACK {
                self.stats.scanned_files += 1;
            }
            let mut scanner = Scanner::new(src, name, self.arena);
            let mut chunk = self.chunks.pop().unwrap_or_default();
            // The batch cache keeps every token of a header; otherwise only
            // those that its later inclusions process.
            let batch = key.is_some() && self.batch_cache.is_some();
            let mut tokens = state.guard.is_some().then(Vec::new);
            self.stream(&mut scanner, &mut chunk, &mut state, &mut tokens, batch)?;
            if TRACK {
                self.stats.token_bytes += chunk.capacity() * std::mem::size_of::<Token>();
            }
            chunk.clear();
            self.chunks.push(chunk);
            if batch
                && let (Some(tokens), Some(key), Some(cache)) =
                    (tokens.take(), &key, &mut self.batch_cache)
            {
                let (id, embedded) = *key;
                cache.headers.insert(
                    (self.paths[id as usize].clone(), embedded),
                    CachedHeader::new(src, &tokens),
                );
            }
            kept = tokens.map(|tokens| Kept {
                source: src,
                tokens,
                scanned: RefCell::default(),
            });
        }
        let included = state.guard.as_ref().map(|scan| scan.included(kept));
        self.finish_file(state)?;
        if let (Some(key), Some(included)) = (key, included) {
            self.included.insert(key, included);
        }
        Ok(())
    }

    /// A header's tokens from the batch cache, if it holds this source.
    fn restore(
        &mut self,
        (id, embedded): (FileId, bool),
        src: &str,
        path: FileName<'a>,
    ) -> Option<Box<[Token<'a>]>> {
        let cache = self.batch_cache.as_mut()?;
        let header = cache
            .headers
            .get(&(self.paths[id as usize].clone(), embedded))?;
        if header.source.as_ref() != src {
            return None;
        }
        cache.lexical_hits += 1;
        Some(header.restore(self.arena, path))
    }

    /// While scanning a header's guard, collect the tokens that later
    /// inclusions process in `kept`, or all of them if `keep_all`.
    fn stream(
        &mut self,
        scanner: &mut Scanner<'a>,
        chunk: &mut Vec<Token<'a>>,
        state: &mut FileState<'a>,
        kept: &mut Option<Vec<Token<'a>>>,
        keep_all: bool,
    ) -> Result<(), Diagnostic> {
        // Avoid splitting typical lines before the token target. Header
        // caches retain complete logical lines regardless of their length.
        let max_bytes = if state.guard.is_none() {
            self.stream_chunk.max(1).saturating_mul(8)
        } else {
            usize::MAX
        };
        scanner.max_bytes = max_bytes;
        let mut keep = 0;
        loop {
            chunk.truncate(keep);
            // Inactive lines are skipped, and placeholders stand for them
            // where tokens are kept, except for the batch cache. Before a
            // guard group opens, scan line by line so that skipping can start
            // inside it.
            let (skippable, lazy, min) = match state.guard.as_ref().map(|scan| scan.state) {
                _ if keep_all => (false, false, self.stream_chunk),
                None | Some(GuardState::Open(_) | GuardState::Malformed) => {
                    (true, false, self.stream_chunk)
                }
                Some(GuardState::Start | GuardState::Ifndef(_)) => (false, false, 1),
                Some(_) => (true, kept.is_some(), self.stream_chunk),
            };
            let end = if skippable && state.stack.last().is_some_and(|c| !c.active) {
                scanner.skip(chunk, lazy, &mut self.continued)?
            } else {
                scanner.fill(chunk, min, skippable, &mut self.continued)?
            };
            let was = state.guard.as_ref().map(|scan| scan.state);
            let complete = end.unwrap_or(chunk.len());
            if let Err(error) = self.lines(&chunk[..complete], state) {
                // Report a lexical error anywhere in the file before any
                // directive error, as when the whole file was scanned first.
                loop {
                    chunk.clear();
                    if scanner
                        .fill(chunk, self.stream_chunk, false, &mut self.continued)?
                        .is_none()
                    {
                        return Err(error);
                    }
                }
            }
            if let Some(end) = end
                && state.depth == 0
                && !state.pending.is_empty()
                && state.pending.len() <= self.stream_chunk.saturating_mul(2)
                && (state.pending.len() >= self.stream_chunk
                    || chunk.len() - end >= self.stream_chunk)
            {
                self.try_expand_batch(state)?;
            }
            if keep_all {
                if let Some(tokens) = kept {
                    tokens.extend_from_slice(chunk);
                }
            } else if let (Some(scan), Some(was)) = (&state.guard, was) {
                scan.keep(was, chunk, state.guard_closed_at, kept);
            }
            state.guard_closed_at = None;
            let Some(end) = end else { return Ok(()) };
            keep = chunk.len() - end;
            scanner.max_bytes = max_bytes;
            if keep != 0 {
                let tail = &chunk[end..];
                let last = tail[keep - 1];
                if last.text != "#"
                    && last.emission == Emission::Plain
                    && last.line == tail[keep - 2].line
                {
                    // Keep one token on the same line. It resumes emission at
                    // the current column and prevents a later # starting a directive.
                    if self.emit_direct(tail, state, false)? {
                        keep = 1;
                    }
                }
                if keep != 1 {
                    if let Some(carry) = self.try_expand_tail(tail, state)? {
                        keep = carry;
                    } else {
                        // Only a proven prefix can resume in another small chunk.
                        scanner.max_bytes = usize::MAX;
                    }
                }
                let start = chunk.len() - keep;
                chunk.copy_within(start.., 0);
            }
        }
    }

    /// A retained comma resumes the same output line and prevents a later
    /// hash from starting a directive. Any partially scanned call stays
    /// with the comma for the next scan.
    fn try_expand_tail(
        &mut self,
        tail: &[Token<'a>],
        state: &mut FileState<'a>,
    ) -> Result<Option<usize>, Diagnostic> {
        let [first, .., last] = tail else {
            return Ok(None);
        };
        if state.depth != 0
            || !state.pending.is_empty()
            || state.batch_failed
            || first.line != last.line
        {
            return Ok(None);
        }
        let Some(split) = tail.iter().rposition(|t| t.text == ",") else {
            return Ok(None);
        };
        if split < self.stream_chunk {
            return Ok(None);
        }
        let mut expanded = self.buffer();
        let budget = self.expand_closed_batch(&tail[..split], &mut expanded, state.budget, None);
        let carry = if let Some(budget) = budget
            && budget.steps != 0
            && !expanded.is_empty()
        {
            self.emit_source(&expanded, state, false)?;
            state.budget = budget;
            Some(tail.len() - split)
        } else {
            None
        };
        self.recycle(expanded);
        Ok(carry)
    }

    /// Emit complete lines only when all replacements can be resolved
    /// within the batch. Leave input intact for the normal expander if
    /// any invocation needs more tokens or might report a diagnostic.
    fn try_expand_batch(&mut self, state: &mut FileState<'a>) -> Result<(), Diagnostic> {
        if state.batch_failed {
            return Ok(());
        }
        debug_assert!(self.rescans.is_empty());
        let mut expanded = self.buffer();
        let budget = self.expand_closed_batch(&state.pending, &mut expanded, state.budget, None);
        state.batch_failed = budget.is_none();
        if let Some(budget) = budget {
            self.emit(&expanded)?;
            state.budget = budget;
            state.pending.clear();
        }
        self.recycle(expanded);
        Ok(())
    }

    // A nested call inherits the batch limit and cannot start another
    // rescan. It gets exactly the substituted body, never following input.
    fn expand_closed_batch(
        &self,
        mut input: &[Token<'a>],
        expanded: &mut Vec<Token<'a>>,
        mut budget: ExpansionBudget,
        outer_limit: Option<usize>,
    ) -> Option<ExpansionBudget> {
        let max_tokens = outer_limit.unwrap_or_else(|| input.len().saturating_mul(3));
        let mut replacement = Vec::new();
        while let Some((first, rest)) = input.split_first() {
            // Defer invalid literals to the normal expansion and emission order.
            if first.emission != Emission::Plain {
                return None;
            }
            let Some(definition) = self.candidate(first) else {
                if expanded.len() == max_tokens {
                    return None;
                }
                expanded.push(*first);
                input = rest;
                continue;
            };
            let definition = definition?;
            if budget.steps >= EXPANSION_LIMIT || definition.has_paste {
                return None;
            }
            let (consumed, binding) = match definition.params {
                None => (1, None),
                Some([parameter]) if !definition.variadic => {
                    let [open, arg, close, ..] = rest else {
                        return None;
                    };
                    if open.text != "("
                        || close.text != ")"
                        || matches!(arg.text, "(" | ")" | "," | "" | "#")
                        || arg.emission != Emission::Plain
                        || self.candidate(arg).is_some()
                    {
                        return None;
                    }
                    (4, Some((*parameter, *arg)))
                }
                _ => return None,
            };
            budget.steps += 1;
            budget.growth = budget
                .growth
                .saturating_add(consumed)
                .checked_sub(definition.body.len())?;
            // Bound the scratch buffer even for macros with large bodies.
            if expanded.len().saturating_add(definition.body.len()) > max_tokens {
                return None;
            }
            let start = expanded.len();
            let mut rescan = false;
            for token in definition.body {
                let token = if let Some((param, arg)) = binding
                    && param == token.text
                {
                    // The single-token argument was checked before substitution.
                    arg
                } else {
                    if token.text == "#" || token.emission != Emission::Plain {
                        return None;
                    }
                    if self.candidate(token).is_some() {
                        if outer_limit.is_some() || token.text == first.text {
                            return None;
                        }
                        rescan = true;
                    }
                    *token
                };
                expanded.push(Token {
                    file: first.file,
                    line: first.line,
                    col: first.col,
                    ..token
                });
            }
            // One rescan is safe if it consumes only this replacement.
            // Incomplete calls, recursion and further rescans fall back to
            // the normal expander with the original input and budget.
            if rescan {
                replacement.clear();
                replacement.extend(expanded.drain(start..));
                budget =
                    self.expand_closed_batch(&replacement, expanded, budget, Some(max_tokens))?;
            }
            input = &input[consumed..];
        }
        Some(budget)
    }

    /// Processes the physical lines of `tokens`, each ending with a newline
    /// token except perhaps the last.
    fn lines(&mut self, tokens: &[Token<'a>], state: &mut FileState<'a>) -> Result<(), Diagnostic> {
        let mut end = 0;
        for line in tokens.split(|t| t.emission == Emission::Newline) {
            end += line.len() + 1;
            if line.is_empty() {
                continue;
            }
            if let Some(scan) = &mut state.guard
                && scan.line(line)
            {
                state.guard_closed_at = Some(end.min(tokens.len()));
            }
            self.physical_line(line, state)?;
        }
        Ok(())
    }

    fn finish_file(&mut self, mut state: FileState<'a>) -> Result<(), Diagnostic> {
        if let Some(c) = state.stack.last() {
            return Err(c.start.error("unterminated conditional directive"));
        }
        if TRACK {
            self.stats.token_bytes += state.pending.capacity() * std::mem::size_of::<Token>();
        }
        self.flush(&mut state)?;
        self.include_stack.pop();
        Ok(())
    }

    /// With nothing pending, macro-free text cannot participate in a
    /// multiline invocation. Map #line locations as we emit. Keep invalid
    /// remapped literals pending to preserve the order of diagnostics.
    fn emit_direct(
        &mut self,
        line: &[Token<'a>],
        state: &FileState<'a>,
        end_line: bool,
    ) -> Result<bool, Diagnostic> {
        if state.has_pending() {
            return Ok(false);
        }
        let remap = state.line_delta != 0 || !same_file(line[0].file, state.logical_file);
        if line.iter().any(|t| self.candidate(t).is_some())
            || remap
                && line
                    .iter()
                    .any(|t| t.emission == Emission::UnterminatedLiteral)
        {
            return Ok(false);
        }
        let end = line.len() - usize::from(!end_line);
        self.emit_source(&line[..end], state, end_line)?;
        Ok(true)
    }

    /// Processes one physical line: text joins the pending run, and a
    /// directive first expands the pending run.
    fn physical_line(
        &mut self,
        physical: &[Token<'a>],
        state: &mut FileState<'a>,
    ) -> Result<(), Diagnostic> {
        let active = state.stack.last().is_none_or(|c| c.active);
        if !physical.first().is_some_and(|t| t.text == "#") {
            if active && physical.first().is_some_and(|t| t.text.is_empty()) {
                let t = physical[0];
                return self.skipped_lines(t.file, t.line as usize..t.col as usize, state);
            }
            if active {
                if self.emit_direct(physical, state, true)? {
                    return Ok(());
                }
                let start = state.pending.len();
                state.pending.extend_from_slice(physical);
                let added = &mut state.pending[start..];
                if state.line_delta != 0
                    || added
                        .first()
                        .is_some_and(|t| !same_file(t.file, state.logical_file))
                {
                    for t in added.iter_mut() {
                        t.file = state.logical_file;
                        t.line = (t.line as i64 + state.line_delta) as u32;
                    }
                }
                if let Some(first) = added.first_mut() {
                    first.space = true;
                }
            }
            return Ok(());
        }
        if self.dialect.gnu11
            && physical.get(1).is_some_and(|t| {
                matches!(
                    t.text,
                    "if" | "ifdef" | "ifndef" | "elif" | "else" | "endif"
                )
            })
            && let Some(start) = self.open_macro_argument(&state.pending)
        {
            let invocation = state.pending.split_off(start);
            if TRACK {
                self.stats.token_bytes += state.pending.capacity() * std::mem::size_of::<Token>();
            }
            self.flush(state)?;
            state.pending = invocation;
        } else {
            self.flush(state)?;
        }
        // Borrow directive lines unless #line or a cached path alias needs
        // new locations. Inactive ordinary lines require no token copies.
        let physical_line = physical.get(1).map_or(0, |t| t.line);
        let mut remapped;
        let line = if state.line_delta != 0
            || physical
                .first()
                .is_some_and(|t| !same_file(t.file, state.logical_file))
        {
            remapped = physical.to_vec();
            for t in &mut remapped {
                t.file = state.logical_file;
                t.line = (t.line as i64 + state.line_delta) as u32;
            }
            remapped.as_slice()
        } else {
            physical
        };
        let Some(directive) = line.get(1) else {
            return Ok(());
        };
        let args = &line[2..];
        match directive.text {
            "if" | "ifdef" | "ifndef" => {
                let yes = if !active {
                    false
                } else if directive.text == "if" {
                    self.condition(args)?
                } else {
                    self.is_defined(macro_name(directive, args)?) != (directive.text == "ifndef")
                };
                state.stack.push(Conditional {
                    parent: active,
                    active: active && yes,
                    taken: yes,
                    otherwise: false,
                    start: *directive,
                });
            }
            "elif" | "else" => {
                let Some(c) = state.stack.last_mut() else {
                    return Err(directive.error("conditional without #if"));
                };
                if c.otherwise {
                    return Err(directive.error("conditional after #else"));
                }
                let yes = if directive.text == "else" {
                    c.otherwise = true;
                    true
                } else if c.parent && !c.taken {
                    self.condition(args)?
                } else {
                    false
                };
                c.active = c.parent && !c.taken && yes;
                c.taken |= c.active;
            }
            "endif" => {
                if state.stack.pop().is_none() {
                    return Err(directive.error("#endif without #if"));
                }
            }
            _ if !active => {}
            "define" => self.define(args)?,
            "undef" => {
                let name = macro_name(directive, args)?;
                self.macros.remove(name);
                self.undefined.insert(name);
            }
            "include" | "include_next" | "import" => {
                let (name, quoted) = self
                    .header(args, 0)?
                    .ok_or_else(|| directive.error("expected header name"))?;
                let include = self
                    .find_header(&name, quoted, directive.text == "include_next")
                    .ok_or_else(|| directive.error(format!("header not found: {name}")))?;
                let import = directive.text == "import";
                self.include_file(include, state.depth + 1, directive, import)?;
            }
            "pragma" => {
                if args.first().is_some_and(|t| t.text == "once") {
                    self.once.insert(state.canonical);
                } else {
                    let pragma = self.pragma(args, 0)?;
                    if TOKENS {
                        let line = directive.line.wrapping_add(state.line_delta as u32);
                        self.token_writer
                            .as_mut()
                            .expect("token writer active")
                            .push_pragma(&pragma, state.logical_file, line, directive.col);
                    } else {
                        self.output.push_str("#pragma ");
                        self.output.push_str(&pragma);
                        self.end_output_line();
                        self.output_next = None;
                    }
                }
            }
            // A line marker, `# 33 "file.c"`, has no name.
            name if name == "line" || name.as_bytes()[0].is_ascii_digit() => {
                let marker = name != "line";
                let expanded = if marker {
                    line[1..].to_vec()
                } else {
                    self.expand(args, 0)?
                };
                let n = expanded
                    .first()
                    .and_then(|t| t.text.parse::<u32>().ok())
                    .filter(|&n| n > 0 || marker)
                    .ok_or_else(|| directive.error("invalid #line number"))?;
                // The directive's physical line, before any previous #line adjustment.
                state.line_delta = n as i64 - physical_line as i64 - 1;
                if let Some(t) = expanded.get(1) {
                    let file =
                        unquote(t.text).ok_or_else(|| t.error("expected #line file name"))?;
                    state.logical_file = self.arena.alloc(&*self.arena.alloc_str(&file));
                }
            }
            "error" => return Err(directive.error(spelling(args))),
            "warning" => {} // Warnings are currently non-fatal; no warning sink yet.
            "ident" | "sccs" => {}
            _ => {
                return Err(directive.error(format!(
                    "unsupported preprocessing directive #{}",
                    directive.text
                )));
            }
        }
        Ok(())
    }

    /// The text of a forwarded pragma. As in Clang, the operands of `pack`
    /// may be macros.
    fn pragma(&mut self, tokens: &[Token<'a>], depth: usize) -> Result<String, Diagnostic> {
        let Some((pack, operands)) = tokens.split_first().filter(|(t, _)| t.text == "pack") else {
            return Ok(spelling(tokens));
        };
        let operands = self.expand(operands, depth)?;
        Ok(spelling(std::iter::once(pack).chain(&operands)))
    }

    // GNU permits conditional directives within a macro's arguments. Keep
    // the unfinished invocation, but expand preceding tokens before the
    // directive so constructs like __COUNTER__ observe source order.
    fn open_macro_argument(&self, tokens: &[Token<'a>]) -> Option<usize> {
        let mut closes = 0;
        let mut start = None;
        for (i, t) in tokens.iter().enumerate().rev() {
            match t.text {
                ")" => closes += 1,
                "(" if closes != 0 => closes -= 1,
                "(" if i > 0 => {
                    let name = tokens[i - 1].text;
                    if self.defined.may_contain(name)
                        && self.macros.get(name).is_some_and(|m| m.params.is_some())
                    {
                        start = Some(i - 1);
                    }
                }
                _ => {}
            }
        }
        start
    }
    /// Scans and processes the lines that a kept placeholder stands for, in
    /// the active group of a later inclusion.
    fn skipped_lines(
        &mut self,
        file: FileName<'a>,
        span: Range<usize>,
        state: &mut FileState<'a>,
    ) -> Result<(), Diagnostic> {
        let skipped = (state.skipped.as_mut()).expect("kept placeholders have their source");
        let scanned = skipped.kept.scanned.borrow().get(&span.start).cloned();
        let tokens = if let Some(tokens) = scanned {
            tokens
        } else {
            // Placeholders are in source order, so one location table
            // serves all of them.
            let locations =
                (skipped.locations.take()).unwrap_or_else(|| Locations::new(skipped.kept.source));
            let mut scanner = Scanner::at(
                &skipped.kept.source[..span.end],
                file,
                self.arena,
                span.start,
                true,
                locations,
            );
            let mut tokens = Vec::new();
            scanner.fill(&mut tokens, usize::MAX, false, &mut self.continued)?;
            skipped.locations = Some(scanner.position.locations);
            let tokens: Rc<[Token<'a>]> = tokens.into();
            let scanned = &skipped.kept.scanned;
            scanned.borrow_mut().insert(span.start, Rc::clone(&tokens));
            tokens
        };
        self.lines(&tokens, state)
    }
    /// The file at `path`. `plain` says that it is known to be an ordinary
    /// file and not a symlink.
    fn canonical_path(&mut self, path: &Path, plain: bool) -> FileId {
        if let Some(&id) = self.canonical_paths.get(path) {
            return id;
        }
        // realpath walks every component. Most headers are ordinary files in
        // a few shared directories: resolve each directory once, then append
        // the final component only after verifying that it is not a symlink.
        // Symlinks (including dangling ones), missing paths and special path
        // components retain the full canonicalize/fallback behavior.
        let canonical = path
            .parent()
            .zip(path.file_name())
            .and_then(|(dir, name)| {
                if !plain && !std::fs::symlink_metadata(path).ok()?.is_file() {
                    return None;
                }
                let canonical_dir = if let Some(dir) = self.canonical_dirs.get(dir) {
                    dir.clone()
                } else {
                    let canonical = std::fs::canonicalize(dir).ok()?;
                    self.canonical_dirs
                        .insert(dir.to_path_buf(), canonical.clone());
                    canonical
                };
                Some(canonical_dir.join(name))
            })
            .unwrap_or_else(|| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
        let id = match self.path_ids.get(&canonical) {
            Some(&id) => id,
            None => {
                let id = self.paths.len() as FileId;
                self.paths.push(canonical.clone());
                self.path_ids.insert(canonical, id);
                id
            }
        };
        self.canonical_paths.insert(path.to_path_buf(), id);
        id
    }
    fn include_file(
        &mut self,
        include: Include,
        depth: usize,
        at: &Token<'a>,
        import: bool,
    ) -> Result<(), Diagnostic> {
        if TRACK {
            self.stats.include_requests += 1;
        }
        let canonical = self.canonical_path(
            &include.path,
            include.metadata.is_some_and(|metadata| metadata.plain),
        );
        if self.once.contains(&canonical) {
            if TRACK {
                self.stats.once_skips += 1;
            }
            return Ok(());
        }
        let embedded = include.contents.is_some();
        let system = self.system_header
            || include
                .origin
                .is_some_and(|index| index >= self.options.include_dirs.len());
        if !system
            && !embedded
            && let Some(deps) = &mut self.dependencies
            && deps.seen.insert(canonical)
        {
            deps.paths.push(include.path.clone());
        }
        let key = (canonical, embedded);
        // An imported file is included at most once, as with `#pragma once`.
        if import {
            self.once.insert(canonical);
            if self.file_sources.contains_key(&key) {
                return Ok(());
            }
        }
        let source = if CACHE_HEADERS && let Some(&source) = self.file_sources.get(&key) {
            if TRACK {
                self.stats.source_cache_hits += 1;
            }
            source
        } else {
            let loaded = if let Some(text) = include.contents {
                FileSource::Embedded(text)
            } else {
                if TRACK {
                    self.stats.file_opens += 1;
                }
                FileSource::open(
                    &include.path,
                    include.metadata.map(|metadata| metadata.length),
                )
                .map_err(|e| at.error(format!("{}: {e}", include.path.display())))?
            };
            let loaded = if let Some(header) = self.batch_cache.as_ref().and_then(|cache| {
                (cache.headers).get(&(self.paths[canonical as usize].clone(), embedded))
            }) && header.source.as_ref()
                == loaded
                    .text()
                    .map_err(|e| at.error(format!("{}: {e}", include.path.display())))?
            {
                FileSource::Shared(Arc::clone(&header.source))
            } else {
                loaded
            };
            if TRACK && matches!(loaded, FileSource::Mapped(_)) {
                self.stats.mapped_files += 1;
            }
            let source = self
                .sources
                .alloc(loaded)
                .text()
                .map_err(|e| at.error(format!("{}: {e}", include.path.display())))?;
            if TRACK {
                self.stats.source_bytes += source.len();
            }
            if CACHE_HEADERS {
                self.file_sources.insert(key, source);
            }
            source
        };
        let path = self.arena.alloc_str(&include.path.to_string_lossy());
        let inherited_system = std::mem::replace(&mut self.system_header, system);
        let result = self.file(source, path, canonical, depth, include.origin, embedded);
        self.system_header = inherited_system;
        result
    }
    fn header(
        &mut self,
        args: &[Token<'a>],
        depth: usize,
    ) -> Result<Option<(String, bool)>, Diagnostic> {
        if args.first().is_some_and(|t| t.text.starts_with(['<', '"'])) {
            return Ok(header_name(args));
        }
        // A computed header is expanded as ordinary preprocessing tokens.
        let expanded = self.expand(args, depth)?;
        let name = header_name(&expanded);
        self.recycle(expanded);
        Ok(name)
    }

    fn find_header(&mut self, name: &str, quoted: bool, next: bool) -> Option<Include> {
        let &(path, origin) = self.include_stack.last()?;
        let context = HeaderContext {
            including_dir: (quoted && !next)
                .then(|| &path[..path.rfind('/').map_or(0, |slash| slash + 1)]),
            origin: if next { origin } else { None },
            next,
        };
        if let Some(result) = self
            .header_cache
            .get(&context)
            .and_then(|cache| cache.get(name))
        {
            return result.clone();
        }
        let result = self.search_header(name, quoted, next);
        self.header_cache
            .entry(context)
            .or_default()
            .insert(name.to_owned(), result.clone());
        result
    }
    fn search_header(&mut self, name: &str, quoted: bool, next: bool) -> Option<Include> {
        let (path, origin) = self.include_stack.last()?;
        if self.options.target == keel_ir::Target::Wasm32UnknownUnknown
            && Path::new(name).is_absolute()
        {
            return None;
        }
        if quoted && !next {
            let path = Path::new(path)
                .parent()
                .unwrap_or(Path::new("."))
                .join(name);
            if let Some(metadata) = file_at(&path) {
                return Some(Include {
                    path,
                    metadata: Some(metadata),
                    origin: None,
                    contents: None,
                });
            }
        }
        let builtin_index =
            self.options.include_dirs.len() + self.options.system_include_dirs.len();
        for (i, dir) in self.search_dirs.iter().enumerate() {
            if next && origin.is_some_and(|origin| i <= origin) {
                continue;
            }
            let builtin = i == builtin_index;
            let contents = if builtin {
                crate::headers::get_for_target(Path::new(name), self.options.target)
            } else {
                None
            };
            let path = dir.join(name);
            let metadata = if contents.is_some() {
                None
            } else {
                if builtin {
                    if self.options.target == keel_ir::Target::Wasm32UnknownUnknown {
                        continue;
                    }
                    // On Unix, a relative lookup must walk the compiler directory.
                    // Absolute names can bypass it, and a real directory can supply headers.
                    if cfg!(unix)
                        && !path.is_absolute()
                        && *self.builtin_dir_missing.get_or_insert_with(|| {
                            std::fs::symlink_metadata(dir)
                                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                        })
                    {
                        continue;
                    }
                }
                file_at(&path)
            };
            if contents.is_some() || metadata.is_some() {
                return Some(Include {
                    path,
                    metadata,
                    origin: Some(i),
                    contents,
                });
            }
        }
        if let Some((framework, rest)) = name.split_once('/') {
            for (i, dir) in self.framework_dirs.iter().enumerate() {
                let i = i + self.search_dirs.len();
                if !next || origin.is_none_or(|origin| i > origin) {
                    let path = dir.join(format!("{framework}.framework/Headers/{rest}"));
                    if let Some(metadata) = file_at(&path) {
                        return Some(Include {
                            path,
                            metadata: Some(metadata),
                            origin: Some(i),
                            contents: None,
                        });
                    }
                }
            }
        }
        None
    }

    fn is_defined(&self, name: &str) -> bool {
        self.macros.contains_key(name)
            || (!self.undefined.contains(name)
                && (matches!(
                    name,
                    "__LINE__"
                        | "__FILE__"
                        | "__BASE_FILE__"
                        | "__FILE_NAME__"
                        | "__INCLUDE_LEVEL__"
                        | "__COUNTER__"
                        | "_Pragma"
                        | "__has_include"
                        | "__has_include_next"
                ) || query_builtin(name)
                    || self.reject_date_time_macro(name)))
    }

    fn reject_date_time_macro(&self, name: &str) -> bool {
        self.dialect.error_date_time && matches!(name, "__DATE__" | "__TIME__" | "__TIMESTAMP__")
    }
}
#[derive(Hash, PartialEq, Eq)]
struct HeaderContext<'a> {
    including_dir: Option<&'a str>,
    origin: Option<usize>,
    next: bool,
}
#[derive(Clone, Copy)]
struct HeaderMetadata {
    /// Known to be an ordinary file and not a symlink.
    plain: bool,
    length: u64,
}

fn file_at(path: &Path) -> Option<HeaderMetadata> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    let plain = metadata.is_file();
    let metadata = if metadata.is_symlink() {
        std::fs::metadata(path).ok()?
    } else {
        metadata
    };
    metadata.is_file().then_some(HeaderMetadata {
        plain,
        length: metadata.len(),
    })
}
#[derive(Clone)]
struct Include {
    path: PathBuf,
    metadata: Option<HeaderMetadata>,
    origin: Option<usize>,
    contents: Option<&'static str>,
}
/// The state of one file being processed.
struct FileState<'a> {
    pending: Vec<Token<'a>>,
    /// The expansion budget after any batches already emitted in this run.
    budget: ExpansionBudget,
    /// Try a batch at most once after finding it needs the normal path.
    batch_failed: bool,
    stack: Vec<Conditional<'a>>,
    logical_file: FileName<'a>,
    line_delta: i64,
    canonical: FileId,
    depth: usize,
    /// Present while a header's include guard is unknown.
    guard: Option<GuardScan<'a>>,
    /// The end of the guard group's `#endif` line in the current chunk.
    guard_closed_at: Option<usize>,
    /// The source of the placeholders in kept tokens being processed.
    skipped: Option<Skipped<'a>>,
}
/// What scanning the lines that placeholders stand for needs.
struct Skipped<'a> {
    kept: Rc<Kept<'a>>,
    /// The locations scanning has reached.
    locations: Option<Locations<'a>>,
}
impl<'a> FileState<'a> {
    fn new(path: FileName<'a>, canonical: FileId, depth: usize) -> Self {
        Self {
            pending: Vec::new(),
            budget: ExpansionBudget::default(),
            batch_failed: false,
            stack: Vec::new(),
            logical_file: path,
            line_delta: 0,
            canonical,
            depth,
            guard: None,
            guard_closed_at: None,
            skipped: None,
        }
    }

    fn has_pending(&self) -> bool {
        // Later tokens still belong to the same run after a batch is emitted.
        self.budget.steps != 0 || !self.pending.is_empty()
    }
}
struct Conditional<'a> {
    parent: bool,
    active: bool,
    taken: bool,
    otherwise: bool,
    start: Token<'a>,
}
fn spelling<'t, 'a: 't>(ts: impl IntoIterator<Item = &'t Token<'a>>) -> String {
    let mut s = String::new();
    for t in ts {
        if t.space && !s.is_empty() {
            s.push(' ');
        }
        s.push_str(t.spelling());
    }
    s
}
/// The string literal that `#` makes of an argument. Only the backslashes and
/// quotes inside literals are escaped (C11 6.10.3.2p2).
fn stringized<'t, 'a: 't>(ts: impl IntoIterator<Item = &'t Token<'a>>) -> String {
    let mut out = String::from("\"");
    for t in ts {
        if t.space && out.len() > 1 {
            out.push(' ');
        }
        let text = t.spelling();
        if text.contains(['"', '\'']) {
            escaped_to(&mut out, text);
        } else {
            out.push_str(text);
        }
    }
    // A last lone backslash would escape the closing quote.
    if out.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1 {
        out.pop();
    }
    out.push('"');
    out
}
fn unquote(s: &str) -> Option<String> {
    let s = s.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' { chars.next()? } else { c });
    }
    Some(out)
}
fn header_position(line: &[Token<'_>]) -> bool {
    match line {
        [hash, directive] if hash.text == "#" => {
            matches!(directive.text, "include" | "include_next" | "import")
        }
        [hash, directive, .., query, open] => {
            hash.text == "#"
                && matches!(directive.text, "if" | "elif")
                && matches!(query.text, "__has_include" | "__has_include_next")
                && open.text == "("
        }
        _ => false,
    }
}

/// The header that `ts` names and whether it is quoted. As in GCC and Clang,
/// further tokens have no effect.
fn header_name(ts: &[Token<'_>]) -> Option<(String, bool)> {
    let first = ts.first()?.text;
    if first == "<" {
        let spelling = spelling(ts);
        let (name, _) = spelling.strip_prefix('<')?.split_once('>')?;
        return Some((name.to_owned(), false));
    }
    if let Some(name) = first.strip_prefix('<') {
        return Some((name.strip_suffix('>')?.to_owned(), false));
    }
    Some((first.strip_prefix('"')?.strip_suffix('"')?.to_owned(), true))
}
/// The macro that a directive names. Further tokens have no effect.
fn macro_name<'a>(directive: &Token<'a>, args: &[Token<'a>]) -> Result<&'a str, Diagnostic> {
    (args.first())
        .map(|t| t.text)
        .filter(|name| ident(name))
        .ok_or_else(|| directive.error("expected a macro name"))
}
fn query_builtin(name: &str) -> bool {
    matches!(
        name,
        "__building_module"
            | "__has_builtin"
            | "__has_feature"
            | "__has_extension"
            | "__has_attribute"
            | "__has_c_attribute"
            | "__has_declspec_attribute"
            | "__is_identifier"
            | "__is_target_arch"
            | "__is_target_vendor"
            | "__is_target_os"
            | "__is_target_environment"
            | "__is_target_variant_os"
            | "__is_target_variant_environment"
    )
}

/// The tokens an expansion has yet to consume: replacement tokens awaiting
/// rescanning, stored last first so that replacing a prefix pops the
/// invocation and pushes its replacement, then the unread original tokens.
struct ExpansionInput<'t, 'a> {
    stack: Vec<Token<'a>>,
    rest: &'t [Token<'a>],
}
impl<'t, 'a> ExpansionInput<'t, 'a> {
    fn len(&self) -> usize {
        self.stack.len() + self.rest.len()
    }
    fn is_empty(&self) -> bool {
        self.stack.is_empty() && self.rest.is_empty()
    }
    fn get(&self, index: usize) -> Option<&Token<'a>> {
        match self.stack.len().checked_sub(index + 1) {
            Some(i) => Some(&self.stack[i]),
            None => self.rest.get(index - self.stack.len()),
        }
    }
    fn iter(&self) -> impl Iterator<Item = &Token<'a>> {
        self.stack.iter().rev().chain(self.rest)
    }
    /// The tokens at `range`, in order.
    fn range(&self, range: Range<usize>) -> impl Iterator<Item = &Token<'a>> {
        self.iter().skip(range.start).take(range.len())
    }
    /// Appends the tokens at `range` to `out`, in order.
    fn copy_range(&self, range: Range<usize>, out: &mut Vec<Token<'a>>) {
        let n = self.stack.len();
        if range.start < n {
            out.extend(
                self.stack[n - range.end.min(n)..n - range.start]
                    .iter()
                    .rev(),
            );
        }
        if range.end > n {
            out.extend_from_slice(&self.rest[range.start.max(n) - n..range.end - n]);
        }
    }
    /// The tokens at `range`, borrowed if no replacement token is among them.
    fn slice(&self, range: Range<usize>) -> Cow<'t, [Token<'a>]> {
        let n = self.stack.len();
        if range.start >= n {
            return Cow::Borrowed(&self.rest[range.start - n..range.end - n]);
        }
        let mut out = Vec::with_capacity(range.len());
        self.copy_range(range, &mut out);
        Cow::Owned(out)
    }
    fn pop(&mut self) -> Option<Token<'a>> {
        self.stack.pop().or_else(|| {
            let (first, rest) = self.rest.split_first()?;
            self.rest = rest;
            Some(*first)
        })
    }
    fn replace<R>(&mut self, end: usize, replacement: R)
    where
        R: IntoIterator<Item = Token<'a>>,
        R::IntoIter: DoubleEndedIterator,
    {
        let popped = end.min(self.stack.len());
        self.stack.truncate(self.stack.len() - popped);
        self.rest = &self.rest[end - popped..];
        self.stack.extend(replacement.into_iter().rev());
    }
}
impl<'a> std::ops::Index<usize> for ExpansionInput<'_, 'a> {
    type Output = Token<'a>;
    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).unwrap()
    }
}

/// The index ranges of an invocation's arguments, and the index after its
/// `)`. Single comma tokens separate consecutive ranges.
type Arguments = (smallvec::SmallVec<[Range<usize>; 4]>, usize);

#[derive(Clone, Copy)]
struct ExpansionBudget {
    steps: usize,
    /// How many tokens the current input can add. Earlier batches can either
    /// spend this allowance or replenish it by shrinking.
    growth: usize,
}

impl Default for ExpansionBudget {
    fn default() -> Self {
        Self {
            steps: 0,
            growth: EXPANSION_LIMIT,
        }
    }
}

/// The arguments of the invocation whose `(` is at `open`.
fn arguments(ts: &ExpansionInput<'_, '_>, open: usize) -> Result<Arguments, Diagnostic> {
    let mut args = smallvec::SmallVec::new();
    let mut start = open + 1;
    let mut depth = 0;
    let n = ts.stack.len();
    let stacked = ts.stack.iter().rev().enumerate();
    let original = ts.rest.iter().enumerate().map(|(i, t)| (i + n, t));
    let end = stacked
        .chain(original)
        .skip(open + 1)
        .try_for_each(|(i, t)| {
            match t.text {
                "(" => depth += 1,
                ")" if depth == 0 => {
                    args.push(start..i);
                    return Err(i + 1);
                }
                ")" => depth -= 1,
                "," if depth == 0 => {
                    args.push(start..i);
                    start = i + 1;
                }
                _ => {}
            }
            Ok(())
        });
    match end {
        Err(end) => Ok((args, end)),
        Ok(()) => Err(ts[open].error("unterminated macro invocation")),
    }
}

impl<'a, const TRACK: bool, const TOKENS: bool> Preprocessor<'a, TRACK, TOKENS> {
    /// `None` if `t` expands to itself, otherwise its macro definition, if
    /// any; a builtin has none.
    #[inline(always)]
    fn candidate(&self, t: &Token<'a>) -> Option<Option<&'a Macro<'a>>> {
        let name = t.text;
        let first = name.as_bytes().first().copied().unwrap_or(0);
        if !pp_identifier_start(first) || (t.no_expand && !(self.in_condition && name == "defined"))
        {
            return None;
        }
        let macro_definition = if self.defined.may_contain(name) {
            self.macros.get(name).copied()
        } else {
            None
        };
        // Every builtin name except `defined` starts with '_'.
        let special = || {
            (self.in_condition && name == "defined")
                || (first == b'_'
                    && (matches!(
                        name,
                        "__LINE__"
                            | "__FILE__"
                            | "__BASE_FILE__"
                            | "__FILE_NAME__"
                            | "__INCLUDE_LEVEL__"
                            | "__COUNTER__"
                            | "__has_include"
                            | "__has_include_next"
                            | "_Pragma"
                    ) || query_builtin(name)
                        || self.reject_date_time_macro(name)))
        };
        (macro_definition.is_some() || special()).then_some(macro_definition)
    }
    fn expand(&mut self, ts: &[Token<'a>], depth: usize) -> Result<Vec<Token<'a>>, Diagnostic> {
        self.expand_with_budget(ts, depth, ExpansionBudget::default())
    }
    fn expand_with_budget(
        &mut self,
        ts: &[Token<'a>],
        depth: usize,
        budget: ExpansionBudget,
    ) -> Result<Vec<Token<'a>>, Diagnostic> {
        let input = ExpansionInput {
            stack: self.buffer(),
            rest: ts,
        };
        let outer = self.rescans.len();
        self.expand_input(input, outer, depth, budget)
    }
    fn expand_argument(
        &mut self,
        input: &ExpansionInput<'_, 'a>,
        range: Range<usize>,
        left: &[(Rescan<'a>, usize)],
        depth: usize,
    ) -> Result<Vec<Token<'a>>, Diagnostic> {
        let max_cover = left
            .first()
            .map_or(0, |&(_, boundary)| boundary.saturating_sub(range.start))
            .min(range.len());
        if max_cover == 0 {
            let arg = input.slice(range);
            return self.expand(&arg, depth);
        }
        let mut stack = self.buffer();
        input.copy_range(range.start..range.start + max_cover, &mut stack);
        stack.reverse();
        let rest = input.slice(range.start + max_cover..range.end);
        let outer = self.rescans.len();
        for &(rescan, boundary) in left {
            let cover = boundary.saturating_sub(range.start).min(max_cover);
            if cover > 0 {
                rescan.definition.disabled.set(true);
                self.rescans.push(Rescan {
                    name: rescan.name,
                    definition: rescan.definition,
                    base: max_cover - cover,
                });
            }
        }
        let result = self.expand_input(
            ExpansionInput { stack, rest: &rest },
            outer,
            depth,
            ExpansionBudget::default(),
        );
        while self.rescans.len() > outer {
            self.rescans.pop().unwrap().definition.disabled.set(false);
        }
        result
    }
    fn expand_input(
        &mut self,
        mut input: ExpansionInput<'_, 'a>,
        outer: usize,
        depth: usize,
        budget: ExpansionBudget,
    ) -> Result<Vec<Token<'a>>, Diagnostic> {
        if depth > 200 {
            self.recycle(input.stack);
            return Err(self.error("macro argument nesting exceeds 200"));
        }
        let mut out = self.buffer();
        out.reserve(input.len());
        // Bound macro invocations and the tokens they add, not the input:
        // a large array initializer has many tokens and no macros.
        let mut steps = budget.steps;
        let limit = input.len().saturating_add(budget.growth);
        loop {
            while self.rescans.len() > outer
                && (self.rescans.last()).is_some_and(|r| input.stack.len() <= r.base)
            {
                self.rescans.pop().unwrap().definition.disabled.set(false);
            }
            if input.is_empty() {
                break;
            }
            if steps > EXPANSION_LIMIT || input.len().saturating_add(out.len()) > limit {
                return Err(input[0].error("macro expansion limit exceeded"));
            }
            let macro_definition = if input.stack.is_empty() {
                // Copy original tokens up to the next candidate in one run.
                let mut candidate = None;
                let run = (input.rest.iter())
                    .position(|t| {
                        candidate = self.candidate(t);
                        candidate.is_some()
                    })
                    .unwrap_or(input.rest.len());
                out.extend_from_slice(&input.rest[..run]);
                input.rest = &input.rest[run..];
                match candidate {
                    Some(m) => m,
                    None => continue,
                }
            } else {
                match self.candidate(input.stack.last().unwrap()) {
                    Some(m) => m,
                    None => {
                        out.push(input.stack.pop().unwrap());
                        continue;
                    }
                }
            };
            steps += 1;
            let t = input[0];
            let name = t.text;
            if name == "defined" && self.in_condition {
                let mut end = 1;
                let paren = input.get(end).is_some_and(|t| t.text == "(");
                if paren {
                    end += 1;
                }
                let operand = input
                    .get(end)
                    .filter(|t| ident(t.text))
                    .ok_or_else(|| t.error("expected identifier after defined"))?;
                let value = self.is_defined(operand.text);
                end += 1;
                if paren {
                    if !input.get(end).is_some_and(|t| t.text == ")") {
                        return Err(t.error("expected ')' after defined"));
                    }
                    end += 1;
                }
                input.replace(end, [t.with_text(self.arena, (value as u8).to_string())]);
                out.push(input.pop().unwrap());
                continue;
            }
            if macro_definition.is_some_and(|m| m.disabled.get()) {
                let mut t = input.pop().unwrap();
                t.no_expand = true;
                out.push(t);
                continue;
            }
            let builtin_enabled = macro_definition.is_none() && !self.undefined.contains(name);
            if builtin_enabled && self.reject_date_time_macro(name) {
                return Err(t.error(format!(
                    "expansion of `{name}` prevents reproducible builds [-Wdate-time]"
                )));
            }
            let builtin = if builtin_enabled {
                match name {
                    "__LINE__" => Some(t.line.to_string()),
                    "__FILE__" => Some(self.quoted_macro_path(t.file)),
                    "__BASE_FILE__" => Some(self.quoted_macro_path(self.include_stack[0].0)),
                    "__FILE_NAME__" => Some(
                        self.quoted_macro_path(
                            Path::new(t.file)
                                .file_name()
                                .unwrap_or_default()
                                .to_str()
                                .unwrap_or(""),
                        ),
                    ),
                    "__INCLUDE_LEVEL__" => Some((self.include_stack.len() - 1).to_string()),
                    "__COUNTER__" => {
                        let n = self.counter;
                        self.counter += 1;
                        Some(n.to_string())
                    }
                    _ => None,
                }
            } else {
                None
            };
            if let Some(value) = builtin {
                let t = input.pop().unwrap().with_text(self.arena, value);
                out.push(t);
                continue;
            }
            if (matches!(name, "__has_include" | "__has_include_next") || query_builtin(name))
                && builtin_enabled
            {
                if !input.get(1).is_some_and(|t| t.text == "(") {
                    return Err(t.error("expected '(' after preprocessing builtin"));
                }
                let (args, end) = arguments(&input, 1)?;
                if args.len() != 1 {
                    return Err(t.error("expected one argument to preprocessing builtin"));
                }
                let arg = input.slice(args[0].clone());
                let value = if matches!(name, "__has_include" | "__has_include_next") {
                    let (h, q) = self
                        .header(&arg, depth + 1)?
                        .ok_or_else(|| t.error("expected header name in __has_include"))?;
                    (self
                        .find_header(&h, q, name == "__has_include_next")
                        .is_some() as u8)
                        .to_string()
                } else {
                    if arg.len() != 1 || !ident(arg[0].text) {
                        return Err(t.error("expected identifier in feature query"));
                    }
                    crate::features::query(name, arg[0].text, self.options.target).to_string()
                };
                input.replace(end, [t.with_text(self.arena, value)]);
                out.push(input.pop().unwrap());
                continue;
            }
            if name == "_Pragma" && builtin_enabled {
                if !input.get(1).is_some_and(|t| t.text == "(") {
                    return Err(t.error("expected '(' after _Pragma"));
                }
                let (args, end) = arguments(&input, 1)?;
                if args.len() != 1 {
                    return Err(t.error("expected one _Pragma argument"));
                }
                let arg = input.slice(args[0].clone());
                let expanded = self.expand(&arg, depth + 1)?;
                let value = if expanded.len() == 1 {
                    unquote(expanded[0].text)
                } else {
                    None
                }
                .ok_or_else(|| t.error("expected string literal in _Pragma"))?;
                let pragma = scan(self.arena.alloc_str(&value), t.file, self.arena)?;
                let value = self.pragma(&pragma, depth + 1)?;
                // Keep pragmas in the output stream, in token order.
                input.replace(
                    end,
                    [t.with_text(self.arena, format!("\n#pragma {value}\n"))],
                );
                out.push(input.pop().unwrap());
                continue;
            }
            let Some(m) = macro_definition else {
                out.push(input.pop().unwrap());
                continue;
            };
            let (end, replacement) = if let Some(params) = &m.params {
                if !input.get(1).is_some_and(|t| t.text == "(") {
                    out.push(input.pop().unwrap());
                    continue;
                }
                let (mut args, end) = arguments(&input, 1)?;
                let left_rescans = self.leave_rescans(&mut input.stack, end, outer);
                if params.is_empty() && args.len() == 1 && args[0].is_empty() {
                    args.clear();
                }
                let fixed = params.len() - usize::from(m.variadic);
                let omitted = m.variadic
                    && (args.len() <= fixed
                        || (self.dialect.gnu11
                            && fixed == 0
                            && args.len() == 1
                            && args[0].is_empty()));
                if args.len() < fixed || (!m.variadic && args.len() != fixed) {
                    return Err(t.error(format!("wrong number of arguments to macro {name}")));
                }
                if m.variadic {
                    // Keep the invocation's commas and their spacing.
                    let rest = match args.get(fixed..) {
                        Some([first, .., last]) => first.start..last.end,
                        Some([only]) => only.clone(),
                        _ => end - 1..end - 1,
                    };
                    args.truncate(fixed);
                    args.push(rest);
                }
                // Each parameter's expansion, made on its first unpasted use.
                let mut expanded = Vec::new();
                let mut body = self.buffer();
                let mut operators = Vec::new();
                let mut j = 0;
                while j < m.body.len() {
                    let b = &m.body[j];
                    if b.text == "#" {
                        let p = params
                            .iter()
                            .position(|p| p == &m.body[j + 1].text)
                            .unwrap();
                        let arg = input.range(args[p].clone());
                        body.push(b.with_text(self.arena, stringized(arg)));
                        j += 2;
                        continue;
                    }
                    // GNU comma elision: only a missing variadic argument
                    // removes the comma; an explicitly empty one preserves it.
                    if m.variadic
                        && b.text == ","
                        && m.body.get(j + 1).is_some_and(|t| t.text == "##")
                        && m.body
                            .get(j + 2)
                            .is_some_and(|t| Some(&t.text) == params.last())
                    {
                        if !omitted {
                            body.push(*b);
                            let expanded = self.expand_argument(
                                &input,
                                args.last().unwrap().clone(),
                                &left_rescans,
                                depth + 1,
                            )?;
                            body.extend_from_slice(&expanded);
                            self.recycle(expanded);
                        }
                        j += 3;
                        continue;
                    }
                    if let Some(p) = params.iter().position(|p| *p == b.text) {
                        let paste = (j > 0 && m.body[j - 1].text == "##")
                            || m.body.get(j + 1).is_some_and(|t| t.text == "##");
                        // Argument tokens spelling ## are ordinary tokens,
                        // never operators in this replacement list.
                        let start = body.len();
                        if paste {
                            input.copy_range(args[p].clone(), &mut body);
                            if body.len() == start {
                                body.push(b.with_text(self.arena, ""));
                            }
                        } else {
                            if expanded.is_empty() {
                                expanded.resize_with(params.len(), || None);
                            }
                            if expanded[p].is_none() {
                                expanded[p] = Some(self.expand_argument(
                                    &input,
                                    args[p].clone(),
                                    &left_rescans,
                                    depth + 1,
                                )?);
                            }
                            body.extend_from_slice(expanded[p].as_deref().unwrap_or_default());
                        }
                        if let Some(first) = body.get_mut(start) {
                            first.space = b.space;
                        }
                    } else {
                        if b.text == "##" {
                            operators.push(body.len());
                        }
                        body.push(*b);
                    }
                    j += 1;
                }
                for buffer in expanded.into_iter().flatten() {
                    self.recycle(buffer);
                }
                (end, Some(self.paste(body, &operators)?))
            } else if m.has_paste {
                let operators: Vec<usize> = (m.body.iter().enumerate())
                    .filter_map(|(i, t)| (t.text == "##").then_some(i))
                    .collect();
                (1, Some(self.paste(m.body.to_vec(), &operators)?))
            } else {
                (1, None)
            };
            m.disabled.set(true);
            self.rescans.push(Rescan {
                name,
                definition: m,
                base: input.stack.len().saturating_sub(end),
            });
            let relocate = |r: &Token<'a>| Token {
                file: t.file,
                line: t.line,
                col: t.col,
                ..*r
            };
            let tokens = replacement.as_deref().unwrap_or(m.body);
            input.replace(end, tokens.iter().map(relocate));
            if !tokens.is_empty() {
                input.stack.last_mut().unwrap().space = t.space;
            }
            if let Some(buffer) = replacement {
                self.recycle(buffer);
            }
        }
        self.recycle(input.stack);
        Ok(out)
    }
    /// Ends the rescans that the arguments of an invocation of `end` tokens
    /// read past. A token that names one of their macros was read during that
    /// macro's rescan, so it never expands. Returns the ended rescans in
    /// outer-to-inner order along with the `ExpansionInput` index where each
    /// replacement ended, so argument prescanning keeps enclosing macros
    /// disabled over tokens that originated inside them.
    fn leave_rescans(
        &mut self,
        stack: &mut [Token<'a>],
        end: usize,
        outer: usize,
    ) -> smallvec::SmallVec<[(Rescan<'a>, usize); 4]> {
        let mut left = smallvec::SmallVec::new();
        while self.rescans.len() > outer
            && (self.rescans.last()).is_some_and(|r| stack.len() < r.base + end)
        {
            let rescan = self.rescans.pop().unwrap();
            let boundary = stack.len() - rescan.base;
            for t in &mut stack[rescan.base..] {
                t.no_expand |= t.text == rescan.name;
            }
            rescan.definition.disabled.set(false);
            left.push((rescan, boundary));
        }
        left.reverse();
        left
    }
    /// Applies the `##` operators at the ascending `operators` indices of
    /// `body`. Only pasting creates empty placemarker tokens.
    fn paste(
        &self,
        body: Vec<Token<'a>>,
        operators: &[usize],
    ) -> Result<Vec<Token<'a>>, Diagnostic> {
        if operators.is_empty() {
            debug_assert!(body.iter().all(|t| !t.text.is_empty()));
            return Ok(body);
        }
        let mut out: Vec<Token<'a>> = Vec::with_capacity(body.len());
        let mut operators = operators.iter().copied().peekable();
        let mut body = body.into_iter().enumerate();
        while let Some((i, t)) = body.next() {
            // An operator consumed as a right operand is an ordinary token.
            while operators.next_if(|&k| k < i).is_some() {}
            if operators.next_if_eq(&i).is_some() {
                let left = out
                    .pop()
                    .ok_or_else(|| t.error("missing left operand to ##"))?;
                let (_, right) = body
                    .next()
                    .ok_or_else(|| t.error("missing right operand to ##"))?;
                let text = format!("{}{}", left.spelling(), right.spelling());
                let mut result = left.with_text(self.arena, &text);
                if !text.is_empty() {
                    let check = scan(self.arena.alloc_str(&text), t.file, self.arena)?;
                    if check.len() != 1 || check[0].spelling() != text {
                        return Err(t.error(format!(
                            "token paste does not form one preprocessing token: {text}"
                        )));
                    }
                    result.text = check[0].text;
                    result.digraph = check[0].digraph;
                    result.emission = check[0].emission;
                }
                // A placemarker leaves the other operand as it is.
                result.no_expand = match (left.text, right.text) {
                    (_, "") => left.no_expand,
                    ("", _) => right.no_expand,
                    _ => false,
                };
                out.push(result);
            } else {
                out.push(t);
            }
        }
        out.retain(|t| !t.text.is_empty());
        Ok(out)
    }
    fn condition(&mut self, ts: &[Token<'a>]) -> Result<bool, Diagnostic> {
        if ts.is_empty() {
            return Err(self.error("expected #if expression"));
        }
        self.in_condition = true;
        let expanded = self.expand(ts, 0);
        self.in_condition = false;
        let tokens = expanded?;
        if tokens.is_empty() {
            return Err(ts[0].error("expected #if expression after expansion"));
        }
        let mut expr = Expression {
            ts: &tokens,
            pos: 0,
            character_types: self
                .dialect
                .character_types
                .resolved_for_target(self.options.target),
            target: self.options.target,
            warnings: (self.dialect.warn_undefined && !self.system_header)
                .then_some(&mut self.warnings),
        };
        let value = expr.eval(0, true)?;
        if expr.pos != tokens.len() {
            return Err(tokens[expr.pos].error("unexpected token in #if expression"));
        }
        self.recycle(tokens);
        Ok(!value.is_zero())
    }
}

/// An `#if` operand: a value of `intmax_t` or `uintmax_t`.
type Integer = IntConst;

fn boolean(v: bool) -> Integer {
    IntConst::wrap(IntTy::INTMAX, u128::from(v))
}

/// `intmax_t`, or `uintmax_t` if either operand is unsigned.
fn common(a: Integer, b: Integer) -> IntTy {
    if a.ty().signed() && b.ty().signed() {
        IntTy::INTMAX
    } else {
        IntTy::UINTMAX
    }
}

/// `-v` or `~v`; both wrap.
fn unary(op: UnOp, v: Integer) -> Integer {
    int_const::unary(op, v, Policy::CONSTANT).expect("#if negation wraps")
}

struct Expression<'t, 'a, 'd> {
    ts: &'t [Token<'a>],
    pos: usize,
    character_types: crate::CharacterTypes,
    target: keel_ir::Target,
    warnings: Option<&'d mut Vec<Diagnostic>>,
}
impl Expression<'_, '_, '_> {
    fn eval(&mut self, min: u8, live: bool) -> Result<Integer, Diagnostic> {
        let Some(t) = self.ts.get(self.pos) else {
            return Err(self
                .ts
                .last()
                .unwrap()
                .error("expected operand in #if expression"));
        };
        self.pos += 1;
        let mut lhs = match t.text {
            "(" => {
                let v = self.eval(0, live)?;
                self.expect(")", t)?;
                v
            }
            "+" | "-" | "!" | "~" => {
                let v = self.eval(13, live)?;
                match t.text {
                    "+" => v,
                    "-" => unary(UnOp::Neg, v),
                    "~" => unary(UnOp::BitNot, v),
                    _ => boolean(v.is_zero()),
                }
            }
            name if ident(name) => {
                if live && let Some(warnings) = &mut self.warnings {
                    warnings.push(
                        t.error(format!("`{name}` is not defined, evaluates to 0 [-Wundef]")),
                    );
                }
                boolean(false)
            }
            _ => integer(t, self.character_types, self.target)?,
        };
        while let Some(op) = self.ts.get(self.pos) {
            if op.text == "?" && min <= 1 {
                self.pos += 1;
                let yes = self.eval(0, live && !lhs.is_zero())?;
                self.expect(":", op)?;
                let no = self.eval(1, live && lhs.is_zero())?;
                let ty = common(yes, no);
                lhs = if lhs.is_zero() { no } else { yes }.convert(ty);
                continue;
            }
            let Some((precedence, operator)) = binary_operator(op.text) else {
                break;
            };
            // Leave precedence 1 for the conditional operator.
            let prec = precedence + 1;
            if prec < min {
                break;
            }
            self.pos += 1;
            let rhs = self.eval(
                prec + 1,
                live && match operator {
                    BinaryOperator::And => !lhs.is_zero(),
                    BinaryOperator::Or => lhs.is_zero(),
                    BinaryOperator::Value(_) => true,
                },
            )?;
            let ty = common(lhs, rhs);
            let (a, b) = (lhs.convert(ty), rhs.convert(ty));
            let value = match operator {
                BinaryOperator::Or => boolean(!a.is_zero() || !b.is_zero()),
                BinaryOperator::And => boolean(!a.is_zero() && !b.is_zero()),
                BinaryOperator::Value(op_kind) => {
                    // A shift has the left operand's type; its count keeps its own.
                    let (a, b) = if matches!(op_kind, BinOp::Shl | BinOp::Shr) {
                        (lhs, rhs)
                    } else {
                        (a, b)
                    };
                    match int_const::binary(op_kind, a, b, Policy::CONSTANT) {
                        Ok(v) if op_kind.is_comparison() => boolean(!v.is_zero()),
                        Ok(v) => v,
                        // A skipped operand's value is never used.
                        Err(_) if !live => IntConst::wrap(a.ty(), 0),
                        Err(Ub::ShiftCount) => {
                            return Err(op.error("invalid shift count in #if"));
                        }
                        Err(Ub::DivideByZero) => {
                            return Err(op.error("division by zero in #if"));
                        }
                        Err(ub) => unreachable!("{ub:?} wraps in #if"),
                    }
                }
            };
            lhs = value;
        }
        Ok(lhs)
    }
    fn expect(&mut self, expected: &str, at: &Token<'_>) -> Result<(), Diagnostic> {
        if self.ts.get(self.pos).is_some_and(|t| t.text == expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(at.error(format!("expected '{expected}' in #if expression")))
        }
    }
}
fn integer(
    t: &Token<'_>,
    character_types: crate::CharacterTypes,
    target: keel_ir::Target,
) -> Result<Integer, Diagnostic> {
    if t.text.contains('\'') {
        let arena = Bump::new();
        let mut strings = crate::strings::Strings::new(&arena);
        let character_types = character_types.resolved_for_target(target);
        let wide_unsigned = character_types.wide_char_unsigned_for_target(target);
        let mut lexer = crate::lex::Lexer::new(t.text, t.file, &mut strings)
            .with_character_types_for_target(character_types, target);
        let token = lexer.token(&mut strings).map_err(|e| t.error(e.message))?;
        let (value, prefix) = match token.tok {
            crate::lex::Tok::Char(value, prefix) => (value, prefix),
            _ => return Err(t.error("invalid character constant in #if")),
        };
        let ty = match prefix {
            crate::lex::Prefix::Utf16 | crate::lex::Prefix::Utf32 => IntTy::UINTMAX,
            crate::lex::Prefix::Wide if wide_unsigned => IntTy::UINTMAX,
            _ => IntTy::INTMAX,
        };
        return Ok(IntConst::from_literal(ty, value));
    }
    let Some(crate::lex::Tok::Int {
        value, unsigned, ..
    }) = crate::lex::parse_integer(t.text)
    else {
        return Err(t.error("invalid integer constant in #if"));
    };
    let ty = if unsigned || value > i64::MAX as u64 {
        IntTy::UINTMAX
    } else {
        IntTy::INTMAX
    };
    Ok(IntConst::wrap(ty, u128::from(value)))
}

#[cfg(test)]
mod scanner_tests {
    #[test]
    fn source_loading_preserves_utf8_and_empty_file_behavior() {
        let dir = std::env::temp_dir().join(format!("keel-pp-source-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("input.h");
        for bytes in [
            Vec::new(),
            "/* λ中 */\n".repeat(16384).into_bytes(),
            vec![0xff; 65536],
        ] {
            std::fs::write(&path, &bytes).unwrap();
            let source = FileSource::open(&path, Some(bytes.len() as u64)).unwrap();
            match std::str::from_utf8(&bytes) {
                Ok(expected) => assert_eq!(source.text().unwrap(), expected),
                Err(_) => assert_eq!(
                    source.text().unwrap_err().kind(),
                    std::io::ErrorKind::InvalidData
                ),
            }
            drop(source); // Release mappings before rewriting the file.
        }
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    use super::*;

    #[test]
    fn validated_token_slices_preserve_unicode_across_splices() {
        for src in ["λ中 u8\"héλ\" 42", "λ\\\n中 u8\"hé\\\r\nλ\" 42"] {
            let arena = Bump::new();
            let tokens = scan(src, &"unicode.c", &arena).unwrap();
            assert_eq!(
                tokens.iter().map(|t| t.text).collect::<Vec<_>>(),
                ["λ中", "u8\"héλ\"", "42"]
            );
        }
    }

    #[test]
    fn continued_spans_match_phase_two_oracle() {
        let escaped_newline = concat!("\"a", "\\\\", "\n\nb\"\n");
        let surviving_newline = concat!("\\\\", "\n\n", "u\\\n8\"b\"\n");
        let escaped_at_eof = concat!("\"a", "\\\\", "\n\n");
        for source in [
            "",
            "hello\nworld",
            "a\\\nb",
            "\\\n\\\r\na\\\n",
            "abc\\\r\ndef\n\\\nxyz",
            "a\\ \t\nb\\ c\\ \r\n\\\t",
            "α\\\nβ\n\"a\\\nb\"",
            "\\",
            "\\\r",
            "\n\\\n\n",
            "/\\\n* one\n two *\\\n\\\n/ tail\n",
            "before /* one\n two *\\\n\\\n/ tail\n",
            "/\\\n/ continued\\\n comment\nnext",
            "u\\\n8\"a\\\nb\" .\\\n2e\\\n+3 %:\\\n%: <\\\n<=\n",
            "\\\\\n\n",
            escaped_newline,
            surviving_newline,
            escaped_at_eof,
        ] {
            // Build phase 2 independently and record the location of each
            // surviving byte, then tokenize the result with the plain scanner.
            let bytes = source.as_bytes();
            let mut spelling = Vec::new();
            let mut offsets = Vec::new();
            let (mut i, mut line, mut col) = (0, 1, 1);
            while i < bytes.len() {
                let blank = |b: &&u8| matches!(**b, b' ' | b'\t' | b'\r');
                let newline = i + 1 + bytes[i + 1..].iter().take_while(blank).count();
                if bytes[i] == b'\\' && bytes.get(newline) == Some(&b'\n') {
                    i = newline + 1;
                    line += 1;
                    col = 1;
                    continue;
                }
                spelling.push(bytes[i]);
                offsets.push((line, col));
                if bytes[i] == b'\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                i += 1;
            }
            let plain = std::str::from_utf8(&spelling).unwrap();
            let line_starts: Vec<_> = std::iter::once(0)
                .chain(plain.match_indices('\n').map(|(i, _)| i + 1))
                .collect();
            let arena = Bump::new();
            let file = &"splice.c";
            let expected = ScanSpan {
                source: plain,
                text: plain,
                arena: &arena,
                start: 0,
                removed: &[],
            };
            let mut position = ScanPosition {
                locations: Locations::new(plain),
                i: 0,
                space: false,
            };
            let mut tokens = Vec::new();
            let mut chunk = FillChunk {
                out: &mut tokens,
                file,
                min: usize::MAX,
                split_conditionals: false,
                max_bytes: usize::MAX,
                line_start: 0,
            };
            assert!(matches!(
                expected
                    .fill::<false>(0, &mut position, &mut chunk)
                    .unwrap(),
                FillStop::Span
            ));
            let tokens: Vec<_> = tokens
                .iter()
                .map(|t| {
                    let physical = offsets[line_starts[t.line as usize - 1] + t.col as usize - 1];
                    (t.spelling(), physical, t.space, t.emission)
                })
                .collect();
            // A one-token chunk also exercises resuming at the span boundary.
            for min in [1, usize::MAX] {
                let mut scanner = Scanner::new(source, file, &arena);
                let mut got = Vec::new();
                let mut actual = Vec::new();
                let mut continued = ContinuedLine::default();
                loop {
                    let end = scanner.fill(&mut got, min, false, &mut continued).unwrap();
                    actual.extend(
                        got.drain(..)
                            .map(|t| (t.spelling(), (t.line, t.col), t.space, t.emission)),
                    );
                    if end.is_none() {
                        break;
                    }
                }
                assert_eq!(actual, tokens, "{source:?}");
            }
        }
    }

    #[test]
    fn exposed_newlines_outside_literals_stay_in_separate_spans() {
        let source = concat!("#define UNUSED ", "\\\\", "\n\n").repeat(128);
        let arena = Bump::new();
        let mut scanner = Scanner::new(&source, &"continued.c", &arena);
        let mut out = Vec::new();
        let mut continued = ContinuedLine::default();
        assert!(
            scanner
                .fill(&mut out, usize::MAX, false, &mut continued)
                .unwrap()
                .is_none()
        );
        assert_eq!(out.iter().filter(|t| t.text == "\n").count(), 128);
        assert!(continued.text.capacity() <= 256);
    }

    #[test]
    fn punctuation_uses_longest_match_and_preserves_digraph_spelling() {
        let source = "%:%: <<= >>= ... ## -> ++ -- << >> <= >= == != && || *= /= %= += -= &= ^= |= <: :> <% %> %: < > . % : #";
        let arena = Bump::new();
        let tokens = scan(source, &"punct.c", &arena).unwrap();
        let spelling: Vec<_> = tokens.iter().map(|t| t.spelling()).collect();
        assert_eq!(spelling, source.split_whitespace().collect::<Vec<_>>());
        assert_eq!(tokens[0].text, "##");
        assert_eq!(
            tokens[24..30].iter().map(|t| t.text).collect::<Vec<_>>(),
            ["[", "]", "{", "}", "#", "<"]
        );
        for source in ["%", "%:", "%:%", ".", "..", "<", "<<", "<<="] {
            let arena = Bump::new();
            let tokens = scan(source, &"tail.c", &arena).unwrap();
            assert_eq!(
                tokens.iter().map(|t| t.spelling()).collect::<String>(),
                source
            );
        }
    }

    fn chunked(src: &str, chunk: usize) -> String {
        chunked_with_dialect(src, chunk, &PreprocessDialect::default())
    }

    fn chunked_with_dialect(src: &str, chunk: usize, dialect: &PreprocessDialect) -> String {
        match preprocess_inner::<false>(
            src,
            "chunk.c",
            &PreprocessOptions::default(),
            dialect,
            None,
            chunk,
            None,
        ) {
            Ok((text, _)) => text,
            Err(e) => format!("error {}:{}:{}: {}", e.file, e.line, e.col, e.message),
        }
    }

    /// Small chunks can split ordinary text within a line. Output and
    /// diagnostics must agree with scanning the whole file first.
    #[test]
    fn streamed_main_file_matches_whole_file_scan() {
        for src in [
            "",
            "\n",
            "a",
            "a\r\nb\r\n",
            // Splices inside tokens, directives and conditions.
            "#define A 1 \\\n + 2\nA __LINE__\nin\\\nt x = A;\n#if A == \\\n3\nyes __LINE__\n#endif\n",
            "x\\\n",
            // Comments that span chunk boundaries.
            "int a; /* one\ntwo\nthree */ int b; __LINE__\n/*\n*/#define X 4\nX __LINE__\n// c \\\nstill comment\nX\n",
            // Conditionals whose branches span chunks.
            "#if 0\nno\n#if 1\nnested\n#endif\n#elif 1\nyes __LINE__\n#else\nno\n#endif\n#ifdef X\nno\n#endif\n",
            // Directives on a last line without a newline.
            "#define X 1\nX\n#undef X\nX\n#define Y 2",
            "#if 1\nint a;\n#endif",
            "int x;\n#pragma pack(1)",
            // Macro invocations and `#line` state across chunks.
            "#define F(a, b) a + b\nF(1,\n2) F\n(3,\n\n4)\n__LINE__\n",
            "#line 100 \"v.c\"\n__LINE__ __FILE__\n#line 7\n__LINE__\nlast\n",
            "#line 100 \"v.c\"\nordinary\n#if 1\n\"unterminated\n",
            "int a;\n\n\n\n\n\n\n\n\n\n\nint b;\n",
            // A split must not start a directive, lose a line marker, or
            // separate a function-like macro from the rest of its invocation.
            "1,2,3,4,#if 0\n1,2,3,4,%:include <a, b>\n",
            "1,2,3,4,/* x\ny */5,6,7,8,__LINE__\n9,10,11,12,13",
            "#define F(a, b) b + a\n1,2,3,4,F\n(1,2) F(3,\n4)\n",
            "#line 123 \"x.h\"\n1,2,3,4,5,6,7,8,__LINE__ __FILE__\n",
            // Errors keep their locations and lexical errors stay first.
            "#if 1\nint a;\n",
            "#else\n",
            "#error stop\n/* unterminated",
            "1,2,3,4,5,6,7,8,\"unfinished\n/* unterminated",
            "#if 1\n#endif\n\"unterminated",
            "int a;\n#include \"missing-header.h\"\n'x",
            "#include \"missing-header.h\"\n",
        ] {
            let whole = chunked(src, usize::MAX);
            for chunk in [1, 2, 3, 7] {
                assert_eq!(chunked(src, chunk), whole, "{src:?} in chunks of {chunk}");
            }
        }
        assert_eq!(
            chunked("#error stop\nok\n/* unterminated", 1),
            "error chunk.c:3:1: unterminated comment"
        );
    }

    #[test]
    fn remapped_input_preserves_physical_lines_across_splices_and_comments() {
        let src = "#line 70 \"mapped.c\"\nint a = \\\n  1 + /*\n*/ 2;\nint b;\n";
        let expected = "# 70 \"mapped.c\"\nint a = \n1 + \n2 ; \nint b ; \n";
        for chunk in [2, usize::MAX] {
            assert_eq!(chunked(src, chunk), expected);
        }
    }

    #[test]
    fn long_ordinary_line_reuses_the_scan_buffer() {
        for prefix in [
            "// data",
            "#line 100 \"generated.c\"",
            "#line 4294967288",
            "#line 4294967295",
        ] {
            let src = format!("{prefix}\nunsigned char a[] = {{{}}};", "1,".repeat(16_384));
            let (text, stats) = preprocess_inner::<true>(
                &src,
                "chunk.c",
                &PreprocessOptions::default(),
                &PreprocessDialect::default(),
                None,
                128,
                None,
            )
            .unwrap();
            assert_eq!(text, chunked(&src, usize::MAX));
            assert!(stats.token_bytes < 4096 * std::mem::size_of::<Token>());
        }
    }

    #[test]
    fn large_macro_runs_reuse_pending_token_storage() {
        for (first, row) in [
            ("B(1),", "B(2),B(3),B(4),\n"),
            ("C(1),", "C(2),C(3),C(4),\n"),
            ("C(1),", "C(2),C(3),C(4),"),
            ("ONE,", "2,3,4,\n"),
            ("B(1),", "B(2),B(3),B(4),"),
            ("ONE,", "2,3,4,"),
        ] {
            let src = format!(
                "#define B(x) ((unsigned char)(x))\n#define C(x) B(x)\n#define ONE 1\n#line 100 \"generated.c\"\n\
                 unsigned char a[] = {{\n{first}{}}};",
                row.repeat(4096),
            );
            let (text, stats) = preprocess_inner::<true>(
                &src,
                "chunk.c",
                &PreprocessOptions::default(),
                &PreprocessDialect::default(),
                None,
                128,
                None,
            )
            .unwrap();
            assert_eq!(text, chunked(&src, usize::MAX));
            assert!(stats.token_bytes < 4096 * std::mem::size_of::<Token>());
        }
    }

    #[test]
    fn expansion_batches_preserve_rescans_and_diagnostic_order() {
        let prefix = format!(
            "#define B(x) x\n#define F(a,b) a + b\n#define PREFIX F(1,\n\
             #define CAT(a,b) a ## b\n#define STR(x) #x\n#line 200 \"mapped.c\"\n{}",
            "B(7),\n".repeat(128)
        );
        for suffix in [
            "B\n(8) PREFIX\n9) STR(B(1)) CAT(B,)(10) __LINE__ __FILE__\n",
            "_Pragma(\"pack(push, 1)\") __COUNTER__ __COUNTER__\n#include <stdalign.h>\nalignas(8)\n",
            "__COUNTER__ F(\n#if __COUNTER__ == 1\n2,\n#else\n3,\n#endif\n4) __COUNTER__\n",
            "\"unclosed\nB(1,2)\n",
            "B(1,2)\n#error later\n/* unclosed",
            &format!(
                "#define C(x) B(x)\n#define G B\n#define R(x) R(x)\n{}",
                "C(3) G\n(4) R(1)\n".repeat(32)
            ),
            "\"unclosed\n#endif\n",
        ] {
            let src = format!("{prefix}{suffix}");
            let dialect = PreprocessDialect {
                gnu11: true,
                ..PreprocessDialect::default()
            };
            assert_eq!(
                chunked_with_dialect(&src, 64, &dialect),
                chunked_with_dialect(&src, usize::MAX, &dialect),
                "{suffix}"
            );
        }
    }

    #[test]
    fn expansion_steps_accumulate_across_batches() {
        // Each invocation spends one step on X and one on Y.
        let rows = "X X X X X\n".repeat(EXPANSION_LIMIT / 10);
        let src = format!("#define X Y\n#define Y\n{rows}Y end\n");
        assert_eq!(
            chunked(&src, 128),
            "error chunk.c:100003:3: macro expansion limit exceeded"
        );
    }

    #[test]
    fn partial_macro_batches_keep_the_carry_on_its_original_line() {
        let prefix = format!(
            "#define B(x) x\n#line 200 \"mapped.c\"\n{}",
            "B(7),".repeat(512)
        );
        for suffix in [
            "%:if this is ordinary text\n",
            "B\n(4),\n",
            "B(1,2)\n/* unclosed",
            "\"unclosed\nB(1,2)\n",
        ] {
            let src = format!("{prefix}{suffix}");
            assert_eq!(chunked(&src, 64), chunked(&src, usize::MAX), "{suffix}");
        }
    }

    /// Later inclusions skip a defined guard group and process the kept
    /// tokens after it, and scan the skipped inactive lines they activate,
    /// wherever chunk boundaries fall.
    #[test]
    fn reinclusions_process_the_tokens_after_a_defined_guard_group() {
        let dir = std::env::temp_dir().join(format!("keel-pp-reinclude-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in [
            (
                "lead.h",
                "#ifndef LEAD_H\n#define LEAD_H\nhead\n#endif\n\n// c\ntail MODE __LINE__\n",
            ),
            ("plain.h", "#if 1\nplain MODE\n#endif\n"),
            ("else.h", "#ifndef E\n#define E\na\n#else\nb\n#endif\n"),
            ("whole.h", "#ifndef W\n#define W\nw MODE\n#endif\n"),
            (
                "lazy.h",
                "#ifdef FLIP\nflip __LINE__ MODE\n#define FLIPPED 1\n#else\nnoflip __LINE__\n#endif\n#if defined(FLIP) && FLIPPED\n#if 0\nnever\n#endif\nboth /* a\ncomment */ __LINE__\n#endif\n",
            ),
        ] {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let src = "#define MODE 1\n#include \"lead.h\"\n#include \"plain.h\"\n#include \"else.h\"\n#include \"whole.h\"\n#undef MODE\n#define MODE 2\n#include \"lead.h\"\n#include \"plain.h\"\n#include \"else.h\"\n#include \"whole.h\"\n#undef LEAD_H\n#undef W\n#include \"lead.h\"\n#include \"whole.h\"\n#include \"lazy.h\"\n#define FLIP\n#include \"lazy.h\"\n#include \"lazy.h\"\n";
        let path = dir.join("main.c");
        let run = |chunk| {
            let opts = PreprocessOptions::default();
            let (text, _) = preprocess_inner::<false>(
                src,
                path.to_str().unwrap(),
                &opts,
                &PreprocessDialect::default(),
                None,
                chunk,
                None,
            )
            .unwrap();
            text.lines()
                .filter(|line| !line.starts_with('#'))
                .flat_map(str::split_whitespace)
                .collect::<Vec<_>>()
                .join(" ")
        };
        let whole = run(usize::MAX);
        assert_eq!(
            whole,
            "head tail 1 7 plain 1 a w 1 tail 2 7 plain 2 b head tail 2 7 w 2 noflip 5 flip 2 2 both 12 flip 2 2 both 12"
        );
        for chunk in [1, 2, 3, 5] {
            assert_eq!(run(chunk), whole, "chunks of {chunk}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ascii_identifier_test_matches_the_unicode_test() {
        let unicode = |s: &str| {
            let mut c = s.chars();
            c.next()
                .is_some_and(|c| c == '_' || c == '$' || c.is_alphabetic())
                && c.all(|c| c == '_' || c == '$' || c.is_alphanumeric())
        };
        let ascii = (0..128u8).map(char::from);
        for a in ascii.clone() {
            for b in ascii.clone() {
                for s in [a.to_string(), format!("{a}{b}"), format!("x{a}{b}")] {
                    assert_eq!(ident(&s), unicode(&s), "{s:?}");
                }
            }
        }
        for s in ["", "λ", "_λ1", "aλ", "1λ", "$", "a$b", "$λ"] {
            assert_eq!(ident(s), unicode(s), "{s:?}");
        }
    }

    #[test]
    fn scanner_preserves_locations_inside_spliced_tokens_and_comments() {
        let arena = Bump::new();
        let tokens = scan(
            "ab\\\ncd /* comment\nnext */ ef\\\r\ngh\n__LINE__",
            &"physical.c",
            &arena,
        )
        .unwrap();
        let actual: Vec<_> = tokens.iter().map(|t| (t.text, t.line, t.col)).collect();
        assert_eq!(
            actual,
            [
                ("abcd", 1, 1),
                ("efgh", 3, 9),
                ("\n", 4, 3),
                ("__LINE__", 5, 1)
            ]
        );
    }

    #[test]
    fn direct_token_streaming_matches_text_roundtrip() {
        let mut src = String::from(
            "#define N 1\n\
             #define PACK _Pragma(\"pack(push, lbl, 2)\")\n\
             __extension__ int a = 0 + 07 + 0x10u + 0b101ll + 1.5f + 0x1.8p2 + 2.0i;\n\
             const char *s = \"hello\" \" \" u8\"world\" \"\\x41\\n\";\n\
             int c = 'a' + 'ab' + L'λ';\n\
             #pragma pack(push, N)\n\
             struct P1 { char c; int x; };\n\
             #pragma pack(pop)\n\
             PACK\n\
             struct P2 { char c; int x; };\n\
             #pragma pack(pop, lbl)\n\
             #line 42 \"virtual.h\"\n\
             int arr<:2:> = <% 1, 2 %>;\n\
             int v = 10.12.1;\n\
             #line 100 \"parity.c\"\n",
        );
        // Exceed TOKEN_BATCH_LEN so both batch flushing and channel handoff run.
        for i in 0..700 {
            let _ = writeln!(src, "int x{i} = {i};");
        }
        let opts = PreprocessOptions::default();
        let dialect = PreprocessDialect::default();

        let text = preprocess(&src, "parity.c", &opts).unwrap();
        fn collect<'a>(
            mut lexer: crate::lex::Lexer<'a>,
            strings: &mut crate::strings::Strings<'a>,
        ) -> Vec<(String, String, u32, u32, Option<u64>)> {
            let mut out = Vec::new();
            loop {
                let t = lexer.token(strings).unwrap();
                if t.tok == Tok::Eof {
                    break;
                }
                let file = lexer.files[t.loc.file as usize].to_owned();
                let pack = lexer.pack_limit(t.pack);
                out.push((format!("{:?}", t.tok), file, t.loc.line, t.loc.col, pack));
            }
            out
        }

        let arena_text = Bump::new();
        let mut strings_text = crate::strings::Strings::new(&arena_text);
        let expected = collect(
            crate::lex::Lexer::new(&text, "parity.c", &mut strings_text),
            &mut strings_text,
        );

        let (batches, warnings) =
            preprocess_token_batches(&src, "parity.c", &opts, &dialect).unwrap();
        assert!(warnings.is_empty());
        assert!(batches.len() >= 2, "expected multiple token batches");
        let arena_batch = Bump::new();
        let mut strings_batch = crate::strings::Strings::new(&arena_batch);
        let actual_batches = collect(
            crate::lex::Lexer::new("", "parity.c", &mut strings_batch)
                .with_token_stream(crate::lex::TokenBatchSource::Batches(batches)),
            &mut strings_batch,
        );
        assert_eq!(actual_batches, expected);

        let (tx, rx) = std::sync::mpsc::sync_channel(2);
        let actual_channel = std::thread::scope(|scope| {
            let producer = scope.spawn(|| {
                preprocess_token_channel(&src, "parity.c", &opts, &dialect, tx).unwrap()
            });
            let arena_chan = Bump::new();
            let mut strings_chan = crate::strings::Strings::new(&arena_chan);
            let toks = collect(
                crate::lex::Lexer::new("", "parity.c", &mut strings_chan)
                    .with_token_stream(crate::lex::TokenBatchSource::Channel(rx)),
                &mut strings_chan,
            );
            assert!(producer.join().unwrap().is_empty());
            toks
        });
        assert_eq!(actual_channel, expected);

        // Compile via both 1-worker and 2-worker raw paths and confirm identical errors/pack.
        let raw_ok = "#define PACK _Pragma(\"pack(push, 1)\")\n\
                      PACK\n\
                      struct S { char c; int n; };\n\
                      #pragma pack(pop)\n\
                      _Static_assert(sizeof(struct S) == 5, \"packed\");\n\
                      const char *s = \"ab\" \"cd\";\n\
                      int f(void) { return s[2]; }\n";
        for workers in [1usize, 2] {
            let mut warnings = Vec::new();
            let module = crate::compile_raw_with_diagnostics_and_workers(
                crate::RawInput {
                    source: raw_ok,
                    path: "raw.c",
                    preprocessing: &opts,
                    options: crate::Options::default(),
                    binding: crate::FunctionBinding::default(),
                },
                &dialect,
                crate::LibraryBuiltins::hosted(),
                crate::LanguageOptions::default(),
                &mut warnings,
                std::num::NonZeroUsize::new(workers).unwrap(),
            )
            .unwrap();
            assert!(warnings.is_empty());
            assert!(module.functions.iter().any(|f| f.name == "f"));
        }

        // Preprocessing error still takes priority over an earlier parse error on both paths.
        let raw_err = "int broken = ;\n#error pp_wins\n";
        for workers in [1usize, 2] {
            let mut warnings = Vec::new();
            let err = crate::compile_raw_with_diagnostics_and_workers(
                crate::RawInput {
                    source: raw_err,
                    path: "err.c",
                    preprocessing: &opts,
                    options: crate::Options::default(),
                    binding: crate::FunctionBinding::default(),
                },
                &dialect,
                crate::LibraryBuiltins::hosted(),
                crate::LanguageOptions::default(),
                &mut warnings,
                std::num::NonZeroUsize::new(workers).unwrap(),
            )
            .unwrap_err();
            assert_eq!((err.file.as_str(), err.line), ("err.c", 2));
            assert!(err.message.contains("pp_wins"), "{err}");
        }
    }
}
