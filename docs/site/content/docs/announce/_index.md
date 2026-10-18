+++
title = "Announce"
weight = 70
sort_by = "weight"
template = "section.html"
+++

Announcers tell people about a release, so a run that releases nothing sends
nothing. That holds in every config mode: one crate, crates sharing one
version, and crates tagged on their own cadence. A crate is released in a run
unless the run skips the release (`--skip=release`, `--skip=github-release`,
or a `--publishers` list without `github-release`), the crate's
`release.skip` is true, or its workspace's `skip:` lists `release`. When no
crate with a `release:` block is released, the pre-publish check and the
announce stage print one line and send nothing:

```text
skipped announce — no crate was released in this run
```

A config with no `release:` block still announces, since its release is made
somewhere else. Crates tagged on their own cadence announce each released
crate under its own tag. `--skip=announce` and `--skip=publish` skip
announce whatever was released.

A release split across CI jobs (one publishing to GitHub, one publishing
through OIDC with `--publishers npm,pypi,cargo`) announces once. Announce runs from the leg that runs github-release; a leg that deselects github-release announces nothing and verify-release still verifies the release the other leg made.
