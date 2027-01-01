//! Conditional step execution: a step's optional `when`.
//!
//! A step may declare
//!
//! ```json
//! "when": {"step": "primary", "outcome": "not_ok"}
//! ```
//!
//! or
//!
//! ```json
//! "when": {"step": "probe", "output_contains": "ready"}
//! ```
//!
//! or both fields together, in which case both must hold. The
//! named step must be a direct dependency of the conditional
//! step (the plan loader rejects an unknown, self, or
//! non-dependency condition step, exactly as it rejects an
//! unlicensed output reference), so the condition is always
//! evaluated against a settled outcome, never a guess.
//!
//! The language is deliberately tiny: one named dependency,
//! one outcome word, one substring. There are no expressions,
//! no `and`/`or`/`not` combinators beyond the two fields
//! above, no comparisons, and no referencing steps the
//! conditional step does not directly depend on. A plan that
//! needs richer branching writes a `run_command` step that
//! decides and exits accordingly, and conditions on that.
//!
//! Outcome words: `ok`, `failed`, `denied`, `timeout`,
//! `unknown_tool`, `expectation_failed`, `skipped`, and
//! `not_ok`. `expectation_failed` matches only
//! `failed_expectation` (the tool succeeded but its output
//! failed the step's `expect`, see `expect.rs`): `failed`
//! alone does not match it, exactly as `failed` does not
//! match a denial, so a fallback can tell a tool that broke
//! from a tool that answered in the wrong shape. Two
//! statuses need
//! a stated reading:
//!
//! - `skipped_checkpoint` counts as `ok`, and only as `ok`:
//!   the step completed `ok` in an earlier run, which is what
//!   its dependents already assume. It does not match
//!   `skipped` or `not_ok`.
//! - `skipped` matches the three real skips
//!   (`skipped_dependency`, `skipped_budget`,
//!   `skipped_condition`). `not_ok` matches everything that
//!   is not `ok`/`skipped_checkpoint`: failed, denied,
//!   timed out, unknown tool, expectation-failed, and the
//!   three skips. `not_ok`
//!   is the fallback idiom: one condition covering "the
//!   primary did not succeed, for any reason".
//!
//! `output_contains` is a case-sensitive substring test over
//! the compact JSON serialization of the named step's stored
//! (capped) output — the same value dependents receive by
//! reference. It therefore matches keys and punctuation as
//! well as string content, a needle containing a quote or a
//! backslash must be written in its JSON-escaped form to
//! match, and text the output cap cut away does not match.
//! A step that produced no output (denied, skipped, unknown
//! tool, timed out) never contains anything. A failed
//! `run_command` keeps its captured output, so
//! `{"outcome": "failed", "output_contains": "not ready"}`
//! can tell one failure from another.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The outcome word a condition tests its step against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionOutcome {
    /// Completed `ok`, including `skipped_checkpoint` (it
    /// completed `ok` in an earlier run).
    Ok,
    Failed,
    Denied,
    Timeout,
    UnknownTool,
    /// `failed_expectation` only: the tool succeeded but
    /// its stored output failed the step's `expect`
    /// expectation. Not `failed`, which is the tool itself
    /// failing.
    ExpectationFailed,
    /// `skipped_dependency`, `skipped_budget`, or
    /// `skipped_condition`. Not `skipped_checkpoint`, which
    /// counts as `ok`.
    Skipped,
    /// Anything that is not `ok` or `skipped_checkpoint`:
    /// the fallback condition.
    NotOk,
}

impl ConditionOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConditionOutcome::Ok => "ok",
            ConditionOutcome::Failed => "failed",
            ConditionOutcome::Denied => "denied",
            ConditionOutcome::Timeout => "timeout",
            ConditionOutcome::UnknownTool => "unknown_tool",
            ConditionOutcome::ExpectationFailed => "expectation_failed",
            ConditionOutcome::Skipped => "skipped",
            ConditionOutcome::NotOk => "not_ok",
        }
    }

    /// True when a settled step status satisfies this outcome
    /// word. `status` is a `StepStatus::as_str` value.
    pub fn matches_status(&self, status: &str) -> bool {
        match self {
            ConditionOutcome::Ok => status == "ok" || status == "skipped_checkpoint",
            ConditionOutcome::Failed => status == "failed",
            ConditionOutcome::Denied => status == "denied",
            ConditionOutcome::Timeout => status == "timeout",
            ConditionOutcome::UnknownTool => status == "unknown_tool",
            ConditionOutcome::ExpectationFailed => status == "failed_expectation",
            ConditionOutcome::Skipped => matches!(
                status,
                "skipped_dependency" | "skipped_budget" | "skipped_condition"
            ),
            ConditionOutcome::NotOk => status != "ok" && status != "skipped_checkpoint",
        }
    }
}

/// One step's `when` condition. Unknown keys are rejected at
/// parse time: a misspelled `outcom` must not silently become
/// a condition that tests nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    /// Id of the step whose settled outcome is tested. Must
    /// be listed in the conditional step's `depends_on`.
    pub step: String,
    /// Outcome the named step must have ended with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ConditionOutcome>,
    /// Substring the named step's stored output (compact
    /// JSON) must contain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_contains: Option<String>,
}

impl Condition {
    /// True when the named step's settled status and stored
    /// output satisfy every field present. A condition with
    /// neither field is a plan error at load; evaluated here
    /// anyway (a programmatically built plan) it holds
    /// vacuously, which the runtime's backstop never lets
    /// reach dispatch for a malformed reference.
    pub fn evaluate(&self, status: &str, output: Option<&Value>) -> bool {
        if let Some(outcome) = self.outcome {
            if !outcome.matches_status(status) {
                return false;
            }
        }
        if let Some(needle) = &self.output_contains {
            match output {
                Some(value) => {
                    let text = serde_json::to_string(value).unwrap_or_default();
                    if !text.contains(needle.as_str()) {
                        return false;
                    }
                }
                None => return false,
            }
        }
        true
    }

    /// The condition in words, for validation listings:
    /// `step 'primary' outcome not_ok`, with the needle
    /// quoted when present.
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(outcome) = self.outcome {
            parts.push(format!("outcome {}", outcome.as_str()));
        }
        if let Some(needle) = &self.output_contains {
            parts.push(format!("output contains {needle:?}"));
        }
        if parts.is_empty() {
            format!("step '{}' (no test declared)", self.step)
        } else {
            format!("step '{}' {}", self.step, parts.join(" and "))
        }
    }

    /// Why the condition did not hold, for the skipped step's
    /// detail. Names the step, its actual status, and the
    /// outcome asked for; the `output_contains` needle itself
    /// is not repeated here (it is plan text, and the trace
    /// hashes plan text elsewhere), only that the required
    /// text was absent.
    pub fn false_detail(&self, status: &str, output: Option<&Value>) -> String {
        let mut reasons: Vec<String> = Vec::new();
        if let Some(outcome) = self.outcome {
            if !outcome.matches_status(status) {
                reasons.push(format!(
                    "step '{}' ended with status {status}, not {}",
                    self.step,
                    outcome.as_str()
                ));
            }
        }
        if let Some(needle) = &self.output_contains {
            let contained = output
                .map(|value| {
                    serde_json::to_string(value)
                        .unwrap_or_default()
                        .contains(needle.as_str())
                })
                .unwrap_or(false);
            if !contained {
                reasons.push(format!(
                    "output of step '{}' does not contain the required text",
                    self.step
                ));
            }
        }
        format!("condition false: {}; step not run", reasons.join("; "))
    }
}
