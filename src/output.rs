//! Stored-output size limits, capped by operator policy.
//!
//! A tool can produce far more than a caller (or the next step,
//! through a result reference) should have to carry: a
//! `read_file` on a 10 MiB log, a `search_text` with a thousand
//! matches, a command printing megabytes. The policy therefore
//! carries `max_output_bytes` (default 65536, `0` for no cap):
//! the largest stored tool output, measured as its compact JSON
//! serialization in bytes. A plan step may declare its own
//! `max_output_bytes` to tighten the limit for that step, never
//! to widen it past policy — the same clamp as `timeout_ms`
//! and the retry caps, because output size is an operator
//! resource decision and a model-written plan must not raise
//! its own budget. A step declaring `0` asks for no cap and is
//! clamped to the policy cap like any other over-ask; only the
//! operator can set `0` in the policy and mean unlimited.
//!
//! Truncation preserves the output's structure whenever it
//! can, because dependents reference fields of it
//! (`{{steps.read.output.content}}`): the longest strings in
//! the value are cut to a common water level — small strings
//! such as paths and names are kept whole — and every cut
//! string ends with a marker naming the string's original byte
//! count, the whole output's original byte count, and the cap,
//! so truncated data can never be mistaken for complete data.
//! Cuts land on UTF-8 character boundaries and account for
//! JSON string escaping, so the stored serialization is at or
//! under the cap whenever the structure plus the markers fit
//! in it. Two cases cannot fit and say so rather than pretend:
//! a cap smaller than the structure plus its markers stores
//! the markers anyway (the marker is never cut; it carries
//! the counts), and an output with no strings to cut (a huge
//! array of numbers) is replaced by a preview wrapper object
//! carrying the counts and a truncated preview of the JSON.
//!
//! What the cap bounds is the stored output: what the run
//! summary carries, what result references substitute into
//! dependent steps (dependents receive the truncated value,
//! marker included), and what a caller pays to read. It does
//! not bound the tool's own work while producing the output —
//! `read_file` still reads the whole file before the cap
//! applies, and `run_command` capture is bounded separately
//! by the policy `output_cap_bytes` per stream. Measuring an
//! output is a linear scan of its strings, paid even when the
//! cap is `0`, because the trace records the original and
//! stored sizes either way.

use crate::plan::ToolCall;
use crate::policy::Policy;
use serde::Serialize;
use serde_json::{json, Value};

/// What the cap did to one step's output. Recorded on the step
/// outcome and in its trace line (as flat `output_*` fields)
/// whenever the step produced an output, truncated or not, so
/// a report can count truncations and byte totals without
/// guessing. Steps that produced no output (denied, skipped,
/// unknown tool, timeout) carry no info.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OutputInfo {
    /// Compact-JSON byte length of the output as the tool
    /// produced it, before any truncation.
    pub original_bytes: usize,
    /// Compact-JSON byte length of the output as stored (and
    /// as substituted into dependents). Equal to
    /// `original_bytes` when nothing was truncated; at or
    /// under `cap_bytes` after truncation whenever the
    /// structure plus markers fit in the cap.
    pub stored_bytes: usize,
    /// True when the stored output is not the whole output.
    pub truncated: bool,
    /// The effective cap the output was held to, after the
    /// step's declared value was clamped to policy. `0` means
    /// the operator set no cap.
    pub cap_bytes: usize,
}

/// The cap a step actually runs with: the smaller of what the
/// step declared and what the policy allows, where `0` on
/// either side means "no cap" and therefore loses to any
/// positive cap on the other side. A step can tighten the
/// operator's limit for itself; it cannot widen it, and it
/// cannot switch it off.
pub fn effective_cap(call: &ToolCall, policy: &Policy) -> usize {
    match (call.max_output_bytes, policy.max_output_bytes) {
        (None, policy_cap) => policy_cap,
        (Some(0), policy_cap) => policy_cap,
        (Some(step_cap), 0) => step_cap,
        (Some(step_cap), policy_cap) => step_cap.min(policy_cap),
    }
}

