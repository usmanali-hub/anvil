//! Increment 7: per-step retries with backoff. A step may declare
//! `max_retries` and `retry_backoff_ms`; a failed or timed-out
//! attempt is retried after a deterministic exponential backoff,
//! with the retry count and every delay clamped to the policy
//! caps (`max_retries_cap`, `max_backoff_ms`). Denials, unknown
//! tools, bad arguments, and skipped dependencies are never
//! retried. Every attempt is recorded in the outcome and in the
//! step's trace line, dependents wait for the final outcome, and
//! a nonzero command exit is a failure whose output is kept.

use anvil::plan::Plan;
use anvil::policy::{Permission, Policy};
use anvil::report;
use anvil::retry::RetryConfig;
use anvil::runtime::{Runtime, StepStatus};
use anvil::sandbox::Sandbox;
use anvil::tools::{builtin_tools, ArgSpec, Tool, ToolError, ToolRegistry, ToolResult, ToolSpec};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test7-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(json: &str) -> Plan {
    Plan::from_str(json).unwrap()
}

fn trace_lines(path: &PathBuf) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Shell command that fails until its third run, counting runs in
/// a counter file inside the workspace.
const FLAKY_UNTIL_3: &str =
    "n=$(cat counter.txt 2>/dev/null || echo 0); n=$((n+1)); echo $n > counter.txt; [ $n -ge 3 ]";

/// Shell command that counts its runs and always fails.
const ALWAYS_FAILS: &str =
    "n=$(cat counter.txt 2>/dev/null || echo 0); n=$((n+1)); echo $n > counter.txt; exit 1";

fn attempt_statuses(outcome: &anvil::runtime::StepOutcome) -> Vec<&str> {
    outcome.attempts.iter().map(|a| a.status.as_str()).collect()
}

#[test]
fn flaky_command_recovers_on_retry_and_every_attempt_is_traced() {
    let ws = temp_ws("flaky");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[
            {{"tool":"run_command","args":{{"command":"{FLAKY_UNTIL_3}"}},
             "max_retries":3,"retry_backoff_ms":1}},
            {{"tool":"list_dir","args":{{"path":"."}}}}
        ]}}"#
    ));
    let summary = runtime.run(&p, Some(&trace));
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(summary.steps_retried, 1);
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.status, StepStatus::Ok);
    assert_eq!(attempt_statuses(outcome), vec!["failed", "failed", "ok"]);
    assert_eq!(
        outcome.attempts.iter().map(|a| a.attempt).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    // Exponential backoff from the declared base of 1 ms.
    assert_eq!(outcome.attempts[0].backoff_ms, 1);
    assert_eq!(outcome.attempts[1].backoff_ms, 2);
    assert_eq!(outcome.attempts[2].backoff_ms, 0);
    assert_eq!(outcome.result.as_ref().unwrap()["exit_code"], 0);
    // The trace line carries every attempt with its number and
    // outcome; the single-attempt step's line keeps the old shape.
    let lines = trace_lines(&trace);
    let attempts = lines[0]["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0]["attempt"], 1);
    assert_eq!(attempts[0]["status"], "failed");
    assert_eq!(attempts[0]["backoff_ms"], 1);
    assert_eq!(attempts[2]["attempt"], 3);
    assert_eq!(attempts[2]["status"], "ok");
    assert!(attempts[2].get("backoff_ms").is_none());
    assert!(lines[1].get("attempts").is_none());
}

#[test]
fn exhausting_retries_fails_the_step_and_keeps_the_last_output() {
    let ws = temp_ws("exhaust");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[{{"tool":"run_command",
            "args":{{"command":"{ALWAYS_FAILS}"}},
            "max_retries":2,"retry_backoff_ms":1}}]}}"#
    ));
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_failed, 1);
    assert_eq!(summary.steps_retried, 1);
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.status, StepStatus::Failed);
    assert_eq!(attempt_statuses(outcome), vec!["failed", "failed", "failed"]);
    assert!(
        outcome.detail.as_deref().unwrap().contains("code 1"),
        "detail should name the exit code: {:?}",
        outcome.detail
    );
    // The final attempt's captured output is kept as the result.
    assert_eq!(outcome.result.as_ref().unwrap()["exit_code"], 1);
    assert_eq!(std::fs::read_to_string(ws.join("counter.txt")).unwrap(), "3\n");
}

