//! Fast HTML5 cleaning, metadata extraction, link resolution, and Markdown rendering.

use std::collections::HashSet;

use ego_tree::NodeRef;
use once_cell::sync::Lazy;
use scraper::{Html, Node, Selector};
use serde::Serialize;
use url::Url;

static TITLE_SEL: Lazy<Selector> = Lazy::new(|| Selector::parse("title").unwrap());
static META_SEL: Lazy<Selector> = Lazy::new(|| Selector::parse("meta").unwrap());
static CANONICAL_SEL: Lazy<Selector> =
    Lazy::new(|| Selector::parse("link[rel='canonical']").unwrap());
static LINK_SEL: Lazy<Selector> = Lazy::new(|| Selector::parse("a[href]").unwrap());
static MAIN_SEL: Lazy<Selector> =
    Lazy::new(|| Selector::parse("main, article, [role='main']").unwrap());
static BODY_SEL: Lazy<Selector> = Lazy::new(|| Selector::parse("body").unwrap());

const ALWAYS_SKIP_TAGS: &[&str] = &[
    "script", "style", "noscript", "template", "svg", "canvas", "iframe", "object", "embed",
    "head", "dialog",
];

const CHROME_SKIP_TAGS: &[&str] = &["nav", "header", "footer", "aside", "form"];

const NOISE_CLASS_SUBSTRINGS: &[&str] = &[
    "cookie-banner",
    "cookie-consent",
    "onetrust",
    "modal-container",
    "newsletter-popup",
    "sr-only",
    "visually-hidden",
];

#[derive(Debug, Clone, Default)]
pub struct HtmlOptions {
    pub only_main_content: bool,
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub og_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub og_description: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ParsedHtml {
    pub metadata: PageMetadata,
    pub markdown: String,
    pub text: String,
    pub cleaned_html: String,
    pub links: Vec<String>,
}

pub fn extract(html: &str, base_url: &Url, opts: &HtmlOptions) -> ParsedHtml {
    let doc = Html::parse_document(html);
    let metadata = extract_metadata(&doc, base_url);
    let links = extract_links(&doc, base_url);

    let exclude_selectors: Vec<Selector> = opts
        .exclude_tags
        .iter()
        .filter_map(|s| Selector::parse(s).ok())
        .collect();
    let include_selectors: Vec<Selector> = opts
        .include_tags
        .iter()
        .filter_map(|s| Selector::parse(s).ok())
        .collect();

    let mut excluded_ids = HashSet::new();
    for sel in &exclude_selectors {
        for el in doc.select(sel) {
            excluded_ids.insert(el.id());
        }
    }

    let roots: Vec<NodeRef<'_, Node>> = if !include_selectors.is_empty() {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for sel in &include_selectors {
            for el in doc.select(sel) {
                if seen.insert(el.id()) && !excluded_ids.contains(&el.id()) {
                    out.push(*el);
                }
            }
        }
        out
    } else if opts.only_main_content {
        let main_nodes: Vec<NodeRef<'_, Node>> = doc
            .select(&MAIN_SEL)
            .filter(|el| !excluded_ids.contains(&el.id()))
            .map(|el| *el)
            .collect();
        // Use main/article container only if it holds meaningful text; otherwise fall back to body.
        let main_text_len: usize = main_nodes
            .iter()
            .map(|n| raw_text_len(*n))
            .sum();
        if !main_nodes.is_empty() && main_text_len >= 40 {
            main_nodes
        } else if let Some(body) = doc.select(&BODY_SEL).next() {
            vec![*body]
        } else {
            vec![doc.tree.root()]
        }
    } else if let Some(body) = doc.select(&BODY_SEL).next() {
        vec![*body]
    } else {
        vec![doc.tree.root()]
    };

    let mut md_buf = String::with_capacity(html.len() / 2);
    let mut text_buf = String::with_capacity(html.len() / 2);
    let mut html_buf = String::with_capacity(html.len() / 2);

    for root in roots {
        render_markdown(
            root,
            base_url,
            opts.only_main_content,
            &excluded_ids,
            0,
            false,
            &mut md_buf,
        );
        render_plain_text(
            root,
            opts.only_main_content,
            &excluded_ids,
            &mut text_buf,
        );
        if let Some(el) = scraper::ElementRef::wrap(root) {
            html_buf.push_str(&el.html());
        }
    }

    ParsedHtml {
        metadata,
        markdown: normalize_markdown(&md_buf),
        text: normalize_whitespace(&text_buf),
        cleaned_html: html_buf,
        links,
    }
}

