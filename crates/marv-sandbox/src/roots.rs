//! The session's added folders (#307, `marv --add-dir`, `/add-dir`): folders beyond the project the file tools read
//! and change, and every sandboxed command may write, for the rest of the session.
//!
//! An added folder is a second project root, not a #98 `"writable"` folder: a repository is allowed (that's the point:
//! `--add-dir ../other-repo`), and inside it the same rules hold as in the project: its `.git` (and any nested one)
//! and its protected paths are read-only in the sandbox ([`added_mounts`]), and the edit tools ask for them every
//! time. So the refusals here are the ones that keep secrets and Marv's own folders out ([`check_root`]), judged once
//! on the canonical path when the folder is added (and again when a saved list is restored):
//! - `/`, the home folder or anything holding it, and a folder holding the project (start Marv there instead);
//! - any hidden top-level entry of the home (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.marv`, `~/.config`…), the entry,
//!   inside it or holding it (`writable::refuse_outside_git`, shared with #98), and Marv's config folder wherever
//!   `MARV_CONFIG_DIR` puts it;
//! - `~/Library` (macOS keychains, cookies, mail) and the home's masked secret folders (`home::HOME_MASKS`);
//! - a folder whose name is a secret's or an app's web storage (`protected::is_secret_name`,
//!   `home::secret_dir_name`), at any level;
//! - a folder on `PATH` or holding one (a script written there would run as a command, on the host too);
//! - Marv's runtime folders (the mesh's sockets) and `/proc`, `/sys`, `/dev`, `/run`;
//! - the project itself, or a folder in it (it's reachable already), except when the project is the home folder
//!   (home mode: `~/Projects/shop` added there becomes writable in the sandbox and gets its own "always");
//! - a folder already added, inside one, or holding one.
//!
//! Known limits: a folder is judged when it's added; a repository or secret planted deeper inside it later isn't
//! refused (its `.git` is still read-only for every command, found when each command starts). On macOS, Seatbelt
//! can't mount: an added folder's protected paths and `.git` are write-denied by path and by name, and a protected
//! name created there is found by the after-scan, as in the project.

use std::path::{Path, PathBuf};

use crate::home::{HOME_MASKS, secret_dir_name};
use crate::paths::{expand_home, normalize};
use crate::protected::{is_secret_name, nested_git_dirs, protected_mounts};

/// What [`check_root`] judges a folder against: the session's facts, all from the real environment.
#[derive(Debug, Clone, Copy)]
pub struct RootRules<'a> {
    /// The home folder (`Sandbox::home`).
    pub home: &'a Path,
    /// The project's root.
    pub project: &'a Path,
    /// Marv's config folder (`~/.marv` or `MARV_CONFIG_DIR`).
    pub config_dir: Option<&'a Path>,
    /// Marv's runtime folders (`runtime::runtime_paths`).
    pub runtime: &'a [PathBuf],
    /// `PATH`, as the host has it.
    pub path: &'a str,
}

/// [`RootRules`] from the real environment for a session in `project`: the home and Marv's config folder as the
/// sandbox finds them (`Sandbox::from_env`), the runtime folders, `PATH`. Never from a file in the project.
#[derive(Debug, Clone)]
pub struct HereRules {
    home: PathBuf,
    project: PathBuf,
    config_dir: Option<PathBuf>,
    runtime: Vec<PathBuf>,
    path: String,
}

impl HereRules {
    pub fn new(project: &Path) -> Self {
        let sandbox = crate::Sandbox::from_env(true);
        Self {
            home: sandbox.home,
            project: project.to_path_buf(),
            config_dir: sandbox.config_dir,
            runtime: crate::runtime_paths(&crate::runtime_env()),
            path: sandbox.path,
        }
    }

    pub fn rules(&self) -> RootRules<'_> {
        RootRules {
            home: &self.home,
            project: &self.project,
            config_dir: self.config_dir.as_deref(),
            runtime: &self.runtime,
            path: &self.path,
        }
    }
}

/// Folders of the system no added folder may be or be inside.
const SYSTEM: &[&str] = &["/proc", "/sys", "/dev", "/run"];

