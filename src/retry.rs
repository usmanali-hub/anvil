//! Per-step retries with backoff, capped by operator policy.
//!
//! A plan step may declare `max_retries` (extra attempts after the
//! first) and `retry_backoff_ms` (the base delay before the first
//! retry). The plan is usually model-written, so it must not be
//! able to retry forever or sleep for an hour between attempts:
//! the policy carries `max_retries_cap` and `max_backoff_ms`, and
//! the effective values are the smaller of what the step asked for
//! and what the policy allows. Clamping, not rejection, matching
//! the per-step `timeout_ms` ceiling: a step can tighten its
//! retry budget, never widen it past policy, and an over-asking
//! plan still runs with the operator's budget instead of failing
//! to load.
//!
//! The delay before retry `k` (1-based) is exponential in the
//! base: `base * 2^(k-1)`, capped at the policy `max_backoff_ms`
//! on every delay, computed with saturating arithmetic so a huge
//! declared base cannot overflow. The schedule is deterministic:
//! no jitter. That keeps runs reproducible and the trace's
//! recorded delays exactly what was slept, at the cost of
//! synchronised retries when many steps fail together (they
//! wake together too); jitter is a deliberate non-goal until a
//! workload shows the thundering herd matters here.
//!
//! What is retried is decided by the runtime, not here: only a
//! failed or timed-out attempt. A permission denial, an unknown
//! tool, bad arguments, and a skipped dependency are never
//! retried, because the same attempt would end the same way.

use crate::plan::ToolCall;
use crate::policy::Policy;

/// Base backoff used when a step declares `max_retries` but no
/// `retry_backoff_ms`. Still subject to the policy
/// `max_backoff_ms` cap.
pub const DEFAULT_RETRY_BACKOFF_MS: u64 = 100;

/// The retry budget a step actually runs with, after the policy
/// caps are applied to what the step declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryConfig {
    /// Extra attempts after the first. `0` means run once.
    pub max_retries: u32,
    /// Base delay before the first retry, in milliseconds,
    /// already clamped to the policy cap.
    pub base_backoff_ms: u64,
    /// Hard cap on every individual delay, from the policy.
    pub max_backoff_ms: u64,
}

impl RetryConfig {
    /// Resolve a step's declared retries against the policy caps.
    /// A step that declares no `max_retries` runs once, whatever
    /// `retry_backoff_ms` says: a backoff without a retry count
    /// is inert, not an implied retry. A policy
    /// `max_retries_cap` of 0 disables retries for every step,
    /// and a policy `max_backoff_ms` of 0 makes every retry
    /// immediate; both are legitimate operator settings.
    pub fn effective(call: &ToolCall, policy: &Policy) -> RetryConfig {
        let max_retries = call
            .max_retries
            .unwrap_or(0)
            .min(policy.max_retries_cap);
        let base_backoff_ms = call
            .retry_backoff_ms
            .unwrap_or(DEFAULT_RETRY_BACKOFF_MS)
            .min(policy.max_backoff_ms);
        RetryConfig {
            max_retries,
            base_backoff_ms,
            max_backoff_ms: policy.max_backoff_ms,
        }
    }

    /// Delay to sleep before retry `retry` (1-based: retry 1 is
    /// the second attempt). Exponential in the base, capped at
    /// `max_backoff_ms`, saturating so no declared value can
    /// overflow the arithmetic.
    pub fn delay_before_retry(&self, retry: u32) -> u64 {
        let shift = retry.saturating_sub(1).min(63);
        let factor = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        self.base_backoff_ms
            .saturating_mul(factor)
            .min(self.max_backoff_ms)
    }
}
