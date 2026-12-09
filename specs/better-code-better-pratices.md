# Better Code, Better Practices

## Purpose

This is a **refactoring guide**, not a request to change runtime behavior. The goal is to make the code easier for a person to find, understand, review, and safely change. No source-code changes are authorized by this document; each refactor should be a separately reviewed, behavior-preserving change.

The project already has useful boundaries: Rust crates are organized around products, the frontend uses named components, and several large areas have already been extracted (`harness-httpd::engine`, `project`, `provider`, `skills`, `vm`, and `display_backend`, for example). Improve those boundaries incrementally rather than replacing them with a new architecture.

## What the survey found

The figures below are approximate line counts from this checkout, including comments and (where noted) inline tests. They are **signals for review**, not a maximum-file-size rule.

| Area | Example | Approx. lines | Human cost |
|---|---|---:|---|
| HTTP server | `internal_libs/harness-httpd/src/lib.rs` | 13,597 | Session models, bridge/hub, listener/TLS/static handling, route registration, handlers for many resource domains, websocket code, and a large test module coexist at the crate root. The inline `tests` module begins around line 5,691 and occupies a substantial part of the file. |
| Orchestrator | `internal_libs/harness-core/src/lib.rs` | 5,754 | Startup/wiring, tool registration, session-driving loops, goals, notices, questions, and tests are difficult to survey as one module. |
| Docker API | `internal_libs/harness-docker-admin/src/api.rs` | 3,843 | Route construction and handlers for images, containers, exec/archive, builds, volumes, events, and stats share one file. |
| VM lifecycle | `internal_libs/harness-qemu/src/manager.rs` | 4,662 | Machine lifecycle, image/recipe operations, console, networking, and several orchestration paths accumulate in one manager module. |
| Persistence | `internal_libs/harness-database/src/lib.rs` | 3,086 | Data models, validation, migrations/compatibility, persistence operations, and tests are coupled in one large module. |
| Container lifecycle | `internal_libs/harness-docker-containers/src/manager.rs` | 2,747 | State changes, process lifecycle, ports/network, health, archives, cleanup, and tests share the manager module. |
| Dockerfile build | `internal_libs/harness-docker-build/src/lib.rs` | 2,559 | Stage state, instruction execution, context copying, remote `ADD`, config/history, layer commits, and cache coordination are concentrated in the build engine. |
| Runtime helper | `internal_libs/harness-docker-containers/src/bin/harness-container-exec.rs` | 2,218 | Argument parsing, user-namespace setup, mappings, namespace joins, mounts/rootfs, exec, network, archives, and helper-side cleanup are in one executable file. |
| Browser API/state | `frontend/src/client.js` | 3,024 | One `HarnessClient` owns transport, shared state, workspaces, sessions/queues/websockets, containers, VMs/media, providers, skills/MCP, goals, files, and settings. |
| VM dialog | `frontend/src/VmModal.jsx` | 1,208 | Polling, screen/RFB socket lifecycle, console/view controls, machine actions, create/edit forms, and dialog rendering are interleaved. |
| Other UI examples | `ModelSettingsModal.jsx`, `WorkspaceSettingsModal.jsx`, `VmImagesModal.jsx`, `MessageItem.jsx` | 607–874 | Each is a cohesive feature but currently combines data loading, local workflows, validation, and substantial rendering. |

`frontend/src/App.jsx` is about 129 lines and already acts as a small composition root. It is a useful example of what *not* to split merely to make every file smaller.

## Principles for a human-friendly refactor

