//! `marv plugin …` (#313): install, list, remove and switch plugins from a shell (`marv_session::plugins` does the
//! work; `/plugin` is the same inside Marv).
//!
//! - `add` shows everything the plugin adds, then asks on the terminal. Without one (a script, CI) nothing can ask,
//!   so a plugin with hooks or MCP servers, which run commands as the person, needs `--yes`; it's refused otherwise
//!   and nothing is written. A plugin with only skills, commands and agent types installs after it's shown.
//! - The config folder is `~/.marv` or `MARV_CONFIG_DIR`, as everywhere.

use std::io::{BufRead, IsTerminal, Write};

use marv_session::config::{Env, default_config_dir};
use marv_session::plugins::{self, PluginCommand};

/// What `marv plugin add` does once it has shown the plugin.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Install,
    Ask,
    Refuse,
}

fn next(runs_commands: bool, yes: bool, terminal: bool) -> Next {
    match (yes, terminal, runs_commands) {
        (true, _, _) => Next::Install,
        (false, true, _) => Next::Ask,
        (false, false, false) => Next::Install,
        (false, false, true) => Next::Refuse,
    }
}

pub async fn run(command: PluginCommand) -> i32 {
    let env: Env = std::env::vars().collect();
    let config_dir = default_config_dir(&env, &marv_session::paths::home_dir());
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let say = |text: String| eprintln!("{text}");
    let result = match command {
        PluginCommand::Add { source, yes } => add(&config_dir, &source, &cwd, yes, &say).await,
        other => plugins::run(&config_dir, &other, &cwd, &say).await,
    };
    match result {
        Ok(text) => {
            // The texts are Markdown for the TUI: plain in a shell.
            println!("{}", text.replace("**", "").replace("*(", "(").replace(")*", ")").replace('`', ""));
            0
        }
        Err(text) => {
            eprintln!("marv: {text}");
            1
        }
    }
}

async fn add(
    config_dir: &std::path::Path,
    source: &str,
    cwd: &std::path::Path,
    yes: bool,
    say: &(dyn Fn(String) + Send + Sync),
) -> Result<String, String> {
    let prepared = plugins::prepare(config_dir, source, cwd, say).await?;
    eprintln!("{}\n", prepared.summary());
    let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    match next(prepared.runs_commands(), yes, terminal) {
        Next::Install => {}
        Next::Refuse => {
            return Err(format!(
                "Not installed: {} has hooks or MCP servers, which run commands as you. Read the list above, then add --yes to install it.",
                prepared.name()
            ));
        }
        Next::Ask => {
            eprint!("Install {}? [y/N] ", prepared.name());
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            let _ = std::io::stdin().lock().read_line(&mut answer);
            if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
                return Err(format!("Not installed: {}.", prepared.name()));
            }
        }
    }
    plugins::install(config_dir, prepared).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_and_mcp_servers_need_a_yes_without_a_terminal() {
        assert_eq!(next(true, false, false), Next::Refuse);
        assert_eq!(next(true, true, false), Next::Install);
        assert_eq!(next(false, false, false), Next::Install);
        assert_eq!(next(true, false, true), Next::Ask);
        assert_eq!(next(false, false, true), Next::Ask);
    }
}