/// The marker appended to every cut string. It names the
/// string's own original size, the whole output's original
/// size, and the cap, so a reader who only sees the truncated
/// value still knows exactly what was lost and why.
fn string_marker(string_bytes: usize, original_bytes: usize, cap: usize) -> String {
    format!(
        "\n[anvil: output truncated; this string was {string_bytes} bytes, \
         whole output was {original_bytes} bytes, cap {cap} bytes]"
    )
}

/// Byte length of `text` as a JSON string body (without the
/// surrounding quotes): the bytes themselves plus one extra
/// byte for each two-byte escape (`\"`, `\\`, `\n`, `\r`,
/// `\t`, `\b`, `\f`) and five for each `\u00XX` control escape.
/// Non-ASCII text is stored as UTF-8 by serde_json, so its
/// bytes count as they are.
fn escaped_len(text: &str) -> usize {
    // Most output text needs no escaping at all, and measuring
    // is a scan every output pays, so the common case runs
    // eight bytes at a time: a chunk with no quote, backslash,
    // or control byte contributes its plain length. The SWAR
    // checks below flag a chunk containing a byte equal to a
    // target (`has_byte`) or below 0x20 (`has_control`); a
    // flagged chunk falls back to counting byte by byte.
    fn has_byte(chunk: u64, target: u64) -> bool {
        let x = chunk ^ target.wrapping_mul(0x0101_0101_0101_0101);
        x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080 != 0
    }
    fn has_control(chunk: u64) -> bool {
        chunk.wrapping_sub(0x2020_2020_2020_2020) & !chunk & 0x8080_8080_8080_8080 != 0
    }
    fn extra(bytes: &[u8]) -> usize {
        let mut extra = 0usize;
        for byte in bytes {
            match byte {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => extra += 1,
                0x00..=0x1f => extra += 5,
                _ => {}
            }
        }
        extra
    }
    let bytes = text.as_bytes();
    let mut len = bytes.len();
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("8-byte chunk"));
        if has_byte(word, b'"' as u64)
            || has_byte(word, b'\\' as u64)
            || has_control(word)
        {
            len += extra(chunk);
        }
    }
    len + extra(chunks.remainder())
}

/// Byte length of a value's compact JSON serialization,
/// computed without building the string. Matches
/// `serde_json::to_string(&value).len()` exactly (object keys
/// in stored order, numbers in serde_json's own formatting).
pub fn serialized_len(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => escaped_len(s) + 2,
        Value::Array(items) => {
            2 + items.iter().map(serialized_len).sum::<usize>()
                + items.len().saturating_sub(1)
        }
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| escaped_len(k) + 2 + 1 + serialized_len(v))
                .sum::<usize>()
                + map.len().saturating_sub(1)
        }
    }
}

/// One string inside the output value, located by the path of
/// object keys and array indices that reaches it.
struct StringSlot {
    path: Vec<PathSeg>,
    byte_len: usize,
    escaped_len: usize,
}

#[derive(Clone)]
enum PathSeg {
    Key(String),
    Index(usize),
}

