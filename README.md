# anvil

Anvil: a fast, safe agent runtime in Rust.

Anvil executes an agent's plan (a list of tool calls) against a registry of tools. Every tool carries a permission level. Write and Exec calls pass a policy gate before they run. File tools cannot leave the workspace directory. Consecutive steps that share a `group` name run in parallel; every other step is a sequential barrier. Every step is traced to JSONL, ready for an eval scorer, `--stream` prints each trace line live as its step completes, and `anvil report` turns the trace into a readable summary.

## Why Rust for an agent runtime

- **Memory safety without a garbage collector.** The runtime is the part of an agent system that touches files, shells, and networks. Rust rules out whole bug classes at compile time, with C-level speed.
- **One static binary.** No interpreter, no venv, no node_modules. Copy one file to a server and run.
- **A strict compiler is a supervisor for AI-written code.** Agents write code fast and wrong. Rust's compiler errors are precise and immediate, so an agent loop of write, compile, read the error, fix converges quickly. Once it compiles, a large class of memory and concurrency bugs is already gone.
- **The industry is moving this way.** Anthropic moved its API layer from Python to Rust and reported about 70% less CPU per request. OpenAI rewrote Codex in Rust. Tokenizers, safetensors, uv, ruff: the layer around the model is going Rust. Anvil is built for that layer.

## Architecture

```
plan.json ──► Runtime ──► Policy gate ──► Tool ──► Sandbox (workspace)
                 │                          │
                 └──── trace.jsonl ◄────────┘
                              │
                        anvil report
```

- `src/plan.rs` — plan parsing and validation with clear errors, including per-step `timeout_ms` and parallel `group` names, plus the batch partitioning the runtime executes.
- `src/policy.rs` — permission levels (ReadOnly, Write, Exec) and the approval policy. ReadOnly always runs. Write and Exec run only when the tool is allow-listed.
- `src/sandbox.rs` — workspace confinement. `..` components, absolute escapes, and symlink escapes are rejected.
- `src/tools.rs` — the tool trait, argument specs, the registry, and the built-in tools: `read_file`, `write_file`, `list_dir`, `search_text`, `run_command` (timeout with kill, capped output).
- `src/runtime.rs` — the execution loop. Same-group batches run concurrently on std threads (one thread per step, outcomes collected over a channel); denied, failed, timed-out, and even panicking steps are recorded and never abort their batch-mates or the plan. Trace records and run output stay ordered by step index; an optional sink receives each record in completion order for `--stream`.
- `src/trace.rs` — JSONL trace records: run id, step, tool, permission, args hash, status, latency. The shape mirrors what an agentbench-style scorer consumes.
- `src/report.rs` — trace summarization for `anvil report`: steps by status, per-tool latency percentiles, slowest steps, denials with reasons.

Dependencies: `serde` and `serde_json` only. No async runtime; std threads and channels where needed.

## Tools

```
$ anvil tools
list_dir       read_only  List entries of a directory inside the workspace
read_file      read_only  Read a UTF-8 text file inside the workspace
run_command    exec       Run a shell command in the workspace with a timeout and capped output
search_text    read_only  Search a literal string across text files under a workspace directory; returns matching paths and line numbers
write_file     write      Write a UTF-8 text file inside the workspace (creates parent dirs)
```

### search_text

Literal (not regex) search across the files under a workspace directory. Arguments: `query` (required), `path` (default workspace root), `case_insensitive` (default false), `max_results` (default 100, hard cap 1000). Each match returns the workspace-relative path, the 1-based line number, and the line text truncated to 200 characters. A line with several hits counts once.

Caps, all reported in the result: files over 1 MiB are skipped unread; binary files (NUL byte in the first 8 KiB, or invalid UTF-8) are skipped; symlinks that escape the workspace are skipped and symlinked directories are never followed; at most 5000 files are scanned per call. The result carries `total_matches`, `returned`, `truncated`, and the skip counts, so a caller can tell a complete answer from a capped one.

### Per-step timeouts

A plan step may carry `timeout_ms`:

```json
{"tool": "run_command", "args": {"command": "sleep 2"}, "timeout_ms": 300}
```

For `run_command` the child is killed on expiry and the step is recorded with status `timeout` (in the run output, the summary counts, and the trace). The policy's `command_timeout_ms` stays a hard ceiling: the effective timeout is the smaller of the step value and the policy value, so a step can tighten its budget but never widen it past policy. `timeout_ms: 0` is a plan error. Other tools accept the field but run to completion under their own caps; only `run_command` can be interrupted today.

### Parallel groups and streaming trace

A step may carry a `group` name. Consecutive steps with the same group name form one parallel batch and run concurrently, one std thread per step. A step without a group, or a change of group name, is a sequential barrier: it starts only after every earlier batch has finished, so it observes their effects (a read after a write batch sees the written files). The same name appearing again after a barrier starts a new batch. An empty or blank group name is a plan error; a group is allowed on any tool.

