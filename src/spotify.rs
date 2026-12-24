//! Spotify Connect Now Playing client and background worker for S and M widgets.
//! Uses OAuth PKCE (no client_secret on the TV) via a one-time LAN phone form.
//! Falls back from live playback to last played, then a Liked Song. Tokens are never logged.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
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
use url::form_urlencoded;

pub const ACCOUNTS_BASE: &str = "https://accounts.spotify.com";
pub const API_BASE: &str = "https://api.spotify.com/v1";
pub const REDIRECT_URI: &str = "http://127.0.0.1:8888/callback";
pub const SCOPES: &str = "user-read-currently-playing user-read-recently-played \
user-library-read user-modify-playback-state";
pub const POLL_INTERVAL: Duration = Duration::from_secs(8);
pub const FALLBACK_REFRESH: Duration = Duration::from_secs(300);
const COVER_MAX: u32 = 300;
const MAX_JSON_BYTES: u64 = 512 * 1024;
const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;
const USER_AGENT: &str = "LumaNative/2.2";
const TRACK_CACHE_FILE: &str = "track.json";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SpotifyPrefs {
    pub client_id: String,
    /// OAuth refresh token; never printed or logged.
    pub refresh_token: String,
}

impl SpotifyPrefs {
    pub fn configured(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.refresh_token.trim().is_empty()
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Playing,
    Paused,
    #[default]
    Recent,
    Liked,
}

impl Source {
    pub fn pill_label(self) -> &'static str {
        match self {
            Self::Playing | Self::Paused => "Spotify",
            Self::Recent => "Recent",
            Self::Liked => "Liked",
        }
    }

