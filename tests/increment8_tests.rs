//! Increment 8: plan validation / dry run. `validate_plan`
//! (and `anvil validate`) checks a plan against a policy
//! without executing any step: structural errors, unknown
//! tools, steps the policy would deny, workspace-escaping
//! literal paths, and declared retry/backoff/timeout values
//! the policy would clamp (warnings, not errors). The report
//! carries the plan's shape (step count, parallel width and
//! depth, predicted denials) and the CLI exits nonzero on
//! errors, zero on warnings only. Nothing is executed and no
//! file or workspace directory is created.

use anvil::plan::Plan;
use anvil::policy::Policy;
use anvil::tools::builtin_tools;
use anvil::validate::{validate_plan, validate_plan_text, IssueKind, Severity, ValidationReport};
use serde_json::Value;
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test8-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Validate plan JSON text against the built-in tools, with no
/// workspace (lexical path checks only).
fn check(text: &str, policy: &Policy) -> ValidationReport {
    validate_plan_text(text, &builtin_tools(), policy, None)
}

fn kinds(report: &ValidationReport, severity: Severity) -> Vec<IssueKind> {
    report
        .issues
        .iter()
        .filter(|i| i.severity == severity)
        .map(|i| i.kind)
        .collect()
}

fn messages(report: &ValidationReport) -> String {
    report
        .issues
        .iter()
        .map(|i| i.message.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn clean_plan_has_no_issues_and_a_true_summary() {
    let report = check(
        r#"{"name":"clean","steps":[
            {"tool":"write_file","args":{"path":"notes/a.txt","content":"hi\n"}},
            {"tool":"read_file","args":{"path":"notes/a.txt"}},
            {"tool":"run_command","args":{"command":"wc -c notes/a.txt"},"timeout_ms":1000}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(report.is_ok(), "issues: {}", messages(&report));
    assert_eq!(report.error_count, 0);
    assert_eq!(report.warning_count, 0);
    assert_eq!(report.plan_name, "clean");
    assert_eq!(report.step_count, 3);
    assert_eq!(report.scheduling, "sequential");
    assert_eq!(report.parallel_width, 1);
    assert_eq!(report.depth, 3);
    assert_eq!(report.read_only_steps, 1);
    assert_eq!(report.write_steps, 1);
    assert_eq!(report.exec_steps, 1);
    assert_eq!(report.unknown_tool_steps, 0);
    assert_eq!(report.predicted_denials, 0);
    let rendered = report.render("plan.json");
    assert!(rendered.contains("result: OK"), "rendered:\n{rendered}");
    assert!(rendered.contains("nothing was executed"));
}

#[test]
fn validate_executes_nothing_and_creates_no_file() {
    let ws = temp_ws("no-exec");
    // A plan whose steps would create a file and run a command
    // that creates another. After validation, neither exists
    // and the workspace is still empty.
    let report = validate_plan_text(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"created.txt","content":"x"}},
            {"tool":"run_command","args":{"command":"touch also-created.txt"}}
        ]}"#,
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(report.is_ok(), "issues: {}", messages(&report));
    assert!(!ws.join("created.txt").exists());
    assert!(!ws.join("also-created.txt").exists());
    assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 0);
}

#[test]
fn unknown_tool_is_an_error_and_counted() {
    let report = check(
        r#"{"steps":[
            {"tool":"list_dir","args":{"path":"."}},
            {"tool":"http_get","args":{"url":"https://example.com"}}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(!report.is_ok());
    assert_eq!(kinds(&report, Severity::Error), vec![IssueKind::UnknownTool]);
    assert_eq!(report.unknown_tool_steps, 1);
    assert_eq!(report.issues[0].step, Some(1));
    assert!(messages(&report).contains("http_get"));
    // An unknown tool is not a predicted denial: the runtime
    // records it unknown_tool, a different status.
    assert_eq!(report.predicted_denials, 0);
}

#[test]
fn write_and_exec_not_allow_listed_are_predicted_denials() {
    // Default policy allow-lists nothing; read_only still runs.
    let report = check(
        r#"{"steps":[
            {"tool":"read_file","args":{"path":"a.txt"}},
            {"tool":"write_file","args":{"path":"a.txt","content":"x"}},
            {"tool":"run_command","args":{"command":"true"}}
        ]}"#,
        &Policy::default(),
    );
    assert!(!report.is_ok());
    assert_eq!(
        kinds(&report, Severity::Error),
        vec![IssueKind::PolicyDenied, IssueKind::PolicyDenied]
    );
    assert_eq!(report.predicted_denials, 2);
    let text = messages(&report);
    assert!(text.contains("allow_write"), "messages:\n{text}");
    assert!(text.contains("allow_exec"), "messages:\n{text}");
    // The same plan under a permissive policy is clean.
    let allowed = check(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"a.txt","content":"x"}},
            {"tool":"run_command","args":{"command":"true"}}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(allowed.is_ok());
    assert_eq!(allowed.predicted_denials, 0);
}

