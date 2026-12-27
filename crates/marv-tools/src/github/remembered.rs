//! gh's last "logged in", kept between starts, so a start needn't wait for GitHub to hear it again (marv-rs only: Marv
//! asks at every start).
//!
//! `<config dir>/gh-auth.json` holds when gh said yes and a hash of what the answer depends on: which gh, its
//! hosts.yml (login and logout rewrite it) and the token variables. No token is in it. Only a yes is kept: an old one
//! just offers a tool whose calls then fail with gh's own error (as offline, where hosts.yml decides), and every write
//! still asks; an old no would hide the tool from someone who is logged in.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Env, GH_TOKENS, ask_gh, hosts_file, hosts_listed, var, which};

pub const FILE: &str = "gh-auth.json";
const FRESH: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Serialize, Deserialize)]
struct LoggedIn {
    /// [`key`] when gh said yes.
    key: String,
    /// Unix seconds.
    at: u64,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// What a yes depends on, hashed: any of it changing asks gh again.
fn key(gh: &Path, env: &[(String, String)]) -> String {
    let hosts = hosts_file(env);
    let stat = std::fs::metadata(&hosts).ok().map(|m| (m.len(), m.modified().ok()));
    let vars = GH_TOKENS.iter().chain(&["GH_HOST"]).map(|name| var(env, name));
    let hash = Sha256::digest(format!("{:?}", (gh, hosts, stat, vars.collect::<Vec<_>>())));
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn kept(file: &Path, key: &str) -> bool {
    let read = std::fs::read_to_string(file).ok().and_then(|text| serde_json::from_str::<LoggedIn>(&text).ok());
    // A time ahead of the clock isn't fresh.
    read.is_some_and(|l| l.key == key && now().checked_sub(l.at).is_some_and(|age| age < FRESH.as_secs()))
}

/// Asks gh and keeps its answer. `None`: it didn't answer in time, which changes nothing.
async fn ask(gh: &Path, env: &[(String, String)], file: &Path, key: String, timeout: Duration) -> Option<bool> {
    let answer = ask_gh(gh, env, timeout).await;
    match answer {
        Some(true) => {
            if let Ok(text) = serde_json::to_string(&LoggedIn { key, at: now() }) {
                // It only saves time: a folder that can't be written means asking again.
                let _ = marv_fs::private_file::write_private(file, &text).await;
            }
        }
        Some(false) => {
            let _ = std::fs::remove_file(file);
        }
        None => {}
    }
    answer
}

/// [`super::github_available`], answered at once where gh said yes to the same login within a day; gh is then asked in
/// the background, for the next start (this session's tool list is fixed: the prompt cache). A run that ends first
/// (a short `marv -p`) leaves the entry as it was, so gh is asked properly once a day at the least.
pub async fn github_remembered(env: Env, outside: &[PathBuf], timeout: Duration, config_dir: &Path) -> bool {
    // The same rule as ever for where gh may come from, before anything remembered counts.
    let Some(gh) = which("gh", var(&env, "PATH"), outside) else { return false };
    let file = config_dir.join(FILE);
    let key = key(&gh, &env);
    if kept(&file, &key) {
        tokio::spawn(async move { ask(&gh, &env, &file, key, timeout).await });
        return true;
    }
    match ask(&gh, &env, &file, key, timeout).await {
        Some(answer) => answer,
        None => hosts_listed(&env),
    }
}
