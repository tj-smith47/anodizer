#!/usr/bin/env bash
# Guard: the test suite leaves no file in the checkout.
#
# A test binary runs in its crate's directory, so a Context built from
# Config::default() writes its relative `dist` to crates/<crate>/dist. The
# `**/dist/` line in .gitignore hides that from `git status`, so this reads
# the ignored files under crates/ as well. Run it after the suite; a file it
# names is written by a test that should point `config.dist` (or whatever
# path it writes) at a temporary directory.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
left=$(git -C "$root" status --porcelain --ignored=matching --untracked-files=all -- crates \
    | awk '/^!! / { print substr($0, 4) }')
if [ -n "$left" ]; then
    echo "check-suite-left-no-files: the test suite left these in the checkout:" >&2
    echo "$left" >&2
    echo "Remove them and point the test that writes them at a temporary directory." >&2
    exit 1
fi
