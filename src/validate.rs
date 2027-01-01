//! Plan validation: a dry run that executes nothing.
//!
//! `validate_plan` checks a plan against a tool registry and an
//! operator policy and reports everything that can be known
//! before the first step runs:
//!
//! - structural errors, by reusing the plan's own load-time
//!   validation (duplicate ids, unknown dependencies, dependency
//!   cycles, malformed or unlicensed output references, mixed
//!   group/dependency scheduling, empty tool names, zero
//!   timeouts);
//! - unknown tools, which the runtime would record as
//!   `unknown_tool` without running them;
//! - steps the policy gate would deny (a Write or Exec tool that
//!   is not allow-listed), counted as predicted denials;
//! - literal file-tool `path` arguments that would escape the
//!   workspace (`..` components, absolute paths outside it, and,
//!   when the workspace exists, symlink escapes, checked with the
//!   same sandbox resolution the tools use);
//! - missing or mistyped required arguments, and argument names
//!   the tool does not take (ignored at runtime, so a typo there
//!   is worth a warning);
//! - declared values the policy would clamp: `max_retries` above
//!   `max_retries_cap`, a `retry_backoff_ms` base (or a later
//!   exponential delay) above `max_backoff_ms`, a
//!   `run_command` `timeout_ms` above `command_timeout_ms`,
//!   and a step `max_output_bytes` above the policy cap (or
//!   `0`, asking for no cap). Clamps are warnings, not errors,
//!   matching the runtime: an over-asking plan still runs,
//!   with the operator's budget;
//! - a plan run budget the policy would clamp (`max_run_ms` /
//!   `max_tool_calls` declared above the policy ceiling, or
//!   `0` asking for no budget), and a budget the plan would
//!   exhaust: `max_tool_calls` below the step count predicts
//!   budget skips if every step becomes ready, declared
//!   retries that could spend past the cap warn as possible
//!   exhaustion, and a finite `max_run_ms` warns that steps
//!   dispatched after it elapses would be budget-skipped,
//!   with how many a runtime outcome validation cannot time;
//! - steps with output expectations (`expect` on the
//!   step's own tool output) are listed with their
//!   expectations; whether an expectation holds depends on
//!   the tool's runtime output, which validation does not
//!   predict, exactly as for a condition;
//! - conditional steps (`when` on a direct dependency) are
//!   listed with their conditions, and a step that both
//!   conditions on a non-ok outcome and references that
//!   step's output is warned about: references resolve only
//!   from `ok` outputs, so that step would skip at dispatch
//!   exactly when its condition passes. Whether a condition
//!   holds is a runtime outcome validation cannot predict;
//! - literal content already over the output cap: a
//!   `write_file` step whose literal `content` is larger than
//!   the effective `max_output_bytes`. The write itself is
//!   not capped (the cap limits stored tool output, not the
//!   file), but reading that content back, or passing it to a
//!   dependent by reference, would truncate it, and that is
//!   knowable before anything runs.
//!
//! Errors are the findings that mean a step would not run as
//! written (structural problems, unknown tools, predicted
//! denials, workspace escapes, bad required arguments);
//! warnings are findings where the plan would run but not
//! exactly as declared (clamps, inert backoffs, ignored
//! arguments, values that cannot be checked statically). The
//! CLI exits nonzero on errors and zero on warnings only.
//!
//! Nothing here executes a tool, spawns a process, or creates a
//! file or directory. In particular the workspace is never
//! created: when it does not exist yet, path checks are lexical
//! (`..` and absolute-path checks against where the workspace
//! would be) and symlink escapes cannot be checked, which the
//! report says. A path that comes from an earlier step's output
//! (an output reference) is likewise not knowable statically;
//! it is reported as unverifiable, and the runtime applies the
//! same policy gate and sandbox to the substituted value at
//! dispatch. Validation also cannot predict runtime failures:
//! a file that does not exist yet, a command that exits
//! nonzero, a search with no matches feeding a reference path,
//! or a step timing out are all runtime outcomes, not
//! validation findings.

use crate::budget::effective_budget;
use crate::condition::{Condition, ConditionOutcome};
use crate::expect::Expectation;
use crate::output::effective_cap;
use crate::plan::Plan;
use crate::policy::{Permission, Policy};
use crate::refs::{collect_references, contains_reference};
use crate::retry::RetryConfig;
use crate::sandbox::Sandbox;
use crate::tools::ToolRegistry;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

/// How much a finding matters. Errors mean a step would not run
/// as written; warnings mean it would run, but not exactly as
/// declared, or that part of it cannot be checked statically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

/// What kind of finding an issue is, for callers that want to
/// filter or count by kind rather than parse messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    /// The plan's own structural validation failed (duplicate
    /// ids, unknown dependency, cycle, bad output reference,
    /// mixed scheduling, malformed JSON).
    Structural,
    /// The policy itself cannot run as written (for example
    /// `max_workers: 0`).
    Policy,
    /// A policy allow-list entry names an unknown tool, or a
    /// tool of the wrong permission level, so it has no effect.
    IneffectiveAllowList,
    /// The step names a tool that is not in the registry.
    UnknownTool,
    /// The policy gate would deny the step: a Write or Exec
    /// tool that is not allow-listed.
    PolicyDenied,
    /// A literal `path` argument would escape the workspace;
    /// the sandbox would deny the step.
    WorkspaceEscape,
    /// A required argument is missing or has the wrong type
    /// (error), or an argument the tool does not take, or an
    /// optional argument of the wrong type, would be ignored
    /// (warning).
    BadArgs,
    /// Declared `max_retries` exceeds the policy cap and would
    /// be clamped.
    RetryClamped,
    /// Declared `retry_backoff_ms`, or a later exponential
    /// delay, exceeds the policy cap and would be clamped.
    BackoffClamped,
    /// `retry_backoff_ms` is declared without `max_retries`, so
    /// it implies no retry and has no effect.
    InertBackoff,
    /// A `run_command` `timeout_ms` exceeds the policy ceiling
    /// and would be clamped to it.
    TimeoutClamped,
    /// A step `max_output_bytes` exceeds the policy cap (or
    /// is `0`, asking for no cap) and would be clamped to it.
    OutputCapClamped,
    /// A literal `write_file` `content` is larger than the
    /// effective output cap: the write writes it whole, but
    /// reading it back or passing it by reference would
    /// truncate it.
    OutputTruncationLikely,
    /// A plan-declared run budget (`max_run_ms` or
    /// `max_tool_calls`) exceeds the policy ceiling (or is
    /// `0`, asking for no budget) and would be clamped to it.
    BudgetClamped,
    /// The effective run budget would, or could, refuse
    /// steps: `max_tool_calls` below the step count, declared
    /// retries that could spend past it, or a finite
    /// `max_run_ms` after which dispatched steps are
    /// budget-skipped. Refused steps are recorded
    /// `skipped_budget` with reason `budget_exhausted`.
    BudgetExhaustionLikely,
    /// A conditional step references the output of its
    /// condition step while conditioning on that step ending
    /// non-ok (or on text its output contains, which a
    /// failed command's kept output can satisfy):
    /// references resolve only from `ok` outputs, so the
    /// step would be skipped at dispatch exactly when its
    /// condition passes.
    ConditionReference,
    /// Part of the plan cannot be checked statically: a value
    /// substituted from an earlier step's output, an absolute
    /// path with no workspace to check against, or symlink
    /// escapes in a workspace that does not exist yet.
    Unverifiable,
}

