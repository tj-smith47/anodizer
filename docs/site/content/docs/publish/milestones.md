+++
title = "Milestones"
description = "Automatically close milestones after a release"
weight = 89
template = "docs.html"
+++

Anodizer can automatically close milestones on GitHub, GitLab, or Gitea after a release completes.

## Classification

Manager — closes a milestone via the upstream forge API after a successful release. Required: false (no-op when `close: false`).

## Minimal config

```yaml
milestones:
  - close: true
```

## Full config reference

```yaml
milestones:
  - close: false                       # optional; only acts when true
    name_template: "{{ Tag }}"        # optional; milestone name to match (template)
    repo:                              # optional; override the repository
      owner: ""
      name: ""
    fail_on_error: false               # optional; make milestone errors fatal
```

## When the close runs

The close runs after the release's stages, once per real release. A nightly run, a snapshot run (`--snapshot`), `release --prepare` and any run that skips the `publish` stage (`--skip=publish`) close nothing. A nightly run prints `milestone close skipped — nightly run`; the others put `publish` in the run's skip set and print:

```text
skipped milestone close — implied by --skip=publish
```

## Authentication

Re-uses the release publisher's credentials. The same token used to create the GitHub/GitLab/Gitea release closes the milestone — no separate config field is needed.

## Time limits

Each milestone request (the listing and the close) waits at most 60 seconds for the forge to answer. A request that gets no answer is retried like any other network failure, under the top-level `retry:` policy, and when the retries run out the error follows `fail_on_error`: a warning by default, a failed release when it is `true`.

When the HTTP client or its runtime cannot be set up, that milestone fails the same way, and the next milestone tries the setup again.

## Common gotchas

- The milestone name template is rendered and matched against open milestones. A name mismatch silently no-ops.
- Repository is auto-detected from the first crate's release config (GitHub/GitLab/Gitea).
- Errors are logged as warnings by default; set `fail_on_error: true` to make them fatal.

### Provider-specific behavior

| Provider | How milestones are found | How they are closed |
|----------|--------------------------|---------------------|
| GitHub | Paginated listing (100/page), title match | PATCH `state: "closed"` |
| GitLab | API filter by title | PUT `state_event: "close"` |
| Gitea | API filter by name | PATCH `state: "closed"` |

## Custom milestone name

Match a milestone with a name different from the tag:

```yaml
milestones:
  - close: true
    name_template: "v{{ Version }}"
```

## Several tag families in one run

A workspace whose crates release under different tag families closes one
milestone per family whose tag HEAD carries. Each name is rendered with that
family's tag and version. With `name_template: "{{ Tag }}"` and HEAD tagged
`core-v0.11.1` and `operator-v0.11.0`, a release run closes the milestones
`core-v0.11.1` and `operator-v0.11.0`.

A single crate, a lockstep workspace, and a run of one selected crate render
the name once, from the run's own `Tag` and `Version`.

## Full example

```yaml
milestones:
  - close: true
    name_template: "{{ Tag }}"
    fail_on_error: true
```
