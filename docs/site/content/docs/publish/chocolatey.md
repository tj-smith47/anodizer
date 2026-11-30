+++
title = "Chocolatey"
description = "Publish to the Chocolatey Windows package manager"
weight = 5
template = "docs.html"
+++

Anodizer generates Chocolatey `.nuspec` manifests and `chocolateyInstall.ps1` PowerShell scripts, packs them into `.nupkg` files, and pushes them to the [Chocolatey](https://chocolatey.org/) community repository (or a custom source). Chocolatey is the leading package manager for Windows, letting users install your tool with `choco install myapp`.

## Version form

**Version form:** the normalized version: a tag `v2024.01.15` sends `2024.1.15`, and `v1.2` sends `1.2.0`.

This departs from GoReleaser, which writes the tag's version into the
nuspec. Chocolatey CLI 2.0 and later normalize every package version to at
least three parts with no leading zeros (`1.001.2` becomes `1.1.2`; see
[Version Number Normalization](https://docs.chocolatey.org/en-us/choco/features/version-number-normalization/)),
so a nuspec carrying `2024.01.15` is stored and looked up as `2024.1.15`.
anodizer writes and checks that form, and the download URLs inside the
package keep the tag's text.

## Classification

| Group | Required (default) | Rollback | Token scope |
|---|---|---|---|
| Submitter | false | none: the gallery never deletes a pushed version, so the row is `left-in-place-by-design` (withdraw it by hand through the community gallery) | n/a |

See [Release resilience](@/docs/advanced/release-resilience.md) for the full classification table and the Submitter gate semantics.

## The `required:` field

Default: **`false`** — a Chocolatey submission failure is logged but does not fail the release.

Set `required: true` to make the release exit non-zero if this publisher fails:

```yaml
crates:
  - name: myapp
    publish:
      chocolatey:
        repository:
          owner: myorg
          name: myapp
        license: MIT
        required: true
```

> **Warning:** Chocolatey is a _submitter_ publisher — it pushes a `.nupkg` to the
> community moderation queue; that queue resolves hours or days after the release
> completes. The publisher "succeeds" when the queue accepts the package; approval comes later.
> `required: true` fails the release when the push to the queue fails. The
> moderation that follows (queue rejection) happens long after the release exits,
> so no setting can gate the release on it.
>
> With `-v`, anodizer prints this line when it loads a config that sets
> `required: true` on this publisher:
>
> ```
> <location>: publisher 'chocolatey' submits to an external moderation queue; `required: true` fails the release when the submission itself fails, but the eventual moderation outcome happens outside the release run and cannot be gated.
> ```
>
> See [Publish overview — the `required:` field](@/docs/publish/_index.md) for the full submitter-publisher
> semantics.

## Minimal config

```yaml
crates:
  - name: myapp
    publish:
      chocolatey:
        repository:
          owner: myorg
          name: myapp
```

`license` (and `description` / `summary`) derive from the crate's
`Cargo.toml` `[package]`. Chocolatey manifests require a license, so set
`publish.chocolatey.license` only to override the derived value, or if the
crate has no SPDX `license`.

## Full config reference

```yaml
crates:
  - name: myapp
    publish:
      chocolatey:
        name: myapp                         # optional; package name (default: crate name)
        ids: []                             # optional; build ID filter
        repository:
          owner: myorg                      # required
          name: myapp                       # required
        title: "My App"                     # optional; display title (template)
        authors: "My Org"                   # optional
        description: "A CLI tool"           # optional (template)
        summary: "A CLI tool"               # optional (template)
        license: MIT                        # optional; SPDX expression (MIT OR Apache-2.0)
        license_url: ""                     # optional; <licenseUrl> (choco's only license metadata); defaults to derived GitHub LICENSE blob URL
        require_license_acceptance: false   # optional
        project_url: ""                     # optional; defaults to the GitHub repo URL
        project_source_url: ""             # optional; defaults to GitHub repo URL
        icon_url: ""                        # optional; package icon URL
        copyright: ""                       # optional (template)
        docs_url: ""                        # optional
        bug_tracker_url: ""                 # optional; defaults to <repo>/issues
        package_source_url: ""             # optional
        owners: ""                          # optional; Chocolatey gallery owner
        tags: []                            # optional; array or space-separated string
        release_notes: ""                   # optional (template)
        url_template: ""                    # optional; override download URL
        api_key: "{{ Env.CHOCOLATEY_API_KEY }}"  # optional; defaults to env var
        source_repo: "https://push.chocolatey.org/"  # optional
        use: archive                        # optional; archive | msi | nsis
        amd64_variant: v1                   # optional; v1 | v2 | v3 | v4
        republish_in_moderation: false      # optional; re-push in-moderation copies
        dependencies:                       # optional
          - id: dotnet-runtime
            version: "[6.0,)"
        skip: false                         # optional; older spelling: skip_publish
```

## Authentication

Anodizer needs a Chocolatey API key to push packages. You can provide it in two ways:

1. **Environment variable** (recommended for CI): set `CHOCOLATEY_API_KEY`.
2. **Config field**: set `api_key` in the chocolatey config. This field supports template rendering, so you can reference environment variables or other context values.

Anodizer reads `api_key` first; when it is unset or renders blank (such as an unset `{{ Env.X }}`), anodizer reads `CHOCOLATEY_API_KEY`. To obtain an API key, sign in to [chocolatey.org/account](https://community.chocolatey.org/account) and generate one from your account page.

## Time limits

{{ transfer_limits(api="300 seconds", what="The package push") }}

## Common gotchas

- **No Windows artifacts**: when no Windows artifact matches the crate (after `ids`, `amd64_variant` and `use:`), the chocolatey publisher fails with `chocolatey: no windows artifact found for '<crate>'`, because an install script with no download URL and no checksum is rejected by moderation. Include at least one `*-pc-windows-*` target in the build matrix, or remove the chocolatey config for that crate.
- **Rejected versions**: a version rejected by Chocolatey moderation cannot be replaced; the version must be bumped before re-pushing. `republish_in_moderation` does not apply to rejected packages.
- **Moderation queue lag**: the Chocolatey flat API (`/api/v2/Packages`) only returns approved packages. Checking for an in-moderation version requires scraping `community.chocolatey.org/packages/<name>`.
- **Retry**: a transport failure, a `5xx` or a `429` retries the push per the top-level `retry:` block, and a `429` waits the `Retry-After` or `RateLimit-Reset` the feed sent in place of the backoff step (see [Retry](@/docs/general/retry.md)). A 403, 502, 503 or 504 answered with an HTML page (a Cloudflare or IIS edge challenge) is retried too; any other `4xx` fails at once.
- **`skip: true`** (or the older `skip_publish: true`) skips the entire publisher early — no nuspec is generated.

## Republish / update behavior

When `republish_in_moderation: true`, anodizer re-pushes a queued nupkg if the feed reports the version is in moderation. See [Recovery flags: chocolatey.republish_in_moderation](@/docs/advanced/recovery-flags.md#chocolatey-republish-in-moderation) for the full mechanism.

A re-run of a version the feed already approved compares the local nupkg's hash with the feed's, and reports the version diverged when they differ. A nupkg packed on Windows by an anodizer older than the one that writes every entry as unix differs from the one packed now, so a re-run of a version approved that way reports it diverged; bump the version and release again.

## Chocolatey config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `name` | string | crate name | Override the Chocolatey package name |
| `ids` | string[] | none | Build ID filter: only include artifacts whose `id` is in this list |
| `repository.owner` | string | **required** | GitHub owner of the project repository |
| `repository.name` | string | **required** | GitHub repository name |
| `package_source_url` | string | none | URL shown as the package source in the Chocolatey gallery |
| `owners` | string | none | Chocolatey gallery package owner username |
| `title` | string | package name | Display title in the gallery (supports templates) |
| `authors` | string | crate name | Author names shown in the gallery |
| `project_url` | string | the GitHub repo URL | Project homepage URL, written as `<projectUrl>`. The default repository page is on the host `github_urls` names (`github_urls.download`, else the host of `github_urls.api`), so a GitHub Enterprise Server config writes `https://ghe.example.com/<owner>/<name>`; with neither set it is on github.com. It does not read `metadata.homepage`: a re-run of an approved version compares the package's hash with the feed's, so a changed `<projectUrl>` would report that version diverged |
| `url_template` | string | release URL | Custom URL template for download URLs (overrides the release asset URL) |
| `icon_url` | string | none | URL to the package icon image |
| `copyright` | string | none | Copyright notice (supports templates) |
| `description` | string | Cargo `[package].description` | Package description (supports templates). Derived from `Cargo.toml`; falls back to crate name. |
| `license` | string | Cargo `[package].license` | SPDX license expression (e.g. `MIT`, `Apache-2.0`, `MIT OR Apache-2.0`). Not emitted as a nuspec element — Chocolatey CLI does not support the NuGet `<license>` element (CHCU0002: "use `<licenseUrl>` instead") — it gates the `<licenseUrl>` derivation. Derived from `Cargo.toml`; required, so set this if the crate has none. |
| `license_url` | string | derived | Explicit `<licenseUrl>` — Chocolatey's only supported license metadata. When unset, anodizer derives a real GitHub `…/blob/<tag>/LICENSE` URL from `repository` for a single-identifier `license`; with no repository or a compound SPDX expression, no `<licenseUrl>` is emitted (set this explicitly then). anodizer never synthesizes an `opensource.org/licenses/<spdx>` URL — it 404s for compound SPDX and is rejected at moderation. |
| `require_license_acceptance` | bool | `false` | Require users to accept the license before install |
| `project_source_url` | string | repo URL | Source code repository URL; defaults to the derived `repository` URL |
| `docs_url` | string | none | Documentation URL |
| `bug_tracker_url` | string | `<repo>/issues` | Bug tracker URL; defaults to `{repository}/issues` |
| `tags` | string or string[] | package name | Space-separated string or array of tags for the gallery |
| `summary` | string | none | Short summary of the package (supports templates) |
| `release_notes` | string | none | Release notes for this version (supports templates) |
| `dependencies` | object[] | none | Package dependencies (see below) |
| `api_key` | string | `$CHOCOLATEY_API_KEY` | Chocolatey API key the nupkg push sends (supports templates) |
| `source_repo` | string | `https://push.chocolatey.org/` | Push source URL |
| `skip` | bool or string | `false` | Skip this publisher entirely: no nuspec, no nupkg, no push. Accepts a bool or a template string that renders `true` or `1`, in any letter case. `skip_publish:` is accepted as an older spelling. |
| `use` | string | `archive` | Artifact type to package, which also routes the install cmdlet: `archive` → `Install-ChocolateyZipPackage` (unpacked into `tools/`); `msi` → `Install-ChocolateyPackage -FileType 'msi'` with `-SilentArgs '/qn /norestart'` and MSI `-ValidExitCodes @(0, 1641, 3010)`; `nsis` → `Install-ChocolateyPackage -FileType 'exe'` with `-SilentArgs '/S'`. |
| `amd64_variant` | enum | `v1` | amd64 microarchitecture variant filter — exactly one of `v1`, `v2`, `v3`, `v4` (any other value is rejected when the config is parsed) |
| `republish_in_moderation` | bool or string | `false` | Re-push the nupkg when a version is already in the community moderation queue. See [Recovery flags](@/docs/advanced/recovery-flags.md#chocolatey-republish-in-moderation). |

### Dependencies

Each entry in the `dependencies` array has:

| Field | Type | Description |
|-------|------|-------------|
| `id` | string | Chocolatey package ID of the dependency |
| `version` | string | Optional version constraint (e.g., `[1.0.0,)`) |

## nuspec and nupkg generation

When the publish stage runs for Chocolatey, Anodizer:

1. **Finds Windows artifacts** from the build stage, filtering by `ids` and `amd64_variant` if configured. It looks for both 32-bit (i686/i386/x86) and 64-bit artifacts.
2. **Generates a `.nuspec` XML manifest** containing all package metadata (name, version, authors, description, license, tags, dependencies, etc.). All XML special characters are properly escaped.
3. **Generates a `chocolateyInstall.ps1` PowerShell script** placed in a `tools/` directory, with SHA-256 checksums. The install cmdlet is routed by the artifact's installer type (the `use:` selector): an archive is unpacked via `Install-ChocolateyZipPackage`; an msi or nsis exe is run silently via `Install-ChocolateyPackage` (`-FileType 'msi'` / `'exe'` with the matching silent switches, plus MSI's reboot-aware `-ValidExitCodes`). If both 32-bit and 64-bit artifacts are found, a dual-architecture script is generated that passes both URLs; otherwise a single-architecture script is produced.
4. **Packs the `.nupkg`** itself (a zip of the nuspec, the tools directory and the OPC parts), so no `choco` install is needed and any host can build it. Every entry names unix as the system that wrote it, so the nupkg is the same byte for byte whichever host packs it.
5. **Pushes the `.nupkg`** with an HTTP `PUT` to the configured source repository (defaults to `https://push.chocolatey.org/`).

If no Windows artifact is found, the publisher fails at step 3 and nothing is packed or pushed. The [pre-publish validation](@/docs/publish/validation.md) runs the same artifact selection after the build, so on a build of every target a release stops with the same error before any publisher runs.

## `skip` behavior

When `skip: true` (or `skip_publish: true`) is set, Anodizer skips the entire publish function early -- no nuspec is generated, no nupkg is packed, and no push occurs. This is useful when you want to define the Chocolatey config for future use without actually publishing, or when another system handles the push step.

In dry-run mode (`--dry-run`), Anodizer logs what it would do without generating any files or running any commands.

## Full example

```yaml
crates:
  - name: myapp
    publish:
      chocolatey:
        name: myapp
        repository:
          owner: myorg
          name: myapp
        title: "My App"
        authors: "My Org"
        description: "A fast CLI tool for doing things"
        license: MIT
        project_url: "https://github.com/myorg/myapp"
        icon_url: "https://raw.githubusercontent.com/myorg/myapp/main/icon.png"
        copyright: "Copyright 2026 My Org"
        tags:
          - cli
          - tool
          - devops
        summary: "A fast CLI tool"
        docs_url: "https://myorg.github.io/myapp"
        bug_tracker_url: "https://github.com/myorg/myapp/issues"
        project_source_url: "https://github.com/myorg/myapp"
        dependencies:
          - id: dotnet-runtime
            version: "[6.0,)"
        source_repo: "https://push.chocolatey.org/"
        skip: false
```
