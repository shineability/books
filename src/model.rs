//! Plain data describing the knowledge base. No I/O lives here.

use std::path::PathBuf;

/// A converted book under `~/books/sources/<slug>/`.
///
/// These files *are* what the daemon indexes: `documents_dir` points straight at
/// `sources/`, so converting a book is the whole of adding it. There is no
/// mirrored copy to keep in step and no membership list to fall out of.
#[derive(Debug, Clone)]
pub struct Source {
    pub slug: String,
    pub path: PathBuf,
    pub files: usize,
    pub bytes: u64,
    /// Title and author from the book's own `book.json`, when it has one.
    ///
    /// A source converted before profiles existed, or one assembled by hand, has
    /// no profile — so this is absent rather than guessed. The slug is always
    /// available as a fallback label.
    pub title: Option<String>,
    pub author: Option<String>,
}

/// The search engine: one config, one index, one daemon, rooted at `~/books`.
///
/// There is deliberately no plural. knowledge-rag is single-instance — one
/// `BASE_DIR` holding one `config.yaml`, one documents tree and one `data/`
/// (`config.py:75`) — so a second engine is a second root entirely, selected by
/// `KNOWLEDGE_RAG_DIR`, and not something this tool arranges. The `corpora/`
/// hierarchy that used to model several cost more in explanation than it ever
/// returned in use.
#[derive(Debug, Clone)]
pub struct Index {
    pub root: PathBuf,
    pub port: u16,
    /// Categories the daemon will accept, from `category_mappings` in
    /// `config.yaml`. A book missing from this list still gets indexed — filed
    /// under `general` — and is then refused by every scoped search.
    pub categories: Vec<String>,
    /// Chunks in `chroma.sqlite3`. `None` when the index has never been built.
    pub chunks: Option<usize>,
    /// Bytes under `data/` — the Chroma database plus metadata and lockfiles.
    pub index_bytes: u64,
    /// Size of the BM25 corpus, from the most recent `BM25 index built with N
    /// documents` line in the daemon log. `None` when the log has no such line.
    pub bm25: Option<usize>,
    /// Whether that line was written by the process currently running. BM25 is
    /// built lazily on the first query, so a freshly restarted daemon carries a
    /// figure describing its predecessor.
    pub bm25_current: bool,
    pub daemon: DaemonState,
}

impl Index {
    /// Whether BM25 holds one entry per chunk.
    ///
    /// knowledge-rag 4.8.5 double-populates BM25 when one process both builds and
    /// serves an index, which doubles every keyword rank while leaving semantic
    /// search untouched — so this is invisible unless it is checked explicitly.
    pub fn bm25_health(&self) -> Bm25Health {
        if !self.bm25_current {
            // Judging the running daemon by its predecessor's log line produces
            // both false alarms and false reassurance. Neither is worth having.
            return Bm25Health::Unknown;
        }
        match (self.chunks, self.bm25) {
            (Some(c), Some(b)) if c == b => Bm25Health::Ok,
            (Some(c), Some(b)) if c > 0 && b % c == 0 => Bm25Health::Duplicated(b / c),
            (Some(_), Some(_)) => Bm25Health::Mismatched,
            _ => Bm25Health::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bm25Health {
    /// One BM25 entry per chunk.
    Ok,
    /// An exact multiple of the chunk count — the double-populate bug. Carries the factor.
    Duplicated(usize),
    /// Populated, but not a clean multiple. Stale or partially rebuilt.
    Mismatched,
    /// No index built, or the log carries no BM25 line yet.
    Unknown,
}

impl DaemonState {
    pub fn is_running(&self) -> bool {
        matches!(self, DaemonState::Running { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonState {
    /// A pidfile exists and the process is alive.
    Running { pid: u32 },
    /// A pidfile exists but names no live process.
    Stale { pid: u32 },
    Stopped,
}

/// The whole knowledge base as discovered on disk.
#[derive(Debug, Clone)]
pub struct Library {
    pub root: PathBuf,
    pub sources: Vec<Source>,
    pub index: Index,
}

impl Library {
    /// Books that are indexed but cannot be searched by name.
    ///
    /// This is what remains of the old "orphan source" check. Membership is no
    /// longer a thing a book can lack — every directory under `sources/` is
    /// indexed by definition — but *addressability* still is: without an entry in
    /// `category_mappings` a book's chunks are filed under `general` and every
    /// scoped search rejects its slug. That is the failure `books add` now
    /// prevents, and this is how the screen reports it if it ever happens again.
    pub fn unmapped_sources(&self) -> Vec<&Source> {
        self.sources
            .iter()
            .filter(|s| !self.index.categories.contains(&s.slug))
            .collect()
    }
}
