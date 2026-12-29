//! Increment 12: checkpoint and resume. `--checkpoint`
//! appends a flushed JSONL record per completed step (step
//! index and id, tool, status, stored output, attempts);
//! `--resume` loads it back: steps recorded `ok` are skipped
//! (`skipped_checkpoint`) with their stored outputs feeding
//! dependents, failed/denied/skipped steps re-run through
//! the same policy gate and sandbox, an unknown step or a
//! missing file is an error before anything executes, a
//! corrupt final line (crash mid-write) is tolerated, and a
//! corrupt earlier line is an error.

use anvil::checkpoint::{CheckpointError, CheckpointOptions};
use anvil::plan::Plan;
use anvil::policy::Policy;
use anvil::report::{compare, render, render_comparison, render_json, summarize};
use anvil::runtime::{RunSummary, Runtime, StepStatus};
use anvil::tools::builtin_tools;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test12-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(value: Value) -> Plan {
    Plan::from_str(&value.to_string()).unwrap()
}

fn runtime(ws: &PathBuf, policy: Policy) -> Runtime {
    Runtime::new(builtin_tools(), ws, policy).unwrap()
}

fn checkpoint_only(path: &PathBuf) -> CheckpointOptions {
    CheckpointOptions {
        checkpoint: Some(path.clone()),
        resume: None,
    }
}

fn resume_only(path: &PathBuf) -> CheckpointOptions {
    CheckpointOptions {
        checkpoint: None,
        resume: Some(path.clone()),
    }
}

fn resume_and_checkpoint(path: &PathBuf) -> CheckpointOptions {
    CheckpointOptions {
        checkpoint: Some(path.clone()),
        resume: Some(path.clone()),
    }
}

fn run_ok(
    ws: &PathBuf,
    policy: Policy,
    plan: &Plan,
    options: &CheckpointOptions,
) -> RunSummary {
    runtime(ws, policy)
        .run_with_options(plan, None, None, options)
        .unwrap()
}

fn checkpoint_lines(path: &PathBuf) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// write-input -> read-input, the first half of the refs
/// plan used by several tests.
fn partial_plan() -> Plan {
    plan(json!({"steps": [
        {"id": "write-input", "tool": "write_file",
         "args": {"path": "notes/input.txt", "content": "hello checkpoint\n"}},
        {"id": "read-input", "tool": "read_file",
         "args": {"path": "notes/input.txt"}, "depends_on": ["write-input"]},
    ]}))
}

/// The partial plan plus a summary step fed by reference
/// from read-input's output.
fn full_plan() -> Plan {
    plan(json!({"steps": [
        {"id": "write-input", "tool": "write_file",
         "args": {"path": "notes/input.txt", "content": "hello checkpoint\n"}},
        {"id": "read-input", "tool": "read_file",
         "args": {"path": "notes/input.txt"}, "depends_on": ["write-input"]},
        {"id": "write-summary", "tool": "write_file",
         "args": {"path": "notes/summary.txt",
                  "content": "resumed content: {{steps.read-input.output.content}}"},
         "depends_on": ["read-input"]},
    ]}))
}

#[test]
fn checkpoint_records_each_completed_step_with_output_and_attempts() {
    let ws = temp_ws("written");
    let ckpt = ws.join("ckpt.jsonl");
    let trace = ws.join("trace.jsonl");
    let summary = runtime(&ws, Policy::permissive())
        .run_with_options(&full_plan(), Some(&trace), None, &checkpoint_only(&ckpt))
        .unwrap();
    assert_eq!(summary.steps_ok, 3);
    assert_eq!(summary.steps_checkpoint_skipped, 0);
    assert!(summary.checkpoint_error.is_none());
    let lines = checkpoint_lines(&ckpt);
    assert_eq!(lines.len(), 3, "one record per completed step");
    assert_eq!(lines[0]["step"], 0);
    assert_eq!(lines[0]["id"], "write-input");
    assert_eq!(lines[0]["tool"], "write_file");
    assert_eq!(lines[0]["status"], "ok");
    assert_eq!(lines[0]["attempts"], 1);
    assert!(lines[0]["output"].is_object(), "stored output recorded: {}", lines[0]);
    assert_eq!(lines[1]["id"], "read-input");
    assert_eq!(lines[1]["output"]["content"], "hello checkpoint\n");
    assert_eq!(lines[2]["id"], "write-summary");
    // The trace never carries the output; the checkpoint does,
    // deliberately — that is what resume feeds dependents.
    let trace_text = std::fs::read_to_string(&trace).unwrap();
    assert!(!trace_text.contains("hello checkpoint"), "{trace_text}");
}

