//! Lightweight Linux `/proc` CPU and RAM sampler for the System text widget.
//! Runs on a tiny background thread and pauses completely when the widget is hidden.
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub cpu_pct: u8,
    pub ram_pct: u8,
    pub ram_used_mb: u64,
    pub ram_total_mb: u64,
    pub self_rss_mb: Option<u64>,
    pub temp_c: Option<u8>,
}

impl Snapshot {
    pub fn format_ram(self) -> String {
        format_ram(self.ram_used_mb, self.ram_total_mb)
    }

    pub fn detail_line(self) -> String {
        let mut parts = vec![
            format!("CPU {}%", self.cpu_pct),
            format!("RAM {} ({}%)", self.format_ram(), self.ram_pct),
        ];
        if let Some(rss) = self.self_rss_mb {
            parts.push(format!("Luma {rss} MB"));
        }
        if let Some(temp) = self.temp_c {
            parts.push(format!("{temp}°C"));
        }
        parts.join(" · ")
    }
}

pub fn format_ram(used_mb: u64, total_mb: u64) -> String {
    if total_mb >= 1024 {
        format!(
            "{:.1}/{:.1} GB",
            used_mb as f64 / 1024.,
            total_mb as f64 / 1024.
        )
    } else {
        format!("{used_mb}/{total_mb} MB")
    }
}

pub struct Service {
    active: Arc<AtomicBool>,
    receiver: Mutex<mpsc::Receiver<Snapshot>>,
}

impl Service {
    pub fn new() -> Self {
        let active = Arc::new(AtomicBool::new(false));
        let (outbox, receiver) = mpsc::channel();
        let active_worker = Arc::clone(&active);
        let _ = thread::Builder::new()
            .name("luma-sysstat".into())
            .spawn(move || worker(active_worker, outbox));
        Self {
            active,
            receiver: Mutex::new(receiver),
        }
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }

    pub fn try_recv(&self) -> Option<Snapshot> {
        self.receiver.lock().ok()?.try_recv().ok()
    }
}

fn worker(active: Arc<AtomicBool>, outbox: mpsc::Sender<Snapshot>) {
    let mut prev_cpu: Option<(u64, u64)> = None;
    loop {
        if active.load(Ordering::Relaxed) {
            if let Some(snap) = sample(&mut prev_cpu) {
                let _ = outbox.send(snap);
            }
            thread::sleep(POLL_INTERVAL);
        } else {
            prev_cpu = None;
            thread::sleep(Duration::from_millis(500));
        }
    }
}

#[cfg(target_os = "linux")]
fn sample(prev_cpu: &mut Option<(u64, u64)>) -> Option<Snapshot> {
    use std::fs;
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let cur = parse_proc_stat(&stat)?;
    let cpu_pct = prev_cpu
        .replace(cur)
        .and_then(|prev| compute_cpu_pct(prev, cur))
        .unwrap_or(0);
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let (ram_used_mb, ram_total_mb) = parse_proc_meminfo(&meminfo)?;
    let ram_pct = if ram_total_mb > 0 {
        ((ram_used_mb * 100) / ram_total_mb).min(100) as u8
    } else {
        0
    };
    let self_rss_mb = fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| parse_self_rss_mb(&s));
    let temp_c = fs::read_to_string("/sys/class/thermal/thermal_zone0/temp")
        .ok()
        .and_then(|s| parse_temp_c(&s));
    Some(Snapshot {
        cpu_pct,
        ram_pct,
        ram_used_mb,
        ram_total_mb,
        self_rss_mb,
        temp_c,
    })
}

#[cfg(not(target_os = "linux"))]
fn sample(_prev_cpu: &mut Option<(u64, u64)>) -> Option<Snapshot> {
    None
}

/// Returns `(total_jiffies, idle_jiffies)` from the aggregate `cpu` line in `/proc/stat`.
pub fn parse_proc_stat(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    if fields.len() < 4 {
        return None;
    }
    let idle = fields[3].saturating_add(fields.get(4).copied().unwrap_or(0));
    let total: u64 = fields.iter().copied().sum();
    Some((total, idle))
}

pub fn compute_cpu_pct(prev: (u64, u64), cur: (u64, u64)) -> Option<u8> {
    let dt = cur.0.checked_sub(prev.0)?;
    if dt == 0 {
        return None;
    }
    let di = cur.1.saturating_sub(prev.1).min(dt);
    let busy = dt.saturating_sub(di);
    Some(((busy * 100) / dt).min(100) as u8)
}

/// Returns `(used_mb, total_mb)` from `/proc/meminfo`.
pub fn parse_proc_meminfo(text: &str) -> Option<(u64, u64)> {
    let mut total_kb = None;
    let mut avail_kb = None;
    let mut free_kb = 0u64;
    let mut buffers_kb = 0u64;
    let mut cached_kb = 0u64;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(val) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "MemTotal:" => total_kb = Some(val),
            "MemAvailable:" => avail_kb = Some(val),
            "MemFree:" => free_kb = val,
            "Buffers:" => buffers_kb = val,
            "Cached:" => cached_kb = val,
            _ => {}
        }
    }
    let total = total_kb?;
    let available = avail_kb
        .unwrap_or_else(|| free_kb.saturating_add(buffers_kb).saturating_add(cached_kb))
        .min(total);
    let used = total.saturating_sub(available);
    Some((used / 1024, total / 1024))
}

pub fn parse_self_rss_mb(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

pub fn parse_temp_c(text: &str) -> Option<u8> {
    let raw: i64 = text.trim().parse().ok()?;
    let celsius = if raw > 1000 { raw / 1000 } else { raw };
    if (0..=150).contains(&celsius) {
        Some(celsius as u8)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_and_computes_cpu_percent() {
        let a = parse_proc_stat("cpu  1000 0 500 8000 500 0 0 0 0 0\n").unwrap();
        let b = parse_proc_stat("cpu  1200 0 550 8200 550 0 0 0 0 0\n").unwrap();
        assert_eq!(a, (10000, 8500));
        assert_eq!(b, (10500, 8750));
        assert_eq!(compute_cpu_pct(a, b), Some(50));
    }

    #[test]
    fn parses_meminfo_rss_and_temp_with_fallback() {
        let mem = "MemTotal:       2097152 kB\nMemAvailable:    786432 kB\n";
        assert_eq!(parse_proc_meminfo(mem), Some((1280, 2048)));
        let legacy = "MemTotal: 1048576 kB\nMemFree: 262144 kB\nBuffers: 0 kB\nCached: 262144 kB\n";
        assert_eq!(parse_proc_meminfo(legacy), Some((512, 1024)));
        assert_eq!(
            parse_self_rss_mb("Name:\tluma\nVmRSS:\t   43008 kB\n"),
            Some(42)
        );
        assert_eq!(parse_temp_c("48500\n"), Some(48));
        assert_eq!(format_ram(1434, 2355), "1.4/2.3 GB");
        assert_eq!(format_ram(512, 800), "512/800 MB");
    }
}
