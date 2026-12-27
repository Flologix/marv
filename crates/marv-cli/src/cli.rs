//! The command line. Ports the argument handling of Marv's `src/cli.tsx` (and `bin/marv`).
//!
//! ```text
//! marv              start an interactive session
//! marv -c / -r      continue the latest session here / pick one to resume
//! marv -p <prompt>  one non-interactive turn (`-p -` reads stdin); `marv run <prompt>` is the same
//! marv mesh ls      the live Marvs on this machine (mesh v2)
//! marv mesh wire 'alpha -> beta:inbox'
//! marv mesh plug alpha --as claude   (an MCP server command: another agent plugs into alpha's switchboard)
//! marv update       update this install to the newest release (`--check`: only say whether there is one)
//! marv login        sign in to a paid Marv plan (`marv logout` signs out, `marv plan` shows it)
//! marv schedule add "0 9 * * 1-5" "triage new issues" --dir ~/repo   (list, rm, run, run-due, install, uninstall)
//! marv acp          an Agent Client Protocol agent on stdin/stdout, for editors (Zed, JetBrains)
//! marv plugin add <folder | git URL | owner/repo | plugin@marketplace>   (list, rm, enable, disable, marketplace)
//! ```
//!
//! Port notes:
//! - `bin/marv` existed only to rename the process from `bun` to `marv`; a native binary is already `marv`.
//! - Marv parsed argv by hand (last `-p` wins, `--flag value` anywhere); clap gives the same flags. **Argument errors
//!   exit 1** (Marv's code for a bad option), not clap's default 2, which `marv -p` uses for "stopped".
//! - `--version`/`-v` and `--help`/`-h` exit 0, as in Marv.
//! - `__html-convert` is hidden: the web reader re-executes `marv __html-convert` to convert a page in a process of
//!   its own (a conversion that crashes is an answer, not a crash).
//! - `__serve <folder> <port>` is hidden: the process tool's static file server (`marv_tools::serve`).
//! - `__guard <parent-pid> -- <command…>` is hidden: Seatbelt's process supervisor (#165, `marv_tools::guard`).

use clap::{ArgAction, Parser, Subcommand, ValueEnum};

pub const AFTER_HELP: &str = "Config:
  ~/.marv/config.json   created by the setup screen (/setup to change it)
  ~/.marv/sessions/     saved conversations, one folder per project
  ~/.marv/trajectories/ every turn, step by step, with your ratings (/trajectories)
  ~/.marv/agents/       your subagent types (a project's go in .marv/agents/)
  ~/.marv/mcp.json      your MCP servers (a project's go in .mcp.json; /mcp)
  ~/.marv/plugins/      installed plugins (marv plugin add; plugins.json lists them)
  ~/.marv/worktrees/    subagents' worktrees while they run
  ~/.marv/plan.json     your Marv plan sign-in (marv login; marv logout removes it)
  OPENROUTER_API_KEY    overrides the saved OpenRouter key
  ZAI_API_KEY           overrides the saved Z.ai Coding Plan key
  KIMI_API_KEY          overrides the saved Kimi Code key
  DEEPSEEK_API_KEY      overrides the saved DeepSeek key
  QWEN_API_KEY          overrides the saved Qwen Coding Plan key
  ANTHROPIC_API_KEY     overrides the saved Anthropic key
  OLLAMA_HOST           where Ollama runs (default localhost:11434)
  MARV_LOCAL_MODEL      a GGUF file to run with llama.cpp (as --local-model)
  MARV_MODEL            overrides the saved model
  MARV_MAX_STEPS        overrides the saved step limit (0 or off: never ask)
  MARV_CONFIG_DIR       use a different config directory (read from the environment only)
  MARV_PLAN_URL         use a different Marv plan server (tests)
  MARV_NO_UPDATE_CHECK  1: don't check for a newer Marv at startup (or \"updateCheck\": false in the config)

Exit codes for -p: 0 finished, 1 error, 2 stopped (step limit, output limit, loop), 3 an approval it couldn't get";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// The final reply as text (default).
    Text,
    /// A result object as JSON.
    Json,
    /// Each event as a JSON line.
    StreamJson,
}

#[derive(Debug, Parser)]
#[command(
    name = "marv",
    about = "Marv: a terminal coding agent",
    version,
    disable_version_flag = true,
    after_help = AFTER_HELP
)]
pub struct Cli {
    /// Print the version.
    #[arg(short = 'v', long = "version", action = ArgAction::Version)]
    pub version: Option<bool>,