#[test]
fn resume_skips_ok_steps_and_refs_resolve_from_stored_output() {
    let ws = temp_ws("resume-refs");
    let ckpt = ws.join("ckpt.jsonl");
    // First run completes only the first two steps (as if it
    // crashed before the third existed / finished).
    let first = run_ok(&ws, Policy::permissive(), &partial_plan(), &checkpoint_only(&ckpt));
    assert_eq!(first.steps_ok, 2);
    // Remove the input: if write-input or read-input re-ran,
    // the file would come back / the read would see it. The
    // summary must be built from the stored output alone.
    std::fs::remove_file(ws.join("notes/input.txt")).unwrap();
    let trace = ws.join("trace.jsonl");
    let summary = runtime(&ws, Policy::permissive())
        .run_with_options(&full_plan(), Some(&trace), None, &resume_only(&ckpt))
        .unwrap();
    let statuses: Vec<StepStatus> = summary.outcomes.iter().map(|o| o.status).collect();
    assert_eq!(
        statuses,
        vec![
            StepStatus::SkippedCheckpoint,
            StepStatus::SkippedCheckpoint,
            StepStatus::Ok,
        ]
    );
    assert_eq!(summary.steps_checkpoint_skipped, 2);
    assert_eq!(summary.steps_ok, 1, "checkpoint skips are not counted ok");
    assert_eq!(summary.steps_failed, 0);
    assert_eq!(summary.tool_calls_dispatched, 1, "skipped steps consume no budget");
    for outcome in &summary.outcomes[..2] {
        assert_eq!(outcome.latency_ms, 0.0);
        assert!(outcome.attempts.is_empty());
        assert_eq!(outcome.skip_reason.as_deref(), Some("checkpoint"));
        let detail = outcome.detail.as_deref().unwrap();
        assert!(detail.contains("completed ok in an earlier run"), "{detail}");
        assert!(outcome.result.is_some(), "stored output is the result");
    }
    assert_eq!(summary.outcomes[2].resolved_from, vec!["read-input".to_string()]);
    assert!(!ws.join("notes/input.txt").exists(), "write-input did not re-run");
    assert_eq!(
        std::fs::read_to_string(ws.join("notes/summary.txt")).unwrap(),
        "resumed content: hello checkpoint\n",
        "the reference resolved from the checkpoint's stored output"
    );
    // The trace names the skips with status and reason.
    let trace_lines: Vec<Value> = std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(trace_lines[0]["status"], "skipped_checkpoint");
    assert_eq!(trace_lines[0]["skip_reason"], "checkpoint");
    assert_eq!(trace_lines[2]["status"], "ok");
}

#[test]
fn failed_step_reruns_on_resume_and_last_record_wins() {
    let ws = temp_ws("failed-rerun");
    let ckpt = ws.join("ckpt.jsonl");
    let gated = plan(json!({"steps": [
        {"id": "gated", "tool": "run_command",
         "args": {"command": "test -f ready.txt && echo go"}},
    ]}));
    let first = run_ok(&ws, Policy::permissive(), &gated, &checkpoint_only(&ckpt));
    assert_eq!(first.outcomes[0].status, StepStatus::Failed);
    // Fix the cause, resume appending to the same file: the
    // failed step re-runs and its ok record lands last.
    std::fs::write(ws.join("ready.txt"), "ready\n").unwrap();
    let second = run_ok(
        &ws,
        Policy::permissive(),
        &gated,
        &resume_and_checkpoint(&ckpt),
    );
    assert_eq!(second.outcomes[0].status, StepStatus::Ok);
    let lines = checkpoint_lines(&ckpt);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["status"], "failed");
    assert_eq!(lines[1]["status"], "ok");
    // Third run: the last record governs, so the step skips —
    // and a checkpoint-skipped step writes no new record.
    let third = run_ok(
        &ws,
        Policy::permissive(),
        &gated,
        &resume_and_checkpoint(&ckpt),
    );
    assert_eq!(third.outcomes[0].status, StepStatus::SkippedCheckpoint);
    assert_eq!(checkpoint_lines(&ckpt).len(), 2, "no record for a checkpoint skip");
}

