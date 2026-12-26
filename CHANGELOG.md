# Changelog

All notable changes to this project are documented here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.1.0] — 2026-12-26

`books-cli` now also installs on Linux. Nothing changes for an existing library.

### Added

- `./setup.sh` works on Linux, tested on Debian 13 and Ubuntu 24.04. It skips the service
  that restarts the search engine, which needs macOS.

### Changed

- The project is now called `books-cli`. The command is still `books`, and links to the
  old repository address keep working.
- The README shows a screenshot and has install steps for Mac and Linux. The diagram
  moved to `docs/how-it-works.md`.
- `docs/install.md` explains how Mac and Linux differ, and how to restart the search
  engine by itself on Linux with `systemd`.

## [1.0.0] — 2026-12-26

First stable release. `~/books` holds one search engine, a new Mac is set up in one
command, and a book that `books add` accepts is searchable when the command ends.

Coming from 0.1.0: the corpus layer is gone, so scripts that pass a `<corpus>`
argument or call `books sync` must change, and the engine must be knowledge-rag
5.2.0.

### Added

- **`./setup.sh` sets up a new Mac in one command.** It creates `~/books`, installs
  knowledge-rag 5.2.0 there, installs `books` and loads a keepalive that restarts
  the daemon when it stops answering. It is safe to run again.
- **A query pane.** `Enter` on a book opens a search prompt, and `Tab` widens it to
  the whole library. Checking whether a book answers a question no longer means
  leaving the app.
- **The screen shows which books are being indexed.** A book says `indexing` or
  `2 waiting` in the sidebar, and the top line shows how far the pass is.
- **`books reindex <slug>` reindexes one book.** Correcting a single book used to
  re-embed the whole library: 505s for 45 files, against 40s for the 10 files of
  one book.
- **`books reindex [--full]` and `books rebuild`** do the whole library from the
  command line. `rebuild` takes search down, and also rewrites the category and
  source path stored with each chunk.
- **`books catalog`** lists every book with the `category` that reaches it, and says
  so when a book cannot be searched. `--summary` adds what each book covers, from
  `summary` and `keywords` in its `book.json`. `--json` is for scripts.
- **`books completions zsh`** prints a completion script that also completes the
  book slugs.
- **`books serve` offers to index books the index has never seen.** The daemon
  watches for changes only, so a book converted while it was down stayed invisible.
- **A book with less structure converts instead of being refused.** Without chapter
  labels, the outline is taken at face value. Without an outline, the book becomes
  one file. Ten of seventeen candidate PDFs were refused before.
- **A book that prints no page numbers cites its PDF page**, as `(PDF p. 30)`. A
  guessed printed page would put a wrong number on every citation.
- **The README shows how to tell every Claude session which books exist**, with a
  `SessionStart` hook that follows the library.
- **An MIT license.**

### Changed

- **Breaking: the corpus layer is gone.** Converting a book into `sources/<slug>/` is
  now the whole of adding it. 0.1.0 could hold several engines side by side and only
  ever held one, and every command paid for that with a corpus name.
- **Breaking: `books` runs on knowledge-rag 5.2.0**, in a venv at `~/books/engine`. An
  existing index opens without a reindex.
- **The sidebar lists books only, and fits the longest slug.** `←` and `→` change its
  width. Daemon state and index health moved to a bar across the top, where they
  stay visible.
- **The log and the search results have a scrollbar**, and the reindex progress bar
  shows its percentage.
- **The README is short, and the details moved to `docs/`.** It was 527 lines, so a new
  user had to read past converter details to find the daily commands.

### Removed

- **`books sync`, `corpora/` and every `<corpus>` argument.** The copy of `sources/`
  that `sync` kept was never needed.

### Fixed

Adding and indexing books:

- **`books add` leaves the book searchable.** It registers the category and restarts
  the daemon before it converts. Before, the book was filed under `general` and
  every search scoped to it came back empty.
- **`books add` waits for the end of indexing before it restarts the daemon.** It
  could cut the pass off, after which the book had to be indexed again.
- **A failed conversion no longer leaves a half-book behind.** An existing book is
  never touched.
- **A reindex in place works.** On the old engine it failed with
  `(code: 522) disk I/O error`, which looks like failing hardware and was a database
  setting. knowledge-rag fixed it in 4.9.0.

Converting PDFs:

- **Words no longer run together where the font changes.** `as` + `Teacher` came out
  as `asTeacher`, which no search matches.
- **Paragraphs hold together** in books with wide line spacing, hanging list numbers
  or bullets set in the body font. They came out one line at a time, with broken
  words such as `paral-` / `ysis`.
- **The same PDF always converts to the same Markdown.** A tie between two spans was
  broken at random.
- **PDFs with stray non-UTF-8 bytes or superscript footnote numbers** no longer stop
  `books add` with an error.
