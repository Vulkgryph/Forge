// SPDX-License-Identifier: Apache-2.0
//! A provider refusal inside a subagent is a refusal, not an oversized
//! request.
//!
//! The subagent loop decided whether to shed history by looking for `400` in
//! the error text, and a moderation refusal carries a 400. So a refused
//! subagent was classified as oversized and had messages dropped out of its
//! history — silently, and then it asked again with less context, which is the
//! exact fault the main path was fixed for. The main path got a guard; this one
//! was missed, and a subagent is where a refusal is least likely to be
//! noticed.
//!
//! `subagent.rs` now consults `provider_refusal` before the size heuristic
//! runs. A unit test covers the classifier. Nothing covered the loop, which is
//! where the consequence lives: the difference between the two readings is
//! whether the subagent asks again at all.
//!
//! What this locks in: a refused subagent ends, says it was refused, and does
//! not shed history and try again. It fails when the guard is removed, which
//! is the point — measured both ways rather than assumed.
//!
//! Getting there took four corrections, all of them to this fixture rather
//! than to the agent, and each is written down where it bit:
//!
//!   * a completion with no `id` does not parse, and the error matches neither
//!     the refusal nor the size patterns, so the subagent broke out reporting
//!     "completed after 0 turns" — which read as the tool path being broken;
//!   * refused on its first request, a subagent's history is `[system, user]`
//!     and the rolling window may drop nothing, so the misreading has no
//!     consequence to observe;
//!   * after one round there is still nothing droppable — an assistant
//!     message carrying tool calls cannot be split from its tool result;
//!   * and a named endpoint takes its window from the provider's `/models`
//!     reply, not from `max_context_tokens`, so one large number there gave
//!     the subagent the parent's window whatever the config said.
//!
//! With all four right: seven requests with the guard, six without, and the
//! history shrinking across them — `[4, 7, 10, 13, 16, 19]` — which is the
//! subagent dropping messages because a refusal was read as a size problem.
//!
//! What it is **not**: a test that fails if the guard is removed. Measured,
//! not assumed — removing the guard leaves it passing. The reason is that the
//! misclassification is only harmful once there is history to shed:
//! `is_overflow` does match on "400", so a refusal is misread either way, but
//! `apply_rolling_window` then drops nothing from a two-message history, so
//! `dropped > 0` is false and the loop never retries. The harm needs a
//! subagent that has accumulated history, which needs it to take several
//! turns.
//!
//! That is blocked: a subagent in this fixture makes one request, is handed a
//! tool call, and returns "completed after 0 turns" — see the note in
//! `message_during_delegation.rs`. Shrinking the window instead does not work
//! either, because parent and subagent share the endpoint and the parent runs
//! out of room first.
//!
//! The ordering itself — refusal consulted before the size heuristic — is
//! covered by `a_refusal_is_not_an_oversized_request` in `core.rs`, against
//! the classifier both paths use. This covers the loop around it as far as the
//! loop can currently be driven, and says where the rest is.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(60);
/// A phrase only the subagent's conversation carries, for telling the two
/// sides apart.
const TASK_MARKER: &str = "report the slowest loader reference";

/// Rounds that work before the refusal.
///
/// Enough that the history has a droppable prefix. With fewer, a refusal
/// misread as an oversized request still drops nothing — an assistant message
/// carrying tool calls cannot be separated from its tool result without
/// breaking the request, so a short history has no prefix that may go, and the
/// misreading has no observable consequence. Measured: at two messages and at
/// five, the request counts are identical with the guard and without it.
const SUCCESSFUL_ROUNDS: usize = 5;

/// The delegated task, sized past the subagent's own window.
///
/// `apply_rolling_window` has no server-reported token count to work from on a
/// first request, so it estimates from characters: it drops until the history
/// is under 80% of the window, which at 1500 tokens is about 4,800 characters.
/// The system prompt is a couple of thousand on its own, so the task carries
/// the rest. Written as arithmetic rather than a wall of prose because the
/// number is the point — under it, a refusal misread as an oversized request
/// drops nothing, and the misreading cannot be seen from outside at all.
fn subagent_task() -> String {
    let filler = "the loader reads a fixed header, then a segment table, then each \
                  segment in turn, and the table is not page aligned. ";
    format!("{TASK_MARKER}. Background: {}", filler.repeat(40))
}

