//! Checkpoint and resume: a JSONL record per completed step,
//! appended and flushed (and `sync_data`-ed) as each step
//! finishes, so a crash keeps the work already done. A later
//! run with `--resume <file>` loads the checkpoint: steps
//! whose last record is `ok` are not executed again — they
//! are recorded `skipped_checkpoint`, and their stored output
//! feeds `$from_step` / `{{steps...}}` references exactly as
//! a fresh `ok` output would. Every other recorded status
//! (failed, denied, timed out, unknown tool, skipped) and
//! every unrecorded step executes normally, through the same
//! policy gate and sandbox as a fresh run: a checkpoint
//! records what already happened, it grants no permission
//! for anything that runs on resume.
//!
//! Record shape, one JSON object per line:
//!
//! ```json
//! {"step":0,"id":"write-input","tool":"write_file","status":"ok","output":{...},"attempts":1}
//! ```
//!
//! `id` is omitted for a step without one; such a step is
//! matched on resume by its index (and tool name). A step
//! with an id is matched by id, so reordering the plan file
//! does not break resume, but the recorded tool must still
//! match the plan's tool for that step — a mismatch means
//! the plan changed under the checkpoint and is an error.
//! `output` is the step's stored result (after the output
//! cap), present exactly when the step produced one; it is
//! plaintext JSON in the file, like the plan itself.
//! `attempts` is how many attempts the step took in the run
//! that recorded it. `detail` rides along when the outcome
//! had one.
//!
//! Loading rules, stated exactly:
//!
//! - A missing resume file is an error, never a silent fresh
//!   run: the operator asked to resume, and quietly
//!   re-executing side-effecting steps because a path was
//!   mistyped is the failure this feature exists to prevent.
//! - A record naming a step id the plan does not carry (or,
//!   for an id-less record, an index past the plan's end) is
//!   an error, raised before anything executes. A checkpoint
//!   from a different plan must not half-apply.
//! - The last record for a step wins. Resuming with
//!   `--checkpoint` pointing at the same file appends the
//!   newly executed steps' records, so a step that failed in
//!   run one and succeeded in run two ends with an `ok`
//!   record last, and a third run skips it.
//! - A corrupt final line is tolerated and ignored: that is
//!   the crash-mid-write case, a partial record for a step
//!   that may or may not have finished, and the safe reading
//!   is "not recorded", so the step re-runs. A corrupt line
//!   anywhere earlier is an error — earlier lines were
//!   flushed complete, so damage there means the file was
//!   edited or corrupted, not crashed into. Blank lines are
//!   ignored anywhere.
//! - An `ok` record without an `output` field is corrupt
//!   (subject to the final-line rule): resuming dependents
//!   on an invented output would be worse than re-running.
//!
//! What checkpointing does not do, stated plainly: it is not
//! transactional and not exactly-once. A step whose side
//! effect landed but whose checkpoint record did not (crash
//! between the tool returning and the record flushing, or a
//! torn final line) re-runs on resume, so side-effecting
//! steps must still be idempotent, exactly as with retries.
//! The stored output is the capped value dependents saw, not
//! the tool's original. And the file is trusted input: a
//! hand-written `ok` record skips its step, so whoever can
//! write the checkpoint can decide what does not run —
//! protect it like the plan and policy files.

use crate::plan::Plan;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Statuses a checkpoint record may carry: every status the
/// runtime records. Anything else is a corrupt record.
const KNOWN_STATUSES: [&str; 10] = [
    "ok",
    "denied",
    "failed",
    "timeout",
    "unknown_tool",
    "skipped_dependency",
    "skipped_budget",
    "skipped_checkpoint",
    "skipped_condition",
    "failed_expectation",
];

