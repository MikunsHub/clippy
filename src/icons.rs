//! Crisp vector SVG icons for Clippy, rendered natively on Metal via `rune::icon`.
//!
//! All glyphs follow a consistent 24×24 Lucide-style stroke grid (`stroke-width="1.85"`,
//! round caps & joins) so every control looks optically balanced on Retina displays.

use rune::{Icon, TrayIcon};

/// Clean magnifying glass for the search field.
pub static SEARCH: Icon = Icon {
    name: "clippy-search",
    view: 24.0,
    body: r#"<circle cx="11" cy="11" r="7.5" stroke="currentColor" stroke-width="1.9" fill="none"/><path d="M20.5 20.5L16.4 16.4" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" fill="none"/>"#,
};

/// Proper angled thumbtack pin (outlined) — unpinned / pin action.
pub static PIN: Icon = Icon {
    name: "clippy-pin",
    view: 24.0,
    body: r#"<path d="M12 17v5" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Solid thumbtack pin — active pinned state / pinned filter active.
pub static PIN_FILLED: Icon = Icon {
    name: "clippy-pin-filled",
    view: 24.0,
    body: r#"<path d="M12 16.5v5.5" stroke="currentColor" stroke-width="2.0" stroke-linecap="round" fill="none"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z" fill="currentColor" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round"/>"#,
};

/// Code angle brackets `</>` for code snippets.
pub static CODE: Icon = Icon {
    name: "clippy-code",
    view: 24.0,
    body: r#"<path d="M8.5 7.5L4 12l4.5 4.5M15.5 7.5L20 12l-4.5 4.5M13.5 5.5l-3 13" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Diagonal chain link for URLs.
pub static LINK: Icon = Icon {
    name: "clippy-link",
    view: 24.0,
    body: r#"<path d="M10 13a5 5 0 0 0 7.54.54l2.46-2.46a5 5 0 0 0-7.07-7.07l-1.4 1.4" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M14 11a5 5 0 0 0-7.54-.54l-2.46 2.46a5 5 0 0 0 7.07 7.07l1.4-1.4" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Image frame with sun and mountain.
pub static IMAGE: Icon = Icon {
    name: "clippy-image",
    view: 24.0,
    body: r#"<rect x="3" y="4" width="18" height="16" rx="3" stroke="currentColor" stroke-width="1.85" fill="none"/><circle cx="8.5" cy="9.5" r="1.5" fill="currentColor"/><path d="M21 15.5l-4.6-4.6a1.5 1.5 0 0 0-2.12 0L6 19.2" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Folded-corner document sheet for files.
pub static FILE: Icon = Icon {
    name: "clippy-file",
    view: 24.0,
    body: r#"<path d="M14.5 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V7.5L14.5 3z" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M14 3v5h5" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Clean aligned text lines for plain text clips.
pub static TEXT_ALIGN: Icon = Icon {
    name: "clippy-text",
    view: 24.0,
    body: r#"<path d="M4 7h16M4 12h13M4 17h9" stroke="currentColor" stroke-width="1.95" stroke-linecap="round" fill="none"/>"#,
};

/// Horizontal three dots for the contextual More menu.
pub static MORE: Icon = Icon {
    name: "clippy-more",
    view: 24.0,
    body: r#"<circle cx="5.5" cy="12" r="1.6" fill="currentColor"/><circle cx="12" cy="12" r="1.6" fill="currentColor"/><circle cx="18.5" cy="12" r="1.6" fill="currentColor"/>"#,
};

/// Return arrow (`↵`) for the primary Paste CTA.
pub static RETURN_ARROW: Icon = Icon {
    name: "clippy-return",
    view: 24.0,
    body: r#"<path d="M9 10L4 15l5 5" stroke="currentColor" stroke-width="2.0" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M20 4v7a4 4 0 0 1-4 4H4" stroke="currentColor" stroke-width="2.0" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Minimalist trash bin for delete action.
pub static TRASH: Icon = Icon {
    name: "clippy-trash",
    view: 24.0,
    body: r#"<path d="M3 6h18M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// External open icon for URLs / files.
pub static EXTERNAL: Icon = Icon {
    name: "clippy-external",
    view: 24.0,
    body: r#"<path d="M15 3h6v6M10 14L21 3M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Paperclip glyph for empty states and brand accent.
pub static PAPERCLIP: Icon = Icon {
    name: "clippy-paperclip",
    view: 24.0,
    body: r#"<path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Shield icon for protected secrets and OTPs.
pub static SHIELD: Icon = Icon {
    name: "clippy-shield",
    view: 24.0,
    body: r#"<path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M9 12l2 2 4-4" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Padlock icon for masked secret payloads.
pub static LOCK: Icon = Icon {
    name: "clippy-lock",
    view: 24.0,
    body: r#"<rect x="4" y="11" width="16" height="10" rx="2.5" stroke="currentColor" stroke-width="1.85" fill="none"/><path d="M8 11V7a4 4 0 0 1 8 0v4" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" fill="none"/>"#,
};

/// Open eye icon for revealing a masked secret.
pub static EYE: Icon = Icon {
    name: "clippy-eye",
    view: 24.0,
    body: r#"<path d="M2.5 12s3.5-6.5 9.5-6.5S21.5 12 21.5 12s-3.5 6.5-9.5 6.5S2.5 12 2.5 12z" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/><circle cx="12" cy="12" r="3" stroke="currentColor" stroke-width="1.85" fill="none"/>"#,
};

/// Slashed eye icon for hiding a revealed secret.
pub static EYE_OFF: Icon = Icon {
    name: "clippy-eye-off",
    view: 24.0,
    body: r#"<path d="M10.58 10.58a2 2 0 0 0 2.84 2.84" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" fill="none"/><path d="M9.88 5.09A9.77 9.77 0 0 1 12 4.85c6 0 9.5 7.15 9.5 7.15a16.8 16.8 0 0 1-3.16 4.19M6.61 6.61A16.8 16.8 0 0 0 2.5 12s3.5 7.15 9.5 7.15a9.7 9.7 0 0 0 4.39-1.05" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M3 3l18 18" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" fill="none"/>"#,
};

/// Sliders icon for in-app Settings (`⌘,`).
pub static SETTINGS: Icon = Icon {
    name: "clippy-settings",
    view: 24.0,
    body: r#"<path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M2 14h4M10 8h4M18 16h4" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Back chevron for returning from Settings to the clipboard feed.
pub static CHEVRON_LEFT: Icon = Icon {
    name: "clippy-chevron-left",
    view: 24.0,
    body: r#"<path d="M15 18l-6-6 6-6" stroke="currentColor" stroke-width="2.0" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Display monitor icon for Active Display placement settings.
pub static MONITOR: Icon = Icon {
    name: "clippy-monitor",
    view: 24.0,
    body: r#"<rect x="2.5" y="3.5" width="19" height="13" rx="2.5" stroke="currentColor" stroke-width="1.85" fill="none"/><path d="M8 20.5h8M12 16.5v4" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" fill="none"/>"#,
};

/// Database / storage stack icon for History & Storage settings.
pub static DATABASE: Icon = Icon {
    name: "clippy-database",
    view: 24.0,
    body: r#"<ellipse cx="12" cy="5.5" rx="8" ry="3" stroke="currentColor" stroke-width="1.85" fill="none"/><path d="M4 5.5v13c0 1.66 3.58 3 8 3s8-1.34 8-3v-13M4 12c0 1.66 3.58 3 8 3s8-1.34 8-3" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" fill="none"/>"#,
};

/// Text scan frame icon for Apple Vision OCR on screenshots.
pub static SCAN_TEXT: Icon = Icon {
    name: "clippy-scan-text",
    view: 24.0,
    body: r#"<path d="M3 7V5a2 2 0 0 1 2-2h2M17 3h2a2 2 0 0 1 2 2v2M21 17v2a2 2 0 0 1-2 2h-2M7 21H5a2 2 0 0 1-2-2v-2M7 9h10M7 13h7M7 17h4" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Renders a crisp 44×44 (2× Retina for 22pt menu bar) monochrome paperclip template `TrayIcon`.
/// When `paused` is true, adds a clean diagonal slash across the glyph.
pub fn paperclip_tray_icon(paused: bool) -> TrayIcon {
    const SIZE: u32 = 44;
    let mut pixels = vec![0u8; (SIZE * SIZE * 4) as usize];

    let dist_seg = |px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32| -> f32 {
        let vx = bx - ax;
        let vy = by - ay;
        let wx = px - ax;
        let wy = py - ay;
        let len2 = vx * vx + vy * vy;
        let t = if len2 > 0.0 { ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0) } else { 0.0 };
        let dx = px - (ax + t * vx);
        let dy = py - (ay + t * vy);
        (dx * dx + dy * dy).sqrt()
    };

    // Tilted paperclip geometry in 44×44 coordinates (centered at 22, 22).
    // Two concentric rounded capsules rotated -45° so it reads unmistakably as a paperclip.
    let cos45 = std::f32::consts::FRAC_1_SQRT_2;
    let sin45 = std::f32::consts::FRAC_1_SQRT_2;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;

            // Transform into paperclip local axes (u along length, v across width)
            let dx = fx - 22.0;
            let dy = fy - 22.0;
            let u = dx * cos45 - dy * sin45;
            let v = dx * sin45 + dy * cos45;

            let mut d = f32::INFINITY;

            // Outer long sides
            d = d.min(dist_seg(u, v, -9.0, -5.8, 9.0, -5.8));
            d = d.min(dist_seg(u, v, -9.0, 5.8, 6.5, 5.8));
            // Inner return wire
            d = d.min(dist_seg(u, v, -6.5, 1.8, 6.5, 1.8));
            d = d.min(dist_seg(u, v, -6.5, -1.8, 4.0, -1.8));

            // Left outer semicircle (center u=-9, v=0, r=5.8, u <= -9)
            if u <= -9.0 {
                d = d.min(((u + 9.0).hypot(v) - 5.8).abs());
            }
            // Right upper bend (center u=9, v=-2.0, r=3.8, u >= 9)
            if u >= 9.0 {
                d = d.min(((u - 9.0).hypot(v + 2.0) - 3.8).abs());
            }
            // Right inner bend connecting v=1.8 to v=5.8 (center u=6.5, v=3.8, r=2.0, u >= 6.5)
            if u >= 6.5 {
                d = d.min(((u - 6.5).hypot(v - 3.8) - 2.0).abs());
            }
            // Left inner bend connecting v=-1.8 to v=1.8 (center u=-6.5, v=0.0, r=1.8, u <= -6.5)
            if u <= -6.5 {
                d = d.min(((u + 6.5).hypot(v) - 1.8).abs());
            }

            if paused {
                d = d.min(dist_seg(fx, fy, 9.0, 9.0, 35.0, 35.0));
            }

            let stroke = 1.65;
            let alpha = ((stroke + 0.65 - d) / 1.1).clamp(0.0, 1.0);
            let a = (alpha * if paused { 160.0 } else { 255.0 }).round() as u8;
            let idx = ((y * SIZE + x) * 4) as usize;
            pixels[idx..idx + 4].copy_from_slice(&[255, 255, 255, a]);
        }
    }

    TrayIcon::rgba(SIZE, SIZE, pixels).template(true)
}
