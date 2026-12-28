# Inc-1 report — forge-agent single-thread static-musl (`bastion` feature)

Branch `bastion-singlethread` (off forge-mono `4681aeb`). Mac-side only; no hardware, no ssh, no live API.

## Result

| | |
|---|---|
| Binary | `target-bastion/x86_64-unknown-linux-musl/release/forge-agent` |
| Format | ELF64 x86-64, `EXEC` (non-PIE), statically linked, stripped, no dynamic section |
| Size | **7,057,744 bytes (6.73 MiB)** vs EXEC_ELF_CAP 16,777,216 — 9.7 MB spare |
| sha256 | `698239d5ca352bf914d41cc26c0feab6ef5694969f660525d41346a72d9140fe` |
| Threads | **1** (idle, mid-call, mid-retry), in Linux/amd64 and on the macOS host. Control (upstream multi-thread build): **21** |
| Mock smoke | **PASS** on the musl artifact (Docker linux/amd64, `--network none`) and on the host bastion build |
| Upstream | default-feature build and tests unchanged: `RUSTFLAGS=-D warnings cargo test -p forge-agent -p forge-agent-proto -p forge-search -p forge-tui-rs`, all pass |

No size trimming needed. If it's ever needed: `opt-level = "z"` + `panic = "abort"` for this profile, or
compiling the forge-search crawler out under `bastion`, since that tool is refused there anyway.

## Build command

```sh
scripts/bastion/build.sh
```

which is exactly:

```sh
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-musl-gcc \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C relocation-model=static -C target-feature=+crt-static -C link-arg=-no-pie" \
CC_x86_64_unknown_linux_musl=x86_64-linux-musl-gcc AR_x86_64_unknown_linux_musl=x86_64-linux-musl-ar \
cargo build -p forge-agent --release --target x86_64-unknown-linux-musl \
    --no-default-features --features bastion --target-dir target-bastion
```

The script then asserts `rt-multi-thread` is absent from the bastion dependency graph
(`cargo tree -e features -i tokio`), and that the binary is under the cap. That check fails on the default
graph, so it can tell the two apart. The toolchain was already on this Mac: rustup target
`x86_64-unknown-linux-musl`, and the Homebrew `x86_64-linux-musl-gcc`. The rustflags match the 2026-12-21 build.

**`--no-default-features` is required for the staged binary.** Cargo features only add, so `bastion` cannot
remove a tokio feature. `rt-multi-thread` therefore moved out of the hard tokio feature list into a default
feature, `multi-thread`. `cargo build -p forge-agent --features bastion` (defaults kept) still builds and
still runs the current_thread runtime, but it links the unused multi-thread scheduler. Don't stage that one.

## What was ported (from `forge-bastion.patch`, by hand)

- **Cargo.toml**: tokio `rt-multi-thread` → `rt`. New features: `default = ["multi-thread"]`,
  `multi-thread = ["tokio/rt-multi-thread"]`, `bastion = []`.
- **main.rs**: under `bastion`, `#[tokio::main(flavor = "current_thread")]`. The big top-level future is
  `Box::pin`ned because a Bastion process gets a 2 MiB stack. A panic hook writes `bastion: panic <file:line>
  <msg>` to fd 2. The build always runs headless, since the launcher may exec with no argv. There is an
  optional `--input-file`. `http_client_builder()` / `http_client()` now build every non-test reqwest client
  (main, core, client, auth, web, search).
- **src/bastion_io.rs** (new), the thread-free stdio/DNS scaffold:
  - `stdin()` reads **fd 0** directly. At first read it sets `O_NONBLOCK` (fcntl). On `EAGAIN` it arms a
    10 ms tokio timer and returns `Pending`, so the runtime keeps serving the agent, then reads again.
    `EINTR` is retried. This changed from the old patch, which read only a `forge.in` file. Inc-2 needs the
    real fd 0. The file mode is still there behind `--input-file`, with its one-shot auto-quit after
    `done`/`turn_discarded`.
  - `stdout()` calls `write(1)` directly and retries `EAGAIN` the same way. **fd 1 carries only
    `AgentMessage` JSON.** The old patch's compact beacon trace and SSE event-letter markers went to fd 1,
    which would corrupt the Inc-2 channel. They were dropped, and `mark()` now writes to fd 2.
  - `InlineResolver` resolves with std `ToSocketAddrs` (musl reads /etc/hosts) inline. reqwest's default
    resolver uses the blocking pool. `pool_max_idle_per_host(0)` keeps one connection at a time.
- **Network probes off under `bastion`**, as in the old patch: `fetch_context_length` returns None (it would
  race the turn on a second connection), the GitHub version probe is skipped, the `codex` CLI model probe is
  skipped, and a 401 never triggers an OAuth refresh-token rotation in-OS (that would invalidate the host
  copies).
