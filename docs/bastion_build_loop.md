# Building a .vg program inside Bastion

## Shipped in the Bastion agent

Use the existing file tools to write or edit a source. The main agent can then call `build` with three distinct absolute paths. Omit `run` for compile and link only.

```json
{"source":"/hello.vg","object":"/hello-1.o","image":"/hello-1","run":true}
```

Configure the adapter in the launch directory's existing `config.toml`. These names and flags are **HW-pending examples**. No executable paths are built in.

```toml
[toolchain.compile]
program = "/vg_x86_exec"
argv = ["{source}", "-o", "{object}"]
working_dir = "/"
env = {}
timeout_secs = 120

[toolchain.link]
program = "/vg_link"
argv = ["{object}", "-o", "{image}"]
working_dir = "/"
env = {}
timeout_secs = 120

[toolchain.run]
program = "{image}"
argv = []
working_dir = "/"
env = {}
timeout_secs = 5
stdout_contains = "forge-hello-v2"
```

Only whole argv entries matching the three placeholders expand, once. Compile requires source and object, link requires object and image. Run requires the image as the program or as a separate argument to an absolute driver. For instance, use `program = "/bsh"` and `argv = ["run", "{image}"]` only if that literal noninteractive interface is confirmed. Never route a placeholder into shell code. The mock runner implements this example. Omitted cwd, env and timeout become explicit `/`, `{}` and 120 seconds. The optional nonempty `stdout_contains` on any stage must occur in the captured stdout prefix. Keep all fields non-secret because approval requests and logs expose them.

All requested stage templates are checked before the first request. Missing or relative programs fail configuration. A missing executable fails at launch. Each stage gets its own mandatory `shell_exec` approval and deadline (1–300 seconds). Plan mode and disabling either tool block builds. Only a normal exit of zero can advance. Immediately before compile and link, Forge checks that the destination does not exist. Afterward it requires a nonempty regular file there. Use a trusted workspace without concurrent writers. These checks cannot verify file format or prevent races.

The result groups status and both streams by stage. Capture retains 4,000 stdout and 2,000 stderr bytes per child with truncation notices and lossy decoding of invalid UTF-8. Denial, cancellation, timeout, tool failure, signal, nonzero status or failed output check stops the sequence. Inspect diagnostics, fix the source or configuration and retry the whole build with fresh names. Forge leaves artifacts in place.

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

## HW validation, deferred

1. In a separately authorized hardware session, restage the verified musl ELF as the launcher's Forge program. Stage a known ring-3 probe at `/forge_probe` that accepts one literal argument, writes distinct stdout and stderr markers and exits 23. Stage the compiler, linker, any runtime inputs and bsh at confirmed absolute paths. Grant only the workspace and execution capabilities needed.
2. Run Forge with empty environment, cwd `/` and live bidirectional headless I/O. A one-shot input file cannot answer a newly issued approval request. Ask for `shell_exec` with `{"command":"/forge_probe","argv":["a b;*"],"env":{},"working_dir":"/","timeout_secs":5}`. Verify `needs_approval`, deny the first ID and confirm no spawn. Repeat and approve only the new ID. Check the literal argument, both streams, exit 23 and continued protocol traffic.
3. Verify P-A supports the actual musl launch path including fork/clone or spawn, execve, cwd changes, pipe/pipe2, dup2, close-on-exec and waitpid/wait4. Check nonblocking fcntl, readiness notifications, SIGCHLD or pidfd support, timers and SIGKILL. Exercise a noisy child, a hung child, cancellation and repeated launches. Check for zombies, leaked descriptors and missing EOF. The timeout covers the direct child and pipe draining. Confirm OS descendant cleanup before allowing programs that fork workers.
4. Set the verified program paths and templates in the launcher config before starting Forge. Confirm BastionFS supports metadata checks for missing paths and regular files. With `write_file`, create `/hello.vg` from the known-good tiny M8b-1 print example. Use `edit_file` to change its marker to `forge-hello-v2` and verify via `read_file`.
5. Request the example `build`. Approve each new ID after checking the expanded arguments. Expect exit zero and a fresh `/hello-1.o`, then exit zero and a loadable `/hello-1`, then exit zero and `forge-hello-v2` on stdout. Check direct execution and, if supported, repeat with the verified bsh driver and new output names.
6. Introduce a syntax error and rebuild with fresh names. Expect the compiler diagnostic and no linker or runner request. Fix the error, retry with fresh names and verify the marker again. Record any P-A, toolchain, staging or capability gaps.
