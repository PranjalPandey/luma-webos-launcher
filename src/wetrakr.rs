//! WeTrakr Continue Watching and TMDB Trending Today client and background worker.
//! Pairing uses WeTrakr's OAuth device code flow (`POST /oauth/device/code` and
//! `POST /oauth/device/token`) with QR display on the TV. Trending Today uses TMDB
//! with a user-supplied v3 API key or v4 Read Access Token. Tokens are never logged.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub const API_BASE: &str = "https://api.wetrakr.com";
pub const TMDB_API_BASE: &str = "https://api.themoviedb.org/3";
pub const TMDB_IMAGE_BASE: &str = "https://image.tmdb.org/t/p";
pub const DEFAULT_VERIFY_URL: &str = "https://wetrakr.com/activate";
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(300);
pub const TRENDING_REFRESH_INTERVAL: Duration = Duration::from_secs(1800);
pub const SLIDE_INTERVAL: Duration = Duration::from_secs(6);
const MAX_JSON_BYTES: u64 = 512 * 1024;
const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RAW_FALLBACK_BYTES: usize = 256 * 1024;
const POSTER_MAX_W: u32 = 320;
const POSTER_MAX_H: u32 = 480;
const FANART_MAX_W: u32 = 900;
const FANART_MAX_H: u32 = 506;
const ITEMS_CACHE_FILE: &str = "items.json";
const TRENDING_CACHE_FILE: &str = "trending.json";
const USER_AGENT: &str = "LumaNative/2.2";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FeedMode {
    #[default]
    ContinueWatching,
    TrendingToday,
}

