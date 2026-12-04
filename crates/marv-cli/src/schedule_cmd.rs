//! `marv schedule` (#317, #327): tasks the person schedules, the wake-ups the model sets, and the OS timer that runs
//! them.
//!
//! marv-rs only. The schedules and wake-ups are kept by `marv_session::schedule` (`<config dir>/schedules.json`).
//! This module is the command line around them:
//! - `add <cron> <prompt> [--dir D] [--approve S]…`, `list`, `rm <id>`, `run <id>` (now, in the foreground);
//! - `run-due`: what the OS timer runs every minute. It claims what's due and starts each as its own `marv` process
//!   (`__run-schedule <id>`, `__wake <wake-up>`: a headless run, `crate::headless`), its output in
//!   `<config dir>/schedule-logs/<id>.log`, and exits without waiting, so a long run never holds up the next one;
//! - `install` / `uninstall`: a systemd user timer on Linux, a launchd agent on macOS, that runs `run-due` every
//!   minute. `install` prints every file it writes and every command it runs, and asks first (`--yes` doesn't).
//!
//! No daemon of Marv's own: between runs nothing of Marv's is running. (`marv serve`, #315, is a separate thing.)
//!
//! All of it runs before the async runtime starts, while the process has one thread: reading the local zone's offset
//! (cron lines are local time) is only sound then on Unix, and the `time` crate refuses it otherwise.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use marv_core::printable;
use marv_session::config::{Env, default_config_dir};
use marv_session::schedule::{Schedule, ScheduleStore, Wakeup, shown_in, shown_time};

use crate::cli::ScheduleCommand;

/// The systemd units' name (`marv-schedule.service`, `marv-schedule.timer`) and the launchd agent's label.
pub const UNIT: &str = "marv-schedule";
pub const LAUNCHD_LABEL: &str = "com.marv.schedule";
/// Hidden subcommands `run-due` starts: one schedule's run, one wake-up's.
pub const RUN_SCHEDULE: &str = "__run-schedule";
pub const WAKE: &str = "__wake";

/// The local zone's offset from UTC at `t` (seconds since the epoch), in seconds; UTC where it can't be read.
pub fn local_offset(t: i64) -> i64 {
    time::OffsetDateTime::from_unix_timestamp(t)
        .ok()
        .and_then(|at| time::UtcOffset::local_offset_at(at).ok())
        .map_or(0, |offset| i64::from(offset.whole_seconds()))
}

/// A time in the local zone: `2026-12-04 09:00 (+01:00)`; in UTC where the zone can't be read (another thread runs).
pub fn local_time(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let Some(offset) = time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|at| time::UtcOffset::local_offset_at(at).ok())
        .map(|offset| i64::from(offset.whole_seconds()))
    else {
        return shown_time(ms);
    };
    let Ok(at) = time::OffsetDateTime::from_unix_timestamp(secs + offset) else { return shown_time(ms) };
    let sign = if offset < 0 { '-' } else { '+' };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02} ({sign}{:02}:{:02})",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        offset.abs() / 3600,
        offset.abs() % 3600 / 60
    )
}

fn now_ms() -> u64 {
    marv_session::time::now_ms()
}

/// Where Marv's files are, as every other command finds them (`MARV_CONFIG_DIR`, else `~/.marv`).
fn config_dir(env: &Env, home: &Path) -> PathBuf {
    default_config_dir(env, home)
}

pub fn main(command: &ScheduleCommand) -> ExitCode {
    let env: Env = std::env::vars().collect();
    let home = marv_session::paths::home_dir();
    let config_dir = config_dir(&env, &home);
    let store = ScheduleStore::new(&config_dir);
    let code = match command {
        ScheduleCommand::Add { cron, prompt, dir, approve } => {
            add(&store, cron, &prompt.join(" "), dir.as_deref(), approve, &home, &env)
        }
        ScheduleCommand::List => list(&store, &home, &env),
        ScheduleCommand::Rm { id } => match store.remove(id) {
            Ok(Some(what)) => {
                println!("Removed {what}.");
                Ok(())
            }
            Ok(None) => Err(format!("There's no schedule or wake-up {}.", printable(id))),
            Err(e) => Err(e),
        },
        ScheduleCommand::Run { id } => return run_now(&store, id),
        ScheduleCommand::RunDue => run_due(&store, &config_dir),
        ScheduleCommand::Install { yes } => install(&home, &env, *yes),
        ScheduleCommand::Uninstall => uninstall(&home, &env),
    };
    match code {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("marv: {}", printable(&e));
            ExitCode::from(1)
        }
    }
}

