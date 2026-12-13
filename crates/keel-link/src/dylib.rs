//! Reads the link interface of a built arm64 Mach-O dylib: its install name
//! and the names in its dyld export trie.
use crate::{Dylib, Result, SymbolSet, fail};

const ARM64: u32 = 0x0100_000c;

impl Dylib {
    /// The interface of a thin arm64 `MH_DYLIB`, or the arm64 slice of a
    /// universal file. Symbols that a dylib re-exports through
    /// `LC_REEXPORT_DYLIB` without trie entries are not visible.
    pub fn from_macho(name: &str, bytes: &[u8]) -> Result<Self> {
        let image = arm64_slice(bytes).map_err(|e| format!("{name}: {e}"))?;
        read(image).map_err(|e| format!("{name}: {e}").into())
    }
}

fn u32le(b: &[u8], at: usize) -> Result<u32> {
    b.get(at..at + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        .ok_or_else(|| "truncated Mach-O dylib".into())
}

/// The arm64 image of a thin or universal (32- or 64-bit fat) file.
///
/// # Errors
/// Returns an error for a malformed universal header or missing arm64 image.
pub fn arm64_slice(bytes: &[u8]) -> Result<&[u8]> {
    let be32 = |at: usize| -> Result<u64> {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()).into())
            .ok_or_else(|| "truncated universal header".into())
    };
    let be64 = |at: usize| -> Result<u64> {
        bytes
            .get(at..at + 8)
            .map(|b| u64::from_be_bytes(b.try_into().unwrap()))
            .ok_or_else(|| "truncated universal header".into())
    };
    let wide = match bytes.get(..4) {
        Some([0xca, 0xfe, 0xba, 0xbe]) => false,
        Some([0xca, 0xfe, 0xba, 0xbf]) => true,
        _ => return Ok(bytes),
    };
    let count = be32(4)? as usize;
    let entry = if wide { 32 } else { 20 };
    for i in 0..count.min(64) {
        let at = 8 + i * entry;
        if be32(at)? != u64::from(ARM64) || be32(at + 4)? & 0x00ff_ffff != 0 {
            continue;
        }
        let (offset, size) = if wide {
            (be64(at + 8)?, be64(at + 16)?)
        } else {
            (be32(at + 8)?, be32(at + 12)?)
        };
        return usize::try_from(offset)
            .ok()
            .zip(usize::try_from(size).ok())
            .and_then(|(offset, size)| bytes.get(offset..offset.checked_add(size)?))
            .ok_or_else(|| "universal arm64 slice exceeds file".into());
    }
    fail("universal file has no arm64 slice")
}

fn read(b: &[u8]) -> Result<Dylib> {
    if u32le(b, 0)? != 0xfeed_facf || u32le(b, 4)? != ARM64 {
        return fail("not an arm64 Mach-O dylib");
    }
    if u32le(b, 12)? != 6 {
        return fail("not a Mach-O dylib (MH_DYLIB)");
    }
    let count = u32le(b, 16)? as usize;
    let end = 32usize
        .checked_add(u32le(b, 20)? as usize)
        .filter(|&end| end <= b.len())
        .ok_or("Mach-O load commands exceed file")?;
    let mut at = 32;
    let mut install_name = None;
    let mut trie = None;
    for _ in 0..count {
        let kind = u32le(b, at)?;
        let size = u32le(b, at + 4)? as usize;
        if size < 8 || size > end - at {
            return fail("invalid Mach-O load command size");
        }
        let command = &b[at..at + size];
        match kind {
            // LC_ID_DYLIB
            0xd => {
                let offset = u32le(command, 8)? as usize;
                let text = command.get(offset..).ok_or("invalid LC_ID_DYLIB")?;
                let len = text.iter().position(|&c| c == 0).unwrap_or(text.len());
                let name = std::str::from_utf8(&text[..len])
                    .map_err(|_| "LC_ID_DYLIB install name is not UTF-8")?;
                install_name = Some(name.to_owned());
            }
            // LC_DYLD_INFO and LC_DYLD_INFO_ONLY, then LC_DYLD_EXPORTS_TRIE.
            0x22 | 0x8000_0022 => trie = Some((u32le(command, 40)?, u32le(command, 44)?)),
            0x8000_0033 => trie = Some((u32le(command, 8)?, u32le(command, 12)?)),
            _ => {}
        }
        at += size;
    }
    let install_name = install_name.ok_or("dylib has no LC_ID_DYLIB")?;
    let mut exports = SymbolSet::default();
    let mut weak_exports = SymbolSet::default();
    if let Some((offset, size)) = trie.filter(|&(_, size)| size != 0) {
        let trie = b
            .get(offset as usize..offset as usize + size as usize)
            .ok_or("export trie exceeds file")?;
        let mut export = exports.inserter();
        let mut weak = weak_exports.inserter();
        walk(trie, |name, flags| {
            export(name);
            if flags & 4 != 0 {
                weak(name);
            }
        })?;
    }
    Ok(Dylib {
        install_name,
        exports,
        weak_exports,
    })
}

fn uleb(b: &[u8], at: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*at).ok_or("truncated export trie")?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    fail("export trie number exceeds 64 bits")
}

/// Calls `found` with each terminal's name and flags. Every node is visited
/// at most once, so a malformed trie with cycles still terminates.
fn walk(trie: &[u8], mut found: impl FnMut(&str, u64)) -> Result<()> {
    let mut visited = vec![false; trie.len()];
    let mut pending = vec![(0usize, Vec::new())];
    while let Some((node, name)) = pending.pop() {
        if std::mem::replace(
            visited
                .get_mut(node)
                .ok_or("export trie edge exceeds trie")?,
            true,
        ) {
            return fail("export trie node is reachable twice");
        }
        let mut at = node;
        let terminal = uleb(trie, &mut at)? as usize;
        let children = at.checked_add(terminal).ok_or("invalid export trie")?;
        if terminal != 0 {
            let flags = uleb(trie, &mut at)?;
            let name = std::str::from_utf8(&name).map_err(|_| "export name is not UTF-8")?;
            found(name, flags);
        }
        at = children;
        let count = *trie.get(at).ok_or("truncated export trie")?;
        at += 1;
        for _ in 0..count {
            let len = trie
                .get(at..)
                .and_then(|rest| rest.iter().position(|&c| c == 0))
                .ok_or("truncated export trie edge")?;
            let mut child = name.clone();
            child.extend_from_slice(&trie[at..at + len]);
            at += len + 1;
            let offset = uleb(trie, &mut at)? as usize;
            pending.push((offset, child));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_terminals_and_rejects_cycles() {
        // Root: no terminal, edges "_a" -> 11 and "_b" -> 15.
        // Node 11: terminal [weak flag, address 0], no children.
        // Node 15: terminal [regular, address 0], no children.
        let trie = [
            0, 2, b'_', b'a', 0, 11, b'_', b'b', 0, 15, 0, 2, 4, 0, 0, 2, 0, 0, 0,
        ];
        let mut found = Vec::new();
        walk(&trie, |name, flags| found.push((name.to_owned(), flags))).unwrap();
        found.sort();
        assert_eq!(found, [("_a".into(), 4), ("_b".into(), 0)]);
        let cycle = [0, 1, b'x', 0, 0];
        assert!(walk(&cycle, |_, _| {}).is_err());
        assert!(arm64_slice(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 0]).is_err());
    }
}