```json
{"name": "parallel-demo", "steps": [
  {"tool": "write_file", "args": {"path": "notes/a.txt", "content": "first\n"}, "group": "setup"},
  {"tool": "write_file", "args": {"path": "notes/b.txt", "content": "second\n"}, "group": "setup"},
  {"tool": "read_file", "args": {"path": "notes/a.txt"}},
  {"tool": "search_text", "args": {"query": "first"}, "group": "inspect"},
  {"tool": "list_dir", "args": {"path": "notes"}, "group": "inspect"}
]}
```

Semantics, stated exactly:

- **Ordering.** The trace file and the run summary are always ordered by step index, whatever order the batch finished in. Per-step latencies inside a batch overlap; the summary total is wall clock.
- **Policy unchanged.** The gate applies to every step before its tool runs, inside a batch exactly as outside one. A denied step is recorded and never executed.
- **Failure isolation.** A denied, failed, timed-out, or panicking step never aborts its batch-mates or the plan. Per-step `timeout_ms` still kills that step's `run_command` child while its batch-mates keep running.
- **Streaming.** `anvil run ... --stream` prints each step's trace JSON line to stdout as the step completes, in completion order, in addition to the trace file. The ordered human summary still follows. Without `--stream`, output is unchanged. Streamed lines are the live view; the trace file is the ordered record, so the two orders differ whenever a batch finishes out of index order.

`examples/parallel-plan.json` is a runnable demo of two batches separated by a barrier read.

## Quickstart

```bash
cargo build --release

# list tools and their permission levels
./target/release/anvil tools

# run the demo plan (searches text, times out a slow step on purpose,
# and ends with a path traversal that gets denied)
mkdir -p /tmp/anvil-ws
./target/release/anvil run examples/plan.json \
  --workspace /tmp/anvil-ws \
  --policy examples/policy.json \
  --trace /tmp/anvil-ws/trace.jsonl

# summarize the trace
./target/release/anvil report /tmp/anvil-ws/trace.jsonl

# run the parallel demo with live streaming trace lines
mkdir -p /tmp/anvil-par
./target/release/anvil run examples/parallel-plan.json \
  --workspace /tmp/anvil-par \
  --policy examples/policy.json \
  --trace /tmp/anvil-par/trace.jsonl \
  --stream
```

Demo output from an actual run (exit code 1, because the plan contains a deliberate timeout):

```
step 0 write_file     ok               0.06 ms
step 1 write_file     ok               0.07 ms
step 2 search_text    ok               0.08 ms
step 3 read_file      ok               0.02 ms
step 4 list_dir       ok               0.03 ms
step 5 run_command    ok               6.29 ms
step 6 run_command    timeout        305.80 ms  (timed out after 300 ms)
step 7 read_file      denied           0.00 ms  (path traversal rejected: ../outside.txt)

run-1797701593597: 8 steps, 6 ok, 1 denied, 0 failed, 1 timeout, 312.46 ms total
```

And the report on that run's trace:

```
anvil trace report: /tmp/anvil-ws/trace.jsonl
8 steps, 312.35 ms total step latency

steps by status:
  denied         1
  ok             6
  timeout        1

per-tool latency (ms):
  tool            count       mean        p50        p95        max
  list_dir            1       0.03       0.03       0.03       0.03
  read_file           2       0.01       0.02       0.02       0.02
  run_command         2     156.04     305.80     305.80     305.80
  search_text         1       0.08       0.08       0.08       0.08
  write_file          2       0.06       0.07       0.07       0.07

slowest steps:
  step 6    run_command    timeout          305.80 ms
  step 5    run_command    ok                 6.29 ms
  step 2    search_text    ok                 0.08 ms
  step 1    write_file     ok                 0.07 ms
  step 0    write_file     ok                 0.06 ms

denied steps:
  step 7    read_file      path traversal rejected: ../outside.txt

timed-out steps:
  step 6    run_command        305.80 ms  timed out after 300 ms
```

Malformed trace lines are counted and named by line number in the report, never silently dropped.

## Benchmark

Tool-call overhead through the full runtime path (registry lookup, policy gate, sandbox resolve, tool execution), 1000 calls each, release build:

```
anvil tool-call overhead, 1000 calls each, full runtime path
read_file    mean    13.91 us   p50    13.32 us   p95    15.58 us
list_dir     mean    10.45 us   p50     9.90 us   p95    10.69 us
```

`search_text` against a `grep -r` baseline on the same generated tree (200 files, 50 lines each, 500 matching lines), 100 runs each:

```
search_text over 200 files x 50 lines (500 matching lines), 100 runs, full runtime path
search_text  mean     3.44 ms   p50     3.41 ms   p95     3.67 ms
grep -r -l   mean     3.11 ms   p50     3.04 ms   p95     3.39 ms   (includes process spawn; search_text runs in-process)
```

Read that comparison honestly: grep is a mature, heavily optimized C program and it edges out this first search implementation even while paying process-spawn cost. The workloads also differ slightly — `grep -l` stops at the first match in each file, while `search_text` counts every matching line and returns line numbers. The point of the number is that in-process search through the full runtime path lands in the same few-milliseconds band as shelling out to grep, without leaving the sandbox.

