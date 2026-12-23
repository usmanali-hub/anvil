//! Step result passing: output references inside a step's args.
//!
//! One design, two spellings of the same reference:
//!
//! - Object form, for a typed value. An argument value that is
//!   exactly `{"$from_step": "<id>"}` is replaced by that step's
//!   whole output JSON value; `{"$from_step": "<id>", "path":
//!   "matches.0.path"}` extracts a field first (dot-separated
//!   segments; a numeric segment indexes an array, any other
//!   segment is an object key). The extracted value keeps its JSON
//!   type: a string stays a string, a number stays a number, an
//!   object or array is substituted as-is. The reference object
//!   may sit anywhere a value may sit, nested in objects and
//!   arrays. `$from_step` is a reserved key: any object carrying
//!   it is read as a reference, and only `path` may accompany it.
//! - Template form, for embedding in a string.
//!   `"summary: {{steps.read.output.content}}"` inserts the
//!   referenced value into the string: a string value raw, any
//!   other JSON value as compact JSON (a number plainly, an object
//!   or array without spaces). `{{steps.read.output}}` inserts the
//!   whole output the same way, so whole-output-as-string is the
//!   template form without a path. A template always produces a
//!   string, even when it is the whole argument value; use the
//!   object form when the type must survive. There is no escape
//!   for a literal `{{`: it always starts a template.
//!
//! Which steps may be referenced is a plan rule, enforced at load
//! time in `plan.rs`: the referenced step must be listed in the
//! referencing step's `depends_on` (a direct edge, not merely a
//! transitive one) and must appear earlier in the plan file. That
//! makes result passing ride on dependency scheduling: the
//! referenced step has completed `ok` before the referencing step
//! is dispatched, or the referencing step is skipped with the
//! reason traced and never runs on a placeholder.
//!
//! Substitution itself happens at dispatch time, in the runtime,
//! from the completed steps' outputs. A path that does not exist
//! in an otherwise `ok` output is a resolution failure: the step
//! is recorded `failed` naming the reference, and its dependents
//! are skipped as for any other non-ok step.

use serde_json::Value;
use std::collections::HashMap;
use std::fmt;

/// One output reference found in a step's args: which step feeds
/// this one, and optionally which field of its output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputReference {
    pub step_id: String,
    pub path: Option<String>,
}

/// Why substitution could not produce concrete args. The step is
/// never run in either case; the runtime records the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// The referenced step has no `ok` output to substitute from
    /// (it failed, was denied, timed out, or was skipped). For a
    /// validated plan the dependency scheduler normally skips the
    /// referencing step before dispatch, so this is the backstop.
    MissingOutput(String),
    /// The referenced step completed ok, but its output has no
    /// value at the requested path (for example `matches.0.path`
    /// when the search found nothing).
    PathNotFound { step_id: String, path: String },
    /// The reference itself is malformed. Plan validation rejects
    /// these at load; this covers plans built programmatically.
    Malformed(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::MissingOutput(id) => write!(
                f,
                "output reference to step '{id}' cannot be resolved: \
                 that step has no ok output; step not run"
            ),
            ResolveError::PathNotFound { step_id, path } => write!(
                f,
                "output reference path '{path}' not found in step \
                 '{step_id}' output; step not run"
            ),
            ResolveError::Malformed(m) => write!(f, "malformed output reference: {m}"),
        }
    }
}

impl std::error::Error for ResolveError {}

/// A path is dot-separated non-empty segments: `matches.0.path`.
fn validate_path(path: &str) -> Result<(), String> {
    if path.is_empty() || path.split('.').any(|seg| seg.is_empty()) {
        return Err(format!(
            "path '{path}' is not dot-separated field names (for example \"matches.0.path\")"
        ));
    }
    Ok(())
}

