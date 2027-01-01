//! Ties objects, the index, branches and the files on disk together.

use crate::index::{Entry, Index, Stat, is_under};
use crate::object::*;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::{ffi::OsStrExt, fs::{PermissionsExt, symlink}};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Path -> (mode, blob). The flat view of a tree.
pub type Files = BTreeMap<String, (u32, Oid)>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    Added,
    Modified,
    Deleted,
}

#[derive(Default, Debug)]
pub struct Status {
    pub staged: BTreeMap<String, Change>,
    pub unstaged: BTreeMap<String, Change>,
    pub untracked: BTreeSet<String>,
}

pub struct Repo {
    pub root: PathBuf,
    pub git: PathBuf,
    pub store: Store,
}

impl Repo {
    pub fn init(dir: &Path) -> Result<PathBuf> {
        fs::create_dir_all(dir)?;
        let git = dir.canonicalize()?.join(".git");
        for d in ["objects/info", "objects/pack", "refs/heads", "refs/tags"] {
            fs::create_dir_all(git.join(d))?;
        }
        if !git.join("HEAD").exists() {
            fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
            fs::write(git.join("config"), "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n")?;
        }
        Ok(git)
    }

    /// Find the repository containing `from` by walking up, as Git does.
    pub fn open(from: &Path) -> Result<Repo> {
        let from = from.canonicalize()?;
        let root = from.ancestors().find(|d| d.join(".git").is_dir()).context("not inside a repository (run `twig init`)")?;
        let git = root.join(".git");
        Ok(Repo { root: root.to_owned(), store: Store::new(&git), git })
    }

    pub fn index(&self) -> Result<Index> {
        Index::load(&self.git.join("index"))
    }

    pub fn save_index(&self, index: &Index) -> Result<()> {
        index.save(&self.git.join("index"))
    }

    // ---- references ----

    /// The current branch, or None if HEAD points straight at a commit.
    pub fn branch(&self) -> Result<Option<String>> {
        let head = fs::read_to_string(self.git.join("HEAD"))?;
        Ok(head.trim().strip_prefix("ref: refs/heads/").map(str::to_owned))
    }

    fn branch_path(&self, name: &str) -> PathBuf {
        self.git.join("refs/heads").join(name)
    }

