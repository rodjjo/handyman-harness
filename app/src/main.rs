//! Entry point for the `handyman-harness` application.
//!
//! `handyman-harness` has no intelligence of its own: it is a thin layer that wires
//! the harness libraries together and serves the front end. In particular it:
//!
//! 1. **wires the configuration** — `harness-client` initializes `harness-config`
//!    (which parses the CLI args with `clap` and resolves each value as
//!    arg → `RDH_*` env var → `config.yml`, read-only);
//! 2. **builds the OpenAI-compatible [`OpenAiClient`]** from the agent settings
//!    resolved by `harness-config`; and
//! 3. **hands both to `harness_core`** (dependency injection) so the core can
//!    manage the config, the client, and `harness-httpd`, register the harness's
//!    tools (`read_file` from `harness_filesystem_tools`), and run the
//!    tool-calling loop.
//!
//! The orchestrator (`harness-core`) owns the agent session and the
//! tool-calling loop. It spawns `harness-httpd` (which serves the frontend plus
//! the chat API and websocket) and then drives the loop: user messages arrive
//! via `POST /api/chat`, the core streams the agent's reply (thinking and
//! content) to the browser over a websocket, and the whole conversation is
//! kept in the shared [`SessionBridge`](harness_httpd::SessionBridge) so a
//! reloading page can re-render it.
//!
//! On startup the application resolves the log level from the config and installs
//! `harness-log`, the stdout backend for the standard `log` facade. Every harness
//! component then logs with `harness_log::info/component` / `.warn` / `.error` /
//! `.debug`, producing lines of the form `YYYY-MM-DD - [component] - LEVEL -
//! message`.
//!
//! ```mermaid
//! flowchart TD
//!   B["browser"] -->|"served by"| H["harness-httpd"]
//!   B -->|POST /api/chat| C["harness-core"]
//!   R["handyman-harness"] --> "harness_config (unified config)"
//!   R --> "harness_client (OpenAI transport)"
//!   R --> "harness_core (session + loop)"
//!   R --> "harness_filesystem_tools (read_file/glob/grep/edit)"
//!   R --> "harness_bash_tools (bash)"
//!   R --> "harness_goals (decision backend + add_goal_tools)"
//!   C -->|drives| Ck["harness_client (OpenAI)"]
//!   C -->|executes| T["filesystem + bash tools"]
//!   C -->|drives goal rounds| G["harness-goals (round driver)"]
//!   C -->|writes| SH["SessionBridge (shared state)"]
//!   SH -->|snapshot + events| H
//!   Ck -->|"talked to"| A["OpenAI-compatible agent"]
//!   Hc["harness-client"] -->|reads config from| HC["harness-config"]
//!   H -->|reads config from| HC
//!   ```

use clap::Parser;
use harness_client::{Config, ConfigArgs, OpenAiClient, init_config};
use harness_core::HarnessCore;
use harness_goals::{DriverError, GoalDecider, GoalSnapshot};
use harness_httpd::SessionHub;
use harness_log::LogLevel;
use std::error::Error;
use std::sync::Arc;

/// The handyman-harness application: serves the front end and wires the harness agent
/// libraries together through `harness-core`.
#[derive(Parser, Debug)]
#[command(
    name = "handyman-harness",
    about = "Serves the front end and wires the harness agent libraries through harness-core.",
    version
)]
struct Cli {
    /// Bind + agent settings, managed by `harness-config`
    /// (arg → `RDH_*` env → `config.yml`, read-only).
    #[command(flatten)]
    config: ConfigArgs,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let cli = Cli::parse();

    // `harness-client` initializes `harness-config` from the CLI args and produces
    // the configuration reader that everything else consumes (bind settings, agent
    // host/port/model, tool root, system prompt). The config file is read-only.
    let config = init_config(cli.config.clone())?;

    // Install the stdout logger now that the log level is resolved from the
    // configuration (arg → `RDH_*` env → `config.yml` → default). `harness-log`
    // is a backend for the standard `log` facade and is a no-op everywhere until
    // it is installed here. A typo in the level is warned about and ignored so a
    // misconfiguration never aborts startup.
    let level = match LogLevel::parse(config.log_level()) {
        Ok(level) => level,
        Err(reason) => {
            eprintln!("harness-log: {reason}; defaulting to 'info'");
            LogLevel::Info
        }
    };
    if let Err(e) = harness_log::init(level) {
        eprintln!("harness-log: {e}");
    }

