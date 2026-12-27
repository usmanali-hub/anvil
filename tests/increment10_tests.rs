//! Increment 10: output size limits in operator policy. The
//! policy carries `max_output_bytes` (default 65536, `0` for
//! no cap); a step may declare a smaller cap for itself but
//! never a larger one. Stored tool output over the effective
//! cap is truncated structure-preservingly — longest strings
//! cut to a common water level on UTF-8 boundaries, each cut
//! ending with a marker naming the original size and the cap
//! — dependents referencing the step receive the truncated
//! value, the trace records original size, stored size, the
//! truncated flag, and the cap, validation warns on clamps
//! and on literal content already over the cap, and the
//! report aggregates truncations per tool and per run.

use anvil::output::{cap_output, effective_cap, serialized_len};
use anvil::plan::Plan;
use anvil::policy::{Permission, Policy};
use anvil::report::{compare, render, render_comparison, render_json, summarize};
use anvil::runtime::{Runtime, StepStatus};
use anvil::sandbox::Sandbox;
use anvil::tools::{builtin_tools, ArgSpec, Tool, ToolRegistry, ToolResult, ToolSpec};
use anvil::validate::{validate_plan_text, IssueKind, Severity};
use serde_json::{json, Value};
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test10-{tag}-{}", std::process::id()));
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

/// Echo tool: returns its args as its output, so a test can
/// hand the runtime an output of an exact shape.
struct Echo;

impl Tool for Echo {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echo",
            description: "Return the args as the output",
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
        Ok(args.clone())
    }
}

fn echo_runtime(ws: &PathBuf, cap: usize) -> Runtime {
    let mut reg = ToolRegistry::new();
    reg.register(Box::new(Echo));
    let mut policy = Policy::permissive();
    policy.max_output_bytes = cap;
    Runtime::new(reg, ws, policy).unwrap()
}

fn capped_policy(cap: usize) -> Policy {
    let mut policy = Policy::permissive();
    policy.max_output_bytes = cap;
    policy
}