fn collect_strings(value: &Value, path: &mut Vec<PathSeg>, out: &mut Vec<StringSlot>) {
    match value {
        Value::String(s) => out.push(StringSlot {
            path: path.clone(),
            byte_len: s.len(),
            escaped_len: escaped_len(s),
        }),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                path.push(PathSeg::Index(i));
                collect_strings(item, path, out);
                path.pop();
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                path.push(PathSeg::Key(key.clone()));
                collect_strings(item, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

/// `serialized_len` reusing the escaped lengths already
/// measured into `slots`, consumed in the same traversal
/// order `collect_strings` produced them.
fn serialized_len_with_slots(value: &Value, slots: &[StringSlot]) -> usize {
    fn walk(value: &Value, slots: &[StringSlot], next: &mut usize) -> usize {
        match value {
            Value::String(_) => {
                let escaped = slots[*next].escaped_len;
                *next += 1;
                escaped + 2
            }
            Value::Array(items) => {
                2 + items.iter().map(|item| walk(item, slots, next)).sum::<usize>()
                    + items.len().saturating_sub(1)
            }
            Value::Object(map) => {
                2 + map
                    .iter()
                    .map(|(k, v)| escaped_len(k) + 2 + 1 + walk(v, slots, next))
                    .sum::<usize>()
                    + map.len().saturating_sub(1)
            }
            other => serialized_len(other),
        }
    }
    let mut next = 0;
    let len = walk(value, slots, &mut next);
    debug_assert_eq!(next, slots.len());
    len
}

fn string_at_mut<'a>(value: &'a mut Value, path: &[PathSeg]) -> Option<&'a mut String> {
    let mut current = value;
    for seg in path {
        current = match (seg, current) {
            (PathSeg::Key(key), Value::Object(map)) => map.get_mut(key)?,
            (PathSeg::Index(i), Value::Array(items)) => items.get_mut(*i)?,
            _ => return None,
        };
    }
    match current {
        Value::String(s) => Some(s),
        _ => None,
    }
}

/// The longest prefix of `text` whose JSON-escaped length is at
/// most `budget`, cut on a character boundary: a multi-byte
/// character is kept whole or dropped whole, never split, and
/// no replacement character is introduced.
fn prefix_within_escaped_budget(text: &str, budget: usize) -> &str {
    let mut used = 0usize;
    let mut end = 0usize;
    for (i, ch) in text.char_indices() {
        let cost = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
            c if (c as u32) < 0x20 => 6,
            c => c.len_utf8(),
        };
        if used + cost > budget {
            break;
        }
        used += cost;
        end = i + ch.len_utf8();
    }
    &text[..end]
}

