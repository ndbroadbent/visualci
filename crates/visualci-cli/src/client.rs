//! The CI API client: builds, snapshots, uploads.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use visualci_core::adapters::{self, Framework};
use visualci_core::snapshot_text::Format;

pub const DEFAULT_API_URL: &str = "https://api.visualci.com";
const BATCH: usize = 500;
/// At most this many uploads to storage at once: more makes the store refuse writes (429) sooner.
const UPLOADS: usize = 8;

static VERBOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--verbose`: print how long hashing, each API call and the uploads take.
pub fn set_verbose(on: bool) {
    VERBOSE.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn verbose() -> bool {
    VERBOSE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Run `f`, and with `--verbose` print how long it took.
pub fn timed<T>(label: impl FnOnce() -> String, f: impl FnOnce() -> T) -> T {
    if !verbose() {
        return f();
    }
    let start = Instant::now();
    let out = f();
    eprintln!("visualci: {} ({} ms)", label(), start.elapsed().as_millis());
    out
}

/// `f` over every item on all the machine's cores, results in the items' order. An error stops the run and the
/// first failing item's error (in order) is returned.
pub fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> Result<R> + Sync) -> Result<Vec<R>> {
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get).min(items.len());
    if threads <= 1 {
        return items.iter().map(&f).collect();
    }
    let f = &f;
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(items.len().div_ceil(threads))
            .map(|part| scope.spawn(move || part.iter().map(f).collect::<Result<Vec<R>>>()))
            .collect();
        let mut out = Vec::with_capacity(items.len());
        for h in handles {
            out.extend(h.join().map_err(|_| anyhow::anyhow!("a hashing thread panicked"))??);
        }
        Ok(out)
    })
}

/// Every snapshot's registration and bytes (`registration`), hashed in parallel, in order.
///
/// # Errors
/// The first snapshot (in order) whose file can't be read or classified.
pub fn registrations(snapshots: &[Snapshot]) -> Result<Vec<(serde_json::Value, Vec<u8>)>> {
    timed(|| format!("hashed {} snapshots", snapshots.len()), || par_map(snapshots, registration))
}

pub struct Client {
    api_url: String,
    token: String,
    /// `org/project`, sent with a personal access token (from `visualci login`), which isn't tied to one project.
    project: Option<String>,
    http: reqwest::blocking::Client,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Build {
    pub id: String,
    pub number: i32,
    pub project: String,
    pub state: String,
    pub review_state: String,
    pub conclusion: Option<String>,
    pub ci_mode: String,
    #[serde(default)]
    pub warnings: Vec<String>,
    pub passed: Option<bool>,
    pub stats: serde_json::Value,
    pub error: Option<String>,
    pub url: String,
    /// Why the build can't be compared (its organization is out of credits): `reason`, `message` to pass on, and the
    /// `fixes`. `resolved: true` when it has credits again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<serde_json::Value>,
}

impl Build {
    /// The sentence to show a person when the build can't be compared for credits, if it can't.
    pub fn blocked_message(&self) -> Option<&str> {
        let b = self.blocked.as_ref()?;
        if b["resolved"] == true {
            return None;
        }
        b["message"].as_str()
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub name: String,
    pub platform: String,
    /// The file. A snapshot split out of a test framework's snapshot file has its `content` instead, and this is
    /// the file it came from.
    pub path: PathBuf,
    pub threshold: Option<f64>,
    pub engine: Option<String>,
    /// Text: `text`, `json` or `html`, overriding the file's extension.
    pub format: Option<String>,
    pub content: Option<Vec<u8>>,
    /// Text: values to ignore in this snapshot only, `{json_paths, text_patterns}`.
    pub ignore: Option<serde_json::Value>,
    /// The test crashed before it wrote the file (`visualci fail`, or a manifest entry with `error` and no `path`):
    /// sent with this message and no file, so the build shows the snapshot as failed under its own name.
    pub error: Option<String>,
    /// A failure's kind (`document`, `image` or `text`): else from the name's extension, else a document.
    pub kind: Option<String>,
}

/// A failure's kind: the one given, else from the name's extension (`.png` an image, `.json` text), else a document.
#[must_use]
pub fn failure_kind(name: &str, given: Option<&str>) -> String {
    if let Some(kind) = given {
        return kind.to_string();
    }
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" => "image",
        "txt" | "json" | "html" | "htm" | "md" | "xml" | "csv" | "yaml" | "yml" => "text",
        _ => "document",
    }
    .to_string()
}

impl Client {
    /// The API's base URL: the argument, else `$VISUALCI_API_URL`, else production.
    pub fn api_url(arg: Option<String>) -> String {
        arg.or_else(|| std::env::var("VISUALCI_API_URL").ok().filter(|u| !u.is_empty()))
            .unwrap_or_else(|| DEFAULT_API_URL.to_string())
            .trim_end_matches('/')
            .to_string()
    }

    /// A client with the token from `--token`, else `$VISUALCI_TOKEN`, else the one `visualci login` stored. A
    /// personal token also needs the project: `--project`, else `$VISUALCI_PROJECT`, else visualci.yml's `project`.
    pub fn from_env(api_url: Option<String>, token: Option<String>, project: Option<String>) -> Result<Self> {
        let api_url = Self::api_url(api_url);
        let token = token
            .or_else(|| std::env::var("VISUALCI_TOKEN").ok().filter(|t| !t.is_empty()))
            .or_else(|| crate::credentials::load(&api_url))
            .context("set VISUALCI_TOKEN (a project token, vci_...), pass --token, or run `visualci login`")?;
        let project = project
            .or_else(|| std::env::var("VISUALCI_PROJECT").ok().filter(|p| !p.is_empty()))
            .or_else(|| crate::config_file::discover().ok().flatten().and_then(|f| f.config.project));
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(300))
            .user_agent(concat!("visualci-cli/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self { api_url, token, project, http })
    }

    /// A request with the token, and the project for a personal token.
    fn authed(&self, request: reqwest::blocking::RequestBuilder) -> reqwest::blocking::RequestBuilder {
        let request = request.bearer_auth(&self.token);
        match &self.project {
            Some(p) if self.token.starts_with("vcu_") => request.header("x-visualci-project", p),
            _ => request,
        }
    }

    fn post(&self, path: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
        timed(
            || format!("POST {path}"),
            || self.send_api(path, || self.authed(self.http.post(format!("{}{path}", self.api_url))).json(body)),
        )
    }

    fn get(&self, path: &str) -> Result<serde_json::Value> {
        timed(
            || format!("GET {path}"),
            || self.send_api(path, || self.authed(self.http.get(format!("{}{path}", self.api_url)))),
        )
    }

    /// Send one API request, trying again while the server can't be reached: a 429, a gateway's 502, 503 or 504 (a
    /// deploy restarting the server answers "no healthy upstream", 4 Dec 2026: an upload stopped after six batches
    /// and the build never finished), or a connection that failed or timed out. Up to ten tries over about a minute,
    /// longer than a deploy takes, waiting as `Retry-After` asks when it does. Every API call is safe to repeat:
    /// builds are created with a nonce, snapshots are upserted by name, and finalizing twice answers the build.
    fn send_api(
        &self,
        path: &str,
        request: impl Fn() -> reqwest::blocking::RequestBuilder,
    ) -> Result<serde_json::Value> {
        const TRIES: u32 = 10;
        let mut attempt = 1;
        loop {
            let wait = match request().send() {
                Ok(response) if gateway_retryable(response.status()) && attempt < TRIES => {
                    let wait = jitter(retry_after(&response).unwrap_or_else(|| backoff(attempt)));
                    eprintln!(
                        "visualci: {path}: {} (try {attempt} of {TRIES}), trying again in {:.1} s",
                        response.status(),
                        wait.as_secs_f64()
                    );
                    wait
                }
                Ok(response) => return read(response, path),
                Err(e) if (e.is_timeout() || e.is_connect()) && attempt < TRIES => {
                    let wait = jitter(backoff(attempt));
                    eprintln!(
                        "visualci: {path}: {e} (try {attempt} of {TRIES}), trying again in {:.1} s",
                        wait.as_secs_f64()
                    );
                    wait
                }
                Err(e) => return Err(e.into()),
            };
            std::thread::sleep(wait);
            attempt += 1;
        }
    }

    /// The MCP server: `$VISUALCI_MCP_URL`, else the API's URL with its `api.` host renamed `mcp.` (production), else
    /// the API's own host (a development server answers both).
    fn mcp_url(&self) -> String {
        if let Ok(url) = std::env::var("VISUALCI_MCP_URL")
            && !url.is_empty()
        {
            return url;
        }
        mcp_url_for(&self.api_url)
    }

    /// Call one of the MCP server's tools (`get_build`, `review`...) with this client's token, the same call an agent
    /// makes, and return its result: `content` (text and images), `structuredContent` and `isError`. A personal
    /// token also sends the project.
    pub fn tool(&self, name: &str, mut arguments: serde_json::Value) -> Result<serde_json::Value> {
        if let Some(project) = &self.project
            && !self.token.starts_with("vci_")
        {
            arguments["project"] = json!(project);
        }
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        let response = self
            .http
            .post(self.mcp_url())
            .bearer_auth(&self.token)
            .header("accept", "application/json, text/event-stream")
            .header("x-agent", concat!("visualci-cli/", env!("CARGO_PKG_VERSION")))
            .json(&body)
            .send()?;
        let mut value = read(response, name)?;
        if let Some(error) = value.get("error") {
            bail!("{name}: {}", error["message"].as_str().map_or_else(|| error.to_string(), str::to_string));
        }
        Ok(value["result"].take())
    }

    pub fn create_build(&self, params: &serde_json::Value) -> Result<Build> {
        Ok(serde_json::from_value(self.post("/api/v1/builds", params)?)?)
    }

    pub fn build(&self, id: &str) -> Result<Build> {
        Ok(serde_json::from_value(self.get(&format!("/api/v1/builds/{id}"))?)?)
    }

    /// Finalize a shard (or the whole build). `allow_empty`: the build may have no snapshots on purpose; otherwise
    /// one that was sent none fails. `empty_reason` says why (and implies `allow_empty`).
    pub fn finalize(
        &self,
        id: &str,
        shard: Option<i32>,
        allow_empty: bool,
        empty_reason: Option<&str>,
    ) -> Result<Build> {
        let mut body = json!({ "shard": shard, "allow_empty": allow_empty });
        // Only when there's one: a server from before empty_reason refuses a field it doesn't know
        if let Some(reason) = empty_reason {
            body["empty_reason"] = json!(reason);
        }
        Ok(serde_json::from_value(self.post(&format!("/api/v1/builds/{id}/finalize"), &body)?)?)
    }

    /// Compare some of a receiving build's snapshots now. Each comes back with its state (`pending` until its file
    /// and render are ready).
    pub fn compare(&self, id: &str, snapshots: &[(String, String)]) -> Result<Vec<serde_json::Value>> {
        let targets: Vec<_> =
            snapshots.iter().map(|(name, platform)| json!({ "name": name, "platform": platform })).collect();
        let response = self.post(&format!("/api/v1/builds/{id}/compare"), &json!({ "snapshots": targets }))?;
        Ok(response["snapshots"].as_array().cloned().unwrap_or_default())
    }

    pub fn snapshots(&self, id: &str, state: &str) -> Result<serde_json::Value> {
        self.get(&format!("/api/v1/builds/{id}/snapshots?state={state}"))
    }

    /// Register snapshots and upload the files the server doesn't have. Returns (registered, uploaded).
    /// Large suites (sc-8868): send the run's manifest hash and one hash per group of names, and get back which
    /// groups the server needs. Groups that match their baselines are carried forward on the server.
    pub fn check_groups(
        &self,
        build_id: &str,
        entries: &[visualci_core::manifest::Entry],
        group_depth: Option<u32>,
    ) -> Result<GroupCheck> {
        use visualci_core::manifest;
        let grouping = group_depth.map_or(manifest::Grouping::default(), |d| manifest::Grouping::Depth(d as usize));
        let groups: Vec<serde_json::Value> = manifest::groups(entries, grouping)
            .into_iter()
            .map(|g| json!({ "key": g.key, "hash": g.hash, "count": g.count }))
            .collect();
        let body = json!({
            "manifest_hash": manifest::manifest_hash(entries),
            "group_depth": group_depth,
            "groups": groups,
            // Images' entries hold their files' hashes (`entry_of`), not pixel fingerprints.
            "image_hash": "sha256",
        });
        Ok(serde_json::from_value(self.post(&format!("/api/v1/builds/{build_id}/groups"), &body)?)?)
    }

    /// Register snapshots and upload the files the server doesn't have. Returns (registered, uploaded files).
    ///
    /// Each distinct file is uploaded once per run, however many snapshots hold it: the server answers an upload URL
    /// for every snapshot whose file it lacks, and identical files share one content-addressed key, which the store
    /// lets one client write only about once a second (sc-9174: 14 identical files written at once were refused with
    /// 429, and the upload failed).
    pub fn add_snapshots(&self, build_id: &str, snapshots: &[Snapshot]) -> Result<(usize, usize)> {
        let mut uploaded = 0;
        let mut sent: HashSet<String> = HashSet::new();
        for chunk in snapshots.chunks(BATCH) {
            let (params, files): (Vec<_>, Vec<_>) = registrations(chunk)?.into_iter().unzip();
            let response =
                self.post(&format!("/api/v1/builds/{build_id}/snapshots"), &json!({ "snapshots": params }))?;
            let results = response["snapshots"].as_array().cloned().unwrap_or_default();
            let mut uploads: Vec<(String, String, Vec<u8>, String)> = Vec::new();
            for (((r, p), bytes), s) in results.iter().zip(&params).zip(files).zip(chunk) {
                let Some(url) = r["upload_url"].as_str() else { continue };
                if !sent.insert(p["sha256"].as_str().unwrap_or(url).to_string()) {
                    continue;
                }
                let content_type = r["content_type"].as_str().unwrap_or("application/octet-stream").to_string();
                let file = if s.content.is_some() {
                    format!("{} (from {})", s.name, s.path.display())
                } else {
                    s.path.display().to_string()
                };
                uploads.push((url.to_string(), content_type, bytes, file));
            }
            uploaded += uploads.len();
            let upload_bytes: usize = uploads.iter().map(|(_, _, b, _)| b.len()).sum();
            let count = uploads.len();
            timed(
                || format!("uploaded {count} files, {} KB", upload_bytes / 1024),
                || {
                    std::thread::scope(|scope| -> Result<()> {
                        let handles: Vec<_> = uploads
                            .chunks(uploads.len().div_ceil(UPLOADS).max(1))
                            .map(|part| {
                                scope.spawn(move || -> Result<()> {
                                    for (url, content_type, bytes, file) in part {
                                        self.put_blob(url, content_type, bytes)
                                            .with_context(|| format!("uploading {file}"))?;
                                    }
                                    Ok(())
                                })
                            })
                            .collect();
                        for h in handles {
                            h.join().map_err(|_| anyhow::anyhow!("upload thread panicked"))??;
                        }
                        Ok(())
                    })
                },
            )?;
        }
        Ok((snapshots.len(), uploaded))
    }

    /// Upload one file to its storage URL. The store limits how fast one client may write (R2 answers 429, 3 Dec
    /// 2026: a CI run's upload failed on one), and has bad moments: a 429, a 5xx or a dropped connection is tried
    /// again, up to six times in all, waiting longer each time or as long as `Retry-After` asks (at most 30 s), plus up
    /// to half as long again at random, so parallel uploads refused together don't all try again together.
    /// `--verbose` prints each retry.
    fn put_blob(&self, url: &str, content_type: &str, bytes: &[u8]) -> Result<()> {
        const TRIES: u32 = 6;
        let mut attempt = 1;
        loop {
            let sent = self.http.put(url).header("content-type", content_type).body(bytes.to_vec()).send();
            let wait = match sent {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) if retryable(response.status()) && attempt < TRIES => {
                    jitter(retry_after(&response).unwrap_or_else(|| backoff(attempt)))
                }
                Ok(response) if retryable(response.status()) => {
                    bail!("the store refused it {TRIES} times, the last with {}", response.status())
                }
                Ok(response) => bail!("the store refused it with {}", response.status()),
                Err(e) if (e.is_timeout() || e.is_connect() || e.is_request()) && attempt < TRIES => {
                    jitter(backoff(attempt))
                }
                Err(e) => return Err(e.into()),
            };
            if verbose() {
                eprintln!(
                    "visualci: upload refused (try {attempt} of {TRIES}), trying again in {:.1} s",
                    wait.as_secs_f64()
                );
            }
            std::thread::sleep(wait);
            attempt += 1;
        }
    }

    /// Wait until the build passes or fails under its CI mode, or until the timeout, and answer it as it is then.
    /// Follows the build's live stream (`GET /api/v1/live/builds/{id}`, server-sent events), which starts with the
    /// build as it is now; polls instead when the server has no stream (an older server), refuses one (its limits), or
    /// a proxy holds it back (no first event within [`WaitTiming::first_event`]).
    pub fn wait(&self, id: &str, timeout: Duration) -> Result<Build> {
        self.wait_with(id, timeout, WaitTiming::default())
    }

    fn wait_with(&self, id: &str, timeout: Duration, timing: WaitTiming) -> Result<Build> {
        let deadline = Instant::now() + timeout;
        // Streams that end without saying anything (the server going away mid-deploy): after three, poll
        let mut silent_ends = 0;
        while Instant::now() < deadline && silent_ends < 3 {
            match self.follow(id, deadline, timing) {
                Followed::Decided(build) => return Ok(*build),
                Followed::Ended { heard } => {
                    silent_ends = if heard { 0 } else { silent_ends + 1 };
                    if verbose() {
                        eprintln!("visualci: the live stream ended; connecting again");
                    }
                    std::thread::sleep(timing.reconnect.min(deadline.saturating_duration_since(Instant::now())));
                }
                Followed::Unavailable(why) => {
                    if verbose() {
                        eprintln!("visualci: no live updates ({why}); polling");
                    }
                    break;
                }
            }
        }
        // Polling, and a last read at the deadline
        loop {
            let build = self.build(id)?;
            let now = Instant::now();
            if build.passed.is_some() || now >= deadline {
                return Ok(build);
            }
            std::thread::sleep(timing.poll_every.min(deadline - now));
        }
    }

    /// Follow the build's live stream until it's decided, the stream ends or stalls, or the deadline.
    fn follow(&self, id: &str, deadline: Instant, timing: WaitTiming) -> Followed {
        let path = format!("/api/v1/live/builds/{id}");
        let request = self
            .authed(self.http.get(format!("{}{path}", self.api_url)))
            .header("accept", "text/event-stream")
            .timeout(deadline.saturating_duration_since(Instant::now()) + Duration::from_secs(5));
        let events = live_events(request);
        let opened = Instant::now();
        let mut heard_from = opened;
        let mut heard = false;
        let mut read_at = opened;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Followed::Ended { heard };
            }
            // A stream that only sends comments may have stopped hearing about changes (the server's listener lost
            // its connection): read the build now and then too
            if heard && now >= read_at + timing.backstop {
                read_at = now;
                if let Ok(build) = self.build(id)
                    && build.passed.is_some()
                {
                    return Followed::Decided(Box::new(build));
                }
            }
            // Before the first event: a proxy holding the stream back. After it: a stalled connection (the server
            // sends a comment every 15 seconds).
            let limit = if heard {
                (heard_from + timing.silence).min(read_at + timing.backstop)
            } else {
                opened + timing.first_event
            };
            match events.recv_timeout(limit.min(deadline).saturating_duration_since(now)) {
                Ok(LiveMessage::Refused(why)) => return Followed::Unavailable(why),
                Ok(LiveMessage::Comment) => heard_from = Instant::now(),
                Ok(LiveMessage::Event { name, data }) => {
                    heard_from = Instant::now();
                    if name != "snapshot" && name != "build" {
                        continue;
                    }
                    match serde_json::from_str::<Build>(&data) {
                        Ok(build) if build.passed.is_some() => return Followed::Decided(Box::new(build)),
                        Ok(_) => heard = true,
                        Err(e) => return Followed::Unavailable(format!("an event it couldn't read: {e}")),
                    }
                }
                Ok(LiveMessage::End) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Followed::Ended { heard };
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    return Followed::Ended { heard };
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if heard => {
                    if Instant::now() >= heard_from + timing.silence {
                        return Followed::Ended { heard };
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Followed::Unavailable(format!(
                        "nothing within {} s: a proxy may be holding the stream back",
                        timing.first_event.as_secs()
                    ));
                }
            }
        }
    }
}

/// How `wait` follows a build.
#[derive(Clone, Copy, Debug)]
struct WaitTiming {
    /// How long a new stream may take to send its first event before `wait` polls instead.
    first_event: Duration,
    /// How long an open stream may stay silent (it sends a comment every 15 s) before `wait` connects again.
    silence: Duration,
    /// How long `wait` waits before connecting again after a stream ended.
    reconnect: Duration,
    /// How often `wait` also reads the build while it follows the stream, in case the stream stopped hearing.
    backstop: Duration,
    /// How often `wait` reads the build when it polls.
    poll_every: Duration,
}

impl Default for WaitTiming {
    fn default() -> Self {
        Self {
            first_event: Duration::from_secs(10),
            silence: Duration::from_secs(45),
            reconnect: Duration::from_secs(1),
            backstop: Duration::from_secs(60),
            poll_every: Duration::from_secs(2),
        }
    }
}

/// How following a stream went.
enum Followed {
    /// The build passed or failed.
    Decided(Box<Build>),
    /// The stream ended or stalled; `heard` when it sent the build first.
    Ended { heard: bool },
    /// No stream to follow: poll instead.
    Unavailable(String),
}

/// What the thread reading a live stream passes on.
enum LiveMessage {
    /// The server answered something other than an event stream.
    Refused(String),
    Event {
        name: String,
        data: String,
    },
    /// A keep-alive comment.
    Comment,
    End,
}

/// Send `request` and read its server-sent events on a thread of their own, so the caller can give up on a stream that
/// says nothing. The thread ends with the stream, or at its next line once the receiver is gone.
fn live_events(request: reqwest::blocking::RequestBuilder) -> std::sync::mpsc::Receiver<LiveMessage> {
    use std::io::BufRead;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let response = match request.send() {
            Ok(response) => response,
            Err(e) => {
                let _ = tx.send(LiveMessage::Refused(e.to_string()));
                return;
            }
        };
        let status = response.status();
        let content_type =
            response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if !status.is_success() || !content_type.starts_with("text/event-stream") {
            let _ = tx.send(LiveMessage::Refused(format!("HTTP {status}, {content_type}")));
            return;
        }
        let (mut name, mut data) = (String::new(), Vec::<String>::new());
        for line in std::io::BufReader::new(response).lines() {
            let Ok(line) = line else { break };
            let message = if line.is_empty() {
                if data.is_empty() {
                    name.clear();
                    continue;
                }
                let event = if name.is_empty() { "message".to_string() } else { std::mem::take(&mut name) };
                LiveMessage::Event { name: event, data: std::mem::take(&mut data).join("\n") }
            } else if line.starts_with(':') {
                LiveMessage::Comment
            } else {
                let (field, value) = line.split_once(':').unwrap_or((line.as_str(), ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "event" => name = value.to_string(),
                    "data" => data.push(value.to_string()),
                    _ => {}
                }
                continue;
            };
            if tx.send(message).is_err() {
                return;
            }
        }
        let _ = tx.send(LiveMessage::End);
    });
    rx
}

fn read(response: reqwest::blocking::Response, path: &str) -> Result<serde_json::Value> {
    let status = response.status();
    let text = response.text()?;
    if !status.is_success() {
        let message = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v["description"].as_str().or(v["error"].as_str()).map(str::to_string))
            .unwrap_or(text);
        bail!("{path}: HTTP {status}: {message}");
    }
    Ok(serde_json::from_str(&text)?)
}

/// The MCP server's URL for an API URL: `https://api.visualci.com` serves MCP at `https://mcp.visualci.com/mcp`; any
/// other host at its own `/mcp`.
pub fn mcp_url_for(api_url: &str) -> String {
    let api_url = api_url.trim_end_matches('/');
    match api_url.split_once("://") {
        Some((scheme, rest)) if rest.starts_with("api.") => format!("{scheme}://mcp.{}/mcp", &rest[4..]),
        _ => format!("{api_url}/mcp"),
    }
}

