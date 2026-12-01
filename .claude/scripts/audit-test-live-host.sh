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
#   1b. A default host written as a literal fallback (`unwrap_or("https://…")`,
#      `None => "https://…"`) instead of a named constant with a row.
#   1c. A production function that reads a registered constant, by name or
#      through a resolver in HOST_RESOLVER, missing from that constant's row
#      (and not listed in HOST_NON_REQUEST as a reader that sends nothing).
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
source "$LIB_DIR/plural.sh"
ROOT="${1:-$(git rev-parse --show-toplevel 2>/dev/null || pwd)}"
cd "$ROOT"

# The population, one row per compiled-in default host: the constant, and the
# functions that turn it into a request. `-` marks a constant that no request
# path reads — it is rendered into a generated file (an install script's base
# URL, the attribution footer), passed to a signing subprocess, or compared as
# an identity string — so no test can reach a host through it.
#
# An entry is a function's name, or `Type.method` for a method: a method name
# such as `preflight`, `reconcile`, `rollback`, `send` or `new` is shared by
# many types, so it is never registered bare.
#
# Keep the left column exactly in step with the constants the tree declares;
# scan 1 fails when it drifts. Scan 1c fails when a production function reads
# a constant of a row (by name, or through a resolver below) and is neither in
# that row nor in HOST_NON_REQUEST.
declare -A HOST_CONST_ENTRY=(
    [ANODIZER_BUILDER_ID]='-'
    [ANODIZER_BUILD_TYPE]='-'
    [ANODIZER_URL]='-'
    [ANTHROPIC_API_BASE]='make_provider AnthropicProvider.from_env'
    [API_BASE]='send_linkedin publish_to_gemfury confirm_version_absent delete_version version_already_published GemFuryPublisher.preflight'
    [AUR_RPC_BASE]='query_aur_rpc'
    [CLOUDSMITH_API_BASE]='publish_to_cloudsmith publish_to_cloudsmith_into CloudsmithPublisher.preflight CloudsmithPublisher.rollback'
    [COMMUNITY_PUSH_SOURCE]='publish_to_chocolatey run_preflight_inner run_post_publish_pollers ChocolateyPublisher.preflight ChocolateyPublisher.reconcile'
    [CRATES_IO_API]='probe_token_auth CargoPublisher.preflight'
    [CRATES_IO_INDEX]='publish_to_cargo CargoCratesIo.check is_already_published crate_exists_on_index published_on_crates_io poll_crates_io_index wait_for_workspace_deps_to_appear'
    [CRATES_IO_STATIC]='publish_to_cargo fetch_published_crate'
    [CURRENT_SCHEMA_URL]='-'
    [DEFAULT_BASE_URL]='-'
    [DEFAULT_GITEA_INSTANCE]='run_gitea_backend gitea_release_access release_preflight gitea_live_sources fetch_gitea_commits ForgeApi.new'
    [DEFAULT_GITHUB_SERVER_URL]='-'
    [DEFAULT_GITLAB_API]='run_gitlab_backend delete_forge_release gitlab_release_access release_preflight gitlab_live_sources ForgeApi.new'
    [DEFAULT_GITLAB_DOWNLOAD]='-'
    [DEFAULT_KREW_RELEASE_BOT_WEBHOOK_URL]='publish_to_krew'
    [DEFAULT_PDS_URL]='send_bluesky'
    [DEFAULT_REGISTRY_URL]='publish_to_mcp McpPublisher.preflight'
    [DEFAULT_REPOSITORY]='publish_to_pypi check_not_burned_on_npm_pypi PypiPublisher.preflight PypiPublisher.reconcile'
    [DEFAULT_TIMESTAMP_URL]='-'
    [DISCORD_API_BASE]='send_discord DiscordAnnouncer.send'
    [DOCKERHUB_API_BASE]='publish_to_dockerhub_into restore_dockerhub_target_with_env DockerhubPublisher.preflight'
    [GITEA_COM_API]='close_milestones close_milestone_gitea'
    [GITHUB_API]='build_octocrab_client check_github_rate_limit_with_sleep close_pr_via_api_with_env create_pr_via_api_with_env fetch_default_branch_with_env github_release_access github_repo_check list_prs_for_head pull_request_token_check repo_push_check close_milestones_with is_plugin_in_krew_index github_live_sources run_post_publish_pollers run_with_logger token_checks version_pr_for_target GithubApi.new GithubAssetClient.live_source HomebrewCorePublisher.preflight HomebrewCorePublisher.reconcile Winget.check'
    [GITHUB_OIDC_ISSUER]='-'
    [GITHUB_RAW]='fetch_url_as_yaml probe_remote_all_noop_inner resolve_include_recursive'
    [GITHUB_UPLOADS]='build_octocrab_client run_github_backend'
    [GITHUB_WEB]='clone_repo maybe_submit_pr_with_env sync_to_upstream run_github_backend'
    [GITLAB_COM_API]='close_milestones close_milestone_gitlab fetch_gitlab_commits'
    [GITLAB_COM_DOWNLOAD]='-'
    [GRAPHQL_URL]='do_mutation'
    [MINT_URL]='mint_trusted_publishing_token revoke_trusted_publishing_token'
    [NPM_DEFAULT_REGISTRY]='publish_with_registry check_not_burned_on_npm_pypi publish_optional_deps publish_postinstall NpmPublisher.preflight NpmPublisher.reconcile ReTagger.retag_config'
    [OPENAI_API_BASE]='make_provider OpenAiProvider.from_env'
    [PUSH_BASE]='publish_to_gemfury publish_crate_to_gemfury'
    [REDDIT_OAUTH_BASE]='send_reddit'
    [REDDIT_TOKEN_BASE]='send_reddit'
    [SNAP_INFO_BASE]='snap_version_in_channel_map'
    [TELEGRAM_API_BASE]='send_telegram'
    [TWITTER_TWEETS_URL]='send_twitter'
)

