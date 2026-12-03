//! Scheduled tasks (#317) and the agent's own wake-ups (#327): what runs later, kept in Marv's folder.
//!
//! marv-rs only. One file, `<config dir>/schedules.json` ([`SCHEDULES_FILE`]; `MARV_CONFIG_DIR` moves it with the
//! rest), holds both:
//! - **Schedules** the person adds (`marv schedule add "0 9 * * 1-5" "triage new issues" --dir ~/repo`): a cron line,
//!   a prompt, a folder and the `--approve` scopes the run gets. Each run is a `marv -p` in that folder, with `-p`'s
//!   approval rules (refused calls are listed in its result), saved as a session `/resume` lists.
//! - **Wake-ups** the model sets with `wake_me` (`marv_tools::wake_me`): a time, a note and the session they resume.
//!   The woken turn runs with the session's saved grants only ([`SavedGrantsOnly`]): no yolo, no remembered "always",
//!   and nothing it would have to ask is asked. Limits: [`MAX_PENDING`] per session, at least [`MIN_DELAY_MS`] ahead,
//!   at most [`MAX_AHEAD_MS`], and at most [`MAX_CHAIN`] wake-ups set by woken turns in a row (a loop of check-backs
//!   needs the person to look in now and then).
//!
//! Who carries them out: nothing in this crate runs in the background. The OS scheduler (a systemd user timer or a
//! launchd agent, `marv schedule install`) runs `marv schedule run-due` every minute, which claims what's due here
//! ([`ScheduleStore::claim_due`]) and starts a `marv -p` for each. A running TUI fires its own session's wake-ups and
//! holds them meanwhile ([`Wakeup::held_ms`], refreshed while it runs), so `run-due` leaves those alone; a hold not
//! refreshed for [`HELD_FRESH_MS`] (the TUI quit or moved to another conversation) lapses.
//!
//! Every change is one read-change-write under an advisory lock on `schedules.json.lock`, so a claim is taken once
//! however many `run-due`s and TUIs look at the same moment. The file is written whole (temp file, then rename),
//! private like the sessions.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use marv_tools::{ApprovalRequest, Approver, Decision, WakeHost};
use serde::{Deserialize, Serialize};

pub const SCHEDULES_FILE: &str = "schedules.json";
/// Wake-ups waiting per session.
pub const MAX_PENDING: usize = 3;
/// The soonest a wake-up may be (the OS timer looks once a minute).
pub const MIN_DELAY_MS: u64 = 60_000;
/// The furthest ahead a wake-up may be.
pub const MAX_AHEAD_MS: u64 = 7 * 86_400_000;
/// Wake-ups set by woken turns in a row before the person has to look in.
pub const MAX_CHAIN: u32 = 12;
/// A TUI's hold on its session's wake-ups lapses when it isn't refreshed for this long.
pub const HELD_FRESH_MS: u64 = 3 * 60_000;

// ---- Cron ----

/// A five-field cron line (minute hour day-of-month month day-of-week), or `@hourly`, `@daily`, `@weekly`,
/// `@monthly`, `@yearly`. Fields take `*`, numbers, `a-b`, `*/n`, `a-b/n` and lists; months and weekdays take their
/// three-letter names; Sunday is 0 or 7. As in cron, a line restricting both the day of the month and the weekday
/// runs on either. Times are the machine's local time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    days_restricted: bool,
    weekdays_restricted: bool,
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

fn field(text: &str, what: &str, min: u32, max: u32, names: &[&str], names_from: u32) -> Result<u64, String> {
    let value = |v: &str| -> Result<u32, String> {
        if let Some(i) = names.iter().position(|n| n.eq_ignore_ascii_case(v)) {
            return Ok(i as u32 + names_from);
        }
        let n: u32 = v.parse().map_err(|_| format!("{what}: \"{v}\" isn't a number"))?;
        if n < min || n > max {
            return Err(format!("{what}: {n} is outside {min}-{max}"));
        }
        Ok(n)
    };
    let mut bits = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step.parse().map_err(|_| format!("{what}: \"{step}\" isn't a step"))?;
                if step == 0 {
                    return Err(format!("{what}: a step of 0"));
                }
                (range, step)
            }
            None => (part, 1),
        };
        let (from, to) = match range {
            "*" => (min, max),
            _ => match range.split_once('-') {
                Some((a, b)) => (value(a)?, value(b)?),
                // `5/15` means from 5 to the end, every 15.
                None if step > 1 => (value(range)?, max),
                None => {
                    let n = value(range)?;
                    (n, n)
                }
            },
        };
        if from > to {
            return Err(format!("{what}: {from}-{to} runs backwards"));
        }
        let mut n = from;
        while n <= to {
            bits |= 1 << n;
            n += step;
        }
    }
    Ok(bits)
}

