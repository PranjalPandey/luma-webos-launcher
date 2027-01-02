#!/usr/bin/env python3
"""Luma companion wallpaper server.

Serves a live, laptop-managed catalog of:
  - AerialViews-Plus curated YouTube aerials (resolved on demand via yt-dlp)
  - Custom YouTube video URLs/IDs added through the web UI or API
  - Local .mp4/.mov files dropped into $LUMA_DATA_DIR/videos
  - Overrides and disabled_ids for Luma's built-in video catalog
"""

from __future__ import annotations

import hashlib
import http.server
import json
import os
import re
import shutil
import subprocess
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

AERIAL_VIEWS_CATALOG_URL = (
    "https://raw.githubusercontent.com/naveeneppalapally/AerialViews-Plus/"
    "main/app/src/main/assets/youtube_catalog/catalog.json"
)
DEFAULT_THEMES = [
    "SPACE",
    "NATURE",
    "SNOW_MOUNTAINS",
    "CITIES",
    "OCEAN_BEACH",
    "FOREST",
    "WEATHER",
]
THEME_TO_CATEGORY = {
    "SPACE": "Space",
    "CITIES": "Cities",
    "ANIMALS": "Nature",
    "OCEAN_BEACH": "Landscapes",
    "SNOW_MOUNTAINS": "Landscapes",
    "FOREST": "Landscapes",
    "WEATHER": "Landscapes",
    "NATURE": "Landscapes",
    "DRONE": "Landscapes",
}
VIDEO_ID_RE = re.compile(r"^[A-Za-z0-9_-]{11}$")
SAFE_ITEM_ID_RE = re.compile(r"^[A-Za-z0-9._-]{1,128}$")
MAX_JSON_BODY = 1024 * 1024
RESOLVE_TTL_SECONDS = 4 * 3600
CATALOG_CACHE_TTL_SECONDS = 24 * 3600
LOCAL_EXTENSIONS = {".mp4", ".mov"}

DEFAULT_CONFIG: dict[str, Any] = {
    "youtube_enabled": True,
    "youtube_themes": list(DEFAULT_THEMES),
    "youtube_max_items": 60,
    "max_height": 1080,
    "prefer_hevc": False,
    "loop_seconds_default": 120,
    "disabled_ids": [],
    "overrides": {},
    "youtube_custom": [],
}


def extract_youtube_id(raw: str) -> str | None:
    """Extract an 11-char YouTube video ID from a URL or bare ID."""
    value = (raw or "").strip()
    if VIDEO_ID_RE.match(value):
        return value
    try:
        parsed = urllib.parse.urlparse(value)
    except ValueError:
        return None
    host = (parsed.hostname or "").lower()
    if host == "youtu.be":
        candidate = parsed.path.lstrip("/").split("/", 1)[0]
        return candidate if VIDEO_ID_RE.match(candidate) else None
    if host.endswith("youtube.com") or host.endswith("youtube-nocookie.com"):
        qs = urllib.parse.parse_qs(parsed.query)
        if "v" in qs and VIDEO_ID_RE.match(qs["v"][0]):
            return qs["v"][0]
        parts = [p for p in parsed.path.split("/") if p]
        if len(parts) >= 2 and parts[0] in {"shorts", "embed", "live"}:
            return parts[1] if VIDEO_ID_RE.match(parts[1]) else None
    return None


def map_theme_category(theme: str) -> str:
    tokens = [t.strip().upper() for t in (theme or "").split(",") if t.strip()]
    for token in tokens:
        if token in THEME_TO_CATEGORY:
            return THEME_TO_CATEGORY[token]
    return "Aerial"


def is_safe_item_id(item_id: str) -> bool:
    return bool(item_id and SAFE_ITEM_ID_RE.match(item_id) and ".." not in item_id)


def local_item_id(filename: str) -> str:
    digest = hashlib.sha1(filename.encode("utf-8")).hexdigest()[:12]
    stem = re.sub(r"[^A-Za-z0-9._-]+", "-", Path(filename).stem).strip("-._")[:48] or "clip"
    return f"local-{stem}-{digest}"


def parse_range_header(header: str | None, total_size: int) -> tuple[int, int] | None:
    if not header or not header.startswith("bytes="):
        return None
    spec = header[6:].split(",", 1)[0].strip()
    if "-" not in spec:
        return None
    start_s, end_s = spec.split("-", 1)
    try:
        if not start_s:
            suffix = int(end_s)
            if suffix <= 0:
                return None
            return max(0, total_size - suffix), total_size - 1
        start = int(start_s)
        end = int(end_s) if end_s else total_size - 1
    except ValueError:
        return None
    if start < 0 or start >= total_size or end < start:
        return None
    return start, min(end, total_size - 1)


