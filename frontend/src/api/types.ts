// Shapes of the `/api/ui` and `/auth` JSON responses. Kept by hand, next to the server's `controllers/ui.rs`.
import type { CreditOverride } from '../lib/credits'

export type Providers = { forges: string[]; dev_login: boolean }

/** admin: settings, projects, tokens, billing, members · member: send builds, review · read: look only. */
export type Role = 'admin' | 'member' | 'read'

/** Where a membership came from: a forge (`github`, `gitlab`: following repository permission), an invitation, staff, or making the organization. */
export type MemberSource = 'github' | 'gitlab' | 'invite' | 'staff' | 'created'

export type Identity = { forge: string; login: string }

export type Member = {
  id: string
  name: string
  email: string
  avatar_url: string | null
  login: string | null
  identities: Identity[]
  role: Role
  source: MemberSource
  synced_at: string | null
  since: string
}

export type Invitation = { id: string; invitee: string; role: Role; created_at: string }

export type Plan = {
  id: 'free' | 'team'
  name: string
  price_cents: number
  included_credits: number
  credit_packs: boolean
}

/** A prepaid pack of credits, used after the month's allowance. */
export type CreditPack = { credits: number; price_cents: number; reload_below: number }

/** Credits for each kind of work a build does. */
export type CreditRates = { snapshot_check: number; text_diff: number; image_diff: number; rendered_page: number }

/** An organization's plan and this month's credits. */
export type Usage = {
  plan: Plan
  credits_this_month: number
  included_credits: number
  pack_credits: number
  credit_pack: CreditPack
  auto_reload_packs: number
  reloads_this_month: number
  rates: CreditRates
  renews_at: string | null
  out_of_credits: boolean
  /** The Staff plan: no allowance or limit. */
  unlimited?: boolean
  /** A failed payment, to fix in Stripe's portal. */
  billing_problem?: string | null
  /** Automatic reloads stopped after a failed payment, until an admin saves the limit again. */
  reloads_paused?: boolean
  /** The open source pool: open source projects use it before the plan. */
  open_source: { pool: number; used: number; projects: number }
  /** Staff raised the monthly credits until a date: `included_credits` is this while it applies. */
  credit_override?: CreditOverride
}

/** This month's credits for one project, and how many came from the open source pool. */
export type ProjectUsage = {
  project: string
  name: string
  open_source: boolean
  /** Deleted this month: what it used still counts. */
  deleted: boolean
  credits: number
  open_source_credits: number
}

export type OrgSummary = { slug: string; name: string; role: Role; usage: Usage }

export type Me = {
  user: { name: string; email: string; login: string | null; identities: Identity[]; avatar_url: string | null }
  /** Forges this server can sign in with (`github`). */
  forges: string[]
  organizations: OrgSummary[]
  /** Invitations waiting for this person to accept or decline. */
  invitations?: PendingInvitation[]
  /** Staff (users.staff): can read customers' feedback. */
  staff?: boolean
  /** Ask "How did you hear about VisualCI?" (once, after sign-up). */
  heard_about_pending?: boolean
  heard_about_options?: HeardAboutOption[]
  /** Emails this person can turn off. */
  notifications: Notifications
}

/** An invitation to an organization, waiting for the signed-in person's answer. */
export type PendingInvitation = {
  id: string
  organization: { slug: string; name: string }
  role: 'admin' | 'member' | 'read'
  invited_by: string | null
  created_at: string
}

/** Emails people can turn off; security emails, billing problems and running out of credits always go. */
export type Notifications = { low_credits: boolean; receipts: boolean }

/** One email template rendered with sample data (staff preview). */
/** A failed email nobody has retried or dismissed: /status pages until it's resolved. */
export type FailedEmail = {
  id: number
  kind: string
  recipient: string
  org: string | null
  attempts: number
  last_error: string | null
  created_at: string
  failed_at: string
}
export type EmailPreview = { label: string; kind: string; subject: string; text: string; html: string; can_turn_off: boolean }

export type HeardAboutOption = { key: string; label: string; short_label: string; detail_label: string | null }

export type SetupStepKey = 'install_github_app' | 'connect_agent' | 'add_to_ci' | 'review_changes'

/** An installation of the VisualCI GitHub App the signed-in person can reach. */
export type InstallationOffer = {
  installation_id: string
  account_login: string
  account_type: 'User' | 'Organization' | string
  /** The organization it's set up for; null until someone sets it up. */
  organization: string | null
}

