//! Context-aware secret, OTP, credential, and payment-card detector.
//!
//! Uses both content heuristics AND source-app / active-window-title context (e.g. Gmail/Mail/
//! Messages/WhatsApp/GitHub sudo/AWS Console tabs) so real-world OTP emails, 8-digit codes,
//! API keys, private keys, `.env` blocks, and passwords are caught reliably without false
//! positives on normal code or text.
//!
//! Detected items live strictly in RAM (never written to SQLite or FTS5), stay masked until
//! explicitly revealed, and auto-expire (10 min for OTPs, 30 min for secrets by default).

use std::time::Duration;

/// Where the clipboard copy originated from (app + active window/tab title when available).
#[derive(Clone, Debug, Default)]
pub struct CaptureContext {
    pub app_name: String,
    pub bundle_id: Option<String>,
    pub window_title: Option<String>,
}

impl CaptureContext {
    /// True if the copy came from an email client, messaging app, or browser tab showing
    /// an inbox, auth prompt, 2FA screen, or cloud/API console.
    pub fn is_sensitive_source(&self) -> bool {
        let app_low = self.app_name.to_ascii_lowercase();
        let sensitive_apps = [
            "mail",
            "messages",
            "whatsapp",
            "telegram",
            "signal",
            "spark",
            "mimestream",
            "superhuman",
            "thunderbird",
            "airmail",
            "canary mail",
            "outlook",
            "authy",
            "authenticator",
            "2fas",
            "ente auth",
        ];
        if sensitive_apps.iter().any(|a| app_low.contains(a)) {
            return true;
        }
        if let Some(bid) = &self.bundle_id {
            let b = bid.to_ascii_lowercase();
            let sensitive_bundles = [
                "com.apple.mail",
                "com.apple.mobilesms",
                "net.whatsapp",
                "ru.keepcoder.telegram",
                "org.whispersystems.signal",
                "com.readdle.smartemail",
                "com.microsoft.outlook",
                "com.superhuman",
                "com.mimestream",
                "com.authy",
            ];
            if sensitive_bundles.iter().any(|k| b.contains(k)) {
                return true;
            }
        }
        if let Some(title) = &self.window_title {
            let t = title.to_ascii_lowercase();
            let sensitive_titles = [
                "gmail",
                "inbox",
                "mail",
                "outlook",
                "proton",
                "fastmail",
                "icloud",
                "yahoo mail",
                "hey.com",
                "verification",
                "verify",
                "two-factor",
                "2fa",
                "authenticator",
                "sudo",
                "sign in",
                "log in",
                "login",
                "security",
                "api key",
                "api keys",
                "access token",
                "tokens",
                "secrets",
                "credentials",
                "billing",
                "checkout",
                "stripe",
                "aws",
                "console",
                "dashboard",
                "password",
                "recovery",
                "oauth",
            ];
            if sensitive_titles.iter().any(|k| t.contains(k)) {
                return true;
            }
        }
        false
    }

    /// Short human-readable context hint (e.g. `"Gmail"` when copied from a Gmail tab in Zen).
    pub fn context_hint(&self) -> Option<&'static str> {
        let title = self.window_title.as_deref()?.to_ascii_lowercase();
        for &(needle, label) in &[
            ("gmail", "Gmail"),
            ("proton", "Proton Mail"),
            ("outlook", "Outlook"),
            ("fastmail", "Fastmail"),
            ("icloud", "iCloud Mail"),
            ("mail", "Email"),
            ("inbox", "Inbox"),
            ("github", "GitHub"),
            ("stripe", "Stripe"),
            ("aws", "AWS"),
            ("openai", "OpenAI"),
            ("anthropic", "Anthropic"),
            ("vercel", "Vercel"),
            ("supabase", "Supabase"),
            ("cloudflare", "Cloudflare"),
        ] {
            if title.contains(needle) {
                return Some(label);
            }
        }
        None
    }
}

/// Category of detected sensitive clipboard payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretKind {
    Otp,
    ApiKey,
    Token,
    PrivateKey,
    EnvSecret,
    CredentialUrl,
    PaymentCard,
    Password,
}