/// What the server's answer to `check_groups` says.
#[derive(Debug, Deserialize)]
pub struct GroupCheck {
    /// The whole manifest matched this build's: nothing needs sending.
    pub same_as_build: Option<i32>,
    pub changed: Vec<String>,
    pub unchanged: Vec<String>,
}

/// A snapshot's registration (as `POST /builds/:id/snapshots` takes it) and its bytes.
///
/// # Errors
/// When the file can't be read or classified.
pub fn registration(s: &Snapshot) -> Result<(serde_json::Value, Vec<u8>)> {
    if let Some(error) = &s.error {
        let kind = failure_kind(&s.name, s.kind.as_deref());
        return Ok((json!({ "name": s.name, "platform": s.platform, "kind": kind, "error": error }), Vec::new()));
    }
    let bytes = match &s.content {
        Some(c) => c.clone(),
        None => std::fs::read(&s.path).with_context(|| format!("reading {}", s.path.display()))?,
    };
    let (kind, fingerprint, mut content_type) = if s.content.is_some() {
        ("text", Some(visualci_core::sha256_hex(&bytes)), "text/plain")
    } else {
        classify(&s.path, &bytes)?
    };
    if kind == "text" {
        let name = s.path.file_name().and_then(|n| n.to_str());
        content_type =
            Format::detect(s.format.as_deref(), None, if s.content.is_some() { None } else { name }).content_type();
    }
    let mut params = json!({
        "name": s.name,
        "platform": s.platform,
        "kind": kind,
        "sha256": visualci_core::sha256_hex(&bytes),
        "size": bytes.len(),
        "content_type": content_type,
        "threshold": s.threshold,
        "engine": s.engine,
        "format": s.format,
        "ignore": s.ignore,
    });
    // An image goes by its file's hash alone: the server fingerprints the files it doesn't have (sc-8999).
    if let Some(fingerprint) = fingerprint {
        params["fingerprint"] = json!(fingerprint);
    }
    Ok((params, bytes))
}

