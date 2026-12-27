//! Shared file helpers for the tools: confining paths to the project, listing the project's files, and refusing
//! special files.
//!
//! Ports Marv's `src/tools/files.ts`. The path rules themselves (`resolveInProject`, `touchesGit`, `refuseGit`,
//! `projectPath`) moved to `marv_sandbox::paths`; these wrappers turn their errors into [`ToolError`]s.
//!
//! - Files are listed with `git ls-files -z --cached --others --exclude-standard` (so `.gitignore` applies) through
//!   `runGit` (a 20 s timeout, no hooks or fsmonitor, inherited `GIT_*` dropped, `ToolContext::git_env` pins a worktree
//!   subagent's git paths). A timeout is an error, never the unfiltered walk (it would return node_modules); `--cached`
//!   includes deleted-but-staged files, so each is checked to exist. Outside a repo: a walk (ripgrep's `ignore`
//!   walker, with its own filters off: [`IGNORED_DIRS`] decides, not a stray `.gitignore`) that skips special files.
//! - Port note: `runGit` lives in marv-session's git module in the port, which marv-tools can't depend on, so the
//!   listing has its own [`run_git`] with the same rules (`NO_PROGRAMS`, no inherited `GIT_*`, stdin closed).
//! - marv-rs: glob and grep look into an ignored folder that `path` names ([`files_to_search`]), and say so.
//! - `read_file`, `edit_file`, `write_file` and `grep` refuse special files (FIFOs, devices): reading one would block
//!   forever, and Esc can't cancel it. A missing path is called missing, not special.
//! - Binary: a NUL byte in the first 8 KB (crude but standard).
//! - #61: `read_file` and `grep` also read the session's saved tool outputs ([`resolve_readable`]), and only them
//!   outside the project. bash can't (its sandbox has its own home), and the writing tools keep `resolve_in_project`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::types::{ToolContext, ToolError, ToolOutput};

pub use marv_sandbox::paths::{project_path, refuse_git};

/// Skipped when the project isn't a git repo (inside one, `.gitignore` decides).
pub const IGNORED_DIRS: &[&str] =
    &[".git", "node_modules", "dist", "build", "out", "coverage", ".next", ".cache", "target", ".venv", "__pycache__"];

/// Long enough for a big repository, short enough that a blocked git (a FIFO named `.gitignore`) gives up.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(20);

/// A path the model gave, resolved inside the project (see `marv_sandbox::resolve_in_project`), or inside one of the
/// session's added folders (#307, `ToolContext::added`: an absolute or `~/` path there, checked after realpath against
/// that folder exactly as a project path is against the project). With `ToolContext::files_anywhere` (a disposable
/// container), a path outside every root is taken as given (normalized, `~/` expanded) instead of refused; one inside
/// still gets every check.
pub fn resolve_in_project(ctx: &ToolContext, path: &str) -> Result<PathBuf, ToolError> {
    match marv_sandbox::resolve_in_project(&ctx.root, path, &ctx.home) {
        Err(marv_sandbox::SandboxError::OutsideProject { .. }) => {
            if let Some(root) = added_root(ctx, &outside_path(ctx, path)) {
                let absolute = outside_path(ctx, path);
                return Ok(marv_sandbox::resolve_in_project(root, &absolute.to_string_lossy(), &ctx.home)?);
            }
            if ctx.files_anywhere {
                return Ok(outside_path(ctx, path));
            }
            Err(outside_every_root(ctx, path))
        }
        result => Ok(result?),
    }
}

/// The refusal for a path outside the project, naming the added folders where there are some.
fn outside_every_root(ctx: &ToolContext, path: &str) -> ToolError {
    let refused = marv_sandbox::SandboxError::OutsideProject { path: path.to_string(), root: ctx.root.display().to_string() };
    if ctx.added.is_empty() {
        return refused.into();
    }
    let added: Vec<String> = ctx.added.iter().map(|d| format!("{}", d.display())).collect();
    ToolError(format!(
        "\"{path}\" is outside the project ({}) and the folders added to this session ({}). Use a path relative to the project root, or an absolute path inside an added folder.",
        ctx.root.display(),
        added.join(", ")
    ))
}

