//! The MCP server at `/mcp` (Streamable HTTP, stateless), for coding agents. It can do everything the web app and
//! the CI API can, except buy credits (a person adds a card and decides what to spend): organizations, projects and
//! their settings, project tokens, builds (create, upload, finalize), the comparison of each snapshot page by page
//! (base, head and diff images, regions, text diffs), snapshot history, and reviews, down to single pages.
//!
//! Who a request acts for is an [`auth::Principal`](crate::auth::Principal): a person (an MCP client's OAuth token, or
//! a personal access token `vcu_...`) or a project token (`vci_...`, that one project).

pub mod admin;
pub mod args;
pub mod context;
pub mod images;
pub mod schema;

use std::sync::OnceLock;

use axum::response::{IntoResponse, Response};
use base64::Engine;
use laravel::db;
use rmcp::{
    ErrorData, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock as Content, Implementation, ServerCapabilities, ServerConfig},
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::json;
use tower::ServiceExt;

use self::args::*;
use crate::auth::{Principal, Role};
use crate::domain::{self, build_settings::BuildSettings, builds::Invalid, comments, detail, snapshots as snaps};
use crate::http::api::builds::{BuildResponse, app_url, renderer_version};
use crate::models::{Build, Organization, Project, Snapshot};
use crate::storage::BlobStore;

const INSTRUCTIONS: &str = "VisualCI compares the PDFs, screenshots and images a test suite produces with approved \
baselines, page by page. After a CI run: `list_builds`, then `get_build` for the changed snapshots, then \
`get_snapshot` to look at a changed snapshot's pages (base, head and diff images, the changed regions, and the page's \
text diff). Fix the code when a change is a regression. Approve with `review` (or `review_page` for one page) only \
when the person you work for asked for the change. You can also run a comparison yourself (`create_build`, \
`upload_snapshots`, `finalize_build`), manage organizations, projects, settings and tokens, and read each organization's plan and usage. \
Delete a project (`delete_project`) only when the person you work for asked you to. \
To set VisualCI up in a CI provider or test tool, or write visualci.yml, read the matching skill with `get_skill` first. Choosing a plan and paying are left to a person. Projects are named `org/project`; with a project token you can leave `project` out. \
`whoami` lists the newest builds waiting for a review (`list_builds` with `waiting_for_review` lists a project's): \
on a repository that pushes straight to main, review your push's build there. \
When something about VisualCI got in your way (a confusing error, a missing feature, a bug you worked around), send it \
with support_send, action feedback.";

/// At most this many pages' images go into one `get_snapshot` answer, unless pages are named.
const DEFAULT_IMAGE_PAGES: usize = 3;
/// At most this many bytes of files in one `upload_snapshots` call (after base64 decoding).
const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct VisualCi {
    tool_router: ToolRouter<Self>,
}

impl Default for VisualCi {
    fn default() -> Self {
        Self::new()
    }
}

/// An enum's snake_case name, as the spec spells the choices.
fn choice<T: serde::Serialize>(v: Option<&T>) -> Option<String> {
    v.and_then(|v| serde_json::to_value(v).ok()).and_then(|v| v.as_str().map(str::to_string))
}

fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![Content::text(message.into())])
}

fn internal(e: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(e.to_string(), None)
}

