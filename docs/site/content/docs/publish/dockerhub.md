+++
title = "Docker Hub"
description = "Sync descriptions to Docker Hub repositories"
weight = 83
template = "docs.html"
+++

Anodizer can sync short and full descriptions to your Docker Hub repositories. This does not build or push images; it updates the repository metadata that appears on the Docker Hub page.

## Version form

**Version form:** none: this publisher sends no version to the registry.

## Classification

| Group | Required (default) | Rollback | Token scope |
|---|---|---|---|
| Assets | false | PATCH the description recorded before the release back; a repository deleted since counts as restored when a GET with the same token answers 404 and the repository was public: as a GET with the rollback token reads `is_private` before the PATCH, else as the release recorded it (its `is_private`, read by the GET before the release's PATCH). Docker Hub answers 404 for a private repository the token cannot see too, so a 404 on a repository private by either answer, or on a record written before anodizer kept the visibility, is absence unproven. A repository recorded public and made private since, which the rollback token cannot read, is read by its recorded visibility and counted gone, since a 404 from a token that cannot see it looks the same as a deleted one. A target recorded with no earlier description is `left-in-place-by-design` | `DOCKER_TOKEN write` |

See [Release resilience](@/docs/advanced/release-resilience.md) for the full classification table and the Submitter gate semantics.

## The `required:` field

Default: **`false`** — a Docker Hub description sync failure is logged but does not fail the release.

Set `required: true` to make the release exit non-zero if this publisher fails:

```yaml
dockerhub:
  - username: myuser
    images:
      - myorg/myapp
    required: true
```

See [Publish overview — the `required:` field](@/docs/publish/_index.md) for the full semantics.

## Minimal config

```yaml
dockerhub:
  - username: myuser
    images:
      - myorg/myapp
    description: "A fast CLI tool"
```

## Full config reference

```yaml
dockerhub:
  - username: myuser                 # required
    secret_name: DOCKER_PASSWORD     # optional; env var for the password
    images:                          # optional; repo names to update
      - myorg/myapp
    description: ""                  # optional; short description (max 100 chars)
    full_description:                # optional; long description source
      from_file:
        path: README.md              # local file path
      # or:
      # from_url:
      #   url: "https://..."
      #   headers:
      #     Authorization: "token {{ Env.GITHUB_TOKEN }}"
    skip: false                      # optional; skip this entry
```

## Authentication

| Variable | Description |
|----------|-------------|
| `DOCKER_PASSWORD` | Docker Hub password (or custom name via `secret_name`) |

## Common gotchas

- **Description only**: this publisher updates repository metadata (short and full description) only. It does not build or push Docker images. Use the [Docker packages stage](@/docs/packages/docker.md) for image builds.
- **Short description limit**: Docker Hub truncates short descriptions to 100 characters. Anodizer emits a warning when the configured value exceeds this limit.
- **`from_file` precedence**: when both `from_file` and `from_url` are set on `full_description`, `from_file` wins.

## Docker Hub config fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `username` | string | **required** | Docker Hub username |
| `secret_name` | string | `DOCKER_PASSWORD` | Environment variable name for the password |
| `images` | list | none | Docker Hub repository names to update |
| `description` | string | `""` | Short description (max 100 characters) |
| `full_description` | object | none | Full description source (see below) |
| `skip` | string/bool | none | Skip this config (bool or template) |

### Full description sources

The `full_description` field supports loading content from a file or URL:

From a local file:

```yaml
dockerhub:
  - username: myuser
    images: [myorg/myapp]
    full_description:
      from_file:
        path: README.md
```

From a URL:

```yaml
dockerhub:
  - username: myuser
    images: [myorg/myapp]
    full_description:
      from_url:
        url: "https://raw.githubusercontent.com/myorg/myapp/main/README.md"
        headers:
          Authorization: "token {{ Env.GITHUB_TOKEN }}"
```

| Source | Fields |
|--------|--------|
| `from_file` | `path` — local file path |
| `from_url` | `url` — HTTP URL; `headers` — optional HTTP headers |

## Behavior

- Authenticates via Docker Hub API (`hub.docker.com/v2/users/login/`)
- PATCHes each repository with the description fields
- Short descriptions longer than 100 characters trigger a warning (Docker Hub truncates)
- `from_file` takes precedence over `from_url` when both are set
- Skips the PATCH when both `description` and `full_description` are empty

## Full example

```yaml
dockerhub:
  - username: myuser
    images:
      - myorg/myapp
      - myorg/myapp-server
    description: "A fast CLI tool for data processing"
    full_description:
      from_file:
        path: README.md
```
