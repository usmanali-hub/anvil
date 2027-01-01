use crate::budget::{effective_budget, BudgetExhausted, BudgetState};
use crate::condition::Condition;
use crate::expect::Expectation;
use crate::checkpoint::{
    load_checkpoint, CheckpointError, CheckpointOptions, CheckpointRecord, CheckpointWriter,
};
use crate::output::{cap_output, effective_cap, OutputInfo};
use crate::plan::{Plan, ToolCall};
use crate::policy::Policy;
use crate::refs::{resolve_references, ResolveError};
use crate::retry::RetryConfig;
use crate::sandbox::Sandbox;
use crate::tools::{ToolError, ToolRegistry};
use crate::trace::{args_hash, AttemptRecord, TraceRecord, TraceWriter};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Ok,
    Denied,
    Failed,
    Timeout,
    UnknownTool,
    /// The step was not run because a dependency did not complete
    /// ok. The outcome detail names that dependency.
    SkippedDependency,
    /// The step was not run because the run budget
    /// (`max_run_ms` / `max_tool_calls`, see `budget.rs`) was
    /// exhausted before it was dispatched, or because a
    /// dependency was budget-skipped. The outcome carries
    /// skip reason `budget_exhausted` and a detail naming the
    /// limit that bit.
    SkippedBudget,
    /// The step was not run because a checkpoint loaded with
    /// `--resume` records it completed `ok` in an earlier
    /// run. Its stored output is the outcome's result and
    /// feeds dependents exactly as a fresh `ok` output
    /// would; the step itself did not execute in this run,
    /// consumed no budget, and is counted separately from
    /// `ok`. See `checkpoint.rs`.
    SkippedCheckpoint,
    /// The step was not run because its `when` condition on
    /// a direct dependency's settled outcome did not hold.
    /// The outcome carries skip reason `condition_false`
    /// and a detail naming the condition step and its
    /// actual status. Dependents cascade as for any non-ok
    /// step — `skipped_dependency` — unless their own
    /// `when` targets this step's skipped outcome, in which
    /// case they are decided by that condition. See
    /// `condition.rs`.
    SkippedCondition,
    /// The tool succeeded but its stored output failed the
    /// step's `expect` expectation (see `expect.rs`). The
    /// stored output is kept as the result and the outcome
    /// carries the failure reason naming every check that
    /// failed; dependents skip as for any non-ok step, a
    /// dependent may condition on it with the
    /// `expectation_failed` outcome word, and the step is
    /// never retried for it. Its own summary count, never
    /// folded into `failed`: the tool did not fail, its
    /// answer was the wrong shape.
    FailedExpectation,
}

