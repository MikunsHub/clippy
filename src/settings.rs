//! Persistent user preferences (`settings.json`) and native macOS Launch at Login management.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::store::DEFAULT_MAX_UNPINNED_ITEMS;

/// LaunchAgent label and filename in `~/Library/LaunchAgents/`.
pub const LAUNCH_AGENT_LABEL: &str = "app.clippy.launcher";

/// Where Clippy positions its Liquid Glass panel when summoned via `⇧⌘V` or the menu bar icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementMode {
    /// Center near the top of the display holding the active focused window (fallback: cursor display).
    #[default]
    ActiveDisplay,
    /// Center near the top of the display currently under the mouse cursor.
    CursorDisplay,
    /// Open right next to the mouse cursor, clamped cleanly inside the active display.
    AtCursor,
    /// Always open on the primary display.
    PrimaryDisplay,
}

impl PlacementMode {
    pub const ALL: [PlacementMode; 4] = [
        PlacementMode::ActiveDisplay,
        PlacementMode::CursorDisplay,
        PlacementMode::AtCursor,
        PlacementMode::PrimaryDisplay,
    ];

    pub fn short_label(self) -> &'static str {
        match self {
            PlacementMode::ActiveDisplay => "Active Screen",
            PlacementMode::CursorDisplay => "Mouse Screen",
            PlacementMode::AtCursor => "At Cursor",
            PlacementMode::PrimaryDisplay => "Primary",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            PlacementMode::ActiveDisplay => "Opens on the display of your currently focused app",
            PlacementMode::CursorDisplay => "Opens centered on whichever display your cursor is on",
            PlacementMode::AtCursor => "Appears right beside your mouse pointer, clamped to screen",
            PlacementMode::PrimaryDisplay => "Always opens on your main macOS display",
        }
    }
}

/// Which tab is open inside the in-app `⌘,` Settings view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SettingsSection {
    #[default]
    General,
    Privacy,
    Storage,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 3] = [
        SettingsSection::General,
        SettingsSection::Privacy,
        SettingsSection::Storage,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SettingsSection::General => "General",
            SettingsSection::Privacy => "Privacy & Secrets",
            SettingsSection::Storage => "History & Storage",
        }
    }
}

/// Persistent Clippy preferences stored at `~/Library/Application Support/Clippy/settings.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub placement: PlacementMode,
    pub launch_at_login: bool,
    pub paste_directly: bool,
    pub secret_protection: bool,
    /// Fetch page titles and images for selected links (contacts the linked site).
    pub link_previews: bool,
    /// Auto-clear timeout in minutes for one-time codes (OTPs).
    pub otp_ttl_mins: u64,
    /// Auto-clear timeout in minutes for API keys, private keys, tokens, passwords.
    pub secret_ttl_mins: u64,
    /// Maximum unpinned items retained in SQLite (`0` = unlimited).
    pub max_unpinned_items: usize,
    /// Additional user-configured excluded apps / bundle IDs.
    pub excluded_apps: Vec<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            placement: PlacementMode::ActiveDisplay,
            launch_at_login: false,
            paste_directly: true,
            secret_protection: true,
            link_previews: true,
            otp_ttl_mins: (crate::secrets::SecretKind::Otp.ttl().as_secs() / 60).max(1),
            secret_ttl_mins: (crate::secrets::SecretKind::ApiKey.ttl().as_secs() / 60).max(1),
            max_unpinned_items: DEFAULT_MAX_UNPINNED_ITEMS,
            excluded_apps: Vec::new(),
        }
    }
}

impl AppSettings {
    pub fn default_path() -> PathBuf {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("Library")
            .join("Application Support")
            .join("Clippy")
            .join("settings.json")
    }

    /// Loads preferences from disk, syncing `launch_at_login` with the actual LaunchAgent state.
    pub fn load_default() -> Self {
        let mut s = Self::load_from(&Self::default_path());
        s.launch_at_login = is_launch_at_login_enabled();
        s
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice::<Self>(&bytes).unwrap_or_default()
    }

    /// Atomically writes `settings.json` via a temp file + rename.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create settings dir: {e}"))?;
        }
        let json = serde_json::to_vec_pretty(self).map_err(|e| format!("serialize settings: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json).map_err(|e| format!("write settings tmp: {e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("commit settings: {e}"))?;
        Ok(())
    }

    pub fn otp_ttl_secs(&self) -> u64 {
        self.otp_ttl_mins.max(1).saturating_mul(60)
    }

    pub fn secret_ttl_secs(&self) -> u64 {
        self.secret_ttl_mins.max(1).saturating_mul(60)
    }

    /// Checks whether a frontmost app name or bundle ID matches a custom user exclusion rule.
    pub fn is_custom_excluded(&self, app_name: &str, bundle_id: Option<&str>) -> bool {
        let app_low = app_name.to_ascii_lowercase();
        let bid_low = bundle_id.map(|b| b.to_ascii_lowercase());
        self.excluded_apps.iter().any(|rule| {
            let r = rule.trim().to_ascii_lowercase();
            if r.is_empty() {
                return false;
            }
            app_low == r
                || app_low.contains(&r)
                || bid_low.as_ref().is_some_and(|b| b == &r || b.starts_with(&r))
        })
    }
}

