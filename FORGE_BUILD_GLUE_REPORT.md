# Forge build glue for Bastion

Mac-only verification on `bastion-build-glue`. No deployment, hardware access or push. Real in-OS integration is **HW-pending**.

## What ships

After file edits, the Bastion main agent can call `build` with `{"source":"/hello.vg","object":"/hello-1.o","image":"/hello-1","run":true}`. Run defaults off. The [workflow and example config](docs/bastion_build_loop.md) use `[toolchain.compile]`, `[toolchain.link]` and optional `[toolchain.run]` in the existing cwd `config.toml`. Each takes an absolute `program`, literal `argv` template, `env`, `working_dir`, `timeout_secs` and optional `stdout_contains`. Whole arguments expand once from `{source}`, `{object}` and `{image}`. Run can use `{image}` directly as its program or pass it to a configured driver.

The adapter validates requested paths and templates before requesting execution. A missing program setting fails immediately. A missing binary fails at spawn. Each stage must exit zero and meet its stdout contract. Compile and link must produce fresh nonempty regular files. Forge checks metadata before and after each producing stage. The checks assume no concurrent writers and cannot prove object compatibility. The agent receives stage status and separate bounded diagnostics in order. Decisions use the child status directly, so output cannot forge success.

## Execution and approval

- Each stage enters the existing main-agent `shell_exec` request, matching-ID approval, cancellation and progress path with a fresh ID. Auto and allow-all cannot skip a stage. Plan mode or disabling build or shell_exec prevents execution. No delegated build entry point or protocol change.
- Explicit executable and argv vector, cleared environment plus configured entries only, explicit cwd, stdin EOF. Defaults are empty env, cwd `/` and 120 seconds. No implicit shell, PATH search or background work. Keep credentials out of requests and tool output.
- Retain the first 4,000 stdout and 2,000 stderr bytes per stage with truncation notices. Invalid UTF-8 is decoded lossily. Drain both pipes concurrently. The 1–300 second deadline covers waiting and draining after spawn. Timeout kills a live direct child with one second for reaping. Cancellation drops the kill-on-drop child. Synchronous spawn and descendant cleanup remain OS-dependent.
- Any denial, interruption, launch error, timeout, signal, nonzero exit or failed output contract stops the sequence. Retry with fresh paths after inspection.

## Mac verification

- `sh scripts/bastion/build.sh` passed including the Tokio feature graph check. The Bastion runtime remains `current_thread`. Static stripped x86-64 musl ELF at `target-bastion/x86_64-unknown-linux-musl/release/forge-agent` weighs **7,139,664 bytes**, 9,637,552 below 16 MiB.
- SHA-256 `cfee11c7ac2c9d1712b9a05fb96c3dfe756b23c88ad6e4e15213405c92621a25`.
- Cross-built the forge-agent unit binary with the script's cross environment, target and Bastion-only features. Ran filters `bastion_exec ::build:: approval_decision_tests custom_tool_loads --test-threads=1` in local linux/amd64 Alpine 3.20, networking off, 30-second outer watchdog. **18 passed with a parent sentinel and 18 passed under env -i**.
- Mock compiler, linker and bsh scripts checked order, literal paths containing spaces and metacharacters, cwd, explicit env, absence of the sentinel, object and image contents, both streams and distinct mandatory approvals with trust flags enabled. Compile exit 23 preserved `bad.vg:3: unexpected *` despite a fake success line on stdout. No later request occurred. Covered link exit 7, denied link, omitted run, missing artifact, stale destination, wrong marker, disabled shell, unconfigured path, 100,000-byte noisy streams, timeout and direct image argument expansion. Existing tests covered cancellation, reaping and missing executables.
- Default Mac forge-agent passed 13 targeted shell, approval, custom-tool and deferred-action tests. forge-agent-proto passed 57 with one ignored. These are targeted agent tests, without a live model or hardware.

## HW-pending checklist for a separately authorized session

1. Stage the verified ELF, ring-3 probe, M8b-1 vg_x86_exec, M8d linker, runtime inputs and bsh. Confirm absolute paths, object emission, linker layout, permissions, executable format and literal noninteractive argv. Configure the verified templates before launch.
2. Launch from BastionFS root with empty environment and live headless approval I/O. Follow the [probe procedure](docs/bastion_build_loop.md#hw-validation-deferred) to deny then approve a fresh ID. Verify P-A spawn, literal argv, pipes, both streams, exit 23, timeouts, cancellation, reaping and metadata support.
3. Write a tiny known-good print program to `/hello.vg`, edit its marker to `forge-hello-v2` and read it back. Request the build above. Approve compile, link and run individually. Expect fresh `/hello-1.o`, then loadable `/hello-1`, then the edited marker on stdout, each with exit zero. Repeat with verified bsh arguments and fresh paths if supported.
4. Force a syntax error and verify diagnostics with no link or run request. Fix it and rebuild with unused output paths. Record any OS or toolchain gaps.
