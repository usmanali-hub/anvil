use anvil::checkpoint::CheckpointOptions;
use anvil::plan::Plan;
use anvil::policy::Policy;
use anvil::report;
use anvil::runtime::Runtime;
use anvil::tools::builtin_tools;
use anvil::validate::validate_plan_text;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() -> &'static str {
    "anvil - a fast, safe agent runtime in Rust\n\nUSAGE:\n  anvil run <plan.json> --workspace <DIR> [--policy <policy.json>] [--trace <trace.jsonl>] [--stream] [--checkpoint <ckpt.jsonl>] [--resume <ckpt.jsonl>]\n  anvil validate <plan.json> [--workspace <DIR>] [--policy <policy.json>] [--json]\n  anvil report <trace.jsonl> [--compare <old-trace.jsonl>] [--slowest <N>] [--json]\n  anvil tools\n\n  --stream  print each step's trace JSON line to stdout as the step\n            completes (completion order), in addition to the trace file\n  --checkpoint <file>\n            append a flushed checkpoint record per completed step;\n            truncated first on a fresh run, appended when resuming\n  --resume <file>\n            load a checkpoint first: steps recorded ok are skipped\n            (skipped_checkpoint) and their stored outputs feed\n            dependents; every other step re-runs through the policy\n            gate and sandbox. A missing or foreign checkpoint is an\n            error and nothing executes\n  validate  dry run: check a plan against the policy without executing\n            any step or creating any file; exit 1 on errors, 0 on\n            warnings only (--json prints the report as JSON)\n  report    summarize a trace: per-tool outcomes and latency,\n            slowest steps, retries. --compare diffs it against an\n            older trace (deltas are new minus old); --slowest sets\n            the slowest-steps list length (default 5); --json\n            prints the report or comparison as JSON\n"
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("tools") => {
            let reg = builtin_tools();
            for spec in reg.specs() {
                println!(
                    "{:<14} {:<10} {}",
                    spec.name,
                    spec.permission.as_str(),
                    spec.description
                );
            }
            ExitCode::SUCCESS
        }
        Some("run") => run_cmd(&args[1..]),
        Some("validate") => validate_cmd(&args[1..]),
        Some("report") => report_cmd(&args[1..]),
        _ => {
            eprint!("{usage}", usage = usage());
            ExitCode::from(2)
        }
    }
}

/// Summarize a trace, or compare it against an older trace with
/// `--compare` (the positional trace is the new one; deltas are
/// new minus old). `--slowest N` sizes the slowest-steps list,
/// `--json` prints the report or comparison as JSON. Exit 2 on
/// usage or file errors, as with the other commands; a report
/// itself never fails on trace content — malformed lines are
/// counted in it.
fn report_cmd(args: &[String]) -> ExitCode {
    let mut path: Option<PathBuf> = None;
    let mut compare_path: Option<PathBuf> = None;
    let mut slowest: usize = 5;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--compare" => {
                i += 1;
                match args.get(i) {
                    Some(p) => compare_path = Some(PathBuf::from(p)),
                    None => {
                        eprintln!("--compare needs a trace file\n{usage}", usage = usage());
                        return ExitCode::from(2);
                    }
                }
            }
            "--slowest" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(n) => slowest = n,
                    None => {
                        eprintln!("--slowest needs a count\n{usage}", usage = usage());
                        return ExitCode::from(2);
                    }
                }
            }
            "--json" => {
                json = true;
            }
            other if path.is_none() && !other.starts_with("--") => {
                path = Some(PathBuf::from(other));
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let path = match path {
        Some(p) => p,
        None => {
            eprintln!("missing trace file\n{usage}", usage = usage());
            return ExitCode::from(2);
        }
    };
    let new_report = match report::summarize_file(&path, slowest) {
        Ok(rep) => rep,
        Err(e) => {
            eprintln!("cannot read trace {}: {e}", path.display());
            return ExitCode::from(2);
        }
    };
    match &compare_path {
        None => {
            if json {
                println!("{}", report::render_json(&new_report, &path.display().to_string()));
            } else {
                print!("{}", report::render(&new_report, &path.display().to_string()));
            }
            ExitCode::SUCCESS
        }
        Some(old_path) => {
            let old_report = match report::summarize_file(old_path, slowest) {
                Ok(rep) => rep,
                Err(e) => {
                    eprintln!("cannot read trace {}: {e}", old_path.display());
                    return ExitCode::from(2);
                }
            };
            let cmp = report::compare(&old_report, &new_report);
            if json {
                println!(
                    "{}",
                    report::render_comparison_json(
                        &cmp,
                        &old_path.display().to_string(),
                        &path.display().to_string()
                    )
                );
            } else {
                print!(
                    "{}",
                    report::render_comparison(
                        &cmp,
                        &old_path.display().to_string(),
                        &path.display().to_string()
                    )
                );
            }
            ExitCode::SUCCESS
        }
    }
}