#[test]
fn nonzero_exit_without_retries_is_one_failed_attempt_with_output() {
    let ws = temp_ws("nonzero");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[{"tool":"run_command",
            "args":{"command":"echo some-out; echo some-err >&2; exit 3"}}]}"#,
    );
    let summary = runtime.run(&p, Some(&trace));
    assert_eq!(summary.steps_failed, 1);
    assert_eq!(summary.steps_retried, 0);
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.status, StepStatus::Failed);
    assert_eq!(outcome.attempts.len(), 1);
    let result = outcome.result.as_ref().unwrap();
    assert_eq!(result["exit_code"], 3);
    assert!(result["stdout"].as_str().unwrap().contains("some-out"));
    assert!(result["stderr"].as_str().unwrap().contains("some-err"));
    // One attempt: no attempts list in the trace, and the output
    // itself never reaches the trace.
    let lines = trace_lines(&trace);
    assert!(lines[0].get("attempts").is_none());
    let trace_text = std::fs::read_to_string(&trace).unwrap();
    assert!(!trace_text.contains("some-out"), "trace leaked stdout: {trace_text}");
}

#[test]
fn policy_denial_is_never_retried() {
    let ws = temp_ws("denied-policy");
    // Default policy allow-lists nothing: the write is denied.
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let p = plan(
        r#"{"steps":[{"tool":"write_file",
            "args":{"path":"x.txt","content":"hi"},
            "max_retries":3,"retry_backoff_ms":1}]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_denied, 1);
    assert_eq!(summary.outcomes[0].attempts.len(), 1);
    assert!(!ws.join("x.txt").exists());
}

#[test]
fn sandbox_denial_is_never_retried() {
    let ws = temp_ws("denied-sandbox");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[{"tool":"read_file","args":{"path":"../outside.txt"},
            "max_retries":3,"retry_backoff_ms":1}]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied);
    assert_eq!(summary.outcomes[0].attempts.len(), 1);
}

#[test]
fn unknown_tool_and_bad_arguments_are_never_retried() {
    let ws = temp_ws("no-retry-known");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"no_such_tool","args":{},"max_retries":3,"retry_backoff_ms":1},
            {"tool":"read_file","args":{},"max_retries":3,"retry_backoff_ms":1}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::UnknownTool);
    assert_eq!(summary.outcomes[0].attempts.len(), 1);
    assert_eq!(summary.outcomes[1].status, StepStatus::Failed);
    assert_eq!(summary.outcomes[1].attempts.len(), 1);
    assert!(
        summary.outcomes[1]
            .detail
            .as_deref()
            .unwrap()
            .contains("bad arguments")
    );
}

/// A tool that fails with a tool error a fixed number of times,
/// then succeeds: retries are not a run_command special case.
struct FlakyTool {
    failures_left: AtomicUsize,
}

impl Tool for FlakyTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "flaky_tool",
            description: "Fail a few times, then succeed",
            permission: Permission::ReadOnly,
            args: vec![ArgSpec {
                name: "value",
                kind: "any",
                required: false,
                description: "Ignored",
            }],
        }
    }

    fn run(
        &self,
        _args: &Value,
        _sandbox: &Sandbox,
        _policy: &Policy,
        _step_timeout_ms: Option<u64>,
    ) -> ToolResult {
        let before = self
            .failures_left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                Some(n.saturating_sub(1))
            })
            .unwrap();
        if before > 0 {
            Err(ToolError::Failed("transient upstream error".to_string()))
        } else {
            Ok(json!({"recovered": true}))
        }
    }
}

#[test]
fn generic_tool_error_is_retried_until_it_succeeds() {
    let ws = temp_ws("flaky-tool");
    let mut reg = ToolRegistry::new();
    reg.register(Box::new(FlakyTool {
        failures_left: AtomicUsize::new(2),
    }));
    let runtime = Runtime::new(reg, &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[{"tool":"flaky_tool","args":{},
            "max_retries":3,"retry_backoff_ms":1}]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 1);
    assert_eq!(
        attempt_statuses(&summary.outcomes[0]),
        vec!["failed", "failed", "ok"]
    );
    assert_eq!(summary.outcomes[0].result.as_ref().unwrap()["recovered"], true);
}

