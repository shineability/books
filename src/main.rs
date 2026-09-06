//! books — a management tool for the ~/books knowledge base.
//!
//! Deliberately knows nothing about Claude Code or MCP wiring: it never reads or
//! writes ~/.claude.json. What it manages is the knowledge base itself.

mod daemon;
mod discover;
mod env;
mod ingest;
mod job;
mod mcp;
mod model;
mod sync;
mod ui;

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;
use discover::{health_label, human_bytes};
use model::{Bm25Health, DaemonState};

fn main() -> Result<()> {
    let Some(arg) = std::env::args().nth(1) else {
        return ui::run();
    };
    match arg.as_str() {
        "--list" | "-l" => list(),
        "sync" => sync_cmd(std::env::args().nth(2)),
        "add" => add_cmd(),
        "reindex" => reindex_cmd(),
        "rebuild" => rebuild_cmd(),
        "catalog" => catalog_cmd(),
        "serve" => daemon_cmd('s', "serve", FIRST_BUILD_WAIT),
        "stop" => daemon_cmd('x', "stop", Duration::from_secs(60)),
        "restart" => daemon_cmd('R', "restart", Duration::from_secs(600)),
        "--call" => {
            // Diagnostic: talk to a corpus daemon directly. The MCP client is
            // otherwise only exercised from a background thread, where a
            // protocol mistake is far harder to see.
            let mut args = std::env::args().skip(2);
            let corpus = args.next().unwrap_or_default();
            let tool = args.next().unwrap_or_else(|| "get_index_stats".into());
            let params: serde_json::Value = args
                .next()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let kbs = discover::scan(&discover::books_root())?;
            let c = kbs
                .corpora
                .iter()
                .find(|c| c.name == corpus)
                .ok_or_else(|| anyhow::anyhow!("no such corpus: {corpus}"))?;
            let client = mcp::Client::connect(c.port)?;
            println!("{:#}", client.call(&tool, params)?);
            Ok(())
        }
        "--render" => {
            let mut args = std::env::args().skip(2);
            let dims = args.next().unwrap_or_else(|| "100x30".into());
            let (w, h) = dims.split_once('x').unwrap_or(("100", "30"));
            let keys = args.next().unwrap_or_default();
            let settle = args.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            print!(
                "{}",
                ui::render_once(
                    w.parse()?,
                    h.parse()?,
                    &keys,
                    std::time::Duration::from_secs(settle)
                )?
            );
            Ok(())
        }
        "--version" | "-V" => {
            println!("books {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "--help" | "-h" => {
            print_help();
            Ok(())
        }
        other => {
            eprintln!("books: unknown argument {other:?}\n");
            print_help();
            std::process::exit(2);
        }
    }
}

fn print_help() {
    println!(
        "books — manage the ~/books knowledge base

USAGE
  books                   open the interactive screen
  books serve <corpus> [--yes]
                          start its daemon and wait until it is serving. Offers
                          to rebuild first when documents are on disk that the
                          index has never seen; --yes accepts without asking.
  books stop <corpus>     stop it
  books restart <corpus>  stop and start it
  books sync [corpus]     mirror ~/books/sources into a corpus (all if omitted)
  books add <book.pdf> [--corpus <name>] [--yes]
                          convert a PDF, enrol it and rebuild the corpus index.
                          Prints the profile it measured and asks before writing.
  books rebuild <corpus>  delete the index and build it again from documents/.
                          The corpus is down while it runs and every book in it
                          is re-embedded, but it is the only route that also
                          rewrites what was baked in at ingest time — the
                          category a chunk is filed under, and its source path.
  books reindex <corpus> [--full]
                          ask a running daemon to reindex in place. Faster in
                          principle; known to fail on this stack, leaving the
                          daemon answering nothing until restarted. Prefer
                          rebuild.
  books catalog [--json]  list every indexed book with its category, for
                          scripts and for the /books-link skill
  books --list            print sources, corpora and index health
  books --render WxH [keys] [settle-secs]
                          draw one frame to stdout, for checking the layout
  books --version
  books --help

Override the root with BOOKS_ROOT for testing."
    );
}

/// List every indexed book with the category that addresses it.
///
/// Exists so that a caller which needs to *name* a book — a skill wiring books
/// into a project, a script — has one place to ask, rather than reimplementing
/// the on-disk layout and going stale when it changes.
fn catalog_cmd() -> Result<()> {
    let json = std::env::args().any(|a| a == "--json");
    let root = discover::books_root();
    let library = discover::scan(&root)?;

    // A book is addressable only through a corpus: the category filter is applied
    // by a corpus daemon, so a source belonging to none cannot be searched at all.
    let corpus_of = |slug: &str| {
        library
            .corpora
            .iter()
            .find(|c| c.sources.iter().any(|s| s == slug))
    };

    if json {
        let books: Vec<_> = library
            .sources
            .iter()
            .map(|s| {
                let c = corpus_of(&s.slug);
                serde_json::json!({
                    "category": s.slug,
                    "title": s.title.clone().unwrap_or_else(|| s.slug.clone()),
                    "author": s.author,
                    "corpus": c.map(|c| c.name.clone()),
                    "port": c.map(|c| c.port),
                    "searchable": c.is_some(),
                    "files": s.files,
                    "bytes": s.bytes,
                })
            })
            .collect();
        println!(
            "{:#}",
            serde_json::json!({ "root": root.to_string_lossy(), "books": books })
        );
        return Ok(());
    }

    if library.sources.is_empty() {
        println!("no books under {}", root.join("sources").display());
        return Ok(());
    }
    for s in &library.sources {
        let c = corpus_of(&s.slug);
        println!(
            "  {:<34}  {}",
            s.slug,
            s.title.as_deref().unwrap_or("(no title in book.json)")
        );
        match c {
            Some(c) => println!("  {:<34}  corpus {} on :{}", "", c.name, c.port),
            None => println!(
                "  {:<34}  not in any corpus — not searchable",
                ""
            ),
        }
    }
    Ok(())
}

/// Convert a PDF into a source, enrol it in a corpus and rebuild the index.
///
/// The measured profile is printed and confirmed before anything is written. A
/// derivation is a guess about a book's layout, and a wrong one produces a
/// plausible-looking corpus with the wrong page numbers on every citation —
/// which is far more expensive to discover later than to check now.
fn add_cmd() -> Result<()> {
    let mut args = std::env::args().skip(2);
    let mut pdf: Option<String> = None;
    let mut corpus: Option<String> = None;
    let mut assume_yes = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--corpus" => corpus = args.next(),
            "--yes" | "-y" => assume_yes = true,
            other if other.starts_with('-') => anyhow::bail!("unknown option {other:?}"),
            other => pdf = Some(other.to_string()),
        }
    }
    let Some(pdf) = pdf else {
        anyhow::bail!("usage: books add <book.pdf> [--corpus <name>] [--yes]");
    };
    let pdf = PathBuf::from(shellexpand(&pdf));

    let root = discover::books_root();
    let library = discover::scan(&root)?;

    // 3GB resident per daemon, and an indexing job has been killed for memory
    // pressure here before. Two at once is not worth risking.
    if let Some(busy) = library.corpora.iter().find(|c| job::running(c.port)) {
        anyhow::bail!("{} is already indexing — wait for it to finish", busy.name);
    }

    let target = match &corpus {
        Some(name) => library
            .corpora
            .iter()
            .find(|c| &c.name == name)
            .ok_or_else(|| anyhow::anyhow!("no such corpus: {name}"))?,
        None => match library.corpora.as_slice() {
            [only] => only,
            [] => anyhow::bail!("no corpora exist under {}", root.display()),
            many => anyhow::bail!(
                "several corpora exist ({}) — name one with --corpus",
                many.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ")
            ),
        },
    };

    println!("measuring {} ...", pdf.display());
    let profile = ingest::inspect(&pdf)?;
    print_profile(&profile, &target.name);

    let concerns = profile.concerns();
    for c in &concerns {
        println!("  ! {c}");
    }
    if !assume_yes && !confirm(if concerns.is_empty() {
        "convert and index this book?"
    } else {
        "the derivation is doubtful (see above) — convert anyway?"
    })? {
        println!("nothing written.");
        return Ok(());
    }

    let report = ingest::convert(&root, &profile)?;
    println!(
        "  converted: {} files, {} figures, {} listings -> {}",
        report.files,
        report.figures,
        report.listings,
        report.dir.display()
    );
    if ingest::enrol(&target.dir, &profile.slug)? {
        println!("  enrolled {} in {}", profile.slug, target.name);
    }
    // Without this the book is indexed but not addressable: the daemon rejects a
    // category it has no mapping for and files those chunks under `general`.
    if ingest::register_category(&target.dir, &profile.slug)? {
        println!("  registered category {}", profile.slug);
    }

    // Re-read: sources.txt just changed, and sync works from the parsed corpus.
    let library = discover::scan(&root)?;
    let target = library
        .corpora
        .iter()
        .find(|c| c.name == target.name)
        .expect("corpus that was just written still exists");
    let synced = sync::corpus(&root, target)?;
    println!(
        "  synced: {} copied, {} unchanged ({})",
        synced.copied,
        synced.unchanged,
        human_bytes(synced.bytes)
    );
    // This used to print "now run: books restart", which indexes nothing — a
    // restart reloads the daemon, and its watcher only ever looks at changes made
    // while it is running. A book added this way was converted, mirrored, and
    // invisible to every search.
    //
    // A new category also only reaches the daemon through its config, which is
    // read at startup, so the restart is not optional once one has been written.
    let name = target.name.clone();
    rebuild(&name)
}

