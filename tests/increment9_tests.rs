//! Increment 9: trace/report depth. `anvil report` gains
//! per-tool outcome counts (ok/denied/failed/timeout/skipped/
//! unknown/other), latency totals with share of the total step
//! latency, p99, retry and backoff aggregates per tool and per
//! run, run ids, slowest-step shares, a `--json` form, a
//! `--slowest N` list size, and `--compare <old>` diffing a new
//! trace against an old one (per-status and per-tool deltas, new
//! minus old, tools only in one trace named, percent deltas
//! refused when the old value is zero).

use anvil::report::{compare, render, render_comparison, render_comparison_json, render_json, summarize};
use serde_json::Value;
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test9-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One trace line with the fields the report reads.
fn line(step: usize, tool: &str, status: &str, latency_ms: f64) -> String {
    format!(
        r#"{{"run_id":"run-1","step":{step},"tool":"{tool}","permission":"read_only","args_hash":"aa","status":"{status}","latency_ms":{latency_ms}}}"#
    )
}

#[test]
fn per_tool_outcomes_split_count_by_final_status() {
    let trace = [
        line(0, "read_file", "ok", 1.0),
        line(1, "read_file", "ok", 3.0),
        line(2, "read_file", "denied", 0.0),
        line(3, "read_file", "failed", 2.0),
        line(4, "run_command", "timeout", 300.0),
        line(5, "write_file", "skipped_dependency", 0.0),
        line(6, "nope", "unknown_tool", 0.0),
        line(7, "read_file", "melted", 1.0),
    ]
    .join("\n");
    let rep = summarize(&trace, 5);
    let read = &rep.by_tool["read_file"];
    assert_eq!(read.count, 5);
    assert_eq!(read.ok, 2);
    assert_eq!(read.denied, 1);
    assert_eq!(read.failed, 1);
    assert_eq!(read.other, 1, "an unrecognized status is counted, not dropped");
    assert_eq!(
        read.count,
        read.ok + read.denied + read.failed + read.timeout + read.skipped + read.unknown_tool + read.other
    );
    assert_eq!(rep.by_tool["run_command"].timeout, 1);
    assert_eq!(rep.by_tool["write_file"].skipped, 1);
    assert_eq!(rep.by_tool["nope"].unknown_tool, 1);
    // Denied and skipped steps count against the ok rate: they
    // are steps the plan asked for that produced no result.
    assert!((read.ok_rate() - 0.4).abs() < 1e-9);
}

#[test]
fn per_tool_latency_total_share_and_p99() {
    // 100 read_file steps at 1..=100 ms, one run_command at
    // 1000 ms. Totals and shares are of summed step latency.
    let mut lines: Vec<String> = (0..100)
        .map(|i| line(i, "read_file", "ok", (i + 1) as f64))
        .collect();
    lines.push(line(100, "run_command", "ok", 1000.0));
    let rep = summarize(&lines.join("\n"), 5);
    let read = &rep.by_tool["read_file"];
    assert_eq!(read.total_ms, 5050.0);
    assert_eq!(read.mean_ms, 50.5);
    assert_eq!(read.p99_ms, 99.0);
    assert_eq!(read.max_ms, 100.0);
    assert_eq!(rep.total_latency_ms, 6050.0);
    // Per-tool totals sum to the report total.
    let summed: f64 = rep.by_tool.values().map(|t| t.total_ms).sum();
    assert_eq!(summed, rep.total_latency_ms);
    assert!((read.share_pct(rep.total_latency_ms) - 5050.0 / 6050.0 * 100.0).abs() < 1e-9);
    assert!((rep.by_tool["run_command"].share_pct(rep.total_latency_ms) - 1000.0 / 6050.0 * 100.0).abs() < 1e-9);
    // A zero total shares zero, never NaN.
    assert_eq!(read.share_pct(0.0), 0.0);
}

