//! Plan-level run budget, capped by operator policy.
//!
//! The per-step limits bound one step: its timeout, its retries,
//! its stored output. None of them bounds the run as a whole, so
//! a model-written plan with ten thousand steps, or a chain of
//! slow commands each inside its own timeout, runs until it
//! finishes. The policy therefore carries a run budget:
//! `max_run_ms`, a wall-clock budget for the whole run, and
//! `max_tool_calls`, a cap on tool calls dispatched. Both
//! default to `0`, meaning no budget: an explicit operator
//! opt-out, matching `max_output_bytes`. A plan may declare
//! its own `max_run_ms` / `max_tool_calls` at the top level to
//! tighten the budget for itself, never to widen it past
//! policy — the same clamp as `timeout_ms`, the retry caps, and
//! the output cap, because run cost is an operator resource
//! decision and a model-written plan must not raise its own
//! budget. A plan declaring `0` asks for no budget and is
//! clamped to the policy value; only the operator can set `0`
//! in the policy and mean unlimited.
//!
//! The budget is checked at dispatch, before a step is handed
//! to a worker: a step dispatched after the wall-clock budget
//! has elapsed, or after `max_tool_calls` calls have been
//! dispatched, is not run. It is recorded `skipped_budget`
//! with skip reason `budget_exhausted` and a detail naming the
//! limit that bit, never silently dropped, and dependents of a
//! budget-skipped step are budget-skipped the same way (the
//! budget never un-exhausts, so no dependent can become
//! runnable again). A retry attempt is another tool call: it
//! must reserve budget again before it runs, so retries
//! cannot spend past the cap either; a retry the budget
//! refuses leaves the step with its last attempt's outcome and
//! a `budget_exhausted` note in its detail.
//!
//! What the budget does not do, stated plainly: it does not
//! preempt. A step already dispatched — running, queued on the
//! worker pool, or sleeping through a retry backoff — finishes
//! (or times out under its own `timeout_ms`); the wall-clock
//! budget bounds when new work may start, not when in-flight
//! work must stop, so a run can exceed `max_run_ms` by the
//! longest in-flight step. Denied and unknown-tool steps still
//! consume a tool-call slot: they were dispatched, and counting
//! only executed calls would let a plan probe the gate for
//! free. The clock starts when the run starts, before the
//! first dispatch.

use crate::plan::Plan;
use crate::policy::Policy;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

/// The run budget a plan actually runs under, after the policy
/// caps are applied to what the plan declared. `0` on either
/// axis means unlimited on that axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunBudget {
    /// Wall-clock budget for the whole run, in milliseconds.
    /// Steps dispatched at or after this elapsed time are
    /// budget-skipped. `0` is unlimited.
    pub max_run_ms: u64,
    /// Cap on tool calls dispatched, retry attempts included.
    /// `0` is unlimited.
    pub max_tool_calls: usize,
}

impl RunBudget {
    pub fn unlimited() -> RunBudget {
        RunBudget {
            max_run_ms: 0,
            max_tool_calls: 0,
        }
    }

    pub fn is_unlimited(&self) -> bool {
        self.max_run_ms == 0 && self.max_tool_calls == 0
    }
}

/// One axis of the clamp: the policy value is the ceiling, the
/// plan may only tighten. Policy `0` is unlimited, so a plan
/// declaration stands as declared (including `0`, unlimited);
/// under a finite policy, a plan declaration of `0` (asking
/// for no budget) or above the policy value is clamped to the
/// policy value, and no declaration means the policy value.
fn clamp_axis<T: Copy + Ord + Default>(declared: Option<T>, policy: T) -> T {
    if policy == T::default() {
        declared.unwrap_or_default()
    } else {
        match declared {
            Some(value) if value != T::default() && value < policy => value,
            _ => policy,
        }
    }
}

