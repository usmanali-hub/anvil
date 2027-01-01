//! Increment 15: per-step output expectations. A step may
//! declare an `expect` on its own tool output
//! (`{"type": "object", "has_keys": ["path"],
//! "output_contains": "<text>"}`), every field present
//! required to hold. It is checked only when the tool
//! succeeds, against the stored (capped) output; a success
//! whose output fails it is recorded `failed_expectation`
//! with the output kept and the reason traced, dependents
//! skip as for any non-ok step, a dependent may condition
//! on the `expectation_failed` outcome word (or `not_ok`),
//! and it is never retried.

use anvil::checkpoint::CheckpointOptions;
use anvil::condition::ConditionOutcome;
use anvil::expect::{Expectation, OutputType};
use anvil::plan::Plan;
use anvil::policy::{Permission, Policy};
use anvil::report::{compare, render, render_comparison, render_json, summarize};
use anvil::runtime::{RunSummary, Runtime};
use anvil::sandbox::Sandbox;
use anvil::tools::{builtin_tools, ArgSpec, Tool, ToolRegistry, ToolResult, ToolSpec};
use anvil::validate::{validate_plan, validate_plan_text, IssueKind};
use serde_json::{json, Value};
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test15-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(value: Value) -> Plan {
    Plan::from_str(&value.to_string()).unwrap()
}

fn run_one(ws: &PathBuf, policy: Policy, value: Value) -> RunSummary {
    Runtime::new(builtin_tools(), ws, policy)
        .unwrap()
        .run(&plan(value), None)
}

fn statuses(summary: &RunSummary) -> Vec<&'static str> {
    summary.outcomes.iter().map(|o| o.status.as_str()).collect()
}

/// Echo tool: returns its `value` argument as its output, so
/// a test can hand the runtime an output of an exact shape
/// (the built-in tools all return objects).
struct Echo;

