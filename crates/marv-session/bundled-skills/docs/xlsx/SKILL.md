---
name: xlsx
description: Create or fill an Excel spreadsheet (.xlsx) with openpyxl, run in the sandbox. Use when the user wants a spreadsheet, a table with formulas, or data exported to Excel.
---

# Excel spreadsheets (.xlsx)

Write the sheets as a small JSON file, then let `scripts/make_xlsx.py` (in this skill's folder) build the workbook.
For charts, conditional formatting or editing an existing workbook, write your own openpyxl script.

## 1. Check openpyxl is there

```sh
python3 -c "import openpyxl" && echo ready
```

If that fails with `No module named 'openpyxl'`, install it for this session. It needs the network, so run bash
with `network: true` (the user is asked):

```sh
pip install --quiet --target "${TMPDIR:-/tmp}/pylib" openpyxl
```

Then put `PYTHONPATH="${TMPDIR:-/tmp}/pylib"` in front of every `python3` that uses it. If the next command can't
find it (on macOS each command gets its own temporary folder), install and run in one command. For a lasting
setup, suggest the user install it (`pip install openpyxl` in the project's virtualenv, or their system's
`python3-openpyxl`).

## 2. Describe the workbook

```json
{
  "sheets": [
    {
      "name": "Budget",
      "rows": [
        ["Item", "Q1", "Q2", "Total"],
        ["Rent", 1200, 1200, "=SUM(B2:C2)"],
        ["Travel", 300, 450, "=SUM(B3:C3)"]
      ],
      "number_format": {"B:D": "#,##0.00"}
    }
  ]
}
```

The first row is a bold, frozen header. A string starting with `=` is a formula; numbers stay numbers (don't quote
them). Columns are sized to fit. `number_format` maps column ranges to Excel formats.

## 3. Build it

```sh
python3 <skill folder>/scripts/make_xlsx.py sheets.json budget.xlsx
```

Check it with `read_file budget.xlsx`. A formula shows as written (`=SUM(B2:C2)`) because openpyxl doesn't
calculate; Excel and LibreOffice calculate it when the file is opened. If the user needs the values in the file, compute them in
Python and write numbers.

## Filling an existing workbook

Open it with `openpyxl.load_workbook("in.xlsx")` (not `data_only=True`, which drops formulas when saved), write the
cells and save under a new name unless the user asked to overwrite.
