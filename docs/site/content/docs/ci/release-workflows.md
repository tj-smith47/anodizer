+++
title = "Release Workflow Strategies"
description = "Pick the right workflow shape for your repo: single-crate, lockstep workspace, per-crate workspace, hybrid groupings, or split-CI governance."
weight = 5
template = "docs.html"
+++

Read this page when you have a Rust workspace (single or multi-crate) and need to wire GitHub Actions release jobs. It covers the decision tree, the CLI building blocks, six copy-pasteable canonical strategies, and the anti-patterns that make workspace releases racy or wasteful.

## Decision tree

```
single crate                                     → Strategy A
workspace with [workspace.package].version        → Strategy B  (lockstep)
workspace with per-crate [package].version
  ├─ all crates release together                  → Strategy C1 (batched)
  ├─ subset lockstep, others independent          → Strategy C-hybrid
  └─ each crate releases on its own cadence       → Strategy C3 (fan-out)
add governance or secrets boundary                → wrap any of above with D
```

The shape comes from where each crate's version is written. A non-empty `workspaces:` block makes each group tag on its own cadence. Without one, crates that all inherit `[workspace.package].version` (`version.workspace = true`) are lockstep whatever their tag prefixes, and crates writing their own `[package].version` under distinct prefixes (`core-v`, `cli-v`) tag on their own cadences. The [version-source table](@/docs/advanced/monorepo.md#workspace-shapes) lists every combination.

## Building blocks

| Command | Detects from | Emits |
|---------|--------------|-------|
| `anodizer tag` | Cargo.toml shape + `.anodizer.yaml` | bump commit + per-crate tags; step outputs `crates` (JSON array) and `versions` (JSON object: crate→version) |
| `anodizer release` | tags at HEAD (or preserved-dist subdirs) | topo-ordered publish across all tagged crates |
| `anodizer release --crate X` | explicit override | single-crate publish |
| `anodizer check determinism --preserve-dist <dir>` | — | hermetic dist tree; per-crate subdir when `--crate` is also set |
| `anodizer release --publish-only` | preserved-dist `context.json` (flat or per-crate subdirs) | consume existing dist, publish in topo order |

`anodizer tag` detects which crates have changed since their last tag, bumps versions, and creates per-crate tags in one commit — locally by default. Pass `--push` (as every recipe below does) to advance the branch and push the tags atomically so the release job can see them. The `crates` step output (a JSON array of crate names) lets downstream jobs skip entirely when nothing changed and drive matrix entries when something did.

