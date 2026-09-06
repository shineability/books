//! Turning a PDF into an indexed source.
//!
//! The conversion itself is Python — `bind/bind.py` measures a book's typography
//! and writes markdown. This module owns the orchestration around it: derive a
//! profile, run the converter, mirror the result into a corpus, reindex.
//!
//! The split is deliberate. Rust never parses a PDF; every piece of knowledge
//! about page geometry lives on the Python side, where it can be tested against
//! the invariant suite that guards the conversion.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

/// What `bind.py` measured for a book, shown before anything is written.
///
/// Every field here is derived from the PDF, and a derivation meets a book it
/// reads wrongly sooner or later — so these are presented for confirmation
/// rather than used silently.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub slug: String,
    pub title: String,
    pub pdf: PathBuf,
    pub page_offset: i64,
    /// Share of folio positions agreeing with `page_offset`. Front matter is
    /// numbered separately, so a healthy book sits well below 1.0.
    pub confidence: f64,
    pub body_start: i64,
    pub index_start: i64,
    pub chapters: usize,
    pub appendices: usize,
    /// Outline entries that are neither front matter nor labelled. Each one is a
    /// chapter the converter will not emit, so a non-empty list means trouble.
    pub unlabelled: Vec<String>,
}

impl Profile {
    /// Printed page count the conversion will cover.
    pub fn body_pages(&self) -> i64 {
        (self.index_start - self.body_start).max(0)
    }

    /// Whether the derivation looks trustworthy enough to run unattended.
    ///
    /// An unlabelled outline entry is the one hard failure: it means a chapter
    /// was found but could not be placed, and the conversion would silently skip
    /// it. Low folio agreement is softer — it makes page citations suspect
    /// without losing text.
    pub fn concerns(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.unlabelled.is_empty() {
            out.push(format!(
                "{} outline entries could not be classified as chapter or appendix: {}",
                self.unlabelled.len(),
                self.unlabelled.join(", ")
            ));
        }
        if self.chapters == 0 {
            out.push("no chapters found — page citations and file names will be wrong".into());
        }
        if self.confidence < 0.35 {
            out.push(format!(
                "only {:.0}% of page numbers agree on the offset — citations may be off",
                self.confidence * 100.0
            ));
        }
        if self.body_pages() < 10 {
            out.push(format!("only {} body pages detected", self.body_pages()));
        }
        out
    }
}

/// Where the Python converter lives, next to the binary's own source tree.
///
/// Checked in beside the Rust so the two ship as one thing; `BOOKS_BIND` exists
/// for running an installed binary against a working copy.
pub fn bind_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("BOOKS_BIND") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bind")
}

