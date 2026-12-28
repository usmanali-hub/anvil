//! Increment 11: plan-level run budget in operator policy.
//! The policy carries `max_run_ms` (wall clock for the whole
//! run) and `max_tool_calls` (calls dispatched, retries
//! included), both defaulting to `0` for no budget; a plan may
//! declare either at the top level to tighten the budget for
//! itself, never to widen it past policy. A step dispatched
//! after the budget is exhausted is recorded `skipped_budget`
//! with skip reason `budget_exhausted` — dependents included —
//! never silently dropped; a retry the budget refuses does not
//! run; validation warns on clamps and predicted exhaustion;
//! the report aggregates budget skips per tool and per run.

use anvil::budget::effective_budget;
use anvil::plan::Plan;
use anvil::policy::Policy;
use anvil::report::{compare, render, render_comparison, render_json, summarize};
use anvil::runtime::{Runtime, StepStatus};
use anvil::tools::builtin_tools;
use anvil::validate::{validate_plan_text, IssueKind, Severity};
use serde_json::{json, Value};
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test11-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(value: Value) -> Plan {
    Plan::from_str(&value.to_string()).unwrap()
}

fn trace_lines(path: &PathBuf) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn runtime(ws: &PathBuf, policy: Policy) -> Runtime {
    Runtime::new(builtin_tools(), ws, policy).unwrap()
}

fn write_step(path: &str) -> Value {
    json!({"tool": "write_file", "args": {"path": path, "content": "x\n"}})
}

