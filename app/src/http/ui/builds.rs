//! A build in the web app: its snapshots in review order with their hints, a snapshot's comparison, reviewing (the
//! whole build, some snapshots, or one page as a variant or an ignored change) and a pull request's changeset.

use axum::response::Response;
use laravel::auth::Auth;
use laravel::db;
use laravel::prelude::*;

use crate::http::api::Body;
use laravel::str::Uuid;
use serde::Deserialize;
use serde_json::{Value, json};

use super::projects::build_summary;
use super::{Result, UiError, member_project, need, required, respond, rfc3339, signed_in, viewer_project};
use crate::auth::Role;
use crate::domain::build_settings::BuildSettings;
use crate::domain::{self, detail, snapshots as snaps};
use crate::models::{Blob, Build, Project, Snapshot, User};
use crate::storage::BlobStore;

pub fn routes(route: &mut Router) {
    route.get("/api/ui/orgs/{org}/projects/{project}/builds/{number}", show_build);
    route.get("/api/ui/orgs/{org}/projects/{project}/pulls/{number}", pr_changeset);
    route.post("/api/ui/orgs/{org}/projects/{project}/builds/{number}/review", review);
    route.get("/api/ui/orgs/{org}/projects/{project}/builds/{number}/snapshots/{pid}", show_snapshot);
    route.post(
        "/api/ui/orgs/{org}/projects/{project}/builds/{number}/snapshots/{pid}/pages/{position}/{action}",
        page_action,
    );
}

async fn build_by_number(project: &Project, number: i32) -> Result<Build> {
    Build::query()
        .filter(Build::project_id.eq(project.id) & Build::number.eq(number))
        .first()
        .await?
        .ok_or_else(UiError::not_found)
}

/// Read-only members and visitors to a public project (the demo) see no review buttons.
fn can_review(role: Role) -> bool {
    role >= Role::Member
}

/// A build's reviews, newest first: who, through which app and agent, what and when.
async fn reviews_of(build_id: i64) -> Result<Vec<Value>> {
    let rows = db::query!(
        "SELECT r.action, jsonb_array_length(r.snapshot_ids) AS snapshots, r.source, r.note, r.client_name, r.agent, \
           r.token_name, r.created_at, u.name AS user_name, \
           (SELECT i.login FROM identities i WHERE i.user_id = u.id ORDER BY i.id LIMIT 1) AS login \
         FROM reviews r LEFT JOIN users u ON u.id = r.user_id WHERE r.build_id = {build_id} ORDER BY r.id DESC"
    )
    .select()
    .await?;
    let mut out = Vec::new();
    for r in rows {
        let get = |c: &str| r.try_get::<Option<String>>(c).ok().flatten();
        let (source, client, agent, token, user_name) =
            (r.try_get::<String>("source")?, get("client_name"), get("agent"), get("token_name"), get("user_name"));
        let by =
            domain::reviews::by(&source, client.as_deref(), agent.as_deref(), token.as_deref(), user_name.as_deref());
        let created_at: laravel::time::Timestamp = r.try_get("created_at")?;
        out.push(json!({
            "action": r.try_get::<String>("action")?,
            "snapshots": r.try_get::<i32>("snapshots").unwrap_or_default(),
            "by": by,
            "source": source,
            "note": get("note"),
            "user": user_name.map(|name| json!({ "name": name, "login": get("login") })),
            "client": client,
            "agent": agent,
            "created_at": rfc3339(created_at),
        }));
    }
    Ok(out)
}

/// Lines added and removed in each changed text snapshot's first changed page, by snapshot id: only those pages'
/// texts are read, in one query for their hashes and one for the texts.
async fn text_line_counts(list: &[Snapshot]) -> Result<std::collections::HashMap<i64, (usize, usize)>> {
    let ids: Vec<i64> =
        list.iter().filter(|s| s.kind == "text" && !s.sourced && s.state == "changed").map(|s| s.id).collect();
    let mut firsts: Vec<(i64, Option<String>, Option<String>)> = Vec::new();
    for chunk in ids.chunks(10_000) {
        let chunk = chunk.to_vec();
        for r in db::query!(
            "SELECT DISTINCT ON (snapshot_id) snapshot_id, base_text_sha, head_text_sha FROM snapshot_pages \
             WHERE snapshot_id IN ({...chunk}) AND state = 'changed' ORDER BY snapshot_id, position"
        )
        .select()
        .await?
        {
            firsts.push((
                r.try_get("snapshot_id")?,
                r.try_get::<Option<String>>("base_text_sha")?,
                r.try_get::<Option<String>>("head_text_sha")?,
            ));
        }
    }
    let shas: Vec<String> = firsts.iter().flat_map(|(_, b, h)| [b.clone(), h.clone()]).flatten().collect();
    let texts = crate::storage::texts::load(&shas).await?;
    let text = |sha: &Option<String>| sha.as_ref().and_then(|s| texts.get(s)).map_or("", String::as_str);
    Ok(firsts
        .iter()
        .map(|(id, base, head)| {
            let d = visualci_core::text::page_diff(text(base), text(head), 0);
            (*id, (d.iter().filter(|l| l.tag == "+").count(), d.iter().filter(|l| l.tag == "-").count()))
        })
        .collect())
}

