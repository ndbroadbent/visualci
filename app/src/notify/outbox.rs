//! The `emails` outbox: queueing (once per dedupe key and recipient), delivery, and what staff and `/status` read.

use laravel::db;
use laravel::queue::{Queueable, job};
use laravel::schedule::{self, Schedule};

use super::postmark;
use super::render::{About, Kind, Preference, render};
use crate::config::Postmark;

/// Who gets an email.
#[derive(Clone, Debug)]
pub enum To {
    /// The organization's billing email, or else its admins (each one's preferences apply).
    Billing(i64),
    /// One person, by user ID.
    User(i64),
    /// The organization's admins (each one's preferences apply).
    Admins(i64),
    /// An address with no account behind it yet (an invitation).
    Address(String),
}

/// The organization's admins who haven't turned this email off, with their user IDs.
async fn admins(org_id: i64, preference: Option<Preference>) -> laravel::Result<Vec<(String, Option<i64>)>> {
    let rows = match preference {
        Some(Preference::LowCredits) => {
            db::query!(
                "SELECT u.id, u.email FROM memberships m JOIN users u ON u.id = m.user_id \
                 WHERE m.organization_id = {org_id} AND m.role = 'admin' AND u.email_low_credits ORDER BY u.id"
            )
            .select()
            .await?
        }
        Some(Preference::Receipts) => {
            db::query!(
                "SELECT u.id, u.email FROM memberships m JOIN users u ON u.id = m.user_id \
                 WHERE m.organization_id = {org_id} AND m.role = 'admin' AND u.email_receipts ORDER BY u.id"
            )
            .select()
            .await?
        }
        None => {
            db::query!(
                "SELECT u.id, u.email FROM memberships m JOIN users u ON u.id = m.user_id \
                 WHERE m.organization_id = {org_id} AND m.role = 'admin' ORDER BY u.id"
            )
            .select()
            .await?
        }
    };
    rows.iter().map(|r| Ok((r.try_get::<String>("email")?, Some(r.try_get::<i64>("id")?)))).collect()
}

/// Record an email in the outbox, once per `dedupe_key` and recipient, and queue its delivery. It's rendered when it's
/// sent. Returns how many were queued: 0 when it was already queued, or everyone it would go to turned it off.
///
/// # Errors
/// On a database error.
pub async fn queue(kind: &Kind, to: To, org_id: Option<i64>, dedupe_key: &str) -> laravel::Result<usize> {
    let mut queued = 0;
    for e in outgoing(kind, to, org_id, dedupe_key).await? {
        let inserted: Option<i64> = db::query!(
            "INSERT INTO emails (kind, dedupe_key, organization_id, user_id, recipient, data) \
             VALUES ({e.name}, {e.key}, {e.org_id}, {e.user_id}, {e.address}, {e.data}) \
             ON CONFLICT (dedupe_key) DO NOTHING RETURNING id"
        )
        .scalar()
        .await?;
        queued += usize::from(inserted.is_some());
    }
    if queued > 0 {
        DeliverEmails.dispatch().await?;
    }
    Ok(queued)
}

/// [`queue`] inside the caller's transaction: the email is recorded only if the change it tells of commits, and a
/// change that commits always has its email (a plan change whose email was queued after the commit was lost when
/// queueing failed, and Stripe's retry then saw no change to tell of; sc-9146). Its recipients are read outside the
/// transaction. Delivery isn't queued: the caller dispatches [`DeliverEmails`] after the commit when this returned
/// more than 0, and the five-minute run sends it anyway.
///
/// # Errors
/// On a database error.
pub async fn queue_in(
    tx: &mut db::AnyTransaction<'_>,
    kind: &Kind,
    to: To,
    org_id: Option<i64>,
    dedupe_key: &str,
) -> laravel::Result<usize> {
    let mut queued = 0;
    for e in outgoing(kind, to, org_id, dedupe_key).await? {
        let inserted: Option<i64> = db::query!(
            tx,
            "INSERT INTO emails (kind, dedupe_key, organization_id, user_id, recipient, data) \
             VALUES ({e.name}, {e.key}, {e.org_id}, {e.user_id}, {e.address}, {e.data}) \
             ON CONFLICT (dedupe_key) DO NOTHING RETURNING id"
        )
        .scalar()
        .await?;
        queued += usize::from(inserted.is_some());
    }
    Ok(queued)
}

