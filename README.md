# books

A management tool for a local RAG knowledge base — the kind you build when you
want a technical book to be searchable while you work, with page numbers you can
actually cite.

It does two jobs:

1. **Turns a PDF into good Markdown.** Not "extract the text" — preserve code
   listings line for line, keep margin callouts out of them, and carry the
   *printed* page number onto every heading so an answer can cite `(p. 91)`.
2. **Manages what happens to that Markdown.** Books, index health and the daemon
   that serves them, from one screen or one command.

It deliberately knows nothing about editor or MCP client configuration — it never
reads or writes `~/.claude.json`. What it manages is the knowledge base itself.

```
  a PDF on disk
      │  books add
      ▼
  ~/books/sources/<slug>/*.md    the only copy of the Markdown, one dir per book
      │  indexing — the daemon reads sources/ directly
      ▼
  chroma.sqlite3 + BM25          one index, served on :8801
      │  search_knowledge(category: "<slug>")
      ▼
  your editor
```

**There is one index, and it has no name.** `~/books` *is* the search engine —
its `documents_dir` points straight at `sources/` — so converting a book into
`sources/<slug>/` is the whole of adding it, and that slug is the `category`
that scopes a search to that one book. Books are not mixed: the `category`
filter is applied by the server, and an unknown category is rejected outright.

There is no second index to arrange, because knowledge-rag is single-instance —
one `BASE_DIR` holding one `config.yaml`, one documents tree and one `data/`. A
second one would be a second root entirely, pointed at by `KNOWLEDGE_RAG_DIR`,
and a second daemon at roughly 0.7 GB resident to separate books that the
`category` filter already separates perfectly.

Two directories, similarly named, doing different jobs:

| | |
|---|---|
| `~/Sites/books` | this repository — the code |
| `~/books` | the data it manages: sources, index, models. Not version-controlled |

Override the data root with `BOOKS_ROOT` (useful for trying something without
touching the real thing).

## Quick start