/// Dry run: check a plan against the policy without executing
/// any step or creating any file (the workspace is not created
/// either). Exit 1 when the report has errors, 0 when it has
/// warnings only or is clean, 2 on usage or file errors, as
/// with the other commands.
fn validate_cmd(args: &[String]) -> ExitCode {
    let mut plan_path: Option<PathBuf> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut policy_path: Option<PathBuf> = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" => {
                i += 1;
                workspace = args.get(i).map(PathBuf::from);
            }
            "--policy" => {
                i += 1;
                policy_path = args.get(i).map(PathBuf::from);
            }
            "--json" => {
                json = true;
            }
            other if plan_path.is_none() && !other.starts_with("--") => {
                plan_path = Some(PathBuf::from(other));
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let plan_path = match plan_path {
        Some(p) => p,
        None => {
            eprintln!("missing plan file\n{usage}", usage = usage());
            return ExitCode::from(2);
        }
    };
    // Same default as `run`: the current directory. It exists,
    // so path checks include symlink escapes, and nothing is
    // created either way.
    let workspace = workspace.unwrap_or_else(|| PathBuf::from("."));

    let text = match std::fs::read_to_string(&plan_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("cannot read plan {}: {e}", plan_path.display());
            return ExitCode::from(2);
        }
    };
    let policy = match &policy_path {
        Some(p) => match Policy::from_file(p) {
            Ok(pol) => pol,
            Err(e) => {
                eprintln!("cannot load policy: {e}");
                return ExitCode::from(2);
            }
        },
        None => Policy::default(),
    };

    let report = validate_plan_text(&text, &builtin_tools(), &policy, Some(&workspace));
    if json {
        println!("{}", report.to_json());
    } else {
        print!("{}", report.render(&plan_path.display().to_string()));
    }
    if report.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn run_cmd(args: &[String]) -> ExitCode {
    let mut plan_path: Option<PathBuf> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut policy_path: Option<PathBuf> = None;
    let mut trace_path: Option<PathBuf> = None;
    let mut checkpoint_path: Option<PathBuf> = None;
    let mut resume_path: Option<PathBuf> = None;
    let mut stream = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" => {
                i += 1;
                workspace = args.get(i).map(PathBuf::from);
            }
            "--policy" => {
                i += 1;
                policy_path = args.get(i).map(PathBuf::from);
            }
            "--trace" => {
                i += 1;
                trace_path = args.get(i).map(PathBuf::from);
            }
            "--checkpoint" => {
                i += 1;
                checkpoint_path = args.get(i).map(PathBuf::from);
            }
            "--resume" => {
                i += 1;
                resume_path = args.get(i).map(PathBuf::from);
            }
            "--stream" => {
                stream = true;
            }
            other if plan_path.is_none() && !other.starts_with("--") => {
                plan_path = Some(PathBuf::from(other));
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let plan_path = match plan_path {
        Some(p) => p,
        None => {
            eprintln!("missing plan file\n{usage}", usage = usage());
            return ExitCode::from(2);
        }
    };
    let workspace = workspace.unwrap_or_else(|| PathBuf::from("."));

    let plan = match Plan::from_file(&plan_path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let policy = match &policy_path {
        Some(p) => match Policy::from_file(p) {
            Ok(pol) => pol,
            Err(e) => {
                eprintln!("cannot load policy: {e}");
                return ExitCode::from(2);
            }
        },
        None => Policy::default(),
    };

    let runtime = match Runtime::new(builtin_tools(), &workspace, policy) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot open workspace: {e}");
            return ExitCode::from(2);
        }
    };

    let options = CheckpointOptions {
        checkpoint: checkpoint_path,
        resume: resume_path,
    };
    let summary = if stream {
        let stdout = std::io::stdout();
        let mut sink = |record: &anvil::trace::TraceRecord| {
            let mut lock = stdout.lock();
            let _ = writeln!(lock, "{}", record.to_json_line());
            let _ = lock.flush();
        };
        runtime.run_with_options(&plan, trace_path.as_deref(), Some(&mut sink), &options)
    } else {
        runtime.run_with_options(&plan, trace_path.as_deref(), None, &options)
    };
    // A resume checkpoint that cannot be loaded or validated
    // against the plan fails before anything executes.
    let summary = match summary {
        Ok(summary) => summary,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    for outcome in &summary.outcomes {
        // The attempt count appears only on a step that took
        // more than one attempt, so output for other plans is
        // unchanged.
        let attempts = if outcome.attempts.len() > 1 {
            format!("  ({} attempts)", outcome.attempts.len())
        } else {
            String::new()
        };
        // Likewise the truncation note: only a step whose
        // stored output was cut to fit the cap carries it,
        // with both sizes so the cut is never silent.
        let truncated = if outcome.output_truncated == Some(true) {
            format!(
                "  (output truncated: {} -> {} bytes)",
                outcome.output_original_bytes.unwrap_or(0),
                outcome.output_stored_bytes.unwrap_or(0)
            )
        } else {
            String::new()
        };
        println!(
            "step {} {:<14} {:<12} {:>8.2} ms{}{}{}",
            outcome.step,
            outcome.tool,
            outcome.status.as_str(),
            outcome.latency_ms,
            outcome
                .detail
                .as_ref()
                .map(|d| format!("  ({d})"))
                .unwrap_or_default(),
            attempts,
            truncated
        );
    }
    // The skipped, budget-skipped, checkpoint-skipped,
    // condition-skipped, expectation-failed, retried, and
    // truncated counts appear only when a plan actually
    // skipped, budget-skipped, checkpoint-skipped,
    // condition-skipped, expectation-failed, retried, or
    // truncated steps, so output for other plans is
    // unchanged.
    let skipped = if summary.steps_skipped > 0 {
        format!(", {} skipped", summary.steps_skipped)
    } else {
        String::new()
    };
    let checkpoint_skipped = if summary.steps_checkpoint_skipped > 0 {
        format!(", {} checkpoint-skipped", summary.steps_checkpoint_skipped)
    } else {
        String::new()
    };
    let budget_skipped = if summary.steps_budget_skipped > 0 {
        format!(", {} budget-skipped", summary.steps_budget_skipped)
    } else {
        String::new()
    };
    let condition_skipped = if summary.steps_condition_skipped > 0 {
        format!(", {} condition-skipped", summary.steps_condition_skipped)
    } else {
        String::new()
    };
    let expectation_failed = if summary.steps_expectation_failed > 0 {
        format!(", {} expectation-failed", summary.steps_expectation_failed)
    } else {
        String::new()
    };
    let retried = if summary.steps_retried > 0 {
        format!(", {} retried", summary.steps_retried)
    } else {
        String::new()
    };
    let truncated = if summary.steps_truncated > 0 {
        format!(", {} truncated", summary.steps_truncated)
    } else {
        String::new()
    };
    println!(
        "\n{}: {} steps, {} ok, {} denied, {} failed, {} timeout{}{}{}{}{}{}{}, {:.2} ms total",
        summary.run_id,
        summary.steps_total,
        summary.steps_ok,
        summary.steps_denied,
        summary.steps_failed,
        summary.steps_timeout,
        skipped,
        budget_skipped,
        checkpoint_skipped,
        condition_skipped,
        expectation_failed,
        retried,
        truncated,
        summary.total_latency_ms
    );
    // A budget-skipped step means the plan did not finish:
    // exit nonzero so a caller gating on the exit code does
    // not read a cut-short run as success. (A dependency skip
    // already implies a failed, denied, or timed-out step
    // upstream of it.)
    // A checkpoint write failure means the run finished but
    // its checkpoint may be missing records: say so and exit
    // nonzero, so a caller does not resume from it trusting
    // it is complete.
    if let Some(error) = &summary.checkpoint_error {
        eprintln!("checkpoint write failed: {error}");
    }
    // An expectation-failed step likewise: the tool ran,
    // but the plan's declared assertion on its output did
    // not hold, even when a fallback recovered the plan.
    if summary.steps_failed > 0
        || summary.steps_expectation_failed > 0
        || summary.steps_timeout > 0
        || summary.steps_budget_skipped > 0
        || summary.checkpoint_error.is_some()
    {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
