//! Source metadata and stable-id selection for streaming wallpapers.
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
    sync::{
        OnceLock,
        atomic::{AtomicPtr, Ordering},
    },
};

#[derive(Clone, Debug, Deserialize)]
pub struct Video {
    pub name: String,
    pub source: String,
    /// Streamed by the hardware wallpaper on the TV. May be empty when `resolve_url` is set.
    #[serde(default)]
    pub url: String,
    pub id: String,
    pub category: String,
    /// Scored dark/dim from its bundled thumbnail for night-time viewing.
    #[serde(default)]
    pub dark: bool,
    /// Optional explicit video codec (e.g. `"H265"` for non-Amazon HEVC streams).
    #[serde(default)]
    pub codec: Option<String>,
    /// Minimum playback window in seconds before advancing to the next wallpaper.
    /// Short clips with this set replay seamlessly until the window elapses.
    #[serde(default)]
    pub loop_seconds: Option<f64>,
    /// Optional companion-server resolver endpoint for on-demand YouTube streams.
    #[serde(default)]
    pub resolve_url: Option<String>,
    /// Optional dynamic thumbnail JPEG URL on the companion server.
    #[serde(default)]
    pub thumb_url: Option<String>,
    /// Optional dynamic still JPEG URL on the companion server.
    #[serde(default)]
    pub still_url: Option<String>,
    /// Optional duration reported by a remote catalog (seconds).
    #[serde(default)]
    pub duration: Option<f64>,
    /// Original index inside the bundled `video_catalog.json` (used for bundled posters).
    #[serde(skip)]
    pub builtin_index: Option<usize>,
}

