"""Derive a bind.py profile from a PDF alone.

Everything here is measured or read from the PDF's own outline. The one thing
that is not derivable -- whether an outline entry is a chapter or an appendix --
is read from the opening page, where the printed label sits: a digit starts a
chapter, a bare letter an appendix.
"""
import re, sys, json, collections
import xml.etree.ElementTree as ET

FRONT_RE = re.compile(r"^(foreword|preface|acknowledg|about (this|the)|introduction|contents)", re.I)
INDEX_RE = re.compile(r"^index$", re.I)
LABEL_RE = re.compile(r"^\s*(?:chapter\s+|appendix\s*)?([0-9]{1,2}|[A-H])\b", re.I)
# An outline that labels its own entries ("Chapter 2: Creating services") settles
# the question without opening the page. An outline of bare titles does not, and
# then the printed label at the head of the opening page does.
TITLE_LABEL_RE = re.compile(r"^\s*(chapter|appendix|part)\b\s*([0-9]{1,2}|[A-H])?", re.I)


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
    items = sorted((int(i.get("page")), (i.text or "").strip())
                   for i in root.find("outline")
                   if i.tag == "item" and i.get("page"))

    # page_offset: a short number alone in the outer margin is the folio.
    votes = collections.Counter()
    for n, p in pages.items():
        h = float(p.get("height"))
        for t in p.iter("text"):
            s = "".join(t.itertext()).strip()
            if s.isdigit() and len(s) <= 3 and (
                    float(t.get("top")) < h * 0.12 or float(t.get("top")) > h * 0.85):
                votes[n - int(s)] += 1
    offset, agree = votes.most_common(1)[0]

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

    body_start = min(p for p, _, _ in chapters) if chapters else None
    front = [min(front_named), body_start - 1] if front_named and body_start else None

    return dict(page_offset=offset,
                offset_confidence=round(agree / sum(votes.values()), 2),
                front=front, body_start=body_start, index_start=index_start,
                chapters=len(chapters), appendices=len(appendices),
                unlabelled=[t for _, t, _ in unknown])


if __name__ == "__main__":
    for path in sys.argv[1:]:
        print(path.split("/")[-1], json.dumps(derive(path), indent=2))
