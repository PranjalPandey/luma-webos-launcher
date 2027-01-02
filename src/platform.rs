//! Blocking platform work runs on one worker, never in the SDL/UI thread.
//! TV calls originate from this native executable's LS2 connection, not a CLI
//! process trying to impersonate its application identity.
use crate::{
    app_artwork,
    model::{App, Input, Inventory, demo_inventory, valid_app_id},
};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::mpsc, thread};

pub const APP_ID: &str = "com.denisefremov.luma";
pub const HOME_ID: &str = "com.webos.app.home";

pub fn redirect_to_home() -> Result<bool, String> {
    // The root-only integration mounts this marker with its native Home
    // manifest. A normal tile launch then opens that same instance instead of
    // starting a second renderer writing the same preferences.
    if std::fs::read_to_string("/usr/palm/applications/com.webos.app.home/.luma-home")
        .is_ok_and(|marker| marker.trim() == APP_ID)
    {
        thread::spawn(|| {
            call(
                "luna://com.webos.applicationManager/launch",
                json!({"id": HOME_ID}),
            )
        })
        .join()
        .map_err(|_| "Home launch worker failed".to_string())??;
        return Ok(true);
    }
    Ok(false)
}

pub enum Request {
    Refresh,
    Launch(String),
    MoonlightLaunch(crate::moonlight::MoonlightLink, i64),
    /// Close another app (best effort; webOS may refuse without root).
    CloseApp(String),
    /// Open Luma's web player app with these launch parameters. They hold
    /// signed URLs and a token, so they are never logged.
    WebPlayer(Value),
    /// Probe candidate HTTP(S) URLs in order and open the first reachable one in the TV browser.
    OpenUrl {
        urls: Vec<String>,
    },
    /// Fetch `<url>/catalog.json` from the user's companion wallpaper server.
    SyncWallpaperCatalog {
        url: String,
    },
    /// Read root features, after applying a change when one is given.
    Root(Option<RootSet>),
    /// Which HDMI ports carry a picture right now.
    Signals,
}
pub enum Response {
    Inventory(Result<(Inventory, Option<String>), String>),
    Launched(Result<(), String>),
    /// Raw `catalog.json` body returned by the companion wallpaper server.
    WallpaperCatalog(Result<String, String>),
    /// `None` when Homebrew Channel has no root: Luma runs as a plain app.
    Root(Result<Option<RootStatus>, String>),
    /// (HDMI port number, picture present).
    Signals(Vec<(u8, bool)>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RootStatus {
    /// Luma opens when the TV turns on (boot and Quick Start+ wake).
    pub wake: bool,
    /// LG «Home Auto Launch»; `None` when the TV did not answer.
    pub home_auto_launch: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RootSet {
    Wake(bool),
    HomeAutoLaunch(bool),
}

pub struct Platform {
    sender: mpsc::Sender<Request>,
    pub receiver: mpsc::Receiver<Response>,
    pub webos: bool,
}

impl Platform {
    pub fn new(webos: bool) -> Self {
        let (sender, requests) = mpsc::channel();
        let (responses, receiver) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(request) = requests.recv() {
                let response = match request {
                    Request::Refresh => Response::Inventory(if webos {
                        inventory()
                    } else {
                        Ok((demo_inventory(), None))
                    }),
                    Request::Signals => Response::Signals(if webos {
                        hdmi_signals().unwrap_or_default()
                    } else {
                        vec![]
                    }),
                    Request::Root(change) => Response::Root(if webos {
                        root_features(change)
                    } else {
                        Ok(std::env::var_os("LUMA_ROOT_PREVIEW").map(|_| RootStatus {
                            wake: true,
                            home_auto_launch: Some(false),
                        }))
                    }),
                    Request::WebPlayer(params) => Response::Launched(if webos {
                        // Launch directly. A getAppInfo preflight may require extra
                        // permissions on some webOS versions even when launching works.
                        // Report the missing companion clearly without masking other errors.
                        call(
                            "luna://com.webos.applicationManager/launch",
                            json!({"id": WEB_PLAYER_ID, "params": params}),
                        )
                        .map(|_| ())
                        .map_err(|launch_error| {
                            if player_not_installed(&launch_error)
                                || call(
                                    "luna://com.webos.applicationManager/getAppInfo",
                                    json!({"id": WEB_PLAYER_ID}),
                                )
                                .err()
                                .is_some_and(|error| player_not_installed(&error))
                            {
                                INSTALL_PLAYER_MESSAGE.to_owned()
                            } else {
                                launch_error
                            }
                        })
                    } else {
                        Ok(())
                    }),
                    Request::OpenUrl { urls } => Response::Launched(if webos {
                        match first_reachable_url(&urls, std::time::Duration::from_millis(1800)) {
                            Some(url) => call(
                                "luna://com.webos.applicationManager/launch",
                                json!({"id": BROWSER_ID, "params": {"target": url}}),
                            )
                            .map(|_| ()),
                            None => Err(CROSSWATCH_UNREACHABLE_MESSAGE.to_owned()),
                        }
                    } else {
                        Ok(())
                    }),
                    Request::SyncWallpaperCatalog { url } => {
                        Response::WallpaperCatalog(fetch_wallpaper_catalog(&url))
                    }
                    Request::MoonlightLaunch(link, id) => Response::Launched(if webos {
                        call("luna://com.webos.applicationManager/launch",
                            json!({"id":"com.limelight.webos","params":crate::moonlight::launch_params(&link,id)}))
                        .map(|_| ())
                    } else {
                        Ok(())
                    }),
                    Request::CloseApp(id) => {
                        if webos && valid_app_id(&id) {
                            let _ = call(
                                "luna://com.webos.service.applicationmanager/closeByAppId",
                                json!({ "id": id }),
                            );
                        }
                        continue;
                    }
                    Request::Launch(id) => Response::Launched(if webos {
                        if crate::scroll_preview::is_placeholder(&id) {
                            Err("Scroll preview cards cannot be launched".into())
                        } else if !valid_app_id(&id) {
                            Err("Invalid application identifier".into())
                        } else {
                            call(
                                "luna://com.webos.applicationManager/launch",
                                json!({"id": id}),
                            )
                            .map(|_| ())
                        }
                    } else {
                        Ok(())
                    }),
                };
                if responses.send(response).is_err() {
                    break;
                }
            }
        });
        Self {
            sender,
            receiver,
            webos,
        }
    }

    pub fn send(&self, request: Request) {
        let _ = self.sender.send(request);
    }
}

/// Luma's own player: a small web app around the TV's web video element.
pub const WEB_PLAYER_ID: &str = "com.denisefremov.luma.player";
pub const BROWSER_ID: &str = "com.webos.app.browser";
pub const INSTALL_PLAYER_MESSAGE: &str = "Install Luma Player from Homebrew Channel";
pub const CROSSWATCH_UNREACHABLE_MESSAGE: &str =
    "CrossWatch unreachable — check Tailscale or laptop";
pub const CROSSWATCH_UNCONFIGURED_MESSAGE: &str =
    "Set your CrossWatch URL in Settings › System › CrossWatch";
pub const WALLPAPER_SERVER_UNCONFIGURED_MESSAGE: &str =
    "Set your wallpaper server URL in Settings › Wallpaper";

/// Fetch `<base_url>/catalog.json` from a validated companion wallpaper server.
pub(crate) fn fetch_wallpaper_catalog(base_url: &str) -> Result<String, String> {
    let base = crate::model::normalize_wallpaper_server_url(base_url).map_err(str::to_owned)?;
    if base.is_empty() {
        return Err(WALLPAPER_SERVER_UNCONFIGURED_MESSAGE.to_owned());
    }
    let endpoint = format!("{base}/catalog.json");
    if !crate::model::is_allowed_stream_url(&endpoint) {
        return Err("Wallpaper server URL is not allowed".to_owned());
    }
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(6)))
        .build()
        .new_agent();
    let mut response = agent.get(&endpoint).call().map_err(|err| match err {
        ureq::Error::Timeout(_) => "Wallpaper server timed out".to_owned(),
        ureq::Error::StatusCode(code) => format!("Wallpaper server HTTP {code}"),
        _ => "Wallpaper server unreachable — check Tailscale or laptop".to_owned(),
    })?;
    let raw = response
        .body_mut()
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_string()
        .map_err(|_| "Wallpaper catalog could not be read".to_owned())?;
    let parsed: crate::video_catalog::RemoteCatalog =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid wallpaper catalog: {e}"))?;
    let _ = parsed;
    Ok(raw)
}

