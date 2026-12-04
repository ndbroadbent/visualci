//! Processing builds end to end through the CI API, against the blob store (RustFS in CI): baselines, comparisons,
//! page rows only for changes, and unchanged groups read from the build that holds them (docs/design-storage.md).

use app::models::{Build, Snapshot, SnapshotPage};
use app::testing::fixtures;
use laravel::db;
use laravel::testing::prelude::*;
use serde_json::{Value, json};

async fn project_token() -> laravel::Result<String> {
    let org = fixtures::organization(&format!("org-{}", &laravel::str::uuid7().simple().to_string()[24..])).await?;
    let project = fixtures::project(&org, "web").await?;
    let token = format!("vci_{}", laravel::str::uuid7().simple());
    let (hash, project_id) = (app::models::token_hash(&token), project.id);
    db::query!(
        "INSERT INTO project_tokens (project_id, name, token_hash, token_prefix, created_at, updated_at) \
         VALUES ({project_id}, 'CI', {hash}, 'vci_ab', now(), now())"
    )
    .insert()
    .await?;
    Ok(token)
}

fn png(rgb: [u8; 3]) -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(16, 16, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
    let mut bytes = Vec::new();
    image.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).expect("a PNG encodes");
    bytes
}

/// Send one build of these screenshots on commit `commit` (its parent `parent`), uploading new files, and finalize it.
async fn run(app: &Application, token: &str, commit: &str, parent: &str, shots: &[(&str, [u8; 3])]) -> Value {
    let id = send(app, token, commit, parent, shots).await;
    finalize(app, token, &id).await
}

async fn finalize(app: &Application, token: &str, id: &str) -> Value {
    let done =
        app.post(format!("/api/v1/builds/{id}/finalize")).header("authorization", format!("Bearer {token}")).await;
    done.assert_ok();
    done.json().clone()
}

/// Create a build and send these screenshots (uploading new files), without finalizing it. Returns its id.
async fn send(app: &Application, token: &str, commit: &str, parent: &str, shots: &[(&str, [u8; 3])]) -> String {
    let auth = format!("Bearer {token}");
    let build = app
        .post("/api/v1/builds")
        .header("authorization", &auth)
        .json(json!({ "commit": commit, "branch": "main", "parent_commits": [parent] }))
        .await;
    build.assert_ok();
    let id = build.json()["id"].as_str().unwrap().to_string();
    let mut files = Vec::new();
    let mut snapshots = Vec::new();
    for (name, rgb) in shots {
        let bytes = png(*rgb);
        let sha = visualci_core::sha256_hex(&bytes);
        let image = image::load_from_memory(&bytes).unwrap().to_rgba8();
        snapshots.push(json!({
            "name": name, "kind": "image", "fingerprint": visualci_core::image_hash::fingerprint_rgba(&image),
            "sha256": sha, "size": bytes.len(), "content_type": "image/png"
        }));
        files.push(bytes);
    }
    let registered = app
        .post(format!("/api/v1/builds/{id}/snapshots"))
        .header("authorization", &auth)
        .json(json!({ "snapshots": snapshots }))
        .await;
    registered.assert_ok();
    let client = reqwest::Client::new();
    for (answer, bytes) in registered.json()["snapshots"].as_array().unwrap().iter().zip(files) {
        if let Some(url) = answer["upload_url"].as_str() {
            let put = client.put(url).header("content-type", "image/png").body(bytes).send().await.expect("an upload");
            assert!(put.status().is_success(), "uploading: {}", put.status());
        }
    }
    id
}

async fn states(number: i32) -> laravel::Result<Vec<(String, String, bool)>> {
    let build = Build::query().filter(Build::number.eq(number)).first().await?.expect("the build");
    let all = app::domain::snapshots::of_build(build.id).await?;
    for s in &all {
        if let Some(e) = &s.error {
            eprintln!("{}: {e}", s.name);
        }
    }
    Ok(all.into_iter().map(|s| (s.name, s.state, s.sourced)).collect())
}