1. **Split by reason to change, not by line count.** A module should answer a clear question: “Which files define the session websocket protocol?” or “Where is the VM screen lifecycle?” Do not split a coherent 500-line component only to meet a numeric target.
2. **Keep an obvious entry point.** `lib.rs`/`mod.rs` and the default-exported React component should remain easy to find. A reader should be able to start at the facade and follow a short path to the implementation.
3. **Make dependencies point one way.** Route modules may depend on shared application state and domain services; shared state should not import route handlers. Frontend views may call client methods; the API client should not import React components.
4. **Keep external contracts stable during extraction.** Preserve Rust public exports, JSON field names, routes/status codes, event payloads, client method names, and React props. First move code; change behavior only in a separate, explicitly tested change.
5. **Use domain names, not junk drawers.** Prefer `routes/containers.rs`, `session/websocket.rs`, or `vm/useVmScreen.js` over `misc.rs`, `helpers2.rs`, or an ever-growing `utils.js`.
6. **Keep functions about one operation.** A route handler should parse/authorize/delegate/shape the response; a React component should compose a view. Extract meaningful workflows (with names and tests), not every three-line expression.
7. **Keep the why; remove narration.** Comments should explain invariants, security boundaries, kernel/browser behavior, or surprising choices. Comments that paraphrase the next line increase scrolling without increasing understanding.
8. **Prefer explicit types at boundaries.** Use request/response structs and domain enums rather than passing loosely related `serde_json::Value` fields deep into business logic. Keep conversions at the HTTP/serialization edge.
9. **Preserve local reasoning.** A reviewer should not need to read an entire crate to understand a small change. Keep related tests near the behavior or in a clearly named test module, and name tests after the behavior they guarantee.
10. **Do not combine a large move with a behavior change.** A pure extraction should produce a small, reviewable diff and the same tests/outputs. Fixes and feature changes get their own commits and regression tests.

## Recommended refactoring map

### 1. `harness-httpd`: make `lib.rs` a facade and router composition point

This is the highest-value first target: `lib.rs` is ~13.6k lines and already has several sibling modules, so the repository has a working pattern to extend. Preserve `pub mod`/`pub use` compatibility where other crates depend on crate-root names.

A practical first layout is:

```text
harness-httpd/src/
  lib.rs                    # public re-exports, shared AppState/SessionHub facade, router composition
  server.rs                 # bind, TLS, plaintext redirect, serve lifetime
  static_files.rs           # embedded frontend, SPA fallback, safe asset/attachment responses
  session/
    mod.rs                  # public session types/re-exports
    model.rs                # Session, rows, events, snapshot/page DTOs
    bridge.rs               # one live session, event publishing, per-session state
    hub.rs                  # registry, database coordination, session lifecycle
  routes/
    mod.rs                  # router assembly
    chat.rs                 # chat, stop, inbox, session snapshot/page/compaction
    workspaces.rs           # workspace and session CRUD
    project.rs              # tree, text, attachment and file-serving endpoints
    providers.rs            # providers, models, prompt and path restrictions
    containers.rs           # notebook/container API and registry settings
    collaboration.rs        # goals, jobs and user-question endpoints
    desktop.rs              # desktop/RFB endpoints
    websocket.rs            # chat websocket protocol and connection loop
  tests/
    support.rs               # shared fixtures only
    sessions.rs
    workspaces.rs
    containers.rs
    ...
```

Treat that as a destination, not a mandatory file list. Some route groups may be better together or separate after their state dependencies are clear.

**Extraction sequence:**

1. Move the existing inline test module out first, grouped by behavior (session lifecycle, HTTP routes, containers, desktop/websocket). Keep tests that require private details as child unit-test modules; move public-contract tests to `tests/` integration files. Do not turn private fields public just to make an integration test compile.
2. Extract static-file and server/TLS code; it has few dependencies on session internals.
3. Extract resource route groups one at a time. Keep one router composition point and shared response/error helpers; avoid a catch-all handler that hides route ownership.
4. Separate session value types, bridge behavior, and hub coordination only after the callers and synchronization invariants are mapped. `SessionHub` is shared by the orchestrator and route handlers, so keep its public contract small and explicit.

### 2. `frontend/src/client.js`: keep the facade, separate transport, state, and domains

`client.js` is ~3k lines and its `HarnessClient` currently owns both the pub/sub store and many unrelated resource workflows. Its existing comment sections are a useful extraction guide: workspaces/containers, sessions, providers/models, desktop, VMs/media, restrictions/prompt, skills, MCP, project/files, goals, message queues, jobs/questions, and websocket/reconnect handling.

A low-risk destination could be:

```text
frontend/src/client/
  index.js              # HarnessClient facade and compatibility exports
  transport.js          # fetch, JSON/error decoding, URL construction
  state.js              # shared maps, subscriptions, immutable update helpers
  workspaces.js         # workspace settings, images, container admin/socket
  sessions.js           # session CRUD, queue/inbox reconciliation
  sessionSocket.js      # websocket snapshot/event/reconnect lifecycle
  containers.js         # container listing, logs, signals, image/registry calls
  vms.js                 # machine/console/screen API
  vmMedia.js             # upload/download/progress and media metadata
  providers.js           # provider/model settings
  notebook.js            # skills, MCP, goals, jobs, question and project APIs
```

