//! Increment 14: conditional step execution. A step may carry
//! a `when` condition on a direct dependency's settled
//! outcome (`{"step": "<id>", "outcome": "not_ok"}`,
//! `{"step": "<id>", "output_contains": "<text>"}`, or both).
//! Condition true licenses that one dependency to have ended
//! non-ok, so a fallback runs when its primary failed or was
//! denied, while every other dependency must still complete
//! ok. Condition false records `skipped_condition` with skip
//! reason `condition_false`; dependents cascade as
//! `skipped_dependency` unless their own `when` targets the
//! skipped outcome.

use anvil::checkpoint::CheckpointOptions;
use anvil::condition::ConditionOutcome;
use anvil::plan::Plan;
use anvil::policy::Policy;
use anvil::report::{compare, render, render_comparison, render_json, summarize};
use anvil::runtime::{RunSummary, Runtime, StepStatus};
use anvil::tools::builtin_tools;
use anvil::validate::{validate_plan, validate_plan_text, IssueKind};
use serde_json::{json, Value};
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test14-{tag}-{}", std::process::id()));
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

/// A write step gated on `primary` ending with `outcome`.
fn gated_write(id: &str, path: &str, outcome: &str) -> Value {
    json!({
        "id": id, "tool": "write_file",
        "args": {"path": path, "content": format!("{id} ran\n")},
        "depends_on": ["primary"],
        "when": {"step": "primary", "outcome": outcome},
    })
}

// ---------- outcome conditions ----------

#[test]
fn outcome_ok_runs_and_not_ok_skips_condition() {
    let ws = temp_ws("ok");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "write_file",
             "args": {"path": "input.txt", "content": "hi\n"}},
            gated_write("on-ok", "on-ok.txt", "ok"),
            gated_write("on-not-ok", "on-not-ok.txt", "not_ok"),
        ]}),
    );
    assert_eq!(statuses(&summary), ["ok", "ok", "skipped_condition"]);
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(summary.steps_condition_skipped, 1);
    assert_eq!(summary.steps_skipped, 0);
    assert_eq!(summary.steps_failed, 0);
    let skipped = &summary.outcomes[2];
    assert_eq!(skipped.skip_reason.as_deref(), Some("condition_false"));
    assert_eq!(skipped.latency_ms, 0.0);
    assert!(skipped.attempts.is_empty());
    let detail = skipped.detail.clone().unwrap();
    assert!(detail.contains("'primary'") && detail.contains("status ok"), "{detail}");
    assert!(ws.join("on-ok.txt").exists());
    assert!(!ws.join("on-not-ok.txt").exists());
}

#[test]
fn fallback_runs_after_failure_and_success_step_skips() {
    let ws = temp_ws("fallback-failed");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "echo unavailable >&2; exit 3"}},
            gated_write("announce", "result.txt", "ok"),
            gated_write("fallback", "fallback.txt", "failed"),
            {"id": "verify", "tool": "read_file",
             "args": {"path": "fallback.txt"}, "depends_on": ["fallback"]},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        ["failed", "skipped_condition", "ok", "ok"]
    );
    assert_eq!(summary.steps_condition_skipped, 1);
    assert!(!ws.join("result.txt").exists());
    assert_eq!(
        std::fs::read_to_string(ws.join("fallback.txt")).unwrap(),
        "fallback ran\n"
    );
}

#[test]
fn fallback_runs_after_denial() {
    // Default policy: write is not allow-listed, so the
    // primary write is denied. A read-only fallback gated on
    // `denied` (and another on `not_ok`) runs; one gated on
    // `failed` does not — denial is its own outcome.
    let ws = temp_ws("fallback-denied");
    let summary = run_one(
        &ws,
        Policy::default(),
        json!({"steps": [
            {"id": "primary", "tool": "write_file",
             "args": {"path": "input.txt", "content": "hi\n"}},
            {"id": "on-denied", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "denied"}},
            {"id": "on-not-ok", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "not_ok"}},
            {"id": "on-failed", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "failed"}},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        ["denied", "ok", "ok", "skipped_condition"]
    );
    assert!(!ws.join("input.txt").exists());
}

#[test]
fn outcome_timeout_and_unknown_tool_are_distinct() {
    let ws = temp_ws("timeout-unknown");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "sleep 2"}, "timeout_ms": 50},
            gated_write("on-timeout", "timeout.txt", "timeout"),
            gated_write("on-failed", "failed.txt", "failed"),
        ]}),
    );
    assert_eq!(statuses(&summary), ["timeout", "ok", "skipped_condition"]);

    let ws = temp_ws("unknown");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "no_such_tool", "args": {}},
            gated_write("on-unknown", "unknown.txt", "unknown_tool"),
            gated_write("on-failed", "failed.txt", "failed"),
            gated_write("on-not-ok", "not-ok.txt", "not_ok"),
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        ["unknown_tool", "ok", "skipped_condition", "ok"]
    );
    // Unknown-tool steps still count as failed in the summary.
    assert_eq!(summary.steps_failed, 1);
}