fn add(
    store: &ScheduleStore,
    cron: &str,
    prompt: &str,
    dir: Option<&str>,
    approve: &[String],
    home: &Path,
    env: &Env,
) -> Result<(), String> {
    let dir = match dir {
        Some(dir) => marv_sandbox::paths::expand_home(dir, home),
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };
    let dir = dir.canonicalize().map_err(|e| format!("--dir {}: {e}", dir.display()))?;
    if !dir.is_dir() {
        return Err(format!("--dir {}: not a folder", dir.display()));
    }
    // Checked now, so a typo isn't found at 9 a.m. by a run that then refuses everything.
    marv_session::approvals::parse_approvals(approve)?;
    let schedule = store.add_schedule(cron, prompt, &dir, approve, now_ms())?;
    let next = schedule.next_ms(&local_offset).map_or("never".to_string(), local_time);
    println!("Scheduled {}: \"{}\" in {}. Next run: {next}.", schedule.id, schedule.cron, dir.display());
    if !timer_installed(home, env) {
        println!("Marv's timer isn't installed, so nothing runs it yet: run `marv schedule install` (it asks first).");
    }
    Ok(())
}

/// One line of a prompt or note for the list: printable, first line, cut short.
fn one_line(text: &str, max: usize) -> String {
    let line = printable(text.lines().next().unwrap_or_default());
    if line.chars().count() <= max { line } else { format!("{}…", line.chars().take(max - 1).collect::<String>()) }
}

fn exit_meaning(code: i32) -> &'static str {
    match code {
        0 => "finished",
        2 => "stopped at a limit",
        3 => "some calls were refused",
        _ => "failed",
    }
}

fn list(store: &ScheduleStore, home: &Path, env: &Env) -> Result<(), String> {
    let all = store.load()?;
    let now = now_ms();
    if all.schedules.is_empty() && all.wakeups.is_empty() {
        println!("Nothing scheduled. Add a task with: marv schedule add \"0 9 * * 1-5\" \"triage new issues\" --dir ~/repo");
    }
    for s in &all.schedules {
        let next = s.next_ms(&local_offset).map_or("never".to_string(), local_time);
        println!("{}  \"{}\"  next {next}  in {}", s.id, s.cron, s.dir.display());
        println!("    {}", one_line(&s.prompt, 100));
        if !s.approve.is_empty() {
            println!("    approved ahead: {}", s.approve.join(", "));
        }
        match (s.last_run_ms, s.last_exit) {
            (Some(at), Some(code)) => println!(
                "    last run {}: {} (exit {code}){}",
                local_time(at),
                exit_meaning(code),
                s.last_session.as_deref().map(|id| format!(", session {id}")).unwrap_or_default()
            ),
            (Some(at), None) => println!("    last started {}", local_time(at)),
            _ => {}
        }
    }
    if !all.wakeups.is_empty() {
        println!("Wake-ups Marv set:");
    }
    let mut wakeups = all.wakeups.clone();
    wakeups.sort_by_key(|w| w.at_ms);
    for w in &wakeups {
        println!("{}  {} ({})  session {} in {}", w.id, local_time(w.at_ms), shown_in(w.at_ms, now), w.session, w.dir.display());
        println!("    {}", one_line(&w.note, 100));
    }
    if !timer_installed(home, env) && !(all.schedules.is_empty() && all.wakeups.is_empty()) {
        println!("Marv's timer isn't installed: these run only when you run `marv schedule run-due` (or install it).");
    }
    Ok(())
}

/// The command a claimed schedule or wake-up runs as: this same binary, in its folder.
fn child(kind: &str, arg: &str, dir: &Path) -> Result<Command, String> {
    let exe = std::env::current_exe().map_err(|e| format!("couldn't find Marv's own program: {e}"))?;
    let mut command = Command::new(exe);
    command.arg(kind).arg(arg).current_dir(dir).stdin(Stdio::null());
    Ok(command)
}

/// `marv schedule run <id>`: claims it (so `run-due` doesn't start it too this minute) and runs it here.
fn run_now(store: &ScheduleStore, id: &str) -> ExitCode {
    let started = store
        .claim_one(id, now_ms())
        .and_then(|s| child(RUN_SCHEDULE, &s.id, &s.dir))
        .and_then(|mut c| c.stdin(Stdio::inherit()).status().map_err(|e| format!("couldn't start the run: {e}")));
    match started {
        Ok(status) => ExitCode::from(status.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1)),
        Err(e) => {
            eprintln!("marv: {}", printable(&e));
            ExitCode::from(1)
        }
    }
}

