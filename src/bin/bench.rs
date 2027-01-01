//! Benchmarks.
//!
//! 1. Tool-call overhead: end-to-end step latency through the full
//!    runtime path (registry lookup, policy gate, sandbox resolve,
//!    tool execution, trace record construction) for read_file and
//!    list_dir.
//! 2. search_text over a generated file tree, against a `grep -r`
//!    baseline on the same tree (same needle, same files), when grep
//!    is available.
//! 3. Parallel groups: the same steps run sequentially (no group)
//!    against one parallel group, median of 3 wall-clock runs each.
//!    A wait-bound workload (eight `sleep 0.2` commands) and a
//!    read-heavy one (eight `search_text` calls over the generated
//!    tree). The pool is set to the batch width here, so this
//!    measures unbounded groups, as before the pool existed.
//! 4. Bounded worker pool: sixteen `sleep 0.2` steps run
//!    sequentially, in one group under `max_workers: 4`, and in one
//!    group with the pool at batch width (effectively unbounded),
//!    median of 3 wall-clock runs each.
//! 5. Dependency scheduling: a diamond DAG (one root, eight parallel
//!    `sleep 0.2` steps depending on it, one join depending on all
//!    eight) against the same steps forced into a sequential chain
//!    of dependencies, and against the increment-4 flat form (the
//!    eight sleeps in one group; a flat group cannot express the
//!    root/join ordering, and both are instant `true` commands, so
//!    the eight sleeps are the comparable work). The DAG runs under
//!    the default pool of 4 and a pool of 8; median of 3 each.
//! 6. Result passing: a three-stage pipeline (search, read the top
//!    hit by referenced path, write a summary embedding the read
//!    content) as one plan with output references, against the
//!    baseline of three separate plans with the caller copying
//!    values between them by hand (plan parsing included both
//!    ways: one parse against three), and against the same
//!    dependency plan with literal args, which separates the
//!    scheduler's cost from the substitution's. Plus the substitution
//!    overhead isolated: a 200-step dependency chain of list_dir
//!    steps taking their path argument by reference, against the
//!    same chain with literal args. Median and range over repeated
//!    runs, the two sides interleaved so machine drift hits both.
//! 7. Retries: the machinery's overhead when nothing fails (1000
//!    sequential list_dir steps succeeding on the first attempt,
//!    with `max_retries` configured against the same plan without
//!    it), and a flaky command that fails twice then succeeds,
//!    recovered by retries against the same step with no retries
//!    configured, which simply fails. Median and range over
//!    interleaved runs.
//! 8. Validation: dry-running a generated 500-step dependency
//!    plan (50 layers of 10, clamp warnings on the exec steps)
//!    against the baselines of parsing the same plan text
//!    alone and actually running the same plan. The dry-run
//!    rows are per-call means over batches of calls, wall and
//!    process CPU; the run row is single executions.
//! 9. Report: summarizing a generated 10,000-step trace (mixed
//!    tools, statuses, and retried steps) and rendering it,
//!    rendering it as JSON, and comparing two such traces,
//!    per-call means over batches, wall and process CPU. The
//!    baseline a caller would otherwise write — a Python script
//!    aggregating the same trace file — is measured outside
//!    this binary and quoted in the README.
//! 10. Output cap: holding a 10 MiB tool output to the default
//!    `max_output_bytes` cap against the no-cap (`0`) baseline,
//!    per-call means over interleaved batches, wall and
//!    process CPU. Both sides clone the input and measure it
//!    (the trace records sizes either way), so the difference
//!    is the truncation work itself.
//! 11. Run budget: eight sequential `sleep 0.2` steps with no
//!    budget against the same plan under `max_run_ms: 500`
//!    and under `max_tool_calls: 3` (both cut the plan after
//!    three sleeps; the wall-clock row also shows the
//!    in-flight step finishing past the budget, because the
//!    budget bounds dispatch, not execution), median and
//!    range over interleaved repeats. Plus the check's
//!    overhead when the budget is never hit: 1000 sequential
//!    `list_dir` steps under a generous budget against no
//!    budget, process CPU, interleaved.
//! 12. Checkpoint/resume: eight sequential `sleep 0.2` steps
//!    whose first run stops after five (the crash point,
//!    checkpointed), then either resumes the full plan from
//!    the checkpoint (three sleeps left) or restarts the
//!    full plan from scratch (eight sleeps again); total
//!    wall clock of first run plus second run, median and
//!    range over interleaved repeats, counts asserted. Plus
//!    the checkpoint write's overhead when nothing crashes:
//!    1000 sequential `list_dir` steps checkpointing every
//!    step (flush and sync per record) against no
//!    checkpoint, interleaved.
//! 13. hash_file: SHA-256 throughput on a 64 MiB file through
//!    the full runtime path (streamed in 64 KiB chunks),
//!    against `sha256sum` on the same file when available
//!    (process spawn included; the digests are asserted equal
//!    every repeat), and against the raw in-memory hasher on
//!    the same bytes, which separates the compression core
//!    from file IO. Median and range over interleaved repeats.
//!    The hasher is portable std-only Rust with no SHA-NI or
//!    SIMD, so the gap to sha256sum on a CPU with SHA
//!    extensions is expected and reported, not hidden.
//! 14. Conditional steps: a 1000-step dependency chain of
//!    list_dir steps with no condition against the same
//!    chain carrying `when` outcome ok and `when`
//!    output_contains on the previous step (the condition
//!    holds every time, so the difference is the decision
//!    work), plus a fan-out of 999 dependents whose
//!    conditions all fail against the same fan-out
//!    unconditional (the saving is steps never dispatched,
//!    counts asserted). Process CPU, interleaved, median
//!    and range over repeats.
//! 15. Output expectations: a 1000-step dependency chain of
//!    list_dir steps with no expectation against the same
//!    chain carrying `expect` type object + has_keys on
//!    every step, and the same chain carrying all three
//!    checks (output_contains serializes the stored output
//!    per step). Every expectation holds, so the difference
//!    is the checking work. Process CPU, interleaved,
//!    median and range over repeats, counts asserted.

use anvil::checkpoint::CheckpointOptions;
use anvil::output::cap_output;
use anvil::plan::Plan;
use anvil::policy::Policy;
use anvil::report::{compare, render, render_comparison, render_json, summarize};
use anvil::runtime::Runtime;
use anvil::sha256::{to_hex, Sha256};
use anvil::tools::builtin_tools;
use anvil::validate::{validate_plan, validate_plan_text};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Instant;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn stats(mut latencies: Vec<f64>) -> (f64, f64, f64) {
    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = latencies.iter().sum::<f64>() / latencies.len() as f64;
    (mean, percentile(&latencies, 50.0), percentile(&latencies, 95.0))
}

