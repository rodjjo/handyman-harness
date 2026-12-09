//! The agent's **container tools** (`specs/feature-sandboxed-containers.md` §8.4).
//!
//! A session whose workspace has `containers: true` can run a container of an image the workspace is
//! allowed, watch it, read its log, stop it and remove it — the same verbs the workspace's Docker socket
//! serves, from the same manager, judged by the **same policy function**
//! ([`harness_docker_admin::policy::decide`]). That is the point of calling it in process rather than
//! going through the socket: a tool call and a `docker` command in the sandbox cannot drift apart,
//! because there is one implementation of "may this workspace do this" and both go through it.
//!
//! Two rules shape every tool here, exactly as the machines' tools are shaped:
//!
//! * **a tool is scoped to the caller's workspace** — the resolver is the session's own workspace
//!   (`WorkspaceView`: its id, its root, its switch and its allow list), so no argument can name another
//!   workspace's container, and the manager would refuse it as *not found* if one tried;
//! * **the switch decides whether the tools exist**: a workspace without `containers: true` never sees
//!   them, because a tool that exists only to fail is worse than a tool that is not there.
//!
//! The operator's own doors are not here, and that is deliberate: pulling, pushing, building and
//! allowing an image are the admin surface's business (§6.2), and an agent that could widen its own
//! allow list would have authority the operator never gave it.

use std::sync::Arc;

use harness_docker_admin::policy::{decide, Action, Decision, Surface, WorkspaceView};
use harness_docker_containers::{ContainerManager, CreateRequest, VolumeMount};
use harness_docker_images::{ImageRef, Resolution};
use harness_tools::{Tool, ToolContext, ToolError};

/// The tool names, so a caller (and a test) can name the set without spelling them out.
pub const TOOL_NAMES: [&str; 9] = [
    "container_images",
    "container_list",
    "container_create",
    "container_start",
    "container_exec",
    "container_stop",
    "container_logs",
    "container_status",
    "container_remove",
];

/// The store-facing tools, for a session whose workspace is an **image administrator** (§7.4). They are
/// a separate set on purpose: the deployment registers them only for such a workspace, because a tool
/// that exists only to fail is worse than a tool that is not there.
pub const IMAGE_TOOL_NAMES: [&str; 4] = ["image_list", "image_pull", "image_remove", "image_build"];

/// Where a session's workspace is, and what it may do. `None` means the session's workspace cannot be
/// read, and the tool says so rather than guessing one.
pub type ContainerWorkspaceResolver = Arc<dyn Fn(&str) -> Option<WorkspaceView> + Send + Sync>;

/// Everything a tool needs: the manager and the workspaces (the store is the manager's).
struct Containers {
    manager: Arc<ContainerManager>,
    resolve: ContainerWorkspaceResolver,
    /// The deployment's workspaces, when this set of tools may **change one**: an image administrator's
    /// own pull or build is allowed for its workspace through
    /// [`allow_the_image_it_created`](harness_docker_admin::api::allow_the_image_it_created). The
    /// ordinary container tools carry `None` — they never add an image, and a handle they cannot use
    /// would only be a way to reach the workspace store from a tool that must not.
    workspaces: Option<Arc<dyn harness_docker_admin::api::Workspaces>>,
}

impl Containers {
    /// Resolve the caller's workspace, or the sentence that says why not.
    fn call(&self, context: &ToolContext, tool: &str) -> Result<WorkspaceView, ToolError> {
        let session_id = context
            .caller
            .session_id
            .clone()
            .ok_or_else(|| ToolError::new(tool, "this call is not scoped to a session, so it has no workspace"))?;
        (self.resolve)(&session_id).ok_or_else(|| ToolError::new(tool, "this session's workspace could not be read"))
    }

    /// The workspace's allow list, resolved against the store — what the policy is judged with.
    fn resolution(&self, workspace: &WorkspaceView) -> Result<Resolution, ToolError> {
        workspace
            .allow
            .resolve(self.manager.store())
            .map_err(|err| ToolError::new("container", format!("cannot read the workspace's allowed images: {err}")))
    }

    /// Run an action through the policy. This is the **same function** the Docker API's workspace socket
    /// calls, which is what keeps a tool call and a sandboxed `docker` command from disagreeing.
    fn judge(&self, tool: &str, workspace: &WorkspaceView, action: &Action) -> Result<(), ToolError> {
        match decide(Surface::Workspace, Some(workspace), &self.resolution(workspace)?, action) {
            Decision::Allowed => Ok(()),
            Decision::Refused(sentence) => Err(ToolError::new(tool, sentence)),
        }
    }

    /// The note a tool adds to its answer after the workspace **created** an image: it was allowed for
    /// the workspace that made it, when that workspace may administer images (it always is here — the
    /// policy above refuses a workspace that is not one).
    fn created_image_note(&self, workspace: &WorkspaceView, rule: &str) -> String {
        match &self.workspaces {
            Some(workspaces) => {
                harness_docker_admin::api::allow_the_image_it_created(workspaces.as_ref(), workspace, rule)
            }
            None => "the image is in the store; a workspace may run it only when it is on that workspace's allowed list"
                .to_string(),
        }
    }
}

/// A required string argument.
fn required_str(arguments: &serde_json::Value, name: &str, tool: &str) -> Result<String, ToolError> {
    arguments
        .get(name)
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ToolError::new(tool, format!("'{name}' is required")))
}

/// A required string list argument (`["echo", "hello!"]`): a command with at least one word in it.
fn required_strings(arguments: &serde_json::Value, name: &str, tool: &str) -> Result<Vec<String>, ToolError> {
    let words = optional_strings(arguments, name);
    if words.is_empty() {
        return Err(ToolError::new(
            tool,
            format!("'{name}' is required: the command and its arguments, as a list of words (`[\"echo\", \"hello!\"]`)"),
        ));
    }
    Ok(words)
}

/// An optional string list argument (`["a", "b"]`).
/// Docker's own rule for a named volume: a letter or digit, then letters, digits, `_`, `.` and `-`.
fn valid_volume_name(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    characters.all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-'))
}

