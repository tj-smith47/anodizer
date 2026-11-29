+++
title = "Winget"
description = "Publish to the Windows Package Manager (winget)"
weight = 6
template = "docs.html"
+++

Anodizer generates [WinGet](https://learn.microsoft.com/en-us/windows/package-manager/) YAML manifests and submits pull requests to the winget-pkgs community repository (or your own fork) via the GitHub API. WinGet is the official Windows Package Manager, allowing users to install your tool with `winget install Publisher.AppName`.

## Version form

**Version form:** the tag's version as written: a tag `v2024.01.15` sends `2024.01.15`.

## Classification

| Group | Required (default) | Rollback | Token scope |
|---|---|---|---|
| Submitter | false | close the open PR against `microsoft/winget-pkgs`; a PR already closed counts as closed, a merged one is `left-in-place-by-design` | `GITHUB_TOKEN pull_request:write` |

See [Release resilience](@/docs/advanced/release-resilience.md) for the full classification table and the Submitter gate semantics.

## The `required:` field

Default: **`false`** — a winget PR submission failure is logged but does not fail the release.

Set `required: true` to make the release exit non-zero if this publisher fails:

```yaml
crates:
  - name: myapp
    publish:
      winget:
        package_identifier: "MyOrg.MyApp"
        publisher: "My Organization"
        license: MIT
        required: true
```

> **Warning:** Winget is a _submitter_ publisher — it opens a pull request against
> `microsoft/winget-pkgs`; that PR goes through automated validation (SubmitPipelineBot)
> that takes hours to days. The publisher "succeeds" when the PR is opened; the merge
> comes later.
>
> `required: true` fails the release when opening the pull request fails. The
> review that follows (PR rejection) happens long after the release exits, so no
> setting can gate the release on it.
>
> With `-v`, anodizer prints this line when it loads a config that sets
> `required: true` on this publisher:
>
> ```
> <location>: publisher 'winget' submits to an external moderation queue; `required: true` fails the release when the submission itself fails, but the eventual moderation outcome happens outside the release run and cannot be gated.
> ```
>
> See [Publish overview — the `required:` field](@/docs/publish/_index.md) for the full submitter-publisher
> semantics.

## Minimal config

```yaml
crates:
  - name: myapp
    publish:
      winget:
        repository:
          owner: myorg
          name: winget-pkgs
        publisher: "My Organization"
        package_identifier: "MyOrg.MyApp"
```

`license` is omitted here — it derives from the crate's `Cargo.toml`
`[package].license`. Set `publish.winget.license` only to override it (or if
the crate has no SPDX `license`, since winget manifests require one).

## Publishing process

1. Anodizer collects your Windows `.zip` archive artifacts (or portable binary artifacts).
2. It generates three YAML manifest files following the WinGet 1.12.0 schema.
3. The manifests are committed to a branch in your fork of the winget-pkgs repository.
4. A pull request is submitted against `microsoft/winget-pkgs` (or a custom upstream).

## Package identifier format

The `package_identifier` must follow the WinGet convention: 2 to 8 dot-separated segments, where each segment contains no whitespace or special characters (`\ / : * ? " < > |`).

Examples of valid identifiers:
- `MyOrg.MyApp`
- `Publisher.Category.AppName`

If `package_identifier` is not set, Anodizer auto-generates it as `Publisher.Name` (with spaces stripped from the publisher name).

`package_identifier` is template-rendered like every sibling field, and the rendered value is what the identifier check, the manifests, the manifest filenames and the publish branch all use — so `package_identifier: "{{ .Env.WINGET_OWNER }}.mytool"` resolves before anything validates or publishes it.

## WinGet config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `name` | string | crate name | Override the package name |
| `package_name` | string | same as `name` | Display name shown in WinGet gallery |
| `package_identifier` | string | `Publisher.Name` | WinGet package identifier (e.g. `Publisher.AppName`); template-rendered |
| `publisher` | string | repo owner | Publisher name (required) |
| `publisher_url` | string | none | Publisher homepage URL |
| `publisher_support_url` | string | none | Publisher support URL |
| `privacy_url` | string | none | Privacy policy URL |
| `author` | string | none | Author name |
| `copyright` | string | none | Copyright notice |
| `copyright_url` | string | none | Copyright URL |
| `license` | string | Cargo `[package].license` | SPDX license identifier (e.g. `MIT`). Derived from `Cargo.toml`; winget manifests require a license, so set this if the crate has none. |
| `license_url` | string | none | License URL |
| `short_description` | string | `description` | Short description (max 256 chars). Falls back to the (Cargo-derived) description. |
| `description` | string | Cargo `[package].description` | Full package description. Derived from `Cargo.toml`; set to override. |
| `homepage` | string | Cargo `[package].homepage` | Project homepage URL. Derived from `Cargo.toml`; set to override. |
| `default_locale` | string | `en-US` | Manifest locale: stamped into the version manifest (`DefaultLocale`), installer manifest (`InstallerLocale`), locale manifest (`PackageLocale`), and the `.locale.<locale>.yaml` file name. Templates allowed. |
| `url_template` | string | release URL | Custom download URL template |
| `ids` | list of strings | all | Build IDs filter: only include matching artifacts |
| `skip_upload` | bool or string | `false` | Skip publishing: `true` or `1` always skips, `auto` skips for prereleases, `false`, `0` or empty publishes; a template is rendered and read the same way, in any letter case (see [bool-or-template values](@/docs/general/templates.md#bool-or-template-values)); a template that does not render fails the publisher, on a strict run and a non-strict one alike |
| `commit_msg_template` | string | `New version: {{ PackageIdentifier }} {{ Version }}` | Custom commit message template |
| `path` | string | auto-generated | Custom manifest path inside the repo |
| `release_notes` | string | none | Release notes for this version |
| `release_notes_url` | string | none | URL to full release notes |
| `installation_notes` | string | none | Post-install notes shown to the user |
| `documentations` | list of objects | none | Documentation links shown in the WinGet gallery — each entry is `{ label, url }`. See [Documentation links](#documentation-links). |
| `additional_locales` | list of objects | none | Extra locale manifests published beside the default one, each a `{ locale, ...translated fields }` entry. See [Additional locales](#additional-locales). |
| `moniker` | string | binary name | Short invoke alias written as `Moniker` in the locale manifest, e.g. `winget install --id <id>` users can later run `winget show <moniker>`. Auto-derives from the binary name; set to override. |
| `upgrade_behavior` | string | `install` | Installer upgrade behavior written to the installer manifest: `install` (overlay the new version), `uninstallPrevious`, or `deny`. Portable-zip tools want `install`. |
| `silent_switch` | string | none | Silent-install switch string for `msi`/`exe` installers (e.g. `/S`, `/quiet`). Only meaningful when `use: msi`/`use: nsis`; portable-zip packages need no switch. |
| `tags` | list of strings | none | Tags for package discovery (lowercased, spaces replaced with hyphens) |
| `dependencies` | list of objects | none | Package dependencies (see below) |
| `product_code` | string | none | Product code for Add/Remove Programs |
| `use` | string | `archive` | Artifact type: `archive`, `msi`, or `nsis` |
| `amd64_variant` | enum | `v1` | amd64 microarchitecture variant filter — exactly one of `v1`, `v2`, `v3`, `v4` (any other value is rejected when the config is parsed) |
| `update_existing_pr` | bool or string | `false` | Force-push to an existing open PR branch. When `false`, an existing PR is skipped. See [Existing PR behavior](#existing-pr-behavior) and [Recovery flags](@/docs/advanced/recovery-flags.md#update-existing-pr-winget-krew-homebrew-cask). |

## Repository config

You can configure the target repository with either the legacy `manifests_repo` or the unified `repository` field. The `repository` field supports additional options like branch control, SSH access, and pull request settings.

### Legacy: `manifests_repo`

| Field | Type | Description |
|-------|------|-------------|
| `manifests_repo.owner` | string | GitHub owner of your winget-pkgs fork |
| `manifests_repo.name` | string | Repository name of your fork |

### Unified: `repository`

| Field | Type | Description |
|-------|------|-------------|
| `repository.owner` | string | Repository owner |
| `repository.name` | string | Repository name |
| `repository.token` | string | Push token (templated); default: `WINGET_PKGS_TOKEN`, then the GitHub token chain (see [Authentication](#authentication)) |
| `repository.branch` | string | Branch to push to (default: auto-generated as `PackageIdentifier-Version`) |
| `repository.git.url` | string | Git URL for SSH-based publishing |
| `repository.git.ssh_command` | string | Custom SSH command |
| `repository.git.private_key` | string | SSH private key content (PEM / OpenSSH text, templated, such as `"{{ .Env.WINGET_SSH_KEY }}"`), written to a temporary file with mode 0600; `git.ssh_command` takes precedence when both are set |
| `repository.pull_request.enabled` | bool | Enable PR creation |
| `repository.pull_request.draft` | bool | Create PR as draft |
| `repository.pull_request.body` | string | Body text for the PR |
| `repository.pull_request.token` | string | Token used to open the PR (templates allowed); falls back to `repository.token`, then `WINGET_PKGS_TOKEN`, then the GitHub token chain (see [Authentication](#authentication)). Set it when the fork token cannot open PRs against `microsoft/winget-pkgs`. |
| `repository.pull_request.base.owner` | string | Upstream repo owner to PR against |
| `repository.pull_request.base.name` | string | Upstream repo name to PR against |
| `repository.pull_request.base.branch` | string | Upstream base branch to target |

## Full config reference

```yaml
crates:
  - name: myapp
    publish:
      winget:
        name: ""                           # override package name
        package_name: ""                   # display name in gallery
        package_identifier: "Org.App"     # required; 2–8 dot-separated segments
        publisher: "My Org"               # required
        publisher_url: ""
        publisher_support_url: ""
        privacy_url: ""
        author: ""
        copyright: ""
        copyright_url: ""
        license: MIT                       # SPDX; derived from Cargo.toml license if omitted
        license_url: ""
        short_description: ""             # max 256 chars; derived from Cargo.toml description if omitted
        description: ""                   # derived from Cargo.toml description if omitted
        default_locale: en-US             # manifest locale (also names the .locale.<locale>.yaml file)
        homepage: ""                      # derived from Cargo.toml homepage if omitted
        url_template: ""
        ids: []
        skip_upload: false               # bool | "auto" | template
        commit_msg_template: ""
        path: ""                         # custom manifest path in repo
        release_notes: ""
        release_notes_url: ""
        installation_notes: ""
        documentations:                  # gallery links: { label, url } pairs
          - label: "Documentation"
            url: "https://example.com/docs"
        additional_locales:              # one .locale.<locale>.yaml per entry; unset fields inherit the default locale
          - locale: "pt-BR"
            short_description: "Descrição curta"
        moniker: ""                      # short alias; derives from binary name
        upgrade_behavior: install        # install | uninstallPrevious | deny
        silent_switch: ""                # msi/exe installers only (InstallerSwitches.Silent)
        tags: []
        dependencies: []
        product_code: ""
        use: archive                     # archive | msi | nsis
        amd64_variant: v1                # v1 | v2 | v3 | v4
        update_existing_pr: false
        repository:
          owner: myorg
          name: winget-pkgs
          token: ""                      # default: WINGET_PKGS_TOKEN, then the GitHub token chain
          branch: ""
          pull_request:
            enabled: true
            token: ""                    # token used to open the PR (default: repository.token, then WINGET_PKGS_TOKEN, then the GitHub token chain)
            base:
              owner: microsoft
              name: winget-pkgs
              branch: master
        commit_author:
          name: ""
          email: ""
```

## GitHub host

`microsoft/winget-pkgs` lives on github.com, so this publisher sends every request (the fork, the branch, the commit and the pull request) to github.com whatever `github_urls` names. A `github_urls` that points the release at GitHub Enterprise Server leaves this publisher on github.com, and its token must be a github.com token.

## Authentication

{{ token_order(target="your winget-pkgs fork", publisher_vars=["WINGET_PKGS_TOKEN"]) }}

Both the `gh` and the REST API transports use this order. The pull request needs `pull_request:write` on `microsoft/winget-pkgs`.

```yaml
crates:
  - name: myapp
    publish:
      winget:
        repository:
          owner: myorg
          name: winget-pkgs
          token: "{{ .Env.WINGET_PKGS_TOKEN }}"
          pull_request:
            enabled: true
            token: "{{ .Env.PR_TOKEN }}"
```

`repository.pull_request.token` and `repository.token` are rendered before anything is cloned or pushed. On both the push and the pull request chain, a render that is empty or only whitespace, such as an unset `{{ .Env.X }}`, falls through to the next token, and a token is sent with its surrounding whitespace removed. A template that fails to render skips this crate's winget entry with nothing pushed, and the next crate still publishes. The skip reason names the field and the render error (`pull_request.token does not render: …`), with the template's own text replaced by `<template>` so a token literal in it is never printed.

## Common gotchas

- **Non-zip archives**: WinGet only accepts `.zip` format for archive installers. `.tar.gz`, `.7z`, and other formats are rejected with a clear error.
- **Mixed artifact types**: cannot mix zip archives and portable binaries in the same manifest. Anodizer errors if both types are detected.
- **Validation pipeline lag**: WinGet PR validation runs in the `microsoft/winget-pkgs` CI pipeline, which can take hours to complete. `anodizer tag rollback` closes the PR while it is open, whatever stage validation is at, also when the winget row succeeded; once the PR is merged the manifest is in the index, and the row is `left-in-place-by-design`, recorded with the merged PR's URL. A succeeded winget row is a Submitter that accepted the version, so the rollback refuses it without `--force`; with `--force` it closes the open PR.
- **Duplicate PRs**: if a prior run pushed a PR for the same tag, use `update_existing_pr: true` to force-push the updated manifests, so no second PR is opened.

## Commit author

| Field | Type | Description |
|-------|------|-------------|
| `commit_author.name` | string | Git commit author name |
| `commit_author.email` | string | Git commit author email |

## Dependencies

Each entry in the `dependencies` list has:

| Field | Type | Description |
|-------|------|-------------|
| `package_identifier` | string | WinGet package identifier of the dependency |
| `minimum_version` | string | Minimum required version (optional) |
| `architectures` | list of strings | Architecture scope (optional). When set, attaches the dependency **only** to installers whose architecture matches; values: `x64`, `arm64`, `x86`. Unset or empty = applies to every installer. |

A package built for several Windows architectures produces one installer entry
per architecture inside the installer manifest. By default a dependency is
manifest-wide: it reaches *every* installer entry. `architectures` scopes a
dependency to specific installers so an architecture-specific runtime only
attaches where it belongs.

The scope match is exact and case-sensitive against each installer's WinGet
architecture (`x64`/`arm64`/`x86`). A value outside that set matches no
installer, so config validation rejects it up front; the dependency is never silently
dropped from the generated manifest.

### Per-architecture runtime dependencies

The canonical case is the Microsoft Visual C++ redistributable, which ships as
separate `x64` and `arm64` packages. An MSVC/Rust binary that publishes both an
x64 and a native arm64 installer must scope each redistributable to its own
architecture:

```yaml
crates:
  - name: myapp
    publish:
      winget:
        dependencies:
          - package_identifier: "Microsoft.VCRedist.2015+.x64"
            architectures: ["x64"]
          - package_identifier: "Microsoft.VCRedist.2015+.arm64"
            architectures: ["arm64"]
          # Unscoped — attaches to every installer:
          - package_identifier: "Acme.CommonRuntime"
```

Without the `architectures:` scopes, the x64 redistributable would also be
declared as a dependency of the **arm64** installer (and vice versa), which is
wrong: an Apple-Silicon-class Arm device cannot satisfy a dependency on the x64
redistributable, and WinGet validation rejects (or, post-install, fails to
resolve) the cross-architecture dependency.

The per-installer `Dependencies` block is emitted into the installer manifest
(`PackageId.installer.yaml`). With the scoping above, each installer entry
declares only the dependencies that match its architecture:

```yaml
# not an anodizer config
Installers:
- Architecture: x64
  InstallerUrl: https://.../myapp-x64.zip
  InstallerSha256: ...
  Dependencies:
    PackageDependencies:
    - PackageIdentifier: Microsoft.VCRedist.2015+.x64
    - PackageIdentifier: Acme.CommonRuntime
- Architecture: arm64
  InstallerUrl: https://.../myapp-arm64.zip
  InstallerSha256: ...
  Dependencies:
    PackageDependencies:
    - PackageIdentifier: Microsoft.VCRedist.2015+.arm64
    - PackageIdentifier: Acme.CommonRuntime
```

When no dependency matches a given installer's architecture, the
`Dependencies` key is omitted from that installer entry entirely.

## Documentation links

`documentations` adds a `Documentations` block to the locale manifest — the
WinGet gallery renders these as labeled links (docs, source, support). Each
entry is a `{ label, url }` pair; `label` becomes `DocumentLabel` and `url`
becomes `DocumentUrl`:

```yaml
crates:
  - name: myapp
    publish:
      winget:
        documentations:
          - label: "Documentation"
            url: "https://tj-smith47.github.io/anodizer"
          - label: "Source"
            url: "https://github.com/tj-smith47/anodizer"
```

renders into `PackageId.locale.en-US.yaml`:

```yaml
# not an anodizer config
Documentations:
- DocumentLabel: Documentation
  DocumentUrl: https://tj-smith47.github.io/anodizer
- DocumentLabel: Source
  DocumentUrl: https://github.com/tj-smith47/anodizer
```

## Additional locales

`additional_locales` publishes one more locale manifest per entry beside the
default locale manifest, as `PackageId.locale.<locale>.yaml` with
`ManifestType: locale`. Each entry names its `locale` and carries only the
text that differs; every field left unset is inherited from the default
locale, so a translation does not repeat the URLs, license or tags. Every
field supports templates, and `release_notes` can read `Changelog` the way
the top-level field does.

```yaml
crates:
  - name: myapp
    publish:
      winget:
        default_locale: en-US
        short_description: "Manage widgets"
        description: "A full-featured tool for managing widgets."
        tags: ["widgets", "cli"]
        additional_locales:
          - locale: pt-BR
            short_description: "Gerencia widgets"
            description: "Uma ferramenta completa para gerenciar widgets."
          - locale: de-DE
            short_description: "Verwaltet Widgets"
            tags: ["widgets", "kommandozeile"]
```

pushes `PackageId.locale.pt-BR.yaml` and `PackageId.locale.de-DE.yaml` next to
the three default files. The `de-DE` manifest keeps the English `Description`
and replaces the tags; the `pt-BR` manifest keeps the default tags.

| Field | Required | Falls back to |
|-------|----------|---------------|
| `locale` | **yes** | — ; must differ from `default_locale` and from every other entry |
| `publisher`, `publisher_url`, `publisher_support_url`, `privacy_url`, `author` | no | the top-level field of the same name |
| `package_name`, `homepage`, `license`, `license_url`, `copyright`, `copyright_url` | no | the top-level field of the same name |
| `short_description`, `description`, `release_notes`, `release_notes_url`, `installation_notes` | no | the top-level field of the same name |
| `tags` | no | the top-level `tags` when unset or empty |

`Moniker` is shared with the default locale, and `Documentations` stays on the
default locale manifest only, where WinGet reads it.

An entry whose `locale` renders empty, equals `default_locale`, or repeats an
earlier entry's locale skips the crate before any manifest is written or
pushed, on a dry run as on a live one. The publish log reports the reason once
for the publisher:

```text
skipping winget — additional_locales[1].locale 'en-US' equals default_locale
```

Under `--show-skipped` the per-entry line that names the crate prints as well:

```text
skipped winget for 'myapp' — additional_locales[1].locale 'en-US' equals default_locale
skipping winget — additional_locales[1].locale 'en-US' equals default_locale
```

## Upgrade behavior, moniker, and silent switch

- **`upgrade_behavior`** is written to every installer entry as
  `UpgradeBehavior`. The default `install` overlays the new version, which is
  correct for a portable-zip tool (there is no installer-managed prior version
  to remove first). Use `uninstallPrevious` for MSI/EXE installers that manage
  their own uninstall, or `deny` to forbid in-place upgrades.

  ```yaml
  crates:
    - name: myapp
      publish:
        winget:
          upgrade_behavior: install   # default; portable-zip packages
  ```

- **`moniker`** auto-derives from the binary name and is emitted as `Moniker`
  in the locale manifest — the short alias users type with `winget show`. Set
  it only to override (e.g. a binary named `myapp-cli` published under the
  alias `myapp`).

- **`silent_switch`** is only meaningful for `use: msi` / `use: nsis` installer
  artifacts; it sets `InstallerSwitches.Silent`. For a portable-zip package it
  is ignored with a warning, since a zip has no installer to pass a switch to.

## Generated manifests

Anodizer generates the WinGet 3-file manifest format:

- **`PackageId.yaml`** -- Version manifest declaring the package identifier, version, and default locale.
- **`PackageId.installer.yaml`** -- Installer manifest with download URLs, SHA-256 checksums, architecture mappings, and upgrade behavior. For `.zip` archives, nested installer entries map each binary as a portable executable.
- **`PackageId.locale.<locale>.yaml`** -- Default locale manifest with publisher info, descriptions, license, tags, release notes, and other metadata. The locale defaults to `en-US`; set `default_locale` to change it.
- **`PackageId.locale.<locale>.yaml`**, one per `additional_locales` entry -- Additional locale manifest (`ManifestType: locale`) carrying that locale's translations over the default locale's values. See [Additional locales](#additional-locales).

Each file includes a YAML language server schema reference header and a generated-by-anodizer comment.

Manifests are placed at `manifests/<first-char>/<PackageId segments>/<version>/` inside the repository. For example, `TJSmith.Anodizer` version `1.0.0` would be written to `manifests/t/TJSmith/Anodizer/1.0.0/`. You can override this with the `path` field.

## Architecture mapping

Anodizer maps Rust target triples to WinGet architecture identifiers:

| Rust target | WinGet architecture |
|-------------|---------------------|
| `x86_64-pc-windows-*` | `x64` |
| `i686-pc-windows-*` | `x86` |
| `aarch64-pc-windows-*` | `arm64` |

Only Windows artifacts (detected by target triple or path) are included. Non-zip archives (tar.gz, 7z) are rejected -- WinGet requires `.zip` format for archive installers.

## Installer types

Anodizer supports two installer types:

- **zip** -- Archive artifacts containing portable executables. Each binary gets a `NestedInstallerFiles` entry with a `PortableCommandAlias`. If the archive wraps contents in a top-level directory, `RelativeFilePath` entries are prefixed accordingly.
- **portable** -- Bare binary artifacts. Each binary gets a `Commands` entry.

You cannot mix archive and portable binary artifacts in the same manifest. Anodizer will error if both types are found.

## Existing PR behavior

A version whose pull request winget-pkgs already merged counts as published.
When no pull request for the version is open, anodizer searches the upstream
for a merged pull request carrying the title it would open
(`New version: <PackageIdentifier> <version>` by default). A match makes the
reconcile report the version published, and a run that reaches the publisher
pushes no branch and opens nothing. A pull request closed without being merged
does not count, so the version is submitted again.

When `gh pr create` reports that a PR for the same head branch already exists,
Anodizer's default is to **skip and emit a warning**:

```
winget: PR for 'owner:MyOrg.MyApp-1.2.3' already exists — skipping
        (set update_existing_pr: true to update the PR in place)
```

Setting `update_existing_pr: true` force-pushes the updated manifest to the
existing branch using `--force-with-lease`, so the open PR automatically picks
up the new content:

```yaml
crates:
  - name: myapp
    publish:
      winget:
        update_existing_pr: true
```

This is useful when a prior run pushed a stale manifest (e.g. from a failed
release) and you want to replace it without closing and reopening the PR.

## skip_upload

The `skip_upload` field controls whether publishing is skipped:

- `false` (default) -- Always publish.
- `true` -- Always skip.
- `"auto"` -- Skip when the version is a prerelease (e.g. `1.0.0-rc1`).
- A template string -- Evaluated at runtime; a result of `true` or `1` skips publishing, `false`, `0` or empty publishes, in any letter case, and `auto` behaves as above (see [bool-or-template values](@/docs/general/templates.md#bool-or-template-values)).

## Template rendering

All string fields support Tera template rendering. The commit message template receives two extra variables beyond the standard context:

- `{{ PackageIdentifier }}` -- The resolved package identifier.
- `{{ Version }}` -- The release version.

The default commit message is `New version: {{ PackageIdentifier }} {{ Version }}`.

## Full example

```yaml
crates:
  - name: myapp
    publish:
      winget:
        package_identifier: "MyOrg.MyApp"
        publisher: "My Organization"
        publisher_url: "https://myorg.example.com"
        license: MIT
        license_url: "https://github.com/myorg/myapp/blob/main/LICENSE"
        short_description: "A fast CLI tool for doing things"
        description: "A fast CLI tool for doing things, with detailed features and capabilities."
        homepage: "https://myorg.example.com/myapp"
        tags:
          - cli
          - devtools
        dependencies:
          - package_identifier: "Microsoft.VCRedist.2015+.x64"
            minimum_version: "14.0.0"
        release_notes_url: "https://github.com/myorg/myapp/releases/tag/{{ version }}"
        installation_notes: "Run 'myapp --help' to get started."
        commit_msg_template: "Update {{ PackageIdentifier }} to {{ Version }}"
        repository:
          owner: myorg
          name: winget-pkgs
          branch: "myapp-{{ version }}"
          pull_request:
            enabled: true
            base:
              owner: microsoft
              name: winget-pkgs
              branch: master
        commit_author:
          name: "Release Bot"
          email: "bot@myorg.example.com"
```
