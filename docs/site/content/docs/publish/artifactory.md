+++
title = "Artifactory"
description = "Upload artifacts to JFrog Artifactory"
weight = 80
template = "docs.html"
+++

Anodizer can upload release artifacts to JFrog Artifactory repositories.

## Version form

**Version form:** the tag's version as written: a tag `v2024.01.15` sends `2024.01.15`.

## Classification

| Group | Required (default) | Rollback | Token scope |
|---|---|---|---|
| Assets | false | parallel HTTP DELETE per uploaded URL (a 404/410 counts as already absent only for an anonymous upload deleted anonymously, or for a basic-auth upload whose DELETE authenticates as the user the record names and also sends every `custom_headers` name the upload sent and the same client certificate. An upload that authenticated by a custom header (an `Authorization` bearer header included) or a client certificate alone records no user a 404 can be checked against, so its DELETE sends the same headers and certificate and a 404 leaves the row `rollback-failed` (absence unproven), as does any other mismatch) | `ARTIFACTORY_{NAME}_SECRET` delete |

See [Release resilience](@/docs/advanced/release-resilience.md) for the full classification table and the Submitter gate semantics.

## The `required:` field

Default: **`false`** — an Artifactory upload failure is logged but does not fail the release.

Set `required: true` to make the release exit non-zero if this publisher fails:

```yaml
artifactories:
  - name: production
    target: "https://artifactory.example.com/repo/path/"
    required: true
```

See [Publish overview — the `required:` field](@/docs/publish/_index.md) for the full semantics.

## Minimal config

```yaml
artifactories:
  - name: production
    target: "https://artifactory.example.com/repo/path/"
```