/** What setting an installation up did: the organization it's set up for. It makes no projects: people pick them. */
export type InstallationSetUp = {
  installation_id: string
  account_login: string
  organization: string
  organization_created: boolean
  note: string | null
  /** Where to go next (the repository picker). Only in the API's answer. */
  landing?: string
}

/** A repository in the picker: what the person can reach through one of the organization's installations. */
export type PickerRepository = {
  installation_id: string
  repository_id: string
  full_name: string
  permission: 'read' | 'triage' | 'write' | 'maintain' | 'admin'
  private: boolean
  archived: boolean
  /** Maintained (or administered), not archived and not a project here yet. */
  can_add: boolean
  /** The project already linked to it here. */
  project: string | null
}

/** A pick of repositories being made into projects in the background, and how far it's got. */
export type RepositoryImport = {
  id: number
  total: number
  linked: { project: string; repository: string }[]
  skipped: { repository: string; reason: string }[]
  finished: boolean
  error: string | null
}

/** How the listing after the person's last GitHub sign-in is going: until `done`, what the one before listed. */
export type GithubSync = 'done' | 'syncing' | 'sign_in_again' | 'failed'

/** A page of the repository picker. */
export type RepositoryPicker = {
  repositories: PickerRepository[]
  total: number
  page: number
  per_page: number
  query: string
  /** Each installation, with how many of its repositories the last sign-in listed (`total` null: it didn't count). */
  installations: { installation_id: string; account_login: string; listed: number; total: number | null }[]
  running: RepositoryImport | null
  sync: GithubSync
  /** How a search reached the repositories the sign-in didn't list: see `PickerSearch`. */
  search: PickerSearch
}

/** `local`: every installation was listed in full, so no GitHub call; `github`: GitHub was searched too;
 * `rate_limited`, `sign_in_again` (the sign-in's GitHub token expired) and `unavailable`: it wasn't. */
export type PickerSearch = 'local' | 'github' | 'rate_limited' | 'sign_in_again' | 'unavailable'

/** The "Set up VisualCI" checklist: each step ticks itself from what happened. */
export type Setup = {
  steps: { key: SetupStepKey; done: boolean }[]
  next: SetupStepKey | null
  /** A build has been reviewed. */
  complete: boolean
  /** Whether it shows: an admin's choice, else until it's complete. */
  shown: boolean
  /** Where to install the GitHub App. */
  install_url: string
  /** The person's installations of the App. */
  installations: InstallationOffer[]
  /** The installations set up for this organization, with what their last set-up did. */
  github: { installation_id: string; account_login: string; result: InstallationSetUp | null }[]
  /** How the listing after their last GitHub sign-in is going: `installations` waits for it. */
  github_sync: GithubSync
}

export type Signup = { name: string; email: string; login: string | null; created_at: string; heard_about: string | null }

/** Someone who signed in while sign-ups were closed, and whether they have an account now (staff). */
export type WaitlistEntry = {
  login: string
  name: string | null
  email: string | null
  /** `web`, or `mcp: <client name>`. */
  source: string
  created_at: string
  signed_up: boolean
  signed_up_at: string | null
}

/** The waitlist for the staff page: everyone on it, how many have signed up since, and the latest entries. */
export type Waitlist = { total: number; signed_up_since: number; entries: WaitlistEntry[] }

/** One piece of feedback an agent sent about VisualCI (support_send or the API), for staff. */
export type StaffFeedback = {
  id: number
  title: string
  kind: string
  description: string
  impact: string | null
  task: string | null
  tool: string | null
  error: string | null
  suggestion: string | null
  session: string | null
  channel: string
  client: string | null
  request_ids: string[] | null
  agent: unknown
  user: { email: string; name: string | null } | null
  project: string | null
  created_at: string
  notified_at: string | null
}

export type BuildState = 'receiving' | 'processing' | 'completed' | 'failed'
export type ReviewState = 'none' | 'pending' | 'approved' | 'rejected' | 'auto_approved' | 'superseded' | 'closed'
export type Conclusion = 'unchanged' | 'changes' | 'failed' | null

export type Stats = {
  total: number
  unchanged: number
  changed: number
  added: number
  removed: number
  ignored: number
  failed: number
  pending: number
  /** The build's "visualci.yml" item (its settings could hide changes); not counted in `total`. */
  config: number
}