impl SecretKind {
    pub fn label(self) -> &'static str {
        match self {
            SecretKind::Otp => "One-Time Code",
            SecretKind::ApiKey => "API Key",
            SecretKind::Token => "Auth Token",
            SecretKind::PrivateKey => "Private Key",
            SecretKind::EnvSecret => "Secret Config",
            SecretKind::CredentialUrl => "Credential URL",
            SecretKind::PaymentCard => "Payment Card",
            SecretKind::Password => "Password",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            SecretKind::Otp => "OTP",
            SecretKind::ApiKey => "API Key",
            SecretKind::Token => "Token",
            SecretKind::PrivateKey => "Private Key",
            SecretKind::EnvSecret => "Secret",
            SecretKind::CredentialUrl => "Credential",
            SecretKind::PaymentCard => "Card",
            SecretKind::Password => "Password",
        }
    }

    /// How long the secret stays in Clippy's ephemeral RAM vault before automatic wipe.
    /// Defaults: 10 minutes for OTPs (600 s), 30 minutes for other secrets (1800 s).
    /// Override with `CLIPPY_SECRET_TTL_MINS`.
    pub fn ttl(self) -> Duration {
        if let Ok(mins) = std::env::var("CLIPPY_SECRET_TTL_MINS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or(())
            && mins > 0
        {
            return Duration::from_secs(mins.saturating_mul(60));
        }
        match self {
            SecretKind::Otp => Duration::from_secs(10 * 60),
            _ => Duration::from_secs(30 * 60),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretMatch {
    pub kind: SecretKind,
    /// Safe masked title for the feed list (never exposes the raw secret).
    pub masked_title: String,
    /// Safe masked preview for the right stage when hidden.
    pub masked_preview: String,
    /// Short explanation of why it was protected.
    pub reason: &'static str,
}

/// Known high-confidence API key / token prefixes.
const API_KEY_PREFIXES: &[(&str, &str)] = &[
    ("sk-proj-", "OpenAI API key"),
    ("sk-ant-", "Anthropic API key"),
    ("sk-svcacct-", "OpenAI service key"),
    ("sk_live_", "Stripe live secret key"),
    ("sk_test_", "Stripe test secret key"),
    ("rk_live_", "Stripe restricted key"),
    ("rk_test_", "Stripe restricted key"),
    ("whsec_", "Webhook signing secret"),
    ("github_pat_", "GitHub personal access token"),
    ("ghp_", "GitHub personal access token"),
    ("gho_", "GitHub OAuth token"),
    ("ghu_", "GitHub user token"),
    ("ghs_", "GitHub server token"),
    ("ghr_", "GitHub refresh token"),
    ("glpat-", "GitLab personal access token"),
    ("xoxb-", "Slack bot token"),
    ("xoxp-", "Slack user token"),
    ("xoxa-", "Slack app token"),
    ("xoxr-", "Slack refresh token"),
    ("xapp-", "Slack app-level token"),
    ("AIza", "Google API key"),
    ("AKIA", "AWS access key ID"),
    ("ASIA", "AWS temporary access key"),
    ("SG.", "SendGrid API key"),
    ("re_", "Resend API key"),
    ("sbp_", "Supabase access token"),
    ("lin_api_", "Linear API key"),
    ("hf_", "Hugging Face token"),
    ("npm_", "npm access token"),
    ("pypi-", "PyPI API token"),
    ("dop_v1_", "DigitalOcean token"),
    ("sq0csp-", "Square OAuth secret"),
    ("sq0atp-", "Square access token"),
    ("xai-", "xAI API key"),
    ("gsk_", "Groq API key"),
];

/// Sensitive variable name substrings for `.env` / config assignments.
const ENV_SECRET_KEYS: &[&str] = &[
    "SECRET",
    "TOKEN",
    "API_KEY",
    "APIKEY",
    "PASSWORD",
    "PASSWD",
    "PRIVATE_KEY",
    "AUTH_KEY",
    "ACCESS_KEY",
    "CLIENT_SECRET",
    "SIGNING_KEY",
    "ENCRYPTION_KEY",
    "DATABASE_URL",
    "POSTGRES_URL",
    "REDIS_URL",
    "MONGODB_URI",
    "WEBHOOK_SECRET",
    "JWT_SECRET",
];

/// Convenience helper using default (empty) capture context.
#[cfg(test)]
pub fn detect_secret(raw: &str) -> Option<SecretMatch> {
    detect_secret_with_context(raw, &CaptureContext::default())
}

/// Analyzes clipboard text + source context and returns a `SecretMatch` if it looks like an
/// OTP, API key, token, private key, payment card, credential URL, `.env` secret, or password.
pub fn detect_secret_with_context(raw: &str, ctx: &CaptureContext) -> Option<SecretMatch> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Private key blocks (PEM / OpenSSH / PGP)
    if trimmed.contains("-----BEGIN ") && trimmed.contains("PRIVATE KEY-----") {
        return Some(SecretMatch {
            kind: SecretKind::PrivateKey,
            masked_title: "Private Key · ••••••••".into(),
            masked_preview: "-----BEGIN PRIVATE KEY-----\n••••••••••••••••••••••••\n-----END PRIVATE KEY-----".into(),
            reason: "PEM / SSH private key detected",
        });
    }

    // 2. Credential URLs (postgres://user:pass@host, redis://:pass@host, etc.)
    if let Some(m) = detect_credential_url(trimmed) {
        return Some(m);
    }

    // 3. JWT / Bearer tokens
    if let Some(m) = detect_jwt_or_bearer(trimmed) {
        return Some(m);
    }

    // 4. Known API key prefixes (standalone or embedded in a short copy)
    if let Some(m) = detect_api_key(trimmed) {
        return Some(m);
    }

    // 5. `.env` / KEY=VALUE secret assignments
    if let Some(m) = detect_env_secret(trimmed) {
        return Some(m);
    }

    // 6. OTP / 2FA codes, multi-line OTP emails, & recovery codes (context-aware!)
    if let Some(m) = detect_otp(trimmed, ctx) {
        return Some(m);
    }

    // 7. Payment / Credit card numbers (Luhn-verified)
    if let Some(m) = detect_payment_card(trimmed) {
        return Some(m);
    }

    // 8. 64-hex raw private key (`0x...`)
    if let Some(hex_body) = trimmed.strip_prefix("0x")
        && hex_body.len() == 64
        && hex_body.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Some(SecretMatch {
            kind: SecretKind::PrivateKey,
            masked_title: format!("Private Key · 0x•••{}", &hex_body[60..]),
            masked_preview: format!("0x{}••••••••••••••••{}", &hex_body[..4], &hex_body[60..]),
            reason: "256-bit hex private key detected",
        });
    }

    // 9. High-entropy standalone password (slightly lower threshold if from inbox/auth context)
    if let Some(m) = detect_high_entropy_password(trimmed, ctx.is_sensitive_source()) {
        return Some(m);
    }

    None
}

fn detect_credential_url(s: &str) -> Option<SecretMatch> {
    if s.contains('\n') || s.contains(' ') {
        return None;
    }
    let (scheme, rest) = s.split_once("://")?;
    let valid_scheme = matches!(
        scheme.to_lowercase().as_str(),
        "postgres" | "postgresql" | "mysql" | "mariadb" | "mongodb" | "mongodb+srv" | "redis" | "rediss" | "amqp" | "amqps" | "http" | "https" | "ftp" | "sftp"
    );
    if !valid_scheme {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (userinfo, host) = authority.split_once('@')?;
    let (user, pass) = userinfo.split_once(':')?;
    if pass.is_empty() || host.is_empty() {
        return None;
    }
    Some(SecretMatch {
        kind: SecretKind::CredentialUrl,
        masked_title: format!("{scheme}://{user}:••••@{host}"),
        masked_preview: format!("{scheme}://{user}:••••••••@{host}/•••"),
        reason: "URL with embedded password/credentials",
    })
}

fn detect_jwt_or_bearer(s: &str) -> Option<SecretMatch> {
    if s.contains('\n') {
        return None;
    }
    if let Some(token) = s
        .strip_prefix("Bearer ")
        .or_else(|| s.strip_prefix("bearer "))
        .map(str::trim)
        && token.len() >= 20
        && !token.contains(char::is_whitespace)
    {
        return Some(SecretMatch {
            kind: SecretKind::Token,
            masked_title: format!("Bearer · {}", mask_edge(token, 4, 4)),
            masked_preview: format!("Bearer {}", mask_edge(token, 6, 4)),
            reason: "HTTP Bearer authorization token",
        });
    }

    if s.starts_with("eyJ") && !s.contains(char::is_whitespace) {
        let parts: Vec<&str> = s.split('.').collect();
        if parts.len() == 3
            && parts[0].len() >= 10
            && parts[1].len() >= 10
            && parts[2].len() >= 10
            && parts.iter().all(|p| {
                p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'=')
            })
        {
            return Some(SecretMatch {
                kind: SecretKind::Token,
                masked_title: format!("JWT · {}", mask_edge(s, 6, 4)),
                masked_preview: format!(
                    "{}.••••••••.••••{}",
                    &parts[0][..parts[0].len().min(8)],
                    &parts[2][parts[2].len().saturating_sub(4)..]
                ),
                reason: "JSON Web Token (JWT) detected",
            });
        }
    }
    None
}

fn detect_api_key(s: &str) -> Option<SecretMatch> {
    if s.lines().count() > 10 || s.len() > 2_500 {
        return None;
    }
    for token in s.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '=' | ',' | ';' | '(' | ')' | '{' | '}')) {
        let tok = token.trim();
        if tok.len() < 16 {
            continue;
        }
        if tok.starts_with("sk-")
            && tok.len() >= 24
            && tok.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Some(SecretMatch {
                kind: SecretKind::ApiKey,
                masked_title: format!("API Key · {}", mask_edge(tok, 6, 4)),
                masked_preview: mask_edge(tok, 7, 4),
                reason: "API secret key detected",
            });
        }
        for &(prefix, label) in API_KEY_PREFIXES {
            if tok.starts_with(prefix) && tok.len() >= prefix.len() + 10 {
                return Some(SecretMatch {
                    kind: SecretKind::ApiKey,
                    masked_title: format!("API Key · {}", mask_edge(tok, prefix.len().min(7), 4)),
                    masked_preview: mask_edge(tok, prefix.len().min(8), 4),
                    reason: label,
                });
            }
        }
    }
    None
}

