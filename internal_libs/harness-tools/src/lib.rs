//! # harness-tools
//!
//! The **abstract tool contract** the harness exposes to an OpenAI-compatible
//! agent. This crate defines *what a tool is* — a name, a description, a
//! JSON-schema of its arguments, a handler that runs the real work, and
//! [`ToolOptions`] describing how it may be run — without depending on any
//! transport, client, or wire protocol.
//!
//! Keeping the abstract tool here (and nowhere else) is what lets the same
//! tools flow through the whole stack:
//!
//! ```text
//!   harness-filesystem-tools ──► harness-core ──► harness-client ──► agent
//!   (the `read_file` tool)      (manages + runs)  (registers + dispatches)
//! ```
//!
//! Concrete tool builders (like `read_file`) depend on `harness-tools` to
//! produce a [`Tool`]; `harness-core` accepts [`Tool`]s and hands them to the
//! client; `harness-client` registers and dispatches them. None of the
//! transport layers need to know *what* a tool does — only `harness-tools`
//! knows the abstract shape, and the OpenAI wire conversion lives one layer up.
//!
//! ## Extensibility: parallel, cancellable, timed, background
//!
//! Each [`Tool`] carries [`ToolOptions`] so the dispatch engine can, per tool:
//!
//! - **time out** ([`ToolOptions::timeout`]) — wrap the call in a deadline;
//! - **cancel** ([`ToolOptions::cancellable`] + [`ManagedTool::abort`]) — abort
//!   the running task and/or flip a cooperative flag the handler can observe;
//! - **run in the background** ([`ToolOptions::run_in_background`]) — spawn and
//!   return a [`ManagedTool`] handle immediately, tracked but not awaited;
//! - **run in parallel** ([`ToolOptions::parallel`]) — drive several calls at
//!   once with [`ToolRegistry`] + a join.
//!
//! ```mermaid
//! flowchart LR
//!   HCT["harness-filesystem-tools"] -->|Tool| HC["harness-core"]
//!   HC -->|register| HTT["harness-tools (abstract Tool)"]
//!   HC -->|dispatch| HC2["harness-client"]
//!   HTT -.abstract contract.-> HC2
//! ```

pub mod tools;

pub use tools::{
    CallerContext, CallerSource, ManagedTool, Tool, ToolBuilder, ToolContext, ToolError, ToolHandler, ToolMetaStore,
    ToolOptions, ToolRegistry, ToolResult,
};