#[test]
fn policy_defaults_absent_and_zero_mean_no_budget() {
    assert_eq!(Policy::default().max_run_ms, 0);
    assert_eq!(Policy::default().max_tool_calls, 0);
    assert_eq!(Policy::permissive().max_run_ms, 0);
    assert_eq!(Policy::permissive().max_tool_calls, 0);
    // Absent from the policy file means no budget, not a
    // finite default: the operator opts in.
    let absent: Policy = serde_json::from_str("{}").unwrap();
    assert_eq!(absent.max_run_ms, 0);
    assert_eq!(absent.max_tool_calls, 0);
    let set: Policy =
        serde_json::from_str(r#"{"max_run_ms":1500,"max_tool_calls":7}"#).unwrap();
    assert_eq!(set.max_run_ms, 1500);
    assert_eq!(set.max_tool_calls, 7);
}

#[test]
fn effective_budget_clamps_plan_to_policy() {
    let budgeted = |run_ms: Option<u64>, calls: Option<usize>| {
        let mut value = json!({"steps": [write_step("a.txt")]});
        if let Some(v) = run_ms {
            value["max_run_ms"] = json!(v);
        }
        if let Some(v) = calls {
            value["max_tool_calls"] = json!(v);
        }
        plan(value)
    };
    let policy = |run_ms: u64, calls: usize| {
        let mut policy = Policy::default();
        policy.max_run_ms = run_ms;
        policy.max_tool_calls = calls;
        policy
    };
    // No declaration: the policy budget.
    let b = effective_budget(&budgeted(None, None), &policy(1000, 10));
    assert_eq!((b.max_run_ms, b.max_tool_calls), (1000, 10));
    // Tightening is honoured on each axis.
    let b = effective_budget(&budgeted(Some(250), Some(3)), &policy(1000, 10));
    assert_eq!((b.max_run_ms, b.max_tool_calls), (250, 3));
    // Widening is clamped to policy on each axis.
    let b = effective_budget(&budgeted(Some(99999), Some(999)), &policy(1000, 10));
    assert_eq!((b.max_run_ms, b.max_tool_calls), (1000, 10));
    // Declaring 0 asks for no budget and is clamped to policy;
    // only the operator sets 0 and means unlimited.
    let b = effective_budget(&budgeted(Some(0), Some(0)), &policy(1000, 10));
    assert_eq!((b.max_run_ms, b.max_tool_calls), (1000, 10));
    // Under an unlimited policy a plan declaration stands, and
    // no declaration (or 0) stays unlimited.
    let b = effective_budget(&budgeted(Some(250), Some(3)), &policy(0, 0));
    assert_eq!((b.max_run_ms, b.max_tool_calls), (250, 3));
    let b = effective_budget(&budgeted(None, None), &policy(0, 0));
    assert!(b.is_unlimited());
    let b = effective_budget(&budgeted(Some(0), Some(0)), &policy(0, 0));
    assert!(b.is_unlimited());
    // Axes clamp independently: tighten one, widen the other.
    let b = effective_budget(&budgeted(Some(250), Some(999)), &policy(1000, 10));
    assert_eq!((b.max_run_ms, b.max_tool_calls), (250, 10));
}

#[test]
fn budget_not_hit_behaviour_unchanged() {
    let ws = temp_ws("not-hit");
    let mut policy = Policy::permissive();
    policy.max_run_ms = 60_000;
    policy.max_tool_calls = 100;
    let trace = ws.join("trace.jsonl");
    let summary = runtime(&ws, policy).run(
        &plan(json!({"steps": [
            write_step("a.txt"),
            {"tool": "read_file", "args": {"path": "a.txt"}},
            {"tool": "list_dir", "args": {"path": "."}},
        ]})),
        Some(&trace),
    );
    assert_eq!(summary.steps_ok, 3);
    assert_eq!(summary.steps_budget_skipped, 0);
    assert_eq!(summary.steps_failed, 0);
    assert_eq!(summary.budget_max_run_ms, 60_000);
    assert_eq!(summary.budget_max_tool_calls, 100);
    assert_eq!(summary.tool_calls_dispatched, 3);
    // No skip reason anywhere in the trace: the shape is the
    // pre-budget shape.
    for line in trace_lines(&trace) {
        assert_eq!(line["status"], "ok");
        assert!(line.get("skip_reason").is_none(), "{line}");
    }
}

#[test]
fn tool_call_budget_skips_the_rest_with_traced_reason() {
    let ws = temp_ws("calls-hit");
    let mut policy = Policy::permissive();
    policy.max_tool_calls = 2;
    let trace = ws.join("trace.jsonl");
    let summary = runtime(&ws, policy).run(
        &plan(json!({"steps": [
            write_step("a.txt"), write_step("b.txt"),
            write_step("c.txt"), write_step("d.txt"),
        ]})),
        Some(&trace),
    );
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(summary.steps_budget_skipped, 2);
    assert_eq!(summary.steps_skipped, 0);
    assert_eq!(summary.steps_failed, 0, "budget skips are not failures");
    assert_eq!(summary.tool_calls_dispatched, 2);
    assert!(ws.join("a.txt").exists() && ws.join("b.txt").exists());
    assert!(!ws.join("c.txt").exists() && !ws.join("d.txt").exists());
    for outcome in &summary.outcomes[2..] {
        assert_eq!(outcome.status, StepStatus::SkippedBudget);
        assert_eq!(outcome.skip_reason.as_deref(), Some("budget_exhausted"));
        assert_eq!(outcome.latency_ms, 0.0);
        assert!(outcome.attempts.is_empty());
        let detail = outcome.detail.as_deref().unwrap();
        assert!(detail.starts_with("budget_exhausted:"), "{detail}");
        assert!(detail.contains("max_tool_calls 2"), "{detail}");
        assert!(detail.contains("step not run"), "{detail}");
    }
    // Every step is traced, budget skips included, in order.
    let lines = trace_lines(&trace);
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[2]["status"], "skipped_budget");
    assert_eq!(lines[2]["skip_reason"], "budget_exhausted");
    assert_eq!(lines[3]["status"], "skipped_budget");
    assert!(lines[0].get("skip_reason").is_none());
}

#[test]
fn wall_clock_budget_skips_steps_dispatched_after_it_elapses() {
    let ws = temp_ws("wall-hit");
    let mut policy = Policy::permissive();
    policy.max_run_ms = 100;
    let sleep = |secs: &str| {
        json!({"tool": "run_command", "args": {"command": format!("sleep {secs}")}})
    };
    let summary = runtime(&ws, policy).run(
        &plan(json!({"steps": [sleep("0.3"), write_step("late.txt"), write_step("later.txt")]})),
        None,
    );
    // The first step was dispatched inside the budget and is
    // not preempted: it runs its full sleep, past the budget.
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok);
    assert!(summary.total_latency_ms >= 300.0, "{}", summary.total_latency_ms);
    for outcome in &summary.outcomes[1..] {
        assert_eq!(outcome.status, StepStatus::SkippedBudget);
        let detail = outcome.detail.as_deref().unwrap();
        assert!(detail.contains("budget_exhausted: max_run_ms 100"), "{detail}");
    }
    assert_eq!(summary.steps_budget_skipped, 2);
    assert!(!ws.join("late.txt").exists());
}