#[test]
fn retries_and_backoff_aggregate_per_tool_and_run() {
    let retried = r#"{"run_id":"run-1","step":0,"tool":"run_command","permission":"exec","args_hash":"aa","status":"ok","latency_ms":130.0,"attempts":[{"attempt":1,"status":"failed","latency_ms":10.0,"backoff_ms":50},{"attempt":2,"status":"failed","latency_ms":10.0,"backoff_ms":60},{"attempt":3,"status":"ok","latency_ms":10.0}]}"#;
    let trace = [
        retried.to_string(),
        line(1, "run_command", "ok", 5.0),
        line(2, "read_file", "ok", 1.0),
    ]
    .join("\n");
    let rep = summarize(&trace, 5);
    let cmd = &rep.by_tool["run_command"];
    assert_eq!(cmd.retried_steps, 1);
    assert_eq!(cmd.retries, 2, "extra attempts beyond the first");
    assert_eq!(cmd.backoff_ms, 110);
    assert_eq!(rep.by_tool["read_file"].retries, 0);
    assert_eq!(rep.total_retries, 2);
    assert_eq!(rep.total_backoff_ms, 110);
    let text = render(&rep, "trace.jsonl");
    assert!(text.contains("retries: 2 extra attempt(s) across 1 step(s), 110 ms backoff slept"), "{text}");
}

#[test]
fn run_ids_distinct_in_first_seen_order() {
    let trace = [
        r#"{"run_id":"run-b","step":0,"tool":"read_file","status":"ok","latency_ms":1.0}"#,
        r#"{"run_id":"run-a","step":1,"tool":"read_file","status":"ok","latency_ms":1.0}"#,
        r#"{"run_id":"run-b","step":2,"tool":"read_file","status":"ok","latency_ms":1.0}"#,
        r#"{"step":3,"tool":"read_file","status":"ok","latency_ms":1.0}"#,
    ]
    .join("\n");
    let rep = summarize(&trace, 5);
    assert_eq!(rep.run_ids, vec!["run-b".to_string(), "run-a".to_string()]);
    assert!(render(&rep, "t").contains("run ids: run-b, run-a"));
}

#[test]
fn slowest_steps_carry_share_and_ties_keep_trace_order() {
    let trace = [
        line(0, "read_file", "ok", 25.0),
        line(1, "write_file", "ok", 50.0),
        line(2, "list_dir", "ok", 25.0),
    ]
    .join("\n");
    let rep = summarize(&trace, 3);
    let steps: Vec<usize> = rep.slowest.iter().map(|r| r.step).collect();
    assert_eq!(steps, vec![1, 0, 2], "equal latencies keep trace order");
    let text = render(&rep, "t");
    assert!(text.contains("50.0% of total"), "{text}");
    assert!(text.contains("25.0% of total"), "{text}");
    // The list size is the caller's.
    assert_eq!(summarize(&trace, 1).slowest.len(), 1);
    assert_eq!(summarize(&trace, 0).slowest.len(), 0);
}

#[test]
fn render_shows_outcomes_table_and_no_retries_line_when_none() {
    let trace = [line(0, "read_file", "ok", 2.0), line(1, "read_file", "denied", 0.0)].join("\n");
    let text = render(&summarize(&trace, 5), "trace.jsonl");
    assert!(text.contains("per-tool outcomes:"), "{text}");
    assert!(text.contains("per-tool latency (ms):"), "{text}");
    assert!(text.contains("ok %"), "{text}");
    assert!(text.contains("share %"), "{text}");
    assert!(!text.contains("retries: "), "no retries, no retries line:\n{text}");
}

#[test]
fn empty_trace_reports_zeros_without_panicking() {
    let rep = summarize("", 5);
    assert_eq!(rep.total_steps, 0);
    assert_eq!(rep.total_latency_ms, 0.0);
    assert!(rep.by_tool.is_empty());
    let text = render(&rep, "empty.jsonl");
    assert!(text.contains("0 steps"), "{text}");
    let parsed: Value = serde_json::from_str(&render_json(&rep, "empty.jsonl")).unwrap();
    assert_eq!(parsed["total_steps"], 0);
    // Comparing two empty traces is all zeros, not a crash.
    let cmp = compare(&rep, &rep);
    assert!(cmp.by_tool.is_empty());
    assert!(render_comparison(&cmp, "old", "new").contains("steps: 0 -> 0 (+0)"));
}