#[test]
fn missing_file_read_is_retried_as_a_tool_error() {
    let ws = temp_ws("missing-file");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[{"tool":"read_file","args":{"path":"nope.txt"},
            "max_retries":2,"retry_backoff_ms":1}]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
    assert_eq!(summary.outcomes[0].attempts.len(), 3);
}

#[test]
fn policy_cap_clamps_a_plan_that_asks_for_more_retries() {
    let ws = temp_ws("cap-retries");
    let mut policy = Policy::permissive();
    policy.max_retries_cap = 2;
    let runtime = Runtime::new(builtin_tools(), &ws, policy).unwrap();
    // The plan asks for 10 retries; the operator cap is 2, so the
    // step runs 3 times in total, not 11.
    let p = plan(&format!(
        r#"{{"steps":[{{"tool":"run_command",
            "args":{{"command":"{ALWAYS_FAILS}"}},
            "max_retries":10,"retry_backoff_ms":1}}]}}"#
    ));
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].attempts.len(), 3);
    assert_eq!(std::fs::read_to_string(ws.join("counter.txt")).unwrap(), "3\n");
}

#[test]
fn policy_cap_of_zero_disables_retries() {
    let ws = temp_ws("cap-zero");
    let mut policy = Policy::permissive();
    policy.max_retries_cap = 0;
    let runtime = Runtime::new(builtin_tools(), &ws, policy).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[{{"tool":"run_command",
            "args":{{"command":"{ALWAYS_FAILS}"}},
            "max_retries":3,"retry_backoff_ms":1}}]}}"#
    ));
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
    assert_eq!(summary.outcomes[0].attempts.len(), 1);
}

#[test]
fn default_policy_cap_is_three_retries() {
    let ws = temp_ws("cap-default");
    assert_eq!(Policy::default().max_retries_cap, 3);
    assert_eq!(Policy::default().max_backoff_ms, 5000);
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[{{"tool":"run_command",
            "args":{{"command":"{ALWAYS_FAILS}"}},
            "max_retries":10,"retry_backoff_ms":1}}]}}"#
    ));
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].attempts.len(), 4);
}

#[test]
fn backoff_is_exponential_and_actually_slept() {
    let ws = temp_ws("backoff-sleep");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[{{"tool":"run_command",
            "args":{{"command":"{ALWAYS_FAILS}"}},
            "max_retries":2,"retry_backoff_ms":20}}]}}"#
    ));
    let started = Instant::now();
    let summary = runtime.run(&p, None);
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.attempts[0].backoff_ms, 20);
    assert_eq!(outcome.attempts[1].backoff_ms, 40);
    // 20 + 40 ms of backoff is inside both the wall clock and
    // the step's latency.
    assert!(elapsed_ms >= 55.0, "backoff not slept: {elapsed_ms:.1} ms");
    assert!(outcome.latency_ms >= 55.0, "latency excludes backoff: {}", outcome.latency_ms);
}

#[test]
fn policy_backoff_cap_clamps_every_delay() {
    let ws = temp_ws("cap-backoff");
    let mut policy = Policy::permissive();
    policy.max_backoff_ms = 5;
    let runtime = Runtime::new(builtin_tools(), &ws, policy).unwrap();
    // The plan asks for a 60-second base backoff; the operator
    // cap is 5 ms, so both delays are 5 ms and the run is fast.
    let p = plan(&format!(
        r#"{{"steps":[{{"tool":"run_command",
            "args":{{"command":"{ALWAYS_FAILS}"}},
            "max_retries":2,"retry_backoff_ms":60000}}]}}"#
    ));
    let started = Instant::now();
    let summary = runtime.run(&p, None);
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.attempts[0].backoff_ms, 5);
    assert_eq!(outcome.attempts[1].backoff_ms, 5);
    assert!(elapsed_ms < 1000.0, "backoff cap not applied: {elapsed_ms:.1} ms");
}