def select_best_format(
    info: dict[str, Any],
    max_height: int = 1080,
    prefer_hevc: bool = False,
) -> dict[str, Any] | None:
    """Pick the best direct HTTPS MP4 H.264/H.265 stream for Luma's demuxer."""
    formats = info.get("formats") or []
    candidates: list[tuple[tuple[int, int, int, float], dict[str, Any]]] = []
    for fmt in formats:
        url = fmt.get("url") or ""
        if not url.startswith("https://"):
            continue
        proto = (fmt.get("protocol") or "").lower()
        if proto not in {"https", "http"}:
            continue
        ext = (fmt.get("ext") or "").lower()
        if ext != "mp4":
            continue
        vcodec = (fmt.get("vcodec") or "").lower()
        if vcodec.startswith("avc"):
            codec = "H264"
            codec_rank = 1 if prefer_hevc else 2
        elif vcodec.startswith(("hev", "hvc")):
            codec = "H265"
            codec_rank = 2 if prefer_hevc else 1
        else:
            continue
        w = int(fmt.get("width") or 0)
        h = int(fmt.get("height") or 0)
        if w <= 0 or h <= 0 or h > max_height:
            continue
        if abs((w / h) - (16.0 / 9.0)) > 0.03:
            continue
        tbr = float(fmt.get("tbr") or fmt.get("vbr") or 0.0)
        video_only = 1 if (fmt.get("acodec") or "none") == "none" else 0
        score = (codec_rank, h, video_only, tbr)
        candidates.append(
            (
                score,
                {
                    "url": url,
                    "codec": codec,
                    "width": w,
                    "height": h,
                    "fps": fmt.get("fps"),
                    "bitrate_kbps": round(tbr, 1),
                },
            )
        )
    if not candidates:
        return None
    candidates.sort(key=lambda pair: pair[0], reverse=True)
    return candidates[0][1]


