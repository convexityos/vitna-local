//! High-throughput async Rust BFS crawler and site mapper.
//!
//! Single-process frontier (`VecDeque` + `HashSet` + `FuturesUnordered`),
//! concurrent up to 64 in-flight pages, with RFC 9309 `robots.txt` + `Crawl-delay`,
//! recursive XML sitemap discovery, regex/substring path filtering, and safe
//! YAML-frontmatter Markdown output.

use std::collections::{HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader as StdBufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use texting_robots::Robot;
use url::Url;

use crate::fetch::FetchOptions;
use crate::scrape::{parse_url, Engine, ScrapeError, ScrapeOptions};

pub const ROBOTS_AGENT: &str = "VitnaLocal";

const SKIP_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "bmp", "tiff", "avif", "css", "js", "mjs",
    "map", "woff", "woff2", "ttf", "otf", "eot", "mp3", "mp4", "m4a", "mov", "avi", "webm", "wav",
    "ogg", "zip", "gz", "tar", "tgz", "bz2", "7z", "rar", "dmg", "exe", "msi", "pkg", "deb", "rpm",
    "apk", "iso", "bin",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CrawlOptions {
    pub limit: usize,
    pub max_pages: Option<usize>,
    pub max_depth: Option<u32>,
    pub include_paths: Vec<String>,
    pub exclude_paths: Vec<String>,
    /// "regex" (default) or "substring".
    pub path_match: String,
    pub crawl_entire_domain: bool,
    pub allow_subdomains: bool,
    pub include_subdomains: bool,
    pub allow_external_links: bool,
    /// "include" (default), "skip", or "only".
    pub sitemap: String,
    pub ignore_robots_txt: bool,
    pub max_concurrency: Option<usize>,
    pub delay_ms: Option<u64>,
    #[serde(skip)]
    pub state_file: Option<PathBuf>,
    pub scrape_options: ScrapeOptions,
}

impl Default for CrawlOptions {
    fn default() -> Self {
        Self {
            limit: 100,
            max_pages: None,
            max_depth: None,
            include_paths: Vec::new(),
            exclude_paths: Vec::new(),
            path_match: "regex".into(),
            crawl_entire_domain: false,
            allow_subdomains: false,
            include_subdomains: false,
            allow_external_links: false,
            sitemap: "include".into(),
            ignore_robots_txt: false,
            max_concurrency: None,
            delay_ms: None,
            state_file: None,
            scrape_options: ScrapeOptions::default(),
        }
    }
}

impl CrawlOptions {
    pub fn effective_limit(&self) -> usize {
        self.max_pages.unwrap_or(self.limit).max(1)
    }

    pub fn effective_subdomains(&self) -> bool {
        self.allow_subdomains || self.include_subdomains
    }
}

#[derive(Debug, Clone)]
pub struct CrawlOutcome {
    pub pages: Vec<Value>,
    pub errors: Vec<Value>,
    pub robots_blocked: Vec<String>,
    pub resumed_skipped: usize,
}

fn host_key(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

fn registrable(host: &str) -> String {
    psl::domain_str(host).unwrap_or(host).to_string()
}

pub fn canonical(url: &Url) -> String {
    let mut u = url.clone();
    u.set_fragment(None);
    let mut s = u.to_string();
    if s.ends_with('/') && u.path() != "/" {
        s.pop();
    }
    s
}

fn has_skipped_extension(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    match path.rsplit_once('.') {
        Some((_, ext)) if !ext.contains('/') => SKIP_EXTENSIONS.contains(&ext),
        _ => false,
    }
}

fn scope_prefix(seed: &Url) -> String {
    let path = seed.path();
    if path.ends_with('/') {
        return path.to_string();
    }
    let last = path.rsplit('/').next().unwrap_or("");
    if last.contains('.') {
        match path.rfind('/') {
            Some(i) => path[..=i].to_string(),
            None => "/".to_string(),
        }
    } else {
        format!("{path}/")
    }
}

enum Matcher {
    Regex(Vec<Regex>),
    Substring(Vec<String>),
}

impl Matcher {
    fn is_empty(&self) -> bool {
        match self {
            Matcher::Regex(v) => v.is_empty(),
            Matcher::Substring(v) => v.is_empty(),
        }
    }

    fn matches(&self, path: &str) -> bool {
        match self {
            Matcher::Regex(v) => v.iter().any(|r| r.is_match(path)),
            Matcher::Substring(v) => v.iter().any(|s| path.contains(s)),
        }
    }
}

struct Scope {
    seed: Url,
    prefix: String,
    seed_host: String,
    seed_domain: String,
    includes: Matcher,
    excludes: Matcher,
    entire_domain: bool,
    allow_subdomains: bool,
    allow_external: bool,
}

impl Scope {
    fn new(seed: &Url, opts: &CrawlOptions) -> Result<Self, ScrapeError> {
        let build = |patterns: &[String]| -> Result<Matcher, ScrapeError> {
            if opts.path_match.eq_ignore_ascii_case("substring") {
                return Ok(Matcher::Substring(patterns.to_vec()));
            }
            let compiled = patterns
                .iter()
                .map(|p| {
                    Regex::new(p).map_err(|e| {
                        ScrapeError::new(
                            400,
                            "invalid_request",
                            format!("Invalid path regex '{p}': {e}"),
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Matcher::Regex(compiled))
        };
        let host = seed.host_str().unwrap_or("").to_ascii_lowercase();
        Ok(Self {
            seed: seed.clone(),
            prefix: scope_prefix(seed),
            seed_host: host_key(&host).to_string(),
            seed_domain: registrable(&host),
            includes: build(&opts.include_paths)?,
            excludes: build(&opts.exclude_paths)?,
            entire_domain: opts.crawl_entire_domain,
            allow_subdomains: opts.effective_subdomains(),
            allow_external: opts.allow_external_links,
        })
    }

    fn same_site(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        if host_key(&host) == self.seed_host {
            return true;
        }
        self.allow_subdomains && registrable(&host) == self.seed_domain
    }

    fn allows(&self, url: &Url) -> bool {
        if !matches!(url.scheme(), "http" | "https") || has_skipped_extension(url) {
            return false;
        }
        let same_site = self.same_site(url);
        if !same_site && !self.allow_external {
            return false;
        }
        let path = url.path();
        if same_site && !self.entire_domain {
            let seed_path = self.seed.path();
            let under = path == seed_path
                || path.starts_with(&self.prefix)
                || format!("{path}/") == self.prefix;
            if !under {
                return false;
            }
        }
        if self.excludes.matches(path) {
            return false;
        }
        if !self.includes.is_empty() && !self.includes.matches(path) {
            return false;
        }
        true
    }
}

struct Robots {
    robot: Option<Robot>,
    sitemaps: Vec<String>,
    delay: Option<f32>,
}

async fn load_robots(engine: &Engine, seed: &Url) -> Robots {
    let empty = Robots {
        robot: None,
        sitemaps: Vec::new(),
        delay: None,
    };
    let Ok(robots_url) = seed.join("/robots.txt") else {
        return empty;
    };
    let opts = FetchOptions {
        timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };
    match engine.fetcher().fetch(&robots_url, &opts).await {
        Ok(res) if (200..300).contains(&res.status) => match Robot::new(ROBOTS_AGENT, &res.body) {
            Ok(robot) => Robots {
                sitemaps: robot.sitemaps.clone(),
                delay: robot.delay,
                robot: Some(robot),
            },
            Err(_) => empty,
        },
        _ => empty,
    }
}

fn parse_sitemap_xml(xml: &str) -> (bool, Vec<String>) {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut is_index = false;
    let mut in_loc = false;
    let mut urls = Vec::new();
    let mut cur = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                let tag = std::str::from_utf8(local.as_ref()).unwrap_or("");
                if tag == "sitemapindex" {
                    is_index = true;
                } else if tag == "loc" {
                    in_loc = true;
                    cur.clear();
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                let tag = std::str::from_utf8(local.as_ref()).unwrap_or("");
                if tag == "loc" {
                    in_loc = false;
                    let trimmed = cur.trim();
                    if !trimmed.is_empty() {
                        urls.push(trimmed.to_string());
                    }
                }
            }
            Ok(Event::Text(e)) if in_loc => {
                if let Ok(t) = e.unescape() {
                    cur.push_str(&t);
                }
            }
            Ok(Event::CData(e)) if in_loc => {
                if let Ok(t) = std::str::from_utf8(&e) {
                    cur.push_str(t);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    (is_index, urls)
}

pub async fn sitemap_urls(
    engine: &Engine,
    seed: &Url,
    extra: &[String],
    cap: usize,
) -> Vec<String> {
    let mut queue: VecDeque<String> = VecDeque::new();
    for s in extra {
        queue.push_back(s.clone());
    }
    if let Ok(u) = seed.join("/sitemap.xml") {
        queue.push_back(u.to_string());
    }
    let mut seen_files = HashSet::new();
    let mut out = Vec::new();
    let mut seen_urls = HashSet::new();
    let opts = FetchOptions {
        timeout: Some(Duration::from_secs(15)),
        ..Default::default()
    };

    while let Some(sitemap) = queue.pop_front() {
        if seen_files.len() >= 50 || out.len() >= cap {
            break;
        }
        if !seen_files.insert(sitemap.clone()) {
            continue;
        }
        let Ok(url) = Url::parse(&sitemap) else {
            continue;
        };
        let Ok(res) = engine.fetcher().fetch(&url, &opts).await else {
            continue;
        };
        if !(200..300).contains(&res.status) {
            continue;
        }
        let text = res.text();
        let (is_index, locs) = parse_sitemap_xml(&text);
        if is_index {
            for u in locs {
                queue.push_back(u);
            }
        } else {
            for u in locs {
                if out.len() >= cap {
                    break;
                }
                if seen_urls.insert(u.clone()) {
                    out.push(u);
                }
            }
        }
    }
    out
}

struct StateLog {
    file: File,
}

type LoadedState = (StateLog, HashSet<String>, Vec<(Url, u32)>, usize);

impl StateLog {
    fn load_and_open(path: &Path) -> Result<LoadedState, ScrapeError> {
        let mut completed: HashSet<String> = HashSet::new();
        let mut queued_raw: Vec<(String, u32)> = Vec::new();
        let mut completed_ok = 0usize;

        if path.exists() {
            let f = File::open(path).map_err(|e| {
                ScrapeError::new(500, "state_read_failed", format!("{}: {e}", path.display()))
            })?;
            for line in StdBufReader::new(f).lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
                let url = v.get("url").and_then(Value::as_str).unwrap_or("");
                if url.is_empty() {
                    continue;
                }
                match kind {
                    "visited" => {
                        if completed.insert(url.to_string())
                            && v.get("status").and_then(Value::as_str) == Some("ok")
                        {
                            completed_ok += 1;
                        }
                    }
                    "queued" => {
                        let depth = v.get("depth").and_then(Value::as_u64).unwrap_or(0) as u32;
                        queued_raw.push((url.to_string(), depth));
                    }
                    _ => {}
                }
            }
        } else if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }

        let mut pending: Vec<(Url, u32)> = Vec::new();
        let mut seen_pending: HashSet<String> = HashSet::new();
        for (raw, depth) in queued_raw {
            if !completed.contains(&raw) && seen_pending.insert(raw.clone()) {
                if let Ok(u) = Url::parse(&raw) {
                    pending.push((u, depth));
                }
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| {
                ScrapeError::new(500, "state_write_failed", format!("{}: {e}", path.display()))
            })?;
        Ok((Self { file }, completed, pending, completed_ok))
    }

    fn record_queued(&mut self, key: &str, depth: u32) {
        let line = json!({ "type": "queued", "url": key, "depth": depth }).to_string();
        let _ = writeln!(self.file, "{line}");
        let _ = self.file.flush();
    }

    fn record_visited(&mut self, key: &str, status: &str) {
        let line = json!({ "type": "visited", "url": key, "status": status }).to_string();
        let _ = writeln!(self.file, "{line}");
        let _ = self.file.flush();
    }
}

pub async fn crawl<F>(
    engine: Arc<Engine>,
    start: &str,
    opts: &CrawlOptions,
    mut on_page: F,
) -> Result<CrawlOutcome, ScrapeError>
where
    F: FnMut(&Value),
{
    let seed = parse_url(start)?;
    let scope = Scope::new(&seed, opts)?;
    let limit = opts.effective_limit();
    let max_depth = opts.max_depth.unwrap_or(u32::MAX);

    let robots = if opts.ignore_robots_txt {
        Robots {
            robot: None,
            sitemaps: Vec::new(),
            delay: None,
        }
    } else {
        load_robots(&engine, &seed).await
    };

    let robots_delay = robots
        .delay
        .map(|d| Duration::from_secs_f32(d.clamp(0.0, 30.0)));
    let delay = opts
        .delay_ms
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .or(robots_delay);
    let concurrency = if delay.is_some() {
        1
    } else {
        opts.max_concurrency.unwrap_or(8).clamp(1, 64)
    };

    let mut frontier: VecDeque<(Url, u32)> = VecDeque::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut robots_blocked = Vec::new();
    let mut state_log: Option<StateLog> = None;
    let mut resumed_skipped = 0usize;

    if let Some(ref state_path) = opts.state_file {
        let (log, completed, pending, completed_ok) = StateLog::load_and_open(state_path)?;
        resumed_skipped = completed_ok;
        for key in completed {
            visited.insert(key);
        }
        for (u, depth) in pending {
            let key = canonical(&u);
            if visited.insert(key) {
                frontier.push_back((u, depth));
            }
        }
        state_log = Some(log);
    }

    let enqueue = |url: Url,
                   depth: u32,
                   frontier: &mut VecDeque<(Url, u32)>,
                   visited: &mut HashSet<String>,
                   blocked: &mut Vec<String>,
                   log: &mut Option<StateLog>| {
        let key = canonical(&url);
        if visited.contains(&key) {
            return;
        }
        if let Some(robot) = &robots.robot {
            if !robot.allowed(url.as_str()) {
                visited.insert(key.clone());
                if let Some(l) = log.as_mut() {
                    l.record_visited(&key, "robots_blocked");
                }
                blocked.push(url.to_string());
                return;
            }
        }
        visited.insert(key.clone());
        if let Some(l) = log.as_mut() {
            l.record_queued(&key, depth);
        }
        frontier.push_back((url, depth));
    };

    if opts.sitemap != "only" {
        enqueue(
            seed.clone(),
            0,
            &mut frontier,
            &mut visited,
            &mut robots_blocked,
            &mut state_log,
        );
    }
    if opts.sitemap != "skip" && resumed_skipped == 0 {
        let urls = sitemap_urls(&engine, &seed, &robots.sitemaps, limit * 4).await;
        for u in urls {
            if let Ok(parsed) = Url::parse(&u) {
                if scope.allows(&parsed) {
                    enqueue(
                        parsed,
                        1,
                        &mut frontier,
                        &mut visited,
                        &mut robots_blocked,
                        &mut state_log,
                    );
                }
            }
        }
    }

    let mut pages: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut in_flight = FuturesUnordered::new();
    let mut started = resumed_skipped;

    loop {
        while in_flight.len() < concurrency && started < limit {
            let Some((url, depth)) = frontier.pop_front() else {
                break;
            };
            started += 1;
            let engine = engine.clone();
            let scrape_opts = opts.scrape_options.clone();
            in_flight.push(async move {
                if let Some(d) = delay {
                    tokio::time::sleep(d).await;
                }
                let res = engine.scrape_with_links(url.as_str(), &scrape_opts).await;
                (url, depth, res)
            });
        }

        let Some((url, depth, res)) = in_flight.next().await else {
            break;
        };

        let key = canonical(&url);
        match res {
            Ok((doc, links)) => {
                if let Some(l) = state_log.as_mut() {
                    l.record_visited(&key, "ok");
                }
                on_page(&doc);
                pages.push(doc);
                if depth < max_depth && opts.sitemap != "only" {
                    for link in links {
                        if let Ok(parsed) = Url::parse(&link) {
                            if scope.allows(&parsed) {
                                enqueue(
                                    parsed,
                                    depth + 1,
                                    &mut frontier,
                                    &mut visited,
                                    &mut robots_blocked,
                                    &mut state_log,
                                );
                            }
                        }
                    }
                }
            }
            Err(e) => {
                started = started.saturating_sub(1);
                if let Some(l) = state_log.as_mut() {
                    l.record_visited(&key, "error");
                }
                errors.push(json!({
                    "url": url.to_string(),
                    "code": e.code,
                    "error": e.message,
                }));
            }
        }
    }

    Ok(CrawlOutcome {
        pages,
        errors,
        robots_blocked,
        resumed_skipped,
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MapOptions {
    pub search: Option<String>,
    pub limit: usize,
    pub max_pages: Option<usize>,
    pub include_subdomains: bool,
    pub sitemap: String,
    pub ignore_robots_txt: bool,
}

impl Default for MapOptions {
    fn default() -> Self {
        Self {
            search: None,
            limit: 1_000,
            max_pages: None,
            include_subdomains: false,
            sitemap: "include".into(),
            ignore_robots_txt: false,
        }
    }
}

pub async fn map(
    engine: Arc<Engine>,
    start: &str,
    opts: &MapOptions,
) -> Result<Vec<String>, ScrapeError> {
    let seed = parse_url(start)?;
    let limit = opts.max_pages.unwrap_or(opts.limit).clamp(1, 10_000);
    let seed_host = host_key(seed.host_str().unwrap_or("")).to_ascii_lowercase();
    let seed_domain = registrable(&seed_host);
    let search_lower = opts.search.as_deref().map(str::to_ascii_lowercase);

    let robots = if opts.ignore_robots_txt {
        Robots {
            robot: None,
            sitemaps: Vec::new(),
            delay: None,
        }
    } else {
        load_robots(&engine, &seed).await
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |raw: &str| {
        if out.len() >= limit {
            return;
        }
        let Ok(u) = Url::parse(raw) else {
            return;
        };
        if !matches!(u.scheme(), "http" | "https") || has_skipped_extension(&u) {
            return;
        }
        let h = u.host_str().unwrap_or("").to_ascii_lowercase();
        let same = host_key(&h) == seed_host
            || (opts.include_subdomains && registrable(&h) == seed_domain);
        if !same {
            return;
        }
        let key = canonical(&u);
        if let Some(ref needle) = search_lower {
            if !key.to_ascii_lowercase().contains(needle) {
                return;
            }
        }
        if seen.insert(key.clone()) {
            out.push(key);
        }
    };

    if opts.sitemap != "skip" {
        let s_urls = sitemap_urls(&engine, &seed, &robots.sitemaps, limit * 2).await;
        for u in s_urls {
            push(&u);
        }
    }

    if opts.sitemap != "only" {
        push(seed.as_str());
        if let Ok((_, links)) = engine
            .scrape_with_links(seed.as_str(), &ScrapeOptions::default())
            .await
        {
            for link in links {
                push(&link);
            }
        }
    }

    Ok(out)
}

fn file_name_for(url: &str, index: usize) -> String {
    let parsed = Url::parse(url).ok();
    let raw_slug = parsed
        .as_ref()
        .map(|u| {
            let p = u.path().trim_matches('/');
            if p.is_empty() {
                "index".to_string()
            } else {
                p.to_string()
            }
        })
        .unwrap_or_else(|| "page".to_string());
    let slug: String = raw_slug
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    let slug = slug.trim_matches('_');
    let slug = if slug.is_empty() { "page" } else { slug };
    let slug = if slug.len() > 100 { &slug[..100] } else { slug };
    format!("{:04}-{slug}.md", index + 1)
}

fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

fn yaml_string(value: &str) -> String {
    serde_json::to_string(&one_line(value)).unwrap_or_else(|_| "\"\"".to_string())
}

pub async fn write_pages(dir: &Path, pages: &[Value]) -> Result<Vec<String>, String> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut index = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let url = page
            .get("url")
            .and_then(Value::as_str)
            .or_else(|| page.pointer("/metadata/url").and_then(Value::as_str))
            .unwrap_or("");
        let title = page
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| page.pointer("/metadata/title").and_then(Value::as_str))
            .unwrap_or("");
        let md = page
            .get("markdown")
            .and_then(Value::as_str)
            .or_else(|| page.get("content").and_then(Value::as_str))
            .unwrap_or("");
        let digest = page
            .get("contentSha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = file_name_for(url, i);
        let body = format!(
            "---\nurl: {}\ntitle: {}\nsha256: {}\n---\n\n{md}\n",
            yaml_string(url),
            yaml_string(title),
            yaml_string(digest),
        );
        tokio::fs::write(dir.join(&name), body)
            .await
            .map_err(|e| format!("{name}: {e}"))?;
        index.push(format!("{name}\t{}\t{}", one_line(url), one_line(title)));
    }
    tokio::fs::write(dir.join("index.tsv"), format!("{}\n", index.join("\n")))
        .await
        .map_err(|e| format!("index.tsv: {e}"))?;
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(seed: &str, opts: CrawlOptions) -> Scope {
        Scope::new(&Url::parse(seed).unwrap(), &opts).unwrap()
    }

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn scope_prefix_and_regex_filtering() {
        let s = scope("https://example.com/docs/", CrawlOptions::default());
        assert!(s.allows(&u("https://example.com/docs/intro")));
        assert!(!s.allows(&u("https://example.com/blog/post")));
        assert!(!s.allows(&u("https://other.com/docs/intro")));

        let s2 = scope(
            "https://example.com/docs/",
            CrawlOptions {
                crawl_entire_domain: true,
                allow_subdomains: true,
                exclude_paths: vec!["^/private".into()],
                ..Default::default()
            },
        );
        assert!(s2.allows(&u("https://example.com/blog/post")));
        assert!(s2.allows(&u("https://sub.example.com/x")));
        assert!(!s2.allows(&u("https://example.com/private/a")));
        assert!(!s2.allows(&u("https://example.com/logo.png")));
    }

    #[test]
    fn canonical_strips_fragment_and_trailing_slash() {
        assert_eq!(canonical(&u("https://a.dev/x/#top")), "https://a.dev/x");
        assert_eq!(canonical(&u("https://a.dev/")), "https://a.dev/");
    }
}
