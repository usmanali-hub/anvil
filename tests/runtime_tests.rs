use anvil::plan::{Plan, PlanError};
use anvil::policy::Policy;
use anvil::runtime::{Runtime, StepStatus};
use anvil::sandbox::Sandbox;
use anvil::tools::builtin_tools;
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(json: &str) -> Plan {
    Plan::from_str(json).unwrap()
}

#[test]
fn write_denied_without_policy_allow() {
    let ws = temp_ws("deny");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let p = plan(r#"{"steps":[{"tool":"write_file","args":{"path":"a.txt","content":"hi"}}]}"#);
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_denied, 1);
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied);
    assert!(!ws.join("a.txt").exists(), "denied write must not create the file");
}

#[test]
fn write_allowed_with_policy_allow() {
    let ws = temp_ws("allow");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"sub/a.txt","content":"hello"}},
            {"tool":"read_file","args":{"path":"sub/a.txt"}}
        ]}"#,
    );
    let summary = runtime.run(&p, None);
    assert_eq!(summary.steps_ok, 2);
    let read = summary.outcomes[1].result.as_ref().unwrap();
    assert_eq!(read["content"], "hello");
}

#[test]
fn path_traversal_rejected() {
    let ws = temp_ws("traversal");
    let sandbox = Sandbox::new(&ws).unwrap();
    assert!(sandbox.resolve("../escape.txt").is_err());
    assert!(sandbox.resolve("a/../../escape.txt").is_err());
    assert!(sandbox.resolve("/etc/passwd").is_err());
    assert!(sandbox.resolve("ok/file.txt").is_ok());
}

#[test]
fn traversal_in_plan_is_denied_not_executed() {
    let ws = temp_ws("traversal-plan");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(r#"{"steps":[{"tool":"read_file","args":{"path":"../secret.txt"}}]}"#);
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied);
}

#[test]
fn command_timeout_kills_child() {
    let ws = temp_ws("timeout");
    let mut policy = Policy::permissive();
    policy.command_timeout_ms = 200;
    let runtime = Runtime::new(builtin_tools(), &ws, policy).unwrap();
    let p = plan(r#"{"steps":[{"tool":"run_command","args":{"command":"sleep 5"}}]}"#);
    let started = std::time::Instant::now();
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Timeout);
    assert!(
        summary.outcomes[0].detail.as_ref().unwrap().contains("timed out"),
        "detail should name the timeout"
    );
    assert!(started.elapsed().as_secs() < 3, "timeout must cut the sleep short");
}

#[test]
fn command_output_captured_and_capped() {
    let ws = temp_ws("cap");
    let mut policy = Policy::permissive();
    policy.output_cap_bytes = 16;
    let runtime = Runtime::new(builtin_tools(), &ws, policy).unwrap();
    let p = plan(
        r#"{"steps":[{"tool":"run_command","args":{"command":"printf 'abcdefghijklmnopqrstuvwxyz'"}}]}"#,
    );
    let summary = runtime.run(&p, None);
    let result = summary.outcomes[0].result.as_ref().unwrap();
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["stdout"], "abcdefghijklmnop");
    assert_eq!(result["stdout_truncated"], true);
}

#[test]
fn trace_written_as_jsonl() {
    let ws = temp_ws("trace");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"x.txt","content":"1"}},
            {"tool":"read_file","args":{"path":"x.txt"}},
            {"tool":"nope_tool","args":{}}
        ]}"#,
    );
    let summary = runtime.run(&p, Some(&trace));
    assert_eq!(summary.steps_total, 3);
    let text = std::fs::read_to_string(&trace).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3);
    let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(first["tool"], "write_file");
    assert_eq!(first["status"], "ok");
    assert_eq!(first["permission"], "write");
    assert!(first["args_hash"].as_str().unwrap().len() == 16);
    let third: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(third["status"], "unknown_tool");
}

#[test]
fn plan_parse_errors_are_clear() {
    assert!(matches!(Plan::from_str("not json"), Err(PlanError::Parse(_))));
    assert!(matches!(Plan::from_str(r#"{"steps":[]}"#), Err(PlanError::Empty)));
    assert!(matches!(
        Plan::from_str(r#"{"steps":[{"tool":"","args":{}}]}"#),
        Err(PlanError::MissingTool(0))
    ));
    assert!(Plan::from_str(r#"{"steps":[{"tool":"read_file"}]}"#).is_ok());
}

#[test]
fn list_dir_works() {
    let ws = temp_ws("list");
    std::fs::write(ws.join("b.txt"), "b").unwrap();
    std::fs::create_dir(ws.join("adir")).unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let p = plan(r#"{"steps":[{"tool":"list_dir","args":{}}]}"#);
    let summary = runtime.run(&p, None);
    let entries = summary.outcomes[0].result.as_ref().unwrap()["entries"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["name"], "adir");
    assert_eq!(entries[1]["name"], "b.txt");
}
