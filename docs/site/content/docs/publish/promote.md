+++
title = "Promote"
description = "Move an already-published release from a pre-release track to stable, without rebuilding"
weight = 14
template = "docs.html"
+++

`anodizer promote` moves an artifact you already published from a pre-release
track to a stable track — **without rebuilding**. It re-points the registry's
own pointer: a snapcraft channel, an npm dist-tag, an OCI floating tag, or a
GitHub release's `prerelease` flag. The bytes never change; only which track
resolves to them does.

This is the "release candidate" workflow: publish `1.4.0` to a candidate track,
let it soak, then promote the exact reviewed revision to stable once you trust
it.

```console
# Publish a candidate (in your release config / pipeline), then later:
$ anodizer promote --to stable --dry-run
   • (dry-run) would promote snapcraft app newest candidate→stable
   • (dry-run) would promote npm newest next→latest
   • (dry-run) would promote docker ghcr.io/acme/app:edge → ghcr.io/acme/app:latest
   • (dry-run) would flip github release newest on acme/app (prerelease→stable)
   • snapcraft: candidate→stable (dry-run)
   • npm: next→latest (dry-run)
   • docker: 1 image edge→latest (dry-run)
   • github: 1 release prerelease→stable (dry-run)
```

Every run prints two registers: one line per artifact the publisher acted on,
then one folded summary line per publisher. Drop `--dry-run` to apply it.

## No config block

Promotion is **CLI-driven only**. There is deliberately no `promote:` config
field. A static `promote: {from: candidate, to: stable}` would run on *every*
release and auto-promote the revision you just uploaded — defeating the entire
point of a candidate gate. Promotion is a decision a human (or a gated CI job)
makes *after* a soak, so it lives on the command line where that intent is
explicit.

anodizer reads your existing publisher config (`snapcrafts:`, `npms:`,
`dockers_v2:`, `release.github`) only to learn each publisher's native track
vocabulary and locate its repos. Reading it triggers no promotion.

## Track vocabulary

Pass a **canonical** track (`stable`, `prerelease`, `candidate`, `beta`,
`edge`) and each publisher maps it to its own native track. A publisher-native
name (e.g. an npm dist-tag you invented) passes through verbatim.

| Canonical `--to` | snapcraft channel | npm dist-tag | docker tag | GitHub release |
|---|---|---|---|---|
| `stable` | `stable` | `latest` | `latest` | clear `prerelease` + make latest |
| `candidate` | `candidate` | your pre-tag¹ | `edge` | set `prerelease` |
| `beta` | `beta` | your pre-tag¹ | `edge` | set `prerelease` |
| `edge` | `edge` | your pre-tag¹ | `edge` | set `prerelease` |
| `prerelease` | `candidate` | your pre-tag¹ | `edge` | set `prerelease` |

¹ npm's pre-stable dist-tag is your `npms[].tag` when it names a non-`latest`
tag, otherwise `next`.

`--from` (default `prerelease`) is the source track. It is informational for the
publishers that locate the artifact by version or by "newest pre-release"; it
selects the source floating tag for docker.

### Snapcraft channel grammar

Both `--from` and `--to` are checked against the Snap Store's channel grammar
before anything is spawned — including under `--dry-run`, which is exactly
where a typo should be reported. The form is `[<track>/]<risk>[/<branch>]`, with
`<risk>` one of `stable`, `candidate`, `beta`, `edge`:

| Accepted | Rejected |
|---|---|
| `stable`, `candidate`, `beta`, `edge` | `lastest`, `chanidate` — no risk word |
| `latest/candidate`, `2.x/stable` | `totally/bogus` — no risk word |
| `stable/hotfix-1` | `a/b/stable` — two tracks |
| `latest/stable/hotfix-1` | `stable/beta` — two risk words |

```console
$ anodizer promote --to lastest --publishers snapcraft --dry-run
   • snapcraft: candidate→lastest (failed: promote --to: invalid snapcraft channel 'lastest': expected [<track>/]<risk>[/<branch>] with <risk> one of stable, candidate, beta, edge (e.g. stable, latest/candidate, 2.x/stable, latest/stable/hotfix-1))
       Error 1 publisher failed to promote: snapcraft
```

The same check runs on every rendered `snapcrafts[].channel_templates` entry
during a publish, so a template that only resolves to a bad channel at upload
time is caught before `snapcraft upload --release=` sees it.