    pub fn is_live(self) -> bool {
        matches!(self, Self::Playing | Self::Paused)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Track {
    pub id: String,
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub device: String,
    pub source: Source,
    pub progress_ms: u64,
    pub duration_ms: u64,
    pub cover_url: Option<String>,
    pub cover_path: Option<String>,
}

impl Track {
    pub fn status_line(&self) -> String {
        match self.source {
            Source::Playing if !self.device.is_empty() => format!("Playing on {}", self.device),
            Source::Playing => "Playing".into(),
            Source::Paused if !self.device.is_empty() => format!("Paused on {}", self.device),
            Source::Paused => "Paused".into(),
            Source::Recent => "Last played".into(),
            Source::Liked => "From Liked Songs".into(),
        }
    }

    pub fn artist_album(&self) -> String {
        if self.album.is_empty() {
            self.artist.clone()
        } else if self.artist.is_empty() {
            self.album.clone()
        } else {
            format!("{} · {}", self.artist, self.album)
        }
    }
}

pub fn format_ms(ms: u64) -> String {
    let total = ms / 1000;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Generate a PKCE `(verifier, challenge)` pair for Spotify OAuth.
pub fn pkce_pair() -> (String, String) {
    let mut bytes = [0u8; 48];
    OsRng.fill_bytes(&mut bytes);
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let hash = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(hash);
    (verifier, challenge)
}

pub fn authorize_url(client_id: &str, challenge: &str) -> String {
    let mut q = form_urlencoded::Serializer::new(String::new());
    q.append_pair("client_id", client_id.trim());
    q.append_pair("response_type", "code");
    q.append_pair("redirect_uri", REDIRECT_URI);
    q.append_pair("code_challenge_method", "S256");
    q.append_pair("code_challenge", challenge);
    q.append_pair("scope", SCOPES);
    format!("{ACCOUNTS_BASE}/authorize?{}", q.finish())
}

/// Extract `?code=...` from a pasted redirect URL or bare authorization code.
pub fn extract_code(input: &str) -> Option<String> {
    let trimmed = input.trim();
    let query = trimmed.split_once('?')?.1;
    let query = query.split('#').next().unwrap_or(query);
    for (k, v) in form_urlencoded::parse(query.as_bytes()) {
        if k == "code" && !v.trim().is_empty() {
            return Some(v.trim().to_owned());
        }
    }
    None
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

fn read_json(mut response: ureq::http::Response<ureq::Body>) -> Option<(u16, Value)> {
    let status = response.status().as_u16();
    if status == 204 {
        return Some((status, Value::Null));
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_JSON_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() {
        return Some((status, Value::Null));
    }
    let value = serde_json::from_slice(&bytes).ok()?;
    Some((status, value))
}

fn post_token(
    agent: &ureq::Agent,
    pairs: &[(&str, &str)],
) -> Result<(String, Option<String>), u16> {
    let mut ser = form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    let body = ser.finish();
    let response = agent
        .post(&format!("{ACCOUNTS_BASE}/api/token"))
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("User-Agent", USER_AGENT)
        .send(body)
        .map_err(|_| 0u16)?;
    let Some((status, value)) = read_json(response) else {
        return Err(0);
    };
    if !(200..300).contains(&status) {
        return Err(status);
    }
    let access = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(0u16)?
        .to_owned();
    let refresh = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok((access, refresh))
}

/// Validate the phone form submission: either exchange a callback URL containing `?code=...`
/// with PKCE, or verify a pasted refresh token directly.
pub fn submit_phone_form(
    client_id_raw: &str,
    secret_raw: &str,
    verifier: &str,
    challenge: &str,
) -> Result<SpotifyPrefs, String> {
    let client_id = client_id_raw.trim();
    if client_id.is_empty() || client_id.contains(char::is_whitespace) {
        return Err("Paste your Spotify Client ID first.".into());
    }
    let secret = secret_raw.trim();
    if secret.is_empty() {
        let auth = authorize_url(client_id, challenge);
        return Err(format!(
            "Open this URL on your phone, approve, then paste the redirected address here: {auth}"
        ));
    }
    let agent = build_agent(12);
    if let Some(code) = extract_code(secret) {
        let (_access, refresh) = post_token(
            &agent,
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", REDIRECT_URI),
                ("client_id", client_id),
                ("code_verifier", verifier),
            ],
        )
        .map_err(|status| match status {
            0 => "Could not reach Spotify.".to_owned(),
            _ => format!("Spotify rejected that code (HTTP {status})."),
        })?;
        let refresh_token =
            refresh.ok_or_else(|| "Spotify did not return a refresh token.".to_owned())?;
        return Ok(SpotifyPrefs {
            client_id: client_id.to_owned(),
            refresh_token,
        });
    }
    let (_access, rotated) = post_token(
        &agent,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", secret),
            ("client_id", client_id),
        ],
    )
    .map_err(|status| match status {
        0 => "Could not reach Spotify.".to_owned(),
        _ => format!("Spotify rejected that token (HTTP {status})."),
    })?;
    Ok(SpotifyPrefs {
        client_id: client_id.to_owned(),
        refresh_token: rotated.unwrap_or_else(|| secret.to_owned()),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    LoadCache,
    Poll {
        client_id: String,
        refresh_token: String,
    },
    TogglePlay {
        client_id: String,
        refresh_token: String,
        uri: Option<String>,
        playing: bool,
    },
    Next {
        client_id: String,
        refresh_token: String,
    },
    Previous {
        client_id: String,
        refresh_token: String,
    },
    Disconnect,
}

#[derive(Clone, Debug)]
pub enum Update {
    Track(Track),
    TokenRotated(String),
    NoActiveDevice,
    Unauthorized,
    Error(String),
}

pub struct Service {
    sender: Mutex<mpsc::Sender<Command>>,
    receiver: Mutex<mpsc::Receiver<Update>>,
    cancel: Arc<AtomicBool>,
}

impl Service {
    pub fn new(cache_dir: PathBuf) -> Self {
        let (sender, inbox) = mpsc::channel();
        let (outbox, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let _ = thread::Builder::new()
            .name("luma-spotify".into())
            .spawn(move || worker(inbox, outbox, cache_dir, cancel_worker));
        Self {
            sender: Mutex::new(sender),
            receiver: Mutex::new(receiver),
            cancel,
        }
    }

    pub fn send(&self, command: Command) {
        if matches!(command, Command::Disconnect) {
            self.cancel.store(true, Ordering::Relaxed);
        }
        if let Ok(sender) = self.sender.lock() {
            let _ = sender.send(command);
        }
    }

    pub fn try_recv(&self) -> Option<Update> {
        self.receiver.lock().ok()?.try_recv().ok()
    }
}

struct TokenState {
    access: String,
    expires_at: Instant,
    client_id: String,
    refresh_token: String,
}

impl TokenState {
    fn valid_for(&self, client_id: &str, refresh_token: &str) -> bool {
        self.client_id == client_id
            && self.refresh_token == refresh_token
            && Instant::now() + Duration::from_secs(30) < self.expires_at
    }
}

enum ApiErr {
    Unauthorized,
    Error(String),
}

impl ApiErr {
    fn into_update(self) -> Update {
        match self {
            Self::Unauthorized => Update::Unauthorized,
            Self::Error(message) => Update::Error(message),
        }
    }
}

fn ensure_access(
    agent: &ureq::Agent,
    cache: &mut Option<TokenState>,
    outbox: &mpsc::Sender<Update>,
    client_id: &str,
    refresh_token: &str,
) -> Result<String, ApiErr> {
    if let Some(state) = cache.as_ref()
        && state.valid_for(client_id, refresh_token)
    {
        return Ok(state.access.clone());
    }
    match post_token(
        agent,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
        ],
    ) {
        Ok((access, rotated)) => {
            let active_refresh = rotated.clone().unwrap_or_else(|| refresh_token.to_owned());
            if let Some(new_token) = rotated
                && new_token != refresh_token
            {
                let _ = outbox.send(Update::TokenRotated(new_token));
            }
            *cache = Some(TokenState {
                access: access.clone(),
                expires_at: Instant::now() + Duration::from_secs(3000),
                client_id: client_id.to_owned(),
                refresh_token: active_refresh,
            });
            Ok(access)
        }
        Err(400 | 401 | 403) => Err(ApiErr::Unauthorized),
        Err(0) => Err(ApiErr::Error("Could not reach Spotify".into())),
        Err(status) => Err(ApiErr::Error(format!("Spotify auth HTTP {status}"))),
    }
}

fn worker(
    inbox: mpsc::Receiver<Command>,
    outbox: mpsc::Sender<Update>,
    cache_dir: PathBuf,
    cancel: Arc<AtomicBool>,
) {
    let agent = build_agent(10);
    let mut token_cache: Option<TokenState> = None;
    let mut liked_idx = 0usize;
    let mut last_fallback: Option<(Instant, Track)> = None;
    while let Ok(command) = inbox.recv() {
        cancel.store(false, Ordering::Relaxed);
        match command {
            Command::LoadCache => {
                if let Some(track) = load_cached_track(&cache_dir) {
                    let _ = outbox.send(Update::Track(track));
                }
            }
            Command::Disconnect => {
                token_cache = None;
                last_fallback = None;
                clear_cache(&cache_dir);
            }
            Command::Poll {
                client_id,
                refresh_token,
            } => {
                if client_id.trim().is_empty() || refresh_token.trim().is_empty() {
                    continue;
                }
                let access = match ensure_access(
                    &agent,
                    &mut token_cache,
                    &outbox,
                    &client_id,
                    &refresh_token,
                ) {
                    Ok(t) => t,
                    Err(err) => {
                        let _ = outbox.send(err.into_update());
                        continue;
                    }
                };
                match fetch_track(&agent, &access, &mut liked_idx, &mut last_fallback) {
                    Ok(Some(mut track)) => {
                        if let Some(url) = track.cover_url.as_deref() {
                            track.cover_path = cache_single_cover(&agent, &cache_dir, url);
                        }
                        save_cached_track(&cache_dir, &track);
                        let _ = outbox.send(Update::Track(track));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let _ = outbox.send(err.into_update());
                    }
                }
            }
            Command::TogglePlay {
                client_id,
                refresh_token,
                uri,
                playing,
            } => {
                let access = match ensure_access(
                    &agent,
                    &mut token_cache,
                    &outbox,
                    &client_id,
                    &refresh_token,
                ) {
                    Ok(t) => t,
                    Err(err) => {
                        let _ = outbox.send(err.into_update());
                        continue;
                    }
                };
                let (endpoint, body) = if playing {
                    ("pause", String::new())
                } else if let Some(uri) = uri {
                    ("play", json!({ "uris": [uri] }).to_string())
                } else {
                    ("play", String::new())
                };
                send_control(&agent, &access, "PUT", endpoint, &body, &outbox);
            }
            Command::Next {
                client_id,
                refresh_token,
            } => {
                if let Ok(access) = ensure_access(
                    &agent,
                    &mut token_cache,
                    &outbox,
                    &client_id,
                    &refresh_token,
                ) {
                    send_control(&agent, &access, "POST", "next", "", &outbox);
                }
            }
            Command::Previous {
                client_id,
                refresh_token,
            } => {
                if let Ok(access) = ensure_access(
                    &agent,
                    &mut token_cache,
                    &outbox,
                    &client_id,
                    &refresh_token,
                ) {
                    send_control(&agent, &access, "POST", "previous", "", &outbox);
                }
            }
        }
    }
}

fn send_control(
    agent: &ureq::Agent,
    access: &str,
    method: &str,
    endpoint: &str,
    body: &str,
    outbox: &mpsc::Sender<Update>,
) {
    let url = format!("{API_BASE}/me/player/{endpoint}");
    let result = if method == "POST" {
        agent
            .post(&url)
            .header("Authorization", &format!("Bearer {access}"))
            .header("User-Agent", USER_AGENT)
            .send(body)
    } else {
        let req = agent
            .put(&url)
            .header("Authorization", &format!("Bearer {access}"))
            .header("User-Agent", USER_AGENT);
        if body.is_empty() {
            req.send_empty()
        } else {
            req.header("Content-Type", "application/json").send(body)
        }
    };
    let Ok(response) = result else {
        let _ = outbox.send(Update::Error("Could not reach Spotify".into()));
        return;
    };
    let status = response.status().as_u16();
    match status {
        200..=299 => {}
        404 => {
            let _ = outbox.send(Update::NoActiveDevice);
        }
        401 => {
            let _ = outbox.send(Update::Unauthorized);
        }
        403 => {
            let _ = outbox.send(Update::Error("Spotify Premium required".into()));
        }
        429 => {
            let _ = outbox.send(Update::Error("Rate limited · waiting".into()));
        }
        _ => {
            let _ = outbox.send(Update::Error(format!("Spotify HTTP {status}")));
        }
    }
}

fn api_get(agent: &ureq::Agent, access: &str, path: &str) -> Result<(u16, Value), ApiErr> {
    let url = format!("{API_BASE}{path}");
    let response = agent
        .get(&url)
        .header("Accept", "application/json")
        .header("Authorization", &format!("Bearer {access}"))
        .header("User-Agent", USER_AGENT)
        .call()
        .map_err(|_| ApiErr::Error("Could not reach Spotify".into()))?;
    read_json(response).ok_or_else(|| ApiErr::Error("Invalid Spotify response".into()))
}

fn fetch_track(
    agent: &ureq::Agent,
    access: &str,
    liked_idx: &mut usize,
    last_fallback: &mut Option<(Instant, Track)>,
) -> Result<Option<Track>, ApiErr> {
    let (status, value) = api_get(agent, access, "/me/player/currently-playing")?;
    if status == 401 {
        return Err(ApiErr::Unauthorized);
    }
    if status == 429 {
        return Err(ApiErr::Error("Rate limited · waiting".into()));
    }
    if (200..300).contains(&status)
        && let Some(track) = parse_currently_playing(&value)
    {
        return Ok(Some(track));
    }

    // Reuse cached fallback track for FALLBACK_REFRESH so idle polling stays light.
    if let Some((at, track)) = last_fallback.as_ref()
        && at.elapsed() < FALLBACK_REFRESH
    {
        return Ok(Some(track.clone()));
    }

    let (r_status, r_val) = api_get(agent, access, "/me/player/recently-played?limit=1")?;
    if (200..300).contains(&r_status)
        && let Some(track) = parse_recently_played(&r_val)
    {
        *last_fallback = Some((Instant::now(), track.clone()));
        return Ok(Some(track));
    }

    let (l_status, l_val) = api_get(agent, access, "/me/tracks?limit=10")?;
    if (200..300).contains(&l_status)
        && let Some(track) = parse_liked_track(&l_val, *liked_idx)
    {
        *liked_idx = liked_idx.wrapping_add(1);
        *last_fallback = Some((Instant::now(), track.clone()));
        return Ok(Some(track));
    }
    Ok(None)
}

fn parse_track_item(item: &Value, source: Source) -> Option<Track> {
    let title = item.get("name")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let id = item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let uri = item
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let artist = item
        .get("artists")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let album_val = item.get("album");
    let album = album_val
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let cover_url = album_val
        .and_then(|a| a.get("images"))
        .and_then(Value::as_array)
        .and_then(|imgs| {
            imgs.iter()
                .filter_map(|i| {
                    let url = i.get("url")?.as_str()?;
                    let w = i.get("width").and_then(Value::as_u64).unwrap_or(640);
                    url.starts_with("https://").then_some((w, url))
                })
                .min_by_key(|(w, _)| (*w as i64 - 300).abs())
                .map(|(_, url)| url.to_owned())
        });
    let duration_ms = item.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
    Some(Track {
        id,
        uri,
        title: title.to_owned(),
        artist,
        album,
        device: String::new(),
        source,
        progress_ms: 0,
        duration_ms,
        cover_url,
        cover_path: None,
    })
}

pub fn parse_currently_playing(value: &Value) -> Option<Track> {
    let item = value.get("item")?;
    let is_playing = value
        .get("is_playing")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let source = if is_playing {
        Source::Playing
    } else {
        Source::Paused
    };
    let mut track = parse_track_item(item, source)?;
    track.progress_ms = value
        .get("progress_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    track.device = value
        .get("device")
        .and_then(|d| d.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some(track)
}

pub fn parse_recently_played(value: &Value) -> Option<Track> {
    let first = value.get("items")?.as_array()?.first()?;
    let item = first.get("track")?;
    parse_track_item(item, Source::Recent)
}

pub fn parse_liked_track(value: &Value, index: usize) -> Option<Track> {
    let items = value.get("items")?.as_array()?;
    if items.is_empty() {
        return None;
    }
    let entry = &items[index % items.len()];
    parse_track_item(entry.get("track")?, Source::Liked)
}

fn cover_filename(url: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    url.hash(&mut h);
    format!("cover-{:016x}.jpg", h.finish())
}

/// Keep only ONE resized 300x300 cover on disk so disk/RAM stays tiny (~25 KB / 0.36 MB).
fn cache_single_cover(agent: &ureq::Agent, cache_dir: &Path, url: &str) -> Option<String> {
    let _ = fs::create_dir_all(cache_dir);
    let name = cover_filename(url);
    let dest = cache_dir.join(&name);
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
    let decoded = image::load_from_memory(&bytes).ok()?;
    let resized = if decoded.width() > COVER_MAX || decoded.height() > COVER_MAX {
        decoded.thumbnail(COVER_MAX, COVER_MAX)
    } else {
        decoded
    };
    let mut out = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82);
    enc.encode_image(&resized.to_rgb8()).ok()?;
    let tmp = dest.with_extension("tmp");
    if fs::write(&tmp, &out).is_ok() && fs::rename(&tmp, &dest).is_ok() {
        if let Ok(entries) = fs::read_dir(cache_dir) {
            for entry in entries.flatten() {
                let fname = entry.file_name();
                if let Some(s) = fname.to_str()
                    && s.starts_with("cover-")
                    && s != name
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        return Some(dest.to_string_lossy().into_owned());
    }
    let _ = fs::remove_file(&tmp);
    None
}

fn load_cached_track(cache_dir: &Path) -> Option<Track> {
    let bytes = fs::read(cache_dir.join(TRACK_CACHE_FILE)).ok()?;
    let mut track: Track = serde_json::from_slice(&bytes).ok()?;
    if track
        .cover_path
        .as_deref()
        .is_some_and(|p| !Path::new(p).exists())
    {
        track.cover_path = None;
    }
    if track.source.is_live() {
        track.source = Source::Recent;
        track.progress_ms = 0;
    }
    Some(track)
}

fn save_cached_track(cache_dir: &Path, track: &Track) {
    let _ = fs::create_dir_all(cache_dir);
    let path = cache_dir.join(TRACK_CACHE_FILE);
    let tmp = path.with_extension("tmp");
    if let Ok(bytes) = serde_json::to_vec(track)
        && fs::write(&tmp, bytes).is_ok()
    {
        let _ = fs::rename(&tmp, &path);
    }
}

fn clear_cache(cache_dir: &Path) {
    if let Ok(entries) = fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_and_callback_code_parsing_work() {
        let (verifier, challenge) = pkce_pair();
        assert!(verifier.len() >= 43);
        assert!(!challenge.is_empty());
        let url = authorize_url("demo123", &challenge);
        assert!(url.contains("client_id=demo123"));
        assert!(url.contains("code_challenge_method=S256"));
        assert_eq!(
            extract_code("http://127.0.0.1:8888/callback?code=abc_123&state=ok"),
            Some("abc_123".into())
        );
        assert_eq!(extract_code("raw-refresh-token"), None);
    }

    #[test]
    fn parses_live_recent_and_liked_tracks_with_300px_art() {
        let live = json!({
            "is_playing": true,
            "progress_ms": 62000,
            "device": { "name": "Phone" },
            "item": {
                "id": "t1",
                "uri": "spotify:track:t1",
                "name": "Midnight City",
                "duration_ms": 243000,
                "artists": [{ "name": "M83" }],
                "album": {
                    "name": "Hurry Up",
                    "images": [
                        { "url": "https://i.scdn.co/image/640", "width": 640 },
                        { "url": "https://i.scdn.co/image/300", "width": 300 }
                    ]
                }
            }
        });
        let t = parse_currently_playing(&live).unwrap();
        assert_eq!(t.source, Source::Playing);
        assert_eq!(t.status_line(), "Playing on Phone");
        assert_eq!(t.cover_url.as_deref(), Some("https://i.scdn.co/image/300"));
        assert_eq!(format_ms(t.progress_ms), "1:02");

        let recent = json!({ "items": [{ "track": live["item"] }] });
        assert_eq!(
            parse_recently_played(&recent).unwrap().source,
            Source::Recent
        );

        let liked = json!({ "items": [{ "track": live["item"] }] });
        assert_eq!(parse_liked_track(&liked, 3).unwrap().source, Source::Liked);
    }
}
