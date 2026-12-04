# Deploying VisualCI

VisualCI runs on the products cluster (Hetzner k3s, managed in `talira-ai/infra`), in its own namespace `visualci`,
following the cluster's per-product rules (infra's AGENTS.md): default-deny NetworkPolicies, its own CloudNativePG
cluster with its own R2 backups, its own R2 bucket and token, secrets from 1Password through external-secrets.

CI (`.github/workflows/ci.yml`) builds `ghcr.io/docspring/visualci-app` (app/, `docker/app.Dockerfile`) and
`ghcr.io/docspring/visualci-renderer`
on every push to main and, when the repository variable `DEPLOY_ENABLED` is `true`, commits both digests to
`talira-ai/infra` `k3s/resources/visualci/kustomization.yaml` with the `INFRA_DEPLOY_KEY` secret (a write deploy key
on talira-ai/infra). The kustomization needs these lines for `scripts/ci/set_digests.py`:

```yaml
# visualci commit: 0000000000000000000000000000000000000000
images:
  - name: ghcr.io/docspring/visualci-app
    digest: sha256:0000000000000000000000000000000000000000000000000000000000000000
  - name: ghcr.io/docspring/visualci-renderer
    digest: sha256:0000000000000000000000000000000000000000000000000000000000000000
```

The ghcr packages are private: the namespace needs a pull secret (or make the packages public: the code will be open
source).

## Workloads

The app's manifests are in talira-ai/infra `k3s/resources/visualci/laravel`; the renderer's in `renderer.yaml` next to
it.

| Workload | Image and command | Node | Resources | Probes |
|---|---|---|---|---|
| web | app, `serve` (port 5150) | products-1 | 250m / 512Mi | readiness and liveness `GET /up` |
| worker (3) | app, `queue:work --queue=sign-in,default`: the sign-in listings first, then everything else | products-1 | 250m / 512Mi | none over HTTP; `/status` covers it (below) |
| worker-sign-in | app, `queue:work --queue=sign-in`: only the listing after each GitHub sign-in (`SyncGithubAccess`), so a backlog of builds never holds one up | products-1 | 50m / 256Mi | `/status` `oldest_sign_in_sync_seconds`, alerted above 120 |
| scheduler | app, `schedule:work`: the scheduled jobs (below), each with its own heartbeat | products-1 | 250m / 512Mi | the heartbeats |
| renderer | renderer (no args) | render-1 only: toleration `talira.ai/untrusted=true:NoSchedule`, `runtimeClassName: gvisor`, `automountServiceAccountToken: false` | 1 CPU / 1.5Gi each, 2 replicas on the cx23 (scale with the node) | liveness: `test $(( $(date +%s) - $(stat -c %Y /tmp/heartbeat) )) -lt 60` (touched after every poll) |
| migrate | app, `migrate --force`, an ArgoCD Sync hook Job | products-1 | | |
| postgres | CloudNativePG, 1 instance, Postgres 17, 10Gi local-path, WAL + base backups to the `visualci-backups` R2 bucket | products-1 | 250m / 1Gi | |

web, worker and scheduler tolerate `talira.ai/products=true:NoSchedule` and select `talira.ai/role=products`.

## Environment

The ConfigMap `visualci-app-env` and the Secrets, the same for web, worker, scheduler and migrate. Every variable the
app reads is in `app/src/config.rs`, and the generated reference is
`frontend/content/docs/self-hosting/environment-variables.md`:

