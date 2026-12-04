//! Jupyter notebooks (`.ipynb`): each cell as `--- cell N (code, id 4f2a9c1e) ---` and its source, then a code cell's
//! outputs as text (streams, `text/plain` results, errors). Images and HTML outputs are named, not shown.
//!
//! - #314: the number and the id (nbformat 4.5 and later) are what `notebook_edit` takes to name a cell, so the view
//!   shows both. Each cell's outputs are cut at [`MAX_OUTPUT_CHARS`]: a long training log would otherwise fill the
//!   read and push the next cells out of it.
//! - Outputs are the project's text like the rest of the file (`documents`' provenance rule): they were made by running
//!   the notebook's code, but so is anything else a project's own build wrote into it.

use serde_json::Value;

use super::Capped;

/// One cell's outputs, together; past it the rest is cut with a note.
pub const MAX_OUTPUT_CHARS: usize = 4_000;

/// A notebook string: one string, or a list of lines.
fn joined(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(lines)) => lines.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    }
}

fn output_text(output: &Value) -> String {
    match output.get("output_type").and_then(Value::as_str) {
        Some("stream") => joined(output.get("text")),
        Some("error") => {
            let name = output.get("ename").and_then(Value::as_str).unwrap_or("Error");
            format!("{name}: {}", output.get("evalue").and_then(Value::as_str).unwrap_or(""))
        }
        Some("execute_result" | "display_data") => {
            let data = output.get("data");
            let text = joined(data.and_then(|d| d.get("text/plain")));
            if !text.is_empty() {
                return text;
            }
            let kinds: Vec<&str> =
                data.and_then(Value::as_object).map(|d| d.keys().map(String::as_str).collect()).unwrap_or_default();
            format!("({} output, not shown)", if kinds.is_empty() { "empty".to_string() } else { kinds.join(", ") })
        }
        _ => String::new(),
    }
}

pub fn text(bytes: &[u8]) -> Result<String, String> {
    let doc: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("it isn't a notebook Marv can read (not valid JSON: {e})."))?;
    let cells = doc.get("cells").and_then(Value::as_array).ok_or("it isn't a notebook Marv can read (no \"cells\" list).")?;
    let mut out = Capped::default();
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push("\n");
        }
        let kind = cell.get("cell_type").and_then(Value::as_str).unwrap_or("unknown");
        let id = cell.get("id").and_then(Value::as_str).map(|id| format!(", id {id}")).unwrap_or_default();
        out.line(&format!("--- cell {} ({kind}{id}) ---", i + 1));
        out.line(joined(cell.get("source")).trim_end());
        let outputs: Vec<String> = cell
            .get("outputs")
            .and_then(Value::as_array)
            .map(|o| o.iter().map(|o| output_text(o).trim_end().to_string()).filter(|t| !t.trim().is_empty()).collect())
            .unwrap_or_default();
        if !outputs.is_empty() {
            out.line("--- output ---");
            let all = outputs.join("\n");
            let total = all.chars().count();
            if total > MAX_OUTPUT_CHARS {
                out.line(&all.chars().take(MAX_OUTPUT_CHARS).collect::<String>());
                out.line(&format!("(output cut: {} more characters not shown)", total - MAX_OUTPUT_CHARS));
            } else {
                out.line(&all);
            }
        }
        if out.is_full() {
            break;
        }
    }
    if cells.is_empty() {
        out.line("(no cells)");
    }
    Ok(out.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_cells_with_their_text_outputs() {
        let nb = json!({"cells": [
            {"cell_type": "markdown", "source": ["# Title\n", "Some notes"]},
            {"cell_type": "code", "source": "print(1)\n1/0", "outputs": [
                {"output_type": "stream", "name": "stdout", "text": ["1\n"]},
                {"output_type": "display_data", "data": {"image/png": "iVBOR..."}},
                {"output_type": "execute_result", "data": {"text/plain": ["42"]}},
                {"output_type": "error", "ename": "ZeroDivisionError", "evalue": "division by zero", "traceback": ["..."]}
            ]}
        ], "metadata": {}, "nbformat": 4});
        assert_eq!(
            text(nb.to_string().as_bytes()).unwrap(),
            "--- cell 1 (markdown) ---\n# Title\nSome notes\n\n--- cell 2 (code) ---\nprint(1)\n1/0\n--- output ---\n1\n(image/png output, not shown)\n42\nZeroDivisionError: division by zero\n"
        );
        assert!(text(b"{not json").unwrap_err().contains("not valid JSON"));
        // #314: the id notebook_edit can name the cell by, and a long output cut.
        let long = "x".repeat(MAX_OUTPUT_CHARS + 10);
        let nb = json!({"cells": [{"cell_type": "code", "id": "4f2a9c1e", "source": "big()", "outputs": [
            {"output_type": "stream", "name": "stdout", "text": long}
        ]}]});
        let shown = text(nb.to_string().as_bytes()).unwrap();
        assert!(shown.starts_with("--- cell 1 (code, id 4f2a9c1e) ---\nbig()\n--- output ---\nxxx"), "{shown}");
        assert!(shown.ends_with("x\n(output cut: 10 more characters not shown)\n"), "{shown}");
        assert!(text(b"{}").unwrap_err().contains("no \"cells\" list"));
    }
}
