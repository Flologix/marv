//! Office Open XML (`.docx`, `.xlsx`, `.pptx`): their text, read from the zip's XML parts.
//!
//! - `.docx`: `word/document.xml`'s paragraphs, one per line, headings as `#`/`##` and list items as `- ` (the
//!   structure a model needs to summarize or rewrite it); a table's rows as tab-separated cells. Headers, footers,
//!   footnotes and comments aren't read.
//! - `.xlsx`: each sheet (workbook order, by name) as `--- sheet Name ---`, then `row: cell<TAB>cell`, blank rows left
//!   out, at most [`MAX_ROWS`] rows and [`MAX_COLUMNS`] columns a sheet. Values as stored: shared strings resolved,
//!   formulas show their last value (`=SUM(B2:C2)` when the file has none: openpyxl writes none), dates stay serial
//!   numbers.
//! - `.pptx`: each slide's text (presentation order), a paragraph per line. Speaker notes aren't read.

use std::collections::HashMap;

use super::xml::{Ev, walk};
use super::{Capped, MAX_COLUMNS, MAX_ROWS, Zip};

/// A part's relationships (`_rels/x.xml.rels`): id → the target's path inside the zip, resolved against `base`
/// (the part's folder, e.g. `xl/`).
fn relationships(zip: &mut Zip, rels: &str, base: &str) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    let Some(xml) = zip.text(rels)? else { return Ok(map) };
    walk(&xml, rels, |ev| {
        if let (Some(id), Some(target)) = (ev.attr(b"Id"), ev.attr(b"Target")) {
            let path = match target.strip_prefix('/') {
                Some(absolute) => absolute.to_string(),
                None => format!("{base}{target}"),
            };
            map.insert(id.to_string(), normalize(&path));
        }
        true
    })?;
    Ok(map)
}

/// `ppt/slides/../media/x` → `ppt/media/x`.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

pub fn docx_text(zip: &mut Zip) -> Result<String, String> {
    let xml = zip.required("word/document.xml")?;
    let mut out = Capped::default();
    let (mut para, mut cell) = (String::new(), String::new());
    let mut row: Vec<String> = Vec::new();
    let (mut in_text, mut in_tab_stops, mut tables) = (false, false, 0usize);
    // The paragraph's prefix from its properties: `# ` for a heading, `- ` for a list item.
    let mut prefix = String::new();
    walk(&xml, "word/document.xml", |ev| {
        if let Ev::Open { name, .. } = &ev {
            match name.as_slice() {
                b"pStyle" => {
                    let style = ev.attr(b"val").unwrap_or("").to_ascii_lowercase();
                    let level = style.strip_prefix("heading").and_then(|n| n.trim().parse::<usize>().ok());
                    if let Some(level) = level.filter(|l| (1..=6).contains(l)) {
                        prefix = format!("{} ", "#".repeat(level));
                    } else if style == "title" {
                        prefix = "# ".into();
                    } else if style.starts_with("list") {
                        prefix = "- ".into();
                    }
                }
                b"numPr" if prefix.is_empty() => prefix = "- ".into(),
                _ => {}
            }
        }
        match ev {
            Ev::Open { name, empty, .. } => match name.as_slice() {
                b"t" if !empty => in_text = true,
                // `<w:tabs>` in paragraph properties lists tab stops; only a run's `<w:tab/>` is a tab.
                b"tabs" if !empty => in_tab_stops = true,
                b"tab" if !in_tab_stops => para.push('\t'),
                b"br" | b"cr" => para.push('\n'),
                b"tbl" => tables += 1,
                _ => {}
            },
            Ev::Close(name) => match name.as_slice() {
                b"t" => in_text = false,
                b"tabs" => in_tab_stops = false,
                b"p" if tables > 0 => {
                    prefix.clear();
                    if !cell.is_empty() && !para.is_empty() {
                        cell.push(' ');
                    }
                    cell.push_str(&std::mem::take(&mut para));
                }
                b"p" => {
                    let para = std::mem::take(&mut para);
                    let prefix = std::mem::take(&mut prefix);
                    out.line(&if para.is_empty() { para } else { format!("{prefix}{para}") });
                }
                // A nested table's cells stay in the outer cell's text.
                b"tc" if tables == 1 => row.push(std::mem::take(&mut cell).replace(['\t', '\n'], " ")),
                b"tr" if tables == 1 => out.line(&std::mem::take(&mut row).join("\t")),
                b"tbl" => tables = tables.saturating_sub(1),
                _ => {}
            },
            Ev::Text(t) if in_text => para.push_str(&t),
            Ev::Text(_) => {}
        }
        !out.is_full()
    })?;
    Ok(out.finish())
}