#[test]
fn denied_step_reruns_and_stays_denied_without_policy_change() {
    let ws = temp_ws("denied-rerun");
    let ckpt = ws.join("ckpt.jsonl");
    let write = plan(json!({"steps": [
        {"id": "w", "tool": "write_file", "args": {"path": "a.txt", "content": "x\n"}},
    ]}));
    // Default policy denies write.
    let first = run_ok(&ws, Policy::default(), &write, &checkpoint_only(&ckpt));
    assert_eq!(first.outcomes[0].status, StepStatus::Denied);
    assert!(!ws.join("a.txt").exists());
    // Resume under the same policy: a checkpoint never grants
    // permission, so the denied step re-runs and is denied
    // again.
    let second = run_ok(&ws, Policy::default(), &write, &resume_only(&ckpt));
    assert_eq!(second.outcomes[0].status, StepStatus::Denied);
    assert_eq!(second.steps_checkpoint_skipped, 0);
    assert!(!ws.join("a.txt").exists());
    // Resume under a policy that allows write: the step now
    // executes. The checkpoint neither granted nor blocked.
    let third = run_ok(&ws, Policy::permissive(), &write, &resume_only(&ckpt));
    assert_eq!(third.outcomes[0].status, StepStatus::Ok);
    assert!(ws.join("a.txt").exists());
}

#[test]
fn unknown_step_id_in_checkpoint_is_an_error_and_nothing_executes() {
    let ws = temp_ws("unknown-id");
    let ckpt = ws.join("ckpt.jsonl");
    std::fs::write(
        &ckpt,
        "{\"step\":0,\"id\":\"ghost\",\"tool\":\"write_file\",\"status\":\"ok\",\"output\":{},\"attempts\":1}\n",
    )
    .unwrap();
    let err = runtime(&ws, Policy::permissive())
        .run_with_options(&full_plan(), None, None, &resume_only(&ckpt))
        .unwrap_err();
    assert!(matches!(err, CheckpointError::UnknownStep { .. }), "{err}");
    assert!(err.to_string().contains("ghost"), "{err}");
    assert!(!ws.join("notes/input.txt").exists(), "nothing executed");
}

#[test]
fn unknown_step_index_in_checkpoint_is_an_error() {
    let ws = temp_ws("unknown-index");
    let ckpt = ws.join("ckpt.jsonl");
    std::fs::write(
        &ckpt,
        "{\"step\":9,\"tool\":\"write_file\",\"status\":\"ok\",\"output\":{},\"attempts\":1}\n",
    )
    .unwrap();
    let err = runtime(&ws, Policy::permissive())
        .run_with_options(&full_plan(), None, None, &resume_only(&ckpt))
        .unwrap_err();
    assert!(matches!(err, CheckpointError::UnknownStep { .. }), "{err}");
    assert!(!ws.join("notes/input.txt").exists(), "nothing executed");
}

#[test]
fn truncated_last_line_is_tolerated_and_its_step_reruns() {
    let ws = temp_ws("truncated-last");
    let ckpt = ws.join("ckpt.jsonl");
    run_ok(&ws, Policy::permissive(), &partial_plan(), &checkpoint_only(&ckpt));
    // Simulate a crash mid-write of the next record: a torn
    // final line with no newline.
    let mut text = std::fs::read_to_string(&ckpt).unwrap();
    text.push_str("{\"step\":2,\"id\":\"write-summary\",\"tool\":\"write_fi");
    std::fs::write(&ckpt, text).unwrap();
    let summary = run_ok(&ws, Policy::permissive(), &full_plan(), &resume_only(&ckpt));
    assert_eq!(summary.steps_checkpoint_skipped, 2);
    assert_eq!(summary.outcomes[2].status, StepStatus::Ok, "torn record's step re-runs");
    assert!(ws.join("notes/summary.txt").exists());
}

