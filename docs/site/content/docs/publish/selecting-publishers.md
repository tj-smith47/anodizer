+++
title = "Selecting publishers"
description = "Run a tailored subset of publishers with the --publishers allowlist and the unified --skip denylist"
weight = 0
template = "docs.html"
+++

Anodizer runs every configured publisher by default. Two flags narrow that set when
you want a targeted release — `--publishers` (an allowlist) and `--skip` (a denylist).
Both are available on `release`, `publish`, `continue`, and `check config`, and both
accept the same publisher vocabulary, so a selection that works on one command works on
all of them. `continue` resumes a stalled release through the same publish pipeline, so
it validates and honors the selectors identically — a typo there is rejected before any
publisher runs, the same one-way-door guard the other commands carry.

## Allowlist vs denylist

| Flag | Role | Effect when set |
|------|------|-----------------|
| `--publishers <a,b,…>` | allowlist | Only the named publishers run. Every other publisher — including the irreversible publish stages `blob`, `snapcraft-publish`, `docker`, `docker-sign`, and `announce` (the last broadcasts to webhooks/Slack/Twitter/Mastodon/Bluesky) — is deselected. (The `release` stage that creates the GitHub release is the substrate the others depend on and is governed by `--skip=release` only; see the valid-names note below.) |
| `--skip <a,b,…>` | denylist | The named stages **and** publishers are removed; everything else runs. |

Both flags are comma-separated and may be repeated:

```bash
anodizer release --publishers cargo,homebrew
anodizer release --publishers cargo --publishers homebrew   # equivalent
anodizer release --skip npm,dockerhub
```

### Precedence: `--skip` always wins

When a publisher appears in both lists, `--skip` removes it. This makes the denylist a
hard veto you can layer on top of an allowlist:

```bash
# Allow cargo + homebrew, but veto homebrew anyway → only cargo runs.
anodizer release --publishers cargo,homebrew --skip homebrew
```

### Empty means "all configured"

Omitting both flags (or passing empty values) runs every configured publisher — the
default release behavior is unchanged:

```bash
anodizer release           # every configured publisher runs
```

### What a skip entry implies

Two `--skip` entries skip more than their own name. The same table applies to a
workspace's `skip:` list.

| Entry | Also skips |
|---|---|
| `publish` | `announce`, `custom publishers`, `milestone close` |
| `release` | `github-release` |

`custom publishers` are the `publishers:` entries and `milestone close` is the
`milestones[].close` step. A name skipped only through an entry that implies it
says which entry did it:

```text
skipped github-release — implied by --skip=release
skipped announce — implied by --skip=publish
skipped custom publishers — implied by --skip=publish
skipped milestone close — implied by --skip=publish
```

A name the config has nothing for prints no line: `--skip=publish` on a config
with no `announce:` block says nothing about announce, and the same holds for
custom publishers with no `publishers:` entry, the milestone close with no
`milestones:` block, and github-release when no crate has a `release:` block.
A workspace's `skip:` implies the same names and follows the same rule: a
`skip: [publish]` on a config with no `announce:` block says nothing about
announce, and with one the line names the workspace (`skipped announce —
workspace 'core' skips publish`).

## The valid publisher names

`--publishers` and `--skip` accept these publisher names (the canonical token for each
publisher is its own name — anodizer derives the set from the publisher registry, so it
never drifts):

| Publisher name | Also a stage name? |
|----------------|--------------------|
| `cargo` | yes |
| `homebrew` | yes |
| `homebrew-core` | publisher only |
| `scoop` | yes |
| `nix` | yes |
| `aur` | yes |
| `krew` | yes |
| `winget` | yes |
| `chocolatey` | yes |
| `github-release` | the stage token is `release` |
| `npm` | publisher only |
| `dockerhub` | publisher only |
| `uploads` | publisher only |
| `artifactory` | publisher only |
| `cloudsmith` | publisher only |
| `gemfury` | publisher only |
| `iru` | publisher only |
| `pypi` | publisher only |
| `schemastore` | publisher only |
| `mcp` | publisher only |
| `upstream-aur` | publisher only |
| `blob` | the publish stage `blob` (object-store upload) |
| `snapcraft-publish` | the publish stage `snapcraft-publish` (Snap Store upload) |
| `docker` | the publish stage `docker` (image-registry push) |
| `docker-sign` | the publish stage `docker-sign` (cosign signatures to the registry) |
| `announce` | the publish stage `announce` (irreversible external broadcasts — webhooks, Slack, Twitter, Mastodon, Bluesky) |

A name in the **yes** rows resolves the same whether you reach it through `--skip` (which
also accepts stage tokens) or `--publishers`. The **publisher only** names have no stage
of their own, so before this selection mechanism the only way to gate them was per-block
config — now they honor `--skip`/`--publishers` uniformly at dispatch time.

