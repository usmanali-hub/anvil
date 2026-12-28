use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

/// What a tool is allowed to touch. Ordered from safest to most powerful.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Permission {
    ReadOnly,
    Write,
    Exec,
}

impl Permission {
    pub fn as_str(&self) -> &'static str {
        match self {
            Permission::ReadOnly => "read_only",
            Permission::Write => "write",
            Permission::Exec => "exec",
        }
    }
}

/// Default width of the parallel worker pool.
pub const DEFAULT_MAX_WORKERS: usize = 4;

/// Default cap on per-step retries: a step may declare
/// `max_retries`, but never more extra attempts than this.
pub const DEFAULT_MAX_RETRIES_CAP: u32 = 3;

/// Default cap on any single retry backoff delay, in
/// milliseconds.
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 5000;

/// Default cap on a step's stored tool output, in bytes of
/// compact JSON. Matches the `output_cap_bytes` default so a
/// default policy holds a command's stored result to roughly
/// one stream's worth of capture.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 65536;

/// Approval policy. ReadOnly tools always run. Write and Exec tools run only
/// when the tool name is on the allow list for that level.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Policy {
    #[serde(default)]
    pub allow_write: HashSet<String>,
    #[serde(default)]
    pub allow_exec: HashSet<String>,
    /// Hard cap for run_command, in milliseconds. Default 5000.
    #[serde(default = "default_timeout_ms")]
    pub command_timeout_ms: u64,
    /// Hard cap for captured command output, in bytes. Default 65536.
    #[serde(default = "default_output_cap")]
    pub output_cap_bytes: usize,
    /// Width of the bounded worker pool that runs parallel batches:
    /// at most this many steps of a batch execute at once, the rest
    /// queue. Default 4. `1` makes batches run sequentially, in step
    /// order. A value at or above the batch width reproduces the old
    /// unbounded behaviour. `0` is invalid and is rejected when the
    /// policy is loaded and again when the runtime starts.
    ///
    /// The setting lives in the policy, not the plan: concurrency is
    /// an operator resource limit (like `command_timeout_ms`), and a
    /// plan must not be able to widen its own pool.
    #[serde(default = "default_max_workers")]
    pub max_workers: usize,
    /// Hard cap on a step's declared `max_retries`: the effective
    /// retry count is the smaller of the two, so a plan can ask
    /// for fewer retries than the operator allows, never more.
    /// Default 3. `0` disables retries for every step, whatever
    /// the plan declares.
    ///
    /// The cap lives in the policy, not the plan, for the same
    /// reason as `max_workers`: retrying is a resource decision
    /// (worker time, repeated side effects), and a model-written
    /// plan must not widen its own budget.
    #[serde(default = "default_max_retries_cap")]
    pub max_retries_cap: u32,
    /// Hard cap on any single retry backoff delay, in
    /// milliseconds. A step's declared `retry_backoff_ms` base is
    /// clamped to this, and so is every exponential delay after
    /// it. Default 5000. `0` makes every retry immediate.
    #[serde(default = "default_max_backoff_ms")]
    pub max_backoff_ms: u64,
    /// Hard cap on a step's stored tool output, in bytes of
    /// compact JSON, applied to every tool's result after it
    /// returns (see `output.rs`). Default 65536. `0` means no
    /// cap: an explicit operator opt-out, never something a
    /// plan can ask for — a step may declare its own
    /// `max_output_bytes` to tighten this limit for itself,
    /// and any larger (or `0`) declaration is clamped to this
    /// value. Distinct from `output_cap_bytes` above, which
    /// caps each `run_command` stream at capture time; this
    /// caps what is stored and passed to dependent steps,
    /// whatever tool produced it.
    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: usize,
    /// Wall-clock budget for a whole run, in milliseconds:
    /// steps dispatched at or after this elapsed time are
    /// recorded `skipped_budget` with reason
    /// `budget_exhausted` instead of running. Default `0`,
    /// meaning no budget (unlimited) — unlike the other caps
    /// there is no finite default, because a runtime that
    /// silently cut long plans off at an invented deadline
    /// would break legitimate work; the operator opts in. A
    /// plan may declare its own `max_run_ms` to tighten this
    /// for itself, never to widen it; declaring `0` asks for
    /// no budget and is clamped to this value. In-flight
    /// steps are not preempted: the budget bounds when new
    /// work may start. See `budget.rs`.
    #[serde(default)]
    pub max_run_ms: u64,
    /// Cap on tool calls dispatched in one run, retry
    /// attempts included: once this many calls have been
    /// dispatched, further steps are recorded
    /// `skipped_budget` with reason `budget_exhausted`.
    /// Default `0`, meaning no cap, for the same reason as
    /// `max_run_ms`. A plan may declare its own
    /// `max_tool_calls` to tighten this, never to widen it.
    /// Denied and unknown-tool steps consume a slot: they
    /// were dispatched. See `budget.rs`.
    #[serde(default)]
    pub max_tool_calls: usize,
}

