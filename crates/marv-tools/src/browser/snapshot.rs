//! The page as the model reads it (#320): Chromium's accessibility tree (`Accessibility.getFullAXTree`) as an
//! indented list, one line per element that means something, each with a ref (`e12`) that `click`, `type`, `select`,
//! `scroll` and `screenshot` take back.
//!
//! - Wrappers with no name of their own (`generic`, `none`, ignored nodes) aren't lines: their children move up.
//! - A text node that repeats its parent's name (a button's label) is left out.
//! - A ref is the element's `backendDOMNodeId`, kept by the tool until the next snapshot; it stays good while the
//!   element exists, so after a navigation the model needs a new snapshot.
//! - At most [`MAX_CHARS`] characters; the rest is counted, not shown.

use std::collections::HashMap;

use serde_json::Value;

pub const MAX_CHARS: usize = 40_000;
/// The longest name shown on one line.
const MAX_NAME: usize = 200;
const SKIP: &[&str] = &["none", "generic", "InlineTextBox", "LineBreak", "ListMarker", "RootWebArea", "WebArea", "paragraph"];
/// Shown with `value=…`.
const HAS_VALUE: &[&str] = &["textbox", "searchbox", "combobox", "spinbutton", "slider", "ListBox", "listbox"];
const STATES: &[&str] = &["checked", "disabled", "expanded", "selected", "pressed", "required", "focused", "invalid"];

/// A snapshot: the text, and the refs it handed out (index `n` is `e{n+1}`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Snapshot {
    pub text: String,
    pub refs: Vec<i64>,
    /// Lines left out past [`MAX_CHARS`].
    pub cut: usize,
}

fn quoted(text: &str) -> String {
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut shown: String = one_line.chars().take(MAX_NAME).collect();
    if one_line.chars().count() > MAX_NAME {
        shown.push('…');
    }
    format!("\"{}\"", shown.replace('"', "\\\""))
}

fn prop<'a>(node: &'a Value, name: &str) -> Option<&'a Value> {
    node["properties"].as_array()?.iter().find(|p| p["name"] == name).map(|p| &p["value"]["value"])
}

