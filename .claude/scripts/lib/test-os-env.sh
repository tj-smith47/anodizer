# Read the TEST_OS_* settings of a test-os env file. Meant to be sourced:
#
#   source "$LIB_DIR/test-os-env.sh"
#   read_test_os_env .claude/test-os.env
#
# The file is read as values and never run, so it sets nothing but TEST_OS_*
# variables and starts no command. Every accepted line means what a shell
# sourcing the file would make of it:
#
#   # a comment, or a blank line
#   TEST_OS_MACOS_HOST=mbp                 sets the variable
#   export TEST_OS_MACOS_HOST="mbp"        the same; quotes are removed
#   : "${TEST_OS_MACOS_HOST=mbp}"          sets it only when it is unset
#   : "${TEST_OS_MACOS_HOST:=mbp}"         sets it when unset or empty
#   TEST_OS_MACOS_HOST='mbp'  # mac mini   a comment may follow a value
#
# A value is a bare word, or a '…' or "…" string; it holds no `$`, backquote
# or backslash, which a shell would expand and this reader does not. Any other
# line ends the script with exit 2, naming the line, so a setting is never
# dropped or read with its quotes left on.

read_test_os_env() {
    local file="$1" line n=0 name value op
    local comment='([[:space:]]+#.*)?'
    local word="[^][:space:]\"'\$\`\\\\;&|<>(){}[]*"
    local value_re="(\"[^\"\$\`\\\\]*\"|'[^']*'|${word})"
    local name_re='([A-Za-z_][A-Za-z0-9_]*)'
    local assign_re="^(export[[:space:]]+)?${name_re}=${value_re}${comment}\$"
    local quoted_default_re="^:[[:space:]]+\"\\\$\\{${name_re}(:?=)${value_re}\\}\"${comment}\$"
    local bare_default_re="^:[[:space:]]+\\\$\\{${name_re}(:?=)${value_re}\\}${comment}\$"
    # The names a plain assignment set, whose file value replaces the
    # environment's, so a caller can say why a NAME= on the command line was
    # not taken.
    TEST_OS_ENV_REPLACED=()
    while IFS= read -r line || [[ -n "$line" ]]; do
        n=$((n + 1))
        line="${line#"${line%%[![:space:]]*}"}"
        if [[ -z "$line" || "$line" == '#'* ]]; then
            continue
        fi
        if [[ "$line" =~ $assign_re ]]; then
            name="${BASH_REMATCH[2]}" op="" value="${BASH_REMATCH[3]}"
        elif [[ "$line" =~ $quoted_default_re || "$line" =~ $bare_default_re ]]; then
            name="${BASH_REMATCH[1]}" op="${BASH_REMATCH[2]}" value="${BASH_REMATCH[3]}"
        else
            test_os_env_refuse "$file" "$n" "$line" "it is in none of the accepted forms"
        fi
        if [[ "$name" != TEST_OS_* ]]; then
            test_os_env_refuse "$file" "$n" "$line" "it sets ${name}, which is not a TEST_OS_ setting"
        fi
        if [[ "$value" == \"*\" || "$value" == \'*\' ]]; then
            value="${value:1:${#value}-2}"
        fi
        case "$op" in
            '')
                printf -v "$name" '%s' "$value"
                [[ " ${TEST_OS_ENV_REPLACED[*]} " == *" $name "* ]] || TEST_OS_ENV_REPLACED+=("$name")
                ;;
            '=') [[ -n "${!name+x}" ]] || printf -v "$name" '%s' "$value" ;;
            ':=') [[ -n "${!name:-}" ]] || printf -v "$name" '%s' "$value" ;;
        esac
    done <"$file"
}

test_os_env_refuse() {
    # A file saved with CRLF endings fails on the carriage return alone, which
    # a terminal prints invisibly, so it is shown as \r.
    printf 'test-os: %s line %s cannot be read (%s): %s\n' "$1" "$2" "$4" "${3//$'\r'/\\r}" >&2
    printf '%s\n' \
        "test-os: accepted lines are blank lines, # comments, TEST_OS_<NAME>=<value>," \
        "test-os: export TEST_OS_<NAME>=<value>, : \"\${TEST_OS_<NAME>=<value>}\" and" \
        "test-os: : \"\${TEST_OS_<NAME>:=<value>}\", each with an optional trailing # comment;" \
        "test-os: a value is a bare word or a '…' or \"…\" string with no \$, backquote or backslash." >&2
    exit 2
}
