//! Providers, models, prompts, skills, MCP, path rules and windows.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

#[tokio::test]
async fn provider_models_are_cached_per_provider_until_refreshed() {
    // A minimal provider on a background thread that counts its `/models` hits.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_server = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            hits_server.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            let body = r#"{"data":[{"id":"m1","context_length":100}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
            let _ = std::io::Write::flush(&mut stream);
        }
    });

    let hub = hub_with_db("provider-models-cache");
    hub.upsert_provider(harness_database::Provider {
        id: "local".into(),
        name: "Local".into(),
        base_url: format!("http://{addr}/v1"),
        api_key: None,
    })
    .unwrap();

    // The first read collects the registry from the provider.
    let first = hub.provider_models("local", false).await;
    assert_eq!(first, vec![ProviderModel { id: "m1".into(), context_length: Some(100) }]);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // The TTL cache serves the next read without touching the provider…
    let cached = hub.provider_models("local", false).await;
    assert_eq!(cached, first);
    assert_eq!(hits.load(Ordering::SeqCst), 1, "a cached registry costs no round trip");

    // …and `refresh` bypasses it.
    let refreshed = hub.provider_models("local", true).await;
    assert_eq!(refreshed, first);
    assert_eq!(hits.load(Ordering::SeqCst), 2, "?refresh=1 asks the provider again");

    // An undeclared provider advertises nothing at all — a picker must not error because a
    // provider was deleted while a page was open.
    assert!(hub.provider_models("ghost", false).await.is_empty());
}

