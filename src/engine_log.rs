//! The lines knowledge-rag prints, and what they mean.
//!
//! Every literal here comes from someone else's `print()` — knowledge-rag 4.8.5,
//! `mcp_server/server.py`. None of it is an API and none of it is versioned, so
//! an upgrade that rewords a line does not break the build. It makes `books
//! reindex <slug>` wait the full 900 seconds and then report that the watcher
//! never ran, and makes the BM25 health check go permanently `Unknown`.
//!
//! They live in one file so that "check these against the new version" is one
//! thing to open rather than a grep across `daemon` and `discover`. Matching is
//! deliberately loose — a prefix or a substring, never a whole line — because the
//! parts that vary are counts and timestamps.

/// `[WATCHER] Auto-reindexed: 0 new, 10 updated, 0 deleted`
///
/// Logged when an incremental pass finishes, and only when something actually
/// changed. Matched on the prefix rather than the counts so it stays true for a
/// pass that adds files as well as one that updates them.
pub fn is_watcher_pass(line: &str) -> bool {
    line.contains("[WATCHER] Auto-reindexed:")
}

/// `[WATCHER] 7 file(s) changed, starting incremental reindex...`
pub fn is_watcher_start(line: &str) -> bool {
    line.contains("[WATCHER]") && line.contains("starting incremental reindex")
}

/// `[WATCHER] Reindex failed: ...`
pub fn is_watcher_failure(line: &str) -> bool {
    line.contains("[WATCHER] Reindex failed")
}

/// `[INDEX] Progress: 208/264 (78%) — 0 new, 12 skipped` -> `Some((208, 78, 12))`
///
/// Files looked at, the percentage, and how many of them had not changed.
pub fn index_progress(line: &str) -> Option<(usize, u8, usize)> {
    let (done, rest) = line.split_once("[INDEX] Progress: ")?.1.split_once('/')?;
    let percent = rest.split_once('(')?.1.split_once("%)")?.0;
    let skipped = rest.strip_suffix(" skipped")?.rsplit(' ').next()?;
    Some((done.parse().ok()?, percent.parse().ok()?, skipped.parse().ok()?))
}

/// `[INFO] Indexed 23 documents with 678 chunks`
///
/// The end of a startup build. Split across two substrings because the count
/// between them varies.
pub fn is_initial_index_done(line: &str) -> bool {
    line.contains("Indexed ") && line.contains(" documents with")
}

/// `[INFO] Loaded config from /x/config.yaml`
///
/// The first thing every process prints, and so the marker for "a new process
/// starts here" when reading a log that accumulates across restarts.
pub fn is_process_start(line: &str) -> bool {
    line.contains("Loaded config from")
}

/// `[INFO] BM25 index built with 678 documents` -> `Some(678)`
///
/// The only place the server reports the size of its keyword index, which is the
/// only way to catch it double-populating.
pub fn bm25_size(line: &str) -> Option<usize> {
    line.split_once("BM25 index built with ")?
        .1
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_lines_the_engine_actually_writes() {
        assert!(is_watcher_pass("[WATCHER] Auto-reindexed: 0 new, 10 updated, 0 deleted"));
        assert!(!is_watcher_pass(
            "[WATCHER] 10 file(s) changed, starting incremental reindex..."
        ));
        assert!(is_watcher_start(
            "[WATCHER] 7 file(s) changed, starting incremental reindex..."
        ));
        assert!(is_watcher_failure("[WATCHER] Reindex failed: disk full"));
        assert_eq!(
            index_progress("[INDEX] Progress: 208/264 (78%) — 5 new, 12 skipped"),
            Some((208, 78, 12))
        );
        assert_eq!(index_progress("[INDEX] Scanning 264 documents..."), None);
        assert!(is_initial_index_done("[INFO] Indexed 23 documents with 678 chunks"));
        assert!(is_process_start("[INFO] Loaded config from /x/config.yaml"));
        assert_eq!(bm25_size("[INFO] BM25 index built with 678 documents"), Some(678));
        assert_eq!(bm25_size("[INFO] Indexed 23 documents with 678 chunks"), None);
    }
}
