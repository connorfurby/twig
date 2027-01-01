//! Git's object database.
//!
//! Everything Git stores is an object: a *blob* (file contents), a *tree* (a
//! directory listing) or a *commit*. An object's name is the SHA-1 of its
//! contents, so the same file is only ever stored once, and any change to any
//! file changes every name above it, up to the commit.

use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use sha1::{Digest, Sha1};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oid(pub [u8; 20]);

impl Oid {
    pub fn from_hex(s: &str) -> Result<Oid> {
        ensure!(s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()), "'{s}' is not an object id");
        let mut out = [0; 20];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)?;
        }
        Ok(Oid(out))
    }

    pub fn short(&self) -> String {
        self.to_string()[..7].to_owned()
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Blob,
    Tree,
    Commit,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Blob => "blob",
            Kind::Tree => "tree",
            Kind::Commit => "commit",
        }
    }
}

/// The exact bytes Git hashes: "blob 5\0hello".
fn frame(kind: Kind, data: &[u8]) -> Vec<u8> {
    let mut v = format!("{} {}\0", kind.name(), data.len()).into_bytes();
    v.extend_from_slice(data);
    v
}

pub fn hash(kind: Kind, data: &[u8]) -> Oid {
    Oid(Sha1::digest(frame(kind, data)).into())
}

/// Write a file so that readers see the old contents or the new, never a mix.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".twig-{}", std::process::id()));
    fs::write(&tmp, data).and_then(|_| fs::rename(&tmp, path)).with_context(|| format!("writing {}", path.display()))
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(git_dir: &Path) -> Store {
        Store { dir: git_dir.join("objects") }
    }

    fn path(&self, id: Oid) -> PathBuf {
        let hex = id.to_string();
        self.dir.join(&hex[..2]).join(&hex[2..])
    }

    pub fn write(&self, kind: Kind, data: &[u8]) -> Result<Oid> {
        let framed = frame(kind, data);
        let id = Oid(Sha1::digest(&framed).into());
        let path = self.path(id);
        if !path.exists() {
            let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
            z.write_all(&framed)?;
            write_atomic(&path, &z.finish()?)?;
        }
        Ok(id)
    }

    pub fn read(&self, id: Oid) -> Result<(Kind, Vec<u8>)> {
        let raw = fs::read(self.path(id))
            .with_context(|| format!("object {id} not found (twig does not read packed objects)"))?;
        let mut data = Vec::new();
        ZlibDecoder::new(&raw[..]).read_to_end(&mut data).with_context(|| format!("object {id} is corrupt"))?;
        ensure!(Oid(Sha1::digest(&data).into()) == id, "object {id} is corrupt: its contents do not match its name");
        let nul = data.iter().position(|&b| b == 0).context("object has no header")?;
        let header = std::str::from_utf8(&data[..nul])?;
        let (kind, size) = header.split_once(' ').context("bad object header")?;
        let kind = match kind {
            "blob" => Kind::Blob,
            "tree" => Kind::Tree,
            "commit" => Kind::Commit,
            other => bail!("unsupported object type '{other}'"),
        };
        ensure!(size.parse::<usize>()? == data.len() - nul - 1, "object {id} has the wrong length");
        data.drain(..=nul);
        Ok((kind, data))
    }

    fn read_as(&self, id: Oid, want: Kind) -> Result<Vec<u8>> {
        let (kind, data) = self.read(id)?;
        ensure!(kind == want, "{id} is a {}, not a {}", kind.name(), want.name());
        Ok(data)
    }

    pub fn blob(&self, id: Oid) -> Result<Vec<u8>> {
        self.read_as(id, Kind::Blob)
    }

    pub fn commit(&self, id: Oid) -> Result<Commit> {
        Commit::decode(&self.read_as(id, Kind::Commit)?)
    }

    pub fn tree(&self, id: Oid) -> Result<Vec<TreeEntry>> {
        decode_tree(&self.read_as(id, Kind::Tree)?)
    }

    /// Every object whose id starts with `prefix`.
    pub fn find_prefix(&self, prefix: &str) -> Result<Vec<Oid>> {
        let prefix = prefix.to_ascii_lowercase();
        let mut found = Vec::new();
        let Ok(files) = fs::read_dir(self.dir.join(&prefix[..2])) else { return Ok(found) };
        for f in files {
            let hex = format!("{}{}", &prefix[..2], f?.file_name().to_string_lossy());
            if hex.starts_with(&prefix) && hex.len() == 40 {
                found.push(Oid::from_hex(&hex)?);
            }
        }
        Ok(found)
    }
}

pub const MODE_DIR: u32 = 0o040000;
pub const MODE_FILE: u32 = 0o100644;
pub const MODE_EXEC: u32 = 0o100755;
pub const MODE_LINK: u32 = 0o120000;

