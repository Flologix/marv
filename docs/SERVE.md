# `marv serve`: the session server

`marv serve` keeps Marv sessions running in one process and lets clients drive them over HTTP: a web chat, a mobile
app, Marv OS, or a script. Several clients can watch and answer the same session.

```sh
marv serve                    # http://127.0.0.1:4096
marv serve --port 0           # any free port; the first stdout line says which
```

The first line on stdout is JSON: `{"type":"listening","url":"http://127.0.0.1:4096","port":4096,"token_file":"…"}`.

## Flags

| Flag | Meaning |
|---|---|
| `--port <n>` | Port to listen on (default 4096; 0 picks a free one). |
| `--host <ip>` | Address to listen on (default `127.0.0.1`). Anything but loopback needs `--allow-remote`. |
| `--allow-remote` | Allow `--host` to be an address other machines can reach. Anyone who reaches it with the token runs commands as you: put it behind TLS (a tunnel or reverse proxy). |
| `--allow-origin <origin>` | A web page allowed to call the server from a browser, e.g. `http://localhost:5173`. Repeatable. Without it, every request that carries an `Origin` header is refused. |
| `--approval-timeout <s>` | Refuse an approval or question nobody answered within this many seconds; the model is told nobody could answer and works around it. `0`: wait until someone answers or the turn is interrupted. Default: the clock runs only while no client is there (no open event stream and no call to the session), and gives up after 10 minutes, so a client that disappeared doesn't block the session for the others. |

## Authentication

Every request needs `Authorization: Bearer <token>`. The token is in `serve-token` in Marv's config folder
(`~/.marv/serve-token`, or `$MARV_CONFIG_DIR/serve-token`), readable only by you. It's kept across restarts; delete
the file to get a new one.

Other checks on every request:
- On loopback, the `Host` header must be `127.0.0.1`, `localhost` or `[::1]` (with this port, if it names one).
- A request with an `Origin` header (a browser) is refused unless `--allow-origin` lists that origin. Listed
  origins get CORS headers, and their preflight (`OPTIONS`) is answered without the token.

Errors are JSON: `{"error": "…"}`, with 401 (no or wrong token), 403 (Host or Origin), 404, 409 (busy or already
live), 400 (bad request).

## Endpoints

| Method and path | Body | What it does |
|---|---|---|
| `GET /version` | | `{"marv": "0.17.0"}` |
| `GET /sessions` | | The live sessions: `{"sessions": [{id, cwd, busy, provider, model, mode, thinking, subagents}]}` |
| `POST /sessions` | `{"cwd"?: "/abs/path", "resume"?: "latest" \| "<id>", "mode"?: "default" \| "plan"}` | Starts a session (201, its info). `cwd` defaults to the folder `marv serve` started in; `resume` continues a saved one. 409 if that session is live already, or still closing (try again in a moment). |
| `GET /sessions/saved?cwd=/abs/path` | | Saved sessions for a project, newest first: `{id, title, updated_at, messages, model}` |
| `GET /sessions/{id}` | | One live session's info |
| `DELETE /sessions/{id}` | | Stops its turn, saves and closes it; its event streams end with `closed` |
| `POST /sessions/{id}/messages` | `{"text": "…", "images"?: [{"data": "<base64>"}], "when_busy"?: "reject" \| "now"}` | Starts a turn (202). `text`: 1 MiB at most (413), and not empty unless images go with it. `images`: up to 8 PNG, JPEG, WebP or GIF, the whole request at most 32 MiB; they're checked and re-encoded, and taint the session, as a paste in the TUI does. While a turn runs: 409, or with `"now"` the running turn reads the text at its next step (202 with `"now": true`; no images). |
| `POST /sessions/{id}/settings` | `{"mode"?: "default" \| "plan", "model"?: "<id>", "thinking"?: true}` | Changes what's named, for this session from the next turn; nothing is saved. `model` is another model of your configured provider. Returns the session's info. |
| `POST /sessions/{id}/compact` | `{"focus"?: "…"}` | Summarizes the conversation and goes on from the summary (202); a `compaction` event says how it ended. 409 while a turn runs. |
| `GET /sessions/{id}/undo` | | What undoing the last turn's file changes would do: `{id, turn, label, files: [{path, action, changed_since, binary, diff}], not_restored}`. `action` is `restore`, `delete` or `recreate`; `changed_since` marks a file edited after the turn. `{"id": null, "reason"}` when there's nothing to undo. |
| `POST /sessions/{id}/undo` | `{"id": "<from GET>"}` | Applies the undo shown last, once: `{text, restored, recreated, deleted, refused}`. 409 when it isn't the last one shown, or things have changed since. |
| `GET /sessions/{id}/usage` | | `{last, totals, context_length, context}`: the last request's tokens, the session's totals with the cost, and what fills the context |
| `POST /sessions/{id}/interrupt` | | Stops the running turn; the approvals and questions it waits for are withdrawn. A background subagent's stay: it isn't part of the turn. |
| `GET /sessions/{id}/events` | | The event stream (SSE), see below |
| `GET /sessions/{id}/pending` | | `{"approvals": [...], "questions": [...]}`: the requests waiting for an answer, as their events |
| `POST /sessions/{id}/approvals/{aid}` | `{"decision": "yes" \| "always" \| "no", "reason"?: "…"}` | Answers an approval. `always` remembers the scope for the session (on a yes-or-no request it counts as one yes). `no` with a `reason` lets the turn go on with the reason as the call's result (when the request has `can_give_reason`); a plain `no` stops the turn. |
| `POST /sessions/{id}/questions/{qid}` | `{"answers": [["SQLite"], ...]}` or `{"dismiss": true}` | Answers the model's questions: one list per question, of option labels or your own words. Dismissing stops the turn. |
| `POST /sessions/{id}/subagents/{aid}/stop` | | Stops a running subagent. 404 when none with that id runs. |
| `GET /sessions/{id}/conversation` | | The conversation as the model sees it |

