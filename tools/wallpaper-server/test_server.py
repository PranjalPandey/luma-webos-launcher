import http.server
import json
import sys
import tempfile
import threading
import unittest
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import server  # noqa: E402


class WallpaperServerTests(unittest.TestCase):
    def test_extract_youtube_id(self):
        self.assertEqual(server.extract_youtube_id("5MtaQzFseho"), "5MtaQzFseho")
        self.assertEqual(
            server.extract_youtube_id("https://www.youtube.com/watch?v=EColTNIbOko&t=12"),
            "EColTNIbOko",
        )
        self.assertEqual(
            server.extract_youtube_id("https://youtu.be/5MtaQzFseho?si=abc"),
            "5MtaQzFseho",
        )
        self.assertEqual(
            server.extract_youtube_id("https://www.youtube.com/shorts/5MtaQzFseho"),
            "5MtaQzFseho",
        )
        self.assertIsNone(server.extract_youtube_id("https://example.com/video.mp4"))
        self.assertIsNone(server.extract_youtube_id("short"))

    def test_select_best_format_prefers_exact_16_9_h264(self):
        info = {
            "formats": [
                {"url": "https://a/vp9.webm", "protocol": "https", "ext": "webm", "vcodec": "vp9", "width": 3840, "height": 2160, "tbr": 9000},
                {"url": "https://a/av1.mp4", "protocol": "https", "ext": "mp4", "vcodec": "av01.0.12M.08", "width": 1920, "height": 1080, "tbr": 5000},
                {"url": "https://a/dci.mp4", "protocol": "https", "ext": "mp4", "vcodec": "avc1.640033", "width": 4096, "height": 2160, "tbr": 8000},
                {"url": "https://a/1080.mp4", "protocol": "https", "ext": "mp4", "vcodec": "avc1.640028", "width": 1920, "height": 1080, "acodec": "none", "tbr": 4200},
                {"url": "https://a/720.mp4", "protocol": "https", "ext": "mp4", "vcodec": "avc1.4d401f", "width": 1280, "height": 720, "acodec": "mp4a.40.2", "tbr": 2000},
            ]
        }
        picked = server.select_best_format(info, max_height=1080, prefer_hevc=False)
        self.assertIsNotNone(picked)
        self.assertEqual(picked["url"], "https://a/1080.mp4")
        self.assertEqual(picked["codec"], "H264")

    def test_range_header_parsing(self):
        self.assertEqual(server.parse_range_header("bytes=0-9", 100), (0, 9))
        self.assertEqual(server.parse_range_header("bytes=50-", 100), (50, 99))
        self.assertEqual(server.parse_range_header("bytes=-10", 100), (90, 99))
        self.assertIsNone(server.parse_range_header("bytes=100-120", 100))
        self.assertIsNone(server.parse_range_header("items=0-10", 100))

    def test_http_catalog_and_range_stream(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = server.WallpaperStore(Path(tmp))
            # Seed fake AerialViews-Plus cache and a local dummy MP4
            store._write_json(
                store.aerial_cache_path,
                [
                    {"videoId": "5MtaQzFseho", "title": "Norway", "channel": "Epic", "theme": "SNOW_MOUNTAINS,NATURE", "startMs": 10000, "endMs": 70000},
                    {"videoId": "EColTNIbOko", "title": "Cats", "channel": "PetTV", "theme": "PETS", "startMs": 0, "endMs": 60000},
                ],
            )
            sample = store.videos_dir / "demo_clip.mp4"
            sample.write_bytes(b"0123456789ABCDEF")
            store.add_youtube_custom({"url": "https://youtu.be/dQw4w9WgXcQ", "title": "Custom Aerial", "category": "Space", "dark": True})
            store.toggle_disabled("dh-old-clip")

            httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), server.make_handler(store))
            port = httpd.server_address[1]
            t = threading.Thread(target=httpd.serve_forever, daemon=True)
            t.start()
            try:
                catalog = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/catalog.json").read())
                self.assertEqual(catalog["disabled_ids"], ["dh-old-clip"])
                ids = [x["id"] for x in catalog["items"]]
                self.assertIn("yt-5MtaQzFseho", ids)
                self.assertIn("yt-dQw4w9WgXcQ", ids)
                self.assertNotIn("yt-EColTNIbOko", ids)  # filtered out by theme
                local_items = [x for x in catalog["items"] if x["category"] == "Local"]
                self.assertEqual(len(local_items), 1)
                # Range request on local clip returns HTTP 206
                req = urllib.request.Request(local_items[0]["url"], headers={"Range": "bytes=4-7"})
                with urllib.request.urlopen(req) as resp:
                    self.assertEqual(resp.status, 206)
                    self.assertEqual(resp.read(), b"4567")
                # Remove custom clip
                store.remove_youtube_custom("dQw4w9WgXcQ")
                catalog2 = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/catalog.json").read())
                self.assertNotIn("yt-dQw4w9WgXcQ", [x["id"] for x in catalog2["items"]])
            finally:
                httpd.shutdown()
                httpd.server_close()

    def test_builtin_library_overrides_and_local_delete(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = server.WallpaperStore(Path(tmp))
            local_file = store.videos_dir / "test_loop.mp4"
            local_file.write_bytes(b"FAKEVIDEO")

            httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), server.make_handler(store))
            port = httpd.server_address[1]
            t = threading.Thread(target=httpd.serve_forever, daemon=True)
            t.start()
            try:
                # Built-in library loads all 334 clips from the repo with thumbnail bytes.
                builtin = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/api/builtin").read())
                self.assertEqual(builtin["count"], 334)
                self.assertEqual(builtin["hidden_count"], 0)
                first_id = builtin["items"][0]["id"]
                second_id = builtin["items"][1]["id"]
                thumb = urllib.request.urlopen(f"http://127.0.0.1:{port}/builtin-thumb/0.jpg").read()
                self.assertEqual(thumb[:2], b"\xff\xd8")

                # Bulk delete marks both built-in IDs disabled in /catalog.json and /api/builtin.
                req = urllib.request.Request(
                    f"http://127.0.0.1:{port}/api/disabled/set",
                    data=json.dumps({"ids": [first_id, second_id], "disabled": True}).encode(),
                    headers={"Content-Type": "application/json"},
                    method="POST",
                )
                urllib.request.urlopen(req).read()
                builtin_after = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/api/builtin").read())
                self.assertEqual(builtin_after["hidden_count"], 2)
                catalog = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/catalog.json").read())
                self.assertIn(first_id, catalog["disabled_ids"])
                self.assertIn(second_id, catalog["disabled_ids"])

                # Override dark flag propagates to /api/builtin and /catalog.json.
                ov_req = urllib.request.Request(
                    f"http://127.0.0.1:{port}/api/override",
                    data=json.dumps({"id": first_id, "dark": False}).encode(),
                    headers={"Content-Type": "application/json"},
                    method="POST",
                )
                urllib.request.urlopen(ov_req).read()
                catalog_ov = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/catalog.json").read())
                self.assertEqual(catalog_ov["overrides"][first_id]["dark"], False)

                # Local list exposes file and /api/local/delete removes it from disk.
                local_list = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/api/local").read())
                self.assertEqual(len(local_list["items"]), 1)
                del_req = urllib.request.Request(
                    f"http://127.0.0.1:{port}/api/local/delete",
                    data=json.dumps({"id": local_list["items"][0]["id"]}).encode(),
                    headers={"Content-Type": "application/json"},
                    method="POST",
                )
                urllib.request.urlopen(del_req).read()
                self.assertFalse(local_file.exists())
            finally:
                httpd.shutdown()
                httpd.server_close()


if __name__ == "__main__":
    unittest.main()