fn optional_strings(arguments: &serde_json::Value, name: &str) -> Vec<String> {
    arguments
        .get(name)
        .and_then(|value| value.as_array())
        .map(|values| values.iter().filter_map(|value| value.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// One container as the tools report it: the few facts an agent acts on, not the operator's panel view.
fn container_line(record: &harness_docker_containers::ContainerRecord) -> serde_json::Value {
    serde_json::json!({
        "id": record.id,
        "name": record.name,
        "image": record.image,
        "state": record.status.as_docker_status(),
        "status": record.status_line(),
        "command": record.command,
        "created": record.created,
        "network": record.network.as_ref().map(|network| network.cidr.clone()),
    })
}

/// The tool macro, mirroring the machines': a name, the two descriptions a model reads, the schema, and a
/// synchronous body.
macro_rules! container_tool {
    ($shared:ident, $name:expr, $description:expr, $prompt:expr, $parameters:expr, $body:path) => {{
        // The shared state is **passed in**, not referenced: a `macro_rules!` body is hygienic and
        // cannot see the caller's bindings at all, which is what the first version of this macro ran
        // into. `shared` is introduced here and used only here, so the closure below captures it.
        let shared = Arc::clone(&$shared);
        Tool::builder($name, Some($description.to_string()), $parameters)
            .short_system_prompt($prompt)
            .handler(Arc::new(move |context, arguments| {
                let shared = Arc::clone(&shared);
                Box::pin(async move {
                    let workspace = shared.call(&context, $name)?;
                    $body(&shared, $name, &workspace, &arguments)
                })
            }))
    }};
}

/// The same, for a body that has to be **async** — the pull, which talks to a registry. Kept separate
/// rather than making every body async, so the synchronous ones stay plain functions.
macro_rules! container_async_tool {
    ($shared:ident, $name:expr, $description:expr, $prompt:expr, $parameters:expr, $body:path) => {{
        let shared = Arc::clone(&$shared);
        Tool::builder($name, Some($description.to_string()), $parameters)
            .short_system_prompt($prompt)
            .handler(Arc::new(move |context, arguments| {
                let shared = Arc::clone(&shared);
                Box::pin(async move {
                    let workspace = shared.call(&context, $name)?;
                    $body(&shared, $name, &workspace, &arguments).await
                })
            }))
    }};
}

/// Every container tool, in the order the model is offered them.
pub fn container_tools(manager: Arc<ContainerManager>, resolve: ContainerWorkspaceResolver) -> Vec<Tool> {
    let containers = Arc::new(Containers { manager, resolve, workspaces: None });
    vec![
        container_tool!(
            containers,
            "container_images",
            "List the images this workspace may run.",
            "call `container_images` before creating a container: it answers the images the operator has \
             allowed for this workspace, with the digest you run them by. An image that is not listed \
             cannot be run here, and asking the operator to pull and allow one is the way to get it — a \
             workspace cannot pull images itself.",
            serde_json::json!({ "type": "object", "properties": {} }),
            images
        ),
        container_tool!(
            containers,
            "container_list",
            "List this workspace's containers and what each one is doing.",
            "call `container_list` to see what is running in this workspace — the containers you started \
             and any another session of the same workspace started. It answers each container's id, name, \
             image, state and the address it holds on the workspace's network.",
            serde_json::json!({ "type": "object", "properties": {} }),
            list
        ),
        container_tool!(
            containers,
            "container_create",
            "Create a container from an image this workspace may run.",
            "create a container with `container_create`, then start it with `container_start`. Give the \
             `image` exactly as `container_images` lists it (a digest is safest: a tag can move). \
             `command` replaces the image's own command, `env` adds environment, `volumes` names durable \
             storage inside this workspace (`[\"data:/var/lib/data\"]`) — a host path is refused, and so is \
             anything else that would leave the workspace. The container is created stopped; nothing runs \
             until you start it.",
            serde_json::json!({
                "type": "object",
                "required": ["image"],
                "properties": {
                    "image": { "type": "string", "description": "An image from `container_images` (its digest, or a tag that resolves to one the workspace is allowed)." },
                    "name": { "type": "string", "description": "A name for the container, which is also its DNS name (`ctr-<name>`) on the workspace's network. Letters, digits, '-', '_' and '.'; 63 characters at most. One is generated when you do not give one." },
                    "command": { "type": "array", "items": { "type": "string" }, "description": "The command and arguments, replacing the image's own command (its entrypoint still runs)." },
                    "env": { "type": "array", "items": { "type": "string" }, "description": "`NAME=value` pairs, which win over the image's environment." },
                    "workdir": { "type": "string", "description": "The working directory inside the container, over the image's." },
                    "volumes": { "type": "array", "items": { "type": "string" }, "description": "Named volumes as `name:/path` inside the container. The volume's bytes live in this workspace and outlive the container." },
                    "memory_mb": { "type": "integer", "description": "A memory ceiling in megabytes, when the deployment's cgroup delegation enforces it." },
                    "cpus": { "type": "number", "description": "A CPU ceiling in cores (for example 1.5)." },
                    "remove": { "type": "boolean", "description": "Remove the container when its command ends (Docker's `--rm`), so a one-shot run leaves nothing behind. Its named volumes stay, and the image is untouched." }
                }
            }),
            create
        ),
        container_tool!(
            containers,
            "container_start",
            "Start a created container.",
            "start a container with `container_start` and it runs until its command ends or you stop it. \
             Its output is captured: read it with `container_logs`. On the workspace's network it answers \
             to `ctr-<name>`, and the machines of this workspace can reach it at its address.",
            serde_json::json!({
                "type": "object",
                "required": ["container"],
                "properties": { "container": { "type": "string", "description": "The container's id (a prefix is enough) or its name, from `container_list`." } }
            }),
            start
        ),
        container_tool!(
            containers,
            "container_exec",
            "Run a command inside a running container.",
            "call `container_exec` to run a command **inside** a container that is running — a shell line, \
             a program the image has, a look at what the container's own process sees. It runs in the \
             container's namespaces, with the container's environment and working directory (pass `env` \
             to add or override values for this one command), so its output is the container's view and \
             anything it writes lands on the container's own filesystem. The command must be one the image \
             contains and must not need a terminal: read the container's output with `container_logs`, and \
             use `container_exec` for a one-off question.",
            serde_json::json!({
                "type": "object",
                "required": ["container", "command"],
                "properties": {
                    "container": { "type": "string" },
                    "command": { "type": "array", "items": { "type": "string" }, "description": "The command and its arguments, as a list of words (`[\"echo\", \"hello!\"]`)." },
                    "env": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "`NAME=value` pairs for this command, over the container's own environment (`[\"GREETING=hi\"]`)."
                    }
                }
            }),
            exec
        ),
        container_tool!(
            containers,
            "container_stop",
            "Stop a running container.",
            "stop a container with `container_stop`: it is asked to stop (SIGTERM) and killed if it does not \
             within the grace period. A container that has already exited is not an error — the tool \
             answers its final state either way.",
            serde_json::json!({
                "type": "object",
                "required": ["container"],
                "properties": {
                    "container": { "type": "string" },
                    "timeout_s": { "type": "integer", "description": "How long to wait between the request and the kill (default 10)." }
                }
            }),
            stop
        ),
        container_tool!(
            containers,
            "container_logs",
            "Read a container's output.",
            "read what a container printed with `container_logs`. Its output is bounded by what it wrote, so \
             ask for a `tail` when a container is chatty. A container's log is the first place to look when \
             it exits immediately: a command that could not be found, or a program that refused to start, \
             says so there.",
            serde_json::json!({
                "type": "object",
                "required": ["container"],
                "properties": {
                    "container": { "type": "string" },
                    "tail": { "type": "integer", "description": "Only the last this many lines (default: all of it)." }
                }
            }),
            logs
        ),
        container_tool!(
            containers,
            "container_status",
            "One container's state, exit status and address.",
            "ask `container_status` when a container's state matters: it answers the state, how it ended \
             (the exit code, and whether the kernel's OOM killer took it), the address it holds on the \
             workspace's network, and the exact time it started and finished.",
            serde_json::json!({
                "type": "object",
                "required": ["container"],
                "properties": { "container": { "type": "string" } }
            }),
            status
        ),
        container_tool!(
            containers,
            "container_remove",
            "Remove a container, keeping or taking its volumes.",
            "remove a container with `container_remove` when you are done with it. Its **volumes are kept** \
             unless you ask for them (`volumes: true`), because a volume is data the operator may mean to \
             keep; a running container is stopped first. Removing the images is not something a workspace \
             can do.",
            serde_json::json!({
                "type": "object",
                "required": ["container"],
                "properties": {
                    "container": { "type": "string" },
                    "volumes": { "type": "boolean", "description": "Also remove the named volumes this container declared (default false)." }
                }
            }),
            remove
        ),
    ]
}

/// The **store-facing** tools: what a session gets when its workspace is an image administrator
/// (`specs/feature-sandboxed-containers.md` §7.4, requirement 14).
///
/// They are not part of [`container_tools`], and that separation is the design: the deployment registers
/// this set only for a workspace the operator marked, so an ordinary container workspace has no tool
/// that could reach the store at all. Each handler still judges the **same policy** the workspace socket
/// does, so a set registered wrongly is refused rather than trusted.
pub fn image_tools(
    manager: Arc<ContainerManager>,
    resolve: ContainerWorkspaceResolver,
    workspaces: Arc<dyn harness_docker_admin::api::Workspaces>,
) -> Vec<Tool> {
    let containers = Arc::new(Containers { manager, resolve, workspaces: Some(workspaces) });
    vec![
        container_tool!(
            containers,
            "image_list",
            "List every image in the harness's shared store.",
            "call `image_list` to see what the harness holds — **every** image, not only the ones this workspace may run, which is what an image administrator manages. Each entry carries its digest, its tags, its size and the name it declares.",
            serde_json::json!({ "type": "object", "properties": {} }),
            image_list
        ),
        container_async_tool!(
            containers,
            "image_pull",
            "Pull an image from a registry into the harness's store.",
            "pull an image with `image_pull`: it is fetched from its registry, verified layer by layer, and stored once (a layer another image already has is not downloaded again). Everything fetched is shared with every workspace, so pull what the workspaces need rather than what one of them wants. Because this workspace is an **image administrator**, the image it pulls is allowed for this workspace at once, so it can be run here straight away (the operator's own allow list still decides what any *other* workspace may run).",
            serde_json::json!({
                "type": "object",
                "required": ["image"],
                "properties": {
                    "image": { "type": "string", "description": "The image to pull: `alpine:3.20`, `ghcr.io/owner/app:v1`, or a digest. A bare name means `:latest`." }
                }
            }),
            image_pull
        ),
        container_tool!(
            containers,
            "image_remove",
            "Remove an image from the harness's store.",
            "remove an image with `image_remove` by its digest or a tag that resolves to one. Its layers are reclaimed only when no other image names them, so removing an image that shares a base layer with another costs nothing. A workspace that is **allowed** an image keeps being allowed it: the rule stays and the next create is refused with a sentence until the image is back.",
            serde_json::json!({
                "type": "object",
                "required": ["image"],
                "properties": {
                    "image": { "type": "string", "description": "The image's digest, or a tag that resolves to one." }
                }
            }),
            image_remove
        ),
        container_tool!(
            containers,
            "image_build",
            "Build an image from a Dockerfile.",
            "Build an image from a Dockerfile. The engine reads a Dockerfile, multi-stage included: FROM (the image must already be in the store), FROM ... AS, COPY --from=<stage|image>, RUN, COPY, ADD, ENV, ARG, WORKDIR, USER, CMD, ENTRYPOINT, EXPOSE, LABEL, VOLUME and SHELL. The text you pass is the whole build context, so a COPY has nothing else to find. An instruction this build does not implement is refused by name and line, never skipped.",
            serde_json::json!({
                "type": "object",
                "required": ["dockerfile"],
                "properties": {
                    "dockerfile": { "type": "string", "description": "The Dockerfile's text." },
                    "tag": { "type": "string", "description": "The tag to record the built image under." }
                }
            }),
            image_build
        ),
    ]
}

// ------------------------------------------------------------------ the bodies

/// The images the workspace may run: **filtered** to its allow list, exactly as the socket's answer is.
fn images(containers: &Containers, tool: &str, workspace: &WorkspaceView, _arguments: &serde_json::Value) -> Result<String, ToolError> {
    containers.judge(tool, workspace, &Action::ListImages)?;
    let resolution = containers.resolution(workspace)?;
    let images = containers
        .manager
        .store()
        .list_images()
        .map_err(|err| ToolError::new(tool, err))?;
    let listed: Vec<serde_json::Value> = images
        .iter()
        .filter(|image| resolution.allows(&image.id))
        .map(|image| {
            serde_json::json!({
                "id": image.id.to_string(),
                "tags": image.refs.iter().map(ImageRef::to_string).collect::<Vec<_>>(),
                "size": image.size,
                "name": image.display_name(),
            })
        })
        .collect();
    Ok(serde_json::json!({ "images": listed, "count": listed.len() }).to_string())
}

/// Every image in the shared store — the **unfiltered** view, which is what the switch buys.
fn image_list(containers: &Containers, tool: &str, workspace: &WorkspaceView, _arguments: &serde_json::Value) -> Result<String, ToolError> {
    containers.judge(tool, workspace, &Action::ListStore)?;
    let images = containers.manager.store().list_images().map_err(|err| ToolError::new(tool, err))?;
    let listed: Vec<serde_json::Value> = images
        .iter()
        .map(|image| {
            serde_json::json!({
                "id": image.id.to_string(),
                "tags": image.refs.iter().map(ImageRef::to_string).collect::<Vec<_>>(),
                "size": image.size,
                "name": image.display_name(),
                "platform": image.platform.key(),
            })
        })
        .collect();
    Ok(serde_json::json!({ "images": listed, "count": listed.len() }).to_string())
}

/// Pull an image into the shared store.
async fn image_pull(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    let reference = required_str(arguments, "image", tool)?;
    let reference = ImageRef::parse(&reference).map_err(|err| ToolError::new(tool, err))?;
    containers.judge(tool, workspace, &Action::Pull { reference: reference.to_string() })?;
    // The same client the operator's admin surface drives. Credentials are the deployment's to supply
    // (`registries.yml` and `${VAR}` references are not wired yet), so this is an anonymous pull.
    let client = harness_docker_images::RegistryClient::new().map_err(|err| ToolError::new(tool, err))?;
    // The credentials the deployment declared for this registry, with every `${VAR}` expanded from the
    // harness process (`registries.yml`, §8.1): a private registry works without a secret on disk.
    let credentials = containers.manager.store().credentials_for(&reference);
    let report = client
        .pull(
            containers.manager.store(),
            &reference,
            &harness_docker_images::Platform::host(),
            credentials.as_ref(),
        )
        .await
        .map_err(|err| ToolError::new(tool, err))?;
    Ok(serde_json::json!({
        "pulled": report.document.id.to_string(),
        "reference": report.reference.to_string(),
        "stored_layers": report.stored_blobs,
        "reused_layers": report.reused_blobs,
        // Said out loud, because it is what the next call depends on: the workspace that pulled the
        // image may run it, and every **other** workspace still needs the operator's allow list.
        "note": containers.created_image_note(workspace, &reference.to_string()),
    })
    .to_string())
}

/// Remove an image, reclaiming the layers no other image names.
fn image_remove(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    let name = required_str(arguments, "image", tool)?;
    containers.judge(tool, workspace, &Action::RemoveImage { reference: name.clone() })?;
    let store = containers.manager.store();
    // A tag or a bare digest, read by the same helper the API uses: `image_remove` is called with
    // whatever `container_images` printed, and that is a digest.
    let digest = match store.resolve_selector(&name) {
        Ok(digest) => digest,
        Err(err) => return Err(ToolError::new(tool, err)),
    };
    let Some(digest) = digest else {
        return Err(ToolError::new(tool, format!("no image '{name}' is in the store")));
    };
    match store.remove_image(&digest) {
        Ok(true) => {
            let collected = store.garbage_collect().map_err(|err| ToolError::new(tool, err))?;
            Ok(serde_json::json!({
                "removed": digest.to_string(),
                "blobs_reclaimed": collected.len(),
                "note": "the image is gone from the store; a workspace that was allowed it keeps the rule and is refused until it comes back",
            })
            .to_string())
        }
        Ok(false) => Err(ToolError::new(tool, format!("no image '{name}' is in the store"))),
        Err(err) => Err(ToolError::new(tool, err)),
    }
}

/// `image_build` — the Dockerfile engine (`specs/feature-sandboxed-containers.md` §6.6), in process.
///
/// The tool takes the Dockerfile's **text**, so that text is the whole build context: a `COPY` finds
/// nothing beside it, which is what a one-file context means. The engine is the same one
/// `POST /build` calls, judged by the same policy first, so an ordinary workspace is refused here
/// exactly where its socket would refuse it.
fn image_build(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    containers.judge(tool, workspace, &Action::Build)?;
    let Some(text) = arguments.get("dockerfile").and_then(|value| value.as_str()) else {
        return Err(ToolError::new(tool, "`dockerfile` is required: the Dockerfile's text"));
    };
    let tag = arguments.get("tag").and_then(|value| value.as_str()).filter(|tag| !tag.is_empty());
    let tags = match tag {
        Some(tag) => vec![harness_docker_images::ImageRef::parse(tag).map_err(|err| ToolError::new(tool, err))?],
        None => Vec::new(),
    };
    // The context is a directory of the store's own: `incoming/` is swept at start-up, so a killed build
    // leaves nothing behind.
    let context = containers
        .manager
        .store()
        .incoming_dir()
        .join(format!("tool-build-{}", uuid::Uuid::new_v4()));
    if let Err(err) = std::fs::create_dir_all(&context) {
        return Err(ToolError::new(tool, format!("cannot prepare the build: {err}")));
    }
    let written = std::fs::write(context.join("Dockerfile"), text);
    if let Err(err) = written {
        let _ = std::fs::remove_dir_all(&context);
        return Err(ToolError::new(tool, format!("cannot write the Dockerfile: {err}")));
    }
    // `no_cache` is the tool's own argument: an agent that wants a step re-run says so. `--cache-from` is
    // the client's spelling and stays with the CLI (the store's cache is shared by every build anyway).
    let no_cache = arguments.get("no_cache").and_then(|value| value.as_bool()).unwrap_or(false);
    let request = harness_docker_build::BuildRequest {
        context: context.clone(),
        dockerfile: "Dockerfile".to_string(),
        tags,
        build_args: std::collections::BTreeMap::new(),
        no_cache,
        cache_from: Vec::new(),
    };
    let built = harness_docker_build::build(&containers.manager, &workspace.reference, &request);
    let _ = std::fs::remove_dir_all(&context);
    match built {
        Ok(report) => {
            // A build that named no tag is allowed by its **digest**, which is the only name it has —
            // the same rule the operator would have had to write by hand.
            let rule = report
                .refs
                .first()
                .map(|reference| reference.to_string())
                .unwrap_or_else(|| report.image.id.to_string());
            Ok(serde_json::json!({
                "image": report.image.id.to_string(),
                "short": report.image.id.short(),
                "refs": report.refs.iter().map(|reference| reference.to_string()).collect::<Vec<_>>(),
                "layers": report.layers,
                "steps": report.steps,
                "note": containers.created_image_note(workspace, &rule),
            })
            .to_string())
        }
        Err(err) => Err(ToolError::new(tool, err)),
    }
}

/// The workspace's containers.
fn list(containers: &Containers, tool: &str, workspace: &WorkspaceView, _arguments: &serde_json::Value) -> Result<String, ToolError> {
    containers.judge(tool, workspace, &Action::ListContainers)?;
    let records = containers
        .manager
        .list(&workspace.reference)
        .map_err(|err| ToolError::new(tool, err))?;
    let listed: Vec<serde_json::Value> = records.iter().map(container_line).collect();
    Ok(serde_json::json!({ "containers": listed, "count": listed.len() }).to_string())
}

/// Create a container of an allowed image.
fn create(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    let image_reference = required_str(arguments, "image", tool)?;
    // A digest the workspace is allowed, a tag that resolves to one, or the digest as the client wrote it
    // — the policy asks about the **digest**, because that is what cannot move under a running container.
    let digest = containers
        .manager
        .store()
        .resolve_selector(&image_reference)
        .map_err(|err| ToolError::new(tool, err))?;
    let Some(digest) = digest else {
        return Err(ToolError::new(
            tool,
            format!("no image '{image_reference}' is in the store; the operator pulls it, then allows it for this workspace"),
        ));
    };
    containers.judge(
        tool,
        workspace,
        &Action::Create { image: Some(image_reference.clone()), digest: Some(digest.clone()), refused: Vec::new() },
    )?;
    let document = containers
        .manager
        .store()
        .get_image(&digest)
        .map_err(|err| ToolError::new(tool, err))?;

    let name = match arguments.get("name").and_then(|value| value.as_str()) {
        Some(name) => harness_docker_containers::normalize_name(name).map_err(|err| ToolError::new(tool, err))?,
        None => format!("c-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
    };
    // The same rules the Docker API applies (`specs/feature-sandboxed-containers.md` §7.3): a source with
    // a `/` is a **path inside the workspace** (`./project:/project`), one without is a **named volume**.
    // A tool call is never the operator's port, so a path may never leave the workspace.
    let mut volumes: Vec<VolumeMount> = Vec::new();
    let mut binds = Vec::new();
    for volume in optional_strings(arguments, "volumes") {
        let mut parts = volume.splitn(3, ':');
        let (Some(source), Some(path)) = (parts.next(), parts.next()) else {
            return Err(ToolError::new(tool, format!("'{volume}' is not a volume: write it as `<source>:<path>`")));
        };
        let read_only = match parts.next() {
            None | Some("rw") => false,
            Some("ro") => true,
            Some(other) => {
                return Err(ToolError::new(
                    tool,
                    format!("'{other}' is not a volume mode: write `ro` (read only) or `rw`"),
                ))
            }
        };
        if source.contains('/') {
            let bind = harness_docker_containers::spec::PathBind::checked(
                &workspace.reference.root,
                source,
                path,
                read_only,
                false,
            )
            .map_err(|sentence| ToolError::new(tool, sentence))?;
            binds.push(bind);
            continue;
        }
        if !valid_volume_name(source) {
            return Err(ToolError::new(
                tool,
                format!(
                    "'{source}' is not a volume name: a name starts with a letter or digit and uses letters, \
                     digits, `_`, `.` and `-`; a **path** starts with `/` or `./`"
                ),
            ));
        }
        volumes.push(VolumeMount { name: source.to_string(), path: path.to_string(), copy_image_contents: false });
    }
    let request = CreateRequest {
        name,
        session: None,
        entrypoint: None,
        command: optional_strings(arguments, "command"),
        env: optional_strings(arguments, "env"),
        workdir: arguments.get("workdir").and_then(|value| value.as_str()).map(str::to_string),
        user: None,
        hostname: None,
        volumes,
        binds,
        // A tool call publishes nothing: a command the agent runs is itself a peer of the workspace's
        // network, so it reaches a container at `ctr-<name>:<port>` without a published port in the way.
        ports: Vec::new(),
        exposed_ports: Vec::new(),
        labels: std::collections::BTreeMap::new(),
        tty: false,
        stdin_open: false,
        healthcheck: None,
        memory_limit: arguments
            .get("memory_mb")
            .and_then(|value| value.as_u64())
            .filter(|megabytes| *megabytes > 0)
            .map(|megabytes| megabytes * 1024 * 1024),
        cpu_limit: arguments.get("cpus").and_then(|value| value.as_f64()).filter(|cpus| *cpus > 0.0),
        // `remove: true` is Docker's `--rm`: the container goes when its command ends, so a one-shot run
        // does not leave a stopped container for the operator to clean up. Volumes stay.
        auto_remove: arguments.get("remove").and_then(|value| value.as_bool()).unwrap_or(false),
    };
    let record = containers
        .manager
        .create(&workspace.reference, &document, &request)
        .map_err(|err| ToolError::new(tool, err))?;
    Ok(serde_json::json!({
        "created": container_line(&record),
        // A container that asked to be removed says so here: an agent that planned to read it later has to
        // know it will not be there.
        "next": if record.auto_remove {
            format!(
                "start it with container_start (container=\"{}\") — it removes itself when its command ends",
                record.name
            )
        } else {
            format!("start it with container_start (container=\"{}\")", record.name)
        },
    })
    .to_string())
}

/// Start a created container. The wait is reaped by a task, exactly as the socket's start does.
fn start(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    let id = required_str(arguments, "container", tool)?;
    containers.judge(tool, workspace, &Action::Start { id: id.clone() })?;
    let record = containers
        .manager
        .start(&workspace.reference, &id)
        .map_err(|err| ToolError::new(tool, err))?;
    // The container outlives this call: its exit is recorded by a task of its own (the same one the
    // Docker API hands over), so a long-running container does not hold the model's turn open.
    let manager = containers.manager.clone();
    let reference = workspace.reference.clone();
    let container_id = record.id.clone();
    tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || manager.wait_for(&reference, &container_id, None)).await;
    });
    Ok(serde_json::json!({ "started": container_line(&record) }).to_string())
}

