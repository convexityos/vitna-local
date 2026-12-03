# Reproducible Local Crawl Benchmarks

`compare.mjs` is a zero-dependency benchmark harness that spins up an in-process deterministic HTTP fixture site (configurable to 100 or 1,000 linked HTML5 pages with navigation chrome, cookie banners, tables, fenced code blocks, and footers, plus a PII and prompt-injection safety page) and times full end-to-end CLI crawls writing Markdown files to disk.

## Run on your machine

```bash
# 100-page crawl (3 runs, median reported)
node benchmarks/compare.mjs --vitna-bin ./target/release/vitna-local --pages 100 --concurrency 16 --runs 3

# 1,000-page crawl (3 runs, median reported)
node benchmarks/compare.mjs --vitna-bin ./target/release/vitna-local --pages 1000 --concurrency 16 --runs 3

# Head-to-head against firecrawl-local on the exact same fixture
node benchmarks/compare.mjs \
  --vitna-bin ./target/release/vitna-local \
  --firecrawl-bin /path/to/firecrawl-local \
  --pages 100 --concurrency 16 --runs 3
```

## Notes on comparability

- Loopback benchmarks measure full process startup, HTTP connection pooling, HTML5 DOM parsing, boilerplate removal, Markdown conversion, SHA-256 hashing, frontier scheduling, and writing YAML-frontmatter Markdown files plus `index.tsv` to disk.
- They do not measure public-internet RTT, TLS handshakes, or headless Chromium execution.
- `vitna-local bench --pages 100 --concurrency 16` measures the pure in-process engine without process-spawn overhead or disk writes; `compare.mjs` measures full CLI cold-start + disk write wall time.
