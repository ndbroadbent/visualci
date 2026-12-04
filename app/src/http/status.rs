//! `GET /status`: the deployed commit and how the background work is keeping up, for uptime checks and alerts (each
//! number has a threshold in Gatus). The data side's numbers; subdomains' (emails, sign-up notices, forge syncs) join
//! them in the same answer.

use axum::Json;
use laravel::db;
use serde_json::{Value, json};

/// The commit this build of the app came from (`BUILD_SHA` at compile time).
pub const COMMIT: &str = match option_env!("BUILD_SHA") {
    Some(sha) => sha,
    None => "dev",
};

/// How long one process reuses its answer: `/status` is anonymous and its query counts rows across several tables, so
/// a flood of requests runs it at most once per this many seconds per process instead of once each. Gatus polls every
/// minute. Not under `APP_ENV=testing`, whose tests change rows and read the numbers again at once.
const REUSE_SECONDS: u64 = 10;

/// How long a failed query is remembered: a database that hangs or fails is asked at most this often per process,
/// and requests meanwhile get the 503 at once.
const FAILURE_SECONDS: u64 = 2;
/// How long one request asking the database stops others asking too (they get the last answer meanwhile): past it,
/// the request is taken to have died (a timeout, a client gone), and the next one asks.
const ASKING_SECONDS: u64 = 15;
/// The oldest answer ever given: past it a request asks the database itself, whoever else is asking.
const OLDEST_SECONDS: u64 = 60;

/// The last answer and when, the last failure's time, and since when a request has been asking the database. The lock
/// is held only to read or write these, never across the query.
#[derive(Default)]
struct Reused {
    answer: Option<(std::time::Instant, Value)>,
    failed: Option<std::time::Instant>,
    asking_since: Option<std::time::Instant>,
}

fn reused() -> std::sync::MutexGuard<'static, Reused> {
    static LAST: std::sync::OnceLock<std::sync::Mutex<Reused>> = std::sync::OnceLock::new();
    LAST.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clears `asking_since` however the asking request ends, its future dropped (a timeout, a client gone) included.
struct Asking;

impl Drop for Asking {
    fn drop(&mut self) {
        reused().asking_since = None;
    }
}

/// What a `/status` request does: reuse the last answer, give the last failure, or ask the database (then marked as
/// asking since `now`).
#[derive(Debug, PartialEq)]
enum Decision {
    Reuse(Value),
    Failed,
    Ask,
}

fn decide(r: &mut Reused, now: std::time::Instant) -> Decision {
    use std::time::Duration;
    let age = |at: std::time::Instant| now.saturating_duration_since(at);
    let asking = r.asking_since.is_some_and(|at| age(at) < Duration::from_secs(ASKING_SECONDS));
    match (&r.answer, r.failed) {
        (Some((at, body)), _) if age(*at) < Duration::from_secs(REUSE_SECONDS) => Decision::Reuse(body.clone()),
        (_, Some(at)) if age(at) < Duration::from_secs(FAILURE_SECONDS) => Decision::Failed,
        (Some((at, body)), _) if asking && age(*at) < Duration::from_secs(OLDEST_SECONDS) => {
            Decision::Reuse(body.clone())
        }
        _ => {
            r.asking_since = Some(now);
            Decision::Ask
        }
    }
}

