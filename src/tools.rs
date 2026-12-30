use crate::policy::{Permission, Policy};
use crate::sandbox::Sandbox;
use crate::sha256::{to_hex, Sha256};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A simple argument spec: which fields a tool takes and whether each is
/// required. Enough for validation and for showing a model what to send.
#[derive(Debug, Clone, Serialize)]
pub struct ArgSpec {
    pub name: &'static str,
    pub kind: &'static str,
    pub required: bool,
    pub description: &'static str,
}

/// A tool's public contract: name, what it does, what it needs, and how much
/// power it holds.
#[derive(Debug, Clone, Serialize)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub permission: Permission,
    pub args: Vec<ArgSpec>,
}

#[derive(Debug)]
pub enum ToolError {
    BadArgs(String),
    Denied(String),
    Failed(String),
    /// The tool ran and failed, but produced structured output
    /// worth keeping (a command that exited nonzero still has
    /// stdout, stderr, and an exit code). The runtime records
    /// the step failed and carries the value as the step's
    /// result, so no information is lost by calling it a
    /// failure. The message alone goes in the trace detail; the
    /// output itself never does.
    FailedWithOutput(String, Value),
    Timeout(u64),
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolError::BadArgs(m) => write!(f, "bad arguments: {m}"),
            ToolError::Denied(m) => write!(f, "denied: {m}"),
            ToolError::Failed(m) => write!(f, "failed: {m}"),
            ToolError::FailedWithOutput(m, _) => write!(f, "failed: {m}"),
            ToolError::Timeout(ms) => write!(f, "timed out after {ms} ms"),
        }
    }
}

impl std::error::Error for ToolError {}

pub type ToolResult = Result<Value, ToolError>;

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// `step_timeout_ms` is the plan step's optional timeout. Tools that
    /// can be interrupted (run_command) enforce it; the rest ignore it
    /// and rely on their own caps.
    fn run(
        &self,
        args: &Value,
        sandbox: &Sandbox,
        policy: &Policy,
        step_timeout_ms: Option<u64>,
    ) -> ToolResult;
}

fn get_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, ToolError> {
    args.get(field)
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::BadArgs(format!("missing string field '{field}'")))
}

fn validate_args(spec: &ToolSpec, args: &Value) -> Result<(), ToolError> {
    for arg in &spec.args {
        if arg.required && args.get(arg.name).is_none() {
            return Err(ToolError::BadArgs(format!(
                "missing required field '{}'",
                arg.name
            )));
        }
    }
    Ok(())
}

// ---------- read_file ----------

pub struct ReadFile;

impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file",
            description: "Read a UTF-8 text file inside the workspace",
            permission: Permission::ReadOnly,
            args: vec![ArgSpec {
                name: "path",
                kind: "string",
                required: true,
                description: "Path relative to the workspace",
            }],
        }
    }

    fn run(&self, args: &Value, sandbox: &Sandbox, _policy: &Policy, _step_timeout_ms: Option<u64>) -> ToolResult {
        validate_args(&self.spec(), args)?;
        let path = sandbox
            .resolve(get_str(args, "path")?)
            .map_err(ToolError::Denied)?;
        let content = std::fs::read_to_string(&path)
            .map_err(|e| ToolError::Failed(format!("read {}: {e}", path.display())))?;
        Ok(json!({ "path": get_str(args, "path")?, "bytes": content.len(), "content": content }))
    }
}

// ---------- hash_file ----------

/// Read chunk for `hash_file`: the file is streamed through the
/// hasher this many bytes at a time, so memory stays constant
/// whatever the file size.
pub const HASH_CHUNK_BYTES: usize = 64 * 1024;

pub struct HashFile;

