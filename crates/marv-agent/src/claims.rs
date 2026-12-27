//! Detects a final reply that says the tests or the build pass when nothing ran after the turn's last file change.
//! The loop then asks once per turn for the run, or for a plain "not run" (like `announce`'s continue).
//!
//! marv-rs only (no Marv TS counterpart); the agent.rs header records the wiring. A user stops trusting an agent
//! the first time "all tests pass" turns out to mean "I didn't run them": the main prompt's `# Ending a turn`
//! (`marv_session::prompt::ENDING_A_TURN`) asks for the report, and this checks the one claim the loop can check,
//! whatever the model.
//!
//! The text side is deliberately conservative, as in `announce`. A false nudge costs a request and puzzles the
//! model; a miss only costs the nudge:
//! - a sentence with "test(s)", "suite", "spec(s)" or "build", followed within four words by "pass", "passes",
//!   "passed", "passing", "green", "succeeds" or "succeeded";
//! - not a question, and not hedged or negated ("should pass", "didn't run the tests", "if the tests pass");
//! - not "a test that passes an empty string": a relative or "to"/"for" between the two words, or an object after
//!   the verb ("passes the …", "passes an …"), doesn't count;
//! - code blocks are left out.
//!
//! The loop side ([`Check`]) is what makes it safe to fire: a call in this turn changed a file and no command
//! (`ToolKind::Execute`: bash, a subagent, an MCP tool) ran after it, or the ones that did failed. A reply that recalls
//! an earlier turn's run with no change since never fires.
//!
//! What counts as a run ([`Check::after_command`]): any command at first, so `edit, git diff, "all tests pass"` went
//! unquestioned, and so did a failed `cargo test`. Now a call that can't have checked anything (a command that only
//! reads, a look at a background process, a plain wait) leaves the state as it was, and a failed command is
//! remembered: a claim after it gets [`failed_claim_note`]. Once a command has succeeded, a later failure (`git push`)
//! says nothing about the tests.

use crate::repetition::{command_only_reads, failed_ending, waits};

/// What is known of this turn's last change when the reply says the tests pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Check {
    /// Nothing changed in this turn, or a command has succeeded since.
    #[default]
    Checked,
    /// Nothing has run since the change.
    Unchecked,
    /// The last command that ran since the change failed: how it ended ("exit code 101").
    Failed(String),
}

impl Check {
    /// After a command (`ToolKind::Execute`) that ran, with what it returned.
    pub fn after_command(&mut self, name: &str, arguments: &str, output: &str, is_error: bool) {
        if *self == Self::Checked || checks_nothing(name, arguments) {
            return;
        }
        match failed_ending(name, output) {
            Some(ending) => *self = Self::Failed(ending),
            // A command refused before it ran (no one to approve it) checked nothing.
            None if name == "bash" && is_error => {}
            None => *self = Self::Checked,
        }
    }

    /// What to tell the model when its reply says the tests or the build pass; `None`: nothing speaks against it.
    pub fn note(&self) -> Option<String> {
        match self {
            Self::Checked => None,
            Self::Unchecked => Some(UNCHECKED_CLAIM_NOTE.to_string()),
            Self::Failed(ending) => Some(failed_claim_note(ending)),
        }
    }
}

/// A command that only reads, a look at a background process or stopping one, or a wait. Not a `wait` with a command
/// condition (it may be the test run), and not starting a process.
fn checks_nothing(name: &str, arguments: &str) -> bool {
    let args = || serde_json::from_str::<serde_json::Value>(arguments).unwrap_or_default();
    match name {
        "bash" => command_only_reads(arguments),
        "process" => waits(name, arguments) || args()["action"] == "stop",
        "wait" => !args()["conditions"].as_array().is_some_and(|all| all.iter().any(|c| c["type"] == "command")),
        _ => waits(name, arguments),
    }
}

