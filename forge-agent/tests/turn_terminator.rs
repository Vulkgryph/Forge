// SPDX-License-Identifier: Apache-2.0
//! Every turn ends with a terminator the client can see.
//!
//! A client holds a turn open — busy, input latched — until it reads `done`,
//! `cancelled` or `turn_discarded`. The general API-error path sent `error` and
//! returned, and nothing after it said the turn was over. On a first turn that
//! went unnoticed, because a turn that produced nothing is discarded and
//! `turn_discarded` ends it. On a later turn, after a tool had run, history had
//! grown, so nothing was discarded and nothing was sent: the client sat busy
//! for good. That is the "stuck after two or three messages" lockup.
//!
//! These drive the real binary in headless mode against a loopback-only fake
//! provider, scripted per request. Nothing contacts a real model or reads the
//! user's configuration.
//!
//! The stall cases need the `bastion` feature, which is the only build with
//! an idle limit on the model stream:
//!   cargo test -p forge-agent --no-default-features --features bastion --test turn_terminator

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// A hang-breaker. A turn that never ends is the bug, so every wait has one.
const WAIT: Duration = Duration::from_secs(45);

/// How long a stalled fixture holds the connection with nothing on it. Far
/// past the idle limit the stall cases set, and short of `WAIT`.
const STALL: Duration = Duration::from_secs(20);

// ── The fake provider ───────────────────────────────────────────────────────

struct Provider {
    /// What request N gets. Past the end, `text:RECOVERED`.
    script: Vec<String>,
    requests: Mutex<Vec<Value>>,
    protocol: &'static str,
}

fn start_provider(protocol: &'static str, script: &[&str]) -> (Arc<Provider>, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Provider {
        script: script.iter().map(|s| s.to_string()).collect(),
        requests: Mutex::new(Vec::new()),
        protocol,
    });
    let served = Arc::clone(&state);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let state = Arc::clone(&served);
            thread::spawn(move || {
                let _ = handle(stream, &state);
            });
        }
    });
    (state, port)
}