/// Rebuild a corpus's index from `documents/`: stop, delete the derived store,
/// start, and let the daemon build it before it serves anything.
///
/// Deliberately *not* an in-place reindex. Asking a running daemon to redo its own
/// storage underneath itself fails on this stack: a forced pass over 38 files
/// indexed 1 and errored on the other 37, ending in
/// `(code: 26) file is not a database` and a daemon that answered every search
/// with nothing until it was restarted. The file on disk was never harmed —
/// `PRAGMA quick_check` clean, all 1341 chunks present — only the live connection.
///
/// Two things make this the right default despite the cost. It is the only route
/// that has worked every time it has been tried here. And it is the only one that
/// rewrites what was baked into a chunk when it was first indexed: the `category`
/// it is filed under, and its source path. A book enrolled without a category
/// mapping is stamped `general` on every chunk, and no reindex ever revisits that.
///
/// The price is real: every book in the corpus is re-embedded, not just the new
/// one, and the corpus is down for the duration — roughly 15 minutes for two books.
fn rebuild(corpus: &str) -> Result<()> {
    let library = discover::scan(&discover::books_root())?;
    let c = library
        .corpora
        .iter()
        .find(|c| c.name == corpus)
        .ok_or_else(|| anyhow::anyhow!("no such corpus: {corpus}"))?;

    if c.daemon.is_running() {
        println!("\n{}", ui::headless('x', corpus, Duration::from_secs(60))?);
    }
    clear_index(&c.dir)?;
    println!("  index cleared — rebuilding from documents/, this takes minutes");
    println!("{}", ui::headless('s', corpus, FIRST_BUILD_WAIT)?);
    Ok(())
}