/// Starts one claimed run in the background, its output in `<logs>/<id>.log`.
fn start(kind: &str, arg: &str, id: &str, dir: &Path, logs: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("{id}: its folder {} is gone", dir.display()));
    }
    std::fs::create_dir_all(logs).map_err(|e| format!("{}: {e}", logs.display()))?;
    let log_path = logs.join(format!("{id}.log"));
    let log = std::fs::File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
    let err = log.try_clone().map_err(|e| e.to_string())?;
    let mut command = child(kind, arg, dir)?;
    command.stdout(log).stderr(err);
    command.spawn().map_err(|e| format!("{id}: couldn't start: {e}"))?;
    Ok(())
}

/// `marv schedule run-due`: claims what's due and starts each run; doesn't wait for them.
fn run_due(store: &ScheduleStore, config_dir: &Path) -> Result<(), String> {
    let claimed = store.claim_due(now_ms(), &local_offset)?;
    let logs = config_dir.join("schedule-logs");
    let mut problems = Vec::new();
    for schedule in &claimed.schedules {
        match start(RUN_SCHEDULE, &schedule.id, &schedule.id, &schedule.dir, &logs) {
            Ok(()) => println!("Started schedule {} in {}.", schedule.id, schedule.dir.display()),
            Err(e) => {
                let _ = store.record_run(&schedule.id, 1, None);
                problems.push(e);
            }
        }
    }
    for wakeup in &claimed.wakeups {
        let spec = serde_json::to_string(wakeup).map_err(|e| e.to_string())?;
        match start(WAKE, &spec, &wakeup.id, &wakeup.dir, &logs) {
            Ok(()) => println!("Started wake-up {} for session {}.", wakeup.id, wakeup.session),
            Err(e) => problems.push(e),
        }
    }
    if problems.is_empty() { Ok(()) } else { Err(problems.join("\n")) }
}

/// A claimed schedule, for its run (`__run-schedule <id>`).
pub fn schedule_for_run(id: &str) -> Result<(Schedule, ScheduleStore), String> {
    let env: Env = std::env::vars().collect();
    let store = ScheduleStore::new(&config_dir(&env, &marv_session::paths::home_dir()));
    let schedule =
        store.load()?.schedules.into_iter().find(|s| s.id == id).ok_or_else(|| format!("There's no schedule {id}."))?;
    Ok((schedule, store))
}

/// A claimed wake-up, for its run (`__wake <json>`).
pub fn wakeup_for_run(spec: &str) -> Result<Wakeup, String> {
    serde_json::from_str(spec).map_err(|e| format!("not a wake-up: {e}"))
}

// ---- The OS timer ----

/// What `install` writes and runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    pub files: Vec<(PathBuf, String)>,
    pub commands: Vec<Vec<String>>,
}

fn systemd_dir(home: &Path, env: &Env) -> PathBuf {
    match env.get("XDG_CONFIG_HOME").filter(|d| Path::new(d).is_absolute()) {
        Some(dir) => PathBuf::from(dir).join("systemd/user"),
        None => home.join(".config/systemd/user"),
    }
}

fn launchd_plist(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{LAUNCHD_LABEL}.plist"))
}

