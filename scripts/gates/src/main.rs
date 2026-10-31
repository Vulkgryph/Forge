//! The release gates a machine can check, as one binary.
//!
//! These were Python scripts under `scripts/`. Nothing published from this
//! repository is Python now, and a gate that runs in CI and in a pre-push hook
//! is exactly the sort of thing that should not need an interpreter installed
//! to decide whether a release is fit to ship.
//!
//! One binary with a subcommand per gate rather than six binaries: they share
//! the git plumbing, the tracked-file listing and the skip lists, and a second
//! copy of a rule is a second thing to get wrong.
//!
//! Run through `scripts/preflight.sh`, which is what a release runs, and by
//! `.github/workflows/{ci,release}.yml`, which run the same script.

mod advisories;
mod changelogs;
mod doclinks;
mod identity;
mod json;
mod nopython;
mod notice;
mod pinned;
mod util;

const USAGE: &str = "\
forge-gates <gate> [args]

  identity --tracked              prose and source in the tree
  identity --messages <range>     commit messages, where a username leaked twice
  identity --artifacts <path>...  what a person actually downloads
  identity --all <range>          everything, for a pre-push hook
  identity --history              every revision ever, for an audit
  pinned                          no version literal reaches anybody
  changelogs                      each released crate has a dated section
  notice [path]                   NOTICE names every non-MIT/Apache licence
  advisories [--json|--offline|--self-test]
  doclinks                        every relative documentation link resolves
  nopython                        nothing tracked is Python, nor calls one

Exit status is 0 when the gate passes and 1 when it does not.
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(gate) = args.first().map(String::as_str) else {
        print!("{USAGE}");
        std::process::exit(2);
    };
    let rest: Vec<String> = args[1..].to_vec();
    let repo = util::repo_root();

    let code = match gate {
        "identity" => identity::run(&repo, &rest),
        "pinned" => pinned::run(&repo),
        "changelogs" => changelogs::run(&repo),
        "notice" => notice::run(&repo, &rest),
        "advisories" => advisories::run(&repo, &rest),
        "doclinks" => doclinks::run(&repo),
        "nopython" => nopython::run(&repo),
        "--help" | "-h" | "help" => {
            print!("{USAGE}");
            0
        }
        other => {
            eprintln!("unknown gate: {other}\n");
            eprint!("{USAGE}");
            2
        }
    };
    std::process::exit(code);
}
