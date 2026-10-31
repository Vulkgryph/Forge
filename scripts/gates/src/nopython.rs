//! Nothing published from this repository is Python.
//!
//! Not a style preference. `python3` was a hard install-time dependency: the
//! Linux installer aborted without it, listed it among the packages to
//! apt-get, and wrote the config with it — so a Rust toolchain could not be
//! installed without an interpreter. The release gates needed one to decide
//! whether a release was fit to ship, in CI and in a pre-push hook.
//!
//! All of it is Rust or POSIX shell now, and this keeps it that way. A gate is
//! cheaper than remembering.
//!
//! What this does not object to: the agent *supporting* Python. Recognising
//! `python3` as an interactive REPL, and the `debugpy` DAP adapter, are
//! features for whoever is writing Python in the editor — they are not this
//! repository depending on one. So source files are exempt and scripts,
//! workflows and manifests are not.

use std::path::Path;

use crate::util;

/// Suffixes whose contents are the product rather than the plumbing. A Rust
/// file naming `python3` is describing something it supports.
const PRODUCT: [&str; 4] = [".rs", ".md", ".ps1", ".toml"];

pub fn run(repo: &Path) -> i32 {
    let mut bad: Vec<String> = Vec::new();

    for path in util::tracked_files(repo) {
        if path.contains("/vendor/") || path.starts_with("vendor/") {
            continue;
        }
        if path.ends_with(".py") {
            bad.push(format!("{path}: a Python file"));
            continue;
        }
        if PRODUCT.iter().any(|s| path.ends_with(s)) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(repo.join(&path)) else { continue };
        for (n, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            // A comment explaining that the interpreter is no longer needed is
            // not a use of it.
            if trimmed.starts_with('#') {
                continue;
            }
            if invokes_python(line) {
                bad.push(format!("{path}:{}: {}", n + 1, line.trim()));
            }
        }
    }

    for b in &bad {
        println!("::error::Python in the repository: {b}");
    }
    if !bad.is_empty() {
        println!(
            "Installing Forge must not require an interpreter, and a gate must not \
             need one to run. Write it in Rust (scripts/gates, scripts/fixtures) or \
             in POSIX shell."
        );
        return 1;
    }
    println!("no Python: nothing tracked is a .py file, and no script or workflow calls one");
    0
}

/// `python` or `python3` as a command, not as part of a longer word.
fn invokes_python(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut from = 0;
    while let Some(rel) = line[from..].find("python") {
        let start = from + rel;
        from = start + 1;
        let before_ok = start == 0 || {
            let b = bytes[start - 1];
            !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.' || b == b'/')
        };
        let mut end = start + "python".len();
        if bytes.get(end) == Some(&b'3') {
            end += 1;
        }
        let after_ok = bytes
            .get(end)
            .map(|b| !(b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-' || *b == b'.'))
            .unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::invokes_python;

    #[test]
    fn catches_an_invocation() {
        assert!(invokes_python("python3 scripts/thing.py"));
        assert!(invokes_python("    python3 - <<'PY'"));
        assert!(invokes_python("if ! python3 \"$CHECKER\"; then"));
        assert!(invokes_python("command -v python >/dev/null"));
    }

    /// These are the ones that would make the gate cry wolf, which is how a
    /// gate gets switched off rather than fixed.
    #[test]
    fn leaves_words_that_merely_contain_it_alone() {
        assert!(!invokes_python("pythonic style is not a dependency"));
        assert!(!invokes_python("/usr/lib/python3.12/site-packages"), "a path, not a call");
        assert!(!invokes_python("python-dev"), "a package name fragment");
        assert!(!invokes_python("mypython3"));
        assert!(!invokes_python(""));
    }
}
