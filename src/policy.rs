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

/// Approval policy. ReadOnly tools always run. Write and Exec tools run only
/// when the tool name is on the allow list for that level.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
}

fn default_timeout_ms() -> u64 {
    5000
}

fn default_output_cap() -> usize {
    65536
}

impl Policy {
    pub fn permissive() -> Policy {
        Policy {
            allow_write: ["write_file".to_string()].into_iter().collect(),
            allow_exec: ["run_command".to_string()].into_iter().collect(),
            command_timeout_ms: default_timeout_ms(),
            output_cap_bytes: default_output_cap(),
        }
    }

    pub fn from_file(path: &Path) -> std::io::Result<Policy> {
        let text = std::fs::read_to_string(path)?;
        serde_json::from_str(&text).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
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
