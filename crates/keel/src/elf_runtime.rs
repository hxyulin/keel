//! Hosted Linux link inputs: GNU library scripts such as glibc's `libc.so`,
//! and the C runtime objects a C driver places around user objects.

use std::path::{Path, PathBuf};

/// One input named by a library script.
#[derive(Debug, PartialEq)]
pub(crate) enum ScriptItem {
    StartGroup,
    EndGroup,
    /// `AS_NEEDED (`, and its closing parenthesis.
    StartAsNeeded,
    EndAsNeeded,
    Path(String),
    Library(String),
}

/// Reads `bytes` (from `path`) as a GNU library script. Returns `Ok(None)` for
/// ELF files, archives and anything else that does not start with a script
/// command.
pub(crate) fn library_script_from_bytes(
    path: &Path,
    bytes: &[u8],
) -> Result<Option<Vec<ScriptItem>>, String> {
    if bytes.len() < 4 || &bytes[..4] == b"\x7fELF" || bytes.starts_with(b"!<") {
        return Ok(None);
    }
    // glibc's scripts are a few hundred bytes; anything far larger is not one.
    let prefix = &bytes[..bytes.len().min(64 * 1024 + 4)];
    let Ok(text) = std::str::from_utf8(prefix) else {
        return Ok(None);
    };
    parse_library_script(text).map_err(|e| format!("{}: {e}", path.display()))
}

fn tokens(text: &str) -> Result<Vec<&str>, String> {
    let mut out = Vec::new();
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Ok(out);
        }
        if let Some(comment) = rest.strip_prefix("/*") {
            let end = comment.find("*/").ok_or("unterminated comment")?;
            rest = &comment[end + 2..];
        } else if rest.starts_with(['(', ')', ',']) {
            out.push(&rest[..1]);
            rest = &rest[1..];
        } else {
            let end = rest
                .find(|c: char| c.is_whitespace() || "(),".contains(c))
                .unwrap_or(rest.len());
            out.push(&rest[..end]);
            rest = &rest[end..];
        }
    }
}

/// Parses the subset of GNU ld script syntax that library scripts use:
/// `INPUT`, `GROUP`, `AS_NEEDED`, and the ignored `OUTPUT_FORMAT` and
/// `OUTPUT_ARCH`. Returns `Ok(None)` when the text does not start with one of
/// these commands.
pub(crate) fn parse_library_script(text: &str) -> Result<Option<Vec<ScriptItem>>, String> {
    let tokens = tokens(text)?;
    let commands = ["INPUT", "GROUP", "OUTPUT_FORMAT", "OUTPUT_ARCH"];
    if !tokens.first().is_some_and(|t| commands.contains(t)) {
        return Ok(None);
    }
    let mut items = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        let command = tokens[at];
        if tokens.get(at + 1) != Some(&"(") {
            return Err(format!("expected `(` after `{command}`"));
        }
        let close = tokens[at..]
            .iter()
            .position(|t| *t == ")")
            .map(|i| at + i)
            .ok_or_else(|| format!("unterminated `{command}`"))?;
        match command {
            "OUTPUT_FORMAT" | "OUTPUT_ARCH" => at = close + 1,
            "INPUT" | "GROUP" => {
                let group = command == "GROUP";
                if group {
                    items.push(ScriptItem::StartGroup);
                }
                at += 2;
                let mut depth = 0;
                loop {
                    match tokens.get(at).copied() {
                        None => return Err(format!("unterminated `{command}`")),
                        Some(")") if depth == 0 => break,
                        Some(")") => {
                            depth -= 1;
                            items.push(ScriptItem::EndAsNeeded);
                        }
                        Some(",") => {}
                        Some("AS_NEEDED") if tokens.get(at + 1) == Some(&"(") => {
                            items.push(ScriptItem::StartAsNeeded);
                            depth += 1;
                            at += 1;
                        }
                        Some(name) if name == "(" || commands.contains(&name) => {
                            return Err(format!("unexpected `{name}` in `{command}`"));
                        }
                        Some(name) => items.push(match name.strip_prefix("-l") {
                            Some(library) => ScriptItem::Library(library.into()),
                            None => ScriptItem::Path(name.into()),
                        }),
                    }
                    at += 1;
                }
                if group {
                    items.push(ScriptItem::EndGroup);
                }
                at += 1;
            }
            other => return Err(format!("unsupported library script command `{other}`")),
        }
    }
    Ok(Some(items))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Whether an ELF relocatable object defines global `main` and/or `_start`,
/// checked in a single symbol-table pass.
pub(crate) fn entry_symbols(bytes: &[u8]) -> (bool, bool) {
    use object::{Object, ObjectSymbol};
    // Only relocatable objects: e_type is ET_REL.
    if bytes.len() < 18 || &bytes[..4] != b"\x7fELF" || bytes[16..18] != [1, 0] {
        return (false, false);
    }
    if !contains_bytes(bytes, b"main") && !contains_bytes(bytes, b"_start") {
        return (false, false);
    }
    let Ok(file) = object::File::parse(bytes) else {
        return (false, false);
    };
    let mut has_main = false;
    let mut has_start = false;
    for s in file.symbols() {
        // Hand-written labels such as `_start` are usually STT_NOTYPE,
        // which `is_definition` excludes.
        if !s.is_undefined() && s.is_global() {
            match s.name() {
                Ok("main") => has_main = true,
                Ok("_start") => has_start = true,
                _ => {}
            }
            if has_main && has_start {
                break;
            }
        }
    }
    (has_main, has_start)
}