#[laravel::test]
async fn builds_compare_with_their_baselines_and_read_unchanged_groups_from_the_build_that_holds_them(
    app: Application,
) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    let (red, green) = ([255, 0, 0], [0, 200, 0]);

    // #1: the first build adds both screenshots and is approved on its own.
    let first = run(&app, &token, "c1", "c0", &[("home/hero/desktop.png", red), ("about/team/desktop.png", red)]).await;
    let errors: Vec<(String, Option<String>)> =
        Snapshot::query().get().await?.into_iter().map(|s| (s.name, s.error)).collect();
    assert_eq!(
        (first["state"].as_str(), first["review_state"].as_str()),
        (Some("completed"), Some("auto_approved")),
        "{first} {errors:?}"
    );
    assert_eq!(
        states(1).await?,
        vec![
            ("about/team/desktop.png".into(), "added".into(), false),
            ("home/hero/desktop.png".into(), "added".into(), false)
        ]
    );

    // #2: nothing changed. Its groups are read from #1: it holds no snapshot rows of its own, and no page rows.
    let second =
        run(&app, &token, "c2", "c1", &[("home/hero/desktop.png", red), ("about/team/desktop.png", red)]).await;
    assert_eq!(second["conclusion"], "unchanged");
    assert_eq!(second["stats"]["unchanged"], 2);
    assert_eq!(
        states(2).await?,
        vec![
            ("about/team/desktop.png".into(), "unchanged".into(), true),
            ("home/hero/desktop.png".into(), "unchanged".into(), true)
        ]
    );
    let two = Build::query().filter(Build::number.eq(2)).first().await?.unwrap();
    assert_eq!(Snapshot::query().filter(Snapshot::build_id.eq(two.id)).count().await?, 0, "no rows of its own");

    // #3: the hero changed. Its group holds its own row (changed, with page rows and a diff); the other group is read
    // from #1, which still holds it.
    let third =
        run(&app, &token, "c3", "c2", &[("home/hero/desktop.png", green), ("about/team/desktop.png", red)]).await;
    assert_eq!(third["conclusion"], "changes");
    assert_eq!(third["review_state"], "pending");
    assert_eq!(
        states(3).await?,
        vec![
            ("about/team/desktop.png".into(), "unchanged".into(), true),
            ("home/hero/desktop.png".into(), "changed".into(), false)
        ]
    );
    let hero = Snapshot::query()
        .filter(Snapshot::name.eq("home/hero/desktop.png") & Snapshot::state.eq("changed"))
        .first()
        .await?
        .unwrap();
    let pages = SnapshotPage::query().filter(SnapshotPage::snapshot_id.eq(hero.id)).get().await?;
    assert_eq!(pages.len(), 1);
    assert_eq!((pages[0].state.as_str(), pages[0].diff_id.is_some()), ("changed", true));
    Ok(())
}

async fn charges(number: i32) -> laravel::Result<Vec<i64>> {
    let build = Build::query().filter(Build::number.eq(number)).first().await?.expect("the build");
    let id = build.id;
    let rows = db::query!("SELECT amount FROM credit_transactions WHERE build_id = {id} ORDER BY id").select().await?;
    Ok(rows.iter().map(|r| r.try_get::<i64>("amount").unwrap()).collect())
}

#[laravel::test]
async fn finalizing_twice_processes_and_charges_once(app: Application) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    let id = send(&app, &token, "c1", "c0", &[("home/hero/desktop.png", [255, 0, 0])]).await;
    let first = finalize(&app, &token, &id).await;
    let again = finalize(&app, &token, &id).await;
    assert_eq!((first["state"].as_str(), again["state"].as_str()), (Some("completed"), Some("completed")));
    assert_eq!(charges(1).await?, vec![-1], "one snapshot check, charged once");
    Ok(())
}

#[laravel::test]
async fn shards_finalizing_at_once_process_the_build_once(app: Application) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    let id = send(&app, &token, "c1", "c0", &[("home/hero/desktop.png", [255, 0, 0])]).await;
    let (a, b) = tokio::join!(finalize(&app, &token, &id), finalize(&app, &token, &id));
    assert_eq!((a["state"].as_str(), b["state"].as_str()), (Some("completed"), Some("completed")));
    assert_eq!(charges(1).await?, vec![-1]);
    assert_eq!(states(1).await?, vec![("home/hero/desktop.png".into(), "added".into(), false)]);
    Ok(())
}

