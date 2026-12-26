# Changelog

All notable changes to this project are documented here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **The README shows how to tell every Claude session which books exist.** A
  `SessionStart` hook prints `books catalog --summary`, so the list follows the
  library. Without it Claude rarely thinks of searching the books. The README also
  has the real clone address and says that the keepalive is for a Mac only.

- **The screen shows which books are being indexed.** A book with new or changed
  files says `indexing` in the sidebar while the daemon works on it, or `2 waiting`
  when the daemon has not started, and the top line shows how far the pass is.
  Before, the only sign was a progress line in the log that counted the whole
  library. A full rebuild marks no single book, because no file has changed.

- **`books completions zsh` prints a tab-completion script.** It completes the
  subcommands, their options and the book slugs, so `books reindex` no longer needs
  a slug typed from memory. Slugs are read from `books catalog` on each Tab, so a
  new book completes without regenerating the script.

- **`books catalog --summary` says what each book covers.** A slug such as
  `basecode` tells a reader nothing about its subject, so a book's `book.json` can
  now carry a `summary` and `keywords`. A book without them is still listed by
  title, and `catalog --json` carries both fields.

- **`./setup.sh` sets up a new Mac in one command.** It creates `~/books`,
  installs knowledge-rag 5.2.0 into a venv there, runs `cargo install` and loads
  a keepalive LaunchAgent (`contrib/local.books.plist`) that restarts the daemon
  when `/health` stops answering. It is safe to run again. The README gains a
  Quick start and the one `claude mcp add` line that lets Claude Code search the
  books.

- **The three panes share their border rules.** `Block::merge_borders` arrived in
  ratatui 0.30 and composes crossing box-drawing characters into junctions, so the
  panes now overlap by exactly the row or column their borders occupy
  (`Layout::spacing(-1)`) and meet at `┬ ├ ┤ ┴`. The detail and log panes had no
  frame at all because of a limitation that no longer exists — a comment in
  `draw_detail` claimed ratatui "cannot join into a T-junction", which was true of
  0.29 and is not of 0.30. `Fuzzy`, not `Exact`: these frames are rounded and
  Unicode has no rounded T-junction, so `Exact` finds no composite and falls
  straight back to overwriting. The focused pane is drawn last, since a shared
  cell keeps the style of whichever block drew it, and a dim neighbour would
  otherwise eat one edge of the pane that has focus.
- **A real terminal cursor in the query prompt** via `Frame::set_cursor_position`,
  replacing a `█` glyph standing in for one. It blinks and takes whatever shape
  the user's terminal is set to. The prompt is now pinned above the results rather
  than scrolling with them, which keeps the question readable while paging through
  what it found — and guarantees the cursor always has a cell to sit in.
- **A scrollbar on the log**, which is the pane that actually scrolls; it carried
  only a `-12` in its title while the tree, which rarely overflows, had the bar.
  The query results got one too. The tree's moved to its left edge: its right edge
  is shared with the detail pane now, and a thumb drawn into it would punch a hole
  in that pane's border for as many rows as the thumb is long. Every bar rides in
  a border column, so the thumb is `┃` — a heavier segment of the rule — rather
  than the default solid block.

- **A query pane.** `↵` on a book opens a search prompt in the right column;
  results come back as heading, page and snippet, scoped to that book by the
  daemon's own `category` filter. `tab` widens the scope to the whole library and
  back, `esc` closes. It runs on a worker thread over the existing MCP client,
  the same shape `Job` already used, because the client's read timeout is 120
  seconds and a wedged daemon must freeze the query rather than the screen.
  Checking whether a book actually answers a question previously meant leaving
  the app and hand-rolling the three-request `streamable-http` handshake against
  `:8801`. It is also the only way to *see* a duplicated BM25: the header prints
  a number, but wrong keyword ranks are what the number means.

### Changed

