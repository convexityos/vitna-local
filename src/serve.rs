//! `vitna-local serve`: serves Vitna Web API v1 routes locally on localhost:8790
//! with zero API key needed on loopback, Host header DNS-rebinding protection,
//! in-memory or optional WAL-journaled SQLite (`--db`) async crawl jobs, and
//! optional cloud proxy forwarding to web.vitna.ai for hosted-only endpoints
//! (/v1/search, /v1/sources, /v1/verify, etc.).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use futures::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::crawl::{self, CrawlOptions, MapOptions};
use crate::diff;
use crate::extract::{self, ExtractOptions};
use crate::mem;
use crate::scrape::{CloudConfig, Engine, ScrapeOptions};
use crate::store::JobStore;

const JOB_TTL: Duration = Duration::from_secs(60 * 60);

struct Job {
    id: String,
    url: String,
    status: &'static str,
    created_at: String,
    updated_at: String,
    pages: Vec<Value>,
    page_count: usize,
    errors: Vec<Value>,
    robots_blocked: Vec<String>,
    created_inst: Instant,
    task: Option<tokio::task::AbortHandle>,
}

type Jobs = Arc<Mutex<HashMap<String, Arc<Mutex<Job>>>>>;

pub struct ServeConfig {
    pub addr: SocketAddr,
    pub token: Option<String>,
    pub allowed_hosts: Vec<String>,
    pub cloud: CloudConfig,
    pub db_path: Option<PathBuf>,
}

struct AppState {
    engine: Arc<Engine>,
    token: Option<String>,
    allowed_hosts: Vec<String>,
    cloud: CloudConfig,
    cloud_client: reqwest::Client,
    jobs: Jobs,
    store: Option<Arc<JobStore>>,
}

fn error_response(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message.into(),
            }
        })),
    )
        .into_response()
}

fn host_without_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
}

fn host_allowed(host: &str, extra: &[String]) -> bool {
    let h = host_without_port(host).to_ascii_lowercase();
    h == "localhost"
        || h == "127.0.0.1"
        || h == "::1"
        || extra.iter().any(|e| e.eq_ignore_ascii_case(&h))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn gate(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !host_allowed(host, &state.allowed_hosts) {
        return error_response(
            StatusCode::FORBIDDEN,
            "host_not_allowed",
            "Vitna Local only answers requests addressed to this host. Pass --allowed-host to allow additional names.",
        );
    }
    if let Some(ref expected) = state.token {
        let presented = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
            .unwrap_or("");
        if !constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
            return error_response(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Missing or invalid Bearer token.",
            );
        }
    }
    next.run(req).await
}

fn prune_expired_jobs(jobs: &Jobs) {
    if let Ok(mut map) = jobs.lock() {
        let now = Instant::now();
        map.retain(|_, j| {
            j.lock()
                .map(|guard| now.duration_since(guard.created_inst) < JOB_TTL)
                .unwrap_or(false)
        });
    }
}

async fn healthz() -> impl IntoResponse {
    let m = mem::current_memory();
    Json(json!({
        "ok": true,
        "service": "vitna-local",
        "version": env!("CARGO_PKG_VERSION"),
        "rssMiB": (m.rss_mib() * 100.0).round() / 100.0,
    }))
}