/// One completed step, as recorded in the checkpoint file.
#[derive(Debug, Clone, Serialize)]
pub struct CheckpointRecord {
    /// Step index in the plan that recorded it. Identity on
    /// resume is the id when present; the index matches
    /// id-less steps and is kept for readability otherwise.
    pub step: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub tool: String,
    pub status: String,
    /// The step's stored output (after the output cap),
    /// present exactly when the step produced one. Only an
    /// `ok` record's output is used on resume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    /// Attempts the step took in the recording run (0 for a
    /// step that never ran, e.g. a dependency skip).
    pub attempts: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl CheckpointRecord {
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Where a run checkpoints to and/or resumes from. Both may
/// be set, and may name the same file: the resume file is
/// loaded first, then newly executed steps append their
/// records to the checkpoint file.
#[derive(Debug, Clone, Default)]
pub struct CheckpointOptions {
    /// Append a flushed record per completed step to this
    /// file. Without `resume`, the file is truncated first
    /// (a fresh run starts a fresh checkpoint; stale records
    /// from an unrelated run must not govern). With `resume`,
    /// records append, so the file accumulates the plan's
    /// history and the last record per step wins. When this
    /// names a different file than `resume`, the resumed
    /// `ok` records are seeded into it first, so a later
    /// resume from the new file still skips those steps.
    pub checkpoint: Option<PathBuf>,
    /// Load this checkpoint before executing: steps recorded
    /// `ok` are skipped and their stored outputs feed
    /// dependents. A missing file is an error.
    pub resume: Option<PathBuf>,
}

#[derive(Debug)]
pub enum CheckpointError {
    /// The resume file does not exist.
    NotFound(PathBuf),
    /// Reading or opening a checkpoint file failed.
    Io(PathBuf, std::io::Error),
    /// A line that is not a well-formed checkpoint record,
    /// anywhere but the tolerated final line. 1-based.
    Corrupt { path: PathBuf, line: usize, message: String },
    /// A record naming a step the plan does not carry.
    UnknownStep { path: PathBuf, line: usize, step: String },
    /// A record whose tool disagrees with the plan's tool
    /// for the matched step: the plan changed.
    ToolMismatch {
        path: PathBuf,
        line: usize,
        step: String,
        recorded: String,
        planned: String,
    },
}

impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CheckpointError::NotFound(path) => write!(
                f,
                "cannot resume: checkpoint file {} does not exist; \
                 refusing to silently start fresh",
                path.display()
            ),
            CheckpointError::Io(path, e) => {
                write!(f, "cannot open checkpoint {}: {e}", path.display())
            }
            CheckpointError::Corrupt { path, line, message } => write!(
                f,
                "corrupt checkpoint {} line {line}: {message}",
                path.display()
            ),
            CheckpointError::UnknownStep { path, line, step } => write!(
                f,
                "checkpoint {} line {line} names step {step}, which this plan \
                 does not carry; refusing to resume a different plan's checkpoint",
                path.display()
            ),
            CheckpointError::ToolMismatch {
                path,
                line,
                step,
                recorded,
                planned,
            } => write!(
                f,
                "checkpoint {} line {line} recorded step {step} as tool \
                 '{recorded}' but the plan calls '{planned}'; the plan changed \
                 under the checkpoint, refusing to resume",
                path.display()
            ),
        }
    }
}

impl std::error::Error for CheckpointError {}

/// Parse and validate one checkpoint line. `Err` carries the
/// reason; the caller decides whether the line's position
/// (final vs earlier) tolerates it. Semantic checks against
/// the plan (unknown step, tool mismatch) are the caller's,
/// because they are errors at any position.
fn parse_record(line: &str) -> Result<CheckpointRecord, String> {
    let value: Value =
        serde_json::from_str(line).map_err(|e| format!("not a JSON record: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "record is not a JSON object".to_string())?;
    let step = obj
        .get("step")
        .and_then(Value::as_u64)
        .ok_or_else(|| "record has no non-negative integer 'step'".to_string())?
        as usize;
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| "record has no string 'status'".to_string())?
        .to_string();
    if !KNOWN_STATUSES.contains(&status.as_str()) {
        return Err(format!("unknown status '{status}'"));
    }
    let id = match obj.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => return Err("'id' is not a non-empty string".to_string()),
    };
    let tool = match obj.get("tool") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("'tool' is not a string".to_string()),
    };
    // An ok record must carry its output, even if that output
    // is JSON null: dependents resume on this value, and a
    // missing field means a torn or hand-broken record.
    let output = match obj.get("output") {
        Some(v) => Some(v.clone()),
        None if status == "ok" => {
            return Err("ok record has no 'output' field".to_string());
        }
        None => None,
    };
    let attempts = match obj.get("attempts") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| "'attempts' is not a non-negative integer".to_string())?
            as usize,
    };
    let detail = match obj.get("detail") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("'detail' is not a string".to_string()),
    };
    Ok(CheckpointRecord {
        step,
        id,
        tool,
        status,
        output,
        attempts,
        detail,
    })
}