#[test]
fn plan_budget_tightens_and_cannot_widen_at_runtime() {
    // Plan asks for 1 call under a policy allowing 100: the
    // tighter plan budget governs.
    let ws = temp_ws("tighten");
    let mut policy = Policy::permissive();
    policy.max_tool_calls = 100;
    let summary = runtime(&ws, policy).run(
        &plan(json!({"max_tool_calls": 1, "steps": [write_step("a.txt"), write_step("b.txt")]})),
        None,
    );
    assert_eq!(summary.budget_max_tool_calls, 1);
    assert_eq!(summary.steps_ok, 1);
    assert_eq!(summary.steps_budget_skipped, 1);
    // Plan asks for 100 calls under a policy allowing 1: the
    // policy ceiling governs, the plan cannot widen it.
    let ws = temp_ws("widen");
    let mut policy = Policy::permissive();
    policy.max_tool_calls = 1;
    let summary = runtime(&ws, policy).run(
        &plan(json!({"max_tool_calls": 100, "steps": [write_step("a.txt"), write_step("b.txt")]})),
        None,
    );
    assert_eq!(summary.budget_max_tool_calls, 1);
    assert_eq!(summary.steps_ok, 1);
    assert_eq!(summary.steps_budget_skipped, 1);
    assert!(!ws.join("b.txt").exists());
}

#[test]
fn dependents_of_budget_skipped_steps_are_budget_skipped() {
    let ws = temp_ws("dag-cascade");
    let mut policy = Policy::permissive();
    policy.max_tool_calls = 3;
    let trace = ws.join("trace.jsonl");
    // Roots a and e dispatch first (2 calls), then b (3rd).
    // c is refused; d depends on c and cascades as a budget
    // skip, not a dependency skip. e, independent, already ran.
    let summary = runtime(&ws, policy).run(
        &plan(json!({"steps": [
            {"id": "a", "tool": "write_file", "args": {"path": "a.txt", "content": "x"}},
            {"id": "b", "tool": "write_file", "args": {"path": "b.txt", "content": "x"},
             "depends_on": ["a"]},
            {"id": "c", "tool": "write_file", "args": {"path": "c.txt", "content": "x"},
             "depends_on": ["b"]},
            {"id": "d", "tool": "write_file", "args": {"path": "d.txt", "content": "x"},
             "depends_on": ["c"]},
            {"id": "e", "tool": "write_file", "args": {"path": "e.txt", "content": "x"}},
        ]})),
        Some(&trace),
    );
    let statuses: Vec<StepStatus> = summary.outcomes.iter().map(|o| o.status).collect();
    assert_eq!(
        statuses,
        vec![
            StepStatus::Ok,
            StepStatus::Ok,
            StepStatus::SkippedBudget,
            StepStatus::SkippedBudget,
            StepStatus::Ok,
        ]
    );
    assert_eq!(summary.steps_budget_skipped, 2);
    assert_eq!(summary.steps_skipped, 0, "no dependency skips here");
    let d = &summary.outcomes[3];
    assert_eq!(d.skip_reason.as_deref(), Some("budget_exhausted"));
    let detail = d.detail.as_deref().unwrap();
    assert!(detail.starts_with("budget_exhausted:"), "{detail}");
    assert!(detail.contains("dependency 'c'"), "{detail}");
    assert!(!ws.join("c.txt").exists() && !ws.join("d.txt").exists());
    assert!(ws.join("e.txt").exists());
    let lines = trace_lines(&trace);
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[3]["status"], "skipped_budget");
    assert_eq!(lines[3]["skip_reason"], "budget_exhausted");
}

#[test]
fn parallel_group_budget_slots_go_to_earliest_indices() {
    let ws = temp_ws("group-slots");
    let mut policy = Policy::permissive();
    policy.max_tool_calls = 2;
    policy.max_workers = 4;
    let mut steps: Vec<Value> = (0..5)
        .map(|i| {
            let mut step = write_step(&format!("f{i}.txt"));
            step["group"] = json!("batch");
            step
        })
        .collect();
    steps.push(write_step("barrier.txt"));
    let summary = runtime(&ws, policy).run(&plan(json!({"steps": steps})), None);
    // Deterministic, not a worker race: the first two indices
    // of the batch get the slots, the rest of the batch and
    // the barrier after it are budget-skipped.
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(summary.steps_budget_skipped, 4);
    assert!(ws.join("f0.txt").exists() && ws.join("f1.txt").exists());
    for i in 2..5 {
        assert!(!ws.join(format!("f{i}.txt")).exists());
        assert_eq!(summary.outcomes[i].status, StepStatus::SkippedBudget);
    }
    assert!(!ws.join("barrier.txt").exists());
}

