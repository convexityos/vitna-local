"""Binary discovery and SHA-256 verified installation for Vitna Local."""

from __future__ import annotations

import hashlib
import hmac
import io
import os
import platform
import shutil
import stat
import tarfile
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path
from typing import Optional, Tuple, Union

PACKAGE_VERSION = "0.3.0"
DEFAULT_REPO = "convexityos/vitna-local"


class VitnaLocalError(RuntimeError):
    """Base error raised when invoking vitna-local fails."""

    def __init__(
        self,
        message: str,
        *,
        returncode: Optional[int] = None,
        stderr: Optional[str] = None,
        status_code: Optional[int] = None,
        error_code: Optional[str] = None,
    ) -> None:
        super().__init__(message)
        self.returncode = returncode
        self.stderr = stderr
        self.status_code = status_code
        self.error_code = error_code


class BinaryNotFoundError(VitnaLocalError):
    """Raised when no vitna-local native binary can be located."""


class ChecksumError(VitnaLocalError):
    """Raised when SHA-256 verification of a downloaded archive fails."""


def resolve_target(
    system: Optional[str] = None,
    machine: Optional[str] = None,
) -> Tuple[str, str, str]:
    """Return `(rust_target_triple, archive_ext, binary_name)` matching release artifacts."""
    sys_name = (system or platform.system()).lower()
    arch_raw = (machine or platform.machine()).lower()

    if arch_raw in ("x86_64", "amd64"):
        arch = "x86_64"
    elif arch_raw in ("aarch64", "arm64"):
        arch = "aarch64"
    else:
        arch = arch_raw

    if sys_name == "linux" and arch == "x86_64":
        return ("x86_64-unknown-linux-gnu", "tar.gz", "vitna-local")
    if sys_name == "linux" and arch == "aarch64":
        return ("aarch64-unknown-linux-gnu", "tar.gz", "vitna-local")
    if sys_name == "darwin" and arch == "aarch64":
        return ("aarch64-apple-darwin", "tar.gz", "vitna-local")
    if sys_name == "darwin" and arch == "x86_64":
        return ("x86_64-apple-darwin", "tar.gz", "vitna-local")
    if sys_name in ("windows", "win32") and arch == "x86_64":
        return ("x86_64-pc-windows-msvc", "zip", "vitna-local.exe")

    repo = os.environ.get("VITNA_LOCAL_REPO") or DEFAULT_REPO
    raise VitnaLocalError(
        f"Unsupported platform {sys_name}/{arch_raw}. Build from source at https://github.com/{repo}"
    )


def default_cache_dir(version: Optional[str] = None) -> Path:
    """Return the default per-user cache directory for downloaded binaries."""
    target, _, _ = resolve_target()
    tag = _normalize_version_tag(version) or f"v{PACKAGE_VERSION}"
    if os.name == "nt":
        local_app_data = os.environ.get("LOCALAPPDATA")
        if local_app_data:
            return Path(local_app_data) / "vitna-local" / "cache" / tag / target
    cache_root = os.environ.get("XDG_CACHE_HOME") or str(Path.home() / ".cache")
    return Path(cache_root) / "vitna-local" / tag / target


def _normalize_version_tag(version: Optional[str]) -> Optional[str]:
    if not version:
        return None
    cleaned = version.strip()
    if not cleaned:
        return None
    if cleaned.lower() == "latest":
        return "latest"
    return cleaned if cleaned.startswith("v") else f"v{cleaned}"


def _binary_name_for_host() -> str:
    return "vitna-local.exe" if os.name == "nt" else "vitna-local"