impl Video {
    #[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
    pub fn is_hevc(&self) -> bool {
        self.codec.as_deref() == Some("H265") || self.source == "Amazon"
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RemoteOverride {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub dark: Option<bool>,
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub loop_seconds: Option<f64>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub resolve_url: Option<String>,
    #[serde(default)]
    pub thumb_url: Option<String>,
    #[serde(default)]
    pub still_url: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RemoteCatalog {
    #[serde(default)]
    pub disabled_ids: Vec<String>,
    #[serde(default)]
    pub overrides: BTreeMap<String, RemoteOverride>,
    #[serde(default)]
    pub items: Vec<Video>,
}

struct ActiveCatalog {
    videos: &'static [Video],
    durations: &'static [Option<f64>],
}

fn builtin_catalog() -> &'static ActiveCatalog {
    static BUILTIN: OnceLock<ActiveCatalog> = OnceLock::new();
    BUILTIN.get_or_init(|| {
        let mut videos: Vec<Video> = serde_json::from_str(include_str!("video_catalog.json"))
            .expect("The wallpaper catalog must be valid JSON");
        for (i, video) in videos.iter_mut().enumerate() {
            video.builtin_index = Some(i);
        }
        let durations: Vec<Option<f64>> =
            serde_json::from_str(include_str!("video_durations.json"))
                .expect("Invalid clip-duration manifest");
        ActiveCatalog {
            videos: Box::leak(videos.into_boxed_slice()),
            durations: Box::leak(durations.into_boxed_slice()),
        }
    })
}

static ACTIVE_CATALOG: AtomicPtr<ActiveCatalog> = AtomicPtr::new(std::ptr::null_mut());

fn active_catalog() -> &'static ActiveCatalog {
    let ptr = ACTIVE_CATALOG.load(Ordering::Acquire);
    if ptr.is_null() {
        builtin_catalog()
    } else {
        // SAFETY: pointers stored in ACTIVE_CATALOG are leaked for `'static`
        // and never mutated or deallocated after publication.
        unsafe { &*ptr }
    }
}

/// Merge a companion server's `catalog.json` payload on top of the built-in catalog.
/// Pure and side-effect-free so unit tests can run safely in parallel.
pub fn merge_remote_catalog(
    builtin: &[Video],
    builtin_durations: &[Option<f64>],
    remote: &RemoteCatalog,
) -> (Vec<Video>, Vec<Option<f64>>) {
    let disabled: HashSet<&str> = remote.disabled_ids.iter().map(String::as_str).collect();
    let mut videos = Vec::with_capacity(builtin.len() + remote.items.len());
    let mut durations = Vec::with_capacity(builtin.len() + remote.items.len());
    let mut seen_ids = HashSet::with_capacity(builtin.len() + remote.items.len());

    for (bi, base) in builtin.iter().enumerate() {
        if disabled.contains(base.id.as_str()) {
            continue;
        }
        let mut video = base.clone();
        video.builtin_index = Some(bi);
        let mut dur = builtin_durations.get(bi).copied().flatten();
        if let Some(ov) = remote.overrides.get(&video.id) {
            if let Some(name) = ov.name.as_deref().filter(|s| !s.trim().is_empty()) {
                video.name = name.trim().to_owned();
            }
            if let Some(source) = ov.source.as_deref().filter(|s| !s.trim().is_empty()) {
                video.source = source.trim().to_owned();
            }
            if let Some(cat) = ov.category.as_deref().filter(|s| !s.trim().is_empty()) {
                video.category = cat.trim().to_owned();
            }
            if let Some(dark) = ov.dark {
                video.dark = dark;
            }
            if let Some(codec) = ov.codec.as_deref().filter(|s| !s.trim().is_empty()) {
                video.codec = Some(codec.trim().to_ascii_uppercase());
            }
            if let Some(loop_s) = ov.loop_seconds.filter(|v| v.is_finite() && *v >= 0.0) {
                video.loop_seconds = (loop_s > 0.0).then_some(loop_s);
            }
            if let Some(url) = ov
                .url
                .as_deref()
                .filter(|u| crate::model::is_allowed_stream_url(u))
            {
                video.url = url.to_owned();
            }
            if let Some(res) = ov
                .resolve_url
                .as_deref()
                .filter(|u| crate::model::is_allowed_stream_url(u))
            {
                video.resolve_url = Some(res.to_owned());
            }
            if let Some(thumb) = ov
                .thumb_url
                .as_deref()
                .filter(|u| crate::model::is_allowed_stream_url(u))
            {
                video.thumb_url = Some(thumb.to_owned());
            }
            if let Some(still) = ov
                .still_url
                .as_deref()
                .filter(|u| crate::model::is_allowed_stream_url(u))
            {
                video.still_url = Some(still.to_owned());
            }
            if let Some(d) = ov.duration.filter(|v| v.is_finite() && *v > 0.0) {
                dur = Some(d);
                video.duration = Some(d);
            }
        }
        seen_ids.insert(video.id.clone());
        videos.push(video);
        durations.push(dur);
    }

    for mut item in remote.items.iter().cloned() {
        let id = item.id.trim();
        if id.is_empty() || disabled.contains(id) || seen_ids.contains(id) {
            continue;
        }
        let has_direct = crate::model::is_allowed_stream_url(&item.url);
        let has_resolve = item
            .resolve_url
            .as_deref()
            .is_some_and(crate::model::is_allowed_stream_url);
        if !has_direct && !has_resolve {
            continue;
        }
        if !has_direct {
            item.url.clear();
        }
        if !has_resolve {
            item.resolve_url = None;
        }
        if item
            .thumb_url
            .as_deref()
            .is_some_and(|u| !crate::model::is_allowed_stream_url(u))
        {
            item.thumb_url = None;
        }
        if item
            .still_url
            .as_deref()
            .is_some_and(|u| !crate::model::is_allowed_stream_url(u))
        {
            item.still_url = None;
        }
        item.builtin_index = None;
        let dur = item.duration.filter(|v| v.is_finite() && *v > 0.0);
        seen_ids.insert(item.id.clone());
        videos.push(item);
        durations.push(dur);
    }

    if videos.is_empty() {
        return (builtin.to_vec(), builtin_durations.to_vec());
    }
    (videos, durations)
}

/// Apply a fetched companion catalog JSON string to the live in-process catalog.
/// Returns `(total_clips, dynamic_added)` on success.
pub fn apply_remote_catalog_json(raw: &str) -> Result<(usize, usize), String> {
    let remote: RemoteCatalog =
        serde_json::from_str(raw).map_err(|e| format!("Invalid wallpaper catalog JSON: {e}"))?;
    let base = builtin_catalog();
    let (videos, durations) = merge_remote_catalog(base.videos, base.durations, &remote);
    let total = videos.len();
    let dynamic_added = videos.iter().filter(|v| v.builtin_index.is_none()).count();
    let leaked_videos: &'static [Video] = Box::leak(videos.into_boxed_slice());
    let leaked_durations: &'static [Option<f64>] = Box::leak(durations.into_boxed_slice());
    let next = Box::into_raw(Box::new(ActiveCatalog {
        videos: leaked_videos,
        durations: leaked_durations,
    }));
    ACTIVE_CATALOG.store(next, Ordering::Release);
    Ok((total, dynamic_added))
}

/// Revert back to the bundled built-in catalog.
pub fn reset_to_builtin() {
    ACTIVE_CATALOG.store(std::ptr::null_mut(), Ordering::Release);
}

/// Safe filesystem stem for a wallpaper item ID.
pub fn safe_cache_key(id: &str) -> Option<String> {
    if id.is_empty() || id.len() > 128 || id.contains("..") {
        return None;
    }
    if id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        Some(id.to_owned())
    } else {
        None
    }
}

/// Directory storing the cached remote `catalog.json` and dynamic JPEG posters.
pub fn wallpaper_cache_dir() -> PathBuf {
    if std::path::Path::new("/media/developer/com.denisefremov.luma").exists() {
        PathBuf::from("/media/developer/com.denisefremov.luma/wallpaper-cache")
    } else {
        std::env::temp_dir().join("luma-wallpaper-cache")
    }
}