/// `C12` → column 2 (0-based); `None` for a reference without letters.
fn column_of(reference: &str) -> Option<usize> {
    let letters: Vec<u8> = reference.bytes().take_while(u8::is_ascii_alphabetic).collect();
    if letters.is_empty() || letters.len() > 3 {
        return None;
    }
    Some(letters.iter().fold(0usize, |n, b| n * 26 + (b.to_ascii_uppercase() - b'A' + 1) as usize) - 1)
}

fn shared_strings(zip: &mut Zip) -> Result<Vec<String>, String> {
    let mut strings = Vec::new();
    let Some(xml) = zip.text("xl/sharedStrings.xml")? else { return Ok(strings) };
    let (mut current, mut in_text, mut in_phonetic) = (String::new(), false, false);
    walk(&xml, "xl/sharedStrings.xml", |ev| {
        match ev {
            Ev::Open { name, empty: false, .. } if name == b"t" => in_text = true,
            Ev::Open { name, empty: false, .. } if name == b"rPh" => in_phonetic = true,
            Ev::Close(name) if name == b"t" => in_text = false,
            Ev::Close(name) if name == b"rPh" => in_phonetic = false,
            Ev::Close(name) if name == b"si" => strings.push(std::mem::take(&mut current)),
            Ev::Text(t) if in_text && !in_phonetic => current.push_str(&t),
            _ => {}
        }
        true
    })?;
    Ok(strings)
}

pub fn xlsx_text(zip: &mut Zip) -> Result<String, String> {
    let workbook = zip.required("xl/workbook.xml")?;
    let rels = relationships(zip, "xl/_rels/workbook.xml.rels", "xl/")?;
    let mut sheets: Vec<(String, String)> = Vec::new();
    walk(&workbook, "xl/workbook.xml", |ev| {
        if let Ev::Open { name, .. } = &ev
            && name == b"sheet"
            && let (Some(sheet), Some(path)) = (ev.attr(b"name"), ev.relationship().and_then(|id| rels.get(id)))
        {
            sheets.push((sheet.to_string(), path.clone()));
        }
        true
    })?;
    let strings = shared_strings(zip)?;
    let mut out = Capped::default();
    for (i, (name, path)) in sheets.iter().enumerate() {
        if i > 0 {
            out.push("\n");
        }
        out.line(&format!("--- sheet {name} ---"));
        let Some(xml) = zip.text(path)? else {
            out.line("(this sheet's data is missing from the file)");
            continue;
        };
        sheet_rows(&xml, path, &strings, &mut out)?;
        if out.is_full() {
            break;
        }
    }
    if sheets.is_empty() {
        out.line("(no sheets)");
    }
    Ok(out.finish())
}

fn sheet_rows(xml: &str, part: &str, strings: &[String], out: &mut Capped) -> Result<(), String> {
    let mut cells: Vec<String> = Vec::new();
    let (mut row_number, mut rows, mut column) = (0usize, 0usize, 0usize);
    let (mut kind, mut value, mut in_value) = (String::new(), String::new(), false);
    let (mut formula, mut in_formula) = (String::new(), false);
    let mut more_rows = false;
    walk(xml, part, |ev| {
        match &ev {
            Ev::Open { name, .. } if name == b"row" => {
                row_number = ev.attr(b"r").and_then(|r| r.parse().ok()).unwrap_or(row_number + 1);
                cells.clear();
                column = 0;
            }
            Ev::Open { name, .. } if name == b"c" => {
                column = ev.attr(b"r").and_then(column_of).unwrap_or(column);
                kind = ev.attr(b"t").unwrap_or("n").to_string();
                value.clear();
                formula.clear();
            }
            // `<v>` holds the value; an inline string's text is in `<is><t>`; `<f>` the formula.
            Ev::Open { name, empty: false, .. } if name == b"v" || name == b"t" => in_value = true,
            Ev::Close(name) if name == b"v" || name == b"t" => in_value = false,
            Ev::Open { name, empty: false, .. } if name == b"f" => in_formula = true,
            Ev::Close(name) if name == b"f" => in_formula = false,
            Ev::Text(t) if in_value => value.push_str(t),
            Ev::Text(t) if in_formula => formula.push_str(t),
            Ev::Close(name) if name == b"c" => {
                if column < MAX_COLUMNS {
                    let shown = match kind.as_str() {
                        "s" => value.trim().parse::<usize>().ok().and_then(|i| strings.get(i)).cloned().unwrap_or_default(),
                        "b" => if value.trim() == "1" { "TRUE" } else { "FALSE" }.to_string(),
                        _ if value.is_empty() && !formula.is_empty() => format!("={formula}"),
                        _ => std::mem::take(&mut value),
                    };
                    if cells.len() <= column {
                        cells.resize(column + 1, String::new());
                    }
                    cells[column] = shown.replace(['\t', '\n', '\r'], " ");
                }
                column += 1;
            }
            Ev::Close(name) if name == b"row" => {
                while cells.last().is_some_and(String::is_empty) {
                    cells.pop();
                }
                if !cells.is_empty() {
                    if rows == MAX_ROWS {
                        more_rows = true;
                        return false;
                    }
                    out.line(&format!("{row_number}: {}", cells.join("\t")));
                    rows += 1;
                }
            }
            _ => {}
        }
        !out.is_full()
    })?;
    if more_rows {
        out.line(&format!("(More rows not shown: Marv reads the first {MAX_ROWS} rows of a sheet.)"));
    }
    Ok(())
}

