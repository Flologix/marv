//! The one setup behind every session that isn't the TUI's: `marv -p`, `marv acp` and `marv serve`. marv-rs only.
//!
//! Each used to turn the user's config into an SDK session on its own, and they drifted apart: `marv serve` had no
//! host door and no github tool, dropped `MARV_TAINTED`, and couldn't open a folder above the home folder;
//! `approveSandboxed` reached only the TUI (what was behind #361). Now what the config says is applied here, and an
//! entry point adds only what is its own: who approves and is asked, the mode, what it resumes, `-p`'s flags.
//!
//! - [`load`]: the config folder and file (Marv's old `~/.ekko` carried over) and the settings they resolve to.
//! - [`builder`]: the session builder. [`Attended::Yes`] is a person at the other end (an editor, a server's
//!   clients): what the TUI would ask is asked of them, so the doors that need a person each time are offered.
//!   [`Attended::No`] is `marv -p`: its `--approve` flags are the contract, so neither the host door nor
//!   `approveSandboxed` is on.
//! - `Config` is taken apart without a `..`: a new setting doesn't compile until someone decides here what it does.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use marv_session::SessionBuilder;
use marv_session::config::{Config, ConfigStore, Env, FileConfig, default_config_dir, migrate_legacy_config, resolve_config};
use marv_session::sdk::Store;
use marv_session::sources::Source;

/// Whether a person answers what the session asks, each time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attended {
    Yes,
    No,
}

/// What the environment and the user's config file say.
pub struct Loaded {
    /// The real environment only (docs/SECURITY.md): never a project's .env.
    pub env: Env,
    pub home: PathBuf,
    pub config_dir: PathBuf,
    pub file: Option<FileConfig>,
    pub config: Config,
}

/// Reads the config. `overrides` stand in for environment variables (`-m`, `--local-model`). `Err`: why, for the person.
pub fn load(overrides: &[(&str, Option<&String>)]) -> Result<Loaded, String> {
    let mut env: Env = std::env::vars().collect();
    let home = marv_session::paths::home_dir();
    let config_dir = default_config_dir(&env, &home);
    if !env.contains_key("MARV_CONFIG_DIR") {
        let _ = migrate_legacy_config(&home);
    }
    let file = ConfigStore::new(&config_dir)
        .load()
        .map_err(|e| format!("{e}\n\nFix the file, or delete it and run marv to set up again."))?;
    for (name, value) in overrides {
        if let Some(value) = value {
            env.insert((*name).into(), (*value).clone());
        }
    }
    let config = resolve_config(file.as_ref(), &env);
    Ok(Loaded { env, home, config_dir, file, config })
}

/// [`builder`]'s answer.
pub struct Setup {
    pub builder: SessionBuilder,
    /// What the config asked for and didn't get (an unknown scope, a refused folder, a project's hooks), for the
    /// person.
    pub problems: Vec<String>,
    /// Where a door's program (gh, herdr) is never taken from: the project and the sandbox's writable folders.
    pub outside: Vec<PathBuf>,
}