impl IssueKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            IssueKind::Structural => "structural",
            IssueKind::Policy => "policy",
            IssueKind::IneffectiveAllowList => "ineffective_allow_list",
            IssueKind::UnknownTool => "unknown_tool",
            IssueKind::PolicyDenied => "policy_denied",
            IssueKind::WorkspaceEscape => "workspace_escape",
            IssueKind::BadArgs => "bad_args",
            IssueKind::RetryClamped => "retry_clamped",
            IssueKind::BackoffClamped => "backoff_clamped",
            IssueKind::InertBackoff => "inert_backoff",
            IssueKind::TimeoutClamped => "timeout_clamped",
            IssueKind::OutputCapClamped => "output_cap_clamped",
            IssueKind::OutputTruncationLikely => "output_truncation_likely",
            IssueKind::BudgetClamped => "budget_clamped",
            IssueKind::BudgetExhaustionLikely => "budget_exhaustion_likely",
            IssueKind::ConditionReference => "condition_reference",
            IssueKind::Unverifiable => "unverifiable",
        }
    }
}

/// One validation finding. `step` is the step index when the
/// finding belongs to a step; plan- and policy-level findings
/// leave it unset.
#[derive(Debug, Clone, Serialize)]
pub struct ValidationIssue {
    pub severity: Severity,
    pub kind: IssueKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub message: String,
}

/// One conditional step in a validation report: where it
/// sits and the condition it declares, as authored. Whether
/// the condition holds is a runtime outcome; validation
/// reports the structure, not a prediction.
#[derive(Debug, Clone, Serialize)]
pub struct ConditionalStep {
    pub step: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub tool: String,
    pub condition: Condition,
}

/// One step with an output expectation in a validation
/// report: where it sits and the expectation it declares,
/// as authored. Whether the expectation holds is a runtime
/// outcome; validation reports the structure, not a
/// prediction.
#[derive(Debug, Clone, Serialize)]
pub struct ExpectationStep {
    pub step: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub tool: String,
    pub expectation: Expectation,
}

/// The result of a dry run: the plan's shape, the predicted
/// denials, and every issue found, in a deterministic order
/// (structural and policy findings first, then per-step
/// findings in step order).
#[derive(Debug, Clone, Serialize)]
pub struct ValidationReport {
    pub plan_name: String,
    pub step_count: usize,
    /// `dependency` when any step declares `depends_on`,
    /// `parallel_groups` when steps carry group names, else
    /// `sequential`.
    pub scheduling: String,
    /// Widest set of steps that could run at once, before the
    /// worker-pool cap: for a dependency plan, the largest
    /// number of steps at one dependency level; for a group
    /// plan, the largest batch. `0` when the dependency graph
    /// is invalid (cycle, unknown or duplicate ids), because
    /// no honest width exists then.
    pub parallel_width: usize,
    /// Number of sequential stages: for a dependency plan, the
    /// longest dependency chain; for a group plan, the number
    /// of batches (a barrier step is a batch of one). `0` on an
    /// invalid dependency graph, as for the width.
    pub depth: usize,
    pub max_workers: usize,
    /// `parallel_width` capped by the policy pool:
    /// `min(parallel_width, max_workers)`.
    pub effective_parallelism: usize,
    pub read_only_steps: usize,
    pub write_steps: usize,
    pub exec_steps: usize,
    pub unknown_tool_steps: usize,
    /// Steps the runtime would record as `denied` without
    /// running them, as far as that is knowable statically: a
    /// policy-gate denial or a workspace escape in a literal
    /// path. A step that would be denied both ways counts once,
    /// as it would be denied once.
    pub predicted_denials: usize,
    /// The effective run budget, after the plan's declaration
    /// is clamped to policy (`0` on an axis means unlimited
    /// there). On malformed plan JSON these are the policy
    /// values, the only budget knowable.
    pub budget_max_run_ms: u64,
    pub budget_max_tool_calls: usize,
    /// Steps that would be budget-skipped on the tool-call
    /// axis if every step becomes ready and succeeds first
    /// try: `step_count - budget_max_tool_calls` when the cap
    /// is finite and below the step count, else `0`. A
    /// dependency or condition skip can lower the
    /// budget-skip count (that step was never dispatched),
    /// and spent retries or an
    /// elapsed `max_run_ms` can raise it; both are runtime
    /// outcomes, named in the warning.
    pub predicted_budget_skips: usize,
    /// Steps declaring a `when` condition, and each such
    /// step with its condition as authored, in step order.
    /// The conditions' structure (known step, direct
    /// dependency, a test declared) is checked structurally;
    /// whether each holds depends on the named step's
    /// runtime outcome, which validation does not predict.
    /// Policy and sandbox predictions still apply to the
    /// step as written, for the case where its condition
    /// passes.
    pub conditional_steps: usize,
    pub conditions: Vec<ConditionalStep>,
    /// Steps declaring an `expect` expectation, and each
    /// such step with its expectation as authored, in step
    /// order. The expectations' structure (a test declared,
    /// keys well-formed, no contradiction) is checked
    /// structurally; whether each holds depends on the
    /// tool's runtime output, which validation does not
    /// predict. Policy and sandbox predictions still apply
    /// to the step as written.
    pub expectation_steps: usize,
    pub expectations: Vec<ExpectationStep>,
    pub error_count: usize,
    pub warning_count: usize,
    pub issues: Vec<ValidationIssue>,
}