#[derive(Clone, Debug, PartialEq)]
pub struct TreeEntry {
    pub mode: u32,
    pub name: String,
    pub id: Oid,
}

pub fn encode_tree(mut entries: Vec<TreeEntry>) -> Vec<u8> {
    // Git sorts directories as if their name ended in '/', so "a.txt" comes
    // before the directory "a". Get this wrong and the tree's hash is wrong.
    entries.sort_by_cached_key(|e| format!("{}{}", e.name, if e.mode == MODE_DIR { "/" } else { "" }).into_bytes());
    let mut out = Vec::new();
    for e in entries {
        out.extend_from_slice(format!("{:o} {}\0", e.mode, e.name).as_bytes());
        out.extend_from_slice(&e.id.0);
    }
    out
}

fn decode_tree(mut d: &[u8]) -> Result<Vec<TreeEntry>> {
    let mut out: Vec<TreeEntry> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while !d.is_empty() {
        let space = d.iter().position(|&b| b == b' ').context("bad tree entry")?;
        let nul = d.iter().position(|&b| b == 0).context("bad tree entry")?;
        ensure!(space < nul && d.len() >= nul + 21, "bad tree entry");
        let name = std::str::from_utf8(&d[space + 1..nul])?;
        // A hostile repository could otherwise write outside the work tree.
        ensure!(
            !name.is_empty() && !name.contains('/') && name != "." && name != ".." && !name.eq_ignore_ascii_case(".git"),
            "unsafe name in tree: {name:?}"
        );
        // With a link and a directory of one name, files could land outside too.
        ensure!(seen.insert(name.to_owned()), "duplicate name in tree: {name:?}");
        out.push(TreeEntry {
            mode: u32::from_str_radix(std::str::from_utf8(&d[..space])?, 8)?,
            name: name.to_owned(),
            id: Oid(d[nul + 1..nul + 21].try_into()?),
        });
        d = &d[nul + 21..];
    }
    Ok(out)
}

#[derive(Debug, PartialEq)]
pub struct Commit {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub author: String, // "Name <email> 1700000000 -0600"
    pub committer: String,
    pub message: String,
}

impl Commit {
    pub fn encode(&self) -> Vec<u8> {
        let mut s = format!("tree {}\n", self.tree);
        for p in &self.parents {
            s += &format!("parent {p}\n");
        }
        s += &format!("author {}\ncommitter {}\n\n{}", self.author, self.committer, self.message);
        s.into_bytes()
    }

    fn decode(data: &[u8]) -> Result<Commit> {
        let text = String::from_utf8_lossy(data);
        let (head, message) = text.split_once("\n\n").context("commit has no message")?;
        let (mut tree, mut parents, mut author, mut committer) = (None, vec![], String::new(), String::new());
        for line in head.lines() {
            match line.split_once(' ') {
                Some(("tree", v)) => tree = Some(Oid::from_hex(v)?),
                Some(("parent", v)) => parents.push(Oid::from_hex(v)?),
                Some(("author", v)) => author = v.to_owned(),
                Some(("committer", v)) => committer = v.to_owned(),
                _ => {} // signatures and other headers
            }
        }
        Ok(Commit { tree: tree.context("commit has no tree")?, parents, author, committer, message: message.to_owned() })
    }

    pub fn time(&self) -> i64 {
        self.committer.rsplit(' ').nth(1).and_then(|t| t.parse().ok()).unwrap_or(0)
    }

    pub fn subject(&self) -> &str {
        self.message.lines().next().unwrap_or("")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_git() {
        // printf hello | git hash-object --stdin
        assert_eq!(hash(Kind::Blob, b"hello").to_string(), "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0");
        assert_eq!(hash(Kind::Tree, b"").to_string(), "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    }

    #[test]
    fn directories_sort_with_a_slash() {
        let e = |mode, name: &str| TreeEntry { mode, name: name.into(), id: Oid([0; 20]) };
        let sorted = decode_tree(&encode_tree(vec![e(MODE_DIR, "a"), e(MODE_FILE, "a.txt"), e(MODE_FILE, "a0")])).unwrap();
        let names: Vec<_> = sorted.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "a", "a0"]);
    }

    #[test]
    fn rejects_trees_that_escape() {
        for name in ["..", ".git", ".GIT", ""] {
            let raw = [format!("100644 {name}\0").as_bytes(), &[0; 20]].concat();
            assert!(decode_tree(&raw).is_err(), "{name:?} was accepted");
        }
        let twice = [b"100644 a\0".as_slice(), &[0; 20]].concat().repeat(2);
        assert!(decode_tree(&twice).is_err());
        assert!(decode_tree(b"100644 cut-off\0abc").is_err());
    }
}