#[test]
fn workspace_escape_paths_are_errors() {
    let ws = temp_ws("escape");
    let report = validate_plan_text(
        r#"{"steps":[
            {"tool":"read_file","args":{"path":"../outside.txt"}},
            {"tool":"write_file","args":{"path":"notes/../../outside.txt","content":"x"}},
            {"tool":"list_dir","args":{"path":"/etc"}},
            {"tool":"search_text","args":{"query":"x","path":".."}}
        ]}"#,
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(!report.is_ok());
    assert_eq!(report.error_count, 4, "messages:\n{}", messages(&report));
    assert!(kinds(&report, Severity::Error)
        .iter()
        .all(|k| *k == IssueKind::WorkspaceEscape));
    assert_eq!(report.predicted_denials, 4);
    // Nothing was written outside (or inside) the workspace.
    assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 0);
}

#[test]
fn absolute_path_inside_the_workspace_is_fine_outside_is_not() {
    let ws = temp_ws("absolute");
    let inside = ws.join("notes/a.txt");
    let plan = format!(
        r#"{{"steps":[{{"tool":"read_file","args":{{"path":{}}}}}]}}"#,
        serde_json::to_string(&inside.to_string_lossy()).unwrap()
    );
    let report = validate_plan_text(&plan, &builtin_tools(), &Policy::permissive(), Some(&ws));
    assert!(report.is_ok(), "issues: {}", messages(&report));

    // Without a workspace an absolute path cannot be judged:
    // a warning, not an error.
    let report = check(&plan, &Policy::permissive());
    assert!(report.is_ok());
    assert_eq!(
        kinds(&report, Severity::Warning),
        vec![IssueKind::Unverifiable]
    );
}

#[cfg(unix)]
#[test]
fn symlink_escape_is_caught_when_the_workspace_exists() {
    let ws = temp_ws("symlink");
    let outside = temp_ws("symlink-outside");
    std::fs::write(outside.join("secret.txt"), "secret\n").unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("link")).unwrap();
    let report = validate_plan_text(
        r#"{"steps":[{"tool":"read_file","args":{"path":"link/secret.txt"}}]}"#,
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(!report.is_ok());
    assert_eq!(
        kinds(&report, Severity::Error),
        vec![IssueKind::WorkspaceEscape]
    );
    assert!(messages(&report).contains("symlink"));
    assert_eq!(report.predicted_denials, 1);
}

#[test]
fn structural_errors_are_reported_with_the_other_findings() {
    // A dependency cycle is structural; the unknown tool in the
    // same plan is still reported in the same pass, where
    // Plan::from_str would stop at the cycle alone.
    let report = check(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{},"depends_on":["b"]},
            {"id":"b","tool":"nope_tool","args":{},"depends_on":["a"]}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(!report.is_ok());
    let text = messages(&report);
    assert!(text.contains("dependency cycle: a -> b -> a"), "messages:\n{text}");
    assert!(kinds(&report, Severity::Error).contains(&IssueKind::Structural));
    assert!(kinds(&report, Severity::Error).contains(&IssueKind::UnknownTool));
    // An invalid graph has no honest width or depth.
    assert_eq!(report.parallel_width, 0);
    assert_eq!(report.depth, 0);
    assert_eq!(report.effective_parallelism, 0);
}

