//! Deterministic local structural Markdown diff engine.
//!
//! Compares two snapshots (live URLs, local Markdown files, or raw strings)
//! with zero external dependencies, producing section-level change summaries,
//! line statistics, similarity ratio, SHA-256 digests, and a unified diff.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::safety::sha256_hex;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffStats {
    pub added_lines: usize,
    pub removed_lines: usize,
    pub unchanged_lines: usize,
    pub changed_sections: usize,
    pub total_sections: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SectionDiff {
    pub heading: String,
    pub status: &'static str,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffReport {
    pub before_label: String,
    pub after_label: String,
    pub before_sha256: String,
    pub after_sha256: String,
    pub changed: bool,
    pub similarity: f64,
    pub stats: DiffStats,
    pub sections: Vec<SectionDiff>,
    pub unified: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal,
    Remove,
    Add,
}

fn normalize_lines(input: &str) -> Vec<String> {
    input
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(|l| l.trim_end().to_string())
        .collect()
}

/// Bounded Myers/DP LCS line diff. For very large inputs (> 2500 lines per side),
/// falls back to a fast trimmed-prefix/suffix + line-multiset diff so memory
/// stays strictly bounded in single-binary local execution.
fn diff_lines(a: &[String], b: &[String]) -> Vec<(Op, String)> {
    let mut start = 0usize;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let mut end_a = a.len();
    let mut end_b = b.len();
    while end_a > start && end_b > start && a[end_a - 1] == b[end_b - 1] {
        end_a -= 1;
        end_b -= 1;
    }

    let mut out = Vec::with_capacity(a.len().max(b.len()) + 16);
    for line in &a[..start] {
        out.push((Op::Equal, line.clone()));
    }

    let mid_a = &a[start..end_a];
    let mid_b = &b[start..end_b];

    if mid_a.is_empty() {
        for line in mid_b {
            out.push((Op::Add, line.clone()));
        }
    } else if mid_b.is_empty() {
        for line in mid_a {
            out.push((Op::Remove, line.clone()));
        }
    } else if mid_a.len().saturating_mul(mid_b.len()) <= 4_000_000 {
        let m = mid_a.len();
        let n = mid_b.len();
        let cols = n + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if mid_a[i] == mid_b[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < m && j < n {
            if mid_a[i] == mid_b[j] {
                out.push((Op::Equal, mid_a[i].clone()));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                out.push((Op::Remove, mid_a[i].clone()));
                i += 1;
            } else {
                out.push((Op::Add, mid_b[j].clone()));
                j += 1;
            }
        }
        while i < m {
            out.push((Op::Remove, mid_a[i].clone()));
            i += 1;
        }
        while j < n {
            out.push((Op::Add, mid_b[j].clone()));
            j += 1;
        }
    } else {
        // Large-file bounded fallback: preserve line order while marking deltas.
        let mut counts_b: BTreeMap<&str, usize> = BTreeMap::new();
        for l in mid_b {
            *counts_b.entry(l.as_str()).or_insert(0) += 1;
        }
        let mut kept_a: BTreeMap<&str, usize> = BTreeMap::new();
        for l in mid_a {
            if let Some(c) = counts_b.get_mut(l.as_str()) {
                if *c > 0 {
                    *c -= 1;
                    *kept_a.entry(l.as_str()).or_insert(0) += 1;
                    out.push((Op::Equal, l.clone()));
                    continue;
                }
            }
            out.push((Op::Remove, l.clone()));
        }
        for l in mid_b {
            if let Some(c) = kept_a.get_mut(l.as_str()) {
                if *c > 0 {
                    *c -= 1;
                    continue;
                }
            }
            out.push((Op::Add, l.clone()));
        }
    }

    for line in &a[end_a..] {
        out.push((Op::Equal, line.clone()));
    }
    out
}

fn split_sections(lines: &[String]) -> Vec<(String, Vec<String>)> {
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut cur_heading = "(intro)".to_string();
    let mut cur_body: Vec<String> = Vec::new();

    for line in lines {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                if !cur_body.is_empty() || !sections.is_empty() {
                    sections.push((cur_heading, std::mem::take(&mut cur_body)));
                }
                cur_heading = trimmed.to_string();
                continue;
            }
        }
        if !trimmed.is_empty() {
            cur_body.push(trimmed.to_string());
        }
    }
    if !cur_body.is_empty() || sections.is_empty() {
        sections.push((cur_heading, cur_body));
    }
    sections
}

