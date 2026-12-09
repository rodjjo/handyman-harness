# Core Feature — Context Usage & Compaction

Event-sourced **context usage accounting** and **two-stage context compression** for the
harness agent runtime. This doc describes how the harness measures how full a session's
context window is, how it folds provider token usage into a cumulative, session-scoped
projection, and how it compresses an over-full context — the three runtime subsystems
`harness-metering`, `harness-context`, and `harness-compaction` — how the orchestrator
drives them in a per-step lifecycle through the event-sourced `SessionEngine`, and how the
whole thing is persisted and replayed deterministically.

> Related: see [`docs/architecture.md`](architecture.md) for the crate-level dependency
> graph and the `drive_loop` step loop in prose, and
> [`docs/testing.md`](testing.md) for how these features are verified.

## 0. The core idea: an event log that is the source of truth

Every session is backed by an append-only **event log**
(`harness_surface::EventLog`). The log is the only place conversation state is stored; the
context pressure, the cumulative token usage, and the visible surface are all **derived**
from it. Deriving rather than storing is what makes the runtime two things at once:

- **Deterministic.** Replaying the same log reproduces the exact same surface and the exact
  same token metrics every time (Invariant #1).
- **Compactable without losing anything.** A compaction rewrites part of the *derived*
  surface into a `<compacted-summary>` node; the underlying events stay in the log, and the
  log replays to the same conversation with a smaller surface.

```text
┌──────────────────────────────────────────────────────────────────────┐
│                         one session = one EventLog                      │
└──────────────────────────────────────────────────────────────────────┘
        │                        │                        │
        ▼                        ▼                        ▼
  Surface (resolve)      Context Pressure          Cumulative Usage
  → messages sent to     → window full?            → Anchor-and-Delta
    the provider         → projected free space    → uncached/cache/output
        │                        │                        │
        └────────────────── derived from, and replayed over, the log ───────────┘
```

The log is owned by the [`SessionEngine`](#4-the-orchestrator-step-loop), which also owns
a `Meter` (usage + pressure), a `CompactionEngine`, and a `ContextEngine`.

## 1. Context usage — `harness-metering`

`harness-metering` prices the prompt-side context and tracks how many tokens the session
has consumed end to end. It is the "context usage" half of the core feature: it tells you
**how full the window is right now** and **how many tokens the session has used total**.

### 1.1 The deterministic heuristic estimator

The harness prices context with pure, deterministic rules (never a provider call). Text is
priced by **code points at a 4:1 density** with fixed per-item overheads:

| Rule | Formula |
|---|---|
| Text | `price_text(s) = ceil(s.chars().count() / 4.0)` — counts Unicode code points (surrogate pairs are two chars, never split) |
| Content block | `+4` per block (JSON / delimiters / type tags) |
| Message framing | `+4` per message (role + boundary) |
| Tool call | `price_text(name) + price_text(arguments) + 4` |
| Tool result | recursive inner block prices + `4` block overhead |
| System + tool schemas | serialize → density + block + role overhead |
| Image | adapter route pricing, else **85 tokens/image** |

`price_message`, `price_tool_call`, `price_envelope`, `price_context`, and `price_text`
are the public primitives; they sum to the heuristic cost of a node, an envelope (system
prompt + tool schemas), or a whole conversation.

### 1.2 Anchor-and-Delta

The session's *cumulative* usage comes from a hybrid of provider-reported usage and the
heuristic estimate — the **Anchor-and-Delta** method:

```
Total = Baseline + max(0, CurrentSurfaceTokens − AnchorSurfaceTokens)
```

- **Anchor** is captured on each successful LLM call: the request envelope, the exact set of
  surface nodes sent, the heuristic price of the assistant's output, and the provider usage
  (`input` / `cache_read` / `cache_write` / `output`).
- **Evaluate** when the current envelope still matches the anchor: the `Baseline` is the
  provider sum if it covers the estimated anchor, otherwise the estimate (so a provider that
  under-reports never drives usage to zero); `delta` is the growth of the surface since the
  anchor, clamped to `≥ 0`.
- **No anchor / envelope changed** (e.g. the system prompt or tool schemas changed):
  `Baseline = price(envelope) + CurrentSurfaceTokens`, `delta = 0`.

The `Meter` folds usage in two steps, matching the streaming loop: `observe_usage` records
the in-flight round's usage when the round's `Finish` chunk arrives, and `commit_usage`
folds it into the cumulative projection once per response.

The streamed request must ask for usage explicitly (`stream_options.include_usage = true`);
OpenAI-compatible endpoints omit it from a stream otherwise, leaving the Anchor unavailable.
Because the `finish_reason` chunk is emitted **before** the usage-only trailer (`choices: []`),
the SSE decoder holds the round's `Finish` until that trailer — or the end of the stream — so the
provider counts are never dropped. Endpoints differ on where the counts ride: some put the
usage object on the `finish_reason` chunk itself and send `"usage": null` on the deltas, which
the decoder treats as "no usage yet". Provider-specific bucket names are accepted too — the
`prompt_cache_hit_tokens` name some providers use maps onto `cache_read_tokens`, so a cached prompt is not counted as
fresh input.

### 1.3 Three projections

One `Meter` owns three independent projections, all readable through the engine:

1. **Token Usage Projection** (`UsageProjection`) — cumulative buckets
   `uncached_input`, `output`, `cache_read`, `cache_write`. A retry keeps the failed
   attempt's tokens in the cumulative totals but resets the active-attempt slot. This is the
   whole-session "context used" number the status bar renders.
2. **Context Pressure Projection** (`PressureProjection`) — `pressure_ratio =
   current_context_tokens / context_window` (≥ 1.0 = over budget), `projected_tokens =
   free space`, and the `current_tokens` being measured. This drives the "context full"
   meter and the compaction trigger.
3. **Shadow-Price Protocol** — every surface *replace* is immediately preceded by a
   `CompactionSummary`/`CompactionPrune` whose `shadowed_price` is the exact heuristic cost
   of the nodes it shadows. Folding is **O(1)**: `Σ = Σ − shadowed_price + price(replacement)`,
   with no log re-pricing (Invariant #4).

```rust
let meter = Meter::new(context_window);
meter.update_context(system_prompt, tool_schemas, &messages); // re-price prompt-side context
meter.observe_usage(&finish.usage);   // round ends
meter.commit_usage();                  // fold into the cumulative projection
let pressure = meter.context_pressure();     // PressureProjection
let used = meter.cumulative_usage();          // UsageProjection (uncached/input/cache/output)
```

## 2. Compaction — `harness-compaction`

When the pressure exceeds `threshold_ratio` (default **0.80** of the window),
`harness-compaction` compresses the oldest conversation into a checkpoint, shrinking the
surface while preserving the most recent context verbatim. It runs in **two stages**.

### 2.1 Policy

| Field | Default | Meaning |
|---|---|---|
| `threshold_ratio` | `0.80` | trigger at ≥ 80% of the context window |
| `retain_ratio` | `0.16` | preserve the most-recent 16% of the window verbatim |
| `retain_tokens` | `None` | explicit override of the retain budget |
| `max_tokens` | `8192` | summarization generation limit |
| `compaction_retries` | `1` | extra summarization attempts if still over threshold |
| `max_overflow_retries` | `1` | recovery budget on a context-overflow error |

### 2.2 Triggers

1. **Pre-step pressure** — checked before every model step in the orchestrator (the common
   path).
2. **Overflow recovery** — on a `ClientError::ContextOverflow` from an LLM call: force a
   compaction, then retry the request.
3. **Manual** — an explicit `POST /api/session/compaction` command when the agent is idle.

### 2.3 Stage 1 — deterministic pruning

Scan the surface for `tool`-role nodes. Any tool result longer than **50 000 code points**
is truncated in place: keep the first **1000** code points, a marker
`\n[... tool output truncated: N characters removed ...]\n`, and the last **1000**, sliced by
`.chars()` so multibyte and surrogate-pair characters are never split. It emits
`CompactionPrune` (shadowed seq + shadow price) then a `replace` op, and re-measures — if the
context is now **below** threshold it **skips Stage 2 entirely** (no model call).

### 2.4 Stage 2 — model-driven range compaction

1. **Range selection + tool-pairing invariant.** Walk the surface **backwards** from the tail
   accumulating heuristic tokens until ≥ the retain budget, then **decrement** the cut until
   it lands at a balanced boundary — never between an `AssistantMessage` (with
   `tool_calls`) and its matching `ToolResult` (matched by `tool_call_id`). The candidate span
   is `head ..= balanced cut`.
2. **Compaction lock.** Emit `CompactionStart { uuid, turn }`. A second compaction that finds
   an unmatched `CompactionStart` already present is rejected as **busy** (no concurrent
   compaction).
3. **Prefix-cache-aligned summarization.** Replay the active system prompt, active tool
   schemas, and the shadowed-range messages **verbatim in original order** to keep the
   provider's warm KV-cache; append the strict summarization directive as a final user
   message. A prior `<compacted-summary>` is merged (newer info folded into one consolidated
   checkpoint) rather than copied forward.
4. **Shrink verify + atomic commit.** Price the summary; **error** if
   `summary_price ≥ route_price(shadowed range)`. If OK, emit `CompactionSummary`, frame it in
   `<compacted-summary>` tags, emit a user message with a `replace` op spanning the
   compacted range, then emit `CompactionEnd`. **Any** failure still emits
   `CompactionEnd { error }` so the lock is never leaked.

```rust
let engine = CompactionEngine::with_defaults(); // or CompactionEngine::new(policy)
if engine.over_pressure(&meter) {
    match engine.run(&mut log, &mut meter, summarizer, turn) {
        Ok(outcome) => { /* outcome.summarized / outcome.pruned */ }
        Err(CompactionError::Busy) => { /* another compaction is in flight */ }
        Err(CompactionError::NotShrinking { .. }) => { /* summary didn't shrink; rejected */ }
        Err(CompactionError::Summarization(reason)) => { /* summarizer failed */ }
    }
}
```

## 3. Dynamic context injection — `harness-context`

The static system prompt is assembled **once per step** and then held fixed so the
provider's warm KV-cache is never invalidated. Everything that changes while a turn runs is
injected instead as a **user message onto the surface**:

- **System-prompt assembly** — an ordered registry of prompt sections sorted by
  ascending priority, concatenated, with `{{variable}}` placeholders interpolated
  against a per-call variable registry. The app registers the base prompt as the
  `-1000` `core` section (`harness-core`), so it renders first; the registry is the
  extension point for further sections.
- **Dynamic projection** — a retained snapshot of volatile telemetry (background jobs,
  sandbox status). On change it appends an attributed "runtime context" user message; if
  cleared it appends a canonical "no longer apply" message; if unchanged it appends nothing
  (a **0-token no-op**). The static prompt is never mutated.
- **Workspace instructions** — at startup it loads `AGENTS.md` / `CLAUDE.md` /
  `.agents/rules/*.md` and injects them as a baseline user message before Turn 1; it then
  re-projects (a line-level diff) whenever an instruction file changes during a turn.
- **Temporal anchoring** — per step boundary it samples the clock, resolves a timezone
  (caller param or system default), and injects:
  `Time sampled while preparing turn {t}, step {s}: <utc>  Elapsed since the preceding step context: <n>s.`

`ContextEngine` is the facade the step loop drives; each apply method returns whether it
actually appended a message, so notifications fire only on real changes.

## 4. The orchestrator step loop — `harness-core`

The orchestrator drives a session through a **7-step lifecycle** over the event-sourced
`SessionEngine` (`harness_httpd::engine::SessionEngine`, held behind `Arc<Mutex<…>>` in the
cloneable `SessionBridge`). One step produces one streamed round; the loop repeats while the
assistant requests tool calls.

```text
TurnStart
  │
  ├─ append_user                       (the user's message)
  │
  StepStart ─────────────────────── per step ─────────────────────────
  │   project_dynamic(None)          project runtime telemetry (0-token if unchanged)
  │   anchor_step()                  inject the temporal time/elapsed message
  │   run_compaction()               compress if over pressure (pre-step trigger)
  │
  ├─ stream_with_model               the LLM round
  │     ├─ record Thinking / Content / ToolCall / ToolCalls chunks (folded into rows)
  │     ├─ observe_usage(Finish)      Anchor-and-Delta anchor point
  │     └─ execute tools, record ToolResult → More → loop
  │
  commit_usage                        fold the round's usage into the cumulative projection
  TurnEnd { finished | stopped | error }
```

`record` (not just `emit`) is the key: each event is folded into the session's visible
`rows` as well as broadcast, so the conversation — including thinking and content still
streaming — is persisted. A page reloaded mid-stream re-renders that exact conversation from
the snapshot instead of losing it.

## 5. Persistence — `harness-database`

A session is one YAML file (`database-dir/<wp_uuid>/session_<uuid>.yaml`) whose `events`
field is the full event log. It is persisted **after each completed turn**. On load the log
is rebuilt with `EventLog::from_events(&events)`, which replays every event to reproduce the
exact same `Surface`, `resolve` transcript, and lock state. Because every seq is preserved
and new appends start above the stored maximum, a session survives a restart **and** keeps
accepting fresh turns without seq collisions. Forking a session re-sequences the copy onto a
fresh contiguous namespace and remaps its shadowing references so it replays identically.

Each committed response also appends a log-only `UsageCommit` event. `restore` **re-folds** those
events into the meter's cumulative projection, so the status bar's numerator is identical before
and after a restart — this is what makes Invariant #1's "token metrics match" true rather than
merely asserted.

## 6. The API surface

`harness-httpd` exposes the runtime over HTTP and websockets:

- `GET /api/session/occupancy?session_id=…` — the context occupancy snapshot (window,
  pressure, projected free space, and the system/tool/conversation token breakdown). 404 for
  an unknown session.
- `POST /api/session/compaction` — `{ "session_id": … }` runs a manual compaction pass on a
  live session when the user asks (the engine still gates it behind pressure). Unknown
  sessions return `{"status":"error",…}`.
- `GET /api/session` and `WS /ws` — the snapshot and live `SessionEvent`s, including
  `ContextPressure` (update the meter), and the lifecycle `CompactionStart` / `CompactionPrune`
  / `CompactionSummary` / `CompactionEnd`.

The `SessionBridge` delegates every one of these to the engine: `append_*`, `project_dynamic`,
`anchor_step`, `run_compaction`, `observe_usage`, `commit_usage`, `occupancy`, and
`snapshot`.

## 7. The context-occupancy status bar

The conversation panel's **status bar** (`frontend/src/ConversationPanel.jsx`) is a
before-compaction readout of how full the session's context is:
`3,231 used · 262,144 context · 1%`. It turns red
(`conversation-panel__statusbar--over`) once the occupancy reaches the 0.80 compaction
threshold — so the user sees context pressure before it actually fires.

**The numerator is the context occupancy, not the cumulative billed usage.** The two
answer different questions: the *occupancy* is what the next request's prompt-side
context holds — the system prompt, the tool schemas, and the transcript (injected
context included) — so it belongs beside the window and its percentage means "how full
is the window". The *cumulative projection* sums what the provider billed across every
request; because each request re-sends the whole prompt, it grows without bound and
would climb past the window on a long session, turning the bar red while the window is
nearly empty. The cumulative totals are still metered, persisted (`UsageCommit`) and
exposed on the `Session` snapshot as `usage` — they are simply not the window readout.

The occupancy is priced by `harness-metering` from the **real envelope**: the backend
boots each engine with the configured system prompt and the registered tool schemas
(`SessionEngine::engine_factory`, wired by `harness-core`), so the number — and the
pressure the compaction trigger rides on — reflects what is actually sent. Pricing a
placeholder prompt and no tools under-counted every request by thousands of tokens.

The data flows from the backend's `Session` snapshot: `pressure_tokens` is the
numerator and `context_length` (the meter's context window) the denominator.
`ConversationPanel` reads both through `useSession(client, sessionId)` and formats them
with thousands separators.

**The readout is live.** The snapshot alone would freeze the bar at whatever was true
when the websocket connected, so the backend also broadcasts, as metadata (never a row):

- `SessionEvent::ContextPressure { current_tokens, context_window, … }` whenever the
  priced occupancy moves — a step appending context, an injection, a compaction, or a
  window change. `commit_usage()` re-prices *before* broadcasting, so the live number
  always describes the transcript as it now stands.
- `SessionEvent::Usage { usage, context_length }` once per committed response (and from
  `set_context_window()`), which carries the window and the cumulative totals.

The client folds `current_tokens` into the session's `pressureTokens` (and the window
into `contextLength`) in `_onMessage`, so the bar moves with the turn and with
compaction, with no reload. The snapshot stays the source of truth on (re)connect; the
events only carry the same quantities forward.

**The backend resolves the denominator** — one place, `SessionHub::resolved_context_window`,
so the meter (compaction's trigger), the snapshot (the bar) and the agent's view can never
disagree. Most specific first:

- **`--force-ctx-size`** — the operator's override wins over everything.
- **Saved per-model settings** — the `models-settings.yml` entry for the session's model;
  when the session has no model override, for the **configured agent model** (what it
  actually runs on). This is the entry the Settings modal writes.
- **The provider registry** — the `/models` mirror supplies a `context_length` (or
  `max_model_len`) for a model the operator has not configured. The registry is warmed at
  startup and cached, so it is available without a round-trip.
- **The route's advertised window** — the window the session's own provider advertises for the
  session's own model, when the operator has saved nothing for that route. A session with no route
  (no provider or no model) has nothing to look up and falls to the default below; it cannot run a
  turn at all, because the harness keeps no default model and will not borrow another route's
  window.
- **`DEFAULT_CONTEXT_WINDOW` (128 000)** — when nothing knows the model.

Every session's resolution is logged when it comes live
(`session <id> context window: <n> tokens (session model …, configured model …)`), so a
window that looks wrong can be diagnosed from the log without a rebuild.

The window is applied when a session is brought live, on every turn, and again whenever a
setting is saved/deleted or the provider registry is (re)read — each application broadcasts
`Usage`, so an open page's denominator moves immediately, with no turn and no reload.

The client keeps a per-model map from `GET /api/models` (`loadModels`, best-effort) and
prefers it for a session with an explicit model, falling back to the snapshot's
`context_length` — which now carries the same resolved value. The bar renders the readout
only once it has a denominator (and a nonzero occupancy), so a backend predating metering
shows just the message count — which itself counts *messages* (the human's plus the
agent's replies), never the internal thinking/tool rows.

## 8. Verification invariants

Each invariant is covered by a named test (see [`docs/testing.md`](testing.md)):

| # | Invariant | Test |
|---|---|---|
| 1 | **Replay determinism** | `harness-surface::replay_reproduces_the_same_surface`, and — for the token half — `harness-httpd::engine_restores_cumulative_usage_from_the_log` plus `harness-metering::restore_committed_usage_rebuilds_the_cumulative_without_anchoring` |
| 2 | **Tool-pairing integrity** | `harness-compaction::cut_never_splits_a_tool_pair` |
| 3 | **Prefix-cache locality** | `harness-compaction::prior_summary_is_folded_into_the_prompt` (the summarization prompt re-sends the current system prompt, tool schemas, and shadowed range in original order) |
| 4 | **Shadow-price conservation** | `harness-metering::shadow_price_fold_keeps_estimate_exact_for_unchanged_prompt` (the O(1) fold leaves the Anchor-and-Delta estimate exact, matching a full re-price) |

## 9. Where the code lives

| Subsystem | Crate | Entry point |
|---|---|---|
| Event log & surface | `harness-surface` | `EventLog`, `Surface`, `Event` |
| Context usage | `harness-metering` | `Meter` (`observe_usage`, `commit_usage`, `context_pressure`, `cumulative_usage`) |
| Dynamic context | `harness-context` | `ContextEngine` (`project_dynamic`, `anchor_step`, `interpolate`) |
| Compaction | `harness-compaction` | `CompactionEngine::run` (`over_pressure`, `CompactionPolicy`) |
| Step loop & engine | `harness-httpd` + `harness-core` | `SessionEngine`, `SessionBridge`, `drive_loop` |
| Persistence | `harness-database` | `Database`, `Session` (YAML `events`), `EventLog::from_events` |
| Status bar render | `frontend` | `ConversationPanel` (`usage`, `contextLength`) |
| Model registry | `frontend` | `client.js` (`loadModels`, `getContextLength`) |