class WallpaperStore:
    def __init__(self, data_dir: Path, public_url: str = "") -> None:
        self.data_dir = Path(data_dir)
        self.videos_dir = self.data_dir / "videos"
        self.cache_dir = self.data_dir / "cache"
        self.thumbs_dir = self.cache_dir / "thumbs"
        self.stills_dir = self.cache_dir / "stills"
        self.config_path = self.data_dir / "config.json"
        self.aerial_cache_path = self.cache_dir / "aerial_views_catalog.json"
        self.local_meta_path = self.cache_dir / "local_meta.json"
        self.public_url = public_url.rstrip("/")
        self.lock = threading.RLock()
        self.resolved_cache: dict[str, tuple[float, dict[str, Any]]] = {}

        for directory in (self.data_dir, self.videos_dir, self.cache_dir, self.thumbs_dir, self.stills_dir):
            directory.mkdir(parents=True, exist_ok=True)
        if not self.config_path.exists():
            self._write_json(self.config_path, DEFAULT_CONFIG)

    def _read_json(self, path: Path, fallback: Any) -> Any:
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except Exception:
            return fallback

    def _write_json(self, path: Path, data: Any) -> None:
        tmp = path.with_suffix(path.suffix + ".tmp")
        tmp.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        tmp.replace(path)

    def load_config(self) -> dict[str, Any]:
        with self.lock:
            raw = self._read_json(self.config_path, {})
            cfg = dict(DEFAULT_CONFIG)
            if isinstance(raw, dict):
                cfg.update(raw)
            cfg["disabled_ids"] = sorted({str(x) for x in cfg.get("disabled_ids", []) if str(x).strip()})
            if not isinstance(cfg.get("overrides"), dict):
                cfg["overrides"] = {}
            if not isinstance(cfg.get("youtube_custom"), list):
                cfg["youtube_custom"] = []
            if not isinstance(cfg.get("youtube_themes"), list):
                cfg["youtube_themes"] = list(DEFAULT_THEMES)
            cfg["youtube_max_items"] = max(0, min(500, int(cfg.get("youtube_max_items", 60))))
            cfg["max_height"] = 2160 if int(cfg.get("max_height", 1080)) >= 2160 else 1080
            cfg["loop_seconds_default"] = max(0, min(3600, int(cfg.get("loop_seconds_default", 120))))
            return cfg

    def save_config(self, patch: dict[str, Any]) -> dict[str, Any]:
        with self.lock:
            cfg = self.load_config()
            for key in (
                "youtube_enabled",
                "youtube_themes",
                "youtube_max_items",
                "max_height",
                "prefer_hevc",
                "loop_seconds_default",
                "disabled_ids",
                "overrides",
                "youtube_custom",
            ):
                if key in patch:
                    cfg[key] = patch[key]
            self._write_json(self.config_path, cfg)
            # Validate normalized values before returning
            normalized = self.load_config()
            self._write_json(self.config_path, normalized)
            return normalized

    def toggle_disabled(self, video_id: str) -> dict[str, Any]:
        vid = (video_id or "").strip()
        if not vid:
            raise ValueError("Video ID is required")
        with self.lock:
            cfg = self.load_config()
            disabled = set(cfg["disabled_ids"])
            if vid in disabled:
                disabled.remove(vid)
                state = False
            else:
                disabled.add(vid)
                state = True
            cfg["disabled_ids"] = sorted(disabled)
            self._write_json(self.config_path, cfg)
            return {"id": vid, "disabled": state, "disabled_ids": cfg["disabled_ids"]}

    def add_youtube_custom(self, payload: dict[str, Any]) -> dict[str, Any]:
        video_id = extract_youtube_id(str(payload.get("url") or payload.get("videoId") or ""))
        if not video_id:
            raise ValueError("Enter a valid YouTube URL or 11-character video ID")
        title = str(payload.get("title") or f"YouTube {video_id}").strip()[:120]
        category = str(payload.get("category") or "Aerial").strip()[:40] or "Aerial"
        dark = bool(payload.get("dark", False))
        start_ms = max(0, int(payload.get("start_ms", 0) or 0))
        end_ms_raw = payload.get("end_ms")
        end_ms = max(0, int(end_ms_raw)) if end_ms_raw not in (None, "", 0, "0") else None
        loop_raw = payload.get("loop_seconds")
        loop_seconds = int(loop_raw) if loop_raw not in (None, "") else None
        entry: dict[str, Any] = {
            "videoId": video_id,
            "title": title,
            "category": category,
            "dark": dark,
            "start_ms": start_ms,
        }
        if end_ms is not None and end_ms > start_ms:
            entry["end_ms"] = end_ms
        if loop_seconds is not None and loop_seconds >= 0:
            entry["loop_seconds"] = loop_seconds
        with self.lock:
            cfg = self.load_config()
            items = [x for x in cfg["youtube_custom"] if x.get("videoId") != video_id]
            items.append(entry)
            cfg["youtube_custom"] = items
            self._write_json(self.config_path, cfg)
        return entry

    def remove_youtube_custom(self, video_id: str) -> dict[str, Any]:
        vid = extract_youtube_id(video_id) or video_id.strip()
        with self.lock:
            cfg = self.load_config()
            before = len(cfg["youtube_custom"])
            cfg["youtube_custom"] = [x for x in cfg["youtube_custom"] if x.get("videoId") != vid]
            self._write_json(self.config_path, cfg)
            return {"removed": before - len(cfg["youtube_custom"]), "videoId": vid}

    def sync_aerial_views_catalog(self, force: bool = False) -> list[dict[str, Any]]:
        if not force and self.aerial_cache_path.exists():
            age = time.time() - self.aerial_cache_path.stat().st_mtime
            if age < CATALOG_CACHE_TTL_SECONDS:
                data = self._read_json(self.aerial_cache_path, [])
                if isinstance(data, list):
                    return data
        req = urllib.request.Request(
            AERIAL_VIEWS_CATALOG_URL,
            headers={"User-Agent": "luma-wallpaper-server/1.0"},
        )
        with urllib.request.urlopen(req, timeout=20) as resp:
            raw = resp.read().decode("utf-8")
        data = json.loads(raw)
        if not isinstance(data, list):
            raise ValueError("Unexpected AerialViews-Plus catalog format")
        self._write_json(self.aerial_cache_path, data)
        return data

    def load_aerial_views_cached(self) -> list[dict[str, Any]]:
        if self.aerial_cache_path.exists():
            data = self._read_json(self.aerial_cache_path, [])
            if isinstance(data, list):
                return data
        return []

    def _probe_local_video(self, path: Path, item_id: str) -> dict[str, Any]:
        meta_all = self._read_json(self.local_meta_path, {})
        st = path.stat()
        sig = f"{st.st_size}:{int(st.st_mtime)}"
        cached = meta_all.get(item_id)
        if isinstance(cached, dict) and cached.get("sig") == sig:
            return cached

        duration = None
        codec = "H264"
        width = 0
        height = 0
        dark = False
        if shutil.which("ffprobe"):
            fp = subprocess.run(
                [
                    "ffprobe",
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=codec_name,width,height",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "json",
                    str(path),
                ],
                capture_output=True,
                text=True,
                timeout=20,
            )
            if fp.returncode == 0:
                parsed = json.loads(fp.stdout)
                stream = (parsed.get("streams") or [{}])[0]
                fmt = parsed.get("format") or {}
                cname = (stream.get("codec_name") or "").lower()
                if cname in {"hevc", "h265"}:
                    codec = "H265"
                width = int(stream.get("width") or 0)
                height = int(stream.get("height") or 0)
                try:
                    duration = round(float(fmt.get("duration")), 2)
                except (TypeError, ValueError):
                    duration = None

        still_path = self.stills_dir / f"{item_id}.jpg"
        thumb_path = self.thumbs_dir / f"{item_id}.jpg"
        if shutil.which("ffmpeg") and (not still_path.exists() or not thumb_path.exists()):
            seek = min(max((duration or 4.0) * 0.2, 0.5), max((duration or 4.0) - 0.5, 0.0))
            vf_still = "crop='min(iw,ih*16/9)':'min(ih,iw*9/16)',scale=1920:1080:flags=lanczos"
            vf_thumb = "crop='min(iw,ih*16/9)':'min(ih,iw*9/16)',scale=320:180:flags=lanczos"
            subprocess.run(
                ["ffmpeg", "-y", "-ss", f"{seek:.2f}", "-i", str(path), "-frames:v", "1", "-vf", vf_still, "-q:v", "3", str(still_path)],
                capture_output=True,
                timeout=30,
            )
            subprocess.run(
                ["ffmpeg", "-y", "-ss", f"{seek:.2f}", "-i", str(path), "-frames:v", "1", "-vf", vf_thumb, "-q:v", "4", str(thumb_path)],
                capture_output=True,
                timeout=30,
            )
        if shutil.which("ffprobe") and still_path.exists():
            sig_p = subprocess.run(
                [
                    "ffprobe",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    f"movie={still_path},signalstats",
                    "-show_entries",
                    "frame_tags=lavfi.signalstats.YAVG",
                    "-of",
                    "csv=p=0",
                ],
                capture_output=True,
                text=True,
                timeout=15,
            )
            try:
                yavg = float(sig_p.stdout.strip().splitlines()[0])
                dark = yavg < 65.0
            except (IndexError, ValueError):
                dark = False

        record = {
            "sig": sig,
            "filename": path.name,
            "name": re.sub(r"[_-]+", " ", path.stem).strip().title() or path.stem,
            "codec": codec,
            "width": width,
            "height": height,
            "duration": duration,
            "dark": dark,
        }
        with self.lock:
            meta_all = self._read_json(self.local_meta_path, {})
            meta_all[item_id] = record
            self._write_json(self.local_meta_path, meta_all)
        return record

    def list_local_items(self) -> list[tuple[str, Path, dict[str, Any]]]:
        items: list[tuple[str, Path, dict[str, Any]]] = []
        for path in sorted(self.videos_dir.iterdir()):
            if not path.is_file() or path.suffix.lower() not in LOCAL_EXTENSIONS:
                continue
            item_id = local_item_id(path.name)
            meta = self._probe_local_video(path, item_id)
            items.append((item_id, path, meta))
        return items

    def find_local_file(self, item_id: str) -> Path | None:
        if not is_safe_item_id(item_id):
            return None
        for path in self.videos_dir.iterdir():
            if path.is_file() and path.suffix.lower() in LOCAL_EXTENSIONS:
                if local_item_id(path.name) == item_id:
                    return path
        return None

    def build_catalog(self, base_url: str) -> dict[str, Any]:
        cfg = self.load_config()
        base = (self.public_url or base_url).rstrip("/")
        disabled = set(cfg["disabled_ids"])
        items: list[dict[str, Any]] = []
        seen_ids: set[str] = set()

        # 1. Local MP4/MOV files dropped into /data/videos
        for item_id, _path, meta in self.list_local_items():
            if item_id in disabled:
                continue
            seen_ids.add(item_id)
            items.append(
                {
                    "id": item_id,
                    "name": meta["name"],
                    "source": "4K OLED" if meta.get("height", 0) >= 2160 else "Community (Aerial)",
                    "category": "Local",
                    "url": f"{base}/stream/{item_id}",
                    "dark": bool(meta.get("dark", False)),
                    "codec": meta.get("codec", "H264"),
                    "duration": meta.get("duration"),
                    "loop_seconds": cfg["loop_seconds_default"],
                    "thumb_url": f"{base}/thumb/{item_id}.jpg",
                    "still_url": f"{base}/still/{item_id}.jpg",
                }
            )

        # 2. Custom YouTube videos added manually
        for entry in cfg["youtube_custom"]:
            vid = extract_youtube_id(str(entry.get("videoId") or ""))
            if not vid:
                continue
            item_id = f"yt-{vid}"
            if item_id in disabled or item_id in seen_ids:
                continue
            seen_ids.add(item_id)
            dur = None
            start_ms = int(entry.get("start_ms") or 0)
            end_ms = entry.get("end_ms")
            if end_ms is not None and int(end_ms) > start_ms:
                dur = round((int(end_ms) - start_ms) / 1000.0, 2)
            items.append(
                {
                    "id": item_id,
                    "name": str(entry.get("title") or f"YouTube {vid}"),
                    "source": "Community (Aerial)",
                    "category": str(entry.get("category") or "Aerial"),
                    "url": "",
                    "resolve_url": f"{base}/resolve/{item_id}",
                    "dark": bool(entry.get("dark", False)),
                    "codec": "H264",
                    "duration": dur,
                    "loop_seconds": entry.get("loop_seconds", cfg["loop_seconds_default"]),
                    "thumb_url": f"{base}/thumb/{item_id}.jpg",
                    "still_url": f"{base}/still/{item_id}.jpg",
                    "start_ms": start_ms,
                    "end_ms": int(end_ms) if end_ms is not None else None,
                }
            )

        # 3. AerialViews-Plus curated YouTube catalog (deduplicated by videoId)
        if cfg["youtube_enabled"] and cfg["youtube_max_items"] > 0:
            allowed_themes = {t.strip().upper() for t in cfg["youtube_themes"] if str(t).strip()}
            aerial_entries = self.load_aerial_views_cached()
            added = 0
            for raw in aerial_entries:
                if added >= cfg["youtube_max_items"]:
                    break
                vid = str(raw.get("videoId") or "")
                if not VIDEO_ID_RE.match(vid):
                    continue
                item_id = f"yt-{vid}"
                if item_id in disabled or item_id in seen_ids:
                    continue
                theme_str = str(raw.get("theme") or "")
                entry_themes = {t.strip().upper() for t in theme_str.split(",") if t.strip()}
                if allowed_themes and not (entry_themes & allowed_themes):
                    continue
                seen_ids.add(item_id)
                added += 1
                start_ms = int(raw.get("startMs") or 0)
                end_ms = raw.get("endMs")
                dur = round((int(end_ms) - start_ms) / 1000.0, 2) if end_ms and int(end_ms) > start_ms else None
                title = str(raw.get("title") or vid).strip()
                channel = str(raw.get("channel") or "").strip()
                name = f"{title} — {channel}" if channel and len(title) < 28 else title
                items.append(
                    {
                        "id": item_id,
                        "name": name[:80],
                        "source": "Community (Aerial)",
                        "category": map_theme_category(theme_str),
                        "url": "",
                        "resolve_url": f"{base}/resolve/{item_id}",
                        "dark": False,
                        "codec": "H264",
                        "duration": dur,
                        "loop_seconds": cfg["loop_seconds_default"],
                        "thumb_url": f"{base}/thumb/{item_id}.jpg",
                        "still_url": f"{base}/still/{item_id}.jpg",
                        "start_ms": start_ms,
                        "end_ms": int(end_ms) if end_ms else None,
                    }
                )

        return {
            "version": 1,
            "base_url": base,
            "disabled_ids": cfg["disabled_ids"],
            "overrides": cfg["overrides"],
            "items": items,
        }

    def resolve_youtube(self, item_id: str) -> dict[str, Any]:
        if not item_id.startswith("yt-"):
            raise ValueError("Unsupported resolver ID")
        video_id = item_id[3:]
        if not VIDEO_ID_RE.match(video_id):
            raise ValueError("Invalid YouTube video ID")
        cfg = self.load_config()
        cache_key = f"{video_id}:{cfg['max_height']}:{int(bool(cfg['prefer_hevc']))}"
        with self.lock:
            cached = self.resolved_cache.get(cache_key)
            if cached and cached[0] > time.time():
                return cached[1]
        if not shutil.which("yt-dlp"):
            raise RuntimeError("yt-dlp is not installed in this environment")
        proc = subprocess.run(
            ["yt-dlp", "-J", "--no-playlist", "--no-warnings", f"https://www.youtube.com/watch?v={video_id}"],
            capture_output=True,
            text=True,
            timeout=45,
        )
        if proc.returncode != 0:
            raise RuntimeError(proc.stderr.strip()[:240] or "yt-dlp failed")
        info = json.loads(proc.stdout)
        best = select_best_format(
            info,
            max_height=cfg["max_height"],
            prefer_hevc=bool(cfg["prefer_hevc"]),
        )
        if not best:
            raise RuntimeError("No exact 16:9 H.264/H.265 MP4 stream available")
        result = {
            "id": item_id,
            "url": best["url"],
            "codec": best["codec"],
            "width": best["width"],
            "height": best["height"],
            "duration": info.get("duration"),
            "expires_in": RESOLVE_TTL_SECONDS,
        }
        with self.lock:
            self.resolved_cache[cache_key] = (time.time() + RESOLVE_TTL_SECONDS, result)
        return result

    def poster_bytes(self, item_id: str, kind: str) -> bytes | None:
        if not is_safe_item_id(item_id):
            return None
        target_dir = self.thumbs_dir if kind == "thumb" else self.stills_dir
        path = target_dir / f"{item_id}.jpg"
        if path.exists():
            return path.read_bytes()
        if item_id.startswith("yt-"):
            vid = item_id[3:]
            if not VIDEO_ID_RE.match(vid):
                return None
            names = ["hqdefault.jpg", "mqdefault.jpg"] if kind == "thumb" else ["maxresdefault.jpg", "sddefault.jpg", "hqdefault.jpg"]
            for name in names:
                url = f"https://i.ytimg.com/vi/{vid}/{name}"
                try:
                    req = urllib.request.Request(url, headers={"User-Agent": "luma-wallpaper-server/1.0"})
                    with urllib.request.urlopen(req, timeout=10) as resp:
                        data = resp.read()
                    if data:
                        path.write_bytes(data)
                        return data
                except (urllib.error.URLError, TimeoutError):
                    continue
        return None