#[test]
fn duplicate_ids_and_unknown_dependencies_are_structural_errors() {
    let dup = check(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{}},
            {"id":"a","tool":"list_dir","args":{}}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(!dup.is_ok());
    assert!(messages(&dup).contains("duplicate step id 'a'"));

    let unknown = check(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{},"depends_on":["ghost"]}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(!unknown.is_ok());
    assert!(messages(&unknown).contains("unknown step id 'ghost'"));
    assert_eq!(unknown.parallel_width, 0);
    assert_eq!(unknown.depth, 0);
}

#[test]
fn bad_output_references_are_structural_errors() {
    // Reference without the depends_on edge that licenses it.
    let no_edge = check(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{"path":"."}},
            {"id":"b","tool":"list_dir","args":{"path":{"$from_step":"a","path":"path"}}}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(!no_edge.is_ok());
    assert!(messages(&no_edge).contains("does not list 'a' in depends_on"));

    // Reference to a step that does not exist.
    let ghost = check(
        r#"{"steps":[
            {"id":"b","tool":"write_file",
             "args":{"path":"x.txt","content":"{{steps.ghost.output}}"},
             "depends_on":[]}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(!ghost.is_ok());
    assert!(messages(&ghost).contains("unknown step id 'ghost'"));

    // Malformed template.
    let malformed = check(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"x.txt","content":"{{steps.a"}}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(!malformed.is_ok());
    assert!(kinds(&malformed, Severity::Error).contains(&IssueKind::Structural));
}

#[test]
fn malformed_json_is_one_structural_error_with_no_steps() {
    let report = check("{not json", &Policy::permissive());
    assert!(!report.is_ok());
    assert_eq!(report.step_count, 0);
    assert_eq!(report.error_count, 1);
    assert_eq!(report.issues[0].kind, IssueKind::Structural);
    assert!(messages(&report).contains("invalid plan JSON"));
}

#[test]
fn retry_and_backoff_clamps_are_warnings_not_errors() {
    let report = check(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"true"},
             "max_retries":10,"retry_backoff_ms":60000}
        ]}"#,
        &Policy::permissive(),
    );
    // Default caps: 3 retries, 5000 ms backoff. The plan would
    // run with the operator's budget, so this passes.
    assert!(report.is_ok(), "issues: {}", messages(&report));
    assert_eq!(report.error_count, 0);
    assert_eq!(
        kinds(&report, Severity::Warning),
        vec![IssueKind::RetryClamped, IssueKind::BackoffClamped]
    );
    let text = messages(&report);
    assert!(text.contains("max_retries 10"), "messages:\n{text}");
    assert!(text.contains("retry_backoff_ms 60000"), "messages:\n{text}");
}

#[test]
fn later_exponential_delay_hitting_the_cap_is_a_warning() {
    // Base 4000 fits under the 5000 cap, but the second delay
    // would be 8000 uncapped.
    let report = check(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"true"},
             "max_retries":3,"retry_backoff_ms":4000}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(report.is_ok());
    assert_eq!(
        kinds(&report, Severity::Warning),
        vec![IssueKind::BackoffClamped]
    );
    assert!(messages(&report).contains("before retry 2"));
    // A schedule that never reaches the cap warns about nothing.
    let quiet = check(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"true"},
             "max_retries":2,"retry_backoff_ms":100}
        ]}"#,
        &Policy::permissive(),
    );
    assert_eq!(quiet.warning_count, 0);
}

#[test]
fn inert_backoff_and_disabled_retries_are_warnings() {
    let inert = check(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"true"},"retry_backoff_ms":100}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(inert.is_ok());
    assert_eq!(
        kinds(&inert, Severity::Warning),
        vec![IssueKind::InertBackoff]
    );

    let mut policy = Policy::permissive();
    policy.max_retries_cap = 0;
    let disabled = check(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"true"},"max_retries":2}
        ]}"#,
        &policy,
    );
    assert!(disabled.is_ok());
    assert_eq!(
        kinds(&disabled, Severity::Warning),
        vec![IssueKind::RetryClamped]
    );
    assert!(messages(&disabled).contains("disabled by policy"));
}

