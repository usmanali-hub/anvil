use crate::condition::Condition;
use crate::expect::Expectation;
use serde::Serialize;
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

/// One attempt of a step that was retried: its 1-based attempt
/// number, the outcome status of that attempt, how long the
/// attempt itself ran, and the backoff delay slept after it
/// before the next attempt (omitted on the final attempt, and
/// when the delay was 0). The final attempt's status is the
/// step's status; the earlier ones are the failures that were
/// retried. Detail carries the attempt's failure reason, never
/// the tool's output.
#[derive(Debug, Clone, Serialize)]
pub struct AttemptRecord {
    pub attempt: u32,
    pub status: String,
    pub latency_ms: f64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub backoff_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// One trace line per executed step. The shape mirrors what an
/// agentbench-style scorer consumes: step, tool, args hash, status, latency.
///
/// Steps in a dependency-scheduled plan also carry their `id` and
/// `depends_on` list, so a scorer can reconstruct the dependency
/// graph and check that every step ran only after its dependencies
/// completed ok (or was skipped naming the one that did not). A
/// step whose args were built from earlier steps' outputs also
/// carries `resolved_from`, the ids that fed it, without dumping
/// the outputs themselves into the trace; its `args_hash` is the
/// hash of the resolved args the tool actually saw. A step that
/// took more than one attempt carries `attempts`, one record per
/// attempt with its number and outcome, so every attempt is in
/// the trace while the line itself stays the step's final
/// outcome; its `latency_ms` then covers all attempts and the
/// backoff slept between them. A step that produced an output
/// also carries `output_original_bytes`,
/// `output_stored_bytes`, `output_truncated`, and
/// `output_cap_bytes` (the effective cap, `0` for no cap), so
/// a scorer can see what the stored output cost and whether
/// it was cut to fit the operator's limit; the output itself
/// is never in the trace. A step the run budget refused
/// carries status `skipped_budget` and
/// `skip_reason: "budget_exhausted"`, so a scorer can tell a
/// budget skip from a dependency skip without parsing the
/// detail. A step a resumed checkpoint already recorded
/// `ok` carries status `skipped_checkpoint` and skip reason
/// `checkpoint`, latency 0: it did not run in this run, and
/// its stored output (never in the trace) fed dependents. A
/// conditional step carries its `when` condition as authored,
/// so a scorer can tell a fallback that ran because its
/// primary failed from an ordinary dependent, and a step
/// whose condition did not hold carries status
/// `skipped_condition` and skip reason `condition_false`.
/// A step declaring an `expect` expectation carries it as
/// authored, and a step whose tool succeeded but whose
/// stored output failed it carries status
/// `failed_expectation` with `expectation_failure` naming
/// every check that failed (the output itself is never in
/// the trace, as ever).
/// All of these fields are omitted when absent, so
/// traces of plans without dependencies, references, retries,
/// or a budget keep their earlier shape exactly, and a step
/// that produced no output omits the output fields.
#[derive(Debug, Clone, Serialize)]
pub struct TraceRecord {
    pub run_id: String,
    pub step: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub tool: String,
    pub permission: String,
    pub args_hash: String,
    pub status: String,
    pub latency_ms: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// The step's `when` condition as authored, present only
    /// on conditional steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<Condition>,
    /// The step's `expect` expectation as authored, present
    /// only on steps declaring one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expectation: Option<Expectation>,
    /// Why the stored output failed the expectation, naming
    /// every check that failed, present only on a
    /// `failed_expectation` step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expectation_failure: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_from: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<AttemptRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_original_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_stored_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_cap_bytes: Option<usize>,
    /// Why a step was skipped without running, when the reason
    /// has a name: `budget_exhausted` on a `skipped_budget`
    /// step, `checkpoint` on a `skipped_checkpoint` step,
    /// `condition_false` on a `skipped_condition` step.
    /// Dependency skips name their dependency in `detail`
    /// and omit this field, as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl TraceRecord {
    /// The record as one JSON line, the same text the trace file
    /// stores and `--stream` prints.
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// FNV-1a hash of the canonical JSON of the args. Stable across runs, so a
/// scorer can group identical calls without storing raw arguments.
pub fn args_hash(args: &Value) -> String {
    let text = serde_json::to_string(args).unwrap_or_default();
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

pub struct TraceWriter {
    file: std::fs::File,
}

impl TraceWriter {
    pub fn create(path: &Path) -> std::io::Result<TraceWriter> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(TraceWriter { file })
    }

    pub fn write(&mut self, record: &TraceRecord) -> std::io::Result<()> {
        writeln!(self.file, "{}", record.to_json_line())?;
        self.file.flush()
    }
}