/// The tree's text, from the nodes `getFullAXTree` returned.
pub fn render(nodes: &[Value]) -> Snapshot {
    let by_id: HashMap<&str, &Value> = nodes.iter().filter_map(|n| Some((n["nodeId"].as_str()?, n))).collect();
    let roots: Vec<&Value> = nodes.iter().filter(|n| n["parentId"].as_str().is_none_or(|p| !by_id.contains_key(p))).collect();
    let mut out = Snapshot::default();
    // (node, depth, the name of the nearest shown ancestor)
    let mut stack: Vec<(&Value, usize, String)> = roots.into_iter().rev().map(|n| (n, 0, String::new())).collect();
    let mut seen = std::collections::HashSet::new();
    while let Some((node, depth, parent_name)) = stack.pop() {
        if !seen.insert(node["nodeId"].as_str().unwrap_or_default().to_string()) {
            continue;
        }
        let role = node["role"]["value"].as_str().unwrap_or("");
        let name = node["name"]["value"].as_str().unwrap_or("").trim().to_string();
        let ignored = node["ignored"].as_bool().unwrap_or(false);
        let text_node = role == "StaticText";
        let shown = !ignored
            && !(SKIP.contains(&role) && (name.is_empty() || role == "RootWebArea"))
            && !(text_node && (name.is_empty() || parent_name.contains(&name)));
        let (child_depth, child_parent) = if shown { (depth + 1, name.clone()) } else { (depth, parent_name.clone()) };
        if shown {
            let mut line = format!("{}- {}", "  ".repeat(depth.min(20)), if text_node { "text" } else { role });
            if !name.is_empty() {
                line.push(' ');
                line.push_str(&quoted(&name));
            }
            if let Some(id) = node["backendDOMNodeId"].as_i64().filter(|_| !text_node) {
                out.refs.push(id);
                line.push_str(&format!(" [e{}]", out.refs.len()));
            }
            if role == "heading"
                && let Some(level) = prop(node, "level").and_then(Value::as_i64)
            {
                line.push_str(&format!(" level={level}"));
            }
            if HAS_VALUE.contains(&role)
                && let Some(value) = match &node["value"]["value"] {
                    Value::String(s) if !s.is_empty() => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                }
            {
                line.push_str(&format!(" value={}", quoted(&value)));
            }
            for state in STATES {
                match prop(node, state) {
                    Some(Value::Bool(true)) => line.push_str(&format!(" {state}")),
                    Some(Value::String(s)) if s == "true" || s == "mixed" => line.push_str(&format!(" {state}={s}")),
                    _ => {}
                }
            }
            if role == "link"
                && let Some(url) = prop(node, "url").and_then(Value::as_str)
            {
                line.push_str(&format!(" url={}", quoted(url)));
            }
            if out.text.len() + line.len() + 1 > MAX_CHARS {
                out.cut += 1;
            } else {
                out.text.push_str(&line);
                out.text.push('\n');
            }
        }
        if let Some(children) = node["childIds"].as_array() {
            for child in children.iter().rev() {
                if let Some(child) = child.as_str().and_then(|id| by_id.get(id)) {
                    stack.push((child, child_depth, child_parent.clone()));
                }
            }
        }
    }
    if out.cut > 0 {
        out.text
            .push_str(&format!("… {} more lines not shown (the page is long: screenshot or scroll to see the rest)\n", out.cut));
    }
    if out.text.is_empty() {
        out.text = "(the page shows nothing an accessibility tree lists: try a screenshot)\n".into();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(id: &str, parent: Option<&str>, role: &str, name: &str, children: &[&str], backend: Option<i64>) -> Value {
        let mut n =
            json!({"nodeId": id, "ignored": false, "role": {"value": role}, "name": {"value": name}, "childIds": children});
        if let Some(p) = parent {
            n["parentId"] = json!(p);
        }
        if let Some(b) = backend {
            n["backendDOMNodeId"] = json!(b);
        }
        n
    }

    #[test]
    fn wrappers_fold_away_labels_arent_repeated_and_elements_get_refs() {
        let mut heading = node("3", Some("2"), "heading", "Settings", &["4"], Some(30));
        heading["properties"] = json!([{"name": "level", "value": {"type": "integer", "value": 1}}]);
        let mut email = node("7", Some("2"), "textbox", "Email", &[], Some(70));
        email["value"] = json!({"type": "string", "value": "a@b.c"});
        email["properties"] = json!([{"name": "focused", "value": {"type": "boolean", "value": true}}]);
        let mut save = node("5", Some("2"), "button", "Save", &["6"], Some(50));
        save["properties"] = json!([{"name": "disabled", "value": {"type": "boolean", "value": true}}]);
        let mut hidden = node("9", Some("2"), "button", "Hidden", &[], Some(90));
        hidden["ignored"] = json!(true);
        let nodes = vec![
            node("1", None, "RootWebArea", "Settings page", &["2"], Some(1)),
            node("2", Some("1"), "generic", "", &["3", "5", "7", "8", "9"], Some(2)),
            heading,
            node("4", Some("3"), "StaticText", "Settings", &[], Some(31)),
            save,
            node("6", Some("5"), "StaticText", "Save", &[], None),
            email,
            node("8", Some("2"), "StaticText", "Saved  \"draft\"\nyesterday", &[], Some(80)),
            hidden,
        ];
        let snap = render(&nodes);
        assert_eq!(
            snap.text,
            "- heading \"Settings\" [e1] level=1\n- button \"Save\" [e2] disabled\n- textbox \"Email\" [e3] value=\"a@b.c\" focused\n- text \"Saved \\\"draft\\\" yesterday\"\n"
        );
        assert_eq!(snap.refs, vec![30, 50, 70]);
    }

    #[test]
    fn nesting_is_indented_and_a_long_page_is_cut_and_counted() {
        let nodes = vec![
            node("1", None, "RootWebArea", "", &["2"], None),
            node("2", Some("1"), "navigation", "Main", &["3"], Some(2)),
            node("3", Some("2"), "link", "Home", &[], Some(3)),
        ];
        assert_eq!(render(&nodes).text, "- navigation \"Main\" [e1]\n  - link \"Home\" [e2]\n");
        let mut many = vec![node("r", None, "RootWebArea", "", &[], None)];
        let ids: Vec<String> = (0..3000).map(|i| format!("n{i}")).collect();
        many[0]["childIds"] = json!(ids);
        for id in &ids {
            many.push(node(id, Some("r"), "button", &format!("Button number {id}"), &[], Some(1)));
        }
        let snap = render(&many);
        assert!(snap.text.len() <= MAX_CHARS + 200);
        assert!(
            snap.cut > 0
                && snap.text.ends_with(&format!(
                    "… {} more lines not shown (the page is long: screenshot or scroll to see the rest)\n",
                    snap.cut
                ))
        );
        assert!(render(&[]).text.contains("nothing"));
    }
}
