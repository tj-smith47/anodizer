+++
title = "NPM"
description = "Publish prebuilt binaries through the npm registry"
weight = 86
template = "docs.html"
+++

Anodizer publishes your compiled binaries through the npm registry, letting users install your CLI via `npm install -g <name>`. This is how leading Rust CLIs ship binaries through npm — biome treats npm as its *primary* distribution channel, and git-cliff ships the same way.

Two distribution modes are supported, selected by `mode:`:

| `mode` | What it emits | When to use |
|--------|---------------|-------------|
| `optional-deps` (**default**) | One thin per-platform package per built target + a metapackage whose `optionalDependencies` list them. npm's native `os`/`cpu`/`libc` resolution installs only the matching prebuilt package. No download, no postinstall. | The modern default. The biome / git-cliff pattern. |
| `postinstall` | A single package carrying a `postinstall.js` shim that downloads + sha256-verifies the matching release archive at install time. | Registries or policies that disallow per-platform packages. |

## Version form

**Version form:** the normalized version: a tag `v2024.01.15` sends `2024.1.15`, and `v1.2` sends `1.2.0`.

## Classification

| Group | Required (default) | Rollback | Token scope |
|-------|--------------------|----------|-------------|
| Submitter | `true` | `npm unpublish` (72h window) | `NPM_TOKEN` |

## Quick start (optional-deps)

```yaml
npms:
  - scope: "@biomejs"      # scope for the per-platform packages
    metapackage: biome     # the package users `npm install`
    bin: biome             # command name the metapackage installs
    access: public         # required for new scoped packages
```

Run with `NPM_TOKEN=<your token>` exported. For each built target anodizer:

1. Derives the npm `os`/`cpu`/`libc` selectors from the target triple (e.g. `x86_64-unknown-linux-musl` → `{ os: [linux], cpu: [x64], libc: [musl] }`).
2. Emits one per-platform package `@scope/<bin>-<os>-<cpu>[-<libc>]` embedding the prebuilt binary (mode `0o755`).
3. Emits the metapackage, listing every per-platform package under `optionalDependencies` and shipping a `bin` shim that resolves the installed one via `require.resolve` and execs it.
4. Publishes the per-platform packages first, then the metapackage, so the optional dependencies resolve at install time.

The `os`/`cpu`/`libc` triples are **always derived from the actual built targets**, so `npm install` resolves the right package on every consumer's platform. npm's naming differs from anodizer's internal naming (npm `os`: `linux`/`darwin`/`win32`; npm `cpu`: `x64`/`arm64`/`ia32`; npm `libc`: `musl`/`glibc`), and anodizer maps between them automatically (including `gnu` → npm's `glibc`).

### Generated layout (optional-deps)

```
@scope/cli-linux-x64-musl    package.json: { os:[linux], cpu:[x64], libc:[musl] }  + binary (0o755)
@scope/cli-linux-x64-glibc   package.json: { os:[linux], cpu:[x64], libc:[glibc] } + binary (0o755)
@scope/cli-darwin-arm64      package.json: { os:[darwin], cpu:[arm64] }            + binary (0o755)
@scope/cli-win32-x64         package.json: { os:[win32],  cpu:[x64] }              + binary (0o755)
cli  (metapackage)           package.json: { optionalDependencies: { …all above… }, bin: { cli: shim.js } }
                             shim.js: require.resolve(<matching pkg>) + spawnSync(...)  (musl detection, BINARY_OVERRIDE)
```

### libc-aware linux packages

By default (`libc_aware: true`) anodizer emits **separate** packages for linux musl and glibc, distinguished by the npm `libc` selector — musl and glibc binaries are not interchangeable, so collapsing them risks installing the wrong one. Set `libc_aware: false` to emit a single linux package per cpu with no `libc` selector (matching tools that ship a single linux binary):

```yaml
npms:
  - scope: "@acme"
    metapackage: cli
    libc_aware: false     # one @acme/cli-linux-x64, with no -musl / -glibc split
```