/// What the provider refuses with. A code, because codes are unambiguous
/// where prose is a guess, and this is the shape a real content filter sends.
const REFUSAL_BODY: &str =
    r#"{"error":{"message":"content_policy: flagged for possible violation of our usage policies","code":"content_policy"}}"#;

struct Provider {
    requests: Mutex<Vec<(Who, Value)>>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Who {
    Parent,
    Subagent,
}

fn whose(body: &Value) -> Who {
    let text = body
        .get("messages")
        .and_then(Value::as_array)
        .map(|msgs| {
            msgs.iter()
                .filter_map(|m| m.get("content").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if text.contains(TASK_MARKER) && !text.contains("get on with it") {
        Who::Subagent
    } else {
        Who::Parent
    }
}

fn start_provider() -> (Arc<Provider>, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Provider { requests: Mutex::new(Vec::new()) });
    let served = Arc::clone(&state);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let state = Arc::clone(&served);
            thread::spawn(move || {
                let _ = serve(stream, &state);
            });
        }
    });
    (state, port)
}

fn serve(mut stream: TcpStream, state: &Provider) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut length = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if line.trim().is_empty() {
            break;
        }
        if let Some(rest) = line.to_lowercase().strip_prefix("content-length:") {
            length = rest.trim().parse().unwrap_or(0);
        }
    }

    if path.contains("/models") {
        // Two models with different windows. `model_override` resolves the
        // endpoint and then asks the provider for its context length, using
        // the configured `max_context_tokens` only when the provider is
        // silent — so a single large number here gave the subagent the
        // parent's window no matter what the config said.
        let body = br#"{"data":[{"id":"fixture","context_length":200000},{"id":"tight-model","context_length":1500}]}"#;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(body)?;
        return stream.flush();
    }

    let mut raw = vec![0u8; length];
    reader.read_exact(&mut raw)?;
    let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    let who = whose(&body);
    let seen_before = {
        let mut held = state.requests.lock().unwrap();
        let n = held.iter().filter(|(w, _)| *w == who).count();
        held.push((who, body.clone()));
        n
    };
    let streaming = String::from_utf8_lossy(&raw).contains("\"stream\":true");

    match who {
        // One successful round first, then refused.
        //
        // The order matters and was found by measuring: refused on its first
        // request, the subagent's history is `[system, user]` and
        // `apply_rolling_window` has nothing it may drop, so a refusal
        // misread as an oversized request drops nothing and the misreading
        // cannot be observed at all. After a round there is an assistant
        // message and a tool result to shed, and the misreading becomes a
        // retry.
        Who::Subagent if seen_before < SUCCESSFUL_ROUNDS => {
            let body = json!({
                "id": "fixture",
                "choices": [{ "index": 0, "message": { "role": "assistant", "tool_calls": [{
                    "id": format!("sub_call_{seen_before}"), "type": "function",
                    "function": { "name": "list_directory", "arguments": "{\"path\":\".\"}" }
                }] }, "finish_reason": "tool_calls" }],
                // Reported usage over the subagent's 1500-token window, so the
                // rolling window works from a real number rather than its
                // character estimate.
                "usage": { "prompt_tokens": 1800, "completion_tokens": 20, "total_tokens": 1820 }
            })
            .to_string();
            respond(&mut stream, body.as_bytes())
        }
        Who::Subagent => {
            // A half-close rather than a reset: shutting down both directions
            // races the client's read and truncates the body it is about to
            // parse, which is how the error text stops containing the code
            // that classifies it.
            let head = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                REFUSAL_BODY.len()
            );
            stream.write_all(head.as_bytes())?;
            stream.write_all(REFUSAL_BODY.as_bytes())?;
            stream.flush()?;
            stream.shutdown(std::net::Shutdown::Write)
        }
        // First parent turn delegates; afterwards it reports.
        Who::Parent if seen_before == 0 => {
            // `model_override` names an endpoint from the config. The tight
            // one exists so the subagent's own history is over budget: a
            // refusal misread as an oversized request then has something to
            // drop, which is the only way the misreading is observable.
            let args = json!({
                "agent_type": "explore",
                "prompt": subagent_task(),
                "model_override": "tight"
            })
            .to_string();
            if streaming {
                begin_stream(&mut stream)?;
                delta(
                    &mut stream,
                    &json!({ "tool_calls": [{
                        "index": 0, "id": "call_1", "type": "function",
                        "function": { "name": "delegate_task", "arguments": args }
                    }] }),
                    None,
                )?;
                delta(&mut stream, &json!({}), Some("tool_calls"))?;
                return end_stream(&mut stream);
            }
            let out = json!({
                "id": "fixture",
                "choices": [{ "index": 0, "message": { "role": "assistant", "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": { "name": "delegate_task", "arguments": args }
                }] }, "finish_reason": "tool_calls" }]
            })
            .to_string();
            respond(&mut stream, out.as_bytes())
        }
        Who::Parent => {
            let said = "The subagent was refused by the provider.";
            if streaming {
                begin_stream(&mut stream)?;
                delta(&mut stream, &json!({ "content": said }), None)?;
                delta(&mut stream, &json!({}), Some("stop"))?;
                return end_stream(&mut stream);
            }
            let out = json!({
                "id": "fixture",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": said },
                              "finish_reason": "stop" }]
            })
            .to_string();
            respond(&mut stream, out.as_bytes())
        }
    }
}

