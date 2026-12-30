"""Contoh bridge ringan untuk mengirim komentar YouTube / TikTok ke panel Live Chat ScreenX.

Jalankan ScreenX -> Pengaturan -> LIVE STREAM (MULTI RTMP) -> klik 'Start Chat'.
Lalu jalankan script ini:
    python scripts/chat-bridge-example.py
"""
import json
import socket

HOST = "127.0.0.1"
PORT = 17888

SAMPLE = [
    {"platform": "youtube", "username": "budi_yt", "text": "halo bang"},
    {"platform": "tiktok", "username": "sari_tt", "text": "mantap livestream nya!"},
    {"platform": "youtube", "username": "andi", "text": "suaranya jernih"},
]

with socket.create_connection((HOST, PORT), timeout=3) as sock:
    for msg in SAMPLE:
        sock.sendall((json.dumps(msg) + "\n").encode("utf-8"))

print(f"Terkirim {len(SAMPLE)} pesan contoh ke {HOST}:{PORT}")
