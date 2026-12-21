//! Core clipboard item model, smart content classification, color math, URL cleaning, and fuzzy filtering.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Top-level filter tabs in the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FilterTab {
    #[default]
    All,
    Text,
    Images,
    Files,
}

impl FilterTab {
    pub const ALL: [FilterTab; 4] = [FilterTab::All, FilterTab::Text, FilterTab::Images, FilterTab::Files];

    pub fn label(self) -> &'static str {
        match self {
            FilterTab::All => "All",
            FilterTab::Text => "Text",
            FilterTab::Images => "Images",
            FilterTab::Files => "Files",
        }
    }

    pub fn next(self) -> Self {
        match self {
            FilterTab::All => FilterTab::Text,
            FilterTab::Text => FilterTab::Images,
            FilterTab::Images => FilterTab::Files,
            FilterTab::Files => FilterTab::All,
        }
    }
}

/// Content classification of a clipboard entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClipKind {
    Text {
        words: usize,
        chars: usize,
        lines: usize,
    },
    Code {
        language: String,
        lines: usize,
        chars: usize,
    },
    Link {
        host: String,
        url: String,
        has_tracking: bool,
    },
    Color {
        hex: String,
        r: u8,
        g: u8,
        b: u8,
    },
    Image {
        width: u32,
        height: u32,
        byte_len: usize,
        blob_path: PathBuf,
        #[serde(default)]
        ocr_done: bool,
    },
    File {
        paths: Vec<PathBuf>,
        total_bytes: u64,
    },
    /// Ephemeral RAM-only protected secret (OTP, API key, token, password, payment card).
    /// Never written to SQLite or FTS5.
    Secret {
        kind_label: String,
        short_label: String,
        reason: String,
        masked_preview: String,
        expires_at: u64,
    },
}

/// A single persisted clipboard item.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClipItem {
    pub id: u64,
    pub content_hash: u64,
    pub kind: ClipKind,
    pub title: String,
    pub full_text: Option<String>,
    pub source_app: String,
    pub source_bundle_id: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub pinned: bool,
    pub repeat_count: u32,
}

impl ClipItem {
    /// Quiet single-line subtitle for the left feed row: e.g. `Cursor · Rust · 1m`.
    pub fn row_subtitle(&self, now_secs: u64) -> String {
        let age = relative_age(self.updated_at, now_secs);
        match &self.kind {
            ClipKind::Code { language, .. } => format!("{} · {} · {age}", self.source_app, language),
            ClipKind::Color { .. } => format!("{} · Color · {age}", self.source_app),
            ClipKind::Link { host, .. } => format!("{} · {} · {age}", self.source_app, host),
            ClipKind::Image { width, height, .. } => {
                if self.full_text.as_deref().is_some_and(|t| !t.trim().is_empty()) {
                    format!("{width} × {height} · OCR · {age}")
                } else {
                    format!("{width} × {height} PNG · {age}")
                }
            }
            ClipKind::File { total_bytes, .. } => {
                format!("{} · {} · {age}", self.source_app, format_bytes(*total_bytes))
            }
            ClipKind::Text { words, .. } => {
                if *words <= 3 {
                    format!("{} · {age}", self.source_app)
                } else {
                    format!("{} · {words} words · {age}", self.source_app)
                }
            }
            ClipKind::Secret { expires_at, .. } => {
                let left = format_countdown(expires_at.saturating_sub(now_secs));
                format!("Protected · clears in {left}")
            }
        }
    }

