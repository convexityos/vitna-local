//! Native Rust stdio MCP (Model Context Protocol) JSON-RPC 2.0 server.
//!
//! Runs directly inside the single `vitna-local` binary with zero Node.js or
//! `npx` dependency. Local tools (`read_page`, `batch_scrape`, `map_site`,
//! `crawl_site`) execute on the machine; when `VITNA_CLOUD=auto` and
//! `VITNA_API_KEY` are configured, hosted tools (`search_index`, `verify_claim`,
//! `diff_pages`, `entity_dossier`, `find_sources`, `run_source`) are exposed too.

use std::sync::Arc;

use futures::stream::{self, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::crawl::{self, CrawlOptions, MapOptions};
use crate::diff;
use crate::extract::{self, ExtractOptions};
use crate::scrape::{Engine, ScrapeOptions};

const PROTOCOL_VERSION: &str = "2025-11-25";

pub async fn run_stdio(engine: Arc<Engine>) -> Result<(), String> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();
    let cloud_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(45))
        .build()
        .map_err(|e| format!("cloud client init failed: {e}"))?;

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                write_json_line(&mut stdout, &err).await?;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // JSON-RPC notifications carry no id and expect no reply.
        if id.is_none() {
            continue;
        }
        let id = id.unwrap();

        let response = handle_request(&engine, &cloud_client, id, method, params).await;
        write_json_line(&mut stdout, &response).await?;
    }
    Ok(())
}

async fn write_json_line(
    stdout: &mut tokio::io::Stdout,
    val: &Value,
) -> Result<(), String> {
    let mut line = serde_json::to_string(val).map_err(|e| e.to_string())?;
    line.push('\n');
    stdout
        .write_all(line.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stdout.flush().await.map_err(|e| e.to_string())
}

pub async fn handle_request(
    engine: &Arc<Engine>,
    cloud_client: &reqwest::Client,
    id: Value,
    method: &str,
    params: Value,
) -> Value {
    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": requested,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "vitna-local",
                        "title": "Vitna Local Web & Crawl MCP",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": "Local high-speed Rust web reader, crawler, and mapper with deterministic PII redaction and prompt-injection defense. Use read_page, batch_scrape, map_site, and crawl_site locally; configure VITNA_CLOUD=auto and VITNA_API_KEY to enable hosted search_index, verify_claim, diff_pages, entity_dossier, and official data sources.",
                }
            })
        }
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tool_definitions(engine.cloud().enabled) }
        }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let res = call_tool(engine, cloud_client, name, args).await;
            json!({ "jsonrpc": "2.0", "id": id, "result": res })
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        }),
    }
}