#[test]
fn policy_default_absent_and_zero() {
    assert_eq!(Policy::default().max_output_bytes, 65536);
    assert_eq!(Policy::permissive().max_output_bytes, 65536);
    // Absent from the policy file means the default, not no cap.
    let absent: Policy = serde_json::from_str("{}").unwrap();
    assert_eq!(absent.max_output_bytes, 65536);
    // Zero is the operator's explicit opt-out.
    let zero: Policy = serde_json::from_str(r#"{"max_output_bytes":0}"#).unwrap();
    assert_eq!(zero.max_output_bytes, 0);
    let set: Policy = serde_json::from_str(r#"{"max_output_bytes":1234}"#).unwrap();
    assert_eq!(set.max_output_bytes, 1234);
}

#[test]
fn effective_cap_clamps_step_to_policy() {
    let step = |declared: Option<usize>| {
        let mut step = json!({"tool": "read_file", "args": {"path": "a.txt"}});
        if let Some(value) = declared {
            step["max_output_bytes"] = json!(value);
        }
        plan(json!({"steps": [step]})).steps.into_iter().next().unwrap()
    };
    let policy = |cap: usize| {
        let mut policy = Policy::default();
        policy.max_output_bytes = cap;
        policy
    };
    // No declaration: the policy cap.
    assert_eq!(effective_cap(&step(None), &policy(1000)), 1000);
    // Tightening is honoured.
    assert_eq!(effective_cap(&step(Some(10)), &policy(1000)), 10);
    // Widening is clamped to policy.
    assert_eq!(effective_cap(&step(Some(999_999)), &policy(1000)), 1000);
    // Asking for no cap is clamped too; only the operator
    // disables the cap.
    assert_eq!(effective_cap(&step(Some(0)), &policy(1000)), 1000);
    // Under an uncapped policy a step may still cap itself.
    assert_eq!(effective_cap(&step(Some(10)), &policy(0)), 10);
    assert_eq!(effective_cap(&step(None), &policy(0)), 0);
    assert_eq!(effective_cap(&step(Some(0)), &policy(0)), 0);
}

#[test]
fn serialized_len_matches_serde_json() {
    for value in [
        json!(null),
        json!(true),
        json!(false),
        json!(0),
        json!(-17),
        json!(3.25),
        json!("plain"),
        json!("quote \" backslash \\ newline \n tab \t"),
        json!("unicode é \u{1f600} control \u{0001}"),
        json!([1, "two", [3], {"four": null}]),
        json!({"path": "a.txt", "bytes": 5000, "content": "x".repeat(500)}),
        json!({}),
        json!([]),
        // Escapes at every chunk boundary of the fast scan.
        json!("\"\\\\\n\t\u{0001}\u{001f} plain text padding padding"),
        json!(format!("{} \" {} \\ {} \n {}", "a".repeat(7), "b".repeat(8), "c".repeat(9), "d".repeat(64))),
        json!("x".repeat(100_000)),
    ] {
        assert_eq!(
            serialized_len(&value),
            serde_json::to_string(&value).unwrap().len(),
            "value: {value}"
        );
    }
}

#[test]
fn boundary_exact_at_cap_is_not_truncated() {
    // A 100-byte string serializes to 102 bytes with quotes.
    let value = Value::String("x".repeat(100));
    let (stored, info) = cap_output(value.clone(), 102);
    assert_eq!(stored, value);
    assert_eq!(info.original_bytes, 102);
    assert_eq!(info.stored_bytes, 102);
    assert!(!info.truncated);
    assert_eq!(info.cap_bytes, 102);

    // Same for an object output, at its exact serialized size.
    let object = json!({"path": "a.txt", "content": "y".repeat(50)});
    let exact = serde_json::to_string(&object).unwrap().len();
    let (stored, info) = cap_output(object.clone(), exact);
    assert_eq!(stored, object);
    assert!(!info.truncated);
    assert_eq!(info.stored_bytes, exact);
}

#[test]
fn one_byte_over_cap_truncates_with_marker() {
    let value = Value::String("x".repeat(100));
    let (stored, info) = cap_output(value, 101);
    assert!(info.truncated);
    assert_eq!(info.original_bytes, 102);
    assert!(info.stored_bytes <= 101, "stored {}", info.stored_bytes);
    assert_eq!(info.stored_bytes, serialized_len(&stored));
    let text = stored.as_str().unwrap();
    // The marker states the string's size, the whole output's
    // size, and the cap.
    assert!(
        text.contains(
            "[anvil: output truncated; this string was 100 bytes, \
             whole output was 102 bytes, cap 101 bytes]"
        ),
        "text: {text}"
    );
    // What remains before the marker is a prefix of the original.
    let kept = text.split("\n[anvil:").next().unwrap();
    assert!(!kept.is_empty() && kept.chars().all(|c| c == 'x'));

    // An object one byte over keeps its structure and small fields.
    let object = json!({"path": "a.txt", "content": "y".repeat(500)});
    let exact = serde_json::to_string(&object).unwrap().len();
    let (stored, info) = cap_output(object, exact - 1);
    assert!(info.truncated);
    assert!(info.stored_bytes <= exact - 1);
    assert_eq!(stored["path"], "a.txt");
    assert!(stored["content"].as_str().unwrap().contains("output truncated"));
}

#[test]
fn unicode_is_never_split() {
    // Each é is 2 bytes, each crab 4; a cap landing mid-char
    // must drop the whole char, never split it.
    let content = "é".repeat(200);
    let (stored, info) = cap_output(json!({"content": content}), 201);
    assert!(info.truncated);
    assert!(info.stored_bytes <= 201);
    let text = stored["content"].as_str().unwrap();
    assert!(!text.contains('\u{fffd}'), "no replacement char: {text}");
    let kept = text.split("\n[anvil:").next().unwrap();
    assert!(kept.chars().all(|c| c == 'é'));
    assert_eq!(kept.len() % 2, 0, "kept prefix is whole chars");

    let crabs = "\u{1f980}".repeat(100);
    let (stored, info) = cap_output(Value::String(crabs), 103);
    assert!(info.truncated);
    assert!(info.stored_bytes <= 103);
    let kept = stored
        .as_str()
        .unwrap()
        .split("\n[anvil:")
        .next()
        .unwrap()
        .to_string();
    assert!(kept.chars().all(|c| c == '\u{1f980}'));
    assert_eq!(kept.len() % 4, 0);
}

#[test]
fn escaped_content_still_fits_the_cap() {
    // Quotes, backslashes, and newlines each cost 2 bytes in
    // JSON; the cut accounts for the escaping, not just the
    // raw byte count.
    let content = "\"\\\n".repeat(500);
    let (stored, info) = cap_output(json!({"content": content}), 200);
    assert!(info.truncated);
    assert!(info.stored_bytes <= 200, "stored {}", info.stored_bytes);
    assert_eq!(
        info.stored_bytes,
        serde_json::to_string(&stored).unwrap().len()
    );
}

#[test]
fn longest_strings_share_the_cut_and_small_ones_survive() {
    let ws = temp_ws("pair");
    let runtime = echo_runtime(&ws, 600);
    let summary = runtime.run(
        &plan(json!({"steps": [
            {"tool": "echo", "args": {
                "small": "keep-me",
                "a": "x".repeat(2000),
                "b": "y".repeat(2000),
            }}
        ]})),
        None,
    );
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.output_truncated, Some(true));
    assert!(outcome.output_stored_bytes.unwrap() <= 600);
    let result = outcome.result.as_ref().unwrap();
    assert_eq!(result["small"], "keep-me");
    let kept_a = result["a"].as_str().unwrap().split("\n[anvil:").next().unwrap().len();
    let kept_b = result["b"].as_str().unwrap().split("\n[anvil:").next().unwrap().len();
    assert!(result["a"].as_str().unwrap().contains("output truncated"));
    assert!(result["b"].as_str().unwrap().contains("output truncated"));
    // The water level cuts both long strings to about the
    // same kept length instead of starving the second field.
    assert!(kept_a.abs_diff(kept_b) <= 2, "kept {kept_a} vs {kept_b}");
    assert!(kept_a > 100, "both keep a useful head: {kept_a}");
}

#[test]
fn output_with_no_strings_becomes_a_preview_wrapper() {
    let ws = temp_ws("numbers");
    let runtime = echo_runtime(&ws, 400);
    let numbers: Vec<i64> = (0..2000).collect();
    let summary = runtime.run(
        &plan(json!({"steps": [{"tool": "echo", "args": {"value": numbers}}]})),
        None,
    );
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.output_truncated, Some(true));
    assert!(outcome.output_original_bytes.unwrap() > 400);
    assert!(outcome.output_stored_bytes.unwrap() <= 400);
    let result = outcome.result.as_ref().unwrap();
    assert_eq!(result["truncated"], true);
    assert_eq!(result["max_output_bytes"], 400);
    assert_eq!(
        result["original_bytes"].as_u64().unwrap() as usize,
        outcome.output_original_bytes.unwrap()
    );
    let preview = result["preview"].as_str().unwrap();
    assert!(preview.contains("no strings to cut"), "preview: {preview}");
    assert!(preview.contains("cap 400 bytes"));
}

