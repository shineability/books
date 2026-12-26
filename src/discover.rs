//! Reads the knowledge base from disk.
//!
//! Everything here works with every daemon stopped: chunk counts come straight
//! out of `chroma.sqlite3` and BM25 sizes out of the daemon log, so the tool is
//! useful for inspection without starting anything.

use crate::model::{Bm25Health, DaemonState, Index, Library, Source};
use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDateTime};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The subset of `~/books/config.yaml` this tool reads. Unknown keys are ignored,
/// so knowledge-rag can grow its config without breaking discovery.
#[derive(Debug, Deserialize)]
struct RootConfig {
    #[serde(default)]
    server: ServerSection,
    /// Slug → category. Both sides are written identically by `books add`; the
    /// value is what a chunk is actually tagged with, so that is what counts as
    /// an addressable category.
    #[serde(default)]
    category_mappings: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct ServerSection {
    port: Option<u16>,
}

/// Default port knowledge-rag falls back to when `server.port` is absent (`config.py:757`).
const DEFAULT_PORT: u16 = 8179;

/// The config a root starts with, checked in as `config.example.yaml`.
const CONFIG_TEMPLATE: &str = include_str!("../config.example.yaml");

/// Write `<root>/config.yaml` from the template when there is none, creating the
/// root if needed. Returns whether it wrote one; an existing file is never touched.
///
/// Both ways into a fresh root need it. `books add` registers the book's category
/// in this file and failed with `reading …/config.yaml` before anything else.
/// The daemon is worse, because it does not fail: without the file, knowledge-rag
/// starts on its own defaults (port 8179, `./documents`, `./models_cache`). The
/// keepalive then probes :8801, never gets an answer, and restarts the daemon
/// every 60 seconds.
pub fn ensure_config(root: &Path) -> Result<bool> {
    let path = root.join("config.yaml");
    if path.exists() {
        return Ok(false);
    }
    fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    fs::write(&path, CONFIG_TEMPLATE).with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

pub fn books_root() -> PathBuf {
    std::env::var_os("BOOKS_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join("books"))
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .expect("HOME is not set")
}

pub fn scan(root: &Path) -> Result<Library> {
    let mut sources = scan_sources(&root.join("sources"))?;
    let records = indexed_versions(&root.join("data/index_metadata.json"));
    for s in &mut sources {
        s.pending = pending_files(&s.path, &s.slug, &records);
    }
    let mut index = read_index(root)?;
    if index.daemon.is_running() {
        let log = fs::read_to_string(root.join("daemon.log")).unwrap_or_default();
        let any_pending = sources.iter().any(|s| s.pending > 0);
        (index.indexing, index.percent) = parse_pass(&log, any_pending);
    }
    Ok(Library {
        sources,
        index,
        root: root.to_path_buf(),
    })
}

fn scan_sources(dir: &Path) -> Result<Vec<Source>> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        let (files, bytes) = markdown_size(&path);
        let (title, author) = read_profile(&path);
        let (summary, keywords) = read_description(&path);
        out.push(Source {
            slug: entry.file_name().to_string_lossy().into_owned(),
            path,
            files,
            pending: 0,
            bytes,
            title,
            author,
            summary,
            keywords,
        });
    }
    out.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(out)
}

/// Title and author out of a source's `book.json`.
///
/// Deliberately forgiving: a malformed or absent profile costs a nicer label, not
/// a failed scan, so every error path here returns `(None, None)`.
fn read_profile(dir: &Path) -> (Option<String>, Option<String>) {
    let Some(v) = profile_json(dir) else {
        return (None, None);
    };
    (text(v.get("title")), text(v.get("author")))
}

/// Summary and keywords out of a source's `book.json`, as forgiving as
/// `read_profile`: a book nobody has described yet is still a book.
fn read_description(dir: &Path) -> (Option<String>, Vec<String>) {
    let Some(v) = profile_json(dir) else {
        return (None, Vec::new());
    };
    let keywords = v
        .get("keywords")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|k| text(Some(k))).collect())
        .unwrap_or_default();
    (text(v.get("summary")), keywords)
}

