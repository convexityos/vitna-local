"""End-to-end tests for the `vitna_local` Python wrapper against the native binary."""

from __future__ import annotations

import hashlib
import http.server
import io
import os
import stat
import subprocess
import sys
import tarfile
import threading
import zipfile
from pathlib import Path
from typing import Dict, Iterator, Tuple

import pytest

import vitna_local
from vitna_local import (
    BinaryNotFoundError,
    ChecksumError,
    VitnaLocalError,
    VitnaLocalServer,
    crawl,
    diff,
    extract,
    find_binary,
    install_binary,
    map_site,
    parse_sha256sums,
    resolve_target,
    scrape,
    verify_sha256,
)

REPO_ROOT = Path(__file__).resolve().parent.parent.parent


def _locate_compiled_binary() -> Path:
    env_bin = os.environ.get("VITNA_LOCAL_BIN")
    if env_bin and Path(env_bin).is_file():
        return Path(env_bin)
    exe = "vitna-local.exe" if os.name == "nt" else "vitna-local"
    for profile in ("release", "debug"):
        candidate = REPO_ROOT / "target" / profile / exe
        if candidate.is_file():
            return candidate
    pytest.fail(
        "Compiled vitna-local binary not found under target/release or target/debug. "
        "Run `cargo build` or `cargo build --release` first."
    )


@pytest.fixture(scope="session")
def native_bin() -> Path:
    return _locate_compiled_binary()


def _minimal_blank_pdf() -> bytes:
    """Build a valid minimal 1-page PDF with no embedded text (pagesNeedingOcr == 1)."""
    objs = [
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>\nendobj\n",
        b"4 0 obj\n<< /Length 0 >>\nstream\n\nendstream\nendobj\n",
    ]
    out = bytearray(b"%PDF-1.4\n")
    offsets = [0]
    for obj in objs:
        offsets.append(len(out))
        out.extend(obj)
    xref_pos = len(out)
    out.extend(f"xref\n0 {len(offsets)}\n".encode("ascii"))
    out.extend(b"0000000000 65535 f \n")
    for off in offsets[1:]:
        out.extend(f"{off:010d} 00000 n \n".encode("ascii"))
    out.extend(
        f"trailer\n<< /Size {len(offsets)} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode(
            "ascii"
        )
    )
    return bytes(out)


@pytest.fixture(scope="module")
def fixture_site() -> Iterator[str]:
    """Local loopback HTTP site serving HTML pages, tables, PDF, robots.txt, and sitemap.xml."""
    routes: Dict[str, Tuple[str, bytes]] = {
        "/scanned.pdf": ("application/pdf", _minimal_blank_pdf()),
        "/": (
            "text/html; charset=utf-8",
            (
                "<!doctype html><html><head><title>Acme Home</title>"
                '<meta property="og:description" content="Acme local docs">'
                "</head><body>"
                '<nav><a href="/nav-ignored">Nav</a></nav>'
                "<main>"
                "<h1>Acme Home</h1>"
                "<p>Contact ops@acme.example for support. Marker\u200Bhidden.</p>"
                '<table><tr><th>Tier</th><th>Price</th></tr>'
                "<tr><td>Local</td><td>$0</td></tr></table>"
                '<a href="/docs/start">Start</a>'
                '<a href="/secret/admin">Secret</a>'
                "</main></body></html>"
            ).encode("utf-8"),
        ),
        "/docs/start": (
            "text/html; charset=utf-8",
            (
                "<!doctype html><html><head><title>Docs Start</title></head><body>"
                "<main><h1>Docs Start</h1><p>Welcome to the local guide.</p>"
                '<a href="/docs/api">API</a></main></body></html>'
            ).encode("utf-8"),
        ),
        "/docs/api": (
            "text/html; charset=utf-8",
            (
                "<!doctype html><html><head><title>API Reference</title></head><body>"
                "<main><h1>API Reference</h1><p>Local HTTP v1 endpoints.</p></main>"
                "</body></html>"
            ).encode("utf-8"),
        ),
        "/secret/admin": (
            "text/html; charset=utf-8",
            b"<!doctype html><html><body><main><h1>Secret</h1></main></body></html>",
        ),
        "/robots.txt": (
            "text/plain",
            b"User-agent: VitnaLocal\nDisallow: /secret\nSitemap: /sitemap.xml\n",
        ),
    }

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            if path == "/sitemap.xml":
                host, port = self.server.server_address
                payload = (
                    '<?xml version="1.0" encoding="UTF-8"?>'
                    f"<urlset><url><loc>http://{host}:{port}/docs/api</loc></url></urlset>"
                ).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/xml")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
            if path in routes:
                ctype, payload = routes[path]
                self.send_response(200)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
            else:
                self.send_response(404)
                self.end_headers()

        def log_message(self, format: str, *args: object) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    host, port = server.server_address
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://{host}:{port}"
    finally:
        server.shutdown()
        server.server_close()


