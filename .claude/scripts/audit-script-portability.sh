#!/usr/bin/env bash
# Guard: no script the macOS CI job can run uses a GNU-only option of a
# coreutils tool.
#
# The macOS runner ships the BSD tools, which reject GNU's extensions with an
# error and a non-zero status, so the script fails there and nowhere else:
#
#   grep -P / -oP / --perl-regexp   BSD grep has no Perl regex
#   sed -i (no suffix argument)     BSD sed reads the next word as the suffix
#   sed ':a;…;ba}' on one line      BSD sed reads `a}` as the label name
#   \n in a sed replacement         BSD sed writes a literal `n`
#   readlink -f, date -d, stat -c   GNU-only options
#   a newline in an awk -v value    BSD awk stops with "newline in string"
#   /^.*(^|x)y/ in a regex          BSD awk never matches a ^ inside a group
#                                   that follows a leading ^
#   `bash <script>` in a script     the bash on PATH, macOS's /bin/bash 3.2
#                                   when PATH has no newer one, and not the
#                                   bash running the script; "$BASH" is that
#                                   bash
#
# The -v check reads a value written across lines, a $'…\n…' value and a
# variable the same script assigns from `printf '%s\n' …` with no `paste -s`
# or `tr '\n'` joining it, on the line or a `\`- or `|`-continued one; the
# name may be attached (`-vname=…`). A `\n` escape in a -v value is fine: both awks
# turn it into a newline after reading the string.
#
# awk, `sed -e` with one command per expression, and `grep -E` read the same
# on both. A line that runs only on a GNU host carries a trailing
# `# portable-ok: <why>` marker.
#
# The scan reads every shell script under `.claude/scripts`, `scripts` and
# `packaging`, the scripts of `.github/actions`, and the Taskfile, comment
# lines and this script's own patterns aside.
set -euo pipefail

LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib"
source "$LIB_DIR/require-bash.sh"
source "$LIB_DIR/scan.sh"
source "$LIB_DIR/plural.sh"

ROOT="${1:-$(git rev-parse --show-toplevel 2>/dev/null || pwd)}"
cd "$ROOT"

collect_files FILES -rl --include='*.sh' --include='*.sh.tpl' -- '' \
    .claude/scripts scripts packaging .github/actions
collect_files TASKFILE -l -- '' Taskfile.yml
FILES+=("${TASKFILE[@]}")

