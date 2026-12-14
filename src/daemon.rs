//! Starting, stopping and signalling corpus daemons.
//!
//! Nothing here blocks. A stop sends SIGTERM and returns; the caller's poll loop
//! decides when to escalate. A 3GB python process can take a moment to die, and
//! a screen frozen while it does is worse than one that says "stopping".

use crate::env::Env;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;
use std::process::{Child, Command, Stdio};

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

/// The only journal mode Chroma's SQLite may be in. See [`pin_journal_mode`].
const JOURNAL_MODE: &str = "delete";

/// What [`pin_journal_mode`] found and did.
#[derive(Debug, PartialEq, Eq)]
pub enum Journal {
    /// Already `delete`. The overwhelmingly common case.
    Pinned,
    /// No database yet. Chroma creates one in `delete` mode, so nothing to do.
    Absent,
    /// Was in the named mode and has been put back to `delete`.
    Repinned(String),
    /// Could not be read or changed, with why. Never silently swallowed — a
    /// database left in WAL breaks reindex in a way that reads as disk failure.
    Failed(String),
}

/// Force Chroma's SQLite into `delete` journal mode before the daemon can touch it.
///
/// Chroma never sets `journal_mode` itself — not in the Python package, not in its
/// `rust/sqlite/src/config.rs` — so it assumes SQLite's default and opens an
/// unconfigured pool against whatever mode the file happens to be in: ten
/// connections plus a background compactor, while pinning its *in-memory* branch to
/// one connection. Under WAL those pooled readers hold snapshots as checkpoints
/// relocate frames, and compaction dies with `SQLITE_IOERR_SHORT_READ` —
/// `Error in compaction: Error purging logs`, then `(code: 522) disk I/O error` on
/// every file after it. Measured 2026-09-07, one identical 45-file reindex:
/// `wal` → 0 indexed / 45 errors; `delete` → 45 indexed / 0 errors.
///
/// knowledge-rag's `_enable_wal_mode` is what set WAL. It is patched in place, but
/// that patch lives in site-packages: `pip install -U knowledge-rag` restores it,
/// and the restored function re-applies WAL on every start, so the bug returns by
/// itself rather than merely losing a safeguard. This guard is the half that lives
/// in version control — whatever the engine does, the database is `delete` before
/// python is allowed to open it.
///
/// In practice this is a two-state check: of SQLite's journal modes only WAL is
/// recorded in the file header, so WAL is the only one that can survive to be found
/// here. Only safe at this moment because the daemon is down — SQLite refuses to
/// leave WAL while another connection holds the database.
pub fn pin_journal_mode(dir: &Path) -> Journal {
    let db = dir.join("data/chroma_db/chroma.sqlite3");
    if !db.is_file() {
        return Journal::Absent;
    }
    let conn = match rusqlite::Connection::open(&db) {
        Ok(c) => c,
        Err(e) => return Journal::Failed(format!("opening {}: {e}", db.display())),
    };
    let current: String = match conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)) {
        Ok(m) => m,
        Err(e) => return Journal::Failed(format!("reading journal_mode: {e}")),
    };
    if current.eq_ignore_ascii_case(JOURNAL_MODE) {
        return Journal::Pinned;
    }
    // `PRAGMA journal_mode=X` returns the resulting mode, so this sets and verifies
    // in one statement. It fails rather than lies if another connection is open.
    let set = format!("PRAGMA journal_mode={JOURNAL_MODE}");
    match conn.query_row(&set, [], |r| r.get::<_, String>(0)) {
        Ok(now) if now.eq_ignore_ascii_case(JOURNAL_MODE) => Journal::Repinned(current),
        Ok(now) => Journal::Failed(format!("asked for {JOURNAL_MODE}, got {now}")),
        Err(e) => Journal::Failed(format!("setting journal_mode: {e}")),
    }
}