### Custom per-platform package names

By default the per-platform packages are named `<scope>/<bin>-<os>-<cpu>[-<libc>]` using npm's tokens. `platform_name_template` replaces that entire name with a rendered template — the whole package name, per platform. With a template set, `scope:` becomes optional: a rendered name with no leading `@` is published unscoped (and validated as a legal npm name), or prefixed with `scope` when one is configured.

Beyond the standard release template context, four platform variables are available (values shown for concrete targets):

| Variable | Source | `x86_64-unknown-linux-musl` | `aarch64-apple-darwin` | `x86_64-pc-windows-msvc` |
|----------|--------|------------------------------|------------------------|--------------------------|
| `NpmOs` | npm `os` selector | `linux` | `darwin` | `win32` |
| `NpmCpu` | npm `cpu` selector | `x64` | `arm64` | `x64` |
| `NpmLibc` | npm `libc` selector | `musl` | *(empty)* | *(empty)* |
| `Os` | anodizer target mapping | `linux` | `darwin` | `windows` |
| `Arch` | anodizer target mapping | `amd64` | `arm64` | `amd64` |

Use `Os` when you want `windows` in the name (git-cliff-style) in place of npm's `win32`:

```yaml
npms:
  - metapackage: myapp
    bin: myapp
    libc_aware: false
    platform_name_template: "myapp-{{ Os }}-{{ NpmCpu }}"
```

```
myapp-linux-x64        package.json: { name: myapp-linux-x64,    os:[linux],  cpu:[x64] }
myapp-darwin-arm64     package.json: { name: myapp-darwin-arm64, os:[darwin], cpu:[arm64] }
myapp-windows-x64      package.json: { name: myapp-windows-x64,  os:[win32],  cpu:[x64] }
```

The npm `os`/`cpu`/`libc` selector **fields** inside each `package.json` always keep npm's tokens (such as `win32`) whatever the name template says; the template shapes only the package *name*.

If the template renders the same name for two distinct platforms — the classic case is omitting `{{ NpmLibc }}` while `libc_aware: true` keeps musl and glibc separate — the publisher fails with a config error naming the colliding packages:

```
npm: platform_name_template renders the same package name for multiple
platforms: myapp-linux-x64 — include enough platform vars (NpmOs / NpmCpu /
NpmLibc) to make every per-platform name unique
```

`platform_name_template` applies to `optional-deps` mode only; setting it in `postinstall` mode is a hard error.

### Platform packages only {#publishing-platform-packages-only}

`skip_metapackage` emits and publishes **only** the per-platform packages — no metapackage, no `optionalDependencies` aggregate, no `bin` shim. Use it when the base npm package is hand-maintained — e.g. a TypeScript library that owns the package name and lists the binary packages under its own `optionalDependencies` — while anodizer owns building and publishing the per-platform binary packages:

```yaml
npms:
  - scope: "@myapp"
    bin: myapp
    access: public
    skip_metapackage: true
```

This publishes `@myapp/myapp-linux-x64-musl`, `@myapp/myapp-darwin-arm64`, … and nothing else; the hand-written base package references them itself.

Like `skip`, the field also accepts a template string, so a single config can gate the metapackage per release:

```yaml
npms:
  - scope: "@myapp"
    skip_metapackage: "{{ .IsSnapshot }}"   # snapshots publish platform packages only
```

`skip_metapackage` applies to `optional-deps` mode only; setting it in `postinstall` mode (which has no metapackage) is a hard error.

### Target subsets {#publishing-a-subset-of-targets}

A project may build more targets than it publishes to npm. `targets:` restricts this publisher to a subset of the built target triples — only artifacts whose triple is listed become packages; the rest are silently skipped (a target left out of scope is *not* the same as a target with no npm `os`/`cpu` mapping, which is warned about). It is orthogonal to `ids:` — both filters apply.

For example, git-cliff builds twelve targets but ships npm for six:

```yaml
npms:
  - metapackage: git-cliff
    platform_name_template: "git-cliff-{{ Os }}-{{ NpmCpu }}"
    libc_aware: false
    targets:
      - x86_64-unknown-linux-gnu
      - aarch64-unknown-linux-gnu
      - x86_64-pc-windows-msvc
      - aarch64-pc-windows-msvc
      - x86_64-apple-darwin
      - aarch64-apple-darwin
```

A listed triple that no selected build produces is a config error naming the offending triple, so a typo fails preflight and cannot narrow the publisher to nothing.

## postinstall mode

```yaml
npms:
  - mode: postinstall
    name: "@anodizer/demo"
    access: public
    format: tgz           # archive format the shim downloads
```

In this mode anodizer collects the release **archive** artifacts, renders a `package.json` whose `anodizer.binaries` table maps `process.platform`/`process.arch` to the per-platform download URL + sha256, and a `postinstall.js` shim that selects the matching entry, downloads it, sha256-verifies, and extracts the binary into `bin/`.

```
package/
├── package.json
├── postinstall.js
├── bin/
│   └── <name>.js          # launcher (spawns the native binary)
├── README.md              # from extra_files
└── LICENSE                # from extra_files
```

> **`--ignore-scripts` skips the postinstall.** End-users running `npm install --ignore-scripts` get an installed package whose binary is missing. The `optional-deps` mode does not have this failure mode (it has no install scripts) — another reason it is the default.