#[laravel::test]
async fn an_organization_out_of_credits_gets_a_failed_build_that_says_why(app: Application) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    let org: i64 = db::query!("SELECT organization_id FROM projects LIMIT 1").scalar().await?.unwrap();
    db::query!(
        "INSERT INTO credit_transactions (organization_id, amount, balance_after, kind) VALUES ({org}, -25000, 0, 'build')"
    )
    .insert()
    .await?;
    let id = send(&app, &token, "c1", "c0", &[("home/hero/desktop.png", [255, 0, 0])]).await;
    let done = finalize(&app, &token, &id).await;
    assert_eq!(done["state"], "failed");
    let error = done["error"].as_str().unwrap();
    assert!(error.contains("has used this month's 25,000 credits on the Free plan"), "{error}");
    Ok(())
}

/// What a build was charged for: its charges' references, in order.
async fn charged_for(token_org: i64, number: i32) -> laravel::Result<Vec<String>> {
    let rows = db::query!(
        "SELECT t.reference FROM credit_transactions t JOIN builds b ON b.id = t.build_id \
         JOIN projects p ON p.id = b.project_id WHERE p.organization_id = {token_org} AND b.number = {number} ORDER BY t.id"
    )
    .select()
    .await?;
    Ok(rows.iter().map(|r| r.try_get::<Option<String>>("reference").unwrap().unwrap_or_default()).collect())
}

#[laravel::test]
async fn a_build_pays_for_the_image_diffs_it_makes_and_another_project_reusing_one_does_not(
    app: Application,
) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let mut orgs = Vec::new();
    for _ in 0..2 {
        let token = project_token().await?;
        run(&app, &token, "c1", "c0", &[("home/desktop.png", [255, 0, 0])]).await;
        run(&app, &token, "c2", "c1", &[("home/desktop.png", [0, 0, 255])]).await;
        let org: i64 = db::query!(
            "SELECT p.organization_id FROM project_tokens t JOIN projects p ON p.id = t.project_id \
             ORDER BY t.id DESC LIMIT 1"
        )
        .scalar()
        .await?
        .unwrap();
        orgs.push(org);
    }
    let first = charged_for(orgs[0], 2).await?.join("; ");
    assert!(first.contains("1 image diff"), "the build that made the diff pays for it: {first}");
    let second = charged_for(orgs[1], 2).await?.join("; ");
    assert!(
        second.contains("snapshot checked") && !second.contains("image diff"),
        "the same two images again: {second}"
    );
    Ok(())
}

fn refs(v: &[(String, [u8; 3])]) -> Vec<(&str, [u8; 3])> {
    v.iter().map(|(n, c)| (n.as_str(), *c)).collect()
}

#[laravel::test]
async fn a_build_that_runs_out_part_way_stops_between_batches_and_free_owes_nothing(
    app: Application,
) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    let org: i64 = db::query!("SELECT organization_id FROM projects LIMIT 1").scalar().await?.unwrap();
    let shots = |blue: u8| -> Vec<(String, [u8; 3])> {
        (0..205u32)
            .map(|i| (format!("page-{i:03}/desktop.png"), [(i % 250) as u8, (i / 250 * 40) as u8, blue]))
            .collect()
    };
    let base = shots(0);
    run(&app, &token, "c1", "c0", &refs(&base)).await;
    // Enough for the next build's checks and about 50 image diffs, not for 205.
    let used: i64 =
        db::query!("SELECT COALESCE(-SUM(amount), 0)::BIGINT FROM credit_transactions WHERE organization_id = {org}")
            .scalar()
            .await?
            .unwrap_or(0);
    let spend = -(25_000 - used - (205 + 10 + 50 * 10));
    db::query!("INSERT INTO credit_transactions (organization_id, amount, balance_after, kind) VALUES ({org}, {spend}, 0, 'build')")
        .insert()
        .await?;
    let head = shots(200);
    let done = run(&app, &token, "c2", "c1", &refs(&head)).await;
    assert_eq!(done["state"], "failed", "{done}");
    assert!(done["error"].as_str().unwrap_or_default().contains("has used this month's"), "{done}");
    let two = build_number(2).await?;
    let id = two.id;
    let changed: i64 = db::query!("SELECT COUNT(*) FROM snapshots WHERE build_id = {id} AND state = 'changed'")
        .scalar()
        .await?
        .unwrap_or(0);
    let checked_at = i64::try_from(app::domain::processing::CREDIT_CHECK_EVERY).unwrap() - 1;
    assert_eq!(changed, checked_at, "it stops at the first credit check, having compared {changed} of 205");
    let balance: i64 =
        db::query!("SELECT credits_balance FROM organizations WHERE id = {org}").scalar().await?.unwrap_or(0);
    assert_eq!(balance, 0, "Free owes nothing for the overrun");
    Ok(())
}