#[test]
fn tiny_cap_stores_the_marker_and_says_so() {
    // A cap smaller than the structure plus the marker cannot
    // be met without cutting the marker, which carries the
    // counts. The stored output exceeds the cap, the marker
    // is whole, and the recorded stored size is the truth.
    let ws = temp_ws("tiny");
    std::fs::write(ws.join("big.txt"), "x".repeat(5000)).unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, capped_policy(10)).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [{"tool": "read_file", "args": {"path": "big.txt"}}]})),
        None,
    );
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.output_truncated, Some(true));
    assert_eq!(outcome.output_cap_bytes, Some(10));
    assert!(outcome.output_stored_bytes.unwrap() > 10);
    let result = outcome.result.as_ref().unwrap();
    assert_eq!(result["path"], "big.txt");
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("cap 10 bytes"), "content: {content}");
    assert!(!content.contains("xxxx"), "no body survives: {content}");
}

#[test]
fn read_file_truncation_trace_and_summary() {
    let ws = temp_ws("read");
    std::fs::write(ws.join("big.txt"), "x".repeat(5000)).unwrap();
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, capped_policy(300)).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [{"tool": "read_file", "args": {"path": "big.txt"}}]})),
        Some(&trace),
    );
    assert_eq!(summary.steps_ok, 1);
    assert_eq!(summary.steps_truncated, 1);
    let outcome = &summary.outcomes[0];
    let expected_original = serde_json::to_string(
        &json!({"path": "big.txt", "bytes": 5000, "content": "x".repeat(5000)}),
    )
    .unwrap()
    .len();
    assert_eq!(outcome.output_original_bytes, Some(expected_original));
    assert!(outcome.output_stored_bytes.unwrap() <= 300);
    assert_eq!(outcome.output_truncated, Some(true));
    assert_eq!(outcome.output_cap_bytes, Some(300));
    let result = outcome.result.as_ref().unwrap();
    // The tool's own byte count still reports the file's true
    // size; the content is the truncated value with its marker.
    assert_eq!(result["bytes"], 5000);
    let content = result["content"].as_str().unwrap();
    assert!(content.starts_with("xxxx"));
    assert!(content.contains("this string was 5000 bytes"));
    assert!(content.contains("cap 300 bytes"));
    assert!(content.len() < 5000);

    let lines = trace_lines(&trace);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["output_original_bytes"], expected_original);
    assert_eq!(
        lines[0]["output_stored_bytes"].as_u64().unwrap() as usize,
        outcome.output_stored_bytes.unwrap()
    );
    assert_eq!(lines[0]["output_truncated"], true);
    assert_eq!(lines[0]["output_cap_bytes"], 300);
    // Sizes are traced, the output itself never is.
    assert!(!std::fs::read_to_string(&trace).unwrap().contains("xxxx"));
}

