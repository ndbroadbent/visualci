//! A build's summary line, computed from its comparison: what changed and by how much, with no model call.
//! "invoice_typical: page 1 changed (2 regions); api/invoice.json: 3 JSON fields changed; 1 added". VisualCI never
//! runs a model: the customer's own agent reads the evidence over MCP.

use visualci_core::snapshot_text;

use super::snapshots::{CONFIG_PLATFORM, is_change, text_format};
use crate::models::{Build, Diff, Snapshot};

/// At most this many changed snapshots are described one by one; the rest are counted.
const DESCRIBED: usize = 5;

/// The build's summary line, or `None` while it's still comparing or when nothing needs a look.
///
/// # Errors
/// On a database error.
pub async fn summary_line(build: &Build) -> laravel::Result<Option<String>> {
    if build.state != "completed" {
        return Ok(None);
    }
    let all = super::snapshots::of_build(build.id).await?;
    let mut parts = Vec::new();
    // Finished with nothing of its own on purpose (a CI run that skipped the suite's jobs): say so, and where its
    // baseline came from, rather than leave "0 unchanged" to read like something broke
    // What it sent: its own rows, or (once its unchanged groups were read from an earlier build and its own rows of
    // them deleted) the snapshot checks it was charged for.
    let charged: super::processing::Usage = serde_json::from_value(build.charged.clone()).unwrap_or_default();
    let sent = charged.snapshot_checks > 0
        || all.iter().any(|s| !s.carried_forward && s.state != "removed" && s.platform != CONFIG_PLATFORM);
    if build.allow_empty && !sent && build.conclusion.as_deref() != Some("failed") {
        parts.push(nothing_sent(build).await?);
    }
    if all.iter().any(|s| s.platform == CONFIG_PLATFORM && is_change(s)) {
        parts.push("visualci.yml could hide changes".to_string());
    }
    let changed: Vec<&Snapshot> =
        all.iter().filter(|s| s.state == "changed" && s.platform != CONFIG_PLATFORM).collect();
    for s in changed.iter().take(DESCRIBED) {
        parts.push(format!("{}: {}", display_name(s), describe(s).await?));
    }
    if changed.len() > DESCRIBED {
        parts.push(format!("{} more changed", changed.len() - DESCRIBED));
    }
    let count = |state: &str| all.iter().filter(|s| s.state == state && s.platform != CONFIG_PLATFORM).count();
    for (state, n) in [("added", count("added")), ("removed", count("removed")), ("failed", count("failed"))] {
        if n > 0 {
            parts.push(format!("{n} {state}"));
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("; ")))
}

/// "No snapshots this run (inputs unchanged): baseline from #12"
async fn nothing_sent(build: &Build) -> laravel::Result<String> {
    let reason = build.empty_reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default();
    let base = match build.base_build_id {
        Some(id) => Build::find(id).await?.map(|b| b.number),
        None => None,
    };
    let baseline = base.map_or_else(|| "no baseline yet".to_string(), |n| format!("baseline from #{n}"));
    Ok(format!("No snapshots this run{reason}: {baseline}"))
}

fn display_name(s: &Snapshot) -> String {
    if s.platform.is_empty() { s.name.clone() } else { format!("{} ({})", s.name, s.platform) }
}

/// What changed in one snapshot: its pages and regions, its JSON fields, or its lines.
async fn describe(s: &Snapshot) -> laravel::Result<String> {
    let pages = super::pages::of_many(None, &[s]).await?.remove(&s.id).unwrap_or_default();
    if s.kind == "text" {
        let page = pages.first();
        let base = page.and_then(|p| p.base_text.as_deref()).unwrap_or("");
        let head = page.and_then(|p| p.head_text.as_deref()).unwrap_or("");
        if text_format(s) == Some(snapshot_text::Format::Json)
            && let (Ok(b), Ok(h)) = (serde_json::from_str(base), serde_json::from_str(head))
        {
            let (changes, more) = snapshot_text::json_changes(&b, &h, 1000);
            let n = changes.len();
            return Ok(format!("{n}{} JSON {} changed", if more { "+" } else { "" }, plural(n, "field", "fields")));
        }
        let lines = visualci_core::text::page_diff(base, head, 0);
        let added = lines.iter().filter(|l| l.tag == "+").count();
        let removed = lines.iter().filter(|l| l.tag == "-").count();
        return Ok(format!("+{added} −{removed} lines"));
    }
    let mut changed_pages = Vec::new();
    let mut regions = 0usize;
    let (mut inserted, mut deleted) = (0usize, 0usize);
    for p in &pages {
        match (p.op.as_str(), p.state.as_str()) {
            ("inserted", _) => inserted += 1,
            ("removed", _) => deleted += 1,
            (_, "changed") => {
                changed_pages.push(p.head_index.or(p.base_index).map_or(0, |i| i + 1));
                if let Some(id) = p.diff_id
                    && let Some(d) = Diff::find(id).await?
                {
                    regions += super::diffs::result(&d).map_or(0, |r| r.regions.len());
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    // A document whose page count changed leads with both counts: its rows are aligned positions, so "1 page added,
    // 3 pages removed" for 34 pages becoming 32 reads as a strange change (sc-9184). Pages added and removed are then
    // that alignment's detail, left to the snapshot's page.
    let (base_count, head_count) = super::pages::side_counts(pages.iter().map(|p| (p.base_index, p.head_index)));
    let recounted = s.kind != "image" && base_count > 0 && head_count > 0 && base_count != head_count;
    if recounted {
        let (more, word) = if head_count > base_count {
            (head_count - base_count, "more")
        } else {
            (base_count - head_count, "fewer")
        };
        out.push(format!("{base_count} → {head_count} pages ({more} {word})"));
    }
    if !changed_pages.is_empty() {
        let which = if s.kind == "image" {
            "changed".to_string()
        } else {
            let list = changed_pages.iter().map(ToString::to_string).collect::<Vec<_>>();
            format!("{} {} changed", plural(changed_pages.len(), "page", "pages"), join_and(&list))
        };
        out.push(if regions > 0 {
            format!("{which} ({regions} {})", plural(regions, "region", "regions"))
        } else {
            which
        });
    }
    if inserted > 0 && !recounted {
        out.push(format!("{inserted} {} added", plural(inserted, "page", "pages")));
    }
    if deleted > 0 && !recounted {
        out.push(format!("{deleted} {} removed", plural(deleted, "page", "pages")));
    }
    Ok(if out.is_empty() { "changed".to_string() } else { out.join(", ") })
}

const fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

/// "1", "1 and 3", "1, 3 and 5".
fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_read_naturally() {
        assert_eq!(join_and(&["1".into()]), "1");
        assert_eq!(join_and(&["1".into(), "3".into()]), "1 and 3");
        assert_eq!(join_and(&["1".into(), "3".into(), "5".into()]), "1, 3 and 5");
    }
}