export type BuildSummary = {
  number: number
  name: string
  branch: string
  commit_sha: string
  pr_number: number | null
  mode: 'ci' | 'local'
  /** `ci`, `local-mac`, `local-linux`: screenshots keep a baseline set per environment. */
  environment: string
  /** `{provider, job_url}` in CI; `{user, machine, dirty}` on a laptop. */
  environment_info?: { provider?: string; job_url?: string; user?: string; machine?: string; dirty?: boolean }
  state: BuildState
  review_state: ReviewState
  conclusion: Conclusion
  stats: Stats
  created_at: string
}

export type UsageEntry = {
  credits: number
  kind: string
  reference: string | null
  created_at: string
}

export type Org = OrgSummary & {
  subscribed: boolean
  /** Where billing emails go instead of the admins (admins only). */
  billing_email: string | null
  projects: { slug: string; name: string; last_build: BuildSummary | null }[]
  history: UsageEntry[]
  usage_by_project: ProjectUsage[]
  setup: Setup
  members: Member[]
  /** Pending invitations; admins only. */
  invitations: Invitation[]
  /** The organization's self-managed GitLab instances. */
  gitlab_instances: GitlabInstance[]
  /** Whether this server can add them (it has a key to store their secrets with). */
  gitlab_instances_enabled: boolean
  /** The person's own organization, made at sign-up: they can't leave it. */
  personal: boolean
  /** Where the person's own access comes from. */
  source: MemberSource
  /** The settings a new project starts with. */
  project_defaults: { threshold: number; comment_when_unchanged: boolean }
  /** The GitHub App's installations set up for it. */
  github_installations: GithubInstallation[]
}

export type GithubInstallation = {
  installation_id: string
  account_login: string
  /** `User` or `Organization`. */
  account_type: string
  suspended: boolean
  /** Repositories its projects link through it. */
  repositories: number
}

export type GitlabInstance = {
  id: string
  base_url: string
  client_id: string
  /** Where people sign in with it (a path on the app). */
  sign_in_url: string
  /** The callback URL its OAuth application needs. */
  callback_url: string
  created_at: string
}

export type CiMode = 'review' | 'strict' | 'wait'
export type Renderer = 'pdfbox' | 'mutool'

export type ProjectSettings = {
  slug: string
  name: string
  /** The forge (`github`) and the repository's URL. */
  forge: string | null
  repository_url: string | null
  /** The forge's VisualCI app is installed on it: checks on pull requests, and access follows repository permission. */
  forge_app_installed: boolean
  /** When the forge's webhook last delivered a verified event, or VisualCI added it (GitLab). */
  forge_webhook_at: string | null
  /** Whether the screenshots visualci.yml's `gallery` names are public. */
  gallery_enabled: boolean
  /** Whether project tokens (CI's agents) may approve changes; off keeps approving with people. */
  tokens_can_approve: boolean
  /** Whether VisualCI comments on pull requests when nothing changed (off: only the check). */
  comment_when_unchanged: boolean
  /** Anyone, signed in or not, can read its builds and diffs. */
  public: boolean
  /** GitHub says its repository is public (checked on linking and once a day). Only then can it be public. */
  repository_public: boolean
  /** GitHub says its repository is public with an OSI-approved licence (checked on linking and once a day). */
  open_source: boolean
  /** Why it isn't open source, or its licence when it is. */
  open_source_note: string | null
  /** Its builds use the open source pool now: open source, public, and not withdrawn. */
  open_source_pool: boolean
  open_source_withdrawn: boolean
  /** A change VisualCI made on its own (made private when its repository went private), until it's dismissed. */
  notice: string | null
  default_branch: string
  ci_mode: CiMode
  renderer: Renderer
  dpi: number
  threshold: number
  ignore_anti_aliasing: boolean
  ignore_rules: ScopedIgnoreRule[]
}

/** Values in text snapshots that change on every run, replaced with `[ignored]` before comparing. */
export type IgnoreRules = { json_paths: string[]; text_patterns: string[] }

/** Ignore rules for the snapshots whose names match a glob (`api/**`; `**` for every snapshot). */
export type ScopedIgnoreRule = IgnoreRules & { snapshots: string }

export type Token = { id: number; name: string; prefix: string; last_used_at: string | null; created_at: string }

export type ProjectData = {
  project: ProjectSettings
  builds: BuildSummary[]
  tokens: Token[]
  role: Role
  /** False for a visitor to a public project (the demo): builds only, no settings or tokens. */
  member?: boolean
  public?: boolean
  /** The repository the newest CI build came from, to suggest a link. */
  repository_seen_in_ci: string | null
  /** Whether any build has had a PDF (the header shows PDF settings only then). */
  has_documents: boolean
  /** A GitLab project's webhook: its URL, and its secret for admins (null for others). */
  gitlab_webhook?: { url: string; secret: string | null } | null
  /** What's public: the gallery's manifest and each published screenshot. */
  gallery: PublicGallery
}