/// `entry` (as the person typed it: absolute, `~/…`, or relative to `cwd`) as a canonical folder that may be added
/// beside `existing` (canonical, already added), or why not, in a sentence that names the entry as typed.
pub fn check_root(entry: &str, cwd: &Path, rules: &RootRules, existing: &[PathBuf]) -> Result<PathBuf, String> {
    let shown = marv_core::printable(entry);
    let expanded = expand_home(entry.trim(), rules.home);
    let absolute = normalize(&if expanded.is_absolute() { expanded } else { cwd.join(expanded) });
    let real = std::fs::canonicalize(&absolute).map_err(|_| format!("\"{shown}\" doesn't exist."))?;
    if !real.is_dir() {
        return Err(format!("\"{shown}\" isn't a folder."));
    }
    let why = refusal(&real, rules, existing);
    why.map_or(Ok(real), |why| Err(format!("Can't add \"{shown}\": {why}.")))
}

/// Why the canonical folder `real` can't be added, or None.
fn refusal(real: &Path, rules: &RootRules, existing: &[PathBuf]) -> Option<String> {
    let real_home = std::fs::canonicalize(rules.home).unwrap_or_else(|_| rules.home.to_path_buf());
    let real_project = std::fs::canonicalize(rules.project).unwrap_or_else(|_| rules.project.to_path_buf());
    if let Some(why) = crate::writable::refuse_outside_git(real, rules.home, rules.project, rules.config_dir) {
        return Some(why);
    }
    if real == real_project {
        return Some("it is the project folder".into());
    }
    if real.starts_with(&real_project) && !crate::home_project(&real_project, &real_home) {
        return Some("it's inside the project, which Marv can reach already".into());
    }
    if let Some(system) = SYSTEM.iter().map(Path::new).find(|s| real.starts_with(s)) {
        return Some(format!("it's in {}, a system folder", system.display()));
    }
    // macOS keeps keychains, cookies, mail and app data in ~/Library; the masked folders hold logins and keys.
    let secret_folders = std::iter::once("Library").chain(HOME_MASKS.iter().copied()).map(|m| real_home.join(m));
    for folder in secret_folders {
        if real.starts_with(&folder) || folder.starts_with(real) {
            return Some(format!("it is, or holds, a folder of secrets ({})", folder.display()));
        }
    }
    let secret = real.components().filter_map(|c| c.as_os_str().to_str()).find(|n| is_secret_name(n) || secret_dir_name(n));
    if let Some(name) = secret {
        return Some(format!("\"{}\" is named like a secret", marv_core::printable(name)));
    }
    let on_path = std::env::split_paths(rules.path)
        .filter(|entry| entry.is_absolute())
        .map(|entry| std::fs::canonicalize(&entry).unwrap_or(entry))
        .find(|entry| entry.starts_with(real));
    if let Some(entry) = on_path {
        return Some(format!("it is, or holds, a folder on PATH ({}): a script there would run as a command", entry.display()));
    }
    let runtime = rules.runtime.iter().map(|d| crate::paths::real_with_missing(d).unwrap_or_else(|_| d.clone()));
    if runtime.into_iter().any(|r| r.starts_with(real) || real.starts_with(&r)) {
        return Some("Marv's runtime sockets live there".into());
    }
    if existing.iter().any(|e| e == real) {
        return Some("it's added already".into());
    }
    if let Some(other) = existing.iter().find(|e| real.starts_with(e) || e.starts_with(real)) {
        return Some(format!("it is inside, or holds, the added folder {}", other.display()));
    }
    None
}

/// What stays read-only inside an added folder for every sandboxed command, mounted on top of it: its protected
/// paths (`protected::protected_mounts`: `AGENTS.md`, `.envrc`, `.vscode/`, the hooks folder…), its own `.git` and
/// every nested `.git`. Unlike the project's `.git`, an added folder's is read-only even for an approved `git_write`
/// command: git runs a repository's hooks and config on the host, and nothing asked for this folder's.
pub fn added_mounts(root: &Path) -> Vec<PathBuf> {
    let mut mounts = protected_mounts(root);
    let git = root.join(".git");
    if std::fs::symlink_metadata(&git).is_ok_and(|m| !m.file_type().is_symlink()) {
        mounts.push(git);
    }
    mounts.extend(nested_git_dirs(root));
    mounts
}

