# Testing

There are three levels of tests. Each is runnable on its own or together via the
`Makefile`.

| Command | Runs | Purpose |
|---------|------|---------|
| `make test` | Rust + frontend | All unit/integration tests |
| `make harness-system-test` | Rust only | End-to-end HTTP system test of the harness libraries |
| `make system-test` | full stack | Build + run + verify the offline frontend over HTTPS — front end on 8137 and the container **admin port** on 8138 (the minted client certificate is answered, a client without one is refused at the handshake, and `/api/container-admin` names the port and the context line) |
| `cargo test` | Rust only | Unit/integration tests of the Rust crates |
| `cd frontend && npm test` | frontend only | Component + client tests of the React app |

Current totals: **1719 Rust tests** (every target plus doc-tests, 10 of them `#[ignore]`d, one of which
pulls a real image) and **792 frontend tests** in 47 files, all green. Four of the ignored checks need the public internet (`cargo
test -p harness-webfetch-tools -- --ignored`): a real TLS fetch, a real same-origin redirect, a real
cross-origin refusal and a
real 404. A sixth is `ADD <url>`'s TLS path (`cargo test -p harness-docker-build --lib -- --ignored`): it
fetches `https://example.com/` through ureq, which proves the provider that crate installs (this
workspace's `aws-lc-rs`, not ureq's own `ring`) is the one in use. The fifth ignored check needs a live
OpenAI-compatible server rather than the internet
(`HARNESS_LOCAL_AGENT=http://127.0.0.1:1919/v1 cargo test -p harness-client -- --ignored
a_poisoned_history`): it drives a conversation whose stored tool call has malformed arguments
through the real client, which is how the llama.cpp HTTP 500 below was confirmed fixed.

The committed tests are also the replacement for the retired `temp/*.py` regression
drivers; [regression-coverage.md](regression-coverage.md) maps every retired driver to
the committed test that covers it (and lists the browser-only residuals).

## Rust tests — `cargo test`

```sh
cargo test
```

Per-crate coverage (library test counts in parentheses):

**`harness-config` (23 + 1 doc-test)** — the arg → `RDH_*` env → `config.yml`
precedence (arg beats env beats file, file used when neither supplies a value,
defaults when nothing does), partial and missing files, the system prompt, the log level,
`force_ctx_size`, the todo discipline, the workspace-instruction byte budget, and the
background-job switches
(background jobs default on and the flag/env/file can turn them off; the
consecutive-wake budget defaults to 3, resolves file → env → arg, and keeps `0` as
"no autonomous wakeups").

**`harness-log` (4 + 1 doc-test)** — case-insensitive level parsing (including
aliases), the exact `YYYY-MM-DD - [component] - LEVEL - message` line format, and
single-install (a second `init` is rejected, not a panic).

