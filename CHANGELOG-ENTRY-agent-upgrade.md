### Added

- Tool calls that an open-weight model writes as text (Qwen, Qwen-Coder, GLM, DeepSeek, Kimi, gpt-oss and Hermes formats) now run as tool calls, with the usual approvals, on servers without a matching tool parser. Text that only shows a call, such as a fenced example or a file the model repeats, doesn't run.
- `contextLength` on a `providers` entry sets the model's context window when the server's list doesn't say it.
- Claude Opus 5.6, Sonnet 5.6 and Fable 5.2, with their prices. Opus 5.6 is the default with an Anthropic key.
- Reasoning that goes round in circles is stopped and asked again with less effort, instead of running to the output limit. Repeated blocks of several sentences in a reply are caught too.
- A long-running subagent compacts its own conversation, and goes on when the provider says a request is too long, instead of failing with its work unreported.
- `model: haiku`, `sonnet` or `opus` in an agent file is the newest model of that family when the session runs on Claude (an Anthropic key, or an `anthropic/` model on OpenRouter). It used to be ignored.
- If Marv is killed while a subagent works in a worktree, the next session in that project commits its changes to its branch and tells you which.
- `read_file` shows a PNG, JPEG, WebP or GIF in the project to a model that reads images, so it can check a screenshot, a mock-up or a chart itself. Like any image, it makes later network calls ask.
- A command that times out names the programs that were still running (Linux).
- Grep takes `context` (0-10) to show the lines around each match.
- `marv serve` and `marv acp` say when a background subagent finishes between turns; `marv serve` lists the running ones and can stop one.
- `marv serve`: images with a message, and `"when_busy": "now"` to send a message into the running turn.
- `marv serve`: switch mode, model and thinking on a live session, compact it, see and undo the last turn's file changes, and read its usage.

### Changed

