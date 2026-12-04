//! Processing a finalized build: confirm its uploads, wait for its renders, compare each snapshot with its baseline,
//! carry forward or source what it didn't send, conclude, and charge.

use std::collections::{BTreeMap, HashMap, HashSet};

use laravel::db;
use laravel::model::update;
use visualci_core::manifest::{self, Entry};

use super::baselines::{self, Resolved};
use super::build_settings::{BuildSettings, CONFIG_INVALID, ConfigInvalid, Source};
use super::builds::{
    CREDITS_PER_GROUP_CHECK, CREDITS_PER_IMAGE_DIFF, CREDITS_PER_RENDERED_PAGE, CREDITS_PER_SNAPSHOT_CHECK,
    CREDITS_PER_TEXT_DIFF, EMPTY_BUILD, Stats,
};
use super::compare::{compare, mark_failed, record_config_change};
use super::credits::{self, Spender};
use super::groups::{self, Candidate};
use super::snapshots::{CONFIG_PLATFORM, is_change, is_config_item};
use crate::events::{BuildStoppedForCredits, CreditsRanOut};
use crate::models::{Build, Organization, Project, Render, Snapshot};
use crate::storage::BlobStore;

/// A local run the expiry finished keeps saying so.
pub const LOCAL_FINISHED: &str = "Local run, finished without `visualci build finalize`: nothing new arrived for an \
hour, so VisualCI compared what it had, as a subset (nothing counts as removed). `visualci test -- <command>` \
finalizes a run when it ends.";

/// `error_code` of a build that wasn't compared because its organization had no credits left.
pub const OUT_OF_CREDITS: &str = "out_of_credits";

/// What a build used, by kind of work.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Usage {
    pub snapshot_checks: i64,
    pub text_diffs: i64,
    pub image_diffs: i64,
    pub rendered_pages: i64,
    /// Groups that matched their baselines, or 1 for a whole-manifest match.
    #[serde(default)]
    pub groups_checked: i64,
}

impl Usage {
    #[must_use]
    pub fn credits(&self) -> i64 {
        self.snapshot_checks * CREDITS_PER_SNAPSHOT_CHECK
            + self.groups_checked * CREDITS_PER_GROUP_CHECK
            + self.text_diffs * CREDITS_PER_TEXT_DIFF
            + self.image_diffs * CREDITS_PER_IMAGE_DIFF
            + self.rendered_pages * CREDITS_PER_RENDERED_PAGE
    }

    /// "120 snapshots checked, 2 image diffs, 3 pages drawn", leaving out what's zero.
    #[must_use]
    pub fn describe(&self) -> String {
        let plural = |n: i64, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
        [
            (self.snapshot_checks, "snapshot checked", "snapshots checked"),
            (self.groups_checked, "group checked", "groups checked"),
            (self.text_diffs, "text diff", "text diffs"),
            (self.image_diffs, "image diff", "image diffs"),
            (self.rendered_pages, "page drawn", "pages drawn"),
        ]
        .into_iter()
        .filter(|(n, _, _)| *n > 0)
        .map(|(n, one, many)| plural(n, one, many))
        .collect::<Vec<_>>()
        .join(", ")
    }
}

/// Hold the build's advisory lock until the transaction ends. Only short transactions take it: charging, concluding,
/// and reviews, which must not interleave with a conclusion. A whole processing run holds [`exclusive`] instead.
///
/// # Errors
/// On a database error.
pub async fn lock(build_id: i64) -> laravel::Result<()> {
    // 1447249201 is "VCI1": a namespace for VisualCI's build locks.
    db::query!("SELECT pg_advisory_xact_lock(1447249201, ({build_id} % 2147483647)::int)").select().await?;
    Ok(())
}

/// How long [`exclusive`] holds a build without hearing from its run. A live run renews it every
/// [`HEARTBEAT_SECONDS`]; a run that ends releases it, and one whose worker was killed (a deploy, an out-of-memory
/// kill) stops renewing it, so the build is free again within this time and the sweep runs it again. (A lock held for a
/// whole run's timeout kept a killed run's build stuck for 20 minutes.)
pub const HOLD_SECONDS: i64 = 60;

/// How often a run renews its hold on the build.
const HEARTBEAT_SECONDS: u64 = 15;

/// How long the note to run a build again lasts ([`run`]): longer than any run.
const AGAIN_MINUTES: i64 = 20;

/// How long a processing job waits for another run of the same build. Then it leaves that run a note to process the
/// build again when it's done ([`exclusive`]), rather than hold a worker while it waits.
pub const JOB_WAIT_SECONDS: i64 = 10;

/// The note a job leaves when another run holds the build: run it again once that run is done.
fn again_key(build_id: i64) -> String {
    format!("builds.process-again:{build_id}")
}

/// Run `work` while holding the build's processing lock, waiting up to `wait_seconds` for it (0 tries once): one
/// worker (or one early comparison, or the demo reset) works on a build at a time. The lock is a row in the cache
/// store, taken and released in statements of their own, so the work runs outside any transaction: its downloads,
/// decoding and diffing hold no database connection and no row locks, and its writes commit as they go (an upload
/// registering the same blob never waits for a run). Released when `work` ends, fails or is dropped. After releasing
/// it, a job that gave up waiting meanwhile is queued again.
///
/// # Errors
/// [`laravel::cache::LockTimeout`] when another run holds the build for longer than `wait_seconds`, or `work`'s error.
pub async fn exclusive<T, F, Fut>(build_id: i64, wait_seconds: i64, work: F) -> laravel::Result<T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = laravel::Result<T>>,
{
    let timing = Hold { seconds: HOLD_SECONDS, heartbeat: std::time::Duration::from_secs(HEARTBEAT_SECONDS) };
    exclusive_with(build_id, wait_seconds, timing, work).await
}

/// How long [`exclusive`] holds a build, and how often it renews the hold. Tests use shorter ones.
#[derive(Clone, Copy, Debug)]
pub struct Hold {
    pub seconds: i64,
    pub heartbeat: std::time::Duration,
}

/// The name of a build's processing lock ([`exclusive`]).
fn processing_lock_name(build_id: i64) -> String {
    format!("builds.process:{build_id}")
}

/// A build's processing lock, to see whether a run holds it.
fn processing_lock(build_id: i64) -> laravel::Result<laravel::cache::Lock> {
    use laravel::time::ToSpan;
    laravel::cache::lock(&processing_lock_name(build_id), 1.seconds())
}

/// [`exclusive`] with its timing given.
///
/// # Errors
/// As [`exclusive`].
pub async fn exclusive_with<T, F, Fut>(build_id: i64, wait_seconds: i64, hold: Hold, work: F) -> laravel::Result<T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = laravel::Result<T>>,
{
    use laravel::time::ToSpan;
    let lock = laravel::cache::lock(&processing_lock_name(build_id), hold.seconds.seconds())?;
    let out = lock
        .block(wait_seconds.seconds())
        .get(|| async {
            // Renew the hold while the work runs, so it lapses soon after a killed worker stops renewing it.
            let heartbeat = async {
                loop {
                    tokio::time::sleep(hold.heartbeat).await;
                    match lock.refresh().await {
                        Ok(true) => {}
                        Ok(false) => tracing::warn!(build_id, "the build's processing lock lapsed during a run"),
                        Err(e) => tracing::warn!(build_id, error = %e, "renewing the build's processing lock failed"),
                    }
                }
            };
            let work = work();
            tokio::pin!(heartbeat, work);
            loop {
                tokio::select! {
                    out = &mut work => break out,
                    _ = &mut heartbeat => {}
                }
            }
        })
        .await;
    if !matches!(&out, Err(e) if e.is::<laravel::cache::LockTimeout>())
        && laravel::cache::pull::<bool>(&again_key(build_id)).await?.is_some()
    {
        Box::pin(crate::jobs::process_build::ProcessBuild { build_id }.dispatch().into_future()).await?;
    }
    out
}

