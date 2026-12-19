# anvil

Anvil: a fast, safe agent runtime in Rust.

Anvil executes an agent's plan (a list of tool calls) against a registry of tools. Every tool carries a permission level. Write and Exec calls pass a policy gate before they run. File tools cannot leave the workspace directory. Every step is traced to JSONL, ready for an eval scorer, and `anvil report` turns that trace into a readable summary.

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

- `src/plan.rs` — plan parsing and validation with clear errors, including per-step `timeout_ms`.
- `src/policy.rs` — permission levels (ReadOnly, Write, Exec) and the approval policy. ReadOnly always runs. Write and Exec run only when the tool is allow-listed.
- `src/sandbox.rs` — workspace confinement. `..` components, absolute escapes, and symlink escapes are rejected.
- `src/tools.rs` — the tool trait, argument specs, the registry, and the built-in tools: `read_file`, `write_file`, `list_dir`, `search_text`, `run_command` (timeout with kill, capped output).
- `src/runtime.rs` — the execution loop. Denied, failed, and timed-out steps are recorded; one bad step never aborts the plan.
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

Run it yourself: `cargo run --release --bin bench`. Numbers vary by machine; the runtime overhead sits in microseconds, far below model latency.

## Safety model

1. **Permission levels.** Every tool declares ReadOnly, Write, or Exec. The policy file allow-lists Write and Exec tools by name. Anything not listed is denied and recorded, never executed.
2. **Workspace confinement.** File tools resolve every path inside the workspace. Parent components, absolute escapes, and symlink escapes are rejected before any IO. `search_text` applies the same rule during its walk.
3. **Command limits.** `run_command` runs with a hard timeout (the child is killed) and capped stdout/stderr. The policy sets the ceiling; a step's `timeout_ms` can only tighten it.
4. **Trace everything.** Every step lands in the JSONL trace with its status and latency, including denials and timeouts. `anvil report` makes that audit readable.

## Tests

`cargo test` — 19 tests, all passing:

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

## Limits, stated honestly

- The plan is a static list. There is no model in the loop yet; a model adapter that produces the next step from the previous result is the next increment.
- `run_command` uses `sh -c`. It is confined by timeout, output cap, and working directory, but it is not an OS-level sandbox (no namespaces or seccomp yet). Treat Exec policy as a gate, not a jail.
- Per-step timeouts interrupt only `run_command`. File tools run to completion; they are bounded by size and scan caps instead.
- `search_text` is a literal scan, not an index. On very large trees it re-reads files on every call and stops at 5000 files; grep remains slightly faster on the benchmark tree.
- No `http_get` tool yet; it needs a TLS dependency decision and is planned.
- Trace args are hashed, not stored, by design. Debugging a run means re-running with the plan in hand.

## Roadmap

- Model provider adapters (streaming step generation from the trace so far)
- MCP client: call external MCP servers as tools, permission-mapped
- `http_get` with allow-listed hosts
- OS-level command sandboxing (namespaces on Linux)
- Parallel step execution for independent calls
- Companion Rust projects (tokenizers, data tools, small services) live in the **rustagent** repository; anvil stays the flagship runtime.

## License

MIT
