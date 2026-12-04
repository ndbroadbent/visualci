//! The billing page's routes (`/api/ui/...`, the web app's session), ported from today's server: the plans, Checkout
//! for the Team plan and for credit packs, Stripe's customer portal, automatic reloads, payment methods and invoices.
//! Only an organization's admins choose the plan and pay; anyone else gets a 403 (a member) or a 404.

use laravel::auth::Authenticated;
use laravel::db;
use laravel::prelude::*;
use serde_json::{Value, json};

use super::stripe::{self, Method, catalog, checkout_tax_fields, ensure_customer};
use super::{CREDIT_PACK, FREE, MAX_AUTO_RELOAD_PACKS, STAFF, TEAM, plan_by_id};
use crate::config::HostUrls;
use crate::config::Stripe;
use crate::models::User;

/// The routes, on the `web` group.
pub fn routes(route: &mut Router) {
    route.get("/api/ui/billing/plans", plans);
    route.post("/api/ui/orgs/{org}/billing/checkout", checkout);
    route.post("/api/ui/orgs/{org}/billing/portal", portal);
    route.post("/api/ui/orgs/{org}/billing/packs", buy_packs);
    route.put("/api/ui/orgs/{org}/billing/auto-reload", set_auto_reload);
    route.get("/api/ui/orgs/{org}/billing/payment-methods", payment_methods);
    route.post("/api/ui/orgs/{org}/billing/payment-methods/setup", add_payment_method);
    route.post("/api/ui/orgs/{org}/billing/payment-methods/{id}/default", default_payment_method);
    route.delete("/api/ui/orgs/{org}/billing/payment-methods/{id}", remove_payment_method);
    route.get("/api/ui/orgs/{org}/billing/invoices", invoices);
}

/// An organization as billing reads it.
struct BillingOrg {
    id: i64,
    slug: String,
    plan: String,
    customer: Option<String>,
    subscription: Option<String>,
}

/// The organization, when the user is one of its admins.
async fn billing_org(user: &User, slug: &str) -> laravel::Result<BillingOrg> {
    let user_id = user.id;
    let row = db::query!(
        "SELECT o.id, o.slug, o.plan, o.stripe_customer_id, o.stripe_subscription_id, m.role \
         FROM organizations o LEFT JOIN memberships m ON m.organization_id = o.id AND m.user_id = {user_id} \
         WHERE o.slug = {slug}"
    )
    .select_one()
    .await?
    .ok_or_else(|| laravel::abort(404))?;
    match row.try_get::<Option<String>>("role")?.as_deref() {
        Some("admin") => Ok(BillingOrg {
            id: row.try_get("id")?,
            slug: row.try_get("slug")?,
            plan: row.try_get("plan")?,
            customer: row.try_get("stripe_customer_id")?,
            subscription: row.try_get("stripe_subscription_id")?,
        }),
        Some(_) => Err(laravel::abort_with(403, "only admins can change the plan")),
        None => Err(laravel::abort(404)),
    }
}

/// Stripe's secret key, or a 400 when payments aren't set up.
fn key(stripe: &Stripe) -> laravel::Result<&str> {
    stripe
        .secret_key
        .as_deref()
        .filter(|k| !k.is_empty())
        .ok_or_else(|| laravel::abort_with(400, "payments aren't set up yet"))
}

fn app_url(app: &HostUrls) -> String {
    app.app_url().to_string()
}

/// `GET /api/ui/billing/plans`: the plans anyone can choose, the pack, and whether payments are on.
pub async fn plans(stripe: laravel::config::Section<Stripe>) -> Json<Value> {
    let plan = |p: super::Plan| {
        json!({ "id": p.id, "name": p.name, "price_cents": p.price_cents, "included_credits": p.included_credits,
                "credit_packs": p.credit_packs, "unlimited": p.unlimited })
    };
    Json(json!({
        "plans": [plan(FREE), plan(TEAM)],
        "credit_pack": { "credits": CREDIT_PACK.credits, "price_cents": CREDIT_PACK.price_cents,
                         "reload_below": CREDIT_PACK.reload_below },
        "max_auto_reload_packs": MAX_AUTO_RELOAD_PACKS,
        "stripe_enabled": stripe.secret_key.as_deref().is_some_and(|k| !k.is_empty()),
    }))
}

#[laravel::input]
#[validate(authenticated)]
pub struct CheckoutParams {
    #[validate(required)]
    plan: String,
}

