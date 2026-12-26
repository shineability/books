//! Long-running work, run off the draw loop.
//!
//! A reindex takes minutes and the server runs it in a background thread of its
//! own, reporting through `get_reindex_status`. So this is a thread that polls
//! and posts updates down a channel; the screen drains that channel on its tick
//! and never blocks on any of it.

use crate::mcp::Client;
use crate::model::Library;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::thread;
use std::time::{Duration, Instant};

/// How often the daemon is asked how far along it is. Fast enough to feel live,
/// slow enough that polling costs nothing next to the work being polled.
const POLL: Duration = Duration::from_millis(1500);

/// Passages asked for per query. The server treats this as a floor rather than a
/// cap — it expands context and has answered 5 for a requested 2 — so it sets
/// roughly how much comes back, not exactly.
const SEARCH_LIMIT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Detect changed files and rebuild BM25.
    Smart,
    /// Delete and re-embed everything. The only thing that rewrites metadata
    /// baked in at ingest time, such as a source path that has since moved.
    Full,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Smart => "reindex",
            Kind::Full => "full rebuild",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub phase: String,
    pub percent: Option<u8>,
    pub files: Option<(usize, usize)>,
    pub chunks: Option<(usize, usize)>,
    pub eta_seconds: Option<u64>,
    pub errors: usize,
}

enum Update {
    Tick(Progress),
    Done(String),
    Failed(String),
}

pub struct Job {
    pub kind: Kind,
    pub started: Instant,
    pub progress: Progress,
    /// `None` while running; `Ok`/`Err` once the daemon says it is finished.
    pub outcome: Option<Result<String, String>>,
    rx: Receiver<Update>,
}

impl Job {
    pub fn reindex(port: u16, kind: Kind) -> Self {
        let (tx, rx) = channel();
        let ticks = tx.clone();
        thread::spawn(move || {
            let update = match reindex_blocking(port, kind, &|p| {
                let _ = ticks.send(Update::Tick(p.clone()));
            }) {
                Ok(summary) => Update::Done(summary),
                Err(e) => Update::Failed(format!("{e:#}")),
            };
            let _ = tx.send(update);
        });
        Self {
            kind,
            started: Instant::now(),
            progress: Progress {
                phase: "connecting".into(),
                ..Default::default()
            },
            outcome: None,
            rx,
        }
    }

