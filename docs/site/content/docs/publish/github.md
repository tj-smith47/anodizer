+++
title = "GitHub Releases"
description = "Create GitHub releases with uploaded assets"
weight = 1
template = "docs.html"
+++

The release stage creates a GitHub release and uploads all artifacts as assets.

## Version form

**Version form:** the tag's version as written: a tag `v2024.01.15` sends `2024.01.15`.

## Classification

| Group | Required (default) | Rollback | Token scope |
|---|---|---|---|
| Assets | true | delete release + delete assets (tag ref owned by `tag rollback`) | `contents:write` |

See [Release resilience](@/docs/advanced/release-resilience.md) for the full classification table and the Submitter gate semantics.

## The `required:` field

Default: **`true`** — a GitHub Releases failure fails the release.

Set `required: false` to log failures but continue:

```yaml
crates:
  - name: myapp
    release:
      required: false   # continue release even if GitHub Release upload fails
      github:
        owner: myorg
        name: myapp
```

See [Publish overview — the `required:` field](@/docs/publish/_index.md) for the full semantics.

## Release preflight

Before anything is built or published, the preflight asks the forge the release is created on whether this run can create every release the selected crates name. A failed check stops the run by default.

| Forge | Check |
|---|---|
| GitHub | the token can push to the release repository (`contents:write`), and a release that already exists at the tag is not immutable |
| GitLab | the token has Developer access or higher on the project (the higher of its project and group access) |
| Gitea | the token can push to the repository |
| every forge | a token is resolved at all; a repository that does not exist or the token cannot see fails too |

A check that cannot reach a verdict (the forge answers with a 5xx, rate-limits the request, or cannot be reached) is a warning, and [`preflight.strict`](@/docs/general/preflight.md) makes it a blocker. On GitLab, a run that authenticates with a CI job token (`gitlab_urls.use_job_token`) skips the access check, since a job token cannot read the project.

An immutable GitHub release cannot be updated and its assets cannot be replaced, so a run releasing onto one would fail at release creation; the preflight reports it before the build instead. A tag with no release yet passes.

`release.preflight.fail_on_error: false` reports the failure as a warning and lets the run continue:

```yaml
crates:
  - name: myapp
    release:
      github:
        owner: myorg
        name: myapp
      preflight:
        fail_on_error: false   # default: true
```

With the default, `anodizer preflight` (and `anodizer release`, which runs the same check) stops:

```text
   • 0 preflight checks passed
   • Reconcile state
   • github-release  absent — will publish
       Error preflight: 1 resilience blocker: github-release: GitHub token cannot push to myorg/myapp (needs contents:write); the release create / asset upload will fail
```

With `fail_on_error: false` the same check prints a warning and the run goes on:

```text
   • 0 preflight checks passed
     Warning github-release: GitHub token cannot push to myorg/myapp (needs contents:write); the release create / asset upload will fail; continuing because release.preflight.fail_on_error is false
   • preflight found 0 publishers clean
   • Reconcile state
   • github-release  absent — will publish
```

If the problem is real, the release then fails when it creates the release. The value:

- is read per crate: a crate's own `release.preflight.fail_on_error` wins over a top-level `release.preflight.fail_on_error`, which applies to every crate that sets none, in a single-crate project, a lockstep workspace and a per-crate workspace alike. An empty value (`fail_on_error: ""`) counts as unset;
- accepts a template that renders to `true`, `false`, `1` or `0` in any letter case, e.g. `fail_on_error: "{{ not IsNightly }}"` to only warn on nightly runs. Any other render, an empty one included (an unset `{{ Env.X }}`), stops the run with an error naming the field and the rendered value, and that error carries the failed check's own message when there is one;
- also covers a check that [`preflight.strict`](@/docs/general/preflight.md) turned into a failure.

The token is also an environment requirement of the release: `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN` or `GH_TOKEN` on GitHub, `GITLAB_TOKEN` on GitLab, `GITEA_TOKEN` on Gitea, the forge's token file, or `--token`. A run with no token therefore still stops at the environment check whatever `fail_on_error` says; with `false` the release preflight reports the missing token as a warning beside that failure.

`--quiet` and `--json` keep the warning off stderr; `--json` lists it under `publishers.warnings`.

## Minimal config

```yaml
crates:
  - name: myapp
    release:
      github:
        owner: myorg
        name: myapp
```

If `github.owner` and `github.name` are omitted, anodizer auto-detects them from the `origin` git remote URL. That holds for a block that names only a token, so a token override needs no repeated owner/name:

