# books-cli

Local RAG for your PDF books: make them searchable for Claude Code and other AI tools.

The `books` command turns a PDF into clean Markdown and keeps a local search engine running over
all your books. Claude searches them while you work, and can name the page an answer
comes from. The books and the index stay on your computer. Claude receives only the
passages it finds.

![The books screen: the library on the left, search results with page numbers on the right](docs/images/screen.png)

*Search results from Eric Evans' [**Domain-Driven Design Reference**](https://www.domainlanguage.com/ddd/reference/),
[**CC BY 4.0**](https://creativecommons.org/licenses/by/4.0/).*

## Features

- Converts PDFs to Markdown, and keeps code listings and page numbers intact
- Searches by keyword and by meaning, in one book or in all of them
- Connects to Claude Code, and can tell every session which books you have
- Shows your books, the indexing progress and the health of the index on one screen
- Runs on your own computer. On a Mac, the search engine also restarts by itself

## Requirements

- A Mac with [**Homebrew**](https://brew.sh), or Linux
- [**Rust**](https://rustup.rs) 1.88 or later
- Your own PDF books

## Installation

Install the tools it needs, on a Mac:

```bash
brew install poppler python@3.12
```

Or on Debian and Ubuntu:

```bash
sudo apt install git curl build-essential poppler-utils python3 python3-venv
```

Then, on both:

```bash
git clone https://github.com/shineability/books-cli.git ~/Sites/books
cd ~/Sites/books
./setup.sh
```

`setup.sh` installs everything and is safe to run again. On a Mac it also starts the
search engine and keeps it running. On Linux, run `books serve` after the install and
after every reboot. See [**Mac and Linux**](docs/install.md#mac-and-linux).

Add your first book and tell Claude Code where to search:

```bash
books add ~/path/to/book.pdf
claude mcp add --transport http --scope user knowledge-rag http://127.0.0.1:8801/mcp
```

Other tools that support MCP over HTTP should work too, but only Claude Code is tested.

Rather install by hand? See [**Installing**](docs/install.md).

## Usage

### Adding a book

`books add` measures the PDF and shows what it found before it writes anything:

```
  Object Design Style Guide
    slug          object-design-style-guide
    printed p.1   at PDF page 23 (92% of pages agree)
    body          PDF 23-280 (258 pages)
    structure     11 chapters, 1 appendices

convert and index this book? [y/N]
```

Check two things before you say yes:

1. **The page number.** In this example, page 23 of the PDF must be the page printed `1`.
   If it is not, every page number in the results is wrong.
2. **The chapters.** The count must match the book, or chapters are missing.

Does something look wrong? See [**Adding books**](docs/adding-books.md).

### Use it from Claude Code

Run `/mcp` in a session to check that `knowledge-rag` is connected. Then ask your
question, for example: *what do my books say about aggregates?*

### Tell every session which books you have

Claude searches the books only when it knows they are there. This hook gives each new
session the current list. Add it to `~/.claude/settings.json`. If the file already has
a `hooks` or `SessionStart` key, add the entry to that one:

```json
{
  "hooks": {
    "SessionStart": [
      {
        "matcher": "startup|clear|compact",
        "hooks": [
          {
            "type": "command",
            "command": "s=$(~/.cargo/bin/books catalog --summary 2>/dev/null) && [ -n \"$s\" ] && printf '%s\\n\\n%s\\n' 'These technical books are searchable through the knowledge-rag MCP server: the search_knowledge tool, with the name before the dash as category. They are useful for design, architecture and testing questions, less so for routine edits.' \"$s\" || true",
            "timeout": 5
          }
        ]
      }
    ]
  }
}
```

It prints nothing when there are no books. To show what a book covers, add a
[**summary and keywords**](docs/adding-books.md#describe-a-book).

### Daily use

```bash
books                     # the interactive screen
books --list              # books and index health, as text
books add <book.pdf>      # add a book
books reindex <slug>      # index one book again
books catalog --summary   # every book and what it covers
books restart             # restart the search engine
```

`books --help` lists the rest. In the screen, `Enter` searches the selected book, `r`
refreshes and `q` quits. The bar at the bottom shows the other keys.

## Documentation

- [**Installing**](docs/install.md): by hand, without the keepalive, tab completion
- [**Adding books**](docs/adding-books.md): fixing page numbers, chapters and headings
- [**Indexing and health**](docs/indexing.md): reindexing, status labels, problems
- [**How it works**](docs/how-it-works.md): the design, and why the converter is custom

## Testing

```bash
cargo test                  # Rust
python3 bind/test_bind.py   # converter, mostly skipped without the NES book
```

## Changelog

See the [**changelog**](CHANGELOG.md) for what changed in each version.

## License

The MIT License. See the [**license file**](LICENSE) for more information.
