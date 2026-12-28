//! The oracle maps marv-rs's deliberate rewordings back to Marv's text (`marv_oracle::runner::MARV_RS_TEXT`, #85)
//! from copies of the sources' strings. CI doesn't run the oracle, so a copy that drifts would only show up there:
//! this checks the copies against what marv-rs really sends.

use marv_oracle::runner::MARV_RS_TEXT;
use marv_session::prompt::{PromptInput, system_prompt};

#[test]
fn the_oracles_reworded_text_matches_what_marv_rs_sends() {
    let prompt = system_prompt(&PromptInput { tools: vec!["read_file".into(), "plan".into()], ..Default::default() });
    let (plan_sentence, _) = MARV_RS_TEXT[0];
    assert!(prompt.contains(plan_sentence), "MARV_RS_TEXT[0] isn't the prompt's plan sentence:\n{prompt}");
    let (plan_description, _) = MARV_RS_TEXT[1];
    assert_eq!(plan_description, marv_tools::plan::PLAN_DESCRIPTION);
    // #81: Marv's process description is marv-rs's without its last sentence.
    let (process_sentence, nothing) = MARV_RS_TEXT[2];
    assert!(marv_tools::process::PROCESS_DESCRIPTION.ends_with(process_sentence) && nothing.is_empty());
    // `recall` (after Marv #63), last in the tool list the prompt names.
    let recall = system_prompt(&PromptInput { tools: vec!["read_file".into(), "recall".into()], ..Default::default() });
    let (recall_listed, _) = MARV_RS_TEXT[3];
    assert!(recall.contains(recall_listed), "MARV_RS_TEXT[3] isn't how the prompt names recall last:\n{recall}");
    // The `.git` placeholder sentence, which Marv doesn't have.
    let (placeholder, nothing) = MARV_RS_TEXT[4];
    assert!(placeholder == marv_session::prompt::GIT_PLACEHOLDER && nothing.is_empty());
    // #186: the built-in explore type's line in the agent list, and the agent tool's sentence about it.
    let agents = system_prompt(&PromptInput {
        tools: vec!["read_file".into(), "agent".into()],
        agents: marv_session::agents::builtin_agents()
            .iter()
            .map(|a| marv_session::prompt::Listed { name: a.name.clone(), description: a.description.clone() })
            .collect(),
        ..Default::default()
    });
    let (explore_listed, nothing) = MARV_RS_TEXT[5];
    assert!(agents.contains(explore_listed) && nothing.is_empty(), "MARV_RS_TEXT[5] isn't explore's line:\n{agents}");
    let (explore_sentence, nothing) = MARV_RS_TEXT[6];
    assert!(explore_sentence == marv_tools::agent::EXPLORE_SENTENCE && nothing.is_empty());
    assert!(marv_tools::agent::AGENT_DESCRIPTION.ends_with(explore_sentence));
    // A chat's /tmp, in the sandbox text of the system prompt; and the process tool's serve sentence.
    let (tmp_clause, nothing) = MARV_RS_TEXT[7];
    assert!(nothing.is_empty());
    if cfg!(target_os = "linux") {
        assert!(prompt.contains(tmp_clause), "MARV_RS_TEXT[7] isn't the prompt's /tmp clause:\n{prompt}");
    }
    let (serve_sentence, nothing) = MARV_RS_TEXT[8];
    assert!(marv_tools::process::PROCESS_DESCRIPTION.contains(serve_sentence) && nothing.is_empty());
    // #268: the access facts' first line, by which the oracle drops the block.
    assert_eq!(marv_oracle::runner::MARV_RS_BLOCKS, [marv_session::prompt::ACCESS_HEADING]);
    let bash = system_prompt(&PromptInput { tools: vec!["read_file".into(), "bash".into()], ..Default::default() });
    assert!(bash.contains(&format!("\n\n{}\n", marv_session::prompt::ACCESS_HEADING)), "{bash}");
    // The sections it drops whole, each under the heading marv-rs sends.
    let edits = system_prompt(&PromptInput { tools: vec!["edit_file".into(), "bash".into()], ..Default::default() });
    for heading in marv_oracle::runner::MARV_RS_SECTIONS {
        assert_eq!(edits.matches(&format!("\n\n{heading}\n\n")).count(), 1, "{heading}");
    }
    assert!(marv_oracle::runner::MARV_RS_SECTIONS.contains(&"# Working with the user"));
    // #305: `ask_user`, named between plan and agent (the built-in order); #323/#324: `wait` and `notify` taken out
    // before it (the pairs just before the last).
    // #329: `db` is offered only where a connection is configured (none in the oracle's scenarios).
    let names: Vec<String> =
        marv_tools::tool_specs_for(true, true, true).into_iter().map(|s| s.name).filter(|n| n != "db").collect();
    let asks = system_prompt(&PromptInput { tools: names, ..Default::default() });
    // #325: `test`, named just before bash (the built-in order), before #319's pairs.
    let (test_listed, _) = MARV_RS_TEXT[9];
    assert!(test_listed == ", test, bash," && asks.contains(test_listed), "{asks}");
    // #321: `python`, named after bash.
    let (python_listed, _) = MARV_RS_TEXT[10];
    assert!(python_listed == ", bash, python," && asks.contains(python_listed), "{asks}");
    // read_file's sentence about images, at the end of its description.
    let images = MARV_RS_TEXT.iter().find(|(ours, _)| ours.starts_with(" If you can read images")).expect("read_file's pair");
    let read_file = marv_tools::tool_specs().iter().find(|s| s.name == "read_file").unwrap();
    assert!(read_file.description.ends_with(images.0) && images.1.is_empty(), "{}", read_file.description);
    // The sandbox once, the tests by the test tool, and no "commit first": Marv's sentences are back, as recorded.
    let recorded = include_str!("../../../tests/oracle/scenarios/text-loop/expect/requests.jsonl");
    for (start, prompt) in [
        ("Commands run in a sandbox (", &asks),
        ("run shell commands with bash.", &asks),
        ("rendered as Markdown", &asks),
        (" A worktree starts", &agents),
    ] {
        let (ours, marvs) = MARV_RS_TEXT.iter().find(|(ours, _)| ours.starts_with(start)).expect(start);
        assert!(prompt.contains(ours) || cfg!(target_os = "macos"), "MARV_RS_TEXT's \"{start}\" isn't the prompt's:\n{prompt}");
        assert!(recorded.contains(marvs), "{start}: not Marv's text");
    }
    // #314: notebook_edit, named after write_file.
    let notebook = MARV_RS_TEXT.iter().find(|(ours, _)| *ours == ", notebook_edit,").expect("notebook_edit's pair");
    assert!(asks.contains(", write_file, notebook_edit, test, bash,") && asks.contains(notebook.0), "{asks}");
    let (wait_listed, _) = MARV_RS_TEXT[MARV_RS_TEXT.len() - 3];
    let (notify_listed, _) = MARV_RS_TEXT[MARV_RS_TEXT.len() - 2];
    assert!(asks.contains(", process, browser, wait, wake_me, memory,") && asks.contains(wait_listed), "{asks}");
    // #327: wake_me after wait, taken out by its own pair (before send_to_agent's).
    let (wake_listed, _) = MARV_RS_TEXT[MARV_RS_TEXT.len() - 7];
    assert!(asks.contains(wake_listed), "{asks}");
    // #320: `browser`, named after process.
    let (browser_listed, _) = MARV_RS_TEXT[11];
    assert_eq!(browser_listed, ", browser,");
    assert!(asks.contains(browser_listed), "{asks}");
    assert!(asks.contains(", secret_request, notify, agent,") && asks.contains(notify_listed), "{asks}");
    let mut unworded = asks.clone();
    for (ours, marvs) in &MARV_RS_TEXT[MARV_RS_TEXT.len() - 3..MARV_RS_TEXT.len() - 1] {
        unworded = unworded.replace(ours, marvs);
    }
    let asks = unworded;
    let (ask_listed, _) = MARV_RS_TEXT[MARV_RS_TEXT.len() - 1];
    assert!(asks.contains(ask_listed), "the last MARV_RS_TEXT isn't how the prompt names ask_user:\n{asks}");
    // #319: send_to_agent named last, and the delegation cues in the Agents section and the agent tool's description.
    let n = MARV_RS_TEXT.len();
    // Before #323/#324's and #305's pairs at the end.
    let (send_listed, _) = MARV_RS_TEXT[n - 6];
    assert!(asks.contains(send_listed), "MARV_RS_TEXT[n - 6] isn't how the prompt names send_to_agent last:\n{asks}");
    let (cues, nothing) = MARV_RS_TEXT[n - 5];
    assert!(cues == marv_session::prompt::AGENTS_DIVERGENCE && nothing.is_empty() && agents.contains(cues));
    // A subagent's two sentences.
    for ours in [marv_session::prompt::SUBAGENT_BATCHING, marv_session::prompt::SUBAGENT_CHECKED] {
        assert!(MARV_RS_TEXT.contains(&(ours, "")), "MARV_RS_TEXT lacks the subagent's sentence:{ours}");
    }
    let (sentence, nothing) = MARV_RS_TEXT[n - 4];
    assert!(sentence == marv_tools::agent::DIVERGENCE_SENTENCE && nothing.is_empty());
    assert!(marv_tools::agent::AGENT_DESCRIPTION.contains(sentence));
}
