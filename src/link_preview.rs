//! Link previews: fetches a page's Open Graph title, description, and image for the selected link.
//!
//! Requests go through macOS's bundled `/usr/bin/curl`, one hop at a time, so every redirect target
//! is checked before it is contacted. Copied links are untrusted input: private-network addresses
//! and links that look single-use or credential-bearing are never fetched.

use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rune::AppHandle;

use crate::model::{strip_tracking_params, truncate_chars};
use crate::store::HistoryStore;
use crate::ui::ClippyState;

const USER_AGENT: &str = "Clippy/0.1 (link preview)";
const MAX_HTML_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 6 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
/// Skips links the user only passes over while arrowing through the list or typing a search.
const SELECTION_DEBOUNCE: Duration = Duration::from_millis(250);
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// Page metadata cached per link clip. All text is empty when a page offers no metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkPreview {
    pub title: String,
    pub description: String,
    pub site_name: String,
    pub image_path: Option<PathBuf>,
}

#[derive(Clone, Copy)]
enum Status {
    Loading,
    Failed(Instant),
}

/// Background queue that fetches previews for selected links and stores them in SQLite.
#[derive(Clone)]
pub struct LinkPreviewQueue {
    tx: Sender<(u64, String)>,
    status: Arc<Mutex<HashMap<u64, Status>>>,
}

impl LinkPreviewQueue {
    pub fn spawn(store: HistoryStore, handle: AppHandle<ClippyState>) -> Self {
        let (tx, rx) = mpsc::channel::<(u64, String)>();
        let status: Arc<Mutex<HashMap<u64, Status>>> = Arc::default();
        let worker_status = status.clone();
        std::thread::Builder::new()
            .name("clippy-link-preview".into())
            .spawn(move || {
                while let Ok(mut job) = rx.recv() {
                    while let Ok(newer) = rx.recv_timeout(SELECTION_DEBOUNCE) {
                        job = newer;
                    }
                    let (clip_id, url) = job;
                    {
                        let mut map = worker_status.lock().unwrap_or_else(|e| e.into_inner());
                        match map.get(&clip_id) {
                            Some(Status::Loading) => continue,
                            Some(Status::Failed(at)) if at.elapsed() < RETRY_AFTER => continue,
                            _ => map.insert(clip_id, Status::Loading),
                        };
                    }
                    let (store, handle, status) =
                        (store.clone(), handle.clone(), worker_status.clone());
                    std::thread::spawn(move || {
                        let fetched = fetch(&url);
                        let mut map = status.lock().unwrap_or_else(|e| e.into_inner());
                        match fetched {
                            Some((preview, image)) => {
                                store.save_link_preview(clip_id, &preview, image.as_deref());
                                map.remove(&clip_id);
                            }
                            None => {
                                map.insert(clip_id, Status::Failed(Instant::now()));
                            }
                        }
                        drop(map);
                        handle.update(|state, _| state.refresh_from_store());
                    });
                }
            })
            .expect("spawn clippy-link-preview worker");
        Self { tx, status }
    }

    pub fn request(&self, clip_id: u64, url: &str) {
        let _ = self.tx.send((clip_id, url.to_owned()));
    }

    pub fn has_failed(&self, clip_id: u64) -> bool {
        let map = self.status.lock().unwrap_or_else(|e| e.into_inner());
        matches!(map.get(&clip_id), Some(Status::Failed(_)))
    }
}

