//! Increment 4: the bounded worker pool. A parallel batch runs on at
//! most `policy.max_workers` worker threads; queued steps start in
//! step-index order as workers free up. Ordering, failure isolation,
//! and streaming guarantees from increment 3 must survive the pool.

use anvil::plan::Plan;
use anvil::policy::{Permission, Policy, DEFAULT_MAX_WORKERS};
use anvil::runtime::{Runtime, StepStatus};
use anvil::sandbox::Sandbox;
use anvil::tools::{builtin_tools, ArgSpec, Tool, ToolRegistry, ToolResult, ToolSpec};
use anvil::trace::TraceRecord;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test4-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(json: &str) -> Plan {
    Plan::from_str(json).unwrap()
}

/// In-process probe tool: records how many executions overlap, so a
/// test can prove the pool cap from inside the steps themselves.
struct Probe {
    current: Arc<AtomicUsize>,
    max_seen: Arc<AtomicUsize>,
}

impl Tool for Probe {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "probe",
            description: "Sleep briefly while recording peak concurrency",
            permission: Permission::ReadOnly,
            args: vec![ArgSpec {
                name: "sleep_ms",
                kind: "integer",
                required: false,
                description: "How long to sleep (default 50)",
            }],
        }
    }

    fn run(
        &self,
        args: &Value,
        _sandbox: &Sandbox,
        _policy: &Policy,
        _step_timeout_ms: Option<u64>,
    ) -> ToolResult {
        let sleep_ms = args.get("sleep_ms").and_then(|v| v.as_u64()).unwrap_or(50);
        let now = self.current.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_seen.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
        self.current.fetch_sub(1, Ordering::SeqCst);
        Ok(json!({ "concurrent_at_start": now }))
    }
}

fn probe_registry() -> (ToolRegistry, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let current = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(Box::new(Probe {
        current: current.clone(),
        max_seen: max_seen.clone(),
    }));
    (reg, current, max_seen)
}

/// A tool that always panics, to prove a pooled worker survives it.
struct PanicTool;

impl Tool for PanicTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "panic_tool",
            description: "Always panics",
            permission: Permission::ReadOnly,
            args: vec![],
        }
    }

    fn run(
        &self,
        _args: &Value,
        _sandbox: &Sandbox,
        _policy: &Policy,
        _step_timeout_ms: Option<u64>,
    ) -> ToolResult {
        panic!("probe panic");
    }
}

fn pooled_policy(max_workers: usize) -> Policy {
    let mut policy = Policy::permissive();
    policy.max_workers = max_workers;
    policy
}

