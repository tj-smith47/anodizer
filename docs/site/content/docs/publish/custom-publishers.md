+++
title = "Custom Publishers"
description = "Run arbitrary commands on release artifacts"
weight = 11
template = "docs.html"
+++

Custom publishers let you run any command on your release artifacts, enabling integration with tools and registries that anodizer doesn't natively support.

## Version form

**Version form:** the tag's version as written: a tag `v2024.01.15` sends `2024.01.15`.

## Classification

Depends on the command — anodizer cannot classify an arbitrary subprocess. If your command pushes to a remote service, the publisher is Assets, Manager, or Submitter depending on rollback behavior. Treat it as Submitter (no rollback) by default unless your `cmd` is provably idempotent and reversible.

## Minimal config

```yaml
publishers:
  - name: my-publisher
    cmd: ./scripts/publish.sh
    args: ["{{ ArtifactPath }}", "{{ Version }}"]
```

`cmd` and `args` render once per artifact, with that artifact's
`Os`, `Arch`, `Target` and `Abi` in scope. `{{ targetVariant . }}` is the
[target variant](@/docs/general/templates.md#target-variant) of the artifact:
its micro-architecture level when that is not the baseline, then its ABI.

```yaml
publishers:
  - name: upload-binaries
    cmd: ./scripts/upload.sh
    artifact_types: [binary]
    args: ["{{ ArtifactPath }}", "{{ Os }}_{{ Arch }}{{ targetVariant . }}"]   # linux_amd64_gnu, linux_amd64_musl, linux_amd64v3_gnu
```

## Full config reference

```yaml
publishers:
  - name: my-publisher              # required; logging identifier
    cmd: ./scripts/publish.sh       # required; command to execute
    args: []                        # optional; arguments (templates supported)
    ids: []                         # optional; only artifacts with these ids (an archive's is its archive entry's `id`, `default` when unset); checksums always pass
    artifact_types: []              # optional; binary | archive | checksum | package
    env: []                         # optional; KEY=value entries, rendered in order
    dir: ""                         # optional; working directory for cmd (template)
    checksum: false                 # optional; include checksum files
    signature: false                # optional; include signatures
    meta: false                     # optional; include dist/metadata.json
    extra_files: []                 # optional; extra files to publish (glob patterns)
    templated_extra_files: []       # optional; extra files rendered through templates first
    skip: false                     # optional; true, 1 or a template rendering either skips
    if: ""                          # optional; skip when the rendered value is false, 0, no or empty
```

```yaml
publishers:
  - name: mirror
    cmd: ./scripts/mirror.sh
    dir: "{{ .Env.MIRROR_DIR }}"
    env:
      - MIRROR_HOST=mirror.example.com
      - MIRROR_URL=https://{{ .Env.MIRROR_HOST }}/{{ Version }}   # reads the entry above
    args: ["{{ ArtifactPath }}", "{{ .Env.MIRROR_URL }}"]
    if: "{{ not IsSnapshot }}"
```

## Authentication

Not applicable to anodizer — credentials are the responsibility of the command you invoke. Anodizer's `user_command` constructor whitelists the env passed to subprocesses to prevent unintended credential leakage; you must explicitly pass any required env vars via the `env:` field.

## Common gotchas

- Custom publishers run sequentially in publisher order. Slow commands block the pipeline.
- `args` entries are template-rendered individually; quote them in YAML if they contain spaces.
- The env whitelist means most ambient credentials are NOT visible to the subprocess — declare every var you need via `env:`.
- `env:` entries render in order and each can read the ones above it through `.Env`; `cmd:`, `args:` and `dir:` can read the whole list (`args: ["--token={{ .Env.TOKEN }}"]`).
- `release --snapshot`, `release --prepare` and `--skip=publish` run no custom publisher; each puts `publish` in the run's skip set, and the run prints `skipped custom publishers — implied by --skip=publish`.
- `artifact_types` filters at dispatch time; if no artifacts match, the publisher is a no-op (no error).
- An empty, blank or template-emptied `cmd:` fails the run with `publisher "<name>": command is empty` as soon as the publisher matches an artifact — on a dry run too, so `anodizer release --dry-run` catches the typo (`--snapshot` skips the publish stage and runs no custom publisher). A publisher whose filters match nothing is still a clean skip.

## Artifact filters

```yaml
publishers:
  - name: upload-binaries
    cmd: ./scripts/upload.sh
    artifact_types: [binary]
    args: ["{{ ArtifactPath }}"]
```
