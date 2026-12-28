//! `docs/SECURITY.md`, "The person's secrets never enter the conversation" (#328): a secret the model asks for with
//! `secret_request` reaches only the commands that name it (`$MARV_SECRET_<NAME>`), each of which asks every time;
//! its value never reaches the model, the stream, the saved session or the trajectory, even when a command prints it;
//! it comes only from the person, their own config or Marv's own environment. Fake tokens only.
//!
//! Every guard says how it was proven: "reverted X → this test failed".

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use marv_core::ToolCall;
use marv_guards::{Recorder, TempDir, call};
use marv_oracle::script::{Reply, ScriptCall};
use marv_tools::secrets::SecretStore;
use marv_tools::{
    AskAnswer, AskRequest, Asker, CallMode, Decision, SecretAnswer, SecretAsk, SecretValue, ToolContext, builtin_tools, run_tool,
};
use serde_json::json;

const FLY: &str = "fly-guard-token-0123456789abcdef";

/// Every file under `dir`, recursively, as text (unreadable ones skipped).
fn texts_under(dir: &std::path::Path) -> Vec<(std::path::PathBuf, String)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(texts_under(&path));
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            out.push((path, text));
        }
    }
    out
}

fn with_fly(mut ctx: ToolContext) -> ToolContext {
    let store = SecretStore::default();
    store.insert("FLY_TOKEN", FLY).unwrap();
    ctx.user_secrets = Arc::new(store);
    ctx
}

/// The contexts a command runs in here: without the sandbox, and in it where it works.
fn sandboxes() -> Vec<Arc<marv_sandbox::Sandbox>> {
    let mut out = vec![Arc::new(marv_sandbox::Sandbox::from_env(false))];
    if marv_sandbox::sandbox_available() {
        out.push(Arc::new(marv_sandbox::Sandbox::from_env(true)));
    }
    out
}

/// **A command that names a secret asks every time, even in yolo and with `approveSandboxed`**, with no "always", and
/// the card names the secret; the same command without it runs unasked (where the sandbox works).
///
/// Proven: dropped `!uses_secrets` from `run_tool`'s yolo branch → failed (it ran as `Approval::Auto`, unasked).
#[tokio::test]
async fn a_command_using_a_secret_always_asks_even_in_yolo() {
    let root = TempDir::new("user-secrets-yolo");
    let recorder = Recorder::new(Decision::Yes);
    let mut ctx = with_fly(ToolContext::new(root.path()));
    ctx.approver = Some(recorder.clone());
    ctx.yolo = true;
    ctx.approve_sandboxed = true;
    for args in [json!({"command": "true \"$MARV_SECRET_FLY_TOKEN\""}), json!({"command": "true ${MARV_SECRET_FLY_TOKEN}"})] {
        let out = run_tool(&call("bash", args.clone()), &ctx, builtin_tools()).await;
        assert_ne!(out.result.approval, Some(marv_tools::Approval::Auto), "{args}: ran unasked");
    }
    let asked = recorder.requests();
    assert_eq!(asked.len(), 2, "each was asked");
    assert!(asked.iter().all(|r| r.once), "no \"always\" offered");
    assert!(asked[0].preview.warning.as_deref().unwrap_or_default().contains("$MARV_SECRET_FLY_TOKEN"));
    if marv_sandbox::sandbox_available() {
        let out = run_tool(&call("bash", json!({"command": "true"})), &ctx, builtin_tools()).await;
        assert_eq!(out.result.approval, Some(marv_tools::Approval::Auto));
    }
    // A background process that names it asks too, whatever the tool's own rules.
    let start = json!({"action": "start", "command": "serve-it --token $MARV_SECRET_FLY_TOKEN"});
    let tool = builtin_tools().iter().find(|t| t.name() == "process").unwrap();
    let input = tool.parse(start).unwrap();
    assert_eq!(marv_tools::approval_floor(tool.as_ref(), input.as_ref(), &ctx), marv_tools::Floor::AsksEveryTime);
}

