//! TAPI text-based stub (TBD) readers.
//!
//! [`Dylib::from_tbd`] loads TAPI v4 YAML interfaces (exposing macOS arm64
//! exports reachable through reexports). [`install_name`] and
//! [`install_name_from_str`] extract the install name from TBD v3/v4 YAML or
//! TBD v5 JSON without parsing symbol export tables.
mod yaml;
use crate::{Error, Result, fail};
use keel_util::{fxhash::FxHasher, string_table::StringTable};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use yaml::Node;

/// Read the `install-name` from a TAPI TBD file (v3/v4 YAML or v5 JSON).
///
/// For YAML stubs, only the first document up to `install-name` is parsed,
/// avoiding full export-table parsing. For JSON (TBD v5), `tapi_tbd_version`
/// and `main_library.install_names` (or `main_library.install_name`) are
/// validated and filtered for macOS arm64 compatibility when `targets` are
/// present.
pub fn install_name(path: &Path) -> Result<String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| Error::from(e).with_context(path.display()))?;
    install_name_from_str(&text).map_err(|e| e.with_context(path.display()))
}

/// Extract the `install-name` from TBD v3/v4 YAML or TBD v5 JSON text.
pub fn install_name_from_str(text: &str) -> Result<String> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    if trimmed.starts_with('{') {
        return install_name_v5(trimmed);
    }
    let Some(value) = yaml::first_document_entry(text, "install-name")? else {
        return fail("TBD missing `install-name`");
    };
    let Some(name) = value.as_str().filter(|s| !s.is_empty()) else {
        return fail("TBD `install-name` must be a non-empty string");
    };
    Ok(name.to_owned())
}

fn install_name_v5(text: &str) -> Result<String> {
    let root = json::parse(text)?;
    let Some(version) = root.get("tapi_tbd_version").and_then(json::Value::as_u64) else {
        return fail("TBD v5 missing integer `tapi_tbd_version`");
    };
    if version != 5 {
        return fail(format!(
            "unsupported JSON TBD version {version}; expected 5"
        ));
    }
    let Some(main_lib) = root.get("main_library").filter(|v| v.is_object()) else {
        return fail("TBD v5 missing object `main_library`");
    };
    if let Some(entries) = main_lib.get("install_names") {
        let Some(entries) = entries.as_array() else {
            return fail("TBD v5 `install_names` must be a list");
        };
        if entries.is_empty() {
            return fail("TBD v5 `install_names` is empty");
        }
        let mut selected = None;
        for entry in entries {
            if !entry.is_object() {
                return fail("TBD v5 `install_names` entry must be an object");
            }
            let Some(name) = entry
                .get("name")
                .and_then(json::Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return fail("TBD v5 `install_names` entry missing non-empty string `name`");
            };
            let matches_target = match entry.get("targets") {
                None => true,
                Some(targets) => {
                    let Some(targets) = targets.as_array() else {
                        return fail("TBD v5 `targets` must be a list");
                    };
                    if targets.iter().any(|t| t.as_str().is_none()) {
                        return fail("TBD v5 `targets` contains a non-string");
                    }
                    targets
                        .iter()
                        .filter_map(json::Value::as_str)
                        .any(|t| matches!(t, "arm64-macos" | "arm64e-macos"))
                }
            };
            if matches_target && selected.is_none() {
                selected = Some(name.to_owned());
            }
        }
        return selected.ok_or_else(|| "TBD v5 has no macOS arm64 install_name".into());
    }
    if let Some(name) = main_lib.get("install_name") {
        let Some(name) = name.as_str().filter(|s| !s.is_empty()) else {
            return fail("TBD v5 `install_name` must be a non-empty string");
        };
        return Ok(name.to_owned());
    }
    fail("TBD v5 missing `install_names`")
}

mod json {
    use crate::{Result, fail};

    #[derive(Debug)]
    pub(super) enum Value {
        Null,
        Bool,
        Number(Option<u64>),
        Str(String),
        Array(Vec<Value>),
        Object(Vec<(String, Value)>),
    }

