// SPDX-License-Identifier: Apache-2.0
//! `bastion` feature: thread-free stdio and DNS, for running forge-agent as one
//! Bastion OS compat process before the kernel has threads (no clone
//! CLONE_THREAD, no futex).
//!
//! tokio's `io::stdin()` / `io::stdout()` and reqwest's default getaddrinfo
//! resolver all go through the blocking pool, which spawns an OS thread on
//! first use. On Bastion that is the first wall. These do the same work on the
//! one current_thread runtime thread instead:
//!
//! * [`stdin`] reads fd 0 non-blocking. `EAGAIN` means "nothing yet": the read
//!   arms a short timer and returns `Pending`, so the runtime keeps serving the
//!   agent while the parent is quiet, and polls the fd again when the timer
//!   fires. A timer rather than registering fd 0 with the reactor, because
//!   whether the compat layer's epoll accepts a pipe is not known yet and a
//!   timer does not ask. With `--input-file`, the input is served from a file
//!   instead (the 2026-12-21 scripted proof), and once it is spent the read
//!   stays `Pending` rather than reporting EOF, so the turn is not cut short.
//! * [`stdout`] writes fd 1 directly, retrying `EAGAIN` the same way. fd 1
//!   carries the `AgentMessage` stream and nothing else.
//! * [`InlineResolver`] resolves with std `ToSocketAddrs` (musl: /etc/hosts)
//!   inline instead of on the blocking pool.
//! * [`mark`] writes a phase marker to fd 2, so a run that dies before its
//!   first JSON event still says how far it got.
use std::future::Future;
use std::io::Write;
use std::net::ToSocketAddrs;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// How long a read or write that got `EAGAIN` waits before trying again.
/// Short enough that a keystroke-sized message is not noticeably late, long
/// enough that an idle agent is not spinning.
const RETRY: Duration = Duration::from_millis(10);

/// Set once a `--input-file` script has been read to the end.
pub static INPUT_EXHAUSTED: AtomicBool = AtomicBool::new(false);
static INPUT_FILE: OnceLock<Option<String>> = OnceLock::new();

pub fn set_input_file(path: Option<String>) {
    let _ = INPUT_FILE.set(path);
}

/// Whether input comes from a script file rather than fd 0.
pub fn scripted() -> bool {
    matches!(INPUT_FILE.get(), Some(Some(_)))
}

enum Source {
    Fd { nonblocking: bool },
    Script { data: Vec<u8>, pos: usize },
}

pub struct Stdin {
    source: Option<Source>,
    retry: Option<Pin<Box<tokio::time::Sleep>>>,
}

pub fn stdin() -> Stdin {
    Stdin { source: None, retry: None }
}

/// Put `fd` in non-blocking mode. Returns whether it took: if the compat
/// layer refuses, the caller falls back to blocking reads and says so.
fn set_nonblocking(fd: i32) -> bool {
    // SAFETY: fcntl on a descriptor this process owns; no memory is passed.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

impl AsyncRead for Stdin {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let source = this.source.get_or_insert_with(|| match INPUT_FILE.get() {
            Some(Some(path)) => Source::Script {
                data: std::fs::read(path).unwrap_or_else(|e| {
                    mark(&format!("input-file {path}: {e}"));
                    Vec::new()
                }),
                pos: 0,
            },
            _ => {
                let nonblocking = set_nonblocking(0);
                if !nonblocking {
                    mark("stdin: O_NONBLOCK refused; reads will block the runtime");
                }
                Source::Fd { nonblocking }
            }
        });

        match source {
            Source::Script { data, pos } => {
                if *pos >= data.len() {
                    INPUT_EXHAUSTED.store(true, Ordering::SeqCst);
                    return Poll::Pending; // never EOF: the event loop decides when to quit
                }
                let n = buf.remaining().min(data.len() - *pos);
                buf.put_slice(&data[*pos..*pos + n]);
                *pos += n;
                Poll::Ready(Ok(()))
            }
            Source::Fd { nonblocking } => loop {
                if let Some(sleep) = this.retry.as_mut() {
                    if sleep.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    this.retry = None;
                }
                let dst = buf.initialize_unfilled();
                // SAFETY: `dst` is an initialised, writable slice of len bytes.
                let n = unsafe { libc::read(0, dst.as_mut_ptr().cast(), dst.len()) };
                if n >= 0 {
                    buf.advance(n as usize);
                    return Poll::Ready(Ok(()));
                }
                let err = std::io::Error::last_os_error();
                match err.kind() {
                    std::io::ErrorKind::Interrupted => continue,
                    // Nothing yet: arm the timer; the loop top polls it, which
                    // registers the waker, and reads again once it fires.
                    std::io::ErrorKind::WouldBlock if *nonblocking => {
                        this.retry = Some(Box::pin(tokio::time::sleep(RETRY)));
                    }
                    _ => return Poll::Ready(Err(err)),
                }
            },
        }
    }
}

