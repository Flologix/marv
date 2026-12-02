//! The folders added to a project's sessions (#307, `marv --add-dir`, `/add-dir`), saved per project in Marv's own
//! config folder so the next start of that project restores them.
//!
//! ```text
//! ~/.marv/added-dirs.json  { "<project key>": ["/home/me/Projects/other", …] }
//! ```
//!
//! Only Marv's config folder holds this list: no file in the project can add a folder (a cloned repository naming
//! `~/.ssh` there would be a way out), and the config folder is hidden from every sandboxed command, so the model can't
//! write it either. Each saved folder is checked again when it's restored (`marv_sandbox::roots::check_root`): one
//! that's gone or now refused is left out and said. The file is schema-checked: valid JSON of the wrong shape restores
//! nothing. `marv -p` neither restores nor saves (a run's reach is its flags).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use marv_sandbox::roots::{RootRules, check_root};

/// The file's name, in the config folder (beside `project-trust.json`).
pub const ADDED_DIRS_FILE: &str = "added-dirs.json";

/// Project key → its added folders (canonical paths).
type Saved = BTreeMap<String, Vec<PathBuf>>;

/// One project's entry in the saved list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedDirs {
    pub path: PathBuf,
    pub project_key: String,
}

impl AddedDirs {
    /// The project at `root`'s entry in `config_dir`'s file.
    pub fn new(config_dir: &Path, root: &Path) -> Self {
        Self { path: config_dir.join(ADDED_DIRS_FILE), project_key: crate::paths::project_key(root) }
    }

    fn read_all(&self) -> Saved {
        std::fs::read_to_string(&self.path).ok().and_then(|t| serde_json::from_str::<Saved>(&t).ok()).unwrap_or_default()
    }

    /// The project's saved folders as saved (not checked: see [`restore`]).
    pub fn read(&self) -> Vec<PathBuf> {
        self.read_all().remove(&self.project_key).unwrap_or_default()
    }

    /// Saves `dirs` as the project's list (none: the entry goes), 0600.
    pub async fn save(&self, dirs: &[PathBuf]) -> std::io::Result<()> {
        let mut all = self.read_all();
        if dirs.is_empty() {
            all.remove(&self.project_key);
        } else {
            all.insert(self.project_key.clone(), dirs.to_vec());
        }
        let text = serde_json::to_string_pretty(&all).map_err(std::io::Error::other)?;
        marv_fs::write_private(&self.path, &text).await
    }
}

/// The folders to start with: the saved ones, then `flags` (`--add-dir`, as typed, relative to `cwd`), each checked
/// against the rules and the ones before it. The accepted folders, and a line per one left out.
pub fn restore(saved: &[PathBuf], flags: &[String], cwd: &Path, rules: &RootRules) -> (Vec<PathBuf>, Vec<String>) {
    let (mut accepted, mut problems) = (Vec::<PathBuf>::new(), Vec::new());
    for dir in saved {
        match check_root(&dir.to_string_lossy(), cwd, rules, &accepted) {
            Ok(real) => accepted.push(real),
            Err(why) => problems.push(format!("A saved added folder was left out. {why}")),
        }
    }
    for flag in flags {
        match check_root(flag, cwd, rules, &accepted) {
            Ok(real) => accepted.push(real),
            // The same folder saved and passed again is no problem.
            Err(_)
                if std::fs::canonicalize(cwd.join(marv_sandbox::paths::expand_home(flag, rules.home)))
                    .is_ok_and(|r| accepted.contains(&r)) => {}
            Err(why) => problems.push(why),
        }
    }
    (accepted, problems)
}

/// The one startup line naming the session's added folders (#307), or None without any.
pub fn startup_line(dirs: &[PathBuf], home: &Path) -> Option<String> {
    (!dirs.is_empty()).then(|| {
        let shown: Vec<String> = dirs.iter().map(|d| marv_core::printable(&crate::paths::shorten_home(d, home))).collect();
        format!("Also working in: {}", shown.join(", "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("marv-added-{tag}-{}-{}", std::process::id(), marv_fs::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[tokio::test]
    async fn the_list_is_per_project_and_restored_checked() {
        let base = temp("store");
        let (home, config) = (base.join("home"), base.join("home/.marv"));
        let (project, other) = (home.join("Projects/app"), home.join("Projects/other"));
        for dir in [&config, &project, &other, &home.join(".ssh")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let store = AddedDirs::new(&config, &project);
        store.save(&[other.clone(), home.join(".ssh")]).await.unwrap();
        assert!(AddedDirs::new(&config, &other).read().is_empty(), "another project's list is its own");
        let rules = RootRules { home: &home, project: &project, config_dir: Some(&config), runtime: &[], path: "" };
        let (dirs, problems) = restore(&store.read(), &["../other".into()], &project, &rules);
        assert_eq!(dirs, std::slice::from_ref(&other), "a refused saved folder is left out, a repeated flag is no problem");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains(".ssh"), "{problems:?}");
        store.save(&[]).await.unwrap();
        assert!(store.read().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}