fn detect_env_secret(s: &str) -> Option<SecretMatch> {
    if s.lines().count() > 30 {
        return None;
    }
    let mut secret_keys = Vec::new();
    for line in s.lines() {
        let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let key = lhs.trim();
        let val = rhs.trim().trim_matches('"').trim_matches('\'');
        if key.is_empty()
            || val.len() < 6
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || val.starts_with("your_")
            || val.starts_with("YOUR_")
            || val == "changeme"
            || val == "example"
        {
            continue;
        }
        let upper = key.to_ascii_uppercase();
        if ENV_SECRET_KEYS.iter().any(|&kw| upper.contains(kw)) {
            secret_keys.push(key.to_owned());
        }
    }
    if secret_keys.is_empty() {
        return None;
    }
    let first = &secret_keys[0];
    let title = if secret_keys.len() == 1 {
        format!("{first}=••••••••")
    } else {
        format!("{first}=•••• (+{} more)", secret_keys.len() - 1)
    };
    let preview = secret_keys
        .iter()
        .take(5)
        .map(|k| format!("{k}=••••••••••••••••"))
        .collect::<Vec<_>>()
        .join("\n");
    Some(SecretMatch {
        kind: SecretKind::EnvSecret,
        masked_title: title,
        masked_preview: preview,
        reason: "Environment secret assignment detected",
    })
}