/// A registration as a manifest entry, normalized as the server stores the snapshot (`models::build_groups::entry_of`):
/// a text snapshot's format as the server detects it, the ignore rules as their full JSON.
///
/// # Errors
/// When the ignore rules aren't valid.
pub fn entry_of(params: &serde_json::Value) -> Result<visualci_core::manifest::Entry> {
    let str_of = |k: &str| params[k].as_str().map(str::to_string);
    let kind = str_of("kind").unwrap_or_default();
    let name = str_of("name").unwrap_or_default();
    let format = (kind == "text").then(|| {
        Format::detect(params["format"].as_str(), params["content_type"].as_str(), Some(&name)).as_str().to_string()
    });
    let ignore: visualci_core::snapshot_text::IgnoreRules = if params["ignore"].is_null() {
        visualci_core::snapshot_text::IgnoreRules::default()
    } else {
        serde_json::from_value(params["ignore"].clone()).context("reading a snapshot's ignore rules")?
    };
    Ok(visualci_core::manifest::Entry {
        name,
        platform: str_of("platform").unwrap_or_default(),
        kind,
        // An image's entry holds its file's hash, as `check_groups` tells the server (`image_hash`).
        fingerprint: str_of("fingerprint").or_else(|| str_of("sha256")).unwrap_or_default(),
        format,
        engine: str_of("engine"),
        threshold: params["threshold"].as_f64(),
        ignore_anti_aliasing: params["ignore_anti_aliasing"].as_bool(),
        ignore: serde_json::to_value(ignore)?,
    })
}

