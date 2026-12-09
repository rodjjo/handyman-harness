//! **One policy, two surfaces** (`specs/feature-sandboxed-containers.md` §6.3).
//!
//! The admin surface is the operator's, reached on its own port with a client certificate: everything is
//! allowed. The workspace surface is a unix socket inside the sandbox, and a workspace may only **run and
//! manage its own containers of allowed images** — no pulling, no pushing, no building, no host paths, no
//! capabilities, no host namespaces. This module is that rule as code, so the two transports cannot
//! drift: the handlers call [`decide`] and turn a [`Decision::Refused`] into the sentence the Docker
//! client prints.
//!
//! Two things are deliberately *not* here. Which container an id names is the manager's business, and a
//! container of another workspace is **not found** there rather than refused here (requirement 10). And
//! the image list is *filtered* rather than refused (requirement 12), which the handler does with the
//! same [`Resolution`] this module is given.

use harness_docker_containers::WorkspaceRef;
use harness_docker_images::{AllowList, Digest, Resolution};

/// Which surface a request arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// The operator's: its own port, mutual TLS, full access.
    Admin,
    /// A workspace's: a unix socket inside the sandbox, run-only.
    Workspace,
}

/// What the server knows about a workspace: whether the feature is on for it, and which images it may
/// use. The deployment supplies this from the workspace document; the socket's own workspace is which
/// one it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceView {
    /// The workspace: its id (the scope) and its root (where volumes live).
    pub reference: WorkspaceRef,
    /// Whether the `containers` switch is on for it.
    pub enabled: bool,
    /// Whether this workspace may **manage the harness's images** (pull, push, build, remove) rather
    /// than only run the ones it is allowed. A second switch, because running an allowed image and
    /// changing what every workspace can run are different powers.
    pub image_admin: bool,
    /// The images it may use.
    pub allow: AllowList,
}