#[test]
fn outcome_skipped_matches_dependency_skip() {
    let ws = temp_ws("skipped-outcome");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "root", "tool": "run_command", "args": {"command": "exit 1"}},
            {"id": "child", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["root"]},
            {"id": "on-skipped", "tool": "write_file",
             "args": {"path": "skipped.txt", "content": "rescued\n"},
             "depends_on": ["child"],
             "when": {"step": "child", "outcome": "skipped"}},
            {"id": "on-ok", "tool": "write_file",
             "args": {"path": "ok.txt", "content": "never\n"},
             "depends_on": ["child"],
             "when": {"step": "child", "outcome": "ok"}},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        ["failed", "skipped_dependency", "ok", "skipped_condition"]
    );
    assert!(ws.join("skipped.txt").exists());
    assert!(!ws.join("ok.txt").exists());
}

#[test]
fn dependents_of_condition_skipped_cascade_unless_they_condition_on_it() {
    let ws = temp_ws("cascade");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "list_dir", "args": {"path": "."}},
            {"id": "gate", "tool": "write_file",
             "args": {"path": "gate.txt", "content": "never\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "failed"}},
            {"id": "child", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["gate"]},
            {"id": "grandchild", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["child"]},
            {"id": "rescuer", "tool": "write_file",
             "args": {"path": "rescuer.txt", "content": "rescued\n"},
             "depends_on": ["gate"],
             "when": {"step": "gate", "outcome": "skipped"}},
            {"id": "rescuer-not-ok", "tool": "write_file",
             "args": {"path": "rescuer2.txt", "content": "rescued\n"},
             "depends_on": ["gate"],
             "when": {"step": "gate", "outcome": "not_ok"}},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        [
            "ok",
            "skipped_condition",
            "skipped_dependency",
            "skipped_dependency",
            "ok",
            "ok"
        ]
    );
    let child_detail = summary.outcomes[2].detail.clone().unwrap();
    assert!(
        child_detail.contains("'gate'") && child_detail.contains("skipped_condition"),
        "{child_detail}"
    );
    assert_eq!(summary.steps_skipped, 2);
    assert_eq!(summary.steps_condition_skipped, 1);
    assert!(!ws.join("gate.txt").exists());
    assert!(ws.join("rescuer.txt").exists());
}

#[test]
fn condition_outcome_matching_table() {
    // skipped_checkpoint counts as ok and only as ok.
    assert!(ConditionOutcome::Ok.matches_status("ok"));
    assert!(ConditionOutcome::Ok.matches_status("skipped_checkpoint"));
    assert!(!ConditionOutcome::Skipped.matches_status("skipped_checkpoint"));
    assert!(!ConditionOutcome::NotOk.matches_status("skipped_checkpoint"));
    assert!(!ConditionOutcome::NotOk.matches_status("ok"));
    for status in [
        "failed",
        "denied",
        "timeout",
        "unknown_tool",
        "skipped_dependency",
        "skipped_budget",
        "skipped_condition",
    ] {
        assert!(ConditionOutcome::NotOk.matches_status(status), "{status}");
    }
    for status in ["skipped_dependency", "skipped_budget", "skipped_condition"] {
        assert!(ConditionOutcome::Skipped.matches_status(status), "{status}");
    }
    assert!(!ConditionOutcome::Failed.matches_status("timeout"));
    assert!(!ConditionOutcome::Denied.matches_status("failed"));
}

// ---------- output_contains ----------