/// What `ProcessBuild` does: charge what the build used so far, stop it when its organization is out of credits, and
/// otherwise process it as far as it can go ([`process`]) under [`exclusive`]. A failure fails the build. When another
/// run holds the build past [`JOB_WAIT_SECONDS`], that run processes it again when it's done, so a render that finished
/// during it isn't missed.
///
/// # Errors
/// On a database or queue error.
pub async fn run(build_id: i64, store: &BlobStore, renderer_version: &str) -> laravel::Result<()> {
    use laravel::time::ToSpan;
    let id = build_id;
    // Charge what the build has used so far ([`charge`] is its own short transaction): the organization's row is
    // locked only while it's charged, and what's charged stays charged if the run fails.
    let build = Build::find_or_fail(id).await?;
    if build.state != "processing" {
        return Ok(());
    }
    Box::pin(charge(&build)).await?;
    // Out of credits part-way (a large build's pages): stop here rather than draw the rest. Outside any transaction,
    // so billing's listeners (an automatic reload charges the card) run on committed data.
    let build = stop_if_out_of_credits(Build::find_or_fail(id).await?).await?;
    if build.state == "failed" {
        drop_unneeded_renders(id).await?;
        return finished(id, build.project_id).await;
    }
    let work = move || async move {
        let build = Build::find_or_fail(id).await?;
        if build.state != "processing" {
            return Ok(false);
        }
        // Boxed: processing's future is large, and the lock's own future holds it.
        Box::pin(process(build, store, renderer_version)).await
    };
    let busy = |r: &laravel::Result<bool>| matches!(r, Err(e) if e.is::<laravel::cache::LockTimeout>());
    let mut result = Box::pin(exclusive(id, JOB_WAIT_SECONDS, work)).await;
    if busy(&result) {
        // Leave the note first, then try once more: either this run takes the build, or whoever holds it now finds
        // the note when it releases it.
        laravel::cache::put(&again_key(id), true, AGAIN_MINUTES.minutes()).await?;
        result = Box::pin(exclusive(id, 0, work)).await;
    }
    match result {
        Ok(true) => finished(id, build.project_id).await?,
        Ok(false) => {
            tracing::debug!(build_id = id, "build waiting for renders");
            // Some of its snapshots may have been compared: its page shows the progress
            crate::live::tell(build.project_id, Some(id)).await;
        }
        Err(e) if e.is::<laravel::cache::LockTimeout>() => {
            tracing::info!(build_id = id, "another run is processing the build; it runs it again when it's done");
        }
        Err(e) if e.is::<super::shutdown::Stopped>() => {
            // The build's lock is released (`exclusive` has returned), so the next worker takes it straight away.
            tracing::info!(build_id = id, "stopped for a shutdown; queued the build again");
            Box::pin(crate::jobs::process_build::ProcessBuild { build_id: id }.dispatch().into_future()).await?;
        }
        Err(e) => {
            tracing::error!(build_id = id, error = %e, "processing a build failed");
            let error = Some(e.to_string());
            if let Some(mut build) = Build::find(id).await? {
                update!(build { state: "failed", error }).await?;
            }
            crate::events::BuildChanged { build_id: id }.dispatch().await?;
        }
    }
    Ok(())
}

/// How many snapshots a run compares between credit checks: a build that runs out part-way overruns by at most this
/// many comparisons (and the builds of the organization running at the same moment).
pub const CREDIT_CHECK_EVERY: usize = 200;

/// Charge what the build has used so far and, when its organization is now out of credits, stop it as `run` does
/// (billing's listeners get their chance to reload first). `true` when it stopped. Outside any transaction.
async fn stop_part_way(build: &Build) -> laravel::Result<bool> {
    charge(build).await?;
    let project = Project::find_or_fail(build.project_id).await?;
    let org = Organization::find_or_fail(project.organization_id).await?;
    if !credits::out_of_credits_for(&org, Spender::of(&project)).await? {
        return Ok(false);
    }
    let build = stop_if_out_of_credits(Build::find_or_fail(build.id).await?).await?;
    if build.state != "failed" {
        return Ok(false);
    }
    drop_unneeded_renders(build.id).await?;
    Ok(true)
}

/// Fail a processing build whose stored `visualci.yml` no longer validates, rather than compare it with settings it
/// wasn't sent: its `error` names the field and the problem (shown by get_build, its page and its check's title), and
/// its queued renders that nothing else waits on are dropped.
///
/// # Errors
/// On a database error.
async fn fail_for_config(mut build: Build, invalid: &ConfigInvalid) -> laravel::Result<()> {
    tracing::warn!(build = build.id, reason = %invalid.reason, "stored visualci.yml no longer validates; failing the build");
    let error = Some(invalid.to_string());
    let completed_at = Some(laravel::now().timestamp());
    update!(build {
        state: "failed",
        conclusion: Some("failed".to_string()),
        review_state: "none",
        error_code: Some(CONFIG_INVALID.to_string()),
        error,
        completed_at,
    })
    .await?;
    drop_unneeded_renders(build.id).await
}

/// The build concluded (or stopped): billing hears what was spent, and its checks, comment and pages follow.
async fn finished(build_id: i64, project_id: i64) -> laravel::Result<()> {
    // The build's check and live pages first: billing's listeners (an automatic pack, the low-credit emails) call
    // Stripe and the outbox, and mustn't hold them up.
    crate::events::BuildChanged { build_id }.dispatch().await?;
    if let Some(project) = Project::find(project_id).await? {
        crate::events::CreditsSpent { organization_id: project.organization_id }.dispatch().await?;
    }
    Ok(())
}

/// A document's base, drawn the way the head is drawn.
enum Redraw {
    Ready(Box<Snapshot>),
    Waiting,
}

/// Documents compare with their base drawn the same way. When the head renders differently (its visualci.yml sets
/// another engine or DPI, or the renderer was upgraded), the base's PDF is drawn again with the head's settings. A base
/// that can't be drawn again (its file may be gone) compares with the render it has.
async fn redraw_base(
    settings: &BuildSettings<'_>,
    renderer_version: &str,
    head: &Snapshot,
    base: &Snapshot,
) -> laravel::Result<Redraw> {
    if head.kind != "document" || base.kind != "document" {
        return Ok(Redraw::Ready(Box::new(base.clone())));
    }
    let head_key = settings.renderer_key(head.engine.as_deref(), renderer_version);
    let base_key = match base.render_id {
        Some(id) => Render::find(id).await?.map(|r| r.renderer),
        None => None,
    };
    let Some(blob) = base.source_blob.clone() else { return Ok(Redraw::Ready(Box::new(base.clone()))) };
    if base_key.as_deref() == Some(head_key.as_str()) {
        return Ok(Redraw::Ready(Box::new(base.clone())));
    }
    let render = super::renders::find_or_queue(
        settings.project.id,
        &base.source_fingerprint,
        &head_key,
        &blob,
        Some(head.build_id),
    )
    .await?;
    Ok(match render.state.as_str() {
        "done" => {
            let mut redrawn = base.clone();
            redrawn.render_id = Some(render.id);
            Redraw::Ready(Box::new(redrawn))
        }
        "failed" => Redraw::Ready(Box::new(base.clone())),
        _ => Redraw::Waiting,
    })
}