#[test]
fn untruncated_and_outputless_steps_trace_honestly() {
    let ws = temp_ws("honest");
    std::fs::write(ws.join("small.txt"), "hi\n").unwrap();
    let trace = ws.join("trace.jsonl");
    // Default policy: write is denied, read runs.
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [
            {"tool": "read_file", "args": {"path": "small.txt"}},
            {"tool": "write_file", "args": {"path": "out.txt", "content": "nope"}},
        ]})),
        Some(&trace),
    );
    assert_eq!(summary.steps_truncated, 0);
    let read = &summary.outcomes[0];
    assert_eq!(read.output_truncated, Some(false));
    assert_eq!(read.output_original_bytes, read.output_stored_bytes);
    assert_eq!(read.output_cap_bytes, Some(65536));
    let denied = &summary.outcomes[1];
    assert_eq!(denied.status, StepStatus::Denied);
    assert_eq!(denied.output_truncated, None);
    assert_eq!(denied.output_original_bytes, None);

    let lines = trace_lines(&trace);
    assert_eq!(lines[0]["output_truncated"], false);
    assert!(lines[1].get("output_truncated").is_none());
    assert!(lines[1].get("output_original_bytes").is_none());
}

#[test]
fn dependents_receive_the_truncated_value() {
    let ws = temp_ws("refs");
    let runtime = Runtime::new(builtin_tools(), &ws, capped_policy(400)).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [
            {"id": "write", "tool": "write_file",
             "args": {"path": "big.txt", "content": "x".repeat(5000)}},
            {"id": "read", "tool": "read_file",
             "args": {"path": "big.txt"}, "depends_on": ["write"]},
            {"id": "copy-template", "tool": "write_file",
             "args": {"path": "copy1.txt",
                      "content": "{{steps.read.output.content}}"},
             "depends_on": ["read"]},
            {"id": "copy-object", "tool": "write_file",
             "args": {"path": "copy2.txt",
                      "content": {"$from_step": "read", "path": "content"}},
             "depends_on": ["read"]},
        ]})),
        None,
    );
    assert_eq!(summary.steps_ok, 4);
    assert_eq!(summary.steps_truncated, 1);
    // The file on disk is whole; only the stored output that
    // dependents receive was cut.
    assert_eq!(std::fs::read_to_string(ws.join("big.txt")).unwrap().len(), 5000);
    for copy in ["copy1.txt", "copy2.txt"] {
        let text = std::fs::read_to_string(ws.join(copy)).unwrap();
        assert!(text.contains("[anvil: output truncated"), "{copy}: {text}");
        assert!(text.contains("cap 400 bytes"), "{copy}: {text}");
        assert!(text.len() < 1000, "{copy} got {} bytes", text.len());
    }
}