/// Download missing dynamic thumbnail/still JPEGs on a low-priority background thread.
pub fn spawn_wallpaper_poster_prefetch() {
    let mut jobs: Vec<(String, std::path::PathBuf)> = Vec::new();
    for video in crate::video_catalog::all() {
        if video.builtin_index.is_some() {
            continue;
        }
        if let Some(url) = video
            .thumb_url
            .as_deref()
            .filter(|u| crate::model::is_allowed_stream_url(u))
            && let Some(target) = crate::video_catalog::poster_cache_target(&video.id, false)
            && !target.is_file()
        {
            jobs.push((url.to_owned(), target));
        }
        if let Some(url) = video
            .still_url
            .as_deref()
            .filter(|u| crate::model::is_allowed_stream_url(u))
            && let Some(target) = crate::video_catalog::poster_cache_target(&video.id, true)
            && !target.is_file()
        {
            jobs.push((url.to_owned(), target));
        }
        if jobs.len() >= 120 {
            break;
        }
    }
    if jobs.is_empty() {
        return;
    }
    thread::spawn(move || {
        let dir = crate::video_catalog::wallpaper_cache_dir();
        let _ = std::fs::create_dir_all(&dir);
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(6)))
            .build()
            .new_agent();
        for (url, target) in jobs {
            if target.is_file() {
                continue;
            }
            let Ok(mut resp) = agent.get(&url).call() else {
                continue;
            };
            let Ok(bytes) = resp
                .body_mut()
                .with_config()
                .limit(2 * 1024 * 1024)
                .read_to_vec()
            else {
                continue;
            };
            // Only persist valid JPEG headers so broken HTML errors never poison cache.
            if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
                continue;
            }
            let tmp = target.with_extension("jpg.tmp");
            if std::fs::write(&tmp, &bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &target);
            }
        }
    });
}

