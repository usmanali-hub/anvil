use crate::condition::Condition;
use crate::expect::Expectation;
use crate::refs::{collect_references, contains_reference};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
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
    ///
    /// Groups and `depends_on` are two scheduling modes and cannot be
    /// mixed in one plan: if any step declares `depends_on`, no step
    /// may carry a group. Mixing is rejected at load time rather
    /// than silently ignoring one of the two.
    #[serde(default)]
    pub group: Option<String>,
    /// Optional step id, the name other steps use in `depends_on`.
    /// Ids must be non-empty and unique within the plan. A step that
    /// nothing depends on does not need an id, but giving every step
    /// one makes the trace self-describing.
    #[serde(default)]
    pub id: Option<String>,
    /// Optional list of step ids that must complete with status `ok`
    /// before this step runs. If any dependency ends denied, failed,
    /// timed out, unknown, or itself skipped, this step is not run —
    /// with one deliberate exception: a step carrying a `when`
    /// condition on that dependency is decided by the condition
    /// instead (see `when` below);
    /// it is recorded with status `skipped_dependency` naming the
    /// dependency that did not complete ok, and the skip propagates
    /// to its own dependents. Steps whose dependencies are all `ok`
    /// (including steps with no dependencies, the roots) run as soon
    /// as a worker is free, up to the policy `max_workers` cap.
    ///
    /// Declaring `depends_on` on any step switches the whole plan to
    /// dependency scheduling: step order in the file no longer
    /// implies execution order, only the dependency edges do. A plan
    /// with no `depends_on` anywhere keeps the older group/barrier
    /// scheduling exactly.
    ///
    /// `depends_on` is also what licenses result passing: a step's
    /// args may reference an earlier step's output (the
    /// `{"$from_step": "<id>", "path": "..."}` object form or a
    /// `{{steps.<id>.output...}}` template, see `refs.rs`) only
    /// when that step is listed here, as a direct dependency, and
    /// appears earlier in the file. References without that edge,
    /// to unknown, self, or later steps, and malformed references
    /// are all plan errors at load.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Optional extra attempts after the first if this step fails
    /// or times out. Absent (or 0) means run once. The policy's
    /// `max_retries_cap` is a hard ceiling: the effective retry
    /// count is the smaller of the two, so a model-written plan
    /// cannot retry forever. Only a failed or timed-out attempt
    /// is retried; a permission denial, an unknown tool, bad
    /// arguments, and a skipped dependency are never retried,
    /// because the same attempt would end the same way. See
    /// `retry.rs`.
    #[serde(default)]
    pub max_retries: Option<u32>,
    /// Optional base delay before the first retry, in
    /// milliseconds. The delay before retry `k` is
    /// `retry_backoff_ms * 2^(k-1)`, capped on every delay by
    /// the policy's `max_backoff_ms`. Absent means the default
    /// base (100 ms, still capped by policy); 0 means retry
    /// immediately. Inert without `max_retries`: a backoff alone
    /// does not imply a retry. The schedule is deterministic,
    /// with no jitter.
    #[serde(default)]
    pub retry_backoff_ms: Option<u64>,
    /// Optional cap on this step's stored tool output, in
    /// bytes of compact JSON. The policy's `max_output_bytes`
    /// is a hard ceiling: the effective cap is the smaller of
    /// the two, so a step can ask to store less of its output
    /// (a dependent only needs the head of a log) but never
    /// more than the operator allows. Declaring `0` asks for
    /// no cap and is clamped to the policy value; only the
    /// operator can disable the cap, in the policy. Output
    /// over the effective cap is truncated with a marker
    /// naming the original size and the cap, and dependents
    /// referencing this step receive the truncated value. See
    /// `output.rs`.
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
    /// Optional condition on a direct dependency's settled
    /// outcome: `{"step": "<id>", "outcome": "not_ok"}`,
    /// `{"step": "<id>", "output_contains": "<text>"}`, or
    /// both fields (both must hold). The named step must be
    /// listed in `depends_on`; an unknown, self, or
    /// non-dependency condition step is a plan error at load,
    /// exactly as for an output reference, as is a condition
    /// declaring neither test or an empty `output_contains`.
    /// When the condition holds, this step runs once its
    /// other dependencies complete ok — the condition
    /// licenses its named dependency, and only that one, to
    /// have ended non-ok, which is what makes a fallback
    /// step expressible. When it does not hold, the step is
    /// recorded `skipped_condition` with skip reason
    /// `condition_false` and never runs. See `condition.rs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Condition>,
    /// Optional expectation on this step's own tool output:
    /// `{"type": "object", "has_keys": ["path"],
    /// "output_contains": "<text>"}`, every field present
    /// required to hold. Checked only when the tool itself
    /// succeeds, against the stored (capped) output the
    /// dependents would receive; a success whose output
    /// fails it is recorded `failed_expectation` (output
    /// kept, reason traced), dependents skip as for any
    /// non-ok step, and the step is never retried for it.
    /// A tool that fails, is denied, or times out keeps its
    /// own status unchecked. An expectation declaring no
    /// test, an empty `has_keys` or `output_contains`, a
    /// blank or repeated key, and `has_keys` beside a
    /// non-object `type` are plan errors at load. Unlike a
    /// `when` condition an expectation needs no dependency
    /// edge, so it works in group, sequential, and
    /// dependency plans alike. See `expect.rs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<Expectation>,
}

