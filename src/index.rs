//! The staging area: `.git/index`, version 2.
//!
//! A sorted list of every tracked path with its blob id. It also caches each
//! file's size and modification time, so `status` can skip re-reading files
//! that have not changed.

use crate::object::{Oid, write_atomic};
use anyhow::{Context, Result, ensure};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The fields of stat() that Git records, in file order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stat {
    ctime: (u32, u32),
    mtime: (u32, u32),
    dev: u32,
    ino: u32,
    uid: u32,
    gid: u32,
    size: u32,
}

impl Stat {
    pub fn of(m: &Metadata) -> Stat {
        Stat {
            ctime: (m.ctime() as u32, m.ctime_nsec() as u32),
            mtime: (m.mtime() as u32, m.mtime_nsec() as u32),
            dev: m.dev() as u32,
            ino: m.ino() as u32,
            uid: m.uid(),
            gid: m.gid(),
            size: m.len() as u32,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub mode: u32,
    pub id: Oid,
    pub stat: Stat,
}

#[derive(Default)]
pub struct Index {
    pub entries: BTreeMap<String, Entry>,
    written: (u32, u32),
}

impl Index {
    pub fn load(path: &Path) -> Result<Index> {
        if !path.exists() {
            return Ok(Index::default());
        }
        let data = fs::read(path)?;
        let m = fs::metadata(path)?;
        let entries = parse(&data).context("reading .git/index")?;
        Ok(Index { entries, written: (m.mtime() as u32, m.mtime_nsec() as u32) })
    }

    /// Whether the cached stat proves the file is unchanged.
    ///
    /// A file edited in the same instant the index was written could keep the
    /// same size and time, so anything as new as the index is re-read. Git
    /// calls this the "racy" case.
    pub fn is_fresh(&self, e: &Entry, now: &Stat) -> bool {
        e.stat == *now && now.mtime < self.written
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut d = b"DIRC".to_vec();
        d.extend(2u32.to_be_bytes());
        d.extend((self.entries.len() as u32).to_be_bytes());
        for (name, e) in &self.entries {
            let start = d.len();
            let s = &e.stat;
            for n in [s.ctime.0, s.ctime.1, s.mtime.0, s.mtime.1, s.dev, s.ino, e.mode, s.uid, s.gid, s.size] {
                d.extend(n.to_be_bytes());
            }
            d.extend(e.id.0);
            d.extend((name.len().min(0xfff) as u16).to_be_bytes());
            d.extend(name.as_bytes());
            // 1 to 8 NULs, so that each entry's length is a multiple of 8.
            let padded = (d.len() - start) / 8 * 8 + 8;
            d.resize(start + padded, 0);
        }
        let sum = Sha1::digest(&d);
        d.extend(sum);
        write_atomic(path, &d)
    }

    /// Paths inside directory `dir`, or all of them for "".
    pub fn under<'a>(&'a self, dir: &'a str) -> impl Iterator<Item = &'a String> {
        self.entries.keys().filter(move |p| is_under(p, dir))
    }
}

pub fn is_under(path: &str, dir: &str) -> bool {
    dir.is_empty() || path == dir || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

fn parse(data: &[u8]) -> Result<BTreeMap<String, Entry>> {
    ensure!(data.len() >= 32 && &data[..4] == b"DIRC", "not an index file");
    let (body, sum) = data.split_at(data.len() - 20);
    ensure!(Sha1::digest(body).as_slice() == sum, "checksum mismatch");
    let u32_at = |at: usize| -> Result<u32> {
        Ok(u32::from_be_bytes(body.get(at..at + 4).context("file is cut short")?.try_into()?))
    };
    ensure!(u32_at(4)? == 2, "only index version 2 is supported");
    let mut entries = BTreeMap::new();
    let mut at = 12;
    for _ in 0..u32_at(8)? {
        let mut f = [0; 10];
        for (i, v) in f.iter_mut().enumerate() {
            *v = u32_at(at + 4 * i)?;
        }
        let id = Oid(body.get(at + 40..at + 60).context("file is cut short")?.try_into()?);
        let flags = u16::from_be_bytes(body.get(at + 60..at + 62).context("file is cut short")?.try_into()?);
        ensure!(flags & 0x3000 == 0, "the index contains merge conflicts");
        let rest = &body[at + 62..];
        let len = rest.iter().position(|&b| b == 0).context("file is cut short")?;
        let name = std::str::from_utf8(&rest[..len])?.to_owned();
        let stat = Stat {
            ctime: (f[0], f[1]), mtime: (f[2], f[3]), dev: f[4], ino: f[5], uid: f[7], gid: f[8], size: f[9],
        };
        entries.insert(name, Entry { mode: f[6], id, stat });
        at += (62 + len) / 8 * 8 + 8;
    }
    Ok(entries)
}
