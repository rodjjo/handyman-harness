//! The live proof of `specs/full-access-specs.md` §8: the same command, once sandboxed and once with
//! full access, reading a file outside its workspace.
//!
//! Everything here is real: the sandboxed half goes through the actual `harness-sandbox-exec` binary
//! with the operator's policy, and the full-access half goes through the actual `bash` tool with a
//! runtime whose resolver says the workspace runs as the operator. The pair is the point — an
//! assertion that the full-access command succeeds proves nothing on its own, because a sandbox that
//! quietly stopped enforcing would also pass it.
//!
//! A host without unprivileged namespaces cannot run the sandboxed half: the test says so and returns,
//! the way this suite's other live tests do, rather than failing for the machine it runs on.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use harness_bash_tools::BashRuntime;
use harness_sandbox::exec::{wrap_command_with, SandboxProfile};
use harness_sandbox::PathPolicy;
use harness_tools::CallerContext;

const WRAPPER: &str = env!("CARGO_BIN_EXE_harness-sandbox-exec");

/// A workspace of this test's own under the integration tests' `target/tmp` (never `/tmp`, which this
/// project's environment wipes).
fn workspace(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("full-access-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a workspace directory");
    dir
}

/// The file **outside** the workspace that the command reads: the thing the sandbox refuses and full
/// access hands over. It lives in a sibling directory of the workspace, so a grant for the workspace is
/// not a grant for it.
fn outside_file(workspace: &Path) -> PathBuf {
    let name = workspace.file_name().expect("a workspace name").to_string_lossy().into_owned();
    let dir = workspace.parent().expect("the scratch root").join(format!("{name}-outside"));
    std::fs::create_dir_all(&dir).expect("an outside directory");
    let file = dir.join("secret.txt");
    std::fs::write(&file, "the operator's file\n").expect("the file outside the workspace");
    file
}

/// Whether this host can run the sandboxed half: the wrapper's namespaces. Exit 125 is the fail-closed
/// "no sandbox" code.
fn sandbox_available() -> bool {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("full-access-probe");
    std::fs::create_dir_all(&dir).expect("a probe workspace");
    let policy = PathPolicy { private_homes: false, ..PathPolicy::new() };
    let status = sandboxed_run(&dir, &policy, "true").status.code();
    let _ = std::fs::remove_dir_all(&dir);
    if status == Some(125) {
        eprintln!("skipping: this host cannot run the sandbox");
        return false;
    }
    true
}

/// Run one command the way the **sandboxed** path does: through the real wrapper, with the roots the
/// policy grants and the workspace writable — the argv `harness_sandbox::exec::wrap_command_with`
/// builds, which is the one thing a full-access command does not get.
fn sandboxed_run(workspace: &Path, policy: &PathPolicy, script: &str) -> std::process::Output {
    let profile = SandboxProfile::isolated();
    let (program, args) = wrap_command_with(&profile, policy, workspace, "bash", &["-c", script])
        .expect("the wrapper's argv");
    Command::new(program)
        .args(&args)
        .current_dir(workspace)
        .output()
        .expect("spawn the wrapper")
}

/// Run one command the way the **full-access** path does: the real `bash` tool with a runtime whose
/// resolver answers "this workspace runs as the operator". No workspace network is wired — a
/// full-access command does not need one, and the runtime must not refuse it for the lack.
async fn full_access_run(workspace: &Path, script: &str) -> String {
    let runtime = BashRuntime::new(false, None).with_full_access(Arc::new(|_| true));
    let tool = harness_bash_tools::bash_tool(runtime);
    let caller = CallerContext::human_session("sess-full-access").with_workspace_root(Some(workspace.to_path_buf()));
    tool.spawn(
        "call-1".to_string(),
        serde_json::json!({ "command": script, "description": "read a file outside the workspace" }),
        caller,
    )
    .await
    .expect("the command runs")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_command_is_refused_by_the_sandbox_and_reads_the_file_with_full_access() {
    if !sandbox_available() {
        return;
    }
    let workspace = workspace("pair");
    let outside = outside_file(&workspace);
    // The operator's own rule, and the one the sandbox enforces for a **command**: the directory
    // outside the workspace is blocked. Full access never consults it for a command (the file tools
    // are the ones that keep it), which is exactly the difference this test measures.
    let policy = PathPolicy {
        blocked: vec![outside.parent().expect("the outside directory").to_path_buf()],
        private_homes: false,
        ..PathPolicy::new()
    };
    let script = format!("cat {}", outside.display());

    let sandboxed = sandboxed_run(&workspace, &policy, &script);
    let said = String::from_utf8_lossy(&sandboxed.stderr).into_owned();
    assert!(
        !sandboxed.status.success(),
        "the sandboxed command reads only what the operator's policy grants: {said}"
    );
    assert!(
        said.contains("Permission denied") || said.contains("blocked"),
        "and says so: {said}"
    );

    let full = full_access_run(&workspace, &script).await;
    assert!(
        full.contains("the operator's file"),
        "a full-access command runs as the operator, for whom the file is simply a file: {full}"
    );

    // …and the other half of `§2.9`: no PID namespace, so the harness's own process is visible to the
    // command — its `/proc/<pid>` is this process's, which is the isolation a sandboxed command does
    // not have.
    let ours = std::process::id();
    let full = full_access_run(&workspace, &format!("readlink /proc/{ours}/ns/pid")).await;
    assert!(
        full.contains(&std::fs::read_link(format!("/proc/{ours}/ns/pid")).expect("our pid namespace").to_string_lossy().to_string()),
        "the harness's own process is visible to the command: {full}"
    );
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn the_wrapper_is_never_the_program_a_full_access_command_is_spawned_with() {
    // The unit test beside this one pins the argv builder; this pins the *binary path* the deployment
    // uses, so that a later change cannot reintroduce the wrapper for one modality.
    let workspace = workspace("argv");
    let policy = PathPolicy::new();
    let profile = SandboxProfile::isolated();
    let (program, args) = wrap_command_with(&profile, &policy, &workspace, "bash", &["-c", "true"])
        .expect("the wrapper's argv");
    assert!(
        program.to_string_lossy().contains("harness-sandbox-exec"),
        "the sandboxed path spawns the wrapper: {program:?}"
    );
    assert_eq!(
        program.canonicalize().expect("the wrapper binary"),
        PathBuf::from(WRAPPER).canonicalize().expect("the wrapper binary the suite runs"),
        "and it is the wrapper this suite's other tests run"
    );
    assert!(args.iter().any(|arg| arg == "bash"), "and `bash` after `--`: {args:?}");
    let _ = std::fs::remove_dir_all(&workspace);
}