impl ValidationReport {
    /// True when there are no errors. Warnings alone still pass:
    /// the plan would run, with the clamps and caveats named.
    pub fn is_ok(&self) -> bool {
        self.error_count == 0
    }

    pub fn errors(&self) -> impl Iterator<Item = &ValidationIssue> {
        self.issues.iter().filter(|i| i.severity == Severity::Error)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &ValidationIssue> {
        self.issues
            .iter()
            .filter(|i| i.severity == Severity::Warning)
    }

    /// The report as pretty JSON, the CLI's `--json` form.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    /// The report as plain text, in the style of `anvil report`.
    /// `source` names where the plan came from (a file path).
    pub fn render(&self, source: &str) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "anvil validate: {source}");
        let name = if self.plan_name.is_empty() {
            "(unnamed)"
        } else {
            &self.plan_name
        };
        let _ = writeln!(
            out,
            "plan '{name}': {} steps, scheduling {}, parallel width {} \
             (effective {} on max_workers {}), depth {}",
            self.step_count,
            self.scheduling,
            self.parallel_width,
            self.effective_parallelism,
            self.max_workers,
            self.depth
        );
        let _ = writeln!(
            out,
            "steps by permission: {} read_only, {} write, {} exec, {} unknown tool",
            self.read_only_steps, self.write_steps, self.exec_steps, self.unknown_tool_steps
        );
        let _ = writeln!(out, "predicted denials: {}", self.predicted_denials);
        // The budget line appears only when a budget is set,
        // so reports on unbudgeted plans render as before.
        if self.budget_max_run_ms > 0 || self.budget_max_tool_calls > 0 {
            let _ = writeln!(
                out,
                "run budget: max_run_ms {}, max_tool_calls {} \
                 (0 = unlimited on that axis); predicted budget skips: {}",
                self.budget_max_run_ms,
                self.budget_max_tool_calls,
                self.predicted_budget_skips
            );
        }
        // The conditional listing appears only when the plan
        // has conditional steps, so reports on other plans
        // render as before.
        if self.conditional_steps > 0 {
            let _ = writeln!(
                out,
                "conditional steps: {} (whether each condition holds is a \
                 runtime outcome; structure checked, outcome not predicted)",
                self.conditional_steps
            );
            for entry in &self.conditions {
                let label = match &entry.id {
                    Some(id) => format!("step {} ({}) {}", entry.step, id, entry.tool),
                    None => format!("step {} {}", entry.step, entry.tool),
                };
                let _ = writeln!(out, "  {label} when {}", entry.condition.describe());
            }
        }
        // The expectation listing appears only when the plan
        // has steps with expectations, so reports on other
        // plans render as before.
        if self.expectation_steps > 0 {
            let _ = writeln!(
                out,
                "steps with expectations: {} (whether each expectation holds is a \
                 runtime outcome; structure checked, outcome not predicted)",
                self.expectation_steps
            );
            for entry in &self.expectations {
                let label = match &entry.id {
                    Some(id) => format!("step {} ({}) {}", entry.step, id, entry.tool),
                    None => format!("step {} {}", entry.step, entry.tool),
                };
                let _ = writeln!(
                    out,
                    "  {label} expect {}",
                    entry.expectation.describe()
                );
            }
        }
        for (title, severity) in [("errors", Severity::Error), ("warnings", Severity::Warning)] {
            let _ = writeln!(out, "\n{title}:");
            let mut any = false;
            for issue in self.issues.iter().filter(|i| i.severity == severity) {
                any = true;
                let _ = writeln!(
                    out,
                    "  {} [{}] {}",
                    issue_label(issue),
                    issue.kind.as_str(),
                    issue.message
                );
            }
            if !any {
                let _ = writeln!(out, "  (none)");
            }
        }
        let verdict = if self.is_ok() { "OK" } else { "INVALID" };
        let _ = writeln!(
            out,
            "\nresult: {verdict} - {} error(s), {} warning(s); nothing was executed",
            self.error_count, self.warning_count
        );
        out
    }
}

fn issue_label(issue: &ValidationIssue) -> String {
    match (issue.step, &issue.id, &issue.tool) {
        (Some(step), Some(id), Some(tool)) => format!("step {step} ({id}) {tool}"),
        (Some(step), None, Some(tool)) => format!("step {step} {tool}"),
        (Some(step), _, None) => format!("step {step}"),
        (None, _, _) => "plan".to_string(),
    }
}

/// How literal paths are checked against the workspace.
/// Validation never creates the workspace, so an existing
/// workspace gets full sandbox resolution (symlinks included)
/// and a not-yet-existing one gets lexical checks against where
/// it would be.
enum WorkspaceCheck {
    /// No workspace given: relative paths without `..` are
    /// inside by construction; absolute paths cannot be judged.
    None,
    /// The workspace exists: resolve through the real sandbox.
    Existing(Sandbox),
    /// The workspace does not exist yet: lexical checks against
    /// this absolute root; symlink escapes are unknowable.
    Lexical(PathBuf),
}

/// Absolute, `.`-folded form of `path`, without touching the
/// filesystem. `..` components are kept (callers reject them
/// before relying on the result).
fn absolute_lexical(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            c => out.push(c.as_os_str()),
        }
    }
    out
}

/// Validate plan JSON text. Unlike `Plan::from_str`, which
/// stops at the first structural error, this parses the plan
/// without structural validation first so the report can carry
/// the structural error alongside the per-step findings
/// (unknown tools, predicted denials, clamps) in one pass.
/// Malformed JSON is a single structural error with no steps.
pub fn validate_plan_text(
    text: &str,
    registry: &ToolRegistry,
    policy: &Policy,
    workspace: Option<&Path>,
) -> ValidationReport {
    match serde_json::from_str::<Plan>(text) {
        Ok(plan) => validate_plan(&plan, registry, policy, workspace),
        Err(e) => {
            let mut report = empty_report(policy);
            report.issues.push(ValidationIssue {
                severity: Severity::Error,
                kind: IssueKind::Structural,
                step: None,
                id: None,
                tool: None,
                message: format!("invalid plan JSON: {e}"),
            });
            finish(&mut report);
            report
        }
    }
}