impl FeedMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::ContinueWatching => Self::TrendingToday,
            Self::TrendingToday => Self::ContinueWatching,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ContinueWatching => "Continue Watching",
            Self::TrendingToday => "Trending Today",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::ContinueWatching => "Up next",
            Self::TrendingToday => "Trending",
        }
    }

    pub fn source_label(self) -> &'static str {
        match self {
            Self::ContinueWatching => "WeTrakr",
            Self::TrendingToday => "TMDB",
        }
    }

    pub fn refresh_interval(self) -> Duration {
        match self {
            Self::ContinueWatching => REFRESH_INTERVAL,
            Self::TrendingToday => TRENDING_REFRESH_INTERVAL,
        }
    }

    fn cache_file(self) -> &'static str {
        match self {
            Self::ContinueWatching => ITEMS_CACHE_FILE,
            Self::TrendingToday => TRENDING_CACHE_FILE,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct WetrakrPrefs {
    /// OAuth Bearer token; never printed or logged.
    pub access_token: String,
    /// Installed webOS app ID launched on OK (e.g. nuvio-legacy).
    pub target_app: String,
    /// Active content feed displayed on the widget.
    pub mode: FeedMode,
    /// TMDB v3 API key or v4 Read Access Token for Trending Today; never logged.
    pub tmdb_key: String,
}

impl WetrakrPrefs {
    pub fn active_configured(&self) -> bool {
        match self.mode {
            FeedMode::ContinueWatching => !self.access_token.trim().is_empty(),
            FeedMode::TrendingToday => !self.tmdb_key.trim().is_empty(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Item {
    pub key: String,
    pub title: String,
    pub subtitle: String,
    pub poster_url: Option<String>,
    pub fanart_url: Option<String>,
    pub poster_path: Option<String>,
    pub fanart_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    LoadCache { mode: FeedMode },
    BeginPairing,
    CancelPairing,
    Refresh { token: String },
    RefreshTrending { api_key: String },
    Disconnect,
    ClearTrending,
}

#[derive(Clone, Debug)]
pub enum Update {
    Pairing {
        user_code: String,
        verification_url: String,
    },
    Authorized {
        access_token: String,
    },
    PairingFailed(String),
    Unauthorized,
    TmdbUnauthorized,
    Items {
        mode: FeedMode,
        items: Vec<Item>,
    },
    Error {
        mode: FeedMode,
        message: String,
    },
}

pub struct Service {
    sender: Mutex<mpsc::Sender<Command>>,
    receiver: Mutex<mpsc::Receiver<Update>>,
    cancel_pair: Arc<AtomicBool>,
}

impl Service {
    pub fn new(cache_dir: PathBuf) -> Self {
        let (sender, inbox) = mpsc::channel::<Command>();
        let (outbox, receiver) = mpsc::channel::<Update>();
        let cancel_pair = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel_pair);
        let _ = thread::Builder::new()
            .name("luma-wetrakr".into())
            .spawn(move || worker(inbox, outbox, cache_dir, cancel_worker));
        Self {
            sender: Mutex::new(sender),
            receiver: Mutex::new(receiver),
            cancel_pair,
        }
    }

    pub fn send(&self, command: Command) {
        if matches!(command, Command::CancelPairing | Command::Disconnect) {
            self.cancel_pair.store(true, Ordering::Relaxed);
        }
        if let Ok(sender) = self.sender.lock() {
            let _ = sender.send(command);
        }
    }

    pub fn try_recv(&self) -> Option<Update> {
        self.receiver.lock().ok()?.try_recv().ok()
    }
}

fn build_agent(timeout_secs: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .max_redirects(2)
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .new_agent()
}

fn read_json_response(mut response: ureq::http::Response<ureq::Body>) -> Option<(u16, Value)> {
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_JSON_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let value = serde_json::from_slice(&bytes).ok()?;
    Some((status, value))
}

fn worker(
    inbox: mpsc::Receiver<Command>,
    outbox: mpsc::Sender<Update>,
    cache_dir: PathBuf,
    cancel_pair: Arc<AtomicBool>,
) {
    let agent = build_agent(12);
    while let Ok(command) = inbox.recv() {
        match command {
            Command::LoadCache { mode } => {
                let cached = load_cached_items(&cache_dir, mode);
                if !cached.is_empty() {
                    let _ = outbox.send(Update::Items {
                        mode,
                        items: cached,
                    });
                }
            }
            Command::CancelPairing => {
                cancel_pair.store(true, Ordering::Relaxed);
            }
            Command::Disconnect => {
                cancel_pair.store(true, Ordering::Relaxed);
                let _ = fs::remove_file(cache_dir.join(ITEMS_CACHE_FILE));
                prune_cache(&cache_dir);
            }
            Command::ClearTrending => {
                let _ = fs::remove_file(cache_dir.join(TRENDING_CACHE_FILE));
                prune_cache(&cache_dir);
            }
            Command::BeginPairing => {
                cancel_pair.store(false, Ordering::Relaxed);
                run_pairing(&agent, &outbox, &cancel_pair);
            }
            Command::Refresh { token } => {
                if token.trim().is_empty() {
                    continue;
                }
                let mode = FeedMode::ContinueWatching;
                match fetch_next_episodes(&agent, &token, &cache_dir, &outbox) {
                    FetchResult::Ok(items) => {
                        save_cached_items(&cache_dir, mode, &items);
                        prune_cache(&cache_dir);
                        let _ = outbox.send(Update::Items { mode, items });
                    }
                    FetchResult::Unauthorized => {
                        let _ = fs::remove_file(cache_dir.join(ITEMS_CACHE_FILE));
                        prune_cache(&cache_dir);
                        let _ = outbox.send(Update::Unauthorized);
                    }
                    FetchResult::Err(message) => {
                        let _ = outbox.send(Update::Error { mode, message });
                    }
                }
            }
            Command::RefreshTrending { api_key } => {
                if api_key.trim().is_empty() {
                    continue;
                }
                let mode = FeedMode::TrendingToday;
                match fetch_trending(&agent, &api_key, &cache_dir, &outbox) {
                    FetchResult::Ok(items) => {
                        save_cached_items(&cache_dir, mode, &items);
                        prune_cache(&cache_dir);
                        let _ = outbox.send(Update::Items { mode, items });
                    }
                    FetchResult::Unauthorized => {
                        let _ = fs::remove_file(cache_dir.join(TRENDING_CACHE_FILE));
                        prune_cache(&cache_dir);
                        let _ = outbox.send(Update::TmdbUnauthorized);
                    }
                    FetchResult::Err(message) => {
                        let _ = outbox.send(Update::Error { mode, message });
                    }
                }
            }
        }
    }
}

enum FetchResult {
    Ok(Vec<Item>),
    Unauthorized,
    Err(String),
}

fn run_pairing(agent: &ureq::Agent, outbox: &mpsc::Sender<Update>, cancel: &AtomicBool) {
    let code_url = format!("{API_BASE}/oauth/device/code");
    let response = agent
        .post(&code_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .send("{}");
    let Ok(response) = response else {
        let _ = outbox.send(Update::PairingFailed("Could not reach WeTrakr".into()));
        return;
    };
    let Some((status, data)) = read_json_response(response) else {
        let _ = outbox.send(Update::PairingFailed(
            "Invalid response from WeTrakr".into(),
        ));
        return;
    };
    if !(200..300).contains(&status) {
        let _ = outbox.send(Update::PairingFailed(format!(
            "WeTrakr returned HTTP {status}"
        )));
        return;
    }
    let Some(device_code) = data
        .get("device_code")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
    else {
        let _ = outbox.send(Update::PairingFailed("Missing device code".into()));
        return;
    };
    let user_code = data
        .get("user_code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let verification_url = data
        .get("verification_url")
        .or_else(|| data.get("verification_uri_complete"))
        .or_else(|| data.get("verification_uri"))
        .and_then(Value::as_str)
        .filter(|url| url.starts_with("https://"))
        .unwrap_or(DEFAULT_VERIFY_URL)
        .to_owned();
    let interval_secs = data.get("interval").and_then(Value::as_u64).unwrap_or(5);
    let expires_in = data
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(600);
    let _ = outbox.send(Update::Pairing {
        user_code,
        verification_url,
    });

    let token_url = format!("{API_BASE}/oauth/device/token");
    let deadline = Instant::now() + Duration::from_secs(expires_in.clamp(60, 900));
    let mut interval = Duration::from_secs(interval_secs.clamp(5, 30));
    while Instant::now() < deadline {
        // Sleep in small steps so CancelPairing reacts immediately.
        let step_end = Instant::now() + interval;
        while Instant::now() < step_end {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(250));
        }
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let body = json!({ "device_code": device_code }).to_string();
        let Ok(response) = agent
            .post(&token_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("User-Agent", USER_AGENT)
            .send(body)
        else {
            continue;
        };
        let Some((status, payload)) = read_json_response(response) else {
            continue;
        };
        if (200..300).contains(&status)
            && let Some(token) = payload
                .get("access_token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            let _ = outbox.send(Update::Authorized {
                access_token: token.to_owned(),
            });
            return;
        }
        match payload.get("error").and_then(Value::as_str) {
            Some("authorization_pending") | None => {}
            Some("slow_down") => {
                interval = (interval + Duration::from_secs(5)).min(Duration::from_secs(30));
            }
            Some("expired_token") => {
                let _ = outbox.send(Update::PairingFailed("Pairing code expired".into()));
                return;
            }
            Some("access_denied") => {
                let _ = outbox.send(Update::PairingFailed("Authorization declined".into()));
                return;
            }
            Some(other) => {
                let _ = outbox.send(Update::PairingFailed(format!("Pairing failed: {other}")));
                return;
            }
        }
    }
    let _ = outbox.send(Update::PairingFailed("Pairing code expired".into()));
}

fn fetch_next_episodes(
    agent: &ureq::Agent,
    token: &str,
    cache_dir: &Path,
    outbox: &mpsc::Sender<Update>,
) -> FetchResult {
    let url = format!("{API_BASE}/integrations/kodi/next-episodes?limit=20");
    let response = match agent
        .get(&url)
        .header("Accept", "application/json")
        .header("Authorization", &format!("Bearer {token}"))
        .header("User-Agent", USER_AGENT)
        .call()
    {
        Ok(response) => response,
        Err(_) => return FetchResult::Err("Could not reach WeTrakr".into()),
    };
    let Some((status, value)) = read_json_response(response) else {
        return FetchResult::Err("Invalid WeTrakr response".into());
    };
    if status == 401 || status == 403 {
        return FetchResult::Unauthorized;
    }
    if !(200..300).contains(&status) {
        return FetchResult::Err(format!("WeTrakr returned HTTP {status}"));
    }
    let mut items = parse_next_episodes(&value);
    cache_items_progressively(
        agent,
        cache_dir,
        outbox,
        FeedMode::ContinueWatching,
        &mut items,
    );
    FetchResult::Ok(items)
}

fn is_bearer_token(key: &str) -> bool {
    let trimmed = key.trim();
    trimmed.starts_with("eyJ") || trimmed.len() > 45
}

fn tmdb_trending_request(
    agent: &ureq::Agent,
    api_key: &str,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let key = api_key.trim();
    let (url, bearer) = if is_bearer_token(key) {
        (
            format!("{TMDB_API_BASE}/trending/all/day?language=en-US"),
            Some(key),
        )
    } else {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("api_key", key);
        query.append_pair("language", "en-US");
        (
            format!("{TMDB_API_BASE}/trending/all/day?{}", query.finish()),
            None,
        )
    };
    let mut request = agent
        .get(&url)
        .header("Accept", "application/json")
        .header("User-Agent", USER_AGENT);
    if let Some(token) = bearer {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    request
        .call()
        .map_err(|_| "Could not reach TMDB".to_owned())
}

/// Validate a TMDB v3 API key or v4 Read Access Token submitted from the phone form.
pub fn validate_tmdb_key(raw: &str) -> Result<String, String> {
    let key = raw.trim();
    if key.is_empty() {
        return Err("Paste your TMDB API key or Read Access Token.".into());
    }
    if key.len() > 600 || key.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return Err("That does not look like a valid TMDB key.".into());
    }
    let agent = build_agent(10);
    let response = tmdb_trending_request(&agent, key)?;
    let status = response.status().as_u16();
    if status == 401 || status == 403 {
        return Err("TMDB rejected that key.".into());
    }
    if !(200..300).contains(&status) {
        return Err(format!("TMDB returned HTTP {status}."));
    }
    Ok(key.to_owned())
}

fn fetch_trending(
    agent: &ureq::Agent,
    api_key: &str,
    cache_dir: &Path,
    outbox: &mpsc::Sender<Update>,
) -> FetchResult {
    let response = match tmdb_trending_request(agent, api_key) {
        Ok(response) => response,
        Err(message) => return FetchResult::Err(message),
    };
    let Some((status, value)) = read_json_response(response) else {
        return FetchResult::Err("Invalid TMDB response".into());
    };
    if status == 401 || status == 403 {
        return FetchResult::Unauthorized;
    }
    if !(200..300).contains(&status) {
        return FetchResult::Err(format!("TMDB returned HTTP {status}"));
    }
    let mut items = parse_tmdb_trending(&value);
    cache_items_progressively(
        agent,
        cache_dir,
        outbox,
        FeedMode::TrendingToday,
        &mut items,
    );
    FetchResult::Ok(items)
}

fn cache_items_progressively(
    agent: &ureq::Agent,
    cache_dir: &Path,
    outbox: &mpsc::Sender<Update>,
    mode: FeedMode,
    items: &mut [Item],
) {
    if items.is_empty() {
        return;
    }
    let _ = fs::create_dir_all(cache_dir);
    // Attach already-cached local thumbnails immediately so UI updates fast.
    for item in items.iter_mut() {
        if let Some(url) = item.poster_url.as_deref() {
            let sized = optimize_image_url(url, POSTER_MAX_W);
            let path = cache_dir.join(cache_filename("p2", &sized));
            if path.exists() {
                item.poster_path = Some(path.to_string_lossy().into_owned());
            }
        }
        if let Some(url) = item.fanart_url.as_deref() {
            let sized = optimize_image_url(url, FANART_MAX_W);
            let path = cache_dir.join(cache_filename("f2", &sized));
            if path.exists() {
                item.fanart_path = Some(path.to_string_lossy().into_owned());
            }
        }
    }
    let _ = outbox.send(Update::Items {
        mode,
        items: items.to_vec(),
    });

    // Fetch and downscale missing artwork progressively (first card first).
    let mut newly_cached = 0usize;
    for idx in 0..items.len() {
        let mut changed = false;
        if items[idx].poster_path.is_none()
            && let Some(url) = items[idx].poster_url.clone()
        {
            let sized = optimize_image_url(&url, POSTER_MAX_W);
            items[idx].poster_path =
                cache_image(agent, cache_dir, "p2", &sized, POSTER_MAX_W, POSTER_MAX_H);
            changed |= items[idx].poster_path.is_some();
        }
        if items[idx].fanart_path.is_none()
            && let Some(url) = items[idx].fanart_url.clone()
        {
            let sized = optimize_image_url(&url, FANART_MAX_W);
            items[idx].fanart_path =
                cache_image(agent, cache_dir, "f2", &sized, FANART_MAX_W, FANART_MAX_H);
            changed |= items[idx].fanart_path.is_some();
        }
        if changed {
            newly_cached += 1;
            if idx == 0 || newly_cached.is_multiple_of(3) {
                let _ = outbox.send(Update::Items {
                    mode,
                    items: items.to_vec(),
                });
            }
        }
    }
}

/// Pure JSON parser for TMDB `GET /3/trending/all/day`.
pub fn parse_tmdb_trending(value: &Value) -> Vec<Item> {
    let Some(entries) = value.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries {
        if out.len() >= 20 {
            break;
        }
        let media_type = entry
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("movie");
        if media_type == "person" {
            continue;
        }
        let Some(title) = entry
            .get("title")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let kind = if media_type == "tv" { "TV" } else { "Movie" };
        let year = entry
            .get("release_date")
            .or_else(|| entry.get("first_air_date"))
            .and_then(Value::as_str)
            .and_then(|d| d.get(..4))
            .filter(|y| y.len() == 4 && y.bytes().all(|b| b.is_ascii_digit()));
        let rating = entry
            .get("vote_average")
            .and_then(Value::as_f64)
            .filter(|v| *v > 0.1)
            .map(|v| format!("{v:.1}"));
        let mut parts = vec![kind.to_owned()];
        if let Some(y) = year {
            parts.push(y.to_owned());
        }
        if let Some(r) = rating {
            parts.push(format!("{r}/10"));
        }
        let poster_url = entry
            .get("poster_path")
            .and_then(Value::as_str)
            .filter(|p| p.starts_with('/') && !p.contains(['\n', '\r', '\0']))
            .map(|p| format!("{TMDB_IMAGE_BASE}/w342{p}"));
        let fanart_url = entry
            .get("backdrop_path")
            .and_then(Value::as_str)
            .filter(|p| p.starts_with('/') && !p.contains(['\n', '\r', '\0']))
            .map(|p| format!("{TMDB_IMAGE_BASE}/w780{p}"));
        let id = entry
            .get("id")
            .and_then(Value::as_u64)
            .map_or_else(|| title.to_lowercase(), |n| n.to_string());
        out.push(Item {
            key: format!("tmdb-{media_type}-{id}"),
            title: title.to_owned(),
            subtitle: parts.join(" · "),
            poster_url,
            fanart_url,
            poster_path: None,
            fanart_path: None,
        });
    }
    out
}

/// Pure JSON parser for `GET /integrations/kodi/next-episodes`.
pub fn parse_next_episodes(value: &Value) -> Vec<Item> {
    let Some(entries) = value.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.iter().take(20) {
        let show = entry.get("show");
        let ep = entry.get("episode");
        let Some(title) = show
            .and_then(|s| s.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let season = ep
            .and_then(|e| e.get("season"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let number = ep
            .and_then(|e| e.get("number"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let ep_title = ep
            .and_then(|e| e.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let subtitle = match (season > 0 || number > 0, ep_title.is_empty()) {
            (true, false) => format!("S{season} E{number} · {ep_title}"),
            (true, true) => format!("S{season} E{number}"),
            (false, false) => ep_title.to_owned(),
            (false, true) => "Up next".to_owned(),
        };
        let poster_url = clean_image_url(show.and_then(|s| s.get("poster")));
        let fanart_url = clean_image_url(show.and_then(|s| s.get("fanart")))
            .or_else(|| clean_image_url(ep.and_then(|e| e.get("thumb"))));
        let id = show
            .and_then(|s| s.get("ids"))
            .and_then(|ids| {
                ids.get("tmdb")
                    .or_else(|| ids.get("imdb"))
                    .or_else(|| ids.get("tvdb"))
            })
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .unwrap_or_else(|| title.to_lowercase());
        out.push(Item {
            key: format!("{id}-s{season}-e{number}"),
            title: title.to_owned(),
            subtitle,
            poster_url,
            fanart_url,
            poster_path: None,
            fanart_path: None,
        });
    }
    out
}

fn clean_image_url(value: Option<&Value>) -> Option<String> {
    let url = value?.as_str()?.trim();
    if url.starts_with("https://") && url.len() <= 600 && !url.contains(['\n', '\r', '\0']) {
        Some(url.to_owned())
    } else {
        None
    }
}

/// Downsize TMDB image URLs before download so the TV never fetches `original`.
pub fn optimize_image_url(url: &str, max_width: u32) -> String {
    const TMDB: &str = "https://image.tmdb.org/t/p/";
    let Some(rest) = url.strip_prefix(TMDB) else {
        return url.to_owned();
    };
    let Some((_size, tail)) = rest.split_once('/') else {
        return url.to_owned();
    };
    let target = if max_width <= 360 { "w342" } else { "w780" };
    format!("{TMDB}{target}/{tail}")
}

fn cache_filename(prefix: &str, url: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    let hash = hasher.finish();
    format!("{prefix}-{hash:016x}.jpg")
}

fn encode_resized_jpeg(bytes: &[u8], max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let resized = if decoded.width() > max_w || decoded.height() > max_h {
        decoded.thumbnail(max_w, max_h)
    } else {
        decoded
    };
    let rgb = resized.to_rgb8();
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82);
    encoder.encode_image(&rgb).ok()?;
    Some(out)
}

fn cache_image(
    agent: &ureq::Agent,
    cache_dir: &Path,
    prefix: &str,
    url: &str,
    max_w: u32,
    max_h: u32,
) -> Option<String> {
    let dest = cache_dir.join(cache_filename(prefix, url));
    if dest.exists() {
        return Some(dest.to_string_lossy().into_owned());
    }
    let mut response = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .call()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_IMAGE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    let saved = match encode_resized_jpeg(&bytes, max_w, max_h) {
        Some(resized) => resized,
        None if bytes.len() <= MAX_RAW_FALLBACK_BYTES => bytes,
        None => return None,
    };
    let tmp = dest.with_extension("tmp");
    if fs::write(&tmp, &saved).is_ok() && fs::rename(&tmp, &dest).is_ok() {
        return Some(dest.to_string_lossy().into_owned());
    }
    let _ = fs::remove_file(&tmp);
    None
}

fn load_cached_items(cache_dir: &Path, mode: FeedMode) -> Vec<Item> {
    let Ok(bytes) = fs::read(cache_dir.join(mode.cache_file())) else {
        return Vec::new();
    };
    let Ok(mut items) = serde_json::from_slice::<Vec<Item>>(&bytes) else {
        return Vec::new();
    };
    for item in &mut items {
        if item
            .poster_path
            .as_deref()
            .is_some_and(|p| !Path::new(p).exists())
        {
            item.poster_path = None;
        }
        if item
            .fanart_path
            .as_deref()
            .is_some_and(|p| !Path::new(p).exists())
        {
            item.fanart_path = None;
        }
    }
    items
}

fn save_cached_items(cache_dir: &Path, mode: FeedMode, items: &[Item]) {
    let _ = fs::create_dir_all(cache_dir);
    let path = cache_dir.join(mode.cache_file());
    let tmp = path.with_extension("tmp");
    if let Ok(bytes) = serde_json::to_vec(items)
        && fs::write(&tmp, bytes).is_ok()
    {
        let _ = fs::rename(&tmp, &path);
    }
}

/// Remove stale or oversized cache files while keeping both feeds warm on disk.
fn prune_cache(cache_dir: &Path) {
    let mut keep = HashSet::new();
    keep.insert(ITEMS_CACHE_FILE.to_owned());
    keep.insert(TRENDING_CACHE_FILE.to_owned());
    for mode in [FeedMode::ContinueWatching, FeedMode::TrendingToday] {
        for item in load_cached_items(cache_dir, mode) {
            for p in [&item.poster_path, &item.fanart_path].into_iter().flatten() {
                if let Some(name) = Path::new(p).file_name().and_then(|n| n.to_str()) {
                    keep.insert(name.to_owned());
                }
            }
        }
    }
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str().is_some_and(|n| !keep.contains(n)) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_next_episodes_items_and_filters_unsafe_urls() {
        let sample = json!({
            "items": [
                {
                    "show": {
                        "title": "Severance",
                        "ids": { "tmdb": 95396, "imdb": "tt11280740" },
                        "poster": "https://image.tmdb.org/t/p/w500/poster.jpg",
                        "fanart": "https://image.tmdb.org/t/p/w1280/fanart.jpg"
                    },
                    "episode": {
                        "season": 2,
                        "number": 4,
                        "title": "Woe's Hollow",
                        "thumb": "https://image.tmdb.org/t/p/w500/ep.jpg"
                    }
                },
                {
                    "show": {
                        "title": "Dark",
                        "ids": { "imdb": "tt5753856" },
                        "poster": "http://insecure.example/poster.jpg"
                    },
                    "episode": {
                        "season": 1,
                        "number": 2,
                        "title": "",
                        "thumb": "https://image.tmdb.org/t/p/w500/dark.jpg"
                    }
                }
            ]
        });
        let items = parse_next_episodes(&sample);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].key, "95396-s2-e4");
        assert_eq!(items[0].title, "Severance");
        assert_eq!(items[0].subtitle, "S2 E4 · Woe's Hollow");
        assert_eq!(
            items[0].poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/poster.jpg")
        );
        assert_eq!(
            items[0].fanart_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w1280/fanart.jpg")
        );
        assert_eq!(items[1].key, "tt5753856-s1-e2");
        assert_eq!(items[1].subtitle, "S1 E2");
        assert!(items[1].poster_url.is_none());
        assert_eq!(
            items[1].fanart_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/dark.jpg")
        );
    }

    #[test]
    fn cache_filenames_and_tmdb_sizing_reduce_payload() {
        assert_eq!(
            optimize_image_url("https://image.tmdb.org/t/p/original/abc.jpg", POSTER_MAX_W),
            "https://image.tmdb.org/t/p/w342/abc.jpg"
        );
        assert_eq!(
            optimize_image_url("https://image.tmdb.org/t/p/w1280/xyz.jpg", FANART_MAX_W),
            "https://image.tmdb.org/t/p/w780/xyz.jpg"
        );
        assert_eq!(
            optimize_image_url("https://other.example/img.png", POSTER_MAX_W),
            "https://other.example/img.png"
        );
        assert!(cache_filename("p2", "https://example.com/a.png").starts_with("p2-"));
        assert!(cache_filename("f2", "https://example.com/b.jpg").ends_with(".jpg"));
    }

    #[test]
    fn parses_tmdb_trending_and_skips_people() {
        let sample = json!({
            "results": [
                {
                    "id": 101,
                    "media_type": "movie",
                    "title": "Dune",
                    "release_date": "2026-03-14",
                    "vote_average": 8.42,
                    "poster_path": "/dune.jpg",
                    "backdrop_path": "/dune-bg.jpg"
                },
                {
                    "id": 202,
                    "media_type": "person",
                    "name": "Actor Name"
                },
                {
                    "id": 303,
                    "media_type": "tv",
                    "name": "Severance",
                    "first_air_date": "2022-02-18",
                    "vote_average": 8.7,
                    "poster_path": "/sev.jpg"
                }
            ]
        });
        let items = parse_tmdb_trending(&sample);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].key, "tmdb-movie-101");
        assert_eq!(items[0].title, "Dune");
        assert_eq!(items[0].subtitle, "Movie · 2026 · 8.4/10");
        assert_eq!(
            items[0].poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w342/dune.jpg")
        );
        assert_eq!(
            items[0].fanart_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w780/dune-bg.jpg")
        );
        assert_eq!(items[1].key, "tmdb-tv-303");
        assert_eq!(items[1].subtitle, "TV · 2022 · 8.7/10");
        assert!(is_bearer_token("eyJhbGciOiJIUzI1NiJ9.token"));
        assert!(!is_bearer_token("0123456789abcdef0123456789abcdef"));
    }
}
