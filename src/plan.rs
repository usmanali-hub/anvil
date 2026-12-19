use serde::Deserialize;
use serde_json::Value;
use std::fmt;
use std::path::Path;

/// One tool call inside a plan.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
    /// Optional per-step timeout in milliseconds. Enforced for
    /// `run_command` (the child is killed on expiry and the step is
    /// recorded with status `timeout`). The policy's
    /// `command_timeout_ms` remains a hard ceiling: the effective
    /// timeout is the smaller of the two. Other tools accept the field
    /// but run to completion; they are bounded by their own caps.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// A plan: an ordered list of tool calls, usually produced by a model or
/// written by hand for a test.
#[derive(Debug, Clone, Deserialize)]
pub struct Plan {
    #[serde(default)]
    pub name: String,
    pub steps: Vec<ToolCall>,
}

#[derive(Debug)]
pub enum PlanError {
    Io(std::io::Error),
    Parse(serde_json::Error),
    Empty,
    MissingTool(usize),
    InvalidTimeout(usize),
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::Io(e) => write!(f, "cannot read plan: {e}"),
            PlanError::Parse(e) => write!(f, "invalid plan JSON: {e}"),
            PlanError::Empty => write!(f, "plan has no steps"),
            PlanError::MissingTool(i) => write!(f, "step {i} has an empty tool name"),
            PlanError::InvalidTimeout(i) => {
                write!(f, "step {i} has timeout_ms of 0; omit it or use a positive value")
            }
        }
    }
}

impl std::error::Error for PlanError {}

impl Plan {
    pub fn from_str(text: &str) -> Result<Plan, PlanError> {
        let plan: Plan = serde_json::from_str(text).map_err(PlanError::Parse)?;
        plan.validate()?;
        Ok(plan)
    }

    pub fn from_file(path: &Path) -> Result<Plan, PlanError> {
        let text = std::fs::read_to_string(path).map_err(PlanError::Io)?;
        Plan::from_str(&text)
    }

    fn validate(&self) -> Result<(), PlanError> {
        if self.steps.is_empty() {
            return Err(PlanError::Empty);
        }
        for (i, step) in self.steps.iter().enumerate() {
            if step.tool.trim().is_empty() {
                return Err(PlanError::MissingTool(i));
            }
            if step.timeout_ms == Some(0) {
                return Err(PlanError::InvalidTimeout(i));
            }
        }
        Ok(())
    }
}