/// A plan: an ordered list of tool calls, usually produced by a model or
/// written by hand for a test.
#[derive(Debug, Clone, Deserialize)]
pub struct Plan {
    #[serde(default)]
    pub name: String,
    /// Optional wall-clock budget for this run, in
    /// milliseconds. The policy's `max_run_ms` is a hard
    /// ceiling: the effective budget is the smaller of the
    /// two, so a plan can ask to finish sooner but never run
    /// longer than the operator allows. Declaring `0` asks
    /// for no budget and is clamped to the policy value;
    /// only the operator can set `0` in the policy and mean
    /// unlimited. Steps dispatched after the budget elapses
    /// are recorded `skipped_budget` with reason
    /// `budget_exhausted`. See `budget.rs`.
    #[serde(default)]
    pub max_run_ms: Option<u64>,
    /// Optional cap on tool calls dispatched in this run,
    /// retry attempts included, clamped to the policy's
    /// `max_tool_calls` exactly as `max_run_ms` is clamped
    /// above. Steps dispatched after the cap is reached are
    /// recorded `skipped_budget` with reason
    /// `budget_exhausted`.
    #[serde(default)]
    pub max_tool_calls: Option<usize>,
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
    InvalidId(usize),
    DuplicateId(String, usize, usize),
    InvalidDependency(usize),
    DuplicateDependency(usize, String),
    UnknownDependency(usize, String),
    DependencyCycle(Vec<String>),
    MixedScheduling(usize),
    InvalidOutputRef(usize, String),
    UnknownOutputRef(usize, String),
    SelfOutputRef(usize, String),
    ForwardOutputRef(usize, String),
    OutputRefWithoutDependency(usize, String),
    InvalidCondition(usize, String),
    UnknownConditionStep(usize, String),
    SelfConditionStep(usize, String),
    ConditionWithoutDependency(usize, String),
    InvalidExpectation(usize, String),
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
            PlanError::InvalidId(i) => {
                write!(f, "step {i} has an empty id; omit it or use a non-empty id")
            }
            PlanError::DuplicateId(id, first, second) => write!(
                f,
                "duplicate step id '{id}' on steps {first} and {second}; ids must be unique"
            ),
            PlanError::InvalidDependency(i) => {
                write!(f, "step {i} has an empty id in depends_on")
            }
            PlanError::DuplicateDependency(i, id) => {
                write!(f, "step {i} lists dependency '{id}' more than once")
            }
            PlanError::UnknownDependency(i, id) => write!(
                f,
                "step {i} depends on unknown step id '{id}'; no step carries that id"
            ),
            PlanError::DependencyCycle(cycle) => {
                write!(f, "dependency cycle: {}", cycle.join(" -> "))
            }
            PlanError::MixedScheduling(i) => write!(
                f,
                "step {i} carries a group name, but this plan uses depends_on; \
                 groups and depends_on cannot be mixed in one plan"
            ),
            PlanError::InvalidOutputRef(i, m) => {
                write!(f, "step {i} has a malformed output reference: {m}")
            }
            PlanError::UnknownOutputRef(i, id) => write!(
                f,
                "step {i} references the output of unknown step id '{id}'; \
                 no step carries that id"
            ),
            PlanError::SelfOutputRef(i, id) => write!(
                f,
                "step {i} references its own output ('{id}'); a step can only \
                 reference an earlier step it depends on"
            ),
            PlanError::ForwardOutputRef(i, id) => write!(
                f,
                "step {i} references the output of step '{id}', which appears \
                 later in the plan; move '{id}' above step {i}"
            ),
            PlanError::OutputRefWithoutDependency(i, id) => write!(
                f,
                "step {i} references the output of step '{id}' but does not list \
                 '{id}' in depends_on; add it so '{id}' completes ok first"
            ),
            PlanError::InvalidCondition(i, m) => {
                write!(f, "step {i} has a malformed when condition: {m}")
            }
            PlanError::UnknownConditionStep(i, id) => write!(
                f,
                "step {i} conditions on unknown step id '{id}'; \
                 no step carries that id"
            ),
            PlanError::SelfConditionStep(i, id) => write!(
                f,
                "step {i} conditions on its own outcome ('{id}'); a step can only \
                 condition on a step it depends on"
            ),
            PlanError::ConditionWithoutDependency(i, id) => write!(
                f,
                "step {i} conditions on step '{id}' but does not list \
                 '{id}' in depends_on; add it so '{id}' settles first"
            ),
            PlanError::InvalidExpectation(i, m) => {
                write!(f, "step {i} has a malformed expect expectation: {m}")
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

    /// Structural validation, run by `from_str` at load and
    /// reused by the dry-run validator (`validate.rs`), which
    /// reports the error alongside its per-step findings
    /// instead of stopping at it. Returns the first structural
    /// error found.
    pub fn validate(&self) -> Result<(), PlanError> {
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
            if let Some(id) = &step.id {
                if id.trim().is_empty() {
                    return Err(PlanError::InvalidId(i));
                }
            }
        }
        // Ids must be unique: depends_on names a step by id, so a
        // duplicate would make every edge to that id ambiguous.
        let mut id_index: HashMap<&str, usize> = HashMap::new();
        for (i, step) in self.steps.iter().enumerate() {
            if let Some(id) = &step.id {
                if let Some(&first) = id_index.get(id.as_str()) {
                    return Err(PlanError::DuplicateId(id.clone(), first, i));
                }
                id_index.insert(id.as_str(), i);
            }
        }
        // Dependency edges: each entry must name a real step exactly
        // once. An unknown id is rejected here, before anything runs,
        // rather than surfacing as a step that waits forever.
        for (i, step) in self.steps.iter().enumerate() {
            let mut seen: Vec<&str> = Vec::new();
            for dep in &step.depends_on {
                if dep.trim().is_empty() {
                    return Err(PlanError::InvalidDependency(i));
                }
                if seen.contains(&dep.as_str()) {
                    return Err(PlanError::DuplicateDependency(i, dep.clone()));
                }
                seen.push(dep.as_str());
                if !id_index.contains_key(dep.as_str()) {
                    return Err(PlanError::UnknownDependency(i, dep.clone()));
                }
            }
        }
        // Conditions: a step may only condition on a step it
        // directly depends on, for the same reason a reference
        // requires the edge — the named step must have settled
        // before this step is decided, and the trace should
        // name the step whose outcome decided it. Unlike a
        // reference, the condition step need not appear earlier
        // in the file: a bare depends_on may point at a later
        // step, and the condition is an annotation on that
        // edge, evaluated whenever the edge settles.
        for (i, step) in self.steps.iter().enumerate() {
            if let Some(condition) = &step.when {
                if condition.step.trim().is_empty() {
                    return Err(PlanError::InvalidCondition(
                        i,
                        "when.step is empty; name the dependency whose outcome decides"
                            .to_string(),
                    ));
                }
                if condition.outcome.is_none() && condition.output_contains.is_none() {
                    return Err(PlanError::InvalidCondition(
                        i,
                        "when declares neither outcome nor output_contains; \
                         a condition that tests nothing always passes"
                            .to_string(),
                    ));
                }
                if let Some(needle) = &condition.output_contains {
                    if needle.is_empty() {
                        return Err(PlanError::InvalidCondition(
                            i,
                            "when.output_contains is empty; an empty substring \
                             matches every output"
                                .to_string(),
                        ));
                    }
                }
                match id_index.get(condition.step.as_str()) {
                    None => {
                        return Err(PlanError::UnknownConditionStep(
                            i,
                            condition.step.clone(),
                        ))
                    }
                    Some(&target) if target == i => {
                        return Err(PlanError::SelfConditionStep(
                            i,
                            condition.step.clone(),
                        ))
                    }
                    Some(_) if !step.depends_on.iter().any(|dep| dep == &condition.step) => {
                        return Err(PlanError::ConditionWithoutDependency(
                            i,
                            condition.step.clone(),
                        ))
                    }
                    Some(_) => {}
                }
            }
        }
        // Expectations: the shape is checked here so a
        // malformed one (no test declared, an empty or
        // repeated key list, has_keys beside a non-object
        // type) is rejected before anything runs, rather
        // than silently testing nothing at dispatch. Whether
        // a well-formed expectation holds is a runtime
        // outcome, exactly as for a condition.
        for (i, step) in self.steps.iter().enumerate() {
            if let Some(expectation) = &step.expect {
                if let Some(reason) = expectation.malformed_reason() {
                    return Err(PlanError::InvalidExpectation(i, reason));
                }
            }
        }
        // Output references: a step may only consume the output of
        // a step it directly depends on, listed earlier in the
        // file. The direct edge is what guarantees the referenced
        // step completed ok before this step is dispatched (or
        // this step is skipped); a transitive dependency is not
        // enough, because the skip reason and the trace should
        // name the step that actually fed this one. Earlier in
        // the file is required on top of the edge, even though a
        // bare depends_on may point at a later step, so a plan
        // reads top to bottom as data flow.
        let known_ids: Vec<&str> = id_index.keys().copied().collect();
        for (i, step) in self.steps.iter().enumerate() {
            let references = collect_references(&step.args, &known_ids)
                .map_err(|m| PlanError::InvalidOutputRef(i, m))?;
            for reference in references {
                let id = &reference.step_id;
                match id_index.get(id.as_str()) {
                    None => return Err(PlanError::UnknownOutputRef(i, id.clone())),
                    Some(&target) if target == i => {
                        return Err(PlanError::SelfOutputRef(i, id.clone()))
                    }
                    Some(&target) if target > i => {
                        return Err(PlanError::ForwardOutputRef(i, id.clone()))
                    }
                    Some(_) if !step.depends_on.iter().any(|dep| dep == id) => {
                        return Err(PlanError::OutputRefWithoutDependency(i, id.clone()))
                    }
                    Some(_) => {}
                }
            }
        }
        // One scheduling mode per plan. If any step declares
        // dependencies, the DAG decides order and a group name would
        // mean nothing; reject it instead of ignoring it.
        if self.has_dependencies() || self.has_conditions() {
            for (i, step) in self.steps.iter().enumerate() {
                if step.group.is_some() {
                    return Err(PlanError::MixedScheduling(i));
                }
            }
            self.check_acyclic(&id_index)?;
        }
        Ok(())
    }

