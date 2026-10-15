#!/usr/bin/env bash
# Guard: the test suite leaves no file in the checkout.
#
# A test binary runs in its crate's directory, so a Context built from
# Config::default() writes its relative `dist` to crates/<crate>/dist. The
# `**/dist/` line in .gitignore hides that from `git status`, so this lists
# every file under crates/ that the repository's own ignore rules hide (the
# .gitignore files and .git/info/exclude), by name. A file only the user's
# global excludes cover (an editor backup, `.DS_Store`) is the user's own
# and is not listed. Run it before the suite, where a file it names is stale
# from an earlier run, a manual `cargo run` from a crate directory or another
# test run in the same checkout, and after the suite, where a file it names
# was written by a test (or was left earlier) and that test should point
# `config.dist` (or whatever path it writes) at a temporary directory.
#
# Usage: check-suite-left-no-files.sh [--before]
set -euo pipefail

usage="usage: check-suite-left-no-files.sh [--before]"
before=false
case "$#:${1:-}" in
    0:) ;;
    1:--before) before=true ;;
    *)
        echo "check-suite-left-no-files: unknown argument: $*" >&2
        echo "$usage" >&2
        exit 2
        ;;
esac

root=$(git rev-parse --show-toplevel)
excludes=(--exclude-per-directory=.gitignore)
info_exclude=$(git -C "$root" rev-parse --path-format=absolute --git-path info/exclude)
if [ -f "$info_exclude" ]; then
    excludes+=("--exclude-from=$info_exclude")
fi
left=$(git -C "$root" ls-files --others --ignored "${excludes[@]}" -- crates)
if [ -n "$left" ]; then
    if [ "$before" = true ]; then
        echo "check-suite-left-no-files: these ignored files are stale from an earlier run, before the suite starts:" >&2
        echo "$left" >&2
        echo "Delete them, then run the suite; a test that writes one again is reported after the suite." >&2
    else
        echo "check-suite-left-no-files: these ignored files are in the checkout after the suite (written by this run or an earlier one):" >&2
        echo "$left" >&2
        echo "Delete them and run the suite; a file that comes back is written by a test, which should write into a temporary directory." >&2
    fi
    exit 1
fi
