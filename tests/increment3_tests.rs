use anvil::plan::{Plan, PlanError};
use anvil::policy::Policy;
use anvil::runtime::{Runtime, StepStatus};
use anvil::tools::builtin_tools;
use anvil::trace::TraceRecord;
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test3-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(json: &str) -> Plan {
    Plan::from_str(json).unwrap()
}

#[test]
fn batches_partition_consecutive_groups() {
    let p = plan(
        r#"{"steps":[
            {"tool":"read_file","args":{},"group":"a"},
            {"tool":"read_file","args":{},"group":"a"},
            {"tool":"read_file","args":{}},
            {"tool":"read_file","args":{},"group":"b"},
            {"tool":"read_file","args":{},"group":"b"},
            {"tool":"read_file","args":{},"group":"a"}
        ]}"#,
    );
    // A group name reused after a barrier starts a new batch.
    assert_eq!(
        p.execution_batches(),
        vec![vec![0, 1], vec![2], vec![3, 4], vec![5]]
    );
    let plain = plan(r#"{"steps":[{"tool":"read_file","args":{}},{"tool":"read_file","args":{}}]}"#);
    assert_eq!(plain.execution_batches(), vec![vec![0], vec![1]]);
}

#[test]
fn empty_group_is_a_plan_error() {
    assert!(matches!(
        Plan::from_str(r#"{"steps":[{"tool":"read_file","args":{},"group":""}]}"#),
        Err(PlanError::InvalidGroup(0))
    ));
    assert!(matches!(
        Plan::from_str(
            r#"{"steps":[{"tool":"read_file","args":{}},{"tool":"read_file","args":{},"group":"  "}]}"#
        ),
        Err(PlanError::InvalidGroup(1))
    ));
    assert!(Plan::from_str(r#"{"steps":[{"tool":"read_file","args":{},"group":"g"}]}"#).is_ok());
}

#[test]
fn parallel_batch_completes_all_steps() {
    let ws = temp_ws("batch-all");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"a.txt","content":"a"},"group":"w"},
            {"tool":"write_file","args":{"path":"b.txt","content":"b"},"group":"w"},
            {"tool":"write_file","args":{"path":"c.txt","content":"c"},"group":"w"},
            {"tool":"write_file","args":{"path":"d.txt","content":"d"},"group":"w"}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_total, 4);
    assert_eq!(summary.steps_ok, 4);
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        assert!(ws.join(name).exists(), "{name} should be written");
    }
    // Outcomes stay in step-index order.
    let steps: Vec<usize> = summary.outcomes.iter().map(|o| o.step).collect();
    assert_eq!(steps, vec![0, 1, 2, 3]);
}

#[test]
fn trace_ordered_by_index_despite_completion_order() {
    let ws = temp_ws("trace-order");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // Step 0 is the slowest, step 1 finishes first: completion order
    // differs from index order on purpose.
    let p = plan(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"sleep 0.4"},"group":"s"},
            {"tool":"run_command","args":{"command":"true"},"group":"s"},
            {"tool":"run_command","args":{"command":"sleep 0.15"},"group":"s"}
        ]}"#,
    );
    let mut streamed: Vec<usize> = Vec::new();
    let summary = {
        let mut sink = |record: &TraceRecord| streamed.push(record.step);
        runtime.run_with_sink(&p, Some(&trace), Some(&mut sink))
    };
    assert_eq!(summary.steps_ok, 3);
    // The stream saw completion order: the instant step first.
    assert_eq!(streamed.len(), 3);
    assert_eq!(streamed[0], 1, "fastest step streams first: {streamed:?}");
    assert_eq!(streamed[2], 0, "slowest step streams last: {streamed:?}");
    // The trace file and the summary stay in step-index order.
    let text = std::fs::read_to_string(&trace).unwrap();
    let trace_steps: Vec<u64> = text
        .lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["step"].as_u64().unwrap()
        })
        .collect();
    assert_eq!(trace_steps, vec![0, 1, 2]);
    let outcome_steps: Vec<usize> = summary.outcomes.iter().map(|o| o.step).collect();
    assert_eq!(outcome_steps, vec![0, 1, 2]);
}

