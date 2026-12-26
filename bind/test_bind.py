#!/usr/bin/env python3
"""Invariants for the PDF-to-Markdown converter, checked against a real book.

These exist because the converter broke silently once. poppler 26.09.0 changed how
`pdftohtml -xml` groups spans; `bind.py` did not change at all, and every bullet
in the book quietly emptied to a bare "-". Nothing failed, nothing logged, and the
corpus was reindexed from the damaged output. It was found by accident, days later.

So these assertions are deliberately about *content that a query has to match*,
not about the code. Run after any poppler upgrade:

    python3 test_bind.py
"""
import json, os, re, subprocess, sys, tempfile, unittest
from pathlib import Path

HERE = Path(__file__).parent
PROFILE = Path.home() / "books/sources/nes-book/book.json"


def book_available():
    """Whether this machine has the one book the converter tests are written for."""
    return PROFILE.is_file() and os.path.isfile(
        os.path.expanduser(json.loads(PROFILE.read_text())["pdf"]))


def convert_once():
    """Run the converter into a temp dir and return {filename: text}."""
    prof = json.loads(PROFILE.read_text())
    tmp = tempfile.mkdtemp(prefix="bind-test-")
    prof["out"] = tmp
    spec = Path(tmp) / "profile.json"
    spec.write_text(json.dumps(prof))
    r = subprocess.run([sys.executable, str(HERE / "bind.py"), str(spec)],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise AssertionError(f"converter failed:\n{r.stdout}\n{r.stderr}")
    return {p.name: p.read_text() for p in Path(tmp).glob("*.md")}


class BindConverter(unittest.TestCase):
    # Failure messages must never carry book prose: the text is copyrighted and
    # these runs end up in logs. Assert with explicit short messages instead.
    longMessage = False
    maxDiff = 0

    @classmethod
    def setUpClass(cls):
        if not book_available():
            raise unittest.SkipTest(
                "needs the book \"Classic Game Programming on the NES\", added as nes-book")
        cls.md = convert_once()

    def test_produces_every_unit(self):
        """16 chapters + 3 appendices + front matter, plus the two indexes."""
        names = set(self.md)
        chapters = [n for n in names if re.match(r"^\d\d-", n) and n != "00-front-matter.md"]
        self.assertEqual(len(chapters), 16)
        self.assertEqual(len([n for n in names if n.startswith("appendix-")]), 3)
        self.assertIn("00-front-matter.md", names)
        self.assertIn("figures.md", names)
        self.assertIn("listings.md", names)

    def test_indexes_are_complete(self):
        def rows(text):   # data rows, excluding the header and its separator
            return sum(1 for l in text.splitlines() if l.startswith("|")) - 2
        self.assertEqual(rows(self.md["figures.md"]), 165)
        self.assertEqual(rows(self.md["listings.md"]), 196)

    def test_listings_are_fenced(self):
        """Chapter 7 holds 9 listings. pymupdf4llm finds 1; position-based tools
        cannot separate Manning's leader-line callouts from the code."""
        self.assertEqual(self.md["07-move-and-shoot.md"].count("```"), 18)

    def test_margin_callouts_stay_out_of_the_code(self):
        """The whole reason this converter exists.

        A position-based extractor returns `cmp lasttime     time has changed`,
        splicing the margin note into the instruction. That is not assemblable, and
        it is not detectable by eye in a 90,000-word corpus.
        """
        # The listing is the author's own, from the MIT-licensed companion repo
        # tony-cruise/ProgrammingGamesForTheNES.
        expected = (
            "```asm\n"
            "mainloop:\n"
            "    lda time\n"
            "    cmp lasttime\n"
            "    beq mainloop\n"
            "    sta lasttime\n"
            "    jmp mainloop\n"
            ".endproc\n"
            "```\n"
        )
        ch7 = self.md["07-move-and-shoot.md"]
        self.assertIn(expected, ch7,
                      "the mainloop listing is not byte-identical to the author's source")
        # The marker only: the callout text itself is the book's copyrighted
        # prose and does not belong in a file that gets committed.
        self.assertIn("> Annotations in the book's margin:", ch7,
                      "chapter 7 lost its lifted-out margin callouts")

    def test_headings_carry_the_printed_page(self):
        """Citations are `(p. 136)` — the printed page, not the PDF page. Every
        NES hardware claim is supposed to carry one."""
        self.assertEqual(len(re.findall(r"\(p\. \d+\)", self.md["07-move-and-shoot.md"])), 8)
        for name, text in self.md.items():
            if name == "00-front-matter.md":
                # Front matter is roman-numbered in print, so it cites the PDF page.
                self.assertTrue(re.search(r"\(PDF p\. \d+\)", text),
                                f"{name} has no page citation")
            elif re.match(r"^(\d\d|appendix)", name):
                self.assertTrue(re.search(r"\(p\. \d+\)", text),
                                f"{name} has no page citation")

    def test_bullets_keep_their_labels(self):
        """The poppler regression: bullets emptied to bare '-'."""
        for name, text in self.md.items():
            self.assertNotIn("¡", text, f"{name} leaks a raw Wingdings glyph")
            for i, line in enumerate(text.splitlines(), 1):
                self.assertNotEqual(line.strip(), "-", f"{name}:{i} is an empty bullet")
        self.assertIn("- The Nintendo Entertainment System",
                      self.md["01-lets-program-games.md"])

    def test_wrapped_words_are_rejoined(self):
        """`dedi-` / `cated` never matches a query for "dedicated". A few survive
        in table cells and across page breaks; the count must not creep back up."""
        splits = sum(1 for t in self.md.values()
                     for line in t.splitlines() if line.endswith("-"))
        self.assertLessEqual(splits, 30, "hyphenation rejoin regressed")
        # "dedi-" / "cated" is broken across a line in chapter 1. Assert on the
        # single rejoined word rather than the sentence around it: the book's
        # prose does not belong in a committed file.
        ch1 = self.md["01-lets-program-games.md"]
        self.assertIn("dedicated", ch1, "a word broken across lines was not rejoined")
        self.assertNotIn("dedi-", ch1, "a hyphenated line break survived the rejoin")

    def test_no_watermark_leaks(self):
        for name, text in self.md.items():
            self.assertNotIn("Licensed to", text, f"{name} leaks the licence watermark")


class ProfileLoading(unittest.TestCase):
    """`citation` decides whether every heading in a book says `p. 91` or
    `PDF p. 112`. Getting it wrong is silent and wrong on every chunk."""

    longMessage = False

    def load(self, profile):
        """Run load_profile over a profile, with derivation stubbed."""
        sys.path.insert(0, str(HERE))
        import bind, derive
        real = derive.derive
        derive.derive = lambda _xml: dict(
            page_offset=0, front=[1, 4], index_start=200, body_start=5,
            chapters=12, citation="pdf", segmentation="outline-unlabelled")
        try:
            tmp = tempfile.mkdtemp(prefix="bind-profile-")
            pdf = Path(tmp) / "book.pdf"
            pdf.touch()  # derivation is stubbed, so nothing reads it
            profile = dict(profile, pdf=str(pdf))
            path = Path(tmp) / "book.json"
            path.write_text(json.dumps(profile))
            bind.load_profile(str(path), xml_path="stubbed")
            return bind.CITATION
        finally:
            derive.derive = real

    # A profile carrying every required key used to skip derivation altogether,
    # so citation fell through to "printed" and put a confident, fabricated page
    # number on a book that prints none.
    HAND_WRITTEN = dict(page_offset=0, front=[1, 4], index_start=200,
                        body_start=5, chapters=12)

    def test_citation_is_measured_when_a_profile_omits_it(self):
        self.assertEqual(self.load(self.HAND_WRITTEN), "pdf",
                         "a profile with no citation did not get the measured one")

    def test_a_stated_citation_wins_over_the_measured_one(self):
        self.assertEqual(self.load(dict(self.HAND_WRITTEN, citation="printed")),
                         "printed", "a hand-set citation was overridden")


if __name__ == "__main__":
    unittest.main(verbosity=2)
