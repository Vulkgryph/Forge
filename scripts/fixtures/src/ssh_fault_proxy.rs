//! Local test-only SSH relay. A marker file interrupts only this relay's
//! sockets.
//!
//! Also serves the mock model endpoint the relayed agent talks to, on :22284.
//!
//! Two listeners, one process, because the thing under test is an SSH session
//! dropping *while* a model turn is in flight — and a fixture that cannot do
//! both at once cannot produce that.
//!
//!   :22283  accepts, dials 127.0.0.1:22282 (a disposable sshd), and copies
//!           both ways. Creating the marker file shuts down every socket this
//!           relay owns and refuses new connections for two seconds, which is
//!           what a dropped link looks like from inside the client.
//!   :22284  an OpenAI-compatible endpoint that truncates its first response
//!           and recovers afterwards.
//!
//! Only this relay's sockets: the point of a relay rather than firewall rules
//! is that nothing else on the machine is disturbed, which matters when the
//! machine is someone's workstation with real SSH sessions open.
//!
//! Driven by `forge-ide`'s `ssh::failure_tests::live_ssh_failure_roundtrip`,
//! which is `#[ignore]`d because it needs this process, a disposable account
//! and a loopback sshd. See FAILURE-TESTING.md.
//!
//! Was Python. The provider fault matrix it used to import was ported to Rust
//! in 955e562 and this is the last of that family to follow.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RELAY_PORT: u16 = 22283;
const UPSTREAM_PORT: u16 = 22282;
const PROVIDER_PORT: u16 = 22284;

/// Sockets this relay owns, so an injected fault touches nothing else.
type Live = Arc<Mutex<Vec<TcpStream>>>;

fn main() {
    let mut marker: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--marker" => marker = args.next(),
            other => {
                eprintln!("unknown argument: {other}");
                eprintln!("usage: ssh-fault-proxy --marker <path>");
                std::process::exit(2);
            }
        }
    }
    let Some(marker) = marker else {
        eprintln!("usage: ssh-fault-proxy --marker <path>");
        std::process::exit(2);
    };

    let live: Live = Arc::new(Mutex::new(Vec::new()));
    // Milliseconds since start, rather than an Instant, so the watcher thread
    // and the accept loop can share it without a lock.
    let started = Instant::now();
    let pause_until_ms = Arc::new(AtomicU64::new(0));

    start_provider();
    start_marker_watch(marker, Arc::clone(&live), Arc::clone(&pause_until_ms), started);

    let listener = match TcpListener::bind(("127.0.0.1", RELAY_PORT)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot bind 127.0.0.1:{RELAY_PORT}: {e}");
            std::process::exit(1);
        }
    };
    println!(
        "SSH relay 127.0.0.1:{RELAY_PORT} -> :{UPSTREAM_PORT}; model fixture :{PROVIDER_PORT}"
    );
    let _ = std::io::stdout().flush();

    for client in listener.incoming() {
        let Ok(client) = client else { continue };
        let now = started.elapsed().as_millis() as u64;
        if now < pause_until_ms.load(Ordering::Relaxed) {
            // Inside the injected outage: refuse rather than relay, which is
            // what a client sees while the link is down.
            drop(client);
            continue;
        }
        // The relay outlives its upstream. sshd on :22282 not being there is
        // the ordinary case at startup and between runs, and an unhandled
        // refusal used to take the whole process down — including the model
        // fixture, which has nothing to do with ssh.
        let upstream = match TcpStream::connect(("127.0.0.1", UPSTREAM_PORT)) {
            Ok(s) => s,
            Err(e) => {
                println!("upstream :{UPSTREAM_PORT} refused ({e}); dropping this connection");
                let _ = std::io::stdout().flush();
                continue;
            }
        };
        let Ok(client_copy) = client.try_clone() else { continue };
        let Ok(upstream_copy) = upstream.try_clone() else { continue };
        if let Ok(mut held) = live.lock() {
            if let (Ok(a), Ok(b)) = (client.try_clone(), upstream.try_clone()) {
                held.push(a);
                held.push(b);
            }
        }
        spawn_copy(client, upstream_copy, Arc::clone(&live));
        spawn_copy(upstream, client_copy, Arc::clone(&live));
    }
}

