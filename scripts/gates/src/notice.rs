//! Every licence in the shipped dependency graph that is not MIT or
//! Apache-2.0 must be named in NOTICE.
//!
//! Why this exists: NOTICE said its crate list named everything "because their
//! terms are not those two", and it had missed every ISC crate (including
//! `ring`, a direct dependency), every BSD-3-Clause crate, and MIT-0. The
//! section was written once against the graph of the day and nothing
//! re-checked it, while the graph kept moving — `scraper`'s removal took four
//! MPL-2.0 crates out, and `russh` brought AWS-LC in.
//!
//! The rule this enforces is NOTICE's own: a crate whose licence expression
//! offers plain MIT or Apache-2.0 as a standalone alternative needs no
//! separate mention, because the blanket statement covers it. Anything else —
//! a conjunction, or a choice that does not include either — has to be named.

use std::path::Path;

use crate::{json, util};

/// How each SPDX identifier may be written in NOTICE. Prose is allowed to be
/// prose — "Mozilla Public License 2.0" is a better thing to show a compliance
/// reviewer than "MPL-2.0" — so each id lists every spelling that counts.
const SPELLINGS: &[(&str, &[&str])] = &[
    ("MPL-2.0", &["MPL-2.0", "Mozilla Public License 2.0"]),
    ("CDLA-Permissive-2.0", &["CDLA-Permissive-2.0"]),
    ("Unicode-3.0", &["Unicode-3.0"]),
    ("CC0-1.0", &["CC0-1.0"]),
    ("ISC", &["ISC"]),
    ("BSD-3-Clause", &["BSD-3-Clause", "BSD 3-Clause"]),
    ("BSD-2-Clause", &["BSD-2-Clause", "BSD 2-Clause"]),
    ("MIT-0", &["MIT-0"]),
    ("0BSD", &["0BSD"]),
    ("BSL-1.0", &["BSL-1.0", "Boost Software License"]),
    ("Zlib", &["Zlib", "zlib"]),
    ("OFL-1.1", &["OFL-1.1", "Open Font License"]),
    ("LicenseRef-UFL-1.0", &["UFL-1.0", "Ubuntu Font Licence"]),
    ("Unlicense", &["Unlicense"]),
    ("OpenSSL", &["OpenSSL"]),
];

/// Satisfied by NOTICE's blanket "predominantly MIT and Apache-2.0" sentence.
const BLANKET: [&str; 3] = ["MIT", "Apache-2.0", "Apache-2.0 WITH LLVM-exception"];

/// Top-level `OR` alternatives of an SPDX expression, parentheses respected.
///
/// `/` counts as `OR`: it is the old Cargo spelling and still appears.
fn alternatives(expr: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    let chars: Vec<char> = expr.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '(' {
            depth += 1;
            cur.push(c);
            i += 1;
        } else if c == ')' {
            depth -= 1;
            cur.push(c);
            i += 1;
        } else if depth == 0 && c == '/' {
            parts.push(cur.trim().to_string());
            cur.clear();
            i += 1;
        } else if depth == 0 && expr[byte_index(expr, i)..].starts_with(" OR ") {
            parts.push(cur.trim().to_string());
            cur.clear();
            i += 4;
        } else {
            cur.push(c);
            i += 1;
        }
    }
    parts.push(cur.trim().to_string());
    parts.into_iter().filter(|p| !p.is_empty()).collect()
}

fn byte_index(s: &str, char_index: usize) -> usize {
    s.char_indices().nth(char_index).map(|(i, _)| i).unwrap_or(s.len())
}

/// Every identifier mentioned in an expression, minus the operators.
fn identifiers(expr: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in expr.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))) {
        if token.is_empty() || matches!(token, "OR" | "AND" | "WITH") {
            continue;
        }
        if !out.iter().any(|t| t == token) {
            out.push(token.to_string());
        }
    }
    out
}

fn spellings_for(ident: &str) -> Option<&'static [&'static str]> {
    SPELLINGS.iter().find(|(id, _)| *id == ident).map(|(_, sp)| *sp)
}

