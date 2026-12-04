#!/usr/bin/env bash
# Guard: cross-file / cross-job workflow invariants that GitHub Actions cannot
# express as a shared constant (no anchors, no cross-file variables) and that
# therefore live as hand-synced copies. Each copy is correct only while it
# stays byte-identical to its sibling; GHA fails SILENTLY when they drift (a
# stale concurrency group stops serializing, a missing shard is never asserted,
# a forgotten publish secret aborts post-tag). This audit turns each such
# silent drift into a red CI, the repo's standing pattern for workflow lockstep
# (see audit-job-timeouts.sh / audit-gate-mirror.sh).
#
# Checks:
#   1. Determinism shard roster: determinism.yml's matrix shard set ==
#      release.yml's "Assert all shards present" expected=() array.
#   2. Publish secret env block: the preflight gate and the release job carry
#      an identical env map (so the pre-tag gate validates exactly what the
#      post-tag publish consumes), plus identical gpg/apk key `with:` inputs.
#   3. Release trigger gate: ci.yml's RELEASE_BOOTSTRAP env equals the
#      snapshot job's own if:.
#   4. Release/nightly mutex: the group release.yml's publishing runs fall
#      back to renders the same name as nightly.yml's group, both set
#      cancel-in-progress: false, AND release.yml sends the run on its own
#      version-bump commit to a group of its own. Inside the shared group that
#      run waits as the pending one while the release that pushed the bump
#      publishes; the next nightly displaces it as cancelled, and the cancelled
#      run turns the README Release badge red.
#   5. CI-bootstrap artifact: every literal `from-artifact:` and the
#      resolve-release-target default equal the producer's upload name, AND
#      every literal `artifact-workflow:` names the producer workflow's own
#      filename (the NAME and the producing FILE both matter). Scans
#      release.yml AND publish-oidc.yml (both install anodizer from the CI build).
#   6. Atomic tag topology: the auto-tag step pushes the bump commit and the
#      tag together (`--push`, never `--push-tags-only`) and no job re-introduces
#      a deferred branch fast-forward — the shape whose publish-then-advance
#      window raced any push to master.
#   7. Cross-OS suite fallback: the go-task-less fallback in test-os-suite.sh
#      reproduces every cargo pass of the Taskfile `test` target verbatim.
#   8. skip_publishers prose + hosted set: the static input description still
#      names every HOSTED_PUBLISHERS token, AND publish-oidc.yml's copy of
#      HOSTED_PUBLISHERS stays byte-equal to release.yml's (the --skip and
#      --publishers selectors must remain exact complements across the split).
#   9. Tokenless OIDC job: no step of publish-oidc.yml carries an NPM_TOKEN in
#      its env. The job's comment promises the absence, and the absence is what
#      makes the npm publish go through Trusted Publishing at all — a token
#      re-added here silently publishes new package names with it and leaves
#      the Trusted Publisher unexercised.
#  10. One rust-cache per job: no job runs two Swatinem/rust-cache instances,
#      whether direct, through a local composite (setup-rust with cache on,
#      setup-docs), or through anodizer-action's from-source / from-branch /
#      determinism paths. The FIRST instance's post step prunes ~/.cargo/bin
#      down to cargo-installed binaries (rustup's cargo/rustc proxies
#      included), so the second post step finds no `cargo` for its `cargo
#      metadata` and saves a cache it could not scope. The job still passes,
#      so nothing else notices.
#  11. Dispatch wait window: release.yml's dispatch-oidc job polls
#      publish-oidc.yml to a verdict, so its timeout-minutes is at least the
#      longest publish-oidc.yml job timeout plus OIDC_WAIT_MARGIN minutes for
#      the dispatched run's queue time, the run correlation and its teardown.
#      A waiter that times out first fails a release whose publish succeeds.
#      Every publish-oidc.yml job must declare timeout-minutes: a job without
#      one runs under GitHub's 360-minute default, which no waiter covers, and
#      reading it as 0 would let the check pass on exactly that job.
#  12. Clippy on every host OS: clippy reads only the code compiled for the
#      target it checks, so the clippy.toml spawn rule reaches a cfg(windows)
#      spawn only through ci.yml's clippy job (`task clippy:windows`, with the
#      x86_64-pc-windows-gnu target) and a macOS-only spawn only through the
#      macOS test leg (`task clippy` under `runner.os == 'macOS'`, with the
#      clippy component). A step dropped there leaves those spawns unlinted
#      while every job still passes.
#  13. Lint flags from the environment: cargo takes RUSTFLAGS,
#      CARGO_ENCODED_RUSTFLAGS, CARGO_BUILD_RUSTFLAGS and
#      CARGO_TARGET_<triple>_RUSTFLAGS over .cargo/config.toml, merges a config
#      under CARGO_HOME with it, runs clippy-driver through a RUSTC_WRAPPER,
#      takes a toolchain from RUSTUP_TOOLCHAIN and lets RUSTC_BOOTSTRAP enable
#      `-Z crate-attr`, a PATH or a $GITHUB_PATH entry can put another cargo
#      first, a Taskfile `dotenv` loads any of them from a file, and clippy
#      takes CLIPPY_CONF_DIR or a written clippy.toml over the root one. Any of
#      them set in a workflow, an action or the Taskfile (a key at any level,
#      `with:` inputs included, or a name or a config path anywhere in a
#      string, case-folded as a Windows process reads its environment) can
#      allow or drop the spawn lint with nothing in the repository's configs
#      showing it; a wrapper key may name only sccache, and a $GITHUB_PATH
#      write only an entry of GITHUB_PATH_WRITES. Every clippy run there and
#      in the repository's shell scripts (`cargo [+toolchain] [options]
#      clippy`, `cargo-clippy`, `clippy-driver`, read through shfmt's syntax
#      tree with bash's quoting and escapes, inside `sh -c`, `eval`, a
#      here-string and heredocs too) is written literally, keeps
#      `-D warnings` and carries no `-A`, `--allow`, `--cap-lints`,
#      `--force-warn`, `-W warnings`, `--config` or `-Z`; none runs under
#      xargs, and no shell reads its program from a pipe or a file.
set -euo pipefail

LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib"
source "$LIB_DIR/require-bash.sh"
source "$LIB_DIR/scan.sh"

ROOT="${1:-$(git rev-parse --show-toplevel 2>/dev/null || pwd)}"
cd "$ROOT"

command -v yq >/dev/null 2>&1 || { echo "audit-workflow-lockstep: yq is required but not found on PATH." >&2; exit 2; }
command -v jq >/dev/null 2>&1 || { echo "audit-workflow-lockstep: jq is required but not found on PATH." >&2; exit 2; }
command -v shfmt >/dev/null 2>&1 || { echo "audit-workflow-lockstep: shfmt is required but not found on PATH; check 13 reads each clippy command through its syntax tree. Install it from https://github.com/mvdan/sh/releases." >&2; exit 2; }

REL=".github/workflows/release.yml"
OIDC=".github/workflows/publish-oidc.yml"
DET=".github/workflows/determinism.yml"
CI=".github/workflows/ci.yml"
NIGHTLY=".github/workflows/nightly.yml"
RESOLVE=".github/actions/resolve-release-target/action.yml"
SUITE=".claude/scripts/test-os-suite.sh"
TASKFILE="Taskfile.yml"
SETUP_RUST=".github/actions/setup-rust/action.yml"

for f in "$REL" "$OIDC" "$DET" "$CI" "$NIGHTLY" "$RESOLVE" "$SUITE" "$TASKFILE" "$SETUP_RUST"; do
    [[ -f "$f" ]] || { echo "audit-workflow-lockstep: FAIL — ${f} not found." >&2; exit 2; }
done

trap 'exit 2' TERM

failures=""
fail() { failures+="  $1"$'\n'; }

# yq wrapper that hard-fails (exit 2) on a parse error rather than reading an
# empty result and reporting a false pass.
yqr() {
    local out
    if ! out=$(yq "$@"); then
        echo "audit-workflow-lockstep: yq failed on: yq $* — refusing to report a pass on unparsed input." >&2
        # Inside a `< <(yqr …)` process substitution this exit ends only the
        # subshell, so the script itself is signalled to exit 2 too.
        kill -TERM "$$"
        exit 2
    fi
    # Emit a trailing newline: `$(yq …)` already stripped it, and a `while read`
    # consumer drops any final line that lacks one — which would silently skip
    # the LAST from-artifact/artifact-workflow/Taskfile-cmd value from its check.
    printf '%s\n' "$out"
}

# jq wrapper with the same exit 2 on a failure as yqr. Its output streams
# through, since a substitution would drop the NUL separators it prints.
jqr() {
    jq "$@" || {
        echo "audit-workflow-lockstep: jq failed on: jq $* — refusing to report a pass on unread input." >&2
        kill -TERM "$$"
        exit 2
    }
}

sorted_words() { tr ' ' '\n' | sed '/^$/d' | sort | tr '\n' ' '; }

# A shfmt release other than the one CI installs may parse a script another
# way, so a local run would pass or fail where CI does not. The pin is read
# from setup-rust's `Install shfmt` step, the one place it is written.
shfmt_pin=""
shfmt_script=$(yqr -r '[.runs.steps[]? | select(.name == "Install shfmt") | .run // ""] | .[]' "$SETUP_RUST")
while IFS= read -r pin_line; do
    pin_line="${pin_line#"${pin_line%%[![:space:]]*}"}"
    if [[ "$pin_line" == version=* ]]; then
        shfmt_pin="${pin_line#version=}"
    fi
done <<<"$shfmt_script"
if [[ -z "$shfmt_pin" ]]; then
    echo "audit-workflow-lockstep: cannot read the shfmt version from the 'version=' line of ${SETUP_RUST}'s 'Install shfmt' step." >&2
    exit 2
fi
shfmt_found=$(shfmt --version 2>&1) || shfmt_found="none (shfmt --version failed: ${shfmt_found})"
if [[ "$shfmt_found" != "$shfmt_pin" ]]; then
    echo "audit-workflow-lockstep: shfmt on PATH is ${shfmt_found}, but ${SETUP_RUST} pins ${shfmt_pin}, the release CI reads the scripts with. Install it from https://github.com/mvdan/sh/releases/tag/${shfmt_pin}." >&2
    exit 2
fi