pub fn tool_definitions(cloud_enabled: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "read_page",
            "title": "Read a web page or document locally",
            "description": "Fetch and convert a web page, PDF, or Office document (DOCX/XLSX/PPTX) into clean Markdown locally with optional PII redaction, prompt-injection stripping, and lazy Chrome JS rendering.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "URL to fetch and convert." },
                    "format": { "type": "string", "enum": ["markdown", "text", "html", "rawHtml"], "default": "markdown" },
                    "onlyMainContent": { "type": "boolean", "default": true },
                    "includeTags": { "type": "array", "items": { "type": "string" } },
                    "excludeTags": { "type": "array", "items": { "type": "string" } },
                    "maxCharacters": { "type": "integer", "minimum": 1, "maximum": 1000000, "default": 100000 },
                    "injection": { "type": "string", "enum": ["scan", "strip"] },
                    "redact": { "description": "true to redact all PII kinds or an array of email, phone, card, iban, ssn, ip." }
                },
                "required": ["url"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "batch_scrape",
            "title": "Scrape multiple URLs in parallel locally",
            "description": "Fetch and convert up to 100 URLs concurrently in Rust with per-URL error isolation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "urls": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 100 },
                    "maxConcurrency": { "type": "integer", "minimum": 1, "maximum": 64, "default": 8 },
                    "format": { "type": "string", "enum": ["markdown", "text", "html"], "default": "markdown" },
                    "onlyMainContent": { "type": "boolean", "default": true },
                    "injection": { "type": "string", "enum": ["scan", "strip"] },
                    "redact": {}
                },
                "required": ["urls"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "map_site",
            "title": "Map URLs on a website locally",
            "description": "List URLs on a website from its XML sitemaps and start page links.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "search": { "type": "string", "description": "Optional substring filter on returned URLs." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 10000, "default": 1000 },
                    "includeSubdomains": { "type": "boolean", "default": false },
                    "sitemap": { "type": "string", "enum": ["include", "skip", "only"], "default": "include" },
                    "ignoreRobotsTxt": { "type": "boolean", "default": false }
                },
                "required": ["url"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "crawl_site",
            "title": "Crawl a website in parallel locally",
            "description": "Crawl a website concurrently in Rust, returning cleaned Markdown pages with links, robots.txt enforcement, regex path filtering, and optional PII redaction / prompt-injection defense.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 50 },
                    "maxDepth": { "type": "integer", "minimum": 0, "maximum": 20 },
                    "maxConcurrency": { "type": "integer", "minimum": 1, "maximum": 64, "default": 8 },
                    "includePaths": { "type": "array", "items": { "type": "string" } },
                    "excludePaths": { "type": "array", "items": { "type": "string" } },
                    "pathMatch": { "type": "string", "enum": ["regex", "substring"], "default": "regex" },
                    "crawlEntireDomain": { "type": "boolean", "default": false },
                    "allowSubdomains": { "type": "boolean", "default": false },
                    "sitemap": { "type": "string", "enum": ["include", "skip", "only"], "default": "include" },
                    "ignoreRobotsTxt": { "type": "boolean", "default": false },
                    "delayMs": { "type": "integer", "minimum": 0, "maximum": 30000 },
                    "injection": { "type": "string", "enum": ["scan", "strip"] },
                    "redact": {}
                },
                "required": ["url"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "extract_page",
            "title": "Extract structured data from a web page locally",
            "description": "Extract CSS selectors, JSON-LD, OpenGraph metadata, HTML tables, or optional BYOK/local LLM JSON Schema fields locally.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "selectors": { "type": "object", "additionalProperties": { "type": "string" } },
                    "schema": { "type": "object" },
                    "prompt": { "type": "string" },
                    "includeTables": { "type": "boolean", "default": true }
                },
                "required": ["url"],
                "additionalProperties": true
            }
        }),
        json!({
            "name": "diff_pages",
            "title": "Structural Markdown diff between two URLs or snapshots locally",
            "description": "Compute deterministic section-level and line-level Markdown diffs with similarity ratio, SHA-256 digests, and unified diff locally.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "before": { "type": "string" },
                    "after": { "type": "string" },
                    "beforeUrl": { "type": "string" },
                    "afterUrl": { "type": "string" }
                },
                "additionalProperties": false
            }
        }),
    ];

    if cloud_enabled {
        tools.extend([
            json!({
                "name": "search_index",
                "title": "Search Vitna vertical and web indexes (Vitna Cloud)",
                "description": "Run hybrid or point-in-time asOf search via Vitna Cloud.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "maxResults": { "type": "integer", "minimum": 1, "maximum": 20, "default": 5 },
                        "asOf": { "type": "string" }
                    },
                    "required": ["query"],
                    "additionalProperties": true
                }
            }),
            json!({
                "name": "verify_claim",
                "title": "Verify a factual claim with SHA-256 provenance (Vitna Cloud)",
                "description": "Deterministically verify a factual claim against live pages via Vitna Cloud.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "claim": { "type": "string" },
                        "urls": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["claim"],
                    "additionalProperties": true
                }
            }),
        ]);
    }

    tools
}

fn ok_tool(body: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string(&body).unwrap_or_default() }],
        "structuredContent": body,
        "isError": false,
    })
}

fn err_tool(code: &str, message: impl Into<String>) -> Value {
    let msg = message.into();
    json!({
        "content": [{ "type": "text", "text": format!("{code}: {msg}") }],
        "structuredContent": { "error": { "code": code, "message": msg } },
        "isError": true,
    })
}