    /// Run one non-interactive turn and print the reply (`-` reads the prompt from stdin).
    #[arg(short = 'p', long = "prompt", value_name = "PROMPT", allow_hyphen_values = true)]
    pub prompt: Option<String>,

    /// How -p prints its result.
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub output: OutputFormat,

    /// Auto-approve a scope for this session (git_write, network, web, mcp, files, memory, agent_worktree, process,
    /// github, mesh:<receptacle>) — like answering "always" at the start. Works in -p and the TUI; the config's
    /// "approve" list is the same thing.
    #[arg(long = "approve", value_name = "SCOPE")]
    pub approve: Vec<String>,

    /// With --approve, in -p: also approve egress (web, network, MCP, mesh, GitHub) after the session read
    /// untrusted content. Without it, those calls are refused.
    #[arg(long = "approve-tainted")]
    pub approve_tainted: bool,

    /// With --approve files, in -p: also approve writes to protected paths (.git, .env*, AGENTS.md, .marv/…).
    /// Without it, those writes are refused.
    #[arg(long = "approve-protected")]
    pub approve_protected: bool,

    /// In -p only, for a disposable container or CI machine: run commands without the sandbox and approve each one
    /// (with access to everything this user can reach). Protected paths and egress after untrusted content still
    /// need their own flags: an unsandboxed command's output taints the session, so a container run needs
    /// --approve-tainted too. Never from the config, and refused in the TUI.
    #[arg(long = "dangerously-run-unsandboxed")]
    pub dangerously_run_unsandboxed: bool,

    /// In -p: use this project's instruction files (AGENTS.md, CLAUDE.md), skills and agent types as yours for this
    /// run, as if you'd trusted them (/trust in the TUI). Without it, they count only where you trusted exactly these
    /// files; otherwise the model reads the instruction files as the project's data, and its skills and agent types
    /// aren't offered.
    #[arg(long = "trust-project")]
    pub trust_project: bool,

    /// Work in another folder too (repeatable): Marv reads and changes files there, asked like the project's, and
    /// sandboxed commands can write there. The TUI saves the list for this project (/add-dir, /remove-dir); -p doesn't.
    /// Secret folders (~/.ssh, ~/.aws, ~/.marv…), the home folder and / are refused.
    #[arg(long = "add-dir", value_name = "PATH")]
    pub add_dir: Vec<String>,

    /// In -p: the run's time limit in seconds. The model is told its budget, each command is capped at the time left,
    /// and command results say how much is left. Nothing stops the run at the limit: the caller does.
    #[arg(long = "time-limit", value_name = "SECONDS")]
    pub time_limit: Option<u64>,

    /// In -p: the output style for this run: default (coding), general (research and writing), explain (teaching), or
    /// one of yours in ~/.marv/styles (default: your config's "style").
    #[arg(long = "style", value_name = "NAME")]
    pub style: Option<String>,

    /// In -p: attach an image (PNG, JPEG, WebP or GIF, at most 20 MB) to the prompt; repeat for more. A model that
    /// reads images sees it; otherwise your config's "imageModel" describes it. Either way the run is treated as
    /// holding outside content: anything that could send data out asks (or is refused, unattended).
    #[arg(long = "image", value_name = "FILE")]
    pub image: Vec<std::path::PathBuf>,