/// Run a command inside a running container.
fn exec(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    let id = required_str(arguments, "container", tool)?;
    let command = required_strings(arguments, "command", tool)?;
    // `NAME=value` pairs the caller adds to the container's own environment, which is the base — the same
    // rule `docker exec -e` follows, and the only way to pass a value the command needs without baking it
    // into the image.
    let env = optional_strings(arguments, "env");
    containers.judge(tool, workspace, &Action::Exec { id: id.clone() })?;
    let output = containers
        .manager
        .exec(&workspace.reference, &id, &command, &env)
        .map_err(|err| ToolError::new(tool, err))?;
    // What the command printed, bounded the way every other tool's answer is — and the exit status, which
    // is what tells an agent whether the command it ran actually worked.
    let stdout = truncate(&output.stdout, EXEC_OUTPUT_CHARS);
    let stderr = truncate(&output.stderr, EXEC_OUTPUT_CHARS);
    let mut answer = serde_json::json!({
        "container": id,
        "command": command,
        "exit_code": output.exit.code,
        "stdout": stdout,
        "stderr": stderr,
    });
    if output.exit.code != 0 {
        answer["note"] = serde_json::json!(
            "the command exited non-zero: read its stderr above, or `container_logs` for the container's own output"
        );
    }
    Ok(answer.to_string())
}

