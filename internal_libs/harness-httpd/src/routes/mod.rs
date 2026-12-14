//! The HTTP surface, split by the resource it serves.
//!
//! `router` in the crate root stays the single composition point, so this module
//! is a directory of handlers and nothing else: one child per resource, each
//! holding its request bodies and the endpoints that read them.

use super::*;

pub(super) mod chat;
pub(super) mod collaboration;
pub(super) mod desktop;
pub(super) mod containers;
pub(super) mod files;
pub(super) mod providers;
pub(super) mod sessions;
pub(super) mod transcriber;
pub(super) mod websocket;
pub(super) mod workspaces;
