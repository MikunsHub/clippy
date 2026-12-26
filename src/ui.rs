//! Balanced Fusion Liquid Glass UI for Clippy on Rune.
//!
//! Combines macOS Liquid Glass (`SystemMaterial::Glass`) + GPU `BackdropBlur` + specular
//! `border_linear_gradient` rims + Oklab-sprung `radial_gradient` ambient stage lighting,
//! backed by SQLite FTS5 indexed paging and lazy payload loading for 50,000+ clips.

use std::collections::HashMap;
use std::f32::consts::PI;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use rune::tok::Family;
use rune::{
    AppHandle, BackdropBlur, Color, Cx, El, Image, ImageCache, Key, KeyEvent, ScrollSpec, Shadow,
    SurfaceFit, SystemMaterial, TextEdit, TextStyle, Tx, Waker, col, el, icon, rich, row, spacer,
    text, text_input,
};

use crate::icons;
use crate::link_preview::{LinkPreview, LinkPreviewQueue, is_previewable};
use crate::macos::{self, PasteOutcome};
use crate::model::{
    ClipItem, ClipKind, FilterTab, color_to_oklch, color_to_rgb_string, color_to_swiftui,
    contrast_ratio_for_swatch, format_countdown, is_light_color, now_unix, strip_tracking_params,
    to_title_case, truncate_chars,
};
use crate::settings::{
    AppSettings, PlacementMode, SettingsSection, SharedSettings, format_capacity,
    set_launch_at_login,
};
use crate::store::{FEED_PAGE_SIZE, HistoryStore};
use crate::syntax::highlight_code;

/// Window size with outer shadow gutter around the 676×420 glass capsule.
pub const WINDOW_SIZE: (f32, f32) = (724.0, 468.0);
const PANEL_W: f32 = 676.0;
const PANEL_H: f32 = 420.0;
const COMPACT_W: f32 = 368.0;
const COMPACT_H: f32 = 384.0;
const MARGIN: f32 = 24.0;
const PANEL_RADIUS: f32 = 22.0;

/// Cap decoded GPU image textures kept resident in RAM/VRAM.
const MAX_CACHED_IMAGES: usize = 40;
/// Bit flag distinguishing RAM-only secret IDs from SQLite row IDs.
const SECRET_ID_BIT: u64 = 1 << 62;

/// An ephemeral secret held strictly in RAM (never written to SQLite/FTS5).
#[derive(Clone, Debug)]
pub struct EphemeralSecret {
    pub item: ClipItem,
    pub raw_secret: String,
    pub expires_at: u64,
    pub pasteboard_rev: isize,
}

pub struct ClippyState {
    /// Active RAM-only protected secrets (OTPs, API keys, passwords, etc.).
    pub ephemeral_secrets: Vec<EphemeralSecret>,
    pub next_secret_seq: u64,
    /// Only reveals the raw secret while explicitly toggled; cleared on close or selection change.
    pub revealed_secret_id: Option<u64>,

    /// Current indexed page from SQLite (`<= page_limit` lightweight headers).
    pub visible_items: Vec<ClipItem>,
    pub matching_total: usize,
    pub all_total: usize,
    pub page_limit: usize,

    /// Lazily loaded full text for the single selected clip (`(clip_id, full_text)`).
    pub selected_payload: Option<(u64, String)>,

    pub query: TextEdit,
    pub tab: FilterTab,
    pub pinned_only: bool,
    pub selected_id: Option<u64>,
    pub compact: bool,
    pub more_open: bool,
    pub show_image_ocr: bool,
    pub settings_open: bool,
    pub settings_section: SettingsSection,
    pub settings: SharedSettings,
    pub settings_cache: AppSettings,
    pub excluded_input: TextEdit,
    pub target_app: String,
    pub status_message: Option<String>,
    pub paused: Arc<AtomicBool>,
    pub last_written_rev: Arc<AtomicIsize>,
    pub store: HistoryStore,
    pub me: Option<AppHandle<ClippyState>>,
    pub image_cache: Option<ImageCache>,
    pub loaded_images: HashMap<PathBuf, Image>,
    pub link_previews: HashMap<u64, LinkPreview>,
    /// Absent in headless snapshots, which never touch the network.
    pub link_queue: Option<LinkPreviewQueue>,
    pub force_dark: Option<bool>,
    pub headless_scene: bool,
}

impl ClippyState {
    pub fn new(
        store: HistoryStore,
        settings: SharedSettings,
        paused: Arc<AtomicBool>,
        last_written_rev: Arc<AtomicIsize>,
        me: Option<AppHandle<ClippyState>>,
    ) -> Self {
        let mut query = TextEdit::new("");
        query.focused = true;
        let settings_cache = settings.snapshot();
        let mut state = Self {
            ephemeral_secrets: Vec::new(),
            next_secret_seq: 1,
            revealed_secret_id: None,
            visible_items: Vec::new(),
            matching_total: 0,
            all_total: 0,
            page_limit: FEED_PAGE_SIZE,
            selected_payload: None,
            query,
            tab: FilterTab::All,
            pinned_only: false,
            selected_id: None,
            compact: false,
            more_open: false,
            show_image_ocr: false,
            settings_open: false,
            settings_section: SettingsSection::General,
            settings,
            settings_cache,
            excluded_input: TextEdit::new(""),
            target_app: "App".into(),
            status_message: None,
            paused,
            last_written_rev,
            store,
            me,
            image_cache: None,
            loaded_images: HashMap::new(),
            link_previews: HashMap::new(),
            link_queue: None,
            force_dark: None,
            headless_scene: false,
        };
        state.refresh_from_store();
        state
    }

    pub fn open_settings(&mut self) {
        self.settings_cache = self.settings.snapshot();
        self.settings_open = true;
        self.more_open = false;
        self.query.focused = false;
    }

    pub fn close_settings(&mut self) {
        self.settings_open = false;
        self.excluded_input.focused = false;
        self.query.focused = true;
    }

    pub fn update_settings(&mut self, f: impl FnOnce(&mut AppSettings)) {
        self.settings_cache = self.settings.update(f);
        self.store.set_max_unpinned(self.settings_cache.max_unpinned_items);
    }

    pub fn toggle_launch_at_login(&mut self) {
        let desired = !self.settings_cache.launch_at_login;
        match set_launch_at_login(desired) {
            Ok(()) => {
                self.update_settings(|cfg| cfg.launch_at_login = desired);
                self.status_message = Some(
                    if desired {
                        "Launch at Login enabled"
                    } else {
                        "Launch at Login disabled"
                    }
                    .into(),
                );
            }
            Err(err) => {
                self.status_message = Some(format!("Login item error: {err}"));
            }
        }
    }

    pub fn add_excluded_app(&mut self) {
        let raw = self.excluded_input.text.trim().to_owned();
        if raw.is_empty() {
            return;
        }
        self.excluded_input.clear();
        self.update_settings(|cfg| {
            if !cfg.excluded_apps.iter().any(|x| x.eq_ignore_ascii_case(&raw)) {
                cfg.excluded_apps.push(raw.clone());
            }
        });
        self.status_message = Some(format!("Excluded {raw} from capture"));
    }

    pub fn remove_excluded_app(&mut self, name: &str) {
        let target = name.to_owned();
        self.update_settings(|cfg| {
            cfg.excluded_apps.retain(|x| !x.eq_ignore_ascii_case(&target));
        });
        self.status_message = Some(format!("Removed {target} from exclusions"));
    }

    pub fn refresh_from_store(&mut self) {
        let page = self.store.query(self.tab, self.pinned_only, &self.query.text, self.page_limit);
        self.visible_items = page.items;
        self.link_previews = page.link_previews;
        self.matching_total = page.matching_total;
        self.all_total = page.all_total;
        self.ensure_valid_selection();
    }

    /// Called by the background Apple Vision OCR worker when a screenshot finishes indexing.
    pub fn on_image_ocr_updated(&mut self, clip_id: u64) {
        if self.selected_payload.as_ref().is_some_and(|(pid, _)| *pid == clip_id) {
            self.selected_payload = None;
        }
        self.refresh_from_store();
    }

    /// Returns extracted Apple Vision OCR text for an image clip, if any was recognized.
    pub fn image_ocr_text<'a>(&'a self, item: &'a ClipItem) -> Option<&'a str> {
        if !matches!(item.kind, ClipKind::Image { .. }) {
            return None;
        }
        if let Some((pid, txt)) = &self.selected_payload
            && *pid == item.id
        {
            let t = txt.trim();
            return (!t.is_empty()).then_some(t);
        }
        item.full_text.as_deref().map(str::trim).filter(|t| !t.is_empty())
    }

    pub fn init_image_cache(&mut self, waker: Waker) {
        if self.image_cache.is_none() {
            self.image_cache = Some(ImageCache::new(waker));
        }
        self.sync_image_cache();
    }

    pub fn sync_image_cache(&mut self) {
        let Some(cache) = &self.image_cache else { return };
        // The selected clip comes first so its image is always within the cap.
        let mut wanted: Vec<PathBuf> = Vec::new();
        for item in self.selected_item().into_iter().chain(&self.visible_items) {
            if wanted.len() == MAX_CACHED_IMAGES {
                break;
            }
            if let Some(path) = self.image_path(item)
                && !wanted.contains(path)
                && (self.loaded_images.contains_key(path) || path.is_file())
            {
                wanted.push(path.clone());
            }
        }
        self.loaded_images.retain(|path, _| wanted.contains(path));
        for path in wanted {
            self.loaded_images.entry(path).or_insert_with_key(|path| cache.file(path, 360.0, 2.0));
        }
    }

    /// Inserts an ephemeral secret into RAM only (never touches SQLite or disk).
    pub fn add_ephemeral_secret(&mut self, mut item: ClipItem, raw_secret: String, pasteboard_rev: isize) -> u64 {
        let expires_at = match &item.kind {
            ClipKind::Secret { expires_at, .. } => *expires_at,
            _ => now_unix().saturating_add(60),
        };
        if let Some(pos) = self
            .ephemeral_secrets
            .iter()
            .position(|s| s.item.content_hash == item.content_hash)
        {
            let existing = self.ephemeral_secrets.remove(pos);
            item.id = existing.item.id;
            item.repeat_count = existing.item.repeat_count.saturating_add(1);
        } else {
            item.id = SECRET_ID_BIT | self.next_secret_seq;
            self.next_secret_seq += 1;
        }
        let id = item.id;
        self.ephemeral_secrets.insert(
            0,
            EphemeralSecret { item, raw_secret, expires_at, pasteboard_rev },
        );
        self.ephemeral_secrets.truncate(12);
        self.selected_id = Some(id);
        self.revealed_secret_id = None;
        id
    }

    /// Removes expired secrets from RAM and clears the system pasteboard if it still holds one.
    pub fn prune_expired_secrets(&mut self) -> bool {
        let now = now_unix();
        let before = self.ephemeral_secrets.len();
        let mut expired_revs = Vec::new();
        self.ephemeral_secrets.retain(|s| {
            if now >= s.expires_at {
                expired_revs.push(s.pasteboard_rev);
                false
            } else {
                true
            }
        });
        for rev in expired_revs {
            let _ = macos::clear_pasteboard_if_rev(rev);
        }
        if self.ephemeral_secrets.len() != before {
            if let Some(rid) = self.revealed_secret_id
                && !self.ephemeral_secrets.iter().any(|s| s.item.id == rid)
            {
                self.revealed_secret_id = None;
            }
            self.ensure_valid_selection();
            true
        } else {
            false
        }
    }

    /// Immediately wipes all RAM-only secrets (and clears system clipboard if matching).
    pub fn clear_all_secrets(&mut self) {
        for s in self.ephemeral_secrets.drain(..) {
            let _ = macos::clear_pasteboard_if_rev(s.pasteboard_rev);
        }
        self.revealed_secret_id = None;
        self.ensure_valid_selection();
    }

    /// Returns active ephemeral secrets matching the current filter (never exposes raw secret to search).
    pub fn visible_secrets(&self) -> Vec<&ClipItem> {
        if self.pinned_only || !matches!(self.tab, FilterTab::All | FilterTab::Text) {
            return Vec::new();
        }
        let q = self.query.text.trim().to_lowercase();
        self.ephemeral_secrets
            .iter()
            .filter(|s| {
                if q.is_empty() {
                    true
                } else {
                    s.item.title.to_lowercase().contains(&q)
                        || s.item.source_app.to_lowercase().contains(&q)
                        || "secret otp protected".contains(&q)
                }
            })
            .map(|s| &s.item)
            .collect()
    }