- **Blocking-pool tools** (new; the old tree didn't have them): `search_documents` runs inline.
  `web_search` and `search_papers` are **refused** with an error, because they `block_on` the runtime from a
  blocking thread, which a single thread cannot do.
- The login code-paste path (`auth.rs`) reads through `bastion_io::stdin()` too.

**Not ported, on purpose:** the BastionFS workarounds that hard-coded `generate_session_id()` to
`20261221_043544_7d7` and pointed `chatgpt_auth_path()` at a stale session's `meta.json`. Both worked
around a full 64-entry root directory with no delete. They're specific to one disk state, and a hard-coded
session id means every run overwrites the last one. See "for the lead" below.

## Mock protocol smoke

`scripts/bastion/smoke.sh <binary> [max-threads]`. It uses a temp `HOME` and `FORGE_CONFIG_FILE`, so it
never reads real config or tokens. The endpoint is `http://127.0.0.1:9/v1`, where nothing listens. The
script holds stdin open on a fifo and asserts:

1. the first stdout line is `init`;
2. the agent survives 1 s of open, empty stdin (cooperative wait, no exit, no spin);
3. after `send_message`, the failed connect comes back as an `api_retry` event (`Network error: error
   sending request …`), not a hang;
4. a `cancel_run` sent **mid-backoff** gets `cancelled` + `turn_discarded`, so stdin is still read while
   a model call is in flight on the one thread;
5. `quit` with stdin **still open** exits 0 within 60 s;
6. thread count ≤ 1 when sampled idle, mid-call and mid-retry (`/proc/<pid>/task`, or `ps -M` on macOS).

Musl artifact in Linux/amd64 (`docker run --platform linux/amd64 --network none … vgrepro-amd64`):

```
threads: idle=1 during-call=1 during-retry=1 (max allowed 1)
  {"type":"init",...,"model_id":"mock-model",...,"agent_version":"0.7.0"}
  {"type":"usage_update",...}
  {"type":"error","message":"Failed to initialize a git repository for this project: Failed to run git init: N…
  {"type":"thinking"}
  {"type":"api_retry","attempt":1,"max_attempts":10,"delay_secs":1,"error":"Network error: error sending reque…
  {"type":"cancelled"}
  {"type":"turn_discarded"}
exit code: 0
PASS
```

(That image has no `git`, so the agent's automatic `git init` subprocess failed. It surfaced as an `error`
event and the turn went on. That is roughly what to expect in-OS, where spawning isn't implemented.)

Control, the musl build with default features, same harness: `threads: idle=21 during-call=21
during-retry=21` → FAIL. That is what shows the thread check means something.

The control also **never exits after `quit` while stdin stays open**. tokio's runtime shutdown waits for
the blocking-pool thread stuck in `read(0)`. This is upstream behaviour that predates this branch, and it
only goes away when the parent closes the pipe. It is not fixed here. The bastion build doesn't have it.

`cargo test` is not run under `--no-default-features`: some existing web.rs tests build a multi-thread
`Runtime::new()`. The bastion configuration is covered by the warnings-denied build plus this smoke.

## For the lead (on hardware)

1. **Stage** `target-bastion/x86_64-unknown-linux-musl/release/forge-agent` (sha256 above) in BastionFS.
2. **Config + creds**: `$HOME/.config/forge/config.toml` (or `FORGE_CONFIG_FILE`), with the endpoint. For
   ChatGPT Codex, tokens go at `$HOME/.config/forge/chatgpt_auth.json`. This is the upstream path, because
   the old slot-reuse hack was not carried over. Make sure that file can be created on the current disk. If
   the 64-entry root directory is still full with no delete, either free a slot or put back a path override
   for that one file.
3. **Session files**: each run creates `.forge/sessions/<YYYYMMDD_HHMMSS_xxx>/` (meta.json +
   conversation.jsonl) under the project root. That's new entries every run, which is the other thing the
   old hack avoided.
4. **Compat-layer calls the stdio shim depends on**: `fcntl(0, F_GETFL/F_SETFL, O_NONBLOCK)`, `read(0)`
   returning `-EAGAIN` when the input ring is empty (not blocking, not 0), `write(1)` (EAGAIN retried), and
   `epoll_wait` with a timeout, which drives the tokio timer. This answers the plan's open question: the
   shim **yields cooperatively** and re-polls every 10 ms. It never busy-waits. If `F_SETFL` is refused it
   prints `bastion: stdin: O_NONBLOCK refused; reads will block the runtime` on fd 2 and falls back to
   blocking reads. Then a quiet stdin would stall a turn in progress, so that line is worth watching for.
5. **Gate run**: `forge-agent --headless` (argv optional), `{"type":"send_message","content":"…"}` on fd 0,
   and the `init` → … → `done` stream on fd 1. For a scripted run without the Inc-2 channel,
   `--input-file <path>` gives the 12-21 behaviour back, and it quits once the turn ends.
6. Expect `error` events for the auto `git init` and for any shell/patch tool, since spawning isn't
   implemented. `web_search` and `search_papers` are refused by design.