/// Hold `value` to `cap` bytes of stored compact JSON (`0`
/// means no cap), returning the value to store and what was
/// done to it. An output at or under the cap is returned
/// unchanged. Over the cap, the longest strings are cut to a
/// common water level with markers (see the module docs); an
/// output with no strings to cut becomes a preview wrapper.
pub fn cap_output(value: Value, cap: usize) -> (Value, OutputInfo) {
    if cap == 0 {
        let original_bytes = serialized_len(&value);
        return (
            value,
            OutputInfo {
                original_bytes,
                stored_bytes: original_bytes,
                truncated: false,
                cap_bytes: cap,
            },
        );
    }
    // Collect the strings once and derive the original size
    // from them, so a capped output is scanned once, not once
    // to measure and again to find what to cut.
    let mut slots: Vec<StringSlot> = Vec::new();
    collect_strings(&value, &mut Vec::new(), &mut slots);
    let original_bytes = serialized_len_with_slots(&value, &slots);
    let info = |stored_bytes: usize, truncated: bool| OutputInfo {
        original_bytes,
        stored_bytes,
        truncated,
        cap_bytes: cap,
    };
    if original_bytes <= cap {
        return (value, info(original_bytes, false));
    }
    if slots.iter().all(|slot| slot.escaped_len == 0) {
        // Nothing textual to cut (a huge array of numbers, a
        // deep nest of empty objects): replace the value with
        // a wrapper carrying the counts and a JSON preview cut
        // to fit. Dependents referencing fields of the original
        // will not find them; that is the honest cost of an
        // output whose bulk is structure, and the wrapper says
        // what happened instead of silently dropping elements.
        let marker = format!(
            "\n[anvil: output truncated; whole output was {original_bytes} bytes, \
             cap {cap} bytes; no strings to cut, preview only]"
        );
        let mut wrapper = json!({
            "truncated": true,
            "original_bytes": original_bytes,
            "max_output_bytes": cap,
            "preview": "",
        });
        let overhead = serialized_len(&wrapper);
        let preview_source = serde_json::to_string(&value).unwrap_or_default();
        let budget = cap.saturating_sub(overhead + escaped_len(&marker));
        let preview = format!(
            "{}{}",
            prefix_within_escaped_budget(&preview_source, budget),
            marker
        );
        wrapper["preview"] = Value::String(preview);
        let stored_bytes = serialized_len(&wrapper);
        return (wrapper, info(stored_bytes, true));
    }

    // Water level: cut every string longer than `level`
    // (escaped bytes) down to `level` plus its marker, keep
    // the rest whole. The level is the largest one whose
    // stored size fits the cap, so small strings (paths,
    // names) survive and large ones share the cut evenly
    // instead of the first field eating the whole budget.
    //
    // With strings sorted longest first, a level between the
    // k-th and (k+1)-th lengths cuts exactly the top k, and
    // the stored size is linear in the level there, so each k
    // gives its best feasible level in closed form. Scanning
    // every k is linear after the sort.
    let overhead = original_bytes
        - slots
            .iter()
            .map(|slot| slot.escaped_len + 2)
            .sum::<usize>();
    let mut by_length: Vec<&StringSlot> = slots.iter().collect();
    by_length.sort_by(|a, b| b.escaped_len.cmp(&a.escaped_len));
    let n = by_length.len();
    // suffix[k] = sum of escaped lengths of strings after the
    // top k (the ones kept whole at that cut set).
    let mut suffix = vec![0usize; n + 1];
    for k in (0..n).rev() {
        suffix[k] = suffix[k + 1] + by_length[k].escaped_len;
    }
    let markers: Vec<usize> = by_length
        .iter()
        .map(|slot| escaped_len(&string_marker(slot.byte_len, original_bytes, cap)))
        .collect();
    let mut marker_prefix = vec![0usize; n + 1];
    for k in 0..n {
        marker_prefix[k + 1] = marker_prefix[k] + markers[k];
    }
    // Stored size at cut set k and level t:
    //   overhead + (quotes for every string) + suffix[k]
    //   + k*t + marker_prefix[k]
    // The quotes are part of overhead's complement: overhead
    // excluded escaped bodies and their quotes, so add 2n.
    let fixed = overhead + 2 * n;
    let mut best_level: Option<usize> = None;
    for k in 1..=n {
        let rest = fixed + suffix[k] + marker_prefix[k];
        if rest > cap {
            continue;
        }
        // Largest level fitting the cap with this cut set,
        // and no higher than the shortest string it cuts.
        let level = ((cap - rest) / k).min(by_length[k - 1].escaped_len);
        // The level must not drop below the longest string
        // kept whole, or that string would be cut too and
        // this cut set would not be the one applied.
        let floor = if k < n { by_length[k].escaped_len } else { 0 };
        if level >= floor {
            best_level = Some(best_level.map_or(level, |best| best.max(level)));
        }
    }

    let mut value = value;
    match best_level {
        Some(level) => {
            for slot in &slots {
                if slot.escaped_len > level {
                    let marker = string_marker(slot.byte_len, original_bytes, cap);
                    if let Some(text) = string_at_mut(&mut value, &slot.path) {
                        let kept =
                            prefix_within_escaped_budget(text, level).to_string();
                        *text = format!("{kept}{marker}");
                    }
                }
            }
        }
        None => {
            // The cap is smaller than the structure plus the
            // markers: no level fits. Cut every string longer
            // than its marker down to the marker alone and keep
            // smaller strings whole. The stored output exceeds
            // the cap — the marker is never cut, because it
            // carries the counts — and the trace records the
            // true stored size so the excess is visible.
            for slot in &slots {
                let marker = string_marker(slot.byte_len, original_bytes, cap);
                if slot.escaped_len > escaped_len(&marker) {
                    if let Some(text) = string_at_mut(&mut value, &slot.path) {
                        *text = marker;
                    }
                }
            }
        }
    }
    let stored_bytes = serialized_len(&value);
    (value, info(stored_bytes, true))
}
