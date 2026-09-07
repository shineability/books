"""Derive a bind.py profile from a PDF alone.

Everything here is measured or read from the PDF's own outline. The one thing
that is not derivable -- whether an outline entry is a chapter or an appendix --
is read from the opening page, where the printed label sits: a digit starts a
chapter, a bare letter an appendix.
"""
import re, sys, json, subprocess, collections
import xml.etree.ElementTree as ET

FRONT_RE = re.compile(r"^(foreword|preface|acknowledg|about (this|the)|introduction|contents)", re.I)
INDEX_RE = re.compile(r"^index$", re.I)
# Trailing matter that an outline of bare titles still names for what it is.
APPENDIX_RE = re.compile(r"^\s*(appendix|afterword|conclusion|epilogue|glossary|"
                         r"bibliograph|further reading|colophon|about the author|"
                         r"resources|references)", re.I)
LABEL_RE = re.compile(r"^\s*(?:chapter\s+|appendix\s*)?([0-9]{1,2}|[A-H])\b", re.I)
# An outline that labels its own entries ("Chapter 2: Creating services") settles
# the question without opening the page. An outline of bare titles does not, and
# then the printed label at the head of the opening page does.
TITLE_LABEL_RE = re.compile(r"^\s*(chapter|appendix|part)\b\s*([0-9]{1,2}|[A-H])?", re.I)


def looks_like_folio(text, top, page_height, max_digits):
    """Is this span a bare page number alone in the top or bottom margin?

    Shared with bind.py, which drops such a span from the prose; here the same
    spans are what page_offset is measured from. One predicate because a number
    bind keeps is a number this must not count, and vice versa.

    isdigit() is true for superscript footnote markers (¹²³) that int() then
    rejects, killing the whole derivation on any book that prints one in a
    margin. isdecimal() is the test that matches int().
    """
    return (text.isdecimal() and len(text) <= max_digits
            and (top < page_height * 0.12 or top > page_height * 0.85))


def pdf_to_xml(pdf, xml_path):
    """Run poppler and write XML that ElementTree will actually accept.

    pdftohtml copies PDF strings through without transcoding, so a document that
    stores, say, a filename as UTF-16 leaves a raw BOM inside a stream declared
    UTF-8. ElementTree then refuses the entire document over those two bytes --
    a 191-page book was unreadable for exactly that reason. Decode leniently and
    drop whatever did not survive: those bytes were never text to begin with.
    """
    raw = subprocess.run(["pdftohtml", "-xml", "-i", "-stdout", pdf],
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                         check=True).stdout
    # Drop only the byte runs that are not UTF-8 at all. errors="ignore" does
    # exactly that. errors="replace" plus deleting every U+FFFD looks equivalent
    # and is not: poppler emits that character itself for a glyph it cannot map,
    # and removing those changed the text of a book that had nothing wrong with
    # it. "ignore" leaves poppler's own U+FFFD alone, because it is valid UTF-8.
    with open(xml_path, "wb") as fh:
        fh.write(raw.decode("utf-8", "ignore").encode("utf-8"))


def opening_label(page):
    """The label printed at the head of an opening page: (kind, text) or None."""
    h = float(page.get("height"))
    spans = [( float(t.get("top")), "".join(t.itertext()).strip())
             for t in page.iter("text")]
    head = " ".join(s for top, s in sorted(spans) if s and top < h * 0.35)[:60]
    m = LABEL_RE.match(head)
    if not m:
        return None
    tok = m.group(1)
    return ("chapter" if tok.isdigit() else "appendix", tok)


def title_label(title):
    m = TITLE_LABEL_RE.match(title)
    if not m:
        return None
    kind = m.group(1).lower()
    return ("chapter", m.group(2) or "") if kind in ("chapter", "part") else ("appendix", m.group(2) or "")