#[test]
fn plan_cannot_raise_the_cap_at_runtime() {
    let ws = temp_ws("clamp");
    std::fs::write(ws.join("big.txt"), "x".repeat(5000)).unwrap();
    for declared in [999_999usize, 0] {
        let runtime = Runtime::new(builtin_tools(), &ws, capped_policy(250)).unwrap();
        let summary = runtime.run(
            &plan(json!({"steps": [
                {"tool": "read_file", "args": {"path": "big.txt"},
                 "max_output_bytes": declared}
            ]})),
            None,
        );
        let outcome = &summary.outcomes[0];
        assert_eq!(outcome.output_cap_bytes, Some(250), "declared {declared}");
        assert_eq!(outcome.output_truncated, Some(true));
        assert!(outcome.output_stored_bytes.unwrap() <= 250);
    }
    // A step tightening below a generous policy is honoured.
    let runtime = Runtime::new(builtin_tools(), &ws, capped_policy(100_000)).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [
            {"tool": "read_file", "args": {"path": "big.txt"},
             "max_output_bytes": 250}
        ]})),
        None,
    );
    assert_eq!(summary.outcomes[0].output_cap_bytes, Some(250));
    assert_eq!(summary.outcomes[0].output_truncated, Some(true));
}

#[test]
fn zero_policy_cap_stores_output_whole() {
    let ws = temp_ws("unlimited");
    std::fs::write(ws.join("big.txt"), "x".repeat(5000)).unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, capped_policy(0)).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [{"tool": "read_file", "args": {"path": "big.txt"}}]})),
        None,
    );
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.output_cap_bytes, Some(0));
    assert_eq!(outcome.output_truncated, Some(false));
    assert_eq!(outcome.output_original_bytes, outcome.output_stored_bytes);
    assert_eq!(
        outcome.result.as_ref().unwrap()["content"].as_str().unwrap().len(),
        5000
    );
    assert_eq!(summary.steps_truncated, 0);
}

#[test]
fn failed_command_kept_output_is_capped_too() {
    let ws = temp_ws("failed");
    let runtime = Runtime::new(builtin_tools(), &ws, capped_policy(300)).unwrap();
    let summary = runtime.run(
        &plan(json!({"steps": [
            {"tool": "run_command",
             "args": {"command": "head -c 5000 /dev/zero | tr '\\0' x; exit 1"}}
        ]})),
        None,
    );
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.status, StepStatus::Failed);
    assert_eq!(outcome.output_truncated, Some(true));
    assert!(outcome.output_stored_bytes.unwrap() <= 300);
    assert_eq!(summary.steps_truncated, 1);
    let stdout = outcome.result.as_ref().unwrap()["stdout"].as_str().unwrap();
    assert!(stdout.contains("[anvil: output truncated"), "stdout: {stdout}");
    assert!(stdout.contains("cap 300 bytes"));
}

