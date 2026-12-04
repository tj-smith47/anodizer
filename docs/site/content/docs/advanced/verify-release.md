+++
title = "Post-release verification"
description = "Opt-in gate that REPORTS post-publish defects — missing or corrupted assets, unlanded publishes, failed install smoke-tests, glibc-ceiling violations"
weight = 56
template = "docs.html"
+++

The `verify_release:` gate runs **last** in the release pipeline — after the
release is created and every publisher has run — and **reports** post-publish
defects. Because it runs *after* the irreversible publish, it never blocks or
undoes anything: a failed check reports the problem and exits non-zero so CI
flags it, but **the release is already published**. A publish the landing
checks could not confirm is a warning by default and does not fail the run
([`not_visible`](#a-landing-that-could-not-be-confirmed)).

It is distinct from per-publisher [`post_publish_poll`](@/docs/publish/_index.md) (which
waits on Chocolatey/WinGet moderation queues): `verify_release` is a broader,
top-level gate covering the GitHub release's assets and the produced Linux
packages.

## Checks

Four independently-toggleable checks:

| Check | What it catches | Needs |
|---|---|---|
| **asset existence + content** | A produced artifact that never made it onto the published release (the partial uploads GitHub silently tolerates), an uploaded asset whose **size or sha256 digest** doesn't match the local bytes (truncated/corrupted uploads, stale assets from a prior re-cut), **and** a signature / SBOM asset your `signs:` / `sboms:` config demands that was never produced at all (a silently no-op'd sign or SBOM stage) | network |
| **publisher landing checks** | A publisher that reported success without the artifact actually arriving: a crate version missing from the crates.io index, an npm version the registry doesn't serve, a wheel the PyPI index doesn't list, a blob object absent from its bucket, a snap held for manual store review and live in no channel, a docker image tag the registry does not serve (or serves at a digest this release never pushed) | network |
| **install smoke-test** | A `.deb` / `.rpm` / `.apk` that won't install or whose binary won't run `--version` | Docker |
| **libc ceiling** | A glibc-linked `.deb` that requires a glibc newer than your lowest supported version | — |

## Minimal config

```yaml
verify_release:
  enabled: true
```

With just `enabled: true`, the asset check and the landing checks run (they
need no extra config — anodizer already knows what it produced, can fetch the
release's asset list, and the run's own publish report and artifact set carry
every landing coordinate). The smoke-test and libc-ceiling checks stay off until you
configure them.

## Full config reference

```yaml
verify_release:
  enabled: true            # default false — the whole gate is opt-in
  assert_assets: true      # default true — diff produced vs. uploaded assets + size/digest
  assert_landing: true     # default true — probe cargo/npm/pypi/blob/snapcraft/docker landings
  not_visible: warn        # default warn — a landing that could not be confirmed warns; `fail` fails the run
  install_smoke:           # absent => smoke-test off
    deb: { image: "debian:12" }      # default debian:stable-slim
    rpm: { image: "fedora:40" }      # default fedora:latest
    apk: { image: "alpine:3.20" }    # default alpine:latest
  glibc_ceiling: "2.36"    # absent => libc check off
```

## (a) asset existence + content

```yaml
verify_release:
  enabled: true
  assert_assets: true
```

anodizer diffs the artifacts it **produced** (the same upload set the release
stage uploads from) against the assets actually **stored** on the published
GitHub release, then reports any produced artifact with no matching uploaded
asset:

```
$ anodizer release
...
     Warning 1 produced artifact missing from the published release for crate 'myapp': myapp_1.0.0_amd64.deb
       Error verify-release: post-publish verification found 1 issue; the release IS published — investigate:
  - 1 produced artifact missing from the published release for crate 'myapp': myapp_1.0.0_amd64.deb
```

Extra assets on the release (orphans from a prior re-cut) are reported as an
advisory; on their own they do not fail the check.

### Size + digest verification

Every expected asset that **is** present also gets a byte-level check: the
stored size must equal the local artifact's size, and the stored sha256 digest
(GitHub computes one server-side for every uploaded asset) must equal the
local sha256 — the checksum stage's already-computed hash is reused when
available. A clean pass emits one result line:

```
     • github: crate 'myapp' 22/22 assets present, sizes+digests match
```

A mismatch names the asset and both values:

```
- asset 'myapp_1.0.0_linux_amd64.tar.gz' of crate 'myapp' size mismatch: local 4194304 B vs
  published 1048576 B — the uploaded asset does not match the produced artifact
```

When the release serves no digest for an asset (older GitHub Enterprise),
anodizer downloads the asset and hashes it — capped at 64 MiB per asset;
beyond the cap the asset is verified by size only, with a verbose notice.

### The signature inside a package

A `release --publish-only` run signs each deb, rpm, apk and source rpm with
the release key and records that key on the package. The check then reads the
signer from each published package and compares it with the recorded key. A
clean pass adds one line under the asset line:

```
     • github: crate 'myapp' 3 packages signed by the release key
```

A package that names another key, or none, is reported:

```
- asset 'myapp_1.0.0_amd64.deb' of crate 'myapp' is signed by key 8ECEB6B015B46C21; this release signed it with key
  756E1671132663A9 — the published package does not carry the release key's signature
- asset 'myapp_1.0.0_amd64.deb' of crate 'myapp' carries no embedded signature; this release signed it with key
  756E1671132663A9 — the published package does not carry the release key's signature
```

The check runs on the GitHub asset check, on the leg whose packages carry
the recorded key: the run that signed the packages and uploaded them. A leg
that uploads no package holds no recorded key and checks no signer, so in a
release split across CI jobs the job that publishes the GitHub release is the
one that checks it. A package is counted once its size and digest match the
published asset. A run that built and signed its packages in one go records
no key, and prints no line.

### A leg that uploads no package

In a release split across CI jobs, a leg such as `anodizer release
--publish-only --publishers npm,pypi,cargo` uploads no package and keeps the
packages of the preserved dist as the build signed them, while the leg that
uploaded the release signed them again. The two copies differ in that
signature alone, so this leg compares each package without its signature: it
downloads the published package (up to 64 MiB) and compares the sha256 of
each side with the embedded signature taken out. Equal content passes. The
files made from such a package (its own checksum file, its detached
signature and certificate, the attestation statement) are the uploading
leg's and are checked for presence only. Content that differs apart from the
signature is reported:

```
- asset 'myapp_1.0.0_amd64.deb' of crate 'myapp' content mismatch apart from its embedded signature: local sha256
  3d74f93f2aae660af4c38eba1adabea233b2d24b69fd5cf409bc67fc36470efd vs published sha256
  dbca4b0e113f467f6ad35f9a5e936b40275af5a427c4e6eb4decfc12cc6c7876 (each of the package without its signature) — the
  uploaded package does not match the produced artifact
```

A published package larger than 64 MiB is left where it is: this leg counts
it as unverified in the asset line, and the files made from it are checked
for presence only.

```
     • github: crate 'myapp' 2/2 assets present, sizes match (1 digest unverifiable)
```

### Config-derived signature / SBOM expectations

The produced set alone cannot catch a sign or SBOM stage that silently
produced **nothing** — there is no registered artifact to miss. So the check
additionally derives, from your resolved config plus the artifact set, the
signature / certificate / SBOM asset names that **should** exist:

- each `signs:` entry contributes one signature (and one certificate, when
  `certificate:` is set) per artifact its `artifacts:`/`ids:` filters select,
  named by its `signature:` template;
- each `binary_signs:` entry contributes one signature (and certificate) per
  raw binary, named the way the sign stage names it (see
  [Signing binaries](@/docs/sign/binaries-archives.md));
- each `sboms:` entry contributes its rendered `documents:` names per matched
  artifact.

No new config is required — the expectations come from what anodizer already
knows. A release missing them fails with the exact names:

```
- crate 'myapp': 2 signature/SBOM assets required by the resolved signs/sboms
  config were never uploaded (the producing stage registered no such artifact):
  myapp_1.0.0_checksums.txt.sig, myapp_1.0.0_linux_amd64.tar.gz.cdx.json
```

Each expectation is checked on the release that uploads it. An SBOM about one
artifact (an archive, a package) is expected on the release of that
artifact's crate. A whole-project SBOM (`artifacts: any`, or the built-in
generator's single workspace document) is expected on the release owner's
release (the first crate with a `release:` block, else the primary crate,
else `project_name`), even in a lockstep workspace whose `project_name` names
another crate:

```yaml
project_name: myapp-cli        # not the release owner
sboms:
  - id: project
    artifacts: any             # whole-project document → release owner's release
  - id: per-archive
    artifacts: archive         # one document per archive → that archive's crate
```

Intentional skips create **no** expectations: a sign config whose `if:`
evaluated falsy or whose `artifacts: none` disabled it (the run's own skip
record is consulted first as the authoritative account of what this run
decided), an SBOM config whose `skip:` evaluated truthy, or a whole stage
skipped via `--skip=sign` / `--skip=sbom`. SBOM `documents:` containing glob
patterns are not predictable from config and create no expectations either.
Under a `release.ids` upload filter, expectations follow the SUBJECT's
verdict — a signature or SBOM is expected exactly when the artifact it
derives from is uploaded.

## (b) publisher landing checks

```yaml
verify_release:
  enabled: true
  assert_landing: true   # the default
```

Every publisher that **succeeded this run** is probed to confirm the publish
actually published — using the coordinates the run's own publish report recorded,
so no extra config is needed:

| Publisher | Probe |
|---|---|
| `cargo` | crates.io **sparse index** lookup for every published `crate@version` (custom `registry:`/`index:` targets are skipped — the crates.io index says nothing about them) |
| `npm` | registry metadata `GET <registry>/<pkg>/<version>` for every published package |
| `pypi` | index lookup for every uploaded file, by the exact filename the run recorded — `GET https://pypi.org/pypi/<name>/<version>/json` for the public hosts, the PEP 503 `/simple/<name>/` page for any other index. The configured `index_url` decides which index is asked, so a TestPyPI or private-index upload is probed where it went |
| `blob` | `HEAD` on every uploaded object, through the **same store backend and ambient credentials** the upload used — works for private buckets with no public URL |
| `snapcraft` | anonymous `GET api.snapcraft.io/v2/snaps/info/<snap>` for every uploaded snap — the version must be **live in the store's channel map** (in the released channel when one was set). This catches the Snap Store's silent failure mode: a manual-review hold accepts the upload but ships nothing until a human approves, and a decline arrives only by email |
| `docker` | `GET <registry>/v2/<repo>/manifests/<tag>` for every image tag the run **pushed** — the registry's distribution API, answering a `Bearer` or `Basic` challenge with the credential `docker login` stored for that registry (anonymously when there is none), so no docker daemon is needed. The digest is the one the registry names in `Docker-Content-Digest`, or the SHA-256 of the served bytes when a registry omits that header. When the push recorded a digest, the two must agree: a tag that now resolves to different content fails even though it exists |

One result line per publisher:

```
     • cargo: anodizer-core@0.15.4 visible on crates.io index
     • npm: myapp@0.15.4 visible on registry.npmjs.org
     • pypi: 9/9 uploaded files listed on pypi.org
     • blob: 22/22 uploaded objects visible in s3://my-bucket
     • snapcraft: myapp 1.0.0 live in the Snap Store channel map
     • docker: 4/4 pushed images visible on ghcr.io
```

Every line names the host it asked, and a run that spread its uploads over
several hosts names each once, sorted:

```
     • blob: 2/2 uploaded objects visible in s3://my-bucket, s3://my-mirror
```

A single object, package or image reads in the singular, with no counter:

```
     • blob: v1/app.tar.gz visible in s3://my-bucket
```

Anything that qualifies the count arrives in ONE trailing clause: how many
needed a propagation wait, and how many were not confirmed. The line prints
whenever at least one target was probed, so a run that ends with a warning or
an issue still says what it confirmed:

```
     • npm: 8/9 published packages visible on registry.npmjs.org (2/9 needed a propagation wait, 1 not confirmed)
     • docker: 3/4 pushed images visible on ghcr.io (1/4 needed a propagation wait, 1 unverifiable)
```

`not confirmed` counts a target the registry did not show when the window
closed and one whose registry could not be asked. The docker line counts the
two apart, because only the first follows `not_visible`: an image the registry
did not show is `not visible`, a registry that could not be asked is
`unverifiable`, and a tag served at a digest other than the one pushed is
`at another digest`. A single target that was not confirmed reads `0/1`.

### Registry propagation

A registry that has accepted a publish does not always serve it on the next
request. Every probe above therefore keeps asking — backing off from 5 seconds
to a 30-second cap — before it reports the target as not visible. npm has been observed to
take ten minutes to serve a package after `npm publish` returned.

The window belongs to the **whole sweep**: it opens once,
runs for 12 minutes, and every probe of that run shares it. A release publishing
43 targets to a registry that never serves them therefore costs one 12-minute
window in total. `retry.max_elapsed` caps the window too, so lowering
that lowers this; a dry run probes once and never waits.

Waiting out propagation is the expected case, so it prints no warning. The
publisher's own result line says how much of the publish arrived late:

```
     • npm: 9/9 published packages visible on registry.npmjs.org (6/9 needed a propagation wait)
```

Run with `-v` to see each individual re-ask.

A failure re-asking cannot resolve — a rejected credential, a bucket store that
could not be built — ends that target immediately, so the shared window is not
held open on a fixed answer.

Docker files no publish report, so its targets come from the artifacts: an image
artifact records that its push returned, which is what also carries the pushed
set through a `--publish-only` run rehydrated from the preserved
`artifacts.json`. A snapshot, a dry run and a `skip_push: true` manifest push
nothing and are never probed, and a run that deselects docker
(`--skip=docker`, or a `--publishers` list without it) probes nothing either —
even when the manifest it rehydrated carries the markers of the leg that did
push.

Having no publish report, docker has no `required:` flag either, so its
findings are routed by what they prove. A tag served at a digest other than the
one pushed is definitive and fails the gate. A tag the registry does not serve
when the window closes follows [`not_visible`](#a-landing-that-could-not-be-confirmed),
like every other publisher's. A registry that could not be consulted is a
recorded warning that never fails the release: the probe reads only the plain
`auths` entries in `config.json` and never runs a `credsStore` / `credHelpers`
helper binary, so a repository whose credential lives in a helper answers 401 to
a push that succeeded. The probe also asks over TLS everywhere but
loopback (`localhost`, `127.0.0.0/8`, `[::1]`), so a plain-HTTP registry reached
through docker's `insecure-registries` answers as unverifiable and is not counted as a
failure.

```yaml
verify_release:
  enabled: true
  assert_landing: true

crates:
  - name: myapp
    dockers_v2:
      - images: ["ghcr.io/owner/myapp"]
        tags: ["{{ .Version }}", "latest"]
    docker_manifests:
      - name_template: "ghcr.io/owner/myapp:{{ .Version }}"
        image_templates:
          - "ghcr.io/owner/myapp:{{ .Version }}-amd64"
          - "ghcr.io/owner/myapp:{{ .Version }}-arm64"
        skip_push: false      # `true` builds the list locally and is not probed
```

A publisher that was skipped or deselected is not probed: it published nothing
this run.

### A landing that could not be confirmed

A probe can end without confirming its target in two ways: the target is still
not visible when the window closes, or the registry could not be asked at all
(index unreachable, store build failure). The publisher itself succeeded, and a
registry can keep an accepted version unlisted for longer than the window. npm
has held one package of a release about 25 minutes while the others took one to
four.

By default each such target is a warning. The run prints one line per target,
counts it on the publisher's result line and on the stage's closing line, and
passes:

```
     • npm: 0/1 published package visible on registry.npmjs.org (1 not confirmed)
     Warning not failing the release (verify_release.not_visible: warn) — npm: myapp@1.0.0 reported published but is not visible on registry.npmjs.org (npm may still be staging it; a re-run converges once `npm view myapp@1.0.0` shows it)
     • post-publish checks passed (1 landing warning)
```

The run summary's `verify-release` row reads `passed (1 landing warning)` and
lists each warning under it, `summary.json` carries them in
`verify_release.warnings`, and in GitHub Actions the job summary lists the
outcome and one bullet per warning. A release with nothing to report still prints
`all post-publish checks passed` and no warning.

Set `not_visible: fail` to fail the run on these findings:

```yaml
verify_release:
  enabled: true
  assert_landing: true
  not_visible: fail     # default: warn
```

| `not_visible` | Required publisher, landing not confirmed | Optional publisher (`required: false`), landing not confirmed |
|---|---|---|
| `warn` (default) | warning, the run passes | warning, the run passes |
| `fail` | issue, the run fails | warning, the run passes |

Under `fail` the issues are listed in the error that ends the run:

```
- cargo: myapp@1.0.0 reported published but is not visible on the crates.io index
- pypi: myapp-1.0.0-py3-none-win_amd64.whl reported uploaded but is not listed on pypi.org
- blob: s3://my-bucket/v1.0.0/myapp.tar.gz reported uploaded but is missing from the bucket
- snapcraft: myapp 1.0.0 was HELD for Snap Store manual review and is not live in the store — consumers get nothing until review approves (https://dashboard.snapcraft.io/snaps/myapp/)
- docker: ghcr.io/owner/myapp:1.0.0 reported pushed but is not visible on ghcr.io
```

Two findings fail the run under either value. A required publisher that
**failed** this run shipped nothing, so it is an issue with no probe (an
optional publisher's failure is a warning). A docker tag served at a digest
other than the one pushed names content this release did not build:

```
- docker: ghcr.io/owner/myapp:latest was pushed as sha256:9f2c… but ghcr.io serves sha256:04ab…
```

A recorded npm registry or PyPI repository URL that reads an environment
variable this run does not set cannot be asked at all. That is a fault in the
run's configuration, so it is an issue for a required publisher under either
value (a warning for an optional one).

A docker registry the probe could not ask is a warning under either value:

```
     Warning unverifiable docker landing not gating the release — docker: could not confirm ghcr.io/owner/myapp:1.0.0 on ghcr.io: registry returned 401 Unauthorized
```

When no check ran (every selected publisher was skipped, or the only finding
is an optional publisher that failed), the gate prints its warnings and
records no verdict: the run summary has no `verify-release` row.

## (c) install smoke-test

```yaml
verify_release:
  enabled: true
  install_smoke:
    deb: { image: "debian:12" }
    rpm: { image: "fedora:40" }
    apk: { image: "alpine:3.20" }
```

For each produced Linux package, anodizer runs the install + a version check in
a fresh pinned container, with the container platform set to the package's
**build architecture**:

```bash
docker run --rm --platform linux/arm64 \
  --mount type=bind,source=<pkg>,destination=/pkg/<pkg>,readonly debian:12 \
  sh -c "dpkg -i '/pkg/<pkg>' || (apt-get update && apt-get -y -f install) && 'myapp' --version"
```

Per-package install commands: `.deb` → `dpkg -i` (with an `apt-get -f` dependency
fixup), `.rpm` → `rpm -i --nodeps --nosignature`, `.apk` → `apk add --allow-untrusted`. Each
image defaults to a sane base (`debian:stable-slim`, `fedora:latest`,
`alpine:latest`); override only the ones you care about.

The `--platform` value comes from the package's build target — an arm64 `.deb`
is installed in an arm64 container whatever the runner's native platform is. Running a
non-native platform needs cross-arch emulation (qemu/binfmt) on the Docker
host; anodizer probes for it once per platform and, when it is missing,
**fails that package's smoke-test loudly** with a message naming the cause; it
does not report a misleading in-container arch error or silently skip the coverage:

```
- crate 'myapp': install smoke-test failed for myapp_1.0.0_linux_arm64.deb on debian:stable-slim:
  cannot run linux/arm64 containers on this linux/amd64 host: cross-arch emulation (qemu/binfmt)
  is unavailable. Install it (e.g. `docker run --privileged --rm tonistiigi/binfmt --install all`)
  or run install_smoke on a linux/arm64 runner. The package was NOT smoke-tested.
```

When **Docker is unavailable**, the smoke-test is **skipped with a notice** —
it does not hard-fail the gate, and asset-existence and libc-ceiling still run:

```
     • skipped install smoke-test — Docker unavailable (asset-existence and libc-ceiling still run)
```

## (d) libc ceiling

```yaml
verify_release:
  enabled: true
  glibc_ceiling: "2.36"
```

anodizer reads the required glibc symbol versions from each glibc-linked
`.deb`'s embedded ELF (`.gnu.version_r`) and fails if the **maximum** required
version exceeds your ceiling — catching the classic "built on a too-new builder,
won't run on the target distro" regression:

```
       Error verify-release: post-publish verification found 1 issue; the release IS published — investigate:
  - crate 'myapp': usr/bin/myapp requires glibc 2.38, exceeding the configured ceiling 2.36
```

The comparison is **numeric, component-wise** (so `2.36 > 2.4`, which a
lexical ordering gets wrong). **musl** binaries have no glibc requirement and are
**skipped** — which is the whole point: a musl build would otherwise hide a
glibc-requirement regression, so a ceiling-checked release should ship glibc `.deb`s
to be meaningful.

`glibc_ceiling` absent → the libc check is off.

## Failure semantics

- A detected defect is reported with the specific artifact / package / version,
  and the gate exits **non-zero** so CI fails the job.
- A landing the checks could not confirm (not visible when the window closed,
  or a registry that could not be asked) is a **warning** by default: the gate
  exits zero, counts it on its closing line and lists it in the run summary.
  `not_visible: fail` makes it a defect for a required publisher.
- The wording is always explicit: **the release IS published** — the gate never
  implies the publish failed and never attempts to undo it.
- Each check is **best-effort and independent**: Docker-unavailable skips only
  the smoke-test; the asset, landing, and libc checks need neither Docker nor
  extra config.
- Check axes are gated on **their own** publisher's selection: a
  `--publishers npm` run still verifies the npm landing while skipping the
  GitHub asset check; only a run that selects none of `github-release`,
  `cargo`, `npm`, `blob` self-skips the whole gate.

## Workspaces

In workspace modes (lockstep or per-crate), the gate verifies **every** published
crate: asset-existence across each crate's produced set, install-smoke and
libc-ceiling across each crate's Linux packages. No crate is siloed.

## Skip flag

```bash
anodizer release --skip=verify-release
```