#[test]
fn corrupt_middle_line_is_an_error_and_nothing_executes() {
    let ws = temp_ws("corrupt-middle");
    let ckpt = ws.join("ckpt.jsonl");
    std::fs::write(
        &ckpt,
        concat!(
            "{\"step\":0,\"id\":\"write-input\",\"tool\":\"write_file\",\"status\":\"ok\",\"output\":{},\"attempts\":1}\n",
            "this is not json\n",
            "{\"step\":1,\"id\":\"read-input\",\"tool\":\"read_file\",\"status\":\"ok\",\"output\":{\"content\":\"x\"},\"attempts\":1}\n",
        ),
    )
    .unwrap();
    let err = runtime(&ws, Policy::permissive())
        .run_with_options(&full_plan(), None, None, &resume_only(&ckpt))
        .unwrap_err();
    match err {
        CheckpointError::Corrupt { line, .. } => assert_eq!(line, 2),
        other => panic!("expected corrupt line 2, got {other}"),
    }
    assert!(!ws.join("notes/summary.txt").exists(), "nothing executed");
}

#[test]
fn resume_with_missing_checkpoint_file_is_an_error_not_a_fresh_run() {
    let ws = temp_ws("missing");
    let ckpt = ws.join("no-such-ckpt.jsonl");
    let err = runtime(&ws, Policy::permissive())
        .run_with_options(&full_plan(), None, None, &resume_only(&ckpt))
        .unwrap_err();
    assert!(matches!(err, CheckpointError::NotFound(_)), "{err}");
    assert!(err.to_string().contains("refusing to silently start fresh"), "{err}");
    assert!(!ws.join("notes/input.txt").exists(), "nothing executed");
}

#[test]
fn checkpoint_records_are_flushed_as_each_step_completes() {
    let ws = temp_ws("flushed");
    let ckpt = ws.join("ckpt.jsonl");
    // The sink fires per completed step; the checkpoint
    // record is written before the sink, so reading the file
    // inside the sink must already see that step's record —
    // incremental durability, not a write at end of run.
    let seen: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));
    let seen_in_sink = Rc::clone(&seen);
    let ckpt_in_sink = ckpt.clone();
    let mut sink = move |_record: &anvil::trace::TraceRecord| {
        let count = std::fs::read_to_string(&ckpt_in_sink)
            .map(|t| t.lines().count())
            .unwrap_or(0);
        seen_in_sink.borrow_mut().push(count);
    };
    let sequential = plan(json!({"steps": [
        {"tool": "write_file", "args": {"path": "a.txt", "content": "a\n"}},
        {"tool": "write_file", "args": {"path": "b.txt", "content": "b\n"}},
        {"tool": "write_file", "args": {"path": "c.txt", "content": "c\n"}},
    ]}));
    let summary = runtime(&ws, Policy::permissive())
        .run_with_options(
            &sequential,
            None,
            Some(&mut sink),
            &checkpoint_only(&ckpt),
        )
        .unwrap();
    assert_eq!(summary.steps_ok, 3);
    assert_eq!(*seen.borrow(), vec![1, 2, 3], "each record visible as its step completes");
}

#[test]
fn fresh_checkpoint_run_truncates_stale_records() {
    let ws = temp_ws("truncate");
    let ckpt = ws.join("ckpt.jsonl");
    // A stale ok record from an unrelated earlier run must
    // not govern a fresh --checkpoint run (no --resume).
    std::fs::write(
        &ckpt,
        "{\"step\":0,\"id\":\"write-input\",\"tool\":\"write_file\",\"status\":\"ok\",\"output\":{},\"attempts\":1}\n",
    )
    .unwrap();
    let summary = run_ok(&ws, Policy::permissive(), &partial_plan(), &checkpoint_only(&ckpt));
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(summary.steps_checkpoint_skipped, 0);
    assert!(ws.join("notes/input.txt").exists(), "the step really ran");
    assert_eq!(checkpoint_lines(&ckpt).len(), 2, "stale record truncated away");
}

