//! Schema-guided argument repair (Marv #65): the generic mistakes weaker and local models make against a tool's
//! JSON schema, fixed before the arguments are parsed, where the schema leaves exactly one reading. Anything else is
//! left as it came, so it fails with the ordinary error.
//!
//! New in marv-rs (Marv's `repair.ts` planned it; opencode does the same before running a tool). Seen in the
//! GLM-5.3-flash bench (#73): `get_issue` called with `{"number": "12"}` (the server answered "No issue #undefined"),
//! `grep` with another harness's `head_limit` (refused as an unknown field), `add_comment` without its required
//! `body` (posted an empty comment).
//!
//! [`repair_args`] walks the schema (`type`, also a list of types, `properties`, `required`, `items`,
//! `additionalProperties`) and repairs:
//! - a string where the schema wants a number, integer or boolean, when the whole string is one (`"20"`, `"true"`);
//!   `"20abc"`, `" 20"` and `"1.5"` for an integer are left;
//! - a JSON string where it wants an object or array (`"{\"a\":1}"`);
//! - a lone value where it wants an array, when the value fits the items (`"a.ts"` for `["a.ts"]`);
//! - [`RepairMode::Builtin`] only: `null` for an optional field (left out) and fields the schema doesn't name
//!   (dropped, unless `additionalProperties` allows them).
//!
//! - marv-rs: another agent's name for a field ([`Alias`], a tool's own table in `Tool::aliases`): `file_path` for
//!   `path`, `old_str` for `old_string`. Dropped, a required one failed the call with a step lost, and an optional one
//!   ran something else (`grep`'s `include`: the whole project searched). [`rename_fields`] runs first, so what's left
//!   is repaired under its real name.
//!
//! A schema with `anyOf`, `oneOf` or `allOf`, or without a `type`, isn't read: what it wants isn't one thing. No
//! full validator: the tool's own parse (serde) or the MCP server still decides.
//!
//! MCP tools ([`RepairMode::Mcp`]) get only the type coercions: a server may accept keys its schema doesn't list, and
//! `null` may mean something to it, so unknown keys are dropped only under `additionalProperties: false`. Before an
//! MCP server is called, [`check_required`] refuses a missing required field or a string under its `minLength`: the
//! server may not check (the bench's empty comment was posted).
//!
//! A built-in tool's arguments that its parse already accepts aren't repaired at all (`registry::schema_repaired`):
//! `null` for an `Option` field works, and a note there would be noise.
//!
//! Prompt cache: this repairs the value `run_tool` parses, never the `ToolCall` in the history.

use serde_json::{Map, Value};

/// How far a tool's arguments are repaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepairMode {
    /// Marv's own tools: their schema is exactly what they accept (serde refuses unknown fields).
    #[default]
    Builtin,
    /// An MCP server's tool: type coercions only; unknown keys dropped only under `additionalProperties: false`.
    Mcp,
}

/// `args` repaired against `schema`, and what was repaired (one phrase per repair; [`repair_note`] makes the note).
/// Valid arguments come back unchanged, with nothing listed.
pub fn repair_args(schema: &Value, args: Value, mode: RepairMode) -> (Value, Vec<String>) {
    let mut fixes = Vec::new();
    let value = repair_value(schema, args, "", mode, &mut fixes);
    (value, fixes)
}

/// The `Marv:` note for the repairs [`repair_args`] and [`rename_fields`] listed; None when there were none. `ran`:
/// false for a call whose arguments still didn't parse, which mustn't read as repaired.
pub fn repair_note(fixes: &[String], ran: bool) -> Option<String> {
    if fixes.is_empty() {
        return None;
    }
    let fixes = fixes.join("; ");
    Some(if ran {
        format!(
            "Marv: the arguments didn't match the tool's schema and were repaired before the call: {fixes}. Send them as the schema says next time."
        )
    } else {
        format!("Marv: the call wasn't run. Its arguments didn't match the tool's schema: {fixes}. Send them as the schema says.")
    })
}

/// Another agent's name for one of a tool's fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alias {
    /// `(theirs, ours)`: the same value under another name.
    Field(&'static str, &'static str),
    /// read_file's last line, where Marv's schema has `offset` and how many lines (`limit`).
    LastLine(&'static str),
}