fn handle(mut stream: TcpStream, state: &Provider) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if request_line.starts_with("GET") {
        let body = json!({"data": [{"id": "terminator-fixture", "context_length": 131072}]}).to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )?;
        return stream.flush();
    }

    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let step = {
        let mut requests = state.requests.lock().unwrap();
        requests.push(request);
        state
            .script
            .get(requests.len() - 1)
            .cloned()
            .unwrap_or_else(|| "text:RECOVERED".to_string())
    };

    if let Some(code) = step.strip_prefix("http:") {
        let body = json!({"error": {"message": "injected terminal fault"}}).to_string();
        write!(
            stream,
            "HTTP/1.1 {code} Injected\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )?;
        stream.flush()?;
        return stream.shutdown(Shutdown::Write);
    }

    if step == "stall_head" {
        // The request was read; the response never starts.
        thread::sleep(STALL);
        return Ok(());
    }

    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")?;
    stream.flush()?;

    let anthropic = state.protocol == "anthropic";
    if anthropic {
        event(&mut stream, Some("message_start"), &json!({"message": {"usage": {"input_tokens": 10}}}))?;
    }

    if step == "tool" {
        if anthropic {
            event(&mut stream, Some("content_block_start"), &json!({
                "index": 0,
                "content_block": {"type": "tool_use", "id": "fixture-tool", "name": "read_file", "input": {}}
            }))?;
            event(&mut stream, Some("content_block_delta"), &json!({
                "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": r#"{"path":"note.txt"}"#}
            }))?;
            event(&mut stream, Some("content_block_stop"), &json!({"index": 0}))?;
            finish_anthropic(&mut stream, "tool_use")?;
        } else {
            delta(&mut stream, &json!({
                "tool_calls": [{
                    "index": 0, "id": "fixture-tool", "type": "function",
                    "function": {"name": "read_file", "arguments": r#"{"path":"note.txt"}"#}
                }]
            }), None)?;
            delta(&mut stream, &json!({}), Some("tool_calls"))?;
            stream.write_all(b"data: [DONE]\n\n")?;
        }
        return stream.flush();
    }

    let text = match step.strip_prefix("text:") {
        Some(t) => t.to_string(),
        None => "PARTIAL".to_string(), // stall_body
    };
    if anthropic {
        event(&mut stream, Some("content_block_delta"), &json!({
            "index": 0, "delta": {"type": "text_delta", "text": text}
        }))?;
    } else {
        delta(&mut stream, &json!({"content": text}), None)?;
    }
    if step == "stall_body" {
        // Headers and a token, then silence on an open connection.
        thread::sleep(STALL);
        return Ok(());
    }
    if anthropic {
        finish_anthropic(&mut stream, "end_turn")?;
    } else {
        delta(&mut stream, &json!({}), Some("stop"))?;
        stream.write_all(b"data: [DONE]\n\n")?;
    }
    stream.flush()
}

fn finish_anthropic(w: &mut TcpStream, stop_reason: &str) -> std::io::Result<()> {
    event(w, Some("message_delta"), &json!({
        "delta": {"stop_reason": stop_reason}, "usage": {"output_tokens": 10}
    }))?;
    event(w, Some("message_stop"), &json!({}))
}

fn event(w: &mut TcpStream, kind: Option<&str>, value: &Value) -> std::io::Result<()> {
    let mut payload = String::new();
    if let Some(kind) = kind {
        payload.push_str("event: ");
        payload.push_str(kind);
        payload.push('\n');
    }
    payload.push_str("data: ");
    payload.push_str(&value.to_string());
    payload.push_str("\n\n");
    w.write_all(payload.as_bytes())?;
    w.flush()
}

fn delta(w: &mut TcpStream, body: &Value, finish: Option<&str>) -> std::io::Result<()> {
    event(w, None, &json!({"choices": [{"index": 0, "delta": body, "finish_reason": finish}]}))
}

// ── The agent under test ────────────────────────────────────────────────────

struct Agent {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    events: Arc<Mutex<Vec<Value>>>,
}

impl Agent {
    fn start(home: &Path, idle_secs: Option<u64>) -> Agent {
        let mut command = Command::new(env!("CARGO_BIN_EXE_forge-agent"));
        command.arg("--headless");
        command
            .current_dir(home.join("workspace"))
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local").join("share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("FORGE_CONFIG_FILE", home.join(".config/forge/config.toml"))
            .env_remove("FORGE_STREAM_IDLE_SECS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(home.join("stderr.log"))
                    .expect("open stderr log"),
            ));
        if let Some(secs) = idle_secs {
            command.env("FORGE_STREAM_IDLE_SECS", secs.to_string());
        }

        let mut child = command.spawn().expect("spawn forge-agent");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        let events = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&events);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let message: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|_| json!({"type": "invalid_json", "line": line}));
                collected.lock().unwrap().push(message.clone());
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Agent { child, stdin, rx, events }
    }

    fn send(&mut self, message: Value) {
        let frame = format!("{message}\n");
        let _ = self.stdin.write_all(frame.as_bytes());
        let _ = self.stdin.flush();
    }

    fn until(&mut self, kinds: &[&str], phase: &str) -> Result<Value, String> {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "[{phase}] timed out waiting for {kinds:?}; agent emitted [{}]",
                    self.kinds().join(", ")
                ));
            }
            match self.rx.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(message) => {
                    if let Some(kind) = message.get("type").and_then(Value::as_str) {
                        if kinds.contains(&kind) {
                            return Ok(message);
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        return Err(format!("agent exited unexpectedly: {status}"));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Err("agent closed its output".into()),
            }
        }
    }

    /// Everything emitted, by type, in order.
    fn kinds(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| e.get("type").and_then(Value::as_str).map(str::to_string))
            .collect()
    }

    fn events(&self) -> Vec<Value> {
        self.events.lock().unwrap().clone()
    }

    fn close(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.send(json!({"type": "quit"}));
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// ── Fixtures ────────────────────────────────────────────────────────────────

fn fixture(name: &str, protocol: &str, port: u16) -> PathBuf {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("turn-terminator").join(name);
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".config/forge")).unwrap();
    let workspace = home.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    // Its own repository, so the agent's worktree walk stops here and not at
    // the checkout this test runs from.
    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "fixture@forge.invalid"],
        &["config", "user.name", "Forge fixture"],
    ] {
        let ok = Command::new("git")
            .args(args)
            .current_dir(&workspace)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run git")
            .success();
        assert!(ok, "git {args:?}");
    }
    std::fs::write(workspace.join("note.txt"), "a note for the fixture tool\n").unwrap();
    std::fs::write(
        home.join(".config/forge/config.toml"),
        format!(
            r#"
[models]
default = "fixture"
[[models.endpoints]]
name = "fixture"
base_url = "http://127.0.0.1:{port}/v1"
model_id = "terminator-fixture"
max_context_tokens = 131072
max_output_tokens = 64
request_timeout_secs = 40
endpoint_type = "{protocol}"
api_key = "loopback-fixture-not-a-real-key"
[agent]
thinking_mode = false
auto_approve_reads = true
auto_approve_writes = false
max_history_messages = 200
compaction_threshold = 150
"#
        ),
    )
    .unwrap();
    home
}

