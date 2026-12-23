//! Increment 6: step result passing. A step's args may reference
//! the output of an earlier step it directly depends on, either as
//! a typed value (`{"$from_step": "<id>", "path": "..."}`) or
//! embedded in a string (`{{steps.<id>.output...}}`). Substitution
//! happens at dispatch from completed ok outputs; a referenced
//! step that did not complete ok skips the referencing step, and
//! substituted args pass the same policy gate and sandbox as
//! literal ones.

use anvil::plan::Plan;
use anvil::policy::{Permission, Policy};
use anvil::runtime::{Runtime, StepStatus};
use anvil::sandbox::Sandbox;
use anvil::tools::{builtin_tools, ArgSpec, Tool, ToolRegistry, ToolResult, ToolSpec};
use serde_json::{json, Value};
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test6-{tag}-{}", std::process::id()));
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

/// Echo tool: returns its args as its output, so a test can see
/// exactly what substitution handed the tool, types included.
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

fn echo_runtime(ws: &PathBuf) -> Runtime {
    let mut reg = ToolRegistry::new();
    reg.register(Box::new(Echo));
    Runtime::new(reg, ws, Policy::permissive()).unwrap()
}

#[test]
fn chain_write_read_write_passes_content_by_reference() {
    let ws = temp_ws("chain");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // write -> read -> write, the last step's content coming from
    // the read step's output field, not from a literal.
    let p = plan(
        r#"{"steps":[
            {"id":"write","tool":"write_file","args":{"path":"in.txt","content":"passed by reference\n"}},
            {"id":"read","tool":"read_file","args":{"path":"in.txt"},"depends_on":["write"]},
            {"id":"copy","tool":"write_file","args":{"path":"out.txt","content":{"$from_step":"read","path":"content"}},"depends_on":["read"]}
        ]}"#,
    );
    let summary = runtime.run(&p, Some(&trace));
    assert_eq!(summary.steps_ok, 3);
    assert_eq!(
        std::fs::read_to_string(ws.join("out.txt")).unwrap(),
        "passed by reference\n"
    );
    assert_eq!(summary.outcomes[2].resolved_from, vec!["read"]);
    assert!(summary.outcomes[0].resolved_from.is_empty());
    // The trace names the feeding step without dumping its output,
    // and the args hash is of the resolved args, not the reference.
    let lines = trace_lines(&trace);
    assert_eq!(lines[2]["resolved_from"], json!(["read"]));
    assert!(lines[0].get("resolved_from").is_none());
    let trace_text = std::fs::read_to_string(&trace).unwrap();
    assert!(
        !trace_text.contains("passed by reference"),
        "trace must not dump substituted outputs: {trace_text}"
    );
    let unresolved_hash = anvil::trace::args_hash(&p.steps[2].args);
    assert_ne!(
        lines[2]["args_hash"].as_str().unwrap(),
        unresolved_hash,
        "args_hash should cover the resolved args the tool saw"
    );
}