    /// Structured header line for the right preview stage.
    pub fn stage_header(&self, now_secs: u64) -> String {
        let age = relative_age(self.updated_at, now_secs);
        match &self.kind {
            ClipKind::Code { language, lines, chars } => {
                format!("{} · {language} · {lines} lines · {chars} chars", self.source_app)
            }
            ClipKind::Color { r, g, b, .. } => {
                let ratio = contrast_ratio_for_swatch(*r, *g, *b);
                let grade = if ratio >= 7.0 { "AAA" } else if ratio >= 4.5 { "AA" } else { "AA Large" };
                format!("{} · Color · WCAG {grade} {ratio:.1}:1", self.source_app)
            }
            ClipKind::Link { host, .. } => format!("{} · Link · {host} · {age}", self.source_app),
            ClipKind::Image { width, height, byte_len, ocr_done, .. } => {
                let ocr_tag = if self.full_text.as_deref().is_some_and(|t| !t.trim().is_empty()) {
                    " · OCR"
                } else if !*ocr_done {
                    " · Scanning…"
                } else {
                    ""
                };
                format!(
                    "{} · {width} × {height} · {}{ocr_tag}",
                    self.source_app,
                    format_bytes(*byte_len as u64)
                )
            }
            ClipKind::File { paths, total_bytes } => {
                let kind = if paths.len() > 1 {
                    format!("{} files", paths.len())
                } else {
                    paths
                        .first()
                        .and_then(|p| p.extension())
                        .map(|e| format!("{} Document", e.to_string_lossy().to_uppercase()))
                        .unwrap_or_else(|| "File".into())
                };
                format!("{} · {kind} · {}", self.source_app, format_bytes(*total_bytes))
            }
            ClipKind::Text { words, chars, .. } => {
                format!("{} · {words} words · {chars} chars · {age}", self.source_app)
            }
            ClipKind::Secret { short_label, expires_at, .. } => {
                let left = format_countdown(expires_at.saturating_sub(now_secs));
                format!("{} · {short_label} · {left}", self.source_app)
            }
        }
    }