/// One outbox row to record.
struct Outgoing {
    name: &'static str,
    key: String,
    org_id: Option<i64>,
    user_id: Option<i64>,
    address: String,
    data: serde_json::Value,
}

/// The rows an email is recorded as: one per recipient, each with its own dedupe key.
async fn outgoing(kind: &Kind, to: To, org_id: Option<i64>, dedupe_key: &str) -> laravel::Result<Vec<Outgoing>> {
    let org_id = match to {
        To::Billing(o) | To::Admins(o) => Some(o),
        To::User(_) | To::Address(_) => org_id,
    };
    let recipients: Vec<(String, Option<i64>)> = match to {
        To::User(id) => db::query!("SELECT email FROM users WHERE id = {id}")
            .scalar::<String>()
            .await?
            .map(|e| vec![(e, Some(id))])
            .unwrap_or_default(),
        To::Billing(o) => {
            let billing: Option<String> = db::query!("SELECT billing_email FROM organizations WHERE id = {o}")
                .scalar::<Option<String>>()
                .await?
                .flatten()
                .filter(|e| !e.trim().is_empty());
            match billing {
                Some(e) => vec![(e.trim().to_string(), None)],
                None => admins(o, kind.preference()).await?,
            }
        }
        To::Admins(o) => admins(o, kind.preference()).await?,
        To::Address(a) => vec![(a, None)],
    };
    let data = serde_json::to_value(kind).map_err(|e| laravel::Error::msg(e.to_string()))?;
    let name = kind.name();
    Ok(recipients
        .into_iter()
        .map(|(address, user_id)| Outgoing {
            name,
            key: format!("{dedupe_key}:{address}"),
            org_id,
            user_id,
            address,
            data: data.clone(),
        })
        .collect())
}

/// Send pending emails, up to 50 a run. Each is claimed just before it's sent, so two runs never send one twice; a
/// failure leaves it pending for the next run, and after five attempts it's marked failed. Without a Postmark token nothing is sent.
#[derive(Queueable, Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DeliverEmails;

#[job]
impl DeliverEmails {
    async fn handle(
        self,
        postmark: laravel::config::Section<Postmark>,
        hosts: laravel::config::Section<crate::config::HostUrls>,
    ) -> laravel::Result<()> {
        let delivered = deliver(&postmark, hosts.app_url()).await;
        // The heartbeat checks the work, not just the run: an email waiting more than half an hour fails it
        let health = match &delivered {
            Err(e) => Err(e.to_string()),
            Ok(_) => match oldest_unsent_seconds().await {
                Ok(waited) if waited > STALE_SECONDS => Err(format!("the oldest unsent email has waited {waited}s")),
                Ok(_) => Ok(()),
                Err(e) => Err(e.to_string()),
            },
        };
        crate::heartbeat::push(crate::heartbeat::Heartbeat::Emails, health).await;
        delivered?;
        Ok(())
    }
}

/// How long an email may wait unsent before the heartbeat fails.
pub const STALE_SECONDS: i64 = 30 * 60;

/// Anything left over (a failed send, a worker that stopped) goes out within five minutes.
#[schedule::tasks]
fn schedule(schedule: &mut Schedule) {
    schedule.job(DeliverEmails).every_five_minutes().without_overlapping();
}

/// How long a claimed email waits before another run may take it: far longer than one send can take.
pub const RECLAIM_MINUTES: i64 = 30;
/// How long a failed send waits before it's tried again.
pub const RETRY_MINUTES: i64 = 5;