#[test]
fn pool_never_exceeds_the_cap() {
    let ws = temp_ws("cap");
    let (reg, current, max_seen) = probe_registry();
    let runtime = Runtime::new(reg, &ws, pooled_policy(3)).unwrap();
    let steps: Vec<String> = (0..12)
        .map(|_| r#"{"tool":"probe","args":{"sleep_ms":80},"group":"g"}"#.to_string())
        .collect();
    let p = plan(&format!(r#"{{"steps":[{}]}}"#, steps.join(",")));
    let started = std::time::Instant::now();
    let summary = runtime.run(&p, None);
    let elapsed = started.elapsed();
    assert_eq!(summary.steps_ok, 12);
    let peak = max_seen.load(Ordering::SeqCst);
    assert!(peak <= 3, "concurrency {peak} exceeded the pool cap of 3");
    assert!(peak >= 2, "batch never overlapped (peak {peak}); pool did not parallelize");
    assert_eq!(current.load(Ordering::SeqCst), 0, "probe executions leaked");
    // Sequential would take at least 12 x 80 ms = 960 ms.
    assert!(
        elapsed < std::time::Duration::from_millis(700),
        "pooled batch took {elapsed:?}, close to sequential"
    );
}

#[test]
fn pool_of_one_matches_sequential_execution() {
    let ws = temp_ws("pool-one");
    let (reg, _current, max_seen) = probe_registry();
    let runtime = Runtime::new(reg, &ws, pooled_policy(1)).unwrap();
    let grouped = plan(
        r#"{"steps":[
            {"tool":"probe","args":{"sleep_ms":60},"group":"g"},
            {"tool":"probe","args":{"sleep_ms":60},"group":"g"},
            {"tool":"probe","args":{"sleep_ms":60},"group":"g"},
            {"tool":"probe","args":{"sleep_ms":60},"group":"g"},
            {"tool":"probe","args":{"sleep_ms":60},"group":"g"}
        ]}"#,
    );
    let mut streamed: Vec<usize> = Vec::new();
    let started = std::time::Instant::now();
    let pooled = {
        let mut sink = |record: &TraceRecord| streamed.push(record.step);
        runtime.run_with_sink(&grouped, None, Some(&mut sink))
    };
    let pooled_elapsed = started.elapsed();
    // One worker: no overlap, completion order is index order, and
    // the wall clock is the sum of the sleeps, like sequential runs.
    assert_eq!(max_seen.load(Ordering::SeqCst), 1, "pool of 1 overlapped steps");
    assert_eq!(streamed, vec![0, 1, 2, 3, 4]);
    assert!(
        pooled_elapsed >= std::time::Duration::from_millis(250),
        "pool of 1 finished in {pooled_elapsed:?}; 5 x 60 ms sleeps cannot overlap"
    );

    // The same steps without a group, run sequentially, must produce
    // the same statuses in the same order.
    let sequential = plan(
        r#"{"steps":[
            {"tool":"probe","args":{"sleep_ms":60}},
            {"tool":"probe","args":{"sleep_ms":60}},
            {"tool":"probe","args":{"sleep_ms":60}},
            {"tool":"probe","args":{"sleep_ms":60}},
            {"tool":"probe","args":{"sleep_ms":60}}
        ]}"#,
    );
    let mut seq_streamed: Vec<usize> = Vec::new();
    let seq = {
        let mut sink = |record: &TraceRecord| seq_streamed.push(record.step);
        runtime.run_with_sink(&sequential, None, Some(&mut sink))
    };
    assert_eq!(seq_streamed, streamed);
    let pooled_statuses: Vec<StepStatus> = pooled.outcomes.iter().map(|o| o.status).collect();
    let seq_statuses: Vec<StepStatus> = seq.outcomes.iter().map(|o| o.status).collect();
    assert_eq!(pooled_statuses, seq_statuses);
    assert_eq!(pooled.steps_ok, 5);
}