/// The variables the runs need that a timer's environment lacks: where Marv's files are (if moved) and the PATH
/// (gh, git, notify-send, bwrap).
fn carried_env(env: &Env) -> Vec<(&'static str, String)> {
    ["MARV_CONFIG_DIR", "PATH"].into_iter().filter_map(|k| env.get(k).filter(|v| !v.is_empty()).map(|v| (k, v.clone()))).collect()
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// What `install` would write and run for `exe`, on macOS (launchd) or elsewhere (systemd).
pub fn plan_install(exe: &Path, home: &Path, env: &Env, macos: bool) -> Install {
    let carried = carried_env(env);
    if macos {
        let plist = launchd_plist(home);
        let vars: String = carried.iter().map(|(k, v)| format!("    <key>{k}</key><string>{}</string>\n", xml(v))).collect();
        let text = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n<dict>\n\
             \x20 <key>Label</key><string>{LAUNCHD_LABEL}</string>\n\
             \x20 <key>ProgramArguments</key>\n  <array><string>{}</string><string>schedule</string><string>run-due</string></array>\n\
             \x20 <key>StartInterval</key><integer>60</integer>\n\
             \x20 <key>RunAtLoad</key><true/>\n\
             \x20 <key>AbandonProcessGroup</key><true/>\n\
             \x20 <key>EnvironmentVariables</key>\n  <dict>\n{vars}  </dict>\n\
             </dict>\n</plist>\n",
            xml(&exe.display().to_string())
        );
        let shown = plist.display().to_string();
        return Install {
            files: vec![(plist, text)],
            commands: vec![
                vec!["launchctl".into(), "unload".into(), shown.clone()],
                vec!["launchctl".into(), "load".into(), "-w".into(), shown],
            ],
        };
    }
    let dir = systemd_dir(home, env);
    // systemd splits ExecStart on spaces unless quoted; Environment= takes "KEY=value" quoted the same way.
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let vars: String = carried.iter().map(|(k, v)| format!("Environment={}\n", quote(&format!("{k}={v}")))).collect();
    let service = format!(
        "[Unit]\nDescription=Marv: scheduled tasks and wake-ups that are due\n\n[Service]\nType=oneshot\n\
         ExecStart={} schedule run-due\n{vars}# The runs it starts carry on after it exits.\nKillMode=process\n",
        quote(&exe.display().to_string())
    );
    let timer = "[Unit]\nDescription=Marv: look for due scheduled tasks and wake-ups every minute\n\n[Timer]\n\
                 OnCalendar=*-*-* *:*:00\nPersistent=true\nAccuracySec=5s\n\n[Install]\nWantedBy=timers.target\n"
        .to_string();
    let systemctl = |args: &[&str]| std::iter::once("systemctl").chain(args.iter().copied()).map(String::from).collect();
    Install {
        files: vec![(dir.join(format!("{UNIT}.service")), service), (dir.join(format!("{UNIT}.timer")), timer)],
        commands: vec![
            systemctl(&["--user", "daemon-reload"]),
            systemctl(&["--user", "enable", "--now", &format!("{UNIT}.timer")]),
        ],
    }
}

/// Whether the OS timer is installed (its file is there).
pub fn timer_installed(home: &Path, env: &Env) -> bool {
    if cfg!(target_os = "macos") {
        launchd_plist(home).exists()
    } else {
        systemd_dir(home, env).join(format!("{UNIT}.timer")).exists()
    }
}

/// Writes the plan's files (tests point `home` at a temp folder and never run the commands).
pub fn write_install(plan: &Install) -> Result<(), String> {
    for (path, text) in &plan.files {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

fn run_commands(commands: &[Vec<String>], must_succeed: bool) -> Result<(), String> {
    for command in commands {
        println!("$ {}", command.join(" "));
        let status = Command::new(&command[0]).args(&command[1..]).stdin(Stdio::null()).status();
        match status {
            Ok(s) if s.success() => {}
            _ if !must_succeed => {}
            Ok(s) => return Err(format!("{} ended with {s}", command.join(" "))),
            Err(e) => return Err(format!("couldn't run {}: {e}", command[0])),
        }
    }
    Ok(())
}

fn install(home: &Path, env: &Env, yes: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("couldn't find Marv's own program: {e}"))?;
    let macos = cfg!(target_os = "macos");
    let plan = plan_install(&exe, home, env, macos);
    println!(
        "This runs `marv schedule run-due` every minute, which starts your scheduled tasks and Marv's wake-ups when they're due. It writes:\n"
    );
    for (path, text) in &plan.files {
        println!("{}:\n{text}", path.display());
    }
    println!("and then runs:");
    for command in &plan.commands {
        println!("  {}", command.join(" "));
    }
    if !yes {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            return Err("Not installed: nobody to ask here. Run it again with --yes to install.".into());
        }
        print!("\nInstall it? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Not installed.");
            return Ok(());
        }
    }
    write_install(&plan)?;
    // launchd's unload of an agent that isn't loaded yet fails harmlessly; the rest must work.
    let (first, rest) = plan.commands.split_at(if macos { 1 } else { 0 });
    run_commands(first, false)?;
    run_commands(rest, true)?;
    println!("Installed. `marv schedule uninstall` removes it.");
    Ok(())
}