/// Kind, fingerprint and content type of a file. An image has no fingerprint here: it isn't decoded, and the server
/// fingerprints the images it hasn't seen (sc-8999). A PDF keeps its fingerprint, since its bytes change from run to
/// run (dates, IDs) while what it draws doesn't, and the fingerprint saves the upload and the render.
pub fn classify(path: &Path, bytes: &[u8]) -> Result<(&'static str, Option<String>, &'static str)> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if bytes.starts_with(b"%PDF") {
        return Ok(("document", Some(visualci_core::pdf::fingerprint_bytes(bytes).document), "application/pdf"));
    }
    let image_type = match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        _ => None,
    };
    if let Some(content_type) = image_type {
        return Ok(("image", None, content_type));
    }
    let name = path.file_name().and_then(|n| n.to_str());
    Ok(("text", Some(visualci_core::sha256_hex(bytes)), Format::detect(None, None, name).content_type()))
}

/// One snapshot split out of a snapshot file: its name, format, content and the file it came from.
pub struct FrameworkSnapshot {
    pub name: String,
    pub format: Format,
    pub content: Vec<u8>,
    pub file: PathBuf,
}

/// Snapshots from test frameworks' snapshot files under the given paths (`.snap`, `.ambr`), one per test. With
/// `framework`, every file is read as that framework's; otherwise each file's own is detected.
pub fn collect_framework_snapshots(
    paths: &[PathBuf],
    framework: Option<Framework>,
    prefix: &str,
) -> Result<Vec<FrameworkSnapshot>> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for p in entries {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if p.is_dir() {
                if !matches!(name, "node_modules" | "target" | ".git") {
                    walk(&p, out)?;
                }
            } else if name.ends_with(".snap") || name.ends_with(".ambr") {
                out.push(p);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for root in paths {
        let files = if root.is_dir() {
            let mut f = Vec::new();
            walk(root, &mut f)?;
            f
        } else {
            vec![root.clone()]
        };
        for file in files {
            let content = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            let file_name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let Some(fw) = framework.or_else(|| Framework::detect(file_name, &content)) else { continue };
            let entries = adapters::parse(fw, &content).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            let relative = if root.is_dir() { file.strip_prefix(root).unwrap_or(&file) } else { Path::new(file_name) };
            let relative = relative.to_string_lossy();
            for e in entries {
                let name = format!("{prefix}{}", adapters::snapshot_name(&relative, &e.name));
                out.push(FrameworkSnapshot {
                    name,
                    format: e.format,
                    content: e.content.into_bytes(),
                    file: file.clone(),
                });
            }
        }
    }
    Ok(out)
}

/// Whether this runs in CI (a detected provider, or `CI=true`).
pub fn running_in_ci() -> bool {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let provider = crate::ci::detect(&env, &|_| None).provider;
    crate::ci::in_ci(&env, provider)
}

/// Commit, branch, pull request number and ancestor commits, from CI variables or git.
pub fn git_context() -> serde_json::Value {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
    };
    let ci = crate::ci::detect(&env, &|path| std::fs::read_to_string(path).ok());
    let commit = ci.commit.or_else(|| git(&["rev-parse", "HEAD"])).unwrap_or_else(|| "unknown".to_string());
    let branch =
        ci.branch.or_else(|| git(&["rev-parse", "--abbrev-ref", "HEAD"])).unwrap_or_else(|| "unknown".to_string());
    let pr_number = ci.pr_number;
    let base_branch = ci.base_branch;
    let environment = crate::ci::environment(&env, ci.provider, std::env::consts::OS);
    let environment_info = if environment == "ci" {
        json!({
            "provider": ci.provider,
            "job_url": crate::ci::job_url(&env, ci.provider),
            "repository_url": crate::ci::repository_url(&env, ci.provider),
        })
    } else {
        let machine = env("HOSTNAME")
            .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|h| h.trim().to_string()))
            .or_else(|| {
                Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            })
            .filter(|h| !h.is_empty());
        let dirty = git(&["status", "--porcelain", "--untracked-files=no"]).is_some();
        json!({ "user": env("USER").or_else(|| env("USERNAME")), "machine": machine, "dirty": dirty })
    };
    let parents: Vec<String> = git(&["rev-list", "--max-count=100", &format!("{commit}^")])
        .map(|out| out.lines().map(str::to_string).collect())
        .unwrap_or_default();
    json!({
        "commit": commit, "branch": branch, "pr_number": pr_number, "base_branch": base_branch, "parent_commits": parents,
        "environment": environment, "environment_info": environment_info,
    })
}

