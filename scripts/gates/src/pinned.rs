//! Fail if a version literal would reach somebody — printed in documentation,
//! or sent on the wire as a user agent.
//!
//! Two examples were announcing 0.5.0 at 0.5.2, which is a lie told to the
//! sites least able to check it. Build it from `CARGO_PKG_VERSION`, or write
//! `<version>`.
//!
//! What this must NOT flag, because the first version of this check did, and
//! that is how a check gets switched off rather than fixed:
//!
//!   * dated CHANGELOG entries, which are history and are supposed to name the
//!     version they shipped in
//!   * comments and doc comments, which illustrate the format
//!   * test fixtures, which need a concrete string to parse

use std::path::Path;

use crate::util;

const PRODUCTS: [&str; 4] = ["search", "agent", "ide", "tui"];

/// `forge-<product>/<major>.<minor>.<patch>` anywhere in the line, and where.
///
/// Hand-matched rather than by regex: the shape is fixed, and this crate
/// carries no dependencies.
fn pinned_at(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut from = 0;
    while let Some(rel) = line[from..].find("forge-") {
        let start = from + rel;
        let after = start + "forge-".len();
        from = after;
        let Some(product) = PRODUCTS.iter().find(|p| line[after..].starts_with(**p)) else {
            continue;
        };
        let mut at = after + product.len();
        if bytes.get(at) != Some(&b'/') {
            continue;
        }
        at += 1;
        // Three dot-separated runs of digits.
        let mut groups = 0;
        loop {
            let digits_start = at;
            while at < bytes.len() && bytes[at].is_ascii_digit() {
                at += 1;
            }
            if at == digits_start {
                break;
            }
            groups += 1;
            if groups == 3 {
                return Some(start);
            }
            if bytes.get(at) == Some(&b'.') {
                at += 1;
            } else {
                break;
            }
        }
    }
    None
}

pub fn run(repo: &Path) -> i32 {
    let mut bad: Vec<String> = Vec::new();

    for path in util::tracked_files(repo) {
        if path.ends_with("CHANGELOG.md") || path.contains("/vendor/") || path.starts_with("vendor/")
        {
            continue;
        }
        let is_md = path.ends_with(".md");
        let is_rs = path.ends_with(".rs");
        if !is_md && !is_rs {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(repo.join(&path)) else {
            continue;
        };
        // Once a `#[cfg(test)]` is seen, the rest of the file is fixtures. The
        // Python this replaces behaved the same way — it never came back out of
        // the test module — and the rule is kept rather than improved so the
        // two cannot disagree about what is an offence.
        let mut in_tests = false;
        for (n, line) in text.lines().enumerate() {
            if is_rs {
                if line.contains("#[cfg(test)]") {
                    in_tests = true;
                }
                if in_tests {
                    continue;
                }
                if line.trim_start().starts_with("//") {
                    continue;
                }
            }
            if pinned_at(line).is_some() {
                bad.push(format!("{}:{}: {}", path, n + 1, line.trim()));
            }
        }
    }

    for b in &bad {
        println!("::error::pinned version: {b}");
    }
    if !bad.is_empty() {
        println!("build it from CARGO_PKG_VERSION, or write <version>");
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::pinned_at;

    #[test]
    fn matches_a_real_pin() {
        assert!(pinned_at("User-Agent: forge-search/0.5.0").is_some());
        assert!(pinned_at("see forge-agent/1.0.12 for details").is_some());
        assert!(pinned_at("forge-ide/10.20.30").is_some());
        assert!(pinned_at("forge-tui/0.7.0").is_some());
    }

    /// The placeholder form is the fix this check tells people to apply, so
    /// flagging it would make the fix fail the check.
    #[test]
    fn leaves_the_placeholder_and_near_misses_alone() {
        assert!(pinned_at("User-Agent: forge-search/<version>").is_none());
        assert!(pinned_at("forge-search/0.5").is_none(), "two components is not a pin");
        assert!(pinned_at("forge-unknown/0.5.0").is_none(), "not one of ours");
        assert!(pinned_at("forge-agent 0.5.0").is_none(), "no slash");
        assert!(pinned_at("forge-agent/").is_none());
        assert!(pinned_at("").is_none());
    }

    /// Two candidates on one line, the first a near miss: scanning must carry
    /// on past it rather than stop at the first `forge-`.
    #[test]
    fn finds_a_pin_after_a_near_miss() {
        assert!(pinned_at("forge-agent/x and forge-ide/0.1.2").is_some());
    }
}