/// Start the agent and refuse to go on unless it loaded the fixture endpoint.
fn start(home: &Path, idle_secs: Option<u64>) -> Agent {
    let mut agent = Agent::start(home, idle_secs);
    let init = agent.until(&["init"], "startup").unwrap_or_else(|e| fail(&agent, home, &e));
    let model = init.get("model_id").and_then(Value::as_str).unwrap_or_default();
    assert_eq!(model, "terminator-fixture", "refusing to send: not the isolated fixture");
    agent
}

fn fail(agent: &Agent, home: &Path, why: &str) -> ! {
    let stderr = std::fs::read_to_string(home.join("stderr.log")).unwrap_or_default();
    panic!(
        "{why}\nevents: [{}]\nagent stderr: {}",
        agent.kinds().join(", "),
        stderr.trim()
    );
}

const TERMINATORS: [&str; 3] = ["done", "cancelled", "turn_discarded"];

/// Terminators between event `from` and the end, by type.
fn terminators_since(agent: &Agent, from: usize) -> Vec<String> {
    agent.kinds()[from..]
        .iter()
        .filter(|k| TERMINATORS.contains(&k.as_str()))
        .cloned()
        .collect()
}

/// Let anything still in flight arrive, so a second terminator would be seen.
fn settle() {
    thread::sleep(Duration::from_millis(1500));
}

/// One turn that runs a tool, then fails on the follow-up request. The turn
/// must end `error` then `done` — exactly one terminator, after the error —
/// and the session must take another turn.
fn error_after_a_tool_ends_the_turn(protocol: &'static str) {
    let (provider, port) = start_provider(protocol, &["tool", "http:401"]);
    let home = fixture(&format!("{protocol}-error-after-tool"), protocol, port);
    let mut agent = start(&home, None);

    let from = agent.kinds().len();
    agent.send(json!({"type": "send_message", "content": "Read note.txt."}));
    agent
        .until(&["done", "turn_discarded", "cancelled"], "the failing turn")
        .unwrap_or_else(|e| fail(&agent, &home, &e));
    settle();

    let turn: Vec<String> = agent.kinds()[from..].to_vec();
    let at = |k: &str| turn.iter().position(|t| t == k);
    let tool = at("tool_result").unwrap_or_else(|| fail(&agent, &home, "the tool never ran"));
    let error = turn.iter().rposition(|t| t == "error")
        .unwrap_or_else(|| fail(&agent, &home, "the API error was not reported"));
    let done = at("done").unwrap_or_else(|| fail(&agent, &home, "no done"));
    assert!(tool < error && error < done, "want tool_result < error < done, got {turn:?}");
    assert_eq!(terminators_since(&agent, from), vec!["done"], "exactly one terminator: {turn:?}");
    assert_eq!(provider.requests.lock().unwrap().len(), 2, "the 401 was retried");

    // Released, not merely labelled: the next message is acted on.
    let from = agent.kinds().len();
    agent.send(json!({"type": "send_message", "content": "Again."}));
    agent.until(&["done"], "the next turn").unwrap_or_else(|e| fail(&agent, &home, &e));
    settle();
    assert_eq!(terminators_since(&agent, from), vec!["done"]);
    assert!(agent
        .events()
        .iter()
        .any(|e| e.get("content").and_then(Value::as_str) == Some("RECOVERED")));
    agent.close();
}

