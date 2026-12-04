+++
title = "Release Resilience"
description = "Three-group publisher dispatch, the Submitter gate, and convergent recovery via re-run"
weight = 6
template = "docs.html"
+++

Releases fan out to many publishers (GitHub Releases, crates.io, npm, PyPI,
Homebrew taps, Docker Hub, Cloudsmith, Artifactory, Gem Fury, Scoop, Nix,
Krew, SchemaStore, MCP, AUR, Snapcraft, Chocolatey, Winget, blob storage).
Each has a different cost of failure. A botched Docker Hub description sync is
a no-op for end users; a botched `cargo publish` burns a version slot forever.
Anodizer's release pipeline is shaped around that asymmetry.

This guide covers:

- The three-line recovery model — what to type when a release fails.
- The three publisher groups (Assets / Manager / Submitter) and why dispatch order matters.
- The Submitter gate that prevents irreversible publishers from firing after a required failure.
- `reconcile()` — the primitive that makes a re-run converge without publishing twice.
- `release.on_failure: hold` — what a failed run leaves behind, and why there is no automatic rollback.
- `--fail-fast` and how it differs from the default collect-then-decide behavior.
- `anodizer tag rollback` — deliberate withdrawal of a release, including its publisher-unwind step.
- `--summary-json=<path>` for capturing the audit trail.

## The recovery model

Start here. Three lines cover every failed release; everything below this
section explains why each one is safe.

| Situation | What you type | Why it works |
|---|---|---|
| A release failed partway | the **identical** `anodizer release` command — same tag, same flags | publishers that already published this exact version `reconcile()` to `Complete` and skip themselves; the failed ones retry |
| This version should not exist at all | `anodizer tag rollback` | deletes the anodizer-managed tags, reverts the bump commit, and unwinds every publisher recorded `Succeeded`, plus every one that failed after publishing part of its work |
| A publisher reports `Diverged` | bump the version, then release again | the version is already published upstream with *different* bytes, and that registry slot is immutable — no re-run and no rollback can overwrite it |