#[test]
fn denied_and_unknown_steps_consume_tool_call_slots() {
    let ws = temp_ws("denied-slot");
    // Default policy denies write; the unknown tool is
    // recorded without running. Both were dispatched, so
    // both consume slots and the third step is refused.
    let mut policy = Policy::default();
    policy.max_tool_calls = 2;
    let summary = runtime(&ws, policy).run(
        &plan(json!({"steps": [
            write_step("a.txt"),
            {"tool": "no_such_tool", "args": {}},
            {"tool": "list_dir", "args": {"path": "."}},
        ]})),
        None,
    );
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied);
    assert_eq!(summary.outcomes[1].status, StepStatus::UnknownTool);
    assert_eq!(summary.outcomes[2].status, StepStatus::SkippedBudget);
    assert_eq!(summary.tool_calls_dispatched, 2);
    assert_eq!(summary.steps_failed, 1, "unknown tool counts failed, budget skip does not");
}

#[test]
fn retries_consume_budget_and_a_refused_retry_does_not_run() {
    let flaky = json!({"steps": [{
        "id": "flaky", "tool": "run_command",
        "args": {"command": "n=$(cat counter.txt 2>/dev/null || echo 0); n=$((n+1)); echo $n > counter.txt; if [ $n -lt 3 ]; then exit 1; fi; echo ready"},
        "max_retries": 3, "retry_backoff_ms": 1,
    }]});
    // Budget for two attempts: the third, which would have
    // succeeded, is refused and the step keeps its failure.
    let ws = temp_ws("retry-refused");
    let mut policy = Policy::permissive();
    policy.max_tool_calls = 2;
    let summary = runtime(&ws, policy).run(&plan(flaky.clone()), None);
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.status, StepStatus::Failed);
    assert_eq!(outcome.attempts.len(), 2);
    assert_eq!(summary.tool_calls_dispatched, 2);
    let detail = outcome.detail.as_deref().unwrap();
    assert!(detail.contains("budget_exhausted"), "{detail}");
    assert!(detail.contains("retry 3 not run"), "{detail}");
    assert_eq!(
        std::fs::read_to_string(ws.join("counter.txt")).unwrap().trim(),
        "2",
        "the refused retry never ran the command"
    );
    // Budget for three attempts: the same step recovers.
    let ws = temp_ws("retry-allowed");
    let mut policy = Policy::permissive();
    policy.max_tool_calls = 3;
    let summary = runtime(&ws, policy).run(&plan(flaky), None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[0].attempts.len(), 3);
    assert_eq!(summary.tool_calls_dispatched, 3);
}

#[test]
fn wall_clock_budget_refuses_a_retry_after_its_backoff() {
    let ws = temp_ws("retry-wall");
    let mut policy = Policy::permissive();
    policy.max_run_ms = 100;
    let summary = runtime(&ws, policy).run(
        &plan(json!({"steps": [{
            "tool": "run_command",
            "args": {"command": "exit 1"},
            "max_retries": 3, "retry_backoff_ms": 250,
        }]})),
        None,
    );
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.status, StepStatus::Failed);
    assert_eq!(outcome.attempts.len(), 1, "the retry after the 250 ms backoff was refused");
    let detail = outcome.detail.as_deref().unwrap();
    assert!(detail.contains("budget_exhausted: max_run_ms 100"), "{detail}");
    assert!(detail.contains("retry 2 not run"), "{detail}");
}

