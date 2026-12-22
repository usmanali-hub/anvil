//! Increment 5: dependency scheduling between steps. A step may
//! declare `depends_on` ids; it runs only when every dependency
//! completed ok, independent ready steps run in parallel on the
//! bounded pool, and dependents of a step that did not complete ok
//! are skipped with the reason traced. Plans without `depends_on`
//! keep the group/barrier scheduling exactly.

use anvil::plan::Plan;
use anvil::policy::{Permission, Policy};
use anvil::runtime::{Runtime, StepStatus};
use anvil::sandbox::Sandbox;
use anvil::tools::{builtin_tools, ArgSpec, Tool, ToolRegistry, ToolResult, ToolSpec};
use anvil::trace::TraceRecord;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test5-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(json: &str) -> Plan {
    Plan::from_str(json).unwrap()
}

fn pooled_policy(max_workers: usize) -> Policy {
    let mut policy = Policy::permissive();
    policy.max_workers = max_workers;
    policy
}

/// In-process probe tool: records peak concurrency, as in increment 4.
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

#[test]
fn diamond_runs_root_first_join_last() {
    let ws = temp_ws("diamond");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // Diamond: root writes, two branches read, join depends on both.
    // The join reads the file, so it can only succeed after the root.
    let p = plan(
        r#"{"steps":[
            {"id":"root","tool":"write_file","args":{"path":"in.txt","content":"anvil diamond\n"}},
            {"id":"left","tool":"search_text","args":{"query":"diamond"},"depends_on":["root"]},
            {"id":"right","tool":"list_dir","args":{"path":"."},"depends_on":["root"]},
            {"id":"join","tool":"read_file","args":{"path":"in.txt"},"depends_on":["left","right"]}
        ]}"#,
    );
    let mut streamed: Vec<String> = Vec::new();
    let summary = {
        let mut sink = |record: &TraceRecord| {
            streamed.push(record.id.clone().unwrap_or_default())
        };
        runtime.run_with_sink(&p, Some(&trace), Some(&mut sink))
    };
    assert_eq!(summary.steps_ok, 4);
    assert_eq!(summary.steps_skipped, 0);
    // Completion order respects the DAG: root first, join last,
    // branches in between in either order.
    assert_eq!(streamed.first().map(|s| s.as_str()), Some("root"));
    assert_eq!(streamed.last().map(|s| s.as_str()), Some("join"));
    let mut middle: Vec<&str> = streamed[1..3].iter().map(|s| s.as_str()).collect();
    middle.sort_unstable();
    assert_eq!(middle, vec!["left", "right"]);
    // Outcomes stay in step-index order and carry the graph.
    let ids: Vec<&str> = summary
        .outcomes
        .iter()
        .map(|o| o.id.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(ids, vec!["root", "left", "right", "join"]);
    assert_eq!(summary.outcomes[3].depends_on, vec!["left", "right"]);
    // The trace records id and depends_on, so the DAG order can be
    // reconstructed from the trace alone.
    let text = std::fs::read_to_string(&trace).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["id"], "root");
    assert!(lines[0].get("depends_on").is_none(), "root has no dependencies to record");
    assert_eq!(lines[3]["id"], "join");
    assert_eq!(lines[3]["depends_on"], json!(["left", "right"]));
    let trace_steps: Vec<u64> = lines.iter().map(|l| l["step"].as_u64().unwrap()).collect();
    assert_eq!(trace_steps, vec![0, 1, 2, 3], "trace file stays index-ordered");
}

#[test]
fn chain_order_comes_from_edges_not_file_order() {
    let ws = temp_ws("chain");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // Steps listed in reverse dependency order: c depends on b,
    // b depends on a. Execution must follow the chain a, b, c,
    // which is step indices 2, 1, 0.
    let p = plan(
        r#"{"steps":[
            {"id":"c","tool":"read_file","args":{"path":"chain.txt"},"depends_on":["b"]},
            {"id":"b","tool":"run_command","args":{"command":"printf 'chained\\n' >> chain.txt"},"depends_on":["a"]},
            {"id":"a","tool":"write_file","args":{"path":"chain.txt","content":"start\n"}}
        ]}"#,
    );
    let mut streamed: Vec<usize> = Vec::new();
    let summary = {
        let mut sink = |record: &TraceRecord| streamed.push(record.step);
        runtime.run_with_sink(&p, None, Some(&mut sink))
    };
    assert_eq!(streamed, vec![2, 1, 0], "chain must run a, b, c");
    assert_eq!(summary.steps_ok, 3);
    // The read in c saw both writes, proving b ran before c.
    let content = summary.outcomes[0].result.as_ref().unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(content, "start\nchained\n");
}

