//! Snapshots: one named item in a build (a document, an image or a text), and how it compares with its baseline.

use std::collections::{HashMap, HashSet};

use laravel::db;
use serde::Deserialize;
use visualci_core::snapshot_text::{Format, IgnoreRules};

use crate::models::{Build, Snapshot};

pub const KINDS: &[&str] = &["document", "image", "text"];

/// The content types an image snapshot may have.
pub const IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp"];

/// The platform of the "visualci.yml" item a build gets when its settings hide more than its base build's. Clients
/// can't use it.
pub const CONFIG_PLATFORM: &str = "visualci";
pub const CONFIG_NAME: &str = "visualci.yml";

/// A snapshot as a client registers it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotParams {
    pub name: String,
    #[serde(default)]
    pub platform: String,
    /// `document`, `image` or `text`. A failure ([`Self::error`]) may leave it out: it's then a document.
    #[serde(default)]
    pub kind: String,
    /// Documents: the PDF fingerprint. Images: the pixel fingerprint. Text: the SHA-256 of the text. Optional
    /// (sc-8999): without it, the server uses the one it computed for the file, or computes it once the file arrives.
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// SHA-256 of the file's bytes. Not with [`Self::error`].
    #[serde(default)]
    pub sha256: String,
    #[serde(default, deserialize_with = "super::lenient::number")]
    pub size: i64,
    #[serde(default)]
    pub content_type: String,
    #[serde(default, deserialize_with = "super::lenient::optional")]
    pub threshold: Option<f64>,
    pub ignore_anti_aliasing: Option<bool>,
    /// Documents: the render engine (`pdfbox` or `mutool`), overriding the project's.
    pub engine: Option<String>,
    /// Text: `text`, `json` or `html`. Without it, the content type decides (`application/json`, `text/html`).
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub meta: serde_json::Value,
    /// Ignore rules set in the test, for this snapshot only: `{json_paths, text_patterns}`.
    #[serde(default)]
    pub ignore: Option<IgnoreRules>,
    /// The test crashed before it wrote the file (sc-9177): the snapshot is failed with this message, in place under
    /// its own name, so the build shows it as failed rather than removed. Sent with no file (`sha256`, `size` and
    /// `content_type` left out). Approving it keeps the previous baseline.
    #[serde(default)]
    pub error: Option<String>,
}

/// The longest failure message a client may send ([`SnapshotParams::error`]).
pub const MAX_ERROR_BYTES: usize = 16 * 1024;

/// Part of the error for a snapshot name sent twice to one build with different content (the API answers 409).
pub const ALREADY_UPLOADED: &str = "already uploaded to this build";