/// Target file path inside `wallpaper_cache_dir()` for a dynamic clip's poster.
pub fn poster_cache_target(id: &str, is_still: bool) -> Option<PathBuf> {
    let key = safe_cache_key(id)?;
    let prefix = if is_still { "still" } else { "thumb" };
    Some(wallpaper_cache_dir().join(format!("{prefix}-{key}.jpg")))
}

/// Returns the cached dynamic poster path if it already exists on disk.
pub fn cached_poster_path(id: &str, is_still: bool) -> Option<PathBuf> {
    let path = poster_cache_target(id, is_still)?;
    path.is_file().then_some(path)
}

pub const NIGHT_START_HOUR: u8 = 19;
pub const NIGHT_END_HOUR: u8 = 6;
pub const fn is_dark_hour(hour: u8) -> bool {
    hour >= NIGHT_START_HOUR || hour < NIGHT_END_HOUR
}
pub fn is_dark(index: usize) -> bool {
    all().get(index).is_some_and(|v| v.dark)
}
pub fn has_dark_selected(excluded: &BTreeSet<String>) -> bool {
    all().iter().any(|v| v.dark && !excluded.contains(&v.id))
}
pub fn has_bright_selected(excluded: &BTreeSet<String>) -> bool {
    all().iter().any(|v| !v.dark && !excluded.contains(&v.id))
}
/// Returns the active exclusion set.
/// - When `night_mode` is off, the user's full selected set plays anytime.
/// - During night hours (7 PM–6 AM) with `night_mode` on, only dark high-black
///   OLED clips play (falling back to `excluded` if every dark clip is excluded).
/// - During daytime (6 AM–7 PM) with `night_mode` on, only bright/daytime clips
///   play (falling back to `excluded` if every bright clip is excluded).
pub fn effective_excluded_for_mode(
    excluded: &BTreeSet<String>,
    night_mode: bool,
    dark_hour: bool,
) -> std::borrow::Cow<'_, BTreeSet<String>> {
    if !night_mode {
        return std::borrow::Cow::Borrowed(excluded);
    }
    if dark_hour {
        if !has_dark_selected(excluded) {
            return std::borrow::Cow::Borrowed(excluded);
        }
        let mut filtered = excluded.clone();
        for video in all() {
            if !video.dark {
                filtered.insert(video.id.clone());
            }
        }
        std::borrow::Cow::Owned(filtered)
    } else {
        if !has_bright_selected(excluded) {
            return std::borrow::Cow::Borrowed(excluded);
        }
        let mut filtered = excluded.clone();
        for video in all() {
            if video.dark {
                filtered.insert(video.id.clone());
            }
        }
        std::borrow::Cow::Owned(filtered)
    }
}
/// Returns the active exclusion set for dark-only filtering (kept for direct callers).
#[cfg(test)]
pub fn effective_excluded(
    excluded: &BTreeSet<String>,
    dark_only: bool,
) -> std::borrow::Cow<'_, BTreeSet<String>> {
    if !dark_only {
        return std::borrow::Cow::Borrowed(excluded);
    }
    effective_excluded_for_mode(excluded, true, true)
}
pub const ALL_SOURCES: u8 = 0b1_1111;
pub const FILTERS: [(&str, &str); 6] = [
    ("All", ""),
    ("Apple", "Apple"),
    ("Amazon", "Amazon"),
    ("Aerial Community", "Community (Aerial)"),
    ("RobinFrcd", "Community (RobinFrcd)"),
    ("4K OLED", "4K OLED"),
];

