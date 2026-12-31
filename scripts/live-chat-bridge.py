"""Lightweight multi-platform live chat bridge for ScreenX (YouTube + TikTok).

Key guarantees:
  - Singleton PID guard prevents duplicate/orphan bridge processes (no chat spam).
  - Deduplicates both YouTube and TikTok messages by message ID across reconnects.
  - Once connected to a live chat, stays connected cleanly with calm backoff.
  - Uses the user's default system browser for login (no new browser profile created).
"""
from __future__ import annotations

import argparse
import asyncio
import gzip
import json
import os
import re
import shutil
import signal
import socket
import sys
import threading
import time
import webbrowser
from pathlib import Path
from typing import Optional

import requests

USER_AGENT = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
    "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36"
)

_STATUS_LOCK = threading.Lock()
_STATUS_PARTS: dict[str, str] = {}


def set_status(channel: str, msg: str) -> None:
    with _STATUS_LOCK:
        _STATUS_PARTS[channel] = msg
        combined = " | ".join(v for _, v in sorted(_STATUS_PARTS.items()) if v)
    try:
        sys.stderr.write(combined + "\n")
        sys.stderr.flush()
    except Exception:
        pass


def log_status(msg: str) -> None:
    try:
        sys.stderr.write(msg + "\n")
        sys.stderr.flush()
    except Exception:
        pass


def app_data_dir() -> Path:
    base = os.environ.get("LOCALAPPDATA") or os.path.expanduser("~")
    d = Path(base) / "ScreenX"
    d.mkdir(parents=True, exist_ok=True)
    return d


def auth_file_path() -> Path:
    return app_data_dir() / "live_chat_auth.json"


def yt_cookies_path() -> Path:
    return app_data_dir() / "live_chat_cookies_yt.json"


def pid_file_path() -> Path:
    return app_data_dir() / "live_chat_bridge.pid"


def claim_singleton_pid() -> None:
    """Terminate any previous orphan bridge process so duplicate chat never happens."""
    p = pid_file_path()
    my_pid = os.getpid()
    if p.is_file():
        try:
            old_pid = int(p.read_text(encoding="utf-8").strip())
            if old_pid > 0 and old_pid != my_pid:
                if os.name == "nt":
                    import subprocess
                    subprocess.run(
                        ["taskkill", "/F", "/T", "/PID", str(old_pid)],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        creationflags=0x08000000,
                    )
                else:
                    os.kill(old_pid, signal.SIGTERM)
        except Exception:
            pass
    try:
        p.write_text(str(my_pid), encoding="utf-8")
    except OSError:
        pass


def release_singleton_pid() -> None:
    p = pid_file_path()
    try:
        if p.is_file() and p.read_text(encoding="utf-8").strip() == str(os.getpid()):
            p.unlink(missing_ok=True)
    except OSError:
        pass


def load_auth() -> dict:
    p = auth_file_path()
    if not p.is_file():
        return {"youtube": {}, "tiktok": {}}
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            return {"youtube": {}, "tiktok": {}}
        data.setdefault("youtube", {})
        data.setdefault("tiktok", {})
        return data
    except Exception:
        return {"youtube": {}, "tiktok": {}}


def save_auth(data: dict) -> None:
    p = auth_file_path()
    tmp = p.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, indent=2, ensure_ascii=False), encoding="utf-8")
    tmp.replace(p)


def load_yt_session() -> requests.Session:
    session = requests.Session()
    session.headers.update(
        {
            "User-Agent": USER_AGENT,
            "Accept-Language": "id-ID,id;q=0.9,en;q=0.8",
        }
    )
    p = yt_cookies_path()
    if p.is_file():
        try:
            for c in json.loads(p.read_text(encoding="utf-8")):
                if c.get("name") and c.get("value"):
                    session.cookies.set(
                        c["name"],
                        c["value"],
                        domain=c.get("domain", ".youtube.com"),
                        path=c.get("path", "/"),
                    )
        except Exception:
            pass
    return session


def refresh_youtube_identity(session: requests.Session) -> tuple[str, str]:
    """Auto-detect YouTube channel_id (UC...) and @handle from the logged-in session."""
    auth = load_auth()
    yt = auth.get("youtube") or {}
    channel_id = (yt.get("channel_id") or "").strip()
    label = (yt.get("label") or "").strip()

    if not label.startswith("@"):
        try:
            r = session.get("https://www.youtube.com/feed/you", timeout=10, allow_redirects=True)
            m_h = re.search(r'"canonicalBaseUrl":"/@([^"]+)"', r.text)
            if m_h:
                label = f"@{m_h.group(1)}"
        except Exception:
            pass

    if not channel_id.startswith("UC"):
        try:
            r = session.get("https://studio.youtube.com", timeout=10, allow_redirects=True)
            m_cid = re.search(r"(UC[A-Za-z0-9_-]{22})", r.url + " " + r.text[:300000])
            if m_cid:
                channel_id = m_cid.group(1)
        except Exception:
            pass

    if channel_id != yt.get("channel_id") or (label and label != yt.get("label")):
        if channel_id or label.startswith("@"):
            auth["youtube"] = {
                "logged_in": True,
                "channel_id": channel_id,
                "label": label or yt.get("label") or "Akun YouTube",
                "updated_at": int(time.time()),
            }
            save_auth(auth)

    return channel_id, label