/// Send what's pending. Returns how many were sent.
///
/// # Errors
/// On a database error.
pub async fn deliver(config: &Postmark, app_url: &str) -> laravel::Result<usize> {
    let Some(token) = config.token.as_deref().filter(|t| !t.is_empty()) else { return Ok(0) };
    // Anything a crashed run left claimed after its fifth attempt has had its tries.
    let window = RECLAIM_MINUTES;
    db::query!(
        "UPDATE emails SET state = 'failed', claimed_at = NULL, \
           last_error = COALESCE(last_error, 'no result after five attempts'), updated_at = now() \
         WHERE state = 'pending' AND attempts >= 5 AND claimed_at < now() - make_interval(mins => {window}::int)"
    )
    .update()
    .await?;
    let mut sent = 0;
    // One at a time, each claimed just before it's sent: a claim only lapses after RECLAIM_MINUTES, far longer than one
    // send can take, so a slow run's later emails are never taken by the next run while it's still sending.
    for _ in 0..50 {
        let Some(r) = db::query!(
            "UPDATE emails SET claimed_at = now(), attempts = attempts + 1 WHERE id = ( \
               SELECT id FROM emails WHERE state = 'pending' AND attempts < 5 \
                 AND (claimed_at IS NULL OR claimed_at < now() - make_interval(mins => {window}::int)) \
               ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED) \
             RETURNING id, recipient, data, organization_id, attempts"
        )
        .select_one()
        .await?
        else {
            break;
        };
        let id: i64 = r.try_get("id")?;
        let to: String = r.try_get("recipient")?;
        let attempts: i32 = r.try_get("attempts")?;
        let org_id: Option<i64> = r.try_get("organization_id")?;
        let data: serde_json::Value = r.try_get("data")?;
        let Ok(kind) = serde_json::from_value::<Kind>(data) else {
            db::query!(
                "UPDATE emails SET state = 'failed', last_error = 'unreadable data', updated_at = now() WHERE id = {id}"
            )
            .update()
            .await?;
            continue;
        };
        let (org_name, org_slug) = match org_id {
            Some(o) => db::query!("SELECT name, slug FROM organizations WHERE id = {o}")
                .select_one()
                .await?
                .map(|row| {
                    (
                        row.try_get::<String>("name").unwrap_or_default(),
                        row.try_get::<String>("slug").unwrap_or_default(),
                    )
                })
                .unwrap_or_default(),
            None => (String::new(), String::new()),
        };
        let rendered =
            render(&kind, &About { org_name: &org_name, org_slug: &org_slug, app_url: app_url.trim_end_matches('/') });
        match postmark::send(config, token, &to, &rendered.subject, &rendered.text, &rendered.html, kind.reply_to())
            .await
        {
            Ok(()) => {
                let (subject, text, html) = (rendered.subject, rendered.text, rendered.html);
                db::query!(
                    "UPDATE emails SET state = 'sent', sent_at = now(), claimed_at = NULL, last_error = NULL, \
                     subject = {subject}, text_body = {text}, html_body = {html}, updated_at = now() WHERE id = {id}"
                )
                .update()
                .await?;
                sent += 1;
            }
            Err(e) => {
                let state = if attempts >= 5 { "failed" } else { "pending" };
                let error = e.to_string();
                // Its claim lapses in RETRY_MINUTES, so the next run tries again, never this one.
                let hold = RECLAIM_MINUTES - RETRY_MINUTES;
                db::query!(
                    "UPDATE emails SET state = {state}, last_error = {error}, updated_at = now(), \
                     claimed_at = CASE WHEN {state} = 'failed' THEN NULL \
                       ELSE now() - make_interval(mins => {hold}::int) END WHERE id = {id}"
                )
                .update()
                .await?;
                tracing::warn!(email_id = id, error = %e, "an email wasn't sent");
            }
        }
    }
    Ok(sent)
}

/// How long the oldest unsent email has waited, for `/status`.
///
/// # Errors
/// On a database error.
pub async fn oldest_unsent_seconds() -> laravel::Result<i64> {
    Ok(db::query!(
        "SELECT COALESCE(EXTRACT(EPOCH FROM now() - MIN(created_at)), 0)::BIGINT FROM emails WHERE state = 'pending'"
    )
    .scalar::<i64>()
    .await?
    .unwrap_or(0))
}

/// Failed emails nobody has retried or dismissed yet, for `/status` (`emails_failed_unresolved`).
///
/// # Errors
/// On a database error.
pub async fn failed_unresolved_count() -> laravel::Result<i64> {
    Ok(db::query!("SELECT count(*) FROM emails WHERE state = 'failed' AND dismissed_at IS NULL")
        .scalar::<i64>()
        .await?
        .unwrap_or(0))
}
