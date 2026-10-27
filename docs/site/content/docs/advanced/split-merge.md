+++
title = "Split / Merge (Distributed Builds)"
description = "Fan out cross-platform builds across parallel CI jobs and merge them into a single release"
weight = 55
template = "docs.html"
+++

Split/merge lets you build binaries for each platform on native CI runners (Linux, macOS, Windows) in parallel, then collect all the artifacts on one final job that creates the release.

This avoids slow cross-compilation and lets each job run on hardware that matches its target OS.

> If your CI already runs the [determinism harness](@/docs/advanced/determinism.md), prefer `preserve-dist` + `release --publish-only` — the harness's per-platform builds are already byte-stable, so a separate split/merge matrix repeats work.

## Overview

1. **Matrix jobs** — each job runs `anodizer release --split` on its native runner. This builds only the binaries for that job's platform and writes a `context.json` (artifacts list + git state) to a `dist/<platform>/` subdirectory.
2. **Artifact handoff** — each job uploads its `dist/<platform>/` directory as a CI artifact.
3. **Merge job** — a final job downloads all platform artifacts, restores them into `dist/`, then runs `anodizer continue --merge` (or `anodizer release --merge`). This loads the per-platform contexts, merges all artifacts, and runs all post-build stages: archives, checksums, signing, release upload, publishing, announcements.

## Config

```yaml
partial:
  by: os    # "os" (default) or "target"
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `by` | string | `os` | How to group targets into split jobs: `os` (one job per OS) or `target` (one job per full target triple). |

### `by: os` (recommended)

All architecture variants for the same OS run in a single job. A project with targets `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` produces one Linux job.

### `by: target`

Each unique target triple gets its own job. Use this when you need each architecture to run on different hardware (e.g., building native arm64 on a Graviton runner).

## Target selection in split jobs

Each split job determines which targets to build using this priority chain:

1. `TARGET` environment variable — exact target triple (e.g. `x86_64-unknown-linux-gnu`).
2. `ANODIZER_OS` + optional `ANODIZER_ARCH` environment variables — filter by OS/arch.
3. Host auto-detection via `rustc -vV`, interpreted according to `partial.by`.

`--single-target` is the first rung spelled as a flag: it sets `TARGET` to the
host triple, so the shard ends up under `dist/<triple>/` even when `partial.by`
is `os`. That does not change how the merge sees it. `matrix.json` is keyed on
the `partial.by` axis, and `--merge` identifies every shard by the targets its
artifacts were built for, folded onto that same axis, so a shard written by
`release --split --single-target` (or `TARGET=x86_64-unknown-linux-gnu release
--split`) reconciles against the `linux` matrix entry exactly like one written
by a plain `release --split`:

```console
$ anodizer release --snapshot --split --single-target
   • building for x86_64-unknown-linux-gnu in split mode (dist/x86_64-unknown-linux-gnu)
   • wrote 2 artifacts + context to ./dist/x86_64-unknown-linux-gnu/context.json
   • wrote matrix to ./dist/matrix.json (1 entries, split by os)
$ anodizer release --snapshot --merge
   • running in merge mode (post-build stages)...
   • loaded 2 artifacts from 1 context