#[test]
fn validate_warns_on_budget_clamps_and_predicts_skips() {
    let mut policy = Policy::permissive();
    policy.max_run_ms = 1000;
    policy.max_tool_calls = 2;
    let text = json!({
        "name": "over-budget", "max_run_ms": 99999, "max_tool_calls": 50,
        "steps": [write_step("a.txt"), write_step("b.txt"),
                  write_step("c.txt"), write_step("d.txt")],
    })
    .to_string();
    let report = validate_plan_text(&text, &builtin_tools(), &policy, None);
    assert!(report.is_ok(), "clamps and predicted skips are warnings, not errors");
    assert_eq!(report.budget_max_run_ms, 1000);
    assert_eq!(report.budget_max_tool_calls, 2);
    assert_eq!(report.predicted_budget_skips, 2);
    let kinds: Vec<IssueKind> = report.warnings().map(|i| i.kind).collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == IssueKind::BudgetClamped).count(),
        2,
        "both axes clamped: {kinds:?}"
    );
    assert!(kinds.contains(&IssueKind::BudgetExhaustionLikely));
    let messages: Vec<&str> = report.warnings().map(|i| i.message.as_str()).collect();
    assert!(messages.iter().any(|m| m.contains("max_run_ms 99999")
        && m.contains("policy max_run_ms 1000")), "{messages:?}");
    assert!(messages.iter().any(|m| m.contains("max_tool_calls 50")
        && m.contains("policy max_tool_calls 2")), "{messages:?}");
    assert!(messages.iter().any(|m| m.contains("at least 2 step(s)")
        && m.contains("skipped_budget (budget_exhausted)")), "{messages:?}");
    assert!(messages.iter().any(|m| m.contains("cannot predict step durations")),
        "{messages:?}");
    assert!(report.warnings().all(|i| i.severity == Severity::Warning));
    let rendered = report.render("plan.json");
    assert!(rendered.contains(
        "run budget: max_run_ms 1000, max_tool_calls 2 (0 = unlimited on that axis); \
         predicted budget skips: 2"
    ), "{rendered}");
    let parsed: Value = serde_json::from_str(&report.to_json()).unwrap();
    assert_eq!(parsed["budget_max_run_ms"], 1000);
    assert_eq!(parsed["budget_max_tool_calls"], 2);
    assert_eq!(parsed["predicted_budget_skips"], 2);
}

#[test]
fn validate_tightening_and_retry_exhaustion_warnings() {
    // A plan tightening under an unlimited policy is not a
    // clamp; a finite wall-clock budget still warns that
    // late-dispatched steps would be refused.
    let text = json!({
        "max_run_ms": 500,
        "steps": [write_step("a.txt")],
    })
    .to_string();
    let report = validate_plan_text(&text, &builtin_tools(), &Policy::permissive(), None);
    assert_eq!(report.budget_max_run_ms, 500);
    assert_eq!(report.predicted_budget_skips, 0);
    let kinds: Vec<IssueKind> = report.warnings().map(|i| i.kind).collect();
    assert!(!kinds.contains(&IssueKind::BudgetClamped), "{kinds:?}");
    assert!(kinds.contains(&IssueKind::BudgetExhaustionLikely), "{kinds:?}");
    // The cap covers every step once, but declared retries
    // could spend past it: possible exhaustion warns, with
    // no predicted skips.
    let text = json!({
        "max_tool_calls": 2,
        "steps": [
            {"tool": "run_command", "args": {"command": "true"},
             "max_retries": 3, "retry_backoff_ms": 1},
            write_step("b.txt"),
        ],
    })
    .to_string();
    let report = validate_plan_text(&text, &builtin_tools(), &Policy::permissive(), None);
    assert_eq!(report.predicted_budget_skips, 0);
    let messages: Vec<&str> = report.warnings().map(|i| i.message.as_str()).collect();
    assert!(messages.iter().any(|m| m.contains("could take tool calls to 5")
        && m.contains("over max_tool_calls 2")), "{messages:?}");
}

#[test]
fn validate_without_a_budget_is_unchanged() {
    let text = json!({"steps": [write_step("a.txt")]}).to_string();
    let report = validate_plan_text(&text, &builtin_tools(), &Policy::permissive(), None);
    assert_eq!(report.budget_max_run_ms, 0);
    assert_eq!(report.budget_max_tool_calls, 0);
    assert_eq!(report.predicted_budget_skips, 0);
    assert!(report
        .warnings()
        .all(|i| i.kind != IssueKind::BudgetClamped
            && i.kind != IssueKind::BudgetExhaustionLikely));
    assert!(!report.render("plan.json").contains("run budget:"));
}

