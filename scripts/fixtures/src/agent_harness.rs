//! Driving the real `forge-agent --headless` from a fixture home.
//!
//! Shared by the compaction harnesses, which both need the same thing: a
//! throwaway `HOME`, a config pointing at a live endpoint, and a way to send a
//! message and wait for the turn to end.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One frame of the agent's JSON-newline protocol, as text.
///
/// Kept as the raw line rather than parsed: these harnesses only ever ask
/// "what kind of frame is this" and "does it contain this string", and a JSON
/// parser is a dependency this crate does not have.
#[derive(Clone)]
pub struct Frame {
    pub kind: String,
    pub line: String,
}

impl Frame {
    fn from_line(line: &str) -> Frame {
        // `"type":"done"`, with or without spaces around the colon.
        let kind = field(line, "type").unwrap_or_else(|| "unparseable".to_string());
        Frame { kind, line: line.to_string() }
    }
}

/// The string value of a top-level JSON field, found by scanning.
pub fn field(line: &str, name: &str) -> Option<String> {
    let needle = format!("\"{name}\"");
    let at = line.find(&needle)?;
    let rest = &line[at + needle.len()..];
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => break,
            },
            other => out.push(other),
        }
    }
    None
}

pub struct Agent {
    child: Child,
    stdin: ChildStdin,
    frames: Arc<Mutex<Vec<Frame>>>,
}

impl Agent {
    pub fn start(home: &Path, binary: &Path) -> Result<Agent, String> {
        let workspace = home.join("workspace");
        std::fs::create_dir_all(&workspace).map_err(|e| e.to_string())?;
        for args in [
            vec!["init", "--quiet"],
            vec!["config", "user.email", "harness@forge.invalid"],
            vec!["config", "user.name", "Compaction harness"],
        ] {
            let _ = Command::new("git").args(&args).current_dir(&workspace).status();
        }

        let stderr = std::fs::File::create(home.join("stderr.log")).map_err(|e| e.to_string())?;
        let mut child = Command::new(binary)
            .arg("--headless")
            .current_dir(&workspace)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local").join("share"))
            .env("FORGE_CONFIG_FILE", home.join(".config/forge/config.toml"))
            .env("FORGE_NO_AUTO_VERSION_CHECK", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr))
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", binary.display()))?;

        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let frames: Arc<Mutex<Vec<Frame>>> = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&frames);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(mut held) = collected.lock() {
                    held.push(Frame::from_line(&line));
                }
            }
        });

        Ok(Agent { child, stdin, frames })
    }

    pub fn send(&mut self, content: &str) {
        let escaped = content
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        let frame = format!("{{\"type\":\"send_message\",\"content\":\"{escaped}\"}}\n");
        let _ = self.stdin.write_all(frame.as_bytes());
        let _ = self.stdin.flush();
    }

    pub fn frame_count(&self) -> usize {
        self.frames.lock().map(|f| f.len()).unwrap_or(0)
    }

    /// The first frame of one of `kinds` at index >= `after`.
    ///
    /// `after` matters, and its absence was a real defect in the harness this
    /// replaces: the scan started at zero every call, so once any `done` had
    /// arrived it returned that same frame instantly for every later turn.
    /// Twenty messages went out without waiting for any of them, and the
    /// context figure reported was turn one's, read twenty times.
    pub fn wait_for(&self, kinds: &[&str], timeout: Duration, after: usize) -> Option<Frame> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(held) = self.frames.lock() {
                for frame in held.iter().skip(after) {
                    if kinds.contains(&frame.kind.as_str()) {
                        return Some(frame.clone());
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    pub fn transcript(&self) -> String {
        self.frames
            .lock()
            .map(|f| f.iter().map(|x| x.line.clone()).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }

    pub fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Write the fixture config for a live endpoint.
pub fn write_config(
    home: &Path,
    base_url: &str,
    model: &str,
    api_key: &str,
    window: u32,
    endpoint_type: &str,
    name: &str,
) -> Result<(), String> {
    let dir = home.join(".config/forge");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let text = format!(
        "[models]\n\
         default = \"{name}\"\n\
         [[models.endpoints]]\n\
         name = \"{name}\"\n\
         base_url = \"{base_url}\"\n\
         model_id = \"{model}\"\n\
         max_context_tokens = {window}\n\
         max_output_tokens = 4096\n\
         request_timeout_secs = 180\n\
         endpoint_type = \"{endpoint_type}\"\n\
         api_key = \"{api_key}\"\n\
         [agent]\n\
         thinking_mode = false\n\
         auto_approve_reads = true\n\
         auto_approve_writes = false\n\
         max_history_messages = 500\n\
         context_strategy = \"compaction\"\n\
         compact_at_percent = 80\n"
    );
    std::fs::write(dir.join("config.toml"), text).map_err(|e| e.to_string())
}

/// The session log's text, for reading a summary back out of it.
pub fn session_log(home: &Path) -> Option<String> {
    let sessions = home.join("workspace/.forge/sessions");
    let entries = std::fs::read_dir(sessions).ok()?;
    for entry in entries.filter_map(Result::ok) {
        let log = entry.path().join("conversation.jsonl");
        if log.exists() {
            return std::fs::read_to_string(log).ok();
        }
    }
    None
}

/// Everything after the last recorded compaction — which is what a resumed
/// session would start from, and therefore the only text whose contents
/// matter for whether a resume knows anything.
pub fn summary_after_compaction(log: &str) -> Option<String> {
    let at = log.rfind("compaction_commit")?;
    let line_start = log[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
    Some(log[line_start..].to_string())
}

/// Locate the agent binary built from this workspace.
pub fn agent_binary(repo: &Path) -> Option<PathBuf> {
    for candidate in ["target/release/forge-agent", "target/debug/forge-agent"] {
        let path = repo.join(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}
