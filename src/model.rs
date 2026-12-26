//! Plain data describing the knowledge base. No I/O lives here.

use std::collections::BTreeSet;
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
    /// How many of those files the index does not hold as they are on disk now:
    /// new, or changed since they were last indexed.
    pub pending: usize,
    pub bytes: u64,
    /// Title and author from the book's own `book.json`, when it has one.
    ///
    /// A source converted before profiles existed, or one assembled by hand, has
    /// no profile — so this is absent rather than guessed. The slug is always
    /// available as a fallback label.
    pub title: Option<String>,
    pub author: Option<String>,
    /// What the book covers, from the same `book.json`. Written by hand or by
    /// Claude, never derived: `books add` measures layout, not meaning.
    pub summary: Option<String>,
    pub keywords: Vec<String>,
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
    /// `config.yaml`. A book missing from this set still gets indexed — filed
    /// under `general` — and is then refused by every scoped search. Ask
    /// [`Index::addresses`] rather than reaching in here.
    pub categories: BTreeSet<String>,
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
    /// Whether an indexing pass has run since that line. The daemon rebuilds BM25
    /// on the next search, so until then the figure describes the older index.
    pub bm25_outdated: bool,
    /// Whether the running daemon is in the middle of an automatic pass.
    pub indexing: bool,
    /// How far that pass is. The log says so in steps of about 10%, and not at
    /// all for a pass over fewer than 100 files.
    pub percent: Option<u8>,
    pub daemon: DaemonState,
}

impl Index {
    /// Whether a scoped search can name this book.
    ///
    /// The comparison looks odd — a *slug* against `category_mappings`' *values*
    /// — and is correct only because `ingest::register_category` writes the slug
    /// as both key and value. That identity is the whole reason a book's
    /// directory name is the thing you pass as `category`, and this is the one
    /// place it is asserted, so every caller asks here rather than open-coding
    /// the lookup and quietly depending on it.
    pub fn addresses(&self, slug: &str) -> bool {
        self.categories.contains(slug)
    }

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
            // Expected, and gone after the next search. A restart, which is what a
            // mismatch asks for, would cut off a pass that is still running.
            _ if self.bm25_outdated => Bm25Health::Unknown,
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
    /// No index built, no BM25 line in the log yet, or one from before the last
    /// indexing pass.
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

/// A problem worth surfacing without being asked for it.
///
/// The set of conditions lives here rather than in each renderer because there
/// are two renderers — `books --list` and the screen's attention pane — and they
/// had already drifted apart: a book whose category registered but whose
/// conversion died was reported by one and silently omitted by the other. What a
/// caller still chooses is the wording and the styling, which is why this carries
/// the finding rather than a formatted string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Concern {
    /// No `category_mappings` entry, so no scoped search can name this book.
    NoCategory(String),
    /// A source directory holding no markdown: a conversion that did not finish.
    NoMarkdown(String),
    /// BM25 does not hold one entry per chunk.
    Bm25(Bm25Health),
}

impl Library {
    /// Everything wrong with the knowledge base that the user has not asked about.
    pub fn concerns(&self) -> Vec<Concern> {
        let mut out: Vec<Concern> = self
            .unmapped_sources()
            .iter()
            .map(|s| Concern::NoCategory(s.slug.clone()))
            .collect();
        out.extend(
            self.sources
                .iter()
                .filter(|s| s.files == 0)
                .map(|s| Concern::NoMarkdown(s.slug.clone())),
        );
        let health = self.index.bm25_health();
        if !matches!(health, Bm25Health::Ok | Bm25Health::Unknown) {
            out.push(Concern::Bm25(health));
        }
        out
    }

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
            .filter(|s| !self.index.addresses(&s.slug))
            .collect()
    }
}