/// Parse the object form. Returns `Ok(None)` when the value is not
/// an object carrying `$from_step`, so ordinary argument objects
/// pass through untouched.
fn parse_object_ref(value: &Value) -> Result<Option<OutputReference>, String> {
    let obj = match value.as_object() {
        Some(obj) if obj.contains_key("$from_step") => obj,
        _ => return Ok(None),
    };
    for key in obj.keys() {
        if key != "$from_step" && key != "path" {
            return Err(format!(
                "reference object has unexpected key '{key}'; only \"$from_step\" \
                 and an optional \"path\" are allowed"
            ));
        }
    }
    let step_id = obj["$from_step"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "\"$from_step\" must be a non-empty step id string".to_string())?
        .to_string();
    let path = match obj.get("path") {
        None => None,
        Some(p) => {
            let p = p
                .as_str()
                .ok_or_else(|| "\"path\" in a reference object must be a string".to_string())?;
            validate_path(p)?;
            Some(p.to_string())
        }
    };
    Ok(Some(OutputReference { step_id, path }))
}

/// Parse the inside of one `{{...}}` template: `steps.<id>.output`
/// with an optional `.<path>` after it. `known_ids` lets an id
/// containing dots still match: the longest known id that fits the
/// `steps.<id>.output` shape wins. With no known match, the first
/// segment after `steps.` is taken as the id so the caller can
/// report it as unknown.
fn parse_template(inner: &str, known_ids: &[&str]) -> Result<OutputReference, String> {
    let inner = inner.trim();
    let rest = inner.strip_prefix("steps.").ok_or_else(|| {
        format!("template '{{{{{inner}}}}}' is not an output reference; write {{{{steps.<id>.output}}}} or {{{{steps.<id>.output.<path>}}}}")
    })?;
    let mut best: Option<(&str, &str)> = None;
    for id in known_ids {
        if let Some(after) = rest.strip_prefix(id) {
            if after == ".output" || after.starts_with(".output.") {
                if best.map(|(b, _)| id.len() > b.len()).unwrap_or(true) {
                    best = Some((id, after));
                }
            }
        }
    }
    let (step_id, after) = match best {
        Some((id, after)) => (id.to_string(), after),
        None => {
            // No known id fits. Split at ".output" if present so an
            // unknown id is still named exactly; otherwise the
            // template is malformed.
            match rest.split_once(".output") {
                Some((id, tail)) if !id.is_empty() && (tail.is_empty() || tail.starts_with('.')) => {
                    (id.to_string(), if tail.is_empty() { ".output" } else { tail })
                }
                _ => {
                    return Err(format!(
                        "template '{{{{{inner}}}}}' is not an output reference; write {{{{steps.<id>.output}}}} or {{{{steps.<id>.output.<path>}}}}"
                    ))
                }
            }
        }
    };
    // `after` is ".output" (whole output) or ".output.<path>", except
    // in the unknown-id split above where it may be ".<path>".
    let path = if after == ".output" {
        None
    } else if let Some(p) = after.strip_prefix(".output.") {
        validate_path(p)?;
        Some(p.to_string())
    } else if let Some(p) = after.strip_prefix('.') {
        validate_path(p)?;
        Some(p.to_string())
    } else {
        None
    };
    Ok(OutputReference { step_id, path })
}

/// Every template reference inside one string, in order. A `{{`
/// with no closing `}}` is malformed, never literal text.
fn template_refs(text: &str, known_ids: &[&str]) -> Result<Vec<OutputReference>, String> {
    let mut refs = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let end = after
            .find("}}")
            .ok_or_else(|| "template '{{' has no closing '}}'".to_string())?;
        refs.push(parse_template(&after[..end], known_ids)?);
        rest = &after[end + 2..];
    }
    Ok(refs)
}

/// All output references anywhere in `args`, in the order they are
/// encountered walking objects (serde_json preserves insertion
/// order only with its preserve_order feature, so object walk
/// order is sorted by key), arrays, and strings. Malformed
/// references are an error naming the problem; whether the
/// referenced step may be referenced at all is the plan's check.
pub fn collect_references(
    args: &Value,
    known_ids: &[&str],
) -> Result<Vec<OutputReference>, String> {
    let mut out = Vec::new();
    collect_into(args, known_ids, &mut out)?;
    Ok(out)
}