#[test]
fn pooled_results_stay_index_ordered() {
    let ws = temp_ws("pooled-order");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, pooled_policy(2)).unwrap();
    // Eight steps, later steps sleep less: with two workers the
    // completion order differs from index order on purpose.
    let steps: Vec<String> = (0..8)
        .map(|i| {
            format!(
                r#"{{"tool":"run_command","args":{{"command":"sleep {:.2}"}},"group":"s"}}"#,
                (8 - i) as f64 * 0.05
            )
        })
        .collect();
    let p = plan(&format!(r#"{{"steps":[{}]}}"#, steps.join(",")));
    let mut streamed: Vec<usize> = Vec::new();
    let summary = {
        let mut sink = |record: &TraceRecord| streamed.push(record.step);
        runtime.run_with_sink(&p, Some(&trace), Some(&mut sink))
    };
    assert_eq!(summary.steps_ok, 8);
    // Outcomes and trace stay in step-index order.
    let outcome_steps: Vec<usize> = summary.outcomes.iter().map(|o| o.step).collect();
    assert_eq!(outcome_steps, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    let text = std::fs::read_to_string(&trace).unwrap();
    let trace_steps: Vec<u64> = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["step"].as_u64().unwrap())
        .collect();
    assert_eq!(trace_steps, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    // The stream is completion order: steps 0 and 1 start first, and
    // step 1 (0.35 s) finishes before step 0 (0.40 s).
    assert_eq!(streamed.len(), 8);
    let mut sorted = streamed.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec![0, 1, 2, 3, 4, 5, 6, 7], "stream missed a step");
    assert_eq!(streamed[0], 1, "stream should follow completion order: {streamed:?}");
    assert_ne!(streamed, vec![0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn panic_and_failure_in_pooled_batch_do_not_abort_others() {
    let ws = temp_ws("pooled-panic");
    let mut reg = builtin_tools();
    reg.register(Box::new(PanicTool));
    let runtime = Runtime::new(reg, &ws, pooled_policy(2)).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"a.txt","content":"a"},"group":"g"},
            {"tool":"panic_tool","args":{},"group":"g"},
            {"tool":"read_file","args":{"path":"missing.txt"},"group":"g"},
            {"tool":"write_file","args":{"path":"b.txt","content":"b"},"group":"g"},
            {"tool":"run_command","args":{"command":"true"},"group":"g"},
            {"tool":"write_file","args":{"path":"c.txt","content":"c"},"group":"g"}
        ]}"#,
    );
    let started = std::time::Instant::now();
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_total, 6);
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[1].status, StepStatus::Failed);
    assert!(
        summary.outcomes[1]
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("panicked"),
        "panic should be recorded as a failed step: {:?}",
        summary.outcomes[1].detail
    );
    assert_eq!(summary.outcomes[2].status, StepStatus::Failed);
    assert_eq!(summary.outcomes[3].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[4].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[5].status, StepStatus::Ok);
    assert_eq!(summary.steps_ok, 4);
    assert_eq!(summary.steps_failed, 2);
    // Steps queued behind the panic still ran: the worker survived.
    for name in ["a.txt", "b.txt", "c.txt"] {
        assert!(ws.join(name).exists(), "{name} should be written");
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

#[test]
fn zero_max_workers_is_rejected() {
    let ws = temp_ws("zero-workers");
    // Programmatic policy: Runtime::new refuses to start.
    let err = Runtime::new(builtin_tools(), &ws, pooled_policy(0))
        .err()
        .expect("runtime must reject max_workers of 0");
    assert!(
        err.to_string().contains("max_workers"),
        "error should name the setting: {err}"
    );
    // Policy file: loading refuses it too.
    let policy_path = ws.join("policy.json");
    std::fs::write(&policy_path, r#"{"max_workers":0}"#).unwrap();
    let err = Policy::from_file(&policy_path)
        .err()
        .expect("policy load must reject max_workers of 0");
    assert!(
        err.to_string().contains("max_workers"),
        "error should name the setting: {err}"
    );
}

#[test]
fn cli_rejects_zero_max_workers_policy() {
    let ws = temp_ws("cli-zero-workers");
    let plan_path = ws.join("plan.json");
    let policy_path = ws.join("policy.json");
    std::fs::write(&plan_path, r#"{"steps":[{"tool":"list_dir","args":{}}]}"#).unwrap();
    std::fs::write(
        &policy_path,
        r#"{"allow_exec":["run_command"],"allow_write":["write_file"],"max_workers":0}"#,
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run"])
        .arg(&plan_path)
        .args(["--workspace"])
        .arg(&ws)
        .args(["--policy"])
        .arg(&policy_path)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "cli should refuse the policy");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("max_workers"),
        "stderr should name the setting:\n{stderr}"
    );
}

#[test]
fn max_workers_defaults_to_four() {
    assert_eq!(DEFAULT_MAX_WORKERS, 4);
    assert_eq!(Policy::default().max_workers, 4);
    assert_eq!(Policy::permissive().max_workers, 4);
    // Absent from the policy JSON: the default applies.
    let parsed: Policy = serde_json::from_str("{}").unwrap();
    assert_eq!(parsed.max_workers, 4);
    // Present: the stated value wins.
    let parsed: Policy = serde_json::from_str(r#"{"max_workers":7}"#).unwrap();
    assert_eq!(parsed.max_workers, 7);
}