if ((${#FILES[@]} == 0)); then
    echo "audit-script-portability: no scripts found."
    exit 0
fi

run_scanner violations -f - "${FILES[@]}" <<'AWK'
    FNR == 1 { file = FILENAME; own = (file ~ /audit-script-portability\.sh$/); taskfile = (file ~ /Taskfile\.yml$/); split("", multiline); held = "" }
    own { next }
    # A line ending in `\` or a pipe is read joined with the lines that finish
    # it, so a `paste -s` on a continuation line joins the list it follows. A
    # line with a single quote left open is not joined: its newline is in the
    # string. A double quote may stay open, as `"$(… |` does, since bash
    # removes a `\`-newline inside double quotes too.
    {
        if (held == "") start = FNR
        else $0 = held " " $0
        # A pipe followed by a comment continues the line too, and the
        # comment's own quotes are not counted; a `\` before one is an
        # escaped space and does not.
        code = $0
        if (match(code, /[|][[:space:]]+#.*$/)) code = substr(code, 1, RSTART)
        singles = code
        if (code !~ /^[[:space:]]*#/ && code ~ /(\\|[|])[[:space:]]*$/ && gsub(/'/, "", singles) % 2 == 0) {
            held = code
            sub(/\\[[:space:]]*$/, "", held)
            next
        }
        held = ""
    }
    # A variable assigned a newline-separated list, or a $'…\n…' string.
    match($0, /^[[:space:]]*((local|declare|readonly|export)[[:space:]]+(-[[:alpha:]]+[[:space:]]+)?)?[[:alpha:]_][[:alnum:]_]*=/) {
        name = substr($0, RSTART, RLENGTH - 1)
        sub(/^.*[[:space:]]/, "", name)
        rhs = substr($0, RSTART + RLENGTH)
        multiline[name] = (rhs ~ /printf[[:space:]]+['"]%s\\n['"]/ && rhs !~ /paste[[:space:]]+-[[:alpha:]]*s/ && rhs !~ /tr[[:space:]]+['"]\\n['"]/) || rhs ~ /^\$'[^']*\\n/
    }
    /^[[:space:]]*#/ { next }
    /# portable-ok:/ { next }
    {
        line = $0
        why = ""
        if (line ~ /(^|[^[:alnum:]_-])grep[[:space:]]([^|;&]*[[:space:]])?-[[:alpha:]]*P/ || line ~ /--perl-regexp/) {
            why = "grep -P (BSD grep has no Perl regex)"
        } else if (line ~ /(^|[^[:alnum:]_-])sed[[:space:]]([^|;&]*[[:space:]])?-i([[:space:]]|$)/) {
            why = "sed -i with no suffix (BSD sed reads the next word as the suffix)"
        } else if (line ~ /(^|[^[:alnum:]_-])sed[[:space:]]/ && line ~ /(:[[:alpha:]][[:alnum:]]*;|;b[[:alpha:]][[:alnum:]]*[;}])/) {
            why = "sed label and branch on one line (BSD sed reads to the end of the line as the label)"
        } else if (line ~ /(^|[^[:alnum:]_-])sed[[:space:]]/ && line ~ /s\/[^\/]*\/[^\/]*\\n/) {
            why = "\\n in a sed replacement (BSD sed writes a literal n)"
        } else if (line ~ /readlink[[:space:]]+-[[:alpha:]]*f/) {
            why = "readlink -f (GNU-only)"
        } else if (line ~ /(^|[^[:alnum:]_-])date[[:space:]]([^|;&]*[[:space:]])?-d[[:space:]]/) {
            why = "date -d (GNU-only)"
        } else if (line ~ /(^|[^[:alnum:]_-])stat[[:space:]]([^|;&]*[[:space:]])?-c[[:space:]]/) {
            why = "stat -c (GNU-only)"
        } else if (line ~ /\/\^[^\/]*[(]\^[|]/) {
            why = "a ^ anchor in a group after a leading ^ (BSD awk never matches it; write /^(.*x)?y/)"
        } else if (!taskfile && line ~ /(^|[^[:alnum:]_\/.$"-])(bash|sh)[[:space:]]+(-[[:alpha:]]+[[:space:]]+)*("?\$|\.claude\/scripts\/|scripts\/|packaging\/|\.github\/actions\/)/) {
            why = "bash or sh running a script (the bash on PATH, not the one running this script; run it with \"$BASH\")"
        }
        rest = line
        while (why == "" && match(rest, /(^|[[:space:]])-v[[:space:]]*[[:alpha:]_][[:alnum:]_]*=/)) {
            rest = substr(rest, RSTART + RLENGTH)
            quote = substr(rest, 1, 1)
            value = rest
            if (quote == "\"" || quote == "'") {
                closing = index(substr(rest, 2), quote)
                if (closing == 0) {
                    why = "an awk -v value written across lines (BSD awk stops with \"newline in string\")"
                    break
                }
                value = substr(rest, 2, closing - 1)
            } else {
                sub(/[[:space:]].*$/, "", value)
            }
            if (value ~ /^\$'[^']*\\n/) {
                why = "an awk -v value holding a newline (BSD awk stops with \"newline in string\")"
            } else if (value ~ /^\$\{?[[:alpha:]_][[:alnum:]_]*\}?$/) {
                var = value
                gsub(/[${}]/, "", var)
                if (multiline[var])
                    why = "an awk -v value holding a newline-separated list (BSD awk stops with \"newline in string\"; join it with paste -sd)"
            }
        }
        if (why != "") {
            sub(/^[[:space:]]+/, "", line)
            printf "%s:%d: %s: %s\n", file, start, why, line
        }
    }
AWK

if [[ -n "$violations" ]]; then
    count=$(printf '%s\n' "$violations" | wc -l | tr -d ' ')
    echo "audit-script-portability: $(plural "$count" line lines) use a GNU-only tool option or a form BSD awk refuses:"
    printf '%s\n' "$violations"
    echo
    echo "The macOS runner has BSD awk, grep, sed, readlink, date and stat. Use awk or"
    echo "a form both read, or mark a GNU-only line with '# portable-ok: <why>'."
    exit 1
fi

echo "audit-script-portability: OK — $(plural "${#FILES[@]}" script scripts) read; no GNU-only tool option, no newline in an awk -v value, no bash or sh running a script."