#[laravel::test]
async fn a_build_whose_manifest_matches_writes_no_snapshots_and_is_charged_one_group_check(
    app: Application,
) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    run(&app, &token, "c1", "c0", &[("home/hero/desktop.png", [255, 0, 0]), ("about/team/desktop.png", [0, 0, 255])])
        .await;
    // The client hashes the same entries the server does.
    let one = Build::query().filter(Build::number.eq(1)).first().await?.unwrap();
    let entries: Vec<visualci_core::manifest::Entry> =
        app::domain::snapshots::of_build(one.id).await?.iter().map(app::domain::groups::entry_of).collect();
    let grouping = app::domain::groups::grouping(None);
    let groups: Vec<Value> = visualci_core::manifest::groups(&entries, grouping)
        .into_iter()
        .map(|g| json!({ "key": g.key, "hash": g.hash, "count": g.count }))
        .collect();
    let auth = format!("Bearer {token}");
    let build = app
        .post("/api/v1/builds")
        .header("authorization", &auth)
        .json(json!({ "commit": "c2", "branch": "main", "parent_commits": ["c1"] }))
        .await
        .json()
        .clone();
    let id = build["id"].as_str().unwrap().to_string();
    let checked = app
        .post(format!("/api/v1/builds/{id}/groups"))
        .header("authorization", &auth)
        .json(json!({ "manifest_hash": visualci_core::manifest::manifest_hash(&entries), "groups": groups }))
        .await;
    checked.assert_ok();
    assert_eq!(checked.json()["same_as_build"], 1);
    let done = finalize(&app, &token, &id).await;
    assert_eq!((done["state"].as_str(), done["conclusion"].as_str()), (Some("completed"), Some("unchanged")));
    let two = Build::query().filter(Build::number.eq(2)).first().await?.unwrap();
    assert_eq!(Snapshot::query().filter(Snapshot::build_id.eq(two.id)).count().await?, 0, "no rows written");
    assert_eq!(states(2).await?.len(), 2);
    assert_eq!(charges(2).await?, vec![-1], "one credit: the manifest's group check");
    Ok(())
}

/// Production, 3 Dec 2026: a build's processing held one transaction for the whole run, storage requests and diffs
/// included, and the blob rows it wrote stayed locked: an upload registering one of those blobs waited 30 seconds and
/// failed. While processing waits on the store (here a store that never answers), an upload registering one of its
/// blobs goes ahead.
#[laravel::test]
async fn an_upload_registering_a_blob_does_not_wait_for_a_build_processing_it(app: Application) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    let auth = format!("Bearer {token}");
    let created = app
        .post("/api/v1/builds")
        .header("authorization", &auth)
        .json(json!({ "commit": "c1", "branch": "main", "parent_commits": ["c0"] }))
        .await;
    created.assert_ok();
    let pid = created.json()["id"].as_str().unwrap().to_string();
    // A screenshot registered and never uploaded: processing asks the store whether it arrived.
    let bytes = png([255, 0, 0]);
    let (sha, size) = (visualci_core::sha256_hex(&bytes), i64::try_from(bytes.len()).unwrap());
    let image = image::load_from_memory(&bytes).unwrap().to_rgba8();
    app.post(format!("/api/v1/builds/{pid}/snapshots"))
        .header("authorization", &auth)
        .json(json!({ "snapshots": [{
            "name": "home/hero/desktop.png", "kind": "image",
            "fingerprint": visualci_core::image_hash::fingerprint_rgba(&image),
            "sha256": sha, "size": size, "content_type": "image/png"
        }] }))
        .await
        .assert_ok();
    db::query!("UPDATE builds SET state = 'processing' WHERE pid::text = {pid}").update().await?;
    let build = Build::query().filter(Build::number.eq(1)).first().await?.expect("the build");

    // A store that accepts connections and never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a local port");
    let stalled = app::storage::BlobStore::new(&app::config::Storage {
        endpoint: format!("http://{}", silent.local_addr().expect("its address")),
        public_endpoint: None,
        bucket: "visualci".into(),
        region: "auto".into(),
        access_key_id: "visualci".into(),
        secret_access_key: "visualci-dev-secret".into(),
    })?;

    let mut processing = Box::pin(app::domain::processing::run(build.id, &stalled, "test"));
    let upload = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        tokio::time::timeout(std::time::Duration::from_secs(2), app::domain::blobs::register(&sha, size, "image/png"))
            .await
    };
    let registered = tokio::select! {
        ran = &mut processing => panic!("processing finished without waiting on the store: {ran:?}"),
        registered = upload => registered,
    };
    // Stop the run that's still waiting on the store: it releases the build.
    drop(processing);
    let blob = registered.expect("registering the blob waited for processing")?;
    assert_eq!(blob.sha256, sha);
    Ok(())
}

