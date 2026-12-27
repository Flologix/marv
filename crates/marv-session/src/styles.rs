//! Output styles (#310, new in marv-rs): how the main agent works and answers, as Markdown files. A style replaces the
//! coding part of the system prompt (`crate::prompt::system_prompt`), so Marv can be a research, writing or teaching
//! agent as well as a coding one.
//!
//! ```text
//! .marv/styles/<name>.md      the project's (win a clash; only from a trusted project: crate::project_trust)
//! ~/.marv/styles/<name>.md    your personal ones
//! ```
//!
//! YAML frontmatter (`name`, `description`, `keep-coding-instructions`), then the style's instructions. The format is
//! Claude Code's output styles, so its files work unchanged: a `name` with capitals or spaces ("My Style") is matched as
//! `my-style`. `keep-coding-instructions: true` keeps the coding prompt; without it, the coding-only parts (who Marv is,
//! how to read code, `# Fixing bugs`) are left out. Either way the style comes after `# Replies` and `# Ending a turn`
//! and says it wins over them on tone, length and reporting (`crate::prompt::STYLE_WINS`). The sandbox, tool and safety
//! text stays whatever the style.
//!
//! Built-ins: `default` (the coding prompt, byte for byte as without styles), `general` and `explain`. A file with a
//! built-in's name replaces it, except `default`, which always means Marv's own prompt.
//!
//! Switching style mid-session rebuilds the system prompt (`MarvSession::set_style`): the next request misses the
//! provider's prompt cache once, then the new prompt is cached as before.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::frontmatter::parse_frontmatter;
use crate::skills::{cap_body, valid_name};

/// The style that means Marv's own coding prompt, unchanged.
pub const DEFAULT_STYLE: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StyleSource {
    BuiltIn,
    Project,
    Personal,
}

impl StyleSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::BuiltIn => "built-in",
            Self::Project => "project",
            Self::Personal => "personal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputStyle {
    pub name: String,
    pub description: String,
    /// Its instructions, as they go into the prompt under `# Output style: <name>`; empty for `default`.
    pub body: String,
    /// Keep the coding prompt and add the style after it (Claude Code's `keep-coding-instructions`).
    pub keep_coding_instructions: bool,
    pub source: StyleSource,
}

impl OutputStyle {
    pub fn is_default(&self) -> bool {
        self.name == DEFAULT_STYLE
    }
}

const GENERAL_BODY: &str = "The user may ask for anything, not only code: research a question, write or edit a document, analyse data, sort out files on this machine. Don't assume there's a repository, tests, a build or diagnostics to check.

- Answer first: lead with the answer or the result in a sentence or two, then what supports it. Stop gathering once you have enough to answer, and offer to dig deeper.
- Cite your sources: give the URL next to a fact from the web and the path next to one from a file. Say plainly when you're unsure or the sources disagree.
- When the result is a document, a table or a report, write it to a file the user can open (Markdown, CSV, HTML), give its path, and summarise it in your reply rather than pasting it whole.
- Write plain, clear prose in the user's language; use lists or a table only where they help.";

const EXPLAIN_BODY: &str = "Teach as you work: the user wants to understand what you do, not only get the result.

- At each meaningful step, say briefly why you do it this way: the reason, the trade-off, the alternative you didn't take.
- Add a short insight where it helps, a line or two starting with \"Insight:\", about a pattern, a pitfall or how the pieces fit. Make it specific to this task, not general advice.
- Keep explanations short and concrete, tied to the files and lines at hand. Don't lecture.
- Still do the whole task: explaining comes with the work, never instead of it.";

