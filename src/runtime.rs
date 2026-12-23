use crate::plan::{Plan, ToolCall};
use crate::refs::{resolve_references, ResolveError};
use crate::policy::Policy;
use crate::sandbox::Sandbox;
use crate::tools::{ToolError, ToolRegistry};
use crate::trace::{args_hash, TraceRecord, TraceWriter};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Instant;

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
    /// Ids of earlier steps whose outputs were substituted into
    /// this step's args at dispatch, deduplicated in first-use
    /// order. Empty when the step ran on literal args, and when
    /// it never ran (skipped, or its references could not be
    /// resolved): nothing fed a step that did not run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_from: Vec<String>,
    /// Hash of the args the tool actually saw (after
    /// substitution), carried for the trace record. Not part of
    /// the summary JSON; the trace is where it belongs.
    #[serde(skip)]
    pub args_hash: String,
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
    pub steps_skipped: usize,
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
    /// Either way the policy gate applies to every step before its
    /// tool runs, exactly as a sequential step.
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

        if plan.has_dependencies() || plan.has_references() {
            self.run_dag(&run_id, plan, &mut slots, &mut writer, &mut sink);
        } else {
            self.run_batches(&run_id, plan, &mut slots, &mut writer, &mut sink);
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
        // Unknown-tool steps count as failed, as before; skipped
        // steps are their own count, never folded into failed.
        let steps_failed =
            outcomes.len() - steps_ok - steps_denied - steps_timeout - steps_skipped;
        RunSummary {
            run_id,
            plan_name: plan.name.clone(),
            steps_total: outcomes.len(),
            steps_ok,
            steps_denied,
            steps_failed,
            steps_timeout,
            steps_skipped,
            total_latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            outcomes,
        }
    }

    /// Group/barrier scheduling for plans without `depends_on`:
    /// batches in order, steps inside a batch concurrently.
    fn run_batches(
        &self,
        run_id: &str,
        plan: &Plan,
        slots: &mut [Option<StepOutcome>],
        writer: &mut Option<TraceWriter>,
        sink: &mut Option<&mut dyn FnMut(&TraceRecord)>,
    ) {
        for batch in plan.execution_batches() {
            if batch.len() == 1 {
                let i = batch[0];
                let outcome =
                    self.run_step_guarded(i, &plan.steps[i], &plan.steps[i].args, Vec::new());
                if let Some(s) = sink.as_deref_mut() {
                    s(&self.make_record(run_id, &plan.steps[i], &outcome));
                }
                slots[i] = Some(outcome);
            } else {
                self.run_batch(run_id, plan, &batch, slots, sink);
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
    /// outcomes over a channel. The coordinator dispatches a step
    /// only when all its dependencies completed ok, in step-index
    /// order among the steps that become ready together, and
    /// resolves dependents of a non-ok step as
    /// `skipped_dependency` without dispatching them. Dispatch is
    /// also where output references are substituted: the
    /// coordinator holds every completed `ok` output by step id
    /// and hands workers concrete args, so a worker never sees a
    /// reference. A step whose references cannot be resolved (a
    /// path missing from an `ok` output) is resolved locally as
    /// `failed` with latency 0 and never dispatched; its
    /// dependents then skip through the ordinary cascade. The sink
    /// fires in completion order (skips fire when the skip is
    /// decided); the trace file is flushed as the longest resolved
    /// index-ordered prefix, so it stays ordered by step index and
    /// still lands incrementally.
    ///
    /// A step's `latency_ms` measures its execution once a worker
    /// picks it up, not its wait for dependencies or a free worker;
    /// the run total is wall clock and includes both. Skipped steps
    /// record latency 0: they never ran.
    fn run_dag(
        &self,
        run_id: &str,
        plan: &Plan,
        slots: &mut [Option<StepOutcome>],
        writer: &mut Option<TraceWriter>,
        sink: &mut Option<&mut dyn FnMut(&TraceRecord)>,
    ) {
        let n = plan.steps.len();
        let deps = plan.dependency_indices();
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, step_deps) in deps.iter().enumerate() {
            for &d in step_deps {
                dependents[d].push(i);
            }
        }
        // Dependencies still owed an ok before the step is ready.
        let mut remaining: Vec<usize> = deps.iter().map(|d| d.len()).collect();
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
                            let outcome =
                                self.run_step_guarded(i, &plan.steps[i], &args, resolved_from);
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
            // Outcomes resolved by the coordinator itself (a step
            // whose references could not be resolved), processed
            // through the same path as worker outcomes so their
            // dependents skip exactly as for a failed step.
            let mut local: VecDeque<(usize, StepOutcome)> = VecDeque::new();

            // Roots first, in step-index order.
            let roots: Vec<usize> = (0..n).filter(|&i| remaining[i] == 0).collect();
            Self::dispatch_ready(&queue, plan, &outputs, &roots, &mut local);

            let mut resolved = 0usize;
            let mut next_trace = 0usize;
            while resolved < n {
                let (i, outcome) = match local.pop_front() {
                    Some(pair) => pair,
                    None => match rx.recv() {
                        Ok(pair) => pair,
                        Err(_) => break,
                    },
                };
                let status = outcome.status;
                if status == StepStatus::Ok {
                    if let (Some(id), Some(result)) = (&plan.steps[i].id, &outcome.result) {
                        outputs.insert(id.clone(), result.clone());
                    }
                }
                if let Some(s) = sink.as_deref_mut() {
                    s(&self.make_record(run_id, &plan.steps[i], &outcome));
                }
                slots[i] = Some(outcome);
                resolved += 1;

                if status == StepStatus::Ok {
                    let mut ready: Vec<usize> = Vec::new();
                    for &d in &dependents[i] {
                        // A dependent already skipped through another
                        // failed dependency stays skipped; this ok
                        // does not revive it.
                        if slots[d].is_some() {
                            continue;
                        }
                        remaining[d] -= 1;
                        if remaining[d] == 0 {
                            ready.push(d);
                        }
                    }
                    ready.sort_unstable();
                    Self::dispatch_ready(&queue, plan, &outputs, &ready, &mut local);
                } else {
                    // Skip cascade: every unresolved dependent of a
                    // non-ok step is skipped, transitively, in
                    // step-index order. A dependent can never have
                    // been dispatched already: dispatch requires all
                    // dependencies ok, and this one was not.
                    let mut frontier: Vec<(usize, usize)> =
                        dependents[i].iter().map(|&d| (d, i)).collect();
                    while !frontier.is_empty() {
                        frontier.sort_unstable();
                        let mut next_frontier: Vec<(usize, usize)> = Vec::new();
                        for (d, failed_dep) in frontier {
                            if slots[d].is_some() {
                                continue;
                            }
                            let dep_name = plan.steps[failed_dep]
                                .id
                                .clone()
                                .unwrap_or_else(|| format!("step {failed_dep}"));
                            let dep_status = slots[failed_dep]
                                .as_ref()
                                .map(|o| o.status.as_str())
                                .unwrap_or("not ok");
                            let outcome = Self::outcome(
                                d,
                                &plan.steps[d],
                                StepStatus::SkippedDependency,
                                0.0,
                                None,
                                Some(format!(
                                    "dependency '{dep_name}' ended with status \
                                     {dep_status}; step not run"
                                )),
                                Vec::new(),
                                args_hash(&plan.steps[d].args),
                            );
                            if let Some(s) = sink.as_deref_mut() {
                                s(&self.make_record(run_id, &plan.steps[d], &outcome));
                            }
                            slots[d] = Some(outcome);
                            resolved += 1;
                            next_frontier
                                .extend(dependents[d].iter().map(|&e| (e, d)));
                        }
                        frontier = next_frontier;
                    }
                }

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

    /// Substitute output references for each ready step and queue
    /// it for a worker with concrete args. A step whose references
    /// cannot be resolved is not queued: it is handed back through
    /// `local` as an outcome the coordinator processes like any
    /// other, `skipped_dependency` when the referenced step has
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
        outputs: &HashMap<String, Value>,
        ready: &[usize],
        local: &mut VecDeque<(usize, StepOutcome)>,
    ) {
        let mut to_queue: Vec<(usize, Value, Vec<String>)> = Vec::new();
        for &i in ready {
            match resolve_references(&plan.steps[i].args, outputs) {
                Ok((args, resolved_from)) => to_queue.push((i, args, resolved_from)),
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
                    let outcome =
                        self.run_step_guarded(i, &plan.steps[i], &plan.steps[i].args, Vec::new());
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
                slots[i] = Some(Self::outcome(
                    i,
                    &plan.steps[i],
                    StepStatus::Failed,
                    0.0,
                    None,
                    Some("step thread ended without a result".to_string()),
                    Vec::new(),
                    args_hash(&plan.steps[i].args),
                ));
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
            resolved_from,
            args_hash,
            result,
            detail,
        }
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
            resolved_from: outcome.resolved_from.clone(),
            detail: outcome.detail.clone(),
        }
    }

    /// Run one step, converting a tool panic into a failed outcome so
    /// a panicking tool cannot abort its batch-mates or the plan.
    /// `args` are the concrete args after reference substitution
    /// (the plan's own args when the step references nothing), and
    /// `resolved_from` names the steps that fed them.
    fn run_step_guarded(
        &self,
        step: usize,
        call: &ToolCall,
        args: &Value,
        resolved_from: Vec<String>,
    ) -> StepOutcome {
        let started = Instant::now();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_step(step, call, args, &resolved_from)
        })) {
            Ok(outcome) => outcome,
            Err(_) => Self::outcome(
                step,
                call,
                StepStatus::Failed,
                started.elapsed().as_secs_f64() * 1000.0,
                None,
                Some(format!("tool '{}' panicked", call.tool)),
                resolved_from,
                args_hash(args),
            ),
        }
    }

    fn run_step(
        &self,
        step: usize,
        call: &ToolCall,
        args: &Value,
        resolved_from: &[String],
    ) -> StepOutcome {
        let started = Instant::now();
        let resolved_hash = args_hash(args);
        let done = |status: StepStatus, result: Option<Value>, detail: Option<String>| {
            Self::outcome(
                step,
                call,
                status,
                started.elapsed().as_secs_f64() * 1000.0,
                result,
                detail,
                resolved_from.to_vec(),
                resolved_hash.clone(),
            )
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
        match tool.run(args, &self.sandbox, &self.policy, call.timeout_ms) {
            Ok(value) => done(StepStatus::Ok, Some(value), None),
            Err(ToolError::Denied(m)) => done(StepStatus::Denied, None, Some(m)),
            Err(e @ ToolError::Timeout(_)) => {
                done(StepStatus::Timeout, None, Some(e.to_string()))
            }
            Err(e) => done(StepStatus::Failed, None, Some(e.to_string())),
        }
    }
}
