//! Every relative link in the documentation must point at something that is
//! there.
//!
//! Was an inline script inside `scripts/preflight.sh`, which meant the rule
//! lived in one place and was runnable only through that one entry point.

use std::path::Path;

use crate::util;

/// The link targets in a markdown document: the `…` of `](…)`, minus URLs and
/// minus any `#fragment`.
fn relative_targets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(rel) = text[at..].find("](") {
        let open = at + rel + 2;
        let Some(close_rel) = text[open..].find(')') else { break };
        let close = open + close_rel;
        let target = text[open..close].trim();
        at = close + 1;
        if target.is_empty()
            || target.starts_with("http://")
            || target.starts_with("https://")
            || target.starts_with("mailto:")
            || target.starts_with('#')
        {
            continue;
        }
        // A fragment names a heading inside the target, not a file.
        let path = target.split('#').next().unwrap_or(target).trim();
        if path.is_empty() {
            continue;
        }
        out.push(path.to_string());
    }
    out
}

/// Resolve `target` against the directory of `from`, collapsing `.` and `..`
/// without touching the filesystem.
fn resolve(from: &str, target: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let base = match from.rfind('/') {
        Some(i) => &from[..i],
        None => "",
    };
    for part in base.split('/').chain(target.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

pub fn run(repo: &Path) -> i32 {
    let mut dead: Vec<String> = Vec::new();

    for path in util::tracked_files(repo) {
        if !path.ends_with(".md") || path.contains("/vendor/") || path.starts_with("vendor/") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(repo.join(&path)) else {
            continue;
        };
        for target in relative_targets(&text) {
            let resolved = resolve(&path, &target);
            if !repo.join(&resolved).exists() {
                dead.push(format!("{path} -> {target}"));
            }
        }
    }

    for d in &dead {
        println!("{d}");
    }
    if !dead.is_empty() {
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::{relative_targets, resolve};

    #[test]
    fn collects_only_relative_targets() {
        let text = "see [a](CONFIG.md), [b](https://example.com), [c](mailto:x@y.z), \
                    [d](../other/file.md#section), [e](#anchor-only)";
        assert_eq!(
            relative_targets(text),
            vec!["CONFIG.md".to_string(), "../other/file.md".to_string()]
        );
    }

    #[test]
    fn resolves_against_the_documents_directory() {
        assert_eq!(resolve("forge-ide/README.md", "../forge-agent/"), "forge-agent");
        assert_eq!(resolve("README.md", "CONFIGURATION.md"), "CONFIGURATION.md");
        assert_eq!(resolve("a/b/c.md", "./d.md"), "a/b/d.md");
        assert_eq!(resolve("a/b/c.md", "../../top.md"), "top.md");
    }
}
