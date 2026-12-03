//! `wake_me` (#327): the model ends its turn and has Marv start a new one in this conversation later, with its note
//! as what to do then (CI takes 20 minutes, a deploy rolls out, a reviewer answers tomorrow).
//!
//! marv-rs only.
//! - The wake-up is kept by the host (marv-session's `schedule`, through [`WakeHost`]) with the session's id, in
//!   Marv's own folder. A running TUI fires its own session's; otherwise `marv schedule run-due` (the OS timer) does,
//!   as a `marv -p` run resuming the conversation.
//! - Only the main agent has it (`floor::MAIN_AGENT_ONLY`), and only where the conversation is saved: a wake-up
//!   resumes it. Not in plan mode (it isn't a read).
//! - It never asks: setting a wake-up gains nothing. The woken turn runs with the session's saved grants only (the
//!   config's `"approve"`), no yolo and no remembered "always", and anything else is refused, never asked
//!   (`docs/SECURITY.md`). The host enforces the limits (how many wait per session, how soon, how far ahead).
//! - Its result ends the turn ([`ToolOutput::ends_turn`]): there's nothing to do until the wake-up fires.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::types::{Tool, ToolContext, ToolError, ToolOutput};

pub const WAKE_ME: &str = "wake_me";
pub const MAX_NOTE: usize = 500;
pub const WAKE_ME_DESCRIPTION: &str = "End your turn now and have Marv start a new turn in this conversation later, for work that can't finish yet (CI is running, a deploy is rolling out, a reply is due). Give `in` (e.g. 15m, 2h, 1d) or `at` (an RFC 3339 time, e.g. 2026-12-03T15:00:00Z), and `note`: what to check and do then, and what you were waiting for; it's the next turn's prompt. The woken turn runs unattended with only what the user approved ahead of time: anything else is refused, so leave steps that need the user to them. Don't use it to wait a few seconds or minutes in this turn (use wait).";
/// The model's call without a host (the conversation isn't saved, or a subagent).
pub const NO_WAKE_HOST: &str = "Wake-ups aren't available here: this conversation isn't saved, so nothing could resume it.";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeMeInput {
    #[serde(rename = "in")]
    pub after: Option<String>,
    pub at: Option<String>,
    pub note: String,
}

pub struct WakeMe;