/// [`numbers`], reused for [`REUSE_SECONDS`]: while one request asks the database (for at most [`ASKING_SECONDS`]),
/// others get the last answer, never one older than [`OLDEST_SECONDS`]. A failure is reused for [`FAILURE_SECONDS`].
/// The cache-store numbers ([`add_oauth_numbers`]) are read with the database's and reused with them, so anonymous
/// requests don't each read the store. The live stream fields are this process's own and always fresh.
async fn cached() -> laravel::Result<Value> {
    use std::time::Instant;
    if matches!(laravel::config().app.env, laravel::config::app::Environment::Testing) {
        let mut body = numbers().await.map(|Json(v)| v)?;
        add_oauth_numbers(&mut body).await;
        return Ok(body);
    }
    let reuse = match decide(&mut reused(), Instant::now()) {
        Decision::Reuse(body) => Some(Ok(body)),
        Decision::Failed => Some(Err(laravel::Error::msg("the database didn't answer a moment ago"))),
        Decision::Ask => None,
    };
    let mut body = match reuse {
        Some(answer) => answer?,
        None => {
            let guard = Asking;
            let asked = match numbers().await {
                Ok(Json(mut body)) => {
                    add_oauth_numbers(&mut body).await;
                    Ok(body)
                }
                Err(e) => Err(e),
            };
            let mut r = reused();
            match asked {
                Ok(body) => {
                    r.answer = Some((Instant::now(), body.clone()));
                    r.failed = None;
                    drop(r);
                    drop(guard);
                    body
                }
                Err(e) => {
                    r.failed = Some(Instant::now());
                    drop(r);
                    drop(guard);
                    return Err(e);
                }
            }
        }
    };
    body["live_streams_open"] = json!(super::live::STREAMS.open());
    body["live_listener"] = json!(crate::live::listener_state());
    Ok(body)
}

/// Numbers read from the cache store (reused with the database's for [`REUSE_SECONDS`]): GitHub's hook addresses' age, OAuth registrations refused in the
/// last hour (any limit: an alert means a flood, or a platform outgrowing its allowance), how much of each known
/// platform's pool for unverified addresses is used today, and how old OpenAI's published egress ranges are (`-1`
/// when never read).
async fn add_oauth_numbers(body: &mut Value) {
    body["github_hook_addresses_seconds"] = json!(hook_addresses_age().await);
    body["oauth_registrations_refused_last_hour"] = json!(crate::auth::oauth::refused_last_hour().await);
    if let Some(limits) = laravel::config().get::<crate::config::Limits>() {
        body["oauth_platform_unverified_used_today"] =
            Value::Object(crate::auth::oauth::platform_unverified_used(limits).await);
    }
    body["platform_addresses_seconds"] = json!(crate::auth::platforms::openai_age_seconds().await.unwrap_or(-1));
}

/// How long ago GitHub's webhook addresses were read (`-1` when never): the hourly refresh keeps it under an hour.
async fn hook_addresses_age() -> i64 {
    match laravel::cache::get::<i64>("github:hook-addresses-at").await {
        Ok(Some(at)) => laravel::now().timestamp().as_second() - at,
        _ => -1,
    }
}

pub async fn status() -> axum::response::Response {
    use axum::response::IntoResponse;
    match cached().await.map(Json) {
        Ok(body) => body.into_response(),
        // Every connection busy, or the database down: a fast 503 that Gatus alerts on, never a hang.
        Err(e) => {
            tracing::error!(error = %e, "status: the database didn't answer");
            let mut response = (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "ok": false, "commit": COMMIT, "database": if super::busy(&e) { "busy" } else { "error" } })),
            )
                .into_response();
            response.headers_mut().insert(axum::http::header::RETRY_AFTER, super::RETRY_AFTER_SECONDS.into());
            response
        }
    }
}

