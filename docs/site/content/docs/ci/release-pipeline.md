+++
title = "The Release Pipeline (topology)"
description = "The hardened end-to-end shape anodizer ships with: preflight → auto-tag → determinism → publish → npm-provenance, with copy-pasteable YAML."
weight = 3
template = "docs.html"
+++

This is the production-grade release pipeline anodizer runs against itself, generalized for any consumer. It is the most hardened shape — a preflight that runs *before a tag exists*, a commit-driven auto-tag, a sharded byte-for-byte reproducibility proof, a publish step that ships the **proven** artifacts without rebuilding them, and an npm leg split out so npm provenance can be issued from a GitHub-hosted OIDC token.

If you just want a release on tag-push, start with [GitHub Actions](@/docs/ci/github-actions.md). Reach for this topology when you publish to one-way-door registries (crates.io, chocolatey, winget, snapcraft) and want every byte proven reproducible before it ships.

## Topology at a glance

```
CI (master, success)  ──or──  workflow_dispatch
        │
        ▼
  preflight            anodizer preflight, BEFORE a tag exists: every tool,
        │              secret, endpoint and key the release needs, each
        │              publisher's credential, and the one-way-door state of
        │              the version the tag job is about to cut. A missing CI
        │              secret aborts here — nothing is tagged.
        ▼
  tag (auto-tag)       anodizer tag --push --changelog. Reads the commit range
        │              for #major/#minor/#patch/#none + conventional markers,
        │              bumps the version, writes it back, tags, pushes atomically.
        │              Emits: tagged, sha, should_run_determinism, …
        ▼
  determinism-check    4 parallel shards (ubuntu / macos / windows-x86_64 /
        │              windows-aarch64). Each builds N times, proves byte-equal,
        │              and uploads its hermetic dist-* artifact.
        ▼
  release (publish)    download + merge all 4 shards' preserved dist →
        │              release --publish-only --skip=preflight,npm,pypi,cargo.
        │              Ships the PROVEN bytes; never recompiles. Signs with the
        │              release keys, the signature inside each package included.
        │              Runs every non-OIDC publisher; the preflight job already
        │              ran the engine.
        ▼
  dispatch-oidc        gh workflow run publish-oidc.yml (+ wait for its verdict).
        │              release.yml fires on workflow_run, which crates.io/PyPI
        │              Trusted Publishing REJECT; dispatch hops onto an accepted
        ▼              trigger without tainting the OIDC event_name claim.
  publish-oidc.yml     release --publish-only --publishers npm,pypi,cargo
  (workflow_dispatch)  --skip=preflight, on a github-hosted runner so the GitHub
                       Actions OIDC identity is accepted: npm provenance + PyPI +
                       crates.io Trusted Publishing.
```

The release job **publishes the shards' preserved dist — it never rebuilds.** An artifact ships only if a determinism shard produced it: the stage list that the shards validate is also the produce filter.

## The jobs, one at a time

### 1. `preflight` — full check before tagging

Tagging is a half-irreversible act: once `vX.Y.Z` is pushed, a downstream release fires. The preflight job runs the [one preflight engine](@/docs/general/preflight.md) **before** the tag is issued: every tool, secret, endpoint and key blob the later jobs need is present and well-formed, every publisher's credential works, and no one-way-door registry already holds the version the tag job is about to cut. A truncated `COSIGN_KEY`, a missing `CARGO_REGISTRY_TOKEN`, an unreachable blob endpoint or a crates.io version that already exists aborts the run with nothing published and no orphan tag.

The job runs on the runner the release job will use — anodizer's own runs on `arc-anodizer`, the self-hosted runner that can reach the in-cluster blob store and holds its ambient credentials — so endpoints and secrets are checked in one job, in the same environment that will publish.

```yaml
# not an anodizer config
  preflight:
    name: Preflight
    if: ${{ github.event.workflow_run.conclusion == 'success' || github.event_name == 'workflow_dispatch' }}
    runs-on: arc-anodizer
    permissions:
      contents: read
      id-token: write          # so OIDC request vars are present for the npm/mcp/pypi check
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0       # the planned version is derived from the tag history
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          args: preflight
        env:
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}
          CHOCOLATEY_API_KEY: ${{ secrets.CHOCOLATEY_API_KEY }}
          COSIGN_KEY: ${{ secrets.COSIGN_KEY }}
          COSIGN_PASSWORD: ${{ secrets.COSIGN_PASSWORD }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          # …one line per publish secret your config references…
          # A publisher under `auth: oidc` (or `auth: auto` on a job with
          # `id-token: write`) needs no token here — see the npm and PyPI pages.
```

