"""Managed `vitna-local serve` subprocess context manager and HTTP client."""

from __future__ import annotations

import json
import os
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import IO, Any, Dict, List, Mapping, Optional, Sequence, Union

from ._binary import VitnaLocalError, ensure_binary

PathLike = Union[str, Path]


def _pick_free_port(host: str) -> int:
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    with socket.socket(family, socket.SOCK_STREAM) as sock:
        sock.bind((host, 0))
        return int(sock.getsockname()[1])


def _format_host_for_url(host: str) -> str:
    if ":" in host and not host.startswith("["):
        return f"[{host}]"
    return host


class VitnaLocalServer:
    """Context manager that runs `vitna-local serve` and exposes its Web API v1 routes."""

    def __init__(
        self,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
        db: Optional[PathLike] = None,
        token: Optional[str] = None,
        allow_private: bool = False,
        allowed_hosts: Optional[Sequence[str]] = None,
        browser: str = "auto",
        public_only: bool = False,
        user_agent: Optional[str] = None,
        ocr_cmd: Optional[PathLike] = None,
        ocr_timeout_ms: Optional[int] = None,
        ocr_max_pages: Optional[int] = None,
        binary: Optional[PathLike] = None,
        startup_timeout: float = 15.0,
        request_timeout: float = 60.0,
        env: Optional[Mapping[str, str]] = None,
    ) -> None:
        self.host = host
        self._requested_port = port
        self.port = port
        self.db = Path(db) if db is not None else None
        self.token = token
        self.allow_private = allow_private
        self.allowed_hosts = list(allowed_hosts) if allowed_hosts else []
        self.browser = browser
        self.public_only = public_only
        self.user_agent = user_agent
        self.ocr_cmd = Path(ocr_cmd) if ocr_cmd is not None else None
        self.ocr_timeout_ms = ocr_timeout_ms
        self.ocr_max_pages = ocr_max_pages
        self.binary = binary
        self.startup_timeout = startup_timeout
        self.request_timeout = request_timeout
        self.env = dict(env) if env else None
        self._proc: Optional[subprocess.Popen[str]] = None
        self._stderr_file: Optional[IO[str]] = None

    @property
    def base_url(self) -> str:
        return f"http://{_format_host_for_url(self.host)}:{self.port}"

    @property
    def pid(self) -> Optional[int]:
        return self._proc.pid if self._proc is not None else None

    def start(self) -> "VitnaLocalServer":
        if self._proc is not None and self._proc.poll() is None:
            return self

        bin_path = ensure_binary(self.binary)
        self.port = self._requested_port or _pick_free_port(self.host)

        cmd: List[str] = [str(bin_path)]
        if self.browser:
            cmd.extend(["--browser", self.browser])
        if self.public_only:
            cmd.append("--public-only")
        if self.user_agent:
            cmd.extend(["--user-agent", self.user_agent])
        if self.ocr_cmd is not None:
            cmd.extend(["--ocr-cmd", str(self.ocr_cmd)])
        if self.ocr_timeout_ms is not None:
            cmd.extend(["--ocr-timeout-ms", str(self.ocr_timeout_ms)])
        if self.ocr_max_pages is not None:
            cmd.extend(["--ocr-max-pages", str(self.ocr_max_pages)])

        cmd.extend(["serve", "--host", self.host, "--port", str(self.port)])
        if self.db is not None:
            cmd.extend(["--db", str(self.db)])
        if self.token is not None:
            cmd.extend(["--token", self.token])
        if self.allow_private:
            cmd.append("--allow-private")
        for extra_host in self.allowed_hosts:
            cmd.extend(["--allowed-host", extra_host])

        proc_env: Optional[Dict[str, str]] = None
        if self.env is not None:
            proc_env = os.environ.copy()
            proc_env.update(self.env)

        self._stderr_file = tempfile.TemporaryFile(
            mode="w+", encoding="utf-8", errors="replace"
        )
        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=self._stderr_file,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=proc_env,
        )

        deadline = time.monotonic() + self.startup_timeout
        last_error: Optional[str] = None
        while time.monotonic() < deadline:
            code = self._proc.poll()
            if code is not None:
                stderr_text = self._read_stderr()
                self.stop()
                raise VitnaLocalError(
                    stderr_text or f"vitna-local serve exited early with code {code}",
                    returncode=code,
                    stderr=stderr_text,
                )
            try:
                health = self.healthz()
                if health.get("ok") is True:
                    return self
            except Exception as exc:
                last_error = str(exc)
            time.sleep(0.05)

        stderr_text = self._read_stderr()
        self.stop()
        raise VitnaLocalError(
            f"vitna-local serve did not become ready on {self.base_url} within "
            f"{self.startup_timeout}s ({last_error or stderr_text or 'timeout'})",
            stderr=stderr_text or None,
        )

    def _read_stderr(self) -> str:
        if self._stderr_file is None:
            return ""
        try:
            self._stderr_file.flush()
            self._stderr_file.seek(0)
            return self._stderr_file.read().strip()
        except OSError:
            return ""

    def stop(self) -> None:
        proc = self._proc
        self._proc = None
        stderr_file = self._stderr_file
        self._stderr_file = None
        try:
            if proc is not None and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5.0)
        finally:
            if stderr_file is not None:
                try:
                    stderr_file.close()
                except OSError:
                    pass

    def __enter__(self) -> "VitnaLocalServer":
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop()

    def request(
        self,
        method: str,
        path: str,
        *,
        payload: Optional[Mapping[str, Any]] = None,
        query: Optional[Mapping[str, Any]] = None,
        timeout: Optional[float] = None,
    ) -> Dict[str, Any]:
        url = f"{self.base_url}{path}"
        if query:
            filtered = {
                k: ("true" if v is True else "false" if v is False else str(v))
                for k, v in query.items()
                if v is not None
            }
            if filtered:
                url = f"{url}?{urllib.parse.urlencode(filtered)}"

        headers: Dict[str, str] = {"Accept": "application/json"}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"

        body: Optional[bytes] = None
        if payload is not None:
            body = json.dumps(payload).encode("utf-8")
            headers["Content-Type"] = "application/json"

        req = urllib.request.Request(url, data=body, headers=headers, method=method)
        req_timeout = timeout if timeout is not None else self.request_timeout
        try:
            with urllib.request.urlopen(req, timeout=req_timeout) as resp:
                raw = resp.read().decode("utf-8")
                return json.loads(raw)
        except urllib.error.HTTPError as exc:
            raw = exc.read().decode("utf-8", errors="replace")
            err_code: Optional[str] = None
            err_msg = raw or f"HTTP {exc.code}"
            try:
                parsed = json.loads(raw)
                if isinstance(parsed, dict) and isinstance(parsed.get("error"), dict):
                    err_code = parsed["error"].get("code")
                    err_msg = parsed["error"].get("message") or err_msg
            except json.JSONDecodeError:
                pass
            raise VitnaLocalError(
                err_msg,
                status_code=exc.code,
                error_code=err_code,
            ) from exc
        except urllib.error.URLError as exc:
            raise VitnaLocalError(f"Request to {url} failed: {exc.reason}") from exc

    def healthz(self) -> Dict[str, Any]:
        return self.request("GET", "/healthz", timeout=2.0)

    def status(self) -> Dict[str, Any]:
        return self.request("GET", "/v1/status")

    def read(self, url: str, **options: Any) -> Dict[str, Any]:
        body: Dict[str, Any] = {"url": url}
        body.update(options)
        return self.request("POST", "/v1/read", payload=body)

    scrape = read

    def batch(self, urls: Sequence[str], **options: Any) -> Dict[str, Any]:
        body: Dict[str, Any] = {"urls": list(urls)}
        body.update(options)
        return self.request("POST", "/v1/batch", payload=body)

    def map_site(self, url: str, **options: Any) -> Dict[str, Any]:
        body: Dict[str, Any] = {"url": url}
        body.update(options)
        return self.request("POST", "/v1/map", payload=body)

    def start_crawl(self, url: str, **options: Any) -> Dict[str, Any]:
        body: Dict[str, Any] = {"url": url}
        body.update(options)
        return self.request("POST", "/v1/crawl", payload=body)

    def get_job(
        self,
        job_id: str,
        *,
        offset: Optional[int] = None,
        limit: Optional[int] = None,
        include_content: Optional[bool] = None,
    ) -> Dict[str, Any]:
        safe_id = urllib.parse.quote(job_id, safe="")
        return self.request(
            "GET",
            f"/v1/jobs/{safe_id}",
            query={
                "offset": offset,
                "limit": limit,
                "includeContent": include_content,
            },
        )

    def cancel_job(self, job_id: str) -> Dict[str, Any]:
        safe_id = urllib.parse.quote(job_id, safe="")
        return self.request("DELETE", f"/v1/jobs/{safe_id}")

    def wait_for_job(
        self,
        job_id: str,
        *,
        poll_interval: float = 0.05,
        timeout: float = 60.0,
    ) -> Dict[str, Any]:
        deadline = time.monotonic() + timeout
        while True:
            job = self.get_job(job_id)
            if job.get("status") in ("completed", "failed", "cancelled", "interrupted"):
                return job
            if time.monotonic() >= deadline:
                raise VitnaLocalError(
                    f"Crawl job {job_id} did not finish within {timeout}s"
                )
            time.sleep(poll_interval)

    def extract(self, url: str, **options: Any) -> Dict[str, Any]:
        body: Dict[str, Any] = {"url": url}
        body.update(options)
        return self.request("POST", "/v1/extract", payload=body)

    def diff(self, **payload: Any) -> Dict[str, Any]:
        return self.request("POST", "/v1/diff", payload=payload)
