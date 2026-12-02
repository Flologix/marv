//! Jupyter notebooks (`.ipynb`): each cell as `--- cell N (code) ---` and its source, then a code cell's outputs as
//! text (streams, `text/plain` results, errors). Images and HTML outputs are named, not shown.
//!
//! The raw JSON is what `edit_file` changes; this view is for reading.

use serde_json::Value;

use super::Capped;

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
        out.line(&format!("--- cell {} ({kind}) ---", i + 1));
        out.line(joined(cell.get("source")).trim_end());
        let outputs: Vec<String> = cell
            .get("outputs")
            .and_then(Value::as_array)
            .map(|o| o.iter().map(output_text).filter(|t| !t.trim().is_empty()).collect())
            .unwrap_or_default();
        if !outputs.is_empty() {
            out.line("--- output ---");
            for o in outputs {
                out.line(o.trim_end());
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
        assert!(text(b"{}").unwrap_err().contains("no \"cells\" list"));
    }
}
