"""Python wrapper for the single-binary Apache-2.0 Rust `vitna-local` engine."""

from ._binary import (
    PACKAGE_VERSION as __version__,
    BinaryNotFoundError,
    ChecksumError,
    VitnaLocalError,
    ensure_binary,
    find_binary,
    install_binary,
    parse_sha256sums,
    resolve_target,
    verify_sha256,
)
from .client import crawl, diff, extract, map_site, scrape
from .server import VitnaLocalServer

__all__ = [
    "__version__",
    "BinaryNotFoundError",
    "ChecksumError",
    "VitnaLocalError",
    "VitnaLocalServer",
    "crawl",
    "diff",
    "ensure_binary",
    "extract",
    "find_binary",
    "install_binary",
    "map_site",
    "parse_sha256sums",
    "resolve_target",
    "scrape",
    "verify_sha256",
]