#[test]
fn retry_config_resolution_and_delay_schedule() {
    // Declared values clamp to the policy caps; an omitted
    // backoff takes the default base, still capped; a backoff
    // without max_retries is inert.
    let mut policy = Policy::permissive();
    policy.max_retries_cap = 2;
    policy.max_backoff_ms = 50;
    let p = plan(
        r#"{"steps":[
            {"tool":"list_dir","args":{},"max_retries":9,"retry_backoff_ms":9999},
            {"tool":"list_dir","args":{},"max_retries":1},
            {"tool":"list_dir","args":{},"retry_backoff_ms":10},
            {"tool":"list_dir","args":{}}
        ]}"#,
    );
    let clamped = RetryConfig::effective(&p.steps[0], &policy);
    assert_eq!(clamped.max_retries, 2);
    assert_eq!(clamped.base_backoff_ms, 50);
    let defaulted = RetryConfig::effective(&p.steps[1], &policy);
    assert_eq!(defaulted.max_retries, 1);
    assert_eq!(defaulted.base_backoff_ms, 50, "default base 100 clamped to cap 50");
    assert_eq!(RetryConfig::effective(&p.steps[2], &policy).max_retries, 0);
    assert_eq!(RetryConfig::effective(&p.steps[3], &policy).max_retries, 0);

    // The delay schedule doubles from the base and stops at the
    // cap; huge declared values saturate instead of overflowing.
    let config = RetryConfig {
        max_retries: 10,
        base_backoff_ms: 100,
        max_backoff_ms: 5000,
    };
    let delays: Vec<u64> = (1..=8).map(|k| config.delay_before_retry(k)).collect();
    assert_eq!(delays, vec![100, 200, 400, 800, 1600, 3200, 5000, 5000]);
    let huge = RetryConfig {
        max_retries: u32::MAX,
        base_backoff_ms: u64::MAX / 2,
        max_backoff_ms: 5000,
    };
    assert_eq!(huge.delay_before_retry(60), 5000);
    assert_eq!(huge.delay_before_retry(u32::MAX), 5000);
}

#[test]
fn success_on_retry_unblocks_dependents() {
    let ws = temp_ws("deps-unblocked");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[
            {{"id":"flaky","tool":"run_command",
              "args":{{"command":"{FLAKY_UNTIL_3}"}},
              "max_retries":3,"retry_backoff_ms":1}},
            {{"id":"after","tool":"write_file",
              "args":{{"path":"after.txt","content":"ran\n"}},
              "depends_on":["flaky"]}}
        ]}}"#
    ));
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(summary.steps_skipped, 0);
    assert_eq!(summary.outcomes[0].attempts.len(), 3);
    assert_eq!(std::fs::read_to_string(ws.join("after.txt")).unwrap(), "ran\n");
}

#[test]
fn exhausting_retries_skips_dependents_transitively() {
    let ws = temp_ws("deps-skipped");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[
            {{"id":"flaky","tool":"run_command",
              "args":{{"command":"{ALWAYS_FAILS}"}},
              "max_retries":1,"retry_backoff_ms":1}},
            {{"id":"child","tool":"write_file",
              "args":{{"path":"child.txt","content":"ran\n"}},
              "depends_on":["flaky"],"max_retries":5,"retry_backoff_ms":1}},
            {{"id":"grandchild","tool":"write_file",
              "args":{{"path":"grandchild.txt","content":"ran\n"}},
              "depends_on":["child"]}},
            {{"id":"independent","tool":"write_file",
              "args":{{"path":"independent.txt","content":"ran\n"}}}}
        ]}}"#
    ));
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_failed, 1);
    assert_eq!(summary.steps_skipped, 2);
    assert_eq!(summary.steps_ok, 1);
    assert_eq!(summary.outcomes[0].attempts.len(), 2);
    // A skipped step never runs, so it is never retried either,
    // whatever max_retries it declares.
    assert_eq!(summary.outcomes[1].status, StepStatus::SkippedDependency);
    assert!(summary.outcomes[1].attempts.is_empty());
    assert!(
        summary.outcomes[1]
            .detail
            .as_deref()
            .unwrap()
            .contains("dependency 'flaky' ended with status failed")
    );
    assert_eq!(summary.outcomes[2].status, StepStatus::SkippedDependency);
    assert!(
        summary.outcomes[2]
            .detail
            .as_deref()
            .unwrap()
            .contains("dependency 'child' ended with status skipped_dependency")
    );
    assert!(!ws.join("child.txt").exists());
    assert!(!ws.join("grandchild.txt").exists());
    assert!(ws.join("independent.txt").exists());
}