def run_login(platform: str) -> int:
    """Open the platform login/studio page in the user's DEFAULT browser (no new profile)."""
    if platform == "youtube":
        # If cookies already exist, try refreshing handle/channel_id immediately.
        session = load_yt_session()
        if yt_cookies_path().is_file():
            cid, label = refresh_youtube_identity(session)
            if cid or label.startswith("@"):
                log_status(f"YT: Terhubung ({label or cid})")
                return 0
        url = "https://studio.youtube.com"
        log_status("YT: Dibuka di browser bawaan. Pastikan sudah login YouTube.")
        webbrowser.open(url, new=2)
        return 0
    elif platform == "tiktok":
        url = "https://livecenter.tiktok.com"
        log_status("TT: Dibuka di browser bawaan. Pastikan sudah login TikTok.")
        webbrowser.open(url, new=2)
        return 0
    return 1


def run_logout(platform: str) -> int:
    auth = load_auth()
    auth[platform] = {}
    save_auth(auth)
    pdir = app_data_dir() / "live_chat_profile" / platform
    if pdir.exists():
        shutil.rmtree(pdir, ignore_errors=True)
    if platform == "youtube":
        cp = yt_cookies_path()
        if cp.is_file():
            try:
                cp.unlink()
            except OSError:
                pass
    log_status(f"{platform.upper()}: Logout selesai")
    return 0


def print_status() -> int:
    print(json.dumps(load_auth(), ensure_ascii=False))
    return 0


class TcpChatSender:
    """Thread-safe persistent TCP sender with auto-reconnect."""

    def __init__(self, host: str, port: int) -> None:
        self.host = host
        self.port = port
        self._lock = threading.Lock()
        self._sock: Optional[socket.socket] = None

    def send(
        self,
        platform: str,
        username: str = "",
        text: str = "",
        kind: str = "chat",
        badge: str = "",
        viewers: Optional[int] = None,
    ) -> None:
        if kind == "viewers" and viewers is not None:
            obj = {"platform": platform, "kind": "viewers", "viewers": int(viewers)}
        else:
            text = (text or "").strip()
            if kind == "chat" and not text:
                return
            obj = {
                "platform": platform,
                "kind": kind or "chat",
                "username": username or "user",
                "text": text,
            }
            if badge:
                obj["badge"] = badge
        payload = (json.dumps(obj, ensure_ascii=False) + "\n").encode("utf-8")

        last_err: Optional[OSError] = None
        with self._lock:
            for _ in range(2):
                try:
                    if self._sock is None:
                        self._sock = socket.create_connection(
                            (self.host, self.port), timeout=3
                        )
                        try:
                            self._sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                        except OSError:
                            pass
                    self._sock.sendall(payload)
                    return
                except OSError as exc:
                    last_err = exc
                    self._close_unlocked()
                    time.sleep(0.2)
        if last_err is not None:
            log_status(f"CHAT TCP gagal ({platform}): {type(last_err).__name__}: {last_err}")

    def _close_unlocked(self) -> None:
        if self._sock is not None:
            try:
                self._sock.close()
            except OSError:
                pass
            self._sock = None

    def close(self) -> None:
        with self._lock:
            self._close_unlocked()


def extract_youtube_video_id(raw: str) -> Optional[str]:
    s = raw.strip()
    if not s:
        return None
    if re.fullmatch(r"[A-Za-z0-9_-]{11}", s):
        return s
    patterns = [
        r"[?&]v=([A-Za-z0-9_-]{11})",
        r"youtu\.be/([A-Za-z0-9_-]{11})",
        r"youtube\.com/live/([A-Za-z0-9_-]{11})",
        r"studio\.youtube\.com/video/([A-Za-z0-9_-]{11})",
    ]
    for pat in patterns:
        m = re.search(pat, s)
        if m:
            return m.group(1)
    return None


def extract_tiktok_username(raw: str) -> Optional[str]:
    s = raw.strip()
    if not s:
        return None
    m = re.search(r"tiktok\.com/@([A-Za-z0-9._-]+)", s)
    if m:
        return m.group(1)
    s = s.lstrip("@").split("/")[0].strip()
    return s or None


def auto_detect_youtube_live_id(
    session: requests.Session, target_hint: str = "", use_saved_identity: bool = True
) -> Optional[str]:
    """Find active live video ID for a channel_id, @handle, live URL, or saved login."""
    candidates: list[str] = []
    hint = (target_hint or "").strip()
    if hint:
        if hint.startswith("http://") or hint.startswith("https://"):
            candidates.append(hint)
        elif hint.startswith("@"):
            candidates.append(f"https://www.youtube.com/{hint}/live")
        elif re.fullmatch(r"UC[A-Za-z0-9_-]{22}", hint):
            candidates.append(f"https://www.youtube.com/channel/{hint}/live")

    if use_saved_identity:
        channel_id, label = refresh_youtube_identity(session)
        if label.startswith("@"):
            url = f"https://www.youtube.com/{label}/live"
            if url not in candidates:
                candidates.append(url)
        if channel_id.startswith("UC"):
            url = f"https://www.youtube.com/channel/{channel_id}/live"
            if url not in candidates:
                candidates.append(url)

    for url in candidates:
        try:
            r = session.get(url, timeout=12, allow_redirects=True)
            html = r.text
            is_live = (
                '"isLiveNow":true' in html
                or '"isLive":true' in html
                or '"liveChatRenderer"' in html
            )
            if not is_live:
                continue
            vid = extract_youtube_video_id(r.url)
            if vid:
                return vid
            for pat in (
                r'<link rel="canonical" href="[^"]*v=([A-Za-z0-9_-]{11})"',
                r'"canonicalUrl":"[^"]*v=([A-Za-z0-9_-]{11})"',
                r'"videoId":"([A-Za-z0-9_-]{11})"',
            ):
                m_vid = re.search(pat, html)
                if m_vid:
                    return m_vid.group(1)
        except Exception:
            continue
    return None