#[test]
fn report_aggregates_budget_skips() {
    let trace = concat!(
        "{\"run_id\":\"r1\",\"step\":0,\"tool\":\"write_file\",\"status\":\"ok\",\"latency_ms\":1.0}\n",
        "{\"run_id\":\"r1\",\"step\":1,\"tool\":\"write_file\",\"status\":\"skipped_budget\",\"skip_reason\":\"budget_exhausted\",\"latency_ms\":0.0,\"detail\":\"budget_exhausted: max_tool_calls 1 reached (1 tool calls dispatched); step not run\"}\n",
        "{\"run_id\":\"r1\",\"step\":2,\"tool\":\"read_file\",\"status\":\"skipped_budget\",\"skip_reason\":\"budget_exhausted\",\"latency_ms\":0.0,\"detail\":\"budget_exhausted: dependency 'x' was skipped because the run budget was exhausted; step not run\"}\n",
        "{\"run_id\":\"r1\",\"step\":3,\"tool\":\"read_file\",\"status\":\"skipped_dependency\",\"latency_ms\":0.0,\"detail\":\"dependency 'y' ended with status failed; step not run\"}\n",
    );
    let report = summarize(trace, 5);
    assert_eq!(report.budget_skipped.len(), 2);
    assert_eq!(report.skipped.len(), 1, "dependency skips stay separate");
    assert_eq!(report.by_status["skipped_budget"], 2);
    assert_eq!(report.by_tool["write_file"].budget_skipped, 1);
    assert_eq!(report.by_tool["read_file"].budget_skipped, 1);
    assert_eq!(report.by_tool["read_file"].skipped, 1);
    // Outcome counts split the tool count exactly.
    for agg in report.by_tool.values() {
        assert_eq!(
            agg.count,
            agg.ok + agg.denied + agg.failed + agg.timeout + agg.skipped
                + agg.budget_skipped + agg.unknown_tool + agg.other
        );
    }
    let text = render(&report, "trace.jsonl");
    assert!(text.contains("budget skips: 2 step(s) skipped_budget (budget_exhausted)"), "{text}");
    assert!(text.contains("budget-skipped steps (run budget exhausted):"), "{text}");
    assert!(text.contains("max_tool_calls 1 reached"), "{text}");
    let parsed: Value = serde_json::from_str(&render_json(&report, "trace.jsonl")).unwrap();
    assert_eq!(parsed["budget_skipped_steps"], 2);
    assert_eq!(parsed["by_tool"]["write_file"]["budget_skipped"], 1);
    // Comparison diffs budget skips per tool and per run.
    let old = summarize(
        "{\"run_id\":\"r0\",\"step\":0,\"tool\":\"write_file\",\"status\":\"ok\",\"latency_ms\":1.0}\n",
        5,
    );
    let cmp = compare(&old, &report);
    let write_delta = cmp.by_tool.iter().find(|d| d.tool == "write_file").unwrap();
    assert_eq!(write_delta.budget_skipped_delta, 1);
    let rendered = render_comparison(&cmp, "old.jsonl", "new.jsonl");
    assert!(rendered.contains("budget skips: 0 -> 2 (+2)"), "{rendered}");
}

#[test]
fn report_on_a_plain_trace_has_no_budget_section() {
    let report = summarize(
        "{\"run_id\":\"r1\",\"step\":0,\"tool\":\"read_file\",\"status\":\"ok\",\"latency_ms\":1.0}\n",
        5,
    );
    assert!(report.budget_skipped.is_empty());
    let text = render(&report, "trace.jsonl");
    assert!(!text.contains("budget"), "{text}");
}

#[test]
fn cli_budget_example_counts_skips_and_exits_nonzero() {
    let ws = temp_ws("cli");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run", "examples/budget-plan.json", "--workspace"])
        .arg(&ws)
        .args(["--policy", "examples/policy.json", "--trace"])
        .arg(ws.join("trace.jsonl"))
        .output()
        .unwrap();
    // The plan did not finish, so the exit code says so.
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("skipped_budget"), "{stdout}");
    assert!(stdout.contains(", 2 budget-skipped"), "{stdout}");
    assert!(ws.join("notes/input.txt").exists());
    assert!(!ws.join("notes/never.txt").exists());
    let lines = trace_lines(&ws.join("trace.jsonl"));
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[3]["status"], "skipped_budget");
    assert_eq!(lines[3]["skip_reason"], "budget_exhausted");
    assert_eq!(lines[4]["status"], "skipped_budget");
    // The report on that trace aggregates the same skips.
    let report = summarize(&std::fs::read_to_string(ws.join("trace.jsonl")).unwrap(), 5);
    assert_eq!(report.budget_skipped.len(), 2);
}
