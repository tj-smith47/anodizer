+++
title = "Iru Custom Apps"
description = "Upload macOS packages, disk images and zips to an Iru (Kandji) library as Custom Apps"
weight = 90
template = "docs.html"
+++

Anodizer uploads macOS `.pkg`, `.dmg` and `.zip` artifacts to an [Iru](https://www.iru.com/) library as Custom Apps, so the Macs Iru manages install the new release. Iru is the new name of Kandji; the API still answers on `kandji.io` hosts. Configured under a top-level `iru:` key.

For each artifact anodizer asks Iru for an upload location, sends the file there, and then either creates a Custom App library item or points an existing one at the new file.

## Version form

**Version form:** none: this publisher sends no version to the registry.

## Classification

| Group | Required (default) | Rollback | Token scope |
|---|---|---|---|
| Manager | true | a created Custom App is deleted; an updated one is pointed back at the file it held before | `IRU_API_TOKEN` with Upload Custom App, plus Create Custom App (create) or Update Custom App (update); rollback of a create also needs permission to delete Custom Apps |

See [Release resilience](@/docs/advanced/release-resilience.md) for the full classification table and the Manager rollback semantics.

## Minimal config

```yaml
iru:
  url: "https://acme.api.kandji.io"
```

With `IRU_API_TOKEN` set, this creates one Custom App named after the project for every macOS `.pkg`, `.dmg` or `.zip` artifact of the release. Leaving `url` unset (or empty) turns the publisher off.

The API URL is your tenant's:

| Region | URL |
|---|---|
| US | `https://SubDomain.api.kandji.io` |
| EU | `https://SubDomain.api.eu.kandji.io` |

## Create or update

Without `library_item_id`, every selected artifact becomes a new Custom App:

```yaml
iru:
  url: "https://acme.api.kandji.io"
  name: "MyApp {{ Version }}"
  ids: [macos-pkg]
  install_enforcement: continuously_enforce
  audit_script: |
    #!/bin/zsh
    [[ -d /Applications/MyApp.app ]]
  show_in_self_service: true
  self_service_category_id: "6f1e2a7c-0b4d-4e55-9a0e-3c1b2d4e5f60"
```

With `library_item_id`, the run points that Custom App at the new file, and the devices it is assigned to pick the release up:

```yaml
iru:
  url: "https://acme.api.kandji.io"
  library_item_id: "{{ Env.IRU_ITEM_ID }}"
  ids: [macos-universal-zip]
  unzip_location: /Applications
```

A Custom App holds one file, so an update needs exactly one artifact. When `ids` leaves more than one, the run stops before any upload with:

```text
library_item_id is set, but 2 artifacts matched: a Custom App holds a single file, so use iru.ids to select one artifact, or build a universal binary
```

An update sends `file_key` and only the fields the config sets. `name` is sent only when `iru.name` is set, so an update with no `name` keeps the name the Custom App already has.

## Artifact selection

The publisher takes archives, uploadable binaries, universal binaries, disk images and macOS packages built for a `darwin` target, filtered by `ids` when set. Artifacts for other platforms are ignored. When nothing is left the publisher is skipped with one of:

```text
skipped iru — no artifacts found matching the given filters
skipped iru — no macOS artifacts found matching the given filters
```

When `install_type` is unset, a create derives it from each file's extension:

| Extension | `install_type` |
|---|---|
| `.pkg` | `package` |
| `.dmg` | `image` |
| `.zip` | `zip` |

A file with none of these extensions stops the run (`artifact "myapp.tar.gz" is not a Custom App file: use iru.ids to select only .dmg, .pkg, .zip artifacts`). When `install_type` is set, every artifact must carry its extension (`artifact "myapp.dmg" is not compatible with install_type package: use iru.ids to select only .pkg artifacts`). Both checks run on every artifact before the first upload.

In a workspace whose crates tag their own versions, each artifact's `name` renders in its own crate's scope, so `{{ Version }}` is that crate's version. A single crate and a lockstep workspace render every name at the release version.

## Fields

| Field | Type | Default | Description |
|---|---|---|---|
| `url` | `string` | (unset — publisher off) | Iru API URL. Templated; a trailing `/` is removed. |
| `name` | `string` | `{{ ProjectName }}` | Custom App name. Templated per artifact, with `ArtifactName`, `ArtifactExt`, `ArtifactID`, `Os` and `Arch` available. |
| `ids` | `list of string` | (all) | Artifact IDs to upload. |
| `api_token` | `string` | `$IRU_API_TOKEN` | API token. Templated. |
| `library_item_id` | `string` | (unset — create) | Custom App to update. Templated; a template that renders empty is an error. |
| `install_type` | `package`, `zip` or `image` | derived from the extension on create; not sent on update | How Iru installs the file. |
| `install_enforcement` | `install_once`, `continuously_enforce` or `no_enforcement` | `install_once` on create; not sent on update | When Iru installs the app. |
| `unzip_location` | `string` | (not sent) | Where a zip is unpacked. Required when the type is `zip`. |
| `audit_script` | `string` | (not sent) | Script that tells Iru whether the app is installed. Required for `continuously_enforce`. Sent as written. |
| `preinstall_script` | `string` | (not sent) | Script run before the install. Sent as written. |
| `postinstall_script` | `string` | (not sent) | Script run after the install. Sent as written. |
| `show_in_self_service` | `bool` | (not sent) | List the app in Self Service. |
| `self_service_category_id` | `string` | (not sent) | Self Service category. Templated. Required when `show_in_self_service` is `true`. |
| `self_service_recommended` | `bool` | (not sent) | Mark the app as recommended in Self Service. |
| `active` | `bool` | (not sent) | Whether the library item is active. |
| `restart` | `bool` | (not sent) | Restart the Mac after the install. |
| `skip` | `bool` or template | `false` | Skip the publisher. `disable` is accepted as another spelling. |
| `if` | template | (unset — always runs) | Run only when the template renders true. An absent, empty or blank `if` runs. |
| `required` | `bool` | `true` | Fail the release when this publisher fails. |
| `retain_on_rollback` | `bool` | `false` | Leave the Custom Apps in place when the release rolls back. |

Every field in the table above, from `api_token` to `retain_on_rollback`:

```yaml
iru:
  url: "https://acme.api.kandji.io"
  name: "MyApp {{ Version }}"
  ids: [macos-universal-zip]
  api_token: "{{ Env.KANDJI_TOKEN }}"
  library_item_id: "{{ Env.IRU_ITEM_ID }}"
  install_type: zip
  install_enforcement: continuously_enforce
  unzip_location: /Applications
  audit_script: |
    #!/bin/zsh
    [[ -d /Applications/MyApp.app ]]
  preinstall_script: |
    #!/bin/zsh
    pkill -x MyApp || true
  postinstall_script: |
    #!/bin/zsh
    open -a MyApp
  show_in_self_service: true
  self_service_category_id: "6f1e2a7c-0b4d-4e55-9a0e-3c1b2d4e5f60"
  self_service_recommended: true
  active: true
  restart: false
  skip: "{{ IsSnapshot }}"
  if: "{{ Env.PUBLISH_TO_IRU }}"
  required: false
  retain_on_rollback: true
```

Each field from `unzip_location` to `restart` has three states. Left out, it is not sent and the Custom App keeps its value. Set, its value is sent, a bool as `true` or `false`. A string set to `""` sends an empty value, which clears it on the Custom App:

```yaml
iru:
  url: "https://acme.api.kandji.io"
  library_item_id: "{{ Env.IRU_ITEM_ID }}"
  preinstall_script: ""     # clears the pre-install script on the Custom App
  restart: false            # sent as "false"
```

## Validation

These rules are checked when the config loads and again per artifact before anything is uploaded. On a create, a field left out counts as empty or `false`. On an update only a conflict inside the config is reported, since the other value may already be on the Custom App.

| Condition | Error |
|---|---|
| `install_type` outside the three values | `invalid install_type: msi`, when the config loads |
| `install_enforcement` outside the three values | `invalid install_enforcement: always`, when the config loads |
| type `zip`, `unzip_location` empty | `install_type is zip, but unzip_location is not set` |
| `unzip_location` set, type not `zip` | `unzip_location is set, but install_type is package instead of zip` |
| `continuously_enforce`, `audit_script` empty | `install_enforcement is continuously_enforce, but audit_script is not set` |
| `audit_script` set, other enforcement | `audit_script is set, but install_enforcement is install_once instead of continuously_enforce` |
| `no_enforcement`, `show_in_self_service` false | `install_enforcement is no_enforcement, but show_in_self_service is not enabled` |
| `self_service_recommended` true, `show_in_self_service` false | `self_service_recommended is enabled, but show_in_self_service is not enabled` |
| `show_in_self_service` true, category empty | `show_in_self_service is enabled, but self_service_category_id is not set` |
| category set, `show_in_self_service` false | `self_service_category_id is set, but show_in_self_service is not enabled` |

`anodizer check config` prints the same text with an `iru:` prefix.

## Authentication

The token is read in this order:

1. `iru.api_token`, rendered as a template and trimmed;
2. `$IRU_API_TOKEN`, trimmed.

A value that is blank counts as unset, so the next source is tried. With neither set the run stops with `missing API token: set iru.api_token or the $IRU_API_TOKEN environment variable`. A dry run does not need the token.

The token needs these permissions:

| Permission | Needed for |
|---|---|
| Upload Custom App | every run |
| Create Custom App | a create (no `library_item_id`) |
| Update Custom App | an update, and the rollback of an update |
| deleting Custom Apps | the rollback of a create |

The token is sent only to the API URL. The Custom App listing is read page by page through the `next` link Iru returns; a link to another scheme, host or port, or one carrying a user name or password, stops the listing before the token is sent there. A relative link is read against the listing page that holds it. A link back to a page already read, or a listing longer than 1000 pages, stops it too. The already-published check then answers "unknown" and warns with the reason.

The file upload goes to the location Iru returns, without the token.

{{ transfer_limits(api="60 seconds", what="The file upload") }}

## Re-runs, rollback and failures

Before uploading, anodizer reads what Iru already holds: the library's Custom Apps on a create, the library item on an update. A Custom App with the artifact's name whose file has the same sha256 is left alone and reported as `Custom App MyApp 1.4.0 already on Iru (<id>)`, so re-running a release after a later publisher failed does not create a second Custom App. When every artifact is already there, the publisher reports itself as already published and does not run.

In create mode a Custom App with the same name but a different sha256 does not count as already there, so the run creates a second Custom App with that name. Point `library_item_id` at the Custom App to replace its file instead.

This depends on Iru reporting each Custom App's sha256 when it is read. Iru's API documentation shows `sha256` in the create and update answers but not in the read answers. When Iru leaves it out, anodizer cannot tell whether the file is already there: the already-published check answers "unknown", and a re-run in create mode creates another Custom App.

On rollback:

| What the run did | Rollback |
|---|---|
| created a Custom App | deletes it; a delete answered 404 counts as done when the same token lists the library without it, fails the row when the library still lists it, and leaves the row absence unproven when the listing fails |
| updated a Custom App | sends the `file_key` it held before the run (and its earlier name, when the run changed it) |
| found the file already there | nothing |

Restoring an update depends on Iru accepting the earlier `file_key` again, which its documentation does not state. When Iru refuses it, rollback warns with the Custom App, the file key and the config fields the run set, which stay as the release set them; the Custom App keeps the release's file and needs pointing back by hand. Script and Self Service fields are never restored.

A Custom App the rollback could not delete or restore, and every Custom App when neither `iru.api_token` nor `$IRU_API_TOKEN` is set, fails the row, so `anodizer tag rollback` keeps the tags until a later run removes it. Once a Custom App has been pointed back by hand, set `retain_on_rollback: true` on the `iru:` block and run `tag rollback` again to roll back the rest ([A rollback that leaves work in place](@/docs/advanced/release-resilience.md#a-rollback-that-leaves-work-in-place)).

`required` defaults to `true`, so an Iru failure fails the release. When a later artifact fails, the Custom Apps already created or updated are kept in the run report, so rollback reaches them.

An update reads the library item before uploading, to record the file it holds for rollback. When that read fails, the run stops before any upload with `could not read library item <id> before updating it, so a rollback could not restore its file: <cause>`.

`anodizer preflight` reads the library with the token before the release: the Custom App listing on a create, the library item on an update. A refused token or a missing library item fails preflight (each is a warning with `required: false`), and an unreachable host is a warning.

## Dry run

`--dry-run` makes no request to Iru and prints one line per artifact and a count:

```text
(dry-run) would upload myapp-1.4.0.pkg to Iru https://acme.api.kandji.io as Custom App MyApp 1.4.0 (create)
(dry-run) would publish 1 Custom App to Iru https://acme.api.kandji.io
```

In GitHub Actions, the job summary lists each Custom App:

```text
- Published Custom App `MyApp 1.4.0` to Iru (`https://acme.api.kandji.io`), library item `0f3c9b2e-6a1d-4c8e-b7f5-2d9e1a4c6b80`
```

An update reads `Updated Custom App … on Iru`, and a file already there reads `Found Custom App … already on Iru`.

## Troubleshooting

| Symptom | Cause |
|---|---|
| `could not upload file: got status code 411: …` | the upload location answers 411 to a body sent without a length. anodizer sends the file with its length, so a proxy between the runner and the upload location that re-sends the body in chunks causes this |
| `could not save custom app: got status code 503: …` | Iru is still processing the upload; a create retries 503 and 429 only, since a repeated create could make a second Custom App |
| `got status code 401` or `got status code 403` | the token is wrong or lacks a permission from the table above |
| `could not save custom app: got status code 404: …` on an update | `library_item_id` names no Custom App in this tenant |
