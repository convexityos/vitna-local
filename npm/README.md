# vitna-local (npm wrapper)

Zero-dependency npm launcher for the Apache-2.0 single-binary Rust tool [vitna-local](https://github.com/convexityos/vitna-local).

On first run, it downloads the prebuilt binary matching your OS and CPU architecture from GitHub Releases, verifies the SHA-256 digest against `SHA256SUMS.txt`, caches it locally, and executes it directly.

```bash
npx vitna-local scrape https://example.com --markdown
npx vitna-local crawl https://docs.example.com --limit 100 --out ./pages
npx vitna-local init --dry-run
npx vitna-local serve
```

See [github.com/convexityos/vitna-local](https://github.com/convexityos/vitna-local) and [vitna.ai/local](https://vitna.ai/local) for full documentation.