HEAD carries no tag yet, so the publisher probes use the version `anodizer tag` would cut next (printed under `-v` as `HEAD is not tagged; publisher probes use the planned version …`). Every job that runs `anodizer release` afterwards passes `--skip=preflight`: the question is already answered for this tree, and a second run would only add network round-trips on the irreversible leg. See [Preflight](@/docs/general/preflight.md) for the full check matrix and the JSON report.

### 2. `tag` — commit-driven auto-tag

The tag job runs `anodizer tag --push --changelog`: it scans the commit range since the last tag, resolves a bump from commit-message directives and conventional markers, writes the new version back into `Cargo.toml` (+ enrolled `version_files`), refreshes `CHANGELOG.md`, then pushes the bump commit and the tag atomically.

```yaml
# not an anodizer config
  tag:
    name: Auto-tag
    needs: [preflight]
    if: ${{ needs.preflight.result == 'success' }}
    runs-on: ubuntu-latest
    permissions:
      contents: write
    outputs:
      tagged: ${{ steps.t.outputs.tagged }}
      sha: ${{ steps.t.outputs.head-sha }}
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
          token: ${{ secrets.GH_PAT }}
      - name: Configure git identity
        run: |
          git config user.name  "github-actions[bot]"
          git config user.email "github-actions[bot]@users.noreply.github.com"
      - uses: tj-smith47/anodizer-action@v1
        id: t
        with:
          args: tag --push --changelog
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}
```