# The top-level `&&` terms of a GitHub expression condition, one per line,
# read with the `${{ }}` wrapper, grouping parentheses around the whole
# condition and whitespace outside quoted literals removed, and case-folded:
# GitHub reads context names and compares strings without regard to case.
# Returns 1 for a condition with a top-level `||`, or with quotes or
# parentheses that do not balance, so a caller sees only a conjunction, in
# which every term must hold. A negated group (`!(a && b)`) is one term.
and_terms() {
    local s="$1" flat="" ch i inq=0
    s="${s#"${s%%[![:space:]]*}"}"
    s="${s%"${s##*[![:space:]]}"}"
    if [[ "$s" == "$open_expr"*'}}' ]]; then
        s="${s#"$open_expr"}"
        s="${s%'}}'}"
    fi
    for ((i = 0; i < ${#s}; i++)); do
        ch="${s:i:1}"
        [[ "$ch" == "'" ]] && inq=$((1 - inq))
        if ((inq == 0)) && [[ "$ch" == [[:space:]] ]]; then
            continue
        fi
        flat+="$ch"
    done
    ((inq == 0)) || return 1
    and_terms_flat "$flat"
}
# and_terms on a condition already read into one word. A term in grouping
# parentheses is read again, so `(a) && (b && c)` gives a, b and c, and an
# `||` inside such a group fails as it does at the top.
and_terms_flat() {
    local flat="$1" ch i depth=0 inq=0 start=0
    # Parentheses around the whole condition group nothing.
    while wrapped_whole "$flat"; do
        flat="${flat:1:${#flat}-2}"
    done
    for ((i = 0; i < ${#flat}; i++)); do
        ch="${flat:i:1}"
        [[ "$ch" == "'" ]] && inq=$((1 - inq))
        ((inq == 1)) && continue
        case "$ch" in
            '(') depth=$((depth + 1)) ;;
            ')') depth=$((depth - 1)); ((depth >= 0)) || return 1 ;;
        esac
        if ((depth == 0)); then
            case "${flat:i:2}" in
                '||') return 1 ;;
                '&&')
                    and_term "${flat:start:i-start}" || return 1
                    start=$((i + 2))
                    i=$((i + 1)) ;;
            esac
        fi
    done
    ((depth == 0)) || return 1
    and_term "${flat:start}"
}
# One term of a conjunction: a group is read again, anything else printed.
and_term() {
    if wrapped_whole "$1"; then
        and_terms_flat "$1"
    else
        printf '%s\n' "${1,,}"
    fi
}
# Whether the `(` that opens a word is closed by its last character.
wrapped_whole() {
    local w="$1" ch i depth=0 inq=0
    [[ "$w" == '('*')' ]] || return 1
    for ((i = 0; i < ${#w}; i++)); do
        ch="${w:i:1}"
        [[ "$ch" == "'" ]] && inq=$((1 - inq))
        ((inq == 1)) && continue
        [[ "$ch" == '(' ]] && depth=$((depth + 1))
        [[ "$ch" == ')' ]] && depth=$((depth - 1))
        ((depth == 0)) && break
    done
    ((i == ${#w} - 1))
}
# Whether a condition is a conjunction holding every term given (written as
# and_terms prints them), so the step runs only where each term holds.
condition_requires() {
    local cond="$1" terms want
    shift
    terms=$(and_terms "$cond") || return 1
    for want in "$@"; do
        [[ $'\n'"$terms"$'\n' == *$'\n'"$want"$'\n'* ]] || return 1
    done
}
# Whether a condition is exactly the conjunction of the terms given, so no
# further term can keep the step from running where they hold.
condition_is() {
    local cond="$1" terms n=0
    shift
    condition_requires "$cond" "$@" || return 1
    terms=$(and_terms "$cond")
    while IFS= read -r _; do n=$((n + 1)); done <<<"$terms"
    ((n == $#))
}

# --- 1. Determinism shard roster -------------------------------------------
det_labels=$(yqr -r '.jobs.shard.strategy.matrix.include[].shard' "$DET" | sorted_words)
collect_files REL_EXPECTED -oE -- 'expected=\([^)]*\)' "$REL"
# shellcheck disable=SC2153  # REL_EXPECTED is assigned by name on the line above
rel_expected_raw=$(printf '%s\n' "${REL_EXPECTED[@]}")
if [[ -z "$rel_expected_raw" ]]; then
    fail "shard roster: no 'expected=(…)' assert array found in ${REL}."
else
    rel_expected=$(printf '%s' "$rel_expected_raw" | sed -E 's/expected=\(//; s/\)//' | sorted_words)
    if [[ -z "$det_labels" ]]; then
        fail "shard roster: parsed 0 shard labels from ${DET} matrix."
    elif [[ "$det_labels" != "$rel_expected" ]]; then
        fail "shard roster drift: ${DET} matrix [${det_labels}] != ${REL} assert [${rel_expected}]."
    fi
fi

# --- 2. Publish secret env block -------------------------------------------
pf_env=$(yqr -o=json -I=0 '.jobs.preflight.steps[] | select(.name == "Run anodizer preflight") | .env' "$REL")
rl_env=$(yqr -o=json -I=0 '.jobs.release.steps[] | select(.name == "Run anodizer release --publish-only") | .env' "$REL")
if [[ -z "$pf_env" || "$pf_env" == "null" ]]; then
    fail "secret env: could not read the preflight 'Run anodizer preflight' env block from ${REL}."
elif [[ -z "$rl_env" || "$rl_env" == "null" ]]; then
    fail "secret env: could not read the release publish-only env block from ${REL}."
elif [[ "$pf_env" != "$rl_env" ]]; then
    fail "secret env drift: the preflight gate and the release job env blocks differ — the pre-tag gate no longer validates what the post-tag publish consumes."
fi

pf_keys=$(yqr -o=json -I=0 '.jobs.preflight.steps[] | select(.name == "Run anodizer preflight") | [.with["gpg-private-key"], .with["apk-private-key"]]' "$REL")
rl_keys=$(yqr -o=json -I=0 '.jobs.release.steps[] | select(.name == "Run anodizer release --publish-only") | [.with["gpg-private-key"], .with["apk-private-key"]]' "$REL")
if [[ "$pf_keys" != "$rl_keys" ]]; then
    fail "secret env drift: gpg/apk key with-inputs differ between preflight [${pf_keys}] and release [${rl_keys}]."
fi

# --- 3. Release trigger gate -----------------------------------------------
# ci.yml's test job gates the release-binary bootstrap build/upload on
# RELEASE_BOOTSTRAP, and the snapshot job that consumes the uploaded artifact
# gates itself on the same expression. When the two drift, `snapshot` (needs:
# test) waits on an `anodizer-linux` artifact the test job never uploaded.
# Compare with the `${{ }}` wrapper and the `&& matrix.os == …` tail stripped,
# so only the trigger half has to match.
strip_gate() { sed -E 's/^\$\{\{[[:space:]]*//; s/[[:space:]]*\}\}$//; s/^\(//; s/\)[[:space:]]*&&.*$//; s/[[:space:]]+/ /g; s/^ //; s/ $//'; }
boot_env=$(yqr -r '.jobs.test.env.RELEASE_BOOTSTRAP' "$CI")
snap_if=$(yqr -r '.jobs.snapshot.if' "$CI")
if [[ -z "$boot_env" || "$boot_env" == "null" ]]; then
    fail "bootstrap gate: could not read .jobs.test.env.RELEASE_BOOTSTRAP from ${CI}."
elif [[ -z "$snap_if" || "$snap_if" == "null" ]]; then
    fail "bootstrap gate: could not read .jobs.snapshot.if from ${CI}."
else
    boot_gate=$(printf '%s' "$boot_env" | strip_gate)
    snap_gate=$(printf '%s' "$snap_if" | strip_gate)
    if [[ "$boot_gate" != "$snap_gate" ]]; then
        fail "bootstrap gate drift: ${CI} RELEASE_BOOTSTRAP [${boot_gate}] != snapshot if [${snap_gate}] — snapshot would wait on an artifact the test job never uploaded."
    fi
fi

# --- 4. Release/nightly mutex ----------------------------------------------
# `ci word` builds a pattern that matches each letter of word in either case,
# for the function names, the context names and the startsWith subject. The
# runner looks up functions, named values and context properties
# case-insensitively: actions/runner ExpressionConstants.cs and
# ExpressionParser.cs key them with StringComparer.OrdinalIgnoreCase, and
# DictionaryContextData (the github context's type) does the same.
ci() {
    local word="$1" out="" ch i
    for ((i = 0; i < ${#word}; i++)); do
        ch="${word:i:1}"
        out+="[${ch,}${ch^}]"
    done
    printf '%s' "$out"
}
sp='[[:space:]]*'
q="'"
# shellcheck disable=SC2016  # the text is matched as written, not expanded
open_expr='${{'

or='[|][|]'
# `format('…{0}…', <arg>)` with the literal before and after {0} captured,
# each as two groups (the text, then its last character). A doubled quote is
# GitHub's escaped quote inside a literal.
fmt_call() {
    printf '%s\\(%s%s(([^%s{]|%s%s)*)\\{0\\}(([^%s]|%s%s)*)%s%s,%s%s%s\\)' \
        "$(ci format)" "$sp" "$q" "$q" "$q" "$q" "$q" "$q" "$q" "$q" "$sp" "$sp" "$1" "$sp"
}
# A format literal's text with each escaped quote read as one quote.
unquote() {
    printf '%s' "${1//"$q$q"/"$q"}"
}
ctx_repo="$(ci github)\\.$(ci repository)"
ctx_run="$(ci github)\\.$(ci run_id)"
ctx_msg="$(ci github)\\.$(ci event)\\.$(ci workflow_run)\\.$(ci head_commit)\\.$(ci message)"
repo_fmt=$(fmt_call "$ctx_repo")
run_fmt=$(fmt_call "$ctx_run")
# A group is compared by the name it renders to, with the repository written
# as <repo>. Three shapes are read, each anchored at both ends so every
# character of the group is in the name:
#   release-${{ github.repository }}           text around the bare variable
#   ${{ format('release-{0}', github.repository) }}   text around the format call
#   ${{ <condition> || format(…, github.repository) }}  release.yml only
# The third is read only with `fallback`, because only release.yml's condition
# is checked (the bump-commit pattern below). In any other group the condition
# could send some runs elsewhere, so it is not read. A group in none of these
# shapes prints nothing.
render_group() {
    local g="$1" fallback="${2:-}"
    local re_var="^([^\$]*)\\\$\\{\\{${sp}${ctx_repo}${sp}\\}\\}([^\$]*)\$"
    local re_fmt="^([^\$]*)\\\$\\{\\{${sp}${repo_fmt}${sp}\\}\\}([^\$]*)\$"
    # Outside a quoted literal the condition holds no `}`, so it cannot run
    # across a `}}…${{` into a second expression in front; inside one (a
    # format string's `${0}`, `{{0}}` or `}}`) any character is text.
    # Grouping parentheses around the fallback arm are read here; the
    # bump-commit check below holds that they balance.
    local re_arm="^([^\$]*)\\\$\\{\\{([^}']|'[^']*')*${or}${sp}[([:space:]]*${repo_fmt}[)[:space:]]*\\}\\}([^\$]*)\$"
    if [[ "$g" =~ $re_var ]]; then
        printf '%s<repo>%s' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}"
    elif [[ "$g" =~ $re_fmt ]]; then
        printf '%s%s<repo>%s%s' "${BASH_REMATCH[1]}" "$(unquote "${BASH_REMATCH[2]}")" "$(unquote "${BASH_REMATCH[4]}")" "${BASH_REMATCH[6]}"
    elif [[ -n "$fallback" && "$g" =~ $re_arm ]]; then
        # Group 2 is the condition.
        printf '%s%s<repo>%s%s' "${BASH_REMATCH[1]}" "$(unquote "${BASH_REMATCH[3]}")" "$(unquote "${BASH_REMATCH[5]}")" "${BASH_REMATCH[7]}"
    elif [[ "$g" != *"$open_expr"* ]]; then
        printf '%s' "$g"
    fi
}
# shellcheck disable=SC2016  # the text is printed as written, not expanded
bump_shape='${{ startsWith(github.event.workflow_run.head_commit.message, '\''chore(release): bump'\'') && format('\''release-bump-{0}'\'', github.run_id) || format('\''release-{0}'\'', github.repository) }}'
rel_grp=$(yqr -r '.concurrency.group' "$REL")
ngt_grp=$(yqr -r '.concurrency.group' "$NIGHTLY")
rel_shared=$(render_group "$rel_grp" fallback)
ngt_shared=$(render_group "$ngt_grp")
if [[ -z "$rel_shared" ]]; then
    fail "mutex drift: cannot read the name release concurrency group [${rel_grp}] falls back to. Write it as ${bump_shape}."
fi
if [[ -z "$ngt_shared" ]]; then
    fail "mutex drift: cannot read the name nightly concurrency group [${ngt_grp}] renders. Write it as release-\${{ github.repository }} or \${{ format('release-{0}', github.repository) }}; a condition or text around the expression can take a nightly out of the release's group."
fi
# GitHub treats concurrency group names case-insensitively, so the names are
# compared case-folded.
if [[ -n "$rel_shared" && -n "$ngt_shared" && "${rel_shared,,}" != "${ngt_shared,,}" ]]; then
    fail "mutex drift: release concurrency group [${rel_grp}] falls back to [${rel_shared}], nightly [${ngt_grp}] renders [${ngt_shared}] — the serialization stops locking."
fi
# The run on the version-bump commit must get a group of its own. The pattern
# covers the expression from `${{` to `}}`: text around it changes the shared
# name, which the check above reports. It accepts spacing and line breaks
# between tokens, function and context names in any case, the subject in any case
# (startsWith ignores case) and grouping parentheses, a run of `(` before each
# operand and of `)` after it, that keep the expression
# `(startsWith(…) && format(…)) || format(…)`. A `!` before startsWith, a
# comparison after it, the two arms swapped or parentheses that put the `||`
# inside the `&&` arm is reported.
subject="$(ci chore)\\($(ci release)\\): $(ci bump)"
starts_call="$(ci startswith)\\(${sp}${ctx_msg}${sp},${sp}${q}${subject}${q}${sp}\\)"
opens="((\\(${sp})*)"
closes="((\\)${sp})*)"
bump_re="^\\\$\\{\\{${sp}${opens}${starts_call}${sp}${closes}&&${sp}${opens}${run_fmt}${sp}${closes}"
bump_re+="${or}${sp}${opens}${repo_fmt}${sp}${closes}\\}\\}\$"
# The number of parentheses in a run.
parens() {
    local p="${1//[^()]/}"
    printf '%s' "${#p}"
}
rel_expr="$rel_grp"
if [[ "$rel_expr" == *"$open_expr"* ]]; then
    rel_expr="${open_expr}${rel_expr#*"$open_expr"}"
    rel_expr="${rel_expr%'}}'*}}}"
fi
bump_ok=false
if [[ "$rel_expr" =~ $bump_re ]]; then
    # Runs, by capture group: before startsWith (1), after it (3), before the
    # bump arm (5), after it (11), before the fallback arm (13), after it (19).
    # The `)` after startsWith close only `(` before it. The `)` after the
    # bump arm close every `(` opened between `&&` and the bump arm and may
    # close more (`left >= 0`), so no `(` opened inside the `&&` arm is still
    # open at the `||`; a `(` still open there groups the whole `a && b || c`.
    # The `)` at the end close what is left open.
    p1=$(parens "${BASH_REMATCH[1]}") p3=$(parens "${BASH_REMATCH[3]}")
    p5=$(parens "${BASH_REMATCH[5]}") p11=$(parens "${BASH_REMATCH[11]}")
    p13=$(parens "${BASH_REMATCH[13]}") p19=$(parens "${BASH_REMATCH[19]}")
    left=$((p1 - p3 - (p11 - p5)))
    if ((p3 <= p1 && p5 <= p11 && left >= 0 && p19 == left + p13)); then
        bump_ok=true
    fi
fi
if [[ -n "$rel_shared" && "$bump_ok" == false ]]; then
    fail "bump-commit displacement: release concurrency group [${rel_grp}] does not give the run on the version-bump commit a group of its own; the audit reads it in the shape ${bump_shape}. In the shared group that run waits as the pending run while the release publishes, a nightly cancels it, and the cancelled run turns the README Release badge red."
fi
rel_cip=$(yqr -r '.concurrency["cancel-in-progress"]' "$REL")
ngt_cip=$(yqr -r '.concurrency["cancel-in-progress"]' "$NIGHTLY")
if [[ "$rel_cip" != "false" || "$ngt_cip" != "false" ]]; then
    fail "mutex drift: cancel-in-progress must be false on both (release=${rel_cip}, nightly=${ngt_cip}); a cancel breaks the publish mutex."
fi

# --- 5. CI-bootstrap artifact ----------------------------------------------
producer=$(yqr -r '.jobs.test.steps[] | select(.name == "Upload release binary") | .with.name' "$CI")
if [[ -z "$producer" || "$producer" == "null" ]]; then
    fail "bootstrap artifact: could not read the producer upload name from ${CI}."
else
    for f in "$CI" "$REL" "$OIDC"; do
        while IFS= read -r val; do
            [[ -z "$val" ]] && continue
            # A GHA expression (e.g. the resolve output) is not a literal
            # name, but a quoted literal in VALUE position inside it — the
            # operand right after a `&&` or `||` — is what the expression
            # can evaluate to, so every non-empty one must be the producer's
            # name. A literal used as a comparison operand
            # (`inputs.publish_version == 'latest'`) names nothing the
            # action downloads and is not checked.
            # shellcheck disable=SC2016  # the literal ${{ is the match target, not an expansion
            case "$val" in
                *'${{'*)
                    rest="$val"
                    while [[ "$rest" =~ (\&\&|\|\|)[[:space:]]*\'([^\']*)\'(.*)$ ]]; do
                        lit="${BASH_REMATCH[2]}"
                        rest="${BASH_REMATCH[3]}"
                        [[ -z "$lit" ]] && continue
                        if [[ "$lit" != "$producer" ]]; then
                            fail "bootstrap artifact drift: literal '${lit}' inside from-artifact expression in ${f} != producer '${producer}'."
                        fi
                    done
                    continue
                    ;;
            esac
            if [[ "$val" != "$producer" ]]; then
                fail "bootstrap artifact drift: literal from-artifact '${val}' in ${f} != producer '${producer}'."
            fi
        done < <(yqr -r '.. | select(tag == "!!map" and has("from-artifact")) | .["from-artifact"]' "$f")
    done
    # resolve-release-target's shell default (the non-empty branch).
    collect_files RESOLVE_DEFAULTS -oE -- 'from_artifact="[^"]+"' "$RESOLVE"
    for rv in "${RESOLVE_DEFAULTS[@]}"; do
        rv="${rv#from_artifact=\"}"
        rv="${rv%\"}"
        [[ "$rv" == "$producer" ]] || fail "bootstrap artifact drift: resolve-release-target default '${rv}' != producer '${producer}'."
    done
fi

# Second half of the bootstrap contract: every literal `artifact-workflow:`
# consumer must name the producer workflow's own FILENAME. Derived from $CI (the
# single producer reference already used above), not a second hardcoded copy of
# the string being protected. The release `workflow_run` trigger keys on the
# workflow NAME, not the filename, so a file rename is not otherwise a loud
# failure — a stale artifact-workflow 404s only at post-tag publish time.
producer_wf=$(basename "$CI")
for f in "$CI" "$REL" "$OIDC"; do
    while IFS= read -r wf; do
        [[ -z "$wf" ]] && continue
        # A GHA expression is not a literal filename.
        # shellcheck disable=SC2016  # the literal ${{ is the match target, not an expansion
        case "$wf" in
            *'${{'*) continue ;;
        esac
        if [[ "$wf" != "$producer_wf" ]]; then
            fail "bootstrap artifact drift: literal artifact-workflow '${wf}' in ${f} != producer workflow '${producer_wf}'."
        fi
    done < <(yqr -r '.. | select(tag == "!!map" and has("artifact-workflow")) | .["artifact-workflow"]' "$f")
done

# --- 6. Atomic tag topology ------------------------------------------------
# `--push-tags-only` leaves the version-sync bump commit reachable only from the
# tag and needs a separate post-publish branch fast-forward; any push reaching
# master inside that window makes the fast-forward impossible (422, release half
# published). `--push` is atomic — branch HEAD and tag are pushed together, or the tag job
# fails before anything publishes.
# Matched as a whole word (the args are space-padded first): `--push` is a
# prefix of `--push-tags-only` and `--push-dry-run`, and both of those leave the
# branch un-pushed — a substring match would pass them.
tag_args=$(yqr -r '.jobs.tag.steps[] | select(.name == "Auto-tag release") | .with.args' "$REL")
case "$tag_args" in
    "" | null)
        fail "tag topology: could not read the auto-tag step args from ${REL}." ;;
    *) case " ${tag_args} " in
        *" --push-tags-only "*)
            fail "tag topology: the auto-tag step passes --push-tags-only [${tag_args}] — the deferred-branch shape races any push to master. Use --push." ;;
        *" --push-dry-run "*)
            fail "tag topology: the auto-tag step passes --push-dry-run [${tag_args}] — it only prints the push commands, so no tag ever reaches the remote." ;;
        *" --push "*) ;;
        *)
            fail "tag topology: the auto-tag step args [${tag_args}] push nothing — the cut tag would never reach the remote." ;;
    esac ;;
esac
if [[ "$(yqr -r '.jobs | has("advance-master")' "$REL")" != "false" ]]; then
    fail "tag topology: ${REL} re-introduces an advance-master job — with an atomic tag push there is no stranded bump commit left to fast-forward onto."
fi

# --- 7. Cross-OS suite fallback parity -------------------------------------
# test-os-suite.sh runs `task test` when go-task is present; its fallback (for
# validation hosts that lack go-task) hand-reproduces the Taskfile `test`
# passes. Assert every cargo pass in the Taskfile `test` target appears verbatim
# in the fallback, so a pass added to `task test` can't silently bypass the
# go-task-less hosts.
while IFS= read -r cmd; do
    [[ "$cmd" == cargo* ]] || continue
    grep -Fq -- "$cmd" "$SUITE" || fail "cross-OS suite fallback: Taskfile 'test' pass [${cmd}] missing from ${SUITE} — a go-task-less host would run a different suite than 'task test'."
done < <(yqr -r '.tasks.test.cmds[]' "$TASKFILE")

# --- 8. skip_publishers prose vs hosted set --------------------------------
# The skip_publishers input DESCRIPTION is static (a GHA inputs.*.description
# cannot read env), so it names the always-skipped hosted publishers as prose.
# Assert every HOSTED_PUBLISHERS token still appears in that prose, so a change
# to the hosted set fails CI here instead of leaving stale operator-facing docs.
# Presence-only — reworded prose still passes; only a dropped/renamed publisher
# trips it.
sp_desc=$(yqr -r '.on.workflow_dispatch.inputs.skip_publishers.description' "$REL")
hosted=$(yqr -r '.env.HOSTED_PUBLISHERS' "$REL")
if [[ -z "$sp_desc" || "$sp_desc" == "null" ]]; then
    fail "skip_publishers prose: could not read the skip_publishers input description from ${REL}."
elif [[ -z "$hosted" || "$hosted" == "null" ]]; then
    fail "skip_publishers prose: could not read env.HOSTED_PUBLISHERS from ${REL}."
else
    for pub in ${hosted//,/ }; do
        [[ -z "$pub" ]] && continue
        case "$sp_desc" in
            *"$pub"*) ;;
            *) fail "skip_publishers prose drift: description does not name hosted publisher '${pub}' (HOSTED_PUBLISHERS='${hosted}') — the always-skipped set changed but the operator-facing prose is stale." ;;
        esac
    done
fi

# The main release job --skip=s HOSTED_PUBLISHERS; publish-oidc.yml --publishers=es
# the same set. GHA has no cross-file constant, so the two copies must stay
# byte-equal or the selectors stop being exact complements (a mismatch
# double-publishes or silently drops a hosted publisher).
oidc_hosted=$(yqr -r '.env.HOSTED_PUBLISHERS' "$OIDC")
if [[ -z "$oidc_hosted" || "$oidc_hosted" == "null" ]]; then
    fail "hosted set: could not read env.HOSTED_PUBLISHERS from ${OIDC}."
elif [[ "$oidc_hosted" != "$hosted" ]]; then
    fail "hosted set drift: ${OIDC} HOSTED_PUBLISHERS [${oidc_hosted}] != ${REL} [${hosted}] — the main job's --skip set and the OIDC job's --publishers set are no longer complements."
fi

# --- 9. publish-oidc.yml carries no npm token ------------------------------
# The whole point of the split job is that npm authenticates from the job's OIDC
# context. An NPM_TOKEN re-added to any step reverts that silently: `auth: auto`
# picks the token for every package name that does not exist yet, and a stale
# one takes PyPI and crates.io down with it through the shared preflight.
while IFS= read -r env_key; do
    [[ -z "$env_key" || "$env_key" == "null" ]] && continue
    case "${env_key^^}" in
        *NPM_TOKEN*) fail "tokenless OIDC job: ${OIDC} sets '${env_key}' — this job publishes npm through Trusted Publishing and must carry no npm token (a brand-new package name goes through manual-publish.yml instead)." ;;
    esac
done < <(yqr -r '[.env // {}] + [.jobs[].env // {}] + [.jobs[].steps[]?.env // {}] | .[] | keys[]' "$OIDC")

# --- 10. One rust-cache per job --------------------------------------------
# Which local composites carry a rust-cache step, and the input that turns it
# off. Derived from the composites themselves so a composite that gains a
# rust-cache step without an entry here fails the audit instead of slipping
# through as "not counted".
declare -A COMPOSITE_CACHE_OFF=(
    ["./.github/actions/setup-rust"]="cache"
    ["./.github/actions/setup-docs"]=""
)
for action_yml in .github/actions/*/action.yml; do
    action_dir="./${action_yml%/action.yml}"
    if grep -q 'uses: Swatinem/rust-cache' "$action_yml"; then
        [[ -v COMPOSITE_CACHE_OFF["$action_dir"] ]] || fail "rust-cache per job: composite ${action_dir} carries a Swatinem/rust-cache step but is unknown to this audit — add it to COMPOSITE_CACHE_OFF."
    elif [[ -v COMPOSITE_CACHE_OFF["$action_dir"] ]]; then
        fail "rust-cache per job: composite ${action_dir} no longer carries a Swatinem/rust-cache step — drop it from COMPOSITE_CACHE_OFF."
    fi
done
# anodizer-action provisions its own rust-cache whenever it builds from source
# (classify.sh: determinism, from-source, or from-branch set needs_cargo_cache).
for wf in .github/workflows/*.yml; do
    while IFS= read -r job; do
        [[ -z "$job" ]] && continue
        count=0
        # `|` rather than a tab: read collapses runs of IFS whitespace, so an
        # empty middle field would shift the columns.
        while IFS='|' read -r uses cache_input from_source from_branch determinism; do
            [[ -z "$uses" || "$uses" == "null" ]] && continue
            case "$uses" in
                Swatinem/rust-cache@*) count=$((count + 1)) ;;
                tj-smith47/anodizer-action@*)
                    if [[ "$from_source" == "true" || "$determinism" == "true" || ( -n "$from_branch" && "$from_branch" != "null" ) ]]; then
                        count=$((count + 1))
                    fi
                    ;;
                ./.github/actions/*)
                    if [[ -v COMPOSITE_CACHE_OFF["$uses"] ]]; then
                        off_input="${COMPOSITE_CACHE_OFF[$uses]}"
                        if [[ -z "$off_input" || "$cache_input" != "false" ]]; then
                            count=$((count + 1))
                        fi
                    fi
                    ;;
            esac
        done < <(yqr -r ".jobs[\"${job}\"].steps[]? | [.uses, .with.cache, .with[\"from-source\"], .with[\"from-branch\"], .with.determinism] | map(. // \"\") | join(\"|\")" "$wf")
        if (( count > 1 )); then
            fail "rust-cache per job: ${wf} job '${job}' runs ${count} Swatinem/rust-cache instances (direct, via a local composite, or via anodizer-action from-source/from-branch/determinism) — the first post step deletes the rustup proxies from ~/.cargo/bin and the second cannot run cargo metadata. Keep one."
        fi
    done < <(yqr -r '.jobs | keys[]' "$wf")
done

# --- 11. Dispatch wait window ----------------------------------------------
OIDC_WAIT_MARGIN=15
wait_timeout=$(yqr -r '.jobs["dispatch-oidc"]["timeout-minutes"] // 0' "$REL")
while IFS= read -r job; do
    [[ -n "$job" ]] || continue
    fail "dispatch wait window: ${OIDC} job '${job}' declares no timeout-minutes, so it runs under GitHub's 360-minute default and no waiter in ${REL} covers it. Declare one."
done < <(yqr -r '.jobs | to_entries[] | select(.value["timeout-minutes"] == null) | .key' "$OIDC")
waited_timeout=$(yqr -r '[.jobs[]["timeout-minutes"] // 0] | max' "$OIDC")
if (( wait_timeout < waited_timeout + OIDC_WAIT_MARGIN )); then
    fail "dispatch wait window: ${REL} job 'dispatch-oidc' has timeout-minutes ${wait_timeout}, below ${OIDC}'s longest job timeout (${waited_timeout}) plus the ${OIDC_WAIT_MARGIN}-minute margin — the waiter would time out before the publish it waits on."
fi

# --- 12. Clippy on every host OS -------------------------------------------
windows_clippy=$(yqr -r '[.jobs.clippy.steps[]? | select(.run == "task clippy:windows")] | length' "$CI")
windows_target=$(yqr -r '[.jobs.clippy.steps[]? | select(.uses == "./.github/actions/setup-rust") | .with.targets // "" | select(test("x86_64-pc-windows-gnu"))] | length' "$CI")
if (( windows_clippy == 0 || windows_target == 0 )); then
    fail "clippy per host OS: ${CI} job 'clippy' must run 'task clippy:windows' with the x86_64-pc-windows-gnu target set up — without it no cfg(windows) spawn is linted."
fi
# The macOS clippy step's if: is read as a parsed condition that is exactly
# runner.os == 'macOS': an `||`, a negation or a further `&&` term that could
# skip it on macOS does not count.
macos_clippy=0
while IFS= read -r clippy_if; do
    if condition_is "$clippy_if" "runner.os=='macos'"; then
        macos_clippy=1
    fi
done < <(yqr -r '.jobs.test.steps[]? | select(.run == "task clippy") | .if // ""' "$CI")
macos_leg=$(yqr -r '[.jobs.test.strategy.matrix.os[]? | select(. == "macos-latest")] | length' "$CI")
# The component input is read as the macOS leg renders it: a plain list
# naming clippy installs it on every leg, and an expression installs it on
# macOS only when its condition is that leg. GitHub compares strings and
# reads context names case-insensitively and allows grouping parentheses, so
# the condition is compared case-folded and the parentheses are counted: the
# opening ones before the condition are closed after it, after 'clippy' or
# after '' (the condition, the && arm or the whole expression grouped).
macos_component=0
macos_shape="^[\$][{][{]([(]*)([a-zA-Z._]+==[^&|()]+)([)]*)&&'clippy'([)]*)[|][|]''([)]*)[}][}]$"
while IFS= read -r components; do
    if [[ "$components" != *'${{'* ]]; then
        [[ " ${components//,/ } " =~ [[:space:]]clippy[[:space:]] ]] && macos_component=1
    elif [[ "${components//[[:space:]]/}" =~ $macos_shape ]]; then
        condition="${BASH_REMATCH[2],,}"
        opened=${#BASH_REMATCH[1]}
        closed=$(( ${#BASH_REMATCH[3]} + ${#BASH_REMATCH[4]} + ${#BASH_REMATCH[5]} ))
        if (( opened == closed )) && [[ "$condition" == "matrix.os=='macos-latest'" || "$condition" == "runner.os=='macos'" ]]; then
            macos_component=1
        fi
    fi
done < <(yqr -r '.jobs.test.steps[]? | select(.uses == "./.github/actions/setup-rust") | .with.components // ""' "$CI")
if (( macos_clippy == 0 || macos_component == 0 || macos_leg == 0 )); then
    fail "clippy per host OS: ${CI} job 'test' must keep its macos-latest leg, install the clippy component there and run 'task clippy' under runner.os == 'macOS' — without it no macOS-only spawn is linted."
fi
# continue-on-error turns a clippy finding into a passed step.
while IFS= read -r ignored; do
    [[ -n "$ignored" ]] || continue
    fail "clippy per host OS: ${CI} ${ignored} sets continue-on-error, so a disallowed spawn it finds does not fail CI. Remove it."
done < <(yqr -r '
    (.jobs | to_entries[] | select(.key == "clippy" or .key == "test") | select(.value | has("continue-on-error") and .["continue-on-error"] != false) | "job " + (.value.name // .key)),
    ([.jobs.clippy.steps[]?, .jobs.test.steps[]?] | .[] | select(.run == "task clippy:windows" or .run == "task clippy") | select(has("continue-on-error") and .["continue-on-error"] != false) | "step " + (.name // .run))' "$CI")

# --- 13. Lint flags from the environment -----------------------------------
shopt -s globstar nullglob
LINT_FLAG_FILES=(.github/workflows/*.yml .github/workflows/*.yaml .github/actions/**/action.yml .github/actions/**/action.yaml "$TASKFILE")
LINT_SCRIPT_CANDIDATES=(scripts/** .claude/scripts/** packaging/** .github/actions/**)
shopt -u globstar nullglob
# A Taskfile `includes:` entry is a Taskfile of its own, whose commands Task
# runs like the root's; an included file's includes are followed too.
taskfile_queue=("$TASKFILE")
declare -A taskfile_seen=(["$TASKFILE"]=1)
while ((${#taskfile_queue[@]})); do
    tf="${taskfile_queue[0]}"
    taskfile_queue=("${taskfile_queue[@]:1}")
    while IFS= read -r inc; do
        [[ -n "$inc" ]] || continue
        inc="$(dirname "$tf")/${inc#./}"
        [[ -d "$inc" ]] && inc="$inc/Taskfile.yml"
        [[ -n "${taskfile_seen["$inc"]:-}" ]] && continue
        taskfile_seen["$inc"]=1
        if [[ -f "$inc" ]]; then
            LINT_FLAG_FILES+=("$inc")
            taskfile_queue+=("$inc")
        else
            fail "lint flags: ${tf} includes ${inc}, which is not a file the check can read, so its commands are not read. Include a Taskfile in the repository."
        fi
    done < <(yqr -r '(.includes // {}) | to_entries[] | (.value | select(tag == "!!str")) // .value.taskfile // ""' "$tf")
done
# Files under the script roots that no shell runs: installer sources makensis
# and WiX read, and the jq programs `jq -f` reads (jq starts no process).
LINT_DATA_FILES='\.(nsi|wxs|jq|md|json|txt|yml|yaml)$'
# pwsh scripts shfmt cannot read, each with the sha256 of the text reviewed by
# hand and the reason it lowers no lint; an edit changes the digest and
# fails until the text is read again.
HAND_READ_SCRIPTS=(
    # Run on the developer's Windows host by `task test:os`, never in CI; it
    # runs cargo test and cargo nextest, no clippy, and sets PATH only to the
    # installer tools of that host.
    $'.claude/scripts/test-os-windows.ps1\t55af47528a794cc569098f7da3a9dc4b07940e4e8480b0a25d11c30dc6254c2e'
)
# RUSTC_BOOTSTRAP lets a stable rustc take `-Z crate-attr=allow(…)`,
# RUSTUP_TOOLCHAIN picks a nightly that takes it with no flag at all, and a
# CARGO_ALIAS_<NAME> defines a cargo subcommand, `clippy` included.
LINT_FLAG_VARS='RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_RUSTFLAGS|CARGO_TARGET_[A-Z0-9_]+_RUSTFLAGS|CLIPPY_CONF_DIR|CLIPPY_ARGS|CARGO_HOME|RUSTC_BOOTSTRAP|RUSTUP_TOOLCHAIN|CARGO_ALIAS_[A-Z0-9_]+'
# Cargo runs `<wrapper> clippy-driver rustc …`, so a wrapper can append any
# flag. sccache is named in one place only, setup-rust's GITHUB_ENV_WRITES
# entry, so no key may name a wrapper.
LINT_WRAPPER_VARS='RUSTC_WRAPPER|CARGO_BUILD_RUSTC_WRAPPER|RUSTC_WORKSPACE_WRAPPER|CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER'
LINT_FLAG_MENTION="(^|[^A-Za-z0-9_])(${LINT_FLAG_VARS}|${LINT_WRAPPER_VARS})([^A-Za-z0-9_]|$)"
# A PATH set before a clippy run, or a directory appended to $GITHUB_PATH,
# can put another `cargo` or `cargo-clippy` ahead of the real one; pwsh sets
# it as Env:PATH through Set-Item, New-Item or Set-Content too.
PATH_ASSIGNMENT='(^|[^A-Za-z0-9_])(PATH)[[:space:]]*([+]?=|<<)|(^|[^A-Za-z0-9_])env:(PATH)([^A-Za-z0-9_]|$)'
GITHUB_PATH_MENTION='(^|[^A-Za-z0-9_])(GITHUB_PATH)([^A-Za-z0-9_]|$)'
CARGO_FILE='(^|[/\\])(cargo|cargo-clippy|clippy-driver)(\.[A-Za-z0-9]+)?$'
# The writes to $GITHUB_PATH a step may make, as <file> TAB <step name> TAB
# <the line, trimmed> TAB <the line that sets the directory written, trimmed,
# or - when the write line names it>, each a directory that holds the named
# tools and no cargo or clippy.
GITHUB_PATH_WRITES=(
    # WiX v3's bin directory, which the hosted Windows image ships off PATH.
    $'.github/workflows/ci.yml\tSet up WiX (MSI determinism test)\tprintf \'%s\\n\' \'C:\\Program Files (x86)\\WiX Toolset v3.14\\bin\' >> "$GITHUB_PATH"\t-'
    # choco's fixed LLVM and NASM prefixes for the clang-cl determinism guard.
    $'.github/workflows/ci.yml\tEnsure clang-cl + nasm present\tprintf \'%s\\n\' \'C:\\Program Files\\LLVM\\bin\' >> "$GITHUB_PATH"\t-'
    $'.github/workflows/ci.yml\tEnsure clang-cl + nasm present\tprintf \'%s\\n\' \'C:\\Program Files\\NASM\'     >> "$GITHUB_PATH"\t-'
    # setup-rust's $RUNNER_TEMP directories, each holding only the
    # checksummed release binaries its step downloaded.
    $'.github/actions/setup-rust/action.yml\tInstall nfpm\tprintf \'%s\\n\' "$dir" >> "$GITHUB_PATH"\tdir="${RUNNER_TEMP:-/tmp}/nfpm"'
    $'.github/actions/setup-rust/action.yml\tInstall shfmt\tprintf \'%s\\n\' "$dir" >> "$GITHUB_PATH"\tdir="${RUNNER_TEMP:-/tmp}/shfmt"'
    $'.github/actions/setup-rust/action.yml\tInstall cosign and syft\tprintf \'%s\\n\' "$dir" >> "$GITHUB_PATH"\tdir="${RUNNER_TEMP:-/tmp}/covtools"'
    $'.github/actions/setup-rust/action.yml\tInstall zig\tprintf \'%s\\n\' "$dir" >> "$GITHUB_PATH"\tdir="${RUNNER_TEMP:-/tmp}/zig"'
)
# The one place a rustc wrapper is named: setup-rust exports sccache for
# every later step of a job whose sccache server started, as <file> TAB
# <step name> TAB <the line, trimmed>. SCCACHE_PROBE is the line that
# starts the server, and the export is the first line of its success branch.
# The server it starts never exits idle (SCCACHE_IDLE_TIMEOUT=0): one that
# did would be started again by a later compile, which repeats the startup
# read the probe is there to make once. SCCACHE_STEP_BODY is every
# non-empty line of the step's `run:`, trimmed and in order: a line added
# beside these could write the wrapper a second time under a split name,
# stop the server after the probe or replace the sccache command, and no
# reading of single lines finds all of those.
SCCACHE_PROBE='if started=$(SCCACHE_IDLE_TIMEOUT=0 sccache --start-server 2>&1); then'
SCCACHE_STEP_BODY=(
    'for wait in 0 5 5; do'
    'sleep "$wait"'
    'sccache --stop-server >/dev/null 2>&1 || true'
    "$SCCACHE_PROBE"
    'printf '"'%s\\n' 'RUSTC_WRAPPER=sccache'"' >> "$GITHUB_ENV"'
    'exit 0'
    'fi'
    'done'
    'reason=$(grep -m1 '"'error:'"' <<<"$started" || true)'
    'reason=${reason#sccache: error: }'
    'reason=${reason//'"'%'"'/%25}'
    'reason=${reason//$'"'\\r'"'/%0D}'
    'reason=${reason//$'"'\\n'"'/%0A}'
    'echo "::warning title=sccache unavailable::sccache could not start in three tries (${reason:-no error printed}); this job builds without the compiler cache"'
)
GITHUB_ENV_WRITES=(
    $'.github/actions/setup-rust/action.yml\tName sccache as the rustc wrapper\tprintf \'%s\\n\' \'RUSTC_WRAPPER=sccache\' >> "$GITHUB_ENV"'
)
declare -A github_path_seen=() github_path_steps=() github_env_seen=() github_env_steps=()
declare -A github_path_allowed=() github_env_allowed=()
for entry in "${GITHUB_PATH_WRITES[@]}"; do
    github_path_allowed["${entry%$'\t'*}"]="${entry##*$'\t'}"
    rest="${entry#*$'\t'}"
    github_path_steps["${entry%%$'\t'*}"$'\t'"${rest%%$'\t'*}"]=1
done
for entry in "${GITHUB_ENV_WRITES[@]}"; do
    github_env_allowed["$entry"]=1
    rest="${entry#*$'\t'}"
    github_env_steps["${entry%%$'\t'*}"$'\t'"${rest%%$'\t'*}"]=1
done
# `.cargo/config`, `.cargo/config.toml` (either separator), or the `.cargo`
# directory itself as a path's last part (`cp f ~/.cargo/`, `cd ~/.cargo`).
CARGO_CONFIG_MENTION='\.cargo([/\\]config|[/\\]?([^A-Za-z0-9_./\\-]|$))'
CLIPPY_CONFIG_MENTION='(^|[^A-Za-z0-9_])(\.?clippy\.toml)([^A-Za-z0-9_]|$)'
# The words jq hands back for the checks above; it removes marks, braces and
# commas first, so `RUST""FLAGS`, `.clippy.{toml,}` and `RUST{FLAGS,}` read
# as the names they expand to.
WORD_MENTION="${LINT_FLAG_MENTION}|${PATH_ASSIGNMENT}|${GITHUB_PATH_MENTION}|${CARGO_CONFIG_MENTION}|${CLIPPY_CONFIG_MENTION}|${CARGO_FILE}"
# The paths whose string is a script: a step's `run`, and a Taskfile
# command, `sh`, status or precondition.
SCRIPT_PATH='(^|[.])(run|cmd|sh|defer)$|(^|[.])(cmds|status|preconditions)[.][0-9]+([.](cmd|sh|defer))?$'
CLIPPY_JQ="$LIB_DIR/clippy-commands.jq"
GHA_OPEN='${{'
GHA_CLOSE='}}'
GHA_WORD='__github_expression__'
MARK=$'\035'
declare -A lint_script_names=() lint_script_paths=()
# A PATH a script sets reaches only that script and what it runs, so it is
# held where the same script runs clippy.
lint_ran_clippy=0
lint_path_sets=""
LINT_FLAG_SCRIPTS=()
for f in "${LINT_SCRIPT_CANDIDATES[@]}"; do
    [[ -f "$f" ]] || continue
    [[ "$f" =~ $LINT_DATA_FILES ]] && continue
    LINT_FLAG_SCRIPTS+=("$f")
    lint_script_names["${f##*/}"]=1
    lint_script_paths["$f"]=1
done

# A word shown in a message: marks removed and a GitHub expression written
# back as one.
shown_word() {
    local w="${1//$MARK/}"
    w="${w//\$$GHA_WORD/$GHA_OPEN … $GHA_CLOSE}"
    printf '%s' "${w//$GHA_WORD/$GHA_OPEN … $GHA_CLOSE}"
}

# The flags of one cargo invocation, from its first word on, each word
# carrying its flag from clippy-commands.jq. Every word must be a plain
# literal; past a plain subcommand other than clippy nothing runs clippy.
# rustc takes the last level given for a lint, so `-W warnings` after
# `-D warnings` turns every warning back into a warning (before it, it is
# overridden), and `--force-warn` keeps a lint a warning under
# `-D warnings`; `-W <lint>` leaves the lint an error under `-D warnings`
# and is left alone. A `-Z` before `clippy` is cargo's own.
# A NAME=value word before cargo (`env CARGO_TARGET_DIR="$d" cargo …`), whose
# literal name the word checks read; its value sets no flag.
NAMED_VALUE='^[A-Za-z_][A-Za-z0-9_.-]*='
lint_flag_words() {
    local f="$1" where="$2" line="$3" start="$4"
    shift 4
    local -a flags=() words=()
    local w i shown denies=0 after=0 sub="" word next
    for w in "$@"; do
        flags+=("${w:0:1}")
        words+=("${w:1}")
    done
    shown="$(shown_word "${words[*]:$start}")"
    case "${words[$start],,}" in
        *cargo-clippy | *cargo-clippy.exe | *clippy-driver | *clippy-driver.exe) after=1 ;;
    esac
    if (( after == 0 )) && [[ "${flags[$start]}" == p ]]; then
        # The subcommand: the first word past the toolchain and cargo's own
        # options, with the value of each option that takes one.
        for ((i = start + 1; i < ${#words[@]}; i++)); do
            word="${words[$i]}"
            if [[ "${flags[$i]}" == t || ( "${flags[$i]}" == p && "$word" == +* ) ]]; then
                continue
            elif [[ "${flags[$i]}" == p && "$word" =~ ^(--config|-Z|-C|--color|--explain)$ ]]; then
                i=$((i + 1))
            elif [[ "${flags[$i]}" == p && "$word" == -* ]]; then
                continue
            elif [[ "${flags[$i]}" == p ]]; then
                sub="$word"
                break
            else
                break
            fi
        done
        if [[ -n "$sub" && "$sub" != clippy ]]; then
            for ((i = 0; i < start; i++)); do
                [[ "${flags[$i]}" == p || "${words[$i]}" =~ $NAMED_VALUE ]] && continue
                fail "lint flags: ${f}:${line} ${where} runs \`$(shown_word "${words[*]}")\`, whose word $(shown_word "${words[$i]}") is not a plain literal (an expansion, a quote split, a brace, an @file or text filled in before the shell runs), so its flags cannot be read; write them literally."
            done
            return 0
        fi
    fi
    for i in "${!words[@]}"; do
        word="${words[$i]}"
        next="${words[$((i + 1))]:-}"
        if (( i < start )) && [[ "${words[$i]}" =~ $NAMED_VALUE ]]; then
            continue
        elif [[ "${flags[$i]}" != p ]]; then
            lint_ran_clippy=1
            fail "lint flags: ${f}:${line} ${where} runs \`${shown}\`, whose word $(shown_word "$word") is not a plain literal (an expansion, a quote split, a brace, an @file or text filled in before the shell runs), so its flags cannot be read; write them literally."
            continue
        fi
        (( i >= start )) || continue
        if (( after == 0 )); then
            [[ "$word" == clippy ]] && after=1
        else
            case "$word" in
                -Z | -Z*)
                    fail "lint flags: ${f}:${line} ${where} runs \`${shown}\`, whose ${word}${next:+ ${next}} sets an unstable rustc option (-Z crate-attr=allow(…) adds a crate-level allow the source does not show). Remove it." ;;
            esac
        fi
        case "$word" in
            -A* | --allow | --allow=*)
                fail "lint flags: ${f}:${line} ${where} runs \`${shown}\`, whose ${word} can allow the spawn lint. Allow a lint by name in the source." ;;
            --cap-lints | --cap-lints=*)
                fail "lint flags: ${f}:${line} ${where} runs \`${shown}\`, whose ${word} caps every lint, the spawn lint included. Remove it." ;;
            --force-warn | --force-warn=*)
                fail "lint flags: ${f}:${line} ${where} runs \`${shown}\`, whose ${word} keeps a lint a warning that -D warnings does not fail. Remove it." ;;
            -Wwarnings | --warn=warnings)
                if (( denies == 1 )); then
                    fail "lint flags: ${f}:${line} ${where} runs \`${shown}\`, whose ${word} after -D warnings turns every warning back into a warning. Remove it."
                fi ;;
            -W | --warn)
                if [[ "$next" == warnings ]] && (( denies == 1 )); then
                    fail "lint flags: ${f}:${line} ${where} runs \`${shown}\`, whose ${word} warnings after -D warnings turns every warning back into a warning. Remove it."
                fi ;;
            --config | --config=*)
                fail "lint flags: ${f}:${line} ${where} runs \`${shown}\`, whose --config can set rustflags, an [env] CLIPPY_CONF_DIR or a whole config file over the repository's own config. Remove it." ;;
            -Dwarnings | --deny=warnings) denies=1 ;;
            -D | --deny) [[ "$next" == warnings ]] && denies=1 ;;
        esac
    done
    (( after == 1 )) && lint_ran_clippy=1
    if (( after == 1 && denies == 0 )); then
        fail "lint flags: ${f}:${line} ${where} runs \`${shown}\` without -D warnings, so a disallowed spawn it finds is a warning that does not fail. Add -- -D warnings."
    fi
}

