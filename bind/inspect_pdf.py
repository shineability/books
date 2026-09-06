#!/usr/bin/env python3
"""Report what can be measured in a PDF, as JSON, without converting it.

Exists so the orchestrator can show a derived profile and ask before writing
anything. Everything here is read-only: no markdown, no profile file.

    python3 inspect_pdf.py <book.pdf>
"""
import json, os, re, subprocess, sys, tempfile

import derive


def slugify(name):
    s = re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")
    return re.sub(r"-{2,}", "-", s)


def pdf_title(path):
    """The PDF's own title, falling back to its filename.

    Distiller and friends leave junk in this field often enough that a title
    shorter than four characters, or one that is just the filename with an
    extension, is treated as absent.
    """
    try:
        info = subprocess.run(["pdfinfo", path], capture_output=True, text=True,
                              timeout=30).stdout
        for line in info.splitlines():
            if line.startswith("Title:"):
                t = line.split(":", 1)[1].strip()
                if len(t) > 3 and not t.lower().endswith(".pdf"):
                    return t
    except (OSError, subprocess.SubprocessError):
        pass
    stem = os.path.splitext(os.path.basename(path))[0]
    return stem.replace("-", " ").replace("_", " ").title()


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: inspect_pdf.py <book.pdf>")
    pdf = os.path.expanduser(sys.argv[1])
    if not os.path.isfile(pdf):
        sys.exit(f"pdf not found: {pdf}")

    with tempfile.TemporaryDirectory() as tmp:
        xml = os.path.join(tmp, "book.xml")
        with open(xml, "wb") as fh:
            subprocess.run(["pdftohtml", "-xml", "-i", "-stdout", pdf],
                           stdout=fh, check=True, stderr=subprocess.DEVNULL)
        try:
            measured = derive.derive(xml)
        except Exception as exc:
            sys.exit(f"could not read the structure of {pdf}: {exc}")

    title = pdf_title(pdf)
    measured.update(slug=slugify(os.path.splitext(os.path.basename(pdf))[0]),
                    title=title, pdf=pdf)
    json.dump(measured, sys.stdout, indent=2)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
