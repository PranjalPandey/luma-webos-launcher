# Luma Companion Wallpaper Server

A lightweight Docker service you run on your laptop (alongside CrossWatch) to manage **all** of your Luma TV video wallpapers from one place — without rebuilding Luma or reinstalling the IPK.

## What It Gives You

- **Live catalog (`GET /catalog.json`)** — synced by Luma on startup and via **Settings › Wallpaper › Sync catalog**.
- **`AerialViews-Plus` YouTube aerials** — automatically pulls the curated catalog (`771` videos / `1,195` segments) from GitHub, filters by your chosen themes & limit, and resolves direct `16:9` H.264/H.265 streams on demand with `yt-dlp` (cached for 4 hours).
- **Custom YouTube videos** — paste any YouTube URL or ID in the web UI, set optional `start_ms` / `end_ms` / `loop_seconds` / `dark`.
- **Local MP4/MOV folder (`./data/videos/`)** — drop any video file in; posters (`1920×1080` still + `320×180` thumbnail), duration, and dark/day OLED classification are generated automatically with `ffmpeg`.
- **Hide or override built-in clips** — toggle any built-in Luma video ID off or override its name/category/dark flag/loop duration.
- **Offline fallback** — if your laptop is off or Tailscale is disconnected, Luma automatically keeps playing its built-in catalog.

## Quick Start

```bash
cd tools/wallpaper-server
docker compose up -d --build
```

Open `http://localhost:8787` on your laptop to manage videos, themes, and settings.

## Connecting Your LG TV

- **Same LAN:** set **Settings › Wallpaper › Wallpaper server URL** in Luma to `http://<your-laptop-lan-ip>:8787`.
- **Over Tailscale (recommended):**
  - Plain HTTP: `http://<your-laptop-tailscale-ip>:8787`, or
  - HTTPS via Tailscale Serve (gives a valid TLS cert automatically):
    ```bash
    tailscale serve --bg 8787
    ```
    Then enter `https://<your-laptop>.<your-tailnet>.ts.net` in Luma.

## Updating `yt-dlp`

YouTube changes signatures occasionally. Whenever needed, rebuild the container to pull the latest `yt-dlp`:

```bash
docker compose build --no-cache && docker compose up -d
```

## Endpoints

| Endpoint              | Purpose                                                             |
| --------------------- | ------------------------------------------------------------------- |
| `GET /`               | Web admin UI                                                        |
| `GET /health`         | Health check                                                        |
| `GET /catalog.json`   | Live merged wallpaper catalog consumed by Luma                      |
| `GET /resolve/<id>`   | Resolves a YouTube wallpaper to a direct `16:9` H.264/H.265 MP4 URL |
| `GET /stream/<id>`    | Range-enabled streaming for local videos in `./data/videos/`        |
| `GET /thumb/<id>.jpg` | Cached `320×180` thumbnail                                          |
| `GET /still/<id>.jpg` | Cached `1920×1080` handoff still                                    |
