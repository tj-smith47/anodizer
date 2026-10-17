+++
title = "Git"
description = "Configure tag sorting, filtering, and version detection from git"
weight = 7
template = "docs.html"
+++

Anodizer detects the current version from git tags. The `git` section lets you control how tags are sorted and which tags are considered.

## Minimum git version

Anodizer shells out to the `git` on `PATH` and needs **git 2.13 or newer**.
The minimum comes from previous-tag discovery: when a crate's tag family has a
nested sibling track (a bare `v*` family next to a `vault-v*` one), the
search runs `git describe --match '<family>*' --exclude '<sibling>*'`, and
`--exclude` first shipped in git 2.13. `anodizer healthcheck` compares the
probed `git --version` against that minimum and marks an older git `✗ ... —
below the minimum 2.13`; a run that skips the healthcheck meets the minimum later
as a failed `git describe` (`error: unknown option 'exclude'`) the first time
a multi-track repo searches for a previous tag.

```console
$ git --version
git version 2.43.0
```

## Minimal config

```yaml
git:
  tag_sort: "-version:refname"
```

## Git config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `tag_sort` | string | `-version:refname` | How to sort tags. See [Tag sorting](#tag-sorting) below. Accepted: `-version:refname`, `-version:creatordate`, `semver`, `smartsemver` |
| `ignore_tags` | list | none | Glob patterns for tags to exclude from version detection (supports templates) |
| `ignore_tag_prefixes` | list | none | Prefixes for tags to exclude from version detection (supports templates) |
| `prerelease_suffix` | string | none | Suffix identifying pre-release tags for sort ordering |

## Tag sorting

Four sort modes are accepted:

| Value | Sort method | When to use |
|-------|-------------|-------------|
| `-version:refname` (default) | the highest SemVer picks the commit; git's version sort (`git tag --points-at <commit> --sort=-version:refname`) orders the tags on that commit | The default |
| `-version:creatordate` | git-delegated by tag creation date, newest first | When tags are created out of version order and creation order is the source of truth |
| `semver` | Rust-side strict SemVer 2.0.0 sort | When you want pure-spec ordering with no shell-out; prereleases sort below their release per section 11 |
| `smartsemver` | Rust-side SemVer + prerelease filter | When you ship release tags after prerelease tags and want changelogs to skip the prereleases automatically |

Under the default, several tags on one commit are ordered the way git's
version sort orders them, as GoReleaser reads `git tag --points-at HEAD
--sort=-version:refname`. With no `prerelease_suffix`, git ranks a longer
name above its own prefix, so `v1.2.0-rc.1` sorts above `v1.2.0` when both
tag the same commit, and the release, the latest-tag search and the tag at
HEAD all read `v1.2.0-rc.1`:

```bash
$ git tag v1.2.0-rc.1 && git tag v1.2.0          # one commit, no prerelease_suffix
$ git tag --points-at HEAD --sort=-version:refname
v1.2.0-rc.1
v1.2.0
$ git -c versionsort.suffix=- tag --points-at HEAD --sort=-version:refname
v1.2.0
v1.2.0-rc.1
```

Set `prerelease_suffix` to put the release first, as git's `versionsort.suffix`
does:

```yaml
git:
  prerelease_suffix: "-"
```

Tags on different commits are ranked by version, so an rc on an earlier
commit than its release never outranks it.

Creation-date sort:

```yaml
git:
  tag_sort: "-version:creatordate"
```

Strict SemVer sort (bypasses git's native sort):

```yaml
git:
  tag_sort: "semver"
```

Smart SemVer sort — when the current run's `Version` is non-prerelease, prerelease tags are filtered out of the candidate list before picking the latest or previous tag:

```yaml
git:
  tag_sort: "smartsemver"
```

`smartsemver` prevents the common pitfall where shipping `v0.2.0` after a `v0.2.0-beta.3` tag would pick the beta as the previous tag and produce an empty changelog.

## Ignored tags

Filter out tags that should not be considered for version detection:

```yaml
git:
  ignore_tags:
    - "nightly*"
    - "legacy-*"
    - "{{ Env.IGNORE_PATTERN }}"
  ignore_tag_prefixes:
    - "internal/"
    - "test-"
```

Both `ignore_tags` and `ignore_tag_prefixes` support template rendering, so you can use environment variables or other template expressions.

## Pre-release suffix

When set, influences how prerelease tags are identified for sort ordering:

```yaml
git:
  prerelease_suffix: "-rc"
```

For the legacy `-version:*` modes, setting `prerelease_suffix` forces git-delegated sorting (via `git -c versionsort.suffix=<suffix>`) so the suffix takes effect natively. For `semver` and `smartsemver`, prerelease detection uses the SemVer parser directly: any tag with a `-`-separated prerelease component (e.g. `v1.2.3-rc.1`, `v1.2.3-beta`, `v1.2.3-rc1`) is classified as a prerelease.

## Detected git info

Anodizer detects the following information from git, all available as template variables:

| Variable | Description |
|----------|-------------|
| `{{ Tag }}` | Current git tag |
| `{{ Commit }}` | Full commit SHA |
| `{{ ShortCommit }}` | Short commit SHA |
| `{{ Branch }}` | Current branch name |
| `{{ CommitDate }}` | Commit date (ISO 8601) |
| `{{ CommitTimestamp }}` | Commit timestamp (Unix) |
| `{{ PreviousTag }}` | Previous git tag |
| `{{ Summary }}` | `git describe` output |
| `{{ TagSubject }}` | Tag annotation subject |
| `{{ TagBody }}` | Tag annotation body |
| `{{ TagContents }}` | Full tag annotation |
| `{{ IsSnapshot }}` | Whether this is a snapshot build |
| `{{ IsGitDirty }}` | Whether the working tree has uncommitted changes. A tree whose `git status` cannot be read (a corrupt index, a `safe.directory` refusal) counts as dirty, so the release's dirty-tree check refuses it |
| `{{ IsGitClean }}` | Inverse of `IsGitDirty` |
| `{{ GitTreeState }}` | `"clean"` or `"dirty"` |
| `{{ GitURL }}` | Git remote URL. An `http://` or `https://` remote loses its userinfo (`https://user:token@host/repo.git` becomes `https://host/repo.git`); another scheme keeps a bare username (`ssh://git@host/repo.git`) and has a `user:secret` pair replaced with `<redacted>` |
| `{{ Version }}` | The tag's text after its prefix, as written (`v2024.01.15` gives `2024.01.15`) |
| `{{ RawVersion }}` | `major.minor.patch` of the parsed version, without prerelease or build metadata (`2024.1.15`) |
| `{{ Major }}` | Semver major version number |
| `{{ Minor }}` | Semver minor version number |
| `{{ Patch }}` | Semver patch version number |
| `{{ Prerelease }}` | Semver pre-release suffix (e.g., `rc1`) |

## Full example

```yaml
git:
  tag_sort: "-version:creatordate"
  ignore_tags:
    - "nightly*"
    - "legacy-*"
  ignore_tag_prefixes:
    - "internal/"
    - "test-"
  prerelease_suffix: "-rc"
```
