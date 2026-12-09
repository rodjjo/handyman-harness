//! The workspace's virtual machines: `specs/qemu-vms-specs.md`.
//!
//! A workspace can run QEMU machines when an operator switches `vm` on for it — off by default, like
//! `gpu`, because a machine is a process that outlives the request that started it. What this crate
//! owns:
//!
//! | module | what it is |
//! |---|---|
//! | [`images`] | the media library: base disks, installation images and firmware, stored read-only under the database |
//! | [`disk`] | the **target disk**: an overlay of a base image, or an empty disk an installer fills |
//! | [`definition`] | what a machine is (`vms.yml`), the install phase, and the status the API returns |
//! | [`argv`] | the QEMU command line, built from fields and never from user flags |
//! | [`console`] | the serial tty: a bounded scrollback, a rendered window, and a cursor per reader |
//! | [`recipes`] | the platform knowledge: how to stand a machine of a given architecture up |
//! | [`manager`] | discovery, creation, lifecycle and the console, over all of the above |
//! | [`platform`] | which `qemu-system-*` binary runs which architecture |
//!
//! The names are deliberately apart from `harness-images` (which is about **vision attachments**):
//! VM media live in `<db>/vm-images/` and this module is `harness_qemu::images`.

pub mod argv;
pub mod console;
pub mod definition;
pub mod disk;
pub mod images;
pub mod manager;
pub mod platform;
mod pifirmware;
pub mod recipes;
pub mod screen;

pub use console::{ConsoleAnswer, ConsoleHub, ConsoleRequest, ConsoleSlice, ConsoleView, Enter, ReadMode, DEFAULT_LINES};
pub use definition::{PortMapping, VmDefinition, VmStatus, VmStore};
pub use disk::DiskTool;
pub use pifirmware::{extract, PiFirmware};
pub use images::{MediaKind, MediaLibrary, MediaSpec};
pub use manager::{
    kvm_available, native_needs_kvm, nested_status, nested_status_from, parse_subnet, parse_subnet6, AccelChoice,
    Capabilities, CreateRequest, LaunchMode, QemuManager, QemuSettings, ShutdownChoice,
};
/// The network's own vocabulary, re-exported so an embedder configures the machines' network without
/// a second dependency (`specs/qemu-vms-specs.md` §4).
pub use harness_vm_network::conduit::Conduit;
pub use harness_vm_network::engine::{Isolation, LocalPeer, NetworkHub, NetworkSettings};
pub use recipes::{Recipe, RecipeStore, RecipeSummary};

/// The tools a session in a VM-enabled workspace is offered, beside `SCREEN_TOOL_NAMES`.
///
/// Both filtering points use this list (`harness-core`): the engine at construction, and every turn's
/// request — a tool that is filtered in only one place is still offered to the model.
///
/// **The agent creates and drives machines; the recipe book and the media library are the operator's.**
/// There is deliberately no `vm_recipe_*` or `vm_image_*` tool here: adding media to the library (an
/// arbitrary host path, copied and checksummed) and defining the recipes every later machine is built
/// from are operator authority, reachable through the API and the dialogs, not through a tool call.
pub const VM_TOOL_NAMES: &[&str] = &[
    "vm_list",
    // The **catalog is readable**: `vm_create` names a recipe and `vm_start` names library media, so
    // the agent has to be able to see what exists. Nothing writes either book — the media library and
    // the recipe book are the operator's (`§2.2`, `§2.4`), and `harness-qemu-tools` has no tool that
    // adds to them.
    "vm_image_list",
    "vm_recipe_list",
    "vm_recipe_show",
    "vm_status",
    "vm_start",
    "vm_stop",
    "vm_console_read",
    "vm_console_write",
    // The common interaction as one call: write a line, wait for the answer (`specs/vm-console-specs.md`
    // §6.2). Sixteen tools, deliberately: a separate `vm_console_screen` or `vm_console_wait` would be
    // a tool to learn for something an argument already says (`§6.4`), and the three catalog tools are
    // one read each of a book that already exists rather than three ways to build a machine.
    "vm_console_send",
    "vm_create",
    "vm_disk_create",
    // The display tools exist under the same switch as the rest: a workspace with the VMs switch off
    // never sees them (`§6.2`, `§7`).
    "vm_screenshot",
    "vm_pointer",
    "vm_mouse",
    "vm_keyboard",
];
