//! # harness-sandbox
//!
//! Shared primitives for the sandbox a shell command runs in (spec Part III).
//!
//! The sandbox is the **path policy** ([`PathPolicy`]) plus the Landlock ruleset the
//! `harness-sandbox-exec` wrapper applies: a command reads and writes inside its session's
//! workspace, and outside it the policy decides — reads follow the allow list, writes are
//! refused. That is `workspace-write`, and it is the **only** mode: there is no wider one
//! to ask for and no narrower one to start in.
//!
//! This crate used to carry the three tiers (`read-only` → `workspace-write` →
//! `danger-full-access`), a per-session registry of the tier in force, and a same-turn
//! human-in-the-loop escalation that a `sandbox_permissions` argument on `bash` would
//! request. It was removed by the operator's decision, and the reason is worth keeping:
//! **there is no approver and no front end to grant a wider mode**, so the parameter
//! could only ever fail — an option an agent can ask for and nobody can grant is a trap,
//! not a feature. A command's access is what the policy grants it, and nothing else.
//!
//! What lives here:
//!
//! - [`PathPolicy`] — the operator's global allow/block policy and the decision it drives.
//! - [`exec`] — the Landlock ruleset builder (Linux; elsewhere enforcement is unavailable
//!   and a fail-closed caller refuses to run the command).
//! - [`gpu`] — which GPU devices a workspace may see, and the deployment's ceiling on that.
//! - [`home`] — what a command keeps from its home when the sandbox gives it an empty one.

/// The operator's global path allow/block policy and the decision it drives.
pub mod path_policy;
pub use path_policy::{
    normalize, policy_snapshot, resolve_existing_prefix, shared_policy, PathAccess, PathDenied, PathPolicy, PathPolicyError, RESOLVER_SOCKETS,
    SharedPathPolicy, SYSTEM_DEVICE_ROOTS, SYSTEM_READ_ROOTS,
};

/// The Linux Landlock ruleset builder (used by the `harness-sandbox-exec` wrapper).
#[cfg(target_os = "linux")]
pub mod exec;
/// Which GPU devices a workspace may see, and the deployment's ceiling on that (`--gpu-classes`).
pub mod gpu;
/// What a command keeps from its home when the sandbox gives it an empty one.
pub mod home;
pub mod landlock;

/// Landlock is Linux-only: elsewhere enforcement is always unavailable, and a
/// fail-closed caller refuses to run the command.
#[cfg(not(target_os = "linux"))]
pub mod landlock {
    use std::path::Path;

    use crate::path_policy::PathPolicy;

    /// Never supported off Linux.
    pub fn is_supported() -> bool {
        false
    }

    /// Always unavailable off Linux.
    pub fn restrict(_policy: &PathPolicy, _workspace: &Path) -> Result<(), String> {
        Err("Landlock enforcement is only available on Linux".to_string())
    }
}