/// Record which approval row a snapshot was compared with (for "approved locally by …").
async fn set_baseline_id(snapshot: &mut Snapshot, row: Option<i64>) -> laravel::Result<()> {
    if snapshot.baseline_id != row {
        update!(snapshot { baseline_id: row }).await?;
    }
    Ok(())
}

/// The build whose settings count as approved for builds anchored on `build`: the build itself, unless its
/// "visualci.yml" item wasn't approved, in which case the build that item was compared with (and so on).
async fn approved_settings_build(mut build: Build) -> laravel::Result<Build> {
    for _ in 0..20 {
        let item = Snapshot::query()
            .filter(Snapshot::build_id.eq(build.id) & Snapshot::platform.eq(CONFIG_PLATFORM))
            .first()
            .await?;
        let approved = matches!(build.review_state.as_str(), "approved" | "auto_approved");
        let Some(item) = item.filter(|i| !approved && i.review.as_deref() != Some("approved")) else {
            return Ok(build);
        };
        let Some(base_id) = item.meta.get("base_build_id").and_then(serde_json::Value::as_i64) else {
            return Ok(build);
        };
        build = Build::find_or_fail(base_id).await?;
    }
    Ok(build)
}

/// Images sent without a fingerprint (sc-8999) take their blob's pixel fingerprint before anything compares them,
/// computed from the file (and kept on the blob, [`super::blobs::image_infos`]) where the blob has none yet: a new file,
/// or a re-encoded one with the same pixels, which stays its own blob under its own hash. Each file is decoded once,
/// outside any transaction, and the snapshots are updated in one statement. A file that isn't an image fails its
/// snapshots, as comparing it would.
///
/// # Errors
/// On a database or storage error.
async fn fill_image_fingerprints(
    snapshots: &mut [Snapshot],
    missing: &[String],
    store: &BlobStore,
) -> laravel::Result<()> {
    let needs = |s: &Snapshot| {
        s.kind == "image"
            && s.source_fingerprint.is_empty()
            && !matches!(s.state.as_str(), "failed" | "removed")
            && s.source_blob.as_ref().is_some_and(|b| !missing.contains(b))
    };
    let mut shas: Vec<String> = snapshots.iter().filter(|s| needs(s)).filter_map(|s| s.source_blob.clone()).collect();
    if shas.is_empty() {
        return Ok(());
    }
    shas.sort_unstable();
    shas.dedup();
    let mut found: HashMap<String, Result<String, String>> = HashMap::new();
    let mut unread = Vec::new();
    for chunk in shas.chunks(10_000) {
        for blob in crate::models::Blob::query().filter(crate::models::Blob::sha256.is_in(chunk.to_vec())).get().await?
        {
            match blob.pixel_fingerprint.clone() {
                Some(fp) => {
                    found.insert(blob.sha256.clone(), Ok(fp));
                }
                None => unread.push(blob),
            }
        }
    }
    // New files are downloaded a few at a time and decoded off the runtime's threads (incident, 4 Dec 2026: one at a
    // time on the runtime, a new project's first build held the only worker for minutes).
    for (sha, info) in super::blobs::image_infos(unread, store).await? {
        found.insert(sha, info.map(|(fp, _, _)| fp));
    }
    let mut rows: Vec<(i64, String)> = Vec::new();
    for snapshot in snapshots.iter_mut().filter(|s| needs(s)) {
        match snapshot.source_blob.as_ref().and_then(|b| found.get(b)) {
            Some(Ok(fp)) => {
                snapshot.source_fingerprint.clone_from(fp);
                rows.push((snapshot.id, fp.clone()));
            }
            Some(Err(e)) => mark_failed(snapshot, &format!("the image couldn't be read: {e}")).await?,
            None => mark_failed(snapshot, "the file was never uploaded").await?,
        }
    }
    for chunk in rows.chunks(10_000) {
        db::query!(
            "UPDATE snapshots s SET source_fingerprint = v.fingerprint, updated_at = now() \
             FROM (VALUES {...chunk(0, 1)}) AS v (id, fingerprint) WHERE s.id = v.id"
        )
        .update()
        .await?;
    }
    Ok(())
}

/// Queue (or find) a document's render. A PDF sent without a fingerprint (sc-8999) takes its blob's, from an earlier
/// render of the file; a file never drawn before is drawn under its own hash (the same bytes always draw the same), and
/// the renderer reports its fingerprint ([`super::renders::complete`]).
///
/// # Errors
/// On a database error.
async fn queue_render(project_id: i64, renderer: &str, snapshot: &mut Snapshot) -> laravel::Result<Render> {
    let blob = snapshot.source_blob.clone().unwrap_or_default();
    if snapshot.source_fingerprint.is_empty()
        && let Some(source_fingerprint) = crate::models::Blob::find(blob.clone()).await?.and_then(|b| b.pdf_fingerprint)
    {
        update!(snapshot { source_fingerprint }).await?;
    }
    let key = if snapshot.source_fingerprint.is_empty() { blob.clone() } else { snapshot.source_fingerprint.clone() };
    super::renders::find_or_queue(project_id, &key, renderer, &blob, Some(snapshot.build_id)).await
}

/// Once a document's render is done: a PDF sent without a fingerprint takes the one the renderer reported for its
/// file, or the file's hash when it reported none (an older renderer), as the CLI fingerprints a PDF it can't parse.
///
/// # Errors
/// On a database error.
async fn fill_document_fingerprint(snapshot: &mut Snapshot) -> laravel::Result<()> {
    if !snapshot.source_fingerprint.is_empty() {
        return Ok(());
    }
    let blob = snapshot.source_blob.clone().unwrap_or_default();
    let reported = crate::models::Blob::find(blob.clone()).await?.and_then(|b| b.pdf_fingerprint);
    let source_fingerprint = reported.unwrap_or(blob);
    update!(snapshot { source_fingerprint }).await
}