#[test]
fn timeout_clamp_is_a_warning_with_both_numbers() {
    let report = check(
        r#"{"steps":[
            {"tool":"run_command","args":{"command":"sleep 1"},"timeout_ms":60000},
            {"tool":"run_command","args":{"command":"true"},"timeout_ms":1000}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(report.is_ok());
    assert_eq!(
        kinds(&report, Severity::Warning),
        vec![IssueKind::TimeoutClamped]
    );
    let text = messages(&report);
    assert!(text.contains("timeout_ms 60000"), "messages:\n{text}");
    assert!(text.contains("effective timeout would be 5000 ms"));
    assert_eq!(report.issues[0].step, Some(0));
}

#[test]
fn missing_and_mistyped_arguments_are_errors_extra_ones_warn() {
    let report = check(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"a.txt"}},
            {"tool":"read_file","args":{"path":42}},
            {"tool":"search_text","args":{"query":"x","mx_results":5}},
            {"tool":"list_dir","args":{"path":42}}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(!report.is_ok());
    // Missing content, mistyped required path: errors. The
    // typo'd optional argument and the mistyped optional path
    // (ignored, default used): warnings.
    assert_eq!(report.error_count, 2, "messages:\n{}", messages(&report));
    assert_eq!(report.warning_count, 2, "messages:\n{}", messages(&report));
    let text = messages(&report);
    assert!(text.contains("missing required argument 'content'"), "messages:\n{text}");
    assert!(text.contains("'mx_results' is not taken by search_text"));
}

#[test]
fn dependency_diamond_width_depth_and_pool_cap() {
    let mut policy = Policy::permissive();
    policy.max_workers = 1;
    let report = check(
        r#"{"steps":[
            {"id":"root","tool":"list_dir","args":{}},
            {"id":"left","tool":"list_dir","args":{},"depends_on":["root"]},
            {"id":"right","tool":"list_dir","args":{},"depends_on":["root"]},
            {"id":"join","tool":"list_dir","args":{},"depends_on":["left","right"]}
        ]}"#,
        &policy,
    );
    assert!(report.is_ok(), "issues: {}", messages(&report));
    assert_eq!(report.scheduling, "dependency");
    assert_eq!(report.parallel_width, 2);
    assert_eq!(report.depth, 3);
    // The pool caps the width the plan could use.
    assert_eq!(report.effective_parallelism, 1);
}

#[test]
fn parallel_group_width_and_depth_count_batches() {
    let report = check(
        r#"{"steps":[
            {"tool":"list_dir","args":{},"group":"setup"},
            {"tool":"list_dir","args":{},"group":"setup"},
            {"tool":"list_dir","args":{},"group":"setup"},
            {"tool":"read_file","args":{"path":"a.txt"}},
            {"tool":"list_dir","args":{},"group":"inspect"},
            {"tool":"list_dir","args":{},"group":"inspect"}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(report.is_ok(), "issues: {}", messages(&report));
    assert_eq!(report.scheduling, "parallel_groups");
    assert_eq!(report.parallel_width, 3);
    // Three batches: setup, the barrier read, inspect.
    assert_eq!(report.depth, 3);
    assert_eq!(report.effective_parallelism, 3);
}

#[test]
fn referenced_path_is_unverifiable_not_an_escape() {
    // The read step's path comes from the search output. It
    // cannot be checked statically, and must not be reported
    // as an escape or a bad argument; the runtime sandbox
    // checks the substituted value.
    let report = check(
        r#"{"steps":[
            {"id":"search","tool":"search_text","args":{"query":"x"}},
            {"id":"read","tool":"read_file",
             "args":{"path":{"$from_step":"search","path":"matches.0.path"}},
             "depends_on":["search"]}
        ]}"#,
        &Policy::permissive(),
    );
    assert!(report.is_ok(), "issues: {}", messages(&report));
    assert_eq!(
        kinds(&report, Severity::Warning),
        vec![IssueKind::Unverifiable]
    );
    assert!(messages(&report).contains("from step(s) search"));
    assert_eq!(report.predicted_denials, 0);
}

