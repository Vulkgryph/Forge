# Forge exec on Bastion

Mac-only work on `bastion-exec-tools`. No deployment or hardware access. In-OS integration is **HW-pending**.

## Execution and approval

The old shell paths assumed a host shell, a PATH and host process facilities. The “no subprocesses yet” comment was in Codex CLI discovery, which stays off because that CLI is absent. Both main and delegated Bastion `shell_exec` calls now reach the same foreground Tokio executor after the normal ToolRequest and matching-ID approval. Auto mode and allow-all cannot waive that approval. Denial prevents launch. Bastion skips the shell call's host Git worktree probe and disables custom script discovery because a manifest could classify executable code as a read.

The command must be an absolute path. Literal argv entries follow argv[0]. The environment starts empty and receives only explicit entries. The working directory defaults to the project root. Stdin receives EOF. No implicit shell, interpolation, PTY or background jobs. A shell must be named explicitly with its script in one argument. Tool requests are visible in the protocol and logs, so keep secrets out of all fields. Ring-3 isolation and filesystem permissions depend on Bastion.

The result contains the command, exit code and separate stdout/stderr sections. Concurrent drains retain 4,000 and 2,000 bytes respectively plus one truncation indicator byte per stream. The 1–300 second deadline (default 300) covers asynchronous waiting and both pipes after spawn. Timeout kills a live direct child and allows one second to reap. Cancellation drops the child with kill-on-drop. A descendant holding a pipe cannot prolong the deadline. Descendant termination is not guaranteed. Synchronous launch and kernel behavior still need hardware validation.

## Mac verification

- Native musl cross-build with `sh scripts/bastion/build.sh`, release `--no-default-features --features bastion`. The script's Tokio graph check passed. The runtime remains current_thread.
- Static x86-64 ELF at `target-bastion/x86_64-unknown-linux-musl/release/forge-agent`, 7,049,552 bytes, 9,727,664 below 16 MiB.
- SHA-256 `472407c9d4174851a08066ad4dbab6b7b61bd94da6d13e2b280922b1c5befe5a`.
- Cross-compiled the forge-agent unit test binary for x86_64-unknown-linux-musl with the same features. Ran filters `bastion_exec approval_decision_tests custom_tool_loads` in local linux/amd64 Alpine 3.20 with networking disabled and an outer 20-second watchdog. All 13 passed with a parent sentinel and again under `env -i`. The mock build checked literal metacharacters, cwd, explicit environment, no sentinel inheritance, both streams and exit 23. Other checks covered approval and denial, large output, timeout and PID disappearance, timer responsiveness, cancellation, inherited pipe writers, invalid options, bare names and missing paths.
- Default Mac build passed 12 targeted shell, approval, custom tool and header tests. Four web test runtime constructors now use a current-thread builder so the single-thread test binary compiles. forge-agent-proto passed 57 tests with one ignored. No wire changes. No separate forge_cmd client was exercised.

## Build loop and future hardware check

[Design note](docs/bastion_build_loop.md) maps file edits to approved calls for M8b-1 vg_x86_exec, the M8d linker and the generated executable. Optional bsh verbs require a verified noninteractive interface. Staging names, flags, object emission and runtime inputs are proposed.

1. When hardware work is authorized separately, restage the verified ELF and a known ring-3 `/forge_probe` with distinct output markers and exit 23.
2. Run Forge from `/` with empty environment and live headless input. Request `{"command":"/forge_probe","argv":["a b;*"],"env":{},"working_dir":"/","timeout_secs":5}` via shell_exec. Deny once and verify no launch. Repeat and approve the new tool ID. Check argv, both streams, status and continued protocol service.
3. Test high output, timeout, cancellation and reaping through P-A. Verify pipe readiness, child notifications and kill support. Then stage the confirmed toolchain and perform the edit, compile, link and run checks in the note.
