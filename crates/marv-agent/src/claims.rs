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
//! The loop side (`LoopState::unchecked_change`) is what makes it safe to fire: a call in this turn changed a file
//! and no command (`ToolKind::Execute`: bash, a subagent, an MCP tool) ran after it. A reply that recalls an earlier
//! turn's run with no change since never fires.

/// What the model is told after a reply that said the tests or the build pass with nothing run since its last change.
pub const UNCHECKED_CLAIM_NOTE: &str = "(Automatic note from Marv, the program running you) Your last reply says the tests or the build pass, but nothing has run since your last file change in this turn. Run them now and report what they show, or, if you can't, say plainly that they weren't run.";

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