#[tokio::test]
async fn providers_and_models_api_govern_the_registry() {
    use tower::ServiceExt;
    let hub = hub_with_db("providers-api");
    let request = |method: axum::http::Method, uri: &str, body: Option<serde_json::Value>| {
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                axum::body::Body::from(value.to_string())
            }
            None => axum::body::Body::empty(),
        };
        router(hub.clone()).clone().oneshot(builder.body(body).unwrap())
    };
    let get = |uri: &str| request(axum::http::Method::GET, uri, None);
    let post = |uri: &str, body: serde_json::Value| request(axum::http::Method::POST, uri, Some(body));
    let delete = |uri: &str| request(axum::http::Method::DELETE, uri, None);
    let json = |resp: axum::response::Response| async move {
        serde_json::from_str::<serde_json::Value>(&body_string(resp).await).unwrap()
    };

    // Nothing declared yet: empty lists, never an error.
    let v = json(get("/api/providers").await.unwrap()).await;
    assert_eq!(v["status"], "ok");
    assert_eq!(v["providers"].as_array().map(Vec::len), Some(0));
    assert_eq!(v["saved"].as_array().map(Vec::len), Some(0));
    assert_eq!(v["file"], "models-settings.yml");

    // A provider is declared with a whole base URL and a `${VAR}` key reference.
    let resp = post(
        "/api/providers",
        serde_json::json!({
            "id": "local",
            "name": "Local llama.cpp",
            "base_url": "http://127.0.0.1:9/v1/",
            "api_key": "${HARNESS_TEST_PROVIDER_KEY}",
        }),
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json(get("/api/providers").await.unwrap()).await;
    assert_eq!(v["providers"][0]["id"], "local");
    assert_eq!(v["providers"][0]["label"], "Local llama.cpp");
    assert_eq!(v["providers"][0]["base_url"], "http://127.0.0.1:9/v1", "a trailing slash is dropped");
    assert_eq!(v["providers"][0]["api_key"], "${HARNESS_TEST_PROVIDER_KEY}");
    assert_eq!(v["providers"][0]["has_api_key"], true);

    // A **literal** secret is refused, and nothing about it is stored or echoed.
    let resp = post(
        "/api/providers",
        serde_json::json!({ "id": "leaky", "base_url": "http://127.0.0.1:9/v1", "api_key": "sk-live-secret" }),
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json(get("/api/providers").await.unwrap()).await;
    assert!(v["providers"].as_array().unwrap().iter().all(|p| p["id"] != "leaky"), "the leaky provider was not stored");

    // A provider needs an id and a dialable URL.
    assert_eq!(post("/api/providers", serde_json::json!({ "id": "  ", "base_url": "http://x/v1" })).await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(post("/api/providers", serde_json::json!({ "id": "x", "base_url": "ftp://nope" })).await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(post("/api/providers", serde_json::json!({ "id": "x", "base_url": "  " })).await.unwrap().status(), StatusCode::BAD_REQUEST);

    // A model setting is saved against its provider.
    let resp = post("/api/models", serde_json::json!({ "provider": "local", "id": "m1", "context_length": 4096, "vision": true })).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hub.model_context_length("local", "m1"), Some(4096));
    assert_eq!(hub.model_vision("local", "m1"), Some(true));

    // An undeclared provider, and a blank model id, are both refused.
    assert_eq!(post("/api/models", serde_json::json!({ "provider": "ghost", "id": "m1" })).await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(post("/api/models", serde_json::json!({ "provider": "local", "id": "  " })).await.unwrap().status(), StatusCode::BAD_REQUEST);

    // The listing carries the saved settings beside the providers.
    let v = json(get("/api/providers").await.unwrap()).await;
    assert_eq!(v["saved"][0]["provider"], "local");
    assert_eq!(v["saved"][0]["id"], "m1");
    assert_eq!(v["saved"][0]["context_length"], 4096);

    // Deleting the model drops just that entry.
    let resp = delete("/api/models/local/m1").await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hub.model_context_length("local", "m1"), None);

    // Deleting the provider takes its models with it, so nothing points at a provider that is
    // gone.
    post("/api/models", serde_json::json!({ "provider": "local", "id": "m2" })).await.unwrap();
    let resp = delete("/api/providers/local").await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json(get("/api/providers").await.unwrap()).await;
    assert!(v["providers"].as_array().unwrap().is_empty());
    assert!(v["saved"].as_array().unwrap().is_empty(), "the removed provider's models went with it");
}

#[tokio::test]
async fn system_prompt_api_sets_persists_and_resets() {
    let dir = temp_db("system-prompt-api");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let app = router(hub.clone());

    // Default: the built-in prompt, reported as both the effective and the default one.
    let (status, body) = goal_api(&app, goal_get("/api/system-prompt")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["prompt"], harness_config::default_system_prompt());
    assert_eq!(body["default"], harness_config::default_system_prompt());
    assert_eq!(body["builtin"], harness_config::default_system_prompt());
    assert_eq!(body["custom"], false);

    // Save a custom prompt: live on the hub, persisted, and reported as custom.
    let (status, body) = goal_api(&app, goal_post("/api/system-prompt", serde_json::json!({ "prompt": "  Speak like a pirate.  " }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["prompt"], "Speak like a pirate.", "trimmed");
    assert_eq!(body["custom"], true);
    assert_eq!(hub.system_prompt(), "Speak like a pirate.");
    assert_eq!(Database::new(&dir).unwrap().load_system_prompt().unwrap().as_deref(), Some("Speak like a pirate."));

    // A fresh hub over the same database boots with it (it is a durable setting).
    let reloaded = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    assert_eq!(reloaded.system_prompt(), "Speak like a pirate.");

    // Reset: the custom prompt is forgotten and the default applies again.
    let (status, body) = goal_api(&app, goal_post("/api/system-prompt", serde_json::json!({ "reset": true }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["prompt"], harness_config::default_system_prompt());
    assert_eq!(body["custom"], false);
    assert_eq!(Database::new(&dir).unwrap().load_system_prompt().unwrap(), None, "the file is gone");

    // A blank prompt means the same as an explicit reset.
    hub.set_system_prompt(Some("temporary".into())).unwrap();
    hub.set_system_prompt(Some("   ".into())).unwrap();
    assert_eq!(hub.system_prompt(), harness_config::default_system_prompt());

    // A deployment that boots with its own prompt (--system-prompt) resets to *that*.
    let configured = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory())
        .with_system_prompt("Configured at boot.");
    assert_eq!(configured.system_prompt(), "Configured at boot.");
    assert_eq!(configured.default_system_prompt(), "Configured at boot.");
}

#[test]
fn a_restored_session_folds_one_system_prompt_row_per_injection() {
    // The prompt is never part of the transcript, so the rows have to be rebuilt from
    // the log's request envelopes — and only the envelopes recorded *inside a turn* are
    // injections: the header the engine writes at construction describes a prompt no
    // request has carried yet, so it must not open every restored conversation with a
    // prompt row nobody was ever sent.
    let mut engine = goal_test_engine();
    engine.append_turn_start();
    engine.set_system_prompt("Composed for turn one.".to_string());
    let events = engine.events().to_vec();
    // The log holds the boot header *and* the turn's header.
    let headers = events.iter().filter(|event| matches!(event, harness_surface::Event::RequestHeader { .. })).count();
    assert_eq!(headers, 2, "boot + the turn's injection");

    let mut restored = goal_test_engine();
    restored.restore(&events);
    let prompts: Vec<String> = restored
        .snapshot()
        .rows
        .iter()
        .filter_map(|view| match &view.row {
            MessageRow::SystemPrompt { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(prompts, vec!["Composed for turn one.".to_string()], "one row, for the injection");
}

#[test]
fn an_injected_temporal_anchor_reaches_the_rows_and_the_stream() {
    // The anchor is a user node the model reads. The browser has to see it too, or the
    // details view — the audit of what the model was given — would only ever show the
    // frames that a restore happened to fold out of the log.
    let mut engine = goal_test_engine();
    let mut rx = engine.events_rx();
    assert!(!engine.anchor_step(), "the first step has no preceding sample to report");
    assert!(engine.anchor_step(), "the second step anchors");

    let anchored = engine.snapshot().rows.iter().any(|view| match &view.row {
        MessageRow::User { text, .. } => text.starts_with("Time sampled while preparing turn"),
        _ => false,
    });
    assert!(anchored, "the anchor is a visible row: {:?}", engine.snapshot().rows);

    let mut broadcast = None;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::UserMessage { text, .. } = event {
            broadcast = Some(text);
        }
    }
    assert!(
        broadcast.as_deref().unwrap_or_default().starts_with("Time sampled while preparing turn"),
        "the anchor is broadcast live: {broadcast:?}",
    );
}

#[test]
fn changing_the_system_prompt_reprices_and_reheaders_the_session() {
    // The prompt is part of the request envelope: the occupancy meter, the compaction
    // pricing and the persisted `RequestHeader` must all quote the prompt that was
    // actually sent, or the context bar lies and a replay prices the wrong envelope.
    let mut engine = goal_test_engine();
    assert_eq!(engine.system_prompt(), "You are the harness agent.");
    let before = engine.snapshot().pressure_tokens;

    let replacement = "A much longer replacement prompt, long enough to cost more tokens than the stub it replaces.".to_string();
    engine.set_system_prompt(replacement.clone());
    assert_eq!(engine.system_prompt(), replacement);
    // The prompt is prepended to every request and never stored in the transcript, so
    // the row is the only trace the conversation has of the injection.
    assert!(
        engine.snapshot().rows.iter().any(|view| matches!(&view.row, MessageRow::SystemPrompt { text, .. } if text == &replacement)),
        "the injection folds a visible row: {:?}",
        engine.snapshot().rows,
    );
    assert_eq!(
        engine.events().iter().rev().find_map(|event| match event {
            harness_surface::Event::RequestHeader { system_prompt, .. } => Some(system_prompt.clone()),
            _ => None,
        }),
        Some(replacement.clone()),
        "the newest envelope is what replay and compaction read",
    );
    assert!(engine.snapshot().pressure_tokens > before, "the occupancy follows the prompt");

    // Setting the same prompt again is a no-op: no duplicate header, no churn.
    let headers = |engine: &SessionEngine| engine.events().iter().filter(|e| matches!(e, harness_surface::Event::RequestHeader { .. })).count();
    let seen = headers(&engine);
    engine.set_system_prompt(replacement);
    assert_eq!(headers(&engine), seen);
}

#[tokio::test]
async fn skills_api_governs_the_global_library() {
    let dir = temp_db("skills-api");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let app = router(hub.clone());

    // Nothing yet: no skills, no pending suggestions.
    let (status, body) = goal_api(&app, goal_get("/api/skills")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["skills"].as_array().unwrap().len(), 0);
    assert_eq!(body["pending"].as_array().unwrap().len(), 0);
    assert_eq!(body["enabled"], 0);

    // Create one through the editor's endpoint.
    let (status, body) = goal_api(
        &app,
        goal_post(
            "/api/skills",
            serde_json::json!({
                "name": "database-migration",
                "description": "PostgreSQL schema updates and rollback checks.",
                "whenToUse": "Use when touching /migrations.",
                "instructions": "1. Verify the connection.\n2. Apply migrations."
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["skills"][0]["name"], "database-migration");
    assert_eq!(body["skills"][0]["origin"], "user");
    assert_eq!(body["skills"][0]["enabled"], false, "a new skill starts disabled");

    // The toggle publishes it for **every** session: the library is global, not
    // per-workspace, so there is no slice to scope the answer to.
    let (status, body) = goal_api(
        &app,
        goal_post("/api/skills/database-migration/enabled", serde_json::json!({ "enabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["skills"][0]["enabled"], true);
    assert_eq!(body["enabled"], 1);
    // …which is what the prompt composer reads for every session.
    let block = hub.skill_catalog().catalog_block().expect("a catalog");
    assert!(block.contains("- `database-migration`: PostgreSQL schema updates and rollback checks."), "{block}");
    assert!(body.get("workspace").is_none(), "the API no longer names a workspace: {body}");

    // A malformed edit is a 400 with the reason, and nothing changes.
    let (status, body) = goal_api(
        &app,
        goal_post("/api/skills", serde_json::json!({ "name": "database-migration", "description": "tiny", "instructions": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("between 10 and 300"), "{body}");

    // An agent proposal lands in the pending queue, never in the inventory.
    let proposal = hub.skills();
    proposal
        .suggest(&harness_skills::PendingSkill {
            name: "docker-multi-stage".into(),
            description: "Optimized multi-stage Dockerfile workflow.".into(),
            when_to_use: None,
            instructions: "1. Build.".into(),
            rationale: Some("Smaller images.".into()),
            generated: "2026-09-13 00:00:00 UTC".into(),
        })
        .unwrap();
    let (_, body) = goal_api(&app, goal_get("/api/skills")).await;
    assert_eq!(body["pending"].as_array().unwrap().len(), 1);
    assert_eq!(body["skills"].as_array().unwrap().len(), 1, "a proposal is not a skill");
    assert_eq!(body["pending"][0]["name"], "docker-multi-stage");

    // Approving it (as the review card would, with an edited description) publishes it
    // enabled and clears the queue.
    let (status, body) = goal_api(
        &app,
        goal_post(
            "/api/skills/pending/docker-multi-stage/approve",
            serde_json::json!({ "description": "Optimized multi-stage Dockerfile workflow, reviewed." }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["pending"].as_array().unwrap().len(), 0);
    let approved = body["skills"].as_array().unwrap().iter().find(|entry| entry["name"] == "docker-multi-stage").expect("in the inventory");
    assert_eq!(approved["enabled"], true, "an approved suggestion is enabled by default");
    assert_eq!(approved["origin"], "agent");
    assert_eq!(approved["description"], "Optimized multi-stage Dockerfile workflow, reviewed.");

    // Rejecting only stages away: a second proposal disappears without a skill.
    proposal
        .suggest(&harness_skills::PendingSkill {
            name: "reject-me".into(),
            description: "A proposal that will be dismissed.".into(),
            when_to_use: None,
            instructions: "Body.".into(),
            rationale: None,
            generated: String::new(),
        })
        .unwrap();
    let (status, body) = goal_api(&app, goal_post("/api/skills/pending/reject-me/reject", serde_json::json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["pending"].as_array().unwrap().len(), 0);
    assert!(body["skills"].as_array().unwrap().iter().all(|entry| entry["name"] != "reject-me"));

    // Deleting forgets the skill and its toggle.
    let (status, body) = goal_api(
        &app,
        axum::http::Request::builder()
            .method(axum::http::Method::DELETE)
            .uri("/api/skills/docker-multi-stage")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["skills"].as_array().unwrap().iter().all(|entry| entry["name"] != "docker-multi-stage"));
    assert!(hub.skills().enabled_names().contains("database-migration"), "the other skill is untouched");
}

#[tokio::test]
async fn mcp_api_governs_the_bridge_declarations() {
    let dir = temp_db("mcp-api");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::new(&dir).unwrap();
    let hub = SessionHub::new(db.clone(), SessionEngine::default_factory());
    let app = router(hub.clone());

    // Nothing declared yet: an empty bridge, and no issues.
    let (status, body) = goal_api(&app, goal_get("/api/mcp")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mcp"]["servers"].as_array().unwrap().len(), 0);
    assert_eq!(body["mcp"]["issues"].as_array().unwrap().len(), 0);
    assert_eq!(body["mcp"]["enabled"], 0);

    // A declaration is stored in the database's own YAML file and listed back with its
    // runtime status ("connecting": the bridge is not attached in this test).
    let declared = serde_json::json!({
        "id": "github-tools",
        "serverName": "github",
        "transport": "stdio",
        "command": "npx",
        "args": ["-y", "@modelcontextprotocol/server-github"],
        "env": { "GITHUB_TOKEN": "${GITHUB_TOKEN}" },
        "toolCallTimeoutMs": 60000,
        "reconnect": { "enabled": true, "initialDelayMs": 250, "maxDelayMs": 5000, "maxAttempts": 4 }
    });
    let (status, body) = goal_api(&app, goal_post("/api/mcp", declared.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mcp"]["servers"][0]["id"], "github-tools");
    assert_eq!(body["mcp"]["servers"][0]["serverName"], "github");
    assert_eq!(body["mcp"]["servers"][0]["state"], "connecting");
    assert_eq!(body["mcp"]["servers"][0]["tools"].as_array().unwrap().len(), 0);
    assert_eq!(body["mcp"]["enabled"], 1);
    assert!(db.mcp_servers_file().is_file(), "the declaration is persisted as YAML");
    let text = std::fs::read_to_string(db.mcp_servers_file()).unwrap();
    assert!(text.contains("serverName: github"), "{text}");
    assert!(text.contains("${GITHUB_TOKEN}"), "the reference is stored, not a secret: {text}");

    // An invalid edit is a 400 with the field, and nothing changes.
    let mut broken = declared.clone();
    broken["serverName"] = serde_json::json!("not a namespace");
    let (status, body) = goal_api(&app, goal_post("/api/mcp", broken)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "MCP_CONFIG");
    assert!(body["error"].as_str().unwrap().contains("serverName"), "{body}");
    assert_eq!(db.load_mcp_servers().unwrap().servers.len(), 1, "the stored declaration is untouched");
    assert_eq!(
        db.load_mcp_servers().unwrap().servers[0].server_name,
        "github",
        "the edit was refused before it was written"
    );

    // A second server that reuses the namespace is refused as a set.
    let mut clash = declared.clone();
    clash["id"] = serde_json::json!("other-tools");
    let (status, body) = goal_api(&app, goal_post("/api/mcp", clash)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("duplicate serverName"), "{body}");

    // A hand-written file with an unusable entry reports it *per entry* and keeps the rest.
    std::fs::write(
        db.mcp_servers_file(),
        "servers:\n  - id: good\n    serverName: good\n    transport: stdio\n    command: run\n  - id: bad\n    serverName: bad\n    transport: pigeon\n",
    )
    .unwrap();
    let (_, body) = goal_api(&app, goal_get("/api/mcp")).await;
    assert_eq!(body["mcp"]["servers"].as_array().unwrap().len(), 2, "both entries are listed");
    assert_eq!(body["mcp"]["issues"].as_array().unwrap().len(), 1);
    assert_eq!(body["mcp"]["issues"][0]["id"], "bad");
    assert_eq!(body["mcp"]["issues"][0]["field"], "transport");

    // The toggle persists, and a state that cannot connect reports why instead of hanging.
    let (status, body) = goal_api(&app, goal_post("/api/mcp/good/enabled", serde_json::json!({ "enabled": false }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mcp"]["servers"][0]["enabled"], false);
    assert_eq!(body["mcp"]["servers"][0]["state"], "disabled");
    assert_eq!(body["mcp"]["enabled"], 1, "only the unusable entry is still enabled");

    // Reconnecting a declaration this deployment cannot use is refused with the reason.
    let (status, body) = goal_api(&app, goal_post("/api/mcp/bad/reconnect", serde_json::json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("transport"), "{body}");

    // Deleting forgets it; deleting what is gone is fine.
    let (status, body) = goal_api(
        &app,
        axum::http::Request::builder()
            .method(axum::http::Method::DELETE)
            .uri("/api/mcp/good")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mcp"]["servers"].as_array().unwrap().len(), 1);
    assert!(db.load_mcp_servers().unwrap().servers.iter().all(|server| server.id != "good"));
}

#[tokio::test]
async fn path_restrictions_api_saves_validates_and_publishes() {
    let dir = temp_db("path-restrictions-api");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let app = router(hub.clone());

    // Default: the empty policy — read outside, write only the workspace.
    let (status, body) = goal_api(&app, goal_get("/api/path-restrictions")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["blocked"].as_array().unwrap().len(), 0);
    assert_eq!(body["allow_read"].as_array().unwrap().len(), 0);
    assert_eq!(body["read_restricted"], false);
    assert!(
        body["effective_list_roots"].as_array().unwrap().is_empty(),
        "with nothing blocked there is no listing tier: the general read of `/` already covers it",
    );
    assert!(!body["system_read_roots"].as_array().unwrap().is_empty(), "the system base is reported");

    // Save a block on one path *outside* the trees the agent works in — the ordinary case.
    // It must subtract that path only: outside reads stay unrestricted (no allow-list mode),
    // and the listing tier appears so the directories around the block stay navigable.
    let (status, body) = goal_api(
        &app,
        goal_post(
            "/api/path-restrictions",
            serde_json::json!({ "blocked": ["/media/backup"], "allow_read": [], "allow_list_only": false }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["read_restricted"], false, "one blocked path is not an allow-list policy");
    let effective: Vec<String> = body["effective_read_roots"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert!(effective.iter().any(|p| p.starts_with("/usr")), "the rest of the filesystem stays readable: {effective:?}");
    assert!(!effective.iter().any(|p| p == "/media/backup"), "the blocked path is not granted");
    // …and no user's home is, whether or not the operator blocked anything: that closure is the
    // policy's own (`private_homes`), and this is the API telling the operator what it enforced.
    assert!(!effective.iter().any(|p| p.starts_with("/home") || p.starts_with("/root")), "{effective:?}");
    let listing: Vec<String> = body["effective_list_roots"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert_eq!(listing, vec!["/"], "directories stay listable around the block");

    // Save "block /, allow /srv/docs" — the strict allow-list shape.
    let (status, body) = goal_api(
        &app,
        goal_post(
            "/api/path-restrictions",
            serde_json::json!({ "blocked": ["/"], "allow_read": ["/srv/docs"], "allow_list_only": false }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["blocked"], serde_json::json!(["/"]));
    assert_eq!(body["read_restricted"], true, "blocking `/` itself leaves nothing to enumerate");
    let effective: Vec<String> = body["effective_read_roots"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert!(effective.iter().any(|p| p == "/srv/docs"), "the allow list is granted: {effective:?}");
    // (`/srv/docs` rather than a path inside somebody's home: `private_homes` is absolute, so a grant
    // cannot re-open one — the rule has its own tests, in `harness-sandbox` and in the tools.)
    assert!(!effective.iter().any(|p| p == "/"), "the general read is gone: {effective:?}");
    assert!(
        body["effective_list_roots"].as_array().unwrap().is_empty(),
        "a strict policy does not leak the tree's shape",
    );

    // The new policy is live on the shared handle (the tools read the same one)…
    let policy = harness_sandbox::policy_snapshot(&hub.path_policy());
    assert!(policy.allow_list_only());
    assert_eq!(policy.allow_read, vec![std::path::PathBuf::from("/srv/docs")]);

    // …and persisted: a fresh hub over the same database loads it.
    let reloaded = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    assert!(harness_sandbox::policy_snapshot(&reloaded.path_policy()).allow_list_only());
    assert_eq!(
        harness_sandbox::policy_snapshot(&reloaded.path_policy()).allow_read,
        vec![std::path::PathBuf::from("/srv/docs")],
    );

    // The unenforceable shape (a blocked path inside an allowed one) is a 400 with the
    // reason, and nothing changes.
    let (status, body) = goal_api(
        &app,
        goal_post(
            "/api/path-restrictions",
            serde_json::json!({ "blocked": ["/srv/docs/.ssh"], "allow_read": ["/srv/docs"] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("inside the allowed path"), "{body}");
    assert!(harness_sandbox::policy_snapshot(&hub.path_policy()).allow_read == vec![std::path::PathBuf::from("/srv/docs")]);
}

/// The *Path restrictions* tab's **Allowed paths** may name a directory **inside** a home, and the API
/// reports what that means — while a whole home is refused with the sentence that says what to write
/// instead.
///
/// The report behind this: the sandbox closes the homes (a home holds documents, keys and an editor's
/// tokens), the operator added `/home/<user>/projects` to the allowed list to reach a work tree, and
/// nothing happened — the entry was stored and silently ignored. Both halves are pinned here: the
/// subtree appears in `effective_read_roots` (what the tab shows, and what the sandbox grants), and a
/// grant that would open a home's whole tree is a `400` naming the shape that works rather than a
/// stored no-op.
#[tokio::test]
async fn path_restrictions_allow_a_path_inside_a_home_and_refuse_a_whole_home() {
    let dir = temp_db("path-restrictions-home");
    let _ = std::fs::remove_dir_all(&dir);
    let hub = SessionHub::new(Database::new(&dir).unwrap(), SessionEngine::default_factory());
    let app = router(hub.clone());

    // A fixture home, `$HOME` pointed at it for the duration: the built-in rule answers about the roots
    // this host really has, so the only honest way to test it is to own one.
    let home = std::env::temp_dir().join(format!("harness-httpd-home-{}", std::process::id()));
    let shared = home.join("projects/shared");
    std::fs::create_dir_all(&shared).expect("an allowed directory inside the home");
    let previous = std::env::var_os("HOME");
    // SAFETY: one variable, set and removed inside this test (the sandbox suite's own note applies).
    unsafe { std::env::set_var("HOME", &home) };

    // An allowed path inside the home is saved, granted, and reported.
    let (status, body) = goal_api(
        &app,
        goal_post(
            "/api/path-restrictions",
            serde_json::json!({ "blocked": [], "allow_read": [shared.to_string_lossy()], "allow_list_only": false }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let effective: Vec<String> = body["effective_read_roots"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    let granted = shared.canonicalize().expect("the fixture is real");
    assert!(
        effective.iter().any(|root| std::path::Path::new(root) == granted),
        "the allowed subtree is granted (this is what did not happen): {effective:?}"
    );
    // …and the rest of the home stays out of the read tier.
    assert!(
        !effective.iter().any(|root| std::path::Path::new(root).starts_with(&home) && std::path::Path::new(root) != granted),
        "no other part of the home is granted: {effective:?}"
    );

    // A whole home — the entry that used to be stored and ignored — is refused with the reason.
    let (status, body) = goal_api(
        &app,
        goal_post(
            "/api/path-restrictions",
            serde_json::json!({ "blocked": [], "allow_read": [home.to_string_lossy()], "allow_list_only": false }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let error = body["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("open the whole home") && error.contains("projects"),
        "the refusal names the problem and the shape that works: {body}"
    );
    // Nothing changed: the policy in force is still the one that saved.
    assert_eq!(
        harness_sandbox::policy_snapshot(&hub.path_policy()).allow_read,
        vec![granted.clone()],
        "a refused save leaves the policy alone"
    );

    match previous {
        Some(value) => unsafe { std::env::set_var("HOME", value) },
        None => unsafe { std::env::remove_var("HOME") },
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_sessions_window_follows_its_route() {
    // The window is looked up by the session's **own route** — provider *and* model — because
    // `models-settings.yml` is keyed by both. There is no configured default model any more: a
    // session without a route has no window to resolve (and cannot run a turn).
    let dir = temp_db("ctx-route");
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::new(&dir).expect("db");
    db.upsert_provider(provider("local")).unwrap();
    db.upsert_model_setting(harness_database::ModelSetting {
        provider: "local".into(),
        id: "configured".into(),
        context_length: Some(200_000),
        vision: None,
    })
    .unwrap();
    let hub = SessionHub::new(db, SessionEngine::default_factory());

    // A session with no route is measured against the built-in default.
    hub.register_live(db_session("s1", "ws1", "Chat"));
    assert_eq!(hub.snapshot("s1").unwrap().context_length, DEFAULT_CONTEXT_WINDOW);

    // Given the route the entry belongs to, the saved window applies at once.
    hub.get_bridge("s1").unwrap().set_provider(Some("local".into()));
    hub.get_bridge("s1").unwrap().set_model(Some("configured".into()));
    hub.reapply_context_windows();
    assert_eq!(hub.snapshot("s1").unwrap().context_length, 200_000, "not the 128k default");

    // Editing the setting re-resolves it for live sessions immediately (no turn needed) — the
    // open UI's denominator then moves over the websocket.
    hub.upsert_model_setting(harness_database::ModelSetting {
        provider: "local".into(),
        id: "configured".into(),
        context_length: Some(64_000),
        vision: None,
    })
    .unwrap();
    assert_eq!(hub.snapshot("s1").unwrap().context_length, 64_000);

    // Dropping it falls back to the built-in default.
    hub.remove_model_setting("local", "configured").unwrap();
    assert_eq!(hub.snapshot("s1").unwrap().context_length, DEFAULT_CONTEXT_WINDOW);

    // The same model id on a **different** provider does not inherit it: provider + id is key.
    hub.upsert_model_setting(harness_database::ModelSetting {
        provider: "local".into(),
        id: "configured".into(),
        context_length: Some(50_000),
        vision: None,
    })
    .unwrap();
    hub.get_bridge("s1").unwrap().set_provider(Some("other".into()));
    hub.reapply_context_windows();
    assert_eq!(hub.snapshot("s1").unwrap().context_length, DEFAULT_CONTEXT_WINDOW);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_provider_advertised_window_is_used_when_nothing_is_saved() {
    // OpenAI-compatible providers often declare the model's window on `/v1/models`; the front
    // end showed 128k regardless, so it must be part of the resolution (a saved setting still
    // overrides it).
    let hub = hub_with_db("ctx-provider");
    hub.upsert_provider(provider("local")).unwrap();
    assert_eq!(
        hub.resolved_context_window(Some("local"), Some("advertised")),
        DEFAULT_CONTEXT_WINDOW,
        "nothing known yet"
    );

    hub.provider_pool().seed_cached_models(
        "local",
        vec![ProviderModel { id: "advertised".into(), context_length: Some(1_000_000) }],
    );
    assert_eq!(hub.resolved_context_window(Some("local"), Some("advertised")), 1_000_000);

    // A saved setting wins over the advertised size.
    hub.upsert_model_setting(harness_database::ModelSetting {
        provider: "local".into(),
        id: "advertised".into(),
        context_length: Some(4096),
        vision: None,
    })
    .unwrap();
    assert_eq!(hub.resolved_context_window(Some("local"), Some("advertised")), 4096);

    // A name the provider does not advertise gets the built-in default: with several models
    // advertised there is nothing to borrow, and with one there is still no default *model*.
    assert_eq!(hub.resolved_context_window(Some("local"), Some("unknown")), DEFAULT_CONTEXT_WINDOW);
}

/// The two rules the operator's model configuration exists for: a saved `context_length`
/// **replaces** the size the endpoint advertises, and it **adds** one for a model that reports
/// none. Neither may be lost to the built-in default.
#[test]
fn a_saved_window_replaces_the_providers_and_fills_in_when_it_reports_none() {
    use harness_database::ModelSetting;
    let hub = hub_with_db("ctx-replace-add");
    hub.upsert_provider(provider("local")).unwrap();

    // (1) The endpoint advertises a window; a saved setting replaces it.
    hub.provider_pool().seed_cached_models(
        "local",
        vec![ProviderModel { id: "advertised".into(), context_length: Some(100_096) }],
    );
    assert_eq!(hub.resolved_context_window(Some("local"), Some("advertised")), 100_096, "the endpoint's own size");
    hub.upsert_model_setting(ModelSetting {
        provider: "local".into(),
        id: "advertised".into(),
        context_length: Some(32_768),
        vision: None,
    })
    .unwrap();
    assert_eq!(
        hub.resolved_context_window(Some("local"), Some("advertised")),
        32_768,
        "the saved size replaces the advertised one"
    );
    // Removing the setting hands resolution back to the endpoint.
    hub.remove_model_setting("local", "advertised").unwrap();
    assert_eq!(hub.resolved_context_window(Some("local"), Some("advertised")), 100_096);

    // (2) The endpoint reports nothing; a saved setting adds the window (it is not the 128k
    // default, and it is not silently ignored).
    hub.provider_pool().seed_cached_models("local", vec![ProviderModel { id: "silent".into(), context_length: None }]);
    assert_eq!(
        hub.resolved_context_window(Some("local"), Some("silent")),
        DEFAULT_CONTEXT_WINDOW,
        "nothing to go on yet"
    );
    hub.upsert_model_setting(ModelSetting {
        provider: "local".into(),
        id: "silent".into(),
        context_length: Some(8_192),
        vision: None,
    })
    .unwrap();
    assert_eq!(
        hub.resolved_context_window(Some("local"), Some("silent")),
        8_192,
        "the saved size is added for a silent model"
    );
}
