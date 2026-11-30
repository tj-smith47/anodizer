#!/usr/bin/env bash
# Guard: no test reaches a live registry.
#
# Contract: every publisher resolves its endpoint from config and falls back to
# a compiled-in default host when the field is unset. A test that drives a
# publish path without setting that field therefore sends a real request to the
# real registry — which happened once, a POST to the Chocolatey community feed
# from a fixture whose `source_repo` was simply absent. The request failed only
# because the fixture's api_key was the literal "dummy".
#
# The rule the tree already follows everywhere else: a test that drives a
# network entry point binds a local responder and points the config at it
# (`format!("http://{addr}/api/v2/package")`). Naming a default host is fine —
# a string-equality assertion on the constant reaches nothing. REACHING one is
# the defect.
#
# This audit fails (exit 1) on either count:
#
#   1. A default-host constant in production code that no entry point in the
#      table below claims. A new publisher's default host is a new way to
#      reach a live registry, so it must be registered here with the function
#      that sends the request.
#   2. A test function that calls one of those entry points without naming a
#      loopback endpoint anywhere in its body.
#
# Test context = a `tests.rs` / `<name>_tests.rs` file, a `crates/*/tests/**`
# integration file, or a `#[cfg(test)]` region inside any other file — the
# shared lib/test-regions.awk definition.
#
# A test whose entry point DERIVES its URL from the host it is handed — so a
# loopback argument would exercise a different branch than the one under test —
# carries a `// live-host-ok: <why>` marker in its body saying what else keeps
# the run offline.
set -euo pipefail

LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib"
source "$LIB_DIR/require-bash.sh"
source "$LIB_DIR/scan.sh"
ROOT="${1:-$(git rev-parse --show-toplevel 2>/dev/null || pwd)}"
cd "$ROOT"

# The population, one row per compiled-in default host: the constant, and the
# function that turns it into a request. `-` marks a constant that no request
# path reads — it is rendered into a generated file (an install script's base
# URL, the attribution footer), passed to a signing subprocess, or compared as
# an identity string — so no test can reach a host through it.
#
# Keep the left column exactly in step with the constants the tree declares;
# scan 1 fails when it drifts.
declare -A HOST_CONST_ENTRY=(
    [ANODIZER_BUILDER_ID]='-'
    [ANODIZER_BUILD_TYPE]='-'
    [ANODIZER_URL]='-'
    [ANTHROPIC_API_BASE]='make_provider'
    [API_BASE]='send_linkedin publish_to_gemfury'
    [AUR_RPC_BASE]='query_aur_rpc'
    [CLOUDSMITH_API_BASE]='publish_to_cloudsmith'
    [COMMUNITY_PUSH_SOURCE]='publish_to_chocolatey'
    [CRATES_IO_API]='probe_token_auth'
    [CRATES_IO_INDEX]='publish_to_cargo is_already_published crate_exists_on_index published_on_crates_io poll_crates_io_index wait_for_workspace_deps_to_appear'
    [CRATES_IO_STATIC]='publish_to_cargo fetch_published_crate'
    [CURRENT_SCHEMA_URL]='-'
    [DEFAULT_BASE_URL]='-'
    [DEFAULT_GITEA_INSTANCE]='run_gitea_backend gitea_release_access release_preflight'
    [DEFAULT_GITHUB_SERVER_URL]='-'
    [DEFAULT_GITLAB_API]='run_gitlab_backend delete_forge_release gitlab_release_access release_preflight'
    [DEFAULT_GITLAB_DOWNLOAD]='-'
    [DEFAULT_KREW_RELEASE_BOT_WEBHOOK_URL]='publish_to_krew'
    [DEFAULT_PDS_URL]='send_bluesky'
    [DEFAULT_REGISTRY]='publish_with_registry'
    [DEFAULT_REGISTRY_URL]='publish_to_mcp'
    [DEFAULT_REPOSITORY]='publish_to_pypi'
    [DEFAULT_TIMESTAMP_URL]='-'
    [DISCORD_API_BASE]='send_discord'
    [DOCKERHUB_API_BASE]='publish_to_dockerhub_into restore_dockerhub_target_with_env'
    [GITEA_COM_API]='close_milestones close_milestone_gitea'
    [GITHUB_API]='build_octocrab_client check_github_rate_limit_with_sleep close_pr_via_api_with_env create_pr_via_api_with_env fetch_default_branch_with_env github_release_access github_repo_check list_prs_for_head pull_request_token_check repo_push_check close_milestones_with is_plugin_in_krew_index'
    [GITHUB_OIDC_ISSUER]='-'
    [GITHUB_RAW]='fetch_url_as_yaml probe_remote_all_noop_inner'
    [GITHUB_UPLOADS]='build_octocrab_client run_github_backend'
    [GITHUB_WEB]='clone_repo maybe_submit_pr_with_env sync_to_upstream'
    [GITLAB_COM_API]='close_milestones close_milestone_gitlab fetch_gitlab_commits'
    [GITLAB_COM_DOWNLOAD]='-'
    [GRAPHQL_URL]='do_mutation'
    [MINT_URL]='mint_trusted_publishing_token revoke_trusted_publishing_token'
    [OPENAI_API_BASE]='make_provider'
    [PUSH_BASE]='publish_to_gemfury'
    [REDDIT_OAUTH_BASE]='send_reddit'
    [REDDIT_TOKEN_BASE]='send_reddit'
    [SNAP_INFO_BASE]='snap_version_in_channel_map'
    [TELEGRAM_API_BASE]='send_telegram'
    [TWITTER_TWEETS_URL]='send_twitter'
)

