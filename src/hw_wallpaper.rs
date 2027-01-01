//! Zero-RGB-copy hardware wallpaper for rooted webOS 5+ LG TVs.
//! Online H.264/HEVC is demuxed, not decoded by the CPU; Starfish renders into an
//! exported SDL video plane underneath Luma's transparent GLES foreground.
//! The code never downloads the full catalog or caches the entire video collection.
#![cfg(all(feature = "webos", target_os = "linux", target_arch = "arm"))]
use std::{
    ffi::{CString, c_void},
    fs::OpenOptions,
    io::{BufReader, Read, Write},
    os::raw::{c_char, c_int},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
type Open = unsafe extern "C" fn(*const c_char, c_int, c_int, *const c_char) -> *mut c_void;
type Feed = unsafe extern "C" fn(*mut c_void, *const c_void, usize, i64) -> c_int;
type Close = unsafe extern "C" fn(*mut c_void);
type Ended = unsafe extern "C" fn(*mut c_void) -> c_int;
type Rendered = unsafe extern "C" fn(*mut c_void) -> i64;
type SetDrop = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type Metrics = unsafe extern "C" fn(
    *mut c_void,
    c_int,
    *const c_char,
    *const c_char,
    u32,
    u32,
    u32,
    f64,
    f64,
    usize,
);

#[derive(Clone, Copy)]
struct LibFns {
    open: Open,
    feed: Feed,
    close: Close,
    ended: Ended,
    rendered: Rendered,
    metrics: Metrics,
    set_drop: SetDrop,
}

/// Owned NDL player handle transferred exclusively between the UI thread and
/// the single transition worker thread; never shared concurrently.
struct NdlHandle(*mut c_void);
unsafe impl Send for NdlHandle {}

// Developer-only timing experiments. Absent config exactly preserves the
// existing 2.2.13 H.264 path; HEVC/Amazon never reads these settings.
#[derive(Clone, Copy)]
struct H264Tuning {
    lead_ms: u64,
    use_decode_pts: bool,
    retry_ms: u64,
    drop_threshold: Option<i32>,
    fixed_30fps: bool,
}
impl Default for H264Tuning {
    fn default() -> Self {
        Self {
            lead_ms: 250,
            use_decode_pts: false,
            retry_ms: 5,
            drop_threshold: None,
            fixed_30fps: false,
        }
    }
}
impl H264Tuning {
    fn load() -> Self {
        let mut tuning = Self::default();
        let Ok(content) =
            std::fs::read_to_string("/media/developer/com.denisefremov.luma/video-tuning.json")
        else {
            return tuning;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
            return tuning;
        };
        if let Some(ms) = value["lead_ms"].as_u64().filter(|v| *v <= 1500) {
            tuning.lead_ms = ms;
        }
        if let Some(ms) = value["retry_ms"].as_u64().filter(|v| *v <= 20) {
            tuning.retry_ms = ms;
        }
        tuning.use_decode_pts = value["pts_mode"].as_str() == Some("decode");
        tuning.drop_threshold = value["drop_threshold"]
            .as_i64()
            .filter(|v| (0..=5000).contains(v))
            .map(|v| v as i32);
        tuning.fixed_30fps = value["fixed_30fps"].as_bool() == Some(true);
        tuning
    }
}

fn cached_h264_tuning() -> H264Tuning {
    static TUNING: OnceLock<H264Tuning> = OnceLock::new();
    *TUNING.get_or_init(H264Tuning::load)
}

fn video_debug_enabled() -> bool {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| {
        std::env::var_os("LUMA_VIDEO_DEBUG").is_some_and(|v| v == "1")
            || Path::new("/media/developer/com.denisefremov.luma/video-debug").exists()
    })
}

static TRANSITION_EPOCH: OnceLock<Instant> = OnceLock::new();

/// Write bounded, monotonic transition timing when diagnostic logging is enabled
/// (`LUMA_VIDEO_DEBUG=1` or `/media/developer/com.denisefremov.luma/video-debug`).
pub fn log_transition_event(index: usize, event: &str) {
    if !video_debug_enabled() {
        return;
    }
    let start = TRANSITION_EPOCH.get_or_init(Instant::now);
    let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open("/media/developer/com.denisefremov.luma/luma-video-transitions.log")
    else {
        return;
    };
    let _ = writeln!(
        file,
        "t_ms={} idx={} event={}",
        start.elapsed().as_millis(),
        index,
        event
    );
}