/// A request, after the transport has parsed it into the facts a policy needs.
///
/// The parsing lives in the handler, and the escaping fields are collected there as **sentences**: a
/// `HostConfig.Privileged` the handler recognised becomes the sentence the caller is refused with, so
/// this module never has to know the Docker API's shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `GET /_ping`.
    Ping,
    /// `GET /version`.
    Version,
    /// `GET /images/json`.
    ListImages,
    /// `GET /images/json` with the **whole store** visible: what an image administrator manages, rather
    /// than the filtered view a workspace chooses from.
    ListStore,
    /// `POST /images/create` — pulling.
    Pull { reference: String },
    /// `POST /images/{name}/push`.
    Push { reference: String },
    /// `DELETE /images/{name}`.
    RemoveImage { reference: String },
    /// `POST /build`.
    Build,
    /// `POST /images/load` — `docker load`'s door, importing a `docker save` archive. A **store** act, so
    /// the second switch decides it; the endpoint itself is not implemented yet.
    LoadImage,
    /// `GET /images/search` — a registry catalogue search, which is a pull's network act with a question
    /// instead of a download.
    SearchImages,
    /// `POST /images/prune` — removal in bulk, so the removal rule and its sentence apply.
    PruneImages,
    /// `POST /images/{name}/tag` — a second name for an image (`docker tag`).
    TagImage {
        /// The image the client named.
        reference: String,
        /// The name it asked for.
        target: String,
    },
    /// `POST /commit` — a new image from a container's filesystem (`docker commit`).
    Commit {
        /// The container, as the client named it.
        id: String,
    },
    /// `/volumes/*` — a **named volume** of the workspace: its own data, confined to it by construction
    /// (`<ws>/.harness/containers/volumes/<name>`, §7.5), so every verb is a workspace verb.
    Volume,
    /// `GET /images/{name}/history` — `docker history`: the image's own record of how it was made.
    ///
    /// A read of an image's metadata, gated exactly like the export: an image a workspace may **run** it
    /// may also read (the same bytes are inside a container of it), and an image administrator may read
    /// any.
    InspectImage {
        /// The reference the client wrote.
        reference: String,
        /// The digest it resolved to, when it resolved at all.
        digest: Option<Digest>,
    },
    /// `GET /images/{name}/get` — `docker save`: the image's bytes, as an archive.
    ///
    /// Exporting is what a workspace may already do by **running** an image it is allowed (the same
    /// rootfs, read from inside its own container), so the allow list decides it rather than the store's
    /// switch — and an image administrator, which manages the store, may export anything.
    SaveImage {
        /// The reference the client wrote.
        reference: String,
        /// The digest it resolved to in the store, when it resolved at all.
        digest: Option<Digest>,
    },
    /// `POST /containers/create`, with the image it named and every field the parser refused.
    Create {
        /// The image reference the client wrote.
        image: Option<String>,
        /// The digest that reference resolves to in the store, when it resolves at all.
        digest: Option<Digest>,
        /// Sentences for the fields that would escape the workspace (`HostConfig.Privileged`, a host
        /// bind, `NetworkMode: host`, …). Empty means the caller asked for nothing that escapes.
        refused: Vec<String>,
    },
    /// `GET /containers/json`.
    ListContainers,
    /// `GET /containers/{id}/json`.
    Inspect { id: String },
    /// `GET /containers/{id}/logs`.
    Logs { id: String },
    /// `POST /containers/{id}/attach` — the client's side of a container's stdio, which is what a plain
    /// `docker run` (without `-d`) does between the create and the start.
    ///
    /// Allowed for a workspace for the same reason `logs` is: it shows the workspace the output of a
    /// container it started itself, and grants no authority the create did not already give it.
    Attach { id: String },
    /// `POST /containers/{id}/start`.
    Start { id: String },
    /// `POST /containers/{id}/stop`, `/kill`, `/restart`.
    Stop { id: String },
    /// `DELETE /containers/{id}`.
    Remove { id: String },
    /// `POST /containers/{id}/exec`.
    Exec { id: String },
    /// `POST /containers/prune` — remove the workspace's own containers that have stopped.
    PruneContainers,
    /// `POST /build/prune` — the build cache, of which this deployment has none. Judged so that the
    /// *route* is behind the same one place as every other, even though nothing can be deleted.
    PruneBuilds,
    /// `POST /networks/prune` — the networks are the harness's own; nothing of a caller's exists to prune.
    PruneNetworks,
    /// Anything else, with the endpoint named so the refusal can say which.
    Unknown { method: String, path: String },
}

/// What the policy decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Do it.
    Allowed,
    /// Refuse it, with the sentence the caller is shown.
    Refused(String),
}

impl Decision {
    /// Whether the request may proceed.
    pub fn is_allowed(&self) -> bool {
        matches!(self, Decision::Allowed)
    }

    /// The refusal sentence, when it was refused.
    pub fn refusal(&self) -> Option<&str> {
        match self {
            Decision::Allowed => None,
            Decision::Refused(sentence) => Some(sentence),
        }
    }
}

/// The sentence an unimplemented endpoint gets. Never a silent success: a client that asked for
/// something we do not do must be told which endpoint and that it is not us.
pub fn unimplemented(method: &str, path: &str) -> Decision {
    Decision::Refused(format!(
        "the harness does not implement {method} {path}; the Docker API subset it serves is version, _ping, images/json, \
         containers (create, attach, start, stop, kill, wait, logs, inspect, exec, rm, prune) and volumes clamped to \
         the workspace"
    ))
}