/// Launch a corpus daemon and record its pid.
///
/// `KNOWLEDGE_RAG_DIR` is what selects the corpus: config.py resolves every other
/// path from it, so the interpreter is shared while the index never is.
/// Launch the daemon, and report what the journal-mode guard found.
///
/// The `Journal` comes back rather than staying in the log because a database
/// left in WAL breaks the next reindex with `(code: 522) disk I/O error` — a
/// symptom that reads as failing hardware. The log line predicts it; a user who
/// never opens the log finds out days later.
pub fn spawn(dir: &Path, env: &Env) -> Result<(Child, Journal)> {
    if !env.python.is_file() {
        bail!("no interpreter at {}", env.python.display());
    }
    // Without it the engine starts on its own defaults rather than failing.
    crate::discover::ensure_config(dir)?;

    let log = fs::File::options()
        .create(true)
        .append(true)
        .open(dir.join("daemon.log"))
        .with_context(|| format!("opening {}/daemon.log", dir.display()))?;

    // Before python opens the database, not after. Logged into daemon.log so it
    // sits beside the engine's own startup lines rather than needing a caller.
    let journal = pin_journal_mode(dir);
    match &journal {
        Journal::Pinned | Journal::Absent => {}
        Journal::Repinned(was) => {
            let _ = writeln!(
                &log,
                "[BOOKS] chroma.sqlite3 was in {was} journal mode; pinned back to \
                 {JOURNAL_MODE} (WAL breaks Chroma's connection pool)"
            );
        }
        Journal::Failed(why) => {
            let _ = writeln!(
                &log,
                "[BOOKS] could not pin chroma.sqlite3 to {JOURNAL_MODE} journal mode: \
                 {why} -- reindex may fail with (code: 522) disk I/O error"
            );
        }
    }

    let errlog = log.try_clone()?;

    let child = Command::new(&env.python)
        .arg("-m")
        .arg(&env.module)
        .current_dir(dir)
        .env("KNOWLEDGE_RAG_DIR", dir)
        // The BM25 size is reported by a bare `print()` on stdout, and stdout to
        // a file is block-buffered — the line the health check reads would sit
        // in an 8KB buffer for hours. uvicorn logs to stderr, which is why the
        // log looks alive while that one line is missing.
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(errlog))
        // Its own process group, which is what `nohup` was buying the bash
        // script: a Ctrl-C aimed at the terminal never reaches the daemon, and
        // the daemon outlives books exiting.
        .process_group(0)
        .spawn()
        .with_context(|| format!("spawning {}", env.python.display()))?;

    fs::write(dir.join("daemon.pid"), child.id().to_string())
        .with_context(|| format!("writing {}/daemon.pid", dir.display()))?;
    Ok((child, journal))
}

/// The pid of the process actually serving this corpus.
///
/// knowledge-rag auto-enables its single-instance guard for every non-stdio
/// transport (`server.py:4609`) and writes its own pid to this file, removing it
/// on SIGTERM and on normal exit. That makes it far better evidence than any
/// pidfile we write: a launcher that forks the real server records the wrong pid,
/// which is exactly how a restart can appear to succeed while the old process
/// still holds the port.
pub fn serving_pid(dir: &Path) -> Option<u32> {
    let raw = fs::read_to_string(dir.join("data/knowledge-rag.lock")).ok()?;
    raw.lines().next()?.trim().parse().ok()
}

/// Whether something accepts connections on the corpus's port.
///
/// The lock file is written before `run_preflight()` and the embedding model
/// load (`server.py:4611`), so it says "this process has started", not "this
/// daemon is usable". Only the port says the latter.
pub fn listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
}

pub fn term(pid: u32) -> bool {
    signal(pid, SIGTERM)
}

pub fn kill(pid: u32) -> bool {
    signal(pid, SIGKILL)
}

/// Whether anything from this launch is still running — the process itself, or
/// anything left in the process group it leads.
///
/// A child of ours that has exited but not been reaped is still alive to the
/// kernel, so callers must reap first.
pub fn alive(pid: u32) -> bool {
    raw(pid as i32, 0) || raw(-(pid as i32), 0)
}

/// Signal the process, and its process group when it leads one.
///
/// We spawn with `process_group(0)`, so a daemon that forks a worker keeps that
/// worker in the group; signalling only the recorded pid would leave the worker
/// holding the port.
fn signal(pid: u32, sig: i32) -> bool {
    let pid = pid as i32;
    let leads_group = getpgid_of(pid) == Some(pid) || raw(-pid, 0);
    let direct = raw(pid, sig);
    let group = leads_group && raw(-pid, sig);
    direct || group
}

/// `kill(target, sig)`. Signal 0 performs error checking only and delivers
/// nothing. A negative target addresses the process group of that number.
fn raw(target: i32, sig: i32) -> bool {
    // SAFETY: a plain libc call; no pointers cross the boundary.
    unsafe { libc_kill(target, sig) == 0 }
}

fn getpgid_of(pid: i32) -> Option<i32> {
    // SAFETY: as above.
    let g = unsafe { libc_getpgid(pid) };
    (g >= 0).then_some(g)
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
    #[link_name = "getpgid"]
    fn libc_getpgid(pid: i32) -> i32;
}

