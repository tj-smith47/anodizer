+++
title = "Global Hooks"
description = "Run shell commands before, after, or either way around the release pipeline"
weight = 4
template = "docs.html"
+++

Hooks let you run arbitrary shell commands around the release pipeline — before
it starts, after it succeeds, after it fails, or on every path either way.

## Minimal config

```yaml
before:
  hooks:
    - "echo 'Starting release'"
    - "cargo fmt --check"

after:
  hooks:
    - "echo 'Release complete'"
    - "./scripts/notify.sh"

on_error:
  hooks:
    - "./scripts/notify-release-failed.sh"

always:
  hooks:
    - "./scripts/teardown-staging.sh"
```

## The lanes

| Block | Runs when | Ordering | `--skip` token |
|---|---|---|---|
| `before` | before any pipeline stage | first | `before` |
| `before_publish` | after the artifacts are built, before any publisher | mid-pipeline | `before-publish` |
| `after` | the pipeline finished **successfully** | after the pipeline | `after` |
| `on_error` | the pipeline **failed** at any stage | after the failure | `on-error` |
| `always` | **every** terminal path, success or failure | **last**, after `after` / `on_error` | `always` |

The four outer lanes map onto `try` / `else` / `catch` / `finally`:

```yaml
before:   { hooks: ["./stage-secrets.sh"] }    # try
after:    { hooks: ["./notify.sh ok"] }        # success only
on_error: { hooks: ["./notify.sh failed"] }    # failure only
always:   { hooks: ["./teardown-staging.sh"] } # finally — both, runs last
```

## Lanes per command

| Lane | `anodizer release` | `anodizer build` | `anodizer publish` |
|---|---|---|---|
| `before` | ✅ | ✅ | — |
| `before_publish` | ✅ | — | ✅ |
| `after` | ✅ | ✅ | — |
| `on_error` | ✅ | — | — |
| `always` | ✅ | ✅ | — |

`anodizer build` opens the same bracket `release` does, so state a `before`
hook stages has a teardown lane on the command that staged it:

```
$ anodizer build
   • ran before hook: ./stage-staging.sh
   • built myapp/myapp for x86_64-unknown-linux-gnu
   • ran after hook: ./notify.sh built
   • build complete
   • ran always hook: ./teardown-staging.sh
```

`on_error` stays release-only on purpose: it is the release-failed
notification lane, and a local build failure is not a failed release. A
failed `anodizer build` still reaches `always` with `$ANODIZER_SUCCESS=false`,
which is where build teardown belongs.

Every other command (`publish`, `announce`, `check`, `tag`, ...) runs no root
lane at all — `publish` runs only the mid-pipeline `before_publish` hooks.

## Lane suppression with `--skip`

Every root lane has a `--skip` token, and `release` and `build` accept the
same four, so one skip list works on whichever command a job runs:

```bash
anodizer release --skip=on-error       # ship without the failure notifier
anodizer build   --skip=before,always  # no staging, no teardown
```

The token is the block name in kebab-case, so `on_error:` is `--skip=on-error`
(the same shape `before_publish:` → `--skip=before-publish` uses). An
unrecognized token is a hard usage error listing the valid set — a `--skip`
value is never accepted and silently ignored:

```
$ anodizer build --skip=post-hooks
       Error 1 invalid --skip value: post-hooks. Valid options: before, after, always, on-error, validate, sign, notarize
```

One token covers every scope the lane fires in: `--skip=before` suppresses
the root `before:` block AND every `crates[].before:` block, and
`--skip=on-error` suppresses the root `on_error:` block AND every
`publish.on_error:` block.

`--skip=always` is deliberate. `always` is the run's
`finally`, but `--skip=before` already suppresses the lane it pairs with, and
a teardown hook firing against state nothing staged is the incoherent half of
that pair. The cost is the obvious one: **teardown does not run**, so
anything the run staged stays staged.

`anodizer build` has no `on_error:` lane, so `build --skip=on-error` is
accepted with nothing to suppress. The token stays in build's vocabulary so a
caller's single skip list does not have to vary by command.

