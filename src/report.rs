//! Trace summarization for `anvil report <trace.jsonl>`.
//!
//! Reads the JSONL trace the runtime writes and produces a plain-text
//! summary: steps by status, per-tool outcome counts (ok, denied,
//! failed, timeout, skipped, unknown tool, other) and latency
//! aggregates (total, share of total step latency, mean, p50, p95,
//! p99, max), the slowest steps with their share of the total,
//! denied steps with their reasons, retried steps with their
//! attempt outcomes and the backoff slept, and output
//! truncations (steps whose stored output was cut to fit the
//! policy `max_output_bytes` cap, with original and stored
//! byte totals per tool and per run), and budget skips
//! (steps the run budget refused, status `skipped_budget`
//! with skip reason `budget_exhausted`, counted per tool and
//! per run and diffed in comparisons), and checkpoint skips
//! (steps a resumed checkpoint already recorded `ok`, status
//! `skipped_checkpoint` with skip reason `checkpoint`,
//! counted the same way, never folded into ok), and
//! condition skips (steps whose `when` condition did not
//! hold, status `skipped_condition` with skip reason
//! `condition_false`, counted the same way, never folded
//! into dependency skips or failures), and expectation
//! failures (steps whose tool succeeded but whose stored
//! output failed the step's `expect`, status
//! `failed_expectation`, counted the same way, never
//! folded into failures: the tool did not fail, its answer
//! was the wrong shape). Malformed lines are
//! counted and named, never silently dropped. The same report
//! renders as JSON (`anvil report --json`) for a caller gating on
//! it, and two reports compare (`anvil report <new> --compare
//! <old>`): per-status and per-tool deltas, tools present in only
//! one trace, and the slowest step of each, so a regression between
//! two runs is a number, not an eyeball.
//!
//! Latencies here are step latencies summed from the trace. A
//! parallel run's wall clock is smaller than that sum (steps
//! overlap), and the trace carries no timestamps, so no wall-clock
//! figure is invented: totals and shares are of summed step
//! latency, and the render says so.

use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

