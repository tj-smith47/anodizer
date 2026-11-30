+++
title = "Auto-Tagging"
description = "Automatically create version tags from commit messages"
weight = 1
template = "docs.html"
+++

The `anodizer tag` command reads commit messages for bump directives, finds the latest semver tag, bumps the version, and creates a new tag.

## Usage

```bash
anodizer tag                    # create the tag locally (nothing is pushed)
anodizer tag --push             # push the version-sync bump commit + tag, atomically
anodizer tag --dry-run          # show what would happen
anodizer tag --custom-tag v2.0  # override with specific tag
```

## Pushing (`--push`, `--push-tags-only`)

`anodizer tag` is fully **local** in every configuration — single-crate,
lockstep, `--crate`, and per-crate auto-dispatch alike. The tag and the
version-sync `chore(release): bump …` commit both stay in your clone, so you can
inspect the bump before anything reaches the remote, exactly like `git tag`.
Reaching the remote is always an explicit opt-in:

- **`--push`** pushes the bump commit to the release branch **atomically with
  the tag** (`git push --atomic`) — branch HEAD and tag arrive together or not at
  all, so this mode can never leave an orphan tag (a remote tag whose bump
  commit is absent from the remote branch).
- **`--push-tags-only`** pushes the tags but *not* the bump commit — the
  deferred-branch CI pattern (see the table). This is the one mode that
  deliberately creates a remote tag ahead of its branch, so the branch must be
  fast-forwarded onto the bump commit after publish succeeds.

| Flag | Effect |
|------|--------|
| `--push` | Push the bump commit (branch HEAD) atomically with the tag |
| `--no-push` | Push nothing — the explicit, redundant form of the default (the tags and bump commit stay local) |
| `--push-tags-only` | Push the tags but not the bump commit — the deferred-branch CI pattern: the pipeline is triggered by the tag, and the branch is fast-forwarded onto the bump commit only after publish succeeds. The branch **must** be advanced separately or the tag permanently references a commit missing from every branch |
| `--push-remote <name>` | Plan from and push to `<name>` instead of the release remote (the remote whose URL names the repository `release:` publishes to, else `origin`; see [Monorepo](@/docs/advanced/monorepo.md)) |
| `--push-dry-run` | Create the tag + bump commit locally, but only **print** the `git push` commands `--push` would run instead of executing them |
| `--changelog` | Refresh `CHANGELOG.md` as part of this tag — opt-in; requires a `changelog:` config block |

`tag.push: true` in config is the persistent equivalent of `--push`; the CLI
flags override it per invocation.

### Enrolled `version_files` ride the bump commit

The same bump commit also rewrites any files enrolled under `version_files` —
a Helm `Chart.yaml`, an install doc, a README badge — from the old release
version to the new one, so files that embed the version outside `Cargo.toml`
are tagged together and never drift from the manifest. See
[Version Files](@/docs/general/version-files.md) for enrollment and the
`anodizer check version-files` CI guard.

`version_sync` decides whether a bump commit is made only for a single
crate. A lockstep workspace, and a repository whose crates tag separately
(per-crate tags or `workspaces:`), make the bump commit whatever
`version_sync` says, a bare `tag` and `tag --crate <name>` alike.
A single crate makes it only under `version_sync.enabled: true`. Without it
the tag leaves the enrolled files and the changelog as they are and says so,
in the dry run too:
`version_sync is off for 'app', so the tag leaves docs/install.md and the changelog as they are and makes no bump commit; set version_sync.enabled: true on the crate to rewrite them in the bump commit`.

### Uncommitted edits in a file the bump writes

Before the version writeback writes anything, `anodizer tag` and
`anodizer bump --commit` check every file it would write.
`anodizer tag` writes the manifests, the `Cargo.lock`, the enrolled `version_files` and, with `--changelog`, the changelog.
`anodizer bump --commit` writes the manifests, the `Cargo.lock` and, with `--changelog`, the changelog; it rewrites no `version_files`.
When one of those files holds uncommitted changes, the bump commit would
carry them, so the run stops, writes nothing and names each file with the
state git reports for it (`staged`, `unstaged`, `staged and unstaged`,
`intent-to-add`, `newly staged`, `renamed`, `untracked`, or
`unmerged: a merge conflict`). An enrolled version file git does not track
yet holds your draft, so it is refused as `untracked`, the same as after
`git add`; commit it first. An untracked `Cargo.lock` is not refused: it is
refreshed and left out of the bump commit.

