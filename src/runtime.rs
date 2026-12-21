use crate::plan::{Plan, ToolCall};
use crate::policy::Policy;
use crate::sandbox::Sandbox;
use crate::tools::{ToolError, ToolRegistry};
use crate::trace::{args_hash, TraceRecord, TraceWriter};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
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
        policy
            .validate()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        Ok(Runtime {
            registry,
            sandbox: Sandbox::new(workspace)?,
            policy,
        })
    }

    /// Execute a plan. Denied, failed, and timed-out steps are recorded
    /// and the run continues; one bad step never aborts the plan.
    pub fn run(&self, plan: &Plan, trace_path: Option<&Path>) -> RunSummary {
        self.run_with_sink(plan, trace_path, None)
    }

    /// Execute a plan, calling `sink` with each step's trace record as
    /// the step completes (completion order). The trace file and the
    /// returned outcomes stay ordered by step index regardless of
    /// completion order; the sink is the live view, the file is the
    /// ordered record.
    ///
    /// Consecutive steps sharing a `group` name run concurrently on
    /// a bounded worker pool: at most `policy.max_workers` steps of
    /// a batch execute at once, the rest queue (workers pull steps
    /// in step-index order). `max_workers: 1` runs a batch exactly
    /// like sequential execution. Every other step is a sequential
    /// barrier: it starts only after all earlier batches have
    /// finished, so it observes their effects. The policy gate
    /// applies to every step before its tool runs, inside a batch
    /// exactly as outside one.
    pub fn run_with_sink(
        &self,
        plan: &Plan,
        trace_path: Option<&Path>,
        mut sink: Option<&mut dyn FnMut(&TraceRecord)>,
    ) -> RunSummary {
        let run_id = format!(
            "run-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        let mut writer = trace_path.and_then(|p| TraceWriter::create(p).ok());
        let started = Instant::now();
        let mut slots: Vec<Option<StepOutcome>> =
            (0..plan.steps.len()).map(|_| None).collect();

        for batch in plan.execution_batches() {
            if batch.len() == 1 {
                let i = batch[0];
                let outcome = self.run_step_guarded(i, &plan.steps[i]);
                if let Some(s) = sink.as_deref_mut() {
                    s(&self.make_record(&run_id, &plan.steps[i], &outcome));
                }
                slots[i] = Some(outcome);
            } else {
                self.run_batch(&run_id, plan, &batch, &mut slots, &mut sink);
            }
            // The trace file is written batch by batch, in step-index
            // order, once the batch has finished.
            if let Some(w) = writer.as_mut() {
                for &i in &batch {
                    let outcome = slots[i].as_ref().expect("batch step recorded");
                    let _ = w.write(&self.make_record(&run_id, &plan.steps[i], outcome));
                }
            }
        }

        let outcomes: Vec<StepOutcome> = slots
            .into_iter()
            .map(|o| o.expect("every step recorded"))
            .collect();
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

    /// Run one parallel batch on a bounded worker pool. The batch
    /// spawns `min(policy.max_workers, batch.len())` scoped worker
    /// threads; workers pull the next step index from a shared
    /// counter (so steps start in index order) and report outcomes
    /// over a channel. The collecting thread fires the sink in
    /// completion order; `slots` keeps index order for the trace
    /// file and the summary. A step's `latency_ms` measures its
    /// execution once a worker picks it up, not its queue wait; the
    /// run total is wall clock and includes queueing.
    ///
    /// `run_step_guarded` converts a tool panic into a failed
    /// outcome, so a panicking step frees its worker for the next
    /// queued step instead of taking the pool down.
    fn run_batch(
        &self,
        run_id: &str,
        plan: &Plan,
        batch: &[usize],
        slots: &mut [Option<StepOutcome>],
        sink: &mut Option<&mut dyn FnMut(&TraceRecord)>,
    ) {
        let workers = self.policy.max_workers.min(batch.len());
        let next = AtomicUsize::new(0);
        let (tx, rx) = mpsc::channel::<(usize, StepOutcome)>();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let tx = tx.clone();
                let next = &next;
                scope.spawn(move || loop {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    if k >= batch.len() {
                        break;
                    }
                    let i = batch[k];
                    let outcome = self.run_step_guarded(i, &plan.steps[i]);
                    if tx.send((i, outcome)).is_err() {
                        break;
                    }
                });
            }
            drop(tx);
            for (i, outcome) in rx {
                if let Some(s) = sink.as_deref_mut() {
                    s(&self.make_record(run_id, &plan.steps[i], &outcome));
                }
                slots[i] = Some(outcome);
            }
        });
        // A step whose thread died without reporting (the guard makes
        // this unreachable in practice) is recorded as failed rather
        // than silently dropped.
        for &i in batch {
            if slots[i].is_none() {
                slots[i] = Some(StepOutcome {
                    step: i,
                    tool: plan.steps[i].tool.clone(),
                    status: StepStatus::Failed,
                    latency_ms: 0.0,
                    result: None,
                    detail: Some("step thread ended without a result".to_string()),
                });
            }
        }
    }

    fn make_record(&self, run_id: &str, call: &ToolCall, outcome: &StepOutcome) -> TraceRecord {
        TraceRecord {
            run_id: run_id.to_string(),
            step: outcome.step,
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
        }
    }

    /// Run one step, converting a tool panic into a failed outcome so
    /// a panicking tool cannot abort its batch-mates or the plan.
    fn run_step_guarded(&self, step: usize, call: &ToolCall) -> StepOutcome {
        let started = Instant::now();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_step(step, call)
        })) {
            Ok(outcome) => outcome,
            Err(_) => StepOutcome {
                step,
                tool: call.tool.clone(),
                status: StepStatus::Failed,
                latency_ms: started.elapsed().as_secs_f64() * 1000.0,
                result: None,
                detail: Some(format!("tool '{}' panicked", call.tool)),
            },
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