## Behavior

- **`before` hooks** run before any pipeline stage executes
- **`after` hooks** run after all pipeline stages complete successfully.
  A failed run never reaches them
- **`before_publish` hooks** run after build / archive / sign / sbom /
  checksum complete but before any publisher dispatches. They fire **once
  per matching artifact** by default (with `{{ ArtifactName }}` /
  `$ANODIZER_ARTIFACT` bound), or **once** with run-level vars when
  `run_once: true` — see [Before-Publish Hooks](@/docs/publish/before-publish.md)
  for the full reference
- **`on_error` hooks** run when the pipeline fails at **any** stage
  (build, sign, package, publish, ...). The failure context is exported as
  environment variables — `$ANODIZER_ERROR` (the pipeline error),
  `$ANODIZER_ROLLED_BACK` (always `false`; a release run never withdraws
  anything on its own — withdrawal is `anodizer tag rollback`),
  `$ANODIZER_VERSION`, `$ANODIZER_TAG` — and as template vars
  (`{{ .Error }}`, `{{ .RolledBack }}`). Read the error via the env var to
  stay shell-injection-safe; template interpolation puts its text into the
  command line. An `on_error`
  hook's own failure is logged and never masks the pipeline error
- **`always` hooks** run **last on every terminal path** — after `after` on
  a successful run, after `on_error` on a failed one, and also when a
  `before` hook failed before the pipeline ever started, which is the one
  exit neither of the other two reaches. Use them for teardown that has to
  happen either way: removing a staging directory, releasing a lock,
  stopping a sidecar container. The outcome is exported as
  `$ANODIZER_SUCCESS` (`true` / `false`), `$ANODIZER_ERROR` (empty on
  success), `$ANODIZER_VERSION`, `$ANODIZER_TAG` — and as template vars
  (`{{ .Success }}`, `{{ .Error }}`). `{{ .Success }}` is a real boolean, so
  `{% if Success %}` branches correctly