    // Build the orchestrator via dependency injection: four factories hand
    // `harness-core` the config reader, the OpenAI-compatible client, the httpd
    // server, and the goal-decision backend. `harness-core` decides when and how to
    // run each.
    let mut core = HarnessCore::create(
        // make-config: resolve the harness-config reader from the CLI args.
        || Ok::<_, String>(config.clone()),
        // make-httpd: serve the frontend, the multi-session chat API, and the
        // websocket. The hub (owned by harness-core) is shared with the server.
        |_httpd_cfg: Config, hub: SessionHub| harness_httpd::serve(_httpd_cfg, hub),
        // make-goal-decider: evaluate a goal against the conversation by asking the
        // agent. It is built **per turn** from the client and model that turn runs on,
        // so a decision goes to the session's own provider — the harness keeps no
        // default model and no single client to share.
        Arc::new(|client: &Arc<OpenAiClient>, model: &str| -> Arc<dyn GoalDecider + Send + Sync> {
            // `complete_decision` is a synchronous trait method, but the decision call
            // is async; capture the runtime handle (available because `create` runs
            // inside the `#[tokio::main]` runtime) so we can block on it here.
            let handle = tokio::runtime::Handle::current();
            Arc::new(AppGoalDecider { client: Arc::clone(client), model: model.to_string(), handle })
        }) as Arc<dyn Fn(&Arc<OpenAiClient>, &str) -> Arc<dyn GoalDecider + Send + Sync> + Send + Sync>,
    )?;

    // Register the harness's filesystem tools (`read`, `write`, `edit`). Each session's
    // tools resolve their base directory from that session's workspace `path` (created
    // through the workspace API); the read-before-write / CAS observation policy is
    // enforced per session. There is no process-global tool root.
    core.add_filesystem_tools()?;
    // The `bash` tool runs commands in an isolated `bash -c` subshell; the session's
    // workspace root sets the subshell's working directory and SYSTEM_WORKSPACE_ROOT.
    core.add_bash_tools()?;
    // The agent's virtual-machine tools (`create a machine, drive its tty`). Which workspace may
    // use them is the workspace's own `vm` switch (`specs/qemu-vms-specs.md`), applied when a
    // session's tool list is built — not here.
    core.add_vm_tools()?;
    // The agent's container tools (`container_run`, `container_list`, …) and, for an
    // **image-administrator** workspace, the four store-facing ones
    // (`specs/feature-sandboxed-containers.md` §8.4). As with the machines, the workspace's own
    // `containers`/`image_admin` switches decide which of them a session is offered: the whole set is
    // registered, and the filter applied when a session's tool list is built withdraws the rest.
    core.add_container_tools()?;
    // The goal tools resolve the session's goal system from the caller's session id
    // via the hub harness-core already owns, so they are session-scoped.
    core.add_goal_tools()?;
    // The agent's task list (`todo_write`): whole-list snapshots on the session log,
    // surfaced live to the UI. The deployment decides whether several tasks may be
    // `in_progress` at once (`--allow-parallel-in-progress`).
    core.add_todo_tools(config.allow_parallel_in_progress())?;
    // The skills tools (`skill`, `skill_suggest`): the workspace's enabled skills are
    // summarised in the system prompt, and the model loads one on demand — or proposes a
    // new one for the operator to review in the notebook's Skills tab.
    core.add_skill_tools()?;
    // The MCP bridge: every server declared in `mcp-servers.yml` is connected, and the tools
    // it publishes are registered as native `mcp__<server>__<tool>` tools. A deployment whose
    // configuration is ambiguous, or whose `failOnStartupError` server cannot start, is refused
    // here — before the HTTP server opens.
    core.add_mcp_tools().await?;
    // The user-question tool (`ask_user_question`): the model may pause the turn to
    // ask the single connected browser a structured question. The session parks the
    // question and the turn resumes when the user answers (or aborts); the composer's
    // toggle lets the user refuse questions while away.
    core.add_user_question_tools()?;
    // The web-fetch tool (`web_fetch`): one URL per call, over an SSRF-guarded, address-pinned
    // transport, returned as sanitized markdown under an untrusted-content banner. The bounds
    // (timeout, byte/character caps, redirect budget, user agent) are deployment policy — the
    // model's schema has a single `url` argument — and `--no-fetch` leaves the tool unregistered
    // so the model never sees it.
    if config.webfetch() {
        core.add_webfetch_tools(harness_core::webfetch_limits(&config))?;
    }

