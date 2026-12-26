#!/usr/bin/env bash
# Set up books on a Mac or Linux: the knowledge base root, the search engine and the
# `books` binary. Safe to run again; every step skips what is already in place.
#
#   ./setup.sh                  everything
#   ./setup.sh --no-install     skip `cargo install` (keep the installed binary)
#   ./setup.sh --no-keepalive   skip the LaunchAgent that restarts the daemon
#                               (always skipped on Linux, which has no launchd)
#   ./setup.sh --print-plist    print the LaunchAgent it would install, and exit
#
# BOOKS_ROOT picks the root (default ~/books). PYTHON picks the interpreter for
# the engine's venv (default python3.12 on a Mac, python3 on Linux; 3.10+).

set -euo pipefail

ENGINE_VERSION="5.2.0"
LABEL="local.books"

REPO="$(cd "$(dirname "$0")" && pwd)"
ROOT="${BOOKS_ROOT:-$HOME/books}"
BOOKS_BIN="${CARGO_HOME:-$HOME/.cargo}/bin/books"
AGENT="$HOME/Library/LaunchAgents/$LABEL.plist"

install_binary=1
keepalive=1
if [ "$(uname)" = Darwin ]; then
  PYTHON="${PYTHON:-python3.12}"
  poppler_hint="brew install poppler"
  python_hint="brew install python@3.12"
  shell_rc="~/.zshrc"
else
  keepalive=0
  PYTHON="${PYTHON:-python3}"
  poppler_hint="install it with your package manager, e.g. sudo apt install poppler-utils"
  python_hint="install it with your package manager, e.g. sudo apt install python3 python3-venv"
  shell_rc="~/.bashrc"
fi
print_plist=0
for arg in "$@"; do
  case "$arg" in
    --no-install) install_binary=0 ;;
    --no-keepalive) keepalive=0 ;;
    --print-plist) print_plist=1 ;;
    -h|--help) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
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
  || fail "poppler is missing: $poppler_hint"
ok "poppler"
command -v "$PYTHON" >/dev/null \
  || fail "$PYTHON is missing: $python_hint (or set PYTHON=/path/to/python3.x, 3.10+)"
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
    *) ok "add it to your PATH: echo 'export PATH=\"$(dirname "$BOOKS_BIN"):\$PATH\"' >> $shell_rc" ;;
  esac
fi

# -------------------------------------------------------------- the keepalive
if [ "$keepalive" = 1 ]; then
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
