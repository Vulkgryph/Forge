// SPDX-License-Identifier: Apache-2.0
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use walkdir::WalkDir;

/// Result of spawning a shell command.
pub struct SpawnedCommand {
    pub child: tokio::process::Child,
    pub command: String,
    /// PTY master fd — present on Unix when PTY allocation succeeded.
    /// stdout and stderr are multiplexed here; write input here too.
    #[cfg(unix)]
    pub pty_master: Option<std::os::fd::OwnedFd>,
}

/// Default hard timeout for subagent/direct `shell_exec` fallback when the
/// caller doesn't pass `timeout_secs`. Matches top-level `wait=true`.
pub const DEFAULT_SHELL_WAIT_TIMEOUT_SECS: u64 = 300;

/// One line describing where the repository actually stands, or nothing.
///
/// "Done" was being asserted in prose while commits sat local-only — reported
/// from weeks of use, and true of this project's own sessions. Nothing checked
/// it, so the claim and the facts drifted silently.
///
/// This was briefly injected into the system prompt on every turn, which was
/// wrong on both counts: it is noise when repeated, and it sits in the cached
/// prefix, so a changed file count re-billed the whole conversation. It is a
/// question with an answer, so it is answered when asked.
///
/// Returns `None` when there is nothing to say. A line that appears every turn
/// saying everything is fine is a line people stop reading.
fn repo_position_line(ahead: usize, dirty: usize, upstream: &str) -> Option<String> {
    if ahead == 0 && dirty == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if ahead > 0 {
        parts.push(format!(
            "{ahead} commit{} not pushed to {upstream}",
            if ahead == 1 { "" } else { "s" }
        ));
    }
    if dirty > 0 {
        parts.push(format!(
            "{dirty} file{} with uncommitted changes",
            if dirty == 1 { "" } else { "s" }
        ));
    }
    Some(format!(
        "{}. Work that exists only on this machine is not delivered; say so \
         plainly rather than describing it as done.",
        parts.join(", ")
    ))
}

/// Reads the position with `git`, or `None` if this is not a usable checkout.
///
/// Counts only. The content of a diff belongs in a tool call somebody made, not
/// in every system prompt, and two numbers are what the claim actually turns on.
fn read_repo_position(root: &std::path::Path) -> Option<String> {
    let git = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    // No upstream is normal — a fresh branch, or a checkout with no remote.
    // There is then no "not pushed" to report, so only dirtiness is counted.
    let upstream = git(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"]);
    let ahead = match upstream.as_deref() {
        Some(u) if !u.is_empty() => git(&["rev-list", "--count", &format!("{u}..HEAD")])
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(0),
        _ => 0,
    };
    let dirty = git(&["status", "--porcelain"])
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);
    repo_position_line(ahead, dirty, upstream.as_deref().unwrap_or("its upstream"))
}

/// Kill a spawned shell and any pipeline grandchildren.
///
/// Unix PTY/spawn paths call `setsid()`, so the direct child is a session and
/// process-group leader. `Child::kill` only signals that one PID — `rg` in
/// `rg | head`, nested `sh -c`, etc. can keep running and leave the parent
/// turn blocked forever. Negative-PID `kill` targets the whole group first.
pub async fn terminate_child(child: &mut tokio::process::Child) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        // Kill descendants before their parent disappears. Otherwise a child
        // retaining stdout/stderr keeps the tool waiting after its timeout.
        let taskkill = std::path::PathBuf::from(std::env::var_os("SystemRoot")
            .unwrap_or_else(|| "C:\\Windows".into())).join("System32/taskkill.exe");
        let mut command = tokio::process::Command::new(taskkill);
        command.args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(0x08000000)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), command.status()).await;
    }
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let pgid = pid as i32;
        // SIGKILL the process group (negative pgid). Ignore errors — the
        // group may already be gone, or kill may be denied in sandboxes.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

use super::custom::{load_custom_tools, CustomTool};
use super::patch;
use super::web;
use crate::api::ApiClient;

#[derive(Debug, Clone)]
pub struct TodoItem {
    /// The task's own text is its identifier. Nothing else is stable: a
    /// position renumbers when an item is removed, and a separate id is a
    /// second name for something that already has one — the model has to
    /// carry it between turns, and it is one more thing to get wrong.
    pub text: String,
    pub status: String, // "pending", "in_progress", "done"
}

pub struct ToolExecutor {
    project_root: PathBuf,
    custom_tools: Vec<CustomTool>,
    todos: Mutex<Vec<TodoItem>>,
    /// The agent's own working area, when it has one. See `tools::scratchpad`.
    scratchpad: Option<crate::tools::scratchpad::Scratchpad>,
}

/// Whether `candidate` is the todo the model meant by `wanted`.
///
/// Exact first, then case and surrounding space, then `wanted` as a substring —
/// a model referring back to a task it wrote several turns ago will paraphrase
/// the tail of it or drop a clause, and failing on that would make the list
/// unusable. Substring matches are only accepted when exactly one item matches;
/// the caller refuses an ambiguous reference rather than picking.
fn todo_matches(candidate: &str, wanted: &str) -> bool {
    let (c, w) = (candidate.trim(), wanted.trim());
    if c.eq_ignore_ascii_case(w) {
        return true;
    }
    !w.is_empty() && c.to_ascii_lowercase().contains(&w.to_ascii_lowercase())
}

impl ToolExecutor {
    pub fn new(project_root: PathBuf) -> Self {
        Self {
            // Local script manifests can claim Read and bypass command approval.
            // Bastion only exposes the explicit foreground exec interface.
            custom_tools: if cfg!(feature = "bastion") {
                Vec::new()
            } else {
                load_custom_tools(&project_root)
            },
            project_root,
            todos: Mutex::new(Vec::new()),
            scratchpad: None,
        }
    }

    /// Gives the executor the session's working area.
    ///
    /// Separate from `new` because the lab is per *session* while the executor
    /// is built from the workspace, and because a subagent is handed the same
    /// lab as its parent rather than making one of its own — one agent's
    /// scratch work is exactly what another may need to pick up.
    pub fn set_scratchpad(&mut self, pad: Option<crate::tools::scratchpad::Scratchpad>) {
        self.scratchpad = pad;
    }

    pub fn scratchpad(&self) -> Option<&crate::tools::scratchpad::Scratchpad> {
        self.scratchpad.as_ref()
    }

    /// Whether this call only writes inside the lab, and so can be approved
    /// without asking.
    ///
    /// Deliberately narrow. It answers for `write_file` and `edit_file`, whose
    /// target is a single named path that can be checked. `apply_patch` names
    /// its files inside the diff and can carry several at once, so it is not
    /// exempted — a patch is approved the way it always was. Anything it cannot
    /// read as a path in the lab returns false, so a malformed or unexpected
    /// call prompts rather than slipping through.
    pub fn writes_only_to_scratchpad(&self, tool_name: &str, args: &serde_json::Value) -> bool {
        let Some(pad) = &self.scratchpad else {
            return false;
        };
        if !matches!(tool_name, "write_file" | "edit_file") {
            return false;
        }
        let Some(path) = args.get("path").and_then(|p| p.as_str()) else {
            return false;
        };
        // Through `resolve_path`, so a relative path is judged from the same
        // place the write will actually land.
        self.resolve_path(path).is_ok_and(|p| pad.contains(&p))
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn classify_tool(name: &str) -> ToolKind {
        match name {
            // `remember`/`forget` sit with `todo_write`: the agent's own
            // bookkeeping, a few hundred bytes inside `.forge/`, not the
            // user's files. Unclassified they fell to `Unknown`, which demands
            // approval on every call even in auto-accept — a prompt per note
            // is not a memory anyone would use.
            "read_file" | "list_directory" | "search_code" | "glob_files" | "todo_write"
            | "write_plan" | "exit_plan_mode" | "ask_question" | "remember" | "forget"
            | "workspace_status"
                => ToolKind::Read,
            "enter_plan_mode" => ToolKind::Execute,
            "apply_patch" => ToolKind::Write, // <-- FIX: Added apply_patch
            "write_file" | "edit_file" => ToolKind::Write,
            "web_search" | "web_fetch" | "search_papers" | "search_documents" => ToolKind::Execute,
            #[cfg(feature = "bastion")]
            "build" => ToolKind::Execute,
            "shell_exec" | "delegate_task" => ToolKind::Execute,
            _ => ToolKind::Unknown,
        }
    }

    pub fn classify_tool_name(&self, name: &str) -> ToolKind {
        self.custom_tools
            .iter()
            .find(|tool| tool.name == name)
            .map(|tool| tool.kind)
            .unwrap_or_else(|| Self::classify_tool(name))
    }

    pub fn tool_definitions(&self) -> Vec<crate::api::types::ToolDefinition> {
        let mut tools = super::definitions::get_tool_definitions();
        tools.extend(self.custom_tools.iter().map(|tool| tool.definition()));
        tools
    }

    pub fn tool_definitions_filtered(
        &self,
        allowed: &[String],
    ) -> Vec<crate::api::types::ToolDefinition> {
        self.tool_definitions()
            .into_iter()
            .filter(|td| allowed.contains(&td.function.name))
            .collect()
    }

    pub fn plan_mode_tools(&self) -> Vec<crate::api::types::ToolDefinition> {
        super::definitions::get_plan_mode_tools()
    }

    pub fn toggleable_tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = super::definitions::get_toggleable_tool_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        #[cfg(feature = "bastion")]
        names.push("build".to_string());
        names.extend(self.custom_tools.iter().map(|tool| tool.name.clone()));
        names.sort();
        names.dedup();
        names
    }