fn default_timeout_ms() -> u64 {
    5000
}

fn default_output_cap() -> usize {
    65536
}

fn default_max_workers() -> usize {
    DEFAULT_MAX_WORKERS
}

fn default_max_retries_cap() -> u32 {
    DEFAULT_MAX_RETRIES_CAP
}

fn default_max_backoff_ms() -> u64 {
    DEFAULT_MAX_BACKOFF_MS
}

fn default_max_output_bytes() -> usize {
    DEFAULT_MAX_OUTPUT_BYTES
}

impl Default for Policy {
    fn default() -> Policy {
        Policy {
            allow_write: HashSet::new(),
            allow_exec: HashSet::new(),
            command_timeout_ms: default_timeout_ms(),
            output_cap_bytes: default_output_cap(),
            max_workers: default_max_workers(),
            max_retries_cap: default_max_retries_cap(),
            max_backoff_ms: default_max_backoff_ms(),
            max_output_bytes: default_max_output_bytes(),
            max_run_ms: 0,
            max_tool_calls: 0,
        }
    }
}

impl Policy {
    pub fn permissive() -> Policy {
        Policy {
            allow_write: ["write_file".to_string()].into_iter().collect(),
            allow_exec: ["run_command".to_string()].into_iter().collect(),
            command_timeout_ms: default_timeout_ms(),
            output_cap_bytes: default_output_cap(),
            max_workers: default_max_workers(),
            max_retries_cap: default_max_retries_cap(),
            max_backoff_ms: default_max_backoff_ms(),
            max_output_bytes: default_max_output_bytes(),
            max_run_ms: 0,
            max_tool_calls: 0,
        }
    }

    /// Reject settings that cannot run. Called by `from_file` and by
    /// `Runtime::new`, so a zero pool width fails with a clear error
    /// however the policy was built. The retry caps need no check:
    /// `max_retries_cap: 0` (retries disabled) and
    /// `max_backoff_ms: 0` (immediate retries),
    /// `max_output_bytes: 0` (no stored-output cap), and
    /// `max_run_ms: 0` / `max_tool_calls: 0` (no run budget)
    /// are all meaningful operator settings, not errors.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_workers == 0 {
            return Err(format!(
                "max_workers must be at least 1 (got 0); omit it for the default of {DEFAULT_MAX_WORKERS}"
            ));
        }
        Ok(())
    }

    pub fn from_file(path: &Path) -> std::io::Result<Policy> {
        let text = std::fs::read_to_string(path)?;
        let policy: Policy = serde_json::from_str(&text)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        policy
            .validate()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        Ok(policy)
    }

    /// The gate. Returns true when the call may run.
    pub fn allows(&self, tool: &str, permission: Permission) -> bool {
        match permission {
            Permission::ReadOnly => true,
            Permission::Write => self.allow_write.contains(tool),
            Permission::Exec => self.allow_exec.contains(tool),
        }
    }
}