#[test]
fn output_contains_true_and_false() {
    let ws = temp_ws("contains");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "printf 'status ready\\n'"}},
            {"id": "on-ready", "tool": "write_file",
             "args": {"path": "ready.txt", "content": "ready\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "output_contains": "ready"}},
            {"id": "on-absent", "tool": "write_file",
             "args": {"path": "absent.txt", "content": "never\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "output_contains": "secret-needle"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["ok", "ok", "skipped_condition"]);
    assert!(ws.join("ready.txt").exists());
    assert!(!ws.join("absent.txt").exists());
    // The detail names the absent text without quoting it.
    let detail = summary.outcomes[2].detail.clone().unwrap();
    assert!(detail.contains("does not contain the required text"), "{detail}");
    assert!(!detail.contains("secret-needle"), "{detail}");
}

#[test]
fn output_contains_is_case_sensitive_and_no_output_never_matches() {
    let ws = temp_ws("contains-case");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "printf 'Ready\\n'"}},
            {"id": "lower", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["primary"],
             "when": {"step": "primary", "output_contains": "ready"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["ok", "skipped_condition"]);

    // A denied step produces no output, so output_contains
    // cannot match it.
    let ws = temp_ws("contains-none");
    let summary = run_one(
        &ws,
        Policy::default(),
        json!({"steps": [
            {"id": "primary", "tool": "write_file",
             "args": {"path": "input.txt", "content": "hi\n"}},
            {"id": "gated", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["primary"],
             "when": {"step": "primary", "output_contains": "input"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["denied", "skipped_condition"]);
}

#[test]
fn both_fields_must_hold_and_failed_command_output_can_match() {
    let ws = temp_ws("both-fields");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "echo 'not ready yet' >&2; exit 1"}},
            {"id": "match", "tool": "write_file",
             "args": {"path": "match.txt", "content": "matched\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "failed",
                      "output_contains": "not ready"}},
            {"id": "wrong-text", "tool": "write_file",
             "args": {"path": "wrong.txt", "content": "never\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "failed",
                      "output_contains": "all good"}},
            {"id": "wrong-outcome", "tool": "write_file",
             "args": {"path": "wrong2.txt", "content": "never\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "ok",
                      "output_contains": "not ready"}},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        ["failed", "ok", "skipped_condition", "skipped_condition"]
    );
    assert!(ws.join("match.txt").exists());
}

#[test]
fn output_contains_tests_the_stored_capped_output() {
    // The needle sits past the step's output cap, so the
    // stored output the condition tests does not contain it;
    // the truncation marker the cap left does match.
    let ws = temp_ws("contains-capped");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "head -c 5000 /dev/zero | tr '\\0' x; echo needle"},
             "max_output_bytes": 300},
            {"id": "on-needle", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["primary"],
             "when": {"step": "primary", "output_contains": "needle"}},
            {"id": "on-marker", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["primary"],
             "when": {"step": "primary", "output_contains": "output truncated"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["ok", "skipped_condition", "ok"]);
}

// ---------- interaction with the rest of the runtime ----------

#[test]
fn condition_is_evaluated_on_the_final_outcome_after_retries() {
    let ws = temp_ws("after-retries");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "n=$(cat counter.txt 2>/dev/null || echo 0); n=$((n+1)); echo $n > counter.txt; if [ $n -lt 2 ]; then exit 1; fi; echo ready"},
             "max_retries": 2, "retry_backoff_ms": 1},
            gated_write("fallback", "fallback.txt", "failed"),
            gated_write("announce", "announce.txt", "ok"),
        ]}),
    );
    assert_eq!(summary.outcomes[0].attempts.len(), 2);
    assert_eq!(statuses(&summary), ["ok", "skipped_condition", "ok"]);
    assert!(!ws.join("fallback.txt").exists());
}

#[test]
fn other_dependencies_must_still_complete_ok() {
    // Condition passes on the primary, but the other
    // dependency failed: the step skips naming that one.
    let ws = temp_ws("other-dep-failed");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command", "args": {"command": "exit 1"}},
            {"id": "other", "tool": "run_command", "args": {"command": "exit 2"}},
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt", "content": "never\n"},
             "depends_on": ["primary", "other"],
             "when": {"step": "primary", "outcome": "not_ok"}},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        ["failed", "failed", "skipped_dependency"]
    );
    let detail = summary.outcomes[2].detail.clone().unwrap();
    assert!(detail.contains("'other'"), "{detail}");
    assert!(!ws.join("fallback.txt").exists());

    // Same shape with the other dependency ok: it runs.
    let ws = temp_ws("other-dep-ok");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command", "args": {"command": "exit 1"}},
            {"id": "other", "tool": "list_dir", "args": {"path": "."}},
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt", "content": "ran\n"},
             "depends_on": ["primary", "other"],
             "when": {"step": "primary", "outcome": "not_ok"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed", "ok", "ok"]);
    assert!(ws.join("fallback.txt").exists());
}

#[test]
fn condition_false_wins_over_another_dependency_failure() {
    // The other dependency fails first (the primary sleeps),
    // but the step is not decided until its condition step
    // settles; the condition is false, so the recorded skip
    // is the condition, not the dependency failure.
    let ws = temp_ws("condition-precedence");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "sleep 0.2"}},
            {"id": "other", "tool": "run_command", "args": {"command": "exit 1"}},
            {"id": "gated", "tool": "write_file",
             "args": {"path": "gated.txt", "content": "never\n"},
             "depends_on": ["primary", "other"],
             "when": {"step": "primary", "outcome": "failed"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["ok", "failed", "skipped_condition"]);
}