/// Process a finalized build as far as it can go: confirm uploads, queue renders, and once every render is done,
/// compare and conclude. Returns whether the build concluded (false while renders are outstanding). The caller holds
/// [`exclusive`]; this runs outside any transaction, so storage requests, decoding and diffing never hold a database
/// connection or a row lock (blob rows above all, which uploads register). Per-snapshot results commit as they go and
/// are safe to write again (a run killed part-way is run again); the conclusion is one short transaction at the end.
///
/// # Errors
/// On a database or storage error.
#[allow(clippy::too_many_lines)]
pub async fn process(build: Build, store: &BlobStore, renderer_version: &str) -> laravel::Result<bool> {
    if build.state != "processing" {
        return Ok(build.state == "completed");
    }
    let project = Project::find_or_fail(build.project_id).await?;
    let settings = match BuildSettings::new(&project, &build) {
        Ok(s) => s,
        Err(invalid) => {
            fail_for_config(build, &invalid).await?;
            return Ok(true);
        }
    };
    let id = build.id;
    // The "visualci.yml" item is worked out again below.
    db::query!("DELETE FROM snapshots WHERE build_id = {id} AND platform = 'visualci'").delete().await?;
    // A CI build sent nothing, on a commit an earlier build of its suite compared (a rerun of only the failed jobs):
    // it shows that build's result rather than failing as empty.
    if let Some(done) = Box::pin(super::reruns::follow(&build)).await? {
        return Ok(done);
    }
    let mut snapshots: Vec<Snapshot> = Snapshot::query()
        .filter(Snapshot::build_id.eq(id))
        .order_by(Snapshot::name.asc())
        .order_by(Snapshot::platform.asc())
        .get()
        .await?;

    // Confirm the uploads the build needs: sources of snapshots that have no render.
    let needed: Vec<String> = snapshots
        .iter()
        .filter(|s| s.render_id.is_none() && s.state != "removed")
        .filter_map(|s| s.source_blob.clone())
        .collect();
    let started = std::time::Instant::now();
    let missing = super::blobs::confirm_uploads(store, &needed).await?;
    fill_image_fingerprints(&mut snapshots, &missing, store).await?;
    let fingerprints_ms = started.elapsed().as_millis();

    let mut waiting = false;
    for snapshot in &mut snapshots {
        if snapshot.state == "failed" || snapshot.state == "removed" {
            continue;
        }
        let blob_missing = snapshot.source_blob.as_ref().is_some_and(|b| missing.contains(b));
        if snapshot.kind == "document" {
            if snapshot.render_id.is_none() {
                if blob_missing {
                    mark_failed(snapshot, "the PDF was never uploaded").await?;
                    continue;
                }
                let key = settings.renderer_key(snapshot.engine.as_deref(), renderer_version);
                let render = queue_render(project.id, &key, snapshot).await?;
                let render_id = Some(render.id);
                update!(snapshot { render_id }).await?;
            }
            let render = Render::find_or_fail(snapshot.render_id.unwrap_or_default()).await?;
            match render.state.as_str() {
                "done" => fill_document_fingerprint(snapshot).await?,
                "failed" => {
                    let error = format!("rendering failed: {}", render.error.unwrap_or_default());
                    mark_failed(snapshot, &error).await?;
                }
                _ => waiting = true,
            }
        } else if blob_missing {
            mark_failed(snapshot, "the file was never uploaded").await?;
        }
    }
    if waiting {
        return Ok(false);
    }

    // Each snapshot's own baseline, and the anchor build ("compared with #N").
    let (resolved, anchor) = baselines::resolve(&build, &project).await?;
    let base_build_id = anchor.as_ref().map(|a| a.id);
    let baseline_rows: HashMap<(String, String), i64> =
        resolved.iter().filter_map(|(k, r)| r.row.as_ref().map(|row| (k.clone(), row.id))).collect();
    let originals: HashMap<(String, String), Snapshot> =
        resolved.iter().map(|(k, Resolved { snapshot, .. })| (k.clone(), snapshot.clone())).collect();
    let mut base_snapshots: HashMap<(String, String), Snapshot> =
        resolved.into_iter().map(|(key, r)| (key, r.snapshot)).collect();

    for snapshot in snapshots.iter().filter(|s| s.state != "failed") {
        let key = (snapshot.name.clone(), snapshot.platform.clone());
        if let Some(base) = base_snapshots.get(&key) {
            match redraw_base(&settings, renderer_version, snapshot, base).await? {
                Redraw::Ready(b) => {
                    base_snapshots.insert(key, *b);
                }
                Redraw::Waiting => waiting = true,
            }
        }
    }
    if waiting {
        return Ok(false);
    }

    let compare_started = std::time::Instant::now();
    let mut seen = HashSet::new();
    let mut compared = 0usize;
    for mut snapshot in snapshots {
        seen.insert((snapshot.name.clone(), snapshot.platform.clone()));
        if snapshot.state == "failed" {
            // A failure stands for the version it was compared with (baselines: approving it keeps that baseline), and
            // its page shows that version beside the error: a test that crashed (sc-9177) or a file that never came.
            let key = (snapshot.name.clone(), snapshot.platform.clone());
            if let Some(base) = base_snapshots.get(&key)
                && snapshot.base_snapshot_id != Some(base.id)
            {
                let base_snapshot_id = Some(base.id);
                update!(snapshot { base_snapshot_id }).await?;
            }
            continue;
        }
        // Out of credits part-way through a large build: stop between batches rather than compare the rest
        // (sc-9146). Document builds already stop between render waits, in `run`.
        // A deploy is replacing this worker: stop here, and `run` queues the build again for another worker, which
        // processes it from the start (comparing a snapshot again replaces its pages).
        if super::shutdown::stopping() {
            return Err(super::shutdown::Stopped.into());
        }
        compared += 1;
        if compared.is_multiple_of(CREDIT_CHECK_EVERY) && Box::pin(stop_part_way(&build)).await? {
            return Ok(true);
        }
        let key = (snapshot.name.clone(), snapshot.platform.clone());
        match Box::pin(compare(&mut snapshot, store, &settings, base_snapshots.get(&key))).await {
            Ok(()) => set_baseline_id(&mut snapshot, baseline_rows.get(&key).copied()).await?,
            Err(e) => {
                tracing::warn!(build = id, snapshot = snapshot.id, error = %e, "comparing a snapshot failed");
                mark_failed(&mut snapshot, &format!("comparison failed: {e}")).await?;
            }
        }
    }

    let compare_ms = compare_started.elapsed().as_millis();
    let finish_started = std::time::Instant::now();

    // What the build didn't send: a subset build (CI skipped the jobs whose inputs didn't change) and the groups that
    // matched their baselines carry it forward unchanged; anything else was removed.
    let carry = groups::carry(&build).await?;
    let grouping = groups::grouping(build.group_depth);
    let sent_keys: HashSet<String> = seen.iter().map(|(name, _)| grouping.key(name)).collect();
    let mut carried: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut removed: Vec<(String, String)> = Vec::new();
    for key in base_snapshots.keys() {
        if seen.contains(key) {
            continue;
        }
        if build.subset || carry.covers(&key.0) {
            carried.entry(grouping.key(&key.0)).or_default().push(key.clone());
        } else {
            removed.push(key.clone());
        }
    }
    // A carried group the build sent nothing of, whose baselines one earlier build holds exactly, is read from that
    // build: no rows are written for it (docs/design-storage.md).
    let mut candidates = BTreeMap::new();
    for (group, keys) in &carried {
        if sent_keys.contains(group) || build.mode != "ci" {
            continue;
        }
        let bases: Vec<&Snapshot> = keys.iter().filter_map(|k| base_snapshots.get(k)).collect();
        let unchanged_render =
            keys.iter().all(|k| base_snapshots.get(k).map(|b| b.render_id) == originals.get(k).map(|o| o.render_id));
        if bases.len() != keys.len() || !unchanged_render {
            continue;
        }
        let entries: Vec<Entry> = bases.iter().map(|s| groups::entry_of(s)).collect();
        let Some(g) = manifest::groups(&entries, grouping).into_iter().next() else { continue };
        candidates.insert(group.clone(), Candidate { base_ids: bases.iter().map(|b| b.id).collect(), hash: g.hash });
    }
    let sourced = groups::holders(build.project_id, &candidates).await?;
    groups::record_sources(id, &candidates, &sourced).await?;
    for (group, keys) in &carried {
        if sourced.contains_key(group) {
            continue;
        }
        for key in keys {
            let Some(base) = base_snapshots.get(key) else { continue };
            Box::pin(carry_forward(&build, &settings, store, base)).await?;
        }
    }
    for (name, platform) in &removed {
        let Some(base) = base_snapshots.get(&(name.clone(), platform.clone())) else { continue };
        let pid = laravel::str::uuid7();
        let (kind, fingerprint, blob, render_id, environment) =
            (&base.kind, &base.source_fingerprint, &base.source_blob, base.render_id, &base.environment);
        let group_key = grouping.key(name);
        let (base_id, baseline_id) = (base.id, baseline_rows.get(&(name.clone(), platform.clone())).copied());
        db::query!(
            "INSERT INTO snapshots (pid, build_id, group_key, name, platform, kind, source_fingerprint, source_blob, \
               render_id, environment, state, base_snapshot_id, baseline_id) \
             VALUES ({pid}, {id}, {group_key}, {name}, {platform}, {kind}, {fingerprint}, {blob}, {render_id}, \
               {environment}, 'removed', {base_id}, {baseline_id}) \
             ON CONFLICT (build_id, name, platform) DO NOTHING"
        )
        .insert()
        .await?;
    }

    // The file's settings: a loosening ci_mode it can't use, ignore rules that matched nothing, and whether they hide
    // more than the base build's (then the build gets a "visualci.yml" item to review).
    let mut warnings = settings.config_warnings();
    let names: Vec<String> = super::snapshots::of_build(id).await?.into_iter().map(|s| s.name).collect();
    if settings.scoped_rules().0 == Source::File {
        for rule in settings.unmatched_rules(names.iter().map(String::as_str)) {
            warnings.push(format!(
                "The ignore rule for {:?} in visualci.yml matched no snapshot in this build. Globs match snapshot \
                 names as VisualCI shows them, without the root of the uploaded path.",
                rule.snapshots
            ));
        }
    }
    // Compare the settings with the anchor's approved ones: when the anchor's own visualci.yml item wasn't approved,
    // with the settings that item was compared with.
    if let Some(a) = &anchor {
        let base = approved_settings_build(a.clone()).await?;
        // A base whose own file no longer validates can't say what it hid: compare with the project's settings, and
        // say so in the build's warnings.
        let base_settings = BuildSettings::new(&project, &base).unwrap_or_else(|invalid| {
            warnings.push(format!(
                "Build #{}'s visualci.yml, which this build's settings are compared with, no longer validates ({}), \
                 so they were compared with the project's settings instead.",
                base.number, invalid.reason
            ));
            BuildSettings::of_project(&project)
        });
        if settings.hides_more_than(&base_settings) {
            let base_item = Snapshot::query()
                .filter(Snapshot::build_id.eq(base.id) & Snapshot::platform.eq(CONFIG_PLATFORM))
                .first()
                .await?;
            record_config_change(
                id,
                base.id,
                base_item.map(|s| s.id),
                &base_settings.review_settings(),
                &settings.review_settings(),
            )
            .await?;
        }
    }

    // Changes made only of changes merged pull requests approved say so (a hint). A failure here costs the hint, never
    // the build.
    if let Err(e) = super::matching::mark(store, &build).await {
        tracing::warn!(build = id, error = %e, "matching approved changes");
    }

    // A local run the expiry finished keeps saying so.
    let earlier: Vec<String> = serde_json::from_value(build.warnings.clone()).unwrap_or_default();
    if earlier.iter().any(|w| w == LOCAL_FINISHED) {
        warnings.push(LOCAL_FINISHED.to_string());
    }
    let has_base = !base_snapshots.is_empty();

    let warnings = serde_json::json!(warnings);

    // The conclusion, in one short transaction of database work only, under the build's advisory lock (a review takes
    // it too): still processing (another run may have concluded it), it's charged, its unchanged groups are read from
    // the builds that hold them, and it's concluded, all or nothing.
    let concluded = Box::pin(db::transaction(async |_| {
        lock(id).await?;
        let mut build = Build::find_or_fail(id).await?;
        if build.state != "processing" {
            return Ok(build.state == "completed");
        }
        // What depends on the build's own rows comes before sourcing deletes the unchanged ones: the charge, and
        // whether it sent anything (an empty build fails). The build's advisory lock is held already.
        Box::pin(charge_locked(&build)).await?;
        let sent: i64 = db::query!(
            "SELECT COUNT(*) FROM snapshots WHERE build_id = {id} AND NOT carried_forward AND state <> 'removed' \
               AND platform <> 'visualci'"
        )
        .scalar()
        .await?
        .unwrap_or(0);
        groups::source_unchanged(&build).await?;

        let warnings = warnings.clone();
        update!(build { warnings }).await?;
        let build = conclude(build, &project.default_branch, base_build_id, has_base, sent).await?;
        if build.review_state == "auto_approved" {
            // Nothing to review (or the default branch's first build): its changes are the baselines now.
            let all = super::snapshots::of_build(build.id).await?;
            let changes: Vec<&Snapshot> = all.iter().filter(|s| !is_config_item(s)).collect();
            baselines::record(&build, &changes, None, None, "auto").await?;
        }
        Ok(true)
    }))
    .await;
    // Where a slow run's time went: uploads and fingerprints, comparing, and the rest up to the conclusion.
    tracing::info!(
        build = id,
        snapshots = seen.len(),
        fingerprints_ms,
        compare_ms,
        finish_ms = finish_started.elapsed().as_millis(),
        total_ms = started.elapsed().as_millis(),
        "processed a build"
    );
    concluded
}

