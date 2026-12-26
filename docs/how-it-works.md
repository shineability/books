# How it works

`books` does two jobs: it converts a PDF to Markdown, and it manages the search engine
that serves the result. The searching itself is done by
[**knowledge-rag**](https://pypi.org/project/knowledge-rag/), a separate program.

```
  a PDF
    │  books add
    ▼
  ~/books/sources/<book>/*.md
    │  indexed by the daemon
    ▼
  search engine on :8801  ◄──  Claude Code
```

## One index for all books

Every book is a folder in `~/books/sources`, and the search engine reads that folder
directly. Converting a book into it is the whole of adding it.

The folder name, or slug, is also the `category` that limits a search to one book:

```
search_knowledge(query: "aggregate root", category: "ddd-in-php")
```

Claude finds the slugs through the engine's `list_categories` tool. `books catalog`
prints the same list.

There is no separate index per subject. That would need a second search engine, at about
0.7 GB of memory, for something the `category` filter already does.

`books` never reads or changes your Claude Code settings.

## Why the converter is custom

Most PDF converters are made for prose and treat code as prose. This is one chapter of
6502 assembly, converted by four tools:

| | **bind** | docling | marker | pymupdf4llm |
|---|---|---|---|---|
| code fences | **18** | 6 | 0 | 2 |
| assembly line structure | **preserved** | flattened | flattened | flattened |
| page citations | **8** | 0 | 0 | 0 |
| margin callouts kept out of code | **yes** | — | no | no |
| watermark leaks | **0** | 0 | 0 | 21 |
| time, 11 pages | **~2s** | 110s | 43s | not measured |

Flattened means that `lda time / cmp lasttime / beq mainloop` arrives as one line. In a
book that is mostly code, the lines are the content.

`bind`, the converter in this repository, measures each book's own typography: the text
column, the line spacing, the heading sizes and which fonts are monospaced. It does not
depend on font names, because those differ between publishers.

Docling is better at one thing: it keeps the labels in a figure apart from the text
around it. For a book with much prose and little code, it is the better tool.