impl StepStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            StepStatus::Ok => "ok",
            StepStatus::Denied => "denied",
            StepStatus::Failed => "failed",
            StepStatus::Timeout => "timeout",
            StepStatus::UnknownTool => "unknown_tool",
            StepStatus::SkippedDependency => "skipped_dependency",
            StepStatus::SkippedBudget => "skipped_budget",
            StepStatus::SkippedCheckpoint => "skipped_checkpoint",
            StepStatus::SkippedCondition => "skipped_condition",
            StepStatus::FailedExpectation => "failed_expectation",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StepOutcome {
    pub step: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub tool: String,
    pub status: StepStatus,
    pub latency_ms: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// The step's `when` condition as authored, present only
    /// on conditional steps, in the outcome and the trace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<Condition>,
    /// The step's `expect` expectation as authored, present
    /// only on steps declaring one, in the outcome and the
    /// trace, whatever the step's final status: a denied or
    /// skipped step's expectation was declared even though
    /// it was never checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expectation: Option<Expectation>,
    /// Why the stored output failed the step's expectation,
    /// naming every check that failed, present only on a
    /// `failed_expectation` step, in the outcome and the
    /// trace. The detail carries the same reason with an
    /// `expectation failed:` prefix; this field is the
    /// machine-readable form a scorer can gate on without
    /// parsing the detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expectation_failure: Option<String>,
    /// Ids of earlier steps whose outputs were substituted into
    /// this step's args at dispatch, deduplicated in first-use
    /// order. Empty when the step ran on literal args, and when
    /// it never ran (skipped, or its references could not be
    /// resolved): nothing fed a step that did not run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_from: Vec<String>,
    /// Every attempt the step took, in order, when it took more
    /// than the one attempt a step normally takes: attempt
    /// number, that attempt's status and latency, and the
    /// backoff slept after it. The outcome's own status,
    /// result, and detail are the final attempt's; its
    /// `latency_ms` covers all attempts plus the backoff
    /// between them. Empty in the serialized summary for a
    /// single-attempt step (the outcome itself is that
    /// attempt's record) and for a step that never ran
    /// (skipped, or its references could not be resolved).
    /// Programmatically the vector always holds one record per
    /// attempt actually made, so `attempts.len()` is the
    /// attempt count: 1 for an ordinary step, 0 for one that
    /// never ran.
    #[serde(skip_serializing_if = "single_attempt_or_none")]
    pub attempts: Vec<AttemptRecord>,
    /// Hash of the args the tool actually saw (after
    /// substitution), carried for the trace record. Not part of
    /// the summary JSON; the trace is where it belongs.
    #[serde(skip)]
    pub args_hash: String,
    /// Size accounting for `result`: its compact-JSON byte
    /// length as the tool produced it, as stored after the
    /// policy `max_output_bytes` cap, whether it was
    /// truncated to fit, and the effective cap (`0` for no
    /// cap). All four are present exactly when `result` is:
    /// a step that produced no output (denied, skipped,
    /// unknown tool, timeout) omits them. On a retried step
    /// they describe the final attempt's output, the one
    /// stored and passed to dependents; earlier attempts'
    /// outputs were discarded with their failures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_original_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_stored_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_cap_bytes: Option<usize>,
    /// Why a step was skipped without running, when the
    /// reason has a name: `budget_exhausted` on a
    /// `skipped_budget` step, `checkpoint` on a
    /// `skipped_checkpoint` step, `condition_false` on a
    /// `skipped_condition` step, in the outcome and the
    /// trace. Dependency skips omit it and name their
    /// dependency in `detail`, as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Serialize `attempts` only when a step took more than one
/// attempt, so summaries and traces of plans without retries
/// keep their earlier shape exactly.
fn single_attempt_or_none(attempts: &[AttemptRecord]) -> bool {
    attempts.len() <= 1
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
    /// Steps skipped because a dependency did not complete ok.
    pub steps_skipped: usize,
    /// Steps skipped because the run budget was exhausted
    /// before they were dispatched (dependents of a
    /// budget-skipped step included). Their own count, never
    /// folded into failed or into dependency skips.
    pub steps_budget_skipped: usize,
    /// The effective run budget this run ran under, after the
    /// plan's declaration was clamped to policy (`0` on an
    /// axis means unlimited there).
    pub budget_max_run_ms: u64,
    pub budget_max_tool_calls: usize,
    /// Tool calls dispatched, retry attempts included: what
    /// `budget_max_tool_calls` was spent on.
    pub tool_calls_dispatched: usize,
    /// Steps that took more than one attempt, whatever their
    /// final status. A step counted here is also counted under
    /// its final status above; this is not a separate outcome.
    pub steps_retried: usize,
    /// Steps whose stored output was truncated to fit the
    /// effective `max_output_bytes` cap, whatever their final
    /// status (a failed command's kept output counts too).
    /// Also counted under their final status above; this is
    /// not a separate outcome.
    pub steps_truncated: usize,
    /// Steps not executed because a resumed checkpoint
    /// records them `ok` from an earlier run. Their own
    /// count, never folded into `steps_ok`: they did not
    /// run in this run, and a caller must be able to tell a
    /// resumed plan from a freshly executed one.
    pub steps_checkpoint_skipped: usize,
    /// Steps not executed because their `when` condition
    /// did not hold. Their own count, never folded into
    /// failed or into dependency skips: a fallback that
    /// correctly did not run is not a failure.
    pub steps_condition_skipped: usize,
    /// Steps whose tool succeeded but whose stored output
    /// failed the step's `expect` expectation
    /// (`failed_expectation`). Their own count, never
    /// folded into `steps_failed`: the tool did not fail,
    /// its answer was the wrong shape, and a caller gating
    /// on the summary must be able to tell the two apart.
    pub steps_expectation_failed: usize,
    /// The first checkpoint write failure, if any. The run
    /// itself completed, but its checkpoint may be missing
    /// records, so a later resume could re-run steps this
    /// run finished. Absent when checkpointing was off or
    /// every record landed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_error: Option<String>,
    pub total_latency_ms: f64,
    pub outcomes: Vec<StepOutcome>,
}

/// The coordinator's decision for one step against the
/// outcomes settled so far: keep waiting for an unsettled
/// dependency, dispatch to a worker, or resolve locally
/// without running (a skip, or a malformed condition in an
/// unvalidated plan).
enum Decision {
    Wait,
    Dispatch,
    Resolve(StepOutcome),
}

/// Checkpoint state for one run: the writer appending a
/// flushed record per resolved step, the `ok` records a
/// resumed checkpoint contributes (by step index), and the
/// first write failure, kept for the summary. Owned by the
/// coordinator / collecting thread, so writes are serial
/// even when steps complete in parallel.
struct CheckpointState {
    writer: Option<CheckpointWriter>,
    resumed: HashMap<usize, CheckpointRecord>,
    error: Option<String>,
}

impl CheckpointState {
    /// Append this outcome's checkpoint record, flushed and
    /// synced before returning, so a crash after this point
    /// keeps the step. Called before the sink fires, so a
    /// live observer reading the checkpoint file already
    /// sees the record. A `skipped_checkpoint` outcome writes
    /// nothing: its `ok` record already stands in the file,
    /// and overwriting it with a skip would make a second
    /// resume re-run the step. A write failure is kept, not
    /// fatal: the run's work is real even if its checkpoint
    /// is not, and the summary reports the failure.
    fn record(&mut self, outcome: &StepOutcome) {
        if outcome.status == StepStatus::SkippedCheckpoint {
            return;
        }
        if let Some(writer) = self.writer.as_mut() {
            let record = CheckpointRecord {
                step: outcome.step,
                id: outcome.id.clone(),
                tool: outcome.tool.clone(),
                status: outcome.status.as_str().to_string(),
                output: outcome.result.clone(),
                attempts: outcome.attempts.len(),
                detail: outcome.detail.clone(),
            };
            if let Err(e) = writer.write(&record) {
                if self.error.is_none() {
                    self.error = Some(e.to_string());
                }
            }
        }
    }

    /// The outcome for a step a resumed checkpoint records
    /// `ok`: `skipped_checkpoint`, latency 0 (it did not run
    /// in this run), no attempts, the stored output as its
    /// result so dependents reference it exactly as a fresh
    /// output. Output size accounting is omitted: the stored
    /// value is the capped output of the earlier run, and
    /// this run did not measure an original.
    fn resumed_outcome(&self, step: usize, call: &ToolCall) -> Option<StepOutcome> {
        let record = self.resumed.get(&step)?;
        Some(Runtime::outcome(
            step,
            call,
            StepStatus::SkippedCheckpoint,
            0.0,
            record.output.clone(),
            Some(format!(
                "checkpoint: step completed ok in an earlier run ({} attempt(s)); skipped on resume, stored output reused",
                record.attempts
            )),
            Vec::new(),
            args_hash(&call.args),
        ))
    }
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
    /// Two scheduling modes, chosen by the plan:
    ///
    /// - No `depends_on` anywhere: consecutive steps sharing a
    ///   `group` name run concurrently on a bounded worker pool (at
    ///   most `policy.max_workers` steps of a batch at once, the rest
    ///   queue in step-index order); every other step is a sequential
    ///   barrier that starts only after all earlier batches finished.
    /// - Any step declares `depends_on`: the dependency graph
    ///   decides order. A step becomes ready when every dependency
    ///   has completed ok; ready steps run on the same bounded pool,
    ///   dispatched in step-index order as workers free up. Steps
    ///   with no dependencies are roots and are ready at once, so
    ///   file order no longer implies execution order. If a
    ///   dependency ends denied, failed, timed out, unknown, or
    ///   skipped, its dependents are not run: each is recorded
    ///   `skipped_dependency` naming the dependency that did not
    ///   complete ok, and the skip propagates transitively.
    ///   Independent branches keep running.
    ///
    /// Result passing rides on the dependency mode: a step's args
    /// may reference the output of an earlier step it directly
    /// depends on (see `refs.rs`). Substitution happens at
    /// dispatch, from the completed `ok` outputs, before the
    /// policy gate and the tool see the args, so substituted
    /// values pass the same gate, sandbox, and validation as
    /// literal ones. A referenced step that did not complete ok
    /// skips the referencing step through the ordinary dependency
    /// rule; a path missing from an `ok` output fails the step
    /// without running it. Either way no placeholder ever reaches
    /// a tool.
    ///
    /// A step may declare `max_retries` and `retry_backoff_ms`
    /// (see `retry.rs`). A failed or timed-out attempt is then
    /// retried after a deterministic exponential backoff, with
    /// the retry count and every delay clamped to the policy
    /// caps. Denials, unknown tools, and bad arguments are never
    /// retried, and a skipped step never runs at all, so it is
    /// never retried either. Retries happen inside the step's
    /// worker: dependents wait for the final outcome (a success
    /// on any attempt unblocks them; exhausting the retries
    /// fails the step and skips them transitively), batch-mates
    /// and queued steps wait for the worker, and the step's
    /// `latency_ms` covers every attempt plus the backoff slept
    /// between them. Each attempt is recorded in the outcome and
    /// in the step's trace line.
    ///
    /// Every output a tool produces — a success, or the kept
    /// output of a failed command — is held to the effective
    /// `max_output_bytes` cap (the policy cap, tightened by
    /// any smaller step declaration, never widened; see
    /// `output.rs`) before it is stored. The stored value is
    /// what the summary carries and what result references
    /// substitute into dependents, so a dependent receives the
    /// truncated value, marker included, never the original.
    /// The outcome and trace record the original and stored
    /// sizes and whether the output was cut.
    ///
    /// A step may carry a `when` condition on a direct
    /// dependency's settled outcome (see `condition.rs`):
    /// condition false records it `skipped_condition` with
    /// skip reason `condition_false` without running or
    /// consuming budget; condition true licenses that one
    /// dependency to have ended non-ok — a fallback after a
    /// failed or denied primary — while every other
    /// dependency must still complete ok, and the policy
    /// gate, sandbox, and budget apply at dispatch exactly
    /// as for an unconditional step. Dependents of a
    /// condition-skipped step cascade as
    /// `skipped_dependency` unless their own `when` targets
    /// its skipped outcome.
    ///
    /// A step may declare an `expect` expectation on its
    /// own tool output (see `expect.rs`): a JSON type word,
    /// required top-level object keys, and/or a substring of
    /// the stored output, every field present required to
    /// hold. It is checked only when the tool succeeds,
    /// against the stored (capped) output dependents would
    /// receive; a success whose output fails it is recorded
    /// `failed_expectation` with the output kept and the
    /// reason traced, dependents skip as for any non-ok
    /// step, and it is never retried. A tool that fails, is
    /// denied, or times out keeps its own status unchecked.
    /// Expectations need no dependency edge and work in
    /// every scheduling mode.
    ///
    /// The run budget (policy `max_run_ms` / `max_tool_calls`,
    /// tightened by any smaller plan declaration, never
    /// widened; see `budget.rs`) is checked at dispatch: a
    /// step dispatched after the wall-clock budget elapsed or
    /// the tool-call cap was reached is recorded
    /// `skipped_budget` with reason `budget_exhausted`, never
    /// silently dropped, and dependents of a budget-skipped
    /// step are budget-skipped the same way. A retry attempt
    /// reserves budget again before it runs. In-flight steps
    /// are not preempted: the budget bounds when new work may
    /// start, so a run can exceed `max_run_ms` by its longest
    /// in-flight step. With no budget set (the default) none
    /// of this engages and behaviour is exactly as before.
    ///
    /// Either way the policy gate applies to every step before its
    /// tool runs, exactly as a sequential step.
    pub fn run_with_sink(
        &self,
        plan: &Plan,
        trace_path: Option<&Path>,
        sink: Option<&mut dyn FnMut(&TraceRecord)>,
    ) -> RunSummary {
        self.run_with_options(plan, trace_path, sink, &CheckpointOptions::default())
            .expect("no checkpoint options cannot fail to load")
    }

    /// Execute a plan with checkpoint/resume options (see
    /// `checkpoint.rs`). The resume file, when named, is
    /// loaded and validated against the plan before anything
    /// executes: a missing file, a corrupt non-final line, a
    /// record naming a step the plan does not carry, or a
    /// tool mismatch is an `Err` and no step runs. Steps the
    /// checkpoint records `ok` are recorded
    /// `skipped_checkpoint` without executing, consuming no
    /// budget, and their stored outputs feed dependents;
    /// every other step executes through the ordinary policy
    /// gate and sandbox, so a checkpoint grants no
    /// permission. When a checkpoint file is named, every
    /// step this run resolves (except checkpoint-skipped
    /// steps, whose `ok` record already stands) appends a
    /// flushed record as it completes — truncated first for
    /// a fresh run, appended when resuming so history
    /// accumulates and the last record per step wins. A
    /// checkpoint write failure does not abort the run; it
    /// is reported in the summary's `checkpoint_error`.
    pub fn run_with_options(
        &self,
        plan: &Plan,
        trace_path: Option<&Path>,
        mut sink: Option<&mut dyn FnMut(&TraceRecord)>,
        options: &CheckpointOptions,
    ) -> Result<RunSummary, CheckpointError> {
        let run_id = format!(
            "run-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        let mut writer = trace_path.and_then(|p| TraceWriter::create(p).ok());
        let started = Instant::now();
        // The effective budget, resolved once: the plan may
        // tighten the policy's run budget, never widen it.
        // The clock starts here, before the first dispatch.
        let budget = BudgetState::new(effective_budget(plan, &self.policy), started);
        let mut slots: Vec<Option<StepOutcome>> =
            (0..plan.steps.len()).map(|_| None).collect();
        // Load and validate the resume checkpoint before
        // anything executes, and open the checkpoint writer
        // (appending when resuming, truncating for a fresh
        // run) before the first step, so an unwritable
        // checkpoint path fails the run up front instead of
        // after side effects. Only `ok` records skip a step;
        // the rest are history and the step re-runs.
        let resumed: HashMap<usize, CheckpointRecord> = match &options.resume {
            Some(path) => load_checkpoint(path, plan)?
                .into_iter()
                .filter(|(_, record)| record.status == "ok")
                .collect(),
            None => HashMap::new(),
        };
        let mut checkpoint = CheckpointState {
            writer: match &options.checkpoint {
                Some(path) => Some(CheckpointWriter::open(path, options.resume.is_some())?),
                None => None,
            },
            resumed,
            error: None,
        };
        // Resuming from one file and checkpointing to another:
        // seed the new file with the resumed `ok` records
        // first, in step order, or the skipped steps would
        // have no record in it and a later resume from the new
        // file would re-run them. Same file needs no seed:
        // the records already stand in it.
        if let (Some(resume_path), Some(checkpoint_path)) =
            (&options.resume, &options.checkpoint)
        {
            if resume_path != checkpoint_path {
                let mut seeded: Vec<usize> = checkpoint.resumed.keys().copied().collect();
                seeded.sort_unstable();
                for index in seeded {
                    let record = checkpoint.resumed[&index].clone();
                    if let Some(writer) = checkpoint.writer.as_mut() {
                        if let Err(e) = writer.write(&record) {
                            if checkpoint.error.is_none() {
                                checkpoint.error = Some(e.to_string());
                            }
                        }
                    }
                }
            }
        }

        if plan.has_dependencies() || plan.has_references() || plan.has_conditions() {
            self.run_dag(
                &run_id,
                plan,
                &budget,
                &mut slots,
                &mut writer,
                &mut sink,
                &mut checkpoint,
            );
        } else {
            self.run_batches(
                &run_id,
                plan,
                &budget,
                &mut slots,
                &mut writer,
                &mut sink,
                &mut checkpoint,
            );
        }

        let outcomes: Vec<StepOutcome> = slots
            .into_iter()
            .map(|o| o.expect("every step recorded"))
            .collect();
        let count = |status: StepStatus| {
            outcomes.iter().filter(|o| o.status == status).count()
        };
        let steps_ok = count(StepStatus::Ok);
        let steps_denied = count(StepStatus::Denied);
        let steps_timeout = count(StepStatus::Timeout);
        let steps_skipped = count(StepStatus::SkippedDependency);
        let steps_budget_skipped = count(StepStatus::SkippedBudget);
        let steps_checkpoint_skipped = count(StepStatus::SkippedCheckpoint);
        let steps_condition_skipped = count(StepStatus::SkippedCondition);
        let steps_expectation_failed = count(StepStatus::FailedExpectation);
        // Unknown-tool steps count as failed, as before; skipped
        // steps (dependency and budget alike) and
        // expectation-failed steps are their own counts, never
        // folded into failed.
        let steps_failed = outcomes.len()
            - steps_ok
            - steps_denied
            - steps_timeout
            - steps_skipped
            - steps_budget_skipped
            - steps_checkpoint_skipped
            - steps_condition_skipped
            - steps_expectation_failed;
        let steps_retried = outcomes.iter().filter(|o| o.attempts.len() > 1).count();
        let steps_truncated = outcomes
            .iter()
            .filter(|o| o.output_truncated == Some(true))
            .count();
        Ok(RunSummary {
            run_id,
            plan_name: plan.name.clone(),
            steps_total: outcomes.len(),
            steps_ok,
            steps_denied,
            steps_failed,
            steps_timeout,
            steps_skipped,
            steps_budget_skipped,
            budget_max_run_ms: budget.budget().max_run_ms,
            budget_max_tool_calls: budget.budget().max_tool_calls,
            tool_calls_dispatched: budget.dispatched(),
            steps_retried,
            steps_truncated,
            steps_checkpoint_skipped,
            steps_condition_skipped,
            steps_expectation_failed,
            checkpoint_error: checkpoint.error,
            total_latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            outcomes,
        })
    }

    /// Group/barrier scheduling for plans without `depends_on`:
    /// batches in order, steps inside a batch concurrently.
    fn run_batches(
        &self,
        run_id: &str,
        plan: &Plan,
        budget: &BudgetState,
        slots: &mut [Option<StepOutcome>],
        writer: &mut Option<TraceWriter>,
        sink: &mut Option<&mut dyn FnMut(&TraceRecord)>,
        checkpoint: &mut CheckpointState,
    ) {
        for batch in plan.execution_batches() {
            // Budget reservation for the whole batch, in
            // step-index order, before any worker starts: which
            // steps of a parallel batch get the remaining
            // tool-call slots is deterministic (the earliest
            // indices), not a race between workers, and the
            // wall-clock check reads the moment the batch is
            // dispatched, which is when its steps start.
            // Refused steps are budget-skipped in place; the
            // reserved remainder runs as before. A reserved
            // step queued behind the pool still runs even if
            // the deadline passes while it waits: reservation
            // is the dispatch decision, and in-flight work is
            // not preempted.
            let mut reserved: Vec<usize> = Vec::new();
            for &i in &batch {
                // A step the resumed checkpoint records ok
                // does not execute and consumes no budget.
                if let Some(outcome) = checkpoint.resumed_outcome(i, &plan.steps[i]) {
                    if let Some(s) = sink.as_deref_mut() {
                        s(&self.make_record(run_id, &plan.steps[i], &outcome));
                    }
                    slots[i] = Some(outcome);
                    continue;
                }
                match budget.try_reserve() {
                    Ok(()) => reserved.push(i),
                    Err(exhausted) => {
                        let outcome = Self::budget_skipped(i, &plan.steps[i], &exhausted);
                        checkpoint.record(&outcome);
                        if let Some(s) = sink.as_deref_mut() {
                            s(&self.make_record(run_id, &plan.steps[i], &outcome));
                        }
                        slots[i] = Some(outcome);
                    }
                }
            }
            if reserved.len() == 1 {
                let i = reserved[0];
                let outcome = self.run_step_guarded(
                    i,
                    &plan.steps[i],
                    &plan.steps[i].args,
                    Vec::new(),
                    budget,
                );
                checkpoint.record(&outcome);
                if let Some(s) = sink.as_deref_mut() {
                    s(&self.make_record(run_id, &plan.steps[i], &outcome));
                }
                slots[i] = Some(outcome);
            } else if !reserved.is_empty() {
                self.run_batch(run_id, plan, &reserved, budget, slots, sink, checkpoint);
            }
            // The trace file is written batch by batch, in step-index
            // order, once the batch has finished.
            if let Some(w) = writer.as_mut() {
                for &i in &batch {
                    let outcome = slots[i].as_ref().expect("batch step recorded");
                    let _ = w.write(&self.make_record(run_id, &plan.steps[i], outcome));
                }
            }
        }
    }

    /// Dependency scheduling. A coordinator thread (this one) owns
    /// the graph state; `min(policy.max_workers, steps)` worker
    /// threads pull ready steps from a shared queue and report
    /// outcomes over a channel. The coordinator decides each
    /// step when one of its dependencies settles (and once up
    /// front, for roots and checkpoint-fed steps): dispatch it
    /// when every dependency completed ok, in step-index order
    /// among the steps that become ready together; resolve it
    /// locally as `skipped_dependency` when a dependency ended
    /// non-ok; or keep waiting while a dependency is still
    /// unsettled. A conditional step (`when`, see
    /// `condition.rs`) is decided against its named
    /// dependency's settled outcome: condition false resolves
    /// it as `skipped_condition` at once, whatever its other
    /// dependencies later do; condition true licenses that one
    /// dependency to have ended non-ok (the fallback case),
    /// while every other dependency must still complete ok
    /// or the step skips naming that dependency. Dependents
    /// of a condition-skipped step cascade as
    /// `skipped_dependency` unless their own `when` targets
    /// that step's skipped outcome. Dispatch is also where
    /// output references are substituted: the coordinator
    /// holds every completed `ok` output by step id and hands
    /// workers concrete args, so a worker never sees a
    /// reference. A step whose references cannot be resolved
    /// (a path missing from an `ok` output, or a reference to
    /// a step that ended non-ok under a passing condition) is
    /// resolved locally and never dispatched; its dependents
    /// then skip through the ordinary cascade. Dispatch is
    /// also where the run budget is reserved: a ready step
    /// the budget refuses is resolved locally as
    /// `skipped_budget` with reason `budget_exhausted`, and
    /// its dependents cascade as budget skips too, because
    /// the budget never un-exhausts and no dependent of a
    /// budget-skipped step can become runnable again — a
    /// dependent whose `when` targets the budget-skipped
    /// step is decided by its condition first, and if the
    /// condition passes its own dispatch reservation is
    /// refused the same way. A condition-false step consumes
    /// no budget: it was never dispatched. The sink fires in
    /// completion order (skips fire when the skip is
    /// decided); the trace file is flushed as the longest
    /// resolved index-ordered prefix, so it stays ordered by
    /// step index and still lands incrementally.
    ///
    /// A step's `latency_ms` measures its execution once a worker
    /// picks it up, not its wait for dependencies or a free worker;
    /// the run total is wall clock and includes both. Skipped steps
    /// record latency 0: they never ran.
    fn run_dag(
        &self,
        run_id: &str,
        plan: &Plan,
        budget: &BudgetState,
        slots: &mut [Option<StepOutcome>],
        writer: &mut Option<TraceWriter>,
        sink: &mut Option<&mut dyn FnMut(&TraceRecord)>,
        checkpoint: &mut CheckpointState,
    ) {
        let n = plan.steps.len();
        let deps = plan.dependency_indices();
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, step_deps) in deps.iter().enumerate() {
            for &d in step_deps {
                dependents[d].push(i);
            }
        }
        // Steps already claimed by a decision: dispatched to a
        // worker, or resolved locally and queued for the
        // coordinator to record. A claimed step is never
        // decided twice, so a later ok dependency cannot
        // revive a step an earlier failed dependency skipped,
        // and a condition is evaluated exactly once, against
        // the settled outcome it names.
        let mut claimed = vec![false; n];
        let workers = self.policy.max_workers.min(n);
        // Queue items carry the step index, its args after
        // reference substitution, and the ids that fed it.
        let queue: Arc<(
            Mutex<VecDeque<Option<(usize, Value, Vec<String>)>>>,
            Condvar,
        )> = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        let (tx, rx) = mpsc::channel::<(usize, StepOutcome)>();

        std::thread::scope(|scope| {
            for _ in 0..workers {
                let tx = tx.clone();
                let queue = Arc::clone(&queue);
                scope.spawn(move || loop {
                    let item = {
                        let (lock, cvar) = &*queue;
                        let mut guard = lock.lock().unwrap();
                        loop {
                            if let Some(item) = guard.pop_front() {
                                break item;
                            }
                            guard = cvar.wait(guard).unwrap();
                        }
                    };
                    match item {
                        None => break,
                        Some((i, args, resolved_from)) => {
                            let outcome = self.run_step_guarded(
                                i,
                                &plan.steps[i],
                                &args,
                                resolved_from,
                                budget,
                            );
                            if tx.send((i, outcome)).is_err() {
                                break;
                            }
                        }
                    }
                });
            }
            drop(tx);

            // Outputs of completed ok steps, by id, for reference
            // substitution at dispatch. Held for the whole run:
            // any later step may reference any earlier dependency,
            // so outputs cannot be dropped early. That is the
            // memory cost of result passing, stated in the README.
            let mut outputs: HashMap<String, Value> = HashMap::new();
            // Outcomes resolved by the coordinator itself (skips,
            // condition decisions, steps whose references could
            // not be resolved), processed through the same path
            // as worker outcomes so their dependents are decided
            // exactly as for a worker outcome.
            let mut local: VecDeque<(usize, StepOutcome)> = VecDeque::new();

            // Steps the resumed checkpoint records ok are
            // resolved before anything dispatches: recorded
            // `skipped_checkpoint` in step-index order, their
            // stored outputs seeded for reference
            // substitution. They consume no budget and write no
            // new checkpoint record. For dependents and for
            // conditions they count as the `ok` they completed
            // as in the earlier run, stored output included;
            // a checkpoint-ok step's own `when` is not
            // re-evaluated, because it already ran.
            let mut resolved = 0usize;
            for i in 0..n {
                if let Some(outcome) = checkpoint.resumed_outcome(i, &plan.steps[i]) {
                    if let (Some(id), Some(result)) = (&plan.steps[i].id, &outcome.result) {
                        outputs.insert(id.clone(), result.clone());
                    }
                    if let Some(s) = sink.as_deref_mut() {
                        s(&self.make_record(run_id, &plan.steps[i], &outcome));
                    }
                    slots[i] = Some(outcome);
                    claimed[i] = true;
                    resolved += 1;
                }
            }

            // Decide every step once up front, in step-index
            // order: roots dispatch, steps fed only by
            // checkpoint-ok dependencies dispatch or resolve by
            // their condition, and the rest wait for a
            // dependency to settle.
            let all: Vec<usize> = (0..n).collect();
            let ready =
                Self::decide_candidates(plan, &deps, slots, &mut claimed, &mut local, &all);
            Self::dispatch_ready(&queue, plan, budget, &outputs, &ready, &mut local);

            let mut next_trace = 0usize;
            while resolved < n {
                let (i, outcome) = match local.pop_front() {
                    Some(pair) => pair,
                    None => match rx.recv() {
                        Ok(pair) => pair,
                        Err(_) => break,
                    },
                };
                if outcome.status == StepStatus::Ok {
                    if let (Some(id), Some(result)) = (&plan.steps[i].id, &outcome.result) {
                        outputs.insert(id.clone(), result.clone());
                    }
                }
                checkpoint.record(&outcome);
                if let Some(s) = sink.as_deref_mut() {
                    s(&self.make_record(run_id, &plan.steps[i], &outcome));
                }
                slots[i] = Some(outcome);
                resolved += 1;

                // This settlement may decide dependents: a step
                // whose dependencies are now all ok dispatches,
                // a conditional step whose named step just
                // settled is evaluated, and a dependent of a
                // non-ok step skips. Dependents are decided in
                // step-index order (the lists are built that
                // way), and locally resolved skips queue behind
                // any already waiting, so propagation order is
                // deterministic.
                let candidates = dependents[i].clone();
                let ready = Self::decide_candidates(
                    plan,
                    &deps,
                    slots,
                    &mut claimed,
                    &mut local,
                    &candidates,
                );
                Self::dispatch_ready(&queue, plan, budget, &outputs, &ready, &mut local);

                // Flush the resolved index-ordered prefix to the
                // trace file.
                if let Some(w) = writer.as_mut() {
                    while next_trace < n {
                        match &slots[next_trace] {
                            Some(outcome) => {
                                let _ = w.write(&self.make_record(
                                    run_id,
                                    &plan.steps[next_trace],
                                    outcome,
                                ));
                                next_trace += 1;
                            }
                            None => break,
                        }
                    }
                }
            }

            // A step left unresolved because every worker ended
            // without reporting (the panic guard makes this
            // unreachable in practice) is recorded as failed rather
            // than silently dropped or waited on forever.
            for i in 0..n {
                if slots[i].is_none() {
                    let outcome = Self::outcome(
                        i,
                        &plan.steps[i],
                        StepStatus::Failed,
                        0.0,
                        None,
                        Some("scheduler ended without a result".to_string()),
                        Vec::new(),
                        args_hash(&plan.steps[i].args),
                    );
                    checkpoint.record(&outcome);
                    if let Some(s) = sink.as_deref_mut() {
                        s(&self.make_record(run_id, &plan.steps[i], &outcome));
                    }
                    slots[i] = Some(outcome);
                }
            }
            if let Some(w) = writer.as_mut() {
                while next_trace < n {
                    let outcome = slots[next_trace].as_ref().expect("step recorded");
                    let _ = w.write(&self.make_record(run_id, &plan.steps[next_trace], outcome));
                    next_trace += 1;
                }
            }

            // Stop the workers.
            {
                let (lock, cvar) = &*queue;
                let mut guard = lock.lock().unwrap();
                guard.clear();
                for _ in 0..workers {
                    guard.push_back(None);
                }
                cvar.notify_all();
            }
        });
    }

    /// Decide each candidate step that is not yet claimed:
    /// dispatch-ready steps are returned in candidate order
    /// (callers pass step-index order), locally resolved
    /// outcomes queue into `local`, and steps still waiting
    /// on an unsettled dependency stay unclaimed for the
    /// next settlement to decide.
    fn decide_candidates(
        plan: &Plan,
        deps: &[Vec<usize>],
        slots: &[Option<StepOutcome>],
        claimed: &mut [bool],
        local: &mut VecDeque<(usize, StepOutcome)>,
        candidates: &[usize],
    ) -> Vec<usize> {
        let mut ready: Vec<usize> = Vec::new();
        for &d in candidates {
            if claimed[d] || slots[d].is_some() {
                continue;
            }
            match Self::decide_step(plan, deps, slots, d) {
                Decision::Wait => {}
                Decision::Dispatch => {
                    claimed[d] = true;
                    ready.push(d);
                }
                Decision::Resolve(outcome) => {
                    claimed[d] = true;
                    local.push_back((d, outcome));
                }
            }
        }
        ready
    }

    /// One step's decision against the outcomes settled so
    /// far. The rules, in order:
    ///
    /// - Conditional step: wait until its named dependency
    ///   settles, then evaluate. False resolves
    ///   `skipped_condition` immediately, ahead of any other
    ///   dependency's outcome. True exempts the named
    ///   dependency from the ok requirement — and only that
    ///   one; the remaining dependencies follow the ordinary
    ///   rule below.
    /// - Ordinary rule for the dependencies that must
    ///   complete ok: a settled non-ok dependency resolves
    ///   the step as a skip naming the first such dependency
    ///   in declared order (`skipped_budget` when that
    ///   dependency was budget-skipped, so the traced reason
    ///   stays the root cause; `skipped_dependency`
    ///   otherwise, a condition-skipped dependency included).
    ///   An unsettled dependency with no settled non-ok
    ///   beside it means wait. All ok (checkpoint-ok counts)
    ///   means dispatch.
    ///
    /// A malformed condition in a programmatically built
    /// plan (the loader rejects these) resolves `failed`
    /// without running, rather than hanging the scheduler
    /// or running the step unconditionally.
    fn decide_step(
        plan: &Plan,
        deps: &[Vec<usize>],
        slots: &[Option<StepOutcome>],
        d: usize,
    ) -> Decision {
        let call = &plan.steps[d];
        let mut exempt: Option<usize> = None;
        if let Some(condition) = &call.when {
            let malformed = if condition.outcome.is_none()
                && condition.output_contains.is_none()
            {
                Some(
                    "when condition declares neither outcome nor output_contains; \
                     step not run (plan was not validated)"
                        .to_string(),
                )
            } else if condition.output_contains.as_deref() == Some("") {
                Some(
                    "when condition output_contains is empty; \
                     step not run (plan was not validated)"
                        .to_string(),
                )
            } else {
                None
            };
            if let Some(detail) = malformed {
                return Decision::Resolve(Self::outcome(
                    d,
                    call,
                    StepStatus::Failed,
                    0.0,
                    None,
                    Some(detail),
                    Vec::new(),
                    args_hash(&call.args),
                ));
            }
            let target = deps[d]
                .iter()
                .copied()
                .find(|&t| plan.steps[t].id.as_deref() == Some(condition.step.as_str()));
            let Some(t) = target else {
                return Decision::Resolve(Self::outcome(
                    d,
                    call,
                    StepStatus::Failed,
                    0.0,
                    None,
                    Some(format!(
                        "condition step '{}' is not a direct dependency of this \
                         step; step not run (plan was not validated)",
                        condition.step
                    )),
                    Vec::new(),
                    args_hash(&call.args),
                ));
            };
            if t == d {
                return Decision::Resolve(Self::outcome(
                    d,
                    call,
                    StepStatus::Failed,
                    0.0,
                    None,
                    Some(format!(
                        "condition step '{}' is this step itself; step not run \
                         (plan was not validated)",
                        condition.step
                    )),
                    Vec::new(),
                    args_hash(&call.args),
                ));
            }
            let Some(target_outcome) = &slots[t] else {
                return Decision::Wait;
            };
            if !condition.evaluate(
                target_outcome.status.as_str(),
                target_outcome.result.as_ref(),
            ) {
                return Decision::Resolve(Self::outcome(
                    d,
                    call,
                    StepStatus::SkippedCondition,
                    0.0,
                    None,
                    Some(
                        condition.false_detail(
                            target_outcome.status.as_str(),
                            target_outcome.result.as_ref(),
                        ),
                    ),
                    Vec::new(),
                    args_hash(&call.args),
                ));
            }
            exempt = Some(t);
        }
        let mut waiting = false;
        for &dep in &deps[d] {
            if Some(dep) == exempt {
                continue;
            }
            match &slots[dep] {
                None => waiting = true,
                Some(outcome)
                    if !matches!(
                        outcome.status,
                        StepStatus::Ok | StepStatus::SkippedCheckpoint
                    ) =>
                {
                    return Decision::Resolve(Self::dependency_skip(plan, d, dep, outcome));
                }
                Some(_) => {}
            }
        }
        if waiting {
            Decision::Wait
        } else {
            Decision::Dispatch
        }
    }

    /// The skip outcome for a step whose dependency `dep`
    /// settled non-ok: `skipped_budget` when the dependency
    /// was budget-skipped (the budget never un-exhausts, so
    /// the step can never become runnable and the traced
    /// reason stays the root cause), `skipped_dependency`
    /// for every other non-ok status, naming the dependency
    /// and its status.
    fn dependency_skip(
        plan: &Plan,
        d: usize,
        dep: usize,
        dep_outcome: &StepOutcome,
    ) -> StepOutcome {
        let dep_name = plan.steps[dep]
            .id
            .clone()
            .unwrap_or_else(|| format!("step {dep}"));
        let dep_status = dep_outcome.status.as_str();
        let (skip_status, detail) = if dep_outcome.status == StepStatus::SkippedBudget {
            (
                StepStatus::SkippedBudget,
                format!(
                    "budget_exhausted: dependency '{dep_name}' \
                     was skipped because the run budget was \
                     exhausted; step not run"
                ),
            )
        } else {
            (
                StepStatus::SkippedDependency,
                format!(
                    "dependency '{dep_name}' ended with status \
                     {dep_status}; step not run"
                ),
            )
        };
        Self::outcome(
            d,
            &plan.steps[d],
            skip_status,
            0.0,
            None,
            Some(detail),
            Vec::new(),
            args_hash(&plan.steps[d].args),
        )
    }

    /// Substitute output references for each ready step, reserve
    /// run budget for it, and queue it for a worker with
    /// concrete args. A step whose references cannot be
    /// resolved is not queued and consumes no budget: it is
    /// handed back through
    /// `local` as an outcome the coordinator processes like any
    /// other, `skipped_budget` when the run budget refuses the
    /// dispatch (checked after substitution, in ready order, so
    /// which steps get the remaining tool-call slots is
    /// deterministic), `skipped_dependency` when the referenced step has
    /// no `ok` output (the backstop for plans built without
    /// validation; a validated plan skips such a step through its
    /// dependency edge before it is ever ready) and `failed` when
    /// a path is missing from an `ok` output or a reference is
    /// malformed. Latency 0: the step never ran.
    fn dispatch_ready(
        queue: &Arc<(
            Mutex<VecDeque<Option<(usize, Value, Vec<String>)>>>,
            Condvar,
        )>,
        plan: &Plan,
        budget: &BudgetState,
        outputs: &HashMap<String, Value>,
        ready: &[usize],
        local: &mut VecDeque<(usize, StepOutcome)>,
    ) {
        let mut to_queue: Vec<(usize, Value, Vec<String>)> = Vec::new();
        for &i in ready {
            match resolve_references(&plan.steps[i].args, outputs) {
                Ok((args, resolved_from)) => match budget.try_reserve() {
                    Ok(()) => to_queue.push((i, args, resolved_from)),
                    Err(exhausted) => {
                        local.push_back((
                            i,
                            Self::budget_skipped(i, &plan.steps[i], &exhausted),
                        ));
                    }
                },
                Err(e) => {
                    let status = match e {
                        ResolveError::MissingOutput(_) => StepStatus::SkippedDependency,
                        _ => StepStatus::Failed,
                    };
                    local.push_back((
                        i,
                        Self::outcome(
                            i,
                            &plan.steps[i],
                            status,
                            0.0,
                            None,
                            Some(e.to_string()),
                            Vec::new(),
                            args_hash(&plan.steps[i].args),
                        ),
                    ));
                }
            }
        }
        if !to_queue.is_empty() {
            let (lock, cvar) = &**queue;
            let mut guard = lock.lock().unwrap();
            for item in to_queue {
                guard.push_back(Some(item));
            }
            cvar.notify_all();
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
        budget: &BudgetState,
        slots: &mut [Option<StepOutcome>],
        sink: &mut Option<&mut dyn FnMut(&TraceRecord)>,
        checkpoint: &mut CheckpointState,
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
                    let outcome = self.run_step_guarded(
                        i,
                        &plan.steps[i],
                        &plan.steps[i].args,
                        Vec::new(),
                        budget,
                    );
                    if tx.send((i, outcome)).is_err() {
                        break;
                    }
                });
            }
            drop(tx);
            for (i, outcome) in rx {
                checkpoint.record(&outcome);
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
                let outcome = Self::outcome(
                    i,
                    &plan.steps[i],
                    StepStatus::Failed,
                    0.0,
                    None,
                    Some("step thread ended without a result".to_string()),
                    Vec::new(),
                    args_hash(&plan.steps[i].args),
                );
                checkpoint.record(&outcome);
                slots[i] = Some(outcome);
            }
        }
    }

    fn outcome(
        step: usize,
        call: &ToolCall,
        status: StepStatus,
        latency_ms: f64,
        result: Option<Value>,
        detail: Option<String>,
        resolved_from: Vec<String>,
        args_hash: String,
    ) -> StepOutcome {
        StepOutcome {
            step,
            id: call.id.clone(),
            tool: call.tool.clone(),
            status,
            latency_ms,
            depends_on: call.depends_on.clone(),
            condition: call.when.clone(),
            expectation: call.expect.clone(),
            // Filled in by `run_step_guarded` from the final
            // attempt when its output failed the expectation;
            // every other outcome omits it.
            expectation_failure: None,
            resolved_from,
            // Filled in by `run_step_guarded` for steps that ran;
            // a step resolved without running (skipped, or its
            // references could not be resolved) made no attempts.
            attempts: Vec::new(),
            args_hash,
            // Filled in by `run_step_guarded` from the final
            // attempt's output accounting; a step resolved
            // without running produced no output.
            output_original_bytes: None,
            output_stored_bytes: None,
            output_truncated: None,
            output_cap_bytes: None,
            // The named skip reason rides on the status: a
            // budget skip always traces `budget_exhausted`,
            // whatever path resolved it (dispatch refusal or
            // dependent cascade); every other outcome omits it.
            skip_reason: match status {
                StepStatus::SkippedBudget => Some("budget_exhausted".to_string()),
                StepStatus::SkippedCheckpoint => Some("checkpoint".to_string()),
                StepStatus::SkippedCondition => Some("condition_false".to_string()),
                _ => None,
            },
            result,
            detail,
        }
    }

    /// The outcome for a step the run budget refused at
    /// dispatch: `skipped_budget`, latency 0, no attempts, the
    /// detail naming the limit that bit. The step is recorded
    /// and traced exactly like a dependency skip, never
    /// silently dropped.
    fn budget_skipped(
        step: usize,
        call: &ToolCall,
        exhausted: &BudgetExhausted,
    ) -> StepOutcome {
        Self::outcome(
            step,
            call,
            StepStatus::SkippedBudget,
            0.0,
            None,
            Some(format!("{}; step not run", exhausted.detail())),
            Vec::new(),
            args_hash(&call.args),
        )
    }

    fn make_record(&self, run_id: &str, call: &ToolCall, outcome: &StepOutcome) -> TraceRecord {
        TraceRecord {
            run_id: run_id.to_string(),
            step: outcome.step,
            id: call.id.clone(),
            tool: call.tool.clone(),
            permission: self
                .registry
                .get(&call.tool)
                .map(|t| t.spec().permission.as_str().to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            args_hash: outcome.args_hash.clone(),
            status: outcome.status.as_str().to_string(),
            latency_ms: outcome.latency_ms,
            depends_on: call.depends_on.clone(),
            condition: outcome.condition.clone(),
            expectation: outcome.expectation.clone(),
            expectation_failure: outcome.expectation_failure.clone(),
            resolved_from: outcome.resolved_from.clone(),
            // Every attempt is traced, but only a retried step
            // carries the list: a single attempt is the record
            // itself, and older traces keep their exact shape.
            attempts: if outcome.attempts.len() > 1 {
                outcome.attempts.clone()
            } else {
                Vec::new()
            },
            output_original_bytes: outcome.output_original_bytes,
            output_stored_bytes: outcome.output_stored_bytes,
            output_truncated: outcome.output_truncated,
            output_cap_bytes: outcome.output_cap_bytes,
            skip_reason: outcome.skip_reason.clone(),
            detail: outcome.detail.clone(),
        }
    }

    /// Run one step, retrying a failed or timed-out attempt
    /// after a backoff when the step declares `max_retries`
    /// (clamped to the policy caps, see `retry.rs`), and
    /// converting a tool panic into a failed attempt so a
    /// panicking tool cannot abort its batch-mates or the plan.
    /// `args` are the concrete args after reference substitution
    /// (the plan's own args when the step references nothing), and
    /// `resolved_from` names the steps that fed them. The same
    /// args are used on every attempt: a retry re-runs the call,
    /// it does not re-resolve references or re-ask the model.
    ///
    /// The retry loop runs on the step's worker, backoff sleep
    /// included, so the worker (and, in a dependency plan, every
    /// dependent) waits for the final outcome. That is the
    /// simple, honest semantics: releasing the worker during
    /// backoff would need a timer queue in the coordinator, and
    /// a step that sleeps through its backoff is at least
    /// visible in its latency, which covers all attempts and
    /// the delays between them. Each attempt is recorded with
    /// its number, status, latency, and the delay slept after
    /// it.
    ///
    /// The first attempt's budget was reserved at dispatch,
    /// before the step was handed to a worker. A retry attempt
    /// is another tool call and reserves again, after its
    /// backoff: if the run budget refuses it, the step keeps
    /// its last attempt's outcome, with a `budget_exhausted`
    /// note appended to its detail, and no further attempt
    /// runs. Retries therefore cannot spend past the budget
    /// the operator set.
    fn run_step_guarded(
        &self,
        step: usize,
        call: &ToolCall,
        args: &Value,
        resolved_from: Vec<String>,
        budget: &BudgetState,
    ) -> StepOutcome {
        let retry = RetryConfig::effective(call, &self.policy);
        let started = Instant::now();
        let mut attempts: Vec<AttemptRecord> = Vec::new();
        let mut attempt: u32 = 0;
        let final_attempt = loop {
            attempt += 1;
            let attempt_started = Instant::now();
            let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.run_attempt(call, args)
            })) {
                Ok(outcome) => outcome,
                // A panic is a tool failure like any other: the
                // attempt is recorded failed and may be retried,
                // because a transient panic is no more knowable
                // than a transient error.
                Err(_) => AttemptOutcome {
                    status: StepStatus::Failed,
                    result: None,
                    output_info: None,
                    detail: Some(format!("tool '{}' panicked", call.tool)),
                    expectation_failure: None,
                    retryable: true,
                },
            };
            let will_retry = outcome.retryable && attempt <= retry.max_retries;
            let backoff_ms = if will_retry {
                retry.delay_before_retry(attempt)
            } else {
                0
            };
            attempts.push(AttemptRecord {
                attempt,
                status: outcome.status.as_str().to_string(),
                latency_ms: attempt_started.elapsed().as_secs_f64() * 1000.0,
                backoff_ms,
                detail: outcome.detail.clone(),
            });
            if !will_retry {
                break outcome;
            }
            if backoff_ms > 0 {
                std::thread::sleep(Duration::from_millis(backoff_ms));
            }
            // The retry is another tool call: reserve budget
            // for it after the backoff, so a wall-clock budget
            // that elapsed during the sleep also refuses it.
            // Refusal ends the step with this attempt's
            // outcome; the note in the detail says a retry was
            // owed and the budget would not pay for it.
            if let Err(exhausted) = budget.try_reserve() {
                let mut outcome = outcome;
                let note = format!(
                    "{}; retry {} not run",
                    exhausted.detail(),
                    attempt + 1
                );
                outcome.detail = Some(match outcome.detail {
                    Some(detail) => format!("{detail}; {note}"),
                    None => note,
                });
                break outcome;
            }
        };
        let mut outcome = Self::outcome(
            step,
            call,
            final_attempt.status,
            started.elapsed().as_secs_f64() * 1000.0,
            final_attempt.result,
            final_attempt.detail,
            resolved_from,
            args_hash(args),
        );
        outcome.attempts = attempts;
        outcome.expectation_failure = final_attempt.expectation_failure;
        if let Some(info) = final_attempt.output_info {
            outcome.output_original_bytes = Some(info.original_bytes);
            outcome.output_stored_bytes = Some(info.stored_bytes);
            outcome.output_truncated = Some(info.truncated);
            outcome.output_cap_bytes = Some(info.cap_bytes);
        }
        outcome
    }

    /// One attempt of a step: registry lookup, policy gate, tool
    /// execution. The `retryable` flag is the classification the
    /// retry loop acts on. Only a failure or a timeout is
    /// retryable: a nonzero command exit and other tool errors
    /// can be transient, but a permission denial (policy or
    /// sandbox), an unknown tool, and bad arguments would end
    /// the same way on every attempt with the same args, so
    /// retrying them would only repeat a known answer. An
    /// expectation failure is not retryable either: the tool
    /// succeeded, and re-running the identical call to hope
    /// for a different output shape would repeat its side
    /// effects (see `expect.rs`).
    fn run_attempt(&self, call: &ToolCall, args: &Value) -> AttemptOutcome {
        let done = |status: StepStatus,
                    result: Option<Value>,
                    detail: Option<String>,
                    retryable: bool| AttemptOutcome {
            status,
            result,
            output_info: None,
            detail,
            expectation_failure: None,
            retryable,
        };
        // An output the tool produced, held to the effective
        // cap before it is stored: the stored (possibly
        // truncated) value is what dependents and the summary
        // see, with the size accounting beside it.
        let capped = |status: StepStatus,
                      value: Value,
                      detail: Option<String>,
                      retryable: bool| {
            let (stored, info) = cap_output(value, effective_cap(call, &self.policy));
            AttemptOutcome {
                status,
                result: Some(stored),
                output_info: Some(info),
                detail,
                expectation_failure: None,
                retryable,
            }
        };

        // A malformed expectation in a programmatically built
        // plan (the loader rejects these) fails the step
        // without running the tool, rather than running it
        // unchecked or checking it against a test that
        // declares nothing.
        if let Some(expectation) = &call.expect {
            if let Some(reason) = expectation.malformed_reason() {
                return done(
                    StepStatus::Failed,
                    None,
                    Some(format!(
                        "malformed expect expectation: {reason}; step not run \
                         (plan was not validated)"
                    )),
                    false,
                );
            }
        }
        let tool = match self.registry.get(&call.tool) {
            Some(t) => t,
            None => {
                return done(
                    StepStatus::UnknownTool,
                    None,
                    Some(format!("no tool named '{}'", call.tool)),
                    false,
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
                false,
            );
        }
        match tool.run(args, &self.sandbox, &self.policy, call.timeout_ms) {
            Ok(value) => {
                let mut outcome = capped(StepStatus::Ok, value, None, false);
                // The expectation is checked against the
                // stored (capped) output, the value
                // dependents would receive, and only on
                // success: every other outcome keeps its own
                // status below, unchecked. A failure here
                // keeps the stored output as the result, so
                // what the tool actually produced stays
                // visible in the summary and the checkpoint,
                // and is never retried.
                if let Some(expectation) = &call.expect {
                    if let Some(stored) = &outcome.result {
                        if let Err(reason) = expectation.check(stored) {
                            outcome.status = StepStatus::FailedExpectation;
                            outcome.detail =
                                Some(format!("expectation failed: {reason}"));
                            outcome.expectation_failure = Some(reason);
                        }
                    }
                }
                outcome
            }
            Err(ToolError::Denied(m)) => done(StepStatus::Denied, None, Some(m), false),
            Err(ToolError::BadArgs(m)) => done(
                StepStatus::Failed,
                None,
                Some(ToolError::BadArgs(m).to_string()),
                false,
            ),
            Err(ToolError::FailedWithOutput(m, value)) => capped(
                StepStatus::Failed,
                value,
                Some(format!("failed: {m}")),
                true,
            ),
            Err(e @ ToolError::Timeout(_)) => {
                done(StepStatus::Timeout, None, Some(e.to_string()), true)
            }
            Err(e) => done(StepStatus::Failed, None, Some(e.to_string()), true),
        }
    }
}

/// The result of one attempt, before the retry loop decides
/// whether it is the step's final outcome.
struct AttemptOutcome {
    status: StepStatus,
    result: Option<Value>,
    /// Size accounting for `result` after the output cap,
    /// present exactly when `result` is.
    output_info: Option<OutputInfo>,
    detail: Option<String>,
    /// Why the stored output failed the step's expectation,
    /// present only when `status` is `FailedExpectation`.
    expectation_failure: Option<String>,
    /// True only for a failure or a timeout: the outcomes a
    /// retry could plausibly change.
    retryable: bool,
}
