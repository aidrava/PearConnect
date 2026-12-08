"""Entry point for `python3 -m pearconnect`."""

from __future__ import annotations

import sys


def main() -> int:
    args = sys.argv[1:]
    if "--daemon" in args:
        from .daemon import run_daemon
        return run_daemon()
    if "--relay" in args:
        from .relay_server import run_relay_cli
        port = 8765
        for i, a in enumerate(args):
            if a == "--port" and i + 1 < len(args):
                port = int(args[i + 1])
        run_relay_cli(port=port)
        return 0
    if "--cli" in args:
        from .cli import main as cli_main
        return cli_main([a for a in args if a != "--cli"])
    from .app import main as ui_main
    return ui_main(sys.argv)


if __name__ == "__main__":
    sys.exit(main())