# A resolver returns a row's constant, or the config or environment value
# that overrides it, or a URL built on it. Its callers are the readers scan 1c
# holds to the row. Each resolver is a free function of that name.
declare -A HOST_RESOLVER=(
    [api_base]='GITHUB_API'
    [api_base_from]='API_BASE'
    [aur_rpc_base]='AUR_RPC_BASE'
    [clone_url]='GITHUB_WEB'
    [cloudsmith_api_base_from]='CLOUDSMITH_API_BASE'
    [cloudsmith_upload_url]='CLOUDSMITH_API_BASE'
    [crates_io_api_base]='CRATES_IO_API'
    [crates_io_index_base]='CRATES_IO_INDEX'
    [crates_io_static_base]='CRATES_IO_STATIC'
    [dockerhub_api_base]='DOCKERHUB_API_BASE'
    [forge_download_base]='DEFAULT_GITEA_INSTANCE GITHUB_WEB'
    [gitea_api_base]='DEFAULT_GITEA_INSTANCE'
    [normalize_include_url]='GITHUB_RAW'
    [opencollective_graphql_base]='GRAPHQL_URL'
    [public_index_api_base]='GITHUB_API'
    [push_base_from]='PUSH_BASE'
    [push_source]='COMMUNITY_PUSH_SOURCE'
    [reddit_oauth_base]='REDDIT_OAUTH_BASE'
    [reddit_token_base]='REDDIT_TOKEN_BASE'
    [repo_url]='GITHUB_WEB'
    [resolve_registry]='NPM_DEFAULT_REGISTRY'
    [resolve_registry_url]='DEFAULT_REGISTRY_URL'
    [resolve_repository]='DEFAULT_REPOSITORY'
    [resolve_webhook_url]='DEFAULT_KREW_RELEASE_BOT_WEBHOOK_URL'
    [sparse_index_url]='CRATES_IO_INDEX'
    [static_registry]='NPM_DEFAULT_REGISTRY'
    [static_repository]='DEFAULT_REPOSITORY'
    [telegram_api_base]='TELEGRAM_API_BASE'
    [twitter_tweets_url]='TWITTER_TWEETS_URL'
    [upload_base]='GITHUB_UPLOADS'
    [web_base]='GITHUB_WEB'
)

