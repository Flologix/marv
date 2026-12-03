//! Positions as language servers count them (#322): lines from 0, columns in the server's encoding (UTF-16 code
//! units by default, bytes where the server chose UTF-8). The model names a place as `{path, line, symbol}`
//! ([`find_symbol`]); a server's edits come back as ranges ([`apply_edits`]).

use super::Encoding;

/// The byte offset in `line` of column `col` in `encoding`, clamped to the line (a column past it, or inside a
/// character, lands on the nearest boundary before).
pub fn byte_col(line: &str, col: u32, encoding: Encoding) -> usize {
    let line = line.strip_suffix('\r').unwrap_or(line);
    match encoding {
        Encoding::Utf8 => {
            let mut at = (col as usize).min(line.len());
            while !line.is_char_boundary(at) {
                at -= 1;
            }
            at
        }
        Encoding::Utf16 => {
            let mut units = 0u32;
            for (i, c) in line.char_indices() {
                if units >= col {
                    return i;
                }
                units += c.len_utf16() as u32;
                if units > col {
                    return i;
                }
            }
            line.len()
        }
    }
}

/// Column of byte offset `byte` in `line`, in `encoding`.
pub fn col_of(line: &str, byte: usize, encoding: Encoding) -> u32 {
    let prefix = &line[..byte.min(line.len())];
    match encoding {
        Encoding::Utf8 => prefix.len() as u32,
        Encoding::Utf16 => prefix.chars().map(|c| c.len_utf16() as u32).sum(),
    }
}

/// How far from the given line [`find_symbol`] looks when the symbol isn't on it (a model's line number is often off
/// by one or two).
const NEARBY: usize = 3;

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Where `symbol` stands as a whole word on `line` (1-based) of `text`, or on the nearest line within [`NEARBY`]:
/// the 0-based line and the byte offset in it. The first occurrence on the line.
pub fn find_symbol(text: &str, line: usize, symbol: &str) -> Result<(usize, usize), String> {
    let lines: Vec<&str> = text.split('\n').collect();
    if line == 0 || line > lines.len() {
        return Err(format!("line {line} is past the end of the file ({} lines).", lines.len()));
    }
    let symbol = symbol.trim();
    if symbol.is_empty() {
        return Err("symbol: name the identifier on that line.".into());
    }
    let on = |i: usize| -> Option<usize> {
        let l = lines.get(i)?;
        l.match_indices(symbol).map(|(at, _)| at).find(|&at| {
            let before = l[..at].chars().next_back();
            let after = l[at + symbol.len()..].chars().next();
            !before.is_some_and(is_word) && !after.is_some_and(is_word)
        })
    };
    let given = line - 1;
    for distance in 0..=NEARBY {
        for i in [given.checked_sub(distance), Some(given + distance)].into_iter().flatten() {
            if let Some(at) = on(i) {
                return Ok((i, at));
            }
            if distance == 0 {
                break;
            }
        }
    }
    let shown: String = lines[given].trim().chars().take(200).collect();
    Err(format!("\"{symbol}\" isn't on line {line} (or within {NEARBY} lines of it). Line {line} is: {shown}"))
}

/// One text edit, in the server's terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub start: (u32, u32),
    pub end: (u32, u32),
    pub new_text: String,
}

/// The byte offset of a server position in `text` (`line_starts` from [`line_starts`]). None: past the end.
fn offset(text: &str, starts: &[usize], (line, col): (u32, u32), encoding: Encoding) -> Option<usize> {
    let line = line as usize;
    if line == starts.len() && col == 0 {
        return Some(text.len());
    }
    let start = *starts.get(line)?;
    let end = starts.get(line + 1).map_or(text.len(), |next| next - 1);
    Some(start + byte_col(&text[start..end], col, encoding))
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect()
}

/// `text` with `edits` applied (the protocol's rule: every range refers to the text before any edit; none overlap).
pub fn apply_edits(text: &str, edits: &[TextEdit], encoding: Encoding) -> Result<String, String> {
    let starts = line_starts(text);
    let mut spans = Vec::with_capacity(edits.len());
    for edit in edits {
        let a = offset(text, &starts, edit.start, encoding).ok_or("an edit starts past the end of the file")?;
        let b = offset(text, &starts, edit.end, encoding).ok_or("an edit ends past the end of the file")?;
        if b < a {
            return Err("an edit ends before it starts".into());
        }
        spans.push((a, b, edit.new_text.as_str()));
    }
    // Stable: two insertions at one place keep their order.
    spans.sort_by_key(|s| (s.0, s.1));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (a, b, new) in spans {
        if a < at {
            return Err("two edits overlap".into());
        }
        out.push_str(&text[at..a]);
        out.push_str(new);
        at = b;
    }
    out.push_str(&text[at..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_columns_count_surrogate_pairs_and_utf8_counts_bytes() {
        let line = "let é = \"😀\"; x";
        let x = line.find('x').unwrap();
        assert_eq!(col_of(line, x, Encoding::Utf8) as usize, x);
        let utf16 = col_of(line, x, Encoding::Utf16);
        assert_eq!(utf16, 14);
        assert_eq!(byte_col(line, utf16, Encoding::Utf16), x);
        assert_eq!(byte_col(line, 1000, Encoding::Utf16), line.len());
        assert_eq!(byte_col("é", 1, Encoding::Utf8), 0, "inside a character: the boundary before");
    }

    #[test]
    fn a_symbol_is_found_as_a_whole_word_on_the_line_or_near_it() {
        let text = "struct SessionStoreX;\nstruct SessionStore;\nfn f(s: SessionStore) {}\n";
        assert_eq!(find_symbol(text, 2, "SessionStore"), Ok((1, 7)));
        assert_eq!(find_symbol(text, 3, "SessionStore"), Ok((2, 8)));
        // Off by one: the nearest line with it.
        assert_eq!(find_symbol(text, 1, "SessionStore"), Ok((1, 7)));
        let err = find_symbol(text, 1, "Nowhere").unwrap_err();
        assert!(err.contains("Line 1 is: struct SessionStoreX;"), "{err}");
        assert!(find_symbol(text, 99, "x").unwrap_err().contains("past the end"));
    }

    #[test]
    fn edits_apply_against_the_original_text_and_overlaps_are_refused() {
        let text = "a foo b\nfoo\n";
        let edit = |l, c, l2, c2, t: &str| TextEdit { start: (l, c), end: (l2, c2), new_text: t.into() };
        let edits = [edit(1, 0, 1, 3, "bar"), edit(0, 2, 0, 5, "bar")];
        assert_eq!(apply_edits(text, &edits, Encoding::Utf16).unwrap(), "a bar b\nbar\n");
        assert!(apply_edits(text, &[edit(0, 0, 0, 3, "x"), edit(0, 2, 0, 4, "y")], Encoding::Utf16).is_err());
        assert!(apply_edits(text, &[edit(9, 0, 9, 1, "x")], Encoding::Utf16).is_err());
        // The end of the file, as the line after the last.
        assert_eq!(apply_edits(text, &[edit(2, 0, 2, 0, "z\n")], Encoding::Utf16).unwrap(), "a foo b\nfoo\nz\n");
        // CRLF: the column stops before the \r.
        assert_eq!(apply_edits("ab\r\n", &[edit(0, 0, 0, 9, "x")], Encoding::Utf16).unwrap(), "x\r\n");
    }
}
