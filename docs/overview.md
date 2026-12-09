# Project overview

`handyman-harness` is a self-hosted agent workspace. The browser talks to an embedded
React UI over HTTPS; the server drives an OpenAI-compatible agent and executes its tool
calls locally in the session's workspace. This page is the map of the features to the
crates that implement them, plus the startup path and the repository layout. The deep
design is in [architecture.md](architecture.md).

## Feature map

The project is a Cargo workspace. The Rust side separates **serving the front end**,
**orchestrating the agent**, and **talking to the agent / running tools**:

- **`harness-config`** — the configuration provider. It parses the CLI args with
  `clap` and resolves each value as **command-line arg → `RDH_*` env var →
  `config.yml`**. The config is **read-only** (the harness never writes it back); it
  abstracts the YAML file so no other crate touches it directly.
- **`harness-httpd`** — the HTTP server library (axum). It embeds the compiled
  frontend and serves the multi-session chat API, the workspace/session/goal/model
  REST surface, and the websocket, owning the live-session hub.
- **`harness-core`** — the orchestrator. It owns the sessions and drives the
  tool-calling loop, but makes no concrete choice about how the config, the client,
  the httpd server, or the goal-decision backend are built — that is injected as
  **four** factory closures. It keeps processing turns on per-session queues that are
  independent of any websocket connection, so the harness keeps running even if the
  browser page is closed.
- **`handyman-harness`** — the thin CLI binary (`app/`). It resolves the unified
  configuration, builds the client and the goal decider, injects them into
  `harness-core`, registers the tool families, and runs the orchestrator.
- **`harness-client`** — the OpenAI-compatible client (non-streaming or streamed as
  Server-Sent Events) plus the tool registry (per-tool timeouts, cancellation,
  background, and parallel execution).
- **`harness-filesystem-tools`** — the filesystem family: `read`, `write`, `edit`,
  `str_replace_editor`, `read_image`, `glob`, `grep`, with the read-before-write /
  version-checked / atomic-write policy.
- **`harness-bash-tools`** — the shell family: the one-shot `bash` and the persistent
  `bash_persistent` (a long-lived PTY, one shell per session), each run through the
  `harness-sandbox-exec` wrapper.
- **`harness-jobs`** — background jobs: the registry behind `bash(run_in_background:
  true)`, and the `job_output` / `job_list` / `job_kill` tools that read and stop one.
- **`harness-webfetch-tools`** — `web_fetch`: **one** http(s) URL, decoded to clean
  text, with the destination-address guard (no loopback, no link-local, no host subnet)
  and the deployment's caps.
- **`harness-user-question`** — `ask_user_question`: the human-in-the-loop handshake,
  with options, multi-select, and the answer threaded back into the turn.
- **`harness-images`** — attachment and `read_image` preparation: one policy (a pixel
  bound, no upscaling, PNG stays PNG, a byte ceiling) before bytes reach the model.
- **`harness-sandbox`** — the per-session capability tiers and the escalation state
  machine the shell families are gated by.
- **`harness-qemu`** — the workspace's **virtual machines** (`../specs/qemu-vms-specs.md`):
  the media library (base disks, installers, firmware), the target disk, the definition
  store, the QEMU argv built from fields, the console — its scrollback **and** the rendered
  terminal window it parses, cleared boot by boot — the per-machine screen, and the recipe book.
- **`harness-qemu-tools`** — the agent's **thirteen machine tools** over that manager
  (`vm_create`, `vm_start`, `vm_stop`, `vm_console_read`/`_write`/`_send`, the four display
  tools, …). There is deliberately **no** tool for the media library or the recipes: filling the
  library and writing the recipes the machines are defined from stay the operator's, in
  the API and the dialogs.
- **`harness-vm-network`** — the machines' **own network**, and the reason no TAP and no
  host interface are involved: a userspace relay answers the frames QEMU writes to a unix
  `socketpair` — DHCP/DHCPv6 and the address book, `vm-<name>` DNS (or the bare machine
  name: a guest's whole means of discovery, since a broadcast has no shared segment to
  cross), a **built-in NTP server** so a guest's clock is right without the
  internet, the NAT table behind the operator's port mappings, and the isolation rules.
- **`harness-vm-display`** — a graphical machine's screen: an RFB (VNC) client written for
  this feature and deliberately independent of the session's own virtual desktop.
