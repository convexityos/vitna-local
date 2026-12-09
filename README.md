# Vitna Local

[![CI](https://github.com/convexityos/vitna-local/actions/workflows/ci.yml/badge.svg)](https://github.com/convexityos/vitna-local/actions/workflows/ci.yml)
[![npm](https://img.shields.io/npm/v/vitna-local?style=flat-square)](https://www.npmjs.com/package/vitna-local)
[![PyPI](https://img.shields.io/pypi/v/vitna-local?style=flat-square)](https://pypi.org/project/vitna-local/)
[![Release](https://img.shields.io/github/v/release/convexityos/vitna-local?style=flat-square)](https://github.com/convexityos/vitna-local/releases)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg?style=flat-square)](LICENSE)

Single-binary Rust web scraper, concurrent crawler, site mapper, local Vitna Web API v1 server, and native stdio MCP server. Licensed under **Apache-2.0**.

There is no database, queue, Docker stack, or Node.js runtime required. Plain HTTP/2 fetches, HTML-to-Markdown conversion, PDF/Office extraction, deterministic PII redaction, prompt-injection stripping, SHA-256 content digests, and MCP tool serving all run in one native binary.

## Install

Prebuilt SHA-256 verified single binaries are published on [GitHub Releases](https://github.com/convexityos/vitna-local/releases) for Linux (`x86_64`, `aarch64`), macOS (`aarch64`, `x86_64`), and Windows (`x86_64`):

```bash
# Zero-install launcher via npm (downloads SHA-256 verified binary on first run)
npx -y vitna-local --version
npx -y vitna-local mcp

# Homebrew (macOS and Linux)
brew install convexityos/tap/vitna-local

# Shell installer (Linux and macOS, installs into ~/.local/bin)
curl -fsSL https://raw.githubusercontent.com/convexityos/vitna-local/main/install.sh | bash
```

```powershell
# Windows PowerShell (installs into %LOCALAPPDATA%\vitna-local\bin)
irm https://raw.githubusercontent.com/convexityos/vitna-local/main/install.ps1 | iex
```

```bash
# Python wrapper (zero runtime dependencies, pure Python 3.9+ stdlib)
pip install vitna-local
python -m vitna_local install-binary
```

Or build from source (Rust 1.89+):

```bash
git clone https://github.com/convexityos/vitna-local.git
cd vitna-local
cargo build --release
./target/release/vitna-local --version
```

## Quick start

Scrape one page into clean Markdown (with optional `--render auto|never|always`, `--wait-for`, PII redaction, and prompt-injection stripping):

```bash
vitna-local scrape https://example.com --markdown --render auto --injection strip --redact
```

Crawl a site concurrently into YAML-frontmatter Markdown files (`--out`), streaming JSONL (`--jsonl`), or with crash-recoverable resume checkpoints (`--state`):

```bash
vitna-local crawl https://docs.example.com --limit 100 --concurrency 16 --out ./pages
vitna-local crawl https://docs.example.com --limit 1000 --concurrency 16 --jsonl docs.jsonl --state crawl.state.jsonl
```

Extract structured JSON locally (CSS selectors, JSON-LD, OpenGraph, HTML tables, plus optional BYOK or local Ollama `--llm-url` / `--llm-model`):

```bash
vitna-local extract https://example.com --selector title=h1 --selector links="a::attr(href)[]" --tables
```

Diff two URLs or local Markdown snapshots structurally:

```bash
vitna-local diff old.md https://docs.example.com --unified
```

Map URLs from XML sitemaps and page links:

```bash
vitna-local map https://example.com --search docs
```

Run the Vitna Web API v1 locally on `http://127.0.0.1:8790` (no API key required on loopback; pass `--db <path>` or `VITNA_LOCAL_DB` to persist crawl jobs and pages in crash-safe WAL SQLite across restarts, or omit `--db` for zero-disk in-memory mode):

```bash
vitna-local serve
vitna-local serve --db ./vitna-jobs.sqlite3
```

Point any Vitna JS/Python SDK (`new Vitna({ baseUrl: "http://127.0.0.1:8790" })` or `Vitna(base_url="http://127.0.0.1:8790")`) or curl client at `http://127.0.0.1:8790`:

- `GET /healthz`, `GET /v1/status`
- `POST /v1/read`, `POST /v1/scrape`
- `POST /v1/batch`
- `POST /v1/map`
- `POST /v1/crawl`, `GET /v1/jobs/{id}`, `DELETE /v1/jobs/{id}`
- `POST /v1/extract`
- `POST /v1/diff`

## Optional local PDF OCR bridge (`--ocr-cmd`)

Digital PDFs, DOCX, XLSX, and PPTX files extract locally in pure Rust with zero external dependencies. When a scanned image-only PDF has `pagesNeedingOcr > 0`, you can opt in to a local OCR executable via `--ocr-cmd <absolute_path>` (or `VITNA_LOCAL_OCR_CMD`), `--ocr-timeout-ms`, and `--ocr-max-pages` on `scrape`, `read`, or `serve`:

```bash
vitna-local scrape https://example.com/scanned.pdf \
  --ocr-cmd /usr/local/bin/my-local-ocr \
  --ocr-timeout-ms 30000 \
  --ocr-max-pages 20

vitna-local serve --db ./vitna-jobs.sqlite3 --ocr-cmd /usr/local/bin/my-local-ocr
```

- **Fail-closed path validation:** relative paths, parent traversal (`..`), control characters, non-files, and Windows UNC/device paths are rejected.
- **Digital PDFs skip OCR:** `--ocr-cmd` is only invoked when `pagesNeedingOcr > 0`.
- **Isolated local invocation:** runs inside a per-request temp directory with proxy/API credential env vars stripped (`NO_PROXY=*`, `VITNA_LOCAL_OCR_NO_NETWORK=1`), strict timeout and output-size caps (16 MiB stdout), and passes `--input <tmp.pdf> --max-pages <n> --output-json`.
- **JSON contract:** stdout must return `{"engine": "tesseract", "pages": [{"page": 1, "text": "..."}]}`. Extracted page text populates the document Markdown and attaches `ocr: { "used": true, "engine": "...", "pages": N }`.

## Python package (`python/`)

Install the zero-dependency Python 3.9+ wrapper (`python/pyproject.toml`, Apache-2.0) to call the native Rust binary from Python or manage `vitna-local serve`:

```python
import vitna_local
from vitna_local import VitnaLocalServer

doc = vitna_local.scrape("https://example.com", injection="strip", redact=True)
pages = vitna_local.crawl("https://docs.example.com", limit=50, concurrency=16)
urls = vitna_local.map_site("https://example.com", search="docs")
data = vitna_local.extract("https://example.com", selectors={"title": "h1"}, tables=True)
report = vitna_local.diff("old.md", "https://docs.example.com")

with VitnaLocalServer(db="./vitna-jobs.sqlite3") as server:
    job = server.start_crawl("https://docs.example.com", limit=25)
    result = server.wait_for_job(job["id"])
```

The wrapper discovers a bundled binary, `VITNA_LOCAL_BIN`, `~/.cache/vitna-local`, or `PATH`, includes `vitna_local.install_binary()` with `SHA256SUMS.txt` verification matching `install.sh` and `install.ps1`, and exposes the `vitna-local-py` / `python -m vitna_local` CLI entrypoint.

## Native stdio MCP (zero Node.js required)

Register `vitna-local mcp --public-only` automatically into Claude Code, Claude Desktop, Cursor, Windsurf, Gemini CLI, and Codex (with `.vitna.bak` backups):

```bash
vitna-local init --dry-run
vitna-local init
```

Or run directly as a stdio MCP server:

```json
{
  "mcpServers": {
    "vitna": {
      "command": "/path/to/vitna-local",
      "args": ["mcp", "--public-only"]
    }
  }
}
```

## Optional Vitna Cloud handoff (off by default)

By default, **nothing leaves your machine** (`VITNA_CLOUD=off`) and no install telemetry is sent. To enable escalation for blocked pages or hosted-only routes (`/v1/search`, `/v1/verify`, `/v1/diff`, `/v1/entity`, `/v1/sources`, `/v1/ir`, `/v1/grid`), opt in explicitly:

```bash
export VITNA_CLOUD=auto
export VITNA_API_KEY=vitna_web_...
```

## Security model

- **Always blocked:** link-local (`169.254.0.0/16`, `fe80::/10`) and cloud metadata addresses (`169.254.169.254`, `fd00:ec2::254`, `metadata.google.internal`) are refused in every mode, including after DNS resolution and redirects.
- **`serve`** defaults to `127.0.0.1`, refuses private network targets unless `--allow-private` is passed, rejects non-loopback binds without `--token`, and enforces a `Host` header gate against DNS rebinding.
- **`mcp --public-only`** prevents untrusted web pages from steering an AI agent toward `localhost` or internal LAN addresses.
- **robots.txt:** crawls identify as `VitnaLocal` and honor `Disallow` and `Crawl-delay` unless `--ignore-robots` is passed.

## Local 100-page benchmark

Run the built-in reproducible 100-page HTTP site crawl benchmark:

```bash
vitna-local bench --pages 100 --concurrency 8
```

Measured on AMD EPYC-Milan (8 vCPU), Ubuntu 24.04.4 LTS (stripped ELF `10.68 MiB` binary, linking only `libc` and `libm`, 5 runs each, loopback static HTML with HTML5-to-Markdown conversion and SHA-256 hashing, no browser rendering):

| Command | Median wall time | Throughput | Idle RSS | Peak RSS |
| --- | --- | --- | --- | --- |
| `vitna-local bench --pages 100 --concurrency 8` | 10.3 ms (range 7.5 - 10.7 ms) | 9,669 pages/s | 12.2 MiB | 26.4 MiB |
| `vitna-local bench --pages 100 --concurrency 16` | 8.4 ms (range 7.9 - 9.7 ms) | 11,890 pages/s | 12.2 MiB | 28.4 MiB |
| `vitna-local bench --pages 100 --concurrency 32` | 7.3 ms (range 7.2 - 10.2 ms) | 13,703 pages/s | 12.2 MiB | 26.3 MiB |

Measured on AMD Ryzen 7 3700X (8 cores), Windows 11, release build (`11.82 MiB` binary, 5 runs each, same workload):

| Command | Median wall time | Throughput | Idle RSS | Peak RSS |
| --- | --- | --- | --- | --- |
| `vitna-local bench --pages 100 --concurrency 8` | 51.9 ms (range 19.2 - 58.7 ms) | 1,925 pages/s | 6.3 MiB | 10.9 MiB |
| `vitna-local bench --pages 100 --concurrency 16` | 65.2 ms (range 35.4 - 84.0 ms) | 1,533 pages/s | 6.3 MiB | 11.3 MiB |

### Head-to-head vs `firecrawl-local 0.1.1` (same machine)

Measured on AMD Ryzen 7 3700X (8 cores / 16 threads), Windows 11, 5 interleaved runs via `benchmarks/compare.mjs` (`c=16`, `--browser never`, `FIRECRAWL_CLOUD=off`, identical 102 / 1,002 HTTP requests, 100% clean Markdown verified on every page). Full methodology and `--mode out` disk-write breakdown are in [benchmarks/README.md](benchmarks/README.md).

| Metric | `vitna-local 0.2.0` | `firecrawl-local 0.1.1` |
| --- | ---: | ---: |
| License | **Apache-2.0** | AGPL-3.0 |
| Release binary size (Windows x86_64) | **11.82 MiB** | 23.70 MiB |
| 100-page crawl (`--mode json`) | **51.75 ms** (1,932 pages/s) | 85.89 ms (1,164 pages/s) |
| 1,000-page crawl (`--mode json`) | **165.59 ms** (6,039 pages/s) | 197.20 ms (5,071 pages/s) |
| Idle `serve` Working Set | **8.54 MiB** | 11.56 MiB |
| Peak memory on 1,000-page crawl | **17.27 MiB WS** (24.57 MiB commit) | 20.44 MiB WS (40.69 MiB commit) |
| MCP `initialize` + `tools/list` | **19 ms**, **4.7 KiB**, 6 local tools (offline) | 2,344 ms, 114.9 KiB, 31 cloud tools (`firecrawl-fastmcp`) |
| Safety & provenance (`/security-test`) | **5/5** (PII redacted, `\u200B`/`\u202E` stripped, injection detected, SHA-256) | 0/5 |
| Prebuilt installers | **5-platform Releases, Homebrew tap, `install.sh`, `install.ps1`** | `cargo install` only (10m 09s compile) |

Loopback numbers measure engine overhead (HTTP client, HTML5 DOM parsing, Markdown conversion, SHA-256 hashing, frontier scheduling), not public-internet RTT, TLS handshakes, or headless browser execution.

## Limits

- By default, crawl jobs in `serve` live in memory with a 1-hour TTL and end when the process stops; pass `--db <path>` to persist jobs and crawled pages across restarts in WAL SQLite. For distributed multi-worker crawls and Camoufox/residential unblocking, use hosted `web.vitna.ai` or the full `platform/web/` service.
- Digital PDFs, DOCX, XLSX, and PPTX parse locally in pure Rust; scanned image-only PDFs report `pagesNeedingOcr` and can be OCR'd either locally via opt-in `--ocr-cmd <path>` or via hosted `/v1/parse` with `ocr: "auto"`.