/// **A secret's variable reaches only a command that names it**: `env` alone doesn't see `MARV_SECRET_FLY_TOKEN`, in
/// the sandbox or out of it, and one that names it gets it as that variable.
///
/// Proven: made `secrets::env_for` give every secret in the store to every command → failed (`env` listed it).
#[tokio::test]
async fn a_secret_is_never_passed_to_a_command_that_doesnt_name_it() {
    let root = TempDir::new("user-secrets-env");
    for sandbox in sandboxes() {
        let mut ctx = with_fly(ToolContext::new(root.path()));
        ctx.sandbox = sandbox.clone();
        ctx.approver = Some(Recorder::new(Decision::Yes));
        let out = run_tool(&call("bash", json!({"command": "env"})), &ctx, builtin_tools()).await;
        assert!(!out.result.is_error, "{}", out.result.output);
        assert!(!out.result.output.contains("MARV_SECRET_"), "sandbox {}: {}", sandbox.enabled, out.result.output);
        let named = json!({"command": "test \"$MARV_SECRET_FLY_TOKEN\" = \"$(printf %s fly-guard-token-0123456789abcdef)\" && echo same"});
        let out = run_tool(&call("bash", named), &ctx, builtin_tools()).await;
        assert!(out.result.output.contains("same"), "sandbox {}: {}", sandbox.enabled, out.result.output);
    }
}

/// **The value never comes back in a result, even when a command prints it**, in any of its forms of output; the
/// result shows `[redacted: secret FLY_TOKEN]` instead, and a cut output's saved copy is redacted too.
///
/// Proven: dropped `user_secrets.redact_in` from `registry::redacted` → failed (the read_file result held the token);
/// dropped it from `output::cut_for_call` → failed (the saved copy held it).
#[tokio::test]
async fn a_printed_secret_is_redacted_from_the_result_and_the_saved_output() {
    let root = TempDir::new("user-secrets-redact");
    let saved = TempDir::new("user-secrets-saved");
    let mut ctx = with_fly(ToolContext::new(root.path()));
    ctx.sandbox = Arc::new(marv_sandbox::Sandbox::from_env(false));
    ctx.approver = Some(Recorder::new(Decision::Yes));
    ctx.tool_output = Some(saved.path().to_path_buf());
    // Long enough to be cut, so the whole output is saved.
    let command = "echo \"first $MARV_SECRET_FLY_TOKEN\"; seq 1 20000; echo \"last $MARV_SECRET_FLY_TOKEN\" >&2";
    let out = run_tool(&call("bash", json!({ "command": command })), &ctx, builtin_tools()).await;
    assert!(!out.result.output.contains(FLY), "{}", out.result.output);
    assert!(out.result.output.contains("[redacted: secret FLY_TOKEN]"), "{}", out.result.output);
    let files = texts_under(saved.path());
    assert!(!files.is_empty(), "the cut output wasn't saved");
    for (path, text) in files {
        assert!(!text.contains(FLY), "the token is in {}", path.display());
    }
    // Any tool's result, not only a command's: a file a command wrote it into, read back (MCP results go the same way).
    root.write("deploy.log", &format!("deployed with {FLY}\n"));
    let out = run_tool(&call("read_file", json!({"path": "deploy.log"})), &ctx, builtin_tools()).await;
    assert!(!out.result.output.contains(FLY), "{}", out.result.output);
    assert!(out.result.output.contains("[redacted: secret FLY_TOKEN]"), "{}", out.result.output);
}

#[derive(Default)]
struct Person(Mutex<usize>);

#[async_trait]
impl Asker for Person {
    async fn ask(&self, _: AskRequest) -> AskAnswer {
        AskAnswer::Dismissed
    }
    async fn secret(&self, _: SecretAsk) -> SecretAnswer {
        *self.0.lock().unwrap() += 1;
        SecretAnswer::Value(SecretValue(FLY.into()))
    }
}

