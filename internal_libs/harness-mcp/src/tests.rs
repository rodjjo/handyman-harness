//! Unit tests for the bridge's pure pieces: declaration validation, tool naming, backoff, and
//! the runtime's view of a declaration it cannot use.
//!
//! The process-level halves (a real child process, a real HTTP endpoint) live in
//! `tests/bridge.rs`, because they need the fixture binary that only an integration test can
//! locate.

use std::collections::BTreeMap;

use harness_database::{Database, McpReconnectConfig, McpServerConfig, McpServers};

use crate::config::{validate, ReconnectPolicy, ServerSpec, Transport};
use crate::naming::{identity_hash, public_tool_name, sanitize, server_of, MAX_TOOL_NAME};
use crate::runtime::McpRuntime;
use crate::server::ServerState;

fn config(id: &str, server_name: &str, transport: &str) -> McpServerConfig {
    McpServerConfig {
        id: id.into(),
        server_name: server_name.into(),
        enabled: true,
        transport: transport.into(),
        command: Some("run-me".into()),
        args: vec![],
        cwd: None,
        env: BTreeMap::new(),
        url: None,
        headers: BTreeMap::new(),
        tool_call_timeout_ms: 60_000,
        fail_on_startup_error: false,
        reconnect: McpReconnectConfig::default(),
    }
}