def test_resolve_target_and_checksum_helpers() -> None:
    assert resolve_target("Linux", "x86_64") == (
        "x86_64-unknown-linux-gnu",
        "tar.gz",
        "vitna-local",
    )
    assert resolve_target("Linux", "aarch64") == (
        "aarch64-unknown-linux-gnu",
        "tar.gz",
        "vitna-local",
    )
    assert resolve_target("Darwin", "arm64") == (
        "aarch64-apple-darwin",
        "tar.gz",
        "vitna-local",
    )
    assert resolve_target("Darwin", "x86_64") == (
        "x86_64-apple-darwin",
        "tar.gz",
        "vitna-local",
    )
    assert resolve_target("Windows", "AMD64") == (
        "x86_64-pc-windows-msvc",
        "zip",
        "vitna-local.exe",
    )
    with pytest.raises(VitnaLocalError):
        resolve_target("Plan9", "mips")

    payload = b"hello vitna-local binary"
    digest = hashlib.sha256(payload).hexdigest()
    sums = f"{digest}  vitna-local-x86_64-pc-windows-msvc.zip\n"
    assert parse_sha256sums(sums, "vitna-local-x86_64-pc-windows-msvc.zip") == digest
    assert verify_sha256(payload, digest) == digest

    with pytest.raises(ChecksumError):
        parse_sha256sums(sums, "missing.tar.gz")
    with pytest.raises(ChecksumError):
        verify_sha256(b"tampered", digest)


def test_find_binary_discovery_and_fail_closed(
    native_bin: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    missing = tmp_path / "does-not-exist"
    with pytest.raises(BinaryNotFoundError):
        find_binary(explicit=missing)

    monkeypatch.setenv("VITNA_LOCAL_BIN", str(native_bin))
    assert find_binary() == native_bin

    monkeypatch.setenv("VITNA_LOCAL_BIN", str(missing))
    with pytest.raises(BinaryNotFoundError):
        find_binary()


def test_install_binary_sha256_verified_and_tamper_rejected(tmp_path: Path) -> None:
    target, ext, bin_name = resolve_target()
    archive_name = f"vitna-local-{target}.{ext}"
    fake_binary_bytes = b"#!/bin/sh\necho vitna-local-test\n"

    buf = io.BytesIO()
    if ext == "zip":
        with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            zf.writestr(bin_name, fake_binary_bytes)
            zf.writestr("LICENSE", b"Apache-2.0")
    else:
        with tarfile.open(fileobj=buf, mode="w:gz") as tf:
            info = tarfile.TarInfo(name=bin_name)
            info.size = len(fake_binary_bytes)
            tf.addfile(info, io.BytesIO(fake_binary_bytes))
    archive_bytes = buf.getvalue()
    valid_sha = hashlib.sha256(archive_bytes).hexdigest()

    state = {"sums": f"{valid_sha}  {archive_name}\n".encode("utf-8")}

    class ReleaseHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            if self.path == f"/{archive_name}":
                self.send_response(200)
                self.send_header("Content-Length", str(len(archive_bytes)))
                self.end_headers()
                self.wfile.write(archive_bytes)
            elif self.path == "/SHA256SUMS.txt":
                data = state["sums"]
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
            else:
                self.send_response(404)
                self.end_headers()

        def log_message(self, format: str, *args: object) -> None:
            return

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), ReleaseHandler)
    host, port = srv.server_address
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    try:
        dest = tmp_path / "installed"
        installed = install_binary(
            dest_dir=dest,
            base_url=f"http://{host}:{port}",
        )
        assert installed == dest / bin_name
        assert installed.read_bytes() == fake_binary_bytes

        # Tampered checksum must fail closed before writing destination.
        state["sums"] = f"{'0' * 64}  {archive_name}\n".encode("utf-8")
        bad_dest = tmp_path / "tampered"
        with pytest.raises(ChecksumError):
            install_binary(
                dest_dir=bad_dest,
                base_url=f"http://{host}:{port}",
            )
        assert not (bad_dest / bin_name).exists()
    finally:
        srv.shutdown()
        srv.server_close()