/// Whether a link is safe to open automatically. Rejects links whose query or path suggests a
/// credential or a one-time action, because fetching those could leak or consume them.
pub fn is_previewable(url: &str) -> bool {
    const SECRET_KEYS: [&str; 24] = [
        "token", "code", "key", "apikey", "api_key", "auth", "sig", "signature", "password", "passwd",
        "pwd", "pass", "secret", "otp", "session", "sessionid", "sid", "jwt", "ticket", "invite",
        "x-amz-signature", "x-goog-signature", "credential", "hash",
    ];
    const ACTION_SEGMENTS: [&str; 15] = [
        "reset-password", "password-reset", "reset", "verify", "verify-email", "verification",
        "confirm", "activate", "magic-link", "magic", "unsubscribe", "logout", "signout", "oauth",
        "callback",
    ];
    let Some(target) = Target::parse(url) else { return false };
    let path_and_query = url.split('#').next().unwrap_or(url);
    let (path, query) = path_and_query.split_once('?').unwrap_or((path_and_query, ""));

    let secret_query = query.split('&').any(|pair| {
        let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
        SECRET_KEYS.contains(&key.as_str()) || key.ends_with("token")
    });
    let action_path = path.split('/').skip(3).any(|segment| {
        ACTION_SEGMENTS.contains(&segment.to_ascii_lowercase().as_str())
    });
    let private_name = !target.host.contains('.')
        || [".local", ".internal", ".lan", ".home", ".test", ".localhost"]
            .iter()
            .any(|suffix| target.host.ends_with(suffix));
    let private_ip = target.host.parse::<Ipv4Addr>().is_ok_and(|ip| !is_public_ip(ip.into()));
    !(secret_query || action_path || private_name || private_ip)
}

/// Fetches metadata and, when offered, the encoded preview image.
pub fn fetch(url: &str) -> Option<(LinkPreview, Option<Vec<u8>>)> {
    if !is_previewable(url) {
        return None;
    }
    let clean = strip_tracking_params(url);
    if let Some(endpoint) = x_oembed_endpoint(&clean) {
        let response = http_get(&endpoint, MAX_HTML_BYTES)?;
        return Some((parse_x_oembed(&response.body)?, None));
    }

    let response = http_get(&clean, MAX_HTML_BYTES)?;
    if !response.content_type.contains("html") {
        return Some((LinkPreview::default(), None));
    }
    let (preview, image_url) = parse_html(&String::from_utf8_lossy(&response.body));
    let image = image_url
        .and_then(|src| resolve_url(&response.url, &src))
        .and_then(|src| http_get(&src, MAX_IMAGE_BYTES))
        .filter(|image| !image.truncated && is_supported_image(&image.body))
        .map(|image| image.body);
    Some((preview, image))
}

struct Target {
    host: String,
    port: u16,
}

impl Target {
    /// Accepts only plain ASCII hosts, so this parser and curl's cannot disagree about the host.
    fn parse(url: &str) -> Option<Self> {
        if url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\') {
            return None;
        }
        let (default_port, rest) = if let Some(rest) = url.strip_prefix("https://") {
            (443, rest)
        } else {
            (80, url.strip_prefix("http://")?)
        };
        let authority = rest.split(['/', '?', '#']).next()?;
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, port.parse().ok()?),
            None => (authority, default_port),
        };
        let valid = !host.is_empty()
            && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        valid.then(|| Self { host: host.to_ascii_lowercase(), port })
    }

    /// Resolves the host, returning addresses only when every one of them is public.
    fn public_addresses(&self) -> Option<Vec<IpAddr>> {
        let ips: Vec<IpAddr> =
            (self.host.as_str(), self.port).to_socket_addrs().ok()?.map(|addr| addr.ip()).collect();
        (!ips.is_empty() && ips.iter().all(|ip| is_public_ip(*ip))).then_some(ips)
    }
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..128).contains(&b))
                || (a, b, c) == (192, 0, 0))
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ip(mapped.into());
            }
            let s = v6.segments();
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [.., a, b, c, d] = v6.octets();
                return is_public_ip(Ipv4Addr::new(a, b, c, d).into());
            }
            // Only 2000::/3 is globally routable.
            s[0] & 0xe000 == 0x2000
        }
    }
}

struct Response {
    url: String,
    content_type: String,
    body: Vec<u8>,
    truncated: bool,
}