fn format_unified(ops: &[(Op, String)], before_label: &str, after_label: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!("--- {before_label}\n+++ {after_label}\n"));
    let ctx = 2usize;
    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(i, (op, _))| (*op != Op::Equal).then_some(i))
        .collect();
    if changed_indices.is_empty() {
        return out;
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in changed_indices {
        let lo = idx.saturating_sub(ctx);
        let hi = (idx + ctx + 1).min(ops.len());
        if let Some(last) = ranges.last_mut() {
            if lo <= last.1 {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        ranges.push((lo, hi));
    }

    for (lo, hi) in ranges {
        out.push_str(&format!("@@ hunk {lo}..{hi} @@\n"));
        for (op, line) in &ops[lo..hi] {
            let prefix = match op {
                Op::Equal => ' ',
                Op::Remove => '-',
                Op::Add => '+',
            };
            out.push(prefix);
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

pub fn diff_markdown(
    before: &str,
    after: &str,
    before_label: &str,
    after_label: &str,
) -> DiffReport {
    let before_sha256 = sha256_hex(before);
    let after_sha256 = sha256_hex(after);
    let a = normalize_lines(before);
    let b = normalize_lines(after);
    let ops = diff_lines(&a, &b);

    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;
    let mut unchanged_lines = 0usize;
    for (op, _) in &ops {
        match op {
            Op::Add => added_lines += 1,
            Op::Remove => removed_lines += 1,
            Op::Equal => unchanged_lines += 1,
        }
    }

    let total_tokens = (2 * unchanged_lines + added_lines + removed_lines) as f64;
    let similarity = if total_tokens == 0.0 {
        1.0
    } else {
        ((2.0 * unchanged_lines as f64 / total_tokens) * 10_000.0).round() / 10_000.0
    };

    let sec_a = split_sections(&a);
    let sec_b = split_sections(&b);
    let mut map_a: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for (h, body) in sec_a {
        if !map_a.contains_key(&h) {
            order.push(h.clone());
        }
        map_a.entry(h).or_default().extend(body);
    }
    let mut map_b: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (h, body) in sec_b {
        if !map_a.contains_key(&h) && !map_b.contains_key(&h) {
            order.push(h.clone());
        }
        map_b.entry(h).or_default().extend(body);
    }

    let mut sections = Vec::new();
    let mut changed_sections = 0usize;
    for heading in order {
        match (map_a.get(&heading), map_b.get(&heading)) {
            (Some(la), Some(lb)) => {
                if la == lb {
                    sections.push(SectionDiff {
                        heading,
                        status: "unchanged",
                        added: Vec::new(),
                        removed: Vec::new(),
                    });
                } else {
                    changed_sections += 1;
                    let s_ops = diff_lines(la, lb);
                    let added = s_ops
                        .iter()
                        .filter(|(op, _)| *op == Op::Add)
                        .map(|(_, l)| l.clone())
                        .collect();
                    let removed = s_ops
                        .iter()
                        .filter(|(op, _)| *op == Op::Remove)
                        .map(|(_, l)| l.clone())
                        .collect();
                    sections.push(SectionDiff {
                        heading,
                        status: "modified",
                        added,
                        removed,
                    });
                }
            }
            (Some(la), None) => {
                changed_sections += 1;
                sections.push(SectionDiff {
                    heading,
                    status: "removed",
                    added: Vec::new(),
                    removed: la.clone(),
                });
            }
            (None, Some(lb)) => {
                changed_sections += 1;
                sections.push(SectionDiff {
                    heading,
                    status: "added",
                    added: lb.clone(),
                    removed: Vec::new(),
                });
            }
            (None, None) => {}
        }
    }

    let changed = added_lines > 0 || removed_lines > 0;
    let unified = format_unified(&ops, before_label, after_label);
    let total_sections = sections.len();

    DiffReport {
        before_label: before_label.to_string(),
        after_label: after_label.to_string(),
        before_sha256,
        after_sha256,
        changed,
        similarity,
        stats: DiffStats {
            added_lines,
            removed_lines,
            unchanged_lines,
            changed_sections,
            total_sections,
        },
        sections,
        unified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_section_and_line_changes() {
        let before = "# Pricing\n\nPro plan is $20/mo.\n\n## Limits\n\n100 pages/day.\n";
        let after = "# Pricing\n\nPro plan is $25/mo.\n\n## Limits\n\n100 pages/day.\n\n## Enterprise\n\nCustom SLA.\n";
        let rep = diff_markdown(before, after, "v1.md", "v2.md");
        assert!(rep.changed);
        assert!(rep.similarity > 0.4 && rep.similarity < 1.0);
        assert_eq!(rep.stats.changed_sections, 2);
        assert!(rep.sections.iter().any(|s| s.heading == "# Pricing" && s.status == "modified"));
        assert!(rep.sections.iter().any(|s| s.heading == "## Limits" && s.status == "unchanged"));
        assert!(rep.sections.iter().any(|s| s.heading == "## Enterprise" && s.status == "added"));
        assert!(rep.unified.contains("-Pro plan is $20/mo."));
        assert!(rep.unified.contains("+Pro plan is $25/mo."));
    }

    #[test]
    fn identical_inputs_report_unchanged() {
        let doc = "# Same\n\nNo drift here.\n";
        let rep = diff_markdown(doc, doc, "a", "b");
        assert!(!rep.changed);
        assert_eq!(rep.similarity, 1.0);
        assert_eq!(rep.before_sha256, rep.after_sha256);
    }
}