/// The C runtime objects for a hosted link. A position-independent
/// executable uses the `Scrt1.o`, `crtbeginS.o` and `crtendS.o` variants, and
/// a shared library the last two without a startup object.
pub(crate) struct Startup {
    /// `crt1.o`, `crti.o` and, when GCC's runtime is installed, `crtbegin.o`.
    pub before: Vec<PathBuf>,
    /// `crtend.o` when available, then `crtn.o`.
    pub after: Vec<PathBuf>,
    /// GCC's `libgcc.a`, searched after the C library when installed.
    pub libgcc: Option<PathBuf>,
}

/// Finds the C runtime objects under `root` the way a GCC-compatible driver
/// does. `crt1.o`, `crti.o` and `crtn.o` come from the library directories;
/// `crtbegin.o`, `crtend.o` and `libgcc.a` come from the newest GCC
/// installation for `arch` when one exists.
pub(crate) fn startup(
    root: &Path,
    directories: &[PathBuf],
    arch: &str,
    pie: bool,
    shared: bool,
) -> Result<Startup, String> {
    let find = |name: &str| {
        directories
            .iter()
            .map(|d| d.join(name))
            .find(|p| p.is_file())
            .ok_or_else(|| {
                format!(
                    "C runtime object `{name}` not found under {}; pass --sysroot, or -nostdlib for a freestanding link",
                    root.display()
                )
            })
    };
    let gcc = gcc_directory(root, arch);
    let gcc_file = |name: &str| gcc.as_ref().map(|d| d.join(name)).filter(|p| p.is_file());
    let s = if pie || shared { "S" } else { "" };
    let mut before = Vec::new();
    if !shared {
        before.push(find(&format!("{s}crt1.o"))?);
    }
    before.push(find("crti.o")?);
    before.extend(gcc_file(&format!("crtbegin{s}.o")));
    let mut after = Vec::from_iter(gcc_file(&format!("crtend{s}.o")));
    after.push(find("crtn.o")?);
    Ok(Startup {
        before,
        after,
        libgcc: gcc_file("libgcc.a"),
    })
}

/// The newest `lib/gcc/<triple>/<version>` directory that holds `crtbegin.o`.
fn gcc_directory(root: &Path, arch: &str) -> Option<PathBuf> {
    let version = |path: &Path| -> Vec<u32> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        name.split('.').map(|p| p.parse().unwrap_or(0)).collect()
    };
    ["usr/lib/gcc", "usr/lib64/gcc", "lib/gcc"]
        .iter()
        .filter_map(|base| std::fs::read_dir(root.join(base)).ok())
        .flatten()
        .flatten()
        .filter(|triple| {
            let name = triple.file_name();
            let name = name.to_string_lossy();
            name.starts_with(&format!("{arch}-")) && name.contains("linux")
        })
        .filter_map(|triple| std::fs::read_dir(triple.path()).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| dir.join("crtbegin.o").is_file())
        .max_by_key(|dir| version(dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ScriptItem::*;

    #[test]
    fn glibc_scripts_expand_to_groups_of_concrete_inputs() {
        let libc = "/* GNU ld script\n   Use the shared library, but some functions are only in\n   the static library, so try that secondarily.  */\nOUTPUT_FORMAT(elf64-x86-64)\nGROUP ( /lib/x86_64-linux-gnu/libc.so.6 /usr/lib/x86_64-linux-gnu/libc_nonshared.a  AS_NEEDED ( /lib64/ld-linux-x86-64.so.2 ) )\n";
        assert_eq!(
            parse_library_script(libc).unwrap().unwrap(),
            [
                StartGroup,
                Path("/lib/x86_64-linux-gnu/libc.so.6".into()),
                Path("/usr/lib/x86_64-linux-gnu/libc_nonshared.a".into()),
                StartAsNeeded,
                Path("/lib64/ld-linux-x86-64.so.2".into()),
                EndAsNeeded,
                EndGroup,
            ]
        );
        assert_eq!(
            parse_library_script("INPUT(libfoo.so.1, -lbar)")
                .unwrap()
                .unwrap(),
            [Path("libfoo.so.1".into()), Library("bar".into())]
        );
    }

    #[test]
    fn other_text_is_not_a_library_script() {
        assert_eq!(parse_library_script("SECTIONS { }").unwrap(), None);
        assert_eq!(parse_library_script("").unwrap(), None);
        assert!(parse_library_script("GROUP ( libc.so.6 ").is_err());
        assert!(parse_library_script("INPUT ( a ) SEARCH_DIR ( b )").is_err());
    }
}
