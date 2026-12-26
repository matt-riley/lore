//! CLI surface proofs: capability catalog, planned-operation failures, native
//! hook translation and neutral failure against a fake daemon.

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn run_cli(args: &[&str], stdin: Option<&str>) -> (i32, String, String) {
    run_cli_with_env(args, stdin, &[])
}

fn run_cli_with_env(
    args: &[&str],
    stdin: Option<&str>,
    env: &[(&str, &str)],
) -> (i32, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lore"));
    command.args(args).envs(env.iter().copied());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn lore");
    if let Some(stdin) = stdin {
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(stdin.as_bytes())
            .expect("write stdin");
    }
    let output = child.wait_with_output().expect("wait");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

/// Fake daemon over a Unix socket, serving one canned body per request.
fn fake_daemon(bodies: Vec<String>) -> (PathBuf, tempfile::TempDir, std::thread::JoinHandle<()>) {
    fake_daemon_with_status(bodies.into_iter().map(|body| (200, body)).collect())
}

/// Like `fake_daemon`, with an HTTP status for each body.
fn fake_daemon_with_status(
    bodies: Vec<(u16, String)>,
) -> (PathBuf, tempfile::TempDir, std::thread::JoinHandle<()>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("fake.sock");
    let listener = UnixListener::bind(&socket).expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let handle = std::thread::spawn(move || {
        for (status, body) in bodies {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // macOS hands accepted sockets the listener's non-blocking mode.
                        stream.set_nonblocking(false).expect("blocking stream");
                        break stream;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if started.elapsed() > Duration::from_secs(5) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let read = stream.read(&mut chunk).expect("read");
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (socket, dir, handle)
}

/// Like `fake_daemon`, but records every request body it receives so a test
/// can assert what the CLI actually sent.
fn fake_daemon_capturing(
    bodies: Vec<String>,
) -> (
    PathBuf,
    tempfile::TempDir,
    std::thread::JoinHandle<()>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("fake.sock");
    let listener = UnixListener::bind(&socket).expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = std::sync::Arc::clone(&seen);
    let handle = std::thread::spawn(move || {
        for body in bodies {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // macOS hands accepted sockets the listener's non-blocking mode.
                        stream.set_nonblocking(false).expect("blocking stream");
                        break stream;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if started.elapsed() > Duration::from_secs(5) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let read = stream.read(&mut chunk).expect("read");
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    // Headers are complete; keep reading the declared body.
                    let header_end = buffer
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .map(|index| index + 4)
                        .unwrap_or(buffer.len());
                    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse().ok())
                        .unwrap_or(0);
                    if buffer.len() >= header_end + length {
                        break;
                    }
                }
            }
            recorder
                .lock()
                .expect("recorder")
                .push(String::from_utf8_lossy(&buffer).to_string());
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (socket, dir, handle, seen)
}

#[test]
fn hook_recall_is_scoped_to_the_repository_of_the_working_directory() {
    let status = serde_json::json!({
        "ok": true,
        "requestId": "s",
        "storeId": "store-abc",
        "result": { "readiness": "ready" }
    })
    .to_string();
    let recall = serde_json::json!({
        "ok": true,
        "requestId": "r",
        "storeId": "store-abc",
        "result": { "context": "- Prefer small commits." }
    })
    .to_string();
    let (socket, _dir, handle, seen) = fake_daemon_capturing(vec![status, recall]);

    // A real git worktree with a remote, which is what a host reports as cwd.
    let work = tempfile::tempdir().expect("worktree");
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(work.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    };
    run_git(&["init", "--quiet"]);
    run_git(&[
        "remote",
        "add",
        "origin",
        "git@github.com:matt-riley/lore.git",
    ]);

    let (code, stdout, stderr) = run_cli(
        &[
            "--socket",
            socket.to_str().expect("utf8"),
            "hook",
            "codex",
            "UserPromptSubmit",
        ],
        Some(
            &serde_json::json!({
                "prompt": "what timestamps do we prefer?",
                "cwd": work.path().to_string_lossy(),
            })
            .to_string(),
        ),
    );
    handle.join().expect("fake daemon");
    assert_eq!(code, 0, "cli failed: {stdout} / {stderr}");

    let requests = seen.lock().expect("requests").clone();
    let recall_request = requests
        .iter()
        .find(|request| request.contains("/v2/recall"))
        .expect("the hook called recall");
    assert!(
        recall_request.contains("github.com/matt-riley/lore"),
        "recall must be scoped to the worktree's repository: {recall_request}"
    );
}

#[test]
fn capability_catalog_is_served_without_a_daemon() {
    let (code, stdout, _) = run_cli(&["capabilities", "--output", "json"], None);
    assert_eq!(code, 0);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout).expect("json");
    assert_eq!(rows.len(), 27);
    assert!(rows.iter().all(|row| row["support"].is_string()));
}

#[test]
fn capability_inventory_works_without_a_daemon() {
    let (code, stdout, stderr) = run_cli(
        &[
            "--socket",
            "/tmp/lore-missing.sock",
            "tool",
            "memory_capability_inventory",
            "--output",
            "json",
        ],
        Some("{}"),
    );
    assert_eq!(code, 0, "{stdout} {stderr}");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(value["rows"].as_array().expect("rows").len(), 27);
    assert!(value["daemon"]["storeId"].is_null());
}

#[test]
fn search_verb_dispatches_to_the_admin_route() {
    let status = serde_json::json!({
        "ok": true,
        "requestId": "r1",
        "storeId": "s",
        "result": { "capabilities": ["search.browse"] }
    })
    .to_string();
    let search = serde_json::json!({
        "ok": true,
        "requestId": "r2",
        "storeId": "s",
        "result": {
            "items": [{ "id": "mem_1", "kind": "note", "content": "Durable search target", "scope": "Global" }],
            "nextCursor": null
        }
    })
    .to_string();
    let (socket, _dir, handle) = fake_daemon(vec![status, search]);
    let (code, stdout, stderr) = run_cli(
        &[
            "--socket",
            socket.to_str().expect("utf8"),
            "search",
            "durable",
            "--output",
            "json",
        ],
        None,
    );
    handle.join().expect("fake daemon");
    assert_eq!(code, 0, "{stdout} {stderr}");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(value["result"]["items"][0]["id"], "mem_1");
}

#[test]
fn unknown_operations_fail_before_dispatch() {
    let (code, _, stderr) = run_cli(
        &[
            "--socket",
            "/tmp/does-not-exist.sock",
            "tool",
            "lore_not_a_real_operation",
        ],
        Some("{}"),
    );
    assert_ne!(code, 0);
    assert!(stderr.contains("unknown operation"), "{stderr}");
}

#[test]
fn prompt_hooks_return_context_from_recall() {
    // Recall pins the store it reads, so the hook negotiates status first and
    // then recalls against that identity; without the negotiation the daemon
    // refuses the recall with STORE_ID_REQUIRED and the host gets nothing.
    let status = serde_json::json!({
        "ok": true,
        "requestId": "s",
        "storeId": "store-abc",
        "result": { "readiness": "ready" }
    })
    .to_string();
    let body = serde_json::json!({
        "ok": true,
        "requestId": "r",
        "storeId": "store-abc",
        "result": { "context": "- Prefer UTC timestamps." }
    })
    .to_string();
    let (socket, _dir, handle) = fake_daemon(vec![status, body]);
    let (code, stdout, stderr) = run_cli(
        &[
            "--socket",
            socket.to_str().expect("utf8"),
            "hook",
            "codex",
            "UserPromptSubmit",
        ],
        Some(r#"{"prompt":"what timestamps do we prefer?"}"#),
    );
    handle.join().expect("fake daemon");
    assert_eq!(code, 0, "cli failed: {stdout} / {stderr}");
    let value: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|_| panic!("stdout not json: {stdout} / stderr: {stderr}"));
    let injected = value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_else(|| panic!("no additionalContext: {stdout}"));
    assert_eq!(
        value["hookSpecificOutput"]["hookEventName"],
        "UserPromptSubmit"
    );
    assert!(injected.starts_with("<lore_context>\n"), "{injected}");
    assert!(injected.contains("- Prefer UTC timestamps."), "{injected}");
}

#[test]
fn prompt_hooks_stay_neutral_when_status_cannot_be_read() {
    // A daemon that answers status with a refusal must not produce context:
    // the hook has no store identity to pin, so it degrades neutrally.
    let refusal = serde_json::json!({
        "ok": false,
        "requestId": "s",
        "error": { "code": "INTERNAL", "reason": "IO_FAILURE", "retryable": true, "message": "no" }
    })
    .to_string();
    let (socket, _dir, handle) = fake_daemon(vec![refusal]);
    let (code, stdout, _stderr) = run_cli(
        &[
            "--socket",
            socket.to_str().expect("utf8"),
            "hook",
            "codex",
            "UserPromptSubmit",
        ],
        Some(r#"{"prompt":"what timestamps do we prefer?"}"#),
    );
    handle.join().expect("fake daemon");
    assert_eq!(code, 0, "hooks never fail the host: {stdout}");
    assert_eq!(stdout.trim(), "{}", "no identity means no context");
}

#[test]
fn hooks_fail_neutral_when_the_daemon_is_missing() {
    let (code, stdout, _) = run_cli(
        &[
            "--socket",
            "/tmp/lore-missing.sock",
            "hook",
            "claude",
            "UserPromptSubmit",
        ],
        Some(r#"{"prompt":"hello"}"#),
    );
    assert_eq!(code, 0, "hooks never fail the host");
    assert_eq!(stdout.trim(), "{}");

    let (code, stdout, _) = run_cli(
        &[
            "--socket",
            "/tmp/lore-missing.sock",
            "hook",
            "antigravity",
            "Stop",
        ],
        Some("{}"),
    );
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), r#"{"decision":"stop"}"#);
}

#[test]
fn hooks_ignore_non_prompt_events_without_calling_the_daemon() {
    let (code, stdout, _) = run_cli(
        &[
            "--socket",
            "/tmp/lore-missing.sock",
            "hook",
            "codex",
            "PostToolUse",
        ],
        Some(r#"{"tool":"shell"}"#),
    );
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), "{}");
}

#[test]
fn prompt_hook_answers_neutrally_when_the_daemon_never_replies() {
    // A socket that accepts and then stays silent must not hold the host.
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("silent.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    let _keep = std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    let started = std::time::Instant::now();
    let (code, stdout, stderr) = run_cli(
        &[
            "--socket",
            socket.to_str().expect("utf8"),
            "hook",
            "claude",
            "UserPromptSubmit",
        ],
        Some(r#"{"prompt":"anything at all"}"#),
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout.trim(), "{}", "neutral output: {stdout}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "bounded by the hook budget"
    );
}

#[cfg(unix)]
#[test]
fn a_stalled_repository_lookup_still_answers_within_the_hook_budget() {
    // A `git` that never returns stands in for a repository on a hung filesystem.
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let git = dir.path().join("git");
    std::fs::write(&git, "#!/bin/sh\nsleep 30\n").expect("fake git");
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let socket = dir.path().join("silent.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    let _keep = std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    let payload = format!(
        r#"{{"prompt":"anything","cwd":"{}"}}"#,
        dir.path().display()
    );
    let started = std::time::Instant::now();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let (code, stdout, stderr) = run_cli_with_env(
        &[
            "--socket",
            socket.to_str().expect("utf8"),
            "hook",
            "claude",
            "UserPromptSubmit",
        ],
        Some(&payload),
        &[("PATH", &path)],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout.trim(), "{}", "neutral output: {stdout}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "bounded by the hook budget"
    );
}

fn status_body() -> String {
    serde_json::json!({
        "ok": true,
        "requestId": "s",
        "storeId": "store-abc",
        "result": { "readiness": "ready" }
    })
    .to_string()
}

fn sent(seen: &std::sync::Mutex<Vec<String>>, index: usize) -> serde_json::Value {
    let requests = seen.lock().expect("seen");
    let body = requests[index]
        .split_once("\r\n\r\n")
        .map_or(requests[index].as_str(), |(_, body)| body);
    serde_json::from_str(body).expect("request JSON")
}

#[test]
fn audit_writes_name_the_store_and_carry_a_fresh_key() {
    // The daemon refuses an admin request without a store, and an admin write
    // without a key, so both must be sent or the command can never succeed.
    let applied = serde_json::json!({
        "ok": true,
        "requestId": "r",
        "storeId": "store-abc",
        "result": { "state": "applied", "runId": "run-1" }
    })
    .to_string();
    let (socket, _dir, handle, seen) =
        fake_daemon_capturing(vec![status_body(), applied.clone(), status_body(), applied]);
    let socket = socket.to_str().expect("utf8");
    for _ in 0..2 {
        let (code, _, stderr) = run_cli(
            &["--socket", socket, "audit", "apply", "--run", "run-1"],
            None,
        );
        assert_eq!(code, 0, "{stderr}");
    }
    handle.join().expect("fake daemon");
    let (first, second) = (sent(&seen, 1), sent(&seen, 3));
    assert_eq!(first["meta"]["expectedStoreId"], "store-abc");
    let key = |request: &serde_json::Value| request["params"]["idempotencyKey"].clone();
    assert!(key(&first).is_string(), "{first}");
    assert_ne!(key(&first), key(&second), "each run is its own request");
}

#[test]
fn a_refused_write_leaves_nothing_to_retry() {
    let refused = serde_json::json!({
        "ok": false,
        "requestId": "r",
        "storeId": "store-abc",
        "error": { "code": "INVALID_ARGUMENT", "reason": "INVALID_CONTENT", "retryable": false }
    })
    .to_string();
    let (socket, dir, handle) = fake_daemon_with_status(vec![(200, status_body()), (400, refused)]);
    let home = dir.path().join("data");
    let args = [
        "--socket",
        socket.to_str().expect("utf8"),
        "--data-dir",
        home.to_str().expect("utf8"),
    ];
    let (code, _, _) = run_cli(
        &[&args[..], &["tool", "lore_retain"]].concat(),
        Some(r#"{"idempotencyKey":"refused-1","type":"note","content":""}"#),
    );
    assert_ne!(code, 0);
    handle.join().expect("fake daemon");
    let (code, stdout, stderr) = run_cli(
        &[&args[..], &["retries", "list", "--output", "json"]].concat(),
        None,
    );
    assert_eq!(code, 0, "{stderr}");
    let entries: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(entries[0]["resolved"], true, "{entries}");
    assert_eq!(entries[0]["outcome"], "discarded", "{entries}");
}

#[test]
fn a_write_that_failed_inside_the_daemon_stays_retryable() {
    let failed = serde_json::json!({
        "ok": false,
        "requestId": "r",
        "storeId": "store-abc",
        "error": { "code": "INTERNAL", "reason": "OPERATION_PANICKED", "retryable": false }
    })
    .to_string();
    let (socket, dir, handle) = fake_daemon_with_status(vec![(200, status_body()), (500, failed)]);
    let home = dir.path().join("data");
    let args = [
        "--socket",
        socket.to_str().expect("utf8"),
        "--data-dir",
        home.to_str().expect("utf8"),
    ];
    let (code, _, _) = run_cli(
        &[&args[..], &["tool", "lore_retain"]].concat(),
        Some(r#"{"idempotencyKey":"failed-1","type":"note","content":"Keep me."}"#),
    );
    assert_ne!(code, 0);
    handle.join().expect("fake daemon");
    let (code, stdout, stderr) = run_cli(
        &[&args[..], &["retries", "list", "--output", "json"]].concat(),
        None,
    );
    assert_eq!(code, 0, "{stderr}");
    let entries: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(entries[0]["key"], "failed-1", "{entries}");
    assert_ne!(entries[0]["resolved"], true, "{entries}");
}

#[test]
fn analyze_refuses_input_that_is_not_an_object() {
    let (code, _, stderr) = run_cli(
        &[
            "--socket",
            "/tmp/does-not-exist.sock",
            "analyze",
            "--kind",
            "expand",
        ],
        Some("[1]"),
    );
    assert_ne!(code, 0);
    assert!(stderr.contains("must be a JSON object"), "{stderr}");
}