On a Mac with [Homebrew](https://brew.sh) and [Rust](https://rustup.rs):

```bash
brew install poppler python@3.12
git clone <this repo> ~/Sites/books
cd ~/Sites/books
./setup.sh
```

`setup.sh` creates `~/books` and installs the search engine into a venv there. It runs
`cargo install` and installs a keepalive that starts the daemon and restarts it if
it stops answering. It is safe to run again. `./setup.sh --help` lists the
switches that skip the binary or the keepalive.

Then add a book and tell Claude Code where to find it:

```bash
books add ~/path/to/book.pdf
claude mcp add --transport http --scope user knowledge-rag http://127.0.0.1:8801/mcp
```

`~/books/config.yaml` is written from [`config.example.yaml`](config.example.yaml)
the first time `books` finds none. Bring your own PDFs: the knowledge base holds
converted copies of them, so it stays on your machine.

## Requirements

| | |
|---|---|
| Rust | 1.88+ (edition and ratatui 0.30 need it) |
| Python | 3.10+, standard library only — no packages to install |
| poppler | `brew install poppler` — provides `pdftohtml` and `pdfinfo` |
| A RAG backend | [knowledge-rag](https://pypi.org/project/knowledge-rag/) 5.2.0, in a venv at `~/books/engine` |

The converter has no Python dependencies on purpose. It reads poppler's XML and
measures the page itself, so there is no model to download and no virtualenv to
keep alive.

## Install by hand

What `setup.sh` does, step by step.

```bash
git clone <this repo> ~/Sites/books
cd ~/Sites/books
cargo install --path .
```

That puts `books` in `~/.cargo/bin`. Make sure it is on your `PATH`:

```bash
echo $PATH | tr ':' '\n' | grep -q "$HOME/.cargo/bin" || \
  echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.zshrc
```

The Python converter is found relative to the source tree it was built from. If
you move the checkout after installing, point at it explicitly:

```bash
export BOOKS_BIND=~/Sites/books/bind
```

### The search engine

`books` starts the daemon but is not the daemon. knowledge-rag is a separate
package that does the actual retrieval — chunking, embedding, ChromaDB, BM25 —
and it needs its own interpreter:

```bash
python3.12 -m venv ~/books/engine
~/books/engine/bin/pip install knowledge-rag==5.2.0
```

`books` records that path in `~/books/books-env` and reads it on every start, so
the venv can live anywhere. It cannot be *moved* once created, though — a venv
writes its own absolute path into `pyvenv.cfg` and into every shebang under
`bin/`. Relocating one means recreating it and editing that one line.

## Adding a book

```bash
books add ~/Documents/Books/object-design-style-guide.pdf
```

It measures the PDF first and shows you what it found, before writing anything:

```
measuring /Users/you/Documents/Books/object-design-style-guide.pdf ...

  Object Design Style Guide
    slug          object-design-style-guide
    printed p.1   at PDF page 23 (92% of pages agree)
    body          PDF 23-280 (258 pages)
    structure     11 chapters, 1 appendices

convert and index this book? [y/N]
```

Then it converts, registers `object-design-style-guide` as a searchable
category, and rebuilds the index so the book is immediately searchable. Nothing
else to run.

**Read that summary before saying yes.** Everything in it is derived from the
PDF, and a wrong derivation produces an index that looks perfectly healthy while
citing the wrong page on every answer. Two things to check:

- **`printed p.1 at PDF page N`.** Open the PDF at page N and confirm it is the
  page printed `1`. This single number offsets every citation in the book.
- **`structure`.** If a book has 11 chapters and this says 9, two chapters will
  be missing from the index entirely.

A percentage below 50%, a chapter count of zero, or an outline entry that could
not be classified are all reported as concerns and change the prompt. The figure
is the share of *all* pages that agree, so a healthy book lands at 89-99% — the
pages that do not agree are roman-numbered front matter.

Dividing by the pages that managed to vote instead of by every page is what this
number used to do, and it inverted the signal: a book whose folios barely extract
at all scored 100% off a single vote, while a perfectly good book scored 53%. If
a book reports 0%, it prints no page numbers at all — decide what `(p. N)` should
mean for it before importing, because the citation cannot be a printed folio.

### What happens when a book has less structure

Not every PDF carries the same amount of structure, and the converter degrades
in defined steps rather than refusing. Two things vary independently — how the
book is cut into files, and what a page citation means — because they really are
independent: one book here has a flawless 22-chapter outline and no printed page
numbers at all.

| | Source | Result |
|---|---|---|
| **Best** | Outline entries or opening pages carry printed labels | `01-title.md`, `Chapter 1: Title` |
| **Fallback** | An outline of bare titles | Every entry is a chapter in order; trailing entries named `appendix`, `afterword`, `glossary`, `bibliography` and the like become appendices |
| **Single unit** | No outline at all | One file for the whole book, named after it. Supply `front`, `body_start`, `index_start` and `chapters` by hand |

| | Folio agreement | Citation |
|---|---|---|
| **Best** | ≥50% | `(p. 91)` |
| **Doubtful** | 15-50% | `(p. 91)`, reported as a concern |
| **None** | <15% | `(PDF p. 91)` |

Typography does not degrade with any of this. The body face, heading sizes,
code fences, margin callouts, line pitch and paragraph joining are all measured
from the page itself, so they are the same at every step.

The fallbacks are reported, never silent. `books add` names the one it used, and
the one worth checking is the chapter/appendix split — that is a guess about
where a book stops being chapters, and it is right only as often as authors name
their back matter plainly.

### When the derivation is wrong

Every derived field can be overridden. Edit the profile that `add` wrote at
`~/books/sources/<slug>/book.json` and set only what you want to correct.

Two kinds of override live here. Structural fields — `page_offset`, `front`,
`body_start`, `index_start`, `chapters` — replace a measurement, and a book whose
outline carries no numbered chapters needs them written by hand or `add` refuses
it. `font_roles` overrides the *classifier*, keyed by `family` or `family@size`
with the subset prefix stripped:

```json
"font_roles": {
  "AlternateGothicFSThree@72": "head1",
  "AlternateGothicFSThree@27": "head2",
  "refactoring": "drop"
}
```

A book that sets inline maths needs the same treatment for the opposite reason:
LaTeX puts Computer Modern at 16-21pt against a 15pt body, so every line holding
an equation reads as a heading. One book came out with 169 of its 567 headings
being mid-sentence prose, which matters because the index chunks on `##` and
`###` — the chapter was cut mid-sentence and a query for its own core topic
ranked 13th. Mapping `CMMI10`, `CMR10`, `CMSY10`, `CMEX10`, `MSBM10` and
`CMMIB10` to `prose` took that to zero.

That example is real. The classifier treats the largest face as a pull-quote when
a book has more than two heading sizes — right for the Manning titles it was
measured against, wrong for a book whose 72pt face is its most important heading,
which was silently emitted as bold text instead of a heading and vanished from
the structure entirely. Roles are `head1`, `head2`, `sidebar`, `listing`,
`figure`, `table`, `code`, `note`, `prose`, `bullet` and `drop`.

Example of a structural profile:

```json
{
  "slug": "object-design-style-guide",
  "title": "Object Design Style Guide",
  "pdf": "~/Documents/Books/object-design-style-guide.pdf",
  "page_offset": 22,
  "chapters": 11
}
```

Anything you leave out is measured; anything you set wins. Re-run the converter
directly:

```bash
python3 ~/Sites/books/bind/bind.py ~/books/sources/<slug>/book.json
books rebuild
```

To see what would be measured without writing anything:

```bash
python3 ~/Sites/books/bind/inspect_pdf.py somebook.pdf
```

## Use it from Claude Code

The daemon is an MCP server over HTTP. Register it once, for every project:

```bash
claude mcp add --transport http --scope user knowledge-rag http://127.0.0.1:8801/mcp
```

Run `/mcp` in a session to check that `knowledge-rag` is connected. A project that
has it switched off lists it under `disabledMcpServers` in `~/.claude.json`. Enable
it from the same `/mcp` screen.

Searches are scoped by `category`, which is a book's slug. Claude finds the slugs
on its own through the server's `list_categories` tool, and `books catalog` prints
the same list:

```
search_knowledge(query: "aggregate root", category: "ddd-in-php")
```

`books` itself never reads or writes `~/.claude.json`. This one command is all
the wiring it needs.

`books catalog --summary` adds what each book covers. It reads two optional fields
from the book's `book.json`, and a book without them is listed by title:

```json
"summary": "Practical habits for writing code that is easy to read.",
"keywords": ["readability", "guard clauses", "naming"]
```

## Daily use

```bash
books                     # the interactive screen
books --list              # books and index health, as text
books serve               # start the daemon, wait until it is actually serving
books stop
books restart
books rebuild             # re-index everything from sources/
books catalog [--json]    # every indexed book and the category that reaches it
books catalog --summary   # the same, with what each book covers
```

Tab completion for zsh, book slugs included, goes in any directory on your `fpath`:

```bash
books completions zsh > ~/.zsh/completions/_books
```

Open a new shell afterwards. Run it again after an update that adds a command.

In the screen:

| Key | |
|---|---|
| `j` / `k`, arrows | move |
| `g` / `G` | first / last |
| `Enter`, `/` | search the selected book |
| `h` / `l`, `←` / `→` | make the sidebar narrower / wider |
| `Tab` | focus the log pane, then `j` / `k` to scroll it |
| `s` / `x` / `R` | start / stop / restart the daemon |
| `i` | reindex in place (re-embeds **every** book) |
| `F` | full rebuild (re-embeds everything) |
| `r` | refresh |
| `q` | quit |

The sidebar shows what each book still needs:

| Label | |
|---|---|
| `15 files` | everything is indexed |
| `indexing` | it has new or changed files, and the daemon is working on them |
| `2 waiting` | it has new or changed files, and the daemon has not started on them |

Neither key reindexes only what changed — an earlier version of this table said
`i` did, and it does not. Both re-embed the whole library; `i` merely does it
without taking search down. **To reindex one book, use `books reindex <slug>`.**

`F` is the only thing that rewrites metadata baked in at ingest time — the
category a chunk is filed under, or a source path that has since moved — and it
re-embeds everything, so it takes minutes.

## Reindexing one book

`books reindex <slug>` marks that book's markdown and lets the daemon's watcher
pick it up. The watcher skips any file whose **mtime and size** still match what
it indexed, so every other book is left alone, and unlike the forced path it
evicts a document's old chunks before writing new ones — no duplicates.

```
books reindex grumpy-phpunit     10 files    40s     other 35 files skipped
books reindex                    45 files   505s     every book re-embedded
books rebuild                    45 files   ~505s    every book, search down
```

Measured on a 4-book / 1,323-chunk library. `grumpy-phpunit` held 131 chunks
before and 131 after, 131 of them distinct.

This is a watcher trick rather than an MCP call because `reindex_documents` has
no per-document form: `{"force": true}` re-embeds the library whatever you pass
it. The engine *does* have an incremental mode that skips unchanged files, but
it is global and unreachable from the CLI — nothing sends a request with neither
flag set.

`i` and `F` are **different calls**, and they do not behave alike. Keep them
apart — an earlier version of these notes pooled their results and reported the
safer one as broken.

| | Sends | Before the fix | After |
|---|---|---|---|
| `i` | `reindex_documents {"force": true}` | **0 of 3** | **1 of 1** |
| `F` | `reindex_documents {"full_rebuild": true}` | **2 of 3** | untested |
| `books rebuild` | offline, clears and rebuilds | **5 of 5** | **5 of 5** |

### The root cause: the journal mode

Found on 2026-09-07. knowledge-rag before 4.9 switched Chroma's database to
WAL after Chroma had opened it. Chroma never sets `journal_mode` itself, so it
opens an unconfigured sqlx pool against it: ten connections plus a background
compactor. Under WAL those pooled readers hold
snapshots as checkpoints relocate frames, and compaction dies with
`SQLITE_IOERR_SHORT_READ`.

One identical reindex, 4 books / 45 files, same daemon, one pragma changed:

```
journal_mode=wal      0 indexed, 45 errors, 468s, BM25 build failed
journal_mode=delete  45 indexed,  0 errors, 505s, BM25 built with 1323 documents
```

Upstream fixed it in 4.9.0 ([issue #200](https://github.com/lyonzin/knowledge-rag/issues/200),
[PR #201](https://github.com/lyonzin/knowledge-rag/pull/201)): the engine now
sets WAL *before* the Chroma client opens. On 5.2.0 a forced reindex of 257 files
ran under WAL with 0 errors, so `books` no longer patches the engine or resets the
journal mode. On an engine older than 4.9 the old failures come back:
`(code: 26) file is not a database` and `(code: 522) disk I/O error`, both
ending in `Failed to build BM25 index`. Upgrade the engine, or use `books rebuild`.

Two dead ends, recorded so they are not retried. `automatically_purge=false`
does **not** help — `purge_logs` reads that config at `sqlite_log.rs:469` before
checking it at `:471`, so the failing statement runs either way. And Python's
`parallel_workers` is irrelevant: the concurrency is Chroma's pool, a layer
below anything Python controls.

`F` stages into a new collection and validates it before swapping, so its one
failure here refused the swap on `count: 0` against `baseline: 707` rather than
damaging the live index. It is usable, but it re-embeds everything, so it buys
zero downtime rather than speed.

The stored data survives all of these — `PRAGMA quick_check` clean, every chunk
present. Only the daemon's connection dies, and `books restart` is the whole
recovery.

**The health indicators cannot see that state.** After a failure `--list` read
`chunks 707 / bm25 707 / ok` while every query returned `no_results` — twice. The
chunk count comes from sqlite and the BM25 figure from the log, and neither
notices a poisoned live connection. If searches come back empty, restart before
believing the health row.

## Reading the health indicators

The index row shows `chunks` and `bm25`. **They should be equal.**

If `bm25` is an exact multiple of `chunks`, the keyword half of the index is
double-populated: every keyword rank is wrong while semantic search stays
perfect, so nothing looks broken. It happens when one process both builds and
serves an index. `books serve` avoids it by restarting after a first build, but
an index built another way can still land in this state. The fix is a restart:

```bash
books restart
```

`bm25` reads `-` when the running daemon has not answered a query yet. BM25 is
built lazily, so the figure only becomes meaningful after the first search.

After indexing, the two can differ until the next search, which rebuilds BM25. The
screen then shows `(outdated)`, and `books --list` shows `-`. Nothing is wrong.

## Why the converter is custom

General-purpose PDF converters are built for prose and treat code as prose. On a
chapter of 6502 assembly, scored on the same invariants:

| | **bind** | docling | marker | pymupdf4llm |
|---|---|---|---|---|
| code fences | **18** | 6 | 0 | 2 |
| assembly line structure | **preserved** | flattened | flattened | flattened |
| page citations | **8** | 0 | 0 | 0 |
| margin callouts kept out of code | **yes** | — | no | no |
| watermark leaks | **0** | 0 | 0 | 21 |
| time, 11 pages | **~2s** | 110s | 43s | not measured |

Flattened means `lda time / cmp lasttime / beq mainloop` arrives as one line. For
a book that is mostly listings, the line structure *is* the content.

`bind` classifies by measuring the book's own typography rather than recognising
font names — body face and column position, monospace faces by uniform character
advance, heading sizes by size and page share, margins from where body text
actually sits. Font names differ between printings and publishers; the
measurements do not.

It is not better at everything. Docling's layout model correctly separates
diagram labels from the paragraphs that wrap around them, which measurement
alone cannot do — so a figure's labels can end up spliced into nearby prose. For
a prose-heavy, code-light book, docling is the better tool.

## Development

```bash
cargo test                          # Rust
python3 bind/test_bind.py           # converter invariants
```

The converter tests assert what a *search* must be able to match — that a
listing is byte-identical to the author's source, that headings carry printed
page numbers, that margin callouts were lifted out — rather than what the code
does. A silent degradation in conversion quality fails loudly.

They quote no book prose, deliberately: the text is copyrighted, and a failing
assertion over a chapter would otherwise dump it into your terminal.

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/);
this project's scopes are in `.claude/commit-scopes.md`.