    pub fn all_displayed_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.visible_secrets().into_iter().map(|i| i.id).collect();
        ids.extend(self.visible_items.iter().map(|i| i.id));
        ids
    }

    pub fn find_secret(&self, id: u64) -> Option<&EphemeralSecret> {
        self.ephemeral_secrets.iter().find(|s| s.item.id == id)
    }

    pub fn selected_item(&self) -> Option<&ClipItem> {
        if let Some(id) = self.selected_id {
            if let Some(sec) = self.ephemeral_secrets.iter().find(|s| s.item.id == id)
                && self.visible_secrets().iter().any(|v| v.id == id)
            {
                return Some(&sec.item);
            }
            if let Some(found) = self.visible_items.iter().find(|i| i.id == id) {
                return Some(found);
            }
        }
        self.visible_secrets()
            .into_iter()
            .next()
            .or_else(|| self.visible_items.first())
    }

    /// Returns the lazily loaded full text for the currently selected clip (falling back to snippet).
    pub fn selected_full_text<'a>(&'a self, item: &'a ClipItem) -> &'a str {
        if let Some((pid, txt)) = &self.selected_payload
            && *pid == item.id
        {
            return txt.as_str();
        }
        item.full_text.as_deref().unwrap_or(&item.title)
    }

    /// Loads everything the preview stage needs for the current selection.
    fn load_selected_payload(&mut self) {
        self.load_selected_text();
        self.sync_image_cache();
        if let Some(queue) = &self.link_queue
            && let Some(item) = self.selected_item()
            && let ClipKind::Link { url, .. } = &item.kind
            && self.wants_link_preview(item.id, url)
        {
            queue.request(item.id, url);
        }
    }

    fn wants_link_preview(&self, id: u64, url: &str) -> bool {
        self.settings_cache.link_previews && !self.link_previews.contains_key(&id) && is_previewable(url)
    }

    fn is_link_preview_loading(&self, id: u64, url: &str) -> bool {
        self.link_queue.as_ref().is_some_and(|queue| !queue.has_failed(id))
            && self.wants_link_preview(id, url)
    }

    /// Returns a clip's decoded thumbnail: the image itself, or a link's preview image.
    fn loaded_image(&self, item: &ClipItem) -> Option<&Image> {
        self.loaded_images.get(self.image_path(item)?).filter(|image| image.size().is_some())
    }

    fn image_path<'a>(&'a self, item: &'a ClipItem) -> Option<&'a PathBuf> {
        match &item.kind {
            ClipKind::Image { blob_path, .. } => Some(blob_path),
            ClipKind::Link { .. } => self.link_previews.get(&item.id)?.image_path.as_ref(),
            _ => None,
        }
    }

    fn load_selected_text(&mut self) {
        let Some(id) = self.selected_id else {
            self.selected_payload = None;
            return;
        };
        if id & SECRET_ID_BIT != 0 {
            self.selected_payload = None;
            return;
        }
        if self.selected_payload.as_ref().is_some_and(|(pid, _)| *pid == id) {
            return;
        }
        self.selected_payload = self.store.load_full_text(id).map(|t| (id, t));
    }

    pub fn ensure_valid_selection(&mut self) {
        let ids = self.all_displayed_ids();
        if let Some(cur) = self.selected_id
            && ids.contains(&cur)
        {
            self.load_selected_payload();
            return;
        }
        self.selected_id = ids.first().copied();
        self.revealed_secret_id = None;
        self.show_image_ocr = false;
        self.load_selected_payload();
    }

    pub fn move_selection(&mut self, delta: isize) {
        let mut ids = self.all_displayed_ids();
        if ids.is_empty() {
            self.selected_id = None;
            self.selected_payload = None;
            self.revealed_secret_id = None;
            return;
        }
        let cur_idx = self
            .selected_id
            .and_then(|id| ids.iter().position(|&x| x == id))
            .unwrap_or(0) as isize;
        let len = ids.len() as isize;
        if delta > 0 && cur_idx + 10 >= len && self.visible_items.len() < self.matching_total {
            self.page_limit += FEED_PAGE_SIZE;
            self.refresh_from_store();
            ids = self.all_displayed_ids();
        }
        let new_len = ids.len() as isize;
        let next = (cur_idx + delta).rem_euclid(new_len) as usize;
        self.selected_id = Some(ids[next]);
        self.more_open = false;
        self.revealed_secret_id = None;
        self.show_image_ocr = false;
        self.load_selected_payload();
    }

    pub fn toggle_pin_selected(&mut self) {
        self.ensure_valid_selection();
        let Some(id) = self.selected_id else { return };
        if id & SECRET_ID_BIT != 0 {
            self.status_message = Some("Secrets are memory-only and cannot be pinned".into());
            return;
        }
        if let Some(now_pinned) = self.store.toggle_pin(id) {
            self.status_message = Some(if now_pinned { "Pinned clip" } else { "Unpinned clip" }.into());
            self.refresh_from_store();
        }
    }

    pub fn delete_selected(&mut self) {
        self.ensure_valid_selection();
        let Some(id) = self.selected_id else { return };
        if id & SECRET_ID_BIT != 0 {
            if let Some(pos) = self.ephemeral_secrets.iter().position(|s| s.item.id == id) {
                let removed = self.ephemeral_secrets.remove(pos);
                let _ = macos::clear_pasteboard_if_rev(removed.pasteboard_rev);
            }
            self.revealed_secret_id = None;
            self.more_open = false;
            self.status_message = Some("Wiped protected secret".into());
            self.ensure_valid_selection();
            return;
        }
        self.store.delete(id);
        self.more_open = false;
        self.selected_payload = None;
        self.status_message = Some("Deleted clip".into());
        self.refresh_from_store();
    }

    pub fn paste_item(&mut self, mut item: ClipItem, plain_override: Option<String>, direct_paste: bool, tx: &mut Tx) {
        self.more_open = false;
        self.revealed_secret_id = None;
        let override_payload = if item.id & SECRET_ID_BIT != 0 {
            plain_override.or_else(|| self.find_secret(item.id).map(|s| s.raw_secret.clone()))
        } else {
            if plain_override.is_none()
                && !matches!(item.kind, ClipKind::Image { .. } | ClipKind::File { .. })
                && let Some(full) = self.store.load_full_text(item.id)
            {
                item.full_text = Some(full);
            }
            plain_override
        };

        let effective_direct = direct_paste && self.settings_cache.paste_directly;
        let (rev, outcome) = macos::perform_paste(&item, override_payload.as_deref(), effective_direct);
        self.last_written_rev.store(rev, Ordering::Release);
        if item.id & SECRET_ID_BIT != 0
            && let Some(sec) = self.ephemeral_secrets.iter_mut().find(|s| s.item.id == item.id)
        {
            sec.pasteboard_rev = rev;
        }
        match outcome {
            PasteOutcome::Pasted => {
                self.status_message = Some(format!("Pasted to {}", self.target_app));
                if !self.headless_scene {
                    tx.close_window();
                }
            }
            PasteOutcome::CopiedOnly => {
                self.status_message = Some("Copied to clipboard (⌘V to paste)".into());
                if direct_paste && !self.headless_scene {
                    tx.close_window();
                }
            }
        }
    }

    pub fn paste_selected(&mut self, plain_only: bool, tx: &mut Tx) {
        self.ensure_valid_selection();
        let Some(item) = self.selected_item().cloned() else { return };
        if item.id & SECRET_ID_BIT != 0 {
            self.paste_item(item, None, true, tx);
            return;
        }
        let plain = if plain_only {
            Some(
                self.store
                    .load_full_text(item.id)
                    .or_else(|| item.full_text.clone())
                    .unwrap_or_else(|| item.title.clone()),
            )
        } else {
            None
        };
        self.paste_item(item, plain, true, tx);
    }

    pub fn paste_slot(&mut self, one_based_slot: usize, tx: &mut Tx) {
        let ids = self.all_displayed_ids();
        let Some(&id) = ids.get(one_based_slot.saturating_sub(1)) else {
            return;
        };
        self.selected_id = Some(id);
        self.paste_selected(false, tx);
    }
}

struct Palette {
    dark: bool,
    glass_frost: Color,
    glass_sheen_top: Color,
    rim_top: Color,
    rim_mid: Color,
    rim_bot: Color,
    stage_bg: Color,
    well_bg: Color,
    well_rim_top: Color,
    well_rim_bot: Color,
    divider: Color,
    text_primary: Color,
    text_secondary: Color,
    text_tertiary: Color,
    row_selected: Color,
    row_sel_rim: Color,
    tile_bg: Color,
    tile_border: Color,
    tab_track: Color,
    tab_active: Color,
    tab_active_text: Color,
    soft_btn_bg: Color,
    soft_btn_rim: Color,
    accent: Color,
    accent_top: Color,
    accent_bot: Color,
    pin_gold: Color,
    danger: Color,
    popover_bg: Color,
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                // Rich translucent obsidian tint so real macOS Liquid Glass / backdrop blur shines through!
                glass_frost: rgb_a(0x10, 0x13, 0x1C, 0.56),
                glass_sheen_top: Color::WHITE.alpha(0.085),
                rim_top: Color::WHITE.alpha(0.38),
                rim_mid: Color::WHITE.alpha(0.13),
                rim_bot: Color::WHITE.alpha(0.05),
                stage_bg: Color::BLACK.alpha(0.20),
                well_bg: rgb_a(0x0B, 0x0E, 0x16, 0.38),
                well_rim_top: Color::WHITE.alpha(0.16),
                well_rim_bot: Color::WHITE.alpha(0.05),
                divider: Color::WHITE.alpha(0.10),
                text_primary: Color::WHITE.alpha(0.95),
                text_secondary: Color::WHITE.alpha(0.58),
                text_tertiary: Color::WHITE.alpha(0.36),
                row_selected: Color::WHITE.alpha(0.13),
                row_sel_rim: Color::WHITE.alpha(0.18),
                tile_bg: Color::WHITE.alpha(0.09),
                tile_border: Color::WHITE.alpha(0.14),
                tab_track: Color::BLACK.alpha(0.20),
                tab_active: Color::WHITE.alpha(0.17),
                tab_active_text: Color::WHITE,
                soft_btn_bg: Color::WHITE.alpha(0.09),
                soft_btn_rim: Color::WHITE.alpha(0.16),
                accent: rgb_a(0x0A, 0x84, 0xFF, 1.0),
                accent_top: rgb_a(0x2B, 0x99, 0xFF, 1.0),
                accent_bot: rgb_a(0x00, 0x6E, 0xEC, 1.0),
                pin_gold: rgb_a(0xFF, 0xD6, 0x0A, 1.0),
                danger: rgb_a(0xFF, 0x69, 0x61, 1.0),
                popover_bg: rgb_a(0x14, 0x17, 0x22, 0.90),
            }
        } else {
            Self {
                dark: false,
                glass_frost: rgb_a(0xF6, 0xF8, 0xFC, 0.58),
                glass_sheen_top: Color::WHITE.alpha(0.36),
                rim_top: Color::WHITE.alpha(0.96),
                rim_mid: Color::WHITE.alpha(0.52),
                rim_bot: Color::BLACK.alpha(0.10),
                stage_bg: Color::WHITE.alpha(0.22),
                well_bg: Color::WHITE.alpha(0.56),
                well_rim_top: Color::WHITE.alpha(0.88),
                well_rim_bot: Color::BLACK.alpha(0.07),
                divider: Color::BLACK.alpha(0.085),
                text_primary: rgb_a(0x11, 0x13, 0x1A, 0.94),
                text_secondary: rgb_a(0x11, 0x13, 0x1A, 0.56),
                text_tertiary: rgb_a(0x11, 0x13, 0x1A, 0.36),
                row_selected: Color::WHITE.alpha(0.62),
                row_sel_rim: Color::WHITE.alpha(0.85),
                tile_bg: Color::WHITE.alpha(0.52),
                tile_border: Color::BLACK.alpha(0.08),
                tab_track: Color::BLACK.alpha(0.06),
                tab_active: Color::WHITE.alpha(0.86),
                tab_active_text: rgb_a(0x0E, 0x10, 0x16, 1.0),
                soft_btn_bg: Color::WHITE.alpha(0.60),
                soft_btn_rim: Color::WHITE.alpha(0.86),
                accent: rgb_a(0x00, 0x7A, 0xFF, 1.0),
                accent_top: rgb_a(0x1F, 0x8F, 0xFF, 1.0),
                accent_bot: rgb_a(0x00, 0x69, 0xE6, 1.0),
                pin_gold: rgb_a(0xC2, 0x8B, 0x00, 1.0),
                danger: rgb_a(0xD7, 0x00, 0x15, 1.0),
                popover_bg: rgb_a(0xFC, 0xFD, 0xFF, 0.92),
            }
        }
    }
}

fn srgb_to_linear(c: u8) -> f32 {
    let s = c as f32 / 255.0;
    if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
}

fn rgb_a(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color {
        r: srgb_to_linear(r),
        g: srgb_to_linear(g),
        b: srgb_to_linear(b),
        a,
    }
}