#[test]
fn failing_step_in_batch_does_not_stop_others() {
    let ws = temp_ws("batch-fail");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"read_file","args":{"path":"missing.txt"},"group":"g"},
            {"tool":"write_file","args":{"path":"ok.txt","content":"fine"},"group":"g"},
            {"tool":"read_file","args":{"path":"missing.txt"},"group":"g"}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
    assert_eq!(summary.outcomes[1].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[2].status, StepStatus::Failed);
    assert_eq!(summary.steps_failed, 2);
    assert_eq!(summary.steps_ok, 1);
    assert!(ws.join("ok.txt").exists());
}

#[test]
fn denied_step_in_batch_is_recorded_and_mates_run() {
    let ws = temp_ws("batch-denied");
    std::fs::write(ws.join("seed.txt"), "seed").unwrap();
    let trace = ws.join("trace.jsonl");
    // Default policy: write_file is not allow-listed.
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"no.txt","content":"x"},"group":"g"},
            {"tool":"read_file","args":{"path":"seed.txt"},"group":"g"}
        ]}"#,
    );
    let summary = runtime.run(&p, Some(&trace));
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied);
    assert_eq!(summary.outcomes[1].status, StepStatus::Ok);
    assert_eq!(summary.steps_denied, 1);
    assert!(!ws.join("no.txt").exists(), "denied write must not create the file");
    let text = std::fs::read_to_string(&trace).unwrap();
    let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["status"], "denied");
    assert_eq!(first["step"], 0);
}

#[test]
fn timeout_in_batch_does_not_abort_mates() {
    let ws = temp_ws("batch-timeout");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"sleep 5"},"timeout_ms":200,"group":"g"},
            {"tool":"run_command","args":{"command":"echo quick"},"group":"g"},
            {"tool":"write_file","args":{"path":"done.txt","content":"done"},"group":"g"}
        ]}"#,
    );
    let started = std::time::Instant::now();
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Timeout);
    assert_eq!(summary.outcomes[1].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[2].status, StepStatus::Ok);
    assert_eq!(summary.steps_timeout, 1);
    assert!(started.elapsed().as_secs() < 3, "batch timeout must cut the sleep short");
    assert!(ws.join("done.txt").exists());
}

#[test]
fn barrier_step_sees_earlier_batch_effects() {
    let ws = temp_ws("barrier");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"shared.txt","content":"from batch"},"group":"w"},
            {"tool":"write_file","args":{"path":"other.txt","content":"other"},"group":"w"},
            {"tool":"read_file","args":{"path":"shared.txt"}},
            {"tool":"read_file","args":{"path":"other.txt"},"group":"r"},
            {"tool":"search_text","args":{"query":"batch"},"group":"r"}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 5);
    // The ungrouped barrier read observes the batch write.
    let read = summary.outcomes[2].result.as_ref().unwrap();
    assert_eq!(read["content"], "from batch");
    // The later group also observes the earlier batch.
    let search = summary.outcomes[4].result.as_ref().unwrap();
    assert_eq!(search["total_matches"], 1);
}

#[test]
fn parallel_batch_is_faster_than_sequential_sleeps() {
    let ws = temp_ws("batch-speed");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let seq = plan(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"sleep 0.3"}},
            {"tool":"run_command","args":{"command":"sleep 0.3"}},
            {"tool":"run_command","args":{"command":"sleep 0.3"}},
            {"tool":"run_command","args":{"command":"sleep 0.3"}}
        ]}"#,
    );
    let par = plan(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"sleep 0.3"},"group":"s"},
            {"tool":"run_command","args":{"command":"sleep 0.3"},"group":"s"},
            {"tool":"run_command","args":{"command":"sleep 0.3"},"group":"s"},
            {"tool":"run_command","args":{"command":"sleep 0.3"},"group":"s"}
        ]}"#,
    );
    let started = std::time::Instant::now();
    let seq_summary = runtime.run(&seq, None);
    let seq_elapsed = started.elapsed();
    let started = std::time::Instant::now();
    let par_summary = runtime.run(&par, None);
    let par_elapsed = started.elapsed();
    assert_eq!(seq_summary.steps_ok, 4);
    assert_eq!(par_summary.steps_ok, 4);
    assert!(
        par_elapsed < seq_elapsed / 2,
        "parallel {par_elapsed:?} should be well under sequential {seq_elapsed:?}"
    );
}