#[test]
fn validate_warns_on_output_cap_clamp() {
    let policy = capped_policy(1000);
    for declared in [999_999usize, 0] {
        let report = validate_plan_text(
            &json!({"steps": [
                {"tool": "read_file", "args": {"path": "a.txt"},
                 "max_output_bytes": declared}
            ]})
            .to_string(),
            &builtin_tools(),
            &policy,
            None,
        );
        assert!(report.is_ok(), "clamps warn, not error: {:?}", report.issues);
        let warnings: Vec<_> = report
            .warnings()
            .filter(|issue| issue.kind == IssueKind::OutputCapClamped)
            .collect();
        assert_eq!(warnings.len(), 1, "declared {declared}: {:?}", report.issues);
        assert_eq!(warnings[0].severity, Severity::Warning);
        assert!(warnings[0].message.contains("1000"), "{}", warnings[0].message);
        assert_eq!(warnings[0].kind.as_str(), "output_cap_clamped");
    }
    // Tightening, and declaring under an uncapped policy, run
    // as declared and draw no clamp warning.
    for (declared, cap) in [(10usize, 1000usize), (10, 0), (1000, 1000)] {
        let report = validate_plan_text(
            &json!({"steps": [
                {"tool": "read_file", "args": {"path": "a.txt"},
                 "max_output_bytes": declared}
            ]})
            .to_string(),
            &builtin_tools(),
            &capped_policy(cap),
            None,
        );
        assert!(
            report.warnings().all(|issue| issue.kind != IssueKind::OutputCapClamped),
            "declared {declared} cap {cap}: {:?}",
            report.issues
        );
    }
}

#[test]
fn validate_warns_on_literal_content_over_cap_without_executing() {
    let ws = temp_ws("validate-literal");
    let policy = capped_policy(500);
    let report = validate_plan_text(
        &json!({"steps": [
            {"tool": "write_file",
             "args": {"path": "big.txt", "content": "x".repeat(2000)}}
        ]})
        .to_string(),
        &builtin_tools(),
        &policy,
        Some(&ws),
    );
    assert!(report.is_ok());
    let warnings: Vec<_> = report
        .warnings()
        .filter(|issue| issue.kind == IssueKind::OutputTruncationLikely)
        .collect();
    assert_eq!(warnings.len(), 1, "issues: {:?}", report.issues);
    assert!(warnings[0].message.contains("2000"), "{}", warnings[0].message);
    assert!(warnings[0].message.contains("500"), "{}", warnings[0].message);
    // The warning is honest about what is capped: the stored
    // output on read-back, not the write itself.
    assert!(warnings[0].message.contains("writes it whole"), "{}", warnings[0].message);
    assert_eq!(warnings[0].kind.as_str(), "output_truncation_likely");
    // Nothing was executed or created.
    assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 0);

    // Content under the cap draws no warning.
    let report = validate_plan_text(
        &json!({"steps": [
            {"tool": "write_file",
             "args": {"path": "small.txt", "content": "x".repeat(500)}}
        ]})
        .to_string(),
        &builtin_tools(),
        &policy,
        Some(&ws),
    );
    assert!(
        report.warnings().all(|issue| issue.kind != IssueKind::OutputTruncationLikely),
        "issues: {:?}",
        report.issues
    );

    // Referenced content is runtime data: no literal warning,
    // the unverifiable-reference warning covers it instead.
    let report = validate_plan_text(
        &json!({"steps": [
            {"id": "read", "tool": "read_file", "args": {"path": "big.txt"}},
            {"id": "copy", "tool": "write_file",
             "args": {"path": "copy.txt",
                      "content": "{{steps.read.output.content}}"},
             "depends_on": ["read"]},
        ]})
        .to_string(),
        &builtin_tools(),
        &policy,
        Some(&ws),
    );
    assert!(
        report.warnings().all(|issue| issue.kind != IssueKind::OutputTruncationLikely),
        "issues: {:?}",
        report.issues
    );
    assert!(
        report.warnings().any(|issue| issue.kind == IssueKind::Unverifiable),
        "issues: {:?}",
        report.issues
    );
}

fn trace_line(step: usize, tool: &str, original: usize, stored: usize, truncated: bool) -> String {
    format!(
        r#"{{"run_id":"run-1","step":{step},"tool":"{tool}","permission":"read_only","args_hash":"aa","status":"ok","latency_ms":1.0,"output_original_bytes":{original},"output_stored_bytes":{stored},"output_truncated":{truncated},"output_cap_bytes":300}}"#
    )
}