fn detect_otp(s: &str, ctx: &CaptureContext) -> Option<SecretMatch> {
    if s.len() > 1_200 || s.lines().count() > 24 {
        return None;
    }

    let sensitive_source = ctx.is_sensitive_source();

    // 1. Standalone numeric OTP code (single line)
    if !s.contains('\n') && s.bytes().all(|b| b.is_ascii_digit() || b == b' ' || b == b'-') {
        let digits_only: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
        let len = digits_only.len();
        // Always catch 6-digit (`482910`, `482 910`), 8-digit (`40363370`, `4036-3370`),
        // or 4-8 digit numeric codes when copied from Mail/Messages/WhatsApp/auth browser tabs.
        let is_likely_year = len == 4 && (digits_only.starts_with("19") || digits_only.starts_with("20"));
        let matches_standalone = len == 6
            || len == 8
            || (sensitive_source && (4..=8).contains(&len) && !is_likely_year);
        if matches_standalone {
            let tail = &digits_only[len.saturating_sub(2)..];
            let reason = if sensitive_source {
                "One-time code copied from inbox / auth view"
            } else {
                "One-time verification code detected"
            };
            return Some(SecretMatch {
                kind: SecretKind::Otp,
                masked_title: format!("OTP · ••••{tail}"),
                masked_preview: format!("{} {tail}", "•".repeat(len.saturating_sub(2))),
                reason,
            });
        }
    }

    // 2. Recovery / backup code format: `ABCD-EFGH-IJKL` or `1234-5678-9012`
    if !s.contains('\n') && !s.contains(char::is_whitespace) && s.contains('-') {
        let segs: Vec<&str> = s.split('-').collect();
        if (3..=6).contains(&segs.len())
            && segs.iter().all(|g| {
                g.len() == 4
                    && g.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            })
        {
            let tail = segs.last().copied().unwrap_or("••••");
            return Some(SecretMatch {
                kind: SecretKind::Otp,
                masked_title: format!("Recovery Code · ••••-{tail}"),
                masked_preview: format!("••••-••••-{tail}"),
                reason: "2FA recovery code detected",
            });
        }
    }

    // 3. Multi-line or single-line OTP / verification email or SMS message
    let low = s.to_ascii_lowercase();
    let strong_otp_phrases = [
        "otp",
        "verification code",
        "authentication code",
        "sudo authentication",
        "security code",
        "one-time",
        "one time code",
        "single-use code",
        "single use code",
        "passcode",
        "2fa",
        "two-factor",
        "auth code",
        "login code",
        "sign-in code",
        "sign in code",
        "confirmation code",
        "access code",
        "reset code",
        "temporary code",
        "can only be used once",
        "don't share this code",
        "do not share this code",
        "never ask for it",
    ];
    let hit_count = strong_otp_phrases.iter().filter(|h| low.contains(*h)).count();
    let has_expiry_phrase = (low.contains("valid for") || low.contains("expires in"))
        && (low.contains("minute") || low.contains("min"));

    if hit_count >= 1 || (sensitive_source && has_expiry_phrase && low.contains("code")) {
        // Find the best candidate code (prefer a standalone 5-8 digit line or 4-8 digit token).
        let mut candidate: Option<&str> = None;
        for line in s.lines() {
            let lt = line.trim();
            if (4..=8).contains(&lt.len()) && lt.bytes().all(|b| b.is_ascii_digit()) {
                candidate = Some(lt);
                break;
            }
        }
        if candidate.is_none() {
            for word in s.split(|c: char| !c.is_ascii_alphanumeric()) {
                if (4..=8).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_digit()) {
                    // Skip obvious standalone minute counts like "15" (already filtered by len>=4) or years like "2026"
                    if word.len() == 4 && (word.starts_with("19") || word.starts_with("20")) {
                        continue;
                    }
                    candidate = Some(word);
                    break;
                }
            }
        }
        if let Some(code) = candidate {
            let tail = &code[code.len().saturating_sub(2)..];
            let reason = if sensitive_source {
                "Verification email/message from inbox"
            } else {
                "One-time authentication message detected"
            };
            return Some(SecretMatch {
                kind: SecretKind::Otp,
                masked_title: format!("OTP · ••••{tail}"),
                masked_preview: format!("{} {tail}", "•".repeat(code.len().saturating_sub(2))),
                reason,
            });
        }
    }

    None
}

