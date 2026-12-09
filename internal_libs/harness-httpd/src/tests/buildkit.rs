//! The workspace-scoped remote BuildKit endpoint.

use super::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct FakeBuildKitSupervisor {
    starts: AtomicUsize,
    stops: AtomicUsize,
    /// How many starts carried the store bridge.
    bridges: AtomicUsize,
    /// How many cache prunes ran, and the `keep_storage` they carried.
    prunes: AtomicUsize,
    last_keep: std::sync::Mutex<Option<u64>>,
    last_workspace: std::sync::Mutex<Option<PathBuf>>,
}

impl harness_docker_build::buildkit::BuildKitSupervisor for FakeBuildKitSupervisor {
    fn start_workspace(
        &self,
        workspace: &Path,
        bridge: Option<&harness_docker_build::buildkit::BuildKitBridge>,
    ) -> Result<harness_docker_build::buildkit::BuildKitEndpoint, String> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.bridges.fetch_add(usize::from(bridge.is_some()), Ordering::SeqCst);
        *self.last_workspace.lock().expect("fake supervisor lock") = Some(workspace.to_path_buf());
        let socket_path = PathBuf::from("/run/user/1000/harness-buildkit/fake.sock");
        let endpoint = format!("unix://{}", socket_path.display());
        Ok(harness_docker_build::buildkit::BuildKitEndpoint {
            workspace_key: "fake-workspace-key".into(),
            builder_name: "harness-fake".into(),
            buildx_create_command: format!(
                "docker buildx create --name harness-fake --driver remote --driver-opt default-load=true '{endpoint}'"
            ),
            socket_path,
            endpoint,
            state_dir: PathBuf::from("/run/user/1000/harness-buildkit/fake-state"),
            log_path: PathBuf::from("/run/user/1000/harness-buildkit/fake-state/buildkitd.log"),
            store_bridge: bridge.is_some(),
        })
    }

    fn stop_workspace(&self, _workspace: &Path) -> Result<bool, String> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    fn remove_workspace(&self, _workspace: &Path) -> Result<bool, String> {
        Ok(true)
    }

    fn prune_workspace(&self, _workspace: &Path, keep_storage: Option<u64>) -> Result<String, String> {
        self.prunes.fetch_add(1, Ordering::SeqCst);
        *self.last_keep.lock().expect("fake supervisor lock") = keep_storage;
        Ok("pruned 3 records".to_string())
    }
}

fn buildkit_hub(tag: &str, supervisor: Arc<FakeBuildKitSupervisor>) -> SessionHub {
    buildkit_hub_switched(tag, supervisor, true)
}

/// The same hub with the deployment's BuildKit switch set the way a test needs it.
fn buildkit_hub_switched(tag: &str, supervisor: Arc<FakeBuildKitSupervisor>, enabled: bool) -> SessionHub {
    let hub = hub_with_db(tag);
    let store = harness_docker_images::ImageStore::new(hub.database().root().join("container-images"));
    let manager = Arc::new(harness_docker_containers::ContainerManager::new(
        hub.database().root().join("runtime/containers"),
        store,
        Arc::new(NotebookRuntime),
    ));
    hub.with_containers(manager)
        .with_buildkit(supervisor)
        .with_buildkit_enabled(enabled)
}

fn configure_buildkit_workspace(hub: &SessionHub, workspace_id: &str, containers: bool, image_admin: bool) {
    hub.database()
        .configure_workspace(
            workspace_id,
            None,
            None,
            None,
            None,
            None,
            Some(containers),
            None,
            Some(image_admin),
            None,
            None,
        )
        .expect("configure workspace switches");
}