/// Each slide's text, in presentation order (by file number if the order can't be read).
pub fn pptx_slides(zip: &mut Zip) -> Result<Vec<String>, String> {
    let rels = relationships(zip, "ppt/_rels/presentation.xml.rels", "ppt/")?;
    let mut order: Vec<String> = Vec::new();
    if let Some(xml) = zip.text("ppt/presentation.xml")? {
        walk(&xml, "ppt/presentation.xml", |ev| {
            if let Ev::Open { name, .. } = &ev
                && name == b"sldId"
                && let Some(path) = ev.relationship().and_then(|id| rels.get(id))
            {
                order.push(path.clone());
            }
            true
        })?;
    }
    if order.is_empty() {
        let mut numbered: Vec<(u32, String)> = zip
            .names()
            .into_iter()
            .filter_map(|n| {
                let number = n.strip_prefix("ppt/slides/slide")?.strip_suffix(".xml")?.parse().ok()?;
                Some((number, n))
            })
            .collect();
        numbered.sort();
        order = numbered.into_iter().map(|(_, n)| n).collect();
    }
    let mut slides = Vec::new();
    for path in order.iter().take(super::MAX_ZIP_ENTRIES) {
        let Some(xml) = zip.text(path)? else {
            slides.push(String::new());
            continue;
        };
        slides.push(drawing_text(&xml, path)?);
    }
    Ok(slides)
}