#[test]
fn policy_gate_and_sandbox_still_apply_when_condition_passes() {
    let ws = temp_ws("gate-still-applies");
    let summary = run_one(
        &ws,
        Policy::default(),
        json!({"steps": [
            {"id": "primary", "tool": "write_file",
             "args": {"path": "input.txt", "content": "hi\n"}},
            {"id": "fallback-write", "tool": "write_file",
             "args": {"path": "fallback.txt", "content": "never\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "denied"}},
            {"id": "fallback-escape", "tool": "read_file",
             "args": {"path": "../outside.txt"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "denied"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["denied", "denied", "denied"]);
    assert!(!ws.join("fallback.txt").exists());
    let detail = summary.outcomes[2].detail.clone().unwrap();
    assert!(detail.contains("traversal"), "{detail}");
}

#[test]
fn condition_false_consumes_no_budget_and_passing_step_respects_it() {
    // Budget of 2: primary and the step after the gate get
    // the slots; the condition-false gate consumes none, so
    // `after` runs and only `extra` is budget-skipped.
    let ws = temp_ws("budget-no-consume");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"max_tool_calls": 2, "steps": [
            {"id": "primary", "tool": "list_dir", "args": {"path": "."}},
            {"id": "gate", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "failed"}},
            {"id": "after", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["primary"]},
            {"id": "extra", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["after"]},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        ["ok", "skipped_condition", "ok", "skipped_budget"]
    );
    assert_eq!(summary.tool_calls_dispatched, 2);

    // A fallback whose condition passes still needs budget:
    // refused at dispatch, it is skipped_budget, and a
    // dependent conditioning on its skipped outcome passes
    // its condition and is refused the same way.
    let ws = temp_ws("budget-fallback-refused");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"max_tool_calls": 1, "steps": [
            {"id": "primary", "tool": "run_command", "args": {"command": "exit 1"}},
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt", "content": "never\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "not_ok"}},
            {"id": "rescuer", "tool": "write_file",
             "args": {"path": "rescuer.txt", "content": "never\n"},
             "depends_on": ["fallback"],
             "when": {"step": "fallback", "outcome": "skipped"}},
            {"id": "plain", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["fallback"]},
        ]}),
    );
    assert_eq!(
        statuses(&summary),
        ["failed", "skipped_budget", "skipped_budget", "skipped_budget"]
    );
    assert_eq!(summary.steps_budget_skipped, 3);
    assert!(!ws.join("fallback.txt").exists());
}

#[test]
fn condition_on_a_budget_skipped_step() {
    let ws = temp_ws("condition-on-budget");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"max_tool_calls": 1, "steps": [
            {"id": "first", "tool": "list_dir", "args": {"path": "."}},
            {"id": "second", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["first"]},
            {"id": "on-skipped", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["second"],
             "when": {"step": "second", "outcome": "skipped"}},
        ]}),
    );
    // The condition passes (second was skipped), but the
    // budget is still exhausted, so dispatch refuses it.
    assert_eq!(statuses(&summary), ["ok", "skipped_budget", "skipped_budget"]);
    let detail = summary.outcomes[2].detail.clone().unwrap();
    assert!(detail.contains("max_tool_calls"), "{detail}");
}

#[test]
fn referencing_a_non_ok_condition_step_skips_at_dispatch() {
    // References resolve only from ok outputs: the fallback
    // passes its condition, then its reference to the failed
    // primary's output cannot resolve, so it skips without
    // running. `anvil validate` warns about this shape.
    let ws = temp_ws("ref-trap");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "echo some output; exit 1"}},
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt",
                      "content": "{{steps.primary.output.stdout}}"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "not_ok"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed", "skipped_dependency"]);
    let detail = summary.outcomes[1].detail.clone().unwrap();
    assert!(detail.contains("no ok output"), "{detail}");
    assert!(!ws.join("fallback.txt").exists());
}

#[test]
fn independent_branch_and_join_with_fallback() {
    let ws = temp_ws("branch-join");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "primary", "tool": "run_command", "args": {"command": "exit 1"}},
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt", "content": "fallback\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "not_ok"}},
            {"id": "branch", "tool": "write_file",
             "args": {"path": "branch.txt", "content": "branch\n"}},
            {"id": "join", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["fallback", "branch"]},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed", "ok", "ok", "ok"]);
}

#[test]
fn condition_step_may_appear_later_in_the_file() {
    // The condition annotates the depends_on edge, and a
    // bare edge may point at a later step, so the fallback
    // may be listed before its primary.
    let ws = temp_ws("forward-condition");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt", "content": "ran\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "not_ok"}},
            {"id": "primary", "tool": "run_command", "args": {"command": "exit 1"}},
        ]}),
    );
    assert_eq!(statuses(&summary), ["ok", "failed"]);
    assert!(ws.join("fallback.txt").exists());
}

// ---------- checkpoint / resume ----------