impl Tool for HashFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hash_file",
            description: "SHA-256 digest (hex) and byte count of a file inside the workspace, streamed in chunks",
            permission: Permission::ReadOnly,
            args: vec![ArgSpec {
                name: "path",
                kind: "string",
                required: true,
                description: "Path relative to the workspace",
            }],
        }
    }

    fn run(&self, args: &Value, sandbox: &Sandbox, _policy: &Policy, _step_timeout_ms: Option<u64>) -> ToolResult {
        validate_args(&self.spec(), args)?;
        let rel = get_str(args, "path")?;
        let path = sandbox.resolve(rel).map_err(ToolError::Denied)?;
        // A directory (or fifo, device, socket) has no byte
        // stream to hash; say so instead of opening it and
        // failing obscurely, or worse, blocking on a fifo.
        let meta = std::fs::metadata(&path)
            .map_err(|e| ToolError::Failed(format!("hash {}: {e}", path.display())))?;
        if meta.is_dir() {
            return Err(ToolError::Failed(format!(
                "hash {}: is a directory, not a file",
                path.display()
            )));
        }
        if !meta.is_file() {
            return Err(ToolError::Failed(format!(
                "hash {}: not a regular file",
                path.display()
            )));
        }
        let mut file = std::fs::File::open(&path)
            .map_err(|e| ToolError::Failed(format!("hash {}: {e}", path.display())))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; HASH_CHUNK_BYTES];
        let mut bytes: u64 = 0;
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|e| ToolError::Failed(format!("hash {}: {e}", path.display())))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            bytes += read as u64;
        }
        Ok(json!({
            "path": rel,
            "algorithm": "sha256",
            "sha256": to_hex(&hasher.finalize()),
            "bytes": bytes,
        }))
    }
}

// ---------- write_file ----------

pub struct WriteFile;

impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file",
            description: "Write a UTF-8 text file inside the workspace (creates parent dirs)",
            permission: Permission::Write,
            args: vec![
                ArgSpec {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Path relative to the workspace",
                },
                ArgSpec {
                    name: "content",
                    kind: "string",
                    required: true,
                    description: "Text to write",
                },
            ],
        }
    }

    fn run(&self, args: &Value, sandbox: &Sandbox, _policy: &Policy, _step_timeout_ms: Option<u64>) -> ToolResult {
        validate_args(&self.spec(), args)?;
        let rel = get_str(args, "path")?;
        let content = get_str(args, "content")?;
        let path = sandbox.resolve(rel).map_err(ToolError::Denied)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ToolError::Failed(format!("mkdir: {e}")))?;
        }
        std::fs::write(&path, content)
            .map_err(|e| ToolError::Failed(format!("write {}: {e}", path.display())))?;
        Ok(json!({ "path": rel, "bytes_written": content.len() }))
    }
}

// ---------- list_dir ----------

pub struct ListDir;

impl Tool for ListDir {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_dir",
            description: "List entries of a directory inside the workspace",
            permission: Permission::ReadOnly,
            args: vec![ArgSpec {
                name: "path",
                kind: "string",
                required: false,
                description: "Directory relative to the workspace (default: root)",
            }],
        }
    }

    fn run(&self, args: &Value, sandbox: &Sandbox, _policy: &Policy, _step_timeout_ms: Option<u64>) -> ToolResult {
        let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let dir = if rel == "." {
            sandbox.root().to_path_buf()
        } else {
            sandbox.resolve(rel).map_err(ToolError::Denied)?
        };
        let mut entries = Vec::new();
        let read = std::fs::read_dir(&dir)
            .map_err(|e| ToolError::Failed(format!("list {}: {e}", dir.display())))?;
        for entry in read {
            let entry = entry.map_err(|e| ToolError::Failed(e.to_string()))?;
            let kind = if entry.path().is_dir() { "dir" } else { "file" };
            entries.push(json!({
                "name": entry.file_name().to_string_lossy(),
                "kind": kind,
            }));
        }
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        Ok(json!({ "path": rel, "entries": entries }))
    }
}

// ---------- search_text ----------

/// Files larger than this are skipped (counted, never read).
pub const SEARCH_MAX_FILE_BYTES: u64 = 1_048_576; // 1 MiB
/// Hard ceiling on files visited in one search.
pub const SEARCH_MAX_FILES_SCANNED: usize = 5_000;
/// Default number of matching lines returned.
pub const SEARCH_DEFAULT_MAX_RESULTS: usize = 100;
/// Hard ceiling on returned matches, whatever the caller asks for.
pub const SEARCH_HARD_MAX_RESULTS: usize = 1_000;
/// Matching line text is truncated to this many characters in results.
pub const SEARCH_LINE_TEXT_CAP: usize = 200;

pub struct SearchText;

