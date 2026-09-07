#!/usr/bin/env python3
"""Convert a Manning book PDF into structured Markdown for local retrieval.

Uses poppler's `pdftohtml -xml`, which exposes font family/size/colour and x/y
position per text span. That lets code, prose, headings, margin callouts and
diagram labels be separated exactly instead of guessed at from a flat text dump.

This matters more than it sounds. Manning prints explanatory callouts *inside*
code listings, joined to the code by leader lines, so any converter that reads
position rather than typography splices them into the instruction stream —
`cmp lasttime` comes back as `cmp lasttime     time has changed`, which is not
valid assembly. Classifying by font is what keeps listings assemblable, and it
is also what recovers the printed page number for citations.

Usage:  python3 bind.py <book>.json
Output: the profile's `out` directory, one file per chapter plus indexes.
"""
import json, os, re, sys, unicodedata
import derive as _derive
import xml.etree.ElementTree as ET
from collections import Counter, defaultdict

HERE = os.path.dirname(os.path.abspath(__file__))

# Set from the book profile in main(); module-level so the emitter can read them.
OUT = None
DEFAULT_PDF = None
PAGE_OFFSET = 0           # book page number = pdf page - PAGE_OFFSET
FRONT_START, FRONT_END = 0, 0
INDEX_START = 0           # back-of-book index: not converted
BODY_START = 0            # first PDF page of chapter 1
CHAPTERS = 0              # outline items that are chapters; the rest are appendices
CITATION = "printed"      # "printed" folio, or "pdf" when the book prints none
CODE_NOTE = None          # optional "> Working code ..." line, may contain {nn}
CODE_NOTE_RANGE = (0, 0)

# ---------------------------------------------------------------- typography
# Nothing below matches a font by name. Manning alone changed vendors between
# printings — NewBaskervilleStd/NewBaskerville, HumanistMann521/Humanist521BT,
# ITCFranklinGothicStd-Demi/FranklinGothic-Demi — so a name table breaks on a
# reprint of the same publisher, never mind a different one. Every rule here is a
# measurement of the document that is being converted.

MONO_HINT = re.compile(r"cour|mono|consol|menlo|inconsolata|sourcecode", re.I)
DINGBAT_HINT = re.compile(r"wingding|dingbat|zapf|symbol|webding", re.I)
CAPTION_RE = re.compile(r"^(Figure|Table)\s+[\w.]+")
LISTING_LABEL_RE = re.compile(r"^Listing\s+[\w.]+")


def _luma(color):
    """Rough perceptual brightness of a #rrggbb string, 0 (black) to 255 (white)."""
    try:
        r, g, b = (int(color[i:i + 2], 16) for i in (1, 3, 5))
    except (ValueError, IndexError):
        return 0
    return 0.299 * r + 0.587 * g + 0.114 * b


class Typography:
    """A book's own typography, measured from its spans.

    `measure()` fills this in on a first pass; `classify()` then reads it. The
    overrides dict comes from the book profile and wins over every measurement,
    because a guess that is wrong on one title should be correctable without
    touching the classifier.
    """

    def __init__(self):
        self.body_fam = None
        self.body_size = 0
        self.mono = set()          # (family, size) with uniform character advance
        self.dingbat = set()       # families that draw bullet glyphs
        self.heading_sizes = []    # sizes above body size, largest first
        self.header_cut = 0        # y above which only running heads and folios live
        self.footer_cut = 10**6    # y below which only folios and watermarks live
        self.page_height = 1000
        self.body_left = None      # x of the text column, measured across the book
        self.line_pitch = 0        # modal baseline-to-baseline distance of body text
        self.overrides = {}        # "family" or "family@size" -> role

    @property
    def para_gap(self):
        """Vertical distance that separates paragraphs rather than lines.

        Books set paragraph leading at a clear multiple of line leading — this one
        measures 27 and 54, nothing between — so anything above ~1.35x the pitch is
        a break. Falls back to the old fixed value when the pitch cannot be measured.
        """
        return round(self.line_pitch * 1.35) if self.line_pitch else 26

    def role_override(self, fam, size):
        return self.overrides.get(f"{fam}@{size}") or self.overrides.get(fam)


# Running heads and folios sit in a thin strip at the very edge of the page: 3.8%
# from the top and 96.4% down in this book, against body text that starts at 7.7%.
# Keeping the strips narrow is what makes a low repeat threshold safe.
TOP_BAND, BOTTOM_BAND = 0.06, 0.94


def edge_band(top, height):
    return "top" if top < height * TOP_BAND else "bottom" if top > height * BOTTOM_BAND else None