fn format_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn handle_key(s: &mut ClippyState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.is_command(',') {
        if s.settings_open {
            s.close_settings();
        } else {
            s.open_settings();
        }
        return true;
    }
    if s.settings_open {
        return match &ev.key {
            Key::Escape => {
                s.close_settings();
                true
            }
            Key::Tab => {
                let idx = SettingsSection::ALL
                    .iter()
                    .position(|&sec| sec == s.settings_section)
                    .unwrap_or(0);
                s.settings_section = SettingsSection::ALL[(idx + 1) % SettingsSection::ALL.len()];
                true
            }
            _ => false,
        };
    }
    if ev.is_command('p') {
        s.toggle_pin_selected();
        return true;
    }
    if ev.is_command('k') {
        s.more_open = !s.more_open;
        return true;
    }
    if ev.is_command('\\') {
        s.compact = !s.compact;
        s.more_open = false;
        return true;
    }
    if ev.is_command('o') {
        if let Some(item) = s.selected_item().cloned() {
            match &item.kind {
                ClipKind::Link { url, .. } => macos::open_url_or_file(url),
                ClipKind::File { paths, .. } => {
                    if let Some(first) = paths.first() {
                        macos::open_url_or_file(&first.to_string_lossy());
                    }
                }
                _ => {}
            }
        }
        return true;
    }
    for digit in '1'..='9' {
        if ev.is_command(digit) {
            let slot = (digit as u8 - b'0') as usize;
            s.paste_slot(slot, tx);
            return true;
        }
    }
    if ev.mods.cmd && ev.key == Key::Backspace {
        s.delete_selected();
        return true;
    }
    if ev.mods.ctrl {
        if let Key::Text(t) = &ev.key {
            if t == "n" || t == "j" {
                s.move_selection(1);
                return true;
            }
            if t == "p" || t == "k" {
                s.move_selection(-1);
                return true;
            }
        }
    }

    match &ev.key {
        Key::Down => {
            s.move_selection(1);
            true
        }
        Key::Up => {
            s.move_selection(-1);
            true
        }
        Key::Tab => {
            s.tab = s.tab.next();
            s.page_limit = FEED_PAGE_SIZE;
            s.more_open = false;
            s.refresh_from_store();
            true
        }
        Key::Enter => {
            s.paste_selected(ev.mods.shift, tx);
            true
        }
        Key::Text(t) if t == " " && s.query.text.is_empty() && !ev.mods.cmd => {
            s.compact = !s.compact;
            s.more_open = false;
            true
        }
        Key::Escape => {
            if s.more_open {
                s.more_open = false;
            } else if !s.query.text.is_empty() {
                s.query.clear();
                s.page_limit = FEED_PAGE_SIZE;
                s.refresh_from_store();
            } else if !s.headless_scene {
                tx.close_window();
            }
            true
        }
        _ => false,
    }
}

/// Top-level Rune view function for Clippy.
pub fn view(s: &ClippyState, cx: &mut Cx<ClippyState>) -> El {
    let dark = s.force_dark.unwrap_or_else(|| cx.system_dark());
    let p = Palette::for_mode(dark);
    let now = now_unix();
    let selected = s.selected_item();

    let (w, h) = if s.compact && !s.settings_open {
        (COMPACT_W, COMPACT_H)
    } else {
        (PANEL_W, PANEL_H)
    };

    // Specular Liquid Glass shell: translucent frost + top-down crystal sheen + gradient rim!
    let mut inner = col()
        .key("clippy-inner")
        .w_full()
        .h_full()
        .radius(PANEL_RADIUS)
        .continuous_corners()
        .clip_rounded(PANEL_RADIUS)
        .fill(p.glass_frost)
        .gradient(p.glass_sheen_top, Color::TRANSPARENT)
        .border_linear_gradient(
            1.15,
            PI,
            [(0.0, p.rim_top), (0.32, p.rim_mid), (1.0, p.rim_bot)],
        );

    if s.settings_open {
        inner = inner
            .child(build_settings_header(&p))
            .child(el().h(1.0).w_full().fill(p.divider))
            .child(build_settings_body(s, &p))
            .child(el().h(1.0).w_full().fill(p.divider))
            .child(build_settings_footer(s, &p));
    } else {
        let header = build_header(s, &p);
        let body = build_body(s, &p, selected, now);
        let footer = build_footer(s, &p);
        inner = inner.child(header);
        if s.compact {
            inner = inner.child(build_compact_tabs(s, &p));
        }
        inner = inner
            .child(el().h(1.0).w_full().fill(p.divider))
            .child(body)
            .child(el().h(1.0).w_full().fill(p.divider))
            .child(footer);

        if s.more_open
            && !s.compact
            && let Some(item) = selected
        {
            inner = inner.child(build_more_popover(item, &p));
        }
    }

    let mut card = el()
        .key("clippy-card")
        .absolute(MARGIN, MARGIN)
        .size(w, h)
        .radius(PANEL_RADIUS)
        .continuous_corners()
        .box_shadow(Shadow::core_animation(
            0.0,
            1.0,
            2.5,
            Color::BLACK.alpha(if dark { 0.42 } else { 0.12 }),
        ))
        .box_shadow(Shadow::core_animation(
            0.0,
            16.0,
            38.0,
            Color::BLACK.alpha(if dark { 0.56 } else { 0.20 }),
        ));

    if s.headless_scene {
        // In headless PNG snapshots (no macOS desktop compositor behind window), run Rune's real
        // GPU Gaussian BackdropBlur + 1.9x vibrancy over our rich macOS wallpaper scene!
        card = card
            .clip_rounded(PANEL_RADIUS)
            .backdrop_blur(BackdropBlur::new(34.0).saturate(1.90).contrast(1.06));
    } else {
        // On live macOS, use native Liquid Glass (`NSGlassEffectView`) behind the translucent frost!
        card = card.system_material(SystemMaterial::Glass);
    }

    card = card.child(inner);

    let mut root = el()
        .key("clippy-root")
        .w_full()
        .h_full()
        .on_key(handle_key);

    if s.headless_scene {
        root = root.child(build_demo_wallpaper(dark));
    }

    root.child(card)
}

/// Multi-lobe macOS-style vibrant wallpaper behind the glass capsule for headless snapshots only.
fn build_demo_wallpaper(dark: bool) -> El {
    if dark {
        el().key("demo-wallpaper")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(rgb_a(0x0C, 0x10, 0x22, 1.0))
            .child(
                el().absolute(0.0, 0.0).w_full().h_full().radial_gradient(
                    [0.14, 0.18],
                    [340.0, 260.0],
                    [(0.0, rgb_a(0x52, 0x36, 0xB8, 0.92)), (1.0, Color::TRANSPARENT)],
                ),
            )
            .child(
                el().absolute(0.0, 0.0).w_full().h_full().radial_gradient(
                    [0.86, 0.20],
                    [320.0, 250.0],
                    [(0.0, rgb_a(0x16, 0x6E, 0xB8, 0.88)), (1.0, Color::TRANSPARENT)],
                ),
            )
            .child(
                el().absolute(0.0, 0.0).w_full().h_full().radial_gradient(
                    [0.64, 0.88],
                    [360.0, 240.0],
                    [(0.0, rgb_a(0xD8, 0x5B, 0x32, 0.86)), (1.0, Color::TRANSPARENT)],
                ),
            )
            .child(
                el().absolute(0.0, 0.0).w_full().h_full().radial_gradient(
                    [0.18, 0.86],
                    [280.0, 220.0],
                    [(0.0, rgb_a(0x1C, 0x4E, 0x82, 0.78)), (1.0, Color::TRANSPARENT)],
                ),
            )
    } else {
        el().key("demo-wallpaper-light")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(rgb_a(0xDC, 0xE7, 0xFC, 1.0))
            .child(
                el().absolute(0.0, 0.0).w_full().h_full().radial_gradient(
                    [0.16, 0.18],
                    [340.0, 260.0],
                    [(0.0, rgb_a(0x88, 0xB4, 0xFF, 0.85)), (1.0, Color::TRANSPARENT)],
                ),
            )
            .child(
                el().absolute(0.0, 0.0).w_full().h_full().radial_gradient(
                    [0.86, 0.22],
                    [320.0, 250.0],
                    [(0.0, rgb_a(0xC8, 0x9F, 0xFF, 0.82)), (1.0, Color::TRANSPARENT)],
                ),
            )
            .child(
                el().absolute(0.0, 0.0).w_full().h_full().radial_gradient(
                    [0.64, 0.90],
                    [350.0, 240.0],
                    [(0.0, rgb_a(0xFF, 0xAE, 0x7A, 0.82)), (1.0, Color::TRANSPARENT)],
                ),
            )
    }
}

fn build_header(s: &ClippyState, p: &Palette) -> El {
    let search_field = text_input(&s.query, TextStyle::new(14.0, 420.0).lh(20.0))
        .key("search-input")
        .label("Search clipboard")
        .single_line()
        .grow(1.0)
        .min_w(60.0)
        .color(p.text_primary)
        .placeholder("Search clipboard…", p.text_tertiary)
        .on_edit(|s: &mut ClippyState| &mut s.query)
        .on_input_key(handle_key)
        .on_input_change(|s: &mut ClippyState, _| {
            s.more_open = false;
            s.page_limit = FEED_PAGE_SIZE;
            s.refresh_from_store();
        })
        .on_submit(|s: &mut ClippyState, tx: &mut Tx| s.paste_selected(false, tx));

    let mut hdr = row()
        .key("header")
        .h(50.0)
        .w_full()
        .px(15.0)
        .gap(10.0)
        .center_y()
        .window_drag()
        .child(icon(&icons::SEARCH, 15.0).color(p.text_secondary))
        .child(search_field);

    if !s.compact {
        hdr = hdr.child(build_tab_strip(s, p, "tabs-main"));
    }

    let pin_icon = if s.pinned_only { &icons::PIN_FILLED } else { &icons::PIN };
    let mut pin_btn = row()
        .key("pin-filter")
        .role("button")
        .label("Filter pinned")
        .size(28.0, 28.0)
        .center()
        .radius(8.5)
        .continuous_corners()
        .fill(if s.pinned_only { p.pin_gold.alpha(0.20) } else { Color::TRANSPARENT })
        .child(icon(pin_icon, 14.0).color(if s.pinned_only { p.pin_gold } else { p.text_secondary }))
        .on_press(|s: &mut ClippyState| {
            s.pinned_only = !s.pinned_only;
            s.page_limit = FEED_PAGE_SIZE;
            s.more_open = false;
            s.refresh_from_store();
        });
    if s.pinned_only {
        pin_btn = pin_btn.border(0.75, p.pin_gold.alpha(0.40));
    }

    let settings_btn = row()
        .key("open-settings-btn")
        .role("button")
        .label("Settings (⌘,)")
        .size(28.0, 28.0)
        .center()
        .radius(8.5)
        .continuous_corners()
        .child(icon(&icons::SETTINGS, 14.0).color(p.text_secondary))
        .on_press(|s: &mut ClippyState| s.open_settings());

    hdr.child(pin_btn).child(settings_btn)
}

fn build_tab_strip(s: &ClippyState, p: &Palette, key: &'static str) -> El {
    let mut strip = row()
        .key(key)
        .padding(3.0)
        .gap(2.0)
        .radius(9.5)
        .continuous_corners()
        .fill(p.tab_track)
        .border(0.5, p.divider);

    for tab in FilterTab::ALL {
        let active = s.tab == tab;
        let mut pill = row()
            .key(format!("{key}-{}", tab.label()))
            .role("tab")
            .label(tab.label())
            .h(23.0)
            .px(9.5)
            .center()
            .radius(7.0)
            .continuous_corners()
            .fill(if active { p.tab_active } else { Color::TRANSPARENT })
            .child(
                text(tab.label())
                    .font(TextStyle::new(11.5, if active { 580.0 } else { 480.0 }))
                    .color(if active { p.tab_active_text } else { p.text_secondary }),
            )
            .on_press(move |s: &mut ClippyState| {
                s.tab = tab;
                s.page_limit = FEED_PAGE_SIZE;
                s.more_open = false;
                s.refresh_from_store();
            });
        if active {
            pill = pill.border_linear_gradient(
                0.75,
                PI,
                [(0.0, p.soft_btn_rim), (1.0, Color::TRANSPARENT)],
            );
        }
        strip = strip.child(pill);
    }
    strip
}

fn build_compact_tabs(s: &ClippyState, p: &Palette) -> El {
    row()
        .key("compact-tabs-row")
        .h(36.0)
        .w_full()
        .px(10.0)
        .center_y()
        .child(build_tab_strip(s, p, "tabs-compact"))
        .child(spacer())
        .child(
            text(format!("→ {}", s.target_app))
                .font(TextStyle::new(11.0, 520.0))
                .color(p.text_secondary),
        )
}

fn build_body(s: &ClippyState, p: &Palette, selected: Option<&ClipItem>, now: u64) -> El {
    let feed = build_feed(s, p, selected.map(|i| i.id), now);

    if s.compact {
        return row().key("body-compact").w_full().grow(1.0).min_h(0.0).child(feed);
    }

    let stage = build_stage(s, p, selected, now);

    row()
        .key("body-split")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(feed)
        .child(el().w(1.0).h_full().fill(p.divider))
        .child(stage)
}