/// Remove the single-instance lock if it still names a process we know is dead.
///
/// The server removes its own lock on SIGTERM, but a daemon that had to be
/// SIGKILLed never gets the chance, and the stale lock then reads as a running
/// daemon until something starts against it.
pub fn clear_stale_lock(dir: &Path, dead: u32) {
    if serving_pid(dir) == Some(dead) {
        let _ = fs::remove_file(dir.join("data/knowledge-rag.lock"));
    }
}

pub fn clear_pidfile(dir: &Path) {
    let _ = fs::remove_file(dir.join("daemon.pid"));
}

/// Current length of the daemon log, captured before a spawn.
///
/// The log accumulates across restarts, so "does it contain 'Indexed'" is true
/// forever after the first build. Only bytes past this offset describe the
/// process just started.
pub fn log_len(dir: &Path) -> u64 {
    fs::metadata(dir.join("daemon.log")).map(|m| m.len()).unwrap_or(0)
}

/// The log from `offset` onward.
///
/// Seeks rather than reading the whole file. `daemon.log` is appended to on every
/// start and never truncated — 351 KB here already — while a caller polling for a
/// completion line wants only the few KB written since it began. `books reindex
/// <slug>` polls this up to 600 times, so the difference is the whole log copied
/// 600 times against the tail copied 600 times.
///
/// Seeking past the end is not an error: the read simply returns nothing, which
/// is the right answer for an offset taken before anything was written.
fn log_since(dir: &Path, offset: u64) -> String {
    let Ok(mut f) = fs::File::open(dir.join("daemon.log")) else {
        return String::new();
    };
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(offset)).is_err() || f.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Whether the initial indexing pass has finished since `offset`.
pub fn indexed_since(dir: &Path, offset: u64) -> bool {
    log_since(dir, offset)
        .lines()
        .any(crate::engine_log::is_initial_index_done)
}

/// The watcher's completion line, if it has finished a pass since `offset`.
///
/// The daemon reports an incremental pass as
/// `[WATCHER] Auto-reindexed: 0 new, 10 updated, 0 deleted`, and only when
/// something actually changed. Matching on the prefix rather than the counts keeps
/// this true for a pass that adds files as well as one that updates them.
pub fn watcher_pass_since(dir: &Path, offset: u64) -> Option<String> {
    log_since(dir, offset)
        .lines()
        .find(|l| crate::engine_log::is_watcher_pass(l))
        .map(|l| l.trim().to_string())
}

