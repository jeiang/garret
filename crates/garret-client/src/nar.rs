//! Serialises a store path as a Nix archive (NAR), byte for byte what
//! `nix nar pack` prints.

use std::{
    fs,
    io::{self, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::PermissionsExt,
    },
    path::Path,
};

/// Nix on macOS appends this and a number to a name that differs from a
/// sibling only in case. The archive holds the original name.
const CASE_HACK: &[u8] = b"~nix~case~hack~";

/// Writes `path` to `out` as a NAR.
pub(crate) fn write(path: &Path, out: &mut impl Write) -> io::Result<()> {
    string(out, b"nix-archive-1")?;
    node(path, out)
}

fn node(path: &Path, out: &mut impl Write) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let kind = meta.file_type();
    strings(out, &[b"(", b"type"])?;
    if kind.is_symlink() {
        let target = fs::read_link(path)?;
        strings(out, &[b"symlink", b"target", target.as_os_str().as_bytes()])?;
    } else if kind.is_dir() {
        string(out, b"directory")?;
        let mut entries = fs::read_dir(path)?
            .map(|entry| entry.map(|e| (archive_name(e.file_name().into_vec()), e.path())))
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable();
        for (name, child) in &entries {
            strings(out, &[b"entry", b"(", b"name", name, b"node"])?;
            node(child, out)?;
            string(out, b")")?;
        }
    } else if kind.is_file() {
        string(out, b"regular")?;
        if meta.permissions().mode() & 0o100 != 0 {
            strings(out, &[b"executable", b""])?;
        }
        string(out, b"contents")?;
        let size = meta.len();
        out.write_all(&size.to_le_bytes())?;
        io::copy(&mut fs::File::open(path)?.take(size), out)?;
        pad(out, size)?;
    } else {
        return Err(io::Error::other(format!(
            "{} is not a file, directory or symlink",
            path.display()
        )));
    }
    string(out, b")")
}

fn archive_name(mut name: Vec<u8>) -> Vec<u8> {
    if cfg!(target_os = "macos")
        && let Some(at) = name.windows(CASE_HACK.len()).position(|w| w == CASE_HACK)
    {
        name.truncate(at);
    }
    name
}

fn strings(out: &mut impl Write, strings: &[&[u8]]) -> io::Result<()> {
    strings.iter().try_for_each(|s| string(out, s))
}

/// A NAR string: its length as 8 little-endian bytes, then the string padded
/// with zeros to a multiple of 8.
fn string(out: &mut impl Write, s: &[u8]) -> io::Result<()> {
    out.write_all(&(s.len() as u64).to_le_bytes())?;
    out.write_all(s)?;
    pad(out, s.len() as u64)
}

fn pad(out: &mut impl Write, len: u64) -> io::Result<()> {
    out.write_all(&[0; 8][..(len.wrapping_neg() % 8) as usize])
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// The strings a NAR is made of, checking each one's length and padding.
    fn parse(mut nar: &[u8]) -> Vec<String> {
        let mut strings = Vec::new();
        while let Some((len, rest)) = nar.split_first_chunk() {
            let len = u64::from_le_bytes(*len) as usize;
            let (padded, rest) = rest.split_at(len.next_multiple_of(8));
            assert!(padded[len..].iter().all(|b| *b == 0));
            strings.push(String::from_utf8(padded[..len].to_vec()).unwrap());
            nar = rest;
        }
        assert!(nar.is_empty());
        strings
    }

    /// The expected strings are what `nix nar pack` prints for this tree.
    #[test]
    fn a_tree_serialises_as_nix_does_it() {
        let root = crate::testing::scratch_dir();
        fs::write(root.join("B"), "x\n").unwrap();
        fs::set_permissions(root.join("B"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("B", root.join("a")).unwrap();
        let b = if cfg!(target_os = "macos") {
            "b~nix~case~hack~1"
        } else {
            "b"
        };
        fs::write(root.join(b), "").unwrap();
        fs::create_dir(root.join("c")).unwrap();

        let mut nar = Vec::new();
        write(&root, &mut nar).unwrap();
        let expected = "nix-archive-1 ( type directory \
            entry ( name B node ( type regular executable  contents x\n ) ) \
            entry ( name a node ( type symlink target B ) ) \
            entry ( name b node ( type regular contents  ) ) \
            entry ( name c node ( type directory ) ) )";
        assert_eq!(parse(&nar), expected.split(' ').collect::<Vec<_>>());
    }
}
