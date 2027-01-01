//! Per-step output expectations: a step's optional `expect`.
//!
//! A step may declare what its tool's output must look like
//! for the step to count as `ok`:
//!
//! ```json
//! "expect": {"type": "object", "has_keys": ["path"],
//!            "output_contains": "ready"}
//! ```
//!
//! Every field present must hold; a field absent tests
//! nothing. The language is deliberately tiny, in the same
//! style as the `when` condition (`condition.rs`): one JSON
//! type word, one list of required top-level object keys,
//! one substring. There are no expressions, no nested paths,
//! no numeric comparisons, and no value equality — a plan
//! that needs richer checking writes a `run_command` step
//! that decides and exits accordingly, and conditions on
//! that, or checks the value in a dependent step.
//!
//! The expectation is checked only when the tool itself
//! succeeds, and against the stored (capped) output — the
//! same value dependents receive by reference and the
//! `when` condition's `output_contains` tests. Text the
//! output cap cut away therefore does not match (the
//! truncation marker left in its place does), and an output
//! cut down to the preview wrapper has the wrapper's keys,
//! not the original's. A tool that fails, is denied, times
//! out, or is unknown keeps its own status: the expectation
//! is an assertion about a success output, and a failure
//! already ends the step non-ok, skips its dependents, and
//! licenses a `not_ok` fallback without it.
//!
//! A success whose output fails the expectation is recorded
//! with the distinct status `failed_expectation`, the
//! stored output kept as its result (so the run summary and
//! the checkpoint show what the tool actually produced),
//! and a failure reason naming every check that failed.
//! Dependents skip as for any non-ok step, and a dependent
//! may condition on it with the `expectation_failed`
//! outcome word (or `not_ok`). An expectation failure is
//! never retried, even when the step declares
//! `max_retries`: the tool ran and succeeded, and
//! re-running the identical call to hope for a different
//! output shape would repeat its side effects for a shape
//! the plan author can fix deterministically — in the
//! tool's inputs, or in the expectation itself. Retries
//! remain for failures and timeouts, the outcomes a second
//! attempt can plausibly change.
//!
//! `has_keys` names top-level keys only. It implies the
//! output is an object: declaring it beside a `type` other
//! than `"object"` is a contradiction and a plan error at
//! load, as are an expectation declaring no test at all, an
//! empty `has_keys` list, a blank or repeated key, and an
//! empty `output_contains`. Unknown keys and unknown type
//! words fail at parse, so a misspelled `has_key` cannot
//! silently become an expectation that tests nothing.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The JSON type word an expectation tests its output
/// against. Integers and floats are both `number`; there
/// is no separate integer word, because JSON itself has
/// one number type and the tools' outputs do not
/// distinguish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputType {
    Object,
    Array,
    String,
    Number,
    Boolean,
    Null,
}

impl OutputType {
    pub fn as_str(&self) -> &'static str {
        match self {
            OutputType::Object => "object",
            OutputType::Array => "array",
            OutputType::String => "string",
            OutputType::Number => "number",
            OutputType::Boolean => "boolean",
            OutputType::Null => "null",
        }
    }

    /// True when `value` is of this JSON type.
    pub fn matches(&self, value: &Value) -> bool {
        match self {
            OutputType::Object => value.is_object(),
            OutputType::Array => value.is_array(),
            OutputType::String => value.is_string(),
            OutputType::Number => value.is_number(),
            OutputType::Boolean => value.is_boolean(),
            OutputType::Null => value.is_null(),
        }
    }
}

/// The JSON type word for a value, for failure reasons:
/// what the output actually was, in the same words the
/// expectation uses to ask.
pub fn type_word(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// One step's `expect` expectation. Unknown keys are
/// rejected at parse time: a misspelled `has_key` must not
/// silently become an expectation that tests nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expectation {
    /// JSON type the stored output must be: `object`,
    /// `array`, `string`, `number`, `boolean`, or `null`.
    #[serde(
        rename = "type",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub output_type: Option<OutputType>,
    /// Top-level keys the stored output object must carry.
    /// Implies an object output; see the module docs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_keys: Option<Vec<String>>,
    /// Substring the stored output (compact JSON) must
    /// contain, exactly as a `when` condition's
    /// `output_contains` tests a dependency's output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_contains: Option<String>,
}