/// Copy one direction until it ends, then close both halves.
fn spawn_copy(mut source: TcpStream, mut destination: TcpStream, live: Live) {
    std::thread::spawn(move || {
        let mut buffer = vec![0u8; 65536];
        loop {
            match source.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if destination.write_all(&buffer[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        for sock in [&source, &destination] {
            let _ = sock.shutdown(Shutdown::Both);
        }
        if let Ok(mut held) = live.lock() {
            // Drop the entries for these two, matched by peer address: a
            // closed socket left in the list would be shut down again on the
            // next injection, which is harmless but hides what is really open.
            let gone: Vec<Option<std::net::SocketAddr>> =
                vec![source.peer_addr().ok(), destination.peer_addr().ok()];
            held.retain(|s| !gone.contains(&s.peer_addr().ok()));
        }
    });
}

/// Watch for the marker file; when it appears, drop every live socket.
fn start_marker_watch(marker: String, live: Live, pause_until_ms: Arc<AtomicU64>, started: Instant) {
    std::thread::spawn(move || {
        let path = std::path::PathBuf::from(marker);
        loop {
            if path.exists() {
                let _ = std::fs::remove_file(&path);
                let now = started.elapsed().as_millis() as u64;
                pause_until_ms.store(now + 2_000, Ordering::Relaxed);
                if let Ok(held) = live.lock() {
                    for sock in held.iter() {
                        let _ = sock.shutdown(Shutdown::Both);
                    }
                }
                println!("Injected SSH disconnect");
                let _ = std::io::stdout().flush();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// An OpenAI-compatible endpoint that truncates its first response.
///
/// Only what this fixture needs: `output_limit` on the first request and `ok`
/// after, over the OpenAI streaming protocol. The Rust harness at
/// `forge-agent/tests/resilience.rs` covers the other modes and protocols.
fn start_provider() {
    let requests = Arc::new(Mutex::new(0usize));
    std::thread::spawn(move || {
        let listener = match TcpListener::bind(("127.0.0.1", PROVIDER_PORT)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("cannot bind the model fixture on :{PROVIDER_PORT}: {e}");
                return;
            }
        };
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let requests = Arc::clone(&requests);
            std::thread::spawn(move || serve(stream, requests));
        }
    });
}

fn serve(mut stream: TcpStream, requests: Arc<Mutex<usize>>) {
    let Some((method, path, headers, body_start)) = read_head(&mut stream) else { return };

    if method == "GET" {
        if path == "/reset" {
            // Clears the recorded requests. It deliberately does not reset the
            // mode, which stays pinned to output_limit for this process's
            // lifetime — the first request after a reset truncates again.
            if let Ok(mut n) = requests.lock() {
                *n = 0;
            }
        }
        let body = br#"{"data":[{"id":"failure-fixture","context_length":131072}]}"#;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
        return;
    }

    if method != "POST" {
        let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
        return;
    }

    // Read the rest of the body so the client is not left writing into a full
    // buffer while this end has already moved on.
    let declared = headers
        .get("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = body_start;
    while body.len() < declared {
        let mut chunk = vec![0u8; declared - body.len()];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }

    let truncate = {
        let mut n = requests.lock().map(|mut g| {
            *g += 1;
            *g
        });
        matches!(n.as_mut(), Ok(1))
    };

    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }

    let content = if truncate { "PARTIAL-FIXTURE" } else { "RECOVERED" };
    let finish = if truncate { "length" } else { "stop" };
    let first = format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{content}\"}},\
         \"finish_reason\":null}}]}}\n\n"
    );
    let second = format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{finish}\"}}]}}\n\n"
    );
    // A client that has already hung up is the ordinary case here: the fault
    // being injected is the link dropping mid-response.
    for frame in [first.as_str(), second.as_str(), "data: [DONE]\n\n"] {
        if stream.write_all(frame.as_bytes()).is_err() {
            return;
        }
        let _ = stream.flush();
    }
}

/// Request line and headers, plus whatever of the body arrived with them.
fn read_head(stream: &mut TcpStream) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    // Byte at a time to stop exactly at the header terminator; these requests
    // are small and this fixture is not a web server.
    loop {
        match stream.read(&mut byte) {
            Ok(0) | Err(_) => return None,
            Ok(_) => buffer.push(byte[0]),
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
        if buffer.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buffer).into_owned();
    let mut lines = text.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_lowercase(), value.trim().to_string());
        }
    }
    Some((method, path, headers, Vec::new()))
}
