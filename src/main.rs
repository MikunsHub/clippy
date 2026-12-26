//! Clippy — Native macOS clipboard manager built with Rune + SQLite FTS5.

mod icons;
mod link_preview;
mod macos;
mod model;
mod ocr;
mod secrets;
mod settings;
mod store;
mod syntax;
mod ui;

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::{
    Align, App, AppHandle, AppSpec, DisplayTarget, NativeDisplayId, OverlayPlacement, RunOptions,
    ScreenEdge, Tray, TrayEvent, TrayItem, TraySpec, Tx, WindowOptions, WindowSpec,
};

use crate::settings::{AppSettings, PlacementMode, SettingsSection, SharedSettings};
use crate::store::{FEED_PAGE_SIZE, HistoryStore, demo_items};
use crate::ui::{ClippyState, WINDOW_SIZE};

fn resolve_placement(mode: PlacementMode) -> (DisplayTarget, OverlayPlacement) {
    let top_centered = OverlayPlacement::Edge {
        edge: ScreenEdge::Top,
        margin: 132.0,
        align: Align::Center,
        inset: 0.0,
    };
    match mode {
        PlacementMode::ActiveDisplay => {
            let target = macos::active_display_id()
                .map(|id| DisplayTarget::Native(NativeDisplayId::MacOS(id)))
                .unwrap_or(DisplayTarget::UnderPointer);
            (target, top_centered)
        }
        PlacementMode::CursorDisplay => (DisplayTarget::UnderPointer, top_centered),
        PlacementMode::AtCursor => (
            DisplayTarget::UnderPointer,
            OverlayPlacement::AtPointer { offset: (-338.0, 16.0) },
        ),
        PlacementMode::PrimaryDisplay => (DisplayTarget::Primary, top_centered),
    }
}

fn toggle_panel(s: &mut ClippyState, tx: &mut Tx) {
    let Some(me) = s.me.clone() else { return };
    if me.is_visible() {
        s.settings_open = false;
        tx.close_window();
        return;
    }
    let front = macos::frontmost_app();
    if !front.name.eq_ignore_ascii_case("clippy") {
        s.target_app = front.name;
    }
    s.settings_cache = s.settings.snapshot();
    s.settings_open = false;
    s.query.clear();
    s.query.focused = true;
    s.more_open = false;
    s.revealed_secret_id = None;
    s.status_message = None;
    s.prune_expired_secrets();
    s.page_limit = FEED_PAGE_SIZE;
    s.refresh_from_store();

    let (target, placement) = resolve_placement(s.settings_cache.placement);
    me.place(target, placement);
    if let Some(token) = tx.activation_token() {
        me.activate(token);
    } else {
        me.open();
    }
}

fn tray_menu(paused: bool, secret_protection: bool, trusted: bool) -> Vec<TrayItem> {
    let mut items = vec![
        TrayItem::action("open", "Open Clippy (⇧⌘V)"),
        TrayItem::action("settings", "Settings… (⌘,)"),
        TrayItem::Separator,
        TrayItem::check("pause", "Pause Capture", paused),
        TrayItem::check("secret_protection", "Protect Secrets & OTPs", secret_protection),
        TrayItem::action("wipe_secrets", "Wipe Protected Secrets Now"),
    ];
    if !trusted {
        items.push(TrayItem::action("accessibility", "Enable Auto-Paste (Accessibility)…"));
    }
    items.extend([
        TrayItem::Separator,
        TrayItem::action("clear", "Clear Unpinned History"),
        TrayItem::Separator,
        TrayItem::action("quit", "Quit Clippy"),
    ]);
    items
}

