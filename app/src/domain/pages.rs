//! A snapshot's pages as compared with its baseline (docs/design-storage.md).
//!
//! Rows are stored only for a comparison that found something: an added snapshot, a change, a page within the
//! threshold or accepted as a variant, pages that moved. An unchanged snapshot (every page the same as its base, in
//! order) stores none, and neither do the snapshots a build reads from another build: their pages are read from the
//! snapshot itself ([`of_many`]). Page text is stored once in `texts`, by hash.

use std::collections::HashMap;

use laravel::db;

use super::build_settings::BuildSettings;
use super::renders::RenderPage;
use crate::models::{Build, Project, Render, Snapshot, SnapshotPage};
use crate::storage::{BlobStore, texts};

/// One page of a snapshot's comparison, with its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub position: i32,
    pub op: String,
    pub state: String,
    pub head_index: Option<i32>,
    pub base_index: Option<i32>,
    pub head_image: Option<String>,
    pub base_image: Option<String>,
    pub head_text: Option<String>,
    pub base_text: Option<String>,
    pub diff_id: Option<i64>,
}

/// How many pages each side has, `(base, head)`, from the pages' indexes. A comparison's rows are aligned positions: a
/// reflowed document with pages inserted and removed has more rows than either side has pages (34 base pages and 32
/// head pages aligned over 35 rows), so a page count is never the row count (sc-9184).
pub fn side_counts(indexes: impl IntoIterator<Item = (Option<i32>, Option<i32>)>) -> (usize, usize) {
    let (mut base, mut head) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
    for (b, h) in indexes {
        base.extend(b);
        head.extend(h);
    }
    (base.len(), head.len())
}

/// The page count to show for a snapshot: its head's, or its base's when it has no head (a removed snapshot).
pub const fn shown_count((base, head): (usize, usize)) -> usize {
    if head == 0 { base } else { head }
}

struct Row {
    snapshot_id: i64,
    position: i32,
    op: String,
    state: String,
    head_index: Option<i32>,
    base_index: Option<i32>,
    head_image: Option<String>,
    base_image: Option<String>,
    head_text_sha: Option<String>,
    base_text_sha: Option<String>,
    diff_id: Option<i64>,
}

/// Store a snapshot's page rows (replacing any it had), their texts first.
///
/// # Errors
/// On a database error.
pub async fn store(snapshot_id: i64, pages: Vec<Page>) -> laravel::Result<()> {
    db::query!("DELETE FROM snapshot_pages WHERE snapshot_id = {snapshot_id}").delete().await?;
    if pages.is_empty() {
        return Ok(());
    }
    let bodies: Vec<&str> =
        pages.iter().flat_map(|p| [p.head_text.as_deref(), p.base_text.as_deref()]).flatten().collect();
    texts::store(&bodies).await?;
    let rows: Vec<Row> = pages
        .into_iter()
        .map(|p| Row {
            snapshot_id,
            position: p.position,
            op: p.op,
            state: p.state,
            head_index: p.head_index,
            base_index: p.base_index,
            head_image: p.head_image,
            base_image: p.base_image,
            head_text_sha: p.head_text.as_deref().map(texts::sha),
            base_text_sha: p.base_text.as_deref().map(texts::sha),
            diff_id: p.diff_id,
        })
        .collect();
    for chunk in rows.chunks(5000) {
        db::query!(
            "INSERT INTO snapshot_pages (snapshot_id, position, op, state, head_index, base_index, head_image, \
               base_image, head_text_sha, base_text_sha, diff_id) \
             VALUES {...chunk(snapshot_id, position, op, state, head_index, base_index, head_image, base_image, \
               head_text_sha, base_text_sha, diff_id)}"
        )
        .insert()
        .await?;
    }
    Ok(())
}

/// Whether a comparison's pages say nothing beyond "the same as the base": every page unchanged, in order, with the
/// same image and text. Those aren't stored.
#[must_use]
pub fn plain_unchanged(pages: &[Page]) -> bool {
    pages.iter().enumerate().all(|(i, p)| {
        let i = i32::try_from(i).ok();
        p.op == "unchanged"
            && p.state == "unchanged"
            && p.head_index == i
            && p.base_index == i
            && p.head_image == p.base_image
            && p.head_text == p.base_text
            && p.diff_id.is_none()
    })
}

fn from_row(m: SnapshotPage, texts: &HashMap<String, String>) -> Page {
    let text = |sha: Option<String>| sha.map(|s| texts.get(&s).cloned().unwrap_or_default());
    Page {
        position: m.position,
        op: m.op,
        state: m.state,
        head_index: m.head_index,
        base_index: m.base_index,
        head_image: m.head_image,
        base_image: m.base_image,
        head_text: text(m.head_text_sha),
        base_text: text(m.base_text_sha),
        diff_id: m.diff_id,
    }
}

/// Each snapshot's pages, by snapshot id, in order: its stored rows, or for an unchanged snapshot (one of its own
/// build's, or one read from another build) its pages as themselves. With `store`, every page's text too (text
/// snapshots' normalized as they were compared); without it, only stored rows' text.
///
/// # Errors
/// On a database error, or when a text snapshot's file is missing.
pub async fn of_many(store: Option<&BlobStore>, list: &[&Snapshot]) -> laravel::Result<HashMap<i64, Vec<Page>>> {
    read(store, list, true).await
}

