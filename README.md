# anvil

**Safe agent runtime in Rust | Policy gate, sandbox and trace on every tool step | 251 cargo tests**

By [Usman Ali](https://github.com/usmanali-hub) — Senior AI Engineer | Agents, RAG and evals in production · [Portfolio](https://usmanali-hub.github.io/Ai-portfolio/)

Anvil: a fast, safe agent runtime in Rust.

Anvil executes an agent's plan (a list of tool calls) against a registry of tools. Every tool carries a permission level. Write and Exec calls pass a policy gate before they run. File tools cannot leave the workspace directory. Consecutive steps that share a `group` name run in parallel on a bounded worker pool (policy `max_workers`, default 4); every other step is a sequential barrier. Or steps can declare `depends_on` ids: each step then runs once its dependencies complete ok, independent ready steps run in parallel on the same pool, and dependents of a step that did not complete ok are skipped with the reason traced. A step's args can reference the output of an earlier step it directly depends on, so a search step can hand its top hit's path to a read step and the read can hand its content to a write, all in one plan. A step may also declare retries: a failed or timed-out attempt is re-run after an exponential backoff, with the retry count and every delay clamped to caps in the operator's policy, so a model-written plan cannot retry forever. Every step is traced to JSONL, ready for an eval scorer, `--stream` prints each trace line live as its step completes, and `anvil report` turns the trace into a readable summary — per-tool outcome counts and latency aggregates, slowest steps with their share of the total, retry and backoff totals, a `--json` form, and `--compare` diffing a new trace against an old one so a regression between runs is a number. Before any of that, `anvil validate` dry-runs a plan against the policy — structural errors, unknown tools, steps the policy would deny, workspace-escaping paths, and values the policy would clamp — without executing a single step or creating a single file. And whatever a tool produces is held to the operator's stored-output cap (`max_output_bytes`, default 65536 bytes of compact JSON): over-cap output is truncated with a marker naming the original size and the cap, dependents referencing the step receive the truncated value, and the trace records the original size, the stored size, and whether it was cut, so a 10 MiB log read cannot silently blow up the run, the next step's args, or the caller's context. And the run as a whole can be held to a budget — policy `max_run_ms` (wall clock) and `max_tool_calls` (calls dispatched, retries included), both defaulting to `0` for no budget, tightened by a smaller plan declaration and never widened: a step dispatched after the budget is exhausted is recorded `skipped_budget` with reason `budget_exhausted`, dependents included, never silently dropped, and a retry the budget refuses does not run. And a run can checkpoint itself: `--checkpoint ckpt.jsonl` appends a flushed record per completed step (status, stored output, attempts), and a later `--resume ckpt.jsonl` skips the steps recorded `ok` — recorded `skipped_checkpoint`, their stored outputs feeding dependents — while every failed, denied, or skipped step re-runs through the same policy gate and sandbox, so a crash costs the step it interrupted, not the whole plan. And a step can fingerprint a workspace file without reading it into the plan: `hash_file` streams the file through a from-scratch, std-only SHA-256 in 64 KiB chunks and returns the hex digest and byte count, so a large or binary file costs constant memory and a 64-character output however big it is. And a step can be conditional: a `when` condition on a direct dependency's settled outcome — `{"step": "primary", "outcome": "not_ok"}`, `{"step": "probe", "output_contains": "ready"}`, or both — licenses that one dependency to have ended non-ok, so a fallback step runs when its primary failed or was denied while every other dependency must still complete ok; when the condition does not hold the step is recorded `skipped_condition` with reason `condition_false`, never silently dropped, and its dependents cascade as dependency skips unless their own `when` targets its skipped outcome. And a step can declare what its own tool output must look like to count as success: an `expect` expectation — `{"type": "object", "has_keys": ["path"], "output_contains": "ready"}` — is checked only when the tool succeeds, against the stored (capped) output dependents would receive, and a success whose output fails it is recorded `failed_expectation` with the output kept and every failed check named, dependents skipping as for any non-ok step while a fallback conditioning on `expectation_failed` (or `not_ok`) runs instead; it is never retried, because re-running the identical call to hope for a different output shape would repeat its side effects.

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

- `src/plan.rs` — plan parsing and validation with clear errors, including plan-level `max_run_ms`/`max_tool_calls` run-budget declarations, per-step `timeout_ms`, per-step `max_retries`/`retry_backoff_ms`, parallel `group` names, step `id`/`depends_on` dependency edges (unknown ids, duplicate ids, and cycles are rejected at load, the cycle named in order), output references in args (unknown, self, forward, dependency-less, and malformed references are rejected at load), per-step `when` conditions on a direct dependency's outcome (unknown, self, dependency-less, and malformed conditions are rejected at load the same way), and per-step `expect` output expectations (no test declared, empty or repeated keys, and `has_keys` beside a non-object type are rejected at load), plus the batch partitioning the runtime executes for plans without dependencies.
- `src/retry.rs` — per-step retry budgets: resolving a step's declared `max_retries`/`retry_backoff_ms` against the policy caps (clamped, never widened) and the deterministic exponential delay schedule, capped on every delay and saturating so a huge declared value cannot overflow.
- `src/refs.rs` — step result passing: the two reference spellings (typed `{"$from_step": "<id>", "path": "..."}` objects and `{{steps.<id>.output...}}` string templates), reference collection for plan validation, and substitution from completed steps' outputs at dispatch.
- `src/condition.rs` — conditional steps: the `when` condition on a direct dependency's settled outcome (an outcome word — `ok`, `failed`, `denied`, `timeout`, `unknown_tool`, `expectation_failed`, `skipped`, `not_ok`, with `skipped_checkpoint` counting as `ok` only — and/or an `output_contains` substring test over the named step's stored output), evaluated by the coordinator when that dependency settles. The language is deliberately tiny: one named dependency, one outcome, one substring, no expressions.
- `src/expect.rs` — output expectations: the `expect` a step declares on its own tool output (a JSON type word — `object`, `array`, `string`, `number`, `boolean`, `null` — required top-level object keys, and/or an `output_contains` substring over the stored output's compact JSON, every field present required to hold), checked only on tool success against the stored (capped) output. The language is deliberately tiny, in the `when` condition's style: one type, one key list, one substring, no expressions, no nested paths, no value equality.
- `src/policy.rs` — permission levels (ReadOnly, Write, Exec) and the approval policy. ReadOnly always runs. Write and Exec run only when the tool is allow-listed. The policy also carries the resource limits: command timeout, command capture cap (`output_cap_bytes`, per stream), stored-output cap (`max_output_bytes`, every tool), `max_workers`, the width of the parallel worker pool, the retry caps `max_retries_cap` and `max_backoff_ms`, and the run budget `max_run_ms`/`max_tool_calls` (both default `0`, no budget).
- `src/checkpoint.rs` — checkpoint and resume: the JSONL record per completed step (step index and id, tool, status, stored output, attempts), the writer that appends, flushes, and syncs each record as its step completes, and the loader that validates a resume file against the plan before anything executes — missing file, unknown step, and tool mismatch are errors, a corrupt final line (crash mid-write) is tolerated and its step re-runs, a corrupt earlier line is an error, and the last record per step wins.
- `src/budget.rs` — the plan-level run budget: resolving a plan's declared `max_run_ms`/`max_tool_calls` against the policy ceilings (clamped per axis, never widened; a plan `0` asking for no budget clamps to policy, only the operator's policy `0` means unlimited) and the live reservation state — wall-clock check plus an atomic dispatched-call count — that dispatch and retry attempts reserve against.
- `src/output.rs` — stored-output size limits: resolving a step's declared `max_output_bytes` against the policy cap (clamped, never widened), measuring an output's compact-JSON size without building the string, and truncating over-cap output structure-preservingly — longest strings cut to a common water level on UTF-8 boundaries, JSON escaping accounted, every cut ending with a marker naming the string's size, the whole output's size, and the cap.
- `src/sandbox.rs` — workspace confinement. `..` components, absolute escapes, and symlink escapes are rejected. `Sandbox::existing` opens a workspace read-only without creating it, which is how validation checks paths.
- `src/tools.rs` — the tool trait, argument specs, the registry, and the built-in tools: `read_file`, `hash_file` (streaming SHA-256, read-only), `write_file`, `list_dir`, `search_text`, `run_command` (timeout with kill, capped output).
- `src/sha256.rs` — SHA-256 (FIPS 180-4) implemented from scratch on std only, because the dependency budget is serde/serde_json: a streaming hasher holding one 64-byte block, fed in arbitrary chunks, pinned by the NIST vectors. Portable code, no SHA-NI or SIMD, and not a password hash.
- `src/runtime.rs` — the execution loop. Same-group batches run concurrently on a bounded worker pool of std threads (at most `max_workers` steps at once, outcomes collected over a channel); dependency plans run on a coordinator plus the same bounded pool, dispatching each step when its dependencies have all completed ok and skipping dependents of a step that did not; dispatch is also where output references are substituted from the completed outputs, so workers only ever see concrete args. A step that declares `max_retries` re-runs a failed or timed-out attempt on its worker after a backoff, inside the same dispatch, so dependents and batch-mates only ever see the final outcome. Every output a tool produces is held to the effective `max_output_bytes` cap before it is stored, so the summary and any dependent referencing the step see the truncated value, never the original. Dispatch is also where the run budget is reserved (batch steps in index order before workers start, ready dependency steps in ready order, retry attempts again after their backoff): a refused step is recorded `skipped_budget` with reason `budget_exhausted`, and dependents of a budget-skipped step cascade as budget skips. With checkpointing on, the coordinator/collecting thread appends each resolved step's checkpoint record, flushed and synced, before the stream sink fires; with resume, steps the checkpoint records `ok` are resolved up front as `skipped_checkpoint` — stored outputs seeded for reference substitution, dependents' counts decremented, no budget consumed, no new checkpoint record written — and everything else executes exactly as a fresh run. Conditional steps are decided by the coordinator when their named dependency settles: condition false resolves `skipped_condition` at once with no budget consumed, condition true dispatches once the remaining dependencies complete ok, through the same reference substitution, budget reservation, policy gate, and sandbox as any step. A step's `expect` expectation is checked on its worker when the tool succeeds, against the stored output after the cap: a failure records `failed_expectation` (output kept, reason traced, never retried) and dependents then skip or fall back through the ordinary dependency and condition rules, in every scheduling mode. Denied, failed, timed-out, and even panicking steps are recorded and never abort their batch-mates, their independent branches, or the plan. Trace records and run output stay ordered by step index; an optional sink receives each record in completion order for `--stream`.
- `src/trace.rs` — JSONL trace records: run id, step, tool, permission, args hash, status, latency, plus step `id` and `depends_on` on dependency-scheduled steps so a scorer can reconstruct the graph, `resolved_from` naming the steps whose outputs were substituted into a step's args (the args hash then covers the resolved args the tool saw), `attempts` listing every attempt of a retried step with its number, outcome, latency, and the backoff slept after it, `output_original_bytes`/`output_stored_bytes`/`output_truncated`/`output_cap_bytes` on every step that produced an output, so what the stored output cost and whether it was cut is in the audit, while the output itself never is, and `skip_reason: "budget_exhausted"` on a `skipped_budget` step the run budget refused, `skip_reason: "checkpoint"` on a `skipped_checkpoint` step a resumed checkpoint had already completed (latency 0, stored output never in the trace), a conditional step's `when` condition as authored, with `skip_reason: "condition_false"` on a `skipped_condition` step whose condition did not hold, and a step's `expect` expectation as authored, with `expectation_failure` naming every failed check on a `failed_expectation` step whose tool succeeded with the wrong output shape. The shape mirrors what an agentbench-style scorer consumes.
- `src/report.rs` — trace summarization for `anvil report`: steps by status, per-tool outcome counts (ok/denied/failed/timeout/skipped/unknown/other) and latency aggregates (total, share of total step latency, mean, p50, p95, p99, max), slowest steps with their share, denials and dependency skips with reasons, the steps fed by earlier outputs, retried steps with their attempts per step and the retry/backoff totals, output truncations with original and stored byte totals per tool and per run, budget skips, checkpoint skips, condition skips, and expectation failures counted per tool and per run, a JSON render, and `compare` diffing two reports (per-status and per-tool deltas, new minus old, tools only in one trace named).
- `src/validate.rs` — plan validation, the dry run behind `anvil validate` and the `validate_plan`/`validate_plan_text` library calls: structural errors reused from plan loading, unknown tools, predicted policy denials, workspace escapes in literal `path` arguments (through the same sandbox resolution the tools use, read-only), missing or mistyped arguments, retry/backoff/timeout/output-cap/budget clamps, literal content already over the output cap, and predicted budget exhaustion (`max_tool_calls` below the step count, retries that could spend past it, a finite `max_run_ms`) as warnings, conditional steps listed with their conditions as authored and steps with expectations listed with theirs (structure checked, outcome not predicted either way) and a warning on the reference trap — conditioning on a step ending non-ok while referencing its output, which can never resolve — plus the plan's shape (step count, scheduling mode, parallel width and depth, predicted denials, effective run budget and predicted budget skips). It executes nothing and creates nothing, not even the workspace.

Dependencies: `serde` and `serde_json` only. No async runtime; std threads and channels where needed.

## Tools

```
$ anvil tools
hash_file      read_only  SHA-256 digest (hex) and byte count of a file inside the workspace, streamed in chunks
list_dir       read_only  List entries of a directory inside the workspace
read_file      read_only  Read a UTF-8 text file inside the workspace
run_command    exec       Run a shell command in the workspace with a timeout and capped output
search_text    read_only  Search a literal string across text files under a workspace directory; returns matching paths and line numbers
write_file     write      Write a UTF-8 text file inside the workspace (creates parent dirs)
```

### search_text

Literal (not regex) search across the files under a workspace directory. Arguments: `query` (required), `path` (default workspace root), `case_insensitive` (default false), `max_results` (default 100, hard cap 1000). Each match returns the workspace-relative path, the 1-based line number, and the line text truncated to 200 characters. A line with several hits counts once.

Caps, all reported in the result: files over 1 MiB are skipped unread; binary files (NUL byte in the first 8 KiB, or invalid UTF-8) are skipped; symlinks that escape the workspace are skipped and symlinked directories are never followed; at most 5000 files are scanned per call. The result carries `total_matches`, `returned`, `truncated`, and the skip counts, so a caller can tell a complete answer from a capped one.

### hash_file

SHA-256 of a workspace file, for the many agent steps that need to know *whether a file changed* or *which version this is* without pulling its content into the plan, the output, or the model's context. Argument: `path` (required). Result:

```json
{"path": "notes/input.txt", "algorithm": "sha256",
 "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
 "bytes": 3}
```

Semantics, stated exactly:

- **Streamed, constant memory.** The file is read in 64 KiB chunks through the hasher (`src/sha256.rs`, FIPS 180-4 implemented from scratch on std only — the dependency budget stays serde/serde_json). A 10 MiB log and a 10 GiB image cost the same memory, and the stored output is the same small object either way, so `max_output_bytes` truncation never bites on a digest. Binary files hash fine; unlike `read_file` there is no UTF-8 requirement.
- **Read-only and confined like `read_file`.** Permission `read_only`, so it runs under the default policy with no allow-list. The path resolves through the same sandbox: `..`, absolute escapes, and symlink escapes are denied (status `denied`, never retried); a symlink staying inside the workspace hashes its target. `anvil validate` checks a literal `hash_file` path in the dry run exactly as it checks `read_file`, because the path check is generic over `path` arguments.
- **Failures are failures.** A missing file is `failed`; a directory (including `.`, the workspace root) is `failed` naming that it is a directory, and a non-regular file (fifo, device, socket) is `failed` rather than opened — hashing a fifo would block, and its byte stream is not a file's contents anyway. The byte count is the bytes actually read, so a file growing during the hash reports what was hashed, not a stale size from metadata.
- **The digest is data a dependent can use.** `{{steps.hash-input.output.sha256}}` embeds it in a later step's args (the example plan writes it to a digest file), and checkpoint/resume stores it like any other output, so a resumed run can compare a fresh hash against the checkpointed one to decide whether re-running is needed. The trace carries the step's status and latency, never the digest itself.

What `hash_file` does not do, stated plainly: SHA-256 only — no MD5/SHA-1 compatibility mode and no algorithm argument to negotiate one. It is a content fingerprint, not a password hash and not a MAC: no salt, no key, deliberately fast, so never hash passwords or secrets with it. The implementation is portable Rust with no SHA-NI or SIMD acceleration, and the benchmark below prices that honestly against `sha256sum` on a CPU with SHA extensions: about 5x slower, still well over 100 MiB/s, which for workspace files next to model latency is not the bottleneck — but for hashing gigabytes in a hot loop, shell out or use a hardware-backed crate. There is no incremental or partial hashing (no byte-range argument), no directory tree hash (hash the files, or `search_text`/`list_dir` first and hash what matters), and no caching: every call re-reads the file, so hashing the same unchanged file in ten steps reads it ten times.

`examples/hash-plan.json` is the runnable demo: write `abc`, hash it, write the digest out by reference.

### Per-step timeouts

A plan step may carry `timeout_ms`:

```json
{"tool": "run_command", "args": {"command": "sleep 2"}, "timeout_ms": 300}
```