```

## CLI commands

### `anodizer release --split`

Builds only the binaries for the current platform and writes output to `dist/<platform>/context.json`. No release is created; no signing or publishing happens.

```
anodizer release --split
```

### `anodizer release --merge`

Loads all `context.json` files from `dist/*/` subdirectories, merges the artifact lists, and runs the full post-build pipeline (archives, checksums, signing, release, blob storage, publish, announce).

When `dist/` holds no `context.json` at all, `--merge` resumes from the
`artifacts.json` manifests a full run wrote instead — the same bare JSON
array `anodizer release` writes at the end of every run, at `dist/` or one
level down — so a completed build can be re-driven through the post-build
stages without a split leg:

```console
$ anodizer release --snapshot                # writes dist/artifacts.json
$ anodizer release --snapshot --merge
   • running in merge mode (post-build stages)...
   • loaded 6 artifacts from 1 artifacts.json manifest
```

```
anodizer release --merge
```

### `anodizer continue --merge`

Equivalent to `anodizer release --merge`. Preferred for the merge job to make the intent explicit.

```
anodizer continue --merge
```

### Dry run

Both `--split` and `--merge` respect `--dry-run`, each on its own:

```
anodizer release --split --dry-run
anodizer continue --merge --dry-run
```

A dry-run split builds nothing and writes nothing into `dist/`, so the next
real run still finds it empty. It names what a real split would write, above
the Summary:

```text
   • (dry-run) would write 1 artifact + context to ./dist/x86_64-unknown-linux-gnu/context.json
```

A dry-run merge reads the shards that real split jobs wrote (each job's
`dist/` downloaded into one `dist/`) and runs the post-build stages without
publishing. After a dry-run split there is no shard to read, and the merge
stops:

```text
       Error merge: no split context (context.json or artifacts.json) in ./dist; run `anodizer release --split` first (a dry-run split writes nothing)
```

## Artifact handoff

Each `--split` job writes its output to:

```
dist/
  linux/          # or "darwin", "windows", or full triple if by: target
    context.json  # artifact list + git state for this platform
    myapp         # compiled binary
    ...
```

The `context.json` file contains the artifact metadata (paths, kinds, checksums) and git context (tag, commit, branch, template variables). The merge job uses this to reconstruct the artifact registry without rebuilding.

A `dist/matrix.json` file is also written (on the first `--split` run) listing the CI matrix entries with runner suggestions. The merge step cross-checks the shards it finds against it: every matrix entry must be covered by the targets some shard built, and no shard may cover a target outside the matrix. A shard is identified by its artifacts' targets folded onto the `partial.by` axis; the name of the `dist/` subdirectory it wrote is not read, so the selection flags a split job ran with cannot make the merge miscount it.

## GitHub Actions example

Uses [`tj-smith47/anodizer-action`](@/docs/ci/anodizer-action.md) with built-in
`upload-dist` / `download-dist` to handle artifact handoff:

```yaml
# not an anodizer config
name: Release

on:
  push:
    tags:
      - "v*"

jobs:
  build:
    name: Build (${{ matrix.target }})
    strategy:
      matrix:
        include:
          - target: linux
            runner: ubuntu-latest
          - target: darwin
            runner: macos-latest
          - target: windows
            runner: windows-latest
    runs-on: ${{ matrix.runner }}
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0

      - uses: tj-smith47/anodizer-action@v1
        with:
          install-rust: true
          install: zig,cargo-zigbuild
          upload-dist: true           # uploads dist/ as dist-$RUNNER_OS
          args: release --split --clean
        env:
          ANODIZER_OS: ${{ matrix.target }}
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}

  release:
    name: Release (merge)
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0

      - uses: tj-smith47/anodizer-action@v1
        with:
          auto-install: true
          download-dist: true         # downloads + merges dist-* artifacts
          args: continue --merge
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
```

`upload-dist: true` uploads the split job's `dist/` directory as an artifact
named `dist-$RUNNER_OS` (`dist-Linux`, `dist-macOS`, `dist-Windows`).
`download-dist: true` in the merge job downloads every `dist-*` artifact and
merges them into `dist/` in the expected layout, fails the job if no split
context files are found.

If you need to manage artifacts manually (e.g., a non-GitHub runner), upload
each split job's `dist/<platform>/` and download them into `dist/` in the
merge job — the subdirectory names must match the `dist/<platform>/` layout
written by `--split`, which depends on your `partial.by` setting.

## Merge pipeline stages

When `--merge` runs, it executes all post-build stages in order:

1. Archives
2. nFPM (Linux packages)
3. Snapcraft
4. DMG
5. MSI
6. PKG
7. Source archive
8. Changelog
9. Checksums
10. Sign
11. Release (GitHub/GitLab)
12. Publish (Homebrew, Scoop, crates.io, etc.)
13. Docker
14. Blob storage
15. Announce

Use `--skip` to skip individual stages during merge:

```
anodizer continue --merge --skip docker,announce
```

## `publish --merge` / `announce --merge`

Beyond `release --merge` / `continue --merge`, anodizer also accepts
`--merge` on the publish-only and announce-only commands so the merge
step can be broken into smaller pieces (for example, one machine signs +
uploads to GitHub, a second machine fan-outs to package managers, a
third announces). These match GoReleaser Pro's
`goreleaser publish --merge` / `goreleaser announce --merge`.

```bash
anodizer publish  --merge   # loads dist/<subdir>/context.json shards, runs publish pipeline
anodizer announce --merge   # loads dist/<subdir>/context.json shards, runs announce pipeline
```

Both modes use the same shard-loader (and the same
worker-completeness + collision checks) as `release --merge`.

## Divergence from GoReleaser

The split layout aligns with GoReleaser's `dist/$GOOS` shape **only for
`partial.by: os`** — `dist/linux`, `dist/darwin`, `dist/windows` are
written byte-for-byte the same in both tools. The other variants
diverge:

| `partial.by` / variant   | GoReleaser layout       | Anodizer layout                  |
|--------------------------|-------------------------|----------------------------------|
| `by: os` (default)       | `dist/$GOOS`            | `dist/<os>` (same)               |
| `by: target`             | `dist/$GOOS_$GOARCH`    | `dist/<rust-triple>` (full triple) |
| anodizer `--targets=<csv>` | not present             | `dist/targets-<first-triple>` (harness only) |

**Cross-tool migration is one-way:** shards produced by one tool cannot
be merged by the other. If you are migrating an existing GoReleaser
project, regenerate every shard with anodizer on the next release, so
no merge mixes the two layouts.

## Idempotency

Re-running `anodizer release --split` on the same shard against the
same source tree writes a byte-identical `dist/<subdir>/context.json`
(provided the inputs — git HEAD, env vars, timestamps via
`SOURCE_DATE_EPOCH` or `metadata.mod_timestamp` — are stable). The
merge step's loader uses sorted shard iteration so the merged artifact
order is also deterministic.

Re-running the merge after a transient publish failure does not
re-compile: the merge builds nothing. It does run the `before:` hooks again,
as every invocation that runs the build-side pipeline does, and fires the
`after:` hooks once its publish is through (see
[Where each lane runs](@/docs/general/hooks.md#where-each-lane-runs)).