- **`harness-display`** / **`harness-display-tools`** — the session's own in-process X
  server and the agent's screen tools over it (`screen_capture`, `pointer`, `mouse`,
  `keyboard`).
- **`harness-goals`** — autonomous goals: a CAS-guarded state machine, a bounded round
  driver, and the model-facing goal tools.
- **`harness-todo-tools`** — the agent's task list (`todo_write`): whole-list snapshots,
  logged as events and shown read-only in the composer.
- **`harness-mcp`** — the **Model Context Protocol** client bridge: external MCP servers
  declared in the database, their tools bridged into the native registry as
  `mcp__<server>__<tool>`, over a scrubbed `stdio` child process or streamable HTTP.
- **`harness-skills`** — global **skills**: reusable procedure packages
  (markdown + frontmatter) the agent discovers through a per-turn catalog and loads on
  demand with the `skill` tool, with agent proposals (`skill_suggest`) staged for human
  review in the Notebook's Skills tab.
- **`harness-agent-instructions`** — workspace instructions (`AGENTS.md` and friends):
  project-root-to-cwd discovery, SHA-1 dedup, a byte budget, and touch-driven deltas,
  injected as durable context.
- **`harness-surface`** — the event-sourced log (`Event`, `EventLog`, `Surface`).
- **`harness-metering`** — heuristic context pricing plus the Anchor-and-Delta token
  usage projection.
- **`harness-compaction`** — the two-stage context compressor.
- **`harness-context`** — prompt assembly, runtime telemetry projection, and temporal
  anchoring.
