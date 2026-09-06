//! Plain data describing the knowledge base. No I/O lives here.

use std::path::PathBuf;

/// A converted body of markdown under `~/books/sources/<slug>/`.
///
/// Sources are canonical: a corpus holds a *copy*, never a symlink, because the
/// macOS file watcher does not descend into symlinked subtrees.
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

/// One corpus: a curated group of sources sharing an index and a daemon.
#[derive(Debug, Clone)]
pub struct Corpus {
    pub name: String,
    pub dir: PathBuf,
    pub port: u16,
    /// Source slugs listed in `sources.txt`, in file order.
    pub sources: Vec<String>,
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

impl Corpus {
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
    pub corpora: Vec<Corpus>,
}

impl Library {
    /// Sources present on disk but listed in no corpus — converted but unused.
    pub fn orphan_sources(&self) -> Vec<&Source> {
        self.sources
            .iter()
            .filter(|s| !self.corpora.iter().any(|c| c.sources.contains(&s.slug)))
            .collect()
    }

    /// Corpora naming a source that does not exist under `sources/`.
    pub fn dangling_refs(&self) -> Vec<(&Corpus, &str)> {
        self.corpora
            .iter()
            .flat_map(|c| {
                c.sources
                    .iter()
                    .filter(|slug| !self.sources.iter().any(|s| &&s.slug == slug))
                    .map(move |slug| (c, slug.as_str()))
            })
            .collect()
    }
}