/// Long enough for a first build to finish and the daemon to come back.
///
/// The screen gives an initial index 900s before calling it stalled, and a
/// restart plus model load follows it; 1800 leaves room for both without hiding a
/// genuinely stuck build forever.
const FIRST_BUILD_WAIT: Duration = Duration::from_secs(1800);

/// Delete a corpus's derived index, leaving `documents/` — the source of truth —
/// untouched.
fn clear_index(corpus_dir: &Path) -> Result<()> {
    for derived in ["data/chroma_db", "data/index_metadata.json"] {
        let path = corpus_dir.join(derived);
        let outcome = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else if path.is_file() {
            std::fs::remove_file(&path)
        } else {
            continue;
        };
        outcome.with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}

fn rebuild_cmd() -> Result<()> {
    let Some(corpus) = std::env::args().nth(2) else {
        anyhow::bail!("usage: books rebuild <corpus>");
    };
    rebuild(&corpus)
}

/// Reindex a corpus from the command line, printing progress until it finishes.
///
/// The screen has had this on `i` and `F` since the beginning; there was no way
/// to ask for it without a terminal to sit in, which left `books add` with no
/// honest instruction to give.
fn reindex_cmd() -> Result<()> {
    let mut corpus: Option<String> = None;
    let mut kind = job::Kind::Smart;
    for a in std::env::args().skip(2) {
        match a.as_str() {
            "--full" => kind = job::Kind::Full,
            other if other.starts_with('-') => anyhow::bail!("unknown option {other:?}"),
            other => corpus = Some(other.to_string()),
        }
    }
    let Some(corpus) = corpus else {
        anyhow::bail!("usage: books reindex <corpus> [--full]");
    };

    let library = discover::scan(&discover::books_root())?;
    let c = library
        .corpora
        .iter()
        .find(|c| c.name == corpus)
        .ok_or_else(|| anyhow::anyhow!("no such corpus: {corpus}"))?;
    if !daemon::listening(c.port) {
        anyhow::bail!("{corpus} is not running — books serve {corpus} first");
    }
    reindex_printing(&c.name, c.port, kind)
}

/// Run a reindex to completion, printing each distinct progress line.
///
/// Distinct, because the daemon is polled every 1.5s and repeating an unchanged
/// line for minutes tells the reader nothing while burying what did change.
fn reindex_printing(corpus: &str, port: u16, kind: job::Kind) -> Result<()> {
    println!("  {corpus}: {} — this takes minutes", kind.label());
    let last = std::cell::RefCell::new(String::new());
    let summary = job::reindex_blocking(port, kind, &|p| {
        let line = match (p.percent, p.files) {
            (Some(pct), Some((done, total))) => {
                format!("    {pct:>3}%  {done}/{total} files  {}", p.phase)
            }
            (Some(pct), None) => format!("    {pct:>3}%  {}", p.phase),
            _ => format!("    {}", p.phase),
        };
        if *last.borrow() != line {
            println!("{line}");
            last.replace(line);
        }
    })?;
    println!("    {summary}");
    Ok(())
}

/// Clear the index before starting when documents have appeared that it has never
/// seen, so the daemon indexes them on the way up.
///
/// A corpus daemon arms its file watcher for future changes and never looks at
/// what is already on disk, so `books stop` → `books add` → `books serve` — the
/// sequence that keeps the watcher from racing a sync — would otherwise leave the
/// new book converted, mirrored and invisible.
///
/// Clearing rather than reindexing afterwards, for the reasons in [`rebuild`], and
/// clearing *before* the daemon starts so the whole thing is one first build
/// rather than a start followed by a stop, a delete and a second start.
///
/// Runs only when the daemon is down, which is the only moment its store can be
/// deleted safely — and the only moment this situation can arise.
fn catch_up(corpus: &str, assume_yes: bool) -> Result<()> {
    let library = discover::scan(&discover::books_root())?;
    let Some(c) = library.corpora.iter().find(|c| c.name == corpus) else {
        return Ok(());
    };
    if c.daemon.is_running() {
        return Ok(());
    }
    let missing = discover::unindexed_documents(&c.dir);
    if missing.is_empty() {
        return Ok(());
    }
    println!("{} file(s) on disk are not in the index:", missing.len());
    for m in missing.iter().take(5) {
        println!("  {m}");
    }
    if missing.len() > 5 {
        println!("  … and {} more", missing.len() - 5);
    }
    // Asked, not assumed: indexing them means clearing the store and rebuilding
    // every book in the corpus, which takes the corpus down for minutes. That is
    // too large a consequence for a command whose name is `serve`. A run with no
    // terminal — a script, a scheduled start — declines and serves what exists.
    if !assume_yes
        && !confirm("index them? the corpus is rebuilt from scratch and down while it runs")?
    {
        println!("serving the existing index; run `books rebuild {corpus}` when convenient");
        return Ok(());
    }
    clear_index(&c.dir)?;
    println!("index cleared — the daemon will rebuild it on the way up");
    Ok(())
}

fn print_profile(p: &ingest::Profile, corpus: &str) {
    println!(
        "\n  {}\n    slug          {}\n    into corpus   {}\n    \
         printed p.1   at PDF page {} ({:.0}% of page numbers agree)\n    \
         body          PDF {}-{} ({} pages)\n    \
         structure     {} chapters, {} appendices",
        p.title,
        p.slug,
        corpus,
        p.page_offset + 1,
        p.confidence * 100.0,
        p.body_start,
        p.index_start - 1,
        p.body_pages(),
        p.chapters,
        p.appendices,
    );
}

/// Ask on the terminal. A non-interactive stdin answers no, so a scripted run
/// never converts a book on a derivation nobody looked at.
fn confirm(question: &str) -> Result<bool> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        println!("{question} [not a terminal — assuming no; pass --yes to proceed]");
        return Ok(false);
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn shellexpand(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => std::env::var("HOME").map(|h| format!("{h}/{rest}")).unwrap_or_else(|_| p.into()),
        None => p.to_string(),
    }
}

