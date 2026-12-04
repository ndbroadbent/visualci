---
title: API reference
description: VisualCI's CI API (builds, snapshots, finalize), its project settings, and the MCP server for everything else.
---

The CLI uses this API. Most integrations should use the CLI, which hashes files and uploads the new ones for you. Coding agents use the [MCP server](/docs/agents/), which covers everything the web app does.

All requests go to `https://api.visualci.com/api/v1` with `Authorization: Bearer <project token>` (`vci_...`). Bodies and responses are JSON. A body with a field the endpoint doesn't take is refused (422, naming the field and the ones it takes), so a misspelt field never passes unnoticed. The MCP server's tools do the same. Numbers may be sent as JSON numbers or as strings holding them (`"2"`).

## Create a build

`POST /api/v1/builds`

```json
{
  "commit": "3f9c2e1…",
  "branch": "add-tax-breakdown",
  "pr_number": 412,
  "base_branch": "main",
  "parent_commits": ["a81b0c4…", "77de2f9…"],
  "mode": "ci",
  "name": "default",
  "shard_total": 1,
  "subset": false,
  "nonce": null
}
```

`commit` and `branch` are required. `parent_commits` are ancestor commits, nearest first, for finding the baseline: the build compares with the approved build of the nearest one. `base_branch` is the branch a pull request merges into: without an approved build in the history sent, the build compares with that branch's newest approved build, and with the default branch's when it names none or that branch has none. Only an approved build is ever compared with. Builds created with the same `nonce` are the same build. `config` is the repository's [`visualci.yml`](/docs/reference/config/) as JSON: its fields override the project's settings for this build, and a build with an invalid one is refused. The response is a build (below).

## Add snapshots

`POST /api/v1/builds/{id}/snapshots`, with up to 1,000 snapshots per request:

```json
{
  "snapshots": [
    {
      "name": "invoice_typical",
      "platform": "",
      "kind": "document",
      "fingerprint": "…",
      "sha256": "…",
      "size": 48213,
      "content_type": "application/pdf"
    }
  ]
}
```

- `kind` is `document` (a PDF), `image` or `text`.
- `sha256` is the SHA-256 of the file's bytes. `fingerprint` is optional: the PDF fingerprint for documents, the pixel fingerprint for images, and the SHA-256 of the text for text (`visualci fingerprint <file>` prints the first two). Without it, VisualCI uses the fingerprint it computed for the file before, or computes it once the file is uploaded. The CLI sends images by their hash alone and lets VisualCI fingerprint them, and sends each PDF's fingerprint: a PDF's bytes change on every run (its creation date and ID) while what it draws doesn't, so without the fingerprint every PDF would be uploaded on every run.
- Optional: `threshold`, `ignore_anti_aliasing`, `engine` (`pdfbox` or `mutool`), `format` (`text`, `json` or `html`; without it the content type decides), `ignore` (`{"json_paths": [...], "text_patterns": [...]}`, set in the test, for this snapshot only).

The response lists each snapshot with an `upload_url`. PUT the file's bytes there with its `content_type`, within 15 minutes (register again for a fresh link). `upload_url` is `null` when VisualCI already has the file. A file can be at most 64 MiB, and its bytes must match its `sha256`: anything else is discarded and reported missing.

A test that crashed before it wrote its file sends the snapshot with `error` and no file: `{"name": "invoice_typical", "kind": "document", "error": "AttributeError: ..."}` (`kind` defaults to `document`; leave out `sha256`, `size` and `content_type`). The build shows the snapshot as `failed` with that error, under its own name, instead of `removed`, and the build fails. The error is at most 16 KB. The last approved version stays the baseline.

A name (with its platform) is one snapshot per build. Registering it again with the same file is fine (a retried job does), but other content under a name already in the build is refused with `409 Conflict` naming the snapshot: names must be unique across a build's jobs and shards.

## Finalize

`POST /api/v1/builds/{id}/finalize`, with an empty body or `{"shard": 0}`. VisualCI compares the build once every shard has finalized. The response is the build. A build that was sent no snapshots fails; send `"allow_empty": true` when it's empty on purpose, or `"empty_reason": "inputs unchanged"`, which implies it and puts the reason in the build's summary with the build its baseline came from.

## Read a build

`GET /api/v1/builds/{id}` returns the build:

| Field | Meaning |
| --- | --- |
| `id`, `number`, `project`, `url` | Which build, and its page in the web app. |
| `state` | `receiving`, `processing`, `completed` or `failed`. |
| `conclusion` | `unchanged`, `changes` or `failed`, once completed. |
| `review_state` | `pending`, `approved`, `auto_approved` or `rejected`, or `none` for local builds. |
| `ci_mode` | The project's CI mode. |
| `passed` | Whether CI should pass under that mode. `null` while running, or while waiting for review in `wait` mode. |
| `stats` | Counts: `total`, `unchanged`, `changed`, `added`, `removed`, `ignored`, `failed`, `pending`. |
| `error` | Why the build failed, when it did. |
| `blocked` | Set when the build can't be compared because the organization is out of credits: `reason` (`out_of_credits`), `credits_used`, `credits_limit`, `pack_credits`, `renews_at`, `fixes` (each an `action` such as `upgrade`, `buy_pack` or `turn_on_auto_buy`, a `label` and the billing `url`) and `message`, one line to show a person. On a build still receiving files too. `resolved: true` once the organization has credits again. |

### Follow a build

`GET /api/v1/live/builds/{id}` follows the build as [server-sent events](https://developer.mozilla.org/en-US/docs/Web/API/Server-sent_events/Using_server-sent_events) instead of polling. The first event, `snapshot`, is the build as `GET /api/v1/builds/{id}` returns it now, so a client that connects after the build finished has the result at once. Each `build` event after that is the build again after it changed. A comment arrives every 15 seconds while nothing changes. The stream ends after 30 minutes: connect again, and the new stream starts with a `snapshot`. Too many open streams get a 429 with `Retry-After`; poll `GET /api/v1/builds/{id}` meanwhile. Personal tokens and MCP clients' OAuth tokens may follow any build of their organizations' projects.

`GET /api/v1/builds/{id}/snapshots` lists the build's snapshots: `id`, `name`, `platform`, `kind`, `state`, `review` and `error`. Add `?state=changes` for the changed, added and removed ones, or any single state.

## Download a build's images

`POST /api/v1/builds/{id or number}/downloads` with a filter (all fields optional) puts the build's images in one
tar.zst:

| Field | Meaning |
| --- | --- |
| `state` | Which snapshots: `changed` (the default), `added`, `removed`, `unchanged` or `all`. |
| `sides` | Which images of each page: `base`, `head`, `diff`, `regions` (the head cropped to the changed regions). Default: base, head and diff. |
| `glob` | Only snapshots whose name matches, like `v2/pdfjs/**`. |

The response is the download: `id`, `state` (`pending`, `building`, `ready` or `failed`), and once it's `ready` a
`url` to the archive (it lasts an hour), `files`, `bytes` and a `summary` (how many snapshots of each state, the first
names). `GET /api/v1/downloads/{id}` reads it again until it's ready. The same build and filter within the hour
return the same download. An archive over 2 GB stops with an error that suggests a narrower glob. Downloads are free.

The archive holds `<name>[@platform][/page-N]/{base,head,diff,regions}.png` and `manifest.json`, which lists each
snapshot's name, platform, state, path and pages (changed fraction, regions and files).

## Feedback

`POST /api/v1/support/feedback`: see [Support](/docs/support/).

## Project settings

Each project's settings are on its **Settings** tab, and `get_project` and `update_project` read and change them over MCP. They're defaults: a build's [`visualci.yml`](/docs/reference/config/) overrides them field by field.

| Setting | Meaning |
| --- | --- |
| `slug` | The project's slug, in its address and in `org/slug`. Changing it renames the project; its builds, baselines and tokens stay, and the old address and `org/old-slug` stop working. |
| `default_branch` | The branch whose builds become the baseline automatically. |
| `ci_mode` | `review` (the default: CI passes and the check waits for review), `strict` (CI fails on unreviewed changes) or `wait` (`finalize --wait` waits for a review). |
| `renderer` | `pdfbox` or `mutool`, for PDFs. |
| `dpi` | Render resolution for PDFs, 36 to 600. |
| `threshold` | 0 is exact; above 0, the colour difference below which two pixels count as the same. |
| `ignore_anti_aliasing` | Skip pixels that look like anti-aliasing. |
| `ignore_rules` | Values in text snapshots that change on every run: a list of `{snapshots, json_paths, text_patterns}`. `snapshots` is a required glob over snapshot names (`api/invoices/**`, or `**` for every snapshot), `json_paths` are like `$.generated_at`, `$.items[*].id` or `$..request_id`, and `text_patterns` are regular expressions. Matches are replaced with `[ignored]` before comparing. |
| `repository_url` | The repository the project tests (`https://github.com/owner/repo`); an empty string unlinks it. Linking needs the VisualCI GitHub App installed on the repository and you to be its admin or maintainer. Its pull requests then get VisualCI's check, and [access to the organization follows](/docs/reference/access/) people's permission on it. The settings also show `forge` and `forge_app_installed`. |