fn empty_report(policy: &Policy) -> ValidationReport {
    ValidationReport {
        plan_name: String::new(),
        step_count: 0,
        scheduling: "sequential".to_string(),
        parallel_width: 0,
        depth: 0,
        max_workers: policy.max_workers,
        effective_parallelism: 0,
        read_only_steps: 0,
        write_steps: 0,
        exec_steps: 0,
        unknown_tool_steps: 0,
        predicted_denials: 0,
        budget_max_run_ms: policy.max_run_ms,
        budget_max_tool_calls: policy.max_tool_calls,
        predicted_budget_skips: 0,
        conditional_steps: 0,
        conditions: Vec::new(),
        expectation_steps: 0,
        expectations: Vec::new(),
        error_count: 0,
        warning_count: 0,
        issues: Vec::new(),
    }
}

fn finish(report: &mut ValidationReport) {
    report.error_count = report.errors().count();
    report.warning_count = report.warnings().count();
    report.effective_parallelism = report.parallel_width.min(report.max_workers);
}

/// Validate a parsed plan against a registry and a policy,
/// executing nothing. `workspace` is where file-tool paths
/// would resolve; pass `None` to check paths lexically only.
/// The workspace is never created.
pub fn validate_plan(
    plan: &Plan,
    registry: &ToolRegistry,
    policy: &Policy,
    workspace: Option<&Path>,
) -> ValidationReport {
    let mut report = empty_report(policy);
    report.plan_name = plan.name.clone();
    report.step_count = plan.steps.len();
    report.scheduling = if plan.has_dependencies() || plan.has_conditions() {
        "dependency".to_string()
    } else if plan.steps.iter().any(|s| s.group.is_some()) {
        "parallel_groups".to_string()
    } else {
        "sequential".to_string()
    };
    let (width, depth) = parallel_shape(plan);
    report.parallel_width = width;
    report.depth = depth;

    let mut push = |report: &mut ValidationReport,
                    severity: Severity,
                    kind: IssueKind,
                    step: Option<usize>,
                    message: String| {
        let (id, tool) = match step {
            Some(i) => (
                plan.steps.get(i).and_then(|s| s.id.clone()),
                plan.steps.get(i).map(|s| s.tool.clone()),
            ),
            None => (None, None),
        };
        report.issues.push(ValidationIssue {
            severity,
            kind,
            step,
            id,
            tool,
            message,
        });
    };

    // Structural errors, reused from plan loading. This is the
    // first structural error only (that is what load reports);
    // the per-step checks below still run, so one validate pass
    // shows more than one fix at a time.
    if let Err(e) = plan.validate() {
        push(
            &mut report,
            Severity::Error,
            IssueKind::Structural,
            None,
            e.to_string(),
        );
    }
    // The policy itself, and allow-list entries that can never
    // take effect (a typo'd tool name would otherwise surface
    // only as a denial at run time).
    if let Err(e) = policy.validate() {
        push(&mut report, Severity::Error, IssueKind::Policy, None, e);
    }
    for (list_name, names, wanted) in [
        ("allow_write", &policy.allow_write, Permission::Write),
        ("allow_exec", &policy.allow_exec, Permission::Exec),
    ] {
        let mut sorted: Vec<&String> = names.iter().collect();
        sorted.sort();
        for name in sorted {
            match registry.get(name) {
                None => push(
                    &mut report,
                    Severity::Warning,
                    IssueKind::IneffectiveAllowList,
                    None,
                    format!(
                        "policy {list_name} names unknown tool '{name}'; the entry has no effect"
                    ),
                ),
                Some(tool) if tool.spec().permission != wanted => push(
                    &mut report,
                    Severity::Warning,
                    IssueKind::IneffectiveAllowList,
                    None,
                    format!(
                        "policy {list_name} names '{name}', which is a {} tool, not {}; \
                         the entry has no effect",
                        tool.spec().permission.as_str(),
                        wanted.as_str()
                    ),
                ),
                Some(_) => {}
            }
        }
    }

    // Workspace setup for path checks. Never creates anything:
    // an existing directory is opened read-only through the
    // sandbox, a missing one is checked lexically and said so.
    let workspace_check = match workspace {
        None => WorkspaceCheck::None,
        Some(path) if path.is_dir() => match Sandbox::existing(path) {
            Ok(sandbox) => WorkspaceCheck::Existing(sandbox),
            Err(e) => {
                push(
                    &mut report,
                    Severity::Warning,
                    IssueKind::Unverifiable,
                    None,
                    format!(
                        "workspace {} cannot be resolved ({e}); \
                         path checks are lexical only",
                        path.display()
                    ),
                );
                WorkspaceCheck::Lexical(absolute_lexical(path))
            }
        },
        Some(path) if path.exists() => {
            push(
                &mut report,
                Severity::Error,
                IssueKind::Structural,
                None,
                format!(
                    "workspace {} exists and is not a directory; a run would fail to open it",
                    path.display()
                ),
            );
            WorkspaceCheck::Lexical(absolute_lexical(path))
        }
        Some(path) => {
            push(
                &mut report,
                Severity::Warning,
                IssueKind::Unverifiable,
                None,
                format!(
                    "workspace {} does not exist yet; validate did not create it, \
                     so symlink escapes cannot be checked",
                    path.display()
                ),
            );
            WorkspaceCheck::Lexical(absolute_lexical(path))
        }
    };

    let known_ids: Vec<&str> = plan
        .steps
        .iter()
        .filter_map(|s| s.id.as_deref())
        .collect();
    let mut denied_steps: HashSet<usize> = HashSet::new();
    // Each distinct tool's spec is built once, and each
    // distinct literal path is resolved once: a 500-step plan
    // names a handful of tools and repeats paths, and sandbox
    // resolution canonicalizes on the filesystem. The
    // workspace cannot change under validation (nothing here
    // writes to it), so a cached verdict stays true for the
    // whole pass.
    let mut specs: Vec<crate::tools::ToolSpec> = Vec::new();
    let mut spec_index: HashMap<&str, Option<usize>> = HashMap::new();
    for step in &plan.steps {
        spec_index.entry(step.tool.as_str()).or_insert_with(|| {
            registry.get(&step.tool).map(|tool| {
                specs.push(tool.spec());
                specs.len() - 1
            })
        });
    }
    let mut path_verdicts: HashMap<String, PathVerdict> = HashMap::new();

    for (i, step) in plan.steps.iter().enumerate() {
        let spec = spec_index[step.tool.as_str()].map(|idx| &specs[idx]);
        match spec {
            None => {
                report.unknown_tool_steps += 1;
                push(
                    &mut report,
                    Severity::Error,
                    IssueKind::UnknownTool,
                    Some(i),
                    format!(
                        "unknown tool '{}'; no such tool is registered, \
                         so the step would be recorded unknown_tool and not run",
                        step.tool
                    ),
                );
            }
            Some(spec) => {
                match spec.permission {
                    Permission::ReadOnly => report.read_only_steps += 1,
                    Permission::Write => report.write_steps += 1,
                    Permission::Exec => report.exec_steps += 1,
                }
                if !policy.allows(&step.tool, spec.permission) {
                    denied_steps.insert(i);
                    let list = match spec.permission {
                        Permission::Write => "allow_write",
                        _ => "allow_exec",
                    };
                    push(
                        &mut report,
                        Severity::Error,
                        IssueKind::PolicyDenied,
                        Some(i),
                        format!(
                            "{} tool '{}' is not in policy {list}; \
                             the step would be denied and not run",
                            spec.permission.as_str(),
                            step.tool
                        ),
                    );
                }
                check_args(
                    &mut report,
                    &mut push,
                    i,
                    step,
                    spec,
                    &workspace_check,
                    &mut denied_steps,
                    &mut path_verdicts,
                );
            }
        }
        check_clamps(&mut report, &mut push, i, step, policy);
        // Values substituted from earlier outputs are runtime
        // data. The reference's shape was checked structurally;
        // what it will contain (a path, a type, a missing field)
        // cannot be known until the feeding step has run.
        if contains_reference(&step.args) {
            let feeders = collect_references(&step.args, &known_ids)
                .map(|refs| {
                    let mut ids: Vec<String> = Vec::new();
                    for r in refs {
                        if !ids.contains(&r.step_id) {
                            ids.push(r.step_id);
                        }
                    }
                    ids
                })
                .unwrap_or_default();
            let from = if feeders.is_empty() {
                String::new()
            } else {
                format!(" from step(s) {}", feeders.join(", "))
            };
            push(
                &mut report,
                Severity::Warning,
                IssueKind::Unverifiable,
                Some(i),
                format!(
                    "args contain output reference(s){from}; substituted values \
                     are only known at runtime and will pass the policy gate, \
                     sandbox, and argument checks then, not in this dry run"
                ),
            );
        }
    }

    check_conditions(&mut report, &mut push, plan, &known_ids);
    check_expectations(&mut report, plan);
    check_budget(&mut report, &mut push, plan, policy);

    report.predicted_denials = denied_steps.len();
    finish(&mut report);
    report
}