Do not make each method a new file. Group by a domain that changes for a recognizable reason. Preserve `new HarnessClient({ fetchImpl, WebSocketImpl, ... })` injection so offline tests remain deterministic, and preserve existing public methods through the facade while callers are migrated gradually. Keep websocket connection lifecycle separate from the pure state reducers that consume events; this makes reconnection and state transitions reviewable without reading HTTP methods.

### 3. Large React components: separate workflows and view regions

`App.jsx` is already small and declarative; keep it that way. Prioritize `VmModal.jsx` (~1.2k lines), `ModelSettingsModal.jsx` (~874), `WorkspaceSettingsModal.jsx` (~646), and `MessageItem.jsx` (~607).

For `VmModal`, extract the screen websocket/RFB lifecycle into a hook such as `useVmScreen`, polling and selected-machine reconciliation into `useVmStatus`, and the create/edit/list/action regions into components. `VmConsole`, `VmPortsField`, and `VmRecipesModal` already show the intended component style; reuse them instead of adding another competing abstraction. Keep view-only/control state with the screen hook, and keep create-form validation with the form.

For `WorkspaceSettingsModal`, split the general settings, image allow-list table, environment editor, and connection details into focused components. Keep the parent responsible for assembling the patch and coordinating save/error state; keep image selection and environment-row editing local to their respective views.

For `MessageItem`, move rendering by message kind (user, assistant, tool, attachment, error/metadata) into small renderers while preserving the row props, copy behavior, accessibility labels, and memoization boundaries. A component extraction must not recreate every row on every streamed delta.

### 4. Other high-return Rust extractions

- `harness-core/src/lib.rs` (~5.8k): separate startup/wiring from turn driving, and separate user-turn, goal-turn, and background-notice delivery. Keep a narrow `HarnessCore` facade and test the drive loop through its existing injected factories.
- `harness-docker-admin/src/api.rs` (~3.8k): keep route registration in one visible place; move handlers by resource (images, containers/exec/archive, builds, volumes, events/stats) and keep policy decisions centralized. Do not duplicate the TLS/admin-vs-workspace policy in each new file.
- `harness-docker-containers/src/manager.rs` (~2.7k): separate health scheduling, published-port reservations, and process-table/stat collection from lifecycle transitions. Keep one clear state-transition path for start/stop/remove.
- `harness-docker-build/src/lib.rs` (~2.6k): keep orchestration in the builder; extract stage lifecycle, context `COPY`/`ADD`, config/history instructions, and layer commit/cache adapters into domain modules. The parser already lives separately and is a good boundary.
- `harness-container-exec.rs` (~2.2k): keep the binary's `main`/argument dispatch small; move user-namespace mapping, rootfs/mount setup, exec/join, and archive operations into private modules. Keep the `unsafe` syscalls adjacent to the invariants and tests that justify them.

Before splitting `harness-database`, `harness-qemu`, or other large modules, map their public contract and test boundaries; line count alone is not a reason to move a stable, cohesive module.

## Practices for readable changes

### Rust

- Prefer small modules with private implementation and deliberate `pub(crate)`/public re-exports. Do not solve an extraction's visibility error by making every helper `pub`.
- Group a type with the invariant it owns. Keep HTTP DTOs near the route that serializes them unless they are genuinely shared; do not create a catch-all `types.rs`.
- Replace long, repeated `serde_json::Value` field paths at internal boundaries with typed request/state structs where the schema is stable. Convert to/from JSON once at the edge.
- Keep lock acquisition and blocking work visibly separate. Do not hold a global mutex across network, process, or file operations; name the lock's scope and owner.
- Give errors context at the boundary where an operator can act: which operation/path/resource failed and what choice fixes it. Avoid silently swallowing errors and avoid redundant multi-layer string wrapping.

### JSX / JavaScript