def find_binary(explicit: Optional[Union[str, Path]] = None) -> Optional[Path]:
    """Locate the native `vitna-local` binary.

    Search order:
    1. Explicit `explicit` path argument (raises BinaryNotFoundError if missing).
    2. `VITNA_LOCAL_BIN` environment variable (raises BinaryNotFoundError if missing).
    3. Bundled binary inside `vitna_local/bin/`.
    4. Cached downloaded binary or standard installer location.
    5. `PATH` lookup via `shutil.which`.
    """
    if explicit is not None:
        p = Path(explicit)
        if not p.is_file():
            raise BinaryNotFoundError(f"Explicit vitna-local binary not found: {p}")
        return p

    env_bin = os.environ.get("VITNA_LOCAL_BIN")
    if env_bin:
        p = Path(env_bin)
        if not p.is_file():
            raise BinaryNotFoundError(
                f"VITNA_LOCAL_BIN points to a missing file: {p}"
            )
        return p

    bin_name = _binary_name_for_host()

    bundled = Path(__file__).resolve().parent / "bin" / bin_name
    if bundled.is_file():
        return bundled

    try:
        cached = default_cache_dir(os.environ.get("VITNA_LOCAL_VERSION")) / bin_name
        if cached.is_file():
            return cached
    except VitnaLocalError:
        pass

    # Also check standard install.sh / install.ps1 destinations.
    if os.name == "nt":
        local_app_data = os.environ.get("LOCALAPPDATA")
        if local_app_data:
            ps_bin = Path(local_app_data) / "vitna-local" / "bin" / "vitna-local.exe"
            if ps_bin.is_file():
                return ps_bin
    else:
        sh_bin = Path.home() / ".local" / "bin" / "vitna-local"
        if sh_bin.is_file():
            return sh_bin

    on_path = shutil.which(bin_name) or shutil.which("vitna-local")
    if on_path:
        return Path(on_path)

    return None


def parse_sha256sums(sums_text: str, archive_name: str) -> str:
    """Extract the expected lowercase SHA-256 hex digest for `archive_name`."""
    suffix = f"  {archive_name}"
    for line in sums_text.splitlines():
        if line.endswith(suffix):
            digest = line.strip().split()[0].lower()
            if len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest):
                raise ChecksumError(
                    f"Malformed SHA-256 entry for {archive_name} in SHA256SUMS.txt"
                )
            return digest
    raise ChecksumError(
        f"Checksum entry for {archive_name} not found in SHA256SUMS.txt"
    )


def verify_sha256(data: bytes, expected_hex: str, label: str = "archive") -> str:
    """Verify SHA-256 of `data` in constant time; raises ChecksumError on mismatch."""
    expected = expected_hex.strip().lower()
    actual = hashlib.sha256(data).hexdigest().lower()
    if not hmac.compare_digest(actual, expected):
        raise ChecksumError(
            f"SHA-256 mismatch for {label}: expected {expected}, got {actual}"
        )
    return actual


def _validate_download_url(url: str, *, allow_loopback_http: bool = False) -> None:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme == "https":
        return
    if (
        allow_loopback_http
        and parsed.scheme == "http"
        and parsed.hostname in ("127.0.0.1", "localhost", "::1")
    ):
        return
    raise VitnaLocalError(
        f"Refusing insecure binary download URL '{url}': HTTPS is required"
    )