#[test]
fn cycle_is_rejected_naming_the_cycle() {
    let err = Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{},"depends_on":["b"]},
            {"id":"b","tool":"list_dir","args":{},"depends_on":["a"]}
        ]}"#,
    )
    .err()
    .expect("a two-step cycle must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("cycle"), "error should say cycle: {msg}");
    assert!(
        msg.contains("a -> b -> a") || msg.contains("b -> a -> b"),
        "error should name the cycle in order: {msg}"
    );

    // A longer cycle names every step in the loop.
    let err = Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{},"depends_on":["c"]},
            {"id":"b","tool":"list_dir","args":{},"depends_on":["a"]},
            {"id":"c","tool":"list_dir","args":{},"depends_on":["b"]},
            {"id":"outside","tool":"list_dir","args":{}}
        ]}"#,
    )
    .err()
    .expect("a three-step cycle must be rejected");
    let msg = err.to_string();
    for id in ["a", "b", "c"] {
        assert!(msg.contains(id), "cycle error should name {id}: {msg}");
    }

    // Depending on yourself is a cycle of one.
    let err = Plan::from_str(
        r#"{"steps":[{"id":"a","tool":"list_dir","args":{},"depends_on":["a"]}]}"#,
    )
    .err()
    .expect("a self-dependency must be rejected");
    assert!(
        err.to_string().contains("a -> a"),
        "self-cycle should be named: {err}"
    );
}

#[test]
fn unknown_duplicate_and_blank_ids_are_rejected() {
    // Unknown dependency id.
    let err = Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"list_dir","args":{},"depends_on":["nope"]}
        ]}"#,
    )
    .err()
    .expect("unknown dependency must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("nope"), "error should name the unknown id: {msg}");
    assert!(msg.contains("step 1"), "error should name the step: {msg}");

    // Duplicate step ids make edges ambiguous.
    let err = Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"a","tool":"list_dir","args":{}}
        ]}"#,
    )
    .err()
    .expect("duplicate ids must be rejected");
    assert!(err.to_string().contains("'a'"), "error should name the id: {err}");

    // The same dependency listed twice.
    let err = Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"list_dir","args":{},"depends_on":["a","a"]}
        ]}"#,
    )
    .err()
    .expect("a repeated dependency must be rejected");
    assert!(err.to_string().contains("'a'"), "error should name the id: {err}");

    // Blank id, and blank entry in depends_on.
    assert!(Plan::from_str(
        r#"{"steps":[{"id":"  ","tool":"list_dir","args":{}}]}"#
    )
    .is_err());
    assert!(Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"list_dir","args":{},"depends_on":[""]}
        ]}"#
    )
    .is_err());
}

#[test]
fn failed_dependency_skips_dependents_transitively() {
    let ws = temp_ws("skip-transitive");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // root fails (missing file); child and grandchild must be
    // skipped without running, so their writes never happen.
    let p = plan(
        r#"{"steps":[
            {"id":"root","tool":"read_file","args":{"path":"missing.txt"}},
            {"id":"child","tool":"write_file","args":{"path":"child.txt","content":"x"},"depends_on":["root"]},
            {"id":"grandchild","tool":"write_file","args":{"path":"grandchild.txt","content":"x"},"depends_on":["child"]}
        ]}"#,
    );
    let summary = runtime.run(&p, Some(&trace));
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
    assert_eq!(summary.outcomes[1].status, StepStatus::SkippedDependency);
    assert_eq!(summary.outcomes[2].status, StepStatus::SkippedDependency);
    assert_eq!(summary.steps_failed, 1);
    assert_eq!(summary.steps_skipped, 2, "skips are their own count, not failed");
    assert_eq!(summary.steps_ok, 0);
    // Each skip names the dependency that did not complete ok.
    let child_detail = summary.outcomes[1].detail.as_deref().unwrap_or_default();
    assert!(
        child_detail.contains("'root'") && child_detail.contains("failed"),
        "child skip should name root and its status: {child_detail}"
    );
    let grand_detail = summary.outcomes[2].detail.as_deref().unwrap_or_default();
    assert!(
        grand_detail.contains("'child'") && grand_detail.contains("skipped_dependency"),
        "grandchild skip should name child: {grand_detail}"
    );
    assert_eq!(summary.outcomes[1].latency_ms, 0.0, "a skipped step never ran");
    assert!(!ws.join("child.txt").exists(), "skipped write must not happen");
    assert!(!ws.join("grandchild.txt").exists(), "skipped write must not happen");
    // The trace carries the skip status and reason.
    let text = std::fs::read_to_string(&trace).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[1]["status"], "skipped_dependency");
    assert_eq!(lines[1]["depends_on"], json!(["root"]));
    assert!(lines[1]["detail"].as_str().unwrap().contains("'root'"));
}