/// Tool, answer; then a plain answer. One `done` per turn, no `error`.
fn the_happy_path_ends_each_turn_once(protocol: &'static str) {
    let (_provider, port) = start_provider(protocol, &["tool", "text:FINISHED", "text:SECOND"]);
    let home = fixture(&format!("{protocol}-happy"), protocol, port);
    let mut agent = start(&home, None);

    for (message, answer) in [("Read note.txt.", "FINISHED"), ("And again.", "SECOND")] {
        let from = agent.kinds().len();
        agent.send(json!({"type": "send_message", "content": message}));
        agent.until(&["done"], message).unwrap_or_else(|e| fail(&agent, &home, &e));
        settle();
        let turn = agent.kinds()[from..].to_vec();
        assert_eq!(terminators_since(&agent, from), vec!["done"], "{message}: {turn:?}");
        assert!(!turn.iter().any(|k| k == "error"), "{message}: {turn:?}");
        assert!(agent
            .events()
            .iter()
            .any(|e| e.get("content").and_then(Value::as_str) == Some(answer)));
    }
    agent.close();
}

#[test]
fn open_ai_error_after_a_tool_ends_the_turn() {
    error_after_a_tool_ends_the_turn("open_ai");
}
#[test]
fn anthropic_error_after_a_tool_ends_the_turn() {
    error_after_a_tool_ends_the_turn("anthropic");
}
#[test]
fn open_ai_happy_path_ends_each_turn_once() {
    the_happy_path_ends_each_turn_once("open_ai");
}
#[test]
fn anthropic_happy_path_ends_each_turn_once() {
    the_happy_path_ends_each_turn_once("anthropic");
}

/// A stream that goes silent is abandoned at the idle limit, reported, and the
/// turn ends `error` then `done` — well before the endpoint's 40 s request
/// timeout, which is the only limit a default build has. Not retried.
#[cfg(feature = "bastion")]
fn a_stall_ends_the_turn(protocol: &'static str, script: &[&str], name: &str) {
    const IDLE: u64 = 2;
    let (provider, port) = start_provider(protocol, script);
    let home = fixture(&format!("{protocol}-{name}"), protocol, port);
    let mut agent = start(&home, Some(IDLE));

    let from = agent.kinds().len();
    let began = Instant::now();
    agent.send(json!({"type": "send_message", "content": "Read note.txt."}));
    agent
        .until(&["done", "turn_discarded", "cancelled"], "the stalled turn")
        .unwrap_or_else(|e| fail(&agent, &home, &e));
    let took = began.elapsed();
    settle();

    let events = agent.events()[from..].to_vec();
    let turn: Vec<&str> = events.iter().filter_map(|e| e["type"].as_str()).collect();
    let error = events
        .iter()
        .rposition(|e| e["type"] == "error")
        .unwrap_or_else(|| fail(&agent, &home, "the stall was not reported"));
    let message = events[error]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&format!("sent nothing for {IDLE}s")),
        "not the stall report: {message}"
    );
    let done = turn.iter().position(|t| *t == "done").unwrap_or(usize::MAX);
    assert!(error < done && done != usize::MAX, "want error then done, got {turn:?}");
    assert_eq!(terminators_since(&agent, from), vec!["done"], "{turn:?}");
    assert!(took < Duration::from_secs(15), "the idle limit did not fire: took {took:?}");
    assert_eq!(provider.requests.lock().unwrap().len(), script.len(), "the stall was retried");

    let from = agent.kinds().len();
    agent.send(json!({"type": "send_message", "content": "Again."}));
    agent.until(&["done"], "after the stall").unwrap_or_else(|e| fail(&agent, &home, &e));
    settle();
    assert_eq!(terminators_since(&agent, from), vec!["done"]);
    agent.close();
}

#[cfg(feature = "bastion")]
#[test]
fn open_ai_a_stall_mid_stream_ends_the_turn() {
    a_stall_ends_the_turn("open_ai", &["stall_body"], "stall-body");
}
#[cfg(feature = "bastion")]
#[test]
fn anthropic_a_stall_mid_stream_ends_the_turn() {
    a_stall_ends_the_turn("anthropic", &["stall_body"], "stall-body");
}
#[cfg(feature = "bastion")]
#[test]
fn open_ai_a_stall_before_the_response_ends_the_turn() {
    a_stall_ends_the_turn("open_ai", &["tool", "stall_head"], "stall-head");
}
#[cfg(feature = "bastion")]
#[test]
fn anthropic_a_stall_before_the_response_ends_the_turn() {
    a_stall_ends_the_turn("anthropic", &["tool", "stall_head"], "stall-head");
}
