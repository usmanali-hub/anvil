//! Tool-call overhead benchmark. Measures end-to-end step latency through
//! the full runtime path (registry lookup, policy gate, sandbox resolve,
//! tool execution, trace record construction) for read_file and list_dir.

use anvil::plan::Plan;
use anvil::policy::Policy;
use anvil::runtime::Runtime;
use anvil::tools::builtin_tools;
use std::time::Instant;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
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
    latencies_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = latencies_us.iter().sum::<f64>() / latencies_us.len() as f64;
    (mean, percentile(&latencies_us, 50.0), percentile(&latencies_us, 95.0))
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
}