    pub fn ensure_todo_item(&self, text: &str) {
        let mut todos = self.todos.lock().unwrap();
        if todos.iter().any(|item| todo_matches(&item.text, text)) {
            return;
        }
        todos.push(TodoItem {
            text: text.to_string(),
            status: "pending".to_string(),
        });
    }

    /// Render the list the way the model reads it back.
    fn render_todos(todos: &[TodoItem]) -> String {
        if todos.is_empty() {
            return "No todos yet.".to_string();
        }
        let done = todos.iter().filter(|t| t.status == "done").count();
        let mut out = format!("Todos ({} items, {} done):\n", todos.len(), done);
        for item in todos {
            let marker = match item.status.as_str() {
                "done" => "[x]",
                "in_progress" => "[~]",
                _ => "[ ]",
            };
            out.push_str(&format!("  {} {}\n", marker, item.text));
        }
        out
    }

    pub fn clear_todos(&self) {
        self.todos.lock().unwrap().clear();
    }

    pub async fn execute(
        &self,
        name: &str,
        args: &serde_json::Value,
        summarizer: Option<(&ApiClient, &str)>,
    ) -> Result<String> {
        match name {
            "read_file" => self.read_file(args).await,
            "list_directory" => self.list_directory(args).await,
            "search_code" => self.search_code(args).await,
            "write_file" => self.write_file(args).await,
            "edit_file" => self.edit_file(args).await,
            "apply_patch" => self.apply_patch(args).await,
            "shell_exec" => {
                // Shell exec is handled by the agent for streaming + cancellation.
                // Fallback for direct calls (e.g. subagents) — must still enforce
                // a hard timeout and process-group kill, or a stuck `rg | head`
                // can freeze the whole parent `delegate_task` forever.
                self.run_command(args).await
            }
            "glob_files" => self.glob_files(args).await,
            "todo_write" => self.todo_write(args).await,
            "workspace_status" => self.workspace_status(),
            "remember" => self.remember(args),
            "forget" => self.forget(args),
            // The engine in `forge-search`, not a scrape of someone else's
            // results page. Indexed per workspace, so the pages an agent has
            // read for this project stay with the project.
            "search_papers" => {
                crate::tools::papers::search_papers(
                    args,
                    crate::tools::papers::index_path(&self.project_root),
                )
                .await
            }
            "search_documents" => {
                crate::tools::documents::search_documents(args, self.project_root.clone()).await
            }
            "web_search" => {
                crate::tools::search::web_search(args, crate::tools::search::index_path(&self.project_root)).await
            }
            "web_fetch" => {
                // The search index, so a guessed URL that 404s can be answered
                // with the real ones instead of just a status code.
                let index = crate::tools::search::index_path(&self.project_root);
                web::web_fetch(args, summarizer, Some(index.as_path())).await
            }
            "project_overview" => self.project_overview().await,
            _ => {
                if let Some(tool) = self.custom_tools.iter().find(|tool| tool.name == name) {
                    self.run_custom_tool(tool, args).await
                } else {
                    Ok(format!("Unknown tool: {}", name))
                }
            }
        }
    }

    async fn run_custom_tool(&self, tool: &CustomTool, args: &serde_json::Value) -> Result<String> {
        use tokio::io::AsyncWriteExt;
        use tokio::process::Command;

        let args_json = serde_json::to_string(args)?;
        let mut command = Command::new(&tool.script_path);
        command
            .kill_on_drop(true)
            .current_dir(&self.project_root)
            .env("FORGE_PROJECT_ROOT", &self.project_root)
            .env("FORGE_WORKING_DIR", &self.project_root)
            .env("FORGE_TOOL_NAME", &tool.name)
            .env("FORGE_TOOL_ARGS", &args_json)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command
            .spawn()
            .with_context(|| format!("Failed to run custom tool {}", tool.name))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(args_json.as_bytes()).await?;
        }

        let output = match tokio::time::timeout(
            std::time::Duration::from_secs(tool.timeout_secs),
            child.wait_with_output(),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => {
                return Ok(format!(
                    "Tool error: custom tool {} timed out after {}s",
                    tool.name, tool.timeout_secs
                ));
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut result = String::new();
        if !stdout.trim().is_empty() {
            result.push_str(stdout.trim_end());
        }
        if !stderr.trim().is_empty() {
            if !result.is_empty() {
                result.push_str("\n\n");
            }
            result.push_str("stderr:\n");
            result.push_str(stderr.trim_end());
        }
        if result.is_empty() {
            result.push_str("(custom tool produced no output)");
        }
        if !output.status.success() {
            result = format!(
                "Tool error: custom tool {} exited with {}\n{}",
                tool.name, output.status, result
            );
        }
        Ok(result)
    }

    async fn read_file(&self, args: &serde_json::Value) -> Result<String> {
        let rel_path = args["path"].as_str().context("Missing 'path' argument")?;
        let full_path = self.resolve_path(rel_path)?;

        if !full_path.exists() {
            anyhow::bail!("File not found: {}", rel_path);
        }
        if !full_path.is_file() {
            anyhow::bail!("Not a file: {}", rel_path);
        }

        let content = std::fs::read_to_string(&full_path)
            .with_context(|| format!("Failed to read {}", rel_path))?;

        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();

        let requested_start = args
            .get("start_line")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);

        let requested_end = args
            .get("end_line")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);

        if let (Some(start_line), Some(end_line)) = (requested_start, requested_end) {
            if start_line > end_line {
                return Ok(format!(
                    "Error: Invalid line range for {}: start_line ({}) is after end_line ({}).",
                    rel_path, start_line, end_line
                ));
            }
        }

        let start = requested_start
            .map(|v| v.saturating_sub(1))
            .unwrap_or(0)
            .min(total);
        let end = requested_end.unwrap_or(total).min(total);

        let mut output = format!("File: {} ({} lines total)\n", rel_path, total);
        if start > 0 || end < total {
            output.push_str(&format!("Showing lines {}-{}\n", start + 1, end));
        }
        output.push_str("---\n");

        for (i, line) in lines[start..end].iter().enumerate() {
            output.push_str(&format!("{:>5} | {}\n", start + i + 1, line));
        }

