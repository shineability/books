# books

A management tool for a local, multi-corpus RAG knowledge base — the kind you
build when you want a technical book to be searchable while you work, with page
numbers you can actually cite.

It does two jobs:

1. **Turns a PDF into good Markdown.** Not "extract the text" — preserve code
   listings line for line, keep margin callouts out of them, and carry the
   *printed* page number onto every heading so an answer can cite `(p. 91)`.
2. **Manages what happens to that Markdown.** Sources, corpora, index health and
   the daemons that serve them, from one screen or one command.

It deliberately knows nothing about editor or MCP client configuration — it never
reads or writes `~/.claude.json`. What it manages is the knowledge base itself.

```
  a PDF on disk
      │  books add
      ▼
  ~/books/sources/<slug>/*.md          canonical Markdown, one dir per book
      │  books sync
      ▼
  ~/books/corpora/<name>/documents/    a corpus's own copy
      │  indexing
      ▼
  chroma.sqlite3 + BM25                served by a daemon on a port
```

Two directories, similarly named, doing different jobs:

| | |
|---|---|
| `~/Sites/books` | this repository — the code |
| `~/books` | the data it manages: sources, corpora, models. Not version-controlled |

Override the data root with `BOOKS_ROOT` (useful for trying something without
touching the real thing).

## Requirements

| | |
|---|---|
| Rust | 1.88+ (edition and ratatui 0.30 need it) |
| Python | 3.10+, standard library only — no packages to install |
| poppler | `brew install poppler` — provides `pdftohtml` and `pdfinfo` |
| A RAG backend | [knowledge-rag](https://github.com/) 4.8.5, one daemon per corpus |

The converter has no Python dependencies on purpose. It reads poppler's XML and
measures the page itself, so there is no model to download and no virtualenv to
keep alive.

## Install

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

## Adding a book

```bash
books add ~/Documents/Books/object-design-style-guide.pdf --corpus design
```

It measures the PDF first and shows you what it found, before writing anything:

```
measuring /Users/you/Documents/Books/object-design-style-guide.pdf ...

  Object Design Style Guide
    slug          object-design-style-guide
    into corpus   design
    printed p.1   at PDF page 23 (60% of page numbers agree)
    body          PDF 23-280 (258 pages)
    structure     11 chapters, 1 appendices

convert and index this book? [y/N]
```

Then it converts, enrols the book in the corpus, and mirrors it into place.
Finish with `books restart <corpus>` to rebuild the index.

**Read that summary before saying yes.** Everything in it is derived from the
PDF, and a wrong derivation produces a corpus that looks perfectly healthy while
citing the wrong page on every answer. Two things to check:

- **`printed p.1 at PDF page N`.** Open the PDF at page N and confirm it is the
  page printed `1`. This single number offsets every citation in the book.
- **`structure`.** If a book has 11 chapters and this says 9, two chapters will
  be missing from the corpus entirely.

A percentage below ~35%, a chapter count of zero, or an outline entry that could
not be classified are all reported as concerns and change the prompt. Around 60%
is normal and healthy — the remaining votes are roman-numbered front matter.

### When the derivation is wrong

Every derived field can be overridden. Edit the profile that `add` wrote at
`~/books/sources/<slug>/book.json` and set only what you want to correct:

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
books sync <corpus> && books restart <corpus>
```

To see what would be measured without writing anything:

```bash
python3 ~/Sites/books/bind/inspect_pdf.py somebook.pdf
```

## Daily use

```bash
books                     # the interactive screen
books --list              # sources, corpora and index health, as text
books serve <corpus>      # start a daemon, wait until it is actually serving
books stop <corpus>
books restart <corpus>    # after new documents land
books sync [corpus]       # mirror sources into a corpus (all corpora if omitted)
```

In the screen:

| Key | |
|---|---|
| `j` / `k`, arrows | move |
| `g` / `G` | first / last |
| `Enter`, `Space` | expand or collapse |
| `h` / `l` | collapse / expand |
| `s` / `x` / `R` | start / stop / restart the daemon |
| `y` | sync sources into the selected corpus |
| `i` | reindex (changed files only) |
| `F` | full rebuild (re-embeds everything) |
| `r` | refresh |
| `q` | quit |

`i` is what you want after editing documents. `F` is the only thing that
rewrites metadata baked in at ingest time — a source path that has since moved,
for instance — and it re-embeds the whole corpus, so it takes minutes.

## Reading the health indicators

The corpus row shows `chunks` and `bm25`. **They should be equal.**

If `bm25` is an exact multiple of `chunks`, the keyword half of the index is
double-populated: every keyword rank is wrong while semantic search stays
perfect, so nothing looks broken. It happens when one process both builds and
serves an index. `books serve` avoids it by restarting after a first build, but
an index built another way can still land in this state. The fix is a restart:

```bash
books restart <corpus>
```

`bm25` reads `-` when the running daemon has not answered a query yet. BM25 is
built lazily, so the figure only becomes meaningful after the first search.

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
