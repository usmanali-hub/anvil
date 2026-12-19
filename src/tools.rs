use crate::policy::{Permission, Policy};
use crate::sandbox::Sandbox;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::io::Read;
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
    Timeout(u64),
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolError::BadArgs(m) => write!(f, "bad arguments: {m}"),
            ToolError::Denied(m) => write!(f, "denied: {m}"),
            ToolError::Failed(m) => write!(f, "failed: {m}"),
            ToolError::Timeout(ms) => write!(f, "timed out after {ms} ms"),
        }
    }
}

impl std::error::Error for ToolError {}

pub type ToolResult = Result<Value, ToolError>;

pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn run(&self, args: &Value, sandbox: &Sandbox, policy: &Policy) -> ToolResult;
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

    fn run(&self, args: &Value, sandbox: &Sandbox, _policy: &Policy) -> ToolResult {
        validate_args(&self.spec(), args)?;
        let path = sandbox
            .resolve(get_str(args, "path")?)
            .map_err(ToolError::Denied)?;
        let content = std::fs::read_to_string(&path)
            .map_err(|e| ToolError::Failed(format!("read {}: {e}", path.display())))?;
        Ok(json!({ "path": get_str(args, "path")?, "bytes": content.len(), "content": content }))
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

    fn run(&self, args: &Value, sandbox: &Sandbox, _policy: &Policy) -> ToolResult {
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

    fn run(&self, args: &Value, sandbox: &Sandbox, _policy: &Policy) -> ToolResult {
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

    fn run(&self, args: &Value, sandbox: &Sandbox, policy: &Policy) -> ToolResult {
        validate_args(&self.spec(), args)?;
        let command = get_str(args, "command")?;
        run_with_timeout(command, sandbox.root(), policy.command_timeout_ms, policy.output_cap_bytes)
    }
}

/// Run `sh -c <command>` in `cwd`. Kills the child on timeout. Caps captured
/// stdout+stderr at `cap` bytes each and reports truncation.
pub fn run_with_timeout(
    command: &str,
    cwd: &std::path::Path,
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
    Ok(json!({
        "exit_code": status.code(),
        "stdout": out_text,
        "stderr": err_text,
        "stdout_truncated": out_trunc,
        "stderr_truncated": err_trunc,
    }))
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
    reg.register(Box::new(WriteFile));
    reg.register(Box::new(ListDir));
    reg.register(Box::new(RunCommand));
    reg
}
