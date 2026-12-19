use anvil::plan::{Plan, PlanError};
use anvil::policy::Policy;
use anvil::report;
use anvil::runtime::{Runtime, StepStatus};
use anvil::tools::builtin_tools;
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test2-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(json: &str) -> Plan {
    Plan::from_str(json).unwrap()
}

fn run_search(ws: &PathBuf, args_json: &str) -> serde_json::Value {
    let runtime = Runtime::new(builtin_tools(), ws, Policy::default()).unwrap();
    let p = plan(&format!(
        r#"{{"steps":[{{"tool":"search_text","args":{args_json}}}]}}"#
    ));
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok, "search failed: {:?}", summary.outcomes[0].detail);
    summary.outcomes[0].result.clone().unwrap()
}

#[test]
fn search_text_finds_paths_and_line_numbers() {
    let ws = temp_ws("search-basic");
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::write(ws.join("notes/a.txt"), "first line\nneedle here\nthird\nneedle again\n").unwrap();
    std::fs::write(ws.join("b.txt"), "nothing\n").unwrap();
    let result = run_search(&ws, r#"{"query":"needle"}"#);
    assert_eq!(result["total_matches"], 2);
    assert_eq!(result["returned"], 2);
    assert_eq!(result["truncated"], false);
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches[0]["path"], "notes/a.txt");
    assert_eq!(matches[0]["line"], 2);
    assert_eq!(matches[1]["line"], 4);
    assert_eq!(result["files_scanned"], 2);
}

#[test]
fn search_text_case_insensitive() {
    let ws = temp_ws("search-ci");
    std::fs::write(ws.join("a.txt"), "Anvil ANVIL anvil\n").unwrap();
    let sensitive = run_search(&ws, r#"{"query":"anvil"}"#);
    assert_eq!(sensitive["total_matches"], 1);
    let insensitive = run_search(&ws, r#"{"query":"anvil","case_insensitive":true}"#);
    assert_eq!(insensitive["total_matches"], 1);
    // One line, three hits: counted once per line by design.
    std::fs::write(ws.join("b.txt"), "ANVIL\nAnvil\n").unwrap();
    let insensitive2 = run_search(&ws, r#"{"query":"anvil","case_insensitive":true}"#);
    assert_eq!(insensitive2["total_matches"], 3);
}

#[test]
fn search_text_confinement() {
    let ws = temp_ws("search-confine");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let p = plan(r#"{"steps":[{"tool":"search_text","args":{"query":"x","path":"../outside"}}]}"#);
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied);
    // A symlinked file pointing outside the workspace is skipped, not read.
    let outside = std::env::temp_dir().join(format!("anvil-outside-{}.txt", std::process::id()));
    std::fs::write(&outside, "secret needle\n").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, ws.join("link.txt")).unwrap();
        let result = run_search(&ws, r#"{"query":"secret needle"}"#);
        assert_eq!(result["total_matches"], 0);
        assert_eq!(result["files_skipped_symlink_escape"], 1);
    }
    let _ = std::fs::remove_file(&outside);
}

#[test]
fn search_text_caps_and_skips() {
    let ws = temp_ws("search-caps");
    // Five matching lines, ask for two.
    std::fs::write(ws.join("many.txt"), "hit\nhit\nhit\nhit\nhit\n").unwrap();
    // Binary file with a NUL byte: skipped and counted.
    std::fs::write(ws.join("bin.dat"), [0u8, 1, 2, b'h', b'i', b't']).unwrap();
    // File over the 1 MiB cap: skipped and counted.
    std::fs::write(ws.join("big.txt"), "hit\n".repeat(300_000)).unwrap();
    let result = run_search(&ws, r#"{"query":"hit","max_results":2}"#);
    assert_eq!(result["total_matches"], 5);
    assert_eq!(result["returned"], 2);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["files_skipped_binary"], 1);
    assert_eq!(result["files_skipped_too_large"], 1);
    assert_eq!(result["max_file_bytes"], 1_048_576);
}

#[test]
fn search_text_empty_query_rejected() {
    let ws = temp_ws("search-empty");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let p = plan(r#"{"steps":[{"tool":"search_text","args":{"query":""}}]}"#);
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
}

#[test]
fn per_step_timeout_status_and_trace() {
    let ws = temp_ws("step-timeout");
    let trace = ws.join("trace.jsonl");
    // Policy allows 5 s; the step tightens to 200 ms.
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"sleep 5"},"timeout_ms":200},
            {"tool":"run_command","args":{"command":"echo quick"},"timeout_ms":2000}
        ]}"#,
    );
    let started = std::time::Instant::now();
    let summary = runtime.run(&p, Some(&trace));
    assert_eq!(summary.outcomes[0].status, StepStatus::Timeout);
    assert_eq!(summary.outcomes[1].status, StepStatus::Ok);
    assert_eq!(summary.steps_timeout, 1);
    assert!(started.elapsed().as_secs() < 3, "step timeout must cut the sleep short");
    let text = std::fs::read_to_string(&trace).unwrap();
    let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["status"], "timeout");
}