pub fn run(repo: &Path, args: &[String]) -> i32 {
    let Some(raw) = util::output("cargo", &["metadata", "--format-version", "1"], repo) else {
        println!("::error::cargo metadata failed");
        return 1;
    };
    let meta = match json::parse(&raw) {
        Ok(v) => v,
        Err(e) => {
            println!("::error::cargo metadata produced JSON this cannot read: {e}");
            return 1;
        }
    };
    let mut licences: Vec<(String, String)> = Vec::new();
    if let Some(packages) = meta.get("packages").and_then(json::Value::as_array) {
        for p in packages {
            let name = p.get("name").and_then(json::Value::as_str).unwrap_or_default();
            let version = p.get("version").and_then(json::Value::as_str).unwrap_or_default();
            let licence = p.get("license").and_then(json::Value::as_str).unwrap_or_default();
            licences.push((format!("{name} {version}"), licence.to_string()));
        }
    }

    // The normal graph only: dev- and build-dependencies are not linked into
    // anything distributed, and NOTICE's boundary section says as much.
    let Some(tree) = util::output(
        "cargo",
        &["tree", "-e", "normal", "--workspace", "--prefix", "none", "--no-dedupe"],
        repo,
    ) else {
        println!("::error::cargo tree failed");
        return 1;
    };
    let mut shipped: Vec<String> = Vec::new();
    for line in tree.lines() {
        let line = line.trim();
        let Some((name, rest)) = line.split_once(" v") else { continue };
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            continue;
        }
        let version: String = rest.chars().take_while(|c| *c != ' ').collect();
        if version.is_empty() || !version.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let key = format!("{name} {version}");
        if !shipped.contains(&key) {
            shipped.push(key);
        }
    }
    shipped.sort();

    // Optional path so this can be run against a different NOTICE — which is
    // how it was checked against the version that was missing the ISC and
    // BSD-3-Clause blocks, rather than by disturbing the real file.
    let target = args
        .first()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| repo.join("NOTICE"));
    let Ok(notice) = std::fs::read_to_string(&target) else {
        println!("::error::cannot read {}", target.display());
        return 1;
    };

    let mut missing: Vec<(String, Vec<String>)> = Vec::new();
    let mut unknown: Vec<(String, Vec<String>)> = Vec::new();

    for crate_key in &shipped {
        let expr = licences
            .iter()
            .find(|(k, _)| k == crate_key)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        if expr.is_empty() {
            continue;
        }
        // A standalone MIT or Apache-2.0 option means the blanket covers it.
        if alternatives(&expr).iter().any(|alt| BLANKET.contains(&alt.as_str())) {
            continue;
        }
        let mut idents = identifiers(&expr);
        idents.sort();
        for ident in idents {
            if BLANKET.contains(&ident.as_str()) {
                continue;
            }
            match spellings_for(&ident) {
                None => push_crate(&mut unknown, &ident, crate_key),
                Some(spellings) => {
                    if !spellings.iter().any(|sp| notice.contains(sp)) {
                        push_crate(&mut missing, &ident, crate_key);
                    }
                }
            }
        }
    }

    if missing.is_empty() && unknown.is_empty() {
        println!("NOTICE covers all {} crates in the shipped graph.", shipped.len());
        return 0;
    }

    missing.sort();
    unknown.sort();
    for (ident, crates) in &missing {
        println!("::error::NOTICE does not name {ident}, required by: {}", crates.join(", "));
    }
    for (ident, crates) in &unknown {
        println!(
            "::error::unrecognised licence {ident} on {} — add it to SPELLINGS in this \
             source and to NOTICE",
            crates.join(", ")
        );
    }
    eprintln!(
        "\nA crate entered the graph whose terms are not MIT or Apache-2.0 and NOTICE \
         does not attribute it."
    );
    1
}

fn push_crate(into: &mut Vec<(String, Vec<String>)>, ident: &str, crate_key: &str) {
    match into.iter_mut().find(|(i, _)| i == ident) {
        Some((_, crates)) => crates.push(crate_key.to_string()),
        None => into.push((ident.to_string(), vec![crate_key.to_string()])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_top_level_alternatives() {
        assert_eq!(alternatives("MIT OR Apache-2.0"), vec!["MIT", "Apache-2.0"]);
        assert_eq!(alternatives("MIT/Apache-2.0"), vec!["MIT", "Apache-2.0"]);
        assert_eq!(alternatives("ISC"), vec!["ISC"]);
    }

    /// A conjunction is not a choice: `A AND B` obliges both, so neither half
    /// may let the blanket statement cover it.
    #[test]
    fn a_conjunction_is_one_alternative() {
        assert_eq!(alternatives("MIT AND OpenSSL"), vec!["MIT AND OpenSSL"]);
        let alts = alternatives("(MIT AND ISC) OR Apache-2.0");
        assert_eq!(alts, vec!["(MIT AND ISC)", "Apache-2.0"]);
    }

    #[test]
    fn identifiers_exclude_the_operators() {
        let mut ids = identifiers("Apache-2.0 WITH LLVM-exception OR MIT");
        ids.sort();
        assert_eq!(ids, vec!["Apache-2.0", "LLVM-exception", "MIT"]);
    }

    /// The real cases this gate was written for, as a table: what the rule
    /// must decide for each kind of expression.
    #[test]
    fn decides_the_cases_that_were_missed() {
        // Covered by the blanket: a standalone MIT or Apache-2.0 option.
        for expr in ["MIT OR Apache-2.0", "MIT", "Apache-2.0", "Apache-2.0 OR MIT OR Zlib"] {
            assert!(
                alternatives(expr).iter().any(|a| BLANKET.contains(&a.as_str())),
                "{expr} should be covered"
            );
        }
        // Must be named: no standalone MIT/Apache-2.0 alternative.
        for expr in ["ISC", "BSD-3-Clause", "MIT-0", "MIT AND OpenSSL", "Unicode-3.0"] {
            assert!(
                !alternatives(expr).iter().any(|a| BLANKET.contains(&a.as_str())),
                "{expr} should need naming"
            );
        }
    }

    #[test]
    fn every_spelling_table_entry_is_reachable() {
        for (id, spellings) in SPELLINGS {
            assert!(!spellings.is_empty(), "{id} has no spellings");
            assert!(spellings_for(id).is_some());
        }
    }
}
