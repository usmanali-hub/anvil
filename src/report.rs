//! Trace summarization for `anvil report <trace.jsonl>`.
//!
//! Reads the JSONL trace the runtime writes and produces a plain-text
//! summary: steps by status, per-tool latency percentiles, the slowest
//! steps, denied steps with their reasons, and retried steps with
//! their attempt outcomes. Malformed lines are counted and named,
//! never silently dropped.

use serde::Deserialize;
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
    #[serde(default)]
    pub resolved_from: Vec<String>,
    #[serde(default)]
    pub attempts: Vec<AttemptLine>,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolLatency {
    pub count: usize,
    pub mean_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub total_steps: usize,
    pub malformed_lines: Vec<usize>,
    pub by_status: BTreeMap<String, usize>,
    pub by_tool: BTreeMap<String, ToolLatency>,
    pub slowest: Vec<TraceLine>,
    pub denied: Vec<TraceLine>,
    pub timed_out: Vec<TraceLine>,
    pub skipped: Vec<TraceLine>,
    pub fed_by: Vec<TraceLine>,
    /// Steps that took more than one attempt, in trace order.
    pub retried: Vec<TraceLine>,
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

    let mut by_status: BTreeMap<String, usize> = BTreeMap::new();
    let mut latencies: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut denied = Vec::new();
    let mut timed_out = Vec::new();
    let mut skipped = Vec::new();
    let mut fed_by = Vec::new();
    let mut retried = Vec::new();
    let mut total_latency_ms = 0.0;
    for rec in &records {
        *by_status.entry(rec.status.clone()).or_insert(0) += 1;
        latencies.entry(rec.tool.clone()).or_default().push(rec.latency_ms);
        total_latency_ms += rec.latency_ms;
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
            _ => {}
        }
    }

    let mut by_tool: BTreeMap<String, ToolLatency> = BTreeMap::new();
    for (tool, mut lats) in latencies {
        lats.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let count = lats.len();
        let mean = if count == 0 {
            0.0
        } else {
            lats.iter().sum::<f64>() / count as f64
        };
        by_tool.insert(
            tool,
            ToolLatency {
                count,
                mean_ms: mean,
                p50_ms: percentile(&lats, 50.0),
                p95_ms: percentile(&lats, 95.0),
                max_ms: lats.last().copied().unwrap_or(0.0),
            },
        );
    }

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
        by_status,
        by_tool,
        slowest,
        denied,
        timed_out,
        skipped,
        fed_by,
        retried,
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
    if !report.malformed_lines.is_empty() {
        let lines: Vec<String> = report.malformed_lines.iter().map(|n| n.to_string()).collect();
        let _ = writeln!(
            out,
            "malformed lines skipped: {} (lines {})",
            report.malformed_lines.len(),
            lines.join(", ")
        );
    }

    let _ = writeln!(out, "\nsteps by status:");
    if report.by_status.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for (status, count) in &report.by_status {
        let _ = writeln!(out, "  {status:<14} {count}");
    }

    let _ = writeln!(out, "\nper-tool latency (ms):");
    let _ = writeln!(
        out,
        "  {:<14} {:>6} {:>10} {:>10} {:>10} {:>10}",
        "tool", "count", "mean", "p50", "p95", "max"
    );
    for (tool, lat) in &report.by_tool {
        let _ = writeln!(
            out,
            "  {:<14} {:>6} {:>10.2} {:>10.2} {:>10.2} {:>10.2}",
            tool, lat.count, lat.mean_ms, lat.p50_ms, lat.p95_ms, lat.max_ms
        );
    }

    let _ = writeln!(out, "\nslowest steps:");
    if report.slowest.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for rec in &report.slowest {
        let _ = writeln!(
            out,
            "  step {:<4} {:<14} {:<12} {:>10.2} ms",
            rec.step, rec.tool, rec.status, rec.latency_ms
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