fn http_get(url: &str, max_bytes: usize) -> Option<Response> {
    let mut url = url.split('#').next()?.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let target = Target::parse(&url)?;
        let addresses = target
            .public_addresses()?
            .iter()
            .map(|ip| match ip {
                IpAddr::V4(v4) => v4.to_string(),
                IpAddr::V6(v6) => format!("[{v6}]"),
            })
            .collect::<Vec<_>>()
            .join(",");

        // `-q` must come first: it stops the user's ~/.curlrc from changing these requests.
        let mut child = Command::new("/usr/bin/curl")
            .args(["-q", "--silent", "--include", "--suppress-connect-headers", "--globoff"])
            .args(["--compressed", "--proto", "=http,https"])
            .args(["--connect-timeout", "5", "--max-time", "10"])
            .args(["--user-agent", USER_AGENT])
            // Pins the checked addresses so a second DNS answer cannot point somewhere private.
            .args(["--resolve", &format!("{}:{}:{addresses}", target.host, target.port)])
            .args(["--url", &url])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let mut raw = Vec::new();
        let read = child.stdout.take()?.take(max_bytes as u64 + 1).read_to_end(&mut raw);
        let truncated = raw.len() > max_bytes;
        if truncated {
            let _ = child.kill();
        }
        let finished = child.wait().is_ok_and(|status| status.success());
        read.ok()?;
        if !finished && !truncated {
            return None;
        }

        let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let status: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
        let header = |name: &str| {
            head.lines().skip(1).find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
            })
        };
        match status {
            200..=299 => {
                return Some(Response {
                    url,
                    content_type: header("content-type").unwrap_or_default().to_ascii_lowercase(),
                    body: raw.split_off(split + 4),
                    truncated,
                });
            }
            301 | 302 | 303 | 307 | 308 => {
                let next = resolve_url(&url, &header("location")?)?;
                url = next.split('#').next()?.to_owned();
            }
            _ => return None,
        }
    }
    None
}

fn resolve_url(base: &str, reference: &str) -> Option<String> {
    let reference = reference.trim();
    if reference.starts_with("https://") || reference.starts_with("http://") {
        return Some(reference.to_owned());
    }
    let (scheme, rest) = base.split_once("://")?;
    if let Some(network_path) = reference.strip_prefix("//") {
        return Some(format!("{scheme}://{network_path}"));
    }
    let base_path = rest.split(['?', '#']).next()?;
    let authority = base_path.split('/').next()?;
    if reference.starts_with('/') {
        return Some(format!("{scheme}://{authority}{reference}"));
    }
    if reference.is_empty() || reference.split(['/', '?']).next()?.contains(':') {
        return None;
    }
    if reference.starts_with('?') {
        return Some(format!("{scheme}://{base_path}{reference}"));
    }
    let directory = base_path.rfind('/').map_or(authority, |i| &base_path[..i]);
    Some(format!("{scheme}://{directory}/{reference}"))
}

fn is_supported_image(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"GIF8")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

/// X serves no metadata in its pages, but its public oEmbed endpoint returns a post's text.
fn x_oembed_endpoint(url: &str) -> Option<String> {
    let host = Target::parse(url)?.host;
    let is_x = ["x.com", "twitter.com"].iter().any(|domain| {
        host.strip_suffix(domain).is_some_and(|sub| matches!(sub, "" | "www." | "mobile."))
    });
    let path = url.split(['?', '#']).next()?;
    let (user_path, rest) = path.split_once("/status/")?;
    let id: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let user = user_path.rsplit('/').next()?;
    let valid_user = !user.is_empty() && user.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (is_x && valid_user && !id.is_empty()).then(|| {
        format!(
            "https://publish.x.com/oembed?omit_script=1&dnt=true&url=https%3A%2F%2Fx.com%2F{user}%2Fstatus%2F{id}"
        )
    })
}

fn parse_x_oembed(body: &[u8]) -> Option<LinkPreview> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    let author = json.get("author_name")?.as_str()?;
    let handle = json
        .get("author_url")
        .and_then(|v| v.as_str())
        .and_then(|u| u.rsplit('/').next())
        .unwrap_or_default();
    let html = json.get("html")?.as_str()?;
    let paragraph = html.split_once("<p").and_then(|(_, rest)| rest.split_once('>'))?.1;
    let paragraph = paragraph.split("</p>").next()?.replace("<br>", " ");

    let mut text = String::new();
    let mut in_tag = false;
    for ch in paragraph.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => text.push(ch),
            _ => {}
        }
    }
    Some(LinkPreview {
        title: clean_text(&format!("{author} (@{handle})"), 160),
        description: clean_text(&text, 600),
        site_name: "X".into(),
        image_path: None,
    })
}