#[test]
fn ineffective_allow_list_and_zero_pool_are_reported() {
    let mut policy = Policy::permissive();
    policy.allow_write.insert("no_such_tool".to_string());
    policy.allow_exec.insert("read_file".to_string());
    policy.max_workers = 0;
    let report = check(
        r#"{"steps":[{"tool":"list_dir","args":{}}]}"#,
        &policy,
    );
    assert!(!report.is_ok());
    assert!(kinds(&report, Severity::Error).contains(&IssueKind::Policy));
    assert_eq!(
        kinds(&report, Severity::Warning),
        vec![
            IssueKind::IneffectiveAllowList,
            IssueKind::IneffectiveAllowList
        ]
    );
    let text = messages(&report);
    assert!(text.contains("max_workers"), "messages:\n{text}");
    assert!(text.contains("no_such_tool"));
    assert!(text.contains("read_file"));
}

#[test]
fn predicted_denial_counts_a_step_once_when_denied_two_ways() {
    // Not allow-listed AND escaping: the runtime would deny it
    // once, at the gate, so the prediction counts it once
    // while both findings are named.
    let report = check(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"../outside.txt","content":"x"}}
        ]}"#,
        &Policy::default(),
    );
    assert_eq!(report.error_count, 2, "messages:\n{}", messages(&report));
    assert_eq!(report.predicted_denials, 1);
}

#[test]
fn validate_plan_on_a_programmatic_plan_rechecks_structure() {
    // A plan built by deserializing directly, skipping
    // Plan::from_str validation, is still structurally checked.
    let plan: Plan = serde_json::from_str(
        r#"{"steps":[
            {"id":"a","tool":"list_dir","args":{},"depends_on":["a"]}
        ]}"#,
    )
    .unwrap();
    let report = validate_plan(&plan, &builtin_tools(), &Policy::permissive(), None);
    assert!(!report.is_ok());
    assert!(messages(&report).contains("dependency cycle: a -> a"));
}

#[test]
fn missing_workspace_is_a_warning_and_is_not_created() {
    let parent = temp_ws("missing-ws-parent");
    let ws = parent.join("not-created");
    let report = validate_plan_text(
        r#"{"steps":[
            {"tool":"write_file","args":{"path":"a.txt","content":"x"}}
        ]}"#,
        &builtin_tools(),
        &Policy::permissive(),
        Some(&ws),
    );
    assert!(report.is_ok(), "issues: {}", messages(&report));
    assert_eq!(
        kinds(&report, Severity::Warning),
        vec![IssueKind::Unverifiable]
    );
    assert!(messages(&report).contains("did not create it"));
    assert!(!ws.exists());
}

#[test]
fn cli_validate_exit_codes_json_and_no_creation() {
    let ws = temp_ws("cli");
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // The shipped example under the shipped policy: clamps
    // only, so exit 0, and the workspace it names is not
    // created, let alone the file the plan would write.
    let missing_ws = ws.join("validate-ws");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["validate"])
        .arg(manifest.join("examples/validate-plan.json"))
        .args(["--workspace"])
        .arg(&missing_ws)
        .args(["--policy"])
        .arg(manifest.join("examples/policy.json"))
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "warnings-only validate should exit 0:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("result: OK"), "output:\n{stdout}");
    assert!(stdout.contains("timeout_clamped"), "output:\n{stdout}");
    assert!(stdout.contains("nothing was executed"), "output:\n{stdout}");
    assert!(!missing_ws.exists());

    // The demo plan contains a deliberate traversal: exit 1,
    // with the escape named, in JSON form.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["validate"])
        .arg(manifest.join("examples/plan.json"))
        .args(["--workspace"])
        .arg(&ws)
        .args(["--policy"])
        .arg(manifest.join("examples/policy.json"))
        .args(["--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["step_count"], 8);
    assert_eq!(parsed["predicted_denials"], 1);
    assert_eq!(parsed["error_count"], 1);
    assert_eq!(parsed["issues"][0]["kind"], "workspace_escape");
    assert_eq!(parsed["issues"][0]["severity"], "error");
    // Validating the demo plan created none of its files.
    assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 0);

    // A missing plan file is a usage/file error: exit 2.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["validate", "no-such-plan.json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}
