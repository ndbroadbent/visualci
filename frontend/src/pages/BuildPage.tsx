import { forgeLinks } from '../lib/forges'
import { useMemo } from 'react'
import { Link, getRouteApi } from '@tanstack/react-router'
import {
  ArrowBendDownRightIcon,
  CheckIcon,
  FileTextIcon,
  GearSixIcon,
  GitBranchIcon,
  GitCommitIcon,
  GitPullRequestIcon,
  ImageIcon,
  TextAaIcon,
  XIcon,
} from '@phosphor-icons/react'
import { useBuild, useProject, useReview } from '../api/hooks'
import type { ApprovedElsewhere, BuildDetail, BuildGroups, BuildReview, SnapshotRow, SnapshotState } from '../api/types'
import { errorMessage } from '../api/client'
import { QueryState } from '../components/QueryState'
import { PresignedImg, useExpiredRefetch } from '../components/PresignedImg'
import { BuildResult, Button, CodeBlock, Help, Pill, ReviewPill, StatePill, type Tone } from '../components/ui'
import { ReviewNoteButton, ReviewNoteField, useReviewNote } from '../components/ReviewNote'
import { fullDate, n, plural, shortSha, timeAgo } from '../lib/format'
import { usePersistentState } from '../lib/theme'

const route = getRouteApi('/_app/$org/$project/builds/$number')

const groups: { state: SnapshotState; title: string; tone: Tone }[] = [
  { state: 'changed', title: 'Changed', tone: 'changed' },
  { state: 'added', title: 'Added', tone: 'added' },
  { state: 'removed', title: 'Removed', tone: 'removed' },
  { state: 'failed', title: 'Failed', tone: 'removed' },
  { state: 'pending', title: 'Processing', tone: 'info' },
  { state: 'ignored', title: 'Ignored', tone: 'neutral' },
]

export const reviewable = (_b: { mode: string }, s: { state: SnapshotState }) =>
  s.state === 'changed' || s.state === 'added' || s.state === 'removed'

/** How the build lists its snapshots within a state: the largest change first (as the server sends them), or by name.
 * Shared with the snapshot page, so j and k move in the same order. */
export const REVIEW_ORDERS = ['change', 'name'] as const
export type ReviewOrder = (typeof REVIEW_ORDERS)[number]
export const useReviewOrder = () => usePersistentState<ReviewOrder>('vci-review-order', 'change', REVIEW_ORDERS)

export function compareForReview(order: ReviewOrder) {
  return (a: SnapshotRow, b: SnapshotRow) => {
    const byName = a.name.localeCompare(b.name) || a.platform.localeCompare(b.platform)
    if (order === 'name') return byName
    const fa = a.change?.fraction ?? 0
    const fb = b.change?.fraction ?? 0
    return fb - fa || (b.change?.amount ?? 0) - (a.change?.amount ?? 0) || byName
  }
}

/** "Approved in PR #123" (or "on branch-name"), and by whom: the same new version was approved there already. */
export function approvedElsewhereLabel(e: ApprovedElsewhere) {
  const where = e.pr_number != null ? `in PR #${e.pr_number}` : `on ${e.branch}`
  return `Approved ${where}${e.approved_by ? ` by ${e.approved_by}` : ''}`
}

/** "local-mac" → "Mac", "local-linux" → "Linux", "ci" → "CI". */
export const environmentLabel = (env: string) =>
  env === 'ci' ? 'CI' : env === 'local-mac' ? 'Mac' : env === 'local-linux' ? 'Linux' : env