#[test]
fn stream_sink_receives_every_step_once() {
    let ws = temp_ws("stream-sink");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"a.txt","content":"a"},"group":"g"},
            {"tool":"write_file","args":{"path":"b.txt","content":"b"},"group":"g"},
            {"tool":"read_file","args":{"path":"a.txt"}}
        ]}"#,
    );
    let mut lines: Vec<String> = Vec::new();
    let summary = {
        let mut sink = |record: &TraceRecord| lines.push(record.to_json_line());
        runtime.run_with_sink(&p, Some(&trace), Some(&mut sink))
    };
    assert_eq!(summary.steps_ok, 3);
    assert_eq!(lines.len(), 3);
    let mut steps: Vec<u64> = lines
        .iter()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            assert_eq!(v["status"], "ok");
            assert!(v["run_id"].as_str().unwrap().starts_with("run-"));
            v["step"].as_u64().unwrap()
        })
        .collect();
    steps.sort_unstable();
    assert_eq!(steps, vec![0, 1, 2]);
    // The trace file still holds the same records, in index order.
    let text = std::fs::read_to_string(&trace).unwrap();
    assert_eq!(text.lines().count(), 3);
}

#[test]
fn cli_stream_flag_emits_trace_lines() {
    let ws = temp_ws("cli-stream");
    let plan_path = ws.join("plan.json");
    let policy_path = ws.join("policy.json");
    let trace = ws.join("trace.jsonl");
    std::fs::write(
        &plan_path,
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"a.txt","content":"a"},"group":"g"},
            {"tool":"write_file","args":{"path":"b.txt","content":"b"},"group":"g"},
            {"tool":"read_file","args":{"path":"a.txt"}}
        ]}"#,
    )
    .unwrap();
    std::fs::write(
        &policy_path,
        r#"{"allow_exec":["run_command"],"allow_write":["write_file"],"command_timeout_ms":5000,"output_cap_bytes":65536}"#,
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run"])
        .arg(&plan_path)
        .args(["--workspace"])
        .arg(&ws)
        .args(["--policy"])
        .arg(&policy_path)
        .args(["--trace"])
        .arg(&trace)
        .args(["--stream"])
        .output()
        .unwrap();
    assert!(out.status.success(), "cli run failed: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json_lines: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v.get("run_id").is_some() && v.get("args_hash").is_some())
        .collect();
    assert_eq!(json_lines.len(), 3, "stream should emit one JSON line per step:\n{stdout}");
    for line in &json_lines {
        assert_eq!(line["status"], "ok");
    }
    // The human summary still follows, and the trace file is ordered.
    assert!(stdout.contains("3 steps, 3 ok"));
    let text = std::fs::read_to_string(&trace).unwrap();
    let trace_steps: Vec<u64> = text
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["step"].as_u64().unwrap())
        .collect();
    assert_eq!(trace_steps, vec![0, 1, 2]);
}

#[test]
fn cli_without_stream_emits_no_trace_lines() {
    let ws = temp_ws("cli-nostream");
    let plan_path = ws.join("plan.json");
    std::fs::write(
        &plan_path,
        r#"{"steps":[{"tool":"list_dir","args":{}}]}"#,
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run"])
        .arg(&plan_path)
        .args(["--workspace"])
        .arg(&ws)
        .output()
        .unwrap();
    assert!(out.status.success(), "cli run failed: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("step 0"), "default output unchanged:\n{stdout}");
    assert!(
        !stdout.contains("args_hash"),
        "no trace JSON without --stream:\n{stdout}"
    );
}