impl Cron {
    pub fn parse(line: &str) -> Result<Self, String> {
        let line = line.trim();
        let expanded = match line.to_ascii_lowercase().as_str() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            _ => line,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err(format!(
                "\"{line}\" isn't a cron line: five fields (minute hour day month weekday), e.g. \"0 9 * * 1-5\""
            ));
        };
        let mut weekdays = field(weekday, "weekday", 0, 7, &WEEKDAYS, 0)?;
        if weekdays & (1 << 7) != 0 {
            weekdays = (weekdays | 1) & !(1 << 7);
        }
        Ok(Self {
            minutes: field(minute, "minute", 0, 59, &[], 0)?,
            hours: field(hour, "hour", 0, 23, &[], 0)?,
            days: field(day, "day", 1, 31, &[], 0)?,
            months: field(month, "month", 1, 12, &MONTHS, 1)?,
            weekdays,
            days_restricted: !day.starts_with('*'),
            weekdays_restricted: !weekday.starts_with('*'),
        })
    }

    fn day_matches(&self, day: u32, weekday: u32) -> bool {
        let (d, w) = (self.days & (1 << day) != 0, self.weekdays & (1 << weekday) != 0);
        match (self.days_restricted, self.weekdays_restricted) {
            (true, true) => d || w,
            _ => d && w,
        }
    }

    /// The first time after `after_s` (seconds since the epoch) it fires, in seconds. `offset_s(t)`: the local zone's
    /// offset from UTC at `t`, in seconds (the caller's clock; tests pass a fixed one). None within five years.
    pub fn next_after(&self, after_s: i64, offset_s: &dyn Fn(i64) -> i64) -> Option<i64> {
        let start = after_s.div_euclid(60) * 60 + 60;
        let first_day = (start + offset_s(start)).div_euclid(86_400);
        for day in first_day..first_day + 366 * 5 {
            let (_, month, dom) = crate::time::civil_from_days(day);
            // 1970-01-01 was a Thursday.
            let weekday = (day + 4).rem_euclid(7) as u32;
            if self.months & (1 << month) == 0 || !self.day_matches(dom, weekday) {
                continue;
            }
            for hour in (0..24).filter(|h| self.hours & (1 << h) != 0) {
                for minute in (0..60).filter(|m| self.minutes & (1 << m) != 0) {
                    let local = day * 86_400 + hour * 3600 + minute * 60;
                    // The offset at the moment itself: guessed from the local time, then corrected once (DST).
                    let guess = local - offset_s(local);
                    let at = local - offset_s(guess);
                    if at >= start {
                        return Some(at);
                    }
                }
            }
        }
        None
    }
}

// ---- The file ----

/// A task the person scheduled.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    pub id: String,
    pub cron: String,
    pub prompt: String,
    /// The folder it runs in (absolute).
    pub dir: PathBuf,
    /// `--approve` scopes for its runs, as typed (checked when added).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approve: Vec<String>,
    pub created_ms: u64,
    /// When it last started (claimed by `run-due` or `marv schedule run`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_ms: Option<u64>,
    /// How the last run ended: `marv -p`'s exit code and the session it saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_session: Option<String>,
}

impl Schedule {
    /// When it next runs after its last run (or its creation), in milliseconds.
    pub fn next_ms(&self, offset_s: &dyn Fn(i64) -> i64) -> Option<u64> {
        let cron = Cron::parse(&self.cron).ok()?;
        let after = self.last_run_ms.unwrap_or(self.created_ms) / 1000;
        cron.next_after(after as i64, offset_s).and_then(|s| u64::try_from(s).ok()).map(|s| s * 1000)
    }
}

/// A wake-up the model set (#327).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Wakeup {
    pub id: String,
    /// The session it resumes, and its project folder (sessions are kept per folder).
    pub session: String,
    pub dir: PathBuf,
    pub at_ms: u64,
    /// The model's words: the woken turn's prompt.
    pub note: String,
    pub created_ms: u64,
    /// Wake-ups set by woken turns in a row before this one (0: set in a person's turn).
    #[serde(default)]
    pub chain: u32,
    /// A running TUI with this session open fires it itself; `run-due` leaves it while this is fresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_ms: Option<u64>,
}

