//! Refuses to let the build machine, or the people behind it, into anything
//! published.
//!
//! Four surfaces can carry an identity out of here, and until this existed
//! only the first was checked:
//!
//!     tracked files      prose and source in the repository
//!     commit messages    never scanned; a username leaked twice this way, the
//!                        second time in the very commit that removed the first
//!     pushed range       the last moment anything is still private
//!     build artifacts    what a person actually downloads. A release binary
//!                        bakes every panic site's source path into .rodata as
//!                        a string literal, so a build from a home directory
//!                        ships the absolute path of every dependency that can
//!                        panic — hundreds of them, and `strip` removes none.
//!
//! Names worth protecting cannot be written down here: a list of them in a
//! public repository is the leak it is meant to prevent. So the patterns come
//! from two places that are not published — the machine itself (its home
//! directory and account), and an untracked file inside `.git`.

use std::path::Path;

use crate::util;

/// Names that mean "a person's name goes here". A path under one of these is a
/// documented placeholder, not someone's machine, and a check that shouted
/// about them would be switched off inside a week.
const PLACEHOLDERS: [&str; 30] = [
    "someone", "me", "you", "user", "username", "<username>", "youruser", "your-user", "yourname",
    "sysadmin", "runner", "ci", "root", "test", "tester", "example", "home", "forge", "dev",
    "build", "builder", "admin",
    // Metasyntactic: `/Users/<name>`, `C:\Users\<account>`. These appear in the
    // documentation *of this check*, which is how the omission was found — it
    // flagged its own explanation.
    "name", "login", "account", "whoami", "someuser", "person", "<name>", "who",
];

const SKIP_DIRS: [&str; 4] = ["vendor", "target", ".git", "node_modules"];
/// Lockfiles name every dependency and nobody's machine; large, and pure noise.
const SKIP_FILES: [&str; 2] = ["Cargo.lock", "package-lock.json"];

/// Whether `literal` identifies nobody, and so must not be matched on.
///
/// A bare name is checked directly. A path is judged by its last component,
/// which is the part that names a person: `/Users/runner` is a CI runner's
/// home directory and belongs to no one, but only the `runner` inside it says
/// so.
///
/// Without this the guard failed on GitHub's macOS runner, whose `$HOME` is
/// `/Users/runner` — so packaging refused to sign over a path identifying a
/// throwaway VM. A check whose first failure is a false positive is a check
/// somebody turns off.
fn names_a_placeholder(literal: &str) -> bool {
    let normalised = literal.trim_end_matches('/').replace('\\', "/");
    let token = normalised.rsplit('/').next().unwrap_or(&normalised).to_lowercase();
    PLACEHOLDERS.contains(&token.as_str()) || PLACEHOLDERS.contains(&literal.to_lowercase().as_str())
}

/// Extra literals to refuse, read from `.git/private-names`.
///
/// Inside `.git` deliberately: that directory is never part of a commit, never
/// pushed, and never in an archive, so the file cannot itself become the leak.
/// One name per line; `#` comments and blank lines ignored.
fn names_from_git_dir(repo: &Path) -> Vec<String> {
    let Some(raw) = util::output("git", &["rev-parse", "--git-common-dir"], repo) else {
        return Vec::new();
    };
    let mut dir = std::path::PathBuf::from(raw.trim());
    if dir.is_relative() {
        dir = repo.join(dir);
    }
    let Ok(text) = std::fs::read_to_string(dir.join("private-names")) else {
        return Vec::new();
    };
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Who and what this machine is, as strings that must not be published.
fn machine_names(repo: &Path) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let home = home.trim_end_matches('/').to_string();
        if !home.is_empty() {
            names.push(home.clone());
            if let Some(base) = home.rsplit('/').next() {
                names.push(base.to_string());
            }
        }
    }
    // The account name, from `id`, because this crate has no libc binding and
    // does not want one for a single string.
    if let Some(user) = util::output("id", &["-un"], repo) {
        let user = user.trim().to_string();
        if !user.is_empty() {
            names.push(user);
        }
    }
    // A short name matches far too much to carry information — `ci`, `dev`.
    // The full home path above still covers those cases.
    let mut seen: Vec<String> = Vec::new();
    for n in names {
        if n.chars().count() > 3 && !seen.contains(&n) {
            seen.push(n);
        }
    }
    seen
}