def derive(xml_path):
    root = ET.parse(xml_path).getroot()
    pages = {int(p.get("number")): p for p in root.iter("page")}
    outline = root.find("outline")
    if outline is None or not len(outline):
        raise ValueError("this PDF carries no bookmark outline, so there is nothing "
                         "to cut it into chapters with -- write body_start, "
                         "index_start, front and chapters by hand")
    items = sorted((int(i.get("page")), (i.text or "").strip())
                   for i in outline if i.tag == "item" and i.get("page"))

    # page_offset: a short number alone in the outer margin is the folio.
    votes = collections.Counter()
    for n, p in pages.items():
        h = float(p.get("height"))
        for t in p.iter("text"):
            s = "".join(t.itertext()).strip()
            if looks_like_folio(s, float(t.get("top")), h, max_digits=3):
                votes[n - int(s)] += 1
    # Every body page prints a folio, so every page is an eligible voter. Dividing
    # by the votes actually cast instead let a book whose folios barely extract
    # score 1.00 off a single vote -- the least trustworthy derivation in the set
    # reporting as the most. Measured: a healthy book lands at 0.89-0.99, and the
    # book whose offset was plainly wrong lands at 0.00.
    offset, agree = votes.most_common(1)[0] if votes else (0, 0)
    support = round(agree / len(pages), 2) if pages else 0.0

    index_start = next((p for p, t in items if INDEX_RE.match(t)), max(pages) + 1)

    # Anything before the front matter is cover or half-title: the outline names
    # the book itself there, which is not a chapter that failed to classify.
    front_named = [p for p, t in items if FRONT_RE.match(t)]
    first_content = min(front_named) if front_named else 0
    body = [(p, t) for p, t in items
            if first_content <= p < index_start and not FRONT_RE.match(t) and p in pages]
    kinds = [(p, t, title_label(t) or opening_label(pages[p])) for p, t in body]
    chapters = [x for x in kinds if x[2] and x[2][0] == "chapter"]
    appendices = [x for x in kinds if x[2] and x[2][0] == "appendix"]
    unknown = [x for x in kinds if not x[2]]

    # S2. Nothing carried a label: not the outline entries, not the printed head
    # of any opening page. Refusing here is what kept 10 of 17 candidate books
    # out of the index entirely, for a book that is otherwise perfectly readable.
    # Take the outline at face value instead -- every body item is a chapter --
    # and give back only the trailing items whose own titles name them as
    # something else. Trailing, because bind numbers chapters by position and
    # calls everything after the count an appendix; an "afterword" sitting in
    # the middle of a book is not an appendix, it is a chapter oddly named.
    segmentation = "outline-labelled"
    if not chapters and body:
        segmentation = "outline-unlabelled"
        tail = 0
        for _p, t in reversed(body):
            if not APPENDIX_RE.match(t):
                break
            tail += 1
        cut = len(body) - tail
        kinds = [(p, t, ("chapter" if i < cut else "appendix", ""))
                 for i, (p, t) in enumerate(body)]
        chapters, appendices, unknown = kinds[:cut], kinds[cut:], []

    body_start = min(p for p, _, _ in chapters) if chapters else None
    # A book whose outline names no foreword, preface or contents still has front
    # matter -- it just never said so. Everything before the first chapter is it.
    front = ([min(front_named) if front_named else 1, body_start - 1]
             if body_start and body_start > 1 else None)

    return dict(page_offset=offset,
                offset_confidence=support, offset_votes=agree,
                # C3. Below this there is no printed folio to speak of, and an
                # offset derived from a handful of stray numerals would put a
                # confident-looking wrong page on every citation in the book.
                # Cite the PDF page instead and say so; bind already emits that
                # form for front matter, which is roman-numbered for the same
                # reason -- there is no arabic folio to use.
                citation="printed" if support >= 0.15 else "pdf",
                segmentation=segmentation,
                front=front, body_start=body_start, index_start=index_start,
                chapters=len(chapters), appendices=len(appendices),
                unlabelled=[t for _, t, _ in unknown])


if __name__ == "__main__":
    for path in sys.argv[1:]:
        print(path.split("/")[-1], json.dumps(derive(path), indent=2))
