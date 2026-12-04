#!/usr/bin/env python3
"""Read/write the orchestrator checklist shown above the DSH composer.

The data lives in `.agent/checklist.json` and is read by the DSH `checklist`
UI plugin. Every mutation takes an exclusive lock and rewrites the file
atomically, so several agents finishing work at once cannot clobber each
other.

Usage:
  python3 scripts/checklist.py list
  python3 scripts/checklist.py add "title" [--note TEXT]
  python3 scripts/checklist.py start ID
  python3 scripts/checklist.py done ID [--note TEXT]
  python3 scripts/checklist.py reopen ID
  python3 scripts/checklist.py rm ID
  python3 scripts/checklist.py sync
"""

from __future__ import annotations

import argparse
import fcntl
import json
import os
import sys
from contextlib import contextmanager
from datetime import datetime, timezone

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DATA = os.path.join(ROOT, ".agent", "checklist.json")
LOCK = os.path.join(ROOT, ".agent", "checklist.lock")

STATUS_GLYPH = {"todo": "[ ]", "doing": "[~]", "done": "[x]"}
WIDTH = 72


def now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def empty() -> dict:
    return {"version": 1, "updatedAt": now(), "items": []}


def load() -> dict:
    try:
        with open(DATA, "r", encoding="utf-8") as fh:
            data = json.load(fh)
    except FileNotFoundError:
        return empty()
    except (json.JSONDecodeError, OSError):
        backup = DATA + ".corrupt"
        try:
            os.replace(DATA, backup)
            print(f"warning: unreadable checklist moved to {backup}", file=sys.stderr)
        except OSError:
            pass
        return empty()
    if not isinstance(data, dict) or not isinstance(data.get("items"), list):
        return empty()
    data.setdefault("version", 1)
    data.setdefault("updatedAt", now())
    return data


def save(data: dict) -> None:
    data["updatedAt"] = now()
    os.makedirs(os.path.dirname(DATA), exist_ok=True)
    tmp = f"{DATA}.tmp.{os.getpid()}"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(data, fh, indent=2, ensure_ascii=False)
        fh.write("\n")
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, DATA)


@contextmanager
def locked():
    os.makedirs(os.path.dirname(DATA), exist_ok=True)
    with open(LOCK, "a+", encoding="utf-8") as fh:
        fcntl.flock(fh, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(fh, fcntl.LOCK_UN)


def next_id(items: list[dict]) -> str:
    highest = 0
    for item in items:
        ident = str(item.get("id", ""))
        if ident.startswith("c") and ident[1:].isdigit():
            highest = max(highest, int(ident[1:]))
    return f"c{highest + 1}"


def find(items: list[dict], ident: str) -> dict:
    for item in items:
        if str(item.get("id")) == ident:
            return item
    raise SystemExit(f"no checklist item {ident!r}")


def set_status(item: dict, status: str) -> None:
    item["status"] = status
    item["updated_at"] = now()
    if status == "done":
        item["done_at"] = now()
    elif "done_at" in item:
        item["done_at"] = None


def render(data: dict) -> str:
    items = data["items"]
    if not items:
        return "checklist is empty"
    done = sum(1 for item in items if item.get("status") == "done")
    lines = [f"checklist {done}/{len(items)}"]
    for item in items:
        glyph = STATUS_GLYPH.get(str(item.get("status")), "[?]")
        title = str(item.get("title", "")).strip()
        if item.get("status") == "done":
            title = f"~{title}~"
        lines.append(f"  {glyph} {item.get('id', '?')}  {title}")
        note = item.get("note")
        if note:
            lines.append(f"        {note}")
    return "\n".join(lines)


def cmd_add(args: argparse.Namespace) -> None:
    with locked():
        data = load()
        ident = next_id(data["items"])
        stamp = now()
        data["items"].append(
            {
                "id": ident,
                "title": args.title.strip(),
                "status": "todo",
                "added_at": stamp,
                "updated_at": stamp,
                "done_at": None,
                "note": (args.note or "").strip() or None,
            }
        )
        save(data)
    print(f"added {ident}")


def cmd_status(args: argparse.Namespace, status: str) -> None:
    with locked():
        data = load()
        item = find(data["items"], args.id)
        set_status(item, status)
        if getattr(args, "note", None):
            item["note"] = args.note.strip()
        save(data)
    print(f"{args.id} -> {status}")


def cmd_rm(args: argparse.Namespace) -> None:
    with locked():
        data = load()
        item = find(data["items"], args.id)
        data["items"].remove(item)
        save(data)
    print(f"removed {args.id}")


def cmd_sync(_: argparse.Namespace) -> None:
    with locked():
        data = load()
        if not data["items"]:
            stamp = now()
            data["items"].append(
                {
                    "id": "c1",
                    "title": "Establish the checklist: persist every item I send, show it above the composer, check items off when done",
                    "status": "todo",
                    "added_at": stamp,
                    "updated_at": stamp,
                    "done_at": None,
                    "note": None,
                }
            )
            save(data)
    print("ok")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    sub.add_parser("list").set_defaults(func=lambda a: print(render(load())))
    sub.add_parser("sync").set_defaults(func=cmd_sync)

    add = sub.add_parser("add")
    add.add_argument("title")
    add.add_argument("--note")
    add.set_defaults(func=cmd_add)

    for name, status in (("start", "doing"), ("done", "done"), ("reopen", "todo")):
        node = sub.add_parser(name)
        node.add_argument("id")
        if name == "done":
            node.add_argument("--note")
        node.set_defaults(func=lambda a, s=status: cmd_status(a, s))

    rm = sub.add_parser("rm")
    rm.add_argument("id")
    rm.set_defaults(func=cmd_rm)

    args = parser.parse_args(argv)
    args.func(args)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