fn build_feed(s: &ClippyState, p: &Palette, selected_id: Option<u64>, now: u64) -> El {
    let mut list = col()
        .key("feed")
        .h_full()
        .min_h(0.0)
        .px(8.0)
        .py(6.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());

    if s.compact {
        list = list.grow(1.0);
    } else {
        list = list.w(278.0);
    }

    let secrets = s.visible_secrets();

    if secrets.is_empty() && s.visible_items.is_empty() {
        return list.center().child(
            col()
                .gap(8.0)
                .center()
                .child(icon(&icons::PAPERCLIP, 22.0).color(p.text_tertiary))
                .child(
                    text(if s.query.text.is_empty() { "Clipboard history is empty" } else { "No matching clips" })
                        .font(TextStyle::new(12.5, 500.0))
                        .color(p.text_secondary),
                ),
        );
    }

    let mut slot = 1usize;
    if !secrets.is_empty() {
        list = list.child(section_label("PROTECTED · MEMORY ONLY", p));
        for item in &secrets {
            list = list.child(feed_row(s, item, slot, selected_id == Some(item.id), p, now));
            slot += 1;
        }
    }

    let pinned: Vec<&ClipItem> = s.visible_items.iter().filter(|i| i.pinned).collect();
    let recent: Vec<&ClipItem> = s.visible_items.iter().filter(|i| !i.pinned).collect();

    if !pinned.is_empty() {
        list = list.child(section_label("PINNED", p));
        for item in &pinned {
            list = list.child(feed_row(s, item, slot, selected_id == Some(item.id), p, now));
            slot += 1;
        }
    }

    if !recent.is_empty() {
        list = list.child(section_label("RECENT", p));
        for item in &recent {
            list = list.child(feed_row(s, item, slot, selected_id == Some(item.id), p, now));
            slot += 1;
        }
    }

    if s.visible_items.len() < s.matching_total {
        let remaining = s.matching_total - s.visible_items.len();
        list = list.child(
            row()
                .key("load-more-row")
                .role("button")
                .h(34.0)
                .w_full()
                .center()
                .radius(9.0)
                .continuous_corners()
                .fill(p.tile_bg)
                .child(
                    text(format!("Load more ({} remaining)", format_count(remaining)))
                        .font(TextStyle::new(11.0, 520.0))
                        .color(p.text_secondary),
                )
                .on_press(|s: &mut ClippyState| {
                    s.page_limit += FEED_PAGE_SIZE;
                    s.refresh_from_store();
                }),
        );
    }

    list
}

fn section_label(label: &'static str, p: &Palette) -> El {
    row()
        .key(format!("sec-{label}"))
        .h(22.0)
        .px(10.0)
        .center_y()
        .child(
            text(label)
                .font(TextStyle::new(9.5, 640.0).tracking(0.6))
                .color(p.text_tertiary),
        )
}

fn feed_row(
    s: &ClippyState,
    item: &ClipItem,
    slot: usize,
    selected: bool,
    p: &Palette,
    now: u64,
) -> El {
    let item_id = item.id;
    let is_mono = matches!(item.kind, ClipKind::Code { .. } | ClipKind::Color { .. });
    let title_style = if is_mono {
        TextStyle::new(11.6, if selected { 550.0 } else { 440.0 }).family(Family::SystemMono)
    } else {
        TextStyle::new(12.5, if selected { 550.0 } else { 440.0 })
    };

    let tile = build_leading_tile(s, item, p);
    let sub = item.row_subtitle(now);

    let mut r = row()
        .key(format!("row-{}", item.id))
        .role("option")
        .h(46.0)
        .w_full()
        .px(10.0)
        .gap(10.0)
        .center_y()
        .radius(11.5)
        .continuous_corners()
        .fill(if selected { p.row_selected } else { Color::TRANSPARENT })
        .on_press(move |s: &mut ClippyState, tx: &mut Tx| {
            if s.selected_id == Some(item_id) {
                s.paste_selected(false, tx);
            } else {
                s.selected_id = Some(item_id);
                s.more_open = false;
                s.revealed_secret_id = None;
                s.show_image_ocr = false;
                s.load_selected_payload();
            }
        });

    if selected {
        r = r
            .border_linear_gradient(0.75, PI, [(0.0, p.row_sel_rim), (1.0, Color::TRANSPARENT)])
            .child(
                el().key(format!("accent-bar-{}", item.id))
                    .absolute(3.5, 11.0)
                    .size(3.0, 24.0)
                    .radius(1.5)
                    .fill(p.accent),
            );
    }

    let max_title = if s.compact { 30 } else { 22 };
    let title = s
        .link_previews
        .get(&item.id)
        .map(|preview| preview.title.as_str())
        .filter(|title| !title.is_empty())
        .unwrap_or(&item.title);
    let display_title = truncate_chars(title, max_title);
    let display_sub = truncate_chars(&sub, if s.compact { 36 } else { 31 });

    let text_col = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .clip_x()
        .child(text(display_title).font(title_style).color(p.text_primary))
        .child(text(display_sub).font(TextStyle::new(10.4, 430.0)).color(p.text_secondary));

    r = r.child(tile).child(text_col);

    if slot <= 9 {
        r = r.child(
            text(format!("⌘{slot}"))
                .font(TextStyle::new(10.5, 520.0))
                .color(if selected { p.text_secondary } else { p.text_tertiary }),
        );
    }

    r
}

fn build_leading_tile(s: &ClippyState, item: &ClipItem, p: &Palette) -> El {
    let mut tile = el()
        .size(28.0, 28.0)
        .radius(8.0)
        .continuous_corners()
        .center();

    tile = match &item.kind {
        ClipKind::Color { r, g, b, .. } => tile
            .fill(rgb_a(*r, *g, *b, 1.0))
            .border_linear_gradient(
                0.75,
                PI,
                [(0.0, Color::WHITE.alpha(0.45)), (1.0, Color::BLACK.alpha(0.18))],
            ),
        ClipKind::Image { blob_path, .. } => {
            if let Some(img) = s.loaded_images.get(blob_path).filter(|i| i.size().is_some()) {
                tile.clip_rounded(8.0)
                    .child(el().size(28.0, 28.0).pixels_fit(img.pixels(), SurfaceFit::Fill))
            } else {
                tile.fill(rgb_a(0x8B, 0x3A, 0xF5, 0.28))
                    .border(0.75, rgb_a(0xF4, 0x72, 0xB6, 0.42))
                    .child(icon(&icons::IMAGE, 14.0).color(rgb_a(0xF4, 0x72, 0xB6, 1.0)))
            }
        }
        ClipKind::Code { .. } => tile
            .fill(p.tile_bg)
            .border(0.6, p.tile_border)
            .child(icon(&icons::CODE, 14.0).color(rgb_a(0x60, 0xA5, 0xFA, 1.0))),
        ClipKind::Link { .. } if s.loaded_image(item).is_some() => tile
            .clip_rounded(8.0)
            .children(s.loaded_image(item).map(|img| {
                el().size(28.0, 28.0).pixels_fit(img.pixels(), SurfaceFit::Fill)
            })),
        ClipKind::Link { .. } => tile
            .fill(p.tile_bg)
            .border(0.6, p.tile_border)
            .child(icon(&icons::LINK, 13.5).color(rgb_a(0x34, 0xD3, 0x99, 1.0))),
        ClipKind::File { .. } => tile
            .fill(p.tile_bg)
            .border(0.6, p.tile_border)
            .child(icon(&icons::FILE, 14.0).color(rgb_a(0xF8, 0x71, 0x71, 1.0))),
        ClipKind::Secret { .. } => tile
            .fill(rgb_a(0xFB, 0x92, 0x3C, 0.20))
            .border(0.75, rgb_a(0xFB, 0x92, 0x3C, 0.42))
            .child(icon(&icons::SHIELD, 14.5).color(rgb_a(0xFB, 0x92, 0x3C, 1.0))),
        ClipKind::Text { .. } => tile
            .fill(p.tile_bg)
            .border(0.6, p.tile_border)
            .child(icon(&icons::TEXT_ALIGN, 13.5).color(p.text_secondary)),
    };

    if item.pinned {
        tile = tile.child(
            el().absolute(21.0, -1.0)
                .size(7.0, 7.0)
                .radius(3.5)
                .fill(p.pin_gold)
                .border(1.25, p.glass_frost),
        );
    }

    tile
}

fn build_stage(s: &ClippyState, p: &Palette, selected: Option<&ClipItem>, now: u64) -> El {
    let Some(item) = selected else {
        return col()
            .key("stage-empty")
            .grow(1.0)
            .h_full()
            .fill(p.stage_bg)
            .center()
            .gap(8.0)
            .child(icon(&icons::PAPERCLIP, 26.0).color(p.text_tertiary))
            .child(
                text("Copy anything to see it here")
                    .font(TextStyle::new(13.0, 480.0))
                    .color(p.text_secondary),
            );
    };

    let [ar, ag, ab] = item.accent_rgb();
    let lin = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    let glow = Color { r: lin(ar), g: lin(ag), b: lin(ab), a: 1.0 };

    let is_secret = matches!(item.kind, ClipKind::Secret { .. });
    let top_right_control = if is_secret {
        row()
            .key("stage-memory-badge")
            .h(25.0)
            .px(9.0)
            .gap(5.0)
            .center_y()
            .radius(8.0)
            .continuous_corners()
            .fill(rgb_a(0xFB, 0x92, 0x3C, 0.16))
            .border(0.75, rgb_a(0xFB, 0x92, 0x3C, 0.36))
            .child(icon(&icons::LOCK, 11.5).color(rgb_a(0xFB, 0x92, 0x3C, 1.0)))
            .child(
                text("Memory Only")
                    .font(TextStyle::new(10.8, 550.0))
                    .color(rgb_a(0xFB, 0x92, 0x3C, 1.0)),
            )
    } else {
        let pin_icon = if item.pinned { &icons::PIN_FILLED } else { &icons::PIN };
        let mut pin_btn = row()
            .key("stage-pin-btn")
            .role("button")
            .label(if item.pinned { "Unpin" } else { "Pin" })
            .h(26.0)
            .px(9.0)
            .gap(5.0)
            .center_y()
            .radius(8.0)
            .continuous_corners()
            .fill(if item.pinned { p.pin_gold.alpha(0.18) } else { p.soft_btn_bg })
            .child(icon(pin_icon, 12.5).color(if item.pinned { p.pin_gold } else { p.text_secondary }))
            .child(
                text(if item.pinned { "Pinned" } else { "Pin" })
                    .font(TextStyle::new(11.2, 520.0))
                    .color(if item.pinned { p.pin_gold } else { p.text_secondary }),
            )
            .on_press(|s: &mut ClippyState| s.toggle_pin_selected());

        if item.pinned {
            pin_btn = pin_btn.border(0.75, p.pin_gold.alpha(0.38));
        } else {
            pin_btn = pin_btn.border_linear_gradient(0.75, PI, [(0.0, p.soft_btn_rim), (1.0, Color::TRANSPARENT)]);
        }
        pin_btn
    };

    let top_bar = row()
        .key("stage-top")
        .h(40.0)
        .w_full()
        .px(16.0)
        .center_y()
        .gap(8.0)
        .child(
            el().grow(1.0)
                .min_w(0.0)
                .clip_x()
                .child(
                    text(item.stage_header(now))
                        .font(TextStyle::new(11.2, 480.0))
                        .color(p.text_secondary),
                ),
        )
        .child(top_right_control);

    let is_revealed_secret =
        matches!(item.kind, ClipKind::Secret { .. }) && s.revealed_secret_id == Some(item.id);
    let is_expanded_ocr =
        matches!(item.kind, ClipKind::Image { .. }) && s.show_image_ocr && s.image_ocr_text(item).is_some();
    let is_scrollable_preview =
        matches!(item.kind, ClipKind::Code { .. } | ClipKind::Text { .. })
            || is_revealed_secret
            || is_expanded_ocr;
    let mut canvas = col()
        .key("stage-canvas")
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .w_full()
        .px(16.0)
        .py(4.0);
    if !is_scrollable_preview {
        canvas = canvas.center();
    }
    canvas = canvas.child(build_hero_preview(s, item, p));

    let action_bar = build_stage_action_bar(s, item, p);

    // True GPU radial ambient glow (automatically springs in Oklab between clips!)
    let radial_stops = [
        (0.0, glow.alpha(if p.dark { 0.22 } else { 0.14 })),
        (0.50, glow.alpha(if p.dark { 0.07 } else { 0.04 })),
        (1.0, Color::TRANSPARENT),
    ];

    col()
        .key("stage")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .fill(p.stage_bg)
        .child(
            el().key("stage-ambient-glow")
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .radial_gradient([0.66, 0.28], [260.0, 210.0], radial_stops),
        )
        .child(top_bar)
        .child(canvas)
        .child(action_bar)
}

