//! Source metadata and stable-id selection for streaming wallpapers.
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    hash::{DefaultHasher, Hash, Hasher},
    sync::OnceLock,
};

#[derive(Debug, Deserialize)]
pub struct Video {
    pub name: String,
    pub source: String,
    /// Streamed by the hardware wallpaper on the TV.
    #[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
    pub url: String,
    pub id: String,
    pub category: String,
    /// Scored dark/dim from its bundled thumbnail for night-time viewing.
    #[serde(default)]
    pub dark: bool,
    /// Optional explicit video codec (e.g. `"H265"` for non-Amazon HEVC streams).
    #[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
    #[serde(default)]
    pub codec: Option<String>,
    /// Minimum playback window in seconds before advancing to the next wallpaper.
    /// Short clips with this set replay seamlessly until the window elapses.
    #[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
    #[serde(default)]
    pub loop_seconds: Option<f64>,
}
impl Video {
    #[cfg(any(test, all(feature = "webos", target_os = "linux", target_arch = "arm")))]
    pub fn is_hevc(&self) -> bool {
        self.codec.as_deref() == Some("H265") || self.source == "Amazon"
    }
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
    static VIDEOS: OnceLock<Vec<Video>> = OnceLock::new();
    VIDEOS.get_or_init(|| {
        serde_json::from_str(include_str!("video_catalog.json"))
            .expect("The wallpaper catalog must be valid JSON")
    })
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
    static DURATIONS: OnceLock<Vec<Option<f64>>> = OnceLock::new();
    DURATIONS
        .get_or_init(|| {
            serde_json::from_str(include_str!("video_durations.json"))
                .expect("Invalid clip-duration manifest")
        })
        .get(index)
        .copied()
        .flatten()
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
}