fn start_clipboard_watcher(
    handle: AppHandle<ClippyState>,
    store: HistoryStore,
    settings: SharedSettings,
    ocr_queue: ocr::OcrQueue,
    paused: Arc<AtomicBool>,
    last_written_rev: Arc<AtomicIsize>,
) {
    // Lazily backfill Apple Vision OCR for up to 24 recent un-scanned screenshots on launch.
    for (id, blob_path) in store.pending_ocr_images(24) {
        ocr_queue.enqueue(id, blob_path);
    }

    std::thread::spawn(move || {
        let dispatch = |captured: macos::CapturedClip,
                        store: &HistoryStore,
                        ocr_queue: &ocr::OcrQueue,
                        handle: &AppHandle<ClippyState>| {
            match captured {
                macos::CapturedClip::Normal(item) => {
                    let ocr_job = match &item.kind {
                        model::ClipKind::Image { blob_path, ocr_done: false, .. } => {
                            Some(blob_path.clone())
                        }
                        _ => None,
                    };
                    let id = store.upsert(&item);
                    if let Some(blob_path) = ocr_job {
                        ocr_queue.enqueue(id, blob_path);
                    }
                    handle.update(|state, _| state.refresh_from_store());
                }
                macos::CapturedClip::Secret { item, raw_secret, pasteboard_rev } => {
                    // Strictly RAM-only: NEVER touches SQLite or disk!
                    handle.update(move |state, _| {
                        state.add_ephemeral_secret(item, raw_secret, pasteboard_rev);
                    });
                }
            }
        };

        // Seed initial current clipboard on launch if present & not concealed.
        if !paused.load(Ordering::Acquire) {
            let cfg = settings.snapshot();
            if let Some(captured) = macos::capture_pasteboard(&store, &cfg) {
                dispatch(captured, &store, &ocr_queue, &handle);
            }
        }
        let mut last_seen = macos::pasteboard_change_count();
        let mut ticks: u32 = 0;
        loop {
            std::thread::sleep(Duration::from_millis(300));
            ticks = ticks.wrapping_add(1);
            // Every ~1.2s, reap expired OTPs / secrets from RAM & system clipboard if still present.
            if ticks.is_multiple_of(4) {
                handle.update(|state, _| {
                    let _ = state.prune_expired_secrets();
                });
            }
            if paused.load(Ordering::Acquire) {
                last_seen = macos::pasteboard_change_count();
                continue;
            }
            let cur = macos::pasteboard_change_count();
            if cur == last_seen {
                continue;
            }
            last_seen = cur;
            if cur == last_written_rev.load(Ordering::Acquire) {
                continue;
            }
            let cfg = settings.snapshot();
            if let Some(captured) = macos::capture_pasteboard(&store, &cfg) {
                dispatch(captured, &store, &ocr_queue, &handle);
            }
        }
    });
}

fn is_headless_cli() -> bool {
    std::env::args().any(|a| {
        matches!(
            a.as_str(),
            "--snap" | "--tree" | "--script" | "--scene" | "--list-scenes" | "--list-windows"
        )
    })
}

fn seed_demo_store() -> HistoryStore {
    let store = HistoryStore::open_in_memory();
    for item in demo_items().into_iter().rev() {
        let _ = store.upsert(&item);
    }
    store
}

