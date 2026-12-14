//! Turning a PDF into an indexed source.
//!
//! The conversion itself is Python — `bind/bind.py` measures a book's typography
//! and writes markdown. This module owns the orchestration around it: derive a
//! profile, run the converter into `sources/`, register its category, rebuild.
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
    /// How the book was cut into files: `outline-labelled` when the outline or
    /// the printed opening pages said which entry is a chapter, or
    /// `outline-unlabelled` when nothing did and the outline was taken at face
    /// value. The second is a working fallback, not a failure — but it is a
    /// guess, and a guess that is never shown is a guess nobody checks.
    pub segmentation: String,
    /// `printed` when a folio was found, `pdf` when the book prints none and a
    /// citation therefore names the PDF page.
    pub citation: String,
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
        // Measured against every page, not only the pages that managed to vote: a
        // healthy book lands at 0.89-0.99, so a book under half is one whose folios
        // mostly did not extract, and its offset rests on very little.
        if self.confidence < 0.5 {
            out.push(format!(
                "only {:.0}% of pages agree on the offset — citations may be off",
                self.confidence * 100.0
            ));
        }
        if self.segmentation == "outline-unlabelled" {
            out.push(format!(
                "nothing labelled a chapter — all {} outline entries were taken in order, \
                 the last {} as appendices; check that split",
                self.chapters + self.appendices,
                self.appendices
            ));
        }
        if self.citation == "pdf" {
            out.push(
                "this book prints no page numbers — citations will read (PDF p. N)".into(),
            );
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
        segmentation: v.get("segmentation").and_then(Value::as_str)
            .unwrap_or("outline-labelled").to_string(),
        citation: v.get("citation").and_then(Value::as_str)
            .unwrap_or("printed").to_string(),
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
fn convert(kb_root: &Path, p: &Profile) -> Result<ConvertReport> {
    let dir = source_dir(kb_root, &p.slug);
    // Converting into `sources/` *is* enrolling, so a conversion that dies partway
    // leaves a directory holding a profile and poppler's XML but no markdown —
    // and that half-book is then listed as a source with nothing in it. Undo our
    // own mess, but never a directory that was already there: a re-conversion of
    // an existing book must not delete its markdown because bind.py failed.
    let ours = !dir.exists();
    let result = convert_into(&dir, p);
    if result.is_err() && ours {
        let _ = std::fs::remove_dir_all(&dir);
    }
    result
}

fn convert_into(dir: &Path, p: &Profile) -> Result<ConvertReport> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating {}", dir.display()))?;

    let profile_path = dir.join("book.json");
    if !profile_path.exists() {
        // The whole profile, not just its name. `convert`'s contract is that
        // book.json records what this conversion was made from — and the user
        // has just been shown these numbers and approved them, so re-deriving
        // them inside bind.py would make the approval meaningless and let a
        // later run silently disagree with the one that was confirmed. bind.py
        // measures only what is absent, so writing them is what pins them.
        let body = json!({
            "slug": p.slug,
            "title": p.title,
            "pdf": p.pdf.to_string_lossy(),
            "page_offset": p.page_offset,
            "body_start": p.body_start,
            "index_start": p.index_start,
            "chapters": p.chapters,
            "citation": p.citation,
            "segmentation": p.segmentation,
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
    parse_convert(&String::from_utf8_lossy(&out.stdout), dir.to_path_buf())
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

/// Register `slug` as a category the daemon will accept, in `config.yaml`.
///
/// Converting a book into `sources/` gets it indexed; it does not make it
/// *addressable*. knowledge-rag validates `category` against
/// `category_mappings` and rejects anything absent, and files chunks it cannot
/// map under `general`. A book added without this is therefore indexed,
/// findable by an unscoped search, and refused by the scoped search that the
/// whole category design exists to serve — which is exactly what happened to
/// object-design-style-guide: 634 chunks tagged `general`, and
/// `books catalog` reporting `searchable: true` over the top of it.
///
/// The mapping is `slug: slug`. A book is its own category, so the slug that
/// `books catalog` and the server's `list_categories` report is the very string
/// a scoped search takes.
///
/// Edited as text rather than round-tripped through a YAML serialiser, for the
/// reason the corpus template exists: this file is meant to stay readable and
/// diffable, comments and expansion groups included.
/// Add a book to the knowledge base: register its category, then convert it.
///
/// That order is the whole reason this function exists. The daemon watches
/// `sources/` and indexes what appears there on its own, deriving each chunk's
/// category from the path — so a mapping that arrives after the files do leaves
/// the book indexed but unreachable, its chunks stamped `general`. That has
/// happened here, to 1,784 chunks.
///
/// It used to be a comment at the call site, which is the wrong altitude: nothing
/// stopped the next caller getting it backwards, and the failure is invisible
/// until a scoped search comes back empty. `register_category` and `convert` are
/// private now, so this is the only way in.
///
/// `registered` runs when the category is new, after it is written and before
/// anything is converted, and an error from it stops the add. Writing the mapping
/// is not enough while a daemon runs: knowledge-rag reads `category_mappings` only
/// at startup, so its watcher would file the new book under `general` all the
/// same. The caller restarts a running daemon here, and announces the step,
/// because conversion then runs silently for minutes.
pub fn add(
    kb_root: &Path,
    p: &Profile,
    registered: impl FnOnce(&str) -> Result<()>,
) -> Result<ConvertReport> {
    crate::discover::ensure_config(kb_root)?;
    if register_category(kb_root, &p.slug)? {
        registered(&p.slug)?;
    }
    convert(kb_root, p)
}

fn register_category(corpus_dir: &Path, slug: &str) -> Result<bool> {
    let path = corpus_dir.join("config.yaml");
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;

    let entry = format!("  {slug}: {slug}\n");
    let mut out = String::with_capacity(text.len() + entry.len());
    let (mut in_block, mut saw_block, mut written) = (false, false, false);

    for line in text.lines() {
        if in_block {
            let body = line.trim_start();
            let indented = line.starts_with(' ') || line.starts_with('\t');
            if indented && !body.is_empty() {
                if body.split(':').next().map(str::trim) == Some(slug) {
                    return Ok(false);
                }
                out.push_str(line);
                out.push('\n');
                continue;
            }
            // The block ended: a blank line, a comment at column 0, or the next
            // key. Append here so the new entry stays inside it.
            out.push_str(&entry);
            written = true;
            in_block = false;
        }
        if line.trim_end() == "category_mappings:" {
            saw_block = true;
            in_block = true;
        }
        out.push_str(line);
        out.push('\n');
    }

    // The block ran to the end of the file, or there was none at all.
    if in_block {
        out.push_str(&entry);
        written = true;
    } else if !saw_block {
        out.push_str(&format!("\ncategory_mappings:\n{entry}"));
        written = true;
    }

    std::fs::write(&path, out).with_context(|| format!("writing {}", path.display()))?;
    Ok(written)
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
            segmentation: "outline-labelled".into(),
            citation: "printed".into(),
        }
    }

    #[test]
    fn an_unlabelled_outline_says_so_rather_than_passing_silently() {
        // The fallback empties `unlabelled`, which used to be the only thing
        // that spoke up. Without this the strongest guess in the pipeline is
        // also the quietest.
        let mut p = profile();
        p.segmentation = "outline-unlabelled".into();
        let c = p.concerns();
        assert_eq!(c.len(), 1);
        assert!(c[0].contains("nothing labelled a chapter"));
        assert!(c[0].contains("19 outline entries"));
    }

    #[test]
    fn a_book_with_no_printed_folio_says_which_page_it_cites() {
        let mut p = profile();
        p.citation = "pdf".into();
        assert!(p.concerns().iter().any(|c| c.contains("(PDF p. N)")));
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
        // 0.93 on the NES book and 0.92 on Object Design Style Guide: the pages
        // that do not agree are roman-numbered front matter, not disagreement.
        let mut ods = profile();
        ods.confidence = 0.92;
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


    /// A corpus config, shaped like the real one: the mapping block is followed
    /// by a comment and another key, and both have to survive.
    fn config_dir(tag: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("books-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.yaml"), body).unwrap();
        dir
    }

    const CONFIG: &str = "\
server:
  port: 8801

category_mappings:
  nes-book: nes-book

# Expansion only affects keyword recall.
query_expansion_groups:
  - [\"ppu\", \"picture processing unit\"]
";

    #[test]
    fn a_new_category_lands_inside_the_block() {
        let dir = config_dir("cat1", CONFIG);
        assert!(register_category(&dir, "ods").unwrap());
        let out = std::fs::read_to_string(dir.join("config.yaml")).unwrap();
        assert!(
            out.contains("  nes-book: nes-book\n  ods: ods\n"),
            "the new mapping must sit with the existing ones"
        );
        // Everything below the block has to survive: losing the expansion groups
        // would quietly degrade keyword recall with nothing to show for it.
        assert!(out.contains("query_expansion_groups:"), "later keys kept");
        assert!(out.contains("# Expansion only affects"), "comments kept");
        assert!(out.contains("port: 8801"), "earlier keys kept");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn registering_the_same_category_twice_changes_nothing() {
        let dir = config_dir("cat2", CONFIG);
        assert!(!register_category(&dir, "nes-book").unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join("config.yaml")).unwrap(),
            CONFIG,
            "an already-mapped category must not rewrite the file"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_config_with_no_mapping_block_gains_one() {
        let dir = config_dir("cat3", "server:\n  port: 8801\n");
        assert!(register_category(&dir, "ods").unwrap());
        let out = std::fs::read_to_string(dir.join("config.yaml")).unwrap();
        assert!(out.contains("category_mappings:\n  ods: ods\n"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The first book on a fresh root registers into the shipped template, whose
    /// mapping block is empty and followed by a blank line and comments.
    #[test]
    fn the_first_book_registers_into_the_shipped_template() {
        let dir = std::env::temp_dir().join(format!("books-tpl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::discover::ensure_config(&dir).unwrap();

        assert!(register_category(&dir, "ods").unwrap());
        let out = std::fs::read_to_string(dir.join("config.yaml")).unwrap();
        assert!(out.contains("category_mappings:\n  ods: ods\n"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The step between registering and converting is where a running daemon
    /// gets restarted. It must see the category already written and nothing
    /// converted yet, and a failure there must stop the add before any markdown
    /// appears for the watcher to file under `general`.
    #[test]
    fn a_new_category_is_written_before_conversion_and_a_failed_step_stops_the_add() {
        let dir = std::env::temp_dir().join(format!("books-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let err = add(&dir, &profile(), |slug| {
            let cfg = std::fs::read_to_string(dir.join("config.yaml")).unwrap();
            assert!(cfg.contains(&format!("  {slug}: {slug}\n")), "registered first");
            assert!(!dir.join("sources").join(slug).exists(), "nothing converted yet");
            anyhow::bail!("daemon would not restart")
        })
        .unwrap_err();

        assert_eq!(err.to_string(), "daemon would not restart");
        assert!(!dir.join("sources/nes-book").exists(), "no conversion after a failure");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_mapping_block_at_the_end_of_the_file_still_gains_the_entry() {
        let dir = config_dir("cat4", "category_mappings:\n  nes-book: nes-book\n");
        assert!(register_category(&dir, "ods").unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join("config.yaml")).unwrap(),
            "category_mappings:\n  nes-book: nes-book\n  ods: ods\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