/// Stripe Checkout for the Team subscription (flexible billing mode, Stripe Tax).
pub async fn checkout(
    Authenticated(user): Authenticated<User>,
    Params(org): Params<String>,
    stripe: laravel::config::Section<Stripe>,
    app: laravel::config::Section<HostUrls>,
    Valid(p): Valid<CheckoutParams>,
) -> laravel::Result<Json<Value>> {
    let key = key(&stripe)?;
    if p.plan != TEAM.id {
        return Err(laravel::abort_with(400, "the only plan to subscribe to is team"));
    }
    let org = billing_org(&user, &org).await?;
    if org.plan == TEAM.id {
        return Err(laravel::abort_with(400, "this organization already has a Team subscription"));
    }
    if org.subscription.is_some() {
        return Err(laravel::abort_with(
            400,
            "this organization's Team subscription has an unpaid invoice: pay it in Manage billing to go back to Team",
        ));
    }
    if org.plan == STAFF.id {
        return Err(laravel::abort_with(400, "this organization is on the Staff plan, which has no limits"));
    }
    let catalog = catalog(key).await?;
    let customer = ensure_customer(key, org.id, &user.email).await?;
    let base = format!("{}/{}/billing", app_url(&app), org.slug);
    let mut form = vec![
        ("mode", "subscription".to_string()),
        ("customer", customer),
        ("success_url", format!("{base}?checkout=success")),
        ("cancel_url", format!("{base}?checkout=cancelled")),
        ("client_reference_id", org.id.to_string()),
        ("line_items[0][price]", catalog.team_price.clone()),
        ("line_items[0][quantity]", "1".to_string()),
        ("metadata[organization_id]", org.id.to_string()),
        ("subscription_data[metadata][organization_id]", org.id.to_string()),
        ("subscription_data[billing_mode][type]", "flexible".to_string()),
    ];
    form.extend(checkout_tax_fields());
    // Two tabs (or a double click) within the same half hour get the same Checkout session, so they can't start two
    // subscriptions (sc-9146; the webhook still keeps the first if two finish). The session expires at the end of the
    // next half hour, so the request is the same in every call of the window, as an idempotency key needs.
    let (idempotency, expires_at) = checkout_window(org.id, laravel::now().timestamp().as_second());
    form.push(("expires_at", expires_at.to_string()));
    let body = stripe::request(key, Method::Post, "checkout/sessions", &form, Some(&idempotency)).await?;
    Ok(Json(json!({ "url": body["url"] })))
}

/// Checkout windows are half an hour.
const CHECKOUT_WINDOW_SECONDS: i64 = 30 * 60;

/// The Team Checkout's idempotency key for `org` at `now` (Unix seconds), and when its session expires: the end of the
/// next window, 30 to 60 minutes away (Stripe allows 30 minutes to a day).
#[must_use]
pub fn checkout_window(org: i64, now: i64) -> (String, i64) {
    let window = now.div_euclid(CHECKOUT_WINDOW_SECONDS);
    (format!("visualci-team-checkout-{org}-{window}"), (window + 2) * CHECKOUT_WINDOW_SECONDS)
}

#[laravel::input]
#[validate(authenticated)]
pub struct PackParams {
    /// One unless it says otherwise
    packs: Option<i64>,
}

/// Stripe Checkout for credit packs (a one-off payment with an invoice and Stripe Tax), on Team.
pub async fn buy_packs(
    Authenticated(user): Authenticated<User>,
    Params(org): Params<String>,
    stripe: laravel::config::Section<Stripe>,
    app: laravel::config::Section<HostUrls>,
    Valid(p): Valid<PackParams>,
) -> laravel::Result<Json<Value>> {
    let key = key(&stripe)?;
    let packs = p.packs.unwrap_or(1);
    if !(1..=20).contains(&packs) {
        return Err(laravel::abort_with(400, "buy between 1 and 20 packs at a time"));
    }
    let org = billing_org(&user, &org).await?;
    let Some(customer) = org.customer.clone().filter(|_| plan_by_id(&org.plan).credit_packs) else {
        return Err(laravel::abort_with(400, "credit packs come with the Team plan"));
    };
    let catalog = catalog(key).await?;
    let base = format!("{}/{}/billing", app_url(&app), org.slug);
    let mut form = vec![
        ("mode", "payment".to_string()),
        ("customer", customer),
        ("success_url", format!("{base}?packs=success")),
        ("cancel_url", format!("{base}?packs=cancelled")),
        ("client_reference_id", org.id.to_string()),
        ("line_items[0][price]", catalog.pack_price.clone()),
        ("line_items[0][quantity]", packs.to_string()),
        ("invoice_creation[enabled]", "true".to_string()),
        ("metadata[organization_id]", org.id.to_string()),
        ("metadata[kind]", "credit_pack".to_string()),
        ("metadata[packs]", packs.to_string()),
    ];
    form.extend(checkout_tax_fields());
    let body = stripe::post(key, "checkout/sessions", &form).await?;
    Ok(Json(json!({ "url": body["url"] })))
}