/// What the model is told after a reply that said the tests or the build pass with nothing run since its last change.
pub const UNCHECKED_CLAIM_NOTE: &str = "(Automatic note from Marv, the program running you) Your last reply says the tests or the build pass, but nothing has run since your last file change in this turn. Run them now and report what they show, or, if you can't, say plainly that they weren't run.";

/// What the model is told after a reply that said the tests or the build pass when the last command since its last
/// change failed.
pub fn failed_claim_note(ending: &str) -> String {
    format!(
        "(Automatic note from Marv, the program running you) Your last reply says the tests or the build pass, but the last command you ran since your last file change failed ({ending}). Fix it and run it again, or say plainly what failed."
    )
}

/// How many words may come between the subject ("tests") and the verb ("pass").
const MAX_GAP: usize = 4;

const SUBJECTS: &[&str] = &["test", "tests", "suite", "spec", "specs", "build"];

const PASSED: &[&str] = &["pass", "passes", "passed", "passing", "green", "succeeds", "succeeded"];

/// Words that make a sentence something other than a claim: a hedge, a condition or a negation.
const HEDGES: &[&str] = &[
    "should",
    "would",
    "will",
    "might",
    "may",
    "could",
    "can",
    "if",
    "once",
    "unless",
    "until",
    "when",
    "not",
    "never",
    "no",
    "probably",
    "likely",
    "expect",
    "unverified",
    "untested",
    "unrun",
    "assuming",
];

/// Between the subject and the verb, these make the verb belong to something else ("a test that passes …").
const BREAKS: &[&str] = &["that", "which", "who", "to", "for"];

/// After the verb, these make it "pass something" rather than "succeed" ("passes an empty string").
const OBJECTS: &[&str] = &["a", "an", "the", "its", "their", "it", "them", "this", "that", "null", "none", "empty"];

/// Whether a finished reply claims that the tests or the build pass.
pub fn claims_a_passing_check(text: &str) -> bool {
    prose(text).split(['.', '!', '\n', ';']).any(claims)
}

/// The reply without its fenced code blocks: output shown in a block isn't the reply's claim.
fn prose(text: &str) -> String {
    text.split("```").step_by(2).collect::<Vec<_>>().join(" ")
}