#[test]
fn group_plan_steps_checkpoint_and_resume_by_index() {
    let ws = temp_ws("group");
    let ckpt = ws.join("ckpt.jsonl");
    // No ids, one parallel group plus a barrier: identity on
    // resume is the step index (and tool).
    let grouped = plan(json!({"steps": [
        {"tool": "write_file", "args": {"path": "a.txt", "content": "a\n"}, "group": "setup"},
        {"tool": "write_file", "args": {"path": "b.txt", "content": "b\n"}, "group": "setup"},
        {"tool": "list_dir", "args": {"path": "."}},
    ]}));
    let first = run_ok(&ws, Policy::permissive(), &grouped, &checkpoint_only(&ckpt));
    assert_eq!(first.steps_ok, 3);
    let lines = checkpoint_lines(&ckpt);
    assert_eq!(lines.len(), 3);
    assert!(lines.iter().all(|l| l.get("id").is_none()), "id-less steps omit id");
    std::fs::remove_file(ws.join("a.txt")).unwrap();
    let second = run_ok(&ws, Policy::permissive(), &grouped, &resume_only(&ckpt));
    assert_eq!(second.steps_checkpoint_skipped, 3);
    assert_eq!(second.steps_ok, 0);
    assert!(!ws.join("a.txt").exists(), "checkpointed group step did not re-run");
}

#[test]
fn checkpoint_skips_consume_no_run_budget() {
    let ws = temp_ws("budget");
    let ckpt = ws.join("ckpt.jsonl");
    run_ok(&ws, Policy::permissive(), &partial_plan(), &checkpoint_only(&ckpt));
    // One tool call of budget: the two checkpoint skips are
    // free, the one executing step spends it.
    let mut policy = Policy::permissive();
    policy.max_tool_calls = 1;
    let summary = run_ok(&ws, policy, &full_plan(), &resume_only(&ckpt));
    assert_eq!(summary.steps_checkpoint_skipped, 2);
    assert_eq!(summary.outcomes[2].status, StepStatus::Ok);
    assert_eq!(summary.steps_budget_skipped, 0);
    assert_eq!(summary.tool_calls_dispatched, 1);
}

#[test]
fn policy_gate_still_denies_a_dependent_fed_by_stored_output() {
    let ws = temp_ws("gate-dependent");
    let ckpt = ws.join("ckpt.jsonl");
    // Hand-written ok record: read-input's stored output
    // feeds write-summary, but the write itself must still
    // pass the gate under a policy that denies write.
    std::fs::write(
        &ckpt,
        "{\"step\":1,\"id\":\"read-input\",\"tool\":\"read_file\",\"status\":\"ok\",\"output\":{\"path\":\"notes/input.txt\",\"content\":\"stored\\n\"},\"attempts\":1}\n",
    )
    .unwrap();
    let summary = run_ok(&ws, Policy::default(), &full_plan(), &resume_only(&ckpt));
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied, "write-input gated");
    assert_eq!(summary.outcomes[1].status, StepStatus::SkippedCheckpoint);
    assert_eq!(
        summary.outcomes[2].status,
        StepStatus::Denied,
        "a checkpoint feeds data, never permission"
    );
    assert!(!ws.join("notes/summary.txt").exists());
}

