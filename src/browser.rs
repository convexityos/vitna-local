//! Lightweight headless Chrome / Chromium / Edge rendering over Chrome DevTools
//! Protocol (CDP). Never downloads a browser; lazily launches one shared system
//! browser process per Engine and multiplexes pages across isolated incognito
//! BrowserContexts (tabs) with crash recovery, Page.loadEventFired sync, and
//! optional CSS selector waiting.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Semaphore};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::guard::{self, NetworkPolicy};

/// Heuristic check for pages whose plain HTTP response is an empty JS shell.
pub fn needs_browser(html: &str, extracted_text: &str) -> bool {
    let text_len = extracted_text.trim().len();
    let lower = html.to_ascii_lowercase();
    if text_len < 120
        && (lower.contains("id=\"root\"")
            || lower.contains("id=\"app\"")
            || lower.contains("id=\"__next\"")
            || lower.contains("__nuxt")
            || lower.contains("enable javascript")
            || lower.contains("requires javascript")
            || lower.contains("please enable javascript"))
    {
        return true;
    }
    if text_len < 40 && lower.contains("<script") && lower.contains("<body") {
        return true;
    }
    false
}

pub fn find_chrome_binary() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("VITNA_CHROME_PATH") {
        let p = PathBuf::from(custom);
        if p.is_file() {
            return Some(p);
        }
    }
    #[cfg(target_os = "windows")]
    let candidates = [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    ];
    #[cfg(target_os = "macos")]
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ];
    #[cfg(target_os = "linux")]
    let candidates = [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

struct RunningChrome {
    child: Child,
    ws_url: String,
    profile_dir: PathBuf,
}

impl Drop for RunningChrome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

pub struct RenderedPage {
    pub html: String,
    pub final_url: Url,
    pub screenshot_base64: Option<String>,
}

pub struct BrowserPool {
    chrome_path: PathBuf,
    policy: NetworkPolicy,
    running: Mutex<Option<RunningChrome>>,
    slots: Arc<Semaphore>,
    max_slots: usize,
}

impl BrowserPool {
    pub fn new(policy: NetworkPolicy) -> Option<Self> {
        let chrome_path = find_chrome_binary()?;
        let max_slots = std::env::var("VITNA_LOCAL_BROWSER_SLOTS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(4)
            .clamp(1, 8);
        Some(Self {
            chrome_path,
            policy,
            running: Mutex::new(None),
            slots: Arc::new(Semaphore::new(max_slots)),
            max_slots,
        })
    }

    pub fn max_slots(&self) -> usize {
        self.max_slots
    }

    async fn invalidate(&self, failed_ws: &str) {
        let mut guard = self.running.lock().await;
        if let Some(ref chrome) = *guard {
            if chrome.ws_url == failed_ws {
                *guard = None;
            }
        }
    }

    async fn ensure_ws_url(&self) -> Result<String, String> {
        let mut guard = self.running.lock().await;
        if let Some(ref mut chrome) = *guard {
            match chrome.child.try_wait() {
                Ok(None) => return Ok(chrome.ws_url.clone()),
                _ => {
                    // Browser exited unexpectedly; drop and respawn cleanly.
                    *guard = None;
                }
            }
        }
        let profile_dir =
            std::env::temp_dir().join(format!("vitna-local-chrome-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&profile_dir)
            .map_err(|e| format!("failed creating temp Chrome profile: {e}"))?;

        let mut child = Command::new(&self.chrome_path)
            .arg("--headless=new")
            .arg("--disable-gpu")
            .arg("--disable-extensions")
            .arg("--disable-background-networking")
            .arg("--disable-dev-shm-usage")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("about:blank")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                format!(
                    "failed to launch Chrome at {}: {e}",
                    self.chrome_path.display()
                )
            })?;

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Chrome stderr unavailable".to_string())?;
        let mut lines = BufReader::new(stderr).lines();
        let ws_url = tokio::time::timeout(Duration::from_secs(10), async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(idx) = line.find("DevTools listening on ") {
                    return Ok(line[idx + "DevTools listening on ".len()..]
                        .trim()
                        .to_string());
                }
            }
            Err("Chrome exited before reporting DevTools WebSocket URL".to_string())
        })
        .await
        .map_err(|_| "timed out waiting for Chrome DevTools startup".to_string())??;

        *guard = Some(RunningChrome {
            child,
            ws_url: ws_url.clone(),
            profile_dir,
        });
        Ok(ws_url)
    }

    pub async fn render(
        &self,
        url: &Url,
        wait_for_ms: Option<u64>,
        wait_for_selector: Option<&str>,
        screenshot: bool,
        timeout: Duration,
    ) -> Result<RenderedPage, String> {
        guard::check_url(url, self.policy).map_err(|b| b.0)?;
        let _permit = self
            .slots
            .acquire()
            .await
            .map_err(|_| "browser pool closed".to_string())?;
        let browser_ws = self.ensure_ws_url().await?;

        let connect_res = tokio_tungstenite::connect_async(&browser_ws).await;
        let (mut ws, _) = match connect_res {
            Ok(pair) => pair,
            Err(_) => {
                // Retry once after respawning a crashed browser instance.
                self.invalidate(&browser_ws).await;
                let fresh_ws = self.ensure_ws_url().await?;
                tokio_tungstenite::connect_async(&fresh_ws)
                    .await
                    .map_err(|e| format!("CDP connect failed after respawn: {e}"))?
            }
        };

        let result = tokio::time::timeout(timeout, async {
            let mut next_id = 1u64;
            let mut send_cmd = |method: &str, params: Value, session_id: Option<&str>| {
                let id = next_id;
                next_id += 1;
                let mut msg = json!({ "id": id, "method": method, "params": params });
                if let Some(sid) = session_id {
                    msg["sessionId"] = Value::String(sid.to_string());
                }
                (id, msg)
            };

            // Create an isolated incognito BrowserContext so cookies and storage never bleed across tabs.
            let (id, msg) = send_cmd("Target.createBrowserContext", json!({ "disposeOnDetach": true }), None);
            let ctx_id = cdp_rpc(&mut ws, id, msg)
                .await
                .ok()
                .and_then(|v| v.pointer("/browserContextId").and_then(Value::as_str).map(str::to_string));

            let mut target_params = json!({ "url": "about:blank" });
            if let Some(ref cid) = ctx_id {
                target_params["browserContextId"] = Value::String(cid.clone());
            }
            let (id, msg) = send_cmd("Target.createTarget", target_params, None);
            let created = cdp_rpc(&mut ws, id, msg).await?;
            let target_id = created
                .pointer("/targetId")
                .and_then(Value::as_str)
                .ok_or_else(|| "Target.createTarget missing targetId".to_string())?
                .to_string();

            let page_res: Result<RenderedPage, String> = async {
                let (id, msg) = send_cmd(
                    "Target.attachToTarget",
                    json!({ "targetId": target_id, "flatten": true }),
                    None,
                );
                let attached = cdp_rpc(&mut ws, id, msg).await?;
                let sid = attached
                    .pointer("/sessionId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Target.attachToTarget missing sessionId".to_string())?
                    .to_string();

                let (id, msg) = send_cmd("Page.enable", json!({}), Some(&sid));
                let _ = cdp_rpc(&mut ws, id, msg).await?;

                let (id, msg) = send_cmd(
                    "Page.navigate",
                    json!({ "url": url.as_str() }),
                    Some(&sid),
                );
                let _ = cdp_rpc(&mut ws, id, msg).await?;

                // Wait for Page.loadEventFired (bounded so streaming pages do not hang).
                let load_wait = timeout.min(Duration::from_secs(8));
                let _ = wait_for_event(&mut ws, &sid, "Page.loadEventFired", load_wait).await;

                // Optional CSS selector waitFor polling.
                if let Some(selector) = wait_for_selector.filter(|s| !s.trim().is_empty()) {
                    let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"body\"".into());
                    let check_expr = format!("Boolean(document.querySelector({sel_json}))");
                    let deadline = Instant::now() + timeout.min(Duration::from_secs(8));
                    while Instant::now() < deadline {
                        let (id, msg) = send_cmd(
                            "Runtime.evaluate",
                            json!({ "expression": check_expr, "returnByValue": true }),
                            Some(&sid),
                        );
                        if let Ok(eval) = cdp_rpc(&mut ws, id, msg).await {
                            if eval.pointer("/result/value").and_then(Value::as_bool) == Some(true) {
                                break;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }

                // Short post-load settle window for microtask/framework hydration.
                let settle_ms = wait_for_ms.unwrap_or(180).clamp(50, 15_000);
                tokio::time::sleep(Duration::from_millis(settle_ms)).await;

                let expr = r#"(() => {
                    return JSON.stringify({
                        url: location.href,
                        html: document.documentElement ? document.documentElement.outerHTML : ''
                    });
                })()"#;
                let (id, msg) = send_cmd(
                    "Runtime.evaluate",
                    json!({ "expression": expr, "returnByValue": true }),
                    Some(&sid),
                );
                let eval = cdp_rpc(&mut ws, id, msg).await?;
                let raw_str = eval
                    .pointer("/result/value")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Runtime.evaluate returned no document payload".to_string())?;
                let parsed: Value = serde_json::from_str(raw_str)
                    .map_err(|e| format!("invalid DOM payload from browser: {e}"))?;

                let final_url_str = parsed
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or(url.as_str());
                let final_url = Url::parse(final_url_str).unwrap_or_else(|_| url.clone());
                guard::check_url(&final_url, self.policy).map_err(|b| b.0)?;
                let html = parsed
                    .get("html")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();

                let screenshot_base64 = if screenshot {
                    let (id, msg) = send_cmd(
                        "Page.captureScreenshot",
                        json!({ "format": "png" }),
                        Some(&sid),
                    );
                    let shot = cdp_rpc(&mut ws, id, msg).await?;
                    shot.pointer("/data")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                } else {
                    None
                };

                Ok(RenderedPage {
                    html,
                    final_url,
                    screenshot_base64,
                })
            }
            .await;

            // Always close tab and dispose incognito context to prevent tab/memory leaks.
            let (id, msg) = send_cmd("Target.closeTarget", json!({ "targetId": target_id }), None);
            let _ = cdp_rpc(&mut ws, id, msg).await;
            if let Some(cid) = ctx_id {
                let (id, msg) = send_cmd(
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": cid }),
                    None,
                );
                let _ = cdp_rpc(&mut ws, id, msg).await;
            }

            page_res
        })
        .await
        .map_err(|_| "browser render timed out".to_string())?;

        result
    }
}

async fn wait_for_event<S>(
    ws: &mut S,
    session_id: &str,
    event_name: &str,
    max_wait: Duration,
) -> bool
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    tokio::time::timeout(max_wait, async {
        while let Some(Ok(frame)) = ws.next().await {
            if let Message::Text(txt) = frame {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    if v.get("method").and_then(Value::as_str) == Some(event_name)
                        && v.get("sessionId").and_then(Value::as_str) == Some(session_id)
                    {
                        return true;
                    }
                }
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

async fn cdp_rpc<S>(ws: &mut S, id: u64, msg: Value) -> Result<Value, String>
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    ws.send(Message::Text(msg.to_string().into()))
        .await
        .map_err(|e| format!("CDP send error: {e}"))?;
    while let Some(frame) = ws.next().await {
        let frame = frame.map_err(|e| format!("CDP recv error: {e}"))?;
        if let Message::Text(txt) = frame {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    if let Some(err) = v.get("error") {
                        return Err(format!("CDP error: {err}"));
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        }
    }
    Err("CDP connection closed before response".to_string())
}