pub struct Stdout {
    retry: Option<Pin<Box<tokio::time::Sleep>>>,
}

pub fn stdout() -> Stdout {
    Stdout { retry: None }
}

impl AsyncWrite for Stdout {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        loop {
            if let Some(sleep) = this.retry.as_mut() {
                if sleep.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                this.retry = None;
            }
            // SAFETY: `buf` is a valid readable slice of buf.len() bytes.
            let n = unsafe { libc::write(1, buf.as_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Poll::Ready(Ok(n as usize));
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => {
                    this.retry = Some(Box::pin(tokio::time::sleep(RETRY)));
                }
                _ => return Poll::Ready(Err(err)),
            }
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        // Unbuffered: every write already went to fd 1.
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// reqwest DNS resolver that resolves inline (musl getaddrinfo → /etc/hosts)
/// instead of on the blocking pool. Blocks the runtime thread for the lookup;
/// fine for a hosts-file read.
pub struct InlineResolver;

impl reqwest::dns::Resolve for InlineResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let res = (name.as_str(), 0u16)
            .to_socket_addrs()
            .map(|it| Box::new(it.collect::<Vec<_>>().into_iter()) as reqwest::dns::Addrs)
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>);
        Box::pin(async move { res })
    }
}

/// How long a TCP (and TLS) connect may take before the request fails.
///
/// Without one, a connect into a network that drops the SYN waits on the OS,
/// and the turn waits with it. Fifteen seconds is several round trips to any
/// real endpoint, and a failed connect is retried by the agent's backoff, so a
/// slow-but-working link costs a retry rather than a failure. It does not
/// cover DNS: [`InlineResolver`] resolves synchronously and is not cancellable.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a model request may go without delivering a byte — waiting for
/// the response head, or between reads of the stream — before it is given up.
///
/// Per read, not per request: a stream that keeps delivering is never cut,
/// however long it runs. The figure has to clear the longest silence a
/// healthy stream has. The Responses endpoint this build talks to sends
/// nothing while the model reasons when no reasoning summary is requested, and
/// none is, so a long think is a silent stream. Codex CLI allows five minutes
/// for the same silence; two is still well past any normal gap, and short
/// enough that a dead connection is noticed while the user is still there.
///
/// `FORGE_STREAM_IDLE_SECS` overrides it (0 disables). Bastion runs with an
/// empty environment, so in-OS this constant is what applies; the override is
/// for host tests, which cannot wait two minutes per case.
pub const STREAM_IDLE_LIMIT: Duration = Duration::from_secs(120);

pub fn stream_idle_limit() -> Option<Duration> {
    match std::env::var("FORGE_STREAM_IDLE_SECS").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs)),
        None => Some(STREAM_IDLE_LIMIT),
    }
}

pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .dns_resolver(std::sync::Arc::new(InlineResolver))
        .connect_timeout(CONNECT_TIMEOUT)
        // One TCP connection at a time: the in-OS network backend is
        // single-connection.
        .pool_max_idle_per_host(0)
}

/// Phase marker on fd 2. Never fd 1, which is the protocol stream.
pub fn mark(m: &str) {
    let mut e = std::io::stderr();
    let _ = e.write_all(b"bastion: ");
    let _ = e.write_all(m.as_bytes());
    let _ = e.write_all(b"\n");
}
