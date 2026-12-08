The push to {{ target }} uses the first token that is set:

1. `repository.token`
2. `{{ publisher_vars | join(sep="`, then `") }}`
3. the run's GitHub token (`--token`, or the `ANODIZER_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN` value read at startup, or, when all three are unset, the GitHub token file: `env_files.github_token`, else `~/.config/anodizer/github_token`, else `~/.config/goreleaser/github_token`; with the list form of `env_files` no token file is read and a `GITHUB_TOKEN` line in one of the listed files takes its place); a GitLab or Gitea token is never sent to GitHub
4. `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN`, `GH_TOKEN`

The pull request is opened with the first token that is set:

1. `repository.pull_request.token`
2. `repository.token`
3. `{{ publisher_vars | join(sep="`, then `") }}`
4. the run's GitHub token (`--token`, or the `ANODIZER_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN` value read at startup, or, when all three are unset, the GitHub token file: `env_files.github_token`, else `~/.config/anodizer/github_token`, else `~/.config/goreleaser/github_token`; with the list form of `env_files` no token file is read and a `GITHUB_TOKEN` line in one of the listed files takes its place); a GitLab or Gitea token is never sent to GitHub
5. `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN`, `GH_TOKEN`

Preflight asks GitHub whether that token may open the pull request, with an empty request that opens nothing. A fine-grained personal access token or a GitHub App token (the Actions `GITHUB_TOKEN`) can read a public repository but cannot open a pull request on one its owner is not a member of; preflight reports that before anything is pushed, and names `repository.pull_request.token`. Set it to a token that can, such as a classic token with the `public_repo` scope.

Since v0.30.0 the publisher's own variable comes before the run token in the pull request list. A configuration that opened its pull requests with the run token before then, while the publisher's variable held a token limited to the fork, opens them with the fork token now; set `repository.pull_request.token` to the token that opened them before.

{% if gh_login is defined and not gh_login %}With none of these set, the publish fails.{% else %}With none of these set, the `gh` CLI's own login opens the pull request; with neither a token nor `gh`, the publish fails.{% endif %}