pub fn all() -> &'static [Video] {
    active_catalog().videos
}
pub fn source_bit(filter_index: usize) -> Option<u8> {
    match filter_index {
        0 => Some(ALL_SOURCES),
        1..=5 => Some(1 << (filter_index - 1)),
        _ => None,
    }
}
pub fn filtered(mask: u8) -> Vec<usize> {
    all()
        .iter()
        .enumerate()
        .filter_map(|(i, video)| {
            let bit = match video.source.as_str() {
                "Apple" => 1,
                "Amazon" => 2,
                "Community (Aerial)" => 4,
                "Community (RobinFrcd)" => 8,
                "4K OLED" => 16,
                _ => 0,
            };
            (mask & bit != 0).then_some(i)
        })
        .collect()
}
pub fn display_filter(filter_index: usize) -> Vec<usize> {
    filtered(source_bit(filter_index).unwrap_or(ALL_SOURCES))
}
pub fn selected(excluded: &BTreeSet<String>) -> Vec<usize> {
    all()
        .iter()
        .enumerate()
        .filter_map(|(i, v)| (!excluded.contains(&v.id)).then_some(i))
        .collect()
}
pub fn selected_count(excluded: &BTreeSet<String>) -> usize {
    all().len() - all().iter().filter(|v| excluded.contains(&v.id)).count()
}
pub fn toggle(excluded: &mut BTreeSet<String>, index: usize) -> bool {
    let Some(video) = all().get(index) else {
        return false;
    };
    if excluded.contains(&video.id) {
        excluded.remove(&video.id)
    } else if selected_count(excluded) > 1 {
        excluded.insert(video.id.clone())
    } else {
        false
    }
}
pub fn groups(filter: usize) -> Vec<(String, String, Vec<usize>)> {
    let mut result: Vec<(String, String, Vec<usize>)> = vec![];
    for index in display_filter(filter) {
        let v = &all()[index];
        if let Some(group) = result
            .iter_mut()
            .find(|g| g.0 == v.source && g.1 == v.category)
        {
            group.2.push(index);
        } else {
            result.push((v.source.clone(), v.category.clone(), vec![index]));
        }
    }
    result
}
#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
pub fn duration_seconds(index: usize) -> Option<f64> {
    active_catalog().durations.get(index).copied().flatten()
}
/// SplitMix64 finalizer so consecutive seeds produce independent permutations.
pub fn mix_seed(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}
/// Generates a fresh well-mixed shuffle seed distinct from `previous`.
pub fn fresh_seed(previous: u64) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let candidate = mix_seed(nanos ^ previous.rotate_left(17));
    if candidate == previous {
        mix_seed(candidate.wrapping_add(1))
    } else {
        candidate
    }
}
fn shuffled(mut items: Vec<usize>, seed: u64, last: Option<usize>) -> Vec<usize> {
    let mut state = mix_seed(seed);
    for i in (1..items.len()).rev() {
        state = state.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^= z >> 31;
        let j = (z % (i + 1) as u64) as usize;
        items.swap(i, j);
    }
    if items.len() > 1 && last == items.first().copied() {
        items.swap(0, 1);
    }
    items
}
pub fn playlist(excluded: &BTreeSet<String>, shuffle: bool, seed: u64) -> Vec<usize> {
    let items = selected(excluded);
    if !shuffle {
        return items;
    }
    let previous_last = if seed == 0 {
        None
    } else {
        shuffled(items.clone(), seed.wrapping_sub(1), None)
            .last()
            .copied()
    };
    shuffled(items, seed, previous_last)
}
pub fn selection_version(excluded: &BTreeSet<String>) -> u64 {
    let mut hasher = DefaultHasher::new();
    excluded.hash(&mut hasher);
    hasher.finish()
}

#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NextChoiceKey {
    pub current: usize,
    pub selection_version: u64,
    pub shuffle: bool,
    pub seed: u64,
}
#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
impl NextChoiceKey {
    pub fn new(current: usize, excluded: &BTreeSet<String>, shuffle: bool, seed: u64) -> Self {
        Self {
            current,
            selection_version: selection_version(excluded),
            shuffle,
            seed,
        }
    }
}

#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
#[derive(Default, Debug)]
pub struct NextChoiceCache {
    key: Option<NextChoiceKey>,
    value: Option<Option<(usize, u64)>>,
}
#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
impl NextChoiceCache {
    #[cfg(all(feature = "webos", target_os = "linux", target_arch = "arm"))]
    pub fn key(&self) -> Option<NextChoiceKey> {
        self.key
    }

    pub fn resolve<F>(&mut self, key: NextChoiceKey, compute: F) -> Option<(usize, u64)>
    where
        F: FnOnce() -> Option<(usize, u64)>,
    {
        if self.key == Some(key) {
            return self.value.flatten();
        }
        let value = compute();
        self.key = Some(key);
        self.value = Some(value);
        value
    }
}

/// Return both the exact prefetch target and the seed used at the next cycle.
pub fn next_choice(
    current: usize,
    excluded: &BTreeSet<String>,
    shuffle: bool,
    seed: u64,
) -> Option<(usize, u64)> {
    let items = playlist(excluded, shuffle, seed);
    if items.is_empty() {
        return None;
    }
    match items.iter().position(|&i| i == current) {
        Some(pos) if pos + 1 < items.len() => Some((items[pos + 1], seed)),
        Some(_) if shuffle => {
            let next_seed = seed.wrapping_add(1);
            Some((
                shuffled(selected(excluded), next_seed, Some(current))[0],
                next_seed,
            ))
        }
        Some(_) => Some((items[0], seed)),
        // If the current item was excluded, restart from the active playlist.
        // This preserves shuffle order instead of falling back to catalog order.
        None => Some((items[0], seed)),
    }
}
pub fn next_index(
    current: usize,
    excluded: &BTreeSet<String>,
    shuffle: bool,
    seed: u64,
) -> Option<usize> {
    next_choice(current, excluded, shuffle, seed).map(|(index, _)| index)
}

