//! Local structured data extraction engine.
//!
//! Runs deterministic HTML extraction (CSS selectors, JSON-LD, OpenGraph/meta,
//! and structured HTML tables) with zero LLM dependency, plus optional opt-in
//! OpenAI-compatible schema extraction (local Ollama, vitna-anchor, or BYOK).

use std::collections::BTreeMap;
use std::time::Duration;

use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::safety::sha256_hex;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LlmConfig {
    /// OpenAI-compatible base URL (e.g. http://127.0.0.1:11434/v1). Strictly opt-in.
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
}

impl LlmConfig {
    pub fn from_env() -> Self {
        let base_url = std::env::var("VITNA_LOCAL_LLM_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let model = std::env::var("VITNA_LOCAL_LLM_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let api_key = std::env::var("VITNA_LOCAL_LLM_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            base_url,
            model,
            api_key,
        }
    }

    pub fn is_configured(&self) -> bool {
        self.base_url.is_some() && self.model.is_some()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExtractOptions {
    /// Field name -> CSS selector spec.
    /// Supports `selector`, `selector::attr(name)`, and `selector[]` (all matches).
    pub selectors: BTreeMap<String, String>,
    /// Optional JSON Schema describing desired output fields.
    pub schema: Option<Value>,
    /// Optional natural-language instruction (used only when LLM is configured).
    pub prompt: Option<String>,
    /// Include extracted HTML tables in response.
    pub include_tables: bool,
    /// Optional opt-in LLM endpoint configuration.
    pub llm: Option<LlmConfig>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractedTable {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractResult {
    pub url: String,
    pub mode: &'static str,
    pub content_sha256: String,
    pub data: Value,
    pub json_ld: Vec<Value>,
    pub meta: BTreeMap<String, String>,
    pub tables: Vec<ExtractedTable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

fn clean_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_selector_spec(spec: &str) -> (&str, Option<&str>, bool) {
    let trimmed = spec.trim();
    let (without_arr, multi) = if let Some(prefix) = trimmed.strip_suffix("[]") {
        (prefix.trim(), true)
    } else {
        (trimmed, false)
    };
    if let Some((sel, rest)) = without_arr.split_once("::attr(") {
        if let Some(attr) = rest.strip_suffix(')') {
            return (sel.trim(), Some(attr.trim()), multi);
        }
    }
    (without_arr, None, multi)
}

pub fn extract_deterministic(
    url: &str,
    raw_html: &str,
    markdown: &str,
    opts: &ExtractOptions,
) -> Result<ExtractResult, String> {
    let doc = Html::parse_document(raw_html);

    // 1. JSON-LD blocks
    let mut json_ld = Vec::new();
    if let Ok(ld_sel) = Selector::parse("script[type='application/ld+json']") {
        for el in doc.select(&ld_sel) {
            let txt: String = el.text().collect();
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    json_ld.push(parsed);
                }
            }
        }
    }

    // 2. Meta & OpenGraph tags
    let mut meta: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(title_sel) = Selector::parse("title") {
        if let Some(t) = doc.select(&title_sel).next() {
            let v = clean_ws(&t.text().collect::<String>());
            if !v.is_empty() {
                meta.insert("title".into(), v);
            }
        }
    }
    if let Ok(meta_sel) = Selector::parse("meta[content]") {
        for el in doc.select(&meta_sel) {
            let key = el
                .value()
                .attr("property")
                .or_else(|| el.value().attr("name"))
                .map(|s| s.trim().to_ascii_lowercase());
            let val = el.value().attr("content").map(clean_ws);
            if let (Some(k), Some(v)) = (key, val) {
                if !k.is_empty() && !v.is_empty() {
                    meta.entry(k).or_insert(v);
                }
            }
        }
    }
    if let Ok(canon_sel) = Selector::parse("link[rel='canonical'][href]") {
        if let Some(el) = doc.select(&canon_sel).next() {
            if let Some(href) = el.value().attr("href") {
                meta.insert("canonical".into(), href.trim().to_string());
            }
        }
    }

    // 3. HTML tables
    let mut tables = Vec::new();
    if opts.include_tables || opts.selectors.is_empty() {
        if let (Ok(tbl_sel), Ok(tr_sel), Ok(th_sel), Ok(td_sel)) = (
            Selector::parse("table"),
            Selector::parse("tr"),
            Selector::parse("th"),
            Selector::parse("td"),
        ) {
            for tbl in doc.select(&tbl_sel) {
                let mut headers: Vec<String> = Vec::new();
                let mut rows: Vec<Vec<String>> = Vec::new();
                for tr in tbl.select(&tr_sel) {
                    let ths: Vec<String> = tr
                        .select(&th_sel)
                        .map(|c| clean_ws(&c.text().collect::<String>()))
                        .collect();
                    let tds: Vec<String> = tr
                        .select(&td_sel)
                        .map(|c| clean_ws(&c.text().collect::<String>()))
                        .collect();
                    if !ths.is_empty() && tds.is_empty() && headers.is_empty() {
                        headers = ths;
                    } else if !tds.is_empty() {
                        rows.push(tds);
                    } else if !ths.is_empty() {
                        rows.push(ths);
                    }
                }
                if !headers.is_empty() || !rows.is_empty() {
                    tables.push(ExtractedTable { headers, rows });
                }
            }
        }
    }

    // 4. Explicit CSS selectors
    let mut data_map = Map::new();
    for (field, spec) in &opts.selectors {
        let (css, attr, multi) = parse_selector_spec(spec);
        let sel = Selector::parse(css)
            .map_err(|_| format!("invalid CSS selector '{css}' for field '{field}'"))?;
        let extract_el = |el: scraper::ElementRef<'_>| -> String {
            match attr {
                Some(a) => el.value().attr(a).map(clean_ws).unwrap_or_default(),
                None => clean_ws(&el.text().collect::<String>()),
            }
        };
        if multi {
            let vals: Vec<Value> = doc
                .select(&sel)
                .map(extract_el)
                .filter(|s| !s.is_empty())
                .map(Value::String)
                .collect();
            data_map.insert(field.clone(), Value::Array(vals));
        } else {
            let val = doc
                .select(&sel)
                .next()
                .map(extract_el)
                .filter(|s| !s.is_empty())
                .map(Value::String)
                .unwrap_or(Value::Null);
            data_map.insert(field.clone(), val);
        }
    }

    // 5. Deterministic schema property backfill from JSON-LD / meta when no LLM is configured.
    if let Some(schema) = &opts.schema {
        if let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for prop_name in props.keys() {
                if data_map.contains_key(prop_name) {
                    continue;
                }
                let lower = prop_name.to_ascii_lowercase();
                let found = lookup_json_ld(&json_ld, &lower)
                    .or_else(|| meta.get(&lower).cloned().map(Value::String))
                    .or_else(|| meta.get(&format!("og:{lower}")).cloned().map(Value::String));
                data_map.insert(prop_name.clone(), found.unwrap_or(Value::Null));
            }
        }
    }

    // If neither selectors nor schema were given, populate data with meta + primary jsonLd.
    if opts.selectors.is_empty() && opts.schema.is_none() {
        for (k, v) in &meta {
            data_map.insert(k.clone(), Value::String(v.clone()));
        }
    }

    Ok(ExtractResult {
        url: url.to_string(),
        mode: "deterministic",
        content_sha256: sha256_hex(markdown),
        data: Value::Object(data_map),
        json_ld,
        meta,
        tables,
        warning: None,
    })
}

fn lookup_json_ld(items: &[Value], key_lower: &str) -> Option<Value> {
    for item in items {
        if let Some(obj) = item.as_object() {
            for (k, v) in obj {
                if k.to_ascii_lowercase() == key_lower {
                    return Some(v.clone());
                }
            }
            if let Some(graph) = obj.get("@graph").and_then(Value::as_array) {
                if let Some(found) = lookup_json_ld(graph, key_lower) {
                    return Some(found);
                }
            }
        }
    }
    None
}

pub async fn extract_with_optional_llm(
    url: &str,
    raw_html: &str,
    markdown: &str,
    opts: &ExtractOptions,
) -> Result<ExtractResult, String> {
    let mut base = extract_deterministic(url, raw_html, markdown, opts)?;

    let llm_cfg = opts.llm.clone().unwrap_or_else(LlmConfig::from_env);
    if !llm_cfg.is_configured() || (opts.schema.is_none() && opts.prompt.is_none()) {
        if opts.schema.is_some() && !llm_cfg.is_configured() {
            base.warning = Some(
                "No LLM endpoint configured (set --llm-url / --llm-model or VITNA_LOCAL_LLM_URL / VITNA_LOCAL_LLM_MODEL for model-assisted schema extraction); returned deterministic JSON-LD/meta/selector match."
                    .into(),
            );
        }
        return Ok(base);
    }

    let base_url = llm_cfg.base_url.unwrap().trim_end_matches('/').to_string();
    let model = llm_cfg.model.unwrap();
    let endpoint = format!("{base_url}/chat/completions");

    let clipped_md: String = markdown.chars().take(24_000).collect();
    let instruction = opts
        .prompt
        .as_deref()
        .unwrap_or("Extract fields matching the JSON schema from the page content. Return only a valid JSON object with no markdown fences.");
    let schema_str = opts
        .schema
        .as_ref()
        .map(|s| serde_json::to_string_pretty(s).unwrap_or_default())
        .unwrap_or_else(|| "{}".into());

    let body = json!({
        "model": model,
        "temperature": 0,
        "response_format": { "type": "json_object" },
        "messages": [
            {
                "role": "system",
                "content": "You are a deterministic structured data extractor. Return strictly valid JSON matching the requested schema, using null for fields not present in the source text."
            },
            {
                "role": "user",
                "content": format!("Instruction: {instruction}\n\nJSON Schema:\n{schema_str}\n\nSource URL: {url}\n\nPage Markdown:\n{clipped_md}")
            }
        ]
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("failed creating LLM client: {e}"))?;

    let mut req = client.post(&endpoint).json(&body);
    if let Some(key) = llm_cfg.api_key {
        req = req.bearer_auth(key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("LLM extraction request failed: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("LLM endpoint returned HTTP {status}: {text}"));
    }
    let payload: Value = resp
        .json()
        .await
        .map_err(|e| format!("invalid JSON from LLM endpoint: {e}"))?;
    let content = payload
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| "LLM response missing choices[0].message.content".to_string())?;
    let trimmed = content
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    let extracted: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("LLM did not return valid JSON: {e}"))?;

    base.mode = "llm";
    base.data = extracted;
    base.warning = None;
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_selectors_json_ld_meta_and_tables() {
        let html = r#"<!doctype html><html><head>
            <title>Acme Widget</title>
            <meta property="og:description" content="Fast local widget" />
            <script type="application/ld+json">{"@type":"Product","name":"Acme Widget","price":"19.99"}</script>
        </head><body>
            <h1 class="sku">Widget X</h1>
            <a class="buy" href="https://acme.example/buy">Buy Now</a>
            <ul><li class="tag">rust</li><li class="tag">local</li></ul>
            <table><tr><th>Plan</th><th>Price</th></tr><tr><td>OSS</td><td>$0</td></tr></table>
        </body></html>"#;
        let mut selectors = BTreeMap::new();
        selectors.insert("sku".into(), "h1.sku".into());
        selectors.insert("buyUrl".into(), "a.buy::attr(href)".into());
        selectors.insert("tags".into(), "li.tag[]".into());
        let opts = ExtractOptions {
            selectors,
            schema: Some(json!({ "properties": { "price": { "type": "string" } } })),
            include_tables: true,
            ..Default::default()
        };
        let res = extract_deterministic("https://acme.example", html, "# Widget X", &opts).unwrap();
        assert_eq!(res.mode, "deterministic");
        assert_eq!(res.data["sku"], "Widget X");
        assert_eq!(res.data["buyUrl"], "https://acme.example/buy");
        assert_eq!(res.data["tags"], json!(["rust", "local"]));
        assert_eq!(res.data["price"], "19.99");
        assert_eq!(res.tables.len(), 1);
        assert_eq!(res.tables[0].headers, vec!["Plan", "Price"]);
        assert_eq!(res.tables[0].rows, vec![vec!["OSS", "$0"]]);
        assert_eq!(res.meta.get("og:description").map(String::as_str), Some("Fast local widget"));
    }
}