/// Files to send, as (snapshot name, path), and files left out, as (path, why).
pub type Collected = (Vec<(String, PathBuf)>, Vec<(PathBuf, String)>);

/// Files under the given paths, with snapshot names from their paths (relative to a directory argument, without the
/// extension), and the files in directories that were left out, with why. PDFs, PNG, JPEG and WebP images are sent as
/// themselves; any other file that's text (Markdown, YAML, XML, CSV, SVG, source code...) as a text snapshot. Binary
/// files of other types and hidden files are skipped. A file named on the command line is always sent.
pub fn collect(paths: &[PathBuf], prefix: &str, keep_extension: bool) -> Result<Collected> {
    fn walk(
        dir: &Path,
        root: &Path,
        out: &mut Vec<(String, PathBuf)>,
        skipped: &mut Vec<(PathBuf, String)>,
        prefix: &str,
        keep_extension: bool,
    ) -> Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(&p, root, out, skipped, prefix, keep_extension)?;
            } else if let Some(reason) = skip_reason(&p) {
                skipped.push((p, reason));
            } else {
                let rel = p.strip_prefix(root).unwrap_or(&p);
                let rel = if keep_extension { rel.to_path_buf() } else { rel.with_extension("") };
                out.push((format!("{prefix}{}", rel.display()), p));
            }
        }
        Ok(())
    }
    let (mut out, mut skipped) = (Vec::new(), Vec::new());
    for path in paths {
        if path.is_dir() {
            walk(path, path, &mut out, &mut skipped, prefix, keep_extension)?;
        } else {
            let name = if keep_extension { path.file_name() } else { path.file_stem() };
            let name = name.map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            out.push((format!("{prefix}{name}"), path.clone()));
        }
    }
    Ok((out, skipped))
}