/// Previous clip in the active playlist along with the seed for its cycle.
pub fn prev_choice(
    current: usize,
    excluded: &BTreeSet<String>,
    shuffle: bool,
    seed: u64,
) -> Option<(usize, u64)> {
    let items = playlist(excluded, shuffle, seed);
    if items.is_empty() {
        return None;
    }
    match items.iter().position(|&i| i == current) {
        Some(pos) if pos > 0 => Some((items[pos - 1], seed)),
        Some(_) if shuffle => {
            let prev_seed = seed.wrapping_sub(1);
            let previous = playlist(excluded, true, prev_seed);
            let pick = previous
                .iter()
                .rev()
                .copied()
                .find(|&i| i != current)
                .unwrap_or(previous[0]);
            Some((pick, prev_seed))
        }
        Some(_) => Some((*items.last()?, seed)),
        None => Some((*items.last()?, seed)),
    }
}

/// Previous clip in the active playlist (wraps to the last one).
#[cfg(test)]
#[allow(dead_code)]
pub fn prev_index(
    current: usize,
    excluded: &BTreeSet<String>,
    shuffle: bool,
    seed: u64,
) -> Option<usize> {
    prev_choice(current, excluded, shuffle, seed).map(|(index, _)| index)
}

/// Hardware feed schedule, in nanoseconds since the decoder session started.
/// H.264 can be prefetched, but HEVC follows its original decode clock.
#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
pub fn video_feed_schedule_ns(decode_ns: u64, is_h264: bool, lead_ms: u64) -> u64 {
    if is_h264 {
        decode_ns.saturating_sub(lead_ms.saturating_mul(1_000_000))
    } else {
        decode_ns
    }
}

/// Whether playback is close enough to EOS to start prefetching the next clip.
/// Normal clips (> 15s) open 7s before EOS; short clips (<= 15s) open up to
/// 75% before EOS (at least 0.5s after playback starts) so loops stay warm.
#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
pub fn should_prefetch_near_end(duration_s: f64, elapsed_s: f64) -> bool {
    if !duration_s.is_finite() || duration_s <= 0.0 || !elapsed_s.is_finite() {
        return false;
    }
    let lead = if duration_s <= 15.0 {
        (duration_s * 0.75).min(7.0)
    } else {
        7.0
    };
    let trigger_at = (duration_s - lead).max(0.5);
    elapsed_s >= trigger_at
}

/// Minimum total playback time (seconds) before advancing past `index`.
#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
pub fn min_loop_seconds(index: usize) -> f64 {
    all()
        .get(index)
        .and_then(|v| v.loop_seconds)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0)
}

/// True when `index` finished before its minimum loop duration completed.
#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
pub fn should_replay_loop(index: usize, loop_elapsed_s: f64) -> bool {
    let target = min_loop_seconds(index);
    target > 0.0 && loop_elapsed_s.is_finite() && loop_elapsed_s + 1.0 < target
}