/// Decide one request.
///
/// `allowed` is the workspace's allow list **already resolved** against the store (the handler resolves
/// it once per request, which is a directory scan of a small catalogue), and `workspace` is the workspace
/// the surface belongs to — `None` only when a workspace surface has no workspace at all, which is a
/// server wiring mistake rather than something a client caused.
pub fn decide(surface: Surface, workspace: Option<&WorkspaceView>, allowed: &Resolution, action: &Action) -> Decision {
    // **A request the harness cannot honour is refused on every surface**, the operator's included. The
    // admin surface may do everything the API *implements*, but a field with no counterpart in the
    // container's request type — `--privileged`, a host bind, a device, host networking — is not a policy
    // question at all: "allowed" would silently **drop** it. Measured on the admin port before this:
    // `docker run --privileged` ran with `CapEff: 0`, and `-v /host/dir:/mnt` left `/mnt` missing. Both
    // are the silent success the API's contract rules out, and it is the same reason an unknown endpoint
    // is refused here rather than answered.
    if let Action::Create { refused, .. } = action {
        if let Some(sentence) = refused.first() {
            return Decision::Refused(sentence.clone());
        }
    }
    // The admin surface is the operator: full access, including the verbs a workspace may never use.
    if surface == Surface::Admin {
        return match action {
            Action::Unknown { method, path } => unimplemented(method, path),
            _ => Decision::Allowed,
        };
    }

    let Some(workspace) = workspace else {
        return Decision::Refused(
            "this socket does not belong to a workspace; a container socket is bound per workspace".to_string(),
        );
    };
    if !workspace.enabled {
        return Decision::Refused(format!(
            "containers are not enabled for this workspace; turn the feature on in its settings to use them"
        ));
    }

    match action {
        // Reading and running what the workspace already has.
        Action::Ping | Action::Version | Action::ListContainers | Action::Inspect { .. } | Action::Logs { .. }
        | Action::Attach { .. } | Action::Start { .. } | Action::Stop { .. } | Action::Remove { .. } | Action::Exec { .. }
        // Pruning its own stopped containers is the same act as removing them one by one, and the build
        // and network prunes delete **nothing** (there is no build cache; the networks are ours) — what
        // they delete of its own is the workspace's business, so all three are allowed.
        | Action::PruneContainers
        | Action::PruneBuilds
        | Action::PruneNetworks => Decision::Allowed,
        // The image list is allowed and **filtered**: the handler answers only the allowed images, so a
        // workspace never learns that another image exists (requirement 12).
        Action::ListImages => Decision::Allowed,
        // A volume is the workspace's own storage, so listing, creating, inspecting and removing one are
        // its own business (the manager refuses a removal while a container still mounts it).
        Action::Volume => Decision::Allowed,
        // The unfiltered list is the store manager's view, so it needs the second switch.
        Action::ListStore if !workspace.image_admin => Decision::Refused(
            "the whole image store is visible to an image administrator; this workspace sees the images it is allowed to run"
                .to_string(),
        ),
        Action::ListStore => Decision::Allowed,
        // The image verbs are the **second** switch: a workspace manages images only when the operator
        // made it an image administrator. Otherwise it runs what it is allowed and asks for the rest.
        Action::Pull { reference } if !workspace.image_admin => Decision::Refused(format!(
            "a workspace cannot pull images, so '{reference}' cannot be fetched from here; ask the operator to pull it and \
             allow it for this workspace"
        )),
        Action::Push { reference } if !workspace.image_admin => Decision::Refused(format!(
            "a workspace cannot push images, so '{reference}' cannot be published from here"
        )),
        Action::RemoveImage { reference } if !workspace.image_admin => Decision::Refused(format!(
            "a workspace cannot remove images, so '{reference}' cannot be taken out of the store; the images are shared by \
             every workspace, and only an image administrator changes them"
        )),
        Action::Build if !workspace.image_admin => Decision::Refused(
            "a workspace cannot build images; an image is built on the admin surface and then allowed for the workspace"
                .to_string(),
        ),
        Action::LoadImage if !workspace.image_admin => Decision::Refused(
            "a workspace cannot import an image archive; the images are shared by every workspace, and only an image \
             administrator changes them"
                .to_string(),
        ),
        Action::SearchImages if !workspace.image_admin => Decision::Refused(
            "a workspace cannot search a registry; the images a workspace runs are the ones its allow list names, and \
             only an image administrator changes the store"
                .to_string(),
        ),
        Action::PruneImages if !workspace.image_admin => Decision::Refused(
            "a workspace cannot prune the image store; the images are shared by every workspace, and only an image \
             administrator changes them"
                .to_string(),
        ),
        Action::TagImage { reference, target } if !workspace.image_admin => Decision::Refused(format!(
            "a workspace cannot tag images, so '{reference}' cannot also be named '{target}'; the images are shared by \
             every workspace, and only an image administrator changes them"
        )),
        Action::Commit { id } if !workspace.image_admin => Decision::Refused(format!(
            "a workspace cannot commit '{id}' into an image; an image is built or committed on the admin surface and \
             then allowed for the workspace"
        )),
        Action::InspectImage { reference, digest }
            if !workspace.image_admin && !digest.as_ref().map(|digest| allowed.allows(digest)).unwrap_or(false) =>
        {
            Decision::Refused(format!(
                "the image '{reference}' is not allowed in this workspace, so its history cannot be read; the operator \
                 decides which images a workspace may run"
            ))
        }
        Action::TagImage { .. } | Action::Commit { .. } | Action::InspectImage { .. } => Decision::Allowed,
        // Exporting an image's bytes is not a store change but a **read of an image the workspace may
        // run**: the same rootfs, which it can read from inside a container of that image. So the allow
        // list decides it — and an image administrator may export anything, because it manages the store.
        Action::SaveImage { reference, digest }
            if !workspace.image_admin && !digest.as_ref().map(|digest| allowed.allows(digest)).unwrap_or(false) =>
        {
            Decision::Refused(format!(
                "the image '{reference}' is not allowed in this workspace, so it cannot be exported from here; the \
                 operator decides which images a workspace may run"
            ))
        }
        Action::Pull { .. } | Action::Push { .. } | Action::RemoveImage { .. } | Action::Build | Action::LoadImage
        | Action::SearchImages | Action::PruneImages | Action::SaveImage { .. } => Decision::Allowed,
        Action::Create { image, digest, refused } => {
            // A field that escapes is refused **first**, because it is the more serious answer: the
            // image may well be allowed and the request still not.
            if let Some(sentence) = refused.first() {
                return Decision::Refused(sentence.clone());
            }
            match (image, digest) {
                (Some(image), Some(digest)) => {
                    if allowed.allows(digest) {
                        Decision::Allowed
                    } else {
                        Decision::Refused(format!(
                            "the image '{image}' ({digest}) is not allowed in this workspace; the operator decides which images \
                             a workspace may run"
                        ))
                    }
                }
                (Some(image), None) => Decision::Refused(format!(
                    "no image '{image}' is in the store, so it cannot be run; the operator pulls it, then allows it here"
                )),
                (None, _) => Decision::Refused("a container needs an image, and this request named none".to_string()),
            }
        }
        Action::Unknown { method, path } => unimplemented(method, path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_docker_images::ImageRef;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn a_workspace(enabled: bool) -> WorkspaceView {
        WorkspaceView {
            reference: WorkspaceRef { id: "ws-1".to_string(), root: PathBuf::from("/ws") },
            enabled,
            image_admin: false,
            allow: AllowList::new(),
        }
    }

    /// The same workspace, made an image administrator.
    fn an_image_admin() -> WorkspaceView {
        WorkspaceView { image_admin: true, ..a_workspace(true) }
    }

    fn allowed_digest() -> Digest {
        Digest::of_bytes(b"an allowed image")
    }

    fn a_resolution() -> Resolution {
        Resolution { allowed: BTreeSet::from([allowed_digest()]), issues: Vec::new() }
    }

    fn a_create(image: &str, digest: Option<Digest>, refused: &[&str]) -> Action {
        Action::Create {
            image: Some(image.to_string()),
            digest,
            refused: refused.iter().map(|sentence| sentence.to_string()).collect(),
        }
    }

    #[test]
    fn the_admin_surface_may_do_everything_the_api_implements() {
        // Requirements 7: the operator's surface is not filtered. Every verb a workspace is refused is
        // allowed here, which is what makes "pull it on the admin surface, then allow it" true.
        let resolution = a_resolution();
        for action in [
            Action::Ping,
            Action::Version,
            Action::ListImages,
            Action::ListContainers,
            Action::Pull { reference: "alpine:3.20".to_string() },
            Action::Push { reference: "ghcr.io/owner/app:v1".to_string() },
            Action::Build,
            Action::LoadImage,
            Action::SearchImages,
            Action::PruneImages,
            Action::Start { id: "abc".to_string() },
            Action::Attach { id: "abc".to_string() },
            Action::Exec { id: "abc".to_string() },
            Action::Remove { id: "abc".to_string() },
            a_create("anything:latest", None, &[]),
        ] {
            assert!(
                decide(Surface::Admin, None, &resolution, &action).is_allowed(),
                "{action:?} is the operator's"
            );
        }
        // …but a request the **API cannot honour** is refused here too, with the handler's own sentence:
        // `--privileged`, a host bind, a device or host networking has no counterpart in the request type,
        // so allowing it would answer "created" to a container that silently lacks what was asked for.
        let unhonourable = a_create("anything:latest", None, &["HostConfig.Privileged is not available"]);
        let refusal = decide(Surface::Admin, None, &resolution, &unhonourable)
            .refusal()
            .expect("a refusal")
            .to_string();
        assert!(refusal.contains("HostConfig.Privileged"), "{refusal}");

        // An endpoint we do not implement is refused by name on either surface — never a silent success.
        let unknown = Action::Unknown { method: "POST".to_string(), path: "/swarm/init".to_string() };
        let refusal = decide(Surface::Admin, None, &resolution, &unknown).refusal().expect("a refusal").to_string();
        assert!(refusal.contains("POST /swarm/init"), "{refusal}");
    }

    #[test]
    fn a_workspace_may_run_and_manage_its_own_containers() {
        let workspace = a_workspace(true);
        let resolution = a_resolution();
        for action in [
            Action::Ping,
            Action::Version,
            Action::ListImages,
            Action::ListContainers,
            Action::Inspect { id: "abc".to_string() },
            Action::Logs { id: "abc".to_string() },
            // `attach` is the same read as `logs`, over a live connection: it shows the workspace the
            // output of a container it started itself (what a plain `docker run` needs).
            Action::Attach { id: "abc".to_string() },
            Action::Start { id: "abc".to_string() },
            Action::Stop { id: "abc".to_string() },
            Action::Remove { id: "abc".to_string() },
            // `exec` is allowed (§13.2, answered): it runs a process inside a container the workspace
            // already owns, which is no more than it can do by starting its own.
            Action::Exec { id: "abc".to_string() },
            a_create("alpine:3.20", Some(allowed_digest()), &[]),
        ] {
            assert!(
                decide(Surface::Workspace, Some(&workspace), &resolution, &action).is_allowed(),
                "{action:?} is what a workspace is for"
            );
        }
    }

    #[test]
    fn a_workspace_cannot_pull_push_or_build_and_the_sentence_says_what_to_do_instead() {
        let workspace = a_workspace(true);
        let resolution = a_resolution();
        let pull = decide(
            Surface::Workspace,
            Some(&workspace),
            &resolution,
            &Action::Pull { reference: "alpine:3.20".to_string() },
        );
        let refusal = pull.refusal().expect("a refusal");
        assert!(refusal.contains("cannot pull"), "{refusal}");
        assert!(refusal.contains("ask the operator"), "and it says what to do: {refusal}");
        assert!(decide(Surface::Workspace, Some(&workspace), &resolution, &Action::Build)
            .refusal()
            .expect("a refusal")
            .contains("cannot build"));
        assert!(decide(
            Surface::Workspace,
            Some(&workspace),
            &resolution,
            &Action::Push { reference: "app:v1".to_string() }
        )
        .refusal()
        .expect("a refusal")
        .contains("cannot push"));
    }

    #[test]
    fn a_workspace_may_export_the_images_it_may_run() {
        // `docker save` on a workspace's socket is a **read of an image it may run** — the same rootfs,
        // which it can read from inside a container of that image — rather than a change to the shared
        // store. So the allow list decides it, and an image administrator (which manages the store) may
        // export anything.
        let resolution = a_resolution();
        let ordinary = a_workspace(true);
        let allowed = Action::SaveImage {
            reference: "alpine:3.20".to_string(),
            digest: Some(allowed_digest()),
        };
        assert!(decide(Surface::Workspace, Some(&ordinary), &resolution, &allowed).is_allowed());
        let refused = Action::SaveImage {
            reference: "ubuntu:24.04".to_string(),
            digest: Some(Digest::of_bytes(b"another image")),
        };
        let sentence = decide(Surface::Workspace, Some(&ordinary), &resolution, &refused)
            .refusal()
            .expect("an image it may not run may not be exported")
            .to_string();
        assert!(sentence.contains("not allowed in this workspace"), "{sentence}");
        // A reference that is not in the store at all grants nothing either.
        let missing = Action::SaveImage { reference: "nowhere:1".to_string(), digest: None };
        assert!(decide(Surface::Workspace, Some(&ordinary), &resolution, &missing).refusal().is_some());
        assert!(decide(Surface::Workspace, Some(&an_image_admin()), &resolution, &refused).is_allowed());
        assert!(decide(Surface::Admin, None, &resolution, &refused).is_allowed());
        // `docker history` reads an image's metadata, so it is gated exactly like the export: an image a
        // workspace may run, or an administrator.
        let allowed = Action::InspectImage { reference: "alpine:3.20".to_string(), digest: Some(allowed_digest()) };
        assert!(decide(Surface::Workspace, Some(&ordinary), &resolution, &allowed).is_allowed());
        let refused = Action::InspectImage {
            reference: "ubuntu:24.04".to_string(),
            digest: Some(Digest::of_bytes(b"another image")),
        };
        assert!(decide(Surface::Workspace, Some(&ordinary), &resolution, &refused).refusal().is_some());
        assert!(decide(Surface::Workspace, Some(&an_image_admin()), &resolution, &refused).is_allowed());
    }

    #[test]
    fn only_an_image_administrator_may_pull_push_build_or_remove_images() {
        // The operator's second switch (`specs/feature-sandboxed-containers.md` §7.4): running an
        // allowed image and changing what **every** workspace can run are different powers, so the
        // store-facing verbs need their own opt-in.
        let resolution = a_resolution();
        let ordinary = a_workspace(true);
        let administrator = an_image_admin();
        for action in [
            Action::Pull { reference: "alpine:3.20".to_string() },
            Action::Push { reference: "app:v1".to_string() },
            Action::RemoveImage { reference: "alpine:3.20".to_string() },
            Action::Build,
        ] {
            let refused = decide(Surface::Workspace, Some(&ordinary), &resolution, &action)
                .refusal()
                .expect("an ordinary workspace may not")
                .to_string();
            assert!(refused.contains("cannot"), "{action:?}: {refused}");
            assert!(
                decide(Surface::Workspace, Some(&administrator), &resolution, &action).is_allowed(),
                "an image administrator may: {action:?}"
            );
        }
        // The switch is about the **store**, not about the workspace's own containers: an administrator
        // still needs an allowed image to run one.
        let not_allowed = a_create("ubuntu:24.04", Some(Digest::of_bytes(b"another image")), &[]);
        assert!(decide(Surface::Workspace, Some(&administrator), &resolution, &not_allowed).refusal().is_some());
        // And the admin surface needs neither switch: it is the operator.
        assert!(decide(Surface::Admin, None, &resolution, &Action::Build).is_allowed());
    }

    #[test]
    fn the_image_doors_this_build_does_not_serve_are_the_stores_switch_too() {
        // `POST /images/load`, `GET /images/search` and `POST /images/prune` are **named routes** rather
        // than left to the API's fallback: `/images/{name}` is the removal route, so a fallback answer
        // would have been a bare `405` with no body (measured — the docker CLI prints its own "check if
        // the server supports the requested API version" instead of a sentence). The **policy** they
        // carry is the store's, exactly like pull/push/remove/build, so an ordinary workspace is refused
        // with the switch's sentence while an image administrator and the operator pass through to the
        // endpoint's own "not implemented yet".
        let resolution = a_resolution();
        let ordinary = a_workspace(true);
        let administrator = an_image_admin();
        for action in [
            Action::LoadImage,
            Action::SearchImages,
            Action::PruneImages,
            // Tagging and committing are the store's too: they change what every workspace sees.
            Action::TagImage { reference: "alpine:3.20".to_string(), target: "mine:1".to_string() },
            Action::Commit { id: "abc".to_string() },
            // `InspectImage` (`docker history`) is **not** the switch's: it is gated by the allow list,
            // like the export, and `a_workspace_may_export_the_images_it_may_run` covers it.
        ] {
            let refused = decide(Surface::Workspace, Some(&ordinary), &resolution, &action)
                .refusal()
                .expect("an ordinary workspace may not change the store")
                .to_string();
            assert!(refused.contains("cannot"), "{action:?}: {refused}");
            assert!(
                refused.contains("image administrator") || refused.contains("admin surface"),
                "the sentence says who may: {action:?}: {refused}"
            );
            assert!(
                decide(Surface::Workspace, Some(&administrator), &resolution, &action).is_allowed(),
                "an image administrator may: {action:?}"
            );
            assert!(
                decide(Surface::Admin, None, &resolution, &action).is_allowed(),
                "the operator's surface needs no switch: {action:?}"
            );
        }
    }

    #[test]
    fn one_or_more_workspaces_may_be_image_administrators() {
        // The designation is per workspace and nothing else (the operator: "can be one or more
        // workspace"). Two administrators may both manage the same store, and a third workspace that is
        // not one is unaffected by either — the switch grants *store* authority, not a rank.
        let resolution = a_resolution();
        let first = an_image_admin();
        let second = WorkspaceView { reference: WorkspaceRef { id: "ws-2".to_string(), root: PathBuf::from("/ws2") }, ..an_image_admin() };
        let ordinary = a_workspace(true);
        for action in [
            Action::Build,
            Action::ListStore,
            Action::RemoveImage { reference: "alpine:3.20".to_string() },
        ] {
            assert!(decide(Surface::Workspace, Some(&first), &resolution, &action).is_allowed());
            assert!(decide(Surface::Workspace, Some(&second), &resolution, &action).is_allowed());
            assert!(decide(Surface::Workspace, Some(&ordinary), &resolution, &action).refusal().is_some());
        }
        // And the ordinary workspace is the one whose *running* is scoped: the administrators' switch
        // does not make an image allowed for anybody (the allow list is its own decision).
        let not_allowed = a_create("ubuntu:24.04", Some(Digest::of_bytes(b"another image")), &[]);
        for workspace in [&first, &second, &ordinary] {
            assert!(decide(Surface::Workspace, Some(workspace), &resolution, &not_allowed).refusal().is_some());
        }
    }

    #[test]
    fn a_workspace_may_only_run_an_image_its_allow_list_names() {
        let workspace = a_workspace(true);
        let resolution = a_resolution();
        let allowed = a_create("alpine:3.20", Some(allowed_digest()), &[]);
        assert!(decide(Surface::Workspace, Some(&workspace), &resolution, &allowed).is_allowed());

        let other = a_create("ubuntu:24.04", Some(Digest::of_bytes(b"another image")), &[]);
        let refusal = decide(Surface::Workspace, Some(&workspace), &resolution, &other)
            .refusal()
            .expect("a refusal")
            .to_string();
        assert!(refusal.contains("ubuntu:24.04"), "the refusal names the image: {refusal}");
        assert!(refusal.contains("not allowed in this workspace"), "{refusal}");

        // A reference that resolves to nothing is a different sentence: the operator has to pull it.
        let unknown = a_create("nobody/nothing:latest", None, &[]);
        let refusal = decide(Surface::Workspace, Some(&workspace), &resolution, &unknown)
            .refusal()
            .expect("a refusal")
            .to_string();
        assert!(refusal.contains("no image"), "{refusal}");

        // And a create that names no image at all is refused for that.
        let imageless = Action::Create { image: None, digest: None, refused: Vec::new() };
        assert!(decide(Surface::Workspace, Some(&workspace), &resolution, &imageless)
            .refusal()
            .expect("a refusal")
            .contains("needs an image"));
    }

    #[test]
    fn a_field_that_escapes_the_workspace_is_refused_before_the_image_is_even_looked_at() {
        // The order matters: a privileged request for an *allowed* image is still refused, and the
        // sentence is the one the parser wrote for the field rather than a sentence about the image.
        let workspace = a_workspace(true);
        let resolution = a_resolution();
        let escaping = a_create("alpine:3.20", Some(allowed_digest()), &["HostConfig.Privileged is not available in a workspace sandbox"]);
        let refusal = decide(Surface::Workspace, Some(&workspace), &resolution, &escaping)
            .refusal()
            .expect("a refusal")
            .to_string();
        assert!(refusal.contains("HostConfig.Privileged"), "{refusal}");
        assert!(!refusal.contains("allow list"), "the image was never the problem: {refusal}");
    }

    #[test]
    fn a_workspace_with_the_switch_off_is_refused_everything_with_one_sentence() {
        let off = a_workspace(false);
        let resolution = a_resolution();
        for action in [Action::Ping, Action::ListContainers, a_create("alpine:3.20", Some(allowed_digest()), &[])] {
            let refusal = decide(Surface::Workspace, Some(&off), &resolution, &action)
                .refusal()
                .expect("a refusal")
                .to_string();
            assert!(refusal.contains("not enabled for this workspace"), "{refusal}");
        }
        // The admin surface is unaffected by a workspace's switch: it is how the feature is set up.
        assert!(decide(Surface::Admin, None, &resolution, &Action::ListContainers).is_allowed());
    }

    #[test]
    fn a_workspace_socket_with_no_workspace_behind_it_is_a_wiring_mistake_and_says_so() {
        let refusal = decide(Surface::Workspace, None, &a_resolution(), &Action::Ping)
            .refusal()
            .expect("a refusal")
            .to_string();
        assert!(refusal.contains("does not belong to a workspace"), "{refusal}");
    }

    #[test]
    fn an_endpoint_we_do_not_implement_is_refused_by_name_on_the_workspace_surface_too() {
        let workspace = a_workspace(true);
        let unknown = Action::Unknown { method: "POST".to_string(), path: "/networks/create".to_string() };
        let refusal = decide(Surface::Workspace, Some(&workspace), &a_resolution(), &unknown)
            .refusal()
            .expect("a refusal")
            .to_string();
        assert!(refusal.contains("POST /networks/create"), "{refusal}");
        assert!(refusal.contains("does not implement"), "{refusal}");
    }

    #[test]
    fn a_reference_rule_that_was_never_resolved_still_grants_nothing_by_itself() {
        // The policy works on the **resolved** set, which is what makes a moved tag harmless: the
        // resolution is the caller's, and a reference that resolves elsewhere simply is not in the set.
        let workspace = a_workspace(true);
        let mut resolution = a_resolution();
        let image = ImageRef::parse("alpine:3.20").expect("a reference");
        let _ = image;
        resolution.allowed.clear();
        let refusal = decide(
            Surface::Workspace,
            Some(&workspace),
            &resolution,
            &a_create("alpine:3.20", Some(allowed_digest()), &[]),
        )
        .refusal()
        .expect("a refusal")
        .to_string();
        assert!(refusal.contains("not allowed"), "{refusal}");
    }
}
