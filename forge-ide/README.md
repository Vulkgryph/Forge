# Forge IDE

Created by **Vulkgryph LLC**.

A fast, native code editor built in Rust on [wgpu](https://github.com/gfx-rs/wgpu) and [egui](https://github.com/emilk/egui). Forge IDE covers editing, git, language servers, a terminal, and remote development over SSH in a smaller, more inspectable codebase than VS Code's. It is not a replacement for it: syntax highlighting covers seven languages and local LSP covers one, both listed below, and there is no extension ecosystem. Its integrated agent panel spawns [`forge-agent`](../forge-agent/) directly — the same binary [`forge-tui-rs`](../forge-tui-rs/) drives independently. See the [top-level README](../README.md) for how the three projects in this monorepo fit together.

![Forge IDE editing forge-agent, with the agent panel showing tool calls, a diffstat and a rewind checkpoint](assets/forge-ide.png)

> _Forge IDE editing `forge-agent`, with the agent panel mid-task: tool calls folded into a checklist, an edit with its diffstat and an **Open diff** action, and a checkpoint you can rewind to._

## Philosophy

Forge IDE is built for engineers who want to see and understand the tool they use all day. It draws on the GPU through the platform's own API, chosen by wgpu — Metal on macOS, Direct3D 12 on Windows, Vulkan on Linux. The interface is not a browser: no Electron, no HTML layout engine, no JavaScript runtime drawing what you see. What you see in the source is what runs on your GPU. One feature is the exception and is deliberate — the bot-check handoff embeds the system's own `WKWebView` on macOS (`src/webview.rs`), because the whole point of that panel is to be a real browser passing a real check.

**Dependencies are kept deliberately low.** Every crate in `Cargo.toml` is there because it does real, hard-to-replace work — a graphics binding, a windowing layer, an SSH implementation. Where a dependency was only doing something trivial (tilde expansion, an unused trait), it has been replaced with a few lines of our own code instead.

**winit is the one exception, and it is vendored.** It is the only third-party source this repository redistributes rather than fetching at build time, because it sits at [`vendor/winit-0.30.13/`](vendor/) with two macOS patches — drag-and-drop accepting the pasteboard type Apple has recommended since 10.13, and a way to supply the Dock icon's right-click menu, which upstream cannot express because winit owns the application delegate. Both patches exist only because that delegate is not ours. For scale, if anyone is considering doing without it: winit's macOS backend is ~6,500 lines and the `egui-winit` input translation another ~2,300. See [NOTICE](../NOTICE) for the attribution this arrangement requires.

**Inspection is the point.** The source is here. If something looks wrong, file an issue. If you want to take it in a different direction, fork it.

**On limitations.** This is young software. We have not run it at the scale VS Code has, and it will have rough edges that only real usage surfaces. If something breaks — a keybinding that doesn't fire, a remote connection that hangs, a panel that renders wrong — file an issue with what you were doing. That's the fastest way it gets fixed.

## Features

- **Editor** — multi-tab, syntax highlighting, line numbers, undo, find/replace, multi-file search, split editors, multi-cursor editing, bracket matching + pair colorization, minimap, indent guides, auto-close brackets, word wrap, go-to-line
- **LSP** — diagnostics, completions, hover, go-to-definition, find references, rename, code actions, signature help, formatting and symbol outline, all implemented against the protocol. **Local editing drives `rust-analyzer` and nothing else:** the server command is a literal in `src/lsp.rs`, there is no setting for it, and `lsp_open` returns early for any extension but `.rs`. Other servers are not yet configurable — if you write Python or TypeScript locally, you get an editor with no diagnostics and no completions.

  Remote development is further along: `forge-server/src/lsp.rs` picks a server per language (`rust-analyzer`, `typescript-language-server`, `pylsp`, `clangd`, `gopls`), so an SSH workspace supports five languages where the local path supports one. Lifting that table to both sides is the intended fix.
- **Git** — status-colored file tree, staged/unstaged source control panel, inline diff gutter, unified diff view, commit/push/pull/fetch, inline blame, `gh`-backed "Publish to GitHub," and a `~/.ssh/config`-integrated remote picker
- **SSH Remote** — a small Rust daemon (`forge-server`) uploads itself to the remote machine over SFTP, runs there, and speaks JSON-RPC back over the SSH channel. Remote file tree, remote terminal, and remote file editing all route through it — no VS Code Server–style background install step, and it works fully offline on the remote end (nothing is downloaded there).
- **Debugging** — DAP client (breakpoints, step over/in/out, call stack, variables) against `lldb-dap`, `debugpy`, or any DAP-compliant adapter
- **Terminal** — a real PTY with VT100/ANSI support, plus an Output panel for build/task/connection logs. Shells outlive the editor: they belong to a small pty daemon, so a terminal comes back with its processes still running after Forge IDE restarts — see [Shell history](#shell-history) for the one consequence of that.
- **Task runner** — named tasks in `.forge/tasks.toml`, run from a picker, output streamed live
- **Forge Agent** — an optional AI coding assistant panel with multi-tab conversations and persistent history
- **Multi-window** — open more than one workspace or remote host at once
- **Themes & settings** — font size, tab width, word wrap, and a theme picker (Dark+, Light+, Monokai, One Dark), all in `~/.config/forge-ide/settings.toml`
- **Two text sizes, because they size different things** — "Editor Font Size" sizes the code in an open file and nothing else, which is why changing it looks like it does nothing when what is on screen is the agent panel. "Agent & Explorer Text" (`panel_text_scale`) sizes the agent transcript, its cards and the file tree, as a percentage rather than a point size, so the hierarchy those panels were drawn with survives — a label meant to be smaller than its body stays smaller. Text wraps to the new size, so a shell card still breaks its lines where it should.
- **Languages** — syntax highlighting covers Rust, TOML, GLSL, JSON, YAML, shell and Markdown: seven, hardcoded in `app.rs`, not a grammar system. The file tree shows icons for languages the editor cannot highlight, which is worth knowing before you open a `.py` file and find grey text. Local language-server support is Rust only; see the LSP bullet.
- **Plugins** — a 122-line C ABI: a dynamic library exports `forge_plugin_run(id, text) -> char*` and gets the buffer's text, returning a replacement. That is the whole surface — no editor API, no events, no UI, no way to register a highlighter or a language server, and no list of what is loaded. It is a text-transform hook, not an extension system, and it is not a route to the VS Code ecosystem.

## Shell history

Terminals here are backed by a pty daemon that outlives the editor, so a shell
keeps running across restarts and reloads and its processes survive with it.
That is the point of the design, and it has one consequence worth knowing.

`zsh` and `bash` both write their history file **when the shell exits**. A shell
that never exits never writes one — so `↑` recalls everything typed in that
terminal, while a *new* terminal starts with whatever the history file last
held, which may be days old. Nothing is lost from the running session; it simply
has not been written down.

Terminal.app does not behave this way for an uninteresting reason: its shells
die when you close the window.

One line fixes it, in `~/.zshrc`:

```sh
setopt INC_APPEND_HISTORY    # write each command as it is entered
```

Or, if you keep several terminals open, `setopt SHARE_HISTORY` — it implies the
above and also imports commands from other live sessions, so a command typed in
one terminal is available in the next.

For `bash`, the equivalent is:

```sh
PROMPT_COMMAND='history -a'
```

Forge IDE deliberately does not set these for you. They change how your shell
behaves everywhere, and a tool that quietly edits your shell's semantics is not
one worth trusting with the rest.

## Building

Forge IDE is a Cargo workspace with three crates:

| Crate | What it is |
|---|---|
| `forge-ide` (root) | The IDE itself — the binary you run |
| `forge-server` | The remote daemon uploaded to SSH hosts |
| `forge-proto` | Shared JSON-RPC types between the two |

### Requirements

- **macOS on Apple Silicon.** It is the only platform this has been *run* on,
  and the binary built here is arm64 — Intel Macs are untested too. Windows
  x86-64 builds on every push in CI, which is how a `cfg` bug that had made
  `forge-server` uncompilable there was found; but building is not running, and
  nobody has watched the editor draw a frame anywhere but macOS. Linux is not
  built in CI at all. The renderer goes through wgpu and the window through
  winit, so there is no known reason either cannot work — a report that one does
  not is worth filing rather than surprising. See the
  [platform table](../README.md#platforms).
- **Rust** (stable, 2024 edition)

### Build the IDE

```bash
cargo build -p forge-ide --release
cargo run -p forge-ide --release
```

### Notarization: the release download is, a local build is not

The `.dmg` attached to a [release](https://github.com/Vulkgryph/Forge/releases)
is signed with Vulkgryph LLC's Developer ID and notarized by Apple, with the
ticket stapled to both the disk image and the app inside it. It opens normally,
and because the ticket is stapled rather than fetched, it opens normally
offline too.

A bundle you build yourself is a different matter.
`scripts/package_macos.sh` signs with a Developer ID if one is in your keychain
and ad-hoc signs it otherwise; neither is notarized, because notarizing means
uploading the build to Apple under a paid developer account. So a bundle
*someone else* built and sent you is refused on first open — *"cannot be opened
because the developer cannot be verified"*. Right-click → **Open**, or
**System Settings → Privacy & Security → Open Anyway**, allows it.

If you have a Developer ID and notarization credentials of your own,
`scripts/sign_notarize_dmg.sh` does the whole sequence — sign, submit, staple,
build the `.dmg`, and notarize that too. It works on a copy of the bundle, so
it is safe to run with the IDE open.

### Build the remote server (optional — only needed for SSH Remote)

`forge-server` runs on the machine you SSH into, not on your own machine. It needs to be cross-compiled to Linux even if you're developing on macOS:

```bash
# One-time setup (macOS): install musl cross-compilers
brew install FiloSottile/musl-cross/musl-cross
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl

# Build both architectures
cargo build -p forge-server --release --target x86_64-unknown-linux-musl
cargo build -p forge-server --release --target aarch64-unknown-linux-musl
```

The linker paths for these targets are already configured in the workspace root's `.cargo/config.toml` — there is no `forge-ide/.cargo/config.toml`; the builds work from this directory because Cargo walks up to find it. Forge IDE looks for these binaries under `target/<triple>/release/forge-server` and uploads whichever one matches the remote machine's architecture the first time you connect. If forge-server's version changes, bump `forge-server/Cargo.toml`'s `version` and nothing else: `build.rs` reads that file and emits `FORGE_SERVER_VERSION`, which `SERVER_VERSION` in `src/ssh.rs` is built from. That is what tells the client to re-upload instead of reusing what is already on the remote.

## SSH Remote

Click the `><` indicator in the bottom-left of the status bar (or a saved host from your `~/.ssh/config`) to connect. On first connect to a given machine, Forge IDE:

1. Authenticates using your SSH key, SSH agent, or a password prompt (in that order)
2. Checks whether `forge-server` is already present and up to date on the remote
3. If not, uploads the correct static binary for that machine's architecture via SFTP — no compiler, package manager, or internet access required *on the remote machine*
4. Starts `forge-server --stdio` over an SSH exec channel and speaks JSON-RPC to it for the rest of the session

Everything — the remote file tree, remote file open/save, and the remote terminal — goes through that one channel.

One thing does open a port over there, and it is worth knowing about: when the agent runs on the remote and this machine lends it a model endpoint, SSH forwards a port on the remote's **loopback** back here, and Forge adds your API credential on this side so the key never reaches that machine. Loopback is not privacy — other processes and other local users on that host can reach it — so each session issues a random token, hands it to the agent as the endpoint's key, and the tunnel refuses any request that does not present it. The token grants use of the tunnel only, is never written to the remote's disk, and dies with the session.

### What lands on the remote

Two static binaries and a version marker beside each, under `~/.forge/`:

| Path | What | Size |
|---|---|---|
| `~/.forge/forge-server` | the file/pty/LSP server this editor talks to | ~1.2 MB |
| `~/.forge/forge-agent` | the agent, so its tool calls are local to the machine you are working on rather than a round trip back | ~6 MB |

Uploaded on demand, not at connect: a session that never opens the agent panel never pays for the agent. Each is replaced when this client's version moves on, which the marker beside it is for. Removing the directory is safe and costs one re-upload.

Two names, one directory, worth knowing about: a *workspace*'s own `.forge/` holds that project's session logs, so if you open a remote home directory as a workspace, both live in `~/.forge/` — the binaries alongside a `sessions/` folder. Nothing collides, but clearing session history there triggers a re-upload.

Where VS Code would use `~/.forge-server/`, this uses `~/.forge/`. Deliberate: renaming it now would re-upload on every remote's first connect and leave the old directory behind, for no behaviour anyone would notice.

No `sudo`, no compiler, and nothing written outside `~/.forge/` except a workspace's own `.forge/` when the agent runs there. Forge itself never invokes a package manager.

One exception, which is the agent rather than Forge: remote revert runs on git, so before the agent modifies files on a remote host it checks that git is present and that the directory is inside a worktree. If git is missing it must ask you before installing it — including when `--dangerously-allow-all` is active, because that flag waives your approval prompts and not the policy of a machine that may not be yours. Decline and the agent keeps working, but it has to tell you revert is unavailable for that path first, and it is told to prefer the file tools over shell commands: Forge snapshots every file its own tools write, with or without git, and cannot recover a file a shell command changed.

## Status

Forge IDE is pre-1.0 and under active development. Expect breaking changes to settings file formats and keybindings while things stabilize.

## License

Forge IDE is licensed under the [Apache License, Version 2.0](LICENSE). See the [NOTICE](NOTICE) file for attribution.

Copyright © 2026 Vulkgryph LLC.

For security issues, see [SECURITY.md](SECURITY.md) — please do not file public issues for vulnerabilities.

### Disclaimer

Forge IDE is provided **"AS IS"**, without warranty of any kind, express or implied, including but not limited to the warranties of merchantability, fitness for a particular purpose, and non-infringement.

Forge IDE reads, writes, and executes operations on the user's machine and, when SSH Remote is used, on remote machines the user connects to. It can modify or delete files, run arbitrary shell commands in its integrated terminal, execute git operations including pushes, upload and run the `forge-server` binary on remote hosts, and load native plugin code with full process privileges. In no event shall Vulkgryph LLC or any contributor be liable for any claim, damages, or other liability — whether in contract, tort, or otherwise — arising from the use of Forge IDE, including but not limited to:

- Lost, corrupted, or overwritten files
- Unintended git operations (commits, pushes, or history changes)
- System damage or unintended state changes on local or remote machines
- Commands executed in the integrated terminal or by a loaded plugin that the user did not anticipate
- Leaked credentials, secrets, or SSH keys via terminal output, plugin behavior, or session logs
- Indirect, incidental, special, consequential, or punitive damages of any kind

Use of Forge IDE implies acceptance of these terms. The full legal language is in [LICENSE](LICENSE), which is the binding document; the plain-English summary above is provided for clarity, not as a replacement.
