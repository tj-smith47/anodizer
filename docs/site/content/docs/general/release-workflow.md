+++
title = "Release workflow (prepare / publish / announce)"
description = "Every release invocation, the stages it runs, and which one to reach for"
weight = 11
template = "docs.html"
+++

Anodizer's release pipeline is one ordered list of stages. Most operators run it end-to-end via `anodizer release`, but a handful of dedicated entry points let you split, resume, or re-fire individual phases without rebuilding from scratch. This page enumerates every supported invocation and exactly which stages it runs.

## State machine

| Invocation | Stages run | Stages skipped | Use case |
|---|---|---|---|
| `anodizer release` | all | none | normal release |
| `anodizer release --snapshot` | local stages | blob, publish, snapcraft-publish, announce | local dry-run (no upstream side effects) |
| `anodizer release --prepare` (alias `--prepare-only`) | build, archive, nfpm, sbom, checksum, sign | release, docker, docker-sign, blob, publish, snapcraft-publish, announce, verify-release | split-merge flow: prepare artifacts locally before manual review |
| `anodizer release --publish-only` | changelog, package-sign, checksum, attest, sign, before-publish, prepublish-guard, release, docker, docker-sign, blob, publish, snapcraft-publish, announce, verify-release | build, archive, nfpm, sbom | resume from prepared `dist/` after manual review or after the Determinism Harness preserved `dist/` |
| `anodizer release --announce-only` | announce, after-hooks | every other stage | re-fire announcers after a transient announce failure (Slack 502, Discord 5xx) |
| `anodizer publish` | release, blob, publish, snapcraft-publish | every other stage | publish-only subcommand; overlaps with `release --publish-only` (see below) |
| `anodizer publish --merge` | shard-merge → release, blob, publish, snapcraft-publish | every other stage | split-merge multi-host flow (mirrors GR Pro `goreleaser publish --merge`) |
| `anodizer announce` | announce | every other stage | announce-only subcommand |
| `anodizer announce --merge` | shard-merge → announce | every other stage | split-merge multi-host flow (mirrors GR Pro `goreleaser announce --merge`) |
| `anodizer continue` | release, blob, publish, snapcraft-publish, announce, after-hooks | build, archive, nfpm, sbom, checksum, sign | single-host stage-resume (paused release, transient publish failure) |
| `anodizer continue --merge` | shard-merge → sign, checksum, sbom, release, blob, publish, snapcraft-publish, announce | build, archive, nfpm | multi-host split-merge resume (mirrors GR Pro `goreleaser continue --merge`) |