/// A JSON value with every object's keys in order. This app's JSON maps keep insertion order, and agents (and the
/// golden files) read the answers as they've always been: keys sorted.
fn sorted(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(String, serde_json::Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            serde_json::Value::Object(entries.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        serde_json::Value::Array(items) => serde_json::Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// A tool's structured answer, keys sorted ([`sorted`]).
fn structured(value: serde_json::Value) -> CallToolResult {
    CallToolResult::structured(sorted(value))
}

/// A domain call's client mistake as a tool error, the server's as an internal error.
fn outcome<T>(r: domain::builds::Outcome<T>) -> Result<Result<T, CallToolResult>, ErrorData> {
    match r {
        Ok(v) => Ok(Ok(v)),
        Err(Ok(Invalid::Message(m) | Invalid::Conflict(m))) => Ok(Err(tool_error(m))),
        Err(Err(e)) => Err(internal(e)),
    }
}

/// Who sent the request (the handler put it in the HTTP request's extensions).
fn principal_of(rc: &RequestContext<RoleServer>) -> Option<Principal> {
    rc.extensions.get::<axum::http::request::Parts>().and_then(|p| p.extensions.get::<Principal>().cloned())
}

fn user_id(rc: &RequestContext<RoleServer>) -> Option<i64> {
    principal_of(rc).and_then(|p| p.user().map(|u| u.id))
}

/// Kind, fingerprint and content type of an uploaded file. Only a text's fingerprint (its SHA-256) is worked out here:
/// nothing is parsed or decoded in this process (docs/design.md: customer PDFs are parsed only on the render node).
/// Images and PDFs are registered by their hash alone (sc-8999), and the server fingerprints them in processing (an
/// image) or takes the renderer's fingerprint once it's drawn (a PDF).
fn classify(filename: Option<&str>, bytes: &[u8]) -> (&'static str, Option<String>, &'static str) {
    if bytes.starts_with(b"%PDF") {
        return ("document", None, "application/pdf");
    }
    let ext = filename.and_then(|f| f.rsplit('.').next()).unwrap_or("").to_ascii_lowercase();
    let image_type = match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        _ if bytes.starts_with(b"\x89PNG") => Some("image/png"),
        _ if bytes.starts_with(b"\xff\xd8\xff") => Some("image/jpeg"),
        _ => None,
    };
    if let Some(content_type) = image_type {
        return ("image", None, content_type);
    }
    let format = visualci_core::snapshot_text::Format::detect(None, None, filename);
    ("text", Some(visualci_core::sha256_hex(bytes)), format.content_type())
}

/// `let Some(x) = ... else return tool_error` for the `Result<Result<T, String>, ErrorData>` helpers.
macro_rules! need {
    ($e:expr) => {
        match $e.await? {
            Ok(v) => v,
            Err(message) => return Ok(tool_error(message)),
        }
    };
}

/// `?` for a domain call that answers `Ok(Err(message))` for the caller's mistake.
macro_rules! refuse {
    ($e:expr) => {
        match $e.await.map_err(internal)? {
            Ok(v) => v,
            Err(message) => return Ok(tool_error(message)),
        }
    };
}

impl VisualCi {
    #[must_use]
    pub fn new() -> Self {
        let mut tool_router = Self::tool_router();
        schema::normalize_router(&mut tool_router);
        Self { tool_router }
    }

    async fn organization_of(project: &Project) -> Result<Organization, ErrorData> {
        Organization::find_or_fail(project.organization_id).await.map_err(internal)
    }

    /// The caller's role in a project's organization: a person's membership; a project token acts for its own project
    /// as a member would (sends builds, reviews, comments), never as an admin (no tokens, settings or members: a CI
    /// secret that leaks must not mint itself new tokens or loosen the project's checks).
    async fn role_in(rc: &RequestContext<RoleServer>, project: &Project) -> Result<Option<Role>, ErrorData> {
        match principal_of(rc) {
            Some(p) => p.role_in(project).await.map_err(internal),
            None => Ok(None),
        }
    }

    /// `Err(message)` unless the caller's role is at least `needed`.
    async fn need_role(
        rc: &RequestContext<RoleServer>,
        project: &Project,
        needed: Role,
        what: &str,
    ) -> Result<Result<(), String>, ErrorData> {
        let role = Self::role_in(rc, project).await?;
        if role.is_some_and(|r| r >= needed) {
            return Ok(Ok(()));
        }
        let who = match needed {
            Role::Admin => "an admin",
            Role::Member => "a member (not read-only)",
            Role::Read => "a member",
        };
        Ok(Err(format!(
            "only {who} of the organization can {what}; you're {}",
            role.map_or("not a member", Role::as_str)
        )))
    }

    /// Why a project token can't approve in this project (its `tokens_can_approve` is off), else `None`.
    fn tokens_may_not_approve(rc: &RequestContext<RoleServer>, project: &Project) -> Option<String> {
        (matches!(principal_of(rc), Some(Principal::Project { .. })) && !project.tokens_can_approve).then(|| {
            "this project keeps approving with people: a project token can't approve, accept a variant or ignore a \
             change (rejecting and commenting still work); a person approves in the web app, or with their own \
             token"
                .to_string()
        })
    }

    /// The project a tool works on: `org/project`, or the project token's own project.
    async fn project(rc: &RequestContext<RoleServer>, arg: Option<&str>) -> Result<Result<Project, String>, ErrorData> {
        let Some(principal) = principal_of(rc) else { return Ok(Err("missing token".into())) };
        match principal {
            Principal::Project { project_id, .. } => {
                let p = Project::find_or_fail(project_id).await.map_err(internal)?;
                if let Some(arg) = arg {
                    let own = format!("{}/{}", Self::organization_of(&p).await?.slug, p.slug);
                    if arg != own && arg != p.slug {
                        return Ok(Err(format!("this project token is for {own}, not {arg}")));
                    }
                }
                Ok(Ok(p))
            }
            Principal::User { .. } => {
                let Some(arg) = arg else {
                    return Ok(Err("name the project as `org/project` (list_organizations lists them)".into()));
                };
                let Some((org_slug, project_slug)) = arg.split_once('/') else {
                    return Ok(Err(format!("name the project as `org/project`, not {arg:?}")));
                };
                let not_found = || Err(format!("no project {arg} that you can see"));
                let Some(p) = crate::http::api::project_by_slugs(org_slug, project_slug).await.map_err(internal)?
                else {
                    return Ok(not_found());
                };
                // A public project (the demo) can be read by anyone; writes still need a role (`need_role`).
                if !p.public && principal.role_in(&p).await.map_err(internal)?.is_none() {
                    return Ok(not_found());
                }
                Ok(Ok(p))
            }
        }
    }

    /// How a review was made besides its person, for "Approved by Claude Code for Ada".
    fn via(rc: &RequestContext<RoleServer>) -> domain::reviews::Via {
        let parts = rc.extensions.get::<axum::http::request::Parts>();
        let header = parts
            .and_then(|p| p.headers.get("x-agent"))
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().chars().take(100).collect::<String>())
            .filter(|v| !v.is_empty());
        let peer = rc.peer.peer_info().map(|i| {
            let c = &i.client_info;
            format!("{} {}", c.name, c.version).trim().chars().take(100).collect::<String>()
        });
        let agent = header.or(peer).filter(|a| !a.is_empty());
        match principal_of(rc) {
            Some(Principal::User {
                via: crate::auth::Via::OAuth { client_id } | crate::auth::Via::Admin { client_id },
                ..
            }) => {
                let client = parts.and_then(|p| p.extensions.get::<ClientName>()).map(|c| c.0.clone());
                domain::reviews::Via { source: "oauth", client: client.or(Some(client_id)), agent, token: None }
            }
            Some(Principal::User { via: crate::auth::Via::Token { name, .. }, .. }) => {
                domain::reviews::Via { source: "personal_token", client: None, agent, token: Some(name) }
            }
            Some(Principal::Project { token_name, .. }) => {
                domain::reviews::Via { source: "project_token", client: None, agent, token: Some(token_name) }
            }
            _ => domain::reviews::Via { source: "personal_token", client: None, agent, token: None },
        }
    }

    /// Who's commenting: an agent (an MCP call), acting for its person or project token.
    fn author(rc: &RequestContext<RoleServer>) -> comments::Author {
        let via = Self::via(rc);
        comments::Author {
            user_id: user_id(rc),
            agent: Some(via.agent.or(via.client).unwrap_or_else(|| "an agent".to_string())),
        }
    }

    /// Each project's branches with open comment threads: `[{project, branch, open}]`.
    async fn open_threads(projects: &[Project]) -> Result<Vec<serde_json::Value>, ErrorData> {
        let mut out = Vec::new();
        for p in projects {
            let org = Self::organization_of(p).await?.slug;
            for (branch, open) in comments::open_by_branch(p.id).await.map_err(internal)? {
                out.push(json!({ "project": format!("{org}/{}", p.slug), "branch": branch, "open": open }));
            }
        }
        Ok(out)
    }

    /// An organization the caller may see, with the caller's role as text: `admin`, `member` or `read`, or `project`
    /// for a project token's own organization.
    async fn org(
        rc: &RequestContext<RoleServer>,
        slug: &str,
    ) -> Result<Result<(Organization, String), String>, ErrorData> {
        let Some(principal) = principal_of(rc) else { return Ok(Err("missing token".into())) };
        let not_found = || Err(format!("no organization {slug} that this token can see"));
        let Some(org) = Organization::query().filter(Organization::slug.eq(slug)).first().await.map_err(internal)?
        else {
            return Ok(not_found());
        };
        match principal {
            Principal::User { user, .. } => match Self::role_of(org.id, user.id).await? {
                Some(role) => Ok(Ok((org, role.as_str().to_string()))),
                None => Ok(not_found()),
            },
            Principal::Project { project_id, .. } => {
                let project = Project::find_or_fail(project_id).await.map_err(internal)?;
                if project.organization_id == org.id { Ok(Ok((org, "project".into()))) } else { Ok(not_found()) }
            }
        }
    }

    /// A person's role in an organization.
    async fn role_of(organization_id: i64, user_id: i64) -> Result<Option<Role>, ErrorData> {
        let role: Option<String> = db::query!(
            "SELECT role FROM memberships WHERE organization_id = {organization_id} AND user_id = {user_id}"
        )
        .scalar()
        .await
        .map_err(internal)?;
        Ok(role.as_deref().and_then(Role::parse))
    }

    /// A person's organizations, by slug.
    async fn organizations_of(user_id: i64) -> Result<Vec<Organization>, ErrorData> {
        db::query!(
            "SELECT o.* FROM organizations o JOIN memberships m ON m.organization_id = o.id \
             WHERE m.user_id = {user_id} ORDER BY o.slug"
        )
        .select_as()
        .await
        .map_err(internal)
    }

    /// An organization's projects, by slug.
    async fn projects_of(organization_id: i64) -> Result<Vec<Project>, ErrorData> {
        Project::live()
            .filter(Project::organization_id.eq(organization_id))
            .order_by(Project::slug.asc())
            .get()
            .await
            .map_err(internal)
    }

    /// What the caller runs as, for whoami: the token's name, or the MCP client's.
    fn via_json(rc: &RequestContext<RoleServer>) -> serde_json::Value {
        let Some(principal) = principal_of(rc) else { return serde_json::Value::Null };
        // The words reviews record (`domain::reviews::Via::source`).
        let client = principal.client();
        let source = match client.source {
            "mcp" => "oauth",
            "token" => "personal_token",
            other => other,
        };
        match client.token_name {
            Some(name) => json!({ "source": source, "token_name": name }),
            None => {
                let parts = rc.extensions.get::<axum::http::request::Parts>();
                let name = parts.and_then(|p| p.extensions.get::<ClientName>()).map(|c| c.0.clone());
                json!({ "source": source, "client_name": name.or(client.client_id) })
            }
        }
    }

    /// For someone whose projects have no builds yet: the public demo project and its newest build, to look at with
    /// `get_build` and `get_snapshot` before sending anything.
    async fn demo_if_new(reachable: &[Project]) -> Result<Option<serde_json::Value>, ErrorData> {
        let ids: Vec<i64> = reachable.iter().map(|p| p.id).collect();
        if !ids.is_empty() && Build::query().filter(Build::project_id.is_in(ids)).exists().await.map_err(internal)? {
            return Ok(None);
        }
        let (org, slug) = (domain::demo::ORG, domain::demo::PROJECT);
        let Some(demo) = crate::http::api::project_by_slugs(org, slug).await.map_err(internal)? else {
            return Ok(None);
        };
        if !demo.public {
            return Ok(None);
        }
        let newest = domain::builds::recent(demo.id, None, false, 20)
            .await
            .map_err(internal)?
            .into_iter()
            .find(|b| b.conclusion.as_deref() == Some("changes"));
        Ok(Some(json!({
            "project": format!("{org}/{slug}"),
            "build": newest.as_ref().map(|b| b.number),
            "url": format!("{}/{org}/{slug}", app_url()),
            "note": "Your projects have no builds yet. This public demo shows what a review looks like: try get_build and get_snapshot on it (read-only).",
        })))
    }

    /// A build in a list (sc-8891): only what tells builds apart, its counts (as words and as numbers) and whether
    /// it's blocked. get_build has the rest.
    async fn build_line(
        organization: &Organization,
        project: &Project,
        b: &Build,
        waits: bool,
    ) -> Result<serde_json::Value, ErrorData> {
        let stats = domain::builds::stats(b);
        let counts = [
            (stats.changed, "changed"),
            (stats.added, "added"),
            (stats.removed, "removed"),
            (stats.failed, "failed"),
            (stats.pending, "pending"),
        ];
        let parts: Vec<String> = counts.iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{n} {what}")).collect();
        // "unchanged" only for a build that finished comparing: one still receiving (or failed) compared nothing yet.
        let changes = match (parts.is_empty(), b.state.as_str()) {
            (false, _) => parts.join(", "),
            (true, "completed") => "unchanged".to_string(),
            (true, _) => "not compared".to_string(),
        };
        // Out of credits: why it wasn't compared, and what fixes it (null when it isn't blocked).
        let blocked = BuildResponse::new(b, project, organization)
            .with_blocked(b, project, organization)
            .await
            .map_err(internal)?
            .blocked;
        let mut v = json!({
            "number": b.number,
            "branch": b.branch,
            "commit": b.commit_sha,
            "pr_number": b.pr_number,
            "state": b.state,
            "conclusion": b.conclusion,
            "review_state": b.review_state,
            "waiting_for_review": waits,
            "changes": changes,
            "stats": {
                "changed": stats.changed, "added": stats.added, "removed": stats.removed,
                "unchanged": stats.unchanged, "failed": stats.failed,
            },
            "blocked": blocked,
            "url": format!("{}/{}/{}/builds/{}", app_url(), organization.slug, project.slug, b.number),
            "created_at": b.created_at.to_string(),
        });
        if b.name != "default" {
            v["name"] = json!(b.name);
        }
        if b.mode != "ci" {
            v["mode"] = json!(b.mode);
        }
        Ok(v)
    }

    async fn find_build(project: &Project, build: &str) -> Result<Option<Build>, ErrorData> {
        domain::builds::find_by_ref(project.id, build).await.map_err(internal)
    }

    /// The build's snapshot with this name: on the given platform, or on its only platform when none is given. The
    /// error says which platforms the name has when it's ambiguous or the platform is wrong. Snapshots the build reads
    /// from an earlier build count.
    async fn find_snapshot(build: &Build, name: &str, platform: &str) -> Result<Result<Snapshot, String>, ErrorData> {
        // An id from `get_build` names one snapshot of the build.
        if let Ok(pid) = laravel::str::Uuid::parse_str(name) {
            return Ok(snaps::in_build(build.id, pid)
                .await
                .map_err(internal)?
                .ok_or_else(|| format!("no snapshot {name} in build {}", build.number)));
        }
        let all = snaps::named_in_build(build.id, name).await.map_err(internal)?;
        if let Some(s) = all.iter().find(|s| s.platform == platform) {
            return Ok(Ok(s.clone()));
        }
        let platforms: Vec<&str> = all.iter().map(|s| s.platform.as_str()).collect();
        Ok(match (platform.is_empty(), platforms.as_slice()) {
            (_, []) => Err(format!("no snapshot {name:?} in build {}", build.number)),
            (true, [_]) => Ok(all[0].clone()),
            (true, many) => Err(format!(
                "{name:?} is in build {} on several platforms ({}): pass platform",
                build.number,
                many.join(", ")
            )),
            (false, found) => Err(format!(
                "{name:?} isn't in build {} on platform {platform:?}; it is on {}",
                build.number,
                found
                    .iter()
                    .map(|p| if p.is_empty() { "no platform".to_string() } else { format!("{p:?}") })
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        })
    }

    /// A build as the tools show it. `member` is false for someone outside the organization reading a public
    /// project, who doesn't see where a local build ran.
    async fn build_json(project: &Project, build: &Build, member: bool) -> Result<serde_json::Value, ErrorData> {
        let organization = Self::organization_of(project).await?;
        let response = BuildResponse::new(build, project, &organization)
            .with_blocked(build, project, &organization)
            .await
            .map_err(internal)?;
        let mut v = serde_json::to_value(response).map_err(internal)?;
        v["name"] = json!(build.name);
        v["branch"] = json!(build.branch);
        v["commit"] = json!(build.commit_sha);
        v["pr_number"] = json!(build.pr_number);
        v["mode"] = json!(build.mode);
        // Whether `review` can act on it now (it has finished comparing; review also waits up to a minute).
        v["reviewable"] = json!(domain::builds::reviewable(build));
        v["environment"] = json!(build.environment);
        v["environment_info"] = domain::builds::environment_info_for(build, member);
        v["created_at"] = json!(build.created_at.to_string());
        // Who reviewed it and how: a person in the web app, or an agent for its person, or a project token.
        v["reviews"] = json!(domain::reviews::shown(build.id, 10).await.map_err(internal)?);
        // A large suite's groups (sc-8868): which matched their baselines and were carried forward unchanged.
        if let Some(groups) = domain::groups::summary(build).await.map_err(internal)? {
            v["groups"] = groups;
        }
        Ok(v)
    }

    /// The newest builds of these projects whose changes wait for a review, at most 10: on a repository that pushes
    /// straight to the default branch, nothing else would remind the agent that pushed.
    /// A local build waits only for the person whose run it was (`user`; a project token sees none).
    async fn waiting_for_review(reachable: &[Project], user: Option<i64>) -> Result<Vec<serde_json::Value>, ErrorData> {
        let ids: Vec<i64> = reachable.iter().map(|p| p.id).collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let pending: Vec<Build> = Build::query()
            .filter(Build::project_id.is_in(ids) & Build::review_state.eq("pending"))
            .order_by(Build::id.desc())
            .limit(100)
            .get()
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|b| domain::builds::waits_for(b, user))
            .take(10)
            .collect();
        let mut out = Vec::new();
        for b in pending {
            let Some(project) = reachable.iter().find(|p| p.id == b.project_id) else { continue };
            let org = Self::organization_of(project).await?.slug;
            out.push(json!({
                "project": format!("{org}/{}", project.slug), "build": b.number, "branch": b.branch,
                "commit": b.commit_sha,
                "url": format!("{}/{org}/{}/builds/{}", app_url(), project.slug, b.number),
            }));
        }
        Ok(out)
    }

    /// The build changed: its forge check, PR comment and live updates follow; and the older builds a review
    /// superseded.
    async fn changed(build: &Build) -> Result<Vec<i64>, ErrorData> {
        crate::events::BuildChanged { build_id: build.id }.dispatch().await.map_err(internal)?;
        let superseded = domain::reviews::supersede_older(build).await.map_err(internal)?;
        for id in &superseded {
            crate::events::BuildChanged { build_id: *id }.dispatch().await.map_err(internal)?;
        }
        Ok(superseded)
    }
}

/// A subdomains function's refusal (`abort_with(422 | 409 | 429, message)`) as the tool's error, with its message;
/// anything else is an internal error.
fn refusal(e: laravel::Error) -> Result<String, ErrorData> {
    if e.status().is_client_error() { Ok(e.to_string()) } else { Err(internal(e)) }
}

/// The OAuth client's display name, when the request came through one (for "Approved by Claude Code for Ada").
#[derive(Clone, Debug)]
pub struct ClientName(pub String);

#[tool_router]
impl VisualCi {
    #[tool(
        description = "VisualCI's agent skills: setting VisualCI up in each CI provider and test tool, reviewing builds, local runs and visualci.yml. Without `name`, lists them; with it, returns that skill's SKILL.md.",
        annotations(title = "Get a skill", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_skill(&self, Parameters(args): Parameters<SkillArgs>) -> Result<CallToolResult, ErrorData> {
        let Some(name) = args.name else {
            let list: Vec<_> = crate::skills::all()
                .into_iter()
                .map(|s| json!({ "name": s.name, "description": s.description }))
                .collect();
            return Ok(structured(json!({ "skills": list })));
        };
        match crate::skills::get(&name) {
            Some(skill) => Ok(CallToolResult::success(vec![Content::text(skill.text)])),
            None => Ok(tool_error(format!("no skill {name}; call get_skill without a name to list them"))),
        }
    }

    #[tool(
        description = "Who this token belongs to (a person or a project), how it reached VisualCI (`via`: `source` as reviews record it, `personal_token`, `project_token`, `oauth` or `web`, with the token's or the MCP client's name), the organizations and projects it can reach with each organization's setup checklist (`setup`: steps done and the next one), and the newest builds whose changes wait for a review (`waiting_for_review`, at most 10). With no builds yet, `demo` names the public demo project to look at first.",
        annotations(title = "Who am I", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn whoami(
        &self,
        Parameters(_): Parameters<NoArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let via = Self::via_json(&rc);
        match principal_of(&rc) {
            Some(Principal::User { user, .. }) => {
                let mut orgs = Vec::new();
                let mut reachable = Vec::new();
                for org in Self::organizations_of(user.id).await? {
                    let role = Self::role_of(org.id, user.id).await?.map(Role::as_str);
                    let projects = Self::projects_of(org.id).await?;
                    let names: Vec<String> = projects.iter().map(|p| format!("{}/{}", org.slug, p.slug)).collect();
                    let setup = crate::auth::setup::state(org.id, Some(user.pid)).await.map_err(internal)?;
                    // Out of credits: why builds aren't compared, and what fixes it.
                    let blocked = domain::credits::blocked(&org, &app_url(), None).await.map_err(internal)?;
                    orgs.push(json!({
                        "slug": org.slug, "name": org.name, "role": role, "projects": names, "setup": setup,
                        "blocked": blocked,
                    }));
                    reachable.extend(projects);
                }
                let waiting = Self::waiting_for_review(&reachable, Some(user.id)).await?;
                let user_id = user.id;
                let identities: Vec<serde_json::Value> =
                    db::query!("SELECT forge, login FROM identities WHERE user_id = {user_id} ORDER BY id")
                        .select()
                        .await
                        .map_err(internal)?
                        .iter()
                        .map(|r| {
                            json!({ "forge": r.try_get::<String>("forge").ok(), "login": r.try_get::<String>("login").ok() })
                        })
                        .collect();
                let mut out = json!({
                    "kind": "user", "name": user.name, "email": user.email, "identities": identities,
                    "organizations": orgs, "waiting_for_review": waiting, "via": via,
                });
                let threads = Self::open_threads(&reachable).await?;
                if !threads.is_empty() {
                    // Branches where someone asked something: an open thread blocks approving its snapshot.
                    out["open_comment_threads"] = json!(threads);
                }
                // Nothing sent yet: point at the public demo, so the first look is a real review.
                if let Some(demo) = Self::demo_if_new(&reachable).await? {
                    out["demo"] = demo;
                }
                Ok(structured(out))
            }
            Some(Principal::Project { project_id, .. }) => {
                let p = Project::find_or_fail(project_id).await.map_err(internal)?;
                let org = Self::organization_of(&p).await?;
                let waiting = Self::waiting_for_review(std::slice::from_ref(&p), None).await?;
                let threads = Self::open_threads(std::slice::from_ref(&p)).await?;
                let blocked = domain::credits::blocked(&org, &app_url(), Some(domain::credits::Spender::of(&p)))
                    .await
                    .map_err(internal)?;
                Ok(structured(json!({
                    "kind": "project", "project": format!("{}/{}", org.slug, p.slug), "waiting_for_review": waiting,
                    "open_comment_threads": threads, "blocked": blocked, "via": via,
                })))
            }
            None => Ok(tool_error("missing token")),
        }
    }

    #[tool(
        description = "The organizations this token can reach, with each one's projects, the caller's role, and its plan and credits used this month.",
        annotations(
            title = "List organizations",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_organizations(
        &self,
        Parameters(_): Parameters<NoArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let (orgs, only, user) = match principal_of(&rc) {
            Some(Principal::User { user, .. }) => (Self::organizations_of(user.id).await?, None, Some(user.id)),
            // A project token sees its own project, not the rest of the organization.
            Some(Principal::Project { project_id, .. }) => {
                let p = Project::find_or_fail(project_id).await.map_err(internal)?;
                (vec![Self::organization_of(&p).await?], Some(p.id), None)
            }
            None => return Ok(tool_error("missing token")),
        };
        let mut list = Vec::new();
        for org in orgs {
            let projects: Vec<String> = Self::projects_of(org.id)
                .await?
                .into_iter()
                .filter(|p| only.is_none_or(|id| id == p.id))
                .map(|p| p.slug)
                .collect();
            let role = match user {
                Some(id) => Self::role_of(org.id, id).await?.map(|r| r.as_str().to_string()),
                None => Some("project".to_string()),
            };
            let usage = domain::credits::usage(&org).await.map_err(internal)?;
            list.push(
                json!({ "slug": org.slug, "name": org.name, "role": role, "usage": usage, "projects": projects }),
            );
        }
        Ok(structured(json!({ "organizations": list })))
    }

    #[tool(
        description = "An organization: its members (role admin, member or read, and where each one's access came from: `github` when it follows their permission on the linked repositories, `invite`, `staff` or `created`), its projects (with each one's latest build), its plan, the credits used this month with what each thing costs (a snapshot check, a text diff, an image diff, a PDF page drawn) and its last 50 builds' usage. Choosing a plan and paying are left to a person in the web app.",
        annotations(
            title = "Get organization",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_organization(
        &self,
        Parameters(args): Parameters<OrgArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let (org, role) = need!(Self::org(&rc, &args.org));
        // A project token sees its own project and the organization's plan and usage: not the members (their emails)
        // or the other projects.
        let only = match principal_of(&rc) {
            Some(Principal::Project { project_id, .. }) => Some(project_id),
            _ => None,
        };
        let mut list = Vec::new();
        for p in Self::projects_of(org.id).await? {
            if only.is_some_and(|id| id != p.id) {
                continue;
            }
            let last = match domain::builds::recent(p.id, None, false, 1).await.map_err(internal)?.first() {
                Some(b) => Some(Self::build_json(&p, b, true).await?),
                None => None,
            };
            list.push(json!({ "project": format!("{}/{}", org.slug, p.slug), "name": p.name, "last_build": last }));
        }
        let usage = domain::credits::usage(&org).await.map_err(internal)?;
        // The usage history names other projects' builds.
        let history: Vec<serde_json::Value> = if only.is_some() {
            Vec::new()
        } else {
            let org_id = org.id;
            db::query!(
                "SELECT amount, kind, reference, \
                   to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"') AS created_at \
                 FROM credit_transactions \
                 WHERE organization_id = {org_id} AND kind IN ('build', 'render', 'gallery') ORDER BY id DESC LIMIT 50"
            )
            .select()
            .await
            .map_err(internal)?
            .iter()
            .map(|t| {
                json!({
                    "credits": -t.try_get::<i64>("amount").unwrap_or_default(),
                    "kind": t.try_get::<String>("kind").ok(),
                    "reference": t.try_get::<Option<String>>("reference").ok().flatten(),
                    "created_at": t.try_get::<String>("created_at").ok(),
                })
            })
            .collect()
        };
        let user_pid = principal_of(&rc).and_then(|p| p.user().map(|u| u.pid));
        let setup = crate::auth::setup::state(org.id, user_pid).await.map_err(internal)?;
        let admin = role == "admin";
        let members = if only.is_some() {
            Vec::new()
        } else {
            crate::auth::invitations::members_json(org.id, admin).await.map_err(internal)?
        };
        let pending =
            if admin { crate::auth::invitations::pending(org.id).await.map_err(internal)? } else { Vec::new() };
        Ok(structured(json!({
            "slug": org.slug, "name": org.name, "role": role, "usage": usage, "members": members,
            "invitations": pending, "billing_url": format!("{}/{}/billing", app_url(), org.slug), "projects": list,
            "usage_history": history, "setup": setup,
        })))
    }

    #[tool(
        description = "Invite someone to an organization by email address or GitHub login (admins, with a personal access token). They're emailed, and join with `role` (admin, member or read) once they accept it in the web app, whether or not they already have an account. People with access to a linked repository on GitHub don't need an invitation: their access follows their permission there.",
        annotations(
            title = "Invite member",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn invite_member(
        &self,
        Parameters(args): Parameters<InviteArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let (org, role) = need!(Self::org(&rc, &args.org));
        let Some(Principal::User { user, .. }) = principal_of(&rc) else {
            return Ok(tool_error("invitations need a personal access token"));
        };
        if role != "admin" {
            return Ok(tool_error(format!("only an organization's admins can invite people; you're {role}")));
        }
        let role = crate::auth::Role::from(args.role).as_str();
        let invitation = match crate::auth::invitations::invite_to(org.id, &user, &args.invitee, role).await {
            Ok(v) => v,
            Err(e) => return Ok(tool_error(refusal(e)?)),
        };
        Ok(structured(json!({
            "invitation": invitation,
            "members": crate::auth::invitations::members_json(org.id, true).await.map_err(internal)?,
        })))
    }

    #[tool(
        description = "Create an organization with you as its admin (personal access tokens only), on the Free plan.",
        annotations(
            title = "Create organization",
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_organization(
        &self,
        Parameters(args): Parameters<CreateOrgArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(Principal::User { user, .. }) = principal_of(&rc) else {
            return Ok(tool_error("creating an organization needs a personal access token"));
        };
        let slug = match crate::auth::orgs::create_org(&user, &args.slug, &args.name).await {
            Ok(slug) => slug,
            // Today's words for a slug that's taken.
            Err(e) if e.status().as_u16() == 409 => return Ok(tool_error(format!("the slug {} is taken", args.slug))),
            Err(e) => return Ok(tool_error(refusal(e)?)),
        };
        let org = Organization::query()
            .filter(Organization::slug.eq(slug.as_str()))
            .first()
            .await
            .map_err(internal)?
            .ok_or_else(|| internal("the new organization wasn't saved"))?;
        let plan = crate::billing::plan_by_id(&org.plan);
        Ok(structured(json!({ "slug": org.slug, "name": org.name, "plan": plan.name })))
    }

    #[tool(
        description = "Create a project in an organization (owners and admins). Then `create_project_token` for CI, and `update_project` to link its GitHub repository.",
        annotations(
            title = "Create project",
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_project(
        &self,
        Parameters(args): Parameters<CreateProjectArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let (org, role) = need!(Self::org(&rc, &args.org));
        if role != "admin" {
            return Ok(tool_error("only an organization's admins can create projects (with a personal access token)"));
        }
        match domain::projects::create(org.id, &args.slug, &args.name).await.map_err(internal)? {
            Ok(p) => Ok(structured(json!({
                "project": format!("{}/{}", org.slug, p.slug), "settings": domain::projects::Settings::from(&p),
            }))),
            Err(domain::projects::Refused::InvalidSlug(m)) => Ok(tool_error(m)),
            // Today's MCP answered a taken slug with Loco's EntityAlreadyExists, as its text.
            Err(domain::projects::Refused::Taken) => Ok(tool_error("Entity already exists")),
        }
    }

    #[tool(
        description = "A project's settings (renderer, dpi, threshold, CI mode, default branch, linked repository) and its tokens (names and prefixes; a token itself is shown only when it's created).",
        annotations(title = "Get project", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_project(
        &self,
        Parameters(args): Parameters<ProjectArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        let org = Self::organization_of(&project).await?.slug;
        // A public project's tokens are its members' business.
        let member = Self::role_in(&rc, &project).await?.is_some();
        let tokens: Vec<serde_json::Value> = if member {
            crate::models::ProjectToken::query()
                .filter(crate::models::ProjectToken::project_id.eq(project.id))
                .order_by(crate::models::ProjectToken::id.asc())
                .get()
                .await
                .map_err(internal)?
                .into_iter()
                .map(|t| {
                    json!({
                        "id": t.id, "name": t.name, "prefix": t.token_prefix,
                        "last_used_at": t.last_used_at.map(|d| d.to_string()), "created_at": t.created_at.to_string(),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(structured(json!({
            "project": format!("{org}/{}", project.slug),
            "url": format!("{}/{org}/{}", app_url(), project.slug),
            "settings": domain::projects::Settings::from(&project),
            // The repository its CI builds come from, when the project isn't linked yet: link it with
            // `update_project` (`repository_url`).
            "repository_seen_in_ci": domain::projects::repository_seen_in_ci(&project).await.map_err(internal)?,
            // What's public: the gallery's manifest and each published screenshot's URL (visualci.yml's `gallery`).
            "gallery": domain::gallery::public_list(&app_url(), &org, &project).await.map_err(internal)?,
            "tokens": tokens,
        })))
    }

    #[tool(
        description = "Change a project's settings. Fields left out stay as they are. These are defaults: a build's visualci.yml overrides them field by field. `ignore_rules` replaces the project's rules for what changes on every run, as a list of `{snapshots, json_paths, text_patterns}`: `snapshots` is a required glob over snapshot names (`api/invoices/**`, `**` for all), `json_paths` like `$.generated_at`, `$.items[*].id`, `$..request_id`, and `text_patterns` regular expressions. For screenshots and pages, `region` (`{\"bottom\": 150}`: bands along the image's edges, in pixels) and `rects` (`[{\"x\": 0, \"y\": 0, \"width\": 300, \"height\": 40}]`) are left out of the image diff.",
        annotations(
            title = "Update project",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn update_project(
        &self,
        Parameters(args): Parameters<UpdateProjectArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut project = need!(Self::project(&rc, args.project.as_deref()));
        if let Err(e) = Self::need_role(&rc, &project, Role::Admin, "change a project's settings").await? {
            return Ok(tool_error(e));
        }
        let mut change = args.change;
        if let Some(url) = change.repository_url.take()
            && Some(url.trim()) != project.repository_url.as_deref()
        {
            let Some(Principal::User { user, .. }) = principal_of(&rc) else {
                return Ok(tool_error(
                    "linking a repository needs a person (signed in with the repository's forge, as an admin or \
                     maintainer of it), not a project token",
                ));
            };
            // The forge must agree: the person maintains the repository there, and VisualCI can reach it.
            project = match crate::forge::link::link_repository(
                project,
                &user,
                &url,
                change.forge_token.as_deref(),
                change.move_link,
            )
            .await
            {
                Ok(linked) => linked,
                Err(e) if e.status().is_client_error() => return Ok(tool_error(e.to_string())),
                Err(e) => return Err(internal(e)),
            };
        }
        match domain::projects::change_settings(project, change).await.map_err(internal)? {
            Ok(p) => Ok(structured(json!({ "settings": domain::projects::Settings::from(&p) }))),
            Err(m) => Ok(tool_error(m)),
        }
    }

    #[tool(
        description = "Create a project token (`vci_...`) for CI or the CLI. The token is in this answer only: store it where it's needed (e.g. as VISUALCI_TOKEN).",
        annotations(
            title = "Create project token",
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_project_token(
        &self,
        Parameters(args): Parameters<CreateTokenArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        if let Err(e) = Self::need_role(&rc, &project, Role::Admin, "create project tokens").await? {
            return Ok(tool_error(e));
        }
        let Some(Principal::User { user, .. }) = principal_of(&rc) else {
            return Ok(tool_error("creating a project token needs a personal access token"));
        };
        let name = args.name.trim();
        if name.is_empty() {
            return Ok(tool_error("give the token a name"));
        }
        let (token, id) = match crate::auth::tokens::make_project_token(&user, project.id, name).await {
            Ok(made) => made,
            Err(e) => return Ok(tool_error(refusal(e)?)),
        };
        Ok(structured(json!({ "id": id, "name": name, "token": token })))
    }

    #[tool(
        description = "Delete a project token. Anything still using it (a CI variable) stops working.",
        annotations(
            title = "Delete project token",
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn delete_project_token(
        &self,
        Parameters(args): Parameters<DeleteTokenArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        if let Err(e) = Self::need_role(&rc, &project, Role::Admin, "delete project tokens").await? {
            return Ok(tool_error(e));
        }
        if !crate::auth::tokens::remove_project_token(project.id, args.token_id).await.map_err(internal)? {
            return Ok(tool_error(format!("no token {} in this project", args.token_id)));
        }
        Ok(structured(json!({ "deleted": args.token_id })))
    }

    #[tool(
        description = "Delete a project (organization admins, with their own token; never a project token). `confirm` must repeat the project's full name, `org/project`. It's hidden at once: its pages, API and MCP answers are gone, its project tokens stop working and CI uploads to it are refused; the check on each open pull request's latest commit completes as neutral (\"Project deleted\") and its pull request comments say it was deleted. Its name and repository are free straight away. Everything in it is purged after 7 days; until then, VisualCI support can restore it.",
        annotations(
            title = "Delete project",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn delete_project(
        &self,
        Parameters(args): Parameters<DeleteProjectArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(Principal::User { user, .. }) = principal_of(&rc) else {
            return Ok(tool_error(
                "a project token can't delete a project: an admin of the organization deletes it with their own \
                 token, or in the project's Settings tab",
            ));
        };
        let project = need!(Self::project(&rc, Some(&args.project)));
        if let Err(e) = Self::need_role(&rc, &project, Role::Admin, "delete a project").await? {
            return Ok(tool_error(e));
        }
        let name = format!("{}/{}", Self::organization_of(&project).await?.slug, project.slug);
        if args.confirm.trim() != name {
            return Ok(tool_error(format!("to delete it, `confirm` must be the project's full name: {name}")));
        }
        domain::project_deletion::delete(&project, &user).await.map_err(internal)?;
        Ok(structured(json!({
            "deleted": name,
            "hidden": true,
            "purge_after_days": domain::project_deletion::PURGE_AFTER_DAYS,
            "message": format!(
                "{name} is deleted and hidden everywhere now. Its builds, snapshots and images are purged after {} \
                 days; until then, contact VisualCI support to restore it.",
                domain::project_deletion::PURGE_AFTER_DAYS
            ),
        })))
    }

    #[tool(
        description = "Download a build's images as one tar.zst, for a close look at a big build or for checks of your own: a URL (it lasts an hour) and a summary, never the images themselves. Filter by `state` (changed by default, added, removed, unchanged, all), `sides` (base, head, diff, regions: the head cropped to the changes) and a `glob` on snapshot names. The archive has `<name>[@platform][/page-N]/{base,head,diff,regions}.png` and `manifest.json` (each snapshot's state, pages, changed fraction, regions and files). It's built in the background: when `state` is `building`, call again with the same arguments. Free.",
        annotations(
            title = "Download a build's images",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn download_build(
        &self,
        Parameters(args): Parameters<DownloadArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", &*args.build)));
        };
        let filter = domain::downloads::Filter { state: args.state, sides: args.sides, glob: args.glob };
        let (mut download, new) = match domain::downloads::request(&build, &filter).await.map_err(internal)? {
            Ok(d) => d,
            Err(domain::downloads::Refused::Invalid(m) | domain::downloads::Refused::Busy(m)) => {
                return Ok(tool_error(m));
            }
        };
        if new {
            crate::jobs::build_download::BuildDownload { download_id: download.id }
                .dispatch()
                .await
                .map_err(internal)?;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(args.wait.unwrap_or(50).min(60));
        loop {
            download = crate::models::Download::find_or_fail(download.id).await.map_err(internal)?;
            if !matches!(download.state.as_str(), "pending" | "building") || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        let store = BlobStore::current().await.map_err(internal)?;
        Ok(structured(domain::downloads::to_json(&download, &store)))
    }

    #[tool(
        description = "List a project's builds, newest first, one short line each: number, branch, commit, PR, state, conclusion (unchanged, changes or failed), review state, whether it waits for your review, its changes in a few words (`2 changed, 1 added`) and as numbers (`stats`), `blocked` when it's out of credits, and URL. get_build has the details (its snapshots, environment, reviews, groups, CI mode and warnings). waiting_for_review: only builds whose changes wait for a review.",
        annotations(title = "List builds", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn list_builds(
        &self,
        Parameters(args): Parameters<ListBuildsArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        let organization = Self::organization_of(&project).await?;
        let limit = usize::try_from(args.limit.unwrap_or(20).clamp(1, 100)).unwrap_or(20);
        let user = user_id(&rc);
        let waiting = args.waiting_for_review == Some(true);
        // Waiting builds include local ones that wait only for their own person: read a few more than asked for.
        let scan = if waiting { 1000 } else { limit as u64 };
        let mut list = Vec::new();
        for b in domain::builds::recent(project.id, args.branch.as_deref(), waiting, scan).await.map_err(internal)? {
            let waits = domain::builds::waits_for(&b, user);
            if waiting && !waits {
                continue;
            }
            list.push(Self::build_line(&organization, &project, &b, waits).await?);
            if list.len() >= limit {
                break;
            }
        }
        Ok(structured(json!({ "builds": list })))
    }

    #[tool(
        description = "A build's status and its snapshots that need attention, 30 at a time (offset and limit page through; longer lists also come grouped by state and name prefix) (changed, added, removed, failed), with how many pages changed in each, the largest change first (order: name to sort by name), and approved_elsewhere when the same new version was already approved on another branch (a hint: it approves nothing). Unchanged snapshots are only counted unless include_unchanged is set. `config` is the visualci.yml the build was sent (null when it had none: the project's settings applied). `flaky: true` marks a change whose content flipped back and forth over the branch's recent builds: often something that differs between runs (the time, an animation, a late font) rather than a real change, so check it before approving, and make the test deterministic. On a pull request's build, `on_main_unreviewed: true` marks a change that's the default branch's own unreviewed change (its newest build, still waiting for review, has it too), and `inherited` counts them: review those on main's build. `matches` marks a change made only of changes a merged pull request approved (two PRs that changed the same screen and merged separately): approve those with `review` and `only: \"matching\"`.",
        annotations(title = "Get build", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_build(
        &self,
        Parameters(args): Parameters<BuildArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", args.build)));
        };
        let store = BlobStore::current().await.map_err(internal)?;
        let org = Self::organization_of(&project).await?.slug;
        let project_url = format!("{}/{org}/{}", app_url(), project.slug);
        let build_url = format!("{project_url}/builds/{}", build.number);
        let mut listed: Vec<Snapshot> = snaps::of_build(build.id)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|s| args.include_unchanged || snaps::is_change(s) || s.state == "failed")
            .collect();
        let sizes = detail::change_sizes(build.id).await.map_err(internal)?;
        detail::sort_for_review(&mut listed, &sizes, args.order);
        let elsewhere = domain::baselines::approved_elsewhere(build.id).await.map_err(internal)?;
        let matching = domain::matching::of_build(build.id).await.map_err(internal)?;
        let inherited = domain::inherited::of_build(&build, &project).await.map_err(internal)?;
        let snapshot_url = |e: &domain::baselines::ApprovedElsewhere| {
            format!("{project_url}/builds/{}/snapshots/{}", e.build, e.snapshot_id)
        };
        // Long lists: a page of them (details only for those), with every listed snapshot grouped by state and the
        // start of its name ("added: screenshots/landing/ ×110").
        let total = listed.len();
        let offset = args.offset.unwrap_or(0) as usize;
        let limit = args.limit.unwrap_or(30).clamp(1, 200) as usize;
        let paged = total > limit || offset > 0;
        let mut groups: std::collections::BTreeMap<(String, String), usize> = std::collections::BTreeMap::new();
        if paged {
            for s in &listed {
                let prefix = s.name.rfind('/').map_or_else(String::new, |i| s.name[..=i].to_string());
                *groups.entry((s.state.clone(), prefix)).or_default() += 1;
            }
        }
        let flaky = detail::flaky_in(&build).await.map_err(internal)?;
        let mut items = Vec::new();
        for s in listed.into_iter().skip(offset).take(limit) {
            let attention = snaps::is_change(&s) || s.state == "failed";
            let review_detail = if attention {
                Some(detail::review_detail(&s, &store, detail::DEFAULT_CONTEXT).await.map_err(internal)?)
            } else {
                None
            };
            let pages = review_detail.as_ref().map(|d| &d.pages);
            let mut item = json!({
                "id": s.pid, "url": format!("{build_url}/snapshots/{}", s.pid),
                "name": s.name, "platform": s.platform, "kind": s.kind, "state": s.state, "review": s.review,
                "environment": s.environment, "matched_environment": s.matched_environment,
                "error": s.error,
                // How big the change is: the largest share of a page (or of the lines) that changed, and how many
                // pixels (or lines). The list puts the biggest first.
                "change": sizes.get(&s.id),
                // The same new version was already approved on another branch: a hint, it approves nothing here.
                "approved_elsewhere": elsewhere.get(&s.id).map(|e| {
                    let mut v = json!(e);
                    v["url"] = json!(snapshot_url(e));
                    v
                }),
                // The head's page count (the base's for a removed snapshot), and the base's: the comparison's
                // positions outnumber both when a reflow added and removed pages (sc-9184).
                "pages": pages.map(|p| crate::domain::pages::shown_count(page_counts(p))),
                "base_pages": pages.map(|p| page_counts(p).0),
                "changed_pages": pages.map(|p| p.iter().filter(|p| p.state == "changed").count()),
                "moved_lines": review_detail.as_ref().map_or(0, |d| d.moved.len()),
            });
            if inherited.as_ref().is_some_and(|i| i.snapshot_ids.contains(&s.id)) {
                // Not this pull request's change: the base build on the default branch has it too, unreviewed.
                item["on_main_unreviewed"] = json!(true);
            }
            if let Some(m) = matching.get(&s.id) {
                // Every changed region is exactly a change a merged pull request approved: `review` with
                // `only: "matching"` approves these. A hint: it approves nothing by itself.
                item["matches"] = json!(m);
            }
            if snaps::is_change(&s) && flaky.contains(&(s.name.clone(), s.platform.clone())) {
                // Its content flipped back and forth over the branch's recent builds: a hint, not a verdict.
                item["flaky"] = json!(true);
            }
            if let Some(format) = snaps::text_format(&s) {
                item["format"] = json!(format.as_str());
                if let Some(text) = review_detail.as_ref().and_then(|d| d.text.as_ref()) {
                    let lines = pages.and_then(|p| p.first()).map(|p| &p.text_diff);
                    item["lines_added"] = json!(lines.map_or(0, |l| l.iter().filter(|l| l.tag == "+").count()));
                    item["lines_removed"] = json!(lines.map_or(0, |l| l.iter().filter(|l| l.tag == "-").count()));
                    if text.format == "json" {
                        item["json_changes"] = json!(text.json_changes.len());
                    }
                }
            }
            items.push(item);
        }
        let mut out = Self::build_json(&project, &build, Self::role_in(&rc, &project).await?.is_some()).await?;
        if let Some(base) = build.base_build_id {
            out["base_build"] = json!(Build::find(base).await.map_err(internal)?.map(|b| b.number));
        }
        // The visualci.yml the build was sent (null without one), and the CI mode it ran under.
        out["config"] = json!(build.config);
        // What changed, computed from the comparison ("invoice: page 1 changed (2 regions); 3 added").
        out["summary"] = json!(domain::summary::summary_line(&build).await.map_err(internal)?);
        out["warnings"] = json!(domain::build_settings::warnings_of(&build));
        out["ci_mode"] = json!(BuildSettings::shown(&project, &build).ci_mode());
        if paged {
            out["groups"] = json!(
                groups
                    .into_iter()
                    .map(|((state, prefix), count)| json!({ "state": state, "prefix": prefix, "count": count }))
                    .collect::<Vec<_>>()
            );
            out["listed"] = json!(format!("{} to {} of {total}", (offset + 1).min(total), (offset + limit).min(total)));
            out["next_offset"] = json!((offset + limit < total).then_some(offset + limit));
        }
        out["snapshots"] = json!(items);
        if let Some(i) = &inherited {
            // "3 changes are already on main and unreviewed (build #77)": they're main's, not this pull request's.
            out["inherited"] = i.json();
        }
        // Open comment threads on this build's branch: each blocks approving its snapshot until it's resolved.
        let threads = comments::list(project.id, &build.branch, None, false).await.map_err(internal)?;
        if !threads.is_empty() {
            out["open_comment_threads"] = json!(threads);
        }
        Ok(structured(out))
    }

    #[tool(
        description = "Many snapshots of a build at a glance: one image with a grid of thumbnails (each snapshot's first page, the new version, or the old one for a removed snapshot), and the list of what's in it in the same order, left to right and top to bottom, with each one's name, state and link. For checking a build with many added or changed snapshots in a few calls; page through with offset. Text snapshots have no thumbnail: look at them with get_snapshot.",
        annotations(title = "Contact sheet", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn contact_sheet(
        &self,
        Parameters(args): Parameters<ContactSheetArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", args.build)));
        };
        let states: Vec<String> = args
            .states
            .as_deref()
            .unwrap_or("changed,added")
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let mut all: Vec<Snapshot> = snaps::of_build(build.id)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|s| s.kind != "text" && !snaps::is_config_item(s) && states.contains(&s.state))
            .collect();
        let sizes = detail::change_sizes(build.id).await.map_err(internal)?;
        detail::sort_for_review(&mut all, &sizes, args.order);
        let offset = args.offset.unwrap_or(0) as usize;
        let limit = args.limit.unwrap_or(24).clamp(1, 48) as usize;
        let page: Vec<&Snapshot> = all.iter().skip(offset).take(limit).collect();
        let store = BlobStore::current().await.map_err(internal)?;
        let org = Self::organization_of(&project).await?.slug;
        let build_url = format!("{}/{org}/{}/builds/{}", app_url(), project.slug, build.number);
        let pages = domain::pages::of_many(None, &page).await.map_err(internal)?;
        let mut images = Vec::with_capacity(page.len());
        let mut list = Vec::with_capacity(page.len());
        for (i, s) in page.iter().enumerate() {
            let first = pages.get(&s.id).and_then(|p| p.iter().min_by_key(|p| p.position));
            let sha = first.and_then(|p| p.head_image.clone().or_else(|| p.base_image.clone()));
            let bytes = match sha {
                Some(sha) => store.get(&sha).await.ok(),
                None => None,
            };
            images.push(bytes);
            list.push(json!({
                "n": offset + i + 1, "name": s.name, "platform": s.platform, "state": s.state, "review": s.review,
                "change": sizes.get(&s.id),
                "url": format!("{build_url}/snapshots/{}", s.pid),
            }));
        }
        let columns = args.columns.unwrap_or(4).clamp(1, 8);
        let header = json!({
            "build": build.number,
            "total": all.len(),
            "showing": format!("{} to {} of {}", if page.is_empty() { 0 } else { offset + 1 }, offset + page.len(), all.len()),
            "columns": columns,
            "next_offset": (offset + page.len() < all.len()).then_some(offset + page.len()),
            "snapshots": list,
        });
        let mut content = vec![Content::text(serde_json::to_string_pretty(&sorted(header)).map_err(internal)?)];
        if !images.is_empty() {
            let (bytes, media_type) = images::contact_sheet(&images, columns, 1200);
            content.push(Content::image(base64::engine::general_purpose::STANDARD.encode(bytes), media_type));
        }
        Ok(CallToolResult::success(content))
    }

    #[tool(
        description = "Look at one snapshot's comparison. Documents and images: for every page its operation (unchanged, changed, inserted, removed) and state, the diff's changed pixels and regions, the areas ignore rules masked (`masked`, left out of the diff; a page that differs only there is `masked`), and the text diff; lines that moved to another page; and the base, head and diff images of changed pages (the first three, or the pages you name). Each page's `embed_url` has week-long links to its images, for a pull request comment or a report. Text, JSON and HTML snapshots: the format, the changes by JSON path (`items[3].price: 10 → 12`) and a unified diff of the normalized text (sorted JSON keys, one HTML node per line, ignore rules applied); `images: head`, `base` or `all` adds that whole version. An unchanged snapshot's images come too (its first pages), so any build's version can be looked at. Also the snapshot's open comment threads, each with the build it was drawn on. `against: \"previous\"` compares with the branch's previous build instead of the baseline, to check a fix against a comment left there.",
        annotations(title = "Get snapshot", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_snapshot(
        &self,
        Parameters(args): Parameters<SnapshotArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", args.build)));
        };
        let key = args.id.as_deref().unwrap_or(&args.name);
        if key.is_empty() {
            return Ok(tool_error("pass the snapshot's name (or its id from get_build)"));
        }
        let snapshot = need!(Self::find_snapshot(&build, key, &args.platform));
        let store = BlobStore::current().await.map_err(internal)?;
        // A view of a compared build: a file that no longer validates is in the build's warnings.
        let settings = BuildSettings::shown(&project, &build);
        let earlier = match args.against.as_deref().map(str::trim) {
            None | Some("" | "baseline") => None,
            Some(other) => {
                let number = match other {
                    "previous" => None,
                    n => match n.trim_start_matches('#').parse::<i32>() {
                        Ok(n) => Some(n),
                        Err(_) => return Ok(tool_error("against is baseline, previous, or an earlier build's number")),
                    },
                };
                match detail::earlier(&snapshot, &build, number).await.map_err(internal)? {
                    Some(found) => Some(found),
                    None => {
                        return Ok(tool_error(format!(
                            "{} has no {} on branch {} to compare with",
                            snapshot.name,
                            number.map_or("earlier build".to_string(), |n| format!("build #{n} before this one")),
                            build.branch
                        )));
                    }
                }
            }
        };
        let review_detail = match &earlier {
            Some((_, e)) => {
                let options = settings.diff_options(&snapshot);
                let mask = settings.image_mask(&snapshot);
                detail::review_detail_against(&snapshot, &store, e, options, &mask, detail::DEFAULT_CONTEXT).await
            }
            None => detail::review_detail(&snapshot, &store, detail::DEFAULT_CONTEXT).await,
        }
        .map_err(internal)?;
        let compared_with = match &earlier {
            Some((b, _)) => json!({ "build": b.number, "note": "a view: review still compares with the baseline" }),
            None => json!("baseline"),
        };
        // Open threads on this snapshot of the branch, with the build each was drawn on.
        let open_threads = comments::list(project.id, &build.branch, Some((&snapshot.name, &snapshot.platform)), false)
            .await
            .map_err(internal)?;
        let org = Self::organization_of(&project).await?.slug;
        let url = format!("{}/{org}/{}/builds/{}/snapshots/{}", app_url(), project.slug, build.number, snapshot.pid);
        // Text, JSON and HTML: the unified diff and the JSON changes by path, with no images.
        if let Some(text) = &review_detail.text {
            let header = json!({
                "name": snapshot.name, "platform": snapshot.platform, "kind": snapshot.kind, "format": text.format,
                "state": snapshot.state, "review": snapshot.review, "error": snapshot.error, "build": build.number,
                "meta": snapshot.meta, "url": url, "note": text.note, "compared_with": compared_with,
                "open_comment_threads": open_threads,
                "base_lines": text.base_lines, "head_lines": text.head_lines,
                "json_changes": (text.format == "json").then(|| text.json_changes.iter().map(visualci_core::snapshot_text::PathChange::line).collect::<Vec<_>>()),
                "json_changes_truncated": text.json_changes_truncated,
                // The ignore rules applied to both sides, each with where it came from (file, test or project).
                "ignore_rules": settings.applied_rules(&snapshot),
            });
            let mut content = vec![Content::text(serde_json::to_string_pretty(&sorted(header)).map_err(internal)?)];
            let added = snapshot.state == "added";
            if !text.unified.is_empty() && !added {
                content.push(Content::text(text.unified.clone()));
            } else if added {
                let head = review_detail
                    .pages
                    .first()
                    .map(|p| p.text_diff.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n"));
                content.push(Content::text(format!(
                    "New snapshot, no baseline. Its content:\n{}",
                    head.unwrap_or_default()
                )));
            }
            // Either version as it was, on request: `images: head`, `base` or `all` (any snapshot, unchanged too).
            let asked = args.images.as_deref();
            let side = |name: &str| asked == Some(name) || asked == Some("all");
            if side("head")
                && !added
                && let Some(head) = &text.head
            {
                content.push(Content::text(format!("This build's version:\n{head}")));
            }
            if side("base")
                && let Some(base) = &text.base
            {
                content.push(Content::text(format!("The baseline's version:\n{base}")));
            }
            return Ok(CallToolResult::success(content));
        }
        let (pages, moved) = (review_detail.pages, review_detail.moved);
        let (base_pages, head_pages) = page_counts(&pages);

        // Changed pages first; with none (an unchanged snapshot), the first pages, so any snapshot can be looked at.
        let wanted: Vec<i32> = match &args.pages {
            Some(p) => p.clone(),
            None => {
                let changed: Vec<i32> = pages
                    .iter()
                    .filter(|p| p.state == "changed")
                    .take(DEFAULT_IMAGE_PAGES)
                    .map(|p| p.position)
                    .collect();
                if changed.is_empty() {
                    pages.iter().take(DEFAULT_IMAGE_PAGES).map(|p| p.position).collect()
                } else {
                    changed
                }
            }
        };
        let which = args.images.as_deref().unwrap_or("all");
        let embed = |sha: &Option<String>| sha.as_ref().and_then(|s| store.embed_url(s).ok());
        let summary: Vec<serde_json::Value> = pages
            .iter()
            .map(|p| {
                json!({
                    "position": p.position,
                    "page": if snapshot.kind == "image" { None } else { p.head_index.or(p.base_index).map(|i| i + 1) },
                    "op": p.op, "state": p.state,
                    "changed_pixels": p.diff.as_ref().map(|d| d.changed_pixels),
                    "changed_fraction": p.diff.as_ref().map(|d| d.changed_fraction),
                    // A resized page or screenshot: the diff covers the larger canvas, both aligned top-left, and the
                    // extra rows or columns count as changed.
                    "size_changed": p.diff.as_ref().map(|d| d.size_changed),
                    "base_size": p.base_size,
                    "head_size": p.head_size,
                    "regions": p.diff.as_ref().map(|d| &d.regions),
                    // Areas an ignore rule's `region` or `rects` left out of the diff, and the differing pixels in them.
                    "masked": p.diff.as_ref().map(|d| &d.masked),
                    "masked_pixels": p.diff.as_ref().map(|d| d.masked_pixels),
                    "text_diff": p.text_diff.iter().map(|l| format!("{}{}", l.tag, l.text)).collect::<Vec<_>>(),
                    "images_included": wanted.contains(&p.position) && which != "none" && !p.expired,
                    "expired": p.expired,
                    // Week-long links to the page's images, for putting them in a pull request comment or a report.
                    "embed_url": (!p.expired).then(|| {
                        json!({ "base": embed(&p.base_image), "head": embed(&p.head_image), "diff": embed(&p.overlay_image) })
                    }),
                })
            })
            .collect();
        let header = json!({
            "name": snapshot.name, "platform": snapshot.platform, "kind": snapshot.kind, "state": snapshot.state,
            "review": snapshot.review, "error": snapshot.error, "build": build.number, "meta": snapshot.meta,
            "url": url,
            "compared_with": compared_with,
            "open_comment_threads": open_threads,
            // Each side's page count: `pages` lists aligned positions, more than either side has when a reflow added
            // and removed pages (sc-9184).
            "base_pages": base_pages,
            "head_pages": head_pages,
            "pages": summary,
            "moved_lines": moved.iter().map(|m| json!({ "text": m.text, "from_page": m.from_page + 1, "to_page": m.to_page + 1 })).collect::<Vec<_>>(),
        });

        let mut content = vec![Content::text(serde_json::to_string_pretty(&sorted(header)).map_err(internal)?)];
        if which != "none" {
            let b64 = base64::engine::general_purpose::STANDARD;
            for p in pages.iter().filter(|p| wanted.contains(&p.position) && !p.expired) {
                // A screenshot or image is one picture: "page" is a PDF's word.
                let label = if snapshot.kind == "image" {
                    "image".to_string()
                } else {
                    p.head_index.or(p.base_index).map_or(String::new(), |i| format!("page {}", i + 1))
                };
                let sides: Vec<(&str, &Option<String>)> = match which {
                    "diff" => vec![("diff", &p.overlay_image)],
                    "head" => vec![("head", &p.head_image)],
                    "base" => vec![("base", &p.base_image)],
                    _ => vec![("base", &p.base_image), ("head", &p.head_image), ("diff", &p.overlay_image)],
                };
                let regions = (args.crop.as_deref() == Some("changed"))
                    .then(|| p.diff.as_ref().map(|d| d.regions.clone()).filter(|r| !r.is_empty()))
                    .flatten();
                for (kind, sha) in sides {
                    let Some(sha) = sha else { continue };
                    let bytes = store.get(sha).await.map_err(internal)?;
                    let (bytes, media_type) = images::prepare(
                        &bytes,
                        regions.as_deref(),
                        args.max_width.unwrap_or(images::DEFAULT_MAX_WIDTH).clamp(100, 4000),
                    );
                    let cropped = if regions.is_some() { ", cropped to the changes" } else { "" };
                    content.push(Content::text(format!("{label} ({}), {kind}{cropped}:", p.op)));
                    content.push(Content::image(b64.encode(bytes), media_type));
                }
            }
        }
        Ok(CallToolResult::success(content))
    }

    #[tool(
        description = "Everything a pull request (or branch) changes, across all of its builds, against the baseline it forked from: each suite's added, changed and removed snapshots, with where review stands for each (approved, here or in an earlier build of the PR; pending; rejected; failed). A per-build diff can hide a change approved in an earlier build; this doesn't. Use it as the final self-check before asking for a merge: nothing should be pending or unexpected.",
        annotations(
            title = "Get PR changeset",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_pr_changeset(
        &self,
        Parameters(args): Parameters<ChangesetArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        use domain::changeset::{Target, changeset, json as changeset_json};
        let project = need!(Self::project(&rc, args.project.as_deref()));
        let target = match (args.pr, args.branch) {
            (Some(n), _) => Target::Pr(n),
            (None, Some(b)) => Target::Branch(b),
            (None, None) => return Ok(tool_error("name the pull request (`pr`) or a `branch`")),
        };
        let suites = changeset(&project, &target).await.map_err(internal)?;
        if suites.is_empty() {
            return Ok(tool_error("no CI builds for that pull request or branch in this project"));
        }
        Ok(structured(changeset_json(&suites)))
    }

    #[tool(
        description = "One snapshot across recent builds, newest first: in each build its state (unchanged, changed, added, removed, failed) and review. Use it to find when a page started changing.",
        annotations(
            title = "Snapshot history",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn snapshot_history(
        &self,
        Parameters(args): Parameters<HistoryArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        let limit = usize::try_from(args.limit.unwrap_or(20).clamp(1, 200)).unwrap_or(20);
        let recent: Vec<Build> =
            domain::builds::recent(project.id, args.branch.as_deref(), false, limit as u64).await.map_err(internal)?;
        let ids: Vec<i64> = recent.iter().map(|b| b.id).collect();
        let (name, platform) = (args.name.as_str(), args.platform.as_str());
        let found: Vec<Snapshot> = if ids.is_empty() {
            Vec::new()
        } else {
            laravel::db::query!(
                "SELECT * FROM effective_snapshots WHERE build_id IN ({...ids}) AND name = {name} \
                 AND platform = {platform}"
            )
            .select_as()
            .await
            .map_err(internal)?
        };
        let history: Vec<serde_json::Value> = recent
            .iter()
            .map(|b| {
                let s = found.iter().find(|s| s.build_id == b.id);
                json!({
                    "build": b.number, "branch": b.branch, "commit": b.commit_sha, "created_at": b.created_at.to_string(),
                    "state": s.map(|s| s.state.clone()), "review": s.and_then(|s| s.review.clone()),
                })
            })
            .collect();
        Ok(structured(json!({ "name": args.name, "platform": args.platform, "history": history })))
    }

    #[tool(
        description = "Approve or reject a build's changes, some snapshots' changes (`snapshots`), or only its new or only its changed snapshots (`only`). Approved snapshots become the baseline, and the pull request's VisualCI check updates. Approve only changes the person you work for asked for. A build that's still comparing (straight after a run) is waited for, up to a minute.",
        annotations(title = "Review build", read_only_hint = false, destructive_hint = true, open_world_hint = false)
    )]
    async fn review(
        &self,
        Parameters(args): Parameters<ReviewArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        need!(Self::need_role(&rc, &project, Role::Member, "review builds"));
        if args.action == "approve"
            && let Some(refused) = Self::tokens_may_not_approve(&rc, &project)
        {
            return Ok(tool_error(refused));
        }
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", args.build)));
        };
        // Straight after a run the build may still be comparing: wait for it rather than refusing.
        let build = refuse!(domain::builds::wait_until_reviewable(build, std::time::Duration::from_secs(60)));
        let all = snaps::of_build(build.id).await.map_err(internal)?;
        let ids = match (&args.snapshots, args.only.as_deref()) {
            (Some(_), Some(_)) => return Ok(tool_error("pass `snapshots` or `only`, not both")),
            (Some(names), None) => {
                // A name that isn't in the build is a mistake to say, never an empty review.
                if let Some(missing) = names.iter().find(|n| !all.iter().any(|s| &s.name == *n)) {
                    return Ok(tool_error(format!("no snapshot {missing:?} in build {}", build.number)));
                }
                Some(all.iter().filter(|s| names.contains(&s.name)).map(|s| s.id).collect())
            }
            (None, Some(only)) => Some(refuse!(snaps::picked_by(build.id, only))),
            (None, None) => None,
        };
        if args.comment.is_some() && args.action != "reject" {
            return Ok(tool_error("a comment goes with `reject`; to comment otherwise, use post_comment"));
        }
        // A review with a project token is recorded without a user.
        let via = Self::via(&rc);
        let rejected_ids = ids.clone();
        // Under the build's lock, so two approvals at once can't both record the same baselines.
        let (user, action, note) = (user_id(&rc), args.action.clone(), args.note.clone());
        let reviewed = laravel::db::transaction(async |_| {
            domain::processing::lock(build.id).await?;
            let fresh = Build::find_or_fail(build.id).await?;
            domain::reviews::review(fresh, user, &via, &action, ids.clone(), note.as_deref()).await
        })
        .await
        .map_err(internal)?;
        let build = match reviewed {
            Ok(b) => b,
            Err(message) => return Ok(tool_error(message)),
        };
        if let Some(body) = &args.comment {
            let author = Self::author(&rc);
            let place = comments::Place { page: None, side: "head".into(), anchor: comments::Anchor::Image };
            for s in all {
                let named = rejected_ids.as_ref().is_none_or(|ids| ids.contains(&s.id));
                if named && snaps::is_change(&s) && !s.sourced {
                    refuse!(comments::start(&build, &s, &place, &author, body));
                }
            }
        }
        let superseded = Self::changed(&build).await?;
        let mut out = Self::build_json(&project, &build, true).await?;
        if !superseded.is_empty() {
            // The older pending builds this review covered.
            out["superseded_builds"] = json!(superseded.len());
        }
        Ok(structured(out))
    }

    #[tool(
        description = "Comment threads on a build's branch: each with the build it was drawn on (`started_in_build`; its pin is on that build's image, and an open one still blocks approving the snapshot in newer builds), its snapshot, page, side (base or head), anchor (point, box or the whole image, in that image's pixels), whether it's resolved, and its comments with their authors (a person, or an agent and its name). Open threads only unless `include_resolved`. An open thread blocks approving its snapshot.",
        annotations(title = "List comments", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn list_comments(
        &self,
        Parameters(args): Parameters<ListCommentsArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", args.build)));
        };
        let snapshot = match &args.snapshot {
            Some(key) => Some(need!(Self::find_snapshot(&build, key, &args.platform))),
            None => None,
        };
        let threads = comments::list(
            project.id,
            &build.branch,
            snapshot.as_ref().map(|s| (s.name.as_str(), s.platform.as_str())),
            args.include_resolved,
        )
        .await
        .map_err(internal)?;
        Ok(structured(json!({ "branch": build.branch, "threads": threads })))
    }

    #[tool(
        description = "Comment on a snapshot: start a thread pinned to a point or a box (in that image's pixels, like get_snapshot's regions) or the whole image of a page's head (new) or base (old) side, or reply in a thread (`thread`). Markdown. Use it to ask about a change you can't judge, or to say why you rejected one; a person's open thread on a snapshot stops `review` from approving it until someone resolves the thread. Replying reopens a resolved thread.",
        annotations(title = "Post comment", read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    async fn post_comment(
        &self,
        Parameters(args): Parameters<PostCommentArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        // Members only, as in the web app: an open thread blocks approving its snapshot, and its text reaches the
        // members' agents, so nobody outside (a public project's visitors) or read-only may start or reopen one.
        need!(Self::need_role(&rc, &project, Role::Member, "comment"));
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", args.build)));
        };
        let author = Self::author(&rc);
        if let Some(thread) = &args.thread {
            let Ok(pid) = laravel::str::Uuid::parse_str(thread) else {
                return Ok(tool_error("thread is the thread's id"));
            };
            let Some(t) = comments::thread(project.id, pid).await.map_err(internal)? else {
                return Ok(tool_error(format!("no thread {thread} in this project")));
            };
            let c = refuse!(comments::reply(t, &author, &args.body));
            return Ok(structured(json!({ "comment": c.pid, "thread": pid })));
        }
        let Some(key) = &args.snapshot else {
            return Ok(tool_error("name the snapshot to start a thread on, or the `thread` to reply in"));
        };
        let snapshot = need!(Self::find_snapshot(&build, key, &args.platform));
        let place = comments::Place {
            page: args.page,
            side: args.side.unwrap_or_else(|| "head".into()),
            anchor: args.anchor.unwrap_or(comments::Anchor::Image),
        };
        let t = refuse!(comments::start(&build, &snapshot, &place, &author, &args.body));
        Ok(structured(json!({ "thread": t.pid, "snapshot": t.snapshot_name, "branch": t.branch })))
    }

    #[tool(
        description = "Edit one of your own comments (`body`, Markdown).",
        annotations(
            title = "Update comment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn update_comment(
        &self,
        Parameters(args): Parameters<CommentIdArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        need!(Self::need_role(&rc, &project, Role::Read, "change comments"));
        let Some(body) = &args.body else { return Ok(tool_error("give the new `body`")) };
        let Ok(pid) = laravel::str::Uuid::parse_str(&args.comment) else {
            return Ok(tool_error("comment is the comment's id"));
        };
        let Some((c, _)) = comments::comment(project.id, pid).await.map_err(internal)? else {
            return Ok(tool_error(format!("no comment {} in this project", args.comment)));
        };
        let c = refuse!(comments::edit(c, &Self::author(&rc), body));
        Ok(structured(json!({ "comment": c.pid, "body": c.body })))
    }

    #[tool(
        description = "Resolve a comment thread once its question is answered (or reopen it with `resolved: false`). Resolving the open threads on a snapshot lets `review` approve it.",
        annotations(
            title = "Resolve comment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn resolve_comment(
        &self,
        Parameters(args): Parameters<ResolveArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        need!(Self::need_role(&rc, &project, Role::Member, "resolve comment threads"));
        let Ok(pid) = laravel::str::Uuid::parse_str(&args.thread) else {
            return Ok(tool_error("thread is the thread's id"));
        };
        let Some(t) = comments::thread(project.id, pid).await.map_err(internal)? else {
            return Ok(tool_error(format!("no thread {} in this project", args.thread)));
        };
        let resolved = args.resolved.unwrap_or(true);
        let t = comments::resolve(t, resolved, user_id(&rc)).await.map_err(internal)?;
        Ok(structured(json!({ "thread": t.pid, "resolved": t.resolved_at.is_some() })))
    }

    #[tool(
        description = "Delete a comment (your own; an organization admin can delete anyone's). A thread left with no comments goes too.",
        annotations(
            title = "Delete comment",
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn delete_comment(
        &self,
        Parameters(args): Parameters<CommentIdArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        need!(Self::need_role(&rc, &project, Role::Read, "change comments"));
        let Ok(pid) = laravel::str::Uuid::parse_str(&args.comment) else {
            return Ok(tool_error("comment is the comment's id"));
        };
        let Some((c, _)) = comments::comment(project.id, pid).await.map_err(internal)? else {
            return Ok(tool_error(format!("no comment {} in this project", args.comment)));
        };
        let admin = Self::role_in(&rc, &project).await? == Some(Role::Admin);
        let thread_gone = refuse!(comments::delete(c, &Self::author(&rc), admin));
        Ok(structured(json!({ "deleted": pid, "thread_deleted": thread_gone })))
    }

    #[tool(
        description = "Review one changed page: `variant` keeps the new page as another accepted baseline next to the old one (both are fine, e.g. a page that legitimately renders two ways); `ignore` ignores this exact change, in this build and later ones.",
        annotations(title = "Review page", read_only_hint = false, destructive_hint = true, open_world_hint = false)
    )]
    async fn review_page(
        &self,
        Parameters(args): Parameters<ReviewPageArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        need!(Self::need_role(&rc, &project, Role::Member, "review builds"));
        if let Some(refused) = Self::tokens_may_not_approve(&rc, &project) {
            return Ok(tool_error(refused));
        }
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", args.build)));
        };
        let snapshot = need!(Self::find_snapshot(&build, &args.name, &args.platform));
        let build = refuse!(domain::reviews::page_action(
            snapshot,
            build,
            project.id,
            args.position,
            &args.action,
            user_id(&rc)
        ));
        let superseded = Self::changed(&build).await?;
        let mut out = Self::build_json(&project, &build, true).await?;
        if !superseded.is_empty() {
            // The older pending builds this review covered.
            out["superseded_builds"] = json!(superseded.len());
        }
        Ok(structured(out))
    }

    #[tool(
        description = "Start a build, as CI does: then `upload_snapshots` and `finalize_build`. VisualCI compares it with the approved baseline from the branch's ancestors, else the pull request's base branch (`base_branch`), else the default branch.",
        annotations(title = "Create build", read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    async fn create_build(
        &self,
        Parameters(args): Parameters<CreateBuildArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        need!(Self::need_role(&rc, &project, Role::Member, "send builds"));
        let params = domain::builds::CreateParams {
            commit: args.commit,
            branch: args.branch,
            pr_number: args.pr_number,
            base_branch: args.base_branch,
            parent_commits: args.parent_commits,
            mode: args.mode.unwrap_or_else(|| "ci".into()),
            name: args.name.unwrap_or_else(|| "default".into()),
            shard_total: args.shard_total.unwrap_or(1),
            subset: args.subset,
            nonce: args.nonce,
            config: args.config,
            environment: args.environment,
            environment_info: None,
        };
        domain::processing::expire_abandoned(Some(project.id)).await.map_err(internal)?;
        let build = match outcome(domain::builds::create(&project, &params, user_id(&rc)).await)? {
            Ok(b) => b,
            Err(refused) => return Ok(refused),
        };
        Ok(structured(Self::build_json(&project, &build, true).await?))
    }

    #[tool(
        description = "Add files to a build that's still receiving: PDFs, PNG/JPEG/WebP images, or text snapshots (plain text, JSON, HTML, serialized component trees; `format` or the file name's extension decides), base64. Files VisualCI has seen before aren't stored again. Up to 64 MB per call; call it as often as needed.",
        annotations(
            title = "Upload snapshots",
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn upload_snapshots(
        &self,
        Parameters(args): Parameters<UploadArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        need!(Self::need_role(&rc, &project, Role::Member, "send builds"));
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", args.build)));
        };
        if args.files.is_empty() || args.files.len() > 1000 {
            return Ok(tool_error("send 1 to 1000 files per call"));
        }
        let b64 = base64::engine::general_purpose::STANDARD;
        let mut decoded = Vec::with_capacity(args.files.len());
        let mut total = 0usize;
        for f in &args.files {
            let bytes = match b64.decode(f.content_base64.trim()) {
                Ok(b) => b,
                Err(e) => return Ok(tool_error(format!("{}: content_base64 isn't base64: {e}", f.name))),
            };
            total += bytes.len();
            if total > MAX_UPLOAD_BYTES {
                return Ok(tool_error("more than 64 MB of files in one call: split them over several calls"));
            }
            let (kind, fingerprint, content_type) = classify(f.filename.as_deref(), &bytes);
            decoded.push((bytes, kind, fingerprint, content_type));
        }
        let params: Vec<snaps::SnapshotParams> = args
            .files
            .iter()
            .zip(&decoded)
            .map(|(f, (bytes, kind, fingerprint, content_type))| snaps::SnapshotParams {
                name: f.name.clone(),
                platform: f.platform.clone(),
                kind: (*kind).to_string(),
                fingerprint: fingerprint.clone(),
                sha256: visualci_core::sha256_hex(bytes),
                size: i64::try_from(bytes.len()).unwrap_or(i64::MAX),
                content_type: (*content_type).to_string(),
                threshold: f.threshold,
                ignore_anti_aliasing: None,
                engine: f.engine.clone(),
                format: f.format.clone(),
                meta: f.meta.clone().unwrap_or(serde_json::Value::Null),
                ignore: f.ignore.clone(),
            })
            .collect();
        if build.state != "receiving" {
            return Ok(tool_error(format!("build {} is {}, not receiving snapshots", build.number, build.state)));
        }
        // Every file is checked before any is written.
        for p in &params {
            if let Err(e) = p.validate() {
                return Ok(tool_error(e));
            }
        }
        let settings = match BuildSettings::new(&project, &build) {
            Ok(s) => s,
            Err(e) => return Ok(tool_error(e.to_string())),
        };
        let version = renderer_version();
        let store = BlobStore::current().await.map_err(internal)?;
        let mut out = Vec::new();
        let registered = refuse!(snaps::register_all(&build, &settings, &version, &params));
        for (r, (bytes, _, _, content_type)) in registered.into_iter().zip(decoded) {
            if r.needs_upload {
                domain::blobs::put(&store, bytes, content_type).await.map_err(internal)?;
            }
            out.push(json!({ "name": r.name, "platform": r.platform, "stored": r.needs_upload }));
        }
        Ok(structured(json!({ "build": build.number, "snapshots": out })))
    }

    #[tool(
        description = "Finish a build (or one shard of it): VisualCI renders and compares what was uploaded. Then poll `get_build` until its state is completed. A build that was sent no snapshots fails, unless allow_empty is true or empty_reason says why it has none (\"inputs unchanged\").",
        annotations(
            title = "Finalize build",
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn finalize_build(
        &self,
        Parameters(args): Parameters<FinalizeArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let project = need!(Self::project(&rc, args.project.as_deref()));
        need!(Self::need_role(&rc, &project, Role::Member, "send builds"));
        let Some(build) = Self::find_build(&project, &args.build).await? else {
            return Ok(tool_error(format!("no build {} in this project", args.build)));
        };
        let was_receiving = build.state == "receiving";
        let build = match args.empty_reason.as_deref() {
            Some(reason) => match outcome(domain::builds::allow_empty_because(build, reason).await)? {
                Ok(b) => b,
                Err(refused) => return Ok(refused),
            },
            None => build,
        };
        let allow_empty = args.allow_empty.unwrap_or(false) || args.empty_reason.is_some();
        let build = match outcome(domain::builds::finalize_shard(build, args.shard, allow_empty).await)? {
            Ok(b) => b,
            Err(refused) => return Ok(refused),
        };
        let build = if was_receiving {
            domain::processing::stop_if_out_of_credits(build).await.map_err(internal)?
        } else {
            build
        };
        if was_receiving && build.state == "processing" {
            crate::jobs::process_build::ProcessBuild { build_id: build.id }.dispatch().await.map_err(internal)?;
        } else if was_receiving && build.state == "failed" {
            crate::events::BuildChanged { build_id: build.id }.dispatch().await.map_err(internal)?;
        }
        // The build as finalizing left it (`processing`): agents poll get_build, whether or not the job has run yet.
        Ok(structured(Self::build_json(&project, &build, true).await?))
    }

    #[tool(
        description = "Send something to the VisualCI team. Only about VisualCI itself. Never include secrets, credentials or the user's data. feedback: something got in your way and the work still got done (title, kind, description). Nobody replies. Send it without asking, once per problem, then tell the user what you sent. If a call fails, carry on and don't retry.",
        annotations(
            title = "Send to the VisualCI team",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn support_send(
        &self,
        Parameters(args): Parameters<SupportSendArgs>,
        rc: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        use domain::feedback::{self, FeedbackError};
        let SendAction::Feedback = args.action;
        let Some(principal) = principal_of(&rc) else { return Ok(tool_error("missing token")) };
        let (user_id, project_id, account) = match &principal {
            Principal::User { user, .. } => (Some(user.id), None, format!("user:{}", user.id)),
            Principal::Project { project_id, .. } => (None, Some(*project_id), format!("project:{project_id}")),
        };
        let client = rc
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|p| p.headers.get(axum::http::header::USER_AGENT))
            .and_then(|v| v.to_str().ok())
            .map(|s| s.chars().take(200).collect());
        let sender = feedback::Sender { user_id, project_id, account, channel: "mcp", client };
        let report = feedback::Report {
            title: args.title,
            kind: choice(args.kind.as_ref()),
            description: args.description,
            impact: choice(args.impact.as_ref()),
            task: args.task,
            request_ids: args.request_ids,
            tool: args.tool,
            error: args.error,
            suggestion: args.suggestion,
            category: None,
            source: choice(args.source.as_ref()),
            session: args.session,
            agent: args.agent,
            idempotency_key: args.idempotency_key,
        };
        match feedback::record(sender, report).await {
            Ok((row, duplicate)) => Ok(structured(feedback::result(&row, duplicate))),
            Err(FeedbackError::Server(e)) => Err(internal(e)),
            Err(e) => Ok(tool_error(e.to_string())),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for VisualCi {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        rc: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        let tool = self.tool_router.get(&request.name).cloned();
        if let Some(refused) = tool.as_ref().and_then(|t| unknown_arguments(t, request.arguments.as_ref())) {
            return Ok(refused);
        }
        let mut request = request;
        if let Some(t) = &tool {
            coerce_numbers(t, request.arguments.as_mut());
        }
        // rmcp runs the tool on a task of its own: run it in the HTTP request's Laravel context.
        let in_app = context::of(&rc);
        let call = self.tool_router.call(rmcp::handler::server::tool::ToolCallContext::new(self, request, rc));
        let result = match in_app {
            Some(c) => c.scope(call).await,
            None => Err(internal("no Laravel context for this MCP request")),
        };
        explain_arguments(tool.as_ref(), result)
    }

    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder().enable_tools().build();
        // Standard Support (standardsupport.dev): level 1, feedback only.
        let mut support = serde_json::Map::new();
        support.insert("level".into(), json!(1));
        capabilities.extensions = Some([("dev.standardsupport/support".to_string(), support)].into_iter().collect());
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("visualci", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

/// rmcp answers arguments it can't read with serde's message alone ("missing field `build`"). Add the tool's real
/// fields and an example call, so an agent can fix its call without listing the tools again.
pub(crate) fn explain_arguments(
    tool: Option<&rmcp::model::Tool>,
    result: Result<rmcp::model::CallToolResponse, rmcp::ErrorData>,
) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
    let (Some(tool), Ok(rmcp::model::CallToolResponse::Complete(mut r))) = (tool, result.clone()) else {
        return result;
    };
    let Some(message) = r.content.first().and_then(|c| c.as_text()).map(|t| t.text.clone()) else {
        return result;
    };
    if r.is_error != Some(true) || !message.starts_with("failed to deserialize parameters:") {
        return result;
    }
    r.content[0] = Content::text(format!("{message}\n\n{}", arguments_help(tool)));
    Ok(rmcp::model::CallToolResponse::Complete(r))
}

/// Arguments the tool doesn't take are refused, never ignored: a misspelled or made-up argument (a `comment` on a tool
/// that has none) would otherwise do nothing without a word, and the caller would believe it had. The refusal names
/// them and lists what the tool takes.
pub(crate) fn unknown_arguments(
    tool: &rmcp::model::Tool,
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<rmcp::model::CallToolResponse> {
    let empty = serde_json::Map::new();
    let properties = tool.input_schema.get("properties").and_then(|p| p.as_object()).unwrap_or(&empty);
    let mut unknown: Vec<&str> =
        arguments?.keys().map(String::as_str).filter(|k| !properties.contains_key(*k)).collect();
    if unknown.is_empty() {
        return None;
    }
    unknown.sort_unstable();
    let list = unknown.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(", ");
    let message = format!("{} doesn't take {list}.\n\n{}", tool.name, arguments_help(tool));
    Some(rmcp::model::CallToolResponse::Complete(CallToolResult::error(vec![Content::text(message)])))
}

/// Numbers sent as strings (`"500"` for an integer argument) are read as numbers: an agent whose copy of the tool's
/// schema is older, or that quotes everything, would otherwise get "expected u32" and have to try again. Only for
/// arguments whose schema says integer or number (and not also string), and only strings that are numbers; anything
/// else is left for the usual error naming the argument.
pub(crate) fn coerce_numbers(
    tool: &rmcp::model::Tool,
    arguments: Option<&mut serde_json::Map<String, serde_json::Value>>,
) {
    let Some(arguments) = arguments else { return };
    let empty = serde_json::Map::new();
    let properties = tool.input_schema.get("properties").and_then(|p| p.as_object()).unwrap_or(&empty);
    for (name, value) in arguments.iter_mut() {
        let Some(schema) = properties.get(name) else { continue };
        if let Some(kind) = numeric(schema) {
            if let Some(n) = value.as_str().and_then(|s| parse_number(s, kind)) {
                *value = n;
            }
        } else if schema_types(schema).contains(&"array")
            && let Some(kind) = schema.get("items").and_then(numeric)
            && let Some(items) = value.as_array_mut()
        {
            for item in items {
                if let Some(n) = item.as_str().and_then(|s| parse_number(s, kind)) {
                    *item = n;
                }
            }
        }
    }
}

fn schema_types(schema: &serde_json::Value) -> Vec<&str> {
    match schema.get("type") {
        Some(serde_json::Value::String(t)) => vec![t.as_str()],
        Some(serde_json::Value::Array(ts)) => ts.iter().filter_map(serde_json::Value::as_str).collect(),
        _ => vec![],
    }
}

/// `integer` or `number`, when that's what the argument is (an argument that also takes a string reads it itself).
fn numeric(schema: &serde_json::Value) -> Option<&'static str> {
    let types = schema_types(schema);
    if types.contains(&"string") {
        return None;
    }
    if types.contains(&"integer") {
        Some("integer")
    } else if types.contains(&"number") {
        Some("number")
    } else {
        None
    }
}

fn parse_number(s: &str, kind: &str) -> Option<serde_json::Value> {
    let s = s.trim();
    if kind == "integer" {
        s.parse::<i64>().ok().map(serde_json::Value::from)
    } else {
        s.parse::<f64>().ok().filter(|f| f.is_finite()).map(serde_json::Value::from)
    }
}

/// "get_snapshot takes: build (required; integer or string): The build number…" and an example call with the
/// required fields.
fn arguments_help(tool: &rmcp::model::Tool) -> String {
    let schema = &tool.input_schema;
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let empty = serde_json::Map::new();
    let properties = schema.get("properties").and_then(|p| p.as_object()).unwrap_or(&empty);
    let mut lines = vec![format!("{} takes:", tool.name)];
    let mut example = serde_json::Map::new();
    let mut fields: Vec<(&String, &serde_json::Value)> = properties.iter().collect();
    // Required first, then by name (the JSON map keeps the schema's own order).
    fields.sort_by_key(|(name, _)| (!required.contains(&name.as_str()), name.as_str()));
    for (name, property) in fields {
        let kind = property_kind(property);
        let needed = required.contains(&name.as_str());
        let description = property
            .get("description")
            .and_then(|d| d.as_str())
            .map(|d| format!(": {}", d.split_whitespace().collect::<Vec<_>>().join(" ")))
            .unwrap_or_default();
        lines.push(format!("- {name} ({}{kind}){description}", if needed { "required; " } else { "" }));
        if needed {
            example.insert(name.clone(), example_value(name, &kind));
        }
    }
    if properties.is_empty() {
        lines.push("- no arguments".to_string());
    }
    lines.push(format!("Example: {}", serde_json::Value::Object(example)));
    lines.join("\n")
}

/// A property's JSON type in words: "string", "integer or string", "array", or "object" when the schema names a
/// definition.
fn property_kind(property: &serde_json::Value) -> String {
    let types: Vec<String> = match property.get("type") {
        Some(serde_json::Value::String(t)) => vec![t.clone()],
        Some(serde_json::Value::Array(ts)) => ts.iter().filter_map(|t| t.as_str()).map(str::to_string).collect(),
        _ => vec![],
    };
    let types: Vec<String> = types.into_iter().filter(|t| t != "null").collect();
    if types.is_empty() { "object".to_string() } else { types.join(" or ") }
}

fn example_value(name: &str, kind: &str) -> serde_json::Value {
    match kind.split(" or ").next().unwrap_or_default() {
        "integer" | "number" => json!(8),
        "boolean" => json!(true),
        "array" => json!([]),
        "string" => json!(format!("<{name}>")),
        _ => json!({}),
    }
}

type Service = StreamableHttpService<VisualCi, LocalSessionManager>;

/// The MCP endpoint as a service: stateless, so any web process can answer any request. It answers only for our own
/// hosts (DNS rebinding protection): the MCP host (`VISUALCI_MCP_URL`, where clients connect), the other configured
/// hosts, the app's address and localhost for development.
fn service() -> Service {
    static SERVICE: OnceLock<Service> = OnceLock::new();
    SERVICE
        .get_or_init(|| {
            StreamableHttpService::new(
                || Ok(VisualCi::new()),
                std::sync::Arc::new(LocalSessionManager::default()),
                StreamableHttpServerConfig::default()
                    .with_legacy_session_mode(false)
                    .with_json_response(true)
                    .with_allowed_hosts(allowed_hosts()),
            )
        })
        .clone()
}

/// The hosts the MCP endpoints answer for (DNS rebinding protection): the MCP host (`VISUALCI_MCP_URL`, where clients
/// connect), the other configured hosts, the app's address, `VISUALCI_MCP_HOSTS` and localhost for development.
fn allowed_hosts() -> Vec<String> {
    let mut hosts = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let config = laravel::config();
    let configured = config.section::<crate::config::HostUrls>();
    let urls = [&configured.mcp, &configured.api, &configured.app, &configured.site]
        .into_iter()
        .flatten()
        .cloned()
        .chain([app_url(), config.app.url.clone()]);
    for url in urls {
        if let Some(host) = url::Url::parse(&url).ok().and_then(|u| u.host_str().map(str::to_string)) {
            hosts.push(host);
        }
    }
    hosts.extend(config.section::<crate::config::Network>().mcp_hosts.iter().cloned());
    hosts.sort();
    hosts.dedup();
    hosts
}

/// `/mcp`, any method: who the request acts for goes into its extensions, with the Laravel context, and rmcp's
/// service answers it. A person's MCP client sends its OAuth access token (`vca_…`, for `<mcp url>/mcp` with the `mcp`
/// scope); the extractor finds personal and project tokens.
pub async fn handle(principal: Result<Principal, laravel::Error>, request: axum::extract::Request) -> Response {
    let principal = match principal {
        Ok(principal) => principal,
        Err(_) => match oauth_principal(bearer(&request).map(str::to_string)).await {
            Some(Ok(principal)) => principal,
            Some(Err(refusal)) => return refused(&refusal),
            None => {
                let sent = request.headers().contains_key(axum::http::header::AUTHORIZATION);
                return unauthorized(sent);
            }
        },
    };
    let mut request = request;
    request.extensions_mut().insert(principal);
    context::carry(&mut request);
    match service().oneshot(request).await {
        Ok(response) => response.into_response(),
        Err(never) => match never {},
    }
}

/// The bearer token of a request, if it sent one.
/// Each side's page count, `(base, head)` ([`crate::domain::pages::side_counts`]).
fn page_counts(pages: &[crate::domain::detail::PageDetail]) -> (usize, usize) {
    crate::domain::pages::side_counts(pages.iter().map(|p| (p.base_index, p.head_index)))
}

fn bearer(request: &axum::extract::Request) -> Option<&str> {
    oauth_provider::bearer(request.headers().get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()))
}

/// Whether a token is shaped like one of the OAuth server's access tokens (`vca_…`).
async fn is_access_token(token: &str) -> bool {
    match laravel::container::resolve::<oauth_provider_laravel::OAuth>().await {
        Ok(oauth) => oauth.provider().config().prefixes.kind(token) == oauth_provider::token::Kind::Access,
        Err(_) => false,
    }
}

/// The person an OAuth access token (a request's bearer token) acts for on `/mcp`: `None` when it isn't one, `Some(Err)` with
/// why a token was refused.
pub(crate) async fn oauth_principal(token: Option<String>) -> Option<Result<Principal, oauth_provider::Refusal>> {
    let token = token?;
    if !is_access_token(&token).await {
        return None;
    }
    match Principal::from_oauth(&token, &resource(), crate::auth::oauth::MCP_SCOPE).await {
        Ok(Ok((user, client_id))) => {
            Some(Ok(Principal::User { user: Box::new(user), via: crate::auth::Via::OAuth { client_id } }))
        }
        Ok(Err(refusal)) => Some(Err(refusal)),
        Err(e) => {
            tracing::error!(error = %e, "checking an MCP OAuth access token");
            Some(Err(oauth_provider::Refusal::Unavailable(e.to_string())))
        }
    }
}

/// An OAuth access token refused on `/mcp`: a 401 (or a 403 for a token without the `mcp` scope, a 503 when it
/// couldn't be checked) with the challenge, so the client can sign in again.
fn refused(refusal: &oauth_provider::Refusal) -> Response {
    use oauth_provider::Refusal;
    let challenge = oauth_provider::provider::challenge(&resource(), &[crate::auth::oauth::MCP_SCOPE.into()], refusal);
    let (status, message) = match refusal {
        Refusal::InsufficientScope { .. } => {
            (axum::http::StatusCode::FORBIDDEN, "This token doesn't have the mcp scope.".to_string())
        }
        Refusal::Unavailable(_) => {
            (axum::http::StatusCode::SERVICE_UNAVAILABLE, "The token couldn't be checked; try again.".to_string())
        }
        Refusal::Invalid(why) => (axum::http::StatusCode::UNAUTHORIZED, why.clone()),
        _ => (
            axum::http::StatusCode::UNAUTHORIZED,
            "The token is unknown, expired or revoked. Connect again.".to_string(),
        ),
    };
    (status, [(axum::http::header::WWW_AUTHENTICATE, challenge)], message).into_response()
}

/// No token (`sent` false), or one we don't know. The challenge names the protected resource's metadata (RFC 9728
/// section 5.1), which is how an MCP client finds the OAuth server to sign in with: the MCP spec requires it. As
/// today's server sent it: through oauth-provider's `challenge`, scope `mcp`, and `invalid_token` for a token we
/// don't know. (3 Dec 2026: app/ answered a bare `Bearer`, and clients couldn't find the sign-in.)
fn unauthorized(sent: bool) -> Response {
    use oauth_provider::Refusal;
    let refusal = if sent { Refusal::Invalid("The token is unknown or revoked.".into()) } else { Refusal::Missing };
    let message = if sent {
        "The token is unknown or revoked. Connect again, or send a live token.".to_string()
    } else {
        "Connect with OAuth (your MCP client opens VisualCI's sign-in), or send a personal (vcu_...) or project \
         (vci_...) token as Authorization: Bearer <token>."
            .to_string()
    };
    let challenge = oauth_provider::provider::challenge(&resource(), &["mcp".to_string()], &refusal);
    (axum::http::StatusCode::UNAUTHORIZED, [(axum::http::header::WWW_AUTHENTICATE, challenge)], message).into_response()
}

/// The MCP server as an OAuth protected resource, as its metadata names it: `<VISUALCI_MCP_URL>/mcp`, or on one host
/// (no host URLs) `<APP_URL>/mcp`.
fn resource() -> String {
    let config = laravel::config();
    let base = config
        .get::<crate::config::HostUrls>()
        .and_then(|h| h.mcp.clone())
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| config.app.url.clone());
    format!("{}/mcp", base.trim().trim_end_matches('/'))
}