/// Ask `bind.py` what it measures in a PDF, without converting anything.
pub fn inspect(pdf: &Path) -> Result<Profile> {
    if !pdf.is_file() {
        bail!("no such file: {}", pdf.display());
    }
    let bind = bind_dir();
    let out = Command::new("python3")
        .arg(bind.join("inspect_pdf.py"))
        .arg(pdf)
        .current_dir(&bind)
        .output()
        .with_context(|| format!("running inspect_pdf.py in {}", bind.display()))?;
    if !out.status.success() {
        bail!(
            "inspecting {} failed: {}",
            pdf.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_profile(&String::from_utf8_lossy(&out.stdout), pdf)
}

fn parse_profile(stdout: &str, pdf: &Path) -> Result<Profile> {
    let v: Value = serde_json::from_str(stdout.trim())
        .with_context(|| format!("inspect_pdf.py did not return JSON: {stdout:.200}"))?;
    let num = |k: &str| v.get(k).and_then(Value::as_i64);
    Ok(Profile {
        slug: v["slug"].as_str().unwrap_or_default().to_string(),
        title: v["title"].as_str().unwrap_or_default().to_string(),
        pdf: pdf.to_path_buf(),
        page_offset: num("page_offset").unwrap_or(0),
        confidence: v.get("offset_confidence").and_then(Value::as_f64).unwrap_or(0.0),
        body_start: num("body_start").unwrap_or(0),
        index_start: num("index_start").unwrap_or(0),
        chapters: num("chapters").unwrap_or(0) as usize,
        appendices: num("appendices").unwrap_or(0) as usize,
        unlabelled: v["unlabelled"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default(),
    })
}

/// Slug -> `~/books/sources/<slug>`.
pub fn source_dir(kb_root: &Path, slug: &str) -> PathBuf {
    kb_root.join("sources").join(slug)
}

/// Convert a PDF into `~/books/sources/<slug>/`, writing the profile beside it.
///
/// The profile is written first and kept: it records what this conversion was
/// made from, and re-running with a hand-edited field is how a bad derivation
/// gets corrected.
pub fn convert(kb_root: &Path, p: &Profile) -> Result<ConvertReport> {
    let dir = source_dir(kb_root, &p.slug);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;

    let profile_path = dir.join("book.json");
    if !profile_path.exists() {
        let body = json!({
            "slug": p.slug,
            "title": p.title,
            "pdf": p.pdf.to_string_lossy(),
        });
        std::fs::write(&profile_path, format!("{body:#}\n"))
            .with_context(|| format!("writing {}", profile_path.display()))?;
    }

    let bind = bind_dir();
    let out = Command::new("python3")
        .arg(bind.join("bind.py"))
        .arg(&profile_path)
        .current_dir(&bind)
        .output()
        .with_context(|| format!("running bind.py in {}", bind.display()))?;
    if !out.status.success() {
        bail!(
            "converting {} failed: {}",
            p.pdf.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_convert(&String::from_utf8_lossy(&out.stdout), dir)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertReport {
    pub dir: PathBuf,
    pub files: usize,
    pub figures: usize,
    pub listings: usize,
}

/// Read bind.py's closing summary: `done: 20 files, 165 figures, 196 listings`.
fn parse_convert(stdout: &str, dir: PathBuf) -> Result<ConvertReport> {
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with("done:"))
        .with_context(|| format!("bind.py reported no result: {stdout:.300}"))?;
    let n = |label: &str| -> usize {
        line.split(',')
            .find(|part| part.contains(label))
            .and_then(|part| {
                part.split_whitespace()
                    .find_map(|w| w.trim_start_matches("done:").trim().parse().ok())
            })
            .unwrap_or(0)
    };
    Ok(ConvertReport {
        dir,
        files: n("files"),
        figures: n("figures"),
        listings: n("listings"),
    })
}

/// Add a slug to a corpus's `sources.txt` if it is not already listed.
pub fn enrol(corpus_dir: &Path, slug: &str) -> Result<bool> {
    let path = corpus_dir.join("sources.txt");
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    if current.lines().any(|l| l.trim() == slug) {
        return Ok(false);
    }
    let mut next = current;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(slug);
    next.push('\n');
    std::fs::write(&path, next).with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> Profile {
        Profile {
            slug: "nes-book".into(),
            title: "Classic Game Programming on the NES".into(),
            pdf: PathBuf::from("/books/nes.pdf"),
            page_offset: 21,
            confidence: 0.6,
            body_start: 22,
            index_start: 312,
            chapters: 16,
            appendices: 3,
            unlabelled: vec![],
        }
    }

    #[test]
    fn a_clean_derivation_raises_nothing() {
        assert!(profile().concerns().is_empty());
        assert_eq!(profile().body_pages(), 290);
    }

    #[test]
    fn an_unplaceable_chapter_is_a_concern() {
        // The converter emits nothing for an outline entry it cannot classify,
        // so this is silent data loss unless it is surfaced here.
        let mut p = profile();
        p.unlabelled = vec!["Chapter 10: A field guide".into()];
        assert!(p.concerns().iter().any(|c| c.contains("could not be classified")));
    }

    #[test]
    fn a_book_with_no_chapters_is_a_concern() {
        let mut p = profile();
        p.chapters = 0;
        assert!(p.concerns().iter().any(|c| c.contains("no chapters")));
    }

    #[test]
    fn weak_folio_agreement_is_a_concern_but_not_a_missing_chapter() {
        let mut p = profile();
        p.confidence = 0.1;
        let c = p.concerns();
        assert_eq!(c.len(), 1);
        assert!(c[0].contains("agree on the offset"));
    }

    #[test]
    fn both_books_measured_today_clear_the_bar() {
        // 0.6 on the NES book and 0.6 on Object Design Style Guide: the rest of
        // the votes are roman-numbered front matter, not disagreement.
        let mut ods = profile();
        ods.confidence = 0.6;
        ods.chapters = 11;
        ods.appendices = 1;
        assert!(ods.concerns().is_empty());
    }

    #[test]
    fn the_summary_line_is_read_back() {
        let out = "[4/4] writing indexes\n\ndone: 20 files, 165 figures, 196 listings\n";
        let r = parse_convert(out, PathBuf::from("/s")).unwrap();
        assert_eq!((r.files, r.figures, r.listings), (20, 165, 196));
    }

    #[test]
    fn a_converter_that_printed_no_summary_is_an_error() {
        assert!(parse_convert("Traceback (most recent call last)\n", PathBuf::from("/s")).is_err());
    }

    #[test]
    fn a_derived_profile_is_parsed_from_json() {
        let json = r#"{"slug":"ods","title":"Object Design Style Guide","page_offset":22,
                       "offset_confidence":0.6,"body_start":23,"index_start":281,
                       "chapters":11,"appendices":1,"unlabelled":[]}"#;
        let p = parse_profile(json, Path::new("/books/ods.pdf")).unwrap();
        assert_eq!(p.page_offset, 22);
        assert_eq!(p.chapters, 11);
        assert!(p.concerns().is_empty());
    }

    #[test]
    fn enrolling_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("books-enrol-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sources.txt"), "nes-book\n").unwrap();
        assert!(!enrol(&dir, "nes-book").unwrap());
        assert!(enrol(&dir, "ods").unwrap());
        let txt = std::fs::read_to_string(dir.join("sources.txt")).unwrap();
        assert_eq!(txt, "nes-book\nods\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn enrolling_repairs_a_file_with_no_trailing_newline() {
        let dir = std::env::temp_dir().join(format!("books-enrol2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sources.txt"), "nes-book").unwrap();
        assert!(enrol(&dir, "ods").unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join("sources.txt")).unwrap(),
            "nes-book\nods\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