impl Tool for Echo {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echo",
            description: "Return the value argument as the output",
            permission: Permission::ReadOnly,
            args: vec![ArgSpec {
                name: "value",
                kind: "any",
                required: false,
                description: "Any JSON value",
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
        Ok(args.get("value").cloned().unwrap_or(Value::Null))
    }
}

fn run_echo(ws: &PathBuf, value: Value) -> RunSummary {
    let mut reg = ToolRegistry::new();
    reg.register(Box::new(Echo));
    Runtime::new(reg, ws, Policy::permissive())
        .unwrap()
        .run(&plan(value), None)
}

// ---------- the checks themselves ----------

#[test]
fn expectation_passing_leaves_step_ok() {
    let ws = temp_ws("pass");
    std::fs::write(ws.join("status.txt"), "status: ready\n").unwrap();
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "read", "tool": "read_file", "args": {"path": "status.txt"},
             "expect": {"type": "object", "has_keys": ["path", "content"],
                        "output_contains": "ready"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["ok"]);
    assert_eq!(summary.steps_ok, 1);
    assert_eq!(summary.steps_expectation_failed, 0);
    assert_eq!(summary.steps_failed, 0);
    let outcome = &summary.outcomes[0];
    assert!(outcome.expectation.is_some());
    assert!(outcome.expectation_failure.is_none());
    assert!(outcome.detail.is_none());
    assert_eq!(outcome.result.as_ref().unwrap()["content"], "status: ready\n");
}

#[test]
fn type_check_pass_and_fail_per_type_word() {
    let ws = temp_ws("types");
    // Every type word passes on a value of that type, and
    // number covers integers and floats alike.
    for (value, word) in [
        (json!({"a": 1}), "object"),
        (json!([1, 2]), "array"),
        (json!("text"), "string"),
        (json!(42), "number"),
        (json!(1.5), "number"),
        (json!(true), "boolean"),
        (Value::Null, "null"),
    ] {
        let summary = run_echo(
            &ws,
            json!({"steps": [
                {"tool": "echo", "args": {"value": value},
                 "expect": {"type": word}},
            ]}),
        );
        assert_eq!(statuses(&summary), ["ok"], "{word}");
    }
    // A mismatch names the actual and expected types.
    let summary = run_echo(
        &ws,
        json!({"steps": [
            {"tool": "echo", "args": {"value": "text"},
             "expect": {"type": "object"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation"]);
    assert_eq!(summary.steps_expectation_failed, 1);
    assert_eq!(summary.steps_failed, 0, "not folded into failed");
    assert_eq!(summary.steps_ok, 0);
    let outcome = &summary.outcomes[0];
    assert_eq!(
        outcome.expectation_failure.as_deref(),
        Some("output type is string, expected object")
    );
    let detail = outcome.detail.clone().unwrap();
    assert!(detail.starts_with("expectation failed: "), "{detail}");
    // The stored output is kept as the result.
    assert_eq!(outcome.result.as_ref().unwrap(), &json!("text"));
    assert_eq!(outcome.attempts.len(), 1);
}

#[test]
fn has_keys_pass_missing_and_non_object() {
    let ws = temp_ws("has-keys");
    let summary = run_echo(
        &ws,
        json!({"steps": [
            {"tool": "echo", "args": {"value": {"path": "a.txt", "bytes": 3}},
             "expect": {"has_keys": ["path", "bytes"]}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["ok"]);

    // Every missing key is named, in declared order.
    let summary = run_echo(
        &ws,
        json!({"steps": [
            {"tool": "echo", "args": {"value": {"path": "a.txt"}},
             "expect": {"has_keys": ["path", "bytes", "sha256"]}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation"]);
    assert_eq!(
        summary.outcomes[0].expectation_failure.as_deref(),
        Some("output object is missing required key(s) 'bytes', 'sha256'")
    );

    // has_keys implies an object: a non-object output fails
    // naming what it was and the keys it cannot carry.
    let summary = run_echo(
        &ws,
        json!({"steps": [
            {"tool": "echo", "args": {"value": [1, 2]},
             "expect": {"has_keys": ["path"]}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation"]);
    let failure = summary.outcomes[0].expectation_failure.clone().unwrap();
    assert!(
        failure.contains("output is array, not an object")
            && failure.contains("'path'"),
        "{failure}"
    );

    // Keys are top-level only: a nested key does not count.
    let summary = run_echo(
        &ws,
        json!({"steps": [
            {"tool": "echo", "args": {"value": {"outer": {"path": "a.txt"}}},
             "expect": {"has_keys": ["path"]}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation"]);
}

#[test]
fn output_contains_is_substring_of_stored_output() {
    let ws = temp_ws("contains");
    std::fs::write(ws.join("status.txt"), "status: ready\n").unwrap();
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"tool": "read_file", "args": {"path": "status.txt"},
             "expect": {"output_contains": "ready"}},
            {"tool": "read_file", "args": {"path": "status.txt"},
             "expect": {"output_contains": "deployed"}},
            // Case-sensitive, like the when condition.
            {"tool": "read_file", "args": {"path": "status.txt"},
             "expect": {"output_contains": "READY"}},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        ["ok", "failed_expectation", "failed_expectation"]
    );
    assert_eq!(summary.steps_expectation_failed, 2);
    // The needle itself is not repeated in the reason.
    let failure = summary.outcomes[1].expectation_failure.clone().unwrap();
    assert_eq!(failure, "output does not contain the required text");
    assert!(!failure.contains("deployed"), "{failure}");
}

#[test]
fn every_failed_check_is_named_in_one_reason() {
    let ws = temp_ws("all-fail");
    let summary = run_echo(
        &ws,
        json!({"steps": [
            {"tool": "echo", "args": {"value": "text"},
             "expect": {"type": "object", "has_keys": ["path"],
                        "output_contains": "ready"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation"]);
    let failure = summary.outcomes[0].expectation_failure.clone().unwrap();
    assert!(failure.contains("output type is string, expected object"), "{failure}");
    assert!(failure.contains("not an object"), "{failure}");
    assert!(failure.contains("does not contain the required text"), "{failure}");
}

#[test]
fn expectation_checks_the_stored_capped_output() {
    // The needle sits past the step's output cap, so the
    // stored output the expectation tests does not contain
    // it; the truncation marker left in its place does match.
    let ws = temp_ws("capped");
    let content = format!("{}needle", "x".repeat(2000));
    std::fs::write(ws.join("big.txt"), &content).unwrap();
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"tool": "read_file", "args": {"path": "big.txt"},
             "max_output_bytes": 300,
             "expect": {"output_contains": "needle"}},
            {"tool": "read_file", "args": {"path": "big.txt"},
             "max_output_bytes": 300,
             "expect": {"output_contains": "output truncated"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation", "ok"]);
    assert_eq!(summary.outcomes[0].output_truncated, Some(true));
}

// ---------- only success is checked ----------

#[test]
fn failed_denied_and_unknown_steps_keep_their_status_unchecked() {
    let ws = temp_ws("unchecked");
    // Exec allowed, write denied. The failed command's
    // kept output would fail the expectation and the denied
    // and unknown steps produce no output at all; none of
    // them becomes failed_expectation.
    let mut policy = Policy::default();
    policy.allow_exec.insert("run_command".to_string());
    let summary = run_one(
        &ws,
        policy,
        json!({"steps": [
            {"id": "cmd", "tool": "run_command",
             "args": {"command": "echo wrong shape; exit 3"},
             "expect": {"output_contains": "right shape"}},
            {"id": "write", "tool": "write_file",
             "args": {"path": "a.txt", "content": "hi\n"},
             "expect": {"type": "object", "has_keys": ["path"]}},
            {"id": "ghost", "tool": "no_such_tool", "args": {},
             "expect": {"type": "object"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed", "denied", "unknown_tool"]);
    assert_eq!(summary.steps_expectation_failed, 0);
    assert_eq!(summary.steps_failed, 2, "failed + unknown_tool, as before");
    for outcome in &summary.outcomes {
        assert!(outcome.expectation.is_some(), "declared, traced");
        assert!(outcome.expectation_failure.is_none());
    }
    // The failed command's kept output is still the result.
    assert!(summary.outcomes[0]
        .result
        .as_ref()
        .unwrap()["stdout"]
        .as_str()
        .unwrap()
        .contains("wrong shape"));
    assert!(!ws.join("a.txt").exists());
}

// ---------- dependents and conditions ----------

#[test]
fn dependents_skip_and_fallbacks_run_on_expectation_failure() {
    let ws = temp_ws("dependents");
    std::fs::write(ws.join("status.txt"), "status: ready\n").unwrap();
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "probe", "tool": "read_file", "args": {"path": "status.txt"},
             "expect": {"output_contains": "deployed"}},
            {"id": "child", "tool": "write_file",
             "args": {"path": "child.txt", "content": "never\n"},
             "depends_on": ["probe"]},
            {"id": "grandchild", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["child"]},
            {"id": "on-expectation-failed", "tool": "write_file",
             "args": {"path": "fallback.txt", "content": "fallback ran\n"},
             "depends_on": ["probe"],
             "when": {"step": "probe", "outcome": "expectation_failed"}},
            {"id": "on-not-ok", "tool": "write_file",
             "args": {"path": "not-ok.txt", "content": "not ok ran\n"},
             "depends_on": ["probe"],
             "when": {"step": "probe", "outcome": "not_ok"}},
            {"id": "on-failed", "tool": "write_file",
             "args": {"path": "failed.txt", "content": "never\n"},
             "depends_on": ["probe"],
             "when": {"step": "probe", "outcome": "failed"}},
            {"id": "on-ok", "tool": "write_file",
             "args": {"path": "ok.txt", "content": "never\n"},
             "depends_on": ["probe"],
             "when": {"step": "probe", "outcome": "ok"}},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        [
            "failed_expectation",
            "skipped_dependency",
            "skipped_dependency",
            "ok",
            "ok",
            "skipped_condition",
            "skipped_condition",
        ]
    );
    assert_eq!(summary.steps_expectation_failed, 1);
    assert_eq!(summary.steps_skipped, 2);
    assert_eq!(summary.steps_condition_skipped, 2);
    let child_detail = summary.outcomes[1].detail.clone().unwrap();
    assert!(
        child_detail.contains("'probe'")
            && child_detail.contains("failed_expectation"),
        "{child_detail}"
    );
    assert!(!ws.join("child.txt").exists());
    assert_eq!(
        std::fs::read_to_string(ws.join("fallback.txt")).unwrap(),
        "fallback ran\n"
    );
    assert!(ws.join("not-ok.txt").exists());
    assert!(!ws.join("failed.txt").exists());
    assert!(!ws.join("ok.txt").exists());
}

#[test]
fn expectation_failed_outcome_word_matching() {
    assert!(ConditionOutcome::ExpectationFailed.matches_status("failed_expectation"));
    assert!(!ConditionOutcome::ExpectationFailed.matches_status("failed"));
    assert!(!ConditionOutcome::Failed.matches_status("failed_expectation"));
    assert!(ConditionOutcome::NotOk.matches_status("failed_expectation"));
    assert!(!ConditionOutcome::Ok.matches_status("failed_expectation"));
    assert!(!ConditionOutcome::Skipped.matches_status("failed_expectation"));
    assert_eq!(
        ConditionOutcome::ExpectationFailed.as_str(),
        "expectation_failed"
    );
}

#[test]
fn referencing_an_expectation_failed_step_skips_at_dispatch() {
    // References resolve only from ok outputs, so a fallback
    // that conditions on the expectation failure and also
    // references the output passes its condition and then
    // skips at dispatch, exactly as for a failed primary.
    let ws = temp_ws("ref-trap");
    std::fs::write(ws.join("status.txt"), "status: ready\n").unwrap();
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "probe", "tool": "read_file", "args": {"path": "status.txt"},
             "expect": {"output_contains": "deployed"}},
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt",
                      "content": "{{steps.probe.output.content}}"},
             "depends_on": ["probe"],
             "when": {"step": "probe", "outcome": "expectation_failed"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation", "skipped_dependency"]);
    assert!(!ws.join("fallback.txt").exists());
}

#[test]
fn expectation_works_without_dependencies_and_in_groups() {
    // No dependency edge is needed: sequential and group
    // plans check expectations too, and a failure there
    // does not stop batch-mates or later barrier steps
    // (skip semantics belong to dependency edges only).
    let ws = temp_ws("group");
    std::fs::write(ws.join("status.txt"), "status: ready\n").unwrap();
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"tool": "read_file", "args": {"path": "status.txt"},
             "group": "g", "expect": {"output_contains": "deployed"}},
            {"tool": "write_file", "args": {"path": "mate.txt", "content": "mate\n"},
             "group": "g"},
            {"tool": "write_file", "args": {"path": "barrier.txt", "content": "after\n"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation", "ok", "ok"]);
    assert!(ws.join("mate.txt").exists());
    assert!(ws.join("barrier.txt").exists());
}

// ---------- retries ----------

#[test]
fn expectation_failure_is_never_retried() {
    // The command succeeds with the wrong shape and declares
    // retries: it runs exactly once, counter file proving it.
    let ws = temp_ws("no-retry");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "probe", "tool": "run_command",
             "args": {"command": "n=$(cat counter.txt 2>/dev/null || echo 0); n=$((n+1)); echo $n > counter.txt; echo attempt $n"},
             "max_retries": 3, "retry_backoff_ms": 1,
             "expect": {"output_contains": "deployed"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation"]);
    assert_eq!(summary.outcomes[0].attempts.len(), 1);
    assert_eq!(summary.steps_retried, 0);
    assert_eq!(
        std::fs::read_to_string(ws.join("counter.txt")).unwrap().trim(),
        "1"
    );
}

#[test]
fn retry_then_expectation_failure_is_the_final_outcome() {
    // A failed attempt retries as before; the recovered
    // attempt's output is then expectation-checked, and its
    // failure is final with both attempts traced.
    let ws = temp_ws("retry-then-expect");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "flaky", "tool": "run_command",
             "args": {"command": "n=$(cat counter.txt 2>/dev/null || echo 0); n=$((n+1)); echo $n > counter.txt; if [ $n -lt 2 ]; then exit 1; fi; echo recovered"},
             "max_retries": 3, "retry_backoff_ms": 1,
             "expect": {"output_contains": "deployed"}},
            {"id": "child", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["flaky"]},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed_expectation", "skipped_dependency"]);
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.attempts.len(), 2);
    assert_eq!(outcome.attempts[0].status, "failed");
    assert_eq!(outcome.attempts[1].status, "failed_expectation");
    assert!(outcome.attempts[1]
        .detail
        .as_deref()
        .unwrap()
        .contains("expectation failed"));
    assert_eq!(summary.steps_retried, 1);
}

// ---------- checkpoint / resume ----------

#[test]
fn expectation_failed_step_reruns_on_resume() {
    let ws = temp_ws("resume");
    let ckpt = ws.join("ckpt.jsonl");
    std::fs::write(ws.join("status.txt"), "status: ready\n").unwrap();
    let value = json!({"steps": [
        {"id": "probe", "tool": "read_file", "args": {"path": "status.txt"},
         "expect": {"output_contains": "deployed"}},
        {"id": "child", "tool": "write_file",
         "args": {"path": "child.txt", "content": "child ran\n"},
         "depends_on": ["probe"]},
    ]});
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let first = runtime
        .run_with_options(
            &plan(value.clone()),
            None,
            None,
            &CheckpointOptions {
                checkpoint: Some(ckpt.clone()),
                resume: None,
            },
        )
        .unwrap();
    assert_eq!(statuses(&first), ["failed_expectation", "skipped_dependency"]);
    // The checkpoint record carries the status and the
    // stored output, like any completed step.
    let text = std::fs::read_to_string(&ckpt).unwrap();
    assert!(text.contains("\"status\":\"failed_expectation\""), "{text}");

    // Fix the input and resume: the expectation-failed step
    // re-runs (only ok skips), passes now, and its dependent
    // runs.
    std::fs::write(ws.join("status.txt"), "status: deployed\n").unwrap();
    let second = runtime
        .run_with_options(
            &plan(value),
            None,
            None,
            &CheckpointOptions {
                checkpoint: Some(ckpt.clone()),
                resume: Some(ckpt),
            },
        )
        .unwrap();
    assert_eq!(statuses(&second), ["ok", "ok"]);
    assert_eq!(second.steps_checkpoint_skipped, 0);
    assert!(ws.join("child.txt").exists());
}

// ---------- load-time validation ----------

#[test]
fn invalid_expectations_are_plan_errors() {
    let cases: Vec<(Value, &str)> = vec![
        // No test declared.
        (
            json!({"steps": [{"tool": "list_dir", "args": {}, "expect": {}}]}),
            "declares none of type, has_keys, or output_contains",
        ),
        // Empty has_keys.
        (
            json!({"steps": [{"tool": "list_dir", "args": {},
                              "expect": {"has_keys": []}}]}),
            "has_keys is empty",
        ),
        // Blank key.
        (
            json!({"steps": [{"tool": "list_dir", "args": {},
                              "expect": {"has_keys": ["path", " "]}}]}),
            "blank key",
        ),
        // Repeated key.
        (
            json!({"steps": [{"tool": "list_dir", "args": {},
                              "expect": {"has_keys": ["path", "path"]}}]}),
            "lists key 'path' more than once",
        ),
        // has_keys beside a non-object type: a contradiction.
        (
            json!({"steps": [{"tool": "list_dir", "args": {},
                              "expect": {"type": "array", "has_keys": ["path"]}}]}),
            "has_keys requires an object output, but expect.type is array",
        ),
        // Empty output_contains.
        (
            json!({"steps": [{"tool": "list_dir", "args": {},
                              "expect": {"output_contains": ""}}]}),
            "output_contains is empty",
        ),
    ];
    for (value, needle) in cases {
        let err = Plan::from_str(&value.to_string()).unwrap_err();
        assert!(
            err.to_string().contains("malformed expect expectation")
                && err.to_string().contains(needle),
            "expected {needle:?} in {err}"
        );
    }

    // Malformed expectation objects fail at parse: an unknown
    // key, a bad type word, has_keys of the wrong shape, and
    // a non-object expect.
    for text in [
        r#"{"steps":[{"tool":"list_dir","expect":{"has_key":["path"]}}]}"#,
        r#"{"steps":[{"tool":"list_dir","expect":{"type":"objectt"}}]}"#,
        r#"{"steps":[{"tool":"list_dir","expect":{"type":3}}]}"#,
        r#"{"steps":[{"tool":"list_dir","expect":{"has_keys":"path"}}]}"#,
        r#"{"steps":[{"tool":"list_dir","expect":{"has_keys":[3]}}]}"#,
        r#"{"steps":[{"tool":"list_dir","expect":"object"}]}"#,
    ] {
        assert!(Plan::from_str(text).is_err(), "{text}");
    }

    // has_keys beside type object is the sound shape.
    assert!(Plan::from_str(
        r#"{"steps":[{"tool":"list_dir","expect":{"type":"object","has_keys":["path"]}}]}"#
    )
    .is_ok());
}

#[test]
fn programmatic_malformed_expectation_fails_without_running() {
    // A plan built without load validation (deserialized
    // directly) must not run the step unchecked.
    let ws = temp_ws("programmatic");
    let value = json!({"steps": [
        {"id": "empty", "tool": "write_file",
         "args": {"path": "empty.txt", "content": "never\n"},
         "expect": {}},
        {"id": "contradiction", "tool": "write_file",
         "args": {"path": "contra.txt", "content": "never\n"},
         "expect": {"type": "array", "has_keys": ["path"]}},
    ]});
    let unvalidated: Plan = serde_json::from_value(value).unwrap();
    let summary = Runtime::new(builtin_tools(), &ws, Policy::permissive())
        .unwrap()
        .run(&unvalidated, None);
    assert_eq!(statuses(&summary), ["failed", "failed"]);
    for outcome in &summary.outcomes {
        let detail = outcome.detail.clone().unwrap();
        assert!(detail.contains("malformed expect expectation"), "{detail}");
        assert!(detail.contains("step not run"), "{detail}");
    }
    assert!(!ws.join("empty.txt").exists());
    assert!(!ws.join("contra.txt").exists());
}

#[test]
fn expectation_describe_and_malformed_reason() {
    let expectation: Expectation = serde_json::from_value(json!({
        "type": "object", "has_keys": ["path", "bytes"],
        "output_contains": "ready",
    }))
    .unwrap();
    assert_eq!(expectation.output_type, Some(OutputType::Object));
    assert_eq!(
        expectation.describe(),
        "type object and has_keys [\"path\", \"bytes\"] and output contains \"ready\""
    );
    assert!(expectation.malformed_reason().is_none());
    // Serializes back as authored, type under its JSON name.
    assert_eq!(
        serde_json::to_value(&expectation).unwrap(),
        json!({"type": "object", "has_keys": ["path", "bytes"],
               "output_contains": "ready"})
    );
}

// ---------- trace, summary, legacy shape ----------

#[test]
fn trace_and_summary_carry_the_expectation_and_failure() {
    let ws = temp_ws("trace-shape");
    let trace = ws.join("trace.jsonl");
    std::fs::write(ws.join("status.txt"), "status: ready\n").unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [
            {"id": "plain", "tool": "list_dir", "args": {"path": "."}},
            {"id": "probe", "tool": "read_file", "args": {"path": "status.txt"},
             "expect": {"type": "object", "has_keys": ["path"],
                        "output_contains": "deployed"}},
        ]})),
        Some(&trace),
    );
    assert_eq!(summary.steps_expectation_failed, 1);
    let summary_json = serde_json::to_value(&summary).unwrap();
    assert_eq!(summary_json["steps_expectation_failed"], 1);
    assert_eq!(
        summary_json["outcomes"][1]["expectation"],
        json!({"type": "object", "has_keys": ["path"],
               "output_contains": "deployed"})
    );
    assert_eq!(
        summary_json["outcomes"][1]["expectation_failure"],
        "output does not contain the required text"
    );
    assert!(summary_json["outcomes"][0].get("expectation").is_none());
    assert!(summary_json["outcomes"][0].get("expectation_failure").is_none());

    let text = std::fs::read_to_string(&trace).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].get("expectation").is_none());
    assert!(lines[0].get("expectation_failure").is_none());
    assert_eq!(lines[1]["status"], "failed_expectation");
    assert_eq!(
        lines[1]["expectation"],
        json!({"type": "object", "has_keys": ["path"],
               "output_contains": "deployed"})
    );
    assert_eq!(
        lines[1]["expectation_failure"],
        "output does not contain the required text"
    );
    let detail = lines[1]["detail"].as_str().unwrap();
    assert!(detail.contains("expectation failed"), "{detail}");
    // The output itself is never in the trace.
    assert!(!text.contains("status: ready"), "{text}");
}

#[test]
fn legacy_plans_are_unchanged() {
    let ws = temp_ws("legacy");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [
            {"tool": "run_command", "args": {"command": "exit 1"}},
            {"tool": "write_file", "args": {"path": "a.txt", "content": "a\n"}},
        ]})),
        Some(&trace),
    );
    assert_eq!(statuses(&summary), ["failed", "ok"]);
    assert_eq!(summary.steps_expectation_failed, 0);
    assert_eq!(summary.steps_failed, 1);
    let text = std::fs::read_to_string(&trace).unwrap();
    assert!(!text.contains("expectation"), "{text}");
}

// ---------- validate ----------

#[test]
fn validate_lists_steps_with_expectations() {
    let ws = temp_ws("validate-list");
    let report = validate_plan(
        &plan(json!({"name": "exp", "steps": [
            {"id": "probe", "tool": "read_file", "args": {"path": "status.txt"},
             "expect": {"type": "object", "has_keys": ["path", "content"],
                        "output_contains": "ready"}},
            {"id": "plain", "tool": "list_dir", "args": {"path": "."}},
            {"id": "check", "tool": "list_dir", "args": {"path": "."},
             "expect": {"has_keys": ["entries"]}},
        ]})),
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(report.is_ok(), "{:?}", report.issues);
    assert_eq!(report.expectation_steps, 2);
    assert_eq!(report.expectations.len(), 2);
    assert_eq!(report.expectations[0].step, 0);
    assert_eq!(report.expectations[0].id.as_deref(), Some("probe"));
    assert_eq!(report.expectations[1].step, 2);
    let rendered = report.render("plan.json");
    assert!(rendered.contains("steps with expectations: 2"), "{rendered}");
    assert!(
        rendered.contains(
            "step 0 (probe) read_file expect type object and \
             has_keys [\"path\", \"content\"] and output contains \"ready\""
        ),
        "{rendered}"
    );
    assert!(rendered.contains("outcome not predicted"), "{rendered}");
    let json = report.to_json();
    assert!(json.contains("\"expectation_steps\": 2"), "{json}");
    assert!(json.contains("\"expectations\""), "{json}");
    // Validation executed nothing.
    assert!(!ws.join("status.txt").exists());

    // A plan without expectations renders no expectation line.
    let plain = validate_plan(
        &plan(json!({"steps": [{"tool": "list_dir", "args": {"path": "."}}]})),
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert_eq!(plain.expectation_steps, 0);
    assert!(!plain.render("plan.json").contains("expectations"));
}

#[test]
fn validate_reports_invalid_expectation_as_structural_error() {
    let ws = temp_ws("validate-invalid");
    let report = validate_plan_text(
        r#"{"steps":[{"id":"probe","tool":"list_dir","args":{"path":"."},
                      "expect":{"type":"array","has_keys":["path"]}}]}"#,
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(!report.is_ok());
    assert!(
        report
            .errors()
            .any(|i| i.kind == IssueKind::Structural
                && i.message.contains("malformed expect expectation")),
        "{:?}",
        report.issues
    );
    // The step is still listed with its expectation.
    assert_eq!(report.expectation_steps, 1);
    assert_eq!(report.expectations[0].id.as_deref(), Some("probe"));
}

#[test]
fn validate_still_predicts_denial_on_an_expectation_step() {
    // The expectation outcome is not predicted, but the step
    // as written is: a write the policy would deny is a
    // predicted denial whether or not it declares expect.
    let ws = temp_ws("validate-denial");
    let report = validate_plan(
        &plan(json!({"steps": [
            {"id": "write", "tool": "write_file",
             "args": {"path": "a.txt", "content": "hi\n"},
             "expect": {"type": "object", "has_keys": ["path"]}},
        ]})),
        &builtin_tools(),
        &Policy::default(),
        Some(&ws),
    );
    assert_eq!(report.expectation_steps, 1);
    assert_eq!(report.predicted_denials, 1);
    assert!(
        report
            .errors()
            .any(|i| i.kind == IssueKind::PolicyDenied && i.step == Some(0)),
        "{:?}",
        report.issues
    );
}

// ---------- report ----------

#[test]
fn report_aggregates_expectation_failures() {
    let trace = concat!(
        "{\"run_id\":\"r1\",\"step\":0,\"tool\":\"read_file\",\"status\":\"failed_expectation\",\"latency_ms\":1.0,\"expectation\":{\"output_contains\":\"deployed\"},\"expectation_failure\":\"output does not contain the required text\",\"detail\":\"expectation failed: output does not contain the required text\"}\n",
        "{\"run_id\":\"r1\",\"step\":1,\"tool\":\"read_file\",\"status\":\"ok\",\"latency_ms\":1.0,\"expectation\":{\"type\":\"object\"}}\n",
        "{\"run_id\":\"r1\",\"step\":2,\"tool\":\"read_file\",\"status\":\"failed\",\"latency_ms\":2.0}\n",
    );
    let report = summarize(trace, 5);
    assert_eq!(report.expectation_failed.len(), 1);
    assert_eq!(report.by_tool["read_file"].expectation_failed, 1);
    assert_eq!(report.by_tool["read_file"].failed, 1, "not folded into failed");
    assert_eq!(report.by_status["failed_expectation"], 1);
    // Outcome counts still split the tool count.
    let agg = &report.by_tool["read_file"];
    assert_eq!(
        agg.ok
            + agg.denied
            + agg.failed
            + agg.timeout
            + agg.skipped
            + agg.budget_skipped
            + agg.checkpoint_skipped
            + agg.condition_skipped
            + agg.expectation_failed
            + agg.unknown_tool
            + agg.other,
        agg.count
    );
    let rendered = render(&report, "trace.jsonl");
    assert!(
        rendered.contains("expectation failures: 1 step(s) failed_expectation"),
        "{rendered}"
    );
    assert!(rendered.contains("expectation-failed steps"), "{rendered}");
    assert!(rendered.contains("expectation failed:"), "{rendered}");
    let json = render_json(&report, "trace.jsonl");
    assert!(json.contains("\"expectation_failed_steps\": 1"), "{json}");
    assert!(json.contains("\"expectation_failed\": 1"), "{json}");

    // Comparison against a trace with no expectation failures.
    let old = summarize(
        "{\"run_id\":\"r0\",\"step\":0,\"tool\":\"read_file\",\"status\":\"ok\",\"latency_ms\":1.0}\n",
        5,
    );
    let cmp = compare(&old, &report);
    let delta = cmp
        .by_tool
        .iter()
        .find(|d| d.tool == "read_file")
        .unwrap();
    assert_eq!(delta.expectation_failed_delta, 1);
    let rendered_cmp = render_comparison(&cmp, "old.jsonl", "new.jsonl");
    assert!(
        rendered_cmp.contains("expectation failures: 0 -> 1 (+1)"),
        "{rendered_cmp}"
    );

    // A plain trace renders no expectation section.
    let plain = render(&old, "old.jsonl");
    assert!(!plain.contains("expectation"), "{plain}");
}

// ---------- CLI ----------

#[test]
fn cli_runs_and_validates_the_expectation_example() {
    let ws = temp_ws("cli-example");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args([
            "validate",
            "examples/expectation-plan.json",
            "--workspace",
            ws.to_str().unwrap(),
            "--policy",
            "examples/policy.json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("steps with expectations: 2"), "{stdout}");
    assert!(stdout.contains("nothing was executed"), "{stdout}");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args([
            "run",
            "examples/expectation-plan.json",
            "--workspace",
            ws.to_str().unwrap(),
            "--policy",
            "examples/policy.json",
        ])
        .output()
        .unwrap();
    // Exit 1 because check-deployed deliberately fails its
    // expectation; the fallback ran on expectation_failed.
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("failed_expectation"), "{stdout}");
    assert!(stdout.contains("1 expectation-failed"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(ws.join("notes/result.txt")).unwrap(),
        "not deployed yet; fallback wrote this\n"
    );
}
