+++
title = "Templates"
description = "Tera template engine reference — variables, filters, and GoReleaser compatibility"
weight = 2
template = "docs.html"
+++

Anodizer uses the [Tera](https://keats.github.io/tera/) template engine (Jinja2/Django-like syntax). Templates can be used in most string fields throughout the configuration: name templates, tag templates, message templates, signing arguments, and more.

## Two syntaxes, one engine

Anodizer accepts **both** template dialects and renders them on the same Tera engine:

- **Tera-native, no-dot** — the canonical, recommended form. Reference fields by bare name (`{{ Version }}`), use Tera operators (`==`, `!=`, `and`, `or`, `not`), pipe through filters (`{{ Tag | trimprefix(prefix="v") }}`), and write control flow with `{% %}`.
- **GoReleaser / Go `text/template`** — paste a snippet straight out of a `.goreleaser.yaml` and it runs unchanged. Anodizer auto-translates Go idioms before rendering, so migrating costs nothing.

```yaml,fragment
# Both forms are equivalent — pick either, mix freely:
name_template: "{{ ProjectName }}-{{ Version }}"     # Tera-native (recommended)
name_template: "{{ .ProjectName }}-{{ .Version }}"   # GoReleaser/Go (auto-translated)
```

The docs throughout this site use the Tera-native no-dot form as the canonical idiom; the Go form is documented here for painless migration.

## Syntax

Templates use `{{ }}` for variable interpolation and `{% %}` for control flow:

```yaml,fragment
name_template: "{{ ProjectName }}-{{ Version }}-{{ Os }}-{{ Arch }}"
```

## Literal template text (`{% raw %}`)

Text between `{% raw %}` and `{% endraw %}` reaches the output byte-identical.
That covers the Go→Tera translation too: **no preprocessing pass rewrites
anything inside a raw span**. The leading-dot strip, the block conversion,
positional-call rewriting, numeric indexing and the string-literal backslash
shim all leave it alone. Raw spans are detected once and every pass
consumes that one answer, so the guarantee holds for passes added later.

```yaml
# A hook that hands a Go template to another tool, unrendered
before:
  hooks:
    - "helm template ./chart --set tag={% raw %}{{ .Chart.AppVersion }}{% endraw %}"

# A release note that quotes anodizer's own syntax
release:
  footer: "Name your artifacts with {% raw %}{{ trimprefix .Tag \"v\" }}{% endraw %}."
```

```text
{% raw %}{{ .Version }}{% endraw %}             → {{ .Version }}
{% raw %}{{ if .X }}y{{ end }}{% endraw %}      → {{ if .X }}y{{ end }}
{% raw %}{{ list.0 }}{% endraw %}               → {{ list.0 }}
{% raw %}grep '\d\+' file{% endraw %}           → grep '\d\+' file
{{ .Version }}{% raw %}{{ .B }}{% endraw %}     → 1.2.3{{ .B }}
```

Rewriting resumes at `{% endraw %}`. A nested `{% raw %}` has no special
meaning — the inner tag is literal text, so `{% raw %}{% raw %}x{% endraw %}`
renders `{% raw %}x`. A `{% raw %}` that is never closed covers the rest of the
template, which the engine then rejects:

```text
error: failed to parse template: {% raw %}{{ .Version }}
```

## Nesting depth

Parenthesised groups in one block may nest at most **64** deep. Every group is
rewritten by descending into it, so an unbounded nest exhausts the stack before
the engine sees the block at all; the limit turns that into a named error.

```yaml,fragment
# Rejected — 65 nested groups
name_template: "{{ tolower (tolower (tolower (… 62 more …))) }}"

# Accepted — bind the intermediate result to a variable
name_template: "{% set stem = trimprefix Tag \"v\" %}{{ tolower stem }}"
```

```text
error: over-nested expression in template `{{ tolower (tolower (tolower (tolower (tolo…`: parentheses nest 65 deep, past the limit of 64. Every group is rewritten by descending into it, so a deeper nest exhausts memory or the stack before the engine sees the block. Bind an intermediate result to a variable and nest fewer calls.
```

The quoted block is truncated on a char boundary, so one runaway expression
cannot spill a whole template into the message. The limit sits far above any
hand-written call — tera's own parser rejects an expression well before this
depth.

## Undefined variables

Anodizer runs Tera in strict mode: referencing an undefined variable is a
render error by default, so a typo in a name template fails the build
before a blank can be baked into a release artifact.

- **Top-level access errors**, naming the missing variable:

  ```yaml,fragment
  name_template: "{{ Typo }}"
  ```

  ```text
  error: Variable `Typo` is not defined.
  ```

  The error also lists the variables actually available in that rendering
  context — Tera appends `Available variables: ...` with the live context
  keys. That list varies by stage (a build-stage render exposes `Os` /
  `Arch`; a top-level render adds 20+ git-derived variables) and isn't
  reproduced here since it isn't a fixed contract.

  The eight [target variant](#target-variant) variables (`Arm`, `Mips`,
  `Amd64`, `Arm64`, `I386`, `Ppc64`, `Riscv64`, `Abi`) follow the same rule:
  a per-target scope (a build, an archive, a signature, an SBOM document, an
  upload URL, a publisher command) writes all eight, so inside one they are
  always defined, and outside one — an announce template, a release name —
  `"{{ ProjectName }}{{ Abi }}"` is that error. `targetVariant` is the one
  reader that tolerates the absence: it renders empty where no target is in
  scope.

- **An undefined operand inside `~` string-concat renders as empty** with no
  error. This is Tera's own coercion rule for the `~` operator, and anodizer
  does not change it:

  ```yaml,fragment
  name_template: "{{ Typo ~ '-rc1' }}"
  # -> "-rc1"
  ```

- **`.Env.MISSING` (Go-style) renders empty by design** — env var
  references always resolve, defaulting to `""` with no error, since
  most templates only reference an env var conditionally:

  ```yaml,fragment
  name_template: "{{ .Env.MISSING }}"
  # -> ""
  ```

For an *intentional* default in place of an accidental empty string, reach
for one of these idioms:

```yaml,fragment
# Top-level fallback
name_template: "{{ Typo or \"default\" }}"

# Optional chaining into a (possibly absent) nested field
name_template: "{{ Some?.Missing or \"\" }}"
```

`or` short-circuits past an undefined left-hand side the same way `~`
coerces one. `?.` suppresses the Undefined error at *every* link of a
dotted path — including a wholly undefined root as well as a missing leaf
field, so it composes with `or` for a safe default anywhere in a chain.

## Bool-or-template values

A field documented as "bool or template" takes a YAML bool (`true`, `false`),
an unquoted `1` or `0`, or a string. A string is rendered, trimmed and read in
any letter case, so `TRUE`, ` 1 ` and `False` all count. What each render
means depends on the field:

| Field | Reads as true | Reads as false | `auto` | Any other render |
|---|---|---|---|---|
| `skip`, `disable`, `enabled` (other than notarize's) and every other bool-or-template field | `true`, `1` | `false`, `0`, empty | false | false |
| a publisher's `skip_upload` | `true`, `1` | `false`, `0`, empty | true on a prerelease | false, with a warning |
| `release.skip_upload` | `true`, `1` | `false`, `0`, empty | true on a snapshot | an error |
| `docker_manifests` `skip_push` | `true`, `1` | `false`, `0`, empty | true on a prerelease | false |
| `release.make_latest` | `true`, `1` | `false`, `0`, empty | GitHub decides (`legacy`) | true |
| `release.preflight.fail_on_error` | `true`, `1` | `false`, `0` | an error | an error, an empty render included; a literal blank value falls back to the parent level, then to `true` |
| `if:` (and a hook's `if:`) | any other render | `false`, `0`, `no`, empty | true | true |
| notarize `enabled` | `true`, `1`, `yes`, any other render | `false`, `0`, `no`, a template that renders empty | true | true |

A publisher's `skip_upload` or `release.skip_upload` template that does not
render (an unknown variable, a syntax error) fails the publisher or the
release, on a strict run and a non-strict one alike, as an entry's `skip:`
and `if:` do.

For `if:`, true means the entry runs. An absent, empty or blank `if:` sets no
gate at all, so the entry always runs; the falsy set applies to what a
non-blank `if:` renders. Notarize's `enabled` reads the same way: a literal
`enabled: ""` sets no gate and notarizes, while a template that renders empty
turns notarizing off.

An entry that sets both `skip:` and `if:` reads `skip:` first. A truthy
`skip:` turns the entry off with its `skip` line, and the `if:` is not
rendered; the `if:` is read only when `skip:` lets the entry through. Every
stage with both fields (dmgs, pkgs, msis, nsis, app_bundles, snapcrafts,
blobs) reads them in that order.

Fields that take a bool without being templates read the same unquoted
`1` and `0` when the config loads:

| Setting | Accepts | A string `"1"` / `"0"` |
|---|---|---|
| `release.prerelease` | `auto`, `true`, `false`, `1`, `0` | a bool |
| `release.make_latest` | `auto`, `true`, `false`, `1`, `0`, or a template | a bool |
| `docker_manifests` `skip_push` | `auto`, `true`, `false`, `1`, `0`, or a template | a bool |
| archive `wrap_in_directory` | `true`, `false`, `1`, `0`, or a directory name | a directory name |

On `prerelease`, `make_latest` and `skip_push`, a quoted `"auto"`, `"true"`,
`"1"`, `"false"` or `"0"` is read in any letter case, so `prerelease: "TRUE"`
loads as `true`.

Any other number is refused at load time. A crate's `archives:` takes
`false` (no archives) or a list of archive entries.

```yaml
release:
  prerelease: 1          # true
  make_latest: 0         # false
crates:
  - name: myapp
    archives:
      - wrap_in_directory: 1   # true; "1" would name the directory 1
```

```yaml
crates:
  - name: myapp
    docker_manifests:
      - name_template: "ghcr.io/myorg/myapp:{{ Version }}"
        image_templates: ["ghcr.io/myorg/myapp:{{ Version }}-amd64"]
        skip_push: "{{ if IsSnapshot }}1{{ end }}"   # skips the push on a snapshot
    publish:
      homebrew_cask:
        skip_upload: auto                            # skips a prerelease
        if: "{{ not IsNightly }}"                    # renders false on a nightly, which skips
```

## GoReleaser compatibility

Anodizer auto-translates Go `text/template` syntax to its Tera equivalent before rendering, so a template copied verbatim from a `.goreleaser.yaml` works without edits. The translation covers:

- **Leading dots** — `{{ .Field }}` → `{{ Field }}` (and `{{ .Env.FOO }}` → `{{ Env.FOO }}`).
- **Go statement blocks** — `{{ if }}` / `{{ range }}` / `{{ with }}` / `{{ end }}` become Tera's `{% if %}` / `{% for %}` / `{% endif %}` / `{% endfor %}`.
- **`$` variables** — `$myvar` Go locals are accepted.
- **Comparison & logic functions** — `eq` `ne` `gt` `lt` `ge` `le` `and` `or` `not` map to Tera operators (`==` `!=` `>` `<` `>=` `<=` `and` `or` `not`).
- **`len`** — `{{ len .Tags }}` becomes `{{ Tags | length }}`.
- **Positional function calls** — every helper in the [Functions and filters](#functions-and-filters) tables accepts its Go-style positional form (`{{ trimprefix Tag "v" }}`, `{{ sha256 ArtifactPath }}`, `{{ envOrDefault "CI" "no" }}`) and is mapped to Tera's named-argument form. The variadic builtins `map` `list` `printf` `print` `println` collect their trailing arguments into an array parameter; `slice X 0 7` becomes the piped filter `X | slice(start=0, end=7)`.
- **Subexpression arguments** — a parenthesized Go call used as an argument is rewritten too, at any nesting depth, in every argument slot (including the variadic tail):

  ```text
  {{ trimprefix (base Path) "v" }}          → {{ trimprefix(s=(base(s=Path)), prefix="v") }}
  {{ trimprefix (base (dir Path)) "v" }}    → {{ trimprefix(s=(base(s=(dir(s=Path)))), prefix="v") }}
  {{ printf "%s-%s" (tolower Os) Arch }}    → {{ printf(format="%s-%s", args=[(tolower(s=Os)), Arch]) }}
  ```

  A parenthesis inside a string literal is string contents and opens no group, so `{{ trimprefix (base "x/(v9)") "(v" }}` renders `9)`. A group that never closes is rejected before rendering, with a diagnostic that quotes the offending block and counts the unclosed groups. The engine's own parse error would point at the following token. Groups that nest past the [depth limit](#nesting-depth) are rejected the same way.
- **Positional calls in a pipeline** — a `|` splits the expression into a head and one filter segment per pipe, and a Go positional call is accepted in every one of those slots:

  ```text
  {{ trimprefix .Tag "v" | upper }}         → {{ trimprefix(s=Tag, prefix="v") | upper }}
  {{ .Version | replace "v" "" | upper }}   → {{ Version | replace(from="v", to="") | upper }}
  {{ list "a" "b" | join(sep=" ") }}        → {{ list(items=["a", "b"]) | join(sep=" ") }}
  ```

  A `|` inside a string literal or a sub-expression is string contents or nesting and does not end a segment.
- **Positional calls in statement blocks** — a Go call is rewritten wherever a value expression is accepted, inside `{{ }}` and also in `if` / `else if` conditions, the collection of a `range`, and the right-hand side of a `$var :=` assignment.

  ```text
  {{ if contains (tolower .Os) "win" }}       → {% if contains(s=(tolower(s=Os)), substr="win") %}
  {{ range filter .Lines "^v" }}              → {% for val in filter(items=Lines, regexp="^v") %}
  {{ $v := trimprefix (base .Path) "v" }}     → {% set v = trimprefix(s=(base(s=Path)), prefix="v") %}
  ```
- **tera 1.x numeric indexing** — `list.0` / `a.0.b` / `a?.0` rewrite to the native `list[0]` / `a[0].b` / `a?[0]`. Numeric segments index arrays: a map key that is the string `"0"` needs `["0"]`; `.0` indexes an array. Write `[N]` in new templates.

```yaml,fragment
# Both forms are equivalent:
name_template: "{{ .ProjectName }}-{{ .Version }}"   # Go-style (compat)
name_template: "{{ ProjectName }}-{{ Version }}"       # Tera-style (native)
```

You can freely mix both styles in the same config file. The leading dot is stripped before the template is rendered.

### Common GoReleaser idiom → Tera mapping

Anodizer preprocesses most Go-template constructs into their Tera equivalents, but a handful of idioms copied verbatim from a `.goreleaser.yaml` will produce confusing errors. Use this table when migrating.

| GoReleaser idiom | Tera equivalent | Notes |
|---|---|---|
| `{{ if .IsRelease }}X{{ end }}` | `{% if IsRelease %}X{% endif %}` | Statement tags use `{% %}`; `{{ }}` prints a value |
| `{{ if .IsRelease }}X{{ else }}Y{{ end }}` | `{% if IsRelease %}X{% else %}Y{% endif %}` | `{% else %}` |
| `{{ range .Tags }}...{{ end }}` | `{% for t in Tags %}...{% endfor %}` | Tera names the loop variable explicitly |
| `{{ range $k, $v := .Env }}...{{ end }}` | `{% for k, v in Env %}...{% endfor %}` | Key/value loop |
| `{{ with .Arm }}v{{ . }}{{ end }}` | `{% if Arm %}v{{ Arm }}{% endif %}` | Tera has no `with`; reference the field by name |
| `{{ tolower .Os }}` | `{{ Os \| lower }}` — or `{{ Os \| tolower }}` | Filters use `\|`; `tolower`/`toupper` aliases provided for parity |
| `{{ replace .Tag "v" "" }}` | `{{ Tag \| replace(from="v", to="") }}` | Tera filters take named args |
| `{{ trimprefix .Tag "v" }}` | `{{ Tag \| trimprefix(prefix="v") }}` | Alias filter registered for parity |
| `{{ .Env.FOO }}` | `{{ Env.FOO }}` — or `{{ .Env.FOO }}` | Dot-prefix form is preprocessed away |
| `{{ default "x" .Tag }}` | `{{ Tag \| default(value="x") }}` | Tera pipes the value through a filter |
| `{{ eq .Os "linux" }}` | `{% if Os == "linux" %}...{% endif %}` | Equality is a normal operator |
| `{{ printf "%s-%s" .Os .Arch }}` | `{{ Os }}-{{ Arch }}` | Most `printf` formats can be inlined; use filters for padding/number formatting |

If you hit a construct not covered here, open an issue with the failing template and the intended output.

## Template variables

### Project and version

| Variable | Description | Example |
|----------|-------------|---------|
| `ProjectName` | Project name from config | `myapp` |
| `Version` | The tag's text after its prefix, as written (`v2024.01.15` gives `2024.01.15`) | `1.2.3-rc.1` |
| `RawVersion` | `major.minor.patch` of the parsed version, without prerelease or build metadata | `1.2.3` |
| `Tag` | Full git tag | `v1.2.3` |
| `Major` | Major version component | `1` |
| `Minor` | Minor version component | `2` |
| `Patch` | Patch version component | `3` |
| `Prerelease` | Prerelease suffix (empty if none) | `rc.1` |

### Git information

| Variable | Description | Example |
|----------|-------------|---------|
| `FullCommit` | Full commit hash | `abc123def456...` |
| `ShortCommit` | Short commit hash | `abc1234` |
| `Commit` | Alias for `FullCommit` | `abc123def456...` |
| `Branch` | Current git branch name | `main` |
| `CommitDate` | Committer date of HEAD in strict ISO 8601, with the committer's UTC offset | `2024-01-15T10:30:00+00:00` |
| `CommitTimestamp` | Committer date of HEAD as a Unix timestamp | `1705312200` |
| `PreviousTag` | Previous matching git tag | `v1.2.2` |
| `IsGitDirty` | `true` if working tree is dirty | `true` |
| `GitTreeState` | Working tree state | `clean` or `dirty` |

### Build context

| Variable | Description | Example |
|----------|-------------|---------|
| `Os` | Mapped OS name | `linux`, `darwin`, `windows` |
| `Arch` | Mapped architecture; see [Architecture names](#architecture-names) | `amd64`, `arm64` |
| `Arm` | 32-bit ARM version, set only where `Arch` is the bare `arm` (archive asset names split `armv7` into `Arch="arm"` + `Arm="7"`); empty everywhere `Arch` carries the composite `armv7`/`armv6` token (build, makeself, AppImage, sign) | `7` |
| `Arm64` | 64-bit ARM feature level (build, makeself, AppImage, sign) | `v8` |
| `Amd64` | x86-64 micro-architecture level from the binary's build metadata; untagged binaries carry the `v1` baseline in every context. Default name templates suppress `v1` (`{% if Amd64 and Amd64 != "v1" %}`), so only tuned `v2`/`v3` builds get a suffix | `v1`, `v3` |
| `Mips` | Always empty — `Arch` carries the full mips token (`mips64el`), so a suffix would double it | (empty) |
| `I386` | minimum 32-bit x86 instruction set (build, makeself, AppImage, sign) | `sse2` |
| `Ppc64` | 64-bit PowerPC level (build, makeself, AppImage, sign); every `powerpc64` / `powerpc64le` build carries the `power8` baseline, which `targetVariant` suppresses | `power8` |
| `Riscv64` | 64-bit RISC-V profile (build, makeself, AppImage, sign); every `riscv64gc` build carries the `rva20u64` baseline, which `targetVariant` suppresses | `rva20u64` |
| `Target` | Full target triple | `x86_64-unknown-linux-gnu` |
| `Abi` | The triple's ABI component — its fourth part, without a glibc version suffix. Set wherever `Target` is; empty for a triple that names none (`aarch64-apple-darwin`, `aarch64-linux-android`) | `gnu`, `musl`, `msvc`, `gnueabihf` |
| `Binary` | Current binary name | `myapp` |
| `ArtifactName` | Current artifact name | `myapp-1.0.0-linux-amd64.tar.gz` |
| `ArtifactPath` | Full path to artifact | `/path/to/dist/myapp-1.0.0.tar.gz` |
| `ArtifactExt` | Artifact extension (compound-aware) | `.tar.gz`, `.exe`, `.deb`, `.pkg.tar.zst` |
| `Checksums` | Combined checksum file contents | `abc123  myapp.tar.gz\n...` |
| `SourcePrefix` | Top-level directory inside the source archive (from a `source.prefix_template` ending in `/`); empty for a flat archive. Set by the source stage; useful for an SRPM `%autosetup -n {{ SourcePrefix }}`. | `myapp-1.2.3` |

### Architecture names

`Arch` is read from the first part of the target triple and spelled the way
Go names the architecture, except for 32-bit ARM, which keeps the version
(`armv7`, `armv6`), and the mips family, which keeps the Rust spelling
(`mipsel`, `mips64el`). Every Rust spelling of one architecture gets the same
name, so `riscv64gc` and `riscv64` both render `riscv64`. A first part not in
this table is used as written. In archive names,
32-bit ARM is split in two: `Arch` is `arm` and `Arm` holds the version
(`7`, `6`), so `{{ Arch }}v{{ Arm }}` renders `armv7`.

| Target | `Arch` |
|---|---|
| `x86_64-unknown-linux-gnu` | `amd64` |
| `aarch64-apple-darwin` | `arm64` |
| `armv7-unknown-linux-gnueabihf` | `armv7` |
| `armv6l-unknown-linux-gnueabihf` | `armv6` |
| `arm-unknown-linux-gnueabi` | `armv6` |
| `i686-pc-windows-msvc` | `386` |
| `i586-unknown-linux-gnu` | `386` |
| `riscv64gc-unknown-linux-gnu` | `riscv64` |
| `loongarch64-unknown-linux-gnu` | `loong64` |
| `powerpc-unknown-linux-gnu` | `ppc` |
| `powerpc64-unknown-linux-gnu` | `ppc64` |
| `powerpc64le-unknown-linux-gnu` | `ppc64le` |
| `s390x-unknown-linux-gnu` | `s390x` |
| `sparcv9-sun-solaris` | `sparc64` |
| `mips-unknown-linux-gnu` | `mips` |
| `mipsel-unknown-linux-gnu` | `mipsel` |
| `mips64-unknown-linux-gnuabi64` | `mips64` |
| `mips64el-unknown-linux-gnuabi64` | `mips64el` |
| `wasm32-unknown-unknown` | `wasm` |

```yaml
crates:
  - name: myapp
    archives:
      - name_template: "{{ ProjectName }}-{{ Version }}-{{ Os }}-{{ Arch }}"   # myapp-1.2.3-linux-riscv64 for riscv64gc-unknown-linux-gnu
```

### Release state

| Variable | Description | Example |
|----------|-------------|---------|
| `IsSnapshot` | `true` in snapshot mode | `true` |
| `IsDraft` | `true` if draft release | `false` |
| `IsNightly` | `true` in nightly mode | `false` |
| `ReleaseURL` | URL of the release this run created (see below) | `https://github.com/...` |

`ReleaseURL` is set by the release stage when it creates the release, so a
template can be rendered where it does not exist:

| Where the template renders | `ReleaseURL` |
|---|---|
| after the release stage created the release | the release's URL |
| before the release stage, or in a run that skips the release | not defined |
| in the scope of a separately tagged crate this run did not release (no `release:` block, or its release skipped) | not defined; a sibling crate's URL is never lent |
| a root hook (`before:`, `after:`, `always:`, `on_error:`) | the URL of the crate the hook reports, else empty |

A template that may render where it is not defined writes the fallback
itself, since an undefined variable is a render error:

```yaml,fragment
message_template: "{{ ProjectName }} {{ Tag }} {{ ReleaseURL or \"\" }}"
```

The `Is*` flags (`IsSnapshot`, `IsNightly`, `IsHarness`, `IsDraft`,
`IsRelease`, `IsSingleTarget`, `IsMerging`, `IsGitDirty`, `IsGitClean`,
`IsPrepare`) are real booleans, and `NightlyBuild` is a real number — use
them directly:

```yaml,fragment
if: "{{ not IsSnapshot }}"            # skip on snapshots
if: "{{ IsHarness }}"                 # only inside the determinism harness
if: "{% if NightlyBuild > 0 %}true{% endif %}"
```

Comparing them to quoted strings (`IsSnapshot == "false"`) never matches —
Tera does not coerce booleans to strings — so anodizer rejects such
conditions with a hard error; the stage is not silently skipped.

### Time

| Variable | Description | Example |
|----------|-------------|---------|
| `Date` | Current UTC time in RFC 3339 | `2024-01-15T10:30:00+00:00` |
| `Timestamp` | Current Unix timestamp | `1705312200` |
| `Now` | Current UTC time in RFC 3339, the same value as `Date` | `2024-01-15T10:30:00+00:00` |
| `Year` | Four-digit UTC year | `2024` |
| `Month` | Two-digit UTC month | `01` |
| `Day` | Two-digit UTC day of the month | `15` |
| `Hour` | Two-digit UTC hour | `10` |
| `Minute` | Two-digit UTC minute | `30` |

When `SOURCE_DATE_EPOCH` (or the older `ANODIZE_SOURCE_DATE_EPOCH`) is set, every time
variable is that instant in place of the current time, so two runs of one commit render the
same values. An empty value counts as unset; the rules are on
[Reproducible Builds](@/docs/advanced/reproducible-builds.md#the-source-date).

### Host runtime

| Variable | Description | Example |
|----------|-------------|---------|
| `RuntimeGoos` | Host OS in Go naming (GoReleaser's `{{ .Runtime.Goos }}` also works) | `linux` |
| `RuntimeGoarch` | Host architecture in anodizer's arch vocabulary — Go names except the mips family, which keeps the Rust spellings (`mipsel`/`mips64el`, where Go writes `mipsle`/`mips64le`). GoReleaser's `{{ .Runtime.Goarch }}` also works | `amd64` |
| `RustcVersion` | Host rustc release version; empty when rustc is unavailable | `1.96.0` |

```yaml,fragment
# Skip a config on non-amd64 build hosts:
if: '{{ RuntimeGoarch == "amd64" }}'
```

### Environment variables

Access environment variables via `Env`:

```yaml,fragment
name_template: "{{ ProjectName }}-{{ Env.CUSTOM_SUFFIX }}"
```

You can define custom environment variables in the config:

```yaml
env:
  - CUSTOM_SUFFIX=special
  - BUILD_MODE=production
```

### Pipeline outputs

Stages can write values to the `Outputs` map, and templates can read them:

```yaml,fragment
# Tera-style
body_template: "Build ID: {{ Outputs.build_id }}"
# Go-style (also supported)
body_template: "Build ID: {{ .Outputs.build_id }}"
```

Similar to `Var.*`, but for pipeline outputs. `Var.*` holds user config values.

> **Note:** Only reference keys that are actually set by stages. For optional keys, use the `| default` guard:
> ```yaml
> body_template: "Build: {{ Outputs.build_id | default(value=\"unknown\") }}"
> ```

### Failure-hook context (`on_error` / `on_rollback`)

These variables are bound **only** inside a publisher's `on_error` and
`on_rollback` hooks, which fire when a publish fails or is reverted:

| Variable | Env channel | Value |
|----------|-------------|-------|
| `Publisher` | `ANODIZER_PUBLISHER` | Name of the failing / reverted publisher |
| `Error` | `ANODIZER_ERROR` | This publisher's own error message; empty on a clean revert |
| `RollbackFailed` | `ANODIZER_ROLLBACK_FAILED` | `true` when the revert itself failed or could not be attempted (`on_rollback`) |
| `RollbackStatus` | `ANODIZER_ROLLBACK_STATUS` | The row's status after the revert: `rolled-back`, `rollback-failed` or `left-in-place-by-design` (`on_rollback`) |
| `RolledBack` | `ANODIZER_ROLLED_BACK` | Always `false` (`on_error`) — a release run never withdraws anything on its own |
| `Reason` | `ANODIZER_ROLLBACK_REASON` | Always empty (`on_rollback`) — the unwind replays state a prior process persisted, so the trigger cause is not available to it |

`Error` carries untrusted git/API text — read it from `$ANODIZER_ERROR` with
`--raw`; do not splice it into `cmd`. See
[Release resilience](@/docs/advanced/release-resilience.md#on-rollback-hooks) for the
full hook reference.

### Run-outcome context (root `on_error:` / `always:`)

The root-level hook blocks describe the run as a whole, with no single
publisher, so they bind a different, smaller set:

| Variable | Env channel | Bound in | Value |
|----------|-------------|----------|-------|
| `Error` | `ANODIZER_ERROR` | `on_error:`, `always:` | The pipeline error; empty string in `always:` after a successful run |
| `RolledBack` | `ANODIZER_ROLLED_BACK` | `on_error:` | Always `false` — a release run never withdraws anything on its own |
| `Success` | `ANODIZER_SUCCESS` | `always:` | Real boolean — `{% if Success %}` branches correctly |
| `Version` | `ANODIZER_VERSION` | both | Release version (e.g. `0.8.0`) |
| `Tag` | `ANODIZER_TAG` | both | Release tag (e.g. `v0.8.0`) |

```yaml
always:
  hooks:
    # Read the untrusted error text from the env channel; keep it out of `cmd`.
    - cmd: './teardown-staging.sh "$ANODIZER_SUCCESS" "$ANODIZER_ERROR"'
```

See [Global Hooks](@/docs/general/hooks.md) for the lane ordering.

### Homebrew Cask hooks

Every [Homebrew Cask](@/docs/publish/homebrew-casks.md#templated-fields) field
written into the cask (the hook bodies under `hooks.pre.*` and `hooks.post.*`,
`caveats`, `custom_block`, `url`, `binaries`, `zap`, …) binds two more
variables:

| Variable | In a `*_steps` body | In a quoted cask value or the caveats | Stands for |
|----------|---------------------|---------------------------------------|------------|
| `StagedPath` | `{{staged_path}}` | `#{staged_path}` | where the cask's contents are staged |
| `AppDir` | `{{appdir}}` | `#{appdir}` | where `.app` bundles are installed |

A quoted value that is only the variable is written as `staged_path.to_s` or
`appdir.to_s`. In Ruby the user writes (`custom_block` outside its `*_steps`
stanzas, a deprecated `install` / `uninstall` hook body), in a field written as
Ruby code (`url.using`, `livecheck.strategy`, `livecheck.regex`, the
completion `shells`) and in the prose of `description`, either variable is an
error naming the field; see
[Templated fields](@/docs/publish/homebrew-casks.md#templated-fields).

Homebrew writes its install steps tokens with the same `{{ }}` delimiters as
these templates, so the two variables write the most common ones. Any other
token is written as a quoted string in a template block:

```yaml
homebrew_casks:
  - name: myapp
    hooks:
      post:
        install_steps: |
          run "/usr/bin/xattr", args: ["-dr", "com.apple.quarantine", "{{ .StagedPath }}/myapp"]
          run "/bin/echo", args: ["{{ "{{version}}" }}"]
```

A `}}` inside a string literal does not close the block, so
`{{ "{{version}}" }}` renders `{{version}}`. `{% raw %}{{version}}{% endraw %}`
writes the same text.

## Functions and filters

Tera provides many [built-in filters](https://keats.github.io/tera/#built-in-filters) (`lower`, `upper`, `title`, `trim`, `length`, `default`, …). On top of those, anodizer registers a full set of release-oriented helpers. Most are available in **both forms** — as a filter (`{{ X | fn(...) }}`) and as a function (`{{ fn(s=X, ...) }}`) — so the GoReleaser positional form (`{{ fn X ... }}`) auto-translates onto them.

Examples below use the Tera-native no-dot idiom.

### String

| Helper | Form | Example | Result |
|--------|------|---------|--------|
| `lower` / `tolower` | filter / fn | `{{ Os \| lower }}` | `linux` |
| `upper` / `toupper` | filter / fn | `{{ Os \| upper }}` | `LINUX` |
| `title` | filter / fn | `{{ "hello world" \| title }}` | `Hello World` |
| `trim` | filter / fn | `{{ " x " \| trim }}` | `x` |
| `trimprefix` | filter / fn | `{{ Tag \| trimprefix(prefix="v") }}` | `1.2.3` |
| `trimsuffix` | filter / fn | `{{ File \| trimsuffix(suffix=".tar.gz") }}` | strips suffix |
| `replace` | filter / fn | `{{ Version \| replace(from=".", to="_") }}` | `1_2_3` |
| `split` | filter / fn | `{{ "a.b.c" \| split(sep=".") }}` | `["a","b","c"]` |
| `contains` | filter / fn | `{{ Tag \| contains(substr="rc") }}` | `true` / `false` |
| `slice` | filter | `{{ Tag \| slice(start=1, end=4) }}` | `1.2` (end-exclusive, Go semantics) |
| `reReplaceAll` | filter / fn | `{{ reReplaceAll(pattern="[^0-9]", input=Tag, replacement="") }}` | digits only |
| `urlPathEscape` | filter / fn | `{{ urlPathEscape(s=Branch) }}` | percent-encoded path segment |
| `mdv2escape` | filter / fn | `{{ Body \| mdv2escape }}` | Telegram MarkdownV2-escaped |
| `ruby_escape` | filter | `{{ Desc \| ruby_escape }}` | safe in a Ruby `"…"` literal |

### Formatting

| Helper | Form | Example | Result |
|--------|------|---------|--------|
| `printf` | fn | `{{ printf(format="%s-%s", args=[Os, Arch]) }}` | `linux-amd64` |
| `printf` | fn | `{{ printf(format="%04d", args=[Patch]) }}` | `0003` |
| `print` | fn | `{{ print(args=[Os, Arch]) }}` | `linuxamd64` (Go `Sprint`) |
| `println` | fn | `{{ println(args=[Os, Arch]) }}` | `linux amd64\n` (Go `Sprintln`) |

`printf` implements the Go verb subset `%s %d %v %x %X %o %b %c %q %f %e %E %g %G %t %%` with flags, width, and precision (Go-style exponents). `print` follows Go's `Sprint` spacing rule (a space is inserted between two adjacent operands only when neither is a string).

### Path

| Helper | Form | Example | Result |
|--------|------|---------|--------|
| `dir` | filter / fn | `{{ ArtifactPath \| dir }}` | parent directory |
| `base` | filter / fn | `{{ ArtifactPath \| base }}` | final path component |
| `abs` | filter / fn | `{{ "./dist" \| abs }}` | absolute path |
| `join` | fn | `{{/* join(elems=["sub", "..", "checksums"]) */}}` | `checksums` — joins path elements and resolves `.`/`..` |

`join` is a **path** join and exists only in function form. It is unrelated to
Tera's built-in `join` **filter**, which concatenates a list with a separator —
both keep working:

```yaml
crates:
  - name: myapp
    checksum:
      name_template: '{{/* join(elems=["sub", "..", "checksums"]) */}}.txt'   # → checksums.txt
    archives:
      - name_template: '{{ list(items=[Os, Arch]) | join(sep="-") }}'      # → linux-amd64
```

The GoReleaser positional form auto-translates:
`{{ join "sub" ".." "checksums" }}` → `{{/* join(elems=["sub", "..", "checksums"]) */}}`.

### List and map

| Helper | Form | Example | Result |
|--------|------|---------|--------|
| `list` | fn | `{{ list(items=[Os, Arch]) \| join(sep="-") }}` | `linux-amd64` |
| `list` (rendered bare) | fn | `{{/* list(items=["a", "b"]) */}}` | `["a", "b"]` — see the note below |
| `map` | fn | `{% set M = map(pairs=["a", 1]) %}{{ M.a }}` | `1` |
| `index` | fn | `{{ index(collection=Parts, key=0) }}` | element at index |
| `indexOrDefault` | fn | `{{ indexOrDefault(map=M, key="k", default="-") }}` | value or default |
| `in` / `contains_any` | filter / fn | `{{ in(items=["rc", "beta"], value=Prerelease) }}` | `true` / `false` |
| `filter` | filter / fn | `{{ filter(items=Lines, regexp="^v") }}` | matching lines |
| `reverseFilter` | filter / fn | `{{ reverseFilter(items=Lines, regexp="^#") }}` | non-matching lines |
| `englishJoin` | filter / fn | `{{ englishJoin(items=Names) }}` | `a, b, and c` |

#### Direct array rendering

A helper that returns an array — `list`, `split`, `filter`, `reverseFilter`, or a
structured field — stringifies as a quoted, comma-separated array when it is
interpolated without a joining filter. GoReleaser's Go templates print the same
value as `[a b]`, so a config migrated verbatim produces different text:

```text
{{ list "a" "b" }}          → ["a", "b"]     (anodizer)
{{ list "a" "b" }}          → [a b]          (GoReleaser)
```

The divergence is deliberate. `list` returns a real collection, which is what
every non-degenerate use needs — `{{ if in (list "a" "b") Os }}`,
`{% for x in list("a", "b") %}` — and producing Go's spacing would mean
returning a pre-formatted *string* instead, breaking both. Rendering it as a
collection also keeps it identical to every other array in the engine;
special-casing `list` alone would leave `{{ list "a" "b" }}` and
`{{ split "a.b" "." }}` printing two different shapes.

Choose the separator explicitly whenever the value ends up in consumer-visible
text (a changelog entry, a release note, an announcement body). The Go
positional form of the constructor works here too, so a config copied from a
`.goreleaser.yaml` needs no rewrite:

```yaml,fragment
message_template: "built for {{ list Os Arch | join(sep=\" \") }}"             # a b
message_template: "built for {{ list(items=[Os, Arch]) | join(sep=\" \") }}"   # a b
message_template: "built for {{ englishJoin(items=[Os, Arch]) }}"              # a and b
```

### Semver

| Helper | Form | Example | Result |
|--------|------|---------|--------|
| `incpatch` | filter / fn | `{{ Version \| incpatch }}` | `1.2.4` |
| `incminor` | filter / fn | `{{ Version \| incminor }}` | `1.3.0` |
| `incmajor` | filter / fn | `{{ Version \| incmajor }}` | `2.0.0` |

<!-- The Environment/File/Time examples whose arguments are all string literals
     are wrapped in zola's comment-escape (open brace pair + /* ... */ + close):
     zola parses such inline code as a shortcode invocation and fails the build
     on the unknown name. Calls that reference variables (e.g. s=Branch) do not
     parse as shortcodes, are left alone by zola, and need no escape. -->

### Target variant

| Helper | Form | Example | Result |
|--------|------|---------|--------|
| `targetVariant` | fn | `{{/* targetVariant() */}}` — or the Go form `{{ targetVariant . }}` | `_musl`, `v3_gnu`, `v7_gnueabihf`, empty |

`targetVariant` renders the suffix that tells apart builds sharing an OS and
architecture but built for different target variants. It reads the per-target
variables of the current scope and writes each one that is set and is not the
toolchain baseline:

| Variable | Written as | Baseline (renders nothing) |
|---|---|---|
| `Arm` | `v<value>` | — |
| `Mips` | `_<value>` | — |
| `Amd64` | `<value>` | `v1` |
| `Arm64` | `<value>`, a `,` written as `-` | `v8`, `v8.0` |
| `I386` | `<value>` | `sse2` |
| `Ppc64` | `<value>` | `power8` |
| `Riscv64` | `<value>` | `rva20u64` |
| `Abi` | `_<value>` | — |

The ABI belongs to the target and not to the architecture: a gnu and a musl
build of one machine render the same `Os` and `Arch`, and `targetVariant` is
what separates them.

```yaml
crates:
  - name: myapp
    archives:
      - name_template: "{{ .ProjectName }}_{{ .Version }}_{{ .Os }}_{{ .Arch }}{{ targetVariant . }}"
```

| Target | Rendered name |
|---|---|
| `x86_64-unknown-linux-gnu` | `myapp_1.2.3_linux_amd64_gnu` |
| `x86_64-unknown-linux-musl` | `myapp_1.2.3_linux_amd64_musl` |
| `x86_64-unknown-linux-gnu`, `amd64_variant: v3` | `myapp_1.2.3_linux_amd64v3_gnu` |
| `armv7-unknown-linux-gnueabihf` | `myapp_1.2.3_linux_armv7_gnueabihf` |
| `x86_64-pc-windows-msvc` | `myapp_1.2.3_windows_amd64_msvc` |
| `aarch64-apple-darwin` | `myapp_1.2.3_darwin_arm64` |

The default [SBOM document name](@/docs/packages/source-sbom.md) for
`artifacts: binary` ends in it. The default archive name does not: it carries
the micro-architecture level only, so a crate that archives both a gnu and a
musl build of one machine needs `targetVariant`, `Abi` or `Target` in its
`name_template`. In a scope with no target, `targetVariant` renders empty.

The eight variables in the table render empty in such a scope too, where any
other name that was never set fails the render:

```yaml
announce:
  email:
    message_template: "{{ ProjectName }} {{ Tag }}{{ Abi }}"   # myapp v1.2.3 — no target here, so Abi is empty
    # "{{ ProjectName }} {{ Abii }}" fails: Variable `Abii` is not defined
```

`targetVariant` takes the template context and nothing else. Inside a
`{{ with }}` or `{{ range }}` block the `.` is the block's own value, so the
call is written `{{ targetVariant $ }}` there; `{{ targetVariant .Env }}`,
`{{ targetVariant "x" }}` and `{{ .Os | targetVariant }}` are refused, by the
render and by `anodizer check config`, with a message that names what was
passed and the spelling that works (``got `.Env`: use it as '{{ targetVariant . }}'``).

`Abi` on its own names just that component:

```yaml
binary_signs:
  - asset_name_template: "{{ Binary }}-{{ Version }}-{{ Os }}-{{ Arch }}-{{ Abi }}"   # app-1.2.3-linux-amd64-musl
```

### Environment

| Helper | Form | Example | Result |
|--------|------|---------|--------|
| `Env.NAME` | var | `{{ Env.GITHUB_TOKEN }}` | env var value |
| `envOrDefault` | fn | `{{/* envOrDefault(name="CI", default="local") */}}` | value or default |
| `isEnvSet` | fn | `{{/* isEnvSet(name="CI") */}}` | `true` / `false` |

### File

| Helper | Form | Example | Result |
|--------|------|---------|--------|
| `readFile` | fn | `{{/* readFile(path="VERSION") */}}` | file contents (empty on error) |
| `mustReadFile` | fn | `{{/* mustReadFile(path="VERSION") */}}` | file contents (errors if missing) |

### Time

| Helper | Form | Example | Result |
|--------|------|---------|--------|
| `time` | fn | `{{/* time(format="2006-01-02") */}}` | current date (Go layout accepted) |
| `now_format` | filter | `{{ Now \| now_format(format="%Y-%m-%d") }}` | current date (chrono format) |
| `date` | filter | `{{ Now \| date(format="%Y%m%d") }}` | `20260703` |

`date` formats a Unix timestamp (integer), an RFC 3339 datetime string, a naive `%Y-%m-%dT%H:%M:%S` datetime, or a plain `%Y-%m-%d` date. `format` takes chrono strftime specifiers (default `%Y-%m-%d`). `timezone` takes an IANA name (`timezone="America/New_York"`) and converts timestamps and offset-carrying RFC 3339 inputs; naive datetime and plain-date inputs format as UTC and ignore it. `locale` is not supported and errors — output is always POSIX-locale.

### Hashing

Fourteen hash functions take a file path argument (`s=`) and return the lowercase hex digest of that file's contents:

`md5` · `crc32` · `sha1` · `sha224` · `sha256` · `sha384` · `sha512` · `sha3_224` · `sha3_256` · `sha3_384` · `sha3_512` · `blake2b` · `blake2s` · `blake3`

```yaml,fragment
body_template: "checksum: {{ sha256(s=ArtifactPath) }}"
```

> **Not supported (intentionally):** Go's `html`, `js`, `urlquery`, and `call` builtins are web-escaping / reflection helpers with no role in release templating, so they are not registered. Everything else from GoReleaser's function set — plus the Go `text/template` builtins that matter — is present.

## Control flow

Tera supports conditionals and loops:

```yaml,fragment
header: |
  {% if IsSnapshot %}
  **This is a snapshot build — not for production use.**
  {% else %}
  ## {{ ProjectName }} {{ Version }}
  {% endif %}
```

```yaml,fragment
# Loops (less common in config, but available)
message_template: |
  New release: {{ Tag }}
  {% for crate in crates %}
  - {{ crate.name }}: {{ crate.version }}
  {% endfor %}
```