/// Choose whether near-end prefetch should warm `index` itself (for another
/// loop pass) or `next_index` (when the current pass completes the loop window).
#[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
pub fn loop_prefetch_target(
    index: usize,
    loop_elapsed_s: f64,
    clip_elapsed_s: f64,
    duration_s: f64,
    next_index: usize,
    eager_next: bool,
) -> usize {
    if eager_next {
        return next_index;
    }
    let remaining = (duration_s - clip_elapsed_s).max(0.0);
    if should_replay_loop(index, loop_elapsed_s + remaining) {
        index
    } else {
        next_index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefetch_duration_metadata_matches_catalog() {
        assert!(duration_seconds(0).is_some_and(|v| v > 60.0));
        assert_eq!(duration_seconds(139), None); // Amazon is untouched
        assert!(duration_seconds(251).is_some_and(|v| v > 45.0));
        assert!(duration_seconds(271).is_some_and(|v| v > 45.0));
        assert!(duration_seconds(289).is_some_and(|v| v > 10.0));
        assert!(duration_seconds(321).is_some_and(|v| v > 40.0));
        assert!(duration_seconds(333).is_some_and(|v| v > 40.0));
        assert_eq!(duration_seconds(334), None);
    }
    #[test]
    fn h264_timing_does_not_wrap_and_amazon_remains_unchanged() {
        assert_eq!(video_feed_schedule_ns(0, true, 250), 0);
        assert_eq!(video_feed_schedule_ns(100_000_000, true, 250), 0);
        assert_eq!(video_feed_schedule_ns(500_000_000, true, 250), 250_000_000);
        assert_eq!(video_feed_schedule_ns(500_000_000, true, 0), 500_000_000);
        assert_eq!(video_feed_schedule_ns(500_000_000, true, 1000), 0);
        assert_eq!(
            video_feed_schedule_ns(500_000_000, false, 1000),
            500_000_000
        );
        assert_eq!(video_feed_schedule_ns(u64::MAX, true, u64::MAX), 0);
    }
    #[test]
    fn metadata() {
        assert_eq!(all().len(), 334);
        assert_eq!(filtered(ALL_SOURCES).len(), 334);
        assert_eq!(filtered(1).len(), 139);
        assert_eq!(filtered(2).len(), 112);
        assert_eq!(filtered(4).len(), 20);
        assert_eq!(filtered(8).len(), 18);
        assert_eq!(filtered(16).len(), 45);
        assert_eq!(filtered(2 | 4).len(), 132);
        assert_eq!(filtered(16 | 1).len(), 184);
        assert!(all().iter().all(|v| v.url.starts_with("https://")));
        assert!(filtered(16).into_iter().all(|i| {
            let v = &all()[i];
            matches!(v.codec.as_deref(), Some("H264" | "H265"))
                && v.is_hevc() == (v.codec.as_deref() == Some("H265"))
        }));
        assert!(filtered(2).into_iter().all(|i| all()[i].is_hevc()));
        assert!(filtered(1).into_iter().all(|i| !all()[i].is_hevc()));
        assert!(
            all()
                .iter()
                .all(|v| v.name != "Big Buck Bunny 4K" && v.name != "Artemis I Orion in Space 4K")
        );
        assert_eq!(
            groups(1)
                .iter()
                .map(|g| (g.1.as_str(), g.2.len()))
                .collect::<Vec<_>>(),
            vec![
                ("Space", 23),
                ("Landscapes", 65),
                ("Cities", 30),
                ("Underwater", 21)
            ]
        );
        let mut fourk_counts: std::collections::BTreeMap<&str, usize> =
            std::collections::BTreeMap::new();
        for (_, cat, items) in groups(5) {
            *fourk_counts
                .entry(Box::leak(cat.into_boxed_str()))
                .or_default() += items.len();
        }
        assert_eq!(fourk_counts.get("Space"), Some(&13));
        assert_eq!(fourk_counts.get("Games"), Some(&3));
        assert_eq!(fourk_counts.get("Movies"), Some(&4));
        assert_eq!(fourk_counts.get("Cartoon"), Some(&4));
        assert_eq!(fourk_counts.get("Animation"), Some(&4));
        assert_eq!(fourk_counts.get("Cities"), Some(&3));
        assert_eq!(fourk_counts.get("Landscapes"), Some(&14));
        assert_eq!(
            all().iter().map(|v| &v.id).collect::<BTreeSet<_>>().len(),
            334
        );
        assert!(duration_seconds(0).is_some_and(|v| v > 60.0));
        assert_eq!(duration_seconds(139), None); // Amazon is untouched
        assert!(duration_seconds(251).is_some_and(|v| v > 45.0));
        assert!(duration_seconds(271).is_some_and(|v| v > 45.0));
        assert!(duration_seconds(289).is_some_and(|v| v > 10.0));
        assert!(duration_seconds(333).is_some_and(|v| v > 40.0));
        assert_eq!(duration_seconds(334), None);
    }
    #[test]
    fn selection_and_migration() {
        let mut excluded = BTreeSet::new();
        for i in filtered(ALL_SOURCES) {
            if !filtered(4).contains(&i) {
                excluded.insert(all()[i].id.clone());
            }
        }
        assert_eq!(selected_count(&excluded), 20);
        assert!(toggle(&mut excluded, 251));
        assert_eq!(selected_count(&excluded), 19);
        let mut last = BTreeSet::new();
        for i in 1..334 {
            last.insert(all()[i].id.clone());
        }
        assert!(!toggle(&mut last, 0));
    }
    #[test]
    fn shuffle_cycles_and_prefetch_target() {
        let ex = BTreeSet::new();
        let order = playlist(&ex, true, 123);
        assert_eq!(order.len(), 334);
        assert_eq!(order.iter().copied().collect::<BTreeSet<_>>().len(), 334);
        for pair in order.windows(2) {
            assert_eq!(next_index(pair[0], &ex, true, 123), Some(pair[1]));
        }
        let (next, new_seed) = next_choice(*order.last().unwrap(), &ex, true, 123).unwrap();
        assert_eq!(new_seed, 124);
        assert_ne!(next, *order.last().unwrap());
        assert_eq!(
            next_index(*order.last().unwrap(), &ex, true, 123),
            Some(next)
        );
        let mut ex = BTreeSet::new();
        ex.insert(all()[1].id.clone());
        assert_eq!(next_index(0, &ex, false, 0), Some(2));
    }

    #[test]
    fn excluded_current_restarts_from_the_active_shuffled_playlist() {
        let mut excluded = BTreeSet::new();
        excluded.insert(all()[0].id.clone());
        let order = playlist(&excluded, true, 77);
        assert!(!order.is_empty());
        assert_eq!(next_index(0, &excluded, true, 77), Some(order[0]));
    }

    #[test]
    fn next_choice_cache_only_computes_when_its_key_changes() {
        use std::cell::Cell;

        let excluded = BTreeSet::new();
        let key = NextChoiceKey::new(0, &excluded, true, 123);
        let mut cache = NextChoiceCache::default();
        let calls = Cell::new(0);
        let first = cache.resolve(key, || {
            calls.set(calls.get() + 1);
            next_choice(0, &excluded, true, 123)
        });
        let second = cache.resolve(key, || {
            calls.set(calls.get() + 1);
            next_choice(0, &excluded, true, 123)
        });
        assert_eq!(first, second);
        assert_eq!(calls.get(), 1);

        let changed = NextChoiceKey::new(0, &excluded, false, 123);
        let _ = cache.resolve(changed, || {
            calls.set(calls.get() + 1);
            next_choice(0, &excluded, false, 123)
        });
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn dark_room_filtering_and_schedule() {
        assert!(is_dark_hour(19));
        assert!(is_dark_hour(23));
        assert!(is_dark_hour(0));
        assert!(is_dark_hour(5));
        assert!(!is_dark_hour(6));
        assert!(!is_dark_hour(12));
        assert!(!is_dark_hour(18));

        let empty = BTreeSet::new();
        let dark_ids: Vec<_> = all().iter().filter(|v| v.dark).collect();
        assert_eq!(dark_ids.len(), 53);

        // Night mode at night: only the 53 verified high-black OLED clips.
        let night = effective_excluded_for_mode(&empty, true, true);
        let night_playlist = playlist(&night, true, 42);
        assert_eq!(night_playlist.len(), 53);
        assert!(night_playlist.iter().all(|&i| is_dark(i)));

        // Night mode in daytime: only the 281 bright/daytime clips (no dark clips).
        let day = effective_excluded_for_mode(&empty, true, false);
        let day_playlist = playlist(&day, true, 42);
        assert_eq!(day_playlist.len(), 334 - 53);
        assert!(day_playlist.iter().all(|&i| !is_dark(i)));

        // Night mode disabled: all 334 clips remain available.
        let all_clips = effective_excluded_for_mode(&empty, false, false);
        assert_eq!(playlist(&all_clips, false, 0).len(), 334);

        // Every dark clip appears once per shuffled cycle before repeating with seed+1.
        let mut cur = night_playlist[0];
        let mut seed = 42u64;
        let mut seen = BTreeSet::new();
        seen.insert(cur);
        for _ in 0..52 {
            let (next, next_seed) = next_choice(cur, &night, true, seed).unwrap();
            assert_ne!(next, cur);
            assert!(is_dark(next));
            seen.insert(next);
            cur = next;
            seed = next_seed;
        }
        assert_eq!(seen.len(), 53);
        let (wrap_next, wrap_seed) = next_choice(cur, &night, true, seed).unwrap();
        assert_eq!(wrap_seed, 43);
        assert_ne!(wrap_next, cur);
        assert!(is_dark(wrap_next));

        // Consecutive seeds produce genuinely distinct shuffled orders (not sequential).
        let order_a = playlist(&night, true, 1);
        let order_b = playlist(&night, true, 2);
        assert_ne!(order_a, order_b);
        assert_ne!(order_a, playlist(&night, false, 0));

        // prev_choice wraps cleanly across cycle boundaries.
        let (prev, prev_seed) = prev_choice(night_playlist[0], &night, true, 42).unwrap();
        assert_eq!(prev_seed, 41);
        assert_ne!(prev, night_playlist[0]);

        // If every dark clip is excluded, night mode falls back to the user's set.
        let mut all_dark_excluded = BTreeSet::new();
        for video in dark_ids {
            all_dark_excluded.insert(video.id.clone());
        }
        assert!(!has_dark_selected(&all_dark_excluded));
        let fallback = effective_excluded(&all_dark_excluded, true);
        assert_eq!(selected_count(&fallback), 334 - 53);

        // If every bright clip is excluded, daytime falls back to the user's set.
        let mut all_bright_excluded = BTreeSet::new();
        for video in all().iter().filter(|v| !v.dark) {
            all_bright_excluded.insert(video.id.clone());
        }
        assert!(!has_bright_selected(&all_bright_excluded));
        let day_fallback = effective_excluded_for_mode(&all_bright_excluded, true, false);
        assert_eq!(selected_count(&day_fallback), 53);
    }

    #[test]
    fn prefetch_near_end_supports_short_and_normal_clips() {
        // Normal clips (> 15s) trigger 7s before EOS.
        assert!(!should_prefetch_near_end(60.0, 52.9));
        assert!(should_prefetch_near_end(60.0, 53.0));
        // 15s clip triggers at 8s elapsed.
        assert!(!should_prefetch_near_end(15.0, 7.9));
        assert!(should_prefetch_near_end(15.0, 8.0));
        // Short DesktopHut clips (8–13s) now prefetch instead of being skipped.
        assert!(!should_prefetch_near_end(8.0, 1.9));
        assert!(should_prefetch_near_end(8.0, 2.0));
        assert!(!should_prefetch_near_end(13.0, 5.9));
        assert!(should_prefetch_near_end(13.0, 6.0));
        // Very short clip still waits at least 0.5s.
        assert!(!should_prefetch_near_end(1.0, 0.4));
        assert!(should_prefetch_near_end(1.0, 0.5));
        // Invalid inputs never trigger.
        assert!(!should_prefetch_near_end(0.0, 1.0));
        assert!(!should_prefetch_near_end(-5.0, 1.0));
        assert!(!should_prefetch_near_end(f64::NAN, 1.0));
        assert!(!should_prefetch_near_end(10.0, f64::NAN));
    }

    #[test]
    fn two_minute_loop_helpers_work() {
        // Existing clips without loop_seconds play once.
        assert_eq!(min_loop_seconds(0), 0.0);
        assert!(!should_replay_loop(0, 0.0));
        // Newly added exact 16:9 clips (321..=333) loop until 120 seconds have elapsed.
        for idx in 321..334 {
            assert_eq!(min_loop_seconds(idx), 120.0);
        }
        assert!(should_replay_loop(321, 44.0));
        assert!(should_replay_loop(321, 88.0));
        assert!(should_replay_loop(321, 118.9));
        assert!(!should_replay_loop(321, 119.5));
        assert!(!should_replay_loop(321, 120.0));
        // Prefetch warms self on intermediate passes and next clip on the final pass.
        assert_eq!(loop_prefetch_target(321, 37.0, 37.0, 44.0, 5, false), 321);
        assert_eq!(loop_prefetch_target(321, 81.0, 37.0, 44.0, 5, false), 321);
        assert_eq!(loop_prefetch_target(321, 113.0, 37.0, 44.0, 5, false), 5);
        // Hovering on Next Video always prefetches next clip.
        assert_eq!(loop_prefetch_target(321, 10.0, 10.0, 44.0, 5, true), 5);
    }

    #[test]
    fn merge_remote_catalog_disables_overrides_and_appends_dynamic_items() {
        let base = vec![
            Video {
                name: "Builtin A".into(),
                source: "Apple".into(),
                url: "https://example.com/a.mp4".into(),
                id: "builtin-a".into(),
                category: "Space".into(),
                dark: false,
                codec: None,
                loop_seconds: None,
                resolve_url: None,
                thumb_url: None,
                still_url: None,
                duration: None,
                builtin_index: Some(0),
            },
            Video {
                name: "Builtin B".into(),
                source: "Apple".into(),
                url: "https://example.com/b.mp4".into(),
                id: "builtin-b".into(),
                category: "Cities".into(),
                dark: false,
                codec: None,
                loop_seconds: None,
                resolve_url: None,
                thumb_url: None,
                still_url: None,
                duration: None,
                builtin_index: Some(1),
            },
        ];
        let base_durs = vec![Some(45.0), Some(60.0)];

        let remote: RemoteCatalog = serde_json::from_str(
            r#"{
                "disabled_ids": ["builtin-a"],
                "overrides": {
                    "builtin-b": { "name": "City Night", "dark": true, "loop_seconds": 120 }
                },
                "items": [
                    {
                        "id": "yt-dQw4w9WgXcQ",
                        "name": "Norway Drone",
                        "source": "Community (Aerial)",
                        "category": "Landscapes",
                        "url": "",
                        "resolve_url": "http://100.64.0.10:8787/resolve/yt-dQw4w9WgXcQ",
                        "thumb_url": "http://100.64.0.10:8787/thumb/yt-dQw4w9WgXcQ.jpg",
                        "still_url": "http://100.64.0.10:8787/still/yt-dQw4w9WgXcQ.jpg",
                        "duration": 90.0,
                        "loop_seconds": 120.0
                    },
                    {
                        "id": "bad-public-http",
                        "name": "Unsafe",
                        "source": "Community (Aerial)",
                        "category": "Aerial",
                        "url": "http://evil.example.com/video.mp4"
                    },
                    {
                        "id": "local-home-clip",
                        "name": "Home Clip",
                        "source": "Community (Aerial)",
                        "category": "Local",
                        "url": "http://192.168.1.50:8787/stream/local-home-clip",
                        "duration": 30.0
                    }
                ]
            }"#,
        )
        .unwrap();

        let (merged, durs) = merge_remote_catalog(&base, &base_durs, &remote);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].id, "builtin-b");
        assert_eq!(merged[0].name, "City Night");
        assert!(merged[0].dark);
        assert_eq!(merged[0].loop_seconds, Some(120.0));
        assert_eq!(merged[0].builtin_index, Some(1));
        assert_eq!(durs[0], Some(60.0));

        assert_eq!(merged[1].id, "yt-dQw4w9WgXcQ");
        assert_eq!(merged[1].source, "Community (Aerial)");
        assert_eq!(merged[1].builtin_index, None);
        assert_eq!(durs[1], Some(90.0));

        assert_eq!(merged[2].id, "local-home-clip");
        assert_eq!(durs[2], Some(30.0));

        // Disabling every built-in clip with no valid remote items falls back to built-in.
        let disable_all = RemoteCatalog {
            disabled_ids: vec!["builtin-a".into(), "builtin-b".into()],
            ..Default::default()
        };
        let (fallback, fallback_durs) = merge_remote_catalog(&base, &base_durs, &disable_all);
        assert_eq!(fallback.len(), 2);
        assert_eq!(fallback_durs, base_durs);
    }
}