/// The added folders still where they were added: each canonical path that still leads to itself (a folder replaced
/// by a symlink since is left out: the sandbox would bind wherever it leads).
pub fn still_there(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots.iter().filter(|r| std::fs::canonicalize(r).is_ok_and(|real| &real == *r && real.is_dir())).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::test_dir::TempDir;

    struct World {
        home: TempDir,
        project: PathBuf,
        config: PathBuf,
    }

    fn world(tag: &str) -> World {
        let home = TempDir::new(tag);
        let project = home.path().join("Projects/app");
        std::fs::create_dir_all(&project).unwrap();
        let config = home.path().join(".marv");
        std::fs::create_dir_all(&config).unwrap();
        World { home, project, config }
    }

    fn check(w: &World, entry: &str, path: &str, existing: &[PathBuf]) -> Result<PathBuf, String> {
        let rules = RootRules { home: w.home.path(), project: &w.project, config_dir: Some(&w.config), runtime: &[], path };
        check_root(entry, &w.project, &rules, existing)
    }

    #[test]
    fn a_sibling_repository_is_added_by_its_real_path() {
        let w = world("roots-ok");
        let other = w.home.path().join("Projects/other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        assert_eq!(check(&w, "../other", "", &[]).unwrap(), std::fs::canonicalize(&other).unwrap());
        assert_eq!(check(&w, "~/Projects/other/.", "", &[]).unwrap(), std::fs::canonicalize(&other).unwrap());
    }

    #[test]
    fn secrets_the_home_and_marvs_folders_are_refused() {
        let w = world("roots-refused");
        for dir in [".ssh", ".aws", ".gnupg", ".config/gh", "Library/Keychains", "Projects/app2/.env.d", "x/Local Storage"] {
            std::fs::create_dir_all(w.home.path().join(dir)).unwrap();
        }
        let home = w.home.path().display().to_string();
        for entry in
            ["/", "~", "~/", "~/.ssh", "~/.aws", "~/.gnupg", "~/.marv", "~/.config/gh", "~/Library", "~/Library/Keychains"]
        {
            let why = check(&w, entry, "", &[]).unwrap_err();
            assert!(why.starts_with("Can't add"), "{entry}: {why}");
        }
        assert!(check(&w, &format!("{home}/.."), "", &[]).is_err(), "a parent of the home");
        assert!(check(&w, "~/Projects/app2/.env.d", "", &[]).unwrap_err().contains("named like a secret"));
        assert!(check(&w, "~/x/Local Storage", "", &[]).unwrap_err().contains("named like a secret"));
        assert!(check(&w, "/proc", "", &[]).is_err());
        assert!(check(&w, "~/nowhere", "", &[]).unwrap_err().contains("doesn't exist"));
    }

    #[test]
    fn the_project_its_parents_path_folders_and_nesting_are_refused() {
        let w = world("roots-shape");
        std::fs::create_dir_all(w.project.join("src")).unwrap();
        let bin = w.home.path().join("tools/bin");
        std::fs::create_dir_all(&bin).unwrap();
        assert!(check(&w, ".", "", &[]).unwrap_err().contains("is the project folder"));
        assert!(check(&w, "src", "", &[]).unwrap_err().contains("inside the project"));
        assert!(check(&w, "~/Projects", "", &[]).unwrap_err().contains("holds the project"));
        let path = bin.display().to_string();
        assert!(check(&w, "~/tools", &path, &[]).unwrap_err().contains("PATH"));
        assert!(check(&w, "~/tools/bin", &path, &[]).unwrap_err().contains("PATH"));
        let tools = std::fs::canonicalize(w.home.path().join("tools")).unwrap();
        assert!(check(&w, "~/tools", "", std::slice::from_ref(&tools)).unwrap_err().contains("added already"));
        assert!(check(&w, "~/tools/bin", "", std::slice::from_ref(&tools)).unwrap_err().contains("added folder"));
    }

    #[test]
    fn in_the_home_folder_a_visible_folder_of_it_can_be_added() {
        let w = world("roots-home");
        let rules =
            RootRules { home: w.home.path(), project: w.home.path(), config_dir: Some(&w.config), runtime: &[], path: "" };
        let added = check_root("Projects/app", w.home.path(), &rules, &[]).unwrap();
        assert_eq!(added, std::fs::canonicalize(&w.project).unwrap());
        assert!(check_root(".marv", w.home.path(), &rules, &[]).is_err());
    }

    #[test]
    fn an_added_repositorys_git_and_protected_paths_stay_read_only() {
        let dir = TempDir::new("roots-mounts");
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(root.join("vendor/x/.git")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "x").unwrap();
        std::fs::write(root.join("src.rs"), "x").unwrap();
        let mounts = added_mounts(root);
        for path in [root.join(".git"), root.join("vendor/x/.git"), root.join("AGENTS.md")] {
            assert!(mounts.contains(&path), "{path:?} in {mounts:?}");
        }
        assert!(!mounts.contains(&root.join("src.rs")));
    }
}