fn hard_wrap_lines(input: &str, max_cols: usize) -> String {
    let mut out = String::with_capacity(input.len() + input.len() / max_cols.max(1));
    for (line_idx, line) in input.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let line = line.trim_end_matches('\r');
        let mut col = 0usize;
        for ch in line.chars() {
            if col >= max_cols {
                out.push('\n');
                col = 0;
            }
            out.push(ch);
            col += 1;
        }
    }
    out
}

fn glass_well(key: &'static str, p: &Palette) -> El {
    col()
        .key(key)
        .w_full()
        .radius(13.0)
        .continuous_corners()
        .fill(p.well_bg)
        .border_linear_gradient(0.85, PI, [(0.0, p.well_rim_top), (1.0, p.well_rim_bot)])
}

fn build_hero_preview(s: &ClippyState, item: &ClipItem, p: &Palette) -> El {
    let body_text = s.selected_full_text(item);

    match &item.kind {
        ClipKind::Code { .. } => {
            let (formatted, spans) = highlight_code(body_text, p.dark, 120);
            glass_well("hero-code", p)
                .grow(1.0)
                .min_h(0.0)
                .clip_rounded(13.0)
                .child(
                    col()
                        .key("hero-code-scroll")
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .padding(14.0)
                        .scroll(ScrollSpec::default())
                        .child(
                            rich(formatted, spans)
                                .font(TextStyle::new(11.4, 430.0).family(Family::SystemMono).lh(18.5))
                                .color(p.text_primary)
                                .w_full()
                                .wrap(),
                        ),
                )
        }
        ClipKind::Color { hex, r, g, b } => {
            let swatch = rgb_a(*r, *g, *b, 1.0);
            let fg = if is_light_color(*r, *g, *b) {
                rgb_a(0x14, 0x14, 0x18, 0.92)
            } else {
                Color::WHITE
            };
            let ratio = contrast_ratio_for_swatch(*r, *g, *b);
            let grade = if ratio >= 7.0 { "AAA" } else if ratio >= 4.5 { "AA" } else { "AA Large" };
            col()
                .key("hero-color")
                .w_full()
                .gap(10.0)
                .child(
                    col()
                        .w_full()
                        .h(148.0)
                        .radius(14.0)
                        .continuous_corners()
                        .fill(swatch)
                        .gradient(Color::WHITE.alpha(0.14), Color::BLACK.alpha(0.08))
                        .border_linear_gradient(
                            1.0,
                            PI,
                            [(0.0, Color::WHITE.alpha(0.48)), (1.0, Color::BLACK.alpha(0.16))],
                        )
                        .box_shadow(Shadow::core_animation(0.0, 10.0, 24.0, swatch.alpha(0.32)))
                        .center()
                        .gap(4.0)
                        .child(
                            text(hex)
                                .font(TextStyle::new(22.0, 640.0).family(Family::SystemMono))
                                .color(fg),
                        )
                        .child(
                            text(format!("WCAG {grade} · {ratio:.1}:1 contrast"))
                                .font(TextStyle::new(11.2, 500.0))
                                .color(fg.alpha(0.86)),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .px(4.0)
                        .child(
                            text(color_to_rgb_string(*r, *g, *b))
                                .font(TextStyle::new(11.2, 470.0).family(Family::SystemMono))
                                .color(p.text_secondary),
                        )
                        .child(spacer())
                        .child(
                            text(color_to_oklch(*r, *g, *b))
                                .font(TextStyle::new(11.2, 470.0).family(Family::SystemMono))
                                .color(p.text_secondary),
                        ),
                )
        }
        ClipKind::Image { width, height, blob_path, ocr_done, .. } => {
            let ocr_text = s.image_ocr_text(item);
            let ocr_accent = rgb_a(0xF4, 0x72, 0xB6, 1.0);

            if s.show_image_ocr
                && let Some(ocr) = ocr_text
            {
                let shown = truncate_chars(ocr, 6_000);
                return glass_well("hero-image-ocr", p)
                    .grow(1.0)
                    .min_h(0.0)
                    .min_w(0.0)
                    .clip_rounded(13.0)
                    .child(
                        row()
                            .key("hero-ocr-hdr")
                            .h(34.0)
                            .w_full()
                            .px(12.0)
                            .gap(7.0)
                            .center_y()
                            .fill(ocr_accent.alpha(if p.dark { 0.10 } else { 0.08 }))
                            .child(icon(&icons::SCAN_TEXT, 13.5).color(ocr_accent))
                            .child(
                                text("Extracted Text (Apple Vision)")
                                    .font(TextStyle::new(11.6, 580.0))
                                    .color(p.text_primary),
                            )
                            .child(spacer())
                            .child(
                                row()
                                    .key("hero-ocr-back")
                                    .role("button")
                                    .h(22.0)
                                    .px(8.0)
                                    .center()
                                    .radius(6.5)
                                    .continuous_corners()
                                    .fill(p.soft_btn_bg)
                                    .child(
                                        text("Image")
                                            .font(TextStyle::new(10.6, 540.0))
                                            .color(p.text_primary),
                                    )
                                    .on_press(|s: &mut ClippyState| s.show_image_ocr = false),
                            ),
                    )
                    .child(el().h(1.0).w_full().fill(p.divider))
                    .child(
                        col()
                            .key("hero-ocr-scroll")
                            .w_full()
                            .grow(1.0)
                            .min_h(0.0)
                            .min_w(0.0)
                            .padding(13.0)
                            .scroll(ScrollSpec::default())
                            .child(
                                text(shown)
                                    .font(TextStyle::new(12.4, 430.0).lh(19.0))
                                    .color(p.text_primary)
                                    .w_full()
                                    .wrap(),
                            ),
                    );
            }

            let img_h = if ocr_text.is_some() || !*ocr_done { 148.0 } else { 184.0 };
            let img_box = if let Some(img) = s.loaded_images.get(blob_path).filter(|i| i.size().is_some()) {
                el().key("hero-image")
                    .w_full()
                    .h(img_h)
                    .radius(13.0)
                    .continuous_corners()
                    .clip_rounded(13.0)
                    .fill(p.well_bg)
                    .border_linear_gradient(0.85, PI, [(0.0, p.well_rim_top), (1.0, p.well_rim_bot)])
                    .center()
                    .child(el().w_full().h_full().pixels_fit(img.pixels(), SurfaceFit::Fit))
            } else {
                glass_well("hero-image-placeholder", p)
                    .h(img_h)
                    .center()
                    .gap(8.0)
                    .child(icon(&icons::IMAGE, 30.0).color(ocr_accent.alpha(0.88)))
                    .child(
                        text(format!("{width} × {height} PNG"))
                            .font(TextStyle::new(12.5, 520.0))
                            .color(p.text_primary),
                    )
            };

            if let Some(ocr) = ocr_text {
                let one_line = ocr
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                let snippet = truncate_chars(&one_line, 44);
                col()
                    .key("hero-image-with-ocr")
                    .w_full()
                    .gap(8.0)
                    .child(img_box)
                    .child(
                        row()
                            .key("hero-ocr-bar")
                            .role("button")
                            .label("View extracted text")
                            .h(34.0)
                            .w_full()
                            .px(11.0)
                            .gap(8.0)
                            .center_y()
                            .radius(10.0)
                            .continuous_corners()
                            .fill(p.well_bg)
                            .border_linear_gradient(
                                0.75,
                                PI,
                                [(0.0, p.well_rim_top), (1.0, p.well_rim_bot)],
                            )
                            .child(icon(&icons::SCAN_TEXT, 13.5).color(ocr_accent))
                            .child(
                                el().grow(1.0)
                                    .min_w(0.0)
                                    .clip_x()
                                    .child(
                                        text(snippet)
                                            .font(TextStyle::new(11.2, 460.0))
                                            .color(p.text_primary),
                                    ),
                            )
                            .child(
                                text("View")
                                    .font(TextStyle::new(10.8, 560.0))
                                    .color(ocr_accent),
                            )
                            .on_press(|s: &mut ClippyState| s.show_image_ocr = true),
                    )
            } else if !*ocr_done {
                col()
                    .key("hero-image-scanning")
                    .w_full()
                    .gap(8.0)
                    .child(img_box)
                    .child(
                        row()
                            .key("hero-ocr-scanning-bar")
                            .h(30.0)
                            .w_full()
                            .px(11.0)
                            .gap(7.0)
                            .center_y()
                            .radius(9.5)
                            .continuous_corners()
                            .fill(p.well_bg)
                            .border(0.6, p.divider)
                            .child(icon(&icons::SCAN_TEXT, 13.0).color(p.text_tertiary))
                            .child(
                                text("Scanning screenshot text with Apple Vision…")
                                    .font(TextStyle::new(10.8, 460.0))
                                    .color(p.text_secondary),
                            ),
                    )
            } else {
                img_box
            }
        }
        ClipKind::Link { host, url, .. }
            if s.link_previews.get(&item.id).is_some_and(|preview| !preview.title.is_empty()) =>
        {
            build_link_preview(s, item, &s.link_previews[&item.id], host, url, p)
        }
        ClipKind::Link { host, url, has_tracking } => glass_well("hero-link", p)
            .padding(16.0)
            .gap(10.0)
            .child(
                row()
                    .gap(10.0)
                    .center_y()
                    .child(
                        el().size(34.0, 34.0)
                            .radius(9.5)
                            .continuous_corners()
                            .fill(rgb_a(0x34, 0xD3, 0x99, 0.20))
                            .border(0.75, rgb_a(0x34, 0xD3, 0x99, 0.36))
                            .center()
                            .child(icon(&icons::LINK, 16.0).color(rgb_a(0x34, 0xD3, 0x99, 1.0))),
                    )
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(2.0)
                            .clip_x()
                            .child(text(&item.title).font(TextStyle::new(14.0, 600.0)).color(p.text_primary))
                            .child(text(host).font(TextStyle::new(11.5, 450.0)).color(p.text_secondary)),
                    ),
            )
            .child(
                text(url)
                    .font(TextStyle::new(11.2, 420.0).family(Family::SystemMono).lh(16.0))
                    .color(p.text_secondary)
                    .w_full()
                    .wrap_anywhere()
                    .max_lines(5),
            )
            .children(s.is_link_preview_loading(item.id, url).then(|| {
                text("Loading preview…")
                    .font(TextStyle::new(11.0, 460.0))
                    .color(p.text_tertiary)
            }))
            .children(has_tracking.then(|| {
                text("Contains tracking parameters — use Clean URL below to strip them.")
                    .font(TextStyle::new(11.0, 460.0))
                    .color(rgb_a(0x34, 0xD3, 0x99, 0.94))
                    .w_full()
                    .wrap()
            })),
        ClipKind::File { paths, .. } => {
            let display_path = paths
                .first()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            row()
                .key("hero-file")
                .w_full()
                .padding(18.0)
                .gap(14.0)
                .center_y()
                .radius(13.0)
                .continuous_corners()
                .fill(p.well_bg)
                .border_linear_gradient(0.85, PI, [(0.0, p.well_rim_top), (1.0, p.well_rim_bot)])
                .child(
                    el().size(48.0, 58.0)
                        .radius(10.5)
                        .continuous_corners()
                        .fill(rgb_a(0xF8, 0x71, 0x71, 0.18))
                        .border(0.75, rgb_a(0xF8, 0x71, 0x71, 0.36))
                        .center()
                        .child(icon(&icons::FILE, 22.0).color(rgb_a(0xF8, 0x71, 0x71, 1.0))),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(4.0)
                        .clip_x()
                        .child(text(&item.title).font(TextStyle::new(14.5, 600.0)).color(p.text_primary))
                        .child(
                            text(display_path)
                                .font(TextStyle::new(11.2, 420.0).family(Family::SystemMono))
                                .color(p.text_secondary)
                                .w_full()
                                .wrap(),
                        ),
                )
        }
        ClipKind::Secret { kind_label, reason, masked_preview, expires_at, .. } => {
            let revealed = s.revealed_secret_id == Some(item.id);
            let left = format_countdown(expires_at.saturating_sub(now_unix()));
            let shield_accent = rgb_a(0xFB, 0x92, 0x3C, 1.0);

            if revealed {
                let raw = s
                    .find_secret(item.id)
                    .map(|sec| sec.raw_secret.as_str())
                    .unwrap_or(masked_preview.as_str());
                let wrapped = hard_wrap_lines(&truncate_chars(raw, 4_000), 42);
                glass_well("hero-secret-revealed", p)
                    .grow(1.0)
                    .min_h(0.0)
                    .min_w(0.0)
                    .clip_rounded(13.0)
                    .child(
                        row()
                            .key("hero-secret-revealed-hdr")
                            .h(34.0)
                            .w_full()
                            .px(12.0)
                            .gap(7.0)
                            .center_y()
                            .fill(shield_accent.alpha(if p.dark { 0.10 } else { 0.08 }))
                            .child(icon(&icons::EYE, 13.5).color(shield_accent))
                            .child(
                                text(kind_label)
                                    .font(TextStyle::new(11.8, 600.0))
                                    .color(p.text_primary),
                            )
                            .child(spacer())
                            .child(
                                text(format!("Clears in {left}"))
                                    .font(TextStyle::new(10.8, 500.0))
                                    .color(shield_accent),
                            ),
                    )
                    .child(el().h(1.0).w_full().fill(p.divider))
                    .child(
                        col()
                            .key("hero-secret-scroll")
                            .w_full()
                            .grow(1.0)
                            .min_h(0.0)
                            .min_w(0.0)
                            .px(13.0)
                            .py(11.0)
                            .scroll(ScrollSpec::default())
                            .child(
                                text(wrapped)
                                    .font(
                                        TextStyle::new(11.4, 460.0)
                                            .family(Family::SystemMono)
                                            .lh(17.5),
                                    )
                                    .color(p.text_primary)
                                    .w_full()
                                    .wrap(),
                            ),
                    )
                    .child(el().h(1.0).w_full().fill(p.divider))
                    .child(
                        row()
                            .key("hero-secret-revealed-ftr")
                            .h(26.0)
                            .w_full()
                            .px(12.0)
                            .center_y()
                            .clip_x()
                            .child(
                                text(format!("{reason} · Never saved to disk"))
                                    .font(TextStyle::new(10.4, 460.0))
                                    .color(p.text_secondary),
                            ),
                    )
            } else {
                glass_well("hero-secret", p)
                    .min_w(0.0)
                    .clip_rounded(13.0)
                    .padding(20.0)
                    .gap(12.0)
                    .center()
                    .child(
                        el().size(42.0, 42.0)
                            .radius(12.0)
                            .continuous_corners()
                            .fill(shield_accent.alpha(0.16))
                            .border(0.85, shield_accent.alpha(0.38))
                            .center()
                            .child(icon(&icons::SHIELD, 20.0).color(shield_accent)),
                    )
                    .child(
                        text(kind_label)
                            .font(TextStyle::new(14.5, 620.0))
                            .color(p.text_primary),
                    )
                    .child(
                        el().w_full()
                            .min_w(0.0)
                            .clip_x()
                            .px(12.0)
                            .py(9.0)
                            .radius(9.0)
                            .continuous_corners()
                            .fill(if p.dark {
                                Color::BLACK.alpha(0.28)
                            } else {
                                Color::BLACK.alpha(0.045)
                            })
                            .border(0.6, p.divider)
                            .center()
                            .child(
                                text(masked_preview)
                                    .font(
                                        TextStyle::new(14.5, 540.0)
                                            .family(Family::SystemMono)
                                            .lh(19.0),
                                    )
                                    .color(shield_accent)
                                    .wrap(),
                            ),
                    )
                    .child(
                        text(format!("{reason} · Never saved to disk · Clears in {left}"))
                            .font(TextStyle::new(10.8, 450.0))
                            .color(p.text_secondary)
                            .wrap(),
                    )
            }
        }
        ClipKind::Text { .. } => {
            let shown = truncate_chars(body_text, 4_000);
            glass_well("hero-text", p)
                .grow(1.0)
                .min_h(0.0)
                .clip_rounded(13.0)
                .child(
                    col()
                        .key("hero-text-scroll")
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .padding(15.0)
                        .scroll(ScrollSpec::default())
                        .child(
                            text(shown)
                                .font(TextStyle::new(13.4, 430.0).lh(21.0))
                                .color(p.text_primary)
                                .w_full()
                                .wrap(),
                        ),
                )
        }
    }
}