/// `GET …/builds/{number}`: the build, its snapshots in review order (the largest change first, then added, removed
/// and the rest) with their hints, and its reviews.
pub async fn show_build(auth: Auth<User>, Params((org, project, number)): Params<(String, String, i32)>) -> Response {
    respond(
        async {
            let user = signed_in(&auth).await?;
            let viewer = viewer_project(user.as_ref(), &org, &project).await?;
            let (project, member, role) = (&viewer.project, viewer.member, viewer.role);
            let store = BlobStore::current().await?;
            let build = build_by_number(project, number).await?;
            let base_number = match build.base_build_id {
                Some(id) => Build::find(id).await?.map(|b| b.number),
                None => None,
            };
            let mut list = snaps::of_build(build.id).await?;
            let sizes = detail::change_sizes(build.id).await?;
            detail::sort_for_review(&mut list, &sizes, detail::ReviewOrder::Change);
            let mut elsewhere = domain::baselines::approved_elsewhere(build.id).await?;
            let ids: Vec<i64> = list.iter().filter_map(|s| s.baseline_id).collect();
            let notes = domain::baselines::local_notes(&ids).await?;
            let flaky = detail::flaky_in(&build).await?;
            let mut matching = domain::matching::of_build(build.id).await?;
            let inherited = domain::inherited::of_build(&build, project).await?;
            let refs: Vec<&Snapshot> = list.iter().collect();
            // Page counts and thumbnails, without any page's text: a large build's texts don't belong in memory here.
            let pages_of = domain::pages::of_many_without_text(&refs).await?;
            let lines = text_line_counts(&list).await?;
            // Thumbnails: the first changed page (else the first page), while its image still exists (retention
            // deletes old ones), checked in one query.
            let thumb_of = |s: &Snapshot| -> Option<String> {
                let pages = pages_of.get(&s.id).map(Vec::as_slice).unwrap_or_default();
                let page = pages.iter().find(|p| p.state == "changed").or(pages.first())?;
                page.head_image.clone().or_else(|| page.base_image.clone())
            };
            let wanted: Vec<String> = list.iter().filter_map(thumb_of).collect();
            let mut stored = std::collections::HashSet::new();
            for chunk in wanted.chunks(10_000) {
                for b in Blob::query().filter(Blob::sha256.is_in(chunk.to_vec())).get().await? {
                    stored.insert(b.sha256);
                }
            }
            let mut rows = Vec::new();
            for s in &list {
                let pages = pages_of.get(&s.id).map(Vec::as_slice).unwrap_or_default();
                let changed = pages.iter().filter(|p| p.state == "changed").count();
                let counts = crate::domain::pages::side_counts(pages.iter().map(|p| (p.base_index, p.head_index)));
                let thumb =
                    thumb_of(s).filter(|sha| stored.contains(sha)).and_then(|sha| store.download_url(&sha).ok());
                // Text snapshots: lines added and removed by the change, for the build's list.
                let text_stats = (s.kind == "text").then(|| lines.get(&s.id).copied().unwrap_or((0, 0)));
                rows.push(json!({
                    "id": s.pid,
                    "name": s.name,
                    "platform": s.platform,
                    "kind": s.kind,
                    "environment": s.environment,
                    "matched_environment": s.matched_environment,
                    // It names who approved locally and on which machine: members only, like the build's environment.
                    "baseline_note": s.baseline_id.filter(|_| member).and_then(|id| notes.get(&id).cloned()),
                    "format": snaps::text_format(s).map(|f| f.as_str()),
                    "lines_added": text_stats.map(|t| t.0),
                    "lines_removed": text_stats.map(|t| t.1),
                    "state": s.state,
                    "review": s.review,
                    "error": s.error,
                    // The head's page count (the base's for a removed snapshot), and the base's: a comparison's rows
                    // are aligned positions, more than either side's pages when pages were added and removed.
                    "pages": crate::domain::pages::shown_count(counts),
                    "base_pages": counts.0,
                    "changed_pages": changed,
                    "change": sizes.get(&s.id),
                    "approved_elsewhere": elsewhere.remove(&s.id),
                    "thumbnail_url": thumb,
                    "flaky": snaps::is_change(s) && flaky.contains(&(s.name.clone(), s.platform.clone())),
                    "matches": matching.remove(&s.id),
                    "on_main_unreviewed": inherited.as_ref().is_some_and(|i| i.snapshot_ids.contains(&s.id)),
                }));
            }
            let mut summary = build_summary(&build, member);
            summary["base_build_number"] = json!(base_number);
            summary["ci_mode"] = json!(BuildSettings::shown(project, &build).ci_mode());
            summary["config"] = json!(build.config);
            summary["warnings"] = json!(domain::build_settings::warnings_of(&build));
            summary["error"] = json!(build.error);
            // What changed, computed from the comparison.
            summary["summary"] = json!(domain::summary::summary_line(&build).await?);
            summary["inherited"] = json!(inherited.as_ref().map(domain::inherited::Inherited::json));
            // A large suite's groups (sc-8868): how many matched their baselines and were carried forward.
            summary["groups"] = json!(domain::groups::summary(&build).await?);
            Ok(json!({
                "build": summary, "snapshots": rows, "reviews": reviews_of(build.id).await?,
                "can_review": can_review(role),
            }))
        }
        .await,
    )
}