# A GitHub expression is not shell syntax, and GitHub writes its value into
# the script before bash reads it, so each is read as a word the check
# cannot read.
without_expressions() {
    local text="$1" rest
    while [[ "$text" == *"$GHA_OPEN"*"$GHA_CLOSE"* ]]; do
        rest="${text#*"$GHA_OPEN"}"
        text="${text%%"$GHA_OPEN"*}\$${GHA_WORD}${rest#*"$GHA_CLOSE"}"
    done
    printf '%s' "$text"
}

# A template under the script roots (`install.sh.tpl`) is rendered before any
# shell runs it: a line that is one tag becomes an empty line, so its case
# arms or statements are not read, and a tag inside a line becomes a word the
# check cannot read.
without_template_tags() {
    local row out=""
    while IFS= read -r row; do
        if [[ "$row" =~ ^[[:space:]]*(\{\{[^}]*\}\}|\{%[^}]*%\})[[:space:]]*$ ]]; then
            row=""
        else
            while [[ "$row" =~ \{\{[^}]*\}\} ]]; do
                row="${row/"${BASH_REMATCH[0]}"/\$$GHA_WORD}"
            done
        fi
        out+="$row"$'\n'
    done <<<"$1"
    printf '%s' "$out"
}

# A command word that is the program a script exists to run (the readers
# audit's test binaries) carries the `# runner-ok: <why>` comment of
# audit-script-runner.md, trailing its line or on a comment-only line above.
# It exempts a command word only; a literal cargo is read whatever it carries.
runner_marked() {
    local i=$(($1 - lint_base)) row above=""
    (( i >= 0 )) || return 1
    row="${lint_lines[$i]:-}"
    (( i > 0 )) && above="${lint_lines[$((i - 1))]:-}"
    [[ "$row" =~ [[:space:]]#[[:space:]]runner-ok:[[:space:]]*[^[:space:]] || "$above" =~ ^[[:space:]]*#[[:space:]]runner-ok:[[:space:]]*[^[:space:]] ]]
}

# The scripts lint_flag_script reads next, parsed ahead and read by one jq
# run: starting jq and compiling clippy-commands.jq costs more than reading
# one tree, and a run of the audit reads well over a hundred scripts.
# clippy-commands.jq ends the records of each tree with TREE_END, a kind no
# record has. A script lint_flag_script finds here is not parsed again.
TREE_END=$'\001'
declare -A lint_parsed=()
lint_records=() lint_record_start=() lint_record_count=() lint_parse_errors=()
lint_prefetch() {
    local text tree batch="" i p n start
    local -a parsed=() out=()
    for text in "$@"; do
        [[ -n "${lint_parsed["t:$text"]-}" ]] && continue
        i=${#lint_record_start[@]}
        lint_parsed["t:$text"]=$i
        lint_record_start[i]=0
        lint_record_count[i]=0
        if tree=$(shfmt -ln bash --to-json <<<"$text" 2>&1); then
            batch+="$tree"$'\n'
            parsed+=("$i")
        else
            lint_parse_errors[i]="$tree"
        fi
    done
    (( ${#parsed[@]} > 0 )) || return 0
    mapfile -d '' -t out < <(jqr -j --arg mention "$WORD_MENTION" -f "$CLIPPY_JQ" <<<"$batch")
    p=0
    n=${#out[@]}
    for i in "${parsed[@]}"; do
        start=${#lint_records[@]}
        while (( p < n )) && [[ "${out[p]}" != "$TREE_END" ]]; do
            lint_records+=("${out[p]}" "${out[p + 1]}" "${out[p + 2]}")
            p=$((p + 3))
        done
        p=$((p + 1))
        lint_record_start[i]=$start
        lint_record_count[i]=$((${#lint_records[@]} - start))
    done
}

# Every cargo invocation in one script, read from shfmt's syntax tree, so
# quoting, backslash escapes, a backslash-newline and a run inside
# `sh -c '…'`, `bash -lc "…"`, `eval`, `env -S`, watch, hyperfine, a
# here-string or a heredoc are read as the shell reads them, and every word
# that names a variable, a config or a wrapper.
lint_flag_script() {
    local f="$1" where="$2" base="$3" depth="$4" step="$5" text="$6" tree kind at payload start name idx r=0 n
    local -a words shown records
    if (( depth == 1 )); then
        mapfile -t lint_lines <<<"$text"
        lint_base="$base"
    fi
    idx="${lint_parsed["t:$text"]-}"
    if [[ -n "$idx" ]]; then
        if [[ -n "${lint_parse_errors[idx]+set}" ]]; then
            tree="${lint_parse_errors[idx]}"
            fail "lint flags: ${f}:${base} ${where} holds a script shfmt cannot parse (${tree//$'\n'/ }), so a clippy run in it cannot be read. Write it as a plain shell command."
            return 0
        fi
        records=("${lint_records[@]:${lint_record_start[idx]}:${lint_record_count[idx]}}")
    else
        if ! tree=$(shfmt -ln bash --to-json <<<"$text" 2>&1); then
            fail "lint flags: ${f}:${base} ${where} holds a script shfmt cannot parse (${tree//$'\n'/ }), so a clippy run in it cannot be read. Write it as a plain shell command."
            return 0
        fi
        mapfile -d '' -t records < <(jqr -j --arg mention "$WORD_MENTION" -f "$CLIPPY_JQ" <<<"$tree")
    fi
    n=${#records[@]}
    for ((r = 0; r + 2 < n; r += 3)); do
        kind="${records[r]}"
        [[ "$kind" == "$TREE_END" ]] && break
        at="${records[r + 1]}"
        payload="${records[r + 2]}"
        at=$((base + at - 1))
        case "$kind" in
            C | X)
                mapfile -d $'\037' -t words < <(printf '%s' "$payload")
                start="${words[0]}"
                if [[ "${words[$((start + 1))]:0:1}" != p ]] && runner_marked "$at"; then
                    continue
                fi
                lint_flag_words "$f" "$where" "$at" "$start" "${words[@]:1}"
                if [[ "$kind" == X ]]; then
                    shown=()
                    for name in "${words[@]:$((start + 1))}"; do
                        shown+=("${name:1}")
                    done
                    fail "lint flags: ${f}:${at} ${where} runs \`$(shown_word "${shown[*]}")\` under xargs, which adds words it reads from stdin, so its flags are not all written. Write the command plainly."
                fi ;;
            P)
                case "$payload" in
                    file) fail "lint flags: ${f}:${at} ${where} runs a shell reading its program from a file the check does not read, so a clippy run in it is not read. Pass the program with -c or a heredoc." ;;
                    stdin) fail "lint flags: ${f}:${at} ${where} runs a shell reading its program from stdin the check cannot read, so a clippy run in it is not read. Pass the program with -c or a heredoc." ;;
                    *) fail "lint flags: ${f}:${at} ${where} defines an alias, whose command the check cannot read where it is used. Write the command where it runs." ;;
                esac ;;
            F)
                # A literal path is read when it is one of the scripts under
                # the roots, and one an expansion starts (`"$SCRIPT_DIR/x.sh"`)
                # when its literal file name is; any other file is not read.
                name="${payload:1}"
                if [[ "${payload:0:1}" == p ]]; then
                    [[ -n "${lint_script_paths["${name#./}"]:-}" ]] && continue
                else
                    name="${name##*"$MARK"}"
                    [[ "$name" == */* && -n "${lint_script_names["${name##*/}"]:-}" ]] && continue
                fi
                fail "lint flags: ${f}:${at} ${where} runs or sources $(shown_word "${payload:1}"), a script file the check does not read, so a clippy run in it is not read. Run a script under scripts/, .claude/scripts, packaging or .github/actions, or write the command in place." ;;
            W) lint_flag_mentions "$f" "$where" "$at" "$step" "$payload" word ;;
            N) fail "lint flags: ${f}:${at} ${where} sets $(shown_word "$payload"), whose name an expansion or a brace decides, so the check cannot read which variable it sets. Write the name literally." ;;
            *)
                if (( depth >= 4 )); then
                    fail "lint flags: ${f}:${at} ${where} nests script strings more than four deep, so its clippy flags are not read. Write the command plainly."
                else
                    lint_flag_script "$f" "$where" "$at" $((depth + 1)) "$step" "$payload"
                fi ;;
        esac
    done
    if (( depth == 1 )); then
        if (( lint_ran_clippy == 1 )) && [[ -n "$lint_path_sets" ]]; then
            while IFS= read -r row; do
                [[ -n "$row" ]] && fail "$row"
            done <<<"$lint_path_sets"
        fi
        lint_ran_clippy=0
        lint_path_sets=""
    fi
}

# A name a Windows process reads in any case, so the match is case-folded.
# `raw` reads each line of a string as written; `word` reads one word
# clippy-commands.jq rendered.
lint_flag_mentions() {
    local f="$1" where="$2" at="$3" step="$4" text="$5" mode="${6:-raw}" row rest named trimmed key
    shopt -s nocasematch
    while IFS= read -r row; do
        rest="$row"
        while [[ "$rest" =~ $LINT_FLAG_MENTION ]]; do
            named="${BASH_REMATCH[2]}"
            rest="${rest#*"$named"}"
            if [[ "${named^^}" == RUSTC_WRAPPER ]]; then
                trimmed="${row#"${row%%[![:space:]]*}"}"
                trimmed="${trimmed%"${trimmed##*[![:space:]]}"}"
                key="$f"$'\t'"$step"$'\t'"$trimmed"
                if [[ "$mode" == raw && -n "${github_env_allowed["$key"]:-}" ]]; then
                    github_env_seen["$key"]=1
                    continue
                fi
                if [[ "$mode" == word && "$row" == RUSTC_WRAPPER=sccache && -n "${github_env_steps["$f"$'\t'"$step"]:-}" ]]; then
                    continue
                fi
            fi
            fail "lint flags: ${f}:${at} ${where} names ${named}, which cargo, rustc or clippy reads over the repository's own config, so it can allow the spawn lint unseen. Remove it."
        done
        if [[ "$row" =~ $PATH_ASSIGNMENT ]]; then
            if [[ "$mode" == word ]]; then
                lint_path_sets+="lint flags: ${f}:${at} ${where} sets PATH ahead of a clippy run in the same script, which can put another cargo or cargo-clippy ahead of the real one. Remove it."$'\n'
            else
                fail "lint flags: ${f}:${at} ${where} sets PATH, which can put another cargo or cargo-clippy ahead of the real one. Remove it."
            fi
        fi
        if [[ "$row" =~ $GITHUB_PATH_MENTION ]]; then
            trimmed="${row#"${row%%[![:space:]]*}"}"
            trimmed="${trimmed%"${trimmed##*[![:space:]]}"}"
            key="$f"$'\t'"$step"$'\t'"$trimmed"
            if [[ "$mode" == raw && -n "${github_path_allowed["$key"]+x}" ]]; then
                github_path_seen["$key"]=1
            elif [[ "$mode" == word && -n "${github_path_steps["$f"$'\t'"$step"]:-}" ]]; then
                :
            else
                fail "lint flags: ${f}:${at} ${where} names ${BASH_REMATCH[2]}, whose directories a later step finds its cargo and cargo-clippy in, so it can replace clippy unseen. Remove it, or list the write in GITHUB_PATH_WRITES with its reason."
            fi
        fi
        if [[ "$row" =~ $CARGO_CONFIG_MENTION ]]; then
            named="${BASH_REMATCH[0]%[^A-Za-z0-9_./\\-]}"
            fail "lint flags: ${f}:${at} ${where} names ${named}, a cargo config outside the repository's own .cargo/config.toml, whose rustflags and [env] cargo merges with it unseen. Remove it."
        fi
        if [[ "$row" =~ $CLIPPY_CONFIG_MENTION ]]; then
            fail "lint flags: ${f}:${at} ${where} names ${BASH_REMATCH[2]}, a clippy config a step can write or move so that it replaces the root clippy.toml's spawn rule unseen. Remove it."
        fi
        if [[ "$mode" == word && "$row" =~ $CARGO_FILE && -n "${github_path_steps["$f"$'\t'"$step"]:-}" ]]; then
            fail "lint flags: ${f}:${at} ${where} writes or names ${row##*[/\\]} in a step that adds a directory to GITHUB_PATH, where a later step would find it as its cargo. Keep cargo and clippy out of that step."
        fi
        at=$((at + 1))
    done <<<"$text"
    shopt -u nocasematch
}

# A key not spelled in upper case is still the variable on Windows.
windows_note() {
    [[ "$1" == "${1^^}" ]] || printf ' (which a Windows process reads as %s)' "${1^^}"
}

for f in "${LINT_FLAG_FILES[@]}"; do
    while IFS=$'\t' read -r at line key tag value; do
        [[ -n "$at" ]] || continue
        if [[ "${key^^}" =~ ^(${LINT_WRAPPER_VARS})$ ]]; then
            [[ "$tag" == '!!null' || ( "$tag" == '!!str' && -z "$value" ) ]] && continue
            fail "lint flags: ${f}:${line} sets ${at}$(windows_note "$key") to ${value:-a ${tag#!!}}, a rustc wrapper cargo runs clippy-driver through, which can append any flag to the clippy run. Leave it empty: setup-rust's sccache input names sccache as the wrapper for the job."
        elif [[ "${key^^}" == PATH ]]; then
            [[ "${at,,}" =~ (^|[.])env[.]path$ ]] || continue
            fail "lint flags: ${f}:${line} sets ${at}$(windows_note "$key"), which can put another cargo or cargo-clippy ahead of the real one. Remove it."
        else
            fail "lint flags: ${f}:${line} sets ${at}$(windows_note "$key"), which cargo, rustc or clippy reads over the repository's own config, so it can allow the spawn lint unseen. Remove it."
        fi
    done < <(yqr -r '.. | select((key | tag) == "!!str" and (key | test("(?i)^('"$LINT_FLAG_VARS|$LINT_WRAPPER_VARS"'|PATH)$"))) | (path | join(".")) + "\t" + (key | line | tostring) + "\t" + key + "\t" + tag + "\t" + ((select(tag == "!!str") | sub("\n"; " ")) // "")' "$f")
    if [[ -n "${taskfile_seen["$f"]:-}" ]]; then
        while IFS=$'\t' read -r at line; do
            [[ -n "$at" ]] || continue
            fail "lint flags: ${f}:${line} sets ${at}, whose file Task loads into every command's environment, a RUSTFLAGS in it included, unseen. Remove it and set the variables in the Taskfile."
        done < <(yqr -r '.. | select(key == "dotenv") | (path | join(".")) + "\t" + (key | line | tostring)' "$f")
    fi
    # A clippy run inside an action is read by no shell parser: its inputs
    # reach a program the check does not see. setup-rust is the repository's
    # own action and runs no clippy.
    while IFS=$'\t' read -r at line uses; do
        [[ -n "$at" ]] || continue
        fail "lint flags: ${f}:${line} ${at} runs clippy through ${uses}, whose flags the check cannot read. Run cargo clippy in a run step."
    done < <(yqr -r '.. | select(tag == "!!map" and has("uses") and (.uses | tag) == "!!str") | select(.uses != "./.github/actions/setup-rust") | select((.uses | test("(?i)clippy")) or ([.with // {} | .. | select(tag == "!!str" and test("(?i)clippy"))] | length > 0)) | (path | join(".")) + "\t" + (line | tostring) + "\t" + .uses' "$f")
    # sccache starts in setup-rust alone, beside the one export that names it.
    while IFS=$'\t' read -r at line; do
        [[ -n "$at" ]] || continue
        fail "lint flags: ${f}:${line} ${at} starts sccache outside setup-rust, whose sccache input starts it and names it as the rustc wrapper together. Use setup-rust's sccache input."
    done < <(yqr -r '.. | select(tag == "!!map" and has("uses") and (.uses | tag) == "!!str") | select(.uses | test("(?i)^mozilla-actions/sccache-action")) | (path | join(".")) + "\t" + (line | tostring)' "$f" | { [[ "$f" == "$SETUP_RUST" ]] && cat >/dev/null || cat; })
    # Every string of the file is read first, so its scripts are parsed in
    # one batch before any is checked.
    mapfile -d '' -t strings < <(yqr -o json -I0 '[.. | select(tag == "!!str") | {"p": (path | join(".")), "l": line, "s": style, "n": ((parent | select(tag == "!!map") | .name | select(tag == "!!str")) // ""), "h": ((parent | select(tag == "!!map") | .shell | select(tag == "!!str")) // ""), "v": .}]' "$f" | jqr -j '.[] | .p, "\u0000", (.l | tostring), "\u0000", .s, "\u0000", .n, "\u0000", .h, "\u0000", .v, "\u0000"')
    scripts=()
    for ((s = 0; s + 5 < ${#strings[@]}; s += 6)); do
        at="${strings[s]}"
        [[ "$at" =~ $SCRIPT_PATH ]] || continue
        shell="${strings[s + 4]}"
        script="$(without_expressions "${strings[s + 5]}")"
        # pwsh and cmd take a backslash as a path separator, where bash
        # reads an escape.
        [[ "${shell,,}" =~ ^(pwsh|powershell|cmd)([[:space:]]|$) ]] && script="${script//\\//}"
        scripts[s / 6]="$script"
    done
    (( ${#scripts[@]} == 0 )) || lint_prefetch "${scripts[@]}"
    for ((s = 0; s + 5 < ${#strings[@]}; s += 6)); do
        at="${strings[s]}"
        line="${strings[s + 1]}"
        style="${strings[s + 2]}"
        step="${strings[s + 3]}"
        text="${strings[s + 5]}"
        # A block scalar's text starts on the line after its indicator.
        [[ "$style" == literal || "$style" == folded ]] && line=$((line + 1))
        lint_flag_mentions "$f" "$at" "$line" "$step" "$text"
        [[ "$at" =~ $SCRIPT_PATH ]] || continue
        lint_flag_script "$f" "$at" "$line" 1 "$step" "${scripts[s / 6]}"
    done
done

# setup-rust starts sccache and exports the wrapper under one condition, so a
# job gets both or neither, and only a job that asks for it; neither runs on
# Windows. The condition is read as a conjunction, so an `||`, a missing term
# or a negation fails.
start_if=$(yqr -r '[.runs.steps[]? | select((.uses // "") | test("^mozilla-actions/sccache-action")) | .if // ""] | .[]' "$SETUP_RUST")
export_if=$(yqr -r '[.runs.steps[]? | select(.name == "Name sccache as the rustc wrapper") | .if // ""] | .[]' "$SETUP_RUST")
if [[ -z "$start_if" || "$start_if" != "$export_if" ]] || ! condition_requires "$start_if" "inputs.sccache=='true'" "runner.os!='windows'"; then
    fail "lint flags: ${SETUP_RUST} must start sccache and run 'Name sccache as the rustc wrapper' under one if: whose top-level && holds inputs.sccache == 'true' and runner.os != 'Windows', with no ||, so sccache starts only in a job that asks for it and never on a Windows runner; found [${start_if}] and [${export_if}]."
fi

# The sccache server reads its storage when it starts and refuses to start
# when the read fails (GitHub's cache answering ServerBusy), which fails
# every compile run through the wrapper. The step therefore holds exactly
# the lines of SCCACHE_STEP_BODY, in which the export is reached only when
# the server started, so a job whose server did not start names no wrapper
# and builds without the cache.
mapfile -t step_rows < <(yqr -r '.runs.steps[]? | select(.name == "Name sccache as the rustc wrapper") | .run // ""' "$SETUP_RUST")
found_rows=()
for row in "${step_rows[@]}"; do
    row="${row#"${row%%[![:space:]]*}"}"
    row="${row%"${row##*[![:space:]]}"}"
    [[ -n "$row" ]] && found_rows+=("$row")
done
differs_at=0
for ((i = 0; i < ${#SCCACHE_STEP_BODY[@]} || i < ${#found_rows[@]}; i++)); do
    if [[ "${found_rows[i]:-}" != "${SCCACHE_STEP_BODY[i]:-}" ]]; then
        differs_at=$((i + 1))
        break
    fi
done
if (( ${#found_rows[@]} > 0 && differs_at > 0 )); then
    fail "lint flags: ${SETUP_RUST} step 'Name sccache as the rustc wrapper' differs from the lines the audit holds it to at line ${differs_at} of its run: (found \`${found_rows[differs_at - 1]:-nothing}\`, expected \`${SCCACHE_STEP_BODY[differs_at - 1]:-nothing}\`). The step names the wrapper only after \`${SCCACHE_PROBE}\` starts a server that never exits idle, so a job whose sccache server did not start builds without the cache; an added, removed or moved line can name the wrapper anyway, stop the server or replace the command, and every compile of the job then fails. Write the step's run: as these lines, or change SCCACHE_STEP_BODY with the reason:$(printf '\n      %s' "${SCCACHE_STEP_BODY[@]}")"
fi

# The repository's scripts, which a workflow or the Taskfile runs by path.
# The shell scripts are parsed in one batch first.
scripts=()
for f in "${LINT_FLAG_SCRIPTS[@]}"; do
    case "$f" in
        *.awk | *.ps1 | *.psm1 | *.cmd | *.bat | .claude/scripts/audit-workflow-lockstep.sh) ;;
        *)
            text="$(<"$f")"
            [[ "$f" == *.tpl ]] && text="$(without_template_tags "$text")"
            scripts+=("$text") ;;
    esac
done
(( ${#scripts[@]} == 0 )) || lint_prefetch "${scripts[@]}"
for f in "${LINT_FLAG_SCRIPTS[@]}"; do
    case "$f" in
        *.awk)
            # awk starts a program through system(), a pipe from or to a
            # command string, or a coprocess.
            if grep -nE 'system[[:space:]]*\(|[|][[:space:]]*getline|[|]&|print[^#]*[|][[:space:]]*"' "$f" >/dev/null; then
                fail "lint flags: ${f} starts a command from awk, which the check cannot read. Run the command from the shell script."
            fi ;;
        *.ps1 | *.psm1 | *.cmd | *.bat)
            digest=$(shasum -a 256 "$f" 2>/dev/null || sha256sum "$f")
            digest="${digest%% *}"
            hand=0
            for entry in "${HAND_READ_SCRIPTS[@]}"; do
                [[ "$entry" == "$f"$'\t'"$digest" ]] && hand=1
            done
            (( hand == 1 )) || fail "lint flags: ${f} is a pwsh or cmd script shfmt cannot read (sha256 ${digest}), so a clippy run in it is not read. Read it by hand and list it in HAND_READ_SCRIPTS with its digest and reason, or write it as a shell script." ;;
        *)
            # The audit holds the names it looks for.
            [[ "$f" == .claude/scripts/audit-workflow-lockstep.sh ]] && continue
            text="$(<"$f")"
            [[ "$f" == *.tpl ]] && text="$(without_template_tags "$text")"
            lint_flag_script "$f" "script" 1 1 "" "$text" ;;
    esac
done

for entry in "${GITHUB_PATH_WRITES[@]}"; do
    key="${entry%$'\t'*}"
    [[ -f "${entry%%$'\t'*}" ]] || continue
    if [[ -z "${github_path_seen["$key"]:-}" ]]; then
        fail "lint flags: GITHUB_PATH_WRITES lists \`${key//$'\t'/ | }\`, which no step makes any more. Remove the entry."
        continue
    fi
    dir="${entry##*$'\t'}"
    [[ "$dir" == - ]] && continue
    rest="${key#*$'\t'}"
    step_text=$(yqr -r '[.. | select(tag == "!!map" and .name == "'"${rest%%$'\t'*}"'") | .run // ""] | .[]' "${entry%%$'\t'*}")
    found=0
    while IFS= read -r row; do
        row="${row#"${row%%[![:space:]]*}"}"
        row="${row%"${row##*[![:space:]]}"}"
        [[ "$row" == dir=* ]] || continue
        [[ "$row" == "$dir" ]] && found=1 || { found=2; break; }
    done <<<"$step_text"
    if (( found != 1 )); then
        fail "lint flags: GITHUB_PATH_WRITES holds step '${rest%%$'\t'*}' of ${entry%%$'\t'*} to \`${dir}\`, and the step sets its directory otherwise, so the directory it adds to PATH is not the one listed. Set it as listed, or list the new directory with its reason."
    fi
done
for entry in "${GITHUB_ENV_WRITES[@]}"; do
    [[ -f "${entry%%$'\t'*}" && -z "${github_env_seen["$entry"]:-}" ]] || continue
    fail "lint flags: GITHUB_ENV_WRITES lists \`${entry//$'\t'/ | }\`, which no step makes any more. Restore the step: a job that starts sccache must name it as the rustc wrapper."
done

if [[ -n "$failures" ]]; then
    echo "audit-workflow-lockstep: FAIL — hand-synced workflow copies have drifted." >&2
    echo "" >&2
    printf '%s' "$failures" >&2
    exit 1
fi

echo "audit-workflow-lockstep: OK — shard roster, secret env, trigger gate, CI bootstrap gate, release/nightly mutex, bootstrap artifact (name + workflow file), atomic tag topology, cross-OS suite fallback, skip_publishers prose, the tokenless OIDC job, one rust-cache per job, the dispatch wait window, clippy on every host OS and the lint flags of every workflow, action, the Taskfile and the repository's shell scripts are in lockstep."
