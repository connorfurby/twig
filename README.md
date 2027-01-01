# twig

A small Git in Rust. It reads and writes real `.git` folders, so you can switch between `twig` and `git` in the same repository.

```
$ twig init && echo hi > a.txt && twig add a.txt && twig commit -m "first"
$ git log --oneline        # real Git reads it
$ git fsck --strict        # and finds nothing wrong
```

## Use

```sh
cargo install --git https://github.com/connorfurby/twig
```

`init`, `add`, `commit -m`, `status`, `diff [--staged] [a] [b]`, `log [--oneline] [-n N]`, `branch [-d]`, `checkout [-b]`, and the low-level `hash-object [-w]`, `cat-file`, `write-tree`. `-C dir` runs in another directory.

## How it works

Git is a store of objects, each named by the SHA-1 hash of its content:

- a **blob** is the content of a file,
- a **tree** is a directory: names, and the hashes of blobs and other trees,
- a **commit** is the hash of a tree, its parent commits, an author and a message.

A branch is just a small file with the hash of a commit. Since a commit's hash covers its tree and parents, which cover everything below them, one hash pins down the whole history. Changing an old file changes every hash after it.

**The index** (`.git/index`) is the staging area. twig reads and writes Git's binary format.

**Diffs** use Myers' algorithm, the same one Git uses, which finds the smallest set of added and removed lines.

**Checkout never destroys work:** it first checks everything it is about to overwrite, and refuses if that would lose uncommitted changes.

## Tests

`cargo test` runs the real `git` next to twig. Given the same author, date and files, both must produce **the same commit hash**, which is only possible if every byte of every object matches. `git fsck --strict` must accept the result.

## Limits

No packfiles, so it cannot open most cloned repositories (after `git clone`, or once `git gc` has run). No merge, remotes, `.gitattributes` or submodules. Times are in UTC. Linux and macOS only.
