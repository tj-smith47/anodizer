+++
title = "Cloudsmith"
description = "Upload packages to Cloudsmith repositories"
weight = 82
template = "docs.html"
+++

Anodizer can upload deb, rpm, and apk packages to [Cloudsmith](https://cloudsmith.io/) repositories.

## Version form

**Version form:** the normalized version: a tag `v2024.01.15` sends `2024.1.15`, and `v1.2` sends `1.2.0`.

## Classification

| Group | Required (default) | Rollback | Token scope |
|---|---|---|---|
| Assets | false | DELETE `/packages/<org>/<repo>/<slug>/` per uploaded package (404/410 count as already absent when the repository's package list, read with the same key, does not list the file and the key authenticates as the user the upload recorded); with no API key the row is `rollback-failed` with a manual-cleanup checklist and the tags are kept, and a target recorded with no package slug is `left-in-place-by-design` | `CLOUDSMITH_TOKEN package_delete` (the publish token, then `CLOUDSMITH_API_KEY`; see [Authentication](#authentication)) |

See [Release resilience](@/docs/advanced/release-resilience.md) for the full classification table and the Submitter gate semantics.

## The `required:` field

Default: **`false`** — a Cloudsmith upload failure is logged but does not fail the release.

Set `required: true` to make the release exit non-zero if this publisher fails:

```yaml
cloudsmiths:
  - organization: myorg
    repository: myrepo
    required: true
```

See [Publish overview — the `required:` field](@/docs/publish/_index.md) for the full semantics.

## Minimal config

```yaml
cloudsmiths:
  - organization: myorg
    repository: myrepo
```

## Full config reference

```yaml
cloudsmiths:
  - organization: myorg          # required
    repository: releases         # required
    formats:                     # default: [apk, deb, rpm]
      - deb
      - rpm
    distributions:               # per-format distribution tag
      deb: "ubuntu/jammy"
      rpm: "el/8"
      alpine: "alpine/any-version"
    component: main              # deb only
    secret_name: CLOUDSMITH_TOKEN
    republish: true              # allow overwriting existing versions
    keep_versions: 3             # keep 3 newest releases, prune older (opt-in)
    ids: []                      # filter by build IDs
    exclude: []                  # drop packages whose name matches a glob
    skip: false                  # skip this config
```

## Excluding sidecars with `exclude`

`exclude` is a list of globs matched against each artifact's **file name**;
anodizer drops every package whose name matches at least one glob from **this
CloudSmith repository only**. Use it to keep heavy sidecars (checksums,
signatures, SBOMs) off a repository while `.deb` / `.rpm` / `.apk` packages
still upload.

```yaml
cloudsmiths:
  - organization: my-org
    repository: my-repo
    exclude:
      - "*.sha256"
      - "*.sig"
      - "*.cdx.json"
```

`exclude` composes with `ids:` and `formats:` — a package uploads only when it
passes every filter. An empty or unset `exclude` keeps everything. Globs are
validated at config-load; an `exclude` that drops every candidate raises a
warning so a typo'd glob is never a silent empty upload.

## Authentication

| Variable | Description |
|----------|-------------|
| `CLOUDSMITH_TOKEN` | Cloudsmith API key (or custom name via `secret_name`) |
| `CLOUDSMITH_API_KEY` | Optional rollback key, read when the uploading entry's own token is not set |

The rollback reads the API key for a package in this order:

1. the publish token of the entry that uploaded the package (its `secret_name` variable, default `CLOUDSMITH_TOKEN`).
2. `CLOUDSMITH_API_KEY`.
3. the publish token of the first other active entry whose variable is set.

Cloudsmith answers 404 as well to a key that cannot see the package. After
a 404 or 410 the rollback reads the repository's package list with the same
key (`GET /packages/<org>/<repo>/?query=filename:<file>`, 100 entries a page,
read page by page until a short page) and the key's own user
(`GET /user/self/`). The package counts as already absent only when no page
of the list holds the file and the key authenticates as the user the upload
recorded. A listed package fails the row. A different user, a record written
before anodizer recorded the uploader, or a read that fails leaves the row
`rollback-failed` (absence unproven): the tags are kept until the package is
checked by hand and `anodizer tag rollback --force` is run.

## Time limits

{{ transfer_limits(api="60 seconds", what="A file upload") }}

## Common gotchas

- If `distributions` is omitted, packages are uploaded without a distribution tag; some Cloudsmith repo configurations require a valid distribution to index the package.
- The `component` field only affects deb packages. Setting it for rpm or apk has no effect.
- Format detection is by file extension: `.apk` maps to `alpine` (not `apk`) in the config.

## Republish / update behavior

When `republish: true`, anodizer opts into the Cloudsmith API's explicit replace-prior-version path, preventing MD5 conflicts when re-cutting a version. See [Recovery flags: cloudsmith.republish](@/docs/advanced/recovery-flags.md#cloudsmith-republish) for the full mechanism.

## Per-crate versions

{{ crate_scope_vars(what="each `cloudsmiths:` entry's fields (`organization`, `repository`, `distributions`, `component`, `republish`, `skip`, `if`)") }}

An entry runs once per crate that built a package, over that crate's packages only. `core-v1.0.0` and `app-v2.0.0` released together render `component: "{{ .Tag }}"` as `core-v1.0.0` for core's packages and `app-v2.0.0` for app's, and `keep_versions` keeps each crate's own just-published version.

## Retention: `keep_versions` {#retention-keep_versions}

`keep_versions: N` retains only the `N` most-recent **release** versions of each published package, pruning older ones from the repository after a successful upload. It is the durable remedy for storage-capped repositories — notably the Cloudsmith free plan's 500&nbsp;MB limit, which offers no server-side retention policy.

```yaml
cloudsmiths:
  - organization: myorg
    repository: releases
    keep_versions: 3   # keep the 3 newest releases, prune anything older
```

Behavior:

- **Opt-in and destructive.** Leaving `keep_versions` unset (the default) prunes nothing. `keep_versions: 0` is rejected — anodizer never prunes every version.
- **Per package.** After upload, anodizer lists every version of *this* package, ranks the distinct releases by SemVer (newest first), keeps the top `N` — always including the version just published — and deletes every artifact (all formats and architectures) of versions ranked beyond `N`. Other packages sharing the repository are untouched.
- **Format-aware.** The deb/rpm epoch (`1:0.9.1-1`) and apk revision (`0.9.1-r1`) suffixes are normalized to the base SemVer (`0.9.1`), so keeping `2` versions keeps every `.deb`/`.rpm`/`.apk` of the two newest releases.
- **Best-effort, non-fatal.** Pruning runs only after the upload (the real work) has already succeeded, is skipped in dry-run and snapshot mode, and a list/delete failure emits a prominent warning and continues — it never fails the release or rolls anything back.

The per-package summary appears at default verbosity (`pruned M old artifacts … (kept N most-recent: 0.9.1, 0.9.0, …)`); per-artifact `DELETE` detail is shown under `-v`.

## Cloudsmith config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `organization` | string | **required** | Cloudsmith organization name (template) |
| `repository` | string | **required** | Cloudsmith repository name (template) |
| `ids` | list | none | Filter by build IDs |
| `formats` | list | `["apk", "deb", "rpm"]` | Package format filter |
| `distributions` | map | none | Distribution mapping per format (e.g., `deb: "ubuntu/focal"`) |
| `component` | string | none | Debian component name (e.g., `"main"`) |
| `secret_name` | string | `CLOUDSMITH_TOKEN` | Environment variable name for the API key |
| `skip` | string/bool | none | Skip this config |
| `republish` | string/bool | `false` | Allow overwriting existing package versions. See [Recovery flags](@/docs/advanced/recovery-flags.md#cloudsmith-republish). |
| `keep_versions` | integer | none | Retain only the `N` newest releases per package, pruning older ones after upload (opt-in, destructive, best-effort). See [Retention](#retention-keep_versions). |

## Format detection

Packages are matched by file extension:

| Extension | Format |
|-----------|--------|
| `.deb` | `deb` |
| `.rpm` | `rpm` |
| `.apk` | `alpine` |
| other | `raw` |

## Distribution mapping

Map package formats to specific distributions:

```yaml
cloudsmiths:
  - organization: myorg
    repository: myrepo
    distributions:
      deb: "ubuntu/focal"
      rpm: "el/8"
    component: main
```

## Full example

```yaml
cloudsmiths:
  - organization: myorg
    repository: releases
    formats:
      - deb
      - rpm
    distributions:
      deb: "ubuntu/jammy"
    component: main
    republish: true
```
