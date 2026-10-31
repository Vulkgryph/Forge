//! Check every crate in `Cargo.lock` against the GitHub Advisory Database.
//!
//! This replaces Dependabot's pull requests, which this project does not take.
//! The alerts GitHub raises on its own are still useful, but they arrive on
//! GitHub's schedule and are read from a web page. This asks the same database
//! directly, on demand, against the lockfile as it stands right now, and it
//! answers for the whole graph rather than only for direct dependencies.
//!
//! It earned its keep immediately: four `russh` advisories, one of them HIGH,
//! published the day before 0.7.0 was cut while the repository's own alert
//! list still read zero open.
//!
//! Deliberately no `cargo audit`: another tool to install and keep current,
//! reading this same database. The only requirement is `gh`, which a release
//! already needs. No JSON parsing either — `gh` is asked for preformatted
//! lines with `--jq`, so the only thing to get wrong is the version
//! comparison, and that is self-tested every run.

use std::path::Path;

use crate::util;

/// GraphQL field aliases have to be valid names and crate names have hyphens,
/// so each package is asked for under a positional alias. 80 at a time keeps
/// each query well inside the API's complexity budget.
const BATCH: usize = 80;

// ------------------------------------------------------------------ versions

/// A semver version as a sortable key: `(release, is_final, prerelease)`.
///
/// `is_final` carries the rule that a prerelease sorts *below* the release it
/// leads to, so `1.0.0-rc1 < 1.0.0`. Build metadata is dropped: semver says it
/// takes no part in precedence.
#[derive(PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Version {
    release: Vec<u64>,
    is_final: u8,
    prerelease: Vec<(u8, u64, String)>,
}

fn parse_version(text: &str) -> Version {
    let text = text.trim().trim_start_matches('v');
    let text = text.split('+').next().unwrap_or(text);
    let (core, pre) = match text.split_once('-') {
        Some((c, p)) => (c, p),
        None => (text, ""),
    };

    let mut release: Vec<u64> = core
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect();
    while release.len() < 3 {
        release.push(0);
    }

    // Numeric prerelease identifiers compare numerically, alphanumeric ones as
    // text, and numeric sorts below alphanumeric.
    let mut prerelease = Vec::new();
    if !pre.is_empty() {
        for part in pre.split('.') {
            match part.parse::<u64>() {
                Ok(n) => prerelease.push((0u8, n, String::new())),
                Err(_) => prerelease.push((1u8, 0u64, part.to_string())),
            }
        }
    }

    Version { release, is_final: u8::from(pre.is_empty()), prerelease }
}

/// Does `version` satisfy one comparator, e.g. `>= 1.2.3` or `< 2.0`?
fn satisfies(version: &str, constraint: &str) -> bool {
    let constraint = constraint.trim();
    let (op, rhs) = if let Some(r) = constraint.strip_prefix(">=") {
        (">=", r)
    } else if let Some(r) = constraint.strip_prefix("<=") {
        ("<=", r)
    } else if let Some(r) = constraint.strip_prefix("==") {
        ("==", r)
    } else if let Some(r) = constraint.strip_prefix('>') {
        (">", r)
    } else if let Some(r) = constraint.strip_prefix('<') {
        ("<", r)
    } else if let Some(r) = constraint.strip_prefix('=') {
        ("==", r)
    } else {
        // A bare version in a range means exactly that version.
        return parse_version(version) == parse_version(constraint);
    };
    let (a, b) = (parse_version(version), parse_version(rhs));
    match op {
        ">=" => a >= b,
        "<=" => a <= b,
        "==" => a == b,
        ">" => a > b,
        _ => a < b,
    }
}

/// Is `version` inside a GHSA `vulnerableVersionRange`?
///
/// The ranges look like `>= 0.23.44, < 0.23.46` or `< 1.3.0` or `= 2.0.1`:
/// comma-separated comparators, all of which must hold.
pub fn in_range(version: &str, vulnerable_range: &str) -> bool {
    vulnerable_range
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .all(|part| satisfies(version, part))
}

// ------------------------------------------------------------------ lockfile

/// Every package in the lockfile, as (name, versions).
///
/// A list of versions, because a lockfile legitimately carries two majors of
/// the same crate at once and only one of them may be affected.
fn lockfile_packages(path: &Path) -> Vec<(String, Vec<String>)> {
    let Ok(text) = std::fs::read_to_string(path) else {
        println!("::error::cannot read {}", path.display());
        return Vec::new();
    };
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    let flush = |name: &mut Option<String>, version: &mut Option<String>,
                     found: &mut Vec<(String, Vec<String>)>| {
        if let (Some(n), Some(v)) = (name.take(), version.take()) {
            match found.iter_mut().find(|(k, _)| *k == n) {
                Some((_, versions)) => {
                    if !versions.contains(&v) {
                        versions.push(v);
                    }
                }
                None => found.push((n, vec![v])),
            }
        }
    };
    for line in text.lines() {
        if line.trim() == "[[package]]" {
            flush(&mut name, &mut version, &mut found);
        } else if let Some(rest) = line.strip_prefix("name = ") {
            name = Some(rest.trim().trim_matches('"').to_string());
        } else if let Some(rest) = line.strip_prefix("version = ") {
            version = Some(rest.trim().trim_matches('"').to_string());
        }
    }
    flush(&mut name, &mut version, &mut found);
    found
}