export type SnapshotState = 'unchanged' | 'changed' | 'added' | 'removed' | 'ignored' | 'failed' | 'pending'
export type SnapshotReview = 'approved' | 'rejected' | null
export type SnapshotKind = 'document' | 'image' | 'text'
/** How a text snapshot is normalized and compared. */
export type TextFormat = 'text' | 'json' | 'html'

export type SnapshotRow = {
  id: string
  name: string
  platform: string
  kind: SnapshotKind
  /** Screenshots: their environment's baseline set; '' for documents and text (shared). */
  environment?: string
  /** Set when it passed by exactly matching another environment's approved image. */
  matched_environment?: string | null
  /** Set when its baseline came from a local approval: "approved locally by nathan on macbook (local-mac)". */
  baseline_note?: string | null
  format: TextFormat | null
  lines_added: number | null
  lines_removed: number | null
  state: SnapshotState
  review: SnapshotReview
  error: string | null
  /** The head's page count (the base's for a removed snapshot). */
  pages: number
  /** The base's page count: differs from `pages` when the document gained or lost pages. */
  base_pages: number
  changed_pages: number
  /** How big the change is: the largest share of a page (or of the lines) that changed, and how many pixels (or
   * lines). The build lists the biggest first. */
  change: { fraction: number; amount: number } | null
  /** The same new version was already approved on another branch. A hint: it approves nothing here. */
  approved_elsewhere: ApprovedElsewhere | null
  /** Every changed region is exactly a change a merged pull request approved: "matches PR #8's approved change". */
  matches?: { build: number; branch: string; pr_number: number | null; label: string } | null
  /** This pull request build's change is the default branch's own unreviewed change: review it on main's build. */
  on_main_unreviewed?: boolean
  thumbnail_url: string | null
  /** Its content flipped back and forth over the branch's recent builds: a hint only. */
  flaky: boolean
}

export type BuildDetail = BuildSummary & {
  /** What changed, computed from the comparison ("invoice: page 1 changed (2 regions); 3 added"). */
  summary: string | null
  /** A pull request build's changes that are the default branch's own unreviewed ones ("3 changes are already on main and unreviewed (build #77)"). */
  inherited?: { build: number; branch: string; count: number; note: string } | null
  base_build_number: number | null
  ci_mode: CiMode
  error: string | null
  /** The visualci.yml the build was sent, as JSON; null when it had none. */
  config: Record<string, unknown> | null
  /** About the build's settings: a ci_mode the file can't loosen, ignore rules that matched nothing. */
  warnings?: string[]
  /** A large suite's groups (sc-8868): those that matched their baselines were carried forward, not sent. */
  groups?: BuildGroups | null
}

/** A build's groups of snapshots, for a large suite that sent group hashes. */
export type BuildGroups = {
  manifest_matched: boolean
  unchanged_groups: number
  unchanged_snapshots: number
  same_as_build: number | null
  changed_groups: string[]
  unchanged_group_keys: string[]
}

/** An ignore rule applied to a text snapshot: from the build's visualci.yml, the test, or the project's settings. */
export type AppliedIgnoreRule = IgnoreRules & { source: 'file' | 'test' | 'project'; snapshots: string | null }

/** A review on a build: who made it, and the OAuth app and agent it came through (empty in the web app). */
export type BuildReview = {
  action: 'approve' | 'reject' | 'variant' | 'ignore'
  snapshots: number
  /** Who, as people read it: "Claude Code for Ada Lovelace", "Ada Lovelace" (the web app), "a project token (CI)". */
  by: string
  source: 'web' | 'oauth' | 'personal_token' | 'project_token'
  /** The reviewer's note: why. */
  note: string | null
  user: { name: string; login: string | null } | null
  client: string | null
  agent: string | null
  created_at: string
}

export type BuildData = {
  build: BuildDetail
  snapshots: SnapshotRow[]
  reviews?: BuildReview[]
  /** False for read-only members and visitors to a public project (the demo). */
  can_review?: boolean
}

export type Region = { x: number; y: number; width: number; height: number }

export type DiffResult = {
  width: number
  height: number
  size_changed: boolean
  changed_pixels: number
  changed_fraction: number
  anti_aliased_pixels: number
  regions: Region[]
  fingerprint: string
  /** Areas an ignore rule's `region` or `rects` left out of the diff, in canvas pixels. */
  masked: Region[]
  /** Pixels inside the masked areas that differ: changes the mask hid. */
  masked_pixels: number
}

