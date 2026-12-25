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
    "anvil - a fast, safe agent runtime in Rust\n\nUSAGE:\n  anvil run <plan.json> --workspace <DIR> [--policy <policy.json>] [--trace <trace.jsonl>] [--stream]\n  anvil validate <plan.json> [--workspace <DIR>] [--policy <policy.json>] [--json]\n  anvil report <trace.jsonl>\n  anvil tools\n\n  --stream  print each step's trace JSON line to stdout as the step\n            completes (completion order), in addition to the trace file\n  validate  dry run: check a plan against the policy without executing\n            any step or creating any file; exit 1 on errors, 0 on\n            warnings only (--json prints the report as JSON)\n"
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

fn report_cmd(args: &[String]) -> ExitCode {
    let path = match args.first() {
        Some(p) => PathBuf::from(p),
        None => {
            eprintln!("missing trace file\n{usage}", usage = usage());
            return ExitCode::from(2);
        }
    };
    match report::summarize_file(&path, 5) {
        Ok(rep) => {
            print!("{}", report::render(&rep, &path.display().to_string()));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("cannot read trace {}: {e}", path.display());
            ExitCode::from(2)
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

    let summary = if stream {
        let stdout = std::io::stdout();
        let mut sink = |record: &anvil::trace::TraceRecord| {
            let mut lock = stdout.lock();
            let _ = writeln!(lock, "{}", record.to_json_line());
            let _ = lock.flush();
        };
        runtime.run_with_sink(&plan, trace_path.as_deref(), Some(&mut sink))
    } else {
        runtime.run(&plan, trace_path.as_deref())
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
        println!(
            "step {} {:<14} {:<12} {:>8.2} ms{}{}",
            outcome.step,
            outcome.tool,
            outcome.status.as_str(),
            outcome.latency_ms,
            outcome
                .detail
                .as_ref()
                .map(|d| format!("  ({d})"))
                .unwrap_or_default(),
            attempts
        );
    }
    // The skipped and retried counts appear only when a plan
    // actually skipped or retried steps, so output for other
    // plans is unchanged.
    let skipped = if summary.steps_skipped > 0 {
        format!(", {} skipped", summary.steps_skipped)
    } else {
        String::new()
    };
    let retried = if summary.steps_retried > 0 {
        format!(", {} retried", summary.steps_retried)
    } else {
        String::new()
    };
    println!(
        "\n{}: {} steps, {} ok, {} denied, {} failed, {} timeout{}{}, {:.2} ms total",
        summary.run_id,
        summary.steps_total,
        summary.steps_ok,
        summary.steps_denied,
        summary.steps_failed,
        summary.steps_timeout,
        skipped,
        retried,
        summary.total_latency_ms
    );
    if summary.steps_failed > 0 || summary.steps_timeout > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