impl Expectation {
    /// Why this expectation is malformed, when it is: the
    /// plan loader rejects it at load with this reason, and
    /// the runtime checks it again as a backstop for a
    /// programmatically built plan. `None` means the
    /// expectation declares at least one real test and no
    /// contradiction.
    pub fn malformed_reason(&self) -> Option<String> {
        if self.output_type.is_none()
            && self.has_keys.is_none()
            && self.output_contains.is_none()
        {
            return Some(
                "expect declares none of type, has_keys, or output_contains; \
                 an expectation that tests nothing always passes"
                    .to_string(),
            );
        }
        if let Some(keys) = &self.has_keys {
            if keys.is_empty() {
                return Some(
                    "expect.has_keys is empty; name at least one required key, \
                     or omit has_keys"
                        .to_string(),
                );
            }
            for key in keys {
                if key.trim().is_empty() {
                    return Some(
                        "expect.has_keys contains a blank key; name the \
                         top-level keys the output object must carry"
                            .to_string(),
                    );
                }
            }
            for (i, key) in keys.iter().enumerate() {
                if keys[..i].contains(key) {
                    return Some(format!(
                        "expect.has_keys lists key '{key}' more than once"
                    ));
                }
            }
            if let Some(output_type) = self.output_type {
                if output_type != OutputType::Object {
                    return Some(format!(
                        "expect.has_keys requires an object output, but \
                         expect.type is {}; has_keys and a non-object type \
                         cannot both hold",
                        output_type.as_str()
                    ));
                }
            }
        }
        if let Some(needle) = &self.output_contains {
            if needle.is_empty() {
                return Some(
                    "expect.output_contains is empty; an empty substring \
                     matches every output"
                        .to_string(),
                );
            }
        }
        None
    }

    /// Check the stored output against every field present.
    /// `Ok(())` when all hold; `Err(reason)` naming every
    /// check that failed, in field order, so one run shows
    /// every way the output missed the expectation rather
    /// than only the first. The `output_contains` needle
    /// itself is not repeated in the reason (it is plan
    /// text, and the trace hashes plan text elsewhere),
    /// only that the required text was absent — the same
    /// reading as a `when` condition's false detail.
    pub fn check(&self, output: &Value) -> Result<(), String> {
        let mut failures: Vec<String> = Vec::new();
        if let Some(output_type) = self.output_type {
            if !output_type.matches(output) {
                failures.push(format!(
                    "output type is {}, expected {}",
                    type_word(output),
                    output_type.as_str()
                ));
            }
        }
        if let Some(keys) = &self.has_keys {
            match output.as_object() {
                Some(map) => {
                    let missing: Vec<&str> = keys
                        .iter()
                        .map(|key| key.as_str())
                        .filter(|key| !map.contains_key(*key))
                        .collect();
                    if !missing.is_empty() {
                        let named: Vec<String> =
                            missing.iter().map(|key| format!("'{key}'")).collect();
                        failures.push(format!(
                            "output object is missing required key(s) {}",
                            named.join(", ")
                        ));
                    }
                }
                None => failures.push(format!(
                    "output is {}, not an object, so it cannot carry \
                     required key(s) {}",
                    type_word(output),
                    keys.iter()
                        .map(|key| format!("'{key}'"))
                        .collect::<Vec<String>>()
                        .join(", ")
                )),
            }
        }
        if let Some(needle) = &self.output_contains {
            let text = serde_json::to_string(output).unwrap_or_default();
            if !text.contains(needle.as_str()) {
                failures.push(
                    "output does not contain the required text".to_string(),
                );
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    /// The expectation in words, for validation listings:
    /// `type object and has_keys ["path"] and output
    /// contains "ready"`, each present field named.
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(output_type) = self.output_type {
            parts.push(format!("type {}", output_type.as_str()));
        }
        if let Some(keys) = &self.has_keys {
            let named: Vec<String> = keys.iter().map(|key| format!("{key:?}")).collect();
            parts.push(format!("has_keys [{}]", named.join(", ")));
        }
        if let Some(needle) = &self.output_contains {
            parts.push(format!("output contains {needle:?}"));
        }
        if parts.is_empty() {
            "(no test declared)".to_string()
        } else {
            parts.join(" and ")
        }
    }
}
