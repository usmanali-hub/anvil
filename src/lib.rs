//! Anvil: a fast, safe agent runtime in Rust.
//!
//! The runtime executes a plan (a list of tool calls) against a registry of
//! tools. Every tool carries a permission level. Write and Exec calls pass a
//! policy gate before they run. File tools are confined to a workspace
//! directory. Two scheduling modes: consecutive steps sharing a `group`
//! name run in parallel on a bounded worker pool (policy `max_workers`,
//! default 4) with every other step a sequential barrier; or, when steps
//! declare `depends_on` ids, a dependency scheduler runs each step once
//! its dependencies complete ok, independent ready steps in parallel on
//! the same pool, and dependents of a step that did not complete ok are
//! skipped with the reason traced. Every step is traced to JSONL, in step
//! order, with an optional live stream in completion order.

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
