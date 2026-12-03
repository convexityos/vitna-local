# Reproducible Local Crawl Benchmarks

`compare.mjs` is a zero-dependency benchmark harness that spins up an in-process deterministic HTTP fixture site (configurable to 100 or 1,000 linked HTML5 pages with navigation chrome, cookie banners, tables, fenced code blocks, and footers, plus a PII and prompt-injection safety page) and runs interleaved head-to-head crawls against `vitna-local` and `firecrawl-local` with identical flags (`--limit`, `--concurrency`, `--entire-domain`, `--include "^/docs/page-"`, `--browser never`, `FIRECRAWL_CLOUD=off`) and identical HTTP request counts (`102` for 100 pages, `1,002` for 1,000 pages: `/robots.txt`, `/sitemap.xml`, and every fixture page).

## Run on your machine

```bash
# Pure crawl + Markdown + JSON stdout (avoids per-file AV scan noise on Windows NTFS)
node benchmarks/compare.mjs \
  --vitna-bin ./target/release/vitna-local \
  --firecrawl-bin /path/to/firecrawl-local \
  --pages 100 --concurrency 16 --runs 5 --mode json

node benchmarks/compare.mjs \
  --vitna-bin ./target/release/vitna-local \
  --firecrawl-bin /path/to/firecrawl-local \
  --pages 1000 --concurrency 16 --runs 5 --mode json

# Full CLI + individual YAML-frontmatter .md file write to disk (--out)
node benchmarks/compare.mjs \
  --vitna-bin ./target/release/vitna-local \
  --firecrawl-bin /path/to/firecrawl-local \
  --pages 100 --concurrency 16 --runs 5 --mode out
```

## Measured same-machine head-to-head (2026-12-02)

- **Host:** AMD Ryzen 7 3700X (8 cores / 16 logical threads), Windows 11 (`win32 10.0.26300`), Node.js `v24.19.0`
- **Binaries:** `vitna-local 0.2.0` (`cargo build --release`) vs official `firecrawl-local 0.1.1` (`cargo install firecrawl-local --locked` from crates.io, 10m 09s compile)
- **Settings:** `--concurrency 16`, `--browser never`, `FIRECRAWL_CLOUD=off`, 5 runs (median reported), identical cleanliness checks on every page (`# Module `, `| Metric | Value |`, `pub fn module_`, no nav `Pricing`, no cookie banner, no footer).

| Metric | `vitna-local 0.2.0` | `firecrawl-local 0.1.1` | Notes |
| --- | ---: | ---: | --- |
| Release binary size (Windows x86_64) | **11.82 MiB** (12,395,520 B) | 23.70 MiB (24,849,920 B) | 2.00x smaller |
| 100-page crawl (`--mode json`, 5 interleaved runs) | **51.75 ms** (1,932.4 pages/s) | 85.89 ms (1,164.3 pages/s) | 1.66x faster; both 100/100 clean, 102 reqs |
| 1,000-page crawl (`--mode json`, 5 interleaved runs) | **165.59 ms** (6,039.0 pages/s) | 197.20 ms (5,071.0 pages/s) | 1.19x faster; both 1,000/1,000 clean, 1,002 reqs |
| 100-page crawl (`--mode out`, 100 `.md` files) | **369.13 ms** (270.9 pages/s) | 435.51 ms (229.6 pages/s) | 1.18x faster; includes NTFS writes |
| 1,000-page crawl (`--mode out`, 1,000 `.md` files) | 3,935.20 ms (254.1 pages/s) | **3,533.49 ms** (283.0 pages/s) | Dominated by Windows Defender per-file AV scan (~3.5 ms/file in `%TEMP%`) |
| Idle `serve` Working Set (2s after start) | **8.54 MiB** (9.35 MiB commit) | 11.56 MiB (11.16 MiB commit) | 26% lower idle RSS |
| Peak memory during 1,000-page crawl (`--out`) | **17.27 MiB WS** (24.57 MiB commit) | 20.44 MiB WS (40.69 MiB commit) | 16% lower Peak WS, 40% lower Peak Commit |
| MCP `initialize` + `tools/list` (stdio) | **19 ms**, **4.7 KiB**, 6 local tools | 2,344 ms, 114.9 KiB, 31 cloud tools | `firecrawl-local mcp` contacted remote `firecrawl-fastmcp` even with `FIRECRAWL_CLOUD=off` |
| Safety & provenance (`/security-test`) | **5/5** (email/phone/SSN redacted, `\u200B`/`\u202E` stripped, injection detected, `sha256` present) | 0/5 (raw PII, invisible/bidi chars, and injection text passed through; no `sha256`) | Measured via `compare.mjs` safety check |

### Linux reference (`vitna-local 0.2.0` full `--out` disk write)

Measured on AMD EPYC-Milan (8 vCPU), Ubuntu 24.04.4 LTS (`vitna-local 0.2.0`, 10.68 MiB stripped ELF, `--mode out` writing full YAML-frontmatter `.md` files to ext4 disk):

- **100 pages (`c=16`, 3 runs):** `24.78 ms` median (**4,035.5 pages/s**), 100/100 clean
- **1,000 pages (`c=16`, 3 runs):** `139.06 ms` median (**7,191.1 pages/s**), 1,000/1,000 clean

## Notes on comparability

- Loopback benchmarks measure full process startup, HTTP connection pooling, HTML5 DOM parsing, boilerplate removal, Markdown conversion, SHA-256 hashing (`vitna-local`), frontier scheduling, and JSON or Markdown disk output.
- They do not measure public-internet RTT, TLS handshakes, or headless Chromium execution.
- `vitna-local bench --pages 100 --concurrency 16` measures the pure in-process engine without process-spawn overhead or disk writes; `compare.mjs` measures full CLI cold-start end-to-end wall time.