- With OpenRouter, a model you've used before starts at once instead of waiting up to 3 s for the model list. The list is still read and corrects what was kept.
- Marv reuses its connection to the provider between steps instead of opening a new one for each request.
- A reply that announces its next step but does nothing is continued up to three times a turn when real work happened in between, not just once.
- The snapshot for `/undo` and the check before an edit start while the model is still writing the call, so the first change of a turn waits less.
- A busy turn on a slow disk writes only the newest state of the conversation, and copies it less.
- No undo snapshots of your home folder itself (unless it's a git repository), or of a folder too big to list. They could cost up to two minutes a turn.
- `sessionEnd` hooks run after Marv has stopped and saved everything, so a slow hook can't keep it from saving.
- Field names other coding agents use (`file_path`, `old_str`, `cmd`, `include`, `start_line`…) are read as Marv's own, with a note, instead of being dropped.
- Bash output and process logs leave out colour codes and progress-bar redraws, so a long download or training run no longer pushes the error out of what the model sees.
- When grep finds more matches than it shows, it names the files that hold the rest, with their counts.
- Grep is about twice as fast on a large project (30,000 files: 0.6 s to 0.26 s), and Esc and other tool calls no longer wait while it checks the files.
- Marv has more of a voice. He works out what you're after and takes the obvious reading, explains things in everyday words if you don't write like a programmer, says what he checked and what he only inferred, and mentions a problem he notices without fixing it unasked.
- Marv replies in the language you write in; code, comments and commit messages keep the project's.
- Asked which model he runs on, Marv points you to `/model` instead of guessing.
- Marv is told to use the `test`, `code` and `codemod` tools for the jobs they were made for, rather than bash and grep.
- Subagents are told to send independent reads together, and to say in their report how they checked a change or that they didn't.
- `marv acp` and `marv serve` build their sessions as the terminal does: the github tool, commands on the host (asked each time), `approveSandboxed`, `MARV_TAINTED`, and folders above your home folder (yolo off)
- Marv no longer waits for GitHub at every start: a `gh` login seen within the last day is used at once and checked again in the background.

### Fixed

- A `<think>` block at the start of a reply is shown as reasoning instead of the answer, and is no longer sent back with every request.
- `reasoning_content` is sent back to the server it came from. DeepSeek and Kimi document refusing the next step of a tool-using turn without it.
- After a /model switch, another provider's reasoning blocks are no longer sent as OpenRouter's `reasoning_details`.
- Servers that send `null` for unused stream fields, or tool arguments as an object, no longer end every reply with "the stream ended early".
- Parallel tool calls that a server sends under one index are no longer merged into one broken call.
- `/think` works with Ollama. Marv sent `think: false` to every local model; one that lists the `thinking` capability now reasons when `/think` is on (the default), with room for a longer reply.
- With a custom provider (vLLM, llama.cpp, LM Studio, LiteLLM), Marv reads the context window from the server's model list, so the usage bar works and long sessions are compacted before the server refuses them.
- On a small vLLM server, Marv remembers the window a refusal names instead of having every step refused once.
- A newer Claude model is no longer priced as an older one with a similar name, and Sonnet 5.5's cache reads are estimated at $0.10 per million tokens, not $0.20.
- A rate limit or a provider outage is said as such ("rate limited (429)", "the provider is unavailable (503)") instead of "connection lost".
- A model that keeps sending the same failing edit, or the same read-only command such as `cat`, is now told so and stopped if it carries on. Before, it could repeat forever.
- Read loops over three or more calls, or with a different number of calls per step, are now noticed, and Marv's note gives the real number of repeats.
- Waiting on a slow build or CI run no longer counts as a loop. Repeated `wait` calls and looks at a process's logs always run, and Marv only steps in after 20 identical results.
- After you say "try again now", a background agent reports, or the conversation is compacted, Marv no longer refuses a call because it failed or repeated earlier.
- "all tests pass" is now questioned when the only command after the edit was something like `git diff`, or when the last run failed.
- Leaving the TUI left a running subagent's changes uncommitted in its worktree, and didn't run `sessionEnd` hooks.
- `marv acp` closes its sessions when it gets a SIGTERM.
- A subagent on another Claude model showed no cost with an Anthropic key.
- A conversation that couldn't be saved as Marv exits is now said.
- `edit_file` with `replace_all` gave every match the first match's indentation; each now keeps its own.
- `edit_file` put added lines at the wrong indentation when `old_string` was one line copied with too little of it. It now re-indents them, or refuses when it can't tell.
- A commit whose message or path contains a word like "config", "remote" or "init" no longer asks for approval in yolo, and `marv -p` no longer refuses it.
- A `preToolUse` hook now sees the arguments of a call whose JSON Marv had to repair; before, it saw none.
- Grep and glob on a folder git ignores (`node_modules/react`, `target`) said there was nothing there without looking. Named by path, such a folder is now searched, with secret files left out.
- A grep pattern ending in `$` never matched in files with Windows line endings.
- Grep said "No matches." when its glob matched no file, or when the pattern contained a `\n` and could never match. It now says which.
- An output style (`/style explain` or your own) now has the last word on tone and length; Marv's general reply rules used to follow it and could overrule it.
- In a session started in your home folder, Marv was told both that he could read your files and that the home folder was empty. He now hears only what the sandbox really does.
- Marv's instructions no longer forbid the merge they ask for when a worktree agent finishes; he still asks before committing your own uncommitted changes.
- `marv serve`: a question or approval nobody is there to answer no longer blocks its session for ever, and one whose turn was stopped leaves the pending list (#362)
- `marv serve`: interrupting a turn no longer refuses a background subagent's question.
- A long, healthy turn is no longer stopped as a loop when the model checks `git status` between files, sleeps before each look at a log, or polls a CI check that is still pending.
- A `preToolUse` hook that denies a call can't be walked past by a call with a garbled tool name or its arguments sent as a string.
- A subagent's change of the same length as the text it replaced, made in the second its worktree was created, could be left out of its commit.
- `marv serve` refuses to resume a conversation whose session is still closing, instead of opening it twice.
- A conversation resumed right after closing the Marv it was open in could be missing its last messages, and the next save then dropped them from disk.
- A message to a running subagent now brings the main agent's taint with it: after the main agent read a web page and passed its words on, the subagent still counted as clean.
- A tool call shown on a page with characters that don't show in it, quoted by the model without them, stays text.
- An image description the provider threw away and wrote again no longer keeps the thrown-away text.
