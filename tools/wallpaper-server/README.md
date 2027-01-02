# Luma Companion Wallpaper Server

A lightweight Docker service you run on your laptop (alongside CrossWatch) to manage **all** of your Luma TV video wallpapers from one place — without rebuilding Luma or reinstalling the IPK.

## What It Gives You

- **Live catalog (`GET /catalog.json`)** — synced by Luma on startup and via **Settings › Wallpaper › Sync catalog**.
- **`AerialViews-Plus` YouTube aerials** — automatically pulls the curated catalog (`771` videos / `1,195` segments) from GitHub, filters by your chosen themes & limit, and resolves direct `16:9` H.264/H.265 streams on demand with `yt-dlp` (cached for 4 hours).
- **Custom YouTube videos** — paste any YouTube URL or ID in the web UI, set optional `start_ms` / `end_ms` / `loop_seconds` / `dark`.
- **Local MP4/MOV folder (`./data/videos/`)** — drop any video file in; posters (`1920×1080` still + `320×180` thumbnail), duration, and dark/day OLED classification are generated automatically with `ffmpeg`.
- **Manage all 334 built-in Luma wallpapers** — browse, search, filter by source/status/mode with thumbnail previews, toggle **Dark OLED / Day**, and **Delete** or **Restore** individual or bulk clips directly from your laptop; changes sync to the TV via `GET /catalog.json`.
- **Offline fallback** — if your laptop is off or Tailscale is disconnected, Luma automatically keeps playing its built-in catalog.

## Quick Start

```bash
cd tools/wallpaper-server
docker compose up -d --build
```

Open `http://localhost:8788` on your laptop to manage videos, themes, and settings. _(Uses port `8788` by default so it stays separate from CrossWatch on `8787`.)_

## Connecting Your LG TV

- **Same LAN:** set **Settings › Wallpaper › Server URL** in Luma to `http://<your-laptop-lan-ip>:8788`.
- **Over Tailscale (recommended):**
  - Plain HTTP: `http://<your-laptop-tailscale-ip>:8788`, or
  - HTTPS via Tailscale Serve on a dedicated port so it does not overwrite CrossWatch's `:443` route:
    ```bash
    tailscale serve --bg --https=8443 8788
    ```
    Then set `LUMA_PUBLIC_URL=https://<your-laptop>.<your-tailnet>.ts.net:8443` in `docker-compose.yml` and enter that same URL in Luma.

## Updating `yt-dlp`

YouTube changes signatures occasionally. Whenever needed, rebuild the container to pull the latest `yt-dlp`:

```bash
docker compose build --no-cache && docker compose up -d
```

## Endpoints

| Endpoint                       | Purpose                                                             |
| ------------------------------ | ------------------------------------------------------------------- |
| `GET /`                        | Tabbed web admin UI (Built-In, YouTube, Local, Settings)            |
| `GET /health`                  | Health check                                                        |
| `GET /catalog.json`            | Live merged wallpaper catalog consumed by Luma                      |
| `GET /api/builtin`             | All 334 built-in Luma clips with delete/override status             |
| `GET /builtin-thumb/<idx>.jpg` | Thumbnail preview for a built-in clip                               |
| `GET /api/local`               | Local `.mp4`/`.mov` files including hidden ones                     |
| `GET /resolve/<id>`            | Resolves a YouTube wallpaper to a direct `16:9` H.264/H.265 MP4 URL |
| `GET /stream/<id>`             | Range-enabled streaming for local videos in `./data/videos/`        |
| `GET /thumb/<id>.jpg`          | Cached `320×180` thumbnail                                          |
| `GET /still/<id>.jpg`          | Cached `1920×1080` handoff still                                    |
| `POST /api/disabled/toggle`    | Toggle delete/restore for one wallpaper ID                          |
| `POST /api/disabled/set`       | Bulk delete/restore for a list of wallpaper IDs                     |
| `POST /api/override`           | Override name/category/source/dark/loop_seconds for a built-in clip |
| `POST /api/local/delete`       | Permanently delete a local video file from `./data/videos/`         |
