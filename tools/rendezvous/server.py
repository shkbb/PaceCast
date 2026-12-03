#!/usr/bin/env python3
"""PaceCast rendezvous: обмін публічними UDP-адресами між стрімером і глядачем.

Відео через цей сервіс НЕ проходить. Він зберігає лише пари "кімната -> адреса" на 5 хвилин.
Запуск: python3 server.py [порт=8093]
"""
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

TTL = 300
MAX_ROOMS = 5000
PREFIXES = ("/pacecast",)
ROOM = re.compile(r"^[A-Za-z0-9_-]{8,48}$")
ADDR = re.compile(r"^(\d{1,3}\.){3}\d{1,3}:\d{1,5}$")
lock = threading.Lock()
rooms = {}  # room -> {role: (addr, expires)}


def valid_addr(value):
    if not ADDR.match(value):
        return False
    ip, port = value.rsplit(":", 1)
    return all(int(p) < 256 for p in ip.split(".")) and 0 < int(port) < 65536


def sweep(now):
    for name in [n for n, roles in rooms.items() if all(e < now for _, e in roles.values())]:
        del rooms[name]


class Handler(BaseHTTPRequestHandler):
    server_version = "PaceCastRendezvous/1"

    def reply(self, status, text=""):
        body = text.encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        url = urlparse(self.path)
        path = url.path
        for prefix in PREFIXES:
            if path.startswith(prefix + "/") or path == prefix:
                path = path[len(prefix):] or "/"
        query = parse_qs(url.query)
        one = lambda key: (query.get(key) or [""])[0]
        if path in ("/", "/health", "/v1/health"):
            return self.reply(200, "OK")
        room, role = one("room"), one("role")
        if path not in ("/v1/put", "/v1/get") or not ROOM.match(room) or role not in ("s", "v"):
            return self.reply(400, "bad request")
        now = time.time()
        with lock:
            sweep(now)
            if path == "/v1/put":
                addr = one("addr")
                if not valid_addr(addr):
                    return self.reply(400, "bad addr")
                if room not in rooms and len(rooms) >= MAX_ROOMS:
                    return self.reply(503, "busy")
                rooms.setdefault(room, {})[role] = (addr, now + TTL)
                return self.reply(200, "OK")
            other = "v" if role == "s" else "s"
            entry = rooms.get(room, {}).get(other)
            if not entry or entry[1] < now:
                return self.reply(404, "")
            return self.reply(200, entry[0])

    def log_message(self, fmt, *args):
        pass  # не пишемо кімнати в журнал


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8093
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()