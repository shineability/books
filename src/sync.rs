//! Mirroring canonical sources into a corpus's `documents/`.
//!
//! Copies, never symlinks, for two independent reasons: knowledge-rag resolves
//! paths before checking they sit inside `documents_dir` and rejects anything
//! that escapes (`security.py:150`), and macOS FSEvents does not descend into a
//! symlinked subtree, so the watcher would never see an edit.
//!
//! Written in Rust rather than shelling out to rsync so the binary stays
//! self-contained, and so the counts below can be reported to the screen.

use crate::model::Corpus;
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub copied: usize,
    pub unchanged: usize,
    /// Files and directories removed because they are gone upstream, plus whole
    /// source trees dropped from `sources.txt`.
    pub deleted: usize,
    pub bytes: u64,
}

impl Report {
    fn merge(&mut self, other: Report) {
        self.copied += other.copied;
        self.unchanged += other.unchanged;
        self.deleted += other.deleted;
        self.bytes += other.bytes;
    }

    pub fn changed(&self) -> bool {
        self.copied > 0 || self.deleted > 0
    }
}

/// Bring `<corpus>/documents/` in line with the sources named in `sources.txt`.
pub fn corpus(kb_root: &Path, c: &Corpus) -> Result<Report> {
    if c.sources.is_empty() {
        bail!("{} lists no sources", c.name);
    }
    let documents = c.dir.join("documents");
    fs::create_dir_all(&documents)
        .with_context(|| format!("creating {}", documents.display()))?;

    let mut report = Report::default();
    for slug in &c.sources {
        let src = kb_root.join("sources").join(slug);
        if !src.is_dir() {
            bail!("source not found: {}", src.display());
        }
        report.merge(mirror(&src, &documents.join(slug))?);
    }

    // A source dropped from sources.txt must disappear from the corpus, or the
    // daemon keeps serving a book nobody asked for.
    let listed: HashSet<&str> = c.sources.iter().map(String::as_str).collect();
    for entry in fs::read_dir(&documents)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() && !listed.contains(name.as_str()) {
            report.deleted += count_files(&entry.path());
            fs::remove_dir_all(entry.path())
                .with_context(|| format!("removing {}", entry.path().display()))?;
        }
    }
    Ok(report)
}

/// Make `dst` an exact copy of `src`: copy what differs, delete what is gone.
fn mirror(src: &Path, dst: &Path) -> Result<Report> {
    fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
    let mut report = Report::default();
    let mut keep: HashSet<std::ffi::OsString> = HashSet::new();

    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        keep.insert(name.clone());
        let (from, to) = (entry.path(), dst.join(&name));
        let ft = entry.file_type()?;

        if ft.is_dir() {
            report.merge(mirror(&from, &to)?);
        } else if ft.is_file() {
            if same_file(&from, &to) {
                report.unchanged += 1;
            } else {
                fs::copy(&from, &to)
                    .with_context(|| format!("copying {} -> {}", from.display(), to.display()))?;
                report.copied += 1;
                report.bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        // Symlinks in a source tree are skipped rather than followed: see the
        // module note. A source is a plain directory of markdown.
    }

    for entry in fs::read_dir(dst)? {
        let entry = entry?;
        if keep.contains(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            report.deleted += count_files(&path);
            fs::remove_dir_all(&path)
        } else {
            report.deleted += 1;
            fs::remove_file(&path)
        }
        .with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(report)
}

/// Same size and no newer than the copy. Cheap, and enough: these files are
/// written by a converter, not edited in place byte-for-byte.
fn same_file(src: &Path, dst: &Path) -> bool {
    let (Ok(a), Ok(b)) = (fs::metadata(src), fs::metadata(dst)) else {
        return false;
    };
    if a.len() != b.len() {
        return false;
    }
    match (a.modified(), b.modified()) {
        (Ok(sa), Ok(sb)) => sa <= sb,
        _ => false,
    }
}

fn count_files(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(ft) if ft.is_dir() => count_files(&e.path()),
            Ok(ft) if ft.is_file() => 1,
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("kbsync-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn copies_then_leaves_an_identical_tree_alone() {
        let root = tmp("idem");
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.md"), "aaa").unwrap();
        fs::write(src.join("sub/b.md"), "bbb").unwrap();

        let first = mirror(&src, &dst).unwrap();
        assert_eq!((first.copied, first.deleted), (2, 0));
        assert_eq!(fs::read_to_string(dst.join("sub/b.md")).unwrap(), "bbb");

        let second = mirror(&src, &dst).unwrap();
        assert_eq!((second.copied, second.unchanged, second.deleted), (0, 2, 0));
        fs::remove_dir_all(&root).unwrap();
    }

    /// A page deleted upstream has to vanish here too, or the daemon serves it
    /// forever: nothing else prunes the corpus.
    #[test]
    fn removes_what_is_gone_upstream() {
        let root = tmp("prune");
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("keep.md"), "k").unwrap();
        fs::write(src.join("drop.md"), "d").unwrap();
        mirror(&src, &dst).unwrap();

        fs::remove_file(src.join("drop.md")).unwrap();
        let r = mirror(&src, &dst).unwrap();
        assert_eq!(r.deleted, 1);
        assert!(!dst.join("drop.md").exists());
        assert!(dst.join("keep.md").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_changed_file_is_recopied() {
        let root = tmp("change");
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.md"), "short").unwrap();
        mirror(&src, &dst).unwrap();

        fs::write(src.join("a.md"), "much longer content").unwrap();
        let r = mirror(&src, &dst).unwrap();
        assert_eq!(r.copied, 1);
        assert_eq!(fs::read_to_string(dst.join("a.md")).unwrap(), "much longer content");
        fs::remove_dir_all(&root).unwrap();
    }
}