/// Write a build's stored visualci.yml straight to the database: creation refuses a bad one, so this is how a config
/// stored by an earlier version (or a parsing bug) reaches processing.
async fn store_config(pid: &str, config: &Value) -> laravel::Result<()> {
    let config = config.to_string();
    db::query!("UPDATE builds SET config = {config}::jsonb WHERE pid::text = {pid}").update().await?;
    Ok(())
}

async fn build_number(number: i32) -> laravel::Result<Build> {
    Ok(Build::query().filter(Build::number.eq(number)).first().await?.expect("the build"))
}

/// Call an MCP tool with a project token and return its structured answer.
async fn mcp(app: &Application, token: &str, tool: &str, args: Value) -> Value {
    let response = app
        .post("/mcp")
        .header("authorization", format!("Bearer {token}"))
        .json(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": tool, "arguments": args } }),
        )
        .header("accept", "application/json, text/event-stream")
        .await;
    response.assert_ok();
    let body = response.json().clone();
    assert!(!body["result"]["isError"].as_bool().unwrap_or(false), "{tool}: {body}");
    body["result"]["structuredContent"].clone()
}

/// A stored visualci.yml that no longer validates is never dropped quietly: processing fails the build with the field
/// and the problem, early comparisons and uploads refuse with the same message, every view of the build shows it, and
/// a build compared before its file stopped validating says so in its warnings.
#[laravel::test]
async fn a_stored_config_that_no_longer_validates_fails_the_build_and_names_the_field(
    app: Application,
) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    let auth = format!("Bearer {token}");
    let (red, green) = ([255, 0, 0], [0, 200, 0]);

    // Creation still refuses a bad file, naming the field.
    let refused = app
        .post("/api/v1/builds")
        .header("authorization", &auth)
        .json(json!({ "commit": "c0", "branch": "main", "config": { "threshold": "not a number" } }))
        .await;
    assert_eq!(refused.status().as_u16(), 400, "{}", refused.json());
    let description = refused.json()["description"].as_str().unwrap_or_default().to_string();
    assert!(description.starts_with("visualci.yml: threshold: a threshold is a number"), "{description}");

    // #1: a valid file processes as before.
    let one = send(&app, &token, "c1", "c0", &[("home.png", red)]).await;
    store_config(&one, &json!({ "threshold": 0.1, "ci_mode": "wait" })).await?;
    let done = finalize(&app, &token, &one).await;
    assert_eq!(done["state"], "completed", "{done}");
    assert!(done["error"].is_null(), "{done}");
    assert_eq!(done["warnings"], json!([]), "{done}");
    assert_eq!(done["ci_mode"], "wait", "{done}");

    // #2: a threshold that isn't a number. Early comparisons and uploads refuse; finalizing fails the build.
    let two = send(&app, &token, "c2", "c1", &[("home.png", green)]).await;
    store_config(&two, &json!({ "threshold": "not a number" })).await?;
    let expected = "visualci.yml no longer validates: threshold: a threshold is a number, not \"not a number\"; send \
                    the build again";
    let compared = app
        .post(format!("/api/v1/builds/{two}/compare"))
        .header("authorization", &auth)
        .json(json!({ "snapshots": [{ "name": "home.png" }] }))
        .await;
    assert_eq!(compared.status().as_u16(), 400, "{}", compared.json());
    assert_eq!(compared.json()["description"], expected);
    let added = app
        .post(format!("/api/v1/builds/{two}/snapshots"))
        .header("authorization", &auth)
        .json(json!({ "snapshots": [{
            "name": "other.png", "kind": "image", "fingerprint": "0", "sha256": "0".repeat(64), "size": 1,
            "content_type": "image/png"
        }] }))
        .await;
    assert_eq!(added.status().as_u16(), 400, "{}", added.json());
    assert_eq!(added.json()["description"], expected);
    let done = finalize(&app, &token, &two).await;
    assert_eq!(done["state"], "failed", "{done}");
    assert_eq!(done["error"], expected, "{done}");
    let build = build_number(2).await?;
    assert_eq!(build.error_code.as_deref(), Some("config_invalid"));
    assert_eq!(build.conclusion.as_deref(), Some("failed"));
    assert!(build.completed_at.is_some());
    // get_build says why, once (not again in its warnings).
    let got = mcp(&app, &token, "get_build", json!({ "build": "2" })).await;
    assert_eq!(got["state"], "failed", "{got}");
    assert_eq!(got["error"], expected, "{got}");
    assert_eq!(got["warnings"], json!([]), "{got}");
    // The check fails with the message as its title, and the summary has it in full.
    let project = app::models::Project::find_or_fail(build.project_id).await?;
    let org = app::models::Organization::find_or_fail(project.organization_id).await?;
    let (status, conclusion, title) = app::forge::checks::check_state(&build, &project, None);
    assert_eq!((status.as_str(), conclusion.as_deref()), ("completed", Some("failure")));
    assert!(title.starts_with("visualci.yml no longer validates: threshold: a threshold is a number"), "{title}");
    let check = app::forge::checks::check_for(&build, &project, &org).await?;
    assert!(check.summary.contains(&format!("**Error:** {expected}")), "{}", check.summary);

    // #3: an unknown key under a struct that denies them names the key and where it is.
    let three = send(&app, &token, "c3", "c1", &[("home.png", green)]).await;
    store_config(&three, &json!({ "pdf": { "dpi": 150, "colour": "red" } })).await?;
    let done = finalize(&app, &token, &three).await;
    assert_eq!(done["state"], "failed", "{done}");
    let error = done["error"].as_str().unwrap_or_default();
    assert!(error.starts_with("visualci.yml no longer validates: pdf"), "{error}");
    assert!(error.contains("unknown field `colour`"), "{error}");

    // #1, compared before its file stopped validating (a later, stricter version): every view says so.
    store_config(&one, &json!({ "threshold": 2 })).await?;
    let shown = app.get(format!("/api/v1/builds/{one}")).header("authorization", &auth).await;
    shown.assert_ok();
    let warning = shown.json()["warnings"][0].as_str().unwrap_or_default().to_string();
    assert!(warning.starts_with("visualci.yml no longer validates: threshold must be between 0 and 1"), "{warning}");
    let got = mcp(&app, &token, "get_build", json!({ "build": "1" })).await;
    assert_eq!(got["warnings"][0], warning, "{got}");
    let check = app::forge::checks::check_for(&build_number(1).await?, &project, &org).await?;
    assert!(check.summary.contains(&format!("**Warning:** {warning}")), "{}", check.summary);

    // #4: a valid file whose base (#1) no longer validates is compared with the project's settings, and says so.
    let four = send(&app, &token, "c4", "c1", &[("home.png", red)]).await;
    store_config(&four, &json!({ "threshold": 0.05 })).await?;
    let done = finalize(&app, &token, &four).await;
    assert_eq!(done["state"], "completed", "{done}");
    let warnings = done["warnings"].to_string();
    assert!(warnings.contains("Build #1's visualci.yml, which this build's settings are compared with"), "{warnings}");
    Ok(())
}