- **`harness-database`** — YAML persistence (workspaces, sessions,
  `models-settings.yml` — the declared **providers** and their per-model settings — the skill
  library, and the MCP bridge's `mcp-servers.yml`).
- **`harness-tools`** — the abstract `Tool` contract shared by the whole tool stack.
- **`harness-tls`** — TLS for the harness's own server (the pair it serves) plus the
  `handyman-cert` helper that generates a CA, the leaf and the key.
- **`harness-log`** — the shared stdout logging backend.

The front end talks to `handyman-harness` (its REST API and websocket) only; it never
speaks the OpenAI protocol itself. When the agent asks for a tool, the orchestrator
executes it locally, inside that session's workspace.

```mermaid
flowchart LR
  Browser["Browser (embedded frontend)"] -->|"REST + WS"| H["harness-httpd"]
  R["handyman-harness (bin)"] -->|wires| HX["harness-core"]
  R -->|wires| H
  R -->|wires| Hc["harness-client"]
  HX -->|"one drive task per session"| Hc
  HX -->|"turn queues + live sessions"| H
  Hc -->|"POST /v1/chat/completions"| A["OpenAI-compatible agent"]
  A -->|tool_calls| Hc
  Hc -->|"runs locally"| T["filesystem · shell · jobs · vm · screen · goal tools"]
  H -->|"event log"| DB["harness-database"]
  H -->|"metering + compaction"| MX["harness-metering · harness-compaction"]
```

## Startup and tool registration

On start the server resolves its settings, builds the OpenAI-compatible client and
the goal decider, brings the existing sessions up live, and registers the tools — the
filesystem family (`read`, `write`, `edit`, `str_replace_editor`, `read_image`, `glob`,
`grep`), the shell family (`bash`, `bash_persistent` and the background-job tools
`job_output`/`job_list`/`job_kill`), the goal tools (`create_goal`, `get_goal`,
`update_goal`), `todo_write`, the skills pair (`skill`, `skill_suggest`),
`ask_user_question`, `web_fetch`, the **thirteen machine tools** (`vm_list`, `vm_status`,
`vm_create`, `vm_disk_create`, `vm_start`, `vm_stop`, `vm_console_read`,
`vm_console_write`, `vm_console_send`, `vm_screenshot`, `vm_pointer`, `vm_mouse`,
`vm_keyboard`) and the session-screen tools (`screen_capture`, `pointer`, `mouse`,
`keyboard`) — plus every tool the declared MCP servers publish. It then spawns the HTTPS
server and logs a line per component as it comes up.

Tools resolve their base directory from each session's **workspace `path`**, created
through the workspace API. There is no process-global tool root. The VMs' **media library
and recipe book are deliberately not tools**: the agent creates and drives machines, and
the operator fills the library (upload, download from a URL, or import a path on this
machine) and writes the recipes from the dialogs.

See [running.md](running.md) for the configuration, model settings and deployment, and
[architecture.md](architecture.md) for the deep design.

## Project layout

- `app/` — the CLI binary (`handyman-harness`, clap); resolves the config, builds the client, and wires everything into `harness-core`.
- `frontend/` — the React + Vite app; `npm run build` produces `frontend/build`.
- `internal_libs/harness-config/` — configuration provider (clap parsing + arg → `RDH_*` env → `config.yml` resolution; read-only).
- `internal_libs/harness-client/` — the OpenAI-compatible client and tool registry.
- `internal_libs/harness-tools/` — the abstract `Tool` contract shared across the tool stack.
- `internal_libs/harness-filesystem-tools/` — the filesystem tool family.
- `internal_libs/harness-bash-tools/` — the shell tool family (one-shot `bash` + persistent PTY), the `harness-sandbox-exec` wrapper, and the machines'-network join a command can ask for.
- `internal_libs/harness-sandbox/` — the per-session capability tiers + escalation state machine.
- `internal_libs/harness-jobs/` — background jobs: the registry and the `job_*` tools.
- `internal_libs/harness-webfetch-tools/` — `web_fetch`: one http(s) URL, sanitized, with the destination-address guard.
- `internal_libs/harness-user-question/` — `ask_user_question`: the human-in-the-loop handshake.
- `internal_libs/harness-images/` — attachment/vision preparation (one bound, no upscaling, a byte ceiling).
- `internal_libs/harness-display/` — the session's own in-process X server.
- `internal_libs/harness-display-tools/` — the agent's screen tools (`screen_capture`, `pointer`, `mouse`, `keyboard`).
- `internal_libs/harness-qemu/` — the machine manager: media library, disks, definitions, argv, console, screen hub, recipes.
- `internal_libs/harness-qemu-tools/` — the agent's thirteen `vm_*` machine tools.
- `internal_libs/harness-vm-network/` — the machines' network: the socket conduit, DHCP/DHCPv6, DNS, the built-in NTP server, the relay and its NAT table, port mappings, isolation.
- `internal_libs/harness-vm-display/` — the RFB client for a graphical machine's screen.
- `internal_libs/harness-tls/` — TLS for the harness's own server + the `handyman-cert` helper.
- `internal_libs/harness-goals/` — autonomous goals (state machine, round driver, goal tools).
- `internal_libs/harness-todo-tools/` — the agent's task-list tool (`todo_write`) and its log invariants.
- `internal_libs/harness-skills/` — global skills: layout, validation, the per-turn catalog, and the `skill` / `skill_suggest` tools.
- `internal_libs/harness-mcp/` — the MCP client bridge (stdio + streamable HTTP transports, tool naming, and the `harness-mcp-fixture` demo server the tests drive).
- `internal_libs/harness-agent-instructions/` — workspace-instruction discovery, budgeting, and reconciliation.
- `internal_libs/harness-surface/` — the event-sourced log and its derived surface.
- `internal_libs/harness-metering/` — context pricing + Anchor-and-Delta token usage.
- `internal_libs/harness-compaction/` — the two-stage context compressor.
- `internal_libs/harness-context/` — prompt assembly, telemetry projection, temporal anchoring.
- `internal_libs/harness-database/` — YAML persistence (workspaces, sessions, model settings, and the skill library).
- `internal_libs/harness-log/` — the shared stdout logger.
- `internal_libs/harness-httpd/` — the HTTP server library (axum, embeds the frontend, serves the API + websocket).
- `internal_libs/harness-core/` — the orchestrator: owns the sessions and drives the tool-calling loop through injected factories.
- `internal_libs/harness-system-test/` — the end-to-end Rust system-test binary.
- `scripts/system-test.sh` — the end-to-end HTTP test for the offline front end.
- `third_party/yserver/` — the vendored X server core (independent Cargo workspace; see its `README.md`).
- `specs/` — the engineering specifications for the larger features.
- `packaging/` — the launcher, certificate helper and operator README used by the release tarball.
- `licenses/` — third-party license texts and the inventory.
- `temp/config.yml` — the optional YAML config (bind + agent + prompt + log level; read-only, written by the user, git-ignored).
