+++
title = "Determinism"
description = "Byte-stability contract, allow-list, and the anodizer check determinism harness"
weight = 7
template = "docs.html"
+++

Anodizer's broader correctness story depends on consumers being able to
independently verify that the artifacts on a release match the bytes a clean
rebuild from the same commit would produce. Without that, SHA256SUMS in a
release body is informational only; a sophisticated consumer cannot tell a
corrupted upload from an expected build-tooling drift.

This guide covers:

- The byte-stability contract.
- The gated installer formats (proven reproducible) versus the compile-time
  allow-list (genuinely exempt) — what each is and why.
- The `anodizer check determinism` harness CLI.
- `--allow-nondeterministic <name>=<reason>`, the operator escape, and its
  three audit records.
- The CI `skip_determinism` re-publish path and its integrity contract.
- Snapshot-mode `SOURCE_DATE_EPOCH` resolution.
- A worked example.

See also the companion [Reproducible Builds](@/docs/advanced/reproducible-builds.md) guide
for the user-facing config knobs that opt individual stages into byte-stable
output. This page documents the cross-pipeline contract and the verification
harness that audits it.

## The contract

Every artifact emitted by an anodizer stage MUST be byte-stable across
rebuilds of the same commit at the same anodizer version. Exceptions live on
a documented allow-list. Allow-listed artifacts carry an opt-out reason that
consumers can audit.

