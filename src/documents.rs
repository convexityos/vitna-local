//! Pure-Rust binary document sniffing and text/markdown extraction for PDF,
//! DOCX, XLSX, and PPTX payloads without external system binaries, plus an
//! opt-in local `--ocr-cmd` bridge for scanned image-only PDFs.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use url::Url;
use zip::ZipArchive;

pub const DEFAULT_OCR_TIMEOUT_MS: u64 = 30_000;
pub const MIN_OCR_TIMEOUT_MS: u64 = 50;
pub const MAX_OCR_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_OCR_MAX_PAGES: usize = 20;
pub const MAX_OCR_MAX_PAGES: usize = 500;
pub const MAX_OCR_STDOUT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_OCR_STDERR_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocKind {
    Pdf,
    Docx,
    Xlsx,
    Pptx,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OcrMetadata {
    pub used: bool,
    pub engine: String,
    pub pages: usize,
}

#[derive(Debug, Clone)]
pub struct ParsedDocument {
    pub markdown: String,
    pub title: Option<String>,
    pub pages: Option<u32>,
    pub pages_needing_ocr: usize,
    pub ocr: Option<OcrMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrError {
    InvalidConfig(String),
    Timeout(String),
    OutputTooLarge(String),
    Execution(String),
    InvalidOutput(String),
}

impl fmt::Display for OcrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OcrError::InvalidConfig(m)
            | OcrError::Timeout(m)
            | OcrError::OutputTooLarge(m)
            | OcrError::Execution(m)
            | OcrError::InvalidOutput(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for OcrError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentError {
    Parse(String),
    Ocr(OcrError),
}

impl fmt::Display for DocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DocumentError::Parse(m) => write!(f, "{m}"),
            DocumentError::Ocr(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DocumentError {}

#[derive(Debug, Clone)]
pub struct OcrConfig {
    pub cmd: PathBuf,
    pub timeout: Duration,
    pub max_pages: usize,
}

/// Fail-closed validation for an explicit local `--ocr-cmd` executable path.
pub fn validate_ocr_cmd_path(path: &Path) -> Result<(), OcrError> {
    let raw = path
        .to_str()
        .ok_or_else(|| OcrError::InvalidConfig("--ocr-cmd path must be valid UTF-8".into()))?;
    if raw.trim().is_empty() {
        return Err(OcrError::InvalidConfig(
            "--ocr-cmd path must not be empty".into(),
        ));
    }
    if raw.chars().any(|c| c.is_control()) {
        return Err(OcrError::InvalidConfig(
            "--ocr-cmd path must not contain control characters".into(),
        ));
    }
    if !path.is_absolute() {
        return Err(OcrError::InvalidConfig(format!(
            "--ocr-cmd must be an absolute path, got '{}'",
            path.display()
        )));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(OcrError::InvalidConfig(
                "--ocr-cmd path must not contain parent directory traversal ('..')".into(),
            ));
        }
        #[cfg(windows)]
        if let Component::Prefix(prefix) = comp {
            use std::path::Prefix;
            match prefix.kind() {
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {}
                _ => {
                    return Err(OcrError::InvalidConfig(
                        "--ocr-cmd must reference a local drive path (UNC and device paths are refused)"
                            .into(),
                    ));
                }
            }
        }
    }

    let meta = std::fs::metadata(path).map_err(|e| {
        OcrError::InvalidConfig(format!(
            "--ocr-cmd executable '{}' is not accessible: {e}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(OcrError::InvalidConfig(format!(
            "--ocr-cmd '{}' must point to a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o111) == 0 {
            return Err(OcrError::InvalidConfig(format!(
                "--ocr-cmd '{}' is not executable",
                path.display()
            )));
        }
    }
    Ok(())
}

impl OcrConfig {
    pub fn new(
        cmd: impl Into<PathBuf>,
        timeout_ms: u64,
        max_pages: usize,
    ) -> Result<Self, OcrError> {
        let cmd = cmd.into();
        validate_ocr_cmd_path(&cmd)?;
        if timeout_ms < MIN_OCR_TIMEOUT_MS {
            return Err(OcrError::InvalidConfig(format!(
                "--ocr-timeout-ms must be at least {MIN_OCR_TIMEOUT_MS}"
            )));
        }
        if max_pages == 0 {
            return Err(OcrError::InvalidConfig(
                "--ocr-max-pages must be at least 1".into(),
            ));
        }
        Ok(Self {
            cmd,
            timeout: Duration::from_millis(timeout_ms.min(MAX_OCR_TIMEOUT_MS)),
            max_pages: max_pages.min(MAX_OCR_MAX_PAGES),
        })
    }
}

struct TempDirGuard {
    dir: PathBuf,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct RawOcrOutput {
    engine: String,
    pages: Vec<(u32, String)>,
}

async fn read_pipe_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> Result<(Vec<u8>, bool), String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|e| format!("failed reading OCR process pipe: {e}"))?;
        if n == 0 {
            return Ok((buf, false));
        }
        if buf.len() + n > limit {
            let take = limit.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..take]);
            return Ok((buf, true));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn parse_ocr_json(
    raw: &[u8],
    fallback_engine: &str,
    max_pages: usize,
) -> Result<RawOcrOutput, OcrError> {
    let val: Value = serde_json::from_slice(raw)
        .map_err(|e| OcrError::InvalidOutput(format!("OCR command returned invalid JSON: {e}")))?;
    let obj = val.as_object().ok_or_else(|| {
        OcrError::InvalidOutput("OCR JSON output must be an object".into())
    })?;
    let engine = obj
        .get("engine")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_engine)
        .to_string();

    let mut pages = Vec::new();
    if let Some(arr) = obj.get("pages").and_then(Value::as_array) {
        for (idx, entry) in arr.iter().take(max_pages).enumerate() {
            match entry {
                Value::String(s) => pages.push(((idx + 1) as u32, s.clone())),
                Value::Object(map) => {
                    let page_num = map
                        .get("page")
                        .and_then(Value::as_u64)
                        .filter(|&n| n >= 1 && n <= u32::MAX as u64)
                        .map(|n| n as u32)
                        .unwrap_or((idx + 1) as u32);
                    let text = map
                        .get("markdown")
                        .or_else(|| map.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    pages.push((page_num, text));
                }
                _ => {
                    return Err(OcrError::InvalidOutput(
                        "OCR JSON 'pages' entries must be strings or objects".into(),
                    ));
                }
            }
        }
    } else if let Some(text) = obj
        .get("markdown")
        .or_else(|| obj.get("text"))
        .and_then(Value::as_str)
    {
        pages.push((1, text.to_string()));
    } else {
        return Err(OcrError::InvalidOutput(
            "OCR JSON output must contain a 'pages' array or 'text'/'markdown' string".into(),
        ));
    }

    Ok(RawOcrOutput { engine, pages })
}

async fn run_local_ocr(
    cfg: &OcrConfig,
    pdf_bytes: &[u8],
    page_count: u32,
) -> Result<RawOcrOutput, OcrError> {
    // Re-validate path before spawn (defense in depth).
    validate_ocr_cmd_path(&cfg.cmd)?;

    let work_dir = std::env::temp_dir().join(format!("vitna-local-ocr-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&work_dir).map_err(|e| {
        OcrError::Execution(format!("failed creating OCR temp directory: {e}"))
    })?;
    let _guard = TempDirGuard {
        dir: work_dir.clone(),
    };

    let input_path = work_dir.join("input.pdf");
    tokio::fs::write(&input_path, pdf_bytes)
        .await
        .map_err(|e| OcrError::Execution(format!("failed writing temp OCR PDF: {e}")))?;

    let effective_max_pages = cfg.max_pages.min(page_count.max(1) as usize);

    let mut cmd = Command::new(&cfg.cmd);
    cmd.arg("--input")
        .arg(&input_path)
        .arg("--max-pages")
        .arg(effective_max_pages.to_string())
        .arg("--output-json")
        .current_dir(&work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // Zero network egress hygiene: strip proxy and API credential variables and
    // isolate temporary directories to the per-invocation sandbox folder.
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "VITNA_API_KEY",
        "VITNA_WEB_KEY",
        "VITNA_LOCAL_TOKEN",
        "VITNA_LOCAL_LLM_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .env("VITNA_LOCAL_OCR_NO_NETWORK", "1")
        .env("TMPDIR", &work_dir)
        .env("TEMP", &work_dir)
        .env("TMP", &work_dir);

    let mut child = cmd.spawn().map_err(|e| {
        OcrError::Execution(format!(
            "failed to launch local OCR command '{}': {e}",
            cfg.cmd.display()
        ))
    })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| OcrError::Execution("OCR process stdout unavailable".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| OcrError::Execution("OCR process stderr unavailable".into()))?;

    let stderr_task = tokio::spawn(read_pipe_bounded(stderr, MAX_OCR_STDERR_BYTES));

    let outcome = tokio::time::timeout(cfg.timeout, async {
        let (stdout_bytes, overflow) = read_pipe_bounded(stdout, MAX_OCR_STDOUT_BYTES)
            .await
            .map_err(OcrError::Execution)?;
        if overflow {
            return Err(OcrError::OutputTooLarge(format!(
                "local OCR stdout exceeded {MAX_OCR_STDOUT_BYTES} byte limit"
            )));
        }
        let status = child
            .wait()
            .await
            .map_err(|e| OcrError::Execution(format!("failed waiting for OCR process: {e}")))?;
        Ok((stdout_bytes, status))
    })
    .await;

    let (stdout_bytes, status) = match outcome {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stderr_task.abort();
            return Err(err);
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stderr_task.abort();
            return Err(OcrError::Timeout(format!(
                "local OCR command timed out after {} ms",
                cfg.timeout.as_millis()
            )));
        }
    };

    let stderr_snippet = match tokio::time::timeout(Duration::from_secs(2), stderr_task).await {
        Ok(Ok(Ok((bytes, _)))) => String::from_utf8_lossy(&bytes).trim().to_string(),
        _ => String::new(),
    };

    if !status.success() {
        let code_str = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        let detail = if stderr_snippet.is_empty() {
            format!("local OCR command exited with status {code_str}")
        } else {
            let clipped: String = stderr_snippet.chars().take(400).collect();
            format!("local OCR command exited with status {code_str}: {clipped}")
        };
        return Err(OcrError::Execution(detail));
    }

    let fallback_engine = cfg
        .cmd
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("local-ocr");

    parse_ocr_json(&stdout_bytes, fallback_engine, effective_max_pages)
}

fn extension_of(url: &Url) -> Option<String> {
    let last = url.path().rsplit('/').next()?;
    let (_, ext) = last.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    if ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        Some(ext)
    } else {
        None
    }
}

/// Sniff document type from magic bytes first, then MIME type and extension.
pub fn sniff(body: &[u8], mime: Option<&str>, url: &Url) -> Option<DocKind> {
    let head = &body[..body.len().min(32)];
    let skip = head
        .iter()
        .take_while(|b| b.is_ascii_whitespace() || matches!(**b, 0xEF | 0xBB | 0xBF))
        .count();
    if head[skip..].starts_with(b"%PDF-") || mime == Some("application/pdf") {
        return Some(DocKind::Pdf);
    }

    let zip_magic = body.starts_with(b"PK\x03\x04");
    let ext = extension_of(url);
    if let Some(m) = mime {
        if m.contains("wordprocessingml") {
            return Some(DocKind::Docx);
        }
        if m.contains("spreadsheetml") {
            return Some(DocKind::Xlsx);
        }
        if m.contains("presentationml") {
            return Some(DocKind::Pptx);
        }
    }
    if zip_magic {
        match ext.as_deref() {
            Some("docx") => return Some(DocKind::Docx),
            Some("xlsx") => return Some(DocKind::Xlsx),
            Some("pptx") => return Some(DocKind::Pptx),
            _ => {}
        }
    }
    None
}

pub fn parse(kind: &DocKind, body: &[u8]) -> Result<ParsedDocument, String> {
    match kind {
        DocKind::Pdf => parse_pdf(body),
        DocKind::Docx => parse_docx(body),
        DocKind::Xlsx => parse_xlsx(body),
        DocKind::Pptx => parse_pptx(body),
    }
}

/// Parse a binary document, invoking the optional local `--ocr-cmd` bridge only
/// when a PDF has `pages_needing_ocr > 0`.
pub async fn parse_with_ocr(
    kind: &DocKind,
    body: &[u8],
    ocr: Option<&OcrConfig>,
) -> Result<ParsedDocument, DocumentError> {
    if *kind != DocKind::Pdf {
        return parse(kind, body).map_err(DocumentError::Parse);
    }

    let mut detailed = parse_pdf_detailed(body).map_err(DocumentError::Parse)?;
    let mut ocr_meta: Option<OcrMetadata> = None;

    if detailed.pages_needing_ocr > 0 {
        if let Some(cfg) = ocr {
            let raw_ocr = run_local_ocr(cfg, body, detailed.page_count)
                .await
                .map_err(DocumentError::Ocr)?;
            let mut ocr_pages_filled = 0usize;
            for (page_num, text) in raw_ocr.pages {
                let clean = text.trim();
                if clean.is_empty() {
                    continue;
                }
                match detailed.page_texts.get_mut(&page_num) {
                    Some(existing) if existing.is_empty() => {
                        *existing = clean.to_string();
                        ocr_pages_filled += 1;
                    }
                    Some(_) => {}
                    None => {
                        detailed.page_texts.insert(page_num, clean.to_string());
                        ocr_pages_filled += 1;
                    }
                }
            }
            detailed.pages_needing_ocr = detailed
                .page_texts
                .values()
                .filter(|t| t.trim().is_empty())
                .count();
            ocr_meta = Some(OcrMetadata {
                used: true,
                engine: raw_ocr.engine,
                pages: ocr_pages_filled,
            });
        }
    }

    let markdown = detailed
        .page_texts
        .values()
        .filter(|t| !t.trim().is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n\n");

    Ok(ParsedDocument {
        markdown,
        title: None,
        pages: Some(detailed.page_count),
        pages_needing_ocr: detailed.pages_needing_ocr,
        ocr: ocr_meta,
    })
}

struct DetailedPdf {
    page_texts: BTreeMap<u32, String>,
    page_count: u32,
    pages_needing_ocr: usize,
}

fn parse_pdf_detailed(body: &[u8]) -> Result<DetailedPdf, String> {
    let doc = lopdf::Document::load_mem(body).map_err(|e| format!("could not read PDF: {e}"))?;
    let pages = doc.get_pages();
    let page_count = pages.len() as u32;
    let mut page_texts = BTreeMap::new();
    let mut pages_needing_ocr = 0usize;
    let mut page_nums: Vec<u32> = pages.keys().copied().collect();
    page_nums.sort_unstable();

    for num in page_nums {
        match doc.extract_text(&[num]) {
            Ok(txt) => {
                let clean = txt.trim().to_string();
                if clean.is_empty() {
                    pages_needing_ocr += 1;
                }
                page_texts.insert(num, clean);
            }
            Err(_) => {
                pages_needing_ocr += 1;
                page_texts.insert(num, String::new());
            }
        }
    }

    Ok(DetailedPdf {
        page_texts,
        page_count,
        pages_needing_ocr,
    })
}

fn parse_pdf(body: &[u8]) -> Result<ParsedDocument, String> {
    let detailed = parse_pdf_detailed(body)?;
    let out = detailed
        .page_texts
        .values()
        .filter(|t| !t.trim().is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n\n");

    Ok(ParsedDocument {
        markdown: out,
        title: None,
        pages: Some(detailed.page_count),
        pages_needing_ocr: detailed.pages_needing_ocr,
        ocr: None,
    })
}

fn extract_xml_text(xml: &str, text_tag: &str, para_tag: &str) -> String {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut in_text = false;
    let mut out = String::new();
    let mut para = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                let name = std::str::from_utf8(local.as_ref()).unwrap_or("");
                if name == text_tag {
                    in_text = true;
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                let name = std::str::from_utf8(local.as_ref()).unwrap_or("");
                if name == text_tag {
                    in_text = false;
                } else if name == para_tag {
                    let trimmed = para.trim();
                    if !trimmed.is_empty() {
                        if !out.is_empty() {
                            out.push_str("\n\n");
                        }
                        out.push_str(trimmed);
                    }
                    para.clear();
                }
            }
            Ok(Event::Text(e)) if in_text => {
                if let Ok(t) = e.unescape() {
                    para.push_str(&t);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let trimmed = para.trim();
    if !trimmed.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(trimmed);
    }
    out
}

const MAX_ZIP_ENTRY_BYTES: u64 = 32 * 1024 * 1024;

fn read_zip_string(archive: &mut ZipArchive<Cursor<&[u8]>>, name: &str) -> Result<String, String> {
    let file = archive
        .by_name(name)
        .map_err(|e| format!("missing {name}: {e}"))?;
    let mut s = String::new();
    let mut limited = std::io::Read::take(file, MAX_ZIP_ENTRY_BYTES + 1);
    std::io::Read::read_to_string(&mut limited, &mut s)
        .map_err(|e| format!("failed reading {name}: {e}"))?;
    if s.len() as u64 > MAX_ZIP_ENTRY_BYTES {
        return Err(format!(
            "{name} exceeds {MAX_ZIP_ENTRY_BYTES} byte uncompressed limit"
        ));
    }
    Ok(s)
}

fn parse_docx(body: &[u8]) -> Result<ParsedDocument, String> {
    let mut archive =
        ZipArchive::new(Cursor::new(body)).map_err(|e| format!("invalid DOCX archive: {e}"))?;
    let xml = read_zip_string(&mut archive, "word/document.xml")?;
    let markdown = extract_xml_text(&xml, "t", "p");
    Ok(ParsedDocument {
        markdown,
        title: None,
        pages: None,
        pages_needing_ocr: 0,
        ocr: None,
    })
}

fn parse_pptx(body: &[u8]) -> Result<ParsedDocument, String> {
    let mut archive =
        ZipArchive::new(Cursor::new(body)).map_err(|e| format!("invalid PPTX archive: {e}"))?;
    let mut slide_names: Vec<String> = (0..archive.len())
        .filter_map(|i| {
            archive
                .by_index(i)
                .ok()
                .and_then(|f| f.name().ok().map(|n| n.into_owned()))
        })
        .filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml"))
        .collect();
    slide_names.sort();

    let mut out = String::new();
    let count = slide_names.len() as u32;
    for (idx, name) in slide_names.iter().enumerate() {
        if let Ok(xml) = read_zip_string(&mut archive, name) {
            let text = extract_xml_text(&xml, "t", "p");
            if !text.trim().is_empty() {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(&format!("## Slide {}\n\n{}", idx + 1, text.trim()));
            }
        }
    }
    Ok(ParsedDocument {
        markdown: out,
        title: None,
        pages: Some(count),
        pages_needing_ocr: 0,
        ocr: None,
    })
}

fn parse_xlsx(body: &[u8]) -> Result<ParsedDocument, String> {
    let mut archive =
        ZipArchive::new(Cursor::new(body)).map_err(|e| format!("invalid XLSX archive: {e}"))?;

    let mut shared_strings = Vec::new();
    if let Ok(ss_xml) = read_zip_string(&mut archive, "xl/sharedStrings.xml") {
        let mut reader = Reader::from_str(&ss_xml);
        let mut buf = Vec::new();
        let mut in_si = false;
        let mut in_t = false;
        let mut cur = String::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    match std::str::from_utf8(e.local_name().as_ref()).unwrap_or("") {
                        "si" => {
                            in_si = true;
                            cur.clear();
                        }
                        "t" if in_si => in_t = true,
                        _ => {}
                    }
                }
                Ok(Event::End(e)) => {
                    match std::str::from_utf8(e.local_name().as_ref()).unwrap_or("") {
                        "si" => {
                            shared_strings.push(cur.clone());
                            in_si = false;
                        }
                        "t" => in_t = false,
                        _ => {}
                    }
                }
                Ok(Event::Text(e)) if in_t => {
                    if let Ok(t) = e.unescape() {
                        cur.push_str(&t);
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    let mut sheet_names: Vec<String> = (0..archive.len())
        .filter_map(|i| {
            archive
                .by_index(i)
                .ok()
                .and_then(|f| f.name().ok().map(|n| n.into_owned()))
        })
        .filter(|n| n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml"))
        .collect();
    sheet_names.sort();

    let mut out = String::new();
    let count = sheet_names.len() as u32;
    for (idx, name) in sheet_names.iter().enumerate() {
        if let Ok(xml) = read_zip_string(&mut archive, name) {
            let mut reader = Reader::from_str(&xml);
            let mut buf = Vec::new();
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut cur_row: Vec<String> = Vec::new();
            let mut cell_type = String::new();
            let mut in_v = false;
            let mut in_t = false;
            let mut val = String::new();

            loop {
                match reader.read_event_into(&mut buf) {
                    Ok(Event::Start(e)) => {
                        let local = e.local_name();
                        let tag = std::str::from_utf8(local.as_ref()).unwrap_or("");
                        match tag {
                            "row" => cur_row.clear(),
                            "c" => {
                                cell_type.clear();
                                val.clear();
                                for attr in e.attributes().flatten() {
                                    if attr.key.as_ref() == b"t" {
                                        cell_type =
                                            String::from_utf8_lossy(&attr.value).into_owned();
                                    }
                                }
                            }
                            "v" => in_v = true,
                            "t" => in_t = true,
                            _ => {}
                        }
                    }
                    Ok(Event::End(e)) => {
                        let local = e.local_name();
                        let tag = std::str::from_utf8(local.as_ref()).unwrap_or("");
                        match tag {
                            "v" => in_v = false,
                            "t" => in_t = false,
                            "c" => {
                                let cell = if cell_type == "s" {
                                    val.trim()
                                        .parse::<usize>()
                                        .ok()
                                        .and_then(|i| shared_strings.get(i))
                                        .cloned()
                                        .unwrap_or_default()
                                } else {
                                    val.trim().to_string()
                                };
                                cur_row.push(cell.replace('|', "\\|"));
                            }
                            "row" if cur_row.iter().any(|c| !c.is_empty()) => {
                                rows.push(cur_row.clone());
                            }
                            _ => {}
                        }
                    }
                    Ok(Event::Text(e)) if in_v || in_t => {
                        if let Ok(t) = e.unescape() {
                            val.push_str(&t);
                        }
                    }
                    Ok(Event::Eof) | Err(_) => break,
                    _ => {}
                }
                buf.clear();
            }

            if !rows.is_empty() {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(&format!("## Sheet {}\n\n", idx + 1));
                let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
                for (r_idx, row) in rows.iter().enumerate() {
                    out.push('|');
                    for c in 0..cols {
                        out.push(' ');
                        out.push_str(row.get(c).map(String::as_str).unwrap_or(""));
                        out.push_str(" |");
                    }
                    out.push('\n');
                    if r_idx == 0 {
                        out.push('|');
                        for _ in 0..cols {
                            out.push_str(" --- |");
                        }
                        out.push('\n');
                    }
                }
            }
        }
    }

    Ok(ParsedDocument {
        markdown: out.trim().to_string(),
        title: None,
        pages: Some(count),
        pages_needing_ocr: 0,
        ocr: None,
    })
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};

    /// Build a valid PDF where each entry in `page_texts` is either `Some(text)`
    /// (digital text layer) or `None` (scanned image-only page needing OCR).
    pub fn build_test_pdf(page_texts: &[Option<&str>]) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });

        let mut kids = Vec::new();
        for text_opt in page_texts {
            let ops = if let Some(text) = text_opt {
                vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![72.into(), 720.into()]),
                    Operation::new("Tj", vec![Object::string_literal(*text)]),
                    Operation::new("ET", vec![]),
                ]
            } else {
                // Scanned/blank content stream without embedded text operators.
                vec![]
            };
            let content = Content { operations: ops };
            let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Resources" => resources_id,
                "Contents" => content_id,
            });
            kids.push(page_id.into());
        }

        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => page_texts.len() as i64,
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    fn compile_helper(name: &str, source: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("vitna-local-ocr-test-bins");
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join(format!("{name}-{}.rs", std::process::id()));
        let ext = if cfg!(windows) { ".exe" } else { "" };
        let bin_path = dir.join(format!("{name}-{}{ext}", std::process::id()));
        std::fs::write(&src_path, source).unwrap();
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
        let status = std::process::Command::new(rustc)
            .arg(&src_path)
            .arg("-o")
            .arg(&bin_path)
            .status()
            .expect("rustc must be available during cargo test");
        assert!(status.success(), "failed compiling OCR test helper {name}");
        let _ = std::fs::remove_file(&src_path);
        bin_path
    }

    /// Native cross-platform mock OCR binary that validates CLI flags, reads the
    /// temp PDF file, checks sanitized env, and prints deterministic JSON.
    pub fn mock_ocr_ok_bin() -> &'static PathBuf {
        static BIN: OnceLock<PathBuf> = OnceLock::new();
        BIN.get_or_init(|| {
            compile_helper(
                "mock_ocr_ok",
                r##"
use std::env;
use std::fs;
use std::process;

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut input = None;
    let mut max_pages: usize = 0;
    let mut output_json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--input" => {
                input = args.get(i + 1).cloned();
                i += 2;
            }
            "--max-pages" => {
                max_pages = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(0);
                i += 2;
            }
            "--output-json" => {
                output_json = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    let input = match input {
        Some(p) => p,
        None => {
            eprintln!("missing --input");
            process::exit(2);
        }
    };
    if !output_json || max_pages == 0 {
        eprintln!("missing --output-json or --max-pages");
        process::exit(3);
    }
    let data = fs::read(&input).expect("read input pdf");
    if !data.starts_with(b"%PDF-") {
        eprintln!("input is not a PDF");
        process::exit(4);
    }
    if env::var("VITNA_LOCAL_OCR_NO_NETWORK").ok().as_deref() != Some("1") {
        eprintln!("missing VITNA_LOCAL_OCR_NO_NETWORK=1");
        process::exit(5);
    }
    let mut page_entries = Vec::new();
    for p in 1..=max_pages {
        page_entries.push(format!(r#"{{"page":{p},"text":"OCR extracted page {p}"}}"#));
    }
    println!(r#"{{"engine":"mock-tesseract","pages":[{}]}}"#, page_entries.join(","));
}
"##,
            )
        })
    }

    pub fn mock_ocr_fail_bin() -> &'static PathBuf {
        static BIN: OnceLock<PathBuf> = OnceLock::new();
        BIN.get_or_init(|| {
            compile_helper(
                "mock_ocr_fail",
                r#"
fn main() {
    eprintln!("should not have been invoked");
    std::process::exit(9);
}
"#,
            )
        })
    }

    pub fn mock_ocr_slow_bin() -> &'static PathBuf {
        static BIN: OnceLock<PathBuf> = OnceLock::new();
        BIN.get_or_init(|| {
            compile_helper(
                "mock_ocr_slow",
                r#"
fn main() {
    std::thread::sleep(std::time::Duration::from_secs(10));
}
"#,
            )
        })
    }

    pub fn mock_ocr_bad_json_bin() -> &'static PathBuf {
        static BIN: OnceLock<PathBuf> = OnceLock::new();
        BIN.get_or_init(|| {
            compile_helper(
                "mock_ocr_bad_json",
                r#"
fn main() {
    println!("{}", "not valid json {{{");
}
"#,
            )
        })
    }

    pub fn mock_ocr_oversize_bin() -> &'static PathBuf {
        static BIN: OnceLock<PathBuf> = OnceLock::new();
        BIN.get_or_init(|| {
            compile_helper(
                "mock_ocr_oversize",
                r#"
use std::io::{self, Write};

fn main() {
    let chunk = vec![b'A'; 64 * 1024];
    let mut out = io::stdout().lock();
    for _ in 0..300 {
        if out.write_all(&chunk).is_err() {
            break;
        }
    }
}
"#,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn sniffs_pdf_by_magic_bytes_over_wrong_mime() {
        let u = Url::parse("https://example.com/dl/123").unwrap();
        assert_eq!(
            sniff(b"%PDF-1.7\n1 0 obj", Some("text/html"), &u),
            Some(DocKind::Pdf)
        );
        assert_eq!(
            sniff(b"<html><body>hi</body></html>", Some("text/html"), &u),
            None
        );
    }

    #[test]
    fn parses_deflated_docx_archive() {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut cursor);
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("word/document.xml", opts).unwrap();
            zw.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Hello Vitna Local</w:t></w:r></w:p>
    <w:p><w:r><w:t>Second paragraph</w:t></w:r></w:p>
  </w:body>
</w:document>"#,
            )
            .unwrap();
            zw.finish().unwrap();
        }
        let bytes = cursor.into_inner();
        let u = Url::parse("https://example.com/report.docx").unwrap();
        assert_eq!(sniff(&bytes, None, &u), Some(DocKind::Docx));
        let parsed = parse(&DocKind::Docx, &bytes).unwrap();
        assert_eq!(parsed.markdown, "Hello Vitna Local\n\nSecond paragraph");
    }

    #[test]
    fn rejects_corrupt_pdf_cleanly() {
        let err = parse(&DocKind::Pdf, b"%PDF-1.7\nnot a valid pdf").unwrap_err();
        assert!(err.contains("could not read PDF"));
    }

    #[test]
    fn ocr_config_rejects_relative_control_chars_and_traversal_fail_closed() {
        assert!(matches!(
            OcrConfig::new("relative/ocr", 5_000, 10),
            Err(OcrError::InvalidConfig(_))
        ));
        assert!(matches!(
            OcrConfig::new("", 5_000, 10),
            Err(OcrError::InvalidConfig(_))
        ));
        assert!(matches!(
            OcrConfig::new("/usr/bin/ocr\n--evil", 5_000, 10),
            Err(OcrError::InvalidConfig(_))
        ));
        assert!(matches!(
            OcrConfig::new("/usr/bin/ocr\0", 5_000, 10),
            Err(OcrError::InvalidConfig(_))
        ));
        let traversal = std::env::temp_dir().join("..").join("ocr-bin");
        assert!(matches!(
            OcrConfig::new(traversal, 5_000, 10),
            Err(OcrError::InvalidConfig(_))
        ));
        // Directory instead of file must be rejected.
        assert!(matches!(
            OcrConfig::new(std::env::temp_dir(), 5_000, 10),
            Err(OcrError::InvalidConfig(_))
        ));
        // Non-existent absolute path must be rejected.
        let missing = std::env::temp_dir().join("vitna-does-not-exist-ocr-bin");
        assert!(matches!(
            OcrConfig::new(missing, 5_000, 10),
            Err(OcrError::InvalidConfig(_))
        ));
    }

    #[tokio::test]
    async fn scanned_pdf_uses_local_ocr_cmd_and_populates_pages() {
        let scanned_pdf = test_helpers::build_test_pdf(&[None, None]);

        // Without OCR configured, scanned PDF reports pagesNeedingOcr = 2.
        let no_ocr = parse_with_ocr(&DocKind::Pdf, &scanned_pdf, None)
            .await
            .unwrap();
        assert_eq!(no_ocr.pages, Some(2));
        assert_eq!(no_ocr.pages_needing_ocr, 2);
        assert!(no_ocr.markdown.is_empty());
        assert!(no_ocr.ocr.is_none());

        // With OCR configured, local executable populates both pages.
        let cfg = OcrConfig::new(test_helpers::mock_ocr_ok_bin(), 10_000, 5).unwrap();
        let with_ocr = parse_with_ocr(&DocKind::Pdf, &scanned_pdf, Some(&cfg))
            .await
            .unwrap();
        assert_eq!(with_ocr.pages, Some(2));
        assert_eq!(with_ocr.pages_needing_ocr, 0);
        assert!(with_ocr.markdown.contains("OCR extracted page 1"));
        assert!(with_ocr.markdown.contains("OCR extracted page 2"));
        assert_eq!(
            with_ocr.ocr,
            Some(OcrMetadata {
                used: true,
                engine: "mock-tesseract".into(),
                pages: 2,
            })
        );
    }

    #[tokio::test]
    async fn hybrid_pdf_preserves_digital_pages_and_ocrs_scanned_pages() {
        let hybrid_pdf = test_helpers::build_test_pdf(&[Some("Digital Cover Page"), None]);
        let cfg = OcrConfig::new(test_helpers::mock_ocr_ok_bin(), 10_000, 5).unwrap();
        let parsed = parse_with_ocr(&DocKind::Pdf, &hybrid_pdf, Some(&cfg))
            .await
            .unwrap();
        assert_eq!(parsed.pages, Some(2));
        assert_eq!(parsed.pages_needing_ocr, 0);
        assert!(parsed.markdown.contains("Digital Cover Page"));
        assert!(parsed.markdown.contains("OCR extracted page 2"));
        assert!(!parsed.markdown.contains("OCR extracted page 1"));
        assert_eq!(
            parsed.ocr,
            Some(OcrMetadata {
                used: true,
                engine: "mock-tesseract".into(),
                pages: 1,
            })
        );
    }

    #[tokio::test]
    async fn digital_pdf_skips_ocr_cmd_entirely() {
        let digital_pdf = test_helpers::build_test_pdf(&[Some("Embedded digital text")]);
        // Use a binary that fails with exit code 9 if ever executed.
        let cfg = OcrConfig::new(test_helpers::mock_ocr_fail_bin(), 10_000, 5).unwrap();
        let parsed = parse_with_ocr(&DocKind::Pdf, &digital_pdf, Some(&cfg))
            .await
            .unwrap();
        assert_eq!(parsed.pages, Some(1));
        assert_eq!(parsed.pages_needing_ocr, 0);
        assert!(parsed.markdown.contains("Embedded digital text"));
        assert!(parsed.ocr.is_none());
    }

    #[tokio::test]
    async fn ocr_timeout_bad_json_nonzero_and_oversize_fail_cleanly() {
        let scanned_pdf = test_helpers::build_test_pdf(&[None]);

        let slow_cfg = OcrConfig::new(test_helpers::mock_ocr_slow_bin(), 200, 5).unwrap();
        let err = parse_with_ocr(&DocKind::Pdf, &scanned_pdf, Some(&slow_cfg))
            .await
            .unwrap_err();
        assert!(matches!(err, DocumentError::Ocr(OcrError::Timeout(_))));

        let bad_cfg = OcrConfig::new(test_helpers::mock_ocr_bad_json_bin(), 5_000, 5).unwrap();
        let err = parse_with_ocr(&DocKind::Pdf, &scanned_pdf, Some(&bad_cfg))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            DocumentError::Ocr(OcrError::InvalidOutput(_))
        ));

        let fail_cfg = OcrConfig::new(test_helpers::mock_ocr_fail_bin(), 5_000, 5).unwrap();
        let err = parse_with_ocr(&DocKind::Pdf, &scanned_pdf, Some(&fail_cfg))
            .await
            .unwrap_err();
        assert!(matches!(err, DocumentError::Ocr(OcrError::Execution(_))));

        let oversize_cfg = OcrConfig::new(test_helpers::mock_ocr_oversize_bin(), 5_000, 5).unwrap();
        let err = parse_with_ocr(&DocKind::Pdf, &scanned_pdf, Some(&oversize_cfg))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            DocumentError::Ocr(OcrError::OutputTooLarge(_))
        ));
    }
}