# A reader of a row's constant that sends no request with it: it renders the
# URL into a file or a record, prints it in a message, or compares it as an
# identity. Keyed `CONSTANT:reader`; an entry no reader matches fails.
declare -A HOST_NON_REQUEST=(
    ['COMMUNITY_PUSH_SOURCE:targets_community_gallery']='compares the configured feed with the community gallery'
    ['COMMUNITY_PUSH_SOURCE:check_not_burned_on_moderated_registries']='prints the push target in the skip line; the probe it calls takes a package id, and the caller builds the probe'
    ['DEFAULT_GITEA_INSTANCE:default_download_base']='the base the download URLs written into manifests are built on'
    ['DEFAULT_GITEA_INSTANCE:known_forge_hosts']='lists hosts that a remote URL is compared with'
    ['DEFAULT_GITEA_INSTANCE:release_forge_hosts']='lists hosts that a remote URL is compared with'
    ['DEFAULT_GITEA_INSTANCE:release_remote_choice_in']='compares the remotes with the release host to pick one'
    ['DEFAULT_GITEA_INSTANCE:release_page']='the release page printed in a message'
    ['DEFAULT_GITEA_INSTANCE:release_repo']='the release URL written into the binstall metadata'
    ['GITHUB_API:build_homebrew_crate_reconcile_target']='writes the base into a reconcile target; the sweep sends from the target'
    ['GITHUB_API:build_krew_reconcile_target']='writes the base into a reconcile target; the sweep sends from the target'
    ['GITHUB_API:build_nix_reconcile_target']='writes the base into a reconcile target; the sweep sends from the target'
    ['GITHUB_API:build_scoop_reconcile_target']='writes the base into a reconcile target; the sweep sends from the target'
    ['GITHUB_API:cask_reconcile_target']='writes the base into a reconcile target; the sweep sends from the target'
    ['GITHUB_API:GhCli.with_program']='names the host gh runs against; the request is the gh child process'"'"'s'
    ['GITHUB_WEB:aur_resolve_fields']='the project URL written into the PKGBUILD'
    ['GITHUB_WEB:default_download_base']='the base the download URLs written into manifests are built on'
    ['GITHUB_WEB:default_download_url']='the download URL template written into manifests'
    ['GITHUB_WEB:finalize_publish']='the clone URL recorded for the rollback'
    ['GITHUB_WEB:generate_formula_with_opts']='the homepage written into the formula'
    ['GITHUB_WEB:generate_manifest_with_opts']='the homepage written into the scoop manifest'
    ['GITHUB_WEB:GhCli.for_urls']='names the host gh runs against; the request is the gh child process'"'"'s'
    ['GITHUB_WEB:GhCli.with_program']='names the host gh runs against; the request is the gh child process'"'"'s'
    ['GITHUB_WEB:infer_repository_from_release']='the repository URL written into server.json'
    ['GITHUB_WEB:InstallScriptStage.run']='the base URL written into the install script'
    ['GITHUB_WEB:known_forge_hosts']='lists hosts that a remote URL is compared with'
    ['GITHUB_WEB:KrewPublisher.rollback']='the pull request URL printed in a message'
    ['GITHUB_WEB:load_github_web']='the base of the profile links written into the changelog'
    ['GITHUB_WEB:publish_to_scoop']='the clone URL recorded for the rollback'
    ['GITHUB_WEB:record_tap_push']='the clone URL recorded for the rollback'
    ['GITHUB_WEB:release_forge_hosts']='lists hosts that a remote URL is compared with'
    ['GITHUB_WEB:release_remote_choice_in']='compares the remotes with the release host to pick one'
    ['GITHUB_WEB:release_repo']='the release URL written into the binstall metadata'
    ['GITHUB_WEB:release_repo_coords']='the release URL written into the nix derivation'
    ['GITHUB_WEB:render_krew_manifest_for_crate']='the homepage written into the krew manifest'
    ['GITHUB_WEB:repository_for_url']='compares a recorded clone URL with each repository block'
    ['GITHUB_WEB:resolve_download_url']='the download URL written into the homebrew-core formula'
    ['GITHUB_WEB:resolve_metadata']='the project URL written into the nuspec'
    ['GITHUB_WEB:rollback_publish']='the pull request URL printed in a message'
    ['GITHUB_WEB:winget_evidence']='the pull request search URL recorded as the row'"'"'s reference'
    ['GITHUB_WEB:WingetPublisher.rollback']='the pull request URL printed in a message'
    ['NPM_DEFAULT_REGISTRY:npm_hint']='compares the registry with the public one to word a hint'
    ['NPM_DEFAULT_REGISTRY:rollback_token']='compares the resolved registry with the recorded one to pick the token'
)