/// `args` with other agents' field names replaced by the schema's, and what was renamed. Only where that leaves one
/// reading: the name isn't in the schema, the real field is absent, no second alias stands for it, and the value is of
/// its type (or repairs to it).
///
/// `strict` (every tool that isn't a read): nothing is renamed while a field stays that neither the schema nor the
/// table knows. It would be dropped, and the call, which fails today for the missing field, would then do something
/// else than asked: a `write_file` with `mode: "append"` replaces the file, a command with `cwd` runs in the root.
pub fn rename_fields(schema: &Value, args: Value, aliases: &[Alias], strict: bool) -> (Value, Vec<String>) {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else { return (args, Vec::new()) };
    let Value::Object(sent) = &args else { return (args, Vec::new()) };
    let fits = |field: &str, value: &Value| {
        properties.get(field).and_then(Value::as_object).is_some_and(|s| {
            types_of(s).is_some_and(|types| types.iter().any(|t| is_type(t, value)) || coerce(s, &types, value).is_some())
        })
    };
    let mut object = sent.clone();
    let mut fixes = Vec::new();
    for alias in aliases {
        let Alias::Field(theirs, ours) = *alias else { continue };
        let rival = |a: &Alias| matches!(a, Alias::Field(name, to) if *to == ours && *name != theirs && sent.contains_key(*name));
        let Some(value) = sent.get(theirs).filter(|_| !properties.contains_key(theirs)) else { continue };
        if sent.contains_key(ours) || aliases.iter().any(rival) || !fits(ours, value) {
            continue;
        }
        object.remove(theirs);
        object.insert(ours.into(), value.clone());
        fixes.push(format!("\"{theirs}\" was read as \"{ours}\""));
    }
    for alias in aliases {
        let Alias::LastLine(theirs) = *alias else { continue };
        let line = |v: &Value| v.as_u64().or_else(|| v.as_str()?.parse().ok()).filter(|n| *n > 0);
        let first = object.get("offset").map_or(Some(1), line);
        let last = object.get(theirs).and_then(line);
        if let (Some(first), Some(last)) = (first, last)
            && last >= first
            && !object.contains_key("limit")
            && !properties.contains_key(theirs)
        {
            object.remove(theirs);
            object.insert("limit".into(), (last - first + 1).into());
            fixes.push(format!("\"{theirs}\" was read as \"limit\": {}", last - first + 1));
        }
    }
    if strict && object.keys().any(|name| !properties.contains_key(name)) {
        return (args, Vec::new());
    }
    (Value::Object(object), fixes)
}

/// `args` without the optional top-level fields sent as `""` (#265). On the Responses API a model fills every field
/// of a tool's schema, mostly with empty strings; none of Marv's own tools takes `""` to mean something in an optional
/// field, and some refuse it (an integer, an enum, a `minLength`). Required fields are kept as sent.
pub fn without_empty_optionals(schema: &Value, args: Value) -> Value {
    let Value::Object(mut object) = args else { return args };
    let required: Vec<&str> =
        schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    object.retain(|name, field| required.contains(&name.as_str()) || field.as_str() != Some(""));
    Value::Object(object)
}

/// Before an MCP server is called: every required field present (and not null), every string at least its
/// `minLength`, in the arguments and in the objects inside them. The error names each field.
pub fn check_required(schema: &Value, args: &Value) -> Result<(), String> {
    let mut errors = Vec::new();
    check_object(schema, args, "", &mut errors);
    if errors.is_empty() { Ok(()) } else { Err(format!("{}. The MCP server was not called.", errors.join("; "))) }
}

fn check_object(schema: &Value, value: &Value, path: &str, errors: &mut Vec<String>) {
    let Some(schema) = schema.as_object() else { return };
    // A string under its minLength, wherever it sits (a field, or a list's item).
    if let (Some(text), Some(min)) = (value.as_str(), schema.get("minLength").and_then(Value::as_u64))
        && (text.chars().count() as u64) < min
    {
        let unit = if min == 1 { "character" } else { "characters" };
        errors.push(format!("field \"{path}\" must be at least {min} {unit} long"));
    }
    match value {
        Value::Object(object) => {
            let properties = schema.get("properties").and_then(Value::as_object);
            for name in schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                // `null` is missing only where the field's schema says it can't be null: `["string", "null"]`, or a
                // field we can't read (no type, a combinator), may take it.
                let null_refused = || {
                    properties
                        .and_then(|p| p.get(name))
                        .and_then(Value::as_object)
                        .and_then(types_of)
                        .is_some_and(|ts| !ts.is_empty() && !ts.contains(&"null"))
                };
                match object.get(name) {
                    None => errors.push(format!("missing required field \"{}\"", join(path, name))),
                    Some(Value::Null) if null_refused() => {
                        errors.push(format!("missing required field \"{}\"", join(path, name)))
                    }
                    _ => {}
                }
            }
            for (name, field) in properties.into_iter().flatten() {
                if let Some(value) = object.get(name) {
                    check_object(field, value, &join(path, name), errors);
                }
            }
        }
        // A list's items are checked as well: a batch tool's `comments: [{"body": ""}]` (#65 review).
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items").filter(|s| s.is_object()) {
                for (i, item) in items.iter().enumerate() {
                    check_object(item_schema, item, &format!("{path}[{i}]"), errors);
                }
            }
        }
        _ => {}
    }
}

