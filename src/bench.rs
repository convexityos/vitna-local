//! Reproducible in-process 100-page HTTP crawl benchmark for `vitna-local`.
//!
//! Spawns a realistic local HTTP site on 127.0.0.1 serving N interlinked HTML
//! documents (with nav chrome, cookie banner, headings, tables, code blocks,
//! and internal links), crawls every page through the real `Engine` + `crawl`
//! pipeline, verifies Markdown output + SHA-256 digests, and reports measured
//! wall latency, throughput, and process RSS memory.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::Path;
use axum::http::header;
use axum::routing::get;
use axum::Router;
use serde::Serialize;

use crate::crawl::{self, CrawlOptions};
use crate::guard::NetworkPolicy;
use crate::mem;
use crate::scrape::{BrowserMode, CloudConfig, Engine, EngineConfig, ScrapeOptions};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchReport {
    pub pages_requested: usize,
    pub pages_crawled: usize,
    pub errors: usize,
    pub concurrency: usize,
    pub wall_ms: f64,
    pub pages_per_sec: f64,
    pub idle_rss_mib: f64,
    pub peak_rss_mib: f64,
    pub total_markdown_bytes: usize,
    pub verified: bool,
}

fn page_html(id: usize, total: usize) -> String {
    let next1 = (id + 1) % total;
    let next2 = (id + 7) % total;
    let next3 = (id + 13) % total;
    format!(
        r#"<!doctype html><html lang="en"><head>
<title>Vitna Docs Page {id}</title>
<meta name="description" content="Benchmark page {id} for local Rust crawl throughput.">
</head><body>
<nav><a href="/">Home</a><a href="/pricing">Pricing</a></nav>
<div class="cookie-banner">Accept all cookies</div>
<main>
  <h1>Module {id}: Deterministic Extraction</h1>
  <p>Page {id} documents the Vitna Local crawl pipeline, including HTML cleaning, Markdown conversion, SHA-256 attestation, and link extraction across {total} linked documents.</p>
  <table><tr><th>Metric</th><th>Value</th></tr><tr><td>Page ID</td><td>{id}</td></tr><tr><td>Batch</td><td>{total}</td></tr></table>
  <pre data-language="rust"><code>let page_id = {id};</code></pre>
  <ul>
    <li><a href="/docs/page-{next1}">Next module {next1}</a></li>
    <li><a href="/docs/page-{next2}">Related module {next2}</a></li>
    <li><a href="/docs/page-{next3}">Cross reference {next3}</a></li>
  </ul>
</main>
<footer>Copyright 2026 Vitna</footer>
</body></html>"#
    )
}

pub async fn run_bench(pages: usize, concurrency: usize) -> Result<BenchReport, String> {
    let total = pages.clamp(1, 2_000);
    let conc = concurrency.clamp(1, 64);
    let idle = mem::current_memory();

    let app = Router::new()
        .route(
            "/docs/page-0",
            get(move || async move {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    page_html(0, total),
                )
            }),
        )
        .route(
            "/docs/page-{id}",
            get(move |Path(id): Path<usize>| async move {
                let bounded = id % total;
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    page_html(bounded, total),
                )
            }),
        )
        .route(
            "/robots.txt",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain")],
                    "User-agent: *\nAllow: /\n",
                )
            }),
        )
        .route("/sitemap.xml", get(|| async { axum::http::StatusCode::NOT_FOUND }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bench bind failed: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let engine = Arc::new(Engine::new(EngineConfig {
        policy: NetworkPolicy::AllowPrivate,
        user_agent: None,
        browser: BrowserMode::Never,
        cloud: CloudConfig {
            enabled: false,
            base_url: String::new(),
            api_key: None,
        },
        ocr: None,
    })?);

    // Warmup one single request to initialize TLS/allocator pools outside timed window.
    let seed_url = format!("http://{addr}/docs/page-0");
    let _ = engine.scrape(&seed_url, &ScrapeOptions::default()).await;

    let opts = CrawlOptions {
        limit: total,
        max_pages: Some(total),
        max_concurrency: Some(conc),
        crawl_entire_domain: true,
        include_paths: vec!["^/docs/page-".into()],
        sitemap: "skip".into(),
        ignore_robots_txt: true,
        scrape_options: ScrapeOptions {
            only_main_content: true,
            ..Default::default()
        },
        ..Default::default()
    };

    let started = Instant::now();
    let outcome = crawl::crawl(engine, &seed_url, &opts, |_| {})
        .await
        .map_err(|e| e.message)?;
    let elapsed = started.elapsed();

    server.abort();

    let after = mem::current_memory();
    let wall_ms = elapsed.as_secs_f64() * 1000.0;
    let pages_per_sec = if wall_ms > 0.0 {
        outcome.pages.len() as f64 / (wall_ms / 1000.0)
    } else {
        0.0
    };
    let mut total_markdown_bytes = 0usize;
    let mut all_verified = outcome.pages.len() == total && outcome.errors.is_empty();
    for p in &outcome.pages {
        let md = p.get("markdown").and_then(|v| v.as_str()).unwrap_or("");
        let digest = p.get("contentSha256").and_then(|v| v.as_str()).unwrap_or("");
        total_markdown_bytes += md.len();
        if !md.contains("Deterministic Extraction")
            || md.contains("Accept all cookies")
            || md.contains("Copyright 2026 Vitna")
            || !digest.starts_with("sha256:")
        {
            all_verified = false;
        }
    }

    Ok(BenchReport {
        pages_requested: total,
        pages_crawled: outcome.pages.len(),
        errors: outcome.errors.len(),
        concurrency: conc,
        wall_ms: (wall_ms * 100.0).round() / 100.0,
        pages_per_sec: (pages_per_sec * 10.0).round() / 10.0,
        idle_rss_mib: (idle.rss_mib() * 100.0).round() / 100.0,
        peak_rss_mib: (after.peak_rss_mib() * 100.0).round() / 100.0,
        total_markdown_bytes,
        verified: all_verified,
    })
}