impl SnapshotParams {
    /// # Errors
    /// A message for the client when a field is invalid.
    pub fn validate(&self) -> std::result::Result<(), String> {
        let hex64 = crate::storage::blobs::valid_sha256;
        if self.name.trim().is_empty() || self.name.len() > 500 {
            return Err(format!("snapshot name must be 1 to 500 characters: {:?}", self.name));
        }
        if self.meta.to_string().len() > 16 * 1024 {
            return Err(format!("{}: meta must be under 16 KB", self.name));
        }
        if self.platform.len() > 200 {
            return Err(format!("{}: platform is too long", self.name));
        }
        if self.platform == CONFIG_PLATFORM {
            return Err(format!("{}: the platform {CONFIG_PLATFORM:?} is reserved", self.name));
        }
        if !KINDS.contains(&self.kind()) {
            return Err(format!("{}: kind must be one of {KINDS:?}", self.name));
        }
        if let Some(error) = &self.error {
            if error.trim().is_empty() || error.len() > MAX_ERROR_BYTES {
                return Err(format!("{}: error must be 1 to {MAX_ERROR_BYTES} bytes", self.name));
            }
            if !self.sha256.is_empty() || self.size != 0 || !self.content_type.is_empty() {
                return Err(format!(
                    "{}: a failure (error) has no file: leave out sha256, size and content_type",
                    self.name
                ));
            }
            return Ok(());
        }
        if self.content_type.is_empty() || self.content_type.len() > 255 {
            return Err(format!("{}: content_type must be 1 to 255 characters", self.name));
        }
        // Images are served back (the gallery, on the app's own origin): only image types, never one a browser would
        // run.
        if self.kind == "image" && !IMAGE_TYPES.contains(&self.content_type.as_str()) {
            return Err(format!("{}: an image's content_type must be one of {IMAGE_TYPES:?}", self.name));
        }
        if self.size <= 0 || u64::try_from(self.size).is_ok_and(|s| s > crate::storage::blobs::MAX_BLOB_BYTES) {
            return Err(format!(
                "{}: size must be between 1 and {} bytes",
                self.name,
                crate::storage::blobs::MAX_BLOB_BYTES
            ));
        }
        if !hex64(&self.sha256) || self.fingerprint.as_deref().is_some_and(|f| !hex64(f)) {
            return Err(format!("{}: sha256 and fingerprint must be lowercase hex SHA-256 digests", self.name));
        }
        if let Some(e) = &self.engine
            && !["pdfbox", "mutool"].contains(&e.as_str())
        {
            return Err(format!("{}: engine must be pdfbox or mutool", self.name));
        }
        if let Some(t) = self.threshold
            && !(0.0..=1.0).contains(&t)
        {
            return Err(format!("{}: threshold must be between 0 and 1", self.name));
        }
        if let Some(f) = &self.format
            && Format::parse(f).is_none()
        {
            return Err(format!("{}: format must be one of {:?}", self.name, Format::ALL));
        }
        if let Some(rules) = &self.ignore {
            super::build_settings::validate_own_rules(rules).map_err(|e| format!("{}: ignore: {e}", self.name))?;
        }
        Ok(())
    }

    /// The snapshot's kind: a failure sent without one is a document.
    #[must_use]
    pub fn kind(&self) -> &str {
        if self.kind.is_empty() && self.error.is_some() { "document" } else { &self.kind }
    }

    /// A text snapshot's format: the explicit one, else from the content type, else from the name's extension.
    pub fn text_format(&self) -> Option<Format> {
        (self.kind() == "text")
            .then(|| Format::detect(self.format.as_deref(), Some(&self.content_type), Some(&self.name)))
    }
}

/// What a client must do for a registered snapshot.
pub struct Registration {
    pub snapshot: Snapshot,
    /// Upload the file: its blob isn't stored yet and no render of it exists.
    pub needs_upload: bool,
}

/// A snapshot [`register_all`] recorded.
pub struct Registered {
    pub name: String,
    pub platform: String,
    /// Upload the file: its blob isn't stored yet and no render of it exists.
    pub needs_upload: bool,
}

/// The usable renders (done, queued or rendering) among these (source fingerprint, renderer) pairs of a project, in
/// one query, each noted as reused.
///
/// # Errors
/// On a database error.
pub async fn usable_renders(
    project_id: i64,
    wanted: &[(String, String)],
) -> laravel::Result<HashMap<(String, String), i64>> {
    let mut out = HashMap::new();
    for chunk in wanted.chunks(10_000) {
        let rows = db::query!(
            "SELECT r.id, r.source_fingerprint, r.renderer FROM renders r \
             JOIN (VALUES {...chunk(0, 1)}) AS w (fingerprint, renderer) \
               ON r.source_fingerprint = w.fingerprint AND r.renderer = w.renderer \
             WHERE r.project_id = {project_id} AND r.state <> 'failed'"
        )
        .select()
        .await?;
        for r in rows {
            out.insert((r.try_get("source_fingerprint")?, r.try_get("renderer")?), r.try_get::<i64>("id")?);
        }
    }
    // Reused: retention leaves their images and texts alone while this build is new.
    let ids: Vec<i64> = out.values().copied().collect();
    super::renders::mark_all_used(&ids).await?;
    Ok(out)
}

fn conflict(params: &SnapshotParams) -> String {
    let platform = if params.platform.is_empty() { String::new() } else { format!(" ({})", params.platform) };
    format!(
        "{}{platform} was {ALREADY_UPLOADED} with other content: snapshot names must be unique across a build's jobs \
         and shards",
        params.name
    )
}