# Entry points whose request reaches a default host through something other
# than one of the constants above: octocrab's own release calls behind
# run_github_backend, and the registries whose host a resolver hands over.
EXTRA_ENTRIES='close_milestones delete_version github_release_access publish_to_artifactory publish_to_cargo release_preflight run_github_backend version_already_published'

# Scan 1: every non-loopback absolute-URL constant or static declared in
# production must have a row above. rustfmt moves a long declaration's value
# onto the next line, so each declaration is read whole, from its keyword to
# its `;`. The URL is read off the raw text with comments cut, so a URL in a
# comment is prose rather than a declaration.
collect_files CONST_FILES -rlE --include='*.rs' --exclude-dir=target \
    -- '(const|static)[[:space:]]+[A-Z][A-Z0-9_]*[[:space:]]*:' crates
run_scanner declared_names -f "$LIB_DIR/rust-lex.awk" -f "$LIB_DIR/test-regions.awk" -f - \
    "${CONST_FILES[@]}" <<'AWK'
    FNR == 1 { whole_file_is_test = is_test_file(FILENAME); decl = "" }
    {
        if (whole_file_is_test || in_test_region) { decl = ""; next }
        code = strip_code($0)
        raw = $0
        cmt = comment_part($0)
        if (substr(cmt, 1, 2) == "//" && length(cmt) <= length(raw))
            raw = substr(raw, 1, length(raw) - length(cmt))
        if (decl == "") {
            if (code !~ /(^|[^A-Za-z0-9_])(const|static)[ \t]+[A-Z][A-Z0-9_]*[ \t]*:/) next
            decl = raw
        } else {
            decl = decl " " raw
        }
        if (code !~ /;[ \t]*$/) next
        d = decl
        decl = ""
        gsub(/[[:space:]]+/, " ", d)
        # The literal is elided from the code half, so read the host from the
        # raw text: only a declaration reaches here.
        if (d !~ /:[ ]?&[^=]*=[ ]?"https?:\/\//) next
        if (d ~ /"https?:\/\/(localhost|127\.0\.0\.1|\[::1\]|0\.0\.0\.0)/) next
        if (d ~ /"https?:\/\/(example\.(com|org)|[A-Za-z0-9.-]*\.invalid)/) next
        # Schema and predicate identifiers name a vocabulary, not a service.
        if (d ~ /"https?:\/\/(in-toto\.io|slsa\.dev|schemas\.microsoft\.com|www\.w3\.org|json-schema\.org)/) next
        match(d, /(^|[^A-Za-z0-9_])(const|static) [A-Z][A-Z0-9_]*/)
        name = substr(d, RSTART, RLENGTH)
        sub(/^.*(const|static) /, "", name)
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

# Scan 1b: a default host written as a literal fallback is a default host scan
# 1 cannot see, so it must be named as a constant and registered. The
# spellings: `_ => "https://…"`, `None => "https://…"`, `unwrap_or("https://…")`,
# `unwrap_or_else(|…| "https://…"…)`, `map_or("https://…", …)`,
# `map_or_else(|…| "https://…", …)`, `else { "https://…" }`,
# `.or(Some("https://…"))`, `.or_else(|…| Some("https://…"))`, the closure
# taking any parameters, each also with the literal wrapped in
# `String::from(…)` or `format!(…)` (unless the format fills in the host) or
# behind a `{` block. rustfmt breaks a long statement
# over several lines, so the scan reads each statement whole: lines join
# until the parentheses balance and the line ends in `;`, `,`, `{` or `}`,
# and the joined text has its whitespace squeezed.
collect_files FALLBACK_FILES -rlE --include='*.rs' --exclude-dir=target \
    -- '"https?://' crates
inline_hosts=""
if [[ ${#FALLBACK_FILES[@]} -gt 0 ]]; then
    run_scanner inline_hosts -f "$LIB_DIR/rust-lex.awk" -f "$LIB_DIR/test-regions.awk" -f - \
        "${FALLBACK_FILES[@]}" <<'AWK'
    FNR == 1 {
        flush()
        whole_file_is_test = is_test_file(FILENAME)
        stmt = ""; stmt_line = 0; parens = 0; stmt_file = FILENAME
    }
    {
        if (whole_file_is_test || in_test_region) { flush(); next }
        code = strip_code($0)
        if (code ~ /^[ \t]*$/) next
        raw = $0
        cmt = comment_part($0)
        if (substr(cmt, 1, 2) == "//" && length(cmt) <= length(raw))
            raw = substr(raw, 1, length(raw) - length(cmt))
        if (stmt == "") stmt_line = FNR
        stmt = stmt " " raw
        parens += count_char(code, "(") - count_char(code, ")")
        if (parens <= 0 && code ~ /[;,{}][ \t]*$/) flush()
    }
    END { flush() }

    function flush(   s, rest, at, url) {
        if (stmt == "") return
        s = stmt
        stmt = ""; parens = 0
        gsub(/[[:space:]]+/, " ", s)
        gsub(/\( /, "(", s)
        gsub(/ \)/, ")", s)
        rest = s
        while (match(rest, /(^|[^A-Za-z0-9_])((_|None) ?=> ?|unwrap_or ?\(|(unwrap_or_else|map_or_else|or_else) ?\(\|[^|]*\| ?|map_or ?\(|else ?|or ?\()(\{ ?)?(Some ?\()?((String::from|format!) ?\()?"https?:\/\//)) {
            url = substr(rest, RSTART, RLENGTH)
            rest = substr(rest, RSTART + RLENGTH)
            sub(/^.*"https?:\/\//, "", url)
            # A host the format string fills in is no default host.
            if (rest ~ /^\{/) continue
            if (rest ~ /^(localhost|127\.0\.0\.1|\[::1\]|0\.0\.0\.0)/) continue
            if (rest ~ /^(example\.(com|org)|[A-Za-z0-9.-]*\.invalid)/) continue
            printf("%s:%d: %s\n", stmt_file, stmt_line, s)
            break
        }
        stmt_file = FILENAME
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

# Scan 1c: every production function that reads a row's constant, by name or
# through a resolver, is registered in that row (a free function by its name,
# a method as `Type.method`) or listed in HOST_NON_REQUEST. A row naming the
# function that is handed a finished URL, and not the one where the default
# becomes a request, leaves the reader's tests unjudged by scan 2.
#
# The same pass lists every production function and method, so a bare entry
# that names only methods (every type's method of that name would match) is
# reported too.
read_consts=()
for name in "${!HOST_CONST_ENTRY[@]}"; do
    [[ "${HOST_CONST_ENTRY[$name]}" == "-" ]] || read_consts+=("$name")
done
CONSTS_RE="$(printf '%s\n' "${read_consts[@]}" | sort | paste -sd'|' -)"
resolver_pairs=()
for name in "${!HOST_RESOLVER[@]}"; do
    resolver_pairs+=("$name=${HOST_RESOLVER[$name]// /,}")
done
RESOLVERS="$(printf '%s\n' "${resolver_pairs[@]}" | sort | paste -sd'|' -)"
RESOLVER_RE="$(printf '%s\n' "${!HOST_RESOLVER[@]}" | sort | paste -sd'|' -)"

all_entries=""
for value in "${HOST_CONST_ENTRY[@]}"; do
    [[ "$value" == "-" ]] && continue
    all_entries+=" $value"
done
all_entries+=" $EXTRA_ENTRIES"
ENTRY_LIST="$(printf '%s\n' $all_entries | sort -u)"

collect_files READER_FILES -rlwE --include='*.rs' --exclude-dir=target \
    -- "$CONSTS_RE|$RESOLVER_RE" crates
reader_records=""
if [[ ${#READER_FILES[@]} -gt 0 ]]; then
    run_scanner reader_records -v CONSTS="$CONSTS_RE" -v RESOLVERS="$RESOLVERS" \
        -f "$LIB_DIR/rust-lex.awk" -f "$LIB_DIR/test-regions.awk" -f - "${READER_FILES[@]}" <<'AWK'
    # Records: R const qual file:line (a function reading a constant),
    # O const declared-name file:line (a read outside any function),
    # F name (a free function), M Type.name (a method).
    BEGIN {
        n_consts = split(CONSTS, const_list, "|")
        n_res = split(RESOLVERS, res_pairs, "|")
        for (i = 1; i <= n_res; i++) {
            split(res_pairs[i], kv, "=")
            res_name[i] = kv[1]; res_consts[i] = kv[2]
        }
    }
    FNR == 1 {
        reset_lex()
        whole_file_is_test = is_test_file(FILENAME)
        depth = 0; fn_open = 0; n_impl = 0; impl_pending = 0; impl_head = ""
        decl_open = ""
    }
    {
        if (whole_file_is_test || in_test_region) next
        code = strip_code($0)
        # A format capture (`"{CRATES_IO_API}/api/v1"`) sits inside the
        # literal the code half elides, so it is read off the raw line.
        caps = $0
        cmt = comment_part($0)
        if (substr(cmt, 1, 2) == "//" && length(cmt) <= length(caps))
            caps = substr(caps, 1, length(caps) - length(cmt))

        if (!fn_open && !impl_pending && code ~ /(^|[^A-Za-z0-9_])(impl|trait)([ \t<]|$)/ && code !~ /(^|[^A-Za-z0-9_])fn[ \t]/ && code !~ /->[ \t]*impl|[(,:][ \t]*impl[ \t]/) {
            impl_pending = 1; impl_head = ""
        }
        if (impl_pending) {
            impl_head = impl_head " " code
            if (index(code, "{") > 0) {
                impl_pending = 0
                n_impl++
                impl_type[n_impl] = type_of(impl_head)
                impl_depth[n_impl] = depth
            } else if (code ~ /;[ \t]*$/) {
                impl_pending = 0
            }
        }

        if (!fn_open) {
            name = fn_header(code)
            if (name != "") {
                fn_open = 1; fn_name = name; fn_line = FNR; fn_body = ""; fn_caps = ""
                fn_depth0 = depth; fn_braced = 0
                fn_qual = (n_impl > 0 ? impl_type[n_impl] "." name : name)
                print (n_impl > 0 ? "M\t" : "F\t") fn_qual
            } else if (depth == (n_impl > 0 ? impl_depth[n_impl] + 1 : 0)) {
                outside(code, caps)
            }
        }

        if (fn_open) {
            fn_body = fn_body "\n" code
            fn_caps = fn_caps "\n" caps
            if (index(code, "{") > 0) fn_braced = 1
        }

        depth += count_char(code, "{") - count_char(code, "}")

        if (fn_open) {
            if (!fn_braced && code ~ /;[ \t]*$/) fn_open = 0
            else if (fn_braced && depth <= fn_depth0) { close_fn(); fn_open = 0 }
        }
        while (n_impl > 0 && depth <= impl_depth[n_impl]) n_impl--
    }

    # The type an `impl` or `trait` header names: the type after `for`, the
    # last path segment, generics dropped.
    function type_of(h,   t) {
        t = h
        sub(/^(.*[^A-Za-z0-9_])?(impl|trait)/, "", t)
        sub(/\{.*$/, "", t)
        sub(/[ \t]where[ \t].*$/, "", t)
        t = strip_generics(t)
        if (t ~ /[ \t]for[ \t]/) sub(/^.*[ \t]for[ \t]+/, "", t)
        gsub(/^[ \t&]+|[ \t]+$/, "", t)
        sub(/^(mut|dyn)[ \t]+/, "", t)
        sub(/^.*::/, "", t)
        sub(/[^A-Za-z0-9_].*$/, "", t)
        return t
    }
    function strip_generics(s,   out, i, n, c, d) {
        out = ""; d = 0; n = length(s)
        for (i = 1; i <= n; i++) {
            c = substr(s, i, 1)
            if (c == "<") { d++; continue }
            if (c == ">" && d > 0 && substr(s, i - 1, 1) != "-") { d--; continue }
            if (d == 0) out = out c
        }
        return out
    }
    function names_const(body, caps, c) {
        return body ~ ("(^|[^A-Za-z0-9_])" c "([^A-Za-z0-9_]|$)") || caps ~ ("\\{" c "[}:]")
    }
    function calls(body, r) {
        return body ~ ("(^|[^A-Za-z0-9_.])" r "[ \t]*\\(")
    }
    function is_resolver_of(n, c,   i) {
        for (i = 1; i <= n_res; i++)
            if (res_name[i] == n && ("," res_consts[i] ",") ~ ("," c ",")) return 1
        return 0
    }
    function close_fn(   i, j, k, cs) {
        for (i = 1; i <= n_consts; i++)
            if (names_const(fn_body, fn_caps, const_list[i]) && !is_resolver_of(fn_name, const_list[i]))
                printf("R\t%s\t%s\t%s:%d\n", const_list[i], fn_qual, FILENAME, fn_line)
        for (i = 1; i <= n_res; i++) {
            if (fn_name == res_name[i] || !calls(fn_body, res_name[i])) continue
            k = split(res_consts[i], cs, ",")
            for (j = 1; j <= k; j++)
                if (!is_resolver_of(fn_name, cs[j]))
                    printf("R\t%s\t%s\t%s:%d\n", cs[j], fn_qual, FILENAME, fn_line)
        }
    }
    # A declaration rustfmt wraps carries its value on the lines after the
    # one naming it, so the name is kept until the `;` ends it.
    function outside(code, caps,   i, decl) {
        if (code ~ /^[ \t]*(pub([ \t]*\([^)]*\))?[ \t]+)?use[ \t]/) return
        decl = (decl_open != "" ? decl_open : "-")
        if (match(code, /(^|[^A-Za-z0-9_])(const|static)[ \t]+[A-Z][A-Z0-9_]*/)) {
            decl = substr(code, RSTART, RLENGTH)
            sub(/^.*(const|static)[ \t]+/, "", decl)
        }
        decl_open = (code ~ /;[ \t]*$/ ? "" : decl)
        if (decl_open == "-") decl_open = ""
        for (i = 1; i <= n_consts; i++) {
            if (decl == const_list[i]) continue
            if (names_const(code, caps, const_list[i]))
                printf("O\t%s\t%s\t%s:%d\n", const_list[i], decl, FILENAME, FNR)
        }
    }
AWK
fi

declare -A free_fns=() method_quals=() method_names=()
unregistered_readers=""
while IFS=$'\t' read -r kind a b c; do
    case "$kind" in
    F) free_fns["$a"]=1 ;;
    M)
        method_quals["$a"]=1
        method_names["${a#*.}"]+=" $a"
        ;;
    R)
        [[ " ${HOST_CONST_ENTRY[$a]} " == *" $b "* ]] && continue
        [[ -v HOST_NON_REQUEST["$a:$b"] ]] && continue
        unregistered_readers+="  $c: $b reads $a"$'\n'
        ;;
    O)
        # A module-level alias of a constant (`const SERVER: &str = GITHUB_WEB;`)
        # is a constant of its own, held to its own row.
        [[ "$b" != "-" && -v HOST_CONST_ENTRY["$b"] ]] && continue
        unregistered_readers+="  $c: a read of $a outside any function"$'\n'
        ;;
    esac
done <<<"$reader_records"

bare_methods=""
for entry in $ENTRY_LIST; do
    [[ "$entry" == *.* ]] && continue
    [[ -v free_fns["$entry"] ]] && continue
    [[ -v method_names["$entry"] ]] || continue
    bare_methods+="  $entry, a method of${method_names[$entry]}"$'\n'
done

if [[ -n "$unregistered_readers" || -n "$bare_methods" ]]; then
    if [[ -n "$unregistered_readers" ]]; then
        echo "DEFAULT HOST READ OUTSIDE ITS ROW — scan 2 does not judge the tests that drive it."
        echo
        printf '%s' "$unregistered_readers"
        echo
        echo "Each function above reads a default host, by name or through a resolver"
        echo "in HOST_RESOLVER, and is not in that constant's HOST_CONST_ENTRY row."
        echo
        echo "Fix: add it to the row (a method as Type.method), or, when it sends no"
        echo "request with the URL (it writes it into a file, prints it, or compares it"
        echo "as an identity), add 'CONSTANT:reader' to HOST_NON_REQUEST with the reason."
        echo
    fi
    if [[ -n "$bare_methods" ]]; then
        echo "ENTRY NAMES A METHOD BY ITS BARE NAME — every type's method of that name would match."
        echo
        printf '%s' "$bare_methods"
        echo
        echo "Fix: register it as Type.method."
    fi
    exit 1
fi
# Scan 2: a test function that calls a registered entry point must name a
# loopback endpoint somewhere in its body. A bare entry is matched as a call
# of its name; a `Type.method` entry when the test and its helpers name the
# type and call the method on a value or through the type's path.
bare_entries=()
method_entries=()
method_words=()
for entry in $ENTRY_LIST; do
    if [[ "$entry" == *.* ]]; then
        method_entries+=("$entry")
        method_words+=("${entry#*.}")
    else
        bare_entries+=("$entry")
    fi
done
ENTRY_RE="$(printf '%s\n' "${bare_entries[@]}" | paste -sd'|' -)"
METHOD_ENTRIES="$(printf '%s\n' "${method_entries[@]}" | paste -sd'|' -)"
CALL_RE="$(printf '%s\n' "${bare_entries[@]}" "${method_words[@]}" | sort -u | paste -sd'|' -)"

collect_files FILES -rlE --include='*.rs' --exclude-dir=target \
    -- "\\b($CALL_RE)[[:space:]]*\\(" crates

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
run_scanner violations -v ENTRY_RE="$ENTRY_RE" -v METHOD_ENTRIES="$METHOD_ENTRIES" \
    -f "$LIB_DIR/rust-lex.awk" -f "$LIB_DIR/test-regions.awk" -f - "${FILES[@]}" <<'AWK'
    BEGIN { n_methods = split(METHOD_ENTRIES, method_list, "|") }
    FNR == 1 {
        report()
        prev_file = FILENAME
        reset_lex()
        whole_file_is_test = is_test_file(FILENAME)
        fn_open = 0; fn_depth = 0; fn_body = ""; fn_name = ""; fn_line = 0
        fn_cmt = ""; fn_code = ""; is_test_attr = 0; fn_is_test = 0; n_tests = 0
        delete body_of; delete code_of; delete cmt_of; delete test_name; delete test_line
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
            fn_code = fn_code "\n" code
            fn_cmt = fn_cmt "\n" comment_part(line)
            fn_depth += count_char(code, "{") - count_char(code, "}")
            if (fn_depth <= 0 && fn_body ~ /\{/) {
                body_of[fn_name] = fn_body
                code_of[fn_name] = fn_code
                cmt_of[fn_name] = fn_cmt
                if (fn_is_test) {
                    n_tests++
                    test_name[n_tests] = fn_name
                    test_line[n_tests] = fn_line
                }
                fn_open = 0; fn_body = ""; fn_cmt = ""; fn_code = ""
                is_test_attr = 0; fn_is_test = 0
            }
        }
    }

    END { report() }

    # The verdicts of the file just read, printed before the next one's state
    # replaces them (bwk awk has no ENDFILE).
    function report(   i, body, combined) {
        for (i = 1; i <= n_tests; i++) {
            body = body_of[test_name[i]]
            combined = with_helpers(body)
            if (!(ENTRY_RE != "" && body ~ ("[^A-Za-z0-9_](" ENTRY_RE ")[ \t]*\\(")) && !calls_method_entry(code_with_helpers(body, code_of[test_name[i]]))) continue
            # A body that cannot name a local endpoint at all — the entry point
            # derives its URL from the host it is given, so a loopback argument
            # would test a different code path — carries the reason it stays
            # offline instead.
            if (cmt_of[test_name[i]] ~ /live-host-ok:/) continue
            if (has_local_endpoint(combined)) continue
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

    # The code half of the body and its one-hop helpers: a method entry is
    # matched without string literals, since a scanner test quotes
    # `impl Publisher for …` fixtures that call nothing.
    function code_with_helpers(body, code,   helper, combined) {
        combined = code
        for (helper in code_of) {
            if (helper == "") continue
            if (body ~ ("[^A-Za-z0-9_]" helper "[ \t]*\\("))
                combined = combined "\n" code_of[helper]
        }
        return combined
    }

    # A method name (`preflight`, `send`) is shared by many types, so the type
    # must be named too: `ChocolateyPublisher::new(…)` then `.preflight(…)`, or
    # `ChocolateyPublisher::preflight(…)`.
    function calls_method_entry(body,   i, parts, t, m) {
        for (i = 1; i <= n_methods; i++) {
            split(method_list[i], parts, ".")
            t = parts[1]; m = parts[2]
            if (body !~ ("(^|[^A-Za-z0-9_])" t "([^A-Za-z0-9_]|$)")) continue
            if (body ~ ("\\." m "[ \t]*\\(") || body ~ (t "::" m "[ \t]*\\(")) return 1
        }
        return 0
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

echo "audit-test-live-host: $(plural "${#HOST_CONST_ENTRY[@]}" "default host" "default hosts") registered, $(plural "${#bare_entries[@]}" "entry function" "entry functions") and $(plural "${#method_entries[@]}" "entry method" "entry methods"); every test driving one binds a local endpoint."
