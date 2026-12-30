//! Increment 13: the `hash_file` tool. A read-only built-in
//! returning the SHA-256 hex digest and byte count of a
//! workspace file, streamed in 64 KiB chunks so large files
//! never load into memory. The digest is implemented from
//! scratch on std only (`src/sha256.rs`; dependencies stay
//! serde/serde_json), pinned here by the NIST vectors, by
//! padding/block boundary sizes with independently computed
//! digests, and by a 1 MiB file. Sandbox confinement, policy,
//! validation, and result passing treat it like `read_file`.

use anvil::plan::Plan;
use anvil::policy::{Permission, Policy};
use anvil::runtime::{Runtime, StepStatus};
use anvil::sha256::{sha256_hex, Sha256};
use anvil::tools::builtin_tools;
use anvil::validate::validate_plan;
use serde_json::{json, Value};
use std::path::PathBuf;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-test13-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plan(value: Value) -> Plan {
    Plan::from_str(&value.to_string()).unwrap()
}

fn run_one(ws: &PathBuf, policy: Policy, value: Value) -> anvil::runtime::RunSummary {
    Runtime::new(builtin_tools(), ws, policy)
        .unwrap()
        .run(&plan(value), None)
}

fn hash_plan(path: &str) -> Value {
    json!({"steps": [{"tool": "hash_file", "args": {"path": path}}]})
}

// ---------- the digest itself ----------

