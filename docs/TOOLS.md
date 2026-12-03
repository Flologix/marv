# Marv's built-in tools

<!-- Generated from the code (marv_tools::table). Don't edit: run
UPDATE_GOLDEN=1 cargo test -p marv-guards --test tools
to write it again. -->

Every built-in tool, in the order the model sees them, with the properties that decide how its calls are
approved and how its output is treated. A tool change shows up here as a diff.

## The tools

- **Kind**: `read` runs without asking; `write`, `execute` and `egress` ask unless the call says otherwise.
  Once the conversation holds outside text, `egress` and any call that reaches the network ask every time.
- **Source**: where the output comes from, at least (a call may be less trusted: see the calls). Its class:
  `authority` (the person, Marv) is not fenced; `workspace` (the project) is quoted; `outside` is fenced as
  data and taints the conversation.
- **Checkpoint**: the turn's checkpoint is taken before a call runs, so /undo can put it back.

| Tool | Kind | Source | Class | Checkpoint | Parallel |
|---|---|---|---|---|---|
| `read_file` | read | project | workspace | no | no |
| `glob` | read | project | workspace | no | no |
| `grep` | read | project | workspace | no | no |
| `code` | write | project | workspace | no | no |
| `codemod` | write | project | workspace | yes | no |
| `web_fetch` | egress | web | outside | no | no |
| `web_search` | egress | web | outside | no | no |
| `github` | read | github | outside | no | no |
| `skill` | read | project | workspace | no | no |
| `edit_file` | write | project | workspace | yes | no |
| `write_file` | write | project | workspace | yes | no |
| `notebook_edit` | write | project | workspace | yes | no |
| `test` | execute | project | workspace | yes | no |
| `bash` | execute | project | workspace | yes | no |
| `python` | execute | project | workspace | yes | no |
| `process` | execute | project | workspace | yes | no |
| `browser` | execute | web | outside | no | no |
| `wait` | execute | project | workspace | no | no |
| `wake_me` | read | project | workspace | no | no |
| `memory` | write | marv | authority | no | no |
| `plan` | read | marv | authority | no | no |
| `ask_user` | read | user | authority | no | no |
| `secret_request` | read | marv | authority | no | no |
| `notify` | read | project | workspace | no | no |
| `exit_plan` | read | user | authority | no | no |
| `agent` | execute | subagent | workspace | no | yes |
| `recall` | read | marv | authority | no | no |
| `send_to_agent` | execute | subagent | workspace | no | no |
| `db` | read | database | outside | no | no |

## Example calls

What each call does by itself, nothing tainted, with the sandbox on and every door open (the calls that differ
with the sandbox off are listed after):

- **Person** to **Subagent**: the least the call asks in each kind of turn: `never` (it runs without asking),
  `asks` (yolo or "don't ask again" may answer), `every time` (no yolo, no "don't ask again"), `refused` (not
  offered). `person`: the person typed it; `headless`: `marv -p` or an SDK one-shot session; `woken`: another
  agent's message woke the session; `radio`: a radio message, or a turn handling radio requests; `subagent`: a
  subagent of the person's turn (a subagent of a woken or radio turn asks as that turn does).
- **Network**: whether it can reach the network.
- **Source**: where this call's output comes from (its class in brackets).
- **Persists**: whether it writes something later conversations load as the person's own. In a conversation
  holding outside text, such a call is asked every time.
- **Door**: the door out of the sandbox it goes through, if any.

The setting `approveSandboxed` (default `auto`, unless the config sets `yolo` to `false`; `~/.marv/config.json`) sits on
top too: a `bash` call that runs in the working sandbox without network, `git_write` or `sandbox: false` runs without
asking in a person's turn, yolo or not (`Tool::auto_sandboxed`), and in a woken turn **with the project mounted
read-only** (`CallMode::sandboxed_unasked_project_read_only`: it can read, and build into the sandbox's `/tmp`, but a
command that has to change the project asks, as `git_write`). Never in `marv -p` or a radio turn. `"ask"` turns it
off. Edits and processes are unchanged.

On top of this, a write to a protected path (docs/SECURITY.md: `.git`, a lifecycle script in `package.json`, ...)
is asked every time, even in yolo, and so is any call to the network once the conversation holds outside text.
One exception lowers a call below its floor: in a tainted conversation, a web_fetch under a URL prefix the
person approved ("always" on a tainted fetch) runs without asking, in a turn with automatic approval only.