/// Argument-shape and literal-path checks for one step whose
/// tool is known. A value that is an output-reference object, or
/// a template string, counts as present with unknown type: the
/// reference warning covers it, and the runtime checks the
/// substituted value.
#[allow(clippy::too_many_arguments)]
fn check_args(
    report: &mut ValidationReport,
    push: &mut impl FnMut(&mut ValidationReport, Severity, IssueKind, Option<usize>, String),
    i: usize,
    step: &crate::plan::ToolCall,
    spec: &crate::tools::ToolSpec,
    workspace_check: &WorkspaceCheck,
    denied_steps: &mut HashSet<usize>,
    path_verdicts: &mut HashMap<String, PathVerdict>,
) {
    // Args omitted entirely arrive as null and mean "no args",
    // exactly as the tools read them. Args that are a whole
    // reference object are replaced wholesale at dispatch, so
    // nothing about their fields is knowable here.
    let args = match &step.args {
        Value::Null => None,
        Value::Object(map) if map.contains_key("$from_step") => return,
        Value::Object(map) => Some(map),
        other => {
            push(
                report,
                Severity::Error,
                IssueKind::BadArgs,
                Some(i),
                format!(
                    "args must be a JSON object, got {}; the step would fail \
                     with bad arguments and not run",
                    json_kind(other)
                ),
            );
            return;
        }
    };
    let get = |name: &str| args.and_then(|map| map.get(name));

    for arg in &spec.args {
        match get(arg.name) {
            None => {
                if arg.required {
                    push(
                        report,
                        Severity::Error,
                        IssueKind::BadArgs,
                        Some(i),
                        format!(
                            "missing required argument '{}' for {}; \
                             the step would fail with bad arguments and not run",
                            arg.name, spec.name
                        ),
                    );
                }
            }
            Some(value) => {
                if is_reference_value(value) {
                    continue;
                }
                if !type_matches(arg.kind, value) {
                    if arg.required {
                        push(
                            report,
                            Severity::Error,
                            IssueKind::BadArgs,
                            Some(i),
                            format!(
                                "argument '{}' for {} must be a {}, got {}; \
                                 the step would fail with bad arguments and not run",
                                arg.name,
                                spec.name,
                                arg.kind,
                                json_kind(value)
                            ),
                        );
                    } else {
                        push(
                            report,
                            Severity::Warning,
                            IssueKind::BadArgs,
                            Some(i),
                            format!(
                                "optional argument '{}' for {} must be a {}, got {}; \
                                 the tool would ignore it and use its default",
                                arg.name,
                                spec.name,
                                arg.kind,
                                json_kind(value)
                            ),
                        );
                    }
                    continue;
                }
                if arg.name == "path" {
                    if let Some(path) = value.as_str() {
                        check_path(
                            report,
                            push,
                            i,
                            path,
                            workspace_check,
                            denied_steps,
                            path_verdicts,
                        );
                    }
                }
            }
        }
    }
    // Argument names the tool does not take are ignored at
    // runtime; a typo'd optional argument would otherwise fail
    // silently.
    if let Some(map) = args {
        for key in map.keys() {
            if !spec.args.iter().any(|arg| arg.name == key.as_str()) {
                push(
                    report,
                    Severity::Warning,
                    IssueKind::BadArgs,
                    Some(i),
                    format!(
                        "argument '{key}' is not taken by {}; \
                         it would be ignored at runtime",
                        spec.name
                    ),
                );
            }
        }
    }
}

fn is_reference_value(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.contains_key("$from_step"),
        Value::String(text) => text.contains("{{"),
        _ => false,
    }
}

