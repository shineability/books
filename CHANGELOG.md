# Changelog

All notable changes to this project are documented here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `books catalog` lists every indexed book with the `category` that addresses it
  in a search, the corpus serving it and whether it is searchable at all. A book
  belonging to no corpus is reported as such rather than silently listed, since
  the category filter is applied by a corpus daemon and a source outside one
  cannot be reached.
- `books catalog --json` emits the same inventory as JSON, so a script or a skill
  can name a book without reimplementing the on-disk layout and going stale when
  it changes.
- A source now carries the `title` and `author` from its own `book.json`. A
  source with no profile, or a malformed one, keeps its slug as a label instead
  of failing the scan.

### Known issues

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