#[test]
fn report_aggregates_truncations() {
    let trace = [
        trace_line(0, "read_file", 5000, 300, true),
        trace_line(1, "read_file", 100, 100, false),
        trace_line(2, "run_command", 9000, 300, true),
        // An older trace line with no output fields at all.
        r#"{"run_id":"run-1","step":3,"tool":"list_dir","permission":"read_only","args_hash":"bb","status":"ok","latency_ms":1.0}"#.to_string(),
    ]
    .join("\n");
    let report = summarize(&trace, 5);
    assert_eq!(report.truncated.len(), 2);
    assert_eq!(report.total_output_original_bytes, 14100);
    assert_eq!(report.total_output_stored_bytes, 700);
    let read = &report.by_tool["read_file"];
    assert_eq!(read.truncated_steps, 1);
    assert_eq!(read.output_original_bytes, 5100);
    assert_eq!(read.output_stored_bytes, 400);
    assert_eq!(report.by_tool["run_command"].truncated_steps, 1);
    assert_eq!(report.by_tool["list_dir"].truncated_steps, 0);

    let text = render(&report, "trace.jsonl");
    assert!(text.contains("output truncations: 2 step(s), 14100 original output bytes -> 700 stored"), "{text}");
    assert!(text.contains("truncated outputs"), "{text}");
    assert!(text.contains("5000 original bytes -> 300 stored (cap 300)"), "{text}");

    let parsed: Value = serde_json::from_str(&render_json(&report, "trace.jsonl")).unwrap();
    assert_eq!(parsed["truncated_steps"], 2);
    assert_eq!(parsed["total_output_original_bytes"], 14100);
    assert_eq!(parsed["total_output_stored_bytes"], 700);
    assert_eq!(parsed["by_tool"]["read_file"]["truncated_steps"], 1);
    assert_eq!(parsed["by_tool"]["read_file"]["output_stored_bytes"], 400);

    // Comparison: truncations are a signed delta like the rest.
    let old = summarize(&trace_line(0, "read_file", 5000, 300, true), 5);
    let cmp = compare(&old, &report);
    let read_delta = cmp.by_tool.iter().find(|d| d.tool == "read_file").unwrap();
    assert_eq!(read_delta.truncated_steps_delta, 0);
    let command_delta = cmp.by_tool.iter().find(|d| d.tool == "run_command").unwrap();
    assert_eq!(command_delta.truncated_steps_delta, 1);
    let text = render_comparison(&cmp, "old.jsonl", "new.jsonl");
    assert!(text.contains("output truncations: 1 -> 2 (+1)"), "{text}");
}

#[test]
fn report_on_old_trace_has_no_truncation_section() {
    let trace = r#"{"run_id":"run-1","step":0,"tool":"read_file","permission":"read_only","args_hash":"aa","status":"ok","latency_ms":1.0}"#;
    let report = summarize(trace, 5);
    assert!(report.truncated.is_empty());
    assert_eq!(report.total_output_original_bytes, 0);
    let text = render(&report, "trace.jsonl");
    assert!(!text.contains("truncat"), "{text}");
}

#[test]
fn cli_marks_truncated_steps_and_counts_them() {
    let ws = temp_ws("cli");
    std::fs::write(ws.join("big.txt"), "x".repeat(5000)).unwrap();
    std::fs::write(
        ws.join("plan.json"),
        json!({"steps": [{"tool": "read_file", "args": {"path": "big.txt"}}]}).to_string(),
    )
    .unwrap();
    std::fs::write(
        ws.join("policy.json"),
        json!({"allow_write": ["write_file"], "allow_exec": ["run_command"],
               "max_output_bytes": 300})
        .to_string(),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run"])
        .arg(ws.join("plan.json"))
        .args(["--workspace"])
        .arg(&ws)
        .args(["--policy"])
        .arg(ws.join("policy.json"))
        .args(["--trace"])
        .arg(ws.join("trace.jsonl"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("(output truncated: "), "{stdout}");
    assert!(stdout.contains("-> "), "{stdout}");
    assert!(stdout.contains(", 1 truncated"), "{stdout}");
}
