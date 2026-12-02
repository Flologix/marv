#!/usr/bin/env python3
"""Build a .docx from a JSON description: make_docx.py content.json out.docx (see the docx skill's SKILL.md)."""
import json
import re
import sys

try:
    import docx
    from docx.enum.text import WD_BREAK
except ImportError:
    sys.exit("python-docx isn't installed: see the docx skill's step 1.")


def add_runs(paragraph, text):
    """**bold** and *italic* inside a line."""
    for part in re.split(r"(\*\*[^*]+\*\*|\*[^*]+\*)", text):
        if part.startswith("**") and part.endswith("**") and len(part) > 4:
            paragraph.add_run(part[2:-2]).bold = True
        elif part.startswith("*") and part.endswith("*") and len(part) > 2:
            paragraph.add_run(part[1:-1]).italic = True
        elif part:
            paragraph.add_run(part)


def main(spec_path, out_path):
    with open(spec_path, encoding="utf-8") as f:
        spec = json.load(f)
    doc = docx.Document()
    if spec.get("title"):
        doc.add_heading(spec["title"], level=0)
    for block in spec.get("blocks", []):
        if "heading" in block:
            doc.add_heading(block["heading"], level=int(block.get("level", 1)))
        elif "paragraph" in block:
            add_runs(doc.add_paragraph(), block["paragraph"])
        elif "bullets" in block or "numbered" in block:
            style = "List Bullet" if "bullets" in block else "List Number"
            for item in block.get("bullets") or block.get("numbered"):
                add_runs(doc.add_paragraph(style=style), item)
        elif "table" in block:
            rows = block["table"]
            if not rows:
                continue
            table = doc.add_table(rows=len(rows), cols=max(len(r) for r in rows))
            table.style = "Table Grid"
            for i, row in enumerate(rows):
                for j, value in enumerate(row):
                    cell = table.cell(i, j)
                    cell.text = str(value)
                    if i == 0:
                        for run in cell.paragraphs[0].runs:
                            run.bold = True
        elif block.get("page_break"):
            doc.add_paragraph().add_run().add_break(WD_BREAK.PAGE)
        else:
            sys.exit(f"Unknown block: {json.dumps(block)[:80]}")
    doc.save(out_path)
    print(f"Wrote {out_path}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: make_docx.py content.json out.docx")
    main(sys.argv[1], sys.argv[2])