fn raw_text_len(node: NodeRef<'_, Node>) -> usize {
    let mut total = 0usize;
    for child in node.descendants() {
        if let Node::Text(t) = child.value() {
            total += t.trim().len();
        }
    }
    total
}

fn extract_metadata(doc: &Html, base_url: &Url) -> PageMetadata {
    let mut meta = PageMetadata::default();
    if let Some(title_el) = doc.select(&TITLE_SEL).next() {
        let t = title_el.text().collect::<String>();
        let clean = collapse_inline(&t);
        if !clean.is_empty() {
            meta.title = Some(clean);
        }
    }
    if let Some(html_el) = doc.root_element().value().attr("lang") {
        let lang = html_el.trim();
        if !lang.is_empty() {
            meta.language = Some(lang.to_string());
        }
    }
    for m in doc.select(&META_SEL) {
        let el = m.value();
        let content = el.attr("content").map(str::trim).unwrap_or("");
        if content.is_empty() {
            continue;
        }
        let name = el.attr("name").unwrap_or("").to_ascii_lowercase();
        let prop = el.attr("property").unwrap_or("").to_ascii_lowercase();
        if name == "description" && meta.description.is_none() {
            meta.description = Some(content.to_string());
        } else if prop == "og:title" && meta.og_title.is_none() {
            meta.og_title = Some(content.to_string());
        } else if prop == "og:description" && meta.og_description.is_none() {
            meta.og_description = Some(content.to_string());
        }
    }
    if meta.title.is_none() {
        meta.title = meta.og_title.clone();
    }
    if meta.description.is_none() {
        meta.description = meta.og_description.clone();
    }
    if let Some(c) = doc.select(&CANONICAL_SEL).next() {
        if let Some(href) = c.value().attr("href") {
            if let Ok(resolved) = base_url.join(href.trim()) {
                meta.canonical_url = Some(resolved.to_string());
            }
        }
    }
    meta
}

pub fn extract_links(doc: &Html, base_url: &Url) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for a in doc.select(&LINK_SEL) {
        let Some(href) = a.value().attr("href") else {
            continue;
        };
        let raw = href.trim();
        if raw.is_empty()
            || raw.starts_with('#')
            || raw.to_ascii_lowercase().starts_with("javascript:")
            || raw.to_ascii_lowercase().starts_with("data:")
        {
            continue;
        }
        if let Ok(mut u) = base_url.join(raw) {
            u.set_fragment(None);
            let s = u.to_string();
            if seen.insert(s.clone()) {
                out.push(s);
            }
        }
    }
    out
}

fn should_skip_element(
    el: &scraper::node::Element,
    only_main_content: bool,
) -> bool {
    let tag = el.name();
    if ALWAYS_SKIP_TAGS.contains(&tag) {
        return true;
    }
    if el.attr("hidden").is_some()
        || el
            .attr("aria-hidden")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    {
        return true;
    }
    if only_main_content {
        if CHROME_SKIP_TAGS.contains(&tag) {
            return true;
        }
        if let Some(role) = el.attr("role") {
            if matches!(role, "navigation" | "banner" | "contentinfo" | "complementary" | "dialog") {
                return true;
            }
        }
        let id_class = format!(
            "{} {}",
            el.attr("id").unwrap_or(""),
            el.attr("class").unwrap_or("")
        )
        .to_ascii_lowercase();
        if NOISE_CLASS_SUBSTRINGS
            .iter()
            .any(|needle| id_class.contains(needle))
        {
            return true;
        }
    }
    false
}