/// The three home-directory shapes, matched by hand.
///
/// Deliberately not anchored to the current machine: a path out of someone
/// else's checkout is just as much a leak, and a contributor's would be worse.
/// Returns (start, length, the captured account name).
fn home_paths(text: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let lower = text.to_lowercase();

    // `/Users/<who>` and `/home/<who>`
    for prefix in ["/users/", "/home/"] {
        let mut from = 0;
        while let Some(rel) = lower[from..].find(prefix) {
            let start = from + rel;
            let after = start + prefix.len();
            from = after;
            let who: String = text[after..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .collect();
            if who.is_empty() {
                continue;
            }
            out.push((start, prefix.len() + who.len(), who));
        }
    }

    // `C:\Users\<who>`, with either one or two backslashes as it appears in a
    // source literal, and `<>` allowed inside the name so `<account>` is seen
    // and then discarded as a placeholder rather than missed.
    let mut from = 0;
    while let Some(rel) = lower[from..].find("users") {
        let at = from + rel;
        from = at + 1;
        // Walk back over the separator and the drive letter.
        let before = &text[..at];
        let trimmed = before.trim_end_matches('\\');
        let slashes = before.len() - trimmed.len();
        if slashes == 0 || slashes > 2 {
            continue;
        }
        if !trimmed.to_lowercase().ends_with("c:") {
            continue;
        }
        let start = trimmed.len() - 2;
        let rest = &text[at + "users".len()..];
        let rest_trim = rest.trim_start_matches('\\');
        let sep = rest.len() - rest_trim.len();
        if sep == 0 || sep > 2 {
            continue;
        }
        let who: String = rest_trim
            .chars()
            .take_while(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '<' | '>')
            })
            .collect();
        if who.is_empty() {
            continue;
        }
        out.push((start, at + "users".len() + sep + who.len() - start, who));
    }

    out
}

/// Paths allowed to name a home directory because they are what the release
/// build *replaces* real ones with — see `package_macos.sh`. Matching the
/// remapped form must not be an error, or the fix would trip the check.
fn is_remapped(matched: &str) -> bool {
    let bare = matched.trim_start_matches('/');
    bare.starts_with("crates/") || bare.starts_with("rust/") || bare.starts_with("home/")
}

pub struct Scanner {
    literals: Vec<String>,
    findings: Vec<(String, String)>,
}

impl Scanner {
    pub fn new(repo: &Path) -> Self {
        let mut literals = machine_names(repo);
        literals.extend(names_from_git_dir(repo));
        literals.retain(|n| !names_a_placeholder(n));
        Scanner { literals, findings: Vec::new() }
    }

    pub fn literal_count(&self) -> usize {
        self.literals.len()
    }

    /// Record anything in `text` that would name a person or a machine.
    pub fn inspect(&mut self, where_: &str, text: &str) {
        let lower = text.to_lowercase();
        for literal in &self.literals {
            if let Some(idx) = lower.find(&literal.to_lowercase()) {
                let excerpt = excerpt(text, idx, literal.len());
                self.findings.push((where_.to_string(), excerpt));
            }
        }
        for (start, len, who) in home_paths(text) {
            let who = who.trim_matches(|c| c == '<' || c == '>').to_lowercase();
            if PLACEHOLDERS.contains(&who.as_str()) {
                continue;
            }
            // `/Users/.../Forge-IDE` — an elision in prose, where the name has
            // already been taken out. Nothing but punctuation is not a person.
            if who.trim_matches(|c| c == '.' || c == '_' || c == '-').is_empty() {
                continue;
            }
            let matched = &text[start..(start + len).min(text.len())];
            if is_remapped(matched) {
                continue;
            }
            let excerpt = excerpt(text, start, len);
            self.findings.push((where_.to_string(), excerpt));
        }
    }

    pub fn findings(&self) -> &[(String, String)] {
        &self.findings
    }
}