#[test]
fn independent_branch_still_runs_when_another_fails() {
    let ws = temp_ws("independent");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // One branch fails at its root; the other branch is independent
    // and must run to completion. The join depends on both branches,
    // so the failed side skips it even though the other side is ok.
    let p = plan(
        r#"{"steps":[
            {"id":"bad-root","tool":"read_file","args":{"path":"missing.txt"}},
            {"id":"bad-child","tool":"list_dir","args":{},"depends_on":["bad-root"]},
            {"id":"good-root","tool":"write_file","args":{"path":"good.txt","content":"good\n"}},
            {"id":"good-child","tool":"read_file","args":{"path":"good.txt"},"depends_on":["good-root"]},
            {"id":"join","tool":"list_dir","args":{},"depends_on":["bad-child","good-child"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    let statuses: Vec<StepStatus> = summary.outcomes.iter().map(|o| o.status).collect();
    assert_eq!(
        statuses,
        vec![
            StepStatus::Failed,
            StepStatus::SkippedDependency,
            StepStatus::Ok,
            StepStatus::Ok,
            StepStatus::SkippedDependency,
        ]
    );
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(summary.steps_skipped, 2);
    assert!(ws.join("good.txt").exists());
}

#[test]
fn denied_and_timed_out_dependencies_skip_dependents() {
    // Denied: write_file is not allow-listed under the default policy.
    let ws = temp_ws("skip-denied");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"id":"write","tool":"write_file","args":{"path":"x.txt","content":"x"}},
            {"id":"read","tool":"read_file","args":{"path":"x.txt"},"depends_on":["write"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied);
    assert_eq!(summary.outcomes[1].status, StepStatus::SkippedDependency);
    assert!(
        summary.outcomes[1]
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("denied"),
        "skip should name the denied status: {:?}",
        summary.outcomes[1].detail
    );
    assert!(!ws.join("x.txt").exists());

    // Timed out: the dependency is killed by its per-step timeout.
    let ws = temp_ws("skip-timeout");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"id":"slow","tool":"run_command","args":{"command":"sleep 2"},"timeout_ms":200},
            {"id":"after","tool":"list_dir","args":{},"depends_on":["slow"]}
        ]}"#,
    );
    let started = std::time::Instant::now();
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Timeout);
    assert_eq!(summary.outcomes[1].status, StepStatus::SkippedDependency);
    assert!(
        summary.outcomes[1]
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("timeout"),
        "skip should name the timeout status: {:?}",
        summary.outcomes[1].detail
    );
    assert_eq!(summary.steps_timeout, 1);
    assert_eq!(summary.steps_skipped, 1);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn pool_cap_is_respected_with_dependencies() {
    let ws = temp_ws("pool-cap");
    let current = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(Box::new(Probe {
        current: current.clone(),
        max_seen: max_seen.clone(),
    }));
    let runtime = Runtime::new(reg, &ws, pooled_policy(3)).unwrap();
    // One root, twelve children that all become ready together, one
    // join. The pool cap of 3 must hold across the wide middle.
    let mut steps = vec![
        r#"{"id":"root","tool":"probe","args":{"sleep_ms":10}}"#.to_string(),
    ];
    for i in 0..12 {
        steps.push(format!(
            r#"{{"id":"child{i}","tool":"probe","args":{{"sleep_ms":80}},"depends_on":["root"]}}"#
        ));
    }
    let child_ids: Vec<String> = (0..12).map(|i| format!("\"child{i}\"")).collect();
    steps.push(format!(
        r#"{{"id":"join","tool":"probe","args":{{"sleep_ms":10}},"depends_on":[{}]}}"#,
        child_ids.join(",")
    ));
    let p = plan(&format!(r#"{{"steps":[{}]}}"#, steps.join(",")));
    let started = std::time::Instant::now();
    let summary = runtime.run(&p, None);
    let elapsed = started.elapsed();
    assert_eq!(summary.steps_ok, 14);
    let peak = max_seen.load(Ordering::SeqCst);
    assert!(peak <= 3, "concurrency {peak} exceeded the pool cap of 3");
    assert!(peak >= 2, "ready steps never overlapped (peak {peak})");
    assert_eq!(current.load(Ordering::SeqCst), 0, "probe executions leaked");
    // Sequential children alone would take 12 x 80 ms = 960 ms.
    assert!(
        elapsed < std::time::Duration::from_millis(750),
        "dependency run took {elapsed:?}, close to sequential"
    );
}

#[test]
fn independent_branches_overlap_in_wall_clock() {
    let ws = temp_ws("overlap");
    let runtime = Runtime::new(builtin_tools(), &ws, pooled_policy(4)).unwrap();
    // Four independent 200 ms sleeps between root and join: the DAG
    // wall clock should be near one sleep, not four.
    let p = plan(
        r#"{"steps":[
            {"id":"root","tool":"run_command","args":{"command":"true"}},
            {"id":"s1","tool":"run_command","args":{"command":"sleep 0.2"},"depends_on":["root"]},
            {"id":"s2","tool":"run_command","args":{"command":"sleep 0.2"},"depends_on":["root"]},
            {"id":"s3","tool":"run_command","args":{"command":"sleep 0.2"},"depends_on":["root"]},
            {"id":"s4","tool":"run_command","args":{"command":"sleep 0.2"},"depends_on":["root"]},
            {"id":"join","tool":"run_command","args":{"command":"true"},"depends_on":["s1","s2","s3","s4"]}
        ]}"#,
    );
    let started = std::time::Instant::now();
    let summary = runtime.run(&p, None);
    let elapsed = started.elapsed();
    assert_eq!(summary.steps_ok, 6);
    assert!(
        elapsed < std::time::Duration::from_millis(550),
        "four parallel sleeps took {elapsed:?}; sequential would be 800 ms plus"
    );
}

