//! Stripe's webhook (`POST /webhooks/stripe`), ported from today's server. Every event is safe to receive twice.
//!
//! - `checkout.session.completed`: a subscription moves the organization to Team; a paid pack adds its credits.
//! - `checkout.session.async_payment_succeeded`: a pack paid by a method that settles later (a bank debit) adds its
//!   credits then.
//! - `customer.subscription.updated`: active keeps it on Team; past due or unpaid shows a billing problem.
//! - `customer.subscription.deleted`: back to Free.
//! - `invoice.paid`: an automatic reload's credits (if the reload itself didn't record them), and the billing problem
//!   that invoice caused is over (another problem stays).
//! - `invoice.payment_failed`: shows the problem and pauses automatic reloads.
//!
//! Subscription events apply only to the organization's own subscription, and only when newer than the last one
//! applied: Stripe sends events in any order and retries them for days.

use hmac::{Hmac, Mac};
use laravel::db;
use laravel::prelude::*;
use serde_json::{Value, json};
use sha2::Sha256;

use super::{CREDIT_PACK, FREE, TEAM, plan_by_id};
use crate::config::Stripe;
use crate::domain::credits::add_purchased_credits;
use crate::notify::{self, Kind, To};

/// `POST /webhooks/stripe`.
pub async fn handle(
    stripe: laravel::config::Section<Stripe>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> laravel::Result<Json<Value>> {
    let Some(secret) = stripe.webhook_secret.as_deref().filter(|s| !s.is_empty()) else {
        return Err(laravel::abort(404));
    };
    let signature = headers.get("stripe-signature").and_then(|v| v.to_str().ok()).unwrap_or_default();
    if !verify_signature(secret, signature, &body, laravel::now().timestamp().as_second()) {
        return Err(laravel::abort_with(401, "bad signature"));
    }
    let event: Value = serde_json::from_slice(&body).map_err(|e| laravel::abort_with(400, e.to_string()))?;
    // A test-mode event never changes a live account's plans or credits, nor a live event a test one's.
    if let Some(live) = stripe.live()
        && event["livemode"].as_bool() != Some(live)
    {
        return Err(laravel::abort_with(400, "the event's livemode doesn't match the Stripe key"));
    }
    let object = &event["data"]["object"];
    let text = |v: &Value| v.as_str().map(str::to_string);
    let kind = event["type"].as_str().unwrap_or_default();
    let Some(org_id) = org_for(object).await? else {
        return Ok(Json(json!({ "ignored": "not a VisualCI organization's" })));
    };
    let created = event["created"].as_i64().unwrap_or_default();
    match kind {
        "checkout.session.completed" if object["mode"] == "subscription" => {
            let subscription = text(&object["subscription"]);
            match which_subscription(org_id, subscription.as_deref()).await? {
                // A second checkout finished while the first is active (two tabs): keep the first, and say so
                Which::Other => {
                    record_payment_problem(org_id, TWO_SUBSCRIPTIONS).await?;
                }
                Which::Current => {
                    let change = Change::Plan { plan: TEAM.id, customer: text(&object["customer"]), subscription };
                    subscription_event(org_id, created, change).await?;
                }
            }
        }
        "checkout.session.completed" | "checkout.session.async_payment_succeeded"
            if object["mode"] == "payment" && object["metadata"]["kind"] == "credit_pack" =>
        {
            let packs: i64 = object["metadata"]["packs"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
            if packs == 0 {
                return Err(laravel::abort_with(400, "session without VisualCI metadata"));
            }
            if object["payment_status"] != "paid" {
                return Ok(Json(json!({ "ignored": "not paid" })));
            }
            let reference = format!("packs: {}", object["id"].as_str().unwrap_or_default());
            add_purchased_credits(org_id, packs * CREDIT_PACK.credits, &reference).await?;
        }
        "customer.subscription.updated" | "customer.subscription.deleted"
            if matches!(which_subscription(org_id, object["id"].as_str()).await?, Which::Other) =>
        {
            return Ok(Json(json!({ "ignored": "another subscription" })));
        }
        "customer.subscription.updated" => {
            let change = match object["status"].as_str().unwrap_or_default() {
                "active" | "trialing" => Change::Plan {
                    plan: TEAM.id,
                    customer: text(&object["customer"]),
                    subscription: text(&object["id"]),
                },
                // Stripe is still retrying the payment: Team stays, with a notice.
                "past_due" => Change::Problem(PAYMENT_FAILED),
                // Retries are over: Free until it's paid. The subscription stays on the organization, so paying the open
                // invoice (Manage billing, which the plan page offers) brings Team back ("active" again).
                "unpaid" => Change::Plan {
                    plan: FREE.id,
                    customer: text(&object["customer"]),
                    subscription: text(&object["id"]),
                },
                // Over for good (`incomplete_expired`'s invoice can't be paid): Free, and a new Checkout can start Team.
                "canceled" | "incomplete_expired" => Change::Plan { plan: FREE.id, customer: None, subscription: None },
                _ => Change::Nothing,
            };
            if !subscription_event(org_id, created, change).await? {
                return Ok(Json(json!({ "ignored": "an older event" })));
            }
            if object["status"] == "unpaid" {
                record_payment_problem(org_id, UNPAID).await?;
            }
        }
        "customer.subscription.deleted" => {
            let change = Change::Plan { plan: FREE.id, customer: None, subscription: None };
            if !subscription_event(org_id, created, change).await? {
                return Ok(Json(json!({ "ignored": "an older event" })));
            }
        }
        "invoice.paid" => {
            if object["metadata"]["kind"] == "auto_reload"
                && let Some(invoice) = object["id"].as_str()
            {
                add_purchased_credits(org_id, CREDIT_PACK.credits, &format!("auto-reload: {invoice}")).await?;
            }
            // A paid invoice settles the problem it caused: its own failed payment, and a subscription's failed or
            // unpaid renewal when it's the subscription's invoice. A second subscription, a declined automatic pack or
            // a project that left the open source pool stays.
            let settled = json!(settled_by(object));
            db::query!(
                "UPDATE organizations SET billing_problem = NULL, updated_at = now() \
                 WHERE id = {org_id} AND billing_problem IN (SELECT jsonb_array_elements_text({settled}::jsonb))"
            )
            .update()
            .await?;
        }
        "invoice.payment_failed" => {
            // Stripe emails the failed payment itself; a declined automatic pack has its own email (the reload)
            record_payment_problem(org_id, &invoice_failed(object)).await?;
        }
        _ => return Ok(Json(json!({ "ignored": true }))),
    }
    Ok(Json(json!({ "ok": true })))
}

/// The organization a Stripe object belongs to: its `metadata[organization_id]`, else its customer's organization.
async fn org_for(object: &Value) -> laravel::Result<Option<i64>> {
    if let Some(id) = object["metadata"]["organization_id"].as_str().and_then(|s| s.parse::<i64>().ok()) {
        let exists: Option<i64> = db::query!("SELECT id FROM organizations WHERE id = {id}").scalar().await?;
        return Ok(exists);
    }
    let customer = object["customer"].as_str().or_else(|| object["customer"]["id"].as_str());
    let Some(customer) = customer else { return Ok(None) };
    db::query!("SELECT id FROM organizations WHERE stripe_customer_id = {customer}").scalar().await
}

/// The problem a failed invoice shows ("Payment for VCI-0012 failed. …").
fn invoice_failed(invoice: &Value) -> String {
    let number = invoice["number"].as_str().unwrap_or("an invoice");
    format!("Payment for {number} failed. {INVOICE_FAILED_ADVICE}")
}

/// The end of every failed invoice's problem ([`invoice_failed`]): turning automatic packs back on clears it.
pub const INVOICE_FAILED_ADVICE: &str = "Update the card in Manage billing, then turn reloads back on.";

/// A declined automatic pack ([`super::reload`]): turning automatic packs back on clears it.
pub const AUTO_PACK_DECLINED: &str =
    "An automatic credit pack was declined. Update the card in Manage billing, then turn automatic packs back on.";

/// The problems a paid invoice settles: its own failed payment, and for a subscription's invoice, the subscription's
/// failed or unpaid renewal.
fn settled_by(invoice: &Value) -> Vec<String> {
    let mut settled = vec![invoice_failed(invoice)];
    let subscription =
        invoice["subscription"].as_str().or_else(|| invoice["parent"]["subscription_details"]["subscription"].as_str());
    if subscription.is_some() || invoice["billing_reason"].as_str().is_some_and(|r| r.starts_with("subscription")) {
        settled.extend([PAYMENT_FAILED.to_string(), UNPAID.to_string()]);
    }
    settled
}

const TWO_SUBSCRIPTIONS: &str = "This organization has two Team subscriptions. Cancel one in Manage billing.";
const PAYMENT_FAILED: &str = "The Team subscription's last payment failed. Update the card in Manage billing.";
const UNPAID: &str = "The Team subscription's payment failed and Stripe has stopped trying, so this organization is on \
                      Free. Pay the open invoice in Manage billing to go back to Team.";

/// What a subscription event does.
enum Change {
    /// Move to a plan, with the Stripe customer and subscription.
    Plan {
        plan: &'static str,
        customer: Option<String>,
        subscription: Option<String>,
    },
    /// Show a billing problem and pause automatic reloads.
    Problem(&'static str),
    Nothing,
}

/// Apply a subscription event created at `created` (Unix seconds) when it's newer than the last one applied: an older
/// one would undo a newer state (a late "active" after a cancellation). The check and the change happen in one
/// transaction with the organization's row locked, so two deliveries handled at once can't interleave. `false` when
/// it was older. A plan change emails the billing contact afterwards.
async fn subscription_event(org_id: i64, created: i64, change: Change) -> laravel::Result<bool> {
    let changed = db::transaction(async |tx| {
        let Some(row) = db::query!(
            tx,
            "SELECT plan, (stripe_event_at IS NULL OR stripe_event_at <= to_timestamp({created})) AS fresh \
             FROM organizations WHERE id = {org_id} FOR UPDATE"
        )
        .select_one()
        .await?
        else {
            return Ok(None);
        };
        if !row.try_get::<bool>("fresh")? {
            return Ok(None);
        }
        let before: String = row.try_get("plan")?;
        db::query!(tx, "UPDATE organizations SET stripe_event_at = to_timestamp({created}) WHERE id = {org_id}")
            .update()
            .await?;
        match &change {
            Change::Plan { plan, customer, subscription } => {
                let plan: &str = plan;
                db::query!(
                    tx,
                    "UPDATE organizations SET plan = {plan}, \
                       stripe_customer_id = COALESCE({customer}, stripe_customer_id), \
                       stripe_subscription_id = {subscription}, updated_at = now() WHERE id = {org_id}"
                )
                .update()
                .await?;
            }
            Change::Problem(message) => {
                let message: &str = message;
                db::query!(
                    tx,
                    "UPDATE organizations SET billing_problem = {message}, reloads_paused_at = now(), \
                       updated_at = now() WHERE id = {org_id}"
                )
                .update()
                .await?;
            }
            Change::Nothing => {}
        }
        // The email is recorded with the change, so a change that commits always has it: queued after the commit, a
        // failure to queue lost it for good, since Stripe's retry finds the plan already changed (sc-9146).
        let mut emailed = 0;
        if let Change::Plan { plan, .. } = &change
            && before != *plan
        {
            let kind =
                Kind::PlanChanged { from: plan_by_id(&before).name.to_string(), to: plan_by_id(plan).name.to_string() };
            let dedupe = format!("plan_changed:{org_id}:{plan}:{created}");
            emailed = notify::queue_in(tx, &kind, To::Billing(org_id), None, &dedupe).await?;
        }
        Ok(Some(emailed))
    })
    .await?;
    let Some(emailed) = changed else { return Ok(false) };
    if emailed > 0
        && let Err(e) = notify::DeliverEmails.dispatch().await
    {
        // Recorded: the five-minute run sends it.
        tracing::warn!(org_id, error = %e, "couldn't queue the plan change email's delivery");
    }
    match change {
        Change::Plan { plan, .. } => {
            tracing::info!(org_id, plan, "plan changed");
        }
        Change::Problem(message) => tracing::warn!(org_id, message, "billing problem"),
        Change::Nothing => {}
    }
    Ok(true)
}

/// What an event about subscription `id` may do: `Current` when it's the organization's subscription (or it has
/// none), `Other` when the organization pays through another one.
enum Which {
    Current,
    Other,
}

async fn which_subscription(org_id: i64, id: Option<&str>) -> laravel::Result<Which> {
    let current: Option<String> = db::query!("SELECT stripe_subscription_id FROM organizations WHERE id = {org_id}")
        .scalar::<Option<String>>()
        .await?
        .flatten();
    Ok(match current {
        Some(current) if Some(current.as_str()) != id => Which::Other,
        _ => Which::Current,
    })
}

/// Show a billing problem on the organization's pages, and pause automatic reloads.
///
/// # Errors
/// On a database error.
pub async fn record_payment_problem(org_id: i64, message: &str) -> laravel::Result<()> {
    db::query!(
        "UPDATE organizations SET billing_problem = {message}, reloads_paused_at = now(), updated_at = now() \
         WHERE id = {org_id}"
    )
    .update()
    .await?;
    tracing::warn!(org_id, message, "billing problem");
    Ok(())
}

/// Stripe's `t=<ts>,v1=<hmac>` signature, within five minutes of `now`, compared in constant time.
#[must_use]
pub fn verify_signature(secret: &str, header: &str, payload: &[u8], now: i64) -> bool {
    let mut timestamp = None;
    let mut signatures = Vec::new();
    for part in header.split(',') {
        match part.split_once('=') {
            Some(("t", t)) => timestamp = t.parse::<i64>().ok(),
            Some(("v1", s)) => signatures.push(s.to_string()),
            _ => {}
        }
    }
    let Some(t) = timestamp else { return false };
    if (now - t).abs() > 300 {
        return false;
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else { return false };
    mac.update(format!("{t}.").as_bytes());
    mac.update(payload);
    let expected = hex::encode(mac.finalize().into_bytes());
    signatures
        .iter()
        .any(|s| s.len() == expected.len() && s.bytes().zip(expected.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0)
}