impl Tool for SearchText {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search_text",
            description: "Search a literal string across text files under a workspace directory; returns matching paths and line numbers",
            permission: Permission::ReadOnly,
            args: vec![
                ArgSpec {
                    name: "query",
                    kind: "string",
                    required: true,
                    description: "Literal string to search for (not a regex)",
                },
                ArgSpec {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "Directory relative to the workspace (default: root)",
                },
                ArgSpec {
                    name: "case_insensitive",
                    kind: "boolean",
                    required: false,
                    description: "Match case-insensitively (default: false)",
                },
                ArgSpec {
                    name: "max_results",
                    kind: "integer",
                    required: false,
                    description: "Max matching lines to return (default 100, hard cap 1000)",
                },
            ],
        }
    }

    fn run(&self, args: &Value, sandbox: &Sandbox, _policy: &Policy, _step_timeout_ms: Option<u64>) -> ToolResult {
        validate_args(&self.spec(), args)?;
        let query = get_str(args, "query")?;
        if query.is_empty() {
            return Err(ToolError::BadArgs("query must not be empty".to_string()));
        }
        let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let base = if rel == "." {
            sandbox.root().to_path_buf()
        } else {
            sandbox.resolve(rel).map_err(ToolError::Denied)?
        };
        let case_insensitive = args
            .get("case_insensitive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_results = args
            .get("max_results")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, SEARCH_HARD_MAX_RESULTS))
            .unwrap_or(SEARCH_DEFAULT_MAX_RESULTS);

        let needle = if case_insensitive {
            query.to_lowercase()
        } else {
            query.to_string()
        };

        let mut stats = SearchStats::default();
        let mut matches: Vec<Value> = Vec::new();
        let mut files: Vec<PathBuf> = Vec::new();
        collect_files(&base, sandbox.root(), &mut files, &mut stats);
        files.sort();

        for file in &files {
            if stats.files_scanned >= SEARCH_MAX_FILES_SCANNED {
                stats.scan_capped = true;
                break;
            }
            search_file(
                file,
                sandbox.root(),
                &needle,
                case_insensitive,
                max_results,
                &mut matches,
                &mut stats,
            );
        }

        Ok(json!({
            "query": query,
            "path": rel,
            "case_insensitive": case_insensitive,
            "matches": matches,
            "total_matches": stats.total_matches,
            "returned": matches.len(),
            "truncated": stats.total_matches > matches.len(),
            "files_scanned": stats.files_scanned,
            "files_skipped_binary": stats.skipped_binary,
            "files_skipped_too_large": stats.skipped_too_large,
            "files_skipped_symlink_escape": stats.skipped_symlink_escape,
            "scan_capped": stats.scan_capped,
            "max_file_bytes": SEARCH_MAX_FILE_BYTES,
            "max_results": max_results,
        }))
    }
}

#[derive(Default)]
struct SearchStats {
    total_matches: usize,
    files_scanned: usize,
    skipped_binary: usize,
    skipped_too_large: usize,
    skipped_symlink_escape: usize,
    scan_capped: bool,
}

/// Walk `dir` collecting regular files. Symlinked directories are never
/// followed; symlinked files are checked against the sandbox root and
/// skipped if they escape it.
fn collect_files(dir: &Path, root: &Path, out: &mut Vec<PathBuf>, stats: &mut SearchStats) {
    let read = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    let mut entries: Vec<PathBuf> = read.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for path in entries {
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            match path.canonicalize() {
                Ok(real) if real.starts_with(root) && real.is_file() => out.push(real),
                _ => stats.skipped_symlink_escape += 1,
            }
        } else if meta.is_dir() {
            collect_files(&path, root, out, stats);
        } else if meta.is_file() {
            out.push(path);
        }
    }
}

fn search_file(
    file: &Path,
    root: &Path,
    needle: &str,
    case_insensitive: bool,
    max_results: usize,
    matches: &mut Vec<Value>,
    stats: &mut SearchStats,
) {
    let size = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
    if size > SEARCH_MAX_FILE_BYTES {
        stats.skipped_too_large += 1;
        return;
    }
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(_) => return,
    };
    stats.files_scanned += 1;
    // Binary heuristic: a NUL byte in the first 8 KiB, or invalid UTF-8.
    let probe = &bytes[..bytes.len().min(8192)];
    if probe.contains(&0) {
        stats.skipped_binary += 1;
        return;
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(t) => t,
        Err(_) => {
            stats.skipped_binary += 1;
            return;
        }
    };
    let rel_path = file
        .strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/");
    for (idx, line) in text.lines().enumerate() {
        let hit = if case_insensitive {
            line.to_lowercase().contains(needle)
        } else {
            line.contains(needle)
        };
        if hit {
            stats.total_matches += 1;
            if matches.len() < max_results {
                let preview: String = line.chars().take(SEARCH_LINE_TEXT_CAP).collect();
                matches.push(json!({
                    "path": rel_path,
                    "line": idx + 1,
                    "text": preview,
                }));
            }
        }
    }
}