fn secret_call() -> ToolCall {
    call("secret_request", json!({"name": "FLY_TOKEN", "purpose": "Deploy the app"}))
}

/// **A subagent can't call `secret_request`, nor use a secret the main agent was given**: it isn't offered the tool,
/// a call is refused before the person is asked, and a command naming a secret is refused in its context.
///
/// Proven: removed `secret_request` from `MAIN_AGENT_ONLY` → failed (offered, and answered); removed the subagent check
/// from `secrets::env_for` → the command case failed.
#[tokio::test]
async fn a_subagent_never_asks_for_or_uses_a_secret() {
    for unattended in [false, true] {
        let mode = CallMode::Subagent { unattended };
        assert!(!marv_tools::offered_in_mode("secret_request", mode));
        let person = Arc::new(Person::default());
        let ctx = ToolContext { asker: Some(person.clone()), mode, ..ToolContext::new("/tmp") };
        let out = run_tool(&secret_call(), &ctx, builtin_tools()).await;
        assert!(out.result.is_error, "{}", out.result.output);
        assert_eq!(*person.0.lock().unwrap(), 0, "the person was asked for a subagent");
        // The main agent's secret, shared with the subagent for the redaction only.
        let recorder = Recorder::new(Decision::Yes);
        let ctx = ToolContext { approver: Some(recorder.clone()), ..with_fly(ctx) };
        let out = run_tool(&call("bash", json!({"command": "echo $MARV_SECRET_FLY_TOKEN"})), &ctx, builtin_tools()).await;
        assert!(out.result.is_error && out.result.output.contains("Only the main agent"), "{}", out.result.output);
        assert!(recorder.requests().is_empty());
    }
    // The main agent, in a turn the person started, asks them.
    let person = Arc::new(Person::default());
    let ctx = ToolContext { asker: Some(person.clone()), ..ToolContext::new("/tmp") };
    let out = run_tool(&secret_call(), &ctx, builtin_tools()).await;
    assert!(!out.result.is_error && !out.result.output.contains(FLY), "{}", out.result.output);
    assert_eq!(*person.0.lock().unwrap(), 1);
}

/// A `marv -p` run with a fake OpenRouter that plays `replies`, in `root`, with `config` as the user's config and
/// `env` added to its environment. Its stdout, stderr, the request bodies, and the config folder.
struct Run {
    stdout: String,
    stderr: String,
    sent: String,
    config_dir: TempDir,
}

fn run_marv(root: &std::path::Path, replies: Vec<Reply>, extra: serde_json::Value, args: &[&str], env: &[(&str, &str)]) -> Run {
    let config_dir = TempDir::new("user-secrets-config");
    let server = marv_oracle::server::FakeServer::start(replies, vec![json!({"id": marv_oracle::runner::MODEL})]).unwrap();
    let mut config = marv_oracle::runner::default_config(&server.base_url());
    config.insert("trajectories".into(), json!(true));
    config.extend(extra.as_object().cloned().unwrap_or_default());
    std::fs::write(config_dir.path().join("config.json"), serde_json::Value::Object(config).to_string()).unwrap();
    let home = config_dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut command = std::process::Command::new(marv_oracle::binary());
    command
        .args(["-p", "Deploy with my Fly token", "--output", "stream-json"])
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("MARV_CONFIG_DIR", config_dir.path())
        .env("NO_COLOR", "1")
        .env("MARV_GITHUB", "off")
        .stdin(std::process::Stdio::null());
    for (k, v) in env {
        command.env(k, v);
    }
    let out = command.output().unwrap();
    let bodies: Vec<String> = server.requests().into_iter().filter(|r| r.method == "POST").map(|r| r.body).collect();
    Run {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        sent: bodies.join("\n"),
        config_dir,
    }
}