    /// Drain whatever the worker has posted. Never blocks.
    pub fn poll(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(Update::Tick(p)) => self.progress = p,
                Ok(Update::Done(s)) => self.outcome = Some(Ok(s)),
                Ok(Update::Failed(e)) => self.outcome = Some(Err(e)),
                Err(TryRecvError::Empty) => return,
                // The worker is gone. If it never reported, say so rather than
                // leaving a job that appears to run forever.
                Err(TryRecvError::Disconnected) => {
                    if self.outcome.is_none() {
                        self.outcome = Some(Err("the worker stopped without reporting".into()));
                    }
                    return;
                }
            }
        }
    }

    pub fn finished(&self) -> bool {
        self.outcome.is_some()
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Ask the daemon to reindex and block until it finishes, reporting each
/// poll to `on_progress`.
///
/// The sink is a callback rather than a channel so the one poll loop serves both
/// front ends: the screen passes a closure that posts to its channel, the CLI one
/// that prints a line. A second copy of this loop would be a second thing to keep
/// correct against a server whose status shape is not documented anywhere.
pub fn reindex_blocking(port: u16, kind: Kind, on_progress: &dyn Fn(&Progress)) -> Result<String> {
    let client = Client::connect(port)?;
    on_progress(&Progress {
        phase: "asking the daemon to start".into(),
        ..Default::default()
    });

    let args = match kind {
        Kind::Smart => json!({ "force": true }),
        Kind::Full => json!({ "full_rebuild": true }),
    };
    let started = client.call("reindex_documents", args)?;
    if started.get("status").and_then(Value::as_str) == Some("error") {
        bail!(
            "{}",
            started
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the daemon refused to start a reindex")
        );
    }

    loop {
        thread::sleep(POLL);
        let status = client.call("get_reindex_status", json!({}))?;
        let r = status.get("reindex").unwrap_or(&Value::Null);

        if r.get("active").and_then(Value::as_bool) != Some(true) {
            if let Some(err) = r.get("last_error").and_then(Value::as_str) {
                bail!("{err}");
            }
            return Ok(summarise(r.get("last_result")));
        }
        on_progress(&parse_progress(r));
    }
}

/// Whether the daemon is indexing right now.
///
/// A stopped or unreachable daemon is not indexing, so this answers false rather
/// than erroring: the caller wants to know if it is safe to start work, and no
/// daemon means nothing is running. Two concurrent index jobs is ~3GB each and
/// has been killed for memory pressure here before.
pub fn running(port: u16) -> bool {
    let Ok(client) = Client::connect(port) else {
        return false;
    };
    client
        .call("get_reindex_status", json!({}))
        .ok()
        .and_then(|s| {
            s.get("reindex")
                .and_then(|r| r.get("active"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false)
}

/// Whether the daemon has finished an indexing pass and is idle.
///
/// knowledge-rag 4.9 and later build an empty index on a background thread, so
/// the daemon answers while it indexes, and the end of that build shows up only
/// here: `active` turns false and `last_result` appears. The log line that
/// [`crate::engine_log::is_initial_index_done`] matches is gone from those
/// versions. An unreachable daemon has not finished anything.
pub fn indexed_and_idle(port: u16) -> bool {
    let Ok(client) = Client::connect(port) else {
        return false;
    };
    client
        .call("get_reindex_status", json!({}))
        .is_ok_and(|s| pass_finished(&s))
}

/// `active: false` alone is not enough: right after a start, before the
/// background build has begun, the daemon is idle without having indexed anything.
fn pass_finished(status: &Value) -> bool {
    let r = status.get("reindex").unwrap_or(&Value::Null);
    r.get("active").and_then(Value::as_bool) == Some(false)
        && r.get("last_result").is_some_and(|v| !v.is_null())
}

fn parse_progress(r: &Value) -> Progress {
    let n = |k: &str| r.get(k).and_then(Value::as_u64).map(|v| v as usize);
    Progress {
        phase: r
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("indexing")
            .to_string(),
        percent: r.get("percent").and_then(Value::as_u64).map(|v| v as u8),
        files: Some((n("processed").unwrap_or(0), n("total_files").unwrap_or(0))),
        chunks: Some((
            n("chunks_processed").unwrap_or(0),
            n("chunks_total").unwrap_or(0),
        )),
        // The server reports 0 before it has enough throughput to estimate.
        eta_seconds: r
            .get("eta_seconds")
            .and_then(Value::as_u64)
            .filter(|&s| s > 0),
        errors: n("errors").unwrap_or(0),
    }
}

/// A one-line account of what the run did, from whichever counters it reported.
fn summarise(result: Option<&Value>) -> String {
    let Some(r) = result else {
        return "finished".into();
    };
    let n = |k: &str| r.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut parts = vec![format!("{} indexed", n("indexed"))];
    // 4.9 and later count a re-embedded file that was already in the index as
    // `updated`, not `indexed`, so a forced reindex of 48 files reads `0 indexed`
    // without this.
    if n("updated") > 0 {
        parts.push(format!("{} updated", n("updated")));
    }
    if n("skipped") > 0 {
        parts.push(format!("{} unchanged", n("skipped")));
    }
    if n("errors") > 0 {
        parts.push(format!("{} errors", n("errors")));
    }
    // 4.8.5 reports `total_chunks`, later versions `chunks_added`.
    let chunks = n("total_chunks").max(n("chunks_added"));
    if chunks > 0 {
        parts.push(format!("{chunks} chunks"));
    }
    parts.join(", ")
}

/// Block until the daemon's watcher has indexed every file of a newly converted
/// book and the pass is over.
///
/// `books add` does not index anything itself, and the tools that look like they
/// are for that are both wrong for it. `reindex_documents {"force": true}`
/// re-embeds the whole library whatever it is given, and on knowledge-rag before
/// 4.9 it failed every attempt.
/// `add_document` **appends** rather than replaces, so
/// calling it on a file the watcher has already picked up stores every chunk of
/// that file twice — 268 rows for 134 distinct texts, invisible in any count and
/// skewing every ranking the duplicated text matches.
///
/// The watcher gets the category right only if the mapping exists *before* the
/// files are written, which is why `add_cmd` registers first and converts second.
///
/// Waits for the end of the pass, not for the book's chunks. The daemon records
/// which files it indexed only when a pass ends, so restarting it when the chunks
/// are there but the pass is not over makes it index the book again.
///
/// The files are marked as changed first, and again while the daemon does nothing
/// with them. It answers on its port before its watcher is running, so files
/// written in between go unseen. Returns false when `timeout` passes first.
pub fn await_book(root: &Path, slug: &str, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    let cursor = WatcherCursor::here(root);
    touch_book(root, slug)?;
    let mut touched = Instant::now();
    loop {
        let library = crate::discover::scan(root)?;
        if book_finished(&library, slug, &cursor) {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        if !library.index.indexing && touched.elapsed() >= UNSEEN_AFTER {
            touch_book(root, slug)?;
            touched = Instant::now();
        }
        thread::sleep(POLL);
    }
}

/// How long the watcher gets to start on a changed file. It waits 10 seconds for
/// further changes first.
const UNSEEN_AFTER: Duration = Duration::from_secs(30);

/// Whether every file of a book is recorded as indexed and a pass has ended since
/// `cursor`. The record is saved shortly before the pass is over, so it is not
/// enough by itself.
fn book_finished(library: &Library, slug: &str, cursor: &WatcherCursor) -> bool {
    let recorded = library
        .sources
        .iter()
        .any(|s| s.slug == slug && s.files > 0 && s.pending == 0);
    recorded && cursor.passed().is_some()
}

/// Mark one book's markdown as changed, so the daemon's watcher reindexes exactly
/// that book. Returns how many files were marked.
///
/// The watcher decides what to skip with `_unchanged_since_last_index`, which
/// compares **mtime and size** — so bumping mtime is the whole trick, and every
/// other book's files still match and are skipped. Unlike the forced reindex the
/// incremental path also calls `_evict_stale_doc`, so the old chunks go before the
/// new ones land: measured on grumpy-phpunit, 131 chunks before and 131 after,
/// 131 of them distinct.
///
/// mtime is bumped by rewriting one byte with the value it already has, rather
/// than pulling in a crate for `utimensat`. The write is a single byte and
/// idempotent, so an interrupted one leaves the file byte-identical.
pub fn touch_book(root: &Path, slug: &str) -> Result<usize> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let dir = root.join("sources").join(slug);
    if !dir.is_dir() {
        bail!("no book at {}", dir.display());
    }
    let mut marked = 0;
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if !crate::discover::is_markdown(&path) {
            continue;
        }
        let mut f = std::fs::File::options().read(true).write(true).open(&path)?;
        let mut first = [0u8; 1];
        // An empty file has no byte to rewrite, and nothing to index either.
        if f.read(&mut first)? == 1 {
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&first)?;
            f.flush()?;
            marked += 1;
        }
    }
    if marked == 0 {
        bail!("no markdown under {}", dir.display());
    }
    Ok(marked)
}

/// A position in the daemon log, taken before an action so that a pass reported
/// afterwards can be told from one already logged.
///
/// The ordering — read the log length, *then* change something — used to be a
/// comment at the call site with a bare `u64` threaded through two modules. It is
/// a type now because getting it backwards is silent: the watcher's previous pass
/// is still in the log, so the wait returns instantly with someone else's line and
/// the command reports success without having reindexed anything.
pub struct WatcherCursor {
    dir: PathBuf,
    offset: u64,
}

impl WatcherCursor {
    /// Mark the end of the log as it stands now.
    pub fn here(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            offset: crate::daemon::log_len(dir),
        }
    }

    /// The report of the first pass that ended after this cursor, if there is one.
    fn passed(&self) -> Option<String> {
        crate::daemon::watcher_pass_since(&self.dir, self.offset)
    }

    /// Block until the watcher reports a completed pass after this cursor, or
    /// until `timeout`.
    ///
    /// Waits on the *log* rather than on a chunk count, because a reindexed book
    /// ends with the same number of files it started with.
    pub fn await_pass(&self, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(line) = self.passed() {
                return Some(line);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(POLL);
        }
    }
}

// --------------------------------------------------------------------- search

/// One passage the daemon matched.
///
/// The heading is not derived here — knowledge-rag prefixes every chunk with the
/// section it came from (`## 7.1 NES sprites (p. 133)`), which is the citation
/// and the page in one string. Splitting the first line off is all the parsing a
/// hit needs.
#[derive(Debug, Clone)]
pub struct Hit {
    pub heading: String,
    pub snippet: String,
    pub filename: String,
    pub score: f64,
}

/// A search in flight, run off the draw loop.
///
/// The same thread-and-channel shape as `Job`, and for the same reason: the MCP
/// client's read timeout is 120 seconds, so a daemon that has wedged would
/// otherwise freeze the screen rather than the query.
pub struct Search {
    pub query: String,
    pub started: Instant,
    /// `None` while running.
    pub outcome: Option<Result<Vec<Hit>, String>>,
    rx: Receiver<Result<Vec<Hit>, String>>,
}

impl Search {
    pub fn run(port: u16, query: String, category: Option<String>) -> Self {
        let (tx, rx) = channel();
        let q = query.clone();
        let cat = category;
        thread::spawn(move || {
            let _ = tx.send(search_blocking(port, &q, cat.as_deref()).map_err(|e| format!("{e:#}")));
        });
        Self {
            query,
            started: Instant::now(),
            outcome: None,
            rx,
        }
    }

    /// Drain the worker. Never blocks.
    pub fn poll(&mut self) {
        match self.rx.try_recv() {
            Ok(r) => self.outcome = Some(r),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                if self.outcome.is_none() {
                    self.outcome = Some(Err("the worker stopped without reporting".into()));
                }
            }
        }
    }

    pub fn finished(&self) -> bool {
        self.outcome.is_some()
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

fn search_blocking(port: u16, query: &str, category: Option<&str>) -> Result<Vec<Hit>> {
    let client = Client::connect(port)?;
    let mut args = json!({ "query": query, "limit": SEARCH_LIMIT });
    // Omitted rather than sent as null: the server rejects an unknown category
    // outright, and `None` here means "every book", not "a book called none".
    if let Some(c) = category {
        args["category"] = json!(c);
    }
    let answer = client.call("search_knowledge", args)?;

    if answer.get("status").and_then(Value::as_str) == Some("error") {
        bail!(
            "{}",
            answer
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the daemon refused the query")
        );
    }
    Ok(answer
        .get("results")
        .and_then(Value::as_array)
        .map(|rs| rs.iter().map(hit).collect())
        .unwrap_or_default())
}

fn hit(r: &Value) -> Hit {
    let content = r.get("content").and_then(Value::as_str).unwrap_or_default();
    let (first, rest) = content.split_once('\n').unwrap_or((content, ""));
    Hit {
        heading: first.trim_start_matches('#').trim().to_string(),
        // The chunk's own newlines are wrapping from the page it was lifted off,
        // not structure; collapsing them lets the pane wrap to its own width.
        snippet: rest.split_whitespace().collect::<Vec<_>>().join(" "),
        filename: r
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string(),
        score: r.get("score").and_then(Value::as_f64).unwrap_or(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The three states knowledge-rag 5.2 reported across a 48-file first build.

    #[test]
    fn a_build_in_progress_is_not_finished() {
        let s = json!({"reindex": {"active": true, "operation": "incremental",
                                   "percent": 50, "last_result": null}});
        assert!(!pass_finished(&s));
    }

    #[test]
    fn an_idle_daemon_that_has_indexed_nothing_is_not_finished() {
        let s = json!({"reindex": {"active": false, "operation": null}});
        assert!(!pass_finished(&s));
    }

    #[test]
    fn an_idle_daemon_with_a_result_has_finished() {
        let s = json!({"reindex": {"active": false, "last_result":
                       {"total_files": 48, "indexed": 48, "errors": 0}}});
        assert!(pass_finished(&s));
    }

    /// A `sources/<slug>/` holding two markdown files and one non-markdown file.
    fn book_at(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("kbtouch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("sources").join("a-book");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("01-one.md"), "## One (p. 3)\n\nbody\n").unwrap();
        std::fs::write(dir.join("02-two.md"), "## Two (p. 9)\n\nbody\n").unwrap();
        std::fs::write(dir.join("book.json"), "{}").unwrap();
        root
    }

    /// `books add` restarts the daemon after this, and a restart before the end of
    /// the pass loses the record of what was indexed.
    #[test]
    fn a_book_is_finished_when_it_is_recorded_and_the_pass_is_over() {
        use std::io::Write;
        const END: &str = "[WATCHER] Auto-reindexed: 2 new, 0 updated, 0 deleted\n";
        let root = book_at("finished");
        let mut log = std::fs::File::create(root.join("daemon.log")).unwrap();
        log.write_all(END.as_bytes()).unwrap(); // an earlier pass
        let cursor = WatcherCursor::here(&root);
        let finished = || {
            let library = crate::discover::scan(&root).unwrap();
            book_finished(&library, "a-book", &cursor)
        };

        // Another book's pass ended; this one is not recorded yet.
        log.write_all(END.as_bytes()).unwrap();
        assert!(!finished());

        let mut records = serde_json::Map::new();
        for name in ["01-one.md", "02-two.md"] {
            let path = root.join("sources/a-book").join(name);
            let meta = std::fs::metadata(&path).unwrap();
            let modified = chrono::DateTime::<chrono::Local>::from(meta.modified().unwrap());
            records.insert(
                name.into(),
                json!({
                    "source": path,
                    "file_mtime": modified.format("%Y-%m-%dT%H:%M:%S%.6f").to_string(),
                    "file_size": meta.len(),
                }),
            );
        }
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(
            root.join("data/index_metadata.json"),
            Value::Object(records).to_string(),
        )
        .unwrap();
        assert!(finished());

        // Recorded, but its own pass has not reported its end.
        let library = crate::discover::scan(&root).unwrap();
        assert!(!book_finished(&library, "a-book", &WatcherCursor::here(&root)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The whole point: the file must look changed to `_unchanged_since_last_index`,
    /// which compares mtime *and* size — so the size and the bytes must not move.
    #[test]
    fn marks_markdown_without_altering_it() {
        let root = book_at("marks");
        let f = root.join("sources/a-book/01-one.md");
        let before = std::fs::read(&f).unwrap();
        let before_mtime = std::fs::metadata(&f).unwrap().modified().unwrap();

        // Coarse filesystem timestamps would make an immediate re-touch look equal.
        thread::sleep(Duration::from_millis(1100));
        assert_eq!(touch_book(&root, "a-book").unwrap(), 2);

        let after = std::fs::read(&f).unwrap();
        assert_eq!(before, after, "content must be byte-identical");
        assert_eq!(before.len(), after.len(), "size must not move");
        assert!(
            std::fs::metadata(&f).unwrap().modified().unwrap() > before_mtime,
            "mtime must advance or the watcher skips the file"
        );
    }

    /// `book.json` is not indexed, so marking it would be a lie in the file count.
    #[test]
    fn counts_only_markdown() {
        let root = book_at("count");
        assert_eq!(touch_book(&root, "a-book").unwrap(), 2);
    }

    /// A typo must name the alternatives rather than silently doing nothing.
    #[test]
    fn refuses_a_book_that_is_not_there() {
        let root = book_at("missing");
        assert!(touch_book(&root, "no-such-book").is_err());
    }



    #[test]
    fn reads_the_granular_counters() {
        let r = json!({
            "active": true, "operation": "smart_reindex", "percent": 52,
            "processed": 12, "total_files": 23,
            "chunks_processed": 356, "chunks_total": 678,
            "eta_seconds": 80, "errors": 0
        });
        let p = parse_progress(&r);
        assert_eq!(p.percent, Some(52));
        assert_eq!(p.files, Some((12, 23)));
        assert_eq!(p.chunks, Some((356, 678)));
        assert_eq!(p.eta_seconds, Some(80));
    }

    /// The server reports eta 0 until it has throughput to estimate from, and
    /// "0s remaining" on a job that has barely started is a lie.
    #[test]
    fn a_zero_eta_is_no_eta() {
        let p = parse_progress(&json!({ "active": true, "eta_seconds": 0 }));
        assert_eq!(p.eta_seconds, None);
    }

    #[test]
    fn summarises_only_the_counters_that_matter() {
        let r = json!({ "indexed": 23, "skipped": 0, "errors": 0, "total_chunks": 678 });
        assert_eq!(summarise(Some(&r)), "23 indexed, 678 chunks");
        let r = json!({ "indexed": 1, "skipped": 22, "errors": 2 });
        assert_eq!(summarise(Some(&r)), "1 indexed, 22 unchanged, 2 errors");
    }

    /// What knowledge-rag 5.2 returned for a forced reindex of 48 files.
    #[test]
    fn summarises_a_reindex_that_updated_every_file() {
        let r = json!({ "total_files": 48, "indexed": 0, "updated": 48, "skipped": 0,
                        "errors": 0, "chunks_added": 1238, "chunks_removed": 1238 });
        assert_eq!(summarise(Some(&r)), "0 indexed, 48 updated, 1238 chunks");
    }
}
