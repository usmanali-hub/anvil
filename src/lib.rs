//! Anvil: a fast, safe agent runtime in Rust.
//!
//! The runtime executes a plan (a list of tool calls) against a registry of
//! tools. Every tool carries a permission level. Write and Exec calls pass a
//! policy gate before they run. File tools are confined to a workspace
//! directory. Every step is traced to JSONL.

pub mod plan;
pub mod policy;
pub mod report;
pub mod runtime;
pub mod sandbox;
pub mod tools;
pub mod trace;

pub use plan::{Plan, PlanError, ToolCall};
pub use policy::{Permission, Policy};
pub use runtime::{RunSummary, Runtime, StepOutcome, StepStatus};
pub use tools::{builtin_tools, Tool, ToolError, ToolRegistry, ToolSpec};