#[test]
fn sandbox_still_denies_a_path_from_stored_output() {
    let ws = temp_ws("sandbox-dependent");
    let ckpt = ws.join("ckpt.jsonl");
    // Stored output names an escaping path; the dependent
    // read that takes it by reference is denied by the
    // sandbox exactly as a literal traversal would be.
    std::fs::write(
        &ckpt,
        "{\"step\":0,\"id\":\"locate\",\"tool\":\"run_command\",\"status\":\"ok\",\"output\":{\"path\":\"../outside.txt\"},\"attempts\":1}\n",
    )
    .unwrap();
    let escaping = plan(json!({"steps": [
        {"id": "locate", "tool": "run_command", "args": {"command": "true"}},
        {"id": "read-it", "tool": "read_file",
         "args": {"path": {"$from_step": "locate", "path": "path"}},
         "depends_on": ["locate"]},
    ]}));
    let summary = run_ok(&ws, Policy::permissive(), &escaping, &resume_only(&ckpt));
    assert_eq!(summary.outcomes[0].status, StepStatus::SkippedCheckpoint);
    assert_eq!(summary.outcomes[1].status, StepStatus::Denied);
    let detail = summary.outcomes[1].detail.as_deref().unwrap();
    assert!(detail.contains("traversal"), "{detail}");
}

#[test]
fn tool_mismatch_against_the_plan_is_an_error() {
    let ws = temp_ws("tool-mismatch");
    let ckpt = ws.join("ckpt.jsonl");
    // write-input recorded as read_file: the plan changed
    // under the checkpoint.
    std::fs::write(
        &ckpt,
        "{\"step\":0,\"id\":\"write-input\",\"tool\":\"read_file\",\"status\":\"ok\",\"output\":{},\"attempts\":1}\n",
    )
    .unwrap();
    let err = runtime(&ws, Policy::permissive())
        .run_with_options(&full_plan(), None, None, &resume_only(&ckpt))
        .unwrap_err();
    assert!(matches!(err, CheckpointError::ToolMismatch { .. }), "{err}");
    assert!(!ws.join("notes/input.txt").exists(), "nothing executed");
}

#[test]
fn ok_record_without_output_is_corrupt() {
    let ws = temp_ws("ok-no-output");
    let ckpt = ws.join("ckpt.jsonl");
    std::fs::write(
        &ckpt,
        concat!(
            "{\"step\":0,\"id\":\"write-input\",\"tool\":\"write_file\",\"status\":\"ok\",\"attempts\":1}\n",
            "{\"step\":1,\"id\":\"read-input\",\"tool\":\"read_file\",\"status\":\"ok\",\"output\":{\"content\":\"x\"},\"attempts\":1}\n",
        ),
    )
    .unwrap();
    let err = runtime(&ws, Policy::permissive())
        .run_with_options(&full_plan(), None, None, &resume_only(&ckpt))
        .unwrap_err();
    match err {
        CheckpointError::Corrupt { line, message, .. } => {
            assert_eq!(line, 1);
            assert!(message.contains("output"), "{message}");
        }
        other => panic!("expected corrupt, got {other}"),
    }
}

#[test]
fn reordered_plan_resumes_by_step_id() {
    let ws = temp_ws("reordered");
    let ckpt = ws.join("ckpt.jsonl");
    let first_plan = plan(json!({"steps": [
        {"id": "a", "tool": "write_file", "args": {"path": "a.txt", "content": "a\n"}},
    ]}));
    run_ok(&ws, Policy::permissive(), &first_plan, &checkpoint_only(&ckpt));
    std::fs::remove_file(ws.join("a.txt")).unwrap();
    // Same steps, different file order, one new step first:
    // identity is the id, so `a` still skips at its new index.
    let reordered = plan(json!({"steps": [
        {"id": "b", "tool": "write_file", "args": {"path": "b.txt", "content": "b\n"}},
        {"id": "a", "tool": "write_file", "args": {"path": "a.txt", "content": "a\n"}},
    ]}));
    let summary = run_ok(&ws, Policy::permissive(), &reordered, &resume_only(&ckpt));
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[1].status, StepStatus::SkippedCheckpoint);
    assert!(ws.join("b.txt").exists());
    assert!(!ws.join("a.txt").exists(), "a did not re-run at its new index");
}