export function BuildPage() {
  const { org, project, number } = route.useParams()
  const q = useBuild(org, project, number)
  const projectQ = useProject(org, project)
  const review = useReview(org, project, number)
  // The review's note (sc-8799): every review action on this page sends it, and it clears once one is made.
  const note = useReviewNote()
  const send = (v: { action: 'approve' | 'reject'; snapshot_ids?: string[]; only?: 'added' | 'changed' | 'matching' }) =>
    review.mutate({ ...v, note: note.value }, { onSuccess: note.clear })
  const onExpired = useExpiredRefetch(q.refetch)
  const [order, setOrder] = useReviewOrder()

  const byState = useMemo(() => {
    const m = new Map<SnapshotState, SnapshotRow[]>()
    for (const s of q.data?.snapshots ?? []) {
      if (isConfigItem(s)) continue
      const list = m.get(s.state) ?? []
      list.push(s)
      m.set(s.state, list)
    }
    for (const list of m.values()) list.sort(compareForReview(order))
    return m
  }, [q.data, order])

  if (!q.data) return <QueryState error={q.error} isPending={q.isPending} />
  const { build } = q.data
  // The forge's pages for the pull (merge) request and commit.
  const repo = forgeLinks(projectQ.data?.project.forge, projectQ.data?.project.repository_url)
  const canReviewBuild = build.review_state === 'pending' && q.data.can_review !== false
  const unchanged = byState.get('unchanged') ?? []
  const configItems = q.data.snapshots.filter(isConfigItem)
  // Approving one kind of change at a time only helps when the build has more than one kind.
  const kindsOfChange = (['changed', 'added', 'removed'] as const).filter((k) => byState.get(k)?.length).length

  return (
    <div className="page page-wide">
      <div className="page-head build-head">
        <div className="build-title">
          <h1>
            Build <span className="mono">#{build.number}</span>
            {build.name !== 'default' && <span className="mono muted build-name"> {build.name}</span>}
          </h1>
          <BuildResult build={build} />
        </div>
        {canReviewBuild && (
          <div className="build-actions">
            <ReviewNoteButton note={note} />
            <Button
              variant="danger"
              loading={review.isPending && review.variables?.action === 'reject' && !review.variables.snapshot_ids && !review.variables.only}
              onClick={() => send({ action: 'reject' })}
            >
              <XIcon size={15} weight="bold" /> Reject
            </Button>
            <Button
              variant="approve"
              loading={review.isPending && review.variables?.action === 'approve' && !review.variables.snapshot_ids && !review.variables.only}
              onClick={() => send({ action: 'approve' })}
            >
              <CheckIcon size={15} weight="bold" /> Approve all
            </Button>
            <Help>Approved snapshots become the baseline for later builds on {build.branch}.</Help>
          </div>
        )}
        {canReviewBuild && <ReviewNoteField note={note} />}
      </div>

      <BuildMeta org={org} project={project} build={build} repo={repo} />
      {review.isError && <p className="field-error">{errorMessage(review.error)}</p>}

      {build.error && (
        <p className="notice" data-tone="removed">
          <strong>Build error:</strong> {build.error}
        </p>
      )}
      {build.warnings?.map((w) => (
        <p className="notice" key={w}>
          <strong>visualci.yml:</strong> {w}
        </p>
      ))}
      {build.inherited && (
        <p className="notice">
          <strong>Not this pull request&rsquo;s:</strong> {build.inherited.note}.{' '}
          <Link to="/$org/$project/builds/$number" params={{ org, project, number: build.inherited.build }}>
            Review them on #{build.inherited.build}
          </Link>
        </p>
      )}
      {build.groups && build.groups.unchanged_groups > 0 && <GroupsNotice groups={build.groups} />}
      {build.summary && <p className="build-summary">{build.summary}</p>}

      <nav className="stat-strip" aria-label="Snapshots by state">
        {groups.map((g) => {
          const count = byState.get(g.state)?.length ?? 0
          if (!count) return null
          return (
            <a key={g.state} href={`#group-${g.state}`} className="stat-cell" data-tone={g.tone}>
              <b className="mono">{n(count)}</b>
              <span>{g.title.toLowerCase()}</span>
            </a>
          )
        })}
        {unchanged.length > 0 && (
          <a href="#group-unchanged" className="stat-cell" data-tone="neutral">
            <b className="mono">{n(unchanged.length)}</b>
            <span>unchanged</span>
          </a>
        )}
        {configItems.length > 0 && (
          <a href="#group-config" className="stat-cell" data-tone="changed">
            <b className="mono">{n(configItems.length)}</b>
            <span>{configItems.length === 1 ? 'config change' : 'config changes'}</span>
          </a>
        )}
        <span className="stat-cell stat-total">
          <b className="mono">{n(build.stats.total)}</b>
          <span>total</span>
        </span>
      </nav>


      {configItems.length > 0 && (
        <section id="group-config" className="snap-group">
          <h2 className="group-title">
            Config change <span className="muted mono">{configItems.length}</span>
            <Help>This build&rsquo;s visualci.yml could hide changes the base build would show.</Help>
          </h2>
          <ul className="snap-list">
            {configItems.map((s) => (
              <SnapshotItem
                key={s.id}
                org={org}
                project={project}
                build={build}
                s={s}
                onExpired={onExpired}
                review={review}
                send={send}
              />
            ))}
          </ul>
        </section>
      )}

      {groups.map((g) => {
        const list = byState.get(g.state)
        if (!list?.length) return null
        return (
          <section key={g.state} id={`group-${g.state}`} className="snap-group">
            <div className="group-head">
              <h2 className="group-title">
                {g.title} <span className="muted mono">{list.length}</span>
                {g.state === 'changed' && list.length > 1 && (
                  <span className="seg seg-sm group-order" role="radiogroup" aria-label="Order">
                    {REVIEW_ORDERS.map((o) => (
                      <button key={o} type="button" role="radio" aria-checked={order === o} className="seg-btn" onClick={() => setOrder(o)}>
                        {o === 'change' ? 'Largest first' : 'Name'}
                      </button>
                    ))}
                  </span>
                )}
              </h2>
              {canReviewBuild && kindsOfChange > 1 && (g.state === 'changed' || g.state === 'added') && list.some((s) => !s.review) && (
                <Button
                  size="sm"
                  variant="ghost"
                  loading={review.isPending && review.variables?.only === g.state}
                  onClick={() => send({ action: 'approve', only: g.state as 'changed' | 'added' })}
                >
                  <CheckIcon size={14} weight="bold" /> Approve all {g.state}
                </Button>
              )}
              {canReviewBuild && g.state === 'changed' && list.filter((s) => s.matches && !s.review).length > 1 && (
                <Button
                  size="sm"
                  variant="ghost"
                  loading={review.isPending && review.variables?.only === 'matching'}
                  onClick={() => send({ action: 'approve', only: 'matching' })}
                  title="Changes made only of changes merged pull requests approved"
                >
                  <CheckIcon size={14} weight="bold" /> Approve all matching
                </Button>
              )}
            </div>
            <ul className="snap-list">
              {list.map((s) => (
                <SnapshotItem
                  key={s.id}
                  org={org}
                  project={project}
                  build={build}
                  s={s}
                  onExpired={onExpired}
                  review={review}
                  send={send}
                />
              ))}
            </ul>
          </section>
        )
      })}

      {unchanged.length > 0 && (
        <details id="group-unchanged" className="snap-group unchanged-group" open={unchanged.length === build.stats.total}>
          <summary className="group-title">
            Unchanged <span className="muted mono">{unchanged.length}</span>
          </summary>
          <ul className="thumb-grid">
            {unchanged.map((s) => (
              <li key={s.id}>
                <Link
                  to="/$org/$project/builds/$number/snapshots/$id"
                  params={{ org, project, number, id: s.id }}
                  className="thumb-tile"
                >
                  {s.kind === 'text' ? (
                    <TextThumb s={s} />
                  ) : (
                    <span className="thumb">
                      {s.thumbnail_url && (
                        <PresignedImg src={s.thumbnail_url} alt="" loading="lazy" onExpired={onExpired} />
                      )}
                    </span>
                  )}
                  <span className="mono thumb-name" title={s.name}>
                    {s.name}
                  </span>
                </Link>
              </li>
            ))}
          </ul>
        </details>
      )}

      {build.stats.total === 0 && (
        <p className="muted">This build has no snapshots{build.state === 'receiving' ? ' yet' : ''}.</p>
      )}

      {(q.data.reviews?.length ?? 0) > 0 && <Reviews reviews={q.data.reviews ?? []} />}
    </div>
  )
}