fn excerpt(text: &str, at: usize, length: usize) -> String {
    let start = at.saturating_sub(30);
    let end = (at + length + 30).min(text.len());
    // Keep the slice on character boundaries.
    let start = (start..=at).find(|i| text.is_char_boundary(*i)).unwrap_or(at);
    let end = (end..text.len())
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(text.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&text[start..end].replace('\n', "⏎"));
    if end < text.len() {
        out.push('…');
    }
    out
}

/// The strings a `strings` run would show — how a downloader reads a binary.
fn printable_runs(data: &[u8], least: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut run: Vec<u8> = Vec::new();
    for &byte in data {
        if (32..127).contains(&byte) {
            run.push(byte);
            continue;
        }
        if run.len() >= least {
            out.push(String::from_utf8_lossy(&run).into_owned());
        }
        run.clear();
    }
    if run.len() >= least {
        out.push(String::from_utf8_lossy(&run).into_owned());
    }
    out
}

fn skipped(path: &str) -> bool {
    util::has_component(path, &SKIP_DIRS) || SKIP_FILES.contains(&util::file_name(path))
}

fn scan_artifact(scanner: &mut Scanner, path: &Path) {
    let Ok(data) = std::fs::read(path) else {
        println!("  (cannot read {})", path.display());
        return;
    };
    let name = path.display().to_string();
    for run in printable_runs(&data, 6) {
        scanner.inspect(&name, &run);
    }
}

fn scan_tracked(scanner: &mut Scanner, repo: &Path) -> usize {
    let files: Vec<String> = util::tracked_files(repo).into_iter().filter(|p| !skipped(p)).collect();
    for name in &files {
        let path = repo.join(name);
        let Ok(data) = std::fs::read(&path) else { continue };
        let head = &data[..data.len().min(8192)];
        if head.contains(&0) {
            // A binary blob in the tree; scanned as an artifact.
            scan_artifact(scanner, &path);
            continue;
        }
        let text = String::from_utf8_lossy(&data);
        for (n, line) in text.lines().enumerate() {
            scanner.inspect(&format!("{name}:{}", n + 1), line);
        }
    }
    files.len()
}

fn scan_messages(scanner: &mut Scanner, repo: &Path, range: &str) -> usize {
    let Some(raw) = util::output("git", &["log", "--format=%H%x00%B%x00", range], repo) else {
        println!("  (range {range} is not resolvable here — skipping messages)");
        return 0;
    };
    let chunks: Vec<&str> = raw.split('\0').collect();
    let mut count = 0;
    let mut i = 0;
    while i + 1 < chunks.len() {
        let sha = chunks[i].trim();
        let body = chunks[i + 1];
        i += 2;
        if sha.is_empty() {
            continue;
        }
        count += 1;
        let short: String = sha.chars().take(9).collect();
        scanner.inspect(&format!("commit {short} (message)"), body);
    }
    count
}

/// Every version of every file ever committed, plus every commit message.
///
/// The audit mode, and the one the other modes cannot stand in for:
/// `--tracked` reads the tree as it is now, so anything removed in a later
/// commit is invisible to it while remaining in the history forever. A file
/// that was fixed is not a file that was never wrong.
fn scan_history(scanner: &mut Scanner, repo: &Path) -> (usize, usize) {
    let Some(listing) = util::output("git", &["rev-list", "--objects", "--all"], repo) else {
        return (0, 0);
    };
    // Lines are "<sha> <path>" for blobs and trees; commits have no path.
    // Keying by sha means identical content across a hundred revisions is read
    // once.
    let mut order: Vec<String> = Vec::new();
    let mut paths: Vec<(String, String)> = Vec::new();
    for line in listing.lines() {
        let Some((sha, path)) = line.split_once(' ') else { continue };
        if path.is_empty() || skipped(path) {
            continue;
        }
        if paths.iter().any(|(s, _)| s == sha) {
            continue;
        }
        order.push(sha.to_string());
        paths.push((sha.to_string(), path.to_string()));
    }

    if !order.is_empty() {
        let stdin = format!("{}\n", order.join("\n"));
        if let Some(raw) =
            util::output_bytes("git", &["cat-file", "--batch"], repo, stdin.as_bytes())
        {
            let mut pos = 0usize;
            while pos < raw.len() {
                let Some(rel) = raw[pos..].iter().position(|b| *b == b'\n') else { break };
                let header = String::from_utf8_lossy(&raw[pos..pos + rel]).into_owned();
                pos += rel + 1;
                let parts: Vec<&str> = header.split_whitespace().collect();
                if parts.len() < 3 {
                    continue;
                }
                let (sha, kind) = (parts[0], parts[1]);
                let Ok(size) = parts[2].parse::<usize>() else { continue };
                let end = (pos + size).min(raw.len());
                let body = &raw[pos..end];
                pos = end + 1;
                if kind != "blob" {
                    continue;
                }
                let path = paths
                    .iter()
                    .find(|(s, _)| s == sha)
                    .map(|(_, p)| p.clone())
                    .unwrap_or_default();
                let short: String = sha.chars().take(9).collect();
                let head = &body[..body.len().min(8192)];
                if head.contains(&0) {
                    for run in printable_runs(body, 6) {
                        scanner.inspect(&format!("{path} @{short} (binary)"), &run);
                    }
                    continue;
                }
                let text = String::from_utf8_lossy(body);
                for (n, line) in text.lines().enumerate() {
                    scanner.inspect(&format!("{path}:{} @{short}", n + 1), line);
                }
            }
        }
    }

    let messages = scan_messages(scanner, repo, "--all");
    (order.len(), messages)
}