    /// In -p: after N tool calls with no word to the user, in a turn that changed no files, tell the model once to
    /// answer if it can (0: never). Default: your config's answerCheckpoint, else off in -p.
    #[arg(long = "answer-checkpoint", value_name = "N")]
    pub answer_checkpoint: Option<u32>,
    /// In -p: answers for the model's questions (ask_user), as a JSON object keyed by each question's text, e.g.
    /// {"Which database?": "SQLite"} (a list for several picks). Without it, -p refuses the questions and the model
    /// decides itself.
    #[arg(long = "answers", value_name = "FILE")]
    pub answers: Option<std::path::PathBuf>,

    /// In -p: `plan` explores read-only and hands in a plan (the JSON result's "plan") without changing anything;
    /// `default` is the usual run. In the TUI, /mode plan or shift+tab.
    #[arg(long = "mode", value_name = "MODE", value_parser = ["default", "plan"])]
    pub mode: Option<String>,

    /// Steps before the turn stops (0 never stops; default: your config's maxSteps).
    #[arg(long = "max-steps", value_name = "N")]
    pub max_steps: Option<u32>,

    /// Use a different model.
    #[arg(short = 'm', long)]
    pub model: Option<String>,

    /// Run a GGUF model on this machine with llama.cpp, for this run: Marv starts llama-server (from your PATH, or
    /// "llamaCpp": {"server"} in the config) and stops it when it exits. Nothing is saved.
    #[arg(long = "local-model", value_name = "GGUF")]
    pub local_model: Option<String>,

    /// Continue the latest session in this folder.
    #[arg(short = 'c', long = "continue")]
    pub continue_: bool,

    /// Pick an earlier session to resume.
    #[arg(short = 'r', long)]
    pub resume: bool,

