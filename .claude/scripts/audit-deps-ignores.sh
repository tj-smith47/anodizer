#!/usr/bin/env bash
# Guard: every advisory `.cargo/audit.toml` ignores still matches a crate
# version in Cargo.lock.
#
# An ignore outlives its reason once the lockfile moves past the advisory: it
# hides nothing, and it would hide the same advisory again if a later update
# took the crate back into the affected range. cargo-audit is run on the
# lockfile from a directory whose `.cargo/audit.toml` is empty, so it reports
# every advisory that matches, the ignored ones included; an ignored id it
# does not report is stale.
#
# Exit codes: 0 every ignore matches, 1 a stale ignore, 2 the check did not
# run (no cargo-audit, yq or jq; an unreadable config; cargo-audit failed).
set -euo pipefail

LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib"
source "$LIB_DIR/require-bash.sh"
source "$LIB_DIR/plural.sh"

ROOT="${1:-$(git rev-parse --show-toplevel 2>/dev/null || pwd)}"
cd "$ROOT"

CONFIG=".cargo/audit.toml"
LOCK="$ROOT/Cargo.lock"

for tool in yq jq cargo-audit; do
    command -v "$tool" >/dev/null 2>&1 || { echo "audit-deps-ignores: ${tool} is required but not found on PATH." >&2; exit 2; }
done
[[ -f "$LOCK" ]] || { echo "audit-deps-ignores: ${LOCK} not found." >&2; exit 2; }

ignored=()
if [[ -f "$CONFIG" ]]; then
    if ! ids=$(yq -p toml -o json -I0 '.advisories.ignore // []' "$CONFIG"); then
        echo "audit-deps-ignores: cannot read ${CONFIG}." >&2
        exit 2
    fi
    if ! listed=$(jq -r '.[]' <<<"$ids"); then
        echo "audit-deps-ignores: ${CONFIG} advisories.ignore is not a list of advisory ids." >&2
        exit 2
    fi
    while IFS= read -r id; do
        [[ -n "$id" ]] && ignored+=("$id")
    done <<<"$listed"
fi
if ((${#ignored[@]} == 0)); then
    echo "audit-deps-ignores: OK — ${CONFIG} ignores no advisory."
    exit 0
fi

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
# cargo-audit reads the cargo home's `audit.toml` when the directory it runs
# in has none, and its ignores would hide an advisory and report a live ignore
# as stale. An empty config in the run's directory is read in its place.
audit_config="$scratch/.cargo/audit.toml"
mkdir "${audit_config%/*}"
: >"$audit_config"
if ! report=$(cd "$scratch" && cargo audit --json --file "$LOCK" 2>"$scratch/stderr"); then
    # cargo-audit exits 1 when it finds a vulnerability, and still prints the
    # report; anything else is a run that did not finish.
    if ! jq -e '.vulnerabilities' >/dev/null 2>&1 <<<"$report"; then
        echo "audit-deps-ignores: cargo audit did not run on ${LOCK}:" >&2
        cat "$scratch/stderr" >&2
        exit 2
    fi
fi
if ! matched=$(jq -r '[.vulnerabilities.list[]?.advisory.id, (.warnings // {} | .[][]?.advisory.id)] | unique | .[]' <<<"$report"); then
    echo "audit-deps-ignores: cannot read cargo audit's JSON report." >&2
    exit 2
fi

stale=()
for id in "${ignored[@]}"; do
    [[ $'\n'"$matched"$'\n' == *$'\n'"$id"$'\n'* ]] || stale+=("$id")
done
if ((${#stale[@]} > 0)); then
    echo "audit-deps-ignores: FAIL — ${CONFIG} ignores $(plural "${#stale[@]}" advisory advisories) that no crate version in Cargo.lock matches any more:" >&2
    for id in "${stale[@]}"; do
        echo "  ${id}" >&2
    done
    echo "Remove each from advisories.ignore (and its comment): it hides nothing now and would hide the advisory again if an update took the crate back into the affected range." >&2
    exit 1
fi
echo "audit-deps-ignores: OK — every advisory ${CONFIG} ignores ($(plural "${#ignored[@]}" advisory advisories)) still matches a crate version in Cargo.lock."
