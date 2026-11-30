+++
title = "Monorepo Support"
description = "Release multiple crates from a single repository"
weight = 2
template = "docs.html"
+++

Anodizer supports Cargo workspaces with independent release cadences per crate. There are two layers: **crates** (always present) and **workspaces** (for larger monorepos that need per-workspace changelogs, skip lists, and release configs).

## Workspace shapes

anodizer classifies a repo into one of four shapes from its config + Cargo
metadata, and tagging / changelog behavior follows from the shape. You only set
the config signal:

| Shape | Config signal | Tag behavior | Changelog shape |
|-------|---------------|--------------|-----------------|
| **Single** | one crate, or no config | one `v*` tag | one flat section |
| **Lockstep** | `[workspace.package].version` in root `Cargo.toml`, every configured crate inherits it, and no `workspaces:` block | the shared version, tagged once per tag family the `crates:` templates name (`v0.2.0`, and `tools-v0.2.0` for a `tools-v` crate); on a release repository the families share, only the release owner's family takes latest ([GitHub Releases](@/docs/publish/github.md#several-tag-families-in-one-repository)) | one flat section |
| **Lockstep, `crates:` with no `tag_template`** | `[workspace.package].version` plus a `crates:` list whose members omit `tag_template` | one shared `v*` tag — the family is [derived](@/docs/advanced/monorepo.md#crate-level-defaults) from the lockstep signal, so `anodizer tag` cuts one `v1.2.3` for the whole family | one flat section |
| **Flat-aggregate** | flat `crates:` list, every `tag_template` resolves to the **same** prefix, per-crate `[package].version` | one shared `v*` tag | one flat section |
| **Multi-track** | distinct tag prefixes (`core-v`, `cli-v`) in a `workspaces:` block, or in a flat `crates:` list where at least one crate writes its own `[package].version` (or the root `Cargo.toml` has no `[workspace.package].version`) | per-crate tags | `### <crate>` subsection per track |

Lockstep and flat-aggregate ship the whole workspace under one version; the
multi-track shape lets each crate release on its own cadence.

The shape comes from where each crate's version is written, never from the tag
prefixes alone. A crate's version source is `[workspace.package].version` when
its `Cargo.toml` says `version.workspace = true`, and its own `[package]
version` otherwise. `anodizer tag` never rewrites a crate's own `version` to
the shared one:

| Version sources | Tag prefixes | `anodizer tag` |
|---|---|---|
| every crate inherits, no `workspaces:` | any | bumps `[workspace.package].version` and tags every family at it |
| every crate writes its own | one shared prefix | one tag; the crates must agree on the version |
| every crate writes its own | distinct | bumps and tags each crate in its own family |
| one crate inherits, the others write their own | one shared prefix | refused: one tag can't carry two versions |
| one crate inherits, the others write their own | distinct | the inheriting crate's bump moves `[workspace.package].version`; the others keep theirs |
| several crates inherit, in one flat `crates:` list | distinct | they are one release group: a bare `tag` bumps them together, `--crate` on one of them is refused |
| several crates inherit, in different `workspaces:` groups | distinct | refused before any tag exists, in a dry run too: a bump of one would move the others' version with no tag |

For the last row, `anodizer check config` warns about each such crate, and the
refusal names the remedy:

```text
$ anodizer tag
   • running auto-tag (per-crate)
       Error cannot tag crate 'core' at 0.1.1: core/Cargo.toml takes its version from [workspace.package].version (0.1.0) in Cargo.toml through `version.workspace = true`, and so does crate 'app', so a tag of this crate alone would move crate 'app''s version with no tag of its own; list them in one `workspaces:` group to tag them together, or write the crate's own `version = "0.1.0"` in core/Cargo.toml
```

A config in a crate's own directory whose `Cargo.toml` takes
`[workspace.package].version` from a Cargo workspace root above it cannot
move that version: the writeback reads the manifests under the config's
directory, and the shared field lives above it. `anodizer tag` and
`anodizer bump` refuse the crate before anything is written, and `anodizer
check config` warns with the same text. The crate's manifest is named from
the config's directory, and the workspace manifest above it by its whole
path (here the Cargo workspace root is `/home/me/work`, the config is in
`/home/me/work/crates/x`):

```text
$ anodizer check config
   • validating configuration
     Warning cannot tag or bump crate 'x': Cargo.toml takes its version from [workspace.package].version (1.0.0) in /home/me/work/Cargo.toml through `version.workspace = true`, so a bump of this crate alone cannot change the version cargo builds; write the crate's own `version = "1.0.0"` in Cargo.toml
```

Move the config to the workspace root, with each crate's `path:` relative to
it, to release the crates from the shared version.

A lockstep bump plans the shared version from the first family's tags and
cuts every other family at it. When another family already holds that
version or a higher one, `anodizer tag` stops before it writes anything, dry
run included, and so does `anodizer preflight`; `anodizer check config` warns
about the same family, read the same way:

```text
$ anodizer tag
   • running auto-tag
       Error cannot tag version 0.2.0: tag family 'tools-v{{ Version }}' already holds tools-v0.3.0; set [workspace.package].version above 0.3.0, or pass --version
```

A family's newest tag is its highest version tag, a prerelease included,
whatever `git.tag_sort` says, read from this clone's tags and the release
remote's together. `anodizer tag`, `anodizer check config`, `anodizer
preflight`, the release's `make_latest` and `anodizer promote` all read it
this way, so they give one answer. A clone that has not fetched the newer tag
is refused too, and the line says so: `already holds tools-v0.3.0 on the
remote, which this clone has not fetched (git fetch --tags)`.

The remote's tags decide, as they decide the tag a bump starts from. A tag
only this clone holds was deleted on the remote for a re-cut, or never
pushed, so it does not count and does not refuse the bump; `anodizer tag`,
`anodizer preflight` and `anodizer check config` name it in one warning:

```text
tag family 'tools-v{{ Version }}' holds tools-v0.2.0 in this clone only, not on the remote; the remote's tags decide the shared version, so it is not counted; if it was withdrawn on the remote, delete it here with git tag -d tools-v0.2.0
```

A tag of the planned version itself at HEAD is the tag the run would cut, so
a run that makes no bump commit reuses it without the warning; a run that
makes a bump commit still names it.

The release remote is the remote whose URL names the repository the release
publishes to (the `github`, `gitlab` or `gitea` block of `release:`), as
written or as git's `url.<base>.insteadOf` expands it, with `origin` first
when several name it. When `release:` names no repository, or no remote
names it, the release remote is `origin`, the remote the release infers its
repository from. `anodizer tag --push-remote <name>` plans from and pushes
to `<name>` instead.

```yaml
release:
  github: { owner: acme, name: widget }   # the remote whose URL is acme/widget
```

```text
$ git remote -v
origin    https://github.com/me/widget-fork.git (fetch)
upstream  https://github.com/acme/widget.git (fetch)
```

Here `upstream` is the release remote: `anodizer tag` plans from its tags and
pushes to it, and `check config`, preflight, `make_latest` and `promote`
read its tags.

A remote is matched by its host and its `owner/name`. The owner may carry
the forge's base path (`git/acme` for `https://corp.example/git/`), and an
ssh remote whose host is no forge anodizer knows (an ssh config `Host`
alias such as `git@work:acme/widget.git`) is matched by `owner/name` alone.
When no remote names the repository, `origin` stands in and one warning
says so (at verbose level on a release rehearsal); a clone with no `origin`
reads its own tags and prints nothing:

```text
no remote names the release repository acme/widget (github.com), so tags are read from 'origin'; add a remote for the repository, or name it with `anodizer tag --push-remote <remote>`
```

Each run lists a remote once, however many readers ask. A listing that does
not answer within 30 seconds on a `--dry-run`, `--snapshot` or `--nightly`
run off a terminal, or 5 minutes otherwise, counts as unlistable, and an ssh
listing never waits on a password or host-key prompt (`BatchMode=yes`)
unless anodizer holds the terminal.

When the remote cannot be listed, a real `anodizer tag` or `anodizer bump`
retries the listing three more times, 4, 8 and 16 seconds apart, each retry
limited to 30 seconds, and then stops before it writes anything, with exit
1. Off a terminal that takes at most 5 minutes for the first listing plus
28 seconds of waits and 3 × 30 seconds, about 7 minutes. A remote that
refuses for good (access refused, or no repository at the address) is not
asked again: the run stops at its first answer. The error names the way on
without the remote: `tag` takes another remote with `--push-remote`, and
`bump` reads no remote when it is given the level or the version:

```text
could not list tags on remote 'origin' (…); nothing was written, since a tag only the remote holds would not be counted and a tag deleted there would be; fix the access or the remote's URL, name a remote that answers with --push-remote <name>, or preview with --dry-run
could not list tags on remote 'origin' (…); nothing was written, since a tag only the remote holds would not be counted and a tag deleted there would be; fix the access or the remote's URL, name the level or the version (anodizer bump patch, anodizer bump 1.2.3), which reads no remote, or preview with --dry-run
```

A remote that does not answer ends the line with `run again once the
remote answers` in place of `fix the access or the remote's URL`.

`tag --dry-run`, `bump --dry-run`, preflight and every release run read the clone's
own tags instead and say so once. A release run with `--snapshot`,
`--dry-run` or `--nightly` prints the line only under `-v`, so an offline
machine does not change its output:

```text
could not list tags on remote 'origin' (…); tags are read from this clone alone, so a tag only the remote holds is not counted and a tag deleted on the remote still is
```

A `workspaces:` group whose crates take the one version refuses `--version`,
so its line names only the version to raise:

```text
$ anodizer tag
   • running auto-tag (per-crate)
       Error cannot tag version 0.2.0: tag family 'tools-v{{ Version }}' already holds tools-v0.3.0; set [workspace.package].version above 0.3.0
```

`anodizer release` reads the same rule from the tag: a tag made by hand for
an inheriting crate, whose version is not the `[workspace.package].version`
its `Cargo.toml` builds, is refused before any stage runs, dry run included.
A dry run from such a tag behind HEAD goes on: it warns with the same line
ending in `a real release would stop here.` and repeats it in its Summary.
The remedy names the tagged version and every other crate that takes the
shared version, read from the whole config, so `--crate` and `--workspace`
name the same crates:

```text
$ anodizer release --crate core --dry-run
       Error cannot release crate 'core' at 0.1.1 from tag core-v0.1.1: tag core-v0.1.1 does not carry [workspace.package].version 0.1.0 in Cargo.toml, which core/Cargo.toml builds through `version.workspace = true`; set [workspace.package].version to 0.1.1 (it moves crate 'app''s version too), or release the tag carrying 0.1.0
```

See
[Changelog → Workspace shapes](@/docs/more/changelog.md#workspace-shapes-at-a-glance)
for the changelog side, including the flat-aggregate
[coherence rule](@/docs/more/changelog.md#package-version-agreement-across-members)
(all members of a shared-prefix list must agree on `[package].version`).

### A layout cargo refuses

The Cargo workspace a crate belongs to is the one `cargo metadata` reads for
its manifest. When cargo refuses the layout (a `members` entry that names no
package, a package below a workspace that does not list it, a
`package.workspace` that names no workspace, an inherited version the root
does not define), `anodizer tag`, `anodizer bump`, `anodizer release` and
`anodizer check config` stop before anything is written. The line names the
manifest, the command to run to see the same answer, and quotes cargo (here a
lockstep workspace at `/home/me/work/repo` whose `members` lists a `gone`
directory that does not exist):

```text
$ anodizer tag
       Error cannot tag crate 'a'
  caused by: cargo cannot read the Cargo workspace of a/Cargo.toml (`cargo metadata --no-deps --offline --format-version 1 --manifest-path a/Cargo.toml`):
error: failed to load manifest for workspace member `/home/me/work/repo/gone`
referenced by workspace at `/home/me/work/repo/Cargo.toml`

Caused by:
  failed to read `/home/me/work/repo/gone/Cargo.toml`

Caused by:
  No such file or directory (os error 2)
anodizer-error-class: deterministic
```

Fix the layout until `cargo metadata` reads it, then run the command again.

## Crate-level defaults

`CrateConfig.tag_template` is optional. Anodizer resolves each crate's
effective tag family — the template `anodizer tag` creates under and every
other command (`release`, `bump`, `changelog`, `docker promote`,
`tag rollback`, `resolve-tag`) scans under — with this precedence, first
rung that applies wins:

```
1. crate's own tag_template
2. defaults.crates.tag_template
3. derived from tag.tag_prefix            →  "<tag_prefix>{{ Version }}"
4. derived from a Cargo lockstep workspace →  "v{{ Version }}"
5. built-in fallback                       →  "<name>-v{{ Version }}"
```

Rung 1 — the crate says so:

```yaml
crates:
  - { name: core, path: crates/core, tag_template: "core-v{{ Version }}" }   # → core-v1.2.3
```

Rung 2 — one default for the whole list:

```yaml
defaults:
  crates:
    tag_template: "v{{ Version }}"

crates:
  - { name: core, path: crates/core }   # → v1.2.3
  - { name: cli, path: crates/cli }     # → v1.2.3
```

Rung 3 — a repo-level `tag.tag_prefix` names the family every crate that
omits `tag_template` releases under:

```yaml
tag:
  tag_prefix: "rel-"

crates:
  - { name: core, path: crates/core }   # → rel-1.2.3
  - { name: cli, path: crates/cli }     # → rel-1.2.3
```

Rung 4 — a Cargo lockstep workspace (root `Cargo.toml` declares
`[workspace.package].version`) releases under one `v*` tag, so its crates
need no template at all:

```toml
# Cargo.toml
[workspace.package]
version = "1.2.3"
```

```yaml
crates:
  - { name: core, path: crates/core }   # → v1.2.3
  - { name: cli, path: crates/cli }     # → v1.2.3
```

Rung 5 — nothing above applies (independent `[package].version`s, no
`tag.tag_prefix`): each crate is its own track under `<name>-v`:

```yaml
crates:
  - { name: core, path: crates/core }   # → core-v1.2.3
  - { name: cli, path: crates/cli }     # → cli-v0.4.0
```

Rungs 3 and 4 never fire for a config with a `workspaces:` list — that block
declares several release tracks, and each track's crates fall through to
their own `tag_template` or the `<name>-v` convention. Under `-v`,
`anodizer` prints `derived tag family '<template>' for crates omitting
tag_template` whenever rung 3 or 4 filled a crate.

A crate's own `tag_template` always wins when set — the lower rungs only
fill the gap for crates that omit it.

**Correctness note — this touches repo-shape detection.** Shape detection
(the table above) groups crates by the tag prefix their `tag_template`
resolves to — the [Flat-aggregate](#workspace-shapes) shape requires the
*whole* `crates:` list to share one prefix. Because rungs 3 and 4 fill the
field at config load, deleting a workspace's repeated
`tag_template: "v{{ Version }}"` lines is safe for a **lockstep** workspace
or one with an explicit `tag.tag_prefix`: the derived value keeps shape
detection seeing one group, and `anodizer tag` keeps cutting one shared tag.
The note applies only to a workspace with **independent** `[package].version`s
and **no** `tag.tag_prefix`: there every crate falls to rung 5, its own
`<name>-v` track, and shape detection sees one independent singleton track
per crate. To release such a workspace under one tag,
set `defaults.crates.tag_template` (rung 2) or `tag.tag_prefix` (rung 3) — and
bring the members' `[package].version`s into agreement, which the
[coherence rule](@/docs/more/changelog.md#package-version-agreement-across-members)
enforces.

`defaults.crates:` (and this precedence) only applies when the top-level
`crates:` list is non-empty — a single-crate config with no `crates:` block
has nothing to default.

## Flat crates config

For a single Cargo workspace where the crates release on **distinct** tag
tracks (multi-track), give each a distinct `tag_template` prefix in the
top-level `crates:` list:

```yaml
crates:
  - name: core-lib
    path: crates/core
    tag_template: "core-v{{ Version }}"   # distinct prefix → its own track
    depends_on: []

  - name: cli-tool
    path: crates/cli
    tag_template: "cli-v{{ Version }}"     # distinct prefix → its own track
    depends_on: [core-lib]
```

To release the crates together under **one** shared `v*` tag instead, give every
member the **same** prefix (`tag_template: "v{{ Version }}"`) — the
flat-aggregate shape above. All members must then agree on `[package].version`.

Grouping is **by prefix**: a shared prefix on a SUBSET of
the list aggregates just that subset (those members bump and tag as one unit,
under one shared tag) while every crate with a unique prefix keeps its own
track. The `[package].version` coherence rule applies per prefix group.

## Workspaces config (multi-root monorepo)

For repos with components that release independently (different cadences, different registries, different announce/signing settings), use the top-level `workspaces:` list. Each workspace has its own `crates:`, `changelog:`, `release:`, and optional `skip:` list:

```yaml
version: 2
project_name: mono

workspaces:
  - name: core
    skip:
      - announce                       # lib-only workspace doesn't announce
    crates:
      - name: my-core
        path: crates/my-core
        tag_template: "core-v{{ Version }}"
        version_sync:
          enabled: true
          mode: cargo
        publish:
          cargo: {}                    # presence opts in to crates.io

  - name: cli
    crates:
      - name: my-cli
        path: crates/my-cli
        tag_template: "v{{ Version }}"
        depends_on: [my-core]
        version_sync:
          enabled: true
          mode: cargo
        # ... builds, archives, release, publish, docker, nfpm ...
```

Each workspace's crates produce their own tags (`core-v0.3.5`, `v0.3.5`) and their own release workflows, so a push to `master` can fan out into one release workflow per workspace.

### A workspace's `skip:` in a run of several workspaces

`anodizer release --workspace core` puts the workspace's `skip:` list into the run's `--skip`. A run with no `--workspace` that releases crates of several workspaces reads each list crate by crate:

| Entry | Applied |
|---|---|
| listed by every workspace | to the whole run, as `--skip` |
| `release`, `github-release` | to that workspace's crates, in every mode |
| a publisher that publishes each crate on its own (`cargo`, `homebrew`, `scoop`, `nix`, `aur`, `upstream-aur`, `krew`, `chocolatey`, `winget`, `blob`, `snapcraft-publish`) | to that workspace's crates, in every mode, in a run of one crate or of several, under `--crate` too; a top-level `homebrew_casks` or `aur_sources` entry is left out when the crate whose artifacts it packs is |
| `publish`, `announce`, any other publisher (`npm`, `pypi`, `dockerhub`, …) | to that workspace's crates when the crates tag separately; a run whose crates share one tag publishes and announces once, and warns |
| any other stage (`sign`, `archive`, …) | not applied: the stage acts on every crate at once, and the run warns |

With the config above, a run that releases `my-core` and `my-cli` together sends no announcement for `my-core`, and names the workspace that left it out:

```text
skipped announce for crate 'my-core' — workspace 'core' skips announce
```

A publisher prints the same line for each crate it leaves out, and its row in the run report reads `skipped-workspace` for a publish pass in which it leaves out every crate. An entry the run skips as a whole (under `--workspace`, or listed by every workspace) names the workspace too, `skipped cargo — workspace 'core' skips cargo`, or `skipped cargo — every workspace skips cargo` when several list it, and its row reads `skipped-workspace`. An entry you also pass with `--skip` reads `excluded via --skip`. A workspace that skips `publish` skips for its crates what `--skip=publish` skips for the run: `announce`, the custom publishers (which leave that crate's artifacts out) and the milestone close (`skipped milestone close for crate 'my-core' — workspace 'core' skips publish`), each under the same rule as `publish` itself. One that skips `release` skips `github-release` too. `anodizer preflight` reads the same lists, so a skipped publisher asks for no credential and plans no check for the crates it leaves out.

## Key features

### Per-crate tags

Each crate uses its own `tag_template` for both tag discovery and tag creation. Tags never collide across crates:

```bash
# Release just the core library (uses core-v* tags)
anodizer release --crate my-core

# Release just the CLI (uses v* tags)
anodizer release --crate my-cli
```

### Per-crate template variables

{{ crate_scope_vars(what="every artifact, package, upload, release and announcement of a crate") }}

`ReleaseURL` in a crate's scope is the URL of that crate's own release. A crate this run did not release (it has no `release:` block, or its release was skipped) has no `ReleaseURL`, and a sibling's URL is never lent to it, so a template rendered for such a crate writes `{{ ReleaseURL or "" }}` ([when `ReleaseURL` is defined](@/docs/general/templates.md#release-state)).

A top-level entry that is not declared under a crate renders in the scope of the crate whose artifacts it handles. `uploads:`, `artifactories:` and a custom publisher render each artifact under its own crate's tag. An `npms:` entry, or a `makeselfs:` or `appimages:` group, makes one package from its artifacts, so one over several separately tagged crates renders under the run's own tag and warns naming the crates. The repository-level artifacts (the source archive, the source RPM, the install script, templated files, SBOMs of the whole project) render under the release owner, the first crate with a `release:` block.

### Per-crate `skip`, `skip_upload` and `if` gates

An entry's `skip:`, `skip_upload:` and `if:` gates, and the `announce:` block's `enabled:`, render in the same scope as the entry, so a gate that reads a version reads the version of the crate the entry publishes:

| Entry | The gate reads |
|---|---|
| an entry declared under a crate (`homebrew:`, `scoop:`, `cargo:`, …), a `before_publish:` hook, a custom `publishers:` entry | its crate's tag |
| a repository-level entry (`npms:`, `pypis:`, `homebrew_cores:`, `mcp:`, `schemastore:`, `dockerhub:`, a top-level `aur_sources:` entry) | the tag of the crate that publishes it |
| a top-level entry whose `ids:` can select several crates (`uploads:`, `artifactories:`, `cloudsmiths:`, `gemfury:`, `iru:`, a top-level `homebrew_casks:` entry, `announce:`) | each selected crate's tag in turn; the entry runs for every crate whose gate lets it through |

```yaml
workspaces:
  - name: tools
    crates:
      - name: core
        tag_template: "core-v{{ .Version }}"
      - name: app
        tag_template: "app-v{{ .Version }}"
uploads:
  - name: mirror
    target: "https://dl.example.com/{{ .CrateName }}/{{ .Version }}/"
    if: '{{ eq .Prerelease "" }}'   # each crate's own Prerelease: stable releases only
```

A crate that tags separately and has no release tag yet has no version for its gates to read. An entry of that crate whose gate template reads a tag variable (`.Version`, `.Tag`, `.Major`, `.Prerelease`, `.ReleaseURL`, …) runs, and the run warns once per crate:

```text
Warning crate 'app' has no release tag, so a skip or if template on its entries that reads the version or tag is read as active rather than under another crate's version; a template reading anything else is evaluated
```

A gate template that reads no tag variable (`{{ eq .CrateName "app" }}`, `{{ eq .Env.CHANNEL "beta" }}`, `{{ .IsSnapshot }}`) is evaluated as written, and a literal gate (`skip: true`, `if: "false"`) is honoured. A name inside a string (`{{ contains .ProjectName "Version" }}`) or under `.Env` / `.Var` (`.Env.Version`) is not a tag variable. A dry run is where such a crate shows up; a real release stops on it before any publisher runs.

### Per-crate vs root changelogs

Each crate can keep its own `crates/<name>/CHANGELOG.md`, contribute to a shared
root `CHANGELOG.md`, or both. A multi-track root keeps a `### <crate>`
subsection per track and promotes only the tagged track's subsection on release.
Commit scoping is derived: a per-crate changelog covers its own crate directory
automatically, and the root aggregate spans all crate directories plus the
workspace manifests — you do not set `paths:`. See
[Changelog destination](@/docs/more/changelog.md#changelog-destination) and
[Commit scoping](@/docs/more/changelog.md#commit-scoping).

### Dependency ordering

Use `depends_on` to ensure crates are released in the right order. Anodizer performs topological sorting — if `my-cli` depends on `my-core`, `my-core` is always released first.

`depends_on` is optional. When a crate omits it, anodizer derives it at
config-load time straight from that crate's `Cargo.toml` — reading
`[dependencies]`, `[build-dependencies]`, and every
`[target.'cfg(...)'.dependencies]` table (`[dev-dependencies]` is excluded,
since it's never resolved for a `cargo publish` upload) and keeping the
intra-workspace subset:

```yaml
crates:
  - name: my-core
    path: crates/my-core
    tag_template: "core-v{{ Version }}"
    # depends_on omitted — derived from crates/my-core/Cargo.toml

  - name: my-cli
    path: crates/my-cli
    tag_template: "v{{ Version }}"
    # depends_on omitted — derived as [my-core] because
    # crates/my-cli/Cargo.toml has `my-core = { path = "../my-core" }`
```

An explicit `depends_on:` (as in the earlier examples on this page) is
still honored and always wins — the derivation only fills crates that omit
the field entirely. `anodizer init` scaffolds the same complete
`depends_on:` set explicitly (it writes out what it derives), so a freshly generated config and a hand-trimmed one resolve
identically. This only matters once a project has more than one crate under
`crates:` — a single-crate config has no intra-workspace dependency to
order.

### Release repository per crate

Every crate's `release:` block, top-level and under `workspaces:` alike, may
name only a token. Anodizer fills an empty `owner` and `name` from the `origin`
remote, and only from a remote on that forge's host (github.com, gitlab.com,
or the host `<forge>_urls.api` names), so a crate that publishes to GitLab
from a GitHub-hosted checkout must spell its repository out:

```yaml
crates:
  - name: my-core
    path: crates/my-core
    release:
      github:
        token: "{{ .Env.CORE_RELEASE_TOKEN }}"   # owner/name from origin
  - name: my-cli
    path: crates/my-cli
    release:
      gitlab:
        owner: acme
        name: my-cli                             # origin is on github.com
```

A block still missing either field is refused before any API URL is built,
naming the crate, the forge and the field; under `--snapshot` it is a warning.
See [GitHub Releases](@/docs/publish/github.md) for the host rules.

The repository-level assets (the source archive, whole-project SBOMs, the
source RPM, install scripts and templated files) upload with the **release
owner**: the first crate with a `release:` block, else the first crate
declared, else `project_name`. In the config above that is `my-core`. When
the run skips the owner's release (its `release.skip`, or a workspace `skip:`
naming `release`), these artifacts are still built for the publishers that
take them, and the run warns
`no release in this run uploads the source archive of crate 'my-core', whose release is skipped`.
Per-artifact
assets (archives, packages, an SBOM about one archive) upload with their own
crate's release, and [verify-release](@/docs/advanced/verify-release.md)
expects each one where it was uploaded.

### Workspace-membership guard

`anodizer check config` fails when a crate in `crates:` has an active cargo
publisher (`publish.cargo` configured and not skipped) and its `Cargo.toml`
names an intra-workspace dependency — via the same `[dependencies]` /
`[build-dependencies]` / `[target.'cfg(...)'.dependencies]` scan the
`depends_on` derivation above uses — that is itself **absent from
`crates:`**. This catches the class of failure where a crate is a real
publish-order requirement on disk but missing from the config entirely,
which would otherwise only show up late, mid-`cargo publish`, as a
registry-side "no matching package named ... found":

```text
$ anodizer check config
       Error crate 'anodizer-stage-install-script' is a workspace member and an intra-workspace dependency of published crate 'anodizer', but is absent from `crates:` (cargo will fail publishing 'anodizer')
```

The check also fires when the dependency crate IS listed in `crates:` but
has no active cargo publisher itself (skipped, or never configured for
crates.io) — cargo still fails the dependent's publish because the
dependency is never uploaded to the registry first.

It applies across every multi-crate shape on this page (lockstep-with-a-
`crates:`-list, flat-aggregate, and multi-track/per-crate) since all of them
funnel through the same crate universe; a crate with no active cargo
publisher is never checked, since a missing workspace dependency can't break
a publish that never runs. See [Release Resilience → workspace-membership
guard](@/docs/advanced/release-resilience.md#static-check-workspace-membership-guard)
for how this fits alongside `check config`'s other static lints.

### version_sync

The tag command updates a crate's `Cargo.toml` version, any intra-workspace `path + version` dependency specs that reference it, and `Cargo.lock`, commits the update and points the tag at that commit. The commit carries `[skip ci]` only under `tag.skip_ci_on_bump: true`.

`version_sync` decides whether a bump commit is made only for a single
crate. A lockstep workspace, and a repository whose crates tag separately
(per-crate tags or `workspaces:`), make the bump commit whatever
`version_sync` says, a bare `tag` and `tag --crate <name>` alike.

The same commit also heals **every** internal `path + version` requirement
(the dependency minimum, the lowest version the requirement accepts) in the
workspace against the path crate's post-bump version, including crates that
were not bumped in that run, so a bump commit that never reached the default branch
cannot leave a stale requirement behind to break the next `cargo publish`:

```toml
# before — cfgd-core is already published at 0.7.0, master still requires 0.6.1
[dependencies]
cfgd-core = { path = "../cfgd-core", version = "0.6.1" }

# after the next bump commit
[dependencies]
cfgd-core = { path = "../cfgd-core", version = "0.7.0" }
```

`--dry-run` names exactly the heals the run would make, and writes nothing:

```text
$ anodizer tag --dry-run
   • running auto-tag (per-crate) (dry-run)
   • (dry-run) would heal dependency minimum cfgd-core 0.6.1 → 0.7.0 in crates/cfgd/Cargo.toml
   • (dry-run) would create local tag cfgd-v0.7.0 ("Release cfgd-v0.7.0")
anodizer-output crates=["cfgd"]
anodizer-output versions={"cfgd":"0.7.0"}

$ anodizer tag
   • running auto-tag (per-crate)
   • updated crates/cfgd/Cargo.toml from 0.6.1 to 0.7.0
   • healed dependency minimum cfgd-core 0.6.1 → 0.7.0 in crates/cfgd/Cargo.toml
   • created cfgd-v0.7.0 locally; nothing was pushed — pass --push to push the bump commit + tags atomically
anodizer-output crates=["cfgd"]
anodizer-output versions={"cfgd":"0.7.0"}
```

A requirement the run's own version bump already rewrites is reported once, by
that step: only requirements the bump leaves behind are reported as heals, in both
modes.

A requirement already at or above the path crate's version is left untouched,
and the operator and precision it was written with (`"0.6"`, `"^0.6.1"`,
`"=0.6.1"`) are preserved. `[dependencies]`, `[dev-dependencies]`,
`[build-dependencies]`, their `[target.'cfg(...)']` forms and the root
`[workspace.dependencies]` table are all swept; a requirement that is
not a single lower-bounded comparator (`"*"`, `"<0.9"`, `">=0.6, <0.8"`) is
left alone, as is a whole dependency section written as an inline
`dependencies = { … }` value.

### All changed crates (`--all`)

```bash
anodizer release --all
```

This detects which crates have unreleased changes (commits since their last tag) and releases them in dependency order.

### Per-crate publishers without `--crate` / `--all`

When `release` (or `release --publish-only`) runs without `--crate` or `--all`, per-crate publishers (homebrew, scoop, nix, aur, krew, chocolatey, winget, cargo) iterate over **every crate whose publisher block is configured**. This matches the implicit-all behavior the determinism harness's `release --publish-only` step relies on: a single `release --publish-only` invocation publishes every configured crate to every configured publisher target, without an explicit selection flag. Pass `--crate <name>` (repeatable) to scope a run to a subset.

## Monorepo auto-tagging

Loop `anodizer tag --crate <name>` for each crate so each workspace gets its own release:

```yaml
# not an anodizer config
- uses: tj-smith47/anodizer-action@v1
  with:
    install-only: true

- name: Auto-tag all workspaces
  env:
    GITHUB_TOKEN: ${{ secrets.GH_PAT }}
  run: |
    for crate in my-core my-cli my-operator; do
      anodizer tag --crate "$crate" || true
    done
    git push origin HEAD || true
```

See [Auto-Tagging](@/docs/advanced/auto-tagging.md) and [GitHub Actions](@/docs/ci/github-actions.md) for full examples.

### Mixed configs: top-level `crates:` alongside `workspaces:`

Top-level crates that live next to `workspaces:` groups are their own release
tracks. A bare `anodizer tag` treats them like the flat-`crates:` shapes:
those sharing one `tag_template` prefix bump as **one aggregate group under
one shared tag** (and must agree on `[package].version` — a divergence errors
before tagging); those with distinct prefixes stay independent singleton
tracks. See
[Mixed configs](@/docs/advanced/auto-tagging.md#mixed-configs-crates-alongside-workspaces)
for the grouping rules.

**Upgrading an existing repo to a mixed config:** every track without a tag
matching its `tag_template` counts as changed, so the first release-worthy
push after the upgrade cuts a first-ever tag per new track — one release
workflow can fan out per track. Pre-create tags at the current versions for
tracks that should not release immediately.

## Tag-to-crate resolution

Tag-triggered release workflows need to know which crate a given tag belongs to. `anodizer resolve-tag` does that lookup:

```bash
$ anodizer resolve-tag core-v0.3.5 --json
{"crate":"my-core","path":"crates/my-core","has-builds":false}
```

In GitHub Actions, use the action's `resolve-workspace: true` input to populate outputs from the triggering tag (see [GitHub Actions](@/docs/ci/github-actions.md#tag-triggered-monorepo-release)).