def youtube_text_from_runs(runs: list[dict]) -> str:
    parts = []
    for r in runs or []:
        if "text" in r:
            parts.append(r["text"])
        elif "emoji" in r:
            emoji = r["emoji"]
            shortcuts = emoji.get("shortcuts") or []
            if shortcuts:
                parts.append(shortcuts[0])
            elif emoji.get("emojiId"):
                parts.append(emoji["emojiId"])
    return "".join(parts).strip()


def run_youtube_worker(
    raw_target: str,
    auto_mode: bool,
    sender: TcpChatSender,
    stop_event: threading.Event,
) -> None:
    session = load_yt_session()
    seen_ids: set[str] = set()
    clean_target = (raw_target or "").strip()

    while not stop_event.is_set():
        video_id = extract_youtube_video_id(clean_target) if clean_target else None
        if not video_id and (auto_mode or clean_target):
            set_status("YT", "YT: Cek live...")
            video_id = auto_detect_youtube_live_id(
                session, target_hint=clean_target, use_saved_identity=auto_mode
            )
            if not video_id:
                set_status("YT", "YT: Standby (belum live)")
                stop_event.wait(12)
                continue
        if not video_id:
            set_status("YT", "YT: Login dulu")
            return

        try:
            set_status("YT", f"YT: Menghubungkan ({video_id})...")
            page = session.get(
                f"https://www.youtube.com/watch?v={video_id}", timeout=12
            )
            html = page.text

            key_m = re.search(r'"INNERTUBE_API_KEY":"([^"]+)"', html)
            cont_m = re.search(
                r'"liveChatRenderer".*?"continuation":"([^"]+)"', html, re.DOTALL
            )
            if not cont_m:
                chat_page = session.get(
                    f"https://www.youtube.com/live_chat?v={video_id}", timeout=12
                )
                chat_html = chat_page.text
                if not key_m:
                    key_m = re.search(r'"INNERTUBE_API_KEY":"([^"]+)"', chat_html)
                cont_m = re.search(r'"continuation":"([^"]+)"', chat_html)

            if not key_m or not cont_m:
                set_status("YT", "YT: Chat belum aktif, cek lagi...")
                stop_event.wait(8)
                continue

            api_key = key_m.group(1)
            continuation = cont_m.group(1)
            api_url = f"https://www.youtube.com/youtubei/v1/live_chat/get_live_chat?key={api_key}"
            meta_url = f"https://www.youtube.com/youtubei/v1/updated_metadata?key={api_key}"
            m_vc = re.search(r'"concurrentViewers"\s*:\s*"?(\d+)"?', html)
            if m_vc:
                sender.send("youtube", kind="viewers", viewers=int(m_vc.group(1)))
            set_status("YT", "YT: Terhubung")
            first_batch = True
            last_viewer_poll = 0.0

            while not stop_event.is_set():
                now_ts = time.monotonic()
                if now_ts - last_viewer_poll >= 15.0:
                    last_viewer_poll = now_ts
                    try:
                        m_resp = session.post(
                            meta_url,
                            json={
                                "context": {
                                    "client": {
                                        "clientName": "WEB",
                                        "clientVersion": "2.20250101.00.00",
                                    }
                                },
                                "videoId": video_id,
                            },
                            timeout=8,
                        )
                        if m_resp.status_code == 200:
                            for m_act in (m_resp.json().get("actions") or []):
                                vr = (
                                    (m_act.get("updateViewershipAction") or {})
                                    .get("viewCount")
                                    or {}
                                ).get("videoViewCountRenderer") or {}
                                raw_v = vr.get("originalViewCount") or youtube_text_from_runs(
                                    (vr.get("viewCount") or {}).get("runs") or []
                                )
                                digits = re.sub(r"[^0-9]", "", str(raw_v or ""))
                                if digits:
                                    sender.send("youtube", kind="viewers", viewers=int(digits))
                                    break
                    except Exception:
                        pass

                body = {
                    "context": {
                        "client": {
                            "clientName": "WEB",
                            "clientVersion": "2.20250101.00.00",
                        }
                    },
                    "continuation": continuation,
                }
                resp = session.post(api_url, json=body, timeout=15)
                if resp.status_code != 200:
                    raise RuntimeError(f"HTTP {resp.status_code}")
                data = resp.json()
                lc = (data.get("continuationContents") or {}).get(
                    "liveChatContinuation"
                )
                if not lc:
                    set_status("YT", "YT: Live selesai")
                    break

                actions = lc.get("actions") or []
                for act in actions:
                    wrap = (act.get("addChatItemAction") or {}).get("item") or {}
                    kind = "chat"
                    badge = ""
                    default_text = ""
                    item = wrap.get("liveChatTextMessageRenderer")
                    if not item:
                        item = wrap.get("liveChatPaidMessageRenderer")
                        if item:
                            kind = "gift"
                            badge = (
                                (item.get("purchaseAmountText") or {}).get("simpleText")
                                or "Super Chat"
                            )
                            default_text = "Super Chat"
                    if not item:
                        item = wrap.get("liveChatPaidStickerRenderer")
                        if item:
                            kind = "gift"
                            badge = (
                                (item.get("purchaseAmountText") or {}).get("simpleText")
                                or "Super Sticker"
                            )
                            default_text = "Super Sticker"
                    if not item:
                        item = wrap.get("liveChatMembershipItemRenderer")
                        if item:
                            kind = "member"
                            badge = "Member"
                            default_text = "joined membership"
                    if not item:
                        continue
                    msg_id = item.get("id") or ""
                    if msg_id and msg_id in seen_ids:
                        continue
                    if msg_id:
                        seen_ids.add(msg_id)
                        if len(seen_ids) > 1000:
                            seen_ids.clear()
                            seen_ids.add(msg_id)
                    if first_batch:
                        continue
                    author = (
                        ((item.get("authorName") or {}).get("simpleText")) or "user"
                    )
                    text = youtube_text_from_runs(
                        (item.get("message") or {}).get("runs") or []
                    )
                    if not text and kind == "member":
                        sub = item.get("headerSubtext") or {}
                        text = (
                            youtube_text_from_runs(sub.get("runs") or [])
                            or (sub.get("simpleText") or "").strip()
                        )
                    if not text:
                        text = default_text
                    if text or kind != "chat":
                        sender.send("youtube", author, text, kind=kind, badge=badge)
                first_batch = False

                next_cont = None
                wait_ms = 2000
                for c in lc.get("continuations") or []:
                    for k in (
                        "invalidationContinuationData",
                        "timedContinuationData",
                        "liveChatReplayContinuationData",
                    ):
                        if k in c:
                            next_cont = c[k].get("continuation")
                            wait_ms = max(1200, min(5000, int(c[k].get("timeoutMs", 2000))))
                            break
                    if next_cont:
                        break
                if not next_cont:
                    break
                continuation = next_cont
                stop_event.wait(wait_ms / 1000.0)
        except Exception as exc:
            set_status("YT", f"YT: Reconnect ({type(exc).__name__})")
            stop_event.wait(8)


