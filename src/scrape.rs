//! Core single-URL scrape/read engine uniting pooled HTTP/2 fetch, binary
//! document extraction (PDF/DOCX/XLSX/PPTX), HTML-to-Markdown conversion,
//! optional lazy Chrome JS rendering, Vitna safety transforms (PII redaction,
//! prompt-injection defense, SHA-256 attestation), and optional Vitna Cloud
//! fallback for blocked pages.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use url::Url;

use crate::browser::{needs_browser, BrowserPool};
use crate::documents::{self, DocumentError, OcrConfig, OcrError};
use crate::fetch::{FetchError, FetchOptions, Fetcher};
use crate::guard::NetworkPolicy;
use crate::html::{self, HtmlOptions};
use crate::safety::{
    apply_injection_guard, apply_redaction, sha256_hex, InjectionMode, RedactOption,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserMode {
    Auto,
    Never,
    Always,
}

impl BrowserMode {
    pub fn from_render_value(v: &Option<Value>) -> Self {
        match v {
            Some(Value::Bool(true)) => BrowserMode::Always,
            Some(Value::Bool(false)) => BrowserMode::Never,
            Some(Value::String(s)) if s.eq_ignore_ascii_case("auto") => BrowserMode::Auto,
            Some(Value::String(s)) if s.eq_ignore_ascii_case("always") => BrowserMode::Always,
            Some(Value::String(s)) if s.eq_ignore_ascii_case("never") => BrowserMode::Never,
            _ => BrowserMode::Auto,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScrapeOptions {
    pub format: Option<String>,
    pub formats: Vec<String>,
    pub only_main_content: bool,
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub max_characters: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub wait_for_ms: Option<u64>,
    #[serde(alias = "waitFor")]
    pub wait_for_selector: Option<String>,
    pub headers: HashMap<String, String>,
    pub render: Option<Value>,
    pub injection: Option<InjectionMode>,
    pub redact: Option<RedactOption>,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        Self {
            format: Some("markdown".into()),
            formats: Vec::new(),
            only_main_content: true,
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            max_characters: Some(100_000),
            timeout_ms: Some(30_000),
            wait_for_ms: None,
            wait_for_selector: None,
            headers: HashMap::new(),
            render: None,
            injection: None,
            redact: None,
        }
    }
}

impl ScrapeOptions {
    pub fn primary_format(&self) -> &str {
        if let Some(ref f) = self.format {
            return f.as_str();
        }
        self.formats
            .first()
            .map(String::as_str)
            .unwrap_or("markdown")
    }

    pub fn wants_screenshot(&self) -> bool {
        self.formats
            .iter()
            .any(|f| f.eq_ignore_ascii_case("screenshot"))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ScrapeError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl ScrapeError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ScrapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ScrapeError {}

impl From<FetchError> for ScrapeError {
    fn from(e: FetchError) -> Self {
        match e {
            FetchError::Blocked(m) => ScrapeError::new(403, "destination_blocked", m),
            FetchError::Timeout => ScrapeError::new(504, "target_timeout", "The request timed out."),
            FetchError::TooLarge => ScrapeError::new(413, "response_too_large", e.to_string()),
            FetchError::Network(m) => ScrapeError::new(502, "target_unreachable", m),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CloudConfig {
    pub enabled: bool,
    pub base_url: String,
    pub api_key: Option<String>,
}

impl Default for CloudConfig {
    fn default() -> Self {
        let api_key = std::env::var("VITNA_API_KEY")
            .or_else(|_| std::env::var("VITNA_WEB_KEY"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mode = std::env::var("VITNA_CLOUD").unwrap_or_else(|_| "off".into());
        let enabled = mode.eq_ignore_ascii_case("auto") && api_key.is_some();
        let base_url = std::env::var("VITNA_API_URL")
            .unwrap_or_else(|_| "https://web.vitna.ai".into())
            .trim_end_matches('/')
            .to_string();
        Self {
            enabled,
            base_url,
            api_key,
        }
    }
}

pub struct EngineConfig {
    pub policy: NetworkPolicy,
    pub user_agent: Option<String>,
    pub browser: BrowserMode,
    pub cloud: CloudConfig,
    pub ocr: Option<OcrConfig>,
}

pub struct Engine {
    fetcher: Fetcher,
    browser: Option<Arc<BrowserPool>>,
    default_browser_mode: BrowserMode,
    cloud: CloudConfig,
    cloud_client: reqwest::Client,
    ocr: Option<OcrConfig>,
}

pub fn parse_url(raw: &str) -> Result<Url, ScrapeError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ScrapeError::new(400, "invalid_request", "URL must not be empty."));
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = Url::parse(&with_scheme)
        .map_err(|e| ScrapeError::new(400, "invalid_request", format!("Invalid URL '{raw}': {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(ScrapeError::new(
            400,
            "invalid_request",
            "URL must use http or https and include a host.",
        ));
    }
    Ok(parsed)
}

impl Engine {
    pub fn new(cfg: EngineConfig) -> Result<Self, String> {
        if let Some(ref ocr) = cfg.ocr {
            documents::validate_ocr_cmd_path(&ocr.cmd).map_err(|e| e.to_string())?;
        }
        let fetcher = Fetcher::new(cfg.policy, cfg.user_agent.as_deref())?;
        let browser = if cfg.browser == BrowserMode::Never {
            None
        } else {
            BrowserPool::new(cfg.policy).map(Arc::new)
        };
        let cloud_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(45))
            .build()
            .map_err(|e| format!("failed creating cloud client: {e}"))?;
        Ok(Self {
            fetcher,
            browser,
            default_browser_mode: cfg.browser,
            cloud: cfg.cloud,
            cloud_client,
            ocr: cfg.ocr,
        })
    }

    pub fn fetcher(&self) -> &Fetcher {
        &self.fetcher
    }

    pub fn cloud(&self) -> &CloudConfig {
        &self.cloud
    }

    pub fn has_browser(&self) -> bool {
        self.browser.is_some()
    }

    pub fn has_ocr(&self) -> bool {
        self.ocr.is_some()
    }

    pub fn browser_slots(&self) -> usize {
        self.browser.as_ref().map(|b| b.max_slots()).unwrap_or(0)
    }

    /// Fetch raw HTML and cleaned Markdown for local structured extraction.
    pub async fn fetch_html_and_markdown(
        &self,
        raw_url: &str,
        opts: &ScrapeOptions,
    ) -> Result<(String, String, String), ScrapeError> {
        let mut raw_opts = opts.clone();
        raw_opts.formats = vec!["markdown".into(), "rawHtml".into()];
        let doc = self.scrape(raw_url, &raw_opts).await?;
        let final_url = doc
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or(raw_url)
            .to_string();
        let raw_html = doc
            .get("rawHtml")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let md = doc
            .get("markdown")
            .and_then(Value::as_str)
            .or_else(|| doc.get("content").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        Ok((final_url, raw_html, md))
    }

    pub async fn scrape(&self, raw_url: &str, opts: &ScrapeOptions) -> Result<Value, ScrapeError> {
        let (doc, _) = self.scrape_with_links(raw_url, opts).await?;
        Ok(doc)
    }

    pub async fn scrape_with_links(
        &self,
        raw_url: &str,
        opts: &ScrapeOptions,
    ) -> Result<(Value, Vec<String>), ScrapeError> {
        let url = parse_url(raw_url)?;
        let timeout = Duration::from_millis(opts.timeout_ms.unwrap_or(30_000).clamp(1_000, 120_000));
        let browser_mode = if opts.render.is_some() {
            BrowserMode::from_render_value(&opts.render)
        } else {
            self.default_browser_mode
        };

        let mut warnings: Vec<String> = Vec::new();
        let mut rendered = false;
        let mut screenshot_base64: Option<String> = None;

        // Fast path: force browser when requested or screenshot needed.
        if browser_mode == BrowserMode::Always || opts.wants_screenshot() {
            if let Some(ref pool) = self.browser {
                match pool
                    .render(
                        &url,
                        opts.wait_for_ms,
                        opts.wait_for_selector.as_deref(),
                        opts.wants_screenshot(),
                        timeout,
                    )
                    .await
                {
                    Ok(page) => {
                        rendered = true;
                        screenshot_base64 = page.screenshot_base64;
                        return Ok(build_html_document(
                            &url,
                            &page.final_url,
                            200,
                            &page.html,
                            rendered,
                            "vitna-local-chrome",
                            screenshot_base64,
                            warnings,
                            opts,
                        ));
                    }
                    Err(e) => {
                        warnings.push(format!("Local browser render failed ({e}); falling back to HTTP."));
                    }
                }
            } else {
                warnings.push(
                    "No local Chrome/Edge binary found; set VITNA_CHROME_PATH to enable JS rendering."
                        .into(),
                );
            }
        }

        let fetch_opts = FetchOptions {
            headers: opts.headers.clone(),
            timeout: Some(timeout),
        };
        let fetched = self.fetcher.fetch(&url, &fetch_opts).await?;

        // Check for anti-bot block and optional Vitna Cloud escalation.
        if matches!(fetched.status, 403 | 429 | 503) && self.cloud.enabled {
            if let Ok(cloud_doc) = self.escalate_to_cloud(&url, opts).await {
                let links = cloud_doc
                    .get("links")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                return Ok((cloud_doc, links));
            }
        }

        if fetched.status >= 400 {
            return Err(ScrapeError::new(
                fetched.status,
                "target_http_error",
                format!("Target returned HTTP {}.", fetched.status),
            ));
        }

        let mime = fetched.mime();

        // Check binary document formats (PDF, DOCX, XLSX, PPTX) by magic bytes / MIME.
        if let Some(kind) = documents::sniff(&fetched.body, mime.as_deref(), &fetched.final_url) {
            let parsed_doc = documents::parse_with_ocr(&kind, &fetched.body, self.ocr.as_ref())
                .await
                .map_err(|e| match e {
                    DocumentError::Parse(m) => ScrapeError::new(422, "document_parse_failed", m),
                    DocumentError::Ocr(OcrError::InvalidConfig(m)) => {
                        ScrapeError::new(400, "invalid_ocr_config", m)
                    }
                    DocumentError::Ocr(OcrError::Timeout(m)) => {
                        ScrapeError::new(504, "ocr_timeout", m)
                    }
                    DocumentError::Ocr(OcrError::OutputTooLarge(m)) => {
                        ScrapeError::new(502, "ocr_output_too_large", m)
                    }
                    DocumentError::Ocr(OcrError::Execution(m) | OcrError::InvalidOutput(m)) => {
                        ScrapeError::new(502, "ocr_failed", m)
                    }
                })?;
            if parsed_doc.pages_needing_ocr > 0 {
                warnings.push(format!(
                    "{} PDF page(s) contain no embedded text and need OCR (pass --ocr-cmd <path> locally or use hosted web.vitna.ai /v1/parse with ocr: \"auto\").",
                    parsed_doc.pages_needing_ocr
                ));
            }
            let (content, truncated, safety_meta) =
                finalize_content(&parsed_doc.markdown, opts);
            let digest = sha256_hex(&content);
            let mut obj = Map::new();
            obj.insert("url".into(), json!(fetched.final_url.as_str()));
            obj.insert("requestedUrl".into(), json!(url.as_str()));
            obj.insert("statusCode".into(), json!(fetched.status));
            obj.insert("format".into(), json!("markdown"));
            obj.insert("content".into(), json!(content));
            obj.insert("markdown".into(), json!(obj["content"].clone()));
            obj.insert("truncated".into(), json!(truncated));
            obj.insert("rendered".into(), json!(false));
            obj.insert("source".into(), json!("vitna-local"));
            obj.insert("contentSha256".into(), json!(digest));
            obj.insert("links".into(), json!(Vec::<String>::new()));
            if let Some(ref ocr) = parsed_doc.ocr {
                obj.insert("ocr".into(), json!(ocr));
            }
            obj.insert(
                "metadata".into(),
                json!({
                    "url": fetched.final_url.as_str(),
                    "title": parsed_doc.title,
                    "pages": parsed_doc.pages,
                    "pagesNeedingOcr": parsed_doc.pages_needing_ocr,
                    "contentType": mime,
                    "statusCode": fetched.status,
                }),
            );
            for (k, v) in safety_meta {
                obj.insert(k, v);
            }
            if !warnings.is_empty() {
                obj.insert("warning".into(), json!(warnings.join(" ")));
            }
            return Ok((Value::Object(obj), Vec::new()));
        }

        let body_text = fetched.text();

        // Plain text / markdown / JSON passthrough.
        if let Some(ref m) = mime {
            if m == "text/plain" || m == "text/markdown" || m == "application/json" {
                let (content, truncated, safety_meta) = finalize_content(&body_text, opts);
                let digest = sha256_hex(&content);
                let mut obj = Map::new();
                obj.insert("url".into(), json!(fetched.final_url.as_str()));
                obj.insert("requestedUrl".into(), json!(url.as_str()));
                obj.insert("statusCode".into(), json!(fetched.status));
                obj.insert("format".into(), json!(opts.primary_format()));
                obj.insert("content".into(), json!(content));
                obj.insert("markdown".into(), json!(obj["content"].clone()));
                obj.insert("truncated".into(), json!(truncated));
                obj.insert("rendered".into(), json!(false));
                obj.insert("source".into(), json!("vitna-local"));
                obj.insert("contentSha256".into(), json!(digest));
                obj.insert("links".into(), json!(Vec::<String>::new()));
                obj.insert(
                    "metadata".into(),
                    json!({
                        "url": fetched.final_url.as_str(),
                        "contentType": mime,
                        "statusCode": fetched.status,
                    }),
                );
                for (k, v) in safety_meta {
                    obj.insert(k, v);
                }
                return Ok((Value::Object(obj), Vec::new()));
            }
        }

        // Check if plain HTML response looks like an empty JS shell and escalate lazily.
        if browser_mode == BrowserMode::Auto {
            let quick = html::extract(
                &body_text,
                &fetched.final_url,
                &HtmlOptions {
                    only_main_content: opts.only_main_content,
                    include_tags: opts.include_tags.clone(),
                    exclude_tags: opts.exclude_tags.clone(),
                },
            );
            if needs_browser(&body_text, &quick.text) {
                if let Some(ref pool) = self.browser {
                    match pool
                        .render(
                            &fetched.final_url,
                            opts.wait_for_ms,
                            opts.wait_for_selector.as_deref(),
                            false,
                            timeout,
                        )
                        .await
                    {
                        Ok(page) => {
                            return Ok(build_html_document(
                                &url,
                                &page.final_url,
                                fetched.status,
                                &page.html,
                                true,
                                "vitna-local-chrome",
                                None,
                                warnings,
                                opts,
                            ));
                        }
                        Err(e) => {
                            warnings.push(format!(
                                "Page appears to require JavaScript, but local Chrome failed ({e}); keeping HTTP response."
                            ));
                        }
                    }
                } else {
                    warnings.push(
                        "Page appears to require JavaScript, but no local Chrome/Edge binary was found."
                            .into(),
                    );
                }
            }
            return Ok(build_from_parsed(
                &url,
                &fetched.final_url,
                fetched.status,
                &body_text,
                quick,
                rendered,
                "vitna-local",
                screenshot_base64,
                warnings,
                opts,
            ));
        }

        Ok(build_html_document(
            &url,
            &fetched.final_url,
            fetched.status,
            &body_text,
            rendered,
            "vitna-local",
            screenshot_base64,
            warnings,
            opts,
        ))
    }

    async fn escalate_to_cloud(
        &self,
        url: &Url,
        opts: &ScrapeOptions,
    ) -> Result<Value, ScrapeError> {
        let api_key = self
            .cloud
            .api_key
            .as_deref()
            .ok_or_else(|| ScrapeError::new(503, "cloud_unconfigured", "VITNA_API_KEY not set."))?;
        let resp = self
            .cloud_client
            .post(format!("{}/v1/read", self.cloud.base_url))
            .bearer_auth(api_key)
            .json(&json!({
                "url": url.as_str(),
                "format": opts.primary_format(),
                "render": "auto",
                "onlyMainContent": opts.only_main_content,
            }))
            .send()
            .await
            .map_err(|e| ScrapeError::new(502, "cloud_error", e.to_string()))?;
        if !resp.status().is_success() {
            return Err(ScrapeError::new(
                resp.status().as_u16(),
                "cloud_error",
                "Vitna Cloud escalation failed.",
            ));
        }
        let mut val: Value = resp
            .json()
            .await
            .map_err(|e| ScrapeError::new(502, "cloud_error", e.to_string()))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("source".into(), json!("vitna-cloud"));
        }
        Ok(val)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_html_document(
    requested_url: &Url,
    final_url: &Url,
    status: u16,
    raw_html: &str,
    rendered: bool,
    source: &str,
    screenshot_base64: Option<String>,
    warnings: Vec<String>,
    opts: &ScrapeOptions,
) -> (Value, Vec<String>) {
    let parsed = html::extract(
        raw_html,
        final_url,
        &HtmlOptions {
            only_main_content: opts.only_main_content,
            include_tags: opts.include_tags.clone(),
            exclude_tags: opts.exclude_tags.clone(),
        },
    );
    build_from_parsed(
        requested_url,
        final_url,
        status,
        raw_html,
        parsed,
        rendered,
        source,
        screenshot_base64,
        warnings,
        opts,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_from_parsed(
    requested_url: &Url,
    final_url: &Url,
    status: u16,
    raw_html: &str,
    parsed: html::ParsedHtml,
    rendered: bool,
    source: &str,
    screenshot_base64: Option<String>,
    warnings: Vec<String>,
    opts: &ScrapeOptions,
) -> (Value, Vec<String>) {
    let fmt = opts.primary_format();
    let chosen = match fmt {
        "text" => &parsed.text,
        "html" => &parsed.cleaned_html,
        "rawHtml" | "raw_html" => raw_html,
        _ => &parsed.markdown,
    };
    let (content, truncated, safety_meta) = finalize_content(chosen, opts);
    let digest = sha256_hex(&content);

    let mut obj = Map::new();
    obj.insert("url".into(), json!(final_url.as_str()));
    obj.insert("requestedUrl".into(), json!(requested_url.as_str()));
    obj.insert("title".into(), json!(parsed.metadata.title));
    obj.insert("statusCode".into(), json!(status));
    obj.insert("format".into(), json!(fmt));
    obj.insert("content".into(), json!(content));
    if fmt == "markdown" || opts.formats.iter().any(|f| f.eq_ignore_ascii_case("markdown")) {
        let (md, _, _) = if fmt == "markdown" {
            (content.clone(), truncated, Map::new())
        } else {
            finalize_content(&parsed.markdown, opts)
        };
        obj.insert("markdown".into(), json!(md));
    }
    if opts.formats.iter().any(|f| f.eq_ignore_ascii_case("html")) {
        obj.insert("html".into(), json!(parsed.cleaned_html));
    }
    if opts
        .formats
        .iter()
        .any(|f| f.eq_ignore_ascii_case("rawHtml") || f.eq_ignore_ascii_case("raw_html"))
    {
        obj.insert("rawHtml".into(), json!(raw_html));
    }
    if let Some(shot) = screenshot_base64 {
        obj.insert("screenshot".into(), json!(format!("data:image/png;base64,{shot}")));
    }
    obj.insert("truncated".into(), json!(truncated));
    obj.insert("rendered".into(), json!(rendered));
    obj.insert("source".into(), json!(source));
    obj.insert("contentSha256".into(), json!(digest));
    obj.insert("links".into(), json!(parsed.links));

    let mut meta = serde_json::to_value(&parsed.metadata)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    meta.insert("url".into(), json!(final_url.as_str()));
    meta.insert("statusCode".into(), json!(status));
    obj.insert("metadata".into(), Value::Object(meta));

    for (k, v) in safety_meta {
        obj.insert(k, v);
    }
    if !warnings.is_empty() {
        obj.insert("warning".into(), json!(warnings.join(" ")));
    }
    (Value::Object(obj), parsed.links)
}

fn finalize_content(raw: &str, opts: &ScrapeOptions) -> (String, bool, Map<String, Value>) {
    let mut text = raw.to_string();
    let mut extra = Map::new();

    if let Some(mode) = opts.injection {
        let (guarded, report) = apply_injection_guard(&text, mode);
        text = guarded;
        extra.insert("injection".into(), json!(report));
    }

    if let Some(ref redact) = opts.redact {
        let (redacted, counts) = apply_redaction(&text, redact);
        text = redacted;
        extra.insert("redacted".into(), json!(counts));
    }

    let max_chars = opts.max_characters.unwrap_or(100_000).max(1);
    let mut truncated = false;
    if text.chars().count() > max_chars {
        text = text.chars().take(max_chars).collect();
        truncated = true;
    }

    (text, truncated, extra)
}