// ------------------------------------------------------------------ database

struct Hit {
    package: String,
    version: String,
    range: String,
    ghsa: String,
    severity: String,
    summary: String,
    patched: String,
    url: String,
}

/// Advisory rows for these crate names, or `None` if the database could not be
/// reached.
///
/// `--jq` does the formatting, so nothing here parses JSON. Fields are
/// tab-separated because a summary contains spaces and commas but not tabs.
fn query(names: &[String], repo: &Path) -> Option<Vec<Vec<String>>> {
    let mut fields = String::new();
    for (i, name) in names.iter().enumerate() {
        let escaped = name.replace('"', "\\\"");
        fields.push_str(&format!(
            "p{i}: securityVulnerabilities(ecosystem: RUST, package: \"{escaped}\", first: 20) \
             {{ nodes {{ package {{ name }} vulnerableVersionRange \
             firstPatchedVersion {{ identifier }} \
             advisory {{ ghsaId severity summary permalink withdrawnAt }} }} }} "
        ));
    }
    let query = format!("{{ {fields} }}");
    // One row per advisory: package, range, patched, id, severity, withdrawn,
    // url, summary. Summary last because it is the only free-text field.
    let jq = r#"[.data[]?.nodes[]?] | .[] | [
        .package.name, .vulnerableVersionRange, (.firstPatchedVersion.identifier // ""),
        .advisory.ghsaId, .advisory.severity, (.advisory.withdrawnAt // ""),
        .advisory.permalink, (.advisory.summary | gsub("\t"; " ") | gsub("\n"; " "))
    ] | @tsv"#;

    let raw = util::output(
        "gh",
        &["api", "graphql", "-f", &format!("query={query}"), "--jq", jq],
        repo,
    )?;
    Some(
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.split('\t').map(str::to_string).collect())
            .collect(),
    )
}

fn findings(packages: &[(String, Vec<String>)], repo: &Path) -> Option<Vec<Hit>> {
    let names: Vec<String> = packages.iter().map(|(n, _)| n.clone()).collect();
    let mut hits = Vec::new();
    for chunk in names.chunks(BATCH) {
        let rows = query(chunk, repo)?;
        for row in rows {
            if row.len() < 8 {
                continue;
            }
            // A withdrawn advisory is one the database itself has retracted.
            if !row[5].is_empty() {
                continue;
            }
            let Some((_, versions)) = packages.iter().find(|(n, _)| *n == row[0]) else {
                continue;
            };
            for version in versions {
                if in_range(version, &row[1]) {
                    hits.push(Hit {
                        package: row[0].clone(),
                        version: version.clone(),
                        range: row[1].clone(),
                        patched: row[2].clone(),
                        ghsa: row[3].clone(),
                        severity: row[4].to_uppercase(),
                        url: row[6].clone(),
                        summary: row[7].clone(),
                    });
                }
            }
        }
    }
    Some(hits)
}

// ----------------------------------------------------------------- self-test

/// Fixed cases for the range matching, including ones known to have bitten.
///
/// The comparison is the only part of this that can be wrong quietly: a range
/// parsed too narrowly reports a clean tree. The `rustls` case is the real one
/// from 0.7.0 — 0.23.45 was affected and 0.23.46 was the fix — and the `russh`
/// case is the one this check found on its first real run.
const CASES: &[(&str, &str, bool)] = &[
    ("0.23.45", ">= 0.23.44, < 0.23.46", true),
    ("0.23.46", ">= 0.23.44, < 0.23.46", false),
    ("0.23.43", ">= 0.23.44, < 0.23.46", false),
    ("0.64.1", "< 0.65", true),
    ("0.65.0", "< 0.65", false),
    ("0.64.1", ">= 0.60.0, <= 0.64.1", true),
    ("1.2.9", "< 1.3.0", true),
    ("1.3.0", "< 1.3.0", false),
    ("2.0.1", "= 2.0.1", true),
    ("2.0.2", "= 2.0.1", false),
    ("0.63.3", ">= 0.63.0, <= 0.63.3", true),
    ("0.64.1", ">= 0.63.0, <= 0.63.3", false),
    // A prerelease sorts below the release it leads to.
    ("1.0.0-rc1", ">= 1.0.0", false),
    ("1.0.0", ">= 1.0.0", true),
    ("0.24.0-dev.1", ">= 0.24.0-dev.1, < 0.24.0-dev.2", true),
    ("0.24.0-dev.2", ">= 0.24.0-dev.1, < 0.24.0-dev.2", false),
    // Two-component versions appear in real ranges.
    ("1.5.0", ">= 1.0, < 2.0", true),
    ("2.0.0", ">= 1.0, < 2.0", false),
    // Build metadata takes no part in precedence.
    ("0.38.0+1.3.281", ">= 0.38.0, < 0.39.0", true),
];

