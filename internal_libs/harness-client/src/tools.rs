//! Tools the harness exposes to the agent.
//!
//! The **abstract** shape of a tool — a name, description, JSON-schema of its
//! arguments, a handler, and how it may be run — lives in `harness-tools`; this
//! crate is the single, transport-agnostic definition of what a tool *is*, and
//! the concrete tool builders (e.g. `read_file`) live there too. `harness-client`
//! re-exports that contract and adds only the OpenAI **wire** conversion:
//! turning an abstract [`Tool`] into the [`ToolDefinition`] the model discovers.
//!
//! The registry still owns the execution engine the client dispatches through:
//! timeouts, cancellation, background, and parallel dispatch are all behaviour
//! declared on the shared [`ToolOptions`].

pub use harness_tools::{
    CallerContext, CallerSource, ManagedTool, Tool, ToolBuilder, ToolContext, ToolError, ToolHandler, ToolMetaStore,
    ToolOptions, ToolRegistry, ToolResult,
};

use crate::api::{FunctionDefinition, ToolDefinition};

/// Convert the abstract [`Tool`] into the OpenAI tool definition sent to the
/// model so it knows a tool is available.
pub trait ToolWire {
    /// The OpenAI tool definition for this abstract tool.
    fn to_tool_definition(&self) -> ToolDefinition;
}

impl ToolWire for Tool {
    fn to_tool_definition(&self) -> ToolDefinition {
        ToolDefinition {
            kind: "function".into(),
            function: FunctionDefinition {
                name: self.name().to_string(),
                description: self.description().map(str::to_string),
                parameters: self.parameters().clone(),
            },
        }
    }
}