/// `15m`, `2h`, `1d`, `90s`, or a bare number of minutes: seconds.
pub fn parse_delay(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, unit) = match text.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => (&text[..i], text[i..].trim()),
        None => (text, "m"),
    };
    let n: u64 = number.parse().ok()?;
    let unit = match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        _ => return None,
    };
    n.checked_mul(unit)
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// An RFC 3339 time (`2026-12-03T15:00:00Z`, `…+01:00`, seconds optional, a space for the `T`): milliseconds since
/// the epoch. A time without an offset is refused: the model's idea of the user's zone is a guess.
pub fn parse_rfc3339(text: &str) -> Option<u64> {
    let text = text.trim();
    let (date, rest) = text.split_once(['T', 't', ' '])?;
    let mut parts = date.splitn(3, '-');
    let (y, m, d): (i64, u32, u32) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let (clock, offset_s): (&str, i64) = if let Some(clock) = rest.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else {
        let i = rest.rfind(['+', '-'])?;
        let (clock, offset) = rest.split_at(i);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let (oh, om) = offset[1..].split_once(':').unwrap_or((&offset[1..], "0"));
        let (oh, om): (i64, i64) = (oh.parse().ok()?, om.parse().ok()?);
        (clock, sign * (oh * 3600 + om * 60))
    };
    let mut fields = clock.split(':');
    let h: i64 = fields.next()?.parse().ok()?;
    let min: i64 = fields.next()?.parse().ok()?;
    let s: f64 = fields.next().map_or(Some(0.0), |s| s.parse().ok())?;
    if fields.next().is_some() || h > 23 || min > 59 || !(0.0..61.0).contains(&s) {
        return None;
    }
    let secs = days_from_civil(y, m, d) * 86_400 + h * 3600 + min * 60 + s as i64 - offset_s;
    u64::try_from(secs).ok().map(|s| s * 1000)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// When the call asks to be woken, in milliseconds since the epoch (`now_ms`: the clock, for tests).
pub fn wake_time(input: &WakeMeInput, now_ms: u64) -> Result<u64, String> {
    match (&input.after, &input.at) {
        (Some(after), None) => parse_delay(after)
            .map(|s| now_ms + s * 1000)
            .ok_or_else(|| format!("in: \"{after}\" isn't a delay like 15m, 2h or 1d")),
        (None, Some(at)) => parse_rfc3339(at)
            .ok_or_else(|| format!("at: \"{at}\" isn't an RFC 3339 time with its offset, like 2026-12-03T15:00:00Z")),
        _ => Err("give exactly one of in (e.g. 15m) or at (an RFC 3339 time)".into()),
    }
}

#[async_trait]
impl Tool for WakeMe {
    type Input = WakeMeInput;

    fn name(&self) -> &str {
        WAKE_ME
    }
    fn description(&self) -> &str {
        WAKE_ME_DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "in": {"type": "string", "description": "How long from now, e.g. 15m, 2h, 1d."},
                "at": {"type": "string", "description": "When, as an RFC 3339 time with its offset, e.g. 2026-12-03T15:00:00Z."},
                "note": {"type": "string", "minLength": 1, "maxLength": MAX_NOTE, "description": "What to check and do then, and what you were waiting for."}
            },
            "required": ["note"],
            "additionalProperties": false
        })
    }
    /// Whether it asks is `needs_approval`'s: never.
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Read
    }
    /// Marv's line about what was set.
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    fn check(&self, input: &WakeMeInput) -> Result<(), String> {
        if input.note.trim().is_empty() {
            return Err("note: must not be empty".into());
        }
        if input.note.chars().count() > MAX_NOTE {
            return Err(format!("note: at most {MAX_NOTE} characters"));
        }
        wake_time(input, now_ms()).map(|_| ())
    }
    fn label(&self, input: &WakeMeInput) -> String {
        match (&input.after, &input.at) {
            (Some(after), _) => format!("in {after}"),
            (_, Some(at)) => format!("at {at}"),
            _ => String::new(),
        }
    }
    fn needs_approval(&self, _input: &WakeMeInput) -> Option<bool> {
        Some(false)
    }
    // No checkpoint: it changes nothing in the project (Read).

    async fn run(&self, input: &WakeMeInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let Some(host) = &ctx.wake else { return Err(ToolError::new(NO_WAKE_HOST)) };
        let at = wake_time(input, now_ms()).map_err(ToolError::new)?;
        let text = host.set(at, input.note.trim()).map_err(ToolError::new)?;
        Ok(ToolOutput { ends_turn: true, ..ToolOutput::ok(text, "set") })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::types::WakeHost;

    #[derive(Default)]
    struct Host(Mutex<Vec<(u64, String)>>);
    impl WakeHost for Host {
        fn set(&self, at_ms: u64, note: &str) -> Result<String, String> {
            self.0.lock().unwrap().push((at_ms, note.into()));
            Ok("set".into())
        }
    }

    fn input(value: Value) -> WakeMeInput {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn delays_and_times_parse() {
        assert_eq!(parse_delay("15m"), Some(900));
        assert_eq!(parse_delay("2h"), Some(7200));
        assert_eq!(parse_delay("1d"), Some(86_400));
        assert_eq!(parse_delay("90 s"), Some(90));
        assert_eq!(parse_delay("20"), Some(1200), "a bare number is minutes");
        assert_eq!(parse_delay("soon"), None);
        assert_eq!(parse_delay("5w"), None);
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-10-13T08:05:09Z"), Some(1_791_878_709_000));
        assert_eq!(parse_rfc3339("2026-10-13T10:05:09+02:00"), Some(1_791_878_709_000));
        assert_eq!(parse_rfc3339("2026-10-13 08:05Z"), Some(1_791_878_700_000));
        assert_eq!(parse_rfc3339("2026-10-13T08:05:09"), None, "no offset: refused");
        assert_eq!(parse_rfc3339("2026-13-01T00:00:00Z"), None);
    }

    #[test]
    fn exactly_one_of_in_or_at() {
        assert!(wake_time(&input(json!({"note": "n"})), 0).is_err());
        assert!(wake_time(&input(json!({"in": "5m", "at": "2026-10-13T08:05:09Z", "note": "n"})), 0).is_err());
        assert_eq!(wake_time(&input(json!({"in": "5m", "note": "n"})), 1000), Ok(301_000));
        assert!(WakeMe.check(&input(json!({"in": "5m", "note": " "}))).is_err());
        assert!(WakeMe.check(&input(json!({"in": "5m", "note": "x".repeat(MAX_NOTE + 1)}))).is_err());
    }

    #[tokio::test]
    async fn sets_through_the_host_and_ends_the_turn() {
        let host = Arc::new(Host::default());
        let mut ctx = ToolContext::new(std::env::temp_dir());
        let call = input(json!({"in": "15m", "note": "  Check CI on #12, merge if green.  "}));
        let err = WakeMe.run(&call, &ctx).await.unwrap_err();
        assert_eq!(err.0, NO_WAKE_HOST);
        ctx.wake = Some(host.clone());
        let out = WakeMe.run(&call, &ctx).await.unwrap();
        assert!(out.ends_turn && !out.is_error);
        let set = host.0.lock().unwrap().clone();
        assert_eq!(set[0].1, "Check CI on #12, merge if green.");
        let ahead = set[0].0 as i64 - now_ms() as i64;
        assert!((890_000..=900_000).contains(&ahead), "{ahead}");
    }
}