- Each hook runs through a shell: `sh`, or `cmd.exe` on a Windows host
  without `sh`. A shell is what makes redirects (`> out.txt`), pipes,
  multi-line scripts and the `$ANODIZER_*` variables work, and a plain
  single command written for GoReleaser (`make dist`, `go generate ./...`)
  runs unchanged.

  | Host | Shell | A `cmd` of several lines |
  |---|---|---|
  | Linux, macOS | `sh -c "<command>"` | every line runs; the exit status is the last line's |
  | Windows with `sh` on `PATH` (Git for Windows, MSYS2, Cygwin; GitHub's Windows runners have it) | `sh -c "<command>"` | every line runs; the exit status is the last line's |
  | Windows without `sh` | `cmd.exe /d /s /c "<command>"` for a one-line `cmd`; for several lines, `cmd.exe /d /s /c` running the command written to a temporary `.cmd` file, deleted after the hook | every line runs as a batch file line; the exit status is the last command's, or the one `exit /b N` gives (a bare `exit` is the next paragraph) |

  The hook's own `env:` `PATH` is searched for `sh` first. On a Windows host
  without `sh`, write the command for `cmd.exe`, or start PowerShell from it:

  ```yaml
  before:
    hooks:
      - cmd: powershell -NoProfile -Command "New-Item -ItemType Directory -Force -Path dist/extra"
  ```

  `cmd.exe` reads a command differently from `sh`:

  | Under `cmd.exe` | Means |
  |---|---|
  | `'single quotes'` | no quoting; the quotes are passed on as text. Quote with `"` |
  | `%NAME%` | the variable's value, put into the line before it is parsed. How an unset variable and any other `%` read depends on the number of lines, in the next table |
  | `$NAME` | the text `$NAME`; nothing is expanded |
  | `^` | escapes the next character |
  | `&`, `\|`, `<`, `>` outside `"…"` | command separators and redirects |

  A one-line `cmd` runs on `cmd.exe`'s command line; a `cmd` of several
  lines runs as a batch file, and a batch file reads `%` differently. Blank
  lines before the first command and after the last do not count, so
  `echo done` followed by an empty line (a YAML `|+` block) is one line; a
  blank line between two commands makes it several:

  | Written | One line (command line) | Several lines (batch file) |
  |---|---|---|
  | `%NAME%`, set | the value | the value |
  | `%NAME%`, unset | `%NAME%`, as written | empty |
  | `%%` | `%%`, as written | one `%` |
  | `%20`, `%1`…`%9`, `%*`, `%~dp0` | as written | the batch file's arguments: empty, or for `%~…` the temporary file's own path |
  | a lone `%` (`50% done`) | as written | dropped |
  | non-ASCII text (`C:\Users\José`) | as written | as written: the file is UTF-8 and runs under code page 65001, and the console's code page is put back when the last such hook running on that console ends (in any anodizer process on it), however it exits, and when Ctrl+C, Ctrl+Break or `--timeout` stops anodizer |

  To share the console's code page between anodizer processes, anodizer
  keeps a small record per console under
  `%LOCALAPPDATA%\anodizer\console-pages` while such a hook runs; the last
  process to leave removes it, and a later run removes the record of a
  console that has closed.

  In a hook of several lines, write every literal `%` as `%%`: a URL escape
  (`curl "https://example.com/x?q=a%%20b"`) or a percentage
  (`echo 50%% done`). `exit /b N` and `exit N` both end the hook with status
  `N`. A bare `exit` ends it with `%ERRORLEVEL%`, which a failed command
  sets and `echo` does not reset, so these lines end with status 1; write
  `exit /b 0` to end with success after a failure the hook recovered from:

  ```yaml
  before:
    hooks:
      - cmd: |
          dir missing-file >nul 2>&1
          echo carrying on
          exit
  ```

  Pressing Ctrl+C
  while such a hook runs at an interactive console can show
  `Terminate batch job (Y/N)?`; a one-line hook never asks.

  Because `%NAME%` becomes part of the command line, `%ANODIZER_ERROR%` lets
  error text run as a command. Read text anodizer does not control inside
  PowerShell; [Release resilience](@/docs/advanced/release-resilience.md) gives
  the command.
- A hook that leaves a background process running (`./sidecar.sh &`, a
  daemon it launches) does not hold the run: anodizer stops reading the
  hook's output 5 seconds after its shell exits, keeps the output read so
  far, uses the shell's own exit status, and prints `stopped using the pipes
  of <label> 5s after it exited: a process it started still holds them`
  under `-v`. Redirect the background process's output (`>/dev/null 2>&1`)
  to keep that wait out of the run. The same window applies to every tool
  anodizer runs. On Windows, a stdin payload the leftover process never
  reads keeps its pipe open until that process reads or exits
- When `--timeout` expires while a hook runs, anodizer ends the hook and
  the processes it started, puts the console's code page back on Windows,
  and exits with status 124. A `SIGTERM` or Ctrl+C sent to anodizer ends
  them the same way before anodizer exits. The same holds for every tool
  anodizer runs (`cargo`, `docker`, `git`, a signing tool). On Linux and
  macOS the hook runs in a process group of its own, which gets `SIGTERM`;
  while anodizer is the foreground job of a terminal (and `CI` is unset or
  blank) the hook stays in
  anodizer's group instead, so a hook can still read a passphrase from the
  terminal, and anodizer sends `SIGTERM` to the hook and every process
  below it. On Windows the hook's whole process tree is ended.
  A process the hook leaves running in the background (`./sidecar.sh &`)
  is ended this way while anodizer still waits on the hook: on Linux and
  macOS, until the hook's shell exits and for up to 5 seconds more while
  that process holds the hook's output. While anodizer is the foreground
  job of a terminal outside CI, and on Windows, it is ended only until the hook's
  shell exits. After that, anodizer does not end it
- If any `before` or `before_publish` hook fails (non-zero exit), the
  pipeline aborts before any subsequent stage runs
- Hooks are skipped in `--dry-run` mode (logged but not executed)
- Environment variables from the `env` config section are available to hooks
- A hook's own `env:` entries render in order, and each entry can read the
  ones above it through `.Env`; `cmd:` and `dir:` read the whole list. The
  `if:` gate is evaluated before the env renders and does not see it

```yaml
before:
  hooks:
    - cmd: "./scripts/stage.sh {{ .Env.STAGE_DIR }}"
      dir: "{{ .Env.WORK }}"
      env:
        - "WORK=/srv/build"
        - "STAGE_DIR={{ .Env.WORK }}/stage-{{ .Version }}"
```

The same in-order rendering holds for the top-level `env:` list and for the
`env:` of `signs:`, `docker_signs:`, `sboms:` and custom `publishers:`
entries. A custom publisher's `cmd`, `args` and `dir` and an SBOM tool's
`args` read the entries of their own `env:`.

## Time limit

Each hook runs under a time limit of 30 minutes. A hook still running at
its limit is ended with every process it started, and the run fails with
one line naming the key that raises it:

```text
Error before hook (through sh -c): ./scripts/stage.sh: running the hook did not finish within 30m and was killed; raise before.hooks[0].timeout if it needs longer (a step that holds the CPU until the job's time limit can get the account's GitHub Actions disabled)
```

30 minutes covers a hook that builds the project from a cold cache (a
`cargo run --release` that writes man pages) and stays under the
360-minute default job limit of a GitHub-hosted runner, and under a
60-minute `timeout-minutes`. A hook that needs longer sets
`timeout:` in the structured form; a plain-string hook takes the default:

```yaml
before:
  hooks:
    - cargo test --workspace            # 30m
    - cmd: ./scripts/build-docs.sh
      timeout: 1h                       # humantime: 90s, 45m, 2h
```

`timeout: 0s` is refused when the config loads. The limit applies to
every hook list:

- `before.hooks` and `after.hooks`, at the top level and in a crate
- `always.hooks` and `on_error.hooks`
- `before_publish.hooks`, at the top level and in a crate
- `builds[i].hooks.pre` and `builds[i].hooks.post`, also under `defaults.builds`
- `universal_binaries[i].hooks.pre` and `universal_binaries[i].hooks.post`
- `archives[i].hooks.before` and `archives[i].hooks.after`, also under `defaults.archives`
- `msis[i].hooks.pre` and `msis[i].hooks.post`, also under `defaults.msis`
- `dockers_v2[i].hooks.pre` and `dockers_v2[i].hooks.post`, also under `defaults.dockers_v2`
- `publish.on_error` and `publish.on_rollback`, in a crate and under `defaults.publish`
- `tag.tag_pre_hooks` and `tag.tag_post_hooks`, the hooks of `anodizer tag`

A block written with the older `post:` list in place of `hooks:` is
covered the same way.

In a run that holds the terminal (an interactive shell), hooks run without
the limit, so a hook can read a passphrase from the terminal; you end it
with Ctrl+C. The release's own `--timeout` still applies on top. A run with
`CI` set to any value that is not blank, `false` or `0` (GitHub Actions and GitLab set
`true`; `false` and `0` mark a run that is not a CI one) keeps the limit even when it holds a
terminal, which is how a self-hosted runner started by hand from a shell
runs its jobs. A hook killed there ends its line with `(CI is set, so the
limit applies at a terminal too)`.

## `always` and multi-host releases

`always` fires **once per invocation**, pairing 1:1 with `before`. A split
fan-out is several invocations, so both blocks run on each of them:

```
release --split   (shard 1)   before → build            → always
release --split   (shard 2)   before → build            → always
release --merge               before → post-build → after → always
```

`after` is the exception: it fires only on the merge, because the shard leg
stops at the build stage and never reaches the post-pipeline tail. That is
exactly why teardown belongs in `always` — a shard that staged something in
`before` gets to clean it up.

## Root hooks in a workspace

The four root blocks are one **global** lane. Each fires **at most once per
invocation**, however many crates it covers, including a publish-only run
(`anodizer release --publish-only`, over one dist or a `dist/<crate>/` tree
per crate), where the root `after` block fires once, after the last crate.
A publish-only run builds nothing, so the root `before` block, which stages
build inputs, does not fire there.

Per-crate hooks are a separate setting with per-crate cardinality:

```yaml
after:                              # once per release, on the run that publishes the GitHub release, after the last crate
  hooks: ["./notify.sh released"]

crates:
  - name: core
    after:                          # once per crate, inside core's scope
      hooks: ["./post-core.sh"]
  - name: cli
    after:
      hooks: ["./post-cli.sh"]
```

```
release --publish-only   [core → post-core.sh] → [cli → post-cli.sh]
                         → notify.sh released → always
```

A crate's own `before` and `after` blocks run where the root blocks run.
A `before` lane fires on every invocation that builds; an `after` lane fires
once per release, on the run that publishes the GitHub release, after every
crate that run publishes, after the custom publishers and the milestone
close, and after the required-publisher check. A publish-only run builds nothing, so
it runs no `before` lane; a flat dist fires the `after` block of each crate
whose artifacts it carries, and a `dist/<crate>/` tree fires each crate's
once every crate's pass is through.

## Where each lane runs

| Run | root `before` | crate `before` | crate `after` | root `after` |
|---|---|---|---|---|
| `release` | ✅ | ✅ | ✅ | ✅ |
| `release --snapshot` | ✅ | ✅ | ✅ | ✅ |
| `release --crate a`, `--workspace w` (a shared tag whose owner the run does not carry) | ✅ | ✅ | ✅ | — |
| `release --split` (each shard) | ✅ | ✅ | — | — |
| `release --merge` | ✅ | ✅ | ✅ | ✅ |
| `release --prepare` | ✅ | ✅ | — | — |
| `release --publish-only` (flat dist or `dist/<crate>/`) | — | — | ✅ | ✅ |
| `release --publish-only --publishers npm,pypi,cargo` | — | — | — | — |
| `release --skip=release` (a crate has a GitHub release) | ✅ | ✅ | — | — |
| `release --skip=release` (no crate has a GitHub release) | ✅ | ✅ | ✅ | ✅ |
| `release --announce-only` | — | — | ✅ | ✅ |
| `check determinism` (each rebuild) | ✅ | ✅ | — | — |
| `build` | ✅ | ✅ | ✅ | ✅ |
| `continue` (no `--merge`), `publish` | — | — | — | — |
| `continue --merge` | ✅ | ✅ | ✅ | ✅ |

Three kinds of run fire no `after` lane. Each prints one line saying why,
when the run has an `after` hook (the root block, or the block of a crate
the run selected).

A `--prepare` run publishes nothing; the `--publish-only` run of its dist
fires the lanes:

```
skipped after hooks — a --prepare run publishes nothing, so it fires none
```

A run limited by `--publishers` fires none, unless the list holds
github-release and a crate it carries has a GitHub release:

```
skipped after hooks — a run limited by --publishers fires none
```

A run that leaves github-release out (`--skip=release`,
`--skip=github-release`, a `--publishers` list without it) while a crate it
carries has a GitHub release another run would publish leaves the lanes to
that run:

```
skipped after hooks — this run does not run github-release; the run that does fires them
```

Every other run fires its `after` lanes once, at its end. When no crate of
the run has a GitHub release that any run would publish (no `release:`
block, a `release.skip` that is true, or a workspace whose `skip:` lists
`release` or `github-release`), that is the run without `--publishers`.

The root `after` lane fires once per tag. Crates under one tag (a lockstep
workspace, a `workspaces:` group) released in separate `--crate` or
`--workspace` runs are one release, and so is the `--publish-only` run of a
dist one of those runs wrote. The crate that owns the tag is the first crate
under it with a GitHub release. The run that carries the owner fires the
root lane: the run that selected it, or one whose GitHub release of the owner
is published by this run, even when the owner builds nothing into the dist.
Every other run of the split fires its own crates' lanes and names that run.
When only `b` has a GitHub release, `release --crate a` fires `a`'s `after`
lane and `release --crate b` fires `b`'s lane and the root's:

```
skipped root after hooks — the run that carries crate 'b' fires them
```

A tag with no GitHub release among its crates has no owner, so each `--crate` or `--workspace` run of it fires the root lane; to fire it once, pass `--skip=after` to every run but one.

Crates on their own tag families are separate releases, so each
crate's run fires the root lane. `release --all` selects every crate under the
tag of a changed crate, so one run carries the whole tag.

A project with no `release:` block whose every leg is a `--publishers` run fires no `after` lane on any leg; run one leg with `--skip=<the other legs' publishers>` in place of `--publishers`, and that leg fires them at its end.

The `after` lanes fire on the leg that publishes the GitHub release. In a release split across legs, that is before any publisher a later leg runs: anodizer's own release workflow fires them on its publish job, before the job that publishes to npm, PyPI and crates.io.

So a release split across CI jobs fires each `after` lane once. A custom publisher, a milestone close or
a required publisher that fails ends the run before its `after` lanes. A
crate's `after` hook that fails does not stop another crate's: every
crate's `after` block runs, the run fails naming each crate whose hooks
failed, and the root `after` block does not run.

A `before` lane stages the build's inputs, so it fires on every invocation
that builds: each rebuild of the determinism harness, each split shard and
the merge. The CI flow (`check determinism --preserve-dist` on four
shards, two rebuilds each, then `release --publish-only`) runs each
`before` lane eight times and each `after` lane once:

```
check determinism --preserve-dist   root before → [a before] → [b before] → build   (each rebuild)
release --publish-only              publish → [a after] → [b after] → root after
```

`anodizer continue` (without `--merge`) and `anodizer publish` publish an
already prepared dist and run no hook lane, as `goreleaser continue --merge`
runs none; `release --publish-only` is the resume that fires the `after`
lanes. `anodizer continue --merge` runs the merge, and fires what
`release --merge` fires.

A per-crate block renders against that crate's own `{{ Version }}` /
`{{ Tag }}`. A root block renders in the scope of one crate. With one tag
(a single crate, a lockstep workspace) that is the run's tag. With several
tag families it is a crate this run released:

1. the release owner, the first crate with a `release:` block, as the
   source archive and the other repository-level artifacts use, when the
   run released it;
2. else the first released crate with a `release:` block;
3. else the first released crate.

A crate whose release the run skips (its `release.skip`, or a workspace
`skip:` naming `release`) is not one of them. `{{ ProjectName }}` stays the
project's name in every case, and `{{ ReleaseURL }}` is the chosen crate's
release URL, or empty when it has none. A run that released no crate renders
against the run's own variables, with `{{ ReleaseURL }}` empty. Whichever
crate the run lists first, the owner's tag is the one reported:

```yaml
after:
  hooks: ["echo released {{ Tag }}"]

crates:
  - name: core                        # no release: block
    tag_template: "core-v{{ Version }}"
  - name: cli
    tag_template: "cli-v{{ Version }}"
    release: { github: { owner: me, name: mono } }
```

```
release at core-v1.0.0 and cli-v2.0.0   after → echo released cli-v2.0.0
```

GoReleaser runs one project per invocation, so its hooks always see that
project's tag; anodizer's choice gives a run of several families the same
answer. When the owner's tag is not a version, the lane renders against the
run's own variables and warns once.

## A failing `always` hook

| Run outcome | A failing `always` hook does |
|---|---|
| failed | log a warning; the run still exits with the **original** pipeline error |
| succeeded | fail the run (nothing to mask — same contract as `after`) |

The operator always sees what actually broke the release; a broken teardown
script can never overwrite that diagnosis.

## Back-compat alias: `post:`

Older anodizer configs use `after.post:` where newer ones use `after.hooks:`. The
old spelling is still accepted (folded into `hooks:` at parse time with
a deprecation warning) so existing configs keep working; new configs
should use `hooks:` in every block.

## Use cases

- Pre-flight checks: `cargo fmt --check`, `cargo clippy`
- Post-release notifications: Slack webhooks, deployment triggers
- Artifact post-processing: signing, uploading to additional locations