    /// Ambient hue tint color `[r, g, b]` in `0.0..=1.0` for the preview stage glow.
    pub fn accent_rgb(&self) -> [f32; 3] {
        match &self.kind {
            ClipKind::Color { r, g, b, .. } => [*r as f32 / 255.0, *g as f32 / 255.0, *b as f32 / 255.0],
            ClipKind::Code { .. } => [0.38, 0.65, 0.98],
            ClipKind::Link { .. } => [0.20, 0.83, 0.60],
            ClipKind::Image { .. } => [0.96, 0.45, 0.71],
            ClipKind::File { .. } => [0.97, 0.44, 0.44],
            ClipKind::Secret { .. } => [0.98, 0.62, 0.24],
            ClipKind::Text { .. } => {
                if self.pinned {
                    [1.0, 0.84, 0.04]
                } else {
                    [0.98, 0.75, 0.14]
                }
            }
        }
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn hash_bytes(tag: &str, bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    tag.hash(&mut h);
    bytes.hash(&mut h);
    h.finish()
}

/// Classifies raw clipboard text into Color, Link, Code, or Plain Text.
pub fn classify_text(raw: &str) -> (ClipKind, String) {
    let trimmed = raw.trim();

    if let Some((hex, r, g, b)) = parse_color(trimmed) {
        return (ClipKind::Color { hex: hex.clone(), r, g, b }, hex);
    }

    if let Some((host, has_tracking)) = parse_url(trimmed) {
        let title = url_display_title(trimmed, &host);
        return (
            ClipKind::Link {
                host,
                url: trimmed.to_owned(),
                has_tracking,
            },
            title,
        );
    }

    let lines = raw.lines().count().max(1);
    let chars = raw.chars().count();
    let first_line = raw
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(str::trim)
        .unwrap_or(trimmed);
    let title = truncate_chars(first_line, 68);

    if let Some(lang) = detect_code_language(raw) {
        return (
            ClipKind::Code {
                language: lang.to_owned(),
                lines,
                chars,
            },
            title,
        );
    }

    let words = trimmed.split_whitespace().count();
    (ClipKind::Text { words, chars, lines }, title)
}

pub fn parse_color(s: &str) -> Option<(String, u8, u8, u8)> {
    let s = s.trim();
    if let Some(hex_body) = s.strip_prefix('#') {
        if hex_body.len() == 6 && hex_body.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex_body[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex_body[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex_body[4..6], 16).ok()?;
            return Some((format!("#{}", hex_body.to_uppercase()), r, g, b));
        }
        if hex_body.len() == 3 && hex_body.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex_body[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex_body[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex_body[2..3], 16).ok()? * 17;
            return Some((format!("#{r:02X}{g:02X}{b:02X}"), r, g, b));
        }
    }
    if let Some(inner) = s.strip_prefix("rgb(").and_then(|v| v.strip_suffix(')')) {
        let parts: Vec<u8> = inner.split(',').filter_map(|p| p.trim().parse().ok()).collect();
        if parts.len() == 3 {
            let (r, g, b) = (parts[0], parts[1], parts[2]);
            return Some((format!("#{r:02X}{g:02X}{b:02X}"), r, g, b));
        }
    }
    None
}

pub fn color_to_rgb_string(r: u8, g: u8, b: u8) -> String {
    format!("rgb({r}, {g}, {b})")
}

pub fn color_to_swiftui(hex: &str) -> String {
    let body = hex.trim_start_matches('#');
    format!("Color(hex: 0x{body})")
}

/// Approximate sRGB → OKLCH string for developer-friendly color copying.
pub fn color_to_oklch(r: u8, g: u8, b: u8) -> String {
    let lin = |c: u8| {
        let s = c as f64 / 255.0;
        if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    let (lr, lg, lb) = (lin(r), lin(g), lin(b));
    let l = (0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb).cbrt();
    let m = (0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb).cbrt();
    let s = (0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb).cbrt();
    let ok_l = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
    let ok_a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let ok_b = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    let c = ok_a.hypot(ok_b);
    let mut h = ok_b.atan2(ok_a).to_degrees();
    if h < 0.0 {
        h += 360.0;
    }
    format!("oklch({ok_l:.2} {c:.2} {h:.0})")
}

pub fn contrast_ratio_for_swatch(r: u8, g: u8, b: u8) -> f32 {
    let rel = |c: u8| {
        let s = c as f32 / 255.0;
        if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    let bg_lum = 0.2126 * rel(r) + 0.7152 * rel(g) + 0.0722 * rel(b);
    let fg_lum = if is_light_color(r, g, b) { 0.008_f32 } else { 1.0_f32 };
    let (hi, lo) = if fg_lum > bg_lum { (fg_lum, bg_lum) } else { (bg_lum, fg_lum) };
    (hi + 0.05) / (lo + 0.05)
}

pub fn is_light_color(r: u8, g: u8, b: u8) -> bool {
    (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) > 165.0
}

pub fn parse_url(s: &str) -> Option<(String, bool)> {
    if s.contains(char::is_whitespace) {
        return None;
    }
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://"))?;
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty() || !host.contains('.') {
        return None;
    }
    let has_tracking = s.contains("utm_") || s.contains("fbclid=") || s.contains("gclid=") || s.contains("ref=");
    Some((host.trim_start_matches("www.").to_owned(), has_tracking))
}

pub fn strip_tracking_params(url: &str) -> String {
    let Some((base, query_and_frag)) = url.split_once('?') else {
        return url.to_owned();
    };
    let (query, frag) = match query_and_frag.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (query_and_frag, None),
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|kv| {
            let key = kv.split('=').next().unwrap_or("").to_lowercase();
            !key.starts_with("utm_")
                && key != "fbclid"
                && key != "gclid"
                && key != "mc_cid"
                && key != "mc_eid"
                && key != "ref"
                && key != "si"
        })
        .collect();
    let mut out = base.to_owned();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

fn url_display_title(url: &str, host: &str) -> String {
    let stripped = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.");
    if host == "github.com" {
        let path = stripped.trim_start_matches("github.com/").split(['?', '#']).next().unwrap_or("");
        if !path.is_empty() {
            return truncate_chars(path.trim_end_matches('/'), 54);
        }
    }
    truncate_chars(stripped.split(['?', '#']).next().unwrap_or(host), 54)
}

pub fn detect_code_language(src: &str) -> Option<&'static str> {
    let t = src.trim();
    if t.len() < 8 {
        return None;
    }
    if (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']')) {
        if serde_json::from_str::<serde_json::Value>(t).is_ok() {
            return Some("JSON");
        }
    }
    let has_rust = t.contains("fn ") && (t.contains("->") || t.contains("let ") || t.contains("::"));
    if has_rust || t.contains("pub fn ") || t.contains("impl ") && t.contains('{') {
        return Some("Rust");
    }
    if t.contains("func ") && (t.contains(":=") || t.contains("error") || t.contains("package ") || t.contains("nil"))
        || (t.contains("package ") && t.contains("import "))
        || (t.contains(":=") && t.contains("err != nil"))
    {
        return Some("Go");
    }
    if (t.contains("func ") && t.contains("->")) || t.contains("struct ") && t.contains(": View") {
        return Some("Swift");
    }
    if t.contains("const ") && t.contains("=>")
        || t.contains("interface ") && t.contains('{')
        || t.contains("export function ")
        || t.contains("export default ")
        || (t.contains("function ") && t.contains('{'))
    {
        return Some("TypeScript");
    }
    if t.contains("def ") && t.contains(':') && (t.contains("return ") || t.contains("import ") || t.contains("self")) {
        return Some("Python");
    }
    if t.starts_with('<') && t.ends_with('>') && t.contains("</") {
        return Some("HTML");
    }
    let upper = t.to_uppercase();
    if (upper.starts_with("SELECT ") || upper.starts_with("INSERT ") || upper.starts_with("CREATE TABLE "))
        && upper.contains("FROM ")
    {
        return Some("SQL");
    }
    if t.starts_with("#!/") || (t.lines().count() >= 2 && (t.contains("cargo ") || t.contains("git ") || t.contains("curl "))) {
        return Some("Shell");
    }
    None
}

pub fn to_title_case(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

pub fn relative_age(then_secs: u64, now_secs: u64) -> String {
    let diff = now_secs.saturating_sub(then_secs);
    if diff < 45 {
        "now".into()
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else if diff < 86_400 {
        format!("{}h", diff / 3600)
    } else {
        format!("{}d", diff / 86_400)
    }
}

pub fn format_countdown(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem:02}s")
        }
    } else {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins:02}m")
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", (bytes + 512) / 1024)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_hex_color_and_conversions() {
        let (kind, title) = classify_text("#7857ff");
        assert_eq!(title, "#7857FF");
        match kind {
            ClipKind::Color { r, g, b, .. } => {
                assert_eq!((r, g, b), (0x78, 0x57, 0xFF));
                assert_eq!(color_to_rgb_string(r, g, b), "rgb(120, 87, 255)");
                assert_eq!(color_to_swiftui("#7857FF"), "Color(hex: 0x7857FF)");
                assert!(color_to_oklch(r, g, b).starts_with("oklch("));
            }
            other => panic!("expected color, got {other:?}"),
        }
    }

    #[test]
    fn strips_utm_tracking_params() {
        let clean = strip_tracking_params("https://github.com/anomalyco/rune?utm_source=x&tab=readme#top");
        assert_eq!(clean, "https://github.com/anomalyco/rune?tab=readme#top");
        let clean2 = strip_tracking_params("https://github.com/anomalyco/rune?utm_source=x&fbclid=123");
        assert_eq!(clean2, "https://github.com/anomalyco/rune");
    }

    #[test]
    fn detects_rust_and_go_code() {
        let (kind, _) = classify_text("pub fn main() {\n    let x = App::new();\n}");
        assert!(matches!(kind, ClipKind::Code { ref language, .. } if language == "Rust"));

        let go_src = "func PackExportDir(exportDir string) (int, error) {\n    metaPath := filepath.Join(exportDir, \"metadata.json\")\n    if err != nil { return 0, err }\n}";
        let (go_kind, _) = classify_text(go_src);
        assert!(matches!(go_kind, ClipKind::Code { ref language, .. } if language == "Go"));
    }
}