// A single compressed demux process opens the next source ahead of time.
// No additional NDL decoder or RGB texture is created.
struct Prepared {
    index: usize,
    child: Option<Child>,
    spawned: Instant,
}

/// Remote presses can skip through several clips; only the clip the viewer
/// settles on is opened, so intermediate clips never cost a decoder session.
const SETTLE: Duration = Duration::from_millis(120);
/// The UI paints the next clip's still over the plane before the old session
/// closes; give it at least two 60 Hz frames so the swap never shows a black gap.
const COVER: Duration = Duration::from_millis(40);
/// An idle prefetched demuxer holds an open HTTP stream; refresh it before
/// the server can time it out.
const PREPARED_MAX_AGE: Duration = Duration::from_secs(40);
/// Size of the userspace pipe buffer for the reader thread.
const PIPE_BUF_BYTES: usize = 64 * 1024;
/// Delay before retrying a clip whose start or playback failed.
const RETRY_BACKOFF: Duration = Duration::from_secs(12);

impl Drop for Prepared {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct ActiveSession {
    index: usize,
    handle: NdlHandle,
    child: Option<Child>,
    reader: Option<JoinHandle<()>>,
    stopping: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    first_playing: Option<Instant>,
    clip_ended: bool,
}
impl ActiveSession {
    fn active(&self, rendered: Rendered) -> bool {
        !self.handle.0.is_null() && unsafe { rendered(self.handle.0) } > 0
    }
    fn ended(&self, ended: Ended) -> bool {
        self.finished.load(Ordering::Relaxed)
            || (!self.handle.0.is_null() && unsafe { ended(self.handle.0) } != 0)
    }
    fn close(mut self, close_fn: Close) {
        let closing_index = self.index;
        self.stopping.store(true, Ordering::Relaxed);
        log_transition_event(closing_index, "close_begin");
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if !self.handle.0.is_null() {
            unsafe { close_fn(self.handle.0) };
            log_transition_event(closing_index, "close_end");
            self.handle.0 = std::ptr::null_mut();
        }
    }
}

struct Transition {
    target: usize,
    rx: mpsc::Receiver<Result<ActiveSession, String>>,
    handle: JoinHandle<()>,
}

fn spawn_demux(index: usize) -> Result<Child, String> {
    let entry = crate::video_catalog::all()
        .get(index)
        .ok_or("Invalid video")?;
    if !entry.url.starts_with("https://")
        || entry.url.len() > 2048
        || entry.url.contains(['\n', '\r', '\0'])
    {
        return Err("Invalid streaming URL".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let demux = exe
        .parent()
        .ok_or("No application directory")?
        .join("luma-demux");
    let stderr = if video_debug_enabled() {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open("/media/developer/com.denisefremov.luma/luma-demux.log")
            .ok()
            .map_or_else(Stdio::null, Stdio::from)
    } else {
        Stdio::null()
    };
    let mut cmd = Command::new(demux);
    let is_hevc = entry.is_hevc();
    cmd.arg(if is_hevc { "h265" } else { "h264" })
        .arg(&entry.url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr);
    if !is_hevc && cached_h264_tuning().fixed_30fps {
        cmd.env("LUMA_H264_FIXED_30", "1");
    }
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| e.to_string())
}

fn kill_child(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs on the transition worker thread so closing the previous NDL session,
/// initializing the next one, and spawning `luma-demux` never stall the UI.
/// When no prefetched demuxer is available, `luma-demux` starts first so
/// GStreamer init and DNS/TLS/moov fetch overlap with NDL teardown and open.
fn start_session(
    fns: LibFns,
    index: usize,
    old: Option<ActiveSession>,
    cached: Option<Child>,
) -> Result<ActiveSession, String> {
    let entry = crate::video_catalog::all()
        .get(index)
        .ok_or("Invalid video")?;
    let url = &entry.url;
    if !url.starts_with("https://") || url.len() > 2048 || url.contains(['\n', '\r', '\0']) {
        if let Some(old) = old {
            old.close(fns.close);
        }
        if let Some(child) = cached {
            kill_child(child);
        }
        return Err("Invalid streaming URL".into());
    }
    let mut child = match cached {
        Some(child) => child,
        None => match spawn_demux(index) {
            Ok(child) => child,
            Err(e) => {
                if let Some(old) = old {
                    old.close(fns.close);
                }
                return Err(e);
            }
        },
    };
    if let Some(old) = old {
        old.close(fns.close);
    }
    log_transition_event(index, "open_begin");
    let app = CString::new("com.denisefremov.luma").unwrap();
    let is_hevc = entry.is_hevc();
    let codec = if is_hevc { "H265" } else { "H264" };
    let codec_c = CString::new(codec).unwrap();
    let tuning = if codec == "H264" {
        cached_h264_tuning()
    } else {
        H264Tuning::default()
    };
    let (init_w, init_h) = if entry.source == "4K OLED" {
        (3840, 2160)
    } else {
        (1920, 1080)
    };
    let handle = unsafe { (fns.open)(app.as_ptr(), init_w, init_h, codec_c.as_ptr()) };
    if handle.is_null() {
        kill_child(child);
        return Err("Hardware SMP exported-window Load failed".into());
    }
    if codec == "H264" {
        if let Some(threshold) = tuning.drop_threshold {
            let rc = unsafe { (fns.set_drop)(handle, threshold) };
            eprintln!("H264 NDL drop threshold={threshold} rc={rc}");
        }
        if video_debug_enabled() {
            eprintln!(
                "H264 tuning: lead={}ms decode_pts={} retry={}ms fixed_30fps={}",
                tuning.lead_ms, tuning.use_decode_pts, tuning.retry_ms, tuning.fixed_30fps
            );
        }
    }
    log_transition_event(index, "load_ok");
    let Some(stdout) = child.stdout.take() else {
        kill_child(child);
        unsafe { (fns.close)(handle) };
        return Err("No video stream pipe".into());
    };
    let stopping = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let reader_stopping = Arc::clone(&stopping);
    let reader_finished = Arc::clone(&finished);
    let feed = fns.feed;
    let metrics = fns.metrics;
    let metric_source = CString::new(entry.source.clone()).unwrap();
    let metric_codec = codec_c;
    let handle_addr = handle as usize;
    let metric_index = index as c_int;
    let reader = thread::spawn(move || {
        let mut stdout = BufReader::with_capacity(PIPE_BUF_BYTES, stdout);
        let mut magic = [0u8; 4];
        if stdout.read_exact(&mut magic).is_err() {
            log_transition_event(metric_index as usize, "pipe_eof");
        } else if &magic == b"LVID" || &magic == b"LVI2" {
            let has_separate_pts = &magic == b"LVI2";
            let started = Instant::now();
            let mut window_start = started;
            let mut au_count = 0u32;
            let mut first_feed_emitted = false;
            let mut retry_count = 0u32;
            let mut error_count = 0u32;
            let mut lateness_total = 0.0f64;
            let mut lateness_max = 0.0f64;
            let mut max_au = 0usize;
            while !reader_stopping.load(Ordering::Relaxed) {
                let mut hdr = [0u8; 12];
                if stdout.read_exact(&mut hdr).is_err() {
                    log_transition_event(metric_index as usize, "pipe_eof");
                    break;
                }
                let len = u32::from_le_bytes(hdr[..4].try_into().unwrap()) as usize;
                let decode_ns = u64::from_le_bytes(hdr[4..].try_into().unwrap());
                let mut pts = decode_ns;
                if has_separate_pts {
                    let mut display = [0u8; 8];
                    if stdout.read_exact(&mut display).is_err() {
                        break;
                    }
                    pts = u64::from_le_bytes(display);
                }
                if len == 0
                    || len > 2 * 1024 * 1024
                    || pts > 1000 * 3600 * 1_000_000_000
                    || decode_ns > 1000 * 3600 * 1_000_000_000
                {
                    log_transition_event(metric_index as usize, "pipe_eof");
                    break;
                }
                let mut access_unit = vec![0u8; len];
                if stdout.read_exact(&mut access_unit).is_err() {
                    log_transition_event(metric_index as usize, "pipe_eof");
                    break;
                }
                // Source PTS is normalized by the demuxer. Pace compressed
                // packets by their natural timestamps, never force 15 fps.
                // Only H.264 changes: pace by monotonically increasing
                // decode time, pass the original presentation time to NDL.
                // Keep ~250 ms queued to absorb network/thread jitter.
                // HEVC/Amazon stays bit-for-bit on its proven schedule.
                let schedule_ns = crate::video_catalog::video_feed_schedule_ns(
                    decode_ns,
                    has_separate_pts,
                    tuning.lead_ms,
                );
                let wait_until = started + Duration::from_nanos(schedule_ns);
                while Instant::now() < wait_until && !reader_stopping.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(3));
                }
                if reader_stopping.load(Ordering::Relaxed) {
                    break;
                }
                let lateness_ms = Instant::now()
                    .saturating_duration_since(wait_until)
                    .as_secs_f64()
                    * 1000.0;
                lateness_total += lateness_ms;
                lateness_max = lateness_max.max(lateness_ms);
                max_au = max_au.max(len);
                loop {
                    let rc = unsafe {
                        feed(
                            handle_addr as *mut c_void,
                            access_unit.as_ptr().cast(),
                            access_unit.len(),
                            if has_separate_pts && tuning.use_decode_pts {
                                decode_ns as i64
                            } else {
                                pts as i64
                            },
                        )
                    };
                    if rc == 0 {
                        if !first_feed_emitted {
                            log_transition_event(metric_index as usize, "first_feed");
                            first_feed_emitted = true;
                        }
                        au_count += 1;
                        break;
                    }
                    if rc < 0 {
                        error_count += 1;
                        reader_stopping.store(true, Ordering::Relaxed);
                        break;
                    }
                    if reader_stopping.load(Ordering::Relaxed) {
                        break;
                    }
                    retry_count += 1;
                    if has_separate_pts && tuning.retry_ms == 0 {
                        thread::yield_now();
                    } else {
                        thread::sleep(Duration::from_millis(if has_separate_pts {
                            tuning.retry_ms
                        } else {
                            5
                        }));
                    }
                }
                if window_start.elapsed() >= Duration::from_secs(1) {
                    unsafe {
                        metrics(
                            handle_addr as *mut c_void,
                            metric_index,
                            metric_source.as_ptr(),
                            metric_codec.as_ptr(),
                            au_count,
                            retry_count,
                            error_count,
                            lateness_total / f64::from(au_count.max(1)),
                            lateness_max,
                            max_au,
                        );
                    }
                    window_start = Instant::now();
                    au_count = 0;
                    retry_count = 0;
                    error_count = 0;
                    lateness_total = 0.0;
                    lateness_max = 0.0;
                    max_au = 0;
                }
            }
        }
        reader_finished.store(true, Ordering::Relaxed);
    });
    eprintln!(
        "Luma SMP hardware stream started: {} ({}); original video bits",
        index, entry.name
    );
    Ok(ActiveSession {
        index,
        handle: NdlHandle(handle),
        child: Some(child),
        reader: Some(reader),
        stopping,
        finished,
        first_playing: None,
        clip_ended: false,
    })
}

pub struct Player {
    lib: *mut c_void,
    fns: LibFns,
    session: Option<ActiveSession>,
    switching: Option<Transition>,
    retry_at: Instant,
    prepared_next: Option<Prepared>,
    prepared_prev: Option<Prepared>,
    early_demux: Option<Prepared>,
    next_choice_cache: crate::video_catalog::NextChoiceCache,
    prev_choice_cache: crate::video_catalog::NextChoiceCache,
    /// Wanted clip that differs from the open one, and since when.
    pending: Option<(usize, Instant)>,
    /// Set once the UI was told to cover the plane for a clip swap.
    cover_requested: Option<Instant>,
    /// Clip whose last start failed; only it waits for `retry_at`.
    failed: Option<usize>,
    /// Consecutive non-completed streams before pausing retries.
    failed_streak: u8,
    /// Viewer is on the Next Video control: keep next and previous streams ready.
    eager_next: bool,
}
impl Player {
    pub fn new() -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let path = exe
            .parent()
            .ok_or("No application directory")?
            .join("lib/libluma_hwplayer.so");
        let c = CString::new(path.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
        let lib = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return Err(format!("Cannot load hardware wallpaper: {}", dlerror()));
        }
        unsafe fn function(lib: *mut c_void, name: &str) -> Result<*mut c_void, String> {
            let c = CString::new(name).map_err(|e| e.to_string())?;
            let ptr = unsafe { libc::dlsym(lib, c.as_ptr()) };
            if ptr.is_null() {
                return Err(format!("{name}: {}", dlerror()));
            }
            Ok(ptr)
        }
        let resolved = unsafe {
            let a = function(lib, "luma_hw_open");
            let b = function(lib, "luma_hw_feed");
            let c = function(lib, "luma_hw_close");
            let d = function(lib, "luma_hw_ended");
            let e = function(lib, "luma_hw_frames_rendered");
            let f = function(lib, "luma_hw_metrics");
            let g = function(lib, "luma_hw_set_drop_threshold");
            match (a, b, c, d, e, f, g) {
                (Ok(a), Ok(b), Ok(c), Ok(d), Ok(e), Ok(f), Ok(g)) => Ok(LibFns {
                    open: std::mem::transmute::<*mut c_void, Open>(a),
                    feed: std::mem::transmute::<*mut c_void, Feed>(b),
                    close: std::mem::transmute::<*mut c_void, Close>(c),
                    ended: std::mem::transmute::<*mut c_void, Ended>(d),
                    rendered: std::mem::transmute::<*mut c_void, Rendered>(e),
                    metrics: std::mem::transmute::<*mut c_void, Metrics>(f),
                    set_drop: std::mem::transmute::<*mut c_void, SetDrop>(g),
                }),
                other => Err(format!(
                    "Symbols missing: {:?}",
                    other
                        .0
                        .err()
                        .or_else(|| other.1.err())
                        .or_else(|| other.2.err())
                        .or_else(|| other.3.err())
                        .or_else(|| other.4.err())
                        .or_else(|| other.5.err())
                        .or_else(|| other.6.err())
                )),
            }
        };
        let fns = match resolved {
            Ok(f) => f,
            Err(e) => {
                unsafe { libc::dlclose(lib) };
                return Err(e);
            }
        };
        Ok(Self {
            lib,
            fns,
            session: None,
            switching: None,
            retry_at: Instant::now(),
            prepared_next: None,
            prepared_prev: None,
            early_demux: None,
            next_choice_cache: crate::video_catalog::NextChoiceCache::default(),
            prev_choice_cache: crate::video_catalog::NextChoiceCache::default(),
            pending: None,
            cover_requested: None,
            failed: None,
            failed_streak: 0,
            eager_next: false,
        })
    }
    /// True while the live plane should be visible: it has a frame and no
    /// clip swap is about to close it or currently transitioning.
    pub fn showing(&self) -> bool {
        self.active() && self.cover_requested.is_none() && self.switching.is_none()
    }
    /// A wanted clip is waiting to settle, for its cover frame, or switching.
    pub fn swap_pending(&self) -> bool {
        self.switching.is_some()
            || self
                .pending
                .is_some_and(|(index, _)| self.failed != Some(index))
            || self.cover_requested.is_some()
    }
    pub fn set_eager_next(&mut self, eager: bool) {
        self.eager_next = eager;
        if !eager {
            self.prepared_prev = None;
        }
    }
    pub fn name(&self, index: usize) -> &str {
        crate::video_catalog::all()
            .get(index)
            .map_or("Video wallpaper", |v| v.name.as_str())
    }
    pub fn len(&self) -> usize {
        crate::video_catalog::all().len()
    }
    pub fn active(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.active(self.fns.rendered))
    }
    /// Synchronously stops any in-flight transition and active NDL session.
    /// Required before `uMediaServer` claims the main scaler or before `dlclose`.
    pub fn stop(&mut self) {
        self.prepared_next = None;
        self.prepared_prev = None;
        self.early_demux = None;
        self.pending = None;
        self.cover_requested = None;
        if let Some(transition) = self.switching.take() {
            if let Ok(Ok(session)) = transition.rx.recv() {
                session.close(self.fns.close);
            }
            let _ = transition.handle.join();
        }
        self.stop_session();
    }
    fn stop_session(&mut self) {
        if let Some(session) = self.session.take() {
            session.close(self.fns.close);
        }
        self.cover_requested = None;
    }
    fn poll_transition(&mut self) {
        let Some(transition) = self.switching.as_ref() else {
            return;
        };
        let outcome = match transition.rx.try_recv() {
            Ok(outcome) => outcome,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Hardware wallpaper worker disconnected".into())
            }
        };
        let transition = self.switching.take().unwrap();
        let _ = transition.handle.join();
        self.cover_requested = None;
        match outcome {
            Ok(session) => {
                self.session = Some(session);
                self.failed = None;
            }
            Err(e) => {
                eprintln!("Hardware wallpaper start failed: {e}");
                self.failed = Some(transition.target);
                self.retry_at = Instant::now() + RETRY_BACKOFF;
            }
        }
    }
    fn has_prepared(&self, index: usize) -> bool {
        self.early_demux.as_ref().is_some_and(|p| p.index == index)
            || self
                .prepared_next
                .as_ref()
                .is_some_and(|p| p.index == index)
            || self
                .prepared_prev
                .as_ref()
                .is_some_and(|p| p.index == index)
    }
    fn take_prepared(&mut self, index: usize) -> Option<Child> {
        let mut cached = None;
        if let Some(mut prepared) = self.early_demux.take()
            && prepared.index == index
        {
            cached = prepared.child.take();
        }
        if let Some(mut prepared) = self.prepared_next.take()
            && cached.is_none()
            && prepared.index == index
        {
            cached = prepared.child.take();
        }
        if let Some(mut prepared) = self.prepared_prev.take()
            && cached.is_none()
            && prepared.index == index
        {
            cached = prepared.child.take();
        }
        cached
    }
    fn begin_switch(&mut self, index: usize) {
        let cached = self.take_prepared(index);
        let old = self.session.take();
        let fns = self.fns;
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = start_session(fns, index, old, cached);
            let _ = tx.send(result);
        });
        self.switching = Some(Transition {
            target: index,
            rx,
            handle,
        });
        self.pending = None;
    }
    fn maybe_prefetch(
        &mut self,
        index: usize,
        started: Instant,
        excluded: &std::collections::BTreeSet<String>,
        shuffle: bool,
        seed: u64,
    ) {
        let key = crate::video_catalog::NextChoiceKey::new(index, excluded, shuffle, seed);
        let key_changed = self.next_choice_cache.key() != Some(key);
        let next = self.next_choice_cache.resolve(key, || {
            crate::video_catalog::next_choice(index, excluded, shuffle, seed)
        });
        // A changed selection/shuffle/seed invalidates any child prepared for
        // the previous playlist, so it cannot be used after preferences change.
        if key_changed
            || self
                .prepared_next
                .as_ref()
                .is_some_and(|p| p.spawned.elapsed() >= PREPARED_MAX_AGE)
        {
            self.prepared_next = None;
        }
        if key_changed
            || self
                .prepared_prev
                .as_ref()
                .is_some_and(|p| p.spawned.elapsed() >= PREPARED_MAX_AGE)
        {
            self.prepared_prev = None;
        }
        let duration = crate::video_catalog::duration_seconds(index);
        let near_end = duration.is_some_and(|d| {
            crate::video_catalog::should_prefetch_near_end(d, started.elapsed().as_secs_f64())
        });
        if self.prepared_next.is_none()
            && (near_end || self.eager_next)
            && let Some((next_idx, _)) = next
            && next_idx != index
            && let Ok(child) = spawn_demux(next_idx)
        {
            self.prepared_next = Some(Prepared {
                index: next_idx,
                child: Some(child),
                spawned: Instant::now(),
            });
            if video_debug_enabled() {
                eprintln!("Prefetched next stream {next_idx}");
            }
        }
        // When the viewer is browsing VideoTitle, also keep the previous clip
        // warm so pressing Left starts immediately.
        if self.eager_next && self.prepared_prev.is_none() {
            let prev = self.prev_choice_cache.resolve(key, || {
                crate::video_catalog::prev_choice(index, excluded, shuffle, seed)
            });
            let next_idx = next.map(|(n, _)| n);
            if let Some((prev_idx, _)) = prev
                && prev_idx != index
                && Some(prev_idx) != next_idx
                && let Ok(child) = spawn_demux(prev_idx)
            {
                self.prepared_prev = Some(Prepared {
                    index: prev_idx,
                    child: Some(child),
                    spawned: Instant::now(),
                });
                if video_debug_enabled() {
                    eprintln!("Prefetched previous stream {prev_idx}");
                }
            }
        }
    }
    pub fn tick(
        &mut self,
        wanted: Option<usize>,
        excluded: &std::collections::BTreeSet<String>,
        shuffle: bool,
        seed: u64,
    ) -> Option<usize> {
        let Some(index) = wanted else {
            if self.session.is_some() || self.switching.is_some() {
                self.stop();
            }
            return None;
        };
        self.poll_transition();
        if let Some(transition) = self.switching.as_ref() {
            if transition.target != index {
                self.pending.get_or_insert((index, Instant::now()));
            }
            return None;
        }
        if self.session.as_ref().map(|s| s.index) != Some(index) {
            let now = Instant::now();
            let since = match self.pending {
                Some((pending, since)) if pending == index => since,
                _ => {
                    self.pending = Some((index, now));
                    self.early_demux = None;
                    now
                }
            };
            // A live clip keeps playing until the viewer stops skipping;
            // nothing else delays a swap. Only a failed clip backs off.
            let live = self.session.as_ref().is_some_and(|s| !s.clip_ended);
            if live && now.duration_since(since) < SETTLE {
                return None;
            }
            if self.failed == Some(index) && now < self.retry_at {
                return None;
            }
            if self.session.is_some() && self.active() {
                let covered = *self.cover_requested.get_or_insert(now);
                // Overlap cold demux startup with the cover-frame wait so DNS/TLS
                // begins immediately while the UI paints the next still.
                if !self.has_prepared(index)
                    && let Ok(child) = spawn_demux(index)
                {
                    self.early_demux = Some(Prepared {
                        index,
                        child: Some(child),
                        spawned: now,
                    });
                }
                if now.duration_since(covered) < COVER {
                    return None;
                }
            }
            self.begin_switch(index);
            return None;
        }
        self.pending = None;
        self.early_demux = None;
        let rendered = self.fns.rendered;
        let ended = self.fns.ended;
        let (is_active, is_ended, started) = {
            let session = self.session.as_mut().unwrap();
            if session.clip_ended {
                return None;
            }
            let active = session.active(rendered);
            if active && session.first_playing.is_none() {
                session.first_playing = Some(Instant::now());
                self.failed_streak = 0;
            }
            (active, session.ended(ended), session.first_playing)
        };
        if let Some(started) = started {
            self.maybe_prefetch(index, started, excluded, shuffle, seed);
        }
        if is_ended {
            let next = crate::video_catalog::next_index(index, excluded, shuffle, seed)
                .filter(|next| *next != index);
            if is_active && next.is_some() {
                // Leave the finished clip's last frame on the plane; the swap
                // covers it with the next still before closing the session.
                self.failed_streak = 0;
                if let Some(session) = self.session.as_mut() {
                    session.clip_ended = true;
                }
                return next;
            }
            self.stop_session();
            if !is_active {
                self.prepared_next = None;
                self.prepared_prev = None;
                self.failed = Some(index);
                self.retry_at = Instant::now() + RETRY_BACKOFF;
                self.failed_streak = self.failed_streak.saturating_add(1);
                // Skip past a broken URL right away (up to 3 in a row); if everything
                // fails, back off 12s instead of spinning through the whole catalog offline.
                if self.failed_streak <= 3 {
                    return next;
                }
            }
        }
        None
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
        unsafe { libc::dlclose(self.lib) };
    }
}
fn dlerror() -> String {
    unsafe {
        let s = libc::dlerror();
        if s.is_null() {
            "Unknown loader error".into()
        } else {
            std::ffi::CStr::from_ptr(s).to_string_lossy().into_owned()
        }
    }
}