    impl Value {
        pub(super) fn is_object(&self) -> bool {
            matches!(self, Self::Object(_))
        }
        pub(super) fn get(&self, key: &str) -> Option<&Self> {
            match self {
                Self::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            }
        }
        pub(super) fn as_str(&self) -> Option<&str> {
            match self {
                Self::Str(s) => Some(s),
                _ => None,
            }
        }
        pub(super) fn as_u64(&self) -> Option<u64> {
            match self {
                Self::Number(n) => *n,
                _ => None,
            }
        }
        pub(super) fn as_array(&self) -> Option<&[Self]> {
            match self {
                Self::Array(items) => Some(items),
                _ => None,
            }
        }
    }

    pub(super) fn parse(text: &str) -> Result<Value> {
        let mut p = Parser {
            bytes: text.as_bytes(),
            pos: 0,
        };
        let value = p.value(0)?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return fail("unexpected trailing content in JSON TBD");
        }
        Ok(value)
    }

    struct Parser<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl Parser<'_> {
        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }

        fn skip_ws(&mut self) {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                self.pos += 1;
            }
        }

        fn expect_bytes(&mut self, literal: &[u8]) -> Result<()> {
            if self.bytes[self.pos..].starts_with(literal) {
                self.pos += literal.len();
                Ok(())
            } else {
                fail("invalid JSON literal in TBD")
            }
        }

        fn value(&mut self, depth: usize) -> Result<Value> {
            if depth > 64 {
                return fail("JSON TBD nesting exceeds limit");
            }
            self.skip_ws();
            match self.peek() {
                Some(b'{') => self.object(depth + 1),
                Some(b'[') => self.array(depth + 1),
                Some(b'"') => self.string().map(Value::Str),
                Some(b't') => {
                    self.expect_bytes(b"true")?;
                    Ok(Value::Bool)
                }
                Some(b'f') => {
                    self.expect_bytes(b"false")?;
                    Ok(Value::Bool)
                }
                Some(b'n') => {
                    self.expect_bytes(b"null")?;
                    Ok(Value::Null)
                }
                Some(b'-' | b'0'..=b'9') => self.number(),
                _ => fail("invalid JSON value in TBD"),
            }
        }

        fn object(&mut self, depth: usize) -> Result<Value> {
            self.pos += 1;
            let mut entries = Vec::new();
            self.skip_ws();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(Value::Object(entries));
            }
            loop {
                self.skip_ws();
                if self.peek() != Some(b'"') {
                    return fail("expected JSON object key in TBD");
                }
                let key = self.string()?;
                self.skip_ws();
                if self.peek() != Some(b':') {
                    return fail("expected `:` after JSON object key in TBD");
                }
                self.pos += 1;
                let value = self.value(depth)?;
                entries.push((key, value));
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok(Value::Object(entries));
                    }
                    _ => return fail("expected `,` or `}` in JSON TBD"),
                }
            }
        }

        fn array(&mut self, depth: usize) -> Result<Value> {
            self.pos += 1;
            let mut items = Vec::new();
            self.skip_ws();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(Value::Array(items));
            }
            loop {
                items.push(self.value(depth)?);
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(Value::Array(items));
                    }
                    _ => return fail("expected `,` or `]` in JSON TBD"),
                }
            }
        }

        fn hex4(&mut self) -> Result<u16> {
            let slice = self
                .bytes
                .get(self.pos..self.pos + 4)
                .ok_or("truncated unicode escape in JSON TBD")?;
            let text = std::str::from_utf8(slice).map_err(|_| "invalid unicode escape")?;
            let value = u16::from_str_radix(text, 16).map_err(|_| "invalid unicode escape")?;
            self.pos += 4;
            Ok(value)
        }

        fn string(&mut self) -> Result<String> {
            self.pos += 1;
            let mut out = String::new();
            while let Some(&b) = self.bytes.get(self.pos) {
                match b {
                    b'"' => {
                        self.pos += 1;
                        return Ok(out);
                    }
                    b'\\' => {
                        self.pos += 1;
                        let Some(&esc) = self.bytes.get(self.pos) else {
                            return fail("unterminated JSON string escape in TBD");
                        };
                        self.pos += 1;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\u{0008}'),
                            b'f' => out.push('\u{000c}'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => {
                                let code = self.hex4()?;
                                if (0xD800..=0xDBFF).contains(&code) {
                                    if !self.bytes[self.pos..].starts_with(b"\\u") {
                                        return fail("unpaired UTF-16 surrogate in JSON TBD");
                                    }
                                    self.pos += 2;
                                    let low = self.hex4()?;
                                    if !(0xDC00..=0xDFFF).contains(&low) {
                                        return fail("invalid UTF-16 low surrogate in JSON TBD");
                                    }
                                    let scalar = 0x10000
                                        + ((u32::from(code) - 0xD800) << 10)
                                        + (u32::from(low) - 0xDC00);
                                    out.push(
                                        char::from_u32(scalar)
                                            .ok_or("invalid unicode scalar in JSON TBD")?,
                                    );
                                } else if (0xDC00..=0xDFFF).contains(&code) {
                                    return fail("unexpected UTF-16 low surrogate in JSON TBD");
                                } else {
                                    out.push(
                                        char::from_u32(u32::from(code))
                                            .ok_or("invalid unicode scalar in JSON TBD")?,
                                    );
                                }
                            }
                            _ => return fail("invalid JSON string escape in TBD"),
                        }
                    }
                    0..=0x1f => return fail("unescaped control character in JSON TBD string"),
                    _ => {
                        let rest = std::str::from_utf8(&self.bytes[self.pos..])
                            .map_err(|_| "invalid UTF-8 in JSON TBD")?;
                        let ch = rest.chars().next().unwrap();
                        out.push(ch);
                        self.pos += ch.len_utf8();
                    }
                }
            }
            fail("unterminated JSON string in TBD")
        }

        fn number(&mut self) -> Result<Value> {
            let start = self.pos;
            if self.peek() == Some(b'-') {
                self.pos += 1;
            }
            match self.peek() {
                Some(b'0') => self.pos += 1,
                Some(b'1'..=b'9') => {
                    while matches!(self.peek(), Some(b'0'..=b'9')) {
                        self.pos += 1;
                    }
                }
                _ => return fail("invalid JSON number in TBD"),
            }
            let mut int_only = self.bytes[start] != b'-';
            if self.peek() == Some(b'.') {
                int_only = false;
                self.pos += 1;
                if !matches!(self.peek(), Some(b'0'..=b'9')) {
                    return fail("invalid JSON fractional number in TBD");
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            if matches!(self.peek(), Some(b'e' | b'E')) {
                int_only = false;
                self.pos += 1;
                if matches!(self.peek(), Some(b'+' | b'-')) {
                    self.pos += 1;
                }
                if !matches!(self.peek(), Some(b'0'..=b'9')) {
                    return fail("invalid JSON exponent in TBD");
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            let unsigned = if int_only {
                std::str::from_utf8(&self.bytes[start..self.pos])
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
            } else {
                None
            };
            Ok(Value::Number(unsigned))
        }
    }
}

#[derive(Clone, Debug)]
pub struct Dylib {
    pub install_name: String,
    pub exports: SymbolSet,
    /// Exports participating in dyld process-wide weak coalescing.
    pub weak_exports: SymbolSet,
}
fn scalar(v: &Node<'_>, key: &str) -> Result<String> {
    v.get(key)
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("TBD missing string `{key}`").into())
}
fn sequence<'n, 'a>(v: &'n Node<'a>, key: &str) -> Result<&'n [Node<'a>]> {
    let value = v.get(key);
    if value.is_null() {
        Ok(&[])
    } else {
        value
            .as_seq()
            .ok_or_else(|| format!("TBD `{key}` must be a list").into())
    }
}
fn list<'n>(v: &'n Node<'_>, key: &str) -> Result<impl Iterator<Item = &'n str>> {
    let values = sequence(v, key)?;
    // Validate the entire list before iteration: a matching target must not
    // hide a malformed later entry through short-circuiting.
    if values.iter().any(|value| value.as_str().is_none()) {
        return fail(format!("TBD `{key}` contains a non-string"));
    }
    Ok(values.iter().map(|value| value.as_str().unwrap()))
}
fn compatible(v: &Node<'_>) -> Result<bool> {
    // Apple's current libSystem SDK umbrella lists arm64e but is also the
    // arm64 link interface. Do not accept Catalyst, iOS, or arm64e.x1 alone.
    Ok(list(v, "targets")?.any(|s| matches!(s, "arm64-macos" | "arm64e-macos")))
}
impl Dylib {
    pub fn from_tbd(path: &Path, sysroot: &Path) -> Result<Self> {
        let mut seen = BTreeSet::new();
        Self::load(path, sysroot, &mut seen)
    }
    fn load(path: &Path, root: &Path, seen: &mut BTreeSet<PathBuf>) -> Result<Self> {
        if !seen.insert(path.to_owned()) {
            return fail(format!("cyclic TBD reexport: {}", path.display()));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::from(e).with_context(path.display()))?;
        let mut docs = BTreeMap::new();
        let mut first = None;
        for v in yaml::documents(&text).map_err(|e| format!("{}: {e}", path.display()))? {
            if v.get("tbd-version").as_u64() != Some(4) {
                return fail(format!("{}: only TAPI TBD v4 is supported", path.display()));
            }
            let install = scalar(&v, "install-name")?;
            first.get_or_insert(install.clone());
            if docs.insert(install, v).is_some() {
                return fail("duplicate TBD install-name");
            }
        }
        let install_name = first.ok_or("empty TBD file")?;
        let mut exports = SymbolSet::default();
        let mut weak_exports = SymbolSet::default();
        let mut visited = BTreeSet::new();
        let mut todo = vec![install_name.clone()];
        while let Some(install) = todo.pop() {
            if !visited.insert(install.clone()) {
                continue;
            }
            let Some(v) = docs.get(&install) else {
                let relative = install
                    .strip_prefix('/')
                    .ok_or("relative TBD reexport unsupported")?;
                let path = root.join(relative).with_extension("tbd");
                let child = Self::load(&path, root, seen)?;
                exports.extend(child.exports.iter());
                weak_exports.extend(child.weak_exports.iter());
                continue;
            };
            if !compatible(v)? {
                return fail(format!("TBD `{install}` has no macOS arm64 interface"));
            }
            for key in ["exports", "reexports"] {
                for group in sequence(v, key)? {
                    if compatible(group)? {
                        exports.extend(list(group, "symbols")?);
                        let weak = list(group, "weak-symbols")?;
                        for name in weak {
                            exports.insert(name);
                            weak_exports.insert(name);
                        }
                        exports.extend(list(group, "thread-local-symbols")?);
                        // TLV imports bind descriptor addresses; Objective-C synthesis remains unsupported.
                    }
                }
            }
            for group in sequence(v, "reexported-libraries")? {
                if compatible(group)? {
                    todo.extend(list(group, "libraries")?.map(str::to_owned));
                }
            }
        }
        seen.remove(path);
        Ok(Self {
            install_name,
            exports,
            weak_exports,
        })
    }
}