def _norm(txt):
    """Text with digits stripped, for spotting a running header across pages."""
    return re.sub(r"\d+", "", txt).strip().lower()


def measure(raw_pages, overrides=None):
    """Derive a Typography from every span in the body of the book."""
    typo = Typography()
    typo.overrides = dict(overrides or {})
    chars = defaultdict(int)          # (fam, size, color) -> characters
    advance = defaultdict(dict)       # (fam, size) -> {text: pixel width per character}
    positions = defaultdict(list)     # (fam, size) -> y of every span
    lefts = defaultdict(Counter)      # (fam, size) -> x of every span

    for num, (height, spans) in raw_pages.items():
        typo.page_height = max(typo.page_height, height)
        for sp in spans:
            fam, size, color, txt = sp["fam"], sp["size"], sp["color"], sp["text"]
            chars[(fam, size, color)] += len(txt)
            if len(txt) > 3:
                # Keyed by the text itself: a phrase the book repeats once per
                # chapter ("This chapter covers") would otherwise contribute 16
                # identical samples, giving a proportional face zero variance and
                # a perfect monospace score.
                advance[(fam, size)][txt] = (sp["right"] - sp["left"]) / len(txt)
            positions[(fam, size)].append(sp["top"])
            lefts[(fam, size)][sp["left"]] += 1

    # Monospace: every character occupies the same width. Measured, not named —
    # `spread` comes out at 0.01 for Courier and 0.12-0.32 for everything else.
    for (fam, size), samples in advance.items():
        widths = list(samples.values())
        lengths = {len(t) for t in samples}
        # Needs varied strings AND varied lengths: only a fixed-pitch face keeps a
        # constant width per character when the characters themselves change.
        if len(widths) >= 6 and len(lengths) >= 4:
            mean = sum(widths) / len(widths)
            if mean and (max(widths) - min(widths)) / mean < 0.06:
                typo.mono.add((fam, size))
        elif MONO_HINT.search(fam):
            typo.mono.add((fam, size))
    for fam, size, _ in chars:
        if MONO_HINT.search(fam):
            typo.mono.add((fam, size))
        if DINGBAT_HINT.search(fam):
            typo.dingbat.add(fam)

    # Body text is simply whatever the book sets the most of, once code, bullets
    # and reversed-out label text are excluded.
    candidates = {k: n for k, n in chars.items()
                  if (k[0], k[1]) not in typo.mono
                  and k[0] not in typo.dingbat
                  and _luma(k[2]) < 200}
    if candidates:
        typo.body_fam, typo.body_size, _ = max(candidates, key=candidates.get)

    # A heading is set larger than the body and there is very little of it. Both
    # halves matter: front matter often sets its body in a larger face than the
    # chapters, and without the share test that whole section becomes headings.
    total = sum(chars.values()) or 1
    by_size = defaultdict(int)
    for (fam, size, _), n in chars.items():
        if (fam, size) not in typo.mono and fam not in typo.dingbat:
            by_size[size] += n
    typo.heading_sizes = sorted(
        (size for size, n in by_size.items()
         if size > typo.body_size and 20 < n < total * 0.04), reverse=True)

    # A running header, folio or licence watermark is text that recurs at the same
    # edge of many pages. Catching it by repetition rather than by a y-coordinate
    # means it keeps working on a book with different margins.
    # A running head recurs across one section, not the whole book — "Displaying the
    # game screen" covers maybe eight pages of a 320-page title. The threshold has to
    # be low enough to catch that, which is only safe because the bands are narrow.
    # The running head, folio and licence watermark are exactly the text that lies
    # outside the block the body occupies. Deriving that block from where body-face
    # spans actually start and end beats a fixed y-cutoff (which breaks on a book
    # with different margins) and beats counting repeats (which misses a running
    # head that covers only three pages of a section).
    # The text column has one left edge for the whole book. Voting it per page
    # let a page whose only other prose was bullet text at x=162 set the column
    # to 162, so every real prose line at x=171 read as an indented first line
    # and each became its own paragraph.
    body_x = lefts.get((typo.body_fam, typo.body_size))
    if body_x:
        typo.body_left = body_x.most_common(1)[0][0]

    # A paragraph break is a vertical gap, and "gap" only means anything relative to
    # the book's own leading. A fixed threshold is a threshold in someone else's
    # units: 26 was right for 15pt books setting 19-20px pitch, and read every line
    # of an 18pt book at 27px pitch as its own paragraph — the text came out one
    # sentence-fragment per line, hyphens unjoined, unsearchable. Measure instead.
    pitches = Counter()
    for _num, (_h, page_spans) in raw_pages.items():
        tops = sorted({sp["top"] for sp in page_spans
                       if (sp["fam"], sp["size"]) == (typo.body_fam, typo.body_size)})
        for a, b in zip(tops, tops[1:]):
            if 0 < b - a < 80:
                pitches[b - a] += 1
    if pitches:
        typo.line_pitch = pitches.most_common(1)[0][0]

    body_tops = sorted(t for (fam, size), tops in positions.items()
                       if (fam, size) == (typo.body_fam, typo.body_size)
                       for t in tops)
    if len(body_tops) > 500:
        # Trim 0.2% off each end for stray spans, then take the extremes. A high
        # percentile is wrong here: most pages stop short of the last line, so the
        # 98th percentile of body positions sits well above the true bottom margin
        # and starts eating the final paragraph of every full page.
        edge = max(1, len(body_tops) // 2000)
        typo.header_cut = max(0, body_tops[edge] - 8)
        # The two edges are not symmetric. Above the body block there is nothing but
        # the running head, so the cut can sit tight against it. Below it there are
        # figure captions and table bodies set in other faces, so cutting tight
        # would eat them; split the gap between the last body line and the page edge
        # instead, which still leaves the folio and watermark outside.
        body_bottom = body_tops[-edge]
        typo.footer_cut = body_bottom + (typo.page_height - body_bottom) // 2
    return typo


def classify(sp, typo):
    """Return one of: drop, head1, head2, sidebar, listing, figure, table, code, note, prose."""
    fam, size, color, txt = sp["fam"], sp["size"], sp["color"], sp["text"]

    forced = typo.role_override(fam, size)
    if forced:
        return forced

    if sp["top"] < typo.header_cut or sp["top"] > typo.footer_cut:
        return "drop"                              # running head, folio, watermark

    # A bare number alone in the top or bottom margin is a folio. The footer cut
    # has to sit low enough to keep figure captions, which on some books leaves
    # the page number inside the band -- where it gets welded into a sentence.
    if _derive.looks_like_folio(txt, sp["top"], typo.page_height, max_digits=4):
        return "drop"

    if (fam, size) in typo.mono:
        return "code"
    if fam in typo.dingbat:
        return "bullet"
    # A span that is nothing but a glyph is a list marker, whatever face drew it.
    # The dingbat test is a family test, so it cannot see a marker set in the body
    # face — Refactoring.Guru uses a section sign for its entry markers. Those read
    # as prose hanging 32px into the margin, which then captured the text column for
    # the whole page and made every real line an indented first line.
    if LONE_GLYPH.match(txt.strip()):
        return "bullet"

    # Captions and listing labels announce themselves in words. Every publisher
    # that numbers its figures writes "Figure 7.4" somewhere, whatever font it
    # picks, so the text is a better signal than the typeface.
    if LISTING_LABEL_RE.match(txt):
        return "listing"
    if CAPTION_RE.match(txt):
        return "figure"

    if _luma(color) > 200:                         # reversed out of a coloured bar
        return "table" if size < typo.body_size else "listing"

    if size in typo.heading_sizes:
        rank = typo.heading_sizes.index(size)
        if size >= typo.body_size + 4:
            return "sidebar" if rank == 0 and len(typo.heading_sizes) > 2 else "head1"
        return "head1" if rank == 0 else "head2"

    if size >= typo.body_size:
        return "prose"
    if fam == typo.body_fam:
        return "prose"                             # a smaller cut of the body face
    return "note"                                  # margin callout beside code or art


# ---------------------------------------------------------------- xml -> lines
def read_raw(xml_path):
    """Parse the XML once into untyped spans, so typography can be measured first."""
    root = ET.parse(xml_path).getroot()
    pages = {}
    # A whole-document export declares its fontspecs once, near the front, and later
    # pages carry bare `font="42"` references. Accumulating across pages rather than
    # rebuilding per page is therefore not an optimisation — a per-page dict is empty
    # for almost every page, and every span on it is silently discarded.
    fonts = {}
    for page in root.iter("page"):
        for f in page.iter("fontspec"):
            fonts[f.get("id")] = (int(f.get("size")), f.get("family").split("+")[-1], f.get("color"))
        spans = []
        for t in page.iter("text"):
            spec = fonts.get(t.get("font"))
            if not spec:
                continue
            raw = unicodedata.normalize("NFC", "".join(t.itertext())).replace("\u00a0", " ")
            txt = raw.rstrip()
            if not txt.strip():
                continue
            size, fam, color = spec
            top, left = int(t.get("top")), int(t.get("left"))
            width, height = int(t.get("width")), int(t.get("height"))
            spans.append(dict(top=top, left=left, right=left + width, size=size,
                              centre=top + height / 2, fam=fam, color=color, text=txt,
                              tail=raw != txt))
        pages[int(page.get("number"))] = (int(page.get("height")), spans)
    return pages


def load_pages(xml_path, overrides=None, watermark=None):
    raw = read_raw(xml_path)
    typo = measure(raw, overrides)
    pages = {}
    for num, (_height, spans) in raw.items():
        kept = []
        for sp in spans:
            if watermark and watermark in sp["text"]:
                continue
            kind = classify(sp, typo)
            if kind == "drop":
                continue
            sp = dict(sp); sp["kind"] = kind
            kept.append(sp)
        pages[num] = kept
    return pages, typo


def build_lines(spans):
    """Group spans into visual lines.

    A row is only a code line when Courier spans dominate its width; otherwise the
    Courier spans are inline code inside prose and get backticked. Margin callouts
    share a row with the code they annotate, so they are always split out of the
    row and returned separately rather than pasted into the listing.
    """
    rows, cur = [], []
    for s in sorted(spans, key=lambda s: (s["centre"], s["left"])):
        if cur and s["centre"] - cur[0]["centre"] > 5:
            rows.append(cur); cur = []
        cur.append(s)
    if cur:
        rows.append(cur)
    lines = []
    for band in rows:
        row = sorted(band, key=lambda s: s["left"])
        notes = [s["text"].strip() for s in row if s["kind"] == "note"]
        body = [s for s in row if s["kind"] != "note"]
        if not body:
            if notes:
                lines.append(dict(top=row[0]["top"], kind="note", text=" ".join(notes),
                                  left=row[0]["left"], notes=[]))
            continue

        code_w = sum(s["right"] - s["left"] for s in body if s["kind"] == "code")
        total_w = sum(s["right"] - s["left"] for s in body) or 1
        kinds = [s["kind"] for s in body if s["kind"] != "code"]
        if code_w / total_w > 0.55:
            kind = "code"
        elif "head1" in kinds:
            kind = "head1"
        elif "head2" in kinds:
            kind = "head2"
        elif "listing" in kinds:
            kind = "listing"
        elif "figure" in kinds:
            kind = "figure"
        elif "sidebar" in kinds:
            kind = "sidebar"
        else:
            # dict.fromkeys, not set: a row whose spans tie on count had its kind
            # decided by set iteration order, which Python randomises per process
            # for strings -- the same PDF converted to different bytes depending
            # on PYTHONHASHSEED, which made the byte-identical regression gate
            # probabilistic rather than a check. Ties now go to the leftmost span,
            # the row already being sorted by x.
            kind = max(dict.fromkeys(kinds), key=kinds.count) if kinds else "code"

        # A row whose leftmost span is the bullet glyph is a list item, whatever the
        # width vote said. Manning sets the glyph and its label on one baseline, so
        # the vote is a tie broken by set-iteration order — it decided correctly in
        # chapter bodies and wrongly in the front matter's chapter roadmap, leaving
        # 82 raw glyphs and their hyphenated line breaks unjoined.
        if kind != "code" and body[0]["kind"] == "bullet":
            kind = "bullet"

        if kind == "code":
            body = [s for s in body if s["kind"] == "code"]

        parts, prev_right, prev_tail = [], None, False
        for s in body:
            gap = None if prev_right is None else s["left"] - prev_right
            if gap is not None:
                if kind == "code":
                    parts.append(" " * max(1, round(gap / 7.3)))
                elif gap > 24:
                    parts.append("   ")         # table cell / column break
                elif gap > 2:
                    parts.append(" ")
                elif prev_tail and not s["text"][:1].isspace():
                    # poppler keeps the space that ends a word INSIDE the span when
                    # the next word changes font, so the two butt together at gap 0:
                    # 'dents elected him as ' + 'Teacher of the Year'. The rstrip in
                    # spans() drops that space and the gap test cannot see it, which
                    # invented 'asTeacher' -- a word no query will ever match.
                    parts.append(" ")
            txt = s["text"]
            if kind != "code" and s["kind"] == "code":
                txt = "`" + txt.strip() + "`"
                if parts and not parts[-1].endswith((" ", "(", "[")):
                    parts.append(" ")
            elif kind != "code" and parts and parts[-1].endswith("`") \
                    and not txt.startswith((" ", ".", ",", ")", "]", ";", ":")):
                parts.append(" ")
            parts.append(txt)
            prev_right = s["right"]
            prev_tail = s.get("tail", False)
        text = "".join(parts).rstrip()
        lines.append(dict(top=body[0]["top"], kind=kind, text=text,
                          left=body[0]["left"], notes=notes,
                          face=(body[0]["fam"], body[0]["size"])))
    return lines


# ---------------------------------------------------------------- markdown
# Wingdings2 renders its bullet as U+00A1; other Manning titles use U+2022 or the
# private-use glyphs, so strip any run of them from the head of a bullet label.
# The class is shared so that a new publisher's glyph is one edit, not two.
GLYPH_CHARS = r"\u00a7\u00a1\u2022\u25aa\u25cf\u25a0\u2023\u2043\ue000-\uf8ff"
BULLET_GLYPHS = re.compile(rf"^[{GLYPH_CHARS}\s]+")

# A whole span that is one of these and nothing else. Kept separate from the strip
# pattern above, which removes a leading run from a label that follows it.
LONE_GLYPH = re.compile(rf"^[{GLYPH_CHARS}]$")
# A numbered list item's marker hangs into the margin, left of the text column.
LIST_MARKER = re.compile(r"^\d{1,2}[.)]\s")

OUTLINE_LABEL_RE = re.compile(r"^\s*(?:chapter|appendix|part)\s*[\w.]*\s*[:.\u2014-]?\s*", re.I)
SECT_RE = re.compile(r"^(\d+\.\d+(?:\.\d+)?)\s+(.*)$")
LISTING_RE = re.compile(r"^Listing\s+([\w.]+)\s+(.*)$")
FIGURE_RE = re.compile(r"^(Figure|Table)\s+([\w.]+)\s+(.*)$")


LANGUAGE_MARKS = (
    ("asm",    re.compile(r"^\s*(?:lda|sta|ldx|ldy|stx|sty|jsr|jmp|bne|beq|inx|iny|dex|dey|"
                          r"cmp|adc|sbc|asl|lsr|rol|ror|pha|pla|sei|cld|rts|rti)\b|"
                          r"^\s*\.(?:proc|endproc|byte|word|segment|macro|endmacro|res|include)\b|"
                          r"#\$[0-9a-fA-F]", re.I)),
    ("php",    re.compile(r"<\?php|^\s*(?:public|private|protected)\s+function\b|\$this->|"
                          r"^\s*namespace\s|^\s*use\s+\w+\\")),
    ("java",   re.compile(r"^\s*(?:public|private)\s+(?:static\s+)?(?:final\s+)?[A-Z]\w*\s+\w+\(|"
                          r"^\s*import\s+(?:java|javax)\.")),
    ("python", re.compile(r"^\s*def\s+\w+\(|^\s*from\s+\w+\s+import\b|^\s*self\.")),
    ("js",     re.compile(r"^\s*(?:const|let)\s+\w+\s*=|=>\s*[{(]|^\s*export\s+(?:default|const)\b")),
)


def guess_language(lines):
    """Best guess at a fenced block's language, or "" when nothing wins.

    A bare fence is never wrong; a confidently wrong tag is. So a language has to
    be named by at least two lines, and beat every other candidate outright.
    """
    votes = Counter()
    for line in lines:
        for name, pattern in LANGUAGE_MARKS:
            if pattern.search(line):
                votes[name] += 1
    if not votes:
        return ""
    (best, n), = votes.most_common(1)
    if n < 2 or list(votes.values()).count(n) > 1:
        return ""
    return best


class Emitter:
    def __init__(self):
        self.out, self.para, self.code, self.notes = [], [], [], []
        self.code_origin = None
        self.figures, self.listings = [], []

    def flush_para(self):
        if not self.para:
            return
        text = ""
        for ln in self.para:
            if not text:
                text = ln
            elif text.endswith("-") and ln[:1].islower():
                text = text[:-1] + ln
            else:
                text += " " + ln
        self.out.append(re.sub(r"\s+", " ", text).strip())
        self.out.append("")
        self.para = []

    def flush_code(self):
        if self.code:
            body = "\n".join(self.code).rstrip()
            self.out += ["```" + guess_language(self.code), body, "```", ""]
            self.code, self.code_origin = [], None
        if self.notes:
            merged = " · ".join(n for n in self.notes if n)
            self.out += [f"> Annotations in the book's margin: {merged}", ""]
            self.notes = []

    def flush(self):
        self.flush_code()
        self.flush_para()

    def heading(self, level, text, book_page):
        self.flush()
        self.out.append(f"{'#' * level} {text} ({book_page})")
        self.out.append("")

    def add(self, kind, text, page, book_page, notes=()):
        if kind == "code":
            self.flush_para()
            self.code.append(text)
            self.notes += [n for n in notes if n]
            return
        if kind == "note":
            if self.code or self.notes:
                self.notes.append(text.strip())
                return
            kind = "prose"
        self.flush_code()

        if kind in ("head1", "head2"):
            m = SECT_RE.match(text)
            label = f"{m.group(1)} {m.group(2)}" if m else text
            self.heading(2 if kind == "head1" else 3, label, book_page)
            return
        if kind == "sidebar":
            self.flush_para()
            self.out += [f"**{text}**", ""]
            return
        if kind == "listing":
            m = LISTING_RE.match(text)
            self.flush_para()
            if m:
                self.listings.append((m.group(1), m.group(2).strip(), book_page, page))
                self.out += [f"**Listing {m.group(1)}** {m.group(2).strip()}", ""]
            else:
                self.out += [f"**{text}**", ""]
            return
        if kind == "figure":
            m = FIGURE_RE.match(text)
            self.flush_para()
            if m:
                self.figures.append((m.group(1), m.group(2), m.group(3).strip(), book_page, page))
                self.out += [f"*{m.group(1)} {m.group(2)}: {m.group(3).strip()} "
                             f"— not reproduced here; render PDF page {page} to view.*", ""]
            else:
                self.out += [f"*{text}*", ""]
            return
        if kind == "table":
            self.para.append(text)
            return
        if kind == "bullet":
            # The Wingdings glyph and its label may arrive as one span-row or as
            # two, depending on how poppler groups them — that grouping changed in
            # 26.09.0 and silently emptied every bullet in the book. Handle both:
            # take the label from this row if it carries one, otherwise leave the
            # marker open for the next prose row to fill.
            self.flush_para()
            label = BULLET_GLYPHS.sub("", text).strip()
            self.para.append("- " + label if label else "- ")
            return
        # prose
        if self.para and self.para[-1] == "- ":
            self.para[-1] = "- " + text
        else:
            self.para.append(text)


def _same_title(text, title):
    """True when a heading just repeats the chapter title the outline already gave."""
    strip = lambda t: re.sub(r"[^a-z0-9]+", "", t.lower())
    head, chap = strip(text), strip(title)
    return bool(head) and (head == chap or (len(head) > 8 and chap.endswith(head)))


def convert(pages, first, last, title, subtitle_lines, body_face, para_gap):
    e = Emitter()
    e.out += [f"# {title}", ""] + subtitle_lines + [""]
    prev_bottom = None
    bullet_left = None
    for p in range(first, last + 1):
        lines = build_lines(pages.get(p, []))
        # Only the body face votes on where the text column starts. A page whose
        # other prose is a bullet label in a different face at x=162 would
        # otherwise set the column there, and every real prose line at x=171
        # would read as an indented first line and start its own paragraph.
        # A numbered list item hangs its marker left of the column, and one such
        # line drags the minimum out from under every real line on the page: at
        # x=51 against a column at x=85, all 22 lines read as indented first lines
        # and the page came out one fragment per line, hyphens unjoined. Markers
        # do not vote. Excluding them cannot change a page that has no list, which
        # is why this is narrower than voting the column by mode — that merged
        # paragraphs in a book whose indents happened to outnumber its flush lines.
        prose_lefts = [l["left"] for l in lines
                       if l["kind"] == "prose" and l.get("face") == body_face
                       and not LIST_MARKER.match(l["text"])]
        body_left = min(prose_lefts) if prose_lefts else None
        n = p - PAGE_OFFSET
        # Front matter is roman-numbered, so it has no arabic folio to cite; a book
        # that prints no folio at all is in that position on every page.
        book_page = f"p. {n}" if n >= 1 and CITATION == "printed" else f"PDF p. {p}"
        for ln in lines:
            # paragraph break on a vertical gap or an indented first line
            if ln["kind"] == "prose" and e.para:
                # A wrapped bullet's continuation lines sit at their own indent, so
                # the indent test would split them off — and a word broken across
                # that split stays hyphenated, which no query will ever match.
                # Inside an open bullet, only a real vertical gap ends it.
                in_bullet = e.para[0].startswith("- ")
                gap = ln["top"] - prev_bottom if prev_bottom is not None else 0
                if in_bullet:
                    # A page break resets the vertical gap to nothing, so a list
                    # that ends at the foot of a page never closed and swallowed
                    # every paragraph after it. Horizontally it is unambiguous:
                    # continuation lines hang at the bullet's own indent, and the
                    # paragraph that follows returns to the text column.
                    if bullet_left is not None and ln["left"] < bullet_left - 4:
                        e.flush_para()
                    elif gap > para_gap:
                        e.flush_para()
                elif gap > para_gap or (body_left is not None
                                        and ln["left"] > body_left + 6):
                    e.flush_para()
            if ln["kind"] in ("head1", "head2") and _same_title(ln["text"], title):
                continue
            if ln["kind"] == "bullet":
                bullet_left = ln["left"]
            elif ln["kind"] != "prose":
                bullet_left = None
            e.add(ln["kind"], ln["text"], p, book_page, ln.get("notes", ()))
            prev_bottom = ln["top"]
        prev_bottom = None      # page break never continues a line
    e.flush()
    body = "\n".join(e.out)
    body = re.sub(r"\n{3,}", "\n\n", body).strip() + "\n"
    return body, e.figures, e.listings


def slug(s):
    s = s.lower().replace("’", "").replace("'", "")
    s = re.sub(r"[^a-z0-9]+", "-", s).strip("-")
    return s


# Everything load_profile measures rather than demands. `citation` and
# `segmentation` are in this list rather than read through a fallback of their own,
# which is a distinction that cost a book: a profile carrying the other five keys
# skipped derivation entirely, so `citation` fell through to "printed" and stamped
# a confident, fabricated `p. N` on every chunk of a book that prints no page
# numbers at all. One list means a key cannot be measured-but-not-promoted again.
DERIVED_KEYS = ("page_offset", "front", "index_start", "body_start", "chapters",
                "citation", "segmentation")
# The subset without which there is nothing to convert. The rest have defaults.
REQUIRED_KEYS = ("page_offset", "front", "index_start", "body_start", "chapters")


def load_profile(path, xml_path=None):
    """Read a per-book profile and install it as module state.

    The engine measures each book's own typography, so a profile carries only what
    cannot be measured: where the body starts, how the printed page number relates
    to the PDF page, and how many outline items are chapters rather than appendices.
    """
    global OUT, DEFAULT_PDF, PAGE_OFFSET, FRONT_START, FRONT_END
    global INDEX_START, BODY_START, CHAPTERS, CODE_NOTE, CODE_NOTE_RANGE, CITATION
    with open(path) as fh:
        prof = json.load(fh)
    DEFAULT_PDF = os.path.expanduser(prof["pdf"])
    # The profile lives beside the markdown it describes, so its own directory is
    # the output directory unless a book says otherwise.
    OUT = os.path.expanduser(prof["out"]) if "out" in prof else os.path.dirname(os.path.abspath(path))
    if xml_path and any(k not in prof for k in DERIVED_KEYS):
        measured = _derive.derive(xml_path)
        for key in DERIVED_KEYS:
            if key not in prof and measured.get(key) is not None:
                prof[key] = measured[key]
        prof.setdefault("_derived", measured)
    missing = [k for k in REQUIRED_KEYS if k not in prof]
    if missing:
        sys.exit("profile is missing fields that could not be measured: "
                 + ", ".join(missing))
    PAGE_OFFSET = prof["page_offset"]
    FRONT_START, FRONT_END = prof["front"]
    INDEX_START = prof["index_start"]
    BODY_START = prof["body_start"]
    CHAPTERS = prof["chapters"]
    # A book with no printed folio cites its PDF page, and says which it is.
    # `citation` is promoted like every other measured key, so by here it is present
    # whenever anything was measured; the default only covers a profile written
    # entirely by hand.
    CITATION = prof.get("citation", "printed")
    CODE_NOTE = prof.get("code_note")
    CODE_NOTE_RANGE = tuple(prof.get("code_note_range", (0, 0)))
    if not os.path.isfile(DEFAULT_PDF):
        sys.exit(f"pdf not found: {DEFAULT_PDF}")
    return prof


def main():
    if len(sys.argv) < 2:
        sys.exit("usage: bind.py <book>.json")
    with open(sys.argv[1]) as fh:
        raw = json.load(fh)
    pdf = os.path.expanduser(raw["pdf"])
    if not os.path.isfile(pdf):
        sys.exit(f"pdf not found: {pdf}")
    out = os.path.expanduser(raw["out"]) if "out" in raw \
        else os.path.dirname(os.path.abspath(sys.argv[1]))
    os.makedirs(out, exist_ok=True)
    xml_path = os.path.join(out, "_book.xml")
    print(f"[1/4] pdftohtml -xml  {pdf}")
    _derive.pdf_to_xml(pdf, xml_path)
    prof = load_profile(sys.argv[1], xml_path)

    print("[2/4] measuring typography and parsing spans")
    pages, typo = load_pages(xml_path, prof.get("font_roles"), prof.get("watermark"))
    print(f"       body {typo.body_fam} @{typo.body_size}  "
          f"headings {typo.heading_sizes}  mono {len(typo.mono)}  "
          f"dingbat {sorted(typo.dingbat)}  body band {typo.header_cut}-{typo.footer_cut}\n"
          f"       line pitch {typo.line_pitch} -> paragraph gap > {typo.para_gap}")

    # chapter boundaries from the PDF's own bookmark outline, where there is one
    root = ET.parse(xml_path).getroot()
    tops = []
    for ch in (root.find("outline") or ()):
        if ch.tag == "item" and ch.get("page"):
            tops.append((int(ch.get("page")), (ch.text or "").strip()))
    tops = sorted(t for t in tops if t[0] >= BODY_START and t[0] < INDEX_START)

    # A PDF with no outline has nothing to cut it into chapters with, so it
    # converts as a single unit spanning whatever range the profile gives. That
    # unit must not be called front matter: the name is emitted as the file's
    # own `# ` heading, so every chunk in the book would carry a false one.
    if tops:
        units = [("00-front-matter", "Front matter: foreword, preface, about this book",
                  FRONT_START, FRONT_END)]
    else:
        title = prof.get("title") or prof["slug"]
        units = [("01-" + slug(title), title, FRONT_START, FRONT_END)]
    for i, (page, title) in enumerate(tops):
        end = tops[i + 1][0] - 1 if i + 1 < len(tops) else INDEX_START - 1
        # Some books' bookmark outlines carry a bare title ("Move and shoot"),
        # others already carry the label ("Chapter 2: Creating services"). Strip
        # any label the outline supplies so exactly one is emitted.
        bare = OUTLINE_LABEL_RE.sub("", title).strip() or title
        if i < CHAPTERS:
            name = f"{i+1:02d}-{slug(bare)}"
            heading = f"Chapter {i+1}: {bare}"
        else:
            letter = "ABCDEFGH"[i - CHAPTERS]
            name = f"appendix-{letter.lower()}-{slug(bare)}"
            heading = f"Appendix {letter}: {bare}"
        units.append((name, heading, page, end))

    print("[3/4] writing markdown")
    all_figs, all_lists = [], []
    for name, heading, first, last in units:
        meta = [(f"> Book pages {first - PAGE_OFFSET}-{last - PAGE_OFFSET} "
                 f"(PDF pages {first}-{last})." if first > PAGE_OFFSET else
                 f"> Front matter, PDF pages {first}-{last}."),
                "> Figures are not reproduced: render the named PDF page to see one."]
        n = re.match(r"^(\d\d)-", name)
        if CODE_NOTE and n and CODE_NOTE_RANGE[0] <= int(n.group(1)) <= CODE_NOTE_RANGE[1]:
            meta.append(CODE_NOTE.format(nn=n.group(1)))
        body, figs, lists = convert(pages, first, last, heading, meta,
                                    (typo.body_fam, typo.body_size), typo.para_gap)
        with open(os.path.join(OUT, name + ".md"), "w") as fh:
            fh.write(body)
        all_figs += figs
        all_lists += lists
        print(f"       {name}.md  {len(body.split()):>6} words")

    print("[4/4] writing indexes")
    with open(os.path.join(OUT, "figures.md"), "w") as fh:
        fh.write("# Figure and table index\n\n"
                 "Figures are drawn as vector art and are not reproduced in the Markdown.\n"
                 "To view one, render its PDF page:\n\n"
                 "```bash\npdftoppm -f <pdf_page> -l <pdf_page> -r 150 -png \\\n"
                 f"  {DEFAULT_PDF} /tmp/fig\n```\n\n"
                 "| Kind | Number | Caption | Book page | PDF page |\n|---|---|---|---|---|\n")
        for kind, num, cap, bp, pp in all_figs:
            fh.write(f"| {kind} | {num} | {cap} | {bp} | {pp} |\n")
    with open(os.path.join(OUT, "listings.md"), "w") as fh:
        fh.write("# Listing index\n\n"
                 "The Markdown copy of a listing is for reading.\n\n"
                 "| Listing | Description | Book page | PDF page |\n|---|---|---|---|\n")
        for num, desc, bp, pp in all_lists:
            fh.write(f"| {num} | {desc} | {bp} | {pp} |\n")
    os.remove(xml_path)
    print(f"\ndone: {len(units)} files, {len(all_figs)} figures, {len(all_lists)} listings")


if __name__ == "__main__":
    main()