/// The last `lines` lines of the daemon log.
///
/// Reads a window off the end rather than the whole file. The log is appended to
/// on every start and never truncated, so an old corpus's log is unbounded while
/// the pane showing it is twenty rows.
pub fn log_tail(dir: &Path, lines: usize) -> Vec<String> {
    const WINDOW: u64 = 64 * 1024;

    let Ok(mut f) = fs::File::open(dir.join("daemon.log")) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let from = len.saturating_sub(WINDOW);
    if f.seek(SeekFrom::Start(from)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }

    let text = String::from_utf8_lossy(&buf);
    let mut it = text.lines();
    // A seek into the middle of the file lands inside a line far more often than
    // not, so the first one back is a fragment unless we started at the top.
    if from > 0 {
        it.next();
    }
    let all: Vec<&str> = it.collect();
    all[all.len().saturating_sub(lines)..]
        .iter()
        .map(|l| l.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole point of the offset: a corpus that was built once already has
    /// "Indexed" in its log, and a restart must not mistake that for its own.
    #[test]
    fn only_reads_the_log_past_the_offset() {
        let dir = std::env::temp_dir().join(format!("kbtest-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let old = "[INFO] Indexed 23 documents with 678 chunks\n";
        fs::write(dir.join("daemon.log"), old).unwrap();

        assert!(indexed_since(&dir, 0));
        assert!(!indexed_since(&dir, old.len() as u64));

        fs::write(
            dir.join("daemon.log"),
            format!("{old}[INFO] Indexed 24 documents with 700 chunks\n"),
        )
        .unwrap();
        assert!(indexed_since(&dir, old.len() as u64));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_offset_past_the_end_is_not_a_panic() {
        let dir = std::env::temp_dir().join(format!("kbtest2-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("daemon.log"), "short\n").unwrap();
        assert!(!indexed_since(&dir, 9_000));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn log_tail_returns_the_last_lines_in_order() {
        let dir = std::env::temp_dir().join(format!("kbtest3-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        assert!(log_tail(&dir, 5).is_empty(), "no log yet is not an error");

        let body: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        fs::write(dir.join("daemon.log"), &body).unwrap();
        assert_eq!(log_tail(&dir, 3), ["line 8", "line 9", "line 10"]);
        // Asking for more than exists yields everything, not a panic.
        assert_eq!(log_tail(&dir, 99).len(), 10);

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Our own pid is always alive; pid 0 is not a process we can signal.
    #[test]
    fn alive_reports_the_current_process() {
        assert!(alive(std::process::id()));
    }

    /// The log accumulates forever, so a pass from an hour ago must not be read as
    /// the one `books reindex <slug>` is waiting for. Same reasoning as
    /// `indexed_since`, and the same failure if it is got wrong: an instant,
    /// wrong "done".
    #[test]
    fn a_watcher_pass_is_only_seen_past_the_offset() {
        let dir = std::env::temp_dir().join(format!("kbwatch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("daemon.log");

        fs::write(&log, "[WATCHER] Auto-reindexed: 4 new, 0 updated, 0 deleted\n").unwrap();
        let offset = log_len(&dir);
        assert_eq!(watcher_pass_since(&dir, offset), None, "stale pass must not count");

        let mut f = fs::File::options().append(true).open(&log).unwrap();
        writeln!(f, "[WATCHER] 10 file(s) changed, starting incremental reindex...").unwrap();
        assert_eq!(watcher_pass_since(&dir, offset), None, "started is not finished");

        writeln!(f, "[WATCHER] Auto-reindexed: 0 new, 10 updated, 0 deleted").unwrap();
        assert_eq!(
            watcher_pass_since(&dir, offset).as_deref(),
            Some("[WATCHER] Auto-reindexed: 0 new, 10 updated, 0 deleted")
        );
    }

    /// A corpus root with a Chroma database in `mode`, at the path `spawn` expects.
    fn corpus_in(mode: &str, name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("kbjournal-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let db_dir = dir.join("data/chroma_db");
        fs::create_dir_all(&db_dir).unwrap();
        let conn = rusqlite::Connection::open(db_dir.join("chroma.sqlite3")).unwrap();
        conn.query_row(&format!("PRAGMA journal_mode={mode}"), [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap();
        conn.execute_batch("CREATE TABLE t (x INTEGER);").unwrap();
        dir
    }

    fn mode_of(dir: &Path) -> String {
        let conn =
            rusqlite::Connection::open(dir.join("data/chroma_db/chroma.sqlite3")).unwrap();
        conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap()
    }

    /// The case that matters: an upgrade restores knowledge-rag's `_enable_wal_mode`,
    /// it flips the database to WAL, and the next start must undo that before python
    /// opens it. Without this the reindex fails as `(code: 522) disk I/O error`.
    #[test]
    fn repins_a_wal_database_to_delete() {
        let dir = corpus_in("WAL", "wal");
        assert_eq!(pin_journal_mode(&dir), Journal::Repinned("wal".into()));
        assert_eq!(mode_of(&dir), "delete");
    }

    /// Idempotent, so it can run on every single start without churning the file.
    #[test]
    fn leaves_a_delete_database_alone() {
        let dir = corpus_in("DELETE", "delete");
        assert_eq!(pin_journal_mode(&dir), Journal::Pinned);
        assert_eq!(pin_journal_mode(&dir), Journal::Pinned);
        assert_eq!(mode_of(&dir), "delete");
    }

    /// A corpus that has never been indexed is a normal state, not a failure —
    /// and Chroma creates the database in `delete` mode anyway.
    #[test]
    fn says_absent_when_there_is_no_database_yet() {
        let dir = std::env::temp_dir().join(format!("kbjournal-none-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(pin_journal_mode(&dir), Journal::Absent);
    }

    /// Why the guard only ever has WAL to catch: of SQLite's journal modes only
    /// WAL is recorded in the file header. DELETE, TRUNCATE and PERSIST are
    /// per-connection, so a database another process set to TRUNCATE reads back as
    /// `delete` here and needs no correction. Asserted rather than assumed, because
    /// it is the reason this function can be a two-state check.
    #[test]
    fn only_wal_persists_across_connections() {
        let dir = corpus_in("TRUNCATE", "truncate");
        assert_eq!(mode_of(&dir), "delete");
        assert_eq!(pin_journal_mode(&dir), Journal::Pinned);
    }
}