async def run_tiktok_async(
    username: str, sender: TcpChatSender, stop_event: threading.Event
) -> None:
    try:
        from TikTokLive import TikTokLiveClient
        from TikTokLive import events as tt_events
        from TikTokLive.events import CommentEvent, ConnectEvent, DisconnectEvent
    except ImportError:
        set_status("TT", "TT: Modul TikTokLive belum terpasang")
        return
    JoinEvent = getattr(tt_events, "JoinEvent", None)
    GiftEvent = getattr(tt_events, "GiftEvent", None)
    RoomUserSeqEvent = getattr(tt_events, "RoomUserSeqEvent", None)

    # Optional EulerStream API key (from env or %LOCALAPPDATA%\ScreenX\eulerstream_api_key.txt)
    sign_api_key = os.environ.get("SIGN_API_KEY", "").strip()
    if not sign_api_key:
        key_file = app_data_dir() / "eulerstream_api_key.txt"
        if key_file.is_file():
            try:
                sign_api_key = key_file.read_text(encoding="utf-8").strip()
            except OSError:
                pass

    if sign_api_key:
        os.environ["SIGN_API_KEY"] = sign_api_key

    seen_ids: set[str] = set()

    # Wait briefly on startup so TikTok registers the RTMP stream as LIVE.
    for _ in range(4):
        if stop_event.is_set():
            return
        await asyncio.sleep(0.5)

    def _extract_retry_after(exc: Exception, default_secs: int) -> int:
        val = getattr(exc, "retry_after", None)
        if val is None:
            resp = getattr(exc, "response", None)
            if resp is not None:
                val = getattr(resp, "headers", {}).get("Retry-After")
        try:
            if val is not None:
                secs = int(float(val))
                if secs > 0:
                    return max(20, min(secs + 2, 180))
        except Exception:
            pass
        return default_secs

    while not stop_event.is_set():
        is_connected = False
        backoff_secs = 10
        try:
            client = TikTokLiveClient(unique_id=username)

            # Check live status via TikTok Web first so we NEVER burn EulerStream
            # signing quota while the room is still starting/offline.
            try:
                live_now = await client.is_live()
            except Exception as check_exc:
                set_status("TT", f"TT: Cek live ({type(check_exc).__name__})")
                await asyncio.sleep(8)
                continue

            if not live_now:
                set_status("TT", f"TT: Standby (belum live: {username})")
                await asyncio.sleep(6)
                continue

            # If anonymous EulerStream quota is exhausted, transparently fall back
            # to built-in headless browser capture (zero extension, zero API key).
            if not sign_api_key and not _has_eulerstream_quota():
                ok = await asyncio.to_thread(
                    run_tiktok_browser_capture, username, sender, stop_event
                )
                if ok or stop_event.is_set():
                    continue
                await asyncio.sleep(10)
                continue

            set_status("TT", f"TT: Menghubungkan ({username})...")

            @client.on(ConnectEvent)
            async def _on_connect(_event: ConnectEvent) -> None:
                nonlocal is_connected
                is_connected = True
                set_status("TT", f"TT: Terhubung ({username})")

            @client.on(CommentEvent)
            async def _on_comment(event: CommentEvent) -> None:
                common = getattr(event, "common", None)
                msg_id = str(getattr(common, "msg_id", "") or "")
                if msg_id:
                    if msg_id in seen_ids:
                        return
                    seen_ids.add(msg_id)
                    if len(seen_ids) > 2000:
                        seen_ids.clear()
                        seen_ids.add(msg_id)

                user = getattr(event, "user", None)
                handle = (
                    getattr(user, "nickname", None)
                    or getattr(user, "unique_id", None)
                    or "user"
                )
                comment = getattr(event, "content", None) or getattr(event, "comment", "") or ""
                if comment.strip():
                    sender.send("tiktok", handle, comment)

            if JoinEvent is not None:
                @client.on(JoinEvent)
                async def _on_join(event) -> None:
                    common = getattr(event, "common", None)
                    msg_id = str(getattr(common, "msg_id", "") or "")
                    if msg_id:
                        if msg_id in seen_ids:
                            return
                        seen_ids.add(msg_id)
                        if len(seen_ids) > 2000:
                            seen_ids.clear()
                            seen_ids.add(msg_id)
                    user = getattr(event, "user", None)
                    handle = (
                        getattr(user, "nickname", None)
                        or getattr(user, "unique_id", None)
                        or "user"
                    )
                    sender.send("tiktok", handle, "joined", kind="join")

            if GiftEvent is not None:
                @client.on(GiftEvent)
                async def _on_gift(event) -> None:
                    if getattr(event, "streaking", False):
                        return
                    user = getattr(event, "user", None)
                    handle = (
                        getattr(user, "nickname", None)
                        or getattr(user, "unique_id", None)
                        or "user"
                    )
                    gift = getattr(event, "gift", None)
                    g_name = (
                        getattr(gift, "name", None)
                        or getattr(getattr(gift, "info", None), "name", None)
                        or "Gift"
                    )
                    count = (
                        getattr(event, "repeat_count", None)
                        or getattr(gift, "count", None)
                        or 1
                    )
                    try:
                        count = max(1, int(count))
                    except Exception:
                        count = 1
                    badge = f"{g_name} ×{count}" if count > 1 else str(g_name)
                    sender.send("tiktok", handle, f"sent {badge}", kind="gift", badge=badge)

            if RoomUserSeqEvent is not None:
                @client.on(RoomUserSeqEvent)
                async def _on_viewers(event) -> None:
                    cnt = (
                        getattr(event, "m_total", None)
                        if getattr(event, "m_total", None) is not None
                        else getattr(event, "viewer_count", None)
                    )
                    if cnt is None:
                        cnt = getattr(event, "total", None)
                    if cnt is not None:
                        try:
                            sender.send("tiktok", kind="viewers", viewers=max(0, int(cnt)))
                        except Exception:
                            pass

            @client.on(DisconnectEvent)
            async def _on_disconnect(_event: DisconnectEvent) -> None:
                nonlocal is_connected
                is_connected = False
                set_status("TT", "TT: Terputus")

            task = asyncio.create_task(client.connect())
            while not stop_event.is_set() and not task.done():
                await asyncio.sleep(0.5)
            if not task.done():
                try:
                    await client.disconnect()
                except Exception:
                    pass
                task.cancel()
            else:
                try:
                    await task
                except Exception as exc:
                    ename = type(exc).__name__
                    if "RateLimit" in ename:
                        # Seamlessly fall back to built-in headless browser capture.
                        ok = await asyncio.to_thread(
                            run_tiktok_browser_capture, username, sender, stop_event
                        )
                        if ok or stop_event.is_set():
                            continue
                        backoff_secs = 20
                    elif "Offline" in ename:
                        backoff_secs = 8
                        set_status("TT", f"TT: Standby ({ename})")
                    else:
                        set_status("TT", f"TT: Standby ({ename})")
        except Exception as exc:
            ename = type(exc).__name__
            if "RateLimit" in ename:
                ok = await asyncio.to_thread(
                    run_tiktok_browser_capture, username, sender, stop_event
                )
                if ok or stop_event.is_set():
                    continue
                backoff_secs = 20
            elif "Offline" in ename:
                backoff_secs = 8
                set_status("TT", f"TT: Standby ({ename})")
            else:
                set_status("TT", f"TT: Standby ({ename})")
        if not stop_event.is_set():
            # Sleep in small chunks so Stop Live exits immediately.
            for _ in range(backoff_secs * 2):
                if stop_event.is_set():
                    break
                await asyncio.sleep(0.5)


