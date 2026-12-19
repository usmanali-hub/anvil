# anvil

Anvil: a fast, safe agent runtime in Rust.

Anvil executes an agent's plan (a list of tool calls) against a registry of tools. Every tool carries a permission level. Write and Exec calls pass a policy gate before they run. File tools cannot leave the workspace directory. Every step is traced to JSONL, ready for an eval scorer.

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
```

- `src/plan.rs` — plan parsing and validation with clear errors.
- `src/policy.rs` — permission levels (ReadOnly, Write, Exec) and the approval policy. ReadOnly always runs. Write and Exec run only when the tool is allow-listed.
- `src/sandbox.rs` — workspace confinement. `..` components, absolute escapes, and symlink escapes are rejected.
- `src/tools.rs` — the tool trait, argument specs, the registry, and the built-in tools: `read_file`, `write_file`, `list_dir`, `run_command` (timeout with kill, capped output).
- `src/runtime.rs` — the execution loop. Denied and failed steps are recorded; one bad step never aborts the plan.
- `src/trace.rs` — JSONL trace records: run id, step, tool, permission, args hash, status, latency. The shape mirrors what an agentbench-style scorer consumes.

Dependencies: `serde` and `serde_json` only. No async runtime; std threads and channels where needed.

## Quickstart

```bash
cargo build --release

# list tools and their permission levels
./target/release/anvil tools

# run the demo plan (step 4 tries a path traversal and gets denied)
mkdir -p /tmp/anvil-ws
./target/release/anvil run examples/plan.json \
  --workspace /tmp/anvil-ws \
  --policy examples/policy.json \
  --trace /tmp/anvil-ws/trace.jsonl
```

Demo output from an actual run:

```
step 0 write_file     ok               0.12 ms
step 1 read_file      ok               0.03 ms
step 2 list_dir       ok               0.03 ms
step 3 run_command    ok               5.71 ms
step 4 read_file      denied           0.00 ms  (path traversal rejected: ../outside.txt)

run-1797699827581: 5 steps, 4 ok, 1 denied, 0 failed, 5.97 ms total
```

## Benchmark

Tool-call overhead through the full runtime path (registry lookup, policy gate, sandbox resolve, tool execution), 1000 calls each, release build:

```
anvil tool-call overhead, 1000 calls each, full runtime path
read_file    mean    15.09 us   p50    13.58 us   p95    19.51 us
list_dir     mean    10.55 us   p50    10.07 us   p95    13.03 us
```

Run it yourself: `cargo run --release --bin bench`. Numbers vary by machine; the point is the runtime overhead sits in microseconds, far below model latency.

## Safety model

1. **Permission levels.** Every tool declares ReadOnly, Write, or Exec. The policy file allow-lists Write and Exec tools by name. Anything not listed is denied and recorded, never executed.
2. **Workspace confinement.** File tools resolve every path inside the workspace. Parent components, absolute escapes, and symlink escapes are rejected before any IO.
3. **Command limits.** `run_command` runs with a hard timeout (the child is killed) and capped stdout/stderr, both set in the policy.
4. **Trace everything.** Every step lands in the JSONL trace with its status and latency, including denials. A scorer can audit exactly what ran.

## Tests

`cargo test` — 9 tests, all passing:

- permission denial (a denied write creates no file)
- allowed write then read round-trip
- path traversal rejection (`..`, nested `..`, absolute escape)
- traversal inside a plan is denied, not executed
- command timeout kills the child and returns fast
- command output captured and capped with truncation flags
- JSONL trace writing, including unknown-tool records
- plan parse errors (bad JSON, empty steps, missing tool name)
- directory listing

## Limits, stated honestly

- The plan is a static list. There is no model in the loop yet; a model adapter that produces the next step from the previous result is the next increment.
- `run_command` uses `sh -c`. It is confined by timeout, output cap, and working directory, but it is not an OS-level sandbox (no namespaces or seccomp yet). Treat Exec policy as a gate, not a jail.
- No `http_get` tool yet; it needs a TLS dependency decision and is planned.
- Trace args are hashed, not stored, by design. Debugging a run means re-running with the plan in hand.

## Roadmap

- Model provider adapters (streaming step generation from the trace so far)
- MCP client: call external MCP servers as tools, permission-mapped
- `http_get` with allow-listed hosts
- OS-level command sandboxing (namespaces on Linux)
- Parallel step execution for independent calls
- Companion Rust projects (tokenizers, data tools, small services) live in the **rustagent** repository; anvil stays the flagship runtime.
