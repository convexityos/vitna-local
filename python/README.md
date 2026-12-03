# vitna-local (Python)

Zero-dependency Python wrapper for [Vitna Local](https://github.com/convexityos/vitna-local): single-binary Apache-2.0 Rust web scraper, concurrent crawler, site mapper, structural extractor/differ, and local Vitna Web API v1 server.

- Pure Python 3.9+ standard library (zero required runtime dependencies)
- Calls the native `vitna-local` Rust binary directly (discovering a bundled binary, `VITNA_LOCAL_BIN`, `~/.cache/vitna-local`, or `PATH`)
- Includes a SHA-256 verified binary installer matching `install.sh` and `install.ps1`
- Exposes Python functions (`scrape`, `crawl`, `map_site`, `extract`, `diff`), a managed `VitnaLocalServer` context manager (with optional `--db` SQLite persistence and `--ocr-cmd` local PDF OCR), and the `vitna-local-py` / `python -m vitna_local` CLI entrypoint.

## Install

```bash
pip install vitna-local
```

If `vitna-local` is not already installed on your machine, download the SHA-256 verified native binary for your platform:

```bash
python -m vitna_local install-binary
```

## Quick start

```python
import vitna_local

# Scrape a page into structured JSON (or pass markdown_only=True)
doc = vitna_local.scrape(
    "https://example.com",
    browser="auto",
    injection="strip",
    redact=True,
)
print(doc["markdown"])

# Crawl a site concurrently in Rust
result = vitna_local.crawl(
    "https://docs.example.com",
    limit=50,
    concurrency=16,
    entire_domain=True,
)
print(result["counts"])

# Map URLs from XML sitemaps and links
urls = vitna_local.map_site("https://example.com", search="docs")

# Extract structured JSON deterministically via CSS selectors + tables
extracted = vitna_local.extract(
    "https://example.com",
    selectors={"title": "h1", "links": "a::attr(href)[]"},
    tables=True,
)

# Diff two URLs or local Markdown files structurally
report = vitna_local.diff("old.md", "https://docs.example.com")
```

## Managed local Web API server (`VitnaLocalServer`)

```python
from vitna_local import VitnaLocalServer

with VitnaLocalServer(db="./vitna-jobs.sqlite3") as server:
    started = server.start_crawl("https://docs.example.com", limit=25)
    done = server.wait_for_job(started["id"])
    print(done["status"], done["counts"])
```

Passing `db="./vitna-jobs.sqlite3"` persists crawl jobs and pages in crash-safe WAL SQLite so `server.get_job(job_id)` continues returning results across server restarts. Omit `db` for zero-disk in-memory mode.

## CLI entrypoint

```bash
vitna-local-py scrape https://example.com --markdown
python -m vitna_local serve --db ./jobs.sqlite3
```