#[test]
fn json_report_carries_the_same_numbers() {
    let trace = [
        line(0, "read_file", "ok", 3.0),
        line(1, "read_file", "failed", 1.0),
        "not json".to_string(),
    ]
    .join("\n");
    let rep = summarize(&trace, 5);
    let parsed: Value = serde_json::from_str(&render_json(&rep, "trace.jsonl")).unwrap();
    assert_eq!(parsed["source"], "trace.jsonl");
    assert_eq!(parsed["total_steps"], 2);
    assert_eq!(parsed["run_ids"][0], "run-1");
    assert_eq!(parsed["malformed_lines"][0], 3);
    assert_eq!(parsed["by_status"]["ok"], 1);
    assert_eq!(parsed["by_tool"]["read_file"]["count"], 2);
    assert_eq!(parsed["by_tool"]["read_file"]["ok"], 1);
    assert_eq!(parsed["by_tool"]["read_file"]["failed"], 1);
    assert_eq!(parsed["by_tool"]["read_file"]["ok_rate"], 0.5);
    assert_eq!(parsed["by_tool"]["read_file"]["total_ms"], 4.0);
    assert_eq!(parsed["by_tool"]["read_file"]["share_pct"], 100.0);
    assert_eq!(parsed["slowest"][0]["step"], 0);
    assert_eq!(parsed["slowest"][0]["share_pct"], 75.0);
}

#[test]
fn compare_deltas_are_new_minus_old() {
    let old = summarize(
        &[
            line(0, "read_file", "ok", 10.0),
            line(1, "read_file", "ok", 10.0),
            line(2, "run_command", "failed", 100.0),
        ]
        .join("\n"),
        5,
    );
    let new = summarize(
        &[
            line(0, "read_file", "ok", 20.0),
            line(1, "read_file", "failed", 20.0),
            line(2, "read_file", "ok", 20.0),
            line(3, "run_command", "ok", 50.0),
        ]
        .join("\n"),
        5,
    );
    let cmp = compare(&old, &new);
    let read = cmp.by_tool.iter().find(|d| d.tool == "read_file").unwrap();
    assert_eq!(read.count_delta, 1);
    assert_eq!(read.ok_delta, 0);
    assert_eq!(read.failed_delta, 1);
    assert_eq!(read.total_ms_delta, 40.0);
    assert_eq!(read.mean_ms_delta, 10.0);
    assert_eq!(read.mean_pct_delta, Some(100.0));
    let cmd = cmp.by_tool.iter().find(|d| d.tool == "run_command").unwrap();
    assert_eq!(cmd.failed_delta, -1);
    assert_eq!(cmd.ok_delta, 1);
    assert_eq!(cmd.mean_pct_delta, Some(-50.0));
    let ok = cmp.by_status.iter().find(|d| d.status == "ok").unwrap();
    assert_eq!((ok.old, ok.new, ok.delta), (2, 3, 1));
    assert!(cmp.only_in_old.is_empty() && cmp.only_in_new.is_empty());

    let text = render_comparison(&cmp, "old.jsonl", "new.jsonl");
    assert!(text.contains("new.jsonl (new) vs old.jsonl (old)"), "{text}");
    assert!(text.contains("steps: 3 -> 4 (+1)"), "{text}");
    assert!(text.contains("per-tool deltas (new - old):"), "{text}");
    assert!(text.contains("slowest step (old): step 2 run_command failed 100.00 ms"), "{text}");
    assert!(text.contains("slowest step (new): step 3 run_command ok 50.00 ms"), "{text}");
}