fn build_link_preview(
    s: &ClippyState,
    item: &ClipItem,
    preview: &LinkPreview,
    host: &str,
    url: &str,
    p: &Palette,
) -> El {
    let image = s.loaded_image(item);
    // Wide artwork reads best as a banner; square artwork (album covers, avatars) beside the text.
    let is_banner = image
        .and_then(|img| img.size())
        .is_some_and(|[w, h]| w as f32 >= h as f32 * 1.4);

    let site = if preview.site_name.is_empty() { host } else { &preview.site_name };
    let mut details = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(text(site).font(TextStyle::new(10.6, 560.0)).color(rgb_a(0x34, 0xD3, 0x99, 1.0)))
        .child(
            text(&preview.title)
                .font(TextStyle::new(14.0, 600.0).lh(18.0))
                .color(p.text_primary)
                .w_full()
                .wrap_anywhere()
                .max_lines(if is_banner { 1 } else { 2 }),
        );
    if !preview.description.is_empty() {
        details = details.child(
            text(&preview.description)
                .font(TextStyle::new(11.8, 430.0).lh(16.5))
                .color(p.text_secondary)
                .w_full()
                .wrap_anywhere()
                .max_lines(match (is_banner, image.is_some()) {
                    (true, _) => 2,
                    (false, true) => 3,
                    (false, false) => 6,
                }),
        );
    }

    let mut card = glass_well("hero-link-preview", p).clip_rounded(13.0);
    let mut content = row().w_full().gap(12.0);
    if let Some(img) = image {
        if is_banner {
            card = card.child(el().w_full().h(124.0).pixels_fit(img.pixels(), SurfaceFit::Fill));
        } else {
            content = content.child(
                el().size(92.0, 92.0)
                    .radius(9.0)
                    .clip_rounded(9.0)
                    .pixels_fit(img.pixels(), SurfaceFit::Fill),
            );
        }
    }
    card.child(
        col()
            .w_full()
            .padding(13.0)
            .gap(8.0)
            .child(content.child(details))
            .child(
                text(url)
                    .font(TextStyle::new(10.4, 420.0).family(Family::SystemMono).lh(14.0))
                    .color(p.text_tertiary)
                    .w_full()
                    .wrap_anywhere()
                    .max_lines(1),
            ),
    )
}

fn soft_action_button(
    key: &'static str,
    label: &'static str,
    p: &Palette,
    on_press: impl Fn(&mut ClippyState, &mut Tx) + 'static,
) -> El {
    row()
        .key(key)
        .role("button")
        .label(label)
        .h(28.0)
        .px(10.5)
        .center()
        .radius(8.5)
        .continuous_corners()
        .fill(p.soft_btn_bg)
        .border_linear_gradient(0.75, PI, [(0.0, p.soft_btn_rim), (1.0, Color::TRANSPARENT)])
        .child(text(label).font(TextStyle::new(11.3, 520.0)).color(p.text_primary))
        .on_press(on_press)
}

fn build_stage_action_bar(s: &ClippyState, item: &ClipItem, p: &Palette) -> El {
    let mut left = row().gap(6.0).center_y();
    let full = s.selected_full_text(item).to_owned();

    match &item.kind {
        ClipKind::Code { language, .. } => {
            let lang_low = language.to_lowercase();
            let md = format!("```{lang_low}\n{full}\n```");
            let cloned = item.clone();
            left = left
                .child(soft_action_button("act-plain", "Paste Plain", p, |s, tx| {
                    s.paste_selected(true, tx);
                }))
                .child(soft_action_button("act-md", "Markdown", p, move |s, tx| {
                    s.paste_item(cloned.clone(), Some(md.clone()), false, tx);
                    s.status_message = Some("Copied fenced Markdown".into());
                }));
        }
        ClipKind::Color { r, g, b, .. } => {
            let rgb_str = color_to_rgb_string(*r, *g, *b);
            let oklch_str = color_to_oklch(*r, *g, *b);
            let c1 = item.clone();
            let c2 = item.clone();
            left = left
                .child(soft_action_button("act-rgb", "Copy RGB", p, move |s, tx| {
                    s.paste_item(c1.clone(), Some(rgb_str.clone()), false, tx);
                    s.status_message = Some(format!("Copied {rgb_str}"));
                }))
                .child(soft_action_button("act-oklch", "Copy OKLCH", p, move |s, tx| {
                    s.paste_item(c2.clone(), Some(oklch_str.clone()), false, tx);
                    s.status_message = Some(format!("Copied {oklch_str}"));
                }));
        }
        ClipKind::Link { url, .. } => {
            let open_url = url.clone();
            let clean = strip_tracking_params(url);
            let c_item = item.clone();
            left = left
                .child(soft_action_button("act-open", "Open ⌘O", p, move |s, _| {
                    macos::open_url_or_file(&open_url);
                    s.status_message = Some("Opened in browser".into());
                }))
                .child(soft_action_button("act-clean", "Clean URL", p, move |s, tx| {
                    s.paste_item(c_item.clone(), Some(clean.clone()), true, tx);
                }));
        }
        ClipKind::Image { blob_path, .. } => {
            if let Some(ocr) = s.image_ocr_text(item) {
                let ocr_owned = ocr.to_owned();
                let c_item = item.clone();
                let showing_text = s.show_image_ocr;
                left = left
                    .child(soft_action_button("act-copy-ocr", "Copy Text", p, move |s, tx| {
                        s.paste_item(c_item.clone(), Some(ocr_owned.clone()), false, tx);
                        s.status_message = Some("Copied OCR text from image".into());
                    }))
                    .child(soft_action_button(
                        "act-toggle-ocr",
                        if showing_text { "Image" } else { "Text" },
                        p,
                        |s, _| s.show_image_ocr = !s.show_image_ocr,
                    ));
            } else {
                let path_str = blob_path.to_string_lossy().into_owned();
                let c_item = item.clone();
                left = left.child(soft_action_button("act-img-path", "Copy Path", p, move |s, tx| {
                    s.paste_item(c_item.clone(), Some(path_str.clone()), false, tx);
                    s.status_message = Some("Copied image path".into());
                }));
            }
        }
        ClipKind::File { paths, .. } => {
            let first = paths.first().cloned();
            let path_str = first
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let c_item = item.clone();
            left = left.child(soft_action_button("act-file-path", "Copy Path", p, move |s, tx| {
                s.paste_item(c_item.clone(), Some(path_str.clone()), false, tx);
                s.status_message = Some("Copied POSIX path".into());
            }));
            if let Some(f) = first {
                left = left.child(soft_action_button("act-reveal", "Reveal", p, move |s, _| {
                    macos::reveal_in_finder(&f);
                    s.status_message = Some("Revealed in Finder".into());
                }));
            }
        }
        ClipKind::Secret { .. } => {
            let item_id = item.id;
            let revealed = s.revealed_secret_id == Some(item_id);
            let reveal_btn = row()
                .key("act-reveal-secret")
                .role("button")
                .label(if revealed { "Hide" } else { "Reveal" })
                .h(28.0)
                .px(10.0)
                .gap(5.0)
                .center_y()
                .radius(8.5)
                .continuous_corners()
                .fill(p.soft_btn_bg)
                .border_linear_gradient(0.75, PI, [(0.0, p.soft_btn_rim), (1.0, Color::TRANSPARENT)])
                .child(icon(if revealed { &icons::EYE_OFF } else { &icons::EYE }, 13.0).color(p.text_primary))
                .child(text(if revealed { "Hide" } else { "Reveal" }).font(TextStyle::new(11.3, 520.0)).color(p.text_primary))
                .on_press(move |s: &mut ClippyState| {
                    if s.revealed_secret_id == Some(item_id) {
                        s.revealed_secret_id = None;
                    } else {
                        s.revealed_secret_id = Some(item_id);
                    }
                });
            let forget_btn = row()
                .key("act-forget-secret")
                .role("button")
                .label("Forget Now")
                .h(28.0)
                .px(10.0)
                .gap(5.0)
                .center_y()
                .radius(8.5)
                .continuous_corners()
                .fill(p.danger.alpha(0.15))
                .border(0.75, p.danger.alpha(0.32))
                .child(icon(&icons::TRASH, 12.5).color(p.danger))
                .child(text("Forget Now").font(TextStyle::new(11.3, 520.0)).color(p.danger))
                .on_press(|s: &mut ClippyState| s.delete_selected());
            left = left.child(reveal_btn).child(forget_btn);
        }
        ClipKind::Text { .. } => {
            let trimmed = full.trim().to_owned();
            let c_item = item.clone();
            left = left
                .child(soft_action_button("act-plain-t", "Paste Plain", p, |s, tx| {
                    s.paste_selected(true, tx);
                }))
                .child(soft_action_button("act-trim", "Trim", p, move |s, tx| {
                    s.paste_item(c_item.clone(), Some(trimmed.clone()), true, tx);
                }));
        }
    }

    if !matches!(item.kind, ClipKind::Secret { .. }) {
        let more_btn = row()
            .key("act-more")
            .role("button")
            .label("More actions")
            .size(28.0, 28.0)
            .center()
            .radius(8.5)
            .continuous_corners()
            .fill(if s.more_open { p.row_selected } else { p.soft_btn_bg })
            .border_linear_gradient(0.75, PI, [(0.0, p.soft_btn_rim), (1.0, Color::TRANSPARENT)])
            .child(icon(&icons::MORE, 14.0).color(p.text_primary))
            .on_press(|s: &mut ClippyState| s.more_open = !s.more_open);

        left = left.child(more_btn);
    }

    // Keep the CTA button compact even for long app names like "T3 Code (Nightly)".
    let short_app = s
        .target_app
        .split(" (")
        .next()
        .unwrap_or(&s.target_app)
        .trim();
    let cta_label = format!("Paste to {}", truncate_chars(short_app, 14));
    let cta = row()
        .key("paste-cta")
        .role("button")
        .label(&cta_label)
        .h(29.0)
        .px(12.5)
        .gap(6.0)
        .center_y()
        .radius(9.0)
        .continuous_corners()
        .fill(p.accent)
        .gradient(p.accent_top, p.accent_bot)
        .border_linear_gradient(
            0.85,
            PI,
            [(0.0, Color::WHITE.alpha(0.38)), (1.0, Color::TRANSPARENT)],
        )
        .box_shadow(Shadow::core_animation(0.0, 4.0, 14.0, p.accent.alpha(0.36)))
        .child(text(cta_label).font(TextStyle::new(11.8, 580.0)).color(Color::WHITE))
        .child(icon(&icons::RETURN_ARROW, 12.0).color(Color::WHITE.alpha(0.88)))
        .on_press(|s: &mut ClippyState, tx: &mut Tx| s.paste_selected(false, tx));

    row()
        .key("stage-actions")
        .h(46.0)
        .w_full()
        .px(16.0)
        .center_y()
        .child(left)
        .child(spacer())
        .child(cta)
}

