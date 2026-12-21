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

impl Default for Policy {
    fn default() -> Policy {
        Policy {
            allow_write: HashSet::new(),
            allow_exec: HashSet::new(),
            command_timeout_ms: default_timeout_ms(),
            output_cap_bytes: default_output_cap(),
            max_workers: default_max_workers(),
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
        }
    }

    /// Reject settings that cannot run. Called by `from_file` and by
    /// `Runtime::new`, so a zero pool width fails with a clear error
    /// however the policy was built.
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