fn detect_payment_card(s: &str) -> Option<SecretMatch> {
    if s.len() > 25 || !s.bytes().all(|b| b.is_ascii_digit() || b == b' ' || b == b'-') {
        return None;
    }
    let digits: Vec<u32> = s.chars().filter_map(|c| c.to_digit(10)).collect();
    if !(13..=19).contains(&digits.len()) {
        return None;
    }
    if !matches!(digits[0], 2 | 3 | 4 | 5 | 6) {
        return None;
    }
    if !luhn_valid(&digits) {
        return None;
    }
    let last4: String = digits[digits.len() - 4..].iter().map(|d| char::from(b'0' + *d as u8)).collect();
    Some(SecretMatch {
        kind: SecretKind::PaymentCard,
        masked_title: format!("Card · •••• {last4}"),
        masked_preview: format!("•••• •••• •••• {last4}"),
        reason: "Payment card number detected (Luhn verified)",
    })
}

fn luhn_valid(digits: &[u32]) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut v = d;
        if double {
            v *= 2;
            if v > 9 {
                v -= 9;
            }
        }
        sum += v;
        double = !double;
    }
    sum % 10 == 0
}

fn detect_high_entropy_password(s: &str, sensitive_source: bool) -> Option<SecretMatch> {
    let min_len = if sensitive_source { 10 } else { 12 };
    if s.len() < min_len || s.len() > 64 || s.chars().any(char::is_whitespace) {
        return None;
    }
    if s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with('/')
        || s.starts_with("~/")
        || s.starts_with('#')
        || s.contains("::")
        || s.contains("->")
        || s.ends_with(".rs")
        || s.ends_with(".go")
        || s.ends_with(".ts")
        || s.ends_with(".png")
        || s.ends_with(".pdf")
    {
        return None;
    }
    if is_uuid(s) {
        return None;
    }

    let has_lower = s.bytes().any(|b| b.is_ascii_lowercase());
    let has_upper = s.bytes().any(|b| b.is_ascii_uppercase());
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    let has_symbol = s
        .bytes()
        .any(|b| b.is_ascii_punctuation() && !matches!(b, b'_' | b'-' | b'.'));

    let classes = [has_lower, has_upper, has_digit, has_symbol]
        .into_iter()
        .filter(|&x| x)
        .count();

    if classes < 3 || (!sensitive_source && !has_symbol) {
        return None;
    }

    let entropy = shannon_entropy(s);
    if entropy < if sensitive_source { 3.35 } else { 3.55 } {
        return None;
    }

    Some(SecretMatch {
        kind: SecretKind::Password,
        masked_title: format!("Password · {} ({} chars)", "•".repeat(8), s.len()),
        masked_preview: "•".repeat(s.len().min(24)),
        reason: "High-entropy password detected",
    })
}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(parts.iter())
            .all(|(&len, p)| p.len() == len && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn shannon_entropy(s: &str) -> f64 {
    let mut counts = [0u32; 256];
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return 0.0;
    }
    for &b in bytes {
        counts[b as usize] += 1;
    }
    let len = bytes.len() as f64;
    let mut ent = 0.0;
    for &c in &counts {
        if c > 0 {
            let p = c as f64 / len;
            ent -= p * p.log2();
        }
    }
    ent
}