#[test]
fn resume_reevaluates_condition_against_checkpoint_ok() {
    let ws = temp_ws("resume-condition");
    let ckpt = ws.join("ckpt.jsonl");
    let value = json!({"steps": [
        {"id": "primary", "tool": "write_file",
         "args": {"path": "input.txt", "content": "hi\n"}},
        gated_write("announce", "announce.txt", "ok"),
        gated_write("fallback", "fallback.txt", "not_ok"),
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
    assert_eq!(statuses(&first), ["ok", "ok", "skipped_condition"]);

    // Resume: primary and announce are checkpoint-ok; the
    // fallback was condition-skipped, so it re-evaluates —
    // against the checkpoint `ok` — and skips again.
    let second = runtime
        .run_with_options(
            &plan(value),
            None,
            None,
            &CheckpointOptions {
                checkpoint: Some(ckpt.clone()),
                resume: Some(ckpt.clone()),
            },
        )
        .unwrap();
    assert_eq!(
        statuses(&second),
        ["skipped_checkpoint", "skipped_checkpoint", "skipped_condition"]
    );
    assert_eq!(second.steps_checkpoint_skipped, 2);
    assert_eq!(second.steps_condition_skipped, 1);
    assert!(!ws.join("fallback.txt").exists());
}

#[test]
fn checkpoint_ok_fallback_is_not_reevaluated_on_resume() {
    let ws = temp_ws("resume-fallback-ok");
    let ckpt = ws.join("ckpt.jsonl");
    let value = json!({"steps": [
        {"id": "primary", "tool": "run_command", "args": {"command": "exit 1"}},
        gated_write("fallback", "fallback.txt", "not_ok"),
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
    assert_eq!(statuses(&first), ["failed", "ok"]);
    std::fs::remove_file(ws.join("fallback.txt")).unwrap();

    // The fallback already ran and completed ok; resume
    // skips it from the checkpoint even though the primary
    // fails again and its condition would pass.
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
    assert_eq!(statuses(&second), ["failed", "skipped_checkpoint"]);
    assert!(!ws.join("fallback.txt").exists());
}

#[test]
fn output_contains_tests_checkpoint_stored_output() {
    // Hand-written checkpoint: the primary completed ok in
    // an earlier run with stored output containing "ready".
    // The conditional step evaluates against that stored
    // output without the primary re-running.
    let ws = temp_ws("resume-contains");
    let ckpt = ws.join("ckpt.jsonl");
    std::fs::write(
        &ckpt,
        "{\"step\":0,\"id\":\"primary\",\"tool\":\"run_command\",\"status\":\"ok\",\
         \"output\":{\"exit_code\":0,\"stdout\":\"status ready\\n\",\"stderr\":\"\"},\
         \"attempts\":1}\n",
    )
    .unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let summary = runtime
        .run_with_options(
            &plan(json!({"steps": [
                {"id": "primary", "tool": "run_command",
                 "args": {"command": "echo should-not-run"}},
                {"id": "gated", "tool": "write_file",
                 "args": {"path": "gated.txt", "content": "ran\n"},
                 "depends_on": ["primary"],
                 "when": {"step": "primary", "output_contains": "ready"}},
            ]})),
            None,
            None,
            &CheckpointOptions {
                checkpoint: None,
                resume: Some(ckpt),
            },
        )
        .unwrap();
    assert_eq!(statuses(&summary), ["skipped_checkpoint", "ok"]);
    assert!(ws.join("gated.txt").exists());
}

// ---------- load-time validation ----------

#[test]
fn invalid_conditions_are_plan_errors() {
    let cases: Vec<(Value, &str)> = vec![
        // Unknown condition step.
        (
            json!({"steps": [
                {"id": "a", "tool": "list_dir", "args": {}},
                {"id": "b", "tool": "list_dir", "args": {},
                 "depends_on": ["a"],
                 "when": {"step": "ghost", "outcome": "ok"}},
            ]}),
            "unknown step id 'ghost'",
        ),
        // Known step, but not a direct dependency.
        (
            json!({"steps": [
                {"id": "a", "tool": "list_dir", "args": {}},
                {"id": "b", "tool": "list_dir", "args": {}},
                {"id": "c", "tool": "list_dir", "args": {},
                 "depends_on": ["b"],
                 "when": {"step": "a", "outcome": "ok"}},
            ]}),
            "does not list 'a' in depends_on",
        ),
        // Transitive-only condition.
        (
            json!({"steps": [
                {"id": "a", "tool": "list_dir", "args": {}},
                {"id": "b", "tool": "list_dir", "args": {}, "depends_on": ["a"]},
                {"id": "c", "tool": "list_dir", "args": {},
                 "depends_on": ["b"],
                 "when": {"step": "a", "outcome": "ok"}},
            ]}),
            "does not list 'a' in depends_on",
        ),
        // No depends_on at all.
        (
            json!({"steps": [
                {"id": "a", "tool": "list_dir", "args": {}},
                {"id": "b", "tool": "list_dir", "args": {},
                 "when": {"step": "a", "outcome": "ok"}},
            ]}),
            "does not list 'a' in depends_on",
        ),
        // Self condition.
        (
            json!({"steps": [
                {"id": "a", "tool": "list_dir", "args": {},
                 "depends_on": ["a"],
                 "when": {"step": "a", "outcome": "ok"}},
            ]}),
            "conditions on its own outcome",
        ),
        // Empty step id.
        (
            json!({"steps": [
                {"id": "a", "tool": "list_dir", "args": {}},
                {"id": "b", "tool": "list_dir", "args": {},
                 "depends_on": ["a"],
                 "when": {"step": "", "outcome": "ok"}},
            ]}),
            "when.step is empty",
        ),
        // Neither test declared.
        (
            json!({"steps": [
                {"id": "a", "tool": "list_dir", "args": {}},
                {"id": "b", "tool": "list_dir", "args": {},
                 "depends_on": ["a"],
                 "when": {"step": "a"}},
            ]}),
            "neither outcome nor output_contains",
        ),
        // Empty output_contains.
        (
            json!({"steps": [
                {"id": "a", "tool": "list_dir", "args": {}},
                {"id": "b", "tool": "list_dir", "args": {},
                 "depends_on": ["a"],
                 "when": {"step": "a", "output_contains": ""}},
            ]}),
            "output_contains is empty",
        ),
        // Groups and conditions cannot mix (a condition
        // requires the dependency edge, which switches the
        // plan to dependency scheduling).
        (
            json!({"steps": [
                {"id": "a", "tool": "list_dir", "args": {}, "group": "g"},
                {"id": "b", "tool": "list_dir", "args": {}, "group": "g",
                 "depends_on": ["a"],
                 "when": {"step": "a", "outcome": "ok"}},
            ]}),
            "cannot be mixed",
        ),
    ];
    for (value, needle) in cases {
        let err = Plan::from_str(&value.to_string()).unwrap_err();
        assert!(
            err.to_string().contains(needle),
            "expected {needle:?} in {err}"
        );
    }

    // Malformed condition objects fail at parse: an unknown
    // key, a bad outcome word, and a non-object when.
    for text in [
        r#"{"steps":[{"id":"a","tool":"list_dir"},{"id":"b","tool":"list_dir","depends_on":["a"],"when":{"step":"a","outcom":"ok"}}]}"#,
        r#"{"steps":[{"id":"a","tool":"list_dir"},{"id":"b","tool":"list_dir","depends_on":["a"],"when":{"step":"a","outcome":"succeeded"}}]}"#,
        r#"{"steps":[{"id":"a","tool":"list_dir"},{"id":"b","tool":"list_dir","depends_on":["a"],"when":"a ok"}]}"#,
    ] {
        assert!(Plan::from_str(text).is_err(), "{text}");
    }
}

#[test]
fn programmatic_malformed_condition_fails_without_running() {
    // A plan built without load validation (deserialized
    // directly) must not hang the scheduler or run the
    // conditional step unconditionally.
    let ws = temp_ws("programmatic");
    let value = json!({"steps": [
        {"id": "primary", "tool": "list_dir", "args": {"path": "."}},
        {"id": "gated", "tool": "write_file",
         "args": {"path": "gated.txt", "content": "never\n"},
         "when": {"step": "primary", "outcome": "ok"}},
        {"id": "empty", "tool": "write_file",
         "args": {"path": "empty.txt", "content": "never\n"},
         "depends_on": ["primary"],
         "when": {"step": "primary"}},
    ]});
    let unvalidated: Plan = serde_json::from_value(value).unwrap();
    let summary = Runtime::new(builtin_tools(), &ws, Policy::permissive())
        .unwrap()
        .run(&unvalidated, None);
    assert_eq!(statuses(&summary), ["ok", "failed", "failed"]);
    assert!(!ws.join("gated.txt").exists());
    assert!(!ws.join("empty.txt").exists());
}

// ---------- trace, summary, legacy shape ----------

#[test]
fn trace_and_summary_carry_the_condition() {
    let ws = temp_ws("trace-shape");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [
            {"id": "primary", "tool": "run_command", "args": {"command": "exit 1"}},
            gated_write("announce", "announce.txt", "ok"),
            gated_write("fallback", "fallback.txt", "not_ok"),
        ]})),
        Some(&trace),
    );
    assert_eq!(summary.steps_condition_skipped, 1);
    let summary_json = serde_json::to_value(&summary).unwrap();
    assert_eq!(summary_json["steps_condition_skipped"], 1);
    assert_eq!(
        summary_json["outcomes"][1]["condition"],
        json!({"step": "primary", "outcome": "ok"})
    );
    assert!(summary_json["outcomes"][0].get("condition").is_none());

    let text = std::fs::read_to_string(&trace).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].get("condition").is_none());
    assert_eq!(lines[1]["status"], "skipped_condition");
    assert_eq!(lines[1]["skip_reason"], "condition_false");
    assert_eq!(
        lines[1]["condition"],
        json!({"step": "primary", "outcome": "ok"})
    );
    assert_eq!(
        lines[2]["condition"],
        json!({"step": "primary", "outcome": "not_ok"})
    );
}