For `run_command` the child is killed on expiry and the step is recorded with status `timeout` (in the run output, the summary counts, and the trace). The policy's `command_timeout_ms` stays a hard ceiling: the effective timeout is the smaller of the step value and the policy value, so a step can tighten its budget but never widen it past policy. `timeout_ms: 0` is a plan error. Other tools accept the field but run to completion under their own caps; only `run_command` can be interrupted today.

### Parallel groups and streaming trace

A step may carry a `group` name. Consecutive steps with the same group name form one parallel batch and run concurrently on a bounded worker pool (see below). A step without a group, or a change of group name, is a sequential barrier: it starts only after every earlier batch has finished, so it observes their effects (a read after a write batch sees the written files). The same name appearing again after a barrier starts a new batch. An empty or blank group name is a plan error; a group is allowed on any tool.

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

### Bounded worker pool

A batch does not spawn a thread per step. It runs on a pool of at most `max_workers` worker threads; steps beyond the pool width queue and start, in step-index order, as workers free up. The setting lives in the policy file, next to the other resource limits:

```json
{"allow_exec": ["run_command"], "allow_write": ["write_file"], "command_timeout_ms": 5000, "output_cap_bytes": 65536, "max_output_bytes": 65536, "max_workers": 4}
```

- **Default 4.** Omit `max_workers` and the pool is 4 wide.
- **`max_workers: 1` is sequential.** One worker pulls steps in index order, so a batch completes in index order with sequential wall-clock timing, exactly like ungrouped steps.
- **At or above the batch width, the pool is unbounded in effect:** every step starts at once, as batches did before the pool existed.
- **`max_workers: 0` is rejected** with an error naming the setting, both when the policy file loads and when the runtime starts. A plan cannot set the pool width; concurrency is an operator limit, and a plan must not widen its own pool.
- **Guarantees unchanged.** Outcomes and the trace file stay ordered by step index, the `--stream` sink still receives records in completion order, and a denied, failed, timed-out, or panicking step frees its worker for the next queued step instead of aborting the batch. Sequential barriers are untouched.
- **Latency accounting.** A step's `latency_ms` measures its execution once a worker picks it up, not its time in the queue. The run total is wall clock and includes queueing, so a queued step's wait shows up in the total, not in its own latency.

What the pool does not bound, stated plainly: it caps worker threads (and with them, concurrently running `run_command` children), not memory. Queued steps' arguments already sit in memory as part of the plan, and each running step can still hold up to its output cap. A hung step occupies its worker until it ends: a `run_command` step is cut off by its timeout, but the file tools run to completion, so a stuck file tool holds its worker indefinitely and the steps queued behind it wait. Workers are spawned per batch, not kept alive across batches, so a plan with many small batches pays a small thread-spawn cost per batch (at most `max_workers` threads). Dispatch is plain index order; there are no priorities.

### Dependency scheduling

A step may carry an `id`, and another step may list that id in `depends_on`. Declaring `depends_on` anywhere switches the whole plan from group/barrier scheduling to dependency scheduling: the graph decides order, and file order no longer implies execution order. A diamond — one root, two branches, one join:

```json
{"name": "deps-demo", "steps": [
  {"id": "write-input", "tool": "write_file",
   "args": {"path": "notes/input.txt", "content": "anvil schedules by dependency\n"}},
  {"id": "search-input", "tool": "search_text",
   "args": {"path": "notes", "query": "anvil"}, "depends_on": ["write-input"]},
  {"id": "list-notes", "tool": "list_dir",
   "args": {"path": "notes"}, "depends_on": ["write-input"]},
  {"id": "count-bytes", "tool": "run_command",
   "args": {"command": "wc -c notes/input.txt"},
   "depends_on": ["search-input", "list-notes"]}
]}
```

Semantics, stated exactly:

- **Ready means dependencies ok.** A step runs only when every step in its `depends_on` completed with status `ok`. Steps with no dependencies are roots and are ready at once. Independent ready steps run in parallel on the same bounded worker pool as groups (`max_workers` from the policy, default 4), dispatched in step-index order as workers free up. A chain of dependencies is therefore sequential by construction, whatever the pool width.
- **Validation before anything runs.** Duplicate step ids, a `depends_on` entry naming no step, the same dependency listed twice, a blank id, and dependency cycles are all plan errors at load time. A cycle error names the loop in dependency order, for example `dependency cycle: a -> b -> a`; a step depending on itself is a cycle of one.
- **Skip, don't abort.** If a dependency ends denied, failed, timed out, unknown-tool, or itself skipped, the dependent step is not run. It is recorded with status `skipped_dependency`, latency 0, and a detail naming the dependency and its status (for example `dependency 'write-input' ended with status failed; step not run`). Skips propagate transitively — a skipped step's dependents are skipped naming it — while independent branches keep running. The run summary counts skipped steps separately (`steps_skipped`, and `, N skipped` in the CLI summary line when N is above zero); they are never folded into the failed count.
- **One scheduling mode per plan.** Groups and `depends_on` cannot be mixed: if any step declares `depends_on`, a `group` name anywhere in the plan is a plan error, rejected rather than silently ignored. A plan with no `depends_on` anywhere behaves exactly as before, including failure isolation (a failed step does not stop later steps; skip semantics belong to dependency edges only).
- **Trace carries the graph.** Trace records for steps with an `id` or `depends_on` include both fields, so a scorer can reconstruct the DAG and check that every step ran only after its dependencies completed ok, or was skipped naming the one that did not. Steps without them omit the fields, so traces of older plans keep their exact shape. The trace file and run summary stay ordered by step index; `--stream` prints in completion order, with a skip printed when the skip is decided. `anvil report` gains a skipped-steps section when the trace contains any.
- **Latency accounting.** A step's `latency_ms` measures its execution once a worker picks it up, not its wait for dependencies or a free worker. The run total is wall clock and includes both waits.

What dependency scheduling does not do, stated plainly: the graph is static, fixed by the plan file. Steps cannot spawn new steps or add edges; passing results to dependents is the next section's job, and it rides on these edges. There are no priorities, and every edge requires ok — with one deliberate exception, the conditional step below, whose `when` licenses exactly its named dependency to have ended non-ok; a step's own retries (below) happen inside its dispatch, before its dependents see any outcome. Two independent steps writing the same path still race, last writer wins, exactly as in a parallel group; order same-path writes with a dependency edge. A hung step holds its worker as before, and now also holds every dependent behind it until it ends or times out.

`examples/deps-plan.json` is the runnable diamond above.

### Step result passing

A step's args may reference the output of an earlier step, so values flow through the plan instead of only through the workspace. One design, two spellings of the same reference. The object form takes a typed value — here the read step's path is the search step's top hit, extracted by path — and the template form embeds a value in a string:

```json
{"name": "refs-demo", "steps": [
  {"id": "write-input", "tool": "write_file",
   "args": {"path": "notes/input.txt",
            "content": "anvil passes results between steps\n"}},
  {"id": "search-input", "tool": "search_text",
   "args": {"path": "notes", "query": "anvil"}, "depends_on": ["write-input"]},
  {"id": "read-hit", "tool": "read_file",
   "args": {"path": {"$from_step": "search-input", "path": "matches.0.path"}},
   "depends_on": ["search-input"]},
  {"id": "write-summary", "tool": "write_file",
   "args": {"path": "notes/summary.txt",
            "content": "matches: {{steps.search-input.output.total_matches}}\n{{steps.read-hit.output.content}}"},
   "depends_on": ["search-input", "read-hit"]}
]}
```

Semantics, stated exactly:

- **Object form keeps the type.** An argument value that is exactly `{"$from_step": "<id>"}` is replaced by that step's whole output JSON value; adding `"path": "matches.0.path"` extracts a field first (dot-separated segments; a numeric segment indexes an array, any other segment is an object key). The extracted value keeps its JSON type: a string stays a string, a number stays a number, an object or array is substituted as-is. A reference object may sit anywhere a value may sit, nested in objects and arrays. `$from_step` is a reserved key: any object carrying it is read as a reference, and only `path` may accompany it.
- **Template form builds a string.** `{{steps.<id>.output.<path>}}` inside a string inserts the referenced value: a string raw, any other JSON value as compact JSON (a number plainly, an object or array without spaces). `{{steps.<id>.output}}` with no path inserts the whole output the same way, which is the whole-output-as-string form. A template always produces a string, even when it is the entire argument value; use the object form when the type must survive. There is no escape for a literal `{{`: it always starts a template, and a malformed or unclosed template is a plan error.
- **Direct dependency, earlier in the file.** A step may reference only a step listed in its own `depends_on` — a direct edge, not merely a transitive one — and that step must appear earlier in the plan file, even though a bare `depends_on` may point at a later step. Unknown ids, self-references, forward references, references without the edge, and malformed references are all plan errors at load time, each naming the step and the id. The direct edge is what guarantees the referenced step completed `ok` before the referencing step is dispatched, and makes the trace name the step that actually fed it.
- **Substitution at dispatch, never a placeholder.** When a step becomes ready, the coordinator substitutes its references from the completed `ok` outputs and hands the worker concrete args. If a referenced step ended denied, failed, timed out, unknown, or skipped, the referencing step is skipped through the ordinary dependency rule, with the reason traced, and never runs. If the referenced step completed `ok` but the path does not exist in its output (for example `matches.0.path` after a search with no matches), the step is recorded `failed` naming the path and the step, latency 0, without running, and its dependents skip as for any non-ok step.
- **Policy and sandbox unchanged.** Substitution happens before the policy gate and the tool, so a substituted value passes exactly the checks a literal would: a referencing `write_file` step is still denied when write is not allow-listed, and a referenced path of `../outside.txt` is still denied by the sandbox. Result passing moves data; it grants no authority.
- **Trace names the feed, not the data.** A step whose args were built from earlier outputs carries `resolved_from` in its trace record (and in the run summary), the feeding step ids deduplicated in first-use order, without dumping the outputs themselves into the trace. Its `args_hash` is the hash of the resolved args the tool actually saw. Steps that ran on literal args, and steps that never ran, omit the field, so older traces keep their exact shape. `anvil report` gains a steps-fed-by-earlier-outputs section when the trace contains any.

What result passing does not do, stated plainly: outputs are held in memory for the whole run, because any later step may reference any earlier dependency, and each substituted value is cloned into the referencing step's args, so a large output referenced by many steps is copied many times. There are no streaming references: a step consumes a completed output whole, never a partial or in-progress one. The path syntax is field and index segments only — no wildcards, filters, or expressions — and there is no default value for a missing path; missing means the step fails without running. References cannot appear in group/barrier plans, because the required `depends_on` edge switches the plan to dependency scheduling.

`examples/refs-plan.json` is the runnable demo above.

### Per-step retries with backoff

A step may declare `max_retries` (extra attempts after the first) and `retry_backoff_ms` (the base delay before the first retry). A flaky command that fails twice and then succeeds, with a dependent waiting on its final outcome:

```json
{"name": "retry-demo", "steps": [
  {"id": "flaky", "tool": "run_command",
   "args": {"command": "n=$(cat counter.txt 2>/dev/null || echo 0); n=$((n+1)); echo $n > counter.txt; if [ $n -lt 3 ]; then echo \"attempt $n: not ready\" >&2; exit 1; fi; echo \"attempt $n: ready\""},
   "max_retries": 3, "retry_backoff_ms": 50},
  {"id": "announce", "tool": "write_file",
   "args": {"path": "notes/result.txt",
            "content": "the flaky step recovered: {{steps.flaky.output.stdout}}"},
   "depends_on": ["flaky"]}
]}
```

Semantics, stated exactly:

- **Policy caps both numbers, by clamping.** The policy carries `max_retries_cap` (default 3) and `max_backoff_ms` (default 5000). The effective retry count is the smaller of the step's `max_retries` and the cap; the base backoff is the smaller of the step's `retry_backoff_ms` (default 100 when retries are declared without one) and `max_backoff_ms`. Clamping, not rejection, matching the per-step `timeout_ms` ceiling: a step can tighten its retry budget, never widen it past policy, and a plan that asks for 10 retries under a cap of 3 still runs, with 3. `max_retries_cap: 0` disables retries for every step; `max_backoff_ms: 0` makes every retry immediate. A `retry_backoff_ms` without `max_retries` is inert: it does not imply a retry.
- **Exponential, capped, deterministic.** The delay before retry `k` is `retry_backoff_ms * 2^(k-1)`, capped at `max_backoff_ms` on every delay, computed with saturating arithmetic. There is no jitter, deliberately: runs are reproducible and the trace's recorded delays are exactly what was slept. The cost is synchronised retries — steps that fail together wake together.
- **Only failure is retried.** A failed attempt (a tool error, or a `run_command` nonzero exit) and a timed-out attempt are retried; a panicking tool counts as a failure and may be retried. A permission denial (policy gate or sandbox), an unknown tool, and bad arguments are never retried, because the same attempt with the same args would end the same way. A skipped step never runs, so it is never retried either, whatever `max_retries` it declares.
- **A nonzero exit is a failure.** `run_command` records a nonzero exit (or termination by signal) as status `failed`, with the captured `exit_code`, `stdout`, and `stderr` kept as the step's result, so no output is lost by calling it a failure; the trace detail names the exit code and never carries the output. This is what lets dependents skip after a failed command and retries apply to it. A command whose nonzero exit is expected data (a grep with no match) should say so in the shell: `grep ... || true`.
- **Dependents wait for the final outcome.** Retries happen inside the step's dispatch, on its worker, backoff sleep included. A success on any attempt unblocks dependents exactly as a first-attempt success does; exhausting the retries fails the step and skips its dependents transitively, with the usual traced reasons. In a parallel group the retrying step holds its worker through the backoff, so steps queued behind it wait while batch-mates on other workers proceed. The same args are used on every attempt: references are not re-resolved and the model is not re-asked.
- **Every attempt is traced.** A step that took more than one attempt carries `attempts` in its trace line and in the run summary: one record per attempt with its 1-based number, outcome status, latency, the backoff slept after it, and the failure detail. The line's own status, result, and detail are the final attempt's, and its `latency_ms` covers all attempts plus the backoff between them, so the step's cost is never understated. A single-attempt step omits the list, so older traces keep their exact shape. The CLI marks a retried step with `(N attempts)` and counts retried steps in the summary line; `anvil report` gains a retried-steps section showing the attempts per step and each attempt's outcome. The summary also carries `steps_retried` (steps that took more than one attempt, also counted under their final status).

What retries do not do, stated plainly: they repeat side effects. A retried `write_file` writes again and a retried command runs again, so idempotency is the plan author's problem; the runtime cannot know whether the first attempt half-applied. There is no overall step deadline: each attempt gets the step's full `timeout_ms`, so a step's worst case is `(max_retries + 1)` timeouts plus the backoff schedule, bounded by the policy caps but not by a single budget. Attempts are not streamed live: `--stream` fires once, at the final outcome, so a step sleeping through a long backoff is invisible in the stream until it ends (the trace line then shows every attempt). And a retry re-runs the identical call, so it only helps transient failures; a deterministic failure burns its attempts and backoff before failing exactly as it would have at once.

`examples/retry-plan.json` is the runnable demo above, with the dependent writing the recovered command's stdout by reference.

### Plan validation (dry run)

`anvil validate` checks a plan against a policy without executing any step, so a model-written plan can be gated before it touches the workspace — in CI, or by the caller that generated it. The example plan asks for more timeout, retries, and backoff than the example policy allows:

```bash
mkdir -p /tmp/anvil-validate-ws
./target/release/anvil validate examples/validate-plan.json \
  --workspace /tmp/anvil-validate-ws \
  --policy examples/policy.json
```

```
anvil validate: examples/validate-plan.json
plan 'validate-demo': 3 steps, scheduling dependency, parallel width 1 (effective 1 on max_workers 4), depth 3
steps by permission: 1 read_only, 1 write, 1 exec, 0 unknown tool
predicted denials: 0

errors:
  (none)

warnings:
  step 2 (count-bytes) run_command [timeout_clamped] timeout_ms 60000 exceeds policy command_timeout_ms 5000; the effective timeout would be 5000 ms
  step 2 (count-bytes) run_command [retry_clamped] max_retries 10 exceeds policy max_retries_cap 3; the step would run with at most 3 extra attempt(s)
  step 2 (count-bytes) run_command [backoff_clamped] retry_backoff_ms 60000 exceeds policy max_backoff_ms 5000; the base delay, and every exponential delay after it, would be capped at 5000 ms

result: OK - 0 error(s), 3 warning(s); nothing was executed
```

Exit code 0, and `/tmp/anvil-validate-ws` is still empty afterwards. Semantics, stated exactly:

- **Errors are steps that would not run as written.** Structural errors (duplicate ids, unknown dependencies, dependency cycles, malformed or unlicensed output references, mixed group/dependency scheduling, malformed JSON), unknown tools, steps the policy gate would deny (Write or Exec not allow-listed), literal `path` arguments that escape the workspace (`..` components, absolute paths outside it, symlink escapes when the workspace exists), and missing or mistyped required arguments. Any error exits 1. The structural check is the plan loader's own validation, reused; unlike loading, which stops at that first structural error, validation still reports the per-step findings in the same pass, so one run shows several fixes at once.
- **Warnings are steps that would run, but not exactly as declared.** Every clamp the runtime would apply silently is named with both numbers: `max_retries` above `max_retries_cap`, a `retry_backoff_ms` base above `max_backoff_ms` (and a later exponential delay that would hit the cap even when the base fits), and a `run_command` `timeout_ms` above `command_timeout_ms`. Also warnings: a step `max_output_bytes` above the policy cap or `0` asking for no cap (clamped to policy; only the operator disables the cap), a plan `max_run_ms`/`max_tool_calls` above the policy budget or `0` asking for no budget (clamped likewise), predicted budget exhaustion (`max_tool_calls` below the step count, with the predicted skip count; declared retries that could spend past the cap; a finite `max_run_ms`, with how many steps it refuses a runtime outcome), a literal `write_file` `content` already larger than the effective output cap (the write writes it whole — the cap limits stored output, not the file — but reading it back or passing it by reference would truncate it), a `retry_backoff_ms` without `max_retries` (inert, implies no retry), argument names the tool does not take and mistyped optional arguments (both ignored at runtime, so a typo fails silently without this), policy allow-list entries naming an unknown tool or a tool of the wrong permission level (no effect), and values that cannot be checked statically (below). Warnings alone exit 0, matching the runtime: an over-asking plan still runs, with the operator's budget.
- **The summary is the plan's shape.** Step count, scheduling mode, steps by permission level, predicted denials (steps that would be recorded `denied` without running, as far as that is knowable statically — a step denied both by the gate and by the sandbox counts once, as it would be denied once), and parallel width and depth. For a dependency plan, depth is the longest dependency chain and width is the largest number of steps at one dependency level; for a group plan, depth is the number of batches (a barrier step is a batch of one) and width is the largest batch; a sequential plan is width 1, depth equal to its step count. Effective parallelism is the width capped by the policy `max_workers`. An invalid dependency graph (cycle, unknown or duplicate ids) reports width and depth 0, because no honest shape exists.
- **Nothing is executed and nothing is created.** No tool runs, no process spawns, no file is written, and the workspace directory itself is not created: if it does not exist yet, path checks are lexical (`..` and absolute-path checks against where the workspace would be), symlink escapes cannot be checked, and the report says so as a warning. `--workspace` defaults to the current directory, as with `run`; `--policy` defaults to the deny-write-and-exec policy. `--json` prints the same report as JSON (issues carry severity, kind, step, id, tool, and message) for a caller gating on it. The library form is `validate_plan` on a parsed plan or `validate_plan_text` on plan JSON, with the workspace optional (`None` checks paths lexically only, and an absolute path is then an unverifiable warning rather than a judged escape).

What validation cannot do, stated plainly: it cannot predict runtime failures. A file that does not exist yet, a command that exits nonzero, a search with no matches feeding a `matches.0.path` reference, a step timing out, or a dependency failing and skipping its dependents are runtime outcomes, not validation findings. Values substituted from earlier steps' outputs are runtime data: the reference's shape and licensing are checked structurally, but what it will contain — a path, a type, a missing field — is reported as unverifiable, and the substituted value passes the same policy gate, sandbox, and argument checks at dispatch, so a referenced `../outside.txt` is still denied then. Validation also reads the workspace as it is now: a symlink created after validation, or a file deleted before the run, changes what the run sees. A clean validation means the plan is sound against the policy and the current workspace, not that the run will succeed.

### Trace report depth and run comparison

`anvil report <trace.jsonl>` aggregates the whole trace, not just its latencies. Per tool it counts outcomes — ok, denied, failed, timeout, skipped, plus unknown-tool and any unrecognized status counted as `other`, never dropped — and latency: total, share of the total step latency, mean, p50, p95, p99, max. Retries aggregate per tool and per run (extra attempts beyond the first, backoff slept), budget skips count per tool and per run with each refused step named, and so do output truncations: steps cut to fit `max_output_bytes`, with original and stored byte totals, a truncated-outputs section naming each cut step's sizes and cap, and truncation and budget-skip deltas in comparisons. Traces from before output accounting read as no truncations and render exactly as before. The slowest steps carry their share of the total, ties keep trace order, `--slowest N` sizes that list (default 5), and the header names the trace's run ids, so an appended trace file holding two runs says so instead of pretending to be one. `--json` prints the same numbers machine-readable for a caller gating on them.