#[test]
fn plan_without_depends_on_behaves_exactly_as_before() {
    let ws = temp_ws("compat");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // The increment-3/4 shape: a parallel group, a barrier read that
    // observes the batch, no ids, no depends_on anywhere.
    let p = plan(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"a.txt","content":"first\n"},"group":"setup"},
            {"tool":"write_file","args":{"path":"b.txt","content":"second\n"},"group":"setup"},
            {"tool":"read_file","args":{"path":"a.txt"}},
            {"tool":"search_text","args":{"query":"second"},"group":"inspect"},
            {"tool":"list_dir","args":{"path":"."},"group":"inspect"}
        ]}"#,
    );
    assert!(!p.has_dependencies());
    let summary = runtime.run(&p, Some(&trace));
    assert_eq!(summary.steps_ok, 5);
    assert_eq!(summary.steps_skipped, 0);
    // A failure in a plan without dependencies still does not stop
    // later steps: skip semantics belong to dependency edges only.
    let p = plan(
        r#"{"steps":[
            {"tool":"read_file","args":{"path":"missing.txt"}},
            {"tool":"write_file","args":{"path":"after.txt","content":"ran\n"}}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
    assert_eq!(summary.outcomes[1].status, StepStatus::Ok);
    assert!(ws.join("after.txt").exists());
    // Trace lines for a plan without dependencies carry no id or
    // depends_on fields: the earlier trace shape is unchanged.
    let text = std::fs::read_to_string(&trace).unwrap();
    for line in text.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        assert!(v.get("id").is_none(), "unexpected id in trace line: {line}");
        assert!(
            v.get("depends_on").is_none(),
            "unexpected depends_on in trace line: {line}"
        );
    }
    // The shipped examples still parse and classify as before.
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let parallel = Plan::from_file(&manifest.join("examples/parallel-plan.json")).unwrap();
    assert!(!parallel.has_dependencies());
    let deps = Plan::from_file(&manifest.join("examples/deps-plan.json")).unwrap();
    assert!(deps.has_dependencies());
}

#[test]
fn group_and_depends_on_cannot_be_mixed() {
    let err = Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{},"group":"g"},
            {"id":"b","tool":"list_dir","args":{},"depends_on":["a"]}
        ]}"#,
    )
    .err()
    .expect("mixing group and depends_on must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("group") && msg.contains("depends_on"),
        "error should name both modes: {msg}"
    );
}

#[test]
fn cli_runs_the_deps_example() {
    let ws = temp_ws("cli-deps");
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let trace = ws.join("trace.jsonl");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run"])
        .arg(manifest.join("examples/deps-plan.json"))
        .args(["--workspace"])
        .arg(&ws)
        .args(["--policy"])
        .arg(manifest.join("examples/policy.json"))
        .args(["--trace"])
        .arg(&trace)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "deps example should succeed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("4 steps, 4 ok"), "unexpected summary:\n{stdout}");
    let text = std::fs::read_to_string(&trace).unwrap();
    assert!(text.contains("\"depends_on\":[\"search-input\",\"list-notes\"]"));
}