| Variable | Value |
|---|---|
| `DATABASE_URL` | the CNPG app login; `VISUALCI_DB_APPLICATION_NAME` and `DB_MAX_CONNECTIONS` per workload |
| `DB_CONNECTION`, `CACHE_STORE`, `SESSION_DRIVER`, `QUEUE_CONNECTION` | `pgsql`, then `database` for the rest: the cache, sessions and queue are in Postgres |
| `APP_KEY` | random, generated in the cluster |
| `APP_URL`, `VISUALCI_SITE_URL`, `VISUALCI_APP_URL`, `VISUALCI_API_URL`, `VISUALCI_MCP_URL` | `https://app.visualci.com`, then each host's address |
| `OAUTH_ISSUER`, `OAUTH_AUTHORIZATION_ENDPOINT` | `https://mcp.visualci.com` and `https://app.visualci.com/oauth/authorize` (production refuses to boot without them) |
| `VISUALCI_TRUSTED_PROXIES` | the cluster's pod networks |
| `VISUALCI_RENDERER_TOKEN` | random, generated in the cluster (Secret `visualci-renderer-token`); the renderer reads the same variable |
| `VISUALCI_METRICS_TOKEN` | random, generated in the cluster (Secret `visualci-metrics-token`); never given to the renderers. Without it, metrics refuse every request |
| `VISUALCI_S3_ENDPOINT` | `https://<account>.r2.cloudflarestorage.com` (DocSpring Products account) |
| `VISUALCI_S3_BUCKET` | `visualci` |
| `VISUALCI_S3_ACCESS_KEY_ID`, `VISUALCI_S3_SECRET_ACCESS_KEY` | an R2 token scoped to that bucket |
| `VISUALCI_GITHUB_APP_ID`, `VISUALCI_GITHUB_APP_PRIVATE_KEY_BASE64`, `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET`, `VISUALCI_GITHUB_WEBHOOK_SECRET` | the VisualCI GitHub App (production refuses to boot without them) |
| `VISUALCI_STRIPE_SECRET_KEY`, `VISUALCI_STRIPE_WEBHOOK_SECRET` | payments; production refuses to boot without them or on a test key. The webhook endpoint is `https://api.visualci.com/webhooks/stripe` with `checkout.session.completed`, `customer.subscription.updated`, `customer.subscription.deleted`, `invoice.paid` and `invoice.payment_failed` |
| `VISUALCI_POSTMARK_SERVER_TOKEN` | transactional email through the "VisualCI" Postmark server (1Password `talira-cluster/visualci-postmark`); production refuses to boot without it. `VISUALCI_MAIL_FROM`, `VISUALCI_MAIL_REPLY_TO` and `VISUALCI_TEAM_EMAIL` (support@visualci.com, which forwards to DocSpring's Intercom: new feedback and sign-ups go there) |
| `VISUALCI_WAITLIST` | `true`: sign-ups join the waitlist |
| `VISUALCI_*_HEARTBEAT_URL`, `_TOKEN` | the Gatus external endpoints the scheduled jobs push to (Monitoring, below) |

`VISUALCI_RENDERER_VERSION` is baked into both images from `docker/renderer.version`; don't set it.

The renderer takes `VISUALCI_API_URL=http://web.visualci.svc:5150` and `VISUALCI_RENDERER_TOKEN`.

GitLab is parked in app/: production sets none of its variables (`GITLAB_CLIENT_ID`, `GITLAB_CLIENT_SECRET`,
`VISUALCI_GITLAB_BOT_TOKEN`).

## Network

- visualci.com: the Cloudflare Worker `visualci-site` (DocSpring Products account) with static assets, on the zone
  route `visualci.com/*` (`frontend/site/wrangler.jsonc`). CI's site job deploys it on main, before the app,
  with the repo secret `CLOUDFLARE_API_TOKEN` and variable `CLOUDFLARE_ACCOUNT_ID` (1Password
  `nathans-ai-agents/visualci-cloudflare-workers-ci-token`). A request with `Accept: text/markdown` for a docs page is
  rewritten to its `.md` by a URL rewrite rule on the zone (talira-ai/infra).
- Ingress: the `products-cluster` Cloudflare tunnel (DocSpring Products account) → Contour → web:5150, for
  `app.visualci.com`, `api.visualci.com` and `mcp.visualci.com`. The app routes by `Host` (`VISUALCI_SITE_URL`,
  `VISUALCI_APP_URL`, `VISUALCI_API_URL` and `VISUALCI_MCP_URL`; `app/src/http/hosts.rs`); any other host, like the
  renderers' `web.visualci.svc`, gets every path.
- GitHub sign-in: the GitHub App's callback is `https://app.visualci.com/auth/github/callback`. The App needs
  Checks and Pull requests (write: VisualCI's PR comment), Metadata and Email addresses (read) on repositories and Members (read) on
  organizations, and subscribes to `pull_request`, `member`, `membership`, `organization` and `team` (access follows
  repository permission; see "Access and forges" in design.md). Its webhook is `https://api.visualci.com/webhooks/github`.
- web egress: Postgres, R2 (HTTPS), api.github.com and github.com, gitlab.com, api.stripe.com, and any public HTTPS
  address (self-managed GitLab instances, which organizations add). The app itself refuses private, loopback and
  link-local addresses for forge calls, follows no redirects and caps their time and size (`app/src/forge/outbound.rs`).
- worker and scheduler egress: Postgres, R2, api.github.com, gitlab.com, any public HTTPS address (self-managed GitLab), api.cloudflare.com
  (gallery purges), the Gatus heartbeats.
- renderer egress: web:5150 and R2 only. No Tailscale, no cluster DNS beyond web, no metadata service.

## Public galleries

- A Cloudflare Cache Rule on visualci.com makes `app.visualci.com/g/*` cacheable with the origin's TTL (a day), with
  Tiered Cache on (talira-ai/infra).
- `VISUALCI_CLOUDFLARE_ZONE_ID` and `VISUALCI_CLOUDFLARE_PURGE_TOKEN` (1Password `talira-cluster/visualci-cloudflare-app-purge-token`,
  made by Terraform; Cache Purge on visualci.com only) let the worker purge changed gallery URLs. Without them nothing
  is purged and the cache runs out after a day.

## Monitoring

Gatus (talira-ai/infra `k3s/resources/gatus/internal.yaml`, applied by talira infra) checks
`https://api.visualci.com/status` every minute and alerts to Matrix `#infrastructure-alerts`, where an agent listens.
`[STATUS] == 200` on every check. One line per field: the condition, what a red check means, and what to do.

- `oldest_render_seconds < 900`: a render queued for 15 minutes. The renderers stopped polling or all crashed: check
  the renderer pods' logs and restarts, and `renders_queued`.
- `oldest_processing_seconds < 600`: a build processing for 10 minutes (a healthy one takes seconds). A worker is
  stuck or there are too few of them: check the worker pods, then `visualci-app queue:failed`; the builds sweep runs
  a build again 3 minutes after its last progress.
- `oldest_receiving_seconds < 7200`: a build still receiving after two hours. The builds sweep (every minute) fails
  one after an hour without uploads, so the sweep or the scheduler stopped: check the scheduler pod and the
  "Abandoned builds" heartbeat. Under two hours is a normal abandoned upload waiting for the sweep.
- `oldest_forge_sync_seconds < 7200`: a GitHub-derived membership unchecked for two hours. The hourly forge sync
  stopped or keeps failing: check the "Forge access sync" heartbeat and the scheduler's logs.
- `empty_groups == 0`: a build reads a group of snapshots from another build that has no rows for it: lost data.
  Run `visualci-app groups:check` for the builds named, and find what deleted the rows before fixing the build.
- `live_listener != stale`: the web pod's LISTEN connection stopped hearing its own probes, so open pages and
  `--wait` hear nothing. Restart the web pod named in the logs, then look for the database connection drop.
- `stalled_repository_import_seconds < 600`: a repository pick with no progress for 10 minutes. The worker stopped or
  the job died: check the worker pods and `queue:failed`.
- `oldest_sign_in_sync_seconds < 120`, twice in a row: a GitHub sign-in's repository listing waiting two minutes. The
  `sign-in` queue's worker (worker-sign-in) is stuck or gone: restart it.
- `oldest_deleted_project_unpurged_seconds < 691200`, every 5 minutes, twice in a row: a deleted project past 8 days
  and not purged, so its data outlives the promise. The queued purge and the daily 02:00 sweep both stopped: check
  `queue:failed` and the scheduler, then purge it.
- `forge_posts_failed == 0`: a check or pull request comment GitHub refused until its retries ran out, in the last
  hour; a pull request then waits for a check that never comes. Read the job's error in `failed_jobs`: a 422 or 403
  is usually the GitHub App's permissions or a check GitHub won't accept; retry with `queue:retry <id>` once fixed.
  It clears an hour after the last failure.
- `oldest_access_recheck_seconds < 5400`: someone a webhook queued for an access recheck has waited 90 minutes. The
  debounced recheck takes them in about 2 minutes and the hourly forge sync anyway, so both stopped: check the
  worker and the forge sync heartbeat.
- `oldest_deferred_webhook_seconds < 600`, twice in a row: a GitHub delivery held over its installation's rate limit
  has waited 10 minutes. The drain (every minute) stopped, or one installation is flooding: check the scheduler and
  which installation the deferred rows belong to.
- `github_hook_addresses_seconds >= 0` and `< 7200`: GitHub's webhook source addresses weren't refreshed for two
  hours (`-1`: never read), so new GitHub addresses would be refused. The five-minute refresh is failing: check the
  scheduler's logs for `RefreshGithubHookAddresses` and that `api.github.com/meta` answers.
- `platform_addresses_seconds >= 0` and `< 172800`: OpenAI's published egress ranges weren't refreshed for two days
  (`-1`: never read), so agent platforms' address checks run on old ranges. The hourly refresh is failing: check its
  heartbeat ("Platform addresses") and the scheduler's logs.

Fields with no alert, and why:

- `renders_queued`, `builds_processing`, `live_streams_open`, `last_render_seconds_ago`: load, not failure; the ages
  above alert on the same problems without paging on a busy hour or a quiet night.
- `forge_posts_retrying`: posts still retrying, which most often succeed; the ones that don't show in
  `forge_posts_failed`.
- `gallery_purges_failed`: a 7-day count, so one failure would hold a check red for a week; it's a Prometheus warning
  (`k3s/resources/visualci/podmonitors.yaml`) instead.
- `oauth_registrations_refused_last_hour` and `oauth_platform_unverified_used_today`: refused registrations are the
  limits doing their job; they're for investigating a report, and a limit that needs raising shows as a support
  request first.
- `commit`, `ok`: what's deployed, and that the body was built.

- The CNPG backup heartbeat, as Talira's.
- The scheduler (`schedule:work`; `app/src/console/mod.rs` and the `schedule.job` calls next to each job) runs these,
  each pushing its result to its own Gatus external endpoint (`VISUALCI_<NAME>_HEARTBEAT_URL` and `_TOKEN`), which
  alerts on a failed run and on a run that doesn't come:
  - every minute, the builds sweep (`BUILDS_EXPIRE`, "VisualCI / Abandoned builds"): fails builds that received
    nothing for an hour and concludes their checks, closes idle local builds and runs stuck ones again;
    `oldest_receiving_seconds` on `/status` stays under two hours while it runs. A project's new build also expires
    its own abandoned ones, and the GitHub App's `workflow_run` webhook closes a build at once when the GitHub Actions
    run sending it (its `job_url`) is cancelled, fails or times out;
  - hourly, the forge sync (`FORGE_SYNC`, "VisualCI / Forge access sync"): rechecks every GitHub-derived membership,
    unlinks projects whose linker lost the repository and closes deleted branches; `oldest_forge_sync_seconds` on
    `/status` also catches a person left unchecked;
  - every ten minutes, webhook redelivery (`WEBHOOK_REDELIVERY`, "VisualCI / Webhook redelivery"): asks GitHub to
    deliver again what it failed to deliver; hourly, the platform addresses refresh (`PLATFORM_ADDRESSES`,
    "VisualCI / Platform addresses"): reads OpenAI's published egress ranges;
  - every five minutes, email delivery (`EMAILS`); every minute, sign-up notices (`SIGNUPS`) and the live-update check
    (`LIVE`); daily, device sign-in pruning (`DEVICE_PRUNE`);
  - daily at 03:00 UTC, image retention (`retention:prune`, `RETENTION`); at 04:00, the groups check (`groups:check`,
    `GROUPS_CHECK`); at 05:00, the demo reset (`demo:reset`, `DEMO`); at 06:00, the credit override reminders
    (`credits:override-reminders`, `CREDIT_OVERRIDES`, "VisualCI / Credit override reminders"): emails the admins of
    organizations whose credit override ends within a week, once per end date.
- Render metrics: `/internal/renderer/metrics` (cluster-internal host, `VISUALCI_METRICS_TOKEN`; the renderer token is refused), Prometheus text, scraped by
  the PodMonitor visualci-renders. Each web pod reports the same database's numbers: aggregate with `max`, not `sum`.
- What's deployed: `curl -s https://api.visualci.com/status` gives the app's `commit`,
  and `curl -s https://visualci.com/version.txt` the static site's.
- Renderer liveness restarts a renderer that stopped polling.

## Commands

Run in a web pod (`visualci-app <command>`):

- `retention:prune`, `groups:check`, `demo:reset`: what the scheduler runs daily, now.
- `org:set-credits --org <slug> --credits <n> --until <YYYY-MM-DD> [--label "<what the billing page shows>"]
  --reason "<why>"`: raise an organization's monthly credits until that day (UTC, inclusive); `--clear --reason` ends
  it now. Recorded in `credit_override_audit` as `console`.
- `credits:override-reminders`: what the scheduler runs daily, now.
- `screenshots:seed`: fills an empty database with the fixed dataset VisualCI's own screenshots are taken against (CI and development).

- Staff commands (`app/src/console/staff.rs`), each safe to run again with the same arguments:
  - `user:set-staff --email <address> --staff <true|false>`: make someone staff (the admin MCP endpoint and the staff
    pages), or not. Taking it away also revokes their OAuth connections that hold the `admin` scope.
  - `org:add-member --org <slug> --user <email or forge login> [--role admin|member|read]`: add an existing user to an
    organization, or change their role there (`member` by default), as staff: `memberships.source = staff`, which a
    forge's sync never changes. Someone new to the organization gets the joined email.
  - `org:set-plan --org <slug> --plan <free|team|staff>`: put an organization on a plan by hand. Team set here is
    comped (nobody is billed); Staff is unlimited and only for DocSpring's own organizations.
  - `github:link-installation --installation <id> --org <slug> --account-id <id> --account-login <login>
    --account-type <Organization|User> [--set-up-by <email or GitHub login>] --reason "<why>"`: record a GitHub App
    installation as set up for an organization, as setting it up in the app does, for an organization made by hand
    (`gh api orgs/<login>` gives the account's `id`). It refuses one set up for another organization, and writes an
    `admin_audit` row.
  - `org:delete --org <slug>`: delete an empty organization (a test or a mistake) and its Stripe customer. It refuses
    one with projects, a subscription, or any Stripe subscription or invoice.
  - `stripe:setup`: create or update the Stripe products, prices and customer portal configuration (the app also does
    this the first time it needs them): for checking a new Stripe account, or a price change before anyone pays.
