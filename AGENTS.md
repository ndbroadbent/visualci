# VisualCI

Visual regression testing for documents first (PDFs and their pages), plus browser and mobile screenshots. The
design is in `docs/design.md`; read it before changing the architecture, and update it in the same change when you do.

## Rules

- **Never push to `main`; every change goes through a pull request.** A ruleset on `main` requires the CI jobs and
  the **VisualCI** check, which stays pending until the PR's VisualCI build is reviewed. Before you merge:
  1. Wait for CI. Then review the PR's build over VisualCI's MCP server (`list_builds` for the branch, `get_build`,
     `get_snapshot`; `contact_sheet` for many screenshots), the way our customers' agents do.
  2. Approve changes the PR meant to make (`review`). Fix the code and push again for anything it didn't mean: a
     page that looks broken is a regression even when CI is green.
  3. Merge with `gh pr merge --squash --delete-branch` once every check is green. If GitHub refuses because VisualCI
     is pending, that's the review you skipped. Never bypass the ruleset.
  (1 Dec 2026, unreviewed builds let a CSS break from three merges reach production.)
- **Hold the merge lock from the final rebase to the merge.** A PR must be up to date with `main` before it merges,
  so a merge by one agent sends every other agent's PR back through CI. Take Fleetlayer's lock, one per repository,
  around the last rebase, the CI run and the merge, in one script, and only for one PR at a time:

  ```sh
  id=$(fleetlayer lease acquire main-merge --payload '{"repo":"DocSpring/visualci"}' --reason "merge PR #N" \
    --pid $$ --wait --json | jq -r .id | tail -1)
  trap 'fleetlayer lease release "$id"' EXIT
  # rebase onto origin/main, push, wait for the checks (with a timeout), then until
  # `gh pr view N --json mergeStateStatus -q .mergeStateStatus` is CLEAN, then gh pr merge N --squash --delete-branch
  ```

  `--pid $$` ties the lock to the script, so it outlives an idle session and is freed when the script ends. (3 Dec
  2026: two agents' merges kept making each other's green PRs out of date.) Wait for CLEAN, not for the CI jobs: the
  VisualCI check posts a few seconds after the `visual` job ends, and a merge in that gap is refused (4 Dec 2026).
- No backwards compatibility before launch. There are no old setups to keep working: rename, change formats and
  drop old behaviour outright, with no redirects, aliases, fallbacks or shims for the old way (Nathan, 1 Dec 2026).
- `skills/` is generated from the docs pages with `skill:` front matter. After editing such a page, run
  `node scripts/skills.mjs` in `frontend` and commit `skills/`; CI fails when they differ. Bump the version in
  `.claude-plugin/plugin.json` and `marketplace.json` when a skill changes.
- A change to the CLI (crates/visualci-cli or crates/visualci-core) bumps the workspace version in Cargo.toml and
  Cargo.lock's visualci-* entries. CI's `cli-version` job fails without the bump; once CI passes on main, the release
  workflow publishes it. The docs' `VISUALCI_VERSION=` lines pin a published release (`scripts/site.mjs` checks it
  exists): move them to the new version in a commit after its release is out. The docs must never describe a CLI
  nobody can download.
- Fixtures are test data only: synthetic values, or blank template PDFs someone has checked. Never commit a real
  customer's document or data.
- Build Rust in CI or on a build machine (docspring-dev), not on small agent VMs. The server is app/ (Laravel Rust,
  `visualci-app` in the root workspace, with the CLI and its crates in crates/, whose tests need no database).
  `scripts/on-dev test` runs the crates' tests. app/'s (`cargo test -p visualci-app`) need Postgres and a blob store:
  run them with `scripts/on-dev run` naming `VISUALCI_APP_TEST_DATABASE_URL=postgres://...@127.0.0.1:55433/visualci_app_test_<story>`.
  On docspring-dev that's its own Postgres (a database of your own per story). On a pool box the run starts its own
  Postgres and RustFS in Docker, points the command at them, and removes them when it ends.
- VisualCI dev ports on docspring-dev: the app 5250 (`SERVER_PORT=5250`, which the Vite proxy defaults to), Vite 5173,
  previews 5180–5199. 5150 is
  Talira's dev server: never use it (on 1 Dec 2026 a VisualCI dev server took it, and Talira's localhost and MCP
  reached VisualCI instead). Production listens on 5150 inside its cluster, which is separate.
- Any UI design (the landing page, the review UI, emails): load the `hallmark` skill and the frontend design skills
  before writing markup or CSS.
- A test never skips quietly. When a service it needs (the blob store, Postgres, a forge stub) is missing, it fails
  with a message naming the service: a test that returns early passes in CI. (3 Dec 2026: the server tests that need
  blobs returned early in CI's `test` job, which runs no S3, and passed without checking anything.)
- Every background process (workers, renderers, scheduled jobs) ships with a health check or heartbeat that checks
  the work is done, not just that the process is up, in the same change.
- Production reads its secrets from 1Password through the cluster's ExternalSecrets (talira-ai/infra,
  k3s/resources/visualci/secrets.yaml). Before moving, renaming or deleting one of those items, or changing a field
  name, tell the `talira infra@agents-talira` session so the ExternalSecret changes first: a missing item fails
  every deploy until it does (1 Dec 2026, a vault move held back three releases).
- Deploys: CI pushes the image digest to talira-ai/infra, and ArgoCD polls it every 60 s. A release normally reaches
  production (`https://api.visualci.com/status` `commit`) within about 3 minutes of CI's deploy job. Only call a
  rollout stuck after that, and then ask `talira infra@agents-talira`. The API is on api.visualci.com: the app host
  returns 404 for `/api/v1/*` on purpose.
- Renderers handle untrusted input: they run only on the render node, under gVisor, with no network and no
  service-account token.
- serde_json's `arbitrary_precision` feature is on in app/'s build, so a number inside `#[serde(untagged)]` or
  `#[serde(flatten)]` fails to deserialize (it arrives as a map, not a number). Read such bodies through
  `serde_json::Value` (`domain::lenient`). Tests that build the struct directly won't catch it (4 Dec 2026, visualci.yml
  thresholds and update_project floats).
- Code in a bare `tokio::spawn` task has no app context: `laravel::now()`, the database and the cache panic there. Use
  `laravel::task::spawn` or `context.scope`, and `spawn_blocking` only for pure CPU work on plain data (decoding
  images). Integration tests run inside an app context and won't catch it.
- Before building something other Laravel for Rust apps also need (R2 presigned uploads, API key hashing or metering,
  sitemaps, OG images, cookie consent, PostHog, Resend, Polar billing), search Talira and check kitze's packages
  (github.com/kitze/laravel-rust-*) first. Keep VisualCI's own OAuth and MCP code (Nathan, 4 Dec 2026).