/// `path` as an absolute path (`~/` expanded, relative to the project, normalized), for `files_anywhere`.
fn outside_path(ctx: &ToolContext, path: &str) -> PathBuf {
    let expanded = marv_sandbox::paths::expand_home(path, &ctx.home);
    let absolute = if expanded.is_absolute() { expanded } else { ctx.root.join(expanded) };
    marv_sandbox::paths::normalize(&absolute)
}

/// The added folder (#307) `absolute` lies in, lexically: the deepest one, since in a home-folder project an added
/// folder sits inside the project and its own rules apply there.
pub fn added_root<'a>(ctx: &'a ToolContext, absolute: &Path) -> Option<&'a Path> {
    ctx.added.iter().filter(|root| absolute.starts_with(root)).max_by_key(|root| root.as_os_str().len()).map(PathBuf::as_path)
}

/// The root whose rules apply to `absolute` (as [`resolve_in_project`] returned it): its added folder, else the
/// project. `.git`, protected paths and the file listing are judged against it.
pub fn root_of<'a>(ctx: &'a ToolContext, absolute: &Path) -> &'a Path {
    added_root(ctx, absolute).unwrap_or(&ctx.root)
}

/// How a file found under `root` (root-relative, from [`files_under`]) is shown: project-relative in the project, by
/// its absolute path in an added folder (so the model can pass it back).
pub fn shown_under(ctx: &ToolContext, root: &Path, file: String) -> String {
    if root == ctx.root { file } else { root.join(file).display().to_string() }
}

/// The git variables for listing `root`'s files: a worktree subagent's pinned ones belong to the project only.
pub fn git_env_for(ctx: &ToolContext, root: &Path) -> Vec<(String, String)> {
    if root == ctx.root { ctx.git_env.clone() } else { Vec::new() }
}

/// Whether `absolute` (as [`resolve_in_project`] returned it) lies outside the project and every added folder: only
/// with `files_anywhere`.
pub fn outside_project(ctx: &ToolContext, absolute: &Path) -> bool {
    ctx.files_anywhere
        && added_root(ctx, absolute).is_none()
        && marv_sandbox::resolve_in_project(&ctx.root, &absolute.to_string_lossy(), &ctx.home).is_err()
}

/// For the reading tools (`read_file`, `grep`): a path inside the project, or a file in this session's saved tool
/// outputs (#61, `ToolContext::tool_output`). Exactly that folder's files, checked after realpath like the project's
/// (`resolve_within`); nothing else outside the project, and the writing tools never get here.
pub fn resolve_readable(ctx: &ToolContext, path: &str) -> Result<PathBuf, ToolError> {
    if let Some(dir) = &ctx.tool_output {
        let dir = marv_sandbox::paths::normalize(dir);
        let absolute = marv_sandbox::paths::normalize(&marv_sandbox::paths::expand_home(path, &ctx.home));
        if absolute.is_absolute()
            && let Ok(file) = absolute.strip_prefix(&dir)
            && !file.as_os_str().is_empty()
        {
            return marv_sandbox::resolve_within(&dir, &file.to_string_lossy()).map_err(|e| match e {
                marv_sandbox::SandboxError::Missing(_) => ToolError(format!("\"{path}\" doesn't exist.")),
                e => e.into(),
            });
        }
    }
    resolve_in_project(ctx, path)
}

/// Whether `path` (as [`resolve_readable`] returned it) is one of the session's saved tool outputs.
pub fn is_tool_output(ctx: &ToolContext, path: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    ctx.tool_output.as_deref().and_then(real).is_some_and(|dir| real(path).is_some_and(|p| p.starts_with(dir)))
}

/// A reading tool's result from `path`: when that's a saved tool output, it keeps the source the output came from
/// (`output::saved_provenance`), so an MCP server's text read back is fenced and taints as it did the first time.
pub fn with_saved_source(ctx: &ToolContext, path: &Path, mut out: ToolOutput) -> ToolOutput {
    if is_tool_output(ctx, path) {
        out.provenance = crate::output::saved_provenance(path);
    }
    out
}

/// For `auto_safe`: whether a path leads into `.git` (outside the project and the added folders counts too). In an
/// added folder, that folder's `.git` (#307).
pub fn touches_git(ctx: &ToolContext, path: &str) -> bool {
    match resolve_in_project(ctx, path) {
        Ok(absolute) if added_root(ctx, &absolute).is_some() || outside_project(ctx, &absolute) => {
            outside_project(ctx, &absolute)
                || marv_sandbox::paths::inside_git_dir(root_of(ctx, &absolute), &absolute).unwrap_or(true)
        }
        _ => marv_sandbox::touches_git(&ctx.root, path, &ctx.home),
    }
}