/// A session in `root` as the user's config says, saved so it can be resumed. `added`: `-p`'s `--add-dir`, checked.
/// `Err`: the configured provider can't be used, and why.
pub async fn builder(loaded: &Loaded, root: &Path, added: Vec<PathBuf>, attended: Attended) -> Result<Setup, String> {
    let Loaded { env, home, config_dir, file, config } = loaded;
    let provider = crate::headless::provider_option(config)?;
    let Config {
        // The provider's: `provider_option`, above.
        provider: _,
        model: _,
        base_url: _,
        api_key: _,
        api_key_source: _,
        context_length: _,
        auth_file: _,
        endpoint: _,
        thinking,
        reasoning_effort,
        compact_tokens,
        compaction,
        compact_tail_tokens,
        sandbox,
        yolo,
        approve_sandboxed,
        trajectories,
        diagnostics,
        checks,
        checkpoints,
        // The TUI's own: its prompt suggestions and update notice, and the mesh and radio only it joins by itself.
        suggestions: _,
        update_check: _,
        mesh_wake: _,
        mesh_radio: _,
        radio_titles: _,
        // `marv -p` sets the Herdr door itself. A server's or an editor's session isn't the pane Marv was started in.
        herdr_peers: _,
        mcp_tools,
        max_steps,
        formatter,
        approve,
        writable,
        style,
        image_model,
        images,
        answer_checkpoint,
        // Read from the same file by the SDK, with the db tool's connections and the person's secrets.
        web_search: _,
        notify,
    } = config;
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let person = attended == Attended::Yes;
    // The config's pre-approved scopes (#98) seed the session's "always" layer, never an approver, so a subagent doesn't
    // inherit the egress ones.
    let (seeds, mut problems) = marv_session::approvals::known_names(approve, "\"approve\" in your config");
    let (writable, refused) = crate::tui::resolve_writable(writable, home, &root, config_dir);
    problems.extend(refused);
    let outside: Vec<PathBuf> =
        std::iter::once(root.clone()).chain(writable.iter().cloned()).chain(added.iter().cloned()).collect();
    // gh with the user's login, when it's there (MARV_GITHUB=off hides it): reads run, writes ask.
    let github = marv_tools::github::github_wanted(env.get("MARV_GITHUB").map(String::as_str)) && {
        let pairs: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        marv_tools::github::github_remembered(pairs, &outside, marv_tools::github::AUTH_CHECK, config_dir).await
    };
    // Above the home folder yolo is off, as in the TUI: every change asks. `marv -p` has nobody to ask, so there the
    // SDK refuses the folder and says why.
    let yolo = *yolo && !(person && marv_session::sdk::no_yolo_reason(&root, home).is_some());
    let mut builder = SessionBuilder::new(root.clone(), provider)
        .sources(&[Source::User, Source::Project])
        .max_steps(*max_steps)
        .yolo(yolo)
        .persist(Store::Default)
        .trajectories(if *trajectories { Store::Default } else { Store::Off })
        .pre_approve(&seeds)
        .writable(writable)
        .added(added);
    let o = &mut builder.options;
    o.config_dir = Some(config_dir.clone());
    (o.host_commands, o.approve_sandboxed) = (person, person && *approve_sandboxed);
    (o.github, o.github_known) = (github, Some(github));
    (o.sandbox, o.thinking, o.diagnostics, o.checks, o.mcp_tools) = (*sandbox, *thinking, *diagnostics, *checks, *mcp_tools);
    o.reasoning_effort = *reasoning_effort;
    (o.compact_tokens, o.compaction, o.compact_tail_tokens) = (*compact_tokens, *compaction, *compact_tail_tokens);
    // #289: a person is waiting for the answer, as in the TUI; an unattended run gets the nudge only when asked for.
    o.answer_checkpoint = answer_checkpoint.unwrap_or(if person { marv_agent::agent::DEFAULT_ANSWER_CHECKPOINT } else { 0 });
    o.style = style.clone();
    o.image_model = image_model.clone();
    o.images = *images;
    o.formatter = formatter.clone();
    o.checkpoints = *checkpoints;
    // Started from a conversation that held untrusted text (MARV_TAINTED=1): only adds taint.
    o.tainted_at_start = marv_session::config::tainted_at_start(env);
    // Hooks from the user's own config file only (#108, #304); a project's naming some is told, never run.
    let user_config = ConfigStore::new(config_dir).path;
    let refused;
    (o.hooks, refused) = marv_session::hooks::session_start_hooks(&root, &user_config, file.as_ref());
    problems.extend(refused);
    o.event_hooks = marv_session::hooks::event_hooks(&user_config, file.as_ref());
    // #324: the user's own notification sinks. Nobody is at this terminal: every event goes out, and no bell.
    o.notify = notify.clone().map(|settings| marv_session::notify::Notifier::new(settings, false));
    Ok(Setup { builder, problems, outside })
}

/// For [`marv_session::sdk::SessionOptions::on_warning`] and the setup's problems: a line on stderr, after `who`.
pub fn to_stderr(who: &'static str) -> Arc<dyn Fn(String) + Send + Sync> {
    Arc::new(move |text: String| eprintln!("{who}: {}", marv_core::printable(&text)))
}