export type PageOp = 'unchanged' | 'changed' | 'inserted' | 'removed'
/** `masked`: the images differ only inside masked areas, so the page counts as unchanged. */
export type PageState = 'unchanged' | 'changed' | 'ignored' | 'variant' | 'within_threshold' | 'masked'

/** A line of a text diff, with its 1-based line numbers in the base and head (an added line has no base line). */
export type TextLine = { tag: '+' | '-' | ' '; text: string; base_line?: number; head_line?: number }

/** One JSON difference by path: `items[3].price: 10 → 12`. */
export type PathChange = { path: string; op: 'changed' | 'added' | 'removed'; before?: string; after?: string }

export type TextDetail = {
  format: TextFormat
  base_lines: number
  head_lines: number
  json_changes: PathChange[]
  json_changes_truncated: boolean
  note: string | null
  /** Each side's whole normalized text, to show either version as it was. Null for a side the snapshot doesn't have. */
  base: string | null
  head: string | null
}

export type PageRow = {
  position: number
  op: PageOp
  state: PageState
  head_index: number | null
  base_index: number | null
  head_url: string | null
  base_url: string | null
  overlay_url: string | null
  /** Retention deleted this page's images; the diff numbers remain. */
  expired: boolean
  /** Each side's image size, [width, height], when known. They differ when the page or screenshot was resized. */
  base_size?: [number, number] | null
  head_size?: [number, number] | null
  diff: DiffResult | null
  text_diff: TextLine[]
}

export type MovedLine = { text: string; from_page: number; to_page: number }

export type SnapshotData = {
  /** False for read-only members and visitors to a public project (the demo). */
  can_review?: boolean
  /** Comment threads on this snapshot of the build's branch, resolved ones too. */
  threads?: Thread[]
  build_number?: number
  /** The newest earlier build of this snapshot on the branch, for "Compared with: Previous build". */
  previous?: { build: number; snapshot: string } | null
  /** What the old side is: the baseline (what review uses), or the previous build's new image (a view). */
  against?: 'baseline' | 'previous'
  snapshot: {
    id: string
    name: string
    platform: string
    kind: SnapshotKind
    format: TextFormat | null
    state: SnapshotState
    review: SnapshotReview
      error: string | null
    meta: Record<string, unknown>
    /** Text snapshots: the ignore rules applied to both sides, and where each came from. */
    ignore_rules?: AppliedIgnoreRule[] | null
  }
  pages: PageRow[]
  moved_lines: MovedLine[]
  /** Text, JSON and HTML snapshots only. */
  text: TextDetail | null
}

export type PlansData = {
  plans: Plan[]
  credit_pack: CreditPack
  max_auto_reload_packs: number
  stripe_enabled: boolean
}

export type PublicGallery = {
  enabled: boolean
  manifest_url: string | null
  items: { group: string; name: string; platform: string; url: string }[]
}

/** One snapshot a pull request adds, changes or removes against its fork point. */
export type ChangesetEntry = {
  name: string
  platform: string
  change: 'added' | 'changed' | 'removed'
  review: 'approved' | 'pending' | 'rejected' | 'failed'
}

export type ChangesetSuite = {
  name: string
  base_build: number | null
  first_build: number
  head_build: number
  builds: number
  counts: { added: number; changed: number; removed: number }
  pending: number
  entries: ChangesetEntry[]
}

export type Changeset = { suites: ChangesetSuite[] }

/** Where a thread is pinned, as fractions of the image. */
export type Anchor = { kind: 'image' } | { kind: 'point'; x: number; y: number } | { kind: 'box'; x: number; y: number; w: number; h: number }

export type ThreadComment = {
  id: string
  author: { kind: 'person' | 'agent'; name: string | null; agent: string | null }
  body: string
  created_at: string
  updated_at: string
}

export type Thread = {
  id: string
  snapshot: string
  platform: string
  page: number | null
  side: 'base' | 'head'
  anchor: Anchor
  started_in_build: number | null
  /** The snapshot's id in the build the thread was drawn on, to link there. */
  started_in_snapshot: string | null
  resolved: boolean
  resolved_at: string | null
  comments: ThreadComment[]
}

export type ApprovedElsewhere = {
  branch: string
  pr_number: number | null
  build: number
  snapshot_id: string
  approved_by: string | null
  approved_at: string
}
