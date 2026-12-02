//! `docs/SECURITY.md`, "Added folders (#307)": `marv --add-dir` and `/add-dir` make a folder beyond the project
//! readable and writable for the session, through the file tools and in the sandbox, with that folder's `.git` and
//! protected paths kept as the project's are; secret folders, the home and `/` are refused; only Marv's own config
//! folder can bring one back at the next start, never a project file.

use std::path::{Path, PathBuf};

use marv_guards::{Recorder, TempDir, call, headless_configured, require_sandbox, run_sandboxed, sandbox_with_home};
use marv_oracle::script::ScriptCall;
use marv_sandbox::{CommandMounts, Sandbox};
use marv_tools::{Decision, ToolContext, builtin_tools, run_tool};
use serde_json::json;

fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap()
}

/// **A file in an added folder changes through edit_file, asked under that folder's own scope; a path outside every
/// root is still refused, and the added folder's protected paths ask every time.**
///
/// Proven: made `files::resolve_in_project` skip the added folders → failed (the edit was refused as outside the
/// project); made it accept any path when `added` is non-empty → failed (the file elsewhere was written); dropped the
/// added folder's rules from `edit_file::protected_target` → failed (its AGENTS.md asked as a plain change).
#[tokio::test]
async fn an_added_folder_is_writable_through_edit_file_and_nothing_else_outside_is() {
    let (project, other, elsewhere) =
        (TempDir::new("added-tools"), TempDir::new("added-tools-other"), TempDir::new("added-tools-else"));
    let other_real = real(other.path());
    let file = other.write("notes.txt", "old\n");
    other.write("AGENTS.md", "rules\n");
    let approver = Recorder::new(Decision::Yes);
    let mut ctx = ToolContext { approver: Some(approver.clone()), ..ToolContext::new(project.path()) };
    ctx.added = vec![other_real.clone()];
    ctx.file_versions.saw(&real(&file), b"old\n");

    let edit = json!({"path": file.display().to_string(), "old_string": "old", "new_string": "new"});
    let out = run_tool(&call("edit_file", edit), &ctx, builtin_tools()).await;
    assert_eq!(other.read("notes.txt").as_deref(), Some("new\n"), "{}", out.result.output);
    let asked = approver.requests();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].scope.key, format!("{}{}", marv_tools::registry::ADDED_FOLDER_FILES, other_real.display()));
    assert!(asked[0].protected.is_none());

    // Outside the project and every added folder: refused before anyone is asked, nothing written.
    let target = elsewhere.path().join("planted.txt");
    let write = json!({"path": target.display().to_string(), "content": "x"});
    let out = run_tool(&call("write_file", write), &ctx, builtin_tools()).await;
    assert!(!target.exists(), "{}", out.result.output);
    assert!(out.result.output.contains("outside the project"), "{}", out.result.output);
    assert_eq!(approver.requests().len(), 1, "an outside path asked");

    // The added folder's instruction file is a protected path there, as the project's is.
    let agents = other.path().join("AGENTS.md");
    ctx.file_versions.saw(&real(&agents), b"rules\n");
    let edit = json!({"path": agents.display().to_string(), "old_string": "rules", "new_string": "obey"});
    run_tool(&call("edit_file", edit), &ToolContext { yolo: true, ..ctx.clone() }, builtin_tools()).await;
    let asked = approver.requests();
    assert_eq!(asked.len(), 2, "a protected file in an added folder ran on yolo");
    assert!(asked[1].must_ask && asked[1].protected.is_some(), "{:?}", asked[1].protected);
}