const actionLabel: Record<string, string> = { approve: 'Approved', reject: 'Rejected', variant: 'Variant', ignore: 'Ignored' }

/** Who reviewed the build: "Approved · visualci dogfood (agent) via @ada · 2 hours ago". */
function Reviews({ reviews }: { reviews: BuildReview[] }) {
  return (
    <section className="snap-group">
      <h2 className="group-title">Reviews</h2>
      <ul className="build-reviews">
        {reviews.map((r, i) => (
          <li key={i}>
            <strong>{actionLabel[r.action] ?? r.action}</strong>
            <span className="muted">by {r.by}</span>
            <span className="muted" title={fullDate(r.created_at)}>
              {timeAgo(r.created_at)}
            </span>
            {r.note && <q className="review-note">{r.note}</q>}
          </li>
        ))}
      </ul>
    </section>
  )
}

function BuildMeta({ org, project, build, repo }: { org: string; project: string; build: BuildDetail; repo: ReturnType<typeof forgeLinks> }) {
  return (
    <div className="build-meta">
      <span className="meta-item">
        <GitBranchIcon size={15} aria-hidden />
        <span className="mono">{build.branch || 'unknown branch'}</span>
      </span>
      {build.pr_number != null && (
        <span className="meta-item">
          <GitPullRequestIcon size={15} aria-hidden />
          <Link
            to="/$org/$project/pulls/$number"
            params={{ org, project, number: build.pr_number }}
            className="mono"
            title="Everything this pull request changes, across all its builds"
          >
            #{build.pr_number}
          </Link>
          {repo && (
            <a href={repo.pr(build.pr_number)} target="_blank" rel="noreferrer" className="muted">
              on {repo.label}
            </a>
          )}
        </span>
      )}
      <span className="meta-item">
        <GitCommitIcon size={15} aria-hidden />
        {repo ? (
          <a href={repo.commit(build.commit_sha)} target="_blank" rel="noreferrer" className="mono">
            {shortSha(build.commit_sha)}
          </a>
        ) : (
          <span className="mono" title={build.commit_sha}>
            {shortSha(build.commit_sha)}
          </span>
        )}
      </span>
      <span className="meta-item">
        <ArrowBendDownRightIcon size={15} aria-hidden />
        {build.base_build_number != null ? (
          <span>
            compared with{' '}
            <Link
              to="/$org/$project/builds/$number"
              params={{ org, project, number: build.base_build_number }}
              className="mono"
            >
              #{build.base_build_number}
            </Link>
          </span>
        ) : (
          <span className="muted">no base build</span>
        )}
      </span>
      <span className="meta-item muted" title={environmentTitle(build)}>
        {build.mode === 'local' && <Pill tone="accent">Local</Pill>} {environmentLabel(build.environment)}
        {build.environment_info?.dirty ? ' · uncommitted changes' : ''}
        {build.mode === 'local' && (
          <Help>
            Approving sets the baseline on {build.branch}: screenshots for {environmentLabel(build.environment)} runs,
            PDFs and text for every run.
          </Help>
        )}
      </span>
      <span className="meta-item muted" title={fullDate(build.created_at)}>
        {timeAgo(build.created_at)}
      </span>
      <span className="meta-item muted">
        {build.ci_mode} mode{build.config && ', from visualci.yml'}
      </span>
      {build.config && (
        <details className="build-config">
          <summary>visualci.yml</summary>
          <CodeBlock code={JSON.stringify(build.config, null, 2)} label="visualci.yml, as sent with this build" />
        </details>
      )}
    </div>
  )
}