/// One snapshot row as [`register_all`] writes it.
struct Row<'a> {
    pid: laravel::str::Uuid,
    build_id: i64,
    group_key: String,
    name: &'a str,
    platform: &'a str,
    kind: &'a str,
    format: Option<String>,
    fingerprint: String,
    sha256: Option<&'a str>,
    render_id: Option<i64>,
    engine: &'a Option<String>,
    threshold: Option<f64>,
    aa: Option<bool>,
    meta: serde_json::Value,
    ignore_rules: serde_json::Value,
    environment: String,
    state: &'static str,
    error: Option<&'a str>,
}

/// Record a snapshot in a build: [`register_all`] for one, with its row.
///
/// # Errors
/// `Ok(Err(message))` for a conflict; `Err` on a database error.
pub async fn register(
    build: &Build,
    settings: &super::build_settings::BuildSettings<'_>,
    renderer_version: &str,
    params: &SnapshotParams,
) -> laravel::Result<Result<Registration, String>> {
    let registered = match register_all(build, settings, renderer_version, std::slice::from_ref(params)).await? {
        Ok(r) => r,
        Err(message) => return Ok(Err(message)),
    };
    let needs_upload = registered.first().is_some_and(|r| r.needs_upload);
    let snapshot = Snapshot::query()
        .filter(
            Snapshot::build_id.eq(build.id)
                & Snapshot::name.eq(params.name.as_str())
                & Snapshot::platform.eq(params.platform.as_str()),
        )
        .first()
        .await?
        .ok_or_else(|| laravel::Error::msg("the registered snapshot wasn't saved"))?;
    Ok(Ok(Registration { snapshot, needs_upload }))
}

