//! books — a management tool for the ~/books knowledge base.
//!
//! Deliberately knows nothing about Claude Code or MCP wiring: it never reads or
//! writes ~/.claude.json. What it manages is the knowledge base itself.

mod daemon;
mod discover;
mod engine_log;
mod env;
mod ingest;
mod job;
mod mcp;
mod model;
mod ui;

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;
use discover::{health_label, human_bytes};
use model::{Concern, DaemonState};

fn main() -> Result<()> {
    let Some(arg) = std::env::args().nth(1) else {
        return ui::run();
    };
    match arg.as_str() {
        "--list" | "-l" => list(),
        "add" => add_cmd(),
        "reindex" => reindex_cmd(),
        "rebuild" => rebuild(),
        "catalog" => catalog_cmd(),
        "completions" => completions_cmd(),
        "serve" => daemon_cmd(ui::Action::Serve, "serve", FIRST_BUILD_WAIT),
        "stop" => daemon_cmd(ui::Action::Stop, "stop", Duration::from_secs(60)),
        "restart" => daemon_cmd(ui::Action::Restart, "restart", Duration::from_secs(600)),
        "--call" => {
            // Diagnostic: talk to the daemon directly. The MCP client is
            // otherwise only exercised from a background thread, where a
            // protocol mistake is far harder to see.
            let mut args = std::env::args().skip(2);
            let tool = args.next().unwrap_or_else(|| "get_index_stats".into());
            let params: serde_json::Value = args
                .next()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let library = discover::scan(&discover::books_root())?;
            let client = mcp::Client::connect(library.index.port)?;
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
  books serve [--yes]     start the daemon and wait until it is serving. Offers
                          to rebuild first when books are on disk that the index
                          has never seen; --yes accepts without asking.
  books stop              stop it
  books restart           stop and start it
  books add <book.pdf> [--yes]
                          convert a PDF into ~/books/sources and index it.
                          Prints the profile it measured and asks before writing.
                          Converting a book is the whole of adding it:
                          the daemon indexes sources/ directly.
  books rebuild           delete the index and build it again from sources/.
                          Search is down while it runs and every book is
                          re-embedded, but it is the only route that also
                          rewrites what was baked in at ingest time — the
                          category a chunk is filed under, and its source path.
  books reindex <slug>    reindex ONE book. Marks its markdown and lets the
                          daemon's watcher pick it up, so every other book is
                          skipped on an mtime+size match. 40s for a 10-file book
                          against 505s to re-embed a 4-book library.
  books reindex [--full]  with no slug, reindex the WHOLE library in place. Buys
                          no downtime, not less work: it re-embeds every book,
                          same as rebuild. Needs knowledge-rag 4.9 or later:
                          older engines fail it with `0 indexed, N errors`.
                          See docs/indexing.md.
  books catalog [--summary | --json]
                          list every indexed book with its category. --summary
                          adds what each book covers, from `summary` and
                          `keywords` in its book.json. --json is for scripts
  books completions zsh   print the zsh completion script. Save it as `_books`
                          in a directory on your fpath
  books --list            print books and index health
  books --render WxH [keys] [settle-secs]
                          draw one frame to stdout, for checking the layout

There is one index, at ~/books, and no name to give it. knowledge-rag is
single-instance — one BASE_DIR holding one config.yaml, one documents tree and
one data/ — so a second engine would be a second root entirely, pointed at by
KNOWLEDGE_RAG_DIR, and not something this tool arranges.

ENVIRONMENT
  BOOKS_ROOT              override ~/books
  BOOKS_BIND              locate the converter when books is installed away
                          from its source tree"
    );
}

/// List every indexed book with the category that addresses it.
///
/// Exists so that a caller which needs to *name* a book — a skill wiring books
/// into a project, a script — has one place to ask, rather than reimplementing
/// the on-disk layout and going stale when it changes.
fn catalog_cmd() -> Result<()> {
    let json = std::env::args().any(|a| a == "--json");
    let summary = std::env::args().any(|a| a == "--summary");
    let root = discover::books_root();
    let library = discover::scan(&root)?;

    // Every book under sources/ is indexed; what a book can still lack is a
    // `category_mappings` entry, without which the daemon files its chunks under
    // `general` and refuses its slug in a scoped search.
    let addressable = |slug: &str| library.index.addresses(slug);

    if json {
        let books: Vec<_> = library
            .sources
            .iter()
            .map(|s| json_entry(s, library.index.port, addressable(&s.slug)))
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
    if summary {
        let entries: Vec<_> = library
            .sources
            .iter()
            .map(|s| summary_entry(s, addressable(&s.slug)))
            .collect();
        println!("{}", entries.join("\n\n"));
        return Ok(());
    }
    for s in &library.sources {
        println!(
            "  {:<34}  {}",
            s.slug,
            s.title.as_deref().unwrap_or("(no title in book.json)")
        );
        if !addressable(&s.slug) {
            println!(
                "  {:<34}  no category mapping — a scoped search cannot reach it",
                ""
            );
        }
    }
    Ok(())
}

const ZSH_COMPLETION: &str = include_str!("../contrib/_books");

fn completions_cmd() -> Result<()> {
    match std::env::args().nth(2).as_deref() {
        Some("zsh") => {
            print!("{ZSH_COMPLETION}");
            Ok(())
        }
        Some(other) => anyhow::bail!("no completions for {other:?}, only zsh"),
        None => anyhow::bail!(
            "name a shell: books completions zsh\n\
             To install: books completions zsh > ~/.zsh/completions/_books"
        ),
    }
}

/// One book for `catalog --json`. Scripts read these keys, so renaming one is a
/// breaking change.
fn json_entry(s: &model::Source, port: u16, addressable: bool) -> serde_json::Value {
    serde_json::json!({
        "category": s.slug,
        "title": s.title.as_deref().unwrap_or(&s.slug),
        "author": s.author,
        "summary": s.summary,
        "keywords": s.keywords,
        "port": port,
        "searchable": addressable,
        "files": s.files,
        "bytes": s.bytes,
    })
}

/// One book for `catalog --summary`. A book without a description still gets its
/// heading line, so a freshly added one is visible before anybody describes it.
fn summary_entry(s: &model::Source, addressable: bool) -> String {
    let mut out = format!("{} — {}", s.slug, s.title.as_deref().unwrap_or(&s.slug));
    if let Some(summary) = &s.summary {
        out.push_str(&format!("\n  {summary}"));
    }
    if !s.keywords.is_empty() {
        out.push_str(&format!("\n  Keywords: {}", s.keywords.join(", ")));
    }
    if !addressable {
        out.push_str("\n  no category mapping — a scoped search cannot reach it");
    }
    out
}

/// Convert a PDF into a source and rebuild the index.
///
/// The measured profile is printed and confirmed before anything is written. A
/// derivation is a guess about a book's layout, and a wrong one produces a
/// plausible-looking index with the wrong page numbers on every citation — far
/// more expensive to discover later than to check now.
fn add_cmd() -> Result<()> {
    let mut pdf: Option<String> = None;
    let mut assume_yes = false;
    for a in std::env::args().skip(2) {
        match a.as_str() {
            "--yes" | "-y" => assume_yes = true,
            other if other.starts_with('-') => anyhow::bail!("unknown option {other:?}"),
            other => pdf = Some(other.to_string()),
        }
    }
    let Some(pdf) = pdf else {
        anyhow::bail!("usage: books add <book.pdf> [--yes]");
    };
    let pdf = PathBuf::from(shellexpand(&pdf));

    let root = discover::books_root();
    let library = discover::scan(&root)?;

    // 3GB resident while indexing, and a job has been killed for memory pressure
    // here before. Starting a second one is not worth risking.
    // The restart below would also cut off a pass the watcher started by itself, and
    // the daemon does not report that one as a job.
    if library.index.indexing || job::running(library.index.port) {
        anyhow::bail!("the daemon is already indexing — wait for it to finish");
    }

    println!("measuring {} ...", pdf.display());
    let profile = ingest::inspect(&pdf)?;
    print_profile(&profile);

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

    // `ingest::add` registers the category before writing any markdown; see its
    // doc for why that order is not negotiable. A running daemon has to load the
    // new mapping before the files appear, or its watcher files them as `general`.
    let report = ingest::add(&root, &profile, |slug| {
        println!("  registered category {slug}");
        if library.index.daemon.is_running() {
            println!("  restarting the daemon so it knows {slug} before the files appear");
            println!("{}", ui::headless(ui::Action::Restart, Duration::from_secs(600))?);
        }
        Ok(())
    })?;
    println!(
        "  converted: {} files, {} figures, {} listings -> {}",
        report.files,
        report.figures,
        report.listings,
        report.dir.display()
    );

    // Index this book alone rather than re-embedding the library. `books add`
    // rebuilt for years because a rebuild is the only thing that rewrites the
    // category stamped onto a chunk at ingest — but `register_category` now runs
    // before the conversion, so the watcher stamps the right one on its first
    // pass and that reason no longer applies.
    //
    // A rebuild is still the fallback, and the only route when the daemon is
    // down: the watcher only sees changes made while it runs, so a restart alone
    // would index nothing.
    if !library.index.daemon.is_running() {
        println!("  daemon is down, so indexing the whole library instead");
        return rebuild();
    }

    // The daemon indexes what appears under sources/ by itself. Nothing here
    // sends it the book — see `job::await_book` for why the tools that look like
    // they would are the wrong ones.
    println!("  waiting for the daemon to index {} ...", profile.slug);
    if !job::await_book(&root, &profile.slug, WATCH_WAIT)? {
        println!("  the daemon did not finish the book — rebuilding to be sure");
        return rebuild();
    }
    println!("  indexed, every other book left alone");

    // One restart, two reasons: the search side validates a category against a
    // list read at startup, so a brand-new one is rejected with `Invalid
    // category` until then, and BM25 is built at startup too.
    println!("{}", ui::headless(ui::Action::Restart, Duration::from_secs(600))?);
    Ok(())
}

/// How long `books add` waits for the watcher before falling back to a rebuild.
/// Generous: the watcher batches, and embedding a long chapter is not quick.
const WATCH_WAIT: Duration = Duration::from_secs(600);

/// Rebuild the index from `sources/`: stop, delete the derived store, start, and
/// let the daemon build it before it serves anything.
///
/// Deliberately *not* an in-place reindex, though the reason weakened on
/// 2026-09-07. `reindex_documents {"force": true}` — what `books reindex` sends
/// — had failed every attempt: 38 files indexed 1 and errored 37 with
/// `(code: 26) file is not a database`, and 23 files indexed 3 and errored 20
/// with `(code: 522) disk I/O error`, each ending in `Failed to build BM25
/// index` and a daemon that answered every search with nothing until restarted.
///
/// The cause was knowledge-rag switching Chroma's database to WAL after Chroma
/// had opened it with an unconfigured ten-connection pool plus a background
/// compactor (upstream issue #200). 4.9.0 sets the mode before the client opens,
/// and on 5.2 a forced reindex of 257 files ran to the end with 0 errors. An
/// engine older than 4.9 still has the bug; rebuild never depended on the fix.
///
/// `{"full_rebuild": true}` is a different call and a better one: it stages into
/// a new collection and validates before swapping, so a failure refuses the swap
/// rather than corrupting the live one. It is 2 for 3 here — the one failure
/// stopped at `count: 0` against `baseline: 707` and cost only a restart. Do not
/// pool the two operations' results; an earlier version of this comment did, and
/// reported the safe path as broken.
///
/// The stored data survives every one of these — `PRAGMA quick_check` clean, all
/// chunks present. Only the process's connection dies.
///
/// Note what that means for the health indicators: `--list` read
/// `chunks 707 / bm25 707 / ok` while every query returned `no_results`, twice.
/// Neither the sqlite count nor the BM25 log line can see a poisoned live
/// connection, so only an actual query detects this state.
///
/// Two things make this the right default despite the cost. It is the only route
/// that has worked every time it has been tried here. And it is the only one that
/// rewrites what was baked into a chunk when it was first indexed: the `category`
/// it is filed under, and its source path. A book added without a category
/// mapping is stamped `general` on every chunk, and no reindex ever revisits that.
///
/// The price is real: every book is re-embedded, not just the new one, and search
/// is down for the duration — roughly 15 minutes for two books.
fn rebuild() -> Result<()> {
    let library = discover::scan(&discover::books_root())?;
    if library.index.daemon.is_running() {
        println!("\n{}", ui::headless(ui::Action::Stop, Duration::from_secs(60))?);
    }
    clear_index(&library.root)?;
    println!("  index cleared — rebuilding from sources/, this takes minutes");
    println!("{}", ui::headless(ui::Action::Serve, FIRST_BUILD_WAIT)?);
    Ok(())
}

/// Long enough for a first build to finish and the daemon to come back.
///
/// The screen gives an initial index 900s before calling it stalled, and a
/// restart plus model load follows it; 1800 leaves room for both without hiding a
/// genuinely stuck build forever.
const FIRST_BUILD_WAIT: Duration = Duration::from_secs(1800);

/// Delete the derived index, leaving `sources/` — the books themselves —
/// untouched.
fn clear_index(root: &Path) -> Result<()> {
    for derived in ["data/chroma_db", "data/index_metadata.json"] {
        let path = root.join(derived);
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

/// Reindex from the command line, printing progress until it finishes.
///
/// The screen has had this on `i` and `F` since the beginning; there was no way
/// to ask for it without a terminal to sit in.
fn reindex_cmd() -> Result<()> {
    let mut kind = job::Kind::Smart;
    let mut slug: Option<String> = None;
    for a in std::env::args().skip(2) {
        match a.as_str() {
            "--full" => kind = job::Kind::Full,
            other if other.starts_with('-') => anyhow::bail!("unknown option {other:?}"),
            other => slug = Some(other.to_string()),
        }
    }
    let library = discover::scan(&discover::books_root())?;
    if !daemon::listening(library.index.port) {
        anyhow::bail!("the daemon is not running — books serve first");
    }
    match slug {
        // Not silently ignored: `--full` asks for the nuclear whole-library path,
        // which is the opposite of naming one book, so a run that means both means
        // neither.
        Some(_) if kind == job::Kind::Full => {
            anyhow::bail!("--full reindexes the whole library, so it cannot name a book")
        }
        Some(slug) => reindex_book(&library, &slug),
        None => reindex_printing(library.index.port, kind),
    }
}

/// How long to wait for the watcher to finish one book. Its debounce alone is 10s,
/// and a long book is a few hundred chunks to embed on CPU.
const BOOK_WATCH_WAIT: Duration = Duration::from_secs(900);

/// Reindex exactly one book, leaving every other book's chunks untouched.
///
/// Deliberately *not* an MCP call. `reindex_documents` has no per-document form —
/// `{"force": true}` re-embeds the whole library, which is the confusion this verb
/// exists to end. What does work is the daemon's own watcher: it skips any file
/// whose mtime and size still match, so marking one book's markdown reindexes that
/// book and nothing else. Measured on grumpy-phpunit: 40s and 10 files, against
/// 505s and 45 files for a forced reindex of the same library.
fn reindex_book(library: &model::Library, slug: &str) -> Result<()> {
    let book = library
        .sources
        .iter()
        .find(|s| s.slug == slug)
        .ok_or_else(|| {
            let known: Vec<&str> = library.sources.iter().map(|s| s.slug.as_str()).collect();
            anyhow::anyhow!("no book {slug:?} — have {}", known.join(", "))
        })?;

    let root = &library.root;
    // Taken before the touch, so a pass the watcher was already running cannot be
    // mistaken for ours.
    let cursor = job::WatcherCursor::here(root);
    let marked = job::touch_book(root, &book.slug)?;
    println!("  marked {marked} files in {slug}, waiting for the watcher ...");

    match cursor.await_pass(BOOK_WATCH_WAIT) {
        Some(line) => {
            println!("  {line}");
            println!("  every other book left alone");
            Ok(())
        }
        None => anyhow::bail!(
            "the watcher did not report a pass within {}s — check {}/daemon.log",
            BOOK_WATCH_WAIT.as_secs(),
            root.display()
        ),
    }
}

/// Run a reindex to completion, printing each distinct progress line.
///
/// Distinct, because the daemon is polled every 1.5s and repeating an unchanged
/// line for minutes tells the reader nothing while burying what did change.
fn reindex_printing(port: u16, kind: job::Kind) -> Result<()> {
    println!("  {} — this takes minutes", kind.label());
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

/// Clear the index before starting when books have appeared that it has never
/// seen, so the daemon indexes them on the way up.
///
/// The daemon arms its file watcher for future changes and never looks at what is
/// already on disk (`server.py:4642`), so converting a book while it is stopped
/// would otherwise leave that book present and invisible.
///
/// Clearing rather than reindexing afterwards, for the reasons in [`rebuild`], and
/// clearing *before* the daemon starts so the whole thing is one first build
/// rather than a start followed by a stop, a delete and a second start.
///
/// Runs only when the daemon is down, which is the only moment its store can be
/// deleted safely — and the only moment this situation can arise.
fn catch_up(assume_yes: bool) -> Result<()> {
    let library = discover::scan(&discover::books_root())?;
    if library.index.daemon.is_running() {
        return Ok(());
    }
    let missing = discover::unindexed_documents(&library.root);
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
    // every book, which takes search down for minutes. That is too large a
    // consequence for a command whose name is `serve`. A run with no terminal —
    // a script, a scheduled start — declines and serves what exists.
    if !assume_yes && !confirm("index them? the index is rebuilt from scratch and down while it runs")?
    {
        println!("serving the existing index; run `books rebuild` when convenient");
        return Ok(());
    }
    clear_index(&library.root)?;
    println!("index cleared — the daemon will rebuild it on the way up");
    Ok(())
}

fn print_profile(p: &ingest::Profile) {
    println!(
        "\n  {}\n    slug          {}\n    \
         printed p.1   at PDF page {} ({:.0}% of pages agree)\n    \
         body          PDF {}-{} ({} pages)\n    \
         structure     {} chapters, {} appendices",
        p.title,
        p.slug,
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
fn daemon_cmd(action: ui::Action, verb: &str, timeout: Duration) -> Result<()> {
    let mut assume_yes = false;
    for a in std::env::args().skip(2) {
        match a.as_str() {
            "--yes" | "-y" => assume_yes = true,
            other => anyhow::bail!("books {verb}: unknown option {other:?}"),
        }
    }
    if verb == "serve" {
        catch_up(assume_yes)?;
    }
    println!("{}", ui::headless(action, timeout)?);
    Ok(())
}

fn list() -> Result<()> {
    let root = discover::books_root();
    let library = discover::scan(&root)?;
    let ix = &library.index;

    println!("{}\n", root.display());

    println!("BOOKS");
    if library.sources.is_empty() {
        println!("  (none)");
    }
    for s in &library.sources {
        // Two different faults, and the wording has to tell them apart: a book with
        // no markdown never converted, while a book with no category converted fine
        // and is simply unreachable by name.
        let note = if s.files == 0 {
            "   no markdown — the conversion did not finish".to_string()
        } else if ix.addresses(&s.slug) {
            String::new()
        } else {
            "   no category — a scoped search cannot reach it".to_string()
        };
        println!(
            "  {:<26} {:>4} files  {:>6}{}",
            s.slug,
            s.files,
            human_bytes(s.bytes),
            note
        );
    }

    let daemon = match ix.daemon {
        DaemonState::Running { pid } => format!("up (pid {pid})"),
        DaemonState::Stale { pid } => format!("STALE pidfile ({pid})"),
        DaemonState::Stopped => "down".to_string(),
    };
    let chunks = ix
        .chunks
        .map(|n| n.to_string())
        .unwrap_or_else(|| "not indexed".into());
    let bm25 = ix.bm25.map(|n| n.to_string()).unwrap_or_else(|| "-".into());

    println!("\nINDEX");
    println!(
        "  :{}  {:<18}  chunks {:>6}  bm25 {:>6}  {}  ({})",
        ix.port,
        daemon,
        chunks,
        bm25,
        health_label(ix.bm25_health()),
        human_bytes(ix.index_bytes)
    );

    // Problems worth surfacing without being asked. The conditions come from
    // `Library::concerns` so that this and the screen's attention pane cannot
    // disagree about what counts as one; only the wording is chosen here.
    let concerns = library.concerns();
    if !concerns.is_empty() {
        println!("\nATTENTION");
        for c in concerns {
            match c {
                // Deliberately not "indexed as `general`": whether it is in the
                // index at all depends on when it was converted relative to the
                // last build. What is always true is that no scoped search can
                // name it.
                Concern::NoCategory(slug) => println!(
                    "  {slug:<26} no category — scoped search cannot reach it; add it and books rebuild"
                ),
                Concern::NoMarkdown(slug) => println!(
                    "  {slug:<26} no markdown — a conversion left this behind; remove it or re-run books add"
                ),
                Concern::Bm25(h) => println!(
                    "  bm25 {} — restart the daemon to rebuild it once",
                    health_label(h)
                ),
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn described(summary: Option<&str>, keywords: &[&str]) -> model::Source {
        model::Source {
            slug: "basecode".into(),
            path: "sources/basecode".into(),
            files: 15,
            pending: 0,
            bytes: 149_913,
            title: Some("BaseCode".into()),
            author: None,
            summary: summary.map(str::to_string),
            keywords: keywords.iter().map(|k| k.to_string()).collect(),
        }
    }

    #[test]
    fn a_described_book_shows_its_summary_and_keywords() {
        assert_eq!(
            summary_entry(&described(Some("Readable code."), &["naming", "guard clauses"]), true),
            "basecode — BaseCode\n  Readable code.\n  Keywords: naming, guard clauses"
        );
    }

    #[test]
    fn an_undescribed_book_still_gets_its_heading() {
        assert_eq!(summary_entry(&described(None, &[]), true), "basecode — BaseCode");
    }

    #[test]
    fn the_json_carries_every_key_a_script_reads() {
        assert_eq!(
            json_entry(&described(Some("Readable code."), &["naming"]), 8801, true),
            serde_json::json!({
                "category": "basecode",
                "title": "BaseCode",
                "author": null,
                "summary": "Readable code.",
                "keywords": ["naming"],
                "port": 8801,
                "searchable": true,
                "files": 15,
                "bytes": 149_913,
            })
        );
    }

    #[test]
    fn completion_offers_every_subcommand() {
        for command in [
            "serve", "stop", "restart", "add", "rebuild", "reindex", "catalog", "completions",
        ] {
            assert!(
                ZSH_COMPLETION.contains(&format!("'{command}:")),
                "{command} is missing from contrib/_books"
            );
        }
    }

    #[test]
    fn a_book_no_search_can_reach_says_so() {
        assert!(summary_entry(&described(None, &[]), false).contains("no category mapping"));
    }
}