/// Thread-safe handle to live `AppSettings` shared between UI, watcher thread, and tray menu.
#[derive(Clone)]
pub struct SharedSettings {
    path: Option<PathBuf>,
    inner: Arc<RwLock<AppSettings>>,
}

impl std::fmt::Debug for SharedSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedSettings")
            .field("path", &self.path)
            .finish()
    }
}

impl SharedSettings {
    pub fn load_default() -> Self {
        let path = AppSettings::default_path();
        let settings = AppSettings::load_default();
        Self { path: Some(path), inner: Arc::new(RwLock::new(settings)) }
    }

    pub fn in_memory(settings: AppSettings) -> Self {
        Self { path: None, inner: Arc::new(RwLock::new(settings)) }
    }

    pub fn snapshot(&self) -> AppSettings {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Mutates settings in memory and persists them to `settings.json` (when backed by disk).
    pub fn update(&self, f: impl FnOnce(&mut AppSettings)) -> AppSettings {
        let updated = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            f(&mut guard);
            guard.clone()
        };
        if let Some(path) = &self.path {
            let _ = updated.save_to(path);
        }
        updated
    }
}

/// Default macOS LaunchAgent plist path: `~/Library/LaunchAgents/app.clippy.launcher.plist`.
pub fn launch_agent_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}

/// Resolves the preferred Clippy executable path for Launch at Login (`/Applications/Clippy.app` first).
pub fn preferred_launch_executable() -> PathBuf {
    let app_bin = PathBuf::from("/Applications/Clippy.app/Contents/MacOS/Clippy");
    if app_bin.exists() {
        return app_bin;
    }
    std::env::current_exe().unwrap_or(app_bin)
}

pub fn is_launch_at_login_enabled() -> bool {
    launch_agent_path().exists()
}

/// Enables or disables Launch at Login by managing `~/Library/LaunchAgents/app.clippy.launcher.plist`.
pub fn set_launch_at_login(enabled: bool) -> Result<(), String> {
    set_launch_at_login_at(&launch_agent_path(), &preferred_launch_executable(), enabled)
}

pub fn set_launch_at_login_at(plist_path: &Path, exe_path: &Path, enabled: bool) -> Result<(), String> {
    if enabled {
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create LaunchAgents dir: {e}"))?;
        }
        let xml = build_launch_agent_plist(exe_path);
        fs::write(plist_path, xml).map_err(|e| format!("write LaunchAgent plist: {e}"))?;
    } else if plist_path.exists() {
        fs::remove_file(plist_path).map_err(|e| format!("remove LaunchAgent plist: {e}"))?;
    }
    Ok(())
}

pub fn build_launch_agent_plist(exe_path: &Path) -> String {
    let escaped = xml_escape(&exe_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{escaped}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Formats history capacity for display in Settings (`5,000`, `50,000`, `Unlimited`).
pub fn format_capacity(max_items: usize) -> &'static str {
    match max_items {
        0 => "Unlimited",
        5_000 => "5,000",
        25_000 => "25,000",
        50_000 => "50,000",
        _ => "Custom",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("clippy-settings-test-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = fs::remove_dir_all(&dir);

        let mut s = AppSettings::default();
        assert_eq!(s.placement, PlacementMode::ActiveDisplay);
        assert_eq!(s.otp_ttl_mins, 10);
        assert_eq!(s.secret_ttl_mins, 30);
        assert!(s.paste_directly);
        assert!(s.secret_protection);

        s.placement = PlacementMode::AtCursor;
        s.otp_ttl_mins = 15;
        s.secret_ttl_mins = 60;
        s.max_unpinned_items = 25_000;
        s.link_previews = false;
        s.excluded_apps = vec!["KeePassXC".into()];
        s.save_to(&path).expect("save settings");

        let loaded = AppSettings::load_from(&path);
        assert_eq!(loaded, s);
        assert!(loaded.is_custom_excluded("KeePassXC", None));
        assert!(!loaded.is_custom_excluded("Safari", Some("com.apple.Safari")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_agent_plist_enable_and_disable() {
        let dir = std::env::temp_dir().join(format!("clippy-launch-test-{}", std::process::id()));
        let plist = dir.join("app.clippy.launcher.plist");
        let _ = fs::remove_dir_all(&dir);

        let exe = PathBuf::from("/Applications/Clippy & Co.app/Contents/MacOS/Clippy");
        set_launch_at_login_at(&plist, &exe, true).expect("enable launch agent");
        assert!(plist.exists());
        let body = fs::read_to_string(&plist).expect("read plist");
        assert!(body.contains(LAUNCH_AGENT_LABEL));
        assert!(body.contains("/Applications/Clippy &amp; Co.app/Contents/MacOS/Clippy"));
        assert!(body.contains("<key>RunAtLoad</key>"));

        set_launch_at_login_at(&plist, &exe, false).expect("disable launch agent");
        assert!(!plist.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