- Keep components organized as **state/effects → event handlers → view**; move long-lived effects (polling, sockets, upload progress) into hooks with explicit setup/cleanup.
- Keep presentation components driven by props and callbacks. Avoid passing the entire API client into deep children when a small action/data contract is enough.
- Give a resource one authoritative client/cache owner. Do not duplicate fetched state in the client, a modal, and a panel without a documented reason and reconciliation rule.
- Keep API clients free of JSX and keep components free of raw endpoint construction. Preserve injected fetch/WebSocket dependencies for deterministic tests.
- Split a large JSX return by a meaningful visual/workflow boundary; do not fragment markup into many one-line components that hide the page structure.

### Comments and naming

- Keep comments that explain **why**: permission boundaries, ordering requirements, compatibility, race avoidance, and user-visible trade-offs.
- Remove comments that merely restate the next line or the current UI text; update comments in the same change when behavior moves.
- Name modules after the product concept (`session_socket`, `container_routes`, `useVmScreen`), not a vague size or implementation detail (`misc`, `part2`, `helpers`).

## A safe, reviewable migration plan

1. **Inventory and freeze behavior.** Record which public structs, HTTP paths/bodies/statuses, events, React props, and persisted fields each large module owns. Run the relevant existing test command and save its result before moving code.
2. **Extract one responsibility per change.** Start with the `harness-httpd` test module and server/static-serving code, then routes by resource; next the `HarnessClient` domains; then large UI components; then the Rust managers. Each change should have a before/after boundary map in its commit description.
3. **Keep compatibility facades during migration.** Re-export moved Rust names from existing crate roots and keep a `HarnessClient` facade until all call sites have moved. This avoids broad import churn and makes each diff reviewable.
4. **Add tests at the seam before moving it.** Characterize current response JSON/status, serialized documents, event order, and browser behavior. Then move the test with the implementation or retain an integration test at the public boundary.
5. **Verify each slice before proceeding.** Rust: `cargo test -p <crate>` for the extracted crate, then the workspace gate and `make system-test` for cross-crate/HTTP behavior. Frontend: `cd frontend && npm test`; run the frontend build before Rust because `harness-httpd` embeds `frontend/build`. Use the repo's writable cache under `temp/`.
6. **Review the diff as a move.** Avoid changing names, return shapes, concurrency, error wording, or UI layout in the same commit as extraction. Check `git diff --check`, compare the moved code, and remove dead imports/helpers only after tests prove no caller remains.
7. **Document the resulting ownership.** Update module-level docs and the architecture/testing docs after the code settles; a future maintainer should be able to answer “where does this behavior live?” without searching a monolithic file.

## What this document does not authorize

This document proposes **how** to refactor; it does not authorize changing product behavior, endpoints, persisted formats, security policy, or replacing a framework. It does not require splitting every file or imposing a hard line-count ceiling. Start with the high-coupling files above, measure the review/test impact, and stop when each responsibility has one obvious home.

## Progress

The work happens on the `better-code` branch, one verified slice per commit. (Git forbids a space in a ref
name — `git check-ref-format --branch "better code"` refuses it — so the branch is spelled `better-code`.)

- [x] **Slice 1 — `harness-httpd`: the listener and the static front end left `lib.rs`.**
      `src/server.rs` owns binding, TLS, the `301` plaintext door and the standalone `run`;
      `src/static_files.rs` owns the embedded bundle, the MIME type, the SPA fallback and the traversal
      refusal, with the seven static-serving tests moved beside them. `lib.rs` keeps the facade
      (`pub use server::{check_tls, run, serve}`), the session state and the router: **13,597 → 13,211
      lines**, and the public surface is unchanged. Verified: no warnings, `cargo test -p harness-httpd`
      green (159 unit + 2 integration), workspace gate green, `make system-test` PASS.
- [x] **Slice 2a — the inline test module left `lib.rs`.** `lib.rs`'s `mod tests` (all 145 tests, 7,838
      lines) moved to `src/tests/mod.rs`, leaving `#[cfg(test)] mod tests;` behind: **`lib.rs` 13,211 →
      5,372 lines**, so the production code — session state, router, handlers — is now one file a person
      can actually read. The move is proven, not assumed: 7,165 lines lost exactly four leading spaces,
      673 were byte-identical, and **no other line differs by anything** (the dedent is lexer-driven and
      never touches a line that starts inside a string literal or block comment, so no test expectation
      changed). Still inside the crate on purpose: these tests assert private state, and `tests/` only
      sees the public surface. Verified: no warnings, `cargo test -p harness-httpd` green (159 unit + 2
      integration), workspace gate green, `make system-test` PASS.
