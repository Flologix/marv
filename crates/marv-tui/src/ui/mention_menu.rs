//! The `@` picker's logic (#306, Claude Code's `@file`): which `@word` the cursor is in, the project paths that match
//! it, and what picking one types. The prompt ([`super::prompt_input`]) draws it as it draws the `/` menu and owns its
//! keys; the paths come from the engine (`SessionPort::list_mentions` → `UiEvent::MentionPaths`).
//!
//! - A mention starts with `@` at a word's start (the line's start, after a space or an opening bracket or quote),
//!   as the engine parses them (`marv_session::mentions`): `a@b.com` never opens the picker.
//! - Matching reuses the palette's [`fuzzy_score`]: the file's name first, then the whole path, then the path's letters
//!   in order; equal scores put the shorter path first. With nothing typed after the `@`, the top-level entries.
//! - Picking types `@path ` (a folder `@path/`, so its files come next), quoted as `@"a b.md" ` when it holds a space.

use super::command_palette::fuzzy_score;

/// At most this many matches show.
pub const SHOWN: usize = 8;

/// The mention the cursor is in: where its `@` is (in chars) and what's typed after it (a leading `"` dropped).
pub fn mention_at(value: &str, cursor: usize) -> Option<(usize, String)> {
    let chars: Vec<char> = value.chars().collect();
    let cursor = cursor.min(chars.len());
    let start = chars[..cursor].iter().rposition(|&c| c == '@')?;
    let before = start.checked_sub(1).map(|i| chars[i]);
    if !before.is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\'' | '`')) {
        return None;
    }
    let typed: String = chars[start + 1..cursor].iter().collect();
    // Inside a quote spaces are the path's; outside, they end the word.
    let query = match typed.strip_prefix('"') {
        // A closed quote: the mention is finished.
        Some(inner) if inner.contains(['"', '\n']) => return None,
        Some(inner) => inner.to_string(),
        None if typed.chars().any(char::is_whitespace) => return None,
        None => typed,
    };
    Some((start, query))
}

/// The paths matching `query`, best first, at most [`SHOWN`]. Indices into `paths`.
pub fn match_paths(query: &str, paths: &[String]) -> Vec<usize> {
    if query.is_empty() {
        // The top level: files and folders right in the project.
        return paths
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.trim_end_matches('/').contains('/'))
            .map(|(i, _)| i)
            .take(SHOWN)
            .collect();
    }
    let mut scored: Vec<(usize, u32)> = paths
        .iter()
        .enumerate()
        .filter_map(|(i, path)| {
            let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or(path);
            // Path words are joined by `/`, which the palette's word split doesn't know: the query is one word.
            let word = query.replace(char::is_whitespace, "");
            let score = fuzzy_score(&word, name, path).or_else(|| fuzzy_score(&word, path, ""))?;
            Some((i, score))
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| paths[a.0].len().cmp(&paths[b.0].len())).then(a.0.cmp(&b.0)));
    scored.into_iter().take(SHOWN).map(|(i, _)| i).collect()
}

/// What picking `path` types in place of the `@word`.
pub fn mention_text(path: &str) -> String {
    let spaced = path.chars().any(char::is_whitespace);
    match (spaced, path.ends_with('/')) {
        (true, _) => format!("@\"{path}\" "),
        (false, true) => format!("@{path}"),
        (false, false) => format!("@{path} "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_mention_under_the_cursor_only_at_a_word_start() {
        assert_eq!(mention_at("@", 1), Some((0, String::new())));
        assert_eq!(mention_at("look at @src/ma", 15), Some((8, "src/ma".into())));
        assert_eq!(mention_at("(@a", 3), Some((1, "a".into())));
        assert_eq!(mention_at("mail a@b.com", 12), None);
        assert_eq!(mention_at("@src/a.rs done", 14), None); // past the word
        assert_eq!(mention_at("@\"my no", 7), Some((0, "my no".into())));
        assert_eq!(mention_at("@\"my notes.md\" x", 16), None);
        assert_eq!(mention_at("@\"my notes.md\"", 14), None);
        assert_eq!(mention_at("no mention here", 5), None);
    }

    fn list() -> Vec<String> {
        ["Cargo.toml", "README.md", "src/", "src/app.rs", "src/main.rs", "src/ui/", "src/ui/main_view.rs", "tests/app.rs"]
            .into_iter()
            .map(String::from)
            .collect()
    }

    #[test]
    fn matches_names_first_then_paths_shorter_first() {
        let paths = list();
        let names = |q: &str| match_paths(q, &paths).into_iter().map(|i| paths[i].as_str()).collect::<Vec<_>>();
        assert_eq!(names(""), ["Cargo.toml", "README.md", "src/"]);
        assert_eq!(names("main")[..2], ["src/main.rs", "src/ui/main_view.rs"]);
        assert_eq!(names("app")[..2], ["src/app.rs", "tests/app.rs"]);
        assert_eq!(names("src/ui")[0], "src/ui/");
        assert_eq!(names("srcmain")[0], "src/main.rs"); // letters in order over the path
        assert!(names("zzz").is_empty());
    }

    #[test]
    fn picking_types_the_path_quoted_when_spaced() {
        assert_eq!(mention_text("src/a.rs"), "@src/a.rs ");
        assert_eq!(mention_text("src/"), "@src/");
        assert_eq!(mention_text("my notes.md"), "@\"my notes.md\" ");
    }
}