/// Parse `host:port` from an HTTP(S) URL for a fast TCP reachability probe.
pub(crate) fn socket_target_for_url(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        return None;
    };
    let authority = rest.split('/').next()?;
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(after_open) = authority.strip_prefix('[') {
        let (host, tail) = after_open.split_once(']')?;
        let port = tail
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        return (!host.is_empty()).then(|| (host.to_owned(), port));
    }
    if let Some((host, port_str)) = authority.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        return (!host.is_empty()).then(|| (host.to_owned(), port));
    }
    (!authority.is_empty()).then(|| (authority.to_owned(), default_port))
}

/// Return the first candidate URL whose TCP port accepts a connection within `timeout`.
pub(crate) fn first_reachable_url(urls: &[String], timeout: std::time::Duration) -> Option<String> {
    use std::net::{TcpStream, ToSocketAddrs};
    for url in urls {
        let Some((host, port)) = socket_target_for_url(url) else {
            continue;
        };
        let Ok(addrs) = (host.as_str(), port).to_socket_addrs() else {
            continue;
        };
        if addrs
            .into_iter()
            .any(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
        {
            return Some(url.clone());
        }
    }
    None
}

// webOS versions use slightly different texts for unknown application IDs.
fn player_not_installed(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "not installed",
        "not found",
        "does not exist",
        "unknown application",
        "invalid appid",
    ]
    .iter()
    .any(|part| error.contains(part))
}

fn call(uri: &str, payload: Value) -> Result<Value, String> {
    #[cfg(all(feature = "webos", target_os = "linux", target_arch = "arm"))]
    let response = crate::luna::call(uri, &payload);
    #[cfg(not(all(feature = "webos", target_os = "linux", target_arch = "arm")))]
    let response: Result<Value, String> = {
        let _ = payload;
        Err("Native Luna services are only available in an ARM webOS build".into())
    };
    response.and_then(checked_response).map_err(|error| {
        let error = format!("{uri}: {error}");
        eprintln!("Luma TV service: {error}");
        error
    })
}

fn checked_response(value: Value) -> Result<Value, String> {
    if value.get("returnValue").and_then(Value::as_bool) != Some(true) {
        return Err(value
            .get("errorText")
            .and_then(Value::as_str)
            .unwrap_or("The TV denied this action")
            .chars()
            .take(240)
            .collect());
    }
    Ok(value)
}

fn inventory_read(uri: &str, field: &str) -> Result<Value, String> {
    // Without root, ask the service as Luma itself; keep the root error when
    // the TV refuses that too.
    root_inventory_read(uri, field).or_else(|root_error| {
        call(uri, json!({}))
            .ok()
            .and_then(|reply| reply.get(field).cloned())
            .ok_or(root_error)
    })
}