#[test]
fn legacy_plans_are_unchanged() {
    // Group/barrier plan: failure isolation, no condition
    // fields anywhere, condition count zero.
    let ws = temp_ws("legacy-group");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [
            {"tool": "run_command", "args": {"command": "exit 1"}},
            {"tool": "write_file", "args": {"path": "a.txt", "content": "a\n"},
             "group": "g"},
            {"tool": "write_file", "args": {"path": "b.txt", "content": "b\n"},
             "group": "g"},
        ]})),
        Some(&trace),
    );
    assert_eq!(statuses(&summary), ["failed", "ok", "ok"]);
    assert_eq!(summary.steps_condition_skipped, 0);
    let text = std::fs::read_to_string(&trace).unwrap();
    assert!(!text.contains("condition"), "{text}");

    // Plain dependency plan: skip cascade as before.
    let ws = temp_ws("legacy-deps");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "root", "tool": "run_command", "args": {"command": "exit 1"}},
            {"id": "child", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["root"]},
        ]}),
    );
    assert_eq!(statuses(&summary), ["failed", "skipped_dependency"]);
    assert_eq!(summary.steps_skipped, 1);
    assert_eq!(summary.steps_condition_skipped, 0);
    assert_eq!(summary.outcomes[1].status, StepStatus::SkippedDependency);
}