fn main() {
    let headless = is_headless_cli();
    let tray_slot: Arc<Mutex<Option<Tray>>> = Arc::new(Mutex::new(None));
    let tray_slot_run = tray_slot.clone();

    rune::run_windows_with(RunOptions { accessory: !headless }, move |_| {
        let store = if headless { seed_demo_store() } else { HistoryStore::open_default() };
        let settings = if headless {
            SharedSettings::in_memory(AppSettings::default())
        } else {
            SharedSettings::load_default()
        };
        store.set_max_unpinned(settings.snapshot().max_unpinned_items);
        let paused = Arc::new(AtomicBool::new(false));
        let last_written_rev = Arc::new(AtomicIsize::new(isize::MIN));

        let spec = AppSpec::<ClippyState> {
            setup: Some(|s, waker| s.init_image_cache(waker)),
            scenes: &[
                ("demo", |s| {
                    s.store = seed_demo_store();
                    s.refresh_from_store();
                    // Select the Rust code snippet
                    if let Some(code) = s.visible_items.iter().find(|i| matches!(i.kind, model::ClipKind::Code { .. })) {
                        s.selected_id = Some(code.id);
                    }
                    s.ensure_valid_selection();
                    s.target_app = "Xcode".into();
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
                ("demo-light", |s| {
                    s.store = seed_demo_store();
                    s.refresh_from_store();
                    if let Some(color) = s.visible_items.iter().find(|i| matches!(i.kind, model::ClipKind::Color { .. })) {
                        s.selected_id = Some(color.id);
                    }
                    s.ensure_valid_selection();
                    s.target_app = "Xcode".into();
                    s.force_dark = Some(false);
                    s.headless_scene = true;
                }),
                ("demo-compact", |s| {
                    s.store = seed_demo_store();
                    s.refresh_from_store();
                    if let Some(code) = s.visible_items.iter().find(|i| matches!(i.kind, model::ClipKind::Code { .. })) {
                        s.selected_id = Some(code.id);
                    }
                    s.ensure_valid_selection();
                    s.target_app = "Xcode".into();
                    s.compact = true;
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
                ("demo-go", |s| {
                    let store = seed_demo_store();
                    let go_src = concat!(
                        "func PackExportDir(exportDir string, expoConfigJSON []byte, destZip string) (int, error) {\n",
                        "    metaPath := filepath.Join(exportDir, \"metadata.json\")\n",
                        "    if _, err := os.Stat(metaPath); err != nil {\n",
                        "        return 0, errors.New(\"metadata.json not found in export directory; run `expo export` first\")\n",
                        "    }\n",
                        "    outFile, err := os.Create(destZip)\n",
                        "    if err != nil {\n",
                        "        return 0, err\n",
                        "    }\n",
                        "    defer outFile.Close()\n",
                        "    zw := zip.NewWriter(outFile)\n",
                        "    count := 0\n",
                        "    hasExpoConfig := false\n",
                        "    return count, zw.Close()\n",
                        "}",
                    );
                    let (kind, title) = model::classify_text(go_src);
                    let now = model::now_unix();
                    let id = store.upsert(&model::ClipItem {
                        id: 0,
                        content_hash: model::hash_bytes("text", go_src.as_bytes()),
                        kind,
                        title,
                        full_text: Some(go_src.into()),
                        source_app: "Grok Build".into(),
                        source_bundle_id: None,
                        created_at: now,
                        updated_at: now,
                        pinned: false,
                        repeat_count: 1,
                    });
                    s.store = store;
                    s.refresh_from_store();
                    s.selected_id = Some(id);
                    s.ensure_valid_selection();
                    s.target_app = "T3 Code (Nightly)".into();
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
                ("demo-secret", |s| {
                    s.store = seed_demo_store();
                    s.refresh_from_store();
                    let now = model::now_unix();
                    let ctx = secrets::CaptureContext::default();
                    if let Some(m_key) = secrets::detect_secret_with_context("sk-proj-9a8b7c6d5e4f3g2h1i0j9k8l7m6n5o4p", &ctx) {
                        let key_item = model::ClipItem {
                            id: 0,
                            content_hash: model::hash_bytes("secret", b"demo-key"),
                            kind: model::ClipKind::Secret {
                                kind_label: m_key.kind.label().into(),
                                short_label: m_key.kind.short_label().into(),
                                reason: m_key.reason.into(),
                                masked_preview: m_key.masked_preview,
                                expires_at: now + 1765,
                            },
                            title: m_key.masked_title,
                            full_text: None,
                            source_app: "Safari".into(),
                            source_bundle_id: None,
                            created_at: now,
                            updated_at: now,
                            pinned: false,
                            repeat_count: 1,
                        };
                        s.add_ephemeral_secret(key_item, "sk-proj-9a8b7c6d5e4f3g2h1i0j9k8l7m6n5o4p".into(), 0);
                    }
                    let email_ctx = secrets::CaptureContext {
                        app_name: "Zen".into(),
                        bundle_id: None,
                        window_title: Some("GitHub sudo authentication code — Gmail".into()),
                    };
                    let gh_otp = "Here is your GitHub sudo authentication code:\n40363370\n\nThis code is valid for 15 minutes and can only be used once.";
                    if let Some(m_otp) = secrets::detect_secret_with_context(gh_otp, &email_ctx) {
                        let otp_item = model::ClipItem {
                            id: 0,
                            content_hash: model::hash_bytes("secret", b"demo-otp"),
                            kind: model::ClipKind::Secret {
                                kind_label: m_otp.kind.label().into(),
                                short_label: m_otp.kind.short_label().into(),
                                reason: m_otp.reason.into(),
                                masked_preview: m_otp.masked_preview,
                                expires_at: now + 585,
                            },
                            title: m_otp.masked_title,
                            full_text: None,
                            source_app: "Zen (Gmail)".into(),
                            source_bundle_id: None,
                            created_at: now,
                            updated_at: now,
                            pinned: false,
                            repeat_count: 1,
                        };
                        let id = s.add_ephemeral_secret(otp_item, gh_otp.into(), 0);
                        s.selected_id = Some(id);
                    }
                    s.target_app = "Safari".into();
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
                ("demo-secret-revealed", |s| {
                    s.store = seed_demo_store();
                    s.refresh_from_store();
                    let now = model::now_unix();
                    let ctx = secrets::CaptureContext::default();
                    let pem = concat!(
                        "-----BEGIN RSA PRIVATE KEY-----\n",
                        "MIIEowIBAAKCAQEApxzBycLs+dFlbLPKqX8LvChJ07JAJ6HNBmUO4gE6E6f0NV5uPqnT9N6v3EjMyJ7oWtKPGLYOMNMHYSMWZUXXoYSysRNh4IniJW5\n",
                        "MU/edqK78YzBo4l2IvW0OSrc0p09o/tRwfiqQFa2YHBbDbIKLwhFDQe0WvA2p6LKaAB/CKIfyXi8W8N6wXnQLGja5N6LsaI9E/KdxFe6DgmnhYWomfyl\n",
                        "VLW9okqLtDkfbUl1JUbLGAAQIDAQABAoIBAE4v7m2q9xK1pL8nR3sT5vW7yZ0bC2dF4gH6jK8mN0pQ2rS4tU6vW8xY0zA2bC4dE6fG8hI0jK2lM4nO6p\n",
                        "-----END RSA PRIVATE KEY-----"
                    );
                    if let Some(m_pem) = secrets::detect_secret_with_context(pem, &ctx) {
                        let pem_item = model::ClipItem {
                            id: 0,
                            content_hash: model::hash_bytes("secret", b"demo-pem"),
                            kind: model::ClipKind::Secret {
                                kind_label: m_pem.kind.label().into(),
                                short_label: m_pem.kind.short_label().into(),
                                reason: m_pem.reason.into(),
                                masked_preview: m_pem.masked_preview,
                                expires_at: now + 1742,
                            },
                            title: m_pem.masked_title,
                            full_text: None,
                            source_app: "WhatsApp".into(),
                            source_bundle_id: None,
                            created_at: now,
                            updated_at: now,
                            pinned: false,
                            repeat_count: 1,
                        };
                        let id = s.add_ephemeral_secret(pem_item, pem.into(), 0);
                        s.selected_id = Some(id);
                        s.revealed_secret_id = Some(id);
                    }
                    s.target_app = "T3 Code".into();
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
                ("demo-settings", |s| {
                    s.store = seed_demo_store();
                    s.refresh_from_store();
                    s.settings_cache.launch_at_login = true;
                    s.settings_cache.placement = PlacementMode::ActiveDisplay;
                    s.settings_cache.paste_directly = true;
                    s.settings_section = SettingsSection::General;
                    s.settings_open = true;
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
                ("demo-settings-privacy", |s| {
                    s.store = seed_demo_store();
                    s.refresh_from_store();
                    s.settings_cache.secret_protection = true;
                    s.settings_cache.otp_ttl_mins = 10;
                    s.settings_cache.secret_ttl_mins = 30;
                    s.settings_cache.excluded_apps = vec!["KeePassXC".into(), "Authy".into()];
                    s.settings_section = SettingsSection::Privacy;
                    s.settings_open = true;
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
                ("demo-link", |s| {
                    s.store = seed_demo_store();
                    s.refresh_from_store();
                    if let Some(id) = s.visible_items.iter().find(|i| matches!(i.kind, model::ClipKind::Link { .. })).map(|i| i.id) {
                        let preview = link_preview::LinkPreview {
                            title: "anomalyco/rune: GPU-rendered native UI for Rust".into(),
                            description: "A native UI toolkit that renders on Metal, with macOS Liquid Glass, springs, and text layout built in.".into(),
                            site_name: "GitHub".into(),
                            image_path: None,
                        };
                        s.store.save_link_preview(id, &preview, None);
                        s.selected_id = Some(id);
                        s.refresh_from_store();
                    }
                    s.target_app = "Notes".into();
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
                ("demo-ocr", |s| {
                    let store = seed_demo_store();
                    let now = model::now_unix();
                    let ocr_body = concat!(
                        "Stripe Invoice #INV-2026-8842\n",
                        "Clippy Pro Team · Annual License\n",
                        "Total Paid: $149.00 USD\n",
                        "Receipt ID: rcpt_9f8e7d6c5b4a"
                    );
                    let id = store.upsert(&model::ClipItem {
                        id: 0,
                        content_hash: model::hash_bytes("image", b"demo-ocr-invoice"),
                        kind: model::ClipKind::Image {
                            width: 1440,
                            height: 900,
                            byte_len: 318_420,
                            blob_path: std::path::PathBuf::new(),
                            ocr_done: false,
                        },
                        title: "Screenshot · Stripe Receipt".into(),
                        full_text: None,
                        source_app: "Screenshot".into(),
                        source_bundle_id: Some("com.apple.screencaptureui".into()),
                        created_at: now,
                        updated_at: now,
                        pinned: false,
                        repeat_count: 1,
                    });
                    store.update_image_ocr(id, Some(ocr_body));
                    s.store = store;
                    s.refresh_from_store();
                    s.selected_id = Some(id);
                    s.ensure_valid_selection();
                    s.target_app = "Notes".into();
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
                ("demo-ocr-text", |s| {
                    let store = seed_demo_store();
                    let now = model::now_unix();
                    let ocr_body = concat!(
                        "Stripe Invoice #INV-2026-8842\n",
                        "Clippy Pro Team · Annual License\n",
                        "Amount Paid: $149.00 USD\n",
                        "Billing Period: Dec 21, 2026 – Dec 21, 2027\n",
                        "Receipt ID: rcpt_9f8e7d6c5b4a\n",
                        "Payment Method: Apple Pay •••• 4242"
                    );
                    let id = store.upsert(&model::ClipItem {
                        id: 0,
                        content_hash: model::hash_bytes("image", b"demo-ocr-invoice-expanded"),
                        kind: model::ClipKind::Image {
                            width: 1440,
                            height: 900,
                            byte_len: 318_420,
                            blob_path: std::path::PathBuf::new(),
                            ocr_done: false,
                        },
                        title: "Screenshot · Stripe Receipt".into(),
                        full_text: None,
                        source_app: "Screenshot".into(),
                        source_bundle_id: Some("com.apple.screencaptureui".into()),
                        created_at: now,
                        updated_at: now,
                        pinned: false,
                        repeat_count: 1,
                    });
                    store.update_image_ocr(id, Some(ocr_body));
                    s.store = store;
                    s.refresh_from_store();
                    s.selected_id = Some(id);
                    s.show_image_ocr = true;
                    s.ensure_valid_selection();
                    s.target_app = "Notes".into();
                    s.force_dark = Some(true);
                    s.headless_scene = true;
                }),
            ],
            ..AppSpec::new("Clippy", WINDOW_SIZE, || unreachable!(), ui::view)
        };

        let app = App::new(spec).windowless().srgb_blend(true);
        let handle = app.handle();

        let store_init = store.clone();
        let settings_init = settings.clone();
        let paused_init = paused.clone();
        let rev_init = last_written_rev.clone();
        let me_init = handle.clone();
        let link_queue = (!headless)
            .then(|| link_preview::LinkPreviewQueue::spawn(store.clone(), handle.clone()));

        let app = app
            .init(move || {
                let mut state = ClippyState::new(
                    store_init.clone(),
                    settings_init.clone(),
                    paused_init.clone(),
                    rev_init.clone(),
                    Some(me_init.clone()),
                );
                state.target_app = macos::frontmost_app().name;
                state.link_queue = link_queue.clone();
                state
            })
            .global_shortcut("cmd+shift+v", toggle_panel)
            .on_focus(|s, focused, tx| {
                if !focused {
                    s.revealed_secret_id = None;
                    s.settings_open = false;
                    tx.close_window();
                }
            });

        if !headless {
            let ocr_queue = ocr::OcrQueue::spawn(store.clone(), handle.clone());
            start_clipboard_watcher(
                handle.clone(),
                store.clone(),
                settings.clone(),
                ocr_queue,
                paused.clone(),
                last_written_rev.clone(),
            );

            // If Accessibility isn't granted yet and auto-paste is on, trigger macOS's native
            // Accessibility prompt once so Clippy registers itself directly in Privacy & Security.
            if settings.snapshot().paste_directly && !macos::accessibility_trusted() {
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(450));
                    let _ = macos::request_accessibility_permission(false);
                });
            }

            // Show the panel once briefly after startup so launching Clippy gives immediate visual confirmation.
            let startup_handle = handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(220));
                startup_handle.update(toggle_panel);
            });

            let tray_handle = handle.clone();
            let tray_paused = paused.clone();
            let tray_settings = settings.clone();
            let tray_ref = tray_slot_run.clone();
            let trusted = macos::accessibility_trusted();
            let tray_spec = TraySpec::new("app.clippy.tray", "Clippy", icons::paperclip_tray_icon(false))
                .tooltip("Clippy — Press ⇧⌘V to open")
                .menu(tray_menu(false, settings.snapshot().secret_protection, trusted));

            if let Ok(tray) = Tray::new(tray_spec, move |event| match event {
                TrayEvent::Activate { token } => {
                    let h = tray_handle.clone();
                    h.update(move |s, tx| {
                        if let Some(t) = token {
                            let front = macos::frontmost_app();
                            if !front.name.eq_ignore_ascii_case("clippy") {
                                s.target_app = front.name;
                            }
                            s.settings_cache = s.settings.snapshot();
                            s.settings_open = false;
                            s.query.clear();
                            s.query.focused = true;
                            s.more_open = false;
                            s.page_limit = FEED_PAGE_SIZE;
                            s.refresh_from_store();
                            if let Some(me) = &s.me {
                                let (target, placement) =
                                    resolve_placement(s.settings_cache.placement);
                                me.place(target, placement);
                                me.activate(t);
                            }
                        } else {
                            toggle_panel(s, tx);
                        }
                    });
                }
                TrayEvent::Menu(id) => match id.as_str() {
                    "open" => tray_handle.update(toggle_panel),
                    "settings" => tray_handle.update(|s, tx| {
                        let Some(me) = s.me.clone() else { return };
                        s.open_settings();
                        let (target, placement) = resolve_placement(s.settings_cache.placement);
                        me.place(target, placement);
                        if let Some(token) = tx.activation_token() {
                            me.activate(token);
                        } else {
                            me.open();
                        }
                    }),
                    "pause" => {
                        let next = !tray_paused.fetch_xor(true, Ordering::AcqRel);
                        if let Ok(guard) = tray_ref.lock()
                            && let Some(t) = guard.as_ref()
                        {
                            let _ = t.set_icon(icons::paperclip_tray_icon(next));
                            t.set_menu(tray_menu(
                                next,
                                tray_settings.snapshot().secret_protection,
                                macos::accessibility_trusted(),
                            ));
                            t.set_tooltip(if next {
                                "Clippy — Capture paused"
                            } else {
                                "Clippy — Press ⇧⌘V to open"
                            });
                        }
                        tray_handle.update(|s, _| s.status_message = None);
                    }
                    "secret_protection" => {
                        let updated = tray_settings.update(|cfg| {
                            cfg.secret_protection = !cfg.secret_protection;
                        });
                        if let Ok(guard) = tray_ref.lock()
                            && let Some(t) = guard.as_ref()
                        {
                            t.set_menu(tray_menu(
                                tray_paused.load(Ordering::Acquire),
                                updated.secret_protection,
                                macos::accessibility_trusted(),
                            ));
                        }
                        tray_handle.update(move |s, _| {
                            s.settings_cache = updated;
                        });
                    }
                    "wipe_secrets" => {
                        tray_handle.update(|s, _| {
                            s.clear_all_secrets();
                            s.status_message = Some("Wiped all protected secrets".into());
                        });
                    }
                    "accessibility" => {
                        let _ = macos::request_accessibility_permission(true);
                    }
                    "clear" => {
                        tray_handle.update(|s, _| {
                            s.store.clear_unpinned();
                            s.page_limit = FEED_PAGE_SIZE;
                            s.refresh_from_store();
                            s.status_message = Some("Cleared unpinned history".into());
                        });
                    }
                    "quit" => tray_handle.quit(),
                    _ => {}
                },
                _ => {}
            }) {
                *tray_slot_run.lock().unwrap_or_else(|e| e.into_inner()) = Some(tray);
            }
        }

        let options = if cfg!(target_os = "macos") && !headless {
            WindowOptions::launcher_panel()
        } else {
            WindowOptions::default()
                .visible(headless)
                .borderless(true)
                .transparent(true)
                .resizable(false)
        };

        vec![WindowSpec::from_app("clippy", app).options(options)]
    });

    drop(tray_slot.lock().unwrap_or_else(|e| e.into_inner()).take());
}
