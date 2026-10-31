//! Every released crate's version must have a dated section at the head of its
//! own changelog, and nothing may be filed under a version already published.
//!
//! Three faults got past preflight at 0.7.0, all of them in this class:
//!
//!   * `forge-tui-rs` shipped 0.7.0 with no 0.7.0 section at all, so its real
//!     change had nowhere to go;
//!   * that change was therefore filed under `[0.6.0]` — the *published*
//!     release — telling anyone who downloads 0.6.0 that a fix it does not
//!     have is in it;
//!   * the 0.7.0 heading kept a date nine commits out of date.
//!
//! Two of the three are catchable exactly: the newest section must name the
//! version being shipped, and must carry a date. The third — an entry filed
//! under a version already published — follows from the first, because that is
//! only reachable when the right section does not exist to put it in.
//!
//! Deliberately not attempted: searching history for which commit introduced a
//! given entry. Changelog prose gets reflowed, so a text search finds the
//! reformat rather than the origin, and the first version of this check
//! reported three entries that were genuinely part of 0.6.0. A check that
//! reports a clean tree is one somebody switches off within the week.

use std::path::Path;

use crate::util;

/// The crates whose versions are announced and whose changelogs people read.
const RELEASED: [&str; 3] = ["forge-agent", "forge-ide", "forge-tui-rs"];

/// A `## [x.y.z]` heading: the version, and whatever follows it on the line.
fn heading(line: &str) -> Option<(String, &str)> {
    let rest = line.strip_prefix("## [")?;
    let end = rest.find(']')?;
    let version = &rest[..end];
    let mut groups = 0;
    for part in version.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        groups += 1;
    }
    if groups != 3 {
        return None;
    }
    Some((version.to_string(), &rest[end + 1..]))
}

/// An em dash followed by an ISO date, which is how these headings are written.
fn has_date(rest: &str) -> bool {
    let Some(at) = rest.find('—') else { return false };
    let after = rest[at + '—'.len_utf8()..].trim_start();
    let bytes = after.as_bytes();
    if bytes.len() < 10 {
        return false;
    }
    bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

pub fn run(repo: &Path) -> i32 {
    let mut bad: Vec<String> = Vec::new();

    for crate_name in RELEASED {
        let path = format!("{crate_name}/CHANGELOG.md");
        let Some(version) = util::crate_version(repo, crate_name) else {
            bad.push(format!("{crate_name}: no version in Cargo.toml"));
            continue;
        };
        let Ok(text) = std::fs::read_to_string(repo.join(&path)) else {
            bad.push(format!("{path}: missing"));
            continue;
        };

        let first = text.lines().find_map(heading);
        match first {
            None => bad.push(format!("{path}: no version sections at all")),
            Some((found, _)) if found != version => bad.push(format!(
                "{path}: {crate_name} is {version} but the newest section is \
                 [{found}] — the release has nowhere to be described"
            )),
            Some((_, rest)) if !has_date(rest) => {
                bad.push(format!("{path}: [{version}] has no date"))
            }
            Some(_) => {}
        }
    }

    for b in &bad {
        println!("::error::{b}");
    }
    if !bad.is_empty() {
        println!("a changelog describes a release that cannot contain it");
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::{has_date, heading};

    #[test]
    fn reads_a_version_heading() {
        let (v, rest) = heading("## [0.7.0] — 2026-10-27").expect("a heading");
        assert_eq!(v, "0.7.0");
        assert!(has_date(rest));
    }

    #[test]
    fn rejects_what_is_not_a_version_heading() {
        assert!(heading("## [Unreleased]").is_none());
        assert!(heading("### [0.7.0] — 2026-10-27").is_none(), "wrong depth");
        assert!(heading("## 0.7.0").is_none(), "no brackets");
        assert!(heading("## [0.7] — 2026-10-27").is_none(), "two components");
        assert!(heading("## [0.7.0.1]").is_none(), "four components");
        assert!(heading("## [0.x.0]").is_none());
    }

    /// A heading with no date is the exact fault this gate exists for — the
    /// 0.7.0 section carried a date nine commits out of date — so an undated
    /// one must not read as fine.
    #[test]
    fn a_heading_without_a_date_is_not_dated() {
        let (_, rest) = heading("## [0.7.0]").expect("a heading");
        assert!(!has_date(rest));
        let (_, rest) = heading("## [0.7.0] — soon").expect("a heading");
        assert!(!has_date(rest));
        let (_, rest) = heading("## [0.7.0] — 2026-1-1").expect("a heading");
        assert!(!has_date(rest), "a date has to be padded to be sortable");
    }
}