Parallel groups against the sequential baseline, same steps with and without one shared group. Wall clock through the full runtime path, release build, on this development VM (shared vCPUs, so treat the CPU-bound row as contention-bound, not a hardware promise). Each figure is the median of five bench runs, each run itself the median of three plan executions:

```
parallel groups, wall clock, median of 3 runs, full runtime path
8 x sleep 0.2 sequential    1646.91 ms
8 x sleep 0.2 one group      215.66 ms   speedup 7.64x
8 x search_text over 200 files sequential      52.86 ms
8 x search_text over 200 files one group       22.97 ms   speedup 2.30x
```

Read the two rows differently. The sleep row is wait-bound: eight 200 ms waits overlap almost completely, and the per-run speedup stayed between 7.63x and 8.13x across all five bench runs. The search row is CPU-bound: eight concurrent scans contend for the same cores, and the per-run speedup ranged from 1.01x to 3.56x on this shared VM depending on neighbour load. Parallel groups pay off most when steps wait (commands, IO); for CPU-bound tools the gain is whatever the machine's spare cores allow, and the runtime adds no other overhead worth measuring at these scales.

Run it yourself: `cargo run --release --bin bench`. Numbers vary by machine; the runtime overhead sits in microseconds, far below model latency.

## Safety model

1. **Permission levels.** Every tool declares ReadOnly, Write, or Exec. The policy file allow-lists Write and Exec tools by name. Anything not listed is denied and recorded, never executed.
2. **Workspace confinement.** File tools resolve every path inside the workspace. Parent components, absolute escapes, and symlink escapes are rejected before any IO. `search_text` applies the same rule during its walk.
3. **Command limits.** `run_command` runs with a hard timeout (the child is killed) and capped stdout/stderr. The policy sets the ceiling; a step's `timeout_ms` can only tighten it.
4. **Trace everything.** Every step lands in the JSONL trace with its status and latency, including denials and timeouts. `anvil report` makes that audit readable.
5. **Parallelism changes timing, not authority.** A group only overlaps execution. Every step in a batch passes the same policy gate, sandbox, timeout, and trace as a sequential step, and the trace stays in step order so the audit reads the same either way.

## Tests

`cargo test` — 31 tests, all passing:

- permission denial (a denied write creates no file)
- allowed write then read round-trip
- path traversal rejection (`..`, nested `..`, absolute escape)
- traversal inside a plan is denied, not executed
- command timeout kills the child, returns fast, and records status `timeout`
- command output captured and capped with truncation flags
- JSONL trace writing, including unknown-tool records
- plan parse errors (bad JSON, empty steps, missing tool name, zero timeout)
- directory listing
- search_text: paths and line numbers, case-insensitive matching, one count per matching line
- search_text confinement: traversal denied, symlink escape skipped
- search_text caps: result truncation, binary and over-1 MiB files skipped and counted, empty query rejected
- per-step timeout: status and trace record, and the policy ceiling winning over a larger step value
- report: status counts, percentiles, slowest steps, denial reasons, malformed-line accounting, on both synthetic and real traces
- parallel groups: batch partitioning (consecutive same-group steps; a reused name after a barrier starts a new batch), empty group rejected as a plan error
- parallel execution: a batch completes every step, outcomes and trace stay in step-index order while the stream follows completion order, a failing or timed-out step does not stop its batch-mates, a denied step in a batch is recorded and creates no file, a barrier step observes the earlier batch's writes, and four parallel sleeps finish in well under half the sequential time
- streaming: the sink receives every step exactly once, the CLI `--stream` flag emits one trace JSON line per step with the trace file still ordered, and without the flag no trace JSON is printed

## Limits, stated honestly

- The plan is a static list. There is no model in the loop yet; a model adapter that produces the next step from the previous result is the next increment.
- `run_command` uses `sh -c`. It is confined by timeout, output cap, and working directory, but it is not an OS-level sandbox (no namespaces or seccomp yet). Treat Exec policy as a gate, not a jail.
- Per-step timeouts interrupt only `run_command`. File tools run to completion; they are bounded by size and scan caps instead.
- `search_text` is a literal scan, not an index. On very large trees it re-reads files on every call and stops at 5000 files; grep remains slightly faster on the benchmark tree.
- No `http_get` tool yet; it needs a TLS dependency decision and is planned.
- Trace args are hashed, not stored, by design. Debugging a run means re-running with the plan in hand.
- Parallel batches have no dependency graph beyond consecutive groups, and no write coordination: two `write_file` steps in one batch writing the same path race, and the last writer wins with no error. Keep same-path writes in different batches, separated by a barrier. CPU-bound tools in a batch contend for cores, so their speedup is bounded by the machine, as the benchmark row shows. A batch spawns one thread per step with no width cap; very wide batches pay thread-spawn cost per step.

## Roadmap

- Model provider adapters (streaming step generation from the trace so far)
- MCP client: call external MCP servers as tools, permission-mapped
- `http_get` with allow-listed hosts
- OS-level command sandboxing (namespaces on Linux)
- A bounded worker pool and dependency-aware scheduling beyond consecutive groups
- Companion Rust projects (tokenizers, data tools, small services) live in the **rustagent** repository; anvil stays the flagship runtime.

## License

MIT