    harness_log::info(
        "handyman-harness",
        format!(
            "harness wired: {} tool(s) registered (bind {}:{}, log level '{}'; providers are configured in models-settings.yml)",
            core.tool_names().join(", "),
            config.ip(),
            config.port(),
            config.log_level()
        ),
    );

    // Run the orchestrator: it spawns `harness-httpd` and then drives the agent
    // loop until the process is stopped.
    core.run().await?;

    Ok(())
}

/// The goal decision backend wired by the app. It is a thin transport over
/// [`OpenAiClient::chat_completion`]: it runs the decision request
/// (`harness_goals::driver::build_request`) against the conversation and returns the
/// raw decision JSON, leaving the parse + verdict logic to `harness-goals`.
///
/// The [`GoalDecider`](harness_goals::GoalDecider) trait method is synchronous, so it
/// captures the runtime handle and blocks on the completion call.
struct AppGoalDecider {
    client: Arc<OpenAiClient>,
    /// The model the decision call runs: the session's own, decided by the drive loop that builds
    /// this decider for its turn.
    model: String,
    handle: tokio::runtime::Handle,
}

impl harness_goals::GoalDecider for AppGoalDecider {
    fn complete_decision(
        &self,
        goal: &GoalSnapshot,
        conversation_summary: &str,
        latest_turn: &str,
    ) -> Result<String, DriverError> {
        let messages = harness_goals::driver::build_request(goal, conversation_summary, latest_turn);
        // The trait method is sync, but the driver calls it from inside the async turn
        // loop. `block_in_place` exits the runtime context for the closure's duration
        // (handing this worker's tasks to another thread), so the nested `Handle::block_on`
        // is legal. Without it, `block_on` panics with "Cannot start a runtime from within
        // a runtime", which kills the session's drive task and closes its turn channel.
        // `Box::pin` keeps the future `Unpin`.
        // **Retried like every other request to this provider** (`harness_client::retry`): the monitor
        // is a model call on the same endpoint as the work it monitors, and a connection failure here
        // used to end the autonomous drive — the goal stayed Active, the agent did nothing, and the
        // operator saw a goal that looked finished. This decider is not a turn (there is no stop to
        // poll), so it awaits the schedule's waits.
        let response = tokio::task::block_in_place(|| {
            self.handle.block_on(Box::pin(self.client.chat_completion_with_retrying(
                &messages,
                None,
                None,
                &self.model,
                harness_client::RetrySchedule::default(),
            )))
        })
        .map_err(|e| DriverError::Decider(e.to_string()))?;
        let text = response
            .choices
            .first()
            .and_then(|choice| choice.message.text())
            .unwrap_or("")
            .to_string();
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression for the goal-decider panic: `complete_decision` is a *sync* trait
    /// method, but the round driver calls it from inside the async turn loop. It used to
    /// call `Handle::block_on` directly and panic with "Cannot start a runtime from within
    /// a runtime", which aborted the session's drive task and closed its turn channel (so
    /// every later `POST /api/chat` failed with "channel closed"). It now bridges with
    /// `block_in_place`, making the nested `block_on` legal. This drives the exact call
    /// path from an async (multi-thread) runtime and asserts it *returns* (Err) instead of
    /// panicking.
    ///
    /// The endpoint has to **answer**, and answer something that is not worth retrying: a dead port is
    /// a *connection* failure, which the decider now retries for ever on the harness's schedule
    /// (`harness_client::retry`) — pointing this test at one used to hang it. A 401 is an answer (the
    /// key), so the call returns at once and the bridge is what is being tested.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goal_decider_blocks_on_the_agent_without_panicking_in_a_runtime() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = listener.local_addr().expect("the address");
        let (served_tx, served_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the decision request");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"error":{"message":"invalid api key"}}"#;
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = served_tx.send(());
        });

        let client = OpenAiClient::new(format!("http://{addr}"));
        let decider = AppGoalDecider {
            client: Arc::new(client),
            model: "test-model".to_string(),
            handle: tokio::runtime::Handle::current(),
        };
        let (goal, _event) = harness_goals::GoalSystem::new().create("regression", 5).expect("create goal");
        let result = decider.complete_decision(&goal, "", "turn");
        assert!(result.is_err(), "an agent that answers 401 yields Err, not a panic");
        served_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the stub answered the request");
        server.join().expect("the stub ends");
    }
}