## Snap promotion from candidate to stable

The classic soak workflow: publish to `candidate`, test the real snap, then move
that exact revision to `stable`.

```console
$ anodizer promote --to stable --from candidate --publishers snapcraft --dry-run
   • (dry-run) would promote snapcraft myapp newest candidate→stable
   • snapcraft: candidate→stable (dry-run)
```

Drop `--dry-run` to apply it. A live run resolves the concrete revision per
architecture (`snapcraft list-revisions`), releases each one
(`snapcraft release <name> <rev> stable`), and prints a `promoted snap <name>
revision <rev> candidate→stable` result line per revision followed by the
folded per-publisher summary.

## Artifact selection

| Selector | Flag | Behavior |
|---|---|---|
| Newest | *(default)* | The newest artifact currently on the `--from` track. |
| Explicit version | `--version 1.4.0` | Promote exactly this version/tag. |
| Prior run | `--from-run <id>` | Promote what a recorded run published (reads `./dist/run-<id>/report.json`). `--from-run` is the most precise: it moves exactly the revisions that run uploaded, per its recorded evidence. |

An explicit `--version` or `--from-run` that matches **no** revision on any
configured snap is a hard failure with a non-zero exit — you asserted a
specific artifact exists and it does not. The default `Newest` selector against
an empty source track is the opposite: a skip with exit 0, because "nothing is
soaking this week" is a normal state for a scheduled promotion job.

`--dry-run` names the selector it resolved without contacting the store, so it
reports the plan for a version whether or not that version exists:

```console
$ anodizer promote --to stable --version 9.9.9 --publishers snapcraft --dry-run
   • (dry-run) would promote snapcraft myapp version 9.9.9 candidate→stable
   • snapcraft: 9.9.9→stable (dry-run)
```

The miss therefore appears on the live run, in the same two-part shape as the
rejected-channel example above: a `• snapcraft: … (failed: …)` result line
naming the version that matched no revision, then the aggregate
`1 publisher failed to promote: snapcraft` and a non-zero exit.

```bash
$ anodizer promote --to stable --version 1.4.0
$ anodizer promote --to stable --from-run 20260712-abc123
```

## Publisher selection

By default every configured, promotion-capable publisher runs. Narrow with
`--publishers`:

```bash
$ anodizer promote --to stable --publishers docker,github
```

Naming a publisher that does not support promotion is a hard error:

```bash
$ anodizer promote --to stable --publishers cargo
error: publisher 'cargo' does not support promotion (promotable: snapcraft, npm, docker, github)
```

Promotion-capable publishers: **snapcraft**, **npm**, **docker**, **github**.
(cargo, PyPI, and the index publishers publish immutable versions with no
mutable track pointer to move.)

## Per-publisher actions

| Publisher | Mechanism | Rebuild? |
|---|---|---|
| snapcraft | `snapcraft release <name> <rev> <channel>` | no |
| npm | `npm dist-tag add <pkg>@<version> <tag>` for every platform package | no |
| docker | `docker buildx imagetools create --tag <repo>:<to> <repo>:<from>` (registry-side manifest copy) | no |
| github | `PATCH /repos/{owner}/{repo}/releases/{id}` flipping `prerelease`, with the track's `make_latest` on a flip to stable | no |

npm re-tags the **whole package family** — the metapackage and every
per-platform package — so a promoted release is consistent across every install
target. docker and github operate on every configured image repo / release repo,
deduplicated so a lockstep workspace sharing one tag flips it once.