/// Drive one daemon action from the command line, for a shell or a scheduled job.
fn daemon_cmd(key: char, verb: &str, timeout: Duration) -> Result<()> {
    let mut corpus: Option<String> = None;
    let mut assume_yes = false;
    for a in std::env::args().skip(2) {
        match a.as_str() {
            "--yes" | "-y" => assume_yes = true,
            other if other.starts_with('-') => anyhow::bail!("unknown option {other:?}"),
            other => corpus = Some(other.to_string()),
        }
    }
    let Some(corpus) = corpus else {
        anyhow::bail!("usage: books {verb} <corpus>");
    };
    if verb == "serve" {
        catch_up(&corpus, assume_yes)?;
    }
    println!("{}", ui::headless(key, &corpus, timeout)?);
    Ok(())
}

/// Mirror sources into one corpus, or every corpus when no name is given.
///
/// Also available in the TUI; kept as a subcommand because a scheduled job has
/// no terminal to sit in.
fn sync_cmd(name: Option<String>) -> Result<()> {
    let root = discover::books_root();
    let library = discover::scan(&root)?;
    let targets: Vec<_> = match &name {
        Some(n) => library.corpora.iter().filter(|c| &c.name == n).collect(),
        None => library.corpora.iter().collect(),
    };
    if targets.is_empty() {
        anyhow::bail!("no such corpus: {}", name.unwrap_or_default());
    }
    for c in targets {
        let r = sync::corpus(&root, c)?;
        println!(
            "  {:<10} {} copied, {} unchanged, {} removed  ({})",
            c.name,
            r.copied,
            r.unchanged,
            r.deleted,
            human_bytes(r.bytes)
        );
        if r.changed() && c.daemon.is_running() {
            println!("             the daemon's watcher will pick this up");
        }
    }
    Ok(())
}