#[derive(Deserialize)]
pub struct SnapshotQuery {
    /// Unchanged lines around each change in text diffs: a number, or `all` for the whole text.
    context: Option<String>,
    /// `previous`: compare the new side with the previous build of the branch instead of the baseline (a view only).
    against: Option<String>,
}

/// `GET …/builds/{number}/snapshots/{pid}`: one snapshot's comparison, page by page, with its comment threads.
pub async fn show_snapshot(
    auth: Auth<User>,
    Params((org, project, number, pid)): Params<(String, String, i32, Uuid)>,
    axum::extract::Query(q): axum::extract::Query<SnapshotQuery>,
) -> Response {
    respond(
        async {
            let user = signed_in(&auth).await?;
            let viewer = viewer_project(user.as_ref(), &org, &project).await?;
            let (project, role) = (&viewer.project, viewer.role);
            let store = BlobStore::current().await?;
            let build = build_by_number(project, number).await?;
            let snapshot = snaps::in_build(build.id, pid).await?.ok_or_else(UiError::not_found)?;
            let context = match q.context.as_deref() {
                Some("all") => usize::MAX / 2,
                Some(n) => n.parse().unwrap_or(detail::DEFAULT_CONTEXT).min(1000),
                None => detail::DEFAULT_CONTEXT,
            };
            // "Compared with: Previous build": the newest earlier build of this snapshot on the branch. Review, the
            // check and credits always use the baseline; this only changes what's shown.
            let previous = detail::earlier(&snapshot, &build, None).await?;
            let against = match (q.against.as_deref(), &previous) {
                (Some("previous"), Some((b, s))) => Some((b, s)),
                _ => None,
            };
            // A view of a compared build: a file that no longer validates is in the build's warnings.
            let settings = BuildSettings::shown(project, &build);
            let shown = match against {
                Some((_, earlier)) => {
                    let options = settings.diff_options(&snapshot);
                    let mask = settings.image_mask(&snapshot);
                    detail::review_detail_against(&snapshot, &store, earlier, options, &mask, context).await?
                }
                None => detail::review_detail(&snapshot, &store, context).await?,
            };
            let previous_json = previous.as_ref().map(|(b, s)| json!({ "build": b.number, "snapshot": s.pid }));
            let threads = domain::comments::list(
                project.id,
                &build.branch,
                Some((snapshot.name.as_str(), snapshot.platform.as_str())),
                true,
            )
            .await?;
            Ok(json!({
                "build_number": build.number,
                "previous": previous_json,
                "against": if against.is_some() { "previous" } else { "baseline" },
                "can_review": can_review(role),
                "snapshot": {
                    "id": snapshot.pid, "name": snapshot.name, "platform": snapshot.platform, "kind": snapshot.kind,
                    "format": snaps::text_format(&snapshot).map(|f| f.as_str()),
                    "state": snapshot.state, "review": snapshot.review, "error": snapshot.error,
                    "meta": snapshot.meta,
                    "ignore_rules": (snapshot.kind == "text").then(|| settings.applied_rules(&snapshot)),
                },
                "pages": shown.pages,
                "moved_lines": shown.moved,
                "text": shown.text,
                // Comment threads on this snapshot of the build's branch, resolved ones too (the page folds them).
                "threads": threads,
            }))
        }
        .await,
    )
}