- [x] **Slice 2b — `src/tests/mod.rs` grouped by behaviour.** The 7,844-line file became fourteen child
      modules, one per reason to change, with the fixtures every one of them needs left in `mod.rs`
      (**7,844 → 521 lines**): `session_engine` (19 tests) for the log, rows, usage, streaming and paging
      window; `inbox` (12) for the pending queue and stops; `todos` (4); `instructions` (6); `goals` (22)
      for both the engine folding and the REST surface; `questions` (5); `compaction` (7); `desktop` (9);
      `workspaces` (10); `machines` (8); `jobs` (6); `sessions` (22) for the hub and the session-scoped
      routes; `settings` (12); `chat` (3). Split by reading, not by the stale `// ---` headings — they
      covered 11 tests and named retired phases, so they are gone. The engine module is spelled
      `session_engine` because the crate already has a private `mod engine`, and inside a test module of
      that name the path `engine::StubSummarizer` resolves to the test module itself. Helpers used by a
      single module moved with it (the step clock, the shrinking summarizer, the QEMU doubles); helpers
      shared across modules (the router/session builders, the goal and question REST fixtures) stayed in
      `mod.rs` — the sketch's `tests/support.rs` is `tests/mod.rs` in the event, so `lib.rs` still declares
      one `#[cfg(test)] mod tests;`. The move is proven, not assumed: all **7,156 non-blank code lines are
      byte-identical** to the committed original — only the file header prose changed and the eleven stale
      headings were dropped — and the lib target still reports **159 tests**. Verified: no warnings,
      `cargo test -p harness-httpd` green (159 unit + 2 integration), workspace gate green (1,567 passed,
      0 failed, 7 ignored), `make system-test` PASS.
- [x] **Slice 3 — the route groups left `lib.rs`.** `src/routes/` holds one child per resource behind
      the single `router()` that stays in the crate root: `providers` (providers, models, prompt, path
      rules), `workspaces` (list/create/delete/rename and the directory picker), `sessions` (list,
      working list, create, rename/archive/fork, delete), `files` (project tree, text read, image read,
      attachments, byte ranges and streaming), `containers` (notebook, image catalogue and pulls,
      registries, the admin/socket answers), `collaboration` (goals, jobs, user questions), `chat`
      (posting a turn, uploads, the pending queue, snapshot/page/occupancy/compaction), `desktop`
      (status, GPU, start, the VNC websocket) and `websocket` (the resync loop and its envelope).
      `lib.rs` is **5,372 → 3,311 lines**. The router and the helpers every group shares — `api_error`,
      `not_found_body`, `query_param`, `percent_decode`, `not_found` — stay in the root, together with
      the public request data other crates or the tests read (`UploadedImage`,
      `MAX_IMAGES_PER_MESSAGE`, `WorkspaceRequest`, `NameRequest`, `ProviderModel`) and the container
      policy glue `harness-core` calls (`container_workspace_view`, `container_socket_paths`). Each
      group landed as its own verified commit (3a–3g), and each move is a relocation plus `pub(crate)`
      on the handler declarations: the router lines name the new module and every other moved line is
      byte-identical. Verified after every group: no warnings, `cargo test -p harness-httpd` green
      (159 unit + 2 integration), workspace gate green (1,567 passed, 0 failed, 7 ignored),
      `make system-test` PASS.