impl Wakeup {
    fn held(&self, now_ms: u64) -> bool {
        self.held_ms.is_some_and(|at| now_ms.saturating_sub(at) < HELD_FRESH_MS)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Schedules {
    #[serde(default)]
    pub schedules: Vec<Schedule>,
    #[serde(default)]
    pub wakeups: Vec<Wakeup>,
}

/// What `run-due` claimed: each is run once, by whoever claimed it.
#[derive(Debug, Default)]
pub struct Claimed {
    pub schedules: Vec<Schedule>,
    pub wakeups: Vec<Wakeup>,
}

/// A short id for a schedule (`s…`) or wake-up (`w…`).
fn new_id(prefix: char) -> String {
    format!("{prefix}{}", &marv_fs::random_hex()[..6])
}

/// `schedules.json` in Marv's folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleStore {
    pub path: PathBuf,
}

impl ScheduleStore {
    pub fn new(config_dir: &Path) -> Self {
        Self { path: config_dir.join(SCHEDULES_FILE) }
    }

    /// What's there (nothing yet: empty). A file that isn't readable JSON is an error, never silently replaced.
    pub fn load(&self) -> Result<Schedules, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Schedules::default()),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }

    /// One read-change-write under the lock. `change` returning Err leaves the file as it was.
    pub fn update<T>(&self, change: impl FnOnce(&mut Schedules) -> Result<T, String>) -> Result<T, String> {
        let shown = self.path.display().to_string();
        let dir = self.path.parent().ok_or_else(|| format!("{shown}: no folder"))?;
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let lock_path = self.path.with_extension("json.lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        lock.lock().map_err(|e| format!("{}: {e}", lock_path.display()))?;
        let mut all = self.load()?;
        let before = all.clone();
        let out = change(&mut all)?;
        if all != before {
            let text = serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?;
            write_whole(&self.path, &text).map_err(|e| format!("{shown}: {e}"))?;
        }
        drop(lock);
        Ok(out)
    }

    pub fn add_schedule(
        &self,
        cron: &str,
        prompt: &str,
        dir: &Path,
        approve: &[String],
        now_ms: u64,
    ) -> Result<Schedule, String> {
        Cron::parse(cron)?;
        if prompt.trim().is_empty() {
            return Err("The prompt is empty.".into());
        }
        let schedule = Schedule {
            id: new_id('s'),
            cron: cron.trim().to_string(),
            prompt: prompt.to_string(),
            dir: dir.to_path_buf(),
            approve: approve.to_vec(),
            created_ms: now_ms,
            last_run_ms: None,
            last_exit: None,
            last_session: None,
        };
        self.update(|all| {
            all.schedules.push(schedule.clone());
            Ok(schedule)
        })
    }

    /// Sets a wake-up, within the limits. `held`: a TUI set it and will fire it itself.
    pub fn add_wakeup(&self, wakeup: WakeupRequest<'_>, now_ms: u64) -> Result<Wakeup, String> {
        if wakeup.at_ms < now_ms + MIN_DELAY_MS {
            return Err(format!(
                "Not set: a wake-up must be at least {} minute ahead. To wait less, use the wait tool.",
                MIN_DELAY_MS / 60_000
            ));
        }
        if wakeup.at_ms > now_ms + MAX_AHEAD_MS {
            return Err(format!("Not set: a wake-up can be at most {} days ahead.", MAX_AHEAD_MS / 86_400_000));
        }
        if wakeup.chain >= MAX_CHAIN {
            return Err(format!(
                "Not set: woken turns have set {MAX_CHAIN} wake-ups in a row. Say what's left so the user can pick it up."
            ));
        }
        let made = Wakeup {
            id: new_id('w'),
            session: wakeup.session.to_string(),
            dir: wakeup.dir.to_path_buf(),
            at_ms: wakeup.at_ms,
            note: wakeup.note.to_string(),
            created_ms: now_ms,
            chain: wakeup.chain,
            held_ms: wakeup.held.then_some(now_ms),
        };
        self.update(|all| {
            if all.wakeups.iter().filter(|w| w.session == made.session).count() >= MAX_PENDING {
                return Err(format!(
                    "Not set: this conversation already has {MAX_PENDING} wake-ups waiting (the user can cancel them with /wakeups)."
                ));
            }
            all.wakeups.push(made.clone());
            Ok(made)
        })
    }

    /// Takes out a schedule or wake-up by id; what it was, if there was one.
    pub fn remove(&self, id: &str) -> Result<Option<String>, String> {
        self.update(|all| {
            if let Some(i) = all.schedules.iter().position(|s| s.id == id) {
                return Ok(Some(format!("schedule {}", all.schedules.remove(i).id)));
            }
            if let Some(i) = all.wakeups.iter().position(|w| w.id == id) {
                return Ok(Some(format!("wake-up {}", all.wakeups.remove(i).id)));
            }
            Ok(None)
        })
    }

    /// A session's wake-ups, soonest first.
    pub fn for_session(&self, session: &str) -> Result<Vec<Wakeup>, String> {
        let mut list: Vec<Wakeup> = self.load()?.wakeups.into_iter().filter(|w| w.session == session).collect();
        list.sort_by_key(|w| w.at_ms);
        Ok(list)
    }

    /// Cancels a session's wake-ups: one by id, or all (`None`). How many went.
    pub fn cancel(&self, session: &str, id: Option<&str>) -> Result<usize, String> {
        self.update(|all| {
            let before = all.wakeups.len();
            all.wakeups.retain(|w| w.session != session || id.is_some_and(|id| w.id != id));
            Ok(before - all.wakeups.len())
        })
    }

    /// Claims what's due at `now_ms`: each due schedule's `last_run_ms` is set to now, and each due wake-up no TUI
    /// holds is taken out. A schedule missed for a while (the machine was off) runs once, not once per missed time.
    pub fn claim_due(&self, now_ms: u64, offset_s: &dyn Fn(i64) -> i64) -> Result<Claimed, String> {
        self.update(|all| {
            let mut claimed = Claimed::default();
            for schedule in &mut all.schedules {
                if schedule.next_ms(offset_s).is_some_and(|at| at <= now_ms) {
                    schedule.last_run_ms = Some(now_ms);
                    claimed.schedules.push(schedule.clone());
                }
            }
            let (due, rest): (Vec<Wakeup>, Vec<Wakeup>) =
                all.wakeups.drain(..).partition(|w| w.at_ms <= now_ms && !w.held(now_ms));
            all.wakeups = rest;
            claimed.wakeups = due;
            Ok(claimed)
        })
    }

    /// For a TUI with `session` open: holds its wake-ups (so `run-due` leaves them) and takes out the one due now,
    /// if any (the soonest), for it to fire.
    pub fn hold_and_claim(&self, session: &str, now_ms: u64) -> Result<Option<Wakeup>, String> {
        self.update(|all| {
            for w in all.wakeups.iter_mut().filter(|w| w.session == session) {
                w.held_ms = Some(now_ms);
            }
            let due = all
                .wakeups
                .iter()
                .enumerate()
                .filter(|(_, w)| w.session == session && w.at_ms <= now_ms)
                .min_by_key(|(_, w)| w.at_ms)
                .map(|(i, _)| i);
            Ok(due.map(|i| all.wakeups.remove(i)))
        })
    }

    /// For a TUI with `session` open but busy: holds its wake-ups without taking any.
    pub fn hold(&self, session: &str, now_ms: u64) -> Result<(), String> {
        self.update(|all| {
            for w in all.wakeups.iter_mut().filter(|w| w.session == session) {
                w.held_ms = Some(now_ms);
            }
            Ok(())
        })
    }

    /// The TUI left `session` (quit, or opened another): `run-due` may fire its wake-ups from now on.
    pub fn release(&self, session: &str) -> Result<(), String> {
        self.update(|all| {
            for w in all.wakeups.iter_mut().filter(|w| w.session == session) {
                w.held_ms = None;
            }
            Ok(())
        })
    }

    /// Records how a schedule's run ended (the run itself, at its end).
    pub fn record_run(&self, id: &str, exit: i32, session: Option<&str>) -> Result<(), String> {
        self.update(|all| {
            if let Some(s) = all.schedules.iter_mut().find(|s| s.id == id) {
                s.last_exit = Some(exit);
                s.last_session = session.map(str::to_string);
            }
            Ok(())
        })
    }

    /// Claims one schedule to run now (`marv schedule run <id>`).
    pub fn claim_one(&self, id: &str, now_ms: u64) -> Result<Schedule, String> {
        self.update(|all| {
            let schedule = all.schedules.iter_mut().find(|s| s.id == id).ok_or_else(|| format!("No schedule {id}."))?;
            schedule.last_run_ms = Some(now_ms);
            Ok(schedule.clone())
        })
    }
}