/// A set of symbol names held in one buffer. An interface exports thousands
/// of names; storing them together avoids one allocation per name, and the
/// hash table answers the linker's lookups without ordering the names.
/// Cloning a library shares its names until one copy is changed.
#[derive(Clone, Default)]
pub struct SymbolSet(Arc<StringTable>);

impl SymbolSet {
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// The names in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        (0..self.len()).map(|i| self.0.name(i as u32))
    }
    pub fn contains(&self, name: &str) -> bool {
        self.0.get(name, hash).is_some()
    }
    /// Add `name`; returns whether it was absent.
    pub fn insert(&mut self, name: &str) -> bool {
        self.inserter()(name)
    }

    // Check for exclusive ownership once per batch or trie walk.
    pub(super) fn inserter(&mut self) -> impl FnMut(&str) -> bool + '_ {
        let table = Arc::make_mut(&mut self.0);
        move |name| table.intern(name, hash).1
    }
}

/// FxHash seeded with the string length, followed by a final mix for indexing.
fn hash(name: &str) -> u32 {
    let mut hasher = FxHasher::<0, true, false>::with_seed(name.len() as u64);
    hasher.write(name.as_bytes());
    let mut h = hasher.finish();
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    ((h ^ (h >> 33)) >> 32) as u32
}