// ---------- validate ----------

#[test]
fn validate_lists_conditional_steps() {
    let ws = temp_ws("validate-list");
    let report = validate_plan(
        &plan(json!({"name": "cond", "steps": [
            {"id": "primary", "tool": "run_command", "args": {"command": "exit 1"}},
            gated_write("announce", "announce.txt", "ok"),
            gated_write("fallback", "fallback.txt", "not_ok"),
        ]})),
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(report.is_ok(), "{:?}", report.issues);
    assert_eq!(report.conditional_steps, 2);
    assert_eq!(report.conditions.len(), 2);
    assert_eq!(report.conditions[0].step, 1);
    assert_eq!(report.conditions[0].id.as_deref(), Some("announce"));
    assert_eq!(report.conditions[1].condition.step, "primary");
    assert_eq!(report.scheduling, "dependency");
    let rendered = report.render("plan.json");
    assert!(rendered.contains("conditional steps: 2"), "{rendered}");
    assert!(
        rendered.contains("step 2 (fallback) write_file when step 'primary' outcome not_ok"),
        "{rendered}"
    );
    let json = report.to_json();
    assert!(json.contains("\"conditional_steps\": 2"), "{json}");

    // A plan without conditions renders no conditional line.
    let plain = validate_plan(
        &plan(json!({"steps": [{"tool": "list_dir", "args": {"path": "."}}]})),
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert_eq!(plain.conditional_steps, 0);
    assert!(!plain.render("plan.json").contains("conditional steps"));
}

#[test]
fn validate_warns_on_the_reference_trap() {
    let ws = temp_ws("validate-ref-trap");
    let trap = validate_plan(
        &plan(json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "echo hi; exit 1"}},
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt",
                      "content": "{{steps.primary.output.stdout}}"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "not_ok"}},
        ]})),
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(trap.is_ok(), "warning, not error: {:?}", trap.issues);
    assert!(
        trap.warnings()
            .any(|i| i.kind == IssueKind::ConditionReference && i.step == Some(1)),
        "{:?}",
        trap.issues
    );

    // output_contains without an ok outcome: same trap in
    // weaker form.
    let weaker = validate_plan(
        &plan(json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "echo ready; exit 1"}},
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt",
                      "content": "{{steps.primary.output.stdout}}"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "output_contains": "ready"}},
        ]})),
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(
        weaker
            .warnings()
            .any(|i| i.kind == IssueKind::ConditionReference),
        "{:?}",
        weaker.issues
    );

    // Conditioning on ok and referencing the same step is
    // the sound shape: no condition_reference warning.
    let sound = validate_plan(
        &plan(json!({"steps": [
            {"id": "primary", "tool": "run_command",
             "args": {"command": "echo ready"}},
            {"id": "next", "tool": "write_file",
             "args": {"path": "next.txt",
                      "content": "{{steps.primary.output.stdout}}"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "ok",
                      "output_contains": "ready"}},
        ]})),
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(
        !sound
            .warnings()
            .any(|i| i.kind == IssueKind::ConditionReference),
        "{:?}",
        sound.issues
    );
}

