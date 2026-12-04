//! Transactional emails (sc-8900, the emails side), ported from today's server. Each email is rendered from a
//! [`Kind`], recorded in the `emails` outbox under a `dedupe_key` that names the event and its period (so a threshold
//! emails once a month, an invoice once), and sent through Postmark by [`DeliverEmails`]: queued right after an email
//! is, and scheduled every five minutes for anything left over. A failed send stays pending and is retried; after five
//! attempts it's marked failed for staff to retry or dismiss. Billing emails go to an organization's billing email, or
//! else its admins; security emails go to the person concerned. People can turn off low-credit warnings and
//! receipt-style emails; security, billing problems and running out can't be.

pub mod outbox;
pub mod postmark;
pub mod render;

pub use outbox::{DeliverEmails, To, queue, queue_in};
pub use render::{About, Kind, Paused, Preference, Rendered, render};

use laravel::event::{Event, listener};

use crate::auth::memberships::MembershipChanged;

/// Someone joined an organization or left it: tell them.
#[listener]
pub async fn membership_changed(event: Event<MembershipChanged>) -> laravel::Result<()> {
    let kind = match event.role {
        Some(role) => Kind::AddedToOrg { role: role.as_str().to_string() },
        None => Kind::RemovedFromOrg,
    };
    let key = format!("{}:{}:{}:{}", kind.name(), event.organization_id, event.user_id, event.changed_at);
    queue(&kind, To::User(event.user_id), Some(event.organization_id), &key).await?;
    Ok(())
}