`anvil report <new.jsonl> --compare <old.jsonl>` diffs two runs. Every delta is new minus old and the header says which trace is which, so the signs cannot be read backwards. Two generated 10,000-step traces (same shape, the new one's latencies scaled 1.1x) compare as:

```
anvil trace comparison: /tmp/anvil-new.jsonl (new) vs /tmp/anvil-old.jsonl (old)
steps: 10000 -> 10000 (+0)
total step latency: 493744.70 ms -> 553010.48 ms (+59265.78 ms, +12.0%)
retries: 400 -> 400 (+0), backoff 30000 ms -> 30000 ms

steps by status (old -> new):
  denied         303 -> 296 (-7)
  failed         440 -> 410 (-30)
  ok             8958 -> 9007 (+49)
  skipped_dependency 99 -> 95 (-4)
  timeout        200 -> 192 (-8)

per-tool deltas (new - old):
  tool            count     ok denied failed timeout skipped retries    total ms     mean ms      p95 ms
  list_dir           +0    +24    -19     -2     -8     +5      +0    +9792.70       +4.90       +9.48
                 mean 50.06 -> 54.96 ms (+9.8%), p95 94.80 -> 104.28 ms (+10.0%)
  ...
```

Semantics, stated exactly:

- **Outcome counts split the count.** Each tool's ok + denied + failed + timeout + skipped + unknown + other equals its step count. The ok rate counts denied and skipped steps against the tool: they are steps the plan asked for that produced no result.
- **Latency covers every step of the tool.** A denied or skipped step contributes its recorded latency (normally 0), so per-tool totals sum to the report's total step latency and shares sum to 100%. Totals and shares are of summed step latency: a parallel run's wall clock is smaller than that sum because steps overlap, and the trace carries no timestamps, so no wall-clock figure is invented.
- **Comparison is pure arithmetic on two summaries.** Per-status and per-tool deltas (count, ok, denied, failed, timeout, skipped, retries, total/mean/p95 latency), tools present in only one trace named and still given a delta row from zero, malformed-line counts on both sides, and each side's slowest step. A percent delta against an old value of zero is refused — printed `n/a (was 0)`, `null` in JSON — because a percent of nothing is not a number. `--compare --json` emits both reports in full plus the delta rows, so CI can fail on a p95 regression without parsing text.
- **The library form** is `summarize` / `compare` (also re-exported at the crate root), with `render`, `render_json`, `render_comparison`, and `render_comparison_json`. Comparing costs no re-read: both sides are already summarized.

What the report cannot do, stated plainly: it aggregates what the trace recorded and nothing else. Args are hashed in the trace, so there is no per-argument breakdown; there are no timestamps, so no timeline, no wall clock, and no "when did it slow down" — only totals, percentiles, and the slowest steps. Percentiles are nearest-rank over the tool's steps, so on a tool with three steps p95 is just its slowest step; the count column is right there to judge that by. Comparison aligns tools and statuses, not steps: two traces of different plans compare as aggregates, and a step-level diff is the caller's job with the JSON form.

### Output size limits

Every tool output is held to a stored-size cap before it is kept. The cap lives in the policy as `max_output_bytes`, measured in bytes of the output's compact JSON serialization. A command that prints 5000 bytes under a step cap of 300, with a dependent saving what it received:

```json
{"name": "output-demo", "steps": [
  {"id": "generate", "tool": "run_command",
   "args": {"command": "head -c 5000 /dev/zero | tr '\\0' x"},
   "max_output_bytes": 300},
  {"id": "save", "tool": "write_file",
   "args": {"path": "notes/captured.txt",
            "content": "{{steps.generate.output.stdout}}"},
   "depends_on": ["generate"]}
]}
```

```
step 0 run_command    ok               6.19 ms  (output truncated: 5089 -> 300 bytes)
step 1 write_file     ok               0.10 ms

run-1798393199594: 2 steps, 2 ok, 0 denied, 0 failed, 0 timeout, 1 truncated, 6.72 ms total
```

and `notes/captured.txt` ends with the marker the cut left in the value the dependent received:

```
[anvil: output truncated; this string was 5000 bytes, whole output was 5089 bytes, cap 300 bytes]
```

Semantics, stated exactly:

- **Operator cap, step may only tighten.** `max_output_bytes` in the policy defaults to 65536 when absent. `0` in the policy means no cap: an explicit operator opt-out. A step may declare its own `max_output_bytes`; the effective cap is the smaller of the step's value and the policy's, so a step can ask to store less of its output but never more than the operator allows, and a step declaring `0` (asking for no cap) is clamped to the policy value like any other over-ask. This is the `max_workers`/`timeout_ms` precedent: output size is an operator resource decision, and a model-written plan must not raise its own budget. `anvil validate` warns on a declaration the policy would clamp, with both numbers.
- **Distinct from command capture.** `output_cap_bytes` (also default 65536) caps each `run_command` stream at capture time, inside the tool. `max_output_bytes` caps the stored result of every tool after it returns — `read_file` content, `search_text` matches, `list_dir` entries, a command's whole result object. Both apply; the stored bound is whichever bites first.
- **Structure-preserving truncation.** An output at or under the cap is stored unchanged. Over the cap, the longest strings in the value are cut to a common water level and small strings (paths, names) are kept whole, so fields a dependent references still exist and two large fields share the cut instead of the first starving the second. Every cut string ends with a marker naming that string's original byte count, the whole output's original byte count, and the cap, so truncated data cannot be mistaken for complete data. Cuts land on UTF-8 character boundaries (a multi-byte character is kept whole or dropped whole, never split, no replacement character) and account for JSON string escaping, so the stored serialization is at or under the cap whenever the structure plus the markers fit in it.
- **Dependents receive the truncated value.** The stored value is what the run summary carries and what `$from_step`/`{{steps...}}` references substitute, marker included. There is no path back to the original: a dependent that needs the tail of a large output must raise the cap (operator) or re-read a narrower slice. Tool-reported counts inside the output still tell the truth about the original — a truncated `read_file` result keeps `bytes` as the file's true size beside its cut `content`.
- **Trace and report carry the accounting.** Every step that produced an output records `output_original_bytes`, `output_stored_bytes`, `output_truncated`, and `output_cap_bytes` (the effective cap, `0` for no cap) in its outcome and trace line; the output itself is never traced. Steps that produced none (denied, skipped, unknown tool, timeout) omit the fields. The CLI marks a truncated step with both sizes and counts truncated steps in the summary line; `anvil report` aggregates truncations and original/stored byte totals per tool and per run, names each cut step, and diffs truncation counts in `--compare`. On a retried step the accounting describes the final attempt's output, the one stored; a failed command's kept output is capped and counted the same way.
- **Validation warns where it can know.** Beyond the clamp warning, a literal `write_file` `content` larger than the effective cap warns as `output_truncation_likely`: the write itself writes the content whole (the cap limits stored tool output, not the file), but reading it back or passing it by reference would truncate it, and that is knowable before anything runs. Referenced or templated content is runtime data and is not judged.

What the cap does not do, stated plainly: it bounds the stored output, not the tool's own work while producing it. `read_file` still reads the whole file into memory before the cap applies, and a command's capture is bounded by `output_cap_bytes`, not by this cap, so peak memory during a step can exceed `max_output_bytes`; what the cap guarantees is what is kept, passed on, and paid for downstream. Measuring every output is a linear scan of its strings, paid even at cap `0` because the trace records the sizes either way (the benchmark below puts a number on it). Two shapes cannot fit any cap and say so instead of pretending: a cap smaller than the structure plus its markers stores the markers anyway — the marker is never cut, because it carries the counts — with the true stored size recorded, so the excess is visible in the trace; and an output with no strings to cut (a huge array of numbers) is replaced by a preview wrapper object carrying `truncated`, `original_bytes`, `max_output_bytes`, and a cut JSON preview, so dependents referencing its fields will not find them. Array-heavy outputs with many small strings (a huge `list_dir`) are cut by shortening those strings to the water level, not by dropping entries; entry-dropping is not implemented.

`examples/output-plan.json` is the runnable demo above.

### Run budget

The per-step limits bound one step; none bounds the run. The policy therefore carries a run budget: `max_run_ms`, a wall-clock budget for the whole run, and `max_tool_calls`, a cap on tool calls dispatched. A plan may declare either at the top level to tighten the budget for itself. The example plan budgets itself to three tool calls; the join step and its dependent are over budget:

```json
{"name": "budget-demo", "max_tool_calls": 3, "steps": [
  {"id": "write-input", "tool": "write_file",
   "args": {"path": "notes/input.txt", "content": "anvil budgets the whole run\n"}},
  {"id": "search-input", "tool": "search_text",
   "args": {"path": "notes", "query": "anvil"}, "depends_on": ["write-input"]},
  {"id": "list-notes", "tool": "list_dir",
   "args": {"path": "notes"}, "depends_on": ["write-input"]},
  {"id": "count-bytes", "tool": "run_command",
   "args": {"command": "wc -c notes/input.txt"},
   "depends_on": ["search-input", "list-notes"]},
  {"id": "never-runs", "tool": "write_file",
   "args": {"path": "notes/never.txt", "content": "over budget\n"},
   "depends_on": ["count-bytes"]}
]}
```

```
step 0 write_file     ok               0.58 ms
step 1 search_text    ok               0.11 ms
step 2 list_dir       ok               0.06 ms
step 3 run_command    skipped_budget     0.00 ms  (budget_exhausted: max_tool_calls 3 reached (3 tool calls dispatched); step not run)
step 4 write_file     skipped_budget     0.00 ms  (budget_exhausted: dependency 'count-bytes' was skipped because the run budget was exhausted; step not run)

run-1798479840117: 5 steps, 3 ok, 0 denied, 0 failed, 0 timeout, 2 budget-skipped, 3.84 ms total
```

Exit code 1, because the plan did not finish, and `notes/never.txt` was never written. Semantics, stated exactly:

- **Operator budget, plan may only tighten.** `max_run_ms` and `max_tool_calls` in the policy both default to `0`, meaning no budget: unlike the other caps there is no finite default, because a runtime that silently cut long plans off at an invented deadline would break legitimate work; the operator opts in. A plan may declare `max_run_ms` and/or `max_tool_calls` at the top level; the effective budget is the smaller value per axis, so a plan can ask to finish sooner or call fewer tools but never run longer than the operator allows, and a plan declaring `0` (asking for no budget) is clamped to the policy value. Only the operator sets `0` in the policy and means unlimited. `anvil validate` warns on a declaration the policy would clamp, with both numbers.
- **Checked at dispatch, never silently dropped.** The clock starts when the run starts. A step dispatched at or after `max_run_ms` has elapsed, or after `max_tool_calls` calls have been dispatched, is not run: it is recorded with status `skipped_budget`, skip reason `budget_exhausted` in the outcome and the trace, latency 0, and a detail naming the limit that bit and the numbers (`max_tool_calls 3 reached (3 tool calls dispatched)`, `max_run_ms 500 ms elapsed (612 ms since run start)`). The run summary counts them separately (`steps_budget_skipped`, and `, N budget-skipped` in the CLI summary line), never folded into failed or into dependency skips, and carries the effective budget and `tool_calls_dispatched`. The CLI exits nonzero when any step was budget-skipped, so a cut-short run does not read as success. With no budget set, behaviour and trace shape are exactly as before.
- **Deterministic slots.** Reservation order is decided before workers race: batch steps reserve in step-index order before the batch starts, ready dependency steps in ready order, sequential steps in plan order. Which steps of a parallel batch get the remaining tool-call slots is therefore the earliest indices, every run. The wall-clock check reads the moment of dispatch.
- **Dependents cascade as budget skips.** A dependent of a budget-skipped step is itself `skipped_budget` with reason `budget_exhausted`, its detail naming the dependency, transitively — the budget never un-exhausts, so no dependent can become runnable again, and the traced reason stays the root cause. Independent branches already dispatched keep running; independent steps not yet dispatched are refused at their own dispatch like any other. A dependent of a step that failed for another reason still skips as `skipped_dependency`, unchanged.
- **Retries pay too.** A retry attempt is another tool call and reserves budget again after its backoff, so a wall-clock budget that elapsed during the sleep also refuses it. A refused retry does not run; the step keeps its last attempt's outcome with a `budget_exhausted: ...; retry N not run` note appended to its detail. Denied and unknown-tool steps consume a tool-call slot — they were dispatched, and counting only executed calls would let a plan probe the policy gate for free. A step whose output references cannot be resolved consumes no slot: it was never dispatched.
- **Validation predicts what arithmetic can.** `anvil validate` reports the effective budget and `predicted_budget_skips`: `max_tool_calls` below the step count warns that at least that many steps would be `skipped_budget` if every step becomes ready and succeeds first try (a dependency skip can lower the budget-skip count, spent retries can raise it). A cap that covers every step once but not the declared retries warns as possible exhaustion with the worst-case call count. A finite `max_run_ms` warns that steps dispatched after it elapses would be refused, with how many a runtime outcome validation cannot time. All are warnings: an over-long plan still runs, with the operator's budget.
- **Report aggregates budget skips.** `anvil report` counts `skipped_budget` per tool and per run (`budget_skipped` / `budget_skipped_steps` in JSON), names each refused step with its detail in a budget-skipped section, and diffs budget-skip counts in `--compare`, per tool and per run. Traces without budget skips render exactly as before, and a budget skip is recognised by its status alone, so older traces aggregate too.

What the budget does not do, stated plainly: it does not preempt. A step already dispatched — running, queued on the worker pool behind other steps, or sleeping through a retry backoff — finishes or times out under its own `timeout_ms`; the budget bounds when new work may start, not when in-flight work must stop, so a run can exceed `max_run_ms` by its longest in-flight step (the benchmark below shows a 500 ms budget producing a 612 ms run, the third sleep finishing past it). There is no cost or token budget: `max_tool_calls` counts calls, not what a call costs, and a single expensive command inside its timeout is one call. The wall clock is the run's own elapsed time, including queueing and backoff; it is not CPU time, so a run starved of cores spends its budget waiting.

`examples/budget-plan.json` is the runnable demo above.

### Checkpoint and resume

A long plan that crashes at step 40 should not re-run steps 1 to 39. `--checkpoint <file>` appends one JSONL record per completed step, flushed and synced as the step finishes; `--resume <file>` loads that file on a later run and skips what already completed `ok`. The example plan writes an input, counts its bytes, and writes a summary fed by the count step's output:

```bash
mkdir -p /tmp/anvil-ckpt
./target/release/anvil run examples/checkpoint-plan.json \
  --workspace /tmp/anvil-ckpt \
  --policy examples/policy.json \
  --trace /tmp/anvil-ckpt/trace.jsonl \
  --checkpoint /tmp/anvil-ckpt/ckpt.jsonl
```

```
step 0 write_file     ok               0.12 ms
step 1 run_command    ok               5.50 ms
step 2 write_file     ok               0.13 ms

run-1798565636568: 3 steps, 3 ok, 0 denied, 0 failed, 0 timeout, 6.47 ms total
```

The checkpoint file holds one record per step, stored output included:

```
{"step":0,"id":"write-input","tool":"write_file","status":"ok","output":{"bytes_written":38,"path":"notes/input.txt"},"attempts":1}
{"step":1,"id":"count-bytes","tool":"run_command","status":"ok","output":{"exit_code":0,"stderr":"","stderr_truncated":false,"stdout":"38 notes/input.txt\n","stdout_truncated":false},"attempts":1}
{"step":2,"id":"write-summary","tool":"write_file","status":"ok","output":{"bytes_written":51,"path":"notes/summary.txt"},"attempts":1}
```

Delete the summary and resume, appending to the same checkpoint file. Nothing re-runs — the summary stays deleted — and the exit code is still success:

```bash
rm /tmp/anvil-ckpt/notes/summary.txt
./target/release/anvil run examples/checkpoint-plan.json \
  --workspace /tmp/anvil-ckpt \
  --policy examples/policy.json \
  --trace /tmp/anvil-ckpt/trace.jsonl \
  --resume /tmp/anvil-ckpt/ckpt.jsonl \
  --checkpoint /tmp/anvil-ckpt/ckpt.jsonl
```

```
step 0 write_file     skipped_checkpoint     0.00 ms  (checkpoint: completed ok in an earlier run (1 attempt(s)); skipped on resume, stored output reused)
step 1 run_command    skipped_checkpoint     0.00 ms  (checkpoint: completed ok in an earlier run (1 attempt(s)); skipped on resume, stored output reused)
step 2 write_file     skipped_checkpoint     0.00 ms  (checkpoint: completed ok in an earlier run (1 attempt(s)); skipped on resume, stored output reused)

run-1798565636579: 3 steps, 0 ok, 0 denied, 0 failed, 0 timeout, 3 checkpoint-skipped, 0.89 ms total
```

Semantics, stated exactly:

- **One flushed record per completed step.** Every step the run resolves — ok, denied, failed, timed out, unknown tool, dependency-, budget-, or condition-skipped — appends `{"step", "id", "tool", "status", "output", "attempts", "detail"}` (`id`, `output`, and `detail` omitted when absent; `output` is the stored, capped result, present exactly when the step produced one, a failed command's kept output included) and the record is flushed and `sync_data`-ed before the step is reported complete, so a process crash keeps every finished step and a power loss keeps what the filesystem honoured. Records land in completion order. A checkpoint write failure does not abort the run — the work is real — but it is reported in the summary (`checkpoint_error`) and the CLI exits nonzero, because a checkpoint with missing records must not be resumed from as if it were complete.
- **Resume skips only `ok`, and feeds dependents from storage.** A step whose last checkpoint record is `ok` does not execute: it is recorded `skipped_checkpoint` with skip reason `checkpoint`, latency 0, no attempts, counted separately (`steps_checkpoint_skipped`, and `, N checkpoint-skipped` in the CLI summary line), never folded into `ok`. Its stored output is its result and feeds `$from_step`/`{{steps...}}` references exactly as a fresh output would, so a dependent that had not run yet executes on the stored value even if the files the earlier steps read are gone. Checkpoint-skipped steps consume no run budget and write no new checkpoint record — their `ok` record already stands, and overwriting it with a skip would make a second resume re-run them.
- **Everything else re-runs, gated as usual.** Failed, denied, timed-out, unknown-tool, and skipped steps (condition-skipped steps re-evaluate their condition), and steps with no record, execute normally. The policy gate and the sandbox apply to every step that executes on resume exactly as on a fresh run: a step denied under the current policy is denied again, a dependent write fed by a stored output is still denied when write is not allow-listed, and a stored path of `../outside.txt` is still denied by the sandbox. A checkpoint records what already happened; it grants no permission for anything that runs.
- **Identity is the id, else the index.** A record with an `id` matches the plan step carrying that id, so reordering the plan file does not break resume; a record without one (a step that had no id) matches by step index. Either way the recorded tool must match the plan's tool for that step. The last record for a step wins, which is what makes `--resume ckpt.jsonl --checkpoint ckpt.jsonl` the normal crash-recovery loop: newly executed steps append their records, a step that failed in run one and succeeded in run two ends with `ok` last, and run three skips it. A fresh `--checkpoint` run without `--resume` truncates the file first, so stale records from an unrelated run cannot govern. Resuming from one file and checkpointing to another seeds the new file with the resumed `ok` records first, so a later resume from the new file alone still skips those steps; an existing but empty checkpoint file simply means nothing had completed, and every step runs.
- **A foreign or missing checkpoint is an error, before anything executes.** `--resume` on a file that does not exist exits 2 rather than silently starting fresh — quietly re-executing side-effecting steps because a path was mistyped is the failure this feature exists to prevent. A record naming a step id the plan does not carry, an index past the plan's end, or a tool that disagrees with the plan is likewise an error with nothing executed: a checkpoint from a different plan must not half-apply.
- **A torn final line is tolerated; earlier corruption is not.** A corrupt final line is the crash-mid-write case — a partial record for a step that may or may not have finished — so it is ignored and that step re-runs, the safe reading. A corrupt line anywhere earlier is an error naming the line, because earlier records were flushed complete; damage there means the file was edited or corrupted, not crashed into. An `ok` record without an `output` field is corrupt by the same rule (dependents must not resume on an invented output). Blank lines are ignored.
- **The report counts checkpoint skips.** `anvil report` aggregates `skipped_checkpoint` per tool and per run (`checkpoint_skipped` / `checkpoint_skipped_steps` in JSON), names each skipped step in a checkpoint-skipped section, and diffs checkpoint-skip counts in `--compare`, per tool and per run. Traces without checkpoint skips render exactly as before.
- **The library form** is `run_with_options` with `CheckpointOptions { checkpoint, resume }`, returning `Err(CheckpointError)` when the resume file cannot be loaded or validated, before any step runs. `run` and `run_with_sink` are unchanged.

What checkpointing does not do, stated plainly: it is not transactional and not exactly-once. A step whose side effect landed but whose record did not — a crash between the tool returning and the record flushing, or a torn final line — re-runs on resume, so side-effecting steps must still be idempotent, exactly as with retries; checkpointing narrows the re-run window to the interrupted step, it does not close it. The stored output is the capped value dependents saw, not the tool's original, and it sits in the checkpoint file as plaintext JSON: a `read_file` step's content is in there, so the file needs the same care as the workspace. The file is trusted input — a hand-written `ok` record skips its step — so whoever can write the checkpoint decides what does not run; protect it like the plan and policy files. Resume trusts that an `ok` step's effects are still in place: if the workspace was wiped between runs, dependents resume on stored outputs whose files no longer exist, and only the steps that execute will notice. There is no plan hash: identity is step id plus tool, so editing a step's args under the same id and tool resumes past the old call — change the id when the step's meaning changes.

`examples/checkpoint-plan.json` is the runnable demo above.

### Conditional steps

A dependency edge normally requires `ok`, which makes the most common agent-plan shape — try the primary, fall back if it does not work — inexpressible in one plan: the caller had to run the primary, read the trace, and submit a second plan. A step may therefore carry a `when` condition on a direct dependency's settled outcome. The example plan runs a primary command that fails, announces success only if it succeeded, falls back when it did not, and verifies the fallback's output:

```json
{"name": "conditional-demo", "steps": [
  {"id": "primary", "tool": "run_command",
   "args": {"command": "echo primary path unavailable >&2; exit 3"}},
  {"id": "announce-success", "tool": "write_file",
   "args": {"path": "notes/result.txt", "content": "primary succeeded\n"},
   "depends_on": ["primary"],
   "when": {"step": "primary", "outcome": "ok"}},
  {"id": "fallback", "tool": "write_file",
   "args": {"path": "notes/result.txt",
            "content": "primary did not succeed; fallback wrote this\n"},
   "depends_on": ["primary"],
   "when": {"step": "primary", "outcome": "not_ok"}},
  {"id": "verify-fallback", "tool": "read_file",
   "args": {"path": "notes/result.txt"}, "depends_on": ["fallback"]}
]}
```

```
step 0 run_command    failed           6.26 ms  (failed: command exited with code 3)
step 1 write_file     skipped_condition     0.00 ms  (condition false: step 'primary' ended with status failed, not ok; step not run)
step 2 write_file     ok               0.10 ms
step 3 read_file      ok               0.04 ms

run-1798739020114: 4 steps, 2 ok, 0 denied, 1 failed, 0 timeout, 1 condition-skipped, 7.35 ms total
```

Exit code 1, because the primary failed — the fallback recovering the plan does not rewrite that — and `notes/result.txt` holds the fallback's line. The second condition form tests output text instead of, or as well as, the outcome:

```json
{"id": "proceed", "tool": "write_file",
 "args": {"path": "notes/proceed.txt", "content": "probe said ready\n"},
 "depends_on": ["probe"],
 "when": {"step": "probe", "outcome": "ok", "output_contains": "ready"}}
```

Semantics, stated exactly:

- **Direct dependency, settled outcome.** The condition's `step` must be listed in the conditional step's `depends_on`. An unknown id, the step itself, a step that is not a direct dependency (transitive is not enough), a condition declaring neither `outcome` nor `output_contains`, an empty `output_contains`, and an unknown key or outcome word are all plan errors at load, each naming the step, exactly as unlicensed output references are rejected. Unlike a reference, the condition step need not appear earlier in the file: the condition annotates the dependency edge, and a bare edge may point at a later step. The condition is evaluated once, by the coordinator, when the named step settles — after its retries, on its final outcome.
- **Outcome words.** `ok`, `failed`, `denied`, `timeout`, `unknown_tool`, `expectation_failed` (matching only `failed_expectation`, the output-expectation failure below; `failed` alone does not match it), `skipped`, and `not_ok`. Two readings are stated, not implied: `skipped_checkpoint` counts as `ok` and only as `ok` (the step completed `ok` in an earlier run, which is what its dependents already assume; it matches neither `skipped` nor `not_ok`), and `skipped` matches the three real skips (`skipped_dependency`, `skipped_budget`, `skipped_condition`). `not_ok` matches everything that is not `ok`/`skipped_checkpoint` and is the fallback idiom: one condition for "the primary did not succeed, for any reason", where `failed` alone would miss a denial and `denied` alone would miss a failure.
- **`output_contains` tests the stored output.** It is a case-sensitive substring test over the compact JSON serialization of the named step's stored (capped) output — the same value dependents receive by reference. It therefore matches keys and punctuation as well as string content, a needle containing a quote or backslash must be written in JSON-escaped form to match, and text the output cap cut away does not match (the truncation marker left in its place does). A step that produced no output (denied, skipped, unknown tool, timed out) never contains anything; a failed `run_command` keeps its captured output, so `{"outcome": "failed", "output_contains": "not ready"}` tells one failure from another. When both fields are present, both must hold.
- **Condition true licenses one dependency, and only that one.** The named dependency may have ended non-ok; every other dependency must still complete `ok`, or the step is `skipped_dependency` naming the first such dependency in declared order (`skipped_budget` when that dependency was budget-skipped, as before). The step then dispatches exactly as an unconditional step: references substituted, run budget reserved, policy gate and sandbox applied — a fallback write is still denied when write is not allow-listed, and a fallback reading `../outside.txt` is still denied by the sandbox. A condition grants no authority; it only decides whether the step is attempted.
- **Condition false is a recorded skip, not a disappearance.** The step is recorded `skipped_condition` with skip reason `condition_false`, latency 0, no attempts, and a detail naming the condition step, its actual status, and the outcome asked for (the `output_contains` needle itself is not repeated in the detail). It consumes no run budget. The summary counts it separately (`steps_condition_skipped`, and `, N condition-skipped` in the CLI summary line), never folded into failed or dependency skips: a fallback that correctly did not run is not a failure, and a condition skip alone does not make the CLI exit nonzero. Condition false is decided as soon as the named step settles, ahead of the step's other dependencies: a step whose condition is false is `skipped_condition` even if another dependency also failed.
- **Dependents cascade coherently.** A dependent of a condition-skipped step is `skipped_dependency` naming it and its `skipped_condition` status, transitively, exactly as for any non-ok dependency — unless the dependent's own `when` targets that step, in which case its condition decides: `{"step": "gate", "outcome": "skipped"}` runs precisely because the gate was condition-skipped. The same rule covers budget skips: a step conditioning on a budget-skipped step's `skipped` outcome passes its condition and is then refused at its own dispatch reservation, recorded `skipped_budget`, because the budget never un-exhausts.
- **References still resolve only from `ok` outputs.** A fallback that conditions on its primary ending `not_ok` and also references `{{steps.primary.output.stdout}}` passes its condition and then skips at dispatch (`skipped_dependency`, "no ok output"), because result passing never consumes a non-ok output, kept command output included. `anvil validate` warns on exactly this shape (`condition_reference`), including the weaker `output_contains`-without-`ok` form.
- **Validation reports structure, not outcomes.** `anvil validate` lists each conditional step with its condition as authored — `step 2 (fallback) write_file when step 'primary' outcome not_ok` — under a `conditional steps: N` line, in text and JSON (`conditional_steps`, `conditions`). The structure (known step, direct dependency, a test declared) is checked by the same loader validation; whether a condition holds depends on the named step's runtime outcome, which validation does not predict — the policy and sandbox predictions still apply to the step as written, for the case where its condition passes, so a fallback the policy would deny is still a predicted denial — and a condition-false step's absence from dispatch is one more reason predicted budget skips are an upper bound. An invalid condition is a structural error reported alongside the per-step findings, with the conditional step still listed.
- **Trace and report carry the condition.** A conditional step's trace line (and summary outcome) carries its `when` condition as authored, so a scorer can tell a fallback that ran because its primary failed from an ordinary dependent; unconditional steps omit the field and older traces keep their exact shape. `anvil report` counts `skipped_condition` per tool and per run (`condition_skipped` / `condition_skipped_steps` in JSON), names each condition-skipped step with its detail in a condition-skipped section, and diffs condition-skip counts in `--compare`, per tool and per run. Per-tool outcome counts still split the tool count, condition skips included.
- **Checkpoint and resume compose.** A condition-skipped step appends a checkpoint record with status `skipped_condition`; on resume it re-evaluates its condition, against the named step's checkpoint `ok` (stored output included, so `output_contains` tests the stored value) when that step is checkpoint-skipped. A conditional step that itself completed `ok` is `skipped_checkpoint` on resume and its condition is not re-evaluated, because it already ran.

What conditional steps do not do, stated plainly: the condition language is deliberately tiny. One named direct dependency, one outcome word, one substring — no expressions, no `and`/`or`/`not` combinators beyond the two fields, no numeric comparisons, no testing a step the conditional step does not directly depend on, and no condition on several steps at once (chain conditional steps, or write a `run_command` step that decides and exits accordingly, and condition on that). There is no else branch as such: the pair `outcome: "ok"` / `outcome: "not_ok"` on two steps is the if/else, and both steps are in the trace either way. A condition cannot make a step run before its named dependency settles, cannot widen the worker pool, and cannot rescue a step the policy denies — the fallback itself is gated like any step. `output_contains` is a substring over stored JSON, not a query: it cannot extract a field, compare a number, or see output the cap cut. And a condition is evaluated once per run; there is no re-checking, polling, or waiting for an output to change.

`examples/conditional-plan.json` is the runnable demo above.

### Output expectations

A tool can succeed and still answer in the wrong shape: a search with no matches, a status file that says `ready` where the plan needed `deployed`, an output missing the key the next step references. Without an expectation the step is `ok`, its dependents run on the wrong shape, and the failure surfaces later and further away. A step may therefore declare an `expect` expectation on its own tool output. The example plan writes a status file, reads it back expecting `ready` (holds), reads it again expecting `deployed` (does not hold), falls back on that expectation failure, and verifies the fallback:

```json
{"name": "expectation-demo", "steps": [
  {"id": "write-status", "tool": "write_file",
   "args": {"path": "notes/status.txt", "content": "status: ready\n"}},
  {"id": "read-status", "tool": "read_file",
   "args": {"path": "notes/status.txt"}, "depends_on": ["write-status"],
   "expect": {"type": "object", "has_keys": ["path", "content"],
              "output_contains": "ready"}},
  {"id": "check-deployed", "tool": "read_file",
   "args": {"path": "notes/status.txt"}, "depends_on": ["write-status"],
   "expect": {"type": "object", "has_keys": ["path", "content"],
              "output_contains": "deployed"}},
  {"id": "fallback", "tool": "write_file",
   "args": {"path": "notes/result.txt",
            "content": "not deployed yet; fallback wrote this\n"},
   "depends_on": ["check-deployed"],
   "when": {"step": "check-deployed", "outcome": "expectation_failed"}},
  {"id": "verify-fallback", "tool": "read_file",
   "args": {"path": "notes/result.txt"}, "depends_on": ["fallback"]}
]}
```

```
step 0 write_file     ok               0.13 ms
step 1 read_file      ok               0.07 ms
step 2 read_file      failed_expectation     0.10 ms  (expectation failed: output does not contain the required text)
step 3 write_file     ok               0.14 ms
step 4 read_file      ok               0.07 ms

run-1798825085421: 5 steps, 4 ok, 0 denied, 0 failed, 0 timeout, 1 expectation-failed, 1.60 ms total
```

Exit code 1, because the plan's declared assertion did not hold — the fallback recovering the plan does not rewrite that, exactly as a failed primary keeps its exit code — and `notes/result.txt` holds the fallback's line. Semantics, stated exactly:

- **Three checks, every field present must hold.** `type` is one JSON type word (`object`, `array`, `string`, `number`, `boolean`, `null`; integers and floats are both `number`), `has_keys` lists top-level keys the output object must carry, and `output_contains` is a case-sensitive substring test over the stored output's compact JSON, the same reading as a `when` condition's `output_contains` — keys and punctuation match as well as string content, a needle with a quote or backslash is written JSON-escaped, and the needle itself is not repeated in the failure reason. The language is deliberately tiny, in the condition's style: one type, one key list, one substring, no expressions, no nested paths (`has_keys` names top-level keys only, so a nested `path` does not count), and no value equality or numeric comparison.
- **Checked only on success, against the stored output.** The expectation runs when the tool itself succeeds, on the stored (capped) value dependents would receive by reference — so text the output cap cut away does not match (the truncation marker left in its place does), and an output cut to the preview wrapper carries the wrapper's keys, not the original's. A tool that fails (a failed command's kept output included), is denied, times out, or is unknown keeps its own status unchecked: the expectation asserts something about a success output, and a failure already ends the step non-ok, skips its dependents, and licenses a `not_ok` fallback without it.
- **Failure is its own status, output kept, every failed check named.** A success whose output fails the expectation is recorded `failed_expectation` — not folded into `failed` in the summary (`steps_expectation_failed`, and `, N expectation-failed` in the CLI summary line), the trace, or the report, because the tool did not fail, its answer was the wrong shape. The stored output stays the step's result in the summary and the checkpoint, so what the tool actually produced remains visible; the detail and the trace's `expectation_failure` field name every check that failed in one reason (`output type is string, expected object; output is string, not an object, so it cannot carry required key(s) 'path'; output does not contain the required text`), so one run shows every way the output missed, not only the first.
- **Dependents skip, fallbacks condition.** A dependent of a `failed_expectation` step is `skipped_dependency` naming it and its status, transitively, as for any non-ok dependency, and references still resolve only from `ok` outputs — a fallback that conditions on the expectation failure and also references the output passes its condition and then skips at dispatch. The `when` outcome words gain `expectation_failed`, matching only `failed_expectation`: `failed` alone does not match it, exactly as `failed` does not match a denial, so a fallback can tell a tool that broke from a tool that answered in the wrong shape, and `not_ok` matches it as it matches every non-ok outcome. `anvil validate`'s `condition_reference` warning covers conditioning on `expectation_failed` while referencing that step, as it covers the other non-ok words.
- **Never retried.** An expectation failure is not retried even when the step declares `max_retries`: the tool ran and succeeded, and re-running the identical call to hope for a different output shape would repeat its side effects for a shape the plan author can fix deterministically, in the tool's inputs or in the expectation itself. Retries remain for failures and timeouts, and they compose in that order — a flaky step that fails, retries, and then succeeds with the wrong shape ends `failed_expectation` with every attempt traced, the final attempt carrying that status. A step whose output shape is genuinely transient must say so in the plan (a `run_command` probe that exits nonzero until the shape is right, retried as a failure), not in the expectation.
- **Malformed expectations are plan errors at load.** An `expect` declaring none of `type`/`has_keys`/`output_contains`, an empty `has_keys` list, a blank or repeated key, an empty `output_contains`, and `has_keys` beside a `type` other than `object` (a contradiction: keys imply an object) are rejected before anything runs, each naming the step; an unknown key, a bad type word, or a wrongly shaped value fails at parse, so a misspelled `has_key` cannot silently become an expectation that tests nothing. A programmatically built plan carrying a malformed expectation fails that step without running its tool, rather than running it unchecked.
- **No dependency edge needed.** Unlike a `when` condition, an expectation annotates the step itself, so it works in sequential, parallel-group, and dependency plans alike; in a group, an expectation-failed step does not stop its batch-mates or later barrier steps, because skip semantics belong to dependency edges only. The policy gate, sandbox, budget reservation, and output cap all apply exactly as for a step without one — an expectation grants no authority and consumes no extra tool call.
- **Validation lists structure, not outcomes.** `anvil validate` lists each step with an expectation as authored — `step 1 (read-status) read_file expect type object and has_keys ["path", "content"] and output contains "ready"` — under a `steps with expectations: N` line, in text and JSON (`expectation_steps`, `expectations`). Whether an expectation holds depends on the tool's runtime output, which validation does not predict; the policy and sandbox predictions still apply to the step as written, and a malformed expectation is a structural error reported alongside the per-step findings, with the step still listed.
- **Trace and report carry the expectation.** A step declaring one carries its `expect` as authored in the outcome and trace line whatever its final status (a denied step's expectation was declared even though it was never checked); steps without one omit the fields and older traces keep their exact shape. `anvil report` counts `failed_expectation` per tool and per run (`expectation_failed` / `expectation_failed_steps` in JSON), names each expectation-failed step with its detail in an expectation-failed section, and diffs expectation-failure counts in `--compare`, per tool and per run. Per-tool outcome counts still split the tool count, expectation failures included.
- **Checkpoint and resume compose.** A `failed_expectation` step appends a checkpoint record with that status and its stored output; on resume it re-runs (only `ok` skips), so fixing the input between runs and resuming re-checks the expectation against the new output, and its dependents then run. A step that completed `ok` with its expectation holding is `skipped_checkpoint` on resume and the expectation is not re-checked, because it already ran and passed.

What output expectations do not do, stated plainly: they assert shape, not correctness. `has_keys: ["path"]` proves the key exists, not that its value is the right path; `output_contains` is a substring over stored JSON, not a query — it cannot extract a field, compare a number, require a key's value, or see output the cap cut. There is no per-key type, no array-length or element check, no regular expression, and no way to expect a failure: a step that should fail is expressed by conditioning a dependent on its `failed` outcome, not by an expectation on the failing step, whose output is never checked. An expectation also cannot rescue or re-run anything: it turns a wrong-shaped success into a recorded, conditionable failure, and the plan's fallback steps decide what happens next.

`examples/expectation-plan.json` is the runnable demo above.

## Quickstart

```bash
cargo build --release

# list tools and their permission levels
./target/release/anvil tools

# dry-run a plan against the policy: no step executes, no file
# is created, exit 1 on errors and 0 on warnings only
mkdir -p /tmp/anvil-validate-ws
./target/release/anvil validate examples/validate-plan.json \
  --workspace /tmp/anvil-validate-ws \
  --policy examples/policy.json

# run the demo plan (searches text, times out a slow step on purpose,
# and ends with a path traversal that gets denied)
mkdir -p /tmp/anvil-ws
./target/release/anvil run examples/plan.json \
  --workspace /tmp/anvil-ws \
  --policy examples/policy.json \
  --trace /tmp/anvil-ws/trace.jsonl

# summarize the trace (per-tool outcomes and latency, slowest
# steps; --json for the same numbers machine-readable)
./target/release/anvil report /tmp/anvil-ws/trace.jsonl
./target/release/anvil report /tmp/anvil-ws/trace.jsonl --json

# run the parallel demo with live streaming trace lines
mkdir -p /tmp/anvil-par
./target/release/anvil run examples/parallel-plan.json \
  --workspace /tmp/anvil-par \
  --policy examples/policy.json \
  --trace /tmp/anvil-par/trace.jsonl \
  --stream

# run the dependency-scheduling demo (a diamond: root, two branches, join)
mkdir -p /tmp/anvil-deps
./target/release/anvil run examples/deps-plan.json \
  --workspace /tmp/anvil-deps \
  --policy examples/policy.json \
  --trace /tmp/anvil-deps/trace.jsonl \
  --stream

# run the result-passing demo (search -> read top hit -> write summary,
# values passed between steps by reference)
mkdir -p /tmp/anvil-refs
./target/release/anvil run examples/refs-plan.json \
  --workspace /tmp/anvil-refs \
  --policy examples/policy.json \
  --trace /tmp/anvil-refs/trace.jsonl \
  --stream
cat /tmp/anvil-refs/notes/summary.txt

# run the retry demo (a flaky command fails twice, recovers on the
# third attempt, and its dependent then runs)
mkdir -p /tmp/anvil-retry
./target/release/anvil run examples/retry-plan.json \
  --workspace /tmp/anvil-retry \
  --policy examples/policy.json \
  --trace /tmp/anvil-retry/trace.jsonl
cat /tmp/anvil-retry/notes/result.txt
./target/release/anvil report /tmp/anvil-retry/trace.jsonl

# compare two runs: deltas are new minus old, per status and
# per tool (here the retry run against the demo run)
./target/release/anvil report /tmp/anvil-retry/trace.jsonl \
  --compare /tmp/anvil-ws/trace.jsonl

# run the output-cap demo (a 5000-byte command output held to a
# 300-byte step cap; the dependent writes the truncated value,
# marker included)
mkdir -p /tmp/anvil-output
./target/release/anvil run examples/output-plan.json \
  --workspace /tmp/anvil-output \
  --policy examples/policy.json \
  --trace /tmp/anvil-output/trace.jsonl
cat /tmp/anvil-output/notes/captured.txt
./target/release/anvil report /tmp/anvil-output/trace.jsonl

# run the budget demo (the plan budgets itself to 3 tool calls;
# the join and its dependent are skipped_budget, exit code 1)
mkdir -p /tmp/anvil-budget
./target/release/anvil run examples/budget-plan.json \
  --workspace /tmp/anvil-budget \
  --policy examples/policy.json \
  --trace /tmp/anvil-budget/trace.jsonl
./target/release/anvil report /tmp/anvil-budget/trace.jsonl

# run the checkpoint demo, then resume from its checkpoint:
# every step is skipped_checkpoint and nothing re-runs
mkdir -p /tmp/anvil-ckpt
./target/release/anvil run examples/checkpoint-plan.json \
  --workspace /tmp/anvil-ckpt \
  --policy examples/policy.json \
  --trace /tmp/anvil-ckpt/trace.jsonl \
  --checkpoint /tmp/anvil-ckpt/ckpt.jsonl
rm /tmp/anvil-ckpt/notes/summary.txt
./target/release/anvil run examples/checkpoint-plan.json \
  --workspace /tmp/anvil-ckpt \
  --policy examples/policy.json \
  --trace /tmp/anvil-ckpt/trace.jsonl \
  --resume /tmp/anvil-ckpt/ckpt.jsonl \
  --checkpoint /tmp/anvil-ckpt/ckpt.jsonl
ls /tmp/anvil-ckpt/notes/   # summary.txt stays deleted: the step skipped

# run the hash demo (write "abc", hash it, write the digest
# out by reference; the digest matches sha256sum)
mkdir -p /tmp/anvil-hash
./target/release/anvil run examples/hash-plan.json \
  --workspace /tmp/anvil-hash \
  --policy examples/policy.json \
  --trace /tmp/anvil-hash/trace.jsonl
cat /tmp/anvil-hash/notes/digest.txt
sha256sum /tmp/anvil-hash/notes/input.txt

# run the conditional demo (the primary command fails on purpose,
# the success step is skipped_condition, the fallback runs;
# exit code 1 because the primary failed)
mkdir -p /tmp/anvil-cond
./target/release/anvil validate examples/conditional-plan.json \
  --workspace /tmp/anvil-cond \
  --policy examples/policy.json
./target/release/anvil run examples/conditional-plan.json \
  --workspace /tmp/anvil-cond \
  --policy examples/policy.json \
  --trace /tmp/anvil-cond/trace.jsonl
cat /tmp/anvil-cond/notes/result.txt
./target/release/anvil report /tmp/anvil-cond/trace.jsonl

# run the expectation demo (read-status passes its expect,
# check-deployed fails its expect on purpose, the fallback
# runs on expectation_failed; exit code 1)
mkdir -p /tmp/anvil-expect
./target/release/anvil validate examples/expectation-plan.json \
  --workspace /tmp/anvil-expect \
  --policy examples/policy.json
./target/release/anvil run examples/expectation-plan.json \
  --workspace /tmp/anvil-expect \
  --policy examples/policy.json \
  --trace /tmp/anvil-expect/trace.jsonl
cat /tmp/anvil-expect/notes/result.txt
./target/release/anvil report /tmp/anvil-expect/trace.jsonl
```

Demo output from an actual run (exit code 1, because the plan contains a deliberate timeout):

```
step 0 write_file     ok               0.08 ms
step 1 write_file     ok               0.05 ms
step 2 search_text    ok               0.16 ms
step 3 read_file      ok               0.02 ms
step 4 list_dir       ok               0.12 ms
step 5 run_command    ok               6.25 ms
step 6 run_command    timeout        301.50 ms  (timed out after 300 ms)
step 7 read_file      denied           0.00 ms  (path traversal rejected: ../outside.txt)

run-1798306316775: 8 steps, 6 ok, 1 denied, 0 failed, 1 timeout, 308.40 ms total
```

And the report on that run's trace:

```
anvil trace report: /tmp/anvil-ws/trace.jsonl
8 steps, 308.18 ms total step latency
run ids: run-1798306316775

steps by status:
  denied         1
  ok             6
  timeout        1

per-tool outcomes:
  tool            count     ok denied failed timeout skipped retries    ok % share %
  list_dir            1      1      0      0      0      0      0   100.0     0.0
  read_file           2      1      1      0      0      0      0    50.0     0.0
  run_command         2      1      0      0      1      0      0    50.0    99.9
  search_text         1      1      0      0      0      0      0   100.0     0.1
  write_file          2      2      0      0      0      0      0   100.0     0.0

per-tool latency (ms):
  tool            count      total       mean        p50        p95        p99        max
  list_dir            1       0.12       0.12       0.12       0.12       0.12       0.12
  read_file           2       0.03       0.01       0.02       0.02       0.02       0.02
  run_command         2     307.75     153.87     301.50     301.50     301.50     301.50
  search_text         1       0.16       0.16       0.16       0.16       0.16       0.16
  write_file          2       0.13       0.06       0.08       0.08       0.08       0.08

slowest steps:
  step 6    run_command    timeout          301.50 ms   97.8% of total
  step 5    run_command    ok                 6.25 ms    2.0% of total
  step 2    search_text    ok                 0.16 ms    0.1% of total
  step 4    list_dir       ok                 0.12 ms    0.0% of total
  step 0    write_file     ok               0.08 ms    0.0% of total

denied steps:
  step 7    read_file      path traversal rejected: ../outside.txt

timed-out steps:
  step 6    run_command        301.50 ms  timed out after 300 ms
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

Read the two rows differently. The sleep row is wait-bound: eight 200 ms waits overlap almost completely, and the per-run speedup stayed between 7.63x and 8.13x across all five bench runs. The search row is CPU-bound: eight concurrent scans contend for the same cores, and the per-run speedup ranged from 1.01x to 3.56x on this shared VM depending on neighbour load. Parallel groups pay off most when steps wait (commands, IO); for CPU-bound tools the gain is whatever the machine's spare cores allow, and the runtime adds no other overhead worth measuring at these scales. (This bench sets the pool to the batch width, so it measures unbounded groups; the bounded pool has its own rows below.)

The bounded pool on a wider batch: sixteen `sleep 0.2` steps run sequentially, in one group under `max_workers: 4`, and in one group with the pool at batch width (16, effectively unbounded). Each figure is the median of three bench runs, each run itself the median of three plan executions; ranges across the three bench runs in the text below:

```
bounded worker pool, 16 x sleep 0.2, wall clock, median of 3 runs, full runtime path
16 x sleep 0.2 sequential          3303.38 ms
16 x sleep 0.2 pool=4               824.06 ms   speedup 4.01x
16 x sleep 0.2 unbounded (pool=16)  215.69 ms   speedup 15.32x
```

The sleep rows are stable: sequential ranged 3286.81–3311.33 ms, pool=4 ranged 820.87–831.37 ms (speedup 3.98x–4.01x), unbounded ranged 214.59–217.31 ms (speedup 15.20x–15.35x). Pool=4 lands where the arithmetic says it should: sixteen 200 ms sleeps on four workers are four waves, about 800 ms plus spawn overhead, for almost exactly 4x against the sequential baseline. That is the trade the pool makes explicit: unbounded finishes this batch about 3.8x faster than pool=4, at the cost of sixteen concurrent threads and sixteen concurrent child processes. The pool caps that concurrency at a number the operator chose; for wait-bound steps the wall-clock cost is the batch width divided by the pool width, in waves.

Dependency scheduling on a diamond: one root, eight `sleep 0.2` steps depending on it, one join depending on all eight (root and join are instant `true` commands). The same ten steps forced into a chain of dependencies are the sequential baseline; the eight sleeps in one flat parallel group are the increment-4 form, legal here only because root and join do no work a group would need to order against. Each figure is the median of three bench runs, each run itself the median of three plan executions; ranges across the three bench runs below:

```
dependency scheduling, root + 8 x sleep 0.2 + join, wall clock, median of 3 runs, full runtime path
chain of dependencies (sequential)    1644.31 ms
diamond DAG pool=4                     421.24 ms   speedup 3.90x
flat group pool=4 (8 sleeps only)      409.02 ms   speedup 4.02x
diamond DAG pool=8                     221.10 ms   speedup 7.44x
```

The rows are stable: chain ranged 1643.31–1644.73 ms, diamond pool=4 ranged 421.16–424.08 ms (speedup 3.88x–3.90x), flat group ranged 408.90–409.97 ms (speedup 4.01x–4.02x), diamond pool=8 ranged 218.90–222.07 ms (speedup 7.41x–7.51x). Read the pool=4 pair honestly: the diamond lands about 12 ms behind the flat group, and that gap is the two extra `true` command spawns (root and join, roughly 6 ms each on this VM) that the flat form does not run, not scheduler overhead worth measuring at this scale. What the DAG buys over the flat group is not speed on this shape — it is the ordering guarantee: the join cannot start before all eight branches finish ok, and if a branch fails the join is skipped with the reason traced, neither of which a flat group can express. Pool width still governs the wall clock exactly as the waves arithmetic predicts: eight 200 ms sleeps are two waves at pool=4 (about 420 ms) and one wave at pool=8 (about 220 ms), against eight sequential sleeps in the chain (about 1644 ms).

Result passing on a three-stage pipeline — `search_text` over 50 files, `read_file` on the top hit, `write_file` of a summary embedding the count and the content — three ways: one plan with output references, the same dependency plan with literal args (for a caller who already knows the values), and three separate plans with the caller copying each value into the next plan by hand, which is what result passing replaces. Plan parsing is included both ways (one parse against three). Each figure is the median of three bench runs, each run itself the median of 101 interleaved executions; ranges across the three bench runs below:

```
result passing, 3-stage pipeline search -> read top hit -> write summary, median of 101 runs, full runtime path
one plan with output references       1.049 ms   range 1.021-1.081 ms
one plan, literal args, same DAG      1.022 ms   range 1.012-1.069 ms
three plans, values copied by hand    0.781 ms   range 0.775-0.799 ms
```

Read that honestly: on this tiny pipeline the one-plan forms are about 0.27 ms slower than copying values between three sequential plans, and the literal-args row shows why — the cost is the dependency scheduler (coordinator plus worker-pool threads spawned per run), not the substitution, which lands within about 0.03 ms of the literal plan with overlapping ranges. Result passing is not a speed feature at this scale; it buys one plan that carries its own data flow, with skip semantics and a trace that names what fed each step, instead of caller glue that re-derives those guarantees by hand. The scheduler cost is fixed per run, so it amortizes as stages do real work; against model latency it is noise either way.

The substitution itself, isolated: a chain of 200 `list_dir` steps, each depending on the previous, taking its path argument by reference to the previous step's output against the same chain with the literal value. Scheduling, tools, and workspace are identical, so the difference is the substitution work over 199 references. Each figure is the median of three bench runs, each run itself the median of 51 interleaved executions:

```
substitution overhead, 200-step list_dir chain, median of 51 runs, full runtime path
literal args           7.607 ms   range 7.444-7.690 ms
reference args         7.874 ms   range 7.753-8.041 ms   overhead +1.34 to +1.76 us per reference
```

About a microsecond and a half per reference on this shared VM — walking the args, extracting the field, and cloning the value into place — against roughly 38 microseconds of scheduler and tool work per step in the same chain. Substitution is not where the time goes; a plan would need thousands of references to large outputs before it showed up next to the tools themselves, and then the cloning of the values, not the reference mechanics, would be the cost to watch.

Retry machinery overhead when nothing fails — 1000 sequential `list_dir` steps succeeding on the first attempt, every step carrying `max_retries: 3` against the same plan with no retries configured — and a flaky command that fails twice then succeeds, recovered by retries against the same step with no retries, which simply fails. Each figure is the median of three bench runs, each run itself the median of 21 interleaved executions; ranges across the three bench runs in the text below. The overhead rows are process CPU time, not wall clock: this development VM was heavily oversubscribed while these were measured (load average 48-52 on about 1.5 vCPUs), wall medians for the same plan swung between 79 and 134 ms run to run, and CPU time — the work the process actually did, excluding time waiting for a core — is the comparable number under that contention:

```
retry machinery overhead, 1000 sequential list_dir steps succeeding first try, median of 21 runs, full runtime path
no retries configured      10.048 ms CPU   range 8.656-16.335 ms
max_retries 3 per step      9.971 ms CPU   range 8.658-13.664 ms   overhead -0.22 to +0.34 us CPU per step across runs

flaky step recovery, command fails twice then succeeds, median of 21 runs, full runtime path (wall clock, same oversubscribed VM)
no retries (fails)        109.358 ms   range 6.427-273.957 ms   1 attempt, step failed
max_retries 3, backoff 10 ms  424.960 ms   range 184.834-792.451 ms   3 attempts, step ok
```

Read the overhead rows as "no measurable cost": configuring retries on a step that succeeds first try adds config resolution and an attempt record, and across the three bench runs the per-step difference ranged from -0.22 to +0.34 microseconds of CPU against roughly 10 microseconds of total step work — the sign flips, so the machinery is below what this measurement can resolve. Read the flaky rows with the load in mind: the recovery's own arithmetic is 30 ms of backoff (10 + 20) plus two extra command spawns, and the no-retry row's 6.4 ms minimum shows roughly what one spawn costs when it gets a core at once; the 425 ms median is mostly queueing, because each extra attempt and each backoff wake-up re-queues behind the neighbour load. The outcome difference is the point of the row, not the ratio: without retries the step fails in one attempt, with retries it succeeds in three, and on an unloaded machine the recovery cost is the backoff plus the extra attempts' own work.

Plan validation on a generated 500-step dependency plan (50 layers of 10 steps, each depending on the step one layer above it; 50 `run_command` steps carrying timeout/retry/backoff values the policy clamps, so 150 warnings are built, the rest write/read/list steps with literal paths checked against an existing workspace), against the baselines of parsing the same plan text alone and actually running the same plan. Each dry-run figure is the median of three bench runs, each run itself the mean and p95 over 21 batches of 50 calls, the three sides interleaved with rotating order; the run row is 11 single executions. CPU time is the comparable number on this shared VM (load average about 2 while these were measured, so wall means ran roughly 1.3x the CPU means with wider p95s); the run row is wall clock because it spawns processes and writes files:

```
plan validation, 500-step dependency plan (width 10, depth 50, 150 clamp warnings), per call, median of 3 bench runs
parse plan text only (baseline)        CPU mean   1167.3 us   p95   1228.1 us
validate parsed plan                   CPU mean   2851.9 us   p95   3140.9 us
validate plan text (parse + checks)    CPU mean   3851.9 us   p95   4720.6 us
run the same plan (baseline)           wall mean    308.7 ms   p50    308.5 ms   p95    323.4 ms
```

Read that honestly: validation is not free. Checking a parsed plan costs about 2.4x parsing it (2.85 ms against 1.17 ms of CPU for 500 steps, about 5.7 microseconds of CPU per step), because every step gets its tool, permission, argument, path, and clamp checks and 150 warning messages are built; distinct literal paths are resolved through the sandbox once each, and the write steps' 150 distinct paths are the filesystem-touching part. End to end from plan text it is about 3.85 ms of CPU (7.7 microseconds per step), against about 309 ms of wall clock to run the same plan — roughly 1-2% of the run it gates, and that run is mostly 50 command spawns and 150 file writes. A plan whose steps do real work makes the ratio smaller; a plan of 500 instant steps is close to the worst case for it. The point of the number is that gating a model-written plan before it runs costs milliseconds, not a second execution.

Report depth on a generated 10,000-step trace (5 tools rotating, about 90% ok with failed/denied/timeout/skipped scattered, 200 retried steps), against the baseline a caller would otherwise write: a Python script computing the same aggregates from the same trace file (per-tool outcome counts, total/mean/p50/p95/p99/max, retries and backoff, slowest five — its numbers matched anvil's exactly on the measured file), and `grep -c` counting one status, which does far less. In-process figures are the median of three bench runs, each the mean over 21 batches of 20 calls, sides interleaved; CLI figures are medians of 21 process runs, spawn included. CPU time is the comparable in-process number on this shared VM (load average about 0.7 while these were measured, so wall means ran about 1.2x the CPU means):

```
report, 10000-step trace (5 tools, mixed statuses, 200 retried steps), per call, median of 3 bench runs
summarize + render (one trace)         CPU mean   15.410 ms   p95   17.309 ms
summarize + render JSON (one trace)    CPU mean   15.093 ms   p95   16.214 ms
summarize x2 + compare + render        CPU mean   31.218 ms   p95   33.197 ms

same trace file through the CLI, median of 21 runs, process spawn included
anvil report                           26.341 ms
anvil report --compare (two traces)    48.638 ms
python3 aggregate script (baseline)   102.804 ms   (python3 startup alone: 26.435 ms; anvil startup: 1.246 ms)
grep -c '"status":"ok"' (baseline)      2.314 ms   (one count only; no parse, no aggregates)
```

Read that honestly: most of anvil's 15.4 ms is JSON parsing — about 1.5 microseconds of CPU per trace line to deserialize every field — and the aggregation and rendering on top are small beside it; JSON rendering costs no more than text. Comparing two traces costs almost exactly two summaries (31.2 ms against 2 x 15.4), because the comparison itself is arithmetic on aggregates. Against the Python baseline the CLI is about 3.9x faster end to end, and that flatters Python less than it looks: 26.4 ms of its 102.8 ms is interpreter startup, so excluding startup on both sides the aggregation itself is roughly 76 ms of Python against 15.4 ms of anvil, about 5x. Grep wins its row by not doing the job — one substring count, no parse — which is the right tool for "how many ok" and no tool at all for percentiles, outcome splits, or a run comparison. A 10,000-step trace is already a large agent run; at that size the full report costs about 26 ms from the shell, so gating CI on `--compare --json` is effectively free next to the run that produced the traces.

Output cap on a large output: a `read_file`-shaped value with a 10 MiB content string, held to the default 65536-byte cap against the no-cap (`max_output_bytes: 0`) baseline, calling `cap_output` directly. Each call clones the 10 MiB input first (the function consumes its value) and measures it, on both sides — the trace records sizes even uncapped — so the clone and the size scan are in both rows and the difference is the truncation work: finding the water level, cutting the string, re-measuring the stored value. Each figure is the median of three bench runs, each run itself the mean over 21 interleaved batches of 5 calls; ranges across the three bench runs in the text below. CPU time is the comparable number on this shared VM (load average about 1-2 while these were measured, so wall means tracked CPU means closely):

```
output cap, 10 MiB content string, per call, median of 3 bench runs, clone + measure included both sides
cap 65536 (truncated)          CPU mean   3.559 ms   range 3.463-3.642 ms
cap 0, no cap (baseline)       CPU mean   3.383 ms   range 3.333-3.399 ms   truncation overhead +0.13 to +0.24 ms per call
```

Read that honestly: most of both rows is the clone and the measuring scan of 10 MiB, which the no-cap path also pays because sizes are always recorded. The truncation itself adds about 0.18 ms of CPU (median difference; 4-7% across runs) to turn a 10 MiB stored output into a 64 KiB one — the saving is downstream, in memory kept, references substituted, and context read, not in the capping call. The content here is plain text with nothing to escape, which is the measuring scan's fast path; escape-heavy content (many quotes, backslashes, control bytes) costs more per byte to measure on both sides. And the cap does not avoid producing the output: through the full runtime a `read_file` step still reads the whole 10 MiB file first, so this row isolates the capping machinery, not an end-to-end read.

Run budget on eight sequential `sleep 0.2` steps: no budget against `max_run_ms: 500` and against `max_tool_calls: 3`, both of which cut the plan after three sleeps. Each figure is the median of five interleaved runs in the final verification, with the range across those runs; counts (ok / budget-skipped) were asserted every run:

```
run budget, 8 sequential sleep 0.2 steps, wall clock, median of 5 interleaved runs, full runtime path
8 x sleep 0.2 sequential, no budget           1633.92 ms   range 1633.57-1644.03 ms   8 ok, 0 budget-skipped
8 x sleep 0.2 sequential, max_run_ms 500       612.06 ms   range 611.66-615.77 ms   3 ok, 5 budget-skipped
8 x sleep 0.2 sequential, max_tool_calls 3     613.01 ms   range 612.60-615.59 ms   3 ok, 5 budget-skipped
```

Read the wall-clock row honestly: a 500 ms budget produced a 612 ms run, and that is the semantics working as stated, not overshoot to hide. Steps dispatched at roughly 0, 205, and 410 ms; the third sleep was in flight when the budget elapsed and was not preempted, finishing at about 612 ms, and the remaining five steps were refused at dispatch. The budget bounds when new work may start; the run's wall clock can exceed it by the longest in-flight step. The tool-call row lands at the same wall clock because it cuts at the same step by count. An earlier repetition measured the same shape (no budget 1633.40 ms, `max_run_ms` 613.20 ms, `max_tool_calls` 612.41 ms medians), so the cut point, not the exact milliseconds, is the durable number. The saving against the no-budget baseline is the five sleeps never started: about 1020 ms of the 1634 ms plan.

The check itself, when the budget is never hit — 1000 sequential `list_dir` steps under a generous budget on both axes against no budget, process CPU, median of 21 interleaved runs:

```
run budget overhead, 1000 sequential list_dir steps, median of 21 interleaved runs, full runtime path
no budget (baseline)                            8.735 ms CPU   range 8.041-11.607 ms CPU
generous budget, never hit                      8.832 ms CPU   range 8.095-11.926 ms CPU
```

The median difference is about 0.10 ms over 1000 steps, roughly 0.1 microseconds of CPU per dispatch — one elapsed-time check and one atomic increment — with ranges that overlap almost completely; an earlier repetition put the median difference at about 0.03 ms. Read it as no measurable cost at this scale: configuring a budget a plan never hits is free next to the roughly 9 microseconds of step work it guards.

Checkpoint and resume on eight sequential `sleep 0.2` steps whose first run stops after five, checkpointed — the crash point. One arm resumes the full plan from the checkpoint (five steps skipped, three sleeps execute), the other restarts the full plan from scratch with a fresh checkpoint (eight sleeps execute, the baseline a crash costs without resume). The figure is the total wall clock of both runs, median of five interleaved repeats with the range across them; skip and ok counts were asserted every repeat:

```
checkpoint/resume, 8 sequential sleep 0.2 steps, first run stops after 5, total wall clock of both runs, median of 5 interleaved repeats, full runtime path
crash after 5 of 8 sleeps, resume from checkpoint           1638.08 ms   range 1633.39-1686.60 ms
crash after 5 of 8 sleeps, restart from scratch (baseline)  2694.06 ms   range 2657.14-2813.47 ms
```

A second repetition measured 1671.02 ms (range 1630.84–1678.28) against 2701.40 ms (range 2692.27–2703.53). Read it as arithmetic, not magic: resume saves exactly the five finished sleeps, about 1030–1056 ms of the roughly 2700 ms crash-and-restart total, landing where one uninterrupted eight-sleep run lands (about 1640 ms). Sleep steps are the honest shape for this measurement — the saving is work not repeated, whatever the work is — and they flatter nothing: a plan of instant steps saves instant steps. What the row proves is the counts: five steps recorded `skipped_checkpoint` and never dispatched, three executed, against eight executed on restart.

The checkpoint write itself, when nothing crashes — 1000 sequential `list_dir` steps checkpointing every step (serialize, append, flush, and sync per record) against no checkpoint, wall clock, median of 11 interleaved runs, two bench repetitions:

```
checkpoint overhead, 1000 sequential list_dir steps, wall clock, median of 11 interleaved runs, full runtime path
no checkpoint (baseline)                           12.165 ms   range 11.497-67.024 ms
checkpoint every step (flush + sync per record)    61.052 ms   range 17.151-78.438 ms
```

The second repetition put the checkpoint median at 22.512 ms (range 16.967–76.908) against a 12.801 ms baseline (range 11.593–67.915). Read that honestly: the sync is the cost, and on this shared VM its price swings — the median added cost per record was about 49 microseconds in one repetition and about 10 in the other, with ranges that overlap the baseline's own neighbour-load spikes. Against a step that does real work (a command spawn, a file write, a model call) tens of microseconds is noise; against 1000 instant steps it roughly doubles to quintuples the run at the median, which is the price of a record that survives power loss, paid per step. Checkpointing is opt-in per run for exactly this reason.

`hash_file` throughput on a 64 MiB file of deterministic pseudo-random bytes, through the full runtime path (registry, policy gate, sandbox, streamed reads), against `sha256sum` on the same file (spawn included) and against the raw in-memory hasher on the same bytes, which separates the compression core from file IO. Median of 7 interleaved repeats; the three digests are asserted equal every repeat, so a fast-but-wrong arm would fail the bench instead of winning it:

```
hash_file throughput, 64 MiB file, wall clock, median of 7 interleaved repeats, digests asserted equal
hash_file, full runtime path (64 KiB chunks)     457.49 ms   range 451.87-503.07 ms     139.9 MiB/s
sha256sum (baseline, spawn included)              86.45 ms   range 84.43-89.63 ms       740.3 MiB/s
in-memory hasher, same bytes (no file IO)        455.63 ms   range 442.26-488.23 ms     140.5 MiB/s
```

Two further repetitions put the medians at 474.32 ms (134.9 MiB/s) and 618.27 ms (103.5 MiB/s, a noisy run whose range started at 465.06 ms) for `hash_file`, against 88.08 ms (726.6 MiB/s) and 109.56 ms (584.1 MiB/s) for `sha256sum`. Read the gap honestly: this VM's CPU (AMD EPYC) has SHA extensions (`sha_ni`) and `sha256sum` uses them, while anvil's hasher is portable std-only Rust with no hardware acceleration, so the baseline is about 5x faster and that is the expected price of the no-new-crates rule, not a bug to explain away. The in-memory row landing on top of the file row says the work is compression-bound, not IO-bound — the file is page-cached after the first read, so the sandbox, policy gate, and chunked reads add nothing measurable at this size. What the number buys: at roughly 135-140 MiB/s, hashing a 10 MiB workspace file costs about 75 ms and a 1 MiB file about 7 ms, in constant memory, without an exec step or leaving the sandbox; a plan that hashes gigabytes should expect `sha256sum`-class tools to win and can say so in a `run_command` step under Exec policy. Correctness is not traded for the number: the digests matched `sha256sum` on every repeat, and the NIST vectors plus padding-boundary sizes are pinned in the tests.

Conditional steps, both directions. Overhead when the condition holds: a 1000-step `list_dir` chain (each step depends on the previous, so the coordinator decides every step) with no condition against the same chain carrying `when` outcome `ok` on the previous step and `when` `output_contains` on its stored output (which serializes that output per decision). And the saving when conditions fail: one root plus 999 dependents, unconditional against conditional on the root ending `failed` (it ends `ok`, so all 999 resolve `skipped_condition` in the coordinator and only the root runs). Each figure is the median of three bench runs, each run itself the median of 21 interleaved executions, process CPU time; ranges are across the three bench-run medians, and ok / condition-skipped counts were asserted every run:

```
conditional overhead, 1000-step list_dir chain, condition holds, median of 21 interleaved runs, full runtime path
1000-step chain, no condition (baseline)           39.313 ms CPU   range 38.541-40.192 ms CPU
1000-step chain, when outcome ok                   39.436 ms CPU   range 38.701-39.621 ms CPU
1000-step chain, when output_contains              39.595 ms CPU   range 38.794-40.416 ms CPU

conditional skip, root + 999 list_dir dependents, median of 21 interleaved runs, full runtime path
root + 999 dependents, unconditional (baseline)        14.471 ms CPU   range 13.775-15.089 ms CPU   1000 ok, 0 condition-skipped
root + 999 dependents, when root failed (all skip)      1.658 ms CPU   range 1.629-1.794 ms CPU   1 ok, 999 condition-skipped
```

Read the chain rows as no measurable cost: the median differences against the unconditional chain ranged from about -1.5 to +1.9 microseconds of CPU per step across repetitions — the sign flips, the within-run ranges (roughly 36-49 ms CPU, with one 129 ms neighbour-load outlier in a baseline run on this shared VM, load average about 2.9 while these were measured) overlap almost completely, and `output_contains` serializing a small stored output per decision does not separate from the outcome-only row. Against roughly 39 microseconds of coordinator, channel, and tool work per chain step, evaluating a condition is below what this measurement can resolve. Read the fan-out rows as arithmetic, not magic: resolving a condition-false step in the coordinator costs about 1.7 microseconds of CPU per skipped step against about 14.5 microseconds to dispatch and run it, so the conditional fan-out lands about 8.7x cheaper in CPU because 999 steps never dispatched — the saving is work not done, exactly the counts asserted, and a plan whose conditions mostly hold saves nothing. The chain's per-step cost itself is the dependency scheduler's (a sequential chain pays a coordinator decision and a worker wake-up per step); conditions ride on decisions the scheduler already makes.

Output expectations, overhead when the expectation holds: a 1000-step `list_dir` dependency chain with no expectation against the same chain carrying `expect` type object + `has_keys` on every step, and the same chain carrying all three checks (`output_contains` serializes the stored output per step). Each figure is the median of three bench runs, each run itself the median of 21 interleaved executions, process CPU time; ranges are across the three bench-run medians, and ok / expectation-failed counts were asserted every run:

```
expectation overhead, 1000-step list_dir chain, expectation holds, median of 21 interleaved runs, full runtime path
1000-step chain, no expectation (baseline)            107.496 ms CPU   range 103.318-107.612 ms CPU
1000-step chain, expect type + has_keys               107.060 ms CPU   range 103.438-110.899 ms CPU
1000-step chain, expect type + has_keys + contains    108.537 ms CPU   range 103.642-110.879 ms CPU
```

Read the rows as no measurable cost, with the machine stated: these were measured on the same shared VM at load average about 1.9, where the unconditional chain itself cost about 107 ms of CPU against about 39 ms when the conditional rows above were measured — the interleaved within-bench comparison is the comparable part, not the absolute chain cost. At the median of medians the differences are about -0.4 ms (type + has_keys) and +1.0 ms (all three checks) over 1000 steps; per bench run the type + has_keys difference ranged from about -0.4 to +3.3 microseconds of CPU per step and the all-three difference from about +0.3 to +3.4, with the within-run ranges (roughly 85-157 ms CPU) overlapping almost completely. The all-three row landed at or above the baseline in every run, which is the direction serializing a small stored output per step should cost, but at this scale the check is below what the measurement can resolve against roughly 107 microseconds of coordinator, channel, and tool work per chain step. An expectation that fails costs no extra work worth pricing either: it records the failure and the dependents skip in the coordinator, the conditional fan-out arithmetic above.

Run it yourself: `cargo run --release --bin bench` (or one section, for example `cargo run --release --bin bench -- conditional`). Numbers vary by machine; the runtime overhead sits in microseconds, far below model latency.

## Safety model

1. **Permission levels.** Every tool declares ReadOnly, Write, or Exec. The policy file allow-lists Write and Exec tools by name. Anything not listed is denied and recorded, never executed.
2. **Workspace confinement.** File tools resolve every path inside the workspace. Parent components, absolute escapes, and symlink escapes are rejected before any IO. `search_text` applies the same rule during its walk.
3. **Command limits.** `run_command` runs with a hard timeout (the child is killed) and capped stdout/stderr. The policy sets the ceiling; a step's `timeout_ms` can only tighten it.
4. **Trace everything.** Every step lands in the JSONL trace with its status and latency, including denials and timeouts. `anvil report` makes that audit readable, and `--compare` makes a change between two runs a signed number per tool and status instead of an eyeball; malformed trace lines are counted and named in both, never silently dropped.
5. **Parallelism changes timing, not authority.** A group only overlaps execution. Every step in a batch passes the same policy gate, sandbox, timeout, and trace as a sequential step, and the trace stays in step order so the audit reads the same either way. The worker pool is an operator-set concurrency cap (`max_workers` in the policy): a plan can request a group, but it cannot widen the pool it runs on.
6. **Result passing moves data, not authority.** A substituted value passes the same policy gate, sandbox, and tool validation as a literal: a referenced `../outside.txt` path is denied by the sandbox, and a referencing write step is denied when write is not allow-listed. A reference is only ever to an earlier step the referencing step directly depends on, validated at load, and a referenced step that did not complete ok skips the referencing step rather than letting it run on a placeholder.
7. **Retries are bounded by the operator, not the plan.** A step may declare `max_retries` and `retry_backoff_ms`, but the policy's `max_retries_cap` and `max_backoff_ms` clamp both, so a model-written plan cannot retry forever or sleep unboundedly between attempts. Only a failed or timed-out attempt is retried; a denial is final on the first attempt, so retries can never wear down the policy gate or the sandbox, and every attempt is recorded in the trace.
8. **Dependencies only ever narrow what runs.** A `depends_on` edge can delay a step until its dependencies complete ok, or skip it entirely when one does not; it can never make a denied step run, widen the pool, or reorder a step ahead of its dependencies. Unknown ids, duplicate ids, and cycles are rejected before anything executes, and every skip is traced with the dependency that caused it.
9. **Validation executes nothing.** `anvil validate` applies the structural checks, the policy gate, and the sandbox's path resolution to a plan without running a step, spawning a process, or creating a file or the workspace itself, so checking a plan can never be the thing that harms the workspace. It predicts denials; it does not grant anything, and the run re-applies every check to the values it actually sees, including substituted ones validation could not know.
10. **The run budget is the operator's, not the plan's.** `max_run_ms` and `max_tool_calls` in the policy bound the whole run; a plan may tighten either for itself but never widen it or switch it off, steps dispatched after exhaustion are recorded `skipped_budget` with reason `budget_exhausted` (dependents included) instead of running or vanishing, and retries reserve budget again, so a model-written plan cannot spend past the operator's run cost by retrying.
11. **A checkpoint records history; it grants nothing.** Resume skips only steps recorded `ok`, feeds dependents their stored outputs, and puts every step that executes through the same policy gate and sandbox as a fresh run — a denied step stays denied, a stored escaping path stays denied. A missing, foreign, or corrupt checkpoint (past a torn final line) is an error before anything executes, never a silent fresh run or a half-applied resume. The checkpoint file is trusted, plaintext input and is protected like the plan and policy.
12. **Stored output is bounded by the operator, not the plan.** `max_output_bytes` in the policy caps every tool's stored result; a step may tighten its own cap but never widen it or switch it off, truncation is always marked with the original size and the cap, and dependents receive the truncated value — so a plan cannot smuggle an unbounded output into the next step's args or the caller's context, and cut data cannot pass as complete.
13. **A digest grants nothing.** `hash_file` is read-only and sandbox-confined exactly like `read_file`: it runs without an allow-list because it can only read inside the workspace, escapes are denied and never retried, and the digest it returns is ordinary step output — feeding it to a dependent write still passes that write through the policy gate.

14. **A condition grants nothing.** A `when` condition decides only whether a step is attempted: it licenses exactly its named dependency to have ended non-ok, every other dependency must still complete ok, and a step whose condition passes passes the same policy gate, sandbox, reference substitution, and budget reservation as an unconditional step — a fallback write is denied when write is not allow-listed. The condition step must be a direct dependency, validated at load, so a condition is only ever evaluated against a settled outcome, and a condition-false step is recorded `skipped_condition`, never dropped.

15. **An expectation grants nothing.** An `expect` expectation only decides whether a tool's success counts as `ok`: the step passes the same policy gate, sandbox, budget reservation, and output cap as a step without one, the check runs on the stored output dependents would receive, and a failure is recorded `failed_expectation` with the output kept and every failed check named — never silently passed, never retried into repeating side effects, and never folded into `failed` where a scorer could not tell a broken tool from a wrong-shaped answer. Malformed expectations are rejected at load, so a typo cannot become a check that tests nothing.

## Tests

`cargo test` — 251 tests, all passing:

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
- bounded worker pool: an in-process probe tool records peak concurrency inside a 12-step batch and proves it never exceeds the cap of 3 (and does overlap); a pool of 1 matches sequential execution in stream order, statuses, and wall-clock timing; outcomes and trace stay index-ordered under a pool narrower than the batch while the stream follows completion order; a panicking and a failing step inside a pooled batch are recorded and the steps queued behind them still run; `max_workers: 0` is rejected at policy load, at runtime start, and by the CLI; the default width is 4
- dependency scheduling: a diamond runs root first and join last with branches between, outcomes and trace index-ordered and carrying `id`/`depends_on`; a chain listed in reverse file order still executes in dependency order and the last step observes the earlier writes; two-step, three-step, and self cycles are rejected naming the loop; unknown, duplicate, repeated, and blank ids are rejected; a failed dependency skips its dependents transitively without running them (their writes never happen), each skip naming the dependency and its status in the outcome and the trace, counted separately from failures; an independent branch completes while another fails, and a join over both is skipped; denied and timed-out dependencies skip their dependents the same way; a probe tool proves the pool cap of 3 holds across twelve simultaneously-ready children and that they overlap; four independent sleeps between root and join overlap in wall clock; a plan without `depends_on` behaves exactly as before (group, barrier, failure isolation, trace lines with no `id`/`depends_on` fields) and the shipped examples still parse; mixing `group` and `depends_on` is rejected; the CLI runs the deps example clean

- retries: a flaky shell command (counter file in the workspace) fails twice and recovers on the third attempt, every attempt traced with number, outcome, and backoff while a single-attempt step's trace line keeps the old shape; exhausting retries fails the step with the last attempt's exit code and output kept; a nonzero exit without retries is one failed attempt with stdout/stderr in the result and none of it in the trace; policy denial, sandbox denial, unknown tool, and bad arguments are never retried; a generic tool error and a missing-file read are retried, as is a timed-out attempt; the policy cap clamps a plan asking for 10 retries to the cap, a cap of 0 disables retries, and the default cap is 3; backoff doubles from the declared base and is actually slept (inside the step's latency), and the policy backoff cap clamps a 60-second declared base to 5 ms delays; the delay schedule caps and saturates on huge declared values, a backoff without `max_retries` is inert, and an omitted backoff takes the capped default; success on retry unblocks dependents, exhausting retries skips dependents transitively (a skipped step's own `max_retries` never runs it) while an independent branch completes; a retry inside a parallel group keeps batch order; the report shows attempts per retried step and no retried section on a plain trace; the CLI runs the retry example clean
- result passing: a write-read-write chain passes content by reference with `resolved_from` traced, no output dumped into the trace, and the args hash covering the resolved args; a search-read-write pipeline reads the top hit by referenced `matches.0.path` and writes a summary embedding count, path, and content by template, repeated references named once; a diamond join references both branches; the object form preserves JSON types (number, boolean, object, array, nested field, whole output, references nested in arrays and objects) while the template form stringifies non-strings as compact JSON, inserts the whole output without a path, and always produces a string; a failed or denied referenced step skips the referencing step without running it, traced with the reason; a path missing from an ok output fails the step without running it and skips its dependents; unknown, self, forward, dependency-less, and transitive-only references are rejected at load naming the step and id, as are malformed reference objects and templates; a substituted traversal path is still denied by the sandbox for both read and write; the policy gate still denies a referencing write step; the CLI runs the refs example clean and the report names the fed steps

- validation: a clean plan reports no issues with a true summary (step count, scheduling, width, depth, permission counts, predicted denials); validating a plan whose steps would create files creates neither file and leaves the workspace empty, and a missing workspace is warned about and not created; unknown tools are errors counted separately from predicted denials; write and exec steps the policy does not allow-list are predicted denials while read-only steps pass under the default policy; `..`, nested `..`, absolute-outside, and symlink-escape literal paths are workspace-escape errors, an absolute path inside the workspace passes, and without a workspace it is an unverifiable warning; a dependency cycle, duplicate ids, an unknown dependency, and bad output references (no licensing edge, unknown id, malformed template) are structural errors reported alongside the per-step findings in one pass, with width and depth 0 on an invalid graph, and malformed JSON is one structural error with no steps; retry, backoff (base and later exponential delay), and timeout clamps are warnings with both numbers named, as are an inert backoff and retries disabled by a zero cap; missing and mistyped required arguments are errors while typo'd and mistyped optional arguments warn; a dependency diamond reports width 2 and depth 3 with effective parallelism capped by the pool, and parallel groups report the largest batch and the batch count; a referenced path is unverifiable rather than an escape; ineffective allow-list entries warn and a zero pool is a policy error; a step denied by both gate and sandbox counts once in predicted denials; a programmatically built plan is structurally rechecked; the CLI exits 0 on the warnings-only example without creating its workspace, exits 1 with JSON naming the escape on the demo plan without creating its files, and exits 2 on a missing plan file
- report depth and comparison: per-tool outcome counts split the count by final status (an unrecognized status lands in `other`, counted), per-tool latency totals sum to the report total with shares of it, p99 and ok rate are exact on known inputs, retries and backoff aggregate per tool and per run, run ids are distinct in first-seen order with empty ids omitted, slowest steps carry their share with ties in trace order and a caller-sized list, an empty trace reports zeros and compares clean, the JSON report carries the same numbers, comparison deltas are new minus old per status and per tool, tools only in one trace are named and still get a delta row from zero, a percent delta against an old zero is `n/a` in text and `null` in JSON, malformed lines are counted on both sides of a comparison, and the CLI runs `--json`, `--compare`, and `--slowest` with exit 2 on unknown arguments, a missing `--compare` file, a non-numeric `--slowest`, and missing trace files
- output size limits: the policy default is 65536, absent means the default, and `0` is the operator's explicit no-cap; the effective cap clamps a step declaration to policy (tightening honoured, widening and `0` clamped, a step may cap itself under an uncapped policy); serialized-size measurement matches serde_json exactly, including escapes at scan-chunk boundaries and a 100000-byte string; output exactly at the cap is stored whole and one byte over truncates with stored size at or under the cap, structure and small fields kept, and a marker naming the string size, the whole output size, and the cap; multi-byte characters are never split and no replacement character appears; escape-heavy content still fits the cap; two long strings share the cut at a common water level while a small string survives whole; an output with no strings becomes a preview wrapper carrying the counts; a cap smaller than the structure plus marker stores the marker whole with the true stored size recorded; a truncated `read_file` keeps the file's true `bytes` beside cut content, with outcome, trace, and summary accounting agreeing and no output in the trace; untruncated steps record the flag false and denied steps omit the fields; dependents receive the truncated value by both template and object reference while the file on disk stays whole; a plan cannot raise the cap at runtime, a zero policy cap stores output whole, and a failed command's kept output is capped and counted; validation warns on output-cap clamps and on literal `write_file` content over the cap (naming both sizes and that the write itself writes whole) without executing or creating anything, and stays silent on tightening, under-cap, and referenced content; the report aggregates truncations and byte totals per tool and per run in text and JSON, diffs them in comparisons, and renders old traces with no truncation section; the CLI marks truncated steps with both sizes and counts them

- run budget: policy defaults, absent, and `0` all mean no budget, and set values parse; the effective budget clamps a plan declaration to policy per axis (tightening honoured, widening and `0` clamped, a declaration standing under an unlimited policy, axes independent); a budget never hit leaves statuses, summary, and trace shape unchanged; a tool-call budget skips the rest of a sequential plan with status, skip reason, detail, latency 0, and no files written, counted separately from failures and traced in order; a wall-clock budget skips steps dispatched after it elapses while the in-flight sleep finishes past it; a plan budget tightens at runtime and cannot widen past policy; dependents of a budget-skipped step cascade as budget skips naming the dependency while an independent root already dispatched completes; a parallel group's remaining slots go to the earliest indices deterministically and the barrier after it is refused; denied and unknown-tool steps consume tool-call slots; retries consume budget, a refused retry does not run the command and leaves the step failed with a `budget_exhausted` note, and a wall-clock budget refuses a retry after its backoff; validation warns on both budget clamps with both numbers, predicts budget skips from `max_tool_calls` below the step count, warns on retries that could spend past the cap and on a finite `max_run_ms` it cannot time, and stays silent with no budget set; the report aggregates budget skips per tool and per run in text and JSON, diffs them in comparisons, keeps dependency skips separate, and renders a plain trace with no budget section; the CLI runs the budget example with 2 budget-skipped steps counted, exit code 1, and the over-budget file never written

- checkpoint and resume: every completed step appends a checkpoint record with step index and id, tool, status, stored output, and attempts, while the trace still never carries the output; resume skips the `ok` steps as `skipped_checkpoint` (latency 0, no attempts, skip reason `checkpoint`, counted separately from ok, no budget consumed) and a dependent's reference resolves from the stored output after the source file is deleted, with the skipped write not recreating it; a failed step re-runs on resume, its new `ok` record lands last in the same file and governs a third run, and a checkpoint-skipped step appends no record; a denied step re-runs and stays denied under the same policy, then executes when the policy allows it; an unknown step id, an unknown step index, and a tool mismatch are errors with nothing executed; a truncated final line is tolerated and its step re-runs, a corrupt middle line and an `ok` record without output are errors naming the line; a missing resume file is an error, never a silent fresh run; records are visible in the file as each step completes (read back inside the stream sink), proving per-record flushing; a fresh checkpoint run truncates stale records; group-plan steps without ids checkpoint and resume by index; checkpoint skips consume no tool-call budget; the policy gate still denies a dependent write fed by stored output and the sandbox still denies a stored escaping path; a reordered plan resumes by step id; a dependency skip is recorded with 0 attempts and the step runs after the root is fixed; the report aggregates checkpoint skips per tool and per run in text and JSON, diffs them in comparisons, keeps dependency skips separate, and renders a plain trace with no checkpoint section; resuming to a different checkpoint file seeds it with the resumed `ok` records so it stands alone afterwards, and an empty checkpoint file runs everything; the CLI runs the checkpoint example, resumes with 3 checkpoint-skipped and the deleted summary not recreated at exit 0, and exits 2 on a missing resume file

- hash_file: the NIST vectors (empty, `abc`, the 448-bit message, one million `a`) and padding/block boundary sizes 55/56/57/63/64/65/119/120 match independently computed digests; every split of a 200-byte message and odd chunk sizes (1 to 65537) over 100000 bytes match the one-shot digest, proving the streaming path; the tool returns digest and byte count for a text file, a binary all-byte-values file `read_file` could not return, an empty file, and a 1 MiB patterned file against a hardcoded digest; it runs under the default policy with no allow-list while a write beside it is denied; `..`, nested `..`, absolute, and symlink escapes are denied with no result, while an inside-workspace symlink hashes its target; a missing file, a directory, and the workspace root fail (the directory named as such), and missing/mistyped `path` fails without running; the registry lists it read-only with one required `path` argument; validation passes a clean `hash_file` step under the default policy and predicts the denial on an escaping literal path; the digest feeds a dependent write by template reference; the CLI lists it in `anvil tools` and runs the hash example clean, digest file written

- conditional steps: `when` outcome `ok` runs and `not_ok` records `skipped_condition` (skip reason `condition_false`, latency 0, no attempts, counted separately from failures and dependency skips, detail naming the condition step and its actual status, the gated write never happening); a fallback runs after a failed primary while the success step condition-skips and a dependent of the fallback verifies its output; a fallback runs after a denied primary under the default policy (`denied` and `not_ok` both match, `failed` does not); `timeout` and `unknown_tool` are distinct outcomes that `failed` does not match; `skipped` matches a dependency skip and rescues its dependent; dependents of a condition-skipped step cascade as `skipped_dependency` transitively naming it, while dependents conditioning on its `skipped` or `not_ok` outcome run; the outcome matching table pins `skipped_checkpoint` as `ok` only; `output_contains` true and false (detail naming the absent text without quoting the needle), case-sensitive, never matching a step with no output, both fields required to hold, a failed command's kept output matching, and the stored capped output being what is tested (needle past the cap misses, truncation marker matches); the condition is evaluated on the final outcome after retries; other dependencies must still complete ok or the step skips naming the failed one, and condition false wins over another dependency's earlier failure; the policy gate and sandbox still deny a fallback whose condition passes; a condition-false step consumes no run budget while a passing fallback is refused `skipped_budget` when the budget is exhausted, including a dependent conditioning on a budget-skipped step; referencing a non-ok condition step's output skips at dispatch; an independent branch and join complete with a fallback; the condition step may appear later in the file; resume re-evaluates a condition-skipped step against the checkpoint `ok`, a checkpoint-ok fallback is not re-evaluated, and `output_contains` tests checkpoint stored output; unknown, non-dependency, transitive-only, dependency-less, and self condition steps, an empty condition step, a condition declaring neither test, an empty `output_contains`, mixed group/condition scheduling, an unknown condition key, and a bad outcome word are all plan errors; a programmatically built malformed condition fails without running instead of hanging; trace and summary carry the condition as authored with unconditional steps omitting it; legacy group and dependency plans are unchanged with no condition fields; validation lists conditional steps with their conditions in text and JSON, warns `condition_reference` on the reference trap in both forms and stays silent on the sound `ok` shape, and reports an invalid condition as a structural error with the step still listed; the report aggregates condition skips per tool and per run in text and JSON, diffs them in comparisons, keeps outcome counts splitting the tool count, and renders a plain trace with no condition section; the CLI validates and runs the conditional example (fallback file written, 1 condition-skipped, exit 1 for the deliberate primary failure)
- output expectations: a passing expectation leaves the step `ok` with no failure recorded; every type word passes on a value of that type (integer and float both `number`) and a mismatch names the actual and expected types with the stored output kept, counted separately from `failed`; `has_keys` passes on present keys, names every missing key in declared order, fails a non-object output naming what it was, and counts top-level keys only; `output_contains` is a case-sensitive substring of the stored output with the needle not repeated in the reason, and every failed check is named in one reason when several fail; the check runs on the stored capped output (a needle past the cap misses, the truncation marker matches); failed, denied, and unknown-tool steps keep their own statuses unchecked with the expectation still traced; dependents of a `failed_expectation` step skip transitively naming it while fallbacks conditioning on `expectation_failed` and `not_ok` run and ones conditioning on `failed` or `ok` condition-skip, with the outcome-word matching table pinned; referencing an expectation-failed step's output skips at dispatch; expectations work with no dependency edge in a parallel group without stopping batch-mates or barrier steps; an expectation failure is never retried (counter file proves one run under `max_retries: 3`), while a failed attempt retries and the recovered attempt's wrong shape ends `failed_expectation` with both attempts traced; a `failed_expectation` step checkpoints with its status and stored output and re-runs on resume after the input is fixed, its dependent then running; an expectation declaring no test, empty `has_keys`, a blank or repeated key, `has_keys` beside a non-object type, and an empty `output_contains` are plan errors naming the step, as are an unknown key, a bad type word, and wrongly shaped values at parse; a programmatically built malformed expectation fails without running its tool; trace and summary carry the expectation as authored and the failure reason with no output in the trace, and legacy plans render no expectation fields; validation lists steps with expectations in text and JSON without executing, reports a malformed expectation as a structural error with the step still listed, and still predicts denial on an expectation step; the report aggregates expectation failures per tool and per run in text and JSON, diffs them in comparisons, keeps outcome counts splitting the tool count, and renders a plain trace with no expectation section; the CLI validates and runs the expectation example (fallback file written, 1 expectation-failed, exit 1 for the deliberate expectation failure)

## Limits, stated honestly

- The plan is a static list. There is no model in the loop yet; a model adapter that produces the next step from the previous result is the next increment.
- `run_command` uses `sh -c`. It is confined by timeout, output cap, and working directory, but it is not an OS-level sandbox (no namespaces or seccomp yet). Treat Exec policy as a gate, not a jail.
- Per-step timeouts interrupt only `run_command`. File tools run to completion; they are bounded by size and scan caps instead.
- `search_text` is a literal scan, not an index. On very large trees it re-reads files on every call and stops at 5000 files; grep remains slightly faster on the benchmark tree.
- No `http_get` tool yet; it needs a TLS dependency decision and is planned.
- Trace args are hashed, not stored, by design. Debugging a run means re-running with the plan in hand.
- Parallel batches and independent dependency branches have no write coordination: two `write_file` steps that can run at the same time writing the same path race, and the last writer wins with no error. Keep same-path writes in different batches separated by a barrier, or order them with a `depends_on` edge. CPU-bound tools running concurrently contend for cores, so their speedup is bounded by the machine, as the benchmark row shows.
- The worker pool bounds threads, not memory or time. Queued steps' arguments are already in memory with the plan; each running step can hold up to its output cap. A hung step keeps its worker until it ends — `run_command` steps are cut off by their timeout, but file tools run to completion, so a stuck file tool can hold a worker indefinitely and stall the steps queued behind it, and in a dependency plan every dependent behind it as well. Workers are spawned per batch (or per dependency run) rather than kept alive, and dispatch is plain step-index order with no priorities.
- The dependency graph is static. It is fixed by the plan file: no dynamic spawning and no edges added at run time. Every edge requires ok except the one a conditional step's `when` names, and that exception is narrow by design: one direct dependency, one outcome word, one substring, no expressions or combinators, no condition on several steps at once, and no else branch beyond an `ok`/`not_ok` pair of steps. Groups and `depends_on` cannot be mixed in one plan. Skip is final for the run; only a step that ran and failed can retry, inside its own dispatch, and a condition is evaluated once, when its named dependency settles — there is no polling or re-checking.
- Retries repeat side effects and re-run the identical call: a retried command runs again, so non-idempotent steps can double-apply, and a deterministic failure burns its attempts and backoff before failing as it would have at once. There is no overall step deadline (each attempt gets the full per-step timeout; the worst case is attempts times timeout plus backoff, bounded by the policy caps), no jitter (steps that fail together retry together), and no live streaming of attempts — `--stream` reports the step once, at its final outcome, with every attempt in its trace line.
- Validation is a static check against the policy and the workspace as they are now. It cannot predict runtime failures (missing files, nonzero exits, empty searches feeding references, timeouts, dependency skips), cannot judge values substituted from earlier outputs (reported unverifiable; the gate and sandbox judge them at dispatch), checks symlink escapes only when the workspace exists, and reports the first structural error only, as plan loading does, alongside the per-step findings. A clean validation means the plan is sound to run, not that the run will succeed.
- Result passing holds every completed step's output in memory for the whole run and clones each substituted value into the referencing step's args, so large outputs referenced by many steps cost memory and copies. References consume completed outputs whole; there is no streaming or partial-output reference, no wildcard or filter in paths, no default for a missing path (the step fails without running), and no escape for a literal `{{` in a string argument. A reference requires a direct `depends_on` edge to an earlier step, so group/barrier plans cannot use references at all.
- The report aggregates only what the trace recorded: args are hashed, so no per-argument breakdown, and there are no timestamps, so totals and shares are of summed step latency (a parallel run's wall clock is smaller), with no timeline and no wall-clock figure. Percentiles are nearest-rank, so on a tool with few steps p95/p99 are just its slowest steps. Comparison aligns tools and statuses, not steps, and reads both traces fully into memory; a trace far beyond 10,000 steps costs memory and parse time in proportion (about 1.5 microseconds of CPU per line measured), with no streaming or sampling mode.
- The run budget bounds dispatch, not execution: in-flight and pool-queued steps finish (or time out under their own `timeout_ms`), so wall clock can exceed `max_run_ms` by the longest in-flight step, and a step reserved before the deadline but queued behind the pool still runs. `max_tool_calls` counts calls dispatched, retries included, not their cost: one expensive command is one call, and there is no token or money budget. The clock is elapsed wall time including queueing and backoff, not CPU time. Validation predicts tool-call exhaustion arithmetically but cannot time the wall-clock axis.
- The output cap bounds stored output, not production: `read_file` reads the whole file and `run_command` capture is bounded by `output_cap_bytes` before `max_output_bytes` applies, so peak memory during a step can exceed the cap. Measuring every output is a linear string scan paid even at cap `0` (sizes are always traced). A cap below the structure-plus-marker minimum stores the marker and exceeds the cap with the true size recorded; an output with no strings to cut becomes a preview wrapper whose original fields dependents cannot reference; array-heavy outputs are cut by shortening their strings, not by dropping entries.

- `hash_file` is SHA-256 only, with no algorithm argument, no byte-range or tree hashing, and no caching — every call re-reads the whole file (streamed, so memory is constant, but the IO is repeated). The from-scratch hasher has no SHA-NI/SIMD acceleration and runs about 5x slower than `sha256sum` on a CPU with SHA extensions (roughly 135-140 MiB/s here); it is a content fingerprint, never a password hash or MAC. A file that changes while being hashed yields the digest of the bytes actually read, which may be a mix of versions; there is no snapshot or locking.
- Checkpointing is at-least-once, not exactly-once: a step whose side effect landed but whose record did not (crash between tool return and record flush, torn final line) re-runs on resume, so side-effecting steps must be idempotent. Stored outputs are plaintext in the checkpoint file and are the capped values, not the originals; the file is trusted input (a hand-written `ok` record skips its step) and resume trusts an `ok` step's effects still exist in the workspace. There is no plan hash — identity is step id plus tool — so editing a step's args under the same id resumes past the old call. The per-record flush and sync cost tens of microseconds on this VM, which instant-step plans feel and real-work plans do not.

- Conditional steps decide on settled outcomes only, and `output_contains` is a substring over the stored output's compact JSON, not a query: it matches keys and punctuation, needs JSON-escaped needles for quotes and backslashes, cannot extract a field or compare a number, and cannot see output the cap cut away. Validation lists conditions and checks their structure but cannot predict whether they hold, so a clean validation says nothing about which branch a run will take. A fallback cannot consume its failed primary's output by reference — references resolve only from `ok` outputs — so a fallback that needs the failure's details must re-derive them (read the file, re-run the probe) rather than receive them.
- Output expectations assert shape, not correctness: `has_keys` proves a top-level key exists, not that its value is right, and there is no per-key type, nested path, array check, regular expression, value equality, or numeric comparison. The check runs only on tool success, against the stored capped output, so it cannot see output the cap cut, cannot expect a failure (condition a dependent on `failed` instead), and is never retried — a genuinely transient output shape must be expressed as a failing probe step that retries as a failure. Validation lists expectations and checks their structure but cannot predict whether they hold, so a clean validation says nothing about which steps will end `failed_expectation`.

## Roadmap

- Model provider adapters (streaming step generation from the trace so far)
- MCP client: call external MCP servers as tools, permission-mapped
- `http_get` with allow-listed hosts
- OS-level command sandboxing (namespaces on Linux)
- Dynamic step spawning on top of the static dependency graph (a model adapter adding steps as results land)
- Companion Rust projects (tokenizers, data tools, small services) live in the **rustagent** repository; anvil stays the flagship runtime.

## License

MIT