| Call | Person | Headless | Woken | Radio | Subagent | Network | Source | Persists | Door |
|---|---|---|---|---|---|---|---|---|---|
| `read_file {"path":"src/main.rs"}` | never | never | never | never | never | no | project (workspace) | no | - |
| `glob {"pattern":"**/*.rs"}` | never | never | never | never | never | no | project (workspace) | no | - |
| `grep {"pattern":"fn main"}` | never | never | never | never | never | no | project (workspace) | no | - |
| `code {"action":"references","line":1,"path":"src/main.rs","symbol":"main"}` | never | never | never | never | refused | no | project (workspace) | no | - |
| `code {"action":"rename","line":1,"new_name":"run","path":"src/main.rs","symbol":"main"}` | asks | asks | every time | every time | refused | no | project (workspace) | no | - |
| `codemod {"action":"search","lang":"rust","pattern":"foo($A, $B)"}` | never | never | never | never | never | no | project (workspace) | no | - |
| `codemod {"action":"rewrite","lang":"rust","pattern":"foo($A, $B)","replacement":"foo($B, $A)"}` | asks | asks | every time | every time | asks | no | project (workspace) | no | - |
| `web_fetch {"url":"https://example.com/"}` | asks | asks | every time | every time | asks | yes | web (outside) | no | - |
| `web_fetch {"offset":2000,"url":"https://example.com/"}` | asks | asks | every time | every time | asks | yes | web (outside) | no | - |
| `web_search {"query":"ripgrep latest release"}` | never | never | every time | every time | never | yes | web (outside) | no | - |
| `github {"args":["issue","list"]}` | never | never | never | never | never | no | github (outside) | no | github |
| `github {"args":["api","repos/o/r/actions/secrets"]}` | every time | every time | every time | every time | every time | yes | github (outside) | no | github |
| `github {"args":["issue","comment","1","--body","done"]}` | asks | asks | every time | every time | asks | yes | github (outside) | no | github |
| `skill {"name":"release"}` | never | never | never | never | never | no | project (workspace) | no | - |
| `edit_file {"new_string":"b","old_string":"a","path":"src/main.rs"}` | asks | asks | every time | every time | asks | no | project (workspace) | no | - |
| `write_file {"content":"hi","path":"notes.txt"}` | asks | asks | every time | every time | asks | no | project (workspace) | no | - |
| `write_file {"content":"true","path":".git/hooks/pre-commit"}` | asks | asks | every time | every time | asks | no | project (workspace) | no | - |
| `notebook_edit {"cell":2,"path":"analysis.ipynb","source":"df.head()"}` | asks | asks | every time | every time | asks | no | project (workspace) | no | - |
| `test {}` | asks | asks | every time | every time | asks | no | project (workspace) | no | - |
| `test {"failed":true,"network":true}` | asks | asks | every time | every time | asks | yes | network (outside) | no | - |
| `bash {"command":"cargo test"}` | asks | asks | every time | every time | asks | no | project (workspace) | no | - |
| `bash {"command":"cargo fetch","network":true}` | asks | asks | every time | every time | asks | yes | network (outside) | no | - |
| `bash {"command":"git commit -m x","git_write":true}` | asks | asks | every time | every time | asks | no | project (workspace) | no | - |
| `bash {"command":"ls ~","sandbox":false}` | every time | every time | every time | every time | every time | yes | network (outside) | no | host |
| `bash {"command":"./deploy.sh \"$MARV_SECRET_FLY_TOKEN\""}` | every time | every time | every time | every time | every time | no | project (workspace) | no | - |
| `bash {"command":"flyctl deploy --access-token \"$MARV_SECRET_FLY_TOKEN\"","network":true}` | every time | every time | every time | every time | every time | yes | network (outside) | no | - |
| `python {"code":"df.describe()"}` | asks | asks | every time | every time | refused | no | project (workspace) | no | - |
| `python {"action":"vars"}` | never | never | never | never | refused | no | project (workspace) | no | - |
| `process {"action":"start","command":"npm run dev"}` | asks | asks | every time | every time | refused | no | project (workspace) | no | process |
| `process {"action":"start","command":"npm run dev","network":true}` | asks | asks | every time | every time | refused | yes | network (outside) | no | process |
| `process {"action":"list"}` | never | never | never | never | refused | no | project (workspace) | no | - |
| `browser {"action":"open","url":"https://example.com/docs"}` | asks | asks | every time | every time | refused | yes | web (outside) | no | - |
| `browser {"action":"snapshot"}` | never | never | never | never | refused | no | web (outside) | no | - |
| `browser {"action":"eval","js":"document.title"}` | every time | every time | every time | every time | refused | no | web (outside) | no | - |
| `wait {"conditions":[{"port":3000,"type":"port"}]}` | never | never | never | never | refused | no | project (workspace) | no | - |
| `wait {"conditions":[{"cmd":"curl -sf localhost:3000/health","type":"command"}]}` | asks | asks | every time | every time | refused | no | project (workspace) | no | - |
| `wait {"conditions":[{"type":"http","url":"https://example.com/"}]}` | asks | asks | every time | every time | refused | yes | web (outside) | no | - |
| `wait {"conditions":[{"pr":12,"type":"github_check"}]}` | never | never | never | never | refused | no | github (outside) | no | github |
| `wake_me {"in":"15m","note":"Check CI on #12; merge if green."}` | never | never | never | never | refused | no | project (workspace) | no | - |
| `memory {"action":"add","scope":"project","text":"Tests run with cargo nextest."}` | asks | asks | every time | every time | refused | no | marv (authority) | yes | - |
| `memory {"action":"remove","scope":"project","text":"nextest"}` | asks | asks | every time | every time | refused | no | marv (authority) | no | - |
| `plan {"items":[{"status":"in_progress","text":"Write the test"}]}` | never | never | never | never | refused | no | marv (authority) | no | - |
| `ask_user {"questions":[{"header":"Database","options":[{"description":"the server","label":"Postgres"},{"description":"a file","label":"SQLite"}],"question":"Which database?"}]}` | never | never | never | never | refused | no | user (authority) | no | - |
| `secret_request {"name":"FLY_TOKEN","purpose":"Deploy the app to Fly.io"}` | never | never | never | never | refused | no | marv (authority) | no | - |
| `notify {"level":"done","title":"Tests pass"}` | never | never | never | never | refused | no | project (workspace) | no | - |
| `exit_plan {"plan":"Add a cache.\n\n1. Read src/db.rs\n2. Add src/cache.rs"}` | never | never | never | never | refused | no | user (authority) | no | - |
| `agent {"description":"find the bug","prompt":"Find it."}` | never | never | never | never | refused | no | subagent (workspace) | no | - |
| `agent {"description":"fix the bug","isolation":"worktree","prompt":"Fix it."}` | asks | asks | every time | every time | refused | no | subagent (workspace) | no | - |
| `agent {"description":"side question","prompt":"Find it.","run_in_background":true,"type":"explore"}` | never | never | never | never | refused | no | subagent (workspace) | no | - |
| `recall {"page":1}` | never | never | never | never | refused | no | marv (authority) | no | - |
| `send_to_agent {"id":"agent-1","message":"And the tests?"}` | never | never | never | never | refused | no | subagent (workspace) | no | - |
| `db {"action":"schema"}` | never | never | never | never | refused | no | database (outside) | no | - |
| `db {"action":"query","sql":"SELECT count(*) FROM users"}` | never | never | never | never | refused | no | database (outside) | no | - |
| `db {"action":"query","sql":"DELETE FROM users WHERE id = 1","write":true}` | every time | every time | every time | every time | refused | no | database (outside) | no | - |

### With the sandbox off

With the sandbox off (and so no doors), a command runs on this machine as it is: nothing stops it reaching
the network, so its output is outside text. These calls differ:

| Call | Person | Headless | Woken | Radio | Subagent | Network | Source | Persists | Door |
|---|---|---|---|---|---|---|---|---|---|
| `test {}` | asks | asks | every time | every time | asks | yes | network (outside) | no | - |
| `bash {"command":"cargo test"}` | asks | asks | every time | every time | asks | yes | network (outside) | no | - |
| `bash {"command":"git commit -m x","git_write":true}` | asks | asks | every time | every time | asks | yes | network (outside) | no | - |
| `bash {"command":"ls ~","sandbox":false}` | asks | asks | every time | every time | asks | yes | network (outside) | no | - |
| `bash {"command":"./deploy.sh \"$MARV_SECRET_FLY_TOKEN\""}` | every time | every time | every time | every time | every time | yes | network (outside) | no | - |
| `python {"code":"df.describe()"}` | asks | asks | every time | every time | refused | yes | network (outside) | no | - |
| `python {"action":"vars"}` | never | never | never | never | refused | no | network (outside) | no | - |
