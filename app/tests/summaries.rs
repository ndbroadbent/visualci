//! The build summary's line for each changed snapshot (`domain::summary`), as the check and the build page show it.

use app::domain::{pages, summary};
use app::models::Build;
use app::testing::fixtures;
use laravel::db;
use laravel::testing::prelude::*;

/// A completed build with one changed document whose comparison has these rows, `(op, base_index, head_index)`.
async fn build_with_pages(rows: &[(&str, Option<i32>, Option<i32>)]) -> laravel::Result<Build> {
    let org = fixtures::organization(&format!("org-{}", &laravel::str::uuid7().simple().to_string()[24..])).await?;
    let project = fixtures::project(&org, "web").await?;
    let id = project.id;
    let build_id: Option<i64> = db::query!(
        "INSERT INTO builds (pid, project_id, number, commit_sha, branch, state) \
         VALUES (gen_random_uuid(), {id}, 1, repeat('a', 40), 'main', 'completed') RETURNING id"
    )
    .scalar()
    .await?;
    let build_id = build_id.expect("a build");
    let snapshot: Option<i64> = db::query!(
        "INSERT INTO snapshots (pid, build_id, name, kind, state, source_fingerprint) \
         VALUES (gen_random_uuid(), {build_id}, 'samples/book', 'document', 'changed', 'f') RETURNING id"
    )
    .scalar()
    .await?;
    let snapshot = snapshot.expect("a snapshot");
    for (position, &(op, base, head)) in (0i32..).zip(rows) {
        let state = if op == "unchanged" { "unchanged" } else { "changed" };
        db::query!(
            "INSERT INTO snapshot_pages (snapshot_id, position, op, state, base_index, head_index) \
             VALUES ({snapshot}, {position}, {op}, {state}, {base}, {head})"
        )
        .insert()
        .await?;
    }
    Ok(Build::find(build_id).await?.expect("the build"))
}

/// A reflowed book (5 pages becoming 4) aligns over 6 positions, one "inserted" and two "removed": the summary leads
/// with the real page counts, not "1 page added, 2 pages removed" (sc-9184).
#[laravel::test]
async fn a_reflowed_document_leads_with_both_page_counts(_app: Application) -> laravel::Result<()> {
    let build = build_with_pages(&[
        ("unchanged", Some(0), Some(0)),
        ("removed", Some(1), None),
        ("removed", Some(2), None),
        ("inserted", None, Some(1)),
        ("changed", Some(3), Some(2)),
        ("unchanged", Some(4), Some(3)),
    ])
    .await?;
    let line = summary::summary_line(&build).await?.expect("a summary");
    assert!(line.contains("samples/book: 5 → 4 pages (1 fewer), page 3 changed"), "{line}");
    assert!(!line.contains("added") && !line.contains("removed"), "{line}");
    Ok(())
}

/// With as many pages on each side, a page taken out and another put in are still told as such.
#[laravel::test]
async fn the_same_page_count_still_says_what_was_added_and_removed(_app: Application) -> laravel::Result<()> {
    let build =
        build_with_pages(&[("unchanged", Some(0), Some(0)), ("removed", Some(1), None), ("inserted", None, Some(1))])
            .await?;
    let line = summary::summary_line(&build).await?.expect("a summary");
    assert!(line.contains("samples/book: 1 page added, 1 page removed"), "{line}");
    Ok(())
}

#[test]
fn page_counts_come_from_each_sides_indexes() {
    let rows = [(Some(0), Some(0)), (Some(1), None), (Some(2), None), (None, Some(1)), (Some(3), Some(2))];
    assert_eq!(pages::side_counts(rows), (4, 3));
    assert_eq!(pages::shown_count((4, 3)), 3);
    assert_eq!(pages::shown_count((4, 0)), 4, "a removed snapshot shows its base's pages");
}