#[test]
fn compare_names_tools_only_in_one_trace_and_refuses_percent_of_zero() {
    let old = summarize(&line(0, "search_text", "ok", 0.0), 5);
    let new = summarize(
        &[line(0, "search_text", "ok", 5.0), line(1, "list_dir", "ok", 1.0)].join("\n"),
        5,
    );
    let cmp = compare(&old, &new);
    assert_eq!(cmp.only_in_new, vec!["list_dir".to_string()]);
    assert!(cmp.only_in_old.is_empty());
    // The appeared tool still gets a delta row from zero.
    let listed = cmp.by_tool.iter().find(|d| d.tool == "list_dir").unwrap();
    assert_eq!(listed.count_delta, 1);
    assert_eq!(listed.old.count, 0);
    // Mean went 0 -> 5: no honest percent exists.
    let search = cmp.by_tool.iter().find(|d| d.tool == "search_text").unwrap();
    assert_eq!(search.mean_pct_delta, None);
    let text = render_comparison(&cmp, "old", "new");
    assert!(text.contains("tools only in new: list_dir"), "{text}");
    assert!(text.contains("n/a (was 0)"), "{text}");
    // JSON carries null, not infinity.
    let parsed: Value = serde_json::from_str(&render_comparison_json(&cmp, "old", "new")).unwrap();
    let row = parsed["by_tool"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["tool"] == "search_text")
        .unwrap();
    assert!(row["mean_pct_delta"].is_null());
    assert_eq!(parsed["only_in_new"][0], "list_dir");
    assert_eq!(parsed["old"]["total_steps"], 1);
    assert_eq!(parsed["new"]["total_steps"], 2);
}

#[test]
fn compare_counts_malformed_lines_on_both_sides() {
    let old = summarize(&[line(0, "read_file", "ok", 1.0), "junk".to_string()].join("\n"), 5);
    let new = summarize(&line(0, "read_file", "ok", 1.0), 5);
    let cmp = compare(&old, &new);
    let text = render_comparison(&cmp, "old", "new");
    assert!(text.contains("malformed lines: 1 (old) -> 0 (new)"), "{text}");
}

#[test]
fn cli_report_json_compare_slowest_and_usage_errors() {
    let ws = temp_ws("cli");
    let old_path = ws.join("old.jsonl");
    let new_path = ws.join("new.jsonl");
    std::fs::write(
        &old_path,
        [line(0, "read_file", "ok", 10.0), line(1, "run_command", "failed", 90.0)].join("\n"),
    )
    .unwrap();
    std::fs::write(
        &new_path,
        [
            line(0, "read_file", "ok", 10.0),
            line(1, "read_file", "ok", 30.0),
            line(2, "run_command", "ok", 40.0),
        ]
        .join("\n"),
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_anvil");

    // Plain report with a slowest list of one.
    let out = std::process::Command::new(bin)
        .args(["report"])
        .arg(&new_path)
        .args(["--slowest", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("per-tool outcomes:"), "{stdout}");
    let slowest_section = stdout.split("slowest steps:").nth(1).unwrap();
    assert_eq!(slowest_section.matches("of total").count(), 1, "{stdout}");

    // JSON report parses and carries the aggregates.
    let out = std::process::Command::new(bin)
        .args(["report"])
        .arg(&new_path)
        .args(["--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["total_steps"], 3);
    assert_eq!(parsed["by_tool"]["read_file"]["count"], 2);

    // Comparison: positional trace is new, --compare is old.
    let out = std::process::Command::new(bin)
        .args(["report"])
        .arg(&new_path)
        .args(["--compare"])
        .arg(&old_path)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("steps: 2 -> 3 (+1)"), "{stdout}");
    assert!(stdout.contains("(new) vs"), "{stdout}");

    // Comparison as JSON.
    let out = std::process::Command::new(bin)
        .args(["report"])
        .arg(&new_path)
        .args(["--compare"])
        .arg(&old_path)
        .args(["--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["old"]["total_steps"], 2);
    assert_eq!(parsed["new"]["total_steps"], 3);

    // Usage and file errors exit 2.
    for args in [
        vec!["report".to_string(), new_path.display().to_string(), "--bogus".to_string()],
        vec!["report".to_string(), new_path.display().to_string(), "--compare".to_string()],
        vec!["report".to_string(), new_path.display().to_string(), "--slowest".to_string(), "many".to_string()],
        vec!["report".to_string(), ws.join("missing.jsonl").display().to_string()],
        vec![
            "report".to_string(),
            new_path.display().to_string(),
            "--compare".to_string(),
            ws.join("missing.jsonl").display().to_string(),
        ],
    ] {
        let out = std::process::Command::new(bin).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "args {args:?} should exit 2");
    }
}