fn build_more_popover(item: &ClipItem, p: &Palette) -> El {
    let mut pop = col()
        .key("more-popover")
        .raise()
        .absolute(PANEL_W - 216.0, PANEL_H - 178.0)
        .w(200.0)
        .padding(5.0)
        .gap(2.0)
        .radius(13.0)
        .continuous_corners()
        .fill(p.popover_bg)
        .border_linear_gradient(0.9, PI, [(0.0, p.rim_top), (1.0, p.rim_bot)])
        .box_shadow(Shadow::core_animation(0.0, 12.0, 30.0, Color::BLACK.alpha(0.46)));

    let pop_row = |key: &'static str,
                   glyph: &'static rune::Icon,
                   label: &'static str,
                   hint: &'static str,
                   color: Color,
                   on_press: Box<dyn Fn(&mut ClippyState, &mut Tx)>| {
        row()
            .key(key)
            .role("menuitem")
            .h(29.0)
            .w_full()
            .px(9.0)
            .gap(8.0)
            .center_y()
            .radius(7.5)
            .continuous_corners()
            .child(icon(glyph, 13.0).color(color))
            .child(text(label).font(TextStyle::new(12.0, 480.0)).color(color))
            .child(spacer())
            .child(text(hint).font(TextStyle::new(10.5, 450.0)).color(p.text_tertiary))
            .on_press(move |s: &mut ClippyState, tx: &mut Tx| on_press(s, tx))
    };

    match &item.kind {
        ClipKind::Color { hex, .. } => {
            let sw = color_to_swiftui(hex);
            let c = item.clone();
            pop = pop.child(pop_row(
                "pop-swiftui",
                &icons::CODE,
                "SwiftUI Color",
                "",
                p.text_primary,
                Box::new(move |s, tx| {
                    s.paste_item(c.clone(), Some(sw.clone()), false, tx);
                    s.status_message = Some(format!("Copied {sw}"));
                }),
            ));
        }
        ClipKind::Link { url, .. } => {
            let md = format!("[{}]({})", item.title, url);
            let c = item.clone();
            pop = pop.child(pop_row(
                "pop-md-link",
                &icons::EXTERNAL,
                "Markdown Link",
                "",
                p.text_primary,
                Box::new(move |s, tx| {
                    s.paste_item(c.clone(), Some(md.clone()), false, tx);
                    s.status_message = Some("Copied Markdown link".into());
                }),
            ));
        }
        ClipKind::Image { blob_path, .. } => {
            let path_str = blob_path.to_string_lossy().into_owned();
            let c = item.clone();
            pop = pop.child(pop_row(
                "pop-img-path",
                &icons::FILE,
                "Copy Image Path",
                "",
                p.text_primary,
                Box::new(move |s, tx| {
                    s.paste_item(c.clone(), Some(path_str.clone()), false, tx);
                    s.status_message = Some("Copied image path".into());
                }),
            ));
        }
        _ => {
            let c = item.clone();
            pop = pop.child(pop_row(
                "pop-titlecase",
                &icons::TEXT_ALIGN,
                "Title Case",
                "",
                p.text_primary,
                Box::new(move |s, tx| {
                    let src = s
                        .store
                        .load_full_text(c.id)
                        .or_else(|| c.full_text.clone())
                        .unwrap_or_else(|| c.title.clone());
                    let tc = to_title_case(&src);
                    s.paste_item(c.clone(), Some(tc), true, tx);
                }),
            ));
        }
    }

    let pin_glyph = if item.pinned { &icons::PIN_FILLED } else { &icons::PIN };
    pop = pop
        .child(pop_row(
            "pop-pin",
            pin_glyph,
            if item.pinned { "Unpin" } else { "Pin to Top" },
            "⌘P",
            p.text_primary,
            Box::new(|s, _| {
                s.more_open = false;
                s.toggle_pin_selected();
            }),
        ))
        .child(el().h(1.0).w_full().fill(p.divider))
        .child(pop_row(
            "pop-del",
            &icons::TRASH,
            "Delete",
            "⌘⌫",
            p.danger,
            Box::new(|s, _| s.delete_selected()),
        ));

    pop
}

fn build_footer(s: &ClippyState, p: &Palette) -> El {
    let hints = if s.compact {
        "↑↓ Move  ·  ↵ Paste  ·  Space Split"
    } else {
        "↑↓ Navigate  ·  ⇧⌘V Toggle  ·  ⌘, Settings  ·  ⌘K More"
    };
    let right_text = if s.paused.load(Ordering::Acquire) {
        "Capture paused".to_owned()
    } else if let Some(msg) = &s.status_message {
        msg.clone()
    } else if s.matching_total != s.all_total {
        format!("{} of {} clips", format_count(s.matching_total), format_count(s.all_total))
    } else if s.all_total == 1 {
        "1 clip".to_owned()
    } else {
        format!("{} clips", format_count(s.all_total))
    };

    row()
        .key("whisper-footer")
        .h(30.0)
        .w_full()
        .px(15.0)
        .center_y()
        .child(text(hints).font(TextStyle::new(10.6, 440.0)).color(p.text_tertiary))
        .child(spacer())
        .child(
            text(right_text)
                .font(TextStyle::new(10.6, 480.0))
                .color(if s.status_message.is_some() { p.text_secondary } else { p.text_tertiary }),
        )
}

// ── In-App Settings (`⌘,`) ────────────────────────────────────────────────────────────────────

fn build_settings_header(p: &Palette) -> El {
    let back_btn = row()
        .key("settings-back")
        .role("button")
        .label("Back to clipboard")
        .h(28.0)
        .px(9.0)
        .gap(4.0)
        .center_y()
        .radius(8.5)
        .continuous_corners()
        .fill(p.soft_btn_bg)
        .border_linear_gradient(0.75, PI, [(0.0, p.soft_btn_rim), (1.0, Color::TRANSPARENT)])
        .child(icon(&icons::CHEVRON_LEFT, 13.0).color(p.text_primary))
        .child(text("Back").font(TextStyle::new(11.6, 520.0)).color(p.text_primary))
        .on_press(|s: &mut ClippyState| s.close_settings());

    let done_btn = row()
        .key("settings-done")
        .role("button")
        .label("Done")
        .h(28.0)
        .px(12.0)
        .center()
        .radius(8.5)
        .continuous_corners()
        .fill(p.accent)
        .gradient(p.accent_top, p.accent_bot)
        .border_linear_gradient(
            0.85,
            PI,
            [(0.0, Color::WHITE.alpha(0.35)), (1.0, Color::TRANSPARENT)],
        )
        .child(text("Done").font(TextStyle::new(11.6, 580.0)).color(Color::WHITE))
        .on_press(|s: &mut ClippyState| s.close_settings());

    row()
        .key("settings-header")
        .h(50.0)
        .w_full()
        .px(15.0)
        .gap(10.0)
        .center_y()
        .window_drag()
        .child(back_btn)
        .child(
            row()
                .gap(7.0)
                .center_y()
                .child(icon(&icons::SETTINGS, 14.5).color(p.text_secondary))
                .child(text("Settings").font(TextStyle::new(14.0, 600.0)).color(p.text_primary)),
        )
        .child(spacer())
        .child(done_btn)
}

fn build_settings_body(s: &ClippyState, p: &Palette) -> El {
    let mut sidebar = col()
        .key("settings-sidebar")
        .w(176.0)
        .h_full()
        .padding(10.0)
        .gap(4.0);

    for sec in SettingsSection::ALL {
        let active = s.settings_section == sec;
        let (glyph, tint) = match sec {
            SettingsSection::General => (&icons::MONITOR, p.accent),
            SettingsSection::Privacy => (&icons::SHIELD, rgb_a(0xFB, 0x92, 0x3C, 1.0)),
            SettingsSection::Storage => (&icons::DATABASE, rgb_a(0x34, 0xD3, 0x99, 1.0)),
        };
        let mut tab_row = row()
            .key(format!("settings-sec-{}", sec.label()))
            .role("tab")
            .label(sec.label())
            .h(36.0)
            .w_full()
            .px(10.0)
            .gap(9.0)
            .center_y()
            .radius(10.0)
            .continuous_corners()
            .fill(if active { p.row_selected } else { Color::TRANSPARENT })
            .child(icon(glyph, 14.0).color(if active { tint } else { p.text_secondary }))
            .child(
                text(sec.label())
                    .font(TextStyle::new(12.2, if active { 580.0 } else { 460.0 }))
                    .color(if active { p.text_primary } else { p.text_secondary }),
            )
            .on_press(move |s: &mut ClippyState| s.settings_section = sec);

        if active {
            tab_row = tab_row
                .border_linear_gradient(0.75, PI, [(0.0, p.row_sel_rim), (1.0, Color::TRANSPARENT)])
                .child(
                    el().absolute(3.0, 9.0)
                        .size(3.0, 18.0)
                        .radius(1.5)
                        .fill(tint),
                );
        }
        sidebar = sidebar.child(tab_row);
    }

    let detail_content = match s.settings_section {
        SettingsSection::General => build_settings_general(s, p),
        SettingsSection::Privacy => build_settings_privacy(s, p),
        SettingsSection::Storage => build_settings_storage(s, p),
    };

    let detail = col()
        .key("settings-detail")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .fill(p.stage_bg)
        .child(
            col()
                .key("settings-detail-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .min_w(0.0)
                .px(16.0)
                .py(14.0)
                .gap(10.0)
                .scroll(ScrollSpec::default())
                .child(detail_content),
        );

    row()
        .key("settings-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(sidebar)
        .child(el().w(1.0).h_full().fill(p.divider))
        .child(detail)
}

fn settings_card(key: &'static str, p: &Palette) -> El {
    col()
        .key(key)
        .w_full()
        .padding(13.0)
        .gap(9.0)
        .radius(12.5)
        .continuous_corners()
        .fill(p.well_bg)
        .border_linear_gradient(0.8, PI, [(0.0, p.well_rim_top), (1.0, p.well_rim_bot)])
}

fn toggle_switch(
    key: &'static str,
    on: bool,
    p: &Palette,
    on_press: impl Fn(&mut ClippyState) + 'static,
) -> El {
    let track_fill = if on {
        p.accent
    } else if p.dark {
        Color::WHITE.alpha(0.14)
    } else {
        Color::BLACK.alpha(0.14)
    };
    let knob_x = if on { 18.0 } else { 2.0 };
    el().key(key)
        .role("switch")
        .size(36.0, 20.0)
        .radius(10.0)
        .fill(track_fill)
        .border(0.6, if on { p.accent_top } else { p.divider })
        .child(
            el().absolute(knob_x, 2.0)
                .size(16.0, 16.0)
                .radius(8.0)
                .fill(Color::WHITE)
                .box_shadow(Shadow::core_animation(0.0, 1.0, 2.5, Color::BLACK.alpha(0.28))),
        )
        .on_press(on_press)
}

fn choice_pill(
    key: String,
    label: &str,
    active: bool,
    p: &Palette,
    on_press: impl Fn(&mut ClippyState) + 'static,
) -> El {
    let mut pill = row()
        .key(key)
        .role("button")
        .label(label)
        .h(25.0)
        .px(9.5)
        .center()
        .radius(7.5)
        .continuous_corners()
        .fill(if active { p.accent.alpha(if p.dark { 0.28 } else { 0.18 }) } else { p.soft_btn_bg })
        .child(
            text(label)
                .font(TextStyle::new(11.0, if active { 600.0 } else { 480.0 }))
                .color(if active {
                    if p.dark { Color::WHITE } else { p.accent }
                } else {
                    p.text_secondary
                }),
        )
        .on_press(on_press);
    if active {
        pill = pill.border(0.8, p.accent.alpha(0.55));
    } else {
        pill = pill.border_linear_gradient(0.7, PI, [(0.0, p.soft_btn_rim), (1.0, Color::TRANSPARENT)]);
    }
    pill
}

fn build_settings_general(s: &ClippyState, p: &Palette) -> El {
    let cfg = &s.settings_cache;
    let trusted = macos::accessibility_trusted();
    let green = rgb_a(0x34, 0xD3, 0x99, 1.0);
    let amber = rgb_a(0xFB, 0x92, 0x3C, 1.0);

    let login_card = settings_card("card-login", p).child(
        row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text("Launch at Login")
                            .font(TextStyle::new(12.6, 580.0))
                            .color(p.text_primary),
                    )
                    .child(
                        text("Start Clippy quietly in your menu bar when you sign in to macOS")
                            .font(TextStyle::new(10.8, 430.0))
                            .color(p.text_secondary)
                            .wrap(),
                    ),
            )
            .child(toggle_switch("sw-login", cfg.launch_at_login, p, |s| {
                s.toggle_launch_at_login();
            })),
    );

    let mut place_pills = row().gap(6.0).center_y();
    for mode in PlacementMode::ALL {
        let active = cfg.placement == mode;
        place_pills = place_pills.child(choice_pill(
            format!("place-{}", mode.short_label()),
            mode.short_label(),
            active,
            p,
            move |s| {
                s.update_settings(|c| c.placement = mode);
                s.status_message = Some(format!("Placement set to {}", mode.short_label()));
            },
        ));
    }

    let placement_card = settings_card("card-placement", p)
        .child(
            col()
                .gap(2.0)
                .child(
                    text("Window Placement")
                        .font(TextStyle::new(12.6, 580.0))
                        .color(p.text_primary),
                )
                .child(
                    text(cfg.placement.description())
                        .font(TextStyle::new(10.8, 430.0))
                        .color(p.text_secondary)
                        .wrap(),
                ),
        )
        .child(place_pills);

    let mut paste_card = settings_card("card-paste", p).child(
        row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text("Direct Auto-Paste on Return")
                            .font(TextStyle::new(12.6, 580.0))
                            .color(p.text_primary),
                    )
                    .child(
                        text("Synthesize ⌘V straight into your active app instead of copying only")
                            .font(TextStyle::new(10.8, 430.0))
                            .color(p.text_secondary)
                            .wrap(),
                    ),
            )
            .child(toggle_switch("sw-paste", cfg.paste_directly, p, |s| {
                s.update_settings(|c| c.paste_directly = !c.paste_directly);
            })),
    );

    let ax_row = row()
        .w_full()
        .pt(4.0)
        .gap(8.0)
        .center_y()
        .child(
            el().size(7.0, 7.0)
                .radius(3.5)
                .fill(if trusted { green } else { amber }),
        )
        .child(
            text(if trusted {
                "Accessibility permission granted"
            } else {
                "Accessibility needed for auto-paste & tab-title detection"
            })
            .font(TextStyle::new(10.6, 470.0))
            .color(if trusted { green } else { amber }),
        )
        .child(spacer())
        .children((!trusted).then(|| {
            soft_action_button("btn-open-ax", "Enable Auto-Paste", p, |_, _| {
                let _ = macos::request_accessibility_permission(true);
            })
        }));

    paste_card = paste_card.child(el().h(1.0).w_full().fill(p.divider)).child(ax_row);

    col()
        .key("settings-general-col")
        .w_full()
        .gap(10.0)
        .child(login_card)
        .child(placement_card)
        .child(paste_card)
}