impl std::fmt::Debug for SymbolSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<&str> = self.iter().collect();
        names.sort_unstable();
        f.debug_set().entries(names).finish()
    }
}

impl PartialEq for SymbolSet {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && other.iter().all(|name| self.contains(name))
    }
}
impl Eq for SymbolSet {}

impl PartialEq<BTreeSet<String>> for SymbolSet {
    fn eq(&self, other: &BTreeSet<String>) -> bool {
        self.len() == other.len() && other.iter().all(|name| self.contains(name))
    }
}

impl<S: AsRef<str>> Extend<S> for SymbolSet {
    fn extend<I: IntoIterator<Item = S>>(&mut self, names: I) {
        let mut insert = self.inserter();
        for name in names {
            insert(name.as_ref());
        }
    }
}

impl<S: AsRef<str>> FromIterator<S> for SymbolSet {
    fn from_iter<I: IntoIterator<Item = S>>(names: I) -> Self {
        let mut set = Self::default();
        set.extend(names);
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbol_set_deduplicates_across_growth() {
        let names: Vec<String> = (0..5000).map(|i| format!("_symbol_{i}")).collect();
        let mut set = SymbolSet::default();
        assert!(!set.contains("_symbol_0"));
        for name in names.iter().chain(&names) {
            set.insert(name);
        }
        assert!(set.insert("") && !set.insert(""));
        assert_eq!(set.len(), names.len() + 1);
        assert!(set.contains("") && set.contains("_symbol_4999") && !set.contains("_symbol_5000"));
        let mut expected: BTreeSet<String> = names.into_iter().collect();
        expected.insert(String::new());
        assert_eq!(set, expected);
        assert_eq!(set.iter().nth(1), Some("_symbol_1"));
    }

    #[test]
    fn cloned_interfaces_can_grow_independently() {
        let mut original: SymbolSet = ["_common"].into_iter().collect();
        let mut copy = original.clone();
        assert!(Arc::ptr_eq(&original.0, &copy.0));
        copy.extend(["_new", "_common"]);
        original.insert("_old");
        assert_eq!(original.iter().collect::<Vec<_>>(), ["_common", "_old"]);
        assert_eq!(copy.iter().collect::<Vec<_>>(), ["_common", "_new"]);
    }

    #[test]
    fn matching_target_does_not_hide_invalid_later_entries() {
        let value = &yaml::documents("targets: [arm64-macos, 42]").unwrap()[0];
        assert_eq!(
            compatible(value).unwrap_err(),
            "TBD `targets` contains a non-string"
        );
    }

    #[test]
    fn malformed_interface_containers_are_rejected() {
        let root = std::env::temp_dir().join(format!("keel-tbd-containers-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("lib.tbd");
        for key in ["exports", "reexports", "reexported-libraries"] {
            for invalid in ["42", "{ symbols: [_puts] }"] {
                std::fs::write(&path, format!("--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: /usr/lib/libtest.dylib\n{key}: {invalid}\n")).unwrap();
                let error = Dylib::from_tbd(&path, &root).unwrap_err();
                assert!(
                    error.contains(&format!("`{key}` must be a list")),
                    "{key}: {error}"
                );
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn filters_architecture_and_follows_only_reachable_reexports() {
        let root = std::env::temp_dir().join(format!("keel-tbd-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let p = root.join("lib.tbd");
        std::fs::write(
            &p,
            r#"--- !tapi-tbd
tbd-version: 4
targets: [arm64-macos]
install-name: '/usr/lib/libtest.dylib'
exports:
  - targets: [x86_64-macos]
    symbols: [_wrong]
  - targets: [arm64-macos]
    symbols: [_right]
    weak-symbols: [_weak]
    thread-local-symbols: [_thread]
reexported-libraries:
  - targets: [arm64-macos]
    libraries: ['/usr/lib/libchild.dylib']
--- !tapi-tbd
tbd-version: 4
targets: [arm64e-macos]
install-name: '/usr/lib/libchild.dylib'
exports:
  - targets: [arm64e-macos]
    symbols: [_child]
--- !tapi-tbd
tbd-version: 4
targets: [arm64-macos]
install-name: '/usr/lib/libunrelated.dylib'
exports:
  - targets: [arm64-macos]
    symbols: [_unrelated]
"#,
        )
        .unwrap();
        let d = Dylib::from_tbd(&p, &root).unwrap();
        assert_eq!(
            d.exports,
            BTreeSet::from([
                "_right".into(),
                "_child".into(),
                "_weak".into(),
                "_thread".into()
            ])
        );
        assert_eq!(d.weak_exports, BTreeSet::from(["_weak".into()]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn install_name_parses_tbd_v3_v4_yaml_and_v5_json() {
        let v3 = "--- !tapi-tbd-v3\narchs: [ x86_64, arm64 ]\nplatform: macosx\ninstall-name: '/usr/lib/libv3.dylib'\nexports:\n  - archs: [ arm64 ]\n    symbols: [ _foo ]\n...\n";
        assert_eq!(install_name_from_str(v3).unwrap(), "/usr/lib/libv3.dylib");

        let v4 = "\u{feff}# leading comment\n--- !tapi-tbd\ntbd-version: 4\ntargets: [ x86_64-macos,\n  arm64-macos ]\ninstall-name: \"/usr/lib/libv4.dylib\" # trailing comment\nexports:\n  - targets: [ arm64-macos ]\n    symbols: [ _bar ]\n--- !tapi-tbd\ntbd-version: 4\ninstall-name: '/usr/lib/libsecond.dylib'\n";
        assert_eq!(install_name_from_str(v4).unwrap(), "/usr/lib/libv4.dylib");

        // Nested `install-name:` in a sub-mapping must not shadow a missing top-level key.
        let nested_only = "--- !tapi-tbd\ntbd-version: 4\nmeta:\n  install-name: '/wrong.dylib'\n";
        assert!(install_name_from_str(nested_only).is_err());

        // TBD v5 JSON with multiple target-filtered install_names and JSON slash escapes.
        let v5 = r#"{
            "tapi_tbd_version": 5,
            "main_library": {
                "install_names": [
                    { "name": "/usr/lib/libx86.dylib", "targets": ["x86_64-macos"] },
                    { "name": "\/usr\/lib\/libv5.dylib", "targets": ["arm64-macos", "arm64e-macos"] }
                ],
                "target_info": [
                    { "min_deployment": "14.0", "target": "arm64-macos" }
                ]
            }
        }"#;
        assert_eq!(install_name_from_str(v5).unwrap(), "/usr/lib/libv5.dylib");

        // TBD v5 JSON without per-entry targets applies to all targets.
        let v5_all = r#"{
            "tapi_tbd_version": 5,
            "main_library": {
                "install_names": [
                    { "name": "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation" }
                ]
            }
        }"#;
        assert_eq!(
            install_name_from_str(v5_all).unwrap(),
            "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation"
        );

        // Reject invalid TBD v5 JSON inputs.
        for bad in [
            r#"{"tapi_tbd_version": 6, "main_library": {"install_names": [{"name": "/a"}]}}"#,
            r#"{"tapi_tbd_version": 5, "main_library": {"install_names": []}}"#,
            r#"{"tapi_tbd_version": 5, "main_library": {"install_names": [{"name": "/x", "targets": ["x86_64-macos"]}]}}"#,
            r#"{"tapi_tbd_version": 5, "main_library": {"install_names": [{"name": "/ok"}, {"name": 42}]}}"#,
            r#"{"tapi_tbd_version": 5, "main_library": {}}"#,
            r#"{"tapi_tbd_version": 5, "main_library": {"install_names": [{"name": "/a"}]}} trailing"#,
            "install-name: 42\n",
            "install-name: ''\n",
        ] {
            assert!(install_name_from_str(bad).is_err(), "accepted: {bad}");
        }
    }
}
