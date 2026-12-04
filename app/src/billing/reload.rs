//! Automatic credit packs (sc-9146: ported from the Loco server, which #132 removed without a replacement). An
//! organization on a plan with packs (Team) that has turned them on, with a card on file, buys one pack when its credits
//! left fall below `CREDIT_PACK.reload_below`, up to the monthly limit its admins chose. Off by default: nothing extra
//! is charged until an admin turns them on (Nathan, 4 Dec 2026).
//!
//! A pack is an invoice charged to the card on file off-session, with Stripe Tax. A declined card voids the invoice (so
//! nothing retries it behind the organization's back), records the problem and pauses reloads until an admin fixes
//! the card and saves the limit again. The pack is credited once, by whichever of this code and the `invoice.paid`
//! webhook gets there first (`credits::add_purchased_credits`, keyed by the invoice).

use laravel::db;
use serde_json::Value;

use super::stripe::{self, Method};
use super::{CREDIT_PACK, plan_by_id};
use crate::domain::credits;
use crate::models::Organization;
use crate::notify::{self, Kind, Paused, To};

/// What an automatic reload did.
#[derive(Debug, PartialEq, Eq)]
pub enum Reload {
    Bought,
    NotNeeded,
    /// Payments aren't set up, the plan has no packs (Free), or there's no customer or card on file.
    Unavailable,
    /// Turned off (a limit of 0), or this month's limit is used up.
    LimitReached,
    /// A payment failed, and reloads wait until an admin fixes the card and turns them back on.
    Paused,
    /// Another reload is under way.
    InProgress,
    Declined(String),
}

/// Buy one pack if the organization needs one and may: see the module's doc.
///
/// # Errors
/// On a database error, or when Stripe can't be reached.
pub async fn auto_reload(key: &str, organization_id: i64) -> laravel::Result<Reload> {
    let org = Organization::find_or_fail(organization_id).await?;
    if !plan_by_id(&org.plan).credit_packs || org.stripe_customer_id.is_none() {
        return Ok(Reload::Unavailable);
    }
    if org.reloads_paused_at.is_some() {
        return Ok(Reload::Paused);
    }
    if credits::credits_left(&org).await? >= CREDIT_PACK.reload_below {
        return Ok(Reload::NotNeeded);
    }
    if org.auto_reload_packs <= 0 {
        return Ok(Reload::LimitReached);
    }
    if credits::reloads_this_month(org.id).await? >= i64::from(org.auto_reload_packs) {
        // Once a month: the limit they chose is used up.
        let kind = Kind::AutoBuyPaused(Paused::LimitReached(org.auto_reload_packs));
        let dedupe = format!("auto_buy_limit:{}:{}", org.id, month_key());
        if let Err(e) = notify::queue(&kind, To::Billing(org.id), None, &dedupe).await {
            tracing::warn!(org_id = org.id, error = %e, "automatic pack limit email");
        }
        return Ok(Reload::LimitReached);
    }
    // Claim the reload, so two builds finishing together buy one pack. A claim older than five minutes is stale. The
    // claim's time names this attempt in Stripe's idempotency keys.
    let claimed: Option<i64> = db::query!(
        "UPDATE organizations SET reload_started_at = now() WHERE id = {organization_id} \
         AND (reload_started_at IS NULL OR reload_started_at < now() - interval '5 minutes') \
         RETURNING (extract(epoch FROM reload_started_at) * 1000000)::BIGINT"
    )
    .scalar()
    .await?;
    let Some(claimed) = claimed else { return Ok(Reload::InProgress) };
    // Read again under the claim: a reload that finished between the checks above and the claim already bought the
    // pack this one would.
    // An error keeps the claim until it's stale: a pay call whose outcome is unknown may have charged the card, and
    // its `invoice.paid` webhook credits the pack in the meantime, so a second build doesn't buy another.
    let org = Organization::find_or_fail(organization_id).await?;
    let still_needed = plan_by_id(&org.plan).credit_packs
        && org.reloads_paused_at.is_none()
        && credits::credits_left(&org).await? < CREDIT_PACK.reload_below
        && credits::reloads_this_month(org.id).await? < i64::from(org.auto_reload_packs);
    let reload = if still_needed {
        charge_pack(key, &org, &format!("visualci-reload-{organization_id}-{claimed}")).await?
    } else {
        Reload::NotNeeded
    };
    db::query!("UPDATE organizations SET reload_started_at = NULL WHERE id = {organization_id}").update().await?;
    tracing::info!(organization_id, ?reload, "automatic reload");
    Ok(reload)
}

/// The card a reload charges: the subscription's (where Checkout saves it), or else the customer's default.
async fn reload_card(key: &str, org: &Organization) -> laravel::Result<Option<String>> {
    let id = |v: &Value| v.as_str().or_else(|| v["id"].as_str()).map(str::to_string);
    if let Some(sub) = &org.stripe_subscription_id {
        let s = stripe::get(key, &format!("subscriptions/{sub}"), &[]).await?;
        if let Some(card) = id(&s["default_payment_method"]) {
            return Ok(Some(card));
        }
    }
    let Some(customer) = &org.stripe_customer_id else { return Ok(None) };
    let c = stripe::get(key, &format!("customers/{customer}"), &[]).await?;
    Ok(id(&c["invoice_settings"]["default_payment_method"]))
}

