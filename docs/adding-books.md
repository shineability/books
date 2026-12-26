# Adding books

Everything `books add` shows is measured from the PDF. A wrong measurement gives an
index that looks healthy and names the wrong page in every answer, so check the summary
before you say yes.

## What the summary means

| Line | Check |
|---|---|
| `printed p.1 at PDF page 23` | PDF page 23 is the page printed `1` |
| `92% of pages agree` | 89-99% is normal. Below 50% is reported as a concern |
| `structure` | the number of chapters matches the book |

At 0% the book prints no page numbers that can be read.

## Books with less structure

The converter falls back in steps, and `books add` says which one it used.

| The PDF has | Result |
|---|---|
| Labelled chapters | one file per chapter: `Chapter 1: Title` |
| An outline without labels | every entry is a chapter. Entries at the end named `appendix`, `glossary` and the like become appendices. Check that split |
| No outline | one file for the whole book. Set `front`, `body_start`, `index_start` and `chapters` by hand |

Page numbers fall back separately:

| Pages that agree | A result cites |
|---|---|
| 50% or more | `(p. 91)` |
| 15-50% | `(p. 91)`, reported as a concern |
| below 15% | `(PDF p. 91)`, the page of the PDF file |

To see the measurements without converting anything:

```bash
python3 ~/Sites/books/bind/inspect_pdf.py book.pdf
```

## Correcting a book

`books add` writes its measurements to `~/books/sources/<slug>/book.json`. What you set
there wins, and what you leave out is measured:

```json
{
  "slug": "object-design-style-guide",
  "title": "Object Design Style Guide",
  "pdf": "~/Documents/Books/object-design-style-guide.pdf",
  "page_offset": 22,
  "chapters": 11
}
```

Then convert the book again and rebuild the index:

```bash
python3 ~/Sites/books/bind/bind.py ~/books/sources/<slug>/book.json
books rebuild
```

### Headings that are missing or wrong

`font_roles` says what a font is used for, by `family` or `family@size`:

```json
"font_roles": {
  "AlternateGothicFSThree@72": "head1",
  "AlternateGothicFSThree@27": "head2",
  "refactoring": "drop"
}
```

The roles are `head1`, `head2`, `sidebar`, `listing`, `figure`, `table`, `code`, `note`,
`prose`, `bullet` and `drop`. Two cases that needed it:

- **A book's largest headings were missing.** With more than two heading sizes, the
  largest font is taken for a pull quote. Set it to `head1`.
- **Sentences with formulas became headings**, 169 of the 567 in one book. LaTeX sets
  formulas in larger fonts. Set `CMMI10`, `CMR10`, `CMSY10`, `CMEX10`, `MSBM10` and
  `CMMIB10` to `prose`.

## Describe a book

`books catalog --summary` shows two optional fields from `book.json`. Claude uses them
to pick the right book:

```json
"summary": "Practical habits for writing code that is easy to read.",
"keywords": ["readability", "guard clauses", "naming"]
```

## Known limits

- Labels inside a figure can end up in the text around it.
- A title that covers two lines becomes two headings.
- `figures.md` and `listings.md` list only items labelled `Figure N.N` and
  `Listing N.N`.
