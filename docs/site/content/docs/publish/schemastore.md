+++
title = "SchemaStore"
description = "Register and refresh your tool's JSON schemas on SchemaStore at release time"
weight = 13
template = "docs.html"
+++

Anodizer registers and refreshes your tool's JSON schemas on [SchemaStore](https://www.schemastore.org/) at release time, opening a PR against your fork of `SchemaStore/schemastore`. Once merged, editors that consume SchemaStore (VS Code, JetBrains IDEs, Neovim, etc.) automatically offer validation and autocomplete for your tool's config files.

SchemaStore registration is always a PR with CI + human codeowner review — auto-merge is impossible. Anodizer opens (or refreshes) the PR; a SchemaStore maintainer merges it.

## Version form

**Version form:** the tag's version as written: a tag `v2024.01.15` sends `2024.01.15`.

## Classification

| Group | Required (default) | Rollback | Token scope |
|---|---|---|---|
| Manager | false (collapsed across `schemas[]`) | close the PR (already-merged PRs need a manual revert — see [Rollback](#rollback)) | `GITHUB_TOKEN pull_request:write` (fork push + upstream PR) |

See [Release resilience](@/docs/advanced/release-resilience.md) for the full classification table and the Manager rollback semantics.

## The two modes

Field presence selects the mode. Set **exactly one** of `url` or `schema_file` per entry:

| Field | Mode | What ends up in SchemaStore |
|-------|------|--------------------------|
| `url` | **External** | Catalog entry only — points at a URL you host |
| `schema_file` | **Vendor** | Schema file copied to `src/schemas/json/<slug>.json` + catalog entry |

### External mode

anodizer adds or refreshes only the catalog entry in `catalog.json`. The schema file lives at a URL you host (e.g. a GitHub Pages site, release assets). On every subsequent release, zero SchemaStore changes are required — your URL always serves the latest schema.

```yaml
schemastore:
  repository:
    owner: tj-smith47
    name: schemastore
  schemas:
    - name: Anodizer
      file_match: [".anodizer.yaml", ".anodizer.yml"]
      url: "https://tj-smith47.github.io/anodizer/schema.json"
      description: "Anodizer Rust release-automation configuration file"
```

This is anodizer's own dogfood — the entry at `SchemaStore/schemastore#5727` was originally hand-submitted; this publisher keeps it fresh automatically.

### Vendor mode

anodizer copies your schema file into the SchemaStore repository at `src/schemas/json/<slug>.json`, and sets the catalog `url` to `https://www.schemastore.org/<slug>.json`. Each release re-vendors the file in the same PR.

```yaml
schemastore:
  repository:
    owner: tj-smith47
    name: schemastore
  schemas:
    - name: cfgd-config
      slug: cfgd-config
      file_match: ["cfgd.yaml", ".cfgd.yaml"]
      schema_file: "schemas/cfgd-config.schema.json"
      crate: cfgd
      description: "cfgd machine configuration"
```

cfgd uses vendor mode for its config schemas — the driving consumer for this publisher.

## Minimal config

```yaml
schemastore:
  repository:
    owner: myorg
    name: schemastore
  schemas:
    - name: MyTool
      file_match: [".mytool.yaml", ".mytool.yml"]
      url: "https://myorg.github.io/mytool/schema.json"
```

`repository` and `file_match` are required. `url` or `schema_file` is required (exactly one). Everything else derives from project metadata.

## The `required:` field

Default: **`false`** — a SchemaStore PR failure is logged but does not fail the release. `required` is collapsed across all entries: if any entry sets `required: true`, the whole publisher is required.

```yaml
schemastore:
  repository:
    owner: myorg
    name: schemastore
  schemas:
    - name: MyTool
      file_match: [".mytool.yaml"]
      url: "https://myorg.github.io/mytool/schema.json"
      required: true
```

See [Publish overview — the `required:` field](@/docs/publish/_index.md) for the full semantics.

## Block-level defaults and per-entry overrides (the cascade)

`repository`, `commit_author`, `versioned`, `skip`, and `if` set at the block level are defaults for every entry. A per-entry field overrides the block default:

```yaml
schemastore:
  repository:
    owner: myorg
    name: schemastore
  versioned: false                # default for all entries

  schemas:
    - name: MyTool
      file_match: [".mytool.yaml"]
      schema_file: "schemas/mytool.schema.json"
      # inherits versioned: false

    - name: MyTool Legacy
      file_match: [".mytool-v1.yaml"]
      schema_file: "schemas/mytool-v1.schema.json"
      versioned: true             # overrides the block default
```

Resolution order (most-specific wins): **per-entry field → block `schemastore.*` field → derived from project metadata**.

## Config fields reference

### Block-level fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `repository` | object | **required** | Fork of `SchemaStore/schemastore` to push to and open the PR from. Supports `owner`, `name`, `token`, `branch`, `git`, and `pull_request` |
| `commit_author` | object | git config | Commit author `name` and `email` |
| `versioned` | bool | `false` | Default for all entries. Vendor-only. See [`versioned`](#versioned) |
| `skip` | bool or string | `false` | Skip the whole publisher. Accepts bool or Tera template string. Alias: `disable` |
| `if` | string | — | Tera condition; the publisher is skipped when it renders `false`, `0`, `no` or empty, in any letter case. An absent, empty or blank `if:` imposes no gate and always runs; the falsy test applies to what a non-blank gate renders. |
| `schemas` | list | **required** | The schema entries to register or refresh. At least one required |

### Per-entry fields

| Field | Required? | Default | Description |
|-------|-----------|---------|-------------|
| `name` | yes | — | Catalog display name (may be Title Case, e.g. `Anodizer`) |
| `slug` | no | `name` slugified | Vendor filename / url basename. Vendor-only |
| `file_match` | yes | — | Well-known config filenames this schema validates. Cannot be derived |
| `url` | one of `url`/`schema_file` | — | Sets **external** mode. The URL you host the schema at |
| `schema_file` | one of `url`/`schema_file` | — | Sets **vendor** mode. Repo-root-relative path to your schema file |
| `crate` | no | primary crate | Binds version scope to a specific crate (per-crate workspace mode). Vendor/versioned only |
| `description` | no | derived from project metadata | Catalog description. Must not contain the word "schema". See [SchemaStore content rules](#schemastore-content-rules) |
| `versioned` | no | block default | Emit a version-suffixed vendored file + `versions` map. Vendor-only |
| `required` | no | `false` | Collapse across all entries via escalate-to-true: one `required: true` makes the whole publisher required |
| `skip` | no | `false` | Per-entry skip. Bool or Tera template string. Alias: `disable` |
| `if` | no | — | Per-entry Tera condition. An absent, empty or blank `if:` imposes no gate and always runs; the falsy test applies to what a non-blank gate renders. |

## `file_match`

Lists the well-known config filenames the schema validates. Used verbatim in the SchemaStore catalog entry. Folder globs must start with `**/`:

```yaml
schemastore:
  repository:
    owner: myorg
    name: schemastore
  schemas:
    - name: MyTool
      file_match:
        - ".mytool.yaml"
        - ".mytool.yml"
        - "**/modules/*.yaml"    # folder glob — requires **/ prefix
      url: "https://myorg.github.io/mytool/schema.json"
```

`file_match` is always required — there is no default.

## `crate` (workspace per-crate mode)

In a workspace with per-crate independent versions, `crate:` binds a vendored or versioned schema's version to a specific crate's tag; without it, the first crate's tag is used:

```yaml
schemastore:
  repository:
    owner: myorg
    name: schemastore
  schemas:
    - name: myapp-config
      file_match: ["myapp.yaml"]
      schema_file: "crates/myapp/schemas/config.schema.json"
      crate: myapp              # version from myapp's tag

    - name: myplugin-config
      file_match: ["myplugin.yaml"]
      schema_file: "crates/myplugin/schemas/config.schema.json"
      crate: myplugin           # version from myplugin's tag
```

In single-crate and workspace-lockstep modes, `crate:` is optional and defaults to the primary crate.

## `versioned`

Vendor-only. When `true`, anodizer writes a version-suffixed file (`<slug>-<VER>.json`) and merges the new version into the catalog entry's `versions` map — carrying prior versions forward so editors that locked to an older version still resolve:

```yaml
schemastore:
  repository:
    owner: myorg
    name: schemastore
  schemas:
    - name: MyTool
      slug: mytool
      file_match: [".mytool.yaml"]
      schema_file: "schemas/mytool.schema.json"
      versioned: true
```

This writes `src/schemas/json/mytool-1.2.3.json` and adds `"1.2.3"` to the `versions` map in the catalog entry. Prior version keys are preserved — the PR merges into whatever was already in the upstream entry.

## `slug`

Vendor-only. Controls the filename in `src/schemas/json/<slug>.json` and the `url` basename in the catalog (`https://www.schemastore.org/<slug>.json`). Defaults to the `name` slugified (lowercased, spaces replaced with `-`):

```yaml
schemastore:
  repository:
    owner: myorg
    name: schemastore
  schemas:
    - name: My Tool Config      # would slug to "my-tool-config"
      slug: mytool               # override: src/schemas/json/mytool.json
      file_match: [".mytool.yaml"]
      schema_file: "schemas/mytool.schema.json"
```

## SchemaStore content rules

The SchemaStore CI gates enforce these rules — get any wrong and the PR is red. Anodizer validates all of these at preflight before opening the PR:

### `description`

- **Required and non-empty.** Anodizer derives a description from your project/crate metadata if you omit it; set it explicitly to override or when the derived text would violate the rules below.
- **Must not contain the substring `schema`** (case-insensitive). `"cfgd configuration schema file"` is rejected; `"cfgd machine configuration"` is accepted.
- **Must be single-line** (no newlines).
- **Must not start or end with** `, . <space> <tab> -`.

### `$id`

The schema's `$id` field must be an absolute `http(s)://` URL. Relative or urn-form IDs are rejected by SchemaStore CI.

### `$schema` dialect

- **Draft-04, draft-06, draft-07**: accepted unconditionally.
- **Draft 2019-09 or 2020-12**: allowed, but anodizer automatically adds the vendored filename (`<slug>.json`, or `<slug>-<VER>.json` when `versioned`) to the `highSchemaVersion` allowlist in `src/schema-validation.jsonc` in the same PR. SchemaStore CI matches that allowlist on the file's basename, so the entry is the filename; the catalog display name is not used. This keeps your schema as-authored; the allowlist entry satisfies SchemaStore CI.

### `format` values

SchemaStore's validator rejects a schema that uses a `format` its ajv does not register (`unknown format "uint32" ignored in schema`). Anodizer reads the vendored schema for every `format` value outside ajv-formats and `@hyperupcall/ajv-formats-draft2019`, and writes them as an `unknownFormat` list in the file's `options` block in `src/schema-validation.jsonc` — keyed on the vendored filename, in the same PR:

```jsonc
"options": {
  "cfgd-config-0.10.0.json": {
    "unknownFormat": ["uint32"]
  }
}
```

For a `versioned` entry, every other option in the previous version's block (`unknownKeywords`, `strict`, …) carries forward to the new filename's block, and an `externalSchema` reference to an older file of the same schema family is re-pointed at the version being published. The previous version's block is left in place, because its vendored file stays in the repo. A schema whose formats are all known gets no `options` block at all.

> A failed `$schema` check on one entry fails the **entire PR**, including any good entries. Anodizer catches dialect mismatches at preflight so the PR is clean.

## GitHub host

`SchemaStore/schemastore` lives on github.com, so this publisher sends every request (the fork, the branch, the commit and the pull request) to github.com, and reads the current catalog from raw.githubusercontent.com, whatever `github_urls` names. A `github_urls` that points the release at GitHub Enterprise Server leaves this publisher on github.com, and its token must be a github.com token.

## Authentication

{{ token_order(target="your fork", publisher_vars=["SCHEMASTORE_TOKEN"]) }}

Set `pull_request.token` when the fork token cannot open pull requests against `SchemaStore/schemastore`.

```yaml
schemastore:
  repository:
    owner: myorg
    name: schemastore
    token: "{{ .Env.SCHEMASTORE_FORK_TOKEN }}"
    pull_request:
      enabled: true
      token: "{{ .Env.SCHEMASTORE_PR_TOKEN }}"
```

Both tokens are rendered before the fork is cloned. On both the push and the pull request chain, a render that is empty or only whitespace falls through to the next token, and a token is sent with its surrounding whitespace removed. A template that fails to render fails the publisher before anything is cloned or pushed, with an error naming the field and the render error and the template's own text replaced by `<template>` (`pull_request.token does not render: …`).

The token needs push access to your fork (`contents:write`) and permission to open a pull request against the upstream `SchemaStore/schemastore` (`pull_request:write`).

See the anodizer-action docs for how to wire the fork token in GitHub Actions alongside other publisher tokens.

## `skip` and `if`

Both accept a bool or a Tera template string, but they combine differently:

- **`skip`** (alias `disable`) is **OR-combined**: a schema is skipped if *either* the block-level `skip` or the entry-level `skip` is truthy.
- **`if`** follows the normal **cascade**: a per-entry `if` condition overrides the block-level `if` entirely (it does not AND/OR with it). When only the block sets `if`, every entry inherits it; an entry that sets its own `if` uses only its own condition.

```yaml
schemastore:
  if: "{{ not IsSnapshot }}"        # skip the whole publisher on snapshots
  schemas:
    - name: MyTool
      file_match: [".mytool.yaml"]
      url: "https://myorg.github.io/mytool/schema.json"
      skip: "{{ if Prerelease }}true{{ end }}"   # also skip this entry on pre-releases
```

## Idempotency

Before opening a PR, anodizer checks whether the upstream `SchemaStore/schemastore:master` already has an identical entry (same `name`, same `url`, same vendored file bytes for vendor mode). If nothing changed, no PR is opened. This is the expected result when anodizer runs against its own config — the entry for `#5727` is already present and unchanged.

anodizer also guards against duplicate submissions of the same version: before pushing, it queries upstream for an open PR from the fork's `schemastore-v<version>` branch. If one is found, anodizer logs that the work is in-flight and skips the push, leaving the open PR untouched. Re-running a release whose SchemaStore PR is still open is therefore a no-op — anodizer never force-updates an open PR within the same version (unlike krew/homebrew/winget, schemastore exposes no `update_existing_pr`). A new version opens a fresh `schemastore-v<version>` branch and PR.

## Rollback

`anodizer tag rollback` closes the SchemaStore PR anodizer opened (`PATCH state=closed`), also when the schemastore row succeeded. A PR already closed counts as closed. If the PR was merged within the release window, closing cannot undo it: the row is `left-in-place-by-design`, recorded with the merged PR's URL, and a follow-up revert PR is required — anodizer logs a recommendation to open one manually (it does not open the revert PR for you).

## Dry-run

`anodizer release --dry-run` renders the planned catalog diff (new or updated entries, any vendor files, `highSchemaVersion` additions, `options` blocks) and logs the intended PR without cloning, committing, or pushing:

The dry-run path does not fetch the upstream catalog, so each line reports the
planned mode and URL (the verb is `register/refresh`, since no add/refresh
verdict is computed without the catalog):

```
$ anodizer release --dry-run
schemastore: would register/refresh `Anodizer` (external) → url https://tj-smith47.github.io/anodizer/schema.json
schemastore: would register/refresh `cfgd-config` (vendor) → url https://www.schemastore.org/cfgd-config.json, vendor file src/schemas/json/cfgd-config.json
schemastore: would register/refresh `cfgd-module` (vendor, versioned) → url https://www.schemastore.org/cfgd-module-1.2.3.json, vendor file src/schemas/json/cfgd-module-1.2.3.json
schemastore: (dry-run) planned 3 schemastore registrations; no PR opened
```

## Full end-to-end example

```yaml
schemastore:
  repository:
    owner: tj-smith47              # your SchemaStore fork
    name: schemastore
    pull_request:
      enabled: true
      token: ""                      # token used to open the PR (default: repository.token, then SCHEMASTORE_TOKEN, then the GitHub token chain)
      base:
        owner: SchemaStore
        name: schemastore
        branch: master
  commit_author:
    name: TJ Smith
    email: tj@jarvispro.io

  schemas:
    # EXTERNAL — anodizer's own .anodizer.yaml schema (#5727)
    - name: Anodizer
      file_match: [".anodizer.yaml", ".anodizer.yml"]
      url: "https://tj-smith47.github.io/anodizer/schema.json"
      description: "Anodizer Rust release-automation configuration file"

    # VENDOR — cfgd main config (draft-07)
    - name: cfgd-config
      slug: cfgd-config
      file_match: ["cfgd.yaml", ".cfgd.yaml"]
      schema_file: "schemas/cfgd-config.schema.json"
      crate: cfgd
      description: "cfgd machine configuration"

    # VENDOR — cfgd module (draft-2020-12: highSchemaVersion entry added automatically)
    - name: cfgd-module
      slug: cfgd-module
      file_match: ["**/modules/*.yaml"]
      schema_file: "schemas/cfgd-module.schema.json"
      crate: cfgd
      description: "cfgd module configuration"
      versioned: true
```

In this config:
- The **Anodizer** entry is external — SchemaStore gets only the catalog entry; no file changes on version bumps.
- The **cfgd-config** entry is vendored — the schema file is copied to `src/schemas/json/cfgd-config.json` on each release.
- The **cfgd-module** entry is vendored + versioned — emits `cfgd-module-<VER>.json` and merges the version into `versions`. Because it is draft-2020-12, anodizer automatically adds the vendored filename (`cfgd-module-<VER>.json`) to the `highSchemaVersion` allowlist in the same PR — SchemaStore CI matches that allowlist on the file's basename. If the schema uses a `format` SchemaStore's ajv does not know, its `options` block is written under the same filename.
- `repository` and `commit_author` are block-level defaults shared across all three entries; one PR carries all three changes.
