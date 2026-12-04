"""CLI entrypoint for `vitna-local-py` and `python -m vitna_local`."""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from typing import Optional, Sequence

from ._binary import VitnaLocalError, ensure_binary, install_binary


def _run_install_subcommand(args: Sequence[str]) -> int:
    parser = argparse.ArgumentParser(
        prog="vitna-local-py install-binary",
        description="Download and SHA-256 verify the matching prebuilt vitna-local native binary.",
    )
    parser.add_argument("--version", default=None, help="Release tag (e.g. v0.3.0 or latest)")
    parser.add_argument("--dir", dest="dest_dir", default=None, help="Destination directory")
    parser.add_argument("--repo", default=None, help="GitHub repo slug")
    parser.add_argument("--base-url", default=None, help="Override release base URL")
    ns = parser.parse_args(list(args))

    path = install_binary(
        version=ns.version,
        dest_dir=ns.dest_dir,
        repo=ns.repo,
        base_url=ns.base_url,
    )
    print(path)
    return 0


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)

    try:
        if args and args[0] == "install-binary":
            return _run_install_subcommand(args[1:])

        auto_install = os.environ.get("VITNA_LOCAL_AUTO_INSTALL", "").lower() in (
            "1",
            "true",
            "yes",
        )
        bin_path = ensure_binary(auto_install=auto_install)
        completed = subprocess.run([str(bin_path), *args], check=False)
        return int(completed.returncode)
    except VitnaLocalError as exc:
        print(f"vitna-local-py error: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