fn type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_u64().is_some() || value.as_i64().is_some(),
        _ => true,
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// The verdict on one literal path, cached per distinct path
/// for the whole validation pass (see `validate_plan`).
#[derive(Clone)]
enum PathVerdict {
    Inside,
    Escape(String),
    Unverifiable(String),
}

/// One literal `path` argument against the workspace. Mirrors
/// the sandbox's verdicts without executing anything: `..` is
/// always an escape, an absolute path must land inside the
/// workspace, and an existing workspace also gets the symlink
/// check through the real sandbox resolution.
fn check_path(
    report: &mut ValidationReport,
    push: &mut impl FnMut(&mut ValidationReport, Severity, IssueKind, Option<usize>, String),
    i: usize,
    path: &str,
    workspace_check: &WorkspaceCheck,
    denied_steps: &mut HashSet<usize>,
    path_verdicts: &mut HashMap<String, PathVerdict>,
) {
    let verdict = path_verdicts
        .entry(path.to_string())
        .or_insert_with(|| path_verdict(path, workspace_check))
        .clone();
    match verdict {
        PathVerdict::Inside => {}
        PathVerdict::Escape(message) => {
            denied_steps.insert(i);
            push(
                report,
                Severity::Error,
                IssueKind::WorkspaceEscape,
                Some(i),
                message,
            );
        }
        PathVerdict::Unverifiable(message) => {
            push(
                report,
                Severity::Warning,
                IssueKind::Unverifiable,
                Some(i),
                message,
            );
        }
    }
}

fn path_verdict(path: &str, workspace_check: &WorkspaceCheck) -> PathVerdict {
    if path.is_empty() {
        return PathVerdict::Escape(
            "empty path; the sandbox would deny the step".to_string(),
        );
    }
    if Path::new(path)
        .components()
        .any(|c| c == Component::ParentDir)
    {
        return PathVerdict::Escape(format!(
            "path traversal rejected: {path}; \
             the sandbox would deny the step and it would not run"
        ));
    }
    let candidate = Path::new(path);
    match workspace_check {
        WorkspaceCheck::Existing(sandbox) => {
            // The same resolution the file tools run, read-only:
            // catches absolute escapes and symlink escapes.
            // list_dir/search_text treat "." as the root itself
            // and never call resolve for it, so neither do we.
            if path == "." {
                return PathVerdict::Inside;
            }
            match sandbox.resolve(path) {
                Ok(_) => PathVerdict::Inside,
                Err(e) => PathVerdict::Escape(format!(
                    "{e}; the sandbox would deny the step and it would not run"
                )),
            }
        }
        WorkspaceCheck::Lexical(root) => {
            if candidate.is_absolute() && !absolute_lexical(candidate).starts_with(root) {
                PathVerdict::Escape(format!(
                    "path escapes workspace: {path}; \
                     the sandbox would deny the step and it would not run"
                ))
            } else {
                PathVerdict::Inside
            }
        }
        WorkspaceCheck::None => {
            if candidate.is_absolute() {
                PathVerdict::Unverifiable(format!(
                    "absolute path {path} cannot be checked without a workspace; \
                     it would be denied unless it lies inside the workspace"
                ))
            } else {
                PathVerdict::Inside
            }
        }
    }
}

/// Declared retry/backoff/timeout values against the policy
/// caps. Every clamp the runtime would apply silently is a
/// warning here, with both numbers named.
fn check_clamps(
    report: &mut ValidationReport,
    push: &mut impl FnMut(&mut ValidationReport, Severity, IssueKind, Option<usize>, String),
    i: usize,
    step: &crate::plan::ToolCall,
    policy: &Policy,
) {
    // Only run_command enforces a timeout today, so only its
    // clamp is reported; a timeout on another tool is accepted
    // and bounded by that tool's own caps, as at runtime.
    if step.tool == "run_command" {
        if let Some(timeout) = step.timeout_ms {
            if timeout > policy.command_timeout_ms {
                push(
                    report,
                    Severity::Warning,
                    IssueKind::TimeoutClamped,
                    Some(i),
                    format!(
                        "timeout_ms {timeout} exceeds policy command_timeout_ms {}; \
                         the effective timeout would be {} ms",
                        policy.command_timeout_ms, policy.command_timeout_ms
                    ),
                );
            }
        }
    }
    if let Some(declared) = step.max_retries {
        if declared > policy.max_retries_cap {
            let disabled = if policy.max_retries_cap == 0 {
                " (retries are disabled by policy)"
            } else {
                ""
            };
            push(
                report,
                Severity::Warning,
                IssueKind::RetryClamped,
                Some(i),
                format!(
                    "max_retries {declared} exceeds policy max_retries_cap {}; \
                     the step would run with at most {} extra attempt(s){disabled}",
                    policy.max_retries_cap, policy.max_retries_cap
                ),
            );
        }
    }
    match (step.max_retries, step.retry_backoff_ms) {
        (Some(retries), Some(base)) if retries > 0 => {
            if base > policy.max_backoff_ms {
                push(
                    report,
                    Severity::Warning,
                    IssueKind::BackoffClamped,
                    Some(i),
                    format!(
                        "retry_backoff_ms {base} exceeds policy max_backoff_ms {}; \
                         the base delay, and every exponential delay after it, \
                         would be capped at {} ms",
                        policy.max_backoff_ms, policy.max_backoff_ms
                    ),
                );
            } else {
                // The base fits, but a later exponential delay
                // may still hit the cap; name the first one.
                let effective = RetryConfig::effective(step, policy);
                // By retry 65 the exponential factor has
                // saturated, so no later retry can newly hit
                // the cap; checking further would only spin on
                // a huge declared retry count.
                for retry in 1..=effective.max_retries.min(65) {
                    let uncapped = effective
                        .base_backoff_ms
                        .saturating_mul(1u64.checked_shl(retry - 1).unwrap_or(u64::MAX));
                    if uncapped > policy.max_backoff_ms {
                        push(
                            report,
                            Severity::Warning,
                            IssueKind::BackoffClamped,
                            Some(i),
                            format!(
                                "the backoff before retry {retry} would be {uncapped} ms \
                                 uncapped; policy max_backoff_ms {} caps it at {} ms",
                                policy.max_backoff_ms, policy.max_backoff_ms
                            ),
                        );
                        break;
                    }
                }
            }
        }
        (_, Some(base)) => {
            push(
                report,
                Severity::Warning,
                IssueKind::InertBackoff,
                Some(i),
                format!(
                    "retry_backoff_ms {base} is declared without max_retries; \
                     a backoff alone implies no retry and would have no effect"
                ),
            );
        }
        _ => {}
    }
    // A step may tighten the stored-output cap for itself but
    // never widen it past policy, and `0` (asking for no cap)
    // is an over-ask like any larger number: only the operator
    // disables the cap, in the policy. Tightening under a
    // policy cap, and any positive declaration under an
    // uncapped (`0`) policy, runs as declared and is not
    // reported.
    if let Some(declared) = step.max_output_bytes {
        if policy.max_output_bytes > 0
            && (declared == 0 || declared > policy.max_output_bytes)
        {
            let asked = if declared == 0 {
                "max_output_bytes 0 (no cap)".to_string()
            } else {
                format!("max_output_bytes {declared}")
            };
            push(
                report,
                Severity::Warning,
                IssueKind::OutputCapClamped,
                Some(i),
                format!(
                    "{asked} exceeds policy max_output_bytes {}; \
                     the step's stored output would be capped at {} bytes",
                    policy.max_output_bytes, policy.max_output_bytes
                ),
            );
        }
    }
    // Statically knowable truncation: a literal write_file
    // content larger than the effective cap. The cap limits
    // stored tool output, not the file, so this step writes
    // the content whole and its own small result is not
    // truncated; the warning is that reading the content
    // back, or passing it to a dependent by reference, would
    // truncate it at the cap. A templated or referenced
    // content is runtime data and is not judged here (the
    // unverifiable-reference warning covers it).
    if step.tool == "write_file" {
        let cap = effective_cap(step, policy);
        if cap > 0 {
            if let Some(content) = step
                .args
                .get("content")
                .and_then(|value| value.as_str())
                .filter(|text| !text.contains("{{"))
            {
                if content.len() > cap {
                    push(
                        report,
                        Severity::Warning,
                        IssueKind::OutputTruncationLikely,
                        Some(i),
                        format!(
                            "literal content is {} bytes, over the effective \
                             max_output_bytes {cap}; the write itself writes it \
                             whole (the cap limits stored tool output, not the \
                             file), but reading it back or passing it by \
                             reference would truncate it at {cap} bytes",
                            content.len()
                        ),
                    );
                }
            }
        }
    }
}


