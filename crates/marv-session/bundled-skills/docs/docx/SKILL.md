---
name: docx
description: Create or change a Word document (.docx) with python-docx, run in the sandbox. Use when the user wants a report, letter, memo or any Word file.
---

# Word documents (.docx)

Write the content as a small JSON file, then let `scripts/make_docx.py` (in this skill's folder) build the document.
For anything the helper doesn't cover, write your own python-docx script; the helper is a good starting point.

## 1. Check python-docx is there

```sh
python3 -c "import docx" && echo ready
```

If that fails with `No module named 'docx'`, install it for this session. It needs the network, so run bash with
`network: true` (the user is asked):

```sh
pip install --quiet --target "${TMPDIR:-/tmp}/pylib" python-docx
```

Then put `PYTHONPATH="${TMPDIR:-/tmp}/pylib"` in front of every `python3` that uses it. If the next command can't
find it (on macOS each command gets its own temporary folder), install and run in one command. For a lasting
setup, suggest the user install it on their machine (`pip install python-docx` in the project's virtualenv, or
their system's package, such as `python3-docx` or `python-docx`).

## 2. Describe the document

```json
{
  "title": "Quarterly report",
  "blocks": [
    {"heading": "Summary", "level": 1},
    {"paragraph": "Sales grew 12% over the quarter."},
    {"bullets": ["North: +18%", "South: +6%"]},
    {"numbered": ["Hire two engineers", "Open the Lyon office"]},
    {"table": [["Region", "Sales"], ["North", "1,200"], ["South", "950"]]},
    {"page_break": true},
    {"heading": "Details", "level": 2},
    {"paragraph": "Text with **bold** and *italic* parts."}
  ]
}
```

`title` is optional (a Title-styled first line). A table's first row is its header.

## 3. Build it

```sh
python3 <skill folder>/scripts/make_docx.py content.json report.docx
```

Then check the result with `read_file report.docx`: it shows the document's text.

## Changing an existing document

`read_file` shows its text. To edit it, open it with python-docx (`docx.Document("in.docx")`), change paragraphs'
runs (keep their styles) and save under a new name unless the user asked to overwrite. Tell the user what changed.