/// Carry a base snapshot forward into a build as its own row, compared with the base (unchanged).
async fn carry_forward(
    build: &Build,
    settings: &BuildSettings<'_>,
    store: &BlobStore,
    base: &Snapshot,
) -> laravel::Result<()> {
    let (id, pid) = (build.id, laravel::str::uuid7());
    let group_key = groups::grouping(build.group_depth).key(&base.name);
    let (name, platform, kind, format, fingerprint, blob, render_id, engine, rules, environment, threshold, aa, meta) = (
        &base.name,
        &base.platform,
        &base.kind,
        &base.format,
        &base.source_fingerprint,
        &base.source_blob,
        base.render_id,
        &base.engine,
        &base.ignore_rules,
        &base.environment,
        base.threshold,
        base.ignore_anti_aliasing,
        &base.meta,
    );
    // A second run of this processing (the job retried after a run that stopped part-way) finds the row there
    // already: it compares it again only when that run stopped before comparing it.
    let inserted = db::query!(
        "INSERT INTO snapshots (pid, build_id, group_key, name, platform, kind, format, source_fingerprint, source_blob, \
           render_id, engine, ignore_rules, environment, threshold, ignore_anti_aliasing, meta, state, carried_forward) \
         VALUES ({pid}, {id}, {group_key}, {name}, {platform}, {kind}, {format}, {fingerprint}, {blob}, {render_id}, \
           {engine}, {rules}, {environment}, {threshold}, {aa}, {meta}, 'pending', true) \
         ON CONFLICT (build_id, name, platform) DO NOTHING"
    )
    .insert()
    .await?
    .rows_affected();
    let mut carried = Snapshot::query()
        .filter(Snapshot::build_id.eq(id) & Snapshot::name.eq(name.as_str()) & Snapshot::platform.eq(platform.as_str()))
        .first()
        .await?
        .ok_or_else(|| laravel::Error::msg("the carried snapshot wasn't saved"))?;
    if inserted == 0 && !(carried.carried_forward && carried.state == "pending") {
        return Ok(());
    }
    if let Err(e) = compare(&mut carried, store, settings, Some(base)).await {
        tracing::warn!(build = id, snapshot = carried.id, error = %e, "carrying a snapshot forward failed");
        mark_failed(&mut carried, &format!("comparison failed: {e}")).await?;
    }
    Ok(())
}

