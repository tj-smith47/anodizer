#!/usr/bin/env bash
# Guard: the test suite leaves no file in the checkout.
#
# A test binary runs in its crate's directory, so a Context built from
# Config::default() writes its relative `dist` to crates/<crate>/dist. The
# `**/dist/` line in .gitignore hides that from `git status`, so this lists
# every ignored file under crates/ by name. Run it before the suite, where a
# file it names was left by an earlier run, a manual `cargo run` from a crate
# directory or another test run in the same checkout, and after the suite,
# where a file it names was written by a test (or was left earlier) and that
# test should point `config.dist` (or whatever path it writes) at a
# temporary directory.
#
# Usage: check-suite-left-no-files.sh [--before]
set -euo pipefail

root=$(git rev-parse --show-toplevel)
left=$(git -C "$root" ls-files --others --ignored --exclude-standard -- crates)
if [ -n "$left" ]; then
    if [ "${1:-}" = "--before" ]; then
        echo "check-suite-left-no-files: an earlier run left these ignored files in the checkout:" >&2
        echo "$left" >&2
        echo "Delete them and run the suite again; a test that writes one again is reported after the suite." >&2
    else
        echo "check-suite-left-no-files: these ignored files are in the checkout after the suite (written by this run or an earlier one):" >&2
        echo "$left" >&2
        echo "Delete them and run the suite again; a file that comes back is written by a test, which should write into a temporary directory." >&2
    fi
    exit 1
fi