#[test]
fn validate_reports_invalid_condition_as_structural_error() {
    let ws = temp_ws("validate-invalid");
    let report = validate_plan_text(
        &json!({"steps": [
            {"id": "a", "tool": "list_dir", "args": {"path": "."}},
            {"id": "b", "tool": "list_dir", "args": {"path": "."},
             "depends_on": ["a"],
             "when": {"step": "ghost", "outcome": "ok"}},
        ]})
        .to_string(),
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(!report.is_ok());
    assert!(
        report
            .errors()
            .any(|i| i.kind == IssueKind::Structural
                && i.message.contains("unknown step id 'ghost'")),
        "{:?}",
        report.issues
    );
    // The conditional step is still listed.
    assert_eq!(report.conditional_steps, 1);
}

// ---------- report ----------

#[test]
fn report_aggregates_condition_skips() {
    let trace = concat!(
        "{\"run_id\":\"r1\",\"step\":0,\"tool\":\"run_command\",\"status\":\"failed\",\"latency_ms\":5.0}\n",
        "{\"run_id\":\"r1\",\"step\":1,\"tool\":\"write_file\",\"status\":\"skipped_condition\",\"latency_ms\":0.0,\"condition\":{\"step\":\"primary\",\"outcome\":\"ok\"},\"skip_reason\":\"condition_false\",\"detail\":\"condition false: step 'primary' ended with status failed, not ok; step not run\"}\n",
        "{\"run_id\":\"r1\",\"step\":2,\"tool\":\"write_file\",\"status\":\"ok\",\"latency_ms\":1.0,\"condition\":{\"step\":\"primary\",\"outcome\":\"not_ok\"}}\n",
    );
    let report = summarize(trace, 5);
    assert_eq!(report.condition_skipped.len(), 1);
    assert_eq!(report.by_tool["write_file"].condition_skipped, 1);
    assert_eq!(report.by_tool["write_file"].skipped, 0);
    assert_eq!(report.by_status["skipped_condition"], 1);
    // Outcome counts still split the tool count.
    let agg = &report.by_tool["write_file"];
    assert_eq!(
        agg.ok + agg.denied + agg.failed + agg.timeout + agg.skipped
            + agg.budget_skipped + agg.checkpoint_skipped + agg.condition_skipped
            + agg.unknown_tool + agg.other,
        agg.count
    );
    let rendered = render(&report, "trace.jsonl");
    assert!(
        rendered.contains("condition skips: 1 step(s) skipped_condition (condition_false)"),
        "{rendered}"
    );
    assert!(rendered.contains("condition-skipped steps"), "{rendered}");
    let json = render_json(&report, "trace.jsonl");
    assert!(json.contains("\"condition_skipped_steps\": 1"), "{json}");
    assert!(json.contains("\"condition_skipped\": 1"), "{json}");

    // Comparison against a trace with no condition skips.
    let old = summarize(
        "{\"run_id\":\"r0\",\"step\":0,\"tool\":\"write_file\",\"status\":\"ok\",\"latency_ms\":1.0}\n",
        5,
    );
    let cmp = compare(&old, &report);
    let delta = cmp
        .by_tool
        .iter()
        .find(|d| d.tool == "write_file")
        .unwrap();
    assert_eq!(delta.condition_skipped_delta, 1);
    let rendered_cmp = render_comparison(&cmp, "old.jsonl", "new.jsonl");
    assert!(rendered_cmp.contains("condition skips: 0 -> 1 (+1)"), "{rendered_cmp}");

    // A plain trace renders no condition section.
    let plain = render(&old, "old.jsonl");
    assert!(!plain.contains("condition"), "{plain}");
}

// ---------- CLI ----------

#[test]
fn cli_runs_and_validates_the_conditional_example() {
    let ws = temp_ws("cli-example");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args([
            "validate",
            "examples/conditional-plan.json",
            "--workspace",
            ws.to_str().unwrap(),
            "--policy",
            "examples/policy.json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("conditional steps: 2"), "{stdout}");
    assert!(stdout.contains("nothing was executed"), "{stdout}");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args([
            "run",
            "examples/conditional-plan.json",
            "--workspace",
            ws.to_str().unwrap(),
            "--policy",
            "examples/policy.json",
        ])
        .output()
        .unwrap();
    // Exit 1 because the primary deliberately fails; the
    // fallback ran and the success step condition-skipped.
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("skipped_condition"), "{stdout}");
    assert!(stdout.contains("1 condition-skipped"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(ws.join("notes/result.txt")).unwrap(),
        "primary did not succeed; fallback wrote this\n"
    );
}

#[test]
fn validate_still_predicts_denial_on_a_conditional_step() {
    // The condition outcome is not predicted, but the step
    // as written is: a fallback the policy would deny is a
    // predicted denial for the case where its condition
    // passes.
    let ws = temp_ws("validate-conditional-denial");
    let report = validate_plan(
        &plan(json!({"steps": [
            {"id": "primary", "tool": "list_dir", "args": {"path": "."}},
            {"id": "fallback", "tool": "write_file",
             "args": {"path": "fallback.txt", "content": "never\n"},
             "depends_on": ["primary"],
             "when": {"step": "primary", "outcome": "failed"}},
        ]})),
        &builtin_tools(),
        &Policy::default(),
        Some(&ws),
    );
    assert_eq!(report.conditional_steps, 1);
    assert_eq!(report.predicted_denials, 1);
    assert!(
        report
            .errors()
            .any(|i| i.kind == IssueKind::PolicyDenied && i.step == Some(1)),
        "{:?}",
        report.issues
    );
}