#[test]
fn search_read_write_pipeline_uses_top_hit_path() {
    let ws = temp_ws("pipeline");
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::write(ws.join("notes/a.txt"), "nothing here\n").unwrap();
    std::fs::write(ws.join("notes/b.txt"), "the needle line\nsecond line\n").unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // search -> read the top hit by referenced path (array index in
    // the path) -> write a summary embedding the read content and
    // the search count by template.
    let p = plan(
        r#"{"steps":[
            {"id":"search","tool":"search_text","args":{"query":"needle","path":"notes"}},
            {"id":"read","tool":"read_file","args":{"path":{"$from_step":"search","path":"matches.0.path"}},"depends_on":["search"]},
            {"id":"summary","tool":"write_file","args":{"path":"summary.txt","content":"matches={{steps.search.output.total_matches}} file={{steps.read.output.path}}\n{{steps.read.output.content}}"},"depends_on":["search","read"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 3, "{:?}", summary.outcomes);
    assert_eq!(summary.outcomes[1].resolved_from, vec!["search"]);
    // Repeated references to one step are named once, in first-use
    // order.
    assert_eq!(summary.outcomes[2].resolved_from, vec!["search", "read"]);
    assert_eq!(
        std::fs::read_to_string(ws.join("summary.txt")).unwrap(),
        "matches=1 file=notes/b.txt\nthe needle line\nsecond line\n"
    );
}

#[test]
fn diamond_join_references_both_branches() {
    let ws = temp_ws("diamond");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"id":"root","tool":"write_file","args":{"path":"in.txt","content":"anvil diamond\nanvil again\n"}},
            {"id":"left","tool":"search_text","args":{"query":"anvil"},"depends_on":["root"]},
            {"id":"right","tool":"read_file","args":{"path":"in.txt"},"depends_on":["root"]},
            {"id":"join","tool":"write_file","args":{"path":"join.txt","content":"{{steps.left.output.total_matches}} hits, {{steps.right.output.bytes}} bytes\n"},"depends_on":["left","right"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 4, "{:?}", summary.outcomes);
    assert_eq!(summary.outcomes[3].resolved_from, vec!["left", "right"]);
    assert_eq!(
        std::fs::read_to_string(ws.join("join.txt")).unwrap(),
        "2 hits, 26 bytes\n"
    );
}

#[test]
fn object_form_preserves_json_types() {
    let ws = temp_ws("types");
    let runtime = echo_runtime(&ws);
    // The producer returns a nested structure; the consumer takes
    // a number, a boolean, an object, an array, a nested field,
    // and the whole output, all by reference. None may arrive
    // stringified.
    let p = plan(
        r#"{"steps":[
            {"id":"make","tool":"echo","args":{"value":{"count":7,"flag":true,"nested":{"name":"anvil"},"items":[1,"two"]}}},
            {"id":"take","tool":"echo","args":{
                "count":{"$from_step":"make","path":"value.count"},
                "flag":{"$from_step":"make","path":"value.flag"},
                "nested":{"$from_step":"make","path":"value.nested"},
                "items":{"$from_step":"make","path":"value.items"},
                "name":{"$from_step":"make","path":"value.nested.name"},
                "whole":{"$from_step":"make"}
            },"depends_on":["make"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 2);
    let got = summary.outcomes[1].result.as_ref().unwrap();
    assert_eq!(got["count"], json!(7));
    assert!(got["count"].is_number(), "number must stay a number: {got}");
    assert_eq!(got["flag"], json!(true));
    assert_eq!(got["nested"], json!({"name": "anvil"}));
    assert_eq!(got["items"], json!([1, "two"]));
    assert_eq!(got["name"], json!("anvil"));
    assert_eq!(
        got["whole"],
        json!({"value": {"count": 7, "flag": true, "nested": {"name": "anvil"}, "items": [1, "two"]}})
    );
    // References nested inside arrays and objects substitute too.
    let p = plan(
        r#"{"steps":[
            {"id":"make","tool":"echo","args":{"value":"deep"}},
            {"id":"take","tool":"echo","args":{"value":[{"$from_step":"make","path":"value"}, {"inner":"{{steps.make.output.value}}!"}]},"depends_on":["make"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 2);
    assert_eq!(
        summary.outcomes[1].result.as_ref().unwrap()["value"],
        json!(["deep", {"inner": "deep!"}])
    );
}

#[test]
fn template_form_stringifies_non_strings() {
    let ws = temp_ws("template");
    let runtime = echo_runtime(&ws);
    // Embedded in a string: a string value goes in raw, numbers
    // plainly, objects and arrays as compact JSON, and the whole
    // output (no path) as compact JSON. A template that is the
    // whole value still produces a string.
    let p = plan(
        r#"{"steps":[
            {"id":"make","tool":"echo","args":{"value":{"name":"anvil","count":7,"items":[1,2]}}},
            {"id":"take","tool":"echo","args":{"value":"name={{steps.make.output.value.name}} count={{steps.make.output.value.count}} items={{steps.make.output.value.items}} whole={{steps.make.output}}"},"depends_on":["make"]},
            {"id":"only","tool":"echo","args":{"value":"{{steps.make.output.value.count}}"},"depends_on":["make"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 3, "{:?}", summary.outcomes);
    assert_eq!(
        summary.outcomes[1].result.as_ref().unwrap()["value"],
        json!("name=anvil count=7 items=[1,2] whole={\"value\":{\"count\":7,\"items\":[1,2],\"name\":\"anvil\"}}")
    );
    let only = &summary.outcomes[2].result.as_ref().unwrap()["value"];
    assert_eq!(only, &json!("7"));
    assert!(only.is_string(), "a template always produces a string");
}

#[test]
fn failed_or_denied_referenced_step_skips_the_referencing_step() {
    // Failed: the referenced step cannot read its file, so the
    // referencing write is skipped and never runs on a placeholder.
    let ws = temp_ws("skip-failed");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"id":"read","tool":"read_file","args":{"path":"missing.txt"}},
            {"id":"copy","tool":"write_file","args":{"path":"out.txt","content":{"$from_step":"read","path":"content"}},"depends_on":["read"]}
        ]}"#,
    );
    let summary = runtime.run(&p, Some(&trace));
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
    assert_eq!(summary.outcomes[1].status, StepStatus::SkippedDependency);
    assert_eq!(summary.steps_skipped, 1);
    assert!(summary.outcomes[1].resolved_from.is_empty());
    let detail = summary.outcomes[1].detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("'read'") && detail.contains("failed"),
        "skip should name the referenced step and its status: {detail}"
    );
    assert!(!ws.join("out.txt").exists(), "skipped write must not happen");
    let lines = trace_lines(&trace);
    assert_eq!(lines[1]["status"], "skipped_dependency");
    assert!(lines[1].get("resolved_from").is_none());

    // Denied: the referenced write is not allow-listed, so the
    // referencing read is skipped the same way.
    let ws = temp_ws("skip-denied");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"id":"write","tool":"write_file","args":{"path":"x.txt","content":"x"}},
            {"id":"read","tool":"read_file","args":{"path":{"$from_step":"write","path":"path"}},"depends_on":["write"]}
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
}

#[test]
fn missing_path_fails_without_running_and_skips_dependents() {
    let ws = temp_ws("missing-path");
    std::fs::write(ws.join("a.txt"), "nothing to find\n").unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    // The search completes ok with no matches, so matches.0.path
    // does not exist. The referencing step must fail naming the
    // path, never run with a placeholder, and its dependent skips.
    let p = plan(
        r#"{"steps":[
            {"id":"search","tool":"search_text","args":{"query":"needle"}},
            {"id":"read","tool":"read_file","args":{"path":{"$from_step":"search","path":"matches.0.path"}},"depends_on":["search"]},
            {"id":"copy","tool":"write_file","args":{"path":"out.txt","content":{"$from_step":"read","path":"content"}},"depends_on":["read"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[1].status, StepStatus::Failed);
    assert_eq!(summary.outcomes[1].latency_ms, 0.0, "the step never ran");
    let detail = summary.outcomes[1].detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("matches.0.path") && detail.contains("'search'"),
        "failure should name the path and the step: {detail}"
    );
    assert_eq!(summary.outcomes[2].status, StepStatus::SkippedDependency);
    assert!(!ws.join("out.txt").exists());
}

#[test]
fn reference_validation_errors_are_clear() {
    // Unknown id, both spellings.
    for json in [
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"read_file","args":{"path":{"$from_step":"nope","path":"x"}},"depends_on":["a"]}
        ]}"#,
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"write_file","args":{"path":"x","content":"{{steps.nope.output}}"},"depends_on":["a"]}
        ]}"#,
    ] {
        let err = Plan::from_str(json).err().expect("unknown reference must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("nope") && msg.contains("step 1"), "{msg}");
    }
    // Self-reference.
    let err = Plan::from_str(
        r#"{"steps":[{"id":"a","tool":"read_file","args":{"path":{"$from_step":"a","path":"path"}},"depends_on":["a"]}]}"#,
    )
    .err()
    .expect("self-reference must be rejected");
    assert!(err.to_string().contains("its own output"), "{err}");
    // Forward reference: the referenced step appears later, even
    // with a dependency edge (a bare depends_on may point forward;
    // a reference may not).
    let err = Plan::from_str(
        r#"{"steps":[
            {"id":"b","tool":"read_file","args":{"path":{"$from_step":"a","path":"path"}},"depends_on":["a"]},
            {"id":"a","tool":"write_file","args":{"path":"x.txt","content":"x"}}
        ]}"#,
    )
    .err()
    .expect("forward reference must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("'a'") && msg.contains("later"), "{msg}");
    // No dependency edge at all.
    let err = Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"write_file","args":{"path":"x.txt","content":"x"}},
            {"id":"b","tool":"read_file","args":{"path":{"$from_step":"a","path":"path"}}}
        ]}"#,
    )
    .err()
    .expect("reference without depends_on must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("depends_on") && msg.contains("'a'"), "{msg}");
    // A transitive dependency is not enough: c depends on b, b on
    // a, but c referencing a needs its own direct edge to a.
    let err = Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"write_file","args":{"path":"x.txt","content":"x"}},
            {"id":"b","tool":"read_file","args":{"path":"x.txt"},"depends_on":["a"]},
            {"id":"c","tool":"write_file","args":{"path":"y.txt","content":"{{steps.a.output.path}}"},"depends_on":["b"]}
        ]}"#,
    )
    .err()
    .expect("transitive-only reference must be rejected");
    assert!(err.to_string().contains("depends_on"), "{err}");
    // The same plan with the direct edge added loads fine.
    assert!(Plan::from_str(
        r#"{"steps":[
            {"id":"a","tool":"write_file","args":{"path":"x.txt","content":"x"}},
            {"id":"b","tool":"read_file","args":{"path":"x.txt"},"depends_on":["a"]},
            {"id":"c","tool":"write_file","args":{"path":"y.txt","content":"{{steps.a.output.path}}"},"depends_on":["b","a"]}
        ]}"#
    )
    .is_ok());
}