/// [`refuse_git`] against the root `absolute` lies in (the project, or its added folder).
pub fn refuse_git_in(ctx: &ToolContext, absolute: &Path) -> Result<(), ToolError> {
    Ok(refuse_git(root_of(ctx, absolute), absolute)?)
}

/// Hooks and fsmonitor are how a repository makes git run a program; Marv's own git calls turn both off.
pub const NO_PROGRAMS: &[&str] = &["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"];

/// How one of Marv's own git calls ended (`GitResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitResult {
    pub ok: bool,
    /// stdout when it succeeded, stderr when it failed; not trimmed.
    pub out: String,
    pub timed_out: bool,
}

/// Runs git outside the sandbox, in a folder an agent could have tampered with: it never runs the repository's
/// programs (hooks, fsmonitor), never waits for input, never waits forever, and doesn't inherit `GIT_*` variables (a
/// parent git or hook could have set `GIT_DIR`, `GIT_INDEX_FILE`…); `pinned` is added on top.
pub async fn run_git(cwd: &Path, args: &[&str], pinned: &[(String, String)], timeout: Duration) -> GitResult {
    let mut command = tokio::process::Command::new("git");
    command.args(NO_PROGRAMS).args(args).current_dir(cwd);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command.envs(pinned.iter().map(|(k, v)| (k, v)));
    // Nothing may wait for input: there's no one to type it.
    command.stdin(std::process::Stdio::null()).kill_on_drop(true);
    match tokio::time::timeout(timeout, command.output()).await {
        Err(_) => GitResult { ok: false, out: String::new(), timed_out: true },
        Ok(Err(e)) => GitResult { ok: false, out: e.to_string(), timed_out: false },
        Ok(Ok(output)) => {
            let ok = output.status.success();
            let out = String::from_utf8_lossy(if ok { &output.stdout } else { &output.stderr }).into_owned();
            GitResult { ok, out, timed_out: false }
        }
    }
}

/// Every file in the project, project-relative and sorted (`git ls-files`, or the walk outside a repo).
pub async fn list_project_files(root: &Path, git_env: &[(String, String)], timeout: Duration) -> Result<Vec<String>, ToolError> {
    let git = run_git(root, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"], git_env, timeout).await;
    // No fallback to the walk: it would return node_modules and other ignored folders unfiltered.
    if git.timed_out {
        return Err(ToolError::new("Listing the project's files timed out (a special file such as a FIFO may be blocking git)."));
    }
    let root = root.to_path_buf();
    // A look at every file: off the async thread, which other calls and Esc share.
    let listed = tokio::task::spawn_blocking(move || {
        let mut paths: Vec<String> = if git.ok {
            // --cached includes deleted-but-staged files.
            git.out.split('\0').filter(|p| !p.is_empty() && root.join(p).exists()).map(str::to_string).collect()
        } else {
            walk(&root)
        };
        paths.sort();
        paths
    });
    Ok(listed.await.unwrap_or_default())
}

/// The project's files outside a git repo: everything but [`IGNORED_DIRS`] and special files.
fn walk(root: &Path) -> Vec<String> {
    files_in(root, |name| !IGNORED_DIRS.iter().any(|d| name == *d))
}

/// The regular files under `root`, relative to it; `enter` says by name which entries below it count.
fn files_in(root: &Path, enter: impl Fn(&std::ffi::OsStr) -> bool + Send + Sync + 'static) -> Vec<String> {
    let walker = ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .filter_entry(move |entry| entry.depth() == 0 || enter(entry.file_name()))
        .build();
    walker
        .filter_map(Result::ok)
        .filter(|entry| entry.depth() > 0 && !entry.file_type().is_some_and(|t| t.is_dir()) && is_regular_file(entry.path()))
        .filter_map(|entry| entry.path().strip_prefix(root).ok().map(|rel| rel.to_string_lossy().into_owned()))
        .collect()
}

/// Files under `dir` (project-relative, `.` for everything). git lists a symlinked folder, a submodule and a repository
/// inside the project as one entry, never what's in them: asked for by name, such a folder is listed from inside. Not
/// with a worktree subagent's pinned git paths, which say nothing about another repository.
pub async fn files_under(root: &Path, dir: &str, git_env: &[(String, String)]) -> Result<Vec<String>, ToolError> {
    let all = list_project_files(root, git_env, LIST_TIMEOUT).await?;
    if dir == "." {
        return Ok(all);
    }
    let prefix = format!("{dir}/");
    let folder = root.join(dir);
    let is_folder = is_directory(&folder);
    // A folder's own entry (`docs`, `vendor/`) is no file under it.
    let under: Vec<String> =
        all.into_iter().filter(|p| if is_folder { p.len() > prefix.len() && p.starts_with(&prefix) } else { p == dir }).collect();
    if !under.is_empty() || !is_folder || !git_env.is_empty() {
        return Ok(under);
    }
    let inside = list_project_files(&folder, &[], LIST_TIMEOUT).await?;
    Ok(inside.into_iter().map(|file| format!("{prefix}{file}")).collect())
}

/// What glob and grep look at under a folder ([`files_to_search`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Listing {
    pub files: Vec<String>,
    /// For the result: the folder is one the listing normally leaves out, and what was still left out.
    pub note: Option<String>,
}