- [x] **Slice 4 — the session state left `lib.rs`.** Three child modules now own what used to be one
      2,700-line block: `session.rs` (616 lines) the value types — `Session` with its usage, queue,
      compaction, question and composing views, the row model, `SessionEvent` and the row-id counter;
      `bridge.rs` (780) the durable state one live session is driven through, with the inbox, goal and
      todo writes, the snapshot, the event broadcast and the question handshake; `hub.rs` (1,402) the
      live sessions, the workspaces and their persistence, the path policy and the turn queues an
      orchestrator drains. `lib.rs` re-exports the moved names (`pub use session::*;` etc.), so `engine`,
      the tests, the routes and the other crates keep their paths. The only code changes were three
      private declarations that gained `pub(crate)` and, in the hub, a `container_socket_served`
      accessor plus `hub.database()` where a route had reached into the hub's private `db` and
      `container_sockets` fields. **`lib.rs` is 5,372 → 547 lines** — the facade, the router, the shared
      HTTP helpers and the container policy glue. Verified after each of the three sub-moves: no
      warnings, `cargo test -p harness-httpd` green (159 unit + 2 integration), workspace gate green
      (1,567 passed, 0 failed, 7 ignored), `make system-test` PASS.
- [x] **Slice 5 — `frontend/src/client.js` split by domain, behind the same facade.** The 3,024-line
      file is now a 247-line facade: the class keeps the constructor, the pub/sub store and the small
      transport helpers, and one module per domain under `src/client/` is mixed onto the same prototype
      — `workspace`, `container`, `session`, `provider`, `desktop`, `machine`, `vmLibrary`, `settings`,
      `skill`, `mcp`, `file`, `goal`, `queue`, `collaboration` and `stream` — plus `shared.js` for the
      injected `fetch`/`WebSocket` defaults, the session-state shape and the queue/reconnect constants.
      `Object.assign(HarnessClient.prototype, …)` keeps every method name and its bound `this`, so the
      public surface (`HarnessClient`, `client`, `MAX_QUEUED_MESSAGES`, `applyEvent`) and the
      `new HarnessClient({ fetchImpl, WebSocketImpl })` seam are unchanged. The move is proven, not
      assumed: a real JS parser (`rollup/parseAst`) extracted the method ranges and all **148 method
      bodies are byte-identical** at their new homes. Verified: `npm test` green (46 files, 738 tests),
      `npm run build` green, workspace gate green (1,567 passed, 0 failed, 7 ignored),
      `make system-test` PASS.
- [x] **Slice 6a — `VmModal` keeps the manager; its viewer, its poll and its form moved out.**
      `VmModal.jsx` was 1,208 lines and owned the machine polling, the noVNC screen lifecycle, the create
      form and every action; it is now 858. `useVmScreen.js` (184) owns the RFB viewer — its refs and
      effects, the state it reports (`screenState`, `screenError`, `screenRatio`), `focusScreen` and the
      wire half of the controls toggle — `useVmStatus.js` (58) owns the `GET /api/vms` poll, the
      busy/error state and the runner every mutation uses, and `VmForm.jsx` (189) is the create form as a
      pure view over props. A line-level comparison against the previous file finds **only** the new
      imports, the hook call sites, the form's two prop substitutions and the screen guards folded into
      `paneShown` (equivalent on every reachable state); no test file changed. Verified: `npm test` green
      (46 files, 738 tests), `npm run build` green.
- [x] **Slice 6b — the remaining large JSX components.** `ModelSettingsModal.jsx` 874 → 116, a
      composition root over one module per tab (`ProvidersTab` 185, `ModelsTab` 175, `RegistriesTab`
      168, `SystemPromptTab` 103, `PathRestrictionsTab` 142); every tab keeps the loader and the
      save/error state it had, because lifting them into the root would fire each loader when the modal
      opens instead of when its tab is shown. `MessageItem.jsx` 607 → 151, a dispatcher over fourteen
      `rows/` renderers, with `areRowPropsEqual`, `memo(MessageItem, …)` and the row props untouched so
      only the streaming row re-renders. `WorkspaceSettingsModal.jsx` 646 → 245: the settings grid, the
      image table (which owns its selection), the environment editor (which owns its rows and the
      validation) and the two connection lines are their own views, while the parent holds every draft,
      assembles the patch and coordinates save/error — the drafts stay in the parent because the tabs
      unmount when the operator switches, and `maskValues` stays there for the same reason. The loaders
      moved into `useWorkspaceContainerInfo` rather than into the tabs, so the three requests still fire
      when the dialog opens. Verified: `npm test` green (46 files, 738 tests, 30 of them for this modal)
      and `npm run build` green.