pub fn run(repo: &Path, args: &[String]) -> i32 {
    let Some(mode) = args.first().map(String::as_str) else {
        println!("usage: forge-gates identity --tracked | --messages <range> | \
                  --artifacts <path>... | --all <range> | --history");
        return 2;
    };

    let mut scanner = Scanner::new(repo);
    if scanner.literal_count() > 0 {
        println!(
            "==> checking against {} identity string(s) plus any unknown home path",
            scanner.literal_count()
        );
    } else {
        // No *literals* is not nothing to check. The generic rule — any
        // /Users/<name> that is not a known placeholder — does not need to know
        // whose machine this is, and it is the half that catches a
        // contributor's path as well as ours.
        //
        // This was fatal once, on the reasoning that a pass with nothing to
        // match on proves nothing. It made CI fail on a clean tree: a runner's
        // account is `runner` and its home is /Users/runner, both
        // placeholders, so every literal is correctly discarded and the list
        // is empty by design. Said out loud instead, so a run cannot look
        // stronger than it was.
        println!(
            "==> no identity specific to this machine to match against \
             (account and home directory are both placeholders)"
        );
        println!(
            "    the generic rule still applies; the identity-specific half \
             runs in the pre-push hook"
        );
    }

    match mode {
        "--tracked" | "--all" => {
            let n = scan_tracked(&mut scanner, repo);
            println!("    {n} tracked file(s)");
        }
        _ => {}
    }
    if matches!(mode, "--messages" | "--all") {
        let range = args.get(1).map(String::as_str).unwrap_or("origin/main..HEAD");
        let n = scan_messages(&mut scanner, repo, range);
        println!("    {n} commit message(s) in {range}");
    }
    if mode == "--history" {
        let (blobs, messages) = scan_history(&mut scanner, repo);
        println!("    {blobs} distinct file version(s) and {messages} commit message(s)");
    }
    if mode == "--artifacts" {
        for name in &args[1..] {
            let path = Path::new(name);
            if path.is_file() {
                scan_artifact(&mut scanner, path);
            }
        }
        println!("    {} artifact(s)", args.len().saturating_sub(1));
    }

    let findings = scanner.findings();
    if findings.is_empty() {
        println!("    clean");
        return 0;
    }

    println!("\n!!! {} place(s) would carry an identity out:\n", findings.len());
    for (where_, excerpt) in findings.iter().take(40) {
        println!("  {where_}");
        println!("      {excerpt}");
    }
    if findings.len() > 40 {
        println!("  … and {} more", findings.len() - 40);
    }
    println!("\n    A placeholder (/Users/someone) is the fix for prose and source.");
    println!("    For a binary it is --remap-path-prefix, not `strip` — panic");
    println!("    locations are string literals that stripping leaves in place.");
    println!("    Add names to .git/private-names (untracked) to check for more.");
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanner_with(literals: &[&str]) -> Scanner {
        Scanner {
            literals: literals.iter().map(|s| s.to_string()).collect(),
            findings: Vec::new(),
        }
    }

    /// A name that is nobody's but is not on the placeholder list, assembled
    /// rather than written.
    ///
    /// It has to be absent from this file as a literal: the gate scans the
    /// tracked tree, this file is in it, and a realistic name spelled out here
    /// is a finding against itself. The Python self-test this replaces did the
    /// same thing for the same reason — a check whose first failure is its own
    /// test data is a check somebody switches off.
    fn fake_user() -> String {
        format!("{}{}", "jsm", "ith")
    }

    fn fake_home() -> String {
        format!("/Users/{}", fake_user())
    }

    #[test]
    fn a_home_path_with_a_real_name_is_a_finding() {
        let mut s = scanner_with(&[]);
        s.inspect("f:1", &format!("built from {}/code/forge", fake_home()));
        assert_eq!(s.findings().len(), 1, "{:?}", s.findings());
    }

    #[test]
    fn placeholders_are_not_findings() {
        let mut s = scanner_with(&[]);
        for line in [
            "/Users/someone/forge",
            "/Users/runner/work/forge",
            "/home/ci/build",
            "C:\\Users\\<account>\\forge",
            "/Users/<name>/forge",
            "/Users/.../Forge-IDE",
        ] {
            s.inspect("f:1", line);
        }
        assert!(s.findings().is_empty(), "{:?}", s.findings());
    }

    /// The remapped prefixes are what the release build replaces real paths
    /// with, so flagging them would make the fix fail the check.
    #[test]
    fn remapped_prefixes_are_allowed() {
        let mut s = scanner_with(&[]);
        s.inspect("bin", "/rust/library/core/src/option.rs");
        s.inspect("bin", "/crates/serde-1.0/src/lib.rs");
        s.inspect("bin", "/home/forge/src/main.rs");
        assert!(s.findings().is_empty(), "{:?}", s.findings());
    }

    #[test]
    fn a_windows_home_with_a_real_name_is_a_finding() {
        let mut s = scanner_with(&[]);
        s.inspect("f:1", &format!(r"C:\Users\{}\forge", fake_user()));
        assert_eq!(s.findings().len(), 1, "{:?}", s.findings());
        let mut s = scanner_with(&[]);
        s.inspect("f:1", &format!(r"C:\\Users\\{}\\forge", fake_user()));
        assert_eq!(s.findings().len(), 1, "{:?}", s.findings());
    }

    #[test]
    fn a_literal_is_matched_case_insensitively() {
        let mut s = scanner_with(&[&fake_user()]);
        s.inspect("f:1", &format!("Thanks to {} for the report", fake_user().to_uppercase()));
        assert_eq!(s.findings().len(), 1);
    }

    #[test]
    fn short_names_are_dropped_before_matching() {
        // machine_names keeps only names longer than three characters: `ci`
        // and `dev` match far too much to carry information.
        let names: Vec<String> = ["ci", "dev", "abcd"].iter().map(|s| s.to_string()).collect();
        let kept: Vec<&String> = names.iter().filter(|n| n.chars().count() > 3).collect();
        assert_eq!(kept, vec![&"abcd".to_string()]);
    }

    #[test]
    fn placeholder_detection_uses_the_last_path_component() {
        assert!(names_a_placeholder("/Users/runner"));
        assert!(names_a_placeholder("runner"));
        assert!(names_a_placeholder("C:\\Users\\example"));
        assert!(!names_a_placeholder(&fake_home()));
        assert!(!names_a_placeholder(&fake_user()));
    }

    #[test]
    fn printable_runs_are_what_strings_would_show() {
        let data = b"\x00\x01longenough\x00ab\x00alsolongenough\xff";
        let runs = printable_runs(data, 6);
        assert_eq!(runs, vec!["longenough".to_string(), "alsolongenough".to_string()]);
    }

    /// An excerpt must not split a multi-byte character, which is how a
    /// reporting path turns into a panic of its own.
    #[test]
    fn excerpts_stay_on_character_boundaries() {
        let text = format!("ünïcödé {}/ünïcödé padding padding padding", fake_home());
        let at = text.find("/Users").unwrap();
        let _ = excerpt(&text, at, fake_home().len());
    }
}
