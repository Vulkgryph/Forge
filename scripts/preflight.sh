#!/usr/bin/env bash
# Every gate a release has to pass that a machine can check, in one pass.
#
# Exists because the gates were real but scattered: some in CI, one in the
# pre-push hook, one inside the packaging script, and the rest written down
# nowhere. Running them meant knowing all of them, which meant they were run
# when somebody remembered. See RELEASING.md for the steps no script can do —
# which is where the leaks have actually come from.
#
# Runs everything before reporting, rather than stopping at the first failure:
# finding out about three problems at once is worth more than finding out about
# the first one sooner.
#
#   ./scripts/preflight.sh            # check
#   ./scripts/preflight.sh --quick    # skip the test suites
set -uo pipefail

# Run from the repository root whatever directory it was invoked from.
cd "$(dirname "$0")/.." || exit 1

quick=false
[[ "${1:-}" == "--quick" ]] && quick=true

pass=0; fail=0
failed_names=()

check() {
    local name="$1"; shift
    printf '  %-46s' "$name"
    local out
    if out="$("$@" 2>&1)"; then
        printf 'ok\n'; pass=$((pass + 1))
    else
        printf 'FAILED\n'; fail=$((fail + 1)); failed_names+=("$name")
        printf '%s\n' "$out" | sed 's/^/      /' | head -15
    fi
}

echo "Identity and privacy"
check "no name or home directory in the tree" \
    bash scripts/gates.sh identity --tracked
# The guard's own behaviour is covered by unit tests inside the gates crate
# and run by `cargo test -p forge-gates`, which the Tests section below does.
# It was a separate script because the guard was a script; the tests moved
# with the code they test.

echo
echo "Dependencies"
# This project does not take pull requests, so Dependabot's are closed and its
# version-update config is gone. The advisories still have to be looked at, and
# this asks the same database Dependabot reads, against the lockfile as it
# stands, for the whole graph rather than only direct dependencies.
#
# Fails rather than skips when the database cannot be reached: a check that
# passes because it never ran reads as a clean bill of health. Pass --offline
# to the script to skip it deliberately.
check "no advisory affects the locked dependencies" \
    bash scripts/gates.sh advisories
# python3 was once required to install Forge and to run these gates. It is not
# any more, and this is what stops it coming back by habit.
check "nothing in the repository is Python" \
    bash scripts/gates.sh nopython

echo
echo "Attribution"
check "NOTICE covers every licence shipped" \
    bash scripts/gates.sh notice

echo
echo "Documentation"
# shellcheck disable=SC2016
check "no version pinned as a literal" \
    bash scripts/gates.sh pinned
check "each crate has a dated section for its version" \
    bash scripts/gates.sh changelogs
check "documentation links resolve" bash scripts/gates.sh doclinks

echo
echo "Installers"
check "installer scripts parse" bash -c '
    bash -n forge-agent/install.sh && bash -n forge-agent/update.sh \
      && bash -n bootstrap.sh && bash -n install.sh && bash -n uninstall.sh'
check "bootstrap references paths that exist" bash scripts/test_bootstrap_paths.sh

echo
echo "Repository"
# The single quotes are the point: these expand inside the inner shell at
# check time, not here at parse time.
# shellcheck disable=SC2016
check "working tree is clean" bash -c '[ -z "$(git status --porcelain)" ]'
# Skipped on a detached HEAD, which is what a tag checkout is — the release
# workflow runs this against the tag, where having no upstream is correct
# rather than a fault. Reporting it there is how a gate teaches people to
# ignore gates.
# shellcheck disable=SC2016
check "on a branch with an upstream" bash -c '
    git symbolic-ref -q HEAD >/dev/null || exit 0
    git rev-parse --abbrev-ref --symbolic-full-name "@{u}" >/dev/null'
# shellcheck disable=SC2016
check "nothing unpushed" bash -c '
    git symbolic-ref -q HEAD >/dev/null || exit 0
    n=$(git rev-list --count "@{u}..HEAD" 2>/dev/null || echo 0)
    [ "$n" -eq 0 ] || { echo "$n commit(s) not pushed"; exit 1; }'

if ! $quick; then
    echo
    echo "Builds"
    # A plain build, not only the test build. They are not the same: a field
    # read solely by a test is dead code in the binary, and with warnings
    # denied that is an error CI hits and `cargo test` never does. That
    # happened — found by a Windows gate, reproduced on macOS in one command,
    # and not a platform difference at all.
    check "agent and clients build with warnings denied" \
        env RUSTFLAGS=-D\ warnings cargo build -q -p forge-agent -p forge-agent-proto -p forge-search -p forge-tui-rs
    check "editor builds with warnings denied" \
        env RUSTFLAGS=-D\ warnings cargo build -q -p forge-ide -p forge-proto -p forge-server

    echo
    echo "Tests"
    # Warnings denied here too, not only in the builds above. `cargo build`
    # never compiles a `#[cfg(test)]` item, so a warning that exists only in
    # test code passed this script and failed CI, which sets RUSTFLAGS for
    # every job. That is the same trap as a field only a test reads being dead
    # code in the binary, seen from the other side.
    check "agent, protocol, search, terminal client" \
        env RUSTFLAGS=-D\ warnings cargo test -q -p forge-agent -p forge-agent-proto -p forge-search -p forge-tui-rs
    check "editor" \
        env RUSTFLAGS=-D\ warnings cargo test -q -p forge-ide -p forge-proto -p forge-server
    # The gates themselves. They decide whether a release may ship, so their
    # own behaviour is tested rather than assumed — including that the privacy
    # guard still refuses what it is meant to and still ignores placeholders.
    check "the release gates" \
        env RUSTFLAGS=-D\ warnings cargo test -q -p forge-gates
fi

echo
if [ "$fail" -eq 0 ]; then
    echo "preflight: $pass passed."
    echo
    echo "What this did NOT check — see RELEASING.md:"
    echo "  * the release notes, which no script reads and which is where"
    echo "    identity has actually leaked"
    echo "  * screenshots: crop them, then look at the window title, the tab"
    echo "    paths, the shell prompt and the file tree before attaching"
    echo "  * that the tag is not already on the remote"
    exit 0
fi

echo "preflight: $fail failed, $pass passed."
for n in ${failed_names[@]+"${failed_names[@]}"}; do echo "  - $n"; done
exit 1