/// Count snapshot states (a config item counts apart).
#[must_use]
pub fn stats_of(snapshots: &[Snapshot]) -> Stats {
    let mut stats = Stats::default();
    for s in snapshots {
        if is_config_item(s) {
            stats.config += usize::from(is_change(s));
            continue;
        }
        stats.total += 1;
        match s.state.as_str() {
            "unchanged" => stats.unchanged += 1,
            "changed" => stats.changed += 1,
            "added" => stats.added += 1,
            "removed" => stats.removed += 1,
            "ignored" => stats.ignored += 1,
            "failed" => stats.failed += 1,
            _ => stats.pending += 1,
        }
    }
    stats
}

/// Count snapshot states, set the conclusion and review state, and mark the build completed. `sent` is how many
/// snapshots the build was sent itself: none means the upload found nothing, which mustn't pass as "unchanged".
async fn conclude(
    mut build: Build,
    default_branch: &str,
    base_build_id: Option<i64>,
    has_base: bool,
    sent: i64,
) -> laravel::Result<Build> {
    let all = super::snapshots::of_build(build.id).await?;
    let stats = stats_of(&all);
    let empty = sent == 0 && !build.allow_empty;
    let conclusion = if stats.failed > 0 || empty {
        "failed"
    } else if stats.changes() > 0 {
        "changes"
    } else {
        "unchanged"
    };
    // Nothing becomes a baseline unreviewed. Only a CI build on the default branch with nothing to compare against
    // (the project's first) is approved as it is. Another branch's first build waits for review: its approvals reach
    // the default branch only when its pull request merges (`baselines::record_merge`). A local run's changes always
    // wait for review: approving one sets the baseline for its branch and environment.
    let first_on_default = build.mode == "ci" && !has_base && build.branch == default_branch;
    let review_state = match conclusion {
        "failed" => "none",
        "unchanged" => "auto_approved",
        _ if first_on_default => "auto_approved",
        _ => "pending",
    };
    let stats = serde_json::to_value(&stats).unwrap_or_default();
    let error = empty.then(|| EMPTY_BUILD.to_string());
    let (conclusion, review_state) = (Some(conclusion.to_string()), review_state.to_string());
    let completed_at = Some(laravel::now().timestamp());
    update!(build { state: "completed", conclusion, review_state, base_build_id, stats, completed_at, error }).await?;
    Ok(build)
}

/// Recount after a review action changed snapshot states (an ignored change, an accepted variant).
///
/// # Errors
/// On a database error.
pub async fn recount(mut build: Build) -> laravel::Result<Build> {
    let all = super::snapshots::of_build(build.id).await?;
    let stats = stats_of(&all);
    let changes = stats.changes();
    let stats = serde_json::to_value(&stats).unwrap_or_default();
    if build.conclusion.as_deref() == Some("changes") && changes == 0 {
        let review_state =
            if build.review_state == "pending" { "auto_approved".to_string() } else { build.review_state.clone() };
        update!(build { stats, conclusion: Some("unchanged".to_string()), review_state }).await?;
    } else {
        update!(build { stats }).await?;
    }
    Ok(build)
}

/// Charge the organization for this build: every snapshot it sent (carried-forward snapshots weren't sent), the text
/// and image diffs it computed, the PDF pages it drew and the groups it checked. Charges only what wasn't charged
/// before (an early comparison charges as it goes), and records the total in `builds.charged`.
///
/// # Errors
/// On a database error.
pub async fn charge(build: &Build) -> laravel::Result<()> {
    // Its own short transaction under the build's advisory lock (a savepoint inside the conclusion's), so two charges
    // of one build (a run's, an early comparison's) never both charge the same delta.
    db::transaction(async |_| {
        lock(build.id).await?;
        charge_locked(build).await
    })
    .await
}

async fn charge_locked(build: &Build) -> laravel::Result<()> {
    let project = Project::find_or_fail(build.project_id).await?;
    let mut fresh = Build::find_or_fail(build.id).await?;
    let charged: Usage = serde_json::from_value(fresh.charged.clone()).unwrap_or_default();
    let id = build.id;
    let row = db::query!(
        "SELECT \
           (SELECT COUNT(*) FROM snapshots WHERE build_id = {id} AND NOT carried_forward AND state <> 'removed')::BIGINT AS checks, \
           (SELECT COUNT(*) FROM snapshots WHERE build_id = {id} AND NOT carried_forward AND kind = 'text' AND state = 'changed')::BIGINT AS text_diffs, \
           (SELECT COALESCE(SUM(jsonb_array_length(r.pages)), 0) FROM renders r \
             WHERE r.id IN (SELECT render_id FROM snapshots WHERE build_id = {id}) AND r.made_by_build_id = {id})::BIGINT AS pages, \
           (SELECT COUNT(DISTINCT d.id) FROM diffs d JOIN snapshot_pages p ON p.diff_id = d.id \
             JOIN snapshots s ON s.id = p.snapshot_id WHERE s.build_id = {id} AND d.made_by_build_id = {id})::BIGINT AS image_diffs"
    )
    .select_one()
    .await?;
    let get = |name: &str| -> i64 { row.as_ref().and_then(|r| r.try_get(name).ok()).unwrap_or(0) };
    let usage = Usage {
        snapshot_checks: get("checks"),
        text_diffs: get("text_diffs"),
        image_diffs: get("image_diffs"),
        rendered_pages: get("pages"),
        groups_checked: groups::checks(&fresh).await?,
    };
    let delta = Usage {
        snapshot_checks: (usage.snapshot_checks - charged.snapshot_checks).max(0),
        text_diffs: (usage.text_diffs - charged.text_diffs).max(0),
        image_diffs: (usage.image_diffs - charged.image_diffs).max(0),
        rendered_pages: (usage.rendered_pages - charged.rendered_pages).max(0),
        groups_checked: (usage.groups_checked - charged.groups_checked).max(0),
    };
    let amount = delta.credits();
    if amount > 0 {
        let reference = format!("build {}/{}: {}", project.slug, build.number, delta.describe());
        credits::spend(
            project.organization_id,
            amount,
            "build",
            Some(&reference),
            Some(Spender::of(&project)),
            Some(build.id),
        )
        .await?;
    }
    let total = Usage {
        snapshot_checks: usage.snapshot_checks.max(charged.snapshot_checks),
        text_diffs: usage.text_diffs.max(charged.text_diffs),
        image_diffs: usage.image_diffs.max(charged.image_diffs),
        rendered_pages: usage.rendered_pages.max(charged.rendered_pages),
        groups_checked: usage.groups_checked.max(charged.groups_checked),
    };
    let charged = serde_json::to_value(total).unwrap_or_default();
    update!(fresh { charged }).await?;
    Ok(())
}