fn bench_tool(tool: &str, args_json: &str, n: usize) -> (f64, f64, f64) {
    let ws = std::env::temp_dir().join("anvil-bench-ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("bench.txt"), "anvil benchmark payload\n".repeat(16)).unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();

    let mut latencies_us: Vec<f64> = Vec::with_capacity(n);
    for _ in 0..n {
        let plan = Plan::from_str(&format!(
            r#"{{"name":"bench","steps":[{{"tool":"{tool}","args":{args_json}}}]}}"#
        ))
        .unwrap();
        let started = Instant::now();
        let summary = runtime.run(&plan, None);
        let elapsed = started.elapsed().as_secs_f64() * 1e6;
        assert_eq!(summary.steps_ok, 1, "bench step failed for {tool}");
        latencies_us.push(elapsed);
    }
    stats(latencies_us)
}

/// Generate a tree of `dirs` x `files_per_dir` text files, each with
/// `lines` lines; roughly one line in twenty contains the needle.
fn build_search_tree(root: &PathBuf, dirs: usize, files_per_dir: usize, lines: usize) -> usize {
    let _ = std::fs::remove_dir_all(root);
    let mut total_files = 0;
    for d in 0..dirs {
        let dir = root.join(format!("dir{d:02}"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..files_per_dir {
            let mut content = String::new();
            for l in 0..lines {
                if (d * files_per_dir + f + l) % 20 == 0 {
                    content.push_str("the anvil-needle marks this line\n");
                } else {
                    content.push_str("ordinary filler text for the search benchmark\n");
                }
            }
            std::fs::write(dir.join(format!("file{f:03}.txt")), content).unwrap();
            total_files += 1;
        }
    }
    total_files
}

fn bench_search() {
    let ws = std::env::temp_dir().join("anvil-bench-search-ws");
    let (dirs, files_per_dir, lines) = (10, 20, 50);
    let total_files = build_search_tree(&ws, dirs, files_per_dir, lines);
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let plan = Plan::from_str(
        r#"{"name":"bench-search","steps":[{"tool":"search_text","args":{"query":"anvil-needle","max_results":1000}}]}"#,
    )
    .unwrap();

    // One warm run to report the match count, then timed runs.
    let warm = runtime.run(&plan, None);
    let total_matches = warm.outcomes[0].result.as_ref().unwrap()["total_matches"]
        .as_u64()
        .unwrap();
    let runs = 100;
    let mut latencies_ms: Vec<f64> = Vec::with_capacity(runs);
    for _ in 0..runs {
        let started = Instant::now();
        let summary = runtime.run(&plan, None);
        assert_eq!(summary.steps_ok, 1, "search bench step failed");
        latencies_ms.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let (mean, p50, p95) = stats(latencies_ms);
    println!(
        "\nsearch_text over {total_files} files x {lines} lines ({total_matches} matching lines), {runs} runs, full runtime path"
    );
    println!("search_text  mean {mean:>8.2} ms   p50 {p50:>8.2} ms   p95 {p95:>8.2} ms");

    // Baseline: grep -r on the same tree, same needle. Process spawn is
    // included in grep's number and not in search_text's (in-process),
    // which favours search_text; stated here so the comparison is read
    // honestly.
    let grep_runs = 100;
    let mut grep_ms: Vec<f64> = Vec::new();
    for _ in 0..grep_runs {
        let started = Instant::now();
        let out = std::process::Command::new("grep")
            .args(["-r", "-l", "anvil-needle"])
            .arg(&ws)
            .output();
        match out {
            Ok(_) => grep_ms.push(started.elapsed().as_secs_f64() * 1000.0),
            Err(_) => break,
        }
    }
    if grep_ms.is_empty() {
        println!("grep baseline: grep not available on this machine, skipped");
    } else {
        let (gmean, gp50, gp95) = stats(grep_ms);
        println!(
            "grep -r -l   mean {gmean:>8.2} ms   p50 {gp50:>8.2} ms   p95 {gp95:>8.2} ms   (includes process spawn; search_text runs in-process)"
        );
    }
}

fn median_ms(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    values[values.len() / 2]
}

/// Wall-clock time of one full plan run, median of `runs` runs.
fn bench_plan_wall(runtime: &Runtime, plan: &Plan, runs: usize, expect_ok: usize) -> f64 {
    let mut walls = Vec::with_capacity(runs);
    for _ in 0..runs {
        let started = Instant::now();
        let summary = runtime.run(plan, None);
        walls.push(started.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(summary.steps_ok, expect_ok, "parallel bench step failed");
    }
    median_ms(walls)
}

/// A permissive policy with an explicit pool width.
fn pooled_policy(max_workers: usize) -> Policy {
    let mut policy = Policy::permissive();
    policy.max_workers = max_workers;
    policy
}

fn bench_parallel() {
    let runs = 3;

    // Wait-bound: eight `sleep 0.2` commands. Sequential wall time is
    // roughly 8 x 200 ms; one parallel group should land near a
    // single sleep plus spawn overhead. The pool is set to the batch
    // width so this keeps measuring unbounded groups; the bounded
    // pool has its own bench below.
    let ws = std::env::temp_dir().join("anvil-bench-parallel-ws");
    std::fs::create_dir_all(&ws).unwrap();
    let steps = 8;
    let runtime = Runtime::new(builtin_tools(), &ws, pooled_policy(steps)).unwrap();
    let seq_json = format!(
        "{{\"name\":\"bench-sleep-seq\",\"steps\":[{}]}}",
        vec![r#"{"tool":"run_command","args":{"command":"sleep 0.2"}}"#; steps].join(",")
    );
    let par_json = format!(
        "{{\"name\":\"bench-sleep-par\",\"steps\":[{}]}}",
        vec![r#"{"tool":"run_command","args":{"command":"sleep 0.2"},"group":"sleeps"}"#; steps]
            .join(",")
    );
    let seq = bench_plan_wall(&runtime, &Plan::from_str(&seq_json).unwrap(), runs, steps);
    let par = bench_plan_wall(&runtime, &Plan::from_str(&par_json).unwrap(), runs, steps);
    println!("\nparallel groups, wall clock, median of {runs} runs, full runtime path");
    println!("8 x sleep 0.2 sequential   {seq:>8.2} ms");
    println!(
        "8 x sleep 0.2 one group    {par:>8.2} ms   speedup {:.2}x",
        seq / par
    );

    // Read-heavy: eight search_text calls over the generated tree.
    // Each call is CPU-bound, so the speedup is bounded by cores and
    // contention; the sequential run is the baseline.
    let search_ws = std::env::temp_dir().join("anvil-bench-search-ws");
    let total_files = build_search_tree(&search_ws, 10, 20, 50);
    let search_runtime =
        Runtime::new(builtin_tools(), &search_ws, pooled_policy(steps)).unwrap();
    let seq_json = format!(
        "{{\"name\":\"bench-search-seq\",\"steps\":[{}]}}",
        vec![r#"{"tool":"search_text","args":{"query":"anvil-needle","max_results":1000}}"#; steps]
            .join(",")
    );
    let par_json = format!(
        "{{\"name\":\"bench-search-par\",\"steps\":[{}]}}",
        vec![
            r#"{"tool":"search_text","args":{"query":"anvil-needle","max_results":1000},"group":"searches"}"#;
            steps
        ]
        .join(",")
    );
    let seq = bench_plan_wall(
        &search_runtime,
        &Plan::from_str(&seq_json).unwrap(),
        runs,
        steps,
    );
    let par = bench_plan_wall(
        &search_runtime,
        &Plan::from_str(&par_json).unwrap(),
        runs,
        steps,
    );
    println!("8 x search_text over {total_files} files sequential   {seq:>8.2} ms");
    println!(
        "8 x search_text over {total_files} files one group    {par:>8.2} ms   speedup {:.2}x",
        seq / par
    );
}

fn bench_pool() {
    let runs = 3;
    let steps = 16;

    // Sixteen `sleep 0.2` steps three ways: sequential (no group),
    // one group on a pool of 4 (four waves of sleeps), and one group
    // with the pool at batch width (all sixteen at once, the old
    // unbounded behaviour). Sequential is the baseline; expected
    // walls are roughly 3200 ms, 800 ms, and 200 ms plus spawn
    // overhead.
    let ws = std::env::temp_dir().join("anvil-bench-pool-ws");
    std::fs::create_dir_all(&ws).unwrap();
    let seq_json = format!(
        "{{\"name\":\"bench-pool-seq\",\"steps\":[{}]}}",
        vec![r#"{"tool":"run_command","args":{"command":"sleep 0.2"}}"#; steps].join(",")
    );
    let par_json = format!(
        "{{\"name\":\"bench-pool-par\",\"steps\":[{}]}}",
        vec![r#"{"tool":"run_command","args":{"command":"sleep 0.2"},"group":"sleeps"}"#; steps]
            .join(",")
    );
    let seq_plan = Plan::from_str(&seq_json).unwrap();
    let par_plan = Plan::from_str(&par_json).unwrap();

    let seq_runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let pool4_runtime = Runtime::new(builtin_tools(), &ws, pooled_policy(4)).unwrap();
    let unbounded_runtime = Runtime::new(builtin_tools(), &ws, pooled_policy(steps)).unwrap();

    let seq = bench_plan_wall(&seq_runtime, &seq_plan, runs, steps);
    let pool4 = bench_plan_wall(&pool4_runtime, &par_plan, runs, steps);
    let unbounded = bench_plan_wall(&unbounded_runtime, &par_plan, runs, steps);
    println!("\nbounded worker pool, 16 x sleep 0.2, wall clock, median of {runs} runs, full runtime path");
    println!("16 x sleep 0.2 sequential        {seq:>8.2} ms");
    println!(
        "16 x sleep 0.2 pool=4            {pool4:>8.2} ms   speedup {:.2}x",
        seq / pool4
    );
    println!(
        "16 x sleep 0.2 unbounded (pool=16) {unbounded:>8.2} ms   speedup {:.2}x",
        seq / unbounded
    );
}

fn bench_deps() {
    let runs = 3;
    let branches = 8;

    // The same ten steps three ways. Root and join are instant
    // `true` commands; the eight middle steps sleep 0.2 s each.
    // Chain: each sleep depends on the previous one, so the DAG
    // itself forces sequential execution (about 1600 ms). Diamond:
    // every sleep depends only on the root and the join depends on
    // all eight, so the sleeps overlap as far as the pool allows
    // (two waves at pool=4, one wave at pool=8). Flat: the eight
    // sleeps in one parallel group, the increment-4 form, which is
    // legal here only because root and join do no work a group
    // would need to order against.
    let ws = std::env::temp_dir().join("anvil-bench-deps-ws");
    std::fs::create_dir_all(&ws).unwrap();

    let mut chain_steps = vec![
        r#"{"id":"root","tool":"run_command","args":{"command":"true"}}"#.to_string(),
    ];
    for i in 0..branches {
        let dep = if i == 0 {
            "root".to_string()
        } else {
            format!("s{}", i - 1)
        };
        chain_steps.push(format!(
            r#"{{"id":"s{i}","tool":"run_command","args":{{"command":"sleep 0.2"}},"depends_on":["{dep}"]}}"#
        ));
    }
    chain_steps.push(format!(
        r#"{{"id":"join","tool":"run_command","args":{{"command":"true"}},"depends_on":["s{}"]}}"#,
        branches - 1
    ));
    let chain_json = format!(
        "{{\"name\":\"bench-deps-chain\",\"steps\":[{}]}}",
        chain_steps.join(",")
    );

    let mut dag_steps = vec![
        r#"{"id":"root","tool":"run_command","args":{"command":"true"}}"#.to_string(),
    ];
    for i in 0..branches {
        dag_steps.push(format!(
            r#"{{"id":"s{i}","tool":"run_command","args":{{"command":"sleep 0.2"}},"depends_on":["root"]}}"#
        ));
    }
    let branch_ids: Vec<String> = (0..branches).map(|i| format!("\"s{i}\"")).collect();
    dag_steps.push(format!(
        r#"{{"id":"join","tool":"run_command","args":{{"command":"true"}},"depends_on":[{}]}}"#,
        branch_ids.join(",")
    ));
    let dag_json = format!(
        "{{\"name\":\"bench-deps-dag\",\"steps\":[{}]}}",
        dag_steps.join(",")
    );

    let flat_json = format!(
        "{{\"name\":\"bench-deps-flat\",\"steps\":[{}]}}",
        vec![r#"{"tool":"run_command","args":{"command":"sleep 0.2"},"group":"sleeps"}"#; branches]
            .join(",")
    );

    let chain_plan = Plan::from_str(&chain_json).unwrap();
    let dag_plan = Plan::from_str(&dag_json).unwrap();
    let flat_plan = Plan::from_str(&flat_json).unwrap();

    let pool4_runtime = Runtime::new(builtin_tools(), &ws, pooled_policy(4)).unwrap();
    let pool8_runtime = Runtime::new(builtin_tools(), &ws, pooled_policy(branches)).unwrap();

    let chain = bench_plan_wall(&pool4_runtime, &chain_plan, runs, branches + 2);
    let dag4 = bench_plan_wall(&pool4_runtime, &dag_plan, runs, branches + 2);
    let flat4 = bench_plan_wall(&pool4_runtime, &flat_plan, runs, branches);
    let dag8 = bench_plan_wall(&pool8_runtime, &dag_plan, runs, branches + 2);
    println!("\ndependency scheduling, root + 8 x sleep 0.2 + join, wall clock, median of {runs} runs, full runtime path");
    println!("chain of dependencies (sequential)   {chain:>8.2} ms");
    println!(
        "diamond DAG pool=4                   {dag4:>8.2} ms   speedup {:.2}x",
        chain / dag4
    );
    println!(
        "flat group pool=4 (8 sleeps only)    {flat4:>8.2} ms   speedup {:.2}x",
        chain / flat4
    );
    println!(
        "diamond DAG pool=8                   {dag8:>8.2} ms   speedup {:.2}x",
        chain / dag8
    );
}

/// Median and (min, max) range of a set of wall-clock runs.
fn median_range(mut values: Vec<f64>) -> (f64, f64, f64) {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (values[values.len() / 2], values[0], values[values.len() - 1])
}

/// Process CPU time in milliseconds (CLOCK_PROCESS_CPUTIME_ID).
/// On a shared VM, wall clock for a short CPU-bound section is
/// mostly neighbour load: the same plan measured minutes apart
/// swings by an order of magnitude. CPU time measures the work
/// this process actually did, excluding time spent waiting for
/// a core, so it stays comparable under contention. It also
/// excludes sleeping, which is why only the retry-overhead
/// section (no backoff on the success path) uses it; the flaky
/// recovery section is wall clock, backoff included.
fn cpu_now_ms() -> f64 {
    #[repr(C)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }
    extern "C" {
        fn clock_gettime(clock_id: i32, ts: *mut Timespec) -> i32;
    }
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_PROCESS_CPUTIME_ID is 2 on Linux.
    let rc = unsafe { clock_gettime(2, &mut ts) };
    if rc != 0 {
        return 0.0;
    }
    ts.tv_sec as f64 * 1000.0 + ts.tv_nsec as f64 / 1_000_000.0
}

fn bench_refs() {
    // Pipeline workspace: fifty small files under notes/, one of
    // them carrying the needle the search stage looks for.
    let ws = std::env::temp_dir().join("anvil-bench-refs-ws");
    let _ = std::fs::remove_dir_all(&ws);
    let notes = ws.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    for i in 0..50 {
        let content = if i == 37 {
            "the anvil-needle marks this file\nsummary source line\n".to_string()
        } else {
            "ordinary filler text for the pipeline benchmark\n".repeat(4)
        };
        std::fs::write(notes.join(format!("file{i:02}.txt")), content).unwrap();
    }
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();

    // One plan, values passed by reference: read takes its path
    // from the search output, write embeds the search count and
    // the read content by template.
    let pipeline_json = r#"{"name":"bench-refs-pipeline","steps":[
        {"id":"search","tool":"search_text","args":{"query":"anvil-needle","path":"notes"}},
        {"id":"read","tool":"read_file","args":{"path":{"$from_step":"search","path":"matches.0.path"}},"depends_on":["search"]},
        {"id":"summary","tool":"write_file","args":{"path":"summary.txt","content":"matches={{steps.search.output.total_matches}}\n{{steps.read.output.content}}"},"depends_on":["search","read"]}
    ]}"#;

    let run_pipeline = |runtime: &Runtime| {
        let plan = Plan::from_str(pipeline_json).unwrap();
        let summary = runtime.run(&plan, None);
        assert_eq!(summary.steps_ok, 3, "refs pipeline bench step failed");
    };
    // Baseline: the same three stages as three separate plans,
    // the caller extracting each value and building the next plan
    // by hand, which is what result passing replaces.
    let run_manual = |runtime: &Runtime| {
        let search = Plan::from_str(
            r#"{"name":"bench-manual-search","steps":[{"tool":"search_text","args":{"query":"anvil-needle","path":"notes"}}]}"#,
        )
        .unwrap();
        let summary = runtime.run(&search, None);
        assert_eq!(summary.steps_ok, 1, "manual search bench step failed");
        let result = summary.outcomes[0].result.as_ref().unwrap();
        let total = result["total_matches"].as_u64().unwrap();
        let hit = result["matches"][0]["path"].as_str().unwrap().to_string();
        let read = Plan::from_str(&format!(
            r#"{{"name":"bench-manual-read","steps":[{{"tool":"read_file","args":{{"path":{}}}}}]}}"#,
            serde_json::to_string(&hit).unwrap()
        ))
        .unwrap();
        let summary = runtime.run(&read, None);
        assert_eq!(summary.steps_ok, 1, "manual read bench step failed");
        let content = summary.outcomes[0].result.as_ref().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string();
        let write = Plan::from_str(&format!(
            r#"{{"name":"bench-manual-write","steps":[{{"tool":"write_file","args":{{"path":"summary.txt","content":{}}}}}]}}"#,
            serde_json::to_string(&format!("matches={total}\n{content}")).unwrap()
        ))
        .unwrap();
        let summary = runtime.run(&write, None);
        assert_eq!(summary.steps_ok, 1, "manual write bench step failed");
    };

    // The same dependency plan with literal args, for a caller who
    // already knows the values: identical scheduling to the
    // reference plan, no substitution. This row separates the
    // scheduler's cost from the substitution's.
    let literal_json = r#"{"name":"bench-refs-literal","steps":[
        {"id":"search","tool":"search_text","args":{"query":"anvil-needle","path":"notes"}},
        {"id":"read","tool":"read_file","args":{"path":"notes/file37.txt"},"depends_on":["search"]},
        {"id":"summary","tool":"write_file","args":{"path":"summary.txt","content":"matches=1\nthe anvil-needle marks this file\nsummary source line\n"},"depends_on":["search","read"]}
    ]}"#;
    let run_literal = |runtime: &Runtime| {
        let plan = Plan::from_str(literal_json).unwrap();
        let summary = runtime.run(&plan, None);
        assert_eq!(summary.steps_ok, 3, "literal pipeline bench step failed");
    };

    // Warm all sides, then interleave timed runs, rotating which
    // side goes first so drift and cache state hit all three.
    run_pipeline(&runtime);
    run_manual(&runtime);
    run_literal(&runtime);
    let runs = 101;
    let sides: [&dyn Fn(&Runtime); 3] = [&run_pipeline, &run_manual, &run_literal];
    let mut times_ms: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for i in 0..runs {
        for slot in 0..3 {
            let side = (i + slot) % 3;
            let started = Instant::now();
            sides[side](&runtime);
            times_ms[side].push(started.elapsed().as_secs_f64() * 1000.0);
        }
    }
    let [pipeline_ms, manual_ms, literal_ms] = times_ms;
    let (pipe_med, pipe_lo, pipe_hi) = median_range(pipeline_ms);
    let (man_med, man_lo, man_hi) = median_range(manual_ms);
    let (lit_med, lit_lo, lit_hi) = median_range(literal_ms);
    println!("\nresult passing, 3-stage pipeline search -> read top hit -> write summary, median of {runs} runs, full runtime path");
    println!("one plan with output references    {pipe_med:>8.3} ms   range {pipe_lo:.3}-{pipe_hi:.3} ms");
    println!("one plan, literal args, same DAG   {lit_med:>8.3} ms   range {lit_lo:.3}-{lit_hi:.3} ms");
    println!("three plans, values copied by hand {man_med:>8.3} ms   range {man_lo:.3}-{man_hi:.3} ms");

    // Substitution overhead isolated: a chain of 200 list_dir
    // steps, each depending on the previous. One chain passes its
    // path argument by reference to the previous step's output;
    // the other carries the same value as a literal. Scheduling,
    // tools, and workspace are identical, so the difference is
    // the substitution work (199 references).
    let steps = 200;
    let build_chain = |by_reference: bool| {
        let mut parts = vec![
            r#"{"id":"s0","tool":"list_dir","args":{"path":"."}}"#.to_string(),
        ];
        for i in 1..steps {
            let args = if by_reference {
                format!(r#"{{"path":{{"$from_step":"s{}","path":"path"}}}}"#, i - 1)
            } else {
                r#"{"path":"."}"#.to_string()
            };
            parts.push(format!(
                r#"{{"id":"s{i}","tool":"list_dir","args":{args},"depends_on":["s{}"]}}"#,
                i - 1
            ));
        }
        Plan::from_str(&format!(
            "{{\"name\":\"bench-refs-chain\",\"steps\":[{}]}}",
            parts.join(",")
        ))
        .unwrap()
    };
    let literal_plan = build_chain(false);
    let reference_plan = build_chain(true);
    let chain_runs = 51;
    let mut literal_ms = Vec::with_capacity(chain_runs);
    let mut reference_ms = Vec::with_capacity(chain_runs);
    for i in 0..chain_runs {
        let plans: [&Plan; 2] = if i % 2 == 0 {
            [&literal_plan, &reference_plan]
        } else {
            [&reference_plan, &literal_plan]
        };
        let mut times = [0.0; 2];
        for (slot, plan) in plans.iter().enumerate() {
            let started = Instant::now();
            let summary = runtime.run(plan, None);
            times[slot] = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(summary.steps_ok, steps, "refs chain bench step failed");
        }
        if i % 2 == 0 {
            literal_ms.push(times[0]);
            reference_ms.push(times[1]);
        } else {
            reference_ms.push(times[0]);
            literal_ms.push(times[1]);
        }
    }
    let (lit_med, lit_lo, lit_hi) = median_range(literal_ms);
    let (ref_med, ref_lo, ref_hi) = median_range(reference_ms);
    println!("\nsubstitution overhead, {steps}-step list_dir chain, median of {chain_runs} runs, full runtime path");
    println!("literal args        {lit_med:>8.3} ms   range {lit_lo:.3}-{lit_hi:.3} ms");
    println!(
        "reference args      {ref_med:>8.3} ms   range {ref_lo:.3}-{ref_hi:.3} ms   overhead {:+.2} us per reference",
        (ref_med - lit_med) * 1000.0 / (steps - 1) as f64
    );
}

fn bench_retries() {
    let ws = std::env::temp_dir().join("anvil-bench-retries-ws");
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();

    // Overhead when nothing fails: 1000 sequential list_dir steps
    // succeeding on the first attempt, one plan with retries
    // configured on every step, one without. Plans are built
    // once, so parsing is excluded both ways; the difference is
    // the retry machinery (config resolution, attempt records)
    // on the success path.
    let steps = 1000;
    let build_plan = |with_retries: bool| {
        let step = if with_retries {
            r#"{"tool":"list_dir","args":{"path":"."},"max_retries":3,"retry_backoff_ms":100}"#
        } else {
            r#"{"tool":"list_dir","args":{"path":"."}}"#
        };
        Plan::from_str(&format!(
            "{{\"name\":\"bench-retries-overhead\",\"steps\":[{}]}}",
            vec![step; steps].join(",")
        ))
        .unwrap()
    };
    let plain_plan = build_plan(false);
    let retry_plan = build_plan(true);
    let runs = 21;
    let mut plain_ms = Vec::with_capacity(runs);
    let mut retry_ms = Vec::with_capacity(runs);
    let mut plain_cpu_ms = Vec::with_capacity(runs);
    let mut retry_cpu_ms = Vec::with_capacity(runs);
    for i in 0..runs {
        let plans: [&Plan; 2] = if i % 2 == 0 {
            [&plain_plan, &retry_plan]
        } else {
            [&retry_plan, &plain_plan]
        };
        let mut times = [0.0; 2];
        let mut cpu_times = [0.0; 2];
        for (slot, plan) in plans.iter().enumerate() {
            let started = Instant::now();
            let cpu_started = cpu_now_ms();
            let summary = runtime.run(plan, None);
            cpu_times[slot] = cpu_now_ms() - cpu_started;
            times[slot] = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(summary.steps_ok, steps, "retries overhead bench step failed");
            assert_eq!(summary.steps_retried, 0, "no step should have retried");
        }
        if i % 2 == 0 {
            plain_ms.push(times[0]);
            retry_ms.push(times[1]);
            plain_cpu_ms.push(cpu_times[0]);
            retry_cpu_ms.push(cpu_times[1]);
        } else {
            retry_ms.push(times[0]);
            plain_ms.push(times[1]);
            retry_cpu_ms.push(cpu_times[0]);
            plain_cpu_ms.push(cpu_times[1]);
        }
    }
    let (plain_med, plain_lo, plain_hi) = median_range(plain_ms);
    let (retry_med, retry_lo, retry_hi) = median_range(retry_ms);
    let (plain_cpu, plain_cpu_lo, plain_cpu_hi) = median_range(plain_cpu_ms);
    let (retry_cpu, retry_cpu_lo, retry_cpu_hi) = median_range(retry_cpu_ms);
    println!("\nretry machinery overhead, {steps} sequential list_dir steps succeeding first try, median of {runs} runs, full runtime path");
    println!("no retries configured   {plain_cpu:>8.3} ms CPU   range {plain_cpu_lo:.3}-{plain_cpu_hi:.3} ms   (wall median {plain_med:.3} ms, range {plain_lo:.3}-{plain_hi:.3} ms)");
    println!(
        "max_retries 3 per step  {retry_cpu:>8.3} ms CPU   range {retry_cpu_lo:.3}-{retry_cpu_hi:.3} ms   overhead {:+.2} us CPU per step   (wall median {retry_med:.3} ms, range {retry_lo:.3}-{retry_hi:.3} ms)",
        (retry_cpu - plain_cpu) * 1000.0 / steps as f64
    );

    // Flaky recovery: a command that fails until its third run
    // (counting in a workspace file). With retries it recovers
    // on the third attempt after 10 + 20 ms of backoff; without
    // retries the same step fails on the first attempt. The
    // counter is reset before each timed run, outside the
    // timing. The comparison is outcome against outcome, not
    // speed against speed: the no-retry row is faster because
    // it does less and fails.
    let flaky = "n=$(cat counter.txt 2>/dev/null || echo 0); n=$((n+1));                  echo $n > counter.txt; [ $n -ge 3 ]";
    let recover_plan = Plan::from_str(&format!(
        r#"{{"name":"bench-retries-flaky","steps":[{{"tool":"run_command","args":{{"command":"{flaky}"}},"max_retries":3,"retry_backoff_ms":10}}]}}"#
    ))
    .unwrap();
    let fail_plan = Plan::from_str(&format!(
        r#"{{"name":"bench-retries-flaky","steps":[{{"tool":"run_command","args":{{"command":"{flaky}"}}}}]}}"#
    ))
    .unwrap();
    let flaky_runs = 21;
    let mut recover_ms = Vec::with_capacity(flaky_runs);
    let mut fail_ms = Vec::with_capacity(flaky_runs);
    for i in 0..flaky_runs {
        let sides: [(&Plan, bool); 2] = if i % 2 == 0 {
            [(&recover_plan, true), (&fail_plan, false)]
        } else {
            [(&fail_plan, false), (&recover_plan, true)]
        };
        for (plan, should_recover) in sides {
            let _ = std::fs::remove_file(ws.join("counter.txt"));
            let started = Instant::now();
            let summary = runtime.run(plan, None);
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            if should_recover {
                assert_eq!(summary.steps_ok, 1, "flaky step should recover");
                assert_eq!(summary.outcomes[0].attempts.len(), 3);
                recover_ms.push(elapsed);
            } else {
                assert_eq!(summary.steps_failed, 1, "flaky step without retries should fail");
                assert_eq!(summary.outcomes[0].attempts.len(), 1);
                fail_ms.push(elapsed);
            }
        }
    }
    let (rec_med, rec_lo, rec_hi) = median_range(recover_ms);
    let (fail_med, fail_lo, fail_hi) = median_range(fail_ms);
    println!("\nflaky step recovery, command fails twice then succeeds, median of {flaky_runs} runs, full runtime path");
    println!("no retries (fails)      {fail_med:>8.3} ms   range {fail_lo:.3}-{fail_hi:.3} ms   1 attempt, step failed");
    println!("max_retries 3, backoff 10 ms  {rec_med:>8.3} ms   range {rec_lo:.3}-{rec_hi:.3} ms   3 attempts, step ok");
}


fn bench_validate() {
    // A generated 500-step dependency plan: 50 layers of 10
    // steps, each step depending on the step one layer above
    // it in its column (parallel width 10, depth 50). Tools
    // rotate so every check runs: 50 run_command steps carry
    // timeout/retry/backoff values the policy clamps (150
    // warnings to build), the rest are write_file, read_file,
    // and list_dir steps with literal paths to check against
    // the workspace.
    let ws = std::env::temp_dir().join("anvil-bench-validate-ws");
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    std::fs::write(ws.join("seed.txt"), "anvil validation benchmark seed\n").unwrap();
    let steps = 500;
    let mut parts: Vec<String> = Vec::with_capacity(steps);
    for i in 0..steps {
        let dep = if i >= 10 {
            format!(r#","depends_on":["s{}"]"#, i - 10)
        } else {
            String::new()
        };
        let step = match i % 10 {
            0 => format!(
                r#"{{"id":"s{i}","tool":"run_command","args":{{"command":"true"}},"timeout_ms":60000,"max_retries":10,"retry_backoff_ms":60000{dep}}}"#
            ),
            1..=3 => format!(
                r#"{{"id":"s{i}","tool":"write_file","args":{{"path":"notes/f{i}.txt","content":"anvil bench\n"}}{dep}}}"#
            ),
            4..=6 => format!(
                r#"{{"id":"s{i}","tool":"read_file","args":{{"path":"seed.txt"}}{dep}}}"#
            ),
            _ => format!(r#"{{"id":"s{i}","tool":"list_dir","args":{{"path":"."}}{dep}}}"#),
        };
        parts.push(step);
    }
    let plan_text = format!(
        "{{\"name\":\"bench-validate\",\"steps\":[{}]}}",
        parts.join(",")
    );
    let plan = Plan::from_str(&plan_text).unwrap();
    let registry = builtin_tools();
    let policy = Policy::permissive();

    // One warm validation to prove the shape being measured.
    let warm = validate_plan(&plan, &registry, &policy, Some(&ws));
    assert_eq!(warm.step_count, steps);
    assert_eq!(warm.error_count, 0, "bench plan should validate clean of errors");
    assert_eq!(warm.warning_count, 150, "50 exec steps x 3 clamps");
    assert_eq!(warm.parallel_width, 10);
    assert_eq!(warm.depth, 50);

    // Three sides, interleaved with rotating order so machine
    // drift hits all of them: parse alone (the baseline
    // validation adds to), validate a parsed plan, and
    // validate the plan text end to end (parse plus checks,
    // the CLI path minus file IO). Each sample is a batch of
    // calls timed together and divided, because one call is
    // far below timer noise on this shared VM; wall and
    // process CPU are both recorded, CPU being the comparable
    // number under neighbour load.
    let batch = 50;
    let samples = 21;
    let sides: [&dyn Fn() -> usize; 3] = [
        &|| Plan::from_str(&plan_text).unwrap().steps.len(),
        &|| validate_plan(&plan, &registry, &policy, Some(&ws)).warning_count,
        &|| validate_plan_text(&plan_text, &registry, &policy, Some(&ws)).warning_count,
    ];
    let mut wall_us: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut cpu_us: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for sample in 0..samples {
        for slot in 0..3 {
            let side = (sample + slot) % 3;
            let started = Instant::now();
            let cpu_started = cpu_now_ms();
            let mut total = 0usize;
            for _ in 0..batch {
                total += std::hint::black_box(sides[side]());
            }
            cpu_us[side].push((cpu_now_ms() - cpu_started) * 1000.0 / batch as f64);
            wall_us[side].push(started.elapsed().as_secs_f64() * 1e6 / batch as f64);
            assert!(total > 0);
        }
    }
    let labels = [
        "parse plan text only (baseline)",
        "validate parsed plan",
        "validate plan text (parse + checks)",
    ];
    println!(
        "\nplan validation, {steps}-step dependency plan (width 10, depth 50, 150 clamp warnings), per call over {samples} batches of {batch}, interleaved"
    );
    for side in 0..3 {
        let (wmean, _wp50, wp95) = stats(wall_us[side].clone());
        let (cmean, _cp50, cp95) = stats(cpu_us[side].clone());
        println!(
            "{:<38} wall mean {wmean:>8.1} us   p95 {wp95:>8.1} us   CPU mean {cmean:>8.1} us   p95 {cp95:>8.1} us",
            labels[side]
        );
    }

    // Baseline that matters to a caller: running the same
    // plan. Single executions, wall clock, spawns and writes
    // included; validation is the price of knowing the plan
    // is sound before paying this.
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();
    let run_samples = 11;
    let mut run_ms: Vec<f64> = Vec::with_capacity(run_samples);
    for _ in 0..run_samples {
        let started = Instant::now();
        let summary = runtime.run(&plan, None);
        run_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(summary.steps_ok, steps, "validate bench run step failed");
    }
    let (rmean, rp50, rp95) = stats(run_ms);
    println!(
        "{:<38} wall mean {rmean:>8.1} ms   p50 {rp50:>8.1} ms   p95 {rp95:>8.1} ms   ({run_samples} single runs)",
        "run the same plan (baseline)"
    );
}

/// A generated trace of `steps` lines: five tools rotating,
/// mostly ok with a deterministic scatter of failed, denied,
/// timeout, and skipped steps, and every fiftieth step retried
/// twice. Latencies come from a fixed LCG scaled by `scale`, so
/// two traces with different seeds/scales differ the way two
/// runs of one plan differ.
fn bench_trace(steps: usize, seed: u64, scale: f64) -> String {
    let tools = ["read_file", "write_file", "list_dir", "search_text", "run_command"];
    let mut state = seed;
    let mut next = move || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (state >> 33) as u32
    };
    let mut out = String::with_capacity(steps * 160);
    for i in 0..steps {
        let tool = tools[i % tools.len()];
        let status = match next() % 100 {
            0..=89 => "ok",
            90..=93 => "failed",
            94..=96 => "denied",
            97..=98 => "timeout",
            _ => "skipped_dependency",
        };
        let latency = (next() % 1000) as f64 / 10.0 * scale;
        let attempts = if i % 50 == 0 {
            r#","attempts":[{"attempt":1,"status":"failed","latency_ms":5.0,"backoff_ms":50},{"attempt":2,"status":"failed","latency_ms":5.0,"backoff_ms":100},{"attempt":3,"status":"ok","latency_ms":5.0}]"#
        } else {
            ""
        };
        out.push_str(&format!(
            "{{\"run_id\":\"run-bench\",\"step\":{i},\"tool\":\"{tool}\",\"permission\":\"read_only\",\"args_hash\":\"0123456789abcdef\",\"status\":\"{status}\",\"latency_ms\":{latency:.2}{attempts}}}\n"
        ));
    }
    out
}

fn bench_report() {
    let steps = 10_000;
    let old_text = bench_trace(steps, 0x5eed_0001, 1.0);
    let new_text = bench_trace(steps, 0x5eed_0002, 1.1);

    // Warm summaries prove the shape being measured: every step
    // counted, retries aggregated.
    let warm = summarize(&new_text, 5);
    assert_eq!(warm.total_steps, steps);
    assert_eq!(warm.by_tool.len(), 5);
    assert_eq!(warm.total_retries, steps / 50 * 2);

    // Three sides, interleaved with rotating order as in the
    // validation section: summarize + text render (the CLI
    // report path minus file IO), summarize + JSON render, and
    // summarize both traces + compare + render (the --compare
    // path). Batches of calls, wall and process CPU; CPU is
    // the comparable number on this shared VM.
    let batch = 20;
    let samples = 21;
    let sides: [&dyn Fn() -> usize; 3] = [
        &|| render(&summarize(&new_text, 5), "trace.jsonl").len(),
        &|| render_json(&summarize(&new_text, 5), "trace.jsonl").len(),
        &|| {
            let cmp = compare(&summarize(&old_text, 5), &summarize(&new_text, 5));
            render_comparison(&cmp, "old.jsonl", "new.jsonl").len()
        },
    ];
    let mut wall_ms: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut cpu_ms: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for sample in 0..samples {
        for slot in 0..3 {
            let side = (sample + slot) % 3;
            let started = Instant::now();
            let cpu_started = cpu_now_ms();
            let mut total = 0usize;
            for _ in 0..batch {
                total += std::hint::black_box(sides[side]());
            }
            cpu_ms[side].push((cpu_now_ms() - cpu_started) / batch as f64);
            wall_ms[side].push(started.elapsed().as_secs_f64() * 1000.0 / batch as f64);
            assert!(total > 0);
        }
    }
    let labels = [
        "summarize + render (one trace)",
        "summarize + render JSON (one trace)",
        "summarize x2 + compare + render",
    ];
    println!(
        "\nreport, {steps}-step trace (5 tools, mixed statuses, {} retried steps), per call over {samples} batches of {batch}, interleaved",
        steps / 50
    );
    for side in 0..3 {
        let (wmean, _wp50, wp95) = stats(wall_ms[side].clone());
        let (cmean, _cp50, cp95) = stats(cpu_ms[side].clone());
        println!(
            "{:<38} wall mean {wmean:>8.3} ms   p95 {wp95:>8.3} ms   CPU mean {cmean:>8.3} ms   p95 {cp95:>8.3} ms",
            labels[side]
        );
    }
}

fn bench_output() {
    // A read_file-shaped output with a 10 MiB content string.
    let content = "x".repeat(10 * 1024 * 1024);
    let input: Value = json!({
        "path": "big.log",
        "bytes": content.len(),
        "content": content,
    });

    // Warm calls prove the shape being measured: capped stores
    // at most the cap with the marker, uncapped stores whole.
    let (stored, info) = cap_output(input.clone(), 65536);
    assert!(info.truncated);
    assert!(info.stored_bytes <= 65536);
    assert!(stored["content"].as_str().unwrap().contains("output truncated"));
    let (_, info) = cap_output(input.clone(), 0);
    assert!(!info.truncated);
    assert_eq!(info.stored_bytes, info.original_bytes);
    assert!(info.original_bytes > 10 * 1024 * 1024);

    // Two sides, interleaved with rotating order as in the
    // report section. Each call clones the 10 MiB input first
    // (cap_output consumes its value) and measures it, on both
    // sides, so the clone and the size scan are in both rows
    // and the difference is the truncation: finding the water
    // level, cutting the string, and re-measuring the stored
    // value. Batches of calls, wall and process CPU; CPU is
    // the comparable number on this shared VM.
    let batch = 5;
    let samples = 21;
    let caps = [65536usize, 0usize];
    let mut wall_ms: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    let mut cpu_ms: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    for sample in 0..samples {
        for slot in 0..2 {
            let side = (sample + slot) % 2;
            let started = Instant::now();
            let cpu_started = cpu_now_ms();
            let mut total = 0usize;
            for _ in 0..batch {
                let (_, info) = cap_output(
                    std::hint::black_box(input.clone()),
                    caps[side],
                );
                total += info.stored_bytes;
            }
            cpu_ms[side].push((cpu_now_ms() - cpu_started) / batch as f64);
            wall_ms[side].push(started.elapsed().as_secs_f64() * 1000.0 / batch as f64);
            assert!(total > 0);
        }
    }
    let labels = [
        "cap 65536 (truncated)",
        "cap 0, no cap (baseline)",
    ];
    println!(
        "\noutput cap, 10 MiB content string, per call over {samples} batches of {batch}, interleaved, clone + measure included both sides"
    );
    for side in 0..2 {
        let (wmean, _wp50, wp95) = stats(wall_ms[side].clone());
        let (cmean, _cp50, cp95) = stats(cpu_ms[side].clone());
        println!(
            "{:<38} wall mean {wmean:>8.3} ms   p95 {wp95:>8.3} ms   CPU mean {cmean:>8.3} ms   p95 {cp95:>8.3} ms",
            labels[side]
        );
    }
}

fn bench_budget() {
    let ws = std::env::temp_dir().join("anvil-bench-budget-ws");
    std::fs::create_dir_all(&ws).unwrap();

    // Eight sequential sleeps. No budget runs all eight
    // (~1.65 s). max_run_ms 500 dispatches steps at roughly
    // 0, 205, and 410 ms; the third sleep is in flight when
    // the budget elapses and finishes (~615 ms wall), and
    // the remaining five are budget-skipped. max_tool_calls
    // 3 cuts at the same place by count. Counts are asserted
    // every run, so the timed rows are the claimed rows.
    let sleep_steps: Vec<Value> = (0..8)
        .map(|_| json!({"tool": "run_command", "args": {"command": "sleep 0.2"}}))
        .collect();
    let sleep_plan = Plan::from_str(
        &json!({"name": "bench-budget-sleep", "steps": sleep_steps}).to_string(),
    )
    .unwrap();
    let mut wall_policy = Policy::permissive();
    wall_policy.max_run_ms = 500;
    let mut calls_policy = Policy::permissive();
    calls_policy.max_tool_calls = 3;
    let runtimes = [
        Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap(),
        Runtime::new(builtin_tools(), &ws, wall_policy).unwrap(),
        Runtime::new(builtin_tools(), &ws, calls_policy).unwrap(),
    ];
    let expect: [(usize, usize); 3] = [(8, 0), (3, 5), (3, 5)];
    let repeats = 5;
    let mut walls: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for repeat in 0..repeats {
        // Rotate the order so machine drift hits every side.
        for slot in 0..3 {
            let side = (repeat + slot) % 3;
            let started = Instant::now();
            let summary = runtimes[side].run(&sleep_plan, None);
            walls[side].push(started.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(
                (summary.steps_ok, summary.steps_budget_skipped),
                expect[side],
                "budget bench counts changed on side {side}"
            );
        }
    }
    let labels = [
        "8 x sleep 0.2 sequential, no budget",
        "8 x sleep 0.2 sequential, max_run_ms 500",
        "8 x sleep 0.2 sequential, max_tool_calls 3",
    ];
    println!(
        "\nrun budget, 8 sequential sleep 0.2 steps, wall clock, median of {repeats} interleaved runs, full runtime path"
    );
    for side in 0..3 {
        let (median, lo, hi) = median_range(walls[side].clone());
        println!(
            "{:<44} {:>8.2} ms   range {:.2}-{:.2} ms   {} ok, {} budget-skipped",
            labels[side], median, lo, hi, expect[side].0, expect[side].1
        );
    }

    // Overhead when the budget is never hit: 1000 sequential
    // list_dir steps, generous budget on both axes against no
    // budget. Process CPU, interleaved, median of 21 runs:
    // the difference is one elapsed check and one atomic
    // increment per dispatch.
    let list_steps: Vec<Value> = (0..1000)
        .map(|_| json!({"tool": "list_dir", "args": {"path": "."}}))
        .collect();
    let list_plan = Plan::from_str(
        &json!({"name": "bench-budget-overhead", "steps": list_steps}).to_string(),
    )
    .unwrap();
    let mut generous = Policy::permissive();
    generous.max_run_ms = 3_600_000;
    generous.max_tool_calls = 1_000_000;
    let overhead_runtimes = [
        Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap(),
        Runtime::new(builtin_tools(), &ws, generous).unwrap(),
    ];
    let overhead_repeats = 21;
    let mut cpu: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    for repeat in 0..overhead_repeats {
        for slot in 0..2 {
            let side = (repeat + slot) % 2;
            let cpu_started = cpu_now_ms();
            let summary = overhead_runtimes[side].run(&list_plan, None);
            cpu[side].push(cpu_now_ms() - cpu_started);
            assert_eq!(summary.steps_ok, 1000, "budget overhead bench step failed");
            assert_eq!(summary.steps_budget_skipped, 0);
        }
    }
    let overhead_labels = [
        "no budget (baseline)",
        "generous budget, never hit",
    ];
    println!(
        "\nrun budget overhead, 1000 sequential list_dir steps, median of {overhead_repeats} interleaved runs, full runtime path"
    );
    for side in 0..2 {
        let (median, lo, hi) = median_range(cpu[side].clone());
        println!(
            "{:<44} {:>8.3} ms CPU   range {:.3}-{:.3} ms CPU",
            overhead_labels[side], median, lo, hi
        );
    }
}

fn bench_checkpoint() {
    let ws = std::env::temp_dir().join("anvil-bench-checkpoint-ws");
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();

    // Eight sequential sleeps. The first run is the same in
    // both arms: the first five steps, checkpointed, as if
    // the process then crashed. The resume arm runs the full
    // plan resuming from that checkpoint (five
    // skipped_checkpoint, three sleeps execute); the restart
    // arm runs the full plan from scratch with a fresh
    // checkpoint (eight sleeps execute). The timed figure is
    // the total of both runs — what the crash cost end to
    // end — so the baseline carries the five wasted sleeps.
    let sleep_step = |i: usize| {
        json!({"id": format!("s{i}"), "tool": "run_command",
               "args": {"command": "sleep 0.2"}})
    };
    let partial_plan = Plan::from_str(
        &json!({"name": "bench-checkpoint-partial",
                "steps": (0..5).map(sleep_step).collect::<Vec<_>>()})
        .to_string(),
    )
    .unwrap();
    let full_plan = Plan::from_str(
        &json!({"name": "bench-checkpoint-full",
                "steps": (0..8).map(sleep_step).collect::<Vec<_>>()})
        .to_string(),
    )
    .unwrap();
    let ckpt = ws.join("ckpt.jsonl");
    let repeats = 5;
    let mut totals: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    for repeat in 0..repeats {
        // Rotate the order so machine drift hits both arms.
        for slot in 0..2 {
            let arm = (repeat + slot) % 2;
            let started = Instant::now();
            let first = runtime
                .run_with_options(
                    &partial_plan,
                    None,
                    None,
                    &CheckpointOptions {
                        checkpoint: Some(ckpt.clone()),
                        resume: None,
                    },
                )
                .unwrap();
            assert_eq!(first.steps_ok, 5, "checkpoint bench first run failed");
            let second = if arm == 0 {
                runtime
                    .run_with_options(
                        &full_plan,
                        None,
                        None,
                        &CheckpointOptions {
                            checkpoint: Some(ckpt.clone()),
                            resume: Some(ckpt.clone()),
                        },
                    )
                    .unwrap()
            } else {
                runtime
                    .run_with_options(
                        &full_plan,
                        None,
                        None,
                        &CheckpointOptions {
                            checkpoint: Some(ckpt.clone()),
                            resume: None,
                        },
                    )
                    .unwrap()
            };
            totals[arm].push(started.elapsed().as_secs_f64() * 1000.0);
            if arm == 0 {
                assert_eq!(second.steps_checkpoint_skipped, 5);
                assert_eq!(second.steps_ok, 3, "resume arm should execute three sleeps");
            } else {
                assert_eq!(second.steps_checkpoint_skipped, 0);
                assert_eq!(second.steps_ok, 8, "restart arm should execute eight sleeps");
            }
            assert!(second.checkpoint_error.is_none());
        }
    }
    let labels = [
        "crash after 5 of 8 sleeps, resume from checkpoint",
        "crash after 5 of 8 sleeps, restart from scratch (baseline)",
    ];
    println!(
        "\ncheckpoint/resume, 8 sequential sleep 0.2 steps, first run stops after 5, total wall clock of both runs, median of {repeats} interleaved repeats, full runtime path"
    );
    for arm in 0..2 {
        let (median, lo, hi) = median_range(totals[arm].clone());
        println!(
            "{:<58} {:>8.2} ms   range {:.2}-{:.2} ms",
            labels[arm], median, lo, hi
        );
    }

    // Overhead when nothing crashes: 1000 sequential
    // list_dir steps, checkpointing every completed step
    // (serialize, append, flush, sync per record) against
    // no checkpoint. Wall clock, interleaved, median of 11:
    // the sync is IO wait, so CPU time would hide the cost
    // being priced.
    let list_steps: Vec<Value> = (0..1000)
        .map(|_| json!({"tool": "list_dir", "args": {"path": "."}}))
        .collect();
    let list_plan = Plan::from_str(
        &json!({"name": "bench-checkpoint-overhead", "steps": list_steps}).to_string(),
    )
    .unwrap();
    let overhead_repeats = 11;
    let mut walls: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    for repeat in 0..overhead_repeats {
        for slot in 0..2 {
            let side = (repeat + slot) % 2;
            let options = if side == 0 {
                CheckpointOptions::default()
            } else {
                CheckpointOptions {
                    checkpoint: Some(ckpt.clone()),
                    resume: None,
                }
            };
            let started = Instant::now();
            let summary = runtime
                .run_with_options(&list_plan, None, None, &options)
                .unwrap();
            walls[side].push(started.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(summary.steps_ok, 1000, "checkpoint overhead bench step failed");
            assert!(summary.checkpoint_error.is_none());
        }
    }
    let overhead_labels = [
        "no checkpoint (baseline)",
        "checkpoint every step (flush + sync per record)",
    ];
    println!(
        "\ncheckpoint overhead, 1000 sequential list_dir steps, wall clock, median of {overhead_repeats} interleaved runs, full runtime path"
    );
    for side in 0..2 {
        let (median, lo, hi) = median_range(walls[side].clone());
        println!(
            "{:<48} {:>8.3} ms   range {:.3}-{:.3} ms",
            overhead_labels[side], median, lo, hi
        );
    }
}

fn bench_conditional() {
    let ws = std::env::temp_dir().join("anvil-bench-conditional-ws");
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();

    // Overhead when the condition holds: a 1000-step list_dir
    // chain (each step depends on the previous, so the
    // coordinator decides every step) three ways — no
    // condition, `when` outcome ok on the previous step, and
    // `when` output_contains on the previous step's stored
    // output, which serializes that output per decision.
    // Process CPU, interleaved with rotating order, median
    // and range over repeats; counts asserted every run.
    let chain = |name: &str, when: Option<Value>| -> Plan {
        let mut steps: Vec<Value> = Vec::with_capacity(1000);
        for i in 0..1000 {
            let mut step = json!({
                "id": format!("s{i}"),
                "tool": "list_dir",
                "args": {"path": "."},
            });
            if i > 0 {
                step["depends_on"] = json!([format!("s{}", i - 1)]);
                if let Some(when) = &when {
                    let mut when = when.clone();
                    when["step"] = json!(format!("s{}", i - 1));
                    step["when"] = when;
                }
            }
            steps.push(step);
        }
        Plan::from_str(&json!({"name": name, "steps": steps}).to_string()).unwrap()
    };
    let chain_plans = [
        chain("bench-conditional-chain-plain", None),
        chain(
            "bench-conditional-chain-outcome",
            Some(json!({"outcome": "ok"})),
        ),
        chain(
            "bench-conditional-chain-contains",
            Some(json!({"output_contains": "entries"})),
        ),
    ];
    let chain_labels = [
        "1000-step chain, no condition (baseline)",
        "1000-step chain, when outcome ok",
        "1000-step chain, when output_contains",
    ];
    let repeats = 21;
    let mut cpu: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for repeat in 0..repeats {
        for slot in 0..3 {
            let side = (repeat + slot) % 3;
            let cpu_started = cpu_now_ms();
            let summary = runtime.run(&chain_plans[side], None);
            cpu[side].push(cpu_now_ms() - cpu_started);
            assert_eq!(summary.steps_ok, 1000, "conditional chain bench step failed");
            assert_eq!(summary.steps_condition_skipped, 0);
        }
    }
    println!(
        "\nconditional overhead, 1000-step list_dir chain, condition holds, median of {repeats} interleaved runs, full runtime path"
    );
    for side in 0..3 {
        let (median, lo, hi) = median_range(cpu[side].clone());
        println!(
            "{:<48} {:>8.3} ms CPU   range {:.3}-{:.3} ms CPU",
            chain_labels[side], median, lo, hi
        );
    }

    // The other direction: a fan-out whose conditions all
    // fail. One root plus 999 dependents; unconditional, all
    // 999 run on the pool; conditional on the root ending
    // failed (it ends ok), all 999 resolve skipped_condition
    // in the coordinator and only the root runs. The saving
    // is work not done, stated as counts, not magic.
    let fanout = |name: &str, conditional: bool| -> Plan {
        let mut steps: Vec<Value> = Vec::with_capacity(1000);
        steps.push(json!({"id": "root", "tool": "list_dir", "args": {"path": "."}}));
        for i in 0..999 {
            let mut step = json!({
                "id": format!("d{i}"),
                "tool": "list_dir",
                "args": {"path": "."},
                "depends_on": ["root"],
            });
            if conditional {
                step["when"] = json!({"step": "root", "outcome": "failed"});
            }
            steps.push(step);
        }
        Plan::from_str(&json!({"name": name, "steps": steps}).to_string()).unwrap()
    };
    let fanout_plans = [
        fanout("bench-conditional-fanout-plain", false),
        fanout("bench-conditional-fanout-skipped", true),
    ];
    let fanout_labels = [
        "root + 999 dependents, unconditional (baseline)",
        "root + 999 dependents, when root failed (all skip)",
    ];
    let fanout_expect = [(1000usize, 0usize), (1usize, 999usize)];
    let mut fanout_cpu: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
    for repeat in 0..repeats {
        for slot in 0..2 {
            let side = (repeat + slot) % 2;
            let cpu_started = cpu_now_ms();
            let summary = runtime.run(&fanout_plans[side], None);
            fanout_cpu[side].push(cpu_now_ms() - cpu_started);
            assert_eq!(
                (summary.steps_ok, summary.steps_condition_skipped),
                fanout_expect[side],
                "conditional fanout bench counts wrong"
            );
        }
    }
    println!(
        "\nconditional skip, root + 999 list_dir dependents, median of {repeats} interleaved runs, full runtime path"
    );
    for side in 0..2 {
        let (median, lo, hi) = median_range(fanout_cpu[side].clone());
        println!(
            "{:<52} {:>8.3} ms CPU   range {:.3}-{:.3} ms CPU   {} ok, {} condition-skipped",
            fanout_labels[side], median, lo, hi, fanout_expect[side].0, fanout_expect[side].1
        );
    }
}

fn bench_expectation() {
    let ws = std::env::temp_dir().join("anvil-bench-expectation-ws");
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("bench.txt"), "payload\n").unwrap();
    let runtime = Runtime::new(builtin_tools(), &ws, Policy::permissive()).unwrap();

    // Overhead when the expectation holds: a 1000-step
    // list_dir chain (each step depends on the previous)
    // three ways — no expectation, `expect` type object +
    // has_keys on the step's own output, and all three
    // checks together, where output_contains serializes
    // the stored output per step. Process CPU, interleaved
    // with rotating order, median and range over repeats;
    // counts asserted every run.
    let chain = |name: &str, expect: Option<Value>| -> Plan {
        let mut steps: Vec<Value> = Vec::with_capacity(1000);
        for i in 0..1000 {
            let mut step = json!({
                "id": format!("s{i}"),
                "tool": "list_dir",
                "args": {"path": "."},
            });
            if i > 0 {
                step["depends_on"] = json!([format!("s{}", i - 1)]);
            }
            if let Some(expect) = &expect {
                step["expect"] = expect.clone();
            }
            steps.push(step);
        }
        Plan::from_str(&json!({"name": name, "steps": steps}).to_string()).unwrap()
    };
    let chain_plans = [
        chain("bench-expectation-chain-plain", None),
        chain(
            "bench-expectation-chain-type-keys",
            Some(json!({"type": "object", "has_keys": ["path", "entries"]})),
        ),
        chain(
            "bench-expectation-chain-all",
            Some(json!({
                "type": "object",
                "has_keys": ["path", "entries"],
                "output_contains": "entries",
            })),
        ),
    ];
    let chain_labels = [
        "1000-step chain, no expectation (baseline)",
        "1000-step chain, expect type + has_keys",
        "1000-step chain, expect type + has_keys + contains",
    ];
    let repeats = 21;
    let mut cpu: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for repeat in 0..repeats {
        for slot in 0..3 {
            let side = (repeat + slot) % 3;
            let cpu_started = cpu_now_ms();
            let summary = runtime.run(&chain_plans[side], None);
            cpu[side].push(cpu_now_ms() - cpu_started);
            assert_eq!(summary.steps_ok, 1000, "expectation chain bench step failed");
            assert_eq!(summary.steps_expectation_failed, 0);
        }
    }
    println!(
        "\nexpectation overhead, 1000-step list_dir chain, expectation holds, median of {repeats} interleaved runs, full runtime path"
    );
    for side in 0..3 {
        let (median, lo, hi) = median_range(cpu[side].clone());
        println!(
            "{:<52} {:>8.3} ms CPU   range {:.3}-{:.3} ms CPU",
            chain_labels[side], median, lo, hi
        );
    }
}

fn bench_hash() {
    let ws = std::env::temp_dir().join("anvil-bench-hash-ws");
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    // 64 MiB of deterministic pseudo-random bytes (xorshift),
    // written once; every arm hashes the same file/bytes and
    // the digests must agree, so a fast-but-wrong arm fails
    // the bench instead of winning it.
    let size: usize = 64 * 1024 * 1024;
    let mut data = vec![0u8; size];
    let mut state: u64 = 0x9e3779b97f4a7c15;
    for chunk in data.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes()[..chunk.len()]);
    }
    let file = ws.join("big.bin");
    std::fs::write(&file, &data).unwrap();

    let runtime = Runtime::new(builtin_tools(), &ws, Policy::default()).unwrap();
    let plan = Plan::from_str(
        &json!({"name": "bench-hash",
                "steps": [{"tool": "hash_file", "args": {"path": "big.bin"}}]})
        .to_string(),
    )
    .unwrap();
    let sha256sum_available = std::process::Command::new("sha256sum")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    let repeats = 7;
    // Arms: 0 hash_file via runtime, 1 sha256sum, 2 in-memory.
    let mut walls: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut expected: Option<String> = None;
    for repeat in 0..repeats {
        for slot in 0..3 {
            let arm = (repeat + slot) % 3;
            if arm == 1 && !sha256sum_available {
                continue;
            }
            let started = Instant::now();
            let digest = match arm {
                0 => {
                    let summary = runtime.run(&plan, None);
                    assert_eq!(summary.steps_ok, 1, "hash_file bench step failed");
                    let result = summary.outcomes[0].result.clone().unwrap();
                    assert_eq!(result["bytes"], size);
                    result["sha256"].as_str().unwrap().to_string()
                }
                1 => {
                    let out = std::process::Command::new("sha256sum")
                        .arg(&file)
                        .output()
                        .unwrap();
                    assert!(out.status.success(), "sha256sum failed");
                    String::from_utf8_lossy(&out.stdout)
                        .split_whitespace()
                        .next()
                        .unwrap()
                        .to_string()
                }
                _ => {
                    let mut hasher = Sha256::new();
                    for chunk in data.chunks(64 * 1024) {
                        hasher.update(chunk);
                    }
                    to_hex(&hasher.finalize())
                }
            };
            walls[arm].push(started.elapsed().as_secs_f64() * 1000.0);
            match &expected {
                None => expected = Some(digest),
                Some(e) => assert_eq!(&digest, e, "digest mismatch in arm {arm}"),
            }
        }
    }
    let labels = [
        "hash_file, full runtime path (64 KiB chunks)",
        "sha256sum (baseline, spawn included)",
        "in-memory hasher, same bytes (no file IO)",
    ];
    println!(
        "\nhash_file throughput, 64 MiB file, wall clock, median of {repeats} interleaved repeats, digests asserted equal"
    );
    for arm in 0..3 {
        if walls[arm].is_empty() {
            println!("{:<46} not available on this machine", labels[arm]);
            continue;
        }
        let (median, lo, hi) = median_range(walls[arm].clone());
        let mib_per_s = (size as f64 / (1024.0 * 1024.0)) / (median / 1000.0);
        println!(
            "{:<46} {:>8.2} ms   range {:.2}-{:.2} ms   {:>7.1} MiB/s",
            labels[arm], median, lo, hi, mib_per_s
        );
    }
}

fn main() {
    // With no argument every section runs. A section name runs
    // only that section, so one increment's numbers can be
    // re-measured without re-running the sleep-heavy sections:
    // `cargo run --release --bin bench -- retries`.
    let only = std::env::args().nth(1);
    let want = |section: &str| only.as_deref().map_or(true, |o| o == section);
    if want("overhead") {
        let n = 1000;
        println!("anvil tool-call overhead, {n} calls each, full runtime path");
        for (tool, args) in [
            ("read_file", r#"{"path":"bench.txt"}"#),
            ("list_dir", r#"{"path":"."}"#),
        ] {
            let (mean, p50, p95) = bench_tool(tool, args, n);
            println!("{tool:<12} mean {mean:>8.2} us   p50 {p50:>8.2} us   p95 {p95:>8.2} us");
        }
    }
    if want("search") {
        bench_search();
    }
    if want("parallel") {
        bench_parallel();
    }
    if want("pool") {
        bench_pool();
    }
    if want("deps") {
        bench_deps();
    }
    if want("refs") {
        bench_refs();
    }
    if want("retries") {
        bench_retries();
    }
    if want("validate") {
        bench_validate();
    }
    if want("report") {
        bench_report();
    }
    if want("output") {
        bench_output();
    }
    if want("budget") {
        bench_budget();
    }
    if want("checkpoint") {
        bench_checkpoint();
    }
    if want("conditional") {
        bench_conditional();
    }
    if want("expectation") {
        bench_expectation();
    }
    if want("hash") {
        bench_hash();
    }
}
