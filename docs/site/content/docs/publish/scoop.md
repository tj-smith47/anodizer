+++
title = "Scoop"
description = "Generate Scoop manifests for Windows package management"
weight = 4
template = "docs.html"
+++

Anodizer generates Scoop JSON manifests and pushes them to your bucket repository.

## Version form

**Version form:** the tag's version as written: a tag `v2024.01.15` sends `2024.01.15`.

## Classification

| Group | Required (default) | Rollback | Token scope |
|---|---|---|---|
| Manager | false | re-clone bucket, `git revert HEAD --no-edit`, push | `GITHUB_TOKEN contents:write` |

See [Release resilience](@/docs/advanced/release-resilience.md) for the full classification table and the Submitter gate semantics.

## The `required:` field

Default: **`false`** — a Scoop bucket push failure is logged but does not fail the release.

Set `required: true` to make the release exit non-zero if this publisher fails:

```yaml
crates:
  - name: myapp
    publish:
      scoop:
        repository:
          owner: myorg
          name: scoop-bucket
        required: true
```

See [Publish overview — the `required:` field](@/docs/publish/_index.md) for the full semantics.

## Minimal config

```yaml
crates:
  - name: myapp
    publish:
      scoop:
        repository:
          owner: myorg
          name: scoop-bucket
```

## Scoop config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `repository.owner` | string | — | GitHub owner of the bucket repo |
| `repository.name` | string | — | Bucket repository name |
| `repository.pull_request.token` | string | `repository.token`, then `SCOOP_BUCKET_TOKEN`, then the GitHub token chain (see [Authentication](#authentication)) | Token used to open the PR when `repository.pull_request.enabled` is set (templates allowed). Set it when the bucket token cannot open pull requests. |
| `description` | string | Cargo `[package].description` | Manifest description. Derived from `Cargo.toml`; set to override. |
| `directory` | string | `bucket` | Subdirectory in the bucket repo for manifest placement. Scoop resolves manifests only from `bucket/` when that directory exists (repo root otherwise), so `bucket/` is correct for both layouts. Set to `""` to target the repo root. A stale same-named root-level manifest is removed when publishing into a subdirectory. |
| `license` | string | Cargo `[package].license` | License identifier. Derived from `Cargo.toml`; set to override. |
| `checkver` | string | `github` | Version-detection strategy emitted into the manifest. Defaults to `github` (derived from the GitHub repo); override with a homepage regex (e.g. `v([\d.]+)`) when GitHub release detection is not appropriate. |

## Full config reference

```yaml
crates:
  - name: myapp
    publish:
      scoop:
        repository:
          owner: myorg              # required
          name: scoop-bucket        # required
          token: ""                 # default: SCOOP_BUCKET_TOKEN, then the GitHub token chain
          branch: ""                # default: repo default branch (versioned <manifest>-<version> when pull_request.enabled)
          pull_request:
            enabled: false          # optional; true opens a PR in place of a direct push
            token: ""               # token used to open the PR (default: repository.token, then SCOOP_BUCKET_TOKEN, then the GitHub token chain)
        description: "A fast CLI tool"   # optional; derived from Cargo.toml description
        license: MIT                     # optional; derived from Cargo.toml license
        directory: bucket                # optional; default "bucket" ("" targets the repo root)
        checkver: github                 # optional; "github" (default) or a homepage regex
        skip_upload: false          # true | false | "auto" (skip prereleases)
```

## GitHub host

Every request this publisher makes goes to the GitHub host `github_urls` names, so a bucket on GitHub Enterprise Server works with no other setting: the API calls (the pull request search and the pull request) go to `github_urls.api`, and the clone and the push go to `github_urls.download` (else the host `github_urls.api` names). With neither set they go to github.com.

```yaml
github_urls:
  api: https://ghe.example.com/api/v3
  download: https://ghe.example.com
```

## Authentication

{{ token_order(target="the bucket repository", publisher_vars=["SCOOP_BUCKET_TOKEN"]) }}


```yaml
crates:
  - name: myapp
    publish:
      scoop:
        repository:
          owner: myorg
          name: scoop-bucket
          token: "{{ .Env.SCOOP_BUCKET_TOKEN }}"
          pull_request:
            enabled: true
            token: "{{ .Env.SCOOP_PR_TOKEN }}"
```

`repository.pull_request.token` and `repository.token` are rendered before anything is cloned or pushed. On both the push and the pull request chain, a render that is empty or only whitespace, such as an unset `{{ .Env.X }}`, falls through to the next token, and a token is sent with its surrounding whitespace removed. A template that fails to render skips this crate's scoop entry with nothing pushed, and the next crate still publishes. The skip reason names the field and the render error (`pull_request.token does not render: …`), with the template's own text replaced by `<template>` so a token literal in it is never printed.

## Common gotchas

- Only Windows archive artifacts are included in the manifest. Non-Windows targets are ignored.
- The `checkver` and `autoupdate` fields in the generated manifest reference the GitHub releases API, so the bucket can detect new versions automatically via `scoop update`.
- If the bucket repo requires a pull request (e.g., community buckets), use a fork + PR workflow — the direct-push model only works for self-hosted buckets.
- With `pull_request.enabled`, a version whose pull request the bucket already merged counts as published: when no pull request for the version is open, the reconcile searches the bucket for a merged pull request carrying the title anodizer would open, and a match reports the version published, so a re-run opens no second pull request. A pull request closed without being merged does not count.

## Auto-update: `checkver`, `autoupdate`, per-arch `extract_dir`

`ScoopInstaller/Main` (and most community buckets) require a `checkver` +
`autoupdate` pair so the bucket can detect and fetch new releases. Anodizer
derives both automatically — you do not hand-write them:

- **`checkver`** defaults to `github`, pointing the bucket at the GitHub
  releases API for version detection. Override it with a homepage regex only
  when GitHub detection doesn't fit.
- **`autoupdate`** is emitted as a per-architecture block whose `url` is your
  archive `name_template` with the concrete version replaced by scoop's
  `$version` placeholder, plus a `hash` rule wired to the release's
  checksums. A `checkver` is only emitted alongside a usable `autoupdate`
  block — a `checkver` without `autoupdate` is a dead half-manifest, so
  anodizer never emits one alone.
- **`extract_dir`** is set per-architecture only when the archive wraps its
  contents in a top-level directory; both the live `architecture` block and the
  `autoupdate` block carry the matching `extract_dir` (with `$version`
  substituted in the autoupdate copy) so `scoop install` and `scoop update`
  find the binary at the same path.

```json
"checkver": "github",
"autoupdate": {
  "architecture": {
    "64bit": {
      "url": "https://github.com/myorg/myapp/releases/download/v$version/myapp-$version-windows-amd64.zip"
    }
  }
}
```

## Generated manifest

The manifest includes:
- Download URL for the Windows archive
- SHA-256 checksum
- Binary extraction path (and a per-arch `extract_dir` when the archive nests its contents)
- `checkver` and `autoupdate` templates for automatic updates