/// Fail a build that's processing when its organization is out of credits, after billing's chance to reload (the
/// `CreditsRanOut` event's listeners run first). Billing's listeners hear `BuildStoppedForCredits` (the monthly email).
///
/// # Errors
/// On a database error.
pub async fn stop_if_out_of_credits(mut build: Build) -> laravel::Result<Build> {
    if build.state != "processing" {
        return Ok(build);
    }
    let project = Project::find_or_fail(build.project_id).await?;
    let spender = Spender::of(&project);
    let org = Organization::find_or_fail(project.organization_id).await?;
    if !credits::out_of_credits_for(&org, spender).await? {
        return Ok(build);
    }
    CreditsRanOut { organization_id: org.id }.dispatch().await?;
    let org = Organization::find_or_fail(org.id).await?;
    if !credits::out_of_credits_for(&org, spender).await? {
        return Ok(build);
    }
    let plan = crate::billing::plan_by_id(&org.plan);
    let what_now = if plan.credit_packs {
        "Buy a credit pack on the billing page, or raise the limit on automatic reloads."
    } else {
        "Upgrade to Team on the billing page, or wait for the allowance to renew on the 1st."
    };
    let error = Some(format!(
        "{} has used this month's {} credits on the {} plan and has no pack credits left, so this build wasn't \
         compared. {what_now}",
        org.name,
        credits::thousands(super::credit_overrides::allowance_of(org.id, &org.plan).await?),
        plan.name
    ));
    update!(build { state: "failed", error_code: Some(OUT_OF_CREDITS.to_string()), error }).await?;
    BuildStoppedForCredits { build_id: build.id, organization_id: org.id }.dispatch().await?;
    Ok(build)
}

/// A build stopped: its queued renders that no other receiving or processing build waits on aren't drawn, and the
/// ones another build waits on are charged to that build.
///
/// # Errors
/// On a database error.
pub async fn drop_unneeded_renders(build_id: i64) -> laravel::Result<()> {
    let id = build_id;
    db::query!(
        "UPDATE renders SET state = 'failed', error = 'its build ran out of credits', updated_at = now() \
         WHERE state = 'queued' AND id IN (SELECT render_id FROM snapshots WHERE build_id = {id}) \
           AND NOT EXISTS (SELECT 1 FROM snapshots s JOIN builds b ON b.id = s.build_id \
             WHERE s.render_id = renders.id AND s.build_id <> {id} AND b.state IN ('receiving', 'processing'))"
    )
    .update()
    .await?;
    // A render another build still waits for stays queued, and that build pays for its pages: this one is charged now,
    // without them.
    db::query!(
        "UPDATE renders SET made_by_build_id = (SELECT MIN(s.build_id) FROM snapshots s JOIN builds b ON b.id = s.build_id \
           WHERE s.render_id = renders.id AND s.build_id <> {id} AND b.state IN ('receiving', 'processing')) \
         WHERE state = 'queued' AND made_by_build_id = {id}"
    )
    .update()
    .await?;
    Ok(())
}

/// How long a build may wait for its next upload or shard before it's given up on.
pub const ABANDON_AFTER_MINUTES: i32 = 60;

/// The error an abandoned build carries.
pub const ABANDONED: &str = "Nothing arrived for this build for an hour, so VisualCI gave up on it: the CI job most \
likely stopped (or failed) before `visualci build finalize`. Re-run the job to send a new build.";

/// Builds nothing arrived for in [`ABANDON_AFTER_MINUTES`] (in one project, or everywhere): CI builds fail with
/// [`ABANDONED`]; local runs (which often end without finalizing) are finished as subsets and processed. Their checks
/// and pages follow (`BuildChanged`). Returns how many it expired.
///
/// # Errors
/// On a database or queue error.
pub async fn expire_abandoned(project_id: Option<i64>) -> laravel::Result<usize> {
    let minutes = ABANDON_AFTER_MINUTES;
    let ids =
        |rows: Vec<laravel::db::AnyRow>| -> Vec<i64> { rows.iter().filter_map(|r| r.try_get("id").ok()).collect() };
    let failed = ids(db::query!(
        "UPDATE builds b SET state = 'failed', conclusion = 'failed', review_state = 'none', error = {ABANDONED}, \
           completed_at = now(), updated_at = now() \
         WHERE b.mode <> 'local' AND b.state = 'receiving' AND ({project_id}::BIGINT IS NULL OR b.project_id = {project_id}) \
           AND GREATEST(b.updated_at, \
             COALESCE((SELECT MAX(s.updated_at) FROM snapshots s WHERE s.build_id = b.id), b.created_at)) \
             < now() - make_interval(mins => {minutes}) \
         RETURNING b.id"
    )
    .select()
    .await?);
    let finished = ids(db::query!(
        "UPDATE builds b SET state = 'processing', subset = true, allow_empty = true, \
           warnings = b.warnings || jsonb_build_array({LOCAL_FINISHED}::TEXT), finalized_at = now(), updated_at = now() \
         WHERE b.mode = 'local' AND b.state = 'receiving' AND ({project_id}::BIGINT IS NULL OR b.project_id = {project_id}) \
           AND GREATEST(b.updated_at, \
             COALESCE((SELECT MAX(s.updated_at) FROM snapshots s WHERE s.build_id = b.id), b.created_at)) \
             < now() - make_interval(mins => {minutes}) \
         RETURNING b.id"
    )
    .select()
    .await?);
    for id in &failed {
        crate::events::BuildChanged { build_id: *id }.dispatch().await?;
    }
    for id in &finished {
        let build = stop_if_out_of_credits(Build::find_or_fail(*id).await?).await?;
        if build.state == "processing" {
            crate::jobs::process_build::ProcessBuild { build_id: *id }.dispatch().await?;
        } else {
            crate::events::BuildChanged { build_id: *id }.dispatch().await?;
        }
    }
    Ok(failed.len() + finished.len())
}

/// The error a build carries when the GitHub Actions run sending it ended without finalizing it. Its first clause,
/// up to ", so ", is the check's title.
#[must_use]
pub fn run_ended_error(conclusion: &str, run_url: &str) -> String {
    let how = match conclusion {
        "cancelled" => "was cancelled",
        "timed_out" => "timed out",
        _ => "failed",
    };
    format!(
        "The CI run sending this build {how}, so VisualCI closed it before `visualci build finalize`: {run_url}. \
         Re-run the job to send a new build."
    )
}

/// Close the builds a GitHub Actions run was still sending when it ended without succeeding: CI builds of these
/// projects for `head_sha` that are still receiving and whose job link is that run (another workflow failing on the
/// same commit leaves them alone). They fail with [`run_ended_error`], as the sweep's abandoned builds do, and their
/// checks and pages follow. Returns how many it closed; safe to run twice.
///
/// # Errors
/// On a database or queue error.
pub async fn close_for_ended_run(
    project_ids: &[i64],
    head_sha: &str,
    run_url: &str,
    conclusion: &str,
) -> laravel::Result<usize> {
    let error = run_ended_error(conclusion, run_url);
    let (sha, url) = (head_sha.to_string(), run_url.trim_end_matches('/').to_lowercase());
    let mut ids = Vec::new();
    for &project_id in project_ids {
        let rows = db::query!(
            "UPDATE builds b SET state = 'failed', conclusion = 'failed', review_state = 'none', error = {error}, \
               completed_at = now(), updated_at = now() \
             WHERE b.project_id = {project_id} AND b.commit_sha = {sha} AND b.mode <> 'local' \
               AND b.state = 'receiving' AND rtrim(lower(b.environment_info->>'job_url'), '/') = {url} \
             RETURNING b.id"
        )
        .select()
        .await?;
        ids.extend(rows.iter().filter_map(|r| r.try_get::<i64>("id").ok()));
    }
    for id in &ids {
        crate::events::BuildChanged { build_id: *id }.dispatch().await?;
    }
    Ok(ids.len())
}