- **The page-number confidence counts every page.** A book with almost no readable
  page numbers used to score 100%.
- **A `book.json` without a `citation` gets a measured one**, instead of page numbers
  that the book does not print.

The daemon and the screen:

- **A new root gets a working `config.yaml`.** Without one the daemon started on
  another port, and the keepalive restarted it every minute.
- **"Up" means ready to search.** The daemon listens before it has checked its index,
  and a search in between found nothing.
- **Indexing no longer raises a false `bm25 mismatched` warning.** Its advice, a
  restart, would have cut off a pass still running. The screen now says `outdated`
  until the next search.
- **Health warnings are the same on the screen and in `books --list`**, and a book
  whose conversion left no Markdown is reported in both.
- **`books serve`, `stop` and `restart` say what they were waiting for** when they
  time out.

### Known issues

- A figure's labels can end up in the text around it. Measuring fonts cannot tell a
  label from a paragraph. It is rare: once in a 320-page book.
- A title that covers two lines in the PDF becomes two headings, so a search result
  can show half a title. The text and page number are right.
- `figures.md` and `listings.md` list only items labelled `Figure N.N` and
  `Listing N.N`. Other books convert correctly but get a sparse list.

## [0.1.0] — 2026-09-06

First working version. Converts a PDF into a searchable corpus and manages what
happens to it afterwards.

### Added

**Converting a book**

- `books add <book.pdf>` — measure a PDF, show what was derived, convert it,
  enrol it in a corpus and mirror it into place. The measured profile is printed
  and confirmed before anything is written; a non-interactive run declines unless
  given `--yes`.
- `bind/bind.py`, a PDF → Markdown converter that classifies text by measuring a
  book's own typography rather than recognising font names: body face and column,
  monospace faces by uniform character advance, heading sizes by size and page
  share, page margins from where body text actually sits. Font names differ
  between printings and publishers; the measurements do not.
- Profile derivation from the PDF alone — page offset voted from folio positions,
  chapter and appendix structure from the outline or from the label printed on
  each opening page. Adding a book needs a path, not six hand-measured numbers.
  Every derived field can still be overridden in `book.json`.
- `bind/inspect_pdf.py` reports what would be measured, converting nothing.
- Conversions carry the *printed* page number onto every heading, keep code
  listings byte-identical to the author's source, and lift margin callouts out
  into a separate annotation line instead of splicing them into the code.

**Managing the knowledge base**

- An interactive screen listing sources and corpora with index health, plus
  keyboard actions for daemon control, sync and reindex. Long jobs report
  progress without blocking the draw loop.
- `books --list` for the same information as plain text.
- `books serve` / `stop` / `restart` — daemon lifecycle with pidfiles, waiting
  until a daemon is genuinely serving rather than merely started.
- `books sync` mirrors `~/books/sources` into a corpus's `documents/`.
- Discovery reads `chroma.sqlite3` and `config.yaml` directly, so the tool is
  useful for inspection with every daemon stopped.
- `BOOKS_ROOT` overrides the data root; `BOOKS_BIND` locates the converter when
  the binary has been installed away from its source tree.

### Fixed

Behaviours that exist because the underlying failure is silent:

- **BM25 double-population.** knowledge-rag 4.8.5 populates its keyword index
  twice when one process both builds and serves an index, doubling every keyword
  rank while semantic search stays perfect — so nothing appears wrong. `serve`
  restarts after a first build, and index health compares the BM25 size against
  the chunk count so the state is visible rather than inferred.
- **Concurrent indexing.** A second index job is roughly 3GB resident and has
  been killed for memory pressure. `add` refuses to start one while another
  corpus is indexing.
- **Page-number leakage.** A folio sitting inside the measured text band was
  welded into the middle of a sentence. Bare numbers in the outer margins are
  now dropped regardless of the band.
- **Paragraph fragmentation.** The text column was voted from any prose line, so
  a bullet label in a second face could capture it and every real paragraph line
  read as an indented paragraph start. Only the body face votes now.
- **Lists that never ended.** A bullet list closing at a page break was never
  terminated, swallowing the paragraphs after it, because a page break resets the
  vertical gap. A list now closes when text returns to the column.

### Notes

The converter was benchmarked against pymupdf4llm, docling and marker on the same
chapter and the same invariants. All three flatten multi-line assembly onto one
line and lose most of the code; two splice margin callouts into the listings.
General-purpose converters are built for prose, and these are books about code.
Docling remains the better tool for a prose-heavy, code-light book, and its
layout analysis solves the figure-label issue listed under 1.0.0.

[Unreleased]: https://github.com/shineability/books-cli/compare/v1.1.0...HEAD
[1.1.0]: https://github.com/shineability/books-cli/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/shineability/books-cli/compare/v0.1.0...v1.0.0
[0.1.0]: https://github.com/shineability/books-cli/releases/tag/v0.1.0