#[test]
fn dependency_skip_is_recorded_and_the_step_reruns_after_the_fix() {
    let ws = temp_ws("dep-skip-rerun");
    let ckpt = ws.join("ckpt.jsonl");
    let chained = plan(json!({"steps": [
        {"id": "root", "tool": "run_command",
         "args": {"command": "test -f ready.txt"}},
        {"id": "leaf", "tool": "write_file",
         "args": {"path": "leaf.txt", "content": "leaf\n"}, "depends_on": ["root"]},
    ]}));
    let first = run_ok(&ws, Policy::permissive(), &chained, &checkpoint_only(&ckpt));
    assert_eq!(first.outcomes[0].status, StepStatus::Failed);
    assert_eq!(first.outcomes[1].status, StepStatus::SkippedDependency);
    let lines = checkpoint_lines(&ckpt);
    assert_eq!(lines.len(), 2, "the skip is recorded too");
    assert_eq!(lines[1]["id"], "leaf");
    assert_eq!(lines[1]["status"], "skipped_dependency");
    assert_eq!(lines[1]["attempts"], 0);
    // Fix the root's cause and resume: neither record is ok,
    // so both steps execute and the leaf now runs.
    std::fs::write(ws.join("ready.txt"), "ready\n").unwrap();
    let second = run_ok(&ws, Policy::permissive(), &chained, &resume_only(&ckpt));
    assert_eq!(second.outcomes[0].status, StepStatus::Ok);
    assert_eq!(second.outcomes[1].status, StepStatus::Ok);
    assert!(ws.join("leaf.txt").exists());
}

#[test]
fn report_aggregates_checkpoint_skips() {
    let trace = concat!(
        "{\"run_id\":\"r1\",\"step\":0,\"tool\":\"write_file\",\"status\":\"skipped_checkpoint\",\"skip_reason\":\"checkpoint\",\"latency_ms\":0.0,\"detail\":\"checkpoint: step completed ok in an earlier run (1 attempt(s) recorded); skipped on resume, stored output reused\"}\n",
        "{\"run_id\":\"r1\",\"step\":1,\"tool\":\"write_file\",\"status\":\"ok\",\"latency_ms\":1.0}\n",
        "{\"run_id\":\"r1\",\"step\":2,\"tool\":\"read_file\",\"status\":\"skipped_dependency\",\"latency_ms\":0.0,\"detail\":\"dependency 'x' ended with status failed; step not run\"}\n",
    );
    let report = summarize(trace, 5);
    assert_eq!(report.checkpoint_skipped.len(), 1);
    assert_eq!(report.skipped.len(), 1, "dependency skips stay separate");
    assert_eq!(report.by_status["skipped_checkpoint"], 1);
    assert_eq!(report.by_tool["write_file"].checkpoint_skipped, 1);
    assert_eq!(report.by_tool["write_file"].ok, 1, "checkpoint skips are not ok");
    for agg in report.by_tool.values() {
        assert_eq!(
            agg.count,
            agg.ok + agg.denied + agg.failed + agg.timeout + agg.skipped
                + agg.budget_skipped + agg.checkpoint_skipped + agg.unknown_tool + agg.other,
            "outcome counts split the tool count exactly"
        );
    }
    let text = render(&report, "trace.jsonl");
    assert!(text.contains("checkpoint skips: 1 step(s) skipped_checkpoint (checkpoint)"), "{text}");
    assert!(text.contains("checkpoint-skipped steps (already ok in checkpoint):"), "{text}");
    let parsed: Value = serde_json::from_str(&render_json(&report, "trace.jsonl")).unwrap();
    assert_eq!(parsed["checkpoint_skipped_steps"], 1);
    assert_eq!(parsed["by_tool"]["write_file"]["checkpoint_skipped"], 1);
    // Comparison diffs checkpoint skips per tool and per run.
    let old = summarize(
        "{\"run_id\":\"r0\",\"step\":0,\"tool\":\"write_file\",\"status\":\"ok\",\"latency_ms\":1.0}\n",
        5,
    );
    let cmp = compare(&old, &report);
    let write_delta = cmp.by_tool.iter().find(|d| d.tool == "write_file").unwrap();
    assert_eq!(write_delta.checkpoint_skipped_delta, 1);
    let rendered = render_comparison(&cmp, "old.jsonl", "new.jsonl");
    assert!(rendered.contains("checkpoint skips: 0 -> 1 (+1)"), "{rendered}");
    // A plain trace renders with no checkpoint section.
    let plain = render(&old, "trace.jsonl");
    assert!(!plain.contains("checkpoint"), "{plain}");
}