/// Extracts preview text and the raw image reference from a page.
fn parse_html(html: &str) -> (LinkPreview, Option<String>) {
    let lower = html.to_ascii_lowercase();
    let mut meta: HashMap<String, String> = HashMap::new();
    let mut pos = 0;
    while let Some(found) = lower[pos..].find("<meta") {
        pos += found + "<meta".len();
        let (attributes, consumed) = parse_attributes(&html[pos..]);
        pos += consumed;
        let get = |name: &str| attributes.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        if let (Some(name), Some(content)) = (get("property").or_else(|| get("name")), get("content"))
            && !content.trim().is_empty()
        {
            meta.entry(name.to_ascii_lowercase()).or_insert_with(|| content.to_owned());
        }
    }
    let page_title = lower.find("<title").and_then(|start| {
        let open = start + lower[start..].find('>')? + 1;
        let close = open + lower[open..].find("</title")?;
        Some(html[open..close].to_owned())
    });

    let first = |names: &[&str]| names.iter().find_map(|name| meta.get(*name).cloned());
    let preview = LinkPreview {
        title: clean_text(
            &first(&["og:title", "twitter:title"]).or(page_title).unwrap_or_default(),
            160,
        ),
        description: clean_text(
            &first(&["og:description", "twitter:description", "description"]).unwrap_or_default(),
            600,
        ),
        site_name: clean_text(&first(&["og:site_name"]).unwrap_or_default(), 60),
        image_path: None,
    };
    let image = first(&["og:image:secure_url", "og:image", "og:image:url", "twitter:image"])
        .map(|src| decode_entities(&src));
    (preview, image)
}

/// Parses attributes up to the tag's closing `>`, returning them and the bytes consumed.
fn parse_attributes(input: &str) -> (Vec<(String, String)>, usize) {
    let bytes = input.as_bytes();
    let mut attributes = Vec::new();
    let mut i = 0;
    let skip_space = |mut i: usize| {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        i
    };
    loop {
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace() || *b == b'/') {
            i += 1;
        }
        match bytes.get(i) {
            None => return (attributes, i),
            Some(b'>') => return (attributes, i + 1),
            _ => {}
        }
        let name_start = i;
        i += 1;
        while bytes.get(i).is_some_and(|b| !b.is_ascii_whitespace() && !matches!(b, b'=' | b'>' | b'/')) {
            i += 1;
        }
        let name = String::from_utf8_lossy(&bytes[name_start..i]).to_ascii_lowercase();
        let after_name = skip_space(i);
        if bytes.get(after_name) != Some(&b'=') {
            attributes.push((name, String::new()));
            continue;
        }
        i = skip_space(after_name + 1);
        let value = match bytes.get(i) {
            Some(&quote @ (b'"' | b'\'')) => {
                let start = i + 1;
                let end = bytes[start..].iter().position(|b| *b == quote).map_or(bytes.len(), |n| start + n);
                i = (end + 1).min(bytes.len());
                &bytes[start..end]
            }
            _ => {
                let start = i;
                while bytes.get(i).is_some_and(|b| !b.is_ascii_whitespace() && *b != b'>') {
                    i += 1;
                }
                &bytes[start..i]
            }
        };
        attributes.push((name, String::from_utf8_lossy(value).into_owned()));
    }
}

fn clean_text(raw: &str, max_chars: usize) -> String {
    let decoded = decode_entities(raw);
    let visible: String = decoded.chars().filter(|c| c.is_whitespace() || !c.is_control()).collect();
    truncate_chars(&visible.split_whitespace().collect::<Vec<_>>().join(" "), max_chars)
}

fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest.find(';').filter(|end| *end <= 10).and_then(|end| {
            let ch = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                "mdash" => '—',
                "ndash" => '–',
                "hellip" => '…',
                "middot" => '·',
                "lsquo" => '‘',
                "rsquo" => '’',
                "ldquo" => '“',
                "rdquo" => '”',
                entity => {
                    let number = entity.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((ch, end + 1))
        });
        let (ch, len) = decoded.unwrap_or(('&', 1));
        out.push(ch);
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_open_graph_metadata() {
        let html = r#"<html><head><title>Fallback</title>
            <META content='Tom &amp; Jerry&#39;s > "Best"' property="og:title">
            <meta name=description content="Plain">
            <meta property="og:description" content="Line one
              line two"/>
            <meta property="og:image" content="/art.png?a=1&amp;b=2">
            <meta property="og:site_name" content="Spotify"></head>"#;
        let (preview, image) = parse_html(html);
        assert_eq!(preview.title, "Tom & Jerry's > \"Best\"");
        assert_eq!(preview.description, "Line one line two");
        assert_eq!(preview.site_name, "Spotify");
        assert_eq!(image.as_deref(), Some("/art.png?a=1&b=2"));
    }

    #[test]
    fn falls_back_to_title_and_survives_malformed_html() {
        assert_eq!(parse_html("<title>Only é title</title>").0.title, "Only é title");
        for html in ["<meta", "<meta content=\"é", "<meta =", "<title>", "&#xffffffff; & é &é;", ""] {
            let _ = parse_html(html);
            let _ = decode_entities(html);
        }
    }

    #[test]
    fn resolves_relative_references() {
        let base = "https://a.com/x/y?q=1";
        assert_eq!(resolve_url(base, "//cdn.com/i.png").unwrap(), "https://cdn.com/i.png");
        assert_eq!(resolve_url(base, "/i.png").unwrap(), "https://a.com/i.png");
        assert_eq!(resolve_url(base, "i.png").unwrap(), "https://a.com/x/i.png");
        assert_eq!(resolve_url("https://a.com", "i.png").unwrap(), "https://a.com/i.png");
        assert_eq!(resolve_url(base, "data:image/png;base64,x"), None);
        assert_eq!(resolve_url(base, "file:///etc/passwd"), None);
    }

    #[test]
    fn refuses_private_and_sensitive_links() {
        for url in [
            "http://169.254.169.254/latest/meta-data",
            "http://127.0.0.1:8080/",
            "http://192.168.1.1/",
            "http://printer.local/",
            "https://user:pw@example.com/",
            "https://example.com\\@127.0.0.1/",
            "https://example.com/login?token=abc",
            "https://example.com/cb?access_token=abc",
            "https://example.com/reset-password/abc",
            "https://b.s3.amazonaws.com/f?X-Amz-Signature=abc",
        ] {
            assert!(!is_previewable(url), "{url}");
        }
        for url in [
            "https://open.spotify.com/track/3hNKGUvIRBeQmvXfl7Ogjs?si=94ca160868184cee",
            "https://x.com/jack/status/20",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        ] {
            assert!(is_previewable(url), "{url}");
        }
    }

    #[test]
    fn classifies_public_addresses() {
        for ip in ["10.0.0.1", "100.64.0.1", "0.0.0.0", "::1", "fd00::1", "fe80::1", "::ffff:127.0.0.1", "64:ff9b::7f00:1"] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "2606:4700::1111", "64:ff9b::101:101"] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        let localhost = Target { host: "localhost".into(), port: 80 };
        assert!(localhost.public_addresses().is_none());
    }

    #[test]
    fn x_posts_use_oembed() {
        assert!(x_oembed_endpoint("https://x.com/jack/status/20/photo/1").unwrap().ends_with("jack%2Fstatus%2F20"));
        assert!(x_oembed_endpoint("https://mobile.twitter.com/jack/status/20").is_some());
        assert!(x_oembed_endpoint("https://notx.com/jack/status/20").is_none());
        assert!(x_oembed_endpoint("https://x.com/jack").is_none());

        let body = br#"{"author_name":"jack","author_url":"https://x.com/jack","html":"<blockquote><p lang=\"en\">just setting<br>up my <a href=\"x\">twttr</a> &amp; co</p>&mdash; jack</blockquote>"}"#;
        let preview = parse_x_oembed(body).unwrap();
        assert_eq!(preview.title, "jack (@jack)");
        assert_eq!(preview.description, "just setting up my twttr & co");
    }

    #[test]
    #[ignore = "needs network access"]
    fn fetches_live_previews() {
        for (url, wants_image) in [
            ("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC?si=abc", true),
            ("https://x.com/jack/status/20", false),
            ("https://github.com/rust-lang/rust", true),
            ("https://youtu.be/dQw4w9WgXcQ", true),
        ] {
            let (preview, image) = fetch(url).unwrap_or_else(|| panic!("no preview for {url}"));
            println!("{url}: {preview:?}, image bytes: {:?}", image.as_ref().map(Vec::len));
            assert!(!preview.title.is_empty() && !preview.description.is_empty(), "{url}");
            assert_eq!(image.is_some(), wants_image, "{url}");
        }
    }
}