/// Refuse a set of snapshots where two files would be the same snapshot (the same name and platform), before anything
/// is uploaded: names drop the extension, so `welcome.html` and `welcome.txt` are both `welcome`.
///
/// # Errors
/// Names every clash, with both files.
pub fn check_unique(snapshots: &[Snapshot]) -> Result<()> {
    let mut seen: std::collections::HashMap<(&str, &str), &Path> = std::collections::HashMap::new();
    let mut clashes = Vec::new();
    for s in snapshots {
        if let Some(first) = seen.insert((s.name.as_str(), s.platform.as_str()), &s.path)
            && first != s.path
        {
            clashes.push(format!("  {}: {} and {}", s.name, first.display(), s.path.display()));
        }
    }
    if clashes.is_empty() {
        return Ok(());
    }
    bail!(
        "{} {} would be the same snapshot, so nothing was uploaded:\n{}\nNames drop the file's extension. Pass \
         --keep-extension (or `keep_extension: true` on the visualci.yml upload) to keep it in the name, or upload \
         them with different --prefix values.",
        clashes.len(),
        if clashes.len() == 1 { "pair of files" } else { "pairs of files" },
        clashes.join("\n")
    )
}

/// Why a file in a directory isn't sent, or `None` when it is.
fn skip_reason(p: &Path) -> Option<String> {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.starts_with('.') {
        return Some("hidden file".into());
    }
    let ext = p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    if matches!(ext.as_deref(), Some("pdf" | "png" | "jpg" | "jpeg" | "webp")) {
        return None;
    }
    let mut head = vec![0u8; 8192];
    let n = std::fs::File::open(p).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).ok()?;
    looks_binary(&head[..n]).then(|| "binary file: not a PDF, a PNG, JPEG or WebP image, or text".to_string())
}

/// Whether the start of a file is binary: a NUL byte, or bytes that aren't UTF-8 (a character cut off at the end of
/// the sample doesn't count).
fn looks_binary(head: &[u8]) -> bool {
    head.contains(&0) || std::str::from_utf8(head).is_err_and(|e| e.error_len().is_some())
}

/// A storage write worth trying again: too many requests, or the store's own trouble.
fn retryable(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// An API answer worth trying again: too many requests, or a gateway that couldn't reach the server (the request
/// never ran). A 500 is the server's own error: trying again won't help.
fn gateway_retryable(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

/// How long `Retry-After` (in seconds) asks to wait, at most 30 s.
fn retry_after(response: &reqwest::blocking::Response) -> Option<Duration> {
    let seconds: u64 = response.headers().get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(seconds.min(30)))
}

/// 0.5 s, 1 s, 2 s, 4 s, then 8 s between tries.
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(500 * 2u64.pow((attempt - 1).min(4)))
}

/// `wait` and up to half as long again, at random.
fn jitter(wait: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let random = std::collections::hash_map::RandomState::new().build_hasher().finish();
    wait + wait.mul_f64((random % 1000) as f64 / 2000.0)
}