```yaml
release:
  github:
    token: "{{ .Env.RELEASE_GITHUB_TOKEN }}"   # owner/name come from the origin remote
```

A top-level `release:` block is every crate's release: it is folded into each crate's `release:` when the config loads, and a field a crate's own block writes wins over the top-level one, field by field. A crate with no `release:` block of its own takes the top-level block whole, so `--draft`, `--release-header` and `--release-footer` reach it too. A crate that must not release writes `release: { skip: true }`.

A field written empty (`owner: ""`) counts as omitted and is inferred the same way. The block is filled only from a remote on GitHub's own host: github.com (`ssh.github.com` counts), or the host the top-level `github_urls.api` names, so a GitHub Enterprise remote (`git@github.mycorp.com:acme/widget.git`) is read once `github_urls.api` is `https://github.mycorp.com/api/v3`; a port on the remote or on the API base is ignored when the hosts are compared. A remote on any other host fills nothing, and the refusal names that host and the `github_urls.api` override. The same host rule holds for [`gitlab:`](@/docs/publish/scm/gitlab.md) and [`gitea:`](@/docs/publish/scm/gitea.md) blocks; a `gitlab:` block whose `name` is a numeric project id or a full path with an empty `owner` is left as written.

The inference runs in the pipeline commands, in `anodizer check config` and in `anodizer promote`. Under `--snapshot` an unfilled block on any forge is a warning, since nothing publishes. With no `origin` remote to read, a block whose owner or name is still empty is refused before any API URL is built:

```
$ anodizer check config
       Error crate 'myapp': release.github leaves owner and name empty and the `origin` remote could not supply them: set release.github.owner and release.github.name or add an `origin` remote
```

