mod diff;
mod index;
mod object;
mod repo;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use object::{Kind, MODE_DIR, Oid};
use repo::{Change, Repo};
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;

/// A small Git that reads and writes real .git repositories.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Run as if started in this directory
    #[arg(short = 'C', default_value = ".")]
    dir: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create an empty repository
    Init { dir: Option<PathBuf> },
    /// Stage files, directories or deletions
    Add { #[arg(required = true)] paths: Vec<PathBuf> },
    /// Record the staged files
    Commit { #[arg(short)] message: String },
    /// Show what changed since the last commit
    Status,
    /// Show line changes: unstaged, staged, or between two revisions
    Diff { #[arg(long, conflicts_with = "revs")] staged: bool, #[arg(num_args = 0..=2)] revs: Vec<String> },
    /// Show commits, newest first
    Log { #[arg(long)] oneline: bool, #[arg(short = 'n')] max: Option<usize>, #[arg(default_value = "HEAD")] rev: String },
    /// List, create or delete branches
    Branch { #[arg(short, long)] delete: bool, name: Option<String>, start: Option<String> },
    /// Switch to a branch or commit
    Checkout { /// Create the branch first
        #[arg(short = 'b')] create: bool, rev: String },
    /// Print the object id of a file ("-" for stdin)
    HashObject { /// Also store it
        #[arg(short)] write: bool, file: PathBuf },
    /// Print an object
    CatFile { rev: String },
    /// Store the staged files as a tree and print its id
    WriteTree,
}

fn main() {
    // Exit quietly when piped into `head`, like other command-line tools.
    let result = run(Cli::parse());
    if let Err(e) = result {
        if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) {
            return;
        }
        eprintln!("twig: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    std::env::set_current_dir(&cli.dir).with_context(|| format!("cannot enter {}", cli.dir.display()))?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    if let Cmd::Init { dir } = &cli.cmd {
        writeln!(out, "repository ready in {}", Repo::init(dir.as_deref().unwrap_or(".".as_ref()))?.display())?;
        return Ok(out.flush()?);
    }
    let repo = Repo::open(".".as_ref())?;
    match cli.cmd {
        Cmd::Init { .. } => unreachable!(),
        Cmd::Add { paths } => repo.add(&paths)?,
        Cmd::Commit { message } => {
            let id = repo.commit(&message)?;
            let branch = repo.branch()?.unwrap_or("detached HEAD".into());
            writeln!(out, "[{branch} {}] {}", id.short(), message.lines().next().unwrap_or(""))?;
        }
        Cmd::Status => status(&repo, &mut out)?,
        Cmd::Diff { staged, revs } => diff_cmd(&repo, staged, &revs, &mut out)?,
        Cmd::Log { oneline, max, rev } => {
            for (id, c) in repo.history(repo.resolve(&rev)?)?.into_iter().take(max.unwrap_or(usize::MAX)) {
                if oneline {
                    writeln!(out, "{} {}", id.short(), c.subject())?;
                    continue;
                }
                let mut author = c.author.rsplitn(3, ' ');
                let (zone, time, who) = (author.next().unwrap_or(""), author.next().unwrap_or(""), author.next().unwrap_or(""));
                writeln!(out, "commit {id}\nAuthor: {who}\nDate:   {}\n", date(time.parse().unwrap_or(0), zone))?;
                for l in c.message.lines() {
                    writeln!(out, "    {l}")?;
                }
                writeln!(out)?;
            }
        }
        Cmd::Branch { delete: true, name, .. } => repo.delete_branch(&name.context("which branch?")?)?,
        Cmd::Branch { name: Some(name), start, .. } => repo.create_branch(&name, repo.resolve(start.as_deref().unwrap_or("HEAD"))?)?,
        Cmd::Branch { .. } => {
            let current = repo.branch()?;
            for b in repo.branches()? {
                writeln!(out, "{} {b}", if Some(&b) == current.as_ref() { '*' } else { ' ' })?;
            }
        }
        Cmd::Checkout { create, rev } => {
            if create {
                repo.create_branch(&rev, repo.resolve("HEAD")?)?;
            }
            writeln!(out, "{}", repo.checkout(&rev)?)?;
        }
        Cmd::HashObject { write, file } => {
            let mut data = Vec::new();
            if file.as_os_str() == "-" {
                io::stdin().read_to_end(&mut data)?;
            } else {
                data = std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
            }
            let id = if write { repo.store.write(Kind::Blob, &data)? } else { object::hash(Kind::Blob, &data) };
            writeln!(out, "{id}")?;
        }
        Cmd::CatFile { rev } => {
            let id = repo.resolve(&rev)?;
            let (kind, data) = repo.store.read(id)?;
            if kind == Kind::Tree {
                for e in repo.store.tree(id)? {
                    let kind = if e.mode == MODE_DIR { "tree" } else { "blob" };
                    writeln!(out, "{:06o} {kind} {}\t{}", e.mode, e.id, e.name)?;
                }
            } else {
                out.write_all(&data)?;
            }
        }
        Cmd::WriteTree => writeln!(out, "{}", repo.write_tree(&repo.index()?)?)?,
    }
    Ok(out.flush()?)
}

fn status(repo: &Repo, out: &mut impl Write) -> Result<()> {
    match repo.branch()? {
        Some(b) => writeln!(out, "On branch {b}")?,
        None => writeln!(out, "Not on any branch")?,
    }
    let s = repo.status()?;
    for (title, changes) in [("Staged", &s.staged), ("Not staged", &s.unstaged)] {
        if !changes.is_empty() {
            writeln!(out, "\n{title}:")?;
        }
        for (p, c) in changes {
            let word = match c { Change::Added => "new", Change::Modified => "modified", Change::Deleted => "deleted" };
            writeln!(out, "  {word:<9} {p}")?;
        }
    }
    if !s.untracked.is_empty() {
        writeln!(out, "\nUntracked:")?;
        for p in &s.untracked {
            writeln!(out, "  {p}")?;
        }
    }
    if s.staged.is_empty() && s.unstaged.is_empty() && s.untracked.is_empty() {
        writeln!(out, "Nothing to commit, working tree clean")?;
    }
    Ok(())
}

type Side = Option<(u32, Oid, Vec<u8>)>;

fn diff_cmd(repo: &Repo, staged: bool, revs: &[String], out: &mut impl Write) -> Result<()> {
    let index = repo.index()?;
    let indexed: repo::Files = index.entries.iter().map(|(p, e)| (p.clone(), (e.mode, e.id))).collect();
    let (old, new) = match revs {
        [a, b] => (repo.files_in(repo.resolve(a)?)?, Some(repo.files_in(repo.resolve(b)?)?)),
        [a] => (repo.files_in(repo.resolve(a)?)?, None),
        _ if staged => (repo.head()?.map(|h| repo.files_in(h)).transpose()?.unwrap_or_default(), Some(indexed.clone())),
        _ => (indexed.clone(), None),
    };
    let load = |f: Option<&(u32, Oid)>| -> Result<Side> {
        f.map(|&(mode, id)| Ok((mode, id, repo.store.blob(id)?))).transpose()
    };
    let paths: std::collections::BTreeSet<&String> = old.keys().chain(new.as_ref().unwrap_or(&indexed).keys()).collect();
    let color = io::stdout().is_terminal();
    for p in paths {
        let after: Side = match &new {
            Some(files) => {
                if files.get(p) == old.get(p) {
                    continue;
                }
                load(files.get(p))?
            }
            None => repo.working_side(p)?.map(|(mode, data)| (mode, object::hash(Kind::Blob, &data), data)),
        };
        print_diff(p, load(old.get(p))?, after, color, out)?;
    }
    Ok(())
}

fn print_diff(path: &str, old: Side, new: Side, color: bool, out: &mut impl Write) -> Result<()> {
    let key = |s: &Side| s.as_ref().map(|(m, id, _)| (*m, *id));
    if key(&old) == key(&new) {
        return Ok(());
    }
    writeln!(out, "diff --git a/{path} b/{path}")?;
    match (&old, &new) {
        (None, Some((m, ..))) => writeln!(out, "new file mode {m:06o}")?,
        (Some((m, ..)), None) => writeln!(out, "deleted file mode {m:06o}")?,
        (Some((a, ..)), Some((b, ..))) if a != b => writeln!(out, "old mode {a:06o}\nnew mode {b:06o}")?,
        _ => {}
    }
    let text = |s: Side| s.map(|(_, _, d)| d).unwrap_or_default();
    let name = |s: &Side, side| if s.is_some() { format!("{side}/{path}") } else { "/dev/null".into() };
    let (from, to) = (name(&old, "a"), name(&new, "b"));
    let (a, b) = (text(old), text(new));
    if a == b {
        return Ok(());
    }
    if [&a, &b].iter().any(|d| d.iter().take(8000).any(|&c| c == 0)) {
        writeln!(out, "Binary files {from} and {to} differ")?;
        return Ok(());
    }
    writeln!(out, "--- {from}\n+++ {to}")?;
    for line in diff::lines(&diff::unified(&a, &b)) {
        let code = match line[0] { b'+' => "32", b'-' => "31", b'@' => "36", _ => "" };
        if color && !code.is_empty() {
            write!(out, "\x1b[{code}m")?;
            out.write_all(line.strip_suffix(b"\n").unwrap_or(line))?;
            writeln!(out, "\x1b[0m")?;
        } else {
            out.write_all(line)?;
        }
    }
    Ok(())
}

/// Format a Unix time as "2024-03-09 14:05:00 -0600".
fn date(unix: i64, zone: &str) -> String {
    let z: i64 = zone.parse().unwrap_or(0);
    let t = unix + (z / 100 * 60 + z % 100) * 60;
    let (days, secs) = (t.div_euclid(86400), t.rem_euclid(86400));
    // Civil-from-days (Howard Hinnant): count years from March, so that the
    // leap day is the last day of the year.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} {zone}", secs / 3600, secs / 60 % 60, secs % 60)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::date(0, "+0000"), "1970-01-01 00:00:00 +0000");
        assert_eq!(super::date(1_709_251_199, "+0000"), "2024-02-29 23:59:59 +0000");
        assert_eq!(super::date(1_700_000_000, "-0530"), "2023-11-14 16:43:20 -0530");
    }
}