## NPM config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `mode` | string | `optional-deps` | Distribution strategy: `optional-deps` or `postinstall` |
| `scope` | string | none | npm scope for per-platform packages (`optional-deps`; required unless `platform_name_template` is set) |
| `metapackage` | string | `name`/crate name | Metapackage name users install (`optional-deps`) |
| `bin` | string | metapackage basename | Command name the metapackage installs (`optional-deps`) |
| `libc_aware` | bool | `true` | Emit linux musl/glibc as separate packages (`optional-deps`) |
| `platform_name_template` | string | none | Full-name template for per-platform packages (`optional-deps` only). See [Custom per-platform package names](#custom-per-platform-package-names) |
| `skip_metapackage` | string/bool | none | Publish only the per-platform packages; no metapackage (`optional-deps` only, templated like `skip`). See [Publishing platform packages only](#publishing-platform-packages-only) |
| `id` | string | none | Unique identifier (for `--id=...` selection) |
| `ids` | list | none | Filter artifacts by build ID (matches `crate_name`) |
| `targets` | list | all built | Target-triple allowlist: publish only these triples (`optional-deps` + `postinstall`). See [Publishing a subset of targets](#publishing-a-subset-of-targets) |
| `name` | string | crate name | Package name (postinstall package, or metapackage fallback) |
| `description` | string | `metadata.description` | Package description |
| `homepage` | string | `metadata.homepage` | Homepage URL |
| `keywords` | list | none | NPM package keywords |
| `license` | string | `metadata.license` | License identifier |
| `author` | string | none | Package author |
| `repository` | string | none | Git repository URL |
| `bugs` | string | none | Bug tracker URL |
| `access` | string | none | NPM access level (`public` or `restricted`) |
| `tag` | string | `latest` | NPM dist-tag |
| `format` | string | `tgz` | Download archive format (`postinstall` only) |
| `url_template` | string | derived | Download URL template override (`postinstall` only) |
| `registry` | string | `https://registry.npmjs.org` | Registry endpoint |
| `token` | string | `NPM_TOKEN` env var | Auth token (templated; prefer env var). Optional under Trusted Publishing — omit it to authenticate via GitHub Actions OIDC. |
| `auth` | `auto` \| `token` \| `oidc` | `auto` | Credential-selection strategy, evaluated **per published package**. See [Authentication](#authentication). |
| `extra_files` | list | `[README*, LICENSE*]` | Glob set of files to include |
| `templated_extra_files` | list | none | Template-rendered file mappings (`{src, dst}`) |
| `extra` | map | none | Free-form root-level `package.json` fields (shallow-merged) |
| `skip` | string/bool | none | Skip this publisher (template-conditional; legacy `disable:` spelling accepted as an alias) |
| `if` | string | none | Template condition; skip when it renders `false`, `0`, `no` or empty, in any letter case. An absent, empty or blank `if:` imposes no gate and always runs; the falsy test applies to what a non-blank gate renders. |
| `required` | bool | `true` | Whether failure here aborts the release |

## Authentication

Anodizer authenticates to npm in one of two ways — a long-lived **token** (`NPM_TOKEN` / `cfg.token`) or **Trusted Publishing (OIDC)** — and chooses between them **per published package**. It never publishes anonymously: with neither credential available it hard-errors.

The `auth` field selects the strategy:

| `auth` | Behaviour |
|--------|-----------|
| `auto` (default) | Decide per package by probing the registry for the package's existence. An **existing** package prefers OIDC when an OIDC context is present (else the token); a **brand-new** package always uses the token (Trusted Publishing cannot create a non-existent package). On a failed OIDC publish, `auto` falls back to the token — see [OIDC failure fallback](#oidc-failure-fallback). |
| `token` | Uses only the token, with no OIDC attempt. Errors if no token is set. The historical behaviour. |
| `oidc` | Uses only OIDC, with no token fallback. Errors if no OIDC context is present. A failed exchange fails the npm publisher, and so the release while npm is `required` (the default). |

### Preflight severity for an unusable token

The [preflight](@/docs/general/preflight.md) — run by `anodizer preflight` on the pre-tag CI job and by `anodizer release` before any stage — asks two things of an npm entry: that the declared credentials are **present** (no network call), and that they **work**: `GET <registry>/-/whoami` when a token resolves, plus `GET <registry>/<pkg>/<version>` for a duplicate version.

The credential probe grades an **unusable** token — one whose `token:` template fails to render, or one `whoami` answers 401/403 on — by whether the run has another way to authenticate:

| `auth` | OIDC context present | Preflight result |
|--------|----------------------|------------------|
| `token` | any | **Blocker** — the token is the only credential. The message ends in `— rotate or remove NPM_TOKEN`. |
| `auto` | no | **Blocker** — same reason, same remediation. |
| `auto` | yes | **Warning**: `npm token invalid or expired for '<pkg>' on <registry>; existing packages publish via OIDC (Trusted Publishing), a brand-new package would fail — rotate or remove NPM_TOKEN`. Every package that already exists still publishes. |
| `oidc` | any | No token is resolved and none is probed, so neither a stale token nor an unrenderable `token:` template is reported. A configured token — a `token:` in the entry, or `NPM_TOKEN` in the environment — gets a verbose "ignored" note naming the package and registry; a tokenless entry gets no note. |

A `whoami` that cannot reach a verdict at all (the registry is down, or answers 5xx) reports `could not verify npm token`: a Warning by default, promoted to a Blocker by `--strict` — except under `auth: auto` in an OIDC context, where it stays a Warning for the same reason the row above does.

The Warning rows exist because a preflight Blocker aborts the **whole** check, including publishers that never touch the npm token — a stale `NPM_TOKEN` must not stop a PyPI or crates.io publish.

An OIDC context means both `ACTIONS_ID_TOKEN_REQUEST_URL` and `ACTIONS_ID_TOKEN_REQUEST_TOKEN` are set and non-empty; GitHub injects them into a job that grants `permissions: id-token: write`.

### Per-package selection

In `optional-deps` mode a single `npms[]` entry publishes a **metapackage plus one package per platform**. The metapackage often already exists (with a Trusted Publisher configured) while the per-platform sub-packages are brand new on a given release. With `auth: auto` and `NPM_TOKEN` set, anodizer publishes the **new sub-packages via the token** (Trusted Publishing cannot create them) and the **existing metapackage via OIDC** — in one run, no per-package config:

```yaml
npms:
  - scope: "@anodizer"
    metapackage: demo
    auth: auto      # default — per-package selection
```

Set `NPM_TOKEN` in the workflow for as long as an entry still publishes package names that do not exist yet; `auto` exercises Trusted Publishing wherever a package already exists and a Trusted Publisher is configured, and uses the token only where it must. Once every name exists, drop the secret from that workflow.

### OIDC failure fallback

In `auto` mode only, when OIDC is chosen for an existing package and the `npm publish` **fails**, and a token is available, anodizer **retries that package with the token** and emits a loud warning naming the package:

```
WARN  OIDC / Trusted Publishing publish FAILED for '@anodizer/demo'; falling back to
      NPM_TOKEN — Trusted Publishing was NOT exercised for this package. Verify the
      package's Trusted Publisher config (registry, repository, workflow).
```

The release succeeds via the token, but the operator clearly sees that Trusted Publishing did not work for that package and can fix its Trusted Publisher config. In `oidc` mode there is **no fallback**: a failed exchange fails the npm publisher, and so the release while npm is `required` (the default). In `token` mode OIDC is never attempted.

### Trusted Publishing (tokenless OIDC) — recommended

Under GitHub Actions, npm's [Trusted Publishing](https://docs.npmjs.com/trusted-publishers) exchanges the workflow's OIDC token for a short-lived publish credential — **no long-lived `NPM_TOKEN` secret in the workflow**, and [provenance](https://docs.npmjs.com/generating-provenance-statements) is attached automatically.

Requirements:

- **npm CLI ≥ 11.5.1** and **Node ≥ 22.14.0** on the runner (the version that ships the OIDC exchange).
- The publishing job grants `permissions: id-token: write`.
- A Trusted Publisher is configured on npmjs.com for the package.

Configure the Trusted Publisher once per package: **npmjs.com → the package → Settings → Trusted Publishing → Add a GitHub Actions publisher**, with:

| Field | Value |
|-------|-------|
| Organization or user | `tj-smith47` |
| Repository | `anodizer` |
| Workflow filename | `publish-oidc.yml` |
| Environment | *(leave blank unless your job uses one)* |

The Trusted Publisher matches the **file that actually runs the publish**. Anodizer's
own release runs the OIDC publishers from a standalone `publish-oidc.yml`
(see [below](#provenance-needs-a-github-hosted-runner)), so that is the filename to
register; `release.yml` only dispatches it. Name whichever workflow file
in your repo invokes `anodizer release --publish-only --publishers npm`.

Once configured, anodizer detects the OIDC context (the GitHub-injected `ACTIONS_ID_TOKEN_REQUEST_URL` / `ACTIONS_ID_TOKEN_REQUEST_TOKEN` env vars), writes a process-private `.npmrc` carrying **no token line**, and threads those OIDC request vars into the `npm publish` subprocess so the npm CLI performs the exchange itself. No secret is read or written.

### Provenance needs a GitHub-hosted runner

npm provenance attestations are produced through GitHub's OIDC provenance flow, which
npm only accepts from a **GitHub-hosted** runner. On a self-hosted runner the provenance
exchange is unavailable, and npm rejects a publish that requests it.

This github-hosted requirement comes from **npm's provenance policy**. GitHub Actions
OIDC in general has no such limit. GitHub creates a valid OIDC id-token on self-hosted
runners too; npm's provenance verifier is what rejects the `self-hosted` runner-environment
claim. Anodizer's other OIDC-authenticated publisher — the [MCP registry](@/docs/publish/mcp-registry.md)
(`auth.type: github-oidc`) — runs on a self-hosted runner without issue, because that
registry verifies repository ownership (issuer, audience, and `repository_owner`) and
does not check the runner environment. So only npm needs the separate github-hosted job.

Anodizer degrades gracefully: when it detects that provenance cannot be produced on the
current runner, it publishes **without** provenance, emits a warning, and the release
goes on. The package still ships; only the provenance attestation is absent.

To keep provenance, run npm on a separate GitHub-hosted job. Anodizer's own release does
exactly this, and moves **every** publisher that authenticates from a GitHub Actions
OIDC identity onto one hosted workflow: npm (provenance), pypi ([Trusted
Publishing](@/docs/publish/pypi.md#trusted-publishing-oidc)), and cargo ([crates.io Trusted
Publishing](@/docs/publish/crates-io.md#trusted-publishing-oidc)). The main publish runs on a
self-hosted runner with `--skip=npm,pypi,cargo`; the complementary
`--publishers npm,pypi,cargo` runs in a **standalone `publish-oidc.yml`**.

That workflow is a standalone workflow (neither an inline job nor a reusable
`workflow_call`) because crates.io and PyPI Trusted Publishing **reject the `workflow_run` event**
that anodizer's `release.yml` fires on (`"does not support the workflow_run event
trigger — use push, release, or workflow_dispatch"`). The OIDC `event_name` claim is
fixed per workflow-run, so no job inside `release.yml` can present an accepted trigger.
`publish-oidc.yml` is `on: workflow_dispatch` — an accepted trigger — and `release.yml`
dispatches it after the main publish succeeds, then waits on its verdict. npm alone is
unaffected (its provenance only *records* the trigger and does not gate on it), but it runs in
the same hosted workflow so a single job owns every OIDC publisher.

```yaml
# not an anodizer config
# release.yml — on: workflow_run (after CI)
jobs:
  publish:                       # self-hosted: everything except the OIDC publishers
    runs-on: self-hosted
    steps:
      # --skip=preflight: the pre-tag preflight job already ran the engine on this tree
      - run: anodizer release --publish-only --skip=preflight,npm,pypi,cargo

  dispatch-oidc:                 # dispatches the standalone OIDC workflow and waits
    needs: publish
    permissions:
      actions: write             # dispatch publish-oidc.yml via the Actions API
    steps:
      - run: gh workflow run publish-oidc.yml --ref master -f sha=<tagged-sha> ...
```

```yaml
# not an anodizer config
# publish-oidc.yml — on: workflow_dispatch (an accepted Trusted-Publishing trigger)
jobs:
  publish-oidc:                  # github-hosted: npm provenance + PyPI + crates.io TP
    runs-on: ubuntu-latest
    permissions:
      id-token: write            # issues npm provenance + PyPI + crates.io upload tokens
    steps:
      # --skip=preflight: the pre-tag preflight job already ran the engine on this tree
      - run: anodizer release --publish-only --publishers npm,pypi,cargo --skip=preflight
```

The `--publishers`/`--skip` selectors that make this split possible are described in
[Selecting publishers](@/docs/publish/selecting-publishers.md).

### `NPM_TOKEN` fallback

A Trusted Publisher cannot be attached to a package that does not yet exist, so the **first** publish that creates the package needs a token. Set the `NPM_TOKEN` env var (an [automation token](https://docs.npmjs.com/creating-and-viewing-access-tokens)); anodizer writes a process-private `.npmrc` carrying `//registry.npmjs.org/:_authToken=$NPM_TOKEN` and passes `--userconfig <that .npmrc>` to `npm publish`. The token is never placed on the argv and the `.npmrc` is deleted after publish completes.

Under the default `auth: auto`, a token is used for **brand-new** packages and as the credential when no OIDC context is present; **existing** packages prefer OIDC when one is. To force token-only auth regardless of existence, set `auth: token`.

Once every package an entry publishes exists, the token buys nothing on an OIDC job — drop it from that workflow and publish the first version of any new package name from a separate token-carrying workflow. A token left in place is one more secret to rotate, and a stale one shows up as the preflight Warning above.

Three things change on a job that carries no token at all:

- **No fallback.** The `auto`-mode OIDC→token retry needs a token to retry with, so a failed Trusted Publishing exchange fails the publish outright — the same behaviour `auth: oidc` has by design.
- **Every package name needs its own Trusted Publisher.** In `optional-deps` mode one entry publishes the metapackage *and* one package per platform; a name without a Trusted Publisher configured has nothing to exchange the OIDC token for.
- **Rollback degrades to manual.** `npm unpublish` authenticates with the token named in the recorded evidence (`NPM_TOKEN` by default). With that variable unset, `anodizer tag rollback` warns per package, tells the operator to run `npm unpublish <pkg>@<version>` themselves inside npm's 72h window, and fails the row, so the tags are kept until a run with the token set unpublishes it ([A rollback that leaves work in place](@/docs/advanced/release-resilience.md#a-rollback-that-leaves-work-in-place)).

For a private registry (e.g. GitHub Packages):

```yaml
npms:
  - scope: "@anodizer"
    metapackage: demo
    registry: "https://npm.pkg.github.com"
    access: restricted
```

## Scoped vs unscoped packages

Scoped packages (`@org/name`) on npmjs.org default to **restricted** access unless `access: public` is set. Without `access: public`, the first publish of a scoped package on a free npm account fails with a `403`. In `optional-deps` mode the per-platform packages are always scoped (`scope:` is required), so `access: public` is typically needed there.

## Rollback

`anodizer tag rollback`'s publisher-unwind step is npm's rollback path.
Within the 72-hour window after publishing, it runs `npm unpublish
<name>@<version> --force` for each recorded target (every per-platform
package and the metapackage in `optional-deps` mode). Outside the window,
or once the version has dependents, npm refuses with `E405`: the version is
left in place by design, and the warning names the `npm deprecate` command
to run, with `--registry <url>` when the entry publishes to another
registry than npmjs.org.

Before it deletes anything, `tag rollback` asks the registry whether the
version is already live, since npm never takes a version twice. It asks
about every package the entry publishes: each per-platform package of the
configured targets and the metapackage unless `skip_metapackage: true`.
One live package refuses the rollback and keeps the tags, and the refusal
names the package, its version and the registry.

A `platform_name_template` is rendered for each configured target with
the variables the release gives it per target (`Os`, `Arch`, `Target`,
`Abi`, `Arm`, `Arm64`, `Amd64`, `Mips`, `I386`, `Ppc64`, `Riscv64`,
`NpmOs`, `NpmCpu`, `NpmLibc`), so `myapp-{{ Os }}-{{ NpmCpu }}` names
every package it published. A template that reads any other variable
anywhere, a `default` operand and an `if` condition included
(`{{ ProjectName | default(value="x") }}`, `{% if Version %}`, `.Env`, an
artifact), or calls a function that reads the environment, a file or the
clock (`envOrDefault`, `isEnvSet`, `readFile`, `mustReadFile`, `time`,
`now_format`), or a `scope`, `name` or `registry` written as a template,
needs a release run to render, so the probe cannot name the packages and
refuses as well, naming what the template reads; `--force` rolls back past
it.

npm answers `E404` both for a version it does not hold and for a package
the token cannot see (a private package, a token for another account or
registry). So an `E404` counts as already unpublished only when `npm view
<name> versions --json`, run with the same token and registry, lists the
package without that version, or answers `E404` for the whole package, which
is what the registry answers once a package's last version is unpublished.
A whole-package `E404` counts only when the token could have seen the
package:

- An unscoped package on `https://registry.npmjs.org` (the default
  `registry:`) is public, since npmjs.org keeps private packages only under
  a scope, so `npm whoami` naming a user is enough.
- Any other package, a scoped one or one on another registry, needs the
  token to be the user that published it. The publish records the user
  `npm whoami` names for the publishing token in the run record. Before the
  unpublish, the rollback runs `npm whoami` with its own token and
  `npm access list packages <user> --json`. The `E404` counts only when the
  user is the recorded one and the listing names the package. The listing
  is read first because a registry lists a package to nobody once its last
  version is gone.

A record with no user (an OIDC publish, or a record written before anodizer
kept the user), another user, or a listing that does not name the package
fails the row as unproven, with the reason. A rollback run again after an
earlier pass removed a scoped package's last version is unproven for the
same reason, and `tag rollback --force` deletes its tags.
When that read fails another way, the row fails with `cannot tell an absent
target from one this credential cannot see` and the tags are kept.
See [Release resilience — Recovering a poisoned
tag](@/docs/advanced/release-resilience.md#poisoned-tag-recovery-with-tag-rollback).

## Common gotchas

- **A credential is required for non-dry-run publishes.** Anodizer hard-errors when neither `NPM_TOKEN` nor a GitHub Actions OIDC context is present and `--dry-run` is not active. The error names both paths. It never publishes anonymously.
- **`access: public` required for scoped packages.** Without it, the first publish to a free npm account fails with `403`.
- **`scope:` required in `optional-deps` mode.** The per-platform packages need a scope; anodizer hard-errors when it is unset.
- **72-hour unpublish window.** After that, the version is permanent. The `required: true` default exists to give you a chance to spot a bad release before that window closes.
- **A new version is staged before it is visible.** npm accepts the publish, then scans the version before serving it; `npm view` answers 404 meanwhile, for minutes and sometimes hours. The [verify-release gate](@/docs/advanced/verify-release.md#a-landing-that-could-not-be-confirmed) reports a version still staged when its 12-minute window closes as a warning and the release passes; `verify_release.not_visible: fail` makes it an issue that fails the run. A re-run that reaches `npm publish` again gets `E409 … Cannot publish over previously staged version`. anodizer reads that answer as accepted (`accepted '<name>@<version>' — … is still staging the version an earlier run published`), so the re-run neither retries nor falls back to a token; once the version is visible, the idempotency probe skips it like any published one.

## Conditional publishing

Use `if` to gate publishing on a templated condition:

```yaml
npms:
  - scope: "@anodizer"
    metapackage: demo
    if: "{{ Prerelease != \"\" }}"  # only on prereleases
```

## Full example

```yaml
npms:
  - id: primary
    scope: "@anodizer"
    metapackage: anodizer-demo
    bin: demo
    description: "A fast Rust CLI shipped via npm"
    homepage: "https://example.com/demo"
    license: MIT
    author: "Anodizer Team"
    repository: "https://github.com/anodizer/demo"
    bugs: "https://github.com/anodizer/demo/issues"
    access: public
    tag: latest
    keywords:
      - cli
      - rust
```

## Artifact eligibility

npm has the broadest OS coverage of any anodizer publisher — unlike the
macOS+Linux-only aggregators (Homebrew, nix, krew, AUR), it packages an archive
for every OS npm's `os` field represents: `linux`, `darwin` (genuine macOS
only), `win32` (Windows), `freebsd`, `openbsd`, `netbsd`, `aix`, and `android`.
Each built target's npm `os`/`cpu`/`libc` triple is derived automatically from
its real target triple (see [Quick start](#quick-start-optional-deps) above); a
target npm has no mapping for at all — an unmapped arch, or `darwin-universal`
(npm has no universal-arch selector) — is excluded from npm coverage with a
warning.

Apple **non-macOS** targets (`aarch64-apple-ios`, `*-tvos`, `*-watchos`) are the
one systematic exclusion: npm has no `ios` platform value, and a `darwin`-tagged
package built from a watchOS/tvOS archive would be wrongly selected by `npm
install` on a real macOS host. They never appear in the generated package or its
optional-dependency set.

If the build produces **no** eligible archive at all, the npm publisher fails
with an error ending `nothing to publish`, and no package is emitted. While
npm is `required` (the default), that fails the release. See
[Artifact eligibility](@/docs/publish/selecting-publishers.md#artifact-eligibility) for how
npm's coverage compares to the other install aggregators.