/// What `wake_me` asks for.
pub struct WakeupRequest<'a> {
    pub session: &'a str,
    pub dir: &'a Path,
    pub at_ms: u64,
    pub note: &'a str,
    pub chain: u32,
    pub held: bool,
}

/// Writes the whole file privately (0600) through a temp file and a rename: never half-written.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let temp = PathBuf::from(format!("{}.{}.{}.tmp", path.display(), std::process::id(), marv_fs::random_hex()));
    let attempt = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if attempt.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    attempt
}

// ---- Woken turns ----

/// A time as the person and the model read it: `2026-12-03 14:05 UTC`.
pub fn shown_time(ms: u64) -> String {
    let iso = crate::time::iso(ms);
    format!("{} {} UTC", &iso[..10], &iso[11..16])
}

/// How far off `at_ms` is from `now_ms`, roughly: "in 15 min", "in 2 h", "in 3 days", "now".
pub fn shown_in(at_ms: u64, now_ms: u64) -> String {
    let minutes = at_ms.saturating_sub(now_ms).div_ceil(60_000);
    match minutes {
        0 => "now".into(),
        1..=119 => format!("in {minutes} min"),
        120..=2879 => format!("in {} h", minutes / 60),
        _ => format!("in {} days", minutes / 1440),
    }
}