#[test]
fn cli_checkpoint_example_then_resume_skips_everything() {
    let ws = temp_ws("cli");
    let ckpt = ws.join("ckpt.jsonl");
    let run_cli = |extra: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
            .args(["run", "examples/checkpoint-plan.json", "--workspace"])
            .arg(&ws)
            .args(["--policy", "examples/policy.json", "--trace"])
            .arg(ws.join("trace.jsonl"))
            .args(extra)
            .arg(&ckpt)
            .output()
            .unwrap()
    };
    let out = run_cli(&["--checkpoint"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("3 ok"), "{stdout}");
    assert!(ws.join("notes/summary.txt").exists());
    assert_eq!(checkpoint_lines(&ckpt).len(), 3);
    // Delete the summary and resume (appending to the same
    // checkpoint): every step skips, the summary is not
    // recreated, and the exit code still says success.
    std::fs::remove_file(ws.join("notes/summary.txt")).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run", "examples/checkpoint-plan.json", "--workspace"])
        .arg(&ws)
        .args(["--policy", "examples/policy.json", "--trace"])
        .arg(ws.join("trace.jsonl"))
        .arg("--resume")
        .arg(&ckpt)
        .arg("--checkpoint")
        .arg(&ckpt)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("skipped_checkpoint"), "{stdout}");
    assert!(stdout.contains(", 3 checkpoint-skipped"), "{stdout}");
    assert!(!ws.join("notes/summary.txt").exists(), "resumed steps did not re-run");
    assert_eq!(checkpoint_lines(&ckpt).len(), 3, "skips append no records");
    // Resuming from a missing checkpoint exits 2 and runs
    // nothing.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run", "examples/checkpoint-plan.json", "--workspace"])
        .arg(&ws)
        .args(["--policy", "examples/policy.json", "--resume"])
        .arg(ws.join("missing.jsonl"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("does not exist"), "{stderr}");
}

#[test]
fn resume_to_a_different_checkpoint_file_seeds_the_ok_records() {
    let ws = temp_ws("seed-other-file");
    let ckpt_a = ws.join("a.jsonl");
    let ckpt_b = ws.join("b.jsonl");
    run_ok(&ws, Policy::permissive(), &partial_plan(), &checkpoint_only(&ckpt_a));
    // Resume from A, checkpoint to B: B is seeded with the
    // resumed ok records before the new step's record, so a
    // later resume from B alone still skips everything.
    let options = CheckpointOptions {
        checkpoint: Some(ckpt_b.clone()),
        resume: Some(ckpt_a.clone()),
    };
    let summary = run_ok(&ws, Policy::permissive(), &full_plan(), &options);
    assert_eq!(summary.steps_checkpoint_skipped, 2);
    assert_eq!(summary.outcomes[2].status, StepStatus::Ok);
    let lines = checkpoint_lines(&ckpt_b);
    assert_eq!(lines.len(), 3, "two seeded records plus the new step");
    assert_eq!(lines[0]["id"], "write-input");
    assert_eq!(lines[1]["id"], "read-input");
    assert_eq!(lines[2]["id"], "write-summary");
    std::fs::remove_file(ws.join("notes/summary.txt")).unwrap();
    let again = run_ok(&ws, Policy::permissive(), &full_plan(), &resume_only(&ckpt_b));
    assert_eq!(again.steps_checkpoint_skipped, 3);
    assert!(!ws.join("notes/summary.txt").exists());
}

#[test]
fn empty_checkpoint_file_resumes_as_nothing_completed() {
    let ws = temp_ws("empty-ckpt");
    let ckpt = ws.join("ckpt.jsonl");
    // The file exists but holds no records: the earlier run
    // crashed before its first step completed, so every
    // step executes. (A missing file is the error case.)
    std::fs::write(&ckpt, "").unwrap();
    let summary = run_ok(&ws, Policy::permissive(), &partial_plan(), &resume_only(&ckpt));
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(summary.steps_checkpoint_skipped, 0);
}