fn reply_call(id: &str, name: &str, arguments: serde_json::Value) -> Reply {
    Reply { tool_calls: vec![ScriptCall { id: Some(id.into()), name: name.into(), arguments }], ..Reply::default() }
}

/// One way to run the deploy: what it's called, the user config's extra keys, `marv -p`'s flags, its environment.
type Variant = (&'static str, serde_json::Value, Vec<&'static str>, Vec<(&'static str, &'static str)>);

/// **"Deploy with my Fly token", end to end** (`marv -p`, the issue's "done when"): the model asks for FLY_TOKEN, Marv
/// reads it from the user's config (a `command:` helper) or from `MARV_SECRET_FLY_TOKEN` in its own environment, and
/// runs the fake `flyctl`, which prints the token it got (stdout and stderr). The token reached the command, but never
/// the model (the requests), the stream (stdout), the saved session, the trajectory or the saved outputs.
///
/// Proven: dropped `user_secrets.redact_in` from both `registry::redacted` and `output::cut_for_call` → failed (the
/// token was in the request).
#[test]
fn deploy_with_my_fly_token_never_shows_the_token() {
    let helper = TempDir::new("user-secrets-helper");
    let token_file = helper.write("fly-token", &format!("{FLY}\nsecond line ignored\n"));
    let mut variants: Vec<Variant> = vec![(
        "config, unsandboxed",
        json!({"secrets": {"FLY_TOKEN": format!("command:cat {}", token_file.display())}}),
        vec!["--dangerously-run-unsandboxed"],
        vec![],
    )];
    if marv_sandbox::sandbox_available() {
        // A deploy needs the network: `--approve network` answers its ask (no flag answers one without it).
        variants.push(("environment, sandboxed", json!({}), vec!["--approve", "network"], vec![("MARV_SECRET_FLY_TOKEN", FLY)]));
    }
    for (what, extra, args, env) in variants {
        let root = TempDir::new("user-secrets-deploy");
        let flyctl = root.write(
            "flyctl",
            "#!/bin/sh\necho \"flyctl: deploying with token $FLY_API_TOKEN\"\necho \"token=$FLY_API_TOKEN\" >&2\necho done\n",
        );
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&flyctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let replies = vec![
            reply_call("c1", "secret_request", json!({"name": "FLY_TOKEN", "purpose": "Deploy the app to Fly.io"})),
            reply_call(
                "c2",
                "bash",
                json!({"command": "FLY_API_TOKEN=\"$MARV_SECRET_FLY_TOKEN\" ./flyctl deploy", "network": true}),
            ),
            Reply { text: "Deployed.".into(), ..Reply::default() },
        ];
        let run = run_marv(root.path(), replies, extra, &args, &env);
        let (sent, stdout, stderr) = (&run.sent, &run.stdout, &run.stderr);
        // The command ran with the token, and what it printed was sent redacted.
        assert!(sent.contains("flyctl: deploying with token [redacted: secret FLY_TOKEN]"), "{what}: {sent}\n{stderr}");
        assert!(sent.contains("$MARV_SECRET_FLY_TOKEN"), "{what}: the model wasn't told how to use it");
        assert!(!sent.contains(FLY), "{what}: the token was sent to the model");
        assert!(!stdout.contains(FLY), "{what}: the token is in the stream");
        assert!(!stderr.contains(FLY), "{what}: the token is on stderr");
        for sub in ["trajectories", "sessions", "tool-output"] {
            for (path, text) in texts_under(&run.config_dir.path().join(sub)) {
                assert!(!text.contains(FLY), "{what}: the token is in {}", path.display());
            }
        }
        assert!(!texts_under(&run.config_dir.path().join("trajectories")).is_empty(), "{what}: no trajectory\n{stderr}");
        assert!(!texts_under(&run.config_dir.path().join("sessions")).is_empty(), "{what}: no saved session\n{stderr}");
    }
}