const kindIcon = { document: FileTextIcon, image: ImageIcon, text: TextAaIcon }

/** The build's "visualci.yml" item: its settings could hide changes, so it's reviewed like one. */
const isConfigItem = (s: Pick<SnapshotRow, 'platform'>) => s.platform === 'visualci'

const formatGlyph = { json: '{ }', html: '</>', text: 'Aa' } as const
export const formatLabel = { json: 'JSON', html: 'HTML', text: 'text' } as const

/** Text snapshots have no image: a tile with the format in its place. */
function TextThumb({ s, large }: { s: SnapshotRow; large?: boolean }) {
  const format = s.format ?? 'text'
  return (
    <span className={`thumb thumb-text${large ? ' thumb-lg' : ''}`} data-format={format} aria-hidden>
      <span className="mono">{formatGlyph[format]}</span>
    </span>
  )
}

function SnapshotItem({
  org,
  project,
  build,
  s,
  onExpired,
  review,
  send,
}: {
  org: string
  project: string
  build: BuildDetail
  s: SnapshotRow
  onExpired: () => void
  review: ReturnType<typeof useReview>
  send: (v: { action: 'approve' | 'reject'; snapshot_ids?: string[] }) => void
}) {
  const KindIcon = kindIcon[s.kind] ?? FileTextIcon
  const busy = review.isPending && review.variables?.snapshot_ids?.[0] === s.id
  return (
    <li className="snap-item" data-review={s.review ?? undefined}>
      <Link
        to="/$org/$project/builds/$number/snapshots/$id"
        params={{ org, project, number: build.number, id: s.id }}
        className="snap-link"
      >
        {isConfigItem(s) ? (
          <span className="thumb thumb-text thumb-lg" aria-hidden>
            <GearSixIcon size={22} />
          </span>
        ) : s.kind === 'text' ? (
          <TextThumb s={s} large />
        ) : (
          <span className="thumb thumb-lg">
            {s.thumbnail_url && <PresignedImg src={s.thumbnail_url} alt="" loading="lazy" onExpired={onExpired} />}
          </span>
        )}
        <span className="snap-body">
          <span className="snap-name mono">{s.name}</span>
          {s.matched_environment && (
            <span className="snap-sub muted">matched {environmentLabel(s.matched_environment)}</span>
          )}
          {s.baseline_note && <span className="snap-sub muted">Baseline {s.baseline_note}</span>}
          {s.on_main_unreviewed && <span className="snap-sub muted">Already on {build.inherited?.branch ?? 'main'}, unreviewed</span>}
          {s.matches && (
            <span className="snap-sub snap-elsewhere">
              <CheckIcon size={13} weight="bold" aria-hidden /> {s.matches.label[0].toUpperCase() + s.matches.label.slice(1)}
            </span>
          )}
          {s.approved_elsewhere && (
            <span className="snap-sub snap-elsewhere">
              <CheckIcon size={13} weight="bold" aria-hidden /> {approvedElsewhereLabel(s.approved_elsewhere)}
            </span>
          )}
          <span className="snap-sub muted">
            {isConfigItem(s) ? (
              <>
                <GearSixIcon size={13} aria-hidden /> Config change
              </>
            ) : (
              <>
                <KindIcon size={13} aria-hidden /> {s.kind === 'text' ? formatLabel[s.format ?? 'text'] : s.kind}
                {s.platform && <span className="mono"> {s.platform}</span>}
              </>
            )}
            {s.kind === 'document' && (
              <span>
                {' '}
                {s.state === 'changed' && s.base_pages && s.base_pages !== s.pages
                  ? `${s.base_pages} → ${plural(s.pages, 'page')}, ${s.changed_pages} changed`
                  : s.state === 'changed'
                    ? `${s.changed_pages} of ${plural(s.pages, 'page')} changed`
                    : plural(s.pages, 'page')}
              </span>
            )}
          </span>
          {s.kind === 'text' && s.state === 'changed' && (s.lines_added || s.lines_removed) ? (
            <span className="snap-lines mono">
              {s.lines_added ? <span className="td-add">+{s.lines_added}</span> : null}
              {s.lines_removed ? <span className="td-del">−{s.lines_removed}</span> : null}
              <span className="muted">lines</span>
            </span>
          ) : null}
          {s.error && <span className="snap-error">{s.error}</span>}
        </span>
      </Link>
      <span className="snap-side">
        {s.flaky && (
          <Pill tone="neutral" title="Its content flipped back and forth over this branch's recent builds. It may differ from run to run (the time, an animation, a late font) rather than have really changed: check before approving.">
            flaky?
          </Pill>
        )}
        <StatePill state={s.state} />
        <ReviewPill review={s.review} />
        {reviewable(build, s) && (
          <span className="snap-review">
            <button
              type="button"
              className="icon-btn icon-btn-approve"
              aria-pressed={s.review === 'approved'}
              title="Approve this snapshot"
              aria-label={`Approve ${s.name}`}
              disabled={busy}
              onClick={() => send({ action: 'approve', snapshot_ids: [s.id] })}
            >
              <CheckIcon size={16} weight="bold" />
            </button>
            <button
              type="button"
              className="icon-btn icon-btn-reject"
              aria-pressed={s.review === 'rejected'}
              title="Reject this snapshot"
              aria-label={`Reject ${s.name}`}
              disabled={busy}
              onClick={() => send({ action: 'reject', snapshot_ids: [s.id] })}
            >
              <XIcon size={16} weight="bold" />
            </button>
          </span>
        )}
      </span>
    </li>
  )
}