The last five names — `blob`, `snapcraft-publish`, `docker`, `docker-sign`, `announce` —
are publish **stages** outside the publisher dispatch, but each performs an external,
irreversible push (an object store, the Snap Store, an image registry, registry
signatures, or — for `announce` — broadcasts to webhooks/Slack/Twitter/Mastodon/Bluesky).
They are therefore governed by the same selectors: `--publishers cargo` deselects them, and
`--publishers blob` allow-lists a blob-only upload. Like `homebrew`, `announce` depends on
the release substrate (it reads the release URL) yet is itself a leaf, so the allowlist
governs it just like the others. The one exception is the `release` stage that creates the
GitHub/GitLab/Gitea release: it is the substrate every other publisher depends on
(manifests reference its assets; announce needs the release URL), so it is governed by
`--skip=release` only and is never dropped by a `--publishers` allowlist.

### Canonical names

The selection vocabulary uses each publisher's full name (`homebrew`, `chocolatey`). The
short forms (`brew`, `choco`) are rejected
with a loud error so a typo can never silently widen or narrow a release:

```bash
$ anodizer release --skip brew
       Error 1 invalid --skip value: brew. Valid options: …, homebrew, …, chocolatey, …

$ anodizer release --publishers crates
       Error 1 invalid --publishers value: crates. Valid publishers: cargo, …
```

Use `homebrew`, `chocolatey`, and `cargo` (the canonical names from the table above).

## Artifact eligibility

The install-aggregator publishers — Homebrew formulae, Homebrew casks, `nix`,
`krew`, `npm`, and `aur` — each package only the archives whose operating system
they can actually install. anodizer selects those archives for you; you never
list them by hand.

| Aggregator | Accepts | Excludes |
|------------|---------|----------|
| `homebrew`, `homebrew` casks, `nix`, `krew` | genuine macOS targets (`*-apple-darwin`, `darwin-universal`) and the Linux archives each supports | Apple **non-macOS** targets (`aarch64-apple-ios`, `*-tvos`, `*-watchos`) — Homebrew/nix/krew cannot install those, so they never appear in the emitted formula or manifest |
| `npm` | every OS npm's `os` field represents: `linux`, `darwin` (genuine macOS only), `win32`, `freebsd`, `openbsd`, `netbsd`, `aix`, `android` — the broadest coverage of any publisher | Apple **non-macOS** targets (same exclusion as above — npm has no `ios` `os` value) and any target npm has no os/arch mapping for (e.g. `darwin-universal`) |
| `aur` | Linux archives only | everything non-Linux |

An `aarch64-apple-ios` build in your target list is fine — it still builds and
uploads as a release asset. It is simply **not** folded into a Homebrew cask or
an npm package, because those installers would target the wrong OS.

### No eligible archive

If a configured install aggregator finds **no** archive it can install, it
fails with an error naming the crate and its filters, and emits no empty or
wrong-OS artifact. The [pre-publish validation](@/docs/publish/validation.md) renders the
aur, homebrew, nix, krew, scoop, winget and chocolatey outputs after the build,
so for those the error stops the release before any publisher runs. npm fails
at its own publish step, which fails the release while npm is `required` (the
default):

```bash
$ anodizer release
...
       Error aur: no linux archives matched filters for 'myapp' — PKGBUILD would have placeholder URL and empty sha256. Check your archive configuration and aur filters (ids=<none>, amd64_variant=<default v1>, arm_variant=7 [hardcoded]). At least one linux Archive artifact must match.
```

A top-level `homebrew_casks` entry is the one exception: when the run built no
macOS artifact at all, the cask is skipped with
`skipped cask '<name>' — no macOS artifact in scope (not applicable)`. When
other macOS artifacts exist but the entry's `ids:` match none of them, it
fails like the others.

