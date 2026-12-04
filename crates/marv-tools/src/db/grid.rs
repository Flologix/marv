//! A query's rows as the model reads them (a capped text table) and as they're saved (CSV, every row fetched).

use std::fmt::Write as _;

/// Rows shown in the table; the rest are in the CSV.
pub const MAX_SHOWN_ROWS: usize = 50;
/// A cell's characters shown in the table; the CSV has it whole.
pub const MAX_CELL_CHARS: usize = 120;

/// A result: column names, rows (None is NULL), and whether more rows were left unread past the fetch cap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grid {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub more: bool,
}

fn cell(value: &Option<String>) -> String {
    let Some(value) = value else { return "NULL".into() };
    let one_line: String = value.chars().map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c }).collect();
    if one_line.chars().count() > MAX_CELL_CHARS {
        one_line.chars().take(MAX_CELL_CHARS - 1).collect::<String>() + "…"
    } else {
        one_line
    }
}

impl Grid {
    /// Whether the table leaves anything out (rows past [`MAX_SHOWN_ROWS`], a cut cell, rows past the fetch cap).
    pub fn cut(&self) -> bool {
        self.more
            || self.rows.len() > MAX_SHOWN_ROWS
            || self.rows.iter().flatten().flatten().any(|v| v.chars().count() > MAX_CELL_CHARS || v.contains(['\n', '\r', '\t']))
    }

    /// The first [`MAX_SHOWN_ROWS`] rows as an aligned table with a header row.
    pub fn table(&self) -> String {
        let shown: Vec<Vec<String>> = self.rows.iter().take(MAX_SHOWN_ROWS).map(|r| r.iter().map(cell).collect()).collect();
        let mut widths: Vec<usize> = self.columns.iter().map(|c| c.chars().count()).collect();
        for row in &shown {
            for (w, v) in widths.iter_mut().zip(row) {
                *w = (*w).max(v.chars().count());
            }
        }
        let line = |cells: &[String]| -> String {
            let padded: Vec<String> =
                cells.iter().zip(&widths).map(|(v, w)| format!("{v}{}", " ".repeat(w - v.chars().count()))).collect();
            padded.join(" | ").trim_end().to_string()
        };
        let mut out = line(&self.columns);
        out.push('\n');
        out.push_str(&widths.iter().map(|w| "-".repeat(*w)).collect::<Vec<_>>().join("-+-"));
        for row in &shown {
            out.push('\n');
            out.push_str(&line(row));
        }
        out
    }

    /// Every row fetched, as CSV (RFC 4180 quoting; NULL is an empty field).
    pub fn csv(&self) -> String {
        fn field(v: &str) -> String {
            if v.contains([',', '"', '\n', '\r']) { format!("\"{}\"", v.replace('"', "\"\"")) } else { v.to_string() }
        }
        let mut out = self.columns.iter().map(|c| field(c)).collect::<Vec<_>>().join(",");
        out.push('\n');
        for row in &self.rows {
            let _ = writeln!(
                out,
                "{}",
                row.iter().map(|v| v.as_deref().map(field).unwrap_or_default()).collect::<Vec<_>>().join(",")
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_aligned_and_capped_and_the_csv_is_whole() {
        let mut grid = Grid { columns: vec!["id".into(), "name".into()], ..Grid::default() };
        grid.rows.push(vec![Some("1".into()), Some("a, \"b\"\nc".into())]);
        grid.rows.push(vec![Some("22".into()), None]);
        assert_eq!(grid.table(), "id | name\n---+---------\n1  | a, \"b\" c\n22 | NULL");
        assert_eq!(grid.csv(), "id,name\n1,\"a, \"\"b\"\"\nc\"\n22,\n");
        assert!(grid.cut(), "a line break in a cell isn't shown as it is");
        for n in 0..60 {
            grid.rows.push(vec![Some(n.to_string()), Some("x".repeat(500))]);
        }
        let table = grid.table();
        assert_eq!(table.lines().count(), 2 + MAX_SHOWN_ROWS);
        assert!(table.lines().all(|l| l.chars().count() < MAX_CELL_CHARS + 10));
    }
}