    /// Depth-first cycle check over the dependency edges. On a cycle
    /// the error names the steps in the loop, in dependency order,
    /// with the first id repeated at the end (`a -> b -> a` reads
    /// "a depends on b, b depends on a"). A step that depends on
    /// itself is a cycle of one.
    fn check_acyclic(&self, id_index: &HashMap<&str, usize>) -> Result<(), PlanError> {
        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            Unvisited,
            InStack,
            Done,
        }
        fn visit(
            plan: &Plan,
            id_index: &HashMap<&str, usize>,
            marks: &mut [Mark],
            stack: &mut Vec<usize>,
            node: usize,
        ) -> Result<(), PlanError> {
            marks[node] = Mark::InStack;
            stack.push(node);
            for dep in &plan.steps[node].depends_on {
                let dep_idx = id_index[dep.as_str()];
                match marks[dep_idx] {
                    Mark::InStack => {
                        // The cycle is the stack slice from the
                        // dependency back to the current step, closed
                        // by naming the dependency again.
                        let start = stack.iter().position(|&n| n == dep_idx).unwrap_or(0);
                        let mut cycle: Vec<String> = stack[start..]
                            .iter()
                            .map(|&n| {
                                plan.steps[n]
                                    .id
                                    .clone()
                                    .unwrap_or_else(|| format!("step {n}"))
                            })
                            .collect();
                        cycle.push(dep.clone());
                        return Err(PlanError::DependencyCycle(cycle));
                    }
                    Mark::Unvisited => visit(plan, id_index, marks, stack, dep_idx)?,
                    Mark::Done => {}
                }
            }
            stack.pop();
            marks[node] = Mark::Done;
            Ok(())
        }
        let mut marks = vec![Mark::Unvisited; self.steps.len()];
        let mut stack: Vec<usize> = Vec::new();
        for i in 0..self.steps.len() {
            if marks[i] == Mark::Unvisited {
                visit(self, id_index, &mut marks, &mut stack, i)?;
            }
        }
        Ok(())
    }

    /// True when any step declares `depends_on`. Such a plan runs
    /// under dependency scheduling; a plan without dependencies
    /// keeps the group/barrier scheduling exactly as before.
    pub fn has_dependencies(&self) -> bool {
        self.steps.iter().any(|s| !s.depends_on.is_empty())
    }

    /// True when any step declares a `when` condition. A
    /// validated conditional plan always has dependencies too
    /// (each condition requires a direct edge); the runtime
    /// checks this as well so a plan built programmatically,
    /// skipping validation, still goes through the dependency
    /// scheduler and its condition decision instead of running
    /// a conditional step unconditionally in a batch.
    pub fn has_conditions(&self) -> bool {
        self.steps.iter().any(|s| s.when.is_some())
    }

    /// True when any step declares an `expect` expectation.
    /// Expectations need no dependency edge and do not
    /// change scheduling; this is for callers (validation
    /// listings, summaries) that report them.
    pub fn has_expectations(&self) -> bool {
        self.steps.iter().any(|s| s.expect.is_some())
    }

    /// True when any step's args contain an output reference. A
    /// validated plan with references always has dependencies too
    /// (each reference requires a direct edge); the runtime checks
    /// this as well so a plan built programmatically, skipping
    /// validation, still goes through the dependency scheduler
    /// and its resolution step instead of running a placeholder.
    pub fn has_references(&self) -> bool {
        self.steps.iter().any(|s| contains_reference(&s.args))
    }

    /// Dependency edges resolved to step indices: entry `i` lists the
    /// indices of the steps step `i` depends on, in declared order.
    /// Validation has already proven every id exists, so resolution
    /// cannot fail for a loaded plan.
    pub fn dependency_indices(&self) -> Vec<Vec<usize>> {
        let id_index: HashMap<&str, usize> = self
            .steps
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.id.as_deref().map(|id| (id, i)))
            .collect();
        self.steps
            .iter()
            .map(|s| {
                s.depends_on
                    .iter()
                    .filter_map(|dep| id_index.get(dep.as_str()).copied())
                    .collect()
            })
            .collect()
    }

    /// Partition step indices into execution batches. Consecutive
    /// steps carrying the same group name form one parallel batch;
    /// every other step is a batch of one (a sequential barrier).
    /// A group name that appears again after a barrier starts a new
    /// batch. Batches run in order; steps inside a batch run
    /// concurrently.
    ///
    /// This is the scheduling for plans without `depends_on`. A plan
    /// with dependencies is scheduled by its dependency graph
    /// instead, and validation rejects group names in such a plan.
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
