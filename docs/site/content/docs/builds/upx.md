+++
title = "UPX Compression"
description = "Compress binaries with UPX to reduce download size"
weight = 4
template = "docs.html"
+++

[UPX](https://upx.github.io/) (the Ultimate Packer for eXecutables) compresses
compiled binaries in-place, often reducing them to 30-50% of their original size.
Anodizer runs UPX immediately after the build stage and before archiving, so the
smaller binaries flow into your archives, checksums, and releases automatically.

## Minimal config

```yaml
upx:
  enabled: true
```

This compresses every binary artifact using the default `upx` binary on your
`PATH` with no extra flags. If `upx` is not installed, the stage logs a warning
and continues.

## Config fields

The `upx` key accepts a single object or an array of objects. Each object
supports the following fields:

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `id` | string | none | Unique identifier for this UPX config (used in log output) |
| `ids` | list of strings | none | Only compress binaries whose build `id` (or binary name) is in this list. Omit to compress all binaries. |
| `enabled` | bool or template string | none (treated as disabled) | Whether this config is active. Supports template strings for conditional evaluation (e.g., `"{{ IsRelease }}"`). When the crates tag separately a template is read under each binary's crate version, and a crate it turns off prints `` skipped upx[<i>] for crate '<crate>' — `enabled` evaluated falsy ``. |
| `binary` | string | `"upx"` | Path or name of the UPX executable |
| `compress` | string | none | Compression level: `"1"` through `"9"`, or `"best"` (maps to `--best`) |
| `lzma` | bool | `false` | Enable LZMA compression (`--lzma` flag) |
| `brute` | bool | `false` | Brute-force compression (`--brute` flag; `--brute` or `--ultra-brute` in `args` is the same setting). It can run for longer than a hosted runner's job limit; see [Brute-force compression](#brute-force-compression) and use `compress: best` with `lzma: true` instead. |
| `args` | list of strings | `[]` | Additional raw arguments passed to UPX after all other flags |
| `targets` | list of glob patterns | none | Only compress binaries built for matching target triples. Omit to compress all targets. |
| `required` | bool | `false` | When `true`, fail the build if the UPX binary is not found. When `false`, skip with a warning. |
| `timeout` | duration | `10m` | The longest one UPX run may take (`"90s"`, `"10m"`, `"1h"`). A run still going at the limit is killed with its whole process tree and the stage fails. Zero is refused when the config loads. See [Time limit](#time-limit). |

The `enabled` field must be explicitly set to `true` (or a template that
renders `true` or `1`, in any letter case (see [bool-or-template values](@/docs/general/templates.md#bool-or-template-values))) for the config to take effect. An omitted or `null` `enabled`
field is treated as disabled.

## Examples

### Basic compression with best settings

```yaml
upx:
  enabled: true
  compress: best
  lzma: true
```

### Only compress Linux binaries

```yaml
upx:
  enabled: true
  compress: best
  targets:
    - "*-linux-*"
```

### Different settings per platform

Use an array to define multiple UPX configs that each target different
platforms:

```yaml
upx:
  - id: linux
    enabled: true
    compress: best
    lzma: true
    targets:
      - "x86_64-*-linux-*"
      - "aarch64-*-linux-*"

  - id: windows
    enabled: true
    compress: "9"
    targets:
      - "*-windows-*"
```

### Filter by build ID

If your project produces multiple binaries and you only want to compress
some of them:

```yaml
upx:
  enabled: true
  ids: ["myapp", "myapp-cli"]
  compress: best
```

### Require UPX in CI

```yaml
upx:
  enabled: true
  required: true
  compress: best
```

With `required: true`, the build fails immediately if `upx` is not found on
the system. This is useful in CI, where a missing tool should be a hard error.

### Custom UPX binary path

```yaml
upx:
  enabled: true
  binary: /usr/local/bin/upx
  args:
    - "--best"
    - "--lzma"
```

## Time limit

Every UPX run is held to `timeout`, `10m` unless the entry sets it. That is
about 16 times what `compress: best` with `lzma: true` takes on a 50 MB
binary (37.7 s), well under the 360-minute default job limit of a
GitHub-hosted runner, and under a 60-minute `timeout-minutes`. A run still
going at the limit is killed together with every
process it started, and the stage fails with one line that names the tool,
the binary, the limit and the key that raises it:

```text
upx: compressing dist/app did not finish within 10m and was killed; raise upx[0].timeout if it needs longer (a step that holds the CPU until the job's time limit can get the account's GitHub Actions disabled)
```

A killed run leaves no `<name>.upx` temporary file beside the binary.
`timeout: 0s` (or any spelling of zero) is refused when the config loads,
naming the key, since a zero limit would kill every run at once.

```yaml
upx:
  - enabled: true
    compress: best
    lzma: true
    timeout: 20m   # a very large binary on a slow runner
```

## Brute-force compression

`brute: true` passes `--brute`, which makes UPX try every compression method
and filter in turn; `--ultra-brute` tries more still. Writing `--brute` or
`--ultra-brute` in `args` (before any `--`, after which UPX reads an item as
a file name) is the same setting, and the checks below treat it alike.
Measured on a 50 MB x86_64 binary:

| Flags | Time |
|-------|------|
| `--best --lzma` (`compress: best`, `lzma: true`) | 37.7 s |
| `--brute` (`brute: true`) | still running after 1000 s |

On the cfgd nightly run 38874612969 (2026-10-16) the aarch64 `--brute` run
went from 09:13 until the job's 60-minute `timeout-minutes` killed it at
09:34. The account's GitHub Actions were disabled after that run; GitHub
gave no reason, so the run is not confirmed as the cause. A step that holds
the CPU until the job's time limit can trip GitHub's abuse detection and get
an account's GitHub Actions disabled. Use `compress: best` with
`lzma: true`; the extra bytes `--brute` saves are rarely worth a release
that does not finish.

`anodizer check config` warns on every entry the release runs with brute
compression. An entry whose `enabled` is unset or false never runs and gets
no warning; one whose `enabled` is a template gets the same line opening
with `if enabled,`:

```yaml
upx:
  - enabled: true
    brute: true
```

```text
$ anodizer check config
   • validating configuration
     Warning upx[0]: brute: true runs upx --brute; upx --brute was still running after 1000 s on a 50 MB binary that compress: best with lzma: true packs in 37.7 s, and a step that holds the CPU until the job's time limit can get the account's GitHub Actions disabled, so use compress: best and lzma: true
   • Config is valid.
```

Under `--strict` the same entry is refused unless it sets `timeout` itself,
so a strict run never leaves brute compression to the default limit:

```text
$ anodizer check config --strict
   • validating configuration
     Warning upx[0]: brute: true runs upx --brute; upx --brute was still running after 1000 s on a 50 MB binary that compress: best with lzma: true packs in 37.7 s, and a step that holds the CPU until the job's time limit can get the account's GitHub Actions disabled, so use compress: best and lzma: true
       Error upx[0]: brute: true needs an explicit upx[0].timeout under --strict, since a step that holds the CPU until the job's time limit can get the account's GitHub Actions disabled
       Error config validation failed with 1 error
```

A strict `anodizer release` refuses an entry it is about to run the same
way, before UPX runs. It has read `enabled` by then, so its line has no
`if enabled,`; an entry whose templated `enabled` is read per crate is
refused once some crate turns it on.

## Target filtering

The `targets` field accepts glob patterns matched against Rust target triples.
The `*` wildcard matches any sequence of characters. When `targets` is set,
only binaries whose target triple matches at least one pattern are compressed.
Binaries with no target metadata are skipped when a targets filter is present.

Common patterns:

| Pattern | Matches |
|---------|---------|
| `"*-linux-*"` | All Linux targets |
| `"*-windows-*"` | All Windows targets |
| `"*-apple-darwin"` | All macOS targets |
| `"x86_64-*"` | All x86_64 targets |
| `"aarch64-*"` | All AArch64/ARM64 targets |
| `"*"` | Everything (same as omitting `targets`) |

Note that UPX itself does not support every executable format. If UPX
encounters a binary it cannot compress (for example, a format it does not
recognize), it reports a known exception such as `CantPackException` or
`UnknownExecutableFormatException`. Anodizer treats these as warnings and
skips the binary, and the build goes on.

## Pipeline position

UPX runs as the second stage in the pipeline, immediately after the build
stage and before changelog generation and archiving:

```
build -> upx -> changelog -> archive -> ...
```

This means compressed binaries are what end up in your `.tar.gz`, `.zip`, and
other archive formats. Checksums, SBOMs, and signatures all reflect the
compressed binary sizes.

In `--split` mode (where build and release are separate steps), UPX is included
in the build-only pipeline, so the compressed artifacts are available for the
later release step.

## Parallel compression

Anodizer compresses matching binaries in parallel, bounded by the global
`--parallelism` setting. Each chunk of binaries is processed concurrently
using threads, matching the parallelism model used by other stages.

## Dry run

When running with `--dry-run`, the UPX stage logs what it would compress
(including the flags it would use) without actually invoking UPX or modifying
any files.