fn build_settings_privacy(s: &ClippyState, p: &Palette) -> El {
    let cfg = &s.settings_cache;

    let protect_card = settings_card("card-secret-protect", p).child(
        row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text("Protect Secrets & OTPs")
                            .font(TextStyle::new(12.6, 580.0))
                            .color(p.text_primary),
                    )
                    .child(
                        text("Keep OTPs, API keys, and private keys strictly in RAM and masked")
                            .font(TextStyle::new(10.8, 430.0))
                            .color(p.text_secondary)
                            .wrap(),
                    ),
            )
            .child(toggle_switch("sw-secrets", cfg.secret_protection, p, |s| {
                s.update_settings(|c| c.secret_protection = !c.secret_protection);
            })),
    );

    let previews_card = settings_card("card-link-previews", p).child(
        row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text("Link Previews")
                            .font(TextStyle::new(12.6, 580.0))
                            .color(p.text_primary),
                    )
                    .child(
                        text("Contacts the linked site when selected; skips sign-in links")
                            .font(TextStyle::new(10.8, 430.0))
                            .color(p.text_secondary)
                            .wrap(),
                    ),
            )
            .child(toggle_switch("sw-link-previews", cfg.link_previews, p, |s| {
                s.update_settings(|c| c.link_previews = !c.link_previews);
            })),
    );

    let mut otp_pills = row().gap(5.0).center_y();
    for mins in [5u64, 10, 15, 30] {
        otp_pills = otp_pills.child(choice_pill(
            format!("otp-ttl-{mins}"),
            &format!("{mins}m"),
            cfg.otp_ttl_mins == mins,
            p,
            move |s| {
                s.update_settings(|c| c.otp_ttl_mins = mins);
                s.status_message = Some(format!("OTP expiry set to {mins} minutes"));
            },
        ));
    }

    let mut sec_pills = row().gap(5.0).center_y();
    for (mins, label) in [(15u64, "15m"), (30, "30m"), (60, "1h"), (120, "2h")] {
        sec_pills = sec_pills.child(choice_pill(
            format!("sec-ttl-{mins}"),
            label,
            cfg.secret_ttl_mins == mins,
            p,
            move |s| {
                s.update_settings(|c| c.secret_ttl_mins = mins);
                s.status_message = Some(format!("Secret expiry set to {label}"));
            },
        ));
    }

    let timers_card = settings_card("card-timers", p)
        .child(
            row()
                .w_full()
                .center_y()
                .child(
                    text("OTP Auto-Clear")
                        .font(TextStyle::new(12.0, 540.0))
                        .color(p.text_primary),
                )
                .child(spacer())
                .child(otp_pills),
        )
        .child(el().h(1.0).w_full().fill(p.divider))
        .child(
            row()
                .w_full()
                .center_y()
                .child(
                    text("Secret Auto-Clear")
                        .font(TextStyle::new(12.0, 540.0))
                        .color(p.text_primary),
                )
                .child(spacer())
                .child(sec_pills),
        );

    let add_field = text_input(&s.excluded_input, TextStyle::new(11.8, 440.0).lh(18.0))
        .key("excluded-app-input")
        .label("Add excluded app")
        .single_line()
        .grow(1.0)
        .min_w(80.0)
        .color(p.text_primary)
        .placeholder("App name or bundle ID (e.g. KeePassXC)…", p.text_tertiary)
        .on_edit(|s: &mut ClippyState| &mut s.excluded_input)
        .on_submit(|s: &mut ClippyState, _| s.add_excluded_app());

    let mut chips = row().gap(6.0).center_y();
    if cfg.excluded_apps.is_empty() {
        chips = chips.child(
            text("Built-in: 1Password, Bitwarden, Apple Passwords, Keychain")
                .font(TextStyle::new(10.6, 440.0))
                .color(p.text_tertiary),
        );
    } else {
        for app_name in cfg.excluded_apps.iter().take(5) {
            let remove_name = app_name.clone();
            chips = chips.child(
                row()
                    .key(format!("excl-{app_name}"))
                    .role("button")
                    .h(22.0)
                    .px(8.0)
                    .gap(5.0)
                    .center_y()
                    .radius(6.5)
                    .continuous_corners()
                    .fill(p.soft_btn_bg)
                    .border(0.6, p.divider)
                    .child(text(app_name).font(TextStyle::new(10.6, 500.0)).color(p.text_primary))
                    .child(text("×").font(TextStyle::new(11.0, 500.0)).color(p.text_tertiary))
                    .on_press(move |s: &mut ClippyState| s.remove_excluded_app(&remove_name)),
            );
        }
    }

    let excl_card = settings_card("card-excluded", p)
        .child(
            text("Excluded Apps")
                .font(TextStyle::new(12.4, 580.0))
                .color(p.text_primary),
        )
        .child(
            row()
                .w_full()
                .gap(7.0)
                .center_y()
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .h(28.0)
                        .px(9.0)
                        .center_y()
                        .radius(8.0)
                        .continuous_corners()
                        .fill(if p.dark {
                            Color::BLACK.alpha(0.24)
                        } else {
                            Color::BLACK.alpha(0.045)
                        })
                        .border(0.6, p.divider)
                        .child(add_field),
                )
                .child(soft_action_button("btn-add-excl", "Add", p, |s, _| {
                    s.add_excluded_app();
                })),
        )
        .child(chips);

    col()
        .key("settings-privacy-col")
        .w_full()
        .gap(10.0)
        .child(protect_card)
        .child(previews_card)
        .child(timers_card)
        .child(excl_card)
}

fn build_settings_storage(s: &ClippyState, p: &Palette) -> El {
    let cfg = &s.settings_cache;

    let mut cap_pills = row().gap(6.0).center_y();
    for cap in [5_000usize, 25_000, 50_000, 0] {
        let label = format_capacity(cap);
        cap_pills = cap_pills.child(choice_pill(
            format!("cap-{cap}"),
            label,
            cfg.max_unpinned_items == cap,
            p,
            move |s| {
                s.update_settings(|c| c.max_unpinned_items = cap);
                s.status_message = Some(format!("History capacity set to {label}"));
            },
        ));
    }

    let cap_card = settings_card("card-capacity", p)
        .child(
            col()
                .gap(2.0)
                .child(
                    text("Unpinned History Capacity")
                        .font(TextStyle::new(12.6, 580.0))
                        .color(p.text_primary),
                )
                .child(
                    text(format!(
                        "{} clips currently indexed in SQLite · Pinned clips are never pruned",
                        format_count(s.all_total)
                    ))
                    .font(TextStyle::new(10.8, 430.0))
                    .color(p.text_secondary)
                    .wrap(),
                ),
        )
        .child(cap_pills);

    let wipe_secrets = row()
        .key("btn-wipe-secrets")
        .role("button")
        .h(29.0)
        .px(11.0)
        .gap(6.0)
        .center_y()
        .radius(8.5)
        .continuous_corners()
        .fill(p.soft_btn_bg)
        .border_linear_gradient(0.75, PI, [(0.0, p.soft_btn_rim), (1.0, Color::TRANSPARENT)])
        .child(icon(&icons::SHIELD, 13.0).color(rgb_a(0xFB, 0x92, 0x3C, 1.0)))
        .child(text("Wipe Protected Secrets").font(TextStyle::new(11.3, 520.0)).color(p.text_primary))
        .on_press(|s: &mut ClippyState| {
            s.clear_all_secrets();
            s.status_message = Some("Wiped all protected secrets".into());
        });

    let clear_unpinned = row()
        .key("btn-clear-unpinned")
        .role("button")
        .h(29.0)
        .px(11.0)
        .gap(6.0)
        .center_y()
        .radius(8.5)
        .continuous_corners()
        .fill(p.danger.alpha(0.15))
        .border(0.75, p.danger.alpha(0.32))
        .child(icon(&icons::TRASH, 12.5).color(p.danger))
        .child(text("Clear Unpinned History").font(TextStyle::new(11.3, 520.0)).color(p.danger))
        .on_press(|s: &mut ClippyState| {
            s.store.clear_unpinned();
            s.page_limit = FEED_PAGE_SIZE;
            s.refresh_from_store();
            s.status_message = Some("Cleared unpinned history".into());
        });

    let maint_card = settings_card("card-maint", p)
        .child(
            col()
                .gap(2.0)
                .child(
                    text("Storage Maintenance")
                        .font(TextStyle::new(12.6, 580.0))
                        .color(p.text_primary),
                )
                .child(
                    text("~/Library/Application Support/Clippy/clippy.db")
                        .font(TextStyle::new(10.6, 430.0).family(Family::SystemMono))
                        .color(p.text_tertiary),
                ),
        )
        .child(row().gap(8.0).center_y().child(wipe_secrets).child(clear_unpinned));

    col()
        .key("settings-storage-col")
        .w_full()
        .gap(10.0)
        .child(cap_card)
        .child(maint_card)
}

fn build_settings_footer(s: &ClippyState, p: &Palette) -> El {
    let right = s
        .status_message
        .as_deref()
        .unwrap_or("Saved automatically to settings.json");
    row()
        .key("settings-footer")
        .h(30.0)
        .w_full()
        .px(15.0)
        .center_y()
        .child(
            text("Esc Back  ·  Tab Section  ·  ⌘, Close Settings")
                .font(TextStyle::new(10.6, 440.0))
                .color(p.text_tertiary),
        )
        .child(spacer())
        .child(
            text(right)
                .font(TextStyle::new(10.6, 480.0))
                .color(if s.status_message.is_some() { p.text_secondary } else { p.text_tertiary }),
        )
}