The `tagged` output gates everything downstream: `'false'` (a chore/docs/ci-only or `#none` range) skips the rest of the pipeline. `head-sha` is the commit the tag points at — check **that** out in later jobs so the tree matches the tag. The consumer-level bump model is summarized [below](#the-version-bump-model-consumer-level); the full precedence table is in [Auto-Tagging](@/docs/advanced/auto-tagging.md).

The pushed bump commit runs CI again, and CI's completion starts one more Release run, whose jobs are gated off by its `chore(release): bump` subject. anodizer's own `release.yml` gives that run a concurrency group of its own (`release-bump-<run id>`) and a one-step job that reports success. Inside the shared `release-<repo>` group it would wait as the pending run behind the release still publishing, and GitHub keeps one pending run per group, so the next nightly would cancel it and the README Release badge would show the cancelled run.

### 3. `determinism-check` — 4 sharded reproducibility proofs

A reusable workflow fans the determinism harness across four shards (one per host/target family). Each shard builds the release N times, asserts every produced byte is identical across runs, and uploads its hermetic `dist-<shard>` artifact for the publish job to consume. Manifests carry a `-<shard-label>` suffix so the four uploads merge without collision.

```yaml
# not an anodizer config
  determinism-check:
    name: Determinism
    needs: tag
    if: needs.tag.outputs.tagged == 'true'
    strategy:
      fail-fast: false
      matrix:
        include:
          - { shard: ubuntu-latest,    os: ubuntu-latest }
          - { shard: macos-latest,     os: macos-latest }
          - { shard: windows-x86_64,   os: windows-latest }
          - { shard: windows-aarch64,  os: windows-latest }
    runs-on: ${{ matrix.os }}
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
          ref: ${{ needs.tag.outputs.sha }}
      - uses: tj-smith47/anodizer-action@v1
        with:
          determinism: true
          preserve-dist: "true"     # write hermetic dist to ./preserved-dist
          shard-label: ${{ matrix.shard }}
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
```

`determinism: true` is the entire body of a shard — the action installs Rust, the cross-build deps, `rustup target add`s the configured triples for the shard's OS, and runs `anodizer check determinism`. See [Determinism](@/docs/advanced/determinism.md) for the harness semantics and [`preserve-dist`](@/docs/ci/anodizer-action.md#determinism-harness) for the artifact contract.

### 4. `release` — publication of the proven bytes

The publish job downloads and merges all four shards' preserved dist, asserts every shard arrived, then runs `release --publish-only`. **It does not rebuild** — it publishes the byte-stable artifacts the shards already proved. `--skip=npm,pypi,cargo` leaves the OIDC publishers to the standalone workflow dispatched below.

The shards sign with throwaway keys, so this job is where the release keys are used. Before it uploads anything it runs four stages in order:

| Stage | Header | What it does |
|---|---|---|
| `package-sign` | `Signing packages` | replaces the signature inside each deb, rpm, apk and source rpm with one made by the key its `signature:` block names |
| `checksum` | `Computing checksums` | writes the checksum files from the packages as they now are |
| `attest` | `Generating attestations` | writes the attestation subjects and statement from those digests |
| `sign` | `Signing artifacts` | writes the detached signatures |

The job therefore needs, beside the publisher secrets: each package key (the file a deb or rpm `key_file` names, the PEM key an apk `key_file` names, the keyring key a source rpm names), its passphrase variable, `gpg`, and `openssl` when an apk is signed. `anodizer preflight --publish-only` in the preflight job checks all of it before a tag exists. The variables and the lines the stage prints are on the [nfpm page](@/docs/packages/nfpm.md#signatures-in-a-build-then-publish-release).

```yaml
# not an anodizer config
  release:
    name: Publish Release
    needs: [tag, determinism-check]
    # !cancelled() matters: it lets the explicit gate govern when
    # determinism-check is skipped (the re-publish path). Without it GHA
    # applies an implicit success() and skips the publish. Exclude both
    # failure AND cancelled — a cancelled shard leaves the merged dist partial.
    if: ${{ !cancelled() && needs.tag.outputs.tagged == 'true' && needs.determinism-check.result != 'failure' && needs.determinism-check.result != 'cancelled' }}
    runs-on: ubuntu-latest
    permissions:
      contents: write
      id-token: write
      packages: write
      attestations: write
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
          ref: ${{ needs.tag.outputs.sha }}
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          download-dist: true        # merge all dist-* shards
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: release --publish-only --skip=preflight,npm,pypi,cargo
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          # …the same publish-secret env block the preflight job validated…
```

There is **no workflow-side rollback step**: a pipeline failure leaves the tag and everything published exactly where it stopped ([`on_failure: hold`](@/docs/advanced/release-resilience.md#release-on-failure)). Recovery is re-running the identical `release` command — publishers [converge](@/docs/advanced/release-resilience.md#convergent-re-run) — or `anodizer tag rollback` for deliberate withdrawal.

### 5. `dispatch-oidc` → `publish-oidc.yml` — OIDC publishers on a hosted runner

Three publishers authenticate from a GitHub Actions OIDC identity that the registry only honours from a github-hosted runner: **npm** provenance (issued from the id-token; a self-hosted runner 422s and degrades to a non-provenance publish), **pypi** [Trusted Publishing](@/docs/publish/pypi.md), and **cargo** [crates.io Trusted Publishing](@/docs/publish/crates-io.md#trusted-publishing-oidc) (`auth: oidc` exchanges the id-token for a short-lived upload token — no stored `PYPI_TOKEN` / `CARGO_REGISTRY_TOKEN`). The main publish skips all three.

The OIDC leg uploads no deb, rpm, apk or source rpm, so it does not sign
them and leaves them out of its attestation subjects (`left N packages out
of the attestation subjects — no selected publisher uploads a package`); the
publish job, which uploads the packages, attests them as it publishes them.

The OIDC leg runs the same pipeline, so its own
[`verify_release`](@/docs/advanced/verify-release.md) gate probes what that leg
published — the crates.io index, the npm registry and the PyPI index — before
the run reports success.

These do **not** run as a job inside `release.yml`. crates.io and PyPI Trusted Publishing accept only `push`, `release`, and `workflow_dispatch` — they **reject the `workflow_run` event** `release.yml` fires on (`400 "does not support the workflow_run event trigger"`), and the OIDC `event_name` claim is fixed per workflow-run, so no job inside `release.yml` can present an accepted trigger. So the OIDC publishers live in a standalone **`publish-oidc.yml`** (`on: workflow_dispatch`), and a small `dispatch-oidc` job triggers it via the Actions API and waits on its verdict — the release run still reflects the OIDC leg's pass/fail. A reusable `workflow_call` workflow would not work either: it inherits the caller's `workflow_run` event.

```yaml
# not an anodizer config
  # In release.yml: dispatch the standalone workflow and block on its result.
  dispatch-oidc:
    name: Dispatch OIDC publish
    needs: [tag, release]
    # always() keeps this job from being skipped when an upstream job is
    # skipped; the result check runs it only after a real publish.
    if: ${{ always() && needs.release.result == 'success' }}
    runs-on: ubuntu-latest
    permissions:
      contents: read
      actions: write        # dispatch publish-oidc.yml via the Actions API
    steps:
      - uses: actions/checkout@v7
      - uses: ./.github/actions/dispatch-and-wait
        with:
          workflow: publish-oidc.yml
          github-token: ${{ secrets.GITHUB_TOKEN }}
          inputs: |
            sha=${{ needs.tag.outputs.sha }}
            dist_run_id=${{ needs.tag.outputs.dist_run_id || github.run_id }}
```

```yaml
# not an anodizer config
  # In publish-oidc.yml: on: workflow_dispatch — an accepted Trusted-Publishing trigger.
  publish-oidc:
    name: Publish OIDC (npm, PyPI, crates.io)
    runs-on: ubuntu-latest
    permissions:
      contents: read
      id-token: write
      attestations: write
    steps:
      - uses: actions/checkout@v7
        with: { ref: ${{ inputs.sha }} }
      - uses: ./.github/actions/download-preserved-dist
        with: { run-id: ${{ inputs.dist_run_id }} }
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          # --publishers npm,pypi,cargo picks the publishers that run: it deselects
          # every publisher outside the hosted set (including github-release) and
          # self-skips the sign loops, so this runner is never asked for cosign/GPG
          # material — none of npm, pypi, cargo consumes it. It uploads no package
          # either, so it needs no package key and prints
          # "skipped package-sign — no selected publisher uploads a package".
          args: release --publish-only --publishers npm,pypi,cargo --skip=preflight
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}
          # No NPM_TOKEN: all three publishers authenticate through this job's
          # OIDC context. Publish a brand-new npm package once with a token from
          # a separate token-only workflow, then it publishes via OIDC here.
```

> **`dist_run_id` on a fresh cut.** When the tag is freshly issued, `dist_run_id` is empty and the preserved `dist-*` artifacts live under the release run's own `github.run_id` — so `release.yml` passes `dist_run_id || github.run_id`. The dispatched run has a different id and cannot fall back on its own; the caller must hand it the right run to download from.

## The version-bump model (consumer level)

The `tag` job decides whether to cut a release — and which part to bump — from the commit range since the last tag. You drive it from commit messages; nothing else is required.

**Explicit tokens** (whole-word, anywhere in any commit subject/body in the range) are operator intent and always win:

| Token | Bump | `v1.4.2` → |
|-------|------|------------|
| `#major` | major | `v2.0.0` |
| `#minor` | minor | `v1.5.0` |
| `#patch` | patch | `v1.4.3` |
| `#none` | none — no release | (skips) |

**Conventional commits** are read when no explicit token is present:

| Commit prefix | Bump |
|---------------|------|
| `feat!:` / `BREAKING CHANGE:` | major |
| `feat:` | minor |
| `fix:` / `perf:` / `revert:` | patch |
| `chore`/`docs`/`style`/`refactor`/`test`/`build`/`ci` | none |

Precedence, highest first: **explicit `#major`/`#minor`/`#patch`** → **`#none`** → **conventional marker** → **`default_bump`** (config, default `none`). A `#none` anywhere in the range holds every inferred bump, so a fix can be pushed without releasing it; only an explicit token outranks it, and an explicit token is never demoted.

```bash
# These commits, since the last tag:
fix: handle empty target list        # → patch
ci: tighten the workflow #none       # → none, and it vetoes the fix above
# Result: no release. The fix ships with the next range that carries no #none.
```

```bash
git commit -m "feat: add cloudsmith publisher #minor"   # explicit token → minor
git commit -m "chore: bump deps #none"                  # chore + #none   → no release
git commit -m "fix!: drop the legacy flag"              # conventional!   → major
```

> **Pre-1.0:** while the major version is `0`, `bump_minor_pre_major: true` demotes an *inferred* breaking change to a minor bump (stays `0.x`). Only an explicit `#major` (or a manual `Cargo.toml` bump) reaches `1.0.0`. See [Auto-Tagging → Pre-1.0 demotion](@/docs/advanced/auto-tagging.md#pre-1-0-demotion).

The full precedence table, the `Cargo.toml`-ahead guard, and every `tag:` config field live in [Auto-Tagging](@/docs/advanced/auto-tagging.md).

## Separate CI, tag, and publish jobs

| Concern | Where it lives | Why |
|---------|----------------|-----|
| Environment, credentials, one-way-door state | `preflight` | Catch a missing/mangled secret, an unreachable endpoint or an already-published version **before** a tag exists; the release jobs pass `--skip=preflight` |
| Version decision | `tag` | One commit-driven bump + atomic push; downstream gates on `tagged` |
| Reproducibility | `determinism-check` | Prove every byte is reproducible across hosts before any of it ships |
| Publishing | `release` | Ship the **proven** bytes; a partial failure holds in place and recovers by re-running |
| OIDC publishers (npm provenance, PyPI + crates.io Trusted Publishing) | `dispatch-oidc` → `publish-oidc.yml` | crates.io/PyPI reject `workflow_run`, so a standalone `workflow_dispatch` workflow runs them on an accepted trigger + github-hosted runner |

For the lighter-weight shapes — single-crate tag-push, lockstep workspace, per-crate fan-out — see [Release Workflow Strategies](@/docs/ci/release-workflows.md), which presents a decision tree and a canonical YAML per shape.

## See also

- [GitHub Actions](@/docs/ci/github-actions.md) — quick-start release jobs
- [anodizer-action reference](@/docs/ci/anodizer-action.md) — every input and output
- [Release Workflow Strategies](@/docs/ci/release-workflows.md) — pick a shape for your repo
- [Auto-Tagging](@/docs/advanced/auto-tagging.md) — the full version-bump model
- [Determinism](@/docs/advanced/determinism.md) — the reproducibility harness
- [Preflight](@/docs/general/preflight.md) — the one engine the pre-tag job and `anodizer release` both run
- [Release Resilience](@/docs/advanced/release-resilience.md) — convergent re-run, `on_failure: hold`, and `tag rollback`