#[derive(Deserialize)]
pub struct ReviewParams {
    action: String,
    snapshot_ids: Option<Vec<Uuid>>,
    /// `added`, `changed` or `matching`: only the build's new, changed, or matching snapshots.
    only: Option<String>,
    /// Why: the review's note.
    note: Option<String>,
}

/// The build changed: its forge check, PR comment and live updates follow; and the older builds a review superseded.
async fn changed(build: &Build) -> Result<()> {
    crate::events::BuildChanged { build_id: build.id }.dispatch().await?;
    for id in domain::reviews::supersede_older(build).await? {
        crate::events::BuildChanged { build_id: id }.dispatch().await?;
    }
    Ok(())
}

/// `POST …/builds/{number}/review` (members, not read-only): approve or reject the build, or some of its snapshots.
pub async fn review(
    auth: Auth<User>,
    Params((org, project, number)): Params<(String, String, i32)>,
    Body(p): Body<ReviewParams>,
) -> Response {
    respond(
        async {
            let user = required(&auth).await?;
            let (_, project, role) = member_project(&user, &org, &project).await?;
            need(role, Role::Member, "review builds")?;
            let build = build_by_number(&project, number).await?;
            let build = domain::builds::wait_until_reviewable(build, std::time::Duration::from_secs(60))
                .await?
                .map_err(UiError::bad_request)?;
            let ids = match (p.snapshot_ids, p.only.as_deref()) {
                (Some(_), Some(_)) => return Err(UiError::bad_request("pass snapshot_ids or only, not both")),
                (Some(pids), None) => Some(
                    snaps::of_build(build.id)
                        .await?
                        .into_iter()
                        .filter(|s| pids.contains(&s.pid))
                        .map(|s| s.id)
                        .collect(),
                ),
                (None, Some(only)) => Some(snaps::picked_by(build.id, only).await?.map_err(UiError::bad_request)?),
                (None, None) => None,
            };
            let via = domain::reviews::Via::default();
            let build =
                Box::pin(domain::reviews::review(build, Some(user.id), &via, &p.action, ids, p.note.as_deref()))
                    .await?
                    .map_err(UiError::bad_request)?;
            changed(&build).await?;
            Ok(build_summary(&build, true))
        }
        .await,
    )
}

/// `POST …/snapshots/{pid}/pages/{position}/{action}` (members): accept a changed page as a variant, or ignore its
/// change.
pub async fn page_action(
    auth: Auth<User>,
    Params((org, project, number, pid, position, action)): Params<(String, String, i32, Uuid, i32, String)>,
) -> Response {
    respond(
        async {
            let user = required(&auth).await?;
            let (_, project, role) = member_project(&user, &org, &project).await?;
            need(role, Role::Member, "review builds")?;
            let build = build_by_number(&project, number).await?;
            let snapshot = Snapshot::query()
                .filter(Snapshot::pid.eq(pid) & Snapshot::build_id.eq(build.id))
                .first()
                .await?
                .ok_or_else(UiError::not_found)?;
            // A position the snapshot doesn't have is a 404, as today; an existing page that can't take the action
            // is the action's own 400.
            let pages = domain::pages::of_many_without_text(&[&snapshot]).await?;
            if !pages.get(&snapshot.id).is_some_and(|p| p.iter().any(|p| p.position == position)) {
                return Err(UiError::not_found());
            }
            let build = domain::reviews::page_action(snapshot, build, project.id, position, &action, Some(user.id))
                .await?
                .map_err(UiError::bad_request)?;
            crate::events::BuildChanged { build_id: build.id }.dispatch().await?;
            Ok(build_summary(&build, true))
        }
        .await,
    )
}

/// `GET …/pulls/{number}`: everything a pull request changes, across its builds, with where review stands.
pub async fn pr_changeset(auth: Auth<User>, Params((org, project, number)): Params<(String, String, i32)>) -> Response {
    respond(
        async {
            let user = signed_in(&auth).await?;
            let viewer = viewer_project(user.as_ref(), &org, &project).await?;
            let suites = domain::changeset::changeset(&viewer.project, &domain::changeset::Target::Pr(number)).await?;
            if suites.is_empty() {
                return Err(UiError::not_found());
            }
            Ok(domain::changeset::json(&suites))
        }
        .await,
    )
}