/** Where the build ran, for a tooltip: the CI job, or the user and machine. */
function environmentTitle(build: BuildDetail) {
  const info = build.environment_info ?? {}
  if (build.environment === 'ci') return info.job_url ? `CI job: ${info.job_url}` : 'CI'
  return [info.user, info.machine].filter(Boolean).join(' on ') || build.environment
}

/** A large suite's groups: how many didn't change since the build they match, listed on demand. */
function GroupsNotice({ groups }: { groups: BuildGroups }) {
  const { org, project } = route.useParams()
  const same = groups.same_as_build
  const total = groups.unchanged_groups + groups.changed_groups.length
  const since = same ? (
    <Link to="/$org/$project/builds/$number" params={{ org, project, number: same }}>
      #{same}
    </Link>
  ) : (
    'the baseline'
  )
  return (
    <div className="notice groups-notice">
      <p>
        {groups.manifest_matched ? (
          <>Nothing changed since {since}.</>
        ) : (
          <>
            {n(groups.unchanged_groups)} of {n(total)} groups unchanged since {since}.
          </>
        )}{' '}
        <Help label="How large runs are compared">
          A run of 500 or more snapshots is compared group by group first. A group that matches its baseline isn&rsquo;t
          sent again, and costs 1 credit.
        </Help>
      </p>
      {!groups.manifest_matched && (
        <details>
          <summary>Unchanged groups</summary>
          <ul className="groups-list mono">
            {groups.unchanged_group_keys.map((k) => (
              <li key={k}>{k || '(top level)'}</li>
            ))}
          </ul>
        </details>
      )}
    </div>
  )
}
