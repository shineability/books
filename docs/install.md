# Installing

`./setup.sh` does everything on this page. Read on to install by hand, to leave a part
out, or to find out where things are.

## Requirements

| | |
|---|---|
| Rust | 1.88 or later |
| Python | 3.10 or later. `setup.sh` uses 3.12 unless you set `PYTHON` |
| poppler | `brew install poppler`, for `pdftohtml` and `pdfinfo` |
| Search engine | [**knowledge-rag**](https://pypi.org/project/knowledge-rag/) 5.2.0, installed by `setup.sh` |

The converter itself needs no Python packages.

## Two folders

| | |
|---|---|
| `~/Sites/books` | this repository, the code |
| `~/books` | your data: converted books, index and models. Not in version control |

Set `BOOKS_ROOT` to use another data folder, for example to try something out without
touching your library.

## Options of setup.sh

| Option | |
|---|---|
| `--no-keepalive` | do not install the service that restarts the search engine |
| `--no-install` | keep the `books` program that is already installed |
| `--print-plist` | show the service file and stop |

> **Mac only.** The keepalive is a macOS LaunchAgent, and nothing here has been tested
> on another system. Elsewhere, run `./setup.sh --no-keepalive` and start the search
> engine with `books serve`, again after every reboot.

## By hand

Install the program, and make sure `~/.cargo/bin` is on your `PATH`:

```bash
git clone https://github.com/shineability/books-cli.git ~/Sites/books
cd ~/Sites/books
cargo install --path .
```

Install the search engine in its own Python environment, then start it:

```bash
mkdir -p ~/books/sources
python3.12 -m venv ~/books/engine
~/books/engine/bin/pip install knowledge-rag==5.2.0
books serve
```

`books` writes `~/books/config.yaml` from
[**`config.example.yaml`**](../config.example.yaml) the first time it finds none.

## Moving things

- **The repository.** `books add` looks for the converter where the program was built.
  After moving the repository, run `cargo install --path .` again or set `BOOKS_BIND`
  to its `bind` folder.
- **The search engine.** A Python environment cannot be moved. Create a new one and
  change the `python` line in `~/books/books-env`.

## Tab completion for zsh

Save the script in any folder on your `fpath`, then open a new shell:

```bash
books completions zsh > ~/.zsh/completions/_books
```

It also completes the names of your books. Run it again after an update that adds a
command.