**`harness-tls` (5 + 4 integration)** — the pair the server serves and the certificates the container
admin port is authorized with: a generated CA plus a leaf it signs (the names a browser checks, keys
`0600`, an existing pair never replaced without `--force`, and a certificate/key that do not match
refused with the sentence an operator can act on), a **client** certificate minted from that CA into a
directory of its own (`clientAuth` usage, the CA's **private** key deliberately not copied where the
client pair lands, a missing CA refused rather than a second authority invented), and the **export** an
operator's other machine needs (`harness_tls::export_client`: the public CA copied beside the pair, a
folder that already holds one refused without `--force`, nothing changed when the pair is minted in
place). `tests/handyman_cert.rs` drives the **real helper binary** end to end:
`a_client_certificate_is_exported_with_the_ca_and_the_instructions` (the four files, the CA identical to
the deployment's, no `ca-key.pem`, the key `0600`, and the `HOW-TO-USE.txt` carrying the context line for
the address and the bundle's own relative file names, the workspace header, the `curl` line, the minted
name and the certificate's fingerprint), `an_export_is_never_replaced_without_force`,
`a_client_certificate_minted_beside_the_ca_is_not_an_export` and
`an_export_without_a_ca_is_refused_naming_the_directory`.

**`harness-tools` (9)** — the `Tool` contract and its dispatch options (timeouts,
cancellation, background, parallel), the `CallerContext` constructors
(human/session/agent/background), `ToolError` rendering, and the **tool section of the
system prompt** the registry composes: the prefix plus one bullet per tool that declares a
`short_system_prompt`, with a silent tool contributing nothing and a registry of silent
tools producing no section at all.

**`harness-client` (60 + 1 ignored)** — message/tool-call serialization, tool registration and
exposure, executing a tool call with its arguments threaded from the caller, the **result metadata**
a tool records for its call being collected by id and taken exactly once (presentation for the
browser, never part of the model-facing text), a **stop
during tool execution** aborting the batch (the calls report cancelled, without waiting
out a tool that sleeps), the
request body (`stream`, and `stream_options.include_usage` set only on the streamed
path), and the SSE decoder: usage on a `finish_reason` chunk, the deferred finish
until a `choices: []` usage trailer, a usage-only chunk that is not an error, a
`choices: []` body with no usage still erroring, and the `prompt_cache_hit_tokens` alias. It also covers the **tool-call argument repair and
feedback** (`arguments`): a valid payload is left byte-for-byte alone, a raw newline or a
backslash before one is escaped without losing the shell line continuation, a
double-encoded object is unwrapped, a truncated payload is *not* auto-closed, the outgoing
request path heals an already-poisoned transcript without mutating the caller's messages,
and `parse_arguments` executes the repaired command. Each call is also **classified** so
the model can be told: a repaired call runs and its result carries the repair notice, an
unrepairable call is **refused without running** (a half-written command must not execute)
and gets an error naming what was wrong and how to re-issue it, a mixed batch stays
index-aligned with its calls, and the classification test pins every outcome. The ignored
check drives the same poisoned history through a live OpenAI-compatible server. It also
recognises a **context-overflow refusal** from the wording real servers use — including
llama.cpp's `request (N tokens) exceeds the available context size (M tokens)` and
`exceed_context_size_error`, which the original OpenAI-only phrase list missed. It also pins the
**retry rule** (`harness_client::retry`): the schedule (5 s, 10 s, 20 s, then a minute), the wait
abandoned when its caller drops the future, a refused socket retried, an answered status *not*
retried (the whole 2xx–5xx list), and a **body that stops mid-flight** — a real socket that promises
more bytes than it sends — classified and retried until an answer arrives whole, because reqwest
reports exactly that as `error decoding response body`.

**`harness-jobs` (25)** — the background-job registry: the status machine and its
markers/labels, the bounded incremental output buffer (cursor advance, truncation flag,
spill file holding the complete stream, and the UI tail that never consumes the model's
unread bytes), the registry (sequential ids, session fencing, spawn failure registering
no job, one start + one settle event per job, notice text), the process-group lifecycle
(a job runs detached and settles with its exit code, a bounded wait returns when it
settles, a timed-out wait leaves it running, `job_kill` kills the *whole process tree*
including a backgrounded grandchild, killing a settled job reports `ALREADY_FINISHED`,
and dropping the registry tears its jobs down), and the three companion tools (the
`job_list` grammar, incremental `job_output` with its status marker and its wait clamp,
the `job_output`/`job_kill` validation errors, and `NO_CONTROLLER` when no registry
resolves).

**`harness-bash-tools` ▸ the process sandbox (`--isolate`)** — the wrapper's own end-to-end
tests (`tests/sandbox_exec.rs`, running the real binary) pin the namespace profile:
`isolation_gives_the_command_its_own_pid_namespace_and_proc` (the command is PID 2, a fresh
`/proc` with a handful of pids, the host's own pid unreachable),
`isolation_creates_a_minimal_dev_and_a_private_shm` (the nodes a shell needs, no host device
tree, `/dev/shm` at 1777, randomness readable),
`a_session_tmp_is_private_empty_and_bounded_to_its_directory` (writes land in the session's
directory, the host's `/tmp` is invisible, nothing leaks back, and only the workspace and the
session dirs are writable), `a_session_directory_that_does_not_exist_refuses_the_command`
(fail-closed, nothing executed) and `isolation_preserves_the_exit_status_and_the_session_is_not_needed`
(the command's own status, including 128+signal, passes through). At the tool level
`isolation_ends_a_descendant_when_the_command_does` shows the flip side of the drain fix: a
`sleep 30 &` a command leaves behind cannot hold the pipe or outlive the call, because the
namespace ends with the command. A waited read ends when the **job's own process** ends, not when the last
descendant holding its output streams does (`a_waited_read_returns_when_the_process_ends_not_when_its_descendant_does`:
`sleep 30 & echo …` settles at once with its output and `[status: completed, exit 0]`,
where holding the terminal status back until EOF made the same read wait for the
descendant).

**`harness-core` (52)** — the dependency-injected wiring (`create` builds and
registers, rejects duplicate tool names, reports config errors), the five tool-family
registrations (`add_todo_tools`, `add_user_question_tools` and `add_skill_tools` —
`add_skill_tools_registers_the_loader_and_the_proposer` — included), the touched-file
extraction that feeds the
instruction reconciler (only successful `read`/`write`/`edit` calls with a
`file_path`), the vision-model policy, the per-model context-window resolution
(`--force-ctx-size` → saved setting → default), the **composed system prompt** (the four
parts joined with an empty one skipped — the skills catalog rides in it, and a workspace
with nothing enabled contributes no part at all), the MCP bridge's two **startup guarantees**
(no declaration is nothing to do, two servers sharing a namespace refuse startup as ambiguous,
and a `failOnStartupError` server that cannot start refuses it while the same server without the
flag is optional and only reported as failed), the seven-step turn lifecycle driven
through `drive_session`, the goal round cycle (the **first round starts the agent
immediately, with no objective-monitor call**, then the agent closes the goal itself;
multiple active goals are driven one at a time in creation order; an **idle session
drives a goal with no user turn at all**; a decider reply that does not parse is retried
rather than abandoning the active goal; and the **goal × question** interplay: a goal
round that asks the user parks the whole drive — one round counted, no further
request — until the answer resumes the same round and completes the goal, while
"Stop generation" releases the wait with `ASK_ABORTED`, ends the round's turn stopped
and halts the drive **without** losing the goal: it ends **Paused**, waiting for an explicit
resume rather than being picked up by the next user turn),
and the read-before-write flow end to end. It also covers **provider-overflow recovery**: the
loop retries a `400 exceeded the context size` once after a *forced* compaction pass (the
heuristic said the context fit), the turn ends completed rather than blocked, and the retry is
bounded by the compaction policy. A provider whose **body stops mid-answer** is the transport's
twin: a scripted provider streams one frame and then drops the connection, and the turn must
complete on the second request — with the half-written attempt in neither the transcript nor the
live rows (it was discarded when the retry was announced). The **durable inbox** is driven here too: a round begins by
claiming the next-step list (steering first) and only then the next-turn list, so a message an
operator queued while the session worked runs as its own turn while one that arrived mid-turn is
read at the running turn's next request; a steer that lands while the *final* request of a turn is
in flight **re-opens** the turn (the round returns `More` and asks again) instead of being left for
a turn nobody started; and the queue is drained one prompt per turn rather than concatenated into
one (`steering_that_arrives_during_the_final_request_keeps_the_turn_open`,
`the_inbox_is_drained_one_queued_prompt_per_turn_with_steering_first`). A **held** inbox is the other
half of that story: a stop leaves the messages pending but starts no turn — not even when the wake
for a message handed over before the stop arrives — and the operator's next instruction releases it
(`a_held_inbox_starts_no_turn_until_the_operator_asks_again`). **Coming back from a restart** is
covered on both sides: a session restored with pending messages **wakes itself** so the operator's
work is read without them typing anything new (`a_restored_session_with_pending_messages_wakes_itself`
— the wake is on its turn queue *and* the message is drained into the transcript), while a held or
empty inbox starts nothing (`a_restored_held_or_empty_inbox_starts_nothing`). And operator input
**outranks the goals**: anything still pending is drained — one prompt per turn, in order, steering
first — before the first autonomous round starts and before every later one
(`pending_messages_are_drained_before_a_goal_round`). **Goals the server creates** are
covered too: a scripted `create_goal` tool call drives through the real dispatch, its `GoalChange`
reaches the live channel *and* the session file, so a browser updates without a reload and a restart
does not drop the goal (`an_agent_created_goal_is_broadcast_live_without_a_reload`).

**`harness-httpd` (159)** — the crate's own tests are unit tests of private state, so they live
inside it: `src/tests/mod.rs` keeps the shared fixtures and one child module per behaviour
(`session_engine`, `inbox`, `todos`, `instructions`, `goals`, `questions`, `compaction`,
`desktop`, `workspaces`, `machines`, `jobs`, `sessions`, `settings`, `chat`), with the
static-serving rules tested beside `static_files.rs`. They cover the static serving rules (index, MIME, 404, SPA fallback,
path-traversal rejection) and query parsing; the workspace/session API (create, list,
rename, archive, fork, **delete** (the session's own file and attachments, with the live
runtime torn down and an unknown id answered in band), workspace-cascade delete) and
per-session isolation; the
directory picker (a readable path lists, an unreadable one is an in-band
`{status:"error"}`, a half-typed name answers with its completions and the flags the modal needs —
`is_directory`/`exists`/`prefix` — and browsing never creates anything) and the workspace-root
creation flag (`create: true` makes the directory and its parents, without it the workspace is
recorded and nothing is made, and a file is refused as a root); the `GET /api/session` unknown-id
fallback (an empty session, not a 404); the **path-restrictions API** (the default policy, saving "block `/` + allow
a directory" and seeing `read_restricted` + the effective roots, the policy going live on
the shared handle and surviving a reload, and an unenforceable policy rejected with a
`400`); the goal
API (create/list, CAS `409`, unknown goal `404`, unknown action `400`, delete and
completion removing the goal from the list, creating/resuming a goal waking the
session's drive task, the **bulk** action endpoint (`POST /api/goals/bulk` resuming,
pausing or clearing every live goal, with an unknown action `400` and unknown session
`404`), and the **origin priority** rules: creating a user goal purges
every agent-created goal and resuming a user goal purges the agent's goals added while
it was Paused);
the event-sourced engine (append/derive, restore, goal events loading Disarmed, rows
from a replayed log; a restored session keeps the thinking it streamed; restore keeps
each goal's `origin`); the token-usage restore (`UsageCommit` replayed so metrics match
after a reload) and its live broadcast (`commit_usage` pushes the cumulative totals +
context window, as metadata that adds no row; a blank `model` override is ignored); the
context-window resolution (the saved setting for the session's exact (`provider`, model) is used, a
provider-advertised `context_length` fills in when nothing is saved, and a session with no route is
measured by the built-in default — it cannot run at all); the compaction integration (under pressure a long tool-result
conversation is summarized; appending alone raises the pressure); the occupancy and
manual-compaction endpoints; the forced-context-window factory; the model
endpoints (`/api/providers` declare/list/delete plus `POST /api/models` and
`DELETE /api/models/{provider}/{id}`, the per-provider registry TTL cache, a literal API key
refused, and the provider's advertised window read from `context_length` / `max_model_len` /
llama.cpp's `meta.n_ctx` — the training window is deliberately not mistaken for the runtime one);
and the
todo write path (`SessionEngine::write_todos` rejecting a write outside a turn and one
that violates the log invariants, the snapshot carrying the list, a restored session
replaying every `todo_write` fold to the last write, the plan surviving a restart and the
"continue" turn that resumes an interrupted one, and the `todo_write` tool running
end to end through the bridge); and the workspace-instruction lifecycle (the baseline
injected exactly once and kept durable, a nested directory's own `AGENTS.md` injected
after a touched file, a restored session reusing its baseline while a policy change
replaces it, re-injection after compaction summarized the baseline away, and nothing
loaded without a workspace root); and the context occupancy (the snapshot pricing the
real envelope — configured prompt + tool schemas + transcript, so the tools are no
longer priced at zero, the production factory booting engines with that envelope, and
`commit_usage` re-pricing before it broadcasts the live `ContextPressure`), and the
instruction injection being **visible**: the baseline folding its own `Instructions`
row (a second call adding none), a nested delta adding a second row, and a restored
session rebuilding those rows from the durable user nodes rather than hiding them; and
the **user-question handshake**: asking with no browser attached failing with
`NO_PROVIDER`, a second parallel question refused with `ALREADY_PENDING` rather than
replacing the first, the answer endpoint resolving the suspended tool call (a bad batch
leaving the question pending with a `400`, a second answer a `409`, and the resolved
payload normalized to one answer per question), the cancel endpoint and `POST /api/stop`
resolving with `ASK_CANCELLED`/`ASK_ABORTED`, the per-session toggle refusing the tool
with `QUESTIONS_DISABLED` and surfacing in the snapshot, the **stop control** pausing the
session's Active goals (recording each transition, leaving Paused and other sessions' goals
alone, and persisting the pause so a restart replays "Paused"), and the **real tool** suspending
against the real bridge until the endpoint answers and returning the canonical compact
JSON; the **injected temporal anchor reaching the rows and the stream** (a frame the model
read is a frame the browser can audit), and the **system-prompt row** (folded when the
envelope changes, rebuilt from the log's post-`TurnStart` request headers on restore, which
skips the header no request has carried); the **system prompt** (the tab's `GET`/`POST
/api/system-prompt`: the built-in default,
a saved custom prompt reported as custom and kept by a fresh hub over the same database, a
reset — and a blank prompt — dropping it again, and a deployment that boots with its own
prompt resetting to *that*; plus the session's `RequestHeader`/occupancy following a
prompt change); the **`init` snapshot reporting whether a turn is in flight** (idle → open turn →
finished, on both the `Session` value and the serialized envelope the browser receives),
so a reconnect mid-turn keeps offering **Stop**; the **composing feed** (a `ToolCall` delta is
never a conversation row, the in-flight buffer accumulates per call index — merging the id and
name a later delta may not carry, binding the authoritative ids from the assembled `ToolCalls`
so the clear can match — each `ToolResult` clearing exactly its own call while a parallel one
stays, the turn boundaries clearing the rest, and the serialized `init` snapshot carrying the
characters already streamed); the **background jobs**: a started job
appearing in the session snapshot and on the live `JobChange` stream, a settled job queuing its notice (and broadcasting the
settle), a settled job **waking an idle session** through its own turn queue, and
removing a session killing its job's process tree; and the **desktop view**, now one pair
per session: the availability probe naming a missing binary (and refusing to start),
starting a session's two processes and stopping them again (with the socket owner-only and
removed on stop), a process that dies before listening reporting its log tail **instead of
hanging the start** (the deadlock the live probe found), a child that dies behind the
manager being reaped and reported (rather than claimed running) and the diagnostic lines of
a failing process's log preferred over its closing advice, the start **waiting for the X
socket** rather than sleeping a fixed pause, the `/api/desktop?session_id=…` status endpoint
(a missing id is a `400`, an unknown session a `404`), the **short socket name** the bridge
connects through against a database path long enough to be over the `AF_UNIX` limit (a host
bind at the target is *refused*, which is why the pair binds it inside the session's `/tmp`
and the harness follows a symlink), that link's **directory private to us** (`0700`, our uid —
with `a_planted_symlink_on_the_link_directory_is_refused`,
`a_planted_plain_file_on_the_link_directory_is_refused`,
`a_directory_of_ours_left_too_open_is_tightened_not_refused` and
`the_link_directory_is_created_owner_only_and_carries_the_uid` pinning the create-or-verify
step, so another local user cannot plant the name the bridge connects through), the bridge refusing with `503` when nothing is
listening, the bridge **piping bytes** end to end (a real WebSocket client against
the router, with a stand-in VNC server on the unix socket), and the bridge **closing with
a reason** (clipped to fit a control frame) when the socket refuses. The free-display scan
and its cache are gone with the shared display, and the tests for them are gone too. The
agent's shells are checked too: a session with a running desktop resolves to `DISPLAY=:0`
and `XAUTHORITY=/tmp/.Xauthority`, which `bash` and `bash_persistent` export into their
child environment, overriding whatever the harness inherited (and injecting nothing when
the desktop is down); the **MCP API** (`mcp_api_governs_the_bridge_declarations`: an empty bridge,
a declaration stored as YAML with its `${VAR}` reference intact, an invalid edit answered with a
`400` and the field *before* anything is written, a duplicate namespace refused as a set, a
hand-written file with an unusable entry reporting it per entry while the good one keeps working,
the toggle persisting, a reconnect of an unusable declaration refused with the reason, and delete
forgetting it); and the **skills API** (an empty library, creating a skill that starts
disabled, the toggle publishing it for **every** session (the library is global), the
composed prompt carrying it, the answer naming no workspace at all, a malformed edit answered
with a `400` and the spec's sentence leaving the library untouched, a staged proposal
appearing in `pending` and never in `skills`, approving it — with the review card's edited
description — publishing it enabled with `origin: agent`, rejecting a second proposal leaving
no skill behind, and a delete removing the document and its toggle); and the **pending inbox**:
`POST /api/chat` with `mode: "queue"` (the default) storing the message for its own turn while
`mode: "steer"` puts it on the running turn's next-step list, an unknown mode answered with an
error; the item id it returns addressing the durable copy through
`PATCH`/`DELETE /api/sessions/{id}/inbox/{item}` and
`POST /api/sessions/{id}/inbox/{item}/steer`; the engine's own ordering
(`the_engine_inbox_queues_steers_and_claims_in_delivery_order` — a steer goes ahead of what was
queued earlier, a claim takes the steering list before the turn list, and an edit keeps the
item's identity and images); the snapshot carrying the pending messages so a reload shows them;
`a_tool_results_diff_metadata_reaches_the_row_the_log_and_a_restored_session` (the applied change
rides the result as metadata — never in the tool message the model reads — and a restore rebuilds the
card from the log), `a_restored_session_replays_its_pending_inbox` (the hold comes back with the messages, so a restart
does not lose what the operator handed over *and* does not resume what they stopped), the **write the
operator's own queue state gets as it happens** — a handed-over message, an edit, a steer and a drop
are each in the *file* before any turn runs them, and a second hub over the same directory shows the
queue as they left it (`a_message_handed_over_before_a_restart_is_already_on_disk`,
`a_restart_shows_the_queue_as_the_operator_edited_it`; the hub these use has no drive task at all,
which is the busy window a long tool round opens taken to its limit), the **stop
demoting steering** back onto the queue in order (`a_stop_demotes_steering_to_the_queue_in_order` —
the turn a steer was steering into is over, so the row stops claiming a running turn and runs in its
own turn), a **goal resume releasing the hold** (`resuming_a_goal_releases_a_stopped_inbox` — and
that release is written, so the restart does not bring the hold back), the **stop
hold** (`a_stop_holds_the_pending_inbox_and_the_next_instruction_releases_it` — a stop leaves both
lists intact, `inbox_held` reaches the browser, a claim returns nothing, and the next instruction
releases it with the held message going first; `steering_a_held_message_is_asking_for_work_again` —
clicking Steer is asking for work too) and `a_held_inbox_survives_a_database_round_trip` (the hold
is in the *file*, which is the case that matters: the restart a stop precedes); the websocket
**re-sync** (`a_lagging_websocket_client_is_resynced_with_a_snapshot` — a client that fell behind
the live stream is sent a fresh snapshot instead of silently losing the metadata events that
scrolled out of the ring, which is how a server-created goal went missing until a reload); and the
goal REST surface **saving what it changed** (`a_goal_created_through_the_api_survives_a_restart` —
a `GoalChange` is a log event like any other, and appending it is not writing the session: a goal
the operator made used to be in memory only and vanished at the next restart); and the **windowed
conversation** (`INITIAL_ROWS`/`PAGE_ROWS`): a long session's snapshot shipping its newest turns
rather than all of them, with the cursor (`rows_base_seq`), the flag (`rows_has_more`) and the
conversation's own length (`message_count`, counted over the whole row list and skipping the
engine's injected context frames and the harness's job notices) —
`a_long_conversation_ships_a_tail_window_and_pages_walk_back_over_the_rest` walks the cursor back
page by page and asserts the pages plus the window rebuild the whole conversation exactly once, in
order; `every_page_of_a_long_conversation_opens_a_turn_and_keeps_a_call_with_its_result` pins the
turn-aligned cut (no page opens on a tool result, none ends on a call whose result is on the next
page); `a_page_is_exactly_the_log_prefix_that_joins_the_window` compares the page (re-derived from
the log) with the window (folded live) by sequence, so a cursor bug cannot leave a gap or a
duplicate at the seam; `the_message_count_skips_injected_context_and_job_notices` pins the count's
rules; and the HTTP half (`the_page_endpoint_walks_a_long_session_back_a_turn_at_a_time`:
`GET /api/session/page` at `PAGE_ROWS`, the transcript slice riding with each page, the empty page
before the first row, and an unknown session answered in band); and the **session file endpoint**
(`GET /api/sessions/{id}/file?path=…`, which is what the conversation's `read_image` preview draws
from): a workspace image served with its own bytes, the detected `image/png` type, `no-cache` and
`nosniff`, a nested (percent-encoded) path resolving against the workspace root, a text file
refused as a type (`415`), a missing file, a missing `path` (`400`) and an unknown session all
answered without leaking anything, and the *policy* deciding outside the workspace — the default
reads everywhere, so the file the agent could read is the file the card can show, and blocking that
directory takes it away from both
(`the_session_file_endpoint_serves_the_image_read_image_looked_at`) and, since it serves *media* rather than
images alone, `the_file_endpoint_serves_media_by_type_and_honours_a_range` — the declared content type per
container, a single `Range` answered with `206` + `Content-Range` + exactly those bytes, a suffix range, the whole
file streamed when no range is asked, `416` past the end, a multi-range answered whole, and an SVG served as a
picture **under a CSP sandbox** (an SVG is a document that can carry script); and the **project tree**
the right panel's Files tab reads — `GET /api/sessions/{id}/tree` (one directory: visible
subdirectories first, then files, each alphabetically; hidden entries listed like any other; a directory loaded
a path at a time) and `GET /api/sessions/{id}/text` (one file, classified: text — truncated at the
viewer's cap and cut on a character boundary — an image, or a binary), with **every path confined
to the session's workspace** (`project.rs` refuses `..`, absolute paths and symlinks that resolve
outside it, and the handler answers in band) —
`the_project_endpoints_walk_a_session_workspace_and_stay_inside_it`, plus the module's own
`lists_directories_first_then_files_alphabetically`,
`refuses_every_path_that_leaves_the_workspace` and
`reads_text_and_reports_truncation_and_binary`.

**`harness-surface` (24)** — node ordering and `resolve`, `history` (the conversation as it
happened: every node the log holds, in order, with a shadowed span still present and the compaction
nodes themselves left out — `history_keeps_the_nodes_a_summary_shadowed`, including a prune keeping
the original text), metadata events staying off
the surface (including `UsageCommit` and `AssistantThinking`, which round-trips
through serde), summary shadowing a range in place and prune
replacing a single node, replay reproducing the same surface, lock release on failure,
reading the envelope/context window from the tail, the goal-event derivations
(metadata vs node, latest-per-goal, attributed messages), a legacy goal payload without
`origin` loading as `user` (and the origin round-tripping through serde), and the todo
write
(`TodoWrite` is log-only metadata that folds last-write-wins, is cleared by the `TurnStart`
after a cleanly finished turn, and **survives** an interrupted one — a stop, or a turn the
process never closed, which the next `TurnStart` continues). It also carries the **inbox fold**: `InboxSpliced` is a log event, not a row,
and folds into the two pending lists (next-turn, next-step) with insert/replace/remove/move
splices applied in sequence, an edit re-using its id without duplicating it, ids claimed
positionally out of the middle of a list, and the whole thing round-tripping through the log so
a replay rebuilds exactly the queue that was pending, and the **hold** a stop leaves is part of
that fold too — a held inbox claims nothing at either boundary, and it is still held after a replay
(`the_inbox_folds_splices_into_two_lists`, `the_inbox_round_trips_through_the_log`,
`a_held_inbox_claims_nothing_and_the_hold_survives_a_replay`).

**`harness-database` (35)** — the on-disk layout, workspace CRUD with newest-first
listing and path normalization (including creating the root on request and never without it),
`browse_directory` (a directory's visible subdirectories, an incomplete name completed from its
parent, a dot-prefixed prefix answered with the hidden matches, a file reported as existing but not
a directory, and a parent that is not a directory refused), session
CRUD/sort/rename/archive/delete (a delete removes the
file *and* the session's stored attachments, leaves its neighbours alone, and treats an id that is
already gone as "nothing to do"), and the **sort's determinism**: the listing is ordered by the file's
mtime and then by `created`, with the **id** as a final tiebreak, because two sessions written in the same
tick used to come back in whatever order the directory handed them out (measured: a "newest first" test
flaked under the whole suite's load, and the ordering test now also separates the two writes in time), fork copying
with re-sequenced events, the legacy `messages`-only migration, the directory listing (visible subdirectories only: files and hidden `.`-prefixed
directories are both left out, since neither is a workspace root someone means to pick),
the `models-settings.yml` round trip (load/save/upsert/remove), the
`path-restrictions.yml` round trip (a missing file is the empty default policy, and the
saved document is exactly that file under the database root), the
`system-prompt.yml` round trip (trimmed on save, a blank prompt or an explicit reset
deletes the file, and clearing twice is fine), and the **skills layout**
(`skills_persist_as_yaml_beside_markdown_documents`: a bundle and a flat document are read
back with their name/path/bundle flag, the enablement and the pending proposals are YAML
under the database root, and a proposal and the enablement both survive a reopen), and
  the **MCP declaration** (`mcp_servers_are_declared_in_one_yaml_file`: upsert/delete keep the
  order, a minimal hand-written entry gets every default — the 60s timeout, `enabled: true`, the
  reconnect ladder — and bridged attachments are content-addressed per session under
  `mcp-attachments/`, a repeated image being stored once).

**`harness-skills` (14)** — the capability itself: the frontmatter round trip (including
the scalar quoting that keeps a `:`-laden description intact), the name and description
rules (kebab-case, the 10–300 length, a missing description, a blank `whenToUse`), the
discovery of both layouts (bundle + flat, a stray `.txt` ignored, the inventory carrying
each document's body), a malformed document listed with its warning and refused for
enablement, the **global** enablement surviving a reopen, save/edit/rename (a rename
carrying the toggle) and delete, proposals staged → approved (with edits, `origin: agent`,
enabled) or rejected, the catalog block listing only enabled skills, the loader envelope
(`<skill_content>` + the bundle's base directory), the refusals (disabled, unknown, pending,
malformed), and both tools end to end through the one shared catalog (`skill` loading an
enabled skill and refusing everything else — including from a caller whose session the
deployment has never heard of, which is the point of a global library — and `skill_suggest`
validating, staging, and never granting the instructions).

**`harness-mcp` (32 + 17 integration)** — the MCP bridge. The unit tests cover the pieces: the
declaration rules (the transport aliases, each transport's required fields, the `serverName`
length/alphabet, a zero timeout, an inverted backoff, duplicate ids and namespaces), the naming
invariants (namespacing, sanitization, the 64-character ceiling with a deterministic 12-character
identity hash, and that two long names sharing a prefix do not collide), the result normalization
(text merged, resource links, an unknown block naming its type, an image stored and referenced or
refused for a vision-less route, a failed attachment reported inline, a broken base64 payload
surviving), and the runtime's view (an unusable declaration reported per entry, an invalid edit
refused before it is written, upsert/toggle/remove, the `500ms → 30s` backoff ladder). The
integration tests (`tests/bridge.rs`) run a **real fixture server** as a child process and a real
HTTP endpoint in-process: registration under the namespaced name across two listing pages,
schemas projected faithfully, the raw name travelling back on `tools/call`, an `isError` result
becoming a tool failure, a server asking the client for `roots/list` refused without breaking the
call, a live `tools/list_changed` re-registering the new tool, a crash failing the in-flight call
with the spec's sentence and then recovering, an unresponsive call hitting its deadline, a
duplicate listing refused with nothing registered, a server without the Tools capability refused,
a switched-off server never launched, the environment scrub and `${VAR}` expansion, a
`streamable-http` server reached over a socket (headers, the session id echoed back, an
SSE-encoded response, and a list change riding a response), an unreachable endpoint reported
rather than hung, a **broken schema** skipped while the server's good tools stay registered, a
call **cancelled** the moment the harness asks it to stop rather than at its deadline, and a
server that dies before saying anything **exhausting its reconnect budget** — at which point it
is given up on and its (never published) tools stay absent.

**`harness-metering` (31)** — the heuristic pricing primitives (chars/token, block and
role overhead, envelope and whole-context sums), cumulative usage across requests,
retry safety, restoring committed usage without anchoring, the Anchor-and-Delta
estimate (fresh response, growing context, shadow-price folds), the pressure
projection (fill, projected free space, clamping over budget), and the **Anchor-and-Delta pressure**
the reference implementation defines: a response's exact prompt tokens are the anchor,
the *signed* heuristic movement of the context since that response is the delta (a
shrink lowers it, so compaction is visible immediately), a provider count below the
heuristic anchor is not reused (the conservative guard), growth and shrinkage since the
anchor move the estimate by exactly the fold, the observed density still scales a
per-message price where a real-token budget meets it, and a resumed session re-anchors
its last committed usage so its first turn is not measured by the raw guess. It also covers the **throughput
tracker** behind the status bar's `tok/s` (a rate needs a window worth dividing by, the
window forgets old samples so a burst after a pause is not averaged away, the throttle
emits at most one measurement per interval, the provider's own count makes the finished
request exact, a round that streams nothing reports nothing and leaves the last reply's
number standing, and characters are priced per *count* — rounding each delta up would
charge a whole token per character).

**`harness-webfetch-tools` (45, plus 5 live checks of which 4 need network)** — the
`web_fetch` capability. The unit suite is mostly *policy*, because that is where the danger is:
the URL rules (absolute http/https, the deployment's length ceiling, no embedded credentials, and
the exact sentence each refusal produces); the address table against the spec's §3.1 — every
forbidden range, plus IPv4-mapped and NAT64 addresses whose *embedded* IPv4 is judged by the same
table, and a network-specific NAT64 prefix; the "one forbidden address refuses the whole host"
rule that defeats a public-then-private answer; the lexical nesting guard (a flat document, a
document with markup inside a `<script>` that must **not** count, a nesting bomb, unclosed piles,
and malformed input that must terminate); the sanitizer (`script`/`style`/`noscript`/`template`/
`iframe`/`object`/`embed` and everything invisible removed, a lookalike `display:
none-of-your-business` **not** removed); GFM conversion (ATX headings, hyphen bullets, fenced
code, pipe tables); the frame (head line, banner, the whole-string cap, the truncation footer,
multi-byte cuts, and the deliberate exception that the framing itself is never cut); content-type
classification and charset decoding (including an unknown charset being an error, not mojibake);
the fail-closed pinned resolver; the byte cap's per-chunk rule (a body exactly at the cap is not a
truncation, one byte over keeps the budget and no more); the table edges the spec calls out (a
`colspan` is not expanded — the quadratic-growth rule — while a cell's text survives its line break
and its pipe); and the redirect policy as a pure function (same-origin only, the
hop budget checked before the target is read, a `file:`/`ftp:`/credentialed target refused as a
policy refusal) plus the TLS-failure wording. The tool itself is driven end to end over a stub
transport:
the schema is one `url` and no tunables, a fetch is framed under the citation and the banner, a
404 is a *result*, every transport refusal becomes its sentence, a refused argument costs zero
network traffic, and the deadline is the deployment's. `tests/live.rs` adds the loopback/metadata
refusals (offline: an IP literal needs no DNS) and, behind `--ignored`, the checks that need the
real internet: a page fetched, sanitized and converted over TLS; a same-origin redirect followed
and cited where it landed; a cross-origin redirect refused with a usable sentence; and a 404
returned as a result.
**`harness-compaction` (28)** — the policy thresholds/retain budget, `cut_never_splits_a_tool_pair`,
that a large node is summarized rather than left behind a head too small to shrink (and that a newest
node which cannot fit the retain budget stays verbatim), that a **forced** pass keeps no tail at all
(the checkpoint replaces everything older than the newest node, while the automatic budget stays the
policy's fraction of the window),
Stage-1 pruning of oversized tool results, Stage-2 summarizing and committing with a
matching lock, folding a prior summary into the prompt, rejecting a non-shrinking
summary without leaking the lock, a summarizer failure not leaking the lock,
concurrent compaction reporting `Busy`, a **forced** pass that plans even under the
threshold (the provider-overflow recovery path: the provider's refusal, not the heuristic,
is the signal), a trigger that follows the **calibrated** provider count rather than the
raw heuristic, and Stage 1 pruning a tool result that is larger than the tail the
compaction must retain (a result that cannot be cut away — `balanced_cut` never splits a
tool pair — would otherwise leave the context over the trigger with nothing Stage 2 could
do).

**`harness-context` (21)** — prompt assembly (priority ordering, placeholder
interpolation, unknown placeholders left literal), the dynamic-snapshot projection
(emit on change, nothing when unchanged), the temporal step anchor (silent on the first
step, and returning the text it appended so the caller can surface the frame), and the
workspace-instruction facade: the baseline injected once (then a no-op while it stays
current), a touched nested directory's delta, and an unchanged file costing nothing.

**`harness-goals` (57)** — the state machine (create/edit/pause/resume/complete/clear,
invalid transitions, stale-revision CAS mutating nothing, arm/disarm; an **edit rewrites a
Paused or Blocked goal** as well as an Active one — the operator's modal edits the goal they
paused to fix, and editing is not a resume — while a Complete goal cannot be rewritten and a goal
a round is driving is refused), the round driver
(the **first round driving without consulting the monitor**, continue vs stop, malformed
decision, paused goal, `max_goal_rounds` bound, a monitor
`complete` becoming a bounded review round instead of closing the goal, a monitor
management verdict (`pause`) applying to an agent-created goal but being ignored on a
user-created one, and an
unconfirmed goal blocking as `unverified`), the workspace-grounded continuation and
review prompts, blocker
resistance (needs the identical blocker for the required consecutive rounds; a changed
reason resets it), the insertion-ordered registry and goal **origin** (`create` is the
agent's Active constructor, `create_paused` the user's), the user-priority helpers
(`has_active_user_goal`, `clear_agent_goals`), and the model-facing tools: a human
and an agent may both `create_goal`, a background caller may not, the agent may
`complete` any goal it drives but `pause`/`resume` only one it created, `create_goal`
refuses while an Active user goal exists, and the goal-scoping
guard still confines `get_goal`/`update_goal` to the goal being driven. The agent's goal
list is `get_goal` with **no** `goal_id`, and it returns exactly one goal — the earliest
Active one, or a sentence saying there is none — never Paused/Blocked/Complete work and
never another session's (`get_goal_without_an_id_lists_only_the_next_active_goal`,
`get_goal_without_an_id_is_scoped_to_the_callers_session`); reading a goal that is not Active
is refused with the no-argument call named
(`reading_or_completing_a_goal_that_is_not_active_points_at_the_active_goal`), and
`update_goal` on anything but the current goal answers with the goal to act on — the active
goal's id and objective, or the `get_goal` pointer when none is Active
(`update_goal_on_a_goal_that_is_not_the_current_one_names_the_active_goal`). `live_goals()`
excludes finished goals while `get_goals()` keeps them for the persistence diff; a
user-added goal is created Paused and only arms on `resume`; and the decision parser
tolerates fenced or chatty replies.

**`harness-agent-instructions` (25 + 1 doc-test)** — the project-root walk (markers,
broad-to-specific chain, the file above the root ignored), the user-global scope and
its `~/` display, base-before-local ordering, whitespace-trimmed SHA-1 sibling dedup
(and content-change detection), empty/oversized files, the `baselineIdentity`;
rendering: framing, `</system-reminder>` escaping, the accounting header, dropping
broader files whole before truncating the most specific one, UTF-8-boundary-safe
truncation, the whole message staying inside the budget, and the set/replace/remove
frames; and the reconciler: a `set` for a newly discovered nested file, `replace`/
`remove` for a changed/deleted one, same-named files in different directories keeping
separate scope keys, relative touches resolving against the cwd, and no message at all
when nothing changed.

**`harness-todo-tools` (14)** — the `todo_write` contract: the parameter schema and the
status vocabulary, argument validation (missing/blank/duplicate content, unknown status,
and the strict deployment flag rejecting a second `in_progress`), the logged-list
invariants (trimmed, non-empty, no duplicates, at most one in progress, and an empty
list allowed so a plan can be cleared), the model-facing summary line, and the tool
handler resolving its owning session (an unowned caller, a schema error, and each
validation failure mapped to its error code).

**`harness-user-question` (25)** — the `ask_user_question` contract: the parameter
schema and the model-facing description, argument validation (an empty batch as
`EMPTY_QUESTIONS`, missing/blank ids and questions, duplicate ids and option labels,
wrongly-typed fields, unknown fields ignored, and `intent` validation — an `approve`
label naming none of the options, and a `plan-review` without `detail`, both
`BAD_INTENT`), the answer side (normalizing a submitted batch to one answer per question
in order, an omitted question recorded as skipped, unknown ids/duplicate answers/unknown
labels/too many labels for a single-select as `BAD_ANSWERS`, and a multi-select keeping
its chips plus the custom note), the compact `{"answers":[…]}`
serialization, and the tool handler (the returned JSON, a delegated caller failing with
`DELEGATED_CALLER` *before* anything reaches the user, no live session as
`CALLER_NOT_LIVE`, an asker refusal, a queued error outcome, and a dropped answer channel
reading as `ASK_CANCELLED`).

**`harness-sandbox`** — the **path policy**: the two shapes (an empty
policy reads outside, one blocked path *subtracts* — it does not flip outside reads to
allow-list mode — and only the flag or a block of `/` is allow-list mode; the two answer
identically, because a block of `/` is not a block of every path), the
effective read roots (system base always — including `/run`, without which a symlinked
`/etc/resolv.conf` is unreadable and a working network looks like "no internet" — `/` while
unrestricted, blocks removing system/default grants, allowed paths re-including), the
**listing tier** (`effective_list_roots` appearing only with a block, kept empty in allow-list
mode, and the ordering that makes it safe: a block is checked *before* the general read grant,
while an explicit `allow_read` re-include is checked *before* the block), the **write roots**
(`effective_write_roots`: `/run` and `/var/run` and nothing else outside the workspace,
enumerated *around* a block aimed inside them rather than granted wholesale, and never
withdrawn by a block of `/`), the resolution every root is granted by (`granted_path`: a
Landlock rule is a rule on an inode, so `/var/run` is `/run` and `/bin` is `/usr/bin` — a
second name for the same tree would escape the block arithmetic, which compares paths as
text), `validate` rejecting a blocked path
inside an allowed one, lexical `..` normalization, `check_path` confining a write and
an allow-list read, a directory that merely contains a block staying readable while the block
itself does not, and the symlink resolution that stops a workspace symlink smuggling
a write out. The Landlock builder test builds a real ruleset for a real workspace, both tiers
included, and `a_device_node_is_a_writable_root_not_just_a_regular_file` pins the writable
tier's node kind — a character device is neither a directory nor a regular file, which is how
every bound device node (`/dev/kvm`, a GPU render node) came to be granted nothing at all.

**`harness-display` (57)** — the session's screen with no external display dependency
(`specs/harness-display.md`): the framebuffer and its `PixelFormat`, the damage-merged `Source` a
viewer reads, the RFB handshake/encodings (`rfb_protocol.rs`: version negotiation, `SetPixelFormat`
at 16/24/32 bpp, `SetEncodings`, incremental and full updates, Raw and ZRLE against a reference
inflater, `DesktopSize`, unknown messages closing cleanly), and the X server itself — `xserver_boot`
(our own server answers `xdpyinfo` with the geometry, TrueColor masks, depth 24 and RANDR; the cookie
file **we** write admits the session's client and refuses one without it; the font catalogue answers
`xlsfonts`/`xlsfonts -l`; XKB is advertised well enough for `xdotool`; and a client started with a
**cleared environment** is served — S6's claim), `xserver_draw` (pixmaps, per-drawable clipping,
`GetImage`, and a moved window keeping what was drawn in it), `xserver_input` (a viewer's pointer and
keyboard through the core, `xdotool`/XTEST from inside the session, and the key that has to propagate
up from a **non-selecting child window** — the vendored-core bug in
`third_party/yserver/PATCHES.md`), `xserver_clients` (`xlogo`/`xeyes`), `xserver_gtk`
(`gnome-calculator` really renders — the acceptance that started this work) and `xserver_gl`
(software GLX and EGL present into the session's frame through `llvmpipe`). The unit tests are the
drawing primitives, arc/point semantics, the font catalogue's `fonts.dir`/`fonts.alias` parsing, the
Xau writer, the keymap and the ZRLE encoder.

**`harness-vm-network` `tap`** — the shared way a non-QEMU peer joins the machines' network: `create`
(a tap in the namespace this process is in), `configure` (MAC, address, netmask, default route, up),
and the `SCM_RIGHTS` passing a namespace's owner hands its tap back with. Three unit tests here —
every malformed address/MAC/prefix refused **before** a socket is opened, a descriptor crossing a socket
pair and arriving owned (compared by device and inode), and a descriptor made inheritable — plus the
**live** coverage that matters most: `harness-bash-tools`' `tests/vm_network.rs` runs the real wrapper,
which now uses this module's `send_fd`/`recv_fd`, creates a real tap and attaches it to a real hub.

**`harness-docker-containers` integration (18)** — the **real runtime**, run for real: the helper binary
(the one Cargo builds for the crate), a manager driven by `ProcessRuntime`, and a tiny rootfs assembled
from the host's own shell, loader and libc, unpacked through the store's own unpacker. `the_helper_runs
_the_process_in_its_own_namespaces_with_root_inside` is the one that matters: a script inside the
container reads `/proc/self/status` and finds `Uid: 0` (root inside, the operator outside), reads
`/proc/sys/kernel/hostname` and finds its own name, reads `/proc/1/status` and finds itself (PID 1 of its
namespace), reads the image's `/etc/motd`, writes `/written`, reads it back — and afterwards the write is
in the container's **overlay upper** while the image's tree is byte-identical, and the container is gone.
`the_exit_status_is_the_programs_own` proves the container's own code crosses (7), and that SIGTERM and
SIGKILL are recorded as 143 and 137. `a_volume_is_writable_from_inside_and_is_the_operators_own_file
_outside` is requirement 9 end to end: the file the container writes into a volume is the operator's own
on the host and the volume outlives the container. `an_image_that_asks_for_another_user_is_refused_with
_a_sentence` pins the one-uid limitation (a manager with `--container-uid-range 0`: 125, with the sentence,
and the program never ran).
`the_unpacked_tree_the_helper_mounts_is_the_one_the_store_built` ties the helper to the store's tree and
its reuse. `a_containers_changes_are_its_upper_against_the_images_tree` is `docker diff`'s own answer: a
container that adds a file, changes one and deletes one reports exactly `A`, `C` and `D` for them, a
container that changed **nothing** reports **nothing** (the helper's `/proc`, `/dev` and `/sys` mount
targets and the `/etc` that holds the deployment's own `resolv.conf`/`hostname`/`hosts` land in the upper
too, so a literal walk of it would call the harness's own work the container's changes), and the three
kinds are the numbers the API writes — 1, 0, 2 — which the client prints as `A`, `C` and `D`. `a_container_joins_the_workspaces_network_as_a_peer` is the network one: a **real
`NetworkHub`**, the manager driven through the `ContainerNetwork` trait, a container whose plan carries
the leased address — and from inside it, `tap0` in `/proc/net/dev`, a default route in `/proc/net/route`,
and **`ping` answered by the relay** for the gateway, an address nothing else on this host knows. An
answer there is proof the container is a peer rather than a NAT. `a_container_of_another_workspace_is
_out_of_reach` is the isolation: a container of one workspace reaches its own gateway and **cannot**
reach a container of another, by address or by name, while that other container keeps running. These are the tests §3.4 insisted on: they need a host that allows an unprivileged user
namespace, and where it does not they fail with the helper's own sentence (the 24.04 AppArmor profile)
rather than hanging.

**The image table in the workspace dialog** — the operator asked for the allow list to be a **table of
the images already stored**, ticked or unticked, in a scrollable tab of its own, rather than a box of
rules. The dialog's third tab lists `GET /api/container-images` (the new route, backed by an
`ImageStore` the hub now owns at `<db>/container-images` — the first piece of the container feature the
running harness holds), one row per image with a checkbox, the name and tags, the digest, the size and
the platform. A tick sends that image's **digest** as the rule (immutable, and what "this image" means);
a rule a checkbox cannot express — a tag or a repository wildcard the workspace carries — is kept as a
row of its own so saving the table never drops what the operator wrote elsewhere; nothing is sent when
the ticks did not change. Tests: frontend `tests/WorkspaceSettingsModal.test.jsx` —
`offers the container switches, and the stored images as a table once containers are on` (the table has
one row per stored image, the count tracks the ticks, a tick sends `{rule: <digest>, digest}`, and the
Images tab explains itself while containers are off) and `keeps a rule the table cannot express, and
sends nothing when the ticks did not change`; `harness-httpd`
`the_api_lists_the_image_catalogue_the_workspace_dialog_offers` (an image seeded in the store answers
with its digest, tags, name and platform, and a harness with no store answers an empty list), and
`the_workspace_api_writes_the_container_switch_and_its_allow_list` now asserts the **second switch**
round-trips — which is what caught it **not** doing so: the route had been left passing `None` for
`image_admin` by the mechanical pass that grew `configure_workspace`'s argument list, and the compiler's
`unused variable` warning was the only other sign.

**The image-administrator workspace** — the operator asked for the spec to say that **one or more**
workspaces may manage the harness's images, and for the backend to accomplish it. The spec's requirement
14, §6.3's door table, §7.4's subsection and §8.4's tool list now carry it, including *why* a
per-workspace switch is the mechanism ("each workspace carries its own answer, so the deployment cannot
disagree with itself, there is no 'the administrator' to hand over"). Backend: `Action::ListStore` (the
unfiltered view is the administrator's; refused otherwise with a sentence naming the switch), the
socket's image list unfiltered for an administrator, and a **second tool set** —
`image_list`/`image_pull`/`image_remove`/`image_build` — which is a *separate function* the deployment
registers only for such a workspace, so an ordinary container workspace has no store-facing tool at all
rather than one that exists to refuse. Tests: `harness-docker-admin` policy
`one_or_more_workspaces_may_be_image_administrators` (two administrators both allowed, an ordinary
workspace refused, and **none** of them made an unallowed image runnable) and
`only_an_image_administrator_may_pull_push_build_or_remove_images`; `harness-docker-tools`
`only_an_image_administrator_gets_the_store_facing_tools` (the ordinary nine carry no store-facing tool;
the administrator's four list the whole store and really remove an image; the **same** set registered
against an ordinary workspace is refused by the policy). One fixture defect fixed on the way: the admin
tests' fake runtime exited the instant it started, so the API's own wait task flipped a container to
`exited` between two requests — a race in the fixture, not the product.

**The workspace dialog's container controls, and the second switch** — the operator's ask ("the modal
dialog where we can enable/disable docker access for an workspace, and allow/disallow image usage", plus
"only containers with opt docker image admin enabled can manage the global images") reached the API and
the GUI in this round. Backend: `Workspace.image_admin` (off by default, independent of `containers`),
the policy allowing `pull`/`push`/`build`/**remove an image** on the workspace surface only when it is
on — each refusal a sentence naming the switch — the store-facing verbs themselves (`POST /images/create`
runs the registry client in the request; `DELETE /images/{name}` unlinks the document and collects the
blobs no other image names; `push`/`build` answer 501 with a sentence), and `allowed_images` serialized
even when empty, because an empty list *is* the answer. Tests: `harness-docker-admin` policy
`only_an_image_administrator_may_pull_push_build_or_remove_images` (an administrator still needs an
**allowed** image to run one, and the admin surface needs neither switch); `tests/socket.rs`
`only_an_image_administrator_may_reach_the_store` (a non-administrator refused before any network work;
an administrator's pull *attempted* — a registry that is not listening answers, which is the proof it
passed the policy — its `DELETE` really removing the image and reclaiming the layers, and `build`/`push`
answering 501 rather than 403); `harness-docker-tools`
`the_agents_tools_never_reach_the_store_even_for_an_image_administrator` (the agent has no store-facing
tool, whatever the switch says, because an agent that could widen or empty the store would have authority
the operator never gave it); `harness-httpd`
`the_workspace_api_writes_the_container_switch_and_its_allow_list` (the list round-trips; an empty rule
and a half-written digest are refused with sentences **and nothing is written**; an empty list clears it
without turning the feature off); and frontend `tests/WorkspaceSettingsModal.test.jsx` — the switches and
the list appear **only once containers are on**, blank lines are not rules, and a rule already there
keeps the digest it was recorded with.

**`harness-docker-tools` (8)** — the agent's tools, called in process and judged by the same policy the
workspace's Docker socket uses. `the_tool_set_is_the_one_the_spec_names_and_every_tool_says_what_it_is_for`
pins the nine names, that each has a description a model can act on and a schema. The rest are the
behaviours that matter: **a workspace that has not opted in is refused by every tool** (all eight that
take no special setup, each with the switch's sentence); an allowed image can be run *through the tools* —
`container_images` filtered to it, `container_create` (stopped, with its id and name), `container_start`,
`container_list` showing it running, `container_logs` saying a silent container has written nothing,
`container_status`, `container_stop`, `container_remove`, and `container_status` afterwards answering
*no container*; an image the workspace is **not** allowed is refused with the operators' sentence and
does not even appear in the listing, while an image that is not in the store gets the *pull it first*
sentence instead; `container_exec` says it is not implemented rather than pretending; and a host path
masquerading as a volume is refused by name.

**The container feature's workspace attributes** — `containers: bool` and
`allowed_images: [{rule, digest?}]` on the workspace document, both `#[serde(default)]`: the test ages a
document through its own parsed YAML (removing the two keys rather than filtering lines, because
`allowed_images` is a sequence and dropping its `- rule:` lines leaves `digest:` orphans — the mistake
the first version made) and asserts it reads as **off with nothing allowed**. `DOCKER_HOST` has its own
rule and its own test: it is set by the harness alone (an operator's ambient one is stripped from every
command), it names the path **inside** the sandbox because that is where the socket is bound, it is set
at most once whatever else put it there, and with no socket for the session it is *removed* rather than
left as it was — a workspace whose switch is off has no door, and an inherited value would be a lie
about one.

**The sandbox's socket grant** — `harness-sandbox`'s `SandboxProfile::with_socket_grant(host, inside)`
and the wrapper's `--bind-socket`, which is how the container API's door reaches a command: the fresh
`/run` that keeps a command out of the host's control sockets now has a path for a socket the *harness*
serves, named by the caller because `DOCKER_HOST` has to name it. One live test runs the real wrapper
with the grant: the socket is present at its inside path as a socket, the host's
`/run/dbus/system_bus_socket` is still **hidden**, and `curl --unix-socket` reaches a server the test
runs (which answers `OK`, so the connection is real and not a placeholder); a socket the harness is not
serving is a **note** in the log rather than a refused command. The scratch path is canonicalized first,
because a unix socket's path is capped at `SUN_LEN` and the unresolved one was longer than that —
which is what the test said when it failed the first time.

**The container admin port, and the tools reaching the model** — the last wiring slice of Option A, and
the one the operator's *"I have an open ai compatible service running at localhost 1919 — you can use it
to validate everything in a real scenario"* was for. Three halves. **The port**: `--docker-port` /
`RDH_DOCKER_PORT` (off by default, never the front-end API's own port — naming that is refused at
resolution with a sentence that says why) makes the deployment mint a **client pair** into
`<db>/docker-admin` from the CA its own server certificate was signed by (an existing pair is kept, and
the CA's private key is never copied there), start a second mutual-TLS listener **before** the workspace
sockets, and describe itself through `GET /api/container-admin` — the port, the paths, the
`docker context create …` line — while `GET /api/workspaces/{id}/container-socket` describes the other
half (the socket and the `DOCKER_HOST` a sandboxed command uses). **The tools**: `add_container_tools()`
registers the nine and the four in the deployment-wide registry, and the per-workspace filter gained
`containers` and `image_admin`, so the list the model is offered on each turn is the workspace's own —
the same shape the machines' `vm` switch has used since they existed. **The proof**: a real `docker` CLI
pulled `alpine:3.20` through the admin port (3.6 MB into `<db>/container-images`), then ran, logged,
stopped and removed a rootless container through the workspace's unix socket, and a real agent session on
the local OpenAI-compatible service called `container_list` → `container_create` → `container_start` →
`container_logs` and reported the container's own line. That run found **eight** defects no fixture had:
the workspace socket overflowing `SUN_LEN` under an ordinary database directory (now keyed by
`sha256(workspace)[..12]`), the shutdown sweep destroying running containers without signalling them
(it passed a directory *name* where a workspace **id** was expected, so the key was hashed twice), a
create body's explicit `null`s refused by serde, a bare command name never found (`execve` does not
search `PATH`; Docker's runtime does), `docker logs` unable to read our unframed stream
(`unrecognized stream: 104`), a real client's `/v1.54/…` version prefix (answered with `API-Version` on
`/_ping` and the same route table nested under `/v1.43`), a digest read as the repository `sha256`
(`resolve_selector`), and `alpine:3.20` not being the image `docker.io/library/alpine:3.20` the pull had
recorded. Each has the test that would have caught it, in the crates' own suites and in
`harness-docker-admin/tests/socket.rs`.

**The dialog's switches and the client's option names are checked against each other** — the workspace
settings dialog builds a **client-shaped** object and the panel hands it straight to
`configureWorkspace`, which reads camelCase names and builds the wire body itself. The
image-administrator switch was written there as `image_admin`, so the operator ticked it, saved, and the
backend never heard about it (*"i check it, save and when I open again it is unchecked"*) — while **both**
existing tests passed, because the dialog's asserted what `onSubmit` was handed and the API's PATCHed the
wire shape directly: each half was checked against its own spelling and the join by nothing. The
regression test drives the dialog through the **real `HarnessClient`** and asserts the PATCH body, where
the two halves meet, and is red on the old code. Reproduced and re-verified live
(`temp/image_admin_probe.py`, real Chromium over the served bundle: the PATCH body before the fix was
`{"name":"iaprobe","desktop":false,"containers":true}`, after it carries `"image_admin":true`, and the
checkbox reads checked on reopen and after a reload).

**A real image's configuration, and the `null`s in it** — `ubuntu:22.04` says `"Entrypoint": null` (the
image has none), and that `null` was refused as *"the image configuration is not valid JSON: invalid type:
null, expected a sequence at line 1 column 442"* — the operator's `image_pull` error. It is the same
dialect fact the `docker` client's create body has sent all along (`"Env":null`, `"Binds":null`), so it now
has one implementation, `harness-docker-images::json::null_default`, used by the image configuration
(`Env`, `Entrypoint`, `Cmd`, `ExposedPorts`, `Labels`) and by the admin API's create body instead of a
second copy. Fields the format *requires* (a manifest's `layers`, a descriptor's `digest`) stay strict, so
a malformed manifest is still a refusal. Tests: the unit test built from Ubuntu's real configuration, the
helper's own three-spellings test, and `internal_libs/harness-docker-images/tests/live.rs` — an
`#[ignore]`d **live pull** of `ubuntu:22.04` from Docker Hub, which is red on the old parser with the
operator's exact sentence and is why the crate's fixture-based tests could not see it.

**Running the harness serves the container admin port** — `make run` passes `--docker-port` beside
`--port` (`DOCKER_PORT`, which defers to the harness's own `RDH_DOCKER_PORT`; `0` serves none), and
`scripts/system-test.sh` starts the harness with `SYSTEM_TEST_DOCKER_PORT` and verifies the door rather
than assuming it: the client pair the **deployment** minted (`<db>/docker-admin`) is the only way `GET
/_ping` answers, a client with no certificate fails the handshake, and the harness's own API reports the
port and the `docker context create` line. Tests: the system test itself (`make system-test`, run green);
the same-port refusal is the config's (`--docker-port 8383` against `--port 8383` is a resolution error
with a sentence, pinned by `harness-config`'s own test).

**A tab and its controls exist only where the workspace has the grant** — the operator's three rules:
the **Containers tab is not offered at all** when the session's workspace has the feature off
(`HarnessClient::containersEnabledForSession`, reading the workspace record the sidebar already holds — a
tab whose every action would be refused is worse than no tab); the Images half's **pull box and Remove
button appear only for an image administrator**, with a sentence naming the switch instead; and an image
the workspace may **not run** is listed but dimmed, struck through, unselectable and marked *"not allowed
in this workspace"* — the store is the deployment's, the allow list is the workspace's. All three answers
come from the backend with the listing (`image_admin` and the resolved `allowed_images`), so the tab
cannot disagree with the policy. Tests: `frontend/tests/Containers.test.jsx` (12, including the client's
own `containersEnabledForSession`/`getContainerWorkspace` — the first version of the former read
`session.workspace` where the state names it `workspaceId`, which hid the tab everywhere and was found by
the live probe) and `tests/Files.test.jsx` (the tab list with the feature on and off). Verified live in a
real Chromium (`temp/containers_grants_probe.py`): the containers-off workspace shows three tabs; a
non-administrator's list has no pull box and no Remove button and the reason is on screen; three of four
stored images render dimmed and strike-through and a forced click selects none; the same workspace made an
administrator shows both controls, with Remove disabled until an *allowed* image is selected.

**`exec` — running a command inside a running container** — the agent's `container_exec`, `docker exec`,
`docker exec -it` and `-e`, over one mechanism: `setns` into the container's namespaces. The three
findings worth writing down are in the live tests' own words: the PID namespace to join is
**`pid_for_children`** (`unshare(CLONE_NEWPID)` applies to children, so the recorded process is still in
the host's), **joining a mount namespace does not move the caller's root** (so `/proc/<pid>/root` +
`chroot` is what makes the container's filesystem the one the command sees — measured, with `/proc/1`
answering `systemd` before the fix), and **a container is not running the moment its process exists** (the
helper's `<bundle>/started` byte is what `Runtime::spawn` waits for, so no join can race the mount and
pivot). The CLI upgrades the connection for *every* exec, so a start streams on the upgrade — framed
without a terminal, raw pty with one; `-t` allocates a pty inside the container and a `resize` reaches it
through a size file plus `SIGWINCH`; `env` pairs are applied over the container's own environment; and
`--rm` (`remove: true`, `AutoRemove`) removes the container where its exit is recorded, keeping its
volumes. Tests: `harness-docker-containers/tests/container_exec.rs` (13 live — the namespace probes, the
shared overlay, env, the pty and `--rm`), `harness-docker-admin/tests/socket.rs`
`the_docker_api_runs_exec_through_its_two_step_handshake` (the API's shape, without a kernel), and
`harness-docker-tools` (8). Verified live with the real `docker` CLI (`exec`, `exec -e`, `exec -it`
through a pty, `run --rm`) and with an agent session's tool calls.

**The registries settings surface** — a private registry needs a token, and the harness's rule for a
secret is a `${VAR}` reference to a variable of its own process, so the file holds
`password: ${GHCR_TOKEN}`, a pull expands it, and the settings page is handed the **reference** back
rather than the value. `harness-docker-images::registries` owns the document beside the catalogue it
belongs to, matched by the host the requests actually go to (so `docker.io` is
`registry-1.docker.io`), written by rename, and read **per pull** — an entry edited in the modal is in
force for the next pull rather than the next restart — with a file that cannot be read a line in the log
rather than a failed pull. `harness_database::interpolate` is reused for the expansion, which is the
dependency the spec's own crate table already listed. Tests: `harness-docker-images`
`a_registry_list_round_trips_and_matches_by_host` and
`a_var_reference_is_expanded_from_the_harness_process_not_written_down`; `harness-httpd`
`the_settings_api_writes_the_registry_list_without_the_secret`; frontend `tests/Registries.test.jsx`.

**The notebook's Containers tab** — the tab beside *Virtual machines*, as two lists of its own. The
backend routes are all judged as the **workspace** surface with the session's workspace — the same
`decide` the socket and the agent's tools use — so a switch that is off is answered with the switch's
sentence, a pull or a removal without **image administration** is refused in a sentence naming it, and
the operator's deployment-wide door stays the admin port. There is no create route on purpose: a
container is created by the agent's tool or by a `docker` command in the sandbox, both through the same
manager. The panel polls while it is on screen (a container the agent started has to appear without a reload);
its **list is the only thing that scrolls**, with the toolbar of icon actions **outside** it acting on the
**selected** row (Stop and Remove are the operator's ask, Logs and Refresh sit beside them), the log opens
under the selected row, and the Images half has a pull box plus Remove for the selected image. The shape is
measured live in a real Chromium with **forty** containers (`temp/containers_tab_probe.py`): the body
reports `clientHeight 629 / scrollHeight 1900` with `overflow-y: auto`, the toolbar is outside the body and
its rect is identical after the list is scrolled to its end, and Stop/Remove are disabled until a row is
selected. Tests: `harness-httpd`
`the_notebook_lists_stops_removes_and_logs_one_workspaces_containers` (the listing's fields — including
the workspace-network address and the session label — the log, stop, remove, and the four refusals) and
`the_notebook_pulls_and_removes_images_only_for_an_image_administrator` (refused with the switch's
sentence while the image stays, then really removed once the switch is on); frontend
`tests/Containers.test.jsx` (6) and the notebook's tab-count assertion in `tests/Files.test.jsx`.

**`harness-docker-admin` (13 + 25 live)** — the Docker API's two surfaces and the one policy behind them.
The policy's own tests are the spec's §6.3 table written out: the admin surface may do everything the API
implements (and an endpoint it does not is refused **by name**, never silently); a workspace may read, run
and manage its own containers of allowed images, `exec` and `attach` included; it may not pull, push or build, and each
sentence says what to do instead; **the same switch governs the other three doors onto the store** —
`POST /images/load`, `GET /images/search` and `POST /images/prune` are the store's too, refused with the
image-administrator sentence on a workspace's socket and allowed through on the operator's; a field that
escapes (`HostConfig.Privileged`) is refused **before the
image is even looked at**; an image not on the allow list is refused naming it; a workspace with the
switch off is refused everything with one sentence; a socket with no workspace behind it is a wiring
mistake and says so; and a resolution that grants nothing grants nothing. The **live** tests speak raw
HTTP/1.1 over a real unix socket served by the real router: `_ping` and `version` (both API versions,
because the client decides on both), the filtered image list, create/start/`ps`/`inspect`/`logs`/`rm -f`,
the privileged and host-bind refusals in the `{"message": …}` shape the CLI prints, a 501 for an endpoint
we do not serve, a container of another workspace **not found** rather than forbidden, the switch-off
sentence, and a client that names another workspace through the socket being ignored because the socket
*is* the workspace. **`attach`** is tested in both of its shapes: a client that does not upgrade reads
what the container has said so far, framed the way it reads it (stdout is stream 1, then the payload),
and asking for neither stream gets nothing; the two things this runtime cannot do are sentences rather
than hangs (writing to the container's **stdin**, refused naming `docker exec -i` as the way to send
input, and a **stream without the upgrade**, refused naming `Upgrade: tcp`); and the streaming test
performs the hijack the Docker client performs — `101`, the raw-stream content type, nothing sent while
the container has not started (which is what makes the attach-before-start order work), the bytes the
container writes arriving framed as stdout, and the stream **ending when the container does**. `stats` and `events` are tested over the real socket too. The **stats stream** (`?stream=true`, the CLI's
own default) is read as a stream: the first sample arrives at once, a second one follows a second later,
and each carries `precpu_stats` — the sample before it — which is what a client divides to show a rate,
while `one-shot=true` is exactly one sample. The **event stream** applies its filters: a stream asked for
`event=start` of the container named `web` carries that container's start and **not** its create, and the
live CLI run showed the same shape (`--filter event=start --filter container=web2` printed
`start web2` and nothing of another container). `--since` in the past is a **sentence** — the harness keeps
no event history, and an empty stream would look like a quiet deployment — an unknown filter key is refused
by name, and `--until` in the past is a stream that ends at once (the terminal chunk of the chunked answer,
which is how a test can assert a live stream's ending). The follow test also pins a bug the **real CLI** found: `docker run --rm` delivered **no output at all**,
because both followers reopened the log every poll and `--rm` deletes the bundle when the container ends —
the test now writes a second line, removes the bundle as `--rm` does, and asserts the bytes still arrive
from the **held** descriptor before the stream ends. The same
probe through the real CLI fixed two client-compatibility bugs and one silent `-f`: a **wait placed before
the start** is acknowledged at once (the response head goes out before the status is known, which is what
the client synchronises on) and then answers the run's own exit code from the record and the event bus —
never a second `waitpid`, which would take the status from the reaper — with `condition=not-running`
answering a created container immediately; and **`docker logs -f`** follows the container's log as a
streaming body (the backlog, then what it writes next, ending when it does), with `tail=1` proven to start
from the end of what is already there. Four API-shape bugs came out of that live surface and not out of the unit tests: `?force=1`
(the client writes `1`, axum's `bool` parser wants `true`); a create with no image answering 403 where
a 400 is right; and **`load`, `search` and `prune` answering a bare `405` with no body** — the
`/images/{name}` removal route shadowed them, so the `docker` CLI printed its own *"check if the server
supports the requested API version"* instead of our sentence (measured with `curl` and the real client);
they are named routes now, still judged by the store's switch, and the live test pins a 403 for an
ordinary workspace and a 501-with-a-sentence for an image administrator; **`docker save` sends
`GET /images/get?names=…`**, which the same removal route shadowed too (the fourth of that class), so it
has a route of its own — and `an_image_archive_is_loaded_through_the_socket_and_exported_again` drives
the whole door: an archive posted to `/images/load` answering *"Loaded image: …"*, the image listed, the
same layer bytes coming back out, `GET /images/get?names=a,b` answering one archive with **two**
`manifest.json` entries, an ordinary workspace refused the load (403, the switch's sentence) but allowed
to export an image on its allow list (and refused one it may not run); `docker tag` writing a second name
(the store's own `add_ref`) and `docker commit` turning a created container into a tagged image, both
refused for an ordinary workspace with the store's sentence; `every_change_is_announced_on_the_bus` (the four verbs in order, each event named and
stamped, and a late subscriber seeing nothing — the bus is live) and `the_event_stream_announces_what_happens_to_a_container`
(the stream read while a container is created and started, over the real socket, and a filter refused by
name); **the archive door** (`the_container_archive_head_get_and_put_work_over_the_workspace_socket`, over the
real socket): `HEAD` answers the base64 `X-Docker-Container-Path-Stat` the Docker client reads (name,
size), `GET` answers a tar whose single entry is named by the basename with the container's bytes, `PUT`
unpacks an uploaded tar into the container's root **and nowhere else**, and a `?path=/../../etc/passwd`
query is a 404 that leaks nothing of the host's; **a published port** (`a_published_port_is_a_workspace_reservation_the_client_can_read_back`, over the
real socket with the production network in the fixture): the body `docker run -p 8080:80` sends creates
the container, `docker port` reports `80/tcp -> <gateway>:8080`, `docker ps` carries PrivatePort 80 /
PublicPort 8080 / Type tcp, `inspect` shows `Config.ExposedPorts` and `NetworkSettings.Ports`, a second
container asking for 8080 is refused (409) naming `ctr-web`, stopping the holder frees the number for the
same create, `--expose` alone publishes nothing while `-P` publishes the declared port at its own number,
and a **host IP** and a **UDP** mapping are each a 403 whose sentence says why; **the prunes** (`the_prune_doors_delete_what_nothing_needs_and_keep_what_a_workspace_was_promised`): the
default image prune leaves a tagged image alone and answers `ImagesDeleted: []`, an unhonoured filter
(`until`) is refused by name, `-a` deletes an unreferenced unpromised image with its tag reported as
untagged and its layer collected while the workspace's own (referenced **and** allow-listed) image stays,
`container prune` removes stopped containers and never a running one, `volume prune` removes a volume no
container mounts, `build prune`/`networks prune` answer the client's empty shapes, and a workspace without
the image-administrator switch is refused the store's prune; and **the port refusal**
(`publishing_a_port_is_refused_rather_than_silently_dropped`) — the exact body `docker run -p 8080:80`
sends is a 403 whose sentence says a container is reached inside its workspace's network and no host port
is bound, `--expose` alone is the same answer, and a create asking for neither is untouched. `stats` (one sample from the container's **own cgroup v2** — the runtime double is pointed at this
test process, whose cgroup is a real one, so memory, CPU time and the process count are real readings; and
a created container refuses with a sentence rather than reporting zeros); the volume verbs (a create whose
mountpoint is the workspace's own directory, the listing, inspect,
the refusals — another driver, labels, filters, a name that would be a path — a generated name, and a
remove that then 404s); `docker diff` over **Docker's own path** — `GET /containers/{id}/changes`, the
one the CLI asks for, which a handler routed at `/diff` could never be reached through — answering `[]`
for a fresh container and `docker port` the empty truth for a container that published nothing, with an
unknown id a 404; and
`the_metadata_verbs_answer_from_the_store_and_from_the_process_table` — `docker history` on an image whose
configuration records none (one entry per layer, the layer's real size, the tags on the newest entry), a
workspace refused the history of an image it may not run, `docker info`'s counts and driver, and
`docker top`: a not-yet-running container a 404, a started one a table whose eight columns hold the
process, a custom `ps_args` refused, and an unknown container a 404. The **mutual-TLS** tests
(`tests/admin_tls.rs`, 2) mint real certificates with
`harness-tls` and connect as real TLS clients: the operator's certificate gets `GET /_ping` → `OK`;
**no** certificate fails at the handshake, so no request is ever parsed; a certificate from **another**
CA fails the same way; and the admin port refuses a request that does not say which workspace a container
is for, naming the header (a 400, because the client can fix it).

**`harness-docker-network` (3)** — the containers' place on the machines' network, and the reason it is
thin: the network already exists. `a_container_is_leased_an_address_of_its_own_and_answers_to_ctr_its
_name` reserves two addresses, attaches a tap, and reads the hub's own directory: the container's
workspace resolves `ctr-web`, another workspace resolves nothing (the hub's `per-workspace` rule, which
the reservation's workspace is what selects), the bare name is not a container's, and `vm-web` still
means a machine. `a_reservation_is_given_back_once_and_releasing_twice_is_not_an_error` is what the
sweeps rely on, and `a_tap_for_a_reservation_that_is_not_outstanding_is_refused_with_a_sentence` is the
refusal for a tap that arrives for nothing.

**`harness-docker-containers` (54)** — the container lifecycle's privilege-free halves: the OCI
document a container runs under, and the root filesystem built from an image's layers. The spec: the
image's entrypoint and command when nothing overrides them, `--entrypoint` replacing only the
entrypoint, the command replacing only the command, the environment merged with the caller's values
winning and each name once (a pair with no `=` dropped rather than forwarded), the workdir/user/hostname
falling back to the image and then to `/` and root, the network namespace named **by path** (and "no
network" being a namespace of its own, never the host's), a volume becoming a bind mount whose source is
derived from the workspace, the mounts a container needs (with the resolver mounted read-only and
ours), the limits from the caller (memory, and a cgroup-v2 `cpu.max` pair) and absent when they asked
for none, a user that is a *name* kept for the runtime to look up, and the effective configuration a
listing shows without running anything. The rootfs, against synthetic archives built in memory: the
tree, its modes and a symlink; a later layer overwriting a file and a whiteout removing one; an opaque
whiteout clearing a directory but not its neighbours; an entry naming `../outside` or an absolute path
refused; **an entry naming `./`** — Docker's own layers start with one, and refusing it (*"no path at
all"*) made a `docker load`ed busybox unrunnable, which is how the bug was found — counted as skipped
with the files around it unpacked; a file written through a symlink an earlier entry created refused; a hardlink made and one to
nowhere refused; a device node skipped and counted; a gzipped layer unpacking like a plain one; zstd
and an unknown media type refused by name; and a truncated gzip stream refused with no tree and no
staging directory left behind. The **process table** (`docker top`) is read from `/proc` and tested against **this** process — the same
facts a container's row is made of (a namespace pid, a parent, a start time, a command line, the host's
boot time and clock tick), so the machinery is covered without a container in the way: `namespace_pid`,
`read_stat`, `command_line`, `descendants` and the `h:mm:ss` clock. The **uid-range switch** (§7.2) is tested where it is decided: the value reaches the plan the helper
reads (`a_uid_range_in_the_switch_is_written_into_the_plan`), the helper reads the operator's own block
out of `/etc/subuid` by name or by numeric id, and a line that is not two numbers grants nothing. The
**manager** is tested against a recording runtime, so the whole
lifecycle is exercised without a single privilege: a create unpacking the image, laying out the bundle
(seven files and three directories) and asking the runtime; a name that is not a DNS label refused while
63 characters is a label; two workspaces allowed the same name and one workspace not; a create the
runtime refuses leaving no bundle, no container and a shared image tree intact; a start recording the
pid (on disk, not in memory), a wait that times out changing nothing and a wait that sees the exit
recording it; a stop that is SIGTERM-then-exit, a stop that needs SIGKILL and records 137, a stop of an
image that named a `STOPSIGNAL` sending **that** signal first (and a spelling the harness does not know
still stopping on SIGTERM), and a stop of something already exited being a no-op; a removal stopping a running container first, deleting the bundle
and tearing down the kernel state; a volume kept unless the removal asked for it (and the image's own
directory copied into a new empty one); another workspace's container invisible to every verb; the
start-up sweep counting and deleting three containers across two workspaces while the image and the
volume survive; the shutdown sweep stopping what runs and deleting the tree; logs from the container's
own file with a tail; the image pinned by digest in the record; and the annotations a client reads back.
A container's **published port** (§13.8) is tested where it is decided and where it is carried: the
manager (`a_published_port_belongs_to_the_workspace_and_comes_back_when_the_container_stops`) publishes
into a **real** gateway table through a recording network — the mapping is in the record, a second
container asking for the same number is refused **naming the holder**, the failure leaves no bundle, a stop
gives the number back and a start takes it again, and a container with no network is refused by name — and
the relay's own test (`a_port_published_on_the_gateway_reaches_the_holder_and_the_answer_comes_from_the_gateway`)
drives real frames through two peers: the client's packet to the **gateway's** 8080 arrives at the holder
on its own port 80 from the client's address, the holder's answer arrives at the client **from the
gateway** on 8080, a port nobody published carries nothing, and another workspace's same number is
independent. The **archive door** (`docker cp`) is tested at the two levels it is decided. The tar operations
themselves, against a scratch tree: a directory with a file and a symlink round-trips (the archive names
the top entry by its basename, the stat carries the name, the size and the mode), and a path that climbs
out (`../../etc/shadow`) is refused before any host file is named. Live, with the real helper
(`docker_cp_archives_a_running_and_a_stopped_container`): a file written by an `exec` is copied **out** of
a running container, a tar is copied **in** and read back by both an `exec` and the container's own
process, then the container is stopped and the same two operations run against its **one-shot overlay
mount** — and the restarted container sees both files, which is the proof the stopped write landed in the
container's own upper rather than in a copy. That test also pins the two bugs the slice found: a **stop**
signals the container's own PID 1 (`/proc/<init>` is gone afterwards, and the helper dies with it), and a
**restart** cannot be fooled by the previous run's `started` marker or `init.pid` — the record's init pid
is a real, live child, and the files written before the stop are visible in the new mount. The
**restart** path has its own regression (`a_restart_leases_a_fresh_address_because_a_stop_gives_the_last_one_back`,
against a network that forgets a released lease exactly as the hub does): the first start keeps the lease
the create took, a **stop gives the address back**, the restart leases a fresh one whose address is in the
`plan.yml` the helper reads, and it does not leak the old lease. The
**runtime**'s handle on a container is a **pidfd** (`ProcessRuntime`), with one regression test
worth its weight (`a_blocking_wait_does_not_hold_the_pidfd_table`): the reaper's `waitid` used to hold the
pidfd table's lock across a **blocking** wait, so a second container's `spawn` waited for the first's
whole lifetime — the clone-then-wait fix is pinned by a real `/bin/sleep` child and a second pidfd that
must not wait for it. (`ProcessRuntime`): it is opened where the
container is spawned, and both the signal and the wait go through it, so a `stop` cannot reach whatever
the pid number has become since the container ended (the fallback for a kernel without `pidfd_open`
checks that the process is still this container's own helper). The container **record**'s own tests cover the round trip, an older document reading with defaults, the
state machine (including the two transitions it refuses) and the Docker-style status line. The container's
**log cap** is tested on its own (`a_container_log_stops_at_its_cap_and_says_so`: three megabytes into a
two-megabyte cap keeps the first cap's worth, writes the notice **once**, and drops the rest) — the
behaviour that stops a container in a write loop from filling the host's disk, which is exactly what
happened: three leaked containers wrote 130 GB each into `/tmp` (see `harness-docker-testkit`).

**`harness-docker-testkit` (3)** — the scratch directories the live Docker tests use, and cleaning up
after a **killed** run: `tidy(prefix)` removes every directory under the temporary directory whose name
carries the prefix and the pid of a process that is no longer running, after killing anything still
holding a path inside it (a container's shell names nothing about its bundle, so its open log or its
working directory is what identifies it). It exists because three orphaned containers took the operator's
disk to 100%; the two tests read the pid out of every name spelling the tests use; that a dead run's
tree is removed while a live one's is not touched; and that a directory is only "inside" when it is a path
inside it (`/tmp/x-1` is not inside `/tmp/x-10`) — the boundary rule whose absence made the first version
of the cleanup kill a **thread id** of its own run. It also never signals a thread and never a process in
this run's own process group.

**`harness-docker-images` (61)** — the container image store
(`specs/feature-sandboxed-containers.md` §4.1–§4.2): content addressing (a blob named by the digest of
its bytes, a reader and a slice agreeing, both spellings accepted, anything that is not a SHA-256
refused, a YAML round trip); the store (a re-pull writing nothing at all, a `0444` blob, a corrupt blob
caught when it is read back, a download that dies leaving neither blob nor partial file, a start-up
sweep — which now clears the **directories** a killed `docker load` leaves, not only partial files);
the catalogue (an image refused until every blob it names is present and the right size, a
truncated layer refused by size, documents written by rename); references (a tag moved between images
with the old holder reported, a tag two documents claim resolved to the newest, a wildcard following
the repository); and the allow list (a digest rule allowing one image, a reference recording the digest
it resolved to, a moved tag reported **without** widening the list, a vanished reference keeping the
pinned image allowed, a repository wildcard growing as images are pulled, an image not in the store
refused, an older workspace document reading as an empty list). No registry, no container and no
network: the store's own files. The **registry client** is tested against a scripted registry v2 API on
loopback — real HTTP, real digests, real 401 challenges: a pull storing every layer and writing one
document, an index resolved to this host's platform, an image with no manifest for this platform
refused by name (and refused *before* a blob is fetched), a layer that does not match its digest
refused with nothing committed and the stray bytes collectable, a manifest whose
`Docker-Content-Digest` disagrees with its body refused, a registry that asks for a token answered and
the pull continued (with the token reused across the layers), a registry that needs credentials and
gets none saying so, a second pull downloading no layer again, a pull that moves a tag reporting the
image it moved from, a 404 naming the reference and the status, and the host/scheme rules (Docker Hub's
`registry-1.docker.io`, a plain-HTTP loopback registry) plus the `WWW-Authenticate` parsing. ****The registry list is a gate, not only a credential store** (§13.9): an **empty** `registries.yml` gates
nothing (public pulls work out of the box), while a non-empty one declares which registries the deployment
talks to — a pull or a push to any other is refused **before a socket is opened**, naming the host and the
file. One test drives it with the push fixture's recorder: an entry for `ghcr.io` refuses a push to
`127.0.0.1:<port>` with the sentence and **no request sent at all**, a pull through the same client is
refused too (the gate is in the client, so every door has it), and declaring the loopback host then allows
the push. **Push** is the other direction of the same protocol, tested against a registry written as a **plain
TCP server** in the test (five routes, no second web framework in the fixture): every blob is `HEAD`ed
first, the ones the registry lacks are sent in chunks (the standard `POST` → `PATCH` → `PUT ?digest=`
flow, so a layer is never in memory) and the **manifest goes last** — and a second push to a registry
that already has both blobs sends nothing but the manifest. The
**archive doors** (`archive`, §6.6) are the other way an image gets in and out, and are tested against
archives built in the test: a legacy `docker save` archive read with its layer, configuration and tag
(the layer taken as the tar's own digest, checked against the configuration's `diff_ids`, and a second
import copying nothing), the **newer hybrid shape** Docker 29 also writes (`blobs/sha256/…` with
`LayerSources`, and an OCI layout with a **gzip** layer kept as the archive declared it), a layer whose
bytes do not match the configuration refused naming both digests **and taken back out of the store**, an
entry that climbs out of the archive refused before it is written, an archive that is neither shape
refused naming the two files it looked for, an image for another platform refused naming it and this
host, and the **round trip** — an export of an imported image is read back to the same digests, with a
gzip layer inflated into the `layer.tar` the format means.

**`harness-docker-build` (19 + 17 live)** — the Dockerfile engine (`specs/feature-sandboxed-containers.md`
§6.6). The **parser** is tested against real Dockerfiles: every instruction the engine implements read
into its shape (both forms of `RUN`/`CMD`/`ENTRYPOINT`, the JSON array and the shell line, `ENV`'s
`key=value` and older `key value`, `COPY` with several sources, flags refused), comments, blank lines,
**line continuations joined verbatim** (which is why a continued `RUN` is one shell line), case, the
parser directives, and the sentences for what cannot be read (an unclosed quote, a bad JSON array, an
unfinished continuation, a custom escape character, no instructions). `dockerfile::build_args` reads the
API's JSON object. The **live tests** assemble a base image from this host's own shell and libc and drive
the **real** helper binary, so a build is a real build: `FROM` + `ENV` + `WORKDIR` + `COPY` + `RUN` +
`CMD` — the image in the catalogue with the tag, the configuration carrying the merged environment, the
working directory, the command and the base's environment, the base's layer plus one committed layer
whose tar holds the copied file, the file the `RUN` wrote **through the shell** and a `.wh.motd`
**whiteout** for the file it deleted (and none of the deployment's own `resolv.conf`/`hosts`), the
build's container removed from the runtime directory — and then a container **started from the built
image**, whose own `CMD` printed the copied file while the deleted one was gone (the whiteout applied by
the unpacker). A context's **`.dockerignore`** is applied rather than refused: the patterns a Dockerfile's neighbours
write (`#` comments, `!` re-inclusion, a trailing `/` for a directory and its contents, a leading `/` to
anchor, `*`/`?` inside one component, `**` across them, the last matching line deciding) are unit-tested on
their own, and the live build proves the wiring — with `*.log`, `build/` and `!keep.log` in the file, the
committed layer holds `app/hello.txt` and `app/keep.log` and neither `app/debug.log` nor anything under
`app/build`, and a `COPY` of an excluded file is refused naming the `.dockerignore`.
The **uid range** (`--container-uid-range`, §7.2) is tested where it is decided and where it runs. The
helper's own unit tests cover the two facts that decide whether a range can be mapped at all: the
operator's `/etc/subuid` block is read by **name or by numeric id** (and a line that is not two numbers
grants nothing), and a range **wider than the blocks is refused rather than narrowed** — naming what was
asked, what the blocks hold and the `usermod --add-subuids` that widens them. The live test
`a_uid_range_lets_a_container_run_as_its_own_user_or_says_what_the_host_needs` is the end-to-end one: a
manager **without** a range (the library default; the deployment's own default is the recommended block)
refuses a container asking for `1000:1000` with exit 125 and the sentence naming the switch; with a range it
runs as uid 1000 — asserted from the kernel's own `/proc/self/status` that the container's
process wrote and, again, from an `exec` inside it — or, on a host without `newuidmap`, refuses with the
sentence naming the `uidmap` package. Ranged builds also exercise the filesystem boundary: apt and other
non-root tools can leave mode-0700 directories owned by subuids, so the layer walker streams the upper from
the container's user namespace instead of trying to read those files as the host operator. The helper maps a
fresh namespace after stop to grant directory removal access only after the layer has been committed, and
ranged builds explicitly bypass the host-side step cache (whose snapshot walker cannot inspect private
subuid trees). `a_build_layer_is_streamed_inside_its_uid_namespace_and_can_be_removed` creates a private
`/tmp` directory as `1000:0` — the shape a real image produces, where the container's gid `0` is mapped to
the **operator's own gid**, so the directory arrives as `<subuid>:<the operator's gid>` and the operator
matches its *group* class — checks the file in the archived layer, asserts those host ids and mode 0700, and
then removes the bundle through the **production** path. That last step is the one that caught a real bug:
the cleanup helper used to open only the `other` bits, which POSIX never consults once the group class
matches, so apt's `partial` directories stayed mode-0700 to the operator and the whole bundle's removal
failed with `Permission denied` — after a build that had already reported success. The helper now opens
owner, group and other on `upper` and `work`
(`upper::tests::the_layer_archiver_keeps_files_and_the_cleanup_opens_every_permission_class`), the test is
**red without that change** with the production message verbatim, and the harness's start-up sweep clears
such a bundle rather than logging a failure.
`USER` expands build args and its OCI username is resolved **only** against that image's `/etc/passwd` and
`/etc/group` (`named_users_are_resolved_only_from_the_image_database`): a host account is never used as a
fallback. Acceptance was the full unchanged `dockerfiles/guestfs.Dockerfile` against the admin API with
`--container-uid-range 65536`; `docker run --rm guestfs:1 id` returned `uid=1000(local) gid=1000(local)`,
and the build left no bundle behind.
**`MAINTAINER`** is the last instruction of Docker's own set, and it is tested where it lands: the parser
keeps the name it credits (and refuses an empty one), the live build's image reports it as the OCI
configuration's `author` — asserted on the summary and in the configuration blob a registry would read —
and the refusal fixtures (the engine's and the `image_build` tool's) now use a word that is not an
instruction at all, since none of Docker's are left to refuse.
**The build cache** is tested at both ends. The unit tests cover the two things it is made of: a step's
**key** follows its parent and its texts (and two different splits of the same text are different keys,
because the pieces are length-prefixed), and a **delta** names what changed and deletes what went — a
modified file, a new one, and the *topmost* deleted path only, since one whiteout removes a directory and
everything under it. The live `a_second_build_of_the_same_file_uses_the_cache_and_a_change_invalidates_from_there`
is the whole story: the same file and context reuse the **stage** (noted once, right after the `FROM`) and
reproduce the **same layer digests**; a changed context file reuses only the earlier `RUN` (the stage no
longer matches, so the per-step cache carries the prefix) and makes a different layer; a changed **first
`RUN`** reuses nothing; `--no-cache` runs everything and still makes the same layers; and, with the store's
cache **emptied**, `--cache-from=<image>` replays the stage the image recorded — after which `clear` plus
`garbage_collect` reclaim the deltas, which is exactly the two steps `docker build prune` takes (the API's
own `build_prune_answers_the_cache_shape_the_client_reads` asserts the shape it answers with).
**multi-stage** is tested where it is decided and where it runs: the parser's
`copy_from_names_a_stage_and_add_refuses_it` (a `COPY --from=builder` keeps the stage, and `ADD --from`
and a `--from` with no name are refused), the refusals by name (an unknown `--from` — the sentence says it
looked for a stage *and* an image — a name the file defines **later**, and a stage copying from **itself**),
and the live `multi_stage_builds_from_a_stage_and_copies_from_one_or_from_an_image`: three stages, the
middle one copying out of the first (`--from=<stage>`) and out of an **image** in the store
(`--from=base:1`), the last one starting `FROM <stage>`; the product's three layers are merged and asserted
as an image would be seen, the first stage's file and the image's file are both there, the last stage's own
`RUN` read both, **only** the build's tag names what it made, at least two intermediates are in the store
**untagged**, and a container from the product printed both files. **`HEALTHCHECK`** is tested at both ends. The **parser**: the options, both command forms (`CMD curl …` is
a shell line, `CMD ["/bin/check"]` an argv) and `NONE`, with the shapes it refuses (an unknown option, an
option with no value, `NONE` with options or a command, no `CMD` at all). The **builder**: a check with
every option lands in the image's configuration — `Test` in Docker's shape, the durations in nanoseconds,
asserted in the configuration blob a registry would read — and `HEALTHCHECK NONE` is stored as Docker's
`Test: ["NONE"]`, which runs nothing; a value the builder cannot read (`--interval=30`, a number with no
unit) is refused with the value in the sentence, and `--start-interval` — the one option this build does
not implement — is refused **by name**. The **runner** has a unit test with the scripted runtime (a check
that fails twice and then succeeds: the log holds every run in order, the second failure is what makes the
container **unhealthy** at `--retries=2`, the success clears the streak, and the two transitions arrive on
the events bus as `health_status: unhealthy`/`healthy`) and a **live** test that runs the real helper: a
container whose check is `test -f /healthy` goes unhealthy by itself, an `exec` creates the file, and the
next check makes it healthy — with the verdict kept on the record after a stop. The **API** test speaks the
client's own body (`Healthcheck.Test`, nanoseconds, `Retries`): the container goes unhealthy through the
real runner, `docker ps`'s STATUS ends in `(unhealthy)`, `inspect` carries `State.Health` (status, streak,
the log with exit code 3 from the fixture's exec) and `Config.Healthcheck`, and `Test: ["NONE"]` leaves a
container with **no** health and no runner.
**`ONBUILD`** is stored and fired: the parser keeps the instruction as written (`ONBUILD RUN echo later` →
`Onbuild { argument: "RUN echo later" }`, and `ONBUILD` with nothing after it is a sentence), and the live
test builds a **parent** whose two triggers (`RUN` and `ENV`) are in `Config.OnBuild` — asserted in the
configuration blob the store holds, with a `history` entry marked `empty_layer` — and which commits **no**
layer of its own; then a **child** built `FROM` it, where the progress lines say *Executing build trigger*,
the child's own `RUN` can read the file the trigger wrote, the `ENV` trigger lands in the child's
configuration, the child's `OnBuild` is **empty** (a trigger is not inherited) and the child's layer holds
both files. The refusal test covers the three instructions Docker refuses inside `ONBUILD`
(`FROM`/`MAINTAINER`/`ONBUILD`, each by name and line). **`ADD <url>`** is tested where it can be without the internet — against a one-request HTTP server a
test binds on `127.0.0.1` — and then live: the name comes from the URL's last non-empty path segment (a
query and a fragment are not part of it), `http://host` and `http://host/` **name no file** and are
refused rather than invented, and only `http`/`https` are URLs at all (`ftp://`, `git://`, `file://` are
not fetched — a `file://` would read the operator's own disk). A fetched file lands `600` with its `mtime`
from the server's `Last-Modified`; a body over the ceiling is refused with the number (a server that
announces a size is refused before a byte is written, one that does not is caught while streaming) and the
file it had begun is **removed**; a `404` is a sentence naming the status and the URL. The live test builds
`ADD <url>/app.tar.gz /opt/app.tar.gz`, `ADD <url>/notes.txt /opt/notes/` and
`ADD --chown=1000:1000 <url>/owned.txt /opt/owned.txt` against a local gzip-serving fixture and asserts
the committed layer: the bytes **verbatim** (a gzip body is not unpacked, which is Docker's rule for a
URL), mode `600`, the destination's trailing slash taking the URL's name as `opt/notes/notes.txt`, and
`--chown` in the tar header like any other copied file — plus the two refusals by name (a URL with no file
name in its path, and `COPY` with a URL, which Docker's `COPY` does not have either). `FROM scratch` is
not an image but the absence of one — nothing is looked up in the store, the build
starts from an empty tree and an empty configuration, and the image it makes carries only its own layer
(the build test asserts exactly that, and that a `RUN` on scratch fails naming the shell it does not have);
`--chown=1000:1000` reaches the **tar header** of what a `COPY` carried in (the one piece of a file's
metadata an unprivileged build cannot put on the host's copy), and `--chown=www-data:www-data` is resolved
from the fixture image's own `/etc/passwd` and `/etc/group` while a name it does not have is a refusal
naming it. A layer whose file **name** is longer than a ustar header can hold is written as a GNU long-name
entry and read back by its whole name (apt's own cache names are longer than 100 bytes, and the first
version of the writer refused one after the `apt-get` had already succeeded). Also: `docker commit`'s own half — a **running** container's filesystem committed into an
image with `changes` read by the same parser (`CMD`/`ENV` applied, the two layers, the file the `exec`
wrote inside the committed layer) and a `RUN` in `changes` refused because a commit changes no files; a
failing `RUN` naming its line and exit code (and nothing after it running), build
arguments reaching both the configuration and the `RUN`, a metadata-only build committing **no** layer
and leaving no container, and the refusals by name — a base image that is not in the store (with the
`docker pull` sentence), a second `FROM` (multi-stage), `HEALTHCHECK`, a `COPY` out of the context,
`FROM scratch`, a `.dockerignore` with patterns, an instruction before any `FROM`, and a `SHELL` that is
not in the image.

**`harness-qemu` (125)** — the workspace's virtual machines (`specs/qemu-vms-specs.md`), with
**no QEMU and no `qemu-img` needed on this host**: the architecture → binary mapping and its aliases;
the media library (the three kinds, a closed `image.yml` schema, the SHA-256 recorded at upload and
re-checked before a boot — a changed file is refused by name — the files stored `0444`, a firmware
pair added in two steps, an item in use refused without `force`, and a wrong declaration refused
before anything is written); the target disk (the exact `qemu-img` argv for an overlay and for an
empty disk, `info` parsing, and a missing tool as a sentence); the definition (the `vms.yml` store and its
closed schema — there is no install phase and no stored boot order in it, and a file that carries either
is refused by name — the MAC derived from
the machine id, a port mapping defaulting to loopback, the `display` field kept only so an older
`vms.yml` still parses — a machine runs with a screen either way, and a value that is not a display
mode is still a sentence — and a recipe's `display: serial` stored as `vnc`); the QEMU **argv
goldens** (an installed machine, a machine with an installation
medium booting `-boot order=cd` — the disk first, the medium as the fallback — and `order=c` without
one, a UEFI pair with a per-VM variable store versus `-bios`, the conduit's three
backends — `dgram`, `stream` and the legacy `socket,id=net0,fd=<n>` — and an x86 machine gaining
exactly `-device VGA,edid=on,xres=1280,yres=800` (the preferred mode a guest's own driver picks),
`-device virtio-tablet-pci` and
`-vnc unix:<runtime>/tmp/vnc.sock,share=force-shared`, plus the keyboard channel's `-k en-us` and
`-device qemu-xhci -device usb-kbd`, and the **second QMP monitor** the console's event watcher owns);
the console (a bounded scrollback with a cursor per reader, `dropped` vs `more`, a real unix-socket
round trip, and the serial-in-use check draining the tty before it answers — and, from
`specs/vm-console-specs.md`, the **terminal grid**: escapes interpreted rather than echoed, a sequence
split across two appends, CR progress as one line, the alternate screen and what `auto` makes of it,
a wrapped line joined back into one, a bounded `history` with its note, folding, `raw` byte-for-byte
versus `strip`, and the **generations**: a clear is a new session that a reader is told about, a
rendered read never consumes the stream, and a read after a write does not wait for the guest — the
socket-mode bug where a write left the console socket blocking); the **screen hub** (one cached RFB client per machine: a capture, the
pointer's position and buttons, a key, a stroke, the clipboard, and `forget` on stop); **the accelerator is the host's own** (KVM only for the host's architecture, plus 32-bit x86 on x86_64 —
an aarch64 machine on an x86_64 host was started with `-accel kvm` and QEMU answered `invalid accelerator
kvm`, so every non-native recipe was broken on a KVM host; a deployment that pinned `--vm-accel kvm` gets
a sentence naming the host and `--vm-accel auto`); **every path a
machine is handed** (a *relative* database root still yields absolute library, recipe and runtime paths —
the default `--database-dir temp/harness-db` used to reach QEMU as `-drive file=temp/harness-db/…`, which
it could not open from its sandboxed working directory); the **recipes**,
which the operator now owns — a create/save/delete round trip (the id derived from the name, a save
replacing one, removal twice as a sentence, a refused recipe leaving **no** file behind, validation
bounds for the architecture, the display, the media ids and the resources, and a deleted *shipped*
recipe staying deleted because the seed happens once — on the first *use*, read or write) plus `missing_media` for a recipe written before
its ISO is uploaded; the **architecture picker** (`platform::choices`: every platform we know with
`present` from the discovered binaries, a missing one shown rather than hidden); and the manager against
**stub binaries** (create from a
base image, an installer starting `pending` with an empty target, start/stop with the state observed
from the process, a machine that dies carrying QEMU's own output, no QEMU as a sentence, a QEMU with
none of the three fd-based backends refused rather than pretended, the legacy backend carrying the
conduit with the stream argv, and a recipe creating the machine and its disk in one call) — including
the console's **lifecycle** against a real console socket and a scripted events monitor (and, live,
against a real Alpine guest: `temp/vm-console-live.py` — a guest `reboot` moved the generation 2 → 3
with `reset: true` and left nothing of the previous boot): `start`
clears a console that somehow survived, a **guest reboot** (a QMP `RESET`) clears it and starts a new
generation, a clean `poweroff` is a *stopped* machine and not an exit-0 failure, `remove` forgets the
console and keeps the session number, and `console_send` runs a line with CR where LF runs nothing —
plus `an_event_ahead_of_the_reply_does_not_hide_a_refused_keystroke` (a QMP event between the command
and its reply, which the injector used to read *as* the reply, turning a refused keystroke into a
reported success); and the
**whole process tree going down on a stop** (the stub forks a grandchild, as the real launch does — the
wrapper then its namespace init then QEMU — and nothing of it outlives the stop; the stub helpers hand
`QemuSettings::qemu_dir` the *directory* they wrote, which is what that setting means, so these tests
need no QEMU on the host at all); and the **Raspberry Pi's firmware read out of the image itself**
(`pifirmware`, 14 — a FAT32 reader over the image's boot partition: the MBR signature, a FAT-typed
partition, a cluster chain walked in order for a multi-cluster kernel, long names assembled and their
8.3 alias matched, a stale long-name piece never attached, a subdirectory and deleted entries skipped,
the DTB chosen among candidates, a missing `cmdline.txt` left empty rather than fatal, and every
refusal naming what it looked for: no MBR signature, no FAT partition, no kernel, no candidate DTB,
a file that cannot be opened).

**`harness-vm-display` (40)** — the machines' screen: an RFB client written for the VM feature and
**deliberately independent of `harness-display`** (`specs/qemu-vms-specs.md` §3.6), because QEMU
already speaks VNC and the session's own virtual desktop is a different problem. `rfb` (5) is the
client against a **scripted server** — the RFB 3.8 handshake one step at a time (version, security
choice, `SecurityResult`, `ClientInit`), the pinned 32-bpp true-colour pixel format, a Raw update
written into a `Frame` including the `-223` desktop-size rectangle, and the pointer/keysym/clipboard
messages — `frame` (5) is the RGB buffer (clip, whole-frame resample, `is_uniform`, a PNG round
trip), `keys` (15) is the keyboard **in the guest's own layout** (`§3.6`): the position table is
QEMU's own, a named key or a typed character resolves to the position the *guest's* layout puts it in
(an ABNT2 guest gets the character it was asked for, and the operator's own layout decides where a
character lives), a dead key and the keypad/NumLock are positions the guest can read, a combination
holds shift for the shifted level only, a viewer whose keyboard is not US is noticed, and a keymap
that cannot type a character says so instead of typing something else — plus the **serial
vocabulary** (`tty_bytes`: what a terminal line sends for `ctrl+c`, `up`, `f5`, `shift+tab` or a
character, `backspace` as DEL with `ctrl+h` for `0x08`, and a modifier a line cannot carry refused by
name), `relay` (12) is the byte pump
between QEMU's own unix socket and a browser WebSocket — the handshake consumed **one step at a
time** as a viewer sends it, the input messages (4/5/6) dropped while the view is read-only and
control flipped mid-stream by a `{"control":true}` frame (and taken away again), QEMU's **extended
key event** treated as input rather than as a message the gate goes blind on (its announcement never
reaches QEMU, and the extended clipboard does not swallow the keystrokes after it), a message split
across reads held until it is whole while a length that cannot be right goes blind rather than
stalling for ever, an unknown message type stopping the filter rather than desyncing, a viewer that
is not RFB passed through — and `testing` (1) is the fake VNC server the route and tool tests drive.

**`harness-vm-network` (136)** — the machines' network on a **socket conduit**
(`specs/qemu-vms-specs.md` §4), IPv4 and IPv6: `conduit` (5) is the wire itself — one datagram per
frame, or QEMU's 4-byte length framing over a stream (a frame written and read back, a frame delivered
in pieces, a length that is not an Ethernet frame refused, a closed conduit and a shutdown) — which is
what lets the same network run on QEMU 7.2's `dgram`, on its `stream`, and on the legacy `socket,fd=`
that Ubuntu 22.04's 6.2 has; `frame` (15) builds and parses
Ethernet/IPv4/IPv6/TCP/UDP/ICMP/ICMPv6/ARP/NDP, with every checksum verified the way a real stack
checks it (including the mandatory v6 pseudo-header) and truncated/lying/hostile frames refused rather
than panicking; `dhcp` (15) is the lease allocator and server (DISCOVER→OFFER, REQUEST→ACK/NAK,
RELEASE, DECLINE, one sticky address per machine, exhaustion, garbage answered with nothing); `dhcp6`
(17) is the DHCPv6 server (SOLICIT→ADVERTISE, REQUEST→REPLY, RENEW, RELEASE, INFORMATION-REQUEST with
the DNS and domain options and no address, two clients never sharing a ULA, `NoAddrsAvail` on
exhaustion, garbage answered with nothing); `ndp` (10) builds and parses Router Advertisements and
Neighbor Solicitations/Advertisements with a verifying checksum and recognises a DAD probe; `ports` (7)
binds the operator's host-side mappings and reports a taken port as one `Failed` row naming the OS's
reason while the rest still bind; `ntp` (4) is the built-in time server (`§4.12`): the packet's
arithmetic (a mode-3 request answered with mode 4, version echoed, stratum 2, `LOCL` as the reference,
`originate` handed back, receive and transmit one instant), the NTP epoch and its 2⁻³² fraction
(including a clock before 1970 reading as zero rather than wrapping into 2036), and every packet that
is *not* a client request refused — short, a reply, a broadcast, a control or private mode, an
authenticated request whose tail is ignored; `nat` (6) is the **built-in NAT table**: bounded, counted, expired,
and the socket a reply must leave through; `host` (2) is the refusal that keeps a machine off this host's own network (loopback,
link-local, multicast, and the addresses and subnets `getifaddrs` reports), `relay` (29) is driven by a
**scripted guest over a `socketpair`** — the interface QEMU itself uses with `local.type=fd` — and covers ARP and proxy ARP,
echo replies, a UDP flow, a full TCP exchange with its sequence numbers and duplicate suppression,
frame forwarding to a peer, isolation refusal, `vm-<name>` DNS (A and AAAA) and the **broadcast** the
network deliberately does *not* carry (a `255.255.255.255` probe refused by the host guard, the subnet
broadcast naming no machine, an mDNS group dropped — and the unicast to the peer that does arrive), the
drop counters, an
external echo answered through a ping socket, the **two bulk-transfer guards** that pin the flow loop
(8 MB down and 8 MB up, each inside five seconds — the loop used to serialize the two directions and
move 69 kB/s, which is the "58 kbps modem" an operator reported; see §4.8.1 of the spec), and the
**flow-lifetime guard** (40 sequential connections against a ceiling of 32: a finished flow that kept
its table entry made the 33rd one a RST, which is the "after a few hundred megabytes every host is
connection refused" report), the **time server** (`§4.12`: a real NTPv4 request to the gateway answered
from the host's clock with the client's own transmit stamped back, a truncated packet and a reply both
counted rather than answered, and the same over IPv6 at **both** gateway addresses — the link-local and
the ULA), and the **IPv6 paths**: an RS answered with an RA (prefix,
MTU, source link-layer, M+O, no A flag), NS answered for us and proxy-answered for a peer, DAD silence,
echo for our link-local and our ULA, a v6 UDP/TCP flow against a **real `::1` server**, a peer's ULA
forwarded, a ULA nobody holds refused, a Packet Too Big for an oversized packet, a guest's multicast
never carried; `engine` (16) wires one machine's conduit: a lease handed over and sticky, a DISCOVER or
a DHCPv6 SOLICIT answered over the conduit, a DISCOVER over the **stream** conduit (the legacy wire),
the directory learning the ULA, two machines reaching each other (v4 and v6), a v4/v6 port mapping's SYN
arriving in the guest, UDP redirection (the guest's answer comes back to the sender from the mapped host
port), detaching closing the conduit, an exhausted subnet as a sentence.

**`harness-qemu-tools` (10)** — the agent's thirteen `vm_*` tools: the registered set *is*
`harness_qemu::VM_TOOL_NAMES` (a name in one list and not the other is a tool filtered out forever),
a session whose workspace cannot be read is refused rather than guessed, missing arguments are named,
the whole sequence runs against stub binaries (create → start → console → stop) — with the console's
three tools driven against a **toy tty** on the machine's real socket: a 40-line flood answered as a
bounded tail with its note, a TUI as its window (`mode: screen` from `auto`), `until` matching and
stopping the wait, `enter: lf` running nothing where `enter: cr` runs the line, `keys: ["ctrl+c"]`
arriving as `0x03`, `raw` byte-for-byte versus `strip`, and a stop/start answering `reset: true` for a
new session,
the **operator-only rule is pinned** — no `vm_image_*` or `vm_recipe_*` tool exists in either list, so
the agent can create machines but cannot fill the media library or write a recipe — and the **display
tools** (`vm_screenshot`, `vm_pointer`, `vm_mouse`,
`vm_keyboard`) capture a graphical machine's screen through the real screen hub and drive it — with
the button mask spelled out and a headless machine answered with a sentence, not a blank image — while
`vm_keyboard`'s keys go out on the machine's **control socket** (a fake QMP asserts the
`input-send-event` qcodes, including for a machine with no screen at all).

**`harness-display-tools` (8)** — the agent's screen tools, in-process (`specs/harness-display.md`
§15): the `screen_capture` attachment shape and the input tools (`pointer`/`mouse`/`keyboard`) with
their schemas, clamping and keysym helpers, plus `tests/input_tools.rs` against real clients — an
`xterm` typing round trip that proves the text arrived by the process **exiting**, a character
outside the keymap reported as untypeable rather than dropped, a failed call leaving no button held,
and a scripted sequence of every tool spawning **no child process**.

**`harness-filesystem-tools` (81)** — the read-before-write fence (`FS_NOT_OBSERVED`),
version-checked edits (`FS_STALE_VERSION`), atomic writes leaving no temp files, and the
**window `read` advertises**: `offset`/`limit` really select the lines returned (a window's lines and
only those, a footer naming the next offset when lines remain and none at the end), the default and
maximum of 2000 lines, a byte-bounded window over a file too large to show whole — still readable,
window by window — a single line capped at 2000 characters, an offset past the last line refused
with the line count, a malformed window argument refused rather than defaulted, and a *windowed*
read observing the whole file's version so it authorizes an edit anywhere in it; and the
**directories a write creates**: a nested path is created (`src/api/routes.rs` works when `src/api`
does not exist yet), an existing tree is left alone, a file where a directory is needed is a clear
error, a `..` path cannot climb out, a symlink that stays inside the workspace is followed while one
pointing outside — including a *dangling* one — is refused without creating anything behind it, and
`str_replace_editor`'s `create` does the same;
`glob`/`grep` ordering/capping/grouping (with a **file** as the search base: `grep` searches that
one file — relative or absolute — while `glob` says plainly that a file is not a directory, and a
missing base is reported with its path rather than as a spawn failure), `str_replace_editor`
(`view`/`create`/`insert`/`str_replace` and their error paths, including a `view` past
`VIEW_MAX_CHARS` clipped with the notice that names `view_range`, and a range that fits left whole), `read_image`
(attachment block for PNGs, rejecting unsupported/oversized files), the newer
`read`/`write`/`edit` tools, the **arguments two tools name differently** (the editor takes
`file_path` and its `path` alias, the file tools take `path` as well, a blank path is a missing
one, the discovery tools honour `file_path` as their search base rather than silently searching
the whole workspace, `write` takes `file_text` as well as its `content` — and `create` the
reverse — while an *empty* contents is legitimate, the editor's `old_str`/`new_str` answer to
`edit`'s `old_string`/`new_string` and vice versa (`insert` takes the alias too, and a foreign
schema's `null` placeholders are ignored), and each error names its canonical key, which
the schemas are asserted to spell out), and the **path policy** applied in-process (an inside
write allowed, an outside write refused and never created, an ungranted outside read
refused in allow-list mode, and the same read allowed once the operator allows it). A mutation also
reports the **applied change** as result metadata — one hunk per change with three lines of context,
`oldText: null` for a create, nothing when the file is unchanged, and the whole card dropped past a
size bound so a giant rewrite cannot bloat the session (`applied_diffs_reports_only_the_changed_hunks_with_context`,
`applied_diffs_draws_a_create_as_added_lines_only`, `applied_diffs_is_silent_when_nothing_changed`,
`the_edit_tool_reports_the_applied_change_as_result_metadata` — the handler's model-facing sentence
is asserted unchanged beside it).

**`harness-bash-tools` (73, plus 3 live end-to-end)** — the one-shot `bash` output grammar (no marker on a
clean exit, `[exit code: N]`/`[stderr]`/timeout markers, overflow flagged with its
spill path), the managed environment (`SYSTEM_*` injected, credential-looking ambient
vars stripped, and the session desktop's `DISPLAY=:0`/`XAUTHORITY` injected as the single
such entries — overriding an inherited `DISPLAY` — while no desktop means nothing is
invented, checked both in `build_shell_env` and end-to-end by running `echo $DISPLAY`
through the tool with a resolver wired; the persistent shell spawns with it too), the handler invariants (empty
command, missing description, bad `timeoutMs`, background gating, and **no way to ask for a wider
sandbox**: the schema carries no `sandbox_permissions`, and the old arguments
`danger-full-access`/`workspace-write` with a `justification` are ignored rather than gated, so the
command runs), the persistent PTY (sentinel wrap/parse, the per-session manager, echo
suppression, shell-death reset), the **command dying with its tool call** (aborting the
task that is running it kills the whole process group — a loop writing a heartbeat file
stops writing — because dropping a `tokio::process::Child` only detaches it), and the
**`harness-sandbox-exec` wrapper**: its
argument parsing (`--read`, the writable `--write` tier and the weaker `--list` one, kept apart);
the **machines' network** (`vmnet`: a descriptor survives the `SCM_RIGHTS` round trip, a command
whose reservation fails is refused rather than run outside its workspace's network, and a deployment
that wired no network at all refuses the command the same way), and
the live end-to-end runs (`tests/vm_network.rs`, and a runtime test in the crate): a real namespace and
tap, `ping` answered by the relay, a machine's conduit receiving the command's echo **with the command's
own source address**, a TCP connection to a public address through the relay's NAT, `getent hosts
example.com` resolving through the bound resolver, a **15.7 MB HTTPS download** through the tap, a real
**`npm install`** inside the sandbox with its cache in the workspace, and the address released when the
command ends; and,
end-to-end through
the real binary and the kernel, that a write
outside the workspace fails while an inside write succeeds, that reads outside are
allowed by default, that "block `/` + allow one directory" leaves exactly that
directory readable while the system base still runs `bash`, that a **directory that merely
contains a block stays listable** (and that the same `ls` fails without the listing tier — the
regression the tier exists for) while no file under the block opens at any depth, that a
`block /` policy keeps
**name resolution** working (the resolver's configuration and `/run` stay readable in the same
run that still denies an outside write), that the **runtime state stays writable** under that
strictest policy (a file created and removed under `/run/user/<uid>` — a unix-socket `connect()`
needs write on the socket inode — while the same run denies an outside write) and that a block
aimed *inside* `/run` is still not writable (the grant is enumerated around it, not handed back),
that a **granted device node is openable** — the host's real `/dev/kvm`, read-write and
read-only, where the fixture-based device test used regular files and so could not see that a
character device was granted nothing — that **killing the wrapper takes the isolated command with it** (a SIGKILL to the supervisor — what
a machine's stop does — cannot be relayed, so the namespace init arms `PR_SET_PDEATHSIG`; the command's
heartbeat has to stop), and that a missing workspace
is refused fail-closed with exit `125` (the command never runs). The background
dispatch is covered too: with a job registry wired, `run_in_background` returns the
`started background job bash-1` handle, registers the job under the caller's session and
the job really runs under the wrapper; a spawn that fails reports
`[status: failed, spawn failed: …]` and registers nothing.

**`harness-system-test` (4)** — the fake agent's script matching (including the
`tool_arguments_valid` predicate, which mirrors the server-side validation a malformed
tool call trips, and `tool_result_contains`, which proves the model was *told*).

**`handyman-harness` / `app` (1)** — the goal-decider regression: a synchronous
`complete_decision` bridges into the async runtime with `block_in_place`, so it returns
an error instead of panicking with "Cannot start a runtime from within a runtime".

The serving tests pass a synthetic `lookup` closure rather than reading the real
`frontend/build`, so `harness-httpd` is tested **independently of the frontend**.

## Frontend tests — `cd frontend && npm test`

```sh
cd frontend && npm test      # runs `vitest run`
```

Using Vitest + `@testing-library/react` (happy-dom environment), these tests render the
real components and assert on their behavior. They run **fully offline** — the
websocket/REST wiring is driven through injectable `fetchImpl`/`WebSocketImpl`, so no
server is required. 579 tests across thirty-six files:

- **`tests/App.test.jsx` (106)** — `Chat` renders every message kind and swaps Send↔Stop
  while streaming; **Stop leaving the turn's state to the server** (`stopSession` asks and
  nothing more — the `Stopped` event or a fresh snapshot is what ends the turn, so a stop
  the server ignores cannot look finished); **Stop surviving a detour** through an idle session while the turn runs
  (the panel closes a session's socket on a switch, so the `init` a return triggers must
  report the still-open turn — driven through the real client and the real `App`, and
  pinned at the client level too: the snapshot's `sending` decides, and a backend that
  sends no flag reads as idle); **the stream-following scroll** (pinned while at the bottom, holding
  the operator's position when they scroll up even as content keeps arriving, resuming
  once they return to the bottom — including the 24px slack — opening another
  conversation at its end, and sending bringing the view back down); the session-selection
  and deletion flows (a fresh page auto-selects
  nothing, so the conversation panel renders empty and `aria-disabled` until a session
  is clicked — or created, which selects it); the `HarnessClient` store
  (REST mutations + pub/sub, and the live WebSocket stream folding per-token
  `Thinking`/`Content` deltas into one row each) — including a **socket that dropped on its own**:
  the page goes to "Connecting…", retries with a bounded backoff, re-seeds from the handshake it
  gets back (a goal the server created while it was away among what it adopts), stops retrying after
  a deliberate disconnect, and never races a replaced socket's late close; the event-fold `applyEvent`; the
  collapsible rows (thinking, tool calls and tool results render as closed `<details>`
  whose summaries name the tool count and the call id, while the streamed reasoning
  previews its newest ~120 characters in the collapsed thinking summary and drops the
  preview once the turn settles); the conversation status bar (usage numerator vs
  context-window denominator); the model
  registry (`/api/models` merge, save/delete, offline fallback); `ConversationPanel`'s
  layout split and `ModelSelect` options; and the `SessionsPanel` model-settings modal
  (open, prefill, save, and rejecting a non-positive context size); and the Markdown
  rendering (user/assistant/thinking prose renders emphasis, lists and code fences,
  while tool rows and error labels keep their exact characters); the injected context
  frames being **kept** as rows (the store keeps everything the API sends; the conversation
  projection drops the per-step frames) and left out of the message count; and the workspace
  `•••` menu's Info entry (it shows the workspace path); the in-place rename of a
  session and of a workspace from their `•••` menus (Enter commits, Escape cancels,
  exactly one request); **deleting a session** from its menu — the entry is Delete (no Archive
  is offered any more), it asks through the app's confirmation modal (cancelling keeps the
  session, confirming sends one `DELETE /api/sessions/{id}`), and the client forgets the session
  in every view while its neighbours survive; the theme preference
  (`theme.js` defaults to dark, reads/ignores stored values, applies `data-theme` to
  the document root, and the notebook footer combobox offers all nine themes with
  their labels and switches + saves the choice — including when storage throws), and
  the theme **set** itself (`tests/Themes.test.js` reads `index.css`: every theme in
  `theme.js` has a block, every block defines exactly the tokens the default does, its
  `color-scheme` matches the lightness of its background, every calibrated
  contrast pair — text on each surface, links, accents, status colours, code tokens —
  holds in all nine, and its two conversation shades differ by four to twenty-four
  channel steps over its own background: near-identical, still distinguishable, and both
  on the same side of it); the live usage fold (a `Usage` event updates the
  session meter without a reload, and the status bar re-renders on notify); the model
  override (a blank *Default* omits the field instead of sending `""`); and the live
  fold itself (the `ToolCalls` event's `calls` payload lands on the row the renderer
  reads, and an `AttributedGoalMessage` becomes the injected user turn — a
  live-connected page must render exactly what a refresh shows); the thinking row's
  label; and the socket-identity guard (a replaced socket's late close/message must
  not flip a healthy connection's status or fold its rows, and an intentional
  disconnect reads `idle`); the per-turn copy button (one per prose turn, copying the
  row's *raw* text and acknowledging it) and the `copyText` helper (async clipboard,
  the `execCommand` fallback, and failure when neither works), with one button on every
  division — prose, thinking, tool call and tool result — each copying its own text; and the packed composer
  (the goal band, the borderless input, the model selector and Send/Stop are children
  of one box, with Send swapped for Stop in the same toolbar while streaming); and the
  hidden engine-injected context (the temporal anchor and the telemetry snapshots are
  dropped both from the live fold and from a restored `init` snapshot, while a real
  message that merely mentions the time is kept); the header's `session name| workspace
  directory` (and its bare-name fallback before the workspace list loads); and the
  division band (every new division steps the shade, adjacent rows always differ, only a
  division's edges are rounded and consecutive same-kind rows share one band — it is the
  `Chat` bands test); and the status-bar denominator (the session
  snapshot the backend resolved wins, with the per-model registry as the fallback for a
  backend that does not resolve it); and the agent's task list (the composer's top band
  lists each task with its status and a completed/total progress summary, is read-only,
  folds and unfolds from its summary, disappears when the list is empty, follows a live
  `Todos` event, and is folded by `client.js` from both a restored snapshot and the
  event — never into a conversation row); the app brand living in the sessions panel
  (the conversation panel is titled by the session, and no `chat__title`/brand heading
  is rendered in either the empty or the active state); and the workspace-instruction
  frames (`<system-reminder>` baselines and their set/update/remove deltas are hidden
  from the chat both live and from a restored snapshot, while a message that merely
  mentions the markup stays visible); the visible workspace-instruction row (an
  `Instructions` frame folds its own row — collapsed, its summary naming the source
  files in order, expanding it showing the injected text, with the usual copy
  affordance — while a restored snapshot keeps it visible); the status-bar message count (one message
  sent and one reply reads as "2 messages", never "3" because the agent reasoned in
  between, and an injected context frame is never a message); and the status bar's
  occupancy numerator (the snapshot's `pressure_tokens` is shown, the window and the
  percentage follow it, the cumulative billed total is *not* what is displayed, and the
  live `ContextPressure` fold moves it).
- **`tests/GoalsPanel.test.jsx` (43)** — the active-goal bar (including its one-click
  **Resume** for a goal that is waiting to run), the goals modal, and the
  goal REST lifecycle (create/pause/resume/complete/delete, plus the session-wide
  **bulk** actions) against the client, and the modal's **Edit** action: the editor opens on the
  goal's current wording, Save sends `action: "edit"` with the objective **and the revision the
  modal read** (so a goal someone else changed is a conflict, not a silent overwrite), a refusal is
  named in the dialog with the wording still in it, an empty objective cannot be saved, Cancel and
  Escape send nothing (Escape belongs to the editor: the goals modal behind it stays open), and
  every listed goal carries one — including a Paused one, which is how a user-added goal starts,
  including the *removal* rules: a transition or live `GoalChange` that completes a goal
  drops it from the session's list; and **whose goal it is** — the bar and the manager mark a goal
  the agent created (`goals__origin`) and leave the operator's unmarked, which is the fact that
  decides what an activation removes (see `harness-httpd`'s
  `adding_a_user_goal_queues_it_and_the_agent_keeps_working`); and a live `AttributedGoalMessage` folding into the
  injected user turn. Two tests drive the **real client through the real panel**: a goal the
  server creates arrives live (no reload), and a goal the snapshot carries is adopted — which is
  how a socket that fell behind the stream catches up when the server re-syncs it. The modal's **Resume all / Pause all / Remove all** buttons each
  ask for confirmation (a declined confirmation calls nothing), are scoped to the goals
  they can change, and post one `POST /api/goals/bulk` each (whose returned list
  replaces the session's goals).
- **`tests/PathRestrictions.test.jsx` (8)** — the settings modal's **Path restrictions**
  tab and its REST surface: `loadPathRestrictions` (`GET`) and `savePathRestrictions`
  (`POST` with the three fields) against the client; the tab switching from the default
  Models tab; the saved policy loading into the two lists with the system base and
  effective roots shown; one-path-per-line editing trimming blanks before saving; and the
  unenforceable-policy error surfacing as an alert.
- **`tests/ConversationTabs.test.jsx` (12)** — the conversation panel and the frames it keeps a
  row for: the pure projections (`jobNotice` decoding a background-job notice and leaving an
  ordinary message alone, `scheduledJob`, `resultFailed` for the
  handler/structural/exit-code/status failures, `toolResultsById` pairing each call with its
  result, `applyEvent` folding a `SystemPrompt` injection into its own row (which the count
  ignores), `conversationRows` dropping only the result rows whose call row is present, the
  message count ignoring injected frames and job notices, and the conversation projection
  dropping the engine's injected context frames entirely while keeping the
  workspace-instructions row); the **conversation** view (prose turns, one line per job notice,
  one line per tool batch with its `ok`/`error` outcome and the outputs folded in, the composer
  and the status bar, and exactly two tabs); the **frames**: the system-prompt and
  workspace-instructions rows name what arrived (the files, the character count) without
  repeating it, and their **Details** button opens the frame the model was given in a dialog —
  Escape and both closes put it away, each row opens its own frame, and **no** engine context
  frame has a row at all; and the client's `refreshSession` re-reading a session's snapshot.
- **`tests/Composing.test.jsx` (21)** — the composing view **inline at the bottom of the
  conversation** (it used to be a tab; the panel has no tab strip at all now), which exists because
  a tool call arrives as argument **deltas** and those deltas are not conversation rows: while the
  model writes a large file or command there was nothing to see. Each panel **folds** to one summary
  line like the thinking row — the tool's name, the count, and the newest characters of the arguments
  as a left-clipped preview — and opens to the verbatim text. The pure folds (grouping deltas by
  call index with id/name/arguments merging, binding the authoritative ids from the assembled
  `ToolCalls`, clearing one call on its own `ToolResult` while a parallel call stays, and the
  characters-total); the **deep diving rule**, now only for silence (a call being written or a pass
  running is the view's business, so the strip stays out of the way; it appears when the turn is
  open and the stream has been quiet past the threshold); the client store folding live events into
  `composing` and clearing on the turn boundaries, plus the snapshot seeding a reload
  mid-composition; and the view itself (verbatim argument text per call with its character count,
  the un-named call labelled by index, its position between the transcript and the composer, the
  composer still present, **nothing at all** rendered when idle, the strip taking over when the
  stream goes quiet, and both staying away while the turn is suspended on a question). The retry
  fold is here too: a `ProviderRetry` for a **body that stopped mid-answer** (`discard_partial`)
  drops the trailing content/thinking rows and the composing call, while a connect failure's event
  leaves what came before untouched.
- **`tests/FetchCard.test.jsx` (20)** — the **web-fetch card**. The projection (`fetchCard.js`): the
  citation line, the status and the body of a framed result; a query string kept intact; a
  truncation footer reported *and* stripped from the body; the omission marker recognised; a
  non-2xx read as a result; a tool error read as the sentence the model got; and anything that is
  not a framed fetch refused rather than guessed at (so the caller can fall back to the raw text).
  The card: a spinner and the target while the fetch is in flight, the landed URL with `200 OK` /
  `404 Not Found` / `503 Service Unavailable` badges and the right tone, the `truncated` and
  `omitted` flags (with the reason in the tooltip), a refusal rendered as the failure sentence with
  the attempted URL still named, and the raw-text fallback. And the wiring in `MessageItem`: a
  fetch batch renders as a card while other calls in the same batch keep the ordinary row, a call
  with no result yet shows the pending card, and other calls in the same batch keep the ordinary row.
- **`tests/StreamRate.test.jsx` (9)** — the status bar's **tokens per second**, which has two
  sources and says which is which: while the model streams the provider reports nothing, so the
  rate is a windowed estimate priced from the streamed characters and the label carries `≈`
  (with one decimal while it is slow, a whole number once it is fast); when the response ends the
  provider's own output count makes it exact. The tests cover the label rules (estimate vs exact
  vs `(last reply)`, and nothing at all before a measurement), the client store keeping the
  measurement across the end of the turn — unlike the composing buffer — and seeding it from a
  mid-stream snapshot, and the status bar rendering it beside the context numbers with the
  reply's token count in the tooltip.
- **`tests/SystemPrompt.test.jsx` (7)** — the settings modal's **System prompt** tab and
  its REST surface: `loadSystemPrompt` (`GET`) and `saveSystemPrompt` (`POST { prompt }` or
  `POST { reset: true }`) against the client; the tab switching from Models and loading the
  prompt in force (labelled `default` or `custom`); saving an edited prompt; **Reset to
  default** dropping the custom one and putting the default back in the textarea; and a
  save failure surfacing as an alert.
- **`tests/BackgroundJobs.test.jsx` (15)** — the background-job front end: the status
  label/active helpers (decoding the backend's `{ state, exit_code? }`), the visibility
  rule (only jobs that are still running, with `visibleJobs`), the command-fold rule, the
  row showing the **command** (with the description dimmed under it) and folding a long
  one into a scrollable block, **Stop** asking through the confirmation modal with the
  command in the prompt (and cancelling running nothing) before `killJob` posts to the
  session's job endpoint, the `init` snapshot seeding the job list and a live
  `JobChange` upserting by id (never a conversation row), and the panel itself: nothing
  without jobs, nothing once every job has finished, only the running jobs listed with a
  running count, the output folded inline, and — the behaviour the band exists for — **a
  job disappearing the moment it settles**, driven through the real client and a live
  `JobChange`.
- **`tests/Desktop.test.jsx` (25)** — the desktop view, per session: `loadDesktop` reading
  `/api/desktop?session_id=…` and keeping the answer **per session** (another session has no
  status at all), `startDesktop` `POST`ing and `desktopSocketUrl` carrying the session id to
  `/ws/vnc?session_id=…`, the notebook opening on its first tab (Desktop) with **no title
  above the tabs** and the Skills tab giving it its own panel, the desktop button
  **disabled** with the backend's reason when the binaries are missing (and opening
  nothing), a screen that is not up yet offered as **Start the desktop** (which starts it
  and *then* opens the viewer), and the viewer itself: noVNC constructed
  with the bridge URL into the screen element, the connection state reported from the
  library's events, **Reconnect** after a dropped or failed connection opening a fresh
  viewer, the status being re-read when the Tool box tab is opened, the **view-only**
  default (noVNC's `viewOnly` set before the handshake, the toggle handing the mouse and
  keyboard over and taking them back without rebuilding the viewer, the chosen mode
  surviving a reconnect, and Escape no longer being the app's shortcut while the desktop
  holds the keyboard), and
  the **maximized** view (the class that makes it edge-to-edge, the footer stepping aside,
  the viewer not being rebuilt, and Escape *restoring* rather than closing it),
  Escape/scrim/Close disconnecting it (noVNC is mocked — it is a third-party framebuffer
  client).
- **`tests/VmModal.test.jsx` (37)** and **`tests/VmImagesModal.test.jsx` (21)** — the virtual
  machines' front end (`specs/qemu-vms-specs.md` §6): the Tool box's *Running VMs*, *Images* and
  *Recipes* buttons (disabled with the backend's own reason when the switch is off or the host has no
  QEMU),
  the machine list with its actions and the install badge, the **view-only → Controls on** console
  gate, live console text over `/ws/vm` with the polling fallback (and the polling stopping when the
  modal closes), the **front that asks whether to run a machine or create one** (with the create pane
  **requiring a recipe**, prefilling the disk/memory/CPUs it names and still letting them be
  overridden, saying so when there are no recipes and opening the recipe book from either place),
  creating and replacing a disk, the delete/reset confirmations, the media library's three sections,
  the **raw-body upload with determinate progress** (through the client's injected
  `XMLHttpRequest`), the **architecture picker** every door shares (the host's runnable architectures
  selectable, a missing one disabled with its `qemu-system-*` named, and the choice reaching the
  request), the **machine type** an image wants (both forms carry it, and it reaches the request — the
  field that lets a Raspberry Pi image say it is one), the **three doors into the library** — upload,
  **download from an `http(s)` URL** (the bar and the byte line from the server's own stream, an
  indeterminate bar when the origin sent no `Content-Length`, the refusal sentence, and the NDJSON
  parse through the real client) and **import from a path on the machine** (its own two refusals) — one
  shared draft surviving a change of door, and the two-step removal that names the
  machines still using an item; and the **Screen/Console tabs** a graphical machine gets (noVNC is
  mocked there too): it **opens on Screen with Console second** and no tabs at all for a serial
  machine, the Screen tab hands noVNC the screen **socket** so the same *Controls on* toggle sends
  `{"control":true}`, switching to the console tears the viewer down and switching back opens a fresh
  one, the screenshot button downloads the PNG, and a machine with no screen says why instead of
  showing an empty pane; **a machine that failed explains itself** (`failureReason`/`failureOutput`
  split the manager's note, the row carries the reason with the whole note as its tooltip, the pane
  carries the reason *and* QEMU's own last words, the state line says *the machine failed to start*, and
  the quiet-console hint is suppressed because a dead machine is not a quiet guest); and *Screen:
  serial* / *Screen: VNC* changes a stopped machine's screen over `PATCH /api/vms/{id}` (inert with the
  why while it runs).
- **`tests/VmRecipesModal.test.jsx` (10)** — the recipe book (`specs/qemu-vms-specs.md` §6.4), the
  dialog recipes are written in: the form ⇄ recipe round trip (`recipeToForm`/`formToRecipe`,
  including that a blank form carries `media: {}` rather than keeping the old media), a row's
  architecture/machine/media/resources and its *not in the library yet* note, the **architecture
  select** offering what this host's `qemu-system-*` can run and disabling the rest with the binary's
  name (while a recipe that already names one keeps it), writing a recipe with its media, screen and
  resources, editing one **without losing the install steps and `cpu` the form does not show** (and
  dropping the steps when the media is cleared), media the library lacks staying selectable, the
  backend's sentence on a refusal with the form kept open, the name check before any request, removal
  with its confirmation (and Cancel leaving it alone), and Escape closing.
- **`tests/WorkspaceSettingsModal.test.jsx` (15)** — the workspace dialog itself: the name and the
  desktop switch, the two resolutions and which one is the default, the **GPU** switch off by default
  with the hint that says what it does and does not buy, the **VM** switch off by default with its own
  hint, every field sent only when the operator changed it, a backend refusal keeping the dialog open
  with the backend's sentence, and the entry point from the workspace menu.
- **`tests/ConfirmDialog.test.jsx` (4)** — the one confirmation modal: it renders the
  title/message/`detail` (and nothing when closed), resolves `true` on confirm and
  `false` on Cancel, the scrim and Escape — the safe answers for a destructive prompt —
  and asks one dialog at a time, closing once answered.
- **`tests/UserQuestion.test.jsx` (28)** — the `ask_user_question` front end: the pure
  answer rules (`questions.js` — the recommended-label suffix, a single-select chip being
  mutually exclusive with a custom answer while a multi-select supplements it, skip
  clearing both, the all-resolved Submit gate, and the plan-review refusal label); the
  REST surface (`answerQuestion`/`cancelQuestion`/`setQuestionsEnabled` posting to their
  endpoints with the responded toggle folded back into the store); the live fold (the
  `init` snapshot seeding a pending question and the toggle — which is how a reload
  re-renders a suspended turn — and `UserQuestion`/`UserQuestionResolved`/
  `UserQuestionsEnabled` setting, clearing and flipping them, never as a row); the
  **composer takeover** (the question card replacing the message input, the toggle
  showing and flipping); and the card itself (radio/checkbox chips, the custom field
  deselecting a single-select chip, Enter submitting a one-question prompt while
  Shift+Enter does not, skip, the pager keeping drafts across pages, the plan-review
  card's detail + Approve / Refuse / Chat about it, and **Stop generation** — which the
  card must carry, since the message form's own Stop is off screen while it waits, and
  which `Chat` wires to the same abort — plus the **recommended-in-the-middle** case: a
  batch of two questions of three options each, and a single question of six, where
  clicking the **first** option selects the first and never the recommended one, without
  paging the batch on).
- **`tests/Mcp.test.jsx` (18)** — the MCP front end, both halves, reached the way an operator
  reaches it: the **MCP tab of the settings modal** (the bridge is deployment-wide configuration,
  so it sits with Models / Path restrictions / System prompt rather than in the per-session
  notebook panel — the tab list is asserted). The **REST surface** against a
  real client: `loadMcp` fetching into the store, `saveMcpServer` posting the declaration the
  editor holds, the per-server actions (toggle, reconnect, refresh, delete) addressing the server
  by id, and — the regression that matters — **a `400 { status: 'error', error }` reaching the
  caller** instead of being swallowed into a `null` that looked like a save. The **panel**: a
  connected server's status pill, namespace, endpoint and bridged tools; a failed server shown
  with its reason while a usable declaration beside it keeps working and the unusable one is
  named with the field to fix; the toggle withdrawing the actions that need a connection; delete
  asking through the confirmation modal (declining changes nothing); `+ Add server` creating one
  while keeping the editor open on what was typed when the backend refuses it; Edit opening on
  the stored declaration. The **editor**: its text forms for maps and lists (`KEY=VALUE` lines,
  one argument per line, an `=` inside a value preserved), the empty-form guard, the endpoint
  fields following the transport, the missing-field sentence, and the reconnect policy behind its
  disclosure. The **status freshness** regression: a mutation answers with the state at that
  instant, and a server that was just added or enabled is still `connecting` when that answer is
  written, so the panel re-reads while a server is coming up and the pill converges on its own (a
  panel that stored the answer and never re-read sat on "connecting" forever after the bridge had
  already connected). And the chat's **origin tag**: a bridged call is labelled with its server,
  the harness's own tools are not.
- **`tests/Skills.test.jsx` (16)** — the Skills front end, both halves. The **REST surface**
  against a real client: `loadSkills` fetching the global library into the store,
  `saveSkill` posting every editor field with a rename as
  `previousName`, the toggle posting to the named skill, `approveSkill` sending only the
  fields the operator edited, `deleteSkill`/`rejectSkill` targeting the document and the
  staged proposal, and — the regression that matters — **a `400 { status: "error", error }`
  reaching the caller** instead of being swallowed into a `null` that looked like a save.
  The **panel**: listing the inventory with its ON/OFF state and toggling enablement,
  a malformed document shown with its warning and its toggle/Edit inert, the pending card
  opening the review modal on the real instructions (approving sends the edit and clears the
  queue), Reject/Dismiss asking through the confirmation modal (declining changes nothing),
  `+ New skill` creating one while keeping the editor open on what was typed when the
  backend refuses it, Edit opening on the document the inventory carried and deleting after a
  confirmation, the Notebook tab's `Active: 1 | Pending: 1` badge, and the focused modal
  cases (an empty form never reaching the backend, Escape closing, the character budget).
- **`tests/MessageQueue.test.jsx` (22)** — the queue's **timing**, driven through a real
  `HarnessClient` against a fake server (the counts are asserted, never the clock): a message
  written while busy is queued without sending anything and without pretending the session is
  busy; one element goes per idle window, in order, and only after the server echoed the previous
  one; an unreachable harness is not an idle one (the element waits, unflagged) while a *refusal*
  is flagged and stops being retried until the operator acts; `sendQueuedNow` promotes an element
  ahead of what is still queued; a stop holds the whole queue until something new arrives; and the
  durable-inbox operations — the accepted turn's `item_id`, editing the stored text with a
  `PATCH`, dropping it with a `DELETE`, and **steering** a held item onto the running turn with
  `POST …/steer` without re-sending it — plus the two things a reload must not lose: a snapshot whose
  `inbox_held` is true keeps the local queue held (nothing drains behind a stop), and the messages
  the server is holding become rows again; a live `Inbox` event mirrors the list and the hold but
  never *adds* a row, so a message this page just sent cannot flash "waiting" on its way to the
  transcript. Resuming a goal **flushes** what the client is holding first (`flushQueue`): the drafts
  go to the server before the resume request, so they are drained before the goal's first round
  instead of waiting for an idle moment a running goal never leaves.
- **`tests/WaitingMessages.test.jsx` (27)** — the queue as the operator sees it, rendered by the
  real conversation panel. While a message is still the operator's the row carries Send now / Edit
  / delete; once the server holds it the same row acts *through the server* (Edit rewrites the
  stored item, delete drops it from the queued list) and, while a turn is running, offers
  **Steer** — which marks the row "steering the turn that is running" and, when the server refuses
  the move because the item was already claimed, says so instead of leaving a button that does
  nothing. The row disappears when the server echoes the message back as a real user row, the
  waiting row is only in the conversation, and the composer's own button rules (Send / Queue / Stop /
  disabled Send) are pinned here too — including that an **idle** session with rows already waiting
  still offers **Send**, and that pressing it hands those over first, in order, with the message just
  written last (`sendWithPending`), keeps the new message waiting (and not lost) when one ahead of it
  cannot be delivered, and leaves a stop's held line intact until then. A **held** row is the stop's
  own state: after a reload the rows
  a stopped queue is holding come back (engine context does not), and they say "held by a stop — it
  goes when you send something new" instead of looking like they are next in line — and a *steering*
  row only says "steering the turn that is running" while a turn really is (`sending`), so a steer
  left pending as the turn ended reads as waiting again.
- **`tests/DiffCard.test.jsx` (14)** — the **diff card** a `write`/`edit` shows instead of its whole
  argument payload: the body rows (path header, a `⋯` gap for a second hunk of the same file, the
  removed side then the added side), a create as added lines only, the terminator rule for a trailing
  newline, the argument-derived card a reader sees before the result lands (including the family's
  alias spellings and an empty `old_string`), the cap that collapses a long card's middle and expands
  it on demand, and the tool row it replaces (metadata wins, the raw arguments come back for a call
  that changes no file).
- **`tests/FoldRail.test.jsx` (5)** — the **click-to-fold rail** on an expanded, taller-than-the-viewport
  row: it is absent while the row is folded and appears when it opens, clicking it folds the row and
  leaves the keyboard on the summary (the bar is gone by then), and it works for the thinking row, a
  tool batch, a tool result and the fetch card's markdown.
- **`tests/Compaction.test.jsx` (20)** — watching the harness compress its own context: the pure
  folds for a compaction in progress, its pruned-result and thinking counters, and its two
  endings; the composing view's live checkpoint — its phase line, the reasoning and the checkpoint,
  the prune-only note, and that the panel folds to one line previewing the checkpoint as it is
  written — which is what tells a working harness from a hung one during the tens of
  seconds Stage 2 spends in a summarizer call; the strip staying down while a pass runs (the view
  is saying it) and coming back for silence once it is over; and the client folding the streamed
  `CompactionProgress` / `CompactionThinking` events.
- **`tests/Vision.test.jsx` (10)** — the browser half of image input: `readAttachment` turning a
  picked file into a `data:` URL (which both previews and uploads), the size/count/type refusals,
  `attachmentUrl`/`attachmentPayload` and `formatBytes`, the composer rendering and clearing its
  attachments, the request carrying them, and the conversation rendering the stored image back.
  Clicking an attached picture opens it in the **file dialog** — `opens the picture in the file
  modal instead of a browser tab`: the picture is a `<button>` (no `href`), and the dialog it opens
  is the shared `FileModal` with its `aria-label`, its `Expand`, the attachment URL as the source,
  and Escape **and** the × closing it again.
- **`tests/ReadImage.test.jsx` (16)** — the **image preview** a `read_image` call shows. The
  projection (`readImage.js`): the structured visual-attachment block parsed into its path and
  format, the tool's own failure envelope recognised as an error, and everything else (ordinary
  output, another JSON shape, a blank path, unparsable text) left `null` so the row's own words
  stay the story; the `file_path` schema name *and* its `path` alias read out of a pending call's
  arguments; and the session-scoped URL with the path escaped as the query parameter it is. The
  row, in `MessageItem`: the call keeps everything it always had — the tool's name, its arguments,
  the block it returned — with the picture drawn under them (the endpoint URL, the format as `alt`,
  the path captioned, the thumbnail linking to the full-size bytes), the preview sitting inside the
  tool row's own fold (so a tall screenshot is put away with the batch), **no** picture while the
  read is in flight or when it failed, one preview under its own call in a mixed batch, and the
  same preview inside a stand-alone result row whose call row is gone.
- **`tests/Files.test.jsx` (26)** — the right panel's **Files** tab: the selected session's
  workspace. The language map (`fileLanguage.js`: extensions for Rust/C/C++/Python/JS/TS/TSX/…,
  the names that carry their own language — `Dockerfile`, `Makefile`, `.gitignore` — case
  insensitivity, and `null` for everything else, because a wrong grammar is worse than none); the
  client's two calls (`GET …/tree`, `GET …/text`) with their URLs and their in-band error
  sentences; and the panel: empty with a sentence and **no request** when no session is selected,
  the tree listing directories first then files alphabetically, a directory loaded only when it is
  first opened (and kept when it is closed again), "Empty." for a directory with nothing in it, a
  refusal shown as a sentence, the viewer reading the clicked file (path, size, `code.language-rust`
  highlighting, and **no** input/textarea/contenteditable anywhere), the Reload button re-reading
  the same path, an image drawn from the session's file endpoint, a binary saying it is not text,
  a truncated file saying what it shows, a read failure keeping the header and showing the reason,
  **opening another file starting at its top while Reload keeps the reader's place**, and the whole
  tab starting over when the session changes. **Media**: sound and film get the browser's own
  `<audio>`/`<video>` players pointed at the session file endpoint (with the viewer's read-only rule
  intact), an SVG is drawn as a picture rather than shown as source, and only the picture carries a
  **View** button — the players do not need one. **The file dialog** (`FileModal`) gets its own
  cases: a text file opens in it with the same highlighting, a size up, still with no
  input/textarea/contenteditable, and a truncated file saying in the dialog what it says in the
  pane; a picture opens in it as a picture with no code and no volume control; **Expand** fills the
  whole browser area and **Restore** (from the top) puts it back, and Escape and the × close it. A
  film instead gets a **Full screen** button, which is absent where the browser has no Fullscreen
  API and — once one is there — hands the film's own element to `requestFullscreen`, swallowing a
  refusal (`leaving` is the browser's own, so nothing else is asserted). **The volume control** gets
  its own cases: the level drives the element's `volume`, is remembered in `localStorage` (and
  re-applied to a player that appears later — including the film's element after the sound's), mute
  silences without losing the level and moving the slider unmutes, an absent or nonsense stored value
  falls back to full volume, and storage that throws is not a crash. Plus `Notebook`'s first tab
  being Files.
- **`tests/ThinkingScroll.test.jsx` (4)** — the expanded reasoning box keeping up with the stream:
  a still-writing phase scrolls its newest text into view, scrolling up stops the following (the
  operator owns the scroll), returning to the bottom resumes it, and a finished phase is never
  moved at all. The box's geometry is stubbed — these assert the scroll the component performs,
  not how a browser measures a box.
- **`tests/Draft.test.jsx` (4)** — the composer keeping what was typed: switching to another
  session and back keeps the draft, each session keeps its own, sending consumes it (and a detour
  does not resurrect it), and a reload starts clean (a draft is not persisted).
- **`tests/Pagination.test.jsx` (13)** — the **windowed conversation** as the reader meets it: the
  client's `loadOlder` (a page prepended, the cursor moved to the page that is now oldest, the
  hidden-message count recomputed from the server's total, an empty page ending the walk, no second
  request while one is in flight, a page a re-seeding snapshot overtook being dropped rather than
  doubling a range, and a failed request leaving the cursor alone); `_seedSession` keeping rows older
  than the new window while taking the snapshot's copy of the window itself; the "See more" button
  (first in the transcript in both views, absent when the conversation fits one window, asking once
  and refusing a second press while the page is coming — it says "Loading older…" and is disabled);
  the **scroll anchoring** — the row the reader was on is put back where it was when a page lands
  above it, and a row merely arriving at the end does not move a reader who has scrolled up; and the
  status bar counting the whole conversation (the rows held plus the messages the snapshot left
  behind) rather than the window. The anchoring's geometry is stubbed (happy-dom lays nothing out),
  so the *real* scroll is checked live — see the residuals in
  [regression-coverage.md](regression-coverage.md).
- **`tests/WorkspacePicker.test.jsx` (10)** — the **workspace directory picker**, whose field is a
  path being typed rather than a tree being opened. The client: `listDirs` reading the *browse*
  (`path`, `prefix`, `isDirectory`, `exists`, `entries`, and an empty browse for an in-band error)
  and `createWorkspace` sending `create` only when asked. The modal: a directory's contents listed
  and descended into by click; a half-typed name answered with its matching siblings under a
  "Matches in `<dir>`" hint (and "No matching directories." when nothing matches); a slow answer for
  a prefix the operator has typed past being ignored; a path that does not exist announced as such,
  with **Create** opening the confirmation — declining sends nothing, agreeing sends
  `{ create: true }` and closes; an existing directory creating without asking and **without** the
  flag; a path that is a *file* refused with a sentence instead of being offered as creatable; and
  the backend's own failure sentence (a refused `mkdir`) reaching the operator.
- **`tests/TypingPerf.test.jsx` (1)** — the regression behind "typing is slow": a keystroke
  re-renders the panel (the draft lives above the view) but must **not** re-render the transcript
  and re-parse every row's Markdown. Render counts are asserted rather than a clock, so it cannot
  flake on a busy machine.
- **`tests/StreamingPerf.test.jsx` (4)** — the regression behind "a long conversation gets slower":
  a streamed token folds the last row and rebuilds the list's tool tables, and must re-render (and
  so re-parse) **only that row** — not the 240 rows around it. The Markdown renderer is the counter,
  so the counts are parses. It also pins the two neighbours of that fix: a tool result landing (the
  tables change for the whole transcript, the prose reads none of it) and a thinking phase starting
  (the new row, and nothing else).
- **`tests/MessageItem.test.jsx` (6)** — the row contract those counts rest on: `areRowPropsEqual`
  ignores a rebuilt table whose *own* entries are unchanged, never reads the tables for a row with no
  calls, and still re-renders on the row, the stream flag, the session, the band, or its own result
  or diff changing; plus the two render shapes a tool row has (a call with its result folded in, and
  one still running).
- **`tests/Markdown.test.jsx` (7)** — parsed Markdown is remembered: a text parses once and is
  answered from the cache on a later mount (with the same tree), a body over the single-entry cap is
  not remembered, and `lruByChars` evicts the least recently used entry once the character budget is
  spent while keeping what was read. The two conversation-level cases are the ones that matter: a
  rebuild of the same conversation parses nothing again, and a prepended page parses only the rows it
  brought.
- **`tests/ReadCard.test.jsx` (10)** — **every tool body** is a window, and the card offers the
  rest: `lineWindow` splits a body into lines (one trailing newline is a terminator, empty text is
  no lines) and windows a long one head and tail with the count it hid, `bodyWindow` does the same
  for a *wide* body by characters (a line window cannot shorten one line, counted in code points so
  a slice never splits a character) and names the unit, and `ToolBody` renders the head, the diff
  card's `⋯ N more lines`/`⋯ N more characters` button and the tail, expanding to the whole body in
  place when it is clicked (the button then gone). A body of exactly the cap is not windowed, a
  single hidden line says "line", a short body is drawn whole — and a **grep's** output, a call's
  giant arguments and a standalone result row (a result whose call row is gone) each window and
  expand the same way, which is the report this closed: only a `read` used to be windowed.
- **`tests/StreamDraw.test.jsx` (3)** — the client draws a **burst** of the model's writing once a
  frame (twenty tokens in one tick are folded immediately — the state is never stale — and drawn
  once, then once more at the frame's end), while a message the operator sent is drawn at once, in
  the middle of a stream, and spends the coalesced drawing it was owed.

`tests/setup.ts` provides the one piece of browser API happy-dom does not hand the
tests: an in-memory `localStorage` (the theme preference reads and writes it).

Layout is deliberately **not** unit-tested — happy-dom has no layout engine, so a passing
DOM assertion would say nothing about whether a panel scrolls. The notebook's scrolling is
therefore checked live (`temp/mcp-scroll-probe.py`: real Chromium, real geometry), and the
residuals list in [regression-coverage.md](regression-coverage.md) says which behaviours
depend on that kind of check.

The backend is the single source of truth for the visible rows: it records every
streamed chunk into the session's event log and folds thinking/content there too
(`SessionEngine::record`), and the derived snapshot served by `GET /api/session` and
the websocket `init` carries the conversation's **newest turns** — a long session's
history is a window (`INITIAL_ROWS`, cut back to a turn start) with a cursor, and
`GET /api/session/page` hands back the turn before it — so a reloaded page or a browser
opened in another tab seeds the same rows and can walk back from there.

## End-to-end system test of the harness — `make harness-system-test`

```sh
make harness-system-test     # builds + runs the harness end-to-end over HTTP
```

This runs the `harness-system-test` binary, a **real** client↔server round trip over
loopback HTTP — not a unit test of one crate:

1. a **scripted fake OpenAI agent** serves predetermined responses per request (driven
   by a JSON script), so the client loop runs deterministically with no real network
   service or credentials;
2. the driver configures a real `OpenAiClient` to reach it and registers the `read`,
   `glob`, and `grep` tools (`harness-filesystem-tools`), pointing each call's
   `CallerContext.workspace_root` at the scenario directory;
3. it drives the OpenAI tool-calling loop and asserts the outcomes.

The driver and the fake server read the **same** script file, so both observe identical
instructions. Nine scenarios:

| Scenario | Covers |
|---|---|
| `tool_call_loop_reads_file` | tool call → local read → result fed back → final reply |
| `tool_error_flows_through_loop` | a tool error (missing file) surfacing as content without aborting the loop |
| `response_without_tool_calls` | a plain reply ending the loop |
| `unknown_tool_requested` | an unknown tool failing cleanly instead of hanging |
| `read_file_direct_execution` | direct `read` through the execution engine, asserting line-numbered content |
| `glob_direct_execution` | direct `glob` discovering a real file |
| `grep_direct_execution` | direct `grep` finding a match, grouped by file and line-numbered |
| `malformed_tool_arguments_are_repaired` | a model tool call with invalid JSON arguments must not poison the conversation: the second scripted step only matches when the arguments re-sent in the request parse as an object **and** the tool result tells the model they were malformed (the fake server enforces the same rule llama.cpp does, so without the repair the step does not match and the loop gets the same `500`; with a silent repair the notice is missing and it also fails) |
| `unrepairable_tool_arguments_are_refused` | a payload malformed beyond repair is **not run**: the second step only matches on the refusal text that names the problem and tells the model how to re-issue the call |

The binary is standalone — it does **not** depend on `harness-httpd` or `harness-core`,
so it builds without the frontend. It prints one `PASS`/`FAIL` line per scenario and
exits non-zero if any scenario fails.

## End-to-end system test — `make system-test`

```sh
make system-test             # builds frontend + Rust, then checks the server over HTTP
```

This runs `scripts/system-test.sh`, which:

1. builds the frontend (`npm run build`),
2. builds the Rust workspace,
3. starts `handyman-harness` on a dedicated port (`SYSTEM_TEST_PORT`, default `8137`),
4. verifies over real HTTP:
   - `GET /` returns `200` and the HTML links only local `./assets/*` resources,
   - the JS and CSS assets load with the correct content types,
   - a missing asset returns `404`,
   - an unknown route falls back to `index.html` (SPA);
5. stops the server and prints `PASS`/`FAIL`.

The script uses its own port variable so an ambient `PORT` in the environment
cannot make it collide with an unrelated listener. To run it directly with a
specific port:

```sh
SYSTEM_TEST_PORT=9001 ./scripts/system-test.sh
```

## Rebuild before re-testing

Because the server embeds `frontend/build` at compile time, rebuild the frontend
after changing it, and rebuild Rust after changing either, before the results
reflect your changes. `make system-test` always rebuilds both first.