Every strategy below is three jobs end-to-end: preflight, tag, then release. The [preflight](@/docs/general/preflight.md) job runs the whole pre-release check (environment requirements, every publisher credential, the cargo publish simulation, a reconcile at the planned version) once, before a tag exists, so a bad secret or an already-published version stops the run with nothing tagged. `anodizer release` runs the same engine itself when nothing ran it earlier; the release jobs below pass `--skip=preflight` because the pre-tag job already did. A pipeline failure leaves everything exactly where it stopped ([`on_failure: hold`](@/docs/advanced/release-resilience.md#release-on-failure), the only accepted value). Recovery is re-running the identical command; publishers [converge](@/docs/advanced/release-resilience.md#convergent-re-run) and publish nothing twice. No rollback steps belong in the workflow YAML:

```yaml
# .anodizer.yaml
release:
  on_failure: hold   # the only accepted value; also the default
```

## Canonical strategies

### Strategy A — Single crate

**Use when:** one `Cargo.toml` at the root, no workspace.

```yaml
# not an anodizer config
name: Release

on:
  workflow_run:
    workflows: [CI]
    types: [completed]
    branches: [master]
  workflow_dispatch:

concurrency:
  group: release-${{ github.repository }}
  cancel-in-progress: false

permissions:
  contents: write

jobs:
  # Run the whole pre-release check once, before a tag exists, so a bad secret
  # or an already-published version stops the run with nothing tagged.
  preflight:
    if: >-
      github.event_name == 'workflow_dispatch' ||
      github.event.workflow_run.conclusion == 'success'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: preflight
        env:
          # the same secrets the release job consumes
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}

  tag:
    needs: preflight
    runs-on: ubuntu-latest
    outputs:
      crates: ${{ steps.t.outputs.crates }}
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
          args: tag --push
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}

  release:
    needs: tag
    if: needs.tag.outputs.crates != '[]'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: release --clean --skip=preflight   # the preflight job already ran the engine
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
```

**Concurrency:** `group: release-${{ github.repository }}` — serializes the one run; `cancel-in-progress: false` so a release in flight is never killed.

**Resource cost:**

| runs | chk | rc | tc | det | sig | pub |
|------|-----|----|----|-----|-----|-----|
| 1 | 1 | 1 | 1 | optional | 1 | 1 |

**Race situation:** none — single run, single crate.

---

### Strategy B — Lockstep workspace

**Use when:** all crates in the workspace share a version via `[workspace.package].version`.

`anodizer tag` bumps the shared version, creates one workspace tag, and `anodizer release` publishes every crate in topo order.

```yaml
# not an anodizer config
name: Release

on:
  workflow_run:
    workflows: [CI]
    types: [completed]
    branches: [master]
  workflow_dispatch:

concurrency:
  group: release-${{ github.repository }}
  cancel-in-progress: false

permissions:
  contents: write
  packages: write

jobs:
  # Run the whole pre-release check once, before a tag exists, so a bad secret
  # or an already-published version stops the run with nothing tagged.
  preflight:
    if: >-
      github.event_name == 'workflow_dispatch' ||
      github.event.workflow_run.conclusion == 'success'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: preflight
        env:
          # the same secrets the release job consumes
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}

  tag:
    needs: preflight
    runs-on: ubuntu-latest
    outputs:
      crates: ${{ steps.t.outputs.crates }}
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
          args: tag --push
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}

  release:
    needs: tag
    if: needs.tag.outputs.crates != '[]'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: release --clean --skip=preflight   # the preflight job already ran the engine
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}
```

**Concurrency:** same group key as A — one live run per repo.

**Resource cost:**

| runs | chk | rc | tc | det | sig | pub |
|------|-----|----|----|-----|-----|-----|
| 1 | 1 | 1 | 1 | optional | 1 | N crates (sequential) |

**Race situation:** none — `anodizer release` publishes crates in topo order; the build wall-clock of crate N+1 covers the crates.io index propagation window for crate N.

---

### Strategy C1 — Per-crate workspace, batched release

**Use when:** crates have independent versions but always release together. The determinism harness runs per-crate in a matrix (so shards build only the targets relevant to each crate); a single `release --publish-only` job consumes the preserved-dist subdirs and publishes in topo order.

```yaml
# not an anodizer config
name: Release

on:
  workflow_run:
    workflows: [CI]
    types: [completed]
    branches: [master]
  workflow_dispatch:

concurrency:
  group: release-${{ github.repository }}
  cancel-in-progress: false

permissions:
  contents: write
  packages: write

jobs:
  # Run the whole pre-release check once, before a tag exists, so a bad secret
  # or an already-published version stops the run with nothing tagged.
  preflight:
    if: >-
      github.event_name == 'workflow_dispatch' ||
      github.event.workflow_run.conclusion == 'success'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: preflight
        env:
          # the same secrets the release job consumes
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}

  tag:
    needs: preflight
    runs-on: ubuntu-latest
    outputs:
      crates: ${{ steps.t.outputs.crates }}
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
          args: tag --push
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}

  determinism-check:
    needs: tag
    if: needs.tag.outputs.crates != '[]'
    strategy:
      fail-fast: false
      matrix:
        crate: ${{ fromJson(needs.tag.outputs.crates) }}
        shard: [linux, macos, windows-x86_64, windows-aarch64]
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          determinism: true
          preserve-dist: "true"
          # Without upload-dist nothing leaves the shard runner — preserve-dist
          # only writes preserved-dist/ locally, and the release job's
          # download-dist finds no context manifests.
          upload-dist: "true"
          shard-label: ${{ matrix.crate }}-${{ matrix.shard }}
          determinism-crate: ${{ matrix.crate }}
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}

  release:
    needs: [tag, determinism-check]
    if: needs.tag.outputs.crates != '[]'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          download-dist: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: release --publish-only --skip=preflight   # the preflight job already ran the engine
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}
```

**Concurrency:** one live run per repo; the determinism matrix runs in parallel within the run.

**Resource cost:**

| runs | chk | rc | tc | det | sig | pub |
|------|-----|----|----|-----|-----|-----|
| 1 | 1 | 1 | 1 | N crates × 4 shards | 1 | N crates (sequential) |

**Race situation:** none — all crates build deterministically under one run; `--publish-only` iterates in topo order.

#### Pitfalls in adapting this structure

**Uploading `preserved-dist/` with your own `actions/upload-artifact` step.**
If you replace `upload-dist: "true"` with a manual upload step (e.g. to control
artifact naming), you MUST set `include-hidden-files: true`. The upload
action's v4+ default excludes hidden files, silently stripping dist
dot-directories (`.completions/`, `.manpages/`) that the preserved context
manifest lists as artifacts — `release --publish-only` then fails its
hash-verify on the restored tree:

```
publish-only hash-verify: hashing preserved artifact
./dist/<crate>/.completions/<bin>/_<bin> → No such file or directory
```

**Library-only crates when you narrow the determinism matrix.** If your matrix
covers only binary crates (source-only crates have nothing to
determinism-check across OSes), a per-crate `release --publish-only --crate
<lib>` leg still refuses to start: no shard ever preserved a dist for it.
Produce one inline on the publish runner — the build-less harness is cheap
(two hermetic source-package runs, compared byte-for-byte):

```yaml
# not an anodizer config
      - name: Preserve dist (library-only determinism)
        uses: tj-smith47/anodizer-action@v1
        with:
          determinism: true
          determinism-crate: myproj-core
          preserve-dist: "true"
          shard-label: linux
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}
      # The harness scratches in ./dist during its runs; only the preserved
      # tree is the publish input.
      - name: Stage preserved dist for publish
        run: |
          rm -rf dist
          mkdir -p dist
          mv preserved-dist/myproj-core dist/myproj-core
```

**Splitting publish into per-crate jobs with rollback-on-failure.** Every
downstream leg's `if:` must require ALL upstream legs to be
success-or-skipped, its direct `needs:` parent and every leg above it. A failed upstream
leg fires rollback (deleting the run's tags) while sibling legs are still
running; each survivor then resolves the *previous* release's tag and aborts
on a tag-vs-HEAD mismatch, or worse, races the rollback's push to the release
branch. The failure mode is masked by GitHub's skip semantics: a failed leg
makes its dependent resolve `skipped`, and a naive
`result == 'success' || result == 'skipped'` check treats that as passing.

```yaml
# not an anodizer config
    # publish-bins must not run when publish-lib FAILED (rollback racing),
    # but must run when it was SKIPPED (lib not in this release's tag set).
    needs: [tag, determinism-check, publish-lib, publish-core]
    if: >-
      ${{ !cancelled() && needs.tag.result == 'success'
          && (needs.publish-lib.result == 'success' || needs.publish-lib.result == 'skipped')
          && (needs.publish-core.result == 'success' || needs.publish-core.result == 'skipped') }}
```

---

### Strategy C-hybrid — Multiple workspace groups

**Use when:** `.anodizer.yaml` has a `workspaces:` block defining named groups. Each group behaves like a mini-lockstep workspace; `anodizer tag --push` handles all groups in one invocation and one atomic push. The `crates` output lists every crate that received a new tag, regardless of which group it belongs to.

```yaml
# .anodizer.yaml
workspaces:
  - name: core-group
    crates:
      - name: myproj-core
        path: crates/myproj-core
      - name: myproj-macros
        path: crates/myproj-macros
  - name: bin-group
    crates:
      - name: myproj-bin-a
        path: crates/myproj-bin-a
      - name: myproj-bin-b
        path: crates/myproj-bin-b
  - name: standalone
    crates:
      - name: myproj-cli
        path: crates/myproj-cli
```

```yaml
# not an anodizer config
name: Release

on:
  workflow_run:
    workflows: [CI]
    types: [completed]
    branches: [master]
  workflow_dispatch:

concurrency:
  group: release-${{ github.repository }}
  cancel-in-progress: false

permissions:
  contents: write
  packages: write

jobs:
  # Run the whole pre-release check once, before a tag exists, so a bad secret
  # or an already-published version stops the run with nothing tagged.
  preflight:
    if: >-
      github.event_name == 'workflow_dispatch' ||
      github.event.workflow_run.conclusion == 'success'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: preflight
        env:
          # the same secrets the release job consumes
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}

  tag:
    needs: preflight
    runs-on: ubuntu-latest
    outputs:
      crates: ${{ steps.t.outputs.crates }}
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
          args: tag --push
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}

  determinism-check:
    needs: tag
    if: needs.tag.outputs.crates != '[]'
    strategy:
      fail-fast: false
      matrix:
        crate: ${{ fromJson(needs.tag.outputs.crates) }}
        shard: [linux, macos, windows-x86_64, windows-aarch64]
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          determinism: true
          preserve-dist: "true"
          # Without upload-dist nothing leaves the shard runner — preserve-dist
          # only writes preserved-dist/ locally, and the release job's
          # download-dist finds no context manifests.
          upload-dist: "true"
          shard-label: ${{ matrix.crate }}-${{ matrix.shard }}
          determinism-crate: ${{ matrix.crate }}
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}

  release:
    needs: [tag, determinism-check]
    if: needs.tag.outputs.crates != '[]'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          download-dist: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: release --publish-only --skip=preflight   # the preflight job already ran the engine
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}
```

**Concurrency:** one live run per repo.

**Resource cost:**

| runs | chk | rc | tc | det | sig | pub |
|------|-----|----|----|-----|-----|-----|
| 1 | 1 | 1 | 1 | tagged-crates × 4 shards | 1 | tagged crates (topo) |

**Race situation:** none — groups are resolved inside `anodizer tag` before any push; inter-group topo order is preserved by `--publish-only`.

---

### Strategy C3 — Per-crate fan-out (independent cadences)

**Use when:** crates release on genuinely independent schedules and have no cross-crate `depends_on` relationships. Each crate's tag triggers its own release run.

The workspace-level concurrency group serializes concurrent runs so a simultaneous `core-v1.1.0` and `cli-v2.3.0` push does not race at the runner level.

```yaml
# not an anodizer config
name: Release

on:
  push:
    tags:
      - "myproj-core-v*"
      - "myproj-bin-a-v*"
      - "myproj-bin-b-v*"
  workflow_dispatch:
    inputs:
      tag:
        description: "Tag to release (e.g. myproj-core-v1.2.3)"
        required: true

concurrency:
  # Serialize all release runs repo-wide; never key on the tag ref.
  group: release-${{ github.repository }}
  cancel-in-progress: false

permissions:
  contents: write
  packages: write

jobs:
  resolve:
    runs-on: ubuntu-latest
    outputs:
      crate: ${{ steps.r.outputs.workspace }}
      has-builds: ${{ steps.r.outputs.has-builds }}
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        id: r
        with:
          resolve-workspace: true
          install-only: true

  release:
    needs: resolve
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          args: release --crate ${{ needs.resolve.outputs.crate }} --clean
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}
```

**Concurrency:** `group: release-${{ github.repository }}` — the repo-wide key serializes concurrent tag pushes. Do not use `group: release-${{ github.ref_name }}`; that creates one group per tag ref, allowing parallel runs that race at the registry.

**Resource cost:**

| runs | chk | rc | tc | det | sig | pub |
|------|-----|----|----|-----|-----|-----|
| 1 per tag | 1 | 1 | 1 | 1 | 1 | 1 |

**Race situation:** minimized by the repo-wide concurrency group, but simultaneous pushes of interdependent crates can still publish in the wrong order if `cancel-in-progress` is false and run order isn't controlled. C1 or C-hybrid are safer for crates that share a `depends_on`.

---

### Strategy D — Split CI → Release (governance / secrets)

**Use when:** release secrets (signing keys, registry tokens, approval environments) must live in a separate workflow from CI, or you need a manual-approval gate before publish. Wraps any of A/B/C1/C-hybrid.

The CI workflow triggers the release workflow via `workflow_run` and passes the `crates` output through a job output. The release workflow validates that CI succeeded before tagging.

```yaml
# not an anodizer config
# ci.yml
name: CI

on:
  push:
    branches: [master]
  pull_request:

jobs:
  build-test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: dtolnay/rust-toolchain@stable
      - uses: Swatinem/rust-cache@v2
      - run: cargo test --workspace
      - run: cargo clippy --workspace -- -D warnings

  # Upload anodizer binary so release.yml can reuse it without reinstalling.
  upload-anodizer:
    needs: build-test
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - uses: dtolnay/rust-toolchain@stable
      - uses: Swatinem/rust-cache@v2
      - run: cargo build --release -p anodizer
      - uses: actions/upload-artifact@v4
        with:
          name: anodizer-linux
          path: target/release/anodizer
```

```yaml
# not an anodizer config
# release.yml
name: Release

on:
  workflow_run:
    workflows: [CI]
    types: [completed]
    branches: [master]
  workflow_dispatch:

concurrency:
  group: release-${{ github.repository }}
  cancel-in-progress: false

permissions:
  contents: write
  packages: write

jobs:
  # Run the whole pre-release check once, before a tag exists, so a bad secret
  # or an already-published version stops the run with nothing tagged.
  preflight:
    if: >-
      github.event_name == 'workflow_dispatch' ||
      github.event.workflow_run.conclusion == 'success'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          from-artifact: anodizer-linux
          artifact-run-id: auto
          artifact-workflow: ci.yml
          auto-install: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          cosign-key: ${{ secrets.COSIGN_KEY }}
          args: preflight
        env:
          # the same secrets the release job consumes
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          COSIGN_PASSWORD: ${{ secrets.COSIGN_PASSWORD }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}

  tag:
    needs: preflight
    runs-on: ubuntu-latest
    outputs:
      crates: ${{ steps.t.outputs.crates }}
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
          token: ${{ secrets.GH_PAT }}
      - name: Configure git identity
        run: |
          git config user.name  "github-actions[bot]"
          git config user.email "github-actions[bot]@users.noreply.github.com"
      # Reuse the binary CI already built.
      - uses: tj-smith47/anodizer-action@v1
        id: t
        with:
          from-artifact: anodizer-linux
          artifact-run-id: auto
          artifact-workflow: ci.yml
          args: tag --push
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}

  release:
    needs: tag
    if: needs.tag.outputs.crates != '[]'
    runs-on: ubuntu-latest
    # Optional: require manual approval before this job runs.
    environment: production
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          from-artifact: anodizer-linux
          artifact-run-id: auto
          artifact-workflow: ci.yml
          auto-install: true
          gpg-private-key: ${{ secrets.GPG_PRIVATE_KEY }}
          cosign-key: ${{ secrets.COSIGN_KEY }}
          args: release --clean --skip=preflight   # the preflight job already ran the engine
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          GPG_FINGERPRINT: ${{ secrets.GPG_FINGERPRINT }}
          COSIGN_PASSWORD: ${{ secrets.COSIGN_PASSWORD }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}
```

**Concurrency:** repo-wide group in `release.yml`; CI can fan out freely.

**Resource cost:**

| runs | chk | rc | tc | det | sig | pub |
|------|-----|----|----|-----|-----|-----|
| 2 workflows | CI + release | shared (artifact) | 1 | optional | 1 | N crates |

**Race situation:** none — `workflow_run` fires once per CI completion; the `crates != '[]'` gate skips the release job when nothing changed.

---

## Concurrency primer

| Group key | `cancel-in-progress` | Use with |
|-----------|---------------------|----------|
| `release-${{ github.repository }}` | `false` | All release strategies — serializes runs repo-wide; a release in flight is never killed |
| `ci-${{ github.ref }}` | `true` | CI workflows — cancels stale pushes to the same branch so the latest commit always runs |
| `release-${{ github.ref_name }}` | `false` | **Avoid for releases** — creates one group per tag ref, enabling parallel runs |

The `cancel-in-progress: false` requirement for release is non-negotiable: publishing to crates.io, signing artifacts, and creating GitHub Releases are partially irreversible. Killing a run mid-flight leaves artifacts in an inconsistent state.

A `workflow_run` release that a version-bump commit also triggers should send that run to a group of its own. GitHub keeps one pending run per group, so a bump-commit run waiting behind the release in flight is cancelled by the next run to queue (a nightly in the same group, say), and a cancelled run is what the workflow's status badge then shows:

```yaml
# not an anodizer config
concurrency:
  group: >-
    ${{ startsWith(github.event.workflow_run.head_commit.message, 'chore(release): bump')
    && format('release-bump-{0}', github.run_id)
    || format('release-{0}', github.repository) }}
  cancel-in-progress: false
```

## Permissions

Every release workflow needs at least `contents: write` (release creation +
tag mutation). Add the others as your strategy uses them:

| Permission | When |
|---|---|
| `contents: write` | Always (release creation, tag rollback, version_sync commits) |
| `actions: read` | When the release job downloads artifacts from a sibling workflow (`from-artifact: anodizer-linux` in Strategy D, the cross-workflow artifact pattern, `--publish-only` consuming preserved-dist from a prior `determinism-check` run). The `actions/download-artifact@v4` action requires it for `merge-multiple: true` cross-workflow downloads |
| `packages: write` | `dockers_v2[]` (GHCR), GitHub Packages npm publishes |
| `id-token: write` | `mcp.auth.type: github-oidc`, cosign keyless, any OIDC-anchored publisher |

```yaml
# not an anodizer config
permissions:
  contents: write
  actions: read          # for cross-workflow artifact downloads
  packages: write        # for ghcr.io dockers_v2 pushes
  id-token: write        # for cosign keyless / mcp github-oidc
```

## Anti-patterns

**Tag-fanout concurrency keyed per-tag-ref.** `group: release-${{ github.ref_name }}` creates a separate concurrency group for every tag, allowing N parallel release runs when N tags arrive simultaneously. Parallel crates.io publishes of `core` and `bin` race the sparse-index propagation window.

**Leader election among parallel triggered runs.** Using a lock artifact or environment variable to elect one "winner" among N simultaneously triggered runs still pays the N× resource cost (checkout, toolchain, cache hydration) before the losers bail out.

**Polling crates.io for upstream deps.** Sleeping and retrying `cargo publish` until the upstream index entry appears treats the symptom (a publish race) and leaves the cause (fan-out) in place. `anodizer release`'s topo-sorted sequential publish makes this unnecessary.

**Per-crate determinism jobs without a shared rust-cache key.** When the determinism matrix uses a different cache key per crate, each shard cold-compiles the full dependency tree. Set `Swatinem/rust-cache` to the same workspace-level key across all matrix entries.

**Bash loops invoking `anodizer tag --crate X` repeatedly.** Calling `anodizer tag` once per crate in a shell loop duplicates the change-detection logic, creates one bump commit and tag push per crate, and can trigger N downstream release runs. `anodizer tag` without `--crate` handles the entire workspace in one atomic commit + push.

**Several crates inheriting `[workspace.package].version` on separate cadences.** A crate that says `version.workspace = true` takes its version from the one shared field, so two such crates in different `workspaces:` groups cannot move apart: `anodizer tag` refuses the bump before any tag exists. List them in one group, or give each a `version` of its own. A crate writing its own `[package].version` is never rewritten to the shared one, and one that shares a tag prefix with an inheriting crate is refused, since one tag can't carry two versions. The [version-source table](@/docs/advanced/monorepo.md#workspace-shapes) lists every combination.

**`tag.skip_ci_on_bump: true` with an `on: push: tags:` release.** GitHub suppresses tag-push triggers when the tag target commit's message contains `[skip ci]`. Since the version-sync bump commit *is* the tag target, enabling `skip_ci_on_bump` under a tag-push-triggered release silently skips the release entirely. Only enable it with a `workflow_run`-triggered release, where the completed CI run is the trigger (see below).

## `[skip ci]` on the bump commit vs. the release trigger

`anodizer tag` writes a version-sync bump commit before creating the tag. By default that commit's subject does **not** carry `[skip ci]`, because the bump commit becomes the tag target and `[skip ci]` on a tag target suppresses both the master-push CI re-run **and** any `on: push: tags:` release trigger.

| Release trigger | `tag.skip_ci_on_bump` | Effect |
|---|---|---|
| `on: push: tags:` (GoReleaser-style) | **off** (default) | The bump-commit push re-runs CI (its auto-tag job no-ops); the tag push fires the release. Marking `[skip ci]` here would kill the release. |
| `on: workflow_run:` (decoupled CI → release) | may be **on** | The release is triggered by CI completion, and the tag push triggers nothing, so `[skip ci]` only skips the redundant master-push CI re-run. |

```yaml
# .anodizer.yaml — only with a workflow_run-triggered release.yml
tag:
  skip_ci_on_bump: true
```

## Migration from per-tag fan-out

The old pattern triggered one workflow run per tag and resolved the crate inside the run. Replace it with a `workflow_run` trigger and let `anodizer tag` emit the crate list.

**Before:**

```yaml
# not an anodizer config
# release.yml (old)
on:
  push:
    tags:
      - "myproj-core-v*"
      - "myproj-bin-a-v*"
      - "myproj-bin-b-v*"

concurrency:
  group: release-${{ github.ref_name }}   # per-tag group — parallel runs allowed
  cancel-in-progress: false

jobs:
  resolve:
    runs-on: ubuntu-latest
    outputs:
      crate: ${{ steps.r.outputs.workspace }}
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        id: r
        with:
          resolve-workspace: true
          install-only: true

  release:
    needs: resolve
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          args: release --crate ${{ needs.resolve.outputs.crate }} --clean
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
```

```yaml
# not an anodizer config
# ci.yml (old) — drove a bash loop
      - name: Auto-tag all workspaces
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}
        run: |
          for crate in myproj-core myproj-bin-a myproj-bin-b; do
            anodizer tag --crate "$crate" || true
          done
          git push origin HEAD || true
```

**After:**

```yaml
# not an anodizer config
# ci.yml — one step, no loop
      - uses: tj-smith47/anodizer-action@v1
        id: t
        with:
          args: tag --push
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}
```

```yaml
# not an anodizer config
# release.yml — workflow_run trigger, crates gate, topo publish
on:
  workflow_run:
    workflows: [CI]
    types: [completed]
    branches: [master]

concurrency:
  group: release-${{ github.repository }}  # repo-wide, no per-tag parallelism
  cancel-in-progress: false

jobs:
  # Run the whole pre-release check once, before a tag exists, so a bad secret
  # or an already-published version stops the run with nothing tagged.
  preflight:
    if: >-
      github.event_name == 'workflow_dispatch' ||
      github.event.workflow_run.conclusion == 'success'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          args: preflight
        env:
          # the same secrets the release job consumes
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}

  tag:
    needs: preflight
    runs-on: ubuntu-latest
    outputs:
      crates: ${{ steps.t.outputs.crates }}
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
          args: tag --push
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}

  release:
    needs: tag
    if: needs.tag.outputs.crates != '[]'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          args: release --publish-only --skip=preflight   # the preflight job already ran the engine
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}
```

Key changes:
- Trigger: `on: push: tags:` → `on: workflow_run:` (one run per CI completion)
- Concurrency group: per-tag ref → repo-wide
- CI: bash loop → single `anodizer tag` step with `crates` output
- Release: per-crate `--crate X` → `--publish-only` (topo order from tags at HEAD)
- `resolve` job: dropped — `anodizer tag` emits everything it was computing
- Preflight: one pre-tag `preflight` job; the release job passes `--skip=preflight`