INDEX_HTML = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Luma Wallpaper Server</title>
<style>
  :root { color-scheme: dark; }
  body { margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
         background: radial-gradient(circle at top left, #16243d, #0a0f18 60%); color: #eef3f8; min-height: 100vh; }
  .wrap { max-width: 960px; margin: 0 auto; padding: 32px 20px 64px; }
  h1 { margin: 0 0 6px; font-size: 28px; }
  .sub { color: #9eb0c8; margin-bottom: 24px; }
  .card { background: rgba(255,255,255,0.06); border: 1px solid rgba(255,255,255,0.12);
          border-radius: 18px; padding: 20px; margin-bottom: 18px; backdrop-filter: blur(16px); }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(170px, 1fr)); gap: 12px; }
  .stat { background: rgba(0,0,0,0.22); border-radius: 12px; padding: 14px; }
  .stat .num { font-size: 26px; font-weight: 700; }
  .stat .lbl { font-size: 13px; color: #9eb0c8; }
  label { display: block; font-size: 13px; color: #b8c7dc; margin-bottom: 6px; }
  input, select { width: 100%; box-sizing: border-box; padding: 10px 12px; border-radius: 10px;
                  border: 1px solid rgba(255,255,255,0.16); background: rgba(0,0,0,0.28); color: #fff; }
  button { background: #3b82f6; color: #fff; border: 0; border-radius: 10px; padding: 10px 16px;
           font-weight: 600; cursor: pointer; }
  button.secondary { background: rgba(255,255,255,0.12); }
  button.danger { background: #dc2626; padding: 6px 10px; font-size: 12px; }
  .row { display: flex; gap: 10px; align-items: end; flex-wrap: wrap; }
  .row > div { flex: 1; min-width: 160px; }
  .list-item { display: flex; justify-content: space-between; align-items: center; gap: 12px;
               padding: 10px 0; border-bottom: 1px solid rgba(255,255,255,0.08); }
  .list-item:last-child { border-bottom: 0; }
  .mono { font-family: ui-monospace, SFMono-Regular, monospace; font-size: 13px; color: #93c5fd; }
  #msg { margin-top: 10px; font-size: 13px; color: #86efac; }
</style>
</head>
<body>
<div class="wrap">
  <h1>Luma Wallpaper Server</h1>
  <div class="sub">Server URL for Luma Settings › Wallpaper: <span class="mono" id="srv"></span></div>
  <div class="card">
    <div class="grid" id="stats"></div>
    <div class="row" style="margin-top:14px">
      <button onclick="syncAerial()">Sync AerialViews-Plus Catalog</button>
      <button class="secondary" onclick="load()">Refresh</button>
    </div>
    <div id="msg"></div>
  </div>
  <div class="card">
    <h2 style="margin-top:0;font-size:18px">Add YouTube Wallpaper</h2>
    <div class="row">
      <div style="flex:2"><label>YouTube URL or ID</label><input id="ytUrl" placeholder="https://www.youtube.com/watch?v=..." /></div>
      <div><label>Title</label><input id="ytTitle" placeholder="Norway Fjords" /></div>
      <div><label>Category</label><input id="ytCat" value="Aerial" /></div>
      <div style="flex:0"><button onclick="addYt()">Add</button></div>
    </div>
  </div>
  <div class="card">
    <h2 style="margin-top:0;font-size:18px">Settings</h2>
    <div class="row">
      <div><label>AerialViews-Plus Enabled</label><select id="ytEnabled"><option value="true">Yes</option><option value="false">No</option></select></div>
      <div><label>Max AerialViews-Plus Items</label><input id="ytMax" type="number" min="0" max="500" /></div>
      <div><label>Max Resolution</label><select id="maxH"><option value="1080">1080p (Fastest)</option><option value="2160">4K (2160p)</option></select></div>
      <div><label>Min Loop (sec)</label><input id="loopS" type="number" min="0" max="3600" /></div>
      <div style="flex:0"><button onclick="saveCfg()">Save</button></div>
    </div>
    <div style="margin-top:12px"><label>AerialViews-Plus Themes (comma-separated)</label><input id="ytThemes" /></div>
  </div>
  <div class="card">
    <h2 style="margin-top:0;font-size:18px">Custom YouTube Clips</h2>
    <div id="customList"></div>
  </div>
  <div class="card">
    <h2 style="margin-top:0;font-size:18px">Hide Built-In Video ID</h2>
    <div class="row">
      <div style="flex:2"><label>Built-in Luma video ID</label><input id="disId" placeholder="e.g. dh-..." /></div>
      <div style="flex:0"><button onclick="toggleDis()">Toggle Hide</button></div>
    </div>
    <div id="disList" style="margin-top:10px"></div>
  </div>
</div>
<script>
document.getElementById('srv').textContent = location.origin;
const note = (t) => { document.getElementById('msg').textContent = t; };
async function load() {
  const [cfg, cat] = await Promise.all([fetch('/api/config').then(r=>r.json()), fetch('/catalog.json').then(r=>r.json())]);
  document.getElementById('ytEnabled').value = String(cfg.youtube_enabled);
  document.getElementById('ytMax').value = cfg.youtube_max_items;
  document.getElementById('maxH').value = String(cfg.max_height);
  document.getElementById('loopS').value = cfg.loop_seconds_default;
  document.getElementById('ytThemes').value = (cfg.youtube_themes || []).join(', ');
  const localCount = cat.items.filter(x => x.category === 'Local').length;
  const ytCount = cat.items.length - localCount;
  document.getElementById('stats').innerHTML = `
    <div class="stat"><div class="num">${cat.items.length}</div><div class="lbl">Active Dynamic Clips</div></div>
    <div class="stat"><div class="num">${ytCount}</div><div class="lbl">YouTube Aerials</div></div>
    <div class="stat"><div class="num">${localCount}</div><div class="lbl">Local MP4s</div></div>
    <div class="stat"><div class="num">${(cfg.disabled_ids || []).length}</div><div class="lbl">Hidden Built-In</div></div>`;
  document.getElementById('customList').innerHTML = (cfg.youtube_custom || []).length
    ? cfg.youtube_custom.map(x => `<div class="list-item"><div><b>${x.title}</b> <span class="mono">${x.videoId}</span></div><button class="danger" onclick="delYt('${x.videoId}')">Remove</button></div>`).join('')
    : '<div class="sub" style="margin:0">No custom YouTube clips yet.</div>';
  document.getElementById('disList').innerHTML = (cfg.disabled_ids || []).map(id =>
    `<div class="list-item"><span class="mono">${id}</span><button class="secondary" onclick="toggleId('${id}')">Restore</button></div>`
  ).join('');
}
async function saveCfg() {
  const body = {
    youtube_enabled: document.getElementById('ytEnabled').value === 'true',
    youtube_max_items: Number(document.getElementById('ytMax').value),
    max_height: Number(document.getElementById('maxH').value),
    loop_seconds_default: Number(document.getElementById('loopS').value),
    youtube_themes: document.getElementById('ytThemes').value.split(',').map(s=>s.trim()).filter(Boolean)
  };
  await fetch('/api/config', {method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify(body)});
  note('Saved settings. Tap Sync catalog on Luma to update.');
  load();
}
async function addYt() {
  const res = await fetch('/api/youtube/add', {method:'POST', headers:{'Content-Type':'application/json'},
    body:JSON.stringify({url:ytUrl.value, title:ytTitle.value, category:ytCat.value})});
  const d = await res.json();
  note(res.ok ? `Added ${d.videoId}` : (d.error || 'Error'));
  if (res.ok) { ytUrl.value=''; ytTitle.value=''; load(); }
}
async function delYt(id) {
  await fetch('/api/youtube/remove', {method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({videoId:id})});
  note(`Removed ${id}`); load();
}
async function toggleId(id) {
  await fetch('/api/disabled/toggle', {method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({id})});
  load();
}
async function toggleDis() {
  if (!disId.value.trim()) return;
  await toggleId(disId.value.trim()); disId.value='';
}
async function syncAerial() {
  note('Syncing AerialViews-Plus catalog...');
  const res = await fetch('/api/sync', {method:'POST'});
  const d = await res.json();
  note(res.ok ? `Synced ${d.aerial_entries} AerialViews-Plus entries` : (d.error || 'Sync failed'));
  load();
}
load();
</script>
</body>
</html>
"""


def make_handler(store: WallpaperStore):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            print(f"[luma-wallpapers] {self.address_string()} - {format % args}")

        def _base_url(self) -> str:
            host = self.headers.get("Host") or "127.0.0.1:8788"
            proto = self.headers.get("X-Forwarded-Proto") or "http"
            return f"{proto}://{host}"

        def _send_json(self, code: int, payload: Any) -> None:
            body = json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)

        def _read_json_body(self) -> dict[str, Any]:
            length = int(self.headers.get("Content-Length") or "0")
            if length < 0 or length > MAX_JSON_BODY:
                raise ValueError("Request body too large")
            raw = self.rfile.read(length) if length else b"{}"
            data = json.loads(raw.decode("utf-8"))
            if not isinstance(data, dict):
                raise ValueError("JSON object expected")
            return data

        def _serve_video(self, path: Path) -> None:
            total = path.stat().st_size
            content_type = "video/quicktime" if path.suffix.lower() == ".mov" else "video/mp4"
            rng = parse_range_header(self.headers.get("Range"), total)
            if self.headers.get("Range") and rng is None:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{total}")
                self.end_headers()
                return
            start, end = rng if rng is not None else (0, total - 1)
            length = end - start + 1
            self.send_response(206 if rng is not None else 200)
            self.send_header("Content-Type", content_type)
            self.send_header("Accept-Ranges", "bytes")
            if rng is not None:
                self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
            self.send_header("Content-Length", str(length))
            self.end_headers()
            with path.open("rb") as f:
                f.seek(start)
                remaining = length
                while remaining > 0:
                    chunk = f.read(min(256 * 1024, remaining))
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    remaining -= len(chunk)

        def do_GET(self) -> None:
            parsed = urllib.parse.urlparse(self.path)
            route = parsed.path
            if route == "/":
                body = INDEX_HTML.encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if route == "/health":
                self._send_json(200, {"ok": True})
                return
            if route == "/api/config":
                self._send_json(200, store.load_config())
                return
            if route == "/catalog.json":
                self._send_json(200, store.build_catalog(self._base_url()))
                return
            if route.startswith("/resolve/"):
                item_id = route[len("/resolve/") :]
                try:
                    self._send_json(200, store.resolve_youtube(item_id))
                except ValueError as err:
                    self._send_json(400, {"error": str(err)})
                except Exception as err:
                    self._send_json(502, {"error": str(err)})
                return
            if route.startswith("/stream/"):
                item_id = route[len("/stream/") :]
                path = store.find_local_file(item_id)
                if path is None:
                    self._send_json(404, {"error": "Video not found"})
                    return
                self._serve_video(path)
                return
            if route.startswith("/thumb/") and route.endswith(".jpg"):
                item_id = route[len("/thumb/") : -4]
                data = store.poster_bytes(item_id, "thumb")
                if data is None:
                    self._send_json(404, {"error": "Thumbnail not found"})
                    return
                self.send_response(200)
                self.send_header("Content-Type", "image/jpeg")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            if route.startswith("/still/") and route.endswith(".jpg"):
                item_id = route[len("/still/") : -4]
                data = store.poster_bytes(item_id, "still")
                if data is None:
                    self._send_json(404, {"error": "Still not found"})
                    return
                self.send_response(200)
                self.send_header("Content-Type", "image/jpeg")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            self._send_json(404, {"error": "Not found"})

        def do_POST(self) -> None:
            route = urllib.parse.urlparse(self.path).path
            try:
                if route == "/api/config":
                    self._send_json(200, store.save_config(self._read_json_body()))
                    return
                if route == "/api/youtube/add":
                    self._send_json(200, store.add_youtube_custom(self._read_json_body()))
                    return
                if route == "/api/youtube/remove":
                    body = self._read_json_body()
                    self._send_json(200, store.remove_youtube_custom(str(body.get("videoId") or "")))
                    return
                if route == "/api/disabled/toggle":
                    body = self._read_json_body()
                    self._send_json(200, store.toggle_disabled(str(body.get("id") or "")))
                    return
                if route == "/api/sync":
                    entries = store.sync_aerial_views_catalog(force=True)
                    self._send_json(200, {"ok": True, "aerial_entries": len(entries)})
                    return
            except ValueError as err:
                self._send_json(400, {"error": str(err)})
                return
            except Exception as err:
                self._send_json(502, {"error": str(err)})
                return
            self._send_json(404, {"error": "Not found"})

    return Handler


def main() -> None:
    data_dir = Path(os.environ.get("LUMA_DATA_DIR", "/data"))
    port = int(os.environ.get("LUMA_PORT", "8788"))
    bind = os.environ.get("LUMA_BIND", "0.0.0.0")
    public_url = os.environ.get("LUMA_PUBLIC_URL", "")
    store = WallpaperStore(data_dir, public_url=public_url)
    # Warm the AerialViews-Plus catalog in the background so startup is instant.
    def warm() -> None:
        try:
            entries = store.sync_aerial_views_catalog(force=False)
            print(f"[luma-wallpapers] Loaded {len(entries)} AerialViews-Plus entries")
        except Exception as err:
            print(f"[luma-wallpapers] Initial AerialViews-Plus sync skipped: {err}")

    threading.Thread(target=warm, daemon=True).start()
    server = http.server.ThreadingHTTPServer((bind, port), make_handler(store))
    print(f"[luma-wallpapers] Listening on http://{bind}:{port} (data={data_dir})")
    server.serve_forever()


if __name__ == "__main__":
    main()