/// One attempt of a retried step, as recorded in the trace
/// line's `attempts` list.
#[derive(Debug, Clone, Deserialize)]
pub struct AttemptLine {
    #[serde(default)]
    pub attempt: u32,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub latency_ms: f64,
    #[serde(default)]
    pub backoff_ms: u64,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TraceLine {
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub step: usize,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub permission: String,
    #[serde(default)]
    pub args_hash: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub latency_ms: f64,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// The step's `when` condition as authored, present only
    /// on conditional steps. Absent on older traces.
    #[serde(default)]
    pub condition: Option<Value>,
    /// The step's `expect` expectation as authored, present
    /// only on steps declaring one. Absent on older traces.
    #[serde(default)]
    pub expectation: Option<Value>,
    /// Why the stored output failed the expectation, present
    /// only on a `failed_expectation` step.
    #[serde(default)]
    pub expectation_failure: Option<String>,
    #[serde(default)]
    pub resolved_from: Vec<String>,
    #[serde(default)]
    pub attempts: Vec<AttemptLine>,
    /// Stored-output size accounting, present on steps that
    /// produced an output. Absent on older traces and on steps
    /// that produced none; both read as no truncation and no
    /// bytes, never as an error.
    #[serde(default)]
    pub output_original_bytes: Option<usize>,
    #[serde(default)]
    pub output_stored_bytes: Option<usize>,
    #[serde(default)]
    pub output_truncated: Option<bool>,
    #[serde(default)]
    pub output_cap_bytes: Option<usize>,
    /// `budget_exhausted` on a `skipped_budget` step,
    /// `checkpoint` on a `skipped_checkpoint` step,
    /// `condition_false` on a `skipped_condition` step.
    /// Absent
    /// on older traces and on every other step; both skips
    /// are also recognised by status alone, so a trace
    /// written before this field still aggregates.
    #[serde(default)]
    pub skip_reason: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Per-tool aggregates over every step that named the tool,
/// whatever its outcome. Outcome counts split `count` by final
/// status; a status this runtime does not produce lands in
/// `other`, counted, never dropped. Latency aggregates cover all
/// of the tool's steps (a denied or skipped step contributes its
/// recorded latency, normally 0), so `total_ms` summed over tools
/// is the report's total step latency. `retries` counts extra
/// attempts beyond the first, `backoff_ms` the delay slept
/// between attempts.
#[derive(Debug, Clone, Default)]
pub struct ToolLatency {
    pub count: usize,
    pub ok: usize,
    pub denied: usize,
    pub failed: usize,
    pub timeout: usize,
    /// Dependency skips (`skipped_dependency`).
    pub skipped: usize,
    /// Budget skips (`skipped_budget`, reason
    /// `budget_exhausted`): steps the run budget refused.
    pub budget_skipped: usize,
    /// Checkpoint skips (`skipped_checkpoint`, reason
    /// `checkpoint`): steps a resumed checkpoint already
    /// recorded `ok`, not executed in this run.
    pub checkpoint_skipped: usize,
    /// Condition skips (`skipped_condition`, reason
    /// `condition_false`): steps whose `when` condition on
    /// a dependency's outcome did not hold.
    pub condition_skipped: usize,
    /// Expectation failures (`failed_expectation`): steps
    /// whose tool succeeded but whose stored output failed
    /// the step's `expect` expectation.
    pub expectation_failed: usize,
    pub unknown_tool: usize,
    pub other: usize,
    pub total_ms: f64,
    pub mean_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    /// Steps of this tool that took more than one attempt.
    pub retried_steps: usize,
    /// Extra attempts beyond the first, summed over the tool.
    pub retries: usize,
    /// Backoff slept between attempts, summed over the tool.
    pub backoff_ms: u64,
    /// Steps of this tool whose stored output was truncated
    /// to fit the effective `max_output_bytes` cap.
    pub truncated_steps: usize,
    /// Original (pre-truncation) output bytes, summed over
    /// the tool's steps that recorded them.
    pub output_original_bytes: usize,
    /// Stored output bytes, summed the same way. The gap
    /// between the two totals is what the cap cut.
    pub output_stored_bytes: usize,
}

impl ToolLatency {
    /// Fraction of the tool's steps that ended `ok`, 0.0 to 1.0.
    /// Denied and skipped steps (dependency and budget alike)
    /// count against it: they are steps
    /// the plan asked for that produced no result. A tool with no
    /// steps (only possible in a comparison) rates 0.0.
    pub fn ok_rate(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.ok as f64 / self.count as f64
        }
    }

    /// This tool's share of a total step latency, as a percent.
    /// Zero when the total is zero, rather than a NaN.
    pub fn share_pct(&self, total_ms: f64) -> f64 {
        if total_ms <= 0.0 {
            0.0
        } else {
            self.total_ms / total_ms * 100.0
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub total_steps: usize,
    pub malformed_lines: Vec<usize>,
    /// Distinct run ids in first-seen order, empty ids omitted.
    /// One run's trace has one; an appended trace file has more,
    /// and the report names them instead of pretending otherwise.
    pub run_ids: Vec<String>,
    pub by_status: BTreeMap<String, usize>,
    pub by_tool: BTreeMap<String, ToolLatency>,
    pub slowest: Vec<TraceLine>,
    pub denied: Vec<TraceLine>,
    pub timed_out: Vec<TraceLine>,
    /// Dependency-skipped steps, in trace order.
    pub skipped: Vec<TraceLine>,
    /// Budget-skipped steps (`skipped_budget`), in trace
    /// order: what the run budget refused, with the limit
    /// that bit in each detail.
    pub budget_skipped: Vec<TraceLine>,
    /// Checkpoint-skipped steps (`skipped_checkpoint`), in
    /// trace order: what a resumed checkpoint had already
    /// completed, with the reuse named in each detail.
    pub checkpoint_skipped: Vec<TraceLine>,
    /// Condition-skipped steps (`skipped_condition`), in
    /// trace order: what a false `when` condition kept from
    /// running, with the condition step and its actual
    /// status in each detail.
    pub condition_skipped: Vec<TraceLine>,
    /// Expectation-failed steps (`failed_expectation`), in
    /// trace order: tools that succeeded with output of the
    /// wrong shape, with the failed checks in each detail.
    pub expectation_failed: Vec<TraceLine>,
    pub fed_by: Vec<TraceLine>,
    /// Steps that took more than one attempt, in trace order.
    pub retried: Vec<TraceLine>,
    /// Extra attempts beyond the first, summed over all steps.
    pub total_retries: usize,
    /// Backoff slept between attempts, summed over all steps.
    pub total_backoff_ms: u64,
    /// Steps whose stored output was truncated, in trace order.
    pub truncated: Vec<TraceLine>,
    /// Original and stored output bytes, summed over the steps
    /// that recorded them.
    pub total_output_original_bytes: usize,
    pub total_output_stored_bytes: usize,
    pub total_latency_ms: f64,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Parse trace text (one JSON object per line) into a report.
/// `slowest_n` caps the slowest-steps list.
pub fn summarize(text: &str, slowest_n: usize) -> Report {
    let mut records: Vec<TraceLine> = Vec::new();
    let mut malformed_lines = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<TraceLine>(line) {
            Ok(rec) => records.push(rec),
            Err(_) => malformed_lines.push(i + 1),
        }
    }

    let mut run_ids: Vec<String> = Vec::new();
    let mut by_status: BTreeMap<String, usize> = BTreeMap::new();
    let mut latencies: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut by_tool: BTreeMap<String, ToolLatency> = BTreeMap::new();
    let mut denied = Vec::new();
    let mut timed_out = Vec::new();
    let mut skipped = Vec::new();
    let mut budget_skipped = Vec::new();
    let mut checkpoint_skipped = Vec::new();
    let mut condition_skipped = Vec::new();
    let mut expectation_failed = Vec::new();
    let mut fed_by = Vec::new();
    let mut retried = Vec::new();
    let mut truncated = Vec::new();
    let mut total_retries = 0usize;
    let mut total_backoff_ms = 0u64;
    let mut total_output_original_bytes = 0usize;
    let mut total_output_stored_bytes = 0usize;
    let mut total_latency_ms = 0.0;
    for rec in &records {
        if !rec.run_id.is_empty() && !run_ids.contains(&rec.run_id) {
            run_ids.push(rec.run_id.clone());
        }
        *by_status.entry(rec.status.clone()).or_insert(0) += 1;
        latencies.entry(rec.tool.clone()).or_default().push(rec.latency_ms);
        total_latency_ms += rec.latency_ms;

        let tool = by_tool.entry(rec.tool.clone()).or_default();
        tool.count += 1;
        tool.total_ms += rec.latency_ms;
        match rec.status.as_str() {
            "ok" => tool.ok += 1,
            "denied" => tool.denied += 1,
            "failed" => tool.failed += 1,
            "timeout" => tool.timeout += 1,
            "skipped_dependency" => tool.skipped += 1,
            "skipped_budget" => tool.budget_skipped += 1,
            "skipped_checkpoint" => tool.checkpoint_skipped += 1,
            "skipped_condition" => tool.condition_skipped += 1,
            "failed_expectation" => tool.expectation_failed += 1,
            "unknown_tool" => tool.unknown_tool += 1,
            _ => tool.other += 1,
        }
        if rec.attempts.len() > 1 {
            tool.retried_steps += 1;
            tool.retries += rec.attempts.len() - 1;
            total_retries += rec.attempts.len() - 1;
        }
        let backoff: u64 = rec.attempts.iter().map(|a| a.backoff_ms).sum();
        tool.backoff_ms += backoff;
        total_backoff_ms += backoff;
        if rec.output_truncated == Some(true) {
            tool.truncated_steps += 1;
            truncated.push(rec.clone());
        }
        tool.output_original_bytes += rec.output_original_bytes.unwrap_or(0);
        tool.output_stored_bytes += rec.output_stored_bytes.unwrap_or(0);
        total_output_original_bytes += rec.output_original_bytes.unwrap_or(0);
        total_output_stored_bytes += rec.output_stored_bytes.unwrap_or(0);

        if !rec.resolved_from.is_empty() {
            fed_by.push(rec.clone());
        }
        if rec.attempts.len() > 1 {
            retried.push(rec.clone());
        }
        match rec.status.as_str() {
            "denied" => denied.push(rec.clone()),
            "timeout" => timed_out.push(rec.clone()),
            "skipped_dependency" => skipped.push(rec.clone()),
            "skipped_budget" => budget_skipped.push(rec.clone()),
            "skipped_checkpoint" => checkpoint_skipped.push(rec.clone()),
            "skipped_condition" => condition_skipped.push(rec.clone()),
            "failed_expectation" => expectation_failed.push(rec.clone()),
            _ => {}
        }
    }

    for (tool, mut lats) in latencies {
        lats.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let count = lats.len();
        let agg = by_tool.entry(tool).or_default();
        agg.mean_ms = if count == 0 {
            0.0
        } else {
            lats.iter().sum::<f64>() / count as f64
        };
        agg.p50_ms = percentile(&lats, 50.0);
        agg.p95_ms = percentile(&lats, 95.0);
        agg.p99_ms = percentile(&lats, 99.0);
        agg.max_ms = lats.last().copied().unwrap_or(0.0);
    }

    // Stable sort: steps of equal latency keep trace order, so
    // the slowest list is deterministic on ties.
    let mut slowest = records.clone();
    slowest.sort_by(|a, b| {
        b.latency_ms
            .partial_cmp(&a.latency_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    slowest.truncate(slowest_n);

    Report {
        total_steps: records.len(),
        malformed_lines,
        run_ids,
        by_status,
        by_tool,
        slowest,
        denied,
        timed_out,
        skipped,
        budget_skipped,
        checkpoint_skipped,
        condition_skipped,
        expectation_failed,
        fed_by,
        retried,
        total_retries,
        total_backoff_ms,
        truncated,
        total_output_original_bytes,
        total_output_stored_bytes,
        total_latency_ms,
    }
}

pub fn summarize_file(path: &Path, slowest_n: usize) -> std::io::Result<Report> {
    let text = std::fs::read_to_string(path)?;
    Ok(summarize(&text, slowest_n))
}

/// Render the report as plain text for a terminal.
pub fn render(report: &Report, source: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "anvil trace report: {source}");
    let _ = writeln!(
        out,
        "{} steps, {:.2} ms total step latency",
        report.total_steps, report.total_latency_ms
    );
    if !report.run_ids.is_empty() {
        let _ = writeln!(out, "run ids: {}", report.run_ids.join(", "));
    }
    if !report.malformed_lines.is_empty() {
        let lines: Vec<String> = report.malformed_lines.iter().map(|n| n.to_string()).collect();
        let _ = writeln!(
            out,
            "malformed lines skipped: {} (lines {})",
            report.malformed_lines.len(),
            lines.join(", ")
        );
    }
    if report.total_retries > 0 {
        let _ = writeln!(
            out,
            "retries: {} extra attempt(s) across {} step(s), {} ms backoff slept",
            report.total_retries,
            report.retried.len(),
            report.total_backoff_ms
        );
    }
    if !report.budget_skipped.is_empty() {
        let _ = writeln!(
            out,
            "budget skips: {} step(s) skipped_budget (budget_exhausted)",
            report.budget_skipped.len()
        );
    }
    if !report.checkpoint_skipped.is_empty() {
        let _ = writeln!(
            out,
            "checkpoint skips: {} step(s) skipped_checkpoint (checkpoint)",
            report.checkpoint_skipped.len()
        );
    }
    if !report.condition_skipped.is_empty() {
        let _ = writeln!(
            out,
            "condition skips: {} step(s) skipped_condition (condition_false)",
            report.condition_skipped.len()
        );
    }
    if !report.expectation_failed.is_empty() {
        let _ = writeln!(
            out,
            "expectation failures: {} step(s) failed_expectation",
            report.expectation_failed.len()
        );
    }
    if !report.truncated.is_empty() {
        let _ = writeln!(
            out,
            "output truncations: {} step(s), {} original output bytes -> {} stored",
            report.truncated.len(),
            report.total_output_original_bytes,
            report.total_output_stored_bytes
        );
    }

    let _ = writeln!(out, "\nsteps by status:");
    if report.by_status.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for (status, count) in &report.by_status {
        let _ = writeln!(out, "  {status:<14} {count}");
    }

    let _ = writeln!(out, "\nper-tool outcomes:");
    let _ = writeln!(
        out,
        "  {:<14} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>7} {:>7}",
        "tool", "count", "ok", "denied", "failed", "timeout", "skipped", "retries", "ok %",
        "share %"
    );
    for (tool, agg) in &report.by_tool {
        let _ = writeln!(
            out,
            "  {:<14} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>7.1} {:>7.1}",
            tool,
            agg.count,
            agg.ok,
            agg.denied,
            agg.failed,
            agg.timeout,
            agg.skipped,
            agg.retries,
            agg.ok_rate() * 100.0,
            agg.share_pct(report.total_latency_ms)
        );
    }

    let _ = writeln!(out, "\nper-tool latency (ms):");
    let _ = writeln!(
        out,
        "  {:<14} {:>6} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "tool", "count", "total", "mean", "p50", "p95", "p99", "max"
    );
    for (tool, lat) in &report.by_tool {
        let _ = writeln!(
            out,
            "  {:<14} {:>6} {:>10.2} {:>10.2} {:>10.2} {:>10.2} {:>10.2} {:>10.2}",
            tool, lat.count, lat.total_ms, lat.mean_ms, lat.p50_ms, lat.p95_ms, lat.p99_ms,
            lat.max_ms
        );
    }

    let _ = writeln!(out, "\nslowest steps:");
    if report.slowest.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for rec in &report.slowest {
        let share = if report.total_latency_ms > 0.0 {
            rec.latency_ms / report.total_latency_ms * 100.0
        } else {
            0.0
        };
        let _ = writeln!(
            out,
            "  step {:<4} {:<14} {:<12} {:>10.2} ms  {:>5.1}% of total",
            rec.step, rec.tool, rec.status, rec.latency_ms, share
        );
    }

    let _ = writeln!(out, "\ndenied steps:");
    if report.denied.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for rec in &report.denied {
        let _ = writeln!(
            out,
            "  step {:<4} {:<14} {}",
            rec.step,
            rec.tool,
            rec.detail.as_deref().unwrap_or("(no reason recorded)")
        );
    }

    let _ = writeln!(out, "\ntimed-out steps:");
    if report.timed_out.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for rec in &report.timed_out {
        let _ = writeln!(
            out,
            "  step {:<4} {:<14} {:>10.2} ms  {}",
            rec.step,
            rec.tool,
            rec.latency_ms,
            rec.detail.as_deref().unwrap_or("(no detail recorded)")
        );
    }
    // Only runs with result passing have fed steps; the section
    // appears only then, so reports on older traces render exactly
    // as before.
    if !report.fed_by.is_empty() {
        let _ = writeln!(out, "\nsteps fed by earlier outputs:");
        for rec in &report.fed_by {
            let _ = writeln!(
                out,
                "  step {:<4} {:<14} resolved_from {}",
                rec.step,
                rec.tool,
                rec.resolved_from.join(", ")
            );
        }
    }
    // Only runs with retries have retried steps; the section
    // appears only then, so reports on older traces render exactly
    // as before. Each line shows the attempts per step: how many,
    // and each attempt's outcome in order.
    if !report.retried.is_empty() {
        let _ = writeln!(out, "\nretried steps:");
        for rec in &report.retried {
            let outcomes: Vec<String> = rec
                .attempts
                .iter()
                .map(|a| a.status.clone())
                .collect();
            let _ = writeln!(
                out,
                "  step {:<4} {:<14} {} attempts: {}",
                rec.step,
                rec.tool,
                rec.attempts.len(),
                outcomes.join(", ")
            );
        }
    }
    // Only runs that hit the output cap have truncated steps;
    // the section appears only then, so reports on older traces
    // render exactly as before.
    if !report.truncated.is_empty() {
        let _ = writeln!(out, "\ntruncated outputs (stored output cut to fit max_output_bytes):");
        for rec in &report.truncated {
            let _ = writeln!(
                out,
                "  step {:<4} {:<14} {} original bytes -> {} stored (cap {})",
                rec.step,
                rec.tool,
                rec.output_original_bytes.unwrap_or(0),
                rec.output_stored_bytes.unwrap_or(0),
                rec.output_cap_bytes
                    .map(|cap| cap.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            );
        }
    }
    // Only budgeted runs have budget-skipped steps; the section
    // appears only then, so reports on older traces render exactly
    // as before.
    if !report.budget_skipped.is_empty() {
        let _ = writeln!(out, "\nbudget-skipped steps (run budget exhausted):");
        for rec in &report.budget_skipped {
            let _ = writeln!(
                out,
                "  step {:<4} {:<14} {}",
                rec.step,
                rec.tool,
                rec.detail.as_deref().unwrap_or("(no reason recorded)")
            );
        }
    }
    // Only resumed runs have checkpoint-skipped steps; the
    // section appears only then, so reports on older traces
    // render exactly as before.
    if !report.checkpoint_skipped.is_empty() {
        let _ = writeln!(out, "\ncheckpoint-skipped steps (already ok in checkpoint):");
        for rec in &report.checkpoint_skipped {
            let _ = writeln!(
                out,
                "  step {:<4} {:<14} {}",
                rec.step,
                rec.tool,
                rec.detail.as_deref().unwrap_or("(no reason recorded)")
            );
        }
    }
    // Only conditional runs have condition-skipped steps; the
    // section appears only then, so reports on older traces
    // render exactly as before.
    if !report.condition_skipped.is_empty() {
        let _ = writeln!(out, "\ncondition-skipped steps (when condition false):");
        for rec in &report.condition_skipped {
            let _ = writeln!(
                out,
                "  step {:<4} {:<14} {}",
                rec.step,
                rec.tool,
                rec.detail.as_deref().unwrap_or("(no reason recorded)")
            );
        }
    }
    // Only runs with expectations can have expectation
    // failures; the section appears only then, so reports
    // on older traces render exactly as before.
    if !report.expectation_failed.is_empty() {
        let _ = writeln!(
            out,
            "\nexpectation-failed steps (tool succeeded, output failed expect):"
        );
        for rec in &report.expectation_failed {
            let _ = writeln!(
                out,
                "  step {:<4} {:<14} {}",
                rec.step,
                rec.tool,
                rec.detail.as_deref().unwrap_or("(no reason recorded)")
            );
        }
    }
    // Only dependency-scheduled runs have skipped steps; the section
    // appears only then, so reports on older traces render exactly
    // as before.
    if !report.skipped.is_empty() {
        let _ = writeln!(out, "\nskipped steps (dependency did not complete ok):");
        for rec in &report.skipped {
            let _ = writeln!(
                out,
                "  step {:<4} {:<14} {}",
                rec.step,
                rec.tool,
                rec.detail.as_deref().unwrap_or("(no reason recorded)")
            );
        }
    }
    out
}

fn tool_json(agg: &ToolLatency, total_ms: f64) -> Value {
    json!({
        "count": agg.count,
        "ok": agg.ok,
        "denied": agg.denied,
        "failed": agg.failed,
        "timeout": agg.timeout,
        "skipped": agg.skipped,
        "budget_skipped": agg.budget_skipped,
        "checkpoint_skipped": agg.checkpoint_skipped,
        "condition_skipped": agg.condition_skipped,
        "expectation_failed": agg.expectation_failed,
        "unknown_tool": agg.unknown_tool,
        "other": agg.other,
        "ok_rate": agg.ok_rate(),
        "total_ms": agg.total_ms,
        "share_pct": agg.share_pct(total_ms),
        "mean_ms": agg.mean_ms,
        "p50_ms": agg.p50_ms,
        "p95_ms": agg.p95_ms,
        "p99_ms": agg.p99_ms,
        "max_ms": agg.max_ms,
        "retried_steps": agg.retried_steps,
        "retries": agg.retries,
        "backoff_ms": agg.backoff_ms,
        "truncated_steps": agg.truncated_steps,
        "output_original_bytes": agg.output_original_bytes,
        "output_stored_bytes": agg.output_stored_bytes,
    })
}

fn report_json(report: &Report) -> Value {
    let by_tool: serde_json::Map<String, Value> = report
        .by_tool
        .iter()
        .map(|(tool, agg)| (tool.clone(), tool_json(agg, report.total_latency_ms)))
        .collect();
    let slowest: Vec<Value> = report
        .slowest
        .iter()
        .map(|rec| {
            json!({
                "step": rec.step,
                "id": rec.id,
                "tool": rec.tool,
                "status": rec.status,
                "latency_ms": rec.latency_ms,
                "share_pct": if report.total_latency_ms > 0.0 {
                    rec.latency_ms / report.total_latency_ms * 100.0
                } else {
                    0.0
                },
            })
        })
        .collect();
    json!({
        "total_steps": report.total_steps,
        "run_ids": report.run_ids,
        "malformed_lines": report.malformed_lines,
        "total_latency_ms": report.total_latency_ms,
        "total_retries": report.total_retries,
        "total_backoff_ms": report.total_backoff_ms,
        "retried_steps": report.retried.len(),
        "budget_skipped_steps": report.budget_skipped.len(),
        "checkpoint_skipped_steps": report.checkpoint_skipped.len(),
        "condition_skipped_steps": report.condition_skipped.len(),
        "expectation_failed_steps": report.expectation_failed.len(),
        "truncated_steps": report.truncated.len(),
        "total_output_original_bytes": report.total_output_original_bytes,
        "total_output_stored_bytes": report.total_output_stored_bytes,
        "by_status": report.by_status,
        "by_tool": by_tool,
        "slowest": slowest,
    })
}

/// The report as JSON, for a caller gating on it (`anvil report
/// --json`). Same numbers as the text render, machine-readable.
pub fn render_json(report: &Report, source: &str) -> String {
    let mut value = report_json(report);
    value["source"] = json!(source);
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

/// One status's counts in the two compared traces. Deltas are
/// new minus old throughout the comparison.
#[derive(Debug, Clone)]
pub struct StatusDelta {
    pub status: String,
    pub old: usize,
    pub new: usize,
    pub delta: i64,
}

/// One tool's aggregates in the two compared traces, with the
/// deltas a regression check reads. Percent deltas are `None`
/// when the old value is zero and the new is not: a percent of
/// nothing is not a number, and the render says so instead of
/// printing an infinity.
#[derive(Debug, Clone)]
pub struct ToolDelta {
    pub tool: String,
    pub old: ToolLatency,
    pub new: ToolLatency,
    pub count_delta: i64,
    pub ok_delta: i64,
    pub failed_delta: i64,
    pub denied_delta: i64,
    pub timeout_delta: i64,
    pub skipped_delta: i64,
    pub budget_skipped_delta: i64,
    pub checkpoint_skipped_delta: i64,
    pub condition_skipped_delta: i64,
    pub expectation_failed_delta: i64,
    pub retries_delta: i64,
    pub truncated_steps_delta: i64,
    pub total_ms_delta: f64,
    pub mean_ms_delta: f64,
    pub mean_pct_delta: Option<f64>,
    pub p95_ms_delta: f64,
    pub p95_pct_delta: Option<f64>,
}

/// Two trace reports compared: `new` against `old`, every delta
/// new minus old. Tools present in only one trace still get a
/// delta row (the absent side zero) and are also named in
/// `only_in_old` / `only_in_new`, because a tool appearing or
/// vanishing is itself the finding.
#[derive(Debug, Clone)]
pub struct Comparison {
    pub old: Report,
    pub new: Report,
    pub by_status: Vec<StatusDelta>,
    pub by_tool: Vec<ToolDelta>,
    pub only_in_old: Vec<String>,
    pub only_in_new: Vec<String>,
}

fn pct_delta(old: f64, new: f64) -> Option<f64> {
    if old == 0.0 {
        if new == 0.0 {
            Some(0.0)
        } else {
            None
        }
    } else {
        Some((new - old) / old * 100.0)
    }
}

fn count_delta(old: usize, new: usize) -> i64 {
    new as i64 - old as i64
}

/// Compare a new trace report against an old one. Pure: both
/// reports are already summarized, so comparing costs no re-read.
pub fn compare(old: &Report, new: &Report) -> Comparison {
    let mut statuses: Vec<String> = old.by_status.keys().cloned().collect();
    for status in new.by_status.keys() {
        if !statuses.contains(status) {
            statuses.push(status.clone());
        }
    }
    statuses.sort();
    let by_status = statuses
        .into_iter()
        .map(|status| {
            let o = old.by_status.get(&status).copied().unwrap_or(0);
            let n = new.by_status.get(&status).copied().unwrap_or(0);
            StatusDelta {
                status,
                old: o,
                new: n,
                delta: count_delta(o, n),
            }
        })
        .collect();

    let only_in_old: Vec<String> = old
        .by_tool
        .keys()
        .filter(|t| !new.by_tool.contains_key(*t))
        .cloned()
        .collect();
    let only_in_new: Vec<String> = new
        .by_tool
        .keys()
        .filter(|t| !old.by_tool.contains_key(*t))
        .cloned()
        .collect();

    let mut tools: Vec<String> = old.by_tool.keys().cloned().collect();
    for tool in new.by_tool.keys() {
        if !tools.contains(tool) {
            tools.push(tool.clone());
        }
    }
    tools.sort();
    let zero = ToolLatency::default();
    let by_tool = tools
        .into_iter()
        .map(|tool| {
            let o = old.by_tool.get(&tool).unwrap_or(&zero).clone();
            let n = new.by_tool.get(&tool).unwrap_or(&zero).clone();
            ToolDelta {
                tool,
                count_delta: count_delta(o.count, n.count),
                ok_delta: count_delta(o.ok, n.ok),
                failed_delta: count_delta(o.failed, n.failed),
                denied_delta: count_delta(o.denied, n.denied),
                timeout_delta: count_delta(o.timeout, n.timeout),
                skipped_delta: count_delta(o.skipped, n.skipped),
                budget_skipped_delta: count_delta(o.budget_skipped, n.budget_skipped),
                checkpoint_skipped_delta: count_delta(o.checkpoint_skipped, n.checkpoint_skipped),
                condition_skipped_delta: count_delta(o.condition_skipped, n.condition_skipped),
                expectation_failed_delta: count_delta(o.expectation_failed, n.expectation_failed),
                retries_delta: count_delta(o.retries, n.retries),
                truncated_steps_delta: count_delta(o.truncated_steps, n.truncated_steps),
                total_ms_delta: n.total_ms - o.total_ms,
                mean_ms_delta: n.mean_ms - o.mean_ms,
                mean_pct_delta: pct_delta(o.mean_ms, n.mean_ms),
                p95_ms_delta: n.p95_ms - o.p95_ms,
                p95_pct_delta: pct_delta(o.p95_ms, n.p95_ms),
                old: o,
                new: n,
            }
        })
        .collect();

    Comparison {
        old: old.clone(),
        new: new.clone(),
        by_status,
        by_tool,
        only_in_old,
        only_in_new,
    }
}

fn signed_i(delta: i64) -> String {
    format!("{delta:+}")
}

fn signed_f(delta: f64) -> String {
    format!("{delta:+.2}")
}

fn signed_pct(pct: Option<f64>) -> String {
    match pct {
        Some(p) => format!("{p:+.1}%"),
        None => "n/a (was 0)".to_string(),
    }
}

/// Render a comparison as plain text. Every delta is new minus
/// old, and the header says which trace is which, so the signs
/// cannot be read backwards.
pub fn render_comparison(cmp: &Comparison, old_source: &str, new_source: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "anvil trace comparison: {new_source} (new) vs {old_source} (old)");
    let _ = writeln!(
        out,
        "steps: {} -> {} ({})",
        cmp.old.total_steps,
        cmp.new.total_steps,
        signed_i(count_delta(cmp.old.total_steps, cmp.new.total_steps))
    );
    let _ = writeln!(
        out,
        "total step latency: {:.2} ms -> {:.2} ms ({} ms, {})",
        cmp.old.total_latency_ms,
        cmp.new.total_latency_ms,
        signed_f(cmp.new.total_latency_ms - cmp.old.total_latency_ms),
        signed_pct(pct_delta(cmp.old.total_latency_ms, cmp.new.total_latency_ms))
    );
    let _ = writeln!(
        out,
        "retries: {} -> {} ({}), backoff {} ms -> {} ms",
        cmp.old.total_retries,
        cmp.new.total_retries,
        signed_i(count_delta(cmp.old.total_retries, cmp.new.total_retries)),
        cmp.old.total_backoff_ms,
        cmp.new.total_backoff_ms
    );
    if !cmp.old.budget_skipped.is_empty() || !cmp.new.budget_skipped.is_empty() {
        let _ = writeln!(
            out,
            "budget skips: {} -> {} ({})",
            cmp.old.budget_skipped.len(),
            cmp.new.budget_skipped.len(),
            signed_i(count_delta(
                cmp.old.budget_skipped.len(),
                cmp.new.budget_skipped.len()
            ))
        );
    }
    if !cmp.old.checkpoint_skipped.is_empty() || !cmp.new.checkpoint_skipped.is_empty() {
        let _ = writeln!(
            out,
            "checkpoint skips: {} -> {} ({})",
            cmp.old.checkpoint_skipped.len(),
            cmp.new.checkpoint_skipped.len(),
            signed_i(count_delta(
                cmp.old.checkpoint_skipped.len(),
                cmp.new.checkpoint_skipped.len()
            ))
        );
    }
    if !cmp.old.condition_skipped.is_empty() || !cmp.new.condition_skipped.is_empty() {
        let _ = writeln!(
            out,
            "condition skips: {} -> {} ({})",
            cmp.old.condition_skipped.len(),
            cmp.new.condition_skipped.len(),
            signed_i(count_delta(
                cmp.old.condition_skipped.len(),
                cmp.new.condition_skipped.len()
            ))
        );
    }
    if !cmp.old.expectation_failed.is_empty() || !cmp.new.expectation_failed.is_empty() {
        let _ = writeln!(
            out,
            "expectation failures: {} -> {} ({})",
            cmp.old.expectation_failed.len(),
            cmp.new.expectation_failed.len(),
            signed_i(count_delta(
                cmp.old.expectation_failed.len(),
                cmp.new.expectation_failed.len()
            ))
        );
    }
    if !cmp.old.truncated.is_empty() || !cmp.new.truncated.is_empty() {
        let _ = writeln!(
            out,
            "output truncations: {} -> {} ({}), stored output bytes {} -> {}",
            cmp.old.truncated.len(),
            cmp.new.truncated.len(),
            signed_i(count_delta(cmp.old.truncated.len(), cmp.new.truncated.len())),
            cmp.old.total_output_stored_bytes,
            cmp.new.total_output_stored_bytes
        );
    }
    if !cmp.old.malformed_lines.is_empty() || !cmp.new.malformed_lines.is_empty() {
        let _ = writeln!(
            out,
            "malformed lines: {} (old) -> {} (new)",
            cmp.old.malformed_lines.len(),
            cmp.new.malformed_lines.len()
        );
    }

    let _ = writeln!(out, "\nsteps by status (old -> new):");
    if cmp.by_status.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for d in &cmp.by_status {
        let _ = writeln!(
            out,
            "  {:<14} {} -> {} ({})",
            d.status,
            d.old,
            d.new,
            signed_i(d.delta)
        );
    }

    let _ = writeln!(out, "\nper-tool deltas (new - old):");
    let _ = writeln!(
        out,
        "  {:<14} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>7} {:>11} {:>11} {:>11}",
        "tool", "count", "ok", "denied", "failed", "timeout", "skipped", "retries", "total ms",
        "mean ms", "p95 ms"
    );
    for d in &cmp.by_tool {
        let _ = writeln!(
            out,
            "  {:<14} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>7} {:>11} {:>11} {:>11}",
            d.tool,
            signed_i(d.count_delta),
            signed_i(d.ok_delta),
            signed_i(d.denied_delta),
            signed_i(d.failed_delta),
            signed_i(d.timeout_delta),
            signed_i(d.skipped_delta),
            signed_i(d.retries_delta),
            signed_f(d.total_ms_delta),
            signed_f(d.mean_ms_delta),
            signed_f(d.p95_ms_delta)
        );
        let _ = writeln!(
            out,
            "  {:<14} mean {:.2} -> {:.2} ms ({}), p95 {:.2} -> {:.2} ms ({})",
            "",
            d.old.mean_ms,
            d.new.mean_ms,
            signed_pct(d.mean_pct_delta),
            d.old.p95_ms,
            d.new.p95_ms,
            signed_pct(d.p95_pct_delta)
        );
    }
    if !cmp.only_in_new.is_empty() {
        let _ = writeln!(out, "\ntools only in new: {}", cmp.only_in_new.join(", "));
    }
    if !cmp.only_in_old.is_empty() {
        let _ = writeln!(out, "tools only in old: {}", cmp.only_in_old.join(", "));
    }

    let slowest = |report: &Report| match report.slowest.first() {
        Some(rec) => format!(
            "step {} {} {} {:.2} ms",
            rec.step, rec.tool, rec.status, rec.latency_ms
        ),
        None => "(none)".to_string(),
    };
    let _ = writeln!(out, "\nslowest step (old): {}", slowest(&cmp.old));
    let _ = writeln!(out, "slowest step (new): {}", slowest(&cmp.new));
    out
}

/// The comparison as JSON (`anvil report <new> --compare <old>
/// --json`): both reports in full, plus the delta rows, so a CI
/// gate can fail on a p95 regression without parsing text.
pub fn render_comparison_json(cmp: &Comparison, old_source: &str, new_source: &str) -> String {
    let by_tool: Vec<Value> = cmp
        .by_tool
        .iter()
        .map(|d| {
            json!({
                "tool": d.tool,
                "count_delta": d.count_delta,
                "ok_delta": d.ok_delta,
                "denied_delta": d.denied_delta,
                "failed_delta": d.failed_delta,
                "timeout_delta": d.timeout_delta,
                "skipped_delta": d.skipped_delta,
                "budget_skipped_delta": d.budget_skipped_delta,
                "checkpoint_skipped_delta": d.checkpoint_skipped_delta,
                "condition_skipped_delta": d.condition_skipped_delta,
                "expectation_failed_delta": d.expectation_failed_delta,
                "retries_delta": d.retries_delta,
                "truncated_steps_delta": d.truncated_steps_delta,
                "total_ms_delta": d.total_ms_delta,
                "mean_ms_delta": d.mean_ms_delta,
                "mean_pct_delta": d.mean_pct_delta,
                "p95_ms_delta": d.p95_ms_delta,
                "p95_pct_delta": d.p95_pct_delta,
            })
        })
        .collect();
    let by_status: Vec<Value> = cmp
        .by_status
        .iter()
        .map(|d| {
            json!({
                "status": d.status,
                "old": d.old,
                "new": d.new,
                "delta": d.delta,
            })
        })
        .collect();
    let value = json!({
        "old_source": old_source,
        "new_source": new_source,
        "old": report_json(&cmp.old),
        "new": report_json(&cmp.new),
        "by_status": by_status,
        "by_tool": by_tool,
        "only_in_old": cmp.only_in_old,
        "only_in_new": cmp.only_in_new,
    });
    serde_json::to_string_pretty(&value).unwrap_or_default()
}