fn render_plain_text(
    node: NodeRef<'_, Node>,
    only_main: bool,
    excluded: &HashSet<ego_tree::NodeId>,
    out: &mut String,
) {
    if excluded.contains(&node.id()) {
        return;
    }
    match node.value() {
        Node::Text(t) => {
            let trimmed = collapse_inline(t);
            if !trimmed.is_empty() {
                if !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
                out.push_str(&trimmed);
            }
        }
        Node::Element(el) => {
            if should_skip_element(el, only_main) {
                return;
            }
            let tag = el.name();
            let block = matches!(
                tag,
                "p" | "div" | "section" | "article" | "main" | "h1" | "h2" | "h3" | "h4" | "h5"
                    | "h6" | "li" | "tr" | "blockquote" | "pre" | "br" | "hr"
            );
            if block && !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            for child in node.children() {
                render_plain_text(child, only_main, excluded, out);
            }
            if block && !out.ends_with('\n') {
                out.push('\n');
            }
        }
        _ => {
            for child in node.children() {
                render_plain_text(child, only_main, excluded, out);
            }
        }
    }
}

fn render_markdown(
    node: NodeRef<'_, Node>,
    base_url: &Url,
    only_main: bool,
    excluded: &HashSet<ego_tree::NodeId>,
    list_depth: usize,
    in_pre: bool,
    out: &mut String,
) {
    if excluded.contains(&node.id()) {
        return;
    }
    match node.value() {
        Node::Text(t) => {
            if in_pre {
                out.push_str(t);
            } else {
                let s = collapse_inline_preserve_edges(t);
                if !s.is_empty() {
                    if s.starts_with(' ') && (out.is_empty() || out.ends_with([' ', '\n'])) {
                        out.push_str(s.trim_start());
                    } else {
                        out.push_str(&s);
                    }
                }
            }
        }
        Node::Element(el) => {
            if should_skip_element(el, only_main) {
                return;
            }
            let tag = el.name();
            match tag {
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    let level = tag[1..].parse::<usize>().unwrap_or(1);
                    let mut inner = String::new();
                    for child in node.children() {
                        render_markdown(child, base_url, only_main, excluded, list_depth, false, &mut inner);
                    }
                    let heading = collapse_inline(&inner);
                    if !heading.is_empty() {
                        ensure_blank_line(out);
                        for _ in 0..level {
                            out.push('#');
                        }
                        out.push(' ');
                        out.push_str(&heading);
                        out.push_str("\n\n");
                    }
                }
                "p" => {
                    let mut inner = String::new();
                    for child in node.children() {
                        render_markdown(child, base_url, only_main, excluded, list_depth, false, &mut inner);
                    }
                    let para = inner.trim();
                    if !para.is_empty() {
                        ensure_blank_line(out);
                        out.push_str(para);
                        out.push_str("\n\n");
                    }
                }
                "br" => {
                    out.push('\n');
                }
                "hr" => {
                    ensure_blank_line(out);
                    out.push_str("---\n\n");
                }
                "strong" | "b" => {
                    let mut inner = String::new();
                    for child in node.children() {
                        render_markdown(child, base_url, only_main, excluded, list_depth, false, &mut inner);
                    }
                    let trimmed = inner.trim();
                    if !trimmed.is_empty() {
                        if !out.is_empty() && !out.ends_with([' ', '\n', '(', '[']) {
                            out.push(' ');
                        }
                        out.push_str("**");
                        out.push_str(trimmed);
                        out.push_str("**");
                    }
                }
                "em" | "i" => {
                    let mut inner = String::new();
                    for child in node.children() {
                        render_markdown(child, base_url, only_main, excluded, list_depth, false, &mut inner);
                    }
                    let trimmed = inner.trim();
                    if !trimmed.is_empty() {
                        if !out.is_empty() && !out.ends_with([' ', '\n', '(', '[']) {
                            out.push(' ');
                        }
                        out.push('*');
                        out.push_str(trimmed);
                        out.push('*');
                    }
                }
                "code" if !in_pre => {
                    let mut inner = String::new();
                    for child in node.children() {
                        if let Node::Text(t) = child.value() {
                            inner.push_str(t);
                        }
                    }
                    let trimmed = inner.trim();
                    if !trimmed.is_empty() {
                        out.push('`');
                        out.push_str(trimmed);
                        out.push('`');
                    }
                }
                "pre" => {
                    let lang = el
                        .attr("data-language")
                        .map(str::to_string)
                        .or_else(|| {
                            node.children().find_map(|c| {
                                if let Node::Element(ce) = c.value() {
                                    if ce.name() == "code" {
                                        return ce.attr("class").and_then(|cls| {
                                            cls.split_whitespace().find_map(|tok| {
                                                tok.strip_prefix("language-")
                                                    .or_else(|| tok.strip_prefix("lang-"))
                                                    .map(str::to_string)
                                            })
                                        });
                                    }
                                }
                                None
                            })
                        })
                        .unwrap_or_default();
                    let mut inner = String::new();
                    for child in node.children() {
                        render_markdown(child, base_url, only_main, excluded, list_depth, true, &mut inner);
                    }
                    let code = inner.trim_matches('\n');
                    if !code.is_empty() {
                        ensure_blank_line(out);
                        out.push_str("```");
                        out.push_str(&lang);
                        out.push('\n');
                        out.push_str(code);
                        out.push_str("\n```\n\n");
                    }
                }
                "a" => {
                    let mut inner = String::new();
                    for child in node.children() {
                        render_markdown(child, base_url, only_main, excluded, list_depth, false, &mut inner);
                    }
                    let label = collapse_inline(&inner);
                    if let Some(href) = el.attr("href").map(str::trim) {
                        if !href.is_empty()
                            && !href.starts_with('#')
                            && !href.to_ascii_lowercase().starts_with("javascript:")
                        {
                            if let Ok(resolved) = base_url.join(href) {
                                let text = if label.is_empty() {
                                    resolved.to_string()
                                } else {
                                    label
                                };
                                out.push('[');
                                out.push_str(&text);
                                out.push_str("](");
                                out.push_str(resolved.as_str());
                                out.push(')');
                                return;
                            }
                        }
                    }
                    if !label.is_empty() {
                        out.push_str(&label);
                    }
                }
                "blockquote" => {
                    let mut inner = String::new();
                    for child in node.children() {
                        render_markdown(child, base_url, only_main, excluded, list_depth, false, &mut inner);
                    }
                    let trimmed = inner.trim();
                    if !trimmed.is_empty() {
                        ensure_blank_line(out);
                        for line in trimmed.lines() {
                            out.push_str("> ");
                            out.push_str(line);
                            out.push('\n');
                        }
                        out.push('\n');
                    }
                }
                "ul" | "ol" => {
                    ensure_newline(out);
                    let ordered = tag == "ol";
                    let mut index = 1usize;
                    for child in node.children() {
                        if let Node::Element(li) = child.value() {
                            if li.name() == "li" {
                                let mut inner = String::new();
                                for gc in child.children() {
                                    render_markdown(
                                        gc,
                                        base_url,
                                        only_main,
                                        excluded,
                                        list_depth + 1,
                                        false,
                                        &mut inner,
                                    );
                                }
                                let item = inner.trim();
                                if !item.is_empty() {
                                    for _ in 0..list_depth {
                                        out.push_str("  ");
                                    }
                                    if ordered {
                                        out.push_str(&format!("{index}. "));
                                        index += 1;
                                    } else {
                                        out.push_str("- ");
                                    }
                                    out.push_str(item);
                                    out.push('\n');
                                }
                            }
                        }
                    }
                    if list_depth == 0 {
                        out.push('\n');
                    }
                }
                "table" => {
                    render_table(node, base_url, only_main, excluded, out);
                }
                "div" | "section" | "article" | "main" => {
                    let before = out.len();
                    for child in node.children() {
                        render_markdown(child, base_url, only_main, excluded, list_depth, in_pre, out);
                    }
                    if out.len() > before && !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                _ => {
                    for child in node.children() {
                        render_markdown(child, base_url, only_main, excluded, list_depth, in_pre, out);
                    }
                }
            }
        }
        _ => {
            for child in node.children() {
                render_markdown(child, base_url, only_main, excluded, list_depth, in_pre, out);
            }
        }
    }
}