def _fetch_bytes(url: str, *, timeout: float, allow_loopback_http: bool) -> bytes:
    _validate_download_url(url, allow_loopback_http=allow_loopback_http)
    req = urllib.request.Request(
        url,
        headers={"User-Agent": f"vitna-local-python/{PACKAGE_VERSION}"},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            status = getattr(resp, "status", 200)
            if status != 200:
                raise VitnaLocalError(
                    f"HTTP {status} downloading {url}",
                    status_code=status,
                )
            return resp.read()
    except urllib.error.HTTPError as exc:
        raise VitnaLocalError(
            f"HTTP {exc.code} downloading {url}",
            status_code=exc.code,
        ) from exc
    except urllib.error.URLError as exc:
        raise VitnaLocalError(f"Failed downloading {url}: {exc.reason}") from exc


def _extract_single_binary(archive_bytes: bytes, ext: str, bin_name: str) -> bytes:
    """Safely extract only the exact target executable member from a release archive."""
    if ext == "tar.gz":
        with tarfile.open(fileobj=io.BytesIO(archive_bytes), mode="r:gz") as tf:
            for member in tf.getmembers():
                normalized = member.name.lstrip("./")
                if normalized == bin_name and member.isfile():
                    fh = tf.extractfile(member)
                    if fh is None:
                        break
                    return fh.read()
        raise VitnaLocalError(f"Binary '{bin_name}' not found inside tar.gz archive")
    if ext == "zip":
        with zipfile.ZipFile(io.BytesIO(archive_bytes), mode="r") as zf:
            for info in zf.infolist():
                normalized = info.filename.replace("\\", "/").lstrip("./")
                if normalized == bin_name and not info.is_dir():
                    return zf.read(info)
        raise VitnaLocalError(f"Binary '{bin_name}' not found inside zip archive")
    raise VitnaLocalError(f"Unsupported archive format: {ext}")


def install_binary(
    *,
    version: Optional[str] = None,
    dest_dir: Optional[Union[str, Path]] = None,
    repo: Optional[str] = None,
    base_url: Optional[str] = None,
    timeout: float = 60.0,
) -> Path:
    """Download, SHA-256 verify, and install the matching prebuilt `vitna-local` binary.

    Matches the release artifact layout and `SHA256SUMS.txt` verification used by
    `install.sh`, `install.ps1`, and `npm/bin/vitna-local.mjs`.
    """
    target, ext, bin_name = resolve_target()
    archive_name = f"vitna-local-{target}.{ext}"
    resolved_repo = repo or os.environ.get("VITNA_LOCAL_REPO") or DEFAULT_REPO
    tag = _normalize_version_tag(version or os.environ.get("VITNA_LOCAL_VERSION"))

    allow_loopback = base_url is not None
    if base_url is not None:
        release_base = base_url.rstrip("/")
    elif tag and tag != "latest":
        release_base = f"https://github.com/{resolved_repo}/releases/download/{tag}"
    else:
        release_base = (
            f"https://github.com/{resolved_repo}/releases/download/v{PACKAGE_VERSION}"
            if tag is None
            else f"https://github.com/{resolved_repo}/releases/latest/download"
        )

    archive_bytes = _fetch_bytes(
        f"{release_base}/{archive_name}",
        timeout=timeout,
        allow_loopback_http=allow_loopback,
    )
    sums_bytes = _fetch_bytes(
        f"{release_base}/SHA256SUMS.txt",
        timeout=timeout,
        allow_loopback_http=allow_loopback,
    )
    expected_hash = parse_sha256sums(sums_bytes.decode("utf-8"), archive_name)
    verify_sha256(archive_bytes, expected_hash, label=archive_name)

    bin_bytes = _extract_single_binary(archive_bytes, ext, bin_name)

    target_dir = Path(dest_dir) if dest_dir is not None else default_cache_dir(tag)
    target_dir.mkdir(parents=True, exist_ok=True)
    dest_path = target_dir / bin_name

    fd, tmp_name = tempfile.mkstemp(prefix=".vitna-local-", dir=str(target_dir))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as out:
            out.write(bin_bytes)
        if os.name != "nt":
            os.chmod(
                tmp_path,
                stat.S_IRUSR
                | stat.S_IWUSR
                | stat.S_IXUSR
                | stat.S_IRGRP
                | stat.S_IXGRP
                | stat.S_IROTH
                | stat.S_IXOTH,
            )
        os.replace(tmp_path, dest_path)
    finally:
        if tmp_path.exists():
            try:
                tmp_path.unlink()
            except OSError:
                pass

    return dest_path


def ensure_binary(
    explicit: Optional[Union[str, Path]] = None,
    *,
    auto_install: bool = False,
) -> Path:
    """Return a ready-to-execute `vitna-local` binary path or raise BinaryNotFoundError."""
    found = find_binary(explicit)
    if found is not None:
        return found
    if auto_install:
        return install_binary()
    raise BinaryNotFoundError(
        "Could not locate the native `vitna-local` binary. "
        "Set VITNA_LOCAL_BIN, add `vitna-local` to PATH, or run "
        "`python -m vitna_local install-binary`."
    )