> **Re-running is for a failed PUBLISHER; `anodizer continue` is for a failed
> STAGE.** A re-run reconciles each publisher against its upstream and
> self-skips what is already published. `continue` resumes a pipeline that stalled
> before publishing — it skips the stages that already completed; it does
> not look at which publishers already published. See
> [`publish` vs `continue`](@/docs/general/release-workflow.md#publish-vs-continue).

A worked convergence, with homebrew marked `required: true` so the failure
closes the Submitter gate before cargo can fire:

```text
$ anodizer release
     • created GitHub Release 'v0.2.1' (id=178342119) on acme/widget
     • published release 'v0.2.1' (draft → live)
     • skipping cargo — gated by an earlier required failure (one-way-door protection)
     • wrote run-report to ./dist/run-v0.2.1/report.json
       Error 1 required publisher failed: homebrew. The release pipeline ran to completion, so rollback / announce-gating / summary all observed final state; this non-zero exit ensures CI and shell callers see the failure. Inspect ./dist/run-<id>/report.json for details; re-run the same release command to converge, or `anodizer tag rollback` to withdraw the release deliberately.

# fix the branch-protection rule, then run the EXACT SAME command:
$ anodizer release
     • release 'v0.2.1' already live (id=178342119, mode=keep-existing)
     • Homebrew tap acme/homebrew-tap updated for 'widget'
     • published crate 'widget-core'
```

Dispatch order is what makes the second run correct: the reversible groups go
first, so a Manager failure gates the one-way doors *before* they fire (see
[Publisher groups](#publisher-groups)).

There is no `--rollback` flag, no automatic in-process rollback, and no
intermediate "unwind the reversible publishers, then cut a fresh tag" step.
`anodizer tag --push` never has to run just to get a clean slate — the failed
tag stays exactly where it is, and the SAME tag's release converges on re-run.

> **The one state a re-run cannot fix is `Diverged`.** The version is burned
> upstream with content that does not match what you are about to ship, so a
> re-run would be silently skipped by the registry. Bump the version. See
> [Convergent re-run](#convergent-re-run) for the full state table and
> [`tag rollback`](#poisoned-tag-recovery-with-tag-rollback) for the flag
> matrix and the published-state guard.

## Release-stage retry flags

Two flags on the `release:` block make individual release-stage runs idempotent
without requiring a full rollback:

- `release.replace_existing_draft` — DELETE-and-recreate a draft release with the same name
- `release.replace_existing_artifacts` — DELETE-and-re-upload an asset that conflicts with new bytes

Both are safe to set permanently; they are no-ops when there is no existing draft or conflicting asset.
See [Recovery flags](@/docs/advanced/recovery-flags.md) for the full mechanism, the equivalent flags on every other
publisher, and operational guidance.

Independently of both flags, a re-run that would upload byte-identical assets is a no-op on every
forge (GitHub, GitLab, Gitea) — the flags only govern *differing* bytes and stale drafts.

Two more behaviours keep a single run from failing on a forge's transient
state:

- **Rate limits.** Every retry ladder, the publishers and the announce
  clients alike, honours a `429` that carries `Retry-After` or
  `RateLimit-Reset`: the next attempt waits the time the server asked for in
  place of the backoff step, and the retry line prints that wait. PyPI,
  GemFury and Chocolatey uploads, GitLab release links and the GitLab server
  version probe are included. A wait the run's retry deadline (`retry.max_elapsed`,
  15 minutes by default) cannot hold ends the retries at once. See
  [Retry](@/docs/general/retry.md).
- **Asset reappearance.** A replaced GitHub release asset can come back for a
  moment after its delete, because GitHub's delete is eventually consistent.
  The next upload attempt deletes it again and re-uploads; when the attempts
  run out the error says `asset reappeared after its delete and re-upload`.
  A delete GitHub refuses fails the upload at once, so the release never
  keeps another release's bytes under the tag. See
  [Recovery flags](@/docs/advanced/recovery-flags.md#release-replace-existing-artifacts).

```yaml
retry:
  max_elapsed: "30m"   # room for a forge that asks for a long 429 wait
```

## Fixed time limits

A command that talks to a remote can wait on an answer that never comes, so
each call below runs under a fixed limit. A call past its limit is ended with
every process it started and fails with an error naming the call.
`anodizer release` is also bounded by its own `--timeout`; `anodizer tag`,
`tag rollback`, `promote`, `preflight` and `check determinism` take no
`--timeout`, so for them the fixed limit is the only bound.

| Limit | Value | Bounds |
|---|---|---|
| `GH_API_TIMEOUT` | 5m | each `gh api` call (one request, or one per page under `--paginate`) |
| `GH_PR_CREATE_TIMEOUT` | 2m | each `gh pr create` that opens a publisher's pull request |
| `GIT_PUSH_TIMEOUT` | 10m | a `git push`: a tag, a release branch, a remote tag delete |
| `GIT_FORCE_PUSH_TIMEOUT` | 10m | the `git push --force-with-lease` that updates an open pull request's branch |
| `GIT_REVERT_PUSH_TIMEOUT` | 10m | the `git push` of a rollback's revert commit |
| `GIT_REMOTE_READ_TIMEOUT` | 5m | a git `fetch`, `pull`, `clone` or `ls-remote` |
| `GIT_REHEARSAL_READ_TIMEOUT` | 30s | the remote's `ls-remote --tags` listing on a dry run, snapshot or nightly, after which the clone's own tags are read |
| `GIT_CLONE_TIMEOUT` | 5m | the `git clone` of a publisher's index repository (a tap, AUR, winget-pkgs, krew-index) |
| `GIT_FETCH_UPSTREAM_TIMEOUT` | 5m | the `git fetch upstream` that syncs a fork |
| `SSH_PROBE_TIMEOUT` | 25s | the `ssh -T` probe of a publisher's SSH key |
| `SSH_CONFIG_READ_TIMEOUT` | 5s | the `ssh -G` read that resolves an ssh config `Host` alias in a remote URL; past it the alias names no release remote and `origin` stands in with its warning |
| `CARGO_UPDATE_TIMEOUT` | 10m | `cargo update --workspace` after a version bump |
| `CARGO_METADATA_TIMEOUT` | 2m | `cargo metadata --no-deps --offline`, the read of the Cargo workspace a crate belongs to |
| `CARGO_PACKAGE_TIMEOUT` | 10m | `cargo package` in `check determinism` and the cargo reconcile |
| `PREFETCH_ATTEMPT_TIMEOUT` | 30m | each `cargo fetch` attempt of `check determinism` |
| `CARGO_YANK_TIMEOUT` | 5m | each `cargo yank` of a rollback |
| `NPM_REGISTRY_TIMEOUT` | 5m | each `npm view`, `whoami`, `access`, `unpublish` and `dist-tag` call |
| `COSIGN_PUBLIC_KEY_TIMEOUT` | 5m | `cosign public-key`, which reads a `kms://` or `hashivault://` key over the network |
| `VERIFY_TIMEOUT` | 5m | each command a sign entry's `verify:` block runs |
| `IMAGETOOLS_INSPECT_TIMEOUT` | 5m | the `docker buildx imagetools inspect` of a base image |
| `PODMAN_PUSH_TIMEOUT` | 10m | each `podman push <tag>` |
| `DOCKER_MANIFEST_CREATE_TIMEOUT` | 5m | each `docker manifest create` |
| `DOCKER_MANIFEST_PUSH_TIMEOUT` | 10m | each `docker manifest push` |
| `SNAPCRAFT_UPLOAD_TIMEOUT` | 10m | each `snapcraft upload` and `snapcraft release` attempt |
| `SNAPCRAFT_PROBE_TIMEOUT` | 2m | each `snapcraft list-revisions` and `snapcraft whoami` probe |
| `ANNOUNCE_HTTP_TIMEOUT` | 10s | the email announcer's `sendmail -t` or `msmtp -t` |

These limits have no config key. Each is many times what the call takes
against a registry that answers, so one that runs out is a remote that
stopped answering, and a longer limit would only make the run wait longer
before it fails. A limit that a large project can outgrow has a key:
`preflight.cargo_dry_run_timeout` (default 15m) bounds the `cargo publish
--dry-run` simulation, which compiles every crate it packs. A simulation past
its limit is ended with every process it started; the preflight warns that it
did not finish, names the key that raises the limit, and relies on the
partial-publish index check alone.

```yaml
preflight:
  cargo_dry_run_timeout: 40m   # a workspace whose dry-run compile takes longer
```

## Publisher groups

Every publisher is classified into exactly one group, based on how recoverable
a failure is:

| Group | Property | Examples |
|---|---|---|
| Assets | Writes uploadable bytes to systems anodizer controls end-to-end. Reversible via API delete. | github-release, dockerhub, artifactory, uploads, cloudsmith, blob |
| Manager | Writes to package-manager state. Server-side deletable, but consumer machines may already have pulled the artifact. | homebrew, scoop, nix, aur, krew, mcp, schemastore, gemfury, iru |
| Submitter | Writes to a third-party submission queue, an immutable registry slot, or a channel position that cannot be reclaimed. | cargo, npm, pypi, homebrew-core, chocolatey, winget, snapcraft, upstream-aur |

Within `PublishStage`, dispatch order is Assets, then Manager, then Submitter.
Order inside a group matches the existing (per-publisher) dispatch order.
Snapcraft stays in its own stage running after `PublishStage`; it is Submitter
group and has no rollback, so the existing stage boundary is fine.

Blob runs as its own stage BEFORE `PublishStage` (and `SnapcraftPublishStage`)
so that a required-blob upload failure is recorded in the publish report before
the Submitter gate evaluates — gating the one-way-door publishers
(cargo / chocolatey / winget) as well as Snapcraft via the same gate logic.
Ordered after `PublishStage`, a blob failure could only ever gate the
still-later Snapcraft stage while cargo / chocolatey / winget had already fired
irreversibly. Blob needs only the built dist, so running it ahead of the doors
is safe.

## Per-publisher classification

The "Rollback action" column below is invoked only by `anodizer tag rollback`;
nothing invokes it automatically. A release run that fails leaves published state exactly
where it stopped; withdrawing it is always an explicit operator command (see
[Recovering a poisoned tag with `tag rollback`](#poisoned-tag-recovery-with-tag-rollback)).

| Publisher | Group | required (default) | Rollback action | Token scope |
|---|---|---|---|---|
| github-release | Assets | **true** | delete the release and its uploaded assets (tag refs untouched — `tag rollback` owns them) | `GITHUB_TOKEN contents:write` |
| dockerhub | Assets | false | PATCH the repo description back to the pre-publish snapshot (a repository deleted since counts as restored when a GET with the same token answers 404 and the repository was public, as the rollback token reads it before the PATCH or else as the release recorded it, otherwise absence unproven; no snapshot is left in place by design) | `DOCKER_PASSWORD description snapshot+restore` |
| artifactory | Assets | false | parallel HTTP DELETE per uploaded URL (404/410 already absent only for an anonymous upload deleted anonymously, or for a basic-auth upload when the DELETE authenticates as the user the upload recorded and sends its custom headers and client certificate; an upload authenticated by a header or a certificate alone records no user, so its 404 is absence unproven, as is any other mismatch) | `ARTIFACTORY_TOKEN delete` |
| uploads | Assets | false | HTTP DELETE per recorded upload URL (404/410 already absent only for an anonymous upload deleted anonymously, or for a basic-auth upload when the DELETE authenticates as the user the upload recorded and sends its custom headers and client certificate; an upload authenticated by a header or a certificate alone records no user, so its 404 is absence unproven, as is any other mismatch), with credentials only when the upload sent them | `UPLOAD_<NAME>_SECRET delete` |
| cloudsmith | Assets | false | DELETE `/packages/<org>/<repo>/<slug>/` (404/410 already absent when the repository's package list, read with the same key, does not list the file and the key authenticates as the user the upload recorded, otherwise absence unproven); with no API key the row fails with a manual checklist, and a target with no slug is left in place by design | `CLOUDSMITH_TOKEN package_delete` (the publish token, then `CLOUDSMITH_API_KEY`) |
| blob (s3/gcs/azure) | Assets (own stage) | false | delete each object actually written; an object the release overwrote is left in place by design | provider creds (`AWS_*` / `GOOGLE_APPLICATION_CREDENTIALS` / `AZURE_STORAGE_*`); no single env gate |
| homebrew (tap + casks) | Manager | false | re-clone, `git revert HEAD --no-edit`, push | `GITHUB_TOKEN contents:write` |
| scoop (bucket) | Manager | false | re-clone, `git revert HEAD --no-edit`, push | `GITHUB_TOKEN contents:write` |
| nix (overlay repo) | Manager | false | re-clone, `git revert HEAD --no-edit`, push | `GITHUB_TOKEN contents:write` |
| aur (your own AUR repos) | Manager | false | re-clone, `git revert HEAD --no-edit`, push | `AUR_SSH_KEY write` |
| krew | Manager | false | PrDirect: close the PR anodizer opened (a merged PR is left in place by design). BotWebhook: no-op (the krew-release-bot server owns the krew-index PR) | `GITHUB_TOKEN pull_request:write` (PrDirect) |
| mcp | Manager | false | PATCH each version's registry status to `deleted`; a 404 is already absent when the registry's public read of the version answers 404 or lists it as `deleted`, `501` leaves it in place by design, any other refusal fails the row | `MCP_GITHUB_TOKEN status-mutation` |
| schemastore | Manager | false | close the SchemaStore PR anodizer opened (a merged PR is left in place by design) | `GITHUB_TOKEN pull_request:write` |
| gemfury | Manager | **true** | DELETE each pushed package version (404 already absent) | `FURY_API_TOKEN delete` |
| iru | Manager | **true** | DELETE each Custom App the run created (a 404 is already absent when the same token lists the library without it); PATCH each one it updated back to the file it held before | `IRU_API_TOKEN delete` |
| cargo | Submitter | **true** | `cargo yank` per crate this run published (the version slot stays reserved) | `CARGO_REGISTRY_TOKEN yank` |
| npm | Submitter | **true** | `npm unpublish` per published target (an `E404` for the whole package from `npm view` with the same token and registry is already absent when the token could have seen the package, read as the proof table below says); past npm's unpublish window (`E405`) the version is left in place by design, with the `npm deprecate` command to run | `NPM_TOKEN unpublish` |
| pypi | Submitter | **true** | none — a PyPI filename can never be re-uploaded, so the unwind names each uploaded file and leaves it in place by design | n/a |
| homebrew-core | Submitter | false | close the bump PR (a merged PR is left in place by design); write the earlier formula back over a direct-commit bump, unless the formula changed since | `GITHUB_TOKEN pull_request:write` |
| chocolatey | Submitter | false | none — each package is named with its gallery URL and left in place by design (no programmatic withdraw endpoint) | n/a |
| winget | Submitter | false | close the open manifest PR; a merged PR is left in place by design | `WINGET_PKGS_TOKEN` / `GITHUB_TOKEN pull_request:write` |
| upstream-aur (force-push) | Submitter | false | none — each recorded force-push is left in place by design | n/a |
| snapcraft | Submitter (own stage) | derived from config | none — the Snap Store keeps every uploaded revision, so a recorded upload is left in place by design | n/a |

Custom `publishers:` entries are not in this table: they run after the
pipeline stages, outside group dispatch, so they carry no group, no
`required` gate, and no unwind. In a repository whose crates tag
separately, each one runs once in every crate's pass, over that crate's
artifacts.

`required: true` means the release pipeline treats this publisher's failure as
fatal for downstream gating. The defaults reflect operator intent — the
registries a consumer installs from must succeed for a release to mean
anything; everything else is opportunistic:

| Default `required: true` | Default `required: false` |
|---|---|
| github-release, cargo, npm, pypi, gemfury, iru | every other publisher |

Override per-publisher in your config:

```yaml
crates:
  - name: myapp
    publish:
      homebrew_cask:
        required: true     # block submitter dispatch + announce on tap failure
```

## The Submitter gate

Before dispatching each Manager- and Submitter-group publisher, anodizer
re-inspects the in-progress `PublishReport`:

- Once any `required: true` publisher has failed, every remaining Manager and
  Submitter publisher is skipped and recorded as `skipped-submitter-gated`.
  Re-checking per publisher, each time one is about to run, makes the
  intra-group ordering safe — each remaining one-way door consults live state.
- While every `required: true` publisher has succeeded, dispatch proceeds
  normally even though `required: false` publishers have failed.

Each gated publisher prints one line:

```text
     • skipping cargo — gated by an earlier required failure (one-way-door protection)
```

The gate is on by default. Operator opt-out:

```bash
anodizer release --no-gate-submitter
```

Use this only when you have manually verified the failed publisher is not
required for the release. The default keeps you from burning a crates.io
version slot because a homebrew tap push happened to hit a branch-protection
glitch.

## Convergent re-run

`reconcile()` is a cheap, read-only answer to "am I already done for this
exact version?" that the publish dispatch loop consults before calling a
publisher's `run()`.

| | Publishers | How a re-run stays safe |
|---|---|---|
| Implement `reconcile()` | cargo, npm, pypi, homebrew, homebrew-core, scoop, nix, krew, winget, chocolatey | a probe of the upstream registry / open PR returns `Complete`, and `run()` is skipped entirely |
| Inherit the default `Absent` | everything else | `run()` dispatches and is idempotent on its own terms — github-release PATCHes the release it already created, artifactory and blob skip a byte-identical object already at the path, cloudsmith skips a file whose md5 already matches |

A `Complete` verdict prints one line and the publisher never runs:

```text
$ anodizer release
     • skipping cargo — already published for this version (3 planned crates already on crates.io with verified content)
```

`reconcile()` returns one of four states, and the dispatch loop reacts
differently to each:

| State | Meaning | Dispatch effect |
|---|---|---|
| `Absent` | Not present upstream yet. | `run()` publishes as normal. |
| `Complete` | This exact version is already published/submitted upstream. | `run()` is skipped; recorded `skipped-already-published`. |
| `Diverged` | The version exists upstream but with **different** local bytes. | Recorded `Failed`; dispatch continues unless `--fail-fast`. A `required: true` publisher's divergence closes the Submitter gate and fails the run at the end-of-pipeline exit-code gate; `required: false` is a tolerated, gate-neutral failure. Either way, this publisher cannot be re-published as-is. |
| `Unknown` | The probe could not determine state (network error, unparseable response). | Never blocks — `run()` proceeds and the registry's own conflict handling is the backstop. An unknown state leads to publishing; it never silently skips. |

`Diverged` is the one state a re-run cannot fix by itself: the version is
burned upstream with content that does not match what you are trying to ship.
**Bump the version and release again.** How it is reported depends only on
`required`; dispatch keeps going either way (unless `--fail-fast`), and a
required divergence closes the Submitter gate and makes the final exit
nonzero:

| `required` | Register | Message |
|---|---|---|
| `true` | Error | `cargo: this version is already published upstream with DIFFERENT content — bump the version and re-release. <detail>` |
| `false` | Warning | `npm: version already published with different content — cannot republish (optional publisher, continuing): <detail>` |

The publisher that owns the content check reports the divergence with its own
byte-level detail:

```bash
$ anodizer release
       Error publish: 'anodizer-core-0.2.1' is ALREADY published on crates.io with DIFFERENT content (index cksum ab12…, local .crate cksum cd34…). Re-publishing would be SILENTLY SKIPPED by cargo, so the changed code would never ship under this version. Differing entries: src/lib.rs. Bump the version (crates.io versions are immutable) and re-run.
```

## `on_error` hooks

Shell hooks that fire once per FAILED publisher, immediately — there is no
automatic rollback step to wait for:

```yaml
crates:
  - name: myapp
    publish:
      on_error:
        - cmd: 'anodizer notify --raw "anodizer: $ANODIZER_PUBLISHER failed @ $ANODIZER_VERSION: $ANODIZER_ERROR"'
```

`--raw` sends the message literally, skipping Tera rendering — recommended
here because `$ANODIZER_ERROR` is untrusted (see the security note below).

The failure context is available on two channels — environment variables on
the hook process, and template variables rendered into `cmd`:

| Env var | Template variable | Value |
|---|---|---|
| `ANODIZER_PUBLISHER` | `{{ .Publisher }}` | Publisher name (e.g. `homebrew`) |
| `ANODIZER_ERROR` | `{{ .Error }}` | Error message string |
| `ANODIZER_VERSION` | `{{ .Version }}` | Release version (e.g. `0.8.0`) |
| `ANODIZER_TAG` | `{{ .Tag }}` | Release tag (e.g. `v0.8.0`) |
| `ANODIZER_GROUP` | `{{ .Group }}` | Publisher group: `Assets`, `Manager`, or `Submitter` |
| `ANODIZER_REQUIRED` | `{{ .Required }}` | `true` / `false` |
| `ANODIZER_ROLLED_BACK` | `{{ .RolledBack }}` | Always `false` — a release run never withdraws anything on its own; withdrawal is `anodizer tag rollback` |
| `ANODIZER_RUN_REPORT` | `{{ .RunReport }}` | Path of this run's already-written `./dist/run-<id>/report.json` (per-publisher outcomes); empty in snapshot/dry-run or when the report could not be persisted |

In workspace per-crate mode both channels carry the per-crate-scoped
`Version` / `Tag` of the crate being published.

**Security — prefer the env vars for untrusted values.** The rendered `cmd`
string is parsed by `sh -c`, and `{{ .Error }}` carries remote-controlled
text (HTTP error bodies, registry responses, git stderr). Interpolating it
into `cmd` lets crafted error content break your quoting and execute as
shell code:

```yaml,fragment
# UNSAFE: a single quote in the error body breaks out of the quoting,
# and the `{{ .Error }}` template form splices the untrusted text into
# the `sh -c` cmd string, which opens a shell-injection hole.
- cmd: "anodizer notify 'failed: {{ .Error }}'"

# SAFE: the shell expands $ANODIZER_ERROR at run time; the value is
# never parsed as shell code, and --raw avoids re-rendering text that
# is already final.
- cmd: 'anodizer notify --raw "failed: $ANODIZER_ERROR"'
```

On a Windows host without `sh`, hooks run through `cmd.exe`, which does not
expand `$ANODIZER_ERROR` and expands `%ANODIZER_ERROR%` before it parses the
line, so `%ANODIZER_ERROR%` is as unsafe as `{{ .Error }}`. Read the variable
inside PowerShell instead:

```yaml,fragment
- cmd: >-
    powershell -NoProfile -Command "anodizer notify --raw -- ('failed: ' + ($env:ANODIZER_ERROR -replace ('(\\*)' + [char]34), ('$1$1\' + [char]34) -replace '(\\+)$', '$1$1'))"
```

Windows PowerShell 5.1 hands a native program its argument without escaping
the quotes in it, so an error text such as `x" --allow-secrets --skip "y`
would arrive as several arguments, `--allow-secrets` among them. The two
`-replace` steps escape each `"` and the backslashes before it, and the
backslashes at the end of the text, the way a Windows program reads its
command line, so the whole text arrives as one argument; `--` ends option
parsing, so no part of it is read as a flag.

Template interpolation remains fine for values anodizer controls
(`{{ .Publisher }}`, `{{ .Version }}`, `{{ .Tag }}`, ...).

Two reasons to keep using the env form (`$ANODIZER_ERROR`) plus `--raw`
for untrusted text — neither is covered by outbound redaction:

1. **Shell-injection.** The `{{ .Error }}` template form is spliced into
   the `sh -c` cmd string before the shell parses it, so a crafted error
   body can break your quoting and execute. The `$ANODIZER_ERROR` env form
   is expanded by the shell at run time and is never parsed as code.
2. **Double-rendering.** `--raw` skips Tera, so already-final error text
   is not re-rendered.

Secret *values* in the body are a separate concern, and anodizer already
handles them: the outbound notification body is redacted by default
(see [Notification secret redaction](#notification-secret-redaction)), so a
secret can no longer leak into the message even without `--raw`. Prefer the
env form plus `--raw` anyway, for the two reasons above.

Hook failures are logged as warnings and never change the release outcome.
For ad-hoc notifications (outside a release), use `anodizer notify`.

## `on_rollback` hooks

`on_rollback` fires from `anodizer tag rollback`'s publisher-unwind step only.
`anodizer release` does not touch published state on failure, so it never
fires there. When an operator runs `tag rollback` to withdraw a release,
it can revert a publisher that **succeeded and never errored** — a pushed
Homebrew tap, an opened PR — because the operator withdrew the whole run,
though that publisher itself did not fail. That reverted-but-not-failed publisher
has no `on_error` hook. `on_rollback` is its notification hook: it fires
once per publisher the unwind reverted, including the succeeded-then-reverted
case, and including a revert that itself failed (`{{ .RollbackFailed }}` is
then `true` — the orphaned-artifact escalation signal) or a publisher whose
work no rollback can remove (`{{ .RollbackStatus }}` is then
`left-in-place-by-design`, and `{{ .RollbackFailed }}` stays `false`).

> **`{{ .Reason }}` always renders empty.** The unwind replays a report a
> *prior* process persisted, so the trigger cause is not in scope for it —
> the variable exists for template compatibility and there is no flag that
> supplies one. Alert on `{{ .Publisher }}`, `{{ .Tag }}` and
> `{{ .RollbackFailed }}` instead.

```yaml
crates:
  - name: myapp
    publish:
      on_rollback:
        # renders: "reverted homebrew @ v0.2.1 (reason: )" — the reason is empty
        - cmd: 'anodizer notify "reverted {{ .Publisher }} @ {{ .Tag }} (reason: {{ .Reason }})"'
        # what to write instead:
        - cmd: 'anodizer notify --raw "reverted $ANODIZER_PUBLISHER @ $ANODIZER_TAG (rollback_failed=$ANODIZER_ROLLBACK_FAILED)"'
```

`on_rollback` is independent of `on_error`: a publisher that both failed
during the original `release` run and is later rolled back by `tag rollback`
fires **both** hooks, at different times — they answer different questions.

| Env var | Template variable | Value |
|---|---|---|
| `ANODIZER_PUBLISHER` | `{{ .Publisher }}` | Publisher name (e.g. `homebrew`) |
| `ANODIZER_VERSION` | `{{ .Version }}` | Release version (e.g. `0.8.0`) |
| `ANODIZER_TAG` | `{{ .Tag }}` | Release tag (e.g. `v0.8.0`) |
| `ANODIZER_GROUP` | `{{ .Group }}` | Publisher group: `Assets`, `Manager`, or `Submitter` |
| `ANODIZER_REQUIRED` | `{{ .Required }}` | `true` / `false` |
| `ANODIZER_ROLLBACK_FAILED` | `{{ .RollbackFailed }}` | `true` when the revert itself failed or could not be attempted (live artifact needing manual cleanup); `false` otherwise |
| `ANODIZER_ROLLBACK_STATUS` | `{{ .RollbackStatus }}` | The row's status: `rolled-back`, `rollback-failed`, or `left-in-place-by-design` (work no rollback can remove, such as a version a registry never deletes) |
| `ANODIZER_ERROR` | `{{ .Error }}` | This publisher's own revert failure message, or the targets left in place by design; empty on a clean revert |
| `ANODIZER_ROLLBACK_REASON` | `{{ .Reason }}` | Always empty here — the unwind replays state a prior process persisted, so the trigger cause is not available to it |

The same security note applies: `{{ .Error }}` carries untrusted git/API text —
read it from `$ANODIZER_ERROR` with `--raw`; do not interpolate it into
`cmd`. Hook failures are logged as warnings and never change the rollback
outcome or abort the remaining unwinds. In workspace per-crate mode both
channels carry the per-crate-scoped `Version` / `Tag`.

### Rollback scope preflight

Each publisher declares a `rollback_scope_needed` label (the "Token scope"
column of the [per-publisher table](#per-publisher-classification)) — the
credential `anodizer tag rollback` will need if this release is ever
withdrawn. Preflight reports missing scope as:

- A warning under default settings.
- A blocker under `--strict`.

The question is asked of the run as configured, so nothing is reported
for:

- a publisher with `retain_on_rollback: true` (its work is never unwound);
- a publisher every one of whose entries is `skip: true` or gated off;
- a credential the publish itself resolves per entry (`artifactory`,
  `uploads`: the `<PREFIX>_<NAME>_{USERNAME,SECRET}` pair; `cloudsmith`:
  the entry's publish token);
- a credential issued from the Actions OIDC context: `cargo` under
  `auth: oidc`, `npm` under `auth: auto` or `oidc` with the context present
  (an `npm unpublish` needs a stored token, which such a run has chosen not
  to hold), and `mcp` under `auth.type: github-oidc`.

## `--fail-fast` vs. default

| Mode | Behavior |
|---|---|
| Default | `PublishStage` keeps dispatching publishers after a failure. The Submitter gate re-reads the collected report before each remaining Manager / Submitter publisher and skips it once a required publisher has failed. |
| `--fail-fast` | First publisher failure aborts the stage. Nothing reaches the Submitter gate. Nothing auto-unwinds what already published — re-run to converge, or `anodizer tag rollback` to withdraw. |

Default mode is the right choice for most releases: it maximizes the chance of
ending up with a consistent set of Assets even if one Manager publisher
hiccups. Use `--fail-fast` only when you want loud diagnostics and have a
human ready to retry.

## `release.on_failure`

When a `release` / `release --publish-only` / `release --merge` run fails,
the pipeline never touches published state on its own — there is nothing to
undo in-process, because [convergent re-run](#convergent-re-run) is how
recovery works. `hold` is the only accepted value:

```yaml
release:
  on_failure: hold   # the only accepted value; also the default — the field is optional
```

| Value | Behavior on a pipeline failure |
|---|---|
| `hold` | Leaves tags, commits, and published state exactly where the failed run left them. Exit is still nonzero. Recover by re-running the identical command — publishers converge — or, to withdraw the release deliberately, `anodizer tag rollback`. |

`on_failure: rollback` is a **hard error at config validation**; it is
not silently downgraded. Automatic rollback was removed entirely:

```bash
$ anodizer check config
       Error release.on_failure: rollback is no longer supported — automatic rollback was removed — re-running `anodizer release` converges; use `anodizer tag rollback` for deliberate withdrawal.
```

The fix is a one-line config edit:

```diff
 release:
-  on_failure: rollback
+  on_failure: hold
```

Since `hold` is the only behavior, most configs can drop `on_failure`
entirely and rely on the default.

### Scope

The setting is a root-level `release:` field: in workspace configs
(lockstep or per-crate) the top-level `release.on_failure` governs the whole
run, and setting it in a crate-level `release:` block is a config-load error
(`validate_on_failure_root_only`).

## The run summary (`--summary-json=<path>`)

Every real release (non-snapshot, non-dry-run) writes the audit trail of the
run to `<dist>/run-<id>/summary.json` — including when a stage fails, so a
failed run always leaves machine-readable publish state for recovery tooling
to inspect before anything destructive (like a tag rollback) fires.
`--summary-json=<path>` redirects the document to an explicit path (and is
honored in every mode, including `--snapshot` / `--dry-run`):

```bash
anodizer release --summary-json=./dist/run-summary.json
```

Shape:

```json
{
  "schema_version": 3,
  "anodizer_version": "0.2.1",
  "tag": "v0.2.1",
  "submitter_gated": false,
  "announce_gated": false,
  "publishers_succeeded": 1,
  "publishers_failed": 1,
  "irreversibly_published": false,
  "results": [
    {
      "name": "github-release",
      "group": "Assets",
      "required": true,
      "status": "succeeded",
      "evidence": {
        "schema_version": 2,
        "publisher": "github-release",
        "primary_ref": "https://github.com/acme/widget/releases/tag/v0.2.1",
        "artifact_paths": ["dist/widget_0.2.1_linux_amd64.tar.gz"],
        "extra": null
      }
    },
    {
      "name": "homebrew",
      "group": "Manager",
      "required": false,
      "status": "failed",
      "evidence": null,
      "entry_skips": ["repository.name is not set"]
    }
  ],
  "determinism_allowlist": { "compile_time": [], "runtime": [] }
}
```

CI consumers can diff this between runs to spot regressions in publisher
reliability without parsing log output. `schema_version` is bumped on any
breaking shape change; `#[serde(deny_unknown_fields)]` on the producer side
keeps drift loud. Version 3 renamed the tool-version field from
`anodize_version` to `anodizer_version`; a reader accepts either spelling, so a
summary written by an older release still parses, and a writer emits only the
new name. Version 2 removed the `failure_policy` field (there is no
more in-process rollback policy to record — see
[`release.on_failure`](#release-on-failure) above). A reader built against v2
still parses a v1 summary from an older release: the field is optional on
read, simply absent going forward.

`publishers_succeeded` / `publishers_failed` count outcomes that left durable
published state (respectively, a `failed` outcome).
`irreversibly_published` is the recovery verdict: `true` when any
Submitter-group publisher's publish succeeded. Submitter targets (crates.io, npm,
PyPI, chocolatey, winget, snapcraft, ...) never accept the same version twice, so
once it flips the version is burned — a tag rollback can only orphan the live
release; a clean same-version re-cut stays impossible. Even a `rolled-back`
Submitter counts: `cargo yank` withdraws the artifact but does not reopen the
version slot. Reversible publishers (release assets, blobs, tap/bucket/index
commits) never set it; their state is deletable and the same version can be
re-cut, so rollback stays available after they succeed.

`anodizer tag rollback` reads `./dist/run-*/summary.json` itself and refuses
when the version is burned (override with `--force`):

```bash
$ anodizer tag rollback
       Error refusing to roll back — a one-way-door publisher already accepted each version listed below:
  v0.8.0: version burned at cargo, chocolatey
Those registries never accept the same version twice, so deleting its tag and reverting the bump cannot lead to a clean same-version re-cut — every tag was kept to protect the published state.
next step: fix the failure and cut the NEXT version (auto-tag creates it from the next push). To override anyway: `anodizer tag rollback --force`.
```

For workflows that add their own destructive recovery steps anyway, the
anodizer-action exposes the flag as a step output to gate on:

```yaml
# not an anodizer config
# Advanced — custom workflow-level recovery (not needed by default).
# The id: on the release step is what makes steps.release.* resolvable.
- uses: tj-smith47/anodizer-action@v1
  id: release
  with:
    args: release

- name: Custom recovery
  if: always() && (steps.release.outcome == 'failure' || steps.release.outcome == 'cancelled') && steps.release.outputs.irreversibly_published != 'true'
```

## The outcome set

Per-publisher `outcome` in the report uses this fixed set:

```
Succeeded
Skipped(AlreadyPublished | SubmitterGated | NotConfigured | Snapshot | DryRun | ConfigSkipped | EntriesSkipped | WorkspaceSkipped | VerifyGateBlocked)
Failed(<message>)
RolledBack
RollbackFailed(<message>)
LeftInPlaceByDesign(<message>)
```

`RolledBack`, `RollbackFailed`, and `LeftInPlaceByDesign` are written only
by `anodizer tag rollback`'s publisher-unwind pass — a `release` run never
produces them itself, since it never rolls anything back automatically. See
[Recovering a poisoned tag with `tag rollback`](#poisoned-tag-recovery-with-tag-rollback).

`AlreadyPublished` (`skipped-already-published` in the run summary and
`--summary-json` output) fires when a publisher's [`reconcile()`](#convergent-re-run)
found this exact version already published upstream — see Convergent re-run
above for the full skip/abort table.

`ConfigSkipped` (`skipped-config` in the run summary and `--summary-json`
output) fires when a publisher's config block exists but every entry
evaluates skip-inactive right now — `skip:`/`skip_upload:` truthy or `if:`
falsy on all of them, including with `--crate <name>` selection narrowed to
one of those inactive entries. Distinct from `NotConfigured` (the block is
absent entirely): a `ConfigSkipped` publisher was registered but had nothing
active to publish, so it is recorded, does not reach `run()`, and is not
reported as `Succeeded`.

`WorkspaceSkipped` (`skipped-workspace` in the run summary and
`--summary-json` output) fires when the `workspaces:` entry declaring the
crate a publisher acts for lists the publisher, or `publish`, in its `skip:`.
The row carries that crate, and the default-level line names the crate and
its workspace (`skipped cargo for crate 'core' — workspace 'core' skips
cargo`). A publisher the operator's own `--skip` names stays `Deselected`.

`EntriesSkipped` (`skipped-entries-skipped` in the run summary and
`--summary-json` output) fires when `run()` did execute, at least one entry it
iterated disqualified itself — a missing `name:`/`target:`, a half-set
username/password pair, a half-set `client_x509_cert`/`client_x509_key` pair —
and **nothing published**. A publisher that published anything keeps the outcome of
what it published; `skipped-entries-skipped` means no entry ran. Distinct from
`ConfigSkipped`, which is decided before `run()` from `skip:`/`if:` alone; here
the defects are per-entry and only the run itself can see them.

Either way the reasons are reported: every publisher that disqualified an entry
carries them in `entry_skips` on its `report.json` / `summary.json` result, and
the summary's publisher row appends the count to the status:

```
     Summary
     • uploads    Assets     optional  succeeded  (1 entry skipped)
     • winget     Submitter  optional  skipped-entries-skipped  (1 entry skipped)
     • run flags  submitter_gated=false announce_gated=false
```

```json
{
  "name": "uploads",
  "group": "Assets",
  "required": false,
  "outcome": "Succeeded",
  "evidence": null,
  "entry_skips": ["entry is missing required 'target' URL"]
}
```

`entry_skips` is absent when the publisher skipped no entry. Reporting the
skips beside the outcome, which stays as it is, keeps
`anodizer tag rollback` and `irreversibly_published` truthful: a mixed run's
uploaded artifact is still live at the remote, so its publisher must still be
unwound.

`VerifyGateBlocked` (`skipped-verify-gate-blocked` in the run summary and
`--summary-json` output) fires when the pre-submitter verify-release gate
held a one-way-door publisher: after the reversible Assets and Manager
groups have already dispatched, the gate checks the just-published release's
asset content before any Submitter-group publisher (cargo, npm, PyPI,
chocolatey, winget, …) is allowed to run. A failed check, or the check
itself erroring, blocks every Submitter-group publisher in this run, all
of them together.

Stage-level statuses on the run summary (printed at end-of-pipeline):

```
pending-moderation       (chocolatey awaiting moderation queue)
pending-validation       (winget PR awaiting validation pipeline)
announce-gated           (announce step skipped by announce.gate_on)
```

## Announce gating

Whether the announce step fires is governed by `announce.gate_on`:

```yaml
announce:
  gate_on: required_publishers   # required_publishers | all_publishers | none
```

| Value | Semantics |
|---|---|
| `required_publishers` (default) | Announce runs only if every `required: true` publisher succeeded. |
| `all_publishers` | Announce runs only if every configured publisher succeeded. |
| `none` | Announce always runs. |

When announce is skipped by the gate, the run summary records `announce-gated`.

### Announce retries

Each announcer sends with one retry: the attempts of the top-level `retry:`
block, capped at 2. A network error, a 5xx or a 429 is retried; any other 4xx
fails the channel at once. A 429 that carries `Retry-After` (delta-seconds)
or `RateLimit-Reset` (a unix timestamp) waits the time the server asked for
before the retry, in place of the backoff step. Every announcer reads those
headers, the webhook, Slack, Discord, Teams, Mattermost and Telegram posts and
the API clients (Bluesky, Discourse, LinkedIn, Mastodon, OpenCollective,
Reddit, Twitter) alike.

`announce.deadline` (default `90s`) still bounds the whole stage: a channel
still waiting or sending when it passes is abandoned with a warning. A failed
or abandoned channel is reported in one warning and never fails the run,
because every publisher has already finished by then.

```yaml
announce:
  deadline: "2m"   # room for a server that asks for a long 429 wait
```

## Worked example: partial failure

Scenario: a release with github-release (Assets, required), cloudsmith (Assets),
homebrew (Manager), and cargo (Submitter, required). The homebrew tap rejects
the push because branch protection got tightened.

Run:

```bash
anodizer release --summary-json=./dist/run-summary.json
```

Timeline:

1. Assets group dispatches. github-release uploads tag + assets (`Succeeded`).
   cloudsmith uploads the deb (`Succeeded`).
2. Manager group dispatches. homebrew push fails (`Failed`).
3. Submitter gate evaluates. Every `required: true` Assets/Manager publisher
   succeeded; homebrew's failure is non-required, so the gate opens.
4. Submitter group dispatches. cargo publishes (`Succeeded`).
5. No automatic rollback ever fires — this run had no required-publisher
   failure to unwind, and there is no in-process rollback machinery left to
   invoke even if it had.
6. Announce step evaluates `announce.gate_on=required_publishers`. Every
   required publisher succeeded; announce runs.

Resulting `./dist/run-summary.json` (abbreviated):

```json
{
  "schema_version": 3,
  "anodizer_version": "0.2.1",
  "tag": "v0.2.1",
  "submitter_gated": false,
  "announce_gated": false,
  "publishers_succeeded": 3,
  "publishers_failed": 1,
  "irreversibly_published": true,
  "results": [
    { "name": "github-release", "group": "Assets",    "required": true,  "status": "succeeded", "evidence": null },
    { "name": "cloudsmith",     "group": "Assets",    "required": false, "status": "succeeded", "evidence": null },
    { "name": "homebrew",       "group": "Manager",   "required": false, "status": "failed",    "evidence": null },
    { "name": "cargo",          "group": "Submitter", "required": true,  "status": "succeeded", "evidence": null }
  ],
  "determinism_allowlist": { "compile_time": [], "runtime": [] }
}
```

Contrast: if homebrew had been marked `required: true`, the Submitter gate
would have closed before cargo dispatched. `cargo` would appear as
`"status": "skipped-submitter-gated"` and announce would be `announce-gated`.
Recovery is still just re-running the identical command once the branch
protection rule is fixed: github-release PATCHes the release it already
created and cloudsmith skips every file whose md5 already matches, homebrew
retries, and cargo dispatches for the first time once the gate opens.

### Recovery flow

When a release fails partway, anodizer persists the end-of-pipeline
state to `./dist/run-<id>/report.json`, and re-running `release` against the
same tag is **safe by construction** — see
[The recovery model](#the-recovery-model) for the command and the
converging transcript.

```text
# A failed release leaves its report on disk:
$ ls ./dist/run-v0.2.1/
report.json  summary.json

# The re-run consults it before any network probe:
$ anodizer release --verbose
     • cargo: ledger fast-path — prior summary digests matched, skipping network reconcile probe
     • skipping cargo — already published for this version (3 planned crates already on crates.io with verified content)
```

Reconciliation fails *toward* publishing: a publisher only skips on a
full positive match of name **and** version upstream. An unreachable
registry, an ambiguous response, or a partial match all dispatch the
publish attempt; none of them is taken as success. The one hard stop is a
version already published upstream with **different content** — that
records a publisher failure telling you to bump the version, because no
amount of re-running can overwrite an immutable release.

### Poisoned-tag recovery with `tag rollback`

`anodizer tag rollback` is the inverse of `anodizer tag`: when a downstream
release fails (publish error, mcp 422, an irreversible Submitter blows up),
the operator is left with a tag pointing at a bumped-but-broken commit. The
subcommand deletes the anodizer-managed tags at that SHA, reverts the bump
commit, and pushes the revert — restoring the branch to a clean state so the
next `anodizer tag` invocation can re-cut from the fixed commit.

```bash
# Rollback the bump at the current HEAD (or any SHA you pass explicitly):
anodizer tag rollback "$GITHUB_SHA"

# Dry-run first:
anodizer tag rollback --dry-run "$GITHUB_SHA"

# Don't push — just mutate locally:
anodizer tag rollback --no-push "$GITHUB_SHA"
```

**Flag matrix:**

| Flag | Default | Description |
|---|---|---|
| `<SHA>` (positional) | `HEAD` | Target commit. Tags at this SHA are deleted; the commit itself is reverted (or reset past, with `--mode=reset`) |
| `--dry-run` | off | Print what would happen — no tag delete, no commit, no push |
| `--no-push` | off | Mutate locally; skip the remote tag-delete and revert-commit push |
| `--scope` | `all` | `all` (lockstep + per-crate) \| `lockstep` (`vX.Y.Z` only) \| `per-crate` (`<crate>-vX.Y.Z` only) |
| `--mode` | `revert` | `revert` (history-preserving `git revert --no-edit`, default) \| `reset` (history-rewriting `git reset --hard <sha>~1`; requires a force-push) |
| `--force` | off | Override the published-state guard (below). For operators who are CERTAIN nothing irreversible shipped — e.g. offline recovery of a release that died before publish. It also deletes the tags past a row whose targets the rollback could not show absent (each checked by hand first), and on a per-crate record written before rows named their crate it unwinds only the rows it can attribute |
| `--all-tags` | off | In a workspace whose crates tag separately, also roll back every other tag the release run of the tags at `<SHA>` cut, wherever it points, and unwind that whole run (see [Rolling back some of a run's tags](#rolling-back-some-of-a-run-s-tags)) |
| `--branch` | auto | Branch to push the revert to. Auto-resolved from `git branch -r --contains <bump_sha>` so the bump SHA itself (not "the default branch right now") drives the lookup — race-immune to default-branch movement. Falls back to `HEAD` resolution for local-only repos. Pass `--branch` to override |

**SHA-derivation:** the bump SHA is the anchor for both the tag lookup AND
the branch resolution. There is no `--default-branch` flag and no API call
to `repos/<owner>/<repo>` — the rollback can run on a detached HEAD as long
as the bump SHA is reachable from at least one remote branch.

**Published-state guard:** before touching anything (including in
`--dry-run`), rollback checks whether the version is already burned at a
one-way-door publisher, by evidence strength:

1. **Run summaries** (`<dist>/run-*/summary.json`, per-crate
   `<dist>/<crate>/run-*/summary.json`) whose `tag` matches a tag being
   rolled back. A published Submitter-group publisher → refuse, naming the
   publishers; only-reversible publishers → proceed to the next layer.
2. **crates.io index probe** — for every tag whose crate tag family (from
   the config's `tag_template`s) maps to a crates.io-targeting
   `publish.cargo` crate. The run summary answers a *per-run* question;
   whether a version is burned on a one-way-door registry is **global**
   state — a PRIOR run may have published it, and that run's summary lives
   on another runner's disk. The crate's exact `name@version` live on the
   sparse index → refuse (fix forward); an **unreachable index** → refuse
   (fail closed: publication state is unverifiable). A **missing or
   unparseable config** also refuses — the config is the probe's
   tag→crate mapping, so proceeding without it would blind the guard —
   as does a tag the config **cannot map to any crate** while other
   crates do target crates.io. Tags whose mapped crates simply don't
   publish to crates.io proceed (no cargo one-way door exists); crates on
   a custom `registry:`/`index:` are out of the probe's scope, exactly
   like the publish stage's own content guard.
   **npm and PyPI** are probed the same way, at the version of the crate
   the run recorded as each entry's owner. An npm entry is asked about
   every package it publishes: in `optional-deps` mode each per-platform
   package of its configured targets (the same names the publisher
   derives) and the metapackage unless `skip_metapackage: true`; in
   `postinstall` mode its one package. Any one of them live refuses,
   naming it. An entry whose package names need a release run to render
   (a `platform_name_template`, a templated `scope`, `name` or `registry`)
   refuses, since the probe cannot tell which packages to ask about. A
   PyPI entry publishes one project, and any file at the version makes it
   live.
3. **GitHub release probe** — only for tags with NO summary on disk. A
   published (non-draft) release → refuse. An **unanswerable probe**
   (gh missing, auth/network error) also refuses — fail closed: with no
   summary and no probe answer there is zero evidence the version is safe
   to destroy. An **unresolvable `origin`** (none configured, or git
   erroring) refuses for the same reason. The single fail-open bound: a
   resolvable origin that is not `github.com`-shaped (GitLab, Gitea, a
   file path, a GitHub Enterprise host) proceeds with a warning — the
   probe targets the github.com Releases API, which cannot host a release
   for such a remote, so run summaries are the only evidence layer there.
   A refusal here names the missing evidence and how to get it: the
   Release workflow uploads every run's `./dist/run-*/summary.json` as the
   artifact `run-summary-<sha>` (the commit the tag points at), so
   `gh run download <release-run-id> -n run-summary-<sha> -D dist` followed
   by the same `tag rollback` re-runs the guard on layer 1 evidence instead
   of `--force`. A workspace whose crates tag separately writes one run
   directory per release, named after its first crate's tag, and lists every
   crate tag it cut in that `summary.json` (`tags`), so a rollback of any of
   those tags finds the run's summary and its recorded state. Each row of
   such a run names the crate it published for, so a one-way door one crate
   passed refuses that crate's tag alone. A summary written before rows
   named their crate refuses every tag the run cut.

Run `tag rollback` with an anodizer at least as new as the one that made the
release. `summary.json` is read strictly, so an older anodizer does not
recognize a field a newer one added (`verify_release.warnings`, which releases
after 0.31.1 write when a landing could not be confirmed). It then prints `ignoring
unreadable run summary <path>`, loses that run's record, and decides from the
registry and GitHub release probes alone.

`--force` overrides the whole guard for genuinely-offline recovery.

**Safety check:** under the default `--mode=revert`, anodizer hard-fails when
non-bump commits sit between HEAD and the target SHA. (Anodizer's own prior
revert commits — those with the `Revert "chore(release): ` prefix — are
recognised so re-runs of the same rollback are idempotent.) Use
`--mode=reset` to force history rewrite when you genuinely want the
intervening commits gone too.

**Workflow integration:** none needed, and none automatic. `anodizer release`
never invokes `tag rollback` itself — `on_failure: hold` is the only
behavior, so a failed run always leaves the tag exactly where it is. `tag
rollback` is a **manual, deliberate** command: run it from an operator shell
(or a one-off `workflow_dispatch` job) when you have decided a release
should not exist. A failed step alone is no reason to run it (a step failure recovers by
[re-running the same command](#convergent-re-run)). Workflows that wire a
custom destructive step must still gate it on the action's
`irreversibly_published` output (see above) so nothing ever tears down a
live release automatically.

**Publisher unwind:** deleting the tag and reverting the bump commit is
half of `tag rollback`'s job. The other half is unwinding whatever already
published for that tag — each Assets/Manager publisher recorded as
`Succeeded` in that run's `report.json` gets its `rollback()` override
invoked, and so does one recorded as `Failed` when its row names work it
published before failing (see
[What a failed publisher leaves on record](#record-of-a-failed-publisher)):

```
github-release  delete release + delete uploaded assets (tag refs untouched)
dockerhub       PATCH the repo description back to the pre-publish snapshot
artifactory     parallel HTTP DELETE per uploaded URL (404/410 already absent only for an anonymous upload deleted anonymously, or for a basic-auth upload when the DELETE authenticates as the user the upload recorded and sends its custom headers and client certificate; an upload authenticated by a header or a certificate alone records no user, so its 404 is absence unproven, as is any other mismatch)
uploads         HTTP DELETE per recorded upload URL (404/410 already absent only for an anonymous upload deleted anonymously, or for a basic-auth upload when the DELETE authenticates as the user the upload recorded and sends its custom headers and client certificate; an upload authenticated by a header or a certificate alone records no user, so its 404 is absence unproven, as is any other mismatch)
cloudsmith      DELETE per package slug; with no API key (the entry's publish token, else CLOUDSMITH_API_KEY) each package is left in place and the row fails; no slug: left in place by design
blob            delete each object actually written (post-upload evidence snapshot); an overwritten object is left in place by design
homebrew/scoop/nix/aur  re-clone, git revert HEAD --no-edit, git push
krew            list open PRs by head=<fork>:<branch>, PATCH state=closed per match; merged: left in place by design
schemastore     close the SchemaStore PR anodizer opened; merged: left in place by design
mcp             PATCH each version's registry status to deleted (404: absent only when the public read of the version shows it gone); 501: left in place by design
gemfury         DELETE each pushed package version
iru             DELETE each created Custom App; PATCH each updated one back to its previous file
cargo           cargo yank (version stays reserved; consumers cannot install fresh)
npm             npm unpublish per target; past npm's unpublish window (E405): left in place by design
homebrew-core   close the bump PR, or write the earlier formula back over a direct commit
winget          close the open manifest PR; merged: left in place by design
pypi / chocolatey / snapcraft / upstream-aur  left in place by design (no programmatic path)
```

The published-state guard above still applies first: a Submitter-group
publisher that already published (crates.io, npm, PyPI, chocolatey, winget,
snapcraft, ...) blocks the whole rollback unless `--force` is passed, because
those registries never reopen the version slot — `cargo yank` and
`npm unpublish` are best-effort withdrawals that leave the version slot taken.

Any publisher can opt out of the unwind with a per-block flag:

```yaml
crates:
  - name: myapp
    publish:
      homebrew_cask:
        retain_on_rollback: true   # homebrew tap survives a `tag rollback` unwind
      cargo:
        retain_on_rollback: false  # (default) cargo yank still runs
```

When `retain_on_rollback: true`, `tag rollback` logs one line and moves on,
leaving that publisher's outcome exactly as the release recorded it:

```text
$ anodizer tag rollback
   • skipped rollback for 'homebrew' — retain_on_rollback is set
```

Use this when the cost of undoing a publisher is higher than the cost of
leaving it in place (e.g. a Homebrew tap PR that has already been merged
upstream).

Each unwound publisher fires its [`on_rollback` hook](#on-rollback-hooks)
(below) once the revert attempt completes, successful or not.

You never name the run. A release writes its state to
`<dist>/run-<tag>/report.json` (`<dist>/<crate>/run-<tag>/` in a per-crate
workspace), so the tags `tag rollback` already resolved from the target SHA
name their own run dirs — both layouts are swept, and there is no
`--from-run` flag to get wrong. What follows from that:

| Situation | What happens |
|---|---|
| Run dir present with recorded state | Publishers are unwound, and the pass rewrites `<dist>/run-<tag>/rollback.json` — re-running `tag rollback` resumes from it and reverts no publisher twice |
| No run dir (fresh checkout, dist never preserved) | Nothing to unwind; the git half proceeds. The published-state guard still probes the registries and the GitHub Releases API, so an unattributed live release still refuses |
| Run dir present but its state is unreadable | **Refusal.** The withdrawal cannot be completed, so the tag documenting the published state is not destroyed. Fix or delete the file, or pass `--force` |
| `--dry-run` | Prints `(dry-run) would withdraw N publishers for <tag>: …` and touches nothing — no `rollback()` call, no `rollback.json` |
| A publisher's rollback leaves work in place | **Refusal**, after every other publisher has been unwound. The row is `rollback-failed` and the tags and the bump commit are kept, `--force` or not (below) |
| A publisher's rollback cannot show a target absent | **Refusal**, unless `--force`: the row is `rollback-failed (absence unproven)` and the tags are kept until each target is checked by hand (below) |
| `--force` | Skips the published-state guard, downgrades an unreadable-state refusal to a warning, and deletes the tags past an absence-unproven row with a warning. It does not delete the tags while a publisher's rollback left work in place |

#### Rolling back some of a run's tags

A `release --workspace` run whose crates tag separately publishes each crate
in a pass of its own: every publisher runs once per crate, over that crate's
artifacts (a repository-level entry, below, runs in its owner's pass only),
and each row of `report.json` and `summary.json` names its crate
(`crate_name`). The Summary labels each row with it:

```text
     • blob (app)          Assets     optional  succeeded
     • blob (core)         Assets     optional  succeeded
     • artifactory (app)   Assets     optional  succeeded
     • uploads (app)       Assets     optional  succeeded
     • artifactory (core)  Assets     optional  succeeded
     • uploads (core)      Assets     optional  succeeded
```

A publisher whose entry is one remote object for the whole repository runs
once, in the pass of the crate that owns the entry, and its row names that
crate. Every other pass records it as skipped (`skipped mcp — owned by crate
'core', published in the owner's pass only` under `-v`). A run that does not
release the owner publishes none of it. A single crate and a lockstep
workspace publish these entries as before.

| Publisher | One remote object | Owned by |
|---|---|---|
| `mcp` | the server version | the crate whose `dockers_v2` image is the manifest's OCI package, else the release owner |
| `schemastore` | the catalog PR, which carries every schema | the release owner |
| `dockerhub` (per entry) | the repository description | the crate whose `dockers_v2` images push to one of the entry's `images`, else the release owner |
| `npms` (per entry) | the package | the crate whose artifacts it packs: the crate named in `ids`, else the crate that built the binaries or archives the entry selects |
| `pypis` (per entry) | the project | the crate whose artifacts it packs, as for `npms` |
| `homebrew_cores` (per entry) | the formula bump | the crate whose artifacts it packs, as for `npms` |
| `homebrew_casks` (top level, per entry) | the cask | the crate whose macOS downloads it packs, as for `npms` |
| `iru` with `library_item_id` | the library item | the crate whose macOS installer it uploads, as for `npms` |
| `aur_sources` (top level) | the source package | the release owner |

The release owner is the first crate with a `release:` block, else the
first crate. An entry that packs the run's artifacts (`npms`, `pypis`,
`homebrew_cores`, a top-level `homebrew_casks` entry, `iru` with
`library_item_id`) takes its owner in this order:

<!-- packing-owner-order -->
1. The candidates are the crates the entry's `ids` names, in the order of `ids`, else every crate of the repository, with `ids` matched against build ids.
2. Of those, the first that built an artifact the entry packs in this run.
3. Else, the first this run releases whose config builds such an artifact: a build that is not skipped and builds a target this run's target selection keeps (`--targets`, `--host-targets`, `--single-target`, a `--split` shard), an `apple-darwin` target for a cask or an Iru item, and for npm an archive in a format other than `binary`. A plan made before the builds run (preflight, a reconcile) reads this step, so it names the owner the publish names.
4. Else, the first whose config builds such an artifact, whether this run releases it or not.
5. Else, the first crate the entry's `ids` names, when it names one.
6. Else, the release owner.
<!-- /packing-owner-order -->

The run records the owner it chose for each entry in the entry's row
(`entry_owners` in `report.json` and `summary.json`, keyed by the entry,
`npms[0]`), and `anodizer tag rollback` reads that record to know which
crate's version the entry published. With no record (the run dir is gone),
the rollback asks the registry about the version of every crate steps 3
to 6 could pick, so a package published under another crate's version is still
found.

In a repository whose crates tag separately, an entry that no crate's config
can feed has no pass to publish in. `anodizer check config` refuses it, and
`anodizer preflight` and `anodizer release` refuse it with the same line
before any stage runs:

```text
homebrew_casks[0] (demo) packs no crate's macOS downloads: no crate of the repository has a build that produces them, so no pass of a release publishes it; set its ids: to the crate whose macOS downloads it packs
```

Every other publisher follows the pass's artifacts or the crate's own
block, so each crate's row holds that crate's work only. A custom
`publishers` entry is one of them: it runs once in every crate's pass, with
that pass's artifacts and version.

A rollback of some of the tags the run cut unwinds only the rows of those
tags' crates and deletes only those tags. An entry in the table above is
unwound by a rollback of its owner's tag and left by a rollback of any
other tag. The other crates' tags and
published work stay:

```text
$ anodizer tag rollback --no-push          # only core-v1.0.0 at HEAD
   • unwinding publishers recorded for crate core in the release run core-v1.0.0
   • loading prior report (first pass) from ./dist/run-core-v1.0.0/report.json
   • dispatching rollback for 3 targets
   • invoking rollback for 'blob'
   • deleted s3://my-release-bucket/releases/core-v1.0.0/core.tar.gz
   • deleted s3://my-release-bucket/releases/core-v1.0.0/core.zip
   • deleted s3://my-release-bucket/releases/core-v1.0.0/checksums.txt
   • blob rollback complete — 3 objects deleted, 0 objects already absent, 0 objects overwritten (left in place by design), 0 failures
   • invoking rollback for 'artifactory'
   • artifactory rollback deleted 2 artifacts, 0 artifacts already absent, 0 failures
   • invoking rollback for 'uploads'
   • uploads rollback deleted 2 artifacts, 0 artifacts already absent, 0 failures
   • rollback complete — 3 rolled back, 0 failed, 0 unproven, 0 left in place by design, 0 not found
   • wrote ./dist/run-core-v1.0.0/rollback.json
```

| Tags rolled back | What is unwound |
|---|---|
| every tag the run cut | the whole run |
| some of them | the rows of those tags' crates |
| some of them, from a record whose rows name no crate (written by an earlier anodizer) | nothing: **refusal**, naming the run and the tags it keeps |
| that record, with `--all-tags` | every tag the run cut is rolled back, and the whole run unwound |
| that record, with `--force` | only the rows that name a rolled-back crate, with a warning; every row that names no crate stays in place, whichever crate it published for, and so does every row of a kept tag, a Submitter row included; the kept tags stay |

The refusal on an older record:

```text
       Error refusing to roll back — the release run under ./dist/run-core-v1.0.0 also cut app-v2.0.0, which this rollback keeps, and its record names no crate for artifactory, blob, uploads, so one crate's published work cannot be told from another's. Roll back every tag of that run with `anodizer tag rollback --all-tags`, or keep app-v2.0.0 and leave artifactory, blob, uploads in place with `anodizer tag rollback --force`, which unwinds only the rows that name core.
```

`--force` unwinds only the rows it can attribute to a crate whose tag it
deletes. A row that names no crate is unwound only when every tag of the run
is rolled back, so `--force` leaves it in place, and the warning names it to
check by hand. Withdrawing those rows takes `--all-tags`, which deletes the
kept tags with them. Some of that work goes through a one-way door: an npm
unpublish and a cargo yank cannot be undone, and neither registry takes the
same version again, so a kept tag whose work is withdrawn that way can never
be released again at that number.

`--all-tags` adds every other tag the run's `summary.json` lists and that
still exists, wherever it points; the revert covers the bump commit at
`<SHA>` only:

```text
$ anodizer tag rollback --all-tags --no-push
   • also rolling back app-v2.0.0 the same release run cut (--all-tags)
```

A row a rollback leaves in place, or whose absence it cannot prove, is
named with its crate, as the Summary names it, and with the tag that crate
released: `'uploads (app)' (rollback failed) for app-v2.0.0` in the run
`core-v1.0.0` cut.

A publish-only run of one crate (`release --publish-only --crate core`)
writes its own run directory, `<dist>/core/run-core-v1.0.0/`, so its rows
need no crate to be unwound alone.

#### A rollback that leaves work in place

A publisher's rollback that cannot remove everything it recorded reports it
as a failure. The work left in place may be a DELETE the server refused, a
recorded URL that reads a variable unset in this run (the template is not
sent, so no request goes elsewhere), a credential the rollback needs and
cannot find, or a client that could not be built. For that publisher:

- its row in `rollback.json` is `rollback-failed`, with the targets left in
  place named in the message;
- the closing line counts it under `failed`
  (`rollback complete — 2 rolled back, 1 failed, 0 unproven, 0 left in place by design, 0 not found`);
- its [`on_rollback` hook](#on-rollback-hooks) sees
  `ANODIZER_ROLLBACK_FAILED=true` and `ANODIZER_ROLLBACK_STATUS=rollback-failed`;
- `tag rollback` exits non-zero and keeps the tags and the bump commit, with
  or without `--force`, so the release stays named until its work is gone.

Every other publisher is still unwound first. The refusal names each row
left in place:

```text
   • rollback complete — 0 rolled back, 1 failed, 0 unproven, 0 left in place by design, 0 not found
       Error refusing to delete the tags — the publisher unwind left published work in place: 'uploads' (rollback failed) for v1.0.0. The tags, the bump commit and each run's rollback.json are kept, so once the cause each warning above names is removed (a variable exported, a server answering again), `anodizer tag rollback` retries only these rows. To leave a publisher's work where it is and roll back the rest, set `retain_on_rollback: true` on that publisher.
```

Remove the cause the warnings above it name (export the variable, wait for
the server) and run the same `anodizer tag rollback` again. The second run
reads `rollback.json`, skips the publishers already `rolled-back`, retries
the `rollback-failed` rows, and deletes the tags once every one of them
succeeds.

A retry converges: a target an earlier pass already removed (a 404 on the
DELETE, a pull request already closed, a version already yanked) counts as
removed, so the second run finishes the work the first left.

A 404 does not always mean the target is gone. Artifactory, an upload
server, Cloudsmith, Docker Hub, Iru and the MCP registry answer 404 as well
to a credential that cannot see the target. Each rollback counts a 404 as
removed only with proof that the same credential would see the target:

| Publisher | Proof read for a 404 |
|---|---|
| artifactory, uploads | the upload was anonymous and so is the DELETE, or the DELETE authenticates as the user the upload recorded |
| cloudsmith | the repository's package list, read with the same key, does not list the file, and `GET /user/self/` names the uploading user |
| dockerhub | a GET of the repository with the same token answers 404, and the repository was public (`is_private: false`) as the rollback token reads it before the PATCH, else as the run record says the release read it; private by either answer, or a record with no visibility, is unproven. A repository recorded public and made private since, which the rollback token cannot read, is counted gone on its recorded visibility |
| iru | the same token lists the library and the item is not in it |
| mcp | the registry's public read of the version answers 404 or lists it as `deleted` |
| npm | `npm view` of the package with the same token and registry lists it without the version, or answers `E404` for the whole package where the token could have seen it: an unscoped package on registry.npmjs.org with `npm whoami` naming a user, or, for any other package, `npm whoami` naming the user the publish recorded and that user's `npm access list packages`, read before the unpublish, naming the package |
| github-release | the same token reads the repository and has push access, and the release list, read to its last page, does not hold the tag |
| homebrew-core | the same token reads the tap; a public tap's contents API is public, so its 404 is genuine |

For github-release and homebrew-core a proof that fails (a token without
push access, a tap the token cannot read) fails the row like any other
refusal, so a run with a credential that can see the repository removes the
target. For the other publishers above, a record written before anodizer
recorded the uploading user, a different user, an upload that authenticated
by a custom header or a client certificate alone (it records no user to
check a 404 against), or a proof read that fails leaves the target
**absence unproven**. The row is `rollback-failed`, named `'<publisher>' (absence unproven)`, the
closing line counts it under `unproven` (apart from `failed`, whose rows a
second run retries), and the tags are kept with this refusal:

```text
refusing to delete the tags — the publisher unwind could not show every target absent: 'uploads' (absence unproven) for v1.0.0. The server answered that each one does not exist, which it also answers to a credential that cannot see it. Check each target the warnings above name by hand; once it is gone, run `anodizer tag rollback --force`.
```

`--force` deletes the tags past such a row with a warning, taking each target
as checked by hand. A retry without `--force` reads the same 404 and refuses
again.

A few leftovers are not failures, because no later run could remove them
either:

| Publisher | Left in place by design |
|---|---|
| pypi, chocolatey, upstream-aur | the uploaded version: the registry never deletes one |
| npm | a version past npm's unpublish window (`E405`: published more than 72 hours ago, or other packages depend on it); the warning names the `npm deprecate` command to run |
| snapcraft | an uploaded revision: the Snap Store keeps every revision, and no request deletes one |
| blob | an object the release overwrote: deleting it would remove the earlier release's copy |
| blob | each object of a record written before the bucket targets were recorded: it names no bucket to delete from, so each is listed for manual cleanup |
| mcp | a version the registry answers `501` for (no status change supported) |
| cloudsmith | a target recorded with no package slug |
| dockerhub | a description recorded with no earlier value to restore |
| iru | a Custom App the release updated when the file it held before was not recorded |
| homebrew, scoop, nix, aur | a tap target whose record names no pushed commit |
| homebrew-core, winget, krew, schemastore | a pull request already merged, recorded with its URL |
| homebrew-core | a direct commit recorded without the formula file it changed |
| homebrew-core | a direct commit whose formula has changed since the bump |

Such a row is `left-in-place-by-design`: the closing line counts it on its
own, its `on_rollback` hook sees `ANODIZER_ROLLBACK_STATUS=left-in-place-by-design`
with `ANODIZER_ROLLBACK_FAILED=false` and the targets in `ANODIZER_ERROR`, it
is not retried, and it does not keep the tags: `tag rollback` deletes them
once every other row is gone. A rollback that also left a target in place for
a reason a later run can remove is `rollback-failed`, with the by-design
targets named in its message.

A publisher whose rollback cannot be attempted — the credential it needs is
unset in this run — is `rollback-failed` too, its hook fires, and the tags
are kept until a run with the credential removes the work.

The unwind runs **after** the published-state guard (a burned version must
refuse before anything is withdrawn) and **before** the tags are deleted (the
github-release publisher's own rollback reads the release that `delete_tags`
is about to remove).

#### Record of a failed publisher

A publisher that handles several things in one run — objects, packages,
crates, taps — can publish the first and fail on the second. The part that
was published is written to the `Failed` row's `evidence`, and `tag rollback`
withdraws it. A `blob` row from `report.json` after two objects were written
and a third failed:

```json
{
  "name": "blob",
  "group": "Assets",
  "required": false,
  "outcome": {
    "Failed": "blobs: the multipart upload was aborted or expired part way through (releases/v1.0.0/app.tar.gz): uploading dist/app.tar.gz → releases/v1.0.0/app.tar.gz; run the release again to upload the file"
  },
  "evidence": {
    "schema_version": 2,
    "publisher": "blob",
    "primary_ref": "s3://my-bucket/releases/v1.0.0/app.zip",
    "artifact_paths": [
      "s3://my-bucket/releases/v1.0.0/app.zip",
      "s3://my-bucket/releases/v1.0.0/checksums.txt"
    ],
    "extra": {
      "blob_targets": [
        { "provider": "s3", "bucket": "my-bucket", "key": "releases/v1.0.0/app.zip", "region": "us-east-1" },
        { "provider": "s3", "bucket": "my-bucket", "key": "releases/v1.0.0/checksums.txt", "region": "us-east-1" }
      ]
    }
  }
}
```

| A `Failed` row… | `tag rollback` |
|---|---|
| with `evidence` naming published work | invokes the publisher's rollback on exactly that work, then records `RolledBack` (a Submitter keeps `Failed`: the release did fail) |
| with no `evidence`, or evidence that names nothing | leaves the row alone — nothing was published |

What each publisher records when it fails part way:

| Publisher | On the `Failed` row |
|---|---|
| blob, cloudsmith | each object / package uploaded before the failure |
| artifactory, uploads | each URL whose PUT returned 2xx before the failure |
| github-release | each release the stage created or updated in this run |
| dockerhub | each repository whose description was already changed |
| homebrew, scoop, nix, aur, krew | each crate (and cask) whose push went through |
| cargo, npm, pypi, homebrew-core | each crate / package / file / pull request published before the failure |
| chocolatey, winget, upstream-aur, snapcraft | each package pushed (or PR opened) before the failure, for the rollback to close or name as left in place by design |
| gemfury | each package its own cleanup could not delete — it deletes its partial push before reporting the failure |
| iru | each Custom App created or updated before the failure |
| mcp, schemastore | nothing — one request, so nothing exists until it succeeds |

Re-running the release and then withdrawing it still removes everything. A
re-run uploads only what the failed run left missing, so on its own its
report would name a part of the release; when `report.json` is written, the
work an earlier run of the same tag recorded and nobody has withdrawn is
carried into it:

| Publisher in the re-run | What the new `report.json` holds |
|---|---|
| blob, cloudsmith, artifactory, uploads, and the re-run uploaded something | one row listing both runs' objects, each once |
| a tap publisher (homebrew, scoop, nix, krew, aur) that pushed again | one row listing both runs' commits — the rollback reverts each commit it recorded and leaves later commits on the branch alone |
| any publisher the re-run skipped as already published, or that failed before publishing anything, or a re-run for one crate (`--crate`) of a workspace | the earlier run's row, under `carried_forward` |
| a Submitter publisher the re-run ran (succeeded, failed, or skipped as already published) | the re-run's row only |
| a Submitter publisher the re-run did not reach | the earlier run's row, under `carried_forward` |

A row whose rollback has already run (`rolled-back`, `rollback-failed`,
`left-in-place-by-design` in `rollback.json`) is not carried, and the
withdrawal rewrites the same run's `summary.json` so the ledger a later
release consults no longer counts that publisher as published.

This needs the run directory to survive between the two runs. `--clean`
empties `dist` and keeps `report.json`, `rollback.json` and `summary.json`
of every `run-<tag>/` directory in it for that reason; everything else under
a run directory is removed with the rest of `dist`. A run outside a git
checkout has no tag or commit to name its directory after, writes to
`run-local/`, and neither carries an earlier record nor survives `--clean`.
On a runner that starts from a fresh checkout and does not restore
`./dist/run-<tag>/`, the re-run starts a new record and a later rollback
withdraws only what that run published.

An earlier `report.json` that cannot be parsed is moved aside to
`report.json.unreadable-<unix-seconds>` with a warning, and the new report is
written; the moved file still holds whatever the earlier run recorded.

A `Failed` Submitter row whose evidence names published work — a workspace
`cargo publish` that published the first crate and failed on the second —
counts as having burned that version: `tag rollback` refuses the same way it
does for a `Succeeded` row, and the run summary's `irreversibly_published`
is `true`.

Under `--force` the rollback unwinds every Submitter row the run recorded for
the tags it deletes, a `Succeeded` one included (a kept tag's rows stay, see
[Rolling back some of a run's tags](#rolling-back-some-of-a-run-s-tags)), with the action in the classification table above:
cargo yanks, npm unpublishes, winget and homebrew-core close an open PR (a
merged PR is `left-in-place-by-design`, recorded with its URL), and pypi,
chocolatey, upstream-aur and snapcraft record each upload as
`left-in-place-by-design`.

Most publishers are idempotent on re-run: they detect that the current
version was already published and record a `skipped-already-published`
outcome and do the work only once. This covers cargo (crates.io index
check), chocolatey (feed hash), the MCP registry (duplicate-version
rejection → skip), snapcraft (existing Snap Store revision for the version →
skip), artifactory (matching sha256 already at the path → skip; a *differing*
artifact errors unless `overwrite: true`), blob (byte-identical object already
present → skip), and announce (per-version sent-marker so each channel posts
at most once).

PR-based publishers that open a pull request (homebrew, scoop, nix, krew,
homebrew-core, winget) converge through the same reconcile pass: each looks
for an already-open PR titled for this package and version at the upstream
index repo and skips when it finds one, so a re-run cannot stack duplicate
pull requests against the same tag. On a public index (homebrew-core,
krew-index, winget-pkgs) a merged pull request for the version counts too,
since only that index's maintainers change a merged manifest. On a tap,
bucket or nix repository of your own a merged pull request does not count:
the file may have been edited or reverted since, so a re-run with no open
pull request submits again.

The search reads 100 pull requests a page, up to the 1000 results GitHub's
search returns (10 pages); a query matching more stops with an error. A
search GitHub refuses (422), for example a `repo:` the token cannot see,
reports the publisher as unknown and quotes GitHub's own message.

## CLI command summary

```
anodizer release \
  --fail-fast \
  --no-gate-submitter \
  --strict \
  --summary-json=<path>
```

| Flag | Semantics | Default |
|---|---|---|
| `--fail-fast` | First publisher failure aborts `PublishStage`. Nothing reaches the Submitter gate. | off |
| `--no-gate-submitter` | Disables the Submitter gate. Submitter group dispatches even when required Assets/Manager publishers failed. | gate on |
| `--strict` | Config + preflight strictness (unchanged from prior versions). | off |
| `--summary-json=<path>` | Write the per-publisher run summary JSON to this path. | `<dist>/run-<id>/summary.json` on real releases; unset (no write) for `--snapshot` / `--dry-run` |

There is no `--rollback`, `--rollback-only`, or `--from-run` flag. Recovery
is `anodizer release` (re-run to converge) or `anodizer tag rollback`
(deliberate withdrawal) — see [Convergent re-run](#convergent-re-run) and
[Recovering a poisoned tag](#poisoned-tag-recovery-with-tag-rollback).

## `anodizer notify`

Send a message through configured announce integrations without running a release:

```bash
# Fire all configured integrations:
anodizer notify "hotfix deployed: v0.8.1"

# Fire only specific integrations:
anodizer notify "deploy started" --publishers=slack,discord

# Omit an integration:
anodizer notify "v0.8.1 is live" --skip=webhook

# Send untrusted text literally (no Tera rendering) — e.g. from an on_error hook:
anodizer notify --raw "publish failed: $ANODIZER_ERROR"

# Opt out of outbound-body redaction for a trusted private channel:
anodizer notify --allow-secrets "deploy key rotated: $NEW_KEY"
```

| Flag | Semantics |
|---|---|
| `<message>` (positional) | Message body. Supports Tera templates — `{{ .Version }}`, `{{ .ProjectName }}`, etc. |
| `--publishers=<list>` | Comma-separated integration names to fire. Default: all configured. |
| `--skip=<list>` | Comma-separated integration names to omit. |
| `--raw` | Send the message literally, without Tera rendering. Controls **rendering only** — use it when the message contains untrusted text (e.g. error output in an `on_error` hook) so the body is not re-rendered. It does **not** control redaction. |
| `--allow-secrets` | Disable redaction of the **outbound body**, sending known secret values in plaintext. For a deliberately trusted private channel only. anodizer's own log/stderr output stays redacted regardless. See [Notification secret redaction](#notification-secret-redaction). |
| `--dry-run` | Print what would be sent; do not call external APIs. |

`anodizer notify` reads the same `announce:` config block as `anodizer release`.
No idempotency sent-marker is written — repeated `notify` calls fire every time.

## Notification secret redaction

Every outbound announce notification body — from both `anodizer notify` and
the release pipeline's `announce` stage — has known secret env values masked
before it is sent. This is the same redaction anodizer applies to its own
logs: a secret env value is replaced with `$VAR_NAME` (a real `ghp_…` token
becomes `$GITHUB_TOKEN`). Which variables count as secrets is described in
[Secret redaction in log output](@/docs/general/environment.md#secret-redaction-in-log-output).
Redaction is on by default; no value those rules match can leak into a
notification unless you explicitly opt out.

### Two redaction points

- **Outbound body** (what the channel receives): redacted by default;
  `--allow-secrets` opts out.
- **anodizer's own logs / stderr** (what ends up in GitHub Actions logs):
  redacted **always**, with no opt-out — even under `--allow-secrets`.

### Control matrix

`--raw` (rendering) and `--allow-secrets` (redaction) are **independent
axes** — neither flag affects the other:

| flags | Tera on body | outbound body | GitHub Actions log |
|---|---|---|---|
| (none) | rendered | redacted | redacted |
| `--raw` | verbatim | redacted | redacted |
| `--allow-secrets` | rendered | plaintext | redacted |
| `--raw --allow-secrets` | verbatim | plaintext | redacted |

### Worked example

The same message, default vs. `--allow-secrets` — note that the GitHub
Actions log is redacted in both cases:

```text
$ anodizer notify "auth failed with ghp_REALSECRET"
  → webhook receives:  auth failed with $GITHUB_TOKEN    (redacted, default)
  → GitHub Actions log: auth failed with $GITHUB_TOKEN   (redacted)

$ anodizer notify --allow-secrets "auth failed with ghp_REALSECRET"
  → webhook receives:  auth failed with ghp_REALSECRET   (plaintext, intended)
  → GitHub Actions log: auth failed with $GITHUB_TOKEN   (still redacted)
```

Redaction is **surgical**: in a large error block, only the known secret
substring becomes `$NAME`; every other character prints verbatim. A
multi-line stack trace carrying one token has just that token masked, with
the rest of the trace intact.

### Static lint — `anodizer check config`

`anodizer check config` also statically warns when an announce **content**
template literally references a secret-named env var inside a `{{ }}` or
`{% %}` block. Secret-named means the var ends in `_KEY`, `_SECRET`,
`_PASSWORD`, `_TOKEN` or `_PASSPHRASE`. The lint covers the content fields a
reader would template — message / title / subject / body, every string inside
Slack `blocks` and `attachments` (each named by its JSON path, such as
`announce.slack.blocks[0].text.text`), Discord author, Reddit title / url:

```yaml
announce:
  slack:
    webhook_url: "https://hooks.slack.com/x"
    # warns — a secret-named env var templated into the body
    message_template: "deploy {{ Env.GITHUB_TOKEN }}"
```

```text
$ anodizer check config
   • validating configuration
     Warning announce.slack.message_template references secret-named var Env.GITHUB_TOKEN; its value is masked by outbound redaction (sent as "$GITHUB_TOKEN"), so embedding it here is almost certainly a mistake — remove the reference
   • Config is valid.
```

The lint is **warning-only** and surgical about what it flags. It does
**not** fire on `{{ Tag }}`, on a normal env var such as `{{ Env.HOME }}`,
on a missing `--raw`, or on bare prose without `{{ }}` braces — only on a
secret-named env var inside a template block in an announce content field.

### Static check — workspace-membership guard

`anodizer check config` also **fails** with a hard error when a
crate that is a real on-disk Cargo dependency of a published crate is
missing from `crates:` entirely. It catches the class of failure where a
crate is a publish-order requirement on disk but absent from the config —
which would otherwise only show up late, mid-`cargo publish`, as a
registry-side "no matching package named ... found":

```text
$ anodizer check config
       Error crate 'anodizer-stage-install-script' is a workspace member and an intra-workspace dependency of published crate 'anodizer', but is absent from `crates:` (cargo will fail publishing 'anodizer')
```

It also fails when the dependency IS listed in `crates:` but has no active
cargo publisher of its own (skipped, or never configured for crates.io) —
cargo would still fail the dependent's publish because the dependency is
never uploaded to the registry first:

```text
$ anodizer check config
       Error crate 'anodizer-core' is an intra-workspace dependency of published crate 'anodizer' but has no active cargo publisher (skipped or never configured for crates.io) — cargo will fail publishing 'anodizer' because 'anodizer-core' is never uploaded to the registry
```

The guard reads the same `[dependencies]` / `[build-dependencies]` /
`[target.'cfg(...)'.dependencies]` scan anodizer uses to auto-derive
`depends_on` (see [Monorepo → Dependency
ordering](@/docs/advanced/monorepo.md#dependency-ordering)), so both stay in
sync with the same on-disk source of truth. It only fires for crates with an
active cargo publisher (`publish.cargo` configured and not skipped) — a
crate that never runs `cargo publish` can't be broken by a missing
workspace dependency, so it is never checked.

See also:

- [Determinism](@/docs/advanced/determinism.md) — byte-stability contract that backs safe retries when a publisher reports a byte mismatch
- [Recovery flags](@/docs/advanced/recovery-flags.md) — per-publisher conflict-resolution flags (replace_existing_draft, replace_existing_artifacts, republish_in_moderation, update_existing_pr, cloudsmith.republish)
