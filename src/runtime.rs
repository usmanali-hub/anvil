use crate::plan::{Plan, ToolCall};
use crate::policy::Policy;
use crate::sandbox::Sandbox;
use crate::tools::{ToolError, ToolRegistry};
use crate::trace::{args_hash, TraceRecord, TraceWriter};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Ok,
    Denied,
    Failed,
    Timeout,
    UnknownTool,
}

impl StepStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            StepStatus::Ok => "ok",
            StepStatus::Denied => "denied",
            StepStatus::Failed => "failed",
            StepStatus::Timeout => "timeout",
            StepStatus::UnknownTool => "unknown_tool",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StepOutcome {
    pub step: usize,
    pub tool: String,
    pub status: StepStatus,
    pub latency_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    pub run_id: String,
    pub plan_name: String,
    pub steps_total: usize,
    pub steps_ok: usize,
    pub steps_denied: usize,
    pub steps_failed: usize,
    pub steps_timeout: usize,
    pub total_latency_ms: f64,
    pub outcomes: Vec<StepOutcome>,
}

pub struct Runtime {
    registry: ToolRegistry,
    sandbox: Sandbox,
    policy: Policy,
}

impl Runtime {
    pub fn new(registry: ToolRegistry, workspace: &Path, policy: Policy) -> std::io::Result<Runtime> {
        Ok(Runtime {
            registry,
            sandbox: Sandbox::new(workspace)?,
            policy,
        })
    }

    /// Execute a plan. Denied, failed, and timed-out steps are recorded
    /// and the run continues; one bad step never aborts the plan.
    pub fn run(&self, plan: &Plan, trace_path: Option<&Path>) -> RunSummary {
        let run_id = format!(
            "run-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        let mut writer = trace_path.and_then(|p| TraceWriter::create(p).ok());
        let started = Instant::now();
        let mut outcomes = Vec::new();

        for (i, call) in plan.steps.iter().enumerate() {
            let outcome = self.run_step(i, call);
            if let Some(w) = writer.as_mut() {
                let record = TraceRecord {
                    run_id: run_id.clone(),
                    step: i,
                    tool: call.tool.clone(),
                    permission: self
                        .registry
                        .get(&call.tool)
                        .map(|t| t.spec().permission.as_str().to_string())
                        .unwrap_or_else(|| "unknown".to_string()),
                    args_hash: args_hash(&call.args),
                    status: outcome.status.as_str().to_string(),
                    latency_ms: outcome.latency_ms,
                    detail: outcome.detail.clone(),
                };
                let _ = w.write(&record);
            }
            outcomes.push(outcome);
        }

        let steps_ok = outcomes.iter().filter(|o| o.status == StepStatus::Ok).count();
        let steps_denied = outcomes
            .iter()
            .filter(|o| o.status == StepStatus::Denied)
            .count();
        let steps_timeout = outcomes
            .iter()
            .filter(|o| o.status == StepStatus::Timeout)
            .count();
        let steps_failed = outcomes.len() - steps_ok - steps_denied - steps_timeout;
        RunSummary {
            run_id,
            plan_name: plan.name.clone(),
            steps_total: outcomes.len(),
            steps_ok,
            steps_denied,
            steps_failed,
            steps_timeout,
            total_latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            outcomes,
        }
    }

    fn run_step(&self, step: usize, call: &ToolCall) -> StepOutcome {
        let started = Instant::now();
        let done = |status: StepStatus, result: Option<Value>, detail: Option<String>| StepOutcome {
            step,
            tool: call.tool.clone(),
            status,
            latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            result,
            detail,
        };

        let tool = match self.registry.get(&call.tool) {
            Some(t) => t,
            None => {
                return done(
                    StepStatus::UnknownTool,
                    None,
                    Some(format!("no tool named '{}'", call.tool)),
                )
            }
        };
        let spec = tool.spec();
        if !self.policy.allows(&call.tool, spec.permission) {
            return done(
                StepStatus::Denied,
                None,
                Some(format!(
                    "policy does not allow {} tool '{}'",
                    spec.permission.as_str(),
                    call.tool
                )),
            );
        }
        match tool.run(&call.args, &self.sandbox, &self.policy, call.timeout_ms) {
            Ok(value) => done(StepStatus::Ok, Some(value), None),
            Err(ToolError::Denied(m)) => done(StepStatus::Denied, None, Some(m)),
            Err(e @ ToolError::Timeout(_)) => {
                done(StepStatus::Timeout, None, Some(e.to_string()))
            }
            Err(e) => done(StepStatus::Failed, None, Some(e.to_string())),
        }
    }
}