#[cfg(test)]
mod tests {
    /// A storage server for one test: answers each PUT with the next status in `statuses` (then 200), and counts
    /// them.
    fn store(statuses: Vec<u16>) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/blob", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let status = statuses.get(n).copied().unwrap_or(200);
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        (url, seen)
    }

    /// An API server for one test: answers each request with the next status in `statuses`, then 200 with `{}`.
    fn flaky_api(statuses: Vec<u16>) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let status = statuses.get(n).copied().unwrap_or(200);
                let body = if status == 200 { "{}" } else { "no healthy upstream" };
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nretry-after: 0\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (url, seen)
    }

    #[test]
    fn api_calls_try_again_while_a_deploy_has_no_healthy_upstream() {
        let (url, seen) = flaky_api(vec![503, 502, 504, 429]);
        let answer = api_client(&url).post("/api/v1/builds/b1/snapshots", &json!({"snapshots": []})).unwrap();
        assert_eq!(answer, json!({}));
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 5);
    }

    #[test]
    fn api_calls_give_up_after_ten_tries_and_never_retry_a_server_error() {
        let (url, seen) = flaky_api(vec![503; 20]);
        let error = api_client(&url).get("/api/v1/builds/b1").unwrap_err();
        assert!(error.to_string().contains("503"), "{error}");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 10);

        let (url, seen) = flaky_api(vec![500, 500]);
        assert!(api_client(&url).get("/api/v1/builds/b1").is_err());
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    fn client() -> Client {
        Client { api_url: String::new(), token: String::new(), project: None, http: reqwest::blocking::Client::new() }
    }

    /// A VisualCI server for one test: `/api/v1/live/builds/b1` answers what `live` writes (after the status line),
    /// `/api/v1/builds/b1` the build as `polled` says. Counts the requests to each.
    fn api(
        live: fn(&mut std::net::TcpStream),
        polled: Option<bool>,
    ) -> (String, std::sync::Arc<[std::sync::atomic::AtomicUsize; 2]>) {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let counts =
            std::sync::Arc::new([std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0)]);
        let seen = counts.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let seen = seen.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    reader.read_line(&mut first).unwrap();
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" || line.is_empty() {
                            break;
                        }
                    }
                    if first.contains("/api/v1/live/builds/b1") {
                        seen[0].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        live(&mut stream);
                    } else {
                        seen[1].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = build_json(polled);
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                });
            }
        });
        (url, counts)
    }

    use std::io::Write;

    fn build_json(passed: Option<bool>) -> String {
        let state = if passed.is_some() { "completed" } else { "processing" };
        json!({
            "id": "b1", "number": 1, "project": "acme/web", "state": state, "review_state": "unreviewed",
            "conclusion": null, "ci_mode": "wait", "passed": passed, "stats": {}, "error": null,
            "url": "https://app.visualci.test/acme/web/builds/1",
        })
        .to_string()
    }

    fn event_stream_head(stream: &mut std::net::TcpStream) {
        let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n\r\n");
        let _ = stream.flush();
    }

    fn api_client(url: &str) -> Client {
        Client {
            api_url: url.to_string(),
            token: "vci_test".into(),
            project: None,
            http: reqwest::blocking::Client::new(),
        }
    }

    fn quick() -> WaitTiming {
        WaitTiming {
            first_event: Duration::from_millis(300),
            silence: Duration::from_secs(2),
            reconnect: Duration::from_millis(10),
            backstop: Duration::from_secs(60),
            poll_every: Duration::from_millis(50),
        }
    }

    use std::time::Duration;

    #[test]
    fn wait_follows_the_live_stream_until_the_build_is_decided() {
        let (url, counts) = api(
            |s| {
                event_stream_head(s);
                let _ = write!(s, ": keep-alive\n\nevent: snapshot\ndata: {}\n\n", build_json(None));
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(100));
                let _ = write!(s, "event: build\ndata: {}\n\n", build_json(Some(false)));
                let _ = s.flush();
                std::thread::sleep(Duration::from_secs(5));
            },
            None,
        );
        let build = api_client(&url).wait_with("b1", Duration::from_secs(10), quick()).unwrap();
        assert_eq!(build.passed, Some(false), "exit code 1 follows from it");
        assert_eq!(counts[1].load(std::sync::atomic::Ordering::SeqCst), 0, "no polling");
    }

    #[test]
    fn a_wait_that_starts_after_the_build_finished_returns_at_once() {
        let (url, counts) = api(
            |s| {
                event_stream_head(s);
                let _ = write!(s, "event: snapshot\ndata: {}\n\n", build_json(Some(true)));
                let _ = s.flush();
                std::thread::sleep(Duration::from_secs(5));
            },
            None,
        );
        let start = std::time::Instant::now();
        let build = api_client(&url).wait_with("b1", Duration::from_secs(10), WaitTiming::default()).unwrap();
        assert_eq!(build.passed, Some(true));
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        assert_eq!(counts[1].load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn wait_polls_when_the_server_has_no_live_stream() {
        let (url, counts) = api(
            |s| {
                let _ = write!(s, "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            },
            Some(true),
        );
        let build = api_client(&url).wait_with("b1", Duration::from_secs(10), quick()).unwrap();
        assert_eq!(build.passed, Some(true));
        assert_eq!(counts[0].load(std::sync::atomic::Ordering::SeqCst), 1, "one try at the stream");
        assert_eq!(counts[1].load(std::sync::atomic::Ordering::SeqCst), 1, "then a read");
    }

    #[test]
    fn wait_polls_when_a_proxy_holds_the_stream_back() {
        let (url, counts) = api(
            |s| {
                event_stream_head(s);
                // A buffering proxy: the events never arrive
                std::thread::sleep(Duration::from_secs(5));
            },
            Some(true),
        );
        let start = std::time::Instant::now();
        let build = api_client(&url).wait_with("b1", Duration::from_secs(10), quick()).unwrap();
        assert_eq!(build.passed, Some(true));
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        assert_eq!(counts[1].load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn wait_reads_the_build_when_the_stream_only_keeps_alive() {
        let (url, counts) = api(
            |s| {
                event_stream_head(s);
                let _ = write!(s, "event: snapshot\ndata: {}\n\n", build_json(None));
                let _ = s.flush();
                // The server's listener stopped hearing: comments, never the change
                for _ in 0..50 {
                    std::thread::sleep(Duration::from_millis(100));
                    let _ = write!(s, ": keep-alive\n\n");
                    let _ = s.flush();
                }
            },
            Some(true),
        );
        let timing = WaitTiming { backstop: Duration::from_millis(300), ..quick() };
        let start = std::time::Instant::now();
        let build = api_client(&url).wait_with("b1", Duration::from_secs(10), timing).unwrap();
        assert_eq!(build.passed, Some(true));
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        assert_eq!(counts[0].load(std::sync::atomic::Ordering::SeqCst), 1, "still the first stream");
    }

    #[test]
    fn wait_answers_the_undecided_build_at_its_timeout() {
        let (url, counts) = api(
            |s| {
                event_stream_head(s);
                let _ = write!(s, "event: snapshot\ndata: {}\n\n", build_json(None));
                let _ = s.flush();
                std::thread::sleep(Duration::from_secs(5));
            },
            None,
        );
        let build = api_client(&url).wait_with("b1", Duration::from_millis(500), quick()).unwrap();
        assert_eq!(build.passed, None, "exit code 3 follows from it");
        assert_eq!(counts[1].load(std::sync::atomic::Ordering::SeqCst), 1, "a last read at the deadline");
    }

    #[test]
    fn a_refused_upload_is_tried_again() {
        let (url, seen) = store(vec![429, 503]);
        client().put_blob(&url, "image/png", b"png").unwrap();
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn an_upload_refused_six_times_fails() {
        let (url, seen) = store(vec![429; 10]);
        let error = client().put_blob(&url, "image/png", b"png").unwrap_err();
        assert!(error.to_string().contains("429"), "{error}");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 6);
    }

    /// A VisualCI server and its store for one test: `POST /api/v1/builds/b1/snapshots` answers an upload URL for
    /// every snapshot, as the server does for each whose file it lacks (identical files get the same URL), and each
    /// `PUT` to the store is answered with the next status in `statuses` (then 200). Counts the PUTs.
    fn server_and_store(statuses: Vec<u16>) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Read};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let puts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (count, base, statuses) = (puts.clone(), url.clone(), std::sync::Arc::new(statuses));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let (count, base, statuses) = (count.clone(), base.clone(), statuses.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    reader.read_line(&mut first).unwrap();
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = v.trim().parse().unwrap();
                        }
                        if line == "\r\n" || line.is_empty() {
                            break;
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    if first.starts_with("PUT ") {
                        let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let status = statuses.get(n).copied().unwrap_or(200);
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status} X\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        );
                        return;
                    }
                    assert!(first.starts_with("POST /api/v1/builds/b1/snapshots "), "{first}");
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let answers: Vec<_> = request["snapshots"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|s| {
                            json!({
                                "name": s["name"], "platform": s["platform"], "content_type": s["content_type"],
                                // As the server: no upload for a failure, which has no file.
                                "upload_url": s["sha256"].as_str().map(|sha| format!("{base}/blobs/{sha}")),
                            })
                        })
                        .collect();
                    let body = json!({ "snapshots": answers }).to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        (url, puts)
    }

    /// `count` text files with the same content, as snapshots.
    fn identical_files(dir: &std::path::Path, count: usize) -> Vec<Snapshot> {
        std::fs::create_dir_all(dir).unwrap();
        (0..count)
            .map(|i| {
                let path = dir.join(format!("sample-{i:02}.txt"));
                std::fs::write(&path, "the same text in every file\n").unwrap();
                Snapshot {
                    name: format!("sample-{i:02}"),
                    platform: "linux".into(),
                    path,
                    threshold: None,
                    engine: None,
                    format: None,
                    content: None,
                    ignore: None,
                    error: None,
                    kind: None,
                }
            })
            .collect()
    }

    #[test]
    fn identical_files_are_uploaded_once() {
        let dir = std::env::temp_dir().join(format!("visualci-same-{}", std::process::id()));
        let (url, puts) = server_and_store(Vec::new());
        let (registered, uploaded) = api_client(&url).add_snapshots("b1", &identical_files(&dir, 20)).unwrap();
        assert_eq!((registered, uploaded), (20, 1));
        assert_eq!(puts.load(std::sync::atomic::Ordering::SeqCst), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failure_is_sent_with_its_message_and_no_file() {
        let failure = Snapshot {
            name: "invoices/acme".into(),
            platform: String::new(),
            path: PathBuf::from("/no/such/file.pdf"),
            threshold: None,
            engine: None,
            format: None,
            content: None,
            ignore: None,
            error: Some("AttributeError: boom".into()),
            kind: None,
        };
        let (params, bytes) = registration(&failure).unwrap();
        assert_eq!(
            params,
            json!({ "name": "invoices/acme", "platform": "", "kind": "document", "error": "AttributeError: boom" })
        );
        assert!(bytes.is_empty(), "nothing is read or uploaded");
        let (url, puts) = server_and_store(Vec::new());
        let (registered, uploaded) = api_client(&url).add_snapshots("b1", &[failure]).unwrap();
        assert_eq!((registered, uploaded), (1, 0));
        assert_eq!(puts.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn a_failures_kind_comes_from_its_name_unless_given() {
        assert_eq!(failure_kind("home/desktop.PNG", None), "image");
        assert_eq!(failure_kind("api/orders.json", None), "text");
        assert_eq!(failure_kind("invoices/acme", None), "document");
        assert_eq!(failure_kind("invoices/acme.pdf", None), "document");
        assert_eq!(failure_kind("home/desktop", Some("image")), "image");
    }

    #[test]
    fn an_upload_the_store_refuses_once_succeeds_on_a_retry() {
        let dir = std::env::temp_dir().join(format!("visualci-retry-{}", std::process::id()));
        let (url, puts) = server_and_store(vec![429]);
        let (_, uploaded) = api_client(&url).add_snapshots("b1", &identical_files(&dir, 3)).unwrap();
        assert_eq!(uploaded, 1);
        assert_eq!(puts.load(std::sync::atomic::Ordering::SeqCst), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_upload_the_store_keeps_refusing_fails_naming_the_file() {
        let dir = std::env::temp_dir().join(format!("visualci-refused-{}", std::process::id()));
        let (url, puts) = server_and_store(vec![429; 10]);
        let error = api_client(&url).add_snapshots("b1", &identical_files(&dir, 3)).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("sample-00.txt"), "{message}");
        assert!(message.contains("6 times") && message.contains("429"), "{message}");
        assert_eq!(puts.load(std::sync::atomic::Ordering::SeqCst), 6);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_bad_request_is_not_tried_again() {
        let (url, seen) = store(vec![403]);
        assert!(client().put_blob(&url, "image/png", b"png").is_err());
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn parallel_registrations_match_the_sequential_ones() {
        let dir = std::env::temp_dir().join(format!("visualci-par-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let snap = |name: &str, path: std::path::PathBuf, content: Option<Vec<u8>>| Snapshot {
            name: name.into(),
            platform: "linux".into(),
            path,
            threshold: Some(0.1),
            engine: None,
            format: None,
            content,
            ignore: None,
            error: None,
            kind: None,
        };
        let mut snaps = Vec::new();
        for i in 0..40u32 {
            let img = image::RgbaImage::from_fn(64, 48, |x, y| {
                image::Rgba([(x * i) as u8, (y + i) as u8, (x ^ y ^ i) as u8, 255])
            });
            let path = dir.join(format!("shot-{i}.png"));
            img.save(&path).unwrap();
            snaps.push(snap(&format!("shot-{i}"), path, None));
            if i % 7 == 0 {
                let text = dir.join(format!("data-{i}.json"));
                std::fs::write(&text, format!("{{\"i\": {i}}}")).unwrap();
                snaps.push(snap(&format!("data-{i}"), text, None));
                snaps.push(snap(&format!("inline-{i}"), dir.join("x.snap"), Some(format!("v{i}").into_bytes())));
            }
        }
        let sequential: Vec<_> = snaps.iter().map(|s| registration(s).unwrap()).collect();
        let parallel = registrations(&snaps).unwrap();
        assert_eq!(parallel, sequential);
        // Distinct images got distinct hashes, so the order really was checked.
        assert_ne!(parallel[0].0["sha256"], parallel[1].0["sha256"]);
        // Images go by their hash alone, undecoded; texts keep their fingerprint.
        assert!(parallel[0].0.get("fingerprint").is_none(), "{}", parallel[0].0);
        assert!(parallel.iter().any(|(p, _)| p["kind"] == "text" && p["fingerprint"].is_string()));

        // The first failing snapshot's error, as the sequential loop gave.
        snaps.insert(5, snap("missing-a", dir.join("missing-a.png"), None));
        snaps.push(snap("missing-b", dir.join("missing-b.png"), None));
        let err = format!("{:#}", registrations(&snaps).unwrap_err());
        assert!(err.contains("missing-a.png"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_the_mcp_server_from_the_api_url() {
        assert_eq!(super::mcp_url_for("https://api.visualci.com"), "https://mcp.visualci.com/mcp");
        assert_eq!(super::mcp_url_for("https://api.visualci.com/"), "https://mcp.visualci.com/mcp");
        assert_eq!(super::mcp_url_for("http://127.0.0.1:5250"), "http://127.0.0.1:5250/mcp");
    }

    use super::*;

    #[test]
    fn files_that_differ_only_by_extension_clash_unless_extensions_are_kept() {
        let dir = std::env::temp_dir().join(format!("visualci-clash-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("emails")).unwrap();
        std::fs::write(dir.join("emails/welcome.html"), "<p>Hi</p>").unwrap();
        std::fs::write(dir.join("emails/welcome.txt"), "Hi").unwrap();
        let snaps = |keep: bool| -> Vec<Snapshot> {
            collect(std::slice::from_ref(&dir), "e/", keep)
                .unwrap()
                .0
                .into_iter()
                .map(|(name, path)| Snapshot {
                    name,
                    platform: String::new(),
                    path,
                    threshold: None,
                    engine: None,
                    format: None,
                    content: None,
                    ignore: None,
                    error: None,
                    kind: None,
                })
                .collect()
        };
        let err = check_unique(&snaps(false)).unwrap_err().to_string();
        assert!(
            err.contains("e/emails/welcome:") && err.contains("welcome.html") && err.contains("welcome.txt"),
            "{err}"
        );
        assert!(err.contains("--keep-extension"), "{err}");
        let kept = snaps(true);
        check_unique(&kept).unwrap();
        let mut names: Vec<&str> = kept.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["e/emails/welcome.html", "e/emails/welcome.txt"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sends_text_of_any_kind_and_skips_binaries_with_a_reason() {
        let dir = std::env::temp_dir().join(format!("visualci-collect-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/guide.md"), "# Guide\n").unwrap();
        std::fs::write(dir.join("config.yaml"), "a: 1\n").unwrap();
        std::fs::write(dir.join("icon.svg"), "<svg/>").unwrap();
        std::fs::write(dir.join("data.bin"), [0u8, 159, 146, 150]).unwrap();
        std::fs::write(dir.join(".DS_Store"), "x").unwrap();
        std::fs::write(dir.join("utf8.txt"), "caf\u{e9} ✓").unwrap();
        let (sent, skipped) = collect(std::slice::from_ref(&dir), "", false).unwrap();
        let names: Vec<&str> = sent.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["config", "docs/guide", "icon", "utf8"]);
        let reasons: Vec<(String, &str)> =
            skipped.iter().map(|(p, r)| (p.file_name().unwrap().to_string_lossy().into_owned(), r.as_str())).collect();
        assert_eq!(reasons.len(), 2);
        assert!(reasons.iter().any(|(n, r)| n == ".DS_Store" && *r == "hidden file"));
        assert!(reasons.iter().any(|(n, r)| n == "data.bin" && r.starts_with("binary")));
        std::fs::remove_dir_all(&dir).unwrap();
        // A multi-byte character cut off at the end of the sample is still text.
        assert!(!looks_binary(&"✓".as_bytes()[..2]));
    }
}
