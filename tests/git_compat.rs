//! Runs twig and real Git on the same repositories and compares them.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn run(program: &str, dir: &Path, args: &[&str]) -> Output {
    let mut c = Command::new(program);
    c.current_dir(dir).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_SYSTEM", "/dev/null");
    for role in ["AUTHOR", "COMMITTER"] {
        c.env(format!("GIT_{role}_NAME"), "Ada").env(format!("GIT_{role}_EMAIL"), "ada@example.com");
        c.env(format!("GIT_{role}_DATE"), "1700000000 -0600");
    }
    c.output().unwrap()
}

fn ok(program: &str, dir: &Path, args: &[&str]) -> String {
    let o = run(program, dir, args);
    assert!(o.status.success(), "{program} {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

const TWIG: &str = env!("CARGO_BIN_EXE_twig");
fn twig(d: &TempDir, args: &[&str]) -> String { ok(TWIG, d.path(), args) }
fn git(d: &TempDir, args: &[&str]) -> String { ok("git", d.path(), args) }
fn twig_fails(d: &TempDir, args: &[&str], want: &str) {
    let o = run(TWIG, d.path(), args);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && err.contains(want), "{args:?} gave: {err}");
}
fn write(d: &TempDir, path: &str, text: &str) {
    let p = d.path().join(path);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}
fn read(d: &TempDir, path: &str) -> String { fs::read_to_string(d.path().join(path)).unwrap() }

fn sample() -> TempDir {
    let d = TempDir::new().unwrap();
    write(&d, "a.txt", "one\ntwo\nthree\n");
    write(&d, "a/nested/deep.txt", "deep\n");
    write(&d, "a0", "sorts after a/\n");
    write(&d, "run.sh", "#!/bin/sh\n");
    write(&d, "héllo wörld", "unicode\n");
    write(&d, "empty", "");
    fs::set_permissions(d.path().join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("a.txt", d.path().join("link")).unwrap();
    twig(&d, &["init"]);
    d
}

/// With the same files, author and date, every id must equal Git's.
#[test]
fn commits_are_byte_identical_to_git() {
    let (t, g) = (sample(), sample());
    for round in 0..3 {
        for d in [&t, &g] {
            write(d, "a.txt", &format!("one\n{round}\n"));
            write(d, &format!("new/{round}"), "x");
        }
        twig(&t, &["add", "."]);
        twig(&t, &["commit", "-m", "subject\n\nbody"]);
        git(&g, &["add", "."]);
        git(&g, &["commit", "-qm", "subject\n\nbody"]);
        assert_eq!(git(&t, &["rev-parse", "HEAD"]), git(&g, &["rev-parse", "HEAD"]));
    }
    git(&t, &["fsck", "--strict"]);
    assert_eq!(git(&t, &["status", "--porcelain"]), "", "git must accept our index");
}

#[test]
fn twig_continues_a_git_repository() {
    let d = sample();
    git(&d, &["add", "."]);
    git(&d, &["commit", "-qm", "by git"]);
    assert!(twig(&d, &["status"]).contains("clean"));
    write(&d, "a.txt", "changed\n");
    twig(&d, &["add", "a.txt"]);
    twig(&d, &["commit", "-m", "by twig"]);
    assert_eq!(git(&d, &["log", "--format=%h %s"]), twig(&d, &["log", "--oneline"]));
    assert_eq!(twig(&d, &["log", "-n", "1", "--oneline"]).lines().count(), 1);
}

#[test]
fn status_reports_each_kind_of_change() {
    let d = sample();
    twig(&d, &["add", "."]);
    twig(&d, &["commit", "-m", "first"]);
    write(&d, ".gitignore", "*.log\n");
    write(&d, "x.log", "");
    write(&d, "untracked", "");
    write(&d, "staged", "not empty, or git reports a rename\n");
    write(&d, "a0", "edited\n");
    fs::remove_file(d.path().join("empty")).unwrap();
    twig(&d, &["add", "staged", ".gitignore"]);
    let s = twig(&d, &["status"]);
    for line in ["new       staged", "modified  a0", "deleted   empty", "  untracked"] {
        assert!(s.contains(line), "missing {line:?} in:\n{s}");
    }
    assert!(!s.contains("x.log"));
    twig_fails(&d, &["add", "x.log"], "ignored");
    // Staging a deleted path records the deletion.
    twig(&d, &["add", "empty"]);
    assert!(git(&d, &["status", "--porcelain"]).contains("D  empty"));
}

/// Git must be able to apply our patches, whatever the change.
#[test]
fn diffs_apply_with_git() {
    let d = sample();
    let text = |f: fn(u32) -> bool| (0..60).filter(|&i| f(i)).map(|i| format!("line {i}\n")).collect::<String>();
    write(&d, "big", &text(|_| true));
    twig(&d, &["add", "."]);
    twig(&d, &["commit", "-m", "first"]);
    write(&d, "big", &(text(|i| i != 3 && i != 30 && i != 37) + "no newline at end"));
    write(&d, "empty", "now full\n");
    fs::remove_file(d.path().join("a0")).unwrap();
    fs::set_permissions(d.path().join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    write(&d, "added/file", "hello\n");
    let unstaged = twig(&d, &["diff"]);
    assert!(unstaged.contains("@@ -1,7 +1,6 @@") && unstaged.contains("No newline"), "{unstaged}");
    twig(&d, &["add", "."]);
    twig(&d, &["commit", "-m", "second"]);
    let patch = twig(&d, &["diff", "HEAD~1", "HEAD"]);
    let want = git(&d, &["rev-parse", "HEAD^{tree}"]);
    twig(&d, &["checkout", "HEAD~1"]);
    fs::write(d.path().join(".git/p"), patch).unwrap();
    git(&d, &["apply", "--index", ".git/p"]);
    assert_eq!(git(&d, &["write-tree"]), want);
    assert_eq!(twig(&d, &["write-tree"]), want);
}

#[test]
fn branches_and_checkout() {
    let d = sample();
    twig(&d, &["add", "."]);
    twig(&d, &["commit", "-m", "first"]);
    twig(&d, &["checkout", "-b", "feature/x"]);
    write(&d, "a.txt", "feature\n");
    write(&d, "only/here", "x\n");
    fs::remove_file(d.path().join("a0")).unwrap();
    twig(&d, &["add", "."]);
    twig(&d, &["commit", "-m", "second"]);
    twig(&d, &["checkout", "main"]);
    assert_eq!(read(&d, "a.txt"), "one\ntwo\nthree\n");
    assert!(!d.path().join("only").exists() && d.path().join("a0").exists());
    assert_eq!(git(&d, &["status", "--porcelain"]), "");
    assert_eq!(twig(&d, &["branch"]), "  feature/x\n* main\n");
    twig_fails(&d, &["branch", "-d", "feature/x"], "not in HEAD");
    twig_fails(&d, &["branch", "../../evil"], "not a valid");
    twig_fails(&d, &["checkout", "nope"], "unknown revision");

    // Uncommitted work is safe, whether edited, staged or untracked.
    write(&d, "a.txt", "precious\n");
    twig_fails(&d, &["checkout", "feature/x"], "uncommitted");
    twig(&d, &["add", "a.txt"]);
    twig_fails(&d, &["checkout", "feature/x"], "uncommitted");
    assert_eq!(read(&d, "a.txt"), "precious\n");
    git(&d, &["checkout", "-q", "HEAD", "--", "a.txt"]);
    write(&d, "only/here", "precious\n");
    twig_fails(&d, &["checkout", "feature/x"], "untracked");
    fs::remove_dir_all(d.path().join("only")).unwrap();
    // A change to a file both branches share comes along.
    write(&d, "empty", "carried\n");
    twig(&d, &["checkout", "feature/x"]);
    assert_eq!((read(&d, "empty"), read(&d, "a.txt")), ("carried\n".into(), "feature\n".into()));
}

#[test]
fn file_and_directory_swap() {
    let d = TempDir::new().unwrap();
    twig(&d, &["init"]);
    write(&d, "x", "file\n");
    twig(&d, &["add", "x"]);
    twig(&d, &["commit", "-m", "x is a file"]);
    fs::remove_file(d.path().join("x")).unwrap();
    write(&d, "x/y", "nested\n");
    twig(&d, &["add", "."]);
    twig(&d, &["commit", "-m", "x is a directory"]);
    git(&d, &["fsck", "--strict"]);
    twig(&d, &["checkout", "HEAD~1"]);
    assert_eq!(read(&d, "x"), "file\n");
    twig(&d, &["checkout", "main"]);
    assert_eq!(read(&d, "x/y"), "nested\n");
    // Even an ignored file must not be lost, and nothing may change first.
    write(&d, "x/.gitignore", "*\n");
    write(&d, "x/ignored", "precious\n");
    twig_fails(&d, &["checkout", "HEAD~1"], "in the way");
    assert_eq!((read(&d, "x/ignored"), read(&d, "x/y")), ("precious\n".into(), "nested\n".into()));
    fs::remove_file(d.path().join("x/ignored")).unwrap();
    fs::remove_file(d.path().join("x/.gitignore")).unwrap();
    assert_eq!(git(&d, &["status", "--porcelain"]), "");
}

#[test]
fn corruption_is_detected() {
    let d = sample();
    let id = twig(&d, &["hash-object", "-w", "a.txt"]);
    let (dir, file) = id.trim().split_at(2);
    let path = d.path().join(".git/objects").join(dir).join(file);
    let other = twig(&d, &["hash-object", "-w", "a0"]);
    let (dir, file) = other.trim().split_at(2);
    fs::copy(d.path().join(".git/objects").join(dir).join(file), path).unwrap();
    twig_fails(&d, &["cat-file", id.trim()], "corrupt");
}

#[test]
fn clear_errors() {
    let d = TempDir::new().unwrap();
    twig_fails(&d, &["status"], "not inside a repository");
    twig(&d, &["init"]);
    twig_fails(&d, &["log"], "no commits yet");
    twig_fails(&d, &["commit", "-m", "x"], "nothing to commit");
    twig_fails(&d, &["add", "missing"], "did not match");
    twig_fails(&d, &["add", "/etc/passwd"], "outside the repository");
}