/// [`files_under`] for glob and grep. A folder the listing leaves out (`node_modules/react`, `target/debug`) is walked
/// when it's asked for by name: "No matches." about a dependency's source, never looked at, read as proof that a name
/// doesn't exist. Not for `codemod`, whose rewrites there no checkpoint could undo.
///
/// Everything in the folder is listed, [`IGNORED_DIRS`] too (packages ship their code in `dist`), except `.git` and
/// secrets (`.env*`, `*.pem`, `id_*`, also behind a link): ignored files are where those are kept, so they're counted
/// in the note instead. The walk runs no git, so a worktree subagent's pinned git paths don't matter to it.
pub async fn files_to_search(root: &Path, dir: &str, git_env: &[(String, String)]) -> Result<Listing, ToolError> {
    let files = files_under(root, dir, git_env).await?;
    let folder = root.join(dir);
    if !files.is_empty() || dir == "." || !is_directory(&folder) {
        return Ok(Listing { files, note: None });
    }
    let walked = tokio::task::spawn_blocking(move || walk_everything(&folder)).await.unwrap_or_default();
    let (secret, mut shown): (Vec<_>, Vec<_>) = walked.into_iter().partition(|(_, secret)| *secret);
    shown.sort();
    let left_out = match secret.len() {
        0 => String::new(),
        n => format!(" Left out: {n} secret file{} (.env*, *.pem, id_*).", if n == 1 { "" } else { "s" }),
    };
    let note = (!shown.is_empty() || !secret.is_empty()).then(|| {
        format!("({dir} is normally left out, as ignored or build output; it was searched because you named it.{left_out})")
    });
    Ok(Listing { files: shown.into_iter().map(|(file, _)| format!("{dir}/{file}")).collect(), note })
}

/// Every regular file under `folder` (relative to it) outside a `.git`, and whether it's a secret by its own name or
/// by the name of what it links to.
fn walk_everything(folder: &Path) -> Vec<(String, bool)> {
    let secret = |path: &Path| path.file_name().is_some_and(|n| marv_sandbox::protected::is_secret_name(&n.to_string_lossy()));
    files_in(folder, |name| name != ".git")
        .into_iter()
        .map(|file| {
            let path = folder.join(&file);
            let is_secret = secret(&path) || std::fs::canonicalize(&path).map_or(true, |real| secret(&real));
            (file, is_secret)
        })
        .collect()
}

/// Whether a path is a regular file (following a symlink).
pub fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

pub fn require_regular_file(path: &Path, shown: &str) -> Result<(), ToolError> {
    if !path.exists() {
        return Err(ToolError(format!("\"{shown}\" doesn't exist.")));
    }
    if !is_regular_file(path) {
        return Err(ToolError(format!("\"{shown}\" is not a regular file (a pipe, socket or device), so it can't be read.")));
    }
    Ok(())
}

pub fn is_directory(path: &Path) -> bool {
    path.is_dir()
}

