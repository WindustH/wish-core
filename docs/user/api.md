# HTTP API Reference

[Wish Web](https://github.com/WindustH/wish-web) uses versioned HTTP JSON and SSE operator routes under `/api/v1`. The authenticated discovery endpoint is `GET /api/version`; scoped shell routes keep their `/api` paths. `/health`, `/version`, and static web assets sit outside `/api`.

## Operator pairing (v1)

Send exactly one `X-Wish-Api-Contract: 1` header to `GET /api/version` and on every operator request. That endpoint must return the JSON integer `api_contract: 1`; the app version string, build ID, storage format, and optional capability flags are not substitutes. `session_custom_instructions: true` is a separate required capability for a v1 UI. Use `/api/v1/...` for all operator business calls, including streams, uploads and calls that mint a browser/WebSocket/download ticket. An authenticated old `/api/...` business request (even with the header), or a missing/incorrect header at a v1 operator endpoint, is refused with `409` / `client.api_contract_mismatch`. Never retry an operator write at an older path.

```sh
# Use your own trusted origin and configured operator token. Omit Authorization for tokenless loopback Core.
curl -H 'X-Wish-Api-Contract: 1' -H 'Authorization: Bearer <operator-token>' https://wish.example/api/version
curl -H 'X-Wish-Api-Contract: 1' -H 'Authorization: Bearer <operator-token>' https://wish.example/api/v1/status
```

`GET /health`, bare `GET /version`, and CORS preflights keep their existing probe behavior; they do not establish pairing. CLI calls using a verified **session** bearer continue to use `/api/sessions/{id}/commands/{name}`, `/task`, `/mcp/*`, `/skills*`, and `/peers*`. Session-scope authorization still applies; in particular `/parent` and `/archive` are exempt only when the caller is a verified bridge actor rather than an operator. A verified short-lived download grant can independently authorize exact `GET`/`HEAD` for its blob, archive download or export; unsigned reads require the operator path and header. Tokenless instances issue these grants too, and restart invalidates them. Browser/terminal WebSocket upgrades use their scoped single-use tickets instead of custom headers on the upgrade request. Preview origins retain their existing preview authorization. None of these exceptions grants operator access.


## Basics

- **Authentication**: When `bearer_token_env` is configured, `/api/v1/*` requires `Authorization: Bearer <token>` (`401` otherwise). Per-session shell bridge routes (`commands`, `task`, `mcp`, `skills`, `peers`) accept only the caller's ephemeral `$WISH_SESSION_TOKEN`. The two session mutations below, `POST .../parent` and `POST .../archive`, also accept a verified session bearer with narrower permissions. Because browser `EventSource` cannot send headers, read SSE using `fetch` (or inject the header in a proxy).
- **CORS & Host checks**: Token-protected servers send `Access-Control-Allow-Origin: *` for cross-origin clients. Servers without a token omit CORS, restrict `Host` to loopback / `listen` / `allowed_hosts` (`421`), and block cross-origin state mutations (`403`).
- **Payload limits**: JSON bodies reject unknown fields on validated payloads and cap at **32 MiB** (`413`). Raw blob uploads (`/api/v1/sessions/{id}/blobs` and `/api/v1/session-drafts/{id}/blobs`) stream to disk up to **1 GiB**.
- **Engine JSON & timestamps**: Messages use externally tagged enums (`{"User": {"content": [{"Text": {"text": "Hello"}}]}}`). Timestamps are Unix milliseconds; unreported token counts are `null`.
- **Pagination & concurrency**: Offset endpoints use `?start=0&limit=50` (`{"start", "items", "next"}`); history uses opaque cursors. Config saves check `revision`; `PATCH /api/v1/sessions/{id}` checks `If-Match: <revision>` (`409` on conflict).
- **Errors**: Wish application failures return `{"error":{"code":"request.conflict","message":"…","details":null}}`. Branch on the stable `code`, not on the diagnostic `message` or on a status alone. `details` may contain a structured object; upstream details do not include raw responses or transport diagnostics. HTTP status codes still apply. Framework or intermediary responses need not use this JSON envelope.

  Successful transport does not mean every operation succeeded. Login polls, pooled account readings and MCP catalog rows
  retain `error` and publish nullable `error_code` and `error_details`; search status uses
  `problem`, `problem_code` and `problem_details`. Media jobs keep their phase, also exposing
  `error_code`/`error_details`; `operation.outcome_unknown` is **not** permission to submit again.
  Terminal WebSocket failures keep `{type:"error",message,...}` and model-call SSE failures keep
  the `error` event with `{message,error_code,error_details}`; both still finish the stream after
  a failure. Terminal `terminal.input_writer_closed` and MCP `mcp.outcome_unknown` mean an
  operation may have taken effect; inspect state rather than automatically replaying input.
  Live and snapshot session operation failures carry codes alongside the diagnostic. Raw history
  responses are a separate audit surface and may contain upstream protocol reports.

  Config validation publishes `config.invalid_document`, `config.invalid_field` (`field`,
  `reason`), `config.secret_missing` (static schema path `field`), `config.restart_required`,
  and the `proxy.*` codes. It does not echo malformed secret values or redirect URLs. Browser
  login failures use `login.*`; duplicate redirect keys disclose only the parameter name
  (`state` or `code`). `login.token_exchange_failed` may include a numeric upstream `status`.
  MCP errors continue to provide `details.kind` to the CLI; a timeout during an external call
  remains exit 3 (unknown outcome), not a retryable refusal.


## Endpoint index

### Service & Storage
| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/health` | Public liveness check |
| `GET` | `/version`, `/api/version` | Build name, version and capability flags (`/api/version` requires auth when configured) |
| `GET` | `/api/v1/status` | Session count, active scheduler queue, uptime |
| `GET` | `/api/v1/events` | Global event stream (SSE) |
| `GET` | `/api/v1/storage`, `/api/v1/storage/detail`, `/api/v1/storage/sessions` | Total, per-category, and per-session disk usage |
| `POST` | `/api/v1/storage/prune`, `/api/v1/storage/prune-usage` | Prune out-of-context history or leftover deleted-session usage |

### Session packages

| Method | Path | Result |
| --- | --- | --- |
| `POST` | `/api/v1/sessions/{id}/export` | Copy an idle session into a temporary ZIP. Returns `export_id`, `filename`, `bytes`, `expires_at` and `download_url`. |
| `GET` | `/api/v1/exports/{id}` | Download via bearer authentication or the scoped URL returned by export. |
| `GET` | `/api/v1/storage/sessions/{id}/preview` | Read excerpts from the six latest user or assistant messages without opening the session. |
| `POST` | `/api/v1/sessions/{id}/archive` | Verify and retain the full ZIP, then remove the session (or its session subtree). `DELETE /api/v1/sessions/{id}?archive=true` is the operator-only shorthand. |
| `GET` | `/api/v1/archives` | Page through durable packages with `kind`, `session_id`, `batch_id`, `q`, `limit` `order=time` or `order=size` and the opaque `cursor` from `next`. |
| `GET` | `/api/v1/archives/{id}`, `/api/v1/archives/{id}/download` | Read the manifest metadata or download the ZIP. Downloads support byte ranges and ETags. |
| `POST` | `/api/v1/archives/{id}/download-grant` | Issue a download URL valid for this ZIP for 15 minutes. |
| `DELETE` | `/api/v1/archives/{id}` | Permanently remove this package. |

Exports accept an optional JSON object with `include_blobs`, `include_shell` and `include_transcript`. All three default to true. A temporary download expires after 30 minutes or a server restart. Temporary exports share a limit of 16 files and 4 GiB. Older downloads can expire earlier when that limit is reached. Keep the signed URL private. Up to two packages can be built concurrently. Exports leave the source session, terminal and browser open.

Set `archive: true` on `POST /api/v1/storage/prune`, `POST /api/v1/sessions/{id}/library/cleanup` or `POST /api/v1/storage/prune-usage` to retain the selected data before removal. History cleanup returns `batch_id` and `archives` with one package per affected session. Library and usage cleanup return `archive` when there is data to retain. Dry runs leave the archive list untouched. Plain history cleanup compacts the database before returning. With archival enabled, database page reclamation runs in the background and the reported sizes are snapshots at response time. Disk usage includes durable packages in `bytes.archives`.

ZIP format version 1 contains a manifest and the data selected for release. Full sessions include the management record, authoritative storage rows and their positions, owned files, and a Markdown transcript. Linked host files are represented by their descriptors. Scratch directories, derived search indexes and generated terminal login scripts are omitted. Configured shell environment values are redacted. Messages, attachments and command output retain their original contents.

A session subtree archive uses `kind: "session_group"` when it contains descendants.
`sessions.json` records its root and member relationships, and each `sessions/{id}/` contains an
individual full-session package layout. A solo archive retains `kind: "session"`. Export always
copies only the named session.

A folder archive uses `kind: "folder"`. Its `folders.json` contains the root ID, folder records with parent IDs and the session-to-folder mapping. Each `sessions/{id}/` directory uses the full-session layout. Folder names are stored as metadata, so duplicate names and names containing path separators are preserved.

### Configuration & Discovery
| Method | Path | Purpose |
| --- | --- | --- |
| `GET`, `PUT` | `/api/v1/config` | Read or atomically save `config.json` (secrets masked as `<redacted>`) |
| `GET` | `/api/v1/defaults` | Current `defaults` and initial `SessionConfig` |
| `GET` | `/api/v1/provider-presets`, `/api/v1/search-presets`, `/api/v1/fetch-presets`, `/api/v1/image-presets`, `/api/v1/media-presets` | Built-in presets |
| `GET` | `/api/v1/shells`, `/api/v1/proxy-environment`, `/api/v1/directories` | Host shells, redacted proxy env vars, directory browser (`path=~`, `include_files=true`) |
| `GET`, `POST` | `/api/v1/search/providers`, `/api/v1/search/providers/{id}/check` | Search readiness and live check |
| `GET`, `POST` | `/api/v1/fetch/providers`, `/api/v1/fetch/providers/{id}/check` | Fetch readiness and live check |
| `GET`, `POST` | `/api/v1/mcp/servers`, `/api/v1/mcp/servers/{id}/check` | MCP tool cache and live check |
| `GET` | `/api/v1/skills`, `/api/v1/skills/{name}` | Discovered skills and instructions |

### Providers & Logins
| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/api/v1/providers`, `/api/v1/providers/{id}` | Configured providers (secrets omitted) |
| `GET` | `/api/v1/providers/{id}/models` | Upstream model catalog page (5-min cache) |
| `POST` | `/api/v1/provider-draft/models` | Test and list models for unsaved provider/account drafts |
| `GET` | `/api/v1/providers/{id}/account` | Upstream balance, quota windows, or credit state |
| `POST`, `GET` | `/api/v1/providers/{id}/chatgpt-login`, `.../complete` | ChatGPT PKCE sign-in (`{id}` or `account:<id>`) |
| `POST`, `GET` | `/api/v1/providers/{id}/google-login`, `.../complete` | Google Antigravity PKCE sign-in (`{id}` or `account:<id>`) |
| `POST`, `GET` | `/api/v1/providers/{id}/copilot-login` | GitHub Copilot device-code flow |
| `POST` | `/api/v1/providers/{id}/call`, `/count-tokens`, `/compact` | Stateless model call, token count, and upstream compaction |

### Sessions, Folders & Execution
| Method | Path | Purpose |
| --- | --- | --- |
| `GET`, `POST` | `/api/v1/sessions` | List or create sessions (`first_input` supports atomic creation + run) |
| `GET`, `PATCH`, `DELETE` | `/api/v1/sessions/{id}` | Read, update (`If-Match`), or delete a session |
| `POST` | `/api/v1/sessions/{id}/parent` | Set a display parent (`{"parent":"<id>"}`) or make the session top-level (`{"parent":null}`) |
| `GET` | `/api/v1/conversations` | Folder-scoped session/folder listing (or flat search) |
| `POST` | `/api/v1/conversations/move`, `/api/v1/conversations/pin` | Move or pin sessions and folders |
| `GET`, `POST`, `PATCH`, `DELETE` | `/api/v1/folders`, `/api/v1/folders/{id}` | Manage session folders. Deleting a folder permanently removes all nested folders and sessions |
| `GET`, `POST` | `/api/v1/folders/{id}/preview`, `/api/v1/folders/{id}/archive` | Preview recursive counts or archive the whole tree in one ZIP. Pass the preview revision as `?revision=…` when archiving or deleting. A changed tree or busy member returns 409. Successful mutations return `subfolders`, `session_ids` and the optional `archive` record |
| `POST` | `/api/v1/sessions/{id}/fork`, `/generate-name` | Fork active context; suggest title (`first_message` or `context`) |
| `GET` | `/api/v1/sessions/{id}/environment` | Public `$WISH_*` aliases (`WISH_BLOB_ROOT`, `WISH_TMPDIR`, `WISH_BLOB_ID_*`, `WISH_SESSION_ID_*`) |
| `PUT` | `/api/v1/sessions/{id}/config`, `/metadata`, `/cwd`, `/shell`, `/tools` | Update session config, metadata, cwd, shell, or capability delivery |
| `POST` | `/api/v1/sessions/{id}/input`, `/messages`, `/run`, `/interrupt`, `/compact` | Enqueue input (`background_shell: true` supported), run, stop, or compact |
| `POST`, `GET` | `/api/v1/sessions/{id}/context/clear`, `/context/inspect` | Reset context keeping fixed instructions; inspect projected request |
| `PATCH`, `DELETE` | `/api/v1/sessions/{id}/queue/{entry}` | Reorder or cancel pending queue item |
| `POST` | `/api/v1/sessions/{id}/answer`, `/ask` | Reply/skip `ask_user` card; ask stateless BTW side question |
| `GET` | `/api/v1/sessions/{id}/events` | Session event stream (SSE) |
| `GET`, `POST` | `/api/v1/sessions/{id}/tasks`, `/tasks/background-shell` | List/control shell tasks or release foreground shell tasks |
| `POST` | `/api/v1/sessions/{id}/media/{kind}/{job}/status` | Poll or refresh a durable image/video/audio job |

### History, Blobs, Usage & Bridge
| Method | Path | Purpose |
| --- | --- | --- |
| `GET`, `POST` | `/api/v1/sessions/{id}/history`, `/history/query`, `/history/replies`, `/history/search`, `/history/{sequence}` | Timeline, filtered queries, reply backlinks, FTS5/substring search |
| `GET` | `/api/v1/sessions/{id}/entries`, `/queue`, `/generations`, `/generations/{g}/entries`, `/generations/{g}/structure`, `/calls` | Raw engine records and generation structure |
| `POST`, `GET`, `DELETE`, `PATCH` | `/api/v1/session-drafts/{id}/blobs`, `/api/v1/sessions/{id}/blobs{,/link,/{b},/{b}/meta,/{b}/library}` | Stream upload, link local paths, download (range-capable), pin/hide, delete |
| `GET`, `POST` | `/api/v1/sessions/{id}/blobs/{b}/image`, `/pdf`, `/pdf/page`, `/playback` | WebP previews (`width=384|768|1536`), PDF info/native page extraction, signed playback URL |
| `POST`, `PATCH`, `DELETE` | `/api/v1/sessions/{id}/library/{folders,folders/{f},move,cleanup}` | Library folders, atomic moves, and safe cleanup |
| `GET` | `/api/v1/usage`, `/usage/series`, `/usage/daily` (and `/sessions/{id}/usage*`) | Usage totals, speed samples, and daily heatmap buckets |
| `GET`, `POST`, `PATCH`, `DELETE` | `/api/sessions/{id}/{commands/{name},task,mcp/*,skills*,peers*}` | Shell bridge endpoints (authenticated via `$WISH_SESSION_TOKEN`) |

## Key workflows & payloads

### Creating sessions and sending messages

`POST /api/v1/sessions` requires `provider`, `cwd` (an existing absolute path on the host), and `config` (`tools: []` on create; Wish populates configured tools from switches):

```json
{
  "provider": "openai",
  "cwd": "/home/me/project",
  "tools": { "shell": true },
  "name": "Refactor parser",
  "folder": null,
  "config": { "model": "gpt-5.4", "stream": true, "tools": [], "run": { "tools": "Parallel" } }
}
```

To create a session and send an initial prompt atomically—especially with large attachments—generate a client UUID `request_id`, upload files via `POST /api/v1/session-drafts/{request_id}/blobs`, and pass `first_input` inside `POST /api/v1/sessions`:

```json
"first_input": {
  "request_id": "b15605df-64a4-4e3e-aef4-c6b6a7e23b26",
  "text": "Review this screenshot",
  "attachments": [{ "id": "<blob_id>", "kind": "image", "name": "screen.png" }]
}
```

Retrying with the same `request_id` is idempotent (`409` if reused with different content).

For subsequent turns, `POST /api/v1/sessions/{id}/input` queues input and starts execution when idle (`202 {"entry", "first_user_message"}`). Include `"background_shell": true` to move any blocking foreground shell commands to the background so the model handles your new message right away.

While a session runs, `PATCH /api/v1/sessions/{id}` (with `If-Match: <revision>`) still accepts renames or model/reasoning/output-cap changes, queuing model updates as `pending_selection` for the next model turn.

### Per-session custom instructions

`GET /api/version` (also `GET /version`) advertises `"session_custom_instructions": true`
when the server explicitly supports this API. Check this flag independently of queue support.
Some older builds supported the API without advertising it, so a missing flag is not an explicit denial.

Send `custom_instructions` as a top-level string in `POST /api/v1/sessions` or
`PATCH /api/v1/sessions/{id}`. Include `If-Match: <revision>` when updating instructions;
an empty string clears them. For an existing session, use `status.custom_instructions`
from `GET /api/v1/sessions/{id}`: a string (including `""`) is known; `null` means legacy
instructions are ambiguous, and editing them returns `409` (`session.instructions_legacy_ambiguous`).
The capability flag describes the API, not whether a particular session can be edited;
for example, running sessions can reject the edit. The field is not included in session list rows.

### Parent sessions and subagents

A session's display parent (`parent_id`) is separate from folder placement and from creator
ownership (`created_by`). Operator-created and forked sessions start at the top level. Public
create does not accept a parent or creator identity. `GET /api/v1/sessions/{id}` includes `parent_id`,
`parent_name` (both nullable) and a `children` summary. Its `total`, `running`, and `attention`
count only direct children. The detail's `children.descendants` counts the entire subtree
excluding this session; the archive group size is `1 + children.descendants`. List rows include
only the direct counts. Detail `depth` counts reachable parent edges (root = 0). If an ancestor
is missing, detail returns the reachable depth and a `warnings` entry; a cycle is an error.
The storage session table includes `parent_id` and `parent_name` in its existing row order.
Both fields are null when there is no reachable immediate parent.

While an operation runs, `status.running_since` is its start time in Unix milliseconds. It stays
the same across turns, retries, and compaction within the operation. Idle or older records may
omit it. Global `session_changed` events include a compact `status` with `phase`, `running`, and
`running_since` (null when idle).

`GET /api/v1/sessions` and `GET /api/v1/conversations` default to `scope=root` (only top-level sessions).
Use `scope=all` to include descendants, or `parent=<id>` to select only the direct children of that
session. Session listings report the matching `total` before paging. A directory listing contains
only top-level sessions. Attaching a session to a parent clears its folder and folder pin;
detaching returns it to the top level, not its former folder. Folder move and pin operations
reject child sessions without changing any member of the batch. Flat search and direct parent
queries still reach children. Folder archive/delete retains its separate external-child guard;
use session group actions to explicitly release a parent and its subagents.

`POST /api/v1/sessions/{id}/parent` requires the `parent` key; `null` removes the parent link. The
parent must be a live session ID and cannot be the session itself or one of its descendants.
The ordinary operator credential retains its usual authority. A verified session bearer may
only move itself or a session it created. Changing a parent never changes `created_by`.

`POST /api/v1/sessions/{id}/archive` also accepts a verified session bearer. The caller must be
the target itself or its creator. A subtree archive may follow creator links from that authorized
root: a child created by its authorized parent is included, but an unrelated session simply
mounted beneath it does not become authorized. If any member is outside the caller's authority,
the whole request is refused. A live operation or writer on any member makes the archive busy
(`409`), including when a running session requests its own archive. No client-supplied actor ID
can grant permissions, and a session credential does not open other operator routes such as
`DELETE` or export.

Solo, folder, and session-group archives refuse members with active tools. After all members
are prepared, packaging holds each open member's exclusive admission gate and rechecks its
tools. New inputs, runs, shell tasks, terminal starts/writes, browser connections, and session
extension/MCP calls on those members are refused (`409 session is being archived`). Terminal
start and client browser attachment also retain their file publication guard. A failed archive releases admission;
a successfully removed session returns `404`. Export and ordinary file cleanup do not take
this exclusive gate.

### Hard deletion and running work

`DELETE /api/v1/sessions/{id}` deletes a leaf only. By default it leaves the session untouched
and returns `409` (`session has running work; stop it before deleting`) if any of these are active:

- A live run or compaction, including standby preparation or a model/tool call.
- Running shell executions or registered background tool calls.
- A running terminal with jobs, using the terminal job-control probe. An idle PTY or detached
  idle persistent terminal is not busy. Where a live terminal cannot be probed reliably, the
  probe conservatively treats it as busy.
- An attached client browser, even without a server Chromium instance. An idle, unattached server browser is not busy.

Queued input alone is not activity: it is discarded on deletion. A settled `Suspended` session
is not busy merely because it awaits input. `409 session.running_work` includes `error.details.busy`, which lists `{kind,id,label}` entries:
`run` uses the session ID and phase; `task` uses the execution ID or tool call ID and a short
command/tool name; `terminal` uses the terminal ID and `terminal`; `browser` uses the session ID
and `browser`. Up to 32 task entries per session are returned. The sibling field
`error.details.busy_omitted` reports the number of omitted tasks, or zero.

Retry with `?force=true` only to explicitly stop the work: interrupt the turn, cancel tools,
terminate running session commands, close the session-owned PTY and disconnect the attached
browser. Deletion never shuts down a shared tmux/zellij host. Detached per-session multiplexer
hosts retain their normal persistence and are not reclaimed by hard deletion.
Stopping is not undone: if removal then fails, the session and its managers remain usable,
but stopped jobs do not restart. A 15-second preparation timeout returns `409` (`session did not settle; try again`), including when a long independent command has not released admission.
During removal, new starts use the existing admission conflict (`session is being archived`).
Force does not bypass permissions or allow removal of a parent (`session has subagents; archive the group instead`); it cannot be combined with `archive=true`.

`POST /api/v1/sessions/batch-delete` accepts `{"ids":["…"],"force":false}`. The optional flag
applies to every ID. Successful leaves appear in `succeeded`, and individual failures in
`failed` (`id`, `status`, `code`, `error`, `details`), without rolling back other items.

#### Permanently delete a selected subtree (host only)

For a host-selected session, including a subagent or leaf, first call
`GET /api/v1/sessions/{id}/delete-preview`. It returns `{root_id,name,included_sessions,revision,busy,busy_omitted}`.
The count includes the selected session and every descendant, not its parent or siblings. The
revision is an opaque string bound to the root, membership, parent links and creator identities;
renames and status changes are not revisions. The busy list is an observation, **not a lock**.
Each work entry has the leaf-delete `kind`, `id` and `label`, plus `session_id` and `session_name`.
The preview returns `busy_omitted` alongside `busy`; a refusal returns both under `error.details`.
The count is the number of additional items omitted by the per-session task cap, summed across
the selected subtree, or zero. Labels are display text and do not encode counts.
If busy, stop work manually and preview again.

After one explicit confirmation, send `DELETE /api/v1/sessions/{id}?recursive=true&revision=…`
with the **same ID and URL-encoded revision**. No member IDs are accepted as authority. A
subtree delete never stops work, promotes children, or creates a ZIP. New active work causes
`409 session.running_work`, with `error.details.busy` and `error.details.busy_omitted` as above.
A changed tree or disappeared confirmed root returns `409 session.tree_changed` (a missing preview target is `404`). Other resource contention can also return `409`.
Do not retry automatically or fall back to individual deletes; preview and confirm again.
A missing/empty revision or combining recursive mode with `force=true` or `archive=true` is
`400` (`recursive delete requires a preview revision` or `recursive delete cannot be combined with force or archive`).
An authenticated peer is refused (`403 recursive delete requires host management access`), or `401` at the outer authentication layer. Neither the peer/CLI delete nor batch-delete supports recursive mode.

`204` with no body means **all catalog rows were logically removed together**. Physical cleanup
is not simultaneous: each member has its own durable cleanup journal and emits its usual
`session_deleted` event. If cleanup is interrupted after commit, remaining journals can be
replayed on startup without an archive. That is not a failed deletion to retry.

### Answering `ask_user` and side questions (`BTW`)

`POST /api/v1/sessions/{id}/answer` accepts `{"call_id", "answers": [{"selected": ["Option A"]}, {"text": "value"}]}` (or `{"skipped": true}` for individual items / `"skip": true` for the whole card) and returns `{"delivered": "now" | "later" | "dropped"}` (`"later"` queues a `Developer` message and resumes the session if the card had already timed out).

`POST /api/v1/sessions/{id}/ask` takes `{"text", "stream": true, "history": [{"question": "...", "answer": "..."}]}` and answers against the session's last committed context without altering history or running tools.

### History, search, and tasks

- `GET /api/v1/sessions/{id}/history?limit=40&order=desc&before=&after=&include_outcomes=false` returns timeline items and a `next` cursor (`after_sequence`).
  A retained image may carry `ImageRef.dimensions: [width, height]` in pixels (also `Image.dimensions` on projected entry details). These are the dimensions of the referenced raster after orientation and resizing. `metadata.attachments[].dimensions` describes the oriented original upload instead. Older entries can omit sizes; absence does not mean a square image.
- `GET /api/v1/sessions/{id}/generations/{g}/structure` accepts `order=asc` (default) or `order=desc`. Start with `start=0` and pass each returned `next` as `start` with the same order and filters. The `positions` always refer to the original context order.
- `POST /api/v1/sessions/{id}/history/query` filters chronologically by `kind` (`message` | `event`), `message_types`, `event_types`, `origins`, `generation`, `model_call_id`, `tool_name`, `since`/`until`, and JSON path `metadata` predicates (`{"operation": "equals"|"exists", "path": "$.key", "value"}`). Each query accepts at most 128 choices across `message_types`, `event_types`, and `origins`, plus 16 metadata predicates. Event and tool names are limited to 256 UTF-8 bytes, metadata paths to 512 bytes (no NUL), and scalar string values to 4096 bytes.
- `POST /api/v1/sessions/{id}/history/search` takes `{"query": {"text": "...", "mode": "terms"|"substring", "limit": 20}, "filter": {...}}`.
- `POST /api/v1/sessions/{id}/tasks` runs task management actions (`{"action": "list"}`, `show`, `background`, `remove`, or `execute` with `start`/`poll`/`write`/`kill`).

### Interactive session terminal

`POST /api/v1/sessions/{id}/terminal` is an authenticated **user** endpoint, separate from the model task tool. Request bodies are tagged by `action`:

| Action | Additional fields | Result |
| --- | --- | --- |
| `state` | none | `{terminal: null}` or the current terminal snapshot; never starts a shell |
| `start` | `cols`, `rows` | `{terminal: ...}`; reuses the running terminal, otherwise creates a new one |
| `poll` | `id`, `offset` | `{terminal, data, next_offset, reset, eof}`; waits up to 15 seconds for changes |
| `write` | `id`, `data` | `{ok: true}`; `data` is base64-encoded raw input, at most 32 KiB |
| `resize` | `id`, `cols`, `rows` | `{ok: true}`; updates the PTY window size |
| `close` | `id` | `{terminal: ...}` after the shell exits |
| `leave` | `id`, optional `force` (default false) | `{terminal, confirmation_required}`; asks before closing a busy ordinary shell, or detaches the multiplexer client |

Snapshots contain `id`, `running`, nullable `exit_code` / `error`, `cols`, `rows`, the **initial** `cwd`, `persistent`, and `busy` (probed by `leave`, not on every output frame). `state` and `start` also return effective `settings`. Dimensions must be 2–500 columns and 2–300 rows. Output `data` is base64 raw PTY bytes (including ANSI escapes); `next_offset` is a byte cursor. Each response carries at most 64 KiB, with a 1 MiB ring retained per terminal. `reset: true` means the requested cursor is no longer retained: reset the terminal display before applying this chunk. Continue reading until `eof`, the shell has exited, and the returned chunk is empty. Never automatically retry uncertain input writes.

There is one terminal per session and at most 16 live terminals per server. Opening another browser shares that session's terminal, including input and dimensions. The Web client keeps connections across view/session navigation and calls `leave` with `force: true` on document exit. Ordinary terminals and their jobs close; persistent terminals detach, leaving their tmux/zellij session intact. The non-forced `leave` API remains available to clients that need busy-job confirmation. An unexpected WebSocket disconnect has a 30-second reconnect grace period before its PTY closes. A newly started PTY expires after 30 seconds without a WebSocket attachment or HTTP polling/input activity. Explicit close, session deletion, or server shutdown also closes the PTY. Output is transient, not written into chat history or persisted across server restarts. The shell toggle gates start and input, while existing output and close remain accessible when disabled. This endpoint uses the same bearer and origin protections as other user APIs; it is not a model/CLI bridge action.

The Web client uses a dedicated WebSocket for interactive I/O. Authenticated `POST /api/v1/sessions/{id}/terminal/connect` with `{"id":"terminal-id"}` returns a 30-second single-use `ticket` and `replay_until` (the output byte cursor at ticket creation). The `pause_output: true` capability allows hidden views to pause output delivery without closing their PTY. When restoring a terminal, render bytes preceding that cursor without sending parser-generated replies back to the PTY; only live output may elicit replies. Split a frame at the cursor if it contains both historical and live bytes. Connect to `/api/v1/sessions/{id}/terminal/socket?ticket=...&offset=0` using `ws:` or `wss:`. The upgrade validates the ticket's server/session/PTY scope; it does not put the bearer token in the URL. The same-origin guard and production proxy also validate WebSocket upgrades.

Client binary frames contain raw input bytes (maximum 32 KiB). Text controls are `{"type":"resize","cols":80,"rows":24}`, `{"type":"ping","time":123}`, and `{"type":"ack","offset":123}`. Server text frames are `{"type":"output","output":{...}}` with the poll result above, `{"type":"pong","time":123}`, `{"type":"input_ack","bytes":123}` after a PTY input write completes, or an error. Keep at most 32 KiB of input awaiting acknowledgement. Acknowledge each cursor after rendering; output pauses above 128 KiB unacknowledged data and disconnects after 30 seconds without acknowledgement progress. Pings do not extend that deadline. Input writes are ordered and bounded independently of control frames, so blocked stdin does not prevent ACKs, resizes or heartbeats. If `pause_output` is advertised, send `{"type":"pause","paused":true}` while hidden; the socket retains control traffic and suspends output bytes. If the shell exits while paused, the server sends an empty final output frame with its exit status and closes the connection. Resume with `paused:false` or a fresh connection. Retention remains bounded to 1 MiB, so clients must still honor the poll result’s `reset` flag. Reconnect with the last rendered byte cursor and a new ticket; never replay input after a disconnect.

### Library links, bookmarks, previews, and cleanup

- `POST /api/v1/sessions/{id}/library/link` accepts `{"path": "/absolute/file-or-folder", "parent": null}` and detects the path type. It returns `{"kind":"file","blob":...}` or `{"kind":"folder","folder":...}`. Files become visible in the selected virtual Library folder; folder links let you browse their live children without importing the tree. Repeated links preserve display names and reuse the same folder link within the same parent. Clients can submit mixed batches one path at a time and retry only failures. The file-only `/blobs/link` and folder-only `/library/folders/link` endpoints remain available.

- `POST /api/v1/sessions/{id}/blobs` writes content-addressed blobs by SHA-256 (`?name=...&temporary=false`); `POST /api/v1/sessions/{id}/blobs/link` registers `{"path": "/abs/path", "temporary": false}` without copying bytes.
- `PATCH /api/v1/sessions/{id}/blobs/{blob}/library` accepts `display_name` alongside `visible` and `pinned`. Display names do not change blob IDs, source paths, original filenames or contents; repeated uploads/links preserve them.
- `POST /api/v1/sessions/{id}/library/folders/link` accepts `{"path": "/absolute/directory", "parent": null, "name": "Optional display name"}`. `GET .../folders/{folder}/children?path=relative/subdir&limit=80&after=last-name` lists one level with a lexical cursor (maximum 200 items). Paths must remain within the linked directory; external symlinks and special files are excluded. Browsing does not import the tree.
- `POST .../folders/{folder}/open` with `{"path": "relative/file"}` registers a hidden file link for preview. `PATCH .../folders/{folder}/children` with `{"path": "relative/item", "name": "Display name"}` renames its Library label. Folder links are read-only: uploads/moves into them are rejected, and deleting a link leaves the original tree intact.
- `GET`/`POST /api/v1/sessions/{id}/library/bookmarks` lists/adds message bookmarks. Send `{"seq": 42}` for the whole message or `{"seq": 42, "block": 0, "start": 6, "end": 10}` for a text excerpt. Ranges are UTF-16 offsets, start-inclusive/end-exclusive; the server validates and saves the original text. Duplicate targets return the existing bookmark. `PATCH .../bookmarks/{bookmark}` accepts `{"name": "Display name"}`; `DELETE` removes only the bookmark. Each session supports up to 1,000 bookmarks. A fork starts without bookmarks because its history sequences are newly assigned; pruning history can leave a bookmark whose original record is no longer available.
- `/image?width=384|768|1536` serves lossless WebP thumbnails, `/pdf/page?page=1` extracts standalone single-page PDFs (both support `ETag`/`304`), and `POST .../playback` issues short-lived signed URLs for `<audio>`/`<video>` tags.
- `POST /api/v1/sessions/{id}/library/cleanup` previews (`{"missing_links": true, "unused_hidden": true, "dry_run": true}`) or deletes eligible files while protecting files referenced by active/standby contexts, pending inputs, or unfinished media jobs (`unreadable_jobs > 0` protects hidden files until damaged job records are fixed).

### Usage endpoints

- `GET /api/v1/usage?from_ms=&to_ms=` (and `/api/v1/sessions/{id}/usage`): Aggregate logical call counts, tokens, and cache hit ratios.
- `GET /api/v1/usage/series?window=7d&bucket=1h` (`window`: `1d|7d|30d|90d|365d|custom`; `bucket`: `1h|6h|1d`): Bucketed token usage and 1-second streaming speed samples.
- `GET /api/v1/usage/daily?days=365&end_date=2026-09-25&tz_offset_minutes=480`: Daily heatmap totals (`days`: 1–366).

### Event streams (SSE)

Both `/api/v1/events` and `/api/v1/sessions/{id}/events` emit `event: wish` frames carrying JSON tagged by `type`. Streams carry live deltas only without replay buffers—on `snapshot` or `gap`, refetch REST state.

- **Global**: `snapshot`, `session_changed`, `session_deleted`, `session_archived`, `folder_archived`, `list_changed`, `configuration_changed`, `session_failed`, `session_retry`, `session_recovery`, `gap`. A live retry event carries the session ID, name and upstream retry status once per scheduled attempt. Stream recovery carries the attempt number. A failure carries the operation ending.
- **Session**: `snapshot` (current descriptor/status, `live_events`, `retries`, optional `stream_checkpoint`), `upstream_retry`, `session_event` (turns, text/reasoning/tool deltas, native `Checkpoint`/`Rewind`/`Recovering`), `history_changed`, `history_pruned`, `operation_finished`, `operation_failed`, `deleted`.

### Shell bridge commands

Inside a session shell, `WISH_URL`, `WISH_SESSION`, and `WISH_SESSION_TOKEN` authorize CLI tools (`wish askuser`, `wish blob`, `wish history`, `wish extension`, `wish task`, `wish mcp`, `wish skill`, `wish session`). `/api/v1/sessions/{id}/commands/{name}` accepts `askuser`/`ask_user`, `blob`, `history_search`, `history_read`, `history_query`, `extension_tools`, and registered extension tool names (such as `tavily_search` or `openai_image`).

Session operations through the bridge use `Authorization: Bearer <WISH_SESSION_TOKEN>`;
`{id}` is the calling session and must match that token. Both `shell` and `sessions` must
be enabled. `{target}` and peer `parent` inputs accept a full session ID, a session alias, or an
unambiguous name. Projected identifiers may use stable `$WISH_SESSION_ID_*` aliases.

| Method | Path under `/api/v1/sessions/{id}/peers` | Request / result |
| --- | --- | --- |
| `GET` | base path | All sessions by default; `?scope=root` returns top-level sessions, and `?parent=<target>` selects direct children and takes precedence over scope. |
| `POST` | base path | Create a child of the caller; `top_level: true` opts out. Optional `name`, `instructions`, `model`, `provider`, `cwd`, and `shell` override defaults. The response includes `id`, `created_by`, and nullable `parent_id`. |
| `GET` | `/{target}` | Summary including `parent_id` and `created_by`. |
| `POST` | `/{target}/parent` | `{"parent":"<target>"}` or `{"parent":null}`. Only the caller or a session it created may be moved. |
| `DELETE` | `/{target}` | Delete a leaf created by the caller. `?force=true` stops its work; the caller cannot delete itself. |
| `POST` | `/{target}/archive` | Archive a session the caller created, subject to the same subtree checks as `POST .../archive`. This command route refuses self-archive. |

See the [session management commands](configuration.md#session-management-commands) for CLI examples.

### Error codes used by interactive clients

| Code | HTTP status | Meaning |
| --- | ---: | --- |
| `config.changed` | 409 | The revision of the saved configuration changed. Read current values before resubmitting a change. |
| `session.changed` | 409 | An edit's `If-Match` did not match the session revision. Refresh; do not automatically replay the edit. |
| `session.running_work` | 409 | Hard deletion refused active work. See `details.busy` and `details.busy_omitted`. |
| `session.has_subagents` | 409 | The operation was restricted to a leaf. |
| `session.tree_changed` | 409 | The confirmed subtree changed or its root disappeared. Re-preview and confirm again. |
| `session.archiving` | 409 | Session work could not be admitted while a destructive operation held admission. |
| `session.not_settled` | 409 | Session work could not be settled within the deletion time limit. |
| `folder.contents_changed` | 409 | The folder release snapshot no longer matches. |
| `input.delivery_consumed` | 409 | The requested input is no longer pending and cannot be cancelled. |
| `library.link_is_directory` | 400 | The file-only `/blobs/link` operation received a directory. `/library/link` can explicitly add directory links. |
| `provider.model_catalog_not_configured`, `provider.model_catalog_unsupported` | 400, 501 | No configured model list path or no model-list protocol, respectively. |
| `browser.client_already_connected` | 409 | A device already owns the session's client browser. |

`POST /api/v1/sessions/{id}/library/batch` also returns per-item failures as
`{id,status,code,error,details}` without changing the success rows. A generic conflict
(`request.conflict`) does not imply any specific recovery action. Device browser ticket requests
can report an occupied session before the upgrade. If two valid tickets race, one WebSocket
attaches and the other receives `{error,error_code,error_details}` with
`error_code: "browser.client_already_connected"` before closing.
