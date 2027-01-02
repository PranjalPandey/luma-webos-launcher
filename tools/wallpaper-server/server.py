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
BUILTIN_CATALOG_URL = (
    "https://raw.githubusercontent.com/PranjalPandey/luma-webos-launcher/"
    "main/src/video_catalog.json"
)
BUILTIN_THUMBS_BASE_URL = (
    "https://raw.githubusercontent.com/PranjalPandey/luma-webos-launcher/"
    "main/assets/video-thumbnails"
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

    def set_disabled_bulk(self, ids: list[str], disabled_flag: bool) -> dict[str, Any]:
        clean = [str(x).strip() for x in ids if str(x).strip()]
        if not clean:
            raise ValueError("No video IDs provided")
        with self.lock:
            cfg = self.load_config()
            disabled = set(cfg["disabled_ids"])
            if disabled_flag:
                disabled.update(clean)
            else:
                disabled.difference_update(clean)
            cfg["disabled_ids"] = sorted(disabled)
            self._write_json(self.config_path, cfg)
            return {"updated": len(clean), "disabled": disabled_flag, "disabled_ids": cfg["disabled_ids"]}

    def set_override(self, video_id: str, patch: dict[str, Any]) -> dict[str, Any]:
        vid = (video_id or "").strip()
        if not vid:
            raise ValueError("Video ID is required")
        with self.lock:
            cfg = self.load_config()
            overrides = dict(cfg["overrides"])
            if patch.get("clear"):
                overrides.pop(vid, None)
            else:
                entry = dict(overrides.get(vid) or {})
                for key in ("name", "category", "source"):
                    if key in patch:
                        val = str(patch[key] or "").strip()[:120]
                        if val:
                            entry[key] = val
                        else:
                            entry.pop(key, None)
                if "dark" in patch:
                    if patch["dark"] is None:
                        entry.pop("dark", None)
                    else:
                        entry["dark"] = bool(patch["dark"])
                if "loop_seconds" in patch:
                    if patch["loop_seconds"] in (None, ""):
                        entry.pop("loop_seconds", None)
                    else:
                        entry["loop_seconds"] = max(0, min(3600, int(patch["loop_seconds"])))
                if entry:
                    overrides[vid] = entry
                else:
                    overrides.pop(vid, None)
            cfg["overrides"] = overrides
            self._write_json(self.config_path, cfg)
            return {"id": vid, "override": overrides.get(vid)}

    def _builtin_catalog_candidates(self) -> list[Path]:
        candidates: list[Path] = []
        env_path = os.environ.get("LUMA_BUILTIN_CATALOG")
        if env_path:
            candidates.append(Path(env_path))
        candidates.append(Path("/app/builtin_catalog.json"))
        here = Path(__file__).resolve()
        if len(here.parents) >= 3:
            candidates.append(here.parents[2] / "src" / "video_catalog.json")
        return candidates

    def _builtin_thumbs_dirs(self) -> list[Path]:
        dirs: list[Path] = []
        env_dir = os.environ.get("LUMA_BUILTIN_THUMBS_DIR")
        if env_dir:
            dirs.append(Path(env_dir))
        dirs.append(Path("/app/builtin_thumbs"))
        here = Path(__file__).resolve()
        if len(here.parents) >= 3:
            dirs.append(here.parents[2] / "assets" / "video-thumbnails")
        return dirs

    def load_builtin_catalog(self) -> list[dict[str, Any]]:
        for candidate in self._builtin_catalog_candidates():
            if candidate.is_file():
                data = self._read_json(candidate, [])
                if isinstance(data, list) and data:
                    return data
        cached = self.cache_dir / "builtin_catalog.json"
        if cached.is_file():
            data = self._read_json(cached, [])
            if isinstance(data, list) and data:
                return data
        try:
            req = urllib.request.Request(
                BUILTIN_CATALOG_URL,
                headers={"User-Agent": "luma-wallpaper-server/1.0"},
            )
            with urllib.request.urlopen(req, timeout=15) as resp:
                raw = resp.read().decode("utf-8")
            data = json.loads(raw)
            if isinstance(data, list) and data:
                self._write_json(cached, data)
                return data
        except Exception:
            pass
        return []

    def build_builtin_view(self) -> dict[str, Any]:
        cfg = self.load_config()
        disabled = set(cfg["disabled_ids"])
        overrides = cfg["overrides"]
        raw = self.load_builtin_catalog()
        items: list[dict[str, Any]] = []
        sources: set[str] = set()
        hidden_count = 0
        for idx, base in enumerate(raw):
            vid = str(base.get("id") or "")
            if not vid:
                continue
            ov = overrides.get(vid) if isinstance(overrides.get(vid), dict) else {}
            source = str(ov.get("source") or base.get("source") or "Other")
            sources.add(source)
            is_disabled = vid in disabled
            if is_disabled:
                hidden_count += 1
            items.append(
                {
                    "index": idx,
                    "id": vid,
                    "name": str(ov.get("name") or base.get("name") or vid),
                    "source": source,
                    "category": str(ov.get("category") or base.get("category") or ""),
                    "dark": bool(ov["dark"]) if "dark" in ov else bool(base.get("dark", False)),
                    "codec": str(ov.get("codec") or base.get("codec") or ("H265" if base.get("source") == "Amazon" else "H264")),
                    "loop_seconds": ov.get("loop_seconds", base.get("loop_seconds")),
                    "disabled": is_disabled,
                    "override": ov or None,
                    "thumb_url": f"/builtin-thumb/{idx}.jpg",
                }
            )
        return {
            "items": items,
            "count": len(items),
            "hidden_count": hidden_count,
            "sources": sorted(sources),
        }

    def builtin_thumb_bytes(self, index: int) -> bytes | None:
        if index < 0 or index > 5000:
            return None
        for d in self._builtin_thumbs_dirs():
            candidate = d / f"{index}.jpg"
            if candidate.is_file():
                return candidate.read_bytes()
        cache_dir = self.cache_dir / "builtin-thumbs"
        cached = cache_dir / f"{index}.jpg"
        if cached.is_file():
            return cached.read_bytes()
        try:
            url = f"{BUILTIN_THUMBS_BASE_URL}/{index}.jpg"
            req = urllib.request.Request(url, headers={"User-Agent": "luma-wallpaper-server/1.0"})
            with urllib.request.urlopen(req, timeout=10) as resp:
                data = resp.read()
            if data[:2] == b"\xff\xd8":
                cache_dir.mkdir(parents=True, exist_ok=True)
                cached.write_bytes(data)
                return data
        except (urllib.error.URLError, TimeoutError):
            pass
        return None

    def delete_local_file(self, item_id: str) -> dict[str, Any]:
        target = self.find_local_file(item_id)
        if target is None:
            raise ValueError("Local video file not found")
        target.unlink()
        for p in (self.thumbs_dir / f"{item_id}.jpg", self.stills_dir / f"{item_id}.jpg"):
            if p.exists():
                p.unlink()
        with self.lock:
            meta_all = self._read_json(self.local_meta_path, {})
            meta_all.pop(item_id, None)
            self._write_json(self.local_meta_path, meta_all)
            cfg = self.load_config()
            if item_id in cfg["disabled_ids"]:
                cfg["disabled_ids"] = [x for x in cfg["disabled_ids"] if x != item_id]
                self._write_json(self.config_path, cfg)
        return {"deleted": True, "id": item_id, "filename": target.name}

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
  .wrap { max-width: 1180px; margin: 0 auto; padding: 28px 20px 64px; }
  h1 { margin: 0 0 6px; font-size: 28px; }
  .sub { color: #9eb0c8; margin-bottom: 20px; font-size: 14px; }
  .card { background: rgba(255,255,255,0.06); border: 1px solid rgba(255,255,255,0.12);
          border-radius: 18px; padding: 18px 20px; margin-bottom: 16px; backdrop-filter: blur(16px); }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(170px, 1fr)); gap: 12px; }
  .stat { background: rgba(0,0,0,0.22); border-radius: 12px; padding: 12px 14px; }
  .stat .num { font-size: 24px; font-weight: 700; }
  .stat .lbl { font-size: 12px; color: #9eb0c8; }
  label { display: block; font-size: 12px; color: #b8c7dc; margin-bottom: 5px; }
  input, select { width: 100%; box-sizing: border-box; padding: 9px 11px; border-radius: 10px;
                  border: 1px solid rgba(255,255,255,0.16); background: rgba(0,0,0,0.28); color: #fff; font-size: 13px; }
  button { background: #3b82f6; color: #fff; border: 0; border-radius: 10px; padding: 9px 14px;
           font-weight: 600; font-size: 13px; cursor: pointer; }
  button:hover { filter: brightness(1.08); }
  button.secondary { background: rgba(255,255,255,0.12); }
  button.danger { background: #dc2626; }
  button.ok { background: #16a34a; }
  button.sm { padding: 6px 10px; font-size: 12px; border-radius: 8px; }
  .row { display: flex; gap: 10px; align-items: end; flex-wrap: wrap; }
  .row > div { flex: 1; min-width: 150px; }
  .tabs { display: flex; gap: 8px; margin-bottom: 16px; flex-wrap: wrap; }
  .tab { background: rgba(255,255,255,0.08); color: #cbd5e1; border: 1px solid rgba(255,255,255,0.1);
         border-radius: 999px; padding: 8px 16px; font-weight: 600; font-size: 13px; cursor: pointer; }
  .tab.active { background: #3b82f6; color: #fff; border-color: #60a5fa; }
  .panel { display: none; }
  .panel.active { display: block; }
  .cards { display: grid; grid-template-columns: repeat(auto-fill, minmax(230px, 1fr)); gap: 14px; margin-top: 14px; }
  .clip { background: rgba(0,0,0,0.26); border: 1px solid rgba(255,255,255,0.1); border-radius: 14px; overflow: hidden;
          display: flex; flex-direction: column; transition: opacity 0.15s; }
  .clip.deleted { opacity: 0.48; border-style: dashed; border-color: rgba(248,113,113,0.45); }
  .thumb { width: 100%; aspect-ratio: 16 / 9; object-fit: cover; background: #111827; display: block; }
  .clip-body { padding: 10px 12px; display: flex; flex-direction: column; gap: 6px; flex: 1; }
  .clip-title { font-size: 13px; font-weight: 600; line-height: 1.3; }
  .badges { display: flex; gap: 5px; flex-wrap: wrap; }
  .badge { font-size: 10px; padding: 2px 7px; border-radius: 999px; background: rgba(255,255,255,0.12); color: #cbd5e1; }
  .badge.dark { background: rgba(99,102,241,0.28); color: #c7d2fe; }
  .badge.del { background: rgba(220,38,38,0.3); color: #fecaca; }
  .clip-actions { display: flex; gap: 6px; margin-top: auto; padding-top: 6px; }
  .clip-actions button { flex: 1; }
  .list-item { display: flex; justify-content: space-between; align-items: center; gap: 12px;
               padding: 10px 0; border-bottom: 1px solid rgba(255,255,255,0.08); flex-wrap: wrap; }
  .list-item:last-child { border-bottom: 0; }
  .mono { font-family: ui-monospace, SFMono-Regular, monospace; font-size: 12px; color: #93c5fd; word-break: break-all; }
  #msg { margin-top: 10px; font-size: 13px; color: #86efac; min-height: 18px; }
  .pager { display: flex; justify-content: space-between; align-items: center; margin-top: 14px; font-size: 13px; color: #9eb0c8; }
</style>
</head>
<body>
<div class="wrap">
  <h1>Luma Wallpaper Server</h1>
  <div class="sub">TV Server URL: <span class="mono" id="srv"></span> &nbsp;·&nbsp; Changes apply immediately to <span class="mono">/catalog.json</span> — open <b>Settings › Wallpaper › Sync catalog</b> on your TV to sync.</div>
  <div class="card">
    <div class="grid" id="stats"></div>
    <div class="row" style="margin-top:12px">
      <button onclick="syncAerial()">Sync AerialViews-Plus</button>
      <button class="secondary" onclick="loadAll()">Refresh</button>
    </div>
    <div id="msg"></div>
  </div>

  <div class="tabs">
    <button class="tab active" data-tab="builtin">Built-In Wallpapers</button>
    <button class="tab" data-tab="youtube">YouTube Aerials</button>
    <button class="tab" data-tab="local">Local Videos</button>
    <button class="tab" data-tab="settings">Settings</button>
  </div>

  <div class="panel active" id="panel-builtin">
    <div class="card">
      <div class="row">
        <div style="flex:2"><label>Search name, category, or ID</label><input id="bSearch" placeholder="e.g. aurora, fireplace, space, dh-" oninput="page=0;renderBuiltin()" /></div>
        <div><label>Source</label><select id="bSource" onchange="page=0;renderBuiltin()"><option value="">All sources</option></select></div>
        <div><label>Status</label><select id="bStatus" onchange="page=0;renderBuiltin()"><option value="all">All</option><option value="active">Active on TV</option><option value="deleted">Deleted / Hidden</option></select></div>
        <div><label>Mode</label><select id="bMode" onchange="page=0;renderBuiltin()"><option value="all">All</option><option value="dark">Dark OLED</option><option value="day">Day</option></select></div>
      </div>
      <div class="row" style="margin-top:10px;justify-content:space-between;align-items:center">
        <div id="bSummary" style="font-size:13px;color:#9eb0c8;flex:1"></div>
        <div style="flex:0;display:flex;gap:8px;white-space:nowrap">
          <button class="danger sm" onclick="bulkSet(true)">Delete shown</button>
          <button class="ok sm" onclick="bulkSet(false)">Restore shown</button>
        </div>
      </div>
      <div class="cards" id="builtinGrid"></div>
      <div class="pager">
        <button class="secondary sm" onclick="if(page>0){page--;renderBuiltin();}">Previous</button>
        <span id="pagerInfo"></span>
        <button class="secondary sm" onclick="if((page+1)*PAGE_SIZE<filteredBuiltin().length){page++;renderBuiltin();}">Next</button>
      </div>
    </div>
  </div>

  <div class="panel" id="panel-youtube">
    <div class="card">
      <h2 style="margin-top:0;font-size:17px">Add Custom YouTube Wallpaper</h2>
      <div class="row">
        <div style="flex:2"><label>YouTube URL or ID</label><input id="ytUrl" placeholder="https://www.youtube.com/watch?v=..." /></div>
        <div><label>Title</label><input id="ytTitle" placeholder="Norway Fjords" /></div>
        <div><label>Category</label><input id="ytCat" value="Aerial" /></div>
        <div style="flex:0"><button onclick="addYt()">Add</button></div>
      </div>
    </div>
    <div class="card">
      <h2 style="margin-top:0;font-size:17px">Custom YouTube Clips</h2>
      <div id="customList"></div>
    </div>
    <div class="card">
      <h2 style="margin-top:0;font-size:17px">Active AerialViews-Plus Clips</h2>
      <div class="cards" id="ytGrid"></div>
    </div>
    <div class="card">
      <h2 style="margin-top:0;font-size:17px">Deleted YouTube Clips</h2>
      <div id="ytDeletedList"></div>
    </div>
  </div>

  <div class="panel" id="panel-local">
    <div class="card">
      <div class="sub" style="margin-bottom:10px">Drop <span class="mono">.mp4</span> or <span class="mono">.mov</span> files into <span class="mono">tools/wallpaper-server/data/videos/</span> and refresh.</div>
      <div class="cards" id="localGrid"></div>
    </div>
  </div>

  <div class="panel" id="panel-settings">
    <div class="card">
      <h2 style="margin-top:0;font-size:17px">AerialViews-Plus & Playback Settings</h2>
      <div class="row">
        <div><label>AerialViews-Plus Enabled</label><select id="ytEnabled"><option value="true">Yes</option><option value="false">No</option></select></div>
        <div><label>Max AerialViews-Plus Items</label><input id="ytMax" type="number" min="0" max="500" /></div>
        <div><label>Max Resolution</label><select id="maxH"><option value="1080">1080p (Fastest)</option><option value="2160">4K (2160p)</option></select></div>
        <div><label>Min Loop (sec)</label><input id="loopS" type="number" min="0" max="3600" /></div>
        <div style="flex:0"><button onclick="saveCfg()">Save</button></div>
      </div>
      <div style="margin-top:12px"><label>AerialViews-Plus Themes (comma-separated)</label><input id="ytThemes" /></div>
    </div>
  </div>
</div>
<script>
const PAGE_SIZE = 48;
let page = 0;
let state = { cfg: {}, cat: { items: [] }, builtin: { items: [], sources: [], count: 0, hidden_count: 0 }, local: { items: [] } };
document.getElementById('srv').textContent = location.origin;
const esc = (s) => String(s ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
const note = (t) => { document.getElementById('msg').textContent = t; };

document.querySelectorAll('.tab').forEach(btn => {
  btn.addEventListener('click', () => {
    document.querySelectorAll('.tab').forEach(t => t.classList.remove('active'));
    document.querySelectorAll('.panel').forEach(p => p.classList.remove('active'));
    btn.classList.add('active');
    document.getElementById('panel-' + btn.dataset.tab).classList.add('active');
  });
});

async function apiPost(path, body) {
  const res = await fetch(path, { method: 'POST', headers: {'Content-Type':'application/json'}, body: JSON.stringify(body || {}) });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || ('HTTP ' + res.status));
  return data;
}

async function loadAll() {
  const [cfg, cat, builtin, local] = await Promise.all([
    fetch('/api/config').then(r => r.json()),
    fetch('/catalog.json').then(r => r.json()),
    fetch('/api/builtin').then(r => r.json()),
    fetch('/api/local').then(r => r.json()),
  ]);
  state = { cfg, cat, builtin, local };
  document.getElementById('ytEnabled').value = String(cfg.youtube_enabled);
  document.getElementById('ytMax').value = cfg.youtube_max_items;
  document.getElementById('maxH').value = String(cfg.max_height);
  document.getElementById('loopS').value = cfg.loop_seconds_default;
  document.getElementById('ytThemes').value = (cfg.youtube_themes || []).join(', ');

  const srcSel = document.getElementById('bSource');
  const prevSrc = srcSel.value;
  srcSel.innerHTML = '<option value="">All sources</option>' + (builtin.sources || []).map(s => `<option value="${esc(s)}">${esc(s)}</option>`).join('');
  srcSel.value = prevSrc;

  const activeBuiltin = (builtin.count || 0) - (builtin.hidden_count || 0);
  const ytActive = (cat.items || []).filter(x => x.id.startsWith('yt-'));
  const localActive = (local.items || []).filter(x => !x.disabled).length;
  document.getElementById('stats').innerHTML = `
    <div class="stat"><div class="num">${activeBuiltin}</div><div class="lbl">Active Built-In</div></div>
    <div class="stat"><div class="num">${builtin.hidden_count || 0}</div><div class="lbl">Deleted Built-In</div></div>
    <div class="stat"><div class="num">${ytActive.length}</div><div class="lbl">Active YouTube</div></div>
    <div class="stat"><div class="num">${localActive}</div><div class="lbl">Active Local MP4s</div></div>`;

  renderBuiltin();
  renderYoutube();
  renderLocal();
}

function filteredBuiltin() {
  const q = document.getElementById('bSearch').value.trim().toLowerCase();
  const src = document.getElementById('bSource').value;
  const st = document.getElementById('bStatus').value;
  const mode = document.getElementById('bMode').value;
  return (state.builtin.items || []).filter(it => {
    if (src && it.source !== src) return false;
    if (st === 'active' && it.disabled) return false;
    if (st === 'deleted' && !it.disabled) return false;
    if (mode === 'dark' && !it.dark) return false;
    if (mode === 'day' && it.dark) return false;
    if (q) {
      const hay = `${it.name} ${it.category} ${it.source} ${it.id}`.toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });
}

function renderBuiltin() {
  const list = filteredBuiltin();
  const maxPage = Math.max(0, Math.ceil(list.length / PAGE_SIZE) - 1);
  if (page > maxPage) page = maxPage;
  const slice = list.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE);
  document.getElementById('bSummary').textContent = `Showing ${slice.length} of ${list.length} matching built-in clips (${state.builtin.count || 0} total)`;
  document.getElementById('pagerInfo').textContent = `Page ${page + 1} of ${maxPage + 1}`;
  const grid = document.getElementById('builtinGrid');
  if (!state.builtin.items.length) {
    grid.innerHTML = '<div class="sub">Built-in catalog not found. Check volume mount or internet access.</div>';
    return;
  }
  if (!slice.length) {
    grid.innerHTML = '<div class="sub">No built-in wallpapers match this filter.</div>';
    return;
  }
  grid.innerHTML = slice.map(it => `
    <div class="clip ${it.disabled ? 'deleted' : ''}">
      <img class="thumb" loading="lazy" src="${esc(it.thumb_url)}" alt="${esc(it.name)}" />
      <div class="clip-body">
        <div class="clip-title">${esc(it.name)}</div>
        <div class="badges">
          <span class="badge">${esc(it.source)}</span>
          ${it.category ? `<span class="badge">${esc(it.category)}</span>` : ''}
          <span class="badge ${it.dark ? 'dark' : ''}">${it.dark ? 'Dark OLED' : 'Day'}</span>
          ${it.disabled ? '<span class="badge del">Deleted</span>' : ''}
        </div>
        <div class="clip-actions">
          <button class="secondary sm" data-action="dark" data-id="${esc(it.id)}" data-dark="${it.dark ? '1' : '0'}">${it.dark ? 'Set Day' : 'Set Dark'}</button>
          <button class="${it.disabled ? 'ok' : 'danger'} sm" data-action="toggle" data-id="${esc(it.id)}">${it.disabled ? 'Restore' : 'Delete'}</button>
        </div>
      </div>
    </div>`).join('');
}

function renderYoutube() {
  const custom = state.cfg.youtube_custom || [];
  document.getElementById('customList').innerHTML = custom.length
    ? custom.map(x => `<div class="list-item"><div><b>${esc(x.title)}</b> <span class="mono">${esc(x.videoId)}</span></div><button class="danger sm" data-action="del-yt" data-vid="${esc(x.videoId)}">Remove</button></div>`).join('')
    : '<div class="sub" style="margin:0">No custom YouTube clips yet.</div>';

  const customIds = new Set(custom.map(x => 'yt-' + x.videoId));
  const aerialActive = (state.cat.items || []).filter(x => x.id.startsWith('yt-') && !customIds.has(x.id));
  const ytGrid = document.getElementById('ytGrid');
  ytGrid.innerHTML = aerialActive.length
    ? aerialActive.map(it => `
      <div class="clip">
        <img class="thumb" loading="lazy" src="/thumb/${esc(it.id)}.jpg" alt="${esc(it.name)}" />
        <div class="clip-body">
          <div class="clip-title">${esc(it.name)}</div>
          <div class="badges"><span class="badge">${esc(it.category)}</span></div>
          <div class="clip-actions">
            <button class="danger sm" data-action="toggle" data-id="${esc(it.id)}">Delete</button>
          </div>
        </div>
      </div>`).join('')
    : '<div class="sub">No active AerialViews-Plus clips.</div>';

  const deletedYt = (state.cfg.disabled_ids || []).filter(id => id.startsWith('yt-'));
  document.getElementById('ytDeletedList').innerHTML = deletedYt.length
    ? deletedYt.map(id => `<div class="list-item"><span class="mono">${esc(id)}</span><button class="ok sm" data-action="toggle" data-id="${esc(id)}">Restore</button></div>`).join('')
    : '<div class="sub" style="margin:0">No deleted YouTube clips.</div>';
}

function renderLocal() {
  const list = state.local.items || [];
  const grid = document.getElementById('localGrid');
  grid.innerHTML = list.length
    ? list.map(it => `
      <div class="clip ${it.disabled ? 'deleted' : ''}">
        <img class="thumb" loading="lazy" src="/thumb/${esc(it.id)}.jpg" alt="${esc(it.name)}" />
        <div class="clip-body">
          <div class="clip-title">${esc(it.name)}</div>
          <div class="badges">
            <span class="badge">${esc(it.codec)}</span>
            ${it.height ? `<span class="badge">${esc(it.height)}p</span>` : ''}
            <span class="badge ${it.dark ? 'dark' : ''}">${it.dark ? 'Dark' : 'Day'}</span>
            ${it.disabled ? '<span class="badge del">Hidden</span>' : ''}
          </div>
          <div class="clip-actions">
            <button class="${it.disabled ? 'ok' : 'secondary'} sm" data-action="toggle" data-id="${esc(it.id)}">${it.disabled ? 'Restore' : 'Hide'}</button>
            <button class="danger sm" data-action="del-local" data-id="${esc(it.id)}" data-name="${esc(it.filename)}">Delete File</button>
          </div>
        </div>
      </div>`).join('')
    : '<div class="sub">No local .mp4/.mov files found in data/videos/.</div>';
}

document.body.addEventListener('click', async (ev) => {
  const btn = ev.target.closest('button[data-action]');
  if (!btn) return;
  const act = btn.dataset.action;
  try {
    if (act === 'toggle') {
      const r = await apiPost('/api/disabled/toggle', { id: btn.dataset.id });
      note(r.disabled ? `Deleted ${r.id} (sync TV to apply)` : `Restored ${r.id} (sync TV to apply)`);
      await loadAll();
    } else if (act === 'dark') {
      const nextDark = btn.dataset.dark !== '1';
      await apiPost('/api/override', { id: btn.dataset.id, dark: nextDark });
      note(`Marked ${nextDark ? 'Dark OLED' : 'Day'} (sync TV to apply)`);
      await loadAll();
    } else if (act === 'del-yt') {
      await apiPost('/api/youtube/remove', { videoId: btn.dataset.vid });
      note(`Removed custom YouTube clip ${btn.dataset.vid}`);
      await loadAll();
    } else if (act === 'del-local') {
      if (!confirm(`Permanently delete ${btn.dataset.name} from disk?`)) return;
      await apiPost('/api/local/delete', { id: btn.dataset.id });
      note(`Deleted ${btn.dataset.name}`);
      await loadAll();
    }
  } catch (err) {
    note('Error: ' + err.message);
  }
});

async function bulkSet(flag) {
  const list = filteredBuiltin();
  if (!list.length) return;
  if (flag && !confirm(`Delete all ${list.length} matching built-in wallpapers from your TV?`)) return;
  try {
    await apiPost('/api/disabled/set', { ids: list.map(x => x.id), disabled: flag });
    note(`${flag ? 'Deleted' : 'Restored'} ${list.length} built-in wallpapers. Sync TV to apply.`);
    await loadAll();
  } catch (err) {
    note('Error: ' + err.message);
  }
}

async function saveCfg() {
  const body = {
    youtube_enabled: document.getElementById('ytEnabled').value === 'true',
    youtube_max_items: Number(document.getElementById('ytMax').value),
    max_height: Number(document.getElementById('maxH').value),
    loop_seconds_default: Number(document.getElementById('loopS').value),
    youtube_themes: document.getElementById('ytThemes').value.split(',').map(s => s.trim()).filter(Boolean)
  };
  await apiPost('/api/config', body);
  note('Saved settings. Sync catalog on Luma to apply.');
  await loadAll();
}

async function addYt() {
  try {
    const d = await apiPost('/api/youtube/add', { url: ytUrl.value, title: ytTitle.value, category: ytCat.value });
    note(`Added ${d.videoId}`);
    ytUrl.value = ''; ytTitle.value = '';
    await loadAll();
  } catch (err) {
    note('Error: ' + err.message);
  }
}

async function syncAerial() {
  note('Syncing AerialViews-Plus catalog...');
  try {
    const d = await apiPost('/api/sync', {});
    note(`Synced ${d.aerial_entries} AerialViews-Plus entries`);
    await loadAll();
  } catch (err) {
    note('Error: ' + err.message);
  }
}

loadAll();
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
            if route == "/api/builtin":
                self._send_json(200, store.build_builtin_view())
                return
            if route == "/api/local":
                disabled = set(store.load_config()["disabled_ids"])
                items = [
                    {
                        "id": item_id,
                        "filename": meta["filename"],
                        "name": meta["name"],
                        "codec": meta.get("codec", "H264"),
                        "height": meta.get("height", 0),
                        "duration": meta.get("duration"),
                        "dark": bool(meta.get("dark", False)),
                        "disabled": item_id in disabled,
                    }
                    for item_id, _path, meta in store.list_local_items()
                ]
                self._send_json(200, {"items": items})
                return
            if route == "/catalog.json":
                self._send_json(200, store.build_catalog(self._base_url()))
                return
            if route.startswith("/builtin-thumb/") and route.endswith(".jpg"):
                idx_s = route[len("/builtin-thumb/") : -4]
                if not idx_s.isdigit():
                    self._send_json(400, {"error": "Invalid thumbnail index"})
                    return
                data = store.builtin_thumb_bytes(int(idx_s))
                if data is None:
                    self._send_json(404, {"error": "Thumbnail not found"})
                    return
                self.send_response(200)
                self.send_header("Content-Type", "image/jpeg")
                self.send_header("Cache-Control", "public, max-age=86400")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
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
                if route == "/api/disabled/set":
                    body = self._read_json_body()
                    ids = body.get("ids")
                    if not isinstance(ids, list):
                        raise ValueError("ids list required")
                    self._send_json(200, store.set_disabled_bulk(ids, bool(body.get("disabled", True))))
                    return
                if route == "/api/override":
                    body = self._read_json_body()
                    vid = str(body.get("id") or "")
                    self._send_json(200, store.set_override(vid, body))
                    return
                if route == "/api/local/delete":
                    body = self._read_json_body()
                    self._send_json(200, store.delete_local_file(str(body.get("id") or "")))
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
