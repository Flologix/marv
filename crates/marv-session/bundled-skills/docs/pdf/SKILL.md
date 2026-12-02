---
name: pdf
description: Create a PDF (report, invoice, handout) with reportlab, run in the sandbox. Use when the user wants a .pdf file made; to read a PDF, use read_file instead.
---

# PDF files

Write the content as a small JSON file, then let `scripts/make_pdf.py` (in this skill's folder) lay it out. For
exact layouts (forms, invoices with fixed positions), write your own reportlab script with `reportlab.pdfgen.canvas`.

## 1. Check reportlab is there

```sh
python3 -c "import reportlab" && echo ready
```

If that fails with `No module named 'reportlab'`, install it for this session. It needs the network, so run bash
with `network: true` (the user is asked):

```sh
pip install --quiet --target "${TMPDIR:-/tmp}/pylib" reportlab
```

Then put `PYTHONPATH="${TMPDIR:-/tmp}/pylib"` in front of every `python3` that uses it. If the next command can't
find it (on macOS each command gets its own temporary folder), install and run in one command. For a lasting
setup, suggest the user install it (`pip install reportlab` in the project's virtualenv, or their system's
`python3-reportlab`).

Another way, if it's installed: write Markdown or HTML and convert it (`pandoc notes.md -o notes.pdf`, or
`libreoffice --headless --convert-to pdf report.docx` for a Word file made with the docx skill).

## 2. Describe the document

```json
{
  "title": "Invoice 2024-017",
  "page_size": "A4",
  "blocks": [
    {"heading": "Bill to", "level": 2},
    {"paragraph": "ACME Ltd, 1 Main Street"},
    {"table": [["Item", "Qty", "Price"], ["Consulting", "10 h", "1,500.00"]]},
    {"bullets": ["Payment within 30 days", "Bank: ..."]},
    {"page_break": true},
    {"paragraph": "Text with <b>bold</b> and <i>italic</i> parts."}
  ]
}
```

`page_size` is `A4` or `letter`. Paragraphs take reportlab's inline tags (`<b>`, `<i>`, `<br/>`); escape a literal
`&` as `&amp;` and `<` as `&lt;`. A table's first row is its header.

## 3. Build it

```sh
python3 <skill folder>/scripts/make_pdf.py content.json invoice.pdf
```

Check the result with `read_file invoice.pdf` (page by page).