async fn charge_pack(key: &str, org: &Organization, idempotency: &str) -> laravel::Result<Reload> {
    let catalog = stripe::catalog(key).await?;
    let Some(card) = reload_card(key, org).await? else { return Ok(Reload::Unavailable) };
    let customer = org.stripe_customer_id.clone().unwrap_or_default();
    let invoice = stripe::request(
        key,
        Method::Post,
        "invoices",
        &[
            ("customer", customer.clone()),
            ("collection_method", "charge_automatically".to_string()),
            ("default_payment_method", card),
            ("auto_advance", "false".to_string()),
            ("automatic_tax[enabled]", "true".to_string()),
            ("pending_invoice_items_behavior", "exclude".to_string()),
            ("description", "Automatic reload: one credit pack".to_string()),
            ("metadata[organization_id]", org.id.to_string()),
            ("metadata[kind]", "auto_reload".to_string()),
        ],
        Some(&format!("{idempotency}-invoice")),
    )
    .await?;
    let invoice_id = invoice["id"].as_str().unwrap_or_default().to_string();
    stripe::request(
        key,
        Method::Post,
        "invoiceitems",
        &[
            ("customer", customer),
            ("invoice", invoice_id.clone()),
            ("pricing[price]", catalog.pack_price.clone()),
            ("quantity", "1".to_string()),
        ],
        Some(&format!("{idempotency}-item")),
    )
    .await?;
    let finalized = stripe::request(
        key,
        Method::Post,
        &format!("invoices/{invoice_id}/finalize"),
        &[("auto_advance", "false".to_string())],
        Some(&format!("{idempotency}-finalize")),
    )
    .await?;
    if finalized["status"] == "paid" {
        // A zero total (a credit balance covered it) is paid on finalizing.
        return credit_reload(org, &invoice_id, finalized["hosted_invoice_url"].as_str()).await;
    }
    let paid = stripe::request(
        key,
        Method::Post,
        &format!("invoices/{invoice_id}/pay"),
        &[("off_session", "true".to_string())],
        Some(&format!("{idempotency}-pay")),
    )
    .await;
    // A pay call cut off in transit may have charged the card: ask Stripe before calling it declined.
    let paid = match paid {
        Err(e) if !e.to_string().contains("HTTP 402") => {
            match stripe::get(key, &format!("invoices/{invoice_id}"), &[]).await {
                Ok(invoice) if invoice["status"] == "paid" => Ok(invoice),
                Ok(invoice) if invoice["status"] == "open" => Err(e),
                // Neither paid nor clearly declined (or Stripe can't be reached): leave the invoice and the packs
                // alone; its `invoice.paid` webhook credits the pack if it went through.
                _ => return Err(e),
            }
        }
        other => other,
    };
    match paid {
        Ok(invoice) if invoice["status"] == "paid" => {
            credit_reload(org, &invoice_id, invoice["hosted_invoice_url"].as_str()).await
        }
        // A declined card comes back as an HTTP error; anything short of paid is a failure too.
        other => {
            let reason = match other {
                Ok(invoice) => format!("the invoice is {}", invoice["status"]),
                Err(e) => e.to_string(),
            };
            if let Err(e) = stripe::post(key, &format!("invoices/{invoice_id}/void"), &[]).await {
                tracing::warn!(org_id = org.id, invoice_id, error = %e, "couldn't void a failed reload invoice");
            }
            super::webhook::record_payment_problem(org.id, super::webhook::AUTO_PACK_DECLINED).await?;
            let kind = Kind::AutoBuyPaused(Paused::Declined(decline_reason(&reason)));
            let dedupe = format!("auto_buy_declined:{}:{invoice_id}", org.id);
            if let Err(e) = notify::queue(&kind, To::Billing(org.id), None, &dedupe).await {
                tracing::warn!(org_id = org.id, error = %e, "declined pack email");
            }
            Ok(Reload::Declined(reason))
        }
    }
}

async fn credit_reload(org: &Organization, invoice_id: &str, invoice_url: Option<&str>) -> laravel::Result<Reload> {
    credits::add_purchased_credits(org.id, CREDIT_PACK.credits, &format!("auto-reload: {invoice_id}")).await?;
    let kind = Kind::PackBought {
        packs_this_month: credits::reloads_this_month(org.id).await?,
        limit: org.auto_reload_packs,
        invoice_url: invoice_url.map(str::to_string),
    };
    let dedupe = format!("pack_bought:{}:{invoice_id}", org.id);
    if let Err(e) = notify::queue(&kind, To::Billing(org.id), None, &dedupe).await {
        tracing::warn!(org_id = org.id, error = %e, "pack bought email");
    }
    Ok(Reload::Bought)
}

/// Stripe's decline message from a failed payment's error, for the email.
#[must_use]
pub fn decline_reason(error: &str) -> String {
    let reason = error.rsplit(": ").next().unwrap_or(error).trim().trim_matches('"').trim_end_matches('.');
    if reason.is_empty() { "no reason given".to_string() } else { reason.to_lowercase() }
}

/// "2026-12": once-a-month emails are keyed by it.
#[must_use]
pub fn month_key() -> String {
    credits::month_start().in_tz("UTC").map(|z| z.strftime("%Y-%m").to_string()).unwrap_or_default()
}

/// "1 January 2027": when this month's allowance renews.
#[must_use]
pub fn renews_on() -> String {
    credits::renews_at()
        .and_then(|t| t.in_tz("UTC").ok())
        .map(|z| z.strftime("%-d %B %Y").to_string())
        .unwrap_or_default()
}