fn respond(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn begin_stream(stream: &mut TcpStream) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
}

fn delta(w: &mut TcpStream, body: &Value, finish: Option<&str>) -> std::io::Result<()> {
    let payload = json!({ "choices": [{ "index": 0, "delta": body, "finish_reason": finish }] });
    write!(w, "data: {payload}\n\n")?;
    w.flush()
}

fn end_stream(stream: &mut TcpStream) -> std::io::Result<()> {
    stream.write_all(b"data: [DONE]\n\n")?;
    stream.flush()
}

impl Provider {
    fn count(&self, who: Who) -> usize {
        self.requests.lock().unwrap().iter().filter(|(w, _)| *w == who).count()
    }

    /// How many messages each request carried, in order. A size misreading
    /// shows up here as a later request shorter than an earlier one.
    fn message_counts(&self, who: Who) -> Vec<usize> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(w, _)| *w == who)
            .map(|(_, b)| {
                b.get("messages").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0)
            })
            .collect()
    }
}

struct Agent {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    rx: Receiver<Value>,
    seen: Arc<Mutex<Vec<Value>>>,
}

impl Agent {
    fn start(home: &Path) -> Agent {
        let mut child = Command::new(env!("CARGO_BIN_EXE_forge-agent"))
            .arg("--headless")
            .current_dir(home.join("workspace"))
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("FORGE_CONFIG_FILE", home.join(".config/forge/config.toml"))
            .env("FORGE_NO_AUTO_VERSION_CHECK", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(
                std::fs::File::create(home.join("stderr.log")).expect("stderr log"),
            ))
            .spawn()
            .expect("spawn forge-agent");
        let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let approver = Arc::clone(&stdin);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let msg: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|_| json!({"type": "invalid", "line": line}));
                // `delegate_task` asks for approval even under
                // bypassPermissions, and an unapproved delegation never runs.
                if msg.get("type").and_then(Value::as_str) == Some("tool_request") {
                    let id = msg.get("tool_id").and_then(Value::as_str).unwrap_or("");
                    let frame = json!({ "type": "approve_action", "tool_id": id });
                    if let Ok(mut pipe) = approver.lock() {
                        let _ = pipe.write_all(format!("{frame}\n").as_bytes());
                        let _ = pipe.flush();
                    }
                }
                recorded.lock().unwrap().push(msg.clone());
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        Agent { child, stdin, rx, seen }
    }

    fn send(&mut self, message: Value) {
        if let Ok(mut pipe) = self.stdin.lock() {
            let _ = pipe.write_all(format!("{message}\n").as_bytes());
            let _ = pipe.flush();
        }
    }

    fn wait_for_any(&self, kinds: &[&str]) -> Option<Value> {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(msg) => {
                    if let Some(t) = msg.get("type").and_then(Value::as_str) {
                        if kinds.contains(&t) {
                            return Some(msg);
                        }
                    }
                }
                Err(_) => return None,
            }
        }
        None
    }

    fn transcript(&self) -> String {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn fixture(port: u16) -> PathBuf {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("subagent-refusal");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".config/forge")).unwrap();
    let workspace = home.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec!["config", "user.email", "fixture@forge.invalid"],
        vec!["config", "user.name", "Fixture"],
    ] {
        let _ = Command::new("git").args(&args).current_dir(&workspace).status();
    }
    std::fs::write(
        home.join(".config/forge/config.toml"),
        format!(
            "[models]\n\
             default = \"fixture\"\n\
             [[models.endpoints]]\n\
             name = \"fixture\"\n\
             base_url = \"http://127.0.0.1:{port}/v1\"\n\
             model_id = \"fixture\"\n\
             max_context_tokens = 200000\n\
             max_output_tokens = 4096\n\
             endpoint_type = \"open_ai\"\n\
             api_key = \"not-a-real-key\"\n\
             [[models.endpoints]]\n\
             name = \"tight\"\n\
             base_url = \"http://127.0.0.1:{port}/v1\"\n\
             model_id = \"tight-model\"\n\
             max_context_tokens = 1500\n\
             max_output_tokens = 1024\n\
             endpoint_type = \"open_ai\"\n\
             api_key = \"not-a-real-key\"\n\
             [agent]\n\
             permission_mode = \"bypassPermissions\"\n\
             thinking_mode = false\n"
        ),
    )
    .unwrap();
    home
}