/// `a.b` for a field inside an object; the top level's own name.
fn join(path: &str, name: &str) -> String {
    if path.is_empty() { name.to_string() } else { format!("{path}.{name}") }
}

/// How a repair names a value's place: "limit", "edits[0].old", or the whole call.
fn place(path: &str) -> String {
    if path.is_empty() { "the whole call".into() } else { format!("\"{path}\"") }
}

/// The schema's types, or None when it doesn't say one thing (no `type`, or `anyOf`/`oneOf`/`allOf`).
fn types_of(schema: &Map<String, Value>) -> Option<Vec<&str>> {
    if ["anyOf", "oneOf", "allOf"].iter().any(|k| schema.contains_key(*k)) {
        return None;
    }
    match schema.get("type")? {
        Value::String(t) => Some(vec![t.as_str()]),
        Value::Array(ts) => Some(ts.iter().filter_map(Value::as_str).collect()),
        _ => None,
    }
}

/// Whether `value` already is of the JSON schema type `ty`.
fn is_type(ty: &str, value: &Value) -> bool {
    match ty {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|f| f.fract() == 0.0),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        _ => true, // a type we don't know: not ours to judge
    }
}

fn repair_value(schema: &Value, value: Value, path: &str, mode: RepairMode, fixes: &mut Vec<String>) -> Value {
    let Some(schema) = schema.as_object() else { return value };
    let Some(types) = types_of(schema) else {
        // No single type: still walk an object's named fields (a schema with `properties` and no `type`).
        return if schema.contains_key("type") || ["anyOf", "oneOf", "allOf"].iter().any(|k| schema.contains_key(*k)) {
            value
        } else {
            descend(schema, value, path, mode, fixes)
        };
    };
    if types.is_empty() || types.iter().any(|t| is_type(t, &value)) {
        return descend(schema, value, path, mode, fixes);
    }
    let Some((repaired, how)) = coerce(schema, &types, &value) else { return value };
    fixes.push(format!("{} {how}", place(path)));
    descend(schema, repaired, path, mode, fixes)
}

/// The one value of a wanted type that `value` (of none of them) stands for, and how the repair reads; None when there
/// is no such value, or more than one.
fn coerce(schema: &Map<String, Value>, types: &[&str], value: &Value) -> Option<(Value, String)> {
    if let Value::String(text) = value {
        // A JSON parser accepts whitespace around the value; "exactly" doesn't.
        let parsed = (!text.is_empty() && text.trim() == text).then(|| serde_json::from_str::<Value>(text).ok()).flatten();
        let mut found: Vec<(Value, String)> = Vec::new();
        for ty in types {
            let candidate = match (*ty, &parsed) {
                ("integer", Some(n @ Value::Number(num))) if num.is_i64() || num.is_u64() => {
                    Some((n.clone(), format!("was the string \"{text}\": read as the integer {n}")))
                }
                ("number", Some(n @ Value::Number(_))) => {
                    Some((n.clone(), format!("was the string \"{text}\": read as the number {n}")))
                }
                ("boolean", Some(b @ Value::Bool(_))) => {
                    Some((b.clone(), format!("was the string \"{text}\": read as the boolean {b}")))
                }
                ("object", Some(o @ Value::Object(_))) => {
                    Some((o.clone(), "was an object sent as a JSON string: read as the object".into()))
                }
                ("array", Some(a @ Value::Array(_))) => {
                    Some((a.clone(), "was a list sent as a JSON string: read as the list".into()))
                }
                _ => None,
            };
            if let Some(candidate) = candidate
                && !found.iter().any(|(v, _)| *v == candidate.0)
            {
                found.push(candidate);
            }
        }
        match found.len() {
            1 => return found.pop(),
            0 => {}
            _ => return None, // two readings: not ours to choose
        }
    }
    // A lone value where a list is wanted, when it is what the list holds (never null: that's "no value").
    if types.contains(&"array") && !value.is_null() && !value.is_array() {
        let fits = match schema.get("items").and_then(Value::as_object) {
            None => true,
            Some(items) => match types_of(items) {
                Some(item_types) => item_types.is_empty() || item_types.iter().any(|t| is_type(t, value)),
                // `items: {}` takes anything; a combinator doesn't say.
                None => items.is_empty(),
            },
        };
        if fits {
            return Some((Value::Array(vec![value.clone()]), "was a single value: read as a one-item list".into()));
        }
    }
    None
}