#[laravel::input]
#[validate(authenticated)]
pub struct AutoReloadParams {
    #[validate(required)]
    packs: i32,
}

/// How many packs automatic reloads may buy in a month (0 turns them off). Setting it also resumes reloads a failed
/// payment paused: the owner says the card is fixed.
pub async fn set_auto_reload(
    Authenticated(user): Authenticated<User>,
    Params(org): Params<String>,
    Valid(p): Valid<AutoReloadParams>,
) -> laravel::Result<Json<Value>> {
    if !(0..=MAX_AUTO_RELOAD_PACKS).contains(&p.packs) {
        return Err(laravel::abort_with(
            400,
            format!("automatic reloads can buy 0 to {MAX_AUTO_RELOAD_PACKS} packs a month"),
        ));
    }
    let org = billing_org(&user, &org).await?;
    let (id, packs) = (org.id, p.packs);
    // Turning automatic packs back on clears the problems that asked for it (a declined pack, a failed invoice), not
    // a second subscription, an unpaid one or a project that left the open source pool (sc-9146).
    let (declined, advice) =
        (super::webhook::AUTO_PACK_DECLINED, format!("%{}", super::webhook::INVOICE_FAILED_ADVICE));
    db::query!(
        "UPDATE organizations SET auto_reload_packs = {packs}, reloads_paused_at = NULL, \
           billing_problem = CASE WHEN billing_problem = {declined} OR billing_problem LIKE {advice} THEN NULL \
             ELSE billing_problem END, \
           updated_at = now() WHERE id = {id}"
    )
    .update()
    .await?;
    Ok(Json(json!({ "auto_reload_packs": packs })))
}

/// Stripe's customer portal: change the card, name, address and tax ID, see invoices, cancel at the end of the period.
pub async fn portal(
    Authenticated(user): Authenticated<User>,
    Params(org): Params<String>,
    stripe: laravel::config::Section<Stripe>,
    app: laravel::config::Section<HostUrls>,
) -> laravel::Result<Json<Value>> {
    let key = key(&stripe)?;
    let org = billing_org(&user, &org).await?;
    let Some(customer) = org.customer.clone() else {
        return Err(laravel::abort_with(400, "this organization has no subscription"));
    };
    let catalog = catalog(key).await?;
    let form = [
        ("customer", customer),
        ("configuration", catalog.portal_configuration.clone()),
        ("return_url", format!("{}/{}/billing", app_url(&app), org.slug)),
    ];
    let body = stripe::post(key, "billing_portal/sessions", &form).await?;
    Ok(Json(json!({ "url": body["url"] })))
}

/// The customer's default payment method (its ID), as invoices use it.
async fn default_method(key: &str, customer: &str) -> laravel::Result<Option<String>> {
    let c = stripe::get(key, &format!("customers/{customer}"), &[]).await?;
    let d = &c["invoice_settings"]["default_payment_method"];
    Ok(d.as_str().map(str::to_string).or_else(|| d["id"].as_str().map(str::to_string)))
}

/// A payment method, checked to be this customer's before anything is done with it.
async fn own_method(key: &str, customer: &str, id: &str) -> laravel::Result<Value> {
    let prefixed = id.starts_with("pm_") || id.starts_with("card_") || id.starts_with("src_");
    // It goes into a Stripe API path: letters, digits and underscores only.
    if !prefixed || id.len() > 255 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(laravel::abort(404));
    }
    let pm = stripe::get(key, &format!("payment_methods/{id}"), &[]).await.map_err(|_| laravel::abort(404))?;
    if pm["customer"].as_str() != Some(customer) {
        return Err(laravel::abort(404));
    }
    Ok(pm)
}

/// The organization's saved payment methods: cards (brand, last 4, expiry) and others by type, the default marked.
/// A first card (just added in Checkout's setup mode) becomes the default.
pub async fn payment_methods(
    Authenticated(user): Authenticated<User>,
    Params(org): Params<String>,
    stripe: laravel::config::Section<Stripe>,
) -> laravel::Result<Json<Value>> {
    let key = key(&stripe)?;
    let org = billing_org(&user, &org).await?;
    let Some(customer) = org.customer else { return Ok(Json(json!({ "methods": [] }))) };
    let mut default = default_method(key, &customer).await?;
    let list = stripe::get(key, &format!("customers/{customer}/payment_methods"), &[("limit", "100".into())]).await?;
    if default.is_none()
        && let Some(newest) = list["data"][0]["id"].as_str()
    {
        stripe::post(
            key,
            &format!("customers/{customer}"),
            &[("invoice_settings[default_payment_method]", newest.to_string())],
        )
        .await?;
        default = Some(newest.to_string());
    }
    let methods: Vec<Value> = list["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let kind = m["type"].as_str().unwrap_or("");
            let card = &m["card"];
            json!({
                "id": m["id"], "type": kind, "brand": card["brand"],
                "last4": card["last4"].as_str().or_else(|| m[kind]["last4"].as_str()),
                "exp_month": card["exp_month"], "exp_year": card["exp_year"],
                "default": m["id"].as_str() == default.as_deref(),
            })
        })
        .collect();
    Ok(Json(json!({ "methods": methods })))
}