/// Conditional steps: list each `when` as authored, and warn
/// on the one structural trap a condition can set for
/// itself — referencing the condition step's output while
/// conditioning on it ending non-ok. References resolve
/// only from `ok` outputs, so such a step passes its
/// condition and then skips at dispatch on the missing
/// output, never running in the case it was written for.
/// The same holds in weaker form for `output_contains`
/// without an `ok` outcome: a failed command's kept output
/// can contain the text, and the reference still cannot
/// resolve from it. Whether a condition holds is not
/// predicted here; the named step's outcome is runtime
/// data, exactly like a substituted reference value.
fn check_conditions(
    report: &mut ValidationReport,
    push: &mut impl FnMut(&mut ValidationReport, Severity, IssueKind, Option<usize>, String),
    plan: &Plan,
    known_ids: &[&str],
) {
    for (i, step) in plan.steps.iter().enumerate() {
        let Some(condition) = &step.when else {
            continue;
        };
        report.conditions.push(ConditionalStep {
            step: i,
            id: step.id.clone(),
            tool: step.tool.clone(),
            condition: condition.clone(),
        });
        let references_condition_step = collect_references(&step.args, known_ids)
            .map(|refs| refs.iter().any(|r| r.step_id == condition.step))
            .unwrap_or(false);
        if !references_condition_step {
            continue;
        }
        match condition.outcome {
            Some(outcome) if outcome != ConditionOutcome::Ok => push(
                report,
                Severity::Warning,
                IssueKind::ConditionReference,
                Some(i),
                format!(
                    "args reference the output of step '{}', but the when \
                     condition passes only when '{}' ends {}; references \
                     resolve only from ok outputs, so this step would be \
                     skipped_dependency at dispatch exactly when its \
                     condition passes",
                    condition.step,
                    condition.step,
                    outcome.as_str()
                ),
            ),
            None if condition.output_contains.is_some() => push(
                report,
                Severity::Warning,
                IssueKind::ConditionReference,
                Some(i),
                format!(
                    "args reference the output of step '{}', but the when \
                     condition can pass on output '{}' produced while \
                     ending non-ok (a failed command's kept output); \
                     references resolve only from ok outputs, so this \
                     step would be skipped_dependency at dispatch in \
                     that case",
                    condition.step, condition.step
                ),
            ),
            _ => {}
        }
    }
    report.conditional_steps = report.conditions.len();
}

/// Steps with output expectations: list each `expect` as
/// authored. The structure (a test declared, keys
/// well-formed, `has_keys` not beside a non-object type)
/// is checked by the same loader validation reported
/// above as a structural error when malformed, with the
/// step still listed here; whether the expectation holds
/// depends on the tool's runtime output, which validation
/// does not predict — the policy and sandbox predictions
/// still apply to the step as written, for the case where
/// it runs.
fn check_expectations(report: &mut ValidationReport, plan: &Plan) {
    for (i, step) in plan.steps.iter().enumerate() {
        let Some(expectation) = &step.expect else {
            continue;
        };
        report.expectations.push(ExpectationStep {
            step: i,
            id: step.id.clone(),
            tool: step.tool.clone(),
            expectation: expectation.clone(),
        });
    }
    report.expectation_steps = report.expectations.len();
}