- **`books` runs on knowledge-rag 5.2.0.** `setup.sh` installs it and the README
  names it. Version 4.9.0 fixed the WAL bug upstream (issue #200), so a forced
  reindex works on the stock engine and no local patch is needed. An index built
  on 4.8.5 opens on 5.2 as it is, without a reindex. A reindex on 5.2 makes about
  16% fewer and larger chunks: 8,359 became 7,057 over the same 257 files.
- **The reindex progress bar is a `Gauge`.** The hand-rolled `fn bar()` filled
  whole cells only; the widget fills in eighths, so 37% of 20 columns lands
  mid-cell instead of rounding. Its label carries the percentage, and the file
  count and elapsed time moved beside it.
- **The pane titles carry what the first body line used to.** A book's slug is the
  detail pane's title (`book · nes-book`) and the scope is the query pane's
  (`search · nes-book`), which each buys back two rows of content.

- **The sidebar lists books and nothing else.** The index row, the fold markers
  and the collapse keys are gone, and with them the `Row` enum and the derived
  `rows` vector — the selection now indexes `sources` directly, re-anchored by
  slug across a refresh so a conversion finishing mid-scan cannot slide the
  cursor onto a different book. Folding existed because 34 fixed columns could
  not hold a list worth reading; the fix was the width, not a way to hide it.
- **The daemon state, port, chunk count, BM25 health and index size moved to a
  header bar** across the top. They were the first row of the sidebar, which made
  it a tree of two unlike things and cost every book row an indent. Up there they
  stay visible whatever the cursor is on.
- **The sidebar is measured, not fixed:** its longest slug plus chrome, clamped
  to at most half the terminal, with `←`/`→` to nudge it. At 34 columns the longest
  slug in the library (`a-philosophy-of-software-design`, 31 wide) was truncated
  and the file count was squeezed to `15 f`; it now reads `15 files`.

- **The corpus layer is gone.** `~/books` is itself the one search engine:
  `documents_dir` points straight at `sources/`, so converting a book into
  `sources/<slug>/` is now the whole of adding it. Removed with the layer:
  `corpora/`, each corpus's mirrored `documents/`, `sources.txt`, `books sync`,
  and every `<corpus>` argument. 0.1.0 shipped a design that could hold several
  independent engines side by side. It only ever held one — and one is the
  sensible number, since a second engine means a second daemon at roughly
  0.7 GB resident to separate books that a `category` filter already separates
  perfectly. Everything else paid for that unused generality: every command
  named a corpus, every document explained one.
- The mirror was the expensive half, and it rested on a claim that is false.
  Copying `sources/` into a corpus's `documents/` was justified by "the server
  refuses to index a file outside `documents_dir`" — but that check
  (`security.py:150`) guards the MCP tool surface, where a client hands the
  server an arbitrary filepath. The bulk indexer never reaches it: it walks with
  `os.walk(followlinks=True)`, stores the *unresolved* path as a chunk's
  `source`, and derives the category from that same string. The copy therefore
  bought nothing and cost drift — two trees that can disagree, a mirror to keep
  them equal, and a staleness check to notice when it had not. One tree needs
  none of the three, and makes "converted but never enrolled" unrepresentable.
- **The engine moved under `~/books` too.** knowledge-rag was pip-installed into
  a venv at `~/knowledge-rag`, a directory that had also been the old data root —
  so it read as a leftover while actually holding the only copy of the running
  program. It is now `~/books/engine`, recreated from a `pip freeze` of the old
  one so all 106 dependency versions are identical (chromadb 1.5.9, fastembed
  0.8.0, onnxruntime 1.29.0, mcp 2.1.1), verified serving 1341 chunks before the
  old root was deleted. That reclaimed 174 MB of dead data alongside it, and
  removed a stale `config.yaml` that a run with no `KNOWLEDGE_RAG_DIR` would
  silently fall back to — starting a healthy-looking daemon over an empty index.
  `books-env`'s default path moved with it; the file itself is still the
  override, because a venv cannot be relocated without being rebuilt.
- Index health, daemon control and `books rebuild` now address the one index
  rather than a named one. `books --list` prints a `BOOKS` section and an
  `INDEX` section; the interactive screen lists books under a single index row.

### Added

- **`books reindex <slug>` reindexes one book instead of the whole library.**
  Adding or correcting a single book used to cost a full re-embed of every book,
  because neither `reindex` nor `rebuild` has a per-book form — `{"force": true}`
  re-embeds the library whatever you pass it. This marks the book's markdown and
  waits for the daemon's watcher, which skips any file whose mtime and size still
  match and evicts a document's old chunks before writing new ones. Measured on a
  4-book library: 10 files in 40s against 45 files in 505s, with the reindexed
  book at 131 chunks before and after, 131 of them distinct.
- `books catalog` lists every indexed book with the `category` that addresses it
  in a search, and whether it is searchable at all. A book the daemon has no
  category mapping for is reported as such rather than silently listed, because
  a scoped search against it comes back empty.
- `books catalog --json` emits the same inventory as JSON, so a script or a skill
  can name a book without reimplementing the on-disk layout and going stale when
  it changes.
- A source now carries the `title` and `author` from its own `book.json`. A
  source with no profile, or a malformed one, keeps its slug as a label instead
  of failing the scan.
- `books rebuild` deletes the index and builds it again from `sources/`. Search
  is down while it runs and every book is re-embedded, but it is the only route
  that also rewrites what was baked into a chunk when it was first indexed — the
  `category` it is filed under, and its source path.
- `books reindex [--full]` asks a running daemon to reindex in place, from the
  command line, printing progress until it finishes. This previously existed
  only as a key in the interactive screen. Its help says to prefer `rebuild`:
  see below.
- `books serve` now reports documents on disk that the index has never seen, and
  offers to clear the index so the daemon builds them in on the way up. A daemon
  arms its file watcher for future changes and never looks at what is already
  there, so a book converted while the daemon was down stayed invisible to every
  search. The offer is a prompt rather than an assumption, because accepting it
  takes search down for minutes; a run with no terminal declines and serves what
  exists.

- **A book with less structure now converts instead of being refused.** Where the
  outline carries no chapter labels and no opening page prints one, the outline is
  taken at face value: every body entry is a chapter in order, and trailing entries
  whose own titles name them (`appendix`, `afterword`, `conclusion`, `glossary`,
  `bibliography`, `further reading`, …) become appendices. This was the single
  biggest blocker — ten of seventeen candidate PDFs derived zero chapters and were
  unimportable, including books whose text and typography were perfectly clean.
  Segmentation and citation degrade independently, because they are independent:
  one book here has a flawless 22-chapter outline and no printed folios at all.
- **A book that prints no page numbers cites its PDF page and says so.** Below 15%
  folio agreement there is no printed page to name, and an offset derived from a
  handful of stray numerals puts a confident-looking wrong page on every citation.
  Such a book now emits `(PDF p. 30)`, reusing the form bind already emits for
  roman-numbered front matter. Existing books are unaffected: the mode is read from
  the profile, and a profile written before this change does not carry it.
- Both fallbacks are reported by `books add` as concerns. The chapter fallback
  empties `unlabelled`, which used to be the only thing that spoke up, so without
  this the strongest guess in the pipeline would also have been the quietest.

### Removed

- **The journal-mode guard is gone.** `books` no longer resets `chroma.sqlite3`
  to `delete` before each start, and the screen no longer warns about the journal
  mode. Since 4.9 the engine sets WAL before Chroma opens the database, and WAL
  is then safe. On 5.2 the guard only made the engine switch back at every start.
  On an engine older than 4.9, a forced reindex fails with `(code: 522)` again.
  Upgrade the engine, or use `books rebuild`.

### Fixed

- **Indexing no longer raises a false `bm25 mismatched` warning.** The keyword
  index is rebuilt by the first search after a pass, so until then its size
  differs from the chunk count. The screen called that a problem and advised a
  restart, which would have cut off a pass still running. It now says `outdated`,
  and warns only about a difference that indexing does not explain.

- **`books add` no longer restarts the daemon in the middle of indexing.** It
  restarted as soon as the new book's text was searchable, which was before the
  daemon had recorded what it indexed, so the book had to be indexed again. It now
  waits for the end of the pass. It also refuses to start while the daemon is
  indexing by itself, and picks up files the daemon missed while starting instead
  of waiting ten minutes and rebuilding everything.

- **`books serve` on an empty library finishes on knowledge-rag 4.9 and later.**
  Those engines no longer log `Indexed N documents`, so the first build waited
  for a line that never came. `books` now asks the daemon's `get_reindex_status`
  every 3 seconds.
- **`books add` with the daemon running no longer files the new book under
  `general`.** The daemon reads `category_mappings` only at startup. Its watcher
  stamped every chunk of the new book with the old mappings, so a scoped search
  found nothing. 4.8.5 had the same bug. `books add` now restarts the
  daemon after it writes the category and before it converts the book.
- **A second restart in one run no longer reports `survived SIGKILL`.** An exited
  daemon that nobody had waited on still looked alive to the kernel, and only the
  screen that started it could reap it. `books add` restarts twice, so it hit
  this every time. The liveness check now reaps its own exited children.
- **"Up" now means ready to search.** knowledge-rag 5.2 listens before it has
  checked its index, and a search in that window answers `repairing` with no
  results. `books` now also waits for `/readyz` to answer 200. Older engines have
  no `/readyz`, and their 404 counts as ready.
- **The reindex summary counts updated files.** On 5.2 a forced reindex reports
  every file as updated, not indexed, so the summary read `0 indexed`. It now
  reads `0 indexed, 48 updated, 1238 chunks`.
- **A fresh root gets a working `config.yaml` instead of failing or drifting.**
  `books add` stopped with `reading …/config.yaml` on a root that had none, and
  the daemon started without one, on knowledge-rag's defaults: port 8179,
  `./documents`, `./models_cache`. The keepalive then probed :8801, got no answer
  and restarted it every minute. Both now write the file from
  `config.example.yaml` when it is missing, so a new root serves on :8801 from
  `sources/`.
- **`books --help` no longer points at the `/books-link` skill**, which no longer
  exists. Claude finds the book slugs through the server's `list_categories` tool.

- **A book that prints no page numbers no longer risks citing pages it does not
  have.** `citation` was read through a fallback chain of its own rather than the
  list of fields the converter measures, so a `book.json` already carrying the
  five required fields skipped derivation entirely and fell through to `printed`
  — putting a confident, fabricated `p. N` on every chunk of a book whose folios
  were never found. It is measured and promoted like every other field now, and
  `books add` writes the profile it showed you into `book.json` instead of
  discarding it for the converter to guess at again.
- **`books --list` reports a book whose conversion left no markdown.** Only the
  interactive screen did. The two had each grown their own copy of the same three
  warning conditions and drifted apart, so a book whose category registered but
  whose conversion died was visible in one and silent in the other; both now read
  the same list.
- **`books reindex <slug> --full` is refused instead of quietly ignoring
  `--full`.** The flag asks for the whole library, which is the opposite of
  naming one book.
- A journal-mode failure at daemon start now reaches the screen. It was written
  only to `daemon.log`, so the first sign of it was a reindex dying days later
  with what looks like disk failure.
- `books serve`, `stop` and `restart` say which phase they were stuck in when
  they time out, instead of only how long they waited. "Still loading the
  embedding model" and "the port is already held" want opposite responses.

- **`books reindex` works again.** It had failed every attempt, indexing 0 or 1
  files and erroring on the rest with `(code: 522) disk I/O error`, which reads
  as failing hardware and is not. The cause was the journal mode: knowledge-rag
  set `PRAGMA journal_mode=WAL` on a database ChromaDB owns, and Chroma never
  sets `journal_mode` itself — so it opens an unconfigured pool of ten
  connections plus a background compactor against whatever mode it finds, while
  pinning its own in-memory branch to a single connection. Under WAL those
  pooled readers hold snapshots while checkpoints relocate frames, and
  compaction dies with `SQLITE_IOERR_SHORT_READ`. One identical 45-file reindex:
  `wal` gave 0 indexed / 45 errors, `delete` gave 45 indexed / 0 errors. It also
  explains why `books rebuild` always worked — it deletes `data/` and lets Chroma
  create a database that stays in the default mode.
- **The daemon now refuses to start on a WAL database.** `books serve` pins
  `chroma.sqlite3` back to `delete` before python can open it, and says so in
  `daemon.log`. The engine-side fix lives in site-packages, so
  `pip install -U knowledge-rag` would restore the WAL line — and the restored
  code re-applies WAL on every start, meaning the bug returns by itself rather
  than merely losing a safeguard. This guard is the half that lives in version
  control.
- **Words no longer run together where a font changes.** poppler keeps the space
  that ends a word *inside* the span when the next word switches face, so
  `'dents elected him as '` and `'Teacher of the Year'` arrive as two spans
  meeting at a gap of 0 pixels. `spans()` stripped that trailing space and the
  join test — a space only where the gap exceeds 2px — could not see it, so the
  page said `asTeacher`, a word no query will ever match. Spans now carry whether
  they ended in whitespace, and the join restores it. Re-converting the library
  added 213 spaces to object-design-style-guide and 50 to nes-book, removing
  none; the run-together count fell 24 → 8 and 39 → 17 in the two worst books,
  the remainder being genuine camelCase identifiers. Every changed line differs
  from its predecessor by whitespace alone.

- **A PDF with no bookmark outline converts as a single unit** instead of dying
  with `TypeError: 'NoneType' object is not iterable`. There is nothing to cut
  such a book into chapters with, so it becomes one file over whatever range the
  profile gives — headings, code fences and page citations still come from the
  measured typography, which never depended on the outline. The unit is named for
  the book rather than reusing the front-matter label, because that name is
  emitted as the file's own `# ` heading and would otherwise put a false one at
  the top of every chunk in the book.

- **Conversion is deterministic.** A row whose spans tied on kind had the tie
  broken by `set` iteration order, and Python randomises string hashing per
  process — so the same PDF converted to different bytes from one run to the
  next. One file in 129 across the library was affected, which is rare enough to
  look like a bug in whatever else changed: it was caught only because a
  regression gate flagged a file, stopped flagging it, then flagged it again with
  nothing in between. That gate compares conversions byte for byte, so the defect
  quietly made the project's main correctness check probabilistic. Ties now go to
  the leftmost span, the row already being sorted by x.

- **Poppler's XML is sanitised before parsing.** `pdftohtml` copies PDF strings
  through without transcoding, so a document that stores a filename as UTF-16
  leaves a raw byte-order mark inside a stream declared UTF-8, and ElementTree
  rejects the entire document over those two bytes. A 191-page book was
  unimportable for exactly that reason and now converts at full quality. Only byte
  runs that are not UTF-8 are dropped — decoding with `errors="replace"` and
  deleting every U+FFFD looks equivalent and is not, because poppler emits that
  character itself for a glyph it cannot map, and removing those silently altered
  the text of a book that had nothing wrong with it.

- **A superscript footnote marker no longer kills a whole derivation.** The
  folio vote gated on `str.isdigit()`, which is true for `¹²³` — characters
  `int()` then refuses, so `books add` died with
  `invalid literal for int() with base 10: '¹'` on any book that prints one near
  a margin. Four of seventeen candidate PDFs were unimportable for this reason
  alone. `isdecimal()` is the test that matches what `int()` accepts.
- **`offset_confidence` counts every page, not only the pages that voted.** The
  old denominator inverted the signal it exists to give: a book whose folios
  barely extract scored `1.00` off a single vote — the least trustworthy
  derivation in the set reporting as the most certain — while three books known
  to be correct scored 0.53-0.60 and one of them tripped the concern threshold.
  Measured against every page, the three known-good books land at 0.92-0.99 and
  the book whose offset was plainly wrong lands at 0.00. The concern threshold
  moves with the scale, 0.35 to 0.50, and an empty vote count no longer raises
  `IndexError` out of `most_common`.
- **The text column ignores hanging list markers.** A numbered item sets its
  marker left of the column (x=51 against a column at x=85), and the column was
  `min()` over the page's prose, so one such line dragged the minimum out from
  under every other line: all 22 lines of the page read as indented first lines
  and the page came out one fragment per line, hyphens unjoined. In one chapter
  that was 101 broken words; it is now 5. Markers do not vote. Deliberately
  narrower than voting the column by mode, which was tried and backed out for
  merging paragraphs in a book whose indents outnumbered its flush lines.

- **A paragraph break is now measured against the book's own leading.** The
  threshold was a fixed 26px, which is a threshold in someone else's units: it
  suited books setting 15pt type at 19-20px line pitch, and read *every line* of
  an 18pt book at 27px pitch as its own paragraph. The result was one
  sentence-fragment per line with hyphens left unjoined — `paral-` / `ysis`
  never matches a query for "paralysis". bind now measures the modal line pitch
  and breaks above 1.35x it: 27 and 54 for that book, nothing between. Both
  previously converted books re-convert byte-identically, their thresholds
  landing at 27 and 26.
- **A span that is nothing but a glyph is a list marker**, whatever face drew it.
  The bullet test was a font-*family* test, so it could not see a marker set in
  the body face. Those spans read as prose hanging 32px into the margin, which
  captured the text column for the whole page and made every real line an
  indented first line — the same fragmentation, by a second route.
- **A failed conversion no longer leaves a half-book behind.** Converting into
  `sources/` *is* enrolling, so a run that died partway left a directory holding
  a profile and poppler's XML but no markdown, listed as a source with nothing in
  it. `books add` now removes a directory it created; one that already existed is
  never touched, so re-converting an existing book cannot delete its markdown.
- **A source is measured by its markdown alone.** `book.json` and the poppler XML
  beside it are not documents — `supported_formats` is `.md` — but they were
  counted, so a book that failed to convert reported "2 files, 336K" and read as
  healthy.
- **Health warnings no longer claim more than they know.** A book with no category
  mapping was reported as "indexed as `general`", but whether it is in the index
  at all depends on when it was converted relative to the last build. What is
  always true is that no scoped search can name it, so that is what is said now.
  A source with no markdown is reported separately, as the failed conversion it is.
- `books add` now registers the new book's category. Getting a book indexed does
  not make it *addressable*: the daemon rejects a category it has no mapping for
  and files those chunks under `general`. The first book added this way went in
  as 634 `general` chunks, was refused by every scoped search, and was still
  reported `searchable: true` by `books catalog` — the field `/books-link`
  writes into a project's CLAUDE.md.
- `books add` rebuilds the index, instead of closing with `now run: books
  restart`. A restart indexes nothing, so that advice produced a book that had
  been converted but never entered the index.

### Known issues

- Reindexing in place fails on this stack. A forced pass over 38 files indexed 1
  and errored on the other 37, ending in `(code: 26) file is not a database` and
  a daemon that answered every search with nothing until it was restarted. The
  stored data was never harmed — integrity check clean, all 1341 chunks present —
  only the live connection. `books rebuild` is the supported route, and is what
  `books add` and `books serve` use; `books reindex` is kept for the day the
  underlying bug is fixed.
- A figure's labels can be spliced into the prose that wraps around it. Font
  measurement cannot tell a diagram label from a paragraph; separating them needs
  layout analysis. Rare in practice — one occurrence across a 320-page book — and
  it degrades a paragraph rather than losing content.
- Indexes are only meaningful for books that label figures `Figure N.N` and
  listings `Listing N.N`. A book using other conventions converts correctly but
  gets a sparse `figures.md`.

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
layout analysis solves the figure-label issue listed under Unreleased.

[Unreleased]: https://github.com/
[0.1.0]: https://github.com/
