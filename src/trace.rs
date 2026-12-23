use serde::Serialize;
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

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
/// hash of the resolved args the tool actually saw. All three
/// fields are omitted when absent, so traces of plans without
/// dependencies or references keep their earlier shape exactly.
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_from: Vec<String>,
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