/// How much of one stream an `exec` answer carries. The same order as the other tools' bounds: enough for
/// a command's real output, and a sentence when it was cut rather than a silent truncation.
const EXEC_OUTPUT_CHARS: usize = 16_000;

/// `text` up to `max` characters, with a footer saying what was dropped.
fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    let dropped = text.chars().count() - max;
    format!("{kept}\n… ({dropped} more characters; ask for a narrower command, or read the container's log)")
}

/// Stop a container.
fn stop(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    let id = required_str(arguments, "container", tool)?;
    containers.judge(tool, workspace, &Action::Stop { id: id.clone() })?;
    let grace = arguments
        .get("timeout_s")
        .and_then(|value| value.as_u64())
        .map(std::time::Duration::from_secs)
        .unwrap_or(harness_docker_containers::DEFAULT_GRACE);
    let record = containers
        .manager
        .stop(&workspace.reference, &id, grace)
        .map_err(|err| ToolError::new(tool, err))?;
    Ok(serde_json::json!({ "stopped": container_line(&record) }).to_string())
}

/// A container's log.
fn logs(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    let id = required_str(arguments, "container", tool)?;
    containers.judge(tool, workspace, &Action::Logs { id: id.clone() })?;
    let tail = arguments.get("tail").and_then(|value| value.as_u64()).map(|tail| tail as usize);
    let text = containers
        .manager
        .logs(&workspace.reference, &id, tail)
        .map_err(|err| ToolError::new(tool, err))?;
    // The log can be long and the model's context is not: the house rule is to bound what a tool returns,
    // and to say what was cut rather than to cut silently.
    const LIMIT: usize = 32 * 1024;
    if text.len() > LIMIT {
        let mut cut = text.clone();
        cut.truncate(LIMIT);
        while !cut.is_char_boundary(cut.len()) {
            cut.pop();
        }
        return Ok(format!("{cut}\n… ({} bytes in all; ask for a `tail`)", text.len()));
    }
    Ok(if text.is_empty() { "(the container has written nothing)".to_string() } else { text })
}