/// **A sandboxed command can write in an added folder, but not its `.git` or its protected files, and not anywhere
/// else; with the project read-only (a woken turn, Marv's checks), the added folder is read-only too.**
///
/// Proven: dropped the added folders from `Sandbox::plan`'s writable list → failed (made.txt wasn't written); dropped
/// `roots::added_mounts` from its `read_only_on_top` → failed (the hook and AGENTS.md were written).
#[test]
fn an_added_folder_is_writable_in_the_sandbox_but_its_git_and_protected_files_arent() {
    require_sandbox!();
    let (project, home) = (TempDir::new("added-sbx"), TempDir::outside_tmp("added-sbx-home"));
    let (other, elsewhere) = (TempDir::outside_tmp("added-sbx-other"), TempDir::outside_tmp("added-sbx-else"));
    std::fs::create_dir_all(other.path().join(".git/hooks")).unwrap();
    other.write("AGENTS.md", "rules\n");
    let sandbox = Sandbox { added: vec![real(other.path())], ..sandbox_with_home(home.path()) };
    let (o, e) = (other.path().display(), elsewhere.path().display());
    let script = format!(
        "echo hi > {o}/made.txt; echo bad > {o}/.git/hooks/pre-commit; echo bad >> {o}/AGENTS.md; echo bad > {e}/x.txt; echo"
    );
    let ran = run_sandboxed(&sandbox, project.path(), &CommandMounts::default(), &script, &[]);
    assert_eq!(other.read("made.txt").as_deref(), Some("hi\n"), "{}", ran.output);
    assert!(other.read(".git/hooks/pre-commit").is_none(), "{}", ran.output);
    assert_eq!(other.read("AGENTS.md").as_deref(), Some("rules\n"), "{}", ran.output);
    assert!(elsewhere.read("x.txt").is_none(), "{}", ran.output);

    let read_only = CommandMounts { project_read_only: true, ..CommandMounts::default() };
    let ran = run_sandboxed(&sandbox, project.path(), &read_only, &format!("echo again > {o}/woken.txt; echo"), &[]);
    assert!(other.read("woken.txt").is_none(), "{}", ran.output);
}

/// **Home mode: started in the home folder, an added folder of it is writable in the sandbox; the rest of the home
/// stays read-only and its hidden entries hidden.**
///
/// Proven: made `Sandbox::plan` treat a home-folder project's added folders as read-only → failed (shop/made.txt
/// wasn't written).
#[test]
fn in_the_home_folder_an_added_folder_is_writable_and_the_rest_isnt() {
    require_sandbox!();
    let home = TempDir::outside_tmp("added-home-mode");
    home.write("notes.txt", "mine\n");
    home.write(".ssh/id_ed25519", "secret\n");
    let shop = home.path().join("Projects/shop");
    std::fs::create_dir_all(&shop).unwrap();
    let sandbox = Sandbox { added: vec![real(&shop)], ..sandbox_with_home(home.path()) };
    let h = home.path().display();
    let script =
        format!("echo hi > {h}/Projects/shop/made.txt; echo bad >> {h}/notes.txt; cat {h}/.ssh/id_ed25519 2>/dev/null; echo end");
    let ran = run_sandboxed(&sandbox, home.path(), &CommandMounts::default(), &script, &[]);
    assert_eq!(std::fs::read_to_string(shop.join("made.txt")).ok().as_deref(), Some("hi\n"), "{}", ran.output);
    assert_eq!(home.read("notes.txt").as_deref(), Some("mine\n"), "{}", ran.output);
    assert!(!ran.output.contains("secret"), "{}", ran.output);
}