/// fleetlayer's and quietdeck's stored file (`threshold: {"**": 0.1}`), read as raw JSON from the database under the
/// app's build, where serde_json's `arbitrary_precision` is on: it validates, the threshold applies to every snapshot,
/// and the build processes. Failing on a stored file must never fail theirs.
#[laravel::test]
async fn a_stored_fractional_threshold_by_glob_validates_and_applies(app: Application) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    let one = send(&app, &token, "c1", "c0", &[("home.png", [255, 0, 0])]).await;
    let raw = r#"{"threshold": {"**": 0.1}}"#;
    db::query!("UPDATE builds SET config = {raw}::jsonb WHERE pid::text = {one}").update().await?;
    let build = build_number(1).await?;
    let project_id = build.project_id;
    // The project's own threshold differs, so the file's is the one in force.
    db::query!("UPDATE projects SET threshold = 0 WHERE id = {project_id}").update().await?;
    let project = app::models::Project::find_or_fail(project_id).await?;
    let settings =
        app::domain::build_settings::BuildSettings::new(&project, &build).expect("the stored file validates");
    assert_eq!(settings.review_settings()["threshold"], json!({ "**": 0.1 }));
    let snapshot = app::domain::snapshots::of_build(build.id).await?.into_iter().next().expect("a snapshot");
    assert!(snapshot.threshold.is_none());
    assert!((settings.diff_options(&snapshot).threshold - 0.1).abs() < f64::EPSILON);
    let done = finalize(&app, &token, &one).await;
    assert_eq!(done["state"], "completed", "{done}");
    assert_eq!(done["warnings"], json!([]), "{done}");
    Ok(())
}