/// Record snapshots in a build (each replacing one with the same name and platform), and say for each, in the order
/// sent, whether its file must be uploaded. The same name twice with the same file is a retry and fine; other content
/// is a naming bug in the suite (two jobs or shards sending one name), refused with [`ALREADY_UPLOADED`] in the message.
///
/// A snapshot sent without a fingerprint (sc-8999) takes the one its blob has: an image's pixel fingerprint, a PDF's
/// (from the renderer that drew it), a text's SHA-256. A blob the server hasn't fingerprinted yet leaves it empty, and
/// processing fills it in once the file has arrived ([`super::processing`]).
///
/// The same few statements whatever the number of snapshots: the blobs' upsert and read, one query for the documents'
/// renders (and one noting those reused), and the snapshots' upsert.
///
/// # Errors
/// `Ok(Err(message))` for a conflict; `Err` on a database error.
pub async fn register_all(
    build: &Build,
    settings: &super::build_settings::BuildSettings<'_>,
    renderer_version: &str,
    params: &[SnapshotParams],
) -> laravel::Result<Result<Vec<Registered>, String>> {
    // A name sent twice in one request: once with the same file is a retry (the last one is written), with another
    // file a conflict.
    let mut last: HashMap<(&str, &str), usize> = HashMap::new();
    for (i, p) in params.iter().enumerate() {
        if let Some(&j) = last.get(&(p.name.as_str(), p.platform.as_str()))
            && params[j].sha256 != p.sha256
        {
            return Ok(Err(conflict(p)));
        }
        last.insert((p.name.as_str(), p.platform.as_str()), i);
    }

    let files: Vec<super::blobs::NewBlob> = params
        .iter()
        .filter(|p| p.error.is_none())
        .map(|p| super::blobs::NewBlob { sha256: p.sha256.clone(), size: p.size, content_type: p.content_type.clone() })
        .collect();
    let blobs = super::blobs::register_many(&files).await?;
    let fingerprints: Vec<String> = params
        .iter()
        .map(|p| {
            p.fingerprint
                .clone()
                .or_else(|| {
                    p.error
                        .is_none()
                        .then(|| super::blobs::known_fingerprint(p.kind(), blobs.get(&p.sha256), &p.sha256))?
                })
                .unwrap_or_default()
        })
        .collect();
    let renderer_keys: Vec<String> =
        params.iter().map(|p| settings.renderer_key(p.engine.as_deref(), renderer_version)).collect();
    let mut wanted: Vec<(String, String)> = params
        .iter()
        .zip(&fingerprints)
        .zip(&renderer_keys)
        .filter(|((p, fp), _)| p.kind() == "document" && p.error.is_none() && !fp.is_empty())
        .map(|((_, fp), key)| (fp.clone(), key.clone()))
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    let renders = usable_renders(build.project_id, &wanted).await?;
    let render_of = |i: usize| -> Option<i64> {
        (params[i].kind() == "document" && params[i].error.is_none() && !fingerprints[i].is_empty())
            .then(|| renders.get(&(fingerprints[i].clone(), renderer_keys[i].clone())).copied())
            .flatten()
    };

    let grouping = super::groups::grouping(build.group_depth);
    let mut order: Vec<usize> = last.values().copied().collect();
    order.sort_unstable();
    let rows: Vec<Row<'_>> = order
        .iter()
        .map(|&i| {
            let p = &params[i];
            Row {
                pid: laravel::str::uuid7(),
                build_id: build.id,
                group_key: grouping.key(&p.name),
                name: &p.name,
                platform: &p.platform,
                kind: p.kind(),
                format: p.text_format().map(|f| f.as_str().to_string()),
                fingerprint: fingerprints[i].clone(),
                sha256: p.error.is_none().then_some(p.sha256.as_str()),
                render_id: render_of(i),
                engine: &p.engine,
                threshold: p.threshold,
                aa: p.ignore_anti_aliasing,
                meta: if p.meta.is_null() { serde_json::json!({}) } else { p.meta.clone() },
                ignore_rules: serde_json::to_value(p.ignore.clone().unwrap_or_default()).unwrap_or_default(),
                environment: super::environments::for_kind(p.kind(), &build.environment),
                state: if p.error.is_some() { "failed" } else { "pending" },
                error: p.error.as_deref(),
            }
        })
        .collect();
    // One statement a chunk, so two shards racing with different files can't both win: the update applies only over a
    // row carried forward or holding the same file (a retried job), and a row not returned means another file already
    // has the name.
    let mut saved: HashSet<(String, String)> = HashSet::with_capacity(rows.len());
    for chunk in rows.chunks(2_000) {
        let returned = db::query!(
            "INSERT INTO snapshots (pid, build_id, group_key, name, platform, kind, format, source_fingerprint, \
               source_blob, render_id, engine, threshold, ignore_anti_aliasing, meta, ignore_rules, environment, state, \
               error) \
             VALUES {...chunk(pid, build_id, group_key, name, platform, kind, format, fingerprint, sha256, render_id, \
               engine, threshold, aa, meta, ignore_rules, environment, state, error)} \
             ON CONFLICT (build_id, name, platform) DO UPDATE SET kind = EXCLUDED.kind, format = EXCLUDED.format, \
               source_fingerprint = EXCLUDED.source_fingerprint, source_blob = EXCLUDED.source_blob, \
               render_id = EXCLUDED.render_id, engine = EXCLUDED.engine, threshold = EXCLUDED.threshold, \
               ignore_anti_aliasing = EXCLUDED.ignore_anti_aliasing, meta = EXCLUDED.meta, \
               ignore_rules = EXCLUDED.ignore_rules, environment = EXCLUDED.environment, state = EXCLUDED.state, \
               matched_environment = NULL, baseline_id = NULL, group_key = EXCLUDED.group_key, carried_forward = false, \
               base_snapshot_id = NULL, review = NULL, error = EXCLUDED.error, updated_at = now() \
             WHERE snapshots.carried_forward OR snapshots.source_blob IS NOT DISTINCT FROM EXCLUDED.source_blob \
             RETURNING name, platform"
        )
        .select()
        .await?;
        for r in returned {
            saved.insert((r.try_get("name")?, r.try_get("platform")?));
        }
    }
    if let Some(&i) = order.iter().find(|&&i| !saved.contains(&(params[i].name.clone(), params[i].platform.clone()))) {
        return Ok(Err(conflict(&params[i])));
    }
    Ok(Ok(params
        .iter()
        .map(|p| {
            let i = last[&(p.name.as_str(), p.platform.as_str())];
            let uploaded = blobs.get(&params[i].sha256).is_some_and(super::blobs::is_uploaded);
            Registered {
                name: p.name.clone(),
                platform: p.platform.clone(),
                needs_upload: params[i].error.is_none() && render_of(i).is_none() && !uploaded,
            }
        })
        .collect()))
}