def run_tiktok_worker(
    raw_target: str,
    auto_mode: bool,
    sender: TcpChatSender,
    stop_event: threading.Event,
) -> None:
    username = extract_tiktok_username(raw_target) if raw_target else None
    if not username and auto_mode:
        tt_auth = load_auth().get("tiktok") or {}
        username = extract_tiktok_username(tt_auth.get("unique_id") or "")
    if not username:
        set_status("TT", "TT: Login dulu")
        return
    asyncio.run(run_tiktok_async(username, sender, stop_event))


def _find_headless_chromium() -> Optional[str]:
    """Locate an already-installed Chromium/Chrome/Edge binary (zero download needed)."""
    local = os.environ.get("LOCALAPPDATA", "")
    if local:
        pw_dir = Path(local) / "ms-playwright"
        if pw_dir.is_dir():
            # Prefer lightweight headless shell first, then full Chromium
            for pat in (
                "chromium_headless_shell-*/chrome-headless-shell-win64/chrome-headless-shell.exe",
                "chromium-*/chrome-win64/chrome.exe",
                "chromium-*/chrome-win/chrome.exe",
            ):
                matches = sorted(pw_dir.glob(pat), reverse=True)
                if matches:
                    return str(matches[0])
    candidates = [
        Path(os.environ.get("ProgramFiles", "")) / "Google/Chrome/Application/chrome.exe",
        Path(os.environ.get("ProgramFiles(x86)", "")) / "Google/Chrome/Application/chrome.exe",
        Path(local) / "Google/Chrome/Application/chrome.exe",
        Path(os.environ.get("ProgramFiles(x86)", "")) / "Microsoft/Edge/Application/msedge.exe",
        Path(os.environ.get("ProgramFiles", "")) / "Microsoft/Edge/Application/msedge.exe",
        Path(os.environ.get("ProgramFiles", "")) / "BraveSoftware/Brave-Browser/Application/brave.exe",
        Path(local) / "BraveSoftware/Brave-Browser/Application/brave.exe",
    ]
    for p in candidates:
        if p.is_file():
            return str(p)
    return None


