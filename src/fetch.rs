//! Pooled HTTP/2 fetcher with guarded DNS resolution, guarded redirects,
//! streaming body cap, and charset-aware decoding.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE};
use reqwest::{redirect, Client};
use url::Url;

use crate::guard::{self, Blocked, NetworkPolicy};

pub const USER_AGENT: &str = concat!(
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 ",
    "(KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36 ",
    "VitnaLocal/",
    env!("CARGO_PKG_VERSION"),
    " (+https://vitna.ai/docs/web)"
);

pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 10;

#[derive(Debug)]
pub enum FetchError {
    Blocked(String),
    Timeout,
    TooLarge,
    Network(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Blocked(m) => write!(f, "blocked: {m}"),
            FetchError::Timeout => write!(f, "request timed out"),
            FetchError::TooLarge => write!(f, "response exceeds {MAX_BODY_BYTES} bytes"),
            FetchError::Network(m) => write!(f, "network error: {m}"),
        }
    }
}

impl std::error::Error for FetchError {}

#[derive(Debug, Clone)]
pub struct FetchResult {
    pub status: u16,
    pub final_url: Url,
    pub content_type: Option<String>,
    pub body: Bytes,
    pub headers: HeaderMap,
}

impl FetchResult {
    pub fn mime(&self) -> Option<String> {
        self.content_type.as_deref().map(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
    }

    pub fn text(&self) -> String {
        decode_body(&self.body, self.content_type.as_deref())
    }
}

fn charset_from_content_type(ct: &str) -> Option<&str> {
    ct.split(';').skip(1).find_map(|part| {
        let (k, v) = part.split_once('=')?;
        if k.trim().eq_ignore_ascii_case("charset") {
            Some(v.trim().trim_matches('"').trim_matches('\''))
        } else {
            None
        }
    })
}

fn sniff_meta_charset(body: &[u8]) -> Option<String> {
    let head = &body[..body.len().min(4096)];
    let lower = String::from_utf8_lossy(head).to_ascii_lowercase();
    let idx = lower.find("charset=")?;
    let rest = lower[idx + 8..].trim_start_matches(['"', '\'', ' ']);
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(rest[..end].to_string())
    }
}

pub fn decode_body(body: &[u8], content_type: Option<&str>) -> String {
    let label = content_type
        .and_then(charset_from_content_type)
        .map(str::to_string)
        .or_else(|| sniff_meta_charset(body));
    if let Some(label) = label {
        if let Some(enc) = encoding_rs::Encoding::for_label(label.as_bytes()) {
            if enc != encoding_rs::UTF_8 {
                let (text, _, _) = enc.decode(body);
                return text.into_owned();
            }
        }
    }
    match std::str::from_utf8(body) {
        Ok(s) => s.to_owned(),
        Err(_) => String::from_utf8_lossy(body).into_owned(),
    }
}

struct GuardedResolver {
    policy: NetworkPolicy,
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.policy;
        Box::pin(async move {
            let host = name.as_str().to_string();
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed: Vec<SocketAddr> = resolved
                .into_iter()
                .filter(|a| guard::check_ip(a.ip(), policy).is_ok())
                .collect();
            if allowed.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(Blocked(format!(
                    "{host} does not resolve to an address permitted by Vitna Local"
                )));
                return Err(err);
            }
            let addrs: Addrs = Box::new(allowed.into_iter());
            Ok(addrs)
        })
    }
}

#[derive(Clone)]
pub struct Fetcher {
    client: Client,
    policy: NetworkPolicy,
}

#[derive(Default, Clone)]
pub struct FetchOptions {
    pub headers: HashMap<String, String>,
    pub timeout: Option<Duration>,
}

impl Fetcher {
    pub fn new(policy: NetworkPolicy, user_agent: Option<&str>) -> Result<Self, String> {
        let mut default_headers = HeaderMap::new();
        default_headers.insert(
            ACCEPT,
            HeaderValue::from_static(
                "text/html,application/xhtml+xml,application/xml;q=0.9,text/plain;q=0.8,*/*;q=0.7",
            ),
        );
        default_headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));

        let redirect_policy = redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error(Blocked("too many redirects".into()));
            }
            if let Err(b) = guard::check_url(attempt.url(), policy) {
                return attempt.error(b);
            }
            attempt.follow()
        });

        let client = Client::builder()
            .user_agent(user_agent.unwrap_or(USER_AGENT))
            .default_headers(default_headers)
            .dns_resolver(Arc::new(GuardedResolver { policy }))
            .redirect(redirect_policy)
            .pool_max_idle_per_host(64)
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))?;

        Ok(Self { client, policy })
    }

    pub fn policy(&self) -> NetworkPolicy {
        self.policy
    }

    pub async fn fetch(&self, url: &Url, opts: &FetchOptions) -> Result<FetchResult, FetchError> {
        guard::check_url(url, self.policy).map_err(|b| FetchError::Blocked(b.0))?;

        let mut req = self.client.get(url.clone());
        if let Some(t) = opts.timeout {
            req = req.timeout(t);
        }
        for (k, v) in &opts.headers {
            if k.eq_ignore_ascii_case("authorization")
                || k.eq_ignore_ascii_case("cookie")
                || k.eq_ignore_ascii_case("host")
            {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                req = req.header(name, val);
            }
        }

        let resp = req.send().await.map_err(|e| {
            if let Some(b) = find_blocked(&e) {
                return FetchError::Blocked(b);
            }
            if e.is_timeout() {
                return FetchError::Timeout;
            }
            FetchError::Network(e.to_string())
        })?;

        let status = resp.status().as_u16();
        let final_url = resp.url().clone();
        guard::check_url(&final_url, self.policy).map_err(|b| FetchError::Blocked(b.0))?;

        if let Some(len) = resp.content_length() {
            if len as usize > MAX_BODY_BYTES {
                return Err(FetchError::TooLarge);
            }
        }

        let headers = resp.headers().clone();
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let mut buf = BytesMut::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                if e.is_timeout() {
                    FetchError::Timeout
                } else {
                    FetchError::Network(e.to_string())
                }
            })?;
            if buf.len() + chunk.len() > MAX_BODY_BYTES {
                return Err(FetchError::TooLarge);
            }
            buf.extend_from_slice(&chunk);
        }

        Ok(FetchResult {
            status,
            final_url,
            content_type,
            body: buf.freeze(),
            headers,
        })
    }
}

fn find_blocked(err: &(dyn std::error::Error + 'static)) -> Option<String> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(b) = e.downcast_ref::<Blocked>() {
            return Some(b.0.clone());
        }
        cur = e.source();
    }
    None
}
