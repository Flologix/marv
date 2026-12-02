---
name: pptx
description: Create a PowerPoint deck (.pptx) with python-pptx, run in the sandbox. Use when the user wants slides or a presentation file.
---

# PowerPoint decks (.pptx)

Write the slides as a small JSON file, then let `scripts/make_pptx.py` (in this skill's folder) build the deck. For
custom layouts, images or charts, write your own python-pptx script starting from the helper.

## 1. Check python-pptx is there

```sh
python3 -c "import pptx" && echo ready
```

If that fails with `No module named 'pptx'`, install it for this session. It needs the network, so run bash with
`network: true` (the user is asked):

```sh
pip install --quiet --target "${TMPDIR:-/tmp}/pylib" python-pptx
```

Then put `PYTHONPATH="${TMPDIR:-/tmp}/pylib"` in front of every `python3` that uses it. If the next command can't
find it (on macOS each command gets its own temporary folder), install and run in one command. For a lasting
setup, suggest the user install it (`pip install python-pptx` in the project's virtualenv).

## 2. Describe the slides

```json
{
  "widescreen": true,
  "slides": [
    {"title": "Q3 review", "subtitle": "Sales team, October"},
    {"title": "Highlights", "bullets": ["Revenue +12%", ["North +18%", "South +6%"], "Two new hires"],
     "notes": "Start with the North numbers."},
    {"title": "Next steps", "bullets": ["Open the Lyon office", "Hire two engineers"]}
  ]
}
```

A slide with a `subtitle` and no bullets is a title slide. A list inside `bullets` is one level deeper. `notes`
become speaker notes. Keep it to about six bullets a slide, a few words each.

## 3. Build it

```sh
python3 <skill folder>/scripts/make_pptx.py slides.json deck.pptx
```

Check it with `read_file deck.pptx` (slide by slide; `pages: "2-3"` picks slides).

## Using the user's template

If the user has a branded `.pptx`, pass it with `--template theirs.pptx`: the deck uses its layouts and theme.