/// Every snapshot of a build, its own and those it reads from earlier builds (`effective_snapshots`), by name and
/// platform. A row read from another build is `sourced`: unchanged, compared with itself, never reviewed, and its
/// id and pid are the holder's.
///
/// # Errors
/// On a database error.
pub async fn of_build(build_id: i64) -> laravel::Result<Vec<Snapshot>> {
    db::query!("SELECT * FROM effective_snapshots WHERE build_id = {build_id} ORDER BY name, platform")
        .select_as()
        .await
}

/// A build's snapshot by pid: one of its own, or one it reads from another build.
///
/// # Errors
/// On a database error.
pub async fn in_build(build_id: i64, pid: laravel::str::Uuid) -> laravel::Result<Option<Snapshot>> {
    db::query!("SELECT * FROM effective_snapshots WHERE build_id = {build_id} AND pid = {pid}").select_one_as().await
}

/// A text snapshot's format (`None` for documents and images). Plain text when none was stored.
#[must_use]
pub fn text_format(snapshot: &Snapshot) -> Option<Format> {
    (snapshot.kind == "text").then(|| snapshot.format.as_deref().and_then(Format::parse).unwrap_or(Format::Text))
}

/// Whether this is the build's "visualci.yml" item.
#[must_use]
pub fn is_config_item(snapshot: &Snapshot) -> bool {
    snapshot.platform == CONFIG_PLATFORM
}

/// Whether a snapshot's state needs a person to look at it.
#[must_use]
pub fn is_change(snapshot: &Snapshot) -> bool {
    matches!(snapshot.state.as_str(), "changed" | "added" | "removed")
}

/// Ignore rules set in the test for this snapshot.
#[must_use]
pub fn own_ignore_rules(snapshot: &Snapshot) -> IgnoreRules {
    serde_json::from_value(snapshot.ignore_rules.clone()).unwrap_or_default()
}

/// The build's snapshots that `review`'s `only` picks: its `added` or `changed` ones, or the `matching` changes (made
/// only of changes a merged pull request approved). The visualci.yml item is never picked.
///
/// # Errors
/// `Ok(Err(message))` for another `only`, or when nothing is picked; `Err` on a database error.
pub async fn picked_by(build_id: i64, only: &str) -> laravel::Result<Result<Vec<i64>, String>> {
    if !matches!(only, "added" | "changed" | "matching") {
        return Ok(Err(format!("only must be added, changed or matching, not {only:?}")));
    }
    let ids: Vec<i64> = of_build(build_id)
        .await?
        .into_iter()
        .filter(|s| !is_config_item(s) && !s.sourced)
        .filter(
            |s| if only == "matching" { s.state == "changed" && s.matches_build_id.is_some() } else { s.state == only },
        )
        .map(|s| s.id)
        .collect();
    if ids.is_empty() {
        return Ok(Err(if only == "matching" {
            "this build has no changes that match another pull request's approved change".to_string()
        } else {
            format!("this build has no {only} snapshots")
        }));
    }
    Ok(Ok(ids))
}

/// A build's snapshots with this name (one per platform), its own and those it reads from earlier builds.
///
/// # Errors
/// On a database error.
pub async fn named_in_build(build_id: i64, name: &str) -> laravel::Result<Vec<Snapshot>> {
    db::query!("SELECT * FROM effective_snapshots WHERE build_id = {build_id} AND name = {name} ORDER BY platform")
        .select_as()
        .await
}
