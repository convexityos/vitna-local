//! Pure-Rust binary document sniffing and text/markdown extraction for PDF,
//! DOCX, XLSX, and PPTX payloads without external system binaries.

use std::io::Cursor;

use quick_xml::events::Event;
use quick_xml::Reader;
use url::Url;
use zip::ZipArchive;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocKind {
    Pdf,
    Docx,
    Xlsx,
    Pptx,
}

#[derive(Debug, Clone)]
pub struct ParsedDocument {
    pub markdown: String,
    pub title: Option<String>,
    pub pages: Option<u32>,
    pub pages_needing_ocr: usize,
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

fn parse_pdf(body: &[u8]) -> Result<ParsedDocument, String> {
    let doc = lopdf::Document::load_mem(body).map_err(|e| format!("could not read PDF: {e}"))?;
    let pages = doc.get_pages();
    let page_count = pages.len() as u32;
    let mut out = String::new();
    let mut pages_needing_ocr = 0usize;
    let mut page_nums: Vec<u32> = pages.keys().copied().collect();
    page_nums.sort_unstable();

    for num in page_nums {
        match doc.extract_text(&[num]) {
            Ok(txt) => {
                let clean = txt.trim();
                if clean.is_empty() {
                    pages_needing_ocr += 1;
                } else {
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str(clean);
                }
            }
            Err(_) => {
                pages_needing_ocr += 1;
            }
        }
    }

    Ok(ParsedDocument {
        markdown: out,
        title: None,
        pages: Some(page_count),
        pages_needing_ocr,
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
        return Err(format!("{name} exceeds {MAX_ZIP_ENTRY_BYTES} byte uncompressed limit"));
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
                Ok(Event::Start(e)) => match std::str::from_utf8(e.local_name().as_ref()).unwrap_or("") {
                    "si" => {
                        in_si = true;
                        cur.clear();
                    }
                    "t" if in_si => in_t = true,
                    _ => {}
                },
                Ok(Event::End(e)) => match std::str::from_utf8(e.local_name().as_ref()).unwrap_or("") {
                    "si" => {
                        shared_strings.push(cur.clone());
                        in_si = false;
                    }
                    "t" => in_t = false,
                    _ => {}
                },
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
    })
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
        assert_eq!(sniff(b"%PDF-1.7\n1 0 obj", Some("text/html"), &u), Some(DocKind::Pdf));
        assert_eq!(sniff(b"<html><body>hi</body></html>", Some("text/html"), &u), None);
    }

    #[test]
    fn parses_deflated_docx_archive() {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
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
}