This closes a failure-hiding gap where a misconfigured build (say, an `aur`
block with only macOS targets configured) would otherwise ship an installable
file that installs nothing or points at the wrong platform. Fix the target list
or remove the publisher, then re-run. (On a sharded determinism build the check
is per-shard — see [Artifact validation](@/docs/publish/validation.md) and
[Determinism](@/docs/advanced/determinism.md#emission-validate-on-sharded-builds).)

## Worked examples

### Single channel from a finished build

`anodizer publish` reuses artifacts already in `dist/` and runs only the publish
pipeline. Pair it with `--publishers` to release one channel without re-running the rest:

```bash
$ anodizer publish --publishers npm
     • published 'myapp@1.2.3' to https://registry.npmjs.org (tag=latest)
     • skipped cargo — not in --publishers allowlist
     • skipped homebrew — not in --publishers allowlist
     …
```

`anodizer publish` and `anodizer continue` refuse a dist that
`anodizer check determinism --preserve-dist <dir>` wrote while a package in it
has not been signed or stripped by `anodizer release --publish-only`: the
determinism build signs each deb, rpm and apk with a throwaway key, or leaves
it unsigned when its key is one only the publish machine holds, and neither
command signs a package.
`anodizer release --publish-only` is the command that signs each one with the
release key, or takes its signature out under `--skip=sign`; once it has run
over the dist, both commands publish from it. A `--dry-run` of either prints
the refusal as a warning. On a machine where the signing key's variable is
unset, a package preserved unsigned is published unsigned with no refusal,
which is what `anodizer release --publish-only` does with it there.

The two commands tell such a dist by a field the determinism check writes
into its `context.json` (`determinism_build`). A dist from
`anodizer release --prepare` carries no such field: its packages were signed
with your own key, or left unsigned, when they were built, so both commands
publish it and need no signing key. A dist preserved by an anodizer that
did not yet write the field carries none either, so `anodizer publish` does
not refuse it; `anodizer release --publish-only` is the command for a
preserved dist.

### Exclude one publisher from a full release

```bash
$ anodizer release --skip npm
     • skipped npm — excluded via --skip
     …    # every other configured publisher runs
```

### Tailor a release to two publishers

```bash
$ anodizer release --publishers cargo,homebrew
     • published crate 'myapp'
     • Homebrew tap acme/homebrew-tap updated for 'myapp'
     • skipped npm — not in --publishers allowlist
     • skipped dockerhub — not in --publishers allowlist
     …
```

### Two deselect outputs: the dispatch line and the summary line

A deselected publisher is never silent. anodizer emits the deselect line at
two points in the run — **in-flight** (as the publish pipeline reaches the
publisher) and again in the **publish summary** — with the **same**
distinguished wording at both. The two outputs differ only in *phase* and carry the
same text: both come from the one `deselected_reason` source, so they always name
the same cause.

| Wording (both phases) | When it applies |
|---|---|
| `skipped <name> — excluded via --skip` | The publisher was named in the `--skip` denylist. |
| `skipped <name> — implied by --skip=<entry>` | The `--skip` denylist named an entry that implies the publisher (see [What a skip entry implies](#what-a-skip-entry-implies)). |
| `skipped <name> — not in --publishers allowlist` | A non-empty `--publishers` allowlist was given and this publisher was not in it. |

The line is **distinguished**: it names the exact cause so you can confirm a
publisher was turned off the way you intended. When both selectors apply to one
publisher, `--skip` wins and the line reports the denylist cause.

The five publish **stages** (`blob`, `snapcraft-publish`, `docker`,
`docker-sign`, `announce`) run outside the dispatch loop, so a deselected one
emits a single line at its stage — `skipped blob — not in --publishers
allowlist` / `skipped docker — excluded via --skip` — and no
in-flight-plus-summary pair. The wording is identical, so you still see exactly
which selector turned it off.

```bash
$ anodizer release --skip npm
     • skipped npm — excluded via --skip   # in-flight
     …    # every other configured publisher runs
     • skipped npm — excluded via --skip   # summary (same wording)
```

```bash
$ anodizer release --publishers cargo
     • published crate 'myapp'
     • skipped npm — not in --publishers allowlist   # in-flight
     …
     • skipped npm — not in --publishers allowlist   # summary (same wording)
```

## Validating a selection ahead of release

`check config --publishers <names>` validates the selection against the **configured**
publishers without running anything. Naming a publisher you forgot to configure is an
error, so you catch a selection mistake before tag time:

```bash
$ anodizer check config --publishers cargo
   • validating configuration
   • Config is valid.

$ anodizer check config --publishers npm
       Error publisher 'npm' named in --publishers is not configured (no npm publish block)
```

The same loud error guards a typo here as on `release`/`publish`:

```bash
$ anodizer check config --publishers crates
       Error 1 invalid --publishers value: crates. Valid publishers: cargo, …
```

## Typo safety

Several publishers push to one-way-door registries (crates.io, Cloudsmith, Chocolatey,
winget, AUR). A misread selection must never quietly publish nothing or everything, so
anodizer rejects any unknown token with a nonzero exit before dispatch begins:

```bash
$ anodizer release --publishers homebrwe   # typo
       Error 1 invalid --publishers value: homebrwe. Valid publishers: cargo, …
$ echo $?
1
```

Because the error fires before the publish pipeline runs, a typo can never reach a
registry — you fix the name and re-run.

## See also

- [`required:`](@/docs/publish/_index.md) — control which publisher failures fail the release.
- [NPM](@/docs/publish/npm.md) — npm provenance requires a GitHub-hosted runner, so CI moves npm
  onto a separate github-hosted job while the rest of the release runs elsewhere.
