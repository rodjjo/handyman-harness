//! Background jobs on a live session and the tool that suspends for one.
//!
//! Child of `tests`; the shared fixtures live in `super`.

use super::*;

/// A `bash -c` job spec rooted at `dir` (the shape the bash tool hands over).
fn bash_spec(dir: &std::path::Path, command: &str, label: &str) -> harness_jobs::JobSpec {
    harness_jobs::JobSpec {
        kind: harness_jobs::BASH_JOB_KIND.to_string(),
        label: label.to_string(),
        command: command.to_string(),
        program: std::path::PathBuf::from("/bin/bash"),
        args: vec!["-c".to_string(), command.to_string()],
        cwd: dir.to_path_buf(),
        env: vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
    }
}

#[tokio::test]
async fn a_started_job_appears_in_the_snapshot_and_is_broadcast() {
    let hub = hub_with_db("jobs-start");
    hub.register_live(db_session("s1", "ws", "Jobs"));
    let bridge = hub.get_bridge("s1").expect("bridge");
    assert!(bridge.snapshot().jobs.is_empty(), "no jobs to begin with");

    let dir = std::env::temp_dir().join(format!("harness-httpd-jobs-start-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch");
    let mut rx = bridge.events_rx();
    let id = bridge.jobs().start(bash_spec(&dir, "sleep 30", "long build")).expect("start");
    assert_eq!(id, "bash-1");

    // The UI sees it in the snapshot…
    let jobs = bridge.snapshot().jobs;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].label, "long build");
    assert_eq!(jobs[0].status, harness_jobs::JobStatus::Running);
    // …and on the live stream.
    assert!(
        drain(&mut rx).iter().any(|event| matches!(event, SessionEvent::JobChange { job } if job.id == "bash-1")),
        "the start is broadcast",
    );

    // Tearing the session down kills the job's process tree.
    bridge.shutdown_jobs();
    assert_eq!(
        bridge.jobs().get("bash-1").expect("job").status(),
        harness_jobs::JobStatus::Killed,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_settled_job_queues_a_notice_and_a_settle_event() {
    let hub = hub_with_db("jobs-settle");
    hub.register_live(db_session("s1", "ws", "Jobs"));
    let bridge = hub.get_bridge("s1").expect("bridge");
    let dir = std::env::temp_dir().join(format!("harness-httpd-jobs-settle-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch");

    let mut rx = bridge.events_rx();
    let id = bridge.jobs().start(bash_spec(&dir, "echo built", "build the thing")).expect("start");
    let job = bridge.jobs().get(&id).expect("job");
    assert!(job.wait_terminal(std::time::Duration::from_secs(30)).await.is_terminal());

    // The settle queues the agent-facing notice (the drive loop delivers it)…
    for _ in 0..100 {
        if bridge.has_notices() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let notices = bridge.take_notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("background job bash-1 (bash: echo built) finished [status: completed, exit 0]"),
        "{}",
        notices[0],
    );
    assert!(notices[0].contains("Read its output with job_output"));
    assert!(!bridge.has_notices(), "taking them clears the inbox");

    // …and the UI is told the job settled.
    assert!(
        drain(&mut rx).iter().any(|event| matches!(
            event,
            SessionEvent::JobChange { job } if job.id == "bash-1" && job.status.is_terminal()
        )),
        "the settle is broadcast",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_settled_job_wakes_an_idle_session() {
    // Regression: the drive task is parked on its turn queue, so a notice alone would
    // sit unread until the next user message. The settle must therefore enqueue a
    // wake-up work item on the session's own queue.
    let hub = hub_with_db("jobs-wake");
    hub.register_live(db_session("s1", "ws", "Jobs"));
    let mut notifications = hub.take_notifications();
    let mut turns = notifications.recv().await.expect("the session's turn queue");
    assert!(turns.rx.try_recv().is_err(), "nothing queued yet");
    let bridge = hub.get_bridge("s1").expect("bridge");

    let dir = std::env::temp_dir().join(format!("harness-httpd-jobs-wake-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    let id = bridge.jobs().start(bash_spec(&dir, "echo settled", "wake me")).expect("start");
    assert!(bridge.jobs().get(&id).expect("job").wait_terminal(std::time::Duration::from_secs(30)).await.is_terminal());

    // The settle reaches the queue (the sink runs from the job's waiter task).
    let mut woken = None;
    for _ in 0..400 {
        if let Ok(request) = turns.rx.try_recv() {
            woken = Some(request);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(matches!(woken, Some(TurnRequest::Notice)), "the idle session was woken: {woken:?}");
    assert!(bridge.has_notices(), "…with the notice queued for delivery");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_stopped_session_is_not_woken_by_a_settled_job() {
    // The other half of the rule: a **stop** holds the inbox, and the stop also stops the
    // session's screen — so an application the session started as a background job dies with
    // the screen, and its settle is the first thing to arrive after the stop. Waking on it would
    // start the turn the operator just stopped and put the desktop straight back up (found live:
    // the stop killed the calculator, whose settle woke the session and restarted the screen).
    // The notice is still queued, for the instruction that releases the hold.
    let hub = hub_with_db("jobs-wake-held");
    hub.register_live(db_session("s1", "ws", "Jobs"));
    let mut notifications = hub.take_notifications();
    let mut turns = notifications.recv().await.expect("the session's turn queue");
    let bridge = hub.get_bridge("s1").expect("bridge");

    hub.stop("s1");
    assert!(bridge.inbox_held(), "the stop holds the queue");

    let dir = std::env::temp_dir().join(format!("harness-httpd-jobs-wake-held-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    let id = bridge.jobs().start(bash_spec(&dir, "echo settled", "the app died with its screen")).expect("start");
    assert!(bridge.jobs().get(&id).expect("job").wait_terminal(std::time::Duration::from_secs(30)).await.is_terminal());

    // The settle queues the notice (the sink runs from the job's waiter task)…
    for _ in 0..400 {
        if bridge.has_notices() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(bridge.has_notices(), "the notice is kept for the operator's next instruction");
    // …and puts nothing on the turn queue.
    assert!(turns.rx.try_recv().is_err(), "a stopped session is not woken");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn removing_a_session_kills_its_background_jobs() {
    let hub = hub_with_db("jobs-teardown");
    hub.register_live(db_session("s1", "ws", "Jobs"));
    let bridge = hub.get_bridge("s1").expect("bridge");
    let dir = std::env::temp_dir().join(format!("harness-httpd-jobs-teardown-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    let pid_file = dir.join("child.pid");
    let id = bridge
        .jobs()
        .start(bash_spec(&dir, &format!("echo $$ > {}; sleep 30", pid_file.display()), "outlive the session"))
        .expect("start");
    assert_eq!(id, "bash-1");

    // Wait for the shell to write its pid.
    let mut pid = None;
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            if let Ok(value) = text.trim().parse::<i32>() {
                pid = Some(value);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let pid = pid.expect("the shell pid");

    hub.remove("s1");
    assert!(hub.get_bridge("s1").is_none(), "the session is gone");
    let mut gone = false;
    for _ in 0..200 {
        if !process_alive(pid) {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(gone, "deleting the session killed its background process tree");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Whether a pid is still alive, probed through `/proc` (Linux).
fn process_alive(pid: i32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[tokio::test]
async fn the_tool_suspends_until_the_endpoint_answers() {
    // The whole seam, without a model: the real tool over the real bridge.
    let (hub, _rx) = question_fixture("uq-tool");
    let bridge = hub.get_bridge("s1").expect("bridge");
    let app = router(hub.clone());
    let resolver: harness_user_question::UserQuestionAskerResolver = {
        let hub = hub.clone();
        Arc::new(move |session_id: &str| {
            hub.get_bridge(session_id).map(|bridge| Arc::new(bridge) as Arc<dyn UserQuestionAsker>)
        })
    };
    let tool = harness_user_question::ask_user_question_tool(resolver);
    let call = tool.spawn(
        "call-1".into(),
        serde_json::json!({ "questions": [{
            "id": "plan-approval",
            "question": "Do you approve the plan?",
            "detail": "# The plan",
            "options": [{ "label": "Approve Plan (Recommended)" }, { "label": "Revise Plan" }],
            "intent": { "kind": "plan-review", "approve": "Approve Plan (Recommended)" }
        }] }),
        CallerContext::agent("s1", "g1", 1),
    );

    // The question is parked by the spawned call; wait for it (no polling in the
    // handler — just the test observing the handshake).
    for _ in 0..100 {
        if bridge.pending_question().is_some() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(bridge.pending_question().is_some(), "the tool parked a question");

    let (status, body) = question_api(
        &app,
        question_post(
            "/api/sessions/s1/user-question/answer",
            serde_json::json!({ "answers": [{ "id": "plan-approval", "selected": ["Approve Plan (Recommended)"] }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // …and the tool returns the canonical compact tool result.
    let result = call.await.expect("the call resolves");
    assert_eq!(result, r#"{"answers":[{"id":"plan-approval","selected":["Approve Plan (Recommended)"]}]}"#);
}