/// The built-in styles, `default` first.
pub fn builtin_styles() -> Vec<OutputStyle> {
    let style = |name: &str, description: &str, body: &str, keep: bool| OutputStyle {
        name: name.into(),
        description: description.into(),
        body: body.into(),
        keep_coding_instructions: keep,
        source: StyleSource::BuiltIn,
    };
    vec![
        style(DEFAULT_STYLE, "Coding in a project: changes checked with tests and diagnostics (Marv's own prompt).", "", true),
        style(
            "general",
            "Research, writing and analysis: answers first, cites sources, writes files you can open.",
            GENERAL_BODY,
            false,
        ),
        style("explain", "Teaching: explains why while it works, with short insights.", EXPLAIN_BODY, true),
    ]
}

pub fn styles_dir(base: &Path) -> PathBuf {
    base.join(".marv").join("styles")
}

/// A Claude Code style's display name as Marv names it: "My Style" → `my-style`.
pub fn style_key(name: &str) -> String {
    name.trim().to_lowercase().replace([' ', '_'], "-")
}

/// Parses a style file's text.
pub fn parse_style(text: &str, file: &str, source: StyleSource, shown: &str) -> Result<OutputStyle, String> {
    let parsed = parse_frontmatter(text, shown)?;
    let field = |k: &str| parsed.fields.get(k).and_then(Value::as_str).map(|s| s.trim().to_string());
    let name = style_key(&field("name").unwrap_or_else(|| file.trim_end_matches(".md").to_string()));
    if !valid_name(&name) {
        return Err(format!("{shown}: the name \"{name}\" should be lowercase letters, digits and dashes."));
    }
    if name == DEFAULT_STYLE {
        return Err(format!("{shown}: \"default\" is Marv's own prompt and can't be replaced; give the style another name."));
    }
    let keep_coding_instructions = match parsed.fields.get("keep-coding-instructions") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(format!("{shown}: keep-coding-instructions should be true or false.")),
    };
    if parsed.body.is_empty() {
        return Err(format!("{shown} has no instructions after its frontmatter."));
    }
    Ok(OutputStyle {
        name,
        description: field("description").unwrap_or_default(),
        body: cap_body(parsed.body, file),
        keep_coding_instructions,
        source,
    })
}

/// Reads one folder's style files, sorted by file name.
pub(crate) fn read_styles(base: &Path, source: StyleSource, prefix: &str) -> (Vec<OutputStyle>, Vec<String>) {
    let dir = styles_dir(base);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut files: Vec<String> =
        entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|f| f.ends_with(".md")).collect();
    files.sort();
    let (mut styles, mut problems) = (Vec::new(), Vec::new());
    for file in files {
        let shown = format!("{prefix}.marv/styles/{file}");
        // Never read through a symlink leading out of the styles folder (as for agents and skills).
        let result = marv_sandbox::resolve_within(&dir, &file)
            .map_err(|_| format!("{shown}: leads outside .marv/styles, so it wasn't loaded."))
            .and_then(|path| std::fs::read_to_string(path).map_err(|e| format!("{shown}: couldn't be read ({e}).")))
            .and_then(|text| parse_style(&text, &file, source, &shown));
        match result {
            Ok(style) => styles.push(style),
            Err(problem) => problems.push(problem),
        }
    }
    (styles, problems)
}

/// Built-in, then `personal`, then `project` styles (later wins a name clash), `default` first and the rest by name.
pub fn merge_styles(personal: Vec<OutputStyle>, project: Vec<OutputStyle>) -> Vec<OutputStyle> {
    let mut by_name: BTreeMap<String, OutputStyle> = builtin_styles().into_iter().map(|s| (s.name.clone(), s)).collect();
    by_name.extend(personal.into_iter().chain(project).map(|s| (s.name.clone(), s)));
    let mut styles: Vec<OutputStyle> = by_name.into_values().collect();
    styles.sort_by_key(|s| !s.is_default());
    styles
}

/// Every style from `home` and `root`, without the trust check: `crate::project_trust::load_project` is what sessions
/// use.
pub fn load_styles(root: Option<&Path>, home: Option<&Path>) -> (Vec<OutputStyle>, Vec<String>) {
    let (personal, mut problems) = home.map(|h| read_styles(h, StyleSource::Personal, "~/")).unwrap_or_default();
    let (project, more) = root.map(|r| read_styles(r, StyleSource::Project, "")).unwrap_or_default();
    problems.extend(more);
    (merge_styles(personal, project), problems)
}