// ---------- run_command ----------

pub struct RunCommand;

impl Tool for RunCommand {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_command",
            description: "Run a shell command in the workspace with a timeout and capped output",
            permission: Permission::Exec,
            args: vec![ArgSpec {
                name: "command",
                kind: "string",
                required: true,
                description: "Shell command line, run with sh -c in the workspace",
            }],
        }
    }

    fn run(&self, args: &Value, sandbox: &Sandbox, policy: &Policy, step_timeout_ms: Option<u64>) -> ToolResult {
        validate_args(&self.spec(), args)?;
        let command = get_str(args, "command")?;
        // The policy timeout is a hard ceiling; a step may only tighten it.
        let timeout_ms = match step_timeout_ms {
            Some(step) => step.min(policy.command_timeout_ms),
            None => policy.command_timeout_ms,
        };
        run_with_timeout(command, sandbox.root(), timeout_ms, policy.output_cap_bytes)
    }
}

/// Run `sh -c <command>` in `cwd`. Kills the child on timeout. Caps captured
/// stdout+stderr at `cap` bytes each and reports truncation. A
/// zero exit is `Ok` with the captured output; a nonzero exit
/// (or termination by signal, where there is no exit code) is
/// `FailedWithOutput` carrying the same captured output, so the
/// step is recorded failed — dependents skip, retries apply —
/// without losing stdout, stderr, or the exit code. A command
/// whose nonzero exit is expected data (a grep with no match)
/// should say so in the shell: `grep ... || true`.
pub fn run_with_timeout(
    command: &str,
    cwd: &Path,
    timeout_ms: u64,
    cap: usize,
) -> ToolResult {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ToolError::Failed(format!("spawn: {e}")))?;

    let mut out_pipe = child.stdout.take().expect("stdout piped");
    let mut err_pipe = child.stderr.take().expect("stderr piped");
    let (tx, rx) = mpsc::channel::<(Vec<u8>, Vec<u8>)>();
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let _ = out_pipe.read_to_end(&mut out);
        let _ = err_pipe.read_to_end(&mut err);
        let _ = tx.send((out, err));
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ToolError::Timeout(timeout_ms));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(ToolError::Failed(format!("wait: {e}"))),
        }
    };
    let (out, err) = rx.recv().unwrap_or_default();
    let _ = reader.join();

    let (out_text, out_trunc) = cap_text(&out, cap);
    let (err_text, err_trunc) = cap_text(&err, cap);
    let output = json!({
        "exit_code": status.code(),
        "stdout": out_text,
        "stderr": err_text,
        "stdout_truncated": out_trunc,
        "stderr_truncated": err_trunc,
    });
    if status.success() {
        Ok(output)
    } else {
        let message = match status.code() {
            Some(code) => format!("command exited with code {code}"),
            None => "command terminated by signal".to_string(),
        };
        Err(ToolError::FailedWithOutput(message, output))
    }
}

fn cap_text(bytes: &[u8], cap: usize) -> (String, bool) {
    if bytes.len() <= cap {
        (String::from_utf8_lossy(bytes).into_owned(), false)
    } else {
        (String::from_utf8_lossy(&bytes[..cap]).into_owned(), true)
    }
}

// ---------- registry ----------

#[derive(Default)]
pub struct ToolRegistry {
    tools: HashMap<&'static str, Box<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> ToolRegistry {
        ToolRegistry { tools: HashMap::new() }
    }

    pub fn register(&mut self, tool: Box<dyn Tool>) {
        self.tools.insert(tool.spec().name, tool);
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools.get(name).map(|t| t.as_ref())
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self.tools.values().map(|t| t.spec()).collect();
        specs.sort_by(|a, b| a.name.cmp(b.name));
        specs
    }
}

pub fn builtin_tools() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(Box::new(ReadFile));
    reg.register(Box::new(HashFile));
    reg.register(Box::new(WriteFile));
    reg.register(Box::new(ListDir));
    reg.register(Box::new(SearchText));
    reg.register(Box::new(RunCommand));
    reg
}