/// Load a checkpoint file and validate it against the plan,
/// returning the last record per step index. Raises before
/// anything executes on a missing file, a corrupt non-final
/// line, an unknown step, or a tool mismatch. A corrupt
/// final line (crash mid-write) is ignored.
pub fn load_checkpoint(
    path: &Path,
    plan: &Plan,
) -> Result<HashMap<usize, CheckpointRecord>, CheckpointError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(CheckpointError::NotFound(path.to_path_buf()));
        }
        Err(e) => return Err(CheckpointError::Io(path.to_path_buf(), e)),
    };
    let id_index: HashMap<&str, usize> = plan
        .steps
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.id.as_deref().map(|id| (id, i)))
        .collect();
    let lines: Vec<&str> = text.lines().collect();
    // The final non-blank line is the one a crash may have
    // torn; corruption there is tolerated, earlier is not.
    let last_content = lines.iter().rposition(|l| !l.trim().is_empty());
    let mut records: HashMap<usize, CheckpointRecord> = HashMap::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record = match parse_record(line) {
            Ok(record) => record,
            Err(message) => {
                if Some(i) == last_content {
                    break;
                }
                return Err(CheckpointError::Corrupt {
                    path: path.to_path_buf(),
                    line: i + 1,
                    message,
                });
            }
        };
        // Match the record to a plan step: by id when it
        // carries one, else by index. Either way the step
        // must exist in this plan.
        let (index, step_name) = match &record.id {
            Some(id) => match id_index.get(id.as_str()) {
                Some(&index) => (index, format!("'{id}'")),
                None => {
                    return Err(CheckpointError::UnknownStep {
                        path: path.to_path_buf(),
                        line: i + 1,
                        step: format!("'{id}'"),
                    });
                }
            },
            None => {
                if record.step >= plan.steps.len() {
                    return Err(CheckpointError::UnknownStep {
                        path: path.to_path_buf(),
                        line: i + 1,
                        step: format!("index {}", record.step),
                    });
                }
                (record.step, format!("index {}", record.step))
            }
        };
        // A recorded tool that disagrees with the plan means
        // the plan changed under the checkpoint. An absent
        // tool (empty) makes no claim and is accepted.
        let planned = &plan.steps[index].tool;
        if !record.tool.is_empty() && &record.tool != planned {
            return Err(CheckpointError::ToolMismatch {
                path: path.to_path_buf(),
                line: i + 1,
                step: step_name,
                recorded: record.tool.clone(),
                planned: planned.clone(),
            });
        }
        // Last record wins: a step re-executed on a later
        // resume appends a newer record after its old one.
        records.insert(index, record);
    }
    Ok(records)
}

/// Appends checkpoint records, flushing and syncing each one
/// before returning, so a completed step's record survives a
/// process crash (flush) and, as far as the filesystem
/// honours it, a power loss (`sync_data`).
pub struct CheckpointWriter {
    file: std::fs::File,
    path: PathBuf,
}

impl CheckpointWriter {
    /// Open the checkpoint file. `append` keeps existing
    /// records (resume mode, history accumulates); otherwise
    /// the file is truncated so a fresh run's checkpoint
    /// cannot be governed by a previous run's records.
    pub fn open(path: &Path, append: bool) -> Result<CheckpointWriter, CheckpointError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| CheckpointError::Io(path.to_path_buf(), e))?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(append)
            .write(true)
            .truncate(!append)
            .open(path)
            .map_err(|e| CheckpointError::Io(path.to_path_buf(), e))?;
        Ok(CheckpointWriter {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn write(&mut self, record: &CheckpointRecord) -> Result<(), CheckpointError> {
        writeln!(self.file, "{}", record.to_json_line())
            .and_then(|()| self.file.flush())
            .and_then(|()| self.file.sync_data())
            .map_err(|e| CheckpointError::Io(self.path.clone(), e))
    }
}