## Artifactory config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `name` | string | **required** | Identifier used for env var lookup |
| `target` | string | **required** | Upload URL (template, artifact-specific vars available) |
| `mode` | string | `archive` | Artifact selection: `"archive"` or `"binary"` |
| `username` | string | env fallback | HTTP basic auth username |
| `password` | string | env fallback | HTTP basic auth password |
| `ids` | list | none | Filter by build IDs |
| `exts` | list | none | Filter by file extensions |
| `method` | string | `PUT` | HTTP method (`PUT` or `POST`) |
| `checksum_header` | string | `X-Checksum-SHA256` | Header name for SHA-256 checksum |
| `custom_headers` | map | none | Extra HTTP headers (template-rendered) |
| `checksum` | bool | `false` | Include checksum files |
| `signature` | bool | `false` | Include signature files |
| `meta` | bool | `false` | Include `metadata.json` (never `dist/artifacts.json`) |
| `custom_artifact_name` | bool | `false` | Use artifact name as-is (don't append to target URL) |
| `extra_files` | list | none | Additional files to upload |
| `extra_files_only` | bool | `false` | Only upload extra files, skip artifacts |
| `client_x509_cert` | string | none | Path to client TLS certificate |
| `client_x509_key` | string | none | Path to client TLS private key |
| `trusted_certificates` | string | none | Path to CA certificate bundle |
| `skip` | string/bool | none | Skip this config |

## Full config reference

```yaml
artifactories:
  - name: production          # required; sets ARTIFACTORY_{NAME}_SECRET env lookup
    target: "https://artifactory.example.com/repo/{{ Version }}/{{ ArtifactName }}"
    mode: archive             # archive | binary
    method: PUT               # PUT | POST
    username: ""              # falls back to ARTIFACTORY_{NAME}_USERNAME
    password: ""              # falls back to ARTIFACTORY_{NAME}_SECRET
    ids: []
    exclude: []               # drop artifacts whose name matches a glob
    exts: []
    checksum_header: "X-Checksum-SHA256"
    custom_headers: {}        # template-rendered
    checksum: false
    signature: false
    meta: false
    custom_artifact_name: false
    extra_files: []
    extra_files_only: false
    client_x509_cert: ""
    client_x509_key: ""
    trusted_certificates: ""
    skip: false
```

## Excluding sidecars with `exclude`

`exclude` is a list of globs matched against each artifact's **file name**;
anodizer drops every artifact whose name matches at least one glob from **this
Artifactory target only**. Use it to keep heavy sidecars (checksums,
signatures, SBOMs) out of a given repository while archives still upload.

```yaml
artifactories:
  - target: "https://artifactory.example.com/repo/{{ Version }}/{{ ArtifactName }}"
    exclude:
      - "*.sha256"
      - "*.sig"
      - "*.cdx.json"
```

`exclude` composes with `ids:` and `exts:` — an artifact uploads only when it
passes every filter. An empty or unset `exclude` keeps everything. Globs are
validated at config-load; a malformed pattern is rejected with a clear error,
and an `exclude` that drops every candidate raises a warning so a typo'd glob
is never a silent empty upload.

## Authentication

Credentials are resolved in this order:

| Variable | Fallback |
|----------|----------|
| Username | config value, then `ARTIFACTORY_{NAME}_USERNAME` |
| Password | config value, then `ARTIFACTORY_{NAME}_SECRET` |

Where `{NAME}` is the `name` field uppercased, with each `-` turned into `_` (`prod-eu` reads `ARTIFACTORY_PROD_EU_SECRET`). Each value is trimmed, and a config value that renders blank falls through to the env var. A `username` or `password` template that does not render is an error, so its text is never sent as a credential.

## Time limits

{{ transfer_limits(api="300 seconds", what="An artifact upload") }}

## Common gotchas

- **`PUT` vs `POST`**: the default method is `PUT`. Some Artifactory configurations require `POST` for initial upload and reject `PUT` with a 405. Set `method: POST` if uploads fail with a 405.
- **Credential resolution order**: username and password are tried in config value → env var order (see Authentication above). An empty config value falls through to the env var.
- **`custom_artifact_name: true`**: uses the artifact filename as-is instead of appending it to the `target` URL. Use this when `target` already includes the full artifact path.

## Target URL templating

The `target` URL and `custom_headers` values support artifact-specific template variables:

| Variable | Description |
|----------|-------------|
| `{{ ArtifactName }}` | Artifact filename |
| `{{ ArtifactExt }}` | File extension |
| `{{ Os }}` | Target OS |
| `{{ Arch }}` | Target architecture |
| `{{ Target }}` | Rust target triple |
| `{{ Abi }}` | ABI component of the triple (`gnu`, `musl`, `msvc`; empty when the triple names none), e.g. `target: "https://uploads.example.com/{{ Os }}-{{ Arch }}-{{ Abi }}/"` |
| `{{ targetVariant . }}` | The [target variant](@/docs/general/templates.md#target-variant) of the artifact being uploaded: its micro-architecture level when that is not the baseline, then its ABI (`_gnu`, `_musl`, `v3_gnu`), e.g. `target: "https://uploads.example.com/{{ Os }}_{{ Arch }}{{ targetVariant . }}/"` uploads a v3 gnu build under `linux_amd64v3_gnu/`. It renders the same in `custom_headers` values |

{{ crate_scope_vars(what="each artifact's `target` URL and `custom_headers` values") }}

An entry is one config over every crate's artifacts, so each artifact renders under its own crate's tag: `core-v1.0.0` and `app-v2.0.0` released together upload under their own paths, and the dry-run summary line renders in the scope of the crate whose artifacts the entry matched, one line per crate when it matched several separately tagged crates.

A target that reads an environment or custom variable (`{{ .Env.TOKEN }}`) is printed and recorded in the run report as written, with the blocks that read no variable rendered, so neither a log line nor `./dist/run-<tag>/report.json` holds the value:

```text
     Warning DELETE https://uploads.example.com/{{ .Env.TOKEN }}/1.0.0/app.tar.gz?key=<redacted> returned HTTP 500 Internal Server Error (manual cleanup may be required)
```

`anodizer tag rollback` renders the recorded target again, so the variable must be set for the rollback too. When it is unset or blank, that URL is not sent; the rollback names it and counts it as a failure, and `tag rollback` keeps the tags until a run with the variable set deletes it ([A rollback that leaves work in place](@/docs/advanced/release-resilience.md#a-rollback-that-leaves-work-in-place)):

```text
     Warning artifactory rollback could not delete https://uploads.example.com/{{ .Env.TOKEN }}/1.0.0/app.tar.gz?key=<redacted>: render the recorded URL https://uploads.example.com/{{ .Env.TOKEN }}/1.0.0/app.tar.gz?key=<redacted>: TOKEN not set in this run (manual cleanup may be required)
```

## Full example

```yaml
artifactories:
  - name: production
    target: "https://artifactory.example.com/myapp/{{ Version }}/{{ ArtifactName }}"
    mode: archive
    custom_headers:
      X-Build-Number: "{{ Env.BUILD_NUMBER }}"
    checksum: true
    signature: true
```