The mechanism is `SOURCE_DATE_EPOCH` (SDE). A run resolves one source date:
the `SOURCE_DATE_EPOCH` (or `ANODIZE_SOURCE_DATE_EPOCH`) the environment
sets, otherwise the HEAD commit's committer time. The full rules, including
how an empty or malformed value is read, are on
[Reproducible Builds](@/docs/advanced/reproducible-builds.md#the-source-date). The
determinism harness exports its value into every rebuild's environment.
Stages that emit timestamps consume SDE directly (native CycloneDX SBOM,
`tar`/`zip` writers, cosign 2.0+ signatures) or through a tool flag
(`gpg --faked-system-time`, BuildKit reproducible flags).

Every per-publisher receipt (`PublishEvidence`) carries a
`nondeterministic: Option<String>` field. `None` means byte-stable;
`Some(reason)` means allow-listed (compile-time or runtime).

## Compile-time allow-list

An artifact is allow-listed **only** when it is non-deterministic by nature
— a spec-mandated unique id or a tool's wall-clock that the producing tool
will not set from `SOURCE_DATE_EPOCH` — and that is proven by a two-build
`cmp` test, AND anodizer cannot fix it. A format that anodizer can make
byte-reproducible at a fixed SDE is **not** allow-listed; it is gated so a
real regression is caught. (Reproducible-but-allow-listed would silently
disable drift detection — the opposite of the harness's job.)

The allow-list is seeded in
[`crates/core/src/determinism.rs::seed_from_commit`](https://github.com/tj-smith47/anodizer/blob/master/crates/core/src/determinism.rs).
The installer formats below are **gated**, and none is on the allow-list. Each is
byte-identical across two builds at a fixed SDE (the value the harness
exports), proven by the cited test:

| Artifact | Proven reproducible by | Why it is gated |
|---|---|---|
| `*.crate` | `cargo package` source-tarball normalization (sorted paths, mtime set to SDE) | cargo emits byte-identical `.crate` across two builds at a fixed SDE |
| `*.rpm` | `stage-nfpm::rpm_is_byte_reproducible_across_time` | nfpm sets package mtimes to SDE; two builds `cmp`-identical |
| `*.deb` | `stage-nfpm::deb_is_byte_reproducible_across_time` | nfpm sets the `ar`/`cpio` member mtimes to SDE; two builds `cmp`-identical |
| `*.snap` | `stage-snapcraft::snap_is_byte_reproducible_across_time` | `snapcraft pack` (mksquashfs) honors SDE for the squashfs `mod_time`; two builds `cmp`-identical |
| `*.pkg` (Linux xar/mkbom/cpio) | `stage-pkg::test_flat_pkg_is_byte_reproducible_across_time` | cpio dev/ino zeroed, payload mtime fixed, xar TOC normalized and re-sealed |

The remaining entries are genuinely allow-listed (intrinsic
non-determinism, excluded from `drift_count`):

| Artifact pattern | Reason it cannot be gated |
|---|---|
| `*.msi` | WiX candle/light embeds a non-pinnable build timestamp in the MSI summary-information stream; pending proof by `msi_is_byte_reproducible_across_time` on the windows determinism shard |
| `*.dmg` | `hdiutil` writes a wall-clock volume creation date the macOS host will not set from SDE; pending proof by `dmg_is_byte_reproducible_across_time` on the macos determinism shard |
| `*.pkg` (macOS-host only) | the macOS-native `pkgbuild` path is not yet proven reproducible; pending proof by `native_pkgbuild_pkg_is_byte_reproducible_across_time` on the macos shard. **Host-keyed**: on a Linux host the `.pkg` is the proven xar path above and is gated, with no allow-list entry |
| `*.flatpak` | `flatpak build-bundle` wraps an OSTree commit whose metadata (commit object timestamp + per-object headers) is not byte-stable even at a fixed SDE; empirically confirmed non-reproducible via two-build `cmp` |
| `*.cdx.json` / `*.spdx.json` / `*.sbom.json` | SBOMs carry a spec-mandated per-document unique id (CycloneDX `serialNumber` UUID / SPDX `documentNamespace` UUID) plus a generation timestamp syft does not fix to SDE |
| `artifacts.json` | the dist manifest aggregates every artifact's size+digest (including allow-listed non-deterministic SBOMs); a derivative signal — each indexed artifact is drift-checked independently |

Each allow-listed pattern also carries its `.sha256` sidecar (the sidecar
hashes a non-deterministic source, so it is itself non-deterministic).

Notably absent from the table (intentional, post-M10 cleanup): Docker
image manifest descriptors, Docker image blobs, NSIS-emitted `.exe`
installers, Apple notarization receipts, and external public-TSA
signatures. These artifacts mutate inside side-effect stages
(`crate::determinism_runner::SIDE_EFFECT_STAGES`) and are reproducible
by virtue of being skipped during determinism rebuilds; the harness
never diffs them. NSIS `.exe` files only appear on Windows/Wine runs,
where operators can use the runtime `--allow-nondeterministic
<name>=<reason>` flag, so no compile-time entry is kept for them. The Docker stage's only `dist/` output is a `.digest` text
file (content-addressable sha256), which is byte-stable without
allow-listing.

## `anodizer check determinism`

The verification harness is a leaf of `anodizer check`:

```
anodizer check config [--workspace=<name>]
anodizer check determinism \
  --runs=<N> \
  --stages=<subset> \
  --targets=<csv> \
  --report=<path> \
  --preserve-dist=<path> \
  [--snapshot | --no-snapshot]
```

| Flag | Default | Description |
|---|---|---|
| `--runs=<N>` | `2` | Number of from-clean rebuilds to diff against each other. |
| `--stages=<subset>` | host-OS partition | Absent or empty resolves to every produce-stage the host can natively build, intersected with the producers your config configures: the always-on `build,archive,sbom,sign,checksum` plus the OS-native installer/package formats. Pass a comma-separated subset (e.g. `build,archive,sbom,sign,checksum`) to restrict. An explicitly typed stage hard-fails on a missing tool; host-default stages warn-skip. |
| `--targets=<csv>` | (all) | Restrict the harness to a comma-separated subset of configured target triples (forwarded to the child `anodizer release` subprocess). Used by the sharded release matrix so each runner only validates targets it can natively build. |
| `--report=<path>` | `<dist>/run-<id>/determinism.json`, under the configured dist (`./dist` by default) | JSON report destination. |
| `--preserve-dist=<path>` | off | On passing, copy run-0's `<worktree>/dist/**` to `<path>` and emit `<path>/context.json`. The release workflow's `release --publish-only` step consumes this directly — eliminating a separate recompile job. The preserved packages carry the check's throwaway signature, which the publish run replaces (see [Package signatures in a preserved dist](#package-signatures-in-a-preserved-dist)). See [Preserved raw binaries layout](#preserved-raw-binaries-layout) for how `binary_signs:` source binaries are mirrored alongside dist. |
| `--snapshot` / `--no-snapshot` | auto | Force snapshot mode on or off for the child release subprocess. Default: auto — `--no-snapshot` when HEAD is at a tag (`git describe --tags --exact-match HEAD` succeeds), `--snapshot` otherwise. Mutually exclusive. |

Scope: build-side only. The harness runs every produce-stage the host can
natively build and byte-compares the result — archives, checksums, SBOMs,
signatures, and the OS-native package/installer formats (Linux:
nfpm/snapcraft/srpm/appimage/flatpak/makeself; macOS: appbundle/dmg/pkg;
Windows: msi/nsis). It never fires the credential- or registry-touching
publish-side stages (`notarize`, `release`, `publish`, `blob`,
`snapcraft-publish`, `announce`, `verify-release`). Doubling `--runs=N` is
safe in any environment because no external side effects fire. The
`before` hook lanes run on every rebuild, since they stage build inputs;
the `after` lanes, root and per-crate, do not, and fire once on the
`release --publish-only` run that ships the preserved dist (see
[Where each lane runs](@/docs/general/hooks.md#where-each-lane-runs)).

### What the check signs with

The rebuilds never see a release key: the environment drops every credential
before a build starts. So that the sign stage and the package signatures still
run and are compared, the check makes throwaway keys of its own and hands
them to every rebuild:

| Variable the rebuilds see | Throwaway material | Signs |
|---|---|---|
| `COSIGN_KEY`, `COSIGN_PASSWORD` | a cosign key pair | `signs:` / `binary_signs:` through cosign |
| `GNUPGHOME`, `GPG_FINGERPRINT`, `GPG_KEY_PATH` | a GPG key in a keyring of its own, exported to a file | `signs:` through gpg, and the signature inside each deb, rpm and source rpm |
| `APK_PRIVATE_KEY_PATH` | an RSA key (made when `openssl` is installed) | the signature inside each apk |

Both rebuilds use the same keys, so a signed package is compared byte for
byte like any other artifact. The keys exist for one run of the check and
are deleted with it. Nothing signed with them is meant to reach a user: the
`release --publish-only` run that ships a preserved dist makes every detached
signature again with the release keys, and replaces the signature inside
each package (see
[Package signatures in a preserved dist](#package-signatures-in-a-preserved-dist)).

Each run executes inside a freshly-constructed environment:

| Variable | Behavior |
|---|---|
| `CARGO_HOME` | Per-run tmpdir under the worktree (`.det-tmp/cargo/`); never shared across runs. |
| `CARGO_TARGET_DIR` | Per-run tmpdir under the worktree (`.det-tmp/target/`); never shared. |
| `RUSTUP_HOME` | Inherited from host when set; otherwise synthesized as `<host HOME>/.rustup` so rustup can dispatch a toolchain in the sealed env. |
| `RUSTUP_TOOLCHAIN` | Forwarded whenever it is set where the harness starts. It then overrides every `rust-toolchain` / `rust-toolchain.toml` in the worktree, the root's and each crate's, as it does for the cargo build of a release started the same way. rustup sets it for every process it launches, so `cargo run -- check determinism` forwards rustup's choice even when nobody set it (its default toolchain, or the toolchain file of the directory cargo ran in); run the built or installed binary to let each crate's toolchain file decide, as the CI shard and `task check:determinism` do. Unset, rustup picks each build's toolchain from the worktree's toolchain files, else its default. `-v` names the toolchain: `rebuild toolchain: RUSTUP_TOOLCHAIN=1.100.0 (set in the environment), forwarded to every rebuild; it overrides every rust-toolchain file in the worktree, as it does for a release started the same way`. |
| `SOURCE_DATE_EPOCH` | Computed once per harness invocation; exported into every run. |
| `TMPDIR`, `HOME` | Per-run tmpdirs under the worktree to neutralize dot-file influence on build scripts. |
| `PATH` | Inherited from host verbatim. Two harness runs from the same host process see identical PATH, so determinism is preserved without per-platform allow-list maintenance. |
| `RUSTFLAGS` | `--remap-path-prefix=<worktree>=/anodizer` is appended (plus `<cargo_home>=/cargo` and `<cargo_target>=/target`) so absolute paths don't leak into the binary. Host-supplied RUSTFLAGS are preserved. |
| `CARGO_TARGET_<MSVC_TRIPLE>_RUSTFLAGS` | Injects MSVC determinism flags (`/Brepro`, `/OPT:NOICF`, `/INCREMENTAL:NO`, `/DEBUG:NONE`, `-C strip=symbols`, `-C codegen-units=1`) for the two `*-pc-windows-msvc` targets. On Windows, also appended to global `RUSTFLAGS` so the host build (e.g. a `before:` hook's `cargo run`) is reproducible too. |
| Linux / macOS env | Everything else stripped except an identity-only allow-list: `CI`, `RUSTUP_HOME`, `RUSTUP_TOOLCHAIN`, the color preferences `NO_COLOR` and `ANODIZER_COLOR`, plus the named identity vars `GITHUB_REPOSITORY`, `GITHUB_SHA`, `GITHUB_REF`, `GITHUB_REF_NAME`, `GITHUB_RUN_ID`, `GITHUB_RUN_NUMBER`, `GITHUB_WORKFLOW`, `GITHUB_ACTOR`, `RUNNER_OS`, `RUNNER_ARCH`, `RUNNER_NAME`. |
| Windows env | Inverse: inherits the full host env (MSVC's `VC*` / `VS*` / `INCLUDE` / `LIB` / `LIBPATH` / `WindowsSdk*` / `UCRT*` plus `PROGRAMFILES*` / `WINDIR` / `SystemRoot` / `USERPROFILE` / `APPDATA` / `LOCALAPPDATA` / `TEMP` / `TMP` / `PATHEXT`) then drops a credential deny-list (`GITHUB_TOKEN`, `CARGO_REGISTRY_TOKEN`, `AWS_*`, `COSIGN_*`, `GPG_*`, ...), a suffix sweep (`_TOKEN` / `_KEY` / `_SECRET` / `_PASSWORD` / `_PASSPHRASE` / `_CREDENTIALS`), `ACTIONS_*`, and any `GITHUB_*` / `RUNNER_*` not on the identity allow-list (e.g. `RUNNER_TEMP`, `GITHUB_WORKSPACE`, which hold host workflow state). |

The workspace under test is obtained via `git worktree add` rooted at the
release commit, so gitignored files (notably `target/`, `dist/`,
`node_modules/`) cannot leak between runs.

A toolchain file is the exception. A `rust-toolchain` or
`rust-toolchain.toml` that git does not track (ignored or untracked) at the
repository root or in a configured crate's directory selects the compiler
the release build uses, so before the first rebuild the harness copies each
one into the worktree at the same path and names it:

```text
copied crates/a/rust-toolchain.toml into the rebuild worktree: git does not track it, and it selects the toolchain
```

When a `RUSTUP_TOOLCHAIN` is forwarded, it overrides the copied file, and
the line says so:

```text
copied crates/a/rust-toolchain.toml into the rebuild worktree: git does not track it; RUSTUP_TOOLCHAIN=1.100.0 is forwarded to every rebuild and overrides it
```

A toolchain file the release commit tracks is left as the commit has it.

For each emitted artifact, the harness computes SHA256 and diffs across
runs. Artifacts whose `PublishEvidence.nondeterministic = Some(_)` are
excluded from the diff. The harness exits non-zero on any drift and prints
a report enumerating each offending artifact with a `differing_bytes_summary`
heuristic that names the first offset where the head sample diverges
(e.g. `"first diff at offset 0x108 (run0=0xd6, run1=0x51)"`).

When drift is detected, the harness also dumps the full drifted binaries
from both runs to `drift-bins/run-<N>/<artifact>` beside the report
(`<dist>/run-<id>/drift-bins/…`, under the configured dist, `./dist` by default). In CI,
the release workflow uploads this tree alongside the JSON report so
operators can `gh run download` the actual bytes and run external diff
tools (`cmp -l`, `xxd`, etc.) without re-running the harness.

The Taskfile target `task check:determinism` invokes the harness with
default args.

## The operator escape

`--allow-nondeterministic <name>=<reason>` is a per-release escape for
emergency cases where a third-party tool's reproducibility breaks
unexpectedly. Repeat the flag once per artifact; it takes no comma-separated list:

```bash
anodizer release \
  --allow-nondeterministic foo.rpm=tool-bug-1234 \
  --allow-nondeterministic bar.msi=signing-cert-rotation
```

Semantics:

- Each invocation appends to the per-run allow-list.
- Reasons may contain any characters except newline; names must match an
  emitted artifact (mismatched names error out before any publish).
- Pairs are mirrored into three audit records (see below).
- **Precedence on collision**: when a runtime opt-out names an artifact that
  also has a compile-time allow-list entry, the compile-time reason wins on
  the `PublishEvidence.nondeterministic` field and both entries appear in
  the report. The operator flag adds entries; it never overrides existing
  ones.
- **`--strict` interaction**: under `--strict`, `--allow-nondeterministic`
  is rejected at CLI parse time with a clear error pointing to this guide.
  Production releases that need an exemption must drop `--strict`, which
  already reports the elevated risk.

## The CI re-publish path: `skip_determinism`

The Release workflow's `determinism-check` job is the byte-for-byte gate
that every fresh release passes before any publisher fires. The
`skip_determinism` `workflow_dispatch` boolean (default `false`) and its
paired `dist_run_id` input let an operator **re-publish a prior run's
already-byte-proven dist** instead of rebuilding and re-proving it.

It does **not** mean "publish without determinism proof." When set, the
workflow reuses the preserved `dist-*` artifacts from an earlier Release run
— bytes that already passed the determinism gate — and re-runs only the
publish stage against them. The artifacts winget, Homebrew, and Scoop hash
are byte-identical to the ones the gate already validated, so those manifest
checksums stay valid across the re-cut.

Wiring: `skip_determinism` feeds the `resolve-release-target` action, which
sets `should_run_determinism=false`. The `determinism-check` job is then
skipped via its `if: ... should_run_determinism == 'true'` guard, and the
`release` job proceeds because it accepts a `skipped` determinism result
(`determinism-check.result == 'success' || determinism-check.result == 'skipped'`).

`dist_run_id` names the Release run whose preserved `dist-*` artifacts to
reuse. Leave it empty to auto-resolve to the newest Release run that built
the tag and still holds its `dist-*` artifacts. A run built the tag when it
started at the tag's commit, or at that commit's parent when the tag names
the `chore(release): bump` commit the run itself pushed. A named run that
built another commit, or holds no dist, is refused.

```bash
# Re-publish v0.9.0 from a prior run's proven dist, naming the run explicitly:
gh workflow run release.yml \
  -f tag=v0.9.0 \
  -f skip_determinism=true \
  -f dist_run_id=18273645

# Or let dist_run_id auto-resolve to the run that built the tag:
gh workflow run release.yml \
  -f tag=v0.9.0 \
  -f skip_determinism=true
```

**Retention limit.** This path works only while the prior run's `dist-*`
artifacts survive GitHub's 90-day artifact retention. A tag older than that
has no preserved dist to reuse, so it cannot be re-published this way — re-run
the full pipeline (which rebuilds and re-proves) instead.

**Integrity contract.** `skip_determinism` trusts the prior run's proof and
does **not** re-prove the current source. Its only honest use is re-publishing
an *unchanged*, already-proven dist — for example, recovering a release whose
determinism gate passed but whose publish failed downstream (a transient
registry error, an expired token). It must **never** be used to dodge a
determinism *failure* on changed source: doing so re-publishes bytes that no
gate ever validated and breaks the verification contract this page exists to
uphold. If the source changed, the gate must run. If the gate failed, fix the
drift — do not skip it.

## Three audit records

Every allow-listed artifact (compile-time or runtime) shows up in three
places so a consumer cannot miss it:

1. **Run summary JSON** (`--summary-json=<path>`). The `determinism_allowlist`
   key contains `compile_time` and `runtime` arrays.

2. **Determinism report** (`<dist>/run-<id>/determinism.json`). The `allowlist`
   key contains the same two arrays plus the per-artifact decision under
   `artifacts[]`.

3. **GitHub release body**. A `Non-deterministic exemptions:` section is
   appended above the SHA256SUMS block so consumers see opt-outs without
   parsing JSON. Example:

   ```
   Non-deterministic exemptions:
   - anodizer_0.2.1_linux_amd64.flatpak: flatpak build-bundle OSTree commit metadata not byte-stable
   - my-vendored-blob.bin: tool-bug-1234 (operator --allow-nondeterministic)

   SHA256SUMS:
   ...
   ```

## The determinism report

The report lives at `<dist>/run-<id>/determinism.json`, under the configured
dist (`./dist` by default; `dist: out` writes `out/run-<id>/determinism.json`),
unless `--report` names another path (single dist namespace
shared with the failure-handling run report). Shape:

```json
{
  "schema_version": 2,
  "anodizer_version": "0.2.1",
  "commit": "abc123...",
  "commit_timestamp": 1715000000,
  "runs": 2,
  "stages_under_test": ["build", "archive", "sbom", "sign", "checksum"],
  "allowlist": {
    "compile_time": [
      { "artifact": "*.flatpak", "reason": "flatpak build-bundle OSTree commit metadata not byte-stable" }
    ],
    "runtime": [
      { "artifact": "my-vendored-blob.bin", "reason": "tool-bug-1234" }
    ]
  },
  "artifacts": [
    {
      "name": "anodizer_0.2.1_linux_amd64.tar.gz",
      "path": "dist/anodizer_0.2.1_linux_amd64.tar.gz",
      "size_bytes": 5242880,
      "stage": "archive",
      "deterministic": true,
      "hash": "sha256:..."
    },
    {
      "name": "anodizer_0.2.1_linux_amd64.flatpak",
      "path": "dist/anodizer_0.2.1_linux_amd64.flatpak",
      "size_bytes": 1048576,
      "stage": "flatpak",
      "deterministic": false,
      "nondeterministic_reason": "flatpak build-bundle OSTree commit metadata not byte-stable",
      "hashes": ["sha256:...", "sha256:..."]
    }
  ],
  "drift": [],
  "drift_count": 0
}
```

The `schema_version` field — currently `2` — lets downstream CI parsers fail
loudly on a shape change.
Unknown fields are rejected on the producer side; consumers may ignore
unknown fields per JSON convention.

## Snapshot-mode SDE resolution

`anodizer release --snapshot` must produce byte-identical artifacts across
runs of the same commit at the same anodizer version. A snapshot resolves
its source date the way every run does (first match wins):

1. `SOURCE_DATE_EPOCH` env var, if set and not empty.
2. `ANODIZE_SOURCE_DATE_EPOCH` env var, if set and not empty (an older
   spelling of the same override).
3. `HEAD` commit's committer time. A dirty working tree keeps the same
   value, so successive runs against an unchanged dirty tree are
   byte-identical.

A set variable that is not a whole number of seconds stops the run with a
message naming the variable and its value.

The resolved value is a real date, and the only one the run stamps: it
becomes the cargo environment and binary mtime of a `reproducible: true`
build, archive entry mtimes, PyPI wheel and sdist timestamps, the
`org.opencontainers.image.created` docker label and SBOM timestamps.

`anodizer check determinism --snapshot` seeds its rebuilds by the same
order. Without `--snapshot` the harness seeds them from the HEAD committer
time alone.

This is what makes the harness useful pre-release: an operator can run
`anodizer check determinism --snapshot` against a dirty tree and catch drift
before tagging.

## Worked example

Run the harness with two from-clean rebuilds:

```bash
anodizer check determinism --runs=2
```

Output (abbreviated):

```
anodizer check determinism: runs=2 stages=build,archive,sbom,sign,checksum
  run 1: 18.4s  (4 artifacts emitted)
  run 2: 17.9s  (4 artifacts emitted)
  diff:  0 artifacts drifted
  allow-list:
    compile_time: *.flatpak (flatpak build-bundle OSTree commit metadata not byte-stable)
    runtime:      (none)
  report: ./dist/run-20260514T142301Z/determinism.json
PASS
```

Inspect the report:

```bash
cat ./dist/run-20260514T142301Z/determinism.json | jq '.drift_count, .artifacts[].deterministic'
```

A non-zero `drift_count` (or any `deterministic: false` without a matching
`nondeterministic_reason`) is a release blocker. Run the harness with
`--stages=<offending-stage>` to bisect, then fix the underlying source of
drift (timestamp embed, file-order non-determinism, embedded GUID).

### `--publish-only` auto-enables `resume_release`

When `anodizer release --publish-only` runs, `resume_release` is automatically
set to `true`. This lets the publish-only job proceed even when the release
stage previously uploaded some assets (the prior determinism-harness run on the
same tag left a partial release on disk). Without this implicit flag, the release
stage would refuse to continue after detecting leftover assets and bail with a
"prior report.json exists" error.

Operators do not need to pass `--resume-release` manually for the standard
determinism → preserve-dist → `--publish-only` pattern.

### Package signatures in a preserved dist

A deb, rpm, apk or source rpm in a preserved dist carries a signature made
with the check's throwaway key when its `key_file` reads one of the variables
the check sets (`GPG_KEY_PATH`, `APK_PRIVATE_KEY_PATH`; a source rpm's key
name is the check's `GPG_FINGERPRINT`). A `key_file` that reads any other
variable renders blank during the check, so that package is preserved
unsigned. `anodizer release --publish-only` decides what to do with each
package from its `signature:` block and the key on the publish runner:

| The package and its config | What the publish run does |
|---|---|
| no `signature:` block for the format | leaves the package as it is |
| the run has `--skip=sign` | takes the signature out of the package; no key is read |
| the package is already signed by the configured key, the signature verifies, and the package holds no other signature | leaves it untouched and prints `<package> already carries key <key>` |
| any other package whose `key_file` renders (unsigned, signed by another key, or holding a second signature beside the key's) | signs it with the configured key, which removes every other signature it held, verifies the new signature, then writes the package |
| `key_file` renders blank and the package is unsigned | leaves it, which is what a build with a blank key produces |
| `key_file` renders blank or does not render, and the package carries a signature | fails before any publisher runs, naming the package and the variable to set |
| an msix built unsigned while its `signature.pfx_file` renders to a path | fails before any publisher runs; an msix is signed where it is built |
| no selected publisher uploads a package | skips the step: `skipped package-sign — no selected publisher uploads a package` |
| a dry run (`--dry-run`) | decides the same way, reads the key and signs in memory, and writes nothing: it prints `(dry-run) would re-sign N packages` or `(dry-run) would strip the embedded signature of N packages`, and a warning starting `a real run fails here:` for each package a real run stops at |

A run counts as uploading a package when it selects a publisher that carries
OS packages (the GitHub release, blob storage, Artifactory, a generic upload,
Cloudsmith, Gemfury), builds a docker image (a build context can hold a
package), or runs a custom publisher that takes packages.

The publish run works in this order, so every digest names the package as it
is uploaded:

| Stage | Header | What it does |
|---|---|---|
| `changelog` | `Generating changelog` | renders the release notes |
| `package-sign` | `Signing packages` | replaces or removes the signature inside each package |
| `checksum` | `Computing checksums` | hashes the packages as they now are and writes the checksum files |
| `attest` | `Generating attestations` | writes the attestation subjects and statement from those digests |
| `sign` | `Signing artifacts` | signs the artifacts, the checksum files and the statement |
| release, docker, blob, publish, announce, verify-release | | upload and verify |

`package-sign` is not a `--skip` word. A run that would write a package while
`checksum` or `attest` is in `--skip` stops before it writes anything, since
the checksum files or the attestation would name the old bytes. A checksum
or attestation file the config keeps the run from writing again
(`checksum.skip`, `attestations.skip`, for the whole config or one crate)
stops the run the same way, after the `checksum` or `attest` stage and before
`sign` and every publisher; the error names the file and the setting:

```text
checksum: ./dist/demo_1.0.0_checksums.txt still names the digests the build recorded, and this run signed 3 packages again and did not write it again: checksum.skip of crate 'app' is true. Change that for the publish run, so it writes the checksums again.
```

The remedy is the setting: deleting the file does not help, since the
artifacts manifest and `context.json` still list it. A dry run prints the
same text as a warning starting `a real run fails here:` and goes on to the
later stages.

A run that skips `package-sign` because no selected publisher uploads a
package leaves the packages out of its attestation subjects (`left N
packages out of the attestation subjects — no selected publisher uploads a
package`). The key names, the passphrase variables and
the printed lines are on the
[nfpm page](@/docs/packages/nfpm.md#signatures-in-a-build-then-publish-release).

The signature time is `SOURCE_DATE_EPOCH` when the publish runner sets it,
else the commit's timestamp (or the key's creation time when the key is
newer), so a re-run on a fresh runner that downloads the same preserved dist
signs at the same time. The package bytes are then the same too: gpg gave
identical signatures on a second signing with an RSA (`rsa2048`), an Ed25519
and a NIST P-256 key (GnuPG 2.4.8), and openssl's RSA signature of an apk is
the same every time. A key type whose signatures differ from run to run
would still give the same package apart from its signature; the GitHub
release then refuses the differing asset on a re-run from a fresh dist unless
`release.replace_existing_artifacts` is set, and Cloudsmith refuses a package
whose checksum differs from the one it holds, so re-run over the dist the
first run wrote to, where each package already carries the key and is left
as it is.

#### The record and re-runs

Before it writes a package, the run adds that package to
`<dist>/embedded-signatures.json`, one entry at a time (one file per dist root, so one per crate
under `dist/<crate>/`). The file is not uploaded:

```json
{
  "version": 1,
  "packages": [
    {
      "path": "linux/myapp_1.2.0_amd64.deb",
      "format": "deb",
      "preserved_sha256": "sha256:9f2c5c1b0f3f4f0aa5e1a1f6f7f3e1d0c8b7a6958473625140f1e2d3c4b5a697",
      "unsigned_sha256": "sha256:41ab0c9d8e7f6a5b4c3d2e1f00112233445566778899aabbccddeeff00112233",
      "action": "resigned",
      "key": "F4E532E63F185460"
    }
  ]
}
```

`action` is `resigned` or `stripped`; a stripped package has no `key`.

A second `release --publish-only` over the same dist converges. Each package
that already carries the release key is left as it is.

The determinism check writes the digest of each package without its
signature into `context.json` (`unsigned_sha256` on the package's entry),
and `release --prepare` does the same. The hash check of the preserved dist
accepts a package the record lists when the artifacts manifest names it as a
deb, rpm, apk or source rpm of the recorded format and its content apart from
the signature still has the digest `context.json` holds, so a record edited
to match changed content is refused. A `context.json` written before that
field existed has none; the check then compares with the record's own
`unsigned_sha256`. An older anodizer ignores the field.

The checksum files are written again on every run, so the check does not
compare them once the record lists a package. The attestation subjects and
the statement are built from the other artifacts' digests on every run, so
the check never compares them, whether an earlier run wrote them in full,
left the packages out of them or removed them. A file its stage is
configured not to write again is still compared, and so is the attestation
file of a crate the run does not select: `--crate core` writes only `core`'s
file, so `app`'s must be the one the build wrote, or exactly as an earlier
publish run over this dist left it. Each publish run records the attestation
files it wrote or removed in `<dist>/attestation-outputs.json` (the path, and
the `sha256` of the file it left; an entry without `sha256` is a file the run
removed), and a file in any other state stops the run. The file is not
uploaded.

One dist directory can therefore be published from more than once, in any
order: the run whose publishers upload no package, the run that uploads
them, a run of one crate, and any of them again.

### Preserved raw binaries layout

`--preserve-dist=<path>` copies `<worktree>/dist/**` so the downstream
`release --publish-only` job has the artifact tree it needs. **But** the
per-stage `binary_signs:` block signs the raw cargo build outputs that live
*outside* `dist/` — at `<worktree>/.det-tmp/target/<triple>/release/<basename>`
under the harness's `CARGO_TARGET_DIR` override. Those binaries are *not*
in `dist/**`; without explicit preservation, the publish-only loader would
either skip them or crash on missing files.

Layout (as written by `preserve_raw_binaries` in
[`crates/cli/src/determinism_harness/preserve.rs`](https://github.com/tj-smith47/anodizer/blob/master/crates/cli/src/determinism_harness/preserve.rs)):

```
<preserve-dist>/
├── context.json
├── artifacts.json                  # rewritten: Binary entries now point at _preserved-bin/...
├── <archive>.tar.gz                # normal dist/** contents
├── ...
└── _preserved-bin/                 # raw binaries mirrored out of the worktree
    ├── x86_64-unknown-linux-gnu/
    │   └── anodizer
    ├── aarch64-unknown-linux-gnu/
    │   └── anodizer
    └── x86_64-pc-windows-msvc/
        └── anodizer.exe
```

- **Path constant:** `PRESERVED_BIN_SUBDIR = "_preserved-bin"` —
  single source of truth shared by the manifest rewrite, the disk
  copy, and the publish-only loader's `dist/`-prefix re-anchor.
- **Underscore prefix (not dot-hidden):** `_preserved-bin/` is *visible*
  to `actions/upload-artifact@v4` without setting
  `include-hidden-files: true`. A dotfile would silently drop out of
  the uploaded artifact and `binary_signs:` would fail with missing
  inputs on the publish-only runner.
- **Why this exists:** publish-only loads preserved dist on a fresh runner
  with no `target/` tree — the raw binary bytes that
  `binary_signs: { artifacts: binary, cmd: cosign }` operates on must
  travel with the dist tree. The prior session's
  `suppress_binary_signs` workaround (which silently skipped binary
  signing during publish-only) was deleted in commit `596e1a3` in favour
  of this preservation path.
- **What's preserved:** every `Binary`, `UploadableBinary`, `Library`,
  `Header`, `CArchive`, `CShared`, and `Wasm` artifact from
  `artifacts.json`. `UniversalBinary` is deliberately excluded —
  `stage-build`'s universal step writes lipo'd output into `dist/`
  already, so it's caught by `preserve_dist_tree` directly.

### Makeself artifact ordering

The makeself stage groups artifacts by platform before registering them with
the artifact store. The grouping uses `BTreeMap`, which is sorted and so deterministic
(`HashMap` order is randomized per process). This ensures the per-platform iteration
order is identical across determinism runs and does not introduce drift into
`dist/artifacts.json`. The same fix applies to the snapcraft stage.

In CI, the determinism check runs as a fan-out matrix that doubles as
the build step. Each shard validates one platform's targets and
uploads its byte-stable `dist/` under `dist-<shard>`; the downstream
`release:` job downloads every shard's preserved dist and runs
`anodizer release --publish-only` against the merged tree. The release
proceeds only when every shard passes. Anodizer's own release workflow
uses this shape:

```yaml
# not an anodizer config
jobs:
  determinism-check:
    name: Determinism Harness (${{ matrix.shard }})
    strategy:
      fail-fast: false
      matrix:
        include:
          - { os: ubuntu-latest,  shard: ubuntu-latest,    targets: '' }
          - { os: macos-latest,   shard: macos-latest,     targets: '' }
          - { os: windows-latest, shard: windows-x86_64,   targets: 'x86_64-pc-windows-msvc' }
          - { os: windows-latest, shard: windows-aarch64,  targets: 'aarch64-pc-windows-msvc' }
    runs-on: ${{ matrix.os }}
    steps:
      - uses: actions/checkout@v6
      - uses: tj-smith47/anodizer-action@v1
        with:
          determinism: true
          determinism-targets: ${{ matrix.targets }}
          preserve-dist: 'true'
          shard-label: ${{ matrix.shard }}
      - name: Upload dist artifacts
        if: success()
        uses: actions/upload-artifact@v4
        with:
          name: dist-${{ matrix.shard }}
          path: preserved-dist/
          if-no-files-found: error
      - name: Upload determinism report
        if: always()
        uses: actions/upload-artifact@v4
        with:
          name: determinism-${{ matrix.shard }}
          path: |
            ./dist/run-*/determinism.json
            ./dist/run-*/drift-bins/**

  release:
    needs: determinism-check
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with: { fetch-depth: 0 }
      - uses: actions/download-artifact@v4
        with:
          path: dist/
          pattern: dist-*
          merge-multiple: true
      - uses: tj-smith47/anodizer-action@v1
        with:
          args: release --publish-only
        env:
          GITHUB_TOKEN: ${{ secrets.GH_PAT }}
```

Windows is split per-target because it's the slowest platform; limiting
each shard to a single MSVC triple halves wall-clock on the critical
path. Linux and macOS run their full target list in a single shard
because both complete inside the Windows envelope.

`determinism-targets: ''` lets the action pick the targets matching
`RUNNER_OS` from `.anodizer.yaml`'s configured target list. An explicit
value overrides that selection for the shard.

`preserve-dist: 'true'` reuses the harness's run-0 dist as the release's
build output, eliminating a recompile pass. `shard-label` is required
because `merge-multiple: true` would otherwise collide each shard's
`context.json` / `artifacts.json` on the consumer side.

### Multi-shard hash-verify tolerance

Each shard hash-verifies only the artifacts produced by its own targets.
Hashes from shard A are never compared against shard B's `dist/` — there is
no cross-shard hash comparison at all. The invariant the harness enforces is:

> Within a single shard, two runs of the same target list must produce
> byte-identical artifacts.

This is what makes 3-way (and 4-way, in anodizer's own case) matrix
sharding possible. A Linux runner can never natively build the
`*-pc-windows-msvc` triples; a macOS runner can't produce
`x86_64-unknown-linux-musl`. If the harness required all shards to
agree on every artifact's hash, sharding would be impossible — every
shard would either need a complete toolchain (defeating the wall-clock
win) or be forced into emulated cross-compilation (which is not
byte-stable across rebuild hosts).

The tolerance is intentionally one-directional: it relaxes the
*cross-shard* comparison while keeping the *per-shard* contract
strict. A single shard that produces drifting hashes between run-0
and run-1 of its own target subset still fails the harness exactly
as a single-shard run would. The downstream `release:` job that
merges every shard's `dist/` and runs `--publish-only` compares no
shard with another either. It checks each preserved file against the
digest its shard recorded, then signs: the detached signatures and the
signature inside each package are made on the publish runner with the
release keys (see
[Package signatures in a preserved dist](#package-signatures-in-a-preserved-dist)).

### Emission-validate on sharded builds

The pre-publish emission-validate pass (which renders and schema-checks every
publisher's artifact — see [Artifact validation](@/docs/publish/validation.md))
follows the same one-directional tolerance. On a target-restricted shard it
validates the emissions the shard **can** satisfy and **self-skips** any
publisher whose input archives this shard did not produce, and the gate passes:

- A cross-platform install aggregator (`homebrew`, `nix`, `krew`) self-skips on
  a shard that lacks its inputs — e.g. the Windows shard has no macOS/Linux
  archive to fold into a Homebrew formula, so its formula emission is skipped
  there and validated on the shard that produced those archives. (`npm` has no
  emission-validate coverage at all, so there is nothing for it to self-skip.)
- A single-platform publisher **is** validated on its own shard. `winget` and
  `chocolatey` are checked on the Windows shard; `aur` on the Linux shard.

This self-skip is gated on a run being **target-restricted** — a determinism
shard (`--split`/`--targets`) or a host-only `--single-target` build; both are
legitimate reasons a run is missing an artifact another target would produce.
On a **full** build (neither restriction set), the self-skip does not apply for
the **index/manifest publishers** — `homebrew`, `nix`, `aur`, `krew`, `winget`,
`scoop`, `chocolatey` — each of which generates an installable reference that
would 404 if let through unchecked: a configured one with no eligible artifact
still **errors** (see
[Artifact eligibility](@/docs/publish/selecting-publishers.md#artifact-eligibility)),
so a misconfiguration is never hidden by the same mechanism that makes sharding
possible.

This gate doesn't cover every publisher, though. The build-time packagers
**nfpm** and **snapcraft** emit local `.deb`/`.rpm`/`.snap` packages and no
index entry; with no eligible binary they produce nothing and report no error.
**mcp** publishes an existing image reference by name (a config-driven skip)
and generates no manifest, so it isn't part of this check either.

PR builds run the same harness with a fast advisory subset
(`--stages=archive,sbom,sign,checksum`) on a single Linux shard via the
action's `determinism-stages` input.