    pub fn branches(&self) -> Result<Vec<String>> {
        let base = self.git.join("refs/heads");
        let (mut out, mut dirs) = (vec![], vec![base.clone()]);
        while let Some(d) = dirs.pop() {
            for f in fs::read_dir(d)? {
                let p = f?.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if let Ok(rel) = p.strip_prefix(&base) {
                    out.push(rel.to_string_lossy().into_owned());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn read_branch(&self, name: &str) -> Result<Option<Oid>> {
        match fs::read_to_string(self.branch_path(name)) {
            Ok(s) => Ok(Some(Oid::from_hex(s.trim())?)),
            Err(_) => Ok(None),
        }
    }

    /// The commit HEAD refers to; None before the first commit.
    pub fn head(&self) -> Result<Option<Oid>> {
        match self.branch()? {
            Some(b) => self.read_branch(&b),
            None => Ok(Some(Oid::from_hex(fs::read_to_string(self.git.join("HEAD"))?.trim())?)),
        }
    }

    /// Resolve "HEAD", a branch, or a full or shortened id, with optional ~n.
    pub fn resolve(&self, rev: &str) -> Result<Oid> {
        let (base, back) = match rev.split_once('~') {
            Some((b, "")) => (b, 1),
            Some((b, n)) => (b, n.parse().with_context(|| format!("bad revision '{rev}'"))?),
            None => (rev, 0),
        };
        let mut id = if base == "HEAD" {
            self.head()?.context("there are no commits yet")?
        } else if let Some(id) = valid_ref(base).then(|| self.read_branch(base)).transpose()?.flatten() {
            id
        } else if (4..=40).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_hexdigit()) {
            match self.store.find_prefix(base)?[..] {
                [id] => id,
                [] => bail!("unknown revision '{base}'"),
                _ => bail!("'{base}' is ambiguous"),
            }
        } else {
            bail!("unknown revision '{base}'");
        };
        for _ in 0..back {
            id = *self.store.commit(id)?.parents.first().with_context(|| format!("'{rev}' goes back past the first commit"))?;
        }
        Ok(id)
    }

    pub fn create_branch(&self, name: &str, at: Oid) -> Result<()> {
        ensure!(valid_ref(name), "'{name}' is not a valid branch name");
        ensure!(self.read_branch(name)?.is_none(), "branch '{name}' already exists");
        self.store.commit(at)?;
        write_atomic(&self.branch_path(name), format!("{at}\n").as_bytes())
    }

    pub fn delete_branch(&self, name: &str) -> Result<()> {
        ensure!(self.branch()?.as_deref() != Some(name), "cannot delete the current branch");
        ensure!(valid_ref(name), "'{name}' is not a valid branch name");
        let tip = self.read_branch(name)?.with_context(|| format!("no branch '{name}'"))?;
        let head = self.head()?.context("there are no commits yet")?;
        ensure!(self.history(head)?.iter().any(|(id, _)| *id == tip), "branch '{name}' has commits that are not in HEAD");
        Ok(fs::remove_file(self.branch_path(name))?)
    }

    // ---- paths ----

    /// Turn a path the user typed into one relative to the root.
    pub fn relative(&self, p: &Path) -> Result<String> {
        let mut out = PathBuf::new();
        for c in std::path::absolute(p)?.components() {
            match c {
                Component::ParentDir => { out.pop(); }
                c => out.push(c),
            }
        }
        // Resolve links in the parent, but not a link in the last component.
        if let (Some(dir), Some(name)) = (out.parent().and_then(|d| d.canonicalize().ok()), out.file_name()) {
            out = dir.join(name);
        }
        let rel = out.strip_prefix(&self.root).with_context(|| format!("{} is outside the repository", p.display()))?;
        Ok(rel.to_str().context("paths must be UTF-8")?.to_owned())
    }

    /// Every file under `dir` that is not ignored. Tracked files always count.
    fn walk(&self, dir: &str, tracked: &Index) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let ignore = self.ignore_rules(dir)?;
        self.walk_into(dir, &ignore, tracked, &mut out)?;
        out.sort();
        Ok(out)
    }

    fn walk_into(&self, rel: &str, rules: &[Rule], tracked: &Index, out: &mut Vec<String>) -> Result<()> {
        let full = self.root.join(rel);
        let meta = match fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let ignored = !rel.is_empty() && is_ignored(rules, rel, meta.is_dir());
        if !meta.is_dir() {
            if (meta.is_file() || meta.is_symlink()) && (!ignored || tracked.entries.contains_key(rel)) {
                out.push(rel.to_owned());
            }
            return Ok(());
        }
        if ignored && tracked.under(rel).next().is_none() {
            return Ok(());
        }
        let mut rules = rules.to_vec();
        if !rel.is_empty() {
            rules.extend(load_ignore(&full, rel));
        }
        for f in fs::read_dir(&full)? {
            let name = f?.file_name();
            if name == ".git" {
                continue;
            }
            let name = name.to_str().context("paths must be UTF-8")?;
            self.walk_into(&join(rel, name), &rules, tracked, out)?;
        }
        Ok(())
    }

    /// Rules from the root down to the parent of `dir`.
    fn ignore_rules(&self, dir: &str) -> Result<Vec<Rule>> {
        let mut rules = load_ignore(&self.root, "");
        for (i, _) in dir.match_indices('/') {
            rules.extend(load_ignore(&self.root.join(&dir[..i]), &dir[..i]));
        }
        Ok(rules)
    }

    // ---- staging and committing ----

    fn read_file(&self, rel: &str) -> Result<(u32, Vec<u8>, Stat)> {
        let p = self.root.join(rel);
        let m = fs::symlink_metadata(&p)?;
        let (mode, data) = if m.is_symlink() {
            (MODE_LINK, fs::read_link(&p)?.as_os_str().as_bytes().to_vec())
        } else {
            let exec = m.permissions().mode() & 0o100 != 0;
            (if exec { MODE_EXEC } else { MODE_FILE }, fs::read(&p).with_context(|| format!("reading {rel}"))?)
        };
        Ok((mode, data, Stat::of(&m)))
    }

    /// Stage everything under the given paths, including deletions.
    pub fn add(&self, paths: &[PathBuf]) -> Result<()> {
        let mut index = self.index()?;
        for p in paths {
            let rel = self.relative(p)?;
            let found = self.walk(&rel, &index)?;
            let gone: Vec<String> = index.under(&rel).filter(|t| found.binary_search(t).is_err()).cloned().collect();
            ensure!(
                !found.is_empty() || !gone.is_empty() || self.root.join(&rel).is_dir(),
                "'{}' did not match any files, or is ignored", p.display()
            );
            for g in gone {
                index.entries.remove(&g);
            }
            for f in found {
                let (mode, data, stat) = self.read_file(&f)?;
                let id = self.store.write(Kind::Blob, &data)?;
                // A file may replace a directory of the same name, or the reverse.
                index.entries.retain(|k, _| k == &f || (!is_under(k, &f) && !is_under(&f, k)));
                index.entries.insert(f, Entry { mode, id, stat });
            }
        }
        self.save_index(&index)
    }

    /// Store the index as nested tree objects, bottom up.
    pub fn write_tree(&self, index: &Index) -> Result<Oid> {
        let files: Vec<_> = index.entries.iter().map(|(p, e)| (p.as_str(), e)).collect();
        self.write_subtree(&files)
    }

    fn write_subtree(&self, files: &[(&str, &Entry)]) -> Result<Oid> {
        let mut entries = Vec::new();
        let mut dirs: BTreeMap<&str, Vec<(&str, &Entry)>> = BTreeMap::new();
        for &(path, e) in files {
            match path.split_once('/') {
                Some((dir, rest)) => dirs.entry(dir).or_default().push((rest, e)),
                None => entries.push(TreeEntry { mode: e.mode, name: path.into(), id: e.id }),
            }
        }
        for (name, files) in dirs {
            entries.push(TreeEntry { mode: MODE_DIR, name: name.into(), id: self.write_subtree(&files)? });
        }
        self.store.write(Kind::Tree, &encode_tree(entries))
    }

    pub fn commit(&self, message: &str) -> Result<Oid> {
        ensure!(!message.trim().is_empty(), "the commit message is empty");
        let index = self.index()?;
        let tree = self.write_tree(&index)?;
        let head = self.head()?;
        match head {
            Some(h) => ensure!(self.store.commit(h)?.tree != tree, "nothing to commit"),
            None => ensure!(!index.entries.is_empty(), "nothing to commit (use `twig add`)"),
        }
        let commit = Commit {
            tree,
            parents: head.into_iter().collect(),
            author: signature("AUTHOR")?,
            committer: signature("COMMITTER")?,
            message: format!("{}\n", message.trim_end()),
        };
        let id = self.store.write(Kind::Commit, &commit.encode())?;
        let target = match self.branch()? {
            Some(b) => self.branch_path(&b),
            None => self.git.join("HEAD"),
        };
        write_atomic(&target, format!("{id}\n").as_bytes())?;
        Ok(id)
    }

    /// Every commit reachable from `from`, newest first.
    pub fn history(&self, from: Oid) -> Result<Vec<(Oid, Commit)>> {
        let first = self.store.commit(from)?;
        let mut queue = BinaryHeap::from([(first.time(), from)]);
        let (mut seen, mut out) = (HashSet::from([from]), vec![]);
        while let Some((_, id)) = queue.pop() {
            let c = self.store.commit(id)?;
            for &p in &c.parents {
                if seen.insert(p) {
                    queue.push((self.store.commit(p)?.time(), p));
                }
            }
            out.push((id, c));
        }
        Ok(out)
    }

    // ---- comparing and switching ----

    pub fn files_in(&self, commit: Oid) -> Result<Files> {
        let mut out = Files::new();
        let mut stack = vec![(String::new(), self.store.commit(commit)?.tree)];
        while let Some((dir, id)) = stack.pop() {
            for e in self.store.tree(id)? {
                let path = join(&dir, &e.name);
                if e.mode == MODE_DIR {
                    stack.push((path, e.id));
                } else {
                    out.insert(path, (e.mode, e.id));
                }
            }
        }
        Ok(out)
    }

    pub fn status(&self) -> Result<Status> {
        let index = self.index()?;
        let head = self.head()?.map(|h| self.files_in(h)).transpose()?.unwrap_or_default();
        let mut s = Status::default();
        for (p, e) in &index.entries {
            match head.get(p) {
                None => { s.staged.insert(p.clone(), Change::Added); }
                Some(&old) if old != (e.mode, e.id) => { s.staged.insert(p.clone(), Change::Modified); }
                _ => {}
            }
            if let Some(c) = self.worktree_change(&index, p, e)? {
                s.unstaged.insert(p.clone(), c);
            }
        }
        for p in head.keys().filter(|p| !index.entries.contains_key(*p)) {
            s.staged.insert(p.clone(), Change::Deleted);
        }
        s.untracked = self.walk("", &index)?.into_iter().filter(|p| !index.entries.contains_key(p)).collect();
        Ok(s)
    }

    fn worktree_change(&self, index: &Index, path: &str, e: &Entry) -> Result<Option<Change>> {
        match fs::symlink_metadata(self.root.join(path)) {
            Ok(m) if m.is_dir() => return Ok(Some(Change::Deleted)),
            Ok(m) if index.is_fresh(e, &Stat::of(&m)) => return Ok(None),
            Ok(_) => {}
            Err(_) => return Ok(Some(Change::Deleted)),
        }
        let (mode, data, _) = self.read_file(path)?;
        Ok(((mode, hash(Kind::Blob, &data)) != (e.mode, e.id)).then_some(Change::Modified))
    }

    /// A working file's mode and contents, or None if it is missing.
    pub fn working_side(&self, path: &str) -> Result<Option<(u32, Vec<u8>)>> {
        match fs::symlink_metadata(self.root.join(path)) {
            Ok(m) if !m.is_dir() => self.read_file(path).map(|(mode, data, _)| Some((mode, data))),
            _ => Ok(None),
        }
    }

    /// Move to a branch or commit. Nothing on disk changes unless every check
    /// passes first, and uncommitted work is never overwritten.
    pub fn checkout(&self, rev: &str) -> Result<String> {
        let id = self.resolve(rev)?;
        let target = self.files_in(id)?;
        let mut index = self.index()?;
        let head = self.head()?.map(|h| self.files_in(h)).transpose()?.unwrap_or_default();

        let moving: Vec<&String> = target.keys().chain(head.keys())
            .filter(|p| head.get(*p) != target.get(*p)).collect::<BTreeSet<_>>().into_iter().collect();
        for &p in &moving {
            match index.entries.get(p) {
                Some(e) => {
                    let staged = Some(&(e.mode, e.id)) != head.get(p) && Some(&(e.mode, e.id)) != target.get(p);
                    let edited = self.worktree_change(&index, p, e)? == Some(Change::Modified);
                    ensure!(!staged && !edited, "'{p}' has uncommitted changes that would be overwritten");
                }
                None => ensure!(
                    !target.contains_key(p) || fs::symlink_metadata(self.root.join(p)).map_or(true, |m| m.is_dir()),
                    "the untracked file '{p}' would be overwritten"
                ),
            }
        }
        // Only files from the current commit are about to be removed. Anything
        // else where a directory must become a file, or the reverse, is in the way.
        for p in moving.iter().filter(|p| target.contains_key(**p)) {
            for (i, _) in p.match_indices('/') {
                let dir = &p[..i];
                let is_file = fs::symlink_metadata(self.root.join(dir)).is_ok_and(|m| !m.is_dir());
                ensure!(!is_file || head.contains_key(dir), "the file '{dir}' is in the way");
            }
            if let Some(extra) = self.files_on_disk(p)?.into_iter().find(|f| f != *p && !head.contains_key(f)) {
                bail!("the file '{extra}' is in the way");
            }
        }

        for &p in moving.iter().filter(|p| !target.contains_key(**p)) {
            if index.entries.remove(p).is_some() {
                self.remove_file(p);
            }
        }
        for &p in moving.iter().filter(|p| target.contains_key(**p)) {
            let (mode, blob) = target[p];
            let full = self.root.join(p);
            fs::create_dir_all(full.parent().context("path has no parent")?)?;
            let data = self.store.blob(blob)?;
            let _ = fs::remove_file(&full);
            if mode == MODE_LINK {
                symlink(OsStr::from_bytes(&data), &full)?;
            } else {
                fs::write(&full, data)?;
                if mode == MODE_EXEC {
                    fs::set_permissions(&full, fs::Permissions::from_mode(0o755))?;
                }
            }
            index.entries.insert(p.clone(), Entry { mode, id: blob, stat: Stat::of(&fs::symlink_metadata(&full)?) });
        }
        self.save_index(&index)?;
        let is_branch = valid_ref(rev) && self.read_branch(rev)?.is_some();
        let head = if is_branch { format!("ref: refs/heads/{rev}\n") } else { format!("{id}\n") };
        write_atomic(&self.git.join("HEAD"), head.as_bytes())?;
        Ok(if is_branch { format!("on branch {rev}") } else { format!("HEAD is now at {}, not on any branch", id.short()) })
    }

    /// Every file at or under `rel`, ignored or not.
    fn files_on_disk(&self, rel: &str) -> Result<Vec<String>> {
        let (mut out, mut stack) = (vec![], vec![rel.to_owned()]);
        while let Some(p) = stack.pop() {
            match fs::symlink_metadata(self.root.join(&p)) {
                Ok(m) if m.is_dir() => {
                    for f in fs::read_dir(self.root.join(&p))? {
                        stack.push(join(&p, f?.file_name().to_str().context("paths must be UTF-8")?));
                    }
                }
                Ok(_) => out.push(p),
                Err(_) => {}
            }
        }
        Ok(out)
    }

    /// Delete a file and any directories that leaves empty.
    fn remove_file(&self, rel: &str) {
        let full = self.root.join(rel);
        if fs::remove_file(&full).is_ok() {
            for d in full.ancestors().skip(1).take_while(|d| *d != self.root) {
                if fs::remove_dir(d).is_err() {
                    break;
                }
            }
        }
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_owned() } else { format!("{dir}/{name}") }
}

/// A subset of `git check-ref-format`, and what keeps names inside refs/heads.
fn valid_ref(s: &str) -> bool {
    !s.is_empty() && s != "HEAD" && !s.starts_with('-') && !s.contains("..") && !s.contains("@{")
        && s.bytes().all(|b| b > b' ' && b != 0x7f && !b"~^:?*[\\".contains(&b))
        && s.split('/').all(|p| !p.is_empty() && !p.starts_with('.') && !p.ends_with('.') && !p.ends_with(".lock"))
}

// ---- .gitignore ----

/// One .gitignore line: comments, `!`, trailing `/`, leading `/`, `*`, `?`, `**`.
#[derive(Clone, Debug)]
struct Rule {
    base: String,
    pattern: String,
    negate: bool,
    dir_only: bool,
    anchored: bool,
}

fn load_ignore(dir: &Path, base: &str) -> Vec<Rule> {
    let text = fs::read_to_string(dir.join(".gitignore")).unwrap_or_default();
    text.lines().filter_map(|l| parse_rule(l, base)).collect()
}

fn parse_rule(line: &str, base: &str) -> Option<Rule> {
    let line = line.trim_end();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (negate, line) = line.strip_prefix('!').map_or((false, line), |l| (true, l));
    let (dir_only, line) = line.strip_suffix('/').map_or((false, line), |l| (true, l));
    // A slash anywhere but the end ties the pattern to this directory.
    let anchored = line.contains('/');
    let pattern = line.strip_prefix('/').unwrap_or(line).to_owned();
    Some(Rule { base: base.to_owned(), pattern, negate, dir_only, anchored })
}

fn is_ignored(rules: &[Rule], path: &str, is_dir: bool) -> bool {
    rules.iter().rev().find(|r| {
        if r.dir_only && !is_dir {
            return false;
        }
        let rel = if r.base.is_empty() { Some(path) } else { path.strip_prefix(&r.base).and_then(|p| p.strip_prefix('/')) };
        rel.is_some_and(|rel| {
            let text = if r.anchored { rel } else { rel.rsplit('/').next().unwrap_or(rel) };
            wildcard(r.pattern.as_bytes(), text.as_bytes())
        })
    }).is_some_and(|r| !r.negate)
}

fn wildcard(p: &[u8], s: &[u8]) -> bool {
    match p {
        [] => s.is_empty(),
        [b'*', b'*', b'/', rest @ ..] => {
            wildcard(rest, s) || (0..s.len()).any(|i| s[i] == b'/' && wildcard(rest, &s[i + 1..]))
        }
        [b'*', b'*', rest @ ..] => (0..=s.len()).any(|i| wildcard(rest, &s[i..])),
        [b'*', rest @ ..] => {
            let end = s.iter().position(|&b| b == b'/').unwrap_or(s.len());
            (0..=end).any(|i| wildcard(rest, &s[i..]))
        }
        [b'?', rest @ ..] => s.first().is_some_and(|&b| b != b'/') && wildcard(rest, &s[1..]),
        [b'\\', c, rest @ ..] | [c, rest @ ..] => s.first() == Some(c) && wildcard(rest, &s[1..]),
    }
}

// ---- who and when ----

fn git_config(key: &str) -> Option<String> {
    // Git's config format has includes and conditions; if git is installed, ask it.
    let out = Command::new("git").args(["config", "--get", key]).output().ok()?;
    let s = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !s.is_empty()).then_some(s)
}

fn signature(role: &str) -> Result<String> {
    let get = |field: &str, key: &str| std::env::var(format!("GIT_{role}_{field}")).ok().or_else(|| git_config(key));
    let name = get("NAME", "user.name").with_context(|| format!("who are you? set GIT_{role}_NAME or git's user.name"))?;
    let email = get("EMAIL", "user.email").with_context(|| format!("set GIT_{role}_EMAIL or git's user.email"))?;
    let clean = |s: String| s.replace(['<', '>', '\n'], "");
    let date = match std::env::var(format!("GIT_{role}_DATE")) {
        Ok(d) => {
            let d = d.trim_start_matches('@').to_owned();
            let ok = d.split_once(' ').is_some_and(|(t, z)| t.parse::<u64>().is_ok() && z.len() == 5 && z[1..].parse::<u16>().is_ok());
            ensure!(ok, "GIT_{role}_DATE must look like '1700000000 -0600'");
            d
        }
        // Commits are stamped in UTC: std has no time zone database.
        Err(_) => format!("{} +0000", SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()),
    };
    Ok(format!("{} <{}> {date}", clean(name), clean(email)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignore_rules() {
        let rules: Vec<Rule> = ["*.log", "!keep.log", "/target", "build/", "docs/*.txt", "a/**/z", "# note", ""]
            .iter().filter_map(|l| parse_rule(l, "")).collect();
        for (path, dir, want) in [
            ("x.log", false, true), ("sub/x.log", false, true), ("keep.log", false, false),
            ("target", true, true), ("sub/target", true, false), ("sub/build", true, true), ("build", false, false),
            ("docs/a.txt", false, true), ("docs/b/a.txt", false, false), ("a/z", false, true), ("a/b/c/z", false, true),
        ] {
            assert_eq!(is_ignored(&rules, path, dir), want, "{path}");
        }
    }

    #[test]
    fn branch_names_cannot_escape() {
        for bad in ["", "../x", "a/../b", "/a", "a/", ".hidden", "a b", "-d", "x.lock", "HEAD", "a~1"] {
            assert!(!valid_ref(bad), "{bad:?}");
        }
        assert!(valid_ref("feature/log-in"));
    }
}