/// DrawingML text (`<a:p>`, `<a:t>`, `<a:br/>`): a paragraph per line, empty ones left out.
fn drawing_text(xml: &str, part: &str) -> Result<String, String> {
    let mut out = Capped::default();
    let mut para = String::new();
    let mut in_text = false;
    walk(xml, part, |ev| {
        match ev {
            Ev::Open { name, empty: false, .. } if name == b"t" => in_text = true,
            Ev::Open { name, .. } if name == b"br" => para.push('\n'),
            Ev::Close(name) if name == b"t" => in_text = false,
            Ev::Close(name) if name == b"p" => {
                let line = std::mem::take(&mut para);
                if !line.trim().is_empty() {
                    out.line(line.trim_end());
                }
            }
            Ev::Text(t) if in_text => para.push_str(&t),
            _ => {}
        }
        !out.is_full()
    })?;
    Ok(out.finish().trim_end().to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::documents::test_zip::zip_of;

    pub fn docx() -> Vec<u8> {
        zip_of(&[
            ("[Content_Types].xml", "<Types/>"),
            (
                "word/document.xml",
                r#"<?xml version="1.0"?><w:document xmlns:w="w"><w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/><w:tabs><w:tab w:val="left"/></w:tabs></w:pPr><w:r><w:t>Quarterly</w:t></w:r><w:r><w:t xml:space="preserve"> report &amp; plan</w:t></w:r></w:p>
<w:p><w:r><w:t>Name</w:t><w:tab/><w:t>Value</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/></w:numPr></w:pPr><w:r><w:t>A point</w:t></w:r></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Region</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Sales</w:t></w:r></w:p></w:tc></w:tr>
<w:tr><w:tc><w:p><w:r><w:t>North</w:t></w:r></w:p><w:p><w:r><w:t>East</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>42</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:p><w:r><w:t>After the table</w:t></w:r></w:p></w:body></w:document>"#,
            ),
        ])
    }

    pub fn xlsx() -> Vec<u8> {
        zip_of(&[
            (
                "xl/workbook.xml",
                r#"<workbook xmlns:r="r"><sheets><sheet name="Budget" sheetId="1" r:id="rId1"/><sheet name="Notes" sheetId="2" r:id="rId2"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Target="/xl/worksheets/sheet2.xml"/></Relationships>"#,
            ),
            (
                "xl/sharedStrings.xml",
                r#"<sst><si><t>Item</t></si><si><r><t>Co</t></r><r><t>st</t></r></si><si><t>Rent</t></si></sst>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet><sheetData>
<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
<row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><f>SUM(1,2)</f><v>1200.5</v></c><c r="D2" t="b"><v>1</v></c><c r="E2"><f>B2*2</f></c></row>
<row r="3"></row>
<row r="5"><c r="B5" t="inlineStr"><is><t>inline</t></is></c></row>
</sheetData></worksheet>"#,
            ),
            (
                "xl/worksheets/sheet2.xml",
                r#"<worksheet><sheetData><row r="1"><c r="A1" t="str"><v>hello</v></c></row></sheetData></worksheet>"#,
            ),
        ])
    }

    pub fn pptx() -> Vec<u8> {
        let slide = |text: &str| {
            format!(
                r#"<p:sld xmlns:a="a" xmlns:p="p"><p:cSld><p:spTree><p:sp><p:txBody>{text}</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
            )
        };
        let s1 = slide("<a:p><a:r><a:t>Second in order</a:t></a:r></a:p>");
        let s2 = slide(
            "<a:p><a:r><a:t>Welcome</a:t></a:r><a:br/><a:r><a:t>to the deck</a:t></a:r></a:p><a:p></a:p><a:p><a:r><a:t>Agenda</a:t></a:r></a:p>",
        );
        zip_of(&[
            (
                "ppt/presentation.xml",
                r#"<p:presentation xmlns:p="p" xmlns:r="r"><p:sldIdLst><p:sldId id="256" r:id="rId3"/><p:sldId id="257" r:id="rId2"/></p:sldIdLst></p:presentation>"#,
            ),
            (
                "ppt/_rels/presentation.xml.rels",
                r#"<Relationships><Relationship Id="rId2" Target="slides/slide1.xml"/><Relationship Id="rId3" Target="slides/slide2.xml"/></Relationships>"#,
            ),
            ("ppt/slides/slide1.xml", &s1),
            ("ppt/slides/slide2.xml", &s2),
        ])
    }

    #[test]
    fn reads_a_docx_with_paragraphs_tabs_and_a_table() {
        let text = docx_text(&mut Zip::open(&docx(), "a .docx").unwrap()).unwrap();
        assert_eq!(text, "# Quarterly report & plan\nName\tValue\n- A point\nRegion\tSales\nNorth East\t42\nAfter the table\n");
    }

    #[test]
    fn reads_an_xlsx_sheet_by_sheet() {
        let text = xlsx_text(&mut Zip::open(&xlsx(), "an .xlsx").unwrap()).unwrap();
        assert_eq!(
            text,
            "--- sheet Budget ---\n1: Item\tCost\n2: Rent\t1200.5\t\tTRUE\t=B2*2\n5: \tinline\n\n--- sheet Notes ---\n1: hello\n"
        );
    }

    #[test]
    fn an_xlsx_sheet_is_cut_at_max_rows() {
        let rows: String = (1..=MAX_ROWS + 3).map(|r| format!(r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#)).collect();
        let mut out = Capped::default();
        sheet_rows(&format!("<worksheet><sheetData>{rows}</sheetData></worksheet>"), "s.xml", &[], &mut out).unwrap();
        let text = out.finish();
        assert!(text.contains(&format!("\n{MAX_ROWS}: {MAX_ROWS}\n")) && !text.contains(&format!("{}: ", MAX_ROWS + 1)));
        assert!(text.ends_with(&format!("(More rows not shown: Marv reads the first {MAX_ROWS} rows of a sheet.)\n")));
        assert_eq!(column_of("AA10"), Some(26));
        assert_eq!(column_of("10"), None);
    }

    #[test]
    fn reads_pptx_slides_in_presentation_order() {
        let slides = pptx_slides(&mut Zip::open(&pptx(), "a .pptx").unwrap()).unwrap();
        assert_eq!(slides, ["Welcome\nto the deck\nAgenda", "Second in order"]);
    }

    #[test]
    fn a_damaged_office_file_is_an_error() {
        let err = docx_text(&mut Zip::open(&zip_of(&[("word/document.xml", "<w:p><w:t>x</w:p")]), "a .docx").unwrap());
        assert!(err.is_err() || err.unwrap().contains('x'));
        let err = xlsx_text(&mut Zip::open(&zip_of(&[("a.txt", "")]), "an .xlsx").unwrap()).unwrap_err();
        assert_eq!(err, "xl/workbook.xml is missing inside it; is it really an .xlsx file?");
        assert!(Zip::open(b"PK\x03\x04 not really", "a .docx").err().unwrap().contains("not a zip archive"));
    }
}