#[test]
fn malformed_references_are_rejected_at_load() {
    for (json, why) in [
        // Extra key in the reference object.
        (r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"read_file","args":{"path":{"$from_step":"a","path":"x","extra":1}},"depends_on":["a"]}
        ]}"#, "extra key"),
        // $from_step not a string.
        (r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"read_file","args":{"path":{"$from_step":3}},"depends_on":["a"]}
        ]}"#, "non-string id"),
        // Empty path and empty path segment.
        (r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"read_file","args":{"path":{"$from_step":"a","path":""}},"depends_on":["a"]}
        ]}"#, "empty path"),
        (r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"read_file","args":{"path":{"$from_step":"a","path":"x..y"}},"depends_on":["a"]}
        ]}"#, "empty segment"),
        // Template that is not an output reference.
        (r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"write_file","args":{"path":"x","content":"{{a.output}}"},"depends_on":["a"]}
        ]}"#, "bad template"),
        // Unclosed template.
        (r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"b","tool":"write_file","args":{"path":"x","content":"{{steps.a.output"},"depends_on":["a"]}
        ]}"#, "unclosed template"),
    ] {
        let err = Plan::from_str(json)
            .err()
            .unwrap_or_else(|| panic!("malformed reference ({why}) must be rejected"));
        assert!(
            err.to_string().contains("step 1"),
            "{why}: error should name the step: {err}"
        );
    }
}

