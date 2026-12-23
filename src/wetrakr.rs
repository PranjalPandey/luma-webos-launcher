//! WeTrakr Continue Watching / Next Episodes client and background worker.
//! Pairing uses WeTrakr's OAuth device code flow (`POST /oauth/device/code` and
//! `POST /oauth/device/token`) with QR display on the TV. Tokens are never logged.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        Mutex, mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub const API_BASE: &str = "https://api.wetrakr.com";
pub const DEFAULT_VERIFY_URL: &str = "https://wetrakr.com/activate";
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(300);
pub const SLIDE_INTERVAL: Duration = Duration::from_secs(6);
const MAX_JSON_BYTES: u64 = 512 * 1024;
const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;
const USER_AGENT: &str = "LumaNative/2.2";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct WetrakrPrefs {
    /// OAuth Bearer token; never printed or logged.
    pub access_token: String,
    /// Installed webOS app ID launched on OK (e.g. nuvio-legacy).
    pub target_app: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    BeginPairing,
    CancelPairing,
    Refresh { token: String },
    Disconnect,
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
    Items(Vec<Item>),
    Error(String),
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
            Command::CancelPairing | Command::Disconnect => {
                cancel_pair.store(true, Ordering::Relaxed);
            }
            Command::BeginPairing => {
                cancel_pair.store(false, Ordering::Relaxed);
                run_pairing(&agent, &outbox, &cancel_pair);
            }
            Command::Refresh { token } => {
                if token.trim().is_empty() {
                    continue;
                }
                match fetch_next_episodes(&agent, &token, &cache_dir) {
                    FetchResult::Ok(items) => {
                        let _ = outbox.send(Update::Items(items));
                    }
                    FetchResult::Unauthorized => {
                        let _ = outbox.send(Update::Unauthorized);
                    }
                    FetchResult::Err(message) => {
                        let _ = outbox.send(Update::Error(message));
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

fn fetch_next_episodes(agent: &ureq::Agent, token: &str, cache_dir: &Path) -> FetchResult {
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
    if !items.is_empty() {
        let _ = fs::create_dir_all(cache_dir);
        for item in &mut items {
            if let Some(url) = item.poster_url.as_deref() {
                item.poster_path = cache_image(agent, cache_dir, url);
            }
            if let Some(url) = item.fanart_url.as_deref() {
                item.fanart_path = cache_image(agent, cache_dir, url);
            }
        }
    }
    FetchResult::Ok(items)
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

fn cache_filename(url: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    let hash = hasher.finish();
    let lower = url.to_ascii_lowercase();
    let ext = if lower.contains(".png") {
        "png"
    } else if lower.contains(".webp") {
        "webp"
    } else {
        "jpg"
    };
    format!("{hash:016x}.{ext}")
}

fn cache_image(agent: &ureq::Agent, cache_dir: &Path, url: &str) -> Option<String> {
    let dest = cache_dir.join(cache_filename(url));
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
    let tmp = dest.with_extension("tmp");
    if fs::write(&tmp, &bytes).is_ok() && fs::rename(&tmp, &dest).is_ok() {
        return Some(dest.to_string_lossy().into_owned());
    }
    let _ = fs::remove_file(&tmp);
    None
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
    fn cache_filenames_preserve_supported_extensions() {
        assert!(cache_filename("https://example.com/a.png").ends_with(".png"));
        assert!(cache_filename("https://example.com/b.webp?x=1").ends_with(".webp"));
        assert!(cache_filename("https://example.com/c.jpg").ends_with(".jpg"));
    }
}