/// Repairs inside an object's fields and an array's items.
fn descend(schema: &Map<String, Value>, value: Value, path: &str, mode: RepairMode, fixes: &mut Vec<String>) -> Value {
    match value {
        Value::Object(object) => {
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return Value::Object(object);
            };
            let required: Vec<&str> =
                schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            // Built-in schemas are exactly what serde accepts: absent means closed. An MCP schema is open unless it says.
            // `patternProperties` names keys by pattern: a key outside `properties` may still be valid, so none is dropped.
            let closed = !schema.contains_key("patternProperties")
                && matches!(
                    (mode, schema.get("additionalProperties")),
                    (_, Some(Value::Bool(false))) | (RepairMode::Builtin, None)
                );
            let mut out = Map::new();
            for (name, field) in object {
                let at = join(path, &name);
                let Some(field_schema) = properties.get(&name) else {
                    if closed {
                        fixes.push(format!("unknown field \"{at}\" was dropped"));
                    } else {
                        out.insert(name, field);
                    }
                    continue;
                };
                if field.is_null()
                    && mode == RepairMode::Builtin
                    && !required.contains(&name.as_str())
                    && field_schema.as_object().and_then(types_of).is_some_and(|ts| !ts.is_empty() && !ts.contains(&"null"))
                {
                    fixes.push(format!("\"{at}\" was null: left out (it's optional)"));
                    continue;
                }
                let repaired = repair_value(field_schema, field, &at, mode, fixes);
                out.insert(name, repaired);
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            let Some(item_schema) = schema.get("items").filter(|s| s.is_object()) else { return Value::Array(items) };
            Value::Array(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(i, item)| repair_value(item_schema, item, &format!("{path}[{i}]"), mode, fixes))
                    .collect(),
            )
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A built-in tool's schema in the shape Marv writes them.
    fn grep_like() -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string"},
                "limit": {"type": "integer"},
                "ratio": {"type": "number"},
                "replace_all": {"type": "boolean"},
                "paths": {"type": "array", "items": {"type": "string"}},
                "options": {"type": "object", "properties": {"depth": {"type": "integer"}}, "additionalProperties": false},
                "edits": {"type": "array", "items": {"type": "object", "properties": {"old": {"type": "string"}, "count": {"type": "integer"}}, "required": ["old"], "additionalProperties": false}},
                "maybe": {"type": ["string", "null"]},
                "either": {"anyOf": [{"type": "integer"}, {"type": "string"}]}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    #[test]
    fn each_unambiguous_mistake_is_repaired_with_a_phrase() {
        let cases: Vec<(Value, Value, &str)> = vec![
            (
                json!({"pattern": "x", "limit": "20"}),
                json!({"pattern": "x", "limit": 20}),
                "\"limit\" was the string \"20\": read as the integer 20",
            ),
            (json!({"pattern": "x", "limit": "-3"}), json!({"pattern": "x", "limit": -3}), "read as the integer -3"),
            (json!({"pattern": "x", "ratio": "1.5"}), json!({"pattern": "x", "ratio": 1.5}), "read as the number 1.5"),
            (
                json!({"pattern": "x", "replace_all": "true"}),
                json!({"pattern": "x", "replace_all": true}),
                "\"replace_all\" was the string \"true\": read as the boolean true",
            ),
            (
                json!({"pattern": "x", "replace_all": "false"}),
                json!({"pattern": "x", "replace_all": false}),
                "read as the boolean false",
            ),
            (
                json!({"pattern": "x", "options": "{\"depth\":2}"}),
                json!({"pattern": "x", "options": {"depth": 2}}),
                "\"options\" was an object sent as a JSON string",
            ),
            (
                json!({"pattern": "x", "paths": "[\"a\",\"b\"]"}),
                json!({"pattern": "x", "paths": ["a", "b"]}),
                "\"paths\" was a list sent as a JSON string",
            ),
            (
                json!({"pattern": "x", "paths": "a.ts"}),
                json!({"pattern": "x", "paths": ["a.ts"]}),
                "\"paths\" was a single value: read as a one-item list",
            ),
            (json!({"pattern": "x", "limit": null}), json!({"pattern": "x"}), "\"limit\" was null: left out (it's optional)"),
            (json!({"pattern": "x", "head_limit": 30}), json!({"pattern": "x"}), "unknown field \"head_limit\" was dropped"),
            // Nested: inside an object, inside a list, and a lone object wrapped and then repaired inside.
            (
                json!({"pattern": "x", "options": {"depth": "4"}}),
                json!({"pattern": "x", "options": {"depth": 4}}),
                "\"options.depth\" was the string \"4\"",
            ),
            (
                json!({"pattern": "x", "edits": [{"old": "a", "count": "2"}]}),
                json!({"pattern": "x", "edits": [{"old": "a", "count": 2}]}),
                "\"edits[0].count\" was the string \"2\"",
            ),
            (
                json!({"pattern": "x", "edits": {"old": "a", "extra": 1}}),
                json!({"pattern": "x", "edits": [{"old": "a"}]}),
                "unknown field \"edits[0].extra\" was dropped",
            ),
            // The whole arguments sent as a JSON string.
            (json!("{\"pattern\":\"x\"}"), json!({"pattern": "x"}), "the whole call was an object sent as a JSON string"),
        ];
        for (input, want, phrase) in cases {
            let (got, fixes) = repair_args(&grep_like(), input.clone(), RepairMode::Builtin);
            assert_eq!(got, want, "repairing {input}");
            assert!(fixes.iter().any(|f| f.contains(phrase)), "{input}: {fixes:?} lacks {phrase:?}");
        }
    }

    #[test]
    fn valid_arguments_are_left_alone_with_no_note() {
        for input in [
            json!({"pattern": "x"}),
            json!({"pattern": "20", "limit": 20, "ratio": 2, "replace_all": false, "paths": ["a"], "options": {"depth": 1}}),
            json!({"pattern": "x", "edits": [{"old": "a", "count": 1}], "maybe": null, "either": "5"}),
        ] {
            let (got, fixes) = repair_args(&grep_like(), input.clone(), RepairMode::Builtin);
            assert_eq!(got, input);
            assert!(fixes.is_empty(), "{input}: {fixes:?}");
            assert_eq!(repair_note(&fixes, true), None);
        }
    }

    #[test]
    fn ambiguous_values_are_left_for_the_ordinary_error() {
        for input in [
            json!({"pattern": "x", "limit": "20abc"}),
            json!({"pattern": "x", "limit": " 20"}),
            json!({"pattern": "x", "limit": "1.5"}), // a number, not an integer
            json!({"pattern": "x", "limit": ""}),
            json!({"pattern": "x", "replace_all": "yes"}),
            json!({"pattern": "x", "replace_all": "True"}),
            json!({"pattern": "x", "options": "{depth: 2}"}),
            json!({"pattern": "x", "options": "[1]"}), // a list is not the object wanted
            json!({"pattern": "x", "paths": 5}),       // not what the list holds
            json!({"pattern": "x", "either": 5.5}),    // anyOf: not read
            json!({"pattern": 5}),                     // a number where a string is wanted: not one of ours
        ] {
            let (got, fixes) = repair_args(&grep_like(), input.clone(), RepairMode::Builtin);
            assert_eq!(got, input);
            assert!(fixes.is_empty(), "{input}: {fixes:?}");
        }
        // Two readings of one string (an integer or a boolean can't both parse, but a list or an object type list can).
        let either = json!({"type": "object", "properties": {"v": {"type": ["integer", "number"]}}});
        assert_eq!(repair_args(&either, json!({"v": "3"}), RepairMode::Builtin).0, json!({"v": 3})); // same value: one
        // A required field's null stays (serde names it), and a nullable one is valid.
        let (got, fixes) = repair_args(&grep_like(), json!({"pattern": null}), RepairMode::Builtin);
        assert_eq!((got, fixes.len()), (json!({"pattern": null}), 0));
    }

    #[test]
    fn mcp_mode_only_coerces_types() {
        let open = json!({
            "type": "object",
            "properties": {"number": {"type": "integer"}, "labels": {"type": "array", "items": {"type": "string"}}, "body": {"type": "string"}},
            "required": ["number"]
        });
        // #73: get_issue with {"number": "12"}.
        let (got, fixes) = repair_args(&open, json!({"number": "12"}), RepairMode::Mcp);
        assert_eq!(got, json!({"number": 12}));
        assert_eq!(fixes, vec!["\"number\" was the string \"12\": read as the integer 12".to_string()]);
        // Unknown keys and nulls pass through to the server: its schema doesn't close the object.
        let input = json!({"number": 1, "extra": true, "body": null});
        assert_eq!(repair_args(&open, input.clone(), RepairMode::Mcp), (input, vec![]));
        assert_eq!(
            repair_args(&open, json!({"number": 1, "labels": "bug"}), RepairMode::Mcp).0,
            json!({"number": 1, "labels": ["bug"]})
        );
        // additionalProperties: false closes it.
        let mut closed = open.clone();
        closed["additionalProperties"] = json!(false);
        let (got, fixes) = repair_args(&closed, json!({"number": 1, "extra": true}), RepairMode::Mcp);
        assert_eq!(got, json!({"number": 1}));
        assert_eq!(fixes, vec!["unknown field \"extra\" was dropped".to_string()]);
        // patternProperties names more keys: closed or not, nothing outside `properties` is dropped.
        closed["patternProperties"] = json!({"^label_": {"type": "string"}});
        let input = json!({"number": 1, "label_name": "x"});
        assert_eq!(repair_args(&closed, input.clone(), RepairMode::Mcp), (input, vec![]));
    }

    #[test]
    fn schemas_that_dont_say_one_thing_are_not_read() {
        let loose = json!({"type": "object"});
        assert_eq!(repair_args(&loose, json!({"a": "1"}), RepairMode::Builtin), (json!({"a": "1"}), vec![]));
        let open_args = json!({"type": "object", "properties": {"arguments": {"type": "object", "additionalProperties": {}}}});
        let input = json!({"arguments": {"anything": "1"}});
        assert_eq!(repair_args(&open_args, input.clone(), RepairMode::Builtin), (input, vec![]));
        let built_in_open = json!({"type": "object", "properties": {"a": {"type": "string"}}, "additionalProperties": true});
        let input = json!({"a": "x", "b": 1});
        assert_eq!(repair_args(&built_in_open, input.clone(), RepairMode::Builtin), (input, vec![]));
        assert_eq!(repair_args(&Value::Null, json!({"a": 1}), RepairMode::Builtin), (json!({"a": 1}), vec![]));
    }

    #[test]
    fn the_note_lists_every_repair() {
        let note = repair_note(&["a".into(), "b".into()], true).unwrap();
        assert_eq!(
            note,
            "Marv: the arguments didn't match the tool's schema and were repaired before the call: a; b. Send them as the schema says next time."
        );
    }

    #[test]
    fn a_failed_calls_note_doesnt_say_it_was_repaired() {
        let note = repair_note(&["a".into()], false).unwrap();
        assert_eq!(
            note,
            "Marv: the call wasn't run. Its arguments didn't match the tool's schema: a. Send them as the schema says."
        );
    }

    #[test]
    fn another_agents_field_names_are_renamed_only_with_one_reading() {
        let schema = json!({"type": "object", "properties": {"path": {"type": "string"}, "offset": {"type": "integer"},
            "limit": {"type": "integer"}}, "required": ["path"], "additionalProperties": false});
        let aliases = [
            Alias::Field("file_path", "path"),
            Alias::Field("file", "path"),
            Alias::Field("start_line", "offset"),
            Alias::LastLine("end_line"),
        ];
        let rename = |args: Value, strict| rename_fields(&schema, args, &aliases, strict);
        assert_eq!(
            rename(json!({"file_path": "a.rs", "start_line": 800, "end_line": "850"}), true),
            (
                json!({"path": "a.rs", "offset": 800, "limit": 51}),
                vec![
                    "\"file_path\" was read as \"path\"".into(),
                    "\"start_line\" was read as \"offset\"".into(),
                    "\"end_line\" was read as \"limit\": 51".into()
                ]
            )
        );
        assert_eq!(rename(json!({"path": "a", "end_line": 20}), true).0, json!({"path": "a", "limit": 20}));
        for left in [
            json!({"path": "a", "file_path": "b"}),             // the real one is there
            json!({"file": "a", "file_path": "b"}),             // two for one field
            json!({"file_path": 3}),                            // another type
            json!({"path": "a", "limit": 5, "end_line": 9}),    // limit is there
            json!({"path": "a", "offset": 10, "end_line": 9}),  // no lines
            json!({"path": "a", "offset": 10, "end_line": -1}), // not a line
        ] {
            assert_eq!(rename(left.clone(), false), (left, vec![]));
        }
        // A field nobody knows: a read goes on without it, anything else isn't guessed at.
        let extra = json!({"file_path": "a", "mode": "append"});
        assert_eq!(rename(extra.clone(), false).0, json!({"path": "a", "mode": "append"}));
        assert_eq!(rename(extra.clone(), true), (extra, vec![]));
    }

    #[test]
    fn missing_required_fields_and_short_strings_are_refused_by_name() {
        let schema = json!({
            "type": "object",
            "properties": {
                "number": {"type": "integer"},
                "body": {"type": "string", "minLength": 1},
                "meta": {"type": "object", "properties": {"tag": {"type": "string", "minLength": 2}}, "required": ["tag"]}
            },
            "required": ["number", "body"]
        });
        assert_eq!(check_required(&schema, &json!({"number": 1, "body": "hi"})), Ok(()));
        // #73: add_comment without a body.
        assert_eq!(
            check_required(&schema, &json!({"number": 1})),
            Err("missing required field \"body\". The MCP server was not called.".into())
        );
        assert_eq!(
            check_required(&schema, &json!({"number": 1, "body": ""})),
            Err("field \"body\" must be at least 1 character long. The MCP server was not called.".into())
        );
        let err = check_required(&schema, &json!({"body": null, "meta": {}})).unwrap_err();
        assert!(err.contains("missing required field \"number\"") && err.contains("missing required field \"body\""));
        assert!(err.contains("missing required field \"meta.tag\""));
        let err = check_required(&schema, &json!({"number": 1, "body": "x", "meta": {"tag": "a"}})).unwrap_err();
        assert!(err.contains("field \"meta.tag\" must be at least 2 characters long"));
        // A required field whose schema allows null may be null; one that doesn't is missing.
        let nullable = json!({"type": "object", "properties": {"v": {"type": ["string", "null"]}, "w": {"type": "string"}}, "required": ["v", "w"]});
        assert_eq!(check_required(&nullable, &json!({"v": null, "w": "x"})), Ok(()));
        assert!(check_required(&nullable, &json!({"v": "a", "w": null})).unwrap_err().contains("missing required field \"w\""));
        // Inside a list's items too (a batch-comment tool).
        let batch = json!({"type": "object", "properties": {"comments": {"type": "array", "items": schema.clone(), "minItems": 1}, "tags": {"type": "array", "items": {"type": "string", "minLength": 1}}}});
        let err = check_required(
            &batch,
            &json!({"comments": [{"number": 1, "body": "ok"}, {"number": 2, "body": ""}, {}], "tags": ["a", ""]}),
        )
        .unwrap_err();
        assert!(err.contains("field \"comments[1].body\" must be at least 1 character long"), "{err}");
        assert!(err.contains("missing required field \"comments[2].body\""), "{err}");
        assert!(err.contains("field \"tags[1]\" must be"), "{err}");
        assert!(!err.contains("comments[0]"), "{err}");
        // An open schema has nothing to check.
        assert_eq!(check_required(&json!({"type": "object", "properties": {}}), &json!({})), Ok(()));
    }

    #[test]
    fn empty_optional_fields_are_left_out_and_required_ones_kept() {
        let schema = json!({"type": "object", "properties": {"path": {"type": "string"}, "glob": {"type": "string"},
            "limit": {"type": "integer"}}, "required": ["path"]});
        let args = json!({"path": "", "glob": "", "limit": 5});
        assert_eq!(without_empty_optionals(&schema, args), json!({"path": "", "limit": 5}));
        // Not an object: left as it came.
        assert_eq!(without_empty_optionals(&schema, json!("x")), json!("x"));
    }
}