/// The transcript's line for a woken turn, in Marv's voice (sessions.rs titles a chat of only woken turns by it).
pub fn wake_line(wakeup: &Wakeup) -> String {
    format!("Woken by a wake-up set {} ({})", shown_time(wakeup.created_ms), wakeup.id)
}

/// What the woken turn's model reads: who started it, what it may do, then its own note.
pub fn wake_prompt(wakeup: &Wakeup) -> String {
    format!(
        "Marv: this turn was started by the wake-up you set at {}. Nobody is at the terminal: only what the user \
         approved ahead of time runs, and anything else is refused, not asked. Leave such steps to the user and say \
         what's left. Your note:\n{}",
        shown_time(wakeup.created_ms),
        wakeup.note
    )
}

/// The woken turn's approver: answers from the session's saved grants (the config's `"approve"`, as
/// `SessionInit::pre_approved`) and nothing else. Never asks a person: what isn't covered, or must be asked every time
/// (egress after untrusted content, a protected path, a memory in a tainted session), is "no one to ask". The session
/// uses it for every wake-up turn instead of the client's approver, whoever the client is (`MarvSession::run_turn`).
pub struct SavedGrantsOnly {
    pub prefixes: Vec<String>,
}

impl SavedGrantsOnly {
    pub fn new(pre_approved: &[String]) -> Self {
        Self { prefixes: crate::approvals::seed_prefixes(pre_approved).unwrap_or_default() }
    }
}

#[async_trait]
impl Approver for SavedGrantsOnly {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        let must_ask = request.must_ask || request.protected.is_some() || request.persists;
        if !must_ask && crate::approvals::prefix_covers(&self.prefixes, &request.scope.key) {
            Decision::Yes
        } else {
            Decision::Unavailable
        }
    }
}

/// The session's [`WakeHost`] for one turn: its id and folder now, how many woken turns led here, and whether a TUI
/// holds its wake-ups.
pub struct SessionWakeups {
    pub store: ScheduleStore,
    pub session: String,
    pub dir: PathBuf,
    pub chain: u32,
    pub held: bool,
    /// Marv's OS timer is installed: a wake-up fires even once the client has quit.
    pub timer: bool,
}

/// `wake_me`'s result in a TUI without Marv's OS timer: the wake-up fires only while it stays open.
pub const NO_TIMER_NOTE: &str =
    " It fires only while this Marv stays open: the user hasn't installed Marv's timer (marv schedule install).";