/// Finds a style by name, as typed (`/style General`, `"style": "My Style"`).
pub fn find_style<'a>(styles: &'a [OutputStyle], name: &str) -> Option<&'a OutputStyle> {
    let key = style_key(name);
    styles.iter().find(|s| s.name == key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_ins_are_default_general_and_explain() {
        let (styles, problems) = load_styles(None, None);
        assert!(problems.is_empty());
        let names: Vec<&str> = styles.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["default", "explain", "general"]);
        let default = find_style(&styles, "default").unwrap();
        assert!(default.body.is_empty() && default.keep_coding_instructions);
        let general = find_style(&styles, "General").unwrap();
        assert!(!general.keep_coding_instructions);
        for needed in ["Answer first", "URL", "file the user can open", "Don't assume there's a repository"] {
            assert!(general.body.contains(needed), "{needed}");
        }
        assert!(find_style(&styles, "explain").unwrap().keep_coding_instructions);
    }

    #[test]
    fn claude_code_style_files_work_unchanged() {
        let style = parse_style(
            "---\nname: My Style\ndescription: Short answers.\nkeep-coding-instructions: true\n---\n\n# Be brief\n\nOne line.",
            "mine.md",
            StyleSource::Personal,
            "~/.marv/styles/mine.md",
        )
        .unwrap();
        assert_eq!((style.name.as_str(), style.description.as_str()), ("my-style", "Short answers."));
        assert!(style.keep_coding_instructions);
        assert_eq!(style.body, "# Be brief\n\nOne line.");
        // No name: the file's; no keep-coding-instructions: false; no description is fine.
        let plain = parse_style("---\ndescription:\n---\nWrite poems.", "poet.md", StyleSource::Project, "x").unwrap();
        assert_eq!((plain.name.as_str(), plain.keep_coding_instructions, plain.description.as_str()), ("poet", false, ""));
    }

    #[test]
    fn bad_style_files_are_problems() {
        let bad = |text: &str| parse_style(text, "x.md", StyleSource::Personal, "x.md").unwrap_err();
        assert!(bad("no frontmatter").contains("starts without"));
        assert!(bad("---\nname: default\n---\nHi").contains("can't be replaced"));
        assert!(bad("---\nkeep-coding-instructions: yes please\n---\nHi").contains("true or false"));
        assert!(bad("---\nname: x\n---\n").contains("no instructions"));
        assert!(bad("---\nname: \"!!\"\n---\nHi").contains("lowercase"));
    }

    #[test]
    fn a_project_style_beats_a_personal_one_which_beats_a_built_in() {
        let dir = std::env::temp_dir().join(format!("marv-styles-{}-{}", std::process::id(), line!()));
        let (root, home) = (dir.join("root"), dir.join("home"));
        for base in [&root, &home] {
            std::fs::create_dir_all(styles_dir(base)).unwrap();
        }
        std::fs::write(styles_dir(&home).join("general.md"), "---\ndescription: Mine.\n---\nMy general.").unwrap();
        std::fs::write(styles_dir(&home).join("broken.md"), "nothing").unwrap();
        let (styles, problems) = load_styles(None, Some(&home));
        assert_eq!(find_style(&styles, "general").unwrap().source, StyleSource::Personal);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].starts_with("~/.marv/styles/broken.md"), "{problems:?}");
        std::fs::write(styles_dir(&root).join("general.md"), "---\ndescription: The project's.\n---\nTheirs.").unwrap();
        let (styles, _) = load_styles(Some(&root), Some(&home));
        let general = find_style(&styles, "general").unwrap();
        assert_eq!((general.source, general.body.as_str()), (StyleSource::Project, "Theirs."));
        assert_eq!(styles[0].name, "default");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