fn profile_json(dir: &Path) -> Option<serde_json::Value> {
    let raw = fs::read_to_string(dir.join("book.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

/// A trimmed, non-empty string, or nothing.
fn text(v: Option<&serde_json::Value>) -> Option<String> {
    v.and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// What the daemon will actually index: `supported_formats` is `.md`, so a book's
/// `book.json` and the poppler XML beside it are not documents. Counting them
/// makes a source that failed to convert look like it holds two files.
///
/// One definition, because the answer decides three separate things — how many
/// files a book reports, which files `books reindex <slug>` marks, and which the
/// unindexed-document check walks. Those numbers get compared to each other, so
/// a book whose files are `.MD` must not be twelve files to one and none to the
/// next.
pub(crate) fn is_markdown(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// Recursive count and byte total of the markdown under `dir`. Symlinks are not
/// followed: a source is a real directory of markdown, and nothing under
/// `~/books` links sideways.
fn markdown_size(dir: &Path) -> (usize, u64) {
    let mut files = 0;
    let mut bytes = 0;
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            let (f, b) = markdown_size(&entry.path());
            files += f;
            bytes += b;
        } else if ft.is_file() && is_markdown(&entry.path()) {
            files += 1;
            bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    (files, bytes)
}

/// Recursive byte total of everything under `dir`, markdown or not — what
/// `data/` costs on disk. Symlinks are not followed, as above.
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(ft) if ft.is_dir() => dir_bytes(&entry.path()),
            Ok(ft) if ft.is_file() => entry.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

/// The one search engine, read from `~/books` itself.
///
/// Every path is fixed by knowledge-rag's own defaults relative to `BASE_DIR`
/// (`config.py:551`), which is what `KNOWLEDGE_RAG_DIR` is set to. A root with no
/// `config.yaml` is still described — port, categories and chunks simply come
/// back empty — because "not set up yet" is a state the screen should show, not
/// an error that stops it drawing.
fn read_index(root: &Path) -> Result<Index> {
    let bm25 = last_bm25(&root.join("daemon.log"));
    let cfg = match fs::read_to_string(root.join("config.yaml")) {
        Ok(raw) => serde_saphyr::from_str::<RootConfig>(&raw)
            .with_context(|| format!("parsing {}/config.yaml", root.display()))?,
        Err(_) => RootConfig {
            server: ServerSection::default(),
            category_mappings: Default::default(),
        },
    };

    Ok(Index {
        port: cfg.server.port.unwrap_or(DEFAULT_PORT),
        categories: cfg.category_mappings.into_values().collect(),
        chunks: chunk_count(&root.join("data/chroma_db/chroma.sqlite3")),
        index_bytes: dir_bytes(&root.join("data")),
        bm25: bm25.map(|(n, _)| n),
        bm25_current: bm25.is_some_and(|(_, current)| current),
        indexing: false,
        percent: None,
        daemon: daemon_state(root),
        root: root.to_path_buf(),
    })
}

/// Chunks in the live Chroma collection, read directly so no daemon is needed.
///
/// Scoped through `segments` to the collection, never a bare `COUNT(*)` over
/// `embeddings`: a zero-downtime rebuild indexes into `<name>__staging_<epoch>`
/// and only promotes it once validation passes. A rebuild that fails leaves that
/// staging collection behind, and a DB-wide count then silently adds its rows to
/// the live ones — which is exactly how a healthy 678-chunk index once read as
/// 1082 with "bm25 mismatched" against it.
///
/// Returns `None` when the database is absent or unreadable rather than erroring:
/// a corpus that has never been indexed is a normal state, not a failure.
fn chunk_count(db: &Path) -> Option<usize> {
    if !db.is_file() {
        return None;
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    conn.query_row(LIVE_CHUNKS, [], |r| r.get::<_, i64>(0))
        .ok()
        .map(|n| n as usize)
}

/// Markdown files under `~/books/sources/` that the index has never seen, as
/// paths relative to `sources/`.
///
/// This exists because the daemon only ever *watches* for changes. A book
/// converted while it was stopped is invisible to it: it starts, arms the watcher
/// for the future, and never looks at what is already there (`server.py:4642`).
/// So converting a book and then starting the daemon leaves it on disk and
/// completely unindexed.
///
/// Compared relative rather than absolute on purpose. The index stores the
/// absolute path baked in at ingest time, so moving the root would otherwise make
/// every file on disk look new — which is precisely what a rename of the corpus
/// directory once did, turning a catch-up into a re-embed of all 39 files.
///
/// An absent database returns nothing rather than everything: a root that has
/// never been indexed is the first-build case, which `serve` already handles.
pub fn unindexed_documents(root: &Path) -> Vec<String> {
    let sources = root.join("sources");
    let db = root.join("data/chroma_db/chroma.sqlite3");
    let Some(indexed) = indexed_relpaths(&db) else {
        return Vec::new();
    };
    let mut missing: Vec<String> = markdown_under(&sources, &sources)
        .into_iter()
        .filter(|p| !indexed.contains(p))
        .collect();
    missing.sort();
    missing
}

/// The modification time and size each file had when it was last indexed, by its
/// path below `sources/`.
///
/// This is the engine's own record, and the same two values decide there whether
/// a file needs indexing. The engine saves it when a pass ends, so a book leaves
/// the pending state all at once rather than file by file. No readable record
/// means nothing has been indexed, not an error.
fn indexed_versions(path: &Path) -> HashMap<String, (NaiveDateTime, u64)> {
    let records: HashMap<String, serde_json::Value> = fs::read(path)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default();
    records
        .values()
        .filter_map(|r| {
            let rel = r.get("source")?.as_str()?.split_once("/sources/")?.1;
            // Python's `isoformat()`: local time, with no zone.
            let modified = r.get("file_mtime")?.as_str()?.parse().ok()?;
            Some((rel.to_string(), (modified, r.get("file_size")?.as_u64()?)))
        })
        .collect()
}

/// Markdown files of one book that are new, or changed since they were indexed.
fn pending_files(
    book: &Path,
    slug: &str,
    records: &HashMap<String, (NaiveDateTime, u64)>,
) -> usize {
    markdown_under(book, book)
        .iter()
        .filter(|rel| {
            let Some((modified, size)) = records.get(&format!("{slug}/{rel}")) else {
                return true;
            };
            let Ok(meta) = fs::metadata(book.join(rel)) else {
                return false; // deleted while we were looking
            };
            let Ok(on_disk) = meta.modified() else {
                return false;
            };
            let on_disk = DateTime::<Local>::from(on_disk).naive_local();
            // Python keeps the time as a float, so the last microsecond is rounded.
            let apart = (on_disk - *modified).num_microseconds().unwrap_or(i64::MAX);
            meta.len() != *size || apart.abs() > 2
        })
        .count()
}

/// Every `.md` file under `dir`, as a path relative to `base`.
fn markdown_under(dir: &Path, base: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(markdown_under(&path, base));
        } else if is_markdown(&path)
            && let Ok(rel) = path.strip_prefix(base)
        {
            out.push(rel.to_string_lossy().into_owned());
        }
    }
    out
}

/// Source paths the live index knows, reduced to their part below `sources/`.
///
/// `None` when there is no readable database, which is not an error: see
/// [`unindexed_documents`].
fn indexed_relpaths(db: &Path) -> Option<std::collections::HashSet<String>> {
    if !db.is_file() {
        return None;
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    let mut stmt = conn.prepare(INDEXED_SOURCES).ok()?;
    let rows: std::collections::HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .ok()?
        .filter_map(std::result::Result::ok)
        .filter_map(|abs| abs.split_once("/sources/").map(|(_, rel)| rel.to_string()))
        .collect();
    Some(rows)
}

/// Distinct `source` values in every collection that is not a staging area.
const INDEXED_SOURCES: &str = r"
    SELECT DISTINCT m.string_value
      FROM embedding_metadata m
      JOIN embeddings e ON e.id = m.id
      JOIN segments s ON s.id = e.segment_id
      JOIN collections c ON c.id = s.collection
     WHERE m.key = 'source'
       AND m.string_value IS NOT NULL
       AND c.name NOT LIKE '%\_\_staging\_%' ESCAPE '\'
";

/// Rows in every collection that is not a rebuild staging area.
///
/// The live collection is named by `search.collection_name` and defaults to
/// `knowledge_base`, so it is matched by exclusion rather than by name — that
/// stays correct for a corpus that configures a different one.
const LIVE_CHUNKS: &str = r"
    SELECT COUNT(*)
      FROM embeddings e
      JOIN segments s ON s.id = e.segment_id
      JOIN collections c ON c.id = s.collection
     WHERE c.name NOT LIKE '%\_\_staging\_%' ESCAPE '\'
";

/// How many of one book's files the live index has seen.
///
/// `books add` polls this: the daemon's own watcher is what indexes a newly
/// converted book — `[WATCHER] Auto-reindexed: 4 new` — so the command's job is
/// to write the files in the right order and then wait for the daemon to notice,
/// not to index anything itself.
pub fn indexed_file_count(root: &Path, slug: &str) -> usize {
    let db = root.join("data/chroma_db/chroma.sqlite3");
    let Ok(conn) = rusqlite::Connection::open(&db) else {
        return 0;
    };
    // Counted in SQL rather than by pulling every path back and filtering. This is
    // polled every 1.5s for up to ten minutes while `books add` waits for the
    // watcher, and the whole-library form materialised a String per file per poll
    // — 45 of them to keep the one that mattered.
    let pattern = format!("%/sources/{}/%", like_escape(slug));
    conn.query_row(INDEXED_FILES_UNDER, [pattern], |r| r.get::<_, i64>(0))
        .map(|n| n.max(0) as usize)
        .unwrap_or(0)
}

/// Neutralise LIKE's own wildcards so a slug is matched literally. Paired with
/// `ESCAPE '\\'` in the query.
fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// How many distinct files one book has in every collection that is not staging.
const INDEXED_FILES_UNDER: &str = r"
    SELECT COUNT(DISTINCT m.string_value)
      FROM embedding_metadata m
      JOIN embeddings e ON e.id = m.id
      JOIN segments s ON s.id = e.segment_id
      JOIN collections c ON c.id = s.collection
     WHERE m.key = 'source'
       AND m.string_value IS NOT NULL
       AND m.string_value LIKE ?1 ESCAPE '\'
       AND c.name NOT LIKE '%\_\_staging\_%' ESCAPE '\'
";

/// Size of the BM25 corpus, from the last `BM25 index built with N documents`
/// line in the daemon log. This is the only place the server reports it.
fn last_bm25(log: &Path) -> Option<(usize, bool)> {
    parse_last_bm25(&fs::read_to_string(log).ok()?)
}

/// The last BM25 size in a log, and whether the running process wrote it.
///
/// Last, not first: a log accumulates across restarts. And a BM25 line older than
/// the last `Loaded config from` — the first thing every process prints — belongs
/// to a predecessor, because BM25 is not built until the first query arrives.
fn parse_last_bm25(log: &str) -> Option<(usize, bool)> {
    let mut count = None;
    let mut started_since = false;
    for line in log.lines() {
        if crate::engine_log::is_process_start(line) {
            started_since = true;
        }
        if let Some(n) = crate::engine_log::bm25_size(line) {
            count = Some(n);
            started_since = false;
        }
    }
    count.map(|n| (n, !started_since))
}

/// Whether the last process in a log is in the middle of a watcher pass, and how
/// far it is.
///
/// The engine reports the end of a pass only when the pass changed something, so
/// a start with no end is not enough. A pass counts as running while files are
/// pending, or once its progress shows files that were not skipped: that is how a
/// new engine version re-embeds a library whose files have not changed.
fn parse_pass(log: &str, any_pending: bool) -> (bool, Option<u8>) {
    use crate::engine_log::{
        index_progress, is_process_start, is_watcher_failure, is_watcher_pass, is_watcher_start,
    };
    let mut started = false;
    let mut progress = None;
    for line in log.lines() {
        if is_process_start(line) || is_watcher_pass(line) || is_watcher_failure(line) {
            started = false;
            progress = None;
        } else if is_watcher_start(line) {
            started = true;
            progress = None;
        } else if started && let Some(p) = index_progress(line) {
            progress = Some(p);
        }
    }
    let working = progress.is_some_and(|(done, _, skipped)| skipped < done);
    if started && (any_pending || working) {
        (true, progress.map(|(_, percent, _)| percent))
    } else {
        (false, None)
    }
}

/// The daemon's state, preferring knowledge-rag's own lock file over the pidfile
/// we write. The lock names the process that holds the port; our pidfile names
/// whatever we launched, which is not always the same process.
///
/// The pidfile is still consulted, because a daemon that is still starting up has
/// not written its lock yet.
fn daemon_state(dir: &Path) -> DaemonState {
    let pid = crate::daemon::serving_pid(dir)
        .or_else(|| read_pid(&dir.join("daemon.pid")));
    match pid {
        Some(pid) if crate::daemon::alive(pid) => DaemonState::Running { pid },
        Some(pid) => DaemonState::Stale { pid },
        None => DaemonState::Stopped,
    }
}

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Human-readable byte size, for the `--list` output.
pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 4] = ["B", "K", "M", "G"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{}{}", b, UNITS[0])
    } else {
        format!("{:.0}{}", v, UNITS[u])
    }
}

pub fn health_label(h: Bm25Health) -> String {
    match h {
        Bm25Health::Ok => "ok".into(),
        Bm25Health::Duplicated(n) => format!("DUPLICATED x{n}"),
        Bm25Health::Mismatched => "mismatched".into(),
        Bm25Health::Unknown => "-".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh root must come up where the keepalive and Claude Code look for it,
    /// not on knowledge-rag's default port.
    #[test]
    fn a_fresh_root_gets_a_config_serving_on_8801() {
        let root = scratch("fresh").join("books");
        assert!(ensure_config(&root).unwrap(), "nothing there, so it writes one");

        let index = read_index(&root).unwrap();
        assert_eq!(index.port, 8801);
        assert!(index.categories.is_empty(), "no books yet");

        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn an_existing_config_is_left_alone() {
        let root = scratch("kept");
        fs::write(root.join("config.yaml"), "server:\n  port: 8811\n").unwrap();

        assert!(!ensure_config(&root).unwrap());
        assert_eq!(read_index(&root).unwrap().port, 8811);

        let _ = fs::remove_dir_all(&root);
    }

    /// A log accumulates across restarts. The nes corpus really did log 1356 first
    /// (the double-populate bug) and 678 after a restart fixed it; only the latter
    /// describes the running process.
    /// A conversion that dies partway leaves `book.json` and poppler's XML but no
    /// markdown. Counting every file made that half-book report "2 files, 336K" and
    /// read as a healthy source; only `.md` is a document the daemon will index.
    #[test]
    fn a_source_is_measured_by_its_markdown_alone() {
        let dir = std::env::temp_dir().join(format!("kbmd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let book = dir.join("half-converted");
        fs::create_dir_all(&book).unwrap();
        fs::write(book.join("book.json"), "{\"slug\":\"half-converted\"}").unwrap();
        fs::write(book.join("_book.xml"), "<pdf2xml/>").unwrap();

        let sources = scan_sources(&dir).unwrap();
        assert_eq!(sources.len(), 1, "the directory is still a source");
        assert_eq!(sources[0].files, 0, "neither file is a document");
        assert_eq!(sources[0].bytes, 0);

        fs::write(book.join("01-intro.md"), "# Intro\n").unwrap();
        let sources = scan_sources(&dir).unwrap();
        assert_eq!(sources[0].files, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn takes_the_last_bm25_line_not_the_first() {
        let log = "\
[INFO] Loaded config from /x/config.yaml
[INFO] Indexed 23 documents with 678 chunks
[INFO] BM25 index built with 1356 documents
[INFO] Uvicorn running on http://127.0.0.1:8801
[INFO] BM25 index built with 678 documents
";
        assert_eq!(parse_last_bm25(log), Some((678, true)));
    }

    /// The shape a failed zero-downtime rebuild leaves behind: the live collection
    /// intact and an abandoned staging collection beside it. A DB-wide `COUNT(*)`
    /// answers 1082 here; only the live 678 is a real chunk count.
    #[test]
    fn ignores_an_abandoned_staging_collection() {
        let dir = std::env::temp_dir().join(format!("kbchunks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("chroma.sqlite3");

        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE collections (id TEXT PRIMARY KEY, name TEXT);
             CREATE TABLE segments (id TEXT PRIMARY KEY, collection TEXT);
             CREATE TABLE embeddings (id INTEGER PRIMARY KEY, segment_id TEXT, embedding_id TEXT);
             INSERT INTO collections VALUES ('c-live', 'knowledge_base'),
                                            ('c-stage', 'knowledge_base__staging_1788710535');
             INSERT INTO segments VALUES ('s-live', 'c-live'), ('s-stage', 'c-stage');",
        )
        .unwrap();
        for (seg, n) in [("s-live", 678), ("s-stage", 404)] {
            for i in 0..n {
                conn.execute(
                    "INSERT INTO embeddings (segment_id, embedding_id) VALUES (?1, ?2)",
                    rusqlite::params![seg, format!("{seg}-{i}")],
                )
                .unwrap();
            }
        }
        drop(conn);

        assert_eq!(chunk_count(&db), Some(678));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_chunk_count_without_a_database() {
        assert_eq!(chunk_count(Path::new("/nonexistent/chroma.sqlite3")), None);
    }

    /// Build a root holding `on_disk` markdown files under `sources/`, whose index
    /// records `indexed` under the absolute prefix `recorded_under`.
    fn indexed_root(tag: &str, on_disk: &[&str], indexed: &[&str], recorded_under: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("books-unindexed-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sources = dir.join("sources");
        for rel in on_disk {
            let p = sources.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "# x\n").unwrap();
        }
        let db_dir = dir.join("data/chroma_db");
        fs::create_dir_all(&db_dir).unwrap();
        let conn = rusqlite::Connection::open(db_dir.join("chroma.sqlite3")).unwrap();
        conn.execute_batch(
            "CREATE TABLE collections (id TEXT PRIMARY KEY, name TEXT);
             CREATE TABLE segments (id TEXT PRIMARY KEY, collection TEXT);
             CREATE TABLE embeddings (id INTEGER PRIMARY KEY, segment_id TEXT);
             CREATE TABLE embedding_metadata (id INTEGER, key TEXT, string_value TEXT);
             INSERT INTO collections VALUES ('c', 'knowledge_base');
             INSERT INTO segments VALUES ('s', 'c');",
        )
        .unwrap();
        for (i, rel) in indexed.iter().enumerate() {
            let id = i as i64 + 1;
            conn.execute("INSERT INTO embeddings (id, segment_id) VALUES (?1, 's')", [id])
                .unwrap();
            conn.execute(
                "INSERT INTO embedding_metadata VALUES (?1, 'source', ?2)",
                rusqlite::params![id, format!("{recorded_under}/sources/{rel}")],
            )
            .unwrap();
        }
        drop(conn);
        dir
    }

    /// A book as the engine recorded it: `01.md` indexed, with this time and size.
    fn recorded_book(tag: &str, modified: DateTime<Local>, size: u64) -> PathBuf {
        let dir = scratch(tag);
        let file = dir.join("sources/nes-book/01.md");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "# x\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(at(1_788_820_420_123_456).into())
            .unwrap();
        fs::create_dir_all(dir.join("data")).unwrap();
        fs::write(
            dir.join("data/index_metadata.json"),
            serde_json::json!({ "a1": {
                "source": "/Users/x/books/sources/nes-book/01.md",
                "file_mtime": modified.format("%Y-%m-%dT%H:%M:%S%.6f").to_string(),
                "file_size": size,
            }})
            .to_string(),
        )
        .unwrap();
        dir
    }

    fn at(micros: i64) -> DateTime<Local> {
        DateTime::<Local>::from(std::time::SystemTime::UNIX_EPOCH)
            + chrono::Duration::microseconds(micros)
    }

    #[test]
    fn a_file_indexed_as_it_is_on_disk_is_not_pending() {
        // One microsecond off: Python rounds the time through a float.
        let dir = recorded_book("indexed", at(1_788_820_420_123_457), 4);
        assert_eq!(scan(&dir).unwrap().sources[0].pending, 0);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_new_or_changed_file_is_pending() {
        let older = recorded_book("older", at(1_788_820_419_123_456), 4);
        assert_eq!(scan(&older).unwrap().sources[0].pending, 1);
        fs::remove_dir_all(&older).ok();

        let resized = recorded_book("resized", at(1_788_820_420_123_456), 5);
        assert_eq!(scan(&resized).unwrap().sources[0].pending, 1);
        fs::write(resized.join("sources/nes-book/02.md"), "# y\n").unwrap();
        assert_eq!(scan(&resized).unwrap().sources[0].pending, 2);
        fs::remove_dir_all(&resized).ok();
    }

    #[test]
    fn without_a_record_every_file_is_pending() {
        let dir = indexed_root("norecord", &["a/01.md", "a/02.md"], &[], "/x");
        assert_eq!(scan(&dir).unwrap().sources[0].pending, 2);
        fs::remove_dir_all(&dir).ok();
    }

    const START: &str = "[WATCHER] 7 file(s) changed, starting incremental reindex...\n";

    #[test]
    fn a_pass_runs_from_its_start_line_to_its_end_line() {
        let running = format!("{START}[INDEX] Progress: 208/264 (78%) — 0 new, 200 skipped\n");
        assert_eq!(parse_pass(&running, true), (true, Some(78)));
        for end in [
            "[WATCHER] Auto-reindexed: 7 new, 0 updated, 0 deleted\n",
            "[WATCHER] Reindex failed: disk full\n",
            "[INFO] Loaded config from /x/config.yaml\n",
        ] {
            assert_eq!(parse_pass(&format!("{running}{end}"), true), (false, None));
        }
    }

    #[test]
    fn a_small_pass_runs_without_a_percentage() {
        assert_eq!(parse_pass(START, true), (true, None));
    }

    /// The engine logs no end line for a pass that found nothing to do.
    #[test]
    fn a_pass_that_changed_nothing_does_not_look_stuck() {
        assert_eq!(parse_pass(START, false), (false, None));
        let skipped = format!("{START}[INDEX] Progress: 260/264 (98%) — 0 new, 260 skipped\n");
        assert_eq!(parse_pass(&skipped, false), (false, None));
    }

    #[test]
    fn re_embedding_unchanged_files_is_still_a_pass() {
        let log = format!("{START}[INDEX] Progress: 26/264 (9%) — 0 new, 0 skipped\n");
        assert_eq!(parse_pass(&log, false), (true, Some(9)));
    }

    /// `books add` waits on this count, so it must see one book and not its
    /// neighbours — including a neighbour whose slug is a prefix of it.
    #[test]
    fn counts_one_book_out_of_the_index() {
        let dir = indexed_root(
            "count",
            &[],
            &["nes-book/01.md", "nes-book/02.md", "nes-book-notes/01.md", "ods/01.md"],
            "/Users/x/books",
        );
        assert_eq!(indexed_file_count(&dir, "nes-book"), 2);
        assert_eq!(indexed_file_count(&dir, "nes-book-notes"), 1);
        assert_eq!(indexed_file_count(&dir, "absent"), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `_` is a LIKE wildcard. An unescaped slug would let one book count another.
    #[test]
    fn a_slug_is_matched_literally_not_as_a_pattern() {
        let dir = indexed_root("like", &[], &["a-b/01.md", "a_b/01.md"], "/Users/x/books");
        assert_eq!(indexed_file_count(&dir, "a_b"), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The failure this function exists for: a book converted while the daemon
    /// was stopped, which the watcher will never notice on its own.
    #[test]
    fn a_document_the_index_has_never_seen_is_reported() {
        let dir = indexed_root(
            "new",
            &["nes-book/01.md", "ods/01.md", "ods/02.md"],
            &["nes-book/01.md"],
            "/Users/x/books",
        );
        assert_eq!(
            unindexed_documents(&dir),
            vec!["ods/01.md".to_string(), "ods/02.md".to_string()]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The index stores the absolute path baked in at ingest time. Comparing those
    /// directly would make every file look new the moment the root moves — and
    /// then "catch up on what is missing" means re-embedding everything.
    #[test]
    fn a_moved_root_does_not_make_every_file_look_new() {
        let dir = indexed_root(
            "moved",
            &["nes-book/01.md"],
            &["nes-book/01.md"],
            "/Volumes/external/books",
        );
        assert!(unindexed_documents(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A root with no index at all is the first-build case, which `serve` already
    /// handles. Reporting all of its files here would start a second indexing pass
    /// on top of the one already running.
    #[test]
    fn a_root_that_was_never_indexed_reports_nothing() {
        let dir = std::env::temp_dir().join(format!("books-noindex-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sources/ods")).unwrap();
        fs::write(dir.join("sources/ods/01.md"), "# x\n").unwrap();
        assert!(unindexed_documents(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_bm25_line_yet() {
        assert_eq!(parse_last_bm25("[INFO] Loaded config from /x\n"), None);
    }

    /// BM25 builds on the first query, so a daemon restarted a minute ago has a
    /// log whose newest BM25 line describes the process before it. Reporting that
    /// as the running daemon's health is how a green screen hides a broken index.
    #[test]
    fn a_bm25_line_older_than_the_last_startup_is_not_current() {
        let log = "\
[INFO] Loaded config from /x/config.yaml
[INFO] BM25 index built with 678 documents
[INFO] Loaded config from /x/config.yaml
[INFO] Uvicorn running on http://127.0.0.1:8801
";
        assert_eq!(parse_last_bm25(log), Some((678, false)));
    }

    fn index_with(chunks: Option<usize>, bm25: Option<usize>) -> Index {
        Index {
            root: PathBuf::from("/tmp/t"),
            port: 8801,
            categories: Default::default(),
            chunks,
            index_bytes: 0,
            bm25,
            bm25_current: true,
            indexing: false,
            percent: None,
            daemon: DaemonState::Stopped,
        }
    }

    #[test]
    fn one_bm25_entry_per_chunk_is_healthy() {
        assert_eq!(index_with(Some(678), Some(678)).bm25_health(), Bm25Health::Ok);
    }

    /// The bug that cost an hour: BM25 populated twice, every keyword rank doubled,
    /// semantic search untouched so nothing looks wrong.
    #[test]
    fn exact_multiple_is_the_double_populate_bug() {
        assert_eq!(
            index_with(Some(678), Some(1356)).bm25_health(),
            Bm25Health::Duplicated(2)
        );
    }

    #[test]
    fn non_multiple_is_mismatched_not_duplicated() {
        assert_eq!(index_with(Some(678), Some(700)).bm25_health(), Bm25Health::Mismatched);
    }

    #[test]
    fn never_indexed_is_unknown_not_a_failure() {
        assert_eq!(index_with(None, None).bm25_health(), Bm25Health::Unknown);
        assert_eq!(index_with(Some(678), None).bm25_health(), Bm25Health::Unknown);
    }

    /// A stale figure is not evidence either way, however healthy it looks.
    #[test]
    fn a_previous_runs_figure_yields_no_verdict() {
        let mut c = index_with(Some(678), Some(678));
        c.bm25_current = false;
        assert_eq!(c.bm25_health(), Bm25Health::Unknown);
        let mut c = index_with(Some(678), Some(1356));
        c.bm25_current = false;
        assert_eq!(c.bm25_health(), Bm25Health::Unknown);
    }

    /// Guard against a divide-by-zero dressed up as a health verdict.
    #[test]
    fn zero_chunks_with_bm25_entries_is_mismatched() {
        assert_eq!(index_with(Some(0), Some(5)).bm25_health(), Bm25Health::Mismatched);
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("books-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_profile_supplies_the_books_title_and_author() {
        let d = scratch("profile");
        fs::write(
            d.join("book.json"),
            r#"{"slug":"nes-book","title":"Classic Game Programming on the NES","author":"Tony Cruise"}"#,
        )
        .unwrap();
        assert_eq!(
            read_profile(&d),
            (
                Some("Classic Game Programming on the NES".into()),
                Some("Tony Cruise".into())
            )
        );
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_source_with_no_profile_is_not_an_error() {
        // Sources predate profiles, and one can be assembled by hand. Losing a
        // nicer label is acceptable; failing the whole scan is not.
        let d = scratch("noprofile");
        assert_eq!(read_profile(&d), (None, None));
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_broken_profile_is_not_an_error_either() {
        let d = scratch("badprofile");
        fs::write(d.join("book.json"), "{ this is not json").unwrap();
        assert_eq!(read_profile(&d), (None, None));
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn an_empty_title_counts_as_absent() {
        let d = scratch("emptytitle");
        fs::write(d.join("book.json"), r#"{"title":"   ","author":"Someone"}"#).unwrap();
        assert_eq!(read_profile(&d), (None, Some("Someone".into())));
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_profile_supplies_the_summary_and_keywords() {
        let d = scratch("description");
        fs::write(
            d.join("book.json"),
            r#"{"summary":" Readable code. ","keywords":["naming"," ",7,"guard clauses"]}"#,
        )
        .unwrap();
        assert_eq!(
            read_description(&d),
            (
                Some("Readable code.".into()),
                vec!["naming".to_string(), "guard clauses".to_string()]
            )
        );
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_book_nobody_described_is_not_an_error() {
        let d = scratch("nodescription");
        assert_eq!(read_description(&d), (None, vec![]));
        fs::write(d.join("book.json"), r#"{"title":"T","keywords":"naming"}"#).unwrap();
        assert_eq!(read_description(&d), (None, vec![]));
        fs::remove_dir_all(&d).ok();
    }
}
