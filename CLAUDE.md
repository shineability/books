# CLAUDE.md

Guidance for Claude Code working in this repository. See `README.md` and `docs/` for
what the tool does and how to use it; this file covers only how to work on it.

## Changelog entries ship with the change

This project keeps a [Keep a Changelog](https://keepachangelog.com/) `CHANGELOG.md`.
**Update it in the same commit as the change it describes** — never as a follow-up
commit. One `git show` should tell the whole story: the code, its tests, and the
line that explains it to a user.

- User-visible changes go under `## [Unreleased]`, in the right subsection
  (`Added`, `Changed`, `Fixed`, `Removed`). Add that heading and its compare link with
  the first change after a release; never leave them there empty.
- Say why, not just what. "Reads `title` from `book.json`" is the diff; "a source
  with no profile keeps its slug as a label instead of failing the scan" is the
  entry.
- Purely internal work — a refactor with no behaviour change, a test-only commit —
  needs no entry. If you cannot describe it in terms a user would notice, leave it out.
- A release turns `[Unreleased]` into a version heading with a date and gets an
  annotated tag. A `feat` since the last tag bumps the minor version; a breaking
  change (`!`) bumps the major.

## Commits

Conventional Commits. This project's scopes are in `.claude/commit-scopes.md`, and
that file is the authority — read it rather than guessing a scope.

No `Co-Authored-By` trailers or AI attribution: the message contains only what a
developer would write about the code.

## Tests

```bash
cargo test                  # Rust
python3 bind/test_bind.py   # converter invariants, mostly skipped without the NES PDF
```

Both must pass before a commit. The converter tests assert what a *search* must be
able to match rather than what the code does, so treat a failure as evidence that
conversion quality regressed, not that a test needs updating.

They quote no book prose, deliberately — the text is copyrighted and a failing
assertion over a chapter would dump it into the terminal. Keep it that way: assert
on structure, or on a single word, never on a sentence from the book.

## Gotchas

- **`cargo build` does not update the installed binary.** `cargo install` copies
  rather than links, so `~/.cargo/bin/books` stays frozen at the last install.
  After changing anything you intend to run as `books`, re-run
  `cargo install --path .`.
- **The Python converter is located relative to the source tree** the binary was
  compiled from. Moving the checkout after installing breaks `books add` while
  every other subcommand keeps working; `BOOKS_BIND` overrides the path.
- **`BOOKS_ROOT` redirects the data root.** Use it to exercise anything that
  writes — `add`, `rebuild` — against a throwaway directory rather than the real
  knowledge base.