fn mask_edge(s: &str, head: usize, tail: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= head + tail + 2 {
        return "••••••••".into();
    }
    let h: String = chars[..head].iter().collect();
    let t: String = chars[chars.len() - tail..].iter().collect();
    format!("{h}••••••{t}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_otps_8digit_and_multiline_github_sudo_email() {
        assert_eq!(detect_secret("482910").unwrap().kind, SecretKind::Otp);
        assert_eq!(detect_secret("40363370").unwrap().kind, SecretKind::Otp);
        assert_eq!(detect_secret("482 910").unwrap().kind, SecretKind::Otp);
        assert_eq!(detect_secret("482-910").unwrap().kind, SecretKind::Otp);
        assert_eq!(
            detect_secret("Your Apple verification code is 739104.").unwrap().kind,
            SecretKind::Otp
        );
        assert_eq!(detect_secret("ABCD-EF12-90GH").unwrap().kind, SecretKind::Otp);

        let github_email = concat!(
            "Here is your GitHub sudo authentication code:\n",
            "40363370\n\n",
            "This code is valid for 15 minutes and can only be used once.\n\n",
            "Please don't share this code with anyone: we'll never ask for it on the phone or via email.\n\n",
            "Thanks,\n",
            "The GitHub Team",
        );
        let m = detect_secret(github_email).expect("should mask GitHub sudo email");
        assert_eq!(m.kind, SecretKind::Otp);
        assert!(m.masked_title.ends_with("70"));
    }

    #[test]
    fn detects_context_aware_email_browser_tab_codes() {
        let gmail_tab = CaptureContext {
            app_name: "Zen".into(),
            bundle_id: Some("app.zen-browser.zen".into()),
            window_title: Some("Inbox (3) - user@gmail.com - Gmail — Zen Browser".into()),
        };
        assert!(gmail_tab.is_sensitive_source());
        assert_eq!(gmail_tab.context_hint(), Some("Gmail"));
        // 5-digit OTP copied from Gmail tab gets masked!
        assert_eq!(
            detect_secret_with_context("73912", &gmail_tab).unwrap().kind,
            SecretKind::Otp
        );
        // Years like 2026 are still NOT falsely flagged even from Gmail
        assert!(detect_secret_with_context("2026", &gmail_tab).is_none());
    }

    #[test]
    fn detects_api_keys_jwts_env_and_private_keys() {
        assert_eq!(
            detect_secret("sk-proj-abc1234567890XYZ9876543210").unwrap().kind,
            SecretKind::ApiKey
        );
        assert_eq!(
            detect_secret("ghp_1234567890abcdefghijklmnopqrstuv").unwrap().kind,
            SecretKind::ApiKey
        );
        assert_eq!(
            detect_secret("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U")
                .unwrap()
                .kind,
            SecretKind::Token
        );
        assert_eq!(
            detect_secret("STRIPE_SECRET_KEY=sk_live_51N9x8y7z6w5v4u3t2s1r").unwrap().kind,
            SecretKind::ApiKey
        );
        assert_eq!(
            detect_secret("DATABASE_URL=postgres://admin:s3cr3tPass@db.prod.internal:5432/app")
                .unwrap()
                .kind,
            SecretKind::EnvSecret
        );
        assert_eq!(
            detect_secret("postgres://admin:s3cr3tPass@db.prod.internal:5432/app")
                .unwrap()
                .kind,
            SecretKind::CredentialUrl
        );
        assert_eq!(
            detect_secret("-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk=\n-----END OPENSSH PRIVATE KEY-----")
                .unwrap()
                .kind,
            SecretKind::PrivateKey
        );
    }

    #[test]
    fn detects_strong_passwords_and_luhn_cards() {
        assert_eq!(detect_secret("Tr0ub4dor&3!xQ9#").unwrap().kind, SecretKind::Password);
        assert_eq!(detect_secret("4532 0151 1283 0366").unwrap().kind, SecretKind::PaymentCard);
    }

    #[test]
    fn does_not_flag_normal_code_urls_uuids_or_colors() {
        assert!(detect_secret("#7857FF").is_none());
        assert!(detect_secret("https://github.com/anomalyco/rune").is_none());
        assert!(detect_secret("hello@clippy.app").is_none());
        assert!(detect_secret("550e8400-e29b-41d4-a716-446655440000").is_none());
        assert!(detect_secret("func PackExportDir(exportDir string) (int, error) { return 0, nil }").is_none());
        assert!(detect_secret("2026").is_none());
    }
}