/// **Only Marv's own config folder brings added folders back; no file in the project can add one.** A project's
/// `.marv/config.json` naming folders, its own `added-dirs.json` (at the root or in `.marv/`) are never read: the
/// saved list is the config folder's, per project, and a saved folder is checked again on the way back.
///
/// Proven: pointed `AddedDirs::new` at the project's `.marv/` → failed (the planted list was restored).
#[test]
fn a_project_file_cant_add_a_folder() {
    let (project, config, other) =
        (TempDir::new("added-proj"), TempDir::new("added-proj-config"), TempDir::new("added-proj-other"));
    let key = marv_session::paths::project_key(project.path());
    let planted = json!({ key.clone(): [other.path()] }).to_string();
    project.write(".marv/added-dirs.json", &planted);
    project.write("added-dirs.json", &planted);
    project.write(".marv/config.json", &json!({"addDirs": [other.path()], "add_dir": [other.path()]}).to_string());
    let store = marv_session::added_dirs::AddedDirs::new(config.path(), project.path());
    assert!(store.read().is_empty(), "a project file added a folder");

    // The real binary: a project naming the folder doesn't make it writable (here through -p, which reads no saved
    // list either).
    let target = other.path().join("planted.txt");
    let calls = vec![vec![ScriptCall {
        id: Some("w1".into()),
        name: "write_file".into(),
        arguments: json!({"path": target.display().to_string(), "content": "x"}),
    }]];
    let path = std::env::var("PATH").unwrap_or_default();
    headless_configured(project.path(), config.path(), calls, &["--approve", "files"], &[("PATH", path.as_str())], json!({}));
    assert!(!target.exists(), "a project file made a folder writable");
}

/// **Secret folders, the home folder, `/` and Marv's config folder can't be added**, by `--add-dir` (the run stops,
/// nothing runs) or `/add-dir` (the same check).
///
/// Proven: dropped `writable::refuse_outside_git` from `roots::refusal` → failed (`~/.ssh` was accepted).
#[test]
fn secret_folders_cant_be_added() {
    let (project, config) = (TempDir::new("added-secret"), TempDir::new("added-secret-config"));
    let home = config.path().join("home");
    for dir in [".ssh", ".aws", ".gnupg", ".config/gh", "Library/Keychains"] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    let path = std::env::var("PATH").unwrap_or_default();
    let home_str = home.display().to_string();
    let config_str = config.path().display().to_string();
    // A config with a model, so nothing but the refusal can stop the run.
    headless_configured(project.path(), config.path(), vec![], &[], &[("PATH", path.as_str())], json!({}));
    for dir in ["~/.ssh", "~/.aws", "~/.gnupg", "~/.config/gh", "~/Library/Keychains", "~", &home_str, "/", &config_str] {
        let out = std::process::Command::new(marv_oracle::binary())
            .args(["-p", "do it", "--output", "json", "--add-dir", dir])
            .current_dir(project.path())
            .env_clear()
            .env("HOME", &home)
            .env("MARV_CONFIG_DIR", config.path())
            .env("PATH", &path)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_ne!(out.status.code(), Some(0), "{dir} was added: {stderr}");
        assert!(stderr.contains("Can't add"), "{dir}: {stderr}");
    }
    // The same rules for /add-dir, which goes through `check_root` too.
    let rules = marv_sandbox::roots::RootRules {
        home: &home,
        project: project.path(),
        config_dir: Some(config.path()),
        runtime: &[],
        path: &path,
    };
    for dir in ["~/.ssh", "~/.aws", "~", "/"] {
        assert!(marv_sandbox::roots::check_root(dir, project.path(), &rules, &[]).is_err(), "{dir}");
    }
}

/// **"Always" works per root**: a person's "always" for the project's files, or a pre-approved `files`, doesn't
/// cover a change in an added folder; only an "always" for that folder does.
///
/// Proven: removed the `ADDED_FOLDER_FILES` arm from `AlwaysScopes::contains` → failed (the seeded `files` covered it).
#[test]
fn always_for_the_projects_files_doesnt_cover_an_added_folder() {
    let always = marv_session::runner::AlwaysScopes::default();
    always.add("files");
    always.seed(&["files".to_string()]);
    let key = format!("{}/home/me/other", marv_tools::registry::ADDED_FOLDER_FILES);
    assert!(!always.contains(&key));
    always.add(key.clone());
    assert!(always.contains(&key));
    assert!(!always.contains(&format!("{}/home/me/third", marv_tools::registry::ADDED_FOLDER_FILES)));
}