        Ok(output)
    }

    async fn list_directory(&self, args: &serde_json::Value) -> Result<String> {
        let rel_path = args["path"].as_str().unwrap_or(".");
        let max_depth = args.get("max_depth").and_then(|v| v.as_u64()).unwrap_or(1) as usize;

        let full_path = self.resolve_path(rel_path)?;

        if !full_path.exists() {
            return Ok(format!("Error: Directory not found: {}", rel_path));
        }
        if !full_path.is_dir() {
            return Ok(format!("Error: Not a directory: {}", rel_path));
        }

        let mut output = format!("Directory: {}/\n---\n", rel_path);
        let mut entries: Vec<String> = Vec::new();

        for entry in WalkDir::new(&full_path)
            .max_depth(max_depth)
            .min_depth(1)
            .sort_by_file_name()
        {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };

            let name = entry
                .path()
                .strip_prefix(&full_path)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .to_string();

            if name.starts_with('.') && name != "." {
                continue;
            }

            if entry.file_type().is_dir() {
                let count = std::fs::read_dir(entry.path())
                    .map(|rd| rd.count())
                    .unwrap_or(0);
                entries.push(format!("  📁 {}/  ({} items)", name, count));
            } else {
                let size = entry
                    .metadata()
                    .map(|m| format_size(m.len()))
                    .unwrap_or_else(|_| "?".to_string());
                entries.push(format!("  📄 {}  ({})", name, size));
            }
        }

        if entries.is_empty() {
            output.push_str("  (empty directory)\n");
        } else {
            for entry in &entries {
                output.push_str(entry);
                output.push('\n');
            }
        }

        Ok(output)
    }

    async fn search_code(&self, args: &serde_json::Value) -> Result<String> {
        let query = args["query"].as_str().context("Missing 'query' argument")?;
        let search_path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let file_pattern = args.get("file_pattern").and_then(|v| v.as_str());
        let fixed_string = args
            .get("fixed_string")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_results = args
            .get("max_results")
            .and_then(|v| v.as_u64())
            .unwrap_or(30) as usize;

        let full_path = self.resolve_path(search_path)?;

        let mut cmd = std::process::Command::new("rg");
        cmd.arg("--line-number")
            .arg("--no-heading")
            .arg("--color=never")
            .arg("--max-count=5")
            .arg(format!("--max-filesize=1M"));

        if fixed_string {
            cmd.arg("--fixed-strings");
        }

        if let Some(pattern) = file_pattern {
            cmd.arg("--glob").arg(pattern);
        }

        cmd.arg(query).arg(&full_path);

        let output = cmd.output().context("Failed to run ripgrep (rg)")?;
        let stdout = String::from_utf8_lossy(&output.stdout);

        let mut results: Vec<String> = Vec::new();
        for line in stdout.lines().take(max_results) {
            let display_line = line
                .replace(full_path.to_str().unwrap_or(""), "")
                .trim_start_matches('/')
                .to_string();
            results.push(display_line);
        }

        if results.is_empty() {
            Ok(format!("No results found for: {}", query))
        } else {
            let mut out = format!(
                "Search results for '{}' ({} matches):\n---\n",
                query,
                results.len()
            );
            for r in &results {
                out.push_str(r);
                out.push('\n');
            }
            if stdout.lines().count() > max_results {
                out.push_str(&format!(
                    "\n... (truncated, showing {} of {} results)",
                    max_results,
                    stdout.lines().count()
                ));
            }
            Ok(out)
        }
    }

    async fn write_file(&self, args: &serde_json::Value) -> Result<String> {
        let rel_path = args["path"].as_str().context("Missing 'path' argument")?;
        let content = args["content"]
            .as_str()
            .context("Missing 'content' argument")?;
        let full_path = self.resolve_path(rel_path)?;

        if let Some(parent) = full_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let existed = full_path.exists();
        let old_content = if existed {
            std::fs::read_to_string(&full_path).ok()
        } else {
            None
        };

        std::fs::write(&full_path, content)?;

        if let Some(old) = old_content {
            // Return structured diff for updates
            Ok(format_edit_diff(rel_path, &old, content))
        } else {
            let line_count = content.lines().count();
            Ok(format!("WRITE:{}\n{} lines", rel_path, line_count))
        }
    }

    async fn edit_file(&self, args: &serde_json::Value) -> Result<String> {
        let rel_path = args["path"].as_str().context("Missing 'path' argument")?;
        let old_string = args["old_string"]
            .as_str()
            .context("Missing 'old_string' argument")?;
        let new_string = args["new_string"]
            .as_str()
            .context("Missing 'new_string' argument")?;
        let full_path = self.resolve_path(rel_path)?;

        if !full_path.exists() {
            return Ok(format!("Error: File not found: {}", rel_path));
        }

        let content = std::fs::read_to_string(&full_path)?;
        let count = content.matches(old_string).count();

        if count == 0 {
            return Ok(edit_mismatch_hint(&content, old_string, rel_path));
        }
        if count > 1 {
            return Ok(edit_multimatch_hint(&content, old_string, rel_path, count));
        }

        let new_content = content.replacen(old_string, new_string, 1);
        std::fs::write(&full_path, &new_content)?;

        Ok(format_edit_diff(rel_path, &content, &new_content))
    }

    async fn apply_patch(&self, args: &serde_json::Value) -> Result<String> {
        let diff = args
            .get("unified_diff")
            .or_else(|| args.get("diff"))
            .and_then(|v| v.as_str())
            .context("Missing 'unified_diff' argument")?;
        let workspace = self.project_root.to_string_lossy().to_string();

        // Read affected files before patching for diff display
        let file_path = extract_patch_file_path(diff);

        let old_content = if let Some(ref fp) = file_path {
            let full = self.resolve_path(fp)?;
            std::fs::read_to_string(&full).ok()
        } else {
            None
        };

        patch::apply_patch(&workspace, diff).await?;

        // Read the file after patching
        if let Some(ref fp) = file_path {
            let full = self.resolve_path(fp)?;
            if let Ok(new_content) = std::fs::read_to_string(&full) {
                if let Some(old) = old_content {
                    return Ok(format_edit_diff(fp, &old, &new_content));
                } else {
                    let line_count = new_content.lines().count();
                    return Ok(format!("WRITE:{}\n{} lines", fp, line_count));
                }
            }
        }

        // Fallback: parse diff directly for structured output
        Ok(format_patch_diff(diff))
    }

    /// Spawn a shell command with streaming I/O.
    /// On Unix, allocates a PTY so programs like sudo/ssh see a real terminal.
    /// Falls back to piped I/O on PTY allocation failure or on Windows.
    pub fn spawn_command(&self, args: &serde_json::Value) -> Result<SpawnedCommand> {
        let command = args["command"]
            .as_str()
            .context("Missing 'command' argument")?;
        let working_dir = args
            .get("working_dir")
            .and_then(|v| v.as_str())
            .unwrap_or(".");
        let full_dir = self.resolve_path(working_dir)?;

        #[cfg(unix)]
        {
            if let Some(spawned) = self.try_spawn_pty(command, &full_dir) {
                return Ok(spawned);
            }
        }

        // Fallback: piped I/O (Windows, or if PTY allocation fails on Unix)
        let child = if std::env::consts::OS == "windows" {
            let cmd_exe = std::env::var("COMSPEC")
                .unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".to_string());
            let mut cmd = tokio::process::Command::new(&cmd_exe);
            cmd.arg("/C")
                .arg(command)
                .current_dir(&full_dir)
                .kill_on_drop(true)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            cmd.spawn().with_context(|| {
                format!(
                    "Failed to spawn cmd.exe (COMSPEC={}). Command: {}. Working dir: {}",
                    cmd_exe,
                    command,
                    full_dir.display()
                )
            })?
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c")
                .arg(command)
                .current_dir(&full_dir)
                .kill_on_drop(true)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            // Own process group so terminate_child can reap pipeline members.
            #[cfg(unix)]
            unsafe {
                cmd.pre_exec(|| {
                    let _ = nix::unistd::setsid();
                    Ok(())
                });
            }
            cmd.spawn()
                .with_context(|| format!("Failed to spawn sh: {}", command))?
        };

        Ok(SpawnedCommand {
            child,
            command: command.to_string(),
            #[cfg(unix)]
            pty_master: None,
        })
    }

    #[cfg(unix)]
    fn try_spawn_pty(&self, command: &str, full_dir: &std::path::Path) -> Option<SpawnedCommand> {
        use std::os::fd::{AsRawFd, OwnedFd};

        // Allocate master/slave PTY pair
        let pty = nix::pty::openpty(None, None).ok()?;

        // Already owned: `openpty` hands back `OwnedFd`, so the parent side is
        // cleaned up by the drop below without a trip through a raw fd.
        let master_fd: OwnedFd = pty.master;
        let slave_fd: OwnedFd = pty.slave;
        // Still needed raw: `pre_exec` runs after fork, where an ioctl wants the
        // number, and the closure cannot borrow the OwnedFd across the fork.
        let slave_raw = slave_fd.as_raw_fd();

        // Set FD_CLOEXEC on the original slave so it auto-closes in the child at exec.
        // The dup'd copies (for stdin/stdout/stderr) do NOT inherit CLOEXEC and survive exec.
        let _ = nix::fcntl::fcntl(
            &slave_fd,
            nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
        );

        // Dup slave three times to get distinct Stdio handles for stdin/stdout/stderr.
        let dup_slave = || -> Option<std::process::Stdio> {
            nix::unistd::dup(&slave_fd).ok().map(std::process::Stdio::from)
        };
        let stdin_s = dup_slave()?;
        let stdout_s = dup_slave()?;
        let stderr_s = dup_slave()?;

        // Use tokio::process::Command (which DerefMut's to std::process::Command,
        // allowing pre_exec via std::os::unix::process::CommandExt).
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(full_dir)
            .kill_on_drop(true)
            .stdin(stdin_s)
            .stdout(stdout_s)
            .stderr(stderr_s);

        // pre_exec runs in the child after fork, before exec.
        // slave_raw is accessible here (CLOEXEC only fires on exec, not fork).
        unsafe {
            cmd.pre_exec(move || {
                // New session → slave becomes the controlling terminal, and
                // the child is process-group leader (needed for group kill).
                nix::unistd::setsid()
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
                // TIOCSCTTY: attach slave as controlling terminal.
                // Ignore error — may fail in containers/namespaces; programs still get a PTY.
                libc::ioctl(slave_raw, libc::TIOCSCTTY.into(), 0);
                Ok(())
            });
        }

        let child = cmd.spawn().ok()?;
        // slave_fd (OwnedFd) drops here → closes slave in parent.
        // Master now has the only remaining reference to the PTY.
        drop(slave_fd);

        Some(SpawnedCommand {
            child,
            command: command.to_string(),
            pty_master: Some(master_fd),
        })
    }

    #[cfg(not(feature = "bastion"))]
    async fn run_command(&self, args: &serde_json::Value) -> Result<String> {
        use tokio::io::AsyncReadExt;

        let command = args["command"]
            .as_str()
            .context("Missing 'command' argument")?;

        let working_dir = args
            .get("working_dir")
            .and_then(|v| v.as_str())
            .unwrap_or(".");

        let full_dir = self.resolve_path(working_dir)?;

        // Subagent/direct path always waits (no streaming auto-background).
        // Honor the same timeout_secs default as top-level wait=true so a
        // hung pipeline cannot block delegate_task indefinitely.
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_SHELL_WAIT_TIMEOUT_SECS)
            .max(1);

        let mut child = if std::env::consts::OS == "windows" {
            let cmd_exe = std::env::var("COMSPEC")
                .unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".to_string());
            tokio::process::Command::new(&cmd_exe)
                .arg("/C")
                .arg(command)
                .current_dir(&full_dir)
                .kill_on_drop(true)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .with_context(|| format!("Failed to execute with {}: {}", cmd_exe, command))?
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c")
                .arg(command)
                .current_dir(&full_dir)
                .kill_on_drop(true)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            // Session leader so terminate_child can SIGKILL the whole pipeline
            // (e.g. `rg … | head` grandchildren), not just the outer `sh`.
            #[cfg(unix)]
            unsafe {
                cmd.pre_exec(|| {
                    let _ = nix::unistd::setsid();
                    Ok(())
                });
            }
            cmd.spawn()
                .with_context(|| format!("Failed to execute: {}", command))?
        };

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let stdout_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(ref mut out) = stdout_pipe {
                let _ = out.read_to_end(&mut buf).await;
            }
            buf
        });
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(ref mut err) = stderr_pipe {
                let _ = err.read_to_end(&mut buf).await;
            }
            buf
        });

        let wait_result = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            child.wait(),
        )
        .await;

        let (exit_code, timed_out) = match wait_result {
            Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
            Ok(Err(e)) => {
                return Err(e).with_context(|| format!("Failed to execute: {}", command));
            }
            Err(_) => {
                terminate_child(&mut child).await;
                (-1, true)
            }
        };

        let stdout_bytes = stdout_task.await.unwrap_or_default();
        let stderr_bytes = stderr_task.await.unwrap_or_default();
        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let stderr = String::from_utf8_lossy(&stderr_bytes);

        let mut result = if timed_out {
            format!(
                "$ {}\nTIMEOUT: Command exceeded {}s limit (subagent/direct shell_exec) \
                 and was killed.\nThis limit is per-call and defaults to {}s — it is not \
                 the whole budget. Pass timeout_secs explicitly for a command that needs \
                 longer, or run_in_background=true and poll it. A command that cannot \
                 finish inside a subagent's remaining budget belongs in the main turn: \
                 killing it halfway can leave whatever it was driving in an unfinished \
                 state, which is worse than not having started.\n",
                command, timeout_secs, DEFAULT_SHELL_WAIT_TIMEOUT_SECS
            )
        } else {
            format!("$ {}\nExit code: {}\n", command, exit_code)
        };
        if !stdout.is_empty() {
            let truncated: String = stdout.chars().take(4000).collect();
            let label = if timed_out {
                "--- stdout before timeout ---"
            } else {
                "--- stdout ---"
            };
            result.push_str(&format!("{}\n{}\n", label, truncated));
            if stdout.chars().count() > 4000 {
                result.push_str("... (truncated)\n");
            }
        }
        if !stderr.is_empty() {
            let truncated: String = stderr.chars().take(2000).collect();
            result.push_str(&format!("--- stderr ---\n{}\n", truncated));
        }

        Ok(result)
    }

    async fn project_overview(&self) -> Result<String> {
        let mut output = String::from("Project Overview\n===\n\n");

        // Count files by extension
        let mut ext_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut total_files = 0usize;
        let mut total_dirs = 0usize;

        for entry in WalkDir::new(&self.project_root)
            .max_depth(10)
            .into_iter()
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                !name.starts_with('.')
                    && name != "node_modules"
                    && name != "target"
                    && name != "__pycache__"
                    && name != "venv"
                    && name != ".git"
            })
        {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };

            if entry.file_type().is_dir() {
                total_dirs += 1;
            } else {
                total_files += 1;
                if let Some(ext) = entry.path().extension() {
                    *ext_counts
                        .entry(ext.to_string_lossy().to_string())
                        .or_insert(0) += 1;
                }
            }
        }

        output.push_str(&format!("Root: {}\n", self.project_root.display()));
        output.push_str(&format!(
            "Files: {}, Directories: {}\n\n",
            total_files, total_dirs
        ));

        // Sort by count descending
        let mut sorted_exts: Vec<_> = ext_counts.into_iter().collect();
        sorted_exts.sort_by(|a, b| b.1.cmp(&a.1));

        output.push_str("Languages/file types:\n");
        for (ext, count) in sorted_exts.iter().take(15) {
            output.push_str(&format!("  .{:<12} {} files\n", ext, count));
        }

        // Check for key files
        output.push_str("\nKey files detected:\n");
        let key_files = [
            "Cargo.toml",
            "package.json",
            "pyproject.toml",
            "requirements.txt",
            "Makefile",
            "Dockerfile",
            "docker-compose.yml",
            "README.md",
            ".gitignore",
            "go.mod",
            "pom.xml",
            "build.gradle",
        ];
        for kf in &key_files {
            let path = self.project_root.join(kf);
            if path.exists() {
                output.push_str(&format!("  ✓ {}\n", kf));
            }
        }

        Ok(output)
    }

    async fn glob_files(&self, args: &serde_json::Value) -> Result<String> {
        let pattern = args["pattern"]
            .as_str()
            .context("Missing 'pattern' argument")?;
        let search_path = args.get("path").and_then(|v| v.as_str());

        let base_dir = match search_path {
            Some(p) => self.resolve_path(p)?,
            None => self.project_root.clone(),
        };

        if !base_dir.exists() {
            return Ok(format!(
                "Error: Directory not found: {}",
                base_dir.display()
            ));
        }

        let mut matches: Vec<String> = Vec::new();
        let max_results = 200;
        let max_duration = std::time::Duration::from_secs(8);
        let started_at = std::time::Instant::now();
        let matcher = match glob::Pattern::new(pattern) {
            Ok(pattern) => pattern,
            Err(e) => return Ok(format!("Error: Invalid glob pattern '{}': {}", pattern, e)),
        };
        let mut timed_out = false;
        let mut visited = 0usize;

        let should_descend = |entry: &walkdir::DirEntry| {
            if entry.depth() == 0 || !entry.file_type().is_dir() {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git"
                    | ".forge"
                    | "node_modules"
                    | "target"
                    | "dist"
                    | "build"
                    | ".next"
                    | ".cache"
                    | "__pycache__"
            )
        };

        for entry in WalkDir::new(&base_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(should_descend)
        {
            if matches.len() >= max_results {
                break;
            }
            if started_at.elapsed() >= max_duration {
                timed_out = true;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            if !entry.file_type().is_file() {
                continue;
            }
            visited += 1;
            let path = entry.path();
            let relative_to_base = path.strip_prefix(&base_dir).unwrap_or(path);
            if matcher.matches_path(relative_to_base) {
                let display = path
                    .strip_prefix(&self.project_root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .to_string();
                matches.push(display);
            }
        }

        matches.sort();

        if matches.is_empty() {
            let mut output = format!("No files found matching: {}", pattern);
            if timed_out {
                output.push_str(&format!(
                    "\nSearch stopped after {}s; visited {} files. Try a narrower path.",
                    max_duration.as_secs(),
                    visited
                ));
            }
            Ok(output)
        } else {
            let total = matches.len();
            let mut output = format!("Found {} files matching '{}':\n", total, pattern);
            for m in &matches {
                output.push_str(m);
                output.push('\n');
            }
            if total >= max_results {
                output.push_str(&format!("\n(results capped at {})", max_results));
            }
            if timed_out {
                output.push_str(&format!(
                    "\nSearch stopped after {}s; visited {} files. Try a narrower path.",
                    max_duration.as_secs(),
                    visited
                ));
            }
            Ok(output)
        }
    }

    /// Where this workspace's notes live.
    ///
    /// Project-scoped, beside the session logs: a note about this codebase is
    /// not a note about the next one, and keeping them here means deleting the
    /// project deletes its memory rather than leaving it in the user's home.
    pub fn memory_dir(project_root: &std::path::Path) -> std::path::PathBuf {
        project_root.join(".forge").join("memory")
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// Where things stand, when the agent asks rather than being told.
    ///
    /// Replaces a paragraph that was appended to the system prompt every turn.
    /// Repeating it did not inform — it crowded the work and trained the model
    /// to skim the invariant part of its instructions — and because every system
    /// message is concatenated into the front of the request, a changed file
    /// count invalidated the provider's prefix cache and re-billed the whole
    /// conversation.
    fn workspace_status(&self) -> Result<String> {
        let root = self.project_root();
        let mut out = String::new();

        match read_repo_position(root) {
            Some(line) => out.push_str(&format!("Repository: {line}\n")),
            None => out.push_str("Repository: nothing uncommitted, nothing unpushed.\n"),
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dir = Self::memory_dir(root);
        match crate::agent::memory::render(&crate::agent::memory::load(&dir, now), now) {
            Some(notes) => out.push_str(notes.trim_start()),
            None => out.push_str("Notes: none recorded."),
        }
        Ok(out)
    }

    fn remember(&self, args: &serde_json::Value) -> Result<String> {
        use crate::agent::memory;

        let key = args.get("key").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let note = args.get("note").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if note.trim().is_empty() {
            return Ok("Refused: a note with no text is not a note.".to_string());
        }
        // Hours rather than seconds in the tool's shape: the useful range is
        // an hour to a few weeks, and seconds invites a number nobody checks.
        let hours = args.get("hours").and_then(|v| v.as_f64());
        let ttl = match hours {
            Some(h) if h > 0.0 => std::time::Duration::from_secs((h * 3600.0) as u64),
            _ => memory::DEFAULT_TTL,
        };

        let dir = Self::memory_dir(&self.project_root);
        match memory::remember(&dir, &key, &note, ttl, Self::now_secs()) {
            Ok(entry) => {
                let left = entry.expires_at.saturating_sub(Self::now_secs());
                Ok(format!(
                    "Remembered '{}' for {} hours. It will be in your notes until then, \
                     and gone afterwards.",
                    entry.key,
                    (left / 3600).max(1),
                ))
            }
            // Returned as text rather than an error: a refused note is
            // information the model can act on, and failing the tool call
            // would make it look like a fault in the agent.
            Err(why) => Ok(format!("Not remembered: {why}")),
        }
    }

    fn forget(&self, args: &serde_json::Value) -> Result<String> {
        let key = args.get("key").and_then(|v| v.as_str()).unwrap_or("");
        let dir = Self::memory_dir(&self.project_root);
        if crate::agent::memory::forget(&dir, key) {
            Ok(format!("Forgot '{key}'."))
        } else {
            Ok(format!("There was no note called '{key}'."))
        }
    }

    async fn todo_write(&self, args: &serde_json::Value) -> Result<String> {
        let action = args["action"]
            .as_str()
            .context("Missing 'action' argument")?;

        match action {
            "add" => {
                let text = args["text"]
                    .as_str()
                    .context("Missing 'text' for add action")?;
                let mut todos = self.todos.lock().unwrap();
                // The text is the identifier, so adding the same task twice
                // would make one of them unreachable.
                if todos.iter().any(|t| todo_matches(&t.text, text)) {
                    return Ok(format!("Already on the list: {}", text));
                }
                todos.push(TodoItem {
                    text: text.to_string(),
                    status: "pending".to_string(),
                });
                Ok(format!("Added todo: {}", text))
            }
            "update" => {
                let text = args["text"]
                    .as_str()
                    .context("Missing 'text' for update action")?;
                let status = args["status"]
                    .as_str()
                    .context("Missing 'status' for update action")?;

                if !matches!(status, "pending" | "in_progress" | "done") {
                    return Ok(format!(
                        "Error: Invalid status '{}'. Must be pending, in_progress, or done.",
                        status
                    ));
                }

                let mut todos = self.todos.lock().unwrap();
                let matched: Vec<usize> = todos
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| todo_matches(&t.text, text))
                    .map(|(i, _)| i)
                    .collect();

                // Naming the wrong task is worse than failing to name one, so
                // an ambiguous reference is refused rather than guessed at.
                match matched.as_slice() {
                    [] => Ok(format!(
                        "Error: No todo matching \"{}\".\n{}",
                        text,
                        Self::render_todos(&todos)
                    )),
                    [i] => {
                        let i = *i;
                        todos[i].status = status.to_string();
                        Ok(format!("Updated → {}: {}", status, todos[i].text))
                    }
                    several => Ok(format!(
                        "Error: \"{}\" matches {} todos; say which one.\n{}",
                        text,
                        several.len(),
                        several
                            .iter()
                            .map(|i| format!("  - {}", todos[*i].text))
                            .collect::<Vec<_>>()
                            .join("\n")
                    )),
                }
            }
            "list" => {
                let todos = self.todos.lock().unwrap();
                Ok(Self::render_todos(&todos))
            }
            // Finished work had no way out of the list: it grew for the whole
            // session and was only ever emptied by clearing the session. A list
            // that is mostly things already done stops being a list of what is
            // left, which is the only thing it is for.
            "clear_done" => {
                let mut todos = self.todos.lock().unwrap();
                let before = todos.len();
                todos.retain(|t| t.status != "done");
                let removed = before - todos.len();
                Ok(format!(
                    "Removed {} completed todo{}.\n{}",
                    removed,
                    if removed == 1 { "" } else { "s" },
                    Self::render_todos(&todos)
                ))
            }
            _ => Ok(format!(
                "Error: Unknown action '{}'. Use add, update, list, or clear_done.",
                action
            )),
        }
    }

    pub fn resolve_path(&self, rel_path: &str) -> Result<PathBuf> {
        // Absolute paths are used as-is; relative paths resolve against project_root.
        // The agent can roam freely — project_root is just the default base, not a jail.
        let path = if Path::new(rel_path).is_absolute() {
            PathBuf::from(rel_path)
        } else {
            self.project_root.join(rel_path)
        };

        // Clean up the path (resolve . and .. without requiring existence)
        let mut cleaned = PathBuf::new();
        for component in path.components() {
            match component {
                std::path::Component::ParentDir => {
                    cleaned.pop();
                }
                _ => {
                    cleaned.push(component);
                }
            }
        }

        Ok(cleaned)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Write,
    Execute,
    Unknown,
}

/// Extract the target file path from a unified diff (the +++ line).
fn extract_patch_file_path(diff: &str) -> Option<String> {
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ ") {
            let path = rest.trim_start_matches("b/").trim();
            if !path.is_empty() && path != "/dev/null" {
                return Some(path.to_string());
            }
        }
    }
    None
}

/// Render a window of file lines with 1-based line numbers, truncating
/// over-long lines so a single minified line can't flood the agent's context.
fn render_window(file_lines: &[&str], start: usize, count: usize) -> String {
    let end = (start + count).min(file_lines.len());
    let mut out = String::new();
    for (i, line) in file_lines.iter().enumerate().take(end).skip(start) {
        let shown: String = if line.chars().count() > 200 {
            let head: String = line.chars().take(200).collect();
            format!("{head}… (line truncated)")
        } else {
            line.to_string()
        };
        out.push_str(&format!("{:>5} | {}\n", i + 1, shown));
    }
    out
}

/// Produce a COMPACT, actionable hint when edit_file's old_string isn't found.
/// Goal: give the agent enough to re-target (the exact current text) without
/// dumping the whole file. Detects whitespace-only mismatches and otherwise
/// shows the single closest-matching region.
fn edit_mismatch_hint(content: &str, old_string: &str, rel_path: &str) -> String {
    let file_lines: Vec<&str> = content.lines().collect();
    let old_lines: Vec<&str> = old_string.lines().collect();
    let n = old_lines.len();

    // 1) Whitespace-only difference: same lines after trimming each line.
    if n > 0 && n <= file_lines.len() {
        let old_trim: Vec<&str> = old_lines.iter().map(|l| l.trim()).collect();
        for i in 0..=(file_lines.len() - n) {
            if (0..n).all(|j| file_lines[i + j].trim() == old_trim[j]) {
                let window = render_window(&file_lines, i, n);
                return format!(
                    "Error: old_string not found in {rel_path}, but the same text exists at lines {}-{} with DIFFERENT whitespace/indentation. \
Copy the exact current text below as your old_string (note the leading spaces):\n{window}",
                    i + 1,
                    i + n
                );
            }
        }
    }

    // 2) Closest region: anchor on the first substantive old line.
    let anchor = old_lines.iter().map(|l| l.trim()).find(|l| l.len() >= 4);
    if let Some(anchor) = anchor {
        let mut best: Option<(usize, usize)> = None; // (line_idx, score)
        for (idx, fl) in file_lines.iter().enumerate() {
            let ft = fl.trim();
            if ft.is_empty() {
                continue;
            }
            let score = if ft.contains(anchor) || anchor.contains(ft) {
                anchor.len().min(ft.len()) + 1000 // strong: substring hit
            } else {
                ft.chars()
                    .zip(anchor.chars())
                    .take_while(|(a, b)| a == b)
                    .count()
            };
            if score > 0 && best.map_or(true, |(_, b)| score > b) {
                best = Some((idx, score));
            }
        }
        if let Some((idx, _)) = best {
            let start = idx.saturating_sub(2);
            let count = (n + 4).min(14);
            let window = render_window(&file_lines, start, count);
            return format!(
                "Error: Could not find old_string in {rel_path}. Closest matching region (lines {}-{}) — re-read and copy the exact current text before editing:\n{window}",
                start + 1,
                (start + count).min(file_lines.len())
            );
        }
    }

    format!(
        "Error: Could not find the specified string in {rel_path}. Re-read the file to get its exact current text before retrying — do not resend the same old_string."
    )
}

/// List the line numbers where a non-unique old_string occurs, so the agent
/// can add surrounding context to disambiguate (compact: numbers only).
fn edit_multimatch_hint(content: &str, old_string: &str, rel_path: &str, count: usize) -> String {
    let first_line = old_string.lines().next().unwrap_or(old_string);
    let mut lines: Vec<usize> = Vec::new();
    for (i, l) in content.lines().enumerate() {
        if l.contains(first_line) {
            lines.push(i + 1);
        }
        if lines.len() >= 12 {
            break;
        }
    }
    let loc = if lines.is_empty() {
        String::new()
    } else {
        format!(" Occurrences near lines: {:?}.", lines)
    };
    format!(
        "Error: Found {count} occurrences of the string in {rel_path}; old_string must be unique.{loc} \
Add surrounding lines to your old_string to make it match exactly one location."
    )
}

/// Build a structured DIFF: result by comparing old and new file content.
/// Format: DIFF:{path}\n+{added} -{removed}\n{context and diff lines}
fn format_edit_diff(rel_path: &str, old_content: &str, new_content: &str) -> String {
    let old_lines: Vec<&str> = old_content.lines().collect();
    let new_lines: Vec<&str> = new_content.lines().collect();

    // Find the first and last differing lines
    let common_prefix = old_lines
        .iter()
        .zip(new_lines.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let old_suffix_start = old_lines.len();
    let new_suffix_start = new_lines.len();
    let common_suffix = old_lines
        .iter()
        .rev()
        .zip(new_lines.iter().rev())
        .take_while(|(a, b)| a == b)
        .take_while(|_| true)
        .count()
        .min(old_suffix_start - common_prefix)
        .min(new_suffix_start - common_prefix);

    let old_changed_end = old_suffix_start - common_suffix;
    let new_changed_end = new_suffix_start - common_suffix;

    let removed = old_changed_end - common_prefix;
    let added = new_changed_end - common_prefix;

    let mut output = format!("DIFF:{}\n+{} -{}\n", rel_path, added, removed);

    // Context lines before (up to 3)
    let ctx_start = common_prefix.saturating_sub(3);
    for i in ctx_start..common_prefix {
        output.push_str(&format!("  {:>4} {}\n", i + 1, new_lines[i]));
    }

    // Removed lines
    for i in common_prefix..old_changed_end {
        output.push_str(&format!("- {:>4} {}\n", i + 1, old_lines[i]));
    }

    // Added lines
    for i in common_prefix..new_changed_end {
        output.push_str(&format!("+ {:>4} {}\n", i + 1, new_lines[i]));
    }

    // Context lines after (up to 3)
    let ctx_end = (new_changed_end + 3).min(new_lines.len());
    for i in new_changed_end..ctx_end {
        output.push_str(&format!("  {:>4} {}\n", i + 1, new_lines[i]));
    }

    output
}

/// Build a structured DIFF: result from a raw unified diff string.
fn format_patch_diff(diff: &str) -> String {
    let file_path = extract_patch_file_path(diff).unwrap_or_else(|| "unknown".to_string());
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut diff_lines = Vec::new();
    let mut in_hunk = false;

    for line in diff.lines() {
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("diff ")
            || line.starts_with("index ")
        {
            continue;
        }
        if !in_hunk {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
            diff_lines.push(format!("+ {}", &line[1..]));
        } else if line.starts_with('-') {
            removed += 1;
            diff_lines.push(format!("- {}", &line[1..]));
        } else if line.starts_with(' ') {
            diff_lines.push(format!("  {}", &line[1..]));
        } else if line.starts_with('\\') {
            // "\ No newline at end of file" — skip
        } else {
            diff_lines.push(format!("  {}", line));
        }
    }

    let mut output = format!("DIFF:{}\n+{} -{}\n", file_path, added, removed);
    // Limit to 50 lines to avoid huge outputs
    for dl in diff_lines.iter().take(50) {
        output.push_str(dl);
        output.push('\n');
    }
    if diff_lines.len() > 50 {
        output.push_str("  ...(truncated)\n");
    }
    output
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{}B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::{edit_mismatch_hint, edit_multimatch_hint, ToolExecutor};
    #[cfg(unix)]
    use super::ToolKind;
    use serde_json::json;

    /// The spawned command really gets a terminal, not a pipe.
    ///
    /// `spawn_command` falls back to piped I/O whenever PTY allocation fails,
    /// and says nothing when it does. So every other test here passes either
    /// way, and a broken PTY path shows up only as `sudo` and `ssh` quietly
    /// refusing to prompt. This asks the child itself: `test -t 1` is true on
    /// a terminal and false on a pipe.
    ///
    /// Written while moving to nix 0.31, where `fcntl` and `dup` changed to
    /// take descriptors rather than integers. Passing a raw fd where a
    /// borrowed one was wanted would have compiled under the old API and
    /// degraded silently under the new one.
    ///
    /// The answer comes back through a file rather than through the PTY
    /// master, and the master is never read. Two earlier versions of this
    /// test hung instead of failing: `read_to_end` on the master waits for
    /// every slave descriptor to close, and the dup'd slaves deliberately do
    /// not carry `FD_CLOEXEC` — that is what lets them survive exec — so any
    /// other process this binary forks between the dup and the spawn inherits
    /// them and holds the slave open. Setting `O_NONBLOCK` on the master did
    /// not help either, so the read stayed blocked past its own deadline. A
    /// file needs none of that to be true, and the thing under test is
    /// whether the child saw a terminal, not whether this test can drain one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_spawned_command_is_given_a_real_terminal() {
        let dir = std::env::temp_dir().join(format!("forge-pty-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let answer = dir.join("saw.txt");
        let executor = ToolExecutor::new(dir.clone());

        let spawned = executor
            .spawn_command(&json!({
                "command": format!(
                    "if test -t 1; then echo ON_A_TERMINAL > {0}; else echo ON_A_PIPE > {0}; fi",
                    answer.display()
                ),
                "working_dir": "."
            }))
            .expect("spawn");

        // Present at all only on the PTY path; the pipe fallback leaves it None,
        // so this alone distinguishes the two before anything is read.
        assert!(
            spawned.pty_master.is_some(),
            "no PTY master, so the pipe fallback was taken"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut saw = String::new();
        while std::time::Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&answer) {
                if text.contains("ON_A") {
                    saw = text;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        // kill_on_drop reaps the shell; nothing here waits on it, because a
        // test should fail on its own deadline rather than wait on a child.
        drop(spawned);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            saw.contains("ON_A_TERMINAL"),
            "the child did not see a terminal on stdout; it reported {saw:?}"
        );
    }

    #[test]
    fn mismatch_hint_detects_whitespace_only_difference() {
        // File indents with 8 spaces; agent's old_string used 4.
        let content = "fn f() {\n        let x = atomicAdd(&c, 1);\n}\n";
        let old = "    let x = atomicAdd(&c, 1);";
        let hint = edit_mismatch_hint(content, old, "k.cu");
        assert!(
            hint.contains("WHITESPACE") || hint.contains("whitespace"),
            "got: {hint}"
        );
        assert!(
            hint.contains("atomicAdd"),
            "should show the real line: {hint}"
        );
        assert!(
            hint.contains("lines 2-2"),
            "should pinpoint the line: {hint}"
        );
    }

    #[test]
    fn mismatch_hint_shows_closest_region_and_is_bounded() {
        let mut content = String::new();
        for i in 0..500 {
            content.push_str(&format!("line number {i} filler\n"));
        }
        content.push_str("    sort_fired_list(fired, n);\n");
        let old = "sort_fired_list_device(fired, n);"; // close but not present
        let hint = edit_mismatch_hint(&content, old, "k.cu");
        assert!(hint.contains("Closest matching region"), "got: {hint}");
        assert!(
            hint.contains("sort_fired_list"),
            "should anchor near the real call: {hint}"
        );
        // Bounded: must NOT dump the whole 500-line file.
        assert!(
            hint.lines().count() < 25,
            "hint must stay compact, got {} lines",
            hint.lines().count()
        );
    }

    #[test]
    fn multimatch_hint_lists_line_numbers() {
        let content = "a();\nx();\nb();\nx();\nc();\n";
        let hint = edit_multimatch_hint(content, "x();", "f.rs", 2);
        assert!(
            hint.contains("must be unique") || hint.contains("unique"),
            "got: {hint}"
        );
        assert!(
            hint.contains('2') && hint.contains('4'),
            "should list occurrence lines: {hint}"
        );
    }

    #[tokio::test]
    async fn read_file_rejects_reversed_line_range() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("sample.txt"), "one\ntwo\nthree\n").expect("write sample");

        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let result = executor
            .execute(
                "read_file",
                &json!({
                    "path": "sample.txt",
                    "start_line": 3,
                    "end_line": 2
                }),
                None,
            )
            .await
            .expect("read_file result");

        assert!(result.contains("Error: Invalid line range"));
        assert!(result.contains("start_line (3) is after end_line (2)"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn custom_tool_loads_and_receives_json_args() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tools_dir = dir.path().join(".agent").join("tools");
        std::fs::create_dir_all(&tools_dir).expect("tools dir");
        std::fs::write(
            tools_dir.join("echo_custom.json"),
            r#"{
              "name": "echo_custom",
              "description": "Echo custom tool args",
              "kind": "read",
              "script": "echo_custom.sh",
              "parameters": {
                "type": "object",
                "properties": {
                  "message": { "type": "string" }
                },
                "required": ["message"]
              }
            }"#,
        )
        .expect("write tool config");
        std::fs::write(
            tools_dir.join("echo_custom.sh"),
            "#!/bin/sh\npython3 -c 'import json,sys; print(json.load(sys.stdin)[\"message\"])'\n",
        )
        .expect("write tool script");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = tools_dir.join("echo_custom.sh");
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(script, perms).unwrap();
        }

        let executor = ToolExecutor::new(dir.path().to_path_buf());
        if cfg!(feature = "bastion") {
            assert_eq!(executor.classify_tool_name("echo_custom"), ToolKind::Unknown);
            assert!(executor.custom_tools.is_empty());
            return;
        }
        assert_eq!(executor.classify_tool_name("echo_custom"), ToolKind::Read);
        assert!(executor
            .tool_definitions()
            .iter()
            .any(|tool| tool.function.name == "echo_custom"));

        let result = executor
            .execute("echo_custom", &json!({ "message": "hello custom" }), None)
            .await
            .expect("custom tool result");

        assert_eq!(result.trim(), "hello custom");
    }

    /// Regression: subagent/direct shell_exec used to block forever on
    /// `.output().await` with no timeout — a hung `sleep`/`rg|head` froze
    /// the parent `delegate_task`. Must return a TIMEOUT result promptly.
    #[cfg(not(feature = "bastion"))]
    #[tokio::test]
    async fn shell_exec_direct_path_times_out_instead_of_hanging() {
        let dir = tempfile::tempdir().expect("tempdir");
        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let started = std::time::Instant::now();
        let result = executor
            .execute(
                "shell_exec",
                &json!({
                    "command": if cfg!(windows) { "ping -n 121 127.0.0.1 > NUL" } else { "sleep 120" },
                    "timeout_secs": 2
                }),
                None,
            )
            .await
            .expect("shell_exec result");
        let elapsed = started.elapsed();
        assert!(
            result.contains("TIMEOUT"),
            "expected TIMEOUT marker, got: {result}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(15),
            "timed-out shell should return quickly, took {elapsed:?}"
        );
        assert!(
            elapsed >= std::time::Duration::from_secs(1),
            "should have waited for the timeout, took {elapsed:?}"
        );
    }

    /// Regression: killing only the outer `sh` left pipeline grandchildren
    /// (`rg | head`, nested sleeps) running. terminate_child must reap the
    /// whole process group — verify no `sleep 300` survivors after timeout.
    #[cfg(unix)]
    #[cfg(not(feature = "bastion"))]
    #[tokio::test]
    async fn shell_exec_timeout_kills_pipeline_grandchildren() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tag = format!("forge-hang-pipe-{}", std::process::id());
        let executor = ToolExecutor::new(dir.path().to_path_buf());

        // Unique argv tag so we can find leaked sleeps without false positives.
        // `sleep 300` is exec'd via env so the tag stays visible in ps.
        let cmd = format!(
            "env FORGE_HANG_TAG={tag} sleep 300 | env FORGE_HANG_TAG={tag} sleep 300"
        );
        let started = std::time::Instant::now();
        let result = executor
            .execute(
                "shell_exec",
                &json!({
                    "command": cmd,
                    "timeout_secs": 2
                }),
                None,
            )
            .await
            .expect("shell_exec result");
        let elapsed = started.elapsed();
        assert!(
            result.contains("TIMEOUT"),
            "expected TIMEOUT, got: {result}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(15),
            "should return quickly after timeout, took {elapsed:?}"
        );

        // Any leaked pipeline member would still show FORGE_HANG_TAG in ps.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let ps = std::process::Command::new("ps")
            .args(["-ax", "-o", "pid=,command="])
            .output()
            .expect("ps");
        let ps_txt = String::from_utf8_lossy(&ps.stdout);
        let leaks: Vec<&str> = ps_txt
            .lines()
            .filter(|l| l.contains(&tag) && !l.contains("ps "))
            .collect();
        assert!(
            leaks.is_empty(),
            "pipeline grandchildren survived terminate_child: {leaks:?}"
        );
    }

    #[cfg(not(feature = "bastion"))]
    #[tokio::test]
    async fn shell_exec_direct_path_still_runs_quick_commands() {
        let dir = tempfile::tempdir().expect("tempdir");
        let executor = ToolExecutor::new(dir.path().to_path_buf());
        let result = executor
            .execute(
                "shell_exec",
                &json!({
                    "command": "echo hang-fix-ok && exit 0",
                    "timeout_secs": 30
                }),
                None,
            )
            .await
            .expect("shell_exec result");
        assert!(result.contains("hang-fix-ok"), "got: {result}");
        assert!(result.contains("Exit code: 0"), "got: {result}");
        assert!(!result.contains("TIMEOUT"), "got: {result}");
    }
}

#[cfg(test)]
mod todo_tests {

    use super::*;
    use serde_json::json;

    fn executor() -> ToolExecutor {
        ToolExecutor::new(std::env::temp_dir())
    }

    async fn todo(ex: &ToolExecutor, args: serde_json::Value) -> String {
        ex.execute("todo_write", &args, None).await.unwrap()
    }

    /// The rendered list is a wire format, not just text for the model.
    ///
    /// Forge IDE's agent panel and the TUI both parse these markers to draw the
    /// list as a checklist, and neither can import this function — they match on
    /// `[x]`, `[~]` and `[ ]` by hand. Changing the markers or the indentation
    /// here silently turns both back into flat grey text, so the exact shape is
    /// pinned. See `todo_rows` in `forge-ide/src/app.rs` and `todo_line` in
    /// `forge-tui-rs/src/app.rs`.
    #[tokio::test]
    async fn the_rendered_list_keeps_the_shape_its_readers_parse() {
        let ex = executor();
        todo(&ex, json!({"action":"add","text":"write the parser"})).await;
        todo(&ex, json!({"action":"add","text":"wire it into the card"})).await;
        todo(&ex, json!({"action":"add","text":"test it"})).await;
        todo(&ex, json!({"action":"update","text":"write the parser","status":"done"})).await;
        todo(&ex, json!({"action":"update","text":"wire it","status":"in_progress"})).await;

        let listed = todo(&ex, json!({"action":"list"})).await;
        assert_eq!(
            listed,
            "Todos (3 items, 1 done):\n  [x] write the parser\n  [~] wire it into the card\n  [ ] test it\n",
            "the format the IDE and TUI parse has changed"
        );
    }

    #[tokio::test]
    async fn completed_work_can_leave_the_list() {
        // It could not before: the only way out was clearing the session, so a
        // long session's list became a record of what had been done rather than
        // a list of what was left.
        let ex = executor();
        todo(&ex, json!({"action":"add","text":"write the parser"})).await;
        todo(&ex, json!({"action":"add","text":"write the tests"})).await;
        todo(&ex, json!({"action":"update","text":"write the parser","status":"done"})).await;

        let out = todo(&ex, json!({"action":"clear_done"})).await;
        assert!(out.starts_with("Removed 1 completed todo."), "got {out:?}");
        assert!(!out.contains("parser"), "the finished item is gone");
        assert!(out.contains("write the tests"), "the unfinished one is not: {out:?}");
    }

    #[tokio::test]
    async fn a_task_is_named_not_numbered() {
        // Nothing to carry between turns: the task's own text is the handle.
        let ex = executor();
        let added = todo(&ex, json!({"action":"add","text":"write the parser"})).await;
        assert_eq!(added, "Added todo: write the parser");
        let listed = todo(&ex, json!({"action":"list"})).await;
        assert!(listed.contains("[ ] write the parser"), "no index in the list: {listed:?}");
    }

    #[tokio::test]
    async fn a_task_can_be_named_by_part_of_itself() {
        // A model referring back several turns later paraphrases or drops a
        // clause; requiring the exact string would make the list unusable.
        let ex = executor();
        todo(&ex, json!({"action":"add","text":"write the recursive descent parser for TOML"})).await;
        let out = todo(&ex, json!({"action":"update","text":"recursive descent","status":"done"})).await;
        assert!(out.starts_with("Updated → done:"), "got {out:?}");
    }

    #[tokio::test]
    async fn an_ambiguous_name_is_refused_rather_than_guessed() {
        // Marking the wrong task done is worse than failing to mark one.
        let ex = executor();
        todo(&ex, json!({"action":"add","text":"write the parser"})).await;
        todo(&ex, json!({"action":"add","text":"write the parser tests"})).await;
        let out = todo(&ex, json!({"action":"update","text":"write the parser","status":"done"})).await;
        assert!(out.starts_with("Error:") && out.contains("matches 2 todos"), "got {out:?}");
        let listed = todo(&ex, json!({"action":"list"})).await;
        assert!(!listed.contains("[x]"), "nothing may have been marked: {listed:?}");
    }

    #[tokio::test]
    async fn naming_a_task_that_is_not_there_shows_the_ones_that_are() {
        // So the model can correct itself in one step instead of guessing.
        let ex = executor();
        todo(&ex, json!({"action":"add","text":"write the parser"})).await;
        let out = todo(&ex, json!({"action":"update","text":"paint the shed","status":"done"})).await;
        assert!(out.starts_with("Error: No todo matching"), "got {out:?}");
        assert!(out.contains("write the parser"), "the real list is shown: {out:?}");
    }

    #[tokio::test]
    async fn the_same_task_is_not_added_twice() {
        // The text is the identifier, so a duplicate would be unreachable.
        let ex = executor();
        todo(&ex, json!({"action":"add","text":"write the parser"})).await;
        let out = todo(&ex, json!({"action":"add","text":"Write The Parser"})).await;
        assert!(out.starts_with("Already on the list:"), "got {out:?}");
        let listed = todo(&ex, json!({"action":"list"})).await;
        assert!(listed.starts_with("Todos (1 items"), "got {listed:?}");
    }

    #[tokio::test]
    async fn the_list_says_how_much_of_it_is_finished() {
        // So the agent can see when the list is worth pruning.
        let ex = executor();
        todo(&ex, json!({"action":"add","text":"a task"})).await;
        todo(&ex, json!({"action":"add","text":"b task"})).await;
        todo(&ex, json!({"action":"update","text":"a task","status":"done"})).await;
        let out = todo(&ex, json!({"action":"list"})).await;
        assert!(out.starts_with("Todos (2 items, 1 done):"), "got {out:?}");
    }

    #[tokio::test]
    async fn clearing_a_list_with_nothing_finished_removes_nothing() {
        let ex = executor();
        todo(&ex, json!({"action":"add","text":"a task"})).await;
        let out = todo(&ex, json!({"action":"clear_done"})).await;
        assert!(out.starts_with("Removed 0 completed todos."), "got {out:?}");
        assert!(out.contains("a task"));
    }
}

#[cfg(test)]
mod scratchpad_approval_tests {
    use super::ToolExecutor;
    use crate::tools::scratchpad::Scratchpad;
    use serde_json::json;

    /// A workspace and a lab that are genuinely different directories.
    fn executor_with_lab() -> (ToolExecutor, tempfile::TempDir, tempfile::TempDir) {
        let workspace = tempfile::tempdir().expect("tempdir");
        let lab = tempfile::tempdir().expect("tempdir");
        let mut ex = ToolExecutor::new(workspace.path().to_path_buf());
        ex.set_scratchpad(Some(Scratchpad::at(lab.path().to_path_buf())));
        (ex, workspace, lab)
    }

    #[test]
    fn a_write_into_the_lab_is_exempt() {
        let (ex, _ws, lab) = executor_with_lab();
        let path = lab.path().join("probe.py");
        assert!(ex.writes_only_to_scratchpad(
            "write_file",
            &json!({ "path": path.to_string_lossy(), "content": "print()" })
        ));
        assert!(ex.writes_only_to_scratchpad(
            "edit_file",
            &json!({ "path": lab.path().join("deep/notes.md").to_string_lossy() })
        ));
    }

    /// The exemption must not reach the user's project — that is the whole
    /// distinction it exists to draw.
    #[test]
    fn a_write_into_the_workspace_is_not_exempt() {
        let (ex, ws, _lab) = executor_with_lab();
        assert!(!ex.writes_only_to_scratchpad(
            "write_file",
            &json!({ "path": ws.path().join("src/main.rs").to_string_lossy() })
        ));
        // Relative paths resolve against the workspace, not the lab.
        assert!(!ex.writes_only_to_scratchpad("write_file", &json!({ "path": "src/main.rs" })));
        assert!(!ex.writes_only_to_scratchpad("write_file", &json!({ "path": "/etc/hosts" })));
    }

    /// A path that starts inside the lab as text but climbs out of it.
    #[test]
    fn escaping_the_lab_is_not_exempt() {
        let (ex, _ws, lab) = executor_with_lab();
        let escape = lab.path().join("../../etc/passwd");
        assert!(!ex.writes_only_to_scratchpad(
            "write_file",
            &json!({ "path": escape.to_string_lossy() })
        ));
    }

    /// `apply_patch` names its files inside the diff and can carry several at
    /// once, so it is approved the way it always was.
    #[test]
    fn only_single_path_writes_are_exempt() {
        let (ex, _ws, lab) = executor_with_lab();
        let inside = json!({ "path": lab.path().join("x.rs").to_string_lossy() });
        assert!(!ex.writes_only_to_scratchpad("apply_patch", &inside));
        assert!(!ex.writes_only_to_scratchpad("shell_exec", &inside));
        // Nothing recognisable as a path: prompt rather than guess.
        assert!(!ex.writes_only_to_scratchpad("write_file", &json!({ "content": "x" })));
    }

    /// With no lab, nothing is exempt — the agent behaves as it did before.
    #[test]
    fn without_a_lab_nothing_is_exempt() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let ex = ToolExecutor::new(workspace.path().to_path_buf());
        assert!(ex.scratchpad().is_none());
        assert!(!ex.writes_only_to_scratchpad(
            "write_file",
            &json!({ "path": std::env::temp_dir().join("anything").to_string_lossy() })
        ));
    }
}
#[cfg(test)]
mod tool_classification_coverage {
    use super::*;

    /// Every tool offered to the model must be classified.
    ///
    /// `ToolKind::Unknown` requires approval on every call, even in
    /// auto-accept — a correct default for a tool nobody has thought about,
    /// and a trap for one that was just added. `remember` and `forget` landed
    /// in it, which would have meant an approval prompt per note.
    #[test]
    fn no_model_facing_tool_is_unclassified() {
        let internal = ["enter_plan_mode", "write_plan", "exit_plan_mode", "ask_question"];
        let mut unclassified = Vec::new();
        for def in crate::tools::definitions::get_tool_definitions() {
            let name = def.function.name.as_str();
            if internal.contains(&name) {
                continue;
            }
            if ToolExecutor::classify_tool(name) == ToolKind::Unknown {
                unclassified.push(name.to_string());
            }
        }
        assert!(
            unclassified.is_empty(),
            "these tools are offered to the model and fall to ToolKind::Unknown, \
             so they ask for approval on every call even in auto-accept: {unclassified:?}"
        );
    }
}

/// Where the repository stands, which `workspace_status` reports when asked.
#[cfg(test)]
mod repo_position_tests {
    /// Silence when there is nothing to report. A line claiming all is well on
    /// every call is a line people stop reading, and then it is absent when it
    /// matters.
    #[test]
    fn a_clean_checkout_has_no_position_line() {
        assert_eq!(crate::tools::executor::repo_position_line(0, 0, "origin/main"), None);
    }

    /// The failure this exists for: work described as finished while it has
    /// never left the machine.
    #[test]
    fn local_only_commits_are_named_with_their_upstream() {
        let line = crate::tools::executor::repo_position_line(3, 0, "origin/main").expect("something to say");
        assert!(line.contains("3 commits not pushed"), "{line}");
        assert!(line.contains("origin/main"), "it did not say where: {line}");
        assert!(line.contains("not delivered"), "it did not say why it matters: {line}");
    }

    #[test]
    fn one_commit_is_singular() {
        let line = crate::tools::executor::repo_position_line(1, 0, "origin/main").unwrap();
        assert!(line.contains("1 commit not"), "{line}");
        assert!(!line.contains("1 commits"), "{line}");
    }

    #[test]
    fn uncommitted_changes_are_counted_too() {
        let line = crate::tools::executor::repo_position_line(0, 2, "origin/main").unwrap();
        assert!(line.contains("2 files with uncommitted"), "{line}");
        assert!(!line.contains("not pushed"), "nothing is unpushed: {line}");
    }

    #[test]
    fn both_conditions_appear_together() {
        let line = crate::tools::executor::repo_position_line(2, 5, "origin/trunk").unwrap();
        assert!(line.contains("2 commits not pushed to origin/trunk"), "{line}");
        assert!(line.contains("5 files with uncommitted changes"), "{line}");
    }
}
