pub mod bench;
pub mod browser;
pub mod crawl;
pub mod diff;
pub mod documents;
pub mod extract;
pub mod fetch;
pub mod guard;
pub mod html;
pub mod init;
pub mod mcp;
pub mod mem;
pub mod safety;
pub mod scrape;
pub mod serve;
pub mod store;

#[cfg(test)]
mod integration_tests {
    use std::sync::Arc;

    use axum::http::header;
    use axum::routing::get;
    use axum::Router;
    use serde_json::{json, Value};

    use crate::crawl::{self, CrawlOptions, MapOptions};
    use crate::guard::NetworkPolicy;
    use crate::mcp;
    use crate::safety::{InjectionMode, RedactOption};
    use crate::scrape::{BrowserMode, CloudConfig, Engine, EngineConfig, ScrapeOptions};
    use crate::serve::{self, ServeConfig};

    async fn spawn_fixture_site() -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route(
                "/",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        r#"<!doctype html><html><head><title>Acme Home</title></head><body>
                        <nav><a href="/nav">Nav</a></nav>
                        <main>
                          <h1>Acme Home</h1>
                          <p>Contact help@acme.example for support. Hidden\u200Bmarker.</p>
                          <a href="/docs/start">Start</a>
                          <a href="/secret/admin">Secret</a>
                        </main></body></html>"#,
                    )
                }),
            )
            .route(
                "/docs/start",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        r#"<!doctype html><html><head><title>Docs Start</title></head><body>
                        <main><h1>Docs Start</h1><p>Welcome to docs.</p><a href="/docs/api">API</a></main>
                        </body></html>"#,
                    )
                }),
            )
            .route(
                "/docs/api",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        r#"<!doctype html><html><head><title>API Reference</title></head><body>
                        <main><h1>API Reference</h1><p>Endpoints list.</p></main>
                        </body></html>"#,
                    )
                }),
            )
            .route(
                "/secret/admin",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        r#"<!doctype html><html><body><main><h1>Secret</h1></main></body></html>"#,
                    )
                }),
            )
            .route(
                "/robots.txt",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/plain")],
                        "User-agent: VitnaLocal\nDisallow: /secret\nSitemap: /sitemap.xml\n",
                    )
                }),
            )
            .route(
                "/sitemap.xml",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/xml")],
                        r#"<?xml version="1.0" encoding="UTF-8"?><urlset><url><loc>/docs/api</loc></url></urlset>"#,
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    }

    fn local_engine() -> Arc<Engine> {
        Arc::new(
            Engine::new(EngineConfig {
                policy: NetworkPolicy::AllowPrivate,
                user_agent: None,
                browser: BrowserMode::Never,
                cloud: CloudConfig {
                    enabled: false,
                    base_url: String::new(),
                    api_key: None,
                },
                ocr: None,
            })
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn end_to_end_crawl_robots_redaction_and_injection_strip() {
        let (base, server) = spawn_fixture_site().await;
        let engine = local_engine();

        let opts = CrawlOptions {
            limit: 10,
            crawl_entire_domain: true,
            max_concurrency: Some(4),
            scrape_options: ScrapeOptions {
                only_main_content: true,
                injection: Some(InjectionMode::Strip),
                redact: Some(RedactOption::All(true)),
                ..Default::default()
            },
            ..Default::default()
        };

        let outcome = crawl::crawl(engine.clone(), &format!("{base}/"), &opts, |_| {})
            .await
            .unwrap();

        assert_eq!(outcome.pages.len(), 3);
        assert_eq!(outcome.errors.len(), 1);
        assert_eq!(outcome.errors[0]["code"], "target_http_error");
        assert_eq!(outcome.robots_blocked.len(), 1);
        assert!(outcome.robots_blocked[0].ends_with("/secret/admin"));

        let home = outcome
            .pages
            .iter()
            .find(|p| p["url"].as_str().unwrap().ends_with('/'))
            .unwrap();
        let md = home["markdown"].as_str().unwrap();
        assert!(md.contains("[redacted:email]"));
        assert!(!md.contains("help@acme.example"));
        assert!(home["contentSha256"].as_str().unwrap().starts_with("sha256:"));

        let mapped = crawl::map(engine.clone(), &format!("{base}/"), &MapOptions::default())
            .await
            .unwrap();
        assert!(mapped.iter().any(|u| u.ends_with("/docs/start")));

        server.abort();
    }

    #[tokio::test]
    async fn local_http_serve_and_mcp_jsonrpc_work_end_to_end() {
        let (base, fixture_server) = spawn_fixture_site().await;
        let engine = local_engine();

        // 1. Test MCP JSON-RPC initialize, tools/list, and tools/call read_page & crawl_site.
        let cloud_client = reqwest::Client::new();
        let init = mcp::handle_request(&engine, &cloud_client, json!(1), "initialize", json!({})).await;
        assert_eq!(init["result"]["serverInfo"]["name"], "vitna-local");

        let list = mcp::handle_request(&engine, &cloud_client, json!(2), "tools/list", json!({})).await;
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "read_page",
                "batch_scrape",
                "map_site",
                "crawl_site",
                "extract_page",
                "diff_pages"
            ]
        );

        let read_res = mcp::handle_request(
            &engine,
            &cloud_client,
            json!(3),
            "tools/call",
            json!({
                "name": "read_page",
                "arguments": { "url": format!("{base}/docs/start") }
            }),
        )
        .await;
        assert_eq!(read_res["result"]["isError"], false);
        assert!(read_res["result"]["structuredContent"]["markdown"]
            .as_str()
            .unwrap()
            .contains("# Docs Start"));

        // 2. Test local HTTP serve router (/healthz, /v1/read, /v1/crawl + /v1/jobs/{id}).
        let serve_cfg = ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            token: None,
            allowed_hosts: Vec::new(),
            cloud: CloudConfig {
                enabled: false,
                base_url: String::new(),
                api_key: None,
            },
            db_path: None,
        };
        let router = serve::build_router(engine.clone(), &serve_cfg);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = listener.local_addr().unwrap();
        let api_server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = reqwest::Client::new();
        let health: Value = client
            .get(format!("http://{api_addr}/healthz"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["ok"], true);

        let started: Value = client
            .post(format!("http://{api_addr}/v1/crawl"))
            .json(&json!({
                "url": format!("{base}/"),
                "crawlEntireDomain": true,
                "maxConcurrency": 4,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let job_id = started["id"].as_str().unwrap();

        let mut done = json!({});
        for _ in 0..100 {
            done = client
                .get(format!("http://{api_addr}/v1/jobs/{job_id}"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if done["status"] == "completed" || done["status"] == "failed" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        assert_eq!(done["status"], "completed");
        assert_eq!(done["counts"]["completed"], 3);

        // 3. Test local POST /v1/extract and POST /v1/diff on the live serve router.
        let extracted: Value = client
            .post(format!("http://{api_addr}/v1/extract"))
            .json(&json!({
                "url": format!("{base}/docs/start"),
                "selectors": { "heading": "h1", "next": "main a::attr(href)" }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(extracted["mode"], "deterministic");
        assert_eq!(extracted["data"]["heading"], "Docs Start");
        assert_eq!(extracted["data"]["next"], "/docs/api");

        let diffed: Value = client
            .post(format!("http://{api_addr}/v1/diff"))
            .json(&json!({
                "beforeUrl": format!("{base}/docs/start"),
                "afterUrl": format!("{base}/docs/api")
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(diffed["changed"], true);
        assert!(diffed["stats"]["changedSections"].as_u64().unwrap() >= 1);

        api_server.abort();
        fixture_server.abort();
    }

    #[tokio::test]
    async fn crawl_state_checkpoint_resumes_without_duplicate_fetches() {
        let (base, fixture_server) = spawn_fixture_site().await;
        let engine = local_engine();
        let state_path = std::env::temp_dir()
            .join(format!("vitna-resume-test-{}.jsonl", uuid::Uuid::new_v4()));

        // Phase 1: crawl only 1 page (the seed) with state checkpoint enabled.
        let opts1 = CrawlOptions {
            limit: 1,
            max_pages: Some(1),
            crawl_entire_domain: true,
            max_concurrency: Some(1),
            state_file: Some(state_path.clone()),
            ..Default::default()
        };
        let out1 = crawl::crawl(engine.clone(), &format!("{base}/"), &opts1, |_| {})
            .await
            .unwrap();
        assert_eq!(out1.pages.len(), 1);
        assert_eq!(out1.resumed_skipped, 0);

        // Phase 2: raise limit to 3 using the same state checkpoint; only the 2 remaining pages run.
        let opts2 = CrawlOptions {
            limit: 3,
            max_pages: Some(3),
            crawl_entire_domain: true,
            max_concurrency: Some(2),
            state_file: Some(state_path.clone()),
            ..Default::default()
        };
        let out2 = crawl::crawl(engine.clone(), &format!("{base}/"), &opts2, |_| {})
            .await
            .unwrap();
        assert_eq!(out2.resumed_skipped, 1);
        assert_eq!(out2.pages.len(), 2);
        let urls2: Vec<&str> = out2
            .pages
            .iter()
            .filter_map(|p| p["url"].as_str())
            .collect();
        assert!(!urls2.contains(&format!("{base}/").as_str()));

        let _ = std::fs::remove_file(&state_path);
        fixture_server.abort();
    }

    #[tokio::test]
    async fn bench_100_pages_completes_and_verifies() {
        let rep = crate::bench::run_bench(100, 16).await.unwrap();
        assert_eq!(rep.pages_crawled, 100);
        assert_eq!(rep.errors, 0);
        assert!(rep.verified);
    }

    #[tokio::test]
    async fn serve_sqlite_db_persists_jobs_across_server_restart() {
        let (base, fixture_server) = spawn_fixture_site().await;
        let db_path = std::env::temp_dir().join(format!(
            "vitna-serve-restart-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));

        let client = reqwest::Client::new();
        let (job_id, created_at, updated_at) = {
            let engine = local_engine();
            let serve_cfg = ServeConfig {
                addr: "127.0.0.1:0".parse().unwrap(),
                token: None,
                allowed_hosts: Vec::new(),
                cloud: CloudConfig {
                    enabled: false,
                    base_url: String::new(),
                    api_key: None,
                },
                db_path: Some(db_path.clone()),
            };
            let router = serve::try_build_router(engine, &serve_cfg).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api_addr = listener.local_addr().unwrap();
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let api_server = tokio::spawn(async move {
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });

            let st: Value = client
                .get(format!("http://{api_addr}/v1/status"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(st["storage"], "sqlite");
            assert_eq!(st["capabilities"]["durableJobs"], true);

            let started: Value = client
                .post(format!("http://{api_addr}/v1/crawl"))
                .json(&json!({
                    "url": format!("{base}/"),
                    "crawlEntireDomain": true,
                    "maxConcurrency": 4,
                }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let job_id = started["id"].as_str().unwrap().to_string();

            let mut done = json!({});
            for _ in 0..100 {
                done = client
                    .get(format!("http://{api_addr}/v1/jobs/{job_id}"))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if done["status"] == "completed" || done["status"] == "failed" {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
            assert_eq!(done["status"], "completed");
            assert_eq!(done["counts"]["completed"], 3);
            let created_at = done["createdAt"].as_str().unwrap().to_string();
            let updated_at = done["updatedAt"].as_str().unwrap().to_string();

            // Gracefully stop server instance #1 and drop its state completely.
            let _ = shutdown_tx.send(());
            let _ = api_server.await;
            (job_id, created_at, updated_at)
        };

        // Start a brand-new server instance #2 against the same SQLite DB path.
        {
            let engine2 = local_engine();
            let serve_cfg2 = ServeConfig {
                addr: "127.0.0.1:0".parse().unwrap(),
                token: None,
                allowed_hosts: Vec::new(),
                cloud: CloudConfig {
                    enabled: false,
                    base_url: String::new(),
                    api_key: None,
                },
                db_path: Some(db_path.clone()),
            };
            let router2 = serve::try_build_router(engine2, &serve_cfg2).unwrap();
            let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api_addr2 = listener2.local_addr().unwrap();
            let (shutdown_tx2, shutdown_rx2) = tokio::sync::oneshot::channel::<()>();
            let api_server2 = tokio::spawn(async move {
                let _ = axum::serve(listener2, router2)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx2.await;
                    })
                    .await;
            });

            // Read the pre-restart job cleanly from the new server instance.
            let restored: Value = client
                .get(format!("http://{api_addr2}/v1/jobs/{job_id}"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(restored["id"], job_id);
            assert_eq!(restored["status"], "completed");
            assert_eq!(restored["createdAt"], created_at);
            assert_eq!(restored["updatedAt"], updated_at);
            assert_eq!(restored["counts"]["completed"], 3);
            assert_eq!(restored["counts"]["failed"], 1);
            assert_eq!(restored["discovery"]["robotsBlocked"], 1);
            assert_eq!(restored["pages"].as_array().unwrap().len(), 3);

            // Verify SQLite pagination and includeContent=false after restart.
            let paged: Value = client
                .get(format!(
                    "http://{api_addr2}/v1/jobs/{job_id}?offset=1&limit=1&includeContent=false"
                ))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(paged["pages"].as_array().unwrap().len(), 1);
            assert!(paged["pages"][0].get("markdown").is_none());
            assert_eq!(paged["pagination"]["offset"], 1);
            assert_eq!(paged["pagination"]["total"], 3);
            assert_eq!(paged["pagination"]["nextOffset"], 2);

            let _ = shutdown_tx2.send(());
            let _ = api_server2.await;
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}-wal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", db_path.display()));
        fixture_server.abort();
    }

    #[tokio::test]
    async fn serve_and_scrape_local_ocr_bridge_end_to_end() {
        let scanned_pdf = Arc::new(crate::documents::test_helpers::build_test_pdf(&[None, None]));
        let digital_pdf = Arc::new(crate::documents::test_helpers::build_test_pdf(&[Some(
            "Quarterly Revenue Summary",
        )]));

        let scanned_clone = scanned_pdf.clone();
        let digital_clone = digital_pdf.clone();
        let pdf_app = Router::new()
            .route(
                "/scanned.pdf",
                get(move || {
                    let bytes = scanned_clone.clone();
                    async move {
                        (
                            [(header::CONTENT_TYPE, "application/pdf")],
                            bytes.as_ref().clone(),
                        )
                    }
                }),
            )
            .route(
                "/digital.pdf",
                get(move || {
                    let bytes = digital_clone.clone();
                    async move {
                        (
                            [(header::CONTENT_TYPE, "application/pdf")],
                            bytes.as_ref().clone(),
                        )
                    }
                }),
            );

        let pdf_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pdf_addr = pdf_listener.local_addr().unwrap();
        let pdf_server = tokio::spawn(async move {
            let _ = axum::serve(pdf_listener, pdf_app).await;
        });

        // 1. Scanned PDF via serve /v1/read with --ocr-cmd enabled.
        let ocr_ok = crate::documents::OcrConfig::new(
            crate::documents::test_helpers::mock_ocr_ok_bin(),
            10_000,
            10,
        )
        .unwrap();
        let engine_ok = Arc::new(
            Engine::new(EngineConfig {
                policy: NetworkPolicy::AllowPrivate,
                user_agent: None,
                browser: BrowserMode::Never,
                cloud: CloudConfig {
                    enabled: false,
                    base_url: String::new(),
                    api_key: None,
                },
                ocr: Some(ocr_ok),
            })
            .unwrap(),
        );
        let serve_cfg = ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            token: None,
            allowed_hosts: Vec::new(),
            cloud: CloudConfig {
                enabled: false,
                base_url: String::new(),
                api_key: None,
            },
            db_path: None,
        };
        let router = serve::try_build_router(engine_ok, &serve_cfg).unwrap();
        let api_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_server = tokio::spawn(async move {
            let _ = axum::serve(api_listener, router).await;
        });

        let client = reqwest::Client::new();
        let st: Value = client
            .get(format!("http://{api_addr}/v1/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["ocrAvailable"], true);
        assert_eq!(st["capabilities"]["localOcr"], true);

        let scanned_resp: Value = client
            .post(format!("http://{api_addr}/v1/read"))
            .json(&json!({ "url": format!("http://{pdf_addr}/scanned.pdf") }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(scanned_resp["ocr"]["used"], true);
        assert_eq!(scanned_resp["ocr"]["engine"], "mock-tesseract");
        assert_eq!(scanned_resp["ocr"]["pages"], 2);
        assert_eq!(scanned_resp["metadata"]["pagesNeedingOcr"], 0);
        assert!(scanned_resp["markdown"]
            .as_str()
            .unwrap()
            .contains("OCR extracted page 1"));
        assert!(scanned_resp["markdown"]
            .as_str()
            .unwrap()
            .contains("OCR extracted page 2"));

        api_server.abort();

        // 2. Digital PDF skips --ocr-cmd (pointing at failing helper proves it is never called).
        let ocr_fail = crate::documents::OcrConfig::new(
            crate::documents::test_helpers::mock_ocr_fail_bin(),
            10_000,
            10,
        )
        .unwrap();
        let engine_digital = Engine::new(EngineConfig {
            policy: NetworkPolicy::AllowPrivate,
            user_agent: None,
            browser: BrowserMode::Never,
            cloud: CloudConfig {
                enabled: false,
                base_url: String::new(),
                api_key: None,
            },
            ocr: Some(ocr_fail),
        })
        .unwrap();
        let digital_doc = engine_digital
            .scrape(
                &format!("http://{pdf_addr}/digital.pdf"),
                &ScrapeOptions::default(),
            )
            .await
            .unwrap();
        assert!(digital_doc["markdown"]
            .as_str()
            .unwrap()
            .contains("Quarterly Revenue Summary"));
        assert!(digital_doc.get("ocr").is_none());
        assert_eq!(digital_doc["metadata"]["pagesNeedingOcr"], 0);

        // 3. Slow --ocr-cmd fails cleanly with 504 ocr_timeout.
        let ocr_slow = crate::documents::OcrConfig::new(
            crate::documents::test_helpers::mock_ocr_slow_bin(),
            200,
            5,
        )
        .unwrap();
        let engine_slow = Engine::new(EngineConfig {
            policy: NetworkPolicy::AllowPrivate,
            user_agent: None,
            browser: BrowserMode::Never,
            cloud: CloudConfig {
                enabled: false,
                base_url: String::new(),
                api_key: None,
            },
            ocr: Some(ocr_slow),
        })
        .unwrap();
        let err = engine_slow
            .scrape(
                &format!("http://{pdf_addr}/scanned.pdf"),
                &ScrapeOptions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status, 504);
        assert_eq!(err.code, "ocr_timeout");

        pdf_server.abort();
    }
}
