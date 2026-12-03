"""Subprocess-backed Python API invoking the native `vitna-local` Rust binary."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
from pathlib import Path
from typing import Any, Dict, Iterable, List, Mapping, Optional, Sequence, Union

from ._binary import VitnaLocalError, ensure_binary

PathLike = Union[str, Path]


def _build_env(extra: Optional[Mapping[str, str]]) -> Optional[Dict[str, str]]:
    if not extra:
        return None
    merged = os.environ.copy()
    merged.update(extra)
    return merged


def _append_global_args(
    args: List[str],
    *,
    browser: str = "auto",
    public_only: bool = False,
    user_agent: Optional[str] = None,
    ocr_cmd: Optional[PathLike] = None,
    ocr_timeout_ms: Optional[int] = None,
    ocr_max_pages: Optional[int] = None,
) -> None:
    if browser:
        args.extend(["--browser", browser])
    if public_only:
        args.append("--public-only")
    if user_agent:
        args.extend(["--user-agent", user_agent])
    if ocr_cmd is not None:
        args.extend(["--ocr-cmd", str(ocr_cmd)])
    if ocr_timeout_ms is not None:
        args.extend(["--ocr-timeout-ms", str(ocr_timeout_ms)])
    if ocr_max_pages is not None:
        args.extend(["--ocr-max-pages", str(ocr_max_pages)])


def _run_cli(
    args: Sequence[str],
    *,
    binary: Optional[PathLike] = None,
    timeout: Optional[float] = None,
    env: Optional[Mapping[str, str]] = None,
) -> subprocess.CompletedProcess[str]:
    bin_path = ensure_binary(binary)
    cmd = [str(bin_path), *args]
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            env=_build_env(env),
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise VitnaLocalError(
            f"vitna-local command timed out after {timeout}s",
            stderr=exc.stderr if isinstance(exc.stderr, str) else None,
        ) from exc
    except OSError as exc:
        raise VitnaLocalError(f"Failed executing {bin_path}: {exc}") from exc

    if proc.returncode != 0:
        msg = (proc.stderr or proc.stdout or f"exit code {proc.returncode}").strip()
        raise VitnaLocalError(
            msg,
            returncode=proc.returncode,
            stderr=proc.stderr,
        )
    return proc


def _parse_json_stdout(proc: subprocess.CompletedProcess[str]) -> Dict[str, Any]:
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise VitnaLocalError(
            f"vitna-local produced invalid JSON: {exc}",
            returncode=proc.returncode,
            stderr=proc.stderr,
        ) from exc
    if not isinstance(data, dict):
        raise VitnaLocalError("Expected a JSON object from vitna-local")
    return data


def scrape(
    url: str,
    *,
    format: str = "markdown",
    markdown_only: bool = False,
    full_page: bool = False,
    timeout_ms: int = 30_000,
    wait_for: Optional[str] = None,
    injection: Optional[str] = None,
    redact: bool = False,
    browser: str = "auto",
    public_only: bool = False,
    user_agent: Optional[str] = None,
    ocr_cmd: Optional[PathLike] = None,
    ocr_timeout_ms: Optional[int] = None,
    ocr_max_pages: Optional[int] = None,
    binary: Optional[PathLike] = None,
    timeout: Optional[float] = None,
    env: Optional[Mapping[str, str]] = None,
) -> Union[Dict[str, Any], str]:
    """Scrape one URL into structured JSON (or plain Markdown when `markdown_only=True`)."""
    args: List[str] = []
    _append_global_args(
        args,
        browser=browser,
        public_only=public_only,
        user_agent=user_agent,
        ocr_cmd=ocr_cmd,
        ocr_timeout_ms=ocr_timeout_ms,
        ocr_max_pages=ocr_max_pages,
    )
    args.extend(["scrape", url, "--format", format, "--timeout", str(timeout_ms)])
    if markdown_only:
        args.append("--markdown")
    if full_page:
        args.append("--full-page")
    if wait_for:
        args.extend(["--wait-for", wait_for])
    if injection:
        args.extend(["--injection", injection])
    if redact:
        args.append("--redact")

    proc = _run_cli(args, binary=binary, timeout=timeout, env=env)
    if markdown_only:
        return proc.stdout
    return _parse_json_stdout(proc)


def crawl(
    url: str,
    *,
    limit: int = 100,
    max_depth: Optional[int] = None,
    concurrency: int = 8,
    entire_domain: bool = False,
    allow_subdomains: bool = False,
    include_paths: Optional[Iterable[str]] = None,
    exclude_paths: Optional[Iterable[str]] = None,
    sitemap: str = "include",
    ignore_robots: bool = False,
    delay_ms: Optional[int] = None,
    out: Optional[PathLike] = None,
    jsonl: Optional[PathLike] = None,
    state: Optional[PathLike] = None,
    injection: Optional[str] = None,
    redact: bool = False,
    browser: str = "auto",
    public_only: bool = False,
    user_agent: Optional[str] = None,
    ocr_cmd: Optional[PathLike] = None,
    ocr_timeout_ms: Optional[int] = None,
    ocr_max_pages: Optional[int] = None,
    binary: Optional[PathLike] = None,
    timeout: Optional[float] = None,
    env: Optional[Mapping[str, str]] = None,
) -> Dict[str, Any]:
    """Crawl a site concurrently using the native Rust crawler."""
    args: List[str] = []
    _append_global_args(
        args,
        browser=browser,
        public_only=public_only,
        user_agent=user_agent,
        ocr_cmd=ocr_cmd,
        ocr_timeout_ms=ocr_timeout_ms,
        ocr_max_pages=ocr_max_pages,
    )
    args.extend(
        [
            "crawl",
            url,
            "--limit",
            str(limit),
            "--concurrency",
            str(concurrency),
            "--sitemap",
            sitemap,
        ]
    )
    if max_depth is not None:
        args.extend(["--max-depth", str(max_depth)])
    if entire_domain:
        args.append("--entire-domain")
    if allow_subdomains:
        args.append("--allow-subdomains")
    if include_paths:
        for pat in include_paths:
            args.extend(["--include", pat])
    if exclude_paths:
        for pat in exclude_paths:
            args.extend(["--exclude", pat])
    if ignore_robots:
        args.append("--ignore-robots")
    if delay_ms is not None:
        args.extend(["--delay-ms", str(delay_ms)])
    if out is not None:
        args.extend(["--out", str(out)])
    if jsonl is not None:
        args.extend(["--jsonl", str(jsonl)])
    if state is not None:
        args.extend(["--state", str(state)])
    if injection:
        args.extend(["--injection", injection])
    if redact:
        args.append("--redact")

    proc = _run_cli(args, binary=binary, timeout=timeout, env=env)
    if str(jsonl) == "-":
        pages = [
            json.loads(line)
            for line in proc.stdout.splitlines()
            if line.strip()
        ]
        return {
            "url": url,
            "pages": pages,
            "counts": {"completed": len(pages)},
        }
    if out is not None or jsonl is not None:
        return {
            "url": url,
            "output": str(out if out is not None else jsonl),
            "summary": proc.stdout.strip(),
        }
    return _parse_json_stdout(proc)


def map_site(
    url: str,
    *,
    search: Optional[str] = None,
    limit: int = 1000,
    include_subdomains: bool = False,
    sitemap: str = "include",
    ignore_robots: bool = False,
    browser: str = "auto",
    public_only: bool = False,
    user_agent: Optional[str] = None,
    binary: Optional[PathLike] = None,
    timeout: Optional[float] = None,
    env: Optional[Mapping[str, str]] = None,
) -> List[str]:
    """List URLs discovered from XML sitemaps and page links."""
    args: List[str] = []
    _append_global_args(
        args,
        browser=browser,
        public_only=public_only,
        user_agent=user_agent,
    )
    args.extend(["map", url, "--limit", str(limit), "--sitemap", sitemap])
    if search:
        args.extend(["--search", search])
    if include_subdomains:
        args.append("--include-subdomains")
    if ignore_robots:
        args.append("--ignore-robots")

    proc = _run_cli(args, binary=binary, timeout=timeout, env=env)
    return [line.strip() for line in proc.stdout.splitlines() if line.strip()]


def extract(
    url: str,
    *,
    selectors: Optional[Mapping[str, str]] = None,
    schema: Optional[Union[Dict[str, Any], PathLike]] = None,
    prompt: Optional[str] = None,
    tables: bool = False,
    llm_url: Optional[str] = None,
    llm_model: Optional[str] = None,
    llm_key: Optional[str] = None,
    browser: str = "auto",
    public_only: bool = False,
    user_agent: Optional[str] = None,
    binary: Optional[PathLike] = None,
    timeout: Optional[float] = None,
    env: Optional[Mapping[str, str]] = None,
) -> Dict[str, Any]:
    """Extract structured JSON from a URL via selectors, JSON-LD, tables, or optional LLM."""
    args: List[str] = []
    _append_global_args(
        args,
        browser=browser,
        public_only=public_only,
        user_agent=user_agent,
    )
    args.extend(["extract", url])
    if selectors:
        for field, spec in selectors.items():
            args.extend(["--selector", f"{field}={spec}"])
    if prompt:
        args.extend(["--prompt", prompt])
    if tables:
        args.append("--tables")
    if llm_url:
        args.extend(["--llm-url", llm_url])
    if llm_model:
        args.extend(["--llm-model", llm_model])
    if llm_key:
        args.extend(["--llm-key", llm_key])

    temp_schema_path: Optional[Path] = None
    try:
        if isinstance(schema, dict):
            fd, tmp_name = tempfile.mkstemp(prefix="vitna-schema-", suffix=".json")
            temp_schema_path = Path(tmp_name)
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                json.dump(schema, fh)
            args.extend(["--schema", str(temp_schema_path)])
        elif schema is not None:
            args.extend(["--schema", str(schema)])

        proc = _run_cli(args, binary=binary, timeout=timeout, env=env)
        return _parse_json_stdout(proc)
    finally:
        if temp_schema_path is not None:
            try:
                temp_schema_path.unlink()
            except OSError:
                pass


def diff(
    before: PathLike,
    after: PathLike,
    *,
    unified: bool = False,
    browser: str = "auto",
    public_only: bool = False,
    user_agent: Optional[str] = None,
    binary: Optional[PathLike] = None,
    timeout: Optional[float] = None,
    env: Optional[Mapping[str, str]] = None,
) -> Union[Dict[str, Any], str]:
    """Compute a structural Markdown diff between two URLs or local snapshot files."""
    args: List[str] = []
    _append_global_args(
        args,
        browser=browser,
        public_only=public_only,
        user_agent=user_agent,
    )
    args.extend(["diff", str(before), str(after)])
    if unified:
        args.append("--unified")

    proc = _run_cli(args, binary=binary, timeout=timeout, env=env)
    if unified:
        return proc.stdout
    return _parse_json_stdout(proc)