## Events

`GET /sessions/{id}/events` is a [Server-Sent Events](https://html.spec.whatwg.org/multipage/server-sent-events.html)
stream. Each event is one JSON object on a `data:` line, with an `id:`. The server keeps the last 2000 events of each
session: reconnect with `Last-Event-ID: <id>` (or `?after=<id>`) to get what you missed, or `?after=0` for all of it.
Ids only grow, also across a resume or a restart of the server, but don't start at 1: treat them as opaque.

When events you haven't seen are no longer kept (more than 2000 behind, or your last id is from before the session was
resumed), the stream starts with `{"type":"reset"}`, without an `id`. Read `GET /sessions/{id}/conversation` and
`/pending` again, then go on with the events that follow.

A `: ping` comment comes every 15 s when nothing else does.

SSE rather than WebSockets: the stream only goes one way (a client says things with plain POSTs), it's plain HTTP that
curl, `fetch()` and mobile HTTP clients read without a library, and reconnecting is part of the format. Browsers'
`EventSource` can't send an `Authorization` header, so read the stream with `fetch()` and a reader.

The events are the lines of `marv -p --output stream-json` (`text_delta`, `thinking_delta`, `assistant`, `tool_start`,
`tool_end`, `tool_skipped`, `status`, `note`, `notice`, `attached`, `compaction`, `error`, `done`, …), and each turn
ends with stream-json's `result` line (`reply`, `reason`, `steps`, `usage`, `refused`, `plan`). The server adds:

| `type` | Fields | When |
|---|---|---|
| `user` | `text`, `images`? (how many), `now`? | A message was sent (by any client); `now`: into the running turn |
| `sent_now` | `text` | The running turn has read a message sent with `"when_busy": "now"` |
| `not_sent` | `texts` | The turn ended before it read these: send them again if they still matter |
| `settings` | `mode`, `provider`, `model`, `thinking` | A client changed the session's settings |
| `approval_request` | `id`, `tool`, `label`, `title`, `scope {key, description}`, `once`, `must_ask`, `network`, `can_give_reason`, and when present `command`, `text`, `diff`, `files`, `note`, `warning`, `door`, `protected {pattern, why}`, `agent` | Something the TUI would ask about |
| `approval_resolved` | `id`, `decision` (`yes`, `always`, `no`, `interrupted`, `timed_out`) | It was answered (by any client) or withdrawn |
| `question` | `id`, `questions [{question, header, options [{label, description}], multi_select}]`, `plan`? | The model asks (`ask_user`) |
| `question_resolved` | `id`, `dismissed`, `timed_out`? | It was answered or withdrawn |
| `subagents` | `subagents [{id, label, running, background, line}]` | A subagent started, moved on (`line` is its progress) or ended: the whole list, also under the session's info. `label` and `line` hold the model's words. |
| `notice` | `text` | Also between turns: a background subagent finished, and its report goes with the next message |
| `warning` | `text` | A startup problem or an MCP notice |
| `reset` | | First on a stream that can't give you everything you missed (see above) |
| `closed` | | The session was closed; the stream ends |

## Safety

The safety model is the TUI's. A session is built from your config like `marv`'s (your config file, your and the
project's instructions, your plugins and MCP servers, your databases, `gh` if you're signed in, yolo and
`approveSandboxed` as you set them), and the session's own rules run first: what yolo runs, what
"always" already covers, what asks every time (tainted egress, protected paths, host commands). Commands on the host, outside the sandbox, are
asked every time (`"once": true`, `"door": "host"`). In a folder above your home folder yolo is off, so every change
asks. A server started with `MARV_TAINTED=1` starts its sessions tainted. Only what the TUI would ask a person reaches the clients. With no client connected it waits (10 minutes, unless `--approval-timeout` says otherwise), then
it's refused, never approved. Nothing over the API turns the
sandbox off, sets yolo or approves commands wholesale: those come from your config. (A finished plan's question has
the TUI's "Approve and run with yolo" answer, for that one turn.)

## Example

```sh
TOKEN=$(cat ~/.marv/serve-token)
H="Authorization: Bearer $TOKEN"
ID=$(curl -s -H "$H" -X POST localhost:4096/sessions -d '{"cwd":"'"$PWD"'"}' | jq -r .id)
curl -sN -H "$H" localhost:4096/sessions/$ID/events &
curl -s -H "$H" -X POST localhost:4096/sessions/$ID/messages -d '{"text":"what does this project do?"}'
```