fn root_inventory_read(uri: &str, field: &str) -> Result<Value, String> {
    // Only these fixed inventory commands use Homebrew's elevated service.
    // Use the same one-reply invocation as the web launcher, without guessing
    // CLI behavior from a firmware-version string.
    let command = format!(
        "if [ \"$(id -u)\" = 0 ]; then /usr/bin/luna-send -n 1 -w 4000 {uri} '{{}}'; else printf '%s\\n' '{{\"returnValue\":false,\"errorText\":\"Homebrew Channel needs root access\"}}'; fi"
    );
    let envelope = call(
        "luna://org.webosbrew.hbchannel.service/exec",
        json!({"command": command}),
    )?;
    inventory_payload(&envelope, field).map_err(|error| {
        let error = format!("{uri}: {error}");
        eprintln!("Luma TV inventory: {error}");
        error
    })
}

pub fn read_app_icons(source: &app_artwork::Source) -> Result<Vec<Vec<u8>>, String> {
    if !cfg!(feature = "webos") {
        return Err("Installed artwork is only read on TV builds".into());
    }
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let command = format!(
        "/usr/bin/node -e {} {}",
        quote(include_str!("../tv/read-app-icon.cjs")),
        quote(&serde_json::to_string(source).map_err(|e| e.to_string())?)
    );
    let envelope = call(
        "luna://org.webosbrew.hbchannel.service/exec",
        json!({"command": command}),
    )?;
    let icons = inventory_payload(&envelope, "icons")?;
    let mut remaining = app_artwork::MAX_FILE;
    icons
        .as_array()
        .ok_or("Invalid installed icon reply")?
        .iter()
        .map(|value| {
            let hex = value.as_str().ok_or("Invalid installed icon data")?;
            if hex.len() % 2 != 0 || hex.len() / 2 > remaining {
                return Err("Installed icon reply exceeds its size limit".into());
            }
            remaining -= hex.len() / 2;
            hex.as_bytes()
                .chunks_exact(2)
                .map(|pair| {
                    let digit = |b: u8| {
                        (b as char)
                            .to_digit(16)
                            .ok_or("Invalid installed icon encoding")
                    };
                    Ok((digit(pair[0])? * 16 + digit(pair[1])?) as u8)
                })
                .collect()
        })
        .collect()
}

fn output_excerpt(output: &str) -> String {
    output
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control())
        .take(320)
        .collect()
}

fn inventory_payload(envelope: &Value, field: &str) -> Result<Value, String> {
    let stdout = envelope
        .get("stdoutString")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stderr = envelope
        .get("stderrString")
        .and_then(Value::as_str)
        .unwrap_or("");
    let failure = |reason: &str| {
        format!(
            "{reason}; stdout: {}; stderr: {}",
            output_excerpt(stdout),
            output_excerpt(stderr),
        )
    };
    for key in ["returnCode", "exitCode"] {
        if let Some(code) = envelope.get(key)
            && code != 0
            && code != "0"
        {
            return Err(failure(&format!(
                "Homebrew inventory command failed ({key}={code})"
            )));
        }
    }
    if stdout.trim().is_empty() {
        return Err(failure("Homebrew returned no inventory"));
    }
    if stdout.len() > 2 * 1024 * 1024 {
        return Err("Homebrew inventory exceeds the 2 MiB limit".into());
    }
    // Parse an entire JSON object, including pretty-printed multi-line replies.
    // A stream parser permits CLI timing text after that object; a preamble can
    // precede its opening brace. Never mistake a nested one-line app for a reply.
    let start = stdout
        .find('{')
        .ok_or_else(|| failure("Homebrew inventory contains no JSON object"))?;
    let response = serde_json::Deserializer::from_str(&stdout[start..])
        .into_iter::<Value>()
        .next()
        .ok_or_else(|| failure("Homebrew inventory contains no JSON reply"))?
        .map_err(|error| {
            failure(&format!(
                "Homebrew inventory JSON could not be parsed: {error}"
            ))
        })?;
    if !response.is_object() || !response.get("returnValue").is_some_and(Value::is_boolean) {
        return Err(failure("Homebrew inventory JSON is not a Luna response"));
    }
    let response = checked_response(response)?;
    response
        .get(field)
        .cloned()
        .ok_or_else(|| format!("Missing TV inventory field: {field}"))
}

const WAKE_SCRIPT: &str = "/var/lib/webosbrew/init.d/71-luma-wake";
const WAKE_OFF: &str = "/var/lib/webosbrew/luma-autostart-disabled";