/// One container's state.
fn status(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    let id = required_str(arguments, "container", tool)?;
    containers.judge(tool, workspace, &Action::Inspect { id: id.clone() })?;
    let record = containers
        .manager
        .get(&workspace.reference, &id)
        .map_err(|err| ToolError::new(tool, err))?;
    Ok(serde_json::json!({
        "container": container_line(&record),
        "exit": record.exit.as_ref().map(|exit| serde_json::json!({
            "code": exit.code,
            "signal": exit.signal,
            "oom_killed": exit.oom_killed,
        })),
        "started_at": record.started_at,
        "finished_at": record.finished_at,
    })
    .to_string())
}

/// Remove a container, keeping its volumes unless asked.
fn remove(containers: &Containers, tool: &str, workspace: &WorkspaceView, arguments: &serde_json::Value) -> Result<String, ToolError> {
    let id = required_str(arguments, "container", tool)?;
    containers.judge(tool, workspace, &Action::Remove { id: id.clone() })?;
    let volumes = arguments.get("volumes").and_then(|value| value.as_bool()).unwrap_or(false);
    containers
        .manager
        .remove(&workspace.reference, &id, volumes)
        .map_err(|err| ToolError::new(tool, err))?;
    Ok(serde_json::json!({ "removed": id, "volumes_removed": volumes }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_docker_containers::{ContainerSpec, ExecOutput, Exit, Runtime, Spawned, WorkspaceRef};
    use harness_docker_images::{AllowList, Digest, ImageStore};
    use harness_tools::CallerContext;
    use std::path::PathBuf;
    use std::time::Duration;

    /// A runtime that records nothing and answers like a container that is **running**: these tests are
    /// about the tools' answers and the policy, not about the kernel (which the container crate's own
    /// live tests cover end to end).
    ///
    /// It used to answer every `wait` with an immediate clean exit, which is not what a container does
    /// and was a race: `container_start` opens a background wait, so the record was flipped to `exited`
    /// before a test could read `running` — the status assertion below failed about one run in six. A
    /// container ends when the harness **stops** it, so `wait` answers "still running" (`None`) until a
    /// `signal` says otherwise.
    #[derive(Default)]
    struct FakeRuntime {
        /// The pids the harness has stopped. Keyed by pid, which for this double is this test process's
        /// own: it runs nothing, so one container at a time is all any of these tests start.
        stopped: std::sync::Mutex<std::collections::HashSet<u32>>,
    }

    impl Runtime for FakeRuntime {
        /// The double runs nothing interactive: the tools' tests are about the answers an agent reads.
        fn exec_stream(
            &self,
            _spec: &ContainerSpec,
            _pid: u32,
            _command: &[String],
            _tty: bool,
            _env: &[String],
        ) -> Result<harness_docker_containers::ExecProcess, String> {
            Err("this runtime cannot run an interactive command".to_string())
        }

        fn create(&self, _spec: &ContainerSpec) -> Result<(), String> {
            Ok(())
        }
        fn spawn(&self, _spec: &ContainerSpec) -> Result<Spawned, String> {
            let pid = std::process::id();
            // A start clears the stop: a container that was stopped and started again is running (and a
            // real one is a new process, so the double must not remember the old stop).
            self.stopped.lock().expect("the stop set").remove(&pid);
            Ok(Spawned { pid, init_pid: pid, tap: None, stdio: None })
        }
        fn signal(&self, _spec: &ContainerSpec, pid: u32, _signal: i32) -> Result<(), String> {
            self.stopped.lock().expect("the stop set").insert(pid);
            Ok(())
        }
        fn wait(&self, _spec: &ContainerSpec, pid: u32, _timeout: Option<Duration>) -> Result<Option<Exit>, String> {
            // Still running until something stopped it — which is what the manager records, so a caller
            // that reads the state between `start` and `stop` really does see `running`.
            if self.stopped.lock().expect("the stop set").contains(&pid) {
                Ok(Some(Exit::code(0)))
            } else {
                Ok(None)
            }
        }
        /// What a command run inside a container prints, without a kernel: the tools' tests are about
        /// the answers an agent reads, and the mechanism has the container crate's own live tests.
        fn exec(
            &self,
            _spec: &ContainerSpec,
            _pid: u32,
            command: &[String],
            env: &[String],
        ) -> Result<ExecOutput, String> {
            Ok(ExecOutput {
                stdout: format!("ran: {} with [{}]\n", command.join(" "), env.join(", ")),
                stderr: String::new(),
                exit: Exit::code(0),
            })
        }
        fn destroy(&self, _spec: &ContainerSpec) -> Result<(), String> {
            Ok(())
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        harness_docker_testkit::tidy("harness-docker-tools-");
        let dir = std::env::temp_dir().join(format!("harness-docker-tools-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// An image in the store, tagged `alpine:3.20`, with one layer a container could unpack.
    fn an_image(store: &ImageStore) -> harness_docker_images::ImageDocument {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(5);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "etc/motd", &b"hello"[..]).expect("a tar entry");
        let tar = builder.into_inner().expect("the archive");
        let layer = store.put_blob_bytes(&tar).expect("the layer");
        let config = store.put_blob_bytes(b"a config").expect("the config");
        let mut image = harness_docker_images::ImageDocument::new(
            Digest::of_bytes(b"a manifest"),
            "application/vnd.oci.image.manifest.v1+json",
            harness_docker_images::Platform::host(),
            config,
            harness_docker_images::ImageConfig { cmd: vec!["/bin/true".to_string()], ..Default::default() },
            vec![harness_docker_images::Layer {
                digest: layer,
                size: tar.len() as u64,
                media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
            }],
            "docker.io",
        );
        image.add_ref(ImageRef::parse("alpine:3.20").expect("a reference"));
        store.put_image(&image).expect("the image");
        image
    }

    /// The tools, and the workspace they are scoped to.
    /// A `Workspaces` that **records** what it was asked to allow, and can be told to refuse — the
    /// deployment's own write is what an image administrator's pull or build goes through, so a test
    /// asserts both halves: that it happened, and that it did not happen for a failure.
    #[derive(Default)]
    struct RecordingWorkspaces {
        allowed: std::sync::Mutex<Vec<(String, String)>>,
        refuse: bool,
    }

    impl RecordingWorkspaces {
        fn allowing() -> Arc<Self> {
            Arc::new(RecordingWorkspaces::default())
        }
        fn refusing() -> Arc<Self> {
            Arc::new(RecordingWorkspaces { refuse: true, ..RecordingWorkspaces::default() })
        }
        fn rules(&self) -> Vec<(String, String)> {
            self.allowed.lock().expect("the recording lock").clone()
        }
    }

    impl harness_docker_admin::api::Workspaces for RecordingWorkspaces {
        fn find(&self, _id_or_name: &str) -> Option<WorkspaceView> {
            None
        }
        fn all(&self) -> Vec<WorkspaceView> {
            Vec::new()
        }
        fn allow_image(&self, workspace: &str, rule: &str) -> Result<(), String> {
            if self.refuse {
                return Err("the workspace store is read-only in this test".to_string());
            }
            self.allowed
                .lock()
                .expect("the recording lock")
                .push((workspace.to_string(), rule.to_string()));
            Ok(())
        }
    }

    struct Fixture {
        tools: Vec<Tool>,
        store: ImageStore,
        workspace: WorkspaceView,
        root: PathBuf,
        image: harness_docker_images::ImageDocument,
        /// The manager behind the tools: a test that has to look at a **record** (rather than at an answer)
        /// reads it through this.
        manager: Arc<ContainerManager>,
        /// What the tools asked the deployment to allow, and whether they were told no.
        allowed: Arc<RecordingWorkspaces>,
    }

    /// A workspace whose switch is `image_admin`, so the second set is what its sessions get.
    fn an_image_admin_fixture(tag: &str) -> Fixture {
        let root = scratch(tag);
        let store = ImageStore::new(root.join("container-images"));
        let image = an_image(&store);
        let manager = Arc::new(ContainerManager::new(root.join("runtime/containers"), store.clone(), Arc::new(FakeRuntime::default())));
        let workspace_root = root.join("ws");
        std::fs::create_dir_all(&workspace_root).expect("the workspace");
        let mut allow = AllowList::new();
        allow.add(&store, &image.id.to_string()).expect("the rule");
        let workspace = WorkspaceView {
            reference: WorkspaceRef { id: "ws-1".to_string(), root: workspace_root },
            enabled: true,
            image_admin: true,
            allow,
        };
        let resolve: ContainerWorkspaceResolver = {
            let workspace = workspace.clone();
            Arc::new(move |_session: &str| Some(workspace.clone()))
        };
        let allowed = RecordingWorkspaces::allowing();
        let tools = image_tools(Arc::clone(&manager), resolve, allowed.clone());
        Fixture { tools, store, workspace, root, image, manager, allowed }
    }

    /// The manager and resolver of an existing fixture, so a test can register the **other** set against
    /// the same workspace (which is how "a set registered wrongly is refused" is proved).
    fn ordinary_tools_manager(fixture: &Fixture) -> Arc<ContainerManager> {
        Arc::new(ContainerManager::new(
            fixture.root.join("runtime/containers"),
            fixture.store.clone(),
            Arc::new(FakeRuntime::default()),
        ))
    }

    fn ordinary_resolver(fixture: &Fixture) -> ContainerWorkspaceResolver {
        let workspace = fixture.workspace.clone();
        Arc::new(move |_session: &str| Some(workspace.clone()))
    }

    fn a_fixture(tag: &str, enabled: bool, allow_the_image: bool) -> Fixture {
        let root = scratch(tag);
        let store = ImageStore::new(root.join("container-images"));
        let image = an_image(&store);
        let manager = Arc::new(ContainerManager::new(
            root.join("runtime/containers"),
            store.clone(),
            Arc::new(FakeRuntime::default()),
        ));
        let workspace_root = root.join("ws");
        std::fs::create_dir_all(&workspace_root).expect("the workspace");
        let mut allow = AllowList::new();
        if allow_the_image {
            allow.add(&store, &image.id.to_string()).expect("the rule");
        }
        let workspace = WorkspaceView {
            reference: WorkspaceRef { id: "ws-1".to_string(), root: workspace_root },
            enabled,
            image_admin: false,
            allow,
        };
        let resolve: ContainerWorkspaceResolver = {
            let workspace = workspace.clone();
            Arc::new(move |_session: &str| Some(workspace.clone()))
        };
        Fixture {
            tools: container_tools(Arc::clone(&manager), resolve),
            store,
            workspace,
            root,
            image,
            manager,
            allowed: RecordingWorkspaces::allowing(),
        }
    }

    async fn call(tools: &[Tool], name: &str, arguments: serde_json::Value) -> Result<String, ToolError> {
        let tool = tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("no tool named {name}"));
        tool.spawn("call".to_string(), arguments, CallerContext::human_session("session-1")).await
    }

    #[test]
    fn the_tool_set_is_the_one_the_spec_names_and_every_tool_says_what_it_is_for() {
        let fixture = a_fixture("names", true, true);
        let names: Vec<&str> = fixture.tools.iter().map(|tool| tool.name()).collect();
        assert_eq!(names, TOOL_NAMES.to_vec());
        for tool in &fixture.tools {
            assert!(tool.description().unwrap_or_default().len() > 20, "{} has a description", tool.name());
            // Every tool is offered a schema: a model that cannot see the arguments cannot call it.
            assert!(tool.parameters().is_object(), "{} has a schema", tool.name());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_workspace_that_has_not_opted_in_is_refused_by_every_tool() {
        let fixture = a_fixture("off", false, true);
        for (name, arguments) in [
            ("container_images", serde_json::json!({})),
            ("container_list", serde_json::json!({})),
            ("container_create", serde_json::json!({ "image": "alpine:3.20" })),
            ("container_start", serde_json::json!({ "container": "web" })),
            ("container_stop", serde_json::json!({ "container": "web" })),
            ("container_logs", serde_json::json!({ "container": "web" })),
            ("container_status", serde_json::json!({ "container": "web" })),
            ("container_remove", serde_json::json!({ "container": "web" })),
        ] {
            let refused = call(&fixture.tools, name, arguments).await.expect_err(name);
            assert!(
                refused.to_string().contains("not enabled for this workspace"),
                "{name} says why: {refused}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_allowed_image_can_be_run_watched_and_removed_through_the_tools() {
        let fixture = a_fixture("lifecycle", true, true);
        // The images the workspace may run: what the allow list names, and nothing else.
        let images: serde_json::Value =
            serde_json::from_str(&call(&fixture.tools, "container_images", serde_json::json!({})).await.expect("images"))
                .expect("json");
        assert_eq!(images["count"], 1);
        // The tag comes back **completed**, because that is the reference the store holds: `alpine:3.20`
        // and `docker.io/library/alpine:3.20` are the same image (`ImageRef` completes the name the way
        // Docker does), and a pull records the completed one.
        assert_eq!(images["images"][0]["tags"][0], "docker.io/library/alpine:3.20");

        // Create: stopped, with the id and the name a later call uses.
        let created: serde_json::Value = serde_json::from_str(
            &call(
                &fixture.tools,
                "container_create",
                serde_json::json!({ "image": "alpine:3.20", "name": "web", "command": ["sleep", "30"] }),
            )
            .await
            .expect("create"),
        )
        .expect("json");
        assert_eq!(created["created"]["name"], "web");
        assert_eq!(created["created"]["state"], "created");

        // Start, then list: it is running, and it is this workspace's.
        call(&fixture.tools, "container_start", serde_json::json!({ "container": "web" })).await.expect("start");
        let listed: serde_json::Value =
            serde_json::from_str(&call(&fixture.tools, "container_list", serde_json::json!({})).await.expect("list"))
                .expect("json");
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["containers"][0]["state"], "running");

        // Logs: a container that has written nothing says so rather than answering nothing at all.
        let logs = call(&fixture.tools, "container_logs", serde_json::json!({ "container": "web" })).await.expect("logs");
        assert!(logs.contains("written nothing"), "{logs}");

        // Status: the state and how it ended.
        let status: serde_json::Value =
            serde_json::from_str(&call(&fixture.tools, "container_status", serde_json::json!({ "container": "web" })).await.expect("status"))
                .expect("json");
        assert_eq!(status["container"]["state"], "running");

        // Stop and remove: the volume flag is honoured, and a removed container is gone.
        call(&fixture.tools, "container_stop", serde_json::json!({ "container": "web" })).await.expect("stop");
        call(&fixture.tools, "container_remove", serde_json::json!({ "container": "web", "volumes": false }))
            .await
            .expect("remove");
        let listed: serde_json::Value =
            serde_json::from_str(&call(&fixture.tools, "container_list", serde_json::json!({})).await.expect("list"))
                .expect("json");
        assert_eq!(listed["count"], 0);
        assert!(call(&fixture.tools, "container_status", serde_json::json!({ "container": "web" }))
            .await
            .expect_err("it is gone")
            .to_string()
            .contains("no container"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_image_the_workspace_is_not_allowed_is_refused_with_the_operators_sentence() {
        let fixture = a_fixture("not-allowed", true, false);
        // Nothing is allowed at all, so even a tag that resolves to a real image is refused — by the
        // **same policy function** the workspace's Docker socket calls, which is what keeps an agent's
        // tool call and a sandboxed `docker run` from disagreeing.
        let refused = call(&fixture.tools, "container_create", serde_json::json!({ "image": "alpine:3.20" }))
            .await
            .expect_err("not allowed");
        let sentence = refused.to_string();
        assert!(sentence.contains("not allowed in this workspace"), "{sentence}");
        // And the listing the agent sees is filtered the same way: it is not even told the image exists.
        let images: serde_json::Value =
            serde_json::from_str(&call(&fixture.tools, "container_images", serde_json::json!({})).await.expect("images"))
                .expect("json");
        assert_eq!(images["count"], 0);

        // An image that is not in the store at all is a different sentence: the operator has to pull it.
        let refused = call(&fixture.tools, "container_create", serde_json::json!({ "image": "ubuntu:24.04" }))
            .await
            .expect_err("not in the store");
        assert!(refused.to_string().contains("no image"), "{refused}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_an_image_administrator_gets_the_store_facing_tools() {
        // The operator's requirement 14: **one or more** workspaces may manage the harness's images, and
        // a per-workspace switch is what says which. The ordinary set has no store-facing tool at all,
        // and the second set refuses a workspace that is not an administrator even when it is registered
        // — a set registered wrongly is refused, not trusted.
        let ordinary = a_fixture("images-ordinary", true, true);
        let names: Vec<&str> = ordinary.tools.iter().map(|tool| tool.name()).collect();
        assert_eq!(names, TOOL_NAMES.to_vec(), "the ordinary set is the nine");
        for store_facing in IMAGE_TOOL_NAMES {
            assert!(!names.contains(&store_facing), "{store_facing} is not an ordinary workspace's tool");
        }

        // An administrator's set: the four, and the whole store rather than the filtered view.
        let administrator = an_image_admin_fixture("images-admin");
        let names: Vec<&str> = administrator.tools.iter().map(|tool| tool.name()).collect();
        assert_eq!(names, IMAGE_TOOL_NAMES.to_vec());
        let listed: serde_json::Value =
            serde_json::from_str(&call(&administrator.tools, "image_list", serde_json::json!({})).await.expect("list"))
                .expect("json");
        assert_eq!(listed["count"], 1, "the store, not the allow list: {listed}");

        // Removing it really removes it, and reclaims its layers.
        let removed: serde_json::Value = serde_json::from_str(
            &call(
                &administrator.tools,
                "image_remove",
                serde_json::json!({ "image": administrator.image.id.to_string() }),
            )
            .await
            .expect("remove"),
        )
        .expect("json");
        assert_eq!(removed["removed"], administrator.image.id.to_string());
        assert!(administrator.store.list_images().expect("the store").is_empty());

        // `image_build` now runs the **engine** (§6.6): the tool is no longer a stub, so what this
        // fixture can prove is that the engine ran and said what it needed — a word that is not an
        // instruction is refused by name and line (the sentence is the engine's, not a "not implemented"
        // one). This fixture has moved as §11.1 was served: remote `ADD` now *fetches* (which a unit test
        // must not do), `HEALTHCHECK` is a real runner, `MAINTAINER` is the image's author, and every
        // instruction of Docker's own set is served.
        let refused = call(
            &administrator.tools,
            "image_build",
            serde_json::json!({ "dockerfile": "FROM scratch\nFLY ME TO THE MOON" }),
        )
        .await
        .expect_err("an unknown instruction is refused by the engine");
        assert!(refused.to_string().contains("FLY"), "{refused}");
        assert!(refused.to_string().contains("line 2"), "the sentence names the line: {refused}");
        assert!(
            !refused.to_string().contains("run it and remove it"),
            "the engine ran rather than the old stub answering: {refused}"
        );
        let refused = call(&administrator.tools, "image_build", serde_json::json!({ "dockerfile": "FROM alpine:3.20" }))
            .await;
        // A metadata-only file over an image that is not in the store says so in the engine's own words
        // (the fixture's image was removed just above): the point is that the *engine* answered, not the
        // old stub.
        match refused {
            Ok(_) => {}
            Err(err) => {
                let sentence = err.to_string();
                assert!(
                    sentence.contains("no image") || sentence.contains("configuration"),
                    "the engine's own sentence: {sentence}"
                );
            }
        }

        // And the **same** set, registered for a workspace that is not an administrator, refuses all four
        // with the sentence about the switch.
        let misplaced = Fixture {
            tools: image_tools(
                ordinary_tools_manager(&ordinary),
                ordinary_resolver(&ordinary),
                RecordingWorkspaces::allowing(),
            ),
            store: ordinary.store.clone(),
            workspace: ordinary.workspace.clone(),
            root: ordinary.root.clone(),
            image: ordinary.image.clone(),
            manager: ordinary_tools_manager(&ordinary),
            allowed: RecordingWorkspaces::allowing(),
        };
        for (name, arguments) in [
            ("image_list", serde_json::json!({})),
            ("image_pull", serde_json::json!({ "image": "alpine:3.20" })),
            ("image_remove", serde_json::json!({ "image": "alpine:3.20" })),
            ("image_build", serde_json::json!({ "dockerfile": "FROM scratch" })),
        ] {
            let refused = call(&misplaced.tools, name, arguments).await.expect_err(name);
            let sentence = refused.to_string();
            assert!(
                sentence.contains("image administrator") || sentence.contains("cannot"),
                "{name} names the switch: {sentence}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exec_runs_a_command_inside_a_running_container_and_reports_its_exit() {
        let fixture = a_fixture("exec", true, true);
        // The tool is judged by the same policy as every other verb (§13.2), and then hands the command
        // to the manager — which joins the container's namespaces. The kernel half is the container
        // crate's live tests; here the answer an agent reads is what is pinned.
        let created: serde_json::Value = serde_json::from_str(
            &call(
                &fixture.tools,
                "container_create",
                serde_json::json!({ "image": "alpine:3.20", "name": "web", "command": ["sleep", "30"] }),
            )
            .await
            .expect("create"),
        )
        .expect("json");
        assert_eq!(created["created"]["state"], "created");
        call(&fixture.tools, "container_start", serde_json::json!({ "container": "web" }))
            .await
            .expect("start");

        let answer: serde_json::Value = serde_json::from_str(
            &call(
                &fixture.tools,
                "container_exec",
                serde_json::json!({ "container": "web", "command": ["echo", "hello!"] }),
            )
            .await
            .expect("exec"),
        )
        .expect("json");
        assert_eq!(answer["exit_code"], 0, "{answer}");
        assert_eq!(answer["stdout"], "ran: echo hello! with []\n", "the command's own output: {answer}");
        assert_eq!(answer["container"], "web");
        assert!(answer.get("note").is_none(), "a command that worked needs no note: {answer}");

        // `env` reaches the command: `NAME=value` pairs, the container's own environment underneath.
        let with_env: serde_json::Value = serde_json::from_str(
            &call(
                &fixture.tools,
                "container_exec",
                serde_json::json!({ "container": "web", "command": ["sh", "-c", "echo $GREETING"], "env": ["GREETING=hi"] }),
            )
            .await
            .expect("exec with an environment"),
        )
        .expect("json");
        assert_eq!(with_env["stdout"], "ran: sh -c echo $GREETING with [GREETING=hi]\n", "{with_env}");

        // A command and its words are required: an empty list is refused with a sentence that shows the
        // shape, not with an exec of nothing.
        let refused = call(&fixture.tools, "container_exec", serde_json::json!({ "container": "web" }))
            .await
            .expect_err("a command is required");
        assert!(refused.to_string().contains("as a list of words"), "{refused}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_takes_remove_for_a_one_shot_container() {
        // Docker's `--rm`, as the operator asked for it: `remove: true` means the container is deleted when
        // its command ends, so a one-shot run leaves nothing behind. It is recorded on the container (the
        // wait that removes it may be a different call), and the answer says so.
        let fixture = a_fixture("remove", true, true);
        let created: serde_json::Value = serde_json::from_str(
            &call(
                &fixture.tools,
                "container_create",
                serde_json::json!({ "image": "alpine:3.20", "name": "one-shot", "command": ["echo", "hi"], "remove": true }),
            )
            .await
            .expect("create"),
        )
        .expect("json");
        assert_eq!(created["created"]["name"], "one-shot");
        assert!(
            created["next"].as_str().unwrap_or_default().contains("removes itself"),
            "the answer says the container will not stay: {created}"
        );
        let record = fixture
            .manager
            .get(&fixture.workspace.reference, "one-shot")
            .expect("the container was created");
        assert!(record.auto_remove, "and the record carries the flag the wait reads");

        // Without it, the container stays — the default is what every existing caller had.
        let plain: serde_json::Value = serde_json::from_str(
            &call(
                &fixture.tools,
                "container_create",
                serde_json::json!({ "image": "alpine:3.20", "name": "keeper", "command": ["echo", "hi"] }),
            )
            .await
            .expect("create"),
        )
        .expect("json");
        assert!(!plain["next"].as_str().unwrap_or_default().contains("removes itself"), "{plain}");
        assert!(
            !fixture
                .manager
                .get(&fixture.workspace.reference, "keeper")
                .expect("the container")
                .auto_remove,
            "an ordinary container is not removed"
        );
    }

    /// A **relative** path inside the workspace is a bind the agent may ask for: it resolves against the
    /// workspace root, and the file it writes is the operator's own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_relative_path_inside_the_workspace_becomes_a_bind() {
        let fixture = a_fixture("relative-bind", true, true);
        std::fs::create_dir_all(fixture.workspace.reference.root.join("project")).expect("the project");

        let created = call(
            &fixture.tools,
            "container_create",
            serde_json::json!({
                "image": "alpine:3.20",
                "volumes": ["./project:/project"],
                "command": ["sh", "-c", "echo hi > /project/from-the-agent.txt"],
            }),
        )
        .await
        .expect("a relative path inside the workspace is mountable");
        assert!(created.contains("\"state\":\"created\""), "the container was created: {created}");

        // The bind is a real one in the container's own spec, pointing at the workspace's project.
        let bundle = std::fs::read_dir(fixture.root.join("runtime/containers"))
            .expect("the runtime directory")
            .filter_map(|entry| entry.ok())
            .flat_map(|entry| std::fs::read_dir(entry.path()).into_iter().flatten())
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path().join("config.json"))
            .find(|path| path.is_file())
            .expect("the container's spec");
        let spec: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&bundle).expect("the spec")).expect("JSON");
        let project = spec["mounts"]
            .as_array()
            .expect("mounts")
            .iter()
            .find(|mount| mount["destination"] == "/project")
            .expect("the bind is in the spec");
        assert_eq!(
            project["source"],
            fixture.workspace.reference.root.join("project").canonicalize().expect("canonical").to_string_lossy().as_ref()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_outside_the_workspace_is_refused_by_name() {
        let fixture = a_fixture("host-path", true, true);
        let refused = call(
            &fixture.tools,
            "container_create",
            serde_json::json!({ "image": "alpine:3.20", "volumes": ["/etc:/host-etc"] }),
        )
        .await
        .expect_err("a path outside the workspace is not mountable");
        assert!(refused.to_string().contains("is not inside this workspace"), "{refused}");
        let _ = &fixture.workspace;
        let _ = &fixture.store;
        let _ = &fixture.root;
    }


    #[tokio::test(flavor = "multi_thread")]
    async fn a_build_is_allowed_for_the_workspace_that_built_it() {
        let fixture = an_image_admin_fixture("autoallow-build");
        let answer = call(
            &fixture.tools,
            "image_build",
            serde_json::json!({ "dockerfile": "FROM scratch\nLABEL mine=1", "tag": "mine:1" }),
        )
        .await
        .expect("the build runs");
        let body: serde_json::Value = serde_json::from_str(&answer).expect("JSON");
        // The rule is the **normalized** reference the harness prints everywhere (`docker.io/library/…`),
        // so the allow list reads exactly like the image list the operator sees.
        assert_eq!(
            fixture.allowed.rules(),
            vec![("ws-1".to_string(), "docker.io/library/mine:1".to_string())],
            "the workspace that built it is allowed it, by the tag it named: {body}"
        );
        let note = body["note"].as_str().unwrap_or_default();
        assert!(note.contains("allowed for this workspace"), "{note}");
        assert!(!note.contains("only when it is on that workspace's allowed list"), "{note}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_build_that_fails_allows_nothing() {
        let fixture = an_image_admin_fixture("autoallow-build-failed");
        let refused = call(
            &fixture.tools,
            "image_build",
            serde_json::json!({ "dockerfile": "FROM scratch\nFLY ME TO THE MOON", "tag": "never:1" }),
        )
        .await
        .expect_err("the instruction is not one the engine knows");
        assert!(refused.to_string().contains("FLY"), "{refused}");
        assert!(
            fixture.allowed.rules().is_empty(),
            "an image that was never built is never allowed: {:?}",
            fixture.allowed.rules()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_untagged_build_is_allowed_by_its_digest() {
        let fixture = an_image_admin_fixture("autoallow-untagged");
        let answer = call(&fixture.tools, "image_build", serde_json::json!({ "dockerfile": "FROM scratch\nLABEL mine=1" }))
            .await
            .expect("the build runs");
        let body: serde_json::Value = serde_json::from_str(&answer).expect("JSON");
        let rules = fixture.allowed.rules();
        assert_eq!(rules.len(), 1, "{rules:?}");
        assert_eq!(rules[0].0, "ws-1");
        assert_eq!(rules[0].1, body["image"].as_str().unwrap_or_default(), "the digest is the only name it has");
        assert!(rules[0].1.starts_with("sha256:"), "{rules:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_workspace_that_cannot_be_changed_is_told_so_in_the_note() {
        // The deployment's own write is the part that can fail (a read-only mount, a workspace that is
        // gone). The image is in the store either way, so the answer says what happened and what to do.
        let fixture = an_image_admin_fixture("autoallow-refused");
        let tools = image_tools(
            Arc::clone(&fixture.manager),
            {
                let workspace = fixture.workspace.clone();
                Arc::new(move |_session: &str| Some(workspace.clone()))
            },
            RecordingWorkspaces::refusing(),
        );
        let answer = call(
            &tools,
            "image_build",
            serde_json::json!({ "dockerfile": "FROM scratch\nLABEL mine=1", "tag": "mine:2" }),
        )
        .await
        .expect("the build itself runs");
        let body: serde_json::Value = serde_json::from_str(&answer).expect("JSON");
        let note = body["note"].as_str().unwrap_or_default();
        assert!(note.contains("could not be added"), "{note}");
        assert!(note.contains("read-only"), "the reason is named: {note}");
        assert!(note.contains("settings"), "and what to do about it: {note}");
    }
}
