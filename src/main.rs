#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

use vitna_local::bench;
use vitna_local::crawl::{self, CrawlOptions, MapOptions};
use vitna_local::diff;
use vitna_local::documents::{OcrConfig, DEFAULT_OCR_MAX_PAGES, DEFAULT_OCR_TIMEOUT_MS};
use vitna_local::extract::{self, ExtractOptions, LlmConfig};
use vitna_local::guard::NetworkPolicy;
use vitna_local::init;
use vitna_local::mcp;
use vitna_local::safety::{InjectionMode, RedactOption};
use vitna_local::scrape::{BrowserMode, CloudConfig, Engine, EngineConfig, ScrapeOptions};
use vitna_local::serve::{self, ServeConfig};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliBrowser {
    Auto,
    Never,
    Always,
}

impl From<CliBrowser> for BrowserMode {
    fn from(b: CliBrowser) -> Self {
        match b {
            CliBrowser::Auto => BrowserMode::Auto,
            CliBrowser::Never => BrowserMode::Never,
            CliBrowser::Always => BrowserMode::Always,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliInjection {
    Scan,
    Strip,
}

impl From<CliInjection> for InjectionMode {
    fn from(i: CliInjection) -> Self {
        match i {
            CliInjection::Scan => InjectionMode::Scan,
            CliInjection::Strip => InjectionMode::Strip,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "vitna-local",
    version,
    about = "Single-binary Rust web reader, crawler, mapper, local Web API v1 server, and native stdio MCP server."
)]
struct Cli {
    /// Browser rendering mode: auto (HTTP first, Chrome on JS shells), never, or always.
    #[arg(long, alias = "render", env = "VITNA_LOCAL_BROWSER", default_value = "auto", global = true)]
    browser: CliBrowser,

    /// Refuse localhost and RFC1918 private network addresses.
    #[arg(long, global = true)]
    public_only: bool,

    /// Override User-Agent header.
    #[arg(long, env = "VITNA_LOCAL_USER_AGENT", global = true)]
    user_agent: Option<String>,

    /// Opt-in absolute path to a local OCR executable for scanned image-only PDFs.
    #[arg(long, env = "VITNA_LOCAL_OCR_CMD", global = true)]
    ocr_cmd: Option<PathBuf>,

    /// Timeout in milliseconds for each local --ocr-cmd invocation.
    #[arg(long, env = "VITNA_LOCAL_OCR_TIMEOUT_MS", default_value_t = DEFAULT_OCR_TIMEOUT_MS, global = true)]
    ocr_timeout_ms: u64,

    /// Maximum pages passed to --ocr-cmd for scanned PDFs.
    #[arg(long, env = "VITNA_LOCAL_OCR_MAX_PAGES", default_value_t = DEFAULT_OCR_MAX_PAGES, global = true)]
    ocr_max_pages: usize,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Scrape / read one or more URLs into clean Markdown, text, or HTML.
    #[command(alias = "read")]
    Scrape {
        urls: Vec<String>,
        /// Print only Markdown instead of JSON.
        #[arg(long)]
        markdown: bool,
        /// Output format (markdown, text, html, rawHtml).
        #[arg(long, default_value = "markdown")]
        format: String,
        /// Keep full page chrome (nav, header, footer, aside).
        #[arg(long)]
        full_page: bool,
        /// Per-page timeout in milliseconds.
        #[arg(long, default_value_t = 30_000)]
        timeout: u64,
        /// Optional CSS selector to wait for when rendering in Chrome CDP.
        #[arg(long)]
        wait_for: Option<String>,
        /// Prompt-injection guard mode (scan or strip).
        #[arg(long)]
        injection: Option<CliInjection>,
        /// Redact PII (email, phone, card, iban, ssn, ip).
        #[arg(long)]
        redact: bool,
    },

    /// Crawl a site concurrently in Rust and output JSON, streaming JSONL, or Markdown files.
    Crawl {
        url: String,
        /// Maximum pages to crawl.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Maximum link depth from the seed URL.
        #[arg(long)]
        max_depth: Option<u32>,
        /// Concurrent requests in flight (1 to 64).
        #[arg(long, default_value_t = 8)]
        concurrency: usize,
        /// Follow links anywhere on the starting domain (not just under seed path).
        #[arg(long)]
        entire_domain: bool,
        /// Include subdomains of the registrable domain.
        #[arg(long)]
        allow_subdomains: bool,
        /// Path regexes to include (repeatable).
        #[arg(long = "include")]
        include_paths: Vec<String>,
        /// Path regexes to exclude (repeatable).
        #[arg(long = "exclude")]
        exclude_paths: Vec<String>,
        /// Sitemap handling: include, skip, or only.
        #[arg(long, default_value = "include")]
        sitemap: String,
        /// Ignore robots.txt rules.
        #[arg(long)]
        ignore_robots: bool,
        /// Polite delay in milliseconds between requests (forces concurrency 1).
        #[arg(long)]
        delay_ms: Option<u64>,
        /// Write one YAML-frontmatter Markdown file per page + index.tsv to this directory.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Stream one JSON object per crawled page to this JSONL file (or '-' for stdout). Appends when resuming.
        #[arg(long)]
        jsonl: Option<PathBuf>,
        /// Persist and resume frontier state from this append-only checkpoint file.
        #[arg(long)]
        state: Option<PathBuf>,
        /// Prompt-injection guard mode (scan or strip).
        #[arg(long)]
        injection: Option<CliInjection>,
        /// Redact PII on every crawled page.
        #[arg(long)]
        redact: bool,
    },

    /// Extract structured JSON from a URL via CSS selectors, JSON-LD, tables, or optional BYOK/local LLM.
    Extract {
        url: String,
        /// Field selector in `name=css` form (supports `css::attr(href)` and `css[]`; repeatable).
        #[arg(long = "selector", short = 's')]
        selectors: Vec<String>,
        /// Path to a JSON Schema file.
        #[arg(long)]
        schema: Option<PathBuf>,
        /// Optional extraction prompt (used when an LLM endpoint is configured).
        #[arg(long)]
        prompt: Option<String>,
        /// Include extracted HTML tables.
        #[arg(long)]
        tables: bool,
        /// Optional OpenAI-compatible LLM base URL (e.g. http://127.0.0.1:11434/v1).
        #[arg(long, env = "VITNA_LOCAL_LLM_URL")]
        llm_url: Option<String>,
        /// Optional model name for --llm-url.
        #[arg(long, env = "VITNA_LOCAL_LLM_MODEL")]
        llm_model: Option<String>,
        /// Optional bearer key for --llm-url.
        #[arg(long, env = "VITNA_LOCAL_LLM_KEY")]
        llm_key: Option<String>,
    },

    /// Compute a structural Markdown diff between two URLs or local snapshot files.
    Diff {
        /// Before URL or local file path.
        before: String,
        /// After URL or local file path.
        after: String,
        /// Print only the unified diff text instead of JSON.
        #[arg(long)]
        unified: bool,
    },

    /// List URLs on a website from its XML sitemaps and start page links.
    Map {
        url: String,
        /// Keep only URLs containing this substring.
        #[arg(long)]
        search: Option<String>,
        /// Maximum URLs to return.
        #[arg(long, default_value_t = 1000)]
        limit: usize,
        /// Include subdomains.
        #[arg(long)]
        include_subdomains: bool,
        /// Sitemap handling: include, skip, or only.
        #[arg(long, default_value = "include")]
        sitemap: String,
        /// Ignore robots.txt.
        #[arg(long)]
        ignore_robots: bool,
    },

    /// Serve Vitna Web API v1 routes locally on localhost:8790.
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        host: IpAddr,
        #[arg(long, default_value_t = 8790)]
        port: u16,
        /// Bearer token (required when binding a non-loopback address).
        #[arg(long, env = "VITNA_LOCAL_TOKEN")]
        token: Option<String>,
        /// Allow callers to reach localhost and private LAN addresses.
        #[arg(long, env = "VITNA_LOCAL_ALLOW_PRIVATE")]
        allow_private: bool,
        /// Additional Host headers to accept.
        #[arg(long)]
        allowed_host: Vec<String>,
        /// Optional SQLite database file path for durable crawl job persistence across restarts.
        #[arg(long, env = "VITNA_LOCAL_DB")]
        db: Option<PathBuf>,
    },

    /// Run the native Rust MCP server over stdio (no Node.js required).
    Mcp,

    /// Register `vitna-local mcp` into Claude Code, Claude Desktop, Cursor, Windsurf, Gemini CLI, and Codex.
    Init {
        /// Preview changes without modifying config files.
        #[arg(long)]
        dry_run: bool,
        /// Configure a single agent (claude-code, claude-desktop, cursor, windsurf, gemini, codex).
        #[arg(long)]
        agent: Option<String>,
        /// Allow private network addresses in the registered MCP server (default is --public-only).
        #[arg(long)]
        allow_private: bool,
    },

    /// Run a reproducible local 100-page HTTP crawl benchmark and print measured timings and RSS memory.
    Bench {
        /// Number of pages to serve and crawl locally.
        #[arg(long, default_value_t = 100)]
        pages: usize,
        /// Concurrent crawl workers (1 to 64).
        #[arg(long, default_value_t = 16)]
        concurrency: usize,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(cli).await {
        eprintln!("vitna-local error: {err}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    let cloud = CloudConfig::default();
    let ocr = match cli.ocr_cmd {
        Some(cmd) => Some(
            OcrConfig::new(cmd, cli.ocr_timeout_ms, cli.ocr_max_pages)
                .map_err(|e| e.to_string())?,
        ),
        None => None,
    };

    match cli.command {
        Commands::Init {
            dry_run,
            agent,
            allow_private,
        } => {
            let actions = init::run_init(agent.as_deref(), dry_run, !allow_private)?;
            if actions.is_empty() {
                println!("No matching AI agent config directories found. Pass --agent <name> to create one.");
            } else {
                for a in actions {
                    println!("{:<15} {} -> {}", a.agent, a.path.display(), a.status);
                }
            }
            Ok(())
        }
        Commands::Bench { pages, concurrency } => {
            let rep = bench::run_bench(pages, concurrency).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?
            );
            if !rep.verified {
                return Err("benchmark verification failed".into());
            }
            Ok(())
        }
        Commands::Serve {
            host,
            port,
            token,
            allow_private,
            allowed_host,
            db,
        } => {
            let policy = if allow_private && !cli.public_only {
                NetworkPolicy::AllowPrivate
            } else {
                NetworkPolicy::PublicOnly
            };
            let engine = Arc::new(Engine::new(EngineConfig {
                policy,
                user_agent: cli.user_agent,
                browser: cli.browser.into(),
                cloud: cloud.clone(),
                ocr,
            })?);
            let addr = SocketAddr::new(host, port);
            serve::run(
                engine,
                ServeConfig {
                    addr,
                    token,
                    allowed_hosts: allowed_host,
                    cloud,
                    db_path: db,
                },
            )
            .await
        }
        Commands::Mcp => {
            let policy = if cli.public_only {
                NetworkPolicy::PublicOnly
            } else {
                NetworkPolicy::AllowPrivate
            };
            let engine = Arc::new(Engine::new(EngineConfig {
                policy,
                user_agent: cli.user_agent,
                browser: cli.browser.into(),
                cloud,
                ocr,
            })?);
            mcp::run_stdio(engine).await
        }
        Commands::Scrape {
            urls,
            markdown,
            format,
            full_page,
            timeout,
            wait_for,
            injection,
            redact,
        } => {
            if urls.is_empty() {
                return Err("Provide at least one URL.".into());
            }
            let policy = if cli.public_only {
                NetworkPolicy::PublicOnly
            } else {
                NetworkPolicy::AllowPrivate
            };
            let engine = Engine::new(EngineConfig {
                policy,
                user_agent: cli.user_agent,
                browser: cli.browser.into(),
                cloud,
                ocr,
            })?;
            let opts = ScrapeOptions {
                format: Some(format),
                only_main_content: !full_page,
                timeout_ms: Some(timeout),
                wait_for_selector: wait_for,
                injection: injection.map(Into::into),
                redact: if redact {
                    Some(RedactOption::All(true))
                } else {
                    None
                },
                ..Default::default()
            };
            for (idx, u) in urls.iter().enumerate() {
                let doc = engine.scrape(u, &opts).await.map_err(|e| e.message)?;
                if markdown {
                    if idx > 0 {
                        println!("\n---\n");
                    }
                    println!(
                        "{}",
                        doc.get("markdown")
                            .or_else(|| doc.get("content"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                    );
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?
                    );
                }
            }
            Ok(())
        }
        Commands::Crawl {
            url,
            limit,
            max_depth,
            concurrency,
            entire_domain,
            allow_subdomains,
            include_paths,
            exclude_paths,
            sitemap,
            ignore_robots,
            delay_ms,
            out,
            jsonl,
            state,
            injection,
            redact,
        } => {
            let policy = if cli.public_only {
                NetworkPolicy::PublicOnly
            } else {
                NetworkPolicy::AllowPrivate
            };
            let engine = Arc::new(Engine::new(EngineConfig {
                policy,
                user_agent: cli.user_agent,
                browser: cli.browser.into(),
                cloud,
                ocr,
            })?);
            let opts = CrawlOptions {
                limit,
                max_pages: Some(limit),
                max_depth,
                max_concurrency: Some(concurrency),
                crawl_entire_domain: entire_domain,
                allow_subdomains,
                include_paths,
                exclude_paths,
                sitemap,
                ignore_robots_txt: ignore_robots,
                delay_ms,
                state_file: state,
                scrape_options: ScrapeOptions {
                    only_main_content: true,
                    injection: injection.map(Into::into),
                    redact: if redact {
                        Some(RedactOption::All(true))
                    } else {
                        None
                    },
                    ..Default::default()
                },
                ..Default::default()
            };

            let jsonl_is_stdout = jsonl
                .as_ref()
                .map(|p| p.as_os_str() == "-")
                .unwrap_or(false);
            let mut jsonl_writer = if let Some(ref path) = jsonl {
                if jsonl_is_stdout {
                    None
                } else {
                    if let Some(parent) = path.parent() {
                        if !parent.as_os_str().is_empty() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                    }
                    let f = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    Some(f)
                }
            } else {
                None
            };

            let outcome = crawl::crawl(engine, &url, &opts, |doc| {
                if jsonl_is_stdout {
                    if let Ok(line) = serde_json::to_string(doc) {
                        println!("{line}");
                    }
                } else if let Some(ref mut f) = jsonl_writer {
                    if let Ok(line) = serde_json::to_string(doc) {
                        let _ = writeln!(f, "{line}");
                        let _ = f.flush();
                    }
                }
            })
            .await
            .map_err(|e| e.message)?;

            if let Some(dir) = out {
                let index = crawl::write_pages(&dir, &outcome.pages).await?;
                println!(
                    "Wrote {} pages to {} ({} errors, {} robots-blocked, {} resumed-skipped)",
                    index.len(),
                    dir.display(),
                    outcome.errors.len(),
                    outcome.robots_blocked.len(),
                    outcome.resumed_skipped
                );
            } else if let Some(path) = jsonl {
                if !jsonl_is_stdout {
                    println!(
                        "Streamed {} pages to {} ({} errors, {} robots-blocked, {} resumed-skipped)",
                        outcome.pages.len(),
                        path.display(),
                        outcome.errors.len(),
                        outcome.robots_blocked.len(),
                        outcome.resumed_skipped
                    );
                }
            } else {
                let payload = json!({
                    "url": url,
                    "pages": outcome.pages,
                    "errors": outcome.errors,
                    "robotsBlocked": outcome.robots_blocked,
                    "counts": {
                        "completed": outcome.pages.len(),
                        "failed": outcome.errors.len(),
                        "resumedSkipped": outcome.resumed_skipped,
                    }
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                );
            }
            Ok(())
        }
        Commands::Extract {
            url,
            selectors,
            schema,
            prompt,
            tables,
            llm_url,
            llm_model,
            llm_key,
        } => {
            let policy = if cli.public_only {
                NetworkPolicy::PublicOnly
            } else {
                NetworkPolicy::AllowPrivate
            };
            let engine = Engine::new(EngineConfig {
                policy,
                user_agent: cli.user_agent,
                browser: cli.browser.into(),
                cloud,
                ocr,
            })?;
            let mut sel_map = BTreeMap::new();
            for item in selectors {
                let Some((k, v)) = item.split_once('=') else {
                    return Err(format!("Invalid --selector '{item}': expected name=css."));
                };
                sel_map.insert(k.trim().to_string(), v.trim().to_string());
            }
            let schema_val = if let Some(path) = schema {
                let raw = std::fs::read_to_string(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                Some(serde_json::from_str(&raw).map_err(|e| format!("invalid schema JSON: {e}"))?)
            } else {
                None
            };
            let llm = if llm_url.is_some() || llm_model.is_some() {
                Some(LlmConfig {
                    base_url: llm_url,
                    model: llm_model,
                    api_key: llm_key,
                })
            } else {
                None
            };
            let opts = ExtractOptions {
                selectors: sel_map,
                schema: schema_val,
                prompt,
                include_tables: tables,
                llm,
            };
            let (final_url, raw_html, md) = engine
                .fetch_html_and_markdown(&url, &ScrapeOptions::default())
                .await
                .map_err(|e| e.message)?;
            let res = extract::extract_with_optional_llm(&final_url, &raw_html, &md, &opts).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&res).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        Commands::Diff {
            before,
            after,
            unified,
        } => {
            let policy = if cli.public_only {
                NetworkPolicy::PublicOnly
            } else {
                NetworkPolicy::AllowPrivate
            };
            let engine = Engine::new(EngineConfig {
                policy,
                user_agent: cli.user_agent,
                browser: cli.browser.into(),
                cloud,
                ocr,
            })?;
            let before_md = load_diff_input(&engine, &before).await?;
            let after_md = load_diff_input(&engine, &after).await?;
            let rep = diff::diff_markdown(&before_md, &after_md, &before, &after);
            if unified {
                print!("{}", rep.unified);
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?
                );
            }
            Ok(())
        }
        Commands::Map {
            url,
            search,
            limit,
            include_subdomains,
            sitemap,
            ignore_robots,
        } => {
            let policy = if cli.public_only {
                NetworkPolicy::PublicOnly
            } else {
                NetworkPolicy::AllowPrivate
            };
            let engine = Arc::new(Engine::new(EngineConfig {
                policy,
                user_agent: cli.user_agent,
                browser: cli.browser.into(),
                cloud,
                ocr,
            })?);
            let opts = MapOptions {
                search,
                limit,
                max_pages: Some(limit),
                include_subdomains,
                sitemap,
                ignore_robots_txt: ignore_robots,
            };
            let urls = crawl::map(engine, &url, &opts)
                .await
                .map_err(|e| e.message)?;
            for u in urls {
                println!("{u}");
            }
            Ok(())
        }
    }
}

async fn load_diff_input(engine: &Engine, spec: &str) -> Result<String, String> {
    if spec.starts_with("http://") || spec.starts_with("https://") {
        let doc = engine
            .scrape(spec, &ScrapeOptions::default())
            .await
            .map_err(|e| e.message)?;
        Ok(doc
            .get("markdown")
            .or_else(|| doc.get("content"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    } else {
        std::fs::read_to_string(spec).map_err(|e| format!("{spec}: {e}"))
    }
}