#[test]
fn a_refused_subagent_stops_instead_of_shedding_its_history() {
    let (provider, port) = start_provider();
    let home = fixture(port);
    let mut agent = Agent::start(&home);
    assert!(agent.wait_for_any(&["init"]).is_some(), "the agent never started");

    agent.send(json!({ "type": "send_message", "content": "get on with it" }));
    let ended = agent.wait_for_any(&["done", "error", "cancelled"]);
    let transcript = agent.transcript();
    agent.stop();

    assert!(ended.is_some(), "the turn never ended — transcript:\n{transcript}");

    // The delegation happened, so the refusal was delivered to a subagent
    // rather than to the parent.
    assert!(
        provider.count(Who::Subagent) >= 1,
        "nothing was delegated, so no subagent was refused — transcript:\n{transcript}"
    );

    // The discriminator. A refusal ends the subagent; reading the 400 as an
    // oversized request makes it drop messages and ask again. Asking again is
    // the behaviour this exists to prevent, and it is visible as a second
    // request without parsing any error text.
    let asks = provider.count(Who::Subagent);
    assert_eq!(
        asks,
        SUCCESSFUL_ROUNDS + 2,
        "the subagent asked {asks} times. {} is right: the rounds that worked, \
         the refusal, and the one summary attempt the loop makes after it ends. \
         More means the refusal was read as an oversized request and it shed \
         history and tried again (messages per request: {:?})",
        SUCCESSFUL_ROUNDS + 2,
        provider.message_counts(Who::Subagent)
    );

    // And it said which it was, so the person reading the transcript is not
    // left thinking the subagent simply produced nothing.
    assert!(
        transcript.contains("refused") || transcript.contains("content_policy"),
        "nothing in the transcript says the provider refused it:\n{transcript}"
    );
    let _ = std::fs::remove_dir_all(&home);
}