#[tokio::test]
async fn buildkit_endpoint_is_started_only_for_an_image_admin_workspace() {
    let supervisor = Arc::new(FakeBuildKitSupervisor::default());
    let hub = buildkit_hub("buildkit-endpoint", Arc::clone(&supervisor));
    let workspace = hub.create_workspace("builder", "/workspace/builder").expect("workspace");
    configure_buildkit_workspace(&hub, &workspace.id, true, true);
    let app = router(hub.clone());

    let (status, body) = goal_api(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/workspaces/{}/buildkit", workspace.id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["endpoint"], "unix:///run/user/1000/harness-buildkit/fake.sock", "{body}");
    assert!(body["buildx_create_command"].as_str().unwrap().contains("--driver remote"), "{body}");
    assert!(
        body["buildx_create_command"].as_str().unwrap().contains("--driver-opt default-load=true"),
        "a build through this builder lands in the store without `--load`: {body}"
    );
    assert!(
        body["docker_build_command"]
            .as_str()
            .unwrap()
            .contains("docker build -f <Dockerfile> <context>"),
        "the operator gets the flag-free `docker build -f` form BuildKit's own path serves: {body}"
    );
    assert_eq!(body["store_bridge"], true, "the endpoint serves the workspace's store");
    assert_eq!(supervisor.bridges.load(Ordering::SeqCst), 1, "the bridge reached the supervisor");
    assert_eq!(body["network"], "private slirp4netns (outbound Internet; not the workspace tap)");
    assert_eq!(supervisor.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        supervisor.last_workspace.lock().unwrap().as_deref(),
        Some(Path::new("/workspace/builder")),
    );

    let (status, body) = goal_api(
        &app,
        Request::builder()
            .method("DELETE")
            .uri(format!("/api/workspaces/{}/buildkit", workspace.id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stopped"], true, "{body}");
    assert_eq!(supervisor.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn buildkit_endpoint_refuses_missing_image_admin_or_container_switch() {
    let supervisor = Arc::new(FakeBuildKitSupervisor::default());
    let hub = buildkit_hub("buildkit-policy", Arc::clone(&supervisor));
    let workspace = hub.create_workspace("ordinary", "/workspace/ordinary").expect("workspace");
    let app = router(hub.clone());

    configure_buildkit_workspace(&hub, &workspace.id, true, false);
    let (status, body) = goal_api(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/workspaces/{}/buildkit", workspace.id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap().contains("a workspace cannot build images"), "{body}");
    assert_eq!(supervisor.starts.load(Ordering::SeqCst), 0, "policy is checked before process startup");

    configure_buildkit_workspace(&hub, &workspace.id, false, true);
    let (status, body) = goal_api(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/workspaces/{}/buildkit", workspace.id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap().contains("containers are not enabled"), "{body}");
    assert_eq!(supervisor.starts.load(Ordering::SeqCst), 0, "disabled workspace never starts BuildKit");
}

#[tokio::test]
async fn buildkit_is_refused_by_the_endpoint_when_the_deployment_turned_it_off() {
    // `--no-buildkit` / `RDH_BUILDKIT=false` / `buildkit: false`: the endpoint is a sentence naming the
    // switch rather than a process, and the cache prune is refused the same way.
    let supervisor = Arc::new(FakeBuildKitSupervisor::default());
    let hub = buildkit_hub_switched("buildkit-off", Arc::clone(&supervisor), false);
    let workspace = hub.create_workspace("builder", "/workspace/builder").expect("workspace");
    configure_buildkit_workspace(&hub, &workspace.id, true, true);
    let app = router(hub.clone());

    let (status, body) = goal_api(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/workspaces/{}/buildkit", workspace.id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap().contains("BuildKit is turned off"), "{body}");
    assert_eq!(supervisor.starts.load(Ordering::SeqCst), 0, "a disabled deployment starts nothing");

    let (status, body) = goal_api(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/workspaces/{}/buildkit/prune", workspace.id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error", "{body}");
    assert!(body["error"].as_str().unwrap().contains("BuildKit is turned off"), "{body}");
    assert_eq!(supervisor.prunes.load(Ordering::SeqCst), 0, "and prunes nothing");
}

#[tokio::test]
async fn the_buildkit_cache_prune_runs_against_the_workspace_daemon() {
    // `POST /api/workspaces/{id}/buildkit/prune` is the BuildKit counterpart of `build prune`: it starts
    // (or reuses) the workspace's daemon with the store bridge, then runs `buildctl prune` inside it.
    let supervisor = Arc::new(FakeBuildKitSupervisor::default());
    let hub = buildkit_hub("buildkit-prune", Arc::clone(&supervisor));
    let workspace = hub.create_workspace("builder", "/workspace/builder").expect("workspace");
    configure_buildkit_workspace(&hub, &workspace.id, true, true);
    let app = router(hub.clone());

    let (status, body) = goal_api(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/workspaces/{}/buildkit/prune?keep_storage=1048576", workspace.id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body["keep_storage"], 1_048_576, "{body}");
    assert_eq!(body["output"], "pruned 3 records", "{body}");
    assert_eq!(supervisor.prunes.load(Ordering::SeqCst), 1, "the supervisor pruned once");
    assert_eq!(*supervisor.last_keep.lock().unwrap(), Some(1_048_576), "with the byte floor");
    assert_eq!(supervisor.starts.load(Ordering::SeqCst), 1, "the daemon was ensured running first");

    // A prune without `keep_storage` keeps nothing: the floor is absent, not zero-by-accident.
    let (status, body) = goal_api(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/workspaces/{}/buildkit/prune", workspace.id))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(*supervisor.last_keep.lock().unwrap(), None, "{body}");
}

/// The harness stops every workspace's BuildKit daemon on the way out.
///
/// Regression, reported as *"I stop our harness and start it again, then `docker buildx ls` shows an
/// error"*: a `buildkitd` that outlives the harness is a RootlessKit process still holding its
/// workspace's state lock, so the next start fails with *"another RootlessKit is running with the same
/// state directory?"* — which the client reads as buildx *"booting a buildx builder container"*, a
/// sentence about the wrong thing. Every configured workspace is asked, including the archived reserved
/// admin one, because that is the workspace a plain `docker build` on the operator's port uses.
#[tokio::test]
async fn the_shutdown_sweep_stops_every_workspaces_buildkit_daemon() {
    let supervisor = Arc::new(FakeBuildKitSupervisor::default());
    let hub = buildkit_hub("buildkit-shutdown-sweep", Arc::clone(&supervisor));
    let workspace = hub.create_workspace("swept", "/tmp/swept").expect("a workspace");
    configure_buildkit_workspace(&hub, &workspace.id, true, true);
    let reserved = hub.ensure_admin_workspace().expect("the reserved admin workspace");

    let stopped = hub.stop_all_buildkit();
    assert!(stopped >= 1, "the workspace's daemon was running: {stopped}");
    let asked = supervisor.stops.load(Ordering::SeqCst);
    assert!(
        asked > 1,
        "every configured workspace is asked, not only the daemons that happen to be in the map: {asked}"
    );
    assert!(reserved.containers, "the reserved workspace is one of them: {}", reserved.id);
}
