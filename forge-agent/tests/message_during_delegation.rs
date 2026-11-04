// SPDX-License-Identifier: Apache-2.0
//! A message sent while subagents are running goes to the parent, and only to
//! the parent.
//!
//! Reported from use: "the main agent and subagent both get the message". They
//! did. It was relayed to every running subagent *and* queued for the parent,
//! so a message aimed at the parent reached five subagents, each of which
//! spent its own context deciding whether it applied to them.
//!
//! The intent is that the parent gets it — it is the one that knows what each
//! subagent is for — answers there and then, and passes anything on itself
//! with `message_subagent` if it judges that useful.
//!
//! Unit tests cover the routing decision. They cannot cover this, because the
//! thing that was wrong was not the decision but where the message was *sent*
//! afterwards, across two processes. So this drives the real binary over its
//! headless JSON protocol, against a provider that holds the subagent in
//! flight, and asserts on what each side was actually asked.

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

/// The text the user sends while the delegation is outstanding.
const MID_FLIGHT: &str = "stop what you are doing, the loader is in src/boot.rs";

/// What the parent is told to delegate, which is also how a request is
/// recognised as the subagent's rather than the parent's.
const SUBAGENT_TASK: &str = "read every test file and report the slowest";

/// Tool-call rounds the subagent does before answering. Each is a turn
/// boundary; several, so one is certain to fall after the test's message.
const SUBAGENT_ROUNDS: usize = 6;


struct Provider {
    /// Every request, tagged with who it came from.
    requests: Mutex<Vec<(Who, Value)>>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Who {
    Parent,
    Subagent,
}

/// Which side a request came from.
///
/// The subagent is the one whose conversation contains the task it was
/// delegated; the parent's contains the user's own words. Reading the messages
/// rather than counting connections, because both sides reconnect freely.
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
    if text.contains(SUBAGENT_TASK) && !text.contains("do the thing") {
        Who::Subagent
    } else {
        Who::Parent
    }
}

fn start_provider() -> (Arc<Provider>, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Provider {
        requests: Mutex::new(Vec::new()),
    });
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
        let body = br#"{"data":[{"id":"fixture","context_length":200000}]}"#;
        return respond(&mut stream, body, "application/json");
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

    // The agent streams its ordinary turns and uses a plain completion for the
    // mid-delegation reply, so both shapes have to be served. Answering a
    // streaming request with a completion object fails as "stream ended before
    // completion", which reads like the agent's fault and is the harness's.
    let streaming = String::from_utf8_lossy(&raw).contains("\"stream\":true");

    match who {
        // First parent request: delegate, which is what puts a subagent in
        // flight.
        Who::Parent if seen_before == 0 => {
            let call = json!({
                "id": "call_1",
                "type": "function",
                "function": {
                    "name": "delegate_task",
                    "arguments": json!({
                        "agent_type": "explore",
                        "prompt": SUBAGENT_TASK
                    }).to_string()
                }
            });
            if streaming {
                begin_stream(&mut stream)?;
                // A tool call arrives as a delta carrying `tool_calls`, with
                // an index, which is how the client reassembles it.
                delta(
                    &mut stream,
                    &json!({ "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "delegate_task",
                            "arguments": json!({
                                "agent_type": "explore",
                                "prompt": SUBAGENT_TASK
                            }).to_string()
                        }
                    }] }),
                    None,
                )?;
                delta(&mut stream, &json!({}), Some("tool_calls"))?;
                return end_stream(&mut stream);
            }
            let body = json!({
                "id": "fixture",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "tool_calls": [call] },
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string();
            respond(&mut stream, body.as_bytes(), "application/json")
        }
        // Afterwards the parent answers in plain text — the reply it is now
        // able to make while the delegation is still outstanding.
        Who::Parent => {
            let said = "Understood — src/boot.rs it is.";
            if streaming {
                begin_stream(&mut stream)?;
                delta(&mut stream, &json!({ "content": said }), None)?;
                delta(&mut stream, &json!({}), Some("stop"))?;
                return end_stream(&mut stream);
            }
            let body = json!({
                "id": "fixture",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": said },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120 }
            })
            .to_string();
            respond(&mut stream, body.as_bytes(), "application/json")
        }
        // Rounds of tool calls, each one a turn boundary.
        //
        // A relayed message is drained at a boundary (`subagent.rs:236`), so
        // without one nothing delivered to the subagent could appear in what
        // it asks next — and the negative assertion below would pass whether
        // the message was delivered or dropped. The rounds also keep the
        // delegation outstanding, which is what the test needs; holding the
        // subagent inside this handler did that too, and guaranteed it never
        // reached a boundary.
        //
        // This only works because the response carries an `id`. ChatResponse
        // requires one, and without it the parse failed, the error matched
        // neither the refusal nor the size patterns, and the subagent broke
        // out of its loop reporting "completed after 0 turns" — which read as
        // a defect in the tool path and was this fixture.
        Who::Subagent if seen_before < SUBAGENT_ROUNDS => {
            thread::sleep(Duration::from_millis(150));
            let body = json!({
                "id": "fixture",
                "choices": [{ "index": 0, "message": { "role": "assistant", "tool_calls": [{
                    "id": format!("sub_call_{seen_before}"), "type": "function",
                    "function": { "name": "list_directory", "arguments": "{\"path\":\".\"}" }
                }] }, "finish_reason": "tool_calls" }]
            })
            .to_string();
            respond(&mut stream, body.as_bytes(), "application/json")
        }
        Who::Subagent => {
            let said = "the slowest is tests/big.rs";
            if streaming {
                begin_stream(&mut stream)?;
                delta(&mut stream, &json!({ "content": said }), None)?;
                delta(&mut stream, &json!({}), Some("stop"))?;
                return end_stream(&mut stream);
            }
            let body = json!({
                "id": "fixture",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": said },
                              "finish_reason": "stop" }]
            })
            .to_string();
            respond(&mut stream, body.as_bytes(), "application/json")
        }
    }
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