def test_scrape_crawl_map_extract_diff_cli_api(
    native_bin: Path, fixture_site: str
) -> None:
    doc = scrape(
        f"{fixture_site}/",
        browser="never",
        injection="strip",
        redact=True,
        binary=native_bin,
    )
    assert isinstance(doc, dict)
    assert doc["title"] == "Acme Home"
    assert "[redacted:email]" in doc["markdown"]
    assert "ops@acme.example" not in doc["markdown"]
    assert "\u200B" not in doc["markdown"]
    assert doc["contentSha256"].startswith("sha256:")

    md = scrape(
        f"{fixture_site}/docs/start",
        browser="never",
        markdown_only=True,
        binary=native_bin,
    )
    assert isinstance(md, str)
    assert "# Docs Start" in md

    crawled = crawl(
        f"{fixture_site}/",
        limit=10,
        concurrency=4,
        entire_domain=True,
        browser="never",
        binary=native_bin,
    )
    assert crawled["counts"]["completed"] == 3
    assert len(crawled["pages"]) == 3
    assert any(u.endswith("/secret/admin") for u in crawled["robotsBlocked"])

    mapped = map_site(
        f"{fixture_site}/",
        search="docs",
        browser="never",
        binary=native_bin,
    )
    assert any(u.endswith("/docs/start") for u in mapped)
    assert any(u.endswith("/docs/api") for u in mapped)

    extracted = extract(
        f"{fixture_site}/",
        selectors={"heading": "h1", "startLink": "main a::attr(href)"},
        tables=True,
        browser="never",
        binary=native_bin,
    )
    assert extracted["mode"] == "deterministic"
    assert extracted["data"]["heading"] == "Acme Home"
    assert extracted["data"]["startLink"] == "/docs/start"
    assert len(extracted["tables"]) == 1
    assert extracted["tables"][0]["headers"] == ["Tier", "Price"]

    diff_rep = diff(
        f"{fixture_site}/docs/start",
        f"{fixture_site}/docs/api",
        browser="never",
        binary=native_bin,
    )
    assert isinstance(diff_rep, dict)
    assert diff_rep["changed"] is True
    assert diff_rep["stats"]["changedSections"] >= 1

    unified = diff(
        f"{fixture_site}/docs/start",
        f"{fixture_site}/docs/api",
        unified=True,
        browser="never",
        binary=native_bin,
    )
    assert isinstance(unified, str)
    assert "--- " in unified and "+++ " in unified


