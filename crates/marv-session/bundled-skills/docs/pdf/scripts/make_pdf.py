#!/usr/bin/env python3
"""Build a PDF from a JSON description: make_pdf.py content.json out.pdf (see the pdf skill's SKILL.md)."""
import json
import sys

try:
    from reportlab.lib import colors
    from reportlab.lib.pagesizes import A4, letter
    from reportlab.lib.styles import getSampleStyleSheet
    from reportlab.lib.units import cm
    from reportlab.platypus import ListFlowable, ListItem, PageBreak, Paragraph, SimpleDocTemplate, Spacer, Table, TableStyle
except ImportError:
    sys.exit("reportlab isn't installed: see the pdf skill's step 1.")


def main(spec_path, out_path):
    with open(spec_path, encoding="utf-8") as f:
        spec = json.load(f)
    styles = getSampleStyleSheet()
    size = letter if str(spec.get("page_size", "A4")).lower() == "letter" else A4
    doc = SimpleDocTemplate(out_path, pagesize=size, leftMargin=2 * cm, rightMargin=2 * cm,
                            topMargin=2 * cm, bottomMargin=2 * cm, title=spec.get("title", ""))
    story = []
    if spec.get("title"):
        story.append(Paragraph(spec["title"], styles["Title"]))
    for block in spec.get("blocks", []):
        if "heading" in block:
            level = min(max(int(block.get("level", 1)), 1), 3)
            story.append(Paragraph(block["heading"], styles[f"Heading{level}"]))
        elif "paragraph" in block:
            story.append(Paragraph(block["paragraph"], styles["BodyText"]))
        elif "bullets" in block or "numbered" in block:
            items = block.get("bullets") or block.get("numbered")
            kind = "bullet" if "bullets" in block else "1"
            story.append(ListFlowable([ListItem(Paragraph(str(i), styles["BodyText"])) for i in items], bulletType=kind))
        elif "table" in block:
            rows = [[Paragraph(str(v), styles["BodyText"]) for v in row] for row in block["table"]]
            if not rows:
                continue
            table = Table(rows, repeatRows=1)
            table.setStyle(TableStyle([
                ("GRID", (0, 0), (-1, -1), 0.5, colors.grey),
                ("BACKGROUND", (0, 0), (-1, 0), colors.HexColor("#e8e8e8")),
                ("VALIGN", (0, 0), (-1, -1), "TOP"),
            ]))
            story.extend([table, Spacer(1, 0.4 * cm)])
        elif block.get("page_break"):
            story.append(PageBreak())
        else:
            sys.exit(f"Unknown block: {json.dumps(block)[:80]}")
    doc.build(story)
    print(f"Wrote {out_path}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: make_pdf.py content.json out.pdf")
    main(sys.argv[1], sys.argv[2])