fn root_features(change: Option<RootSet>) -> Result<Option<RootStatus>, String> {
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    // Stop the running watcher and its subscription before switching.
    let stop = "p=$(cat /tmp/luma-wake.pid 2>/dev/null); if [ -n \"$p\" ]; then pkill -P \"$p\"; kill \"$p\"; fi; rm -f /tmp/luma-wake.pid";
    let apply = match change {
        None => String::new(),
        Some(RootSet::Wake(true)) => format!(
            "{stop}; printf '%s' {} > {WAKE_SCRIPT} && chmod 755 {WAKE_SCRIPT} && rm -f {WAKE_OFF} && {WAKE_SCRIPT}; ",
            quote(include_str!("../tv/luma-wake.sh"))
        ),
        Some(RootSet::Wake(false)) => format!("touch {WAKE_OFF}; {stop}; "),
        Some(RootSet::HomeAutoLaunch(on)) => format!(
            "/usr/bin/luna-send -n 1 -w 4000 luna://com.webos.settingsservice/setSystemSettings '{{\"category\":\"general\",\"settings\":{{\"homeAutoLaunch\":\"{}\"}}}}' >/dev/null; ",
            if on { "on" } else { "off" }
        ),
    };
    // Gamepad watcher for a double Start+Select during a stream (pad_watch).
    // Restarted when Luma was updated, so it always runs the current binary.
    let bin = "/media/developer/apps/usr/palm/applications/com.denisefremov.luma/luma";
    let pid = crate::pad_watch::PIDFILE;
    let pad = format!(
        "p=$(cat {pid} 2>/dev/null); if [ -n \"$p\" ] && kill -0 \"$p\" 2>/dev/null; then \
         [ {bin} -nt {pid} ] && kill \"$p\" && p=; else p=; fi; \
         if [ -z \"$p\" ] && [ -x {bin} ]; then nohup {bin} --pad-watch > /tmp/luma-pad-watch.log 2>&1 < /dev/null & fi; "
    );
    let command = format!(
        "if [ \"$(id -u)\" != 0 ]; then echo noroot; exit 0; fi; {apply}{pad}echo root; \
         if [ -f {WAKE_SCRIPT} ] && [ ! -e {WAKE_OFF} ]; then echo wake; fi; \
         /usr/bin/luna-send -n 1 -w 4000 luna://com.webos.settingsservice/getSystemSettings '{{\"category\":\"general\",\"keys\":[\"homeAutoLaunch\"]}}'"
    );
    // Without Homebrew Channel the exec service does not exist: no root.
    let Ok(envelope) = call(
        "luna://org.webosbrew.hbchannel.service/exec",
        json!({"command": command}),
    ) else {
        return Ok(None);
    };
    let stdout = envelope
        .get("stdoutString")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(parse_root_status(stdout))
}

pub fn parse_root_status(stdout: &str) -> Option<RootStatus> {
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    if !lines.contains(&"root") {
        return None;
    }
    let compact: String = stdout.chars().filter(|c| !c.is_whitespace()).collect();
    Some(RootStatus {
        wake: lines.contains(&"wake"),
        home_auto_launch: if compact.contains("\"homeAutoLaunch\":\"on\"") {
            Some(true)
        } else if compact.contains("\"homeAutoLaunch\":\"off\"") {
            Some(false)
        } else {
            None
        },
    })
}

/// Picture present per HDMI port. The reply lists every port whatever id is
/// asked for. Root first (always allowed), then Luma's own call.
fn hdmi_signals() -> Result<Vec<(u8, bool)>, String> {
    let uri = "luna://com.webos.service.eim/getHDMISignalInfo";
    let command = format!(
        "if [ \"$(id -u)\" = 0 ]; then /usr/bin/luna-send -n 1 -w 3000 {uri} '{{\"id\":\"HDMI_1\"}}'; fi"
    );
    let root = call(
        "luna://org.webosbrew.hbchannel.service/exec",
        json!({"command": command}),
    )
    .ok()
    .and_then(|envelope| {
        let stdout = envelope.get("stdoutString")?.as_str()?.to_owned();
        let start = stdout.find('{')?;
        serde_json::Deserializer::from_str(&stdout[start..])
            .into_iter::<Value>()
            .next()?
            .ok()
    });
    let reply = match root {
        Some(reply) => reply,
        None => call(uri, json!({"id": "HDMI_1"}))?,
    };
    Ok(parse_signals(&reply))
}

