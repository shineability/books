#!/usr/bin/env bash
# Set up books on a Mac: the knowledge base root, the search engine and the
# `books` binary. Safe to run again; every step skips what is already in place.
#
#   ./setup.sh                  everything
#   ./setup.sh --no-install     skip `cargo install` (keep the installed binary)
#   ./setup.sh --no-keepalive   skip the LaunchAgent that restarts the daemon
#   ./setup.sh --print-plist    print the LaunchAgent it would install, and exit
#
# BOOKS_ROOT picks the root (default ~/books). PYTHON picks the interpreter for
# the engine's venv (default python3.12).

set -euo pipefail

ENGINE_VERSION="4.8.5"
LABEL="local.books"

REPO="$(cd "$(dirname "$0")" && pwd)"
ROOT="${BOOKS_ROOT:-$HOME/books}"
PYTHON="${PYTHON:-python3.12}"
BOOKS_BIN="${CARGO_HOME:-$HOME/.cargo}/bin/books"
AGENT="$HOME/Library/LaunchAgents/$LABEL.plist"

install_binary=1
keepalive=1
print_plist=0
for arg in "$@"; do
  case "$arg" in
    --no-install) install_binary=0 ;;
    --no-keepalive) keepalive=0 ;;
    --print-plist) print_plist=1 ;;
    -h|--help) sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

say()  { printf '\033[1m==>\033[0m %s\n' "$*"; }
ok()   { printf '    %s\n' "$*"; }
fail() { printf '\033[31merror:\033[0m %s\n' "$*" >&2; exit 1; }

# The port the daemon serves on, from the root's config.yaml once it exists.
port() {
  local p=""
  [ -f "$ROOT/config.yaml" ] && p="$(awk '/^server:/{s=1;next} s&&/^[^ #]/{s=0} s&&/^ +port:/{print $2;exit}' "$ROOT/config.yaml")"
  echo "${p:-8801}"
}

render_plist() {
  sed -e "s|__PORT__|$(port)|g" \
      -e "s|__BOOKS_BIN__|$BOOKS_BIN|g" \
      -e "s|__BOOKS_ROOT__|$ROOT|g" \
      "$REPO/contrib/local.books.plist"
}

if [ "$print_plist" = 1 ]; then
  render_plist
  exit 0
fi

# ---------------------------------------------------------------- requirements
say "Checking requirements"
command -v pdftohtml >/dev/null && command -v pdfinfo >/dev/null \
  || fail "poppler is missing: brew install poppler"
ok "poppler"
command -v "$PYTHON" >/dev/null \
  || fail "$PYTHON is missing: brew install python@3.12 (or set PYTHON=/path/to/python3.x, 3.10+)"
ok "$("$PYTHON" -V)"
if [ "$install_binary" = 1 ]; then
  command -v cargo >/dev/null || fail "cargo is missing: install Rust from https://rustup.rs"
  ok "$(cargo -V)"
fi

# ------------------------------------------------------------------- the root
say "Knowledge base root: $ROOT"
mkdir -p "$ROOT/sources"

# ----------------------------------------------------------------- the engine
VENV="$ROOT/engine"
PY="$VENV/bin/python"
if [ ! -x "$PY" ]; then
  say "Creating the engine venv at $VENV"
  "$PYTHON" -m venv "$VENV"
fi
installed="$("$PY" -m pip show knowledge-rag 2>/dev/null | awk '/^Version:/{print $2}' || true)"
if [ "$installed" != "$ENGINE_VERSION" ]; then
  say "Installing knowledge-rag $ENGINE_VERSION (a few minutes)"
  "$PY" -m pip install --quiet --disable-pip-version-check "knowledge-rag==$ENGINE_VERSION"
else
  ok "knowledge-rag $ENGINE_VERSION already installed"
fi

# knowledge-rag sets PRAGMA journal_mode=WAL on Chroma's database at every start,
# and under WAL a reindex fails with "(code: 522) disk I/O error". See the README.
# The path comes from the venv, not from importing the package: an import from the
# wrong directory makes knowledge-rag create its default folders there.
say "Pinning the engine to DELETE journal mode"
server_py="$(ls "$VENV"/lib/python3.*/site-packages/mcp_server/server.py 2>/dev/null | head -n 1 || true)"
[ -n "$server_py" ] || fail "knowledge-rag's mcp_server/server.py not found under $VENV"
"$PY" -I - "$server_py" <<'PY'
import sys
path = sys.argv[1]
wal = 'conn.execute("PRAGMA journal_mode=WAL;")'
delete = 'conn.execute("PRAGMA journal_mode=DELETE;")'
# The stock log line would go on announcing WAL after the pragma stops setting it.
said = 'print("[INFO] ChromaDB SQLite: WAL mode enabled")'
says = 'print("[INFO] ChromaDB SQLite: DELETE journal mode (WAL breaks Chroma\'s pool)")'
src = open(path).read()
if wal not in src and delete in src and said not in src:
    print("    already patched")
    sys.exit(0)
if wal in src:
    if src.count(wal) != 1:
        sys.exit(f"expected exactly one WAL line in {path}, found {src.count(wal)}: "
                 "this is not the knowledge-rag version the patch was written for")
    src = src.replace(wal, delete)
src = src.replace(said, says)
if wal in src or delete not in src:
    sys.exit(f"patch did not apply to {path}")
open(path, "w").write(src)
print("    patched", path)
PY

# books reads the interpreter from here. It writes a default on its own, but that
# default assumes ~/books, so a root elsewhere needs it written out.
if [ ! -f "$ROOT/books-env" ]; then
  cat > "$ROOT/books-env" <<EOF
# books — how to launch the daemon.
# Written by setup.sh; edit freely, books only ever reads it after this.
python = $PY
module = mcp_server.server
EOF
  ok "wrote $ROOT/books-env"
fi

# ----------------------------------------------------------------- the binary
if [ "$install_binary" = 1 ]; then
  say "Installing books (cargo install, a minute or two)"
  cargo install --quiet --path "$REPO"
  ok "$BOOKS_BIN"
  case ":$PATH:" in
    *":$(dirname "$BOOKS_BIN"):"*) ;;
    *) ok "add it to your PATH: echo 'export PATH=\"$(dirname "$BOOKS_BIN"):\$PATH\"' >> ~/.zshrc" ;;
  esac
fi

# -------------------------------------------------------------- the keepalive
if [ "$keepalive" = 1 ]; then
  [ "$(uname)" = Darwin ] || fail "the keepalive is a macOS LaunchAgent; rerun with --no-keepalive"
  [ -x "$BOOKS_BIN" ] || fail "no books binary at $BOOKS_BIN for the keepalive to run"
  say "Installing the keepalive ($AGENT)"
  mkdir -p "$(dirname "$AGENT")"
  render_plist > "$AGENT"
  plutil -lint -s "$AGENT" || fail "$AGENT is not a valid plist"
  launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
  launchctl bootstrap "gui/$(id -u)" "$AGENT"
  ok "loaded; it starts the daemon now and checks it every 60 seconds"
fi

# ---------------------------------------------------------------------- done
cat <<EOF

Done. Next:

  1. Add a book (it shows what it measured and asks before writing anything):
       books add ~/path/to/book.pdf

  2. Let Claude Code search the books, once, for every project:
       claude mcp add --transport http --scope user knowledge-rag http://127.0.0.1:$(port)/mcp

  3. Check on it at any time:
       books --list
EOF
if [ "$keepalive" = 0 ]; then
  echo
  echo "No keepalive installed: start the daemon with 'books serve' (and again after a reboot)."
fi
