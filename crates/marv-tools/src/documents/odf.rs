//! OpenDocument (`.odt`, `.ods`, `.odp`): the text of `content.xml`.
//!
//! One walk serves all three: paragraphs and headings a line each, a table's rows as tab-separated cells (a
//! spreadsheet's tables are its sheets, `--- sheet Name ---`), a presentation's `draw:page`s its slides. Repeated
//! cells and rows (`number-columns-repeated`, often a million empty ones to the sheet's edge) are capped at
//! [`MAX_COLUMNS`] and [`MAX_ROWS`]. Speaker notes and comments are left out.

use super::xml::{Ev, walk};
use super::{Capped, MAX_COLUMNS, MAX_ROWS, Zip};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Text,
    Sheets,
    Slides,
}

/// The walk's output: one text, or one per sheet or slide.
struct Walker {
    mode: Mode,
    sections: Vec<Capped>,
    para: String,
    cell: String,
    row: Vec<String>,
    rows_in_table: usize,
    more_rows: bool,
    tables: usize,
    /// Inside a `text:p`/`text:h`: only there is text the document's (whitespace between elements isn't).
    paras: usize,
    skip: usize,
    repeat_cell: usize,
    repeat_row: usize,
}

impl Walker {
    fn out(&mut self) -> &mut Capped {
        if self.sections.is_empty() {
            self.sections.push(Capped::default());
        }
        self.sections.last_mut().expect("just pushed")
    }

    fn event(&mut self, ev: Ev) -> bool {
        if self.skip > 0 {
            match ev {
                Ev::Open { empty: false, .. } => self.skip += 1,
                Ev::Close(_) => self.skip -= 1,
                _ => {}
            }
            return true;
        }
        match &ev {
            Ev::Open { name, empty, .. } => match name.as_slice() {
                // Notes and comments aren't the document's own text.
                b"notes" | b"annotation" | b"tracked-changes" if !empty => self.skip = 1,
                b"page" if self.mode == Mode::Slides && !empty => self.sections.push(Capped::default()),
                b"table" if !empty => {
                    self.tables += 1;
                    if self.tables == 1 {
                        self.rows_in_table = 0;
                        self.more_rows = false;
                        if self.mode == Mode::Sheets {
                            let header = format!("--- sheet {} ---", ev.attr(b"name").unwrap_or("?"));
                            if !self.out().is_empty() {
                                self.out().push("\n");
                            }
                            self.out().line(&header);
                        }
                    }
                }
                b"table-row" => self.repeat_row = repeat(&ev, b"number-rows-repeated"),
                b"table-cell" | b"covered-table-cell" => {
                    self.repeat_cell = repeat(&ev, b"number-columns-repeated");
                    if *empty {
                        self.end_cell();
                    }
                }
                b"p" | b"h" if !empty => self.paras += 1,
                b"tab" => self.para.push('\t'),
                b"line-break" => self.para.push('\n'),
                b"s" => {
                    let n = ev.attr(b"c").and_then(|c| c.parse::<usize>().ok()).unwrap_or(1).min(100);
                    self.para.extend(std::iter::repeat_n(' ', n));
                }
                _ => {}
            },
            Ev::Close(name) => match name.as_slice() {
                b"p" | b"h" => {
                    self.paras = self.paras.saturating_sub(1);
                    let para = std::mem::take(&mut self.para);
                    if self.tables > 0 {
                        if !self.cell.is_empty() && !para.is_empty() {
                            self.cell.push(' ');
                        }
                        self.cell.push_str(&para);
                    } else if self.mode == Mode::Text || !para.trim().is_empty() {
                        self.out().line(&para);
                    }
                }
                b"table-cell" | b"covered-table-cell" => self.end_cell(),
                b"table-row" if self.tables == 1 => self.end_row(),
                b"table" => {
                    if self.tables == 1 && self.more_rows {
                        self.out().line(&format!("(More rows not shown: Marv reads the first {MAX_ROWS} rows of a sheet.)"));
                    }
                    self.tables = self.tables.saturating_sub(1);
                }
                _ => {}
            },
            Ev::Text(t) if self.paras > 0 => self.para.push_str(t),
            Ev::Text(_) => {}
        }
        !self.sections.last().is_some_and(Capped::is_full)
    }

    fn end_cell(&mut self) {
        if self.tables != 1 {
            return;
        }
        let text = std::mem::take(&mut self.cell).replace(['\t', '\n'], " ");
        let room = MAX_COLUMNS.saturating_sub(self.row.len());
        self.row.extend(std::iter::repeat_n(text, self.repeat_cell.min(room)));
    }

