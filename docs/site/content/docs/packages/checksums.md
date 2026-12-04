+++
title = "Checksums"
description = "Generate cryptographic checksums for all artifacts"
weight = 2
template = "docs.html"
+++

The checksum stage computes cryptographic hashes for all artifacts and writes them to a checksum file.

## Classification

Packager — generates a checksum file alongside release artifacts. Required: not a publisher; always runs unless disabled.

## Minimal config

Checksums are enabled by default with SHA-256. No config needed for basic usage.

## Full config reference

```yaml
defaults:
  checksum:
    name_template: "{{ ProjectName }}_{{ Version }}_checksums.txt"  # optional
    algorithm: sha256                   # optional; sha256 | sha512 | sha1 | blake2b | etc.
    skip: false                         # optional; skip checksum generation
    extra_files: []                     # optional; additional files to checksum
    ids: []                             # optional; only checksum artifacts matching these IDs
    split: false                        # optional; one sidecar per artifact instead of a combined file
    split_format: bare                  # optional; bare | coreutils (only when split: true)
```

When `split: true`, anodizer writes one sidecar per artifact (e.g.
`app-1.0.0-linux-amd64.tar.gz.sha256`) instead of a combined
`checksums.txt`. The sidecar content is controlled by `split_format`:

- `bare` (default) — the raw hex hash only, no filename, no trailing newline
  (matches GoReleaser's split-checksum output).
- `coreutils` — `<hash>  <filename>` with a trailing newline, so each sidecar
  verifies directly with `shasum -c` / `sha256sum -c` from the artifact
  directory. Choose this when migrating from a hand-rolled
  `shasum -a 256 file > file.sha256` step whose consumers run `shasum -c`.

The combined (`split: false`) file is always coreutils-format.

## Authentication

Not applicable — checksum generation is a local build step with no external service calls.

## Common gotchas

- The checksum file aggregates hashes for all artifacts produced up to this stage. Signing runs *after* checksums in the fixed pipeline order (`checksum → attest → sign → release`), so signature files are never listed inside the checksum file — they are themselves separate release assets. This ordering is not configurable. A `release --publish-only` run first replaces the signature inside each deb, rpm, apk and source rpm (`package-sign → checksum → attest → sign → release`), so the checksum file lists each package as it is uploaded.
- `extra_files` adds files to the checksum file without uploading them; ensure they exist at the path specified.

## What the file lists

The combined file lists the artifacts a release uploads: archives, the
`binary` archive format, source archives, packages (deb, rpm, apk,
makeself, AppImage, Flatpak, source RPM), installers and disk images,
install scripts, SBOMs and other uploadable files, each crate's under its
own `ids:` filter, plus `extra_files` and `templated_extra_files`. A bare
build output (the binary `cargo build` wrote, a library, a header), which
the release does not upload, is not listed, so `sha256sum -c` passes on the
downloaded assets without `--ignore-missing`. A signature, a certificate
and another checksum file are never listed.

The release rewrites the file once before it uploads, after signing and
notarization: the same artifacts are hashed again, so a binary or disk image
rewritten in place carries its new hash, and an uploadable file registered
after the checksum stage (an attestation) is added.

## Per-crate versions

{{ crate_scope_vars(what="each crate's checksum file name") }}

Each crate's artifacts are hashed into the file its `name_template` renders to under the crate's own tag, where `ProjectName` is the crate's name, so `core-v1.0.0` and `app-v2.0.0` released together write `core_1.0.0_checksums.txt` and `app_2.0.0_checksums.txt`. When two crates render the same file name (a lockstep workspace, or a template without a version), the file holds every crate's entries; it is never written over by the next crate.

## Republish / update behavior

The stage itself publishes nothing. When a release run attaches the combined
file to a release that already holds a copy (a re-run, or a second `--crate`
run onto a shared tag), the release stage merges the live copy's lines with
this run's and replaces the file last, so the uploaded file lists every
asset on the release. This holds on GitHub, GitLab and Gitea releases; see
[GitHub Releases](@/docs/publish/github.md#re-uploads-onto-an-existing-release).

Crates whose artifacts share one release share one combined file, so they
must hash with the same `algorithm`. `anodizer check config` and the release
refuse crates that share a release with different algorithms, naming both
crates and both algorithms.

## Checksum config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `name_template` | string | `{{ ProjectName }}_{{ Version }}_checksums.txt` | Checksum filename |
| `algorithm` | string | `sha256` | Hash algorithm |
| `skip` | bool/template | `false` | Skip checksum generation. The legacy `disable` spelling is accepted as a deprecation-warned alias. When the crates tag separately a template is read under each crate's own version, and a crate it skips prints `` skipped checksum for crate '<crate>' — `skip` condition evaluated truthy ``. |
| `extra_files` | list | none | Additional files to checksum |
| `ids` | list | none | Only checksum artifacts matching these IDs |
| `split` | bool | `false` | Write one sidecar per artifact instead of a combined `checksums.txt` |
| `split_format` | string | `bare` | Sidecar content when `split: true`: `bare` (hash only) or `coreutils` (`<hash>  <filename>`, `shasum -c`-verifiable) |

## Supported algorithms

| Algorithm | Config value |
|-----------|-------------|
| SHA-1 | `sha1` |
| SHA-224 | `sha224` |
| SHA-256 | `sha256` |
| SHA-384 | `sha384` |
| SHA-512 | `sha512` |
| BLAKE2b | `blake2b` |
| BLAKE2s | `blake2s` |
| SHA3-224 | `sha3-224` |
| SHA3-256 | `sha3-256` |
| SHA3-384 | `sha3-384` |
| SHA3-512 | `sha3-512` |
| BLAKE3 | `blake3` |
| CRC-32 | `crc32` |
| MD5 | `md5` |

## Custom config

```yaml
defaults:
  checksum:
    name_template: "{{ ProjectName }}_{{ Version }}_SHA512SUMS"
    algorithm: sha512
```

## Disabling checksums

```yaml
defaults:
  checksum:
    skip: true
```
