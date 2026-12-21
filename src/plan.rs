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
    /// Optional parallel-group name. Consecutive steps that carry the
    /// same group name form one parallel batch and run concurrently
    /// on the policy's bounded worker pool (`max_workers`); a step
    /// without a group, or a change of group name, is a sequential
    /// barrier. The same name appearing again later starts a new
    /// batch. An empty or blank group name is a plan error.
    #[serde(default)]
    pub group: Option<String>,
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
    InvalidGroup(usize),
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
            PlanError::InvalidGroup(i) => {
                write!(f, "step {i} has an empty group name; omit it or use a non-empty name")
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
            if let Some(group) = &step.group {
                if group.trim().is_empty() {
                    return Err(PlanError::InvalidGroup(i));
                }
            }
        }
        Ok(())
    }

    /// Partition step indices into execution batches. Consecutive
    /// steps carrying the same group name form one parallel batch;
    /// every other step is a batch of one (a sequential barrier).
    /// A group name that appears again after a barrier starts a new
    /// batch. Batches run in order; steps inside a batch run
    /// concurrently.
    pub fn execution_batches(&self) -> Vec<Vec<usize>> {
        let mut batches: Vec<Vec<usize>> = Vec::new();
        for (i, step) in self.steps.iter().enumerate() {
            match (&step.group, batches.last_mut()) {
                (Some(group), Some(last))
                    if last
                        .last()
                        .map(|&prev| self.steps[prev].group.as_deref() == Some(group.as_str()))
                        .unwrap_or(false) =>
                {
                    last.push(i);
                }
                _ => batches.push(vec![i]),
            }
        }
        batches
    }
}
