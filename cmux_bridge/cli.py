"""Manual debugging CLI (read-only): `cmux-bridge list`, `cmux-bridge version`."""

from __future__ import annotations

import sys

from . import __version__, discovery


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if not args or args[0] in ("-h", "--help", "help"):
        print("usage: cmux-bridge list | cmux-bridge version")
        print("  list     show live Claude Code sessions in cmux (same data the ACP session/list returns)")
        print("  version  print version")
        return 0
    if args[0] == "version":
        print(__version__)
        return 0
    if args[0] == "list":
        try:
            live = discovery.list_live_sessions()
        except discovery.CmuxError as e:
            print(f"error: {e}", file=sys.stderr)
            return 1
        if not live:
            print("(no live Claude Code sessions in cmux)")
            return 0
        for i, s in enumerate(live, 1):
            print(
                f"{i:02d}. {s.name} · {s.state} | session={s.session_id[:8]} surface={s.surface_id[:8]} "
                f"pid={s.pid} cwd={s.cwd}"
            )
        return 0
    print(f"unknown command: {args[0]}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
