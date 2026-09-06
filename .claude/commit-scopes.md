# Commit scopes

This project's domain vocabulary, read by `commit-suggest` before anything else.
A scope names the part of the system a change belongs to — pick the one a reader
would look under to find it, not every module the diff happens to touch.

| Scope | Covers |
|---|---|
| `bind` | The PDF → Markdown converter: `bind/bind.py`, `derive.py`, `inspect_pdf.py`, and its invariant tests |
| `ingest` | Adding a book: profile derivation, conversion orchestration, enrolling a source in a corpus |
| `discover` | Reading the knowledge base off disk — `config.yaml`, `sources.txt`, chunk counts from `chroma.sqlite3` |
| `daemon` | Corpus daemon lifecycle: start, stop, restart, pidfiles, health probing |
| `mcp` | The JSON-RPC client that talks to a running daemon |
| `sync` | Mirroring `sources/` into a corpus's `documents/` |
| `job` | Background work and progress reporting — reindex, full rebuild |
| `ui` | The ratatui screen: panes, keymap, rendering |
| `cli` | Subcommands, argument parsing, help text |

Universal scopes (`deps`, `ci`, `docs`, `test`, `config`) apply on top of these
for genuinely cross-cutting changes.

## Notes

- A change spanning Rust and Python usually belongs to the *feature*, not the
  language: adding a converter option is `bind`, wiring it into `books add` is
  `ingest`.
- `docs` is for prose that ships with the repo — README, CHANGELOG, this file.
  A doc comment explaining code belongs to that code's scope.