def _has_eulerstream_quota() -> bool:
    """Quick free check to avoid hitting 429 when anonymous EulerStream quota is 0."""
    try:
        r = requests.get(
            "https://tiktok.eulerstream.com/webcast/rate_limits",
            timeout=5,
        )
        if r.status_code != 200:
            return True
        data = r.json()
        day_rem = (data.get("day") or {}).get("remaining")
        hour_rem = (data.get("hour") or {}).get("remaining")
        if day_rem is not None and int(day_rem) <= 0:
            return False
        if hour_rem is not None and int(hour_rem) <= 0:
            return False
    except Exception:
        pass
    return True


def run_tiktok_browser_capture(
    username: str,
    sender: TcpChatSender,
    stop_event: threading.Event,
) -> bool:
    """Zero-extension, zero-API-key TikTok LIVE chat capture using headless Chromium.
    Blocks video/image/media downloads so RAM and bandwidth stay minimal."""
    try:
        from playwright.sync_api import sync_playwright
    except ImportError:
        set_status("TT", "TT: Modul playwright belum terpasang")
        return False

    exe = _find_headless_chromium()
    if not exe:
        set_status("TT", "TT: Browser Chromium/Edge/Chrome tidak ditemukan")
        return False

    seen_ids: set[str] = set()
    recent_fingerprints: dict[tuple[str, str], float] = {}
    sent_count = 0
    ws_connected = False
    ws_closed = False
    url = f"https://www.tiktok.com/@{username}/live"
    set_status("TT", f"TT: Menghubungkan ({username})...")

    js_observer = r"""
(() => {
  if (window.__sxCaptureInstalled) return;
  window.__sxCaptureInstalled = true;
  const seen = new Set();
  let ready = false;
  setTimeout(() => { ready = true; }, 1200);

  function extractMessage(node) {
    if (!(node instanceof HTMLElement)) return null;
    const userEl =
      node.querySelector('[data-e2e="message-owner-name"]') ||
      node.querySelector('[data-e2e="chat-message-user-name"]') ||
      node.querySelector('span[class*="SpanNickName"]') ||
      node.querySelector('a[class*="StyledUserLink"]');
    const textEl =
      node.querySelector('[data-e2e="chat-message-content"]') ||
      node.querySelector('[data-e2e="comment-text"]') ||
      node.querySelector('div[class*="DivCommentText"]') ||
      node.querySelector('span[class*="SpanComment"]');

    let username = (userEl?.textContent || "").trim().replace(/^@+/, "");
    let text = (textEl?.textContent || "").trim();
    if (!text && userEl) {
      const clone = node.cloneNode(true);
      const stripSel =
        '[data-e2e="message-owner-name"], [data-e2e="chat-message-user-name"], ' +
        'span[class*="SpanNickName"], a[class*="StyledUserLink"], ' +
        '[data-e2e*="badge"], [class*="Badge"], [class*="Level"], img';
      clone.querySelectorAll(stripSel).forEach((el) => el.remove());
      text = (clone.textContent || "").trim().replace(/^[:\s]+/, "");
    }
    if (!username || !text) return null;
    if (username.length > 60 || text.length > 500) return null;
    return { username, text };
  }

  function scan(root) {
    if (!(root instanceof HTMLElement)) return;
    const list = root.matches?.('[data-e2e="chat-message"]')
      ? [root]
      : Array.from(root.querySelectorAll('[data-e2e="chat-message"]'));
    for (const el of list) {
      const msg = extractMessage(el);
      if (!msg) continue;
      const key = el.getAttribute("data-id") || el.id || `tt:${msg.username}:${msg.text}`;
      if (seen.has(key)) continue;
      seen.add(key);
      if (seen.size > 1500) seen.clear();
      if (ready && typeof window.screenxSendChat === "function") {
        window.screenxSendChat(msg.username, msg.text, key);
      }
    }
  }

  function start() {
    if (!document.body) {
      document.addEventListener("DOMContentLoaded", start, { once: true });
      return;
    }
    scan(document.body);
    new MutationObserver((muts) => {
      for (const m of muts) {
        for (const n of m.addedNodes) {
          if (n instanceof HTMLElement) scan(n);
        }
      }
    }).observe(document.body, { childList: true, subtree: true });
  }
  start();
})();
"""

    def _on_chat(author: str, text: str, msg_id: str, source: str = "dom") -> None:
        nonlocal sent_count
        # When TikTok WebSocket protobuf is connected, skip DOM fallback to avoid
        # badge-prefixed duplicate lines (e.g. "16komentar").
        if source == "dom" and ws_connected and not ws_closed:
            return
        clean_author = (author or "user").strip().lstrip("@") or "user"
        clean_text = (text or "").strip()
        if not clean_text:
            return
        dedup = msg_id or f"{clean_author}:{clean_text}"
        if dedup in seen_ids:
            return
        # Apply 15s content-fingerprint dedup only for DOM fallback (WebSocket already
        # carries unique numeric msg_id values, so repeated user messages pass instantly).
        if source == "dom":
            now = time.monotonic()
            fp = (clean_author.lower(), clean_text)
            prev_ts = recent_fingerprints.get(fp)
            if prev_ts is not None and (now - prev_ts) < 15.0:
                if msg_id:
                    seen_ids.add(dedup)
                return
            recent_fingerprints[fp] = now
            if len(recent_fingerprints) > 1000:
                cutoff = now - 30.0
                for k in [k for k, ts in recent_fingerprints.items() if ts < cutoff]:
                    recent_fingerprints.pop(k, None)
        seen_ids.add(dedup)
        if len(seen_ids) > 2000:
            seen_ids.clear()
            seen_ids.add(dedup)
        sender.send("tiktok", clean_author, clean_text)
        sent_count += 1
        if sent_count == 1:
            log_status(f"TT: Chat masuk pertama diterima ({username})")

    def _decode_proto_result(result) -> None:
        try:
            for msg in getattr(result, "messages", []) or []:
                method = getattr(msg, "method", "") or getattr(msg, "type", "")
                payload = getattr(msg, "payload", b"")
                if not payload:
                    continue
                if method == "WebcastChatMessage":
                    chat = WebcastChatMessage().parse(payload)
                    user = getattr(chat, "user", None)
                    author = (
                        getattr(user, "nickname", None)
                        or getattr(user, "unique_id", None)
                        or "user"
                    )
                    text = getattr(chat, "content", "") or ""
                    common = getattr(chat, "common", None)
                    msg_id = str(getattr(common, "msg_id", "") or "")
                    _on_chat(author, text, msg_id, "ws")
                elif method == "WebcastMemberMessage" and WebcastMemberMessage is not None:
                    mem = WebcastMemberMessage().parse(payload)
                    common = getattr(mem, "common", None)
                    msg_id = str(getattr(common, "msg_id", "") or "")
                    if msg_id and msg_id in seen_ids:
                        continue
                    if msg_id:
                        seen_ids.add(msg_id)
                    user = getattr(mem, "user", None)
                    author = (
                        getattr(user, "nickname", None)
                        or getattr(user, "unique_id", None)
                        or "user"
                    )
                    sender.send("tiktok", author, "joined", kind="join")
                elif method == "WebcastGiftMessage" and WebcastGiftMessage is not None:
                    gm = WebcastGiftMessage().parse(payload)
                    gift_obj = getattr(gm, "gift", None)
                    g_type = getattr(gift_obj, "type", 0)
                    rep_end = getattr(gm, "repeat_end", 1)
                    if g_type == 1 and rep_end == 0:
                        continue
                    common = getattr(gm, "common", None)
                    msg_id = str(getattr(common, "msg_id", "") or "")
                    if msg_id and msg_id in seen_ids:
                        continue
                    if msg_id:
                        seen_ids.add(msg_id)
                    user = getattr(gm, "user", None)
                    author = (
                        getattr(user, "nickname", None)
                        or getattr(user, "unique_id", None)
                        or "user"
                    )
                    g_name = getattr(gift_obj, "name", None) or "Gift"
                    count = getattr(gm, "repeat_count", None) or getattr(gm, "combo_count", None) or 1
                    try:
                        count = max(1, int(count))
                    except Exception:
                        count = 1
                    badge = f"{g_name} ×{count}" if count > 1 else str(g_name)
                    sender.send("tiktok", author, f"sent {badge}", kind="gift", badge=badge)
                elif method == "WebcastRoomUserSeqMessage" and WebcastRoomUserSeqMessage is not None:
                    ru = WebcastRoomUserSeqMessage().parse(payload)
                    total = getattr(ru, "total", None)
                    if total is None:
                        total = getattr(ru, "m_total", None)
                    if total is not None:
                        try:
                            sender.send("tiktok", kind="viewers", viewers=max(0, int(total)))
                        except Exception:
                            pass
        except Exception as exc:
            log_status(f"TT: decode warn ({type(exc).__name__})")

    def _on_ws(ws) -> None:
        nonlocal ws_connected, ws_closed
        ws_url = (ws.url or "").lower()
        if "webcast" not in ws_url:
            return
        ws_connected = True
        ws_closed = False
        log_status("TT: WebSocket webcast aktif")

        def _on_close() -> None:
            nonlocal ws_closed
            ws_closed = True
            log_status("TT: WebSocket webcast terputus, reconnect...")

        ws.on("close", lambda *_args: _on_close())

        def _on_frame(payload) -> None:
            if not isinstance(payload, (bytes, bytearray)) or not payload:
                return
            try:
                pf = WebcastPushFrame().parse(bytes(payload))
                raw = bytes(pf.payload or b"")
                pt = getattr(pf, "payload_type", "")
                # Skip heartbeat / enter-room / ack control frames so protobuf parsing stays clean.
                if pt and pt != "msg":
                    return
                if not raw:
                    return
                hdrs = {h.key: h.value for h in (pf.headers or [])}
                if hdrs.get("compress_type") == "gzip" or raw[:2] == b"\x1f\x8b":
                    try:
                        raw = gzip.decompress(raw)
                    except OSError:
                        pass
                result = ProtoMessageFetchResult().parse(raw)
                _decode_proto_result(result)
            except Exception as exc:
                log_status(f"TT: frame warn ({type(exc).__name__})")

        ws.on("framereceived", _on_frame)

    def _on_response(resp) -> None:
        rurl = (resp.url or "").lower()
        if "/webcast/im/fetch" not in rurl:
            return
        try:
            if resp.status == 200:
                body = resp.body()
                if body:
                    if body[:2] == b"\x1f\x8b":
                        body = gzip.decompress(body)
                    result = ProtoMessageFetchResult().parse(body)
                    _decode_proto_result(result)
        except Exception:
            pass

    try:
        from TikTokLive import proto as tt_proto
        from TikTokLive.proto import (
            ProtoMessageFetchResult,
            WebcastChatMessage,
            WebcastPushFrame,
        )
        WebcastMemberMessage = getattr(tt_proto, "WebcastMemberMessage", None)
        WebcastGiftMessage = getattr(tt_proto, "WebcastGiftMessage", None)
        WebcastRoomUserSeqMessage = getattr(tt_proto, "WebcastRoomUserSeqMessage", None)
    except Exception:
        return False

    try:
        with sync_playwright() as p:
            browser = p.chromium.launch(
                executable_path=exe,
                headless=True,
                args=[
                    "--disable-gpu",
                    "--no-sandbox",
                    "--disable-dev-shm-usage",
                    "--mute-audio",
                    "--disable-extensions",
                    "--disable-background-networking",
                    "--disable-blink-features=AutomationControlled",
                ],
            )
            try:
                context = browser.new_context(
                    user_agent=USER_AGENT,
                    viewport={"width": 1280, "height": 800},
                    locale="id-ID",
                )
                page = context.new_page()

                # Block heavy media/video/image assets so headless browser stays super light.
                def _route_handler(route) -> None:
                    req = route.request
                    rtype = req.resource_type
                    rurl = req.url.lower()
                    if rtype in ("image", "media", "font") or any(
                        ext in rurl for ext in (".flv", ".m3u8", ".ts?", ".mp4", ".webp", ".png", ".jpg", ".jpeg", ".gif")
                    ):
                        route.abort()
                    else:
                        route.continue_()

                page.route("**/*", _route_handler)
                page.on("websocket", _on_ws)
                page.on("response", _on_response)
                page.expose_function("screenxSendChat", _on_chat)
                page.add_init_script(js_observer)
                page.goto(url, wait_until="domcontentloaded", timeout=25000)
                try:
                    page.evaluate(js_observer)
                except Exception:
                    pass
                set_status("TT", f"TT: Terhubung ({username})")

                start_ts = time.monotonic()
                while not stop_event.is_set():
                    if page.is_closed():
                        return False
                    if ws_closed:
                        return False
                    # If TikTok WebSocket still hasn't opened after 25s, retry cleanly.
                    if not ws_connected and (time.monotonic() - start_ts) > 25.0:
                        log_status("TT: WebSocket belum terbuka, mencoba ulang...")
                        return False
                    page.wait_for_timeout(50)
                return True
            finally:
                try:
                    browser.close()
                except Exception:
                    pass
    except Exception as exc:
        set_status("TT", f"TT: Standby ({type(exc).__name__})")
        return False


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--login", choices=["youtube", "tiktok"], default="")
    parser.add_argument("--logout", choices=["youtube", "tiktok"], default="")
    parser.add_argument("--status", action="store_true")
    parser.add_argument("--port", type=int, default=17888)
    parser.add_argument("--youtube", type=str, default="")
    parser.add_argument("--tiktok", type=str, default="")
    parser.add_argument("--auto-youtube", action="store_true")
    parser.add_argument("--auto-tiktok", action="store_true")
    args = parser.parse_args()

    if args.status:
        return print_status()
    if args.login:
        return run_login(args.login)
    if args.logout:
        return run_logout(args.logout)

    claim_singleton_pid()
    sender = TcpChatSender("127.0.0.1", args.port)
    stop_event = threading.Event()
    threads: list[threading.Thread] = []

    if args.youtube.strip() or args.auto_youtube:
        t = threading.Thread(
            target=run_youtube_worker,
            args=(args.youtube, args.auto_youtube, sender, stop_event),
            daemon=True,
        )
        t.start()
        threads.append(t)

    if args.tiktok.strip() or args.auto_tiktok:
        t = threading.Thread(
            target=run_tiktok_worker,
            args=(args.tiktok, args.auto_tiktok, sender, stop_event),
            daemon=True,
        )
        t.start()
        threads.append(t)

    if not threads:
        log_status("Login YouTube atau TikTok dulu di panel Live Chat.")
        release_singleton_pid()
        return 0

    try:
        while any(t.is_alive() for t in threads):
            time.sleep(0.5)
    except KeyboardInterrupt:
        pass
    finally:
        stop_event.set()
        sender.close()
        release_singleton_pid()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
