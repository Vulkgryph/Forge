//! Running the tools a release already depends on, and reading their output.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Stdout of a command as text, or `None` if it could not be run or failed.
pub fn output(program: &str, args: &[&str], cwd: &Path) -> Option<String> {
    let done = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    if !done.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&done.stdout).into_owned())
}

/// Stdout as raw bytes, for `git cat-file --batch`.
///
/// Bytes throughout on purpose: a blob is bytes, and decoding the whole batch
/// as text would corrupt every binary one and shift the offsets the headers'
/// sizes refer to.
pub fn output_bytes(program: &str, args: &[&str], cwd: &Path, stdin: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    {
        let mut pipe = child.stdin.take()?;
        pipe.write_all(stdin).ok()?;
    }
    let done = child.wait_with_output().ok()?;
    if !done.status.success() {
        return None;
    }
    Some(done.stdout)
}

/// The repository root, from git rather than from this file's location.
pub fn repo_root() -> PathBuf {
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match output("git", &["rev-parse", "--show-toplevel"], &here) {
        Some(text) => PathBuf::from(text.trim()),
        None => here,
    }
}

/// Tracked files, NUL-separated so a path with a newline in it cannot split.
pub fn tracked_files(repo: &Path) -> Vec<String> {
    let Some(raw) = output("git", &["ls-files", "-z"], repo) else {
        return Vec::new();
    };
    raw.split('\0').filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// `version` out of a crate's Cargo.toml, read by line as the manifest's own
/// first `version =` key — enough for this, and no TOML parser.
pub fn crate_version(repo: &Path, crate_dir: &str) -> Option<String> {
    let text = std::fs::read_to_string(repo.join(crate_dir).join("Cargo.toml")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("version") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                return Some(rest.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

/// Whether any component of `path` is one of `dirs`.
pub fn has_component(path: &str, dirs: &[&str]) -> bool {
    path.split('/').any(|part| dirs.contains(&part))
}

/// The final path component.
pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