```text
       Error the version writeback would write over uncommitted changes, so nothing was written: Cargo.toml (unstaged); commit or stash them, then run again
```

A file something else changed or staged while the run went on (a hook, a
`cargo` on `PATH`, an editor, a `git add -p`) stops the run before the bump
commit, naming the file as `changed during the run`. The run takes its own
rewrite out of that file and keeps the change: a change on other lines than
the version leaves the file as it was before the run plus that change. What
was staged during the run stays staged with the run's rewrite taken out of
the staged copy too, so after the stop neither `git diff` nor
`git diff --cached` holds the bump. A change on the version line or on a
line next to it (git counts both as touching the run's edit) leaves the
file as it is, and the note says what it holds: the run's version line, the
line from before the run, or that the version line is gone. A staged copy
whose change touches the version line is not kept staged: the index gets
back what it held before the run and the note names the staged blob
(`git cat-file -p <blob>`). The note names one outcome for each file:

```text
the run put back Cargo.toml; undid its rewrite of docs/install.md and kept the change made after it; see `git status`
```

Without a git identity (`user.name` and `user.email`) the bump commit
cannot be made, so the run stops before writing anything with
`git has no committer identity, so the bump commit cannot be made: …; set user.name and user.email, then run again`.

A dry run (`anodizer tag --dry-run`, `anodizer bump --commit --dry-run`)
warns with the refusal the real run would stop on first, goes on with the
preview, and repeats the warning as it ends:

```text
     Warning would stop: the version writeback would write over uncommitted changes, so nothing was written: Cargo.toml (unstaged); commit or stash them, then run again
```

Without `--allow-dirty`, `anodizer bump` stops on any uncommitted change
before it reads the writeback, so its dry run warns with that refusal:

```text
     Warning would stop: working tree has uncommitted changes — commit them or pass --allow-dirty
```

`bump --allow-dirty` lets the run start on a dirty tree, but it does not
cover a file the bump commit would write, and the refusal says so:

```text
       Error the version writeback would write over uncommitted changes, so nothing was written: Cargo.toml (staged and unstaged); commit or stash them, then run again (`--allow-dirty` does not cover a file the writeback writes)
```

`anodizer bump` without `--commit` makes no commit, so it is not refused: it
rewrites the manifests, refreshes `Cargo.lock`, and leaves both modified for
you to commit with your own edits.

Every refusal made before the writeback writes anything (an uncommitted
edit in a file it writes, a dirty tree for `bump`, a missing git identity,
an enrolled version file that is missing or whose `match` selects nothing)
exits `2` with the `anodizer-error-class: deterministic` line, since running
again without a change fails the same way. A dry run stops on a missing
version file or a `match` that selects nothing with the same error, since
its preview reads the same file. `anodizer bump --commit --dry-run` stops
the same way on a refusal its writeback meets (a root `Cargo.toml` with no
`[workspace.package]` table, say) instead of warning and going on. A `cargo update` that fails
after the writeback wrote exits `1`, with the files put back. Every exit
code is listed under [Exit codes](@/docs/reference/cli.md#exit-codes).

### Refreshing `CHANGELOG.md` (`--changelog`)

Pass `--changelog` and the same bump commit also prepends a new
`## [version] - date` section to your `CHANGELOG.md` — rendered by anodizer's
native [changelog engine](@/docs/more/changelog.md) (the same one
`anodizer bump --commit --changelog` uses: conventional commits since the last
tag, grouped and filtered per your `changelog:` config).
The refreshed `CHANGELOG.md` rides the same `chore(release): bump …` commit as
the `Cargo.toml` / `Cargo.lock` bump and any enrolled `version_files`, so the
changelog is tagged atomically with the version and never drifts.

The refresh is **opt-in**: without `--changelog`, `anodizer tag` never touches
`CHANGELOG.md`. A `changelog:` block must also be configured for `--changelog`
to have anything to render:

```yaml
changelog:
  sort: asc
  groups:
    - title: Features
      regexp: "^feat"
      order: 0
    - title: Bug Fixes
      regexp: "^fix"
      order: 1
  filters:
    exclude:
      - "^chore"
      - "^docs"
```

Given the latest tag `v0.1.0`, a `minor` bump, and an existing `CHANGELOG.md`
with a `# Changelog` H1 over prior `## [x.y.z]` sections, `anodizer tag --changelog`
prepends the new section in the bump commit and leaves the prior ones intact:

```text
$ anodizer tag --changelog
...
bundled changelog section for myapp → 0.2.0
new_tag=v0.2.0
old_tag=v0.1.0
```

```markdown
# Changelog

## [0.2.0] - 2026-06-03

### Features

* a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0 add config validation

### Bug Fixes

* e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3 handle empty target list

## [0.1.0] - 2026-05-12
...
```

Omit `--changelog` for a tag that shouldn't touch the changelog — a hotfix tag,
for example. The tag and the `Cargo.toml` / `version_files` bump still happen;
`CHANGELOG.md` is simply left untouched:

```text
$ anodizer tag
...
new_tag=v0.2.1   # CHANGELOG.md unchanged
old_tag=v0.2.0
```

#### A re-run over a section that already exists

When the changelog already holds a section for the version being cut (a
re-run after a failed push, a tag deleted and cut again, a hand-written
section, or curated `[Unreleased]` notes rolled into the version), the run
renders into that section instead of adding a second one:

- a section holding only lines anodizer generated is replaced with the new
  entries;
- a section holding any other text keeps every line; a plain changelog
  gains only the entries it does not list yet, and a keep-a-changelog file
  (curated notes) is left as it is;
- the heading's date is set to today only when the body changes;
- a re-run that changes nothing writes nothing and makes no second bump
  commit.

The heading is found as `## [0.2.0]`, `## [v0.2.0]`, `## 0.2.0` or
`## v0.2.0`, with or without ` - date`. A file with CRLF line endings keeps
them.

To preview or refresh `CHANGELOG.md` outside of tagging, use the standalone
[`anodizer changelog`](@/docs/more/changelog.md) command (`anodizer changelog`
to preview, `--write` to apply).

#### Refresh timing

The refresh is **opt-in** via `--changelog` and only acts when a `changelog:`
block is configured. `tag` and `bump --commit` share one gate, so the same
config governs both:

| Setting | Effect on the bump commit's `CHANGELOG.md` refresh |
|---------|----------------------------------------------------|
| no `--changelog` flag | **No refresh** (default) — `CHANGELOG.md` untouched |
| `anodizer tag --changelog`, `changelog:` present | **Refreshes** |
| `--changelog` but no `changelog:` block | **No refresh**, and a run that cuts a tag (or `bump --commit`) warns with the first line below |
| `--changelog` but `changelog: { skip: true }` | **No refresh**: `skip: true` overrides the flag for both `tag` and `bump --commit`, which warn with the second line below |

`tag` prints the warning only on a run that cuts a tag, just before the bump
commit; a run that cuts nothing prints its skip line alone.

```text
Warning --changelog renders no changelog: the config has no changelog: block; add one to write CHANGELOG.md in the bump commit
Warning --changelog renders no changelog: changelog.skip is true; remove it to write CHANGELOG.md in the bump commit
```

#### Config modes

The refresh follows the same per-mode file placement as the bump itself:

- **Single-crate** — one root `CHANGELOG.md` at the repo root.
- **Lockstep** — `[workspace.package].version` in the root `Cargo.toml`,
  inherited by every configured crate, and no `workspaces:` block: one shared
  version, tagged once per tag family, and one flat section per release. The
  version source decides the shape, never the tag prefixes alone; the
  [version-source table](@/docs/advanced/monorepo.md#workspace-shapes) lists
  every combination.
- **Flat-aggregate** — a flat `crates:` list whose members all share one
  `tag_template` prefix: treated exactly like lockstep — one shared `v*` tag,
  one flat section — even though each crate carries its own `[package].version`.
  All members must agree on `[package].version` (the
  [coherence rule](@/docs/more/changelog.md#package-version-agreement-across-members));
  a divergence errors before tagging.
- **Multi-track (per-crate)** — crates with distinct tag prefixes: only the
  crates this tag actually bumps get their `CHANGELOG.md` refreshed, each
  against its own version, tag, and commit range.

`--push-dry-run` vs `--dry-run`: `--dry-run` previews the whole run, touching
nothing (no bump commit, no tag, no push). `--push-dry-run` is narrower — it
still creates the tag and the version-sync bump commit **locally**, then prints
the `git push …` commands the push step would run, and runs none of them.
Use it to confirm exactly which refs `--push` would publish (and to which
remote) before you commit to the push; combine with `--dry-run` to preview the
tagging too.

A non-fast-forward rejection is the most likely `--push` failure (someone
pushed to the release branch after your checkout). Because the push is atomic,
neither the branch nor the tag arrives when it's rejected, and the error names
the stale ref and tells you to pull/rebase and re-run.

## Commit message directives

Include these tokens in your commit messages to control version bumps:

| Token | Effect |
|-------|--------|
| `#major` | Major version bump (1.0.0 → 2.0.0) |
| `#minor` | Minor version bump (1.0.0 → 1.1.0) |
| `#patch` | Patch version bump (1.0.0 → 1.0.1) |
| `#none` | Skip tagging |

### Resolution order

When more than one signal appears in a commit range, anodizer resolves the bump
in this order (highest precedence first):

| # | Signal | Beats | Notes |
|---|--------|-------|-------|
| 1 | Explicit token `#major` > `#minor` > `#patch` | everything | Literal operator intent; the pre-1.0 demotion below does not lower it. |
| 2 | `#none` | conventional marker, `default_bump` | Operator intent too: anywhere in the range it holds every inferred bump, so commits can be pushed without releasing. Only an explicit token outranks it. |
| 3 | Conventional marker — `feat!`/`BREAKING CHANGE` → major, `feat` → minor, `fix`/`perf`/`revert` → patch | `default_bump` | `chore`/`docs`/`style`/`refactor`/`test`/`build`/`ci` are not release-worthy and contribute nothing. |
| 4 | `default_bump` | — | Used when nothing above matched. Default `none`. |

Tokens are read from commit subjects only, as whole words; a body that
mentions one in prose carries no token. A subject that merely mentions `#none`
— a commit that changes how the marker is handled, say — vetoes the range all
the same; release it by putting `#minor` (or `#patch`) in the subject of a
later commit, which outranks the veto. A `BREAKING CHANGE` footer in the body
is read, the way `anodizer bump` reads it.

`anodizer bump` with no level reads every layer of this table the way
`anodizer tag` does, for the tagging unit that moves each crate:

| Input | Read as `tag` reads it |
|---|---|
| the previous tag | the unit's tag family, the release remote's tags deciding |
| the commit window | the commits since that tag touching the unit's crates; a lockstep workspace, a config with no `crates:` block and a crate at `path: .` read the config's directory, which is every commit when that directory is the top of the repository (so an empty `git commit --allow-empty -m "chore: release #minor"` counts), and the commits touching it when the config sits in a subdirectory |
| `branch_history` | the same setting |
| the layers above | tokens, the `#none` veto, Conventional Commits, `default_bump` (or `--default-bump`, on both commands) |
| the [pre-1.0 demotion](#pre-1-0-demotion) | from the higher major of the previous tag and the manifest |

```bash
$ anodizer tag --dry-run                  # the bump tag would cut
$ anodizer bump --dry-run --output json   # the same level per crate, with its reason
```

### When nothing is cut

A run that cuts no tag still exits 0 and prints `new_tag=`, `old_tag=` and
`part=none` on stdout (a per-crate run prints `anodizer-output crates=[]`
and `anodizer-output versions={}`). On stderr it prints one line saying why,
at the default level (`--quiet` hides it):

```text
skipped tag — 9e5e5c4 "ci: pin the runner image #none" carries #none, which holds back the patch release 3 commits since v0.1.0 ask for ("fix: c", "fix: b" and "fix: a"); to release, push a commit carrying #patch, #minor or #major, or pass --version
skipped tag — no release-worthy commit among 1 commit since v0.1.0, default_bump is none, and Cargo.toml is not ahead of v0.1.0
skipped tag — no changes since v0.1.0
skipped tag — branch 'master' is not a release branch (release_branches: main)
```

The first line is the none-token veto: it names each commit whose subject
carries the token, the bump the commits below it asked for, and how to
release anyway. When the commits asked for nothing it says so instead
(`… carries #none, and no commit since v0.1.0 asks for a release`). Each
line spells the tokens the `tag:` block sets. A per-crate run prints one
line per crate it leaves untagged, naming the crate
(`skipped tag for crate 'core' — no changes since core-v0.1.0`), and its
remedy is `--crate core --version`. `anodizer bump` gives the same veto
reason in its Reason column, and `anodizer preflight --verbose` gives it when it
plans the next version.

A squash-merged pull request is read by its title alone unless
`changelog.expand_squash_merges: true` is set. With it, the PR counts as
every commit it squashed: each body bullet whose text is a conventional
subject (`* fix: … (#41)`) is read as a subject of its own, for tokens and for
the conventional layer alike, so a `fix:` or a `#minor` that only lived on the
branch still releases. The changelog expands the same bullets into
[one entry each](@/docs/more/changelog.md#squash-merged-pull-requests).

With `default_bump: none` (the default) a range of only chore/docs/ci commits
produces **no** release — the conventional-commit contract. Set
`default_bump: patch` (or `minor`) to cut a release on every range regardless of
commit type.

### Pre-1.0 demotion

While the current major version is `0` the public API is unstable, so a
*conventional* breaking change need not force `1.0.0`. Two opt-in toggles
(SemVer "major version zero", mirroring release-please) lower an **inferred**
bump:

| Field | Effect while major is `0` | Default |
|-------|---------------------------|---------|
| `bump_minor_pre_major` | conventional major (`feat!`/`BREAKING CHANGE`) → minor (`0.5.0` → `0.6.0`) | `false` |
| `bump_patch_for_minor_pre_major` | conventional minor (`feat`) → patch (`0.5.0` → `0.5.1`) | `false` |

The two axes are independent (no cascade). They apply **only** to bumps inferred
from the conventional layer or the `default_bump` fallback — an explicit
`#major`/`#minor` token, a `custom_tag`, or a manually-ahead `Cargo.toml`
version is literal intent and always wins. Both toggles are inert once a tag
reaches `1.x`. Reaching `1.0.0` is therefore a deliberate act: a `#major` token,
a `custom_tag`, or a manifest bump.

## Config

```yaml
tag:
  default_bump: none         # none (default) | patch | minor | major
  bump_minor_pre_major: true # pre-1.0: breaking → minor, not 1.0.0
  tag_prefix: "v"
  initial_version: "0.1.0"
  release_branches:
    - "main"
    - "release/.*"
  branch_history: last       # last | full
  tag_context: repo          # repo | branch
```

## Tag config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `default_bump` | string | `none` | Bump when a range has no `#` token and no conventional marker. `none` = chore/docs/ci-only ranges no-op (conventional-commit contract); `patch`/`minor` = release every range |
| `bump_minor_pre_major` | bool | `false` | While major is `0`, demote a conventional breaking change to a minor bump (`0.5.0` → `0.6.0`) |
| `bump_patch_for_minor_pre_major` | bool | `false` | While major is `0`, demote a conventional `feat` to a patch bump (`0.5.0` → `0.5.1`) |
| `tag_prefix` | string | `v` | Prefix added to tags |
| `initial_version` | string | `0.1.0` | Starting version when no tags exist |
| `release_branches` | list | `["master", "main"]` | Branch patterns that trigger tags |
| `custom_tag` | string | none | Override all bump logic |
| `tag_context` | string | `repo` | Scope: `repo` or `branch` |
| `branch_history` | string | `last` | How many commits to scan: `last`, `full` |
| `prerelease` | bool | `false` | Enable prerelease mode |
| `prerelease_suffix` | string | `beta` | Prerelease suffix |
| `force_without_changes` | bool | `false` | Tag even without new commits. Applies to every tagging unit: a single crate, the lockstep workspace, each crate or group of the per-crate loop, `tag --crate`, and the level `bump` infers |
| `major_string_token` | string | `#major` | Custom major bump trigger |
| `minor_string_token` | string | `#minor` | Custom minor bump trigger |
| `patch_string_token` | string | `#patch` | Custom patch bump trigger |
| `none_string_token` | string | `#none` | Custom skip trigger |
| `git_api_tagging` | bool | `false` | Create the tag through the GitHub API instead of the git CLI when pushing. Not supported when crates tag on their own (per-crate tags or `workspaces:`), the bare `tag` and `tag --crate <name>` alike: both cut through the per-crate engine, whose atomic branch and multi-tag push has no API equivalent, and the run is refused |
| `push` | bool | `false` | Also push the version-sync bump commit atomically with the tag (CLI `--push` / `--no-push` override) |
| `sign` | bool | `false` | Create the version tag as a signed annotated tag (`git tag -s`) instead of unsigned (`git tag -a`). Key/method come from git config (`user.signingkey`, `gpg.format` — GPG or SSH). CLI `--sign` / `--no-sign` override. See below |
| `skip_ci_on_bump` | bool | `false` | Append `[skip ci]` to the bump commit subject. Only safe with a `workflow_run`-triggered release (see below) |

## Version source of truth

The bumped version comes from the latest git tag. Given a
`patch` bump and the latest tag `v0.3.4`, the result is `v0.3.5` — regardless
of what `Cargo.toml` currently says.

The manifest version (the crate's `[package].version`, or
`[workspace.package].version` in a lockstep workspace) is read whether or
not `version_sync` is enabled, in three places:

| Where | Effect |
|---|---|
| a version strictly greater than the bumped one | the manifest wins and no further bump is applied, which keeps a manual pre-bump (`version = "2.0.0"` committed ahead of a major release) from being downgraded to `v1.1.0`; a manifest ahead of the last tag is a release signal on its own |
| the first tag of a family that has none | the manifest version is the first tag when it is above `initial_version`, so an untagged crate at `1.2.0` is first tagged `v1.2.0` |
| the [pre-1.0 demotion](#pre-1-0-demotion) | it reads the higher major of the previous tag and the manifest, so an untagged crate at `1.2.0` is not demoted |

A first tag has no previous tag to bump from, so `tag` prints `old_tag=`
and `part=initial` on stdout, and `bump --dry-run` previews the same version
at the level `initial`, with a Reason that starts `no tag yet, so the first
tag is 1.2.0 (the Cargo.toml version, ahead of initial_version)`.

`part=` on stdout says how the cut's version was chosen. `bump --dry-run`
shows the same word in its level column:

| `part=` | The version came from |
|---|---|
| `major`, `minor`, `patch` | the previous tag bumped by that level |
| `initial` | no previous tag: the family's first tag |
| `custom` | `--version`, or `tag.custom_tag` |
| `manifest` | a manifest version ahead of the tag the bump would cut |
| `none` | nothing is cut |

The bump commit writes the new version into the manifest, the enrolled
`version_files` and, under `--changelog`, the changelog.
`version_sync` decides whether a bump commit is made only for a single
crate. A lockstep workspace, and a repository whose crates tag separately
(per-crate tags or `workspaces:`), make the bump commit whatever
`version_sync` says, a bare `tag` and `tag --crate <name>` alike.

### Which tags count as versions

A tag is read as its family's prefix followed by a version, with the rules of
the semver library GoReleaser uses: a major, minor or patch part written with
leading zeros is ordered without them, a missing minor or patch part is `0`,
and a numeric prerelease part with a leading zero is refused. A release made
from an existing tag keeps the tag's own spelling: `{{ Tag }}` is the tag, and
`{{ Version }}` is the tag's text after its prefix, as GoReleaser sets it.
`{{ RawVersion }}`, `{{ Major }}`, `{{ Minor }}` and `{{ Patch }}` are the parsed
numbers. A bump writes the new tag in the normalized form:

| Tag | Ordered as | `{{ Version }}` | After a `patch` bump |
|-----|------------|-----------------|----------------------|
| `v2024.02.03` | `2024.2.3` | `2024.02.03` | `v2024.2.4` |
| `v1.2` | `1.2.0` | `1.2` | `v1.2.1` |
| `v1.3.0-rc.01` | not a version (a prerelease part has a leading zero) | | ignored |
| `vendor-v9.0.0` | not a tag of the `v` family | | ignored |

Two tags of one version that differ only in build metadata (`v1.2.3` and
`v1.2.3+b`) are ranked the same way by every command: the tag without build
metadata is the newest, whatever `git.tag_sort` or `git.prerelease_suffix`
says.

## Workspace-aware tagging

Tag individual crates in a workspace:

```bash
anodizer tag --crate my-crate
```

Each crate has its own `tag_template` (e.g., `my-crate-v{{ Version }}`) used
for both tag discovery (finding the latest `my-crate-v*` tag) and tag
creation. Distinct prefixes keep workspaces independent — `my-core-v0.5.0` and
`my-cli-v1.2.0` can coexist without collision (the multi-track shape).

A bare `anodizer tag` (no `--crate`) groups a flat `crates:` list **by
extracted `tag_template` prefix**: every subset of crates sharing one prefix
(e.g. all `v{{ Version }}`) bumps together and creates **one shared tag** for
that prefix — the aggregate shape, treated like lockstep — while crates with a
unique (or no extractable) prefix stay independent tracks. Crates that inherit
`[workspace.package].version` (`version.workspace = true`) are one group
whatever their prefixes, since one field carries all their versions. When the whole list
shares a single prefix this is the flat-aggregate shape. Each aggregate's
members must agree on `[package].version` first; a divergence
errors before any tag is created (see the
[coherence rule](@/docs/more/changelog.md#package-version-agreement-across-members)).

The bump commit of a per-crate tag updates that crate's `Cargo.toml`
version (and any intra-workspace `path + version` dependency specs that
reference it), and the tag points at that commit so `cargo publish` reads
the right version.

That commit also heals every other internal `path + version` minimum in the
workspace against the path crate's post-bump version, so a crate this run does
not release cannot leave a stale minimum behind — see
[Monorepo → version_sync](@/docs/advanced/monorepo.md#version-sync).

### Mixed configs (`crates:` alongside `workspaces:`)

A config can declare both top-level `crates:` entries and `workspaces:`
groups:

```yaml
crates:
  - name: alpha
    path: crates/alpha
    tag_template: "v{{ Version }}"
  - name: beta
    path: crates/beta
    tag_template: "v{{ Version }}"
workspaces:
  - name: tools
    crates:
      - name: gamma
        path: tools/gamma
        tag_template: "gamma-v{{ Version }}"
```

A bare `anodizer tag` groups this shape as follows:

- Each `workspaces:` entry is one lockstep group (its crates bump and tag as
  a unit).
- Top-level crates are grouped **by extracted `tag_template` prefix**: every
  subset sharing one prefix (`alpha` + `beta` above, both `v*`) joins as
  **one aggregate group** — one shared tag per release, exactly like the
  [flat-aggregate shape](#workspace-aware-tagging). Each aggregate's members
  must agree on `[package].version`; a divergence errors before any tag is
  created.
- Top-level crates with a unique (or no extractable) prefix stay independent
  singleton tracks.

```bash
$ anodizer tag --push --dry-run   # feat on alpha + fix on beta, prev tag v0.1.0
   • running auto-tag (per-crate) (dry-run)
   • (dry-run) would push branch 'master' + tags [v0.2.0] to 'origin' atomically
anodizer-output crates=["alpha","beta"]
anodizer-output versions={"alpha":"0.2.0","beta":"0.2.0"}
```

A bare `anodizer tag --dry-run` (no `--push`) prints the same
`anodizer-output` lines with no push line — the tags would be created locally.

One shared `v0.2.0` tag covers both members, so `v0.2.0` and `v0.1.1` never
both appear in the same namespace.

**First-ever tags.** Change detection includes every crate that has no tag
matching its `tag_template` yet. In a repo that adds a mixed config (or adds
new top-level crates to one), the next release-worthy push therefore cuts a
FIRST tag for each not-yet-tagged track — expect one release per new track on
the first run after the upgrade. A track's first tag starts from the crate's
own `[package].version` (the Cargo-ahead guard, same as lockstep), falling
back to `tag.initial_version` when the manifest carries no literal version.

**Push behavior is uniform across modes.** Every dispatch shape — single,
lockstep, `--crate`, and per-crate auto-dispatch — is fully **local** by
default: a bare `anodizer tag` creates the tags and bump commit in your clone
and pushes nothing. Pass `--push` (or set `tag.push: true`) to push the bump
commit and every tag atomically, or `--push-tags-only` for the deferred-branch
CI pattern. Tags push to the release remote: the remote whose URL names the
repository `release:` publishes to, else `origin`. Use `--push-remote <name>`
to target another remote.

### `[skip ci]` on the bump commit (`skip_ci_on_bump`)

By default the version-sync bump commit's subject does **not** carry
`[skip ci]`. The bump commit becomes the tag's target, and GitHub suppresses
**both** the master-push CI re-run **and** any `on: push: tags:` release
trigger when the tag target's message contains `[skip ci]`. Marking it would
silently skip a tag-push-triggered release.

The trade-off depends on how your release workflow is triggered:

| Release trigger | `skip_ci_on_bump` | Why |
|---|---|---|
| `on: push: tags:` (GoReleaser-style) | **off** (default) | `[skip ci]` would suppress the tag-push trigger and the release never fires |
| `on: workflow_run:` (decoupled) | may be **on** | The release is triggered by the completed CI run, and the tag push triggers nothing, so `[skip ci]` only skips the redundant master-push CI re-run (which is already crate-gated and harmless) |

```yaml
tag:
  skip_ci_on_bump: true   # only with a workflow_run-triggered release
```

If left off, the bump commit's master push triggers a normal CI re-run; that
run's auto-tag job no-ops because no new release-worthy commits exist since the
freshly created tag (the conventional-commit gate in bump detection). See
[Release workflow patterns](@/docs/ci/release-workflows.md) for the two
trigger styles.

### Signed tags (`sign`)

Set `tag.sign: true` and anodizer signs the version tag, creating it with
`git tag -s` (a cryptographically signed annotated tag) instead of the default
unsigned `git tag -a`. The signing key and method come entirely from your git
configuration — `user.signingkey` and `gpg.format` — so both GPG and SSH
signing work with no anodizer-specific key setup:

```yaml
tag:
  sign: true
```

```bash
# GPG signing (git default gpg.format)
git config user.signingkey <KEY_ID>

# or SSH signing
git config gpg.format ssh
git config user.signingkey ~/.ssh/id_ed25519.pub
```

Signing is workspace-global: every tag anodizer cuts is signed in single-crate,
lockstep, and per-crate modes alike. The CLI overrides config per invocation —
`--sign` forces a signed tag and `--no-sign` forces an unsigned one:

```bash
anodizer tag --sign      # sign this tag even if tag.sign is unset
anodizer tag --no-sign   # unsigned tag even if tag.sign: true in config
```

Signing is mutually exclusive with `git_api_tagging: true` on a pushed tag. The
GitHub API creates the tag object on the remote, where your local GPG/SSH key
cannot sign it, so anodizer fails on that combination and never pushes an
unsigned tag. Signing works with local tagging and with `--push-tags-only`
(both cut the tag locally before any push); drop `git_api_tagging` to sign a
pushed tag.

## GitHub Actions: single-crate repo

```yaml
# not an anodizer config
- uses: tj-smith47/anodizer-action@v1
  with:
    args: tag --push
  env:
    GITHUB_TOKEN: ${{ secrets.GH_PAT }}     # PAT, not GITHUB_TOKEN
```

Use a PAT (not `GITHUB_TOKEN`) when pushing tags, so tag-scoped workflows
like `release.yml` fire on the resulting push. `GITHUB_TOKEN`-authored pushes
never trigger downstream workflows.

## GitHub Actions: monorepo loop

For multi-crate workspaces, tag each crate independently so each gets its
own `release.yml` run:

```yaml
# not an anodizer config
- uses: tj-smith47/anodizer-action@v1
  with:
    install-only: true

- name: Auto-tag all workspaces
  env:
    GITHUB_TOKEN: ${{ secrets.GH_PAT }}
  run: |
    for crate in my-core my-cli my-operator my-plugin; do
      echo "--- tagging $crate ---"
      # --push pushes each crate's version_sync bump commit atomically with its
      # tag, so tagged commits are never orphaned from master and the manual
      # `git push origin HEAD` below is unnecessary.
      if anodizer tag --crate "$crate" --push; then
        echo "::notice::$crate: tagged"
      else
        echo "::warning::$crate: skipped or failed"
      fi
    done
```

See [GitHub Actions](@/docs/ci/github-actions.md) for the surrounding workflow.

## Dry run

Preview what would happen without actually tagging:

```bash
anodizer tag --dry-run                      # single-crate repo
anodizer tag --crate my-core --dry-run      # specific crate in a workspace
```

## Override the bump

```bash
anodizer tag --default-bump minor           # override config default
anodizer tag --custom-tag v2.0.0            # skip bump logic entirely
```

## Roll back a poisoned tag

When a downstream release fails on a freshly-tagged commit, the operator is
left with a tag pointing at a bumped-but-broken commit. The reverse direction
of `anodizer tag` is `anodizer tag rollback`:

```bash
anodizer tag rollback "$GITHUB_SHA"       # delete tags at SHA + revert the bump
anodizer tag rollback --dry-run HEAD       # preview without mutation
```

This never runs automatically: a failed `anodizer release` leaves the tag
exactly where it is under [`on_failure: hold`](@/docs/advanced/release-resilience.md#release-on-failure)
— the only accepted behavior. Recovering a step failure is
[re-running the identical release command](@/docs/advanced/release-resilience.md#convergent-re-run). Reach for `tag rollback` only when you have decided a
release should not exist at all. See
[Release resilience — Recovering a poisoned tag](@/docs/advanced/release-resilience.md#poisoned-tag-recovery-with-tag-rollback)
for the full flag matrix (`--scope`, `--mode`, `--branch`, `--no-push`) and
the publisher-unwind step it also performs.
