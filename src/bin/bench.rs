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

use anvil::plan::Plan;
use anvil::policy::Policy;
use anvil::runtime::Runtime;
use anvil::tools::builtin_tools;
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

fn main() {
    let n = 1000;
    println!("anvil tool-call overhead, {n} calls each, full runtime path");
    for (tool, args) in [
        ("read_file", r#"{"path":"bench.txt"}"#),
        ("list_dir", r#"{"path":"."}"#),
    ] {
        let (mean, p50, p95) = bench_tool(tool, args, n);
        println!("{tool:<12} mean {mean:>8.2} us   p50 {p50:>8.2} us   p95 {p95:>8.2} us");
    }
    bench_search();
    bench_parallel();
    bench_pool();
    bench_deps();
}
