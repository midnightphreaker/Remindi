use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    process::{Command, Stdio},
    thread,
};

fn fixture(listener: TcpListener, reminders: Value) {
    loop {
        let (mut stream, _) = listener.accept().unwrap();
        let mut bytes = Vec::new();
        let mut buf = [0; 8192];
        let request = loop {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&buf[..n]);
            let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") else {
                continue;
            };
            let header = String::from_utf8_lossy(&bytes[..end]);
            let len: usize = header
                .lines()
                .find_map(|s| {
                    s.to_lowercase()
                        .strip_prefix("content-length: ")
                        .and_then(|s| s.parse().ok())
                })
                .unwrap_or(0);
            if bytes.len() >= end + 4 + len {
                break serde_json::from_slice::<Value>(&bytes[end + 4..end + 4 + len])
                    .unwrap_or(Value::Null);
            }
        };
        let method = request["method"].as_str().unwrap_or("");
        let body = match method {
            "initialize" => {
                json!({"protocolVersion":request["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}})
            }
            "notifications/initialized" => {
                write!(
                    stream,
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                continue;
            }
            "tools/call" if request["params"]["name"] == "remindi_cancel" => {
                json!({"content":[],"isError":true,"structuredContent":{"ok":false,"error":{"code":"VERSION_CONFLICT","details":{"current_version":5},"retryable":true}}})
            }
            "tools/call" => {
                assert_eq!(request["params"]["name"], "remindi_list");
                let data = if reminders.is_null() {
                    json!({"items":[]})
                } else {
                    json!({"items":reminders,"next_cursor":null})
                };
                json!({"content":[],"structuredContent":{"ok":true,"data":data}})
            }
            _ => {
                write!(stream,"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                continue;
            }
        };
        let response = json!({"jsonrpc":"2.0","id":request["id"],"result":body}).to_string();
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response).unwrap();
        if method == "tools/call" {
            break;
        }
    }
}

#[test]
fn missing_cursor_cannot_clear_a_due_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = thread::spawn(move || fixture(listener, Value::Null));
    let mut child = Command::new(env!("CARGO_BIN_EXE_remindi-codex"))
        .arg("prompt")
        .env("REMINDI_URL", url)
        .env("REMINDI_PROJECT_ID", "fixture")
        .env("REMINDI_PROJECT_ROOT", dir.path())
        .env("XDG_DATA_HOME", dir.path())
        .env_remove("REMINDI_API_TOKEN")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    write!(
        child.stdin.take().unwrap(),
        "{}",
        json!({"session_id":"abc","cwd":dir.path()})
    )
    .unwrap();
    let result = child.wait().unwrap();
    server.join().unwrap();
    assert!(!result.success());
    assert!(!dir.path().join("remindi-codex/inbox.db").exists());
}

#[test]
fn stale_version_is_a_definite_conflict() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = thread::spawn(move || fixture(listener, Value::Null));
    let mut child = Command::new(env!("CARGO_BIN_EXE_remindi-codex"))
        .arg("schedule")
        .env("REMINDI_URL", url)
        .env_remove("REMINDI_API_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(
        child.stdin.take().unwrap(),
        "{}",
        json!({"name":"remindi_cancel","arguments":{"remindi_id":"fixture","expected_version":1}})
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"error":"version_conflict"})
    );
}

#[test]
fn standalone_prompt_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for _ in 0..2 {
            fixture(
                listener.try_clone().unwrap(),
                json!([{"project_id":"fixture","source_session_id":"abc","id":"due","message":"check fixture","state":"due","occurrence_no":1,"next_fire_at":"2026-01-01T00:00:00Z"}]),
            );
        }
    });
    for turn in 0..2 {
        let mut child = Command::new(env!("CARGO_BIN_EXE_remindi-codex"))
            .arg("prompt")
            .env("REMINDI_URL", &url)
            .env("REMINDI_PROJECT_ID", "fixture")
            .env("REMINDI_PROJECT_ROOT", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env_remove("REMINDI_API_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            child.stdin.take().unwrap(),
            "{}",
            json!({"session_id":"abc","cwd":dir.path()})
        )
        .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).contains("check fixture"),
            turn == 0
        );
    }
    server.join().unwrap();
}

#[test]
fn idle_poller_rechecks_at_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let deadline = chrono::Utc::now() + chrono::Duration::milliseconds(450);
    let server = thread::spawn(move || {
        let items = json!([{"project_id":"fixture","source_session_id":"abc","id":"timed","message":"fixture","state":"scheduled","occurrence_no":1,"next_fire_at":deadline.to_rfc3339()}]);
        fixture(listener.try_clone().unwrap(), items.clone());
        fixture(listener, items);
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_remindi-codex"))
        .args(["poll", "abc"])
        .env("REMINDI_URL", url)
        .env("REMINDI_PROJECT_ID", "fixture")
        .env("XDG_DATA_HOME", dir.path())
        .env_remove("REMINDI_API_TOKEN")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(4);
    let path = dir.path().join("remindi-codex/inbox.db");
    let mut ready = false;
    while std::time::Instant::now() < until {
        if path.exists()
            && let Ok(db) = rusqlite::Connection::open(&path)
            && let Ok(1) = db.query_row(
                "SELECT count(*) FROM receipts WHERE channel='display'",
                [],
                |r| r.get::<_, i64>(0),
            )
        {
            ready = true;
            break;
        }
        thread::sleep(std::time::Duration::from_millis(20));
    }
    child.kill().unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(ready);
    assert!(chrono::Utc::now() >= deadline);
    assert!(result.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&result.stderr)
            .matches("new due reminder")
            .count(),
        1
    );
    server.join().unwrap();
}
