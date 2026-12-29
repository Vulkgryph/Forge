# Building a .vg program inside Bastion

This is a proposed workflow for Forge. The Mac tests cover the executor. The compiler, linker, shell and P-A integration remain HW-pending. No toolchain adapters ship in this change.

## Program contracts to establish

Use the BastionFS root as the first workspace. Reserve the following names during a future staging session. These paths and argument conventions are proposals. This repository does not establish the toolchain's actual CLI.

| Forge action | Proposed in-OS target | Required result |
| --- | --- | --- |
| `write_file` then `read_file` or `edit_file` | `/hello.vg` | A minimal known-good M8b-1 source, then a change to its printed marker |
| `shell_exec` compile | `/vg_x86_exec` with `["/hello.vg","-o","/hello.o"]` | The M8b-1 compiler emits an object the M8d linker accepts |
| `shell_exec` link | `/vg_link` with `["/hello.o","-o","/hello"]` | The M8d linker writes a loadable executable |
| `shell_exec` run | `/hello` with `[]` | The changed marker on stdout and exit code zero |
| Optional `shell_exec` for a shell verb | `/bsh` with `["-c","echo forge-probe"]` if supported | One fixed script argument and a noninteractive exit |

For example, the proposed compile request is

```json
{"command":"/vg_x86_exec","argv":["/hello.vg","-o","/hello.o"],"working_dir":"/","env":{},"timeout_secs":120}
```

Each invocation requires its own approval. Forge supplies argv[0] from the absolute program path. Use absolute artifact names and an empty environment throughout. Never interpolate filenames or source into shell text. Prefer direct program calls. If a compiler or linker exists only as an internal verb, establish a noninteractive bsh entry point with separate arguments or stage a ring-3 driver before using it. Confirm whether M8b-1 supports object emission or only compile-and-run. Verify the object format, relocations, entry point, runtime objects, library paths, file permissions and loader limits with M8d.

Stop on a denial, timeout, tool error or nonzero exit. Inspect the diagnostics, edit and retry from the failed stage. Use fresh output names per attempt to avoid running stale artifacts. A truncated diagnostic may require a narrower build. A successful tool event alone does not establish a successful build. Check the exit code and final marker.

## HW validation, deferred

1. In a separately authorized hardware session, restage the verified musl ELF as the launcher's Forge program. Stage a known ring-3 probe at `/forge_probe` that accepts one literal argument, writes distinct stdout and stderr markers and exits 23. Stage the compiler, linker, any runtime inputs and bsh at confirmed absolute paths. Grant only the workspace and execution capabilities needed.
2. Run Forge with empty environment, cwd `/` and live bidirectional headless I/O. A one-shot input file cannot answer a newly issued approval request. Ask for `shell_exec` with `{"command":"/forge_probe","argv":["a b;*"],"env":{},"working_dir":"/","timeout_secs":5}`. Verify `needs_approval`, deny the first ID and confirm no spawn. Repeat and approve only the new ID. Check the literal argument, both streams, exit 23 and continued protocol traffic.
3. Verify P-A supports the actual musl launch path including fork/clone or spawn, execve, cwd changes, pipe/pipe2, dup2, close-on-exec and waitpid/wait4. Check nonblocking fcntl, readiness notifications, SIGCHLD or pidfd support, timers and SIGKILL. Exercise a noisy child, a hung child, cancellation and repeated launches. Check for zombies, leaked descriptors and missing EOF. The timeout covers the direct child and pipe draining. Confirm OS descendant cleanup before allowing programs that fork workers.
4. Run the table in order with verified arguments. Force one compile error and confirm no link or run occurs. Fix it and verify a fresh executable prints the new marker. Record any missing syscall, staging or capability requirement before expanding the workflow.