#[test]
fn nist_vectors_match() {
    // FIPS 180-4 / NIST CAVP examples.
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // The 448-bit message: padding spills into a second block.
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    // One million 'a': the long multi-block NIST vector.
    assert_eq!(
        sha256_hex(&vec![b'a'; 1_000_000]),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn padding_and_block_boundary_sizes_match() {
    // Digests computed independently (Python hashlib). 55 is
    // the largest message whose padding fits one block; 56
    // spills; 64 is exactly one block of message; 65 crosses
    // into a second; 119/120 repeat the spill one block later.
    let cases: [(usize, &str); 8] = [
        (55, "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318"),
        (56, "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a"),
        (57, "f13b2d724659eb3bf47f2dd6af1accc87b81f09f59f2b75e5c0bed6589dfe8c6"),
        (63, "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34"),
        (64, "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"),
        (65, "635361c48bb9eab14198e76ea8ab7f1a41685d6ad62aa9146d301d4f17eb0ae0"),
        (119, "31eba51c313a5c08226adf18d4a359cfdfd8d2e816b13f4af952f7ea6584dcfb"),
        (120, "2f3d335432c70b580af0e8e1b3674a7c020d683aa5f73aaaedfdc55af904c21c"),
    ];
    for (n, expected) in cases {
        assert_eq!(sha256_hex(&vec![b'a'; n]), expected, "{n} bytes");
    }
}

#[test]
fn chunked_updates_match_one_shot() {
    // Every split of a two-block message, plus odd-sized chunks
    // over a larger one, must equal the one-shot digest: the
    // streaming path is what hash_file actually uses.
    let data: Vec<u8> = (0..200usize).map(|i| (i % 251) as u8).collect();
    let expected = sha256_hex(&data);
    for split in 0..=data.len() {
        let mut hasher = Sha256::new();
        hasher.update(&data[..split]);
        hasher.update(&data[split..]);
        assert_eq!(anvil::sha256::to_hex(&hasher.finalize()), expected, "split {split}");
    }
    let big: Vec<u8> = (0..100_000usize).map(|i| ((i * 31) % 256) as u8).collect();
    let expected = sha256_hex(&big);
    for chunk in [1usize, 63, 64, 65, 4096, 65536, 65537] {
        let mut hasher = Sha256::new();
        for piece in big.chunks(chunk) {
            hasher.update(piece);
        }
        assert_eq!(anvil::sha256::to_hex(&hasher.finalize()), expected, "chunk {chunk}");
    }
}

// ---------- the tool ----------

#[test]
fn hash_file_returns_digest_and_byte_count() {
    let ws = temp_ws("basic");
    std::fs::write(ws.join("hello.txt"), b"abc").unwrap();
    let summary = run_one(&ws, Policy::default(), hash_plan("hello.txt"));
    assert_eq!(summary.steps_ok, 1);
    let result = summary.outcomes[0].result.clone().unwrap();
    assert_eq!(result["path"], "hello.txt");
    assert_eq!(result["algorithm"], "sha256");
    assert_eq!(
        result["sha256"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(result["bytes"], 3);
}

#[test]
fn hash_file_hashes_binary_and_empty_files() {
    let ws = temp_ws("binary");
    // Every byte value, four times over: not UTF-8, so
    // read_file could not return this file at all.
    let binary: Vec<u8> = (0..4).flat_map(|_| 0u8..=255).collect();
    std::fs::write(ws.join("blob.bin"), &binary).unwrap();
    std::fs::write(ws.join("empty.bin"), b"").unwrap();
    let summary = run_one(
        &ws,
        Policy::default(),
        json!({"steps": [
            {"tool": "hash_file", "args": {"path": "blob.bin"}},
            {"tool": "hash_file", "args": {"path": "empty.bin"}},
        ]}),
    );
    assert_eq!(summary.steps_ok, 2);
    let blob = summary.outcomes[0].result.clone().unwrap();
    assert_eq!(
        blob["sha256"],
        "785b0751fc2c53dc14a4ce3d800e69ef9ce1009eb327ccf458afe09c242c26c9"
    );
    assert_eq!(blob["bytes"], 1024);
    let empty = summary.outcomes[1].result.clone().unwrap();
    assert_eq!(
        empty["sha256"],
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(empty["bytes"], 0);
}

#[test]
fn hash_file_streams_a_1mib_file() {
    let ws = temp_ws("1mib");
    // Deterministic pattern; digest computed independently
    // (Python hashlib over the same bytes). 1 MiB crosses
    // sixteen 64 KiB read chunks.
    let data: Vec<u8> = (0..1_048_576usize).map(|i| (i % 251) as u8).collect();
    std::fs::write(ws.join("big.bin"), &data).unwrap();
    let summary = run_one(&ws, Policy::default(), hash_plan("big.bin"));
    assert_eq!(summary.steps_ok, 1);
    let result = summary.outcomes[0].result.clone().unwrap();
    assert_eq!(
        result["sha256"],
        "631b84027d6b9e52b539c4e8373622d23032dfadc64d60af87339c9037e4f769"
    );
    assert_eq!(result["bytes"], 1_048_576);
}

#[test]
fn hash_file_runs_without_any_allow_list() {
    // Read-only: the default policy (no write, no exec) still
    // runs it, while a write step beside it is denied.
    let ws = temp_ws("policy");
    std::fs::write(ws.join("a.txt"), b"abc").unwrap();
    let summary = run_one(
        &ws,
        Policy::default(),
        json!({"steps": [
            {"tool": "hash_file", "args": {"path": "a.txt"}},
            {"tool": "write_file", "args": {"path": "b.txt", "content": "x"}},
        ]}),
    );
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok);
    assert_eq!(summary.outcomes[1].status, StepStatus::Denied);
    assert!(!ws.join("b.txt").exists());
}

#[test]
fn hash_file_sandbox_escape_is_denied() {
    let ws = temp_ws("escape");
    // A real file outside the workspace: still denied, and
    // denied (not failed), so retries would never re-run it.
    let outside = std::env::temp_dir().join(format!("anvil-test13-outside-{}.txt", std::process::id()));
    std::fs::write(&outside, b"secret").unwrap();
    for path in ["../outside.txt", "notes/../../outside.txt"] {
        let summary = run_one(&ws, Policy::permissive(), hash_plan(path));
        assert_eq!(summary.outcomes[0].status, StepStatus::Denied, "{path}");
        assert!(summary.outcomes[0].result.is_none());
    }
    let absolute = outside.to_string_lossy().into_owned();
    let summary = run_one(&ws, Policy::permissive(), hash_plan(&absolute));
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied, "absolute escape");
    let _ = std::fs::remove_file(&outside);
}

#[cfg(unix)]
#[test]
fn hash_file_symlink_escape_is_denied() {
    let ws = temp_ws("symlink");
    let outside = std::env::temp_dir().join(format!("anvil-test13-link-target-{}.txt", std::process::id()));
    std::fs::write(&outside, b"secret").unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("link.txt")).unwrap();
    let summary = run_one(&ws, Policy::permissive(), hash_plan("link.txt"));
    assert_eq!(summary.outcomes[0].status, StepStatus::Denied);
    assert!(summary.outcomes[0].result.is_none());
    // A symlink that stays inside the workspace hashes the
    // target's bytes, like read_file reading through it.
    std::fs::write(ws.join("real.txt"), b"abc").unwrap();
    std::os::unix::fs::symlink(ws.join("real.txt"), ws.join("inside-link.txt")).unwrap();
    let summary = run_one(&ws, Policy::permissive(), hash_plan("inside-link.txt"));
    assert_eq!(summary.outcomes[0].status, StepStatus::Ok);
    assert_eq!(
        summary.outcomes[0].result.clone().unwrap()["sha256"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let _ = std::fs::remove_file(&outside);
}

#[test]
fn hash_file_missing_and_directory_fail() {
    let ws = temp_ws("missing");
    std::fs::create_dir_all(ws.join("notes")).unwrap();
    let summary = run_one(&ws, Policy::permissive(), hash_plan("nope.txt"));
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
    let summary = run_one(&ws, Policy::permissive(), hash_plan("notes"));
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
    let detail = summary.outcomes[0].detail.clone().unwrap();
    assert!(detail.contains("directory"), "{detail}");
    // The workspace root itself is a directory too.
    let summary = run_one(&ws, Policy::permissive(), hash_plan("."));
    assert_eq!(summary.outcomes[0].status, StepStatus::Failed);
}

#[test]
fn hash_file_bad_args_fail_without_running() {
    let ws = temp_ws("badargs");
    for args in [json!({}), json!({"path": 42})] {
        let summary = run_one(
            &ws,
            Policy::permissive(),
            json!({"steps": [{"tool": "hash_file", "args": args}]}),
        );
        assert_eq!(summary.outcomes[0].status, StepStatus::Failed, "{args}");
    }
}

#[test]
fn registry_lists_hash_file_as_read_only() {
    let specs = builtin_tools().specs();
    let names: Vec<&str> = specs.iter().map(|s| s.name).collect();
    assert_eq!(
        names,
        ["hash_file", "list_dir", "read_file", "run_command", "search_text", "write_file"]
    );
    let hash = specs.iter().find(|s| s.name == "hash_file").unwrap();
    assert_eq!(hash.permission, Permission::ReadOnly);
    assert_eq!(hash.args.len(), 1);
    assert_eq!(hash.args[0].name, "path");
    assert!(hash.args[0].required);
}

// ---------- wiring: validate, refs, examples, CLI ----------

#[test]
fn validate_checks_hash_file_paths() {
    let ws = temp_ws("validate");
    std::fs::write(ws.join("a.txt"), b"abc").unwrap();
    let clean = validate_plan(
        &plan(hash_plan("a.txt")),
        &builtin_tools(),
        &Policy::default(),
        Some(&ws),
    );
    assert_eq!(clean.errors().count(), 0, "{:?}", clean.issues);
    assert_eq!(clean.predicted_denials, 0);
    // The literal-path check is generic over `path` args, so
    // hash_file escapes are predicted denials in the dry run,
    // exactly like read_file.
    let escaping = validate_plan(
        &plan(hash_plan("../outside.txt")),
        &builtin_tools(),
        &Policy::default(),
        Some(&ws),
    );
    assert!(escaping.errors().count() >= 1, "{:?}", escaping.issues);
    assert_eq!(escaping.predicted_denials, 1);
}

#[test]
fn digest_feeds_a_dependent_by_reference() {
    let ws = temp_ws("refs");
    let summary = run_one(
        &ws,
        Policy::permissive(),
        json!({"steps": [
            {"id": "write-input", "tool": "write_file",
             "args": {"path": "notes/input.txt", "content": "abc"}},
            {"id": "hash-input", "tool": "hash_file",
             "args": {"path": "notes/input.txt"}, "depends_on": ["write-input"]},
            {"id": "write-digest", "tool": "write_file",
             "args": {"path": "notes/digest.txt",
                      "content": "{{steps.hash-input.output.sha256}}  {{steps.hash-input.output.bytes}} bytes\n"},
             "depends_on": ["hash-input"]},
        ]}),
    );
    assert_eq!(summary.steps_ok, 3);
    assert_eq!(
        std::fs::read_to_string(ws.join("notes/digest.txt")).unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  3 bytes\n"
    );
}

#[test]
fn cli_tools_lists_hash_file_and_hash_example_runs() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .arg("tools")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("hash_file"), "{stdout}");
    assert!(stdout.contains("read_only"), "{stdout}");

    let ws = temp_ws("cli");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anvil"))
        .args(["run", "examples/hash-plan.json", "--workspace"])
        .arg(&ws)
        .args(["--policy", "examples/policy.json", "--trace"])
        .arg(ws.join("trace.jsonl"))
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("3 ok"), "{stdout}");
    // The example writes "abc" (no newline), hashes it, and
    // writes the digest out by reference.
    let digest = std::fs::read_to_string(ws.join("notes/digest.txt")).unwrap();
    assert!(
        digest.contains("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
        "{digest}"
    );
}