def test_server_context_manager_and_sqlite_db_persistence_across_restart(
    native_bin: Path, fixture_site: str, tmp_path: Path
) -> None:
    db_file = tmp_path / "jobs.sqlite3"
    token = "test-local-secret-token"

    with VitnaLocalServer(
        db=db_file,
        token=token,
        allow_private=True,
        browser="never",
        binary=native_bin,
    ) as srv1:
        assert srv1.pid is not None
        health = srv1.healthz()
        assert health["ok"] is True

        st = srv1.status()
        assert st["storage"] == "sqlite"
        assert st["capabilities"]["durableJobs"] is True

        read_doc = srv1.read(f"{fixture_site}/docs/start")
        assert "# Docs Start" in read_doc["markdown"]

        started = srv1.start_crawl(
            f"{fixture_site}/",
            crawlEntireDomain=True,
            maxConcurrency=4,
        )
        job_id = started["id"]
        done = srv1.wait_for_job(job_id)
        assert done["status"] == "completed"
        assert done["counts"]["completed"] == 3
        created_at = done["createdAt"]
        updated_at = done["updatedAt"]

    assert db_file.is_file()

    # Restart a completely new vitna-local serve process against the same SQLite DB.
    with VitnaLocalServer(
        db=db_file,
        token=token,
        allow_private=True,
        browser="never",
        binary=native_bin,
    ) as srv2:
        restored = srv2.get_job(job_id)
        assert restored["id"] == job_id
        assert restored["status"] == "completed"
        assert restored["createdAt"] == created_at
        assert restored["updatedAt"] == updated_at
        assert restored["counts"]["completed"] == 3
        assert len(restored["pages"]) == 3

        paged = srv2.get_job(job_id, offset=1, limit=1, include_content=False)
        assert len(paged["pages"]) == 1
        assert "markdown" not in paged["pages"][0]
        assert paged["pagination"]["nextOffset"] == 2

        with pytest.raises(VitnaLocalError) as exc_info:
            srv2.get_job("nonexistent-job-id")
        assert exc_info.value.status_code == 404
        assert exc_info.value.error_code == "crawl_not_found"


def test_python_module_cli_entrypoint(native_bin: Path) -> None:
    env = os.environ.copy()
    env["VITNA_LOCAL_BIN"] = str(native_bin)
    env["PYTHONPATH"] = str(REPO_ROOT / "python")
    proc = subprocess.run(
        [sys.executable, "-m", "vitna_local", "--version"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        env=env,
        check=False,
    )
    assert proc.returncode == 0
    assert f"vitna-local {vitna_local.__version__}" in proc.stdout


def test_python_ocr_cmd_bridge_and_fail_closed(
    native_bin: Path, fixture_site: str, tmp_path: Path
) -> None:
    if os.name == "nt":
        ocr_helper = tmp_path / "mock-ocr.cmd"
        ocr_helper.write_text(
            '@echo off\r\necho {"engine":"py-cmd-ocr","pages":[{"page":1,"text":"Scanned OCR via Python wrapper"}]}\r\n',
            encoding="ascii",
        )
    else:
        ocr_helper = tmp_path / "mock-ocr.sh"
        ocr_helper.write_text(
            '#!/bin/sh\nprintf \'%s\\n\' \'{"engine":"py-cmd-ocr","pages":[{"page":1,"text":"Scanned OCR via Python wrapper"}]}\'\n',
            encoding="utf-8",
        )
        ocr_helper.chmod(ocr_helper.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    doc = scrape(
        f"{fixture_site}/scanned.pdf",
        browser="never",
        ocr_cmd=ocr_helper.resolve(),
        ocr_timeout_ms=10_000,
        ocr_max_pages=5,
        binary=native_bin,
    )
    assert isinstance(doc, dict)
    assert doc["ocr"] == {"used": True, "engine": "py-cmd-ocr", "pages": 1}
    assert doc["metadata"]["pagesNeedingOcr"] == 0
    assert "Scanned OCR via Python wrapper" in doc["markdown"]

    # Relative --ocr-cmd must fail closed on server startup.
    with pytest.raises(VitnaLocalError) as exc_info:
        with VitnaLocalServer(
            allow_private=True,
            browser="never",
            ocr_cmd="relative/ocr-bin",
            binary=native_bin,
        ):
            pass
    assert "absolute path" in str(exc_info.value)