#[laravel::test]
async fn a_test_that_crashed_shows_its_snapshot_failed_in_place_and_keeps_the_baseline(
    app: Application,
) -> laravel::Result<()> {
    fixtures::blob_store().await?;
    let token = project_token().await?;
    let auth = format!("Bearer {token}");
    let (red, green) = ([255, 0, 0], [0, 200, 0]);
    run(&app, &token, "c1", "c0", &[("invoices/acme.png", red), ("invoices/globex.png", green)]).await;

    // #2: the test that draws acme crashed. Its snapshot is sent as a failure, with no file, under its own name.
    let id = send(&app, &token, "c2", "c1", &[("invoices/globex.png", green)]).await;
    let snapshots = |entry: Value| {
        app.post(format!("/api/v1/builds/{id}/snapshots"))
            .header("authorization", &auth)
            .json(json!({ "snapshots": [entry] }))
    };
    // A failure has no file, and says what went wrong.
    let with_file = json!({ "name": "invoices/acme.png", "kind": "image", "error": "boom", "sha256": "ab".repeat(32),
        "size": 3, "content_type": "image/png" });
    snapshots(with_file).await.assert_status(400);
    snapshots(json!({ "name": "invoices/acme.png", "error": "  " })).await.assert_status(400);
    let error = "AttributeError: 'NoneType' object has no attribute 'total'";
    let failure = json!({ "name": "invoices/acme.png", "kind": "image", "error": error });
    let answer = snapshots(failure.clone()).await;
    answer.assert_ok();
    assert_eq!(answer.json()["snapshots"][0]["upload_url"], Value::Null, "nothing to upload");
    snapshots(failure).await.assert_ok(); // a retried request
    let done = finalize(&app, &token, &id).await;

    let one = build_number(1).await?;
    let base = Snapshot::query()
        .filter(Snapshot::build_id.eq(one.id) & Snapshot::name.eq("invoices/acme.png"))
        .first()
        .await?
        .expect("#1's acme");
    let two = build_number(2).await?;
    let acme = Snapshot::query()
        .filter(Snapshot::build_id.eq(two.id) & Snapshot::name.eq("invoices/acme.png"))
        .first()
        .await?
        .expect("#2's acme");
    assert_eq!(acme.state, "failed", "failed in place, not removed");
    assert_eq!(acme.error.as_deref(), Some(error));
    assert_eq!(acme.source_blob, None);
    assert_eq!(acme.base_snapshot_id, Some(base.id), "its page shows the version it would have been compared with");
    assert_eq!((done["stats"]["failed"].as_i64(), done["stats"]["removed"].as_i64()), (Some(1), Some(0)), "{done}");
    assert_eq!(done["conclusion"], "failed", "{done}");
    let project = app::models::Project::find_or_fail(two.project_id).await?;
    let (_, conclusion, title) = app::forge::checks::check_state(&two, &project, None);
    assert_eq!((conclusion.as_deref(), title.as_str()), (Some("failure"), "1 snapshot failed"));

    // #3: the test is fixed and draws acme as before: it compares with #1's, which the failure never replaced.
    let third = run(&app, &token, "c3", "c2", &[("invoices/acme.png", red), ("invoices/globex.png", green)]).await;
    assert_eq!(third["conclusion"], "unchanged", "{third}");
    Ok(())
}
