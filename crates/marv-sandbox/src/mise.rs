//! marv-rs only: mise's shims don't work in the sandbox, so its tools' own folders go on `PATH` there.
//!
//! A shim (`~/.local/share/mise/shims/node`) is mise itself: it reads `~/.config/mise` to find which version to run,
//! and the stand-in home has no `~/.config/mise` (its `[env]` can hold secrets, so it isn't shown). The shim then failed
//! ("No version is set for shim: node"), or the system's `node` ran instead of the person's, and the model spent calls
//! on finding out. `mise bin-paths` names the folders the shims lead to; they are in the toolchain folder every command
//! sees already ([`crate::home`]).
//!
//! It runs once per process, on the host, in the home folder: the person's own config only. Never in the project,
//! whose `mise.toml` can run commands and which a command in the sandbox can change. A project with a mise config of its
//! own keeps the shims first: they read it in the sandbox too, and the person's versions would be the wrong ones there.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// mise answers in some 20 ms; one that hangs doesn't hold up the command.
const TIMEOUT: Duration = Duration::from_secs(2);

/// Files that set a project's own versions (mise's names, and those of the tools it reads).
const PROJECT_CONFIGS: &[&str] = &[
    "mise.toml",
    ".mise.toml",
    "mise.local.toml",
    ".mise.local.toml",
    "mise",
    ".mise",
    ".config/mise.toml",
    ".config/mise",
    ".tool-versions",
];

/// `path` for a command in `root`: with mise's shims on it, the folders they lead to come right before them.
pub fn sandbox_path(path: &str, root: &Path, home: &Path) -> String {
    let Some(shims) = shims_on(path) else { return path.into() };
    if has_own_config(root, home) {
        return path.into();
    }
    static BINS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    with_tools(path, &shims, BINS.get_or_init(|| bin_paths(path, root)))
}

fn shims_on(path: &str) -> Option<PathBuf> {
    path.split(':').map(PathBuf::from).find(|p| p.is_absolute() && p.ends_with("mise/shims"))
}

/// Whether `root`, or a folder it's in below the home folder, sets its own versions.
fn has_own_config(root: &Path, home: &Path) -> bool {
    root.ancestors().take_while(|dir| *dir != home).any(|dir| PROJECT_CONFIGS.iter().any(|name| dir.join(name).exists()))
}

/// Only folders of mise's own installs: nothing else gets onto the sandbox's `PATH` this way.
fn with_tools(path: &str, shims: &Path, bins: &[PathBuf]) -> String {
    let installs = shims.with_file_name("installs");
    let mut out: Vec<String> = Vec::new();
    for entry in path.split(':') {
        if Path::new(entry) == shims {
            let tools = bins.iter().filter(|b| b.starts_with(&installs) && !b.components().any(|c| c.as_os_str() == ".."));
            out.extend(tools.filter_map(|b| b.to_str()).filter(|b| !b.contains(':')).map(str::to_string));
        }
        out.push(entry.into());
    }
    out.join(":")
}

/// `mise bin-paths` for the person's own config; empty when there's no mise or it fails.
fn bin_paths(path: &str, root: &Path) -> Vec<PathBuf> {
    let Some(mise) = crate::host_env::host_program("mise", Some(path), &[root]) else { return Vec::new() };
    let Some(home) = crate::account_home() else { return Vec::new() };
    let child = Command::new(mise)
        .arg("bin-paths")
        .current_dir(&home)
        .env_clear()
        .envs(crate::host_env::host_env_now())
        .env("MISE_OFFLINE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return Vec::new() };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if started.elapsed() < TIMEOUT => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    }
    let mut text = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = std::io::Read::read_to_string(&mut out, &mut text);
    }
    text.lines().map(PathBuf::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shims_folders_come_before_them_and_nothing_from_elsewhere() {
        let shims = Path::new("/home/me/.local/share/mise/shims");
        let installs = "/home/me/.local/share/mise/installs";
        let path = format!("/home/me/bin:{}:/usr/bin", shims.display());
        assert_eq!(shims_on(&path).as_deref(), Some(shims));
        assert_eq!(shims_on("/usr/bin:mise/shims"), None, "a relative entry is the project's");
        let bins: Vec<PathBuf> = [
            format!("{installs}/node/26/bin"),
            "/tmp/evil".into(),
            format!("{installs}/../../evil"),
            format!("{installs}/uv/1:/tmp/evil"),
        ]
        .map(PathBuf::from)
        .into();
        assert_eq!(with_tools(&path, shims, &bins), format!("/home/me/bin:{installs}/node/26/bin:{}:/usr/bin", shims.display()));
        assert_eq!(with_tools(&path, shims, &[]), path);
    }

    #[test]
    fn a_project_with_its_own_versions_keeps_the_shims_first() {
        let home = std::env::temp_dir().join(format!("marv-mise-{}", std::process::id()));
        let (own, plain) = (home.join("own/pkg"), home.join("plain"));
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(home.join("own/.tool-versions"), "node 20\n").unwrap();
        // The person's own file, in the home folder, isn't the project's.
        std::fs::write(home.join(".tool-versions"), "node 26\n").unwrap();
        assert!(has_own_config(&own, &home));
        assert!(!has_own_config(&plain, &home));
        let path = "/x/mise/shims:/usr/bin";
        assert_eq!(sandbox_path(path, &own, &home), path);
        assert_eq!(sandbox_path("/usr/bin", &plain, &home), "/usr/bin");
        std::fs::remove_dir_all(&home).unwrap();
    }
}
