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
//! skipped with the reason traced. A step's args may reference the
//! output of an earlier step it directly depends on
//! (`{"$from_step": "<id>", "path": "..."}` for a typed value, or a
//! `{{steps.<id>.output...}}` template embedded in a string);
//! substitution happens at dispatch from completed `ok` outputs, and
//! the trace names the steps that fed each step. A step may declare
//! `max_retries` and `retry_backoff_ms`: a failed or timed-out
//! attempt is retried after a deterministic exponential backoff,
//! both the retry count and every delay clamped to operator policy
//! caps (`max_retries_cap`, `max_backoff_ms`) so a plan cannot
//! retry forever; denials and skipped dependencies are never
//! retried, and every attempt is recorded in the step's trace
//! line. Every step is traced to JSONL, in step order, with an
//! optional live stream in completion order. A plan can also be
//! dry-run with `validate_plan` (`anvil validate`): structural
//! errors, unknown tools, steps the policy would deny,
//! workspace-escaping literal paths, and values the policy
//! would clamp are reported without executing any step or
//! creating any file. The trace itself reads back with
//! `report::summarize` (`anvil report`): per-tool outcome counts
//! and latency aggregates, slowest steps with their share of the
//! total step latency, retry and backoff totals, a JSON form, and
//! `report::compare` diffing a new trace against an old one
//! (per-status and per-tool deltas, new minus old). Stored
//! tool output is held to the policy `max_output_bytes` cap
//! (default 65536 bytes of compact JSON, `0` for no cap; a
//! step may declare a smaller cap for itself, never a larger
//! one): over-cap output is truncated structure-preservingly
//! with a marker naming the original size and the cap,
//! dependents referencing the step receive the truncated
//! value, and the trace records the original size, the stored
//! size, and whether it was cut. The run as a whole can be
//! held to a budget: policy `max_run_ms` (wall clock) and
//! `max_tool_calls` (calls dispatched, retries included),
//! both defaulting to `0` for no budget, tightened by a
//! smaller plan declaration and never widened. A step
//! dispatched after the budget is exhausted is recorded
//! `skipped_budget` with reason `budget_exhausted`, dependents
//! included, and a retry the budget refuses does not run;
//! in-flight steps are not preempted. A run can checkpoint
//! each completed step to a JSONL file, flushed per record,
//! and a later run can resume from it: steps recorded `ok`
//! are skipped (`skipped_checkpoint`) with their stored
//! outputs feeding dependents, every other step re-runs
//! through the same policy gate and sandbox, and a missing
//! or foreign checkpoint is an error before anything
//! executes (see `checkpoint.rs`). The built-in tools are
//! `read_file`, `hash_file` (streaming SHA-256 of a workspace
//! file, implemented from scratch in `sha256.rs` on std only,
//! so a large or binary file can be fingerprinted without
//! loading it into memory or into a step's output), `write_file`,
//! `list_dir`, `search_text`, and `run_command`. A step may
//! also carry a `when` condition on a direct dependency's
//! settled outcome (`{"step": "<id>", "outcome": "not_ok"}`,
//! `{"step": "<id>", "output_contains": "<text>"}`, or both):
//! condition true licenses that one dependency to have ended
//! non-ok, so a fallback step can run when its primary
//! failed or was denied, while every other dependency must
//! still complete ok; condition false records the step
//! `skipped_condition` with skip reason `condition_false`,
//! and its dependents cascade as dependency skips unless
//! their own `when` targets its skipped outcome (see
//! `condition.rs`).

pub mod budget;
pub mod checkpoint;
pub mod condition;
pub mod expect;
pub mod output;
pub mod plan;
pub mod policy;
pub mod refs;
pub mod report;
pub mod retry;
pub mod runtime;
pub mod sandbox;
pub mod sha256;
pub mod tools;
pub mod trace;
pub mod validate;

pub use budget::{effective_budget, BudgetExhausted, BudgetState, RunBudget};
pub use checkpoint::{load_checkpoint, CheckpointError, CheckpointOptions, CheckpointRecord};
pub use condition::{Condition, ConditionOutcome};
pub use expect::{Expectation, OutputType};
pub use plan::{Plan, PlanError, ToolCall};
pub use report::{compare, summarize, Comparison, Report, ToolDelta, ToolLatency};
pub use output::{cap_output, effective_cap, OutputInfo};
pub use policy::{Permission, Policy};
pub use runtime::{RunSummary, Runtime, StepOutcome, StepStatus};
pub use sha256::{sha256, sha256_hex, Sha256};
pub use tools::{builtin_tools, Tool, ToolError, ToolRegistry, ToolSpec};
pub use validate::{
    validate_plan, validate_plan_text, ConditionalStep, ExpectationStep, IssueKind, Severity,
    ValidationIssue, ValidationReport,
};
