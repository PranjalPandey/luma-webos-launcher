//! Startup image decoding on worker threads plus a bounded disk RGBA cache (webOS).
//! The first scene's wallpaper decodes off-thread while SDL, the window and shaders start.
//! The renderer consumes ready images via `take()` and drops leftovers via `finish()`.
use image::RgbaImage;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

enum Slot {
    Pending,
    Ready(Option<RgbaImage>),
}

#[derive(Default)]
struct State {
    slots: HashMap<String, Slot>,
    queue: VecDeque<String>,
    finished: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

static IMAGE_CACHE: OnceLock<PathBuf> = OnceLock::new();
static PRELOADER: OnceLock<Preloader> = OnceLock::new();

/// Images at least this many pixels are cached: wallpapers, not small icons.
const CACHED_PIXELS: u64 = 512 * 512;
const CACHED_FILES: usize = 4;
/// Enough for a 4K wallpaper while keeping allocations bounded.
const CACHED_BYTES: u64 = 32 * 1024 * 1024;
const CACHED_DIMENSION: u32 = 4096;
const MAGIC: &[u8; 8] = b"LUMARGBA";

pub fn set_image_cache(directory: PathBuf) {
    let _ = IMAGE_CACHE.set(directory);
}

pub fn start(paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    let preloader = PRELOADER.get_or_init(Preloader::default);
    preloader.start(paths, 2);
}

pub fn take(path: &str) -> Option<Option<RgbaImage>> {
    PRELOADER.get()?.take(path)
}

pub fn finish() {
    if let Some(preloader) = PRELOADER.get() {
        preloader.finish();
    }
}

fn cache_file(directory: &Path, path: &str) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let metadata = std::fs::metadata(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (path, metadata.len()).hash(&mut hasher);
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .hash(&mut hasher);
    Some(directory.join(format!("{:016x}.rgba", hasher.finish())))
}

fn cached_image_bytes(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > CACHED_DIMENSION || height > CACHED_DIMENSION {
        return None;
    }
    let bytes = u64::from(width)
        .checked_mul(u64::from(height))?
        .checked_mul(4)?;
    (bytes <= CACHED_BYTES)
        .then(|| usize::try_from(bytes).ok())
        .flatten()
}

fn read_cached(file: &Path) -> Option<RgbaImage> {
    use std::io::Read;
    let mut file = std::fs::File::open(file).ok()?;
    let mut header = [0; 16];
    file.read_exact(&mut header).ok()?;
    if &header[..8] != MAGIC {
        return None;
    }
    let width = u32::from_le_bytes(header[8..12].try_into().ok()?);
    let height = u32::from_le_bytes(header[12..16].try_into().ok()?);
    let length = cached_image_bytes(width, height)?;
    if file.metadata().ok()?.len() != 16 + length as u64 {
        return None;
    }
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes).ok()?;
    RgbaImage::from_raw(width, height, bytes)
}

fn write_cached(directory: &Path, file: &Path, image: &RgbaImage) {
    if std::fs::create_dir_all(directory).is_err() {
        return;
    }
    let mut bytes = Vec::with_capacity(16 + image.as_raw().len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&image.width().to_le_bytes());
    bytes.extend_from_slice(&image.height().to_le_bytes());
    bytes.extend_from_slice(image.as_raw());
    let partial = file.with_extension("partial");
    if std::fs::write(&partial, bytes).is_err() || std::fs::rename(&partial, file).is_err() {
        let _ = std::fs::remove_file(&partial);
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "rgba"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    files.sort();
    let excess = files.len().saturating_sub(CACHED_FILES);
    for (_, path) in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

fn decode(path: &str) -> Option<RgbaImage> {
    let Some(directory) = IMAGE_CACHE.get() else {
        return crate::renderer::open_image(path)
            .ok()
            .map(image::DynamicImage::into_rgba8);
    };
    decode_cached(directory, path)
}

fn decode_cached(directory: &Path, path: &str) -> Option<RgbaImage> {
    let file = cache_file(directory, path);
    if let Some(image) = file.as_deref().and_then(read_cached) {
        return Some(image);
    }
    let image = crate::renderer::open_image(path)
        .ok()
        .map(image::DynamicImage::into_rgba8)?;
    if let Some(file) = file
        && u64::from(image.width()) * u64::from(image.height()) >= CACHED_PIXELS
        && cached_image_bytes(image.width(), image.height()).is_some()
    {
        write_cached(directory, &file, &image);
    }
    Some(image)
}

#[derive(Default)]
struct Preloader {
    shared: Arc<Shared>,
}

impl Preloader {
    fn start(&self, paths: Vec<String>, threads: usize) {
        {
            let mut state = self.shared.state.lock().unwrap();
            if state.finished {
                return;
            }
            for path in paths {
                if !state.slots.contains_key(&path) {
                    state.slots.insert(path.clone(), Slot::Pending);
                    state.queue.push_back(path);
                }
            }
        }
        for _ in 0..threads.max(1) {
            let shared = self.shared.clone();
            let spawned = std::thread::Builder::new()
                .name("luma-preload".into())
                .spawn(move || work(&shared));
            if spawned.is_err() {
                let mut state = self.shared.state.lock().unwrap();
                let queued: Vec<_> = state.queue.drain(..).collect();
                for path in queued {
                    state.slots.remove(&path);
                }
                self.shared.changed.notify_all();
                break;
            }
        }
    }

    fn take(&self, path: &str) -> Option<Option<RgbaImage>> {
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if state.finished {
                return None;
            }
            match state.slots.remove(path)? {
                Slot::Ready(image) => return Some(image),
                Slot::Pending => {
                    state.slots.insert(path.to_owned(), Slot::Pending);
                    state = self.shared.changed.wait(state).unwrap();
                }
            }
        }
    }

    fn finish(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.finished = true;
        state.slots.clear();
        state.queue.clear();
        self.shared.changed.notify_all();
    }
}

fn work(shared: &Shared) {
    loop {
        let path = {
            let mut state = shared.state.lock().unwrap();
            if state.finished {
                return;
            }
            let Some(next) = state.queue.pop_front() else {
                return;
            };
            next
        };
        let image = decode(&path);
        let mut state = shared.state.lock().unwrap();
        if !state.finished {
            state.slots.insert(path, Slot::Ready(image));
        }
        shared.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_cache_round_trips_and_validates_dimensions() {
        let dir = std::env::temp_dir().join(format!("luma-preload-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.rgba");
        let image = RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 255]));
        write_cached(&dir, &file, &image);
        assert_eq!(read_cached(&file), Some(image));
        assert!(cached_image_bytes(0, 10).is_none());
        assert!(cached_image_bytes(5000, 10).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
