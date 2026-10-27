+++
title = "Gitea"
description = "Create releases and upload assets to Gitea"
weight = 2
template = "docs.html"
+++

Anodizer can create releases and upload assets to Gitea repositories.

## Version form

**Version form:** the tag's version as written: a tag `v2024.01.15` sends `2024.01.15`.

## Minimal config

```yaml
release:
  gitea:
    owner: myorg
    name: myrepo
```

`owner` and `name` are inferred from the `origin` git remote when omitted, so a block may name only a token override:

```yaml
release:
  gitea:
    token: "{{ .Env.RELEASE_GITEA_TOKEN }}"   # owner/name come from the origin remote
```

Gitea has no canonical public host, so the remote is read only when `gitea_urls.api` names its host (`https://gitea.mycorp.com/api/v1` reads a `gitea.mycorp.com` remote). Without `gitea_urls.api`, or with a remote on another host, nothing is filled and the block is refused naming the host.

## Gitea-specific config

The `release` config is shared across all SCM providers. See the [GitHub releases](@/docs/publish/github.md) page for the full list of shared fields. The Gitea-specific fields are:

### Gitea URLs (`gitea_urls`)

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `api` | string | auto-derived | Gitea API base URL |
| `download` | string | derived from api | Gitea download base URL |
| `skip_tls_verify` | bool | `false` | Skip TLS certificate verification |

## Environment variables

| Variable | Description |
|----------|-------------|
| `GITEA_TOKEN` | Gitea API token |

## Release modes

Control how release notes are handled when a release already exists:

| Mode | Behavior |
|------|----------|
| `keep-existing` | Keep existing release body unchanged |
| `append` | Append new content after existing body |
| `prepend` | Prepend new content before existing body |
| `replace` | Replace existing body entirely |

## Behavior

- Supports draft and prerelease flags (unlike GitLab)
- Existing release detection asks `GET /releases/tags/{tag}` first; on a 404 (no release, or a server older than 1.13 without that endpoint) it reads every listing page, 50 per page, with no page cap, so a repository with more than 500 releases still finds the tag's release. The sweep stops with an error when a page repeats the one before it (a server or proxy ignoring the `page` parameter; pages are compared by their release ids when every entry has one, else by their raw text) or when the retry deadline passes:

  ```text
  gitea: could not enumerate releases for tag 'v1.2.3': the listing served the same page twice (page 2 repeats page 1), so the server is not honoring the page parameter
  ```
- A run onto a release that already exists (a re-run, a second crate or a `--crate` run on the same tag) lists its attachments once and uploads only what the release does not hold with the same size. The combined checksums file the release holds is read and merged into this run's, and the merged file is attached last, as on [GitHub](@/docs/publish/github.md#re-uploads-onto-an-existing-release)
- Replacing an attachment (`replace_existing_artifacts`, or the merged checksums file) uploads the new copy as `<name>.anodizer-replace`, deletes the old one and renames the new one, so the release never lacks the file
- Asset upload via multipart POST with the file as the `attachment` form field
- URL segments are percent-encoded for special characters
- Time limits: {{ transfer_limits(api="300 seconds", what="An asset upload") }}
- Release preflight: before the build, `GET /api/v1/repos/{owner}/{repo}` checks that the token can push (a response with no `permissions` passes). A 404, 401 or 403 fails the check whatever headers it carries, because Gitea signals load with a 429 or a 503; a 429, a 5xx or an unreachable server is a warning, or a failure under [`preflight.strict`](@/docs/general/preflight.md). Retries print under the label `gitea repo probe`. A failed check stops the run unless `release.preflight.fail_on_error` is `false`; see [Release preflight](@/docs/publish/github.md#release-preflight)

## Rollback

The run records each Gitea release it creates in `./dist/run-<tag>/report.json`,
under the `github-release` row, so `anodizer tag rollback` deletes it with
`DELETE /api/v1/repos/{owner}/{repo}/releases/tags/{tag}` before it deletes the tag. The token is the one the release took:
the crate's `release.gitea.token`, then another crate's token for the
same repository, then `--token` or `GITEA_TOKEN`, sent in `Authorization: token …`.

Gitea answers 404 as well to a token that cannot see the project, so a 404
counts as already deleted only when the same token lists the releases
(`GET /api/v1/repos/{owner}/{repo}/releases`) and the tag is not among them. A release that could not be
deleted keeps the tag and prints the page to clean it up by hand:

```text
Gitea release delete failed for v1.2.3 on myorg/myapp: the release delete answered HTTP 403: …; manual cleanup required at …
```

## Self-hosted Gitea

```yaml
gitea_urls:
  api: "https://gitea.mycompany.com"
```

`api` is the instance URL — anodizer appends `/api/v1/...` itself. A value
that already ends in `/api/v1` is accepted and trimmed back to the instance
root, so a deployment subpath (`https://example.com/forge/api/v1`) keeps its
subpath. A value with no scheme is refused.

## Full example

```yaml
release:
  gitea:
    owner: myorg
    name: myrepo
  name_template: "{{ ProjectName }} {{ Version }}"
  draft: true
  prerelease: auto
  header:
    from_file: RELEASE_HEADER.md
  mode: replace
  replace_existing_artifacts: true

gitea_urls:
  api: "https://gitea.mycompany.com"
```