async fn call_tool(
    engine: &Arc<Engine>,
    cloud_client: &reqwest::Client,
    name: &str,
    args: Value,
) -> Value {
    match name {
        "read_page" => {
            let Some(url) = args.get("url").and_then(Value::as_str).map(str::to_string) else {
                return err_tool("invalid_arguments", "url is required.");
            };
            let opts: ScrapeOptions = serde_json::from_value(args).unwrap_or_default();
            match engine.scrape(&url, &opts).await {
                Ok(doc) => ok_tool(doc),
                Err(e) => err_tool(e.code, e.message),
            }
        }
        "batch_scrape" => {
            let urls: Vec<String> = args
                .get("urls")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if urls.is_empty() || urls.len() > 100 {
                return err_tool("invalid_arguments", "urls must contain 1 to 100 URLs.");
            }
            let concurrency = args
                .get("maxConcurrency")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(8)
                .clamp(1, 64);
            let opts = Arc::new(serde_json::from_value::<ScrapeOptions>(args).unwrap_or_default());
            let results: Vec<(String, Result<Value, crate::scrape::ScrapeError>)> =
                stream::iter(urls.into_iter())
                    .map(|u| {
                        let eng = engine.clone();
                        let o = opts.clone();
                        async move {
                            let r = eng.scrape(&u, &o).await;
                            (u, r)
                        }
                    })
                    .buffer_unordered(concurrency)
                    .collect()
                    .await;
            let mut pages = Vec::new();
            let mut errors = Vec::new();
            for (u, res) in results {
                match res {
                    Ok(doc) => pages.push(doc),
                    Err(e) => errors.push(json!({ "url": u, "code": e.code, "error": e.message })),
                }
            }
            ok_tool(json!({
                "pages": pages,
                "errors": errors,
                "counts": { "completed": pages.len(), "failed": errors.len() },
            }))
        }
        "map_site" => {
            let Some(url) = args.get("url").and_then(Value::as_str).map(str::to_string) else {
                return err_tool("invalid_arguments", "url is required.");
            };
            let opts: MapOptions = serde_json::from_value(args).unwrap_or_default();
            match crawl::map(engine.clone(), &url, &opts).await {
                Ok(urls) => ok_tool(json!({ "url": url, "urls": urls })),
                Err(e) => err_tool(e.code, e.message),
            }
        }
        "crawl_site" => {
            let Some(url) = args.get("url").and_then(Value::as_str).map(str::to_string) else {
                return err_tool("invalid_arguments", "url is required.");
            };
            let scrape_opts: ScrapeOptions =
                serde_json::from_value(args.clone()).unwrap_or_default();
            let mut opts: CrawlOptions = serde_json::from_value(args).unwrap_or_default();
            opts.scrape_options = scrape_opts;
            match crawl::crawl(engine.clone(), &url, &opts, |_| {}).await {
                Ok(outcome) => ok_tool(json!({
                    "url": url,
                    "pages": outcome.pages,
                    "errors": outcome.errors,
                    "robotsBlocked": outcome.robots_blocked,
                    "counts": {
                        "completed": outcome.pages.len(),
                        "failed": outcome.errors.len(),
                    }
                })),
                Err(e) => err_tool(e.code, e.message),
            }
        }
        "extract_page" => {
            let Some(url) = args.get("url").and_then(Value::as_str).map(str::to_string) else {
                return err_tool("invalid_arguments", "url is required.");
            };
            let scrape_opts: ScrapeOptions =
                serde_json::from_value(args.clone()).unwrap_or_default();
            let eopts: ExtractOptions = serde_json::from_value(args).unwrap_or_default();
            match engine.fetch_html_and_markdown(&url, &scrape_opts).await {
                Ok((final_url, raw_html, md)) => {
                    match extract::extract_with_optional_llm(&final_url, &raw_html, &md, &eopts).await {
                        Ok(res) => ok_tool(serde_json::to_value(res).unwrap_or_default()),
                        Err(msg) => err_tool("extract_failed", msg),
                    }
                }
                Err(e) => err_tool(e.code, e.message),
            }
        }
        "diff_pages" => {
            let scrape_opts = ScrapeOptions::default();
            let (before_text, before_label) =
                if let Some(b) = args.get("before").and_then(Value::as_str) {
                    (b.to_string(), "before".to_string())
                } else if let Some(u) = args.get("beforeUrl").and_then(Value::as_str) {
                    match engine.scrape(u, &scrape_opts).await {
                        Ok(doc) => (
                            doc.get("markdown")
                                .or_else(|| doc.get("content"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            u.to_string(),
                        ),
                        Err(e) => return err_tool(e.code, e.message),
                    }
                } else {
                    return err_tool("invalid_arguments", "before or beforeUrl is required.");
                };
            let (after_text, after_label) =
                if let Some(a) = args.get("after").and_then(Value::as_str) {
                    (a.to_string(), "after".to_string())
                } else if let Some(u) = args.get("afterUrl").and_then(Value::as_str) {
                    match engine.scrape(u, &scrape_opts).await {
                        Ok(doc) => (
                            doc.get("markdown")
                                .or_else(|| doc.get("content"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            u.to_string(),
                        ),
                        Err(e) => return err_tool(e.code, e.message),
                    }
                } else {
                    return err_tool("invalid_arguments", "after or afterUrl is required.");
                };
            let rep = diff::diff_markdown(&before_text, &after_text, &before_label, &after_label);
            ok_tool(serde_json::to_value(rep).unwrap_or_default())
        }
        "search_index" | "verify_claim" => {
            if !engine.cloud().enabled {
                return err_tool(
                    "cloud_disabled",
                    "Set VITNA_CLOUD=auto and VITNA_API_KEY to use Vitna Cloud tools.",
                );
            }
            let route = match name {
                "search_index" => "/v1/search",
                _ => "/v1/verify",
            };
            let Some(api_key) = engine.cloud().api_key.as_deref() else {
                return err_tool("missing_cloud_key", "VITNA_API_KEY is not set.");
            };
            match cloud_client
                .post(format!("{}{route}", engine.cloud().base_url))
                .bearer_auth(api_key)
                .json(&args)
                .send()
                .await
            {
                Ok(resp) => {
                    let ok = resp.status().is_success();
                    let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
                    if ok {
                        ok_tool(body)
                    } else {
                        err_tool("cloud_error", body.to_string())
                    }
                }
                Err(e) => err_tool("cloud_unreachable", e.to_string()),
            }
        }
        other => err_tool("unknown_tool", format!("Unknown tool: {other}")),
    }
}