async fn numbers() -> laravel::Result<Json<Value>> {
    let row = db::query!(
        "SELECT \
           (SELECT COUNT(*) FROM renders WHERE state = 'queued')::BIGINT AS renders_queued, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MIN(created_at)) FROM renders \
             WHERE state IN ('queued', 'rendering')), 0)::BIGINT AS oldest_render_seconds, \
           (SELECT COUNT(*) FROM builds WHERE state = 'processing')::BIGINT AS builds_processing, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MIN(finalized_at)) FROM builds WHERE state = 'processing'), 0)::BIGINT \
             AS oldest_processing_seconds, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MAX(updated_at)) FROM renders WHERE state = 'done'), -1)::BIGINT \
             AS last_render_seconds_ago, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MIN(GREATEST(b.updated_at, COALESCE((SELECT MAX(s.updated_at) \
             FROM snapshots s WHERE s.build_id = b.id), b.created_at)))) FROM builds b WHERE b.state = 'receiving'), 0)::BIGINT \
             AS oldest_receiving_seconds, \
           (SELECT COUNT(*) FROM build_groups g WHERE g.source_build_id IS NOT NULL AND NOT EXISTS ( \
             SELECT 1 FROM snapshots s WHERE s.build_id = g.source_build_id AND s.group_key = g.key))::BIGINT \
             AS empty_groups, \
           (SELECT COUNT(*) FROM gallery_purge_failures WHERE created_at > now() - interval '7 days')::BIGINT \
             AS gallery_purges_failed, \
           (SELECT COUNT(*) FROM failed_jobs WHERE failed_at > now() - interval '1 hour' \
             AND (payload LIKE '%forge.check%' OR payload LIKE '%forge.pr_comment%'))::BIGINT AS forge_posts_failed, \
           (SELECT COUNT(*) FROM jobs WHERE attempts >= 3 \
             AND (payload LIKE '%forge.check%' OR payload LIKE '%forge.pr_comment%'))::BIGINT AS forge_posts_retrying, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MIN(synced_at)) FROM memberships \
             WHERE source = 'github' AND synced_at IS NOT NULL), 0)::BIGINT AS oldest_forge_sync_seconds, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MIN(updated_at)) FROM repository_imports \
             WHERE finished_at IS NULL), 0)::BIGINT AS stalled_repository_import_seconds, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MIN(queued_at)) FROM access_rechecks), 0)::BIGINT \
             AS oldest_access_recheck_seconds, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MIN(received_at)) FROM deferred_webhooks), 0)::BIGINT \
             AS oldest_deferred_webhook_seconds, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MIN(github_sync_requested_at)) FROM users \
             WHERE (github_synced_at IS NULL OR github_synced_at < github_sync_requested_at) \
               AND github_sync_requested_at > now() - interval '15 minutes'), 0)::BIGINT \
             AS oldest_sign_in_sync_seconds, \
           COALESCE((SELECT EXTRACT(EPOCH FROM now() - MIN(deleted_at)) FROM projects \
             WHERE deleted_at IS NOT NULL), 0)::BIGINT AS oldest_deleted_project_unpurged_seconds"
    )
    .select_one()
    .await?
    .ok_or_else(|| laravel::Error::msg("no status row"))?;
    let get = |k: &str| -> laravel::Result<i64> { row.try_get::<i64>(k) };
    Ok(Json(json!({
        "ok": true,
        "commit": COMMIT,
        "renders_queued": get("renders_queued")?,
        "oldest_render_seconds": get("oldest_render_seconds")?,
        "builds_processing": get("builds_processing")?,
        // The builds sweep (every minute) runs a build again 3 minutes after its last progress once nothing holds it, and fails it
        // after 6 hours: past that, the sweep has stopped.
        "oldest_processing_seconds": get("oldest_processing_seconds")?,
        "last_render_seconds_ago": get("last_render_seconds_ago")?,
        // A build left receiving: the sweep fails it after an hour without uploads, so past two hours it has stopped.
        "oldest_receiving_seconds": get("oldest_receiving_seconds")?,
        // Groups a build reads from another build that has no rows for them (`groups:check`): always 0.
        "empty_groups": get("empty_groups")?,
        // Gallery purges that used up their retries in the last week: Cloudflare may serve stale screenshots.
        "gallery_purges_failed": get("gallery_purges_failed")?,
        // Checks and pull request comments the forge refused until they used up their retries, in the last hour: a pull
        // request then waits for a VisualCI check that never comes. Always 0 (3 Dec 2026: GitHub refused every check
        // waiting for review for hours, and nothing alerted). An hour, not a day, so one failure alerts for an hour and
        // then clears, rather than hiding the next one for a day (sc-9145).
        "forge_posts_failed": get("forge_posts_failed")?,
        // Posts on their third try or later, still retrying: a refusal that's about to become a failure.
        "forge_posts_retrying": get("forge_posts_retrying")?,
        // The longest any GitHub-derived membership has gone unchecked: subdomains' hourly forge sync keeps it under an
        // hour. With the scheduler down, this, the receiving and processing ages are what still alert.
        "oldest_forge_sync_seconds": get("oldest_forge_sync_seconds")?,
        // This process's live update streams (the pages' and the CLI's `--wait`), and its LISTEN connection: `stale` when
        // its probes stopped coming back for three minutes, so open pages and waits hear nothing (they then poll only
        // on a reconnection). `idle` until the first stream starts it.
        "live_streams_open": super::live::STREAMS.open(),
        "live_listener": crate::live::listener_state(),
        // The longest an unfinished pick of repositories has gone without progress: its job saves after each repository
        // (a few seconds), so past a few minutes the queue has stopped or the job died.
        "stalled_repository_import_seconds": get("stalled_repository_import_seconds")?,
        // The longest anyone a webhook queued for an access recheck has waited: the debounced run takes them within
        // about 2 minutes, and the hourly forge sync anyway, so past an hour and a bit both have stopped.
        "oldest_access_recheck_seconds": get("oldest_access_recheck_seconds")?,
        // The longest a GitHub delivery kept over its installation's rate limit has waited: the drain (every minute)
        // acts on them at the allowed rate, so past ten minutes it has stopped or the installation is flooding.
        "oldest_deferred_webhook_seconds": get("oldest_deferred_webhook_seconds")?,
        // The longest a GitHub sign-in's listing of its repositories has waited (`sign_in_sync`), among those asked for in
        // the last 15 minutes: the `sign-in` queue's worker takes it within a second or two and it gives up after 45 s,
        // so past two minutes that worker has stopped and people signing in wait for repositories that never come. (A
        // listing whose run was killed counts for 15 minutes, then not, so one lost job doesn't alert for good.)
        "oldest_sign_in_sync_seconds": get("oldest_sign_in_sync_seconds")?,
        // How long ago the oldest project still not purged was deleted: purged at 7 days by its queued job, or by the
        // daily sweep behind it, so past 8 days (691,200) both have stopped and its data outlives the promise.
        "oldest_deleted_project_unpurged_seconds": get("oldest_deleted_project_unpurged_seconds")?,
    })))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn ago(now: Instant, seconds: u64) -> Instant {
        now.checked_sub(Duration::from_secs(seconds)).expect("the clock has run long enough")
    }

    /// A request asking the database whose future is dropped (a timeout, a client gone) doesn't leave others served a
    /// stale answer for good: the guard clears it, an ask past its time no longer counts, and no answer older than a
    /// minute is given.
    #[test]
    fn a_dropped_ask_leaves_no_stale_answer() {
        let now = Instant::now() + Duration::from_secs(600);
        let answer = Some((ago(now, 30), json!({ "ok": true })));
        // Someone asking now: the 30-second-old answer meanwhile
        let mut r = Reused { answer: answer.clone(), failed: None, asking_since: Some(ago(now, 1)) };
        assert_eq!(decide(&mut r, now), Decision::Reuse(json!({ "ok": true })));
        // Their ask died 20 seconds ago: this request asks
        let mut r = Reused { answer: answer.clone(), failed: None, asking_since: Some(ago(now, 20)) };
        assert_eq!(decide(&mut r, now), Decision::Ask);
        // Someone asking, but the answer is over a minute old: ask anyway
        let mut r = Reused { answer: Some((ago(now, 70), json!({}))), failed: None, asking_since: Some(ago(now, 1)) };
        assert_eq!(decide(&mut r, now), Decision::Ask);
        // The guard clears the flag however the asking future ends
        reused().asking_since = Some(Instant::now());
        {
            let _asking = Asking;
        }
        assert!(reused().asking_since.is_none());
    }
}