/// Resolve a plan's declared run budget against the policy
/// caps. Tightening is honoured on each axis independently;
/// widening (or asking for no budget with `0`) is clamped to
/// policy on that axis.
pub fn effective_budget(plan: &Plan, policy: &Policy) -> RunBudget {
    RunBudget {
        max_run_ms: clamp_axis(plan.max_run_ms, policy.max_run_ms),
        max_tool_calls: clamp_axis(plan.max_tool_calls, policy.max_tool_calls),
    }
}

/// Why a dispatch was refused: the budget axis that bit, with
/// the numbers, for the step's detail. The skip reason traced
/// alongside is always `budget_exhausted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetExhausted {
    /// The wall-clock budget elapsed before dispatch.
    RunMs { budget_ms: u64, elapsed_ms: u64 },
    /// The tool-call cap was already reached.
    ToolCalls { budget_calls: usize, dispatched: usize },
}

impl BudgetExhausted {
    /// The refusal as a detail prefix. Always starts with the
    /// traced reason, `budget_exhausted`, so a reader of the
    /// detail alone sees why the work did not run; the caller
    /// appends what was not run (the step, or a retry).
    pub fn detail(&self) -> String {
        match self {
            BudgetExhausted::RunMs {
                budget_ms,
                elapsed_ms,
            } => format!(
                "budget_exhausted: max_run_ms {budget_ms} ms elapsed \
                 ({elapsed_ms} ms since run start)"
            ),
            BudgetExhausted::ToolCalls {
                budget_calls,
                dispatched,
            } => format!(
                "budget_exhausted: max_tool_calls {budget_calls} reached \
                 ({dispatched} tool calls dispatched)"
            ),
        }
    }
}

/// Live budget state for one run: the effective budget, the
/// run's start instant, and the count of tool calls dispatched
/// so far. Shared across the coordinator and the workers (a
/// retry reserves from its worker), so the count is atomic;
/// reservation order among steps dispatched together is the
/// coordinator's index order, decided before workers race.
pub struct BudgetState {
    budget: RunBudget,
    started: Instant,
    dispatched: AtomicUsize,
}

impl BudgetState {
    pub fn new(budget: RunBudget, started: Instant) -> BudgetState {
        BudgetState {
            budget,
            started,
            dispatched: AtomicUsize::new(0),
        }
    }

    pub fn budget(&self) -> RunBudget {
        self.budget
    }

    /// Tool calls dispatched so far, retry attempts included.
    pub fn dispatched(&self) -> usize {
        self.dispatched.load(Ordering::Relaxed)
    }

    /// Reserve one tool call. On success the call counts
    /// against `max_tool_calls` from this moment, whatever its
    /// outcome (ok, denied, failed, unknown tool). On refusal
    /// nothing is counted and the caller records the step
    /// budget-skipped with the returned reason. The
    /// wall-clock axis is checked first: a run out of time is
    /// out of time whatever the call count says.
    pub fn try_reserve(&self) -> Result<(), BudgetExhausted> {
        if self.budget.max_run_ms > 0 {
            let elapsed_ms = self.started.elapsed().as_millis() as u64;
            if elapsed_ms >= self.budget.max_run_ms {
                return Err(BudgetExhausted::RunMs {
                    budget_ms: self.budget.max_run_ms,
                    elapsed_ms,
                });
            }
        }
        if self.budget.max_tool_calls > 0 {
            // Claim a slot only if one remains. The compare-
            // exchange loop keeps the count exact when workers
            // reserve retry attempts concurrently; a refused
            // reservation never increments.
            let mut current = self.dispatched.load(Ordering::Relaxed);
            loop {
                if current >= self.budget.max_tool_calls {
                    return Err(BudgetExhausted::ToolCalls {
                        budget_calls: self.budget.max_tool_calls,
                        dispatched: current,
                    });
                }
                match self.dispatched.compare_exchange_weak(
                    current,
                    current + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return Ok(()),
                    Err(actual) => current = actual,
                }
            }
        }
        self.dispatched.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}