- [x] **Slice 7a — `harness-docker-admin/src/api.rs` split by Docker resource.** The 3,843-line Docker
      API surface became 373 lines of route table plus eleven child modules under `src/api/`: `images`
      (717), `containers` (1,150), `exec` (379), `prune` (273), `events` (237), `build` (214), `stats`
      (187), `logs` (182), `volumes` (135), `query` (36) and `errors` (36). `ping`/`version`/`fallback`
      stay beside the router because they change with the route table, and the three public helpers
      `allow_list`/`reference_of`/`scope_of` stay in `api.rs` so their paths do not move. The shared
      query-string helpers went to their own module because four resources use them. The move is proven:
      121 items / 3,370 lines, 118 declarations widened to `pub(crate)`, every other moved line
      byte-identical, and only two orphaned section comments deleted. Verified:
      `cargo test -p harness-docker-admin --all-targets` green (13 + 2 + 25 tests, 0 warnings) and
      `harness-core`/`harness-httpd` still check clean.
- [x] **Slice 7b — the `harness-container-exec` binary split into private modules.** The 2,218-line
      Linux-only helper is now a 399-line `src/bin/harness-container-exec/main.rs` (the doc, the two
      `main`s, the argument parsing and the tests) with seven private modules beside it: `userns` (459),
      `container` (421), `command` (268), `mounts` (228), `join` (211), `terminal` (165) and `archive`
      (136). The binary root moved from `src/bin/harness-container-exec.rs` to the directory-target
      layout so cargo resolves the children; the target name, `CARGO_BIN_EXE_harness-container-exec` and
      the `target/debug/harness-container-exec` path callers use are unchanged. Each `unsafe` call keeps
      its invariant comment and its tests. The move is proven: every removed line is accounted for by a
      moved line, apart from 35 declarations widened to `pub(crate)` (plus the three struct fields and
      `Mount::from_oci`, which siblings now read) and the added `mod`/`use` lines. Verified:
      `cargo test -p harness-docker-containers --all-targets` green (54 + 3 + 18 tests, 0 warnings).
- [x] **Slice 7c — `harness-docker-containers/src/manager.rs`.** The 2,747-line manager is now 1,157
      lines **including its tests** (the production part is ~240: the `ContainerManager` struct, its
      constructor/core and the private internals, with `#[cfg(test)] mod tests` after them) and eight
      modules under `manager/`: `lifecycle` (494) the create/start/stop/remove transitions and the
      sweeps, `processes` (344) the process table and stat collection, `reading` (207) the
      list/get/exec/logs/archive reads, `bundle` (183) the bundle layout and cleanup helpers, `changes`
      (145) the diff walk, `health` (131) the health runner, `volumes` (129) the volume methods and
      `ports` (31) the release half of the workspace network (`release_ports`/`release_network`). The
      modules are children of the module that defines the type, so the private fields stay reachable and
      only 39 method declarations widened to `pub(crate)`. The **leasing** half of the published-port
      path (`network.reserve`/`publish`) stays in `lifecycle`, where the state change takes it, so the
      one state-transition path the plan asked for is intact; `ports` owns only giving a port and an
      address back, which stop and removal both call. The move is proven: apart from those widenings,
      the only differences from the previous file are seven new `impl ContainerManager` wrappers and
      five retired `// ---` section comments. Verified: `cargo test -p harness-docker-containers
      --all-targets` green (54 + 3 + 18 tests, 0 warnings).
- [x] **Slice 7d — `harness-docker-build/src/lib.rs`.** The 2,559-line engine is now a 241-line facade
      over six modules: `build` (1,475: the entry point, `Build` and its stage machine), `config` (346:
      the commit/config/history instructions), `layer` (235: the layer commit and the walk it does),
      `copy` (168: the context `COPY`/`ADD`), `fetch` (142: the remote `ADD` downloads) and `stage`
      (40: the finished-stage/scratch handling). The public paths are re-exported from the root
      (`build`, `commit_container`, `CommitRequest`, `fetch_url_to`), so callers and the untouched
      `tests/build.rs` keep them. Proven: 32 whole items / 2,291 lines relocated byte-identically
      (27 declarations widened to `pub(crate)`, three `FinishedStage` fields widened by hand, and four
      `use` lines added to the test module). Verified: `cargo test -p harness-docker-build --all-targets`
      green (19 + 17 tests, 1 ignored, 0 warnings), matching the pre-change baseline.