github reads each release repository the way the release does: a
`release.github` block that leaves `owner` or `name` empty is filled from the
`origin` remote (see [GitHub Releases](@/docs/publish/github.md#minimal-config)),
so a token-only block promotes the same repository it released to. A block the
remote cannot fill is refused before any request is sent, with the same error
the release prints (shown under
[GitHub Releases](@/docs/publish/github.md#minimal-config)).

A flip to stable sends the `make_latest` of the crate's `release:` block,
resolved as the release resolves it: `false` keeps the release off latest,
`true` and an unset field send `true`, and `auto` sends `legacy` on a
repository holding one tag family. A tag below the highest stable tag of its
own family is sent with `false` whatever the block says: with `v2.3.0` tagged,
`--version v1.0.0-rc.1` makes that release stable and leaves latest on
`v2.3.0`.

Every selector reads only the tags of the crate's tag family (`v1.2.0` and
`v1.3.0-rc.1` under `v{{ Version }}`); a release tagged outside it, such as
`legacy-tool-9.0.0`, is neither promoted nor counted as the family's newest
stable release. On a repository several tag families share
([Several tag families in one repository](@/docs/publish/github.md#several-tag-families-in-one-repository)),
each family is promoted on its own: the newest selector picks the newest
prerelease of that family, a version or a recorded run flips only a tag of
that family, and `auto` is sent as `true` only for a tag at or above the
family's highest stable version.

The family's highest stable tag is read from the git checkout promote runs
in and its `origin` remote together, as the release reads it, so the
checkout needs the tags fetched or the remote reachable: `git fetch --tags`, or
`fetch-depth: 0` on `actions/checkout`. A flip to stable in a checkout that
holds no tag of the family (a shallow clone made without tags, here in
`/work/app`) is refused, and nothing is flipped:

```console
$ anodizer promote --to stable --version v1.0.0-rc.1
   • github: prerelease→stable (failed: promoted 0/1 (none); failed on acme/app: read the tags of crate 'app' (v{{ Version }}) to decide whether v1.0.0-rc.1 takes latest: /work/app holds no tag of the family; run from a git checkout with its tags fetched (git fetch --tags) and run promote again)
       Error 1 publisher failed to promote: github
```

A track whose `make_latest` is `false` sends `false` without reading the
tags, except for the newest selector, which always reads them.

```yaml
workspaces:
  - name: cli
    crates:
      - name: cfgd
        tag_template: "v{{ Version }}"
        release: { make_latest: auto }
  - name: operator
    crates:
      - name: cfgd-operator
        tag_template: "operator-v{{ Version }}"
        release: { make_latest: false }
```

```console
$ anodizer promote --to stable --dry-run
   • (dry-run) would flip github release newest on acme/app (crate 'cfgd') (prerelease→stable)
   • (dry-run) would flip github release newest on acme/app (crate 'cfgd-operator') (prerelease→stable)
   • github: 2 releases prerelease→stable (dry-run)
```

The newest selector reads the repository's releases newest-first, 100 per
page, until it finds the family's newest candidate. A prerelease whose version
is not above the family's highest stable tag in the checkout is not promoted,
wherever that stable release sits in the list; the run prints
`nothing to promote on acme/app: v1.0.0-rc.1 is below the newest stable v2.99.0`,
and on a repository several families share the line names the crate
(`nothing to promote on acme/app (crate 'cfgd'): …`).
The selector stops after 5000 releases with a warning that older releases were
not read; name such a release with `--version`.

Each release repository takes the first token set in this order, the same
order `anodizer release` reads:

1. the crate's own `release.github.token`
2. the `release.github.token` of another crate whose `release.github` names the same repository
3. the run token: `--token`, then `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN` and `GH_TOKEN`, then the GitHub token file


## Credentials

Promotion needs the same credentials as the original publish:

- **snapcraft** — a logged-in `snapcraft` (Snap Store credentials).
- **npm** — `NPM_TOKEN` (OIDC publish credentials cannot move a dist-tag).
- **docker** — `docker buildx` authenticated to the registry.
- **github** — the repository's `release.github.token`, another crate's token for the same repository, then `--token`, `ANODIZER_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN` or the GitHub token file ([token order](@/docs/publish/github.md#authentication)).

A live promotion preflights every selected publisher's tool and credentials and
**fails fast** before mutating anything — so a missing token stops the run
before the first registry is touched.

## Dry run

`--dry-run` resolves the full plan and prints exactly what would happen, running
no external command and requiring no credential:

```console
$ anodizer promote --to stable --dry-run
   • (dry-run) would promote snapcraft app newest candidate→stable
   • (dry-run) would promote npm newest next→latest
   • (dry-run) would promote docker ghcr.io/acme/app:edge → ghcr.io/acme/app:latest
   • (dry-run) would flip github release newest on acme/app (prerelease→stable)
   • snapcraft: candidate→stable (dry-run)
   • npm: next→latest (dry-run)
   • docker: 1 image edge→latest (dry-run)
   • github: 1 release prerelease→stable (dry-run)
```

The snapcraft dry-run names the **selector** and no concrete revision:
resolving one needs a `snapcraft list-revisions` round-trip, and `--dry-run`
deliberately runs no external command and needs no credential.

Run the dry-run first whenever you are unsure which artifact the selector
resolves to.