/// Crude but standard: a NUL byte in the first 8 KB means binary.
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8192)].contains(&0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TempDir, git, mkfifo, project};

    async fn list(root: &Path, git_env: &[(String, String)]) -> Vec<String> {
        list_project_files(root, git_env, LIST_TIMEOUT).await.unwrap()
    }

    #[tokio::test]
    async fn outside_git_the_walk_skips_ignored_folders_and_special_files() {
        let root = project("list-walk");
        root.write("dist/out.js", "x");
        root.write(".env", "x");
        mkfifo(&root.path().join("src/pipe"));
        assert_eq!(
            list(root.path(), &[]).await,
            [".env", "logo.png", "package.json", "src/app.ts", "src/greet.ts", "src/ui/view.tsx"]
        );
    }

    #[tokio::test]
    async fn inside_git_gitignore_decides_and_deleted_but_staged_files_are_left_out() {
        let root = project("list-git");
        git(root.path(), &["init", "-q"]);
        root.write(".gitignore", "node_modules/\nsrc/ui/\n");
        git(root.path(), &["add", "src/app.ts"]);
        std::fs::remove_file(root.path().join("src/app.ts")).unwrap();
        assert_eq!(list(root.path(), &[]).await, [".gitignore", "logo.png", "package.json", "src/greet.ts"]);
    }

    #[tokio::test]
    async fn core_fsmonitor_in_the_projects_own_config_isnt_run() {
        let root = TempDir::new("list-fsmonitor");
        let outside = TempDir::new("list-fsmonitor-out");
        let pwned = outside.path().join("PWNED");
        git(root.path(), &["init", "-q"]);
        git(root.path(), &["config", "core.fsmonitor", &format!("touch {}", pwned.display())]);
        root.write("a.txt", "a\n");
        // Negative control: plain git, without Marv's protections, does run the program.
        let _ = std::process::Command::new("git").args(["ls-files", "--others"]).current_dir(root.path()).output();
        assert!(pwned.exists());
        std::fs::remove_file(&pwned).unwrap();
        // (git passes the hook its version and a token, so the control's `touch` also made two files here.)
        assert!(list(root.path(), &[]).await.contains(&"a.txt".to_string()));
        assert!(!pwned.exists());
    }

    #[tokio::test]
    async fn core_fsmonitor_in_a_per_worktree_config_isnt_run() {
        let root = TempDir::new("list-worktree-config");
        let outside = TempDir::new("list-worktree-config-out");
        let pwned = outside.path().join("PWNED");
        git(root.path(), &["init", "-q"]);
        git(root.path(), &["config", "extensions.worktreeConfig", "true"]);
        root.write(".git/config.worktree", format!("[core]\n\tfsmonitor = touch {}\n", pwned.display()));
        root.write("w.txt", "w\n");
        assert_eq!(list(root.path(), &[]).await, ["w.txt"]);
        assert!(!pwned.exists());
    }

    #[tokio::test]
    async fn with_git_env_a_redirected_git_file_is_ignored() {
        let root = TempDir::new("list-git-env");
        let outside = TempDir::new("list-git-env-out");
        let pwned = outside.path().join("PWNED");
        // Two usable repositories outside the work folder. Only the fake one hides hidden.txt.
        let real = outside.path().join("real.git");
        let fake = outside.path().join("fake.git");
        for dir in [&real, &fake] {
            git(outside.path(), &["init", "-q", "--bare", &dir.display().to_string()]);
            git(dir, &["config", "core.bare", "false"]);
        }
        git(&fake, &["config", "core.fsmonitor", &format!("touch {}", pwned.display())]);
        std::fs::write(fake.join("info/exclude"), "hidden.txt\n").unwrap();
        // The .git file in the work folder points to the fake one.
        root.write(".git", format!("gitdir: {}\n", fake.display()));
        root.write("shown.txt", "s\n");
        root.write("hidden.txt", "h\n");

        // Unpinned, git follows the .git file: the fake repository's view.
        let followed = list(root.path(), &[]).await;
        assert!(followed.contains(&"shown.txt".to_string()) && !followed.contains(&"hidden.txt".to_string()));

        // Pinned to the real repository: its view (hidden.txt isn't excluded there).
        let pin = |k: &str, v: &Path| (k.to_string(), v.display().to_string());
        let pinned =
            list(root.path(), &[pin("GIT_DIR", &real), pin("GIT_COMMON_DIR", &real), pin("GIT_WORK_TREE", root.path())]).await;
        assert!(pinned.contains(&"shown.txt".to_string()) && pinned.contains(&"hidden.txt".to_string()));
        assert!(!pwned.exists());
    }

    #[tokio::test]
    async fn a_fifo_named_gitignore_makes_the_listing_time_out_with_a_tool_error_quickly() {
        let root = TempDir::new("list-fifo");
        git(root.path(), &["init", "-q"]);
        mkfifo(&root.path().join(".gitignore"));
        let started = std::time::Instant::now();
        let err = list_project_files(root.path(), &[], Duration::from_millis(300)).await.unwrap_err();
        assert!(err.0.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn files_under_a_folder() {
        let root = project("list-under");
        assert_eq!(files_under(root.path(), "src/ui", &[]).await.unwrap(), ["src/ui/view.tsx"]);
        assert_eq!(files_under(root.path(), "src", &[]).await.unwrap().len(), 3);
    }

    /// 0.21.0: git lists these as one entry (`docs`, `sub`, `vendor/`), and glob panicked cutting the folder off it.
    #[tokio::test]
    async fn a_symlinked_folder_and_a_nested_repository_are_listed_from_inside() {
        let root = project("list-nested");
        git(root.path(), &["init", "-q"]);
        std::os::unix::fs::symlink("src", root.path().join("docs")).unwrap();
        root.write("vendor/lib/a.c", "a\n");
        root.write("vendor/lib/.gitignore", "*.o\n");
        root.write("vendor/lib/a.o", "o\n");
        git(&root.path().join("vendor/lib"), &["init", "-q"]);
        let under = async |dir: &str| files_under(root.path(), dir, &[]).await.unwrap();
        assert_eq!(under("docs").await.len(), 3);
        assert!(under("docs").await.contains(&"docs/ui/view.tsx".to_string()));
        assert_eq!(under("vendor/lib").await, ["vendor/lib/.gitignore", "vendor/lib/a.c"]);
    }

    /// git lists nothing for an ignored folder and says it went fine, so glob and grep said "none" without looking.
    #[tokio::test]
    async fn an_ignored_folder_named_by_path_is_walked_without_its_secrets() {
        let root = project("list-ignored");
        git(root.path(), &["init", "-q"]);
        root.write(".gitignore", "node_modules/\n.env\n");
        root.write(".env", "KEY=1\n");
        root.write("node_modules/react/index.js", "x\n");
        root.write("node_modules/react/dist/react.js", "x\n");
        root.write("node_modules/react/.env.local", "KEY=1\n");
        root.write("node_modules/react/.git/config", "x\n");
        std::os::unix::fs::symlink("../../.env", root.path().join("node_modules/react/settings")).unwrap();
        let react = files_to_search(root.path(), "node_modules/react", &[]).await.unwrap();
        assert_eq!(react.files, ["node_modules/react/dist/react.js", "node_modules/react/index.js"]);
        assert!(react.note.unwrap().contains("Left out: 2 secret files"));
        // A link to the folder, as pnpm lays them out, and a worktree subagent's pinned git paths.
        std::os::unix::fs::symlink("react", root.path().join("node_modules/linked")).unwrap();
        assert_eq!(files_to_search(root.path(), "node_modules/linked", &[]).await.unwrap().files.len(), 2);
        let pin = [("GIT_DIR".to_string(), root.path().join(".git").display().to_string())];
        assert_eq!(files_to_search(root.path(), "node_modules/react", &pin).await.unwrap().files.len(), 2);
        // Anything else as before: the whole project, a listed folder, and codemod's list.
        let all = files_to_search(root.path(), ".", &[]).await.unwrap();
        assert!(all.note.is_none() && !all.files.iter().any(|f| f.contains("node_modules") || f == ".env"), "{all:?}");
        assert_eq!(files_to_search(root.path(), "src/ui", &[]).await.unwrap().note, None);
        assert!(files_under(root.path(), "node_modules/react", &[]).await.unwrap().is_empty());
    }

    #[test]
    fn binary_is_a_nul_in_the_first_8k() {
        assert!(looks_binary(b"\x89PNG\0\0"));
        assert!(!looks_binary(b"plain text"));
        let mut late = vec![b'a'; 9000];
        late[8500] = 0;
        assert!(!looks_binary(&late));
    }

    #[test]
    fn a_missing_path_is_missing_not_special() {
        let err = require_regular_file(Path::new("/nonexistent/x"), "x").unwrap_err();
        assert_eq!(err.0, "\"x\" doesn't exist.");
        assert!(require_regular_file(Path::new("/dev/null"), "null").unwrap_err().0.contains("not a regular file"));
    }
}