#[test]
fn retry_inside_a_parallel_group_keeps_batch_order() {
    let ws = temp_ws("group-retry");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[
            {{"tool":"run_command","args":{{"command":"{FLAKY_UNTIL_3}"}},
              "group":"g","max_retries":3,"retry_backoff_ms":1}},
            {{"tool":"write_file","args":{{"path":"mate.txt","content":"ran\n"}},
              "group":"g"}}
        ]}}"#
    ));
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(summary.outcomes[0].step, 0);
    assert_eq!(summary.outcomes[0].attempts.len(), 3);
    assert_eq!(summary.outcomes[1].attempts.len(), 1);
    assert!(ws.join("mate.txt").exists());
}

#[test]
fn timed_out_attempt_is_retried() {
    let ws = temp_ws("timeout-retry");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // First run sleeps past the step timeout; second run is fast.
    let command = "n=$(cat counter.txt 2>/dev/null || echo 0); n=$((n+1)); \
                   echo $n > counter.txt; if [ $n -lt 2 ]; then sleep 2; fi; echo done";
    let p = plan(&format!(
        r#"{{"steps":[{{"tool":"run_command","args":{{"command":"{command}"}},
            "timeout_ms":150,"max_retries":2,"retry_backoff_ms":1}}]}}"#
    ));
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 1);
    assert_eq!(
        attempt_statuses(&summary.outcomes[0]),
        vec!["timeout", "ok"]
    );
}

#[test]
fn report_shows_attempts_per_retried_step() {
    let ws = temp_ws("report");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[{{"tool":"run_command",
            "args":{{"command":"{FLAKY_UNTIL_3}"}},
            "max_retries":3,"retry_backoff_ms":1}}]}}"#
    ));
    runtime.run(&p, Some(&trace));
    let rep = report::summarize_file(&trace, 5).unwrap();
    assert_eq!(rep.retried.len(), 1);
    assert_eq!(rep.retried[0].attempts.len(), 3);
    let rendered = report::render(&rep, "trace.jsonl");
    assert!(
        rendered.contains("retried steps:")
            && rendered.contains("3 attempts: failed, failed, ok"),
        "report should show attempts per step:\n{rendered}"
    );
    // A trace with no retries renders no retried section.
    let plain = report::summarize(
        "{\"run_id\":\"r\",\"step\":0,\"tool\":\"list_dir\",\"permission\":\"read_only\",\
         \"args_hash\":\"aa\",\"status\":\"ok\",\"latency_ms\":1.0}",
        5,
    );
    assert!(plain.retried.is_empty());
    assert!(!report::render(&plain, "t").contains("retried steps:"));
}

#[test]
fn cli_runs_the_retry_example() {
    let ws = temp_ws("cli-retry");
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let trace = ws.join("trace.jsonl");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run"])
        .arg(manifest.join("examples/retry-plan.json"))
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
        "retry example should succeed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("(3 attempts)"), "unexpected output:\n{stdout}");
    assert!(stdout.contains("1 retried"), "unexpected summary:\n{stdout}");
    assert!(
        std::fs::read_to_string(ws.join("notes/result.txt"))
            .unwrap()
            .contains("attempt 3: ready")
    );
    let lines = trace_lines(&trace);
    assert_eq!(lines[0]["attempts"].as_array().unwrap().len(), 3);
    // The report names the retried step and its attempts.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["report"])
        .arg(&trace)
        .output()
        .unwrap();
    let rendered = String::from_utf8_lossy(&out.stdout);
    assert!(
        rendered.contains("retried steps:")
            && rendered.contains("3 attempts: failed, failed, ok"),
        "report should name the retried step:\n{rendered}"
    );
}