pub fn parse_signals(reply: &Value) -> Vec<(u8, bool)> {
    (1..=4u8)
        .filter_map(|n| {
            let signal = reply.get(format!("HDMI{n}"))?.get("signal")?.as_str()?;
            Some((n, signal.eq_ignore_ascii_case("true")))
        })
        .collect()
}

fn inventory() -> Result<(Inventory, Option<String>), String> {
    let apps = normalize_apps(&inventory_read(
        "luna://com.webos.applicationManager/listApps",
        "apps",
    )?)?;
    let inputs = inventory_read("luna://com.webos.service.eim/getAllInputStatus", "devices")
        .and_then(|raw| normalize_inputs(&raw));
    match inputs {
        Ok(mut inputs) => {
            crate::model::apply_signals(&mut inputs, &hdmi_signals().unwrap_or_default());
            eprintln!(
                "Luma TV inventory: {} apps, {} inputs",
                apps.len(),
                inputs.len()
            );
            Ok((Inventory { apps, inputs }, None))
        }
        Err(error) => Ok((
            Inventory {
                apps,
                inputs: vec![],
            },
            Some(format!("Inputs could not be refreshed: {error}")),
        )),
    }
}

fn title(value: Option<&str>, fallback: &str) -> String {
    let clean: String = value
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    if clean.trim().is_empty() {
        fallback.into()
    } else {
        clean.trim().into()
    }
}

pub fn normalize_apps(raw: &Value) -> Result<Vec<App>, String> {
    let entries = raw
        .as_array()
        .filter(|a| a.len() <= 1000)
        .ok_or("Invalid app inventory")?;
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for entry in entries {
        let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_app_id(id))
        else {
            continue;
        };
        let live = id == "com.webos.app.livetv";
        let visible = entry.get("visible");
        if id == APP_ID
            || id == "com.denisefremov.luma"
            || id == "com.luma.native"
            || id == "com.luma.launcher"
            || id == "com.luma.launcher.native"
            || id == "com.webos.app.home"
            || id.starts_with("com.webos.app.hdmi")
            || id.starts_with("com.webos.app.externalinput.")
            || (!live && (visible == Some(&json!(false)) || visible == Some(&json!("false"))))
            || (!live
                && ["com.webos.", "com.palm.", "com.lge."]
                    .iter()
                    .any(|prefix| id.starts_with(prefix))
                && visible != Some(&json!(true)))
            || !seen.insert(id)
        {
            continue;
        }
        let mut app = App::new(id, &title(entry.get("title").and_then(Value::as_str), id));
        app.icon = Some(app_artwork::Source::new(id, entry));
        apps.push(app);
    }
    apps.sort_by_key(|a| a.title.to_lowercase());
    Ok(apps)
}

pub fn normalize_inputs(raw: &Value) -> Result<Vec<Input>, String> {
    let entries = raw
        .as_array()
        .filter(|a| a.len() <= 128)
        .ok_or("Invalid input inventory")?;
    let mut inputs = Vec::new();
    for entry in entries {
        let Some(id) = entry.get("appId").and_then(Value::as_str) else {
            continue;
        };
        let Some(number) = id
            .strip_prefix("com.webos.app.hdmi")
            .and_then(|s| s.parse::<u8>().ok())
            .filter(|n| *n > 0 && *n < 100)
        else {
            continue;
        };
        if id != format!("com.webos.app.hdmi{number}")
            || entries
                .iter()
                .filter(|e| e.get("appId").and_then(Value::as_str) == Some(id))
                .count()
                != 1
        {
            continue;
        }
        if entry
            .get("id")
            .is_some_and(|v| v != &format!("HDMI_{number}"))
        {
            continue;
        }
        if entry
            .get("port")
            .is_some_and(|v| v != &json!(number) && v != &number.to_string())
        {
            continue;
        }
        let port = format!("HDMI {number}");
        inputs.push(Input {
            id: id.into(),
            title: title(entry.get("label").and_then(Value::as_str), &port),
            port,
            // Some firmware reports `connected: true` for every existing port;
            // `hdmiPlugIn` is the actual cable state where it is provided.
            connected: entry
                .get("hdmiPlugIn")
                .and_then(Value::as_bool)
                .or_else(|| entry.get("connected").and_then(Value::as_bool)),
            signal: None,
        });
    }
    Ok(inputs)
}