fn uninstall(home: &Path, env: &Env) -> Result<(), String> {
    let macos = cfg!(target_os = "macos");
    let plan = plan_install(Path::new("marv"), home, env, macos);
    let stop: Vec<Vec<String>> = if macos {
        vec![plan.commands[0].clone()]
    } else {
        vec![["systemctl", "--user", "disable", "--now", &format!("{UNIT}.timer")].map(String::from).to_vec()]
    };
    run_commands(&stop, false)?;
    let mut removed = 0;
    for (path, _) in &plan.files {
        if std::fs::remove_file(path).is_ok() {
            println!("Removed {}.", path.display());
            removed += 1;
        }
    }
    if !macos && removed > 0 {
        run_commands(&[["systemctl", "--user", "daemon-reload"].map(String::from).to_vec()], false)?;
    }
    if removed == 0 {
        println!("Marv's timer wasn't installed.");
    }
    Ok(())
}

/// The cron line's next time from now, for `add`'s check (tests).
#[cfg(test)]
fn next_from(cron: &str, now_ms: u64) -> Option<i64> {
    marv_session::schedule::Cron::parse(cron).ok()?.next_after((now_ms / 1000) as i64, &|_| 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// Tests never install a real timer: the plan is written under a temp home, and its commands aren't run.
    #[test]
    fn the_systemd_timer_is_written_where_asked_and_runs_run_due() {
        let home = tempfile::Builder::new().prefix("marv-schedule-home-").tempdir().unwrap();
        let env = env(&[("PATH", "/usr/bin:/bin"), ("MARV_CONFIG_DIR", "/tmp/x y")]);
        let plan = plan_install(Path::new("/opt/marv/bin/marv"), home.path(), &env, false);
        let unit_dir = home.path().join(".config/systemd/user");
        assert_eq!(plan.files[0].0, unit_dir.join("marv-schedule.service"));
        assert_eq!(plan.files[1].0, unit_dir.join("marv-schedule.timer"));
        let service = &plan.files[0].1;
        assert!(service.contains("ExecStart=\"/opt/marv/bin/marv\" schedule run-due"), "{service}");
        assert!(service.contains("Environment=\"MARV_CONFIG_DIR=/tmp/x y\""), "{service}");
        assert!(service.contains("Environment=\"PATH=/usr/bin:/bin\""), "{service}");
        assert!(service.contains("KillMode=process"));
        assert!(plan.files[1].1.contains("OnCalendar=*-*-* *:*:00"));
        assert_eq!(plan.commands[1], ["systemctl", "--user", "enable", "--now", "marv-schedule.timer"]);
        assert!(!timer_installed(home.path(), &env) || cfg!(target_os = "macos"));
        write_install(&plan).unwrap();
        if !cfg!(target_os = "macos") {
            assert!(timer_installed(home.path(), &env));
        }
        assert_eq!(std::fs::read_to_string(&plan.files[0].0).unwrap(), *service);
        // XDG_CONFIG_HOME moves it.
        let xdg = plan_install(Path::new("/m"), home.path(), &self::env(&[("XDG_CONFIG_HOME", "/cfg")]), false);
        assert_eq!(xdg.files[0].0, Path::new("/cfg/systemd/user/marv-schedule.service"));
    }

    #[test]
    fn the_launchd_agent_runs_run_due_every_minute() {
        let home = tempfile::Builder::new().prefix("marv-schedule-home-").tempdir().unwrap();
        let plan = plan_install(Path::new("/Applications/M&M/marv"), home.path(), &env(&[("PATH", "/usr/bin")]), true);
        let (path, plist) = &plan.files[0];
        assert_eq!(*path, home.path().join("Library/LaunchAgents/com.marv.schedule.plist"));
        assert!(plist.contains("<string>/Applications/M&amp;M/marv</string><string>schedule</string><string>run-due</string>"));
        assert!(plist.contains("<key>StartInterval</key><integer>60</integer>"));
        assert!(plist.contains("<key>AbandonProcessGroup</key><true/>"));
        assert!(plist.contains("<key>PATH</key><string>/usr/bin</string>"));
        assert_eq!(plan.commands[1][..3], ["launchctl", "load", "-w"]);
    }

    #[test]
    fn local_times_and_lines_read_plainly() {
        assert!(local_time(1_796_256_000_000).starts_with("2026-12-0"));
        assert_eq!(one_line("first\nsecond", 80), "first");
        assert_eq!(one_line(&"x".repeat(10), 5), "xxxx…");
        assert_eq!(exit_meaning(3), "some calls were refused");
        assert_eq!(next_from("0 9 * * *", 1_796_256_000_000), Some(1_796_256_000 + 9 * 3600));
    }
}
