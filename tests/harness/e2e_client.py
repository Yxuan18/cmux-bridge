#!/usr/bin/env python3
"""Test-side helper for the fake cloud_web gateway. Push inbound messages and read replies."""

import json
import os
import time
import uuid


def push(root: str, content: str, user: str = "u1", chat: str = "c1", msg_id: str | None = None) -> str:
    inbox = os.path.join(root, "inbox")
    os.makedirs(inbox, exist_ok=True)
    mid = msg_id or f"m-{uuid.uuid4().hex[:10]}"
    obj = {
        "type": "message",
        "msg_id": mid,
        "chat_id": chat,
        "user_id": user,
        "user_name": "tester",
        "content": content,
        "reply_ctx": "rc-" + chat,
        "chat_type": "direct",
    }
    name = f"{time.time_ns():020d}-{mid}.json"
    tmp = os.path.join(inbox, name + ".tmp")
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(obj, f, ensure_ascii=False)
    os.replace(tmp, os.path.join(inbox, name))
    return mid


def read_outbound(root: str) -> list[dict]:
    p = os.path.join(root, "outbound.jsonl")
    try:
        with open(p, "r", encoding="utf-8") as f:
            lines = f.read().splitlines()
    except OSError:
        return []
    out = []
    for ln in lines:
        try:
            out.append(json.loads(ln))
        except json.JSONDecodeError:
            pass
    return out


def sends(root: str) -> list[dict]:
    return [r["body"] for r in read_outbound(root) if r.get("kind") == "send"]


def wait_new_sends(root: str, seen: int, timeout: float = 60.0) -> list[dict]:
    """Wait until more than `seen` send records exist; return the new ones."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        s = sends(root)
        if len(s) > seen:
            return s[seen:]
        time.sleep(0.2)
    return []