fn list() -> Result<()> {
    let root = discover::books_root();
    let library = discover::scan(&root)?;

    println!("{}\n", root.display());

    println!("SOURCES");
    if library.sources.is_empty() {
        println!("  (none)");
    }
    for s in &library.sources {
        let used: Vec<&str> = library
            .corpora
            .iter()
            .filter(|c| c.sources.contains(&s.slug))
            .map(|c| c.name.as_str())
            .collect();
        let used = if used.is_empty() {
            "-- unused".to_string()
        } else {
            used.join(", ")
        };
        println!(
            "  {:<18} {:>4} files  {:>6}   {}",
            s.slug,
            s.files,
            human_bytes(s.bytes),
            used
        );
    }

    println!("\nCORPORA");
    if library.corpora.is_empty() {
        println!("  (none)");
    }
    for c in &library.corpora {
        let daemon = match c.daemon {
            DaemonState::Running { pid } => format!("up (pid {pid})"),
            DaemonState::Stale { pid } => format!("STALE pidfile ({pid})"),
            DaemonState::Stopped => "down".to_string(),
        };
        let chunks = c
            .chunks
            .map(|n| n.to_string())
            .unwrap_or_else(|| "not indexed".into());
        let bm25 = c.bm25.map(|n| n.to_string()).unwrap_or_else(|| "-".into());

        println!(
            "  {:<10} :{}  {:<18}  chunks {:>6}  bm25 {:>6}  {}",
            c.name,
            c.port,
            daemon,
            chunks,
            bm25,
            health_label(c.bm25_health())
        );
        println!("             sources: {}", c.sources.join(", "));
    }

    // Problems worth surfacing without being asked.
    let orphans = library.orphan_sources();
    let dangling = library.dangling_refs();
    let unhealthy: Vec<_> = library
        .corpora
        .iter()
        .filter(|c| !matches!(c.bm25_health(), Bm25Health::Ok | Bm25Health::Unknown))
        .collect();

    if !orphans.is_empty() || !dangling.is_empty() || !unhealthy.is_empty() {
        println!("\nATTENTION");
        for s in orphans {
            println!("  source {:<16} in no corpus", s.slug);
        }
        for (c, slug) in dangling {
            println!("  corpus {:<16} lists missing source {slug}", c.name);
        }
        for c in unhealthy {
            println!(
                "  corpus {:<16} bm25 {} — restart the daemon to rebuild it once",
                c.name,
                health_label(c.bm25_health())
            );
        }
    }

    Ok(())
}
