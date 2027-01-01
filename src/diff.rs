//! Line diffs with Myers' algorithm, the one Git uses by default.
//!
//! Turning file A into file B is a walk across a grid: right deletes a line of
//! A, down inserts a line of B, and a diagonal keeps a line both share. The
//! walk with the fewest right/down steps is the smallest diff. For each step
//! count d, the search records the furthest point reached on every diagonal,
//! so it takes O((N+M)·D) time: similar files are fast, however long.

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Keep(usize, usize),
    Delete(usize),
    Insert(usize),
}

pub fn diff<T: PartialEq>(a: &[T], b: &[T]) -> Vec<Op> {
    // Shared lines at both ends need no search.
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let post = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let mut ops: Vec<Op> = (0..pre).map(|i| Op::Keep(i, i)).collect();
    ops.extend(myers(&a[pre..a.len() - post], &b[pre..b.len() - post]).into_iter().map(|op| match op {
        Op::Keep(i, j) => Op::Keep(i + pre, j + pre),
        Op::Delete(i) => Op::Delete(i + pre),
        Op::Insert(j) => Op::Insert(j + pre),
    }));
    ops.extend((0..post).map(|i| Op::Keep(a.len() - post + i, b.len() - post + i)));
    ops
}

fn myers<T: PartialEq>(a: &[T], b: &[T]) -> Vec<Op> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    // v[k] is the furthest x on diagonal k = x - y. Each round's v is saved so
    // the path can be traced back. Round d only touches -d..=d, so save that.
    let offset = n + m + 1;
    let mut v = vec![0isize; (2 * offset + 1) as usize];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    'search: for d in 0..=n + m {
        trace.push(v[(offset - d) as usize..=(offset + d) as usize].to_vec());
        for k in (-d..=d).step_by(2) {
            let at = (k + offset) as usize;
            let mut x = if k == -d || (k != d && v[at - 1] < v[at + 1]) { v[at + 1] } else { v[at - 1] + 1 };
            while x < n && x - k < m && a[x as usize] == b[(x - k) as usize] {
                x += 1;
            }
            v[at] = x;
            if x >= n && x - k >= m {
                break 'search;
            }
        }
    }

    let mut ops = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (0..trace.len() as isize).rev() {
        let old = |k: isize| trace[d as usize][(k + d) as usize];
        let k = x - y;
        let prev_k = if d == 0 {
            k
        } else if k == -d || (k != d && old(k - 1) < old(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let (px, py) = if d == 0 { (0, 0) } else { (old(prev_k), old(prev_k) - prev_k) };
        while x > px && y > py {
            (x, y) = (x - 1, y - 1);
            ops.push(Op::Keep(x as usize, y as usize));
        }
        if d > 0 {
            ops.push(if x == px { Op::Insert(py as usize) } else { Op::Delete(px as usize) });
            (x, y) = (px, py);
        }
    }
    ops.reverse();
    ops
}

/// Split into lines that keep their '\n', so a missing final newline shows up.
pub fn lines(text: &[u8]) -> Vec<&[u8]> {
    text.split_inclusive(|&b| b == b'\n').collect()
}

/// The "@@" sections of a unified diff, with 3 lines of context.
pub fn unified(a: &[u8], b: &[u8]) -> Vec<u8> {
    const CONTEXT: usize = 3;
    let (la, lb) = (lines(a), lines(b));
    let ops = diff(&la, &lb);
    let changed: Vec<usize> = (0..ops.len()).filter(|&i| !matches!(ops[i], Op::Keep(..))).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < changed.len() {
        // Merge changes whose context would touch or overlap.
        let mut j = i;
        while j + 1 < changed.len() && changed[j + 1] - changed[j] <= 2 * CONTEXT + 1 {
            j += 1;
        }
        let hunk = &ops[changed[i].saturating_sub(CONTEXT)..(changed[j] + CONTEXT + 1).min(ops.len())];
        let before = &ops[..changed[i].saturating_sub(CONTEXT)];
        let count = |ops: &[Op], old: bool| {
            ops.iter().filter(|o| matches!((o, old), (Op::Keep(..), _) | (Op::Delete(_), true) | (Op::Insert(_), false))).count()
        };
        let range = |old: bool| {
            let (start, n) = (count(before, old), count(hunk, old));
            // Git counts lines from 1, but an empty range names the line before it.
            let start = if n == 0 { start } else { start + 1 };
            if n == 1 { start.to_string() } else { format!("{start},{n}") }
        };
        out.extend(format!("@@ -{} +{} @@\n", range(true), range(false)).bytes());
        for op in hunk {
            let (mark, line) = match *op {
                Op::Keep(i, _) => (b' ', la[i]),
                Op::Delete(i) => (b'-', la[i]),
                Op::Insert(j) => (b'+', lb[j]),
            };
            out.push(mark);
            out.extend(line);
            if !line.ends_with(b"\n") {
                out.extend(b"\n\\ No newline at end of file\n");
            }
        }
        i = j + 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(ops: &[Op], a: &[u8], b: &[u8]) -> Vec<u8> {
        let mut next = 0; // every line of a must be used once, in order
        let out = ops.iter().filter_map(|op| match *op {
            Op::Keep(i, j) => { assert_eq!((i, a[i]), (next, b[j])); next += 1; Some(a[i]) }
            Op::Delete(i) => { assert_eq!(i, next); next += 1; None }
            Op::Insert(j) => Some(b[j]),
        }).collect();
        assert_eq!(next, a.len());
        out
    }

    /// The shortest edit script by brute-force dynamic programming.
    fn shortest(a: &[u8], b: &[u8]) -> usize {
        let mut lcs = vec![vec![0; b.len() + 1]; a.len() + 1];
        for i in 0..a.len() {
            for j in 0..b.len() {
                lcs[i + 1][j + 1] = if a[i] == b[j] { lcs[i][j] + 1 } else { lcs[i][j + 1].max(lcs[i + 1][j]) };
            }
        }
        a.len() + b.len() - 2 * lcs[a.len()][b.len()]
    }

    #[test]
    fn random_diffs_are_correct_and_minimal() {
        let mut seed = 1u64;
        let mut rand = |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
        for _ in 0..3000 {
            let mut make = || (0..rand(14)).map(|_| b'a' + rand(3) as u8).collect::<Vec<_>>();
            let (a, b) = (make(), make());
            let ops = diff(&a, &b);
            assert_eq!(apply(&ops, &a, &b), b);
            let edits = ops.iter().filter(|o| !matches!(o, Op::Keep(..))).count();
            assert_eq!(edits, shortest(&a, &b), "{a:?} -> {b:?}");
        }
    }

    #[test]
    fn hunk_headers() {
        assert_eq!(unified(b"", b"x\n"), b"@@ -0,0 +1 @@\n+x\n");
        assert_eq!(unified(b"x", b"x\n"), b"@@ -1 +1 @@\n-x\n\\ No newline at end of file\n+x\n");
        assert_eq!(unified(b"same\n", b"same\n"), b"");
    }
}