fn render_table(
    table: NodeRef<'_, Node>,
    base_url: &Url,
    only_main: bool,
    excluded: &HashSet<ego_tree::NodeId>,
    out: &mut String,
) {
    let mut rows: Vec<Vec<String>> = Vec::new();
    for desc in table.descendants() {
        if excluded.contains(&desc.id()) {
            continue;
        }
        if let Node::Element(el) = desc.value() {
            if el.name() == "caption" {
                let mut cap = String::new();
                for c in desc.children() {
                    render_markdown(c, base_url, only_main, excluded, 0, false, &mut cap);
                }
                let cap = collapse_inline(&cap);
                if !cap.is_empty() {
                    ensure_blank_line(out);
                    out.push_str(&cap);
                    out.push_str("\n\n");
                }
            } else if el.name() == "tr" {
                let mut row = Vec::new();
                for cell in desc.children() {
                    if let Node::Element(cel) = cell.value() {
                        if cel.name() == "th" || cel.name() == "td" {
                            let mut txt = String::new();
                            for c in cell.children() {
                                render_markdown(c, base_url, only_main, excluded, 0, false, &mut txt);
                            }
                            row.push(collapse_inline(&txt).replace('|', "\\|"));
                        }
                    }
                }
                if !row.is_empty() {
                    rows.push(row);
                }
            }
        }
    }
    if rows.is_empty() {
        return;
    }
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if cols == 0 {
        return;
    }
    ensure_blank_line(out);
    for (i, row) in rows.iter().enumerate() {
        out.push('|');
        for col in 0..cols {
            out.push(' ');
            out.push_str(row.get(col).map(String::as_str).unwrap_or(""));
            out.push_str(" |");
        }
        out.push('\n');
        if i == 0 {
            out.push('|');
            for _ in 0..cols {
                out.push_str(" --- |");
            }
            out.push('\n');
        }
    }
    out.push('\n');
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn ensure_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if out.ends_with("\n\n") {
        return;
    }
    if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

fn collapse_inline(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn collapse_inline_preserve_edges(input: &str) -> String {
    let leading = input.chars().next().map(|c| c.is_whitespace()).unwrap_or(false);
    let trailing = input.chars().last().map(|c| c.is_whitespace()).unwrap_or(false);
    let core = collapse_inline(input);
    if core.is_empty() {
        return if leading || trailing {
            " ".to_string()
        } else {
            String::new()
        };
    }
    let mut out = String::with_capacity(core.len() + 2);
    if leading {
        out.push(' ');
    }
    out.push_str(&core);
    if trailing {
        out.push(' ');
    }
    out
}

fn normalize_markdown(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut blank_run = 0usize;
    for line in input.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(trimmed_end);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

fn normalize_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.lines() {
        let clean = collapse_inline(line);
        if !clean.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&clean);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_main_markdown_table_code_and_skips_chrome() {
        let html = r#"<!doctype html><html lang="en"><head><title>Annual Review</title>
        <meta name="description" content="Investor update"></head><body>
        <nav><a href="/home">Home</a><a href="/pricing">Pricing</a></nav>
        <div class="cookie-banner">Accept cookies</div>
        <main>
            <h1>Lumen Sensor</h1>
            <p>Costs <strong>USD 149</strong> for teams.</p>
            <table><tr><th>Quarter</th><th>Units</th></tr><tr><td>Q4</td><td>12500</td></tr></table>
            <pre data-language="python"><code>print("ok")</code></pre>
            <a href="/docs/specs">Specs</a>
        </main>
        <footer>Copyright 2026</footer>
        </body></html>"#;
        let base = Url::parse("https://example.com/review").unwrap();
        let parsed = extract(
            html,
            &base,
            &HtmlOptions {
                only_main_content: true,
                ..Default::default()
            },
        );
        assert_eq!(parsed.metadata.title.as_deref(), Some("Annual Review"));
        assert!(parsed.markdown.contains("# Lumen Sensor"));
        assert!(parsed.markdown.contains("| Quarter | Units |"));
        assert!(parsed.markdown.contains("```python\nprint(\"ok\")\n```"));
        assert!(!parsed.markdown.contains("Accept cookies"));
        assert!(!parsed.markdown.contains("Copyright 2026"));
        assert!(parsed.links.contains(&"https://example.com/docs/specs".to_string()));
    }
}