`anodizer tag rollback` is the deliberate-withdrawal command for the post-failure recovery flow; see [Release Resilience](@/docs/advanced/release-resilience.md#poisoned-tag-recovery-with-tag-rollback) for the full flag matrix and [recovery flags](@/docs/advanced/recovery-flags.md) for the surrounding context.

For composition with the `--skip=` flag (used to drop individual stages from any invocation above), see the inline help on `anodizer release --help`.

## The tag at HEAD

A release publishes the tag HEAD carries. Each crate's release takes its tag
family's tag at HEAD, spelled as written (`v2024.01.15` stays `v2024.01.15`),
chosen among several tags at HEAD by `git.tag_sort` and
`git.prerelease_suffix` as the latest-tag search orders them. Under the
default sort git's version sort decides, so `v1.2.0-rc.1` is chosen over
`v1.2.0` on one commit unless `git.prerelease_suffix: "-"` is set (see
[Tag sorting](@/docs/general/git.md#tag-sorting)). When HEAD
carries none, the family's newest tag is the release tag, and a real run stops
before any stage:

```text
$ anodizer release --crate demo
       Error tag v0.1.0 does not point at HEAD (7bb84ae). Check out the tag or use --snapshot to skip this check.
```

`--dry-run` goes on, warns where the real run would stop, and repeats the
warning at the end of its Summary, as it does for a dirty tree:

```text
$ anodizer release --dry-run --skip=build,archive,checksum,sign,sbom,publish,announce,verify-release
   Preparing release
     Warning tag v0.1.0 does not point at HEAD (7bb84ae); a real release would stop here.
  Generating changelog
     • no previous tag found for crate 'demo', using all commits
     • (dry-run) would write ./dist/CHANGELOG.md
   Archiving source
     • skipped source archive — not enabled
     Running prepublish-guard
     • all publisher + announce + snapcraft templates render
     Summary
     • publishers  none ran (publish stages did not run)
     • run flags   submitter_gated=false announce_gated=false
     Warning tag v0.1.0 does not point at HEAD (7bb84ae); a real release would stop here.
  Finalizing
     • (dry-run) would write ./dist/metadata.json
     • (dry-run) would write ./dist/artifacts.json
```

`--snapshot` and nightly runs make their own version and skip the check.
`anodizer release` with no `--crate` or `--all` on a HEAD with no release tag
prints `no release tags at HEAD — nothing to do` and exits 0.

## `release --prepare` vs `release --publish-only`

These are the two halves of the split-merge flow.

```bash
# Phase 1: prepare dist on the build host
anodizer release --prepare

# (manual review of dist/ — diff archives, verify checksums, ...)

# Phase 2: publish from the same host
anodizer release --publish-only
```

`--prepare` runs every artifact-producing stage (build / archive / nfpm / sbom / checksum / sign) and leaves them in `dist/`. It runs no custom publisher and closes no milestone: both write to an external system, so `--prepare` puts `publish` in the run's skip set (as `--skip=publish` and `--snapshot` do), and the run prints `skipped custom publishers — implied by --skip=publish` and `skipped milestone close — implied by --skip=publish`. `--publish-only` consumes that tree and runs the upload chain. The `before` hooks fire on the `--prepare` run, which builds; the `after` hooks fire once, on the `--publish-only` run that publishes the GitHub release, after every crate that run publishes (see [Where each lane runs](@/docs/general/hooks.md#where-each-lane-runs)).

The `--prepare-only` alias exists for scripts written for GoReleaser; it is a literal alias for `--prepare`.

### What `--publish-only` does before it uploads

A publish-only run signs on the runner it runs on, in this order:

| Stage | Header | What it does |
|---|---|---|
| `package-sign` | `Signing packages` | replaces the signature inside each deb, rpm, apk and source rpm with one made by the key its `signature:` block names; under `--skip=sign` it takes the signature out |
| `checksum` | `Computing checksums` | hashes the packages as they now are and writes the checksum files |
| `attest` | `Generating attestations` | writes the attestation subjects and statement from those digests |
| `sign` | `Signing artifacts` | signs the artifacts, the checksum files and the statement |

A dist the Determinism Harness preserved holds packages signed with the
harness's throwaway key, so this order is what puts the release key inside
the packages a user installs. The publish runner needs each package key, its
passphrase, `gpg` for a deb, rpm or source rpm and `openssl` for an apk;
`anodizer preflight --publish-only` checks them. `package-sign` is not a
`--skip` word. A leg whose publishers upload no package (`anodizer release
--publish-only --publishers npm,pypi,cargo`) needs none of it and says so in one
skip line. See
[Package signatures in a preserved dist](@/docs/advanced/determinism.md#package-signatures-in-a-preserved-dist).

## `release --announce-only` vs `anodizer announce`

Both re-fire announcers without re-publishing.

```bash
# Flag form: re-fire against the configured dist/ + the prior run's report.json
anodizer release --announce-only

# Subcommand form: same, but accepts --dist to point at a non-default tree
anodizer announce --dist /path/to/preserved-dist
```

`release --announce-only` derives the run id from the current git tag / short commit (matching the writer that produced `<dist>/run-<id>/report.json`); `anodizer announce` does not require the report file and announces fresh from the dist's `artifacts.json`.

Both honor the nightly short-circuit — announcers never fire on a nightly tag.

A run that releases nothing announces nothing: under `--skip=release`, or when
every crate's `release.skip` is true, the run prints `skipped announce — no crate was released in this run`
and sends no announcement, in every config mode (see [Announce](@/docs/announce/_index.md)).

Announce runs from the leg that runs github-release; a leg that deselects github-release announces nothing and verify-release still verifies the release the other leg made.

The `after` lanes fire on the leg that publishes the GitHub release. In a release split across legs, that is before any publisher a later leg runs: anodizer's own release workflow fires them on its publish job, before the job that publishes to npm, PyPI and crates.io.

## `publish` vs `continue`

Both consume a populated `dist/` and run the release / blob / publish chain. Without `--merge` neither runs a hook lane; `release --publish-only` is the resume that fires the `after` hooks, and `continue --merge` fires what `release --merge` fires. They differ in framing and in `--merge`:

| Aspect | `anodizer publish` | `anodizer continue` |
|---|---|---|
| Stages | checksum, release, blob, publish, snapcraft-publish | checksum, release, blob, publish, snapcraft-publish |
| Framing | "run the publish chain" | "resume a stalled release" |
| GR Pro analog | `goreleaser publish` | `goreleaser continue` |
| `--merge` mode | shard-merge then publish | shard-merge then full post-build pipeline |
| Recommended for | publishing a one-off dist tree | resuming a paused (`--prepare`) or stalled release |

Neither is being deprecated. Prefer `continue` for the resume-after-failure use case; reach for `publish` when you explicitly want the unframed publish chain.

> **`continue` resumes STAGES; a plain re-run reconciles PUBLISHERS.** They
> answer different questions, so pick by what failed:
>
> | What failed | What to type |
> |---|---|
> | a build/package stage, or a `--prepare` run is paused mid-pipeline | `anodizer continue` — the completed stages are not redone |
> | a publisher, with `dist/` already populated | re-run the identical `anodizer release` command — every publisher reconciles and self-skips (see [Release resilience](@/docs/advanced/release-resilience.md#the-recovery-model)) |

## Idempotency of `--publish-only` retries

`release --publish-only` is safe to re-run against a `dist/` that already
has a `<dist>/run-<id>/report.json`. Publishers converge: each one
reconciles against its own upstream before dispatching and skips itself
when this exact version is already published there.

```text
$ anodizer release --publish-only
     • skipping cargo — already published for this version (3 planned crates already on crates.io with verified content)
     • skipping homebrew — already published for this version (open PR for widget 0.2.1: https://github.com/acme/homebrew-tap/pull/41)
     • pushing widget_0.2.1_amd64.deb (deb) → https://push.fury.io/acme (gemfury account 'acme')
```

Reconciliation fails toward publishing — a publisher skips only on a full
positive match of package name **and** version upstream, so an unreachable
registry or an ambiguous response still attempts the publish.

Two things this does NOT replace:

1. **Deliberate withdrawal.** `anodizer tag rollback` still exists to *withdraw*
   a release you've decided should not exist — deleting the tag, reverting
   the bump commit, and unwinding whatever already published. Re-running
   `release` only converges forward; it never undoes anything.
2. **Content drift.** If a version is already published upstream with
   different content, that publisher records a failure telling you to bump
   the version. Immutable releases cannot be overwritten by re-running.

The contract for `report.json`: it exists for human triage. Skip decisions
come from the live upstream state via each publisher's `reconcile()`; the
report is not read for them.

## See also

- [Split / merge (distributed builds)](@/docs/advanced/split-merge.md) — for the `--merge` half of the split-merge flow.
- [Determinism Harness](@/docs/advanced/determinism.md) — for the `--preserve-dist` source that `release --publish-only` typically consumes.
- [Release resilience](@/docs/advanced/release-resilience.md) — for the convergent re-run model and `tag rollback` referenced above.
- [Recovery flags](@/docs/advanced/recovery-flags.md) — for per-publisher overrides that change the recovery semantics.