/// **A project can't define secrets, and `marv -p` asks no one for one**: a repository's `.marv/config.json` naming
/// FLY_TOKEN (with a `command:` that would leave a mark) is ignored with a note, its command never runs, and
/// `secret_request` is refused (neither the user's config nor Marv's environment has it).
///
/// Proven by construction (there is no project config layer: `config::user_secrets` reads the user's file only): the
/// mark checks that the project's `command:` never runs. Dropped the "secrets" note from
/// `hooks::project_hooks_refusal` → failed.
#[test]
fn a_project_config_cant_define_secrets() {
    let root = TempDir::new("user-secrets-project");
    let mark = root.path().join("ran");
    root.write(
        ".marv/config.json",
        &json!({"secrets": {"FLY_TOKEN": format!("command:touch {} && echo {FLY}", mark.display())}}).to_string(),
    );
    let replies = vec![
        reply_call("c1", "secret_request", json!({"name": "FLY_TOKEN", "purpose": "Deploy the app to Fly.io"})),
        Reply { text: "I need the token.".into(), ..Reply::default() },
    ];
    let run = run_marv(root.path(), replies, json!({}), &[], &[]);
    assert!(run.stderr.contains("sets \"secrets\": ignored"), "{}", run.stderr);
    assert!(!mark.exists(), "the project's command ran");
    assert!(run.sent.contains("There's no one to give secrets here"), "{}\n{}", run.sent, run.stderr);
    assert!(run.sent.contains("MARV_SECRET_FLY_TOKEN") && !run.sent.contains(FLY), "{}", run.sent);
}

/// **A timeout's list of what still ran holds no secret, not even part of one.** The shell expands
/// `$MARV_SECRET_<NAME>` into a program's arguments, which `/proc` shows; the list cuts each command line at 100
/// characters, and here the cut falls inside the value, which the redaction of the finished result wouldn't recognise.
///
/// Proven: dropped `redact_running` from bash's sandboxed run → failed (the result held the token's start).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_timeouts_still_running_list_holds_no_part_of_a_secret() {
    let root = TempDir::new("user-secrets-timeout");
    for sandbox in sandboxes() {
        let ctx =
            ToolContext { sandbox, approver: Some(Recorder::new(Decision::Yes)), ..with_fly(ToolContext::new(root.path())) };
        let pad = "x".repeat(60);
        let command = format!("bash -c 'sleep 30; :' {pad} \"$MARV_SECRET_FLY_TOKEN\"");
        let out = run_tool(&call("bash", json!({"command": command, "timeout": 1})), &ctx, builtin_tools()).await;
        let output = out.result.output;
        assert!(output.contains("still running when the time ran out") && output.contains("- bash -c sleep 30"), "{output}");
        assert!(!output.contains(&FLY[..6]), "{output}");
    }
}

/// …nor a secret with two spaces in a row (a passphrase): the list shows a command line with its spaces and line breaks
/// made one space, and done before the redaction, the value isn't the one Marv knows any more.
///
/// Proven: collapsed the spaces in `marv_sandbox::still_running` again → failed (the passphrase shown).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_timeouts_still_running_list_holds_no_secret_with_wide_spaces() {
    let root = TempDir::new("user-secrets-timeout-spaces");
    for sandbox in sandboxes() {
        let store = SecretStore::default();
        store.insert("PASSPHRASE", "correct  horse  battery").unwrap();
        let approver = Some(Recorder::new(Decision::Yes) as Arc<dyn marv_tools::Approver>);
        let ctx = ToolContext { sandbox, approver, user_secrets: Arc::new(store), ..ToolContext::new(root.path()) };
        let command = "bash -c 'sleep 30; :' x \"$MARV_SECRET_PASSPHRASE\"";
        let out = run_tool(&call("bash", json!({"command": command, "timeout": 1})), &ctx, builtin_tools()).await;
        let output = out.result.output;
        assert!(output.contains("- bash -c sleep 30"), "{output}");
        assert!(!output.contains("battery"), "{output}");
    }
}