fn scratch(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-mcp-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

// --- declarations ------------------------------------------------------------

#[test]
fn a_declaration_is_parsed_into_a_launchable_spec() {
    let mut declared = config("github", "github", "stdio");
    declared.args = vec!["-y".into(), "@modelcontextprotocol/server-github".into()];
    declared.env = BTreeMap::from([("GITHUB_TOKEN".to_string(), "${GITHUB_TOKEN}".to_string())]);
    declared.cwd = Some("/srv/tools".into());
    declared.tool_call_timeout_ms = 12_345;
    declared.reconnect = McpReconnectConfig { enabled: true, initial_delay_ms: 250, max_delay_ms: 4_000, max_attempts: 3 };

    let spec = ServerSpec::parse(&declared).expect("a valid declaration");
    assert_eq!(spec.server_name, "github");
    assert_eq!(spec.transport, Transport::Stdio);
    assert_eq!(spec.args.len(), 2);
    assert_eq!(spec.cwd.as_deref(), Some("/srv/tools"));
    assert_eq!(spec.tool_call_timeout.as_millis(), 12_345);
    assert_eq!(spec.reconnect.delay_for(1).as_millis(), 250);
    assert_eq!(spec.reconnect.delay_for(2).as_millis(), 500);
    assert_eq!(spec.reconnect.delay_for(9).as_millis(), 4_000, "the ceiling holds");
}

#[test]
fn the_transport_spelling_is_lenient_about_the_obvious_aliases() {
    assert_eq!(Transport::parse("stdio").unwrap(), Transport::Stdio);
    assert_eq!(Transport::parse(" STREAMABLE-HTTP ").unwrap(), Transport::StreamableHttp);
    assert_eq!(Transport::parse("http").unwrap(), Transport::StreamableHttp);
    assert!(Transport::parse("").is_err(), "a transport is required");
    let err = Transport::parse("carrier-pigeon").unwrap_err();
    assert_eq!(err.field, "transport");
    assert!(err.message.contains("carrier-pigeon"), "{err}");
}

#[test]
fn each_transport_requires_its_own_fields() {
    let mut declared = config("s", "s", "stdio");
    declared.command = Some("   ".into());
    assert_eq!(ServerSpec::parse(&declared).unwrap_err().field, "command");

    let mut http = config("s", "s", "streamable-http");
    http.url = None;
    assert_eq!(ServerSpec::parse(&http).unwrap_err().field, "url");

    let mut relative = config("s", "s", "streamable-http");
    relative.url = Some("internal-service.local/mcp".into());
    assert_eq!(ServerSpec::parse(&relative).unwrap_err().field, "url");

    // The other transport's fields are ignored rather than refused, so switching transports
    // does not need a rewrite of the whole entry.
    let mut both = config("s", "s", "streamable-http");
    both.url = Some("http://127.0.0.1:9/mcp".into());
    assert!(ServerSpec::parse(&both).is_ok());
}

#[test]
fn a_server_name_is_capped_and_restricted() {
    let mut too_long = config("s", "s", "stdio");
    too_long.server_name = "a".repeat(33);
    assert_eq!(ServerSpec::parse(&too_long).unwrap_err().field, "serverName");

    let mut bad_char = config("s", "s", "stdio");
    bad_char.server_name = "git hub".into();
    let err = ServerSpec::parse(&bad_char).unwrap_err();
    assert!(err.message.contains("' '"), "{err}");

    // 32 characters is allowed: it still leaves room in a 64-character tool name.
    let mut longest = config("s", "s", "stdio");
    longest.server_name = "a".repeat(32);
    assert!(ServerSpec::parse(&longest).is_ok());
}

#[test]
fn a_nonsensical_timeout_or_backoff_is_refused() {
    let mut zero_timeout = config("s", "s", "stdio");
    zero_timeout.tool_call_timeout_ms = 0;
    assert_eq!(ServerSpec::parse(&zero_timeout).unwrap_err().field, "toolCallTimeoutMs");

    let mut inverted = config("s", "s", "stdio");
    inverted.reconnect = McpReconnectConfig { enabled: true, initial_delay_ms: 5_000, max_delay_ms: 100, max_attempts: 3 };
    assert_eq!(ServerSpec::parse(&inverted).unwrap_err().field, "reconnect.maxDelayMs");

    let mut zero_delay = config("s", "s", "stdio");
    zero_delay.reconnect = McpReconnectConfig { enabled: true, initial_delay_ms: 0, max_delay_ms: 100, max_attempts: 3 };
    assert_eq!(ServerSpec::parse(&zero_delay).unwrap_err().field, "reconnect.initialDelayMs");

    // A disabled reconnect policy has nothing to be consistent about.
    let mut disabled = config("s", "s", "stdio");
    disabled.reconnect = McpReconnectConfig { enabled: false, initial_delay_ms: 0, max_delay_ms: 0, max_attempts: 0 };
    assert!(ServerSpec::parse(&disabled).is_ok());
}

#[test]
fn duplicate_server_ids_and_namespaces_are_refused_as_a_set() {
    let declarations = vec![
        config("a", "shared", "stdio"),
        config("b", "shared", "stdio"),
        config("a", "other", "stdio"),
    ];
    let issues = validate(&declarations);
    assert_eq!(issues.len(), 2, "{issues:?}");
    assert!(issues.iter().any(|issue| issue.error.field == "serverName" && issue.error.message.contains("shared")));
    assert!(issues.iter().any(|issue| issue.error.field == "id" && issue.error.message.contains("duplicate")));
}

// --- naming ------------------------------------------------------------------

#[test]
fn a_bridged_name_is_namespaced_by_its_server() {
    assert_eq!(public_tool_name("github", "search"), "mcp__github__search");
    assert_eq!(public_tool_name("slack", "search"), "mcp__slack__search");
    assert_ne!(public_tool_name("github", "search"), public_tool_name("slack", "search"));
    assert_eq!(server_of("mcp__github__search"), Some("github"));
    assert_eq!(server_of("bash"), None);
}

#[test]
fn unsupported_characters_become_underscores() {
    assert_eq!(public_tool_name("github", "search/issues"), "mcp__github__search_issues");
    assert_eq!(public_tool_name("github", "issues.list"), "mcp__github__issues_list");
    assert_eq!(sanitize("abc"), "abc");
    assert_eq!(sanitize("a b.c"), "a_b_c");
    assert_eq!(sanitize("   "), "_", "an empty name still yields something addressable");
}

#[test]
fn a_name_that_would_exceed_the_ceiling_is_shortened_with_an_identity_hash() {
    let raw = "a-very-long-tool-name-that-will-not-fit-in-sixty-four-characters-with-the-prefix";
    let name = public_tool_name("fixture", raw);
    assert!(name.len() <= MAX_TOOL_NAME, "{name} is {} characters", name.len());
    assert!(name.starts_with("mcp__fixture__"), "{name}");
    let expected = identity_hash("fixture", raw);
    assert!(name.ends_with(&expected), "{name} should end in {expected}");
    // Deterministic: the same pair always produces the same name.
    assert_eq!(name, public_tool_name("fixture", raw));

    // Two names that truncate to the same prefix must not collide.
    let short = "a-very-long-tool-name-that-will-not-fit-in-sixty-four";
    assert_ne!(public_tool_name("fixture", short), public_tool_name("fixture", &format!("{short}-alpha")));

    // A maximal serverName still leaves room for the hash suffix.
    let longest_server = "s".repeat(32);
    let longest = public_tool_name(&longest_server, raw);
    assert!(longest.len() <= MAX_TOOL_NAME, "{longest} is {} characters", longest.len());
    assert!(longest.ends_with(&identity_hash(&longest_server, raw)));
}

// --- the runtime's view ------------------------------------------------------

#[test]
fn the_view_reports_an_unusable_declaration_without_hiding_the_others() {
    let root = scratch("view");
    let db = Database::new(&root).expect("db");
    let good = config("good", "good", "stdio");
    let mut bad = config("bad", "bad", "carrier-pigeon");
    bad.enabled = false;
    db.save_mcp_servers(&McpServers { servers: vec![good, bad] }).expect("save");

    let runtime = McpRuntime::new(db);
    let view = runtime.view();
    assert_eq!(view.servers.len(), 2, "both declarations are listed");
    assert_eq!(view.issues.len(), 1, "{:?}", view.issues);
    assert_eq!(view.issues[0].id, "bad");
    assert_eq!(view.issues[0].field, "transport");
    // Nothing is connected: the bridge has not been attached to a tool registry yet.
    assert!(!runtime.is_attached());
    assert_eq!(view.connected, 0);
    assert_eq!(view.tools, 0);
    assert_eq!(
        view.servers.iter().find(|server| server.config.id == "bad").map(|server| server.state),
        Some(ServerState::Disabled),
        "a bad declaration that is switched off is still reported as disabled"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_invalid_edit_is_refused_before_anything_is_written() {
    let root = scratch("refuse-edit");
    let db = Database::new(&root).expect("db");
    let runtime = McpRuntime::new(db.clone());
    let mut invalid = config("broken", "broken", "stdio");
    invalid.server_name = "not a namespace".into();
    let err = runtime.upsert(invalid).unwrap_err();
    assert_eq!(err.kind(), "MCP_CONFIG");
    assert!(err.to_string().contains("serverName"), "{err}");
    assert!(db.load_mcp_servers().unwrap().servers.is_empty(), "nothing was persisted");

    // A duplicate namespace is refused too, and the set is unchanged.
    runtime.upsert(config("one", "shared", "stdio")).unwrap();
    let err = runtime.upsert(config("two", "shared", "stdio")).unwrap_err();
    assert!(err.to_string().contains("duplicate serverName"), "{err}");
    assert_eq!(db.load_mcp_servers().unwrap().servers.len(), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn declarations_are_edited_removed_and_toggled_through_the_runtime() {
    let root = scratch("edit");
    let db = Database::new(&root).expect("db");
    let runtime = McpRuntime::new(db.clone());

    let view = runtime.upsert(config("github", "github", "stdio")).unwrap();
    assert_eq!(view.servers.len(), 1);
    assert_eq!(view.enabled, 1, "a new server is enabled by default");

    let view = runtime.set_enabled("github", false).unwrap();
    assert_eq!(view.enabled, 0);
    assert_eq!(view.servers[0].state, ServerState::Disabled);

    let view = runtime.set_enabled("github", true).unwrap();
    assert_eq!(view.enabled, 1);

    // An edit replaces in place and persists.
    let mut edited = config("github", "github", "stdio");
    edited.tool_call_timeout_ms = 5_000;
    runtime.upsert(edited).unwrap();
    let stored = db.load_mcp_servers().unwrap();
    assert_eq!(stored.servers.len(), 1);
    assert_eq!(stored.servers[0].tool_call_timeout_ms, 5_000);

    let view = runtime.remove("github").unwrap();
    assert!(view.servers.is_empty());
    assert!(db.load_mcp_servers().unwrap().servers.is_empty());
    // Removing what is gone is fine; toggling what is gone explains itself.
    runtime.remove("github").unwrap();
    let err = runtime.set_enabled("github", true).unwrap_err();
    assert!(err.to_string().contains("no MCP server 'github'"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_backoff_is_exponential_and_capped() {
    let policy = ReconnectPolicy {
        enabled: true,
        initial_delay: std::time::Duration::from_millis(500),
        max_delay: std::time::Duration::from_secs(30),
        max_attempts: 10,
    };
    let delays: Vec<u128> = (1..=8).map(|attempt| policy.delay_for(attempt).as_millis()).collect();
    assert_eq!(delays, vec![500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000], "the spec's 500ms → 30s ladder");
}
