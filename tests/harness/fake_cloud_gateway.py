#!/usr/bin/env python3
"""Minimal fake Cloud Web gateway (CWIP long_poll transport) for local e2e tests.

Implements only what cc-connect's cloud_web platform calls:
  POST /cloud-web/v1/register  -> register_ack (capabilities: text only)
  POST /cloud-web/v1/events    -> long-poll; serves JSON files from <root>/inbox/
  POST /cloud-web/v1/send      -> appends the outbound message to <root>/outbound.jsonl

No third-party deps. Bind 127.0.0.1 only.
"""

import argparse
import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Store:
    def __init__(self, root: str):
        self.root = root
        self.inbox = os.path.join(root, "inbox")
        self.out = os.path.join(root, "outbound.jsonl")
        self.lock = threading.Lock()
        os.makedirs(self.inbox, exist_ok=True)

    def pop_inbox(self):
        with self.lock:
            try:
                names = sorted(n for n in os.listdir(self.inbox) if n.endswith(".json"))
            except FileNotFoundError:
                return None
            if not names:
                return None
            p = os.path.join(self.inbox, names[0])
            try:
                with open(p, "r", encoding="utf-8") as f:
                    data = json.load(f)
            except (OSError, json.JSONDecodeError):
                os.remove(p)
                return None
            os.remove(p)
            return data

    def record(self, kind: str, body):
        with self.lock:
            with open(self.out, "a", encoding="utf-8") as f:
                f.write(json.dumps({"kind": kind, "body": body}, ensure_ascii=False) + "\n")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", required=True)
    ap.add_argument("--port", type=int, required=True)
    args = ap.parse_args()
    store = Store(args.root)

    class H(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def _json(self, code, obj):
            b = json.dumps(obj, ensure_ascii=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)

        def do_POST(self):
            n = int(self.headers.get("Content-Length", "0") or 0)
            raw = self.rfile.read(n) if n else b"{}"
            try:
                body = json.loads(raw or b"{}")
            except json.JSONDecodeError:
                body = {}
            path = self.path.split("?", 1)[0]
            if path == "/cloud-web/v1/register":
                store.record("register", body)
                self._json(
                    200,
                    {
                        "type": "register_ack",
                        "ok": True,
                        "capabilities": ["text"],
                        "server": {"name": "fake-gateway", "version": "1.0.0"},
                    },
                )
                return
            if path == "/cloud-web/v1/events":
                tmo = int(body.get("timeout_ms") or 2000)
                deadline = time.time() + min(max(tmo / 1000.0, 0.3), 3.0)
                while True:
                    ev = store.pop_inbox()
                    if ev is not None:
                        self._json(200, {"events": [ev]})
                        return
                    if time.time() >= deadline:
                        self._json(200, {"events": []})
                        return
                    time.sleep(0.1)
            if path == "/cloud-web/v1/send":
                store.record("send", body)
                self._json(200, {"type": "ack", "ok": True})
                return
            self._json(404, {"error": "not found"})

    srv = ThreadingHTTPServer(("127.0.0.1", args.port), H)
    print(f"fake gateway listening on 127.0.0.1:{args.port} root={args.root}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