    /// In -p: continue this saved session (its id, as /resume and `marv schedule list` show it) instead of starting
    /// one.
    #[arg(long = "session", value_name = "ID")]
    pub session: Option<String>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Alias for -p: run one non-interactive turn (no prompt: read stdin).
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        prompt: Vec<String>,
    },
    /// The mesh: wires between sandboxed agents.
    #[command(subcommand)]
    Mesh(MeshCommand),
    /// Update Marv to the newest release (npm or install.sh, however this one was installed).
    Update {
        /// Only say whether there's a newer release (exit 1 if there is), without updating.
        #[arg(long)]
        check: bool,
    },
    /// Sign in to your Marv account (free or paid) with the code it emails you. Marv works without one.
    Login {
        /// The email the plan was bought with (asked when not given).
        #[arg(long)]
        email: Option<String>,
    },
    /// Sign out of the Marv plan on this machine.
    Logout,
    /// Skills built into Marv: `marv skills add docs` adds skills for Word, Excel, PowerPoint and PDF files.
    #[command(subcommand)]
    Skills(SkillsCommand),
    /// Run a prompt on a schedule (cron), headless, and see the wake-ups Marv set to check back later.
    #[command(subcommand)]
    Schedule(ScheduleCommand),
    /// One scheduled task's run, started by `marv schedule run-due` or `run` (`schedule_cmd`).
    #[command(name = "__run-schedule", hide = true)]
    RunSchedule { id: String },
    /// One wake-up's run (#327), started by `marv schedule run-due` (`schedule_cmd`).
    #[command(name = "__wake", hide = true)]
    Wake { spec: String },
    /// Run as an Agent Client Protocol agent on stdin/stdout, for an editor (Zed, JetBrains, VS Code) to start.
    Acp,
    /// Plugins: skills, commands, agent types, hooks and MCP servers in one package (Claude Code's plugins work).
    #[command(subcommand)]
    Plugin(PluginCommand),
    /// Show your Marv plan: its status, and the model allowance used and left.
    Plan {
        /// Open the billing page to change or cancel the plan, or see invoices.
        #[arg(long)]
        manage: bool,
    },
    /// Serve sessions over HTTP for a web chat, a mobile app or Marv OS (docs/SERVE.md). Listens on this machine only
    /// unless --allow-remote; every request needs the token in serve-token in Marv's config folder.
    #[command(name = "serve")]
    Server {
        /// The port (0: any free one; the first line on stdout says which).
        #[arg(long, default_value_t = crate::serve::DEFAULT_PORT)]
        port: u16,
        /// The address to listen on.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Allow --host to be an address other machines can reach.
        #[arg(long)]
        allow_remote: bool,
        /// A web page allowed to call the server from a browser, e.g. http://localhost:5173 (repeatable).
        #[arg(long = "allow-origin", value_name = "ORIGIN")]
        allow_origin: Vec<String>,
        /// Refuse an approval or question nobody answered within this many seconds (0: wait until answered or
        /// interrupted; default: 10 minutes with no client connected).
        #[arg(long, value_name = "SECONDS")]
        approval_timeout: Option<u64>,
    },
    /// Converts one web page: `{html, url}` JSON on stdin, the result on stdout (the web reader's own process).
    #[command(name = "__html-convert", hide = true)]
    HtmlConvert,
    /// Runs the project's checks in the current folder (inside the sandbox): `marv_session::checks::runner`.
    #[command(name = "__run-checks", hide = true)]
    RunChecks { spec: String },
    /// The process door's relay, inside a sandbox (Marv #51): `marv_tools::relay`.
    #[command(name = "__relay", hide = true)]
    Relay { spec: String },
    /// The process tool's static file server for a project folder, inside a sandbox: `marv_tools::serve`.
    #[command(name = marv_tools::serve::SERVE_SUBCOMMAND, hide = true)]
    Serve { folder: String, port: u16 },
    /// Runs a command in a session of its own and kills its process group when `parent` dies (#165): `guard`.
    #[command(name = marv_sandbox::seatbelt_backend::GUARD_SUBCOMMAND, hide = true)]
    Guard {
        parent: u32,
        #[arg(last = true, required = true)]
        command: Vec<std::ffi::OsString>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ScheduleCommand {
    /// Schedule a prompt: `marv schedule add "0 9 * * 1-5" "triage new issues" --dir ~/repo`. Each run is a marv -p
    /// in that folder (refused calls are listed in its result), saved as a session you can /resume.
    Add {
        /// When, as a cron line in local time: minute hour day month weekday (e.g. "0 9 * * 1-5"), or @daily,
        /// @hourly, @weekly.
        cron: String,
        /// What to do (quote it, or give it as several words before the options).
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
        /// The folder it runs in (default: this one).
        #[arg(long, value_name = "PATH")]
        dir: Option<String>,
        /// Approve a scope ahead for its runs, as marv -p --approve (repeatable). Anything else is refused.
        #[arg(long = "approve", value_name = "SCOPE")]
        approve: Vec<String>,
    },
    /// List the scheduled tasks and the wake-ups Marv set.
    #[command(alias = "ls")]
    List,
    /// Remove a scheduled task or a wake-up by its id.
    #[command(alias = "remove")]
    Rm { id: String },
    /// Run a scheduled task now, here.
    Run { id: String },
    /// Start whatever is due (the OS timer runs this every minute).
    #[command(name = "run-due")]
    RunDue,
    /// Install the OS timer that runs `run-due` every minute (a systemd user timer, or a launchd agent on macOS).
    /// Shows what it writes and asks first.
    Install {
        /// Install without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Remove the OS timer.
    Uninstall,
}

#[derive(Debug, Subcommand)]
pub enum SkillsCommand {
    /// Add a skill set to ~/.marv/skills (no name: list the sets).
    Add {
        /// The set's name, e.g. `docs`.
        name: Option<String>,
        /// Replace files you changed since adding them.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum PluginCommand {
    /// Install a plugin: shows everything it adds, then asks (without a terminal, hooks and MCP servers need --yes).
    #[command(alias = "install")]
    Add {
        /// A folder, a git URL (`#ref` pins a branch, tag or commit), owner/repo on GitHub, or plugin@marketplace.
        source: String,
        /// Install without asking, hooks and MCP servers included.
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// List the installed plugins.
    #[command(alias = "ls")]
    List,
    /// Remove an installed plugin.
    #[command(alias = "remove", alias = "uninstall")]
    Rm { name: String },
    /// Turn a plugin on (from the next start).
    Enable { name: String },
    /// Turn a plugin off without removing it (from the next start).
    Disable { name: String },
    /// Plugin marketplaces: git repositories (or folders) with a .claude-plugin/marketplace.json.
    #[command(subcommand)]
    Marketplace(MarketplaceCommand),
}

#[derive(Debug, Subcommand)]
pub enum MarketplaceCommand {
    /// Add (or update) a marketplace from a git URL, owner/repo or a folder.
    Add { source: String },
    /// List the marketplaces and their plugins.
    #[command(alias = "ls")]
    List,
    /// Remove a marketplace (plugins installed from it stay).
    #[command(alias = "remove")]
    Rm { name: String },
}

#[derive(Debug, Subcommand)]
pub enum MeshCommand {
    /// List the live Marv switchboards on this machine.
    Ls,
    /// Ask for a wire, e.g. `marv mesh wire 'alpha -> beta:inbox'`; each Marv's user approves it.
    Wire {
        /// `<marv>[/<agent>] -> <marv>[/<agent>]:inbox`, or `<marv>[/<agent>] -> <receptacle>[:<mode>]`
        #[arg(num_args = 1.., trailing_var_arg = true)]
        spec: Vec<String>,
    },
    /// Plug another agent into a Marv's switchboard over stdin/stdout (use it as an MCP server command).
    Plug {
        /// The Marv's name (`marv mesh ls`).
        session: String,
        /// The plug's name (default `ext-<pid>`).
        #[arg(long = "as", value_name = "NAME")]
        name: Option<String>,
    },
}

/// What the process should do, resolved from the arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum Mode {
    /// The TUI. `resume`: `Some(true)` for -c (latest), `Some(false)` for -r (pick). `approve`: the `--approve`
    /// scopes (#98), which seed "always" like the config's list.
    Interactive {
        resume: Option<bool>,
        approve: Vec<String>,
    },
    /// `-p`/`run`. `prompt` is `-` for stdin.
    Headless {
        prompt: String,
    },
    MeshLs,
    /// `marv acp` (#316).
    Acp,
    /// `marv update [--check]`.
    Update {
        check: bool,
    },
    /// `marv login [--email <e>]`.
    Login {
        email: Option<String>,
    },
    Logout,
    /// `marv plan [--manage]`.
    Plan {
        manage: bool,
    },
    /// `marv skills add [<name>] [--force]`.
    SkillsAdd {
        name: Option<String>,
        force: bool,
    },
    /// `marv plugin …`.
    Plugin(marv_session::plugins::PluginCommand),
    MeshWire {
        spec: String,
    },
    /// `marv schedule …` (#317).
    Schedule(ScheduleCommand),
    /// `__run-schedule <id>`: one scheduled task's headless run.
    RunSchedule {
        id: String,
    },
    /// `__wake <wake-up>`: one wake-up's headless run (#327).
    Wake {
        spec: String,
    },
    MeshPlug {
        session: String,
        name: Option<String>,
    },
    /// `marv serve` (#315).
    Server(crate::serve::ServeOptions),
    HtmlConvert,
    RunChecks {
        spec: String,
    },
    Relay {
        spec: String,
    },
    Serve {
        folder: String,
        port: u16,
    },
    Guard {
        parent: u32,
        command: Vec<std::ffi::OsString>,
    },
}

impl Cli {
    /// `marv run <prompt>` is `marv -p <prompt>` (no prompt: stdin).
    pub fn mode(&self) -> Mode {
        match &self.command {
            Some(Command::Run { prompt }) => {
                Mode::Headless { prompt: if prompt.is_empty() { "-".into() } else { prompt.join(" ") } }
            }
            Some(Command::Mesh(MeshCommand::Ls)) => Mode::MeshLs,
            Some(Command::Update { check }) => Mode::Update { check: *check },
            Some(Command::Login { email }) => Mode::Login { email: email.clone() },
            Some(Command::Logout) => Mode::Logout,
            Some(Command::Acp) => Mode::Acp,
            Some(Command::Plan { manage }) => Mode::Plan { manage: *manage },
            Some(Command::Skills(SkillsCommand::Add { name, force })) => Mode::SkillsAdd { name: name.clone(), force: *force },
            Some(Command::Schedule(command)) => Mode::Schedule(command.clone()),
            Some(Command::RunSchedule { id }) => Mode::RunSchedule { id: id.clone() },
            Some(Command::Wake { spec }) => Mode::Wake { spec: spec.clone() },
            Some(Command::Plugin(command)) => {
                use marv_session::plugins::PluginCommand as P;
                Mode::Plugin(match command {
                    PluginCommand::Add { source, yes } => P::Add { source: source.clone(), yes: *yes },
                    PluginCommand::List => P::List,
                    PluginCommand::Rm { name } => P::Remove { name: name.clone() },
                    PluginCommand::Enable { name } => P::Enable { name: name.clone() },
                    PluginCommand::Disable { name } => P::Disable { name: name.clone() },
                    PluginCommand::Marketplace(MarketplaceCommand::Add { source }) => {
                        P::MarketplaceAdd { source: source.clone() }
                    }
                    PluginCommand::Marketplace(MarketplaceCommand::List) => P::MarketplaceList,
                    PluginCommand::Marketplace(MarketplaceCommand::Rm { name }) => P::MarketplaceRemove { name: name.clone() },
                })
            }
            Some(Command::Mesh(MeshCommand::Wire { spec })) => Mode::MeshWire { spec: spec.join(" ") },
            Some(Command::Mesh(MeshCommand::Plug { session, name })) => {
                Mode::MeshPlug { session: session.clone(), name: name.clone() }
            }
            Some(Command::Server { port, host, allow_remote, allow_origin, approval_timeout }) => {
                Mode::Server(crate::serve::ServeOptions {
                    host: host.clone(),
                    port: *port,
                    allow_remote: *allow_remote,
                    allow_origins: allow_origin.clone(),
                    approval_timeout: *approval_timeout,
                })
            }
            Some(Command::HtmlConvert) => Mode::HtmlConvert,
            Some(Command::RunChecks { spec }) => Mode::RunChecks { spec: spec.clone() },
            Some(Command::Relay { spec }) => Mode::Relay { spec: spec.clone() },
            Some(Command::Serve { folder, port }) => Mode::Serve { folder: folder.clone(), port: *port },
            Some(Command::Guard { parent, command }) => Mode::Guard { parent: *parent, command: command.clone() },
            None => match &self.prompt {
                Some(prompt) => Mode::Headless { prompt: prompt.clone() },
                None => Mode::Interactive {
                    resume: if self.continue_ {
                        Some(true)
                    } else if self.resume {
                        Some(false)
                    } else {
                        None
                    },
                    approve: self.approve.clone(),
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("marv").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn modes() {
        assert_eq!(parse(&[]).mode(), Mode::Interactive { resume: None, approve: vec![] });
        assert_eq!(parse(&["-c"]).mode(), Mode::Interactive { resume: Some(true), approve: vec![] });
        assert_eq!(parse(&["-r"]).mode(), Mode::Interactive { resume: Some(false), approve: vec![] });
        // #98: --approve is accepted in the TUI too, not only -p.
        assert_eq!(
            parse(&["--approve", "web", "-c"]).mode(),
            Mode::Interactive { resume: Some(true), approve: vec!["web".into()] }
        );
        assert_eq!(parse(&["-p", "fix it"]).mode(), Mode::Headless { prompt: "fix it".into() });
        assert_eq!(parse(&["-p", "-"]).mode(), Mode::Headless { prompt: "-".into() });
        assert_eq!(parse(&["run", "fix", "it"]).mode(), Mode::Headless { prompt: "fix it".into() });
        assert_eq!(parse(&["run"]).mode(), Mode::Headless { prompt: "-".into() });
        assert_eq!(
            parse(&["mesh", "wire", "alpha", "->", "beta:inbox"]).mode(),
            Mode::MeshWire { spec: "alpha -> beta:inbox".into() }
        );
        assert_eq!(
            parse(&["mesh", "plug", "alpha", "--as", "claude"]).mode(),
            Mode::MeshPlug { session: "alpha".into(), name: Some("claude".into()) }
        );
        assert_eq!(parse(&["update"]).mode(), Mode::Update { check: false });
        assert_eq!(parse(&["update", "--check"]).mode(), Mode::Update { check: true });
        assert_eq!(parse(&["login"]).mode(), Mode::Login { email: None });
        assert_eq!(parse(&["login", "--email", "a@b.c"]).mode(), Mode::Login { email: Some("a@b.c".into()) });
        assert_eq!(parse(&["logout"]).mode(), Mode::Logout);
        assert_eq!(parse(&["acp"]).mode(), Mode::Acp);
        assert_eq!(parse(&["plan"]).mode(), Mode::Plan { manage: false });
        assert_eq!(parse(&["plan", "--manage"]).mode(), Mode::Plan { manage: true });
        assert_eq!(parse(&["skills", "add"]).mode(), Mode::SkillsAdd { name: None, force: false });
        use marv_session::plugins::PluginCommand as P;
        assert_eq!(parse(&["plugin", "add", "o/r", "--yes"]).mode(), Mode::Plugin(P::Add { source: "o/r".into(), yes: true }));
        assert_eq!(parse(&["plugin", "install", "kit@m"]).mode(), Mode::Plugin(P::Add { source: "kit@m".into(), yes: false }));
        assert_eq!(parse(&["plugin", "rm", "kit"]).mode(), Mode::Plugin(P::Remove { name: "kit".into() }));
        assert_eq!(parse(&["plugin", "list"]).mode(), Mode::Plugin(P::List));
        assert_eq!(
            parse(&["plugin", "marketplace", "add", "o/r"]).mode(),
            Mode::Plugin(P::MarketplaceAdd { source: "o/r".into() })
        );
        assert_eq!(
            parse(&["skills", "add", "docs", "--force"]).mode(),
            Mode::SkillsAdd { name: Some("docs".into()), force: true }
        );
        assert_eq!(
            parse(&["schedule", "add", "0 9 * * 1-5", "triage", "issues", "--dir", "~/r", "--approve", "github"]).mode(),
            Mode::Schedule(ScheduleCommand::Add {
                cron: "0 9 * * 1-5".into(),
                prompt: vec!["triage".into(), "issues".into()],
                dir: Some("~/r".into()),
                approve: vec!["github".into()],
            })
        );
        assert_eq!(parse(&["schedule", "ls"]).mode(), Mode::Schedule(ScheduleCommand::List));
        assert_eq!(parse(&["schedule", "remove", "s1"]).mode(), Mode::Schedule(ScheduleCommand::Rm { id: "s1".into() }));
        assert_eq!(parse(&["schedule", "run-due"]).mode(), Mode::Schedule(ScheduleCommand::RunDue));
        assert_eq!(parse(&["schedule", "install", "--yes"]).mode(), Mode::Schedule(ScheduleCommand::Install { yes: true }));
        assert_eq!(parse(&["__run-schedule", "s1"]).mode(), Mode::RunSchedule { id: "s1".into() });
        assert_eq!(parse(&["__wake", "{}"]).mode(), Mode::Wake { spec: "{}".into() });
        assert_eq!(parse(&["-p", "x", "--session", "abc"]).session.as_deref(), Some("abc"));
        assert_eq!(parse(&["__html-convert"]).mode(), Mode::HtmlConvert);
        assert_eq!(parse(&["__run-checks", "{}"]).mode(), Mode::RunChecks { spec: "{}".into() });
        assert_eq!(parse(&["__relay", "{}"]).mode(), Mode::Relay { spec: "{}".into() });
        assert_eq!(parse(&["__serve", "dist", "4173"]).mode(), Mode::Serve { folder: "dist".into(), port: 4173 });
        assert_eq!(
            parse(&["__guard", "42", "--", "bash", "-c", "--x"]).mode(),
            Mode::Guard { parent: 42, command: vec!["bash".into(), "-c".into(), "--x".into()] }
        );
    }

    /// #124: the radio is the user's own config (or `/radio on`) only: no flag turns it on, so nothing that starts Marv
    /// for them (a script, a project's tooling) can.
    #[test]
    fn no_flag_turns_the_radio_on() {
        for args in [&["--radio"][..], &["--radio", "on"], &["--mesh-radio"], &["-p", "x", "--radio"]] {
            assert!(Cli::try_parse_from(std::iter::once("marv").chain(args.iter().copied())).is_err(), "{args:?}");
        }
    }

    #[test]
    fn headless_flags() {
        let cli = parse(&[
            "-p",
            "x",
            "--output",
            "stream-json",
            "--approve",
            "git_write",
            "--approve",
            "mesh:agent.parent.inbox",
            "--max-steps",
            "0",
            "-m",
            "m",
            "-c",
        ]);
        assert_eq!(cli.output, OutputFormat::StreamJson);
        assert_eq!(cli.approve, vec!["git_write", "mesh:agent.parent.inbox"]);
        assert!(!cli.approve_tainted && !cli.approve_protected);
        let opted = parse(&["-p", "x", "--approve", "web", "--approve-tainted", "--approve-protected"]);
        assert!(opted.approve_tainted && opted.approve_protected);
        assert!(!opted.trust_project && parse(&["-p", "x", "--trust-project"]).trust_project);
        assert_eq!(parse(&["-p", "x", "--style", "general"]).style.as_deref(), Some("general"));
        let images = parse(&["-p", "x", "--image", "a.png", "--image", "b.jpg"]).image;
        assert_eq!(images, [std::path::PathBuf::from("a.png"), std::path::PathBuf::from("b.jpg")]);
        assert_eq!(parse(&["-p", "x"]).answer_checkpoint, None);
        assert_eq!(parse(&["-p", "x", "--answer-checkpoint", "12"]).answer_checkpoint, Some(12));
        assert_eq!((cli.max_steps, cli.model.as_deref(), cli.continue_), (Some(0), Some("m"), true));
    }

    #[test]
    fn bad_values_are_errors() {
        let bad = |args: &[&str]| Cli::try_parse_from(std::iter::once("marv").chain(args.iter().copied())).is_err();
        assert!(bad(&["-p", "x", "--output", "yaml"]));
        assert!(bad(&["-p", "x", "--max-steps", "-1"]));
        assert!(bad(&["-p", "x", "--max-steps", "2.5"]));
        assert!(bad(&["-p"]));
        // The guard's command comes after `--` only, and there must be one.
        assert!(bad(&["__guard", "42"]));
        assert!(bad(&["__guard", "42", "--"]));
        assert!(bad(&["__guard", "42", "bash"]));
        assert!(bad(&["__guard", "x", "--", "bash"]));
    }

    #[test]
    fn the_command_line_is_well_formed() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    // The flag's help names the scope names by hand; it must not drift from the real list (#98).
    #[test]
    fn the_help_names_every_approve_scope() {
        let help: String = {
            use clap::CommandFactory as _;
            Cli::command()
                .get_arguments()
                .find(|a| a.get_long() == Some("approve"))
                .map(|a| a.get_long_help().or_else(|| a.get_help()).map(|h| h.to_string()).unwrap_or_default())
                .unwrap_or_default()
        };
        for (name, _) in marv_session::approvals::APPROVE_PREFIXES {
            assert!(help.contains(name), "the --approve help doesn't name \"{name}\": {help}");
        }
        assert!(help.contains("TUI"), "the help should say --approve works in the TUI too: {help}");
    }
}