    fn end_row(&mut self) {
        let mut row = std::mem::take(&mut self.row);
        while row.last().is_some_and(String::is_empty) {
            row.pop();
        }
        if row.is_empty() {
            return;
        }
        let line = row.join("\t");
        for _ in 0..self.repeat_row {
            if self.rows_in_table == MAX_ROWS {
                self.more_rows = true;
                return;
            }
            self.out().line(&line);
            self.rows_in_table += 1;
        }
    }
}

fn repeat(ev: &Ev, attr: &[u8]) -> usize {
    ev.attr(attr).and_then(|n| n.parse::<usize>().ok()).unwrap_or(1).max(1)
}

fn walk_content(zip: &mut Zip, mode: Mode) -> Result<Vec<String>, String> {
    let xml = zip.required("content.xml")?;
    let mut w = Walker {
        mode,
        sections: Vec::new(),
        para: String::new(),
        cell: String::new(),
        row: Vec::new(),
        rows_in_table: 0,
        more_rows: false,
        tables: 0,
        paras: 0,
        skip: 0,
        repeat_cell: 1,
        repeat_row: 1,
    };
    walk(&xml, "content.xml", |ev| w.event(ev))?;
    Ok(w.sections.into_iter().map(Capped::finish).collect())
}

pub fn text(zip: &mut Zip) -> Result<String, String> {
    Ok(walk_content(zip, Mode::Text)?.concat())
}

pub fn sheets(zip: &mut Zip) -> Result<String, String> {
    Ok(walk_content(zip, Mode::Sheets)?.concat())
}

pub fn slides(zip: &mut Zip) -> Result<Vec<String>, String> {
    Ok(walk_content(zip, Mode::Slides)?.into_iter().map(|s| s.trim_end().to_string()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::test_zip::zip_of;

    fn content(body: &str) -> Vec<u8> {
        zip_of(&[
            ("mimetype", "x"),
            (
                "content.xml",
                &format!(
                    r#"<office:document-content xmlns:text="t" xmlns:table="tb" xmlns:draw="d" xmlns:office="o"><office:body>{body}</office:body></office:document-content>"#
                ),
            ),
        ])
    }

    #[test]
    fn reads_an_odt_with_a_table() {
        let odt = content(
            r#"<office:text><text:h>Title</text:h><text:p>One<text:tab/>two<text:s text:c="2"/>three<text:line-break/>four</text:p>
<office:annotation><text:p>a comment</text:p></office:annotation>
<table:table table:name="T"><table:table-row><table:table-cell><text:p>a</text:p></table:table-cell><table:table-cell><text:p>b</text:p></table:table-cell></table:table-row></table:table>
<text:p>end</text:p></office:text>"#,
        );
        assert_eq!(text(&mut Zip::open(&odt, "an .odt").unwrap()).unwrap(), "Title\nOne\ttwo  three\nfour\na\tb\nend\n");
    }

    #[test]
    fn reads_ods_sheets_with_repeats_capped() {
        let ods = content(
            r#"<office:spreadsheet><table:table table:name="Q1"><table:table-row table:number-rows-repeated="2"><table:table-cell table:number-columns-repeated="2"><text:p>x</text:p></table:table-cell><table:table-cell table:number-columns-repeated="16384"/></table:table-row>
<table:table-row table:number-rows-repeated="1048570"><table:table-cell table:number-columns-repeated="16384"/></table:table-row></table:table>
<table:table table:name="Q2"><table:table-row><table:table-cell><text:p>y</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet>"#,
        );
        assert_eq!(
            sheets(&mut Zip::open(&ods, "an .ods").unwrap()).unwrap(),
            "--- sheet Q1 ---\nx\tx\nx\tx\n\n--- sheet Q2 ---\ny\n"
        );
    }

    #[test]
    fn reads_odp_slides_without_notes() {
        let odp = content(
            r#"<office:presentation><draw:page><draw:frame><draw:text-box><text:p>Hello</text:p></draw:text-box></draw:frame><presentation:notes><text:p>secret notes</text:p></presentation:notes></draw:page><draw:page><text:p>Bye</text:p></draw:page></office:presentation>"#,
        );
        assert_eq!(slides(&mut Zip::open(&odp, "an .odp").unwrap()).unwrap(), ["Hello", "Bye"]);
    }
}