fn claims(sentence: &str) -> bool {
    let lower = sentence.to_lowercase();
    if lower.contains('?') || lower.contains("n't") || lower.contains("n’t") {
        return false;
    }
    let words: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    if words.iter().any(|w| HEDGES.contains(w)) {
        return false;
    }
    words.iter().enumerate().filter(|(_, w)| SUBJECTS.contains(w)).any(|(i, _)| {
        let window = &words[i + 1..words.len().min(i + 2 + MAX_GAP)];
        let Some(at) = window.iter().position(|w| PASSED.contains(w)) else { return false };
        let between = &window[..at];
        let next = words.get(i + 1 + at + 1);
        !between.iter().any(|w| BREAKS.contains(w) || SUBJECTS.contains(w)) && !next.is_some_and(|w| OBJECTS.contains(w))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fires_on_a_plain_claim() {
        assert!(claims_a_passing_check("Fixed the parser. All tests pass."));
        assert!(claims_a_passing_check("Done: the build succeeds and all 42 tests are passing."));
        assert!(claims_a_passing_check("- `a.rs`: handles CRLF\n- the test suite is green"));
        assert!(claims_a_passing_check("The new test I added passes."));
        assert!(claims_a_passing_check("Tests passed; the change is in."));
        assert!(claims_a_passing_check("**Tests: passing**"));
    }

    #[test]
    fn only_a_command_that_can_check_something_counts_and_a_failed_one_is_remembered() {
        let after = |from: Check, name: &str, args: serde_json::Value, output: &str, is_error: bool| {
            let mut check = from;
            check.after_command(name, &args.to_string(), output, is_error);
            check
        };
        let bash = |command: &str| serde_json::json!({ "command": command });
        let failed = || Check::Failed("exit code 101".into());
        let ok = "ok\n\n[exit code 0]";
        for (name, args) in [
            ("bash", bash("git diff")),
            ("process", serde_json::json!({"action": "logs", "name": "web"})),
            ("process", serde_json::json!({"action": "stop", "name": "web"})),
            ("wait", serde_json::json!({"conditions": [{"type": "port", "port": 3000}]})),
        ] {
            assert_eq!(after(Check::Unchecked, name, args.clone(), ok, false), Check::Unchecked, "{name} {args}");
            assert_eq!(after(failed(), name, args, ok, false), failed());
        }
        for (name, args) in [
            ("bash", bash("cargo test")),
            // How these are used can't be told: they count, as before.
            ("process", serde_json::json!({"action": "start", "command": "npm test"})),
            ("wait", serde_json::json!({"conditions": [{"type": "command", "cmd": "make test"}]})),
            ("agent", serde_json::json!({"prompt": "run the tests"})),
        ] {
            assert_eq!(after(Check::Unchecked, name, args, ok, false), Check::Checked, "{name}");
        }
        let broken = "error: boom\n\n[exit code 101]\n\nMarv: a note";
        assert_eq!(after(Check::Unchecked, "bash", bash("cargo test"), broken, false), failed());
        assert_eq!(after(failed(), "bash", bash("cargo test"), ok, false), Check::Checked);
        // Checked, then something else failed: the tests did pass.
        assert_eq!(after(Check::Checked, "bash", bash("git push"), broken, false), Check::Checked);
        let refused = "bash needs the user's approval, and there's no one to ask.";
        assert_eq!(after(Check::Unchecked, "bash", bash("cargo test"), refused, true), Check::Unchecked);
        // The test tool says it in its first line.
        let tests = "cargo: 1 failed, 11 passed in 2.0s · exit code 101\n$ cargo test\n\nFAILED a::b";
        assert_eq!(after(Check::Unchecked, "test", serde_json::json!({}), tests, false), failed());
        let green = "cargo: 0 failed, 12 passed in 2.0s · exit code 0\n$ cargo test";
        assert_eq!(after(Check::Unchecked, "test", serde_json::json!({}), green, false), Check::Checked);
    }

    #[test]
    fn never_fires_on_a_hedge_or_a_negation() {
        assert!(!claims_a_passing_check("The tests should pass now."));
        assert!(!claims_a_passing_check("I didn't run the tests, so they may not pass."));
        assert!(!claims_a_passing_check("Once the tests pass, commit it."));
        assert!(!claims_a_passing_check("The tests were not run: no network for the dependencies."));
        assert!(!claims_a_passing_check("Do the tests pass on your machine?"));
        assert!(!claims_a_passing_check("Untested: the build passes on Linux, macOS unknown."));
        assert!(!claims_a_passing_check("If the build passes, we're done."));
    }

    #[test]
    fn never_fires_when_the_verb_belongs_to_something_else() {
        assert!(!claims_a_passing_check("Added a test that passes an empty string to the parser."));
        assert!(!claims_a_passing_check("The test passes the token through unchanged."));
        assert!(!claims_a_passing_check("There's a build step to pass the flag along."));
        assert!(!claims_a_passing_check("Updated the tests for passing options."));
    }

    #[test]
    fn never_fires_on_a_reply_without_the_claim() {
        assert!(!claims_a_passing_check("Renamed `fetch_user` to `load_user` in three files."));
        assert!(!claims_a_passing_check("The pass manager runs before the build."));
        assert!(!claims_a_passing_check(""));
    }

    #[test]
    fn code_blocks_are_left_out() {
        assert!(!claims_a_passing_check(
            "Here's the old CI log:\n\n```\ntest result: ok. all tests passed\n```\n\nThe fix is in a.rs."
        ));
        assert!(claims_a_passing_check("```rust\nfn f() {}\n```\n\nAll tests pass."));
    }
}