/// The plan's run budget against the policy ceilings, and
/// whether the effective budget would refuse steps. Clamps
/// and predicted exhaustion are warnings, not errors,
/// matching the runtime: an over-asking or over-long plan
/// still runs, with the operator's budget, and the steps it
/// refuses are recorded `skipped_budget` with reason
/// `budget_exhausted` rather than silently dropped. A plan
/// that tightens the budget under the policy ceiling, or
/// declares one under an unlimited policy, runs as declared
/// and is not warned about for the clamp.
fn check_budget(
    report: &mut ValidationReport,
    push: &mut impl FnMut(&mut ValidationReport, Severity, IssueKind, Option<usize>, String),
    plan: &Plan,
    policy: &Policy,
) {
    let budget = effective_budget(plan, policy);
    report.budget_max_run_ms = budget.max_run_ms;
    report.budget_max_tool_calls = budget.max_tool_calls;

    // Clamps, per axis: a declaration above a finite policy
    // ceiling, or `0` asking for no budget under one, runs
    // with the policy value.
    if let Some(declared) = plan.max_run_ms {
        if policy.max_run_ms > 0 && (declared == 0 || declared > policy.max_run_ms) {
            let asked = if declared == 0 {
                "max_run_ms 0 (no budget)".to_string()
            } else {
                format!("max_run_ms {declared}")
            };
            push(
                report,
                Severity::Warning,
                IssueKind::BudgetClamped,
                None,
                format!(
                    "plan {asked} exceeds policy max_run_ms {}; \
                     the run would be budgeted at {} ms",
                    policy.max_run_ms, policy.max_run_ms
                ),
            );
        }
    }
    if let Some(declared) = plan.max_tool_calls {
        if policy.max_tool_calls > 0 && (declared == 0 || declared > policy.max_tool_calls) {
            let asked = if declared == 0 {
                "max_tool_calls 0 (no budget)".to_string()
            } else {
                format!("max_tool_calls {declared}")
            };
            push(
                report,
                Severity::Warning,
                IssueKind::BudgetClamped,
                None,
                format!(
                    "plan {asked} exceeds policy max_tool_calls {}; \
                     the run would be budgeted at {} tool calls",
                    policy.max_tool_calls, policy.max_tool_calls
                ),
            );
        }
    }

    // Predicted exhaustion on the tool-call axis, the one
    // axis arithmetic can settle before anything runs.
    if budget.max_tool_calls > 0 {
        if budget.max_tool_calls < plan.steps.len() {
            let skips = plan.steps.len() - budget.max_tool_calls;
            report.predicted_budget_skips = skips;
            push(
                report,
                Severity::Warning,
                IssueKind::BudgetExhaustionLikely,
                None,
                format!(
                    "max_tool_calls {} is below the plan's {} steps; \
                     if every step becomes ready, at least {skips} step(s) \
                     would be skipped_budget (budget_exhausted) even \
                     succeeding first try, and spent retries consume \
                     slots too",
                    budget.max_tool_calls,
                    plan.steps.len()
                ),
            );
        } else {
            // The cap covers every step once, but declared
            // retries are extra tool calls: if they are all
            // spent, later steps can still be refused.
            let worst_case: usize = plan
                .steps
                .iter()
                .map(|step| 1 + RetryConfig::effective(step, policy).max_retries as usize)
                .sum();
            if worst_case > budget.max_tool_calls {
                push(
                    report,
                    Severity::Warning,
                    IssueKind::BudgetExhaustionLikely,
                    None,
                    format!(
                        "declared retries could take tool calls to {worst_case}, \
                         over max_tool_calls {}; if retries are spent, later \
                         steps could be skipped_budget (budget_exhausted)",
                        budget.max_tool_calls
                    ),
                );
            }
        }
    }

    // The wall-clock axis cannot be timed statically: step
    // durations are runtime outcomes. Say what the budget
    // will do, and that how many steps it refuses is not
    // knowable here, rather than predicting a count.
    if budget.max_run_ms > 0 {
        push(
            report,
            Severity::Warning,
            IssueKind::BudgetExhaustionLikely,
            None,
            format!(
                "max_run_ms {} budget set; steps dispatched after {} ms \
                 would be skipped_budget (budget_exhausted); validate \
                 cannot predict step durations, so how many is a \
                 runtime outcome",
                budget.max_run_ms, budget.max_run_ms
            ),
        );
    }
}

/// Parallel width and depth, as documented on the report. An
/// invalid dependency graph (cycle, unknown or duplicate ids)
/// has no honest shape and reports `0, 0`; the structural
/// error says why.
fn parallel_shape(plan: &Plan) -> (usize, usize) {
    if plan.steps.is_empty() {
        return (0, 0);
    }
    if !plan.has_dependencies() && !plan.has_conditions() {
        let batches = plan.execution_batches();
        let width = batches.iter().map(|b| b.len()).max().unwrap_or(0);
        return (width, batches.len());
    }
    // Resolve ids, rejecting duplicates and unknown edges.
    let mut id_index: HashMap<&str, usize> = HashMap::new();
    for (i, step) in plan.steps.iter().enumerate() {
        if let Some(id) = &step.id {
            if id_index.insert(id.as_str(), i).is_some() {
                return (0, 0);
            }
        }
    }
    let mut deps: Vec<Vec<usize>> = Vec::with_capacity(plan.steps.len());
    for step in &plan.steps {
        let mut resolved = Vec::with_capacity(step.depends_on.len());
        for dep in &step.depends_on {
            match id_index.get(dep.as_str()) {
                Some(&idx) => resolved.push(idx),
                None => return (0, 0),
            }
        }
        deps.push(resolved);
    }
    // Level of each step: 0 for roots, else one past its
    // deepest dependency. A cycle makes levels undefined.
    fn level(
        node: usize,
        deps: &[Vec<usize>],
        levels: &mut [Option<usize>],
        visiting: &mut [bool],
    ) -> Option<usize> {
        if let Some(done) = levels[node] {
            return Some(done);
        }
        if visiting[node] {
            return None;
        }
        visiting[node] = true;
        let mut deepest: Option<usize> = None;
        for &dep in &deps[node] {
            let dep_level = level(dep, deps, levels, visiting)?;
            deepest = Some(deepest.map_or(dep_level, |d: usize| d.max(dep_level)));
        }
        visiting[node] = false;
        let own = deepest.map_or(0, |d| d + 1);
        levels[node] = Some(own);
        Some(own)
    }
    let mut levels: Vec<Option<usize>> = vec![None; plan.steps.len()];
    let mut visiting = vec![false; plan.steps.len()];
    for node in 0..plan.steps.len() {
        if level(node, &deps, &mut levels, &mut visiting).is_none() {
            return (0, 0);
        }
    }
    let depth = levels.iter().flatten().max().map_or(0, |d| d + 1);
    let mut per_level: HashMap<usize, usize> = HashMap::new();
    for level in levels.iter().flatten() {
        *per_level.entry(*level).or_insert(0) += 1;
    }
    let width = per_level.values().copied().max().unwrap_or(0);
    (width, depth)
}
