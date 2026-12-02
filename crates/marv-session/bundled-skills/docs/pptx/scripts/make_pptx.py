#!/usr/bin/env python3
"""Build a .pptx from a JSON description: make_pptx.py slides.json out.pptx [--template t.pptx] (see SKILL.md)."""
import json
import sys

try:
    from pptx import Presentation
    from pptx.util import Inches
except ImportError:
    sys.exit("python-pptx isn't installed: see the pptx skill's step 1.")

TITLE_LAYOUT, CONTENT_LAYOUT, TITLE_ONLY_LAYOUT = 0, 1, 5


def add_bullets(frame, items, level=0):
    for item in items:
        if isinstance(item, list):
            add_bullets(frame, item, level + 1)
            continue
        # The placeholder starts with one empty paragraph: use it for the first bullet.
        first = len(frame.paragraphs) == 1 and not frame.paragraphs[0].text
        paragraph = frame.paragraphs[0] if first else frame.add_paragraph()
        paragraph.text = str(item)
        paragraph.level = level


def main(spec_path, out_path, template=None):
    with open(spec_path, encoding="utf-8") as f:
        spec = json.load(f)
    deck = Presentation(template) if template else Presentation()
    if not template and spec.get("widescreen", True):
        deck.slide_width, deck.slide_height = Inches(13.333), Inches(7.5)
    for s in spec.get("slides", []):
        if "subtitle" in s and not s.get("bullets"):
            slide = deck.slides.add_slide(deck.slide_layouts[TITLE_LAYOUT])
            slide.shapes.title.text = s.get("title", "")
            if len(slide.placeholders) > 1:
                slide.placeholders[1].text = s["subtitle"]
        elif s.get("bullets"):
            slide = deck.slides.add_slide(deck.slide_layouts[CONTENT_LAYOUT])
            slide.shapes.title.text = s.get("title", "")
            add_bullets(slide.placeholders[1].text_frame, s["bullets"])
        else:
            slide = deck.slides.add_slide(deck.slide_layouts[TITLE_ONLY_LAYOUT])
            slide.shapes.title.text = s.get("title", "")
        if s.get("notes"):
            slide.notes_slide.notes_text_frame.text = s["notes"]
    deck.save(out_path)
    print(f"Wrote {out_path} ({len(deck.slides)} slides)")


if __name__ == "__main__":
    args = sys.argv[1:]
    template = None
    if "--template" in args:
        i = args.index("--template")
        template = args[i + 1] if i + 1 < len(args) else sys.exit("--template needs a file")
        del args[i : i + 2]
    if len(args) != 2:
        sys.exit("usage: make_pptx.py slides.json out.pptx [--template t.pptx]")
    main(args[0], args[1], template)