#[test]
fn substituted_path_still_faces_the_sandbox() {
    let ws = temp_ws("sandbox");
    // The escape path arrives through a reference: a search match
    // whose text is a traversal. Substitution must not smuggle it
    // past the sandbox; the read is denied exactly as a literal
    // traversal would be.
    std::fs::write(ws.join("pointer.txt"), "../outside.txt\n").unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"id":"search","tool":"search_text","args":{"query":"outside"}},
            {"id":"read","tool":"read_file","args":{"path":{"$from_step":"search","path":"matches.0.text"}},"depends_on":["search"]},
            {"id":"write","tool":"write_file","args":{"path":"{{steps.search.output.matches.0.text}}","content":"escaped"},"depends_on":["search"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[1].status, StepStatus::Denied);
    assert_eq!(summary.outcomes[1].resolved_from, vec!["search"]);
    assert!(
        summary.outcomes[1]
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("traversal"),
        "sandbox should name the traversal: {:?}",
        summary.outcomes[1].detail
    );
    assert_eq!(summary.outcomes[2].status, StepStatus::Denied);
    assert!(
        !ws.parent().unwrap().join("outside.txt").exists(),
        "referenced escape path must not create a file outside the workspace"
    );
}

#[test]
fn policy_gate_still_applies_to_referencing_steps() {
    let ws = temp_ws("policy");
    std::fs::write(ws.join("in.txt"), "content\n").unwrap();
    // Default policy does not allow write_file. The reference
    // resolves, but the gate denies the step before it runs.
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"id":"read","tool":"read_file","args":{"path":"in.txt"}},
            {"id":"copy","tool":"write_file","args":{"path":"out.txt","content":{"$from_step":"read","path":"content"}},"depends_on":["read"]}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[1].status, StepStatus::Denied);
    assert_eq!(summary.outcomes[1].resolved_from, vec!["read"]);
    assert!(!ws.join("out.txt").exists(), "denied write must not happen");
}

#[test]
fn cli_runs_the_refs_example() {
    let ws = temp_ws("cli-refs");
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let trace = ws.join("trace.jsonl");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run"])
        .arg(manifest.join("examples/refs-plan.json"))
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
        "refs example should succeed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("4 steps, 4 ok"), "unexpected summary:\n{stdout}");
    assert_eq!(
        std::fs::read_to_string(ws.join("notes/summary.txt")).unwrap(),
        "matches: 1\nfirst hit content:\nanvil passes results between steps\nthe summary is built from earlier outputs\n"
    );
    let lines = trace_lines(&trace);
    assert_eq!(lines[2]["resolved_from"], json!(["search-input"]));
    assert_eq!(lines[3]["resolved_from"], json!(["search-input", "read-hit"]));
    // The report names the fed steps.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["report"])
        .arg(&trace)
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&out.stdout);
    assert!(
        report.contains("steps fed by earlier outputs:")
            && report.contains("resolved_from search-input, read-hit"),
        "report should name fed steps:\n{report}"
    );
}