async fn status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let m = mem::current_memory();
    let durable = state.store.is_some();
    let local_ocr = state.engine.has_ocr();
    Json(json!({
        "service": "vitna-local",
        "version": env!("CARGO_PKG_VERSION"),
        "mode": "local",
        "storage": if durable { "sqlite" } else { "memory" },
        "browserAvailable": state.engine.has_browser(),
        "browserSlots": state.engine.browser_slots(),
        "ocrAvailable": local_ocr,
        "cloudEnabled": state.cloud.enabled,
        "capabilities": {
            "read": true,
            "scrape": true,
            "batch": true,
            "map": true,
            "crawl": true,
            "extract": true,
            "diff": true,
            "piiRedaction": true,
            "injectionGuard": true,
            "pdfAndOffice": true,
            "localOcr": local_ocr,
            "durableJobs": durable,
            "cloudProxy": state.cloud.enabled,
        },
        "memory": {
            "rssMiB": (m.rss_mib() * 100.0).round() / 100.0,
            "peakRssMiB": (m.peak_rss_mib() * 100.0).round() / 100.0,
        }
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadBody {
    url: String,
    #[serde(flatten)]
    opts: ScrapeOptions,
}

async fn handle_read(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ReadBody>,
) -> Response {
    match state.engine.scrape(&body.url, &body.opts).await {
        Ok(doc) => (StatusCode::OK, Json(doc)).into_response(),
        Err(e) => error_response(
            StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            e.code,
            e.message,
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchBody {
    urls: Vec<String>,
    #[serde(default)]
    max_concurrency: Option<usize>,
    #[serde(flatten)]
    opts: ScrapeOptions,
}

async fn handle_batch(
    State(state): State<Arc<AppState>>,
    Json(body): Json<BatchBody>,
) -> Response {
    if body.urls.is_empty() || body.urls.len() > 100 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "urls must contain 1 to 100 URLs.",
        );
    }
    let concurrency = body.max_concurrency.unwrap_or(8).clamp(1, 64);
    let opts = Arc::new(body.opts);
    let results: Vec<(String, Result<Value, crate::scrape::ScrapeError>)> =
        stream::iter(body.urls)
            .map(|u| {
                let engine = state.engine.clone();
                let opts = opts.clone();
                async move {
                    let res = engine.scrape(&u, &opts).await;
                    (u, res)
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
    let total = pages.len() + errors.len();
    Json(json!({
        "pages": pages,
        "errors": errors,
        "counts": {
            "total": total,
            "completed": pages.len(),
            "failed": errors.len(),
        },
        "source": "vitna-local",
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MapBody {
    url: String,
    #[serde(flatten)]
    opts: MapOptions,
}

async fn handle_map(
    State(state): State<Arc<AppState>>,
    Json(body): Json<MapBody>,
) -> Response {
    match crawl::map(state.engine.clone(), &body.url, &body.opts).await {
        Ok(urls) => Json(json!({
            "url": body.url,
            "urls": urls,
            "truncated": false,
            "source": "vitna-local",
        }))
        .into_response(),
        Err(e) => error_response(
            StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            e.code,
            e.message,
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CrawlBody {
    url: String,
    #[serde(flatten)]
    opts: CrawlOptions,
}

async fn handle_crawl_start(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CrawlBody>,
) -> Response {
    if state.store.is_none() {
        prune_expired_jobs(&state.jobs);
    }
    if let Err(e) = crate::scrape::parse_url(&body.url) {
        return error_response(StatusCode::BAD_REQUEST, e.code, e.message);
    }

    let id = uuid::Uuid::new_v4().to_string();
    let now_iso = Utc::now().to_rfc3339();
    if let Some(ref store) = state.store {
        if let Err(e) = store.insert_job(&id, &body.url, "running", &now_iso, &now_iso) {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "storage_error", e);
        }
    }

    let job = Arc::new(Mutex::new(Job {
        id: id.clone(),
        url: body.url.clone(),
        status: "running",
        created_at: now_iso.clone(),
        updated_at: now_iso.clone(),
        pages: Vec::new(),
        page_count: 0,
        errors: Vec::new(),
        robots_blocked: Vec::new(),
        created_inst: Instant::now(),
        task: None,
    }));

    let job_for_task = job.clone();
    let jobs_map = state.jobs.clone();
    let store_for_task = state.store.clone();
    let job_id_for_task = id.clone();
    let engine = state.engine.clone();
    let start_url = body.url.clone();
    let opts = body.opts.clone();
    let handle = tokio::spawn(async move {
        let res = crawl::crawl(engine, &start_url, &opts, |doc| {
            let ts = Utc::now().to_rfc3339();
            let seq = if let Ok(mut g) = job_for_task.lock() {
                let seq = g.page_count;
                g.page_count += 1;
                if store_for_task.is_none() {
                    g.pages.push(doc.clone());
                }
                g.updated_at = ts.clone();
                seq
            } else {
                return;
            };
            if let Some(ref store) = store_for_task {
                let _ = store.append_page(&job_id_for_task, seq, doc, &ts);
            }
        })
        .await;

        let final_update = if let Ok(mut g) = job_for_task.lock() {
            let update = if g.status != "cancelled" {
                match res {
                    Ok(outcome) => {
                        g.errors = outcome.errors;
                        g.robots_blocked = outcome.robots_blocked;
                        g.status = if g.page_count == 0 && !g.errors.is_empty() {
                            "failed"
                        } else {
                            "completed"
                        };
                    }
                    Err(e) => {
                        g.errors.push(json!({
                            "url": start_url,
                            "code": e.code,
                            "error": e.message,
                        }));
                        g.status = "failed";
                    }
                }
                g.updated_at = Utc::now().to_rfc3339();
                Some((
                    g.status,
                    g.errors.clone(),
                    g.robots_blocked.clone(),
                    g.updated_at.clone(),
                ))
            } else {
                None
            };
            g.task = None;
            update
        } else {
            None
        };

        if let Some(ref store) = store_for_task {
            if let Some((status, errors, robots_blocked, updated_at)) = final_update {
                let _ = store.finish_job(
                    &job_id_for_task,
                    status,
                    &errors,
                    &robots_blocked,
                    &updated_at,
                );
            }
            if let Ok(mut map) = jobs_map.lock() {
                map.remove(&job_id_for_task);
            }
        }
    });

    if let Ok(mut g) = job.lock() {
        g.task = Some(handle.abort_handle());
    }
    if let Ok(mut map) = state.jobs.lock() {
        map.insert(id.clone(), job);
    }

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "id": id,
            "kind": "crawl",
            "status": "running",
            "url": body.url,
            "createdAt": now_iso,
            "updatedAt": now_iso,
            "pages": [],
            "errors": [],
            "counts": { "attempted": 0, "completed": 0, "failed": 0 },
            "source": "vitna-local",
        })),
    )
        .into_response()
}

fn filter_page_content(page: &Value, include_content: bool) -> Value {
    if include_content {
        page.clone()
    } else {
        let mut m = page.as_object().cloned().unwrap_or_default();
        m.remove("content");
        m.remove("markdown");
        m.remove("html");
        m.remove("rawHtml");
        Value::Object(m)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobQuery {
    offset: Option<usize>,
    limit: Option<usize>,
    include_content: Option<bool>,
}

async fn handle_job_get(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<JobQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let include_content = q.include_content.unwrap_or(true);

    if let Some(ref store) = state.store {
        let requested_offset = q.offset.unwrap_or(0);
        let stored = match store.get_job_slice(&id, requested_offset, limit) {
            Ok(Some(s)) => s,
            Ok(None) => {
                return error_response(
                    StatusCode::NOT_FOUND,
                    "crawl_not_found",
                    "Crawl job not found.",
                );
            }
            Err(e) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "storage_error", e);
            }
        };
        let offset = requested_offset.min(stored.total_pages);
        let slice: Vec<Value> = stored
            .pages
            .iter()
            .map(|p| filter_page_content(p, include_content))
            .collect();
        let end = offset + slice.len();
        let next_offset = if end < stored.total_pages {
            Some(end)
        } else {
            None
        };
        return Json(json!({
            "id": stored.id,
            "kind": "crawl",
            "status": stored.status,
            "url": stored.url,
            "createdAt": stored.created_at,
            "updatedAt": stored.updated_at,
            "pages": slice,
            "errors": stored.errors,
            "counts": {
                "completed": stored.total_pages,
                "failed": stored.errors.len(),
            },
            "discovery": {
                "robotsBlocked": stored.robots_blocked.len(),
                "robotsBlockedUrls": stored.robots_blocked,
            },
            "pagination": {
                "offset": offset,
                "limit": limit,
                "total": stored.total_pages,
                "nextOffset": next_offset,
            },
            "source": "vitna-local",
        }))
        .into_response();
    }

    prune_expired_jobs(&state.jobs);
    let job = state
        .jobs
        .lock()
        .ok()
        .and_then(|map| map.get(&id).cloned());
    let Some(job) = job else {
        return error_response(StatusCode::NOT_FOUND, "crawl_not_found", "Crawl job not found.");
    };
    let g = job.lock().unwrap();
    let offset = q.offset.unwrap_or(0).min(g.pages.len());
    let end = (offset + limit).min(g.pages.len());
    let slice: Vec<Value> = g.pages[offset..end]
        .iter()
        .map(|p| filter_page_content(p, include_content))
        .collect();
    let next_offset = if end < g.pages.len() { Some(end) } else { None };
    Json(json!({
        "id": g.id,
        "kind": "crawl",
        "status": g.status,
        "url": g.url,
        "createdAt": g.created_at,
        "updatedAt": g.updated_at,
        "pages": slice,
        "errors": g.errors,
        "counts": {
            "completed": g.pages.len(),
            "failed": g.errors.len(),
        },
        "discovery": {
            "robotsBlocked": g.robots_blocked.len(),
            "robotsBlockedUrls": g.robots_blocked,
        },
        "pagination": {
            "offset": offset,
            "limit": limit,
            "total": g.pages.len(),
            "nextOffset": next_offset,
        },
        "source": "vitna-local",
    }))
    .into_response()
}

async fn handle_job_cancel(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let job = state
        .jobs
        .lock()
        .ok()
        .and_then(|map| map.get(&id).cloned());
    let now_iso = Utc::now().to_rfc3339();

    if let Some(ref store) = state.store {
        if let Some(ref live) = job {
            if let Ok(mut g) = live.lock() {
                if let Some(handle) = g.task.take() {
                    handle.abort();
                }
                if g.status == "running" {
                    g.status = "cancelled";
                    g.updated_at = now_iso.clone();
                }
            }
            if let Ok(mut map) = state.jobs.lock() {
                map.remove(&id);
            }
        }
        return match store.cancel_job(&id, &now_iso) {
            Ok(Some(res)) => Json(json!({
                "id": res.id,
                "status": res.status,
                "pages": res.pages,
                "errors": res.errors,
            }))
            .into_response(),
            Ok(None) => error_response(
                StatusCode::NOT_FOUND,
                "crawl_not_found",
                "Crawl job not found.",
            ),
            Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "storage_error", e),
        };
    }

    let Some(job) = job else {
        return error_response(StatusCode::NOT_FOUND, "crawl_not_found", "Crawl job not found.");
    };
    let mut g = job.lock().unwrap();
    if let Some(handle) = g.task.take() {
        handle.abort();
    }
    if g.status == "running" {
        g.status = "cancelled";
        g.updated_at = now_iso;
    }
    Json(json!({
        "id": g.id,
        "status": g.status,
        "pages": g.pages,
        "errors": g.errors,
    }))
    .into_response()
}

async fn proxy_cloud(
    State(state): State<Arc<AppState>>,
    req: Request,
) -> Response {
    if !state.cloud.enabled {
        return error_response(
            StatusCode::NOT_IMPLEMENTED,
            "cloud_disabled",
            "This route requires Vitna Cloud. Set VITNA_CLOUD=auto and VITNA_API_KEY to forward hosted routes to web.vitna.ai.",
        );
    }
    let Some(ref api_key) = state.cloud.api_key else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "missing_cloud_key",
            "Set VITNA_API_KEY to forward hosted routes to web.vitna.ai.",
        );
    };
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let target = format!("{}{}", state.cloud.base_url, path_and_query);
    let method = req.method().clone();
    let body_bytes: Bytes = match axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "Request body exceeds 16 MiB.",
            );
        }
    };
    let mut builder = state
        .cloud_client
        .request(method, target)
        .bearer_auth(api_key)
        .header(header::CONTENT_TYPE, "application/json");
    if !body_bytes.is_empty() {
        builder = builder.body(body_bytes);
    }
    match builder.send().await {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            let bytes = resp.bytes().await.unwrap_or_default();
            (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response()
        }
        Err(e) => error_response(
            StatusCode::BAD_GATEWAY,
            "cloud_unreachable",
            format!("Could not reach Vitna Cloud: {e}"),
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtractBody {
    url: String,
    #[serde(default)]
    extract: ExtractOptions,
    #[serde(default)]
    selectors: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    schema: Option<Value>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    include_tables: Option<bool>,
    #[serde(default)]
    llm: Option<extract::LlmConfig>,
    #[serde(flatten)]
    scrape_opts: ScrapeOptions,
}

async fn handle_extract(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ExtractBody>,
) -> Response {
    let mut eopts = body.extract;
    if let Some(sels) = body.selectors {
        eopts.selectors.extend(sels);
    }
    if body.schema.is_some() {
        eopts.schema = body.schema;
    }
    if body.prompt.is_some() {
        eopts.prompt = body.prompt;
    }
    if let Some(t) = body.include_tables {
        eopts.include_tables = t;
    }
    if body.llm.is_some() {
        eopts.llm = body.llm;
    }
    match state
        .engine
        .fetch_html_and_markdown(&body.url, &body.scrape_opts)
        .await
    {
        Ok((final_url, raw_html, md)) => {
            match extract::extract_with_optional_llm(&final_url, &raw_html, &md, &eopts).await {
                Ok(res) => (StatusCode::OK, Json(res)).into_response(),
                Err(msg) => error_response(StatusCode::BAD_REQUEST, "extract_failed", msg),
            }
        }
        Err(e) => error_response(
            StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            e.code,
            e.message,
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiffBody {
    #[serde(default)]
    before: Option<String>,
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    before_url: Option<String>,
    #[serde(default)]
    after_url: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    previous_markdown: Option<String>,
    #[serde(flatten)]
    scrape_opts: ScrapeOptions,
}

async fn handle_diff(
    State(state): State<Arc<AppState>>,
    Json(body): Json<DiffBody>,
) -> Response {
    let (before_text, before_label) = if let Some(b) = body.before.or(body.previous_markdown) {
        (b, "before".to_string())
    } else if let Some(u) = body.before_url {
        match state.engine.scrape(&u, &body.scrape_opts).await {
            Ok(doc) => (
                doc.get("markdown")
                    .or_else(|| doc.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                u,
            ),
            Err(e) => {
                return error_response(
                    StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY),
                    e.code,
                    e.message,
                );
            }
        }
    } else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Provide before/previousMarkdown or beforeUrl.",
        );
    };

    let (after_text, after_label) = if let Some(a) = body.after {
        (a, "after".to_string())
    } else if let Some(u) = body.after_url.or(body.url) {
        match state.engine.scrape(&u, &body.scrape_opts).await {
            Ok(doc) => (
                doc.get("markdown")
                    .or_else(|| doc.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                u,
            ),
            Err(e) => {
                return error_response(
                    StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY),
                    e.code,
                    e.message,
                );
            }
        }
    } else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Provide after, afterUrl, or url.",
        );
    };

    let report = diff::diff_markdown(&before_text, &after_text, &before_label, &after_label);
    (StatusCode::OK, Json(report)).into_response()
}

pub fn try_build_router(engine: Arc<Engine>, cfg: &ServeConfig) -> Result<Router, String> {
    let store = match cfg.db_path {
        Some(ref path) => Some(Arc::new(JobStore::open(path)?)),
        None => None,
    };
    let cloud_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|e| format!("failed creating cloud client: {e}"))?;
    let state = Arc::new(AppState {
        engine,
        token: cfg.token.clone(),
        allowed_hosts: cfg.allowed_hosts.clone(),
        cloud: cfg.cloud.clone(),
        cloud_client,
        jobs: Arc::new(Mutex::new(HashMap::new())),
        store,
    });

    Ok(Router::new()
        .route("/healthz", get(healthz))
        .route("/health", get(healthz))
        .route("/v1/status", get(status))
        .route("/v1/read", post(handle_read))
        .route("/v1/scrape", post(handle_read))
        .route("/v1/batch", post(handle_batch))
        .route("/v1/map", post(handle_map))
        .route("/v1/crawl", post(handle_crawl_start))
        .route("/v1/extract", post(handle_extract))
        .route("/v1/diff", post(handle_diff))
        .route("/v1/jobs/{id}", get(handle_job_get))
        .route("/v1/jobs/{id}", delete(handle_job_cancel))
        .fallback(proxy_cloud)
        .layer(middleware::from_fn_with_state(state.clone(), gate))
        .with_state(state))
}

pub fn build_router(engine: Arc<Engine>, cfg: &ServeConfig) -> Router {
    try_build_router(engine, cfg).expect("failed building vitna-local serve router")
}

pub async fn run(engine: Arc<Engine>, cfg: ServeConfig) -> Result<(), String> {
    if !cfg.addr.ip().is_loopback() && cfg.token.is_none() {
        return Err(
            "Refusing to bind a non-loopback address without --token (or VITNA_LOCAL_TOKEN)."
                .into(),
        );
    }
    let app = try_build_router(engine, &cfg)?;
    let listener = tokio::net::TcpListener::bind(cfg.addr)
        .await
        .map_err(|e| format!("failed to bind {}: {e}", cfg.addr))?;
    if let Some(ref db_path) = cfg.db_path {
        eprintln!(
            "vitna-local: serving Vitna Web API v1 on http://{} (SQLite job store: {})",
            cfg.addr,
            db_path.display()
        );
    } else {
        eprintln!(
            "vitna-local: serving Vitna Web API v1 on http://{}",
            cfg.addr
        );
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|e| format!("server error: {e}"))
}
