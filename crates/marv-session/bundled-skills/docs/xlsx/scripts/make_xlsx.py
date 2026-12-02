#!/usr/bin/env python3
"""Build an .xlsx from a JSON description: make_xlsx.py sheets.json out.xlsx (see the xlsx skill's SKILL.md)."""
import json
import sys

try:
    import openpyxl
    from openpyxl.styles import Font
    from openpyxl.utils import column_index_from_string, get_column_letter
except ImportError:
    sys.exit("openpyxl isn't installed: see the xlsx skill's step 1.")


def columns(spec):
    """'B:D' or 'C' -> the column numbers it covers."""
    first, _, last = spec.partition(":")
    start = column_index_from_string(first.strip())
    end = column_index_from_string((last or first).strip())
    return range(start, end + 1)


def main(spec_path, out_path):
    with open(spec_path, encoding="utf-8") as f:
        spec = json.load(f)
    book = openpyxl.Workbook()
    book.remove(book.active)
    for sheet_spec in spec.get("sheets", []):
        sheet = book.create_sheet(str(sheet_spec.get("name", "Sheet"))[:31])
        rows = sheet_spec.get("rows", [])
        for row in rows:
            sheet.append(row)
        if rows:
            for cell in sheet[1]:
                cell.font = Font(bold=True)
            sheet.freeze_panes = "A2"
        for col_range, fmt in sheet_spec.get("number_format", {}).items():
            for col in columns(col_range):
                for (cell,) in sheet.iter_rows(min_row=2, min_col=col, max_col=col):
                    cell.number_format = fmt
        widths = {}
        for row in rows:
            for i, value in enumerate(row, start=1):
                widths[i] = max(widths.get(i, 0), len(str(value)) if value is not None else 0)
        for i, width in widths.items():
            sheet.column_dimensions[get_column_letter(i)].width = min(max(width + 2, 8), 60)
    if not book.sheetnames:
        book.create_sheet("Sheet1")
    book.save(out_path)
    print(f"Wrote {out_path}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: make_xlsx.py sheets.json out.xlsx")
    main(sys.argv[1], sys.argv[2])