fn respond(stream: &mut TcpStream, body: &[u8], kind: &str) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

impl Provider {
    fn count(&self, who: Who) -> usize {
        self.requests.lock().unwrap().iter().filter(|(w, _)| *w == who).count()
    }

    /// Every message body either side was sent, as text.
    fn conversation(&self, who: Who) -> String {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(w, _)| *w == who)
            .map(|(_, body)| body.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

// ───────────────────────────────────────────────────── the agent, headless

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
                // Approve whatever is asked, which is what a client in auto
                // mode does. `delegate_task` asks even under
                // bypassPermissions, and an unapproved delegation never
                // starts — so without this the test waits for a subagent that
                // was never allowed to run.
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

fn fixture(name: &str, port: u16) -> PathBuf {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("mid-delegation").join(name);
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
             [agent]\n\
             permission_mode = \"bypassPermissions\"\n\
             thinking_mode = false\n"
        ),
    )
    .unwrap();
    home
}

/// Wait for a condition, so the test turns on what actually happened rather
/// than on a sleep that is too short on a loaded machine.
fn until(mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if ready() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

#[test]
fn a_message_sent_during_a_delegation_reaches_the_parent_and_not_the_subagent() {
    let (provider, port) = start_provider();
    let home = fixture("parent-only", port);
    let mut agent = Agent::start(&home);
    assert!(agent.wait_for_any(&["init"]).is_some(), "the agent never started");

    // The first turn delegates, which puts a subagent in flight.
    agent.send(json!({ "type": "send_message", "content": "do the thing" }));
    if !until(|| provider.count(Who::Subagent) >= 1) {
        panic!(
            "the subagent never called the provider, so nothing was delegated.\n\
             parent requests: {}\nagent said:\n{}",
            provider.count(Who::Parent),
            agent.transcript()
        );
    }

    // The subagent is now blocked inside the provider, so the delegation is
    // genuinely outstanding while this is sent.
    let parent_before = provider.count(Who::Parent);
    agent.send(json!({ "type": "send_message", "content": MID_FLIGHT }));

    // 1. The parent answers *now*, not after the batch. A new parent request
    //    while the subagent is still held is what proves it.
    assert!(
        until(|| provider.count(Who::Parent) > parent_before),
        "the parent never called the provider while the delegation was outstanding, \
         so the message waited for the batch — transcript:\n{}",
        agent.transcript()
    );

    // 2. The parent was asked about the user's message.
    let parent_saw = provider.conversation(Who::Parent);
    assert!(
        parent_saw.contains("src/boot.rs"),
        "the parent was never told: {parent_saw}"
    );

    // 5. And the subagent was not told. The reported fault.
    //
    //    Only meaningful once the subagent has passed a turn boundary after
    //    the message, because that is where a relay is drained — so that is
    //    waited for rather than assumed.
    let rounds_at_send = provider.count(Who::Subagent);
    assert!(
        until(|| provider.count(Who::Subagent) >= rounds_at_send + 2),
        "the subagent did not pass a turn boundary after the message (it made {} \
         request(s)), so this could not tell a delivered message from a dropped one",
        provider.count(Who::Subagent)
    );
    let subagent_saw = provider.conversation(Who::Subagent);
    assert!(
        !subagent_saw.contains("src/boot.rs"),
        "the subagent was sent a message meant for the parent"
    );

    // 6. And the parent's answer actually came back, rather than the request
    //    merely being made. These are not the same: the reply is a plain
    //    completion, and a fixture whose completion did not parse produced
    //    the request and no answer at all.
    assert!(
        agent.transcript().contains("Understood"),
        "the parent never answered while the delegation was outstanding:\n{}",
        agent.transcript()
    );

    let _ = agent.wait_for_any(&["done", "error", "cancelled"]);
    agent.stop();
    let _ = std::fs::remove_dir_all(&home);
}

/// `@name` is the user overriding the parent's judgement: it goes to the one
/// named, and is not added to the parent's own conversation.
///
/// What this establishes is the routing, through the real binary: the agent
/// reports sending it to that subagent and to nothing else. What it
/// deliberately does not claim is that the subagent *read* it — a relayed
/// message is drained at the subagent's next turn boundary
/// (`subagent.rs:236`), so a subagent that answers in one turn has no later
/// boundary to drain at, and this fixture cannot reliably give it one. That
/// gap is real and is not this test's to hide: the unit tests cover which
/// subagent an address resolves to, and `drain_relayed_messages` has its own
/// tests for what a subagent does with what arrives.
#[test]
fn an_addressed_message_goes_to_that_subagent_and_not_to_the_parent() {
    let (provider, port) = start_provider();
    let home = fixture("addressed", port);
    let mut agent = Agent::start(&home);
    assert!(agent.wait_for_any(&["init"]).is_some(), "the agent never started");

    agent.send(json!({ "type": "send_message", "content": "do the thing" }));
    assert!(until(|| provider.count(Who::Subagent) >= 1), "nothing was delegated");

    let parent_before = provider.count(Who::Parent);
    agent.send(json!({
        "type": "send_message",
        "content": "@explore look at src/boot.rs instead"
    }));

    // The agent says where it sent it, which is the routing decision made
    // visible. `sub_0` is the first subagent of the batch.
    let routed = until(|| agent.transcript().contains("Sent to sub_0"));

    // Counted while the delegation is still outstanding. After it finishes
    // the parent asks again to carry on its own turn, which has nothing to do
    // with this message — comparing across that point would pass for the
    // wrong reason.
    thread::sleep(Duration::from_millis(400));
    let parent_during = provider.count(Who::Parent);
    let transcript = agent.transcript();

    let _ = agent.wait_for_any(&["done", "error", "cancelled"]);
    agent.stop();
    let _ = std::fs::remove_dir_all(&home);

    assert!(
        routed,
        "@explore was not routed to the exploring subagent — transcript:\n{transcript}"
    );
    // An addressed message does not also provoke a parent reply turn, the way
    // an unaddressed one does. That is the difference between the two paths.
    assert_eq!(
        parent_during, parent_before,
        "the parent was asked again while the delegation was outstanding, so an \
         addressed message reached it too — transcript:\n{transcript}"
    );
}
