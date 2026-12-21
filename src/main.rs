//! Clippy — Native macOS clipboard manager built with Rune + SQLite FTS5.

mod icons;
mod macos;
mod model;
mod ocr;
mod secrets;
mod store;
mod syntax;
mod ui;

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::{
    Align, App, AppHandle, AppSpec, DisplayTarget, OverlayPlacement, RunOptions, ScreenEdge,
    Tray, TrayEvent, TrayItem, TraySpec, Tx, WindowOptions, WindowSpec,
};

use crate::store::{FEED_PAGE_SIZE, HistoryStore, demo_items};
use crate::ui::{ClippyState, WINDOW_SIZE};

fn toggle_panel(s: &mut ClippyState, tx: &mut Tx) {
    let Some(me) = s.me.clone() else { return };
    if me.is_visible() {
        tx.close_window();
        return;
    }
    let front = macos::frontmost_app();
    if !front.name.eq_ignore_ascii_case("clippy") {
        s.target_app = front.name;
    }
    s.query.clear();
    s.query.focused = true;
    s.more_open = false;
    s.revealed_secret_id = None;
    s.status_message = None;
    s.prune_expired_secrets();
    s.page_limit = FEED_PAGE_SIZE;
    s.refresh_from_store();

    me.place(
        DisplayTarget::Primary,
        OverlayPlacement::Edge {
            edge: ScreenEdge::Top,
            margin: 132.0,
            align: Align::Center,
            inset: 0.0,
        },
    );
    if let Some(token) = tx.activation_token() {
        me.activate(token);
    } else {
        me.open();
    }
}

fn tray_menu(paused: bool, secret_protection: bool, trusted: bool) -> Vec<TrayItem> {
    let mut items = vec![
        TrayItem::action("open", "Open Clippy (⇧⌘V)"),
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
    ocr_queue: ocr::OcrQueue,
    paused: Arc<AtomicBool>,
    secret_protection: Arc<AtomicBool>,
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
        if !paused.load(Ordering::Acquire)
            && let Some(captured) = macos::capture_pasteboard(&store, secret_protection.load(Ordering::Acquire))
        {
            dispatch(captured, &store, &ocr_queue, &handle);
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
            if let Some(captured) = macos::capture_pasteboard(&store, secret_protection.load(Ordering::Acquire)) {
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
        let paused = Arc::new(AtomicBool::new(false));
        let secret_protection = Arc::new(AtomicBool::new(true));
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
        let paused_init = paused.clone();
        let rev_init = last_written_rev.clone();
        let me_init = handle.clone();

        let app = app
            .init(move || {
                let mut state = ClippyState::new(
                    store_init.clone(),
                    paused_init.clone(),
                    rev_init.clone(),
                    Some(me_init.clone()),
                );
                state.target_app = macos::frontmost_app().name;
                state
            })
            .global_shortcut("cmd+shift+v", toggle_panel)
            .on_focus(|s, focused, tx| {
                if !focused {
                    s.revealed_secret_id = None;
                    tx.close_window();
                }
            });

        if !headless {
            let ocr_queue = ocr::OcrQueue::spawn(store.clone(), handle.clone());
            start_clipboard_watcher(
                handle.clone(),
                store.clone(),
                ocr_queue,
                paused.clone(),
                secret_protection.clone(),
                last_written_rev.clone(),
            );

            // Show the panel once briefly after startup so launching Clippy gives immediate visual confirmation.
            let startup_handle = handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(220));
                startup_handle.update(toggle_panel);
            });

            let tray_handle = handle.clone();
            let tray_paused = paused.clone();
            let tray_secret = secret_protection.clone();
            let tray_ref = tray_slot_run.clone();
            let trusted = macos::accessibility_trusted();
            let tray_spec = TraySpec::new("app.clippy.tray", "Clippy", icons::paperclip_tray_icon(false))
                .tooltip("Clippy — Press ⇧⌘V to open")
                .menu(tray_menu(false, true, trusted));

            if let Ok(tray) = Tray::new(tray_spec, move |event| match event {
                TrayEvent::Activate { token } => {
                    let h = tray_handle.clone();
                    h.update(move |s, tx| {
                        if let Some(t) = token {
                            let front = macos::frontmost_app();
                            if !front.name.eq_ignore_ascii_case("clippy") {
                                s.target_app = front.name;
                            }
                            s.query.clear();
                            s.query.focused = true;
                            s.more_open = false;
                            s.page_limit = FEED_PAGE_SIZE;
                            s.refresh_from_store();
                            if let Some(me) = &s.me {
                                me.place(
                                    DisplayTarget::Primary,
                                    OverlayPlacement::Edge {
                                        edge: ScreenEdge::Top,
                                        margin: 132.0,
                                        align: Align::Center,
                                        inset: 0.0,
                                    },
                                );
                                me.activate(t);
                            }
                        } else {
                            toggle_panel(s, tx);
                        }
                    });
                }
                TrayEvent::Menu(id) => match id.as_str() {
                    "open" => tray_handle.update(toggle_panel),
                    "pause" => {
                        let next = !tray_paused.fetch_xor(true, Ordering::AcqRel);
                        if let Ok(guard) = tray_ref.lock()
                            && let Some(t) = guard.as_ref()
                        {
                            let _ = t.set_icon(icons::paperclip_tray_icon(next));
                            t.set_menu(tray_menu(
                                next,
                                tray_secret.load(Ordering::Acquire),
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
                        let next = !tray_secret.fetch_xor(true, Ordering::AcqRel);
                        if let Ok(guard) = tray_ref.lock()
                            && let Some(t) = guard.as_ref()
                        {
                            t.set_menu(tray_menu(
                                tray_paused.load(Ordering::Acquire),
                                next,
                                macos::accessibility_trusted(),
                            ));
                        }
                    }
                    "wipe_secrets" => {
                        tray_handle.update(|s, _| {
                            s.clear_all_secrets();
                            s.status_message = Some("Wiped all protected secrets".into());
                        });
                    }
                    "accessibility" => {
                        macos::open_accessibility_settings();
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