fn collect_into(
    value: &Value,
    known_ids: &[&str],
    out: &mut Vec<OutputReference>,
) -> Result<(), String> {
    if let Some(reference) = parse_object_ref(value)? {
        out.push(reference);
        return Ok(());
    }
    match value {
        Value::String(text) => out.extend(template_refs(text, known_ids)?),
        Value::Array(items) => {
            for item in items {
                collect_into(item, known_ids, out)?;
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_into(item, known_ids, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// True when `args` contains any reference-shaped value, well
/// formed or not. The runtime uses this as a backstop so a plan
/// built programmatically, skipping validation, still never runs
/// a step with an unresolved placeholder in its args.
pub fn contains_reference(args: &Value) -> bool {
    match args {
        Value::String(text) => text.contains("{{"),
        Value::Array(items) => items.iter().any(contains_reference),
        Value::Object(map) => {
            map.contains_key("$from_step") || map.values().any(contains_reference)
        }
        _ => false,
    }
}

/// Extract `path` from an output value. Object segments are keys;
/// array segments must be decimal indices. Anything else (a
/// missing key, an out-of-range index, a segment applied to a
/// scalar) is `None`.
fn extract<'a>(output: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = output;
    for segment in path.split('.') {
        current = match current {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn referenced_value<'a>(
    reference: &OutputReference,
    outputs: &'a HashMap<String, Value>,
) -> Result<&'a Value, ResolveError> {
    let output = outputs
        .get(&reference.step_id)
        .ok_or_else(|| ResolveError::MissingOutput(reference.step_id.clone()))?;
    match &reference.path {
        None => Ok(output),
        Some(path) => extract(output, path).ok_or_else(|| ResolveError::PathNotFound {
            step_id: reference.step_id.clone(),
            path: path.clone(),
        }),
    }
}

/// How a referenced value reads inside a template string: strings
/// raw, everything else as compact JSON.
fn stringify(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn resolve_string(
    text: &str,
    outputs: &HashMap<String, Value>,
    known_ids: &[&str],
    resolved_from: &mut Vec<String>,
) -> Result<String, ResolveError> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find("}}")
            .ok_or_else(|| ResolveError::Malformed("template '{{' has no closing '}}'".into()))?;
        let reference = parse_template(&after[..end], known_ids)
            .map_err(ResolveError::Malformed)?;
        let value = referenced_value(&reference, outputs)?;
        if !resolved_from.contains(&reference.step_id) {
            resolved_from.push(reference.step_id.clone());
        }
        out.push_str(&stringify(value));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn resolve_value(
    value: &Value,
    outputs: &HashMap<String, Value>,
    known_ids: &[&str],
    resolved_from: &mut Vec<String>,
) -> Result<Value, ResolveError> {
    // The object form replaces the whole value, type preserved.
    match parse_object_ref(value) {
        Ok(Some(reference)) => {
            let resolved = referenced_value(&reference, outputs)?.clone();
            if !resolved_from.contains(&reference.step_id) {
                resolved_from.push(reference.step_id);
            }
            return Ok(resolved);
        }
        Ok(None) => {}
        Err(m) => return Err(ResolveError::Malformed(m)),
    }
    match value {
        Value::String(text) => Ok(Value::String(resolve_string(
            text,
            outputs,
            known_ids,
            resolved_from,
        )?)),
        Value::Array(items) => items
            .iter()
            .map(|item| resolve_value(item, outputs, known_ids, resolved_from))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                out.insert(
                    key.clone(),
                    resolve_value(item, outputs, known_ids, resolved_from)?,
                );
            }
            Ok(Value::Object(out))
        }
        scalar => Ok(scalar.clone()),
    }
}

/// Substitute every reference in `args` from `outputs` (step id to
/// that step's `ok` output value). Returns the concrete args the
/// tool will see, plus the ids that fed this step, deduplicated
/// in first-use order, for the trace. Args without references
/// come back unchanged with an empty id list.
pub fn resolve_references(
    args: &Value,
    outputs: &HashMap<String, Value>,
) -> Result<(Value, Vec<String>), ResolveError> {
    let known_ids: Vec<&str> = outputs.keys().map(|s| s.as_str()).collect();
    let mut resolved_from = Vec::new();
    let resolved = resolve_value(args, outputs, &known_ids, &mut resolved_from)?;
    Ok((resolved, resolved_from))
}