/// "Add payment method": Stripe Checkout in setup mode, back to the Payment methods tab.
pub async fn add_payment_method(
    Authenticated(user): Authenticated<User>,
    Params(org): Params<String>,
    stripe: laravel::config::Section<Stripe>,
    app: laravel::config::Section<HostUrls>,
) -> laravel::Result<Json<Value>> {
    let key = key(&stripe)?;
    let org = billing_org(&user, &org).await?;
    let customer = ensure_customer(key, org.id, &user.email).await?;
    let back = format!("{}/{}/billing/payment-methods", app_url(&app), org.slug);
    let form = [
        ("mode", "setup".to_string()),
        ("customer", customer),
        ("currency", "usd".to_string()),
        ("success_url", format!("{back}?added=1")),
        ("cancel_url", back),
        ("metadata[organization_id]", org.id.to_string()),
    ];
    let session = stripe::post(key, "checkout/sessions", &form).await?;
    Ok(Json(json!({ "url": session["url"] })))
}

/// "Make default": invoices and automatic reloads charge it from now on, and the subscription too.
pub async fn default_payment_method(
    Authenticated(user): Authenticated<User>,
    Params((org, id)): Params<(String, String)>,
    stripe: laravel::config::Section<Stripe>,
) -> laravel::Result<Json<Value>> {
    let key = key(&stripe)?;
    let org = billing_org(&user, &org).await?;
    let customer = org.customer.ok_or_else(|| laravel::abort(404))?;
    own_method(key, &customer, &id).await?;
    stripe::post(key, &format!("customers/{customer}"), &[("invoice_settings[default_payment_method]", id.clone())])
        .await?;
    if let Some(sub) = &org.subscription {
        stripe::post(key, &format!("subscriptions/{sub}"), &[("default_payment_method", id)]).await?;
    }
    Ok(Json(json!({ "ok": true })))
}

/// "Remove": detach a payment method. The default can't go while the Team plan needs it.
pub async fn remove_payment_method(
    Authenticated(user): Authenticated<User>,
    Params((org, id)): Params<(String, String)>,
    stripe: laravel::config::Section<Stripe>,
) -> laravel::Result<Json<Value>> {
    let key = key(&stripe)?;
    let org = billing_org(&user, &org).await?;
    let customer = org.customer.ok_or_else(|| laravel::abort(404))?;
    own_method(key, &customer, &id).await?;
    if org.subscription.is_some() && default_method(key, &customer).await?.as_deref() == Some(id.as_str()) {
        return Err(laravel::abort_with(400, "make another card the default first: the Team plan charges this one"));
    }
    stripe::request(key, Method::Post, &format!("payment_methods/{id}/detach"), &[], None).await?;
    Ok(Json(json!({ "ok": true })))
}

#[laravel::query]
pub struct InvoicesQuery {
    /// Stripe's cursor: the last invoice ID of the previous page.
    after: Option<String>,
}

/// The organization's Stripe invoices, newest first, 20 at a time, with their PDFs and hosted pages.
pub async fn invoices(
    Authenticated(user): Authenticated<User>,
    Params(org): Params<String>,
    stripe: laravel::config::Section<Stripe>,
    Query(q): Query<InvoicesQuery>,
) -> laravel::Result<Json<Value>> {
    let key = key(&stripe)?;
    let org = billing_org(&user, &org).await?;
    let Some(customer) = org.customer else { return Ok(Json(json!({ "invoices": [], "has_more": false }))) };
    let mut query = vec![("customer", customer), ("limit", "20".to_string())];
    if let Some(after) = q.after.filter(|a| a.starts_with("in_")) {
        query.push(("starting_after", after));
    }
    let list = stripe::get(key, "invoices", &query).await?;
    let invoices: Vec<Value> = list["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["status"].as_str() != Some("draft"))
        .map(|i| {
            let description = i["lines"]["data"][0]["description"].as_str().or_else(|| i["description"].as_str());
            json!({
                "id": i["id"], "number": i["number"], "created": i["created"], "description": description,
                "total": i["total"], "currency": i["currency"], "status": i["status"],
                "pdf": i["invoice_pdf"], "url": i["hosted_invoice_url"],
            })
        })
        .collect();
    Ok(Json(json!({ "invoices": invoices, "has_more": list["has_more"] })))
}