/// Compare some of a build's snapshots now, before it's finalized: a local run checks each test's snapshots as the test
/// makes them. Snapshots whose files haven't arrived or whose PDFs are still rendering come back `pending`; ask again.
/// Finalizing compares everything again, so these results are never the final word.
///
/// # Errors
/// `Ok(Err(message))` when the organization is out of credits; `Err` on a database or storage error.
pub async fn compare_now(
    build: &Build,
    store: &BlobStore,
    renderer_version: &str,
    wanted: &[(String, String)],
) -> laravel::Result<Result<Vec<Snapshot>, String>> {
    let project = Project::find_or_fail(build.project_id).await?;
    if build.state == "receiving" {
        let org = Organization::find_or_fail(project.organization_id).await?;
        if credits::out_of_credits_for(&org, Spender::of(&project)).await? {
            return Ok(Err(format!(
                "{} is out of VisualCI credits, so snapshots can't be compared: its billing page has the fix (the \
                 build's `blocked` says more)",
                org.name
            )));
        }
    }
    let settings = match BuildSettings::new(&project, build) {
        Ok(s) => s,
        Err(invalid) => return Ok(Err(invalid.to_string())),
    };
    let mut snapshots: Vec<Snapshot> = super::snapshots::of_build(build.id)
        .await?
        .into_iter()
        .filter(|s| wanted.iter().any(|(n, p)| *n == s.name && *p == s.platform))
        .collect();
    if build.state != "receiving" {
        return Ok(Ok(snapshots));
    }
    let needed: Vec<String> =
        snapshots.iter().filter(|s| s.render_id.is_none()).filter_map(|s| s.source_blob.clone()).collect();
    let missing = super::blobs::confirm_uploads(store, &needed).await?;
    fill_image_fingerprints(&mut snapshots, &missing, store).await?;
    let (resolved, _) = baselines::resolve(build, &project).await?;
    let mut out = Vec::with_capacity(snapshots.len());
    for mut snapshot in snapshots {
        if snapshot.source_blob.as_ref().is_some_and(|b| missing.contains(b)) {
            out.push(snapshot);
            continue;
        }
        if snapshot.kind == "document" {
            if snapshot.render_id.is_none() {
                let key = settings.renderer_key(snapshot.engine.as_deref(), renderer_version);
                let render = queue_render(project.id, &key, &mut snapshot).await?;
                let render_id = Some(render.id);
                update!(snapshot { render_id }).await?;
            }
            let render = Render::find_or_fail(snapshot.render_id.unwrap_or_default()).await?;
            match render.state.as_str() {
                "done" => fill_document_fingerprint(&mut snapshot).await?,
                "failed" => {
                    let error = format!("rendering failed: {}", render.error.unwrap_or_default());
                    mark_failed(&mut snapshot, &error).await?;
                    out.push(snapshot);
                    continue;
                }
                _ => {
                    out.push(snapshot);
                    continue;
                }
            }
        }
        let key = (snapshot.name.clone(), snapshot.platform.clone());
        let row = resolved.get(&key).and_then(|r| r.row.as_ref().map(|row| row.id));
        let base = match resolved.get(&key) {
            Some(r) => match redraw_base(&settings, renderer_version, &snapshot, &r.snapshot).await? {
                Redraw::Ready(b) => Some(*b),
                Redraw::Waiting => {
                    out.push(snapshot);
                    continue;
                }
            },
            None => None,
        };
        match compare(&mut snapshot, store, &settings, base.as_ref()).await {
            Ok(()) => set_baseline_id(&mut snapshot, row).await?,
            Err(e) => {
                tracing::warn!(build = build.id, snapshot = snapshot.id, error = %e, "comparing a snapshot early failed")
            }
        }
        out.push(snapshot);
    }
    // Charge for what this did (snapshot checks, diffs, pages drawn); finalizing charges only the rest.
    charge(build).await?;
    Ok(Ok(out))
}

/// The warning on a local build nobody reviewed for [`LOCAL_IDLE_DAYS`].
pub const LOCAL_IDLE: &str = "Closed without review: a local build, idle for 7 days.";
/// How long a local build waits for its own person's review before it leaves the waiting lists.
pub const LOCAL_IDLE_DAYS: i32 = 7;
/// A build still processing this long after its last change, with no run holding it, is run again: its job's dispatch
/// was lost, or its run's worker was killed (a deploy) and the job's next attempt found the dead run's hold still there
/// and left it a note it never read (4 Dec 2026, build 1069). A live run renews its hold, so it's never run twice.
pub const RESTART_AFTER_MINUTES: i32 = 3;
/// A build still processing this long after it was finalized fails: something keeps it from finishing.
pub const GIVE_UP_AFTER_HOURS: i32 = 6;
/// The error on a build that never finished processing.
pub const STUCK: &str = "This build didn't finish comparing within 6 hours, so VisualCI stopped it. Re-run the CI job \
to send it again; if it happens again, tell us with `support_send`.";

/// What a sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    pub expired: usize,
    pub idle_local_closed: usize,
    pub restarted: usize,
    pub stuck_failed: usize,
}

/// The sweep the scheduler runs every few minutes: expire abandoned builds ([`expire_abandoned`]), close local builds
/// idle for a week, run again builds processing with no change for [`RESTART_AFTER_MINUTES`] (a lost dispatch, a
/// crashed worker), and fail builds still processing [`GIVE_UP_AFTER_HOURS`] after they were finalized.
///
/// # Errors
/// On a database or queue error.
pub async fn sweep() -> laravel::Result<Swept> {
    let expired = expire_abandoned(None).await?;
    let days = LOCAL_IDLE_DAYS;
    let idle: Vec<i64> = db::query!(
        "UPDATE builds b SET review_state = 'closed', warnings = b.warnings || jsonb_build_array({LOCAL_IDLE}::TEXT), \
           updated_at = now() \
         WHERE b.mode = 'local' AND b.review_state = 'pending' \
           AND GREATEST(b.updated_at, \
             COALESCE((SELECT MAX(s.updated_at) FROM snapshots s WHERE s.build_id = b.id), b.created_at)) \
             < now() - make_interval(days => {days}) \
         RETURNING b.id"
    )
    .select_as()
    .await?;
    let hours = GIVE_UP_AFTER_HOURS;
    let stuck: Vec<i64> = db::query!(
        "UPDATE builds SET state = 'failed', conclusion = 'failed', review_state = 'none', error = {STUCK}, \
           completed_at = now(), updated_at = now() \
         WHERE state = 'processing' AND COALESCE(finalized_at, created_at) < now() - make_interval(hours => {hours}) \
         RETURNING id"
    )
    .select_as()
    .await?;
    let minutes = RESTART_AFTER_MINUTES;
    let restart: Vec<i64> = db::query!(
        "SELECT id FROM builds WHERE state = 'processing' AND updated_at < now() - make_interval(mins => {minutes}) \
         ORDER BY id"
    )
    .select_as()
    .await?;
    for id in idle.iter().chain(&stuck) {
        crate::events::BuildChanged { build_id: *id }.dispatch().await?;
    }
    let mut restarted = 0;
    for id in restart {
        if processing_lock(id)?.is_locked().await? {
            continue;
        }
        crate::jobs::process_build::ProcessBuild { build_id: id }.dispatch().await?;
        restarted += 1;
    }
    Ok(Swept { expired, idle_local_closed: idle.len(), restarted, stuck_failed: stuck.len() })
}
