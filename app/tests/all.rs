//! Every integration test of the app, in one test binary.
//!
//! Each file in `tests/` used to be its own binary: 53 links of the whole app on every run, then Cargo ran them one
//! after another. Here they're modules of one crate, linked once, and their tests all run in parallel, which Laravel
//! Rust's tests support (each gets its own application and, with `refresh_database`, its own database).
//!
//! A file whose tests need a process of their own (a per-process counter or service built from the first test's
//! settings, the live-updates listener started on the first caller's runtime) stays its own binary, as a `[[test]]` in
//! Cargo.toml: live, live_limits, mcp_hosts and proxies. The MCP services here take their allowed hosts from the first
//! test that reaches them, so a test that needs other hosts (`mcp.visualci.test`, `VISUALCI_MCP_HOSTS`) goes there too.
//!
//! A new test file goes in the list below or in Cargo.toml: `every_test_file_is_listed` fails unless it's in exactly
//! one, since Cargo no longer finds test files by itself (`autotests = false`).
//! `cargo test -p visualci-app <file>::` runs one file's tests.

mod golden;
mod oauth_client;

mod abuse;
mod api_builds;
mod app_shell;
mod auth;
mod automatic_packs;
mod baselines;
mod billing;
mod branches;
mod credit_overrides;
mod credits;
mod demo;
mod device;
mod downloads;
mod emails;
mod fingerprints;
mod forge_events;
mod forge_reports;
mod forge_sync;
mod gallery;
mod github_calls;
mod groups;
mod hosts;
mod installations;
mod invitations;
mod link;
mod live_streams;
mod load;
mod masks;
mod mcp;
mod mcp_admin;
mod mcp_uploads;
mod me;
mod memberships;
mod oauth;
mod org_settings;
mod organizations;
mod orgs;
mod processing;
mod processing_lock;
mod project_deletion;
mod renderer;
mod reruns;
mod retention;
mod rollouts;
mod scaffold;
mod screenshots_seed;
mod setup;
mod sign_in;
mod staff;
mod staff_commands;
mod storage;
mod storage_blobs;
mod summaries;
mod sweep;
mod tokens;
mod ui;
mod webhooks;

#[test]
fn every_test_file_is_listed() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let listed = include_str!("all.rs");
    let own_binaries = include_str!("../Cargo.toml");
    let mut wrong = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let is_module = path.extension().is_some_and(|e| e == "rs") || path.join("mod.rs").is_file();
        let Some(module) = path.file_stem().and_then(|s| s.to_str()).filter(|_| is_module) else { continue };
        let in_all = listed.lines().any(|line| line == format!("mod {module};"));
        let own_binary = own_binaries.lines().any(|line| line == format!("path = \"tests/{module}.rs\""));
        if module != "all" && in_all == own_binary {
            wrong.push(module.to_owned());
        }
    }
    assert!(wrong.is_empty(), "list each of these once, in tests/all.rs or as a [[test]] in Cargo.toml: {wrong:?}");
}