pub fn self_test(quiet: bool) -> i32 {
    let mut bad = Vec::new();
    for (version, range, expected) in CASES {
        let got = in_range(version, range);
        if got != *expected {
            bad.push(format!("  {version} in '{range}': expected {expected}, got {got}"));
        }
    }
    if !bad.is_empty() {
        println!("range matching is wrong:");
        for b in bad {
            println!("{b}");
        }
        return 1;
    }
    if !quiet {
        println!("range matching: {} cases ok", CASES.len());
    }
    0
}

// --------------------------------------------------------------------- entry

pub fn run(repo: &Path, args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");

    if args.iter().any(|a| a == "--self-test") {
        return self_test(false);
    }
    if args.iter().any(|a| a == "--offline") {
        println!("advisories: SKIPPED — asked to run offline, so nothing was checked");
        return 0;
    }

    // Checked every run rather than only when someone remembers to. Quiet
    // under --json: that output is piped, and a stray human-readable line
    // ahead of it makes the whole document unparseable.
    if self_test(as_json) != 0 {
        return 1;
    }

    let lockfile = repo.join("Cargo.lock");
    let packages = lockfile_packages(&lockfile);
    let Some(mut hits) = findings(&packages, repo) else {
        println!(
            "::error::the advisory database could not be reached, so nothing was checked. \
             Re-run with network access, or --offline to say so out loud."
        );
        return 1;
    };

    let rank = |s: &str| match s {
        "CRITICAL" => 0,
        "HIGH" => 1,
        "MODERATE" => 2,
        "LOW" => 3,
        _ => 9,
    };
    hits.sort_by(|a, b| {
        rank(&a.severity).cmp(&rank(&b.severity)).then(a.package.cmp(&b.package))
    });

    if as_json {
        // Hand-written rather than via a serialiser, for the same reason there
        // is no JSON dependency. Only these fields, all of them flat.
        println!("[");
        for (i, h) in hits.iter().enumerate() {
            let comma = if i + 1 == hits.len() { "" } else { "," };
            println!("  {{");
            println!("    \"ghsa\": {},", quote(&h.ghsa));
            println!("    \"package\": {},", quote(&h.package));
            println!("    \"patched\": {},", quote(&h.patched));
            println!("    \"range\": {},", quote(&h.range));
            println!("    \"severity\": {},", quote(&h.severity));
            println!("    \"summary\": {},", quote(&h.summary));
            println!("    \"url\": {},", quote(&h.url));
            println!("    \"version\": {}", quote(&h.version));
            println!("  }}{comma}");
        }
        println!("]");
        return i32::from(!hits.is_empty());
    }

    for h in &hits {
        println!("::error::{} {} — {} {}", h.package, h.version, h.severity, h.ghsa);
        println!("    {}", h.summary);
        let fixed = if h.patched.is_empty() { "nothing yet" } else { &h.patched };
        println!("    affected: {}   fixed in: {}", h.range, fixed);
        println!("    {}", h.url);
    }

    if !hits.is_empty() {
        println!(
            "\n{} advisory match(es) across {} packages in Cargo.lock",
            hits.len(),
            packages.len()
        );
        return 1;
    }
    println!("advisories: none affecting the {} packages in Cargo.lock", packages.len());
    0
}

fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixed_cases_all_hold() {
        assert_eq!(self_test(true), 0);
    }

    /// The comparison is the half that can be wrong quietly, so it is checked
    /// that a *wrong* comparison would be caught — not just that this one
    /// passes.
    #[test]
    fn a_range_parsed_too_narrowly_would_be_caught() {
        // Treating "< 0.65" as "< 0.65.0-0" would miss 0.64.1. Confirm the
        // real comparison does not, which is what the table asserts, and that
        // the table contains a case able to tell the difference.
        assert!(CASES.iter().any(|(v, r, e)| *v == "0.64.1" && *r == "< 0.65" && *e));
        assert!(in_range("0.64.1", "< 0.65"));
    }

    #[test]
    fn two_majors_of_one_crate_are_judged_separately() {
        let packages = vec![("libloading".to_string(), vec!["0.8.9".to_string(), "0.9.0".to_string()])];
        let affected: Vec<&String> = packages[0]
            .1
            .iter()
            .filter(|v| in_range(v, "< 0.9.0"))
            .collect();
        assert_eq!(affected, vec![&"0.8.9".to_string()]);
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(quote(r#"a "b" \ c"#), r#""a \"b\" \\ c""#);
        assert_eq!(quote("line\nbreak"), r#""line\nbreak""#);
    }

    #[test]
    fn prerelease_sorts_below_its_release() {
        assert!(parse_version("1.0.0-rc1") < parse_version("1.0.0"));
        assert!(parse_version("1.0.0") < parse_version("1.0.1"));
        assert!(parse_version("0.24.0-dev.1") < parse_version("0.24.0-dev.2"));
    }
}