## Release config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `provider` | string | detected | Forge the release goes to: `github`, `gitlab` or `gitea`. See [Choosing the forge](#choosing-the-forge). |
| `github.owner` | string | auto-detected | GitHub owner/org |
| `github.name` | string | auto-detected | Repository name |
| `github.token` | string | another crate's token for the repository, else the run token | Token override for this release repository (templates allowed). Useful when the release repo needs a different token than the build repo — e.g. releasing to another organization. See [Authentication](#authentication) for the order. |
| `draft` | bool | `false` | Create as draft release |
| `prerelease` | string/bool | `auto` | Mark as prerelease: `auto` (detect from version), `true` or `1`, `false` or `0` (unquoted or quoted); any other string is a load error |
| `make_latest` | string/bool | `auto` | Mark as latest: `auto`, `true` or `1`, `false` or `0`; a template is rendered and read the same way, in any letter case, and any other non-empty render marks it latest (see [bool-or-template values](@/docs/general/templates.md#bool-or-template-values)) |
| `name_template` | string | `{{ Tag }}` | Release title |
| `header` | string | none | Text prepended to release body |
| `footer` | string | `Released with [anodizer](…) 🦀` | Text appended to release body. REPLACES the default attribution line; set to `""` for no footer |
| `full_changelog_link` | bool | `true` | Append a derived `**Full Changelog**: …/compare/<prev>...<tag>` line below the changelog and above the footer |
| `extra_files` | list | none | Additional files to upload (glob patterns) |
| `skip_upload` | bool or template | `false` | Create release without uploading assets: `true` or `1` skips, `auto` skips on a snapshot, `false`, `0` or empty uploads, any other render is an error; read in any letter case (see [bool-or-template values](@/docs/general/templates.md#bool-or-template-values)); a template that does not render fails the release |
| `replace_existing_draft` | bool | `false` | Replace existing draft release. See [Recovery flags](@/docs/advanced/recovery-flags.md#release-replace-existing-draft). |
| `use_existing_draft` | bool | `false` | Reuse an existing draft release whose title matches the rendered `name_template` and update it in place. See [Reusing a draft](#draft-reuse). |
| `replace_existing_artifacts` | bool | `false` | Overwrite existing assets. See [Recovery flags](@/docs/advanced/recovery-flags.md#release-replace-existing-artifacts). |
| `preflight.fail_on_error` | bool/template | `true` | Stop the run when the release preflight fails; `false` reports it as a warning. See [Release preflight](#release-preflight). |
| `on_failure` | string | `hold` | What a pipeline failure leaves behind. `hold` is the only accepted value — `rollback` is a hard config-validation error. See [Release resilience](@/docs/advanced/release-resilience.md#release-on-failure). |

## Full config reference

```yaml
release:
  provider: github            # optional; github | gitlab | gitea (detected when unset)
  github:
    owner: myorg              # auto-detected from git remote if omitted
    name: myapp
    token: "{{ .Env.RELEASE_GITHUB_TOKEN }}"  # optional; overrides the default token
  draft: false
  prerelease: auto            # auto | true | false
  make_latest: auto           # auto | true | false
  name_template: "{{ Tag }}"
  header: ""                  # text prepended to release body
  footer: ""                  # "" = no footer; unset = the default anodizer attribution line
  full_changelog_link: true   # append the derived compare link
  extra_files: []             # glob patterns for additional uploads
  skip_upload: false          # bool or template string
  replace_existing_draft: false
  replace_existing_artifacts: false
  mode: ""                    # keep-existing | append | prepend | replace
  ids: []
  exclude: []                 # drop assets whose name matches a glob
  skip: false
  on_failure: hold             # the only accepted value; also the default
  preflight:
    fail_on_error: true        # false: a failed release preflight only warns
```

## Release body layout

anodizer composes the release body from four pieces. The middle two are always
present; the outer two are configurable:

```
<release.header>

<changelog>

---
**Full Changelog**: https://github.com/myorg/myapp/compare/v1.2.2...v1.2.3
Released with [anodizer](https://github.com/tj-smith47/anodizer) 🦀
```

The `**Full Changelog**` line is derived — from the repository the release
publishes to and the previous tag in this release's tag family. You never write
it. It is omitted on a first release (no previous tag) and when the changelog
already carries one (`changelog.use: github-native`).

The last line is the default footer. A `footer:` you set **replaces** it; it
never stacks:

```yaml
release:
  footer: "Questions? open an issue."   # replaces the attribution line
```

Turn either off independently:

```yaml
release:
  full_changelog_link: false   # no derived compare link
  footer: ""                   # no footer at all
```

## Sidecar exclusion with `exclude`

`exclude` is a list of globs matched against each release asset's **file
name**; anodizer drops every asset whose name matches at least one glob before
attaching it to **this GitHub release only** (a mirror configured elsewhere is
unaffected). Use it to keep heavy sidecars (checksums, signatures, SBOMs) off
the GitHub release while archives still attach.

```yaml
release:
  github: { owner: my-org, name: my-repo }
  exclude:
    - "*.sha256"
    - "*.sig"
    - "*.cdx.json"
```

`exclude` composes with `ids:` — an asset attaches only when it passes both
filters. An empty or unset `exclude` keeps everything. Globs are validated at
config-load; an `exclude` that drops every candidate raises a warning so a
typo'd glob is never a silent empty release. The `verify-release` gate applies
the same `exclude`, so a deliberately-excluded signature or SBOM is not flagged
as a missing asset.

## Authentication

Set `GITHUB_TOKEN` as an environment variable or pass it via `--token`:

```bash
export GITHUB_TOKEN="ghp_..."
anodizer release
```

On GitHub the token is read from `--token`, then `ANODIZER_GITHUB_TOKEN`,
`GITHUB_TOKEN` and `GH_TOKEN`, the first one set and not blank, then the
GitHub token file. On GitLab it is `GITLAB_TOKEN`, then the GitLab token file,
and on Gitea `GITEA_TOKEN`, then the Gitea token file.

That is the run token. Each release repository takes the first token set in
this order, for `anodizer release` (also a `--crate` or `--workspace` run) and
for [`anodizer promote`](@/docs/publish/promote.md) alike:

1. the crate's own `release.github.token`
2. the `release.github.token` of another crate whose `release.github` names the same repository
3. the run token: `--token`, then `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN` and `GH_TOKEN`, then the GitHub token file

With the token on `cfgd`'s `release.github` only, a `--crate cfgd-operator`
release into the same repository uses that token and needs no run token. A
token on another crate that does not render is passed over; the crate's own
token that does not render fails the run.

With `env_files` unset or written as a mapping, the token file is the path
`env_files.github_token` (or `gitlab_token`, `gitea_token`) names, else
`~/.config/anodizer/github_token`, else `~/.config/goreleaser/github_token`.
Its first line is the token. A file is read only when every variable before
it is unset or blank, and a file that exists but cannot be read stops the run:

```yaml
env_files:
  github_token: ~/.secrets/release_token
```

The list form of `env_files` names `.env` files and turns the token files
off: no `~/.config/.../github_token` file is read. A token line in one of the
listed files takes the token file's place instead, for the forge the run
releases to, read when every variable is unset or blank. For GitHub that is the first of `ANODIZER_GITHUB_TOKEN`,
`GITHUB_TOKEN` and `GH_TOKEN` the files set, for GitLab `GITLAB_TOKEN` and for
Gitea `GITEA_TOKEN`:

```yaml
env_files:
  - .release.env   # GITHUB_TOKEN=ghp_...
```

With no token found, the run names the file it reads for the token:

```text
       Error no GitHub token found: set ANODIZER_GITHUB_TOKEN or GITHUB_TOKEN or GH_TOKEN, pass --token, or put a GITHUB_TOKEN line in one of the env files: .release.env.
```

### Forge selection {#choosing-the-forge}

The first of these that is set decides whether the release goes to GitHub,
GitLab or Gitea:

| Order | Source | Values |
|---|---|---|
| 1 | `release.provider` | `github`, `gitlab`, `gitea` |
| 2 | top-level `force_token` | `github`, `gitlab`, `gitea` |
| 3 | `ANODIZER_FORCE_TOKEN`; when it is unset or blank, `GORELEASER_FORCE_TOKEN`; both are trimmed | the same three, in any letter case; any other value is ignored |
| 4 | `GITLAB_TOKEN` in the environment, or a GitLab token file | GitLab |
| 5 | `GITEA_TOKEN` in the environment, or a Gitea token file | Gitea |
| 6 | no forge variable or token file holds a token, and every release block names `gitlab:` only (or `gitea:` only) | that forge |
| 7 | nothing set | GitHub |

A token line in a listed env file never picks the forge. Once the forge is
chosen, only that forge's line is read, and only as its last token source. A
line for another forge is template env only, and no line counts toward the
`multiple SCM tokens set simultaneously` check, which reads the environment
variables. A `github:` block filled in from a github.com `origin` remote
counts as a release block in row 6, so a GitLab or Gitea release from such a
checkout sets `provider` or `force_token`.

A project whose CI holds a `GITLAB_TOKEN` for another job and releases to
GitHub sets `provider: github`:

```yaml
release:
  provider: github
  github:
    owner: myorg
    name: myapp
```

## Time limits

A release asset upload has no overall time limit, so an asset of any size uploads while its bytes keep moving. Each connection is bounded on its own: 30 seconds to connect, a write that makes no progress for 2 minutes fails, and the server has 2 minutes to answer once the last byte is written. The 2 minute answer limit starts again with every write, so it never runs out while the asset is still being sent.

The rate-limit check anodizer makes before its release calls, and again when an asset upload is rate limited, waits at most 30 seconds for GitHub to answer. A check that gets no answer is skipped and the release goes on.

## Several tag families in one repository

When two crates release into the same GitHub repository under different tag families (`v1.4.0` for the CLI and `operator-v0.11.0` for an operator, say), GitHub's own `auto` rule picks the latest release by creation date and version across both families. A release of one track can then take latest from the other, even when that track sets `make_latest: false`.

On such a repository anodizer decides `auto` itself, per release:

| Track's `make_latest` | Stable tag | Prerelease tag |
|---|---|---|
| `auto`, or a template that renders `auto` | sent as `true` when the tag is the highest stable version of its own tag family, else `false` | sent as `false` |
| `true` / `false` / a template rendering anything else | sent as it renders | sent as `false` |
| unset | not sent (GitHub marks it latest) | sent as `false` |

The highest stable version is read from the track's own family among the checkout's git tags and the `origin` remote's taken together (the reading `anodizer tag` and `anodizer check config` share; a remote that cannot be listed leaves the checkout's tags, with one warning); another family's tags, a tag outside the family's template and the family's prereleases do not count. The release's own tag is there once `anodizer tag` has made it; a checkout holding no tag of the family at all (a clone made without tags) stops the release with an error asking for `git fetch --tags`, since an empty listing cannot tell a first release from missing tags. With `v0.12.0` already tagged, a hotfix `v0.11.5` and a re-publish of `v0.11.0` are both sent as `false`, so latest stays on `v0.12.0`; `v0.12.0` itself, or `v0.13.0`, is sent as `true`.

A repository with one tag family, a single crate or a lockstep workspace under one tag template, keeps GitHub's `auto` (`legacy`) rule. The `false` is sent when the release is created as well as when it is published, so no request leaves the field out.

A lockstep workspace whose crates take `[workspace.package].version` under several tag families (`v0.2.0` for `core`, `tools-v0.2.0` for `tools`) cuts every family at one version from one commit, so latest belongs to one family: the first crate, in config order, with a `release:` block that takes the shared version and whose release the run makes. A crate whose release is skipped (its `release.skip`, its workspace's `skip:`, or the run's `--skip`) is passed over, so with `core`'s `release.skip: true` the `tools` family takes latest, and `anodizer check config` warns which family that is. Selecting a crate with `--crate` does not move latest. The owner's release follows the table above. Every other family's release is sent `make_latest: false` when its `make_latest` is `auto`, a template that renders `auto`, or unset (unset would let GitHub mark it latest); an explicit `true` or `false`, and a template that renders anything else, is sent as it renders. A crate that writes its own `[package].version` releases on its own cadence and follows the table.

```yaml
crates:
  - name: core
    path: crates/core
    tag_template: "v{{ Version }}"
    release:
      github: { owner: acme, name: app }   # the owner: v0.2.0 takes latest
  - name: tools
    path: crates/tools
    tag_template: "tools-v{{ Version }}"
    release:
      github: { owner: acme, name: app }   # tools-v0.2.0 is sent make_latest: false
```

A track whose `release.github` leaves the repository to the `origin` remote shares the repository with a track that names it, also in a `--crate` or `--workspace` run.

[`anodizer promote --to stable`](@/docs/publish/promote.md) sends the same `make_latest` when it flips a release of such a repository, the lockstep owner's rule included, and sends `false` for a tag below the highest stable tag of its family on any repository.

```yaml
workspaces:
  - name: cli
    crates:
      - name: cfgd
        tag_template: "v{{ Version }}"
        release:
          make_latest: auto       # stable cfgd releases hold latest
  - name: operator
    crates:
      - name: cfgd-operator
        tag_template: "operator-v{{ Version }}"
        release:
          make_latest: false      # never takes latest
```

`anodizer check config` warns when every track of a shared repository sets `make_latest: false`: no release would claim latest, and GitHub keeps it on whichever release last held it.

## Common gotchas

- **Draft vs published**: a draft release is only visible to repo collaborators. Set `draft: false` (the default) for publicly visible releases.
- **`make_latest: auto`**: by default, anodizer marks a release as latest only when the version is not a prerelease. Override with `make_latest: true` or `make_latest: false`. A repository shared by several tag families follows [its own rule](#several-tag-families-in-one-repository).
- **Asset name collisions**: an asset already on the release under the same file name with different bytes fails the upload unless `replace_existing_artifacts: true` is set on the `release:` block. See [Re-uploading onto an existing release](#re-uploads-onto-an-existing-release).
- **Renamed or transferred repository**: GitHub answers an asset upload for a moved repository with a redirect that names no new location. anodizer does not follow it and fails the upload naming the repository:

  ```text
  release: upload artifact 'myapp_1.2.3_linux_amd64.tar.gz' to release 'v1.2.3' — GitHub redirected the upload (307); the repository myorg/myapp may have been renamed or transferred, update the git remote or release.github to its current location
  ```

## Republish / update behavior

Use `replace_existing_draft: true` and `replace_existing_artifacts: true` on the `release:` block for re-runnable workflows. See [Recovery flags](@/docs/advanced/recovery-flags.md#release-replace-existing-draft) for the full mechanism.

## Re-uploads onto an existing release

Crates that render the same tag for the same repository (a lockstep workspace under one `tag_template`) make one release, which holds the assets of every one of them. The first crate in config order creates it, and each other crate's assets are uploaded to it with a line naming the release:

```text
crate 'app' shares the release v1.0.0 of crate 'core'
```

Each crate keeps its own upload settings on the shared release: `ids`, `exclude`, `extra_files`, `templated_extra_files`, `include_meta`, `skip_upload` (which keeps only that crate's assets off) and `skip`. Every other `release:` field describes the one release, so the crates that share it set it the same. A pair that does not is refused before the release is created, and `anodizer check config` reports the same pair:

```text
Error release: crates 'core' and 'app' share the release v1.0.0, but their release blocks set release.draft differently (release.draft: core leaves it unset, app renders 'true'); one release takes one value for each, so write the same in both (each crate keeps its own ids, exclude, extra_files, templated_extra_files, include_meta, skip_upload, skip)
```

An asset name that two of the crates both produce is uploaded once when both hold the same bytes. When the bytes differ the run is refused, since a release holds one asset per name:

```text
Error release: crates 'core' and 'app' both put an asset named 'NOTES.md' on the release v1.0.0 rendered to different text at ./dist/NOTES.md; a release holds one asset per name, so rename one (its `name_template` or `dst`) or list it in one crate's release only
```

A run that finds the release already published lists its assets once and uploads only the ones it does not hold yet, so it sends no request for an asset already there. That run can be a re-run, a `--publish-only` pass after the release run, a `--crate app` run after `--crate core`, or a second workspace whose crates render the same tag:

```text
uploading 1 asset the live release does not hold yet and replacing 1 it holds
skipped artifact uploads — release already live with assets attached
```

A crate's asset names do not depend on `--crate` or `--workspace`: its archive, installers and attestation are named as a run of every crate releasing into that repository and tag names them, so a `--crate app` run after `--crate core` puts `app_1.0.0_linux_amd64.tar.gz` beside `core_1.0.0_linux_amd64.tar.gz`.

The combined checksums file lists every asset of the release. A run that finds the release holding a checksums file of the same name reads it and merges its own lines in: a file this run lists takes this run's line, every other line is kept, and the lines are sorted by file name. The merged file is signed when a `signs:` entry covers checksums, and it replaces the copy on the release after every other asset is attached, so a run that fails part way leaves the release's checksums file as it was:

```text
merged demo_1.0.0_checksums.txt with the copy on release v1.0.0
```

A `--crate app` run after `--crate core` therefore ends with the file a run of both crates writes, with no `checksum.name_template` to set. Crates that share a release must write their checksums with the same `algorithm`; `anodizer check config` and the release refuse a pair that does not, since one file cannot list two kinds of hash.

The replacement is uploaded as `<name>.anodizer-replace`, the old copy is deleted and the new one renamed, so the release never lacks the file. Just before that the run reads the release's copy again, and after the last asset it lists the release once more; a line or an asset another run added in the meantime stops the run, which says to run the same command again once the other run has finished. Run one release per tag at a time: anodizer does not lock a release against a second run, it only refuses to overwrite what the other run attached.

A signer such as gpg stamps the time into every signature, so a second signature of the same file never has the same bytes. A signature or certificate whose subject the release already holds with the same bytes is left on the release, so a re-run of a release that signs its checksums uploads nothing; one whose subject this run uploads is replaced with it, together with the other files of the same sign job (a `.sig` and its `.pem`). A `binary_signs:` signature signs a binary the release does not hold, so the archives that ship that binary decide it. The subject is found by name, so a `--publish-only` run over a dist moved to another checkout decides the same way.

The checksums merge, the swap and the signature rule apply to GitHub, GitLab and Gitea releases alike. Any other asset the release holds with other bytes stops the run before any upload:

```text
Error release: GitHub release for tag 'v1.0.0' already holds 1 asset (demo_1.0.0_linux_amd64.tar.gz) with other bytes than this build, left there by a prior attempt or by another crate sharing the release. To recover, pass one of:
```

A re-run that meets an asset already attached to the release under the same file name decides per asset:

| Asset on the release | `replace_existing_artifacts: false` (default) | `replace_existing_artifacts: true` |
|---|---|---|
| same bytes (digest, or size when GitHub reports no digest) | skipped as already uploaded | skipped as already uploaded |
| a partial upload left by an interrupted run | deleted and uploaded again | deleted and uploaded again |
| different bytes | the run stops, naming the asset and the flags that overwrite it | deleted and uploaded again |
| the combined checksums file, different bytes | merged with this run's lines, then swapped in last | merged with this run's lines, then swapped in last |
| a signature or certificate, different bytes | left as it is when its subject is held with the same bytes; deleted and uploaded again when its subject is uploaded | deleted and uploaded again |

```yaml
release:
  replace_existing_artifacts: true   # overwrite an asset whose bytes differ
```

The delete and the second upload happen inside the same attempt, so a conflict met on the last attempt is still replaced. The second upload is judged like the first: a 4xx other than a rate limit fails at once, and a rate limit waits its own slot.

anodizer reads the status of every delete it sends (the conflicting asset, a replaced draft, a nightly retention prune). A delete that GitHub refuses fails the upload naming the asset and the release, since keeping the old asset would leave another release's bytes under this tag.

GitHub's asset delete is eventually consistent, so a deleted asset can reappear moments later. The next attempt deletes it again and uploads, within the upload's attempt budget. When every attempt meets the reappeared asset, the error says so:

```text
release: upload artifact 'myapp_1.2.3_linux_amd64.tar.gz' to release 'v1.2.3' failed after 10 attempts: asset reappeared after its delete and re-upload: …
```

## Draft releases

```yaml
release:
  draft: true
```

### A release a rollback finds absent

GitHub answers 404 for a release the credential cannot see as well as for
one that does not exist, and lists draft releases only to "users with push
access". So `anodizer tag rollback` reads a 404 for the release at a tag as
absent only when the same credential lists every page of the repository's
releases and the tag is on none of them, and only after it shows that the
credential can push:

anodizer names the credential by the token gh holds (`gh auth token`; the
token itself is never printed):

| Credential | Proof that its listing holds the drafts |
|---|---|
| a classic personal access token (`ghp_`, or a 40-hex-digit token: anodizer reads that form as the classic token GitHub issued before prefixes, a guess, since GitHub documents no other 40-hex credential) or an OAuth token (`gho_`) | `GET /repos/{owner}/{repo}` does not answer `permissions.push = false`, and `GET /repos/{owner}/{repo}/collaborators/{login}/permission` gives the login `admin`, `maintain` or `write` |
| a fine-grained personal access token (`github_pat_`) | the same role check, and the release run's record that its token's listing held the run's own release while it was a draft (below) |
| a GitHub App user-to-server token (`ghu_`) | the same role check and record as a fine-grained token |
| an installation token (a GitHub App's, or Actions' `GITHUB_TOKEN`), named by its `ghs_` prefix or by `GET /user` answering "Resource not accessible by integration" | `GET /repos/{owner}/{repo}` answers `permissions.push = true` |
| a GitHub App refresh token (`ghr_`) | none: GitHub takes it only to renew a user-to-server token and refuses it on every API call, so the rollback stops naming it and the remedy |
| a token with no prefix anodizer knows (a GitHub Enterprise Server token, a newer token format) | the same role check and record as a fine-grained token, since what it grants cannot be named |
| a token gh does not print (`gh auth token` prints nothing, or fails) | held to the fine-grained record, which it can never match |

GitHub's docs do not say whether a fine-grained token's own Contents grant
narrows the drafts its user's role would list, and a user-to-server token
sees only what both its user and the App may see, while both answers in the
first row report the user's role. So such a token proves it sees the drafts
only by having listed one.

Every release anodizer creates starts as a draft, whatever `draft:` says,
and is published only after its assets upload. While it is a draft, the
release run reads `GET /repos/{owner}/{repo}/releases?per_page=100` (every
page) with the token that created it, and records in the run record whether
that listing held the draft (`drafts_listed: true` or `false` on the
release's target). For a fine-grained or user-to-server token, and for a
token with no prefix anodizer knows, the record also holds the SHA-256 of
that token and its kind (`drafts_listed_by`). An installation token expires
within an hour (Actions' `GITHUB_TOKEN` when its job ends, 24 hours at
most) and is proved by `permissions.push`, and a classic or OAuth token is
proved by its role, so the hash of neither is kept.
The hash is never printed. It is unsalted: it cannot be turned back into
the token, but anyone holding the token can confirm it against the record,
and two records with one hash show that their runs shared a token. The
record is written as soon as the listing answers, and the run record is
written to disk then, again after the assets upload and after the publish,
and at the end of the run, so a plain `release` or a `--publish-only` run
whose upload or publish fails afterwards, and one ended by a signal (a
cancelled job, a job time limit, Ctrl-C) or a crash, still has it. Only a pass that
finds the release already published (a re-run over a live release) records
nothing.

When gh holds a fine-grained, user-to-server or unnamed token, or none, the
rollback reads every record for the repository and the tag, from every run
that made one:

| Record | Absence |
|---|---|
| any `true`, made with the token gh holds now (its SHA-256 is the recorded one) | proved |
| only `true` made with other tokens | unproven, with the first line below |
| a token recorded, and gh names none (`gh auth token` prints nothing, or fails) | unproven, with the second line below |
| no record for this repository, and one for the same tag under another repository | unproven, with the third line below |
| `true` with no token recorded (the release ran with an installation, classic or OAuth token, whose hash is not kept, or wrote its run record before anodizer kept it) | unproven |
| `false` only, or no record (the listing failed, or the run record is gone) | unproven |

A token rotated between the release and the rollback is another token: the
rollback runs with the token that released, or confirms the release is gone
by hand and passes `--force`. A record made with another token names the
kind of each token and never either hash:

```text
the credential gh holds is a fine-grained personal access token, whose own repository grant can hide draft releases its user's role shows, and the run's draft listing on acme/widget was proved with a different token (fine-grained personal access token), so the listing cannot be shown to hold draft releases; give the rollback the token that released, in the order the release read it (the crate's own release.github.token, else the release.github.token of another crate whose release.github names the same repository, else the run token: --token, then ANODIZER_GITHUB_TOKEN, GITHUB_TOKEN and GH_TOKEN, then the GitHub token file): the rollback hands it to gh as GH_TOKEN, and with none of them set gh reads GH_TOKEN, then GITHUB_TOKEN, then its own login; or confirm the release is gone and pass --force
```

A gh that names no token has nothing to compare. The line says what
`gh auth token` did: printed nothing, or failed with its exit and its own
error:

```text
gh auth token printed no token (exit 1: no oauth token found for github.com), so there is no token to compare with the run's draft listing on acme/widget, and the listing cannot be shown to hold draft releases; give the rollback the token that released, in the order the release read it (the crate's own release.github.token, else the release.github.token of another crate whose release.github names the same repository, else the run token: --token, then ANODIZER_GITHUB_TOKEN, GITHUB_TOKEN and GH_TOKEN, then the GitHub token file): the rollback hands it to gh as GH_TOKEN, and with none of them set gh reads GH_TOKEN, then GITHUB_TOKEN, then its own login; or confirm the release is gone and pass --force
```

A release on a GitHub Enterprise Server (`github_urls.api`) is rolled back
through gh pointed at that host: every gh call carries `GH_HOST` (the
host of `github_urls.api`, its port kept), and the token the rollback takes
for the repository is handed to gh as `GH_ENTERPRISE_TOKEN`, the variable
gh reads for an Enterprise Server (`GH_TOKEN` for github.com and a
`*.ghe.com` tenancy). The remedy names it:

```text
the credential gh holds is a fine-grained personal access token, whose own repository grant can hide draft releases its user's role shows, and the run's draft listing on acme/widget was proved with a different token (fine-grained personal access token), so the listing cannot be shown to hold draft releases; give the rollback the token that released, in the order the release read it (the crate's own release.github.token, else the release.github.token of another crate whose release.github names the same repository, else the run token: --token, then ANODIZER_GITHUB_TOKEN, GITHUB_TOKEN and GH_TOKEN, then the GitHub token file): the rollback hands it to gh as GH_ENTERPRISE_TOKEN for ghe.example.com, and with none of them set gh reads GH_ENTERPRISE_TOKEN, then GITHUB_ENTERPRISE_TOKEN, then its own login for ghe.example.com; or confirm the release is gone and pass --force
```

A record made under another repository names it:

```text
the credential gh holds is a fine-grained personal access token, whose own repository grant can hide draft releases its user's role shows, and the release run recorded its draft listing under acme/old-widget, not acme/widget (the repository was renamed, or the release went to a repository origin does not name), so the listing cannot be shown to hold draft releases; run the rollback from a checkout whose origin is acme/old-widget, or confirm the release is gone and pass --force
```

The record is keyed by repository as well as tag, so two repositories
releasing the same tag each keep their own answer. A release read back by
id proves nothing here: after the delete, or for the release whose 404 is
being confirmed, it answers 404 whatever the token sees. A 403 on
`GET /user` that names no installation token (a rate limit, an SSO
enforcement) proves nothing. Without that proof the row is
`rollback-failed` (absence unproven) and the tag is kept.

### Draft reuse

`use_existing_draft: true` looks for a draft release whose title is the rendered `name_template` and updates it in place, composing its body per `mode`. A draft whose title is only the tag is passed over when `name_template` renders something else. `replace_existing_draft: true` deletes such a draft before the new release is created.

```yaml
release:
  name_template: "{{ ProjectName }} {{ Version }}"
  use_existing_draft: true   # update the draft titled "myapp 1.2.3"
```

The run prints the draft it picked:

```text
   • reusing existing draft release 'myapp 1.2.3' (id=123456)
```

## Prerelease detection

When `prerelease: auto` (default), anodizer detects prereleases from the version string. Versions like `1.0.0-rc.1`, `1.0.0-beta.2` are automatically marked as prereleases.

## Extra files

Upload additional files that aren't part of the pipeline:

```yaml
release:
  extra_files:
    - "dist/completions/*"
    - "docs/man/*.1"
```

## Full example

```yaml
crates:
  - name: myapp
    release:
      github:
        owner: myorg
        name: myapp
      name_template: "{{ ProjectName }} {{ Version }}"
      header: |
        ## What's Changed
      prerelease: auto
      make_latest: auto
```
