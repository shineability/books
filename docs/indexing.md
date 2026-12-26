# Indexing and health

The search engine runs in the background as a daemon. It watches `~/books/sources` and
indexes new and changed files by itself.

## Indexing again

| Command | Key | What it does |
|---|---|---|
| `books reindex <slug>` | | one book. The others are left alone |
| `books reindex` | `i` | every book, while search keeps working |
| `books reindex --full` | `F` | every book, into a new index that replaces the old one |
| `books rebuild` | | deletes the index and builds it again. Search is down meanwhile |

Use the first one after changing a single book. In a library of four books it took 40
seconds for 10 files, against 505 seconds for all 45.

`--full` and `rebuild` also rewrite the category and file path stored with every
passage. You need that after moving or renaming a book.

## What the screen shows

Each book in the sidebar:

| Label | |
|---|---|
| `15 files` | everything is indexed |
| `indexing` | it has new or changed files, and the daemon is working on them |
| `2 waiting` | it has new or changed files, and the daemon has not started on them |

The top bar compares two numbers. `chunks` is how many passages your books were cut
into. `bm25` is how many of them the keyword search knows. They should be equal.

| `bm25` | Meaning | What to do |
|---|---|---|
| `ok` | the numbers are equal | nothing |
| `(outdated)` | books were indexed since the last search | nothing. The next search updates it |
| `(previous run)` or `unknown` | nobody has searched since the start | nothing |
| `mismatched` | the numbers differ, and indexing does not explain it | `books restart` |
| `populated 2x` | every passage is counted twice, so keyword results are ranked wrong | `books restart` |

`books --list` shows `-` for `(outdated)`, `(previous run)` and `unknown`, and `DUPLICATED x2` for `populated 2x`.

## Problems

| Problem | What to do |
|---|---|
| Every search comes back empty, but the health is `ok` | `books restart`. The health check cannot see a broken database connection |
| `the daemon is already indexing` | wait until `indexing` is gone from the top bar |
| Reindexing fails with `(code: 522) disk I/O error` or `(code: 26) file is not a database` | the search engine is older than 4.9. Run `./setup.sh` to get 5.2.0 |
| The daemon does not start | read `~/books/daemon.log` and `~/books/keepalive.log` |

The two database errors look like a broken disk, but come from a
[**bug in knowledge-rag**](https://github.com/lyonzin/knowledge-rag/issues/200) that was
fixed in 4.9.0. Your books are not damaged.