# Entry points whose request reaches a default host through something other
# than one of the constants above: octocrab's own release calls behind
# run_github_backend, and the registries whose host a resolver hands over.
EXTRA_ENTRIES='close_milestones delete_version github_release_access publish_to_artifactory publish_to_cargo release_preflight run_github_backend version_already_published'

# Scan 1: every non-loopback absolute-URL constant declared in production must
# have a row above. The URL is read off the CODE half, so a URL inside a
# comment is prose rather than a declaration.
collect_files CONST_FILES -rlE --include='*.rs' --exclude-dir=target \
    -- 'const[[:space:]]+[A-Z][A-Z0-9_]*[[:space:]]*:[[:space:]]*&' crates
run_scanner declared_names -f "$LIB_DIR/rust-lex.awk" -f "$LIB_DIR/test-regions.awk" -f - \
    "${CONST_FILES[@]}" <<'AWK'
    FNR == 1 { whole_file_is_test = is_test_file(FILENAME) }
    {
        if (whole_file_is_test || in_test_region) next
        code = strip_code($0)
        if (code !~ /const[ \t]+[A-Z][A-Z0-9_]*[ \t]*:[ \t]*&/) next
        # The literal is elided from the code half, so read the host from the
        # raw line: only a declaration reaches here.
        if ($0 !~ /=[ \t]*"https?:\/\//) next
        if ($0 ~ /"https?:\/\/(localhost|127\.0\.0\.1|\[::1\]|0\.0\.0\.0)/) next
        if ($0 ~ /"https?:\/\/(example\.(com|org)|[A-Za-z0-9.-]*\.invalid)/) next
        # Schema and predicate identifiers name a vocabulary, not a service.
        if ($0 ~ /"https?:\/\/(in-toto\.io|slsa\.dev|schemas\.microsoft\.com|www\.w3\.org|json-schema\.org)/) next
        name = $0
        sub(/^.*const[ \t]+/, "", name)
        sub(/[ \t]*:.*$/, "", name)
        print name
    }
AWK

unregistered=""
while IFS= read -r name; do
    [[ -z "$name" ]] && continue
    [[ -v HOST_CONST_ENTRY["$name"] ]] || unregistered+="  $name"$'\n'
done < <(printf '%s\n' "$declared_names" | sort -u)

if [[ -n "$unregistered" ]]; then
    echo "UNREGISTERED DEFAULT HOST — a test could reach it and nothing would notice."
    echo
    printf '%s' "$unregistered"
    echo
    echo "Each constant above compiles a live host into the binary, and no row in"
    echo "audit-test-live-host.sh's HOST_CONST_ENTRY table says which function turns"
    echo "it into a request."
    echo
    echo "Fix: add a row naming that function, so a test driving it is required to"
    echo "bind a local responder first. If no request path reads the constant (it is"
    echo "rendered into a generated file, handed to a subprocess, or compared as an"
    echo "identity string), register it as '-'."
    exit 1
fi

# Scan 1b: a default host written as a literal fallback (`_ => "https://…"`,
# `unwrap_or("https://…")`, `unwrap_or_else(|| "https://…"…)`) is a default
# host scan 1 cannot see, so it must be named as a constant and registered.
collect_files FALLBACK_FILES -rlE --include='*.rs' --exclude-dir=target \
    -- '(_[[:space:]]*=>|unwrap_or(_else)?[[:space:]]*\((\|\|)?)[[:space:]]*"https?://' crates
inline_hosts=""
if [[ ${#FALLBACK_FILES[@]} -gt 0 ]]; then
    run_scanner inline_hosts -f "$LIB_DIR/rust-lex.awk" -f "$LIB_DIR/test-regions.awk" -f - \
        "${FALLBACK_FILES[@]}" <<'AWK'
    FNR == 1 { whole_file_is_test = is_test_file(FILENAME) }
    {
        if (whole_file_is_test || in_test_region) next
        code = strip_code($0)
        if (code ~ /^[ \t]*$/) next
        if ($0 !~ /(_[ \t]*=>|unwrap_or(_else)?[ \t]*\((\|\|)?)[ \t]*"https?:\/\//) next
        if ($0 ~ /"https?:\/\/(localhost|127\.0\.0\.1|\[::1\]|0\.0\.0\.0)/) next
        if ($0 ~ /"https?:\/\/(example\.(com|org)|[A-Za-z0-9.-]*\.invalid)/) next
        printf("%s:%d: %s\n", FILENAME, FNR, $0)
    }
AWK
fi
if [[ -n "$inline_hosts" ]]; then
    echo "DEFAULT HOST WRITTEN AS A LITERAL FALLBACK — scan 1 reads only constants."
    echo
    echo "$inline_hosts"
    echo
    echo "Fix: name the host as a const and add a HOST_CONST_ENTRY row naming the"
    echo "function that sends the request ('-' when no request reads it)."
    exit 1
fi

# Scan 2: a test function that calls a registered entry point must name a
# loopback endpoint somewhere in its body.
entries=""
for value in "${HOST_CONST_ENTRY[@]}"; do
    [[ "$value" == "-" ]] && continue
    entries+=" $value"
done
entries+=" $EXTRA_ENTRIES"
ENTRY_RE="$(printf '%s\n' $entries | sort -u | paste -sd'|' -)"

collect_files FILES -rlE --include='*.rs' --exclude-dir=target \
    -- "\\b($ENTRY_RE)[[:space:]]*\\(" crates

if [[ ${#FILES[@]} -eq 0 ]]; then
    echo "audit-test-live-host: no network entry-point call sites found."
    exit 0
fi

# Scan 3: an entry name is matched by name alone, so a test-context function
# of the same name (a fixture helper `gitlab(…)`) would make every call of the
# helper read as a call of the entry. Such a name cannot be registered without
# flagging tests that reach nothing, which is how a request path came to be
# left out of the table; the entry takes a name no test helper carries.
# A test build of the entry itself (a `#[cfg(test)]` wrapper that sends the
# same request) carries `// live-host-entry: <why>` in the run above it.
run_scanner shadowed -v ENTRY_RE="$ENTRY_RE" \
    -f "$LIB_DIR/rust-lex.awk" -f "$LIB_DIR/test-regions.awk" -f - "${FILES[@]}" <<'AWK'
    FNR == 1 { whole_file_is_test = is_test_file(FILENAME); marked = 0 }
    {
        code = strip_code($0)
        if (comment_part($0) ~ /live-host-entry:/) marked = 1
        is_fn = (code ~ ("(^|[^A-Za-z0-9_])fn[ \t]+(" ENTRY_RE ")[ \t]*[(<]"))
        was_marked = marked
        # The marker covers the attribute/comment run above one fn.
        if (is_fn || (code !~ /^[ \t]*(#\[.*)?$/)) marked = 0
        if (!(whole_file_is_test || in_test_region)) next
        if (!is_fn || was_marked) next
        name = code
        sub(/^(.*[^A-Za-z0-9_])?fn[ \t]+/, "", name)
        sub(/[^A-Za-z0-9_].*$/, "", name)
        printf("%s:%d: %s\n", FILENAME, FNR, name)
    }
AWK

if [[ -n "$shadowed" ]]; then
    echo "ENTRY NAME SHADOWED BY A TEST HELPER — a call of the helper reads as a call of the entry."
    echo
    echo "$shadowed"
    echo
    echo "Each function above is test code with the name of a network entry point in"
    echo "audit-test-live-host.sh's table. Scan 2 matches calls by name, so the tests"
    echo "calling the helper are judged as if they drove the entry."
    echo
    echo "Fix: rename the helper, or give the entry point a name of its own and"
    echo "register that name in the table."
    exit 1
fi


# One function body at a time: a `fn` in test context buffers its lines until
# its brace block closes. Depth is counted on `strip_code` output so a brace
# inside a string literal cannot close a body early.
#
# EVERY test-context `fn` is buffered, not only the `#[test]` ones, because the
# tree's idiom is a fixture helper that builds the config (`publish_ctx`,
# `owning_ctx`, `pr_direct_crate`). The endpoint therefore belongs in the
# helper — fixing it once proves every test that drives it — so a test body is
# judged together with the bodies of the same-file helpers it calls.
run_scanner violations -v ENTRY_RE="$ENTRY_RE" \
    -f "$LIB_DIR/rust-lex.awk" -f "$LIB_DIR/test-regions.awk" -f - "${FILES[@]}" <<'AWK'
    FNR == 1 {
        report()
        prev_file = FILENAME
        reset_lex()
        whole_file_is_test = is_test_file(FILENAME)
        fn_open = 0; fn_depth = 0; fn_body = ""; fn_name = ""; fn_line = 0
        fn_cmt = ""; is_test_attr = 0; fn_is_test = 0; n_tests = 0
        delete body_of; delete cmt_of; delete test_name; delete test_line
    }

    {
        line = $0
        code = strip_code(line)
        in_test = (whole_file_is_test || in_test_region)
        # The attribute survives the attribute/comment run between it and the
        # `fn` line.
        if (code ~ /^[ \t]*#\[(test|tokio::test)/) is_test_attr = 1

        if (!fn_open && in_test && code ~ /(^|[^A-Za-z0-9_])fn[ \t]+[A-Za-z_][A-Za-z0-9_]*[ \t]*[(<]/) {
            fn_name = code
            sub(/^.*[^A-Za-z0-9_]fn[ \t]+/, "", fn_name)
            sub(/^fn[ \t]+/, "", fn_name)
            sub(/[^A-Za-z0-9_].*$/, "", fn_name)
            fn_open = 1; fn_depth = 0; fn_body = ""; fn_line = FNR
            fn_is_test = is_test_attr
        }

        if (fn_open) {
            fn_body = fn_body "\n" line
            fn_cmt = fn_cmt "\n" comment_part(line)
            fn_depth += count_char(code, "{") - count_char(code, "}")
            if (fn_depth <= 0 && fn_body ~ /\{/) {
                body_of[fn_name] = fn_body
                cmt_of[fn_name] = fn_cmt
                if (fn_is_test) {
                    n_tests++
                    test_name[n_tests] = fn_name
                    test_line[n_tests] = fn_line
                }
                fn_open = 0; fn_body = ""; fn_cmt = ""
                is_test_attr = 0; fn_is_test = 0
            }
        }
    }

    END { report() }

    # The verdicts of the file just read, printed before the next one's state
    # replaces them (bwk awk has no ENDFILE).
    function report(   i, body) {
        for (i = 1; i <= n_tests; i++) {
            body = body_of[test_name[i]]
            if (body !~ ("[^A-Za-z0-9_](" ENTRY_RE ")[ \t]*\\(")) continue
            # A body that cannot name a local endpoint at all — the entry point
            # derives its URL from the host it is given, so a loopback argument
            # would test a different code path — carries the reason it stays
            # offline instead.
            if (cmt_of[test_name[i]] ~ /live-host-ok:/) continue
            if (has_local_endpoint(with_helpers(body))) continue
            printf("%s:%d: %s\n", prev_file, test_line[i], test_name[i])
        }
        n_tests = 0
    }

    # One hop: the body plus the body of every same-file function it calls. A
    # deeper search would let an unrelated helper three levels down excuse a
    # reach the test itself never bounded.
    function with_helpers(body,   helper, combined) {
        combined = body
        for (helper in body_of) {
            if (helper == "") continue
            if (body ~ ("[^A-Za-z0-9_]" helper "[ \t]*\\("))
                combined = combined "\n" body_of[helper]
        }
        return combined
    }

    # A body proves it stays local by naming a loopback literal, by binding an
    # ephemeral port, by taking the shared refusing address, or by driving one
    # of the shared local responders whose address it then formats into the
    # config under test.
    #
    # A reserved name proves it too: `.invalid` and `example.com`/`example.org`
    # are guaranteed never to resolve to a real service (RFC 2606).
    #
    # Putting the run in dry-run or snapshot mode also proves it: those modes
    # report the request they WOULD make and never open a socket. A live-mode
    # test has no such proof and must name its endpoint.
    function has_local_endpoint(body) {
        return body ~ /127\.0\.0\.1/ ||
               body ~ /\[::1\]/ ||
               body ~ /localhost/ ||
               body ~ /0\.0\.0\.0/ ||
               body ~ /\{addr\}/ ||
               body ~ /local_addr\(/ ||
               body ~ /refusing_addr\(/ ||
               body ~ /responder/ ||
               body ~ /\.invalid/ ||
               body ~ /example\.(com|org)/ ||
               body ~ /dry_run/ ||
               body ~ /dry-run/ ||
               body ~ /DryRun/ ||
               body ~ /snapshot/
    }
AWK

if [[ -n "$violations" ]]; then
    echo "TEST REACHES A LIVE REGISTRY — the default host is one absent config field away."
    echo
    echo "$violations"
    echo
    echo "Each function above drives a network entry point without naming a loopback"
    echo "endpoint. When the config it builds leaves the endpoint field unset, the"
    echo "publisher falls back to the compiled-in default and the test sends a real"
    echo "request to the real registry."
    echo
    echo "Fix: bind a local responder and point the config's endpoint field at it —"
    echo "  let (addr, calls) = spawn_oneshot_http_responder(vec![..]);"
    echo "  cfg.source_repo = Some(format!(\"http://{addr}/api/v2/package\"));"
    echo "A test that must not send anything at all still sets the field, so a later"
    echo "edit to the short-circuit it relies on cannot silently reach the feed."
    exit 1
fi

echo "audit-test-live-host: ${#HOST_CONST_ENTRY[@]} default hosts registered; every test driving a network entry point binds a local endpoint."