impl WakeHost for SessionWakeups {
    fn set(&self, at_ms: u64, note: &str) -> Result<String, String> {
        let now = crate::time::now_ms();
        let request = WakeupRequest { session: &self.session, dir: &self.dir, at_ms, note, chain: self.chain, held: self.held };
        let made = self.store.add_wakeup(request, now)?;
        let mut text = format!(
            "Wake-up {} set for {} ({}). Your turn ends here; the next starts then with your note.",
            made.id,
            shown_time(made.at_ms),
            shown_in(made.at_ms, now)
        );
        if self.held && !self.timer {
            text.push_str(NO_TIMER_NOTE);
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UTC: &dyn Fn(i64) -> i64 = &|_| 0;
    // 2026-12-03T00:00:00Z, a Thursday.
    const DAY: i64 = 1_796_256_000;

    fn temp() -> (crate::worktree::tests::Temp, ScheduleStore) {
        let dir = crate::worktree::tests::Temp::new("schedule");
        let store = ScheduleStore::new(&dir.0);
        (dir, store)
    }

    fn request<'a>(session: &'a str, at_ms: u64) -> WakeupRequest<'a> {
        WakeupRequest { session, dir: Path::new("/p"), at_ms, note: "check CI", chain: 0, held: false }
    }

    #[test]
    fn cron_lines_parse_and_fire() {
        assert_eq!(crate::time::iso(DAY as u64 * 1000), "2026-12-03T00:00:00.000Z");
        let weekdays_9 = Cron::parse("0 9 * * 1-5").unwrap();
        assert_eq!(weekdays_9.next_after(DAY, UTC), Some(DAY + 9 * 3600), "Thursday 09:00");
        // Friday 09:00 after Thursday's; then Monday (skips the weekend).
        assert_eq!(weekdays_9.next_after(DAY + 9 * 3600, UTC), Some(DAY + 86_400 + 9 * 3600));
        assert_eq!(weekdays_9.next_after(DAY + 86_400 + 9 * 3600, UTC), Some(DAY + 4 * 86_400 + 9 * 3600));
        assert_eq!(Cron::parse("*/15 * * * *").unwrap().next_after(DAY + 60, UTC), Some(DAY + 15 * 60));
        assert_eq!(Cron::parse("@daily").unwrap().next_after(DAY, UTC), Some(DAY + 86_400));
        assert_eq!(Cron::parse("30 8 * * sun").unwrap(), Cron::parse("30 8 * * 7").unwrap());
        assert_eq!(Cron::parse("0 0 1 jan *").unwrap(), Cron::parse("@yearly").unwrap());
        // Day of month and weekday both restricted: either one (the 1st, or a Monday).
        let either = Cron::parse("0 0 1 * mon").unwrap();
        assert_eq!(either.next_after(DAY, UTC), Some(DAY + 4 * 86_400), "Monday the 7th comes before the 1st");
        // The local zone: 09:00 at UTC+1 is 08:00 UTC.
        assert_eq!(weekdays_9.next_after(DAY, &|_| 3600), Some(DAY + 8 * 3600));
        for bad in ["", "0 9 * *", "61 * * * *", "* 24 * * *", "* * 0 * *", "*/0 * * * *", "5-1 * * * *", "x * * * *"] {
            assert!(Cron::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_due_schedule_is_claimed_once_and_a_missed_one_runs_once() {
        let (_dir, store) = temp();
        let now = DAY as u64 * 1000;
        let s = store.add_schedule("0 9 * * *", "triage", Path::new("/repo"), &["github".into()], now).unwrap();
        assert!(store.add_schedule("0 9 * *", "x", Path::new("/repo"), &[], now).is_err());
        assert!(store.claim_due(now + 3_600_000, UTC).unwrap().schedules.is_empty(), "not 09:00 yet");
        // Three days later (the machine was off): one run, not three.
        let later = now + 3 * 86_400_000;
        let claimed = store.claim_due(later, UTC).unwrap();
        assert_eq!(claimed.schedules.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), [s.id.as_str()]);
        assert_eq!(claimed.schedules[0].approve, ["github"]);
        assert!(store.claim_due(later + 60_000, UTC).unwrap().schedules.is_empty(), "claimed already");
        store.record_run(&s.id, 3, Some("sess-1")).unwrap();
        let saved = &store.load().unwrap().schedules[0];
        assert_eq!((saved.last_exit, saved.last_session.as_deref()), (Some(3), Some("sess-1")));
        assert_eq!(store.remove(&s.id).unwrap(), Some(format!("schedule {}", s.id)));
        assert_eq!(store.remove(&s.id).unwrap(), None);
    }

    /// #327: the limits: how many wait per session, how soon, how far ahead, how many woken turns in a row.
    #[test]
    fn wake_up_limits_are_enforced() {
        let (_dir, store) = temp();
        let now = 1_000_000_000_000;
        assert!(store.add_wakeup(request("a", now + 30_000), now).unwrap_err().contains("at least 1 minute"));
        assert!(store.add_wakeup(request("a", now + MAX_AHEAD_MS + 1), now).unwrap_err().contains("at most 7 days"));
        for _ in 0..MAX_PENDING {
            store.add_wakeup(request("a", now + MIN_DELAY_MS), now).unwrap();
        }
        let full = store.add_wakeup(request("a", now + MIN_DELAY_MS), now).unwrap_err();
        assert!(full.contains("already has 3 wake-ups"), "{full}");
        // Another session has its own allowance.
        store.add_wakeup(request("b", now + MIN_DELAY_MS), now).unwrap();
        let chained = WakeupRequest { chain: MAX_CHAIN, ..request("c", now + MIN_DELAY_MS) };
        assert!(store.add_wakeup(chained, now).unwrap_err().contains("in a row"));
        assert_eq!(store.load().unwrap().wakeups.len(), MAX_PENDING + 1);
        assert_eq!(store.cancel("a", None).unwrap(), MAX_PENDING);
        assert_eq!(store.for_session("a").unwrap(), []);
    }

    /// A TUI holds its session's wake-ups and fires them itself; `run-due` takes them only once the hold lapses.
    #[test]
    fn held_wake_ups_are_left_to_their_tui_until_the_hold_lapses() {
        let (_dir, store) = temp();
        let now = 1_000_000_000_000;
        let held = store.add_wakeup(WakeupRequest { held: true, ..request("a", now + MIN_DELAY_MS) }, now).unwrap();
        let free = store.add_wakeup(request("b", now + MIN_DELAY_MS), now).unwrap();
        let due = now + MIN_DELAY_MS;
        let claimed = store.claim_due(due, UTC).unwrap();
        assert_eq!(claimed.wakeups, [free]);
        assert_eq!(store.hold_and_claim("a", due - 1).unwrap(), None, "not due yet, but held again");
        assert!(store.claim_due(due + HELD_FRESH_MS - 2, UTC).unwrap().wakeups.is_empty(), "still held");
        assert_eq!(store.claim_due(due + HELD_FRESH_MS, UTC).unwrap().wakeups.len(), 1, "the hold lapsed");
        let again = store.add_wakeup(WakeupRequest { held: true, ..request("a", now + MIN_DELAY_MS) }, now).unwrap();
        store.release("a").unwrap();
        assert_eq!(store.claim_due(due, UTC).unwrap().wakeups[0].id, again.id, "released: run-due fires it");
        let mine = store.add_wakeup(request("a", now + MIN_DELAY_MS), now).unwrap();
        assert_eq!(store.hold_and_claim("a", due).unwrap().map(|w| w.id), Some(mine.id));
        assert_ne!(held.id, again.id);
    }

    fn approval(key: &str) -> ApprovalRequest {
        ApprovalRequest {
            reason: false,
            persists: false,
            tool: "github".into(),
            label: "x".into(),
            preview: marv_tools::Preview::default(),
            scope: marv_tools::Scope { key: key.into(), description: key.into() },
            agent: None,
            network: false,
            once: true,
            must_ask: false,
            protected: None,
            door: None,
        }
    }

    #[tokio::test]
    async fn the_woken_turns_approver_answers_from_saved_grants_only() {
        let grants = SavedGrantsOnly::new(&["github".into()]);
        assert_eq!(grants.approve(approval("github:pr merge")).await, Decision::Yes);
        assert_eq!(grants.approve(approval("bash::make")).await, Decision::Unavailable);
        assert_eq!(
            grants.approve(ApprovalRequest { must_ask: true, ..approval("github:pr merge") }).await,
            Decision::Unavailable
        );
        let none = SavedGrantsOnly::new(&[]);
        assert_eq!(none.approve(approval("github:pr merge")).await, Decision::Unavailable);
    }

    #[test]
    fn times_read_plainly() {
        assert_eq!(shown_time(DAY as u64 * 1000 + 14 * 3_600_000 + 5 * 60_000), "2026-12-03 14:05 UTC");
        assert_eq!(shown_in(15 * 60_000, 0), "in 15 min");
        assert_eq!(shown_in(3 * 3_600_000, 0), "in 3 h");
        assert_eq!(shown_in(3 * 86_400_000, 0), "in 3 days");
        assert_eq!(shown_in(0, 10), "now");
    }
}