/// Each snapshot's pages ([`of_many`]) without any text: their positions, states and images, for a list (a build's
/// page counts and thumbnails) that mustn't hold every page's text of a large build in memory. Texts read as `None`.
///
/// # Errors
/// On a database error.
pub async fn of_many_without_text(list: &[&Snapshot]) -> laravel::Result<HashMap<i64, Vec<Page>>> {
    read(None, list, false).await
}

async fn read(
    store: Option<&BlobStore>,
    list: &[&Snapshot],
    stored_text: bool,
) -> laravel::Result<HashMap<i64, Vec<Page>>> {
    let own: Vec<i64> = list.iter().filter(|s| !s.sourced).map(|s| s.id).collect();
    let mut rows: Vec<SnapshotPage> = Vec::new();
    for chunk in own.chunks(10_000) {
        let chunk = chunk.to_vec();
        let found: Vec<SnapshotPage> =
            db::query!("SELECT * FROM snapshot_pages WHERE snapshot_id IN ({...chunk}) ORDER BY snapshot_id, position")
                .select_as()
                .await?;
        rows.extend(found);
    }
    let stored_texts = if stored_text {
        let shas: Vec<String> =
            rows.iter().flat_map(|r| [r.head_text_sha.clone(), r.base_text_sha.clone()]).flatten().collect();
        texts::load(&shas).await?
    } else {
        HashMap::new()
    };
    let mut out: HashMap<i64, Vec<Page>> = HashMap::new();
    for mut r in rows {
        if !stored_text {
            (r.head_text_sha, r.base_text_sha) = (None, None);
        }
        out.entry(r.snapshot_id).or_default().push(from_row(r, &stored_texts));
    }

    // The rest are unchanged (or have no pages: pending, failed, removed).
    let plain: Vec<&Snapshot> =
        list.iter().copied().filter(|s| s.state == "unchanged" && !out.contains_key(&s.id)).collect();
    let render_ids: Vec<i64> = plain.iter().filter_map(|s| s.render_id).collect();
    let mut renders_by_id: HashMap<i64, Vec<RenderPage>> = HashMap::new();
    for chunk in render_ids.chunks(10_000) {
        for r in Render::query().filter(Render::id.is_in(chunk.to_vec())).get().await? {
            renders_by_id.insert(r.id, super::renders::pages(&r));
        }
    }
    let with_text = store.is_some();
    let render_texts = if with_text {
        let shas: Vec<String> = renders_by_id.values().flatten().map(|p| p.text_sha.clone()).collect();
        texts::load(&shas).await?
    } else {
        HashMap::new()
    };
    let mut settings_of: HashMap<i64, (Build, Project)> = HashMap::new();
    for s in plain {
        let pages: Vec<(Option<String>, Option<String>)> = match s.kind.as_str() {
            "document" => s
                .render_id
                .and_then(|id| renders_by_id.get(&id))
                .map(|pages| {
                    pages
                        .iter()
                        .map(|p| {
                            let image = (!p.image.is_empty()).then(|| p.image.clone());
                            let text = with_text.then(|| render_texts.get(&p.text_sha).cloned().unwrap_or_default());
                            (image, text)
                        })
                        .collect()
                })
                .unwrap_or_default(),
            "image" => vec![(s.source_blob.clone(), with_text.then(String::new))],
            _ => {
                let text = match store {
                    Some(store) => Some(normalized_text(store, s, &mut settings_of).await?),
                    None => None,
                };
                vec![(None, text)]
            }
        };
        let synthesized = pages
            .into_iter()
            .enumerate()
            .map(|(i, (image, text))| {
                let i = i32::try_from(i).unwrap_or(i32::MAX);
                Page {
                    position: i,
                    op: "unchanged".into(),
                    state: "unchanged".into(),
                    head_index: Some(i),
                    base_index: Some(i),
                    head_image: image.clone(),
                    base_image: image,
                    head_text: text.clone(),
                    base_text: text,
                    diff_id: None,
                }
            })
            .collect();
        out.insert(s.id, synthesized);
    }
    Ok(out)
}

/// One snapshot's pages, with their text ([`of_many`]).
///
/// # Errors
/// On a database error, or when a text snapshot's file is missing.
pub async fn of(store: &BlobStore, snapshot: &Snapshot) -> laravel::Result<Vec<Page>> {
    Ok(of_many(Some(store), &[snapshot]).await?.remove(&snapshot.id).unwrap_or_default())
}

/// A text snapshot's text as it was compared: normalized in its format with its build's ignore rules.
async fn normalized_text(
    store: &BlobStore,
    snapshot: &Snapshot,
    settings_of: &mut HashMap<i64, (Build, Project)>,
) -> laravel::Result<String> {
    let sha = snapshot.source_blob.clone().ok_or_else(|| laravel::Error::msg("a text snapshot without a file"))?;
    let raw = String::from_utf8_lossy(&store.get(&sha).await?).into_owned();
    let Some(format) = super::snapshots::text_format(snapshot) else { return Ok(raw) };
    if let std::collections::hash_map::Entry::Vacant(slot) = settings_of.entry(snapshot.build_id) {
        let build = Build::find_or_fail(snapshot.build_id).await?;
        let project = Project::find_or_fail(build.project_id).await?;
        slot.insert((build, project));
    }
    let (build, project) = &settings_of[&snapshot.build_id];
    // Shown, not compared again: a file that no longer validates is in the build's warnings.
    let rules = BuildSettings::shown(project, build).compiled_rules(snapshot);
    Ok(visualci_core::snapshot_text::normalize(format, &raw, &rules).text)
}