#[test]
fn step_timeout_cannot_exceed_policy_ceiling() {
    let ws = temp_ws("step-timeout-ceiling");
    let mut policy = Policy::permissive();
    policy.command_timeout_ms = 200;
    let runtime = Runtime::new(builtin_tools(), &ws, policy).unwrap();
    // Step asks for 10 s; policy ceiling of 200 ms still wins.
    let p = plan(
        r#"{"steps":[{"tool":"run_command","args":{"command":"sleep 5"},"timeout_ms":10000}]}"#,
    );
    let started = std::time::Instant::now();
    let summary = runtime.run(&p, None);
    assert_eq!(summary.outcomes[0].status, StepStatus::Timeout);
    assert!(started.elapsed().as_secs() < 3);
}

#[test]
fn plan_rejects_zero_timeout() {
    assert!(matches!(
        Plan::from_str(r#"{"steps":[{"tool":"read_file","args":{},"timeout_ms":0}]}"#),
        Err(PlanError::InvalidTimeout(0))
    ));
    assert!(Plan::from_str(r#"{"steps":[{"tool":"read_file","args":{},"timeout_ms":250}]}"#).is_ok());
}

#[test]
fn report_summarizes_trace() {
    let trace = "\
{\"run_id\":\"run-1\",\"step\":0,\"tool\":\"write_file\",\"permission\":\"write\",\"args_hash\":\"aa\",\"status\":\"ok\",\"latency_ms\":1.0}
{\"run_id\":\"run-1\",\"step\":1,\"tool\":\"read_file\",\"permission\":\"read_only\",\"args_hash\":\"bb\",\"status\":\"ok\",\"latency_ms\":3.0}
{\"run_id\":\"run-1\",\"step\":2,\"tool\":\"read_file\",\"permission\":\"read_only\",\"args_hash\":\"cc\",\"status\":\"denied\",\"latency_ms\":0.0,\"detail\":\"path traversal rejected: ../x\"}
{\"run_id\":\"run-1\",\"step\":3,\"tool\":\"run_command\",\"permission\":\"exec\",\"args_hash\":\"dd\",\"status\":\"timeout\",\"latency_ms\":200.0,\"detail\":\"timed out after 200 ms\"}
{\"run_id\":\"run-1\",\"step\":4,\"tool\":\"read_file\",\"permission\":\"read_only\",\"args_hash\":\"ee\",\"status\":\"ok\",\"latency_ms\":5.0}
not json
";
    let rep = report::summarize(trace, 2);
    assert_eq!(rep.total_steps, 5);
    assert_eq!(rep.malformed_lines, vec![6]);
    assert_eq!(rep.by_status["ok"], 3);
    assert_eq!(rep.by_status["denied"], 1);
    assert_eq!(rep.by_status["timeout"], 1);
    let read = &rep.by_tool["read_file"];
    assert_eq!(read.count, 3);
    assert_eq!(read.p50_ms, 3.0);
    assert_eq!(read.max_ms, 5.0);
    assert_eq!(rep.slowest.len(), 2);
    assert_eq!(rep.slowest[0].tool, "run_command");
    assert_eq!(rep.denied.len(), 1);
    assert!(rep.denied[0].detail.as_ref().unwrap().contains("traversal"));
    assert_eq!(rep.timed_out.len(), 1);
    let text = report::render(&rep, "trace.jsonl");
    assert!(text.contains("steps by status"));
    assert!(text.contains("per-tool latency"));
    assert!(text.contains("denied steps"));
    assert!(text.contains("malformed lines skipped: 1"));
}

#[test]
fn report_on_real_trace_file() {
    let ws = temp_ws("report-real");
    let trace = ws.join("trace.jsonl");
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let p = plan(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"x.txt","content":"needle\n"}},
            {"tool":"search_text","args":{"query":"needle"}},
            {"tool":"read_file","args":{"path":"../escape.txt"}}
        ]}"#,
    );
    runtime.run(&p, Some(&trace));
    let rep = report::summarize_file(&trace, 5).unwrap();
    assert_eq!(rep.total_steps, 3);
    assert_eq!(rep.by_status["ok"], 2);
    assert_eq!(rep.by_status["denied"], 1);
    assert!(rep.by_tool.contains_key("search_text"));
}
